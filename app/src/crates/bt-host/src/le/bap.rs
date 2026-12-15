//! BAP unicast client (v1 le_audio_bap.{h,cpp}).
//!
//! [`read_device`]: PACS client (Sink / Source PAC records, Sink / Source
//! Audio Locations, Available / Supported Audio Contexts) and ASCS client
//! (Sink / Source ASEs, ASE Control Point), notifications enabled, once per
//! connection.
//!
//! [`Unicast`]: the BAP unicast procedure for a StreamPlan over one or more
//! devices, a state machine on the BTstack thread:
//!
//! ```text
//! Config Codec (all planned ASEs)   -> Codec Configured
//! LE Set CIG Parameters (one CIG for the group; framed when an ASE's
//!   Preferred_Framing says unframed is not supported)
//! Config QoS                        -> QoS Configured
//! Enable (Streaming Audio Contexts + CCID List from the modules; waits
//!   for an Available Audio Contexts notification when none is available:
//!   "no audio context available for Enable")
//! LE Create CIS (all at once) + ISO data paths
//! Sink ASEs: the server's Receiver Start Ready -> Streaming
//! Source ASEs (a conversational plan, the microphone): our Receiver
//!   Start Ready once the CIS is up -> Streaming; ISO data to iso_recv
//! ISO SDUs (iso_send) on the CIS with a sink ASE
//! ```
//!
//! The source direction gets its own QoS (P->C in LE Set CIG Parameters,
//! the source preset in Config QoS) and Enable contexts (Available Source
//! Contexts). And back: Disable -> QoS Configured (source ASEs: Disabling,
//! our Receiver Stop Ready, then QoS Configured), HCI Disconnect of the CIS
//! ("disconnecting CIS"; servers may keep an ASE in Releasing until the CIS
//! is gone), Release -> Idle, LE Remove CIG. Each step has a timeout; a
//! failing step tears down what was set up and reports why.
//!
//! The state machine reaches BTstack, the devices and the core through
//! [`UnicastEnv`] (the LE core; a fake in the tests).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use btstack_sys::consts::{ERROR_CODE_ACL_CONNECTION_ALREADY_EXISTS, ERROR_CODE_MEMORY_CAPACITY_EXCEEDED};
use btstack_sys::{CigParams, CisParams, events};
use le_audio::defs::*;
use le_audio::pacs_ascs::{
    Ase, ConfigCodec, ConfigQos, cp_ase_ids, cp_config_codec, cp_config_qos, cp_receiver_start_ready,
    cp_receiver_stop_ready, cp_with_metadata, enable_metadata, parse_ase_value, parse_pac_records,
};
use le_audio::plan::{
    CisPlan, PlannedAse, StreamPlan, choose_streaming_contexts, codec_config_ltvs, source_codec_config_ltvs,
};
use le_audio::presets::StreamPreset;

use super::LeDeviceId;
use super::core::{CON_HANDLE_INVALID, LeCtx, LeDevice};
use super::gatt_client::{GattChar, PROPERTY_INDICATE, PROPERTY_NOTIFY};
use super::iso_send::cis_queue_share;

/// Completion of [`read_device`]: true when done (also without PACS /
/// ASCS), false when the link went down or a read failed
pub type ReadDeviceDone = Box<dyn FnOnce(&mut LeCtx<'_>, bool)>;

/// What read_device does with a value (read or notified)
type OnValue = Rc<dyn Fn(&mut LeCtx<'_>, &[u8])>;

/// Read PACS and ASCS of a device and subscribe to their notifications.
/// `done(true)` also when the device has neither (then has_pacs / has_ascs
/// stay false).
pub fn read_device(ctx: &mut LeCtx<'_>, dev: LeDeviceId, done: ReadDeviceDone) {
    let Some(d) = ctx.device_mut(dev) else { return };
    let con = d.acl;
    d.sink_pacs.clear();
    d.source_pacs.clear();
    d.ases.clear();
    d.ase_cp_handle = 0;
    d.has_pacs = d.find_service(UUID_SERVICE_PACS).is_some();
    d.has_ascs = d.find_service(UUID_SERVICE_ASCS).is_some();
    let sink_pacs: Vec<GattChar> = d.find_chars(UUID_SERVICE_PACS, UUID_CHR_SINK_PAC).into_iter().cloned().collect();
    let locations = d.find_char(UUID_SERVICE_PACS, UUID_CHR_SINK_AUDIO_LOCATIONS).cloned();
    let source_pacs: Vec<GattChar> =
        d.find_chars(UUID_SERVICE_PACS, UUID_CHR_SOURCE_PAC).into_iter().cloned().collect();
    let source_locations = d.find_char(UUID_SERVICE_PACS, UUID_CHR_SOURCE_AUDIO_LOCATIONS).cloned();
    let available = d.find_char(UUID_SERVICE_PACS, UUID_CHR_AVAILABLE_AUDIO_CONTEXTS).cloned();
    let supported = d.find_char(UUID_SERVICE_PACS, UUID_CHR_SUPPORTED_AUDIO_CONTEXTS).cloned();
    let sink_ases: Vec<GattChar> = d.find_chars(UUID_SERVICE_ASCS, UUID_CHR_SINK_ASE).into_iter().cloned().collect();
    let source_ases: Vec<GattChar> =
        d.find_chars(UUID_SERVICE_ASCS, UUID_CHR_SOURCE_ASE).into_iter().cloned().collect();
    let cp = d.find_char(UUID_SERVICE_ASCS, UUID_CHR_ASE_CONTROL_POINT).cloned();
    tracing::debug!(
        "LE Audio: {}: reading PACS / ASCS: sink PAC {:04X?}, locations {:04X?}, available {:04X?}, supported {:04X?}, \
         sink ASE {:04X?}, source ASE {:04X?}, control point {:04X?}",
        d.addr,
        sink_pacs.iter().map(|c| c.value_handle).collect::<Vec<_>>(),
        locations.as_ref().map(|c| c.value_handle),
        available.as_ref().map(|c| c.value_handle),
        supported.as_ref().map(|c| c.value_handle),
        sink_ases.iter().map(|c| c.value_handle).collect::<Vec<_>>(),
        source_ases.iter().map(|c| c.value_handle).collect::<Vec<_>>(),
        cp.as_ref().map(|c| c.value_handle)
    );
    ctx.core.sink_pacs_by_char.retain(|(c, _), _| *c != con);
    ctx.core.source_pacs_by_char.retain(|(c, _), _| *c != con);

    // Everything queued below counts; done() once all completed
    let counter = Rc::new(RefCell::new(Counter { pending: 0, done: Some(done) }));
    let begin = |counter: &Rc<RefCell<Counter>>| counter.borrow_mut().pending += 1;
    let subscribe = |ctx: &mut LeCtx<'_>, chr: &GattChar| {
        if chr.properties & (PROPERTY_NOTIFY | PROPERTY_INDICATE) == 0 {
            return;
        }
        begin(&counter);
        let ind = chr.properties & PROPERTY_NOTIFY == 0;
        let h = chr.value_handle;
        let c = counter.clone();
        ctx.gatt().subscribe(
            con,
            chr,
            ind,
            Some(Box::new(move |ctx, status| {
                if status != 0 {
                    tracing::warn!("LE Audio: enabling notifications of 0x{h:04x} failed (0x{status:02x})");
                } else {
                    tracing::debug!(
                        "LE Audio: {} enabled on 0x{h:04X}",
                        if ind { "indications" } else { "notifications" }
                    );
                }
                Counter::end(&c, ctx);
            })),
        );
    };
    // A read of `h` into on_value, and its notifications
    let read_and_listen = |ctx: &mut LeCtx<'_>, h: u16, on_value: OnValue, listen: bool| {
        begin(&counter);
        let c = counter.clone();
        let f = on_value.clone();
        ctx.gatt().read(
            con,
            h,
            Box::new(move |ctx, status, v| {
                if status == 0 {
                    f(ctx, v);
                } else {
                    tracing::debug!("LE Audio: read of 0x{h:04X} failed (ATT 0x{status:02X})");
                }
                Counter::end(&c, ctx);
            }),
        );
        if listen {
            ctx.gatt().listen(con, h, Box::new(move |ctx, v| on_value(ctx, v)));
        }
    };

    // ---- PACS ----
    for chr in &sink_pacs {
        let h = chr.value_handle;
        let on_value = Rc::new(move |ctx: &mut LeCtx<'_>, v: &[u8]| {
            let Some(d) = ctx.device_on(dev, con) else { return };
            tracing::debug!("LE Audio: {}: Sink PAC 0x{h:04X}: {v:02X?}", d.addr);
            let Some(recs) = parse_pac_records(v) else {
                tracing::warn!("LE Audio: {}: malformed Sink PAC ({} bytes)", d.addr, v.len());
                return;
            };
            ctx.core.sink_pacs_by_char.insert((con, h), recs);
            let all: Vec<_> = ctx
                .core
                .sink_pacs_by_char
                .iter()
                .filter(|((c, _), _)| *c == con)
                .flat_map(|(_, r)| r.iter().cloned())
                .collect();
            if let Some(d) = ctx.device_mut(dev) {
                d.sink_pacs = all;
            }
        });
        read_and_listen(ctx, h, on_value, true);
        subscribe(ctx, chr);
    }
    for chr in &source_pacs {
        let h = chr.value_handle;
        let on_value = Rc::new(move |ctx: &mut LeCtx<'_>, v: &[u8]| {
            let Some(d) = ctx.device_on(dev, con) else { return };
            tracing::debug!("LE Audio: {}: Source PAC 0x{h:04X}: {v:02X?}", d.addr);
            let Some(recs) = parse_pac_records(v) else {
                tracing::warn!("LE Audio: {}: malformed Source PAC ({} bytes)", d.addr, v.len());
                return;
            };
            ctx.core.source_pacs_by_char.insert((con, h), recs);
            let all: Vec<_> = ctx
                .core
                .source_pacs_by_char
                .iter()
                .filter(|((c, _), _)| *c == con)
                .flat_map(|(_, r)| r.iter().cloned())
                .collect();
            if let Some(d) = ctx.device_mut(dev) {
                d.source_pacs = all;
            }
        });
        read_and_listen(ctx, h, on_value, true);
        subscribe(ctx, chr);
    }
    if let Some(chr) = &source_locations {
        let on_value = Rc::new(move |ctx: &mut LeCtx<'_>, v: &[u8]| {
            if let Some(d) = ctx.device_on_mut(dev, con)
                && v.len() >= 4
            {
                d.source_locations = u32::from_le_bytes([v[0], v[1], v[2], v[3]]);
                tracing::debug!("LE Audio: {}: source audio locations 0x{:08X}", d.addr, d.source_locations);
            }
        });
        read_and_listen(ctx, chr.value_handle, on_value, true);
        subscribe(ctx, chr);
    }
    if let Some(chr) = &locations {
        let on_value = Rc::new(move |ctx: &mut LeCtx<'_>, v: &[u8]| {
            if let Some(d) = ctx.device_on_mut(dev, con)
                && v.len() >= 4
            {
                d.sink_locations = u32::from_le_bytes([v[0], v[1], v[2], v[3]]);
                tracing::debug!("LE Audio: {}: sink audio locations 0x{:08X}", d.addr, d.sink_locations);
            }
        });
        read_and_listen(ctx, chr.value_handle, on_value, true);
        subscribe(ctx, chr);
    }
    if let Some(chr) = &available {
        let on_value = Rc::new(move |ctx: &mut LeCtx<'_>, v: &[u8]| {
            if let Some(d) = ctx.device_on_mut(dev, con)
                && v.len() >= 4
            {
                d.available_sink_contexts = u16::from_le_bytes([v[0], v[1]]);
                d.available_source_contexts = u16::from_le_bytes([v[2], v[3]]);
                tracing::debug!(
                    "LE Audio: {}: available contexts sink 0x{:04X} source 0x{:04X}",
                    d.addr,
                    d.available_sink_contexts,
                    d.available_source_contexts
                );
                ctx.with_unicast(|u, env| u.on_available_contexts(env, dev));
            }
        });
        read_and_listen(ctx, chr.value_handle, on_value, true);
        subscribe(ctx, chr);
    }
    if let Some(chr) = &supported {
        let on_value = Rc::new(move |ctx: &mut LeCtx<'_>, v: &[u8]| {
            if let Some(d) = ctx.device_on_mut(dev, con)
                && v.len() >= 4
            {
                d.supported_sink_contexts = u16::from_le_bytes([v[0], v[1]]);
                d.supported_source_contexts = u16::from_le_bytes([v[2], v[3]]);
                tracing::debug!(
                    "LE Audio: {}: supported contexts sink 0x{:04X} source 0x{:04X}",
                    d.addr,
                    d.supported_sink_contexts,
                    d.supported_source_contexts
                );
            }
        });
        read_and_listen(ctx, chr.value_handle, on_value, false);
    }

    // ---- ASCS ----
    for (chars, sink) in [(&sink_ases, true), (&source_ases, false)] {
        for chr in chars {
            let h = chr.value_handle;
            // The ASE ID is only known from the value: keep the entry by
            // handle until the read fills it in
            if let Some(d) = ctx.device_mut(dev) {
                d.ases.push(Ase { sink, value_handle: h, ..Ase::default() });
            }
            let on_value = Rc::new(move |ctx: &mut LeCtx<'_>, v: &[u8]| on_ase_value(ctx, dev, con, h, v));
            read_and_listen(ctx, h, on_value, true);
            subscribe(ctx, chr);
        }
    }
    if let Some(chr) = &cp {
        if let Some(d) = ctx.device_mut(dev) {
            d.ase_cp_handle = chr.value_handle;
        }
        ctx.gatt().listen(
            con,
            chr.value_handle,
            Box::new(move |ctx, v| {
                if ctx.device_on(dev, con).is_some() {
                    ctx.with_unicast(|u, env| u.on_cp_response(env, dev, v));
                }
            }),
        );
        subscribe(ctx, chr);
    }

    // Summary once everything queued above completed
    begin(&counter);
    let c = counter.clone();
    ctx.core.gatt.barrier(
        con,
        Box::new(move |ctx, _| {
            if let Some(d) = ctx.device_on(dev, con) {
                tracing::info!(
                    "LE Audio: {}: PACS {}, sink locations 0x{:08x}, contexts available 0x{:04x} supported 0x{:04x}; \
                     sink PAC: {}",
                    d.addr,
                    if d.has_pacs { "yes" } else { "no" },
                    d.sink_locations,
                    d.available_sink_contexts,
                    d.supported_sink_contexts,
                    le_audio::pacs_ascs::describe_pac_records(&d.sink_pacs)
                );
                tracing::info!(
                    "LE Audio: {}: ASCS {}, {} sink ASE(s), {} ASE(s) in all, control point 0x{:04x}",
                    d.addr,
                    if d.has_ascs { "yes" } else { "no" },
                    d.sink_ase_count(),
                    d.ases.len(),
                    d.ase_cp_handle
                );
                if d.source_ase_count() > 0 || !d.source_pacs.is_empty() {
                    tracing::info!(
                        "LE Audio: {}: microphone: {} source ASE(s), source locations 0x{:08x}, contexts available \
                         0x{:04x} supported 0x{:04x}; source PAC: {}",
                        d.addr,
                        d.source_ase_count(),
                        d.source_locations,
                        d.available_source_contexts,
                        d.supported_source_contexts,
                        le_audio::pacs_ascs::describe_pac_records(&d.source_pacs)
                    );
                }
            }
            Counter::end(&c, ctx);
        }),
    );
}

/// An ASE value (read or notified): the device's ASE, then the state
/// machine
pub(crate) fn on_ase_value(ctx: &mut LeCtx<'_>, dev: LeDeviceId, con: u16, h: u16, v: &[u8]) {
    let Some(d) = ctx.device_on_mut(dev, con) else { return };
    let addr = d.addr;
    let Some(ase) = d.ases.iter_mut().find(|a| a.value_handle == h) else { return };
    let mut parsed = ase.clone();
    if !parse_ase_value(v, &mut parsed) {
        tracing::warn!("LE Audio: {addr}: malformed ASE value ({} bytes)", v.len());
        return;
    }
    let old = ase.state;
    tracing::debug!("LE Audio: {addr}: ASE value 0x{h:04X} {v:02X?} -> {parsed:?}");
    *ase = parsed;
    let (id, state, sink) = (ase.id, ase.state, ase.sink);
    if old != state {
        tracing::info!("LE Audio: {addr} ASE {id} ({}): {}", if sink { "sink" } else { "source" }, state.name());
    }
    ctx.with_unicast(|u, env| u.on_ase_update(env, dev, id));
}

