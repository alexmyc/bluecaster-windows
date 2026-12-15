//! Sony headphones list LDAC only while their connection mode gives priority
//! to sound quality; the other modes (stable connection, low latency) leave
//! them with AAC and SBC. Sony's app sets that mode over the headphones' own
//! control service. A profile that asks for LDAC of such headphones sets it
//! the same way ([`super::CodecSwitch`]); headphones that had another mode get
//! it back when no LDAC came of it.
//!
//! The protocol as SonyHeadphonesClient (mos9527's, MIT, THIRD_PARTY_LICENSES.md)
//! documents it. A frame is `3E | type | sequence | length (4 bytes, big
//! endian) | payload | checksum | 3C`. Between the markers, 3C, 3D and 3E go
//! out as 3D followed by the byte AND EF; the checksum is the 8-bit sum of
//! the bytes from the type to the end of the payload, before escaping. Each
//! command frame is answered by an ACK frame (type 01, no payload, the other
//! sequence bit), and a side sends its next command only once the last one
//! was acknowledged. A payload starts with a command id and a sub-type.
//!
//! Two generations, the first (WH-1000XM4 and older) and the second (XM5 and
//! newer), are told apart by the length of the answer to the protocol
//! request, never by the model. Which connection mode setting the headphones
//! have comes from the functions they list. A change of the mode may make
//! them ask, with an alert, before they drop the link for it: only that
//! question is answered. Their multipoint switch is never written: which of
//! their general settings it is cannot be told reliably (the hint tells the
//! user instead).
//!
//! Not tried with real headphones yet: used only in developer mode
//! ([`super::Vendor::untested`]).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use bt_host::BtHost;
use codec::CodecKind;

use super::channel::{Channel, Place, Received};
use super::{Asked, CodecSwitch};

/// The control service of the second generation, tried first
pub const SERVICE_V2: &str = "956c7b26-d49a-4ba8-b03f-b17d393cb6e2";
/// The control service of the first generation
pub const SERVICE_V1: &str = "96cc203e-5068-46ad-b32d-e316f5e069ba";
const PLACES: [Place; 2] = [Place::Service(SERVICE_V2), Place::Service(SERVICE_V1)];

/// What the generic codec switch calls ([`super::Vendor::switch`])
pub const SWITCH: CodecSwitch = CodecSwitch { codecs: &[CodecKind::Ldac], ask, set_back };

const START: u8 = 0x3E;
const END: u8 = 0x3C;
const ESCAPE: u8 = 0x3D;
const TYPE_ACK: u8 = 0x01;
/// Commands of the first table, the only ones sent
const TYPE_COMMAND: u8 = 0x0C;
/// Commands of the second table: acknowledged, not read
const TYPE_COMMAND_2: u8 = 0x0E;

const PROTOCOL_INFO: [u8; 2] = [0x00, 0x00];
const PROTOCOL_INFO_ANSWER: u8 = 0x01;
const FUNCTIONS: [u8; 2] = [0x06, 0x00];
const FUNCTIONS_ANSWER: u8 = 0x07;
const ALERTS_ON: u8 = 0x94;
const ALERT_ANSWER: u8 = 0x98;
const ALERT: u8 = 0x99;
const MODE_STATUS: u8 = 0xE2;
const MODE_STATUS_ANSWER: u8 = 0xE3;
const MODE_READ: u8 = 0xE6;
const MODE_ANSWER: u8 = 0xE7;
const MODE_WRITE: u8 = 0xE8;
const MODE_NOTIFY: u8 = 0xE9;

/// Functions listed for the connection mode setting
const FN_MODE: u8 = 0xE1;
/// ... the second generation's with the LDAC status
const FN_MODE_LDAC: u8 = 0xE3;
/// ... the second generation's with classic and LE Audio
const FN_MODE_LE: u8 = 0xE7;
/// The second generation's alerts
const FN_ALERTS: u8 = 0x90;

/// The connection mode with LDAC
const SOUND_QUALITY: u8 = 0x00;

/// How long an ACK is waited for, and how often a frame is sent again
const ACK_TIMEOUT: Duration = Duration::from_millis(1000);
const RESENDS: usize = 2;
/// How long an answer is waited for
const ANSWER_TIMEOUT: Duration = Duration::from_millis(1500);
/// The protocol request, sent again when not answered: headphones may
/// ignore the first
const INIT_TRIES: usize = 3;
/// Headphones may refuse frames sent right after the channel opens
const AFTER_OPEN: Duration = Duration::from_millis(500);
/// From a mode write to its notification or alert
const WRITE_WAIT: Duration = Duration::from_secs(3);
/// Longest frame accepted, escaped (more: not a frame)
const MAX_FRAME: usize = 4200;
/// Notifications kept unread at most
const MAX_INBOX: usize = 32;

