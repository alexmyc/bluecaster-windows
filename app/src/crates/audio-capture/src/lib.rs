//! Audio sources for BlueCaster: WASAPI loopback of the default output device
//! or a chosen one (virtual or output device mode), per-application loopback, and the
//! test tone; plus the device list, endpoint volume and app list the UI and
//! core need around them.
//!
//! Port of v1's wasapi_capture, audio_device_enum, app_audio, test_tone and
//! capture_mode. The sources deliver audio in their native format
//! ([`Format`]: F32, I16 or I32, any channel count) on a capture thread
//! running at MMCSS "Audio" priority; the pipeline converts and downmixes.
//! All `unsafe` Win32/COM code lives in `win-sys` or the `wasapi` crate.

#![forbid(unsafe_code)]

mod apps;
mod devices;
mod format;
mod gaps;
mod loopback;
mod mixer;
pub mod received;
mod remote;
mod silence;
mod tone;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

pub use apps::{
    APP_CAPTURE_MIN_BUILD, AudioApp, app_capture_supported, audio_apps, find_process, process_exited, windows_build,
};
pub use devices::{
    AudioHygieneStatus, DeviceInfo, EndpointVolume, HiFiPolicyReport, MixFormat, RenderEndpointSummary,
    SHARED_LIMITER_HEADROOM_SCALAR, STANDBY_VIRTUAL_ENDPOINT_NAME, VB_CABLE_TARGET_LATENCY_SAMPLES, VB_CABLE_TARGET_SR,
    VIRTUAL_ADAPTER_BRAND, activate_vb_cable_16ch, all_render_endpoints, audio_hygiene_audit,
    cap_endpoint_sessions_for_limiter, capture_devices, configure_endpoint_hifi_policy, configure_vb_cable_low_latency,
    deactivate_vb_cable_16ch_for_idle, default_capture_device, default_render_device,
    ensure_inferior_cable_input_hidden, find_vb_cable_16ch_endpoint, format_dynamic_endpoint_name,
    is_any_vb_cable_endpoint, is_any_vb_cable_id, is_inferior_vb_cable_input, is_vb_cable_16ch, is_vb_cable_16ch_id,
    mic_capture_active, mic_recorders, mix_format, mix_rate, paired_capture_device, pick_non_virtual_fallback_id,
    pick_non_virtual_fallback_render_device, pick_vb_cable_16ch, prestage_vb_cable_16ch,
    prestage_vb_cable_16ch_preserving_default, read_vb_cable_latency_config, render_devices,
    restore_endpoint_sessions_volume, set_default_capture_device, set_default_render_device,
    set_device_stereo_24bit_48khz, set_endpoint_friendly_name, set_endpoint_visibility,
};
pub use format::{DEFAULT_RATE, Format, SampleFormat};
pub use mixer::{MixerApp, SYSTEM_SOUNDS, mixer_apps, set_mixer_app};
pub use remote::{
    AgentChannel, CAPTURE_RING_BYTES, CaptureAgent, CaptureWireError, CaptureWorker, Link, capture_agent_in_use,
    use_capture_agent, valid_channel,
};
pub use test_signal as signal;
pub use tone::RIGHT_HZ as TEST_TONE_RIGHT_HZ;
pub use tone::{AMPLITUDE as TEST_TONE_AMPLITUDE, LEFT_HZ as TEST_TONE_LEFT_HZ};
pub use tone::{QUAD_HZ as TEST_TONE_QUAD_HZ, set_quad as set_test_tone_quad};
pub use win_sys::audio_policy::{EndpointRole, EndpointVolumeWatch, VolumeNotify};

