//! vivo TWS 5 Pro earbuds support LE Audio, yet advertise no LE Audio service
//! to a PC: only vivo's own data and Swift Pair (issue #814). Their LE Audio
//! seems to come with game mode, which vivo's app sets over the earbuds' own
//! protocol on their RFCOMM service. With an adapter that has LE Audio, the
//! first connection to such earbuds turns game mode on, then looks whether
//! they advertise LE Audio now, or list it in their GATT services. Earbuds
//! that show none get game mode back as it was. Once per earbuds: the record
//! keeps that they were asked.
//!
//! The protocol as vivo-tws documents it (ex1side, MIT,
//! THIRD_PARTY_LICENSES.md). A packet is `FF | version | flags | length |
//! vendor (2 bytes) | command (2 bytes) | payload`, big endian; flags bit 1
//! makes the length 2 bytes, bit 0 adds a checksum byte after the payload.
//! The session starts with GAIA's (vendor 0x000A) command 0x0300, version 4;
//! vivo's commands (vendor 0x001B) are version 3. An answer has the
//! command's top bit set, its payload starts with a status (0: fine). The
//! earbuds may ask for the time (0x8509): answered with century, year,
//! month, day, hour, minute and second.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bt_host::BtHost;

use super::channel::{Channel, Place, Received};

/// The service of vivo's protocol, named after vivo's company id
pub const OWN_SERVICE: &str = "00000837-d102-11e1-9b23-00025b00a5a5";

/// The service, then the channels vivo's earbuds were seen serving it on
const PLACES: [Place; 3] = [Place::Service(OWN_SERVICE), Place::Channel(11), Place::Channel(13)];

const START: u8 = 0xFF;
const GAIA: u16 = 0x000A;
const VIVO: u16 = 0x001B;
const ANSWER: u16 = 0x8000;
const HANDSHAKE: u16 = 0x0300;
const TIME_ASKED: u16 = 0x8509;
const TIME: u16 = 0x0509;
const GAME_WRITE: u16 = 0x0151;
const GAME_READ: u16 = 0x0251;

/// How long an answer is waited for
const ANSWER_TIMEOUT: Duration = Duration::from_millis(2500);
/// How long the earbuds are looked for over LE after game mode changed
const FIND_TIMEOUT: Duration = Duration::from_secs(8);
/// How long the LE link and its service discovery may take
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);

// GATT services that tell LE Audio
const PACS: u16 = 0x1850;
const ASCS: u16 = 0x184E;
const CAS: u16 = 0x1853;

fn packet(version: u8, vendor: u16, command: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![START, version, 0, payload.len() as u8];
    p.extend(vendor.to_be_bytes());
    p.extend(command.to_be_bytes());
    p.extend(payload);
    p
}

/// A packet read
#[derive(Debug, PartialEq, Eq)]
struct Packet {
    vendor: u16,
    command: u16,
    payload: Vec<u8>,
}

/// Cuts the bytes received into packets
#[derive(Default)]
struct Packets {
    buf: Vec<u8>,
}

impl Packets {
    fn feed(&mut self, data: &[u8]) -> Vec<Packet> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            let Some(start) = self.buf.iter().position(|&b| b == START) else {
                self.buf.clear();
                return out;
            };
            self.buf.drain(..start);
            let b = &self.buf;
            if b.len() < 4 {
                return out;
            }
            let flags = b[2];
            let (length, header) = if flags & 0x02 != 0 {
                if b.len() < 5 {
                    return out;
                }
                (usize::from(u16::from_be_bytes([b[3], b[4]])), 9)
            } else {
                (usize::from(b[3]), 8)
            };
            if b.len() < header {
                return out;
            }
            // A stray FF: no packet starts there
            let vendor = u16::from_be_bytes([b[header - 4], b[header - 3]]);
            if flags & !0x03 != 0 || (vendor != GAIA && vendor != VIVO) {
                self.buf.remove(0);
                continue;
            }
            let total = header + length + usize::from(flags & 0x01 != 0);
            if b.len() < total {
                return out;
            }
            out.push(Packet {
                vendor,
                command: u16::from_be_bytes([b[header - 2], b[header - 1]]),
                payload: b[header..header + length].to_vec(),
            });
            self.buf.drain(..total);
        }
    }
}

