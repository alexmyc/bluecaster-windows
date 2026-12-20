//! The A2DP sink tool (developer mode) on the BTstack thread: while it is
//! on, a phone or another PC can find the PC (for a few minutes), pair,
//! connect and stream to it. Its stream endpoints (one per codec BlueCaster
//! decodes, [`codec::caps::sink_endpoints`], of which a source sees those
//! chosen, [`SinkSetup::codecs`]), the A2DP sink SDP record, the
//! AVRCP target's category 2 (the source's absolute volume) and a rendering
//! class of device exist only meanwhile; turned off, the stack offers what
//! it offered before.
//!
//! The tool runs beside a stream to headphones: two AVDTP connections
//! (MAX_NR_AVDTP_CONNECTIONS 2), each kept by its own side. The source's is
//! the one BlueCaster opened ([`crate::app::HostApp`]'s a2dp_cid); while
//! the tool is on, every connection a device opens to the PC is the tool's
//! ([`Sink::claim`]), and the source role's A2DP events of the tool's
//! connections are ignored ([`Sink::owns`]). The tool's own events come
//! untranslated through the AVDTP sink callback
//! ([`btstack_sys::Source::AvdtpSink`]). AVRCP goes by connection too: the
//! tool takes a device's that is not the headphones'.
//!
//! The media packets go as they arrived (RTP header and all) to the core's
//! decoder ([`SinkSetup::media`]); nothing here decodes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use btstack_sys::Stack;
use btstack_sys::consts::*;
use codec::CodecKind;

use crate::events::{addr_at, le16, le24, subevent, u8_at};
use crate::stats::RemoteFeatures;

/// The BTstack timer that ends the discoverable time
pub(crate) const TIMER_SINK_VISIBLE: u32 = 12;
/// The BTstack timer of the source's link readings ([`SinkRadio`])
pub(crate) const TIMER_SINK_RADIO: u32 = 13;
/// One reading of the source's link per tick, RSSI and the AFH map in turn
/// (as the headphones' link: app's AFH tick)
pub(crate) const RADIO_TICK_MS: u32 = 2500;
/// Slots of the source's endpoints come first (local_endpoints, at most 12)
const FIRST_SLOT: usize = 12;
/// Audio service, rendering service; audio / video, loudspeaker: phones
/// list the PC as an audio receiver
pub const SINK_CLASS_OF_DEVICE: u32 = 0x240414;
/// The AVRCP target's features while the tool is on: category 1 (the
/// headphones' buttons, as always) and 2 (a source's absolute volume)
const TARGET_FEATURES: u16 =
    AVRCP_FEATURE_MASK_CATEGORY_PLAYER_OR_RECORDER | AVRCP_FEATURE_MASK_CATEGORY_MONITOR_OR_AMPLIFIER;

/// What the core gives the tool when it turns it on
pub struct SinkSetup {
    /// Where the media packets go (never waited on: a full queue drops)
    pub media: SyncSender<SinkPacket>,
    /// How long other devices can find the PC
    pub visible: Duration,
    /// The codecs offered to a source ([`codec::caps::sink_codecs`]); the
    /// endpoints of the others stay out of BTstack's list
    pub codecs: Vec<CodecKind>,
}

/// A media packet as the source sent it
#[derive(Debug)]
pub struct SinkPacket {
    /// The configuration it belongs to ([`SinkState::generation`])
    pub generation: u32,
    pub data: Vec<u8>,
}

/// The configuration a source set on one of the sink's endpoints
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinkConfig {
    pub kind: CodecKind,
    /// SBC and AAC: from the configuration; vendor codecs: 0 (read from
    /// `info`)
    pub rate: u32,
    pub channels: u8,
    /// Vendor codecs: the codec information (vendor and codec ID first)
    pub info: Vec<u8>,
}

