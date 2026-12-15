//! One physical controller shared by this host (classic audio) and Windows
//! (BLE central, through its virtual controller).
//!
//! The virtual controller answers Windows' initialization itself; the
//! broker gets the rest of Windows' commands and data. Only the selected
//! peripherals can be connected, at most [`MAX_LINKS`] at a time. Physical
//! ACL handles never overlap because one controller allocates them; every
//! event and data packet is routed to this host or to Windows by its
//! handle. Commands to the controller go one at a time, whoever sent them.
//!
//! Packets are H4: the packet type first.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use super::SharedPeerLink;

/// Windows-owned LE links at a time: each takes airtime from classic audio
pub(crate) const MAX_LINKS: usize = 3;
/// An accept-list connection goes to the selected peripheral that advertised
/// last; another one advertising while that one has been quiet this long
/// gets the connection instead
const RETARGET_QUIET: Duration = Duration::from_millis(1500);
/// The RSSI of each Windows link is read this often
const RSSI_EVERY: Duration = Duration::from_secs(2);
/// Commands waiting for the controller at most
const QUEUE_MAX: usize = 128;

const CMD: u8 = 1;
const ACL: u8 = 2;
const EVENT: u8 = 4;

const OP_DISCONNECT: u16 = 0x0406;
const OP_CREATE_CONNECTION: u16 = 0x0405;
const OP_ACCEPT_SYNC: u16 = 0x0419;
const OP_RESET: u16 = 0x0C03;
const OP_READ_BUFFER_SIZE: u16 = 0x1005;
const OP_READ_BD_ADDR: u16 = 0x1009;
const OP_READ_RSSI: u16 = 0x1405;
const OP_LE_SET_EVENT_MASK: u16 = 0x2001;
const OP_LE_SET_RANDOM_ADDRESS: u16 = 0x2005;
const OP_LE_SCAN_ENABLE: u16 = 0x200C;
const OP_LE_CREATE: u16 = 0x200D;
const OP_LE_CREATE_CANCEL: u16 = 0x200E;
const OP_LE_CLEAR_ACCEPT: u16 = 0x2010;
const OP_LE_ADD_ACCEPT: u16 = 0x2011;
const OP_LE_REMOVE_ACCEPT: u16 = 0x2012;
const OP_LE_EXT_SCAN_ENABLE: u16 = 0x2042;
const OP_LE_EXT_CREATE: u16 = 0x2043;

/// Commands whose first argument is a connection handle: this host's are
/// refused on Windows' links, Windows' are let through only on them
const LINK_COMMANDS: [u16; 15] = [
    0x0406, 0x041D, 0x1405, 0x1408, 0x1403, 0x2013, 0x2016, 0x2019, 0x201A, 0x201B, 0x2020, 0x2021, 0x2022, 0x2030,
    0x2032,
];
/// Of those, the ones answered with Command Status
const ASYNC_COMMANDS: [u16; 6] = [0x0406, 0x041D, 0x2013, 0x2016, 0x2019, 0x2032];

fn is_create(op: u16) -> bool {
    op == OP_LE_CREATE || op == OP_LE_EXT_CREATE
}

/// Little-endian u16 at `pos`, 0 past the end
pub(crate) fn u16_at(p: &[u8], pos: usize) -> u16 {
    match p.get(pos..pos + 2) {
        Some(b) => u16::from_le_bytes([b[0], b[1]]),
        None => 0,
    }
}

pub(crate) fn complete(op: u16, status: u8) -> Vec<u8> {
    let [lo, hi] = op.to_le_bytes();
    vec![EVENT, 0x0E, 4, 1, lo, hi, status]
}

/// Command Complete with these return parameters
pub(crate) fn complete_with(op: u16, ret: &[u8]) -> Vec<u8> {
    let [lo, hi] = op.to_le_bytes();
    let mut p = vec![EVENT, 0x0E, (3 + ret.len()) as u8, 1, lo, hi];
    p.extend_from_slice(ret);
    p
}

pub(crate) fn status_event(op: u16, status: u8) -> Vec<u8> {
    let [lo, hi] = op.to_le_bytes();
    vec![EVENT, 0x0F, 4, status, 1, lo, hi]
}

pub(crate) fn cmd(op: u16, params: &[u8]) -> Vec<u8> {
    let [lo, hi] = op.to_le_bytes();
    let mut p = vec![CMD, lo, hi, params.len() as u8];
    p.extend_from_slice(params);
    p
}

/// Number Of Completed Packets of these (handle, count)
pub(crate) fn completed(items: &[(u16, u16)]) -> Vec<u8> {
    let mut p = vec![EVENT, 0x13, (1 + items.len() * 4) as u8, items.len() as u8];
    for (h, n) in items {
        p.extend_from_slice(&h.to_le_bytes());
        p.extend_from_slice(&n.to_le_bytes());
    }
    p
}

/// "AA:BB:CC:DD:EE:FF" as HCI carries it (little endian)
pub(crate) fn address_bytes(text: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut raw = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        if part.len() != 2 {
            return None;
        }
        raw[5 - i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(raw)
}

pub(crate) fn address_text(raw: &[u8; 6]) -> String {
    raw.iter().rev().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(":")
}

/// Where the broker's packets go
pub(crate) trait Io {
    /// To the controller
    fn physical(&mut self, packet: &[u8]);
    /// To this host (BTstack)
    fn primary(&mut self, packet: &[u8]);
    /// To Windows (the virtual controller's host side)
    fn guest(&mut self, packet: &[u8]);
    /// An advertising report of a selected peripheral, in BTstack's
    /// discovery format (0xDA legacy / 0xDB extended), for Windows' scan
    fn advertisement(&mut self, _event: &[u8]) {}
    /// The controller's public address (Windows' controller has it too)
    fn bd_addr(&mut self, _addr: [u8; 6]) {}
    /// A Windows link came up (true), or the last one ended (false)
    fn links_changed(&mut self, _any: bool) {}
}

/// A selected peripheral: what the radio saw of it, and its link to Windows
#[derive(Debug, Clone)]
pub(crate) struct Peer {
    pub raw: [u8; 6],
    /// 0 public, 1 random (as connected); None: not heard yet
    pub address_type: Option<u8>,
    /// When it advertised last, and how strong
    pub seen: Option<Instant>,
    pub adv_rssi: Option<i8>,
    pub handle: Option<u16>,
    pub since: Option<Instant>,
    pub rssi: Option<i8>,
    /// Connection parameters: 1.25 ms units, events, 10 ms units
    pub interval: Option<u16>,
    pub latency: Option<u16>,
    pub timeout: Option<u16>,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    rssi_asked: Option<Instant>,
}

impl Peer {
    fn new(raw: [u8; 6]) -> Self {
        Peer {
            raw,
            address_type: None,
            seen: None,
            adv_rssi: None,
            handle: None,
            since: None,
            rssi: None,
            interval: None,
            latency: None,
            timeout: None,
            tx_packets: 0,
            rx_packets: 0,
            tx_bytes: 0,
            rx_bytes: 0,
            rssi_asked: None,
        }
    }

    fn link_down(&mut self) {
        self.handle = None;
        self.since = None;
        self.rssi = None;
        self.interval = None;
        self.latency = None;
        self.timeout = None;
    }
}

/// Who sent a command to the controller: its answer goes back there
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Primary,
    Guest,
    /// The broker's own (scan pause, RSSI, cancel); answers are dropped
    Internal,
    /// A connection the broker made for Windows to another peripheral
    Retarget,
}

