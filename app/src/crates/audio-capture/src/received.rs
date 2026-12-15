//! Bluetooth receive (developer mode): the audio the A2DP sink tool decodes,
//! as a source of the send pipeline, in this process (no WASAPI, no session
//! agent).
//!
//! The sink tool pushes decoded 16-bit stereo at the received rate
//! ([`push`]). A source opened as [`crate::Source::Received`] takes it on a
//! thread paced in 10 ms blocks at the stream's rate, as the test tone is:
//!
//! - a received rate other than the stream's is converted (cubic
//!   interpolation);
//! - the received clock is followed: the queue's level, smoothed over about
//!   a second, nudges the conversion ratio (at most [`MAX_ADJUST`]) toward
//!   [`TARGET_MS`];
//! - nothing received (no device, paused, the queue ran dry): silence, so
//!   the stream keeps running. After a dry queue the source waits for the
//!   target level again: one gap instead of many short ones.
//!
//! The queue holds audio only while a source reads it ([`in_use`]); the
//! sink tool then does not play it on a Windows output.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use crate::{Format, SampleFormat, Shared, Sink};

/// The level the queue is kept at: room for the received packets' bursts
pub const TARGET_MS: u32 = 80;
/// Above the target by this much (a burst after a stall), the oldest audio
/// is dropped down to the target
const EXCESS_MS: u32 = 250;
/// Most the conversion ratio is moved to follow the received clock (0.5 %)
const MAX_ADJUST: f64 = 0.005;
/// An error of the smoothed level is corrected over about this long
const CORRECT_S: f64 = 10.0;
/// Smoothing of the level per 10 ms block (about a second)
const SMOOTH: f64 = 0.01;
const BLOCK: Duration = Duration::from_millis(10);
/// As the tone thread: further behind than this, the clock restarts
const MAX_LAG: Duration = Duration::from_millis(200);

/// The received audio waiting for the source
#[derive(Debug)]
pub(crate) struct Feed {
    /// The received rate (0: nothing received yet)
    rate: u32,
    /// Counts up when the received format changes or the feed is cleared:
    /// the reader starts over
    generation: u64,
    queue: VecDeque<[f32; 2]>,
    /// Sources reading it
    readers: usize,
}

impl Feed {
    pub(crate) const fn new() -> Feed {
        Feed { rate: 0, generation: 0, queue: VecDeque::new(), readers: 0 }
    }

    fn push(&mut self, rate: u32, samples: &[i16]) {
        if self.readers == 0 || rate == 0 {
            self.queue.clear();
            return;
        }
        if rate != self.rate {
            self.rate = rate;
            self.generation += 1;
            self.queue.clear();
        }
        let scale = 1.0 / 32768.0;
        self.queue
            .extend(samples.as_chunks::<2>().0.iter().map(|&[l, r]| [f32::from(l) * scale, f32::from(r) * scale]));
        // A reader that stopped taking (it ends): never more than a second
        let max = rate as usize;
        if self.queue.len() > max {
            let extra = self.queue.len() - max;
            self.queue.drain(..extra);
        }
    }

    fn clear(&mut self) {
        self.rate = 0;
        self.generation += 1;
        self.queue.clear();
    }
}

static FEED: Mutex<Feed> = Mutex::new(Feed::new());

fn feed() -> std::sync::MutexGuard<'static, Feed> {
    FEED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Decoded audio from the A2DP sink tool: interleaved 16-bit stereo at
/// `rate`. Kept only while a source reads it.
pub fn push(rate: u32, samples: &[i16]) {
    feed().push(rate, samples);
}

/// The received stream ended or changed (the tool was turned off, another
/// codec): the source plays silence until audio comes again
pub fn clear() {
    feed().clear();
}

/// A stream's source reads the received audio
pub fn in_use() -> bool {
    feed().readers > 0
}

/// What one block delivered
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Block {
    /// Received audio (the rest of the block, after a dry queue, is zeros)
    Audio,
    /// Nothing received: silence
    Silence,
}

/// Counts for the log at the end
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Counts {
    /// The queue ran dry while playing
    pub underruns: u64,
    /// Frames dropped from a queue far above the target
    pub dropped: u64,
}

