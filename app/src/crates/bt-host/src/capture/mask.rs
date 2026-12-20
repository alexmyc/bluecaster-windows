//! What a capture hides, so that its file can be posted with a report:
//!
//! - pairing keys: zeroed ([`without_keys`])
//! - Bluetooth addresses: each becomes a numbered stand-in, the same one
//!   wherever the address appears in a packet. A public address keeps its
//!   first three bytes (the manufacturer), a random one only its type bits.
//! - device names (also the PC's own): `device-N`, at the same length
//! - what a keyboard or mouse sends: zeroed, the lengths kept
//! - what the host says must stay out, zeroed as well: characteristic values
//!   ([`Masker::hide_att_values`] for a device's, such as a coordinated
//!   set's key; [`Masker::hide_local_att_values`] for the PC's own, such as
//!   the track title), and the earbuds' description of themselves on their
//!   vendor's control channel (it holds serial numbers)
//!
//! Addresses and names are learned from the fields that carry them, and then
//! replaced wherever their bytes appear (a profile's own messages, vendor
//! commands). Media, SCO and ISO packets are not looked at.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use btstack_sys::consts::{HCI_ACL_DATA_PACKET, HCI_COMMAND_DATA_PACKET, HCI_EVENT_PACKET};

use super::le16;

/// L2CAP's fixed channels: signaling, ATT, the Security Manager (LE pairing)
const CID_SIGNALING: u16 = 0x0001;
const CID_ATT: u16 = 0x0004;
const CID_SMP: u16 = 0x0006;
/// HID's control and interrupt channels
const PSM_HID_CONTROL: u16 = 0x0011;
const PSM_HID_INTERRUPT: u16 = 0x0013;
/// The control channel of one vendor's earbuds: a 4-byte header (kind 4: a
/// command), the opcode, the payload
const PSM_EARBUDS_CONTROL: u16 = 0x1001;
const EARBUDS_COMMAND: u8 = 0x04;
/// The earbuds describe themselves: name, model and serial numbers
const EARBUDS_DEVICE_INFO: u16 = 0x001D;

/// Addresses and names remembered (the neighbours' advertisements add up)
const MAX_ADDRESSES: usize = 4096;
const MAX_NAMES: usize = 512;
/// A shorter name is replaced in its own field only: its bytes could be
/// anything elsewhere
const MIN_NAME: usize = 4;
/// The number of the addresses past [`MAX_ADDRESSES`]
const OVERFLOW: u16 = 0xFFFF;

/// The packet with its pairing keys zeroed. Classic: Link Key Notification,
/// Link Key Request Reply, PIN Code Request Reply. LE: LE Long Term Key
/// Request Reply, LE Enable Encryption, LE Encrypt and its result, LE
/// Generate DHKey Complete, LE Add Device To Resolving List (both IRKs), LE
/// Create BIG and LE BIG Create Sync (the Broadcast_Code), and
/// the SMP key distribution on the ACL link (Encryption Information = LTK,
/// Central Identification, Identity Information = IRK, Signing Information
/// = CSRK), which is plain at the HCI layer.
pub(super) fn without_keys(packet_type: u8, p: &[u8]) -> Cow<'_, [u8]> {
    // Offset and length of the secret
    let key_at: Option<(usize, usize)> = match packet_type {
        HCI_EVENT_PACKET => match p.first() {
            // Link Key Notification: code, length, address (6), key
            Some(0x18) => Some((8, 16)),
            // LE Generate DHKey Complete: code, length, subevent 0x09, status, DHKey (32)
            Some(0x3E) if p.get(2) == Some(&0x09) => Some((4, 32)),
            // Command Complete of LE Encrypt: code, length, packets, opcode (2), status, data (16)
            Some(0x0E) if p.len() >= 6 && le16(p, 3) == 0x2017 => Some((6, 16)),
            _ => None,
        },
        HCI_COMMAND_DATA_PACKET if p.len() >= 3 => match le16(p, 0) {
            // Opcode, length, address (6), key
            0x040B => Some((9, 16)),
            // PIN Code Request Reply: opcode, length, address (6), PIN length, PIN (16)
            0x040D => Some((10, 16)),
            // LE Encrypt: opcode, length, key (16), plaintext (16)
            0x2017 => Some((3, 16)),
            // Opcode, length, handle (2), LTK
            0x201A => Some((5, 16)),
            // Opcode, length, handle (2), random (8), EDIV (2), LTK
            0x2019 => Some((15, 16)),
            // LE Add Device To Resolving List: opcode, length, address type,
            // address (6), the peer's IRK, the local IRK
            0x2027 => Some((10, 32)),
            // LE Create BIG: opcode, length, 15 bytes, Broadcast_Code
            0x2068 => Some((18, 16)),
            // LE BIG Create Sync: opcode, length, BIG handle, sync handle
            // (2), encryption, Broadcast_Code
            0x206B => Some((7, 16)),
            _ => None,
        },
        // Handle (2), ACL length (2), L2CAP length (2), CID (2), SMP code,
        // then the key (one fragment: an SMP PDU fits in an LE ACL packet)
        HCI_ACL_DATA_PACKET if p.len() >= 9 && le16(p, 6) == CID_SMP && (p[1] >> 4) & 0x03 != 0x01 => match p[8] {
            // Encryption Information: LTK
            0x06 => Some((9, 16)),
            // Central Identification: EDIV (2), Rand (8)
            0x07 => Some((9, 10)),
            // Identity Information: IRK
            0x08 => Some((9, 16)),
            // Signing Information: CSRK (0x09 is Identity Address
            // Information: an address, see Masker)
            0x0A => Some((9, 16)),
            _ => None,
        },
        _ => None,
    };
    match key_at {
        Some((at, len)) if p.len() > at => {
            let mut v = p.to_vec();
            let end = (at + len).min(v.len());
            v[at..end].fill(0);
            Cow::Owned(v)
        }
        _ => Cow::Borrowed(p),
    }
}

