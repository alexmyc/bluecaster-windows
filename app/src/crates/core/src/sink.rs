//! The A2DP sink tool (developer mode): the PC as a Bluetooth speaker for a
//! phone or another PC. The stack side is bt_host's sink module; here the
//! media packets it queues are decoded (crate a2dp-sink) and played on a
//! Windows output through a render channel (session-host: in the session
//! agent when the core runs as a service, with the renderer's prefill as
//! the playout buffer and its drift control against the output's clock).
//!
//! One thread, "sink-decode", per run: it takes the packets, opens a new
//! decoder and render channel whenever the source configures a codec,
//! applies the source's absolute volume and reports the state (about once a
//! second, and on every change the stack reports) as
//! [`ServiceEvent::Sink`].
//!
//! While a stream's source is the received audio (Bluetooth receive,
//! `audio_capture::received`), the decoded audio goes to that stream
//! instead: the render channel is closed meanwhile (the PC does not also
//! play it, a second copy at another delay), and opens again once no
//! stream takes it.
//!
//! On a second adapter ([`SinkPlace::Adapter`]) the stack side runs in a
//! process of its own ([`crate::sink_child`]) and its packets come over a
//! pipe; decoding and output stay here.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use a2dp_sink::{Decoder, StreamFormat};
use audio_capture::{Format, SampleFormat};
use bt_host::BtHost;
use bt_host::sink::{SinkPacket, SinkSetup, SinkShared};
use codec::CodecKind;
use session_host::host::render::{RenderChannel, RenderTarget};

use crate::messages::Msg;
use crate::service::ServiceEvent;
use crate::sink_child::{ChildSpec, ChildTransport, SinkChild};

/// How long other devices can find the PC after the tool is turned on
pub const VISIBLE: Duration = Duration::from_secs(180);
/// The playout buffer: audio queued before an output starts playing
pub const PREFILL_MS: u32 = 150;
/// Media packets waiting for the decoder (a few seconds of any codec)
const QUEUE_PACKETS: usize = 512;
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// The render channel's counters: a request to the agent, not waited on long
const STATS_TIMEOUT: Duration = Duration::from_millis(200);
/// A render channel that did not open, or was lost: tried again after this
const REOPEN_EVERY: Duration = Duration::from_secs(1);

/// Where the tool receives: on the core's stack, or on an adapter of its own
/// in a process of its own ([`crate::sink_child`])
enum Origin {
    Stack(Arc<BtHost>),
    Child {
        child: Arc<SinkChild>,
        /// The adapter's instance ID (a virtual controller's address with
        /// the emulator)
        adapter: String,
        usb: bool,
    },
}

impl Origin {
    fn adapter(&self) -> &str {
        match self {
            Origin::Stack(_) => "",
            Origin::Child { adapter, .. } => adapter,
        }
    }
}

/// The tool's run while it is on
struct Run {
    origin: Origin,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<ipc::SinkState>>,
    /// The output asked for (the decode thread reads it at each new channel)
    output: Arc<Mutex<String>>,
    /// Set when the output changed: the channel opens again
    reopen: Arc<AtomicBool>,
    /// The codecs offered (others start the tool again)
    codecs: Vec<CodecKind>,
    /// The stack side's state and counters (the child's, as it reports them)
    shared: Arc<SinkShared>,
    thread: Option<JoinHandle<()>>,
}

impl Run {
    fn ended(&self) -> bool {
        self.thread.as_ref().is_none_or(|t| t.is_finished())
    }
}

/// The tool's place in the service
#[derive(Default)]
pub struct SinkTool {
    run: Mutex<Option<Run>>,
    /// One start at a time (a child's start takes seconds, without `run`
    /// locked meanwhile)
    starting: Mutex<()>,
    /// The adapter a child is being started on: the core's own stack keeps
    /// off it from the start
    reserved: Mutex<Option<String>>,
}