/// A Windows connection as sent to the controller
#[derive(Debug, Clone)]
struct Create {
    op: u16,
    params: Vec<u8>,
    by_accept_list: bool,
}

pub(crate) type Clock = Box<dyn Fn() -> Instant + Send>;

pub(crate) struct Broker {
    pub peers: Vec<Peer>,
    clock: Clock,
    cmdq: VecDeque<(Origin, Vec<u8>)>,
    inflight: Option<(Origin, u16)>,
    credits: u8,
    /// The peer a Windows connection is being made to
    pub connecting: Option<usize>,
    create: Option<Create>,
    create_started: Option<Instant>,
    /// Cancelled to connect this peer instead (the cancel's completion is
    /// not Windows')
    retarget: Option<usize>,
    pub bd_addr: Option<[u8; 6]>,
    random_address: Option<Vec<u8>>,
    pub audio_ready: bool,
    pub scan_enable: Option<Vec<u8>>,
    resume_scan: Option<Vec<u8>>,
    /// Windows' create opcode, until the controller's Command Status
    create_alias: Option<u16>,
    guest_le_mask: u64,
    accept_list: HashSet<[u8; 6]>,
}

impl Broker {
    pub(crate) fn new(peers: &[String], clock: Clock) -> Self {
        let mut list: Vec<Peer> = Vec::new();
        for text in peers {
            match address_bytes(text) {
                Some(raw) if !list.iter().any(|p| p.raw == raw) => list.push(Peer::new(raw)),
                Some(_) => {}
                None => tracing::warn!(target: "shared_radio", "not a peripheral address: {text:?}"),
            }
        }
        Broker {
            peers: list,
            clock,
            cmdq: VecDeque::new(),
            inflight: None,
            credits: 1,
            connecting: None,
            create: None,
            create_started: None,
            retarget: None,
            bd_addr: None,
            random_address: None,
            audio_ready: false,
            scan_enable: None,
            resume_scan: None,
            create_alias: None,
            guest_le_mask: 0,
            accept_list: HashSet::new(),
        }
    }

    // ---- the Windows links -------------------------------------------

    /// The peer whose Windows link `handle` is
    fn link(&self, handle: u16) -> Option<usize> {
        let handle = handle & 0x0FFF;
        self.peers.iter().position(|p| p.handle == Some(handle))
    }

    fn links(&self) -> usize {
        self.peers.iter().filter(|p| p.handle.is_some()).count()
    }

    pub(crate) fn any_link(&self) -> bool {
        self.links() > 0
    }

    fn peer(&self, raw: &[u8]) -> Option<usize> {
        self.peers.iter().position(|p| p.raw == raw)
    }

    /// A selected peripheral advertised (a physical advertising report)
    pub(crate) fn seen(&mut self, io: &mut dyn Io, raw: &[u8], address_type: u8, rssi: i8) {
        let Some(i) = self.peer(raw) else { return };
        let now = (self.clock)();
        let p = &mut self.peers[i];
        // 2 / 3: an identity the controller resolved; connected as such
        p.address_type = Some(address_type & 1);
        p.seen = Some(now);
        p.adv_rssi = Some(rssi);
        self.maybe_retarget(io, i);
    }

    /// Every advertising report of a physical LE Meta event: the selected
    /// peripherals' are noted and offered to Windows' scan
    pub(crate) fn advertising(&mut self, io: &mut dyn Io, packet: &[u8]) {
        if self.peers.is_empty() {
            return;
        }
        for_each_advertisement(packet, |ext, body| {
            // body: legacy event type, address type, address, ...;
            // extended: event type (2), address type, address, ...
            let (at, rssi_at) = if ext { (2, 13) } else { (1, body.len() - 1) };
            let Some(raw) = body.get(at + 1..at + 7) else { return };
            if self.peer(raw).is_none() || body.len() <= rssi_at {
                return;
            }
            let event = discovery_event(ext, body);
            self.seen(io, raw, body[at], body[rssi_at] as i8);
            io.advertisement(&event);
        });
    }

    fn queue(&mut self, io: &mut dyn Io, origin: Origin, packet: Vec<u8>) {
        if self.cmdq.len() >= QUEUE_MAX {
            tracing::warn!(target: "shared_radio", "command queue full: 0x{:04X} dropped", u16_at(&packet, 1));
            return;
        }
        self.cmdq.push_back((origin, packet));
        self.pump(io);
    }

    fn pump(&mut self, io: &mut dyn Io) {
        if self.inflight.is_some() || self.credits == 0 {
            return;
        }
        let Some((origin, packet)) = self.cmdq.pop_front() else { return };
        self.inflight = Some((origin, u16_at(&packet, 1)));
        self.credits -= 1;
        io.physical(&packet);
    }

    /// A packet of this host's. True: it went to the controller as it is
    /// (data: classic audio)
    pub(crate) fn primary_packet(&mut self, io: &mut dyn Io, packet: &[u8]) -> bool {
        match packet.first() {
            Some(&CMD) => {
                let op = u16_at(packet, 1);
                if LINK_COMMANDS.contains(&op) && self.link(u16_at(packet, 4)).is_some() {
                    io.primary(&if ASYNC_COMMANDS.contains(&op) { status_event(op, 0x02) } else { complete(op, 0x02) });
                    return false;
                }
                if op == OP_LE_SCAN_ENABLE || op == OP_LE_EXT_SCAN_ENABLE {
                    self.scan_enable = Some(packet.to_vec());
                }
                if op == OP_RESET {
                    self.audio_ready = false;
                    let had_links = self.any_link();
                    for i in 0..self.peers.len() {
                        if let Some(h) = self.peers[i].handle {
                            let [lo, hi] = h.to_le_bytes();
                            io.guest(&[EVENT, 0x05, 4, 0, lo, hi, 0x16]);
                            self.peers[i].link_down();
                        }
                    }
                    if had_links {
                        io.links_changed(false);
                    }
                    self.connecting = None;
                    self.create = None;
                    self.retarget = None;
                }
                self.queue(io, Origin::Primary, packet.to_vec());
                false
            }
            Some(2 | 3 | 5) => {
                if self.link(u16_at(packet, 1)).is_some() {
                    return false;
                }
                io.physical(packet);
                true
            }
            _ => false,
        }
    }

    fn deny(&self, io: &mut dyn Io, op: u16, code: u8) {
        io.guest(&if is_create(op) || ASYNC_COMMANDS.contains(&op) {
            status_event(op, code)
        } else {
            complete(op, code)
        });
    }

