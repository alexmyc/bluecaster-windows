//! Link details of each ACL link: the remote device's chip (version and
//! features), role and mode as the controller reports them, and the
//! readings polled with RSSI. The A2DP link's go to [`LinkStats::link`].
//!
//! Commands go out one at a time when the controller takes one, never more
//! than one of each per radio reading. One the controller does not list in
//! its supported commands is never sent; one it refuses as unknown is not
//! sent again until HCI starts over.
//!
//! A command left without any answer would hold BTstack's command slot for
//! good (BTstack has no command timeout once HCI is up): RSSI, AFH and every
//! later command would stop. A controller can list a command and still never
//! answer it (Bumble with Read Remote Version). After [`COMMAND_TIMEOUT`]
//! with no Command Complete / Status of any kind, [`LinkTracker::overdue`]
//! counts the command as unsupported for this HCI session and the app frees
//! the slot (see `HostApp::link_command_timeout`).

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use btstack_sys::Stack;
use btstack_sys::consts::*;

use crate::events::{addr_at, addr_str, le16, u8_at};
use crate::stats::{LinkDetails, LinkMode, LinkStats, RemoteFeatures, RemoteVersion};

/// Unknown HCI Command / Unsupported Feature or Parameter Value: the
/// controller does not have it
const ERROR_CODE_UNKNOWN_HCI_COMMAND: u8 = 0x01;
const ERROR_CODE_UNSUPPORTED_FEATURE_OR_PARAMETER_VALUE: u8 = 0x11;

/// How long one of our commands may go without a Command Complete / Status.
/// Controllers answer these within milliseconds (Read Remote Version with
/// its Command Status, the event comes later); well below the 2 s of the
/// liveness probe that waits behind it.
pub(crate) const COMMAND_TIMEOUT: Duration = Duration::from_millis(1500);

/// A reading of a link, or a setting given to it again
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkRead {
    /// Read Clock (the piconet clock): a source-timed aptX Adaptive stream
    PiconetClock,
    FailedContacts,
    LinkQuality,
    RemoteVersion,
    SupervisionTimeout,
    /// Change Connection Packet Type with every type BTstack asks for at
    /// set-up, after a voice link (eSCO) ended or when switching to a codec
    /// that needs 3-DH5 (> 679 B ACL, e.g. AAC VBR 5 on 883-byte MTU).
    PacketTypes,
    /// Change Connection Packet Type preferring EDR 2 Mbps (2-DH5, π/4-DQPSK)
    /// and disabling fragile 8-DPSK 3-DH* packets for streams whose ACL payload
    /// fits within one 2-DH5 slot (<= 679 B, e.g. LDAC 990 at 677 B on 883-byte
    /// MTU or SBC-XQ bp38 at 673 B on 660-byte MTU). Same 6-slot airtime, +4 dB
    /// interference resilience.
    PacketTypes2Dh5,
    /// Write Link Policy Settings without sniff, while a stream runs and
    /// from a voice link's end until the stream runs again. Earbuds ask
    /// for sniff about 0.4 s after a stream that was closed and opened
    /// again on the same link (a codec change) has started: the link then
    /// carried nothing for up to a sniff interval (0.5 s) and the audio of
    /// that time was dropped. Headphones that take 2 s to accept the
    /// stream after a voice link can change their sniff mode twice in that
    /// wait, and a controller stopped sending right after (issue #86)
    SniffOff,
    /// Sniff allowed again, as at connection set-up: the stream stopped,
    /// or a voice link is up
    SniffOn,
}

impl LinkRead {
    const ALL: [LinkRead; 9] = [
        LinkRead::PiconetClock,
        LinkRead::FailedContacts,
        LinkRead::LinkQuality,
        LinkRead::RemoteVersion,
        LinkRead::SupervisionTimeout,
        LinkRead::PacketTypes,
        LinkRead::PacketTypes2Dh5,
        LinkRead::SniffOff,
        LinkRead::SniffOn,
    ];

    fn opcode(self) -> u16 {
        match self {
            LinkRead::PiconetClock => HCI_OPCODE_READ_CLOCK,
            LinkRead::FailedContacts => HCI_OPCODE_READ_FAILED_CONTACT_COUNTER,
            LinkRead::LinkQuality => HCI_OPCODE_READ_LINK_QUALITY,
            LinkRead::RemoteVersion => HCI_OPCODE_READ_REMOTE_VERSION_INFORMATION,
            LinkRead::SupervisionTimeout => HCI_OPCODE_READ_LINK_SUPERVISION_TIMEOUT,
            LinkRead::PacketTypes | LinkRead::PacketTypes2Dh5 => HCI_OPCODE_CHANGE_CONNECTION_PACKET_TYPE,
            LinkRead::SniffOff | LinkRead::SniffOn => HCI_OPCODE_WRITE_LINK_POLICY_SETTINGS,
        }
    }

    /// Its bit in Read Local Supported Commands: (octet, bit)
    fn supported_bit(self) -> (usize, u8) {
        match self {
            LinkRead::PiconetClock => (15, 7),
            LinkRead::FailedContacts => (15, 2),
            LinkRead::LinkQuality => (15, 4),
            LinkRead::RemoteVersion => (2, 7),
            LinkRead::SupervisionTimeout => (11, 0),
            LinkRead::PacketTypes | LinkRead::PacketTypes2Dh5 => (1, 6),
            LinkRead::SniffOff | LinkRead::SniffOn => (5, 2),
        }
    }

    fn send(self, stack: &Stack, handle: u16) -> u8 {
        match self {
            LinkRead::PiconetClock => stack.cmd_read_clock(handle),
            LinkRead::FailedContacts => stack.cmd_read_failed_contact_counter(handle),
            LinkRead::LinkQuality => stack.cmd_read_link_quality(handle),
            LinkRead::RemoteVersion => stack.cmd_read_remote_version(handle),
            LinkRead::SupervisionTimeout => stack.cmd_read_link_supervision_timeout(handle),
            LinkRead::PacketTypes => stack.cmd_restore_acl_packet_types(handle),
            LinkRead::PacketTypes2Dh5 => stack.cmd_set_acl_packet_types_2dh5(handle),
            LinkRead::SniffOff => stack.cmd_allow_sniff(handle, false),
            LinkRead::SniffOn => stack.cmd_allow_sniff(handle, true),
        }
    }
}

#[derive(Debug, Clone)]
struct Acl {
    addr: [u8; 6],
    d: LinkDetails,
    /// The last Failed Contact Counter reading and when
    fcc_last: Option<(u16, Instant)>,
    /// Sniff is refused for now ([`LinkRead::SniffOff`])
    sniff_off: bool,
    /// EDR 3 Mbps disabled for robust 2-DH5 modulation ([`LinkRead::PacketTypes2Dh5`])
    prefer_2dh5: bool,
    /// The piconet clock is read with each poll
    /// ([`LinkTracker::piconet_clock_wanted`])
    clock_wanted: bool,
    /// An LE link: only its remote version is read. A dual-mode device has
    /// the same address on its classic link, which address lookups mean.
    le: bool,
}

