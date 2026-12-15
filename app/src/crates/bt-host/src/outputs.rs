//! More headphones (developer mode): further A2DP source connections beside
//! the stream's, so Windows audio plays on several headphones at once.
//!
//! The stream's own connection stays in [`crate::app::HostApp`] as before;
//! each further headphone has a slot here (at most [`MAX_OUTPUTS`]) with its
//! own AVDTP connection, its own set of source endpoints, media queue and
//! [`LinkStats`]. The core encodes for each one on its own thread and queues
//! the packets ([`BtHost::output_media_sink`]); the BTstack thread sends
//! them as each connection can take them.
//!
//! Endpoints: one local endpoint serves one AVDTP connection, so each slot
//! has its own set (codec::caps::local_endpoints again), created at the
//! slot's first use in a stack. A set stays out of BTstack's list except for
//! the endpoint its headphone is configured on: the stream's headphones, and
//! a device that discovers the PC's endpoints, never see them.
//!
//! Events: every A2DP and AVDTP event carries its connection's cid at byte
//! 3; the ones of a slot's connection come here and never reach the
//! stream's handling. The A2DP sink tool's rule (a connection a device
//! opens is the tool's) leaves these alone: BlueCaster opens them.
//!
//! No AVRCP or HFP of their own: the headphones keep their own volume, and
//! the stream's headphones keep the buttons, the battery and the voice link.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use btstack_sys::consts::*;
use btstack_sys::{AclState, AvdtpState, Remote, Stack};
use codec::CodecKind;
use codec::caps::{AacCapabilities, Configuration, RemoteCaps, SbcCapabilities};

use crate::events::{addr_at, addr_str, hci_error_string, le16, le24, subevent, u8_at};
use crate::media::{MediaPacket, MediaSink, RTP_HEADER_SIZE, StreamingFlag};
use crate::stats::LinkStats;
use crate::{BtHost, ConfigureError, ConnectFailure};

/// Further headphones beside the stream's at most
pub const MAX_OUTPUTS: usize = 3;
/// The source's endpoints take slots 0..12, the A2DP sink tool's 12..21
const FIRST_SLOT: usize = 21;
/// Endpoints of one set (codec::caps::local_endpoints, at most 12)
const SLOTS_PER_OUTPUT: usize = 12;
const L2CAP_HEADER_SIZE: usize = 4;
const AVDTP_SI_SET_CONFIGURATION: u8 = 0x03;
const AVDTP_SI_START: u8 = 0x07;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(25);
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
const JOB_TIMEOUT: Duration = Duration::from_secs(5);

/// A further headphone's connection as the core sees it
#[derive(Debug, Clone, Default)]
pub struct OutputLink {
    /// The slot is in use (connecting or connected)
    pub used: bool,
    /// The capability discovery ended: Ok, or why the connection failed
    pub connect_done: Option<Result<(), ConnectFailure>>,
    pub caps: RemoteCaps,
    /// SET_CONFIGURATION answered: the stream is open, or refused
    pub stream_done: Option<bool>,
    /// START answered
    pub start_done: Option<bool>,
    /// Media payload size of the open stream
    pub mtu: u16,
    pub connected: bool,
    pub streaming: bool,
    /// The connection closed after it was up (released, or the link lost)
    pub closed: bool,
}

/// What the core and the BTstack thread share of the slots
#[derive(Debug, Default)]
pub struct OutputsShared {
    slots: Mutex<[OutputLink; MAX_OUTPUTS]>,
    cv: Condvar,
}

