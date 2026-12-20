//! Nothing and CMF earbuds offer their hi-res codec, LDAC or LHDC V5 by the
//! model, only while their app's hi-res setting selects it; otherwise they
//! list AAC and SBC. The app sets it over the earbuds' own control service.
//! A profile that asks for one of those codecs sets it the same way
//! ([`super::CodecSwitch`]); earbuds that had another value get it back
//! when the codec did not come of it.
//!
//! The protocol as nada (chukfinley's, MIT) and nadamas (ezvk's, MIT)
//! describe it (THIRD_PARTY_LICENSES.md). A frame is `55 | control (2) |
//! command (2) | length (2) | sequence | payload | CRC (2)`, all little
//! endian. The CRC is CRC-16/MODBUS over everything before it and is there
//! when control bit 0x0020 is set; the host always sends control 0x0160.
//! The earbuds ignore setting writes for the rest of the connection once a
//! frame without the CRC came, so every frame sent carries it. A read
//! (0xCxxx) is answered, a write (0xFxxx) acknowledged, under the command
//! with bit 15 cleared. An acknowledgement means the write was received,
//! not applied.
//!
//! The setting holds 0 (standard codecs), 1 (LHDC) or 2 (LDAC). The earbuds
//! take any value, store it and then close the control channel, and may
//! restart: the codecs they list are fixed when A2DP is set up, so a new
//! connection is due. Which hi-res codec a model has is known for the model
//! codes the earbuds report (never their name); other models are asked
//! anyway, and set back when the codec does not appear. Their dual
//! connection switch is never written (the hint tells the user).
//!
//! Not tried with real earbuds yet: used only in developer mode
//! ([`super::Vendor::untested`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bt_host::BtHost;
use codec::CodecKind;

use super::channel::{Channel, Place, Received};
use super::{Asked, CodecSwitch};

/// The control service (RFCOMM)
pub const SERVICE: &str = "aeac4a03-dff5-498f-843a-34487cf133eb";
const PLACES: [Place; 1] = [Place::Service(SERVICE)];

/// What the generic codec switch calls ([`super::Vendor::switch`])
pub const SWITCH: CodecSwitch = CodecSwitch { codecs: &[CodecKind::Ldac, CodecKind::LhdcV5], ask, set_back };

const START: u8 = 0x55;
/// The control word the host sends: CRC present, a headset, status 0
const CONTROL: u16 = 0x0160;
const CONTROL_CRC: u16 = 0x0020;
/// The status in an answer: 0 = accepted
const CONTROL_STATUS: u16 = 0x001F;
/// Start, control, command, length, sequence
const HEADER: usize = 8;
/// Longest payload accepted (more: not a frame)
const MAX_PAYLOAD: usize = 1024;

const VERSION_READ: u16 = 0xC001;
/// The session start the app sends after the version read (no payload)
const ACTIVATE: u16 = 0xF001;
const MODEL_READ: u16 = 0xC01C;
const CODEC_READ: u16 = 0xC029;
const CODEC_WRITE: u16 = 0xF01C;

/// The hi-res codec setting's values
const STANDARD: u8 = 0x00;
const LHDC: u8 = 0x01;
const LDAC: u8 = 0x02;

/// How long an answer is waited for
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
/// From a write to the channel's close, after which the setting is read again
const WRITE_WAIT: Duration = Duration::from_secs(3);
/// Frames kept unread at most
const MAX_INBOX: usize = 32;

/// CRC-16/MODBUS: polynomial 0x8005 reflected (0xA001), initial 0xFFFF
fn crc16(bytes: &[u8]) -> u16 {
    let mut crc = 0xFFFFu16;
    for &b in bytes {
        crc ^= u16::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xA001 } else { crc >> 1 };
        }
    }
    crc
}

