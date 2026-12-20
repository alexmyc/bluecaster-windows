//! The A2DP sink tool on an adapter of its own (developer mode): receiving
//! and sending then use two radios. BTstack runs one controller per process
//! (btstack-sys allows one stack), so the second adapter gets a process of
//! its own: `bluecaster-core.exe --sink-host`, started and ended by the core
//! with the tool.
//!
//! The child runs only the stack and the tool's stack side
//! ([`bt_host::sink`]); the media packets go to the core as they arrived and
//! the core decodes and plays them as for the tool on its own stack
//! ([`crate::sink`]). Rendering therefore stays where it is: in the core, or
//! through its session agent in service mode.
//!
//! The two talk over the child's standard handles, private to the pair:
//! - stdout: frames of a kind byte, a u32 LE length and the payload: Ready
//!   (JSON, once: the tool is on, or why the adapter did not open), State
//!   (JSON, on a change and twice a second, with the radio readings of the
//!   source's link) and Media (u32 LE configuration generation, then the
//!   packet);
//! - stdin: the line `stop`; its end (the core exited or crashed) stops the
//!   child too;
//! - stderr: the child's log lines, which the core writes into its own log.
//!
//! The child's pairing data (link keys) is kept apart from the core's:
//! `<config>\sink-adapter\pairing\`. A phone pairs with the second adapter's
//! own address.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bt_host::sink::{SinkConfig, SinkPacket, SinkRadio, SinkSetup, SinkShared, SinkState};
use bt_host::{BtHost, HostConfig, TransportConfig};
use serde::{Deserialize, Serialize};

use crate::messages::Msg;

/// The child's first argument
pub const CHILD_ARG: &str = "--sink-host";
/// The child's stack is up and the tool on: a firmware download comes first
const READY_WAIT: Duration = Duration::from_secs(45);
/// After `stop`: the child turns the tool off and shuts its stack down
const EXIT_WAIT: Duration = Duration::from_secs(5);
/// The child reports its state this often (and on every change)
const STATE_EVERY: Duration = Duration::from_millis(500);
/// Larger than any frame the child sends
const MAX_FRAME: usize = 1 << 20;
/// Media packets waiting for the pipe in the child
const QUEUE_PACKETS: usize = 512;
/// No console window for the child (the core has none)
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const FRAME_READY: u8 = 1;
const FRAME_STATE: u8 = 2;
const FRAME_MEDIA: u8 = 3;

/// The error for an adapter that did not open, and its keys that the child
/// may report (the UI translates them)
const UNAVAILABLE: &str = "error.sink_adapter_unavailable";

/// The adapter the child opens
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildTransport {
    /// A USB adapter on WinUSB, by its Windows device instance ID
    Usb(String),
    /// H4 over TCP to a virtual controller (tools/emu)
    Tcp(String),
}

/// What the core starts the child with
#[derive(Debug, Clone)]
pub struct ChildSpec {
    pub transport: ChildTransport,
    /// The core's data folder: the child keeps its own data in
    /// [`sink_dir`] and reads the firmware folder
    pub config_dir: PathBuf,
    /// The codecs offered to a source (`--codecs`)
    pub codecs: Vec<codec::CodecKind>,
}

/// The child's folder for its own data (pairing)
pub fn sink_dir(config: &Path) -> PathBuf {
    config.join("sink-adapter")
}

/// Ready: None when the tool is on, else the message key of why not
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Ready {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    args: Vec<String>,
}

