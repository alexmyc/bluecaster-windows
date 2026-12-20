//! The HCI transport as BTstack sees it, implemented by a Rust backend
//! (crate hci-transport: WinUSB via nusb, H4 over TCP).
//!
//! BTstack calls open / close / send on its thread. The backend's I/O threads
//! hand received packets to an [`Upstream`], which queues them and wakes the
//! run loop; they reach BTstack there, with its pre-buffer in front.
//!
//! # LE hidden
//!
//! btstack_config.h compiles LE in (ENABLE_BLE, ...), and BTstack's HCI init
//! then sets up LE on every dual-mode controller: LE Read Buffer Size, Write
//! LE Host Supported, LE Set Event Mask, LE data length, LE Read White List
//! Size, LE Read Maximum Advertising Data Length, LE Set Host Feature, and the
//! Set Event Mask with the LE Meta event. Without LE Audio none of that is
//! wanted: a controller that never answers one of them stalls init, and Write
//! LE Host Supported makes the PC a dual-mode host to every headset. BTstack
//! gates each of those steps on the LE Supported (Controller) feature bit or
//! on a supported-commands bit, so clearing those bits in the controller's
//! answers, before BTstack sees them, gives the HCI init of a build without
//! LE (as v1's transport wrapper did).
//!
//! One LE command is sent anyway: hci_run() sends LE Set Scan Parameters once
//! HCI is working, with or without LE on the controller (ENABLE_LE_CENTRAL).
//! While hidden, LE commands are answered here as a controller without LE
//! would (Command Complete, Unknown HCI Command) and never reach the
//! controller. HCI captures (hci_dump, in hci.c) show the answers as BTstack
//! saw them, and the LE commands answered here.
//!
//! Hidden is the default of every run; [`crate::Stack::set_le_hidden`]
//! (before hci_init) turns it off when LE Audio is on.
//!
//! # SCO hidden
//!
//! ENABLE_SCO_OVER_HCI (headset microphone) makes HCI init send Write
//! Synchronous Flow Control Enable and Write Default Erroneous Data
//! Reporting to every controller that lists them; BTstack has no switch for
//! it at run time. Without voice ([`crate::Stack::set_sco_hidden`], the
//! default of every run) their supported-commands bits are cleared the same
//! way, so HCI init stays as it was without SCO support.
//!
//! # Address resolution hidden
//!
//! ENABLE_LE_PRIVACY_ADDRESS_RESOLUTION makes BTstack fill the controller's
//! resolving list with the IRKs of all LE bonds and turn address resolution
//! on whenever the controller lists LE Set Address Resolution Enable. The
//! controller then reports resolved identity addresses instead of the
//! resolvable private addresses LE Audio's connection code works with. Only
//! for keyboards and mice without LE Audio
//! ([`crate::Stack::set_address_resolution_hidden`]) is the bit left as the
//! controller sent it; in every other run it is cleared, and BTstack never
//! touches the resolving list.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::consts::{
    ERROR_CODE_UNKNOWN_HCI_COMMAND, HCI_ACL_DATA_PACKET, HCI_COMMAND_DATA_PACKET, HCI_EVENT_COMMAND_COMPLETE,
    HCI_EVENT_PACKET, HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS, HCI_OPCODE_READ_LOCAL_SUPPORTED_FEATURES,
    HCI_OPCODE_WRITE_LE_HOST_SUPPORTED, OGF_LE_CONTROLLER, TIMER_EARLY_ACL, TIMER_ENCRYPTION_GATE,
};
use crate::early_acl::EarlyAcl;
use crate::encryption_gate::{Gate, HOLD_LIMIT_MS};
use crate::{GENERATION, WAKE_APP, WAKE_FLAGS, post_wake};

/// An HCI transport for BTstack
pub trait HciBackend: Send {
    /// Asynchronous backends return from [`send`](Self::send) before the
    /// packet is out and report it with [`Upstream::packet_sent`]; BTstack
    /// then asks [`can_send`](Self::can_send) before each packet.
    /// Synchronous ones (TCP) are done when `send` returns.
    fn is_async(&self) -> bool;
    /// Opens the device and starts receiving; packets go to `upstream`
    fn open(&mut self, upstream: Upstream) -> Result<(), String>;
    /// Stops receiving and releases the device. May be called more than
    /// once, and without a successful open.
    fn close(&mut self);
    /// Asynchronous backends: whether a packet of this type can be sent now
    fn can_send(&mut self, _packet_type: u8) -> bool {
        true
    }
    /// Sends one packet (H4 packet type, packet without type byte)
    fn send(&mut self, packet_type: u8, packet: &[u8]) -> bool;
    /// The controller runs its bootloader (an Intel controller before its
    /// firmware download): events also arrive on the ACL data pipe (an
    /// Intel bootloader answers there), and close sends no HCI Reset (a
    /// bootloader does not know it; one was seen to answer nothing after
    /// it). Off again at every open. Transports that tell packet types
    /// apart and have no reset on close (H4) ignore it.
    fn set_bootloader(&mut self, _on: bool) {}
    /// A control transfer on the device's default pipe, for a chip loader
    /// (vendor registers, string descriptors): IN gives the bytes read, OUT
    /// none. Transports without one (H4) refuse it.
    fn control(&mut self, _request: &ControlRequest) -> Result<Vec<u8>, String> {
        Err("not a USB transport".into())
    }
    /// The open device's USB descriptors, for a chip report
    fn usb_descriptors(&mut self) -> Option<UsbDescriptors> {
        None
    }
    /// Whether this backend is an "H2" (USB isochronous) transport: BTstack
    /// then sizes SCO payloads to 3 ms of audio, takes
    /// HCI_EVENT_SCO_CAN_SEND_NOW from the transport as its send token
    /// (deliver it as an event: `[0x6F, 0]`) and calls
    /// [`set_sco_config`](Self::set_sco_config). Only asynchronous backends
    /// can be; TCP returns false (SCO flows like ACL there).
    fn is_h2(&self) -> bool {
        false
    }
    /// BTstack's set_sco_config (H2 only): the voice setting (bit 0x0020:
    /// 16-bit samples) and the number of SCO connections (0: none left).
    /// The USB backend starts or stops its isochronous pipes here.
    fn set_sco_config(&mut self, _voice_setting: u16, _connections: u8) {}
    /// Whether SCO data can flow now (H2: the isochronous pipes run). Read
    /// when an audio connection is up, after BTstack's set_sco_config.
    fn sco_ready(&self) -> bool {
        true
    }
}

/// Which of the shim's transport tables BTstack gets
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransportKind {
    Sync = 0,
    Async = 1,
    /// Asynchronous, named "H2_..." (SCO over USB isochronous)
    H2 = 2,
}

/// bmRequestType's type bits
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlKind {
    Standard,
    Class,
    Vendor,
}

/// bmRequestType's recipient bits
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRecipient {
    Device,
    Interface,
    Endpoint,
    Other,
    /// Recipient bits USB leaves reserved (4..=31), sent as they are
    /// (Developer > Debug only; WinUSB transport, OUT only)
    Reserved(u8),
}

