//! Developer > Measurements: the test signal that plays in place of the
//! test tone (`audio_capture::signal`), kept in measure_signal.txt. The
//! window saves WAV files of signals itself (test_signal::wav).
//!
//! Every stream whose source is the test tone (the CLI's --test-tone, the
//! Auracast tab's tone, the receiver test) plays the chosen signal instead.
//! The tone itself (or none chosen) keeps the plain test tone, including
//! the four-channel beeps of --test-tone-quad.

use std::path::Path;
use std::sync::Mutex;

use audio_capture::Source;
pub use audio_capture::signal::{Channels, Kind, Signal};

static SIGNAL: Mutex<Option<Signal>> = Mutex::new(None);

/// The test signal chosen (None: the test tone)
pub fn signal() -> Option<Signal> {
    *SIGNAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Choose the test signal; None or the tone: the test tone
pub fn set_signal(s: Option<Signal>) {
    *SIGNAL.lock().unwrap_or_else(|e| e.into_inner()) = s.filter(|s| *s != Signal::default());
}

/// What a stream of the test tone captures: the chosen signal or the tone
pub fn tone_source() -> Source {
    source_of(signal())
}

fn source_of(s: Option<Signal>) -> Source {
    // The "source" signal is the stream's own source (measure.play): a
    // stream of the test tone plays the tone
    match s.filter(|s| *s != Signal::default() && s.kind != Kind::Source) {
        Some(s) => Source::Signal { text: s.to_string() },
        None => Source::TestTone,
    }
}

/// The signal kept in `config`
fn read(config: &Path) -> Option<Signal> {
    let path = crate::paths::measure_signal_file(config);
    let text = std::fs::read_to_string(&path).ok()?;
    Signal::parse(&text).inspect_err(|e| tracing::warn!("measurements: {} not read ({e})", path.display())).ok()
}

/// Keep `s` in `config` (None or the tone: the file removed)
fn write(config: &Path, s: Option<Signal>) -> std::io::Result<()> {
    let path = crate::paths::measure_signal_file(config);
    match s.filter(|s| *s != Signal::default()) {
        Some(s) => win_sys::fs::write_atomic_str(&path, &s.to_string()),
        None => match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        },
    }
}

/// The signal kept in `config` chosen (at start)
pub fn load(config: &Path) {
    if let Some(s) = read(config) {
        tracing::info!("measurements: test signal {s}");
        set_signal(Some(s));
    }
}

/// Choose the test signal and keep it in `config` (None: the test tone)
pub fn choose(config: &Path, s: Option<Signal>) -> std::io::Result<()> {
    set_signal(s);
    write(config, s)
}

/// The second output of Measurements: the chosen signal played to a
/// Windows output device beside the stream, generated there at its rate
/// (in the session agent once one is installed), for a comparison
pub struct SecondOutput {
    id: String,
    channel: session_host::render::RenderChannel,
}