/// The stand-in of the address `a` (as in a packet: the last byte first)
/// with the number `n`
fn stand_in(a: &[u8; 6], n: u16, random: bool) -> [u8; 6] {
    let [lo, hi] = n.to_le_bytes();
    if random { [lo, hi, 0, 0, 0, a[5] & 0xC0] } else { [lo, hi, 0, a[3], a[4], a[5]] }
}

/// An address that is told from other data by its bytes: not for 00.., FF..
/// and the like, which are everywhere
fn distinct(a: &[u8; 6]) -> bool {
    a.iter().filter(|&&b| b != 0).count() >= 3 && a.iter().any(|&b| b != a[0])
}

fn reversed(a: &[u8; 6]) -> [u8; 6] {
    let mut r = *a;
    r.reverse();
    r
}

/// `device-N` at `len` bytes: cut, or filled up with dots
fn name_stand_in(n: u16, len: usize) -> Vec<u8> {
    let mut v = format!("device-{n}").into_bytes();
    v.resize(len, b'.');
    v
}

/// Which two-byte beginnings the remembered byte strings have: most
/// positions of a packet are ruled out with one look
struct Starts(Box<[u64; 1024]>);

impl Default for Starts {
    fn default() -> Starts {
        Starts(Box::new([0; 1024]))
    }
}

impl Starts {
    fn add(&mut self, b: &[u8]) {
        let i = usize::from(u16::from_le_bytes([b[0], b[1]]));
        self.0[i / 64] |= 1 << (i % 64);
    }

    fn has(&self, a: u8, b: u8) -> bool {
        let i = usize::from(u16::from_le_bytes([a, b]));
        self.0[i / 64] & (1 << (i % 64)) != 0
    }
}

/// What a tracked L2CAP channel carries
#[derive(Clone, Copy, PartialEq, Eq)]
enum Carries {
    /// A keyboard's or mouse's reports
    Input,
    /// Earbuds' control messages
    EarbudsControl,
}

#[derive(Clone, Copy)]
struct Channel {
    local_cid: u16,
    remote_cid: u16,
    carries: Carries,
}

/// What [`Masker::mask`] replaces, in the packet it reads
#[derive(Default)]
struct Edits {
    /// Offsets of addresses in fields, with whether the field's type says
    /// random
    addresses: Vec<(usize, bool)>,
    /// Names in fields: offset and length
    names: Vec<(usize, usize)>,
    /// Zeroed from here to the end
    zero_from: Option<usize>,
}

/// Hides addresses, names, keys and input (see the module documentation)
#[derive(Default)]
pub(super) struct Masker {
    /// Address -> stand-in, both as in a packet; every address also with
    /// its bytes the other way round
    addresses: HashMap<[u8; 6], [u8; 6]>,
    address_starts: Starts,
    address_count: u16,
    /// Names of [`MIN_NAME`] bytes or more with their number, the longest
    /// first (a short name is the beginning of its long one)
    names: Vec<(Vec<u8>, u16)>,
    name_starts: Starts,
    name_count: u16,
    /// The classic channels looked into, per ACL handle
    channels: HashMap<u16, Vec<Channel>>,
    /// L2CAP connection requests for such a channel waiting for their
    /// response: (handle, direction, identifier) -> source CID, what it
    /// carries
    pending: HashMap<(u16, bool, u8), (u16, Carries)>,
    /// A device's ATT handles per ACL handle whose values stay out
    /// ([`Masker::hide_att_values`])
    att_hidden: HashMap<u16, HashSet<u16>>,
    /// The PC's own ATT handles whose values stay out, on every link
    /// ([`Masker::hide_local_att_values`])
    att_local_hidden: HashSet<u16>,
    /// (ACL handle, the PC is the server) whose read of a hidden handle
    /// waits for its answer
    att_read: HashSet<(u16, bool)>,
    /// (handle, direction) whose L2CAP frame is hidden and goes on in the
    /// next fragments
    hidden_frame: HashSet<(u16, bool)>,
}

impl Masker {
    /// The values of these ATT handles of the device on the link `con`
    /// stay out: a keyboard's or mouse's reports, a key
    pub(super) fn hide_att_values(&mut self, con: u16, handles: impl IntoIterator<Item = u16>) {
        self.att_hidden.entry(con & 0x0FFF).or_default().extend(handles);
    }

    /// The values of these ATT handles of the PC's own GATT server stay
    /// out, on every link (instead of those told before)
    pub(super) fn hide_local_att_values(&mut self, handles: impl IntoIterator<Item = u16>) {
        self.att_local_hidden = handles.into_iter().collect();
    }

    /// Whether the value of `att` stays out: a handle of the device on the
    /// link, or of the PC
    fn att_is_hidden(&self, handle: u16, local: bool, att: u16) -> bool {
        if local {
            self.att_local_hidden.contains(&att)
        } else {
            self.att_hidden.get(&handle).is_some_and(|h| h.contains(&att))
        }
    }

    /// A name to replace wherever it appears (a saved device's)
    pub(super) fn know_name(&mut self, name: &[u8]) {
        self.learn_name(name);
    }

    fn forget_handle(&mut self, handle: u16) {
        self.channels.remove(&handle);
        self.att_hidden.remove(&handle);
        self.att_read.retain(|k| k.0 != handle);
        self.pending.retain(|k, _| k.0 != handle);
        self.hidden_frame.retain(|k| k.0 != handle);
    }

    /// A new BTstack run: no links
    pub(super) fn reset_links(&mut self) {
        self.channels.clear();
        self.att_hidden.clear();
        self.att_read.clear();
        self.pending.clear();
        self.hidden_frame.clear();
    }

