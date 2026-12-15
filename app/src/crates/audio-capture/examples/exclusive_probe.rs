//! What Windows does to BlueCaster's capture when another app opens a render
//! device in exclusive mode (issue #625).
//!
//!     cargo run -p audio-capture --example exclusive_probe            (list)
//!     cargo run -p audio-capture --example exclusive_probe -- <id>    (test)
//!     cargo run -p audio-capture --example exclusive_probe -- play <id> <seconds>
//!
//! With an id: starts a loopback capture of the device and, if it has one,
//! a capture of its paired recording side; then plays a 440 Hz tone on the
//! device in exclusive mode for 3 s, tries to open the loopback again during
//! that time, stops, and tries again afterwards. Prints what each capture
//! delivered in each phase. `play` only plays the tone exclusively, beside
//! a running BlueCaster.
//!
//! The tone plays on the device: choose one nobody listens to.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use audio_capture::{Capture, CaptureOptions, Format, Running, Sink, Source};
use wasapi::{DeviceEnumerator, Direction, SampleType, StreamMode, WaveFormat};

#[derive(Default)]
struct Counters {
    audio: AtomicU64,
    silence: AtomicU64,
    peak: AtomicU64,
}

impl Counters {
    fn take(&self) -> String {
        let a = self.audio.swap(0, Ordering::Relaxed);
        let s = self.silence.swap(0, Ordering::Relaxed);
        let p = f32::from_bits(self.peak.swap(0, Ordering::Relaxed) as u32);
        format!("audio {a} frames (peak {p:.3}), silence fill {s} frames")
    }
}

struct ProbeSink(Arc<Counters>);

impl Sink for ProbeSink {
    fn audio(&mut self, data: &[u8], frames: usize, format: Format) {
        self.0.audio.fetch_add(frames as u64, Ordering::Relaxed);
        if format.sample_format == audio_capture::SampleFormat::F32 {
            let peak = data.as_chunks::<4>().0.iter().map(|&c| f32::from_le_bytes(c).abs()).fold(0f32, f32::max);
            self.0.peak.fetch_max(peak.to_bits() as u64, Ordering::Relaxed);
        }
    }

    fn silence(&mut self, frames: usize, _format: Format) {
        self.0.silence.fetch_add(frames as u64, Ordering::Relaxed);
    }
}

/// A started capture and what it delivered
type Probe = Option<(Running, Arc<Counters>)>;

fn start(label: &str, source: &Source) -> Probe {
    let options = CaptureOptions { preferred_rate: None, fill_silence: true, raw: false, silence_behind: false };
    match Capture::open(source, &options) {
        Ok(c) => {
            println!("{label}: opened, {:?}", c.format());
            let counters = Arc::new(Counters::default());
            match c.start(Box::new(ProbeSink(counters.clone()))) {
                Ok(r) => Some((r, counters)),
                Err(e) => {
                    println!("{label}: start failed: {e} (hresult {:x?})", e.hresult());
                    None
                }
            }
        }
        Err(e) => {
            println!("{label}: open failed: {e} (hresult {:x?})", e.hresult());
            None
        }
    }
}

fn report(phase: &str, caps: &[(&str, &Probe)]) {
    for (label, c) in caps {
        match c {
            Some((r, counters)) => {
                println!("  [{phase}] {label}: {}, ended {:?}", counters.take(), r.end_reason())
            }
            None => println!("  [{phase}] {label}: not running"),
        }
    }
}