impl SecondOutput {
    /// Plays `signal` on the output device `id`. Not the stream's own
    /// source: there is none to play beside it.
    pub fn open(id: &str, signal: Signal) -> Result<SecondOutput, String> {
        if signal.kind == Kind::Source {
            return Err("the stream's own source plays in the stream only".into());
        }
        // The channel's PCM is not played: the format is a placeholder
        let format =
            audio_capture::Format { sample_rate: 48_000, channels: 1, sample_format: audio_capture::SampleFormat::I16 };
        let target =
            session_host::render::RenderTarget::Signal { device_id: id.to_string(), signal: signal.to_string() };
        let channel = session_host::render::open_render(format, target).map_err(|e| e.to_string())?;
        Ok(SecondOutput { id: id.to_string(), channel })
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn info(&self) -> ipc::MeasureSecondOutput {
        ipc::MeasureSecondOutput { id: self.id.clone(), ended: self.channel.ended() || self.channel.lost() }
    }
}

/// The recorder of Measurements: a recording device of Windows (a
/// microphone at the headphones) whose sound is kept as the output for
/// the window's spectrum and delay (pipeline::measure)
pub struct Recorder {
    id: String,
    running: audio_capture::Running,
}

/// A capture error's text without the device ID it may hold (it goes to
/// the log)
fn without_id(e: &audio_capture::CaptureError) -> String {
    match e {
        audio_capture::CaptureError::DeviceNotFound(_) => "recording device not found".into(),
        other => other.to_string(),
    }
}

impl Recorder {
    /// Records from the device `id` (in the session agent once one is
    /// installed) at its own rate
    pub fn open(id: &str) -> Result<Recorder, String> {
        let source = Source::CaptureDevice { id: id.to_string() };
        let options = audio_capture::CaptureOptions {
            preferred_rate: None,
            fill_silence: false,
            raw: true,
            silence_behind: false,
        };
        let capture = audio_capture::Capture::open(&source, &options).map_err(|e| without_id(&e))?;
        let f = capture.format();
        tracing::info!("measurements: recorder {} Hz, {} channel(s), {:?}", f.sample_rate, f.channels, f.sample_format);
        let sink = RecorderSink {
            keeper: pipeline::measure::Keeper::new(pipeline::measure::Side::Output),
            frames: Vec::new(),
        };
        let running = capture.start(Box::new(sink)).map_err(|e| without_id(&e))?;
        Ok(Recorder { id: id.to_string(), running })
    }

    pub fn info(&self) -> ipc::MeasureRecorder {
        let f = self.running.format();
        ipc::MeasureRecorder {
            id: self.id.clone(),
            rate: f.sample_rate,
            channels: f.channels,
            ended: self.running.ended(),
        }
    }

    pub fn stop(self) {
        self.running.stop();
    }
}

/// The recorder's capture: its first two channels (a mono device in both)
struct RecorderSink {
    keeper: pipeline::measure::Keeper,
    frames: Vec<[f32; 2]>,
}

impl audio_capture::Sink for RecorderSink {
    fn audio(&mut self, data: &[u8], frames: usize, format: audio_capture::Format) {
        let ch = usize::from(format.channels.max(1));
        let bps = format.sample_format.bytes_per_sample();
        let sample = |b: &[u8]| match format.sample_format {
            audio_capture::SampleFormat::F32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
            audio_capture::SampleFormat::I16 => f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0,
            audio_capture::SampleFormat::I32 => {
                (f64::from(i32::from_le_bytes([b[0], b[1], b[2], b[3]])) / 2_147_483_648.0) as f32
            }
        };
        self.frames.clear();
        for f in data.chunks_exact(ch * bps).take(frames) {
            let l = sample(&f[..bps]);
            let r = if ch > 1 { sample(&f[bps..2 * bps]) } else { l };
            self.frames.push([l, r]);
        }
        self.keeper.keep(format.sample_rate, &self.frames);
    }

    fn silence(&mut self, frames: usize, format: audio_capture::Format) {
        self.frames.clear();
        self.frames.resize(frames, [0.0; 2]);
        self.keeper.keep(format.sample_rate, &self.frames);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_chosen_signal_replaces_the_tone_and_is_kept_and_saved() {
        let dir = std::env::temp_dir().join(format!("bc-measure-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // (The process-wide choice is left alone: other tests stream the tone)
        let sweep = Signal::parse("sweep:20-20000:10,level=-18").unwrap();
        assert_eq!(source_of(Some(sweep)), Source::Signal { text: "sweep:20-20000:10,level=-18".into() });
        assert_eq!(source_of(None), Source::TestTone);
        assert_eq!(source_of(Some(Signal::default())), Source::TestTone);
        write(&dir, Some(sweep)).unwrap();
        assert_eq!(read(&dir), Some(sweep));
        // The tone is no signal: the file goes
        write(&dir, Some(Signal::default())).unwrap();
        assert!(!crate::paths::measure_signal_file(&dir).exists());
        assert_eq!(read(&dir), None);
        write(&dir, None).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }
}
