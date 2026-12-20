//! EarFun earbuds offer either LDAC or the aptX family: EarFun's app has a
//! codec setting that chooses which, and the earbuds restart when it
//! changes. A profile that asks for one of those codecs sets it the same way
//! ([`super::CodecSwitch`]); earbuds that had another value get it back when
//! the codec did not come of it.
//!
//! The app speaks to the earbuds over their serial port service, which has
//! no service class of EarFun's own. A packet is `FF | version (04; 03 also
//! read) | flags (00: no checksum) | payload length | vendor (2 bytes) |
//! command (2 bytes) | payload`, big endian, the same header as in
//! [`super::vivo`]. EarFun's commands are under vendor 0x000A; a read has no
//! payload, a write carries the value. An answer is read from its command
//! with or without the top bit set; the value is the second payload byte.
//! Whether the first one is a status is not known: with the top bit set, a
//! first byte other than 0 is taken as a refusal.
//!
//! The codec setting is read with 0x032F and written with 0x032E. Its values:
//! 0x00 stable connection (SBC and AAC), 0x01 aptX, 0x03 aptX Adaptive, 0x13
//! aptX Lossless, 0x08 LDAC. Which aptX variants each aptX value brings is our
//! assumption: 0x01 for aptX and aptX HD, 0x03 for aptX Adaptive. A value that
//! does not bring the codec is set back by the generic switch. BlueCaster has
//! no aptX Lossless: 0x13 is only read and set back.
//!
//! The earbuds have a restart command too. It is never sent: a codec change
//! is expected to restart them by itself. Multipoint and the LE Audio switch
//! are never written.
//!
//! EarFun's company id in a Device ID record is assumed, not seen: their
//! record may name the chip's maker instead, and then only developer mode's
//! "Always" uses the protocol. As the serial port service is common, nothing
//! is written to a device that does not answer the read in EarFun's format.
//!
//! Not tried with real earbuds yet: used only in developer mode
//! ([`super::Vendor::untested`]).

use std::time::{Duration, Instant};

use bt_host::BtHost;
use codec::CodecKind;

use super::channel::{Channel, Place, Received};
use super::{Asked, CodecSwitch};

/// The serial port service
const SERIAL_PORT: &str = "00001101-0000-1000-8000-00805f9b34fb";
const PLACES: [Place; 1] = [Place::Service(SERIAL_PORT)];

/// What the generic codec switch calls ([`super::Vendor::switch`])
pub const SWITCH: CodecSwitch = CodecSwitch {
    codecs: &[CodecKind::Ldac, CodecKind::Aptx, CodecKind::AptxHd, CodecKind::AptxAdaptive],
    ask,
    set_back,
};

const START: u8 = 0xFF;
const VERSION: u8 = 0x04;
const VENDOR: u16 = 0x000A;
const ANSWER: u16 = 0x8000;
const CODEC_WRITE: u16 = 0x032E;
const CODEC_READ: u16 = 0x032F;

const STABLE: u8 = 0x00;
const APTX: u8 = 0x01;
const APTX_ADAPTIVE: u8 = 0x03;
const APTX_LOSSLESS: u8 = 0x13;
const LDAC: u8 = 0x08;

/// How long the answer to the read is waited for
const ANSWER_TIMEOUT: Duration = Duration::from_millis(2000);
/// How long the earbuds are given to answer a write, or to restart for it
const WRITE_WAIT: Duration = Duration::from_secs(4);
/// Bytes kept while no packet fits (more: not EarFun's protocol)
const MAX_BUFFER: usize = 1024;

fn packet(command: u16, payload: &[u8]) -> Vec<u8> {
    let mut p = vec![START, VERSION, 0x00, payload.len() as u8];
    p.extend(VENDOR.to_be_bytes());
    p.extend(command.to_be_bytes());
    p.extend(payload);
    p
}

/// A packet read
#[derive(Debug, Clone, PartialEq, Eq)]
struct Packet {
    vendor: u16,
    command: u16,
    payload: Vec<u8>,
}

/// Cuts the bytes received into packets: one may come in pieces, one piece
/// may hold several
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
            if b.len() < 8 {
                break;
            }
            // A stray FF: no packet starts there
            if !matches!(b[1], 0x03 | 0x04) || b[2] != 0x00 {
                self.buf.remove(0);
                continue;
            }
            let total = 8 + usize::from(b[3]);
            if b.len() < total {
                break;
            }
            out.push(Packet {
                vendor: u16::from_be_bytes([b[4], b[5]]),
                command: u16::from_be_bytes([b[6], b[7]]),
                payload: b[8..total].to_vec(),
            });
            self.buf.drain(..total);
        }
        if self.buf.len() > MAX_BUFFER {
            self.buf.clear();
        }
        out
    }
}

/// What an answer to `command` says
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reply {
    Value(u8),
    /// The top bit set and a status other than 0
    Refused(u8),
    /// No value in it
    Empty,
}