/// The tool's reception at one moment ([`SinkTool::reception`])
#[derive(Debug, Clone)]
pub struct Reception {
    /// Media packets and their bytes received since the tool was turned on
    pub packets: u64,
    pub bytes: u64,
    /// The source's link
    pub radio: bt_host::sink::SinkRadio,
    /// On the stack of the stream to headphones (not on an adapter of its own)
    pub same_adapter: bool,
    /// The state as last reported (about once a second)
    pub report: ipc::SinkState,
}

/// Where the tool receives (sink.start's `adapter`)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SinkPlace {
    /// On the core's stack, beside a stream to headphones
    #[default]
    Shared,
    /// On this adapter (its instance ID), in a process of its own
    Adapter(String),
}

impl SinkPlace {
    /// sink.start's `adapter` ("" the core's own)
    pub fn from_id(id: &str) -> SinkPlace {
        let id = id.trim();
        if id.is_empty() { SinkPlace::Shared } else { SinkPlace::Adapter(id.to_string()) }
    }
}

/// Where the decoded audio goes
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SinkOutput {
    /// A Windows output ("" the default one)
    Device(String),
    /// A stereo WAV file (the developer CLI, the emulator tests)
    Wav(std::path::PathBuf),
}

impl SinkOutput {
    fn target(&self) -> RenderTarget {
        match self {
            SinkOutput::Device(id) => RenderTarget::Endpoint { device_id: id.clone(), prefill_ms: PREFILL_MS },
            // BLUECASTER_SINK_PACED_WAV (the emulator tests): the file is
            // written as an output would play it, through the playout
            SinkOutput::Wav(path) if std::env::var_os("BLUECASTER_SINK_PACED_WAV").is_some() => {
                RenderTarget::PacedWav { path: path.clone(), prefill_ms: PREFILL_MS }
            }
            SinkOutput::Wav(path) => RenderTarget::Wav { path: path.clone() },
        }
    }

    fn id(&self) -> String {
        match self {
            SinkOutput::Device(id) => id.clone(),
            SinkOutput::Wav(_) => String::new(),
        }
    }
}

impl SinkTool {
    /// Turns the tool on with `host` (its stack), offering `codecs`, or
    /// changes the output of the one that runs (other codecs start it
    /// again). Err: the stack did not answer.
    pub fn start(
        &self,
        host: Arc<BtHost>,
        output: SinkOutput,
        codecs: Vec<CodecKind>,
        events: Sender<ServiceEvent>,
    ) -> Result<(), String> {
        let _one = self.starting.lock().unwrap_or_else(|e| e.into_inner());
        let mut slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(run) = slot.as_ref()
            && !run.ended()
            && run.codecs == codecs
            && matches!(&run.origin, Origin::Stack(h) if Arc::ptr_eq(h, &host))
        {
            run.set_output(&output);
            return Ok(());
        }
        if let Some(old) = slot.take() {
            stop_run(old);
        }
        let (tx, rx) = mpsc::sync_channel(QUEUE_PACKETS);
        let setup = SinkSetup { media: tx, visible: VISIBLE, codecs: codecs.clone() };
        let shared = host.sink_enable(setup).ok_or("the stack did not answer")?;
        let run = spawn_decode(Origin::Stack(host), Names::Stack, shared, rx, output, codecs, events)
            .map_err(|e| format!("cannot start the decode thread: {e}"))?;
        *slot = Some(run);
        Ok(())
    }