/// Operations of read_device still to complete
struct Counter {
    pending: usize,
    done: Option<ReadDeviceDone>,
}

impl Counter {
    fn end(c: &Rc<RefCell<Counter>>, ctx: &mut LeCtx<'_>) {
        let done = {
            let mut c = c.borrow_mut();
            c.pending = c.pending.saturating_sub(1);
            if c.pending == 0 { c.done.take() } else { None }
        };
        if let Some(d) = done {
            d(ctx, true);
        }
    }
}

// ============================================================================
// Unicast stream
// ============================================================================

const START_STEP_TIMEOUT_MS: u32 = 8000;
const STOP_STEP_TIMEOUT_MS: u32 = 3000;
/// While stopping, the ASEs that are not there yet are read again this
/// often: a server's notifications may arrive out of order (the emulator's
/// Bumble sent Idle before Releasing), leaving a stale state that only the
/// step timeout would end
const REFRESH_MS: u32 = 500;
/// After the CIS are up, the ASEs that are not Streaming yet are read again
/// this often: EarFun earbuds left ASE 2 in Enabling with its CIS up and sent
/// nothing more (issue #86); the read tells a lost notification from a
/// server that did not start
const WAIT_REFRESH_MS: u32 = 2000;

/// Developer > Debug: LE Set CIG Parameters values that replace what the
/// plan and the servers' preferences give (Config QoS gets the same), for
/// trying a controller's ISO interval choice without a new build (issue
/// #86). Taken as they are: no server preference caps them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CigOverrides {
    /// Max transport latency C->P in ms; 0: as planned
    pub latency_c_to_p_ms: u16,
    /// Max transport latency P->C in ms; 0: as planned
    pub latency_p_to_c_ms: u16,
    /// RTN C->P; None: as planned
    pub rtn_c_to_p: Option<u8>,
    /// RTN P->C; None: as planned
    pub rtn_p_to_c: Option<u8>,
    /// Interleaved packing instead of sequential
    pub interleaved: bool,
}

static CIG_OVERRIDES: std::sync::Mutex<CigOverrides> = std::sync::Mutex::new(CigOverrides {
    latency_c_to_p_ms: 0,
    latency_p_to_c_ms: 0,
    rtn_c_to_p: None,
    rtn_p_to_c: None,
    interleaved: false,
});

/// Developer > Debug's jitter buffer margin (sets over the controller
/// queue at the start); u8::MAX: the default
static BUFFER_MARGIN: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(u8::MAX);

/// Sets the jitter buffer margin of the next LE Audio stream (unicast and
/// broadcast; frames, capped at 7); None: the default (3)
pub fn set_buffer_margin(margin: Option<u8>) {
    BUFFER_MARGIN.store(margin.unwrap_or(u8::MAX), std::sync::atomic::Ordering::Release);
}

/// [`set_buffer_margin`]'s value
pub(crate) fn buffer_margin() -> Option<u8> {
    Some(BUFFER_MARGIN.load(std::sync::atomic::Ordering::Acquire)).filter(|&m| m != u8::MAX)
}

/// Game Mode (vendor codec, experimental) may be planned: set by the core
/// in a build with its encoder while the Developer setting is on, or for a
/// developer replay
static GAME_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Lets the next LE Audio streams offer and plan Game Mode (a device's own
/// preset only) or not (the default)
pub fn set_game_mode(on: bool) {
    GAME_MODE.store(on, std::sync::atomic::Ordering::Release);
}

/// [`set_game_mode`]'s value
pub(crate) fn game_mode() -> bool {
    GAME_MODE.load(std::sync::atomic::Ordering::Acquire)
}

/// Game Mode's flush timeout C->P (ISO intervals an SDU may be sent in);
/// 0: [`GAME_FLUSH_TIMEOUT_DEFAULT`]
static GAME_FLUSH_TIMEOUT: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Game Mode's flush timeout when none is set: 3 intervals (12.5 ms at
/// 5 ms) kept a BNC500 on a Realtek adapter clean where 1 lost about one
/// SDU a second
pub const GAME_FLUSH_TIMEOUT_DEFAULT: u8 = 3;

/// Sets the flush timeout of the next Game Mode CIG (1..=8 intervals; 0:
/// the default)
pub fn set_game_flush_timeout(ft: u8) {
    GAME_FLUSH_TIMEOUT.store(ft.min(8), std::sync::atomic::Ordering::Release);
}

/// [`set_game_flush_timeout`]'s value, the default for 0
pub(crate) fn game_flush_timeout() -> u8 {
    match GAME_FLUSH_TIMEOUT.load(std::sync::atomic::Ordering::Acquire) {
        0 => GAME_FLUSH_TIMEOUT_DEFAULT,
        ft => ft,
    }
}

/// Developer > Debug: a CIS a frame behind the others is left as it is
static REALIGN_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Turns the realignment of a CIS that plays a frame behind the others off
/// (true) or on again (the default); followed while a stream runs
pub fn set_realign_off(off: bool) {
    REALIGN_OFF.store(off, std::sync::atomic::Ordering::Release);
}

/// [`set_realign_off`]'s value
pub(crate) fn realign_off() -> bool {
    REALIGN_OFF.load(std::sync::atomic::Ordering::Acquire)
}

/// Developer > Debug: the unicast jitter buffer covers the sender's lead,
/// not the controller's queue
static SHORT_PREFILL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The next unicast stream's jitter buffer covers the CIS sender's lead
/// (true) or the SDUs the controller queues per CIS (the default). They
/// differ where the controller queues more than the lead: a MediaTek
/// controller's 12 SDUs per CIS, 100 ms more audio held back
pub fn set_short_prefill(on: bool) {
    SHORT_PREFILL.store(on, std::sync::atomic::Ordering::Release);
}

/// [`set_short_prefill`]'s value
pub(crate) fn short_prefill() -> bool {
    SHORT_PREFILL.load(std::sync::atomic::Ordering::Acquire)
}

/// Developer > Debug: the SDU sets the CIS sender runs ahead of real time;
/// 0: the default (iso_send's LEAD_SETS)
static SEND_LEAD: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The most [`set_send_lead`] takes
pub const SEND_LEAD_MAX: u8 = 4;

/// Sets how many SDU sets the CIS sender hands to the controller ahead of
/// their interval (1..=[`SEND_LEAD_MAX`]; 0: the default, 2). Each set less
/// is a frame less delay, and a frame less room for a late timer. Followed
/// while a stream runs; its queue and prefill are sized when it starts
pub fn set_send_lead(sets: u8) {
    SEND_LEAD.store(sets.min(SEND_LEAD_MAX), std::sync::atomic::Ordering::Release);
}

/// [`set_send_lead`]'s value; None: the default
pub(crate) fn send_lead() -> Option<u8> {
    Some(SEND_LEAD.load(std::sync::atomic::Ordering::Acquire)).filter(|&n| n != 0)
}

/// Developer > Debug: the jitter buffer gives back what it holds beyond its
/// first prefill
static BUFFER_TRIM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The next LE Audio stream's jitter buffer drops a set once it held more
/// than its first prefill for a while (true), or keeps what underruns and
/// clock drift added (the default); unicast and broadcast
pub fn set_buffer_trim(on: bool) {
    BUFFER_TRIM.store(on, std::sync::atomic::Ordering::Release);
}

/// [`set_buffer_trim`]'s value
pub(crate) fn buffer_trim() -> bool {
    BUFFER_TRIM.load(std::sync::atomic::Ordering::Acquire)
}

/// Sets the overrides the next CIG is created with (default: none)
/// The presentation delay LC3 LL asks of the sinks of a low-latency
/// preset (Target_Latency low), as GMAP's game settings ask: BAP's 40 ms
/// is only its presets' default, and earbuds that take 8 to 40 ms played
/// LC3 LL 40 ms after the SDU arrived (issue #86)
pub const LOW_LATENCY_PRESENTATION_DELAY_US: u32 = 10_000;

/// The sinks' presentation delay for `preset` within `range`, the delays
/// every sink ASE supports (lowest, highest): the preset's. With
/// `low_latency` (LC3 LL, not a preset chosen by hand: that one keeps its
/// own delay) a low-latency preset asks for at most
/// [`LOW_LATENCY_PRESENTATION_DELAY_US`], but not below `preferred_min`,
/// the lowest delay every sink ASE prefers (0: none named one)
fn sink_presentation_delay(preset: &StreamPreset, low_latency: bool, range: (u32, u32), preferred_min: u32) -> u32 {
    let wanted = if low_latency && preset.target_latency == TARGET_LATENCY_LOW {
        preset.presentation_delay_us.min(LOW_LATENCY_PRESENTATION_DELAY_US.max(preferred_min))
    } else {
        preset.presentation_delay_us
    };
    wanted.min(range.1).max(range.0)
}

pub fn set_cig_overrides(o: CigOverrides) {
    *CIG_OVERRIDES.lock().unwrap_or_else(|e| e.into_inner()) = o;
}

fn cig_overrides() -> CigOverrides {
    *CIG_OVERRIDES.lock().unwrap_or_else(|e| e.into_inner())
}

/// Max transport latency (0..=4000 ms) and RTN (0..=15) out of range are
/// clamped
fn apply_overrides(o: CigOverrides, latency: &mut [u16; 2], rtn: &mut [u8; 2], packing: &mut u8) -> bool {
    let mut any = false;
    for (v, ms) in latency.iter_mut().zip([o.latency_c_to_p_ms, o.latency_p_to_c_ms]) {
        if ms != 0 {
            *v = ms.clamp(5, 4000);
            any = true;
        }
    }
    for (v, r) in rtn.iter_mut().zip([o.rtn_c_to_p, o.rtn_p_to_c]) {
        if let Some(r) = r {
            *v = r.min(15);
            any = true;
        }
    }
    if o.interleaved {
        *packing = 1;
        any = true;
    }
    any
}

/// Step of the unicast procedure
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Phase {
    #[default]
    Idle,
    ConfigCodec,
    CreateCig,
    ConfigQos,
    Enable,
    CreateCis,
    WaitStreaming,
    Streaming,
    Disable,
    Release,
    RemoveCig,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Phase::Idle => "idle",
            Phase::ConfigCodec => "Config Codec",
            Phase::CreateCig => "Set CIG Parameters",
            Phase::ConfigQos => "Config QoS",
            Phase::Enable => "Enable",
            Phase::CreateCis => "Create CIS",
            Phase::WaitStreaming => "Receiver Start Ready",
            Phase::Streaming => "streaming",
            Phase::Disable => "Disable",
            Phase::Release => "Release",
            Phase::RemoveCig => "Remove CIG",
        }
    }

    fn stopping(self) -> bool {
        matches!(self, Phase::Disable | Phase::Release | Phase::RemoveCig)
    }
}

/// Completion of [`Unicast::start`]: Ok, or why it failed
pub type UnicastDone = Box<dyn FnOnce(Result<(), String>)>;

/// Completion of [`Unicast::stop`]
pub type UnicastStopped = Box<dyn FnOnce()>;

/// The timers of the state machine
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnicastTimer {
    /// The step timeout ([`Unicast::on_timeout`])
    Step,
    /// Retry of the CIS disconnections ([`Unicast::drop_cis`])
    Drop,
    /// Reading the ASEs again while stopping ([`Unicast::on_refresh`])
    Refresh,
    /// The CIG removal put off in a CIS event ([`Unicast::on_remove_timer`])
    Remove,
}

impl UnicastTimer {
    pub(crate) const ALL: usize = 4;
}

/// What the state machine needs of the LE core
pub trait UnicastEnv {
    /// The device with this id (`CisPlan::device_id`)
    fn device(&self, id: u32) -> Option<&LeDevice>;
    /// A write to the device's ASE Control Point (`what` for the log)
    fn cp_write(&mut self, device: u32, value: Vec<u8>, what: &'static str);
    /// The CCIDs of the modules for Enable with these contexts
    fn ccids(&mut self, contexts: u16) -> Vec<u8>;
    fn cig_create(&mut self, params: &CigParams) -> u8;
    /// LC3 LL is chosen (`BtHost::le_low_latency`)
    fn low_latency(&self) -> bool {
        false
    }
    /// Developer > Debug's CIG values ([`set_cig_overrides`])
    fn cig_overrides(&self) -> CigOverrides {
        cig_overrides()
    }
    fn cig_remove(&mut self, cig_id: u8) -> u8;
    fn cis_create(&mut self, cig_id: u8, cis_handles: &[u16], acl_handles: &[u16]) -> u8;
    fn can_send_command(&self) -> bool;
    /// HCI Disconnect of a CIS
    fn disconnect_cis(&mut self, handle: u16) -> u8;
    /// Total_Num_ISO_Data_Packets of the controller
    fn iso_packet_count(&self) -> u8;
    /// `queue_share`: the most SDUs a CIS may queue in the controller
    /// `max_latency_ms`: the CIG's max transport latency C->P
    fn start_sending(&mut self, cis_handles: &[u16], queue_share: u8, frame_us: u32, max_latency_ms: u16);
    fn stop_sending(&mut self);
    /// The microphone: ISO data of these CIS (source CIS in plan order) to
    /// the receiver
    fn start_receiving(&mut self, cis_handles: &[u16]);
    fn stop_receiving(&mut self);
    /// A CIS of the stream went down (the sender stops waiting for it)
    fn cis_down(&mut self, handle: u16);
    /// The running stream broke (BtHost::le_stream_lost)
    fn stream_lost(&mut self, why: &str);
    /// A device of the running stream lost its link (or its CIS) while
    /// another one plays on (BtHost::le_stream_dropped)
    fn member_lost(&mut self, device: u32, why: &str);
    /// The last device that streamed ended its ASE, its link still up
    /// (BtHost::le_stream_dropped has it too); stream_lost comes next
    fn device_left(&mut self, device: u32);
    /// Audio flows (true) or stopped (false): the modules' on_stream_state
    fn stream_state(&mut self, plan: &StreamPlan, streaming: bool);
    fn arm(&mut self, timer: UnicastTimer, ms: u32);
    fn disarm(&mut self, timer: UnicastTimer);
    /// Read an ASE's value again (it comes to on_ase_update)
    fn read_ase(&mut self, device: u32, ase_id: u8);
}

/// The BAP unicast state machine (one stream at a time)
#[derive(Default)]
pub struct Unicast {
    phase: Phase,
    plan: Option<StreamPlan>,
    start_done: Option<UnicastDone>,
    stop_done: Vec<UnicastStopped>,
    /// Created in BTstack, not removed yet
    cig_exists: bool,
    /// cig_create waiting for GAP_SUBEVENT_CIG_CREATED
    cig_pending: bool,
    cig_removing: bool,
    /// GAP_SUBEVENT_CIS_CREATED still to come
    cis_pending: usize,
    /// Inside on_cis_created (BTstack is still handling the CIS event)
    in_cis_event: bool,
    cis_up: usize,
    /// start() not reported yet
    starting: bool,
    fail_reason: String,
    latency_ms: u16,
    phy: u8,
    /// CIG / Config QoS: 0 unframed, 1 framed
    framing: u8,
    /// Enable waits for an available context
    waiting_contexts: bool,
    /// CIS handles established, not down yet
    cis_connected: Vec<u16>,
    /// HCI Disconnect still to send
    cis_to_drop: Vec<u16>,
    /// HCI Disconnect sent, waiting for the event
    cis_dropping: Vec<u16>,
    /// The source direction (P->C): max transport latency
    latency_src_ms: u16,
    /// RTN C->P and P->C of the CIG (Config QoS sends the same)
    rtn: [u8; 2],
    /// Source ASEs (device, ASE) Receiver Start Ready / Stop Ready went to
    start_ready_sent: Vec<(u32, u8)>,
    stop_ready_sent: Vec<(u32, u8)>,
    /// Devices that rejected the Enable metadata: (device, fallback level)
    /// they got Enable again with (enable_metadata_level)
    enable_fallback: Vec<(u32, u8)>,
    /// Config Codec waits for a planned ASE still Releasing from the stream
    /// before (servers may take seconds, longer than the stop's Release
    /// step: the SOUNDPEATS Air6 Pro's ASE 1 3.3-6.7 s); written to then,
    /// such an ASE rejects it (response 0x04, invalid transition)
    waiting_release: bool,
    /// ASEs (device, ASE) Config Codec went to whose new value has not come
    /// yet. A server that kept the last stream's configuration has them
    /// Codec Configured all along, with the preferences (max transport
    /// latency, RTN) of that configuration: the first ASE's notification
    /// alone moved on to the CIG with the other ASEs' old ones (PR #809:
    /// 15 / 8 ms of a 7.5 ms attempt for 10 ms frames, Set CIG Parameters
    /// 0x11)
    codec_pending: Vec<(u32, u8)>,
}

/// Plainer Enable metadata levels after a rejection (enable_ases)
const ENABLE_FALLBACK_LEVELS: u8 = 2;

/// The Enable entries (ASE id, metadata) of one device's ASEs. Level 0:
/// the chosen Streaming Audio Contexts plus the CCID List of the content
/// control services the modules tie to them. Level 1: one context for
/// every ASE (the microphone's while there is one), no CCID List. Level 2:
/// Unspecified, no CCID List.
fn enable_ases(env: &mut dyn UnicastEnv, plan: &StreamPlan, ases: &[PlannedAse], level: u8) -> Vec<(u8, Vec<u8>)> {
    let src_contexts = plan.source.as_ref().map_or(0, |s| s.contexts);
    let mut metadata = |contexts: u16, what: &str| {
        let (contexts, mut ccids) = match level {
            // A vendor codec as the reference dongle enables it: no CCID List
            0 if plan.preset.vendor.is_some() => (contexts, Vec::new()),
            0 => (contexts, env.ccids(contexts)),
            1 => ((if src_contexts != 0 { src_contexts } else { contexts }).isolate_lowest_one(), Vec::new()),
            _ => (CONTEXT_UNSPECIFIED, Vec::new()),
        };
        ccids.sort_unstable();
        ccids.dedup();
        let meta = enable_metadata(contexts, &ccids);
        tracing::debug!("LE Audio: Enable metadata{what} {meta:02X?}");
        if !ccids.is_empty() || level > 0 {
            let list: Vec<String> = ccids.iter().map(|c| c.to_string()).collect();
            tracing::info!(
                "LE Audio: Enable metadata{what}: contexts 0x{contexts:04x}, CCID list {}",
                if list.is_empty() { "none".to_string() } else { list.join(",") }
            );
        }
        meta
    };
    let meta = metadata(plan.contexts, "");
    let src_meta = if src_contexts != 0 { metadata(src_contexts, " (microphone)") } else { Vec::new() };
    ases.iter().map(|a| (a.ase_id, if a.sink { meta.clone() } else { src_meta.clone() })).collect()
}

/// The planned ASEs (sink and source) of each device, by device id (one CP
/// write per device)
fn by_device(plan: &StreamPlan) -> BTreeMap<u32, Vec<PlannedAse>> {
    let mut m: BTreeMap<u32, Vec<PlannedAse>> = BTreeMap::new();
    for a in plan.ases() {
        m.entry(a.device_id).or_default().push(a);
    }
    m
}

fn connected(env: &dyn UnicastEnv, id: u32) -> bool {
    env.device(id).is_some_and(|d| d.connected())
}

fn ase_of<'e>(env: &'e dyn UnicastEnv, a: &PlannedAse) -> Option<&'e Ase> {
    env.device(a.device_id)?.ase(a.ase_id)
}

