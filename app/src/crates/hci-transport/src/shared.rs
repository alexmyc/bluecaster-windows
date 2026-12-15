//! The shared radio (experimental): one adapter for this host's classic
//! audio and Windows' BLE peripherals.
//!
//! This backend opens the WinUSB adapter itself ([`UsbTransport`]) and puts
//! a [`broker::Broker`] between it, BTstack and Windows: this host's packets
//! go straight to the adapter (on BTstack's thread), and Windows' come from a
//! virtual controller this process serves over USB/IP ([`usbip`]), which
//! usbip-win2's client attaches for Windows' inbox driver. What the broker
//! does not pass to the adapter, the virtual controller answers itself
//! ([`vhci`]). Whether Windows attached is told as [`SharedRadioStatus`] (the
//! Adapter screen and Diagnostics > Sharing).
mod broker;
mod usbip;
mod vhci;

use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use btstack_sys::{ControlRequest, HciBackend, Upstream, UpstreamTap, UsbDescriptors};

use crate::usb::{UsbSelector, UsbTransport};
use broker::{Broker, Io};
use usbip::{Radio, ToRadio};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// The USB IDs of the virtual controller Windows is given ([`usbip`]): not
/// an adapter of BlueCaster's own
pub const VIRTUAL_CONTROLLER_USB_ID: (u16, u16) = (0x1209, 0xBC03);
/// Diagnostics' report (peripherals, transit times) and RSSI reads
const TICK: Duration = Duration::from_secs(1);
/// Transit times kept for one report
const TRANSIT_SAMPLES: usize = 4096;

/// Where the shared radio is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SharedRadioState {
    /// The adapter opens
    Starting,
    /// The adapter runs; Windows has not attached the virtual controller
    /// (yet)
    Waiting,
    /// Windows uses the virtual controller: the peripheral can connect
    Attached,
    /// The peripheral is connected to Windows
    Connected,
    /// Sharing ended: the stack stopped, or it failed (`error`; this host's
    /// audio goes on)
    Stopped,
}

impl SharedRadioState {
    /// As the IPC names it
    pub fn key(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Waiting => "waiting",
            Self::Attached => "attached",
            Self::Connected => "connected",
            Self::Stopped => "stopped",
        }
    }
}

/// A selected peripheral, as the broker last saw it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SharedPeerLink {
    /// "XX:XX:XX:XX:XX:XX"
    pub address: String,
    /// Connected to Windows
    pub connected: bool,
    /// dBm: of the link when connected, else of its last advertisement
    pub rssi: Option<i32>,
    /// The link's connection interval (1.25 ms units), peripheral latency
    /// (connection events) and supervision timeout (10 ms units)
    pub interval: Option<u32>,
    pub latency: Option<u32>,
    pub timeout: Option<u32>,
    /// ACL from Windows to the peripheral, and back (since the adapter
    /// opened)
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    /// How long it has been connected
    pub seconds: u64,
    /// Seconds since it advertised last; None: not seen
    pub seen: Option<u64>,
}