    /// Turns the tool on in a process of its own on the adapter `spec`
    /// names (developer mode: receiving and sending on two radios), or
    /// changes the output of the one that runs there. Err: why the adapter
    /// did not open. Other codecs ([`ChildSpec::codecs`]) start it again.
    pub fn start_child(&self, spec: ChildSpec, output: SinkOutput, events: Sender<ServiceEvent>) -> Result<(), Msg> {
        let _one = self.starting.lock().unwrap_or_else(|e| e.into_inner());
        let (adapter, usb) = match &spec.transport {
            ChildTransport::Usb(id) => (id.clone(), true),
            ChildTransport::Tcp(addr) => (addr.clone(), false),
        };
        let old = {
            let mut slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(run) = slot.as_ref()
                && !run.ended()
                && run.origin.adapter().eq_ignore_ascii_case(&adapter)
                && run.codecs == spec.codecs
            {
                run.set_output(&output);
                return Ok(());
            }
            slot.take()
        };
        if let Some(old) = old {
            stop_run(old);
        }
        if usb {
            *self.reserved.lock().unwrap_or_else(|e| e.into_inner()) = Some(adapter.clone());
        }
        let (tx, rx) = mpsc::sync_channel(QUEUE_PACKETS);
        let shared = Arc::new(SinkShared::default());
        let changed = {
            let events = Mutex::new(events.clone());
            Box::new(move || {
                let _ = events.lock().unwrap_or_else(|e| e.into_inner()).send(ServiceEvent::Sink);
            })
        };
        let started = SinkChild::start(&spec, shared.clone(), tx, changed);
        let result = started.and_then(|child| {
            let child = Arc::new(child);
            let origin = Origin::Child { child: child.clone(), adapter, usb };
            spawn_decode(origin, Names::Child(child), shared, rx, output, spec.codecs.clone(), events).map_err(|e| {
                tracing::warn!("A2DP sink: cannot start the decode thread: {e}");
                Msg::new("error.sink_adapter_unavailable")
            })
        });
        let r = result.map(|run| {
            *self.run.lock().unwrap_or_else(|e| e.into_inner()) = Some(run);
        });
        *self.reserved.lock().unwrap_or_else(|e| e.into_inner()) = None;
        r
    }

    /// Turns the tool off (nothing when it is off)
    pub fn stop(&self) {
        let _one = self.starting.lock().unwrap_or_else(|e| e.into_inner());
        let run = self.run.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(run) = run {
            stop_run(run);
        }
    }

    /// The USB adapter of the tool's own process while it runs or starts:
    /// the core's stack never opens it
    pub fn own_adapter(&self) -> Option<String> {
        if let Some(id) = self.reserved.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Some(id);
        }
        let slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref().filter(|r| !r.ended()).map(|r| &r.origin) {
            Some(Origin::Child { adapter, usb: true, child }) if child.running() => Some(adapter.clone()),
            _ => None,
        }
    }

    /// The process id of the tool's own process, while it runs
    pub fn child_pid(&self) -> Option<u32> {
        let slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        match slot.as_ref().filter(|r| !r.ended()).map(|r| &r.origin) {
            Some(Origin::Child { child, .. }) => Some(child.pid()),
            _ => None,
        }
    }

    /// The tool's state; None while it is off (also when its stack ended)
    pub fn status(&self) -> Option<ipc::SinkState> {
        let slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        let run = slot.as_ref().filter(|r| !r.ended())?;
        Some(run.report.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }

    /// The tool's reception for a link sample; None while it is off
    pub fn reception(&self) -> Option<Reception> {
        let slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        let run = slot.as_ref().filter(|r| !r.ended())?;
        Some(Reception {
            packets: run.shared.packets.load(Ordering::Relaxed),
            bytes: run.shared.bytes.load(Ordering::Relaxed),
            radio: run.shared.state().radio,
            same_adapter: matches!(run.origin, Origin::Stack(_)),
            report: run.report.lock().unwrap_or_else(|e| e.into_inner()).clone(),
        })
    }

    /// The tool runs on `host`
    pub fn runs_on(&self, host: &Arc<BtHost>) -> bool {
        let slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().is_some_and(|r| !r.ended() && matches!(&r.origin, Origin::Stack(h) if Arc::ptr_eq(h, host)))
    }

    /// The tool is on
    pub fn on(&self) -> bool {
        let slot = self.run.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_ref().is_some_and(|r| !r.ended())
    }
}