/// Radio readings of the source's link (its ACL link to this adapter),
/// read while a source is connected
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SinkRadio {
    /// BR/EDR RSSI: relative to the golden receive range, not dBm
    pub rssi: Option<i8>,
    /// Channels the link hops over (Read AFH Channel Map), and which: bit n
    /// = channel n (all set while AFH is off)
    pub afh_in_use: Option<u32>,
    pub afh_map: Option<[u8; 10]>,
    /// The source's LMP features (page 0): the packet types it can send
    pub features: Option<RemoteFeatures>,
}

/// The tool as the core reads it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SinkState {
    pub on: bool,
    /// Other devices can find the PC now
    pub visible: bool,
    /// The device whose AVDTP connection is open (never logged)
    pub remote: Option<[u8; 6]>,
    pub config: Option<SinkConfig>,
    /// The source started the stream (and did not suspend it)
    pub streaming: bool,
    /// The source's absolute volume (0..127), once it set one
    pub volume: Option<u8>,
    /// Counts configurations: packets of an older one are stale
    pub generation: u32,
    /// The source's link
    pub radio: SinkRadio,
}

/// What the BTstack thread and the core share
#[derive(Debug, Default)]
pub struct SinkShared {
    state: Mutex<SinkState>,
    /// Media packets received, and those the core's queue had no room for
    pub packets: AtomicU64,
    pub dropped: AtomicU64,
    /// The bytes of the media packets received (L2CAP payload: RTP and
    /// media headers included)
    pub bytes: AtomicU64,
}

impl SinkShared {
    pub fn state(&self) -> SinkState {
        self.lock().clone()
    }

    /// The state as another process's stack reported it (the tool on an
    /// adapter of its own: the core's sink_child)
    pub fn set(&self, state: SinkState) {
        *self.lock() = state;
    }

    fn lock(&self) -> MutexGuard<'_, SinkState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The tool's side of [`crate::app::HostApp`]
#[derive(Default)]
pub(crate) struct Sink {
    setup: Option<SinkSetup>,
    pub shared: Arc<SinkShared>,
    /// The endpoints exist in this stack: local SEID -> codec
    seids: HashMap<u8, CodecKind>,
    /// Their slots, with their codecs (for listing them or not)
    slots: Vec<(usize, CodecKind)>,
    /// The codecs offered while on (the endpoints listed)
    codecs: Vec<CodecKind>,
    /// The AVDTP connections devices opened while the tool was on (not
    /// BlueCaster's own to headphones)
    claimed: Vec<u16>,
    /// The one whose source configured an endpoint, 0: none
    avdtp_cid: u16,
    /// That source's ACL link (its radio readings)
    acl: Option<u16>,
    /// The next radio reading is RSSI (else the AFH map)
    read_rssi_next: bool,
    /// The source's features were asked for on this link
    features_asked: bool,
    avrcp_cid: u16,
    /// The endpoint the source configured
    seid: u8,
    /// Turned off while a connection was open: the endpoints leave
    /// BTstack's list once it is released
    unlist_on_release: bool,
    /// The app's events, set at the first [`Sink::enable`]
    events: Option<std::sync::mpsc::Sender<crate::HostEvent>>,
}

impl Sink {
    pub fn on(&self) -> bool {
        self.setup.is_some()
    }

    /// The AVDTP connection `cid` is the tool's
    pub fn owns(&self, cid: u16) -> bool {
        cid != 0 && self.claimed.contains(&cid)
    }

    /// A device opened the AVDTP connection `cid` while the tool is on: the
    /// tool's (the source role's events of it are ignored from now on)
    pub fn claim(&mut self, cid: u16) {
        if cid != 0 && !self.claimed.contains(&cid) {
            tracing::debug!("A2DP sink: AVDTP cid 0x{cid:04x} is the tool's");
            self.claimed.push(cid);
        }
    }

    /// The AVRCP connection `cid` is the tool's
    pub fn owns_avrcp(&self, cid: u16) -> bool {
        cid != 0 && cid == self.avrcp_cid
    }