fn checksum(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0u8, |sum, &b| sum.wrapping_add(b))
}

/// A frame on the wire
fn frame(kind: u8, seq: u8, payload: &[u8]) -> Vec<u8> {
    let mut body = vec![kind, seq];
    body.extend((payload.len() as u32).to_be_bytes());
    body.extend(payload);
    body.push(checksum(&body));
    let mut out = vec![START];
    for b in body {
        if matches!(b, END | ESCAPE | START) {
            out.extend([ESCAPE, b & 0xEF]);
        } else {
            out.push(b);
        }
    }
    out.push(END);
    out
}

/// A frame received
#[derive(Debug, Clone, PartialEq, Eq)]
struct Frame {
    kind: u8,
    seq: u8,
    payload: Vec<u8>,
}

/// What was between a start and an end marker, when it is a whole frame
/// with a valid length and checksum
fn unframe(escaped: &[u8]) -> Option<Frame> {
    let mut body = Vec::with_capacity(escaped.len());
    let mut bytes = escaped.iter();
    while let Some(&b) = bytes.next() {
        if b == ESCAPE {
            let next = *bytes.next()?;
            if !matches!(next, 0x2C..=0x2E) {
                return None;
            }
            body.push(next | 0x10);
        } else {
            body.push(b);
        }
    }
    let (&sum, body) = body.split_last()?;
    let [kind, seq, l0, l1, l2, l3, payload @ ..] = body else { return None };
    let length = u32::from_be_bytes([*l0, *l1, *l2, *l3]) as usize;
    (payload.len() == length && checksum(body) == sum).then(|| Frame {
        kind: *kind,
        seq: *seq,
        payload: payload.to_vec(),
    })
}

/// Cuts the bytes received into frames: one may come in pieces, one piece
/// may hold several
#[derive(Default)]
struct Frames {
    buf: Vec<u8>,
    inside: bool,
}

impl Frames {
    fn feed(&mut self, data: &[u8]) -> Vec<Frame> {
        let mut out = Vec::new();
        for &b in data {
            match b {
                // A start in a frame: the one before was cut off
                START => {
                    self.buf.clear();
                    self.inside = true;
                }
                END if self.inside => {
                    self.inside = false;
                    match unframe(&self.buf) {
                        Some(f) => out.push(f),
                        None => tracing::debug!("Sony: a frame of {} bytes is not valid", self.buf.len()),
                    }
                    self.buf.clear();
                }
                _ if self.inside => {
                    self.buf.push(b);
                    if self.buf.len() > MAX_FRAME {
                        self.inside = false;
                        self.buf.clear();
                    }
                }
                _ => {}
            }
        }
        out
    }
}

/// The host's side of the sequence bits
#[derive(Debug, Default)]
struct Sequence {
    /// The bit of the next command sent (and of the one in flight)
    next: u8,
    /// The last command frame received, to tell a repeat (its ACK was lost)
    last_in: Option<Frame>,
}

impl Sequence {
    fn command(&self, payload: &[u8]) -> Vec<u8> {
        frame(TYPE_COMMAND, self.next, payload)
    }

    /// An ACK received: whether it is the one for the command in flight.
    /// The next command takes its bit; one with the bit in flight is stale.
    fn acked(&mut self, seq: u8) -> bool {
        if seq > 1 || seq == self.next {
            return false;
        }
        self.next = seq;
        true
    }