fn main() {
    let id = std::env::args().nth(1);
    let Some(id) = id else {
        for d in audio_capture::render_devices().unwrap() {
            println!("{} | {} | virtual {} | capture side {:?}", d.id, d.name, d.is_virtual, d.capture_name);
        }
        return;
    };
    // "play <id> <seconds>": only the exclusive player
    let play_only = id == "play";
    let (id, secs) = if play_only {
        let a: Vec<String> = std::env::args().collect();
        (a[2].clone(), a[3].parse::<u64>().unwrap())
    } else {
        (id, 3)
    };
    let paired = audio_capture::paired_capture_device(&id);
    println!("paired capture side: {paired:?}");

    let loopback = (!play_only).then(|| start("loopback", &Source::RenderDevice { id: id.clone() })).flatten();
    let recording = paired
        .as_ref()
        .filter(|_| !play_only)
        .and_then(|p| start("recording side", &Source::CaptureDevice { id: p.clone() }));
    thread::sleep(Duration::from_secs(1));
    let caps = [("loopback", &loopback), ("recording side", &recording)];
    report("before", &caps);

    // The exclusive player
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let player_id = id.clone();
    let player = thread::spawn(move || {
        wasapi::initialize_mta().ok().unwrap();
        let device = DeviceEnumerator::new().unwrap().get_device(&player_id).unwrap();
        let mut client = device.get_iaudioclient().unwrap();
        let mut chosen = None;
        for (bits, valid, t) in [
            (32, 32, SampleType::Float),
            (16, 16, SampleType::Int),
            (24, 24, SampleType::Int),
            (32, 24, SampleType::Int),
        ] {
            for rate in [48000, 44100, 96000] {
                let f = WaveFormat::new(bits, valid, &t, rate, 2, None);
                if let Ok(ok) = client.is_supported_exclusive_with_quirks(&f) {
                    chosen = Some(ok);
                    break;
                }
            }
            if chosen.is_some() {
                break;
            }
        }
        let Some(fmt) = chosen else {
            println!("player: no exclusive format");
            return;
        };
        println!("player: exclusive format {fmt:?}");
        let (def, _) = client.get_device_period().unwrap();
        let mode = StreamMode::PollingExclusive { period_hns: def, buffer_duration_hns: 8 * def };
        if let Err(e) = client.initialize_client(&fmt, &Direction::Render, &mode) {
            println!("player: exclusive initialize failed: {e:?}");
            return;
        }
        let render = client.get_audiorenderclient().unwrap();
        let block = fmt.get_blockalign() as usize;
        let rate = fmt.get_samplespersec() as f64;
        let float = matches!(fmt.get_subformat(), Ok(SampleType::Float));
        let mut n: u64 = 0;
        let mut write = |frames: usize| {
            let mut data = vec![0u8; frames * block];
            for frame in data.chunks_exact_mut(block) {
                let v = 0.3 * (2.0 * std::f64::consts::PI * 440.0 * n as f64 / rate).sin();
                n += 1;
                let half = block / 2;
                for ch in frame.chunks_exact_mut(half) {
                    if float {
                        ch.copy_from_slice(&(v as f32).to_le_bytes());
                    } else {
                        let s = (v * i32::MAX as f64) as i32;
                        ch.copy_from_slice(&s.to_le_bytes()[4 - half..]);
                    }
                }
            }
            render.write_to_device(frames, &data, None).unwrap();
        };
        write(client.get_available_space_in_frames().unwrap() as usize);
        client.start_stream().unwrap();
        println!("player: playing exclusively");
        let end = Instant::now() + Duration::from_secs(secs);
        while Instant::now() < end {
            thread::sleep(Duration::from_millis(5));
            write(client.get_available_space_in_frames().unwrap() as usize);
        }
        let _ = client.stop_stream();
        let _ = tx.send(());
        println!("player: stopped");
    });

    if play_only {
        player.join().ok();
        let _ = rx.try_recv();
        return;
    }
    thread::sleep(Duration::from_millis(1500));
    report("exclusive", &caps);
    let during = start("loopback reopen during exclusive", &Source::RenderDevice { id: id.clone() });
    if let Some((r, _)) = during {
        r.stop();
    }
    let _ = rx.recv_timeout(Duration::from_secs(5));
    player.join().ok();
    thread::sleep(Duration::from_millis(500));
    report("after", &caps);
    let after = start("loopback reopen after", &Source::RenderDevice { id: id.clone() });
    thread::sleep(Duration::from_millis(500));
    report("after reopen", &[("new loopback", &after)]);
    for (_, c) in [("a", loopback), ("b", recording), ("c", after)] {
        if let Some((r, _)) = c {
            r.stop();
        }
    }
}