/// A frame the host sends, with the CRC
fn frame(command: u16, seq: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![START];
    out.extend(CONTROL.to_le_bytes());
    out.extend(command.to_le_bytes());
    out.extend((payload.len() as u16).to_le_bytes());
    out.push(seq);
    out.extend(payload);
    out.extend(crc16(&out).to_le_bytes());
    out
}

/// The sequence number after `seq`: 1 to 250, never 0
fn next_seq(seq: u8) -> u8 {
    if seq >= 250 { 1 } else { seq + 1 }
}

/// The command an answer or acknowledgement comes under
fn answer_to(command: u16) -> u16 {
    command & 0x7FFF
}

/// A frame received
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    control: u16,
    command: u16,
    seq: u8,
    payload: Vec<u8>,
}

impl Frame {
    fn status(&self) -> u16 {
        self.control & CONTROL_STATUS
    }
}

/// Cuts the bytes received into frames: one may come in pieces, one piece
/// may hold several. Bytes that start no valid frame are skipped.
#[derive(Default)]
struct Frames {
    buf: Vec<u8>,
}

impl Frames {
    fn feed(&mut self, data: &[u8]) -> Vec<Frame> {
        self.buf.extend_from_slice(data);
        let mut out = Vec::new();
        loop {
            let Some(start) = self.buf.iter().position(|&b| b == START) else {
                self.buf.clear();
                break;
            };
            self.buf.drain(..start);
            if self.buf.len() < HEADER {
                break;
            }
            let b = &self.buf;
            let control = u16::from_le_bytes([b[1], b[2]]);
            let command = u16::from_le_bytes([b[3], b[4]]);
            let length = usize::from(u16::from_le_bytes([b[5], b[6]]));
            if length > MAX_PAYLOAD {
                self.buf.drain(..1);
                continue;
            }
            let with_crc = control & CONTROL_CRC != 0;
            let total = HEADER + length + if with_crc { 2 } else { 0 };
            if b.len() < total {
                break;
            }
            if with_crc && crc16(&b[..total - 2]) != u16::from_le_bytes([b[total - 2], b[total - 1]]) {
                tracing::debug!("Nothing: a frame of {total} bytes has a wrong CRC");
                self.buf.drain(..1);
                continue;
            }
            out.push(Frame { control, command, seq: b[7], payload: b[HEADER..HEADER + length].to_vec() });
            self.buf.drain(..total);
        }
        out
    }
}

/// The model code: the first two payload bytes, little endian (`55 B1`:
/// B155)
fn model(payload: &[u8]) -> Option<u16> {
    match *payload {
        [a, b, ..] => Some(u16::from_le_bytes([a, b])),
        _ => None,
    }
}

/// The hi-res codecs of the models known, by the code they report; None
/// for the others
fn model_codecs(model: u16) -> Option<&'static [CodecKind]> {
    match model {
        // Ear (2)
        0xB155 => Some(&[CodecKind::LhdcV5]),
        // Ear (2024)
        0xB171 => Some(&[CodecKind::Ldac, CodecKind::LhdcV5]),
        // Ear (a), CMF Buds Pro 2, Headphone (1), Ear (3a)
        0xB162 | 0xB183 | 0xB172 | 0xB170 | 0xB190 => Some(&[CodecKind::Ldac]),
        // Ear (1), Ear (stick), CMF Buds Pro, CMF Buds, Ear (open)
        0xB181 | 0xB157 | 0xB163 | 0xB168 | 0xB174 => Some(&[]),
        _ => None,
    }
}

/// The setting's value that brings a codec
fn value_for(codec: CodecKind) -> Option<u8> {
    match codec {
        CodecKind::Ldac => Some(LDAC),
        CodecKind::LhdcV5 => Some(LHDC),
        _ => None,
    }
}

fn value_name(value: u8) -> &'static str {
    match value {
        STANDARD => "standard",
        LHDC => "LHDC",
        LDAC => "LDAC",
        _ => "not known",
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
    frames: Frames,
    /// Frames received and not taken yet
    inbox: VecDeque<Frame>,
    /// The sequence number of the last frame sent (1..=250)
    seq: u8,
}