    /// A command frame received: the ACK it takes, and whether it is new
    /// (not the last one again)
    fn received(&mut self, f: &Frame) -> (Vec<u8>, bool) {
        let ack = frame(TYPE_ACK, 1 - (f.seq & 1), &[]);
        let new = self.last_in.as_ref() != Some(f);
        self.last_in = Some(f.clone());
        (ack, new)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generation {
    V1,
    V2,
}

/// The answer to the protocol request
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Protocol {
    generation: Generation,
    version: u32,
}

/// `01 00 VV VV` (first generation) or `01 00 VV VV VV VV T1 T2` (second)
fn protocol(payload: &[u8]) -> Option<Protocol> {
    match *payload {
        [PROTOCOL_INFO_ANSWER, 0x00, a, b] => {
            Some(Protocol { generation: Generation::V1, version: u32::from(u16::from_be_bytes([a, b])) })
        }
        [PROTOCOL_INFO_ANSWER, 0x00, a, b, c, d, _, _] => {
            Some(Protocol { generation: Generation::V2, version: u32::from_be_bytes([a, b, c, d]) })
        }
        _ => None,
    }
}

/// The functions listed: `07 00 count list`, a list element of one byte
/// (first generation) or two (id, priority)
fn functions(generation: Generation, payload: &[u8]) -> Option<Vec<u8>> {
    let [FUNCTIONS_ANSWER, 0x00, count, list @ ..] = payload else { return None };
    let size = if generation == Generation::V1 { 1 } else { 2 };
    let list = list.get(..usize::from(*count) * size)?;
    Some(list.chunks(size).map(|c| c[0]).collect())
}

/// The connection mode setting the headphones have
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeSetting {
    V1,
    /// Its sub-type
    V2(u8),
}

/// A connection mode read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mode {
    value: u8,
    /// The byte after it in the LE Audio variant, written back as it was
    extra: Option<u8>,
}

/// From the functions listed, the newest variant first
fn mode_setting(generation: Generation, functions: &[u8]) -> Option<ModeSetting> {
    let has = |f| functions.contains(&f);
    match generation {
        Generation::V1 => has(FN_MODE).then_some(ModeSetting::V1),
        Generation::V2 if has(FN_MODE_LE) => Some(ModeSetting::V2(0x05)),
        Generation::V2 if has(FN_MODE_LDAC) => Some(ModeSetting::V2(0x02)),
        Generation::V2 => has(FN_MODE).then_some(ModeSetting::V2(0x00)),
    }
}

impl ModeSetting {
    fn sub_type(self) -> u8 {
        match self {
            ModeSetting::V1 => 0x01,
            ModeSetting::V2(t) => t,
        }
    }

    fn read(self) -> [u8; 2] {
        [MODE_READ, self.sub_type()]
    }

    /// Its value in an answer (`command` E7) or a notification (E9)
    fn parse(self, command: u8, payload: &[u8]) -> Option<Mode> {
        match (self, payload) {
            (ModeSetting::V1, &[c, 0x01, 0x00, value]) if c == command => Some(Mode { value, extra: None }),
            (ModeSetting::V2(0x05), &[c, 0x05, value, ref rest @ ..]) if c == command => {
                Some(Mode { value, extra: rest.first().copied() })
            }
            (ModeSetting::V2(t), &[c, s, value, ..]) if c == command && s == t => Some(Mode { value, extra: None }),
            _ => None,
        }
    }

    /// The write; none for the LE Audio variant when its second byte was
    /// not read (its meaning is not known: it is only written back)
    fn write(self, mode: Mode) -> Option<Vec<u8>> {
        match self {
            ModeSetting::V1 => Some(vec![MODE_WRITE, 0x01, 0x00, mode.value]),
            ModeSetting::V2(0x05) => mode.extra.map(|x| vec![MODE_WRITE, 0x05, mode.value, x]),
            ModeSetting::V2(t) => Some(vec![MODE_WRITE, t, mode.value]),
        }
    }

    /// The second generation's question whether the setting can be changed now
    fn status(self) -> Option<[u8; 2]> {
        match self {
            ModeSetting::V1 => None,
            ModeSetting::V2(t) => Some([MODE_STATUS, t]),
        }
    }
}

/// `E3 TT SS ..`: whether the setting can be changed now (SS 00), not
/// while LE Audio is connected, say
fn changeable(payload: &[u8]) -> Option<bool> {
    match *payload {
        [MODE_STATUS_ANSWER, _, state, ..] => Some(state == 0x00),
        _ => None,
    }
}

fn mode_name(value: u8) -> &'static str {
    match value {
        0x00 => "sound quality",
        0x01 => "stable connection",
        0x02 => "low latency",
        _ => "not known",
    }
}

/// The sub-type of the alert messages
fn alert_type(generation: Generation) -> u8 {
    if generation == Generation::V1 { 0x01 } else { 0x00 }
}

/// Alerts turned on, so the headphones can ask before they drop the link
fn alerts_on(generation: Generation) -> [u8; 3] {
    [ALERTS_ON, alert_type(generation), 0x00]
}

/// An alert the headphones raised: `99 TT MM AA`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Alert {
    message: u8,
    /// 0: information only, 1: yes or no, 2: to be confirmed
    action: u8,
}

fn alert(generation: Generation, payload: &[u8]) -> Option<Alert> {
    match *payload {
        [ALERT, t, message, action] if t == alert_type(generation) => Some(Alert { message, action }),
        _ => None,
    }
}

