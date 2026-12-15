//! The LE Audio worker API on [`BtHost`] (v1 le_audio::Core's worker
//! functions): blocking calls for core's LE session and the CLI that run
//! their work on the BTstack thread and wait for it with a timeout. A user
//! stop ([`crate::Canceller`], `cancel_pending_waits`) ends the waits, as
//! for A2DP; the teardown calls (`le_stop_stream`, `le_disconnect`,
//! `le_disconnect_all`) are not cancellable, so a stop still tears down.
//! `le_scan` and `le_find` start a user operation: they clear a cancel left
//! from an earlier stop (as `BtHost::connect` / `scan` do). Never call these
//! from the BTstack thread (a hook, a GATT callback): they would deadlock
//! until their timeout.
//!
//! With `HostConfig::le_audio` None every call fails at once (`le_ready`
//! false, empty results, errors).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::time::{Duration, Instant};

use le_audio::plan::StreamPlan;
use le_audio::sdu_queue::{SduQueue, SduSet};

use super::core::{ConnectOptions, ConnectResult, LeCtx, LeDone, LeLinkParams};
use super::gatt_client::GattService;
use super::iso_recv::{LeRxHandle, LeRxStats, LeRxStream, RX_RING_SDUS};
use super::iso_send::queue_depth;
use super::{
    HearingAidAdvert, LeAddr, LeDeviceId, LeDeviceInfo, LeReconfigureError, LeScanResult, LeSduSink, LeStreamRequest,
    LeStreamStarted, LeStreamStats, LeStreamStatus,
};
use crate::BtHost;

/// v1 Core::run's default
const RUN_TIMEOUT: Duration = Duration::from_secs(3);
/// The whole BAP set-up (v1)
const START_TIMEOUT: Duration = Duration::from_secs(45);
const STOP_TIMEOUT: Duration = Duration::from_secs(8);
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// [`BtHost::le_connect_within`]: the link did not come up
pub const LE_NO_LINK: &str = "no answer at that address";
/// [`BtHost::le_connect_within`]: the link went down (or SM timed out)
/// while the stored key secured it: the bond is fine, another try may do
pub const LE_SECURING_CUT: &str = "the link went down while it was being secured";
/// [`BtHost::le_read`]: the device is gone or gave no answer (not an ATT
/// error)
pub const LE_NO_ANSWER: u8 = 0xFF;
/// Waits look at the cancel this often
const POLL: Duration = Duration::from_millis(50);
const FIND_POLL: Duration = Duration::from_millis(100);
/// [`BtHost::le_scan_start`]: 30 ms of every 60 ms (0.625 ms units)
const SHARED_SCAN_INTERVAL: u16 = 0x0060;
const SHARED_SCAN_WINDOW: u16 = 0x0030;

/// A completion the worker waits for (the first `set` counts)
#[derive(Default)]
struct Signal {
    value: Mutex<Option<bool>>,
    cv: Condvar,
}

impl Signal {
    fn set(&self, ok: bool) {
        let mut v = self.value.lock().unwrap_or_else(|e| e.into_inner());
        if v.is_none() {
            *v = Some(ok);
            self.cv.notify_all();
        }
    }

    fn wait(&self, timeout: Duration) -> Option<bool> {
        let v = self.value.lock().unwrap_or_else(|e| e.into_inner());
        let (v, _) = self.cv.wait_timeout_while(v, timeout, |v| v.is_none()).unwrap_or_else(|e| e.into_inner());
        *v
    }
}

impl BtHost {
    /// LE Audio usable: configured, the LE core initialized and HCI working
    /// (v1 Core::ready)
    pub fn le_ready(&self) -> bool {
        self.le_on && self.le_core_ready()
    }

    /// Hearing aids usable: configured (HostConfig::asha), the LE core
    /// initialized and HCI working; with or without LE Audio
    pub fn asha_ready(&self) -> bool {
        self.asha_on && self.le_core_ready()
    }

    /// LE devices may be scanned for, connected and disconnected with LE
    /// Audio's connection code: LE Audio or hearing aids
    fn le_links_ready(&self) -> bool {
        (self.le_on || self.asha_on) && self.le_core_ready()
    }

    /// The LE core runs and HCI works: LE Audio, or keyboards and mice
    /// without it (an LE scan for them works then)
    pub fn le_core_ready(&self) -> bool {
        self.le_core_on && self.le.initialized.load(Ordering::Acquire) && self.le.hci_working.load(Ordering::Acquire)
    }

    /// ISO buffers of the controller (LE Read Buffer Size v2):
    /// (ISO_Data_Packet_Length, Total_Num_ISO_Data_Packets). (0, 0): no ISO
    /// support, `le_start_stream` refuses (BTstack's ISO send would loop for
    /// ever).
    pub fn le_iso_buffers(&self) -> (u16, u8) {
        self.le.iso_buffers()
    }

    /// LE scan (extended scanning when the controller has it, else legacy)
    /// for `duration`: all advertisers, `le_audio` marks LE Audio devices
    pub fn le_scan(&self, duration: Duration) -> Vec<LeScanResult> {
        if !self.le_links_ready() {
            return Vec::new();
        }
        self.le_fresh_operation();
        tracing::info!("LE Audio: scanning for {} ms", duration.as_millis());
        self.le_run(RUN_TIMEOUT, |ctx| ctx.start_scan());
        let end = Instant::now() + duration;
        while Instant::now() < end && !self.le_cancelled() {
            std::thread::sleep(POLL.min(end.saturating_duration_since(Instant::now())));
        }
        self.le_run(RUN_TIMEOUT, |ctx| ctx.stop_scan()).unwrap_or_default()
    }