/// [`SinkState`] on the pipe, with the source's name
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct WireState {
    on: bool,
    visible: bool,
    remote: Option<[u8; 6]>,
    config: Option<WireConfig>,
    streaming: bool,
    volume: Option<u8>,
    generation: u32,
    remote_name: Option<String>,
    /// The source's link (absent from a child before it)
    #[serde(default)]
    radio: WireRadio,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct WireRadio {
    rssi: Option<i8>,
    afh_in_use: Option<u32>,
    afh_map: Option<[u8; 10]>,
    /// LMP features page 0
    features: Option<[u8; 8]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WireConfig {
    /// CodecKind::key
    codec: String,
    rate: u32,
    channels: u8,
    info: Vec<u8>,
}

impl WireState {
    fn new(s: &SinkState, remote_name: Option<String>) -> WireState {
        WireState {
            on: s.on,
            visible: s.visible,
            remote: s.remote,
            config: s.config.as_ref().map(|c| WireConfig {
                codec: c.kind.key().to_string(),
                rate: c.rate,
                channels: c.channels,
                info: c.info.clone(),
            }),
            streaming: s.streaming,
            volume: s.volume,
            generation: s.generation,
            remote_name,
            radio: WireRadio {
                rssi: s.radio.rssi,
                afh_in_use: s.radio.afh_in_use,
                afh_map: s.radio.afh_map,
                features: s.radio.features.map(|f| f.0),
            },
        }
    }

    fn state(&self) -> SinkState {
        SinkState {
            on: self.on,
            visible: self.visible,
            remote: self.remote,
            config: self.config.as_ref().and_then(|c| {
                let kind = codec::CodecKind::ALL.into_iter().find(|k| k.key() == c.codec)?;
                Some(SinkConfig { kind, rate: c.rate, channels: c.channels, info: c.info.clone() })
            }),
            streaming: self.streaming,
            volume: self.volume,
            generation: self.generation,
            radio: SinkRadio {
                rssi: self.radio.rssi,
                afh_in_use: self.radio.afh_in_use,
                afh_map: self.radio.afh_map,
                features: self.radio.features.map(bt_host::stats::RemoteFeatures),
            },
        }
    }
}

fn write_frame(w: &mut impl Write, kind: u8, payload: &[u8]) -> io::Result<()> {
    let mut head = [0u8; 5];
    head[0] = kind;
    head[1..].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    w.write_all(&head)?;
    w.write_all(payload)?;
    w.flush()
}

/// The next frame; None at the end of the pipe
fn read_frame(r: &mut impl Read) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut head = [0u8; 5];
    match r.read_exact(&mut head) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }
    let len = u32::from_le_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("a frame of {len} bytes")));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok(Some((head[0], payload)))
}

/// A message key the child sent, as the core's own (unknown: the adapter
/// did not open)
fn known_key(key: &str) -> &'static str {
    match key {
        "error.btstack_init" => "error.btstack_init",
        "error.btstack_no_answer" => "error.btstack_no_answer",
        "error.firmware_missing" => "error.firmware_missing",
        "error.firmware_driver_missing" => "error.firmware_driver_missing",
        "error.firmware_not_in_driver" => "error.firmware_not_in_driver",
        "error.firmware_invalid" => "error.firmware_invalid",
        "error.firmware_load_failed" => "error.firmware_load_failed",
        _ => UNAVAILABLE,
    }
}

/// BLUECASTER_INSTANCE of the child: the core's own with "-sink" (its
/// named objects never meet the core's)
fn child_instance(core_suffix: &str) -> String {
    let core = core_suffix.trim_start_matches('-');
    let mut v = if core.is_empty() { "sink".to_string() } else { format!("{core}-sink") };
    // ipc::instance_suffix takes at most 32 characters
    if v.len() > 32 {
        v = v[v.len() - 32..].to_string();
    }
    v
}

// ---- The core's side ---------------------------------------------------

/// The child process while the tool runs on it
pub struct SinkChild {
    process: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    /// The source's name, as the child learned it
    name: Arc<Mutex<Option<String>>>,
    pid: u32,
    /// stop() or kill() saw it end
    ended: AtomicBool,
}