/// Where the audio comes from (v1 CaptureMode, plus the test tone)
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Source {
    /// Loopback of the default render device (Console role), as it is when
    /// the capture is opened. A later change of the default device is not
    /// followed; reopen to follow it.
    SystemLoopback,
    /// Loopback of this render endpoint (virtual or output device mode)
    RenderDevice { id: String },
    /// Process loopback of this process and its child processes (Windows
    /// build >= [`APP_CAPTURE_MIN_BUILD`]). Float stereo at the requested
    /// rate (48 kHz by default), converted by Windows.
    Application { process_id: u32 },
    /// This capture endpoint (a microphone, line in or a cable's recording
    /// side), recorded as it is: Windows' recording level is in the audio
    CaptureDevice { id: String },
    /// 1 kHz left / 1.5 kHz right, amplitude 0.5, f32 stereo, 10 ms blocks,
    /// paced in real time (48 kHz unless a rate is given)
    TestTone,
    /// A test signal ([`signal::Signal`] in its text form) in place of the
    /// tone, delivered the same way
    Signal { text: String },
    /// Bluetooth receive (developer mode): what the A2DP sink tool decodes
    /// ([`received`]), f32 stereo at the requested rate, 10 ms blocks,
    /// silence while nothing comes. Always opened in this process.
    Received,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct CaptureOptions {
    /// Capture at this rate instead of the device's mix rate (WASAPI
    /// resamples); for Application capture and the test tone, their rate.
    /// None = the device rate, or 48 kHz where there is none.
    pub preferred_rate: Option<u32>,
    /// Deliver silence ([`Sink::silence`]) while a loopback source plays
    /// nothing, so the stream keeps flowing. Without it a silent device
    /// delivers nothing at all.
    pub fill_silence: bool,
    /// A recording device as it is: a raw stream, past Windows' processing
    /// (noise suppression, levelling), where the device allows it. For
    /// measurements.
    #[serde(default)]
    pub raw: bool,
    /// The silence fill runs half a device period behind (developer mode):
    /// the first packet after a silent stretch holds the period before it,
    /// which a fill up to the moment has covered already
    #[serde(default)]
    pub silence_behind: bool,
}

/// Receives the audio. Called on the capture thread, which runs at MMCSS
/// "Audio" priority: must be cheap (it copies into a lock-free ring) and
/// must not block.
pub trait Sink: Send + 'static {
    /// Captured audio: `frames` frames of `format`, interleaved
    fn audio(&mut self, data: &[u8], frames: usize, format: Format);
    /// `frames` frames of silence the source synthesised because nothing was
    /// playing (only with fill_silence). Separate so the caller can tell real
    /// audio from fill (AVRCP playback status uses "audio arrives = playing").
    fn silence(&mut self, frames: usize, format: Format);
    /// Windows reported a gap in the captured audio (a data discontinuity,
    /// not the expected ones right after the start), before the packet that
    /// follows it. `lost_frames`: how much audio the gap took, when the
    /// device position tells (None: not known).
    fn discontinuity(&mut self, lost_frames: Option<u64>) {
        let _ = lost_frames;
    }
}

/// Why a running capture ended on its own (see [`Running::ended`])
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndReason {
    /// The device was removed or disabled, or its format changed
    /// (AUDCLNT_E_DEVICE_INVALIDATED)
    DeviceInvalidated,
    /// The captured application exited
    ProcessExited,
    /// The Windows audio service stopped (AUDCLNT_E_SERVICE_NOT_RUNNING)
    ServiceStopped,
    /// Another capture error (HRESULT, 0 if none)
    Error(u32),
    /// The sink panicked
    Panicked,
    /// The session agent that ran the source was lost (see
    /// [`use_capture_agent`]); opening the source again uses the next one
    AgentLost,
}