    /// The stand-in of an address, remembered from now on
    fn learn_address(&mut self, a: &[u8; 6], random: bool) -> [u8; 6] {
        if let Some(s) = self.addresses.get(a) {
            return *s;
        }
        if !distinct(a) || self.addresses.len() >= 2 * MAX_ADDRESSES {
            // Replaced in its field only
            return if a.iter().all(|&b| b == a[0]) { *a } else { stand_in(a, OVERFLOW, random) };
        }
        self.address_count = self.address_count.saturating_add(1).min(OVERFLOW - 1);
        let s = stand_in(a, self.address_count, random);
        for (from, to) in [(*a, s), (reversed(a), reversed(&s))] {
            self.address_starts.add(&from);
            self.addresses.entry(from).or_insert(to);
        }
        s
    }

    /// The number of a name, remembered from now on if it is long enough
    fn learn_name(&mut self, name: &[u8]) -> u16 {
        if let Some((_, n)) = self.names.iter().find(|(k, _)| k == name) {
            return *n;
        }
        if name.len() < MIN_NAME || self.names.len() >= MAX_NAMES {
            return 0;
        }
        self.name_count = self.name_count.saturating_add(1);
        let at = self.names.partition_point(|(k, _)| k.len() >= name.len());
        self.names.insert(at, (name.to_vec(), self.name_count));
        self.name_starts.add(name);
        self.name_count
    }