impl<'a> Link<'a> {
    fn open(host: &'a BtHost, addr: [u8; 6]) -> Option<Link<'a>> {
        let channel = Channel::open(host, addr, "Nothing", &PLACES)?;
        Some(Link { channel, frames: Frames::default(), inbox: VecDeque::new(), seq: 0 })
    }

    fn next_seq(&mut self) -> u8 {
        self.seq = next_seq(self.seq);
        self.seq
    }

    /// Reads what comes until `deadline` once
    fn pump(&mut self, deadline: Instant) -> Result<(), Wait> {
        let data = match self.channel.receive(deadline) {
            Received::Data(d) => d,
            Received::Timeout => return Err(Wait::Timeout),
            Received::Closed => return Err(Wait::Closed),
        };
        for f in self.frames.feed(&data) {
            tracing::debug!("Nothing: received {:04X}, {} bytes", f.command, f.payload.len());
            if self.inbox.len() == MAX_INBOX {
                self.inbox.pop_front();
            }
            self.inbox.push_back(f);
        }
        Ok(())
    }

    /// Sends a command and waits for its answer or acknowledgement
    fn request(&mut self, command: u16, payload: &[u8]) -> Result<Frame, Wait> {
        let seq = self.next_seq();
        if !self.channel.send(frame(command, seq, payload)) {
            return Err(Wait::Closed);
        }
        let wanted = answer_to(command);
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        loop {
            if let Some(i) = self.inbox.iter().position(|f| f.command == wanted) {
                return Ok(self.inbox.remove(i).expect("found"));
            }
            self.pump(deadline)?;
        }
    }

    /// A read's payload; a refusal counts as no answer
    fn read(&mut self, command: u16) -> Result<Vec<u8>, Wait> {
        let f = self.request(command, &[])?;
        if f.status() != 0 {
            tracing::info!("Nothing: read {command:04X} refused (status {:02X})", f.status());
            return Err(Wait::Timeout);
        }
        Ok(f.payload)
    }

    /// Whether the channel closes before `deadline`
    fn closes(&mut self, deadline: Instant) -> bool {
        loop {
            match self.pump(deadline) {
                Ok(()) => {}
                Err(Wait::Closed) => return true,
                Err(Wait::Timeout) => return false,
            }
        }
    }

    fn read_codec(&mut self) -> Result<u8, Wait> {
        self.read(CODEC_READ)?.first().copied().ok_or(Wait::Timeout)
    }
}

/// Opens the channel, starts the session as the app does and reads the model
/// and the hi-res codec setting. None: no channel, or no setting reported.
fn connect<'a>(host: &'a BtHost, addr: [u8; 6]) -> Option<(Link<'a>, Option<u16>, u8)> {
    let mut link = Link::open(host, addr)?;
    let model = match link.read(VERSION_READ) {
        Ok(version) => {
            tracing::info!("Nothing: protocol version {:?}", String::from_utf8_lossy(&version[..version.len().min(8)]));
            if link.request(ACTIVATE, &[]) == Err(Wait::Closed) {
                return None;
            }
            match link.read(MODEL_READ) {
                Ok(p) => model(&p),
                Err(Wait::Closed) => return None,
                Err(Wait::Timeout) => None,
            }
        }
        Err(Wait::Closed) => return None,
        // Some earbuds may answer reads without the session start
        Err(Wait::Timeout) => {
            tracing::info!("Nothing: no answer to the protocol version read");
            None
        }
    };
    let value = match link.read_codec() {
        Ok(v) => v,
        Err(_) => {
            tracing::info!("Nothing: no hi-res codec setting reported");
            return None;
        }
    };
    match model {
        Some(m) => tracing::info!("Nothing: model {m:04X}, hi-res codec {} ({value})", value_name(value)),
        None => tracing::info!("Nothing: model not reported, hi-res codec {} ({value})", value_name(value)),
    }
    Some((link, model, value))
}

