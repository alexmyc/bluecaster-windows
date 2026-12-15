//! Soundcore earbuds and headphones (Anker) list LDAC only while LDAC is
//! turned on in the Soundcore app; otherwise they offer AAC and SBC. The app
//! sets it over the earbuds' own RFCOMM service. A profile that asks for LDAC
//! of such earbuds sets it the same way ([`super::CodecSwitch`]); earbuds that
//! had it off get it back off when no LDAC came of it.
//!
//! The service's UUID is the same for every model up to its last five digits,
//! which differ per model: the earbuds are told by that prefix, and the
//! channel is opened to the UUID their SDP records give. Older models list
//! only the Serial Port service, tried when there is no such UUID.
//!
//! A packet is `direction (5 bytes) | command (2 bytes) | length (2 bytes,
//! little endian) | body | checksum`. The direction is `08 EE 00 00 00` from
//! the host and `09 FF 00 00 01` from the earbuds; the length counts the
//! whole packet, and the checksum is the 8-bit sum of every byte before it.
//! No handshake comes first, and the host acknowledges nothing. The earbuds
//! answer each request with the same command: a read with its value, a write
//! with an empty body. They also send changes on their own (battery, LDAC).
//!
//! The LDAC setting is a byte, 0 off and 1 on. Its own read is answered by
//! few models; most report it only inside their state, at a place that
//! differs per model. So the state is asked for first (every model answers
//! it: that also tells their protocol is spoken), the setting read from it
//! for the models whose layout is known, else from its own read. Earbuds
//! that answer neither get the write all the same, as off before: they are
//! asked only when they do not list LDAC, which they do whenever it is on.
//! Turning LDAC on may end their multipoint connection: that is never
//! written back (the hint tells the user instead).
//!
//! Not tried with real earbuds yet: used only in developer mode
//! ([`super::Vendor::untested`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bt_host::BtHost;
use codec::CodecKind;

use super::channel::{Channel, Place, Received};
use super::{Asked, CodecSwitch};

/// The service, its last five digits left out ([`super::Vendor::services`])
pub const SERVICES: &str = "0cf12d31-fac3-4553-bd80-d6832e7*";
/// The Serial Port service, for models without their own
const SERIAL_PORT: &str = "00001101-0000-1000-8000-00805f9b34fb";

/// What the generic codec switch calls ([`super::Vendor::switch`])
pub const SWITCH: CodecSwitch = CodecSwitch { codecs: &[CodecKind::Ldac], ask, set_back };

const TO_EARBUDS: [u8; 5] = [0x08, 0xEE, 0x00, 0x00, 0x00];
const FROM_EARBUDS: [u8; 5] = [0x09, 0xFF, 0x00, 0x00, 0x01];
/// Direction, command and length
const HEADER: usize = 9;

const STATE: [u8; 2] = [0x01, 0x01];
const LDAC_READ: [u8; 2] = [0x01, 0x7F];
const LDAC_WRITE: [u8; 2] = [0x01, 0xFF];

/// Where the state of a model holds the LDAC setting: (the model's digits
/// in the service UUID, the start of its serial number in the state, the
/// setting's place in the state). The serial number starts with the
/// model's number, which confirms the layout.
const STATE_LAYOUTS: &[(u32, usize, usize)] = &[
    // Space One (A3035)
    (0xB3035, 7, 80),
];

/// Waits for an answer, the request sent again after each
const STATE_WAITS: [Duration; 3] =
    [Duration::from_millis(500), Duration::from_millis(1000), Duration::from_millis(1500)];
/// The setting's own read: one try (no answer is common)
const LDAC_READ_WAITS: [Duration; 1] = [Duration::from_millis(1500)];
const WRITE_WAITS: [Duration; 3] = STATE_WAITS;
/// SDP records asked for while another query runs
const RECORDS_TRIES: usize = 5;
const RECORDS_RETRY: Duration = Duration::from_millis(500);
/// Longest packet accepted (the state is some 100 bytes)
const MAX_PACKET: usize = 1024;
/// Packets kept unread at most
const MAX_INBOX: usize = 32;

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b))
}