#[derive(Debug, thiserror::Error)]
pub enum CaptureError {
    #[error("no audio output device")]
    NoDevice,
    #[error("audio output device not found: {0}")]
    DeviceNotFound(String),
    #[error("application capture needs Windows 10 2004 (build {APP_CAPTURE_MIN_BUILD}) or later; this is build {0}")]
    UnsupportedBuild(u32),
    #[error("process {0} is not running")]
    ProcessNotFound(u32),
    #[error("activating the audio client failed: HRESULT 0x{hresult:08x} ({message})")]
    Activation { hresult: u32, message: String },
    #[error("unsupported audio format: {0}")]
    UnsupportedFormat(String),
    #[error("{context} failed: HRESULT 0x{hresult:08x} ({message})")]
    Windows { context: &'static str, hresult: u32, message: String },
    #[error("{context} failed: {message}")]
    Wasapi { context: &'static str, message: String },
    #[error("{0} timed out")]
    Timeout(&'static str),
    #[error("cannot start the capture thread: {0}")]
    Thread(String),
    #[error("the capture thread stopped unexpectedly")]
    ThreadGone,
    /// A test signal whose text does not parse
    #[error("test signal: {0}")]
    Signal(String),
    /// The capture agent failed (it did not start, answer or stay)
    #[error("capture agent: {0}")]
    Agent(String),
    /// An error the capture agent's source reported, as its text
    #[error("{message}")]
    Remote { hresult: Option<u32>, message: String },
}

const AUDCLNT_E_DEVICE_IN_USE: u32 = 0x8889_000A;

impl CaptureError {
    /// The Windows error code behind this error, if there is one
    pub fn hresult(&self) -> Option<u32> {
        match self {
            CaptureError::Activation { hresult, .. } | CaptureError::Windows { hresult, .. } => Some(*hresult),
            CaptureError::Remote { hresult, .. } => *hresult,
            _ => None,
        }
    }

    /// Another app plays to the device in exclusive mode
    /// (AUDCLNT_E_DEVICE_IN_USE). That audio bypasses Windows' mixer, so no
    /// loopback capture can record it.
    pub fn in_exclusive_use(&self) -> bool {
        self.hresult() == Some(AUDCLNT_E_DEVICE_IN_USE)
    }

    pub(crate) fn windows(context: &'static str, code: i32, message: String) -> CaptureError {
        CaptureError::Windows { context, hresult: code as u32, message }
    }

    pub(crate) fn from_wasapi(context: &'static str, e: wasapi::WasapiError) -> CaptureError {
        match e {
            wasapi::WasapiError::Windows(w) => Self::windows(context, w.code().0, w.message()),
            other => CaptureError::Wasapi { context, message: other.to_string() },
        }
    }

    pub(crate) fn activation(e: &wasapi::WasapiError) -> CaptureError {
        match e {
            wasapi::WasapiError::Windows(w) => {
                CaptureError::Activation { hresult: w.code().0 as u32, message: w.message() }
            }
            other => CaptureError::Activation { hresult: 0, message: other.to_string() },
        }
    }
}

/// State shared between a capture thread and its [`Running`]
#[derive(Debug, Default)]
pub(crate) struct Shared {
    stop: AtomicBool,
    ended: AtomicBool,
    end_reason: OnceLock<EndReason>,
    frames: AtomicU64,
    silence_frames: AtomicU64,
    discontinuities: AtomicU64,
    /// Frames lost in those discontinuities, where the device position told
    lost_frames: AtomicU64,
    /// Of `silence_frames`: what the silence fill added because no packet
    /// came (not the packets the engine flagged as silent)
    filled_frames: AtomicU64,
    /// Longest wait between two captured packets since the owner last
    /// took it (µs)
    packet_gap_us: AtomicU64,
}

impl Shared {
    fn end(&self, reason: EndReason) {
        let _ = self.end_reason.set(reason);
        self.ended.store(true, Ordering::Release);
    }
}

/// Marks the capture as ended if its thread unwinds (a panicking sink), so
/// the owner notices instead of waiting for audio that never comes
struct PanicGuard(Arc<Shared>);

impl Drop for PanicGuard {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.end(EndReason::Panicked);
        }
    }
}

/// MMCSS "Pro Audio" (with `AVRT_PRIORITY_HIGH`) for the calling WASAPI capture
/// thread so system/gaming CPU spikes never cause 10+ ms capture packet gaps;
/// falls back cleanly to "Audio" if Pro Audio is unavailable.
pub(crate) fn register_mmcss() -> Option<win_sys::mmcss::MmcssGuard> {
    match win_sys::mmcss::MmcssGuard::register(win_sys::mmcss::MmcssTask::ProAudio) {
        Ok(g) => {
            tracing::info!("audio capture: MMCSS Pro Audio (task {})", g.task_index());
            Some(g)
        }
        Err(_) => match win_sys::mmcss::MmcssGuard::register(win_sys::mmcss::MmcssTask::Audio) {
            Ok(g) => {
                tracing::info!("audio capture: MMCSS Audio (task {})", g.task_index());
                Some(g)
            }
            Err(e) => {
                tracing::warn!("audio capture: MMCSS registration failed: {e}");
                None
            }
        },
    }
}

enum Backend {
    Loopback(loopback::Opened),
    /// The test tone, or a test signal in its place
    Tone(Option<signal::Signal>),
    /// Opened in the session agent (another process)
    Remote(Box<dyn AgentChannel>),
    /// Bluetooth receive
    Received,
}

/// An opened source, not started yet: the format is known, nothing is
/// delivered. Dropping it closes the source.
pub struct Capture {
    format: Format,
    channel_mask: u32,
    backend: Option<Backend>,
}

impl Capture {
    /// Opens `source`: in the session agent once one is installed
    /// ([`use_capture_agent`]), else in this process
    pub fn open(source: &Source, options: &CaptureOptions) -> Result<Capture, CaptureError> {
        // The received audio is decoded in this process
        if let Some(agent) = remote::agent().filter(|_| *source != Source::Received) {
            let (format, channel_mask, channel) = agent.open(source, options)?;
            return Ok(Capture { format, channel_mask, backend: Some(Backend::Remote(channel)) });
        }
        Capture::open_local(source, options)
    }