/// Writes the hi-res codec setting. True when the earbuds took it, also when
/// they close the channel for it.
fn write(link: &mut Link, value: u8) -> bool {
    match link.request(CODEC_WRITE, &[value]) {
        Ok(f) if f.status() != 0 => {
            tracing::info!(
                "Nothing: the earbuds refused hi-res codec {} (status {:02X})",
                value_name(value),
                f.status()
            );
            return false;
        }
        Ok(_) => {}
        Err(Wait::Closed) => {
            tracing::info!("Nothing: the control channel closed at the write");
            return true;
        }
        Err(Wait::Timeout) => tracing::info!("Nothing: the write was not acknowledged"),
    }
    if link.closes(Instant::now() + WRITE_WAIT) {
        tracing::info!("Nothing: hi-res codec set to {}, the earbuds closed the control channel", value_name(value));
        return true;
    }
    match link.read_codec() {
        Ok(v) if v != value => {
            tracing::warn!(
                "Nothing: the earbuds did not take hi-res codec {} (they report {})",
                value_name(value),
                value_name(v)
            );
            false
        }
        Ok(_) => {
            tracing::info!("Nothing: hi-res codec set to {}", value_name(value));
            true
        }
        // Not read back: a new connection tells
        Err(_) => true,
    }
}

/// Asks for the setting that brings `codec` ([`CodecSwitch::ask`])
fn ask(host: &BtHost, addr: [u8; 6], codec: CodecKind) -> Asked {
    let Some(wanted) = value_for(codec) else { return Asked::Nothing };
    let Some((mut link, model, value)) = connect(host, addr) else { return Asked::Nothing };
    if value == wanted {
        return Asked::AlreadySet;
    }
    if let Some(m) = model
        && let Some(codecs) = model_codecs(m)
        && !codecs.contains(&codec)
    {
        tracing::info!("Nothing: model {m:04X} has no {}, the setting stays as it is", codec.name());
        return Asked::Nothing;
    }
    if write(&mut link, wanted) { Asked::Written(u32::from(value)) } else { Asked::Nothing }
}