impl Run {
    /// Plays to `output` from now on
    fn set_output(&self, output: &SinkOutput) {
        let mut current = self.output.lock().unwrap_or_else(|e| e.into_inner());
        if *current != output.id() {
            tracing::info!("A2DP sink: another output");
            *current = output.id();
            self.reopen.store(true, Ordering::Release);
        }
    }
}

fn stop_run(mut run: Run) {
    match &run.origin {
        Origin::Stack(host) => host.sink_disable(),
        Origin::Child { child, .. } => child.stop(),
    }
    run.stop.store(true, Ordering::Release);
    if let Some(t) = run.thread.take() {
        let _ = t.join();
    }
}

/// The decode thread of a new run
fn spawn_decode(
    origin: Origin,
    names: Names,
    shared: Arc<SinkShared>,
    rx: Receiver<SinkPacket>,
    output: SinkOutput,
    codecs: Vec<CodecKind>,
    events: Sender<ServiceEvent>,
) -> std::io::Result<Run> {
    let stop = Arc::new(AtomicBool::new(false));
    let adapter = origin.adapter().to_string();
    let report = Arc::new(Mutex::new(ipc::SinkState {
        visible: true,
        output: output.id(),
        adapter: adapter.clone(),
        codecs: codecs.iter().map(|k| k.key().to_string()).collect(),
        ..Default::default()
    }));
    let out = Arc::new(Mutex::new(output.id()));
    let reopen = Arc::new(AtomicBool::new(false));
    let host = match &origin {
        Origin::Stack(h) => Some(h.clone()),
        Origin::Child { .. } => None,
    };
    let mut decode = Decode {
        host,
        names,
        adapter,
        shared: shared.clone(),
        rx,
        stop: stop.clone(),
        report: report.clone(),
        events,
        wav: match &output {
            SinkOutput::Wav(path) => Some(path.clone()),
            SinkOutput::Device(_) => None,
        },
        output: out.clone(),
        reopen: reopen.clone(),
        stream: None,
        generation: None,
        next_open: Instant::now(),
        window: Window::default(),
        remote_named: None,
        pcm: Vec::new(),
        bytes: Vec::new(),
    };
    let thread = std::thread::Builder::new().name("sink-decode".into()).spawn(move || decode.run())?;
    Ok(Run { origin, stop, report, output: out, reopen, codecs, shared, thread: Some(thread) })
}

/// Where the source's name comes from
enum Names {
    /// Asked of the core's stack
    Stack,
    /// The tool's own process asks its stack and reports it
    Child(Arc<SinkChild>),
}

/// What a second of packets carried
#[derive(Default)]
struct Window {
    started: Option<Instant>,
    bytes: u64,
}

/// The decoder and output of the configured stream
struct Stream {
    decoder: Decoder,
    channel: Option<RenderChannel>,
    format: StreamFormat,
}

struct Decode {
    /// The core's stack, when the tool runs on it
    host: Option<Arc<BtHost>>,
    names: Names,
    /// SinkState::adapter
    adapter: String,
    shared: Arc<SinkShared>,
    rx: Receiver<SinkPacket>,
    stop: Arc<AtomicBool>,
    report: Arc<Mutex<ipc::SinkState>>,
    events: Sender<ServiceEvent>,
    /// The CLI's WAV file instead of a Windows output
    wav: Option<std::path::PathBuf>,
    output: Arc<Mutex<String>>,
    reopen: Arc<AtomicBool>,
    stream: Option<Stream>,
    /// The configuration `stream` was made for
    generation: Option<u32>,
    next_open: Instant,
    window: Window,
    /// The device whose name was asked for
    remote_named: Option<[u8; 6]>,
    pcm: Vec<i16>,
    bytes: Vec<u8>,
}