/// The data stage: IN with the length to read, or OUT with the bytes
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlData {
    In(u16),
    Out(Vec<u8>),
}

/// A USB control transfer ([`HciBackend::control`])
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlRequest {
    pub kind: ControlKind,
    pub recipient: ControlRecipient,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub data: ControlData,
}

impl ControlRequest {
    /// GET_DESCRIPTOR of a string (USB 2.0 9.4.3), US English
    pub fn string_descriptor(index: u8) -> ControlRequest {
        ControlRequest {
            kind: ControlKind::Standard,
            recipient: ControlRecipient::Device,
            request: 0x06,
            value: 0x0300 | index as u16,
            index: 0x0409,
            data: ControlData::In(255),
        }
    }

    /// GET_DESCRIPTOR of the device descriptor (USB 2.0 9.4.3)
    pub fn device_descriptor() -> ControlRequest {
        ControlRequest {
            kind: ControlKind::Standard,
            recipient: ControlRecipient::Device,
            request: 0x06,
            value: 0x0100,
            index: 0,
            data: ControlData::In(18),
        }
    }

    /// The 8-byte SETUP packet: bmRequestType, bRequest, wValue, wIndex,
    /// wLength (little endian)
    pub fn setup_packet(&self) -> [u8; 8] {
        let (dir, len) = match &self.data {
            ControlData::In(n) => (0x80, *n),
            ControlData::Out(d) => (0x00, d.len() as u16),
        };
        let kind = match self.kind {
            ControlKind::Standard => 0,
            ControlKind::Class => 1,
            ControlKind::Vendor => 2,
        };
        let recipient = match self.recipient {
            ControlRecipient::Device => 0,
            ControlRecipient::Interface => 1,
            ControlRecipient::Endpoint => 2,
            ControlRecipient::Other => 3,
            ControlRecipient::Reserved(bits) => bits & 0x1F,
        };
        let [v0, v1] = self.value.to_le_bytes();
        let [i0, i1] = self.index.to_le_bytes();
        let [l0, l1] = len.to_le_bytes();
        [dir | kind << 5 | recipient, self.request, v0, v1, i0, i1, l0, l1]
    }

    /// The SETUP packet's fields for a log line: "IN vendor/device 0x63
    /// value 0x0000 index 0x0000 length 4"
    pub fn describe(&self) -> String {
        let (dir, len) = match &self.data {
            ControlData::In(n) => ("IN", *n as usize),
            ControlData::Out(d) => ("OUT", d.len()),
        };
        let kind = match self.kind {
            ControlKind::Standard => "standard",
            ControlKind::Class => "class",
            ControlKind::Vendor => "vendor",
        };
        let recipient = match self.recipient {
            ControlRecipient::Device => "device".to_owned(),
            ControlRecipient::Interface => "interface".to_owned(),
            ControlRecipient::Endpoint => "endpoint".to_owned(),
            ControlRecipient::Other => "other".to_owned(),
            ControlRecipient::Reserved(bits) => format!("reserved 0x{:02X}", bits & 0x1F),
        };
        format!(
            "{dir} {kind}/{recipient} 0x{:02X} value 0x{:04X} index 0x{:04X} length {len}",
            self.request, self.value, self.index
        )
    }
}

/// A USB device's descriptors as the OS keeps them
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbDescriptors {
    /// The device descriptor (18 bytes)
    pub device: Vec<u8>,
    /// Each configuration descriptor with its interfaces and endpoints
    pub configurations: Vec<Vec<u8>>,
    /// One line per interface setting: "interface 0 alt 0 class E0/01/01:
    /// 0x81 interrupt 16, 0x02 bulk 64, 0x82 bulk 64"
    pub summary: Vec<String>,
}

/// The way back from a backend's I/O threads into BTstack. Belongs to one
/// run: after the stack it was opened for has stopped, it does nothing.
#[derive(Clone)]
pub struct Upstream {
    generation: u64,
    /// [`Upstream::tapped`]: the controller's packets go here instead
    tap: Option<Arc<dyn UpstreamTap>>,
}

impl std::fmt::Debug for Upstream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upstream").field("generation", &self.generation).field("tapped", &self.tap.is_some()).finish()
    }
}

/// Sees a backend's received packets before BTstack does (a backend that
/// wraps another: the shared radio, which shares the controller with
/// Windows). It passes on BTstack's with the untapped [`Upstream`].
pub trait UpstreamTap: Send + Sync {
    /// A packet from the controller (H4 packet type, packet without it)
    fn deliver(&self, packet_type: u8, packet: &[u8]);
}

struct RxQueue {
    packets: VecDeque<(u8, Vec<u8>)>,
    /// Buffers of delivered packets, reused
    free: Vec<Vec<u8>>,
}

static RX: Mutex<RxQueue> = Mutex::new(RxQueue { packets: VecDeque::new(), free: Vec::new() });
static SENT: AtomicU32 = AtomicU32::new(0);
static FAILED: AtomicBool = AtomicBool::new(false);
static LOSS_EXPECTED: AtomicBool = AtomicBool::new(false);
/// The controller's answer to Read Local Supported Commands of this run, as
/// it sent it: 0 not seen, 1 without, 2 with the isochronous commands
static CONTROLLER_ISO: AtomicU8 = AtomicU8::new(0);

thread_local! {
    static BACKEND: RefCell<Option<Box<dyn HciBackend>>> = const { RefCell::new(None) };
    static OPEN: Cell<bool> = const { Cell::new(false) };
    /// The controller's LE support is hidden from BTstack (module docs)
    static LE_HIDDEN: Cell<bool> = const { Cell::new(true) };
    /// A firmware loader in the app drives the transport (before HCI init):
    /// received packets go to it, not to BTstack
    static RAW: Cell<bool> = const { Cell::new(false) };
    /// The open adapter's broken commands ([`broken_command_bits`])
    static BROKEN: Cell<&'static [(usize, u8)]> = const { Cell::new(&[]) };
    /// The SCO commands of HCI init are hidden from BTstack (module docs)
    static SCO_HIDDEN: Cell<bool> = const { Cell::new(true) };
    /// The controller's address resolution is hidden from BTstack (module
    /// docs)
    static RESOLUTION_HIDDEN: Cell<bool> = const { Cell::new(true) };
    /// Channel requests held until their link is encrypted
    /// ([`crate::encryption_gate`])
    static GATE: RefCell<Gate> = RefCell::new(Gate::default());
    /// ACL data held until its connection is known ([`crate::early_acl`])
    static EARLY: RefCell<EarlyAcl> = RefCell::new(EarlyAcl::default());
    /// True on the BTstack thread while `bluecaster_rs_on_wake` is inside its
    /// bounded drain loop, so synchronous `packet_sent()` completions avoid
    /// redundant `SetEvent` / `WaitForMultipleObjects` kernel round-trips.
    static IN_WAKE_LOOP: Cell<bool> = const { Cell::new(false) };
}

pub(crate) fn set_in_wake_loop(in_loop: bool) {
    IN_WAKE_LOOP.with(|w| w.set(in_loop));
}