impl SinkChild {
    /// Starts the child and waits until its stack is up and the tool on. Its
    /// state goes to `shared`, its media packets to `media`; `changed` is
    /// called on every new state and once the child ended. Err: why the
    /// adapter did not open (a message for the UI).
    pub fn start(
        spec: &ChildSpec,
        shared: Arc<SinkShared>,
        media: SyncSender<SinkPacket>,
        changed: Box<dyn Fn() + Send>,
    ) -> Result<SinkChild, Msg> {
        use std::os::windows::process::CommandExt;
        let exe = std::env::current_exe().map_err(|e| {
            tracing::warn!("A2DP sink: the core's own program was not found: {e}");
            Msg::new(UNAVAILABLE)
        })?;
        let mut cmd = Command::new(exe);
        cmd.arg(CHILD_ARG);
        match &spec.transport {
            ChildTransport::Usb(id) => cmd.arg("--usb").arg(id),
            ChildTransport::Tcp(addr) => cmd.arg("--hci-tcp").arg(addr),
        };
        cmd.arg("--config").arg(&spec.config_dir);
        cmd.arg("--codecs").arg(codec_keys(&spec.codecs));
        if win_sys::dpapi::scope() == win_sys::dpapi::Scope::Service {
            cmd.arg("--service-scope");
        }
        cmd.env("BLUECASTER_INSTANCE", child_instance(&ipc::instance_suffix()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW);
        let mut child = cmd.spawn().map_err(|e| {
            tracing::warn!("A2DP sink: the process for the second adapter did not start: {e}");
            Msg::new(UNAVAILABLE)
        })?;
        let pid = child.id();
        tracing::info!("A2DP sink: the second adapter's process started (pid {pid})");
        let (stdout, stderr, stdin) = (child.stdout.take(), child.stderr.take(), child.stdin.take());
        if let Some(err) = stderr {
            let _ = std::thread::Builder::new().name("sink-child-log".into()).spawn(move || relay_log(err));
        }
        let name = Arc::new(Mutex::new(None));
        let (ready_tx, ready_rx) = mpsc::channel();
        let reader = Reader { shared, media, name: name.clone(), ready: Some(ready_tx), changed };
        let spawned =
            stdout.map(|out| std::thread::Builder::new().name("sink-child".into()).spawn(move || reader.run(out)));
        let me = SinkChild {
            process: Mutex::new(child),
            stdin: Mutex::new(stdin),
            name,
            pid,
            ended: AtomicBool::new(false),
        };
        if !matches!(spawned, Some(Ok(_))) {
            me.kill();
            return Err(Msg::new(UNAVAILABLE));
        }
        match ready_rx.recv_timeout(READY_WAIT) {
            Ok(None) => {
                tracing::info!("A2DP sink: on, on the second adapter");
                Ok(me)
            }
            Ok(Some(msg)) => {
                tracing::warn!("A2DP sink: the second adapter did not open ({})", msg.key);
                me.stop();
                Err(msg)
            }
            Err(_) => {
                tracing::warn!("A2DP sink: the second adapter did not open within {} s", READY_WAIT.as_secs());
                me.kill();
                Err(Msg::new(UNAVAILABLE))
            }
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// The source's name, once the child learned it
    pub fn remote_name(&self) -> Option<String> {
        self.name.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The child still runs
    pub fn running(&self) -> bool {
        matches!(self.process.lock().unwrap_or_else(|e| e.into_inner()).try_wait(), Ok(None))
    }

    /// Ends the child: `stop`, then the end of its input; ended by force if
    /// it did not exit in time. Nothing when it ended already.
    pub fn stop(&self) {
        if let Some(mut stdin) = self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = stdin.write_all(b"stop\n").and_then(|_| stdin.flush());
        }
        let deadline = Instant::now() + EXIT_WAIT;
        let mut process = self.process.lock().unwrap_or_else(|e| e.into_inner());
        if self.ended.swap(true, Ordering::AcqRel) {
            return;
        }
        loop {
            match process.try_wait() {
                Ok(Some(status)) => {
                    tracing::info!("A2DP sink: the second adapter's process ended ({status})");
                    return;
                }
                Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
                _ => break,
            }
        }
        tracing::warn!("A2DP sink: the second adapter's process did not end in time, ending it");
        let _ = process.kill();
        let _ = process.wait();
    }

    fn kill(&self) {
        self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.ended.store(true, Ordering::Release);
        let mut process = self.process.lock().unwrap_or_else(|e| e.into_inner());
        let _ = process.kill();
        let _ = process.wait();
    }
}

impl Drop for SinkChild {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The child's stdout on the core's side
struct Reader {
    shared: Arc<SinkShared>,
    media: SyncSender<SinkPacket>,
    name: Arc<Mutex<Option<String>>>,
    ready: Option<mpsc::Sender<Option<Msg>>>,
    changed: Box<dyn Fn() + Send>,
}

impl Reader {
    fn run(mut self, out: impl Read) {
        let mut out = io::BufReader::with_capacity(64 * 1024, out);
        let mut dropped = 0u64;
        loop {
            let frame = match read_frame(&mut out) {
                Ok(Some(f)) => f,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("A2DP sink: the second adapter's process sent no valid frame: {e}");
                    break;
                }
            };
            match frame {
                (FRAME_READY, payload) => {
                    let msg = match serde_json::from_slice::<Ready>(&payload) {
                        Ok(Ready { error: None, .. }) => None,
                        Ok(Ready { error: Some(key), args }) => {
                            let mut m = Msg::new(known_key(&key));
                            m.args = args;
                            Some(m)
                        }
                        Err(_) => Some(Msg::new(UNAVAILABLE)),
                    };
                    if let Some(tx) = self.ready.take() {
                        let _ = tx.send(msg);
                    }
                }
                (FRAME_STATE, payload) => {
                    if let Ok(w) = serde_json::from_slice::<WireState>(&payload) {
                        *self.name.lock().unwrap_or_else(|e| e.into_inner()) = w.remote_name.clone();
                        self.shared.set(w.state());
                        (self.changed)();
                    }
                }
                (FRAME_MEDIA, payload) if payload.len() >= 4 => {
                    let generation = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    // The counts of the tool's own stack, as on it
                    self.shared.packets.fetch_add(1, Ordering::Relaxed);
                    self.shared.bytes.fetch_add(payload.len() as u64 - 4, Ordering::Relaxed);
                    let packet = SinkPacket { generation, data: payload[4..].to_vec() };
                    match self.media.try_send(packet) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_)) => {
                            dropped += 1;
                            if dropped.is_power_of_two() {
                                tracing::warn!(
                                    "A2DP sink: {dropped} packet(s) of the second adapter dropped, the decoder is behind"
                                );
                            }
                        }
                        Err(TrySendError::Disconnected(_)) => {}
                    }
                }
                _ => {}
            }
        }
        if let Some(tx) = self.ready.take() {
            let _ = tx.send(Some(Msg::new(UNAVAILABLE)));
        }
        tracing::info!("A2DP sink: the second adapter's process closed its output");
        let Reader { shared, media, changed, .. } = self;
        shared.set(SinkState { generation: shared.state().generation, ..Default::default() });
        // The decoder sees the end of its queue: the tool is off
        drop(media);
        changed();
    }
}