    /// Starts an LE scan that runs beside a classic one
    /// ([`BtHost::scan_with`]) until [`BtHost::le_scan_stop`]: half the time
    /// on air, the rest left to the inquiry and name requests. False when
    /// the LE core is not ready (LE Audio, or keyboards and mice).
    pub fn le_scan_start(&self) -> bool {
        if !self.le_core_ready() {
            return false;
        }
        tracing::info!("{}: scanning beside the classic scan", if self.le_on { "LE Audio" } else { "LE" });
        self.le_run(RUN_TIMEOUT, |ctx| ctx.start_scan_with(SHARED_SCAN_INTERVAL, SHARED_SCAN_WINDOW)).is_some()
    }

    /// The advertisers of the running [`BtHost::le_scan_start`] so far
    pub fn le_scan_results(&self) -> Vec<LeScanResult> {
        self.le_run(RUN_TIMEOUT, |ctx| ctx.scan_results()).unwrap_or_default()
    }

    /// Ends [`BtHost::le_scan_start`]'s scan: what it found
    pub fn le_scan_stop(&self) -> Vec<LeScanResult> {
        self.le_run(RUN_TIMEOUT, |ctx| ctx.stop_scan()).unwrap_or_default()
    }

    /// Scans until `addr` is seen (to learn its address type and name).
    /// `addr` may be an identity address or an RPA of a bonded device: an
    /// advertiser whose RPA resolves to the same identity matches too, and
    /// the result's `addr` is the address it advertises now (connect with
    /// that). None on timeout / cancel.
    pub fn le_find(&self, addr: [u8; 6], timeout: Duration) -> Option<LeScanResult> {
        self.le_find_any(&[addr], timeout).map(|(_, r)| r)
    }

    /// [`BtHost::le_find`] for the first of several devices to show up (the
    /// members of a coordinated set: whichever earbud is out of its case):
    /// its index in `addrs` and what was found. None on timeout / cancel or
    /// when `addrs` is empty.
    pub fn le_find_any(&self, addrs: &[[u8; 6]], timeout: Duration) -> Option<(usize, LeScanResult)> {
        self.find_any(addrs, timeout, false, None)
    }

    /// [`BtHost::le_find`] for a hearing aid: also found by what it
    /// advertises (`advert`: its side and HiSyncId) when it advertises with
    /// another private address now and has no bond that resolves it
    pub fn le_find_hearing_aid(
        &self,
        addr: [u8; 6],
        advert: Option<HearingAidAdvert>,
        timeout: Duration,
    ) -> Option<LeScanResult> {
        self.find_any(&[addr], timeout, false, advert).map(|(_, r)| r)
    }

    /// [`BtHost::le_find_any`] with a scan that leaves the radio to a
    /// running stream most of the time (a short window every
    /// 200 ms, [`QUIET_SCAN_INTERVAL`](super::core::QUIET_SCAN_INTERVAL)): the other earbud of a set looked for while
    /// one plays
    pub fn le_find_any_quietly(&self, addrs: &[[u8; 6]], timeout: Duration) -> Option<(usize, LeScanResult)> {
        self.find_any(addrs, timeout, true, None)
    }

    fn find_any(
        &self,
        addrs: &[[u8; 6]],
        timeout: Duration,
        quiet: bool,
        advert: Option<HearingAidAdvert>,
    ) -> Option<(usize, LeScanResult)> {
        if !self.le_links_ready() || addrs.is_empty() {
            return None;
        }
        self.le_fresh_operation();
        let wants: Vec<LeAddr> = addrs.iter().map(|&addr| LeAddr { addr, addr_type: LeAddr::RANDOM }).collect();
        let w = wants.clone();
        self.le_run(RUN_TIMEOUT, move |ctx| ctx.start_find(&w, quiet));
        let end = Instant::now() + timeout;
        let mut found = None;
        let shown = wants.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        tracing::debug!("LE Audio: find {shown} for {} ms", timeout.as_millis());
        while found.is_none() && Instant::now() < end && !self.le_cancelled() {
            std::thread::sleep(FIND_POLL);
            let w = wants.clone();
            found = self
                .le_run(RUN_TIMEOUT, move |ctx| {
                    w.iter()
                        .enumerate()
                        .find_map(|(i, &want)| Some((i, ctx.find_match(want)?)))
                        .or_else(|| Some((0, ctx.find_hearing_aid(advert?)?)))
                })
                .flatten();
        }
        tracing::debug!(
            "LE Audio: find {shown}: {}",
            found.as_ref().map_or("not found".to_string(), |(_, r)| format!("{} (type {})", r.addr, r.addr.addr_type))
        );
        self.le_run(RUN_TIMEOUT, |ctx| {
            ctx.stop_scan();
        });
        found
    }

    /// Connects, pairs / encrypts, discovers GATT, reads PACS / ASCS, runs
    /// the modules' on_gatt_ready ("connecting with <addr>", "LE Audio:
    /// <addr> ready (device N)"). An already connected device returns at
    /// once. `addr` may be an RPA or the identity of a bonded device: the id
    /// is the same for both. Err: why, for the log.
    pub fn le_connect(&self, addr: LeAddr, name: &str, timeout: Duration) -> Result<LeDeviceId, String> {
        self.le_connect_within(addr, name, timeout, timeout)
    }

    /// [`BtHost::le_connect`] that gives up ([`LE_NO_LINK`]) when the link
    /// is not up after `link`: the private address of an earbud seen a moment
    /// ago may be gone already (a WF-1000XM6 gave no answer for 30 s). To be
    /// looked for again then.
    pub fn le_connect_within(
        &self,
        addr: LeAddr,
        name: &str,
        link: Duration,
        timeout: Duration,
    ) -> Result<LeDeviceId, String> {
        self.le_connect_as(addr, name, link, timeout, ConnectOptions::default())
    }