/// The answer to the earbuds' time request
fn time_answer() -> Vec<u8> {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    let year = now.year().clamp(0, 9999) as u16;
    packet(
        3,
        VIVO,
        TIME,
        &[
            (year / 100) as u8,
            (year % 100) as u8,
            u8::from(now.month()),
            now.day(),
            now.hour(),
            now.minute(),
            now.second(),
        ],
    )
}

/// What came of a read
enum Read {
    Value(u8),
    NoAnswer,
    Closed,
}

/// The control channel and what came over it
struct Link<'a> {
    channel: Channel<'a>,
    packets: Packets,
    received: VecDeque<Packet>,
}

impl<'a> Link<'a> {
    /// The channel, once the earbuds answered the handshake
    fn open(host: &'a BtHost, addr: [u8; 6]) -> Option<Link<'a>> {
        let channel = Channel::open(host, addr, "vivo", &PLACES)?;
        let mut link = Link { channel, packets: Packets::default(), received: VecDeque::new() };
        if !link.channel.send(packet(4, GAIA, HANDSHAKE, &[])) {
            return None;
        }
        match link.wait_for(GAIA, HANDSHAKE | ANSWER) {
            Ok(_) => Some(link),
            Err(Read::NoAnswer) => {
                tracing::info!("vivo: the earbuds did not answer the handshake");
                None
            }
            Err(_) => None,
        }
    }

    /// The next packet of `vendor`'s `command`, until the answer timeout
    fn wait_for(&mut self, vendor: u16, command: u16) -> Result<Packet, Read> {
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        loop {
            while let Some(p) = self.received.pop_front() {
                tracing::debug!("vivo: received {:04X}/{:04X} {:02X?}", p.vendor, p.command, p.payload);
                if p.vendor == VIVO && p.command == TIME_ASKED && !self.channel.send(time_answer()) {
                    return Err(Read::Closed);
                }
                if p.vendor == vendor && p.command == command {
                    return Ok(p);
                }
            }
            match self.channel.receive(deadline) {
                Received::Data(data) => self.received.extend(self.packets.feed(&data)),
                Received::Timeout => return Err(Read::NoAnswer),
                Received::Closed => return Err(Read::Closed),
            }
        }
    }

    /// Game mode (1: on) as the earbuds report it
    fn read_game(&mut self) -> Read {
        if !self.channel.send(packet(3, VIVO, GAME_READ, &[])) {
            return Read::Closed;
        }
        match self.wait_for(VIVO, GAME_READ | ANSWER) {
            Ok(p) => match p.payload[..] {
                [0, on, ..] if on <= 1 => Read::Value(on),
                _ => Read::NoAnswer,
            },
            Err(r) => r,
        }
    }

    /// Sets game mode. True when the earbuds took it, also when they ended
    /// the link for it.
    fn write_game(&mut self, on: u8) -> bool {
        if !self.channel.send(packet(3, VIVO, GAME_WRITE, &[on])) {
            tracing::info!("vivo: game mode could not be sent");
            return false;
        }
        match self.wait_for(VIVO, GAME_WRITE | ANSWER) {
            Err(Read::Closed) => return true,
            Ok(p) if p.payload.first().is_some_and(|&s| s != 0) => {
                tracing::info!("vivo: the earbuds refused game mode {on} (status {})", p.payload[0]);
                return false;
            }
            _ => {}
        }
        match self.read_game() {
            Read::Value(v) if v != on => {
                tracing::warn!("vivo: the earbuds did not take game mode {on} (they report {v})");
                false
            }
            Read::Closed => true,
            _ => {
                tracing::info!("vivo: game mode set to {on}");
                true
            }
        }
    }
}

/// Where the earbuds showed LE Audio
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// In what they advertise: their LE Audio entry shows on the next scan
    Advertised,
    /// In their GATT services only
    Services,
}

/// What came of looking for the earbuds' LE Audio
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Looked {
    pub found: Option<Found>,
    /// The earbuds ended the link: a new connection is due
    pub link_closed: bool,
    /// Game mode is to be set back off on that new connection
    /// ([`set_game_off`])
    pub set_back: bool,
}