    /// The endpoints of the chosen codecs in BTstack's list (`on`), the
    /// others out of it; none with `on` false. Only while no connection
    /// uses them.
    fn list(&self, stack: &Stack, on: bool) {
        for &(slot, kind) in &self.slots {
            stack.sink_endpoint_listed(slot, on && self.codecs.contains(&kind));
        }
    }

    fn update(&self, f: impl FnOnce(&mut SinkState)) {
        f(&mut self.shared.lock());
    }

    /// Turns the tool on: endpoints, SDP record, AVRCP target category 2,
    /// class of device, discoverable for `setup.visible`
    pub fn enable(&mut self, stack: &Stack, setup: SinkSetup, events: &std::sync::mpsc::Sender<crate::HostEvent>) {
        self.events = Some(events.clone());
        if self.seids.is_empty() {
            // Every endpoint, once per stack (BTstack never reuses a SEID);
            // only the chosen ones are listed below
            stack.sink_init();
            for (i, ep) in codec::caps::sink_endpoints().iter().enumerate() {
                match stack.sink_endpoint(FIRST_SLOT + i, ep.codec_type, &ep.caps) {
                    Some(seid) => {
                        self.seids.insert(seid, ep.kind);
                        self.slots.push((FIRST_SLOT + i, ep.kind));
                    }
                    None => tracing::warn!("A2DP sink: the {} endpoint was not registered", ep.kind),
                }
            }
        }
        self.codecs = codec::caps::sink_codecs(&setup.codecs);
        // Connections of the last run still close: the endpoints they used
        // stay listed until they are released (then the chosen ones are)
        if self.claimed.is_empty() {
            self.list(stack, true);
        }
        self.unlist_on_release = false;
        stack.sink_set_on(true);
        stack.sdp_a2dp_sink_record(true);
        stack.sdp_avrcp_target_features(TARGET_FEATURES);
        stack.gap_class_of_device(SINK_CLASS_OF_DEVICE);
        stack.gap_discoverable(true);
        stack.timer_start(TIMER_SINK_VISIBLE, setup.visible.as_millis().min(u32::MAX as u128) as u32);
        // Half a tick after the headphones' link readings would come
        stack.timer_start(TIMER_SINK_RADIO, RADIO_TICK_MS / 2);
        let offered: Vec<_> =
            self.slots.iter().filter(|(_, k)| self.codecs.contains(k)).map(|(_, k)| k.to_string()).collect();
        tracing::info!(
            "A2DP sink: on, discoverable for {} s, {} of {} endpoint(s): {}",
            setup.visible.as_secs(),
            offered.len(),
            self.slots.len(),
            offered.join(", ")
        );
        self.setup = Some(setup);
        self.update(|s| {
            *s = SinkState { on: true, visible: true, generation: s.generation, ..Default::default() };
        });
        self.notify();
    }

    /// Turns the tool off: the source's connection closes, the stack offers
    /// what it did before
    pub fn disable(&mut self, stack: &Stack, class_of_device: u32, target_features: u16) {
        if self.setup.take().is_none() {
            return;
        }
        stack.timer_stop(TIMER_SINK_VISIBLE);
        stack.timer_stop(TIMER_SINK_RADIO);
        stack.sink_set_on(false);
        stack.gap_discoverable(false);
        stack.gap_class_of_device(class_of_device);
        stack.sdp_avrcp_target_features(target_features);
        stack.sdp_a2dp_sink_record(false);
        if self.avrcp_cid != 0 {
            stack.avrcp_disconnect(self.avrcp_cid);
            self.avrcp_cid = 0;
        }
        if !self.claimed.is_empty() {
            tracing::info!("A2DP sink: closing {} connection(s) of devices", self.claimed.len());
            for &cid in &self.claimed {
                stack.avdtp_disconnect(cid);
            }
            self.unlist_on_release = true;
        } else {
            self.list(stack, false);
        }
        tracing::info!("A2DP sink: off");
        self.update(|s| {
            *s = SinkState { generation: s.generation, ..Default::default() };
        });
        self.notify();
    }