/// Takes the feed's audio block by block at the stream's rate
#[derive(Debug)]
pub(crate) struct Reader {
    out_rate: u32,
    /// The feed's generation the state below is for
    generation: Option<u64>,
    in_rate: u32,
    /// Received frames taken from the feed; `local[0]` is the frame before
    /// `pos` rounded down (the interpolation's history)
    local: Vec<[f32; 2]>,
    /// Read position in `local`, in received frames
    pos: f64,
    /// Waiting for the target level before playing
    primed: bool,
    /// The level, smoothed (received frames)
    smoothed: f64,
    pub counts: Counts,
}

impl Reader {
    pub fn new(out_rate: u32) -> Reader {
        Reader {
            out_rate,
            generation: None,
            in_rate: 0,
            local: Vec::new(),
            pos: 1.0,
            primed: false,
            smoothed: 0.0,
            counts: Counts::default(),
        }
    }

    fn target(&self) -> f64 {
        f64::from(self.in_rate) * f64::from(TARGET_MS) / 1000.0
    }

    /// The level: received frames not played yet
    fn level(&self) -> f64 {
        (self.local.len() as f64 - self.pos).max(0.0)
    }

    /// The conversion ratio's correction for the received clock
    fn adjust(&self) -> f64 {
        if self.in_rate == 0 {
            return 0.0;
        }
        let error_s = (self.smoothed - self.target()) / f64::from(self.in_rate);
        (error_s / CORRECT_S).clamp(-MAX_ADJUST, MAX_ADJUST)
    }

    /// The next block: `out` is stereo f32 frames at the stream's rate
    pub fn block(&mut self, feed: &mut Feed, out: &mut [[f32; 2]]) -> Block {
        if self.generation != Some(feed.generation) {
            self.generation = Some(feed.generation);
            self.in_rate = feed.rate;
            self.local.clear();
            self.local.push([0.0; 2]);
            self.pos = 1.0;
            self.primed = false;
        }
        self.local.extend(feed.queue.drain(..));
        out.fill([0.0; 2]);
        if self.in_rate == 0 {
            return Block::Silence;
        }
        let target = self.target();
        let level = self.level();
        if !self.primed {
            if level < target {
                return Block::Silence;
            }
            self.primed = true;
            self.smoothed = level;
        }
        // Far above the target (a burst after a stall): down to it at once
        let excess = level - target - f64::from(self.in_rate) * f64::from(EXCESS_MS) / 1000.0;
        if excess > 0.0 {
            let drop = (level - target) as usize;
            self.pos += drop as f64;
            self.counts.dropped += drop as u64;
            self.smoothed = self.level();
        }
        self.smoothed += SMOOTH * (self.level() - self.smoothed);
        let step = f64::from(self.in_rate) / f64::from(self.out_rate) * (1.0 + self.adjust());
        let mut produced = 0;
        for o in out.iter_mut() {
            let i = self.pos as usize;
            if i + 2 >= self.local.len() {
                break;
            }
            let t = (self.pos - i as f64) as f32;
            let (a, b, c, d) = (self.local[i - 1], self.local[i], self.local[i + 1], self.local[i + 2]);
            for ch in 0..2 {
                o[ch] = cubic(a[ch], b[ch], c[ch], d[ch], t);
            }
            self.pos += step;
            produced += 1;
        }
        if produced < out.len() {
            // Dry: what is left waits for the target level again
            self.counts.underruns += 1;
            self.primed = false;
        }
        // Keep one frame before the read position
        let keep_from = (self.pos as usize).saturating_sub(1).min(self.local.len());
        self.local.drain(..keep_from);
        self.pos -= keep_from as f64;
        if produced == 0 { Block::Silence } else { Block::Audio }
    }
}

/// Catmull-Rom between `b` (t = 0) and `c` (t = 1)
fn cubic(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    let t2 = t * t;
    let t3 = t2 * t;
    0.5 * ((2.0 * b) + (c - a) * t + (2.0 * a - 5.0 * b + 4.0 * c - d) * t2 + (3.0 * b - a - 3.0 * c + d) * t3)
}

pub(crate) fn format(rate: u32) -> Format {
    Format { sample_rate: rate, channels: 2, sample_format: SampleFormat::F32 }
}

/// Counts the thread as a reader while it runs
struct ReaderGuard;

impl ReaderGuard {
    fn new() -> ReaderGuard {
        feed().readers += 1;
        ReaderGuard
    }
}

impl Drop for ReaderGuard {
    fn drop(&mut self) {
        let mut f = feed();
        f.readers = f.readers.saturating_sub(1);
        if f.readers == 0 {
            f.queue.clear();
        }
    }
}