/// Turns game mode on in the connected earbuds and looks whether they show
/// LE Audio then. Game mode is set back off when it was off and showed
/// nothing. None: the earbuds do not speak the protocol or report no game
/// mode (nothing written).
pub fn look_for_le_audio(host: &BtHost, addr: [u8; 6]) -> Option<Looked> {
    let mut link = Link::open(host, addr)?;
    let before = match link.read_game() {
        Read::Value(v) => v,
        Read::NoAnswer => {
            tracing::info!("vivo: these earbuds report no game mode");
            return None;
        }
        Read::Closed => return None,
    };
    tracing::info!("vivo: game mode is {before}");
    if before == 0 && !link.write_game(1) {
        return None;
    }
    let mut link_closed = link.channel.closed();
    drop(link);
    let found = look_over_le(host, addr);
    let mut set_back = false;
    match found {
        Some(f) => tracing::info!("vivo: LE Audio found with game mode on ({f:?})"),
        None if before == 0 => {
            tracing::info!("vivo: no LE Audio with game mode on either, setting it back off");
            // Gone with the link: set back on the new connection
            if link_closed {
                set_back = true;
            } else {
                match set_game_off(host, addr) {
                    Some(closed) => link_closed = closed,
                    None => (set_back, link_closed) = (true, true),
                }
            }
        }
        None => tracing::info!("vivo: no LE Audio, game mode stays on as it was"),
    }
    Some(Looked { found, link_closed, set_back })
}

/// Sets game mode off in the connected earbuds: whether they ended the link
/// for it. None: no channel to them.
pub fn set_game_off(host: &BtHost, addr: [u8; 6]) -> Option<bool> {
    let mut link = Link::open(host, addr)?;
    link.write_game(0);
    Some(link.channel.closed())
}

/// Whether the earbuds advertise LE Audio, else whether their GATT services
/// list it
fn look_over_le(host: &BtHost, addr: [u8; 6]) -> Option<Found> {
    let Some(seen) = host.le_find(addr, FIND_TIMEOUT) else {
        tracing::info!("vivo: the earbuds were not seen over LE");
        return None;
    };
    if seen.le_audio && !seen.appearance_only {
        return Some(Found::Advertised);
    }
    tracing::info!("vivo: no LE Audio advertised (UUIDs {:04X?})", seen.uuids16);
    if !seen.connectable {
        return None;
    }
    let device = match host.le_connect_bare(seen.addr, "", CONNECT_TIMEOUT) {
        Ok(d) => d,
        Err(e) => {
            tracing::info!("vivo: no LE link to look at the services ({e})");
            return None;
        }
    };
    let services: Vec<u16> = host.le_services(device).iter().map(|s| s.uuid16).filter(|&u| u != 0).collect();
    host.le_disconnect(device);
    tracing::info!("vivo: GATT services {services:04X?}");
    services.iter().any(|u| [PACS, ASCS, CAS].contains(u)).then_some(Found::Services)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    #[test]
    fn packets_as_vivo_tws_sends_them() {
        assert_eq!(packet(4, GAIA, HANDSHAKE, &[]), hex("FF040000000A0300"));
        assert_eq!(packet(3, VIVO, GAME_WRITE, &[1]), hex("FF030001001B015101"));
        assert_eq!(packet(3, VIVO, GAME_READ, &[]), hex("FF030000001B0251"));
    }

    #[test]
    fn packets_are_cut_from_the_stream() {
        let mut p = Packets::default();
        // Split across two reads, with noise before it
        assert!(p.feed(&hex("0102FF030002001B82")).is_empty());
        let got = p.feed(&hex("510001FF040000000A8300"));
        assert_eq!(
            got,
            vec![
                Packet { vendor: VIVO, command: 0x8251, payload: vec![0, 1] },
                Packet { vendor: GAIA, command: 0x8300, payload: vec![] },
            ]
        );
    }

    #[test]
    fn a_stray_ff_does_not_hide_a_packet() {
        let mut p = Packets::default();
        // Flags no packet has, then a vendor none of these
        let got = p.feed(&hex("FF30FF03FF0201AA0000FF030002001B82510001"));
        assert_eq!(got, vec![Packet { vendor: VIVO, command: 0x8251, payload: vec![0, 1] }]);
        assert!(p.buf.is_empty());
    }

    #[test]
    fn long_lengths_and_checksums() {
        let mut p = Packets::default();
        // Flags 03: a 2-byte length and a checksum byte after the payload
        let got = p.feed(&hex("FF0303000200 1B8251 0000 AB".replace(' ', "").as_str()));
        assert_eq!(got, vec![Packet { vendor: VIVO, command: 0x8251, payload: vec![0, 0] }]);
        assert!(p.buf.is_empty());
    }

    #[test]
    fn the_time_answer_is_a_vivo_packet() {
        let a = time_answer();
        assert_eq!(&a[..8], &hex("FF030007001B0509")[..]);
        assert_eq!(a.len(), 15);
    }
}