    /// The peer a Windows connection goes to: the one asked for, or of the
    /// selected ones in Windows' accept list the one that advertised last;
    /// None when none may be connected now
    fn target(&self, by_accept_list: bool, addr: &[u8]) -> Option<usize> {
        if !by_accept_list {
            let i = self.peer(addr)?;
            let p = &self.peers[i];
            return (p.handle.is_none() && p.address_type.is_some()).then_some(i);
        }
        let mut best: Option<usize> = None;
        for (i, p) in self.peers.iter().enumerate() {
            if !self.accept_list.contains(&p.raw) || p.handle.is_some() || p.address_type.is_none() {
                continue;
            }
            // Ties (never seen) go to the first
            if best.is_none_or(|b| p.seen > self.peers[b].seen) {
                best = Some(i);
            }
        }
        best
    }

    /// A packet of Windows'. True: the broker took it; false: the virtual
    /// controller answers it
    pub(crate) fn guest_packet(&mut self, io: &mut dyn Io, packet: &[u8]) -> bool {
        if packet.first() == Some(&ACL) {
            if let Some(i) = self.link(u16_at(packet, 1)) {
                io.physical(packet);
                let p = &mut self.peers[i];
                p.tx_packets += 1;
                p.tx_bytes += packet.len().saturating_sub(5) as u64;
            }
            return true;
        }
        if packet.first() != Some(&CMD) || packet.len() < 4 {
            return false;
        }
        let op = u16_at(packet, 1);
        let p = &packet[4..];
        match op {
            // BR/EDR belongs to the audio host. Windows may page old
            // paired devices as soon as it recognizes the real address.
            OP_CREATE_CONNECTION | OP_ACCEPT_SYNC => {
                io.guest(&status_event(op, 0x0C));
                return true;
            }
            OP_RESET => {
                self.guest_closed(io);
                // As a controller after a reset: Windows sets these again
                self.accept_list.clear();
                self.random_address = None;
                self.guest_le_mask = 0;
                return false;
            }
            OP_LE_SET_RANDOM_ADDRESS => {
                self.random_address = Some(p.to_vec());
                return false;
            }
            OP_LE_SET_EVENT_MASK => {
                let mut b = [0u8; 8];
                let n = p.len().min(8);
                b[..n].copy_from_slice(&p[..n]);
                self.guest_le_mask = u64::from_le_bytes(b);
            }
            OP_LE_CLEAR_ACCEPT => self.accept_list.clear(),
            OP_LE_ADD_ACCEPT | OP_LE_REMOVE_ACCEPT if p.len() == 7 => {
                let mut raw = [0u8; 6];
                raw.copy_from_slice(&p[1..7]);
                if op == OP_LE_ADD_ACCEPT {
                    self.accept_list.insert(raw);
                } else {
                    self.accept_list.remove(&raw);
                }
            }
            _ => {}
        }
        if is_create(op) {
            self.guest_create(io, op, p);
            return true;
        }
        if op == OP_LE_CREATE_CANCEL && self.connecting.is_some() {
            if self.retarget.is_some() {
                // The retarget's cancel is on its way: its completion is
                // Windows' now
                self.retarget = None;
                io.guest(&complete(OP_LE_CREATE_CANCEL, 0));
                return true;
            }
            self.queue(io, Origin::Guest, packet.to_vec());
            return true;
        }
        if LINK_COMMANDS.contains(&op) {
            tracing::debug!(target: "shared_radio", "Windows link command {op:04x}");
            if p.len() < 2 || self.link(u16_at(p, 0)).is_none() {
                self.deny(io, op, 0x02);
            } else {
                self.queue(io, Origin::Guest, packet.to_vec());
            }
            return true;
        }
        false
    }

    /// Windows' LE Create Connection (legacy or extended), rewritten to one
    /// selected peripheral and to the controller's scan family
    fn guest_create(&mut self, io: &mut dyn Io, op: u16, p: &[u8]) {
        if self.connecting.is_some() || self.links() >= MAX_LINKS || !self.audio_ready {
            self.deny(io, op, 0x0C);
            return;
        }
        // Both forms are rewritten to a single explicit peer. Never inherit
        // the physical controller's accept or resolving lists.
        let mut params = p.to_vec();
        let (filt, peer_type, addr, own) = if op == OP_LE_CREATE && p.len() == 25 {
            (4, 5, 6, 12)
        } else if op == OP_LE_EXT_CREATE && p.len() >= 26 {
            (0, 2, 3, 1)
        } else {
            self.deny(io, op, 0x12);
            return;
        };
        let by_accept_list = params[filt] != 0;
        let Some(peer) = self.target(by_accept_list, &params[addr..addr + 6]) else {
            self.deny(io, op, 0x02);
            return;
        };
        params[filt] = 0;
        params[addr..addr + 6].copy_from_slice(&self.peers[peer].raw);
        params[peer_type] = self.peers[peer].address_type.unwrap_or(0);
        // The same public identity Windows learned at Read BD_ADDR; its
        // private address cannot be shared with this host
        if params[own] != 0 && self.random_address.is_none() {
            self.deny(io, op, 0x0C);
            return;
        }
        let enabled = self.scan_enable.clone();
        if let Some(e) = &enabled
            && e.get(4).is_some_and(|&on| on != 0)
        {
            self.resume_scan = Some(e.clone());
            self.queue(io, Origin::Internal, cmd(u16_at(e, 1), &vec![0; e.len().saturating_sub(4)]));
        }
        if params[own] != 0 {
            let random = self.random_address.clone().unwrap_or_default();
            self.queue(io, Origin::Internal, cmd(OP_LE_SET_RANDOM_ADDRESS, &random));
            params[own] = 1;
        }
        tracing::info!(
            target: "shared_radio",
            "Windows requested connection to selected peripheral {}",
            address_text(&self.peers[peer].raw)
        );
        let scan_op = enabled.as_deref().map(|e| u16_at(e, 1));
        let mut physical_op = op;
        if scan_op == Some(OP_LE_EXT_SCAN_ENABLE) && op == OP_LE_CREATE {
            // Intel refuses legacy and extended procedures mixed in one
            // reset epoch. Same timing, on the 1M PHY.
            let mut v = vec![0, params[12], params[5]];
            v.extend_from_slice(&params[6..12]);
            v.push(1);
            v.extend_from_slice(&params[..4]);
            v.extend_from_slice(&params[13..]);
            params = v;
            physical_op = OP_LE_EXT_CREATE;
        } else if scan_op == Some(OP_LE_SCAN_ENABLE) && op == OP_LE_EXT_CREATE {
            if params[9] & 1 == 0 {
                self.deny(io, op, 0x11);
                self.restore_scan(io);
                return;
            }
            let mut v = params[10..14].to_vec();
            v.extend_from_slice(&[0, params[2]]);
            v.extend_from_slice(&params[3..9]);
            v.push(params[1]);
            v.extend_from_slice(&params[14..26]);
            params = v;
            physical_op = OP_LE_CREATE;
        }
        // Leave scheduling room for BR/EDR: Windows asks for 7.5 ms; the
        // peripheral may negotiate faster once it is set up
        let offset = if physical_op == OP_LE_EXT_CREATE { 14 } else { 13 };
        if params.len() >= offset + 4 && u16_at(&params, offset + 2) < 12 {
            params[offset..offset + 2].copy_from_slice(&12u16.to_le_bytes());
            params[offset + 2..offset + 4].copy_from_slice(&24u16.to_le_bytes());
        }
        self.connecting = Some(peer);
        self.create_started = Some((self.clock)());
        self.create_alias = Some(op);
        tracing::debug!(
            target: "shared_radio",
            "LE create Windows={op:04x} controller={physical_op:04x}"
        );
        let packet = cmd(physical_op, &params);
        self.create = Some(Create { op: physical_op, params, by_accept_list });
        self.queue(io, Origin::Guest, packet);
    }