/// The child's log lines into the core's log, at their level
fn relay_log(err: impl Read) {
    for line in BufReader::new(err).lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let line: String = line.chars().take(2000).collect();
        let (level, text) = split_level(&line);
        match level {
            tracing::Level::ERROR => tracing::error!("sink adapter: {text}"),
            tracing::Level::WARN => tracing::warn!("sink adapter: {text}"),
            tracing::Level::INFO => tracing::info!("sink adapter: {text}"),
            tracing::Level::DEBUG => tracing::debug!("sink adapter: {text}"),
            tracing::Level::TRACE => tracing::trace!("sink adapter: {text}"),
        }
    }
}

/// "  INFO text" (the child's format) -> (INFO, "text"); a line without a
/// level (a panic) is a warning
fn split_level(line: &str) -> (tracing::Level, &str) {
    let trimmed = line.trim_start();
    for (name, level) in [
        ("ERROR", tracing::Level::ERROR),
        ("WARN", tracing::Level::WARN),
        ("INFO", tracing::Level::INFO),
        ("DEBUG", tracing::Level::DEBUG),
        ("TRACE", tracing::Level::TRACE),
    ] {
        if let Some(rest) = trimmed.strip_prefix(name)
            && rest.starts_with(' ')
        {
            return (level, rest.trim_start());
        }
    }
    (tracing::Level::WARN, trimmed)
}

