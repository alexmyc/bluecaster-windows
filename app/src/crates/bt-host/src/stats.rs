//! Link statistics: cumulative counters written by the audio threads and the
//! BTstack thread without locks, read a few times a second by core (which
//! works with deltas, so nothing is ever reset).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

/// 64-byte cache-line padding wrapper (`#[repr(align(64))]`) eliminating false
/// sharing between WASAPI capture, encode, and BTstack/HCI threads.
#[repr(align(64))]
#[derive(Debug, Default)]
pub struct CachePadded<T>(pub T);

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Sentinel stored in [`LinkStats::rssi_atomic`] when RSSI has not been read yet.
pub const RSSI_UNKNOWN: i32 = i32::MIN;

/// Capacity of the media send queue, in packets (as v1)
pub const MEDIA_QUEUE_PACKETS: usize = 64;
/// Longest a media packet waits in the send queue: what the 64 packets hold
/// at LDAC's 187 packets a second, so a stall the headphones' own buffer
/// rides out stays one. Audio older than this comes too late to play.
/// Developer mode may set another ([`LinkStats::queue_max_wait_ms`]).
pub const MEDIA_QUEUE_MAX_WAIT: Duration = Duration::from_millis(350);

/// How long the controller keeps trying to deliver an A2DP media packet
/// before it drops it (btstack-sys `Stack::enable_media_flush`). Set to 200 ms
/// (a drop-only ceiling — steady-state queue stays at 2-6 packets / 10-30 ms
/// with zero added latency) so brief BLE HID / Multipoint coexistence bursts on
/// single-radio adapters (Intel AX200 + MX Master 3) never trigger premature
/// controller flushes while still preventing multi-hundred-ms delay buildup.
pub const MEDIA_FLUSH_MS: u16 = 200;

/// [`MEDIA_FLUSH_MS`], or the environment variable BLUECASTER_MEDIA_FLUSH_MS
/// (ms, up to 1279; 0 turns media flush off), read once
pub fn media_flush_ms() -> u16 {
    static MS: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
    *MS.get_or_init(|| {
        std::env::var("BLUECASTER_MEDIA_FLUSH_MS")
            .ok()
            .and_then(|v| v.trim().parse::<u16>().ok())
            .map_or(MEDIA_FLUSH_MS, |ms| ms.min(1279))
    })
}