    // ---- retargeting an accept-list connection -------------------------

    /// Windows waits for any of its paired peripherals (accept list): when
    /// the one being connected is quiet and `peer`, another of them,
    /// advertises, connect `peer` instead
    fn maybe_retarget(&mut self, io: &mut dyn Io, peer: usize) {
        let Some(current) = self.connecting else { return };
        let p = &self.peers[peer];
        if current == peer
            || self.retarget.is_some()
            || !self.create.as_ref().is_some_and(|c| c.by_accept_list)
            || self.create_alias.is_some()
            || p.handle.is_some()
            || !self.accept_list.contains(&p.raw)
            || p.address_type.is_none()
        {
            return;
        }
        let now = (self.clock)();
        if self.create_started.is_some_and(|t| now.saturating_duration_since(t) < RETARGET_QUIET) {
            return;
        }
        if self.peers[current].seen.is_some_and(|t| now.saturating_duration_since(t) < RETARGET_QUIET) {
            return;
        }
        tracing::info!(
            target: "shared_radio",
            "connecting {} instead of the quiet {}",
            address_text(&self.peers[peer].raw),
            address_text(&self.peers[current].raw)
        );
        self.retarget = Some(peer);
        self.queue(io, Origin::Internal, cmd(OP_LE_CREATE_CANCEL, &[]));
    }

    fn connect_retargeted(&mut self, io: &mut dyn Io) {
        let (Some(peer), Some(create)) = (self.retarget.take(), self.create.clone()) else { return };
        let mut params = create.params;
        let (peer_type, addr) = if create.op == OP_LE_EXT_CREATE { (2, 3) } else { (5, 6) };
        params[addr..addr + 6].copy_from_slice(&self.peers[peer].raw);
        params[peer_type] = self.peers[peer].address_type.unwrap_or(0);
        self.connecting = Some(peer);
        self.create_started = Some((self.clock)());
        let packet = cmd(create.op, &params);
        self.create = Some(Create { op: create.op, params, by_accept_list: create.by_accept_list });
        self.queue(io, Origin::Retarget, packet);
    }

    /// Windows' connection ends without a link (the controller refused a
    /// retargeted create): the completion Windows waits for
    fn connection_failed(&mut self, io: &mut dyn Io, status: u8) {
        let raw = self.connecting.map(|i| self.peers[i].raw).unwrap_or_default();
        self.connecting = None;
        self.create = None;
        let mut body =
            if self.guest_le_mask & (1 << 9) != 0 { vec![10, status, 0, 0, 0, 0] } else { vec![1, status, 0, 0, 0, 0] };
        body.extend_from_slice(&raw);
        body.extend(std::iter::repeat_n(0, if self.guest_le_mask & (1 << 9) != 0 { 19 } else { 7 }));
        let mut packet = vec![EVENT, 0x3E, body.len() as u8];
        packet.extend_from_slice(&body);
        io.guest(&packet);
        self.restore_scan(io);
    }

    fn restore_scan(&mut self, io: &mut dyn Io) {
        if let Some(packet) = self.resume_scan.take() {
            self.queue(io, Origin::Internal, packet);
        }
    }

    /// Windows let the virtual controller go (or reset it): its connection
    /// attempt and links end
    pub(crate) fn guest_closed(&mut self, io: &mut dyn Io) {
        if self.connecting.is_some() {
            self.retarget = None;
            self.queue(io, Origin::Internal, cmd(OP_LE_CREATE_CANCEL, &[]));
        }
        let handles: Vec<u16> = self.peers.iter().filter_map(|p| p.handle).collect();
        for h in handles {
            let [lo, hi] = h.to_le_bytes();
            self.queue(io, Origin::Internal, cmd(OP_DISCONNECT, &[lo, hi, 0x13]));
        }
    }

    // ---- what Diagnostics shows ----------------------------------------

    /// Now and then (once a second): read the links' RSSI
    pub(crate) fn tick(&mut self, io: &mut dyn Io) {
        let now = (self.clock)();
        for i in 0..self.peers.len() {
            let Some(h) = self.peers[i].handle else { continue };
            let due = self.peers[i].rssi_asked.is_none_or(|t| now.saturating_duration_since(t) >= RSSI_EVERY);
            if due && self.cmdq.len() < 8 {
                self.peers[i].rssi_asked = Some(now);
                self.queue(io, Origin::Internal, cmd(OP_READ_RSSI, &h.to_le_bytes()));
            }
        }
    }

    /// Each selected peripheral as Diagnostics shows it
    pub(crate) fn snapshot(&self) -> Vec<SharedPeerLink> {
        let now = (self.clock)();
        self.peers
            .iter()
            .map(|p| {
                let connected = p.handle.is_some();
                SharedPeerLink {
                    address: address_text(&p.raw),
                    connected,
                    rssi: if connected { p.rssi } else { p.adv_rssi }.map(i32::from),
                    interval: p.interval.map(u32::from),
                    latency: p.latency.map(u32::from),
                    timeout: p.timeout.map(u32::from),
                    tx_packets: p.tx_packets,
                    rx_packets: p.rx_packets,
                    tx_bytes: p.tx_bytes,
                    rx_bytes: p.rx_bytes,
                    seconds: match (connected, p.since) {
                        (true, Some(t)) => now.saturating_duration_since(t).as_secs(),
                        _ => 0,
                    },
                    seen: p.seen.map(|t| now.saturating_duration_since(t).as_secs()),
                }
            })
            .collect()
    }

    // ---- from the controller ---------------------------------------------

    fn link_up(&mut self, peer: usize, packet: &[u8], sub: u8) {
        let now = (self.clock)();
        let p = &mut self.peers[peer];
        p.handle = Some(u16_at(packet, 5) & 0x0FFF);
        p.since = Some(now);
        p.rssi_asked = None;
        let pos = if sub == 10 { 27 } else { 15 };
        if packet.len() >= pos + 6 {
            p.interval = Some(u16_at(packet, pos));
            p.latency = Some(u16_at(packet, pos + 2));
            p.timeout = Some(u16_at(packet, pos + 4));
        }
    }