/// Body of the source's thread: blocks of 10 ms at `rate`, paced in real
/// time
pub(crate) fn run(rate: u32, mut sink: Box<dyn Sink>, shared: Arc<Shared>) {
    let _mmcss = crate::register_mmcss();
    let _reader = ReaderGuard::new();
    let fmt = format(rate);
    let frames = (rate / 100) as usize;
    let mut reader = Reader::new(rate);
    let mut block = vec![[0.0f32; 2]; frames];
    let mut bytes = vec![0u8; frames * fmt.bytes_per_frame()];
    let mut next = Instant::now();
    tracing::info!("audio source: Bluetooth receive at {rate} Hz");
    let started = Instant::now();
    while !shared.stop.load(Ordering::Acquire) {
        let dry = reader.counts.underruns;
        let got = reader.block(&mut feed(), &mut block);
        // The first few, for the log: when the received audio ran dry
        if reader.counts.underruns > dry && reader.counts.underruns <= 5 {
            tracing::info!("audio source: Bluetooth receive ran dry {:.1} s in", started.elapsed().as_secs_f64());
        }
        match got {
            Block::Audio => {
                for (dst, s) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(block.iter().flatten()) {
                    *dst = s.to_le_bytes();
                }
                sink.audio(&bytes, frames, fmt);
                shared.frames.fetch_add(frames as u64, Ordering::Relaxed);
            }
            Block::Silence => {
                sink.silence(frames, fmt);
                shared.silence_frames.fetch_add(frames as u64, Ordering::Relaxed);
                shared.filled_frames.fetch_add(frames as u64, Ordering::Relaxed);
            }
        }
        next += BLOCK;
        let now = Instant::now();
        if now < next {
            thread::sleep(next - now);
        } else if now - next > MAX_LAG {
            next = now;
        }
    }
    tracing::info!(
        "audio source: Bluetooth receive stopped: {} underruns, {} frames dropped",
        reader.counts.underruns,
        reader.counts.dropped
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(rate: u32, hz: f64, from: usize, n: usize) -> Vec<i16> {
        (from..from + n)
            .flat_map(|i| {
                let v = (0.5 * (std::f64::consts::TAU * hz * i as f64 / f64::from(rate)).sin() * 32767.0) as i16;
                [v, -v]
            })
            .collect()
    }

    fn feed_with_reader() -> Feed {
        let mut f = Feed::new();
        f.readers = 1;
        f
    }

    /// Rising zero crossings of the left channel per second
    fn frequency(xs: &[[f32; 2]], rate: u32) -> f64 {
        let c = xs.windows(2).filter(|w| w[0][0] < 0.0 && w[1][0] >= 0.0).count();
        c as f64 * f64::from(rate) / xs.len() as f64
    }

    #[test]
    fn nothing_is_kept_without_a_reader() {
        let mut f = Feed::new();
        f.push(48_000, &tone(48_000, 1000.0, 0, 480));
        assert!(f.queue.is_empty());
    }

    #[test]
    fn silence_until_the_target_level_then_the_audio() {
        let mut f = feed_with_reader();
        let mut r = Reader::new(48_000);
        let mut out = vec![[0.0; 2]; 480];
        assert_eq!(r.block(&mut f, &mut out), Block::Silence);
        f.push(48_000, &tone(48_000, 1000.0, 0, 480 * 4));
        // 40 ms: below the target
        assert_eq!(r.block(&mut f, &mut out), Block::Silence);
        f.push(48_000, &tone(48_000, 1000.0, 480 * 4, 480 * 6));
        assert_eq!(r.block(&mut f, &mut out), Block::Audio);
        assert!(out.iter().any(|s| s[0].abs() > 0.4));
        // Left and right as received
        assert!(out.iter().all(|s| (s[0] + s[1]).abs() < 1e-3));
    }

    #[test]
    fn another_rate_is_converted_and_keeps_its_frequency() {
        for (from, to) in [(44_100, 48_000), (48_000, 44_100), (48_000, 48_000), (44_100, 24_000), (16_000, 48_000)] {
            let mut f = feed_with_reader();
            let mut r = Reader::new(to);
            let block_in = from as usize / 100;
            let mut out = vec![[0.0; 2]; to as usize / 100];
            let mut all = Vec::new();
            let mut sent = 0;
            for _ in 0..300 {
                f.push(from, &tone(from, 1000.0, sent, block_in));
                sent += block_in;
                if r.block(&mut f, &mut out) == Block::Audio {
                    all.extend_from_slice(&out);
                }
            }
            let hz = frequency(&all[to as usize / 10..], to);
            assert!((hz - 1000.0).abs() < 5.0, "{from} -> {to}: {hz} Hz");
            let peak = all.iter().fold(0f32, |m, s| m.max(s[0].abs()));
            assert!((peak - 0.5).abs() < 0.02, "{from} -> {to}: peak {peak}");
            assert_eq!(r.counts, Counts::default(), "{from} -> {to}");
        }
    }

    #[test]
    fn a_faster_or_slower_received_clock_is_followed() {
        // The phone's clock 0.1 % off either way (far more than a real
        // one): the level stays near the target for minutes, nothing runs
        // dry or is dropped
        for ppm in [1000i64, -1000] {
            let mut f = feed_with_reader();
            let mut r = Reader::new(48_000);
            let mut out = vec![[0.0; 2]; 480];
            let mut sent = 0usize;
            let mut owed = 0.0f64;
            for _ in 0..30_000 {
                owed += 480.0 * (1.0 + ppm as f64 / 1e6);
                let n = owed as usize;
                owed -= n as f64;
                f.push(48_000, &tone(48_000, 1000.0, sent, n));
                sent += n;
                r.block(&mut f, &mut out);
            }
            assert_eq!(r.counts, Counts::default(), "{ppm} ppm");
            let level_ms = r.level() * 1000.0 / 48_000.0;
            assert!((level_ms - f64::from(TARGET_MS)).abs() < 25.0, "{ppm} ppm: {level_ms} ms");
        }
    }

    #[test]
    fn bursts_are_absorbed() {
        // 20 ms packets, two at a time every 40 ms
        let mut f = feed_with_reader();
        let mut r = Reader::new(48_000);
        let mut out = vec![[0.0; 2]; 480];
        let mut sent = 0;
        for i in 0..2_000 {
            if i % 4 == 0 {
                f.push(48_000, &tone(48_000, 1000.0, sent, 1920));
                sent += 1920;
            }
            r.block(&mut f, &mut out);
        }
        assert_eq!(r.counts, Counts::default());
    }

    #[test]
    fn a_dry_queue_is_silence_then_primes_again() {
        let mut f = feed_with_reader();
        let mut r = Reader::new(48_000);
        let mut out = vec![[0.0; 2]; 480];
        f.push(48_000, &tone(48_000, 1000.0, 0, 4800));
        let mut audio = 0;
        for _ in 0..20 {
            if r.block(&mut f, &mut out) == Block::Audio {
                audio += 1;
            }
        }
        assert!((9..=10).contains(&audio), "{audio}");
        assert_eq!(r.counts.underruns, 1);
        // Less than the target: still silence
        f.push(48_000, &tone(48_000, 1000.0, 0, 480));
        assert_eq!(r.block(&mut f, &mut out), Block::Silence);
    }

    #[test]
    fn a_big_burst_is_cut_to_the_target() {
        let mut f = feed_with_reader();
        let mut r = Reader::new(48_000);
        let mut out = vec![[0.0; 2]; 480];
        f.push(48_000, &tone(48_000, 1000.0, 0, 4800));
        r.block(&mut f, &mut out);
        f.push(48_000, &tone(48_000, 1000.0, 4800, 24_000));
        r.block(&mut f, &mut out);
        assert!(r.counts.dropped > 0);
        let level_ms = r.level() * 1000.0 / 48_000.0;
        assert!(level_ms < f64::from(TARGET_MS) + 15.0, "{level_ms}");
    }

    #[test]
    fn a_new_format_starts_over() {
        let mut f = feed_with_reader();
        let mut r = Reader::new(48_000);
        let mut out = vec![[0.0; 2]; 480];
        f.push(48_000, &tone(48_000, 1000.0, 0, 9600));
        assert_eq!(r.block(&mut f, &mut out), Block::Audio);
        f.push(44_100, &tone(44_100, 1000.0, 0, 441));
        assert_eq!(r.block(&mut f, &mut out), Block::Silence);
        f.clear();
        assert_eq!(r.block(&mut f, &mut out), Block::Silence);
        assert!(r.local.len() <= 1);
    }
}