#[derive(Debug)]
pub struct LinkStats {
    // ---- Cache-line group 1: BTstack / HCI TX consumer thread writes ----
    /// Media packets handed to L2CAP and their L2CAP payload bytes (RTP
    /// header, media payload header and codec data)
    pub packets_sent: CachePadded<AtomicU64>,
    pub bytes_sent: AtomicU64,
    /// Packets lost before the radio: waited too long in the send queue or
    /// found it full / L2CAP refused
    pub queue_drops: AtomicU64,
    /// Media packets the controller dropped undelivered after the flush
    /// timeout ([`media_flush_ms`]); counted in packets_sent too (BTstack
    /// thread, about once a second)
    pub controller_flushes: AtomicU64,
    pub send_errors: AtomicU64,
    // ---- Cache-line group 2: WASAPI capture producer thread writes ----
    /// PCM frames captured from Windows (real audio, not silence fill), and
    /// those dropped because the encoder fell behind
    pub capture_frames: CachePadded<AtomicU64>,
    pub capture_dropped_frames: AtomicU64,
    /// Gaps Windows reported in the captured audio (its own glitches, not
    /// ours), and the frames lost in them where the capture could tell
    pub capture_discontinuities: AtomicU64,
    pub capture_lost_frames: AtomicU64,
    /// Silence frames inserted while nothing played
    pub silence_frames: AtomicU64,
    // ---- Cache-line group 3: Encode thread writes ----
    /// Monotonic counter of captured PCM frames whose audio round contained
    /// actual non-silent energy (> -66 dBFS). Used to detect external playback
    /// resumption even for non-SMTC players (e.g. WASAPI Exclusive Mode) without
    /// false triggers from zero-padded silent buffers.
    pub audible_frames: CachePadded<AtomicU64>,
    /// Instantaneous send queue fill (packets)
    pub queue_depth: AtomicU32,
    /// How long the oldest packet in the send queue has waited (ms)
    pub queue_wait_ms: AtomicU32,
    /// Longest a packet may wait in the send queue (ms; 0 =
    /// [`MEDIA_QUEUE_MAX_WAIT`]): core sets it when a stream starts
    pub queue_max_wait_ms: AtomicU32,
    /// True when developer mode explicitly fixed `queue_max_wait_ms`, bypassing
    /// sink-delay bounding (`effective_queue_max_wait`).
    pub queue_max_wait_fixed: AtomicBool,
    /// Audio the encode thread holds back unencoded while the send queue is
    /// backed up (ms; developer mode's encode at send time, 0 otherwise).
    /// It waits for the radio as much as queue_wait_ms does.
    pub held_ms: AtomicU32,
    /// The playout delay the sink last reported (AVDTP Delay Report), in
    /// 100 us units plus one; 0 = none reported for this stream
    pub sink_delay: AtomicU32,
    /// The counters above when the current stream started; stream_starts
    /// changes with every stream (written after them)
    pub start_packets: AtomicU64,
    pub start_bytes: AtomicU64,
    pub start_dropped: AtomicU64,
    pub start_capture_frames: AtomicU64,
    pub start_capture_dropped: AtomicU64,
    pub start_capture_discontinuities: AtomicU64,
    pub start_capture_lost: AtomicU64,
    pub stream_starts: AtomicU32,
    /// Radio readings of the link (BTstack thread, every few seconds)
    pub radio: Mutex<LinkRadio>,
    /// Longest waits along the stream path (core's stream health log)
    pub timing: StreamTiming,
    /// What the encoder runs at now, as the encode thread last saw it under
    /// ABR ([`LiveCodec::pack`]; 0 without ABR or an encode thread)
    pub live_codec: AtomicU64,
    // ---- Cache-line group 4: Closed-loop HCI ACL flow-control & RF link telemetry ----
    /// ACL packets of the A2DP link the controller holds: handed to it and
    /// not yet reported sent by Number Of Completed Packets. Audio waits
    /// there after the send queue, unseen by queue_ms (BTstack thread).
    pub controller_backlog: CachePadded<AtomicU32>,
    /// Last measured per-ACL round-trip completion latency from host submission
    /// to `HCI_Number_Of_Completed_Packets` (µs; 0 = none measured yet).
    pub acl_rtt_us: AtomicU32,
    /// Exponentially weighted moving average of ACL completion RTT (µs; alpha = 1/8).
    pub acl_rtt_ewma_us: AtomicU32,
    /// Peak ACL completion RTT (µs) since last `take()`.
    pub acl_rtt_peak_us: MaxGauge,
    /// Lock-free snapshot of last `HCI_Read_RSSI` reading (`RSSI_UNKNOWN` if unavailable).
    pub rssi_atomic: AtomicI32,
    /// Lock-free snapshot of last `HCI_Get_Link_Quality` reading (0 = unknown, 1..=256 = lq + 1).
    pub link_quality_atomic: AtomicU32,
    /// The link carries less than it did before a voice link: the encoder
    /// lowers its bit rate while set (crate::esco_watch, #86; BTstack
    /// thread writes, the encode thread reads)
    pub slow_link: AtomicBool,
    /// Monotonic counter incremented on every decoded BLE/Classic HID input
    /// report (mouse movement, click, scroll, or keypress) so the encode thread
    /// can preemptively cap LDAC 990 -> 660 kbps on 2-DH5 sinks within <10 ms
    /// before Intel AX200's 4 ACL buffers saturate.
    pub hid_activity_events: CachePadded<AtomicU64>,
    /// Set by core while streaming LDAC with ABR to a 2-DH5-capped sink
    /// (`edr_3m == false`, e.g. Technics EAH-AZ80) alongside BLE HID coexistence.
    pub coex_2dh5_hid: AtomicBool,
    /// The largest controller_backlog since the link sampler last took it
    pub controller_backlog_peak: MaxGauge,
    /// The largest controller_backlog since the stream started
    pub controller_backlog_stream_max: AtomicU32,
    /// ACL packets the media packets took: one larger than the controller's
    /// ACL buffer goes out in several. With packets_sent, what one ACL
    /// packet of backlog holds in time.
    pub acl_packets_sent: AtomicU64,
    /// acl_packets_sent when the current stream started
    pub start_acl_packets: AtomicU64,
    /// The A2DP link: the remote device's chip, role and mode, readings
    /// polled with RSSI (BTstack thread)
    pub link: Mutex<LinkDetails>,
    /// How long the encoder takes (encode thread, A2DP or LE Audio)
    pub encode: EncodeTiming,
    /// The headset microphone's call link, the way back: SCO payloads
    /// received, those the controller flagged as damaged, and the codec
    /// frames concealed. The way out counts as media (packets_sent,
    /// bytes_sent; the uplink capture as capture_*), A2DP being suspended.
    pub voice_rx_packets: AtomicU64,
    pub voice_rx_bad: AtomicU64,
    pub voice_rx_concealed: AtomicU64,
}