#[derive(Debug, Default)]
pub(crate) struct LinkTracker {
    links: HashMap<u16, Acl>,
    reads: VecDeque<(LinkRead, u16)>,
    /// Opcodes the controller refused as unknown (or never answered) in this
    /// HCI session
    refused: Vec<u16>,
    /// Our command sent last and when, until any Command Complete / Status
    in_flight: Option<(u16, Instant)>,
    /// The controller's supported commands (Read Local Supported Commands
    /// during HCI init); None: not read, everything is tried
    supported: Option<[u8; 64]>,
}

/// Rises of a Failed Contact Counter from `prev` to `now`: it counts packets
/// given up on in a row and starts over at 0 when one gets through, so a
/// lower reading is a restart and counts as `now` new ones
pub(crate) fn failed_contact_rises(prev: u16, now: u16) -> u64 {
    if now >= prev { u64::from(now - prev) } else { u64::from(now) }
}

/// The largest ACL packet type the features allow ("3-DH5", "2-DH3", "DH1")
pub fn best_packet(f: &RemoteFeatures) -> &'static str {
    if f.edr_3m() || f.edr_2m() {
        let slots = if f.edr_five_slot() {
            5
        } else if f.edr_three_slot() {
            3
        } else {
            1
        };
        return match (f.edr_3m(), slots) {
            (true, 5) => "3-DH5",
            (true, 3) => "3-DH3",
            (true, _) => "3-DH1",
            (false, 5) => "2-DH5",
            (false, 3) => "2-DH3",
            (false, _) => "2-DH1",
        };
    }
    if f.five_slot() {
        "DH5"
    } else if f.three_slot() {
        "DH3"
    } else {
        "DH1"
    }
}

impl LinkTracker {
    /// HCI starts (again): commands refused before may work with another
    /// controller
    pub fn reset(&mut self) {
        // Read during the init that just ended
        let supported = self.supported.take();
        *self = LinkTracker { supported, ..Default::default() };
    }

    fn listed(&self, read: LinkRead) -> bool {
        let (octet, bit) = read.supported_bit();
        self.command_supported(octet, bit)
    }

    /// Checks whether the controller's `HCI_Read_Local_Supported_Commands`
    /// 64-octet bitmap lists the command at `(octet, bit)` (Bluetooth Core
    /// Spec Vol 4, Part E, Section 6.27). Returns `true` if the bitmap has not
    /// been read yet.
    pub fn command_supported(&self, octet: usize, bit: u8) -> bool {
        if octet >= 64 || bit >= 8 {
            return false;
        }
        self.supported.is_none_or(|s| s[octet] & (1 << bit) != 0)
    }

    /// True if the controller supports `HCI_QoS_Setup` (`0x0807`, Octet 4, Bit 6)
    /// and has not refused it during this HCI session.
    pub fn supports_qos_setup(&self) -> bool {
        const HCI_OPCODE_QOS_SETUP: u16 = 0x0807;
        self.command_supported(4, 6) && !self.refused.contains(&HCI_OPCODE_QOS_SETUP)
    }

    /// True if the controller supports `HCI_Set_AFH_Host_Channel_Classification`
    /// (`0x0C3F`, Octet 12, Bit 1) and has not refused it during this HCI session.
    pub fn supports_set_afh_classification(&self) -> bool {
        self.command_supported(12, 1) && !self.refused.contains(&HCI_OPCODE_SET_AFH_HOST_CHANNEL_CLASSIFICATION)
    }

    /// True if the controller supports `HCI_Read_AFH_Channel_Map`
    /// (`0x1406`, Octet 15, Bit 6) and has not refused it during this HCI session.
    pub fn supports_read_afh_channel_map(&self) -> bool {
        self.command_supported(15, 6) && !self.refused.contains(&HCI_OPCODE_READ_AFH_CHANNEL_MAP)
    }

    /// Records an external HCI command (such as AFH or QoS) that the controller
    /// refused with `Unknown HCI Command` / `Unsupported Feature`, preventing
    /// repeated transmissions during the same HCI session.
    pub fn note_command_refused(&mut self, opcode: u16, status: u8) {
        self.refused(opcode, status);
    }

    /// A link came up (Connection Complete, success)
    pub fn connected(&mut self, stack: &Stack, handle: u16, addr: [u8; 6]) {
        let d =
            LinkDetails { central: stack.acl_role_central(handle), mode: Some(LinkMode::Active), ..Default::default() };
        self.links.insert(
            handle,
            Acl { addr, d, fcc_last: None, sniff_off: false, prefer_2dh5: false, clock_wanted: false, le: false },
        );
    }

    /// An LE link came up: its remote controller's version is read (LE
    /// Audio takes Qualcomm headsets apart, issue #799; LeCore keeps the
    /// answer)
    pub fn le_connected(&mut self, handle: u16, addr: [u8; 6]) {
        let d = LinkDetails::default();
        self.links.insert(
            handle,
            Acl { addr, d, fcc_last: None, sniff_off: false, prefer_2dh5: false, clock_wanted: false, le: true },
        );
        self.queue(LinkRead::RemoteVersion, handle);
    }

    pub fn disconnected(&mut self, handle: u16) {
        self.links.remove(&handle);
        self.reads.retain(|&(_, h)| h != handle);
    }

    /// A voice link (SCO/eSCO) on the ACL link `handle` ended: its packet
    /// types are set again, and with a stream to `resume` on it, sniff is
    /// refused already while that starts
    pub fn voice_link_ended(&mut self, handle: u16, resume: bool) {
        if self.links.contains_key(&handle) {
            self.queue(LinkRead::PacketTypes, handle);
            if resume {
                self.allow_sniff(handle, false);
            }
        }
    }

    /// A voice link to `addr` is up: sniff as the headphones like it
    pub fn voice_link_started(&mut self, addr: [u8; 6]) {
        if let Some(handle) = self.links.iter().find(|(_, acl)| acl.addr == addr && !acl.le).map(|(&h, _)| h) {
            self.allow_sniff(handle, true);
        }
    }

    fn allow_sniff(&mut self, handle: u16, allow: bool) {
        let Some(acl) = self.links.get(&handle) else { return };
        if acl.sniff_off != allow {
            return;
        }
        let (now, other) =
            if allow { (LinkRead::SniffOn, LinkRead::SniffOff) } else { (LinkRead::SniffOff, LinkRead::SniffOn) };
        // One still waiting for the other way never went out
        let before = self.reads.len();
        self.reads.retain(|&r| r != (other, handle));
        if self.reads.len() == before {
            self.queue(now, handle);
            if !self.reads.contains(&(now, handle)) {
                // The controller does not have the command
                return;
            }
        }
        if let Some(acl) = self.links.get_mut(&handle) {
            acl.sniff_off = !allow;
        }
    }