/// The answer to an alert just raised, when it asks to confirm a change of
/// the connection mode: yes. The headphones then drop the link. None for
/// every other alert, which stays unanswered (a yes to another one may
/// restart them for something else).
fn answer(generation: Generation, a: Alert) -> Option<[u8; 4]> {
    let mode_change = match generation {
        Generation::V1 => a.message == 0x01,
        Generation::V2 => matches!(a.message, 0x00 | 0x74..=0x77),
    };
    (mode_change && matches!(a.action, 0x01 | 0x02)).then(|| [ALERT_ANSWER, alert_type(generation), a.message, 0x01])
}

/// Why a wait ended
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wait {
    Timeout,
    /// The channel closed: the headphones went away, or restart
    Closed,
}

/// The control channel to the headphones; closed when dropped
struct Link<'a> {
    channel: Channel<'a>,
    frames: Frames,
    seq: Sequence,
    /// Payloads of commands received and not taken yet
    inbox: VecDeque<Vec<u8>>,
    /// ACKs received, by their bit
    acks: VecDeque<u8>,
}

impl<'a> Link<'a> {
    fn open(host: &'a BtHost, addr: [u8; 6]) -> Option<Link<'a>> {
        let channel = Channel::open(host, addr, "Sony", &PLACES)?;
        std::thread::sleep(AFTER_OPEN);
        Some(Link {
            channel,
            frames: Frames::default(),
            seq: Sequence::default(),
            inbox: VecDeque::new(),
            acks: VecDeque::new(),
        })
    }

    /// Reads what comes until `deadline` once: commands acknowledged and
    /// kept, ACKs noted
    fn pump(&mut self, deadline: Instant) -> Result<(), Wait> {
        let data = match self.channel.receive(deadline) {
            Received::Data(d) => d,
            Received::Timeout => return Err(Wait::Timeout),
            Received::Closed => return Err(Wait::Closed),
        };
        for f in self.frames.feed(&data) {
            match f.kind {
                TYPE_ACK => self.acks.push_back(f.seq),
                TYPE_COMMAND | TYPE_COMMAND_2 => {
                    let (ack, new) = self.seq.received(&f);
                    if !self.channel.send(ack) {
                        return Err(Wait::Closed);
                    }
                    if new && f.kind == TYPE_COMMAND && !f.payload.is_empty() {
                        tracing::debug!("Sony: received {:02X?}", &f.payload[..f.payload.len().min(4)]);
                        if self.inbox.len() == MAX_INBOX {
                            self.inbox.pop_front();
                        }
                        self.inbox.push_back(f.payload);
                    }
                }
                kind => tracing::debug!("Sony: frame of type {kind:02X} ignored"),
            }
        }
        Ok(())
    }

    /// Sends a command and waits for its ACK; the same frame again when
    /// none comes
    fn send(&mut self, payload: &[u8]) -> Result<(), Wait> {
        let bytes = self.seq.command(payload);
        for _ in 0..=RESENDS {
            if !self.channel.send(bytes.clone()) {
                return Err(Wait::Closed);
            }
            let deadline = Instant::now() + ACK_TIMEOUT;
            loop {
                while let Some(seq) = self.acks.pop_front() {
                    if self.seq.acked(seq) {
                        return Ok(());
                    }
                }
                match self.pump(deadline) {
                    Ok(()) => {}
                    Err(Wait::Timeout) => break,
                    Err(Wait::Closed) => return Err(Wait::Closed),
                }
            }
        }
        tracing::info!("Sony: no ACK for command {:02X}", payload[0]);
        Err(Wait::Timeout)
    }

    /// The first command received until `deadline` that `wanted` accepts
    fn wait_for(&mut self, wanted: impl Fn(&[u8]) -> bool, deadline: Instant) -> Result<Vec<u8>, Wait> {
        loop {
            if let Some(i) = self.inbox.iter().position(|p| wanted(p)) {
                return Ok(self.inbox.remove(i).unwrap_or_default());
            }
            self.pump(deadline)?;
        }
    }

    /// Sends a command and waits for the answer `answer` of its sub-type
    fn request(&mut self, payload: &[u8], answer: u8) -> Result<Vec<u8>, Wait> {
        self.send(payload)?;
        let sub_type = payload[1];
        self.wait_for(|p| p.len() >= 2 && p[0] == answer && p[1] == sub_type, Instant::now() + ANSWER_TIMEOUT)
    }

    fn read_mode(&mut self, setting: ModeSetting) -> Result<Mode, Wait> {
        let answer = self.request(&setting.read(), MODE_ANSWER)?;
        setting.parse(MODE_ANSWER, &answer).ok_or(Wait::Timeout)
    }
}

/// What the headphones are, from the handshake
struct Headphones {
    generation: Generation,
    setting: Option<ModeSetting>,
    alerts: bool,
}

/// The protocol request (sent again when not answered) and the functions
/// listed. None: not answered, or the channel closed.
fn handshake(link: &mut Link) -> Option<Headphones> {
    let mut info = None;
    for _ in 0..INIT_TRIES {
        match link.request(&PROTOCOL_INFO, PROTOCOL_INFO_ANSWER) {
            Ok(p) => {
                info = Some(p);
                break;
            }
            Err(Wait::Timeout) => {}
            Err(Wait::Closed) => return None,
        }
    }
    let Some(info) = info else {
        tracing::info!("Sony: no answer to the protocol request");
        return None;
    };
    let Some(p) = protocol(&info) else {
        tracing::info!("Sony: a protocol answer of {} bytes, not one known", info.len());
        return None;
    };
    let list = match link.request(&FUNCTIONS, FUNCTIONS_ANSWER) {
        Ok(list) => list,
        Err(_) => {
            tracing::info!("Sony: no list of functions");
            return None;
        }
    };
    let Some(functions) = functions(p.generation, &list) else {
        tracing::info!("Sony: the list of functions is cut short");
        return None;
    };
    let setting = mode_setting(p.generation, &functions);
    tracing::info!(
        "Sony: protocol {:?} {:#X}, {} functions, connection mode setting {setting:?}",
        p.generation,
        p.version,
        functions.len()
    );
    Some(Headphones {
        generation: p.generation,
        setting,
        alerts: p.generation == Generation::V1 || functions.contains(&FN_ALERTS),
    })
}

/// Writes the connection mode. True when the headphones took it, also when
/// they end the link for it.
fn write_mode(link: &mut Link, h: &Headphones, setting: ModeSetting, mode: Mode) -> bool {
    let Some(write) = setting.write(mode) else {
        tracing::info!("Sony: this connection mode setting is not written (its layout is not known well enough)");
        return false;
    };
    // So that they can ask before they drop the link
    if h.alerts && link.send(&alerts_on(h.generation)) == Err(Wait::Closed) {
        return false;
    }
    match link.send(&write) {
        Ok(()) | Err(Wait::Timeout) => {}
        Err(Wait::Closed) => {
            tracing::info!("Sony: the control channel closed at the write");
            return true;
        }
    }
    let deadline = Instant::now() + WRITE_WAIT;
    let generation = h.generation;
    loop {
        let got =
            link.wait_for(|p| setting.parse(MODE_NOTIFY, p).is_some() || alert(generation, p).is_some(), deadline);
        match got {
            Ok(p) => {
                if let Some(a) = alert(generation, &p) {
                    let Some(yes) = answer(generation, a) else {
                        tracing::info!("Sony: alert {:02X} (action {}) left unanswered", a.message, a.action);
                        continue;
                    };
                    tracing::info!("Sony: the headphones ask to confirm the change (alert {:02X}): yes", a.message);
                    if link.send(&yes) == Ok(()) {
                        // They drop the link for it, or notify the new mode
                        let _ = link.wait_for(|p| setting.parse(MODE_NOTIFY, p).is_some(), Instant::now() + WRITE_WAIT);
                    }
                    return true;
                }
                if let Some(m) = setting.parse(MODE_NOTIFY, &p) {
                    if m.value == mode.value {
                        tracing::info!("Sony: connection mode set to {}", mode_name(mode.value));
                        return true;
                    }
                    tracing::info!("Sony: they notify connection mode {}", mode_name(m.value));
                }
            }
            Err(Wait::Closed) => {
                tracing::info!("Sony: the control channel closed after the write");
                return true;
            }
            Err(Wait::Timeout) => break,
        }
    }
    match link.read_mode(setting) {
        Ok(m) if m.value != mode.value => {
            tracing::warn!(
                "Sony: the headphones did not take {} (they report {})",
                mode_name(mode.value),
                mode_name(m.value)
            );
            false
        }
        Ok(_) => {
            tracing::info!("Sony: connection mode set to {}", mode_name(mode.value));
            true
        }
        // Not read back: a new connection tells
        Err(_) => true,
    }
}

/// Opens the channel and learns the setting, the mode read
fn connect<'a>(host: &'a BtHost, addr: [u8; 6]) -> Option<(Link<'a>, Headphones, ModeSetting, Mode)> {
    let mut link = Link::open(host, addr)?;
    let h = handshake(&mut link)?;
    let Some(setting) = h.setting else {
        tracing::info!("Sony: these headphones list no connection mode setting");
        return None;
    };
    let mode = match link.read_mode(setting) {
        Ok(m) => m,
        Err(_) => {
            tracing::info!("Sony: the connection mode is not reported");
            return None;
        }
    };
    tracing::info!("Sony: connection mode is {} ({})", mode_name(mode.value), mode.value);
    Some((link, h, setting, mode))
}