pub(crate) fn has_pending_sent() -> bool {
    SENT.load(Ordering::Acquire) > 0
}

/// Whether the controller lists LE Set Address Resolution Enable, as it
/// sent its supported commands: 0 not seen, 1 no, 2 yes
static CONTROLLER_RESOLUTION: AtomicU8 = AtomicU8::new(0);

// ---- Address resolution hidden ----

/// LE Set Address Resolution Enable in the supported commands (hci.c,
/// SUPPORTED_HCI_COMMAND_LE_SET_ADDRESS_RESOLUTION_ENABLE): BTstack keeps the
/// controller's resolving list (ENABLE_LE_PRIVACY_ADDRESS_RESOLUTION) only
/// when it is set
pub const ADDRESS_RESOLUTION_COMMAND_BIT: (usize, u8) = (35, 1);

/// See [`crate::Stack::set_address_resolution_hidden`]. False (and no
/// change) once a backend is installed.
pub(crate) fn set_resolution_hidden(hidden: bool) -> bool {
    if BACKEND.with(|b| b.borrow().is_some()) {
        return false;
    }
    RESOLUTION_HIDDEN.with(|h| h.set(hidden));
    true
}

pub(crate) fn resolution_hidden() -> bool {
    RESOLUTION_HIDDEN.with(|h| h.get())
}

/// See [`crate::Stack::controller_address_resolution`]
pub(crate) fn controller_resolution() -> Option<bool> {
    match CONTROLLER_RESOLUTION.load(Ordering::Acquire) {
        0 => None,
        v => Some(v == 2),
    }
}

/// Whether a successful Read Local Supported Commands answer lists LE Set
/// Address Resolution Enable; None for every other packet
pub fn address_resolution_in(packet: &[u8]) -> Option<bool> {
    if packet.len() < 6 + 64 || packet[0] != HCI_EVENT_COMMAND_COMPLETE || packet[5] != 0 {
        return None;
    }
    let opcode = u16::from_le_bytes([packet[3], packet[4]]);
    let (octet, bit) = ADDRESS_RESOLUTION_COMMAND_BIT;
    (opcode == HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS).then(|| packet[6 + octet] & (1 << bit) != 0)
}

// ---- SCO hidden ----

/// The supported-commands bits (octet, bit) BTstack's HCI init sends a
/// command for because ENABLE_SCO_OVER_HCI is compiled in: Write
/// Synchronous Flow Control Enable and Write Default Erroneous Data
/// Reporting (hci.c, SUPPORTED_HCI_COMMANDS)
pub const SCO_INIT_COMMAND_BITS: [(usize, u8); 2] = [(10, 4), (18, 3)];

/// See [`crate::Stack::set_sco_hidden`]. False (and no change) once a
/// backend is installed.
pub(crate) fn set_sco_hidden(hidden: bool) -> bool {
    if BACKEND.with(|b| b.borrow().is_some()) {
        return false;
    }
    SCO_HIDDEN.with(|h| h.set(hidden));
    true
}

pub(crate) fn sco_hidden() -> bool {
    SCO_HIDDEN.with(|h| h.get())
}

// ---- LE hidden: pure functions ----

/// The supported-commands bits (octet, bit) of the LE commands BTstack looks
/// up in hci.c (SUPPORTED_HCI_COMMANDS): Write LE Host Supported, LE Read
/// Remote Features, LE Write Suggested Default Data Length, LE Set Address
/// Resolution Enable, LE Read Maximum Data Length, LE Set Default PHY, LE Set
/// Extended Advertising Enable (checked without the LE feature bit), LE Read
/// Buffer Size v2, LE Set Host Feature, LE Read Minimum Supported Connection
/// Interval
pub const LE_HIDDEN_COMMAND_BITS: [(usize, u8); 10] =
    [(24, 6), (27, 5), (34, 0), (35, 1), (35, 3), (35, 5), (36, 5), (41, 5), (44, 1), (48, 7)];

/// LMP feature bit 38, LE Supported (Controller): octet 4, bit 6
pub const LE_SUPPORTED_FEATURE: (usize, u8) = (4, 6);

/// LE Read Buffer Size v2 in the supported commands: the controller has the
/// isochronous channels LE Audio streams over (Bluetooth 5.2)
pub const ISO_COMMAND_BIT: (usize, u8) = (41, 5);

/// Whether a successful Read Local Supported Commands answer lists the
/// isochronous commands; None for every other packet
pub fn iso_commands_in(packet: &[u8]) -> Option<bool> {
    if packet.len() < 6 + 64 || packet[0] != HCI_EVENT_COMMAND_COMPLETE || packet[5] != 0 {
        return None;
    }
    let opcode = u16::from_le_bytes([packet[3], packet[4]]);
    let (octet, bit) = ISO_COMMAND_BIT;
    (opcode == HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS).then(|| packet[6 + octet] & (1 << bit) != 0)
}

/// The opcode of a command that is answered locally while LE is hidden (an
/// LE controller command, OGF 0x08, or Write LE Host Supported), None for
/// every other packet
pub fn le_hidden_intercept(packet_type: u8, packet: &[u8]) -> Option<u16> {
    if packet_type != HCI_COMMAND_DATA_PACKET || packet.len() < 3 {
        return None;
    }
    let opcode = u16::from_le_bytes([packet[0], packet[1]]);
    (opcode >> 10 == OGF_LE_CONTROLLER || opcode == HCI_OPCODE_WRITE_LE_HOST_SUPPORTED).then_some(opcode)
}

/// The answer of a controller without LE to `opcode`: Command Complete, one
/// command allowed, Unknown HCI Command
pub fn le_hidden_command_complete(opcode: u16) -> [u8; 6] {
    let [lo, hi] = opcode.to_le_bytes();
    [HCI_EVENT_COMMAND_COMPLETE, 4, 1, lo, hi, ERROR_CODE_UNKNOWN_HCI_COMMAND]
}

/// Clears the controller's LE support in an event before BTstack sees it:
/// the LE feature bit in Read Local Supported Features, the LE command bits
/// in Read Local Supported Commands. Other events are left alone.
pub fn le_hidden_patch_event(packet: &mut [u8]) {
    // Command Complete: event code, length, num packets, opcode (2), status,
    // return parameters
    if packet.len() < 6 || packet[0] != HCI_EVENT_COMMAND_COMPLETE {
        return;
    }
    let opcode = u16::from_le_bytes([packet[3], packet[4]]);
    let params = &mut packet[6..];
    if opcode == HCI_OPCODE_READ_LOCAL_SUPPORTED_FEATURES && params.len() >= 8 {
        let (octet, bit) = LE_SUPPORTED_FEATURE;
        params[octet] &= !(1u8 << bit);
    } else if opcode == HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS && params.len() >= 64 {
        for (octet, bit) in LE_HIDDEN_COMMAND_BITS {
            params[octet] &= !(1u8 << bit);
        }
    }
}

// ---- Controllers that list commands they cannot do ----