    /// A packet from the controller
    pub(crate) fn on_packet(&mut self, io: &mut dyn Io, packet: &[u8]) {
        if packet.first() == Some(&ACL) {
            match self.link(u16_at(packet, 1)) {
                Some(i) => {
                    let p = &mut self.peers[i];
                    p.rx_packets += 1;
                    p.rx_bytes += packet.len().saturating_sub(5) as u64;
                    io.guest(packet);
                }
                None => io.primary(packet),
            }
            return;
        }
        if packet.first() != Some(&EVENT) || packet.len() < 3 {
            io.primary(packet);
            return;
        }
        let ev = packet[1];
        if (ev == 0x0E || ev == 0x0F) && packet.len() >= 7 && self.command_answer(io, packet) {
            return;
        }
        if ev == 0x13 && packet.len() >= 4 && packet.len() == 4 + packet[3] as usize * 4 {
            let items: Vec<(u16, u16)> =
                packet[4..].as_chunks::<4>().0.iter().map(|c| (u16_at(c, 0), u16_at(c, 2))).collect();
            let (guest, primary): (Vec<_>, Vec<_>) = items.into_iter().partition(|(h, _)| self.link(*h).is_some());
            if !guest.is_empty() {
                io.guest(&completed(&guest));
            }
            if !primary.is_empty() {
                io.primary(&completed(&primary));
            }
            return;
        }
        if ev == 0x3E && packet.len() >= 5 && self.le_meta(io, packet) {
            return;
        }
        if matches!(ev, 0x05 | 0x08 | 0x0C | 0x30 | 0x59)
            && packet.len() >= 6
            && let Some(i) = self.link(u16_at(packet, 4))
        {
            if ev == 0x59 && packet.len() == 8 {
                // Windows set up the emulated HCI 5.0 interface; Intel
                // sends Encryption Change v2 (5.3) on its own mask
                io.guest(&[EVENT, 0x08, 4, packet[3], packet[4], packet[5], packet[6]]);
            } else {
                io.guest(packet);
            }
            if ev == 0x05 {
                self.restore_scan(io);
                tracing::info!(
                    target: "shared_radio",
                    "Windows LE connection to {} ended, reason 0x{:02x}",
                    address_text(&self.peers[i].raw),
                    packet[6]
                );
                self.peers[i].link_down();
                io.links_changed(self.any_link());
            }
            return;
        }
        io.primary(packet);
    }

    /// Command Complete / Status: true when it answered the command in
    /// flight (and went to its sender)
    fn command_answer(&mut self, io: &mut dyn Io, packet: &[u8]) -> bool {
        let complete_ev = packet[1] == 0x0E;
        let op = u16_at(packet, if complete_ev { 4 } else { 5 });
        self.credits = packet[if complete_ev { 3 } else { 4 }];
        let Some((origin, inflight_op)) = self.inflight else { return false };
        if inflight_op != op {
            return false;
        }
        self.inflight = None;
        let status = packet[if complete_ev { 6 } else { 3 }];
        let mut out = std::borrow::Cow::Borrowed(packet);
        if origin == Origin::Guest
            && is_create(op)
            && let Some(alias) = self.create_alias.take()
        {
            out = status_event(alias, status).into();
        }
        if origin == Origin::Guest {
            tracing::debug!(target: "shared_radio", "controller response {op:04x} status={status:02x}");
        }
        if origin == Origin::Internal && op == OP_READ_RSSI && packet.len() >= 10 {
            if let Some(i) = self.link(u16_at(packet, 7))
                && status == 0
            {
                self.peers[i].rssi = Some(packet[9] as i8);
            }
        } else if origin == Origin::Internal && status != 0 {
            tracing::warn!(target: "shared_radio", "controller management command {op:04x} returned {status:02x}");
        }
        if origin == Origin::Guest && is_create(op) && status != 0 {
            tracing::info!(target: "shared_radio", "LE connection command refused with 0x{status:02x}");
            self.connecting = None;
            self.create = None;
            self.restore_scan(io);
        }
        if origin == Origin::Retarget && status != 0 {
            tracing::info!(target: "shared_radio", "LE connection command refused with 0x{status:02x}");
            self.connection_failed(io, status);
        }
        if op == OP_READ_BD_ADDR && status == 0 && packet.len() >= 13 {
            let mut addr = [0u8; 6];
            addr.copy_from_slice(&packet[7..13]);
            self.bd_addr = Some(addr);
            self.audio_ready = true;
            io.bd_addr(addr);
        }
        if origin == Origin::Primary && op == OP_READ_BUFFER_SIZE && status == 0 && packet.len() >= 14 {
            // One physical ACL buffer is kept for Windows (Intel shares its
            // BR/EDR pool with LE when LE buffers = 0)
            let count = u16_at(packet, 10);
            if count >= 2 {
                let mut p = out.into_owned();
                p[10..12].copy_from_slice(&(count - 1).to_le_bytes());
                out = p.into();
            }
        }
        match origin {
            Origin::Primary => io.primary(&out),
            Origin::Guest => io.guest(&out),
            _ => {}
        }
        self.pump(io);
        true
    }

    /// LE Meta: true when it was Windows' (or the broker's)
    fn le_meta(&mut self, io: &mut dyn Io, packet: &[u8]) -> bool {
        let sub = packet[3];
        if (sub == 1 || sub == 10)
            && packet.len() >= 15
            && let Some(peer) = self.connecting
        {
            let status = packet[4];
            if status != 0 || packet[9..15] == self.peers[peer].raw {
                if status != 0 && self.retarget.is_some() {
                    // The retarget's cancel: Windows still waits
                    self.connect_retargeted(io);
                    return true;
                }
                self.connecting = None;
                self.create = None;
                // The link came up before a retarget's cancel took effect:
                // that retarget is over (its cancel answers Command
                // Disallowed, which is dropped)
                self.retarget = None;
                if status == 0 {
                    self.link_up(peer, packet, sub);
                    tracing::info!(
                        target: "shared_radio",
                        "Windows LE connection established to {}",
                        address_text(&self.peers[peer].raw)
                    );
                    io.links_changed(true);
                } else {
                    tracing::info!(target: "shared_radio", "Windows LE connection failed with status 0x{status:02x}");
                }
                if sub == 10 && self.guest_le_mask & (1 << 9) == 0 && packet.len() >= 34 {
                    // V1 enhanced completion carries two extra RPAs
                    let mut p = vec![EVENT, 0x3E, 19, 1];
                    p.extend_from_slice(&packet[4..15]);
                    p.extend_from_slice(&packet[27..34]);
                    io.guest(&p);
                } else {
                    io.guest(packet);
                }
                // Connected or not, the scan goes on: Windows finds and
                // connects its other peripherals by their advertisements
                self.restore_scan(io);
                return true;
            }
        }
        // Most LE link events have status before their handle; LTK request,
        // remote parameter request and data length change do not
        let pos = match sub {
            3 | 4 | 12 => 5,
            5 | 6 | 7 | 20 => 4,
            _ => return false,
        };
        if packet.len() < pos + 2 {
            return false;
        }
        let Some(i) = self.link(u16_at(packet, pos)) else { return false };
        if sub == 3 && packet[4] == 0 && packet.len() >= 13 {
            let p = &mut self.peers[i];
            p.interval = Some(u16_at(packet, 7));
            p.latency = Some(u16_at(packet, 9));
            p.timeout = Some(u16_at(packet, 11));
        }
        io.guest(packet);
        true
    }
}