    /// Opens `source` in this process, whether or not an agent is installed
    pub fn open_local(source: &Source, options: &CaptureOptions) -> Result<Capture, CaptureError> {
        let (format, channel_mask, backend) = match source {
            Source::SystemLoopback => {
                let o = loopback::Opened::open(loopback::Target::Device(None), options)?;
                (o.format, o.channel_mask, Backend::Loopback(o))
            }
            Source::RenderDevice { id } => {
                if id.is_empty() {
                    return Err(CaptureError::DeviceNotFound(String::new()));
                }
                let o = loopback::Opened::open(loopback::Target::Device(Some(id.clone())), options)?;
                (o.format, o.channel_mask, Backend::Loopback(o))
            }
            Source::Application { process_id } => {
                let o = loopback::Opened::open(loopback::Target::Process(*process_id), options)?;
                (o.format, o.channel_mask, Backend::Loopback(o))
            }
            Source::CaptureDevice { id } => {
                if id.is_empty() {
                    return Err(CaptureError::DeviceNotFound(String::new()));
                }
                let o = loopback::Opened::open(loopback::Target::Input(id.clone()), options)?;
                (o.format, o.channel_mask, Backend::Loopback(o))
            }
            Source::TestTone => {
                let rate = options.preferred_rate.filter(|&r| r >= 100).unwrap_or(DEFAULT_RATE);
                tracing::debug!("audio source: test tone, requested {:?}, using {rate} Hz", options.preferred_rate);
                let mask = if tone::quad() { tone::QUAD_MASK } else { loopback::STEREO_MASK };
                (tone::format(rate), mask, Backend::Tone(None))
            }
            Source::Signal { text } => {
                let s = signal::Signal::parse(text).map_err(CaptureError::Signal)?;
                let rate = options.preferred_rate.filter(|&r| r >= 1000).unwrap_or(DEFAULT_RATE);
                tracing::debug!(
                    "audio source: test signal {s}, requested {:?}, using {rate} Hz",
                    options.preferred_rate
                );
                let fmt = Format { sample_rate: rate, channels: 2, sample_format: SampleFormat::F32 };
                (fmt, loopback::STEREO_MASK, Backend::Tone(Some(s)))
            }
            Source::Received => {
                let rate = options.preferred_rate.filter(|&r| r >= 8000).unwrap_or(DEFAULT_RATE);
                (received::format(rate), loopback::STEREO_MASK, Backend::Received)
            }
        };
        Ok(Capture { format, channel_mask, backend: Some(backend) })
    }