/// Actions ATS2851 dongles ("Actions general adapter")
pub const ATS2851: (u16, u16) = (0x10D7, 0xB012);
/// CSR8510 A10 dongles, many of them clones ("CSR8510 A10", HCI version 10)
pub const CSR8510: (u16, u16) = (0x0A12, 0x0001);

/// The supported-commands bits (octet, bit) to clear for an adapter that
/// lists commands it answers wrongly, so BTstack takes the path it has for a
/// controller without them. ATS2851: Read Encryption Key Size (answered with
/// a Command Status error, which BTstack never gets past; without it BTstack
/// takes the key size as 16), Write Default Erroneous Data Reporting, LE Set
/// Address Resolution Enable and LE Set Extended Advertising Enable
/// (BTstack's switch to the extended LE commands, which the chip also
/// refuses). CSR8510: the SCO commands of HCI init
/// ([`SCO_INIT_COMMAND_BITS`]): Write Synchronous Flow Control Enable gets
/// no answer, and the controller then answers nothing, not even HCI Reset,
/// until it is unplugged (issue #569). BTstack then paces SCO itself, as for
/// any controller without the command.
pub fn broken_command_bits(vid: u16, pid: u16) -> &'static [(usize, u8)] {
    match (vid, pid) {
        ATS2851 => &[(18, 3), (20, 4), (35, 1), (36, 5)],
        CSR8510 => &SCO_INIT_COMMAND_BITS,
        _ => &[],
    }
}

/// Clears `bits` in a successful Read Local Supported Commands answer; other
/// packets are left alone
pub fn patch_broken_commands(packet: &mut [u8], bits: &[(usize, u8)]) {
    if bits.is_empty() || packet.len() < 6 + 64 || packet[0] != HCI_EVENT_COMMAND_COMPLETE || packet[5] != 0 {
        return;
    }
    if u16::from_le_bytes([packet[3], packet[4]]) != HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS {
        return;
    }
    for &(octet, bit) in bits {
        packet[6 + octet] &= !(1u8 << bit);
    }
}

/// See [`crate::Stack::set_le_hidden`]. False (and no change) once a backend
/// is installed.
pub(crate) fn set_le_hidden(hidden: bool) -> bool {
    if BACKEND.with(|b| b.borrow().is_some()) {
        return false;
    }
    LE_HIDDEN.with(|h| h.set(hidden));
    true
}

pub(crate) fn le_hidden() -> bool {
    LE_HIDDEN.with(|h| h.get())
}

/// See [`crate::Stack::controller_iso`]
pub(crate) fn controller_iso() -> Option<bool> {
    match CONTROLLER_ISO.load(Ordering::Acquire) {
        0 => None,
        v => Some(v == 2),
    }
}

impl Upstream {
    fn current(&self) -> bool {
        self.generation == GENERATION.load(Ordering::Acquire)
    }

    /// This run's way back for a backend inside another one: received
    /// packets go to `tap`, and [`packet_sent`](Self::packet_sent) does
    /// nothing (the outer backend is synchronous to BTstack). Failures
    /// still reach BTstack.
    pub fn tapped(&self, tap: Arc<dyn UpstreamTap>) -> Upstream {
        Upstream { generation: self.generation, tap: Some(tap) }
    }

    /// A packet from the controller (H4 packet type, packet without it)
    pub fn deliver(&self, packet_type: u8, packet: &[u8]) {
        if !self.current() {
            return;
        }
        if let Some(tap) = &self.tap {
            tap.deliver(packet_type, packet);
            return;
        }
        {
            let mut q = RX.lock().unwrap_or_else(|e| e.into_inner());
            let mut buf = q.free.pop().unwrap_or_default();
            buf.clear();
            buf.extend_from_slice(packet);
            q.packets.push_back((packet_type, buf));
        }
        post_wake();
    }

    /// Asynchronous backends: the packet of the last `send` is out
    pub fn packet_sent(&self) {
        if !self.current() || self.tap.is_some() {
            return;
        }
        SENT.fetch_add(1, Ordering::AcqRel);
        if !IN_WAKE_LOOP.with(|w| w.get()) {
            post_wake();
        }
    }

    /// The device stopped working for good (unplugged, I/O errors); see
    /// [`crate::Stack::transport_failed`]. The app is woken up.
    pub fn fail(&self, why: &str) {
        if !self.current() {
            return;
        }
        if !FAILED.swap(true, Ordering::AcqRel) {
            if loss_expected() {
                tracing::info!(target: "hci", "HCI transport stopped as expected: {why}");
            } else {
                tracing::error!(target: "hci", "HCI transport failed: {why}");
            }
        }
        WAKE_FLAGS.fetch_or(WAKE_APP, Ordering::AcqRel);
        post_wake();
    }

    /// Whether this run's transport has already reported a fatal failure.
    pub fn has_failed(&self) -> bool {
        self.current() && FAILED.load(Ordering::Acquire)
    }
}

/// The adapter may go away now (the PC is going to sleep): a transport
/// failure is then reported as information, not as an error. Stays set,
/// also across runs, until cleared.
pub fn expect_transport_loss(expected: bool) {
    LOSS_EXPECTED.store(expected, Ordering::Release);
}

pub(crate) fn loss_expected() -> bool {
    LOSS_EXPECTED.load(Ordering::Acquire)
}

/// Clears what a previous run left
pub(crate) fn reset() {
    let mut q = RX.lock().unwrap_or_else(|e| e.into_inner());
    if !q.packets.is_empty() {
        tracing::debug!(target: "hci", "transport reset: {} queued packet(s) dropped", q.packets.len());
    }
    q.packets.clear();
    SENT.store(0, Ordering::Release);
    FAILED.store(false, Ordering::Release);
    CONTROLLER_ISO.store(0, Ordering::Release);
    CONTROLLER_RESOLUTION.store(0, Ordering::Release);
    LE_HIDDEN.with(|h| h.set(true));
    SCO_HIDDEN.with(|h| h.set(true));
    RESOLUTION_HIDDEN.with(|h| h.set(true));
    RAW.with(|r| r.set(false));
    BROKEN.with(|b| b.set(&[]));
}

pub(crate) fn failed() -> bool {
    FAILED.load(Ordering::Acquire)
}

pub(crate) fn install(backend: Box<dyn HciBackend>) -> TransportKind {
    let is_async = backend.is_async();
    let h2 = is_async && backend.is_h2();
    tracing::debug!(target: "hci", "transport installed (async {is_async}, H2 {h2})");
    OPEN.with(|o| o.set(false));
    BACKEND.with(|b| *b.borrow_mut() = Some(backend));
    kind()
}

pub(crate) fn is_async() -> bool {
    BACKEND.with(|b| b.borrow().as_ref().is_some_and(|b| b.is_async()))
}

/// The installed backend's kind (synchronous when none)
pub(crate) fn kind() -> TransportKind {
    BACKEND.with(|b| match b.borrow().as_ref() {
        Some(b) if b.is_async() && b.is_h2() => TransportKind::H2,
        Some(b) if b.is_async() => TransportKind::Async,
        _ => TransportKind::Sync,
    })
}