    /// [`BtHost::le_connect`] without pairing or encryption: the GATT
    /// services are discovered as soon as the link is up (the probe; a
    /// receiver that pairs with its phone only). Reads that need security
    /// fail with their ATT error.
    pub fn le_connect_unsecured(&self, addr: LeAddr, name: &str, timeout: Duration) -> Result<LeDeviceId, String> {
        self.le_connect_as(addr, name, timeout, timeout, ConnectOptions { open: true, ..Default::default() })
    }

    /// [`BtHost::le_connect`] that only secures the link (pairing if
    /// needed) and discovers the services: no PACS / ASCS reads, and the
    /// profile modules (VCP, CSIP, ...) leave the device alone. A few
    /// seconds; for GATT work of its own (the Auracast assistant).
    pub fn le_connect_bare(&self, addr: LeAddr, name: &str, timeout: Duration) -> Result<LeDeviceId, String> {
        self.le_connect_as(addr, name, timeout, timeout, ConnectOptions { bare: true, ..Default::default() })
    }

    /// [`BtHost::le_connect_bare`] for a hearing aid: the link starts with
    /// `link`, the parameters a hearing aid streams with (one may drop a
    /// link that does not), and a link that fails to be established is not
    /// connected again here: the hearing aid may advertise with a new
    /// address after it. Err: why, and the HCI status or reason that ended
    /// the attempt (0: none).
    pub fn le_connect_hearing_aid(
        &self,
        addr: LeAddr,
        name: &str,
        timeout: Duration,
        link: LeLinkParams,
    ) -> Result<LeDeviceId, (String, u8)> {
        let options = ConnectOptions { bare: true, link: Some(link), no_retry: true, ..Default::default() };
        self.le_connect_with_reason(addr, name, timeout, timeout, options)
    }

    fn le_connect_as(
        &self,
        addr: LeAddr,
        name: &str,
        link: Duration,
        timeout: Duration,
        options: ConnectOptions,
    ) -> Result<LeDeviceId, String> {
        self.le_connect_with_reason(addr, name, link, timeout, options).map_err(|(e, _)| e)
    }

    fn le_connect_with_reason(
        &self,
        addr: LeAddr,
        name: &str,
        link: Duration,
        timeout: Duration,
        options: ConnectOptions,
    ) -> Result<LeDeviceId, (String, u8)> {
        if !self.le_links_ready() {
            return Err(("Bluetooth LE is not running".into(), 0));
        }
        tracing::info!("LE Audio: connecting to {addr} (address type {})", addr.addr_type);
        let result = Arc::new(Mutex::new(ConnectResult::default()));
        let (r, name) = (result.clone(), name.to_string());
        let up = || {
            let r = result.clone();
            self.le_run(RUN_TIMEOUT, move |ctx| {
                let id = r.lock().unwrap_or_else(|e| e.into_inner()).id;
                id.is_some_and(|i| ctx.device(LeDeviceId(i)).is_some_and(|d| d.connected()))
            })
            .unwrap_or(false)
        };
        let mut no_link = false;
        let ok = self.le_wait_link(
            timeout,
            true,
            move |ctx, done| ctx.start_connect(addr, name, r, done, options),
            Some((link, &up, &mut no_link)),
        );
        let (id, error, reason) = {
            let r = result.lock().unwrap_or_else(|e| e.into_inner());
            (r.id, r.error.clone(), r.reason)
        };
        match (ok, id) {
            (true, Some(id)) => {
                tracing::info!("LE Audio: {addr} ready (device {id})");
                Ok(LeDeviceId(id))
            }
            _ => {
                let error = if !error.is_empty() {
                    error
                } else if self.le_cancelled() {
                    "cancelled".into()
                } else if no_link {
                    LE_NO_LINK.into()
                } else {
                    "no answer (timeout)".into()
                };
                tracing::warn!("LE Audio: connecting to {addr} failed: {error}");
                // Abandon the attempt: cancel the connect or drop the link
                // (the id is read there: a merge may have moved it). The
                // step it stopped at goes to the log first (issue #811).
                let r = result.clone();
                let stage = self.le_run(RUN_TIMEOUT, move |ctx| {
                    let id = r.lock().unwrap_or_else(|e| e.into_inner()).id;
                    let stage = id.is_some().then(|| ctx.connect_stage(id));
                    ctx.abandon_connect(id);
                    stage
                });
                if let Some(stage) = stage.flatten() {
                    tracing::info!("LE Audio: {addr}: the connection setup stopped at {stage}");
                }
                Err((error, reason))
            }
        }
    }

    /// Disconnects one device (waits up to 3 s)
    pub fn le_disconnect(&self, device: LeDeviceId) {
        if !self.le_on && !self.asha_on {
            return;
        }
        let ok = self.le_wait(DISCONNECT_TIMEOUT, false, move |ctx, done| ctx.disconnect_device(device, done));
        tracing::debug!(
            "LE Audio: disconnect device {}: {}",
            device.0,
            if ok { "done" } else { "failed or timed out" }
        );
    }

    /// Disconnects every LE device (waits up to 3 s)
    pub fn le_disconnect_all(&self) {
        for d in self.le_devices() {
            if d.connected {
                self.le_disconnect(d.id);
            }
        }
    }