    /// A source the session agent opened ([`CaptureAgent::open`]), not
    /// started yet. `channel_mask`: as [`Capture::channel_mask`].
    pub fn from_agent(format: Format, channel_mask: u32, channel: Box<dyn AgentChannel>) -> Capture {
        Capture { format, channel_mask, backend: Some(Backend::Remote(channel)) }
    }

    /// The format the source will deliver
    pub fn format(&self) -> Format {
        self.format
    }

    /// The speakers of the delivered channels, in their interleaved order
    /// (WAVEFORMATEXTENSIBLE dwChannelMask bits; 0 = not stated)
    pub fn channel_mask(&self) -> u32 {
        self.channel_mask
    }

    /// Start delivering to `sink` on the capture thread
    pub fn start(mut self, sink: Box<dyn Sink>) -> Result<Running, CaptureError> {
        let format = self.format;
        let (thread, shared) = match self.backend.take().expect("backend present until start") {
            Backend::Loopback(o) => o.start(sink)?,
            Backend::Remote(channel) => return remote::start(channel, format, sink),
            Backend::Tone(signal) => {
                let shared = Arc::new(Shared::default());
                let thread_shared = shared.clone();
                let rate = format.sample_rate;
                match &signal {
                    Some(s) => tracing::info!("audio source: test signal {s} at {rate} Hz"),
                    None => tracing::info!("audio source: test tone at {rate} Hz"),
                }
                let thread = thread::Builder::new()
                    .name("test-tone".into())
                    .spawn(move || {
                        let _guard = PanicGuard(thread_shared.clone());
                        tone::run(rate, signal, sink, thread_shared)
                    })
                    .map_err(|e| CaptureError::Thread(e.to_string()))?;
                (thread, shared)
            }
            Backend::Received => {
                let shared = Arc::new(Shared::default());
                let thread_shared = shared.clone();
                let rate = format.sample_rate;
                let thread = thread::Builder::new()
                    .name("bt-receive".into())
                    .spawn(move || {
                        let _guard = PanicGuard(thread_shared.clone());
                        received::run(rate, sink, thread_shared)
                    })
                    .map_err(|e| CaptureError::Thread(e.to_string()))?;
                (thread, shared)
            }
        };
        Ok(Running { format, shared, thread: Some(thread), remote: None })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        if let Some(Backend::Loopback(o)) = self.backend.take() {
            o.close();
        }
    }
}

impl std::fmt::Debug for Capture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Capture").field("format", &self.format).finish()
    }
}

/// A started source: the capture thread is delivering to the sink.
/// Dropping it (or [`Running::stop`]) stops the thread and joins it.
#[derive(Debug)]
pub struct Running {
    format: Format,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    /// The agent's channel, closed after the pump thread is joined
    remote: Option<Box<dyn AgentChannel>>,
}

impl Running {
    /// Stop and join the capture thread
    pub fn stop(self) {}

    /// The source went away (app exited, device removed/invalidated); the
    /// thread has finished and nothing more will be delivered
    pub fn ended(&self) -> bool {
        self.shared.ended.load(Ordering::Acquire)
    }

    /// Why it ended, once [`Running::ended`] is true
    pub fn end_reason(&self) -> Option<EndReason> {
        self.shared.end_reason.get().copied()
    }

    pub fn format(&self) -> Format {
        self.format
    }

    /// Captured frames delivered through [`Sink::audio`] so far
    pub fn frames(&self) -> u64 {
        self.shared.frames.load(Ordering::Relaxed)
    }