    /// The discoverable time ran out: still connectable for devices that
    /// paired
    pub fn visible_timeout(&mut self, stack: &Stack) {
        if self.on() {
            stack.gap_discoverable(false);
            tracing::info!("A2DP sink: no longer discoverable");
            self.update(|s| s.visible = false);
            self.notify();
        }
    }

    /// An AVDTP event through the sink callback; true when the tool took it.
    /// Every one of these events has its AVDTP cid at byte 3; those of
    /// connections not the tool's are left to the source role.
    pub fn on_avdtp(&mut self, stack: &Stack, p: &[u8]) -> bool {
        if !self.on() && self.claimed.is_empty() {
            return false;
        }
        let cid = le16(p, 3).unwrap_or(0);
        if !self.owns(cid) {
            return false;
        }
        match subevent(p) {
            Some(AVDTP_SUBEVENT_SIGNALING_CONNECTION_ESTABLISHED) => {
                // 12B21: cid, address, handle, status
                let Some(status) = u8_at(p, 13) else { return true };
                if status != ERROR_CODE_SUCCESS {
                    tracing::info!("A2DP sink: a signaling connection failed (0x{status:02x})");
                    self.claimed.retain(|&c| c != cid);
                    return true;
                }
                if self.avdtp_cid != 0 {
                    // Another device is the tool's source already
                    tracing::info!("A2DP sink: another device connected (cid 0x{cid:04x})");
                    return true;
                }
                self.seid = 0;
                tracing::info!("A2DP sink: a source connected (cid 0x{cid:04x})");
                let remote = addr_at(p, 5);
                self.acl = le16(p, 11).map(|h| h & 0x0FFF);
                self.features_asked = false;
                self.update(|s| {
                    s.remote = remote;
                    s.config = None;
                    s.streaming = false;
                    s.volume = None;
                    s.radio = SinkRadio::default();
                });
                self.notify();
            }
            Some(
                e @ (AVDTP_SUBEVENT_SIGNALING_MEDIA_CODEC_SBC_CONFIGURATION
                | AVDTP_SUBEVENT_SIGNALING_MEDIA_CODEC_MPEG_AAC_CONFIGURATION
                | AVDTP_SUBEVENT_SIGNALING_MEDIA_CODEC_OTHER_CONFIGURATION),
            ) => {
                let seid = u8_at(p, 5).unwrap_or(0);
                let Some(&kind) = self.seids.get(&seid) else { return false };
                let config = match e {
                    // 12111121111111: ... media type, frequency (Hz), channel
                    // mode, channels, ...
                    AVDTP_SUBEVENT_SIGNALING_MEDIA_CODEC_SBC_CONFIGURATION => SinkConfig {
                        kind,
                        rate: u32::from(le16(p, 9).unwrap_or(0)),
                        channels: u8_at(p, 12).unwrap_or(2),
                        info: Vec::new(),
                    },
                    // 121111131311: ... media type, object type, frequency
                    // (Hz, 24 bits), channels, ...
                    AVDTP_SUBEVENT_SIGNALING_MEDIA_CODEC_MPEG_AAC_CONFIGURATION => SinkConfig {
                        kind,
                        rate: le24(p, 10).unwrap_or(0),
                        channels: u8_at(p, 13).unwrap_or(2),
                        info: Vec::new(),
                    },
                    // 1211112LV: ... codec type, length, information
                    _ => {
                        let len = le16(p, 11).unwrap_or(0) as usize;
                        let info = p.get(13..13 + len).map(<[u8]>::to_vec).unwrap_or_default();
                        SinkConfig { kind, rate: 0, channels: 0, info }
                    }
                };
                tracing::info!(
                    "A2DP sink: configured {kind}{} (local SEID {seid}, {:02X?})",
                    if config.rate > 0 {
                        format!(", {} Hz, {} ch", config.rate, config.channels)
                    } else {
                        String::new()
                    },
                    config.info
                );
                self.seid = seid;
                self.avdtp_cid = cid;
                self.update(|s| {
                    s.config = Some(config);
                    s.streaming = false;
                    s.generation = s.generation.wrapping_add(1);
                });
                self.notify();
            }
            Some(AVDTP_SUBEVENT_STREAMING_CONNECTION_ESTABLISHED) => {
                // 12B111: cid, address, local SEID, remote SEID, status
                let seid = u8_at(p, 11).unwrap_or(0);
                if !self.seids.contains_key(&seid) {
                    return false;
                }
                match u8_at(p, 13) {
                    Some(ERROR_CODE_SUCCESS) => tracing::info!("A2DP sink: media channel open (local SEID {seid})"),
                    status => tracing::info!("A2DP sink: media channel not opened ({status:02X?})"),
                }
            }
            Some(AVDTP_SUBEVENT_SIGNALING_ACCEPT) => {
                // 12111: cid, local SEID, initiator, signal
                let seid = u8_at(p, 5).unwrap_or(0);
                if seid == 0 || seid != self.seid || u8_at(p, 6) != Some(0) {
                    return self.seids.contains_key(&seid);
                }
                let streaming = match u8_at(p, 7) {
                    Some(AVDTP_SI_START) => true,
                    Some(AVDTP_SI_SUSPEND | AVDTP_SI_CLOSE | AVDTP_SI_ABORT) => false,
                    _ => return true,
                };
                tracing::info!("A2DP sink: stream {}", if streaming { "started" } else { "stopped" });
                self.update(|s| s.streaming = streaming);
                self.notify();
            }
            Some(AVDTP_SUBEVENT_STREAMING_CONNECTION_RELEASED) => {
                let seid = u8_at(p, 5).unwrap_or(0);
                if !self.seids.contains_key(&seid) {
                    return false;
                }
                tracing::info!("A2DP sink: media channel closed");
                if seid == self.seid {
                    self.seid = 0;
                    self.update(|s| {
                        s.config = None;
                        s.streaming = false;
                    });
                    self.notify();
                }
            }
            Some(AVDTP_SUBEVENT_SIGNALING_CONNECTION_RELEASED) => {
                self.claimed.retain(|&c| c != cid);
                if self.claimed.is_empty() {
                    // Off: none listed; on: the chosen ones (turned on again
                    // with other codecs while a connection still closed)
                    let listed = !std::mem::take(&mut self.unlist_on_release) && self.on();
                    self.list(stack, listed);
                }
                if cid != self.avdtp_cid && self.avdtp_cid != 0 {
                    return true;
                }
                tracing::info!("A2DP sink: the source disconnected (cid 0x{cid:04x})");
                self.avdtp_cid = 0;
                self.seid = 0;
                self.acl = None;
                if self.avrcp_cid != 0 {
                    stack.avrcp_disconnect(self.avrcp_cid);
                    self.avrcp_cid = 0;
                }
                self.update(|s| {
                    s.remote = None;
                    s.config = None;
                    s.streaming = false;
                    s.volume = None;
                    s.radio = SinkRadio::default();
                });
                self.notify();
            }
            // The source role's look at the device's own endpoints (its
            // SEP discovery): nothing for the headphones' counts
            Some(AVDTP_SUBEVENT_SIGNALING_SEP_FOUND | AVDTP_SUBEVENT_SIGNALING_SEP_DICOVERY_DONE) => {}
            _ => return false,
        }
        true
    }