/// A packet to the earbuds
fn packet(command: [u8; 2], body: &[u8]) -> Vec<u8> {
    let mut out = TO_EARBUDS.to_vec();
    out.extend(command);
    out.extend(((HEADER + body.len() + 1) as u16).to_le_bytes());
    out.extend(body);
    out.push(checksum(&out));
    out
}

/// A packet from the earbuds
#[derive(Debug, Clone, PartialEq, Eq)]
struct Packet {
    command: [u8; 2],
    body: Vec<u8>,
}

/// Cuts the bytes received into packets: one may come in pieces, one piece
/// may hold several. Bytes that start no valid packet are skipped.
#[derive(Default)]
struct Packets {
    buf: Vec<u8>,
}

impl Packets {
    fn feed(&mut self, data: &[u8]) -> Vec<Packet> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            // To the next direction's start
            let start = self.buf.windows(2).position(|w| w == &FROM_EARBUDS[..2]);
            match start {
                Some(i) => drop(self.buf.drain(..i)),
                None => {
                    // A last byte may be the start of one
                    let keep = usize::from(self.buf.last() == Some(&FROM_EARBUDS[0]));
                    self.buf.drain(..self.buf.len() - keep);
                    return out;
                }
            }
            if self.buf.len() < HEADER {
                return out;
            }
            let length = usize::from(u16::from_le_bytes([self.buf[7], self.buf[8]]));
            if self.buf[..5] != FROM_EARBUDS || !(HEADER + 1..=MAX_PACKET).contains(&length) {
                self.buf.drain(..1);
                continue;
            }
            if self.buf.len() < length {
                return out;
            }
            let (bytes, sum) = (&self.buf[..length - 1], self.buf[length - 1]);
            if checksum(bytes) != sum {
                tracing::debug!("Soundcore: a packet of {length} bytes is not valid");
                self.buf.drain(..1);
                continue;
            }
            out.push(Packet { command: [bytes[5], bytes[6]], body: bytes[HEADER..].to_vec() });
            self.buf.drain(..length);
        }
    }
}

/// The setting's own read answered: one byte, 0 off
fn ldac_answer(p: &Packet) -> Option<bool> {
    match *p.body {
        [value] if p.command == LDAC_READ => Some(value != 0),
        _ => None,
    }
}

/// The model's digits in the service UUID (the last five)
fn model_digits(uuid: &str) -> Option<u32> {
    let digits = uuid.get(uuid.len().checked_sub(5)?..)?;
    u32::from_str_radix(digits, 16).ok()
}

/// The setting in the state of a model whose layout is known
fn ldac_in_state(model: Option<u32>, state: &[u8]) -> Option<bool> {
    let &(model, serial, at) = STATE_LAYOUTS.iter().find(|l| Some(l.0) == model)?;
    // The model's number, as the serial number starts with it
    let number = format!("{:04X}", model & 0xFFFF);
    (state.get(serial..serial + 4)? == number.as_bytes()).then_some(())?;
    state.get(at).map(|&v| v != 0)
}

/// The service UUID the records give, of the earbuds' own service
fn own_service(records: &[bt_host::SdpRecord]) -> Option<&str> {
    let prefix = SERVICES.trim_end_matches('*');
    records
        .iter()
        .flat_map(|r| &r.classes)
        .find(|c| c.get(..prefix.len()).is_some_and(|p| p.eq_ignore_ascii_case(prefix)))
        .map(String::as_str)
}

/// Where the control channel is: the UUID of the earbuds' own service and
/// its model's digits, else the Serial Port
fn places(host: &BtHost, addr: [u8; 6]) -> (Vec<Place>, Option<u32>) {
    let mut records = None;
    for _ in 0..RECORDS_TRIES {
        match host.device_services(addr) {
            Ok(r) => {
                records = Some(r);
                break;
            }
            Err(bt_host::ServicesError::Busy) => std::thread::sleep(RECORDS_RETRY),
            Err(e) => {
                tracing::info!("Soundcore: SDP records not known ({e:?})");
                break;
            }
        }
    }
    let own = records.as_deref().and_then(own_service);
    let mut places = Vec::new();
    if let Some(uuid) = own.and_then(bt_host::parse_uuid) {
        places.push(Place::Uuid(uuid));
    }
    places.push(Place::Service(SERIAL_PORT));
    let model = own.and_then(model_digits);
    tracing::info!(
        "Soundcore: {}",
        match model {
            Some(m) => format!("their own service, model digits {m:05X}"),
            None => "no service of their own listed, trying the Serial Port".into(),
        }
    );
    (places, model)
}