    /// Fill frames delivered through [`Sink::silence`] so far
    pub fn silence_frames(&self) -> u64 {
        self.shared.silence_frames.load(Ordering::Relaxed)
    }

    /// Gaps WASAPI reported in the captured audio (data discontinuities,
    /// not counting the expected ones right after the start). v1 logged
    /// these from the capture thread; here the owner reads and logs them.
    pub fn discontinuities(&self) -> u64 {
        self.shared.discontinuities.load(Ordering::Relaxed)
    }

    /// Frames lost in [`Running::discontinuities`], from the device
    /// position (only the ones where it is reliable)
    pub fn lost_frames(&self) -> u64 {
        self.shared.lost_frames.load(Ordering::Relaxed)
    }

    /// Of [`Running::silence_frames`]: the silence the fill added because
    /// no packet came for two periods (a loopback capture whose device
    /// plays nothing, or a capture thread held back)
    pub fn filled_frames(&self) -> u64 {
        self.shared.filled_frames.load(Ordering::Relaxed)
    }

    /// The longest wait between two captured packets since the last call
    /// (zero for the test tone, which has no packets)
    pub fn take_packet_gap(&self) -> std::time::Duration {
        std::time::Duration::from_micros(self.shared.packet_gap_us.swap(0, Ordering::Relaxed))
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let started = std::time::Instant::now();
            // The thread notices within one period (≤ 100 ms)
            let _ = t.join();
            tracing::debug!(
                "audio capture: thread joined in {} ms, ended {:?}",
                started.elapsed().as_millis(),
                self.shared.end_reason.get()
            );
        }
        // Then the agent's channel (its capture stops there)
        drop(self.remote.take());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::Duration;

    #[derive(Default)]
    struct Counts {
        frames: usize,
        silence: usize,
        calls: usize,
        first: Vec<u8>,
    }

    struct TestSink(Arc<Mutex<Counts>>);

    impl Sink for TestSink {
        fn audio(&mut self, data: &[u8], frames: usize, format: Format) {
            assert_eq!(data.len(), frames * format.bytes_per_frame());
            let mut c = self.0.lock().unwrap();
            if c.calls == 0 {
                c.first = data.to_vec();
            }
            c.frames += frames;
            c.calls += 1;
        }
        fn silence(&mut self, frames: usize, _format: Format) {
            self.0.lock().unwrap().silence += frames;
        }
    }

    #[test]
    fn test_tone_runs_in_real_time() {
        let opts =
            CaptureOptions { preferred_rate: Some(44_100), fill_silence: false, raw: false, silence_behind: false };
        let cap = Capture::open(&Source::TestTone, &opts).unwrap();
        assert_eq!(cap.format(), Format { sample_rate: 44_100, channels: 2, sample_format: SampleFormat::F32 });
        let counts = Arc::new(Mutex::new(Counts::default()));
        let running = cap.start(Box::new(TestSink(counts.clone()))).unwrap();
        thread::sleep(Duration::from_millis(500));
        assert!(!running.ended());
        let frames = running.frames();
        running.stop();
        let c = counts.lock().unwrap();
        // One more block may arrive between reading the counter and stopping
        assert!(c.frames as u64 == frames || c.frames as u64 == frames + 441, "{} vs {frames}", c.frames);
        // 10 ms blocks of 441 frames, about 50 of them in 500 ms
        assert_eq!(c.frames % 441, 0);
        assert!((40..=60).contains(&c.calls), "{} blocks", c.calls);
        assert_eq!(c.silence, 0);
        // The first sample pair is sin(0) = 0 on both channels
        assert_eq!(&c.first[..8], &[0u8; 8]);
    }

    #[test]
    fn handles_move_between_threads() {
        // core opens a source on one thread and owns it from another
        fn send<T: Send>() {}
        send::<Capture>();
        send::<Running>();
        send::<CaptureError>();
    }