/// The packet as an answer to `command` (with or without the top bit)
fn reply(p: &Packet, command: u16) -> Option<Reply> {
    if p.vendor != VENDOR || p.command & !ANSWER != command {
        return None;
    }
    let acknowledged = p.command & ANSWER != 0;
    Some(match *p.payload.as_slice() {
        [status, ..] if acknowledged && status != 0x00 => Reply::Refused(status),
        [_, value, ..] => Reply::Value(value),
        _ => Reply::Empty,
    })
}

/// The codec setting's value that brings `codec`
fn value_for(codec: CodecKind) -> Option<u8> {
    match codec {
        CodecKind::Ldac => Some(LDAC),
        CodecKind::Aptx | CodecKind::AptxHd => Some(APTX),
        CodecKind::AptxAdaptive => Some(APTX_ADAPTIVE),
        _ => None,
    }
}

/// The values known; others are not written over (or back)
fn value_name(value: u8) -> Option<&'static str> {
    match value {
        STABLE => Some("stable connection"),
        APTX => Some("aptX"),
        APTX_ADAPTIVE => Some("aptX Adaptive"),
        APTX_LOSSLESS => Some("aptX Lossless"),
        LDAC => Some("LDAC"),
        _ => None,
    }
}

/// Why a wait ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Timeout,
    /// The channel closed: the earbuds went away, or restart
    Closed,
}

/// The control channel to the earbuds; closed when dropped
struct Link<'a> {
    channel: Channel<'a>,
    packets: Packets,
}