impl OutputsShared {
    fn lock(&self) -> MutexGuard<'_, [OutputLink; MAX_OUTPUTS]> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, i: usize, f: impl FnOnce(&mut OutputLink)) {
        f(&mut self.lock()[i]);
        self.cv.notify_all();
    }

    /// The slot's state now
    pub fn get(&self, i: usize) -> OutputLink {
        self.lock().get(i).cloned().unwrap_or_default()
    }

    /// Waits until `done` holds for slot `i`; false at the timeout
    fn wait(&self, i: usize, timeout: Duration, done: impl Fn(&OutputLink) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        let mut s = self.lock();
        loop {
            if done(&s[i]) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            s = self.cv.wait_timeout(s, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// One further headphone on the BTstack thread
struct Output {
    addr: [u8; 6],
    a2dp_cid: u16,
    avrcp_cid: u16,
    acl: Option<u16>,
    local_seid: u8,
    /// The endpoint slot listed for it, while one is
    listed: Option<usize>,
    caps: RemoteCaps,
    sep_sinks: u8,
    sep_sinks_in_use: u8,
    streaming: bool,
    can_send_requested: bool,
    /// The link goes down once the connection is released (removed)
    drop_link: bool,
    media: rtrb::Consumer<MediaPacket>,
    media_streaming: StreamingFlag,
    stats: Arc<LinkStats>,
}

impl Output {
    fn set_streaming(&mut self, on: bool) {
        if on && !self.streaming {
            // Packets queued before the start are stale
            let stale = self.media.slots();
            if stale > 0
                && let Ok(chunk) = self.media.read_chunk(stale)
            {
                chunk.commit_all();
            }
            self.stats.queue_depth.store(0, Ordering::Relaxed);
            self.stats.queue_wait_ms.store(0, Ordering::Relaxed);
        }
        self.streaming = on;
        self.media_streaming.store(on, Ordering::Release);
        if !on {
            self.can_send_requested = false;
        }
    }
}

/// The slots on the BTstack thread ([`crate::app::HostApp::outputs`])
#[derive(Default)]
pub(crate) struct Outputs {
    pub shared: Arc<OutputsShared>,
    slots: [Option<Output>; MAX_OUTPUTS],
    /// Each slot's endpoints by codec (local SEID, endpoint slot), once
    /// created in this stack
    endpoints: [HashMap<CodecKind, (u8, usize)>; MAX_OUTPUTS],
}

impl Outputs {
    pub fn new(shared: Arc<OutputsShared>) -> Outputs {
        Outputs { shared, ..Default::default() }
    }

    fn index_of_cid(&self, cid: u16) -> Option<usize> {
        (cid != 0).then(|| self.slots.iter().position(|o| o.as_ref().is_some_and(|o| o.a2dp_cid == cid))).flatten()
    }

    /// The A2DP / AVDTP connection `cid` is a further headphone's
    pub fn owns(&self, cid: u16) -> bool {
        self.index_of_cid(cid).is_some()
    }

    /// The ACL link `handle` is a further headphone's
    pub fn owns_acl(&self, handle: u16) -> bool {
        self.slots.iter().flatten().any(|o| o.acl == Some(handle & 0x0FFF))
    }

    /// The slot's endpoints, created at its first use in this stack and
    /// taken out of BTstack's list at once
    fn ensure_endpoints(&mut self, stack: &Stack, i: usize) {
        if !self.endpoints[i].is_empty() {
            return;
        }
        for (n, ep) in codec::caps::local_endpoints().iter().enumerate().take(SLOTS_PER_OUTPUT) {
            let slot = FIRST_SLOT + i * SLOTS_PER_OUTPUT + n;
            match stack.create_stream_endpoint(slot, ep.codec_type, &ep.caps, &ep.config) {
                Some(seid) => {
                    stack.source_endpoint_listed(slot, false);
                    self.endpoints[i].insert(ep.kind, (seid, slot));
                }
                None => {
                    tracing::warn!("more headphones: the {} endpoint of output {} did not register", ep.kind, i + 1)
                }
            }
        }
        tracing::debug!("more headphones: {} endpoints for output {}", self.endpoints[i].len(), i + 1);
    }

    /// Opens the A2DP connection of slot `i` to `addr`
    pub fn open(
        &mut self,
        stack: &Stack,
        i: usize,
        addr: [u8; 6],
        media: rtrb::Consumer<MediaPacket>,
        media_streaming: StreamingFlag,
        stats: Arc<LinkStats>,
    ) -> Result<(), u8> {
        if i >= MAX_OUTPUTS || self.slots[i].is_some() {
            return Err(ERROR_CODE_COMMAND_DISALLOWED);
        }
        self.ensure_endpoints(stack, i);
        stack.secure_next_sdp(Some(&addr));
        match stack.a2dp_establish_stream(&addr) {
            Ok(cid) => {
                tracing::info!("more headphones: output {} connecting (cid 0x{cid:04x})", i + 1);
                self.slots[i] = Some(Output {
                    addr,
                    a2dp_cid: cid,
                    avrcp_cid: 0,
                    acl: None,
                    local_seid: 0,
                    listed: None,
                    caps: RemoteCaps::default(),
                    sep_sinks: 0,
                    sep_sinks_in_use: 0,
                    streaming: false,
                    can_send_requested: false,
                    drop_link: false,
                    media,
                    media_streaming,
                    stats,
                });
                self.shared.update(i, |s| *s = OutputLink { used: true, ..Default::default() });
                Ok(())
            }
            Err(status) => {
                stack.secure_next_sdp(None);
                tracing::info!(
                    "more headphones: output {} not connecting: 0x{status:02X} ({})",
                    i + 1,
                    hci_error_string(status)
                );
                Err(status)
            }
        }
    }

    /// SET_CONFIGURATION of slot `i`'s stream on its own endpoint for the
    /// codec; BTstack's request status
    pub fn configure(&mut self, stack: &Stack, i: usize, config: &Configuration) -> u8 {
        let Some(&(seid, slot)) = self.endpoints[i].get(&codec::caps::endpoint_kind(config.kind)) else {
            return ERROR_CODE_COMMAND_DISALLOWED;
        };
        let Some(o) = self.slots[i].as_mut() else { return ERROR_CODE_COMMAND_DISALLOWED };
        if let Some(old) = o.listed.take()
            && old != slot
        {
            stack.source_endpoint_listed(old, false);
        }
        stack.source_endpoint_listed(slot, true);
        o.listed = Some(slot);
        o.local_seid = seid;
        // A delay report follows the configuration, also before the stream
        // is open
        o.stats.set_sink_delay(None);
        self.shared.update(i, |s| s.stream_done = None);
        let status = crate::app::send_config(stack, o.a2dp_cid, seid, config);
        tracing::debug!(
            "more headphones: output {} set configuration {} (local SEID {seid}, remote {}): 0x{status:02X}",
            i + 1,
            config.kind,
            config.remote_seid
        );
        status
    }

    pub fn start(&mut self, stack: &Stack, i: usize) -> u8 {
        let Some(o) = self.slots[i].as_ref().filter(|o| o.local_seid != 0) else {
            return ERROR_CODE_COMMAND_DISALLOWED;
        };
        self.shared.update(i, |s| s.start_done = None);
        stack.a2dp_start_stream(o.a2dp_cid, o.local_seid)
    }

    /// Closes slot `i`'s connection and then its link (the headphones stay
    /// connected to nothing else of ours). The slot is free once the
    /// release comes, or at once if nothing was open.
    pub fn close(&mut self, stack: &Stack, i: usize) {
        let Some(o) = self.slots[i].as_mut() else { return };
        o.drop_link = true;
        let (cid, addr) = (o.a2dp_cid, o.addr);
        let state = stack.avdtp_state_for_cid(cid);
        tracing::info!("more headphones: closing output {} ({state:?})", i + 1);
        match state {
            AvdtpState::Open => {
                stack.a2dp_disconnect(cid);
            }
            AvdtpState::Pending => {
                stack.a2dp_disconnect(cid);
                match stack.acl_state(&addr) {
                    AclState::Open(handle) => {
                        stack.disconnect(handle);
                    }
                    AclState::Paging => {
                        stack.cmd_create_connection_cancel(&addr);
                    }
                    _ => {}
                }
                self.free(stack, i);
            }
            AvdtpState::None => self.free(stack, i),
        }
    }

    /// The slot is free again: its endpoint out of the list, the core told
    fn free(&mut self, stack: &Stack, i: usize) {
        if let Some(mut o) = self.slots[i].take() {
            o.set_streaming(false);
            o.stats.set_sink_delay(None);
            if let Some(slot) = o.listed.take() {
                stack.source_endpoint_listed(slot, false);
            }
        }
        self.shared.update(i, |s| {
            if s.connect_done.is_none() {
                s.connect_done = Some(Err(ConnectFailure::LinkLost));
            }
            s.stream_done.get_or_insert(false);
            s.start_done.get_or_insert(false);
            s.used = false;
            s.connected = false;
            s.streaming = false;
            s.closed = true;
        });
    }

    /// AVDTP events of the slots' connections (SEP discovery); true if the
    /// event was one of theirs
    pub fn on_avdtp(&mut self, p: &[u8]) -> bool {
        let Some(i) = self.index_of_cid(le16(p, 3).unwrap_or(0)) else { return false };
        let Some(o) = self.slots[i].as_mut() else { return true };
        match subevent(p) {
            Some(AVDTP_SUBEVENT_SIGNALING_SEP_FOUND) => {
                let (in_use, media, sep_type) =
                    (u8_at(p, 6).unwrap_or(0) != 0, u8_at(p, 7).unwrap_or(0xFF), u8_at(p, 8).unwrap_or(0xFF));
                if sep_type == AVDTP_SINK && media == AVDTP_AUDIO {
                    o.sep_sinks += 1;
                    if in_use {
                        o.sep_sinks_in_use += 1;
                    }
                }
            }
            Some(AVDTP_SUBEVENT_SIGNALING_SEP_DICOVERY_DONE) => {
                o.caps.audio_sinks = o.sep_sinks;
                o.caps.audio_sinks_in_use = o.sep_sinks_in_use;
                o.sep_sinks = 0;
                o.sep_sinks_in_use = 0;
            }
            _ => {}
        }
        true
    }

    /// A2DP events of the slots' connections; true if the event was one of
    /// theirs. `limit`: the media payload size limit.
    pub fn on_a2dp(&mut self, stack: &Stack, p: &[u8], limit: u16) -> bool {
        let Some(i) = self.index_of_cid(le16(p, 3).unwrap_or(0)) else { return false };
        let n = i + 1;
        let Some(o) = self.slots[i].as_mut() else { return true };
        match subevent(p) {
            Some(A2DP_SUBEVENT_SIGNALING_CONNECTION_ESTABLISHED) => {
                let (Some(handle), Some(status)) = (le16(p, 11), u8_at(p, 13)) else { return true };
                if status != ERROR_CODE_SUCCESS {
                    tracing::warn!("more headphones: output {n} signaling connection failed (0x{status:02x})");
                    let failure = crate::app::signaling_failure(status);
                    self.shared.update(i, |s| s.connect_done = Some(Err(failure)));
                    self.free(stack, i);
                    return true;
                }
                o.acl = Some(handle & 0x0FFF);
                o.caps = RemoteCaps::default();
                tracing::info!("more headphones: output {n} signaling connection established");
            }
            Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_OTHER_CAPABILITY) => {
                let seid = u8_at(p, 5).unwrap_or(0);
                let len = le16(p, 9).unwrap_or(0) as usize;
                if let Some(info) = p.get(11..).map(|rest| &rest[..len.min(rest.len())]) {
                    let r = o.caps.add_vendor(seid, info);
                    tracing::debug!("more headphones: output {n} SEID {seid}: {r:?}");
                }
            }
            Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_SBC_CAPABILITY) => {
                let seid = u8_at(p, 5).unwrap_or(0);
                let at = |i: usize| u8_at(p, i).unwrap_or(0);
                o.caps.add_sbc_caps(
                    seid,
                    SbcCapabilities {
                        sampling_frequency: at(7),
                        channel_mode: at(8),
                        block_length: at(9),
                        subbands: at(10),
                        allocation_method: at(11),
                        min_bitpool: at(12),
                        max_bitpool: at(13),
                    },
                );
            }
            Some(A2DP_SUBEVENT_SIGNALING_MEDIA_CODEC_MPEG_AAC_CAPABILITY) => {
                let seid = u8_at(p, 5).unwrap_or(0);
                let at = |i: usize| u8_at(p, i).unwrap_or(0);
                o.caps.add_aac_caps(
                    seid,
                    AacCapabilities {
                        object_types: at(7),
                        sampling_frequency: le16(p, 8).unwrap_or(0),
                        channels: at(10),
                        bit_rate: le24(p, 11).unwrap_or(0),
                        vbr: at(14) != 0,
                    },
                );
            }
            Some(A2DP_SUBEVENT_SIGNALING_CAPABILITIES_COMPLETE) => {
                let caps = o.caps.clone();
                tracing::info!("more headphones: output {n} capability discovery complete (best: {:?})", caps.best());
                self.shared.update(i, |s| {
                    s.caps = caps;
                    s.connected = true;
                    s.connect_done = Some(Ok(()));
                });
            }
            Some(A2DP_SUBEVENT_STREAM_ESTABLISHED) => {
                let status = u8_at(p, 13).unwrap_or(0xFF);
                if status != ERROR_CODE_SUCCESS {
                    tracing::warn!("more headphones: output {n} stream establishment failed (0x{status:02x})");
                    self.shared.update(i, |s| s.stream_done = Some(false));
                    return true;
                }
                o.local_seid = u8_at(p, 11).unwrap_or(o.local_seid);
                let remote_mtu = stack.a2dp_max_media_payload_size(o.a2dp_cid, o.local_seid).unwrap_or(679);
                let mtu = remote_mtu.min(limit);
                tracing::info!("more headphones: output {n} stream established (mtu {remote_mtu}, used {mtu})");
                self.shared.update(i, |s| {
                    s.mtu = mtu;
                    s.stream_done = Some(true);
                });
            }
            Some(A2DP_SUBEVENT_SIGNALING_DELAY_REPORT) => {
                let delay = le16(p, 6).unwrap_or(0);
                tracing::info!("more headphones: output {n} device delay report: {:.1} ms", f64::from(delay) / 10.0);
                o.stats.set_sink_delay(Some(delay));
            }
            Some(A2DP_SUBEVENT_STREAM_STARTED) => {
                tracing::info!("more headphones: output {n} streaming started");
                o.stats.mark_stream_start();
                o.set_streaming(true);
                self.shared.update(i, |s| {
                    s.streaming = true;
                    s.start_done = Some(true);
                });
                self.kick(stack, i);
            }
            Some(A2DP_SUBEVENT_STREAMING_CAN_SEND_MEDIA_PACKET_NOW) => self.can_send_now(stack, i),
            Some(A2DP_SUBEVENT_STREAM_SUSPENDED) | Some(A2DP_SUBEVENT_STREAM_RELEASED) => {
                tracing::info!("more headphones: output {n} stream suspended or released");
                o.set_streaming(false);
                self.shared.update(i, |s| s.streaming = false);
            }
            Some(A2DP_SUBEVENT_SIGNALING_CONNECTION_RELEASED) => {
                tracing::info!("more headphones: output {n} signaling connection released");
                let (drop_link, acl, avrcp) = (o.drop_link, o.acl, o.avrcp_cid);
                if avrcp != 0 {
                    stack.avrcp_disconnect(avrcp);
                }
                if drop_link && let Some(handle) = acl {
                    stack.disconnect(handle);
                }
                self.free(stack, i);
            }
            Some(A2DP_SUBEVENT_COMMAND_REJECTED) => {
                let initiator = u8_at(p, 6).unwrap_or(0) != 0;
                let signal = u8_at(p, 7).unwrap_or(0);
                tracing::warn!("more headphones: output {n} command rejected (signal 0x{signal:02x})");
                if initiator {
                    match signal {
                        AVDTP_SI_SET_CONFIGURATION => self.shared.update(i, |s| {
                            s.stream_done.get_or_insert(false);
                        }),
                        AVDTP_SI_START => self.shared.update(i, |s| {
                            s.start_done.get_or_insert(false);
                        }),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        true
    }

    /// AVRCP of a further headphone (one it opened itself): kept apart from
    /// the stream's and closed. True if the event was one of theirs.
    pub fn on_avrcp(&mut self, stack: &Stack, p: &[u8]) -> bool {
        if subevent(p) == Some(AVRCP_SUBEVENT_CONNECTION_ESTABLISHED) {
            // 112B2: status, cid, address, handle
            let (Some(cid), Some(addr)) = (le16(p, 4), addr_at(p, 6)) else { return false };
            let Some(o) = self.slots.iter_mut().flatten().find(|o| o.addr == addr) else { return false };
            if u8_at(p, 3) == Some(ERROR_CODE_SUCCESS) {
                o.avrcp_cid = cid;
                tracing::debug!("more headphones: AVRCP of a further headphone, closed (cid 0x{cid:04x})");
                stack.avrcp_disconnect(cid);
            }
            return true;
        }
        let cid = le16(p, 3).unwrap_or(0);
        let Some(o) = self.slots.iter_mut().flatten().find(|o| cid != 0 && o.avrcp_cid == cid) else { return false };
        if subevent(p) == Some(AVRCP_SUBEVENT_CONNECTION_RELEASED) {
            o.avrcp_cid = 0;
        }
        true
    }

    /// Drops what waited too long in each queue
    pub fn drop_stale(&mut self, now: Instant) {
        for o in self.slots.iter_mut().flatten().filter(|o| o.streaming) {
            crate::media::drop_stale(&mut o.media, &o.stats, now);
        }
    }

    /// Asks BTstack to send for every slot with packets waiting
    pub fn kick_all(&mut self, stack: &Stack) {
        for i in 0..MAX_OUTPUTS {
            self.kick(stack, i);
        }
    }

    fn kick(&mut self, stack: &Stack, i: usize) {
        let Some(o) = self.slots[i].as_mut() else { return };
        if o.streaming && !o.can_send_requested && o.a2dp_cid != 0 && !o.media.is_empty() {
            o.can_send_requested = true;
            stack.a2dp_request_can_send_now(o.a2dp_cid, o.local_seid);
        }
    }

    fn can_send_now(&mut self, stack: &Stack, i: usize) {
        let Some(o) = self.slots[i].as_mut() else { return };
        o.can_send_requested = false;
        if o.streaming {
            crate::media::drop_stale(&mut o.media, &o.stats, Instant::now());
        }
        // Taken off the queue once sent: BTstack can report the link free
        // while another connection's packet still takes the buffers (two
        // streams queue their packets at the same moments), and the packet
        // then waits for the next turn
        if let Ok(packet) = o.media.peek().copied() {
            let max = stack
                .a2dp_max_media_payload_size(o.a2dp_cid, o.local_seid)
                .map(|m| if packet.rtp { m as usize } else { m as usize + RTP_HEADER_SIZE });
            let payload = packet.payload();
            let status = if !max.is_some_and(|m| payload.len() <= m) {
                ERROR_CODE_COMMAND_DISALLOWED
            } else if packet.rtp {
                stack.a2dp_send_media_payload_rtp(
                    o.a2dp_cid,
                    o.local_seid,
                    u8::from(packet.marker),
                    packet.timestamp,
                    payload,
                )
            } else {
                stack.a2dp_send_media_packet(o.a2dp_cid, o.local_seid, payload)
            };
            if status != BTSTACK_ACL_BUFFERS_FULL {
                let _ = o.media.pop();
                o.stats.queue_depth.store(o.media.slots() as u32, Ordering::Relaxed);
            }
            if status == ERROR_CODE_SUCCESS {
                o.stats.packets_sent.fetch_add(1, Ordering::Relaxed);
                let bytes = payload.len() + if packet.rtp { RTP_HEADER_SIZE } else { 0 };
                o.stats.bytes_sent.fetch_add(bytes as u64, Ordering::Relaxed);
                let acl_len = usize::from(stack.max_acl_data_packet_length()).max(1);
                o.stats
                    .acl_packets_sent
                    .fetch_add((bytes + L2CAP_HEADER_SIZE).div_ceil(acl_len) as u64, Ordering::Relaxed);
            } else if status != BTSTACK_ACL_BUFFERS_FULL {
                let n = o.stats.send_errors.fetch_add(1, Ordering::Relaxed) + 1;
                if n <= 10 || n.is_power_of_two() {
                    tracing::debug!("more headphones: output {} send failed 0x{status:02X}, {n} so far", i + 1);
                }
            }
        }
        self.kick(stack, i);
    }

    /// The stack goes away: every slot is closed
    pub fn stop(&mut self) {
        for (i, o) in self.slots.iter_mut().enumerate() {
            if let Some(mut o) = o.take() {
                o.set_streaming(false);
                self.shared.update(i, |s| {
                    s.used = false;
                    s.connected = false;
                    s.streaming = false;
                    s.closed = true;
                    s.connect_done.get_or_insert(Err(ConnectFailure::LinkLost));
                });
            }
        }
    }
}

/// A further headphone the core streams to: its slot and its end of the
/// media queue
pub struct OutputStream {
    pub slot: usize,
    pub caps: RemoteCaps,
    pub media: MediaSink,
    pub stats: Arc<LinkStats>,
}

impl BtHost {
    /// Connects a further headphone (developer mode, [`crate::outputs`])
    /// beside the stream: its A2DP connection and capability discovery.
    /// The first free slot; its queue and statistics are new.
    pub fn output_connect(&self, addr: [u8; 6]) -> Result<OutputStream, ConnectFailure> {
        let shared = self.outputs.clone();
        let slot = {
            let mut slots = shared.lock();
            let Some(i) = slots.iter().position(|s| !s.used) else {
                tracing::warn!("more headphones: no free slot ({MAX_OUTPUTS} in use)");
                return Err(ConnectFailure::Other);
            };
            // Taken now: another connect does not get the same one
            slots[i] = OutputLink { used: true, ..Default::default() };
            i
        };
        let stats = Arc::new(LinkStats::default());
        let (media, consumer, flag) = crate::media::queue(stats.clone(), Remote::default());
        let opened = self.call(JOB_TIMEOUT, move |app, s| app.outputs.open(s, slot, addr, consumer, flag, stats));
        let stats = media.stats().clone();
        if !matches!(opened, Some(Ok(()))) {
            shared.update(slot, |s| *s = OutputLink::default());
            tracing::info!("more headphones: {} not connecting ({opened:?})", addr_str(&addr));
            return Err(ConnectFailure::Other);
        }
        if !shared.wait(slot, CONNECT_TIMEOUT, |s| s.connect_done.is_some()) {
            tracing::warn!("more headphones: output {} connect timed out", slot + 1);
            self.output_close(slot);
            return Err(ConnectFailure::NoAnswer);
        }
        let link = shared.get(slot);
        match link.connect_done {
            Some(Ok(())) => Ok(OutputStream { slot, caps: link.caps, media, stats }),
            Some(Err(f)) => Err(f),
            None => Err(ConnectFailure::Other),
        }
    }

    /// SET_CONFIGURATION of the slot's stream; the media payload size
    pub fn output_configure(&self, slot: usize, config: &Configuration) -> Result<u16, ConfigureError> {
        let c = config.clone();
        match self.call(JOB_TIMEOUT, move |app, s| app.outputs.configure(s, slot, &c)) {
            Some(0) => {}
            r => {
                tracing::warn!("more headphones: output {} set configuration failed ({r:?})", slot + 1);
                return Err(ConfigureError::Refused);
            }
        }
        if !self.outputs.wait(slot, STREAM_TIMEOUT, |s| s.stream_done.is_some()) {
            return Err(ConfigureError::NoAnswer);
        }
        let link = self.outputs.get(slot);
        if link.stream_done == Some(true) { Ok(link.mtu) } else { Err(ConfigureError::Refused) }
    }

    /// AVDTP Start of the slot's stream; waits for the answer
    pub fn output_start(&self, slot: usize) -> bool {
        match self.call(JOB_TIMEOUT, move |app, s| app.outputs.start(s, slot)) {
            Some(0) => {}
            r => {
                tracing::warn!("more headphones: output {} start failed ({r:?})", slot + 1);
                return false;
            }
        }
        self.outputs.wait(slot, STREAM_TIMEOUT, |s| s.start_done.is_some())
            && self.outputs.get(slot).start_done == Some(true)
    }

    /// The slot's connection now
    pub fn output_link(&self, slot: usize) -> OutputLink {
        self.outputs.get(slot)
    }

    /// Closes the slot's connection and link; waits a moment for it
    pub fn output_close(&self, slot: usize) {
        self.call(JOB_TIMEOUT, move |app, s| app.outputs.close(s, slot));
        if !self.outputs.wait(slot, Duration::from_secs(3), |s| !s.used) {
            tracing::debug!("more headphones: output {} not released yet", slot + 1);
        }
    }
}