impl Default for LinkStats {
    fn default() -> Self {
        Self {
            packets_sent: CachePadded(AtomicU64::new(0)),
            bytes_sent: AtomicU64::new(0),
            queue_drops: AtomicU64::new(0),
            controller_flushes: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
            capture_frames: CachePadded(AtomicU64::new(0)),
            capture_dropped_frames: AtomicU64::new(0),
            capture_discontinuities: AtomicU64::new(0),
            capture_lost_frames: AtomicU64::new(0),
            silence_frames: AtomicU64::new(0),
            audible_frames: CachePadded(AtomicU64::new(0)),
            queue_depth: AtomicU32::new(0),
            queue_wait_ms: AtomicU32::new(0),
            queue_max_wait_ms: AtomicU32::new(0),
            queue_max_wait_fixed: AtomicBool::new(false),
            held_ms: AtomicU32::new(0),
            sink_delay: AtomicU32::new(0),
            start_packets: AtomicU64::new(0),
            start_bytes: AtomicU64::new(0),
            start_dropped: AtomicU64::new(0),
            start_capture_frames: AtomicU64::new(0),
            start_capture_dropped: AtomicU64::new(0),
            start_capture_discontinuities: AtomicU64::new(0),
            start_capture_lost: AtomicU64::new(0),
            stream_starts: AtomicU32::new(0),
            radio: Mutex::new(LinkRadio::default()),
            timing: StreamTiming::default(),
            live_codec: AtomicU64::new(0),
            controller_backlog: CachePadded(AtomicU32::new(0)),
            acl_rtt_us: AtomicU32::new(0),
            acl_rtt_ewma_us: AtomicU32::new(0),
            acl_rtt_peak_us: MaxGauge::default(),
            rssi_atomic: AtomicI32::new(RSSI_UNKNOWN),
            link_quality_atomic: AtomicU32::new(0),
            slow_link: AtomicBool::new(false),
            hid_activity_events: CachePadded(AtomicU64::new(0)),
            coex_2dh5_hid: AtomicBool::new(false),
            controller_backlog_peak: MaxGauge::default(),
            controller_backlog_stream_max: AtomicU32::new(0),
            acl_packets_sent: AtomicU64::new(0),
            start_acl_packets: AtomicU64::new(0),
            link: Mutex::new(LinkDetails::default()),
            encode: EncodeTiming::default(),
            voice_rx_packets: AtomicU64::new(0),
            voice_rx_bad: AtomicU64::new(0),
            voice_rx_concealed: AtomicU64::new(0),
        }
    }
}