/// Why a wait ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Timeout,
    /// The channel closed: the earbuds went away, or restart
    Closed,
}

/// The LDAC setting as read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ldac {
    On,
    Off,
    /// The earbuds answer the state but report the setting nowhere known
    Unknown,
}

/// The control channel to the earbuds; closed when dropped
struct Link<'a> {
    channel: Channel<'a>,
    packets: Packets,
    inbox: VecDeque<Packet>,
    model: Option<u32>,
}

impl<'a> Link<'a> {
    fn open(host: &'a BtHost, addr: [u8; 6]) -> Option<Link<'a>> {
        let (places, model) = places(host, addr);
        let channel = Channel::open(host, addr, "Soundcore", &places)?;
        Some(Link { channel, packets: Packets::default(), inbox: VecDeque::new(), model })
    }

    /// Reads what comes until `deadline` once
    fn pump(&mut self, deadline: Instant) -> Result<(), Wait> {
        let data = match self.channel.receive(deadline) {
            Received::Data(d) => d,
            Received::Timeout => return Err(Wait::Timeout),
            Received::Closed => return Err(Wait::Closed),
        };
        for p in self.packets.feed(&data) {
            tracing::debug!("Soundcore: received {:02X?} ({} bytes)", p.command, p.body.len());
            if self.inbox.len() == MAX_INBOX {
                self.inbox.pop_front();
            }
            self.inbox.push_back(p);
        }
        Ok(())
    }

    /// Sends a packet and waits for one that `wanted` accepts; the same
    /// packet again after each wait
    fn exchange(&mut self, bytes: &[u8], wanted: impl Fn(&Packet) -> bool, waits: &[Duration]) -> Result<Packet, Wait> {
        for &wait in waits {
            if !self.channel.send(bytes.to_vec()) {
                return Err(Wait::Closed);
            }
            let deadline = Instant::now() + wait;
            loop {
                if let Some(i) = self.inbox.iter().position(&wanted) {
                    return Ok(self.inbox.remove(i).unwrap_or_else(|| unreachable!()));
                }
                match self.pump(deadline) {
                    Ok(()) => {}
                    Err(Wait::Timeout) => break,
                    Err(Wait::Closed) => return Err(Wait::Closed),
                }
            }
        }
        Err(Wait::Timeout)
    }

    /// The setting, from the state or its own read. Err: the state is not
    /// answered (not their protocol, or the channel closed).
    fn read_ldac(&mut self) -> Result<Ldac, Wait> {
        let state = match self.exchange(&packet(STATE, &[]), |p| p.command == STATE, &STATE_WAITS) {
            Ok(p) => p.body,
            Err(e) => {
                if e == Wait::Timeout {
                    tracing::info!("Soundcore: no answer to the state request");
                }
                return Err(e);
            }
        };
        if let Some(on) = ldac_in_state(self.model, &state) {
            tracing::info!("Soundcore: LDAC is {} (state of {} bytes)", on_off(on), state.len());
            return Ok(if on { Ldac::On } else { Ldac::Off });
        }
        match self.exchange(&packet(LDAC_READ, &[]), |p| ldac_answer(p).is_some(), &LDAC_READ_WAITS) {
            Ok(p) => {
                let on = ldac_answer(&p) == Some(true);
                tracing::info!("Soundcore: LDAC is {}", on_off(on));
                Ok(if on { Ldac::On } else { Ldac::Off })
            }
            Err(Wait::Timeout) => {
                tracing::info!("Soundcore: the state ({} bytes) answered, the LDAC setting not reported", state.len());
                Ok(Ldac::Unknown)
            }
            Err(Wait::Closed) => Err(Wait::Closed),
        }
    }

    /// Writes the setting. True when the earbuds took it, also when they end
    /// the link for it, or when they do not answer: a new connection tells.
    fn write_ldac(&mut self, on: bool) -> bool {
        // A change they sent before is not the answer
        self.inbox.clear();
        let wanted = |p: &Packet| p.command == LDAC_WRITE || ldac_answer(p).is_some();
        match self.exchange(&packet(LDAC_WRITE, &[u8::from(on)]), wanted, &WRITE_WAITS) {
            Ok(p) => match ldac_answer(&p) {
                Some(now) if now != on => {
                    tracing::warn!(
                        "Soundcore: the earbuds did not take LDAC {} (they report it {})",
                        on_off(on),
                        on_off(now)
                    );
                    false
                }
                _ => {
                    tracing::info!("Soundcore: LDAC set {}", on_off(on));
                    true
                }
            },
            Err(Wait::Closed) => {
                tracing::info!("Soundcore: the control channel closed at the write");
                true
            }
            Err(Wait::Timeout) => {
                tracing::info!("Soundcore: no answer to the LDAC write");
                true
            }
        }
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// Asks for LDAC turned on ([`CodecSwitch::ask`])
fn ask(host: &BtHost, addr: [u8; 6], codec: CodecKind) -> Asked {
    if codec != CodecKind::Ldac {
        return Asked::Nothing;
    }
    let Some(mut link) = Link::open(host, addr) else { return Asked::Nothing };
    match link.read_ldac() {
        Ok(Ldac::On) => Asked::AlreadySet,
        Ok(Ldac::Off) if link.write_ldac(true) => Asked::Written(0),
        // Not read: off, since the earbuds list LDAC whenever it is on, and
        // they are asked only when they do not
        Ok(Ldac::Unknown) => {
            tracing::info!("Soundcore: LDAC taken as off, as they do not list it");
            if link.write_ldac(true) { Asked::Written(0) } else { Asked::Nothing }
        }
        Ok(Ldac::Off) | Err(_) => Asked::Nothing,
    }
}

/// Sets the value read before back ([`CodecSwitch::set_back`])
fn set_back(host: &BtHost, addr: [u8; 6], before: u32) -> bool {
    let before = before != 0;
    let Some(mut link) = Link::open(host, addr) else { return false };
    match link.read_ldac() {
        Ok(Ldac::On) if before => false,
        Ok(Ldac::Off) if !before => false,
        // Not read: written, it is not known to be as before
        Ok(_) => link.write_ldac(before),
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap()).collect()
    }

    fn one(bytes: &[u8]) -> Packet {
        let got = Packets::default().feed(bytes);
        assert_eq!(got.len(), 1, "{bytes:02X?}");
        got.into_iter().next().unwrap()
    }

    #[test]
    fn requests() {
        assert_eq!(packet(STATE, &[]), hex("08 ee 00 00 00 01 01 0a 00 02"));
        assert_eq!(packet([0x01, 0x03], &[]), hex("08 ee 00 00 00 01 03 0a 00 04"));
        assert_eq!(packet([0x01, 0x05], &[]), hex("08 ee 00 00 00 01 05 0a 00 06"));
        assert_eq!(packet(LDAC_READ, &[]), hex("08 ee 00 00 00 01 7f 0a 00 80"));
        assert_eq!(packet(LDAC_WRITE, &[1]), hex("08 ee 00 00 00 01 ff 0b 00 01 02"));
        assert_eq!(packet(LDAC_WRITE, &[0]), hex("08 ee 00 00 00 01 ff 0b 00 00 01"));
        assert_eq!(packet([0x06, 0x81], &hex("02 00 01 00")), hex("08 ee 00 00 00 06 81 0e 00 02 00 01 00 8e"));
    }

    #[test]
    fn answers() {
        let ack = one(&hex("09 ff 00 00 01 01 ff 0a 00 13"));
        assert_eq!(ack, Packet { command: LDAC_WRITE, body: vec![] });
        assert_eq!(ldac_answer(&ack), None);
        let on = one(&hex("09 ff 00 00 01 01 7f 0b 00 01 95"));
        assert_eq!(ldac_answer(&on), Some(true));
        assert_eq!(ldac_answer(&Packet { command: LDAC_READ, body: vec![0] }), Some(false));
        // Another command's byte, or more than one
        assert_eq!(ldac_answer(&Packet { command: [0x01, 0x11], body: vec![1] }), None);
        assert_eq!(ldac_answer(&Packet { command: LDAC_READ, body: vec![1, 0] }), None);
        let battery = one(&hex("09 ff 00 00 01 01 03 0c 00 03 04 20"));
        assert_eq!(battery, Packet { command: [0x01, 0x03], body: vec![3, 4] });
        let mode = one(&hex("09 ff 00 00 01 06 01 0e 00 02 02 01 00 23"));
        assert_eq!(mode.body, hex("02 02 01 00"));
        // Two firmware versions and a serial number
        let mut versions = hex("09 ff 00 00 01 01 05 24 00");
        versions.extend(b"12.3423.450123456789ABCDEF");
        versions.push(0xC9);
        assert_eq!(one(&versions).body, b"12.3423.450123456789ABCDEF");
    }

    #[test]
    fn packets_in_pieces_together_and_after_noise() {
        let mut stream = hex("00 09 13 09");
        stream.extend(hex("09 ff 00 00 01 01 ff 0a 00 13"));
        stream.extend(hex("09 ff 00 00 01 01 7f 0b 00 01 95"));
        for size in 1..stream.len() {
            let mut packets = Packets::default();
            let got: Vec<_> = stream.chunks(size).flat_map(|c| packets.feed(c)).collect();
            assert_eq!(got.len(), 2, "pieces of {size}");
            assert_eq!(got[1].command, LDAC_READ);
        }
    }

    #[test]
    fn broken_packets_are_skipped() {
        // A wrong checksum, a length too short, the host's direction
        assert!(Packets::default().feed(&hex("09 ff 00 00 01 01 ff 0a 00 14")).is_empty());
        assert!(Packets::default().feed(&hex("09 ff 00 00 01 01 ff 05 00 13")).is_empty());
        assert!(Packets::default().feed(&hex("08 ee 00 00 00 01 7f 0a 00 80")).is_empty());
        // The next one counts
        let mut stream = hex("09 ff 00 00 01 01 ff 0a 00 14");
        stream.extend(hex("09 ff 00 00 01 01 ff 0a 00 13"));
        assert_eq!(Packets::default().feed(&stream), [Packet { command: LDAC_WRITE, body: vec![] }]);
        // A length beyond what is accepted does not hold back what follows
        let mut stream = hex("09 ff 00 00 01 01 01 ff ff");
        stream.extend(hex("09 ff 00 00 01 01 ff 0a 00 13"));
        assert_eq!(Packets::default().feed(&stream).len(), 1);
    }

    #[test]
    fn the_service_and_the_model() {
        let record = |class: &str| bt_host::SdpRecord { classes: vec![class.into()], ..Default::default() };
        let records = [record(SERIAL_PORT), record("0cf12d31-fac3-4553-bd80-d6832e7b3035")];
        let own = own_service(&records).unwrap();
        assert_eq!(own, "0cf12d31-fac3-4553-bd80-d6832e7b3035");
        assert_eq!(model_digits(own), Some(0xB3035));
        assert_eq!(own_service(&records[..1]), None);
        assert!(bt_host::parse_uuid(own).is_some());
    }

    #[test]
    fn ldac_in_a_known_state_layout() {
        let mut state = vec![0u8; 82];
        state[0] = 4;
        state[1] = 0xFF;
        state[2..7].copy_from_slice(b"01.23");
        state[7..23].copy_from_slice(b"3035ABCDEF012345");
        state[80] = 1;
        assert_eq!(ldac_in_state(Some(0xB3035), &state), Some(true));
        state[80] = 0;
        assert_eq!(ldac_in_state(Some(0xB3035), &state), Some(false));
        // Another model, none known, a serial of another model, cut short
        assert_eq!(ldac_in_state(Some(0xB3947), &state), None);
        assert_eq!(ldac_in_state(None, &state), None);
        let mut other = state.clone();
        other[7..11].copy_from_slice(b"3947");
        assert_eq!(ldac_in_state(Some(0xB3035), &other), None);
        assert_eq!(ldac_in_state(Some(0xB3035), &state[..80]), None);
    }
}