/// Each advertising report of a physical LE Meta event (legacy 0x02,
/// extended 0x0D): `f(extended, report)`
pub(crate) fn for_each_advertisement(packet: &[u8], mut f: impl FnMut(bool, &[u8])) {
    if packet.len() < 5 || packet[0] != EVENT || packet[1] != 0x3E || packet.len() != packet[2] as usize + 3 {
        return;
    }
    let (kind, count) = (packet[3], packet[4]);
    if kind != 2 && kind != 13 {
        return;
    }
    let ext = kind == 13;
    let prefix = if ext { 24 } else { 9 };
    let mut offset = 5;
    for _ in 0..count {
        if packet.len() < offset + prefix {
            return;
        }
        let size = packet[offset + prefix - 1] as usize;
        let end = offset + prefix + size + if ext { 0 } else { 1 };
        if end > packet.len() {
            return;
        }
        f(ext, &packet[offset..end]);
        offset = end;
    }
}

/// A report in BTstack's discovery format, as the virtual controller converts it for
/// Windows: 0xDA (legacy: type, address type, address, RSSI, length, data)
/// or 0xDB (extended: the report as it is)
pub(crate) fn discovery_event(ext: bool, body: &[u8]) -> Vec<u8> {
    let mut e = vec![if ext { 0xDB } else { 0xDA }, body.len() as u8];
    if ext {
        e.extend_from_slice(body);
    } else {
        e.extend_from_slice(&body[..8]);
        e.push(body[body.len() - 1]);
        e.extend_from_slice(&body[8..body.len() - 1]);
    }
    e
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    const PEER: &str = "01:23:45:67:89:AB";
    const OTHER: &str = "01:23:45:67:89:CD";

    #[derive(Default)]
    struct Sinks {
        phy: Vec<Vec<u8>>,
        primary: Vec<Vec<u8>>,
        guest: Vec<Vec<u8>>,
        adverts: Vec<Vec<u8>>,
        changes: Vec<bool>,
    }

    impl Io for Sinks {
        fn physical(&mut self, p: &[u8]) {
            self.phy.push(p.to_vec());
        }
        fn primary(&mut self, p: &[u8]) {
            self.primary.push(p.to_vec());
        }
        fn guest(&mut self, p: &[u8]) {
            self.guest.push(p.to_vec());
        }
        fn advertisement(&mut self, e: &[u8]) {
            self.adverts.push(e.to_vec());
        }
        fn links_changed(&mut self, any: bool) {
            self.changes.push(any);
        }
    }

    struct Rig {
        b: Broker,
        io: Sinks,
        now: Arc<Mutex<Instant>>,
    }

    impl Rig {
        fn new(peers: &[&str]) -> Rig {
            let now = Arc::new(Mutex::new(Instant::now()));
            let clock = now.clone();
            let peers: Vec<String> = peers.iter().map(|s| s.to_string()).collect();
            let mut b = Broker::new(&peers, Box::new(move || *clock.lock().unwrap()));
            b.audio_ready = true;
            Rig { b, io: Sinks::default(), now }
        }
        fn advance(&self, ms: u64) {
            *self.now.lock().unwrap() += Duration::from_millis(ms);
        }
        fn guest(&mut self, p: &[u8]) -> bool {
            self.b.guest_packet(&mut self.io, p)
        }
        fn primary(&mut self, p: &[u8]) -> bool {
            self.b.primary_packet(&mut self.io, p)
        }
        fn controller(&mut self, p: &[u8]) {
            self.b.on_packet(&mut self.io, p);
        }
        fn seen(&mut self, i: usize, address_type: u8, rssi: i8) {
            let raw = self.b.peers[i].raw;
            self.b.seen(&mut self.io, &raw, address_type, rssi);
        }
        fn raw(&self, i: usize) -> [u8; 6] {
            self.b.peers[i].raw
        }
        /// The address of the last create sent to the controller
        fn created_to(&self) -> Vec<u8> {
            let sent = self.io.phy.last().unwrap();
            assert_eq!(&sent[1..3], &[0x0D, 0x20]);
            sent[4 + 6..4 + 12].to_vec()
        }
    }

    fn connection_complete(status: u8, handle: u16, raw: &[u8], interval: u16) -> Vec<u8> {
        let mut body = vec![1, status];
        body.extend_from_slice(&handle.to_le_bytes());
        body.extend_from_slice(&[0, 0]);
        body.extend_from_slice(raw);
        body.extend_from_slice(&interval.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&400u16.to_le_bytes());
        body.push(0);
        let mut p = vec![EVENT, 0x3E, body.len() as u8];
        p.extend_from_slice(&body);
        p
    }

    fn accept_list_create() -> Vec<u8> {
        let mut p = vec![0u8; 25];
        p[4] = 1;
        cmd(OP_LE_CREATE, &p)
    }

    fn one_peer() -> Rig {
        let mut r = Rig::new(&[PEER]);
        r.b.peers[0].address_type = Some(0);
        r
    }

    fn two_peers() -> Rig {
        let mut r = Rig::new(&[PEER, OTHER]);
        for i in 0..2 {
            let mut p = vec![0];
            p.extend_from_slice(&r.raw(i));
            r.guest(&cmd(OP_LE_ADD_ACCEPT, &p));
        }
        r
    }

    #[test]
    fn addresses() {
        assert_eq!(address_bytes(PEER), Some([0xAB, 0x89, 0x67, 0x45, 0x23, 0x01]));
        assert_eq!(address_text(&address_bytes(PEER).unwrap()), PEER);
        assert_eq!(address_bytes("01:23"), None);
        assert_eq!(address_bytes("01:23:45:67:89:XY"), None);
    }

    #[test]
    fn reset_stays_virtual() {
        let mut r = one_peer();
        assert!(!r.guest(&cmd(OP_RESET, &[])));
        assert!(r.io.phy.is_empty());
    }

    #[test]
    fn acl_ownership() {
        let mut r = one_peer();
        r.b.peers[0].handle = Some(2);
        let audio = [2, 0x01, 0x20, 1, 0, b'x'];
        let guest = [2, 0x02, 0x20, 1, 0, b'y'];
        r.guest(&audio);
        r.guest(&guest);
        assert_eq!(r.io.phy, vec![guest.to_vec()]);
        assert!(r.primary(&audio));
        assert!(!r.primary(&guest));
        r.controller(&audio);
        r.controller(&guest);
        assert_eq!(r.io.primary, vec![audio.to_vec()]);
        assert_eq!(r.io.guest, vec![guest.to_vec()]);
        r.controller(&completed(&[(1, 3), (2, 1)]));
        assert_eq!(r.io.guest.last().unwrap(), &completed(&[(2, 1)]));
        assert_eq!(r.io.primary.last().unwrap(), &completed(&[(1, 3)]));
    }

    #[test]
    fn primary_cannot_disconnect_windows_handle() {
        let mut r = one_peer();
        r.b.peers[0].handle = Some(7);
        r.primary(&cmd(OP_DISCONNECT, &[7, 0, 19]));
        assert!(r.io.phy.is_empty());
        assert_eq!(r.io.primary, vec![status_event(OP_DISCONNECT, 2)]);
    }

    #[test]
    fn only_selected_peer() {
        let mut r = one_peer();
        r.guest(&cmd(OP_LE_CREATE, &[0; 25]));
        assert!(r.io.phy.is_empty());
        assert_eq!(r.io.guest, vec![status_event(OP_LE_CREATE, 2)]);
    }

    #[test]
    fn legacy_create_on_extended_controller() {
        let mut r = one_peer();
        r.b.scan_enable = Some(cmd(OP_LE_EXT_SCAN_ENABLE, &[1, 0, 0, 0, 0, 0]));
        let mut p = vec![0u8; 25];
        p[6..12].copy_from_slice(&r.raw(0));
        r.guest(&cmd(OP_LE_CREATE, &p));
        assert_eq!(r.io.phy, vec![cmd(OP_LE_EXT_SCAN_ENABLE, &[0; 6])]);
        r.controller(&complete(OP_LE_EXT_SCAN_ENABLE, 0));
        assert_eq!(&r.io.phy.last().unwrap()[1..3], &[0x43, 0x20]);
        r.controller(&status_event(OP_LE_EXT_CREATE, 0));
        assert_eq!(r.io.guest.last().unwrap(), &status_event(OP_LE_CREATE, 0));
        assert!(r.io.primary.is_empty());
    }

    #[test]
    fn a_fast_interval_is_slowed_at_create() {
        let mut r = one_peer();
        let mut p = vec![0u8; 25];
        p[6..12].copy_from_slice(&r.raw(0));
        p[13..17].copy_from_slice(&[6, 0, 6, 0]);
        r.guest(&cmd(OP_LE_CREATE, &p));
        let sent = r.io.phy.last().unwrap();
        assert_eq!(&sent[4 + 13..4 + 17], &[12, 0, 24, 0]);
    }

    #[test]
    fn this_hosts_buffers_leave_one_for_windows() {
        let mut r = one_peer();
        r.primary(&cmd(OP_READ_BUFFER_SIZE, &[]));
        // ACL length 1021, SCO 64, 8 ACL buffers, 2 SCO
        r.controller(&[EVENT, 0x0E, 11, 1, 0x05, 0x10, 0, 0xFD, 0x03, 64, 8, 0, 2, 0]);
        assert_eq!(u16_at(r.io.primary.last().unwrap(), 10), 7);
    }

    #[test]
    fn read_bd_addr_makes_audio_ready() {
        let mut r = one_peer();
        r.b.audio_ready = false;
        r.primary(&cmd(OP_READ_BD_ADDR, &[]));
        r.controller(&[EVENT, 0x0E, 10, 1, 0x09, 0x10, 0, 1, 2, 3, 4, 5, 6]);
        assert!(r.b.audio_ready);
        assert_eq!(r.b.bd_addr, Some([1, 2, 3, 4, 5, 6]));
    }

    #[test]
    fn commands_wait_for_the_controller() {
        let mut r = one_peer();
        r.primary(&cmd(0x0C14, &[]));
        r.primary(&cmd(0x1001, &[]));
        assert_eq!(r.io.phy.len(), 1);
        r.controller(&complete(0x0C14, 0));
        assert_eq!(r.io.phy.len(), 2);
        assert_eq!(r.io.primary, vec![complete(0x0C14, 0)]);
    }

    #[test]
    fn accept_list_goes_to_the_last_advertiser() {
        let mut r = two_peers();
        r.seen(0, 0, -60);
        r.advance(1000);
        r.seen(1, 0, -50);
        r.guest(&accept_list_create());
        assert_eq!(r.created_to(), r.raw(1));
    }

    #[test]
    fn two_links_route_by_handle() {
        let mut r = two_peers();
        r.seen(0, 0, -60);
        r.guest(&accept_list_create());
        r.controller(&status_event(OP_LE_CREATE, 0));
        r.controller(&connection_complete(0, 0x40, &r.raw(0), 24));
        r.seen(1, 1, -70);
        r.guest(&accept_list_create());
        assert_eq!(r.created_to(), r.raw(1));
        r.controller(&status_event(OP_LE_CREATE, 0));
        r.controller(&connection_complete(0, 0x41, &r.raw(1), 24));
        assert_eq!((r.b.peers[0].handle, r.b.peers[1].handle), (Some(0x40), Some(0x41)));
        for handle in [0x40u8, 0x41, 0x01] {
            r.controller(&[2, handle, 0x20, 1, 0, 9]);
        }
        assert_eq!(r.io.guest.iter().filter(|p| p[0] == 2).count(), 2);
        assert_eq!(r.io.primary.last().unwrap()[1], 0x01);
        let rows = r.b.snapshot();
        assert!(rows[0].connected && rows[1].connected);
        assert_eq!(rows[0].rx_packets, 1);
        assert_eq!(rows[0].interval, Some(24));
        assert_eq!(r.io.changes, vec![true, true]);
        // A disconnection of one leaves the other
        r.controller(&[EVENT, 5, 4, 0, 0x40, 0, 0x13]);
        assert_eq!(r.b.peers[0].handle, None);
        assert_eq!(r.b.peers[1].handle, Some(0x41));
        assert_eq!(r.io.changes.last(), Some(&true));
    }

    #[test]
    fn one_connection_at_a_time() {
        let mut r = two_peers();
        r.seen(0, 0, -60);
        r.guest(&accept_list_create());
        let sent = r.io.phy.len();
        r.guest(&accept_list_create());
        assert_eq!(r.io.phy.len(), sent);
        assert_eq!(r.io.guest.last().unwrap(), &status_event(OP_LE_CREATE, 0x0C));
    }

    #[test]
    fn quiet_target_is_retargeted() {
        let mut r = two_peers();
        r.seen(0, 0, -60);
        r.guest(&accept_list_create());
        r.controller(&status_event(OP_LE_CREATE, 0));
        let guest_events = r.io.guest.len();
        // Too soon: the connection stays
        r.advance(500);
        r.seen(1, 0, -55);
        assert_eq!(r.created_to(), r.raw(0));
        r.advance(2000);
        r.seen(1, 0, -55);
        assert_eq!(r.io.phy.last().unwrap(), &cmd(OP_LE_CREATE_CANCEL, &[]));
        r.controller(&complete(OP_LE_CREATE_CANCEL, 0));
        r.controller(&connection_complete(0x02, 0, &[0; 6], 24));
        // Windows sees neither the cancel nor its completion
        assert_eq!(r.io.guest.len(), guest_events);
        assert_eq!(r.created_to(), r.raw(1));
        r.controller(&status_event(OP_LE_CREATE, 0));
        assert_eq!(r.io.guest.len(), guest_events);
        r.controller(&connection_complete(0, 0x42, &r.raw(1), 24));
        assert_eq!(r.b.peers[1].handle, Some(0x42));
        assert_eq!(&r.io.guest.last().unwrap()[3..5], &[1, 0]);
    }

    #[test]
    fn windows_cancel_during_retarget() {
        let mut r = two_peers();
        r.seen(0, 0, -60);
        r.guest(&accept_list_create());
        r.controller(&status_event(OP_LE_CREATE, 0));
        r.advance(2000);
        r.seen(1, 0, -55);
        r.guest(&cmd(OP_LE_CREATE_CANCEL, &[]));
        assert_eq!(r.io.guest.last().unwrap(), &complete(OP_LE_CREATE_CANCEL, 0));
        r.controller(&complete(OP_LE_CREATE_CANCEL, 0));
        r.controller(&connection_complete(0x02, 0, &[0; 6], 24));
        assert_eq!(&r.io.guest.last().unwrap()[3..5], &[1, 2]);
        assert_eq!(r.b.connecting, None);
    }

    #[test]
    fn a_link_that_beats_the_retarget_ends_it() {
        let mut r = two_peers();
        r.seen(0, 0, -60);
        r.guest(&accept_list_create());
        r.controller(&status_event(OP_LE_CREATE, 0));
        r.advance(2000);
        r.seen(1, 0, -55);
        assert_eq!(r.io.phy.last().unwrap(), &cmd(OP_LE_CREATE_CANCEL, &[]));
        // The first peripheral connects before the cancel takes effect
        r.controller(&connection_complete(0, 0x40, &r.raw(0), 24));
        r.controller(&complete(OP_LE_CREATE_CANCEL, 0x0C));
        assert_eq!(r.b.peers[0].handle, Some(0x40));
        // Windows' next connection and its cancel are the controller's again
        r.guest(&accept_list_create());
        assert_eq!(r.created_to(), r.raw(1));
        r.controller(&status_event(OP_LE_CREATE, 0));
        r.guest(&cmd(OP_LE_CREATE_CANCEL, &[]));
        assert_eq!(r.io.phy.last().unwrap(), &cmd(OP_LE_CREATE_CANCEL, &[]));
    }

    #[test]
    fn the_scan_goes_on_after_a_connection() {
        let mut r = one_peer();
        let scan = cmd(OP_LE_SCAN_ENABLE, &[1, 0]);
        r.b.scan_enable = Some(scan.clone());
        let mut p = vec![0u8; 25];
        p[6..12].copy_from_slice(&r.raw(0));
        r.guest(&cmd(OP_LE_CREATE, &p));
        assert_eq!(r.io.phy, vec![cmd(OP_LE_SCAN_ENABLE, &[0, 0])]);
        r.controller(&complete(OP_LE_SCAN_ENABLE, 0));
        r.controller(&status_event(OP_LE_CREATE, 0));
        r.controller(&connection_complete(0, 0x40, &r.raw(0), 24));
        assert_eq!(r.io.phy.last().unwrap(), &scan);
    }

    #[test]
    fn windows_reset_clears_its_accept_list() {
        let mut r = two_peers();
        r.seen(0, 0, -60);
        assert!(!r.guest(&cmd(OP_RESET, &[])));
        r.guest(&accept_list_create());
        assert!(r.io.phy.is_empty());
        assert_eq!(r.io.guest.last().unwrap(), &status_event(OP_LE_CREATE, 2));
    }

    #[test]
    fn rssi_of_links() {
        let mut r = two_peers();
        r.b.peers[0].handle = Some(0x40);
        r.b.tick(&mut r.io);
        assert_eq!(r.io.phy.last().unwrap(), &cmd(OP_READ_RSSI, &[0x40, 0]));
        r.controller(&[EVENT, 0x0E, 7, 1, 0x05, 0x14, 0, 0x40, 0, 0xC4]);
        assert_eq!(r.b.peers[0].rssi, Some(-60));
        assert!(r.io.primary.is_empty());
        // Not again before RSSI_EVERY
        let sent = r.io.phy.len();
        r.advance(1000);
        r.b.tick(&mut r.io);
        assert_eq!(r.io.phy.len(), sent);
    }

    #[test]
    fn advertisements_of_selected_peers() {
        let mut r = one_peer();
        r.b.peers[0].address_type = None;
        // Two legacy reports: the peer's (random), and another's
        let mut mine = vec![0x00, 0x01];
        mine.extend_from_slice(&r.raw(0));
        mine.extend_from_slice(&[3, 2, 1, 6, 0xC6]);
        let other = [0x00, 0x00, 1, 2, 3, 4, 5, 6, 3, 2, 1, 6, 0xB0];
        let mut event = vec![EVENT, 0x3E, 0, 2, 2];
        event.extend_from_slice(&mine);
        event.extend_from_slice(&other);
        event[2] = (event.len() - 3) as u8;
        r.b.advertising(&mut r.io, &event);
        assert_eq!(r.b.peers[0].address_type, Some(1));
        assert_eq!(r.b.peers[0].adv_rssi, Some(-58));
        assert_eq!(r.io.adverts.len(), 1);
        let e = &r.io.adverts[0];
        assert_eq!((e[0], e[1] as usize), (0xDA, e.len() - 2));
        // type, address type, address, RSSI, length, data
        assert_eq!(&e[4..10], &r.raw(0));
        assert_eq!(e[10], 0xC6);
        assert_eq!(&e[11..], &[3, 2, 1, 6]);
        // A cut event is skipped
        r.b.advertising(&mut r.io, &event[..event.len() - 1]);
        assert_eq!(r.io.adverts.len(), 1);
    }

    #[test]
    fn extended_advertisement_as_it_is() {
        let mut r = one_peer();
        let mut row = vec![0x13, 0x00, 0x00];
        row.extend_from_slice(&r.raw(0));
        row.extend_from_slice(&[1, 0, 0xFF, 0x7F, 0xC6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 2, 1, 6]);
        let mut event = vec![EVENT, 0x3E, (2 + row.len()) as u8, 13, 1];
        event.extend_from_slice(&row);
        r.b.advertising(&mut r.io, &event);
        assert_eq!(r.b.peers[0].adv_rssi, Some(-58));
        assert_eq!(&r.io.adverts[0][2..], &row[..]);
    }
}