/// The encoder's own time: what one encoder call takes against the audio
/// it encodes. Cumulative; the link sampler takes differences.
#[derive(Debug, Default)]
pub struct EncodeTiming {
    /// Time spent in encoder calls (ns)
    pub busy_ns: AtomicU64,
    /// Audio those calls encoded (ns of playback)
    pub audio_ns: AtomicU64,
    /// Encoder calls (codec frames, or LE Audio SDU sets)
    pub calls: AtomicU64,
    /// The longest call since the link sampler last took it (ns)
    pub peak_ns: MaxGauge,
}

/// Totals of [`EncodeTiming`] at one moment
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncodeTotals {
    pub busy_ns: u64,
    pub audio_ns: u64,
    pub calls: u64,
}

impl EncodeTiming {
    /// Adds what the encode thread measured since it last reported:
    /// `calls` encoder calls that took `busy_ns` for `audio_ns` of audio,
    /// the longest `peak_ns`
    pub fn add(&self, calls: u64, busy_ns: u64, audio_ns: u64, peak_ns: u64) {
        if calls == 0 {
            return;
        }
        self.busy_ns.fetch_add(busy_ns, Ordering::Relaxed);
        self.audio_ns.fetch_add(audio_ns, Ordering::Relaxed);
        self.peak_ns.record(peak_ns);
        // Last: a reader that sees the calls sees their time
        self.calls.fetch_add(calls, Ordering::Release);
    }

    pub fn totals(&self) -> EncodeTotals {
        let calls = self.calls.load(Ordering::Acquire);
        EncodeTotals {
            busy_ns: self.busy_ns.load(Ordering::Relaxed),
            audio_ns: self.audio_ns.load(Ordering::Relaxed),
            calls,
        }
    }
}

/// What an ABR encoder runs at now: published by the encode thread, put
/// into the stream info by core while it changes
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LiveCodec {
    pub bitrate_kbps: u32,
    /// SBC / SBC XQ: the bitpool of the frames encoded now (0 = not SBC)
    pub bitpool: u8,
    /// Bytes of the codec frames encoded now, when they all have the same
    /// length (0 = not)
    pub frame_bytes: u16,
}

impl LiveCodec {
    /// One word, so that a reader never sees half an update; 0 = nothing
    /// (a bit rate of 0 is not reported)
    pub fn pack(self) -> u64 {
        u64::from(self.bitrate_kbps.min(0xFF_FFFF)) << 24 | u64::from(self.bitpool) << 16 | u64::from(self.frame_bytes)
    }

    pub fn unpack(v: u64) -> Option<LiveCodec> {
        let c =
            LiveCodec { bitrate_kbps: (v >> 24) as u32 & 0xFF_FFFF, bitpool: (v >> 16) as u8, frame_bytes: v as u16 };
        (c.bitrate_kbps > 0).then_some(c)
    }
}

/// The largest value recorded since the last [`MaxGauge::take`]
#[derive(Debug, Default)]
pub struct MaxGauge(AtomicU64);

impl MaxGauge {
    pub fn record(&self, value: u64) {
        self.0.fetch_max(value, Ordering::Relaxed);
    }

    pub fn record_duration(&self, d: std::time::Duration) {
        self.record(d.as_micros() as u64);
    }

    /// The maximum since the last take; starts over at 0
    pub fn take(&self) -> u64 {
        self.0.swap(0, Ordering::Relaxed)
    }
}