/// Sets the value read before back ([`CodecSwitch::set_back`])
fn set_back(host: &BtHost, addr: [u8; 6], before: u32) -> bool {
    let Ok(before) = u8::try_from(before) else { return false };
    let Some((mut link, _, value)) = connect(host, addr) else { return false };
    if value == before {
        return false;
    }
    write(&mut link, before)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        s.split_whitespace().map(|b| u8::from_str_radix(b, 16).unwrap()).collect()
    }

    fn one(bytes: &[u8]) -> Frame {
        let got = Frames::default().feed(bytes);
        assert_eq!(got.len(), 1, "{bytes:02X?}");
        got.into_iter().next().unwrap()
    }

    #[test]
    fn crc_is_modbus() {
        // The check value of CRC-16/MODBUS
        assert_eq!(crc16(b"123456789"), 0x4B37);
        // A firmware read as the official app sent it
        assert_eq!(frame(0xC042, 0x03, &[]), hex("55 60 01 42 C0 00 00 03 E0 D1"));
    }

    #[test]
    fn reads_and_writes() {
        assert_eq!(frame(VERSION_READ, 0x13, &[]), hex("55 60 01 01 C0 00 00 13 A4 D2"));
        assert_eq!(frame(MODEL_READ, 0x02, &[]), hex("55 60 01 1C C0 00 00 02 88 DC"));
        assert_eq!(frame(CODEC_READ, 0x04, &[]), hex("55 60 01 29 C0 00 00 04 84 DA"));
        assert_eq!(frame(CODEC_WRITE, 0x05, &[LDAC]), hex("55 60 01 1C F0 01 00 05 02 1E 6F"));
        assert_eq!(frame(CODEC_WRITE, 0x06, &[STANDARD]), hex("55 60 01 1C F0 01 00 06 00 9F 5E"));
        assert_eq!(frame(CODEC_WRITE, 0x07, &[LHDC]), hex("55 60 01 1C F0 01 00 07 01 5F 0E"));
        assert_eq!(answer_to(CODEC_READ), 0x4029);
        assert_eq!(answer_to(CODEC_WRITE), 0x701C);
    }

    #[test]
    fn answers() {
        // Noise control as an Ear (2) answered it
        let f = one(&hex("55 60 01 1E 40 06 00 0C 01 07 00 02 04 00 10 7A"));
        assert_eq!(f, Frame { control: 0x0160, command: 0x401E, seq: 0x0C, payload: hex("01 07 00 02 04 00") });
        assert_eq!(f.status(), 0);
        // A codec answer (LDAC) and a write's acknowledgement
        let mut codec = hex("55 60 01 29 40 01 00 04 02");
        codec.extend(crc16(&codec).to_le_bytes());
        assert_eq!(one(&codec).payload, [LDAC]);
        let mut ack = hex("55 60 01 1C 70 00 00 05");
        ack.extend(crc16(&ack).to_le_bytes());
        assert_eq!(one(&ack).command, answer_to(CODEC_WRITE));
        // A notification without a CRC (control 0x0100)
        let n = one(&hex("55 00 01 01 E0 03 00 09 02 64 03"));
        assert_eq!((n.command, n.payload.as_slice()), (0xE001, &[0x02, 0x64, 0x03][..]));
        // A refusal: the status bits
        let mut refused = hex("55 61 01 1C 70 00 00 05");
        refused.extend(crc16(&refused).to_le_bytes());
        assert_eq!(one(&refused).status(), 1);
    }

    #[test]
    fn frames_in_pieces_together_and_broken() {
        let reply = hex("55 60 01 1E 40 06 00 0C 01 07 00 02 04 00 10 7A");
        let mut stream = hex("00 03 01");
        stream.extend(&reply);
        stream.extend(frame(CODEC_WRITE, 5, &[LDAC]));
        let mut frames = Frames::default();
        let mut got = Vec::new();
        for piece in stream.chunks(3) {
            got.extend(frames.feed(piece));
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].command, CODEC_WRITE);
        assert_eq!(Frames::default().feed(&stream).len(), 2);
        // A wrong CRC: dropped, the next frame still found
        let mut bad = reply.clone();
        *bad.last_mut().unwrap() ^= 1;
        bad.extend(&reply);
        assert_eq!(Frames::default().feed(&bad), [one(&reply)]);
        // A length beyond any frame
        assert!(Frames::default().feed(&hex("55 60 01 29 40 FF FF 01 02")).is_empty());
    }

    #[test]
    fn sequence_numbers_skip_zero() {
        assert_eq!(next_seq(0), 1);
        assert_eq!(next_seq(249), 250);
        assert_eq!(next_seq(250), 1);
        assert_eq!(next_seq(255), 1);
    }

    #[test]
    fn models_and_their_codecs() {
        assert_eq!(model(&hex("55 B1")), Some(0xB155));
        assert_eq!(model(&hex("90 B1 00")), Some(0xB190));
        assert_eq!(model(&hex("55")), None);
        assert_eq!(model_codecs(0xB155), Some(&[CodecKind::LhdcV5][..]));
        assert!(model_codecs(0xB171).unwrap().contains(&CodecKind::Ldac));
        assert!(model_codecs(0xB171).unwrap().contains(&CodecKind::LhdcV5));
        assert_eq!(model_codecs(0xB190), Some(&[CodecKind::Ldac][..]));
        assert_eq!(model_codecs(0xB181), Some(&[][..]));
        // A model not known: asked anyway
        assert_eq!(model_codecs(0xB199), None);
        assert_eq!(value_for(CodecKind::Ldac), Some(LDAC));
        assert_eq!(value_for(CodecKind::LhdcV5), Some(LHDC));
        assert_eq!(value_for(CodecKind::Aac), None);
    }
}