impl<'a> Link<'a> {
    fn open(host: &'a BtHost, addr: [u8; 6]) -> Option<Link<'a>> {
        let channel = Channel::open(host, addr, "EarFun", &PLACES)?;
        Some(Link { channel, packets: Packets::default() })
    }

    fn send(&mut self, command: u16, payload: &[u8]) -> Result<(), Wait> {
        if self.channel.send(packet(command, payload)) { Ok(()) } else { Err(Wait::Closed) }
    }

    /// The first answer to `command` until `deadline`; other packets are
    /// passed over
    fn answer(&mut self, command: u16, deadline: Instant) -> Result<Reply, Wait> {
        loop {
            let data = match self.channel.receive(deadline) {
                Received::Data(d) => d,
                Received::Timeout => return Err(Wait::Timeout),
                Received::Closed => return Err(Wait::Closed),
            };
            let mut others = 0;
            for p in self.packets.feed(&data) {
                if let Some(r) = reply(&p, command) {
                    return Ok(r);
                }
                others += 1;
            }
            if others > 0 {
                tracing::debug!("EarFun: {others} other packets passed over");
            }
        }
    }

    /// The codec setting; None when not read as EarFun's earbuds answer
    fn read_codec(&mut self) -> Option<u8> {
        if self.send(CODEC_READ, &[]).is_err() {
            return None;
        }
        match self.answer(CODEC_READ, Instant::now() + ANSWER_TIMEOUT) {
            Ok(Reply::Value(v)) if value_name(v).is_some() => Some(v),
            Ok(Reply::Value(v)) => {
                tracing::info!("EarFun: codec setting {v:#04X} is not one known, left as it is");
                None
            }
            Ok(r) => {
                tracing::info!("EarFun: the codec setting was not read ({r:?})");
                None
            }
            Err(Wait::Timeout) => {
                tracing::info!("EarFun: no answer to the codec read");
                None
            }
            Err(Wait::Closed) => None,
        }
    }

    /// Writes the codec setting. True unless the earbuds refused it: they may
    /// restart for it (the channel closes) or answer it, and a new connection
    /// tells what they offer.
    fn write_codec(&mut self, value: u8) -> bool {
        let name = value_name(value).unwrap_or("not known");
        if self.send(CODEC_WRITE, &[value]).is_err() {
            tracing::info!("EarFun: the control channel closed at the write");
            return true;
        }
        let deadline = Instant::now() + WRITE_WAIT;
        let mut answered = false;
        loop {
            match self.answer(CODEC_WRITE, deadline) {
                Ok(Reply::Refused(status)) => {
                    tracing::warn!("EarFun: the earbuds refused codec setting {name} (status {status:#04X})");
                    return false;
                }
                // Answered: they may still restart
                Ok(_) => answered = true,
                Err(Wait::Closed) => {
                    tracing::info!("EarFun: codec setting {name} written, the earbuds restart");
                    return true;
                }
                Err(Wait::Timeout) => {
                    tracing::info!(
                        "EarFun: codec setting {name} written ({})",
                        if answered { "answered" } else { "no answer" }
                    );
                    return true;
                }
            }
        }
    }
}

/// Asks for the codec setting that brings `codec` ([`CodecSwitch::ask`])
fn ask(host: &BtHost, addr: [u8; 6], codec: CodecKind) -> Asked {
    let Some(wanted) = value_for(codec) else { return Asked::Nothing };
    let Some(mut link) = Link::open(host, addr) else { return Asked::Nothing };
    let Some(value) = link.read_codec() else { return Asked::Nothing };
    let name = |v| value_name(v).unwrap_or("not known");
    tracing::info!("EarFun: codec setting is {}", name(value));
    if value == wanted {
        return Asked::AlreadySet;
    }
    if link.write_codec(wanted) { Asked::Written(u32::from(value)) } else { Asked::Nothing }
}

/// Sets the value read before back ([`CodecSwitch::set_back`])
fn set_back(host: &BtHost, addr: [u8; 6], before: u32) -> bool {
    let Some(before) = u8::try_from(before).ok().filter(|&b| value_name(b).is_some()) else { return false };
    let Some(mut link) = Link::open(host, addr) else { return false };
    let Some(value) = link.read_codec() else { return false };
    if value == before {
        return false;
    }
    link.write_codec(before)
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
    fn codec_packets() {
        assert_eq!(packet(CODEC_READ, &[]), hex("FF 04 00 00 00 0A 03 2F"));
        assert_eq!(packet(CODEC_WRITE, &[LDAC]), hex("FF 04 00 01 00 0A 03 2E 08"));
        assert_eq!(packet(CODEC_WRITE, &[APTX_ADAPTIVE]), hex("FF 04 00 01 00 0A 03 2E 03"));
    }

    #[test]
    fn answers_with_or_without_the_top_bit() {
        // With the top bit and a status byte
        let p = one(&hex("FF 04 00 02 00 0A 83 2F 00 08"));
        assert_eq!(reply(&p, CODEC_READ), Some(Reply::Value(LDAC)));
        // Without the top bit; the first byte is passed over
        let p = one(&hex("FF 03 00 02 00 0A 03 2F 05 01"));
        assert_eq!(reply(&p, CODEC_READ), Some(Reply::Value(APTX)));
        // Longer than needed
        let p = one(&hex("FF 04 00 03 00 0A 83 2F 00 03 00"));
        assert_eq!(reply(&p, CODEC_READ), Some(Reply::Value(APTX_ADAPTIVE)));
        // A refusal, a status alone, an empty answer
        assert_eq!(reply(&one(&hex("FF 04 00 01 00 0A 83 2E 01")), CODEC_WRITE), Some(Reply::Refused(1)));
        assert_eq!(reply(&one(&hex("FF 04 00 01 00 0A 83 2E 00")), CODEC_WRITE), Some(Reply::Empty));
        assert_eq!(reply(&one(&hex("FF 04 00 00 00 0A 83 2F")), CODEC_READ), Some(Reply::Empty));
        // Another command, another vendor
        assert_eq!(reply(&one(&hex("FF 04 00 02 00 0A 83 26 00 01")), CODEC_READ), None);
        assert_eq!(reply(&one(&hex("FF 04 00 02 00 1D 83 2F 00 08")), CODEC_READ), None);
    }

    #[test]
    fn packets_in_pieces_together_and_among_noise() {
        let mut stream = hex("FF 04 00 02 00 0A 83 26 00 00");
        stream.extend(hex("FF 04 00 02 00 0A 83 2F 00 08"));
        let mut packets = Packets::default();
        let mut got = Vec::new();
        for piece in stream.chunks(3) {
            got.extend(packets.feed(piece));
        }
        assert_eq!(got.len(), 2);
        assert_eq!(reply(&got[1], CODEC_READ), Some(Reply::Value(LDAC)));
        // Bytes of another protocol, a stray FF, a flags byte not 00
        let mut noisy = hex("41 54 0D 0A FF FF 05 00 FF 04 02 00 00 0A");
        noisy.extend(hex("FF 04 00 02 00 0A 83 2F 00 01"));
        let got = Packets::default().feed(&noisy);
        assert_eq!(got.iter().filter_map(|p| reply(p, CODEC_READ)).collect::<Vec<_>>(), [Reply::Value(APTX)]);
        // Text that never makes a packet is not kept
        let mut p = Packets::default();
        assert!(p.feed(&[b'x'; 2000]).is_empty());
        assert!(p.buf.is_empty());
    }

    #[test]
    fn values_for_codecs() {
        assert_eq!(value_for(CodecKind::Ldac), Some(LDAC));
        assert_eq!(value_for(CodecKind::Aptx), Some(APTX));
        assert_eq!(value_for(CodecKind::AptxHd), Some(APTX));
        assert_eq!(value_for(CodecKind::AptxAdaptive), Some(APTX_ADAPTIVE));
        assert_eq!(value_for(CodecKind::Aac), None);
        for &k in SWITCH.codecs {
            assert!(value_for(k).is_some(), "{k:?}");
        }
        assert_eq!(value_name(APTX_LOSSLESS), Some("aptX Lossless"));
        assert_eq!(value_name(STABLE), Some("stable connection"));
        assert_eq!(value_name(0x02), None);
    }
}