/// Longest waits along the stream path, in microseconds (queue depth in
/// packets), each since core last took it (issue #84: streams after the
/// first stuttered and the log said nothing). Written by the encode and
/// BTstack threads while a stream runs.
#[derive(Debug, Default)]
pub struct StreamTiming {
    /// Encode thread: between two rounds that had audio to encode
    pub encode_gap_us: MaxGauge,
    /// Send queue fill the encode thread left
    pub queue_depth_max: MaxGauge,
    /// BTstack thread: between two media packets handed to L2CAP
    pub send_gap_us: MaxGauge,
    /// From asking BTstack to send a media packet until it may (the
    /// controller's ACL buffers are full meanwhile)
    pub can_send_wait_us: MaxGauge,
    /// Between two Number Of Completed Packets events while streaming: the
    /// controller got nothing through the air meanwhile
    pub completed_gap_us: MaxGauge,
    /// Number Of Completed Packets events while streaming
    pub completed_events: AtomicU64,
    /// The largest controller backlog (ACL packets)
    pub controller_backlog_max: MaxGauge,
}

impl LinkStats {
    /// Media packets that never reached the headphones: dropped in the send
    /// queue, refused by L2CAP or dropped by the controller after the flush
    /// timeout
    pub fn dropped(&self) -> u64 {
        let r = Ordering::Relaxed;
        self.queue_drops.load(r) + self.send_errors.load(r) + self.controller_flushes.load(r)
    }

    pub(crate) fn mark_stream_start(&self) {
        let r = Ordering::Relaxed;
        self.start_packets.store(self.packets_sent.load(r), r);
        self.start_bytes.store(self.bytes_sent.load(r), r);
        self.start_dropped.store(self.dropped(), r);
        self.start_capture_frames.store(self.capture_frames.load(r), r);
        self.start_capture_dropped.store(self.capture_dropped_frames.load(r), r);
        self.start_acl_packets.store(self.acl_packets_sent.load(r), r);
        self.controller_backlog_stream_max.store(self.controller_backlog.load(r), r);
        self.start_capture_discontinuities.store(self.capture_discontinuities.load(r), r);
        self.start_capture_lost.store(self.capture_lost_frames.load(r), r);
        self.stream_starts.fetch_add(1, Ordering::Release);
    }

    /// Longest a packet may wait in the send queue (raw configured base limit)
    pub fn queue_max_wait(&self) -> Duration {
        match self.queue_max_wait_ms.load(Ordering::Relaxed) {
            0 => MEDIA_QUEUE_MAX_WAIT,
            ms => Duration::from_millis(u64::from(ms)),
        }
    }

    /// Sink-delay-aware send-queue ceiling: clamps the base limit below the
    /// sink's reported AVDTP Delay Report (minus controller in-flight margin)
    /// unless developer mode explicitly fixed `queue_max_wait_ms`.
    pub fn effective_queue_max_wait(&self) -> Duration {
        let base = self.queue_max_wait();
        if self.queue_max_wait_fixed.load(Ordering::Relaxed) {
            return base;
        }
        crate::media::sink_bounded_wait(base, self.sink_delay())
    }

    /// The playout delay the sink reported for this stream (None: no
    /// report; the sink does not support Delay Reporting, or not yet)
    pub fn sink_delay(&self) -> Option<Duration> {
        match self.sink_delay.load(Ordering::Relaxed) {
            0 => None,
            v => Some(Duration::from_micros(u64::from(v - 1) * 100)),
        }
    }

    pub fn set_sink_delay(&self, delay_100us: Option<u16>) {
        self.sink_delay.store(delay_100us.map_or(0, |d| u32::from(d) + 1), Ordering::Relaxed);
    }

    pub fn radio(&self) -> LinkRadio {
        self.radio.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// What an ABR encoder runs at now (None without ABR)
    pub fn live_codec(&self) -> Option<LiveCodec> {
        LiveCodec::unpack(self.live_codec.load(Ordering::Acquire))
    }

    /// The encode thread: what its ABR encoder runs at now (None: nothing
    /// to report, e.g. the thread ended)
    pub fn set_live_codec(&self, c: Option<LiveCodec>) {
        self.live_codec.store(c.map_or(0, LiveCodec::pack), Ordering::Release);
    }

    pub(crate) fn with_radio(&self, f: impl FnOnce(&mut LinkRadio)) {
        let mut r = self.radio.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut r);
        self.rssi_atomic.store(r.rssi.map_or(RSSI_UNKNOWN, i32::from), Ordering::Relaxed);
    }