/// The installed backend's [`HciBackend::sco_ready`] (false without one)
pub(crate) fn sco_ready() -> bool {
    BACKEND.with(|b| b.borrow().as_ref().is_some_and(|b| b.sco_ready()))
}

/// BTstack's set_sco_config (the H2 transport only)
pub(crate) fn set_sco_config(voice_setting: u16, connections: u8) {
    tracing::debug!(target: "hci", "SCO config: voice setting 0x{voice_setting:04X}, {connections} connection(s)");
    BACKEND.with(|b| {
        if let Some(backend) = b.borrow_mut().as_mut() {
            backend.set_sco_config(voice_setting, connections);
        }
    });
}

pub(crate) fn open() -> bool {
    if OPEN.with(|o| o.get()) && !failed() {
        // The backend is already open (e.g. after a firmware loader ran in raw
        // mode and handed off via Stack::raw_end()). Reusing the live handle in
        // place avoids tearing down WinUSB (which sends a close-time HCI Reset
        // and clears pipe halts) right before BTstack's own HCI Reset — a
        // double-reset race known to wedge Intel AX200/AX211 controllers.
        {
            let mut q = RX.lock().unwrap_or_else(|e| e.into_inner());
            if !q.packets.is_empty() {
                tracing::debug!(
                    target: "hci",
                    "HCI transport reuse: dropping {} queued packet(s) from raw mode",
                    q.packets.len()
                );
                q.packets.clear();
            }
        }
        SENT.store(0, Ordering::Release);
        EARLY.with(|e| *e.borrow_mut() = EarlyAcl::default());
        GATE.with(|g| *g.borrow_mut() = Gate::default());
        tracing::info!(
            target: "hci",
            "HCI transport already open; reusing live handle for BTstack (skipping close/reopen)"
        );
        return true;
    }
    let upstream = Upstream { generation: GENERATION.load(Ordering::Acquire), tap: None };
    let result = BACKEND.with(|b| match b.borrow_mut().as_mut() {
        Some(backend) => backend.open(upstream),
        None => Err("no HCI backend installed".into()),
    });
    match result {
        Ok(()) => {
            tracing::debug!(target: "hci", "HCI transport opened");
            OPEN.with(|o| o.set(true));
            // A USB adapter's ID from its device descriptor (none over H4)
            let ids = usb_descriptors().and_then(|d| {
                let b = d.device.get(8..12)?;
                Some((u16::from_le_bytes([b[0], b[1]]), u16::from_le_bytes([b[2], b[3]])))
            });
            let bits = ids.map_or(&[][..], |(vid, pid)| broken_command_bits(vid, pid));
            if let (Some((vid, pid)), false) = (ids, bits.is_empty()) {
                tracing::info!(
                    target: "hci",
                    "{vid:04X}:{pid:04X} lists commands it cannot do: hidden from BTstack {bits:?}"
                );
            }
            BROKEN.with(|b| b.set(bits));
            true
        }
        Err(e) => {
            OPEN.with(|o| o.set(false));
            tracing::error!(target: "hci", "cannot open the HCI transport: {e}");
            false
        }
    }
}

pub(crate) fn close() {
    tracing::debug!(target: "hci", "HCI transport closing (open {})", OPEN.with(|o| o.get()));
    OPEN.with(|o| o.set(false));
    BACKEND.with(|b| {
        if let Some(backend) = b.borrow_mut().as_mut() {
            backend.close();
        }
    });
}

/// Closes and drops the backend (end of a run)
pub(crate) fn uninstall() {
    close();
    GATE.with(|g| *g.borrow_mut() = Gate::default());
    EARLY.with(|e| *e.borrow_mut() = EarlyAcl::default());
    BACKEND.with(|b| b.borrow_mut().take());
}

/// Raw mode on or off ([`crate::Stack::raw_begin`])
pub(crate) fn set_raw(on: bool) {
    RAW.with(|r| r.set(on));
    if !on {
        // The loader's "packet sent" reports are not BTstack's: HCI would
        // take one for its first command
        SENT.store(0, Ordering::Release);
    }
}

/// Sends without LE hidden (raw mode)
pub(crate) fn send_raw(packet_type: u8, packet: &[u8]) -> bool {
    let ok = BACKEND.with(|b| b.borrow_mut().as_mut().is_some_and(|b| b.send(packet_type, packet)));
    tracing::trace!(target: "hci", "raw send type 0x{packet_type:02X}, {} bytes: {ok}", packet.len());
    ok
}

/// A control transfer for a chip loader ([`HciBackend::control`])
pub(crate) fn control(request: &ControlRequest) -> Result<Vec<u8>, String> {
    BACKEND.with(|b| match b.borrow_mut().as_mut() {
        Some(b) => b.control(request),
        None => Err("no transport".into()),
    })
}

pub(crate) fn usb_descriptors() -> Option<UsbDescriptors> {
    BACKEND.with(|b| b.borrow_mut().as_mut().and_then(|b| b.usb_descriptors()))
}

pub(crate) fn set_bootloader(on: bool) {
    BACKEND.with(|b| {
        if let Some(backend) = b.borrow_mut().as_mut() {
            backend.set_bootloader(on);
        }
    });
}

pub(crate) fn can_send(packet_type: u8) -> bool {
    BACKEND.with(|b| b.borrow_mut().as_mut().is_some_and(|b| b.can_send(packet_type)))
}

pub(crate) fn send(packet_type: u8, packet: &[u8]) -> bool {
    if le_hidden()
        && let Some(opcode) = le_hidden_intercept(packet_type, packet)
    {
        answer_locally(opcode);
        return true;
    }
    if packet_type == HCI_COMMAND_DATA_PACKET {
        GATE.with(|g| g.borrow_mut().on_command(packet));
    }
    let ok = BACKEND.with(|b| b.borrow_mut().as_mut().is_some_and(|b| b.send(packet_type, packet)));
    tracing::trace!(target: "hci", "send type 0x{packet_type:02X}, {} bytes: {ok}", packet.len());
    ok
}

/// LE hidden: the command is not sent; from the run loop, as after any
/// command, BTstack gets "packet sent" (asynchronous backends: it holds its
/// packet buffer until then) and the Command Complete
fn answer_locally(opcode: u16) {
    tracing::debug!(target: "hci", "LE hidden: answering HCI command 0x{opcode:04x} locally");
    if is_async() {
        SENT.fetch_add(1, Ordering::AcqRel);
    }
    {
        let mut q = RX.lock().unwrap_or_else(|e| e.into_inner());
        let mut buf = q.free.pop().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(&le_hidden_command_complete(opcode));
        q.packets.push_back((HCI_EVENT_PACKET, buf));
    }
    post_wake();
}