    #[test]
    fn test_tone_default_rate() {
        let cap = Capture::open(&Source::TestTone, &CaptureOptions::default()).unwrap();
        assert_eq!(cap.format().sample_rate, 48_000);
    }

    #[test]
    fn empty_device_id_is_rejected() {
        let err = Capture::open(&Source::RenderDevice { id: String::new() }, &CaptureOptions::default()).unwrap_err();
        assert!(matches!(err, CaptureError::DeviceNotFound(_)));
    }

    #[test]
    fn unknown_device_id_is_not_found() {
        let err = Capture::open(
            &Source::RenderDevice { id: "{0.0.0.00000000}.{00000000-0000-0000-0000-000000000000}".into() },
            &CaptureOptions::default(),
        )
        .unwrap_err();
        assert!(matches!(err, CaptureError::DeviceNotFound(_)), "{err}");
    }

    #[test]
    fn a_recording_device_needs_a_recording_id() {
        let open = |id: &str| Capture::open(&Source::CaptureDevice { id: id.into() }, &CaptureOptions::default());
        assert!(matches!(open("").unwrap_err(), CaptureError::DeviceNotFound(_)));
        let err = open("{0.0.1.00000000}.{00000000-0000-0000-0000-000000000000}").unwrap_err();
        assert!(matches!(err, CaptureError::DeviceNotFound(_)), "{err}");
        // An output device is not recorded from
        if let Some(output) = default_render_device() {
            let err = open(&output).unwrap_err();
            assert!(matches!(err, CaptureError::DeviceNotFound(_)), "{err}");
        }
    }

    #[test]
    fn missing_process_is_reported() {
        // PIDs are multiples of 4; this one is never in use
        let err = Capture::open(&Source::Application { process_id: 3 }, &CaptureOptions::default()).unwrap_err();
        assert!(matches!(err, CaptureError::ProcessNotFound(3) | CaptureError::UnsupportedBuild(_)), "{err}");
    }

    #[test]
    fn application_capture_ends_when_the_app_exits() {
        if !app_capture_supported() {
            return;
        }
        // A process without audio: the capture delivers only silence fill,
        // and ends once the process is gone
        // CREATE_NO_WINDOW: no terminal window pops up on the desktop
        let mut child = std::os::windows::process::CommandExt::creation_flags(
            std::process::Command::new("cmd").args(["/C", "ping -n 2 127.0.0.1 >NUL"]),
            0x0800_0000,
        )
        .spawn()
        .unwrap();
        let opts =
            CaptureOptions { preferred_rate: Some(44_100), fill_silence: true, raw: false, silence_behind: false };
        let cap = Capture::open(&Source::Application { process_id: child.id() }, &opts).unwrap();
        assert_eq!(cap.format(), Format { sample_rate: 44_100, channels: 2, sample_format: SampleFormat::F32 });
        let counts = Arc::new(Mutex::new(Counts::default()));
        let running = cap.start(Box::new(TestSink(counts.clone()))).unwrap();
        child.wait().unwrap();
        // Windows reports the exit late on a busy machine
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !running.ended() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(running.ended());
        assert_eq!(running.end_reason(), Some(EndReason::ProcessExited));
        // Something flowed all along. (Process loopback delivers zero-filled
        // packets, not flagged silent, even for an app that plays nothing,
        // so they count as audio; the fill covers any gap.)
        let c = counts.lock().unwrap();
        assert!(c.frames + c.silence > 0);
        assert_eq!(c.silence as u64, running.silence_frames());
        assert_eq!(c.frames as u64, running.frames());
    }

    #[test]
    fn error_codes() {
        let e = CaptureError::windows("x", 0x8889_0004u32 as i32, "gone".into());
        assert_eq!(e.hresult(), Some(0x8889_0004));
        assert!(e.to_string().contains("0x88890004"));
        assert_eq!(CaptureError::NoDevice.hresult(), None);
    }
}