impl Decode {
    fn run(&mut self) {
        let mut next_report = Instant::now();
        loop {
            if self.stop.load(Ordering::Acquire) {
                break;
            }
            match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(packet) => self.on_packet(packet),
                Err(RecvTimeoutError::Timeout) => {}
                // The stack ended (the tool was turned off, or the stack
                // stopped)
                Err(RecvTimeoutError::Disconnected) => break,
            }
            if self.reopen.swap(false, Ordering::AcqRel)
                && let Some(s) = self.stream.as_mut()
            {
                s.channel = None;
                self.next_open = Instant::now();
            }
            if Instant::now() >= next_report {
                next_report = Instant::now() + REPORT_EVERY;
                self.report();
            }
        }
        if let Some(s) = self.stream.take()
            && let Some(ch) = s.channel
        {
            ch.close(Duration::from_secs(2));
        }
        audio_capture::received::clear();
        tracing::info!("A2DP sink: decoding ended");
        let _ = self.events.send(ServiceEvent::Sink);
    }

    fn on_packet(&mut self, packet: SinkPacket) {
        if self.generation != Some(packet.generation) {
            self.configure(packet.generation);
        }
        let Some(stream) = self.stream.as_mut() else { return };
        self.window.bytes += packet.data.len() as u64;
        self.pcm.clear();
        stream.decoder.decode(&packet.data, &mut self.pcm);
        if self.pcm.is_empty() {
            return;
        }
        // The source's absolute volume: 0..127 as a power curve (half way
        // down is about -12 dB, as a phone's own steps)
        if let Some(v) = self.shared.state().volume.filter(|&v| v < 127) {
            let gain = (f32::from(v) / 127.0).powi(2);
            for s in &mut self.pcm {
                *s = (f32::from(*s) * gain) as i16;
            }
        }
        // A stream sends it on: not played here
        if audio_capture::received::in_use() {
            audio_capture::received::push(stream.format.rate, &self.pcm);
            if let Some(ch) = stream.channel.take() {
                tracing::info!("A2DP sink: a stream sends the audio on, the output is closed meanwhile");
                ch.close(Duration::from_millis(200));
            }
            self.next_open = Instant::now();
            return;
        }
        if stream.channel.as_ref().is_some_and(|c| c.lost() || c.ended()) {
            stream.channel = None;
            self.next_open = Instant::now() + REOPEN_EVERY;
        }
        if stream.channel.is_none() && Instant::now() >= self.next_open {
            stream.channel = open_channel(self.wav.as_deref(), &self.output, &stream.format);
            if stream.channel.is_none() {
                self.next_open = Instant::now() + REOPEN_EVERY;
            }
        }
        if let Some(ch) = stream.channel.as_mut() {
            self.bytes.clear();
            self.bytes.extend(self.pcm.iter().flat_map(|s| s.to_le_bytes()));
            ch.push(&self.bytes);
        }
    }

    /// The source configured a codec (or another one): a new decoder and
    /// output for it
    fn configure(&mut self, generation: u32) {
        let state = self.shared.state();
        // Not known yet (the tool's own process reports the configuration
        // apart from the packets): asked again at the next packet
        let Some(config) = state.config.filter(|_| state.generation == generation) else { return };
        self.generation = Some(generation);
        if let Some(s) = self.stream.take()
            && let Some(ch) = s.channel
        {
            ch.close(Duration::from_millis(500));
        }
        audio_capture::received::clear();
        let format = match a2dp_sink::stream_format(config.kind, config.rate, config.channels, &config.info) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!("A2DP sink: {e}");
                return;
            }
        };
        let decoder = match Decoder::new(&format) {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!("A2DP sink: {e}");
                return;
            }
        };
        tracing::info!("A2DP sink: decoding {}", format.description);
        let relaying = audio_capture::received::in_use();
        let channel = if relaying { None } else { open_channel(self.wav.as_deref(), &self.output, &format) };
        self.next_open = Instant::now() + REOPEN_EVERY;
        self.window = Window::default();
        self.stream = Some(Stream { decoder, channel, format });
        self.report();
    }

    /// The state for the UI
    fn report(&mut self) {
        let state = self.shared.state();
        // The device's name, once per device: a name request on a thread of
        // its own (it may take seconds), never logged
        if state.remote != self.remote_named {
            self.remote_named = state.remote;
            if let (Some(addr), Names::Stack, Some(host)) = (state.remote, &self.names, &self.host) {
                let (host, report, events) = (host.clone(), self.report.clone(), self.events.clone());
                let _ = std::thread::Builder::new().name("sink-name".into()).spawn(move || {
                    let name = host.remote_name(addr);
                    let mut r = report.lock().unwrap_or_else(|e| e.into_inner());
                    if r.connected {
                        r.remote_name = name;
                        drop(r);
                        let _ = events.send(ServiceEvent::Sink);
                    }
                });
            }
        }
        let now = Instant::now();
        let kbps = match self.window.started {
            Some(t) if now > t => {
                let secs = now.duration_since(t).as_secs_f64();
                Some((self.window.bytes as f64 * 8.0 / secs / 1000.0).round() as u32)
            }
            _ => None,
        };
        self.window = Window { started: Some(now), bytes: 0 };
        // The last stream's figures stay until the next configuration (the
        // CLI's totals come after the source closed it)
        let stream = self.stream.as_ref();
        let render = stream.and_then(|s| s.channel.as_ref()).and_then(|ch| ch.stats_within(STATS_TIMEOUT).ok());
        let output_error = render.as_ref().and_then(|r| r.end_error.clone());
        let output = render.and_then(|r| r.output);
        let decoded = stream.map(|s| s.decoder.stats()).unwrap_or_default();
        let rate = stream.map_or(0, |s| s.format.rate).max(1);
        {
            let mut r = self.report.lock().unwrap_or_else(|e| e.into_inner());
            r.visible = state.visible;
            r.connected = state.remote.is_some();
            r.codec = stream.map(|s| s.format.description.clone());
            r.streaming = state.streaming;
            r.volume = state.volume.map(|v| (u32::from(v) * 100 / 127) as u8);
            r.kbps = kbps.filter(|_| state.streaming && stream.is_some());
            r.packets = decoded.packets;
            r.lost = decoded.lost;
            r.errors = decoded.errors;
            r.late = output.map_or(0, |o| o.underruns);
            r.buffer_ms = output.map(|o| (o.queued * 1000 / u64::from(rate)) as u32);
            r.output = self.output.lock().unwrap_or_else(|e| e.into_inner()).clone();
            r.output_error = output_error;
            r.drift_ppm = output.map(|o| o.ratio_ppm);
            r.dropped_frames = output.map_or(0, |o| o.dropped);
            r.relaying = audio_capture::received::in_use();
            r.adapter = self.adapter.clone();
            if let Names::Child(child) = &self.names {
                r.remote_name = child.remote_name();
            }
            if !r.connected {
                r.remote_name = None;
            }
        }
        let _ = self.events.send(ServiceEvent::Sink);
    }
}

/// A render channel for `format`: the CLI's WAV file, else the output asked for
fn open_channel(wav: Option<&std::path::Path>, output: &Mutex<String>, format: &StreamFormat) -> Option<RenderChannel> {
    let target = match wav {
        Some(path) => SinkOutput::Wav(path.to_owned()).target(),
        None => SinkOutput::Device(output.lock().unwrap_or_else(|e| e.into_inner()).clone()).target(),
    };
    let f = Format { sample_rate: format.rate, channels: 2, sample_format: SampleFormat::I16 };
    match session_host::host::render::open_render(f, target) {
        Ok(ch) => Some(ch),
        Err(e) => {
            tracing::warn!("A2DP sink: the output did not open ({e})");
            None
        }
    }
}