    /// The packet as a capture that hides things keeps it
    pub(super) fn mask<'a>(&mut self, packet_type: u8, incoming: bool, p: &'a [u8]) -> Cow<'a, [u8]> {
        if !matches!(packet_type, HCI_EVENT_PACKET | HCI_COMMAND_DATA_PACKET | HCI_ACL_DATA_PACKET) {
            return Cow::Borrowed(p);
        }
        let mut out = without_keys(packet_type, p);
        let mut edits = Edits::default();
        match packet_type {
            HCI_EVENT_PACKET => self.event(p, &mut edits),
            HCI_COMMAND_DATA_PACKET => command(p, &mut edits),
            _ => self.acl(incoming, p, &mut edits),
        }
        // Read from `p`, written to `out`: a stand-in is never taken for an
        // address
        let mut fields: Vec<(usize, [u8; 6])> = Vec::new();
        for &(at, random) in &edits.addresses {
            if let Some(a) = p.get(at..at + 6).and_then(|a| <[u8; 6]>::try_from(a).ok()) {
                fields.push((at, self.learn_address(&a, random)));
            }
        }
        let mut named: Vec<(usize, Vec<u8>)> = Vec::new();
        for &(at, len) in &edits.names {
            if let Some(name) = p.get(at..at + len).filter(|n| !n.is_empty()) {
                named.push((at, name_stand_in(self.learn_name(name), len)));
            }
        }
        self.find_addresses(p, &mut fields);
        self.find_names(p, &mut named);
        if fields.is_empty() && named.is_empty() && edits.zero_from.is_none() {
            return out;
        }
        let v = out.to_mut();
        for (at, s) in fields {
            v[at..at + 6].copy_from_slice(&s);
        }
        for (at, s) in named {
            v[at..at + s.len()].copy_from_slice(&s);
        }
        if let Some(from) = edits.zero_from
            && from < v.len()
        {
            v[from..].fill(0);
        }
        out
    }

    /// The remembered addresses anywhere in `p`
    fn find_addresses(&self, p: &[u8], found: &mut Vec<(usize, [u8; 6])>) {
        if self.addresses.is_empty() {
            return;
        }
        let mut at = 0;
        while at + 6 <= p.len() {
            if self.address_starts.has(p[at], p[at + 1])
                && let Some(s) = <[u8; 6]>::try_from(&p[at..at + 6]).ok().and_then(|a| self.addresses.get(&a))
            {
                found.push((at, *s));
                at += 6;
            } else {
                at += 1;
            }
        }
    }

    /// The remembered names anywhere in `p`
    fn find_names(&self, p: &[u8], found: &mut Vec<(usize, Vec<u8>)>) {
        if self.names.is_empty() {
            return;
        }
        let mut at = 0;
        while at + MIN_NAME <= p.len() {
            let hit = self
                .name_starts
                .has(p[at], p[at + 1])
                .then(|| self.names.iter().find(|(name, _)| p[at..].starts_with(name)))
                .flatten();
            match hit {
                Some((name, n)) => {
                    found.push((at, name_stand_in(*n, name.len())));
                    at += name.len();
                }
                None => at += 1,
            }
        }
    }

    fn event(&mut self, p: &[u8], e: &mut Edits) {
        let Some(&code) = p.first() else { return };
        let public = |e: &mut Edits, at: usize| e.addresses.push((at, false));
        match code {
            // Disconnection Complete: status, handle, reason
            0x05 if p.len() >= 6 && p[2] == 0x00 => self.forget_handle(le16(p, 3) & 0x0FFF),
            // Connection Complete, Synchronous Connection Complete: status,
            // handle, address
            0x03 | 0x2C => public(e, 5),
            // Connection Request, PIN Code Request, Link Key Request, Link
            // Key Notification, Page Scan Repetition Mode Change, the Secure
            // Simple Pairing events that begin with the address, Remote Host
            // Supported Features
            0x04 | 0x16 | 0x17 | 0x18 | 0x20 | 0x31..=0x35 | 0x3B..=0x3D => public(e, 2),
            // Role Change, Simple Pairing Complete: status, address
            0x12 | 0x36 => public(e, 3),
            // Remote Name Request Complete: status, address, name
            0x07 => {
                public(e, 3);
                field_name(p, 9, e);
            }
            // Inquiry Result (with RSSI): count, the addresses
            0x02 | 0x22 => {
                for i in 0..usize::from(p.get(2).copied().unwrap_or(0)) {
                    public(e, 3 + 6 * i);
                }
            }
            // Extended Inquiry Result: count (1), address, 8 bytes, the
            // response's data
            0x2F => {
                public(e, 3);
                advertised_names(p, 17, p.len(), e);
            }
            // Command Complete: packets, opcode, status, the answer
            0x0E if p.len() >= 6 => match le16(p, 3) {
                // Read BD_ADDR, and the pairing replies (they answer with
                // the address)
                0x1009 | 0x040B..=0x040E | 0x042B..=0x0434 => public(e, 6),
                // Read Local Name
                0x0C14 => field_name(p, 6, e),
                _ => {}
            },
            0x3E => le_event(p, e),
            _ => {}
        }
    }

    fn acl(&mut self, incoming: bool, p: &[u8], e: &mut Edits) {
        if p.len() < 4 {
            return;
        }
        let handle = le16(p, 0) & 0x0FFF;
        let key = (handle, incoming);
        if (p[1] >> 4) & 0x03 == 0x01 {
            // The next fragment of a frame
            if self.hidden_frame.contains(&key) {
                e.zero_from = Some(4);
            }
            return;
        }
        self.hidden_frame.remove(&key);
        if p.len() < 9 {
            return;
        }
        let (l2_len, cid) = (usize::from(le16(p, 4)), le16(p, 6));
        let fragmented = 8 + l2_len > p.len();
        let hide = |m: &mut Masker, e: &mut Edits, from: usize| {
            e.zero_from = Some(from);
            if fragmented {
                m.hidden_frame.insert(key);
            }
        };
        match cid {
            CID_SIGNALING if !fragmented => self.signaling(handle, incoming, &p[8..8 + l2_len]),
            // Identity Address Information: address type, address
            CID_SMP if p[8] == 0x09 && p.len() >= 16 => e.addresses.push((10, p[9] == 0x01)),
            CID_ATT => {
                let at = |i: usize| (p.len() >= i + 2).then(|| le16(p, i));
                // Requests go to the server, the rest comes from it: the
                // PC's own server answers what comes in
                let request = matches!(p[8], 0x0A | 0x0C | 0x0E | 0x20 | 0x12 | 0x52);
                let local = request == incoming;
                let read = (handle, local);
                match p[8] {
                    // Read Request, Read Blob Request: the handle
                    0x0A | 0x0C => {
                        if at(9).is_some_and(|h| self.att_is_hidden(handle, local, h)) {
                            self.att_read.insert(read);
                        } else {
                            self.att_read.remove(&read);
                        }
                    }
                    // Read Multiple (Variable) Request: the handles
                    0x0E | 0x20 => {
                        let any = p[9..]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .any(|h| self.att_is_hidden(handle, local, u16::from_le_bytes(*h)));
                        if any {
                            self.att_read.insert(read);
                        } else {
                            self.att_read.remove(&read);
                        }
                    }
                    // Their responses: the value
                    0x0B | 0x0D | 0x0F | 0x21 => {
                        if self.att_read.remove(&read) {
                            hide(self, e, 9);
                        }
                    }
                    // Error Response: the read is over
                    0x01 => {
                        self.att_read.remove(&read);
                    }
                    // Read By Type Response: the length of each entry, then
                    // per entry the handle and the value
                    0x09 if p.len() > 10 && p[9] >= 2 => {
                        let any = p[10..]
                            .chunks(usize::from(p[9]))
                            .any(|c| c.len() >= 2 && self.att_is_hidden(handle, local, le16(c, 0)));
                        if any {
                            hide(self, e, 10);
                        }
                    }
                    // Handle Value Notification and Indication, Write
                    // Request and Command: the handle, the value
                    0x1B | 0x1D | 0x12 | 0x52 => {
                        if at(9).is_some_and(|h| self.att_is_hidden(handle, local, h)) {
                            hide(self, e, 11);
                        }
                    }
                    // Multiple Handle Value Notification: per value its
                    // handle, length and bytes
                    0x23 => {
                        let mut i = 9;
                        while let (Some(h), Some(len)) = (at(i), at(i + 2)) {
                            if self.att_is_hidden(handle, local, h) {
                                hide(self, e, 9);
                                break;
                            }
                            i += 4 + usize::from(len);
                        }
                    }
                    _ => {}
                }
            }
            _ => {
                let carries = self.channels.get(&handle).and_then(|chans| {
                    chans
                        .iter()
                        .find(|ch| cid == if incoming { ch.local_cid } else { ch.remote_cid })
                        .map(|ch| ch.carries)
                });
                match carries {
                    // The HID header stays (what kind of message it is)
                    Some(Carries::Input) => hide(self, e, 9),
                    // The message's header and opcode stay
                    Some(Carries::EarbudsControl)
                        if p.len() >= 14 && p[8] == EARBUDS_COMMAND && le16(p, 12) == EARBUDS_DEVICE_INFO =>
                    {
                        hide(self, e, 14)
                    }
                    _ => {}
                }
            }
        }
    }

    /// L2CAP signaling: the channels looked into that open and close
    fn signaling(&mut self, handle: u16, incoming: bool, d: &[u8]) {
        let mut off = 0;
        while off + 4 <= d.len() {
            let (code, id, len) = (d[off], d[off + 1], usize::from(le16(d, off + 2)));
            let Some(c) = d.get(off + 4..off + 4 + len) else { break };
            match code {
                // Connection Request: PSM, SCID
                0x02 if len >= 4 => {
                    let carries = match le16(c, 0) {
                        PSM_HID_CONTROL | PSM_HID_INTERRUPT => Carries::Input,
                        PSM_EARBUDS_CONTROL => Carries::EarbudsControl,
                        _ => {
                            off += 4 + len;
                            continue;
                        }
                    };
                    self.pending.insert((handle, incoming, id), (le16(c, 2), carries));
                }
                // Connection Response: DCID, SCID, result (1: pending)
                0x03 if len >= 8 && le16(c, 4) != 1 => {
                    if let Some((_, carries)) = self.pending.remove(&(handle, !incoming, id))
                        && le16(c, 4) == 0
                    {
                        let (dcid, scid) = (le16(c, 0), le16(c, 2));
                        // The request went out from us if the response
                        // comes in
                        let ch = if incoming {
                            Channel { local_cid: scid, remote_cid: dcid, carries }
                        } else {
                            Channel { local_cid: dcid, remote_cid: scid, carries }
                        };
                        self.channels.entry(handle).or_default().push(ch);
                    }
                }
                // Disconnection Request: DCID, SCID
                0x06 if len >= 4 => {
                    let local = if incoming { le16(c, 0) } else { le16(c, 2) };
                    if let Some(chans) = self.channels.get_mut(&handle) {
                        chans.retain(|ch| ch.local_cid != local);
                    }
                }
                _ => {}
            }
            off += 4 + len;
        }
    }
}