    /// Plans and sets up the unicast stream to `devices` (connected and
    /// ready), after the modules' prepare_group / adjust_stream_request:
    /// plan_stream, the jitter buffer (with the encoded silence set
    /// `silence(&plan)` gives: one silent LC3 SDU per CIS), the BAP
    /// procedure, ISO sending. Returns once audio may flow ("Streaming LE
    /// Audio: <summary>"); push the SDU sets into the returned sink. Err:
    /// why ("adapter does not support LE Audio (no ISO buffers)", no common
    /// configuration, a BAP step that failed or timed out).
    pub fn le_start_stream(
        &self,
        mut devices: Vec<LeDeviceId>,
        mut request: LeStreamRequest,
        silence: &dyn Fn(&StreamPlan) -> SduSet,
    ) -> Result<LeStreamStarted, String> {
        if !self.le_ready() {
            return Err("LE Audio is not running".into());
        }
        let (iso_len, iso_count) = self.le_iso_buffers();
        if iso_len == 0 || iso_count == 0 {
            // BTstack's ISO send would loop for ever without ISO buffers
            let why = "adapter does not support LE Audio (no ISO buffers)";
            tracing::error!("LE Audio: cannot stream: {why}");
            return Err(why.into());
        }
        self.le.stream_lost.store(false, Ordering::Release);
        self.le.duplex_failed.store(false, Ordering::Release);
        self.le.split_failed.store(false, Ordering::Release);
        self.le.set_members_missing.store(0, Ordering::Release);
        self.le.stream_dropped.lock().unwrap_or_else(|e| e.into_inner()).clear();
        let hooks = self.le.hooks();
        let cancelled = || self.le_cancelled();
        for h in &hooks {
            tracing::debug!("LE Audio: {}: preparing the group", h.name());
            h.prepare_group(self, &mut devices, &cancelled);
        }
        tracing::debug!(
            "LE Audio: stream request {request:?} for devices {:?} (ISO {iso_count} x {iso_len})",
            devices.iter().map(|d| d.0).collect::<Vec<_>>()
        );
        for h in &hooks {
            h.adjust_stream_request(self, &devices, &mut request);
        }
        tracing::debug!(
            "LE Audio: stream request after the modules {request:?} for devices {:?}",
            devices.iter().map(|d| d.0).collect::<Vec<_>>()
        );

        let (ids, req) = (devices.clone(), request.clone());
        let plan = match self.le_run(RUN_TIMEOUT, move |ctx| ctx.plan_for(&ids, &req)) {
            Some(Ok(plan)) => plan,
            r => {
                let why = match r {
                    Some(Err(why)) if !why.is_empty() => why,
                    Some(_) => "planning failed".to_string(),
                    None => "the Bluetooth stack did not answer".to_string(),
                };
                tracing::error!("LE Audio: cannot stream: {why}");
                return Err(why);
            }
        };

        let duplex = request.planned_duplex(&plan);
        // Two CIS to one device: would one do? (asked now, as a failed
        // start may take the link with it)
        let split = plan.splits_a_device() && !request.one_cis_per_device && {
            let (ids, req) = (devices.clone(), LeStreamRequest { one_cis_per_device: true, ..request.clone() });
            self.le_run(RUN_TIMEOUT, move |ctx| ctx.plan_for(&ids, &req))
                .and_then(Result::ok)
                .is_some_and(|one| !one.splits_a_device())
        };

        // The jitter buffer, with the silence for underruns (one SDU per CIS
        // with a sink direction)
        let queue = Arc::new(Mutex::new(SduQueue::new()));
        let sending = plan.sink_cis().count();
        // The prefill covers the SDUs the controller queues per CIS. The CIS
        // sender takes one set per interval, its lead ahead of real time,
        // however many the controller may hold: with Developer > Debug's
        // switch the prefill covers that lead instead (a MediaTek
        // controller's 12 SDUs per CIS make it 150 ms of audio, not 50)
        let depth = queue_depth(iso_count, sending).max(1);
        let ahead = if super::bap::short_prefill() { depth.min(super::iso_send::lead_sets() as u8) } else { depth };
        tracing::debug!("LE Audio: jitter buffer for {sending} CIS, {ahead} set(s) taken at once");
        {
            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
            q.set_prefill_extra(super::bap::buffer_margin());
            q.set_trim(super::bap::buffer_trim());
            q.configure(ahead, silence(&plan));
            // A vendor codec's developer replay: its frames in place of the
            // audio, one per SDU interval
            if let Some(feed) = le_audio::replay::feed_for(&plan) {
                tracing::info!("LE Audio: sending the replay's {} SDU sets in place of the audio", feed.len());
                q.set_feed(feed);
            }
        }
        // Those the plan streams to (one gone meanwhile is left out)
        devices.retain(|d| plan.cis.iter().any(|c| c.device_id == d.0));
        let status = LeStreamStatus { active: false, plan: plan.clone(), devices, summary: plan.describe() };

        // The microphone's SDUs: a lock-free ring from the BTstack thread
        let mut rx_handle = None;
        let mut rx_producer = None;
        if let Some(src) = &plan.source {
            let (producer, consumer) = rtrb::RingBuffer::new(RX_RING_SDUS);
            let stats = Arc::new(LeRxStats::default());
            let streams = plan
                .source_cis()
                .filter_map(|c| {
                    c.source_ase.map(|s| LeRxStream {
                        device_id: c.device_id,
                        cis_id: c.cis_id,
                        ase_id: s.ase_id,
                        channels: s.channels,
                        octets: s.octets,
                    })
                })
                .collect();
            rx_handle = Some(LeRxHandle {
                consumer,
                streams,
                sample_rate: src.preset.sampling_hz,
                frame_us: u32::from(src.preset.frame_us),
                preset: src.preset.name.clone(),
                stats: stats.clone(),
            });
            rx_producer = Some((producer, stats));
        } else if !plan.source_note.is_empty() {
            tracing::warn!("LE Audio: streaming without the microphone: {}", plan.source_note);
        }

        let why = Arc::new(Mutex::new(String::new()));
        let (q, st, w) = (queue.clone(), status.clone(), why.clone());
        let ok =
            self.le_wait(START_TIMEOUT, true, move |ctx, done| ctx.start_unicast(plan, q, rx_producer, st, w, done));
        if !ok {
            let why = why.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let reason = if !why.is_empty() {
                why
            } else if self.le_cancelled() {
                "cancelled".into()
            } else {
                "timeout".into()
            };
            tracing::error!("LE Audio: stream setup failed: {reason}");
            self.le.duplex_failed.store(duplex, Ordering::Release);
            self.le.split_failed.store(split, Ordering::Release);
            self.le_stop_stream();
            return Err(reason);
        }
        let status = self.le_run(RUN_TIMEOUT, |ctx| ctx.stream_status()).flatten().unwrap_or(status);
        tracing::info!("LE Audio: streaming: {}", status.summary);
        if let Some(s) = status.plan.describe_source() {
            tracing::info!("LE Audio: streaming: {s}");
        }
        Ok(LeStreamStarted { status, sink: LeSduSink::new(queue), rx: rx_handle })
    }