/// How often the ASEs are read again in this step (on_refresh); None: not
fn refresh_ms(p: Phase) -> Option<u32> {
    match p {
        Phase::WaitStreaming => Some(WAIT_REFRESH_MS),
        Phase::Disable | Phase::Release => Some(REFRESH_MS),
        _ => None,
    }
}

/// All planned ASEs satisfy pred (devices that are gone count as done while
/// stopping)
fn all_ases(env: &dyn UnicastEnv, plan: &StreamPlan, stopping: bool, pred: impl Fn(AseState) -> bool) -> bool {
    plan.ases().iter().all(|a| {
        if !connected(env, a.device_id) {
            return stopping;
        }
        ase_of(env, a).is_some_and(|s| pred(s.state))
    })
}

impl Unicast {
    #[cfg(test)]
    pub fn phase(&self) -> Phase {
        self.phase
    }

    #[cfg(test)]
    pub fn plan(&self) -> Option<&StreamPlan> {
        self.plan.as_ref()
    }

    #[cfg(test)]
    pub fn streaming(&self) -> bool {
        self.phase == Phase::Streaming
    }

    pub fn busy(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// Does the stream use this ACL or CIS handle?
    pub fn uses_handle(&self, handle: u16) -> bool {
        self.phase != Phase::Idle
            && self.plan.as_ref().is_some_and(|p| p.cis.iter().any(|c| c.acl == handle || c.cis_handle == handle))
    }

    pub fn start(&mut self, env: &mut dyn UnicastEnv, plan: StreamPlan, done: UnicastDone) {
        tracing::info!("LE Audio: starting unicast stream: {}", plan.describe());
        for c in &plan.cis {
            if c.has_sink() {
                let locs: Vec<String> = c.channels.iter().map(|ch| format!("0x{:x}", ch.allocation)).collect();
                tracing::info!(
                    "LE Audio:   CIS {}: device {} ASE {}, locations {}, SDU {} bytes",
                    c.cis_id,
                    c.device_id,
                    c.ase_id,
                    locs.join(","),
                    c.sdu_len(plan.preset.octets)
                );
            }
            if let Some(s) = c.source_ase {
                tracing::info!(
                    "LE Audio:   CIS {}: device {} source ASE {} (microphone), location 0x{:x}, SDU {} bytes",
                    c.cis_id,
                    c.device_id,
                    s.ase_id,
                    s.allocation,
                    s.sdu_len()
                );
            }
        }
        if let Some(s) = plan.describe_source() {
            tracing::info!("LE Audio: {s}");
        }
        self.start_ready_sent.clear();
        self.stop_ready_sent.clear();
        self.enable_fallback.clear();
        self.plan = Some(plan);
        self.start_done = Some(done);
        self.starting = true;
        self.fail_reason.clear();
        self.cis_up = 0;
        self.cis_pending = 0;
        self.waiting_contexts = false;
        self.cis_connected.clear();
        self.cis_to_drop.clear();
        self.cis_dropping.clear();
        env.disarm(UnicastTimer::Drop);
        env.disarm(UnicastTimer::Remove);
        self.enter(env, Phase::ConfigCodec);
    }

    pub fn stop(&mut self, env: &mut dyn UnicastEnv, done: UnicastStopped) {
        tracing::debug!(
            "LE Audio: unicast stop requested in {} (starting {}, {} stop(s) waiting)",
            self.phase.name(),
            self.starting,
            self.stop_done.len()
        );
        if self.phase == Phase::Idle {
            done();
            return;
        }
        // Already stopping: chained
        self.stop_done.push(done);
        if self.phase.stopping() {
            return;
        }
        if self.starting && self.fail_reason.is_empty() {
            self.fail_reason = "stopped".into();
        }
        self.enter(env, Phase::Disable);
    }

    fn enter(&mut self, env: &mut dyn UnicastEnv, p: Phase) {
        self.phase = p;
        if p == Phase::Streaming || p == Phase::Idle {
            env.disarm(UnicastTimer::Step);
        } else {
            env.arm(UnicastTimer::Step, if p.stopping() { STOP_STEP_TIMEOUT_MS } else { START_STEP_TIMEOUT_MS });
        }
        match refresh_ms(p) {
            Some(ms) => env.arm(UnicastTimer::Refresh, ms),
            None => env.disarm(UnicastTimer::Refresh),
        }
        tracing::info!("LE Audio: unicast: {}", p.name());
        self.waiting_release = false;
        let Some(plan) = self.plan.clone() else { return };

        match p {
            Phase::ConfigCodec => {
                let releasing: Vec<String> = plan
                    .ases()
                    .iter()
                    .filter(|a| connected(env, a.device_id))
                    .filter(|a| ase_of(env, a).is_some_and(|x| x.state == AseState::Releasing))
                    .map(|a| format!("device {} ASE {}", a.device_id, a.ase_id))
                    .collect();
                if !releasing.is_empty() {
                    tracing::info!(
                        "LE Audio: {} still Releasing from the last stream: Config Codec waits for it",
                        releasing.join(", ")
                    );
                    self.waiting_release = true;
                    env.arm(UnicastTimer::Refresh, REFRESH_MS);
                    return;
                }
                self.codec_pending.clear();
                for (dev, cis) in by_device(&plan) {
                    if !connected(env, dev) {
                        self.fail(env, "a device is not connected");
                        return;
                    }
                    let ases: Vec<ConfigCodec> = cis
                        .iter()
                        .map(|a| {
                            let c = &plan.cis[a.cis];
                            match (a.sink, c.source_ase, &plan.source) {
                                (false, Some(dir), Some(src)) => ConfigCodec {
                                    ase_id: a.ase_id,
                                    target_latency: src.preset.target_latency,
                                    target_phy: plan.phy,
                                    codec_id: src.preset.codec_id(),
                                    config: source_codec_config_ltvs(&plan, &dir),
                                },
                                _ => ConfigCodec {
                                    ase_id: a.ase_id,
                                    target_latency: plan.preset.target_latency,
                                    target_phy: plan.phy,
                                    codec_id: plan.preset.codec_id(),
                                    config: codec_config_ltvs(&plan, c),
                                },
                            }
                        })
                        .collect();
                    for a in &ases {
                        tracing::debug!(
                            "LE Audio: device {dev} Config Codec ASE {}: latency {}, PHY 0x{:02X}, codec {:02X?}, config {:02X?}",
                            a.ase_id,
                            a.target_latency,
                            a.target_phy,
                            a.codec_id,
                            a.config
                        );
                    }
                    self.codec_pending.extend(ases.iter().map(|a| (dev, a.ase_id)));
                    env.cp_write(dev, cp_config_codec(&ases), "Config Codec");
                }
            }

            Phase::CreateCig => {
                if !self.create_cig(env, &plan) {
                    return;
                }
            }

            Phase::ConfigQos => {
                for (dev, cis) in by_device(&plan) {
                    if !connected(env, dev) {
                        self.fail(env, "a device is not connected");
                        return;
                    }
                    let ases: Vec<ConfigQos> = cis
                        .iter()
                        .map(|a| {
                            let c = &plan.cis[a.cis];
                            match (a.sink, c.source_ase, &plan.source) {
                                (false, Some(dir), Some(src)) => ConfigQos {
                                    ase_id: a.ase_id,
                                    cig_id: plan.cig_id,
                                    cis_id: c.cis_id,
                                    sdu_interval_us: src.preset.sdu_interval_us(),
                                    framing: self.framing,
                                    phy: self.phy,
                                    max_sdu: dir.sdu_len(),
                                    rtn: self.rtn[1],
                                    max_transport_latency_ms: self.latency_src_ms,
                                    presentation_delay_us: src.presentation_delay_us,
                                },
                                _ => ConfigQos {
                                    ase_id: a.ase_id,
                                    cig_id: plan.cig_id,
                                    cis_id: c.cis_id,
                                    sdu_interval_us: plan.preset.sdu_interval_us(),
                                    framing: self.framing,
                                    phy: self.phy,
                                    max_sdu: c.sdu_len(plan.preset.octets),
                                    rtn: self.rtn[0],
                                    max_transport_latency_ms: self.latency_ms,
                                    presentation_delay_us: plan.presentation_delay_us,
                                },
                            }
                        })
                        .collect();
                    for a in &ases {
                        tracing::debug!("LE Audio: device {dev} Config QoS {a:?}");
                    }
                    env.cp_write(dev, cp_config_qos(&ases), "Config QoS");
                }
            }

            Phase::Enable => {
                self.waiting_contexts = false;
                if !self.send_enable(env) {
                    return;
                }
            }

            Phase::CreateCis => {
                let mut cis = Vec::new();
                let mut acl = Vec::new();
                if let Some(pl) = self.plan.as_mut() {
                    for c in pl.cis.iter_mut() {
                        c.acl = env.device(c.device_id).map_or(CON_HANDLE_INVALID, |d| d.acl);
                        cis.push(c.cis_handle);
                        acl.push(c.acl);
                    }
                }
                self.cis_up = 0;
                let status = env.cis_create(plan.cig_id, &cis, &acl);
                if status != 0 {
                    self.fail(env, &format!("LE Create CIS could not start (0x{status:02x})"));
                    return;
                }
                self.cis_pending = cis.len();
            }

            // Sink ASEs: the server (the audio receiver) sends Receiver
            // Start Ready itself; the client waits for Streaming. Source
            // ASEs: the client is the receiver and writes Receiver Start
            // Ready once the CIS is up (the ASE stays Enabling until then)
            Phase::WaitStreaming => {
                let handles: Vec<u16> = plan.source_cis().map(|c| c.cis_handle).collect();
                if !handles.is_empty() {
                    env.start_receiving(&handles);
                }
                self.receiver_start_ready(env);
            }

            Phase::Streaming => {
                let handles: Vec<u16> = plan.sink_cis().map(|c| c.cis_handle).collect();
                // Each CIS queues up to its share of the controller's
                // Total_Num_ISO_Data_Packets, one SDU per HCI ISO data packet
                // (plan_stream made sure none needs fragmenting); the
                // sender narrows it to what the flush timeout needs
                let depth = cis_queue_share(env.iso_packet_count(), handles.len());
                tracing::debug!(
                    "LE Audio: streaming on CIS {handles:04X?}: {} ISO buffers -> up to {depth} queued per CIS",
                    env.iso_packet_count()
                );
                if depth == 0 {
                    self.fail(env, "the adapter has fewer ISO data buffers than the stream has CIS");
                    return;
                }
                env.start_sending(&handles, depth, u32::from(plan.preset.frame_us), self.latency_ms);
                self.starting = false;
                env.stream_state(&plan, true);
                if let Some(d) = self.start_done.take() {
                    d(Ok(()));
                }
            }

            Phase::Disable => {
                env.stop_sending();
                env.stop_receiving();
                let mut any = false;
                for (dev, cis) in by_device(&plan) {
                    if !connected(env, dev) {
                        continue;
                    }
                    let ids: Vec<u8> = cis
                        .iter()
                        .filter(|c| {
                            ase_of(env, c).is_some_and(|a| matches!(a.state, AseState::Enabling | AseState::Streaming))
                        })
                        .map(|c| c.ase_id)
                        .collect();
                    // A source ASE already Disabling (the server began)
                    any |=
                        cis.iter().any(|c| !c.sink && ase_of(env, c).is_some_and(|a| a.state == AseState::Disabling));
                    if ids.is_empty() {
                        continue;
                    }
                    tracing::debug!("LE Audio: device {dev} Disable ASE {ids:?}");
                    env.cp_write(dev, cp_ase_ids(ASE_OP_DISABLE, &ids), "Disable");
                    any = true;
                }
                if !any {
                    self.enter(env, Phase::Release);
                    return;
                }
            }

            Phase::Release => {
                // The ASEs left Streaming (Disable): end their CIS now.
                // Servers may keep an ASE in Releasing (or not leave QoS
                // Configured) until the client drops the CIS (BAP 1.0.1 5.6.5
                // / 5.6.6); BTstack would do it only when the CIG is removed,
                // after Release.
                for h in self.cis_connected.clone() {
                    if !self.cis_to_drop.contains(&h) && !self.cis_dropping.contains(&h) {
                        self.cis_to_drop.push(h);
                    }
                }
                self.drop_cis(env);
                let mut any = false;
                for (dev, cis) in by_device(&plan) {
                    if !connected(env, dev) {
                        continue;
                    }
                    let ids: Vec<u8> = cis
                        .iter()
                        .filter(|c| {
                            ase_of(env, c).is_some_and(|a| {
                                !matches!(a.state, AseState::Idle | AseState::Releasing | AseState::Unknown)
                            })
                        })
                        .map(|c| c.ase_id)
                        .collect();
                    if ids.is_empty() {
                        continue;
                    }
                    tracing::debug!("LE Audio: device {dev} Release ASE {ids:?}");
                    env.cp_write(dev, cp_ase_ids(ASE_OP_RELEASE, &ids), "Release");
                    any = true;
                }
                if !any {
                    self.enter(env, Phase::RemoveCig);
                    return;
                }
            }

            Phase::RemoveCig => {
                self.try_remove_cig(env);
                return;
            }

            Phase::Idle => {}
        }
        self.advance(env);
    }

    /// LE Set CIG Parameters with the QoS of the preset within what the
    /// servers asked for; false when it failed (fail() ran)
    fn create_cig(&mut self, env: &mut dyn UnicastEnv, plan: &StreamPlan) -> bool {
        // Per direction: presentation delay range, max transport latency
        // (sink ASEs: C->P, source ASEs: P->C); framing and PHY for all
        let mut range = [(0u32, 0xFF_FFFFu32); 2];
        // The lowest presentation delay every sink ASE prefers
        let mut preferred_pd_min = 0u32;
        let src = plan.source.as_ref();
        // One max transport latency for both directions, the larger of the
        // two presets: the controller picks one ISO interval for the whole
        // CIG, and a lower one for the microphone (32_2_2: 95 ms next to
        // 48_6_2: 100 ms) made a MediaTek controller give up its 30 ms
        // interval for 10 ms, where the earbuds refused the second CIS
        // (0x1E, issue #86). The servers' preferences still cap each
        // direction below.
        let shared = src.map_or(plan.preset.max_transport_latency_ms, |s| {
            s.preset.max_transport_latency_ms.max(plan.preset.max_transport_latency_ms)
        });
        let mut latency = [shared; 2];
        // The servers' preferred RTN caps the preset's: a high-reliability
        // preset's 13 assumes its 100 ms, not a server's 20 ms. With RTN 13
        // in 20 ms over 2 CIS, three headphones on a Realtek adapter lost
        // the ACL while the CIS came up (their preference: RTN 5)
        let mut rtn_pref = [u8::MAX; 2];
        let mut phy = plan.phy;
        let mut framing = plan.preset.framing | src.map_or(0, |s| s.preset.framing);
        for pa in plan.ases() {
            let Some(a) = ase_of(env, &pa) else { continue };
            let dir = usize::from(!pa.sink);
            tracing::debug!(
                "LE Audio: ASE {} ({}) preferences: framing {}, PHY 0x{:02X}, RTN {}, max latency {} ms, presentation \
                 delay {}-{} us",
                pa.ase_id,
                if pa.sink { "sink" } else { "source" },
                a.pref_framing,
                a.pref_phy,
                a.pref_rtn,
                a.pref_max_latency_ms,
                a.pd_min_us,
                a.pd_max_us
            );
            // Preferred_Framing 0x01: unframed ISO PDUs not supported
            if a.pref_framing == 0x01 {
                framing = 1;
            }
            if a.pd_min_us != 0 {
                range[dir].0 = range[dir].0.max(a.pd_min_us);
            }
            if a.pd_max_us != 0 {
                range[dir].1 = range[dir].1.min(a.pd_max_us);
            }
            if pa.sink {
                preferred_pd_min = preferred_pd_min.max(a.pref_pd_min_us);
            }
            if a.pref_max_latency_ms != 0 {
                latency[dir] = latency[dir].min(a.pref_max_latency_ms);
                rtn_pref[dir] = rtn_pref[dir].min(a.pref_rtn);
            }
            if a.pref_phy != 0 && a.pref_phy & phy == 0 {
                phy = PHY_1M;
            }
        }
        let pd = sink_presentation_delay(&plan.preset, env.low_latency(), range[0], preferred_pd_min);
        let mut latency = [latency[0].max(5), latency[1].max(5)];
        let mut rtn =
            [plan.preset.rtn.min(rtn_pref[0]), src.map_or(plan.preset.rtn, |s| s.preset.rtn).min(rtn_pref[1])];
        let mut packing = 0;
        let overrides = env.cig_overrides();
        if apply_overrides(overrides, &mut latency, &mut rtn, &mut packing) {
            tracing::info!(
                "LE Audio: Developer > Debug CIG: max latency {} / {} ms, RTN {} / {}, {} packing ({overrides:?})",
                latency[0],
                latency[1],
                rtn[0],
                rtn[1],
                if packing != 0 { "interleaved" } else { "sequential" }
            );
        }
        let [latency_c_to_p, latency_p_to_c] = latency;
        self.latency_ms = latency_c_to_p;
        self.latency_src_ms = latency_p_to_c;
        self.rtn = rtn;
        self.phy = phy;
        self.framing = framing;
        let src_pd = src.map(|s| s.preset.presentation_delay_us.min(range[1].1).max(range[1].0));
        if let Some(p) = self.plan.as_mut() {
            p.presentation_delay_us = pd;
            p.phy = phy;
            if let (Some(s), Some(v)) = (p.source.as_mut(), src_pd) {
                s.presentation_delay_us = v;
            }
        }
        tracing::info!(
            "LE Audio: QoS: SDU interval {} us, {}, max latency {latency_c_to_p} ms, RTN {}, PHY 0x{phy:02x}, \
             presentation delay {pd} us",
            plan.preset.sdu_interval_us(),
            if framing != 0 { "framed" } else { "unframed" },
            rtn[0]
        );
        if let (Some(s), Some(v)) = (src, src_pd) {
            tracing::info!(
                "LE Audio: microphone QoS: SDU interval {} us, max latency {latency_p_to_c} ms, RTN {}, presentation \
                 delay {v} us",
                s.preset.sdu_interval_us(),
                rtn[1]
            );
        }
        let src_interval = src.map_or(plan.preset.sdu_interval_us(), |s| s.preset.sdu_interval_us());
        let mut params = CigParams {
            cig_id: plan.cig_id,
            sdu_interval_c_to_p: plan.preset.sdu_interval_us(),
            sdu_interval_p_to_c: src_interval,
            worst_case_sca: 0,
            packing,
            framing,
            max_transport_latency_c_to_p: latency_c_to_p,
            max_transport_latency_p_to_c: latency_p_to_c,
            cis: plan
                .cis
                .iter()
                .map(|c| CisParams {
                    cis_id: c.cis_id,
                    max_sdu_c_to_p: c.sdu_len(plan.preset.octets),
                    max_sdu_p_to_c: c.source_ase.map_or(0, |s| s.sdu_len()),
                    phy_c_to_p: phy,
                    phy_p_to_c: phy,
                    rtn_c_to_p: rtn[0],
                    rtn_p_to_c: if c.source_ase.is_some() { rtn[1] } else { rtn[0] },
                })
                .collect(),
            test_nse: 0,
            test_ft: 0,
        };
        // Game Mode: the CIS's flush timeout set (LE Set CIG Parameters
        // Test), NSE as the controller's default unless a developer test
        // asks (BLUECASTER_CIG_NSE)
        if plan.preset.vendor.is_some() {
            params.test_ft = game_flush_timeout();
            params.test_nse =
                std::env::var("BLUECASTER_CIG_NSE").ok().and_then(|v| v.trim().parse::<u8>().ok()).unwrap_or(0);
            tracing::info!(
                "LE Audio: Game Mode CIG: flush timeout {} interval(s){}",
                params.test_ft,
                if params.test_nse > 0 {
                    format!(", NSE {} (BLUECASTER_CIG_NSE)", params.test_nse)
                } else {
                    String::new()
                }
            );
        }
        let mut status = env.cig_create(&params);
        let mut tries = 0;
        while status == ERROR_CODE_ACL_CONNECTION_ALREADY_EXISTS && tries < 3 {
            // BTstack still holds a CIG with this id (its removal never
            // finished, e.g. a controller that did not report a CIS down):
            // use another id
            let next = params.cig_id % 4 + 1;
            tracing::warn!("LE Audio: CIG {} still exists in BTstack, using CIG {next}", params.cig_id);
            params.cig_id = next;
            if let Some(p) = self.plan.as_mut() {
                p.cig_id = next;
            }
            status = env.cig_create(&params);
            tries += 1;
        }
        if status != 0 {
            let mut why = format!("LE Set CIG Parameters could not start (0x{status:02x})");
            if status == ERROR_CODE_MEMORY_CAPACITY_EXCEEDED {
                // The shim's 4 CIG slots hold CIGs BTstack never removed
                // (their CIS were never established)
                why.push_str(": BTstack still holds 4 CIGs it could not remove; restart Bluetooth");
            }
            self.fail(env, &why);
            return false;
        }
        self.cig_pending = true;
        self.cig_exists = true;
        true
    }

    fn try_remove_cig(&mut self, env: &mut dyn UnicastEnv) {
        if !self.cig_exists {
            self.finish_stop(env);
            return;
        }
        // BTstack must not get gap_cig_remove() while it still waits for the
        // CIG or CIS of a running command: it would resume them afterwards
        if self.cig_pending || self.cis_pending > 0 {
            tracing::debug!(
                "LE Audio: CIG removal waits (CIG pending {}, {} CIS pending)",
                self.cig_pending,
                self.cis_pending
            );
            return;
        }
        // ... nor while our own CIS disconnections are under way
        if !self.cis_to_drop.is_empty() || !self.cis_dropping.is_empty() {
            tracing::debug!(
                "LE Audio: CIG removal waits for CIS disconnections ({:04X?} to send, {:04X?} under way)",
                self.cis_to_drop,
                self.cis_dropping
            );
            return;
        }
        // ... nor from inside its CIS event: BTstack sets the CIG's state
        // right after it, which undoes the removal (no LE Remove CIG)
        if self.in_cis_event && !self.cig_removing {
            tracing::debug!("LE Audio: CIG removal waits for the end of the CIS event");
            env.arm(UnicastTimer::Remove, 1);
            return;
        }
        if !self.cig_removing {
            let cig_id = self.plan.as_ref().map_or(1, |p| p.cig_id);
            let status = env.cig_remove(cig_id);
            if status != 0 {
                tracing::warn!("LE Audio: gap_cig_remove failed (0x{status:02x})");
                self.cig_exists = false;
                self.finish_stop(env);
                return;
            }
            self.cig_removing = true;
        }
    }

    /// Streaming Audio Contexts for Enable from what the devices have
    /// available now (Available Audio Contexts may have changed since
    /// plan_stream): (sink, source); source 0 without a source direction
    fn current_contexts(&self, env: &dyn UnicastEnv) -> (u16, u16) {
        let Some(plan) = &self.plan else { return (0, 0) };
        let mut sink = Vec::new();
        let mut source = Vec::new();
        let mut seen = Vec::new();
        for a in plan.ases() {
            if seen.contains(&(a.device_id, a.sink)) {
                continue;
            }
            seen.push((a.device_id, a.sink));
            if let Some(d) = env.device(a.device_id) {
                if a.sink {
                    sink.push(d.available_sink_contexts);
                } else {
                    source.push(d.available_source_contexts);
                }
            }
        }
        let src = plan.source.as_ref().map_or(0, |s| choose_streaming_contexts(&source, s.requested_contexts));
        (choose_streaming_contexts(&sink, plan.requested_contexts), src)
    }

    fn contexts_text(&self, env: &dyn UnicastEnv) -> String {
        let Some(plan) = &self.plan else { return String::new() };
        let mut s = format!("wanted 0x{:04x}", plan.requested_contexts);
        if let Some(src) = &plan.source {
            s.push_str(&format!(" (microphone 0x{:04x})", src.requested_contexts));
        }
        let mut seen = Vec::new();
        for c in &plan.cis {
            if seen.contains(&c.device_id) {
                continue;
            }
            seen.push(c.device_id);
            if let Some(d) = env.device(c.device_id) {
                s.push_str(&format!(", {} has 0x{:04x}", d.addr, d.available_sink_contexts));
                if c.source_ase.is_some() {
                    s.push_str(&format!(" (microphone 0x{:04x})", d.available_source_contexts));
                }
            }
        }
        s
    }

    /// Enable with the Streaming Audio Contexts the devices have available.
    /// False (nothing sent) while none is: waits for an Available Audio
    /// Contexts notification (on_available_contexts) until the step times
    /// out.
    fn send_enable(&mut self, env: &mut dyn UnicastEnv) -> bool {
        let (contexts, src_contexts) = self.current_contexts(env);
        let has_source = self.plan.as_ref().is_some_and(|p| p.source.is_some());
        if contexts == 0 || (has_source && src_contexts == 0) {
            if !self.waiting_contexts {
                tracing::warn!(
                    "LE Audio: no audio context available for Enable ({}): waiting",
                    self.contexts_text(env)
                );
            }
            self.waiting_contexts = true;
            return false;
        }
        self.waiting_contexts = false;
        let Some(plan) = self.plan.as_mut() else { return false };
        if contexts != plan.requested_contexts {
            tracing::info!(
                "LE Audio: streaming context 0x{contexts:04x} (0x{:04x} is not available)",
                plan.requested_contexts
            );
        }
        plan.contexts = contexts;
        if let Some(s) = plan.source.as_mut() {
            if src_contexts != s.requested_contexts {
                tracing::info!(
                    "LE Audio: microphone context 0x{src_contexts:04x} (0x{:04x} is not available)",
                    s.requested_contexts
                );
            }
            s.contexts = src_contexts;
        }
        let plan = plan.clone();
        for (dev, ases) in by_device(&plan) {
            if !connected(env, dev) {
                self.fail(env, "a device is not connected");
                return false;
            }
            let level = self.enable_fallback.iter().find(|(d, _)| *d == dev).map_or(0, |&(_, l)| l);
            let ases = enable_ases(env, &plan, &ases, level);
            env.cp_write(dev, cp_with_metadata(ASE_OP_ENABLE, &ases), "Enable");
        }
        true
    }

    /// A device rejected the Enable metadata: Enable again with plainer
    /// metadata (enable_metadata_level). False when there is no plainer
    /// level left.
    fn retry_enable(&mut self, env: &mut dyn UnicastEnv, dev: u32, rejected: &[u8]) -> bool {
        let level = self.enable_fallback.iter().find(|(d, _)| *d == dev).map_or(0, |&(_, l)| l) + 1;
        if level > ENABLE_FALLBACK_LEVELS {
            return false;
        }
        let Some(plan) = self.plan.clone() else { return false };
        let Some(mut ases) = by_device(&plan).remove(&dev) else { return false };
        // Only the rejected ones: an accepted ASE is Enabling already
        ases.retain(|a| rejected.contains(&a.ase_id));
        if ases.is_empty() || !connected(env, dev) {
            return false;
        }
        self.enable_fallback.retain(|(d, _)| *d != dev);
        self.enable_fallback.push((dev, level));
        tracing::warn!(
            "LE Audio: device {dev} rejected the Enable metadata: Enable again with {}",
            if level == 1 { "one audio context, no CCID list" } else { "the Unspecified context" }
        );
        let ases = enable_ases(env, &plan, &ases, level);
        env.cp_write(dev, cp_with_metadata(ASE_OP_ENABLE, &ases), "Enable");
        true
    }

    /// Source ASEs that are Enabling and whose CIS is up: Receiver Start
    /// Ready (once per ASE)
    fn receiver_start_ready(&mut self, env: &mut dyn UnicastEnv) {
        let Some(plan) = self.plan.clone() else { return };
        for (dev, ases) in by_device(&plan) {
            if !connected(env, dev) {
                continue;
            }
            let ids: Vec<u8> = ases
                .iter()
                .filter(|a| !a.sink && !self.start_ready_sent.contains(&(dev, a.ase_id)))
                .filter(|a| self.cis_connected.contains(&plan.cis[a.cis].cis_handle))
                .filter(|a| ase_of(env, a).is_some_and(|s| s.state == AseState::Enabling))
                .map(|a| a.ase_id)
                .collect();
            if ids.is_empty() {
                continue;
            }
            tracing::info!("LE Audio: device {dev} Receiver Start Ready ASE {ids:?}");
            self.start_ready_sent.extend(ids.iter().map(|&id| (dev, id)));
            env.cp_write(dev, cp_receiver_start_ready(&ids), "Receiver Start Ready");
        }
    }

    /// Source ASEs in Disabling: Receiver Stop Ready (once per ASE; they go
    /// to QoS Configured then)
    fn receiver_stop_ready(&mut self, env: &mut dyn UnicastEnv) {
        let Some(plan) = self.plan.clone() else { return };
        for (dev, ases) in by_device(&plan) {
            if !connected(env, dev) {
                continue;
            }
            let ids: Vec<u8> = ases
                .iter()
                .filter(|a| !a.sink && !self.stop_ready_sent.contains(&(dev, a.ase_id)))
                .filter(|a| ase_of(env, a).is_some_and(|s| s.state == AseState::Disabling))
                .map(|a| a.ase_id)
                .collect();
            if ids.is_empty() {
                continue;
            }
            tracing::info!("LE Audio: device {dev} Receiver Stop Ready ASE {ids:?}");
            self.stop_ready_sent.extend(ids.iter().map(|&id| (dev, id)));
            env.cp_write(dev, cp_receiver_stop_ready(&ids), "Receiver Stop Ready");
        }
    }

    /// A device's Available Audio Contexts changed (PACS notification)
    pub fn on_available_contexts(&mut self, env: &mut dyn UnicastEnv, dev: LeDeviceId) {
        if self.phase != Phase::Enable || !self.waiting_contexts {
            return;
        }
        let planned = self.plan.as_ref().is_some_and(|p| p.cis.iter().any(|c| c.device_id == dev.0));
        tracing::debug!("LE Audio: device {} available contexts changed while Enable waits (planned {planned})", dev.0);
        if planned && self.send_enable(env) {
            self.advance(env);
        }
    }

    /// HCI Disconnect for the CIS in cis_to_drop. BTstack has no call for a
    /// CIS of a CIG that stays (gap_disconnect only knows ACL / SCO
    /// connections); its Disconnection Complete handling sets the ISO stream
    /// idle, so the CIG removal later skips it.
    pub fn drop_cis(&mut self, env: &mut dyn UnicastEnv) {
        env.disarm(UnicastTimer::Drop);
        while let Some(&h) = self.cis_to_drop.first() {
            if !env.can_send_command() {
                tracing::trace!("LE Audio: HCI busy, CIS disconnect 0x{h:04X} retried");
                env.arm(UnicastTimer::Drop, 2);
                return;
            }
            self.cis_to_drop.remove(0);
            let status = env.disconnect_cis(h);
            if status == 0 {
                tracing::info!("LE Audio: disconnecting CIS 0x{h:04x}");
                self.cis_dropping.push(h);
            } else {
                tracing::warn!("LE Audio: disconnecting CIS 0x{h:04x} failed (0x{status:02x})");
            }
        }
    }

    /// The CIS event that put the CIG removal off is done
    pub fn on_remove_timer(&mut self, env: &mut dyn UnicastEnv) {
        if self.phase == Phase::RemoveCig {
            self.try_remove_cig(env);
        }
    }

    /// LE Remove CIG completed
    pub fn on_cig_removed(&mut self, env: &mut dyn UnicastEnv) {
        if !self.cig_removing {
            tracing::debug!("LE Audio: CIG removal complete, none requested (ignored)");
            return;
        }
        self.cig_removing = false;
        self.cig_exists = false;
        tracing::info!("LE Audio: CIG {} removed", self.plan.as_ref().map_or(0, |p| p.cig_id));
        if self.phase == Phase::RemoveCig {
            self.finish_stop(env);
        }
    }

    fn finish_stop(&mut self, env: &mut dyn UnicastEnv) {
        let was_starting = self.starting;
        self.phase = Phase::Idle;
        env.disarm(UnicastTimer::Step);
        env.disarm(UnicastTimer::Drop);
        env.disarm(UnicastTimer::Refresh);
        env.disarm(UnicastTimer::Remove);
        self.waiting_contexts = false;
        self.cis_connected.clear();
        self.cis_to_drop.clear();
        self.cis_dropping.clear();
        self.starting = false;
        if let Some(plan) = self.plan.clone() {
            env.stream_state(&plan, false);
        }
        tracing::info!("LE Audio: unicast stream ended");
        if was_starting && let Some(d) = self.start_done.take() {
            d(Err(if self.fail_reason.is_empty() { "stopped".into() } else { self.fail_reason.clone() }));
        }
        for d in std::mem::take(&mut self.stop_done) {
            d();
        }
    }

    fn fail(&mut self, env: &mut dyn UnicastEnv, why: &str) {
        if !self.fail_reason.is_empty() {
            return;
        }
        self.fail_reason = why.to_string();
        tracing::error!("LE Audio: unicast stream failed in {}: {why}", self.phase.name());
        self.enter(env, Phase::Disable);
    }

    /// While stopping, and while waiting for Streaming: read the ASEs again
    /// that did not reach the state the step waits for
    pub fn on_refresh(&mut self, env: &mut dyn UnicastEnv) {
        let Some(plan) = self.plan.clone() else { return };
        let Some(ms) = refresh_ms(self.phase).or(self.waiting_release.then_some(REFRESH_MS)) else { return };
        let done: fn(AseState) -> bool = match self.phase {
            Phase::WaitStreaming => |s| s == AseState::Streaming,
            Phase::Disable => |s| !matches!(s, AseState::Enabling | AseState::Streaming | AseState::Disabling),
            _ => |s| matches!(s, AseState::Idle | AseState::CodecConfigured | AseState::Unknown),
        };
        for c in plan.ases() {
            if !connected(env, c.device_id) {
                continue;
            }
            if let Some(a) = ase_of(env, &c).filter(|a| !done(a.state)) {
                tracing::info!(
                    "LE Audio: device {} ASE {} still {} in {}: reading it again",
                    c.device_id,
                    c.ase_id,
                    a.state.name(),
                    self.phase.name()
                );
                env.read_ase(c.device_id, c.ase_id);
            }
        }
        env.arm(UnicastTimer::Refresh, ms);
    }

    /// The step timer fired
    pub fn on_timeout(&mut self, env: &mut dyn UnicastEnv) {
        tracing::debug!(
            "LE Audio: step timeout in {} (CIG exists {}, pending {}, removing {}, {} CIS pending)",
            self.phase.name(),
            self.cig_exists,
            self.cig_pending,
            self.cig_removing,
            self.cis_pending
        );
        match self.phase {
            Phase::Disable => {
                tracing::warn!("LE Audio: Disable timed out");
                self.enter(env, Phase::Release);
            }
            Phase::Release => {
                tracing::warn!("LE Audio: Release timed out");
                self.enter(env, Phase::RemoveCig);
            }
            Phase::RemoveCig => {
                tracing::warn!("LE Audio: CIG removal timed out");
                if !self.cig_removing && self.cig_exists {
                    // Still waiting for a CIG / CIS event: remove it anyway
                    self.cig_pending = false;
                    self.cis_pending = 0;
                    env.disarm(UnicastTimer::Drop);
                    self.cis_to_drop.clear();
                    self.cis_dropping.clear();
                    self.try_remove_cig(env);
                    if self.phase == Phase::RemoveCig {
                        env.arm(UnicastTimer::Step, STOP_STEP_TIMEOUT_MS);
                    }
                } else {
                    // BTstack never finished removing it (the shim keeps its
                    // storage until BTstack lets it go)
                    self.cig_removing = false;
                    self.cig_exists = false;
                    self.finish_stop(env);
                }
            }
            Phase::Idle | Phase::Streaming => {}
            Phase::Enable if self.waiting_contexts => {
                let why = format!("no audio context available for the stream ({})", self.contexts_text(env));
                self.fail(env, &why);
            }
            // A server that does not notify a configuration it had already:
            // on with the values it has
            Phase::ConfigCodec
                if !self.waiting_release
                    && !self.codec_pending.is_empty()
                    && self
                        .plan
                        .as_ref()
                        .is_some_and(|p| all_ases(env, p, false, |s| s == AseState::CodecConfigured)) =>
            {
                tracing::warn!(
                    "LE Audio: Config Codec: no new value of {} ASE(s), all Codec Configured: going on",
                    self.codec_pending.len()
                );
                self.codec_pending.clear();
                env.arm(UnicastTimer::Step, START_STEP_TIMEOUT_MS);
                self.advance(env);
            }
            _ => {
                let mut why = format!("no answer in {}", self.phase.name());
                // Which ASEs did not get there
                if let Some(plan) = &self.plan {
                    for a in plan.ases() {
                        let state = ase_of(env, &a).map_or("gone", |s| s.state.name());
                        why.push_str(&format!("; ASE {} {state}", a.ase_id));
                    }
                }
                self.fail(env, &why);
            }
        }
    }

    fn advance(&mut self, env: &mut dyn UnicastEnv) {
        match self.phase {
            Phase::WaitStreaming => self.receiver_start_ready(env),
            Phase::Disable => self.receiver_stop_ready(env),
            _ => {}
        }
        let Some(plan) = &self.plan else { return };
        // Config Codec once no planned ASE is Releasing any more
        if self.phase == Phase::ConfigCodec
            && self.waiting_release
            && all_ases(env, plan, false, |s| s != AseState::Releasing)
        {
            tracing::info!("LE Audio: the ASEs are released: Config Codec");
            self.enter(env, Phase::ConfigCodec);
            return;
        }
        let next = match self.phase {
            Phase::ConfigCodec
                if !self.waiting_release
                    && self.codec_pending.is_empty()
                    && all_ases(env, plan, false, |s| s == AseState::CodecConfigured) =>
            {
                Some(Phase::CreateCig)
            }
            Phase::ConfigQos if all_ases(env, plan, false, |s| s == AseState::QosConfigured) => Some(Phase::Enable),
            Phase::Enable if all_ases(env, plan, false, |s| matches!(s, AseState::Enabling | AseState::Streaming)) => {
                Some(Phase::CreateCis)
            }
            Phase::CreateCis if self.cis_up == plan.cis.len() => Some(Phase::WaitStreaming),
            Phase::WaitStreaming if all_ases(env, plan, false, |s| s == AseState::Streaming) => Some(Phase::Streaming),
            Phase::Disable
                if all_ases(env, plan, true, |s| {
                    !matches!(s, AseState::Enabling | AseState::Streaming | AseState::Disabling)
                }) =>
            {
                Some(Phase::Release)
            }
            Phase::Release
                if all_ases(env, plan, true, |s| {
                    matches!(s, AseState::Idle | AseState::CodecConfigured | AseState::Unknown)
                }) =>
            {
                Some(Phase::RemoveCig)
            }
            Phase::RemoveCig => {
                self.try_remove_cig(env);
                None
            }
            _ => None,
        };
        if let Some(p) = next {
            self.enter(env, p);
        }
    }

    // ---- events (from the core / the GATT listeners) ----

    /// An ASE value changed (read or notified)
    pub fn on_ase_update(&mut self, env: &mut dyn UnicastEnv, dev: LeDeviceId, ase_id: u8) {
        if self.phase == Phase::Idle {
            return;
        }
        let planned = self.plan.as_ref().is_some_and(|p| p.has_ase(dev.0, ase_id));
        if !planned {
            return;
        }
        if self.phase == Phase::ConfigCodec
            && env.device(dev.0).and_then(|d| d.ase(ase_id)).is_some_and(|a| a.state == AseState::CodecConfigured)
        {
            self.codec_pending.retain(|&p| p != (dev.0, ase_id));
        }
        if self.phase == Phase::Streaming {
            let Some(d) = env.device(dev.0) else { return };
            let state = d.ase(ase_id).map_or(AseState::Unknown, |a| a.state);
            if state != AseState::Streaming {
                // The server disabled / released it (e.g. the headset
                // switched to another source)
                tracing::warn!("LE Audio: {} ASE {ase_id} left Streaming ({})", d.addr, state.name());
                let streams = |c: &CisPlan| {
                    self.cis_connected.contains(&c.cis_handle)
                        && env
                            .device(c.device_id)
                            .and_then(|d| d.ase(c.ase_id))
                            .is_some_and(|a| a.state == AseState::Streaming)
                };
                let sink = self
                    .plan
                    .as_ref()
                    .is_some_and(|p| p.sink_cis().any(|c| c.device_id == dev.0 && c.ase_id == ase_id));
                // Only a microphone ASE ended while audio still goes out (to
                // this device or another one): the sound plays on, without
                // that microphone
                if !sink && self.plan.as_ref().is_some_and(|p| p.sink_cis().any(&streams)) {
                    tracing::warn!("LE Audio: {} microphone ASE {ase_id} ended, the sound plays on", d.addr);
                    return;
                }
                // Another device still streaming plays on (an earbud that
                // ends its ASE before it goes in its case)
                let others_stream =
                    self.plan.as_ref().is_some_and(|p| p.sink_cis().any(|c| c.device_id != dev.0 && streams(c)));
                if others_stream {
                    env.member_lost(dev.0, "its ASE left the Streaming state");
                } else {
                    env.device_left(dev.0);
                    env.stream_lost("an ASE left the Streaming state");
                }
                return;
            }
        }
        self.advance(env);
    }

    /// An ASE Control Point notification
    pub fn on_cp_response(&mut self, env: &mut dyn UnicastEnv, dev: LeDeviceId, v: &[u8]) {
        if v.len() < 2 {
            return;
        }
        let addr = env.device(dev.0).map(|d| d.addr.to_string()).unwrap_or_default();
        tracing::debug!("LE Audio: {addr}: ASE control point response {v:02X?} in {}", self.phase.name());
        let (op, count) = (v[0], v[1]);
        if count == 0xFF {
            if v.len() >= 5 && v[3] != 0 {
                tracing::warn!(
                    "LE Audio: {addr}: ASE control point op 0x{op:02x} rejected: response 0x{:02x} reason 0x{:02x}",
                    v[3],
                    v[4]
                );
                if self.phase != Phase::Idle && self.fail_reason.is_empty() && !self.phase.stopping() {
                    let why = format!("ASE control point op 0x{op:02x} rejected (0x{:02x} / 0x{:02x})", v[3], v[4]);
                    self.fail(env, &why);
                }
            }
            return;
        }
        for i in 0..count as usize {
            let Some(e) = v.get(2 + 3 * i..5 + 3 * i) else { break };
            let (ase_id, code, reason) = (e[0], e[1], e[2]);
            if code == 0 {
                continue;
            }
            tracing::warn!("LE Audio: {addr}: ASE {ase_id} op 0x{op:02x}: response 0x{code:02x} reason 0x{reason:02x}");
            let planned = self.plan.as_ref().is_some_and(|p| p.has_ase(dev.0, ase_id));
            let start_phase =
                matches!(self.phase, Phase::ConfigCodec | Phase::CreateCig | Phase::ConfigQos | Phase::Enable);
            // Unsupported / Rejected / Invalid Metadata: some devices refuse
            // a second context or a CCID list. The whole notification
            // answers the same write: Enable again when all its failures are
            // metadata ones.
            if planned && self.phase == Phase::Enable && op == ASE_OP_ENABLE && self.fail_reason.is_empty() {
                let entries: Vec<&[u8]> =
                    (0..count as usize).filter_map(|j| v.get(2 + 3 * j..5 + 3 * j)).filter(|e| e[1] != 0).collect();
                if entries.iter().all(|e| matches!(e[1], 0x0A..=0x0C)) {
                    let rejected: Vec<u8> = entries.iter().map(|e| e[0]).collect();
                    for e in entries.iter().skip(1) {
                        tracing::warn!(
                            "LE Audio: {addr}: ASE {} op 0x{op:02x}: response 0x{:02x} reason 0x{:02x}",
                            e[0],
                            e[1],
                            e[2]
                        );
                    }
                    if self.retry_enable(env, dev.0, &rejected) {
                        return;
                    }
                }
            }
            if planned && start_phase {
                let why = format!("ASE {ase_id}: op 0x{op:02x} rejected (response 0x{code:02x} reason 0x{reason:02x})");
                self.fail(env, &why);
                return;
            }
        }
    }

    /// GAP_SUBEVENT_CIG_CREATED
    pub fn on_cig_created(&mut self, env: &mut dyn UnicastEnv, packet: &[u8]) {
        let Some(ev) = events::cig_created(packet) else { return };
        tracing::debug!("LE Audio: CIG created event {ev:?} in {}", self.phase.name());
        let Some(plan) = self.plan.as_mut() else { return };
        if !self.cig_pending || ev.cig_id != plan.cig_id {
            tracing::debug!("LE Audio: CIG event ignored (pending {}, planned CIG {})", self.cig_pending, plan.cig_id);
            return;
        }
        self.cig_pending = false;
        if ev.status != 0 {
            self.cig_exists = false; // BTstack dropped it
            self.fail(env, &format!("LE Set CIG Parameters failed (0x{:02x})", ev.status));
            return;
        }
        for (c, h) in plan.cis.iter_mut().zip(&ev.cis_handles) {
            c.cis_handle = *h;
        }
        tracing::info!("LE Audio: CIG {} created, {} CIS", plan.cig_id, ev.cis_handles.len());
        if self.phase == Phase::CreateCig {
            self.enter(env, Phase::ConfigQos);
        } else {
            // Stopping: may now remove it
            self.advance(env);
        }
    }

    /// GAP_SUBEVENT_CIS_CREATED
    pub fn on_cis_created(&mut self, env: &mut dyn UnicastEnv, packet: &[u8]) {
        let Some(ev) = events::cis_created(packet) else { return };
        tracing::debug!("LE Audio: CIS created event {ev:?} in {} ({} pending)", self.phase.name(), self.cis_pending);
        if self.plan.as_ref().is_none_or(|p| p.cig_id != ev.cig_id) || self.cis_pending == 0 {
            return;
        }
        self.cis_pending -= 1;
        self.in_cis_event = true;
        if ev.status != 0 {
            let why = format!("CIS 0x{:04x} could not be established (0x{:02x})", ev.cis_handle, ev.status);
            if self.phase == Phase::CreateCis {
                self.fail(env, &why);
            } else {
                tracing::warn!("LE Audio: {why}");
            }
        } else {
            self.cis_up += 1;
            self.cis_connected.push(ev.cis_handle);
            tracing::info!(
                "LE Audio: CIS 0x{:04x} established (ISO interval {} x 1.25 ms)",
                ev.cis_handle,
                ev.iso_interval_1250us
            );
            if matches!(self.phase, Phase::Release | Phase::RemoveCig) {
                // Up after Release dropped the others: dropped as they were
                self.cis_to_drop.push(ev.cis_handle);
                self.drop_cis(env);
            }
        }
        self.advance(env);
        self.in_cis_event = false;
    }

    /// A link went down while streaming: the stream plays on while a CIS of
    /// another device still carries audio (an earbud put in its case: the
    /// other one goes on), else it is lost. The CIS of a device whose ACL
    /// went down go with it (their own events may come later or never).
    fn on_streaming_link_lost(&mut self, env: &mut dyn UnicastEnv, handle: u16, is_cis: bool) {
        let Some(plan) = self.plan.clone() else { return };
        let Some(device) = plan.cis.iter().find(|c| c.cis_handle == handle || c.acl == handle).map(|c| c.device_id)
        else {
            return;
        };
        if !is_cis {
            for c in plan.cis.iter().filter(|c| c.acl == handle) {
                if self.cis_connected.contains(&c.cis_handle) {
                    self.cis_connected.retain(|&h| h != c.cis_handle);
                    env.cis_down(c.cis_handle);
                }
            }
        }
        let plays_on = plan.sink_cis().any(|c| c.device_id != device && self.cis_connected.contains(&c.cis_handle));
        if plays_on {
            env.member_lost(device, if is_cis { "its CIS went down" } else { "its link went down" });
        } else {
            env.stream_lost("a link of the stream went down");
        }
    }

    /// An ACL or CIS of the stream went down
    pub fn on_link_lost(&mut self, env: &mut dyn UnicastEnv, handle: u16) {
        if !self.uses_handle(handle) {
            return;
        }
        let is_cis = self.plan.as_ref().is_some_and(|p| p.cis.iter().any(|c| c.cis_handle == handle));
        tracing::debug!(
            "LE Audio: stream link 0x{handle:04X} ({}) lost in {}",
            if is_cis { "CIS" } else { "ACL" },
            self.phase.name()
        );
        if is_cis {
            if self.cis_dropping.contains(&handle) || self.cis_to_drop.contains(&handle) {
                tracing::info!("LE Audio: CIS 0x{handle:04x} disconnected");
            } else {
                tracing::warn!("LE Audio: CIS 0x{handle:04x} disconnected");
                if self.phase == Phase::CreateCis && self.cis_pending > 0 {
                    self.cis_pending -= 1;
                }
            }
            self.cis_connected.retain(|&h| h != handle);
            self.cis_to_drop.retain(|&h| h != handle);
            self.cis_dropping.retain(|&h| h != handle);
            env.cis_down(handle);
        }
        match self.phase {
            Phase::Streaming => self.on_streaming_link_lost(env, handle, is_cis),
            Phase::Disable | Phase::Release | Phase::RemoveCig => self.advance(env),
            _ => self.fail(env, "a link went down"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use le_audio::plan::{ChannelPlan, ChannelSource, CisPlan, SourceDir, SourcePlan};
    use le_audio::presets::PresetTable;

    use super::*;
    use crate::le::LeAddr;

    /// The core as the state machine sees it: devices, and a log of what it
    /// asked for
    struct Fake {
        devices: Vec<LeDevice>,
        log: Vec<String>,
        iso_count: u8,
        cig_status: Vec<u8>,
        can_send: bool,
        lost: Option<String>,
        /// The last LE Set CIG Parameters
        cig: Option<CigParams>,
        /// Every ASE Control Point write in full
        cp: Vec<Vec<u8>>,
        overrides: CigOverrides,
    }

    impl Fake {
        fn new(devices: Vec<LeDevice>) -> Fake {
            Fake {
                devices,
                log: Vec::new(),
                iso_count: 8,
                cig_status: Vec::new(),
                can_send: true,
                lost: None,
                cig: None,
                cp: Vec::new(),
                overrides: CigOverrides::default(),
            }
        }
        fn take(&mut self) -> Vec<String> {
            std::mem::take(&mut self.log)
        }
        fn set_state(&mut self, dev: u32, ase: u8, state: AseState) {
            self.devices[dev as usize].ase_mut(ase).unwrap().state = state;
        }
    }

    impl UnicastEnv for Fake {
        fn cig_overrides(&self) -> CigOverrides {
            self.overrides
        }
        fn device(&self, id: u32) -> Option<&LeDevice> {
            self.devices.get(id as usize)
        }
        fn cp_write(&mut self, device: u32, value: Vec<u8>, what: &'static str) {
            self.log.push(format!("{what} dev {device} {:02x?}", &value[..2.min(value.len())]));
            self.cp.push(value);
        }
        fn ccids(&mut self, _contexts: u16) -> Vec<u8> {
            vec![2, 1, 2]
        }
        fn cig_create(&mut self, params: &CigParams) -> u8 {
            self.log.push(format!("cig create {} ({} CIS)", params.cig_id, params.cis.len()));
            self.cig = Some(params.clone());
            if self.cig_status.is_empty() { 0 } else { self.cig_status.remove(0) }
        }
        fn cig_remove(&mut self, cig_id: u8) -> u8 {
            self.log.push(format!("cig remove {cig_id}"));
            0
        }
        fn cis_create(&mut self, cig_id: u8, cis: &[u16], acl: &[u16]) -> u8 {
            self.log.push(format!("cis create {cig_id} {cis:x?} {acl:x?}"));
            0
        }
        fn can_send_command(&self) -> bool {
            self.can_send
        }
        fn disconnect_cis(&mut self, handle: u16) -> u8 {
            self.log.push(format!("disconnect {handle:x}"));
            0
        }
        fn iso_packet_count(&self) -> u8 {
            self.iso_count
        }
        fn start_sending(&mut self, cis: &[u16], depth: u8, frame_us: u32, _max_latency_ms: u16) {
            self.log.push(format!("send {cis:x?} queue {depth} {frame_us} us"));
        }
        fn stop_sending(&mut self) {
            self.log.push("stop sending".into());
        }
        fn start_receiving(&mut self, cis: &[u16]) {
            self.log.push(format!("receive {cis:x?}"));
        }
        fn stop_receiving(&mut self) {}
        fn cis_down(&mut self, handle: u16) {
            self.log.push(format!("cis down {handle:x}"));
        }
        fn stream_lost(&mut self, why: &str) {
            self.lost = Some(why.into());
        }
        fn member_lost(&mut self, device: u32, why: &str) {
            self.log.push(format!("member lost {device}: {why}"));
        }
        fn device_left(&mut self, device: u32) {
            self.log.push(format!("device left {device}"));
        }
        fn stream_state(&mut self, _plan: &StreamPlan, streaming: bool) {
            self.log.push(format!("streaming {streaming}"));
        }
        fn arm(&mut self, timer: UnicastTimer, ms: u32) {
            match timer {
                UnicastTimer::Drop => self.log.push(format!("arm drop {ms}")),
                UnicastTimer::Remove => self.log.push(format!("arm remove {ms}")),
                _ => {}
            }
        }
        fn disarm(&mut self, _timer: UnicastTimer) {}
        fn read_ase(&mut self, device: u32, ase_id: u8) {
            self.log.push(format!("read ASE {ase_id} dev {device}"));
        }
    }

    fn device(id: u32, acl: u16, ases: &[u8], contexts: u16) -> LeDevice {
        let mut d =
            LeDevice::new(LeDeviceId(id), LeAddr { addr: [0, 0xA2, 0xD0, 0, 0, 0x12 + id as u8], addr_type: 0 });
        d.acl = acl;
        d.available_sink_contexts = contexts;
        d.ase_cp_handle = 0x30;
        for &a in ases {
            d.ases.push(Ase { id: a, state: AseState::Idle, value_handle: 0x20 + a as u16, ..Ase::default() });
        }
        d
    }

    /// Two earbuds, one ASE each (CIS 1 left on device 0, CIS 2 right on
    /// device 1)
    fn earbuds_plan() -> StreamPlan {
        let preset = PresetTable::new().find("48_6_2").unwrap().clone();
        let cis = |dev: u32, cis_id: u8, allocation: u32, source| CisPlan {
            device_id: dev,
            ase_id: 1,
            cis_id,
            acl: 0,
            cis_handle: 0xFFFF,
            channels: vec![ChannelPlan { allocation, source }],
            source_ase: None,
            preset: None,
        };
        StreamPlan {
            preset,
            cig_id: 1,
            phy: PHY_2M,
            requested_contexts: CONTEXT_MEDIA,
            contexts: CONTEXT_MEDIA,
            presentation_delay_us: 40_000,
            cis: vec![
                cis(0, 1, LOCATION_FRONT_LEFT, ChannelSource::Left),
                cis(1, 2, LOCATION_FRONT_RIGHT, ChannelSource::Right),
            ],
            source: None,
            source_note: String::new(),
        }
    }

    fn cig_created(cig_id: u8, handles: &[u16]) -> Vec<u8> {
        let mut p = vec![0xE7, 0, 0x06, 0, cig_id, handles.len() as u8];
        for h in handles {
            p.extend_from_slice(&h.to_le_bytes());
        }
        p
    }

    fn cis_created(cig_id: u8, handle: u16, status: u8) -> Vec<u8> {
        let mut p = vec![0xE7, 0, 0x07, status, cig_id, 1];
        p.extend_from_slice(&handle.to_le_bytes());
        p.extend_from_slice(&[0x40, 0, 8, 0]);
        p
    }

    /// Both ASEs to `state`, the state machine told of each
    fn both(u: &mut Unicast, env: &mut Fake, state: AseState) {
        for dev in 0..2 {
            env.set_state(dev, 1, state);
            u.on_ase_update(env, LeDeviceId(dev), 1);
        }
    }

    type Outcome = Rc<RefCell<Option<Result<(), String>>>>;

    fn start(u: &mut Unicast, env: &mut Fake) -> Outcome {
        let outcome: Outcome = Rc::default();
        let o = outcome.clone();
        u.start(env, earbuds_plan(), Box::new(move |r| *o.borrow_mut() = Some(r)));
        outcome
    }

    #[test]
    fn config_codec_waits_for_an_ase_still_releasing() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        env.set_state(0, 1, AseState::Releasing);
        let mut u = Unicast::default();
        let _outcome = start(&mut u, &mut env);
        // Device 0's ASE is still Releasing: nothing written yet
        assert!(env.take().iter().all(|l| !l.starts_with("Config Codec")));
        u.on_refresh(&mut env);
        assert_eq!(env.take(), ["read ASE 1 dev 0"]);
        // Released (the server caches its codec): Config Codec for both
        env.set_state(0, 1, AseState::CodecConfigured);
        u.on_ase_update(&mut env, LeDeviceId(0), 1);
        assert_eq!(env.take(), ["Config Codec dev 0 [01, 01]", "Config Codec dev 1 [01, 01]"]);
        // and the stream goes on from there
        both(&mut u, &mut env, AseState::CodecConfigured);
        assert_eq!(u.phase, Phase::CreateCig);
    }

    #[test]
    fn config_codec_waits_for_every_ase_of_a_server_that_kept_its_configuration() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        // Both Codec Configured from the last stream, with its preferences
        for dev in 0..2 {
            env.set_state(dev, 1, AseState::CodecConfigured);
            env.devices[dev as usize].ase_mut(1).unwrap().pref_max_latency_ms = 8;
        }
        let mut u = Unicast::default();
        let _outcome = start(&mut u, &mut env);
        assert_eq!(env.take(), ["Config Codec dev 0 [01, 01]", "Config Codec dev 1 [01, 01]"]);
        // The first ASE's new value is not enough: the other one still has
        // the old preferences
        env.devices[0].ase_mut(1).unwrap().pref_max_latency_ms = 100;
        u.on_ase_update(&mut env, LeDeviceId(0), 1);
        assert_eq!(u.phase(), Phase::ConfigCodec);
        env.devices[1].ase_mut(1).unwrap().pref_max_latency_ms = 100;
        u.on_ase_update(&mut env, LeDeviceId(1), 1);
        assert_eq!(u.phase(), Phase::CreateCig);
        assert_eq!(env.cig.as_ref().unwrap().max_transport_latency_c_to_p, 100);
    }

    #[test]
    fn config_codec_goes_on_at_the_timeout_without_a_new_value() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        env.set_state(0, 1, AseState::CodecConfigured);
        env.set_state(1, 1, AseState::CodecConfigured);
        let mut u = Unicast::default();
        let outcome = start(&mut u, &mut env);
        u.on_timeout(&mut env);
        assert_eq!(u.phase(), Phase::CreateCig);
        assert!(outcome.borrow().is_none());
        // Not with an ASE that never got there
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        env.set_state(0, 1, AseState::CodecConfigured);
        let mut u = Unicast::default();
        let outcome = start(&mut u, &mut env);
        u.on_timeout(&mut env);
        assert!(outcome.borrow().as_ref().is_some_and(|r| r.is_err()));
    }

    /// Up to Streaming
    fn bring_up(u: &mut Unicast, env: &mut Fake) -> Outcome {
        let outcome = start(u, env);
        both(u, env, AseState::CodecConfigured);
        u.on_cig_created(env, &cig_created(1, &[0x60, 0x61]));
        both(u, env, AseState::QosConfigured);
        both(u, env, AseState::Enabling);
        u.on_cis_created(env, &cis_created(1, 0x60, 0));
        u.on_cis_created(env, &cis_created(1, 0x61, 0));
        both(u, env, AseState::Streaming);
        outcome
    }

    #[test]
    fn start_runs_the_bap_steps_in_order() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        let outcome = start(&mut u, &mut env);
        assert_eq!(u.phase(), Phase::ConfigCodec);
        assert_eq!(env.take(), ["Config Codec dev 0 [01, 01]", "Config Codec dev 1 [01, 01]"]);
        // One device configured is not enough
        env.set_state(0, 1, AseState::CodecConfigured);
        u.on_ase_update(&mut env, LeDeviceId(0), 1);
        assert_eq!(u.phase(), Phase::ConfigCodec);
        env.set_state(1, 1, AseState::CodecConfigured);
        u.on_ase_update(&mut env, LeDeviceId(1), 1);
        assert_eq!(u.phase(), Phase::CreateCig);
        assert_eq!(env.take(), ["cig create 1 (2 CIS)"]);
        u.on_cig_created(&mut env, &cig_created(1, &[0x60, 0x61]));
        assert_eq!(u.phase(), Phase::ConfigQos);
        assert_eq!(env.take(), ["Config QoS dev 0 [02, 01]", "Config QoS dev 1 [02, 01]"]);
        both(&mut u, &mut env, AseState::QosConfigured);
        assert_eq!(u.phase(), Phase::Enable);
        assert_eq!(env.take(), ["Enable dev 0 [03, 01]", "Enable dev 1 [03, 01]"]);
        both(&mut u, &mut env, AseState::Enabling);
        assert_eq!(u.phase(), Phase::CreateCis);
        assert_eq!(env.take(), ["cis create 1 [60, 61] [40, 41]"]);
        u.on_cis_created(&mut env, &cis_created(1, 0x60, 0));
        assert_eq!(u.phase(), Phase::CreateCis);
        u.on_cis_created(&mut env, &cis_created(1, 0x61, 0));
        assert_eq!(u.phase(), Phase::WaitStreaming);
        assert!(outcome.borrow().is_none());
        both(&mut u, &mut env, AseState::Streaming);
        assert_eq!(u.phase(), Phase::Streaming);
        assert!(u.streaming());
        assert_eq!(env.take(), ["send [60, 61] queue 4 10000 us", "streaming true"]);
        assert_eq!(*outcome.borrow(), Some(Ok(())));
        assert!(u.uses_handle(0x41) && u.uses_handle(0x61) && !u.uses_handle(0x42));
        assert_eq!(u.plan().unwrap().contexts, CONTEXT_MEDIA);
    }