// ---- The child ---------------------------------------------------------

/// Codec keys as the child takes them: "sbc,aac"
fn codec_keys(codecs: &[codec::CodecKind]) -> String {
    codecs.iter().map(|k| k.key()).collect::<Vec<_>>().join(",")
}

#[derive(Debug, PartialEq)]
struct ChildArgs {
    transport: ChildTransport,
    config: PathBuf,
    service_scope: bool,
    /// Absent: the default ones
    codecs: Vec<codec::CodecKind>,
}

fn parse_child(args: &[String]) -> Result<ChildArgs, String> {
    let (mut transport, mut config, mut service_scope) = (None, None, false);
    let mut codecs = codec::caps::sink_default_codecs();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--usb" => transport = it.next().map(|v| ChildTransport::Usb(v.clone())),
            "--hci-tcp" => transport = it.next().map(|v| ChildTransport::Tcp(v.clone())),
            "--config" => config = it.next().map(PathBuf::from),
            "--service-scope" => service_scope = true,
            "--codecs" => {
                let keys: Vec<&str> = it.next().map(|v| v.split(',').collect()).unwrap_or_default();
                codecs = codec::caps::sink_codecs_from_keys(&keys).map_err(|k| format!("unknown codec {k}"))?;
            }
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(ChildArgs {
        transport: transport.ok_or("--usb or --hci-tcp missing")?,
        config: config.ok_or("--config missing")?,
        service_scope,
        codecs,
    })
}

/// The child's frames to the core (stdout); false once the core is gone
struct Frames<W: Write>(W);

impl<W: Write> Frames<W> {
    fn send(&mut self, kind: u8, payload: &[u8]) -> bool {
        write_frame(&mut self.0, kind, payload).is_ok()
    }

    fn ready(&mut self, error: Option<&Msg>) -> bool {
        let r =
            Ready { error: error.map(|m| m.key.to_string()), args: error.map(|m| m.args.clone()).unwrap_or_default() };
        self.send(FRAME_READY, &serde_json::to_vec(&r).unwrap_or_default())
    }
}