    /// Disable / release the ASEs, remove the CIG (devices stay connected;
    /// waits up to 8 s)
    pub fn le_stop_stream(&self) {
        if !self.le_on || !self.le.initialized.load(Ordering::Acquire) {
            return;
        }
        let started = Instant::now();
        let ok = self.le_wait(STOP_TIMEOUT, false, |ctx, done| ctx.stop_unicast(done));
        tracing::debug!(
            "LE Audio: stream stop {} after {} ms",
            if ok { "done" } else { "timed out" },
            started.elapsed().as_millis()
        );
    }

    /// Starts a broadcast (Auracast source, developer mode): advertising with
    /// the announcements and the BASE, a BIG with one BIS per channel of
    /// `le_audio::broadcast::plan(&config)`, ISO sending. Returns once audio
    /// may flow ("Auracast: broadcasting ..."); push the SDU sets into the
    /// returned sink. Nothing needs to be connected. Err: why (no ISO
    /// buffers, the adapter cannot advertise or create the BIG, timeout).
    pub fn le_start_broadcast(
        &self,
        config: le_audio::broadcast::BroadcastConfig,
        silence: &dyn Fn(&StreamPlan) -> SduSet,
    ) -> Result<LeStreamStarted, String> {
        if !self.le_ready() {
            return Err("LE Audio is not running".into());
        }
        // A user operation: the cancel of the last stop would end its wait
        // at the first poll (several BIGs take longer than that to come up)
        self.le_fresh_operation();
        let (iso_len, iso_count) = self.le_iso_buffers();
        if iso_len == 0 || iso_count == 0 {
            let why = "adapter does not support LE Audio (no ISO buffers)";
            tracing::error!("Auracast: cannot broadcast: {why}");
            return Err(why.into());
        }
        let plan = le_audio::broadcast::plan(&config);
        if usize::from(plan.max_octets()) + 4 > usize::from(iso_len) {
            let why = format!("SDUs of {} octets do not fit the adapter's ISO packets", plan.max_octets());
            tracing::error!("Auracast: cannot broadcast: {why}");
            return Err(why);
        }
        self.le.stream_lost.store(false, Ordering::Release);
        let summary = le_audio::broadcast::describe(&plan);
        let depth = queue_depth(iso_count, plan.cis.len()).max(1);
        let queue = Arc::new(Mutex::new(SduQueue::new()));
        {
            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
            q.set_prefill_extra(super::bap::buffer_margin());
            q.set_trim(super::bap::buffer_trim());
            q.configure(depth, silence(&plan));
        }
        let status =
            LeStreamStatus { active: false, plan: plan.clone(), devices: Vec::new(), summary: summary.clone() };
        let why = Arc::new(Mutex::new(String::new()));
        let (q, st, w, cfg, pl) = (queue.clone(), status, why.clone(), config.clone(), plan.clone());
        let ok = self.le_wait(START_TIMEOUT, true, move |ctx, done| ctx.start_broadcast(cfg, pl, q, st, w, done));
        if !ok {
            let why = why.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let reason = if !why.is_empty() {
                why
            } else if self.le_cancelled() {
                "cancelled".into()
            } else {
                "timeout".into()
            };
            tracing::error!("Auracast: setup failed: {reason}");
            self.le_stop_broadcast();
            return Err(reason);
        }
        let plan = self.le_run(RUN_TIMEOUT, |ctx| ctx.broadcast_plan()).flatten().unwrap_or(plan);
        let groups = le_audio::broadcast::groups(&config);
        let names: Vec<String> =
            groups.iter().map(|g| format!("\"{}\" (Broadcast ID 0x{:06X})", g.name, g.broadcast_id)).collect();
        tracing::info!(
            "Auracast: broadcasting {}, {}: {summary}",
            names.join(" + "),
            if config.code.is_some() { "encrypted" } else { "open" }
        );
        let status = LeStreamStatus { active: true, plan, devices: Vec::new(), summary };
        Ok(LeStreamStarted { status, sink: LeSduSink::new(queue), rx: None })
    }