/// On the run loop: hands queued completions and packets to BTstack, or
/// in raw mode the packets to `raw` (the app's firmware loader)
pub(crate) fn pump(mut raw: impl FnMut(u8, &[u8])) {
    let sent = SENT.swap(0, Ordering::AcqRel);
    if sent > 0 {
        tracing::trace!(target: "hci", "{sent} packet(s) sent");
    }
    if !RAW.with(|r| r.get()) {
        for _ in 0..sent {
            // SAFETY: on the run loop thread; the shim checks for a handler.
            unsafe { crate::ffi::bluecaster_transport_packet_sent() };
        }
    }
    loop {
        let next = RX.lock().unwrap_or_else(|e| e.into_inner()).packets.pop_front();
        let Some((packet_type, mut buf)) = next else { break };
        // Checked per packet: the loader may end raw mode, and HCI init
        // start, in between
        if RAW.with(|r| r.get()) {
            tracing::trace!(target: "hci", "raw deliver type 0x{packet_type:02X}, {} bytes", buf.len());
            raw(packet_type, &buf);
        } else if packet_type == HCI_ACL_DATA_PACKET && hci_not_ready_for_acl() {
            let handle = if buf.len() >= 2 { u16::from_le_bytes([buf[0], buf[1]]) & 0x0FFF } else { 0 };
            tracing::warn!(
                target: "hci",
                "dropping stale pre-init ACL packet (handle 0x{handle:03X}, {} bytes) while HCI is initializing",
                buf.len()
            );
        } else if packet_type == HCI_ACL_DATA_PACKET && (early_hold(&buf) || gate_hold(&buf)) {
            // Kept until its connection is known, or its link encrypted
        } else {
            let event = packet_type == HCI_EVENT_PACKET;
            if event {
                GATE.with(|g| g.borrow_mut().on_event(&buf));
            }
            deliver(packet_type, &mut buf, le_hidden());
            if event {
                early_release(false);
                gate_release(false);
            }
        }
        let mut q = RX.lock().unwrap_or_else(|e| e.into_inner());
        if q.free.len() < 64 {
            q.free.push(buf);
        }
    }
}

/// Whether HCI is still off or initializing (before `HCI_STATE_WORKING`),
/// so no Bluetooth connection can exist yet and any incoming ACL packet is
/// stale traffic left over from a previous host session.
fn hci_not_ready_for_acl() -> bool {
    if !crate::stack::initialized(crate::stack::INIT_HCI) {
        return true;
    }
    // SAFETY: on the run loop thread, after hci_init.
    matches!(unsafe { crate::ffi::bluecaster_hci_get_state() }, 0 | 1)
}

/// Whether BTstack has a connection for the handle
fn link_known(handle: u16) -> bool {
    // SAFETY: on the run loop thread; BTstack only looks the handle up.
    unsafe { crate::ffi::bluecaster_acl_link_known(handle) != 0 }
}

/// Holds `acl` back if BTstack does not know its connection yet (true)
fn early_hold(acl: &[u8]) -> bool {
    let (held, first, overfull) = EARLY.with(|e| {
        let mut e = e.borrow_mut();
        let first = !e.holding();
        let held = e.hold(acl, link_known);
        (held, first, e.overfull())
    });
    if held && first {
        tracing::debug!(target: "hci", "holding ACL data until its connection is known");
        // SAFETY: on the run loop thread.
        unsafe { crate::ffi::bluecaster_timer_start(TIMER_EARLY_ACL, crate::early_acl::HOLD_LIMIT_MS) };
    }
    if overfull {
        early_release(true);
    }
    held
}

/// Delivers the held packets whose connection BTstack knows now (all of
/// them with `all`: time limit)
fn early_release(all: bool) {
    let (packets, still) = EARLY.with(|e| {
        let mut e = e.borrow_mut();
        if !e.holding() {
            return (Vec::new(), false);
        }
        let packets = e.release(all, link_known);
        (packets, e.holding())
    });
    if packets.is_empty() {
        return;
    }
    tracing::debug!(
        target: "hci",
        "{} held packet(s) delivered {}",
        packets.len(),
        if all { "at the time limit" } else { "after the connection" }
    );
    if !still {
        // SAFETY: on the run loop thread.
        unsafe { crate::ffi::bluecaster_timer_stop(TIMER_EARLY_ACL) };
    }
    let hidden = le_hidden();
    for mut p in packets {
        if !gate_hold(&p) {
            deliver(HCI_ACL_DATA_PACKET, &mut p, hidden);
        }
    }
}

/// The time limit of held ACL data ([`TIMER_EARLY_ACL`])
pub(crate) fn early_timeout() {
    early_release(true);
}

/// Holds `acl` back if its link is not encrypted yet (true)
fn gate_hold(acl: &[u8]) -> bool {
    let (held, first, overfull) = GATE.with(|g| {
        let mut g = g.borrow_mut();
        if !g.waiting_any() {
            return (false, false, false);
        }
        // SAFETY: on the run loop thread; BTstack only looks the handle up.
        g.settle(|h| unsafe { crate::ffi::gap_encryption_key_size(h) });
        let first = !g.holding();
        let held = g.hold(acl);
        (held, first, g.overfull())
    });
    if held && first {
        tracing::debug!(target: "hci", "holding a channel request until its link is encrypted");
        // SAFETY: on the run loop thread.
        unsafe { crate::ffi::bluecaster_timer_start(TIMER_ENCRYPTION_GATE, HOLD_LIMIT_MS) };
    }
    if overfull {
        gate_release(true);
    }
    held
}

/// Delivers the held packets whose link is encrypted now (all of them with
/// `all`: time limit)
fn gate_release(all: bool) {
    let (packets, still) = GATE.with(|g| {
        let mut g = g.borrow_mut();
        // Every event while a link waits: one encrypted without anything
        // held must not hold a later request
        if !all && g.waiting_any() {
            // SAFETY: on the run loop thread; BTstack only looks the handle up.
            g.settle(|h| unsafe { crate::ffi::gap_encryption_key_size(h) });
        }
        if !g.holding() {
            return (Vec::new(), false);
        }
        let packets = g.release(all);
        (packets, g.holding())
    });
    if packets.is_empty() {
        return;
    }
    tracing::debug!(
        target: "hci",
        "{} held packet(s) delivered {}",
        packets.len(),
        if all { "at the time limit" } else { "after encryption" }
    );
    if !still {
        // SAFETY: on the run loop thread.
        unsafe { crate::ffi::bluecaster_timer_stop(TIMER_ENCRYPTION_GATE) };
    }
    let hidden = le_hidden();
    for mut p in packets {
        deliver(HCI_ACL_DATA_PACKET, &mut p, hidden);
    }
}

/// The gate's time limit ([`TIMER_ENCRYPTION_GATE`])
pub(crate) fn gate_timeout() {
    gate_release(true);
}