/// How long packets took through the broker in the last second
/// (microseconds): from the sender (BTstack, Windows) to the adapter
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Transit {
    pub median_us: u32,
    pub p99_us: u32,
    pub packets: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedRadioStatus {
    pub state: SharedRadioState,
    /// Why sharing failed, kept until it starts again
    pub error: Option<String>,
    /// The selected peripherals (empty until the adapter opens)
    pub peers: Vec<SharedPeerLink>,
    /// Classic audio's packets (this host to the adapter) and Windows' (to
    /// its peripherals); None: none in the last second
    pub audio_transit: Option<Transit>,
    pub guest_transit: Option<Transit>,
}

impl SharedRadioStatus {
    fn new(state: SharedRadioState, error: Option<String>) -> Self {
        Self { state, error, peers: Vec::new(), audio_transit: None, guest_transit: None }
    }
}

/// Called when the shared radio's state changes (on the thread that saw it)
pub type SharedRadioHook = Arc<dyn Fn(&SharedRadioStatus) + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The status, told to the hook when it changes
struct StatusCell {
    status: Mutex<SharedRadioStatus>,
    hook: Option<SharedRadioHook>,
}

impl StatusCell {
    fn new(hook: Option<SharedRadioHook>) -> Self {
        Self { status: Mutex::new(SharedRadioStatus::new(SharedRadioState::Starting, None)), hook }
    }

    fn tell(&self) {
        if let Some(hook) = &self.hook {
            hook(&lock(&self.status));
        }
    }

    fn update(&self, f: impl FnOnce(&mut SharedRadioStatus)) {
        let mut s = lock(&self.status);
        let before = s.clone();
        f(&mut s);
        if *s != before
            && let Some(hook) = &self.hook
        {
            hook(&s);
        }
    }
}

/// Transit times of one report (microseconds)
#[derive(Default)]
struct Samples(Vec<u32>);

impl Samples {
    fn add(&mut self, since: Instant) {
        if self.0.len() < TRANSIT_SAMPLES {
            self.0.push(u32::try_from(since.elapsed().as_micros()).unwrap_or(u32::MAX));
        }
    }

    /// Median, 99th percentile and count since the last take
    fn take(&mut self) -> Option<Transit> {
        if self.0.is_empty() {
            return None;
        }
        self.0.sort_unstable();
        let n = self.0.len();
        let t = Transit { median_us: self.0[n / 2], p99_us: self.0[(n * 99 / 100).min(n - 1)], packets: n as u32 };
        self.0.clear();
        Some(t)
    }
}

/// Where the broker's packets go
struct Wires {
    usb: Option<UsbTransport>,
    /// To BTstack
    upstream: Option<Upstream>,
    /// To Windows' virtual controller (its thread)
    radio: Option<Sender<ToRadio>>,
    /// The adapter's address is known: Windows may attach
    addressed: Arc<AtomicBool>,
    status: Arc<StatusCell>,
}

impl Wires {
    fn to_radio(&self, m: ToRadio) {
        if let Some(r) = &self.radio {
            let _ = r.send(m);
        }
    }
}

impl Io for Wires {
    fn physical(&mut self, p: &[u8]) {
        if let Some(usb) = &mut self.usb
            && !usb.send(p[0], &p[1..])
        {
            tracing::debug!(target: "shared_radio", "adapter refused a packet of type {}", p[0]);
        }
    }

    fn primary(&mut self, p: &[u8]) {
        if let Some(u) = &self.upstream {
            u.deliver(p[0], &p[1..]);
        }
    }

    fn guest(&mut self, p: &[u8]) {
        self.to_radio(ToRadio::Guest(p.to_vec()));
    }

    fn advertisement(&mut self, event: &[u8]) {
        self.to_radio(ToRadio::Advertisement(event.to_vec()));
    }

    fn bd_addr(&mut self, addr: [u8; 6]) {
        self.to_radio(ToRadio::BdAddr(addr));
        self.addressed.store(true, Ordering::Release);
    }

    fn links_changed(&mut self, any: bool) {
        self.status.update(|s| {
            if any {
                s.state = SharedRadioState::Connected;
            } else if s.state == SharedRadioState::Connected {
                s.state = SharedRadioState::Attached;
            }
        });
    }
}

struct Core {
    broker: Broker,
    wires: Wires,
    audio: Samples,
    guest: Samples,
}

/// The adapter's packets, before BTstack sees them (on the USB threads)
struct Tap {
    core: Weak<Mutex<Core>>,
}

impl UpstreamTap for Tap {
    fn deliver(&self, packet_type: u8, packet: &[u8]) {
        let Some(core) = self.core.upgrade() else { return };
        let mut h4 = Vec::with_capacity(packet.len() + 1);
        h4.push(packet_type);
        h4.extend_from_slice(packet);
        let mut c = lock(&core);
        let Core { broker, wires, .. } = &mut *c;
        if packet_type == 4 && packet.first() == Some(&0x3E) {
            broker.advertising(wires, &h4);
        }
        broker.on_packet(wires, &h4);
    }
}

pub struct SharedRadio {
    /// The adapter, "VID:PID"
    adapter: String,
    /// The LE peripherals Windows may connect to, "XX:XX:XX:XX:XX:XX"
    peers: Vec<String>,
    on_status: Option<SharedRadioHook>,
    core: Option<Arc<Mutex<Core>>>,
    threads: Vec<JoinHandle<()>>,
    stop: Arc<AtomicBool>,
    /// The H4 packet being sent (reused)
    packet: Vec<u8>,
}

impl SharedRadio {
    pub fn new(adapter: &str, peers: &[String], on_status: Option<SharedRadioHook>) -> Self {
        Self {
            adapter: adapter.into(),
            peers: peers.to_vec(),
            on_status,
            core: None,
            threads: Vec::new(),
            stop: Arc::new(AtomicBool::new(false)),
            packet: Vec::new(),
        }
    }
}

impl HciBackend for SharedRadio {
    fn is_async(&self) -> bool {
        false
    }

    fn open(&mut self, upstream: Upstream) -> Result<(), String> {
        self.close();
        self.stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(StatusCell::new(self.on_status.clone()));
        status.tell();
        let opened = self.open_adapter(&upstream, &status);
        match opened {
            Ok(core) => {
                if let Err(e) = self.start_sharing(&core, &status) {
                    // Windows gets nothing; this host's audio goes on
                    tracing::warn!(target: "shared_radio", "{e}");
                    status.update(|s| {
                        s.state = SharedRadioState::Stopped;
                        s.error = Some(e);
                    });
                }
                self.start_ticker(&core, &status);
                self.core = Some(core);
                Ok(())
            }
            Err(e) => {
                status.update(|s| {
                    s.state = SharedRadioState::Stopped;
                    s.error = Some(e.clone());
                });
                Err(e)
            }
        }
    }

    fn send(&mut self, kind: u8, bytes: &[u8]) -> bool {
        let started = Instant::now();
        let Some(core) = &self.core else { return false };
        self.packet.clear();
        self.packet.push(kind);
        self.packet.extend_from_slice(bytes);
        let mut c = lock(core);
        let Core { broker, wires, audio, .. } = &mut *c;
        if wires.usb.is_none() {
            return false;
        }
        if broker.primary_packet(wires, &self.packet) && kind == 2 {
            audio.add(started);
        }
        true
    }

    fn set_bootloader(&mut self, on: bool) {
        if let Some(core) = &self.core
            && let Some(usb) = lock(core).wires.usb.as_mut()
        {
            usb.set_bootloader(on);
        }
    }

    fn control(&mut self, request: &ControlRequest) -> Result<Vec<u8>, String> {
        let core = self.core.as_ref().ok_or("shared radio: not open")?;
        let mut c = lock(core);
        c.wires.usb.as_mut().ok_or_else(|| "shared radio: not open".to_owned())?.control(request)
    }

    fn usb_descriptors(&mut self) -> Option<UsbDescriptors> {
        lock(self.core.as_ref()?).wires.usb.as_mut()?.usb_descriptors()
    }

    /// Closes the adapter and lets Windows' virtual controller go (Windows
    /// sees it unplugged)
    fn close(&mut self) {
        self.stop.store(true, Ordering::Release);
        let status = if let Some(core) = self.core.take() {
            let (usb, status) = {
                let mut c = lock(&core);
                c.wires.to_radio(ToRadio::Stop);
                c.wires.radio = None;
                c.wires.upstream = None;
                (c.wires.usb.take(), c.wires.status.clone())
            };
            // Outside the lock: the USB threads may wait for it
            if let Some(mut usb) = usb {
                usb.close();
            }
            Some(status)
        } else {
            None
        };
        for t in self.threads.drain(..) {
            let _ = t.join();
        }
        // Tell the UI that sharing is no longer running, keeping any error
        // that stopped it earlier
        if let Some(status) = status {
            status.update(|s| {
                s.state = SharedRadioState::Stopped;
                s.peers.clear();
                s.audio_transit = None;
                s.guest_transit = None;
            });
        }
    }
}

impl SharedRadio {
    /// The adapter, with the broker in front of BTstack
    fn open_adapter(&mut self, upstream: &Upstream, status: &Arc<StatusCell>) -> Result<Arc<Mutex<Core>>, String> {
        let selector = UsbSelector::from_arg(&self.adapter)?;
        let broker = Broker::new(&self.peers, Box::new(Instant::now));
        let peers = broker.snapshot();
        status.update(|s| s.peers = peers);
        let core = Arc::new(Mutex::new(Core {
            broker,
            wires: Wires {
                usb: None,
                upstream: Some(upstream.clone()),
                radio: None,
                addressed: Arc::new(AtomicBool::new(false)),
                status: status.clone(),
            },
            audio: Samples::default(),
            guest: Samples::default(),
        }));
        let mut usb = UsbTransport::new(selector);
        // Outside the lock: packets may arrive at once
        usb.open(upstream.tapped(Arc::new(Tap { core: Arc::downgrade(&core) })))?;
        lock(&core).wires.usb = Some(usb);
        Ok(core)
    }

    /// Serves Windows' virtual controller and has usbip.exe attach it:
    /// the USB/IP server, the virtual controller's thread and the attach
    fn start_sharing(&mut self, core: &Arc<Mutex<Core>>, status: &Arc<StatusCell>) -> Result<(), String> {
        let exe = usbip::usbip_exe()?;
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("USB/IP server: {e}"))?;
        let port = listener.local_addr().map_err(|e| format!("USB/IP server: {e}"))?.port();
        listener.set_nonblocking(true).map_err(|e| format!("USB/IP server: {e}"))?;
        let (tx, rx) = mpsc::channel();
        let addressed = {
            let mut c = lock(core);
            c.wires.radio = Some(tx.clone());
            if let Some(addr) = c.broker.bd_addr {
                c.wires.bd_addr(addr);
            }
            c.wires.addressed.clone()
        };
        status.update(|s| s.state = SharedRadioState::Waiting);
        let stop = self.stop.clone();
        self.threads.push(thread::spawn(move || usbip::serve(listener, tx, stop)));
        let (radio_core, radio_status) = (Arc::downgrade(core), status.clone());
        self.threads.push(thread::spawn(move || run_radio(rx, radio_core, radio_status)));
        let (stop, status) = (self.stop.clone(), status.clone());
        self.threads.push(thread::spawn(move || {
            if let Err(e) = usbip::attach(exe, port, || addressed.load(Ordering::Acquire), &stop) {
                tracing::warn!(target: "shared_radio", "{e}");
                status.update(|s| {
                    s.state = SharedRadioState::Stopped;
                    s.error = Some(e);
                });
            }
        }));
        Ok(())
    }

    /// Once a second: the links' RSSI is read, Diagnostics gets the
    /// peripherals and transit times
    fn start_ticker(&mut self, core: &Arc<Mutex<Core>>, status: &Arc<StatusCell>) {
        let (core, status, stop) = (Arc::downgrade(core), status.clone(), self.stop.clone());
        self.threads.push(thread::spawn(move || {
            loop {
                for _ in 0..10 {
                    if stop.load(Ordering::Acquire) {
                        return;
                    }
                    thread::sleep(TICK / 10);
                }
                let Some(core) = core.upgrade() else { return };
                let (peers, audio, guest) = {
                    let mut c = lock(&core);
                    let Core { broker, wires, audio, guest } = &mut *c;
                    broker.tick(wires);
                    (broker.snapshot(), audio.take(), guest.take())
                };
                if stop.load(Ordering::Acquire) {
                    return;
                }
                status.update(|s| {
                    s.peers = peers;
                    s.audio_transit = audio;
                    s.guest_transit = guest;
                });
            }
        }));
    }
}