    /// The running broadcast at another configuration of the same
    /// broadcasts and BIS (another quality or latency): the advertising and
    /// its periodic train stay, the BASE and the BIGs are replaced (a gap
    /// of about the time the BIGs take to come up). Push the SDU sets into
    /// the returned sink from then on. Err: why. Refused (no broadcast, its
    /// BIGs not sending just now, another layout, the SDUs do not fit):
    /// nothing was changed, the broadcast and its sink go on. Failed (a BIG
    /// that did not come back): the broadcast is ending, le_stop_broadcast
    /// finishes it.
    pub fn le_reconfigure_broadcast(
        &self,
        config: le_audio::broadcast::BroadcastConfig,
        silence: &dyn Fn(&StreamPlan) -> SduSet,
    ) -> Result<LeStreamStarted, LeReconfigureError> {
        use LeReconfigureError::{Failed, Refused};
        if !self.le_ready() {
            return Err(Refused("LE Audio is not running".into()));
        }
        self.le_fresh_operation();
        let (iso_len, iso_count) = self.le_iso_buffers();
        let plan = le_audio::broadcast::plan(&config);
        if usize::from(plan.max_octets()) + 4 > usize::from(iso_len) {
            let octets = plan.max_octets();
            return Err(Refused(format!("SDUs of {octets} octets do not fit the adapter's ISO packets")));
        }
        let summary = le_audio::broadcast::describe(&plan);
        let depth = queue_depth(iso_count, plan.cis.len()).max(1);
        let queue = Arc::new(Mutex::new(SduQueue::new()));
        {
            let mut q = queue.lock().unwrap_or_else(|e| e.into_inner());
            q.set_prefill_extra(super::bap::buffer_margin());
            q.set_trim(super::bap::buffer_trim());
            q.configure(depth, silence(&plan));
        }
        let status =
            LeStreamStatus { active: false, plan: plan.clone(), devices: Vec::new(), summary: summary.clone() };
        let why = Arc::new(Mutex::new(String::new()));
        // Refused before anything was changed
        let refused = Arc::new(AtomicBool::new(false));
        let (q, st, w, pl, r) = (queue.clone(), status, why.clone(), plan.clone(), refused.clone());
        let ok = self.le_wait(START_TIMEOUT, true, move |ctx, done| {
            if !ctx.reconfigure_broadcast(config, pl, q, st, w, done) {
                r.store(true, Ordering::Release);
            }
        });
        if !ok {
            let why = why.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let reason = if why.is_empty() { "timeout".to_string() } else { why };
            if refused.load(Ordering::Acquire) {
                tracing::warn!("Auracast: new configuration not taken: {reason}");
                return Err(Refused(reason));
            }
            tracing::warn!("Auracast: new configuration failed: {reason}");
            return Err(Failed(reason));
        }
        let plan = self.le_run(RUN_TIMEOUT, |ctx| ctx.broadcast_plan()).flatten().unwrap_or(plan);
        tracing::info!("Auracast: broadcasting at the new configuration: {summary}");
        let status = LeStreamStatus { active: true, plan, devices: Vec::new(), summary };
        Ok(LeStreamStarted { status, sink: LeSduSink::new(queue), rx: None })
    }

    /// Ends the broadcast: LE Terminate BIG, advertising off (waits up to
    /// 8 s)
    pub fn le_stop_broadcast(&self) {
        if !self.le_on || !self.le.initialized.load(Ordering::Acquire) {
            return;
        }
        let started = Instant::now();
        let ok = self.le_wait(STOP_TIMEOUT, false, |ctx, done| ctx.stop_broadcast(done));
        tracing::debug!(
            "Auracast: stop {} after {} ms",
            if ok { "done" } else { "timed out" },
            started.elapsed().as_millis()
        );
    }

    /// True once after a device or CIS of the running stream was lost (the
    /// session stops and sets the stream up again)
    pub fn le_stream_lost(&self) -> bool {
        self.le.stream_lost.swap(false, Ordering::AcqRel)
    }

    /// The last le_start_stream failed while setting up the sinks apart from
    /// the microphone (LeStreamRequest::duplex_sinks, e.g. the Game context
    /// next to a 16 kHz microphone): the same request with `duplex_refused`
    /// is worth another try
    pub fn le_duplex_failed(&self) -> bool {
        self.le.duplex_failed.load(Ordering::Acquire)
    }

    /// The last le_start_stream failed with a device's two channels over
    /// two CIS, and a preset fits them into one: the same request with
    /// `one_cis_per_device` is worth another try
    pub fn le_split_failed(&self) -> bool {
        self.le.split_failed.load(Ordering::Acquire)
    }