    pub fn link(&self) -> LinkDetails {
        self.link.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The A2DP link's piconet clock reading ([`LinkDetails::piconet_clock`])
    /// alone: the encode thread asks every second
    pub fn piconet_clock(&self) -> Option<(u32, std::time::Instant)> {
        self.link.lock().unwrap_or_else(|e| e.into_inner()).piconet_clock
    }

    pub(crate) fn set_link(&self, d: LinkDetails) {
        self.link_quality_atomic.store(d.link_quality.map_or(0, |q| u32::from(q) + 1), Ordering::Relaxed);
        *self.link.lock().unwrap_or_else(|e| e.into_inner()) = d;
    }

    /// The BTstack thread: the controller holds `n` ACL packets of the A2DP
    /// link now
    pub(crate) fn record_controller_backlog(&self, n: u32) {
        self.controller_backlog.store(n, Ordering::Relaxed);
        self.controller_backlog_peak.record(n.into());
        self.timing.controller_backlog_max.record(n.into());
        self.controller_backlog_stream_max.fetch_max(n, Ordering::Relaxed);
    }

    /// Records a measured ACL round-trip completion latency (µs) from host
    /// submission to `HCI_Number_Of_Completed_Packets` and updates the
    /// lock-free EWMA (alpha = 1/8) and peak gauge.
    pub fn record_acl_rtt_us(&self, rtt_us: u32) {
        self.acl_rtt_us.store(rtt_us, Ordering::Relaxed);
        self.acl_rtt_peak_us.record(u64::from(rtt_us));
        let prev = self.acl_rtt_ewma_us.load(Ordering::Relaxed);
        let next = if prev == 0 { rtt_us } else { ((u64::from(prev) * 7 + u64::from(rtt_us)) / 8) as u32 };
        self.acl_rtt_ewma_us.store(next, Ordering::Relaxed);
    }

    /// Lock-free RF telemetry snapshot (`rtt_us`, `acl_backlog`, `rssi`, `link_quality`)
    /// readable from the tray UI and encode thread without locking any mutex.
    pub fn rf_telemetry_snapshot(&self) -> (u32, u32, Option<i8>, Option<u8>) {
        let rtt = self.acl_rtt_ewma_us.load(Ordering::Relaxed);
        let backlog = self.controller_backlog.load(Ordering::Relaxed);
        let rssi_raw = self.rssi_atomic.load(Ordering::Relaxed);
        let rssi = (rssi_raw != RSSI_UNKNOWN).then_some(rssi_raw as i8);
        let lq_raw = self.link_quality_atomic.load(Ordering::Relaxed);
        let lq = (lq_raw > 0).then(|| (lq_raw - 1) as u8);
        (rtt, backlog, rssi, lq)
    }

    /// True when closed-loop ACL flow-control RTT or controller buffer watermark
    /// indicates transient 2.4 GHz RF congestion (triggers dynamic packet coalescing).
    pub fn rf_congested(&self) -> bool {
        self.acl_rtt_ewma_us.load(Ordering::Relaxed) >= 25_000 || self.controller_backlog.load(Ordering::Relaxed) >= 3
    }
}

/// Radio state of the current link
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkRadio {
    /// BR/EDR RSSI: relative to the golden receive range, not dBm
    pub rssi: Option<i8>,
    /// Channels the host classification leaves usable (None = none passed)
    pub afh_usable: Option<u32>,
    /// Wi-Fi channels passed as bad, "6, 11"
    pub afh_avoided: String,
    /// Channels the link hops over (Read AFH Channel Map)
    pub afh_in_use: Option<u32>,
    /// Which channels those are: bit n = channel n (all set while AFH is
    /// off)
    pub afh_map: Option<[u8; 10]>,
}

/// Details of the A2DP link. None: not known yet, or the controller does
/// not answer that command (the reading is then skipped for the session).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LinkDetails {
    /// The piconet clock in µs (Read Clock) and when it was read: a
    /// source-timed aptX Adaptive stream's time base
    pub piconet_clock: Option<(u32, std::time::Instant)>,
    /// The controller does not have Read Clock (or left it unanswered):
    /// there will be no [`LinkDetails::piconet_clock`]
    pub piconet_clock_unavailable: bool,
    /// The remote device's controller (Read Remote Version Information)
    pub remote_version: Option<RemoteVersion>,
    /// What the remote device's controller supports (LMP features page 0,
    /// read by BTstack itself)
    pub remote_features: Option<RemoteFeatures>,
    /// true: this adapter is central (BTstack's role, then Role Change)
    pub central: Option<bool>,
    /// Role changes since the stream started
    pub role_changes: u32,
    pub mode: Option<LinkMode>,
    /// Sniff interval in slots (0.625 ms) while in sniff mode
    pub sniff_interval_slots: Option<u16>,
    /// Times the link went into sniff mode since the stream started
    pub sniff_entries: u32,
    /// Encryption key size in bytes (what BTstack read for the link)
    pub encryption_key_size: Option<u8>,
    /// Link supervision timeout in slots: the link counts as lost after
    /// this long without a packet from the device
    pub supervision_timeout_slots: Option<u16>,
    /// Failed Contact Counter as last read: packets the controller gave up
    /// on in a row (flush timeout), reset when one gets through
    pub failed_contacts: Option<u16>,
    /// Rises of the counter since the stream started
    pub failed_contacts_stream: u64,
    /// Rises per second between the last two readings
    pub failed_contacts_per_second: Option<f64>,
    /// Link Quality, 0..255: chip specific, higher is better
    pub link_quality: Option<u8>,
}