/// One received packet to BTstack
fn deliver(packet_type: u8, buf: &mut [u8], hidden: bool) {
    if packet_type == HCI_EVENT_PACKET {
        // As the controller sent it, before LE hidden clears its LE bits
        if let Some(iso) = iso_commands_in(buf) {
            tracing::debug!(target: "hci", "supported commands: ISO {}", if iso { "yes" } else { "no" });
            CONTROLLER_ISO.store(if iso { 2 } else { 1 }, Ordering::Release);
        }
        patch_broken_commands(buf, BROKEN.with(|b| b.get()));
        // After the broken ones: an adapter that lists it wrongly does not
        // count as resolving
        if let Some(resolves) = address_resolution_in(buf) {
            CONTROLLER_RESOLUTION.store(if resolves { 2 } else { 1 }, Ordering::Release);
        }
        if resolution_hidden() {
            patch_broken_commands(buf, &[ADDRESS_RESOLUTION_COMMAND_BIT]);
        }
        if sco_hidden() {
            patch_broken_commands(buf, &SCO_INIT_COMMAND_BITS);
        }
        if hidden {
            le_hidden_patch_event(buf);
        }
    }
    tracing::trace!(target: "hci", "deliver type 0x{packet_type:02X}, {} bytes", buf.len());
    if buf.len() <= u16::MAX as usize {
        // SAFETY: on the run loop thread; buf is valid for its length;
        // the shim copies it and checks the size.
        let ok = unsafe { crate::ffi::bluecaster_transport_deliver(packet_type, buf.as_ptr(), buf.len() as u16) };
        if ok == 0 {
            tracing::warn!(target: "hci", "dropped an incoming HCI packet of {} bytes", buf.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{HCI_ACL_DATA_PACKET, HCI_ISO_DATA_PACKET};

    #[test]
    fn address_resolution_is_read_from_the_supported_commands() {
        let mut p = vec![HCI_EVENT_COMMAND_COMPLETE, 68, 1, 0x02, 0x10, 0];
        p.extend([0u8; 64]);
        assert_eq!(address_resolution_in(&p), Some(false));
        let (octet, bit) = ADDRESS_RESOLUTION_COMMAND_BIT;
        p[6 + octet] |= 1 << bit;
        assert_eq!(address_resolution_in(&p), Some(true));
        // Hidden: the bit cleared the way the broken ones are
        patch_broken_commands(&mut p, &[ADDRESS_RESOLUTION_COMMAND_BIT]);
        assert_eq!(address_resolution_in(&p), Some(false));
        // Another command, a failed answer: nothing
        p[5] = 1;
        assert_eq!(address_resolution_in(&p), None);
        assert_eq!(address_resolution_in(&p[..20]), None);
    }

    #[test]
    fn setup_packet_keeps_reserved_recipient_bits() {
        let r = ControlRequest {
            kind: ControlKind::Vendor,
            recipient: ControlRecipient::Reserved(0x1F),
            request: 0x07,
            value: 0x1234,
            index: 0x5678,
            data: ControlData::Out(vec![1, 2, 3, 4]),
        };
        assert_eq!(r.setup_packet(), [0x5F, 0x07, 0x34, 0x12, 0x78, 0x56, 4, 0]);
        assert_eq!(r.describe(), "OUT vendor/reserved 0x1F 0x07 value 0x1234 index 0x5678 length 4");
        let device = ControlRequest { recipient: ControlRecipient::Device, data: ControlData::In(4), ..r };
        assert_eq!(device.setup_packet(), [0xC0, 0x07, 0x34, 0x12, 0x78, 0x56, 4, 0]);
    }

    #[test]
    fn le_commands_are_intercepted() {
        // LE Set Scan Parameters (0x200B), LE Read Buffer Size (0x2002), LE
        // Set Event Mask (0x2001), LE Read Buffer Size v2 (0x2060)
        for opcode in [0x200Bu16, 0x2002, 0x2001, 0x2060, 0x2065, 0x23FF] {
            let [lo, hi] = opcode.to_le_bytes();
            assert_eq!(le_hidden_intercept(HCI_COMMAND_DATA_PACKET, &[lo, hi, 0]), Some(opcode), "{opcode:04x}");
        }
        // Write LE Host Supported 01 00
        assert_eq!(le_hidden_intercept(HCI_COMMAND_DATA_PACKET, &[0x6D, 0x0C, 2, 1, 0]), Some(0x0C6D));
    }

    #[test]
    fn other_packets_pass() {
        // HCI Reset, Read Local Supported Features / Commands, Set Event
        // Mask, Write Simple Pairing Mode, a vendor command, Disconnect
        for opcode in [0x0C03u16, 0x1003, 0x1002, 0x0C01, 0x0C56, 0xFC61, 0x0406, 0x0C6C, 0x0C6E] {
            let [lo, hi] = opcode.to_le_bytes();
            assert_eq!(le_hidden_intercept(HCI_COMMAND_DATA_PACKET, &[lo, hi, 0]), None, "{opcode:04x}");
        }
        // Data packets whose first bytes look like an LE opcode
        assert_eq!(le_hidden_intercept(HCI_ACL_DATA_PACKET, &[0x0B, 0x20, 4, 0, 1, 2, 3, 4]), None);
        assert_eq!(le_hidden_intercept(HCI_ISO_DATA_PACKET, &[0x0B, 0x20, 4, 0, 1, 2, 3, 4]), None);
        // Too short to be a command
        assert_eq!(le_hidden_intercept(HCI_COMMAND_DATA_PACKET, &[0x0B, 0x20]), None);
    }

    #[test]
    fn local_answer_is_unknown_command() {
        assert_eq!(le_hidden_command_complete(0x200B), [0x0E, 4, 1, 0x0B, 0x20, 0x01]);
        assert_eq!(le_hidden_command_complete(0x0C6D), [0x0E, 4, 1, 0x6D, 0x0C, 0x01]);
    }

    fn command_complete(opcode: u16, params: &[u8]) -> Vec<u8> {
        let [lo, hi] = opcode.to_le_bytes();
        let mut p = vec![0x0E, (4 + params.len()) as u8, 1, lo, hi, 0];
        p.extend_from_slice(params);
        p
    }

    #[test]
    fn le_feature_bit_cleared() {
        // A dual-mode controller: LMP features with bit 38 (octet 4 bit 6)
        let features = [0xFF, 0xFF, 0x8F, 0xFE, 0xDB, 0xFF, 0x5B, 0x87];
        let mut p = command_complete(0x1003, &features);
        le_hidden_patch_event(&mut p);
        let mut expected = features;
        expected[4] &= !0x40;
        assert_eq!(&p[6..], &expected);
        assert_eq!(p[10], 0x9B);
        // Header untouched
        assert_eq!(&p[..6], &[0x0E, 12, 1, 0x03, 0x10, 0]);
    }

    #[test]
    fn le_command_bits_cleared() {
        let mut p = command_complete(0x1002, &[0xFF; 64]);
        le_hidden_patch_event(&mut p);
        let commands = &p[6..];
        for (octet, byte) in commands.iter().enumerate() {
            let cleared: u8 =
                LE_HIDDEN_COMMAND_BITS.iter().filter(|(o, _)| *o == octet).fold(0, |m, (_, b)| m | (1 << b));
            assert_eq!(*byte, !cleared, "octet {octet}");
        }
        // Exactly the ten bits of v1
        assert_eq!(commands.iter().map(|b| b.count_zeros()).sum::<u32>(), 10);
        assert_eq!(commands[24], 0xBF);
        assert_eq!(commands[35], 0xD5);
        assert_eq!(commands[48], 0x7F);
    }

    #[test]
    fn iso_commands_from_supported_commands() {
        let mut commands = [0u8; 64];
        assert_eq!(iso_commands_in(&command_complete(0x1002, &commands)), Some(false));
        commands[41] = 1 << 5;
        assert_eq!(iso_commands_in(&command_complete(0x1002, &commands)), Some(true));
        // Other commands, a failed answer, a short one
        assert_eq!(iso_commands_in(&command_complete(0x1003, &[0xFF; 64])), None);
        let mut failed = command_complete(0x1002, &[0xFF; 64]);
        failed[5] = 1;
        assert_eq!(iso_commands_in(&failed), None);
        assert_eq!(iso_commands_in(&command_complete(0x1002, &[0xFF; 8])), None);
    }

    #[test]
    fn the_ats2851_loses_the_commands_it_cannot_do() {
        let bits = broken_command_bits(0x10D7, 0xB012);
        // Read Encryption Key Size: BTstack then takes the key size as 16
        assert!(bits.contains(&(20, 4)));
        let mut p = command_complete(0x1002, &[0xFF; 64]);
        patch_broken_commands(&mut p, bits);
        for (octet, byte) in p[6..].iter().enumerate() {
            let cleared: u8 = bits.iter().filter(|(o, _)| *o == octet).fold(0, |m, (_, b)| m | (1 << b));
            assert_eq!(*byte, !cleared, "octet {octet}");
        }
        // Other adapters, other answers, a failed answer: untouched
        assert!(broken_command_bits(0x0BDA, 0x8771).is_empty());
        for opcode in [0x1001u16, 0x1003] {
            let mut p = command_complete(opcode, &[0xFF; 64]);
            patch_broken_commands(&mut p, bits);
            assert!(p[6..].iter().all(|&b| b == 0xFF));
        }
        let mut failed = command_complete(0x1002, &[0xFF; 64]);
        failed[5] = 1;
        let before = failed.clone();
        patch_broken_commands(&mut failed, bits);
        assert_eq!(failed, before);
    }

    #[test]
    fn sco_init_commands_hidden_without_voice() {
        // Write Synchronous Flow Control Enable, Write Default Erroneous
        // Data Reporting: as hci.c's SUPPORTED_HCI_COMMANDS has them
        assert_eq!(SCO_INIT_COMMAND_BITS, [(10, 4), (18, 3)]);
        let mut p = command_complete(0x1002, &[0xFF; 64]);
        patch_broken_commands(&mut p, &SCO_INIT_COMMAND_BITS);
        assert_eq!((p[6 + 10], p[6 + 18]), (0xEF, 0xF7));
        assert_eq!(p[6..].iter().filter(|&&b| b != 0xFF).count(), 2);
        // Hidden by default (this thread has no backend), off for voice
        assert!(sco_hidden());
        assert!(set_sco_hidden(false));
        assert!(!sco_hidden());
        assert!(set_sco_hidden(true));
    }

    #[test]
    fn the_csr8510_never_gets_the_sco_init_commands() {
        // Hidden even with voice: the chip hangs on Write Synchronous Flow
        // Control Enable (issue #569)
        assert_eq!(broken_command_bits(0x0A12, 0x0001), &SCO_INIT_COMMAND_BITS);
        // Its answer from issue #569: octet 10 = 0xFF, octet 18 = 0x8F
        let mut commands = [0u8; 64];
        (commands[10], commands[18]) = (0xFF, 0x8F);
        let mut p = command_complete(0x1002, &commands);
        patch_broken_commands(&mut p, broken_command_bits(0x0A12, 0x0001));
        assert_eq!((p[6 + 10], p[6 + 18]), (0xEF, 0x87));
    }

    #[test]
    fn other_events_untouched() {
        // Read Local Version, Read BD_ADDR: same layout, other opcodes
        for opcode in [0x1001u16, 0x1009, 0x1004] {
            let mut p = command_complete(opcode, &[0xFF; 64]);
            let before = p.clone();
            le_hidden_patch_event(&mut p);
            assert_eq!(p, before);
        }
        // Command Status, a Connection Complete, short packets
        for packet in [vec![0x0F, 4, 0, 1, 0x03, 0x10], vec![0x03, 11, 0, 1, 0, 1, 2, 3, 4, 5, 6, 1, 0], vec![0x0E, 4]]
        {
            let mut p = packet.clone();
            le_hidden_patch_event(&mut p);
            assert_eq!(p, packet);
        }
        // A Read Local Supported Features that failed (no features): left alone
        let mut p = vec![0x0E, 4, 1, 0x03, 0x10, 0x01];
        le_hidden_patch_event(&mut p);
        assert_eq!(p, vec![0x0E, 4, 1, 0x03, 0x10, 0x01]);
    }

    #[test]
    fn open_reuses_already_open_backend_after_raw_mode() {
        use std::sync::atomic::AtomicUsize;

        struct CountingBackend {
            opens: Arc<AtomicUsize>,
            closes: Arc<AtomicUsize>,
        }
        impl HciBackend for CountingBackend {
            fn is_async(&self) -> bool {
                true
            }
            fn open(&mut self, _upstream: Upstream) -> Result<(), String> {
                self.opens.fetch_add(1, Ordering::AcqRel);
                Ok(())
            }
            fn close(&mut self) {
                self.closes.fetch_add(1, Ordering::AcqRel);
            }
            fn send(&mut self, _packet_type: u8, _packet: &[u8]) -> bool {
                true
            }
        }

        let opens = Arc::new(AtomicUsize::new(0));
        let closes = Arc::new(AtomicUsize::new(0));
        reset();
        install(Box::new(CountingBackend { opens: opens.clone(), closes: closes.clone() }));

        // 1. Firmware loader opens transport in raw mode
        set_raw(true);
        assert!(open());
        assert_eq!(opens.load(Ordering::Acquire), 1);
        assert_eq!(closes.load(Ordering::Acquire), 0);

        // Stale packet left in RX queue from raw mode
        RX.lock().unwrap().packets.push_back((HCI_ACL_DATA_PACKET, vec![0x01, 0x2E, 0x04, 0x00]));
        SENT.store(2, Ordering::Release);

        // 2. Loader finishes (raw_end) and BTstack power_on calls open() again:
        //    must reuse live handle with ZERO close/reopen calls and clear stale state.
        set_raw(false);
        assert!(open());
        assert_eq!(opens.load(Ordering::Acquire), 1);
        assert_eq!(closes.load(Ordering::Acquire), 0);
        assert!(RX.lock().unwrap().packets.is_empty());
        assert_eq!(SENT.load(Ordering::Acquire), 0);

        // 3. Explicit close + reopen must actually open again
        close();
        assert_eq!(closes.load(Ordering::Acquire), 1);
        assert!(open());
        assert_eq!(opens.load(Ordering::Acquire), 2);

        // 4. Cleanup
        uninstall();
        assert_eq!(closes.load(Ordering::Acquire), 2);
    }
}