    /// The A2DP signaling channel is up on `handle`: what is read once per
    /// link
    pub fn a2dp_opened(&mut self, stack: &Stack, handle: u16) {
        let Some(acl) = self.links.get_mut(&handle) else { return };
        acl.d.encryption_key_size = stack.acl_encryption_key_size(handle);
        if acl.d.central.is_none() {
            acl.d.central = stack.acl_role_central(handle);
        }
        let version = acl.d.remote_version.is_none();
        let features = acl.d.remote_features.is_none();
        if version {
            self.queue(LinkRead::RemoteVersion, handle);
        }
        self.queue(LinkRead::SupervisionTimeout, handle);
        if features {
            stack.remote_features_query(handle);
        }
    }

    /// The stream started: the per-stream counts start over, and sniff is
    /// refused while it runs ([`LinkRead::SniffOff`])
    pub fn stream_started(&mut self, handle: Option<u16>) {
        if let Some(acl) = handle.and_then(|h| self.links.get_mut(&h)) {
            acl.d.role_changes = 0;
            acl.d.sniff_entries = 0;
            acl.d.failed_contacts_stream = 0;
        }
        if let Some(h) = handle {
            self.allow_sniff(h, false);
        }
    }

    /// Switches an active EDR 3 Mbps ACL link between robust `2-DH5`
    /// (π/4-DQPSK, `prefer_2dh5 = true`) and full `3-DH5` (`prefer_2dh5 = false`).
    /// Skipped on links whose remote features do not support EDR 3 Mbps
    /// (already `2-DH5`-only, e.g. Technics EAH-AZ80).
    pub fn set_prefer_2dh5(&mut self, handle: Option<u16>, prefer_2dh5: bool) {
        let Some(handle) = handle else { return };
        let Some(acl) = self.links.get(&handle) else { return };
        if acl.le {
            return;
        }
        if prefer_2dh5 && acl.d.remote_features.is_some_and(|f| !f.edr_3m()) {
            return;
        }
        if acl.prefer_2dh5 == prefer_2dh5 {
            return;
        }
        let (now, other) = if prefer_2dh5 {
            (LinkRead::PacketTypes2Dh5, LinkRead::PacketTypes)
        } else {
            (LinkRead::PacketTypes, LinkRead::PacketTypes2Dh5)
        };
        let before = self.reads.len();
        self.reads.retain(|&r| r != (other, handle));
        if self.reads.len() == before {
            self.queue(now, handle);
            if !self.reads.contains(&(now, handle)) {
                return;
            }
        }
        if let Some(acl) = self.links.get_mut(&handle) {
            acl.prefer_2dh5 = prefer_2dh5;
        }
    }

    /// The stream stopped (suspended, closed, or its link is going down):
    /// sniff as the headphones like it, and restore full ACL packet types
    pub fn stream_stopped(&mut self, handle: Option<u16>) {
        if let Some(h) = handle {
            self.allow_sniff(h, true);
            self.set_prefer_2dh5(Some(h), false);
        }
    }

    /// Queues a single lightweight link diagnostic read (`FailedContacts` or
    /// `LinkQuality`, plus `PiconetClock` if active) so active streaming never
    /// bursts multiple consecutive HCI control transfers onto BTstack's shared
    /// packet buffer.
    pub fn poll_single(&mut self, stack: &Stack, handle: u16, failed_contacts: bool) {
        if let Some(acl) = self.links.get_mut(&handle)
            && acl.d.encryption_key_size.is_none()
        {
            acl.d.encryption_key_size = stack.acl_encryption_key_size(handle);
        }
        if failed_contacts {
            self.queue(LinkRead::FailedContacts, handle);
        } else {
            self.queue(LinkRead::LinkQuality, handle);
        }
        if self.links.get(&handle).is_some_and(|acl| acl.clock_wanted) {
            self.queue(LinkRead::PiconetClock, handle);
        }
    }

    /// With each RSSI reading of the A2DP link: the polled readings, and the
    /// key size if BTstack did not have it before
    #[allow(dead_code)]
    pub fn poll(&mut self, stack: &Stack, handle: u16) {
        if let Some(acl) = self.links.get_mut(&handle)
            && acl.d.encryption_key_size.is_none()
        {
            acl.d.encryption_key_size = stack.acl_encryption_key_size(handle);
        }
        self.queue(LinkRead::FailedContacts, handle);
        self.queue(LinkRead::LinkQuality, handle);
        // Read again: the PC's clock and the controller's drift apart
        if self.links.get(&handle).is_some_and(|acl| acl.clock_wanted) {
            self.queue(LinkRead::PiconetClock, handle);
        }
    }

    /// The link `handle` may carry a source-timed stream (its sink offers
    /// aptX Adaptive): its piconet clock is read now and with each poll
    pub fn piconet_clock_wanted(&mut self, handle: u16) {
        let Some(acl) = self.links.get_mut(&handle) else { return };
        acl.clock_wanted = true;
        self.queue(LinkRead::PiconetClock, handle);
    }

    /// The controller cannot be asked for the piconet clock
    fn piconet_clock_unavailable(&self) -> bool {
        !self.listed(LinkRead::PiconetClock) || self.refused.contains(&HCI_OPCODE_READ_CLOCK)
    }

    fn queue(&mut self, read: LinkRead, handle: u16) {
        if self.listed(read) && !self.refused.contains(&read.opcode()) && !self.reads.contains(&(read, handle)) {
            self.reads.push_back((read, handle));
        }
    }

    /// Sends the next reading if the controller takes a command now (after
    /// each Command Complete / Status, and after queueing); true when one
    /// went out (its answer is due within [`COMMAND_TIMEOUT`])
    pub fn send_next(&mut self, stack: &Stack) -> bool {
        while let Some(&(read, handle)) = self.reads.front() {
            if !self.links.contains_key(&handle) {
                self.reads.pop_front();
                continue;
            }
            if !stack.can_send_command_now() {
                return false;
            }
            self.reads.pop_front();
            let status = read.send(stack, handle);
            if status == ERROR_CODE_SUCCESS {
                self.in_flight = Some((read.opcode(), Instant::now()));
                return true;
            }
            tracing::debug!("link details: {read:?} not sent (0x{status:02X})");
        }
        false
    }