    /// Devices of the running stream that went away while the others play
    /// on (an earbud put in its case), and one that ended the stream with
    /// its ASE; cleared when a stream starts
    pub fn le_stream_dropped(&self) -> Vec<LeDeviceId> {
        self.le.stream_dropped.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Members of the last stream's coordinated sets left out (not found,
    /// or down): it plays on the others, e.g. one earbud of two
    pub fn le_set_members_missing(&self) -> u32 {
        self.le.set_members_missing.load(Ordering::Acquire)
    }

    /// How long the stream set-ups from now on look for the members of a
    /// coordinated set that are not connected: None, CSIP's own 10 s; zero,
    /// not at all (the stream goes to the members connected). Per BtHost.
    pub fn le_set_member_wait(&self, wait: Option<Duration>) {
        tracing::debug!("LE Audio: look for missing set members: {wait:?}");
        *self.le.set_member_wait.lock().unwrap_or_else(|e| e.into_inner()) = wait;
    }

    pub(crate) fn le_member_wait(&self) -> Option<Duration> {
        *self.le.set_member_wait.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// CSIP: `n` members of a set are left out of the stream being set up
    pub(crate) fn le_note_set_members_missing(&self, n: u32) {
        self.le.set_members_missing.fetch_add(n, Ordering::AcqRel);
    }

    /// The presets the last planned stream's devices allow (their PAC
    /// records): the sinks', the microphone's; empty before any
    pub fn le_supported_presets(&self) -> (Vec<String>, Vec<String>) {
        self.le.supported_presets.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Counters of the running (or last) stream
    pub fn le_stream_stats(&self) -> LeStreamStats {
        *self.le.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The devices the LE core knows
    pub fn le_devices(&self) -> Vec<LeDeviceInfo> {
        self.le_run(RUN_TIMEOUT, |ctx| ctx.device_infos()).unwrap_or_default()
    }

    /// The GATT services of a connected device, as found when it connected
    /// (every characteristic, 128-bit UUIDs too); empty when it is not
    /// connected
    pub fn le_services(&self, device: LeDeviceId) -> Vec<GattService> {
        self.le_run(RUN_TIMEOUT, move |ctx| {
            ctx.device(device).filter(|d| d.connected()).map(|d| d.services.clone()).unwrap_or_default()
        })
        .unwrap_or_default()
    }

    /// The broadcasts of the running Auracast broadcast once its BIGs are up
    /// (name, SID, Broadcast_ID, BIS); empty otherwise
    pub fn le_broadcast_groups(&self) -> Vec<le_audio::broadcast::BroadcastGroup> {
        self.le_run(RUN_TIMEOUT, |ctx| ctx.broadcast_groups()).unwrap_or_default()
    }

    /// The running broadcast's BIGs are up and sending: false before they
    /// are, while they are set up again (slow sending, another
    /// configuration) and while it stops
    pub fn le_broadcast_streaming(&self) -> bool {
        self.le_run(RUN_TIMEOUT, |ctx| ctx.broadcast_streaming()).unwrap_or(false)
    }

    /// Asks the LE link of `device` for a connection interval of `interval`
    /// (1.25 ms units, 6..=3200), no peripheral latency and a supervision
    /// timeout of `timeout` (10 ms units): a link kept beside a broadcast
    /// with few events. Sent again a little later while BTstack is busy with
    /// another command. Err: the HCI status (0x02: not connected).
    pub fn le_set_link_interval(&self, device: LeDeviceId, interval: u16, timeout: u16) -> Result<(), u8> {
        use super::core::CON_HANDLE_INVALID;
        use btstack_sys::consts::BTSTACK_ACL_BUFFERS_FULL;
        let mut status = BTSTACK_ACL_BUFFERS_FULL;
        for _ in 0..20 {
            status = self
                .le_run(RUN_TIMEOUT, move |ctx| {
                    let Some(con) = ctx.device(device).map(|d| d.acl).filter(|&c| c != CON_HANDLE_INVALID) else {
                        return 0x02;
                    };
                    ctx.stack().le_update_connection(con, interval, 0, timeout, 0)
                })
                .unwrap_or(0x0C);
            match status {
                0 => return Ok(()),
                BTSTACK_ACL_BUFFERS_FULL => std::thread::sleep(Duration::from_millis(50)),
                _ => break,
            }
        }
        tracing::debug!("LE Audio: device {}: connection update not sent (0x{status:02X})", device.0);
        Err(status)
    }

    /// The LE link of `device` is up (false also when the LE core does not
    /// answer in time)
    pub fn le_connected(&self, device: LeDeviceId) -> bool {
        self.le_run(RUN_TIMEOUT, move |ctx| ctx.device(device).is_some_and(|d| d.connected())).unwrap_or(false)
    }

    /// The connection interval of the LE link of `device` (1.25 ms units)
    pub fn le_link_interval(&self, device: LeDeviceId) -> Option<u16> {
        self.le_run(RUN_TIMEOUT, move |ctx| {
            let con = ctx.device(device)?.acl;
            ctx.stack().le_connection_interval(con)
        })
        .flatten()
    }

    /// Writes a characteristic value of a connected device (Write Request).
    /// Err: the ATT error, or [`LE_NO_ANSWER`].
    pub fn le_write(&self, device: LeDeviceId, value_handle: u16, value: Vec<u8>) -> Result<(), u8> {
        let out = Arc::new(Mutex::new(None::<u8>));
        let o = out.clone();
        self.le_wait(RUN_TIMEOUT, false, move |ctx, done| {
            let Some(con) = ctx.device(device).filter(|d| d.connected()).map(|d| d.acl) else {
                return done(false);
            };
            ctx.gatt().write(
                con,
                value_handle,
                value,
                Some(Box::new(move |_, status| {
                    *o.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
                    done(status == 0);
                })),
            );
        });
        match out.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(0) => Ok(()),
            Some(status) => Err(status),
            None => Err(LE_NO_ANSWER),
        }
    }

    /// Writes a characteristic value of a connected device without asking
    /// for an answer (Write Command). Err: BTstack's status, or
    /// [`LE_NO_ANSWER`] when the device is gone.
    pub fn le_write_command(&self, device: LeDeviceId, value_handle: u16, value: Vec<u8>) -> Result<(), u8> {
        let status = self.le_run(RUN_TIMEOUT, move |ctx| {
            let con = ctx.device(device).filter(|d| d.connected()).map(|d| d.acl)?;
            Some(ctx.stack().gatt_write_without_response(con, value_handle, &value))
        });
        match status.flatten() {
            Some(0) => Ok(()),
            Some(status) => Err(status),
            None => Err(LE_NO_ANSWER),
        }
    }

    /// Turns on notifications of a characteristic of a connected device
    /// (one of [`BtHost::le_services`]): each value comes on the receiver,
    /// until the link goes. Err: the ATT error, [`LE_NO_ANSWER`], or 0x0A
    /// when the device has no such characteristic.
    pub fn le_watch(&self, device: LeDeviceId, value_handle: u16) -> Result<mpsc::Receiver<Vec<u8>>, u8> {
        let (tx, rx) = mpsc::channel();
        let out = Arc::new(Mutex::new(None::<u8>));
        let o = out.clone();
        self.le_wait(RUN_TIMEOUT, false, move |ctx, done| {
            let Some((con, chr)) = ctx.device(device).filter(|d| d.connected()).and_then(|d| {
                let chr = d.services.iter().flat_map(|s| s.chars.iter()).find(|c| c.value_handle == value_handle)?;
                Some((d.acl, chr.clone()))
            }) else {
                *o.lock().unwrap_or_else(|e| e.into_inner()) = Some(0x0A);
                return done(false);
            };
            ctx.gatt().listen(
                con,
                value_handle,
                Box::new(move |_, value| {
                    let _ = tx.send(value.to_vec());
                }),
            );
            let o = o.clone();
            ctx.gatt().subscribe(
                con,
                &chr,
                false,
                Some(Box::new(move |_, status| {
                    *o.lock().unwrap_or_else(|e| e.into_inner()) = Some(status);
                    done(status == 0);
                })),
            );
        });
        match out.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(0) => Ok(rx),
            Some(status) => Err(status),
            None => Err(LE_NO_ANSWER),
        }
    }

    /// Reads a characteristic value of a connected device (a long one
    /// whole). Err: the ATT error, or [`LE_NO_ANSWER`] when the device is
    /// gone or did not answer.
    pub fn le_read(&self, device: LeDeviceId, value_handle: u16) -> Result<Vec<u8>, u8> {
        let out = Arc::new(Mutex::new(None::<(u8, Vec<u8>)>));
        let o = out.clone();
        self.le_wait(RUN_TIMEOUT, false, move |ctx, done| {
            let Some(con) = ctx.device(device).filter(|d| d.connected()).map(|d| d.acl) else {
                return done(false);
            };
            ctx.gatt().read(
                con,
                value_handle,
                Box::new(move |_, status, value| {
                    *o.lock().unwrap_or_else(|e| e.into_inner()) = Some((status, value.to_vec()));
                    done(status == 0);
                }),
            );
        });
        match out.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some((0, value)) => Ok(value),
            Some((status, _)) => Err(status),
            None => Err(LE_NO_ANSWER),
        }
    }

    /// The coordinated sets the CSIP module knows: (the set's
    /// `LeScanResult::set_id`, the identity addresses of its bonded and
    /// connected members). Empty without LE Audio.
    pub fn le_known_sets(&self) -> Vec<(u32, Vec<[u8; 6]>)> {
        self.le_run(RUN_TIMEOUT, super::modules::csip::known_sets).unwrap_or_default()
    }

    /// Headset volume through the modules (VCP), 0-127, None while unknown;
    /// any thread
    pub fn le_remote_volume(&self) -> Option<u8> {
        self.le.hooks().iter().find_map(|h| h.remote_volume())
    }

    /// Sets the headset volume (0-127) through the modules (VCP); false if
    /// no module handles it. Any thread.
    pub fn le_request_volume(&self, level: u8) -> bool {
        let handled = self.le.hooks().iter().any(|h| h.request_volume(level));
        tracing::debug!("LE Audio: volume request {level}: handled {handled}");
        handled
    }

    /// "Low latency (GMAP)": read when a stream is set up. Off by default;
    /// per BtHost (set it after each start).
    pub fn le_set_low_latency(&self, on: bool) {
        tracing::debug!("LE Audio: low latency (GMAP) {on}");
        self.le.low_latency.store(on, Ordering::Release);
    }

    pub fn le_low_latency(&self) -> bool {
        self.le.low_latency.load(Ordering::Acquire)
    }

    // ---- for the modules' worker hooks (v1 Core::run / call / post) ----

    /// Runs `f` on the BTstack thread and waits for its result; None if
    /// the run loop did not take it within `timeout` (it may still run
    /// later: capture owned data only)
    pub(crate) fn le_run<R: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&mut LeCtx<'_>) -> R + Send + 'static,
    ) -> Option<R> {
        if !self.le_core_on {
            return None;
        }
        self.call(timeout, move |app, stack| app.le.as_mut().filter(|le| le.initialized()).map(|le| le.run(stack, f)))
            .flatten()
    }