/// `bluecaster-core.exe --sink-host`: the A2DP sink tool on the adapter
/// named, until the core says stop or goes away. Logs to stderr (set up by
/// the caller). Exit code 0, or 1 when the adapter did not open, 2 for bad
/// arguments.
pub fn run_child(args: &[String]) -> i32 {
    let opts = match parse_child(args) {
        Ok(o) => o,
        Err(e) => {
            tracing::error!("sink host: {e}");
            return 2;
        }
    };
    if opts.service_scope {
        win_sys::dpapi::use_service_scope();
    }
    // As the core (PR #761): Windows throttles a service's threads, which
    // delays the USB completions
    if let Err(e) = win_sys::qos::run_at_full_speed() {
        tracing::warn!("power throttling could not be turned off: {e}");
    }
    let mut frames = Frames(io::stdout().lock());
    let host = match start_host(&opts) {
        Ok(h) => Arc::new(h),
        Err(m) => {
            frames.ready(Some(&m));
            return 1;
        }
    };
    let (tx, rx) = mpsc::sync_channel(QUEUE_PACKETS);
    let setup = SinkSetup { media: tx, visible: crate::sink::VISIBLE, codecs: opts.codecs.clone() };
    let Some(shared) = host.sink_enable(setup) else {
        tracing::warn!("A2DP sink: the stack did not answer");
        frames.ready(Some(&Msg::new("error.btstack_init")));
        host.shutdown();
        return 1;
    };
    if !frames.ready(None) {
        host.shutdown();
        return 0;
    }
    // `stop`, or the end of the core's pipe (the core exited or crashed)
    let stop = Arc::new(AtomicBool::new(false));
    {
        let stop = stop.clone();
        let _ = std::thread::Builder::new().name("sink-host-stdin".into()).spawn(move || {
            for line in io::stdin().lock().lines() {
                match line {
                    Ok(l) if l.trim() == "stop" => break,
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            stop.store(true, Ordering::Release);
        });
    }
    // The stack's notices of a changed state
    let changed = Arc::new(AtomicBool::new(true));
    if let Some(events) = host.take_events() {
        let changed = changed.clone();
        let _ = std::thread::Builder::new().name("sink-host-events".into()).spawn(move || {
            while let Ok(e) = events.recv() {
                if matches!(e, bt_host::HostEvent::Sink) {
                    changed.store(true, Ordering::Release);
                }
            }
        });
    }
    let name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let mut named: Option<[u8; 6]> = None;
    let mut last: Option<WireState> = None;
    let mut next_state = Instant::now();
    let mut media = Vec::new();
    let mut gone = false;
    while !stop.load(Ordering::Acquire) && !gone {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(p) => {
                // The configuration a packet belongs to reaches the core
                // before the packet: its decoder is made from it
                if last.as_ref().is_none_or(|l| l.generation != p.generation) {
                    let wire = WireState::new(&shared.state(), name.lock().unwrap_or_else(|e| e.into_inner()).clone());
                    gone |= !frames.send(FRAME_STATE, &serde_json::to_vec(&wire).unwrap_or_default());
                    last = Some(wire);
                }
                media.clear();
                media.extend_from_slice(&p.generation.to_le_bytes());
                media.extend_from_slice(&p.data);
                gone |= !frames.send(FRAME_MEDIA, &media);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                tracing::warn!("A2DP sink: the stack ended");
                break;
            }
        }
        if changed.swap(false, Ordering::AcqRel) || Instant::now() >= next_state {
            next_state = Instant::now() + STATE_EVERY;
            let state = shared.state();
            // The source's name, once per device, asked on a thread of its
            // own (it may take seconds); never logged
            if state.remote != named {
                named = state.remote;
                *name.lock().unwrap_or_else(|e| e.into_inner()) = None;
                if let Some(addr) = state.remote {
                    let (host, name, changed) = (host.clone(), name.clone(), changed.clone());
                    let _ = std::thread::Builder::new().name("sink-host-name".into()).spawn(move || {
                        let n = host.remote_name(addr);
                        *name.lock().unwrap_or_else(|e| e.into_inner()) = n;
                        changed.store(true, Ordering::Release);
                    });
                }
            }
            let wire = WireState::new(&state, name.lock().unwrap_or_else(|e| e.into_inner()).clone());
            if last.as_ref() != Some(&wire) {
                gone |= !frames.send(FRAME_STATE, &serde_json::to_vec(&wire).unwrap_or_default());
                last = Some(wire);
            }
        }
    }
    tracing::info!("A2DP sink: turning off");
    host.sink_disable();
    host.shutdown();
    0
}

/// The child's stack on the adapter named
fn start_host(opts: &ChildArgs) -> Result<BtHost, Msg> {
    let own = sink_dir(&opts.config);
    let _ = std::fs::create_dir_all(crate::paths::pairing_dir(&own));
    let mut settings = crate::settings::Settings::default();
    let transport = match &opts.transport {
        ChildTransport::Tcp(addr) => TransportConfig::Tcp(addr.clone()),
        ChildTransport::Usb(id) => {
            check_adapter(id)?;
            settings.adapter_id = id.clone();
            TransportConfig::Usb(hci_transport::usb::UsbSelector {
                instance_id: Some(id.clone()),
                preferred: Some(id.clone()),
                ..Default::default()
            })
        }
    };
    let mut c = HostConfig::new(transport);
    c.link_key_file = Some(crate::paths::link_keys_file(&own));
    c.firmware_dir = Some(crate::paths::firmware_dir(&opts.config));
    crate::adapter::configure(&mut c, &settings, &own);
    c.local_name = bt_host::local_name(&win_sys::computer::computer_name().unwrap_or_default());
    match BtHost::start(c, Arc::new(bt_host::stats::LinkStats::default())) {
        Ok(h) => Ok(h),
        Err(f) => {
            tracing::warn!("sink host: the stack did not start ({f:?})");
            Err(crate::service::start_failure_message(f, bt_host::firmware_failure()))
        }
    }
}

/// The adapter is there, on WinUSB, and no other program has it. Its
/// instance ID is not logged (it holds the serial number or address).
fn check_adapter(id: &str) -> Result<(), Msg> {
    let present = crate::adapter::adapters(false, false);
    let Some(a) = present.iter().find(|a| a.device.instance_id.eq_ignore_ascii_case(id.trim())) else {
        tracing::warn!("sink host: the adapter is not connected");
        return Err(Msg::new(UNAVAILABLE));
    };
    if a.device.driver_kind != win_sys::driver::DriverKind::WinUsb {
        tracing::warn!(
            "sink host: the adapter {:04X}:{:04X} uses driver {:?}, not WinUSB",
            a.device.vid,
            a.device.pid,
            a.device.driver_kind
        );
        return Err(Msg::new(UNAVAILABLE));
    }
    if a.device.in_use() {
        tracing::warn!("sink host: the adapter {:04X}:{:04X} is in use by another program", a.device.vid, a.device.pid);
        return Err(Msg::new(UNAVAILABLE));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_and_end_cleanly() {
        let mut buf = Vec::new();
        write_frame(&mut buf, FRAME_MEDIA, &[1, 2, 3]).unwrap();
        write_frame(&mut buf, FRAME_READY, b"{}").unwrap();
        let mut r = io::Cursor::new(buf);
        assert_eq!(read_frame(&mut r).unwrap(), Some((FRAME_MEDIA, vec![1, 2, 3])));
        assert_eq!(read_frame(&mut r).unwrap(), Some((FRAME_READY, b"{}".to_vec())));
        assert_eq!(read_frame(&mut r).unwrap(), None);
        // A length no frame has: the pipe is not the child's
        let mut bad = io::Cursor::new(vec![FRAME_MEDIA, 0xFF, 0xFF, 0xFF, 0x7F]);
        assert!(read_frame(&mut bad).is_err());
    }

    #[test]
    fn the_state_crosses_the_pipe_whole() {
        let s = SinkState {
            on: true,
            visible: false,
            remote: Some([1, 2, 3, 4, 5, 6]),
            config: Some(SinkConfig {
                kind: codec::CodecKind::AptxHd,
                rate: 0,
                channels: 2,
                info: vec![0xD7, 0, 0, 0],
            }),
            streaming: true,
            volume: Some(64),
            generation: 3,
            radio: SinkRadio {
                rssi: Some(-4),
                afh_in_use: Some(40),
                afh_map: Some([0xFF, 0xFF, 0, 0, 0xFF, 0xFF, 0xFF, 0, 0, 0x7F]),
                features: Some(bt_host::stats::RemoteFeatures([0x03, 0, 0, 0x06, 0x80, 0x01, 0, 0])),
            },
        };
        let w = WireState::new(&s, Some("Phone".into()));
        let back: WireState = serde_json::from_slice(&serde_json::to_vec(&w).unwrap()).unwrap();
        assert_eq!(back.state(), s);
        assert_eq!(back.remote_name.as_deref(), Some("Phone"));
        for kind in codec::CodecKind::ALL {
            let s = SinkState {
                config: Some(SinkConfig { kind, rate: 48000, channels: 2, info: Vec::new() }),
                ..s.clone()
            };
            assert_eq!(WireState::new(&s, None).state().config.unwrap().kind, kind);
        }
    }

    #[test]
    fn child_arguments() {
        let args = |s: &str| s.split(' ').map(String::from).collect::<Vec<_>>();
        let a = parse_child(&args("--hci-tcp 127.0.0.1:9 --config C:/x --service-scope")).unwrap();
        assert_eq!(a.transport, ChildTransport::Tcp("127.0.0.1:9".into()));
        assert_eq!((a.config, a.service_scope), (PathBuf::from("C:/x"), true));
        let a = parse_child(&args(r"--usb USB\VID_0BDA&PID_8771\1 --config C:/x")).unwrap();
        assert_eq!(a.transport, ChildTransport::Usb(r"USB\VID_0BDA&PID_8771\1".into()));
        assert!(!a.service_scope);
        assert_eq!(a.codecs, codec::caps::sink_default_codecs());
        let a = parse_child(&args("--hci-tcp x --config C:/x --codecs aac,opus")).unwrap();
        assert_eq!(a.codecs, vec![codec::CodecKind::Sbc, codec::CodecKind::Aac, codec::CodecKind::Opus]);
        let all = codec::caps::SINK_CODECS.to_vec();
        let a = parse_child(&args(&format!("--hci-tcp x --config C:/x --codecs {}", codec_keys(&all)))).unwrap();
        assert_eq!(a.codecs, all);
        assert!(parse_child(&args("--hci-tcp x --config C:/x --codecs ldac")).is_err());
        assert!(parse_child(&args("--config C:/x")).is_err());
        assert!(parse_child(&args("--usb x --config C:/x --other")).is_err());
    }

    #[test]
    fn child_names_and_levels() {
        assert_eq!(child_instance(""), "sink");
        assert_eq!(child_instance("-emu-9100"), "emu-9100-sink");
        let long = format!("-{}", "a".repeat(32));
        assert_eq!(child_instance(&long).len(), 32);
        assert!(child_instance(&long).ends_with("-sink"));
        assert_eq!(split_level("  INFO A2DP sink: on"), (tracing::Level::INFO, "A2DP sink: on"));
        assert_eq!(split_level(" WARN x"), (tracing::Level::WARN, "x"));
        assert_eq!(split_level("thread 'main' panicked"), (tracing::Level::WARN, "thread 'main' panicked"));
        assert_eq!(known_key("error.btstack_no_answer"), "error.btstack_no_answer");
        assert_eq!(known_key("something else"), UNAVAILABLE);
    }

    #[test]
    fn the_reader_ends_the_tool_with_the_pipe() {
        let mut buf = Vec::new();
        write_frame(&mut buf, FRAME_READY, br#"{"error":null}"#).unwrap();
        let state = WireState { on: true, visible: true, generation: 1, ..Default::default() };
        write_frame(&mut buf, FRAME_STATE, &serde_json::to_vec(&state).unwrap()).unwrap();
        let mut media = 1u32.to_le_bytes().to_vec();
        media.extend_from_slice(&[0x80, 0x60]);
        write_frame(&mut buf, FRAME_MEDIA, &media).unwrap();
        let shared = Arc::new(SinkShared::default());
        let (tx, rx) = mpsc::sync_channel(4);
        let (ready_tx, ready_rx) = mpsc::channel();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = count.clone();
        let reader = Reader {
            shared: shared.clone(),
            media: tx,
            name: Arc::new(Mutex::new(None)),
            ready: Some(ready_tx),
            changed: Box::new(move || {
                c.fetch_add(1, Ordering::Relaxed);
            }),
        };
        reader.run(io::Cursor::new(buf));
        assert_eq!(ready_rx.recv().unwrap(), None);
        let p = rx.recv().unwrap();
        assert_eq!((p.generation, p.data), (1, vec![0x80, 0x60]));
        // The pipe ended: the queue too, the state is off, two changes seen
        assert!(rx.recv().is_err());
        assert!(!shared.state().on);
        assert_eq!(shared.state().generation, 1);
        assert_eq!(count.load(Ordering::Relaxed), 2);
        // The media packet counted as the tool's own stack counts it
        assert_eq!(shared.packets.load(Ordering::Relaxed), 1);
        assert_eq!(shared.bytes.load(Ordering::Relaxed), 2);
    }
}