    /// Our command still without any answer at `now`, [`COMMAND_TIMEOUT`]
    /// after it went out: counted as unsupported for this HCI session (not
    /// sent again until HCI starts over), its opcode returned once
    pub fn overdue(&mut self, now: Instant) -> Option<u16> {
        let (opcode, at) = self.in_flight?;
        if now.saturating_duration_since(at) < COMMAND_TIMEOUT {
            return None;
        }
        self.in_flight = None;
        tracing::warn!(
            "link details: no answer to command 0x{opcode:04X} in {} ms, not sent again",
            COMMAND_TIMEOUT.as_millis()
        );
        if !self.refused.contains(&opcode) {
            self.refused.push(opcode);
        }
        self.reads.retain(|&(r, _)| r.opcode() != opcode);
        Some(opcode)
    }

    /// How long our command still has before [`overdue`](Self::overdue)
    /// counts it: the run loop timer can fire a little before `Instant`
    /// says the time is up
    pub fn due_in(&self, now: Instant) -> Option<Duration> {
        let (_, at) = self.in_flight?;
        COMMAND_TIMEOUT.checked_sub(now.saturating_duration_since(at)).filter(|d| !d.is_zero())
    }

    /// A command the controller did not take: unknown ones are not sent
    /// again
    fn refused(&mut self, opcode: u16, status: u8) {
        if matches!(status, ERROR_CODE_UNKNOWN_HCI_COMMAND | ERROR_CODE_UNSUPPORTED_FEATURE_OR_PARAMETER_VALUE)
            && !self.refused.contains(&opcode)
        {
            tracing::info!("link details: the controller does not support command 0x{opcode:04X} (0x{status:02X})");
            self.refused.push(opcode);
            self.reads.retain(|&(r, _)| r.opcode() != opcode);
        }
    }

    fn ours(opcode: u16) -> bool {
        LinkRead::ALL.iter().any(|r| r.opcode() == opcode)
    }