/// Windows' virtual controller, until the radio closes: Windows' requests,
/// and what the broker has for Windows
fn run_radio(rx: Receiver<ToRadio>, core: Weak<Mutex<Core>>, status: Arc<StatusCell>) {
    let mut radio: Radio<std::net::TcpStream> = Radio::default();
    for m in rx {
        let done = match m {
            ToRadio::Stop => break,
            ToRadio::Attached(stream) => {
                radio.attach(stream);
                status.update(|s| {
                    if s.state == SharedRadioState::Waiting {
                        s.state = SharedRadioState::Attached;
                    }
                });
                Ok(())
            }
            ToRadio::Detached => {
                radio.close();
                if let Some(core) = core.upgrade() {
                    let mut c = lock(&core);
                    let Core { broker, wires, .. } = &mut *c;
                    broker.guest_closed(wires);
                }
                status.update(|s| {
                    if s.state != SharedRadioState::Stopped {
                        s.state = SharedRadioState::Waiting;
                    }
                });
                Ok(())
            }
            ToRadio::Urb(u) => match radio.urb(&u) {
                Ok(Some(p)) => {
                    let Some(core) = core.upgrade() else { break };
                    let answer = {
                        let mut c = lock(&core);
                        let Core { broker, wires, guest, .. } = &mut *c;
                        if broker.guest_packet(wires, &p) {
                            if p[0] == 2 {
                                guest.add(u.received);
                            }
                            None
                        } else if p[0] == 1 {
                            radio.vc.command(&p)
                        } else {
                            None
                        }
                    };
                    answer.map_or(Ok(()), |a| radio.deliver(&a))
                }
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            },
            ToRadio::Guest(p) => radio.deliver(&p),
            ToRadio::Advertisement(event) => {
                match radio.vc.scanning.then(|| vhci::advertising_report(&event, radio.vc.extended_scan)).flatten() {
                    Some(report) => radio.deliver(&report),
                    None => Ok(()),
                }
            }
            ToRadio::BdAddr(addr) => {
                radio.vc.bd_addr = Some(addr);
                Ok(())
            }
        };
        if let Err(e) = done
            && radio.attached()
        {
            // Its connection ends: Windows sees the controller unplugged
            tracing::warn!(target: "shared_radio", "virtual controller: {e}");
            radio.close();
        }
    }
    radio.close();
}

impl Drop for SharedRadio {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transit_times() {
        let mut s = Samples::default();
        assert_eq!(s.take(), None);
        s.0 = (1..=200).rev().collect();
        assert_eq!(s.take(), Some(Transit { median_us: 101, p99_us: 199, packets: 200 }));
        assert!(s.0.is_empty());
    }
}