    /// A media packet of a sink endpoint
    pub fn on_media(&mut self, seid: u8, data: &[u8]) {
        let Some(setup) = self.setup.as_ref() else { return };
        if seid != self.seid || data.is_empty() {
            return;
        }
        self.shared.packets.fetch_add(1, Ordering::Relaxed);
        self.shared.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
        let generation = self.shared.lock().generation;
        match setup.media.try_send(SinkPacket { generation, data: data.to_vec() }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// An AVRCP connection of a device opened while the tool is on, not the
    /// headphones' (`headphones`: the source role's device): the tool's
    pub fn takes_avrcp(&self, p: &[u8], headphones: Option<[u8; 6]>) -> bool {
        if subevent(p) == Some(AVRCP_SUBEVENT_CONNECTION_ESTABLISHED) {
            // 112B2: status, cid, address, handle
            return self.on() && addr_at(p, 6).is_some_and(|a| Some(a) != headphones);
        }
        self.owns_avrcp(le16(p, 3).unwrap_or(0))
    }

    /// An AVRCP event of the tool's: the source's controller sets the
    /// volume on our target
    pub fn on_avrcp(&mut self, stack: &Stack, source: btstack_sys::Source, p: &[u8]) {
        match subevent(p) {
            Some(AVRCP_SUBEVENT_CONNECTION_ESTABLISHED) => {
                let (Some(status), Some(cid)) = (u8_at(p, 3), le16(p, 4)) else { return };
                if status != ERROR_CODE_SUCCESS {
                    tracing::info!("A2DP sink: AVRCP connection failed (0x{status:02x})");
                    return;
                }
                if self.avrcp_cid == cid {
                    return;
                }
                self.avrcp_cid = cid;
                // The volume a source reads when it registers for our
                // changes: the one it set before on this connection, else
                // full (BTstack's 0 made a BlueCaster source send silence)
                let volume = self.shared.lock().volume.unwrap_or(127);
                stack.avrcp_target_volume_changed(cid, volume);
                // The source registers for our volume changes; without the
                // event listed it sends no absolute volume
                let r = stack.avrcp_target_support_event(cid, AVRCP_NOTIFICATION_EVENT_VOLUME_CHANGED);
                tracing::info!("A2DP sink: AVRCP connected (cid 0x{cid:04x}, volume event 0x{r:02X})");
            }
            Some(AVRCP_SUBEVENT_CONNECTION_RELEASED) => {
                tracing::info!("A2DP sink: AVRCP disconnected");
                self.avrcp_cid = 0;
            }
            Some(AVRCP_SUBEVENT_NOTIFICATION_VOLUME_CHANGED) if source == btstack_sys::Source::AvrcpTarget => {
                // 12111: cid, command type, volume (the source's Set Absolute
                // Volume to our target)
                let Some(volume) = u8_at(p, 6).map(|v| v & 0x7F) else { return };
                tracing::info!("A2DP sink: the source set the volume to {volume} ({}%)", u32::from(volume) * 100 / 127);
                self.update(|s| s.volume = Some(volume));
                // Our target keeps it too: a registered controller hears it back
                stack.avrcp_target_volume_changed(self.avrcp_cid, volume);
                self.notify();
            }
            _ => {}
        }
    }

    /// The source's ACL link while one is connected
    pub fn acl(&self) -> Option<u16> {
        self.acl
    }

    /// The ACL link `handle` went down: no readings of it from now on
    pub fn link_down(&mut self, handle: u16) {
        if self.acl == Some(handle) {
            self.acl = None;
            self.update(|s| s.radio = SinkRadio::default());
        }
    }

    /// The radio tick ([`TIMER_SINK_RADIO`]): one reading of the source's
    /// link, RSSI and the AFH map in turn, when the controller takes a
    /// command now (else at the next tick); `features`: the source's, as
    /// the link details know them. False once the tool is off (the timer
    /// stops).
    pub fn radio_tick(&mut self, stack: &Stack, features: Option<RemoteFeatures>) -> bool {
        if !self.on() {
            return false;
        }
        let Some(handle) = self.acl else { return true };
        if features.is_some() {
            self.update(|s| s.radio.features = features);
        } else if !self.features_asked {
            // BTstack reads them at connection set-up; asked for once more
            // in case that answer came before the link was known
            self.features_asked = true;
            stack.remote_features_query(handle);
        }
        if stack.can_send_command_now() {
            self.read_rssi_next = !self.read_rssi_next;
            if self.read_rssi_next {
                stack.cmd_read_rssi(handle);
            } else {
                stack.cmd_read_afh_channel_map(handle);
            }
        }
        true
    }

    /// A Command Complete of Read RSSI / Read AFH Channel Map (`rp`: its
    /// return parameters, status and handle first); true when it was a
    /// reading of the source's link
    pub fn on_radio(&mut self, opcode: u16, rp: &[u8]) -> bool {
        let Some(acl) = self.acl else { return false };
        if le16(rp, 1).map(|h| h & 0x0FFF) != Some(acl) {
            return false;
        }
        let ok = rp.first() == Some(&ERROR_CODE_SUCCESS);
        match opcode {
            HCI_OPCODE_READ_RSSI if rp.len() >= 4 => {
                let rssi = ok.then_some(rp[3] as i8);
                tracing::trace!("A2DP sink: source's link RSSI {rssi:?}");
                self.update(|s| s.radio.rssi = rssi);
            }
            HCI_OPCODE_READ_AFH_CHANNEL_MAP if rp.len() >= 14 => {
                // status, handle, mode, map[10]
                let map = if !ok {
                    None
                } else if rp[3] == 1 {
                    let mut m = [0u8; 10];
                    m.copy_from_slice(&rp[4..14]);
                    m[9] &= 0x7F; // bit 79 is reserved
                    Some(m)
                } else {
                    Some(crate::afh::Classification::all_usable().map)
                };
                let in_use = map.as_ref().map(|m| crate::afh::count(m) as u32);
                tracing::trace!("A2DP sink: source's link AFH mode {}, {in_use:?} channels in use", rp[3]);
                self.update(|s| {
                    s.radio.afh_in_use = in_use;
                    s.radio.afh_map = map;
                });
            }
            _ => return false,
        }
        true
    }

    /// The core reads the state again ([`crate::HostEvent::Sink`])
    fn notify(&self) {
        if let Some(tx) = &self.events {
            let _ = tx.send(crate::HostEvent::Sink);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readings_of_the_source_link_go_to_the_tool() {
        let mut sink = Sink::default();
        // RSSI of handle 0x0002: status, handle, value
        let rssi = [0x00, 0x02, 0x00, 0xFA];
        assert!(!sink.on_radio(HCI_OPCODE_READ_RSSI, &rssi), "no source connected");
        sink.acl = Some(0x0002);
        assert!(sink.on_radio(HCI_OPCODE_READ_RSSI, &rssi));
        assert_eq!(sink.shared.state().radio.rssi, Some(-6));
        // The headphones' link (another handle) stays theirs
        assert!(!sink.on_radio(HCI_OPCODE_READ_RSSI, &[0x00, 0x01, 0x00, 0x05]));
        // AFH: status, handle, mode 1, the map (40 channels)
        let mut afh = vec![0x00, 0x02, 0x00, 0x01];
        afh.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0, 0, 0, 0, 0x80]);
        assert!(sink.on_radio(HCI_OPCODE_READ_AFH_CHANNEL_MAP, &afh));
        let radio = sink.shared.state().radio;
        assert_eq!(radio.afh_in_use, Some(40));
        assert_eq!(radio.afh_map.map(|m| m[9]), Some(0), "bit 79 is reserved");
        // A refusal: no reading
        assert!(sink.on_radio(HCI_OPCODE_READ_RSSI, &[0x12, 0x02, 0x00, 0x00]));
        assert_eq!(sink.shared.state().radio.rssi, None);
        // An answer without a handle (Unknown HCI Command) is nobody's here
        assert!(!sink.on_radio(HCI_OPCODE_READ_RSSI, &[0x01]));
        // The link went down
        sink.link_down(0x0002);
        assert_eq!(sink.shared.state().radio, SinkRadio::default());
        assert!(!sink.on_radio(HCI_OPCODE_READ_RSSI, &rssi));
    }
}