    /// Runs `f` on the BTstack thread; it calls `done(ok)` when finished,
    /// maybe later from a GATT / timer callback. Waits up to `timeout` or
    /// until cancelled; false on timeout / cancel / done(false).
    pub(crate) fn le_call(&self, timeout: Duration, f: impl FnOnce(&mut LeCtx<'_>, LeDone) + Send + 'static) -> bool {
        self.le_wait(timeout, true, f)
    }

    /// le_call with or without the cancel (teardown waits are not
    /// cancellable)
    fn le_wait(
        &self,
        timeout: Duration,
        cancellable: bool,
        f: impl FnOnce(&mut LeCtx<'_>, LeDone) + Send + 'static,
    ) -> bool {
        self.le_wait_link(timeout, cancellable, f, None)
    }

    /// [`BtHost::le_wait`] that ends early, noting it, when `link`'s check
    /// is false after its time
    fn le_wait_link(
        &self,
        timeout: Duration,
        cancellable: bool,
        f: impl FnOnce(&mut LeCtx<'_>, LeDone) + Send + 'static,
        mut link: Option<(Duration, &dyn Fn() -> bool, &mut bool)>,
    ) -> bool {
        if !self.le_core_on {
            return false;
        }
        let start = Instant::now();
        let signal = Arc::new(Signal::default());
        let s = signal.clone();
        let done: LeDone = Box::new(move |ok| s.set(ok));
        self.post(move |app, stack| match app.le.as_mut().filter(|le| le.initialized()) {
            Some(le) => le.run(stack, move |ctx| f(ctx, done)),
            None => done(false),
        });
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Some(ok) = signal.wait(left.min(POLL)) {
                return ok;
            }
            if cancellable && self.le_cancelled() {
                tracing::debug!("LE Audio: wait cancelled");
                return false;
            }
            if let Some((_, up, none)) = link.take_if(|(after, ..)| *after < timeout && start.elapsed() >= *after)
                && !up()
            {
                tracing::debug!("LE Audio: no link within {} ms", start.elapsed().as_millis());
                *none = true;
                return false;
            }
            if Instant::now() >= deadline {
                tracing::debug!("LE Audio: no completion within {} ms", timeout.as_millis());
                return false;
            }
        }
    }

    /// A user stop is pending
    /// The LE operation in progress is being cancelled (stop, a new
    /// connect)
    pub fn le_cancelled(&self) -> bool {
        self.shared.lock().cancel
    }

    /// A fresh user-initiated operation: a cancel left by an earlier stop
    /// would end it at once
    fn le_fresh_operation(&self) {
        self.shared.update(|s| s.cancel = false);
    }
}