/// A name field that ends with its first 0 (or the packet)
fn field_name(p: &[u8], at: usize, e: &mut Edits) {
    if let Some(field) = p.get(at..) {
        let len = field.iter().position(|&b| b == 0).unwrap_or(field.len());
        e.names.push((at, len));
    }
}

/// The names in advertising or inquiry response data (length, type, data;
/// types 0x08 and 0x09, and 0x30: a broadcast's name)
fn advertised_names(p: &[u8], from: usize, to: usize, e: &mut Edits) {
    let to = to.min(p.len());
    let mut at = from;
    while at + 1 < to {
        let len = usize::from(p[at]);
        if len == 0 || at + 1 + len > to {
            break;
        }
        if matches!(p[at + 1], 0x08 | 0x09 | 0x30) {
            e.names.push((at + 2, len - 1));
        }
        at += 1 + len;
    }
}

/// An address after its type (1 and 3: random)
fn typed(p: &[u8], type_at: usize, e: &mut Edits) {
    if let Some(&t) = p.get(type_at) {
        e.addresses.push((type_at + 1, t & 0x01 == 0x01));
    }
}

fn le_event(p: &[u8], e: &mut Edits) {
    let Some(&sub) = p.get(2) else { return };
    match sub {
        // LE Connection Complete: status, handle, role, address type, address
        0x01 => typed(p, 7, e),
        // LE Enhanced Connection Complete: the same, then the local and the
        // peer's resolvable private address
        0x0A | 0x29 => {
            typed(p, 7, e);
            e.addresses.push((14, true));
            e.addresses.push((20, true));
        }
        // LE Advertising Report: count, then per report the event type,
        // address type, address, data length, data, RSSI
        0x02 => {
            let mut at = 4;
            for _ in 0..p.get(3).copied().unwrap_or(0) {
                let Some(&len) = p.get(at + 8) else { break };
                typed(p, at + 1, e);
                advertised_names(p, at + 9, at + 9 + usize::from(len), e);
                at += 10 + usize::from(len);
            }
        }
        // LE Directed Advertising Report: count, then per report the event
        // type, address type, address, direct address type, direct address,
        // RSSI
        0x0B => {
            for i in 0..usize::from(p.get(3).copied().unwrap_or(0)) {
                typed(p, 5 + 16 * i, e);
                typed(p, 12 + 16 * i, e);
            }
        }
        // LE Extended Advertising Report: count, then per report the event
        // type (2), address type, address, 7 bytes, direct address type,
        // direct address, data length, data
        0x0D => {
            let mut at = 4;
            for _ in 0..p.get(3).copied().unwrap_or(0) {
                let Some(&len) = p.get(at + 23) else { break };
                typed(p, at + 2, e);
                typed(p, at + 16, e);
                advertised_names(p, at + 24, at + 24 + usize::from(len), e);
                at += 24 + usize::from(len);
            }
        }
        // LE Periodic Advertising Sync Established: status, sync handle,
        // SID, address type, address
        0x0E => typed(p, 7, e),
        _ => {}
    }
}