/// Asks for the connection mode with LDAC ([`CodecSwitch::ask`])
fn ask(host: &BtHost, addr: [u8; 6], codec: CodecKind) -> Asked {
    if codec != CodecKind::Ldac {
        return Asked::Nothing;
    }
    let Some((mut link, h, setting, mode)) = connect(host, addr) else { return Asked::Nothing };
    if mode.value == SOUND_QUALITY {
        return Asked::AlreadySet;
    }
    if let Some(status) = setting.status() {
        match link.request(&status, MODE_STATUS_ANSWER).map(|p| changeable(&p)) {
            Ok(Some(false)) => {
                tracing::info!("Sony: the connection mode cannot be changed now");
                return Asked::Nothing;
            }
            Err(Wait::Closed) => return Asked::Nothing,
            _ => {}
        }
    }
    if write_mode(&mut link, &h, setting, Mode { value: SOUND_QUALITY, extra: mode.extra }) {
        Asked::Written(u32::from(mode.value))
    } else {
        Asked::Nothing
    }
}

/// Sets the mode read before back ([`CodecSwitch::set_back`])
fn set_back(host: &BtHost, addr: [u8; 6], before: u32) -> bool {
    let Ok(before) = u8::try_from(before) else { return false };
    let Some((mut link, h, setting, mode)) = connect(host, addr) else { return false };
    if mode.value == before {
        return false;
    }
    write_mode(&mut link, &h, setting, Mode { value: before, extra: mode.extra })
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
    fn handshake_frames() {
        assert_eq!(frame(TYPE_COMMAND, 0, &PROTOCOL_INFO), hex("3E 0C 00 00 00 00 02 00 00 0E 3C"));
        assert_eq!(frame(TYPE_COMMAND, 1, &FUNCTIONS), hex("3E 0C 01 00 00 00 02 06 00 15 3C"));
        assert_eq!(frame(TYPE_COMMAND_2, 0, &FUNCTIONS), hex("3E 0E 00 00 00 00 02 06 00 16 3C"));
        assert_eq!(frame(TYPE_COMMAND, 1, &alerts_on(Generation::V2)), hex("3E 0C 01 00 00 00 03 94 00 00 A4 3C"));
        assert_eq!(frame(TYPE_COMMAND, 1, &alerts_on(Generation::V1)), hex("3E 0C 01 00 00 00 03 94 01 00 A5 3C"));
        assert_eq!(frame(TYPE_ACK, 1, &[]), hex("3E 01 01 00 00 00 00 02 3C"));
        assert_eq!(frame(TYPE_ACK, 0, &[]), hex("3E 01 00 00 00 00 00 01 3C"));
    }

    #[test]
    fn protocol_answers() {
        let v2 = one(&hex("3E 0C 00 00 00 00 08 01 00 03 00 00 00 00 00 18 3C"));
        assert_eq!(protocol(&v2.payload), Some(Protocol { generation: Generation::V2, version: 0x0300_0000 }));
        let v1 = one(&hex("3E 0C 00 00 00 00 04 01 00 40 10 61 3C"));
        assert_eq!(protocol(&v1.payload), Some(Protocol { generation: Generation::V1, version: 0x4010 }));
        assert_eq!(protocol(&[0x01, 0x00, 0x40]), None);
    }

    #[test]
    fn connection_mode_frames() {
        let v2 = ModeSetting::V2(0x02);
        assert_eq!(frame(TYPE_COMMAND, 0, &v2.read()), hex("3E 0C 00 00 00 00 02 E6 02 F6 3C"));
        let answer = one(&hex("3E 0C 00 00 00 00 03 E7 02 00 F8 3C"));
        assert_eq!(v2.parse(MODE_ANSWER, &answer.payload), Some(Mode { value: 0, extra: None }));
        let write = |value| v2.write(Mode { value, extra: None }).unwrap();
        assert_eq!(frame(TYPE_COMMAND, 1, &write(1)), hex("3E 0C 01 00 00 00 03 E8 02 01 FB 3C"));
        assert_eq!(frame(TYPE_COMMAND, 1, &write(0)), hex("3E 0C 01 00 00 00 03 E8 02 00 FA 3C"));
        let notify = one(&hex("3E 0C 01 00 00 00 03 E9 02 00 FB 3C"));
        assert_eq!(v2.parse(MODE_NOTIFY, &notify.payload), Some(Mode { value: 0, extra: None }));
        // An answer is not a notification, nor another sub-type's
        assert_eq!(v2.parse(MODE_NOTIFY, &answer.payload), None);
        assert_eq!(ModeSetting::V2(0x00).parse(MODE_ANSWER, &answer.payload), None);

        let v1 = ModeSetting::V1;
        assert_eq!(frame(TYPE_COMMAND, 0, &v1.read()), hex("3E 0C 00 00 00 00 02 E6 01 F5 3C"));
        let w = v1.write(Mode { value: 0, extra: None }).unwrap();
        assert_eq!(frame(TYPE_COMMAND, 1, &w), hex("3E 0C 01 00 00 00 04 E8 01 00 00 FA 3C"));
        assert_eq!(v1.parse(MODE_ANSWER, &[0xE7, 0x01, 0x00, 0x01]), Some(Mode { value: 1, extra: None }));
        assert!(v1.status().is_none());
    }

    #[test]
    fn le_audio_variant_writes_back_its_second_byte_only() {
        let le = ModeSetting::V2(0x05);
        let read = le.parse(MODE_ANSWER, &[0xE7, 0x05, 0x01, 0x00]).unwrap();
        assert_eq!(read, Mode { value: 1, extra: Some(0) });
        assert_eq!(le.write(Mode { value: 0, ..read }), Some(vec![0xE8, 0x05, 0x00, 0x00]));
        // Not read: not written, rather than a guess
        let short = le.parse(MODE_ANSWER, &[0xE7, 0x05, 0x01]).unwrap();
        assert_eq!(le.write(Mode { value: 0, ..short }), None);
    }

    #[test]
    fn escaped_bytes() {
        // L 80 %, R 60 %: 60 is the end marker, escaped; the checksum is
        // over the byte itself
        let f = one(&hex("3E 0C 00 00 00 00 06 23 01 50 00 3D 2C 00 C2 3C"));
        assert_eq!(f, Frame { kind: TYPE_COMMAND, seq: 0, payload: hex("23 01 50 00 3C 00") });
        assert_eq!(frame(TYPE_COMMAND, 0, &f.payload), hex("3E 0C 00 00 00 00 06 23 01 50 00 3D 2C 00 C2 3C"));
        let level_60 = hex("3E 0C 00 00 00 00 07 68 17 01 01 01 00 3D 2C D1 3C");
        assert_eq!(frame(TYPE_COMMAND, 0, &hex("68 17 01 01 01 00 3C")), level_60);
        assert_eq!(one(&level_60).payload, hex("68 17 01 01 01 00 3C"));
        // Every escaped value, both ways
        let all = [START, ESCAPE, END, 0x2C];
        let f = frame(TYPE_COMMAND, 1, &all);
        assert_eq!(&f[7..13], &[ESCAPE, 0x2E, ESCAPE, 0x2D, ESCAPE, 0x2C]);
        assert_eq!(one(&f).payload, all);
    }

    #[test]
    fn broken_frames_are_dropped() {
        // An escape of a byte that is never escaped
        assert!(Frames::default().feed(&hex("3E 0C 00 00 00 00 01 3D 11 1E 3C")).is_empty());
        // A wrong checksum, a wrong length
        assert!(Frames::default().feed(&hex("3E 0C 00 00 00 00 02 00 00 0F 3C")).is_empty());
        assert!(Frames::default().feed(&hex("3E 0C 00 00 00 00 03 00 00 0F 3C")).is_empty());
        // A frame cut off by the next one's start: the next one counts
        let mut stream = hex("3E 0C 00 00");
        stream.extend(hex("3E 01 00 00 00 00 00 01 3C"));
        assert_eq!(Frames::default().feed(&stream), [Frame { kind: TYPE_ACK, seq: 0, payload: vec![] }]);
    }

    #[test]
    fn frames_in_pieces_and_together() {
        let mut stream = hex("3E 01 01 00 00 00 00 02 3C");
        stream.extend(hex("3E 0C 00 00 00 00 08 01 00 03 00 00 00 00 00 18 3C"));
        let mut frames = Frames::default();
        let mut got = Vec::new();
        for piece in stream.chunks(5) {
            got.extend(frames.feed(piece));
        }
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].kind, TYPE_ACK);
        assert_eq!(got[1].payload[0], PROTOCOL_INFO_ANSWER);
        assert_eq!(Frames::default().feed(&stream).len(), 2);
    }

    #[test]
    fn sequence_bits() {
        let mut s = Sequence::default();
        assert_eq!(s.command(&PROTOCOL_INFO)[2], 0);
        // A stale ACK (the bit in flight) and a stray value do not count
        assert!(!s.acked(0));
        assert!(!s.acked(7));
        assert!(s.acked(1));
        assert_eq!(s.command(&FUNCTIONS), hex("3E 0C 01 00 00 00 02 06 00 15 3C"));
        assert!(!s.acked(1));
        assert!(s.acked(0));
        // A command received takes the other bit; the same frame again is
        // acknowledged again but not new
        let f = Frame { kind: TYPE_COMMAND, seq: 0, payload: hex("01 00 40 10") };
        assert_eq!(s.received(&f), (hex("3E 01 01 00 00 00 00 02 3C"), true));
        assert_eq!(s.received(&f), (hex("3E 01 01 00 00 00 00 02 3C"), false));
        let g = Frame { seq: 1, ..f };
        assert_eq!(s.received(&g), (hex("3E 01 00 00 00 00 00 01 3C"), true));
        // Receiving does not move the host's own bit
        assert_eq!(s.next, 0);
    }

    #[test]
    fn functions_and_the_setting_they_give() {
        assert_eq!(functions(Generation::V1, &hex("07 00 03 11 E1 E2")), Some(hex("11 E1 E2")));
        assert_eq!(functions(Generation::V2, &hex("07 00 02 E3 00 90 01")), Some(hex("E3 90")));
        assert_eq!(functions(Generation::V2, &hex("07 00 03 E3 00 90 01")), None);
        assert_eq!(mode_setting(Generation::V1, &hex("11 E1")), Some(ModeSetting::V1));
        assert_eq!(mode_setting(Generation::V1, &hex("11 E3")), None);
        assert_eq!(mode_setting(Generation::V2, &hex("E1 E3 E7")), Some(ModeSetting::V2(0x05)));
        assert_eq!(mode_setting(Generation::V2, &hex("E1 E3")), Some(ModeSetting::V2(0x02)));
        assert_eq!(mode_setting(Generation::V2, &hex("20 E1")), Some(ModeSetting::V2(0x00)));
        assert_eq!(mode_setting(Generation::V2, &hex("20 61")), None);
        assert_eq!(changeable(&hex("E3 02 00 00")), Some(true));
        assert_eq!(changeable(&hex("E3 02 01 00")), Some(false));
    }

    #[test]
    fn only_a_mode_change_alert_is_answered() {
        // The multipoint question (a frame of the device's): left unanswered
        let multipoint = one(&hex("3E 0C 00 00 00 00 04 99 00 07 01 B1 3C"));
        let a = alert(Generation::V2, &multipoint.payload).unwrap();
        assert_eq!(a, Alert { message: 0x07, action: 0x01 });
        assert_eq!(answer(Generation::V2, a), None);
        // The answer's frame layout (as the official app sends it)
        assert_eq!(frame(TYPE_COMMAND, 1, &hex("98 00 07 01")), hex("3E 0C 01 00 00 00 04 98 00 07 01 B1 3C"));
        // A connection mode change asking yes or no: yes, echoing its id
        assert_eq!(answer(Generation::V2, Alert { message: 0x00, action: 0x01 }), Some([0x98, 0x00, 0x00, 0x01]));
        assert_eq!(answer(Generation::V2, Alert { message: 0x76, action: 0x02 }), Some([0x98, 0x00, 0x76, 0x01]));
        assert_eq!(answer(Generation::V1, Alert { message: 0x01, action: 0x01 }), Some([0x98, 0x01, 0x01, 0x01]));
        // Information only, another message, or the other generation's type
        assert_eq!(answer(Generation::V2, Alert { message: 0x00, action: 0x00 }), None);
        assert_eq!(answer(Generation::V1, Alert { message: 0x02, action: 0x01 }), None);
        assert_eq!(answer(Generation::V2, Alert { message: 0x2A, action: 0x01 }), None);
        assert_eq!(alert(Generation::V1, &hex("99 00 01 01")), None);
    }
}