/// Read Remote Version Information Complete
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteVersion {
    /// LMP version: the Bluetooth core version (12 = 5.3)
    pub lmp_version: u8,
    /// Bluetooth SIG company identifier of the chip's maker
    pub company_id: u16,
    pub lmp_subversion: u16,
}

/// LMP features page 0 of the remote device
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteFeatures(pub [u8; 8]);

impl RemoteFeatures {
    fn bit(&self, n: usize) -> bool {
        self.0[n / 8] & (1 << (n % 8)) != 0
    }

    pub fn three_slot(&self) -> bool {
        self.bit(0)
    }

    pub fn five_slot(&self) -> bool {
        self.bit(1)
    }

    pub fn edr_2m(&self) -> bool {
        self.bit(25)
    }

    pub fn edr_3m(&self) -> bool {
        self.bit(26)
    }

    pub fn edr_three_slot(&self) -> bool {
        self.bit(39)
    }

    pub fn edr_five_slot(&self) -> bool {
        self.bit(40)
    }
}

/// HCI Mode Change: the link's mode
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkMode {
    Active,
    Hold,
    Sniff,
    Park,
}

impl LinkMode {
    pub fn from_hci(mode: u8) -> Option<LinkMode> {
        Some(match mode {
            0 => LinkMode::Active,
            1 => LinkMode::Hold,
            2 => LinkMode::Sniff,
            3 => LinkMode::Park,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_codec_round_trip() {
        let s = LinkStats::default();
        assert_eq!(s.live_codec(), None);
        let c = LiveCodec { bitrate_kbps: 328, bitpool: 41, frame_bytes: 95 };
        s.set_live_codec(Some(c));
        assert_eq!(s.live_codec(), Some(c));
        let big = LiveCodec { bitrate_kbps: 1000, bitpool: 255, frame_bytes: u16::MAX };
        assert_eq!(LiveCodec::unpack(big.pack()), Some(big));
        // No bit rate is nothing
        assert_eq!(LiveCodec::unpack(LiveCodec { bitpool: 5, ..Default::default() }.pack()), None);
        s.set_live_codec(None);
        assert_eq!(s.live_codec(), None);
    }

    #[test]
    fn remote_feature_bits() {
        // 3-slot, 5-slot; EDR 2 and 3 Mbps; 3-slot EDR; 5-slot EDR
        let f = RemoteFeatures([0x03, 0, 0, 0x06, 0x80, 0x01, 0, 0]);
        assert!(f.three_slot() && f.five_slot() && f.edr_2m() && f.edr_3m());
        assert!(f.edr_three_slot() && f.edr_five_slot());
        let none = RemoteFeatures([0; 8]);
        assert!(!none.five_slot() && !none.edr_2m() && !none.edr_five_slot());
    }

    #[test]
    fn controller_backlog_peaks() {
        let s = LinkStats::default();
        s.record_controller_backlog(5);
        s.record_controller_backlog(2);
        assert_eq!(s.controller_backlog.load(Ordering::Relaxed), 2);
        assert_eq!(s.controller_backlog_peak.take(), 5);
        assert_eq!(s.controller_backlog_peak.take(), 0);
        assert_eq!(s.timing.controller_backlog_max.take(), 5);
        // A new stream starts its peak from what the controller holds now
        s.mark_stream_start();
        assert_eq!(s.controller_backlog_stream_max.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn encode_timing_adds_up_and_takes_the_peak() {
        let t = EncodeTiming::default();
        t.add(0, 999, 999, 999);
        assert_eq!(t.totals(), EncodeTotals::default());
        t.add(10, 50_000, 2_900_000, 9_000);
        t.add(5, 20_000, 1_450_000, 7_000);
        assert_eq!(t.totals(), EncodeTotals { busy_ns: 70_000, audio_ns: 4_350_000, calls: 15 });
        assert_eq!(t.peak_ns.take(), 9_000);
        assert_eq!(t.peak_ns.take(), 0);
    }

    #[test]
    fn cache_line_isolation_and_closed_loop_rf_telemetry() {
        assert_eq!(std::mem::align_of::<CachePadded<AtomicU64>>(), 64);
        assert_eq!(std::mem::align_of::<CachePadded<AtomicU32>>(), 64);
        let s = LinkStats::default();
        let p_sent = std::ptr::from_ref(&s.packets_sent) as usize;
        let p_cap = std::ptr::from_ref(&s.capture_frames) as usize;
        let p_aud = std::ptr::from_ref(&s.audible_frames) as usize;
        let p_ctrl = std::ptr::from_ref(&s.controller_backlog) as usize;
        assert!(p_cap.abs_diff(p_sent) >= 64, "capture and HCI counters must not share a cache line");
        assert!(p_aud.abs_diff(p_cap) >= 64, "encode and capture counters must not share a cache line");
        assert!(p_ctrl.abs_diff(p_aud) >= 64, "controller and encode counters must not share a cache line");

        // Closed-loop ACL RTT EWMA, peak gauge, RSSI/LQ lock-free snapshot, and congestion signal
        assert_eq!(s.rf_telemetry_snapshot(), (0, 0, None, None));
        assert!(!s.rf_congested());

        s.record_acl_rtt_us(4_000);
        s.record_acl_rtt_us(8_000);
        s.with_radio(|r| r.rssi = Some(-3));
        s.set_link(LinkDetails { link_quality: Some(254), ..Default::default() });
        let (rtt, backlog, rssi, lq) = s.rf_telemetry_snapshot();
        assert_eq!(rtt, 4_500);
        assert_eq!(backlog, 0);
        assert_eq!(rssi, Some(-3));
        assert_eq!(lq, Some(254));
        assert_eq!(s.acl_rtt_peak_us.take(), 8_000);

        // High controller backlog (>= 3) or sustained RTT >= 25 ms triggers congestion coalescing
        s.record_controller_backlog(3);
        assert!(s.rf_congested());
        s.record_controller_backlog(1);
        assert!(!s.rf_congested());
    }
}