    /// An HCI event; true when a link's details changed
    pub fn on_hci(&mut self, ev: u8, p: &[u8], streaming: bool) -> bool {
        // Any answer gives BTstack its slot back: one command is out at a
        // time, so it was ours or ours was answered before
        if matches!(ev, HCI_EVENT_COMMAND_COMPLETE | HCI_EVENT_COMMAND_STATUS) {
            self.in_flight = None;
        }
        match ev {
            HCI_EVENT_COMMAND_COMPLETE => {
                let (Some(opcode), Some(status)) = (le16(p, 3), u8_at(p, 5)) else { return false };
                if opcode == HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS {
                    if let (ERROR_CODE_SUCCESS, Some(bitmap)) = (status, p.get(6..70)) {
                        let mut s = [0u8; 64];
                        s.copy_from_slice(bitmap);
                        self.supported = Some(s);
                        let skipped: Vec<LinkRead> = LinkRead::ALL.into_iter().filter(|&r| !self.listed(r)).collect();
                        if !skipped.is_empty() {
                            tracing::info!("link details: the controller does not list {skipped:?}, not sent");
                        }
                        if !self.supports_qos_setup()
                            || !self.supports_set_afh_classification()
                            || !self.supports_read_afh_channel_map()
                        {
                            tracing::info!(
                                "link details: optional controller commands — qos_setup={}, set_afh_classification={}, read_afh_channel_map={}",
                                self.supports_qos_setup(),
                                self.supports_set_afh_classification(),
                                self.supports_read_afh_channel_map()
                            );
                        }
                    }
                    return false;
                }
                if !Self::ours(opcode) {
                    return false;
                }
                // Return parameters: status, handle, then the value
                let handle = le16(p, 6).map(|h| h & 0x0FFF);
                if status != ERROR_CODE_SUCCESS {
                    self.refused(opcode, status);
                }
                let ok = status == ERROR_CODE_SUCCESS;
                let Some(acl) = handle.and_then(|h| self.links.get_mut(&h)) else { return false };
                match opcode {
                    HCI_OPCODE_READ_FAILED_CONTACT_COUNTER => {
                        let v = le16(p, 8).filter(|_| ok);
                        let now = Instant::now();
                        if let Some(v) = v {
                            if let Some((prev, at)) = acl.fcc_last {
                                let rises = failed_contact_rises(prev, v);
                                acl.d.failed_contacts_stream += rises;
                                let secs = now.duration_since(at).as_secs_f64();
                                acl.d.failed_contacts_per_second = (secs > 0.0).then(|| rises as f64 / secs);
                            } else {
                                acl.d.failed_contacts_stream += u64::from(v);
                            }
                            tracing::trace!("link details: failed contacts {v}");
                        } else {
                            acl.d.failed_contacts_per_second = None;
                        }
                        acl.d.failed_contacts = v;
                        acl.fcc_last = v.map(|v| (v, now));
                    }
                    HCI_OPCODE_READ_CLOCK => {
                        // CLK[27:0] in 312.5 µs ticks, kept as the low 32
                        // bits of its µs (a time to play has 32). That
                        // value jumps where CLK wraps (every 23.3 h): the
                        // encoder takes the jump as a new time base
                        acl.d.piconet_clock = p.get(8..12).filter(|_| ok).map(|b| {
                            let ticks = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) & 0x0FFF_FFFF;
                            ((u64::from(ticks) * 625 / 2) as u32, Instant::now())
                        });
                    }
                    HCI_OPCODE_READ_LINK_QUALITY => {
                        acl.d.link_quality = u8_at(p, 8).filter(|_| ok);
                        tracing::trace!("link details: link quality {:?}", acl.d.link_quality);
                    }
                    HCI_OPCODE_READ_LINK_SUPERVISION_TIMEOUT => {
                        acl.d.supervision_timeout_slots = le16(p, 8).filter(|_| ok);
                        tracing::debug!(
                            "link details: supervision timeout {:?} slots",
                            acl.d.supervision_timeout_slots
                        );
                    }
                    _ => return false,
                }
                true
            }
            HCI_EVENT_COMMAND_STATUS => {
                // Read Remote Version answers with an event later; a refusal
                // comes as the status
                if let (Some(status), Some(opcode)) = (u8_at(p, 2), le16(p, 4))
                    && status != ERROR_CODE_SUCCESS
                    && Self::ours(opcode)
                {
                    self.refused(opcode, status);
                }
                false
            }
            HCI_EVENT_READ_REMOTE_VERSION_INFORMATION_COMPLETE => {
                let (Some(status), Some(handle), Some(lmp_version), Some(company_id), Some(lmp_subversion)) =
                    (u8_at(p, 2), le16(p, 3), u8_at(p, 5), le16(p, 6), le16(p, 8))
                else {
                    return false;
                };
                let Some(acl) = self.links.get_mut(&(handle & 0x0FFF)) else { return false };
                if status != ERROR_CODE_SUCCESS {
                    tracing::debug!("link details: remote version not read (0x{status:02X})");
                    return false;
                }
                acl.d.remote_version = Some(RemoteVersion { lmp_version, company_id, lmp_subversion });
                if acl.le {
                    // Logged by LeCore, without the address
                    return false;
                }
                tracing::info!(
                    "remote controller of {}: company 0x{company_id:04X} ({}), LMP version {lmp_version}, subversion 0x{lmp_subversion:04X}",
                    addr_str(&acl.addr),
                    crate::chips::company_name(company_id).unwrap_or("unknown")
                );
                true
            }
            HCI_EVENT_READ_REMOTE_SUPPORTED_FEATURES_COMPLETE => {
                let (Some(status), Some(handle), Some(bytes)) = (u8_at(p, 2), le16(p, 3), p.get(5..13)) else {
                    return false;
                };
                let Some(acl) = self.links.get_mut(&(handle & 0x0FFF)) else { return false };
                if status != ERROR_CODE_SUCCESS {
                    return false;
                }
                let mut raw = [0u8; 8];
                raw.copy_from_slice(bytes);
                let f = RemoteFeatures(raw);
                acl.d.remote_features = Some(f);
                tracing::info!(
                    "remote features of {}: {raw:02X?} (EDR 2 Mbps {}, 3 Mbps {}, largest packet {})",
                    addr_str(&acl.addr),
                    f.edr_2m(),
                    f.edr_3m(),
                    best_packet(&f)
                );
                true
            }
            HCI_EVENT_ROLE_CHANGE => {
                let (Some(status), Some(addr), Some(role)) = (u8_at(p, 2), addr_at(p, 3), u8_at(p, 9)) else {
                    return false;
                };
                if status != ERROR_CODE_SUCCESS {
                    tracing::debug!("role change of {} failed (0x{status:02X})", addr_str(&addr));
                    return false;
                }
                let Some((&handle, acl)) = self.links.iter_mut().find(|(_, a)| a.addr == addr && !a.le) else {
                    return false;
                };
                let central = role == 0;
                if acl.d.central != Some(central) {
                    acl.d.role_changes += 1;
                    // The piconet is the other device's now, and so is its
                    // clock: the reading is of the old one
                    acl.d.piconet_clock = None;
                }
                acl.d.central = Some(central);
                let read_clock = acl.clock_wanted && acl.d.piconet_clock.is_none();
                tracing::info!(
                    "role change: {} with {}",
                    if central { "central" } else { "peripheral" },
                    addr_str(&addr)
                );
                if read_clock {
                    self.queue(LinkRead::PiconetClock, handle);
                }
                true
            }
            HCI_EVENT_CONNECTION_PACKET_TYPE_CHANGED => {
                let (Some(status), Some(handle), Some(types)) = (u8_at(p, 2), le16(p, 3), le16(p, 5)) else {
                    return false;
                };
                tracing::info!("ACL packet types of 0x{:04x}: 0x{types:04x} (status 0x{status:02X})", handle & 0x0FFF);
                false
            }
            HCI_EVENT_QOS_SETUP_COMPLETE => {
                let (Some(status), Some(handle), Some(service)) = (u8_at(p, 2), le16(p, 3), u8_at(p, 6)) else {
                    return false;
                };
                let latency_us = p.get(15..19).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])).unwrap_or(0);
                tracing::info!(
                    "ACL QoS setup of 0x{:04x}: status 0x{status:02X}, service_type {service}, latency {latency_us} us",
                    handle & 0x0FFF
                );
                false
            }
            HCI_EVENT_MAX_SLOTS_CHANGED => {
                let (Some(handle), Some(slots)) = (le16(p, 2), u8_at(p, 4)) else { return false };
                tracing::debug!("ACL link 0x{:04x}: up to {slots}-slot packets", handle & 0x0FFF);
                false
            }
            HCI_EVENT_MODE_CHANGE => {
                let (Some(status), Some(handle), Some(mode), Some(interval)) =
                    (u8_at(p, 2), le16(p, 3), u8_at(p, 5), le16(p, 6))
                else {
                    return false;
                };
                if status != ERROR_CODE_SUCCESS {
                    return false;
                }
                let Some(acl) = self.links.get_mut(&(handle & 0x0FFF)) else { return false };
                let mode = LinkMode::from_hci(mode);
                if mode == Some(LinkMode::Sniff) && acl.d.mode != Some(LinkMode::Sniff) {
                    acl.d.sniff_entries += 1;
                }
                acl.d.mode = mode;
                acl.d.sniff_interval_slots = (mode == Some(LinkMode::Sniff)).then_some(interval);
                let line = format!("mode change of {}: {mode:?}, interval {interval} slots", addr_str(&acl.addr));
                if streaming {
                    tracing::info!("{line}");
                } else {
                    tracing::debug!("{line}");
                }
                true
            }
            HCI_EVENT_LINK_SUPERVISION_TIMEOUT_CHANGED => {
                let (Some(handle), Some(timeout)) = (le16(p, 2), le16(p, 4)) else { return false };
                let Some(acl) = self.links.get_mut(&(handle & 0x0FFF)) else { return false };
                acl.d.supervision_timeout_slots = Some(timeout);
                tracing::debug!("link details: supervision timeout changed to {timeout} slots");
                true
            }
            _ => false,
        }
    }

    /// The remote device's features on the link `handle`, once read
    pub fn features(&self, handle: u16) -> Option<RemoteFeatures> {
        self.links.get(&handle).and_then(|a| a.d.remote_features)
    }

    /// Puts the details of `a2dp` (the A2DP link's handle) into the stats;
    /// nothing without it
    pub fn publish(&self, stats: &LinkStats, a2dp: Option<u16>) {
        let mut d = a2dp.and_then(|h| self.links.get(&h)).map(|a| a.d.clone()).unwrap_or_default();
        d.piconet_clock_unavailable = self.piconet_clock_unavailable();
        stats.set_link(d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_contacts_start_over_after_a_packet_gets_through() {
        assert_eq!(failed_contact_rises(0, 0), 0);
        assert_eq!(failed_contact_rises(2, 5), 3);
        // Reset to 0 by a packet that got through, then 1 more given up
        assert_eq!(failed_contact_rises(5, 1), 1);
    }

    #[test]
    fn largest_packet_by_features() {
        let f = |b0: u8, b3: u8, b4: u8, b5: u8| RemoteFeatures([b0, 0, 0, b3, b4, b5, 0, 0]);
        assert_eq!(best_packet(&f(0x03, 0x06, 0x80, 0x01)), "3-DH5");
        assert_eq!(best_packet(&f(0x03, 0x02, 0x80, 0x01)), "2-DH5");
        assert_eq!(best_packet(&f(0x03, 0x06, 0x80, 0x00)), "3-DH3");
        assert_eq!(best_packet(&f(0x03, 0x04, 0x00, 0x00)), "3-DH1");
        assert_eq!(best_packet(&f(0x03, 0x00, 0x00, 0x00)), "DH5");
        assert_eq!(best_packet(&f(0x01, 0x00, 0x00, 0x00)), "DH3");
        assert_eq!(best_packet(&f(0x00, 0x00, 0x00, 0x00)), "DH1");
    }

    fn tracker_with(handle: u16, addr: [u8; 6]) -> LinkTracker {
        let mut t = LinkTracker::default();
        let d = LinkDetails { central: Some(true), mode: Some(LinkMode::Active), ..Default::default() };
        t.links.insert(
            handle,
            Acl { addr, d, fcc_last: None, sniff_off: false, prefer_2dh5: false, clock_wanted: false, le: false },
        );
        t
    }

    fn command_complete(opcode: u16, ret: &[u8]) -> Vec<u8> {
        let mut p = vec![HCI_EVENT_COMMAND_COMPLETE, (3 + ret.len()) as u8, 1];
        p.extend_from_slice(&opcode.to_le_bytes());
        p.extend_from_slice(ret);
        p
    }

    #[test]
    fn readings_and_refusals() {
        let mut t = tracker_with(0x0B, [1, 2, 3, 4, 5, 6]);
        let lq = command_complete(HCI_OPCODE_READ_LINK_QUALITY, &[0, 0x0B, 0, 200]);
        assert!(t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &lq, true));
        assert_eq!(t.links[&0x0B].d.link_quality, Some(200));
        // The controller does not know the command: None, never asked again
        let fcc = command_complete(HCI_OPCODE_READ_FAILED_CONTACT_COUNTER, &[0x01, 0x0B, 0, 0, 0]);
        t.reads.push_back((LinkRead::FailedContacts, 0x0B));
        assert!(t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &fcc, true));
        assert_eq!(t.links[&0x0B].d.failed_contacts, None);
        assert!(t.reads.is_empty());
        t.queue(LinkRead::FailedContacts, 0x0B);
        t.queue(LinkRead::LinkQuality, 0x0B);
        assert_eq!(t.reads, [(LinkRead::LinkQuality, 0x0B)]);
        // Another controller after HCI starts over
        t.reset();
        t.queue(LinkRead::FailedContacts, 0x0B);
        assert_eq!(t.reads.len(), 1);
    }

    #[test]
    fn piconet_clock_reading_is_per_handle() {
        let mut t = tracker_with(0x0b, [1; 6]);
        let packet = command_complete(HCI_OPCODE_READ_CLOCK, &[0, 0x0b, 0, 3, 0, 0, 0, 0, 0]);
        assert!(t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &packet, false));
        assert_eq!(t.links[&0x0b].d.piconet_clock.unwrap().0, 937);
        t.disconnected(0x0b);
        assert!(!t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &packet, false));
    }

    #[test]
    fn the_piconet_clock_is_read_again_with_each_poll_and_after_a_role_change() {
        let addr = [1, 2, 3, 4, 5, 6];
        let mut t = tracker_with(0x0B, addr);
        let clock = (LinkRead::PiconetClock, 0x0B);
        // Not for a link that carries no source-timed stream
        let mut role = vec![HCI_EVENT_ROLE_CHANGE, 8, 0];
        role.extend_from_slice(&[6, 5, 4, 3, 2, 1]);
        role.push(1);
        assert!(t.on_hci(HCI_EVENT_ROLE_CHANGE, &role, false));
        assert!(!t.reads.contains(&clock));
        t.piconet_clock_wanted(0x0B);
        assert_eq!(t.reads.iter().filter(|&&r| r == clock).count(), 1);
        t.reads.clear();
        let answer = command_complete(HCI_OPCODE_READ_CLOCK, &[0, 0x0B, 0, 3, 0, 0, 0, 0, 0]);
        assert!(t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &answer, false));
        assert!(t.links[&0x0B].d.piconet_clock.is_some());
        // The other device's piconet now: the reading goes, another is asked for
        role[9] = 0;
        assert!(t.on_hci(HCI_EVENT_ROLE_CHANGE, &role, false));
        assert_eq!(t.links[&0x0B].d.piconet_clock, None);
        assert!(t.reads.contains(&clock));
    }

    #[test]
    fn a_controller_without_read_clock_says_so() {
        let stats = LinkStats::default();
        let mut t = tracker_with(0x0B, [1; 6]);
        t.publish(&stats, Some(0x0B));
        assert!(!stats.link().piconet_clock_unavailable);
        // Not in its supported commands
        t.supported = Some([0; 64]);
        t.piconet_clock_wanted(0x0B);
        assert!(t.reads.is_empty());
        t.publish(&stats, Some(0x0B));
        assert!(stats.link().piconet_clock_unavailable);
        // Listed, but refused as unknown
        t.supported = None;
        let refusal = command_complete(HCI_OPCODE_READ_CLOCK, &[ERROR_CODE_UNKNOWN_HCI_COMMAND]);
        t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &refusal, false);
        t.publish(&stats, Some(0x0B));
        assert!(stats.link().piconet_clock_unavailable);
    }

    #[test]
    fn commands_the_controller_does_not_list_are_not_sent() {
        let mut t = tracker_with(0x0B, [1; 6]);
        // Supported commands: Read Remote Version and Link Quality only
        let mut bitmap = [0u8; 64];
        bitmap[2] = 0x80;
        bitmap[15] = 0x10;
        let mut ret = vec![0];
        ret.extend_from_slice(&bitmap);
        let p = command_complete(HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS, &ret);
        assert!(!t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &p, false));
        // Kept over the reset when HCI is up
        t.reset();
        for r in LinkRead::ALL {
            t.queue(r, 0x0B);
        }
        assert_eq!(t.reads, [(LinkRead::LinkQuality, 0x0B), (LinkRead::RemoteVersion, 0x0B)]);
    }

    #[test]
    fn packet_types_are_set_again_after_a_voice_link() {
        let mut t = tracker_with(0x0B, [1; 6]);
        // Only for a link we know, once while queued
        t.voice_link_ended(0x0C, false);
        assert!(t.reads.is_empty());
        t.voice_link_ended(0x0B, false);
        t.voice_link_ended(0x0B, false);
        assert_eq!(t.reads, [(LinkRead::PacketTypes, 0x0B)]);
        // A controller without the command: never sent again
        t.reads.clear();
        let mut p = vec![HCI_EVENT_COMMAND_STATUS, 4, 0x01, 1];
        p.extend_from_slice(&HCI_OPCODE_CHANGE_CONNECTION_PACKET_TYPE.to_le_bytes());
        assert!(!t.on_hci(HCI_EVENT_COMMAND_STATUS, &p, true));
        t.voice_link_ended(0x0B, false);
        assert!(t.reads.is_empty());
    }

    #[test]
    fn sniff_is_refused_while_a_stream_runs() {
        let mut t = tracker_with(0x0B, [1; 6]);
        // Nothing to take back while no stream has run
        t.stream_stopped(Some(0x0B));
        assert!(t.reads.is_empty());
        t.stream_started(Some(0x0B));
        t.stream_started(Some(0x0B));
        assert_eq!(t.reads, [(LinkRead::SniffOff, 0x0B)]);
        // Sent, then the stream stops
        t.reads.clear();
        t.stream_stopped(Some(0x0B));
        t.stream_stopped(Some(0x0B));
        assert_eq!(t.reads, [(LinkRead::SniffOn, 0x0B)]);
        // The next stream starts before that went out (a codec change): neither
        t.stream_started(Some(0x0B));
        assert!(t.reads.is_empty());
        // ... and sniff stays refused: nothing more to send for it
        t.stream_started(Some(0x0B));
        assert!(t.reads.is_empty());
        // No link, or another one: nothing
        t.stream_stopped(None);
        t.stream_started(Some(0x0C));
        assert!(t.reads.is_empty());
    }

    #[test]
    fn sniff_is_refused_from_a_voice_link_until_the_stream_stops() {
        let mut t = tracker_with(0x0B, [1; 6]);
        t.voice_link_ended(0x0B, true);
        t.voice_link_ended(0x0B, true);
        assert_eq!(t.reads, [(LinkRead::PacketTypes, 0x0B), (LinkRead::SniffOff, 0x0B)]);
        // Sent, then the stream starts: still refused, until it stops
        t.reads.clear();
        t.stream_started(Some(0x0B));
        assert!(t.reads.is_empty());
        t.stream_stopped(Some(0x0B));
        assert_eq!(t.reads, [(LinkRead::SniffOn, 0x0B)]);
        // The next voice link opens before the refusal went out: neither
        t.reads.clear();
        t.voice_link_ended(0x0B, true);
        t.voice_link_started([1; 6]);
        assert_eq!(t.reads, [(LinkRead::PacketTypes, 0x0B)]);
        t.reads.clear();
        // Sent, then another voice link instead of the stream
        t.voice_link_ended(0x0B, true);
        t.reads.clear();
        t.voice_link_started([2; 6]);
        assert!(t.reads.is_empty());
        t.voice_link_started([1; 6]);
        assert_eq!(t.reads, [(LinkRead::SniffOn, 0x0B)]);
        // A voice link with no stream to resume: sniff stays allowed
        t.reads.clear();
        t.voice_link_ended(0x0B, false);
        assert_eq!(t.reads, [(LinkRead::PacketTypes, 0x0B)]);
        // A controller without the command
        t.reads.clear();
        let p = command_complete(HCI_OPCODE_WRITE_LINK_POLICY_SETTINGS, &[0x01, 0x0B, 0x00]);
        assert!(!t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &p, true));
        t.voice_link_ended(0x0B, true);
        t.stream_started(Some(0x0B));
        assert_eq!(t.reads, [(LinkRead::PacketTypes, 0x0B)]);
    }

    #[test]
    fn an_unanswered_command_counts_as_unsupported() {
        let mut t = tracker_with(0x0B, [1; 6]);
        let sent = Instant::now();
        t.in_flight = Some((HCI_OPCODE_READ_REMOTE_VERSION_INFORMATION, sent));
        t.reads.push_back((LinkRead::LinkQuality, 0x0B));
        assert_eq!(t.overdue(sent + COMMAND_TIMEOUT / 2), None);
        // A timer that fired early waits for the rest
        let early = sent + COMMAND_TIMEOUT - Duration::from_micros(300);
        assert_eq!(t.overdue(early), None);
        assert_eq!(t.due_in(early), Some(Duration::from_micros(300)));
        assert_eq!(t.due_in(sent + COMMAND_TIMEOUT), None);
        assert_eq!(t.overdue(sent + COMMAND_TIMEOUT), Some(HCI_OPCODE_READ_REMOTE_VERSION_INFORMATION));
        assert_eq!(t.due_in(sent + COMMAND_TIMEOUT), None);
        // Once only, the other readings stay queued, never asked again
        assert_eq!(t.overdue(sent + COMMAND_TIMEOUT * 2), None);
        assert_eq!(t.reads, [(LinkRead::LinkQuality, 0x0B)]);
        t.queue(LinkRead::RemoteVersion, 0x0B);
        assert_eq!(t.reads.len(), 1);
        // Answered in time: nothing overdue
        t.in_flight = Some((HCI_OPCODE_READ_LINK_QUALITY, sent));
        let lq = command_complete(HCI_OPCODE_READ_LINK_QUALITY, &[0, 0x0B, 0, 200]);
        t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &lq, true);
        assert_eq!(t.overdue(sent + COMMAND_TIMEOUT * 2), None);
        // A new HCI session tries it again
        t.reset();
        t.queue(LinkRead::RemoteVersion, 0x0B);
        assert_eq!(t.reads, [(LinkRead::RemoteVersion, 0x0B)]);
    }

    #[test]
    fn failed_contacts_add_up_per_stream() {
        let mut t = tracker_with(0x0B, [1, 2, 3, 4, 5, 6]);
        let read = |t: &mut LinkTracker, v: u16| {
            let p = command_complete(HCI_OPCODE_READ_FAILED_CONTACT_COUNTER, &[0, 0x0B, 0, v as u8, (v >> 8) as u8]);
            t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &p, true);
        };
        read(&mut t, 0);
        read(&mut t, 3);
        read(&mut t, 1);
        assert_eq!(t.links[&0x0B].d.failed_contacts, Some(1));
        assert_eq!(t.links[&0x0B].d.failed_contacts_stream, 4);
        t.stream_started(Some(0x0B));
        assert_eq!(t.links[&0x0B].d.failed_contacts_stream, 0);
    }

    #[test]
    fn an_le_link_has_its_remote_version_read_and_stays_apart() {
        // A dual-mode headset: its classic link and its LE link, same address
        let addr = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        let mut t = tracker_with(0x0B, addr);
        t.le_connected(0x40, addr);
        assert_eq!(t.reads.iter().copied().collect::<Vec<_>>(), [(LinkRead::RemoteVersion, 0x40)]);
        // Kept, not published (the LE core keeps and logs it)
        let v = [HCI_EVENT_READ_REMOTE_VERSION_INFORMATION_COMPLETE, 8, 0, 0x40, 0, 12, 0x1D, 0x00, 0x34, 0x12];
        assert!(!t.on_hci(v[0], &v, false));
        assert_eq!(t.links[&0x40].d.remote_version.unwrap().company_id, 0x001D);
        assert!(t.links[&0x0B].d.remote_version.is_none());
        // The address means the classic link
        let mut r = vec![HCI_EVENT_ROLE_CHANGE, 8, 0];
        r.extend(addr.iter().rev());
        r.push(1);
        assert!(t.on_hci(r[0], &r, true));
        assert_eq!((t.links[&0x0B].d.central, t.links[&0x40].d.central), (Some(false), None));
        t.disconnected(0x40);
        assert!(!t.links.contains_key(&0x40));
    }

    #[test]
    fn remote_chip_role_and_mode() {
        let addr = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        let mut t = tracker_with(0x0B, addr);
        // Status, handle, LMP version 12, Airoha, subversion 0x1234
        let v = [HCI_EVENT_READ_REMOTE_VERSION_INFORMATION_COMPLETE, 8, 0, 0x0B, 0, 12, 0x94, 0x00, 0x34, 0x12];
        assert!(t.on_hci(v[0], &v, false));
        let rv = t.links[&0x0B].d.remote_version.unwrap();
        assert_eq!((rv.lmp_version, rv.company_id, rv.lmp_subversion), (12, 0x0094, 0x1234));
        let f = [HCI_EVENT_READ_REMOTE_SUPPORTED_FEATURES_COMPLETE, 11, 0, 0x0B, 0, 0x03, 0, 0, 0x06, 0x80, 0x01, 0, 0];
        assert!(t.on_hci(f[0], &f, false));
        assert_eq!(best_packet(&t.links[&0x0B].d.remote_features.unwrap()), "3-DH5");
        // Role Change carries the address (little-endian on the wire)
        let mut r = vec![HCI_EVENT_ROLE_CHANGE, 8, 0];
        r.extend(addr.iter().rev());
        r.push(1);
        assert!(t.on_hci(r[0], &r, true));
        assert_eq!((t.links[&0x0B].d.central, t.links[&0x0B].d.role_changes), (Some(false), 1));
        // Sniff at 800 slots, then active
        let m = |mode: u8| [HCI_EVENT_MODE_CHANGE, 6, 0, 0x0B, 0, mode, 0x20, 0x03];
        assert!(t.on_hci(HCI_EVENT_MODE_CHANGE, &m(2), true));
        assert_eq!(t.links[&0x0B].d.sniff_interval_slots, Some(800));
        t.on_hci(HCI_EVENT_MODE_CHANGE, &m(0), true);
        t.on_hci(HCI_EVENT_MODE_CHANGE, &m(2), true);
        assert_eq!(t.links[&0x0B].d.sniff_entries, 2);
        assert_eq!(t.links[&0x0B].d.mode, Some(LinkMode::Sniff));
        let lsto = [HCI_EVENT_LINK_SUPERVISION_TIMEOUT_CHANGED, 4, 0x0B, 0, 0x80, 0x0C];
        assert!(t.on_hci(lsto[0], &lsto, true));
        assert_eq!(t.links[&0x0B].d.supervision_timeout_slots, Some(0x0C80));
        // Another link's events leave it alone
        let other = [HCI_EVENT_MODE_CHANGE, 6, 0, 0x0C, 0, 0, 0, 0];
        assert!(!t.on_hci(other[0], &other, true));
    }

    #[test]
    fn publishes_the_a2dp_link_only() {
        let t = &mut tracker_with(0x0B, [1; 6]);
        let stats = LinkStats::default();
        t.publish(&stats, Some(0x0B));
        assert_eq!(stats.link().central, Some(true));
        t.publish(&stats, None);
        assert_eq!(stats.link(), LinkDetails::default());
    }

    #[test]
    fn prefer_2dh5_applies_only_to_edr3m_links_and_restores_on_stop() {
        let mut t = tracker_with(0x0B, [1; 6]);
        // 3-DH5 capable link (WH-1000XM4 / Emberton II)
        t.links.get_mut(&0x0B).unwrap().d.remote_features = Some(RemoteFeatures([0x03, 0, 0, 0x06, 0x80, 0x01, 0, 0]));
        t.set_prefer_2dh5(Some(0x0B), true);
        t.set_prefer_2dh5(Some(0x0B), true); // deduplicated
        assert_eq!(t.reads, [(LinkRead::PacketTypes2Dh5, 0x0B)]);
        t.reads.clear();
        // Stopping stream restores full packet types
        t.stream_stopped(Some(0x0B));
        assert_eq!(t.reads, [(LinkRead::PacketTypes, 0x0B)]);

        // 2-DH5-only link (edr_3m == false): no redundant command sent
        let mut t2 = tracker_with(0x0C, [2; 6]);
        t2.links.get_mut(&0x0C).unwrap().d.remote_features = Some(RemoteFeatures([0x03, 0, 0, 0x02, 0x80, 0x01, 0, 0]));
        t2.set_prefer_2dh5(Some(0x0C), true);
        assert!(t2.reads.is_empty());
    }

    #[test]
    fn qos_and_afh_commands_are_gated_on_supported_commands_bitmap() {
        let mut t = LinkTracker::default();
        // Before Read Local Supported Commands completes, optional commands default allowed
        assert!(t.supports_qos_setup());
        assert!(t.supports_set_afh_classification());
        assert!(t.supports_read_afh_channel_map());

        // Bitmap with all 64 octets zeroed -> QoS & both AFH commands are gated off
        let mut ret = vec![0u8; 65]; // status=0 + 64-byte bitmap
        let cc_none = command_complete(HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS, &ret);
        t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &cc_none, false);
        assert!(!t.supports_qos_setup());
        assert!(!t.supports_set_afh_classification());
        assert!(!t.supports_read_afh_channel_map());

        // Set exact spec bits: QoS Setup (4, 6), Set AFH (12, 1), Read AFH Map (15, 6)
        ret[1 + 4] |= 1 << 6;
        ret[1 + 12] |= 1 << 1;
        ret[1 + 15] |= 1 << 6;
        let cc_all = command_complete(HCI_OPCODE_READ_LOCAL_SUPPORTED_COMMANDS, &ret);
        t.on_hci(HCI_EVENT_COMMAND_COMPLETE, &cc_all, false);
        assert!(t.supports_qos_setup());
        assert!(t.supports_set_afh_classification());
        assert!(t.supports_read_afh_channel_map());

        // Controller refusal (0x01 Unknown HCI Command) disables subsequent sends
        t.note_command_refused(HCI_OPCODE_SET_AFH_HOST_CHANNEL_CLASSIFICATION, ERROR_CODE_UNKNOWN_HCI_COMMAND);
        assert!(!t.supports_set_afh_classification());
        assert!(t.supports_read_afh_channel_map());
        assert!(t.supports_qos_setup());
    }
}