    #[test]
    fn stop_disables_drops_the_cis_releases_and_removes_the_cig() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        bring_up(&mut u, &mut env);
        env.take();
        let stopped = Rc::new(RefCell::new(0));
        let s = stopped.clone();
        u.stop(&mut env, Box::new(move || *s.borrow_mut() += 1));
        assert_eq!(u.phase(), Phase::Disable);
        assert_eq!(env.take(), ["stop sending", "Disable dev 0 [05, 01]", "Disable dev 1 [05, 01]"]);
        // A second stop while stopping is chained
        let s = stopped.clone();
        u.stop(&mut env, Box::new(move || *s.borrow_mut() += 1));
        both(&mut u, &mut env, AseState::QosConfigured);
        assert_eq!(u.phase(), Phase::Release);
        // The CIS are dropped before the Release
        assert_eq!(env.take(), ["disconnect 60", "disconnect 61", "Release dev 0 [08, 01]", "Release dev 1 [08, 01]"]);
        // The server keeps the ASE Releasing until the CIS is gone
        both(&mut u, &mut env, AseState::Releasing);
        u.on_link_lost(&mut env, 0x60);
        u.on_link_lost(&mut env, 0x61);
        assert_eq!(env.take(), ["cis down 60", "cis down 61"]);
        assert_eq!(u.phase(), Phase::Release);
        both(&mut u, &mut env, AseState::Idle);
        assert_eq!(u.phase(), Phase::RemoveCig);
        assert_eq!(env.take(), ["cig remove 1"]);
        assert_eq!(*stopped.borrow(), 0);
        u.on_cig_removed(&mut env);
        assert_eq!(u.phase(), Phase::Idle);
        assert_eq!(env.take(), ["streaming false"]);
        assert_eq!(*stopped.borrow(), 2);
        assert!(env.lost.is_none());
        // Stopping an idle stream completes at once
        let s = stopped.clone();
        u.stop(&mut env, Box::new(move || *s.borrow_mut() += 1));
        assert_eq!(*stopped.borrow(), 3);
    }

    #[test]
    fn enable_waits_for_an_available_context() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], 0), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        start(&mut u, &mut env);
        both(&mut u, &mut env, AseState::CodecConfigured);
        u.on_cig_created(&mut env, &cig_created(1, &[0x60, 0x61]));
        env.take();
        both(&mut u, &mut env, AseState::QosConfigured);
        assert_eq!(u.phase(), Phase::Enable);
        assert!(env.take().is_empty(), "no Enable without a context");
        // Another device's contexts do not matter; this one's do
        u.on_available_contexts(&mut env, LeDeviceId(1));
        assert!(env.take().is_empty());
        env.devices[0].available_sink_contexts = CONTEXT_UNSPECIFIED | CONTEXT_MEDIA;
        u.on_available_contexts(&mut env, LeDeviceId(0));
        assert_eq!(env.take(), ["Enable dev 0 [03, 01]", "Enable dev 1 [03, 01]"]);
        assert_eq!(u.plan().unwrap().contexts, CONTEXT_MEDIA);
    }

    #[test]
    fn enable_timeout_without_context_fails_and_tears_down() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], 0), device(1, 0x41, &[1], 0)]);
        let mut u = Unicast::default();
        let outcome = start(&mut u, &mut env);
        both(&mut u, &mut env, AseState::CodecConfigured);
        u.on_cig_created(&mut env, &cig_created(1, &[0x60, 0x61]));
        both(&mut u, &mut env, AseState::QosConfigured);
        env.take();
        u.on_timeout(&mut env);
        // Nothing to disable or drop: Release, then the CIG
        assert_eq!(u.phase(), Phase::Release);
        assert_eq!(env.take(), ["stop sending", "Release dev 0 [08, 01]", "Release dev 1 [08, 01]"]);
        both(&mut u, &mut env, AseState::Idle);
        assert_eq!(env.take(), ["cig remove 1"]);
        u.on_cig_removed(&mut env);
        let r = outcome.borrow().clone().unwrap();
        assert!(r.unwrap_err().starts_with("no audio context available for the stream (wanted 0x0004"));
    }

    /// A headset with a microphone (sink ASE 1 + source ASE 3 on CIS 0) and,
    /// with `mic_member`, a second device with a source ASE only (CIS 1)
    fn conversational_plan(mic_member: bool) -> StreamPlan {
        let table = PresetTable::new();
        let mut plan = earbuds_plan();
        plan.cis.truncate(1);
        let mic = |ase_id| SourceDir { ase_id, channels: 1, allocation: LOCATION_FRONT_LEFT, octets: 80 };
        plan.cis[0].cis_id = 0;
        plan.cis[0].source_ase = Some(mic(3));
        if mic_member {
            plan.cis.push(CisPlan {
                device_id: 1,
                ase_id: 0,
                cis_id: 1,
                acl: 0,
                cis_handle: 0xFFFF,
                channels: Vec::new(),
                source_ase: Some(mic(3)),
                preset: None,
            });
        }
        let preset = table.find("32_2_1").unwrap().clone();
        plan.source = Some(SourcePlan {
            presentation_delay_us: preset.presentation_delay_us,
            preset,
            requested_contexts: CONTEXT_CONVERSATIONAL,
            contexts: CONTEXT_CONVERSATIONAL,
            rates: vec![32000],
        });
        plan
    }

    #[test]
    fn the_microphone_shares_the_media_latency_within_the_server_preference() {
        // A source ASE that allows less keeps its own cap
        let mut d = mic_device(0, 0x40, true);
        d.ases[1].pref_max_latency_ms = 60;
        let mut env = Fake::new(vec![d]);
        let mut u = Unicast::default();
        u.start(&mut env, conversational_plan(false), Box::new(|_| {}));
        env.take();
        for (ase, state) in [(1, AseState::CodecConfigured), (3, AseState::CodecConfigured)] {
            env.set_state(0, ase, state);
            u.on_ase_update(&mut env, LeDeviceId(0), ase);
        }
        let cig = env.cig.clone().unwrap();
        assert_eq!((cig.max_transport_latency_c_to_p, cig.max_transport_latency_p_to_c), (100, 60));
    }

    #[test]
    fn lc3_ll_asks_for_the_short_presentation_delay_the_sinks_allow() {
        let t = PresetTable::default();
        let (ll, hr, gr) = (t.find("48_6_1").unwrap(), t.find("48_6_2").unwrap(), t.find("48_4_gr").unwrap());
        // Earbuds that take 8 to 40 ms (issue #86)
        assert_eq!(sink_presentation_delay(ll, true, (8_000, 40_000), 0), 10_000);
        assert_eq!(sink_presentation_delay(hr, true, (8_000, 40_000), 0), 40_000);
        assert_eq!(sink_presentation_delay(gr, true, (8_000, 40_000), 0), 10_000);
        // Within what the sinks support
        assert_eq!(sink_presentation_delay(ll, true, (20_000, 40_000), 0), 20_000);
        assert_eq!(sink_presentation_delay(ll, true, (0, 5_000), 0), 5_000);
        assert_eq!(sink_presentation_delay(hr, true, (0, 0xFF_FFFF), 0), 40_000);
        // Not below what the sinks prefer, up to the preset's own delay
        assert_eq!(sink_presentation_delay(ll, true, (8_000, 40_000), 20_000), 20_000);
        assert_eq!(sink_presentation_delay(ll, true, (8_000, 60_000), 50_000), 40_000);
        assert_eq!(sink_presentation_delay(hr, true, (8_000, 40_000), 20_000), 40_000);
        // A preset chosen by hand keeps its own delay
        assert_eq!(sink_presentation_delay(ll, false, (8_000, 40_000), 0), 40_000);
        assert_eq!(sink_presentation_delay(gr, false, (8_000, 40_000), 0), 10_000);
    }

    #[test]
    fn developer_cig_overrides_reach_the_cig_and_config_qos() {
        let mut env = Fake::new(vec![mic_device(0, 0x40, true)]);
        env.overrides = CigOverrides {
            latency_c_to_p_ms: 60,
            latency_p_to_c_ms: 9000,
            rtn_c_to_p: Some(2),
            rtn_p_to_c: Some(40),
            interleaved: true,
        };
        let mut u = Unicast::default();
        u.start(&mut env, conversational_plan(false), Box::new(|_| {}));
        for ase in [1, 3] {
            env.set_state(0, ase, AseState::CodecConfigured);
            u.on_ase_update(&mut env, LeDeviceId(0), ase);
        }
        let cig = env.cig.clone().unwrap();
        // Out of range: clamped (4000 ms, RTN 15)
        assert_eq!((cig.max_transport_latency_c_to_p, cig.max_transport_latency_p_to_c, cig.packing), (60, 4000, 1));
        assert_eq!((cig.cis[0].rtn_c_to_p, cig.cis[0].rtn_p_to_c), (2, 15));
        u.on_cig_created(&mut env, &cig_created(1, &[0x60]));
        // Config QoS: per ASE 16 bytes after opcode and count; RTN at +10,
        // max transport latency at +11
        let qos = env.cp.last().unwrap().clone();
        let ases: Vec<(u8, u8, u16)> =
            qos[2..].chunks(16).map(|a| (a[0], a[10], u16::from_le_bytes([a[11], a[12]]))).collect();
        assert_eq!(ases, [(1, 2, 60), (3, 15, 4000)]);
    }

    #[test]
    fn no_developer_overrides_leave_the_plan_as_it_is() {
        let (mut latency, mut rtn, mut packing) = ([100, 95], [13, 13], 0);
        assert!(!apply_overrides(CigOverrides::default(), &mut latency, &mut rtn, &mut packing));
        assert_eq!((latency, rtn, packing), ([100, 95], [13, 13], 0));
    }

    fn mic_device(id: u32, acl: u16, sink: bool) -> LeDevice {
        let mut d = device(id, acl, if sink { &[1] } else { &[] }, CONTEXT_MEDIA);
        d.available_source_contexts = CONTEXT_CONVERSATIONAL;
        d.ases.push(Ase { id: 3, sink: false, state: AseState::Idle, value_handle: 0x23, ..Ase::default() });
        d
    }

    #[test]
    fn source_ases_get_receiver_start_and_stop_ready() {
        let mut env = Fake::new(vec![mic_device(0, 0x40, true)]);
        let mut u = Unicast::default();
        let outcome: Outcome = Rc::default();
        let o = outcome.clone();
        u.start(&mut env, conversational_plan(false), Box::new(move |r| *o.borrow_mut() = Some(r)));
        // Both ASEs in one Config Codec
        assert_eq!(env.take(), ["Config Codec dev 0 [01, 02]"]);
        let all = |u: &mut Unicast, env: &mut Fake, sink: AseState, source: AseState| {
            env.set_state(0, 1, sink);
            u.on_ase_update(env, LeDeviceId(0), 1);
            env.set_state(0, 3, source);
            u.on_ase_update(env, LeDeviceId(0), 3);
        };
        all(&mut u, &mut env, AseState::CodecConfigured, AseState::CodecConfigured);
        assert_eq!(env.take(), ["cig create 1 (1 CIS)"]);
        let cig = env.cig.clone().unwrap();
        assert_eq!((cig.sdu_interval_c_to_p, cig.sdu_interval_p_to_c), (10000, 10000));
        // One max transport latency for the CIG: the larger (issue #86)
        assert_eq!((cig.max_transport_latency_c_to_p, cig.max_transport_latency_p_to_c), (100, 100));
        assert_eq!((cig.cis[0].max_sdu_c_to_p, cig.cis[0].max_sdu_p_to_c), (155, 80));
        assert_eq!((cig.cis[0].rtn_c_to_p, cig.cis[0].rtn_p_to_c), (13, 2));
        u.on_cig_created(&mut env, &cig_created(1, &[0x60]));
        assert_eq!(env.take(), ["Config QoS dev 0 [02, 02]"]);
        all(&mut u, &mut env, AseState::QosConfigured, AseState::QosConfigured);
        assert_eq!(env.take(), ["Enable dev 0 [03, 02]"]);
        all(&mut u, &mut env, AseState::Enabling, AseState::Enabling);
        assert_eq!(env.take(), ["cis create 1 [60] [40]"]);
        u.on_cis_created(&mut env, &cis_created(1, 0x60, 0));
        // The client is the receiver of the source ASE
        assert_eq!(u.phase(), Phase::WaitStreaming);
        assert_eq!(env.take(), ["receive [60]", "Receiver Start Ready dev 0 [04, 01]"]);
        // Sent once only
        u.on_ase_update(&mut env, LeDeviceId(0), 3);
        assert!(env.take().is_empty());
        env.set_state(0, 1, AseState::Streaming);
        u.on_ase_update(&mut env, LeDeviceId(0), 1);
        assert_eq!(u.phase(), Phase::WaitStreaming, "the source ASE is not streaming yet");
        env.set_state(0, 3, AseState::Streaming);
        u.on_ase_update(&mut env, LeDeviceId(0), 3);
        assert_eq!(u.phase(), Phase::Streaming);
        assert_eq!(env.take(), ["send [60] queue 8 10000 us", "streaming true"]);
        assert_eq!(*outcome.borrow(), Some(Ok(())));

        // Stop: the source ASE goes Disabling and waits for Receiver Stop
        // Ready
        u.stop(&mut env, Box::new(|| {}));
        assert_eq!(env.take(), ["stop sending", "Disable dev 0 [05, 02]"]);
        all(&mut u, &mut env, AseState::QosConfigured, AseState::Disabling);
        assert_eq!(u.phase(), Phase::Disable);
        assert_eq!(env.take(), ["Receiver Stop Ready dev 0 [06, 01]"]);
        env.set_state(0, 3, AseState::QosConfigured);
        u.on_ase_update(&mut env, LeDeviceId(0), 3);
        assert_eq!(u.phase(), Phase::Release);
        assert_eq!(env.take(), ["disconnect 60", "Release dev 0 [08, 02]"]);
    }

    #[test]
    fn rejected_enable_metadata_is_retried_plainer() {
        let mut env = Fake::new(vec![mic_device(0, 0x40, true)]);
        let mut u = Unicast::default();
        let outcome: Outcome = Rc::default();
        let o = outcome.clone();
        u.start(&mut env, conversational_plan(false), Box::new(move |r| *o.borrow_mut() = Some(r)));
        let all = |u: &mut Unicast, env: &mut Fake, state: AseState| {
            for ase in [1, 3] {
                env.set_state(0, ase, state);
                u.on_ase_update(env, LeDeviceId(0), ase);
            }
        };
        all(&mut u, &mut env, AseState::CodecConfigured);
        u.on_cig_created(&mut env, &cig_created(1, &[0x60]));
        all(&mut u, &mut env, AseState::QosConfigured);
        assert_eq!(
            env.take(),
            [
                "Config Codec dev 0 [01, 02]",
                "cig create 1 (1 CIS)",
                "Config QoS dev 0 [02, 02]",
                "Enable dev 0 [03, 02]"
            ]
        );
        let first = env.cp.last().cloned().unwrap();
        assert!(first.windows(2).any(|w| w == [0x03, META_CCID_LIST]), "a CCID list at first: {first:02x?}");
        // Both ASEs: Rejected Metadata (as an EarFun answered)
        u.on_cp_response(&mut env, LeDeviceId(0), &[ASE_OP_ENABLE, 2, 1, 0x0B, 0x00, 3, 0x0B, 0x02]);
        assert_eq!(env.take(), ["Enable dev 0 [03, 02]"]);
        assert!(outcome.borrow().is_none(), "not failed");
        // One context (the microphone's, Conversational), no CCID list
        let ctx = CONTEXT_CONVERSATIONAL.to_le_bytes();
        let plain = vec![3, META_STREAMING_CONTEXTS, ctx[0], ctx[1]];
        assert_eq!(env.cp.last().unwrap(), &cp_with_metadata(ASE_OP_ENABLE, &[(1, plain.clone()), (3, plain)]));
        // Rejected again: Unspecified
        u.on_cp_response(&mut env, LeDeviceId(0), &[ASE_OP_ENABLE, 1, 3, 0x0B, 0x02]);
        let u1 = CONTEXT_UNSPECIFIED.to_le_bytes();
        assert_eq!(
            env.cp.last().unwrap(),
            &cp_with_metadata(ASE_OP_ENABLE, &[(3, vec![3, META_STREAMING_CONTEXTS, u1[0], u1[1]])]),
            "only the rejected ASE"
        );
        assert!(outcome.borrow().is_none());
        // A third rejection fails the start (reported once the ASEs are
        // released)
        env.take();
        u.on_cp_response(&mut env, LeDeviceId(0), &[ASE_OP_ENABLE, 1, 3, 0x0B, 0x02]);
        assert!(!env.take().iter().any(|l| l.starts_with("Enable")));
        assert!(u.phase().stopping(), "stopping, not {}", u.phase().name());
        assert_eq!(u.fail_reason, "ASE 3: op 0x03 rejected (response 0x0b reason 0x02)");
    }

    #[test]
    fn rejected_enable_for_another_reason_fails_at_once() {
        let mut env = Fake::new(vec![mic_device(0, 0x40, true)]);
        let mut u = Unicast::default();
        let outcome: Outcome = Rc::default();
        let o = outcome.clone();
        u.start(&mut env, conversational_plan(false), Box::new(move |r| *o.borrow_mut() = Some(r)));
        for state in [AseState::CodecConfigured, AseState::QosConfigured] {
            for ase in [1, 3] {
                env.set_state(0, ase, state);
                u.on_ase_update(&mut env, LeDeviceId(0), ase);
            }
            if state == AseState::CodecConfigured {
                u.on_cig_created(&mut env, &cig_created(1, &[0x60]));
            }
        }
        env.take();
        // Metadata on one ASE, Insufficient Resources on the other
        u.on_cp_response(&mut env, LeDeviceId(0), &[ASE_OP_ENABLE, 2, 1, 0x0B, 0x00, 3, 0x0D, 0x00]);
        assert!(!env.take().iter().any(|l| l.starts_with("Enable")));
        assert!(u.phase().stopping(), "stopping, not {}", u.phase().name());
    }

    #[test]
    fn a_source_only_cis_is_not_sent_on() {
        let mut env = Fake::new(vec![mic_device(0, 0x40, true), mic_device(1, 0x41, false)]);
        let mut u = Unicast::default();
        u.start(&mut env, conversational_plan(true), Box::new(|_| {}));
        assert_eq!(env.take(), ["Config Codec dev 0 [01, 02]", "Config Codec dev 1 [01, 01]"]);
        let each = |u: &mut Unicast, env: &mut Fake, state: AseState| {
            for (dev, ase) in [(0, 1), (0, 3), (1, 3)] {
                env.set_state(dev, ase, state);
                u.on_ase_update(env, LeDeviceId(dev), ase);
            }
        };
        each(&mut u, &mut env, AseState::CodecConfigured);
        let cig = env.cig.clone().unwrap();
        assert_eq!((cig.cis[1].max_sdu_c_to_p, cig.cis[1].max_sdu_p_to_c), (0, 80));
        u.on_cig_created(&mut env, &cig_created(1, &[0x60, 0x61]));
        each(&mut u, &mut env, AseState::QosConfigured);
        each(&mut u, &mut env, AseState::Enabling);
        env.take();
        u.on_cis_created(&mut env, &cis_created(1, 0x60, 0));
        u.on_cis_created(&mut env, &cis_created(1, 0x61, 0));
        assert_eq!(
            env.take(),
            ["receive [60, 61]", "Receiver Start Ready dev 0 [04, 01]", "Receiver Start Ready dev 1 [04, 01]"]
        );
        each(&mut u, &mut env, AseState::Streaming);
        // Only the CIS with a sink ASE: the encode thread fills one SDU
        assert_eq!(env.take(), ["send [60] queue 8 10000 us", "streaming true"]);
    }

    #[test]
    fn a_microphone_ase_leaving_streaming_lets_the_sound_play_on() {
        let mut env = Fake::new(vec![mic_device(0, 0x40, true), mic_device(1, 0x41, false)]);
        let mut u = Unicast::default();
        u.start(&mut env, conversational_plan(true), Box::new(|_| {}));
        let each = |u: &mut Unicast, env: &mut Fake, state: AseState| {
            for (dev, ase) in [(0, 1), (0, 3), (1, 3)] {
                env.set_state(dev, ase, state);
                u.on_ase_update(env, LeDeviceId(dev), ase);
            }
        };
        each(&mut u, &mut env, AseState::CodecConfigured);
        u.on_cig_created(&mut env, &cig_created(1, &[0x60, 0x61]));
        each(&mut u, &mut env, AseState::QosConfigured);
        each(&mut u, &mut env, AseState::Enabling);
        u.on_cis_created(&mut env, &cis_created(1, 0x60, 0));
        u.on_cis_created(&mut env, &cis_created(1, 0x61, 0));
        each(&mut u, &mut env, AseState::Streaming);
        env.take();
        // The microphone of the device that also plays: nothing is dropped
        env.set_state(0, 3, AseState::Disabling);
        u.on_ase_update(&mut env, LeDeviceId(0), 3);
        // The device with only a microphone: neither
        env.set_state(1, 3, AseState::Disabling);
        u.on_ase_update(&mut env, LeDeviceId(1), 3);
        assert!(env.lost.is_none());
        assert_eq!(env.take(), Vec::<String>::new());
        // The last sink ASE: the stream is lost
        env.set_state(0, 1, AseState::Releasing);
        u.on_ase_update(&mut env, LeDeviceId(0), 1);
        assert_eq!(env.lost.as_deref(), Some("an ASE left the Streaming state"));
    }

    #[test]
    fn link_loss_while_streaming_is_reported() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        bring_up(&mut u, &mut env);
        env.take();
        u.on_link_lost(&mut env, 0x42);
        assert!(env.lost.is_none(), "not a link of the stream");
        // The right earbud's CIS: the left one plays on
        u.on_link_lost(&mut env, 0x61);
        assert!(env.lost.is_none(), "one earbud left, the other plays on");
        assert_eq!(env.take(), ["cis down 61", "member lost 1: its CIS went down"]);
        // The left one's ACL: its CIS go with it, nothing plays any more
        u.on_link_lost(&mut env, 0x40);
        assert_eq!(env.lost.as_deref(), Some("a link of the stream went down"));
        assert_eq!(env.take(), ["cis down 60"]);
    }

    #[test]
    fn an_ase_leaving_streaming_drops_its_device_while_another_streams() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        bring_up(&mut u, &mut env);
        env.take();
        env.set_state(1, 1, AseState::Disabling);
        u.on_ase_update(&mut env, LeDeviceId(1), 1);
        assert!(env.lost.is_none());
        assert_eq!(env.take(), ["member lost 1: its ASE left the Streaming state"]);
        // The last one streaming: the stream is lost
        env.set_state(0, 1, AseState::Releasing);
        u.on_ase_update(&mut env, LeDeviceId(0), 1);
        assert_eq!(env.lost.as_deref(), Some("an ASE left the Streaming state"));
    }

    #[test]
    fn an_acl_lost_while_streaming_takes_its_cis_and_the_other_plays_on() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        bring_up(&mut u, &mut env);
        env.take();
        u.on_link_lost(&mut env, 0x41);
        assert!(env.lost.is_none());
        assert_eq!(env.take(), ["cis down 61", "member lost 1: its link went down"]);
        // Its CIS event after the ACL's: nothing more
        u.on_link_lost(&mut env, 0x61);
        assert!(env.lost.is_none());
    }

    #[test]
    fn rejected_config_fails_the_start() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        let outcome = start(&mut u, &mut env);
        env.take();
        // Config Codec of ASE 1 on device 1 rejected (response 0x09)
        u.on_cp_response(&mut env, LeDeviceId(1), &[ASE_OP_CONFIG_CODEC, 1, 1, 0x09, 0x02]);
        // Nothing to disable or release (the ASEs stayed Idle) and no CIG
        // was created: done at once, without LE Remove CIG
        assert_eq!(u.phase(), Phase::Idle);
        assert!(!env.take().iter().any(|l| l.starts_with("cig remove")));
        let r = outcome.borrow().clone().unwrap();
        assert_eq!(r.unwrap_err(), "ASE 1: op 0x01 rejected (response 0x09 reason 0x02)");
    }

    #[test]
    fn cig_id_in_use_takes_the_next_and_busy_hci_retries_cis_drop() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        env.cig_status = vec![ERROR_CODE_ACL_CONNECTION_ALREADY_EXISTS];
        let mut u = Unicast::default();
        start(&mut u, &mut env);
        both(&mut u, &mut env, AseState::CodecConfigured);
        assert_eq!(&env.take()[2..], ["cig create 1 (2 CIS)", "cig create 2 (2 CIS)"]);
        assert_eq!(u.plan().unwrap().cig_id, 2);
        u.on_cig_created(&mut env, &cig_created(2, &[0x60, 0x61]));
        both(&mut u, &mut env, AseState::QosConfigured);
        both(&mut u, &mut env, AseState::Enabling);
        u.on_cis_created(&mut env, &cis_created(2, 0x60, 0));
        u.on_cis_created(&mut env, &cis_created(2, 0x61, 0));
        both(&mut u, &mut env, AseState::Streaming);
        env.take();
        u.stop(&mut env, Box::new(|| {}));
        both(&mut u, &mut env, AseState::QosConfigured);
        env.take();
        env.can_send = false;
        assert!(env.take().is_empty());
        env.can_send = true;
        u.drop_cis(&mut env);
        assert!(env.take().is_empty(), "already dropped");
        // HCI busy: the drop waits for the timer
        let mut env2 = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u2 = Unicast::default();
        bring_up(&mut u2, &mut env2);
        u2.stop(&mut env2, Box::new(|| {}));
        env2.can_send = false;
        env2.take();
        both(&mut u2, &mut env2, AseState::QosConfigured);
        assert_eq!(env2.take(), ["arm drop 2", "Release dev 0 [08, 01]", "Release dev 1 [08, 01]"]);
        env2.can_send = true;
        u2.drop_cis(&mut env2);
        assert_eq!(env2.take(), ["disconnect 60", "disconnect 61"]);
    }

    /// The second CIS refused, the stream torn down as far as the CIG
    /// removal, which waits for the first CIS's event
    fn refused_and_waiting_to_remove(u: &mut Unicast, env: &mut Fake) -> Outcome {
        let outcome = start(u, env);
        both(u, env, AseState::CodecConfigured);
        u.on_cig_created(env, &cig_created(1, &[0x60, 0x61]));
        both(u, env, AseState::QosConfigured);
        both(u, env, AseState::Enabling);
        env.take();
        u.on_cis_created(env, &cis_created(1, 0x61, 0x1E));
        assert_eq!(u.phase(), Phase::Disable);
        assert_eq!(env.take(), ["stop sending", "Disable dev 0 [05, 01]", "Disable dev 1 [05, 01]"]);
        both(u, env, AseState::QosConfigured);
        assert_eq!(env.take(), ["Release dev 0 [08, 01]", "Release dev 1 [08, 01]"]);
        both(u, env, AseState::Idle);
        assert_eq!(u.phase(), Phase::RemoveCig);
        assert!(env.take().is_empty(), "one CIS event is still to come");
        outcome
    }

    #[test]
    fn a_cis_up_while_the_cig_removal_waits_is_dropped_before_it() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        let outcome = refused_and_waiting_to_remove(&mut u, &mut env);
        // BTstack would undo a removal asked for inside this event
        u.on_cis_created(&mut env, &cis_created(1, 0x60, 0));
        assert_eq!(env.take(), ["disconnect 60"]);
        u.on_link_lost(&mut env, 0x60);
        assert_eq!(env.take(), ["cis down 60", "cig remove 1"]);
        u.on_cig_removed(&mut env);
        assert_eq!(u.phase(), Phase::Idle);
        let r = outcome.borrow().clone().unwrap();
        assert_eq!(r.unwrap_err(), "CIS 0x0061 could not be established (0x1e)");
    }

    #[test]
    fn the_last_cis_refused_while_the_cig_removal_waits_removes_it_after_the_event() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        refused_and_waiting_to_remove(&mut u, &mut env);
        u.on_cis_created(&mut env, &cis_created(1, 0x60, 0x1E));
        assert_eq!(env.take(), ["arm remove 1"]);
        u.on_remove_timer(&mut env);
        assert_eq!(env.take(), ["cig remove 1"]);
        // The timer again changes nothing
        u.on_remove_timer(&mut env);
        assert!(env.take().is_empty());
        u.on_cig_removed(&mut env);
        assert_eq!(u.phase(), Phase::Idle);
    }

    #[test]
    fn a_stale_state_while_stopping_is_read_again() {
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        bring_up(&mut u, &mut env);
        u.stop(&mut env, Box::new(|| {}));
        both(&mut u, &mut env, AseState::QosConfigured);
        u.on_link_lost(&mut env, 0x60);
        u.on_link_lost(&mut env, 0x61);
        // Device 1 notified Idle before Releasing
        env.set_state(0, 1, AseState::Idle);
        u.on_ase_update(&mut env, LeDeviceId(0), 1);
        env.set_state(1, 1, AseState::Releasing);
        u.on_ase_update(&mut env, LeDeviceId(1), 1);
        env.take();
        u.on_refresh(&mut env);
        assert_eq!(env.take(), ["read ASE 1 dev 1"]);
        env.set_state(1, 1, AseState::Idle);
        u.on_ase_update(&mut env, LeDeviceId(1), 1);
        assert_eq!(u.phase(), Phase::RemoveCig);
        // Not stopping in a step that waits for ASEs: nothing to read
        u.on_refresh(&mut env);
        assert!(!env.take().iter().any(|l| l.starts_with("read")));
    }

    #[test]
    fn an_ase_still_enabling_with_its_cis_up_is_read_again() {
        // Issue #86: one ASE went Streaming, the other stayed Enabling
        let mut env = Fake::new(vec![device(0, 0x40, &[1], CONTEXT_MEDIA), device(1, 0x41, &[1], CONTEXT_MEDIA)]);
        let mut u = Unicast::default();
        let outcome = start(&mut u, &mut env);
        both(&mut u, &mut env, AseState::CodecConfigured);
        u.on_cig_created(&mut env, &cig_created(1, &[0x60, 0x61]));
        both(&mut u, &mut env, AseState::QosConfigured);
        both(&mut u, &mut env, AseState::Enabling);
        u.on_cis_created(&mut env, &cis_created(1, 0x60, 0));
        u.on_cis_created(&mut env, &cis_created(1, 0x61, 0));
        env.set_state(0, 1, AseState::Streaming);
        u.on_ase_update(&mut env, LeDeviceId(0), 1);
        assert_eq!(u.phase(), Phase::WaitStreaming);
        env.take();
        u.on_refresh(&mut env);
        assert_eq!(env.take(), ["read ASE 1 dev 1"]);
        // The read finds it Streaming: the stream starts
        env.set_state(1, 1, AseState::Streaming);
        u.on_ase_update(&mut env, LeDeviceId(1), 1);
        assert_eq!(u.phase(), Phase::Streaming);
        assert_eq!(*outcome.borrow(), Some(Ok(())));
        // Streaming: nothing to read
        u.on_refresh(&mut env);
        assert!(!env.take().iter().any(|l| l.starts_with("read")));
    }
}