fn command(p: &[u8], e: &mut Edits) {
    if p.len() < 3 {
        return;
    }
    match le16(p, 0) {
        // Create Connection and its cancel, Accept and Reject Connection
        // Request, the pairing replies, Remote Name Request and its cancel,
        // Accept and Reject Synchronous Connection Request
        0x0405 | 0x0408..=0x040E | 0x0419 | 0x041A | 0x0429..=0x0434 | 0x043D => e.addresses.push((3, false)),
        // Write Local Name
        0x0C13 => field_name(p, 3, e),
        // Write Extended Inquiry Response: FEC, the data
        0x0C52 => advertised_names(p, 4, p.len(), e),
        // LE Set Random Address
        0x2005 => e.addresses.push((3, true)),
        // LE Set Advertising Set Random Address: handle, address
        0x2035 => e.addresses.push((4, true)),
        // LE Set Advertising Parameters: 6 bytes, peer address type, address
        0x2006 => typed(p, 9, e),
        // LE Set Advertising Data, LE Set Scan Response Data: length, data
        0x2008 | 0x2009 => advertised_names(p, 4, p.len(), e),
        // The extended ones: handle, operation, fragment preference, length
        0x2037 | 0x2038 => advertised_names(p, 7, p.len(), e),
        // LE Create Connection: scan interval and window, filter policy,
        // peer address type, address
        0x200D => typed(p, 8, e),
        // LE Add Device To / Remove Device From Filter Accept List and
        // Resolving List: address type, address
        0x2011 | 0x2012 | 0x2027 | 0x2028 => typed(p, 3, e),
        // LE Extended Create Connection: filter policy, own address type,
        // peer address type, address
        0x2043 => typed(p, 5, e),
        // LE Periodic Advertising Create Sync: options, SID, address type,
        // address
        0x2044 => typed(p, 5, e),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An L2CAP packet on handle 1
    fn acl(cid: u16, payload: &[u8]) -> Vec<u8> {
        let l2 = payload.len() as u16;
        let mut p = vec![0x01, 0x20];
        p.extend_from_slice(&(l2 + 4).to_le_bytes());
        p.extend_from_slice(&l2.to_le_bytes());
        p.extend_from_slice(&cid.to_le_bytes());
        p.extend_from_slice(payload);
        p
    }

    /// 00:1A:7D:DA:71:13 as in a packet
    const ADDR: [u8; 6] = [0x13, 0x71, 0xDA, 0x7D, 0x1A, 0x00];

    fn connection_complete() -> Vec<u8> {
        [&[0x03, 11, 0, 0x01, 0x00][..], &ADDR, &[1, 0]].concat()
    }

    #[test]
    fn an_address_gets_one_stand_in_everywhere() {
        let mut m = Masker::default();
        let out = m.mask(HCI_EVENT_PACKET, true, &connection_complete()).into_owned();
        // The manufacturer's bytes stay, the rest is the number
        let stand_in = [1, 0, 0, 0x7D, 0x1A, 0x00];
        assert_eq!(&out[5..11], &stand_in);
        assert_eq!(out.len(), 13);
        // The same in a command, and inside a vendor command that no table
        // knows
        let create = [&[0x05, 0x04, 13][..], &ADDR, &[0; 7]].concat();
        assert_eq!(&m.mask(HCI_COMMAND_DATA_PACKET, false, &create)[3..9], &stand_in);
        let vendor = [&[0x0A, 0xFC, 8, 0xEE][..], &ADDR, &[0xEE]].concat();
        let out = m.mask(HCI_COMMAND_DATA_PACKET, false, &vendor).into_owned();
        assert_eq!((&out[..4], &out[4..10], out[10]), (&vendor[..4], &stand_in[..], 0xEE));
        // The other way round (as it is written) too
        let mut text = ADDR;
        text.reverse();
        let out = m.mask(HCI_ACL_DATA_PACKET, true, &acl(0x0040, &text)).into_owned();
        assert_eq!(&out[8..], &[0x00, 0x1A, 0x7D, 0, 0, 1]);
        // Another address: the next number
        let other = [&[0x04, 10][..], &[9, 8, 7, 6, 5, 4], &[0, 0, 0, 1]].concat();
        assert_eq!(&m.mask(HCI_EVENT_PACKET, true, &other)[2..8], &[2, 0, 0, 6, 5, 4]);
    }

    #[test]
    fn a_stand_in_is_not_taken_for_an_address() {
        let mut m = Masker::default();
        // 00:A2:D0:00:00:02 and :01 (the emulator's): the first one's
        // stand-in is the second one's address
        let (a, b) = ([0x02, 0, 0, 0xD0, 0xA2, 0], [0x01, 0, 0, 0xD0, 0xA2, 0]);
        let request = |addr: &[u8; 6]| [&[0x04, 10][..], addr, &[0, 0, 0, 1]].concat();
        assert_eq!(&m.mask(HCI_EVENT_PACKET, true, &request(&a))[2..8], &b);
        assert_eq!(&m.mask(HCI_EVENT_PACKET, true, &request(&b))[2..8], &[0x02, 0, 0, 0xD0, 0xA2, 0]);
        assert_eq!(&m.mask(HCI_EVENT_PACKET, true, &request(&a))[2..8], &b);
    }

    #[test]
    fn zeros_are_no_address() {
        let mut m = Masker::default();
        // A failed Connection Complete without an address
        let failed = [0x03, 11, 4, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0];
        assert_eq!(m.mask(HCI_EVENT_PACKET, true, &failed), &failed[..]);
        let zeros = acl(0x0040, &[0; 32]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &zeros), zeros);
        // 00:00:00:00:00:01: replaced in its field, not wherever 01 00 00
        // 00 00 00 appears
        let one = [&[0x04, 10][..], &[1, 0, 0, 0, 0, 0], &[0, 0, 0, 1]].concat();
        assert_ne!(&m.mask(HCI_EVENT_PACKET, true, &one)[2..8], &[1, 0, 0, 0, 0, 0]);
        let data = acl(0x0040, &[1, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &data), data);
    }

    #[test]
    fn a_random_address_keeps_its_type_bits_only() {
        let mut m = Masker::default();
        // LE Connection Complete: a static random address
        let p = [&[0x3E, 19, 0x01, 0x00, 0x40, 0x00, 0x00, 0x01][..], &[1, 2, 3, 4, 5, 0xC6], &[0; 7]].concat();
        assert_eq!(&m.mask(HCI_EVENT_PACKET, true, &p)[8..14], &[1, 0, 0, 0, 0, 0xC0]);
        // Identity Address Information (public): the manufacturer stays
        let smp = acl(CID_SMP, &[&[0x09, 0x00][..], &ADDR].concat());
        assert_eq!(&m.mask(HCI_ACL_DATA_PACKET, true, &smp)[10..16], &[2, 0, 0, 0x7D, 0x1A, 0x00]);
    }

    #[test]
    fn advertisements_lose_addresses_and_names() {
        let mut m = Masker::default();
        // One report: flags, then the complete name "Jane's Buds"
        let name = b"Jane's Buds";
        let data = [&[2, 0x01, 0x06, name.len() as u8 + 1, 0x09][..], name].concat();
        let p = [&[0x3E, 0, 0x02, 1, 0x00, 0x00][..], &ADDR, &[data.len() as u8], &data, &[0xC8]].concat();
        let out = m.mask(HCI_EVENT_PACKET, true, &p).into_owned();
        assert_eq!(out.len(), p.len());
        assert_eq!(&out[6..12], &[1, 0, 0, 0x7D, 0x1A, 0x00]);
        assert_eq!(&out[18..18 + name.len()], b"device-1...");
        assert_eq!(out[out.len() - 1], 0xC8);
        // The name read over GATT later: the same stand-in
        let read = acl(CID_ATT, &[&[0x0B][..], name].concat());
        assert_eq!(&m.mask(HCI_ACL_DATA_PACKET, true, &read)[9..], b"device-1...");
        // Remote Name Request Complete: the field up to its 0
        let mut remote = [&[0x07, 255, 0][..], &ADDR, b"WH-1000XM4"].concat();
        remote.resize(9 + 248, 0);
        let out = m.mask(HCI_EVENT_PACKET, true, &remote).into_owned();
        assert_eq!(&out[9..21], b"device-2..\0\0");
        // The PC's name
        let local = [&[0x13, 0x0C, 248][..], b"JANE-PC\0"].concat();
        assert_eq!(&m.mask(HCI_COMMAND_DATA_PACKET, false, &local)[3..], b"device-\0");
        // A short name: only in its field
        let short = [&[0x13, 0x0C, 248][..], b"ab\0"].concat();
        assert_eq!(&m.mask(HCI_COMMAND_DATA_PACKET, false, &short)[3..], b"de\0");
        let data = acl(0x0040, b"abab");
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &data), data);
    }

    #[test]
    fn classic_keyboard_input_is_zeroed() {
        let mut m = Masker::default();
        // The keyboard opens control (0x11) and interrupt (0x13): its
        // 0x60/0x61, ours 0x40/0x41
        for (id, psm, theirs, ours) in [(1u8, 0x11u8, 0x60u8, 0x40u8), (2, 0x13, 0x61, 0x41)] {
            m.mask(HCI_ACL_DATA_PACKET, true, &acl(1, &[0x02, id, 4, 0, psm, 0, theirs, 0]));
            m.mask(HCI_ACL_DATA_PACKET, false, &acl(1, &[0x03, id, 8, 0, ours, 0, theirs, 0, 0, 0, 0, 0]));
        }
        // An input report: DATA | input, modifiers, reserved, the key
        let report = acl(0x41, &[0xA1, 0x00, 0x00, 0x04, 0, 0, 0, 0, 0]);
        let out = m.mask(HCI_ACL_DATA_PACKET, true, &report).into_owned();
        assert_eq!(&out[..9], &report[..9]);
        assert!(out[9..].iter().all(|&b| b == 0));
        assert_eq!(out.len(), report.len());
        // Our lights to the keyboard too
        let lights = acl(0x61, &[0xA2, 0x02]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, false, &lights)[9], 0);
        // Another channel is left alone
        let other = acl(0x42, &[0xA1, 0x00, 0x00, 0x04]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &other), other);
        // A report in two fragments: the second one is zeroed as well
        let mut first = acl(0x41, &[0xA1, 1, 2, 3]);
        first[4] = 8;
        assert!(m.mask(HCI_ACL_DATA_PACKET, true, &first)[9..].iter().all(|&b| b == 0));
        let next = [0x01, 0x10, 4, 0, 4, 5, 6, 7];
        assert_eq!(&m.mask(HCI_ACL_DATA_PACKET, true, &next)[..], &[0x01, 0x10, 4, 0, 0, 0, 0, 0]);
        // After the link closed its channels are not HID's any more
        m.mask(HCI_EVENT_PACKET, true, &[0x05, 4, 0, 0x01, 0x00, 0x13]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &report), report);
    }

    #[test]
    fn le_keyboard_input_is_zeroed() {
        let mut m = Masker::default();
        m.hide_att_values(1, [0x0020]);
        // A notification of the report, and one of another handle
        let report = acl(CID_ATT, &[0x1B, 0x20, 0x00, 0x00, 0x00, 0x04]);
        let out = m.mask(HCI_ACL_DATA_PACKET, true, &report).into_owned();
        assert_eq!((&out[..11], &out[11..]), (&report[..11], &[0u8, 0, 0][..]));
        let battery = acl(CID_ATT, &[0x1B, 0x30, 0x00, 77]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &battery), battery);
        // The report read: the answer's value; the report map's stays
        m.mask(HCI_ACL_DATA_PACKET, false, &acl(CID_ATT, &[0x0A, 0x20, 0x00]));
        let value = acl(CID_ATT, &[0x0B, 0x00, 0x00, 0x04]);
        assert!(m.mask(HCI_ACL_DATA_PACKET, true, &value)[9..].iter().all(|&b| b == 0));
        m.mask(HCI_ACL_DATA_PACKET, false, &acl(CID_ATT, &[0x0A, 0x10, 0x00]));
        let map = acl(CID_ATT, &[0x0B, 0x05, 0x01, 0x09, 0x06]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &map), map);
        // Another link's handle 0x20 is not hidden
        let mut elsewhere = report.clone();
        elsewhere[0] = 0x02;
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &elsewhere), elsewhere);
    }

    #[test]
    fn the_pc_s_own_values_are_zeroed_on_every_link() {
        let mut m = Masker::default();
        // The track title's handle; the media state's is not hidden
        m.hide_local_att_values([0x0014]);
        let zeroed_from = |m: &mut Masker, incoming: bool, p: &[u8], from: usize| {
            let out = m.mask(HCI_ACL_DATA_PACKET, incoming, p).into_owned();
            assert_eq!((&out[..from], out.len()), (&p[..from], p.len()));
            assert!(out[from..].iter().all(|&b| b == 0), "{out:02X?}");
        };
        // Notified to the headset, on this link and on another
        let title = acl(CID_ATT, &[&[0x1B, 0x14, 0x00][..], b"Song"].concat());
        zeroed_from(&mut m, false, &title, 11);
        let mut other_link = title.clone();
        other_link[0] = 0x02;
        zeroed_from(&mut m, false, &other_link, 11);
        let state = acl(CID_ATT, &[0x1B, 0x18, 0x00, 1]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, false, &state), state);
        // The same handle of the headset's own server is another value
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &title), title);
        // Read by the headset: the answer, also the rest of a long read
        for request in [[0x0A, 0x14, 0x00, 0, 0], [0x0C, 0x14, 0x00, 22, 0]] {
            let n = if request[0] == 0x0A { 3 } else { 5 };
            m.mask(HCI_ACL_DATA_PACKET, true, &acl(CID_ATT, &request[..n]));
            let answer = acl(CID_ATT, &[&[request[0] + 1][..], b"Song"].concat());
            zeroed_from(&mut m, false, &answer, 9);
            // Only that answer
            assert_eq!(m.mask(HCI_ACL_DATA_PACKET, false, &answer), answer);
        }
        // Read by its type, and with others at once
        let by_type = acl(CID_ATT, &[&[0x09, 6, 0x14, 0x00][..], b"Song"].concat());
        zeroed_from(&mut m, false, &by_type, 10);
        let declarations = acl(CID_ATT, &[0x09, 7, 0x13, 0x00, 0x12, 0x14, 0x00, 0x97, 0x2B]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, false, &declarations), declarations);
        m.mask(HCI_ACL_DATA_PACKET, true, &acl(CID_ATT, &[0x0E, 0x18, 0x00, 0x14, 0x00]));
        zeroed_from(&mut m, false, &acl(CID_ATT, &[&[0x0F, 1][..], b"Song"].concat()), 9);
        let several = acl(CID_ATT, &[&[0x23, 0x18, 0x00, 1, 0, 1, 0x14, 0x00, 4, 0][..], b"Song"].concat());
        zeroed_from(&mut m, false, &several, 9);
        // A new BTstack run keeps them, a new list replaces them
        m.reset_links();
        zeroed_from(&mut m, false, &title, 11);
        m.hide_local_att_values([0x0030]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, false, &title), title);
    }

    #[test]
    fn earbuds_do_not_describe_themselves() {
        let mut m = Masker::default();
        // The PC opens the control channel: ours 0x40, theirs 0x60
        m.mask(HCI_ACL_DATA_PACKET, false, &acl(1, &[0x02, 1, 4, 0, 0x01, 0x10, 0x40, 0]));
        m.mask(HCI_ACL_DATA_PACKET, true, &acl(1, &[0x03, 1, 8, 0, 0x60, 0, 0x40, 0, 0, 0, 0, 0]));
        // Name, model and serial numbers: the header and opcode stay
        let info =
            acl(0x40, &[&[0x04, 0, 0x04, 0, 0x1D, 0x00, 1, 2, 3, 4, 5][..], b"Buds\0A2084\0SERIAL123\0"].concat());
        let out = m.mask(HCI_ACL_DATA_PACKET, true, &info).into_owned();
        assert_eq!((&out[..14], out.len()), (&info[..14], info.len()));
        assert!(out[14..].iter().all(|&b| b == 0));
        // The battery report stays
        let battery = acl(0x40, &[0x04, 0, 0x04, 0, 0x04, 0x00, 3, 1, 1, 90, 1, 1]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &battery), battery);
        // The same bytes on another channel stay
        let other = acl(0x41, &info[8..]);
        assert_eq!(m.mask(HCI_ACL_DATA_PACKET, true, &other), other);
    }

    #[test]
    fn keys_are_zeroed_where_addresses_are_replaced() {
        let mut m = Masker::default();
        // Link Key Notification
        let notify = [&[0x18, 23][..], &ADDR, &[0x11; 16], &[4]].concat();
        let out = m.mask(HCI_EVENT_PACKET, true, &notify).into_owned();
        assert_eq!(&out[2..8], &[1, 0, 0, 0x7D, 0x1A, 0x00]);
        assert!(out[8..24].iter().all(|&b| b == 0));
        // LE Add Device To Resolving List: both IRKs
        let add = [&[0x27, 0x20, 39, 0x00][..], &ADDR, &[0x22; 16], &[0x33; 16]].concat();
        let out = m.mask(HCI_COMMAND_DATA_PACKET, false, &add).into_owned();
        assert_eq!(&out[4..10], &[1, 0, 0, 0x7D, 0x1A, 0x00]);
        assert!(out[10..].iter().all(|&b| b == 0));
        // The Broadcast_Code of a BIG, made and synchronized to
        let big = [&[0x68, 0x20, 31][..], &[0; 14], &[1], &[0x55; 16]].concat();
        let out = m.mask(HCI_COMMAND_DATA_PACKET, false, &big).into_owned();
        assert_eq!((&out[..18], &out[18..]), (&big[..18], &[0u8; 16][..]));
        let sync = [&[0x6B, 0x20, 24, 0, 1, 0, 1][..], &[0x66; 16], &[0; 4]].concat();
        let out = m.mask(HCI_COMMAND_DATA_PACKET, false, &sync).into_owned();
        assert_eq!((&out[..7], &out[7..23]), (&sync[..7], &[0u8; 16][..]));
        // Signing Information (0x0A), and a PIN
        let csrk = acl(CID_SMP, &[&[0x0A][..], &[0x44; 16]].concat());
        assert!(m.mask(HCI_ACL_DATA_PACKET, true, &csrk)[9..].iter().all(|&b| b == 0));
        let pin = [&[0x0D, 0x04, 23][..], &ADDR, &[4], b"1234", &[0; 12]].concat();
        assert!(m.mask(HCI_COMMAND_DATA_PACKET, false, &pin)[10..].iter().all(|&b| b == 0));
    }

    #[test]
    fn truncated_packets_do_not_panic() {
        let mut m = Masker::default();
        m.hide_att_values(1, [0x0020]);
        let samples: [(u8, &[u8]); 9] = [
            (HCI_EVENT_PACKET, &[0x03, 11, 0, 1]),
            (HCI_EVENT_PACKET, &[0x3E, 3, 0x02, 9, 0, 0]),
            (HCI_EVENT_PACKET, &[0x3E, 3, 0x0D, 2, 0]),
            (HCI_EVENT_PACKET, &[0x2F, 3, 1, 0, 0]),
            (HCI_EVENT_PACKET, &[0x02, 3, 200]),
            (HCI_COMMAND_DATA_PACKET, &[0x05, 0x04, 13, 1, 2]),
            (HCI_COMMAND_DATA_PACKET, &[0x08, 0x20, 32, 31, 30, 0x09]),
            (HCI_ACL_DATA_PACKET, &[0x01, 0x20, 5, 0, 1, 0, 4, 0, 0x1B]),
            (HCI_ACL_DATA_PACKET, &[0x01, 0x20, 5, 0, 9, 0, 1, 0, 0x02, 1, 200, 0]),
        ];
        for (t, p) in samples {
            for end in 0..=p.len() {
                assert_eq!(m.mask(t, true, &p[..end]).len(), end);
                assert_eq!(m.mask(t, false, &p[..end]).len(), end);
            }
        }
    }
}
