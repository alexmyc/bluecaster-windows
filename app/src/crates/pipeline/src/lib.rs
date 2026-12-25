//! The audio path from capture to the Bluetooth thread:
//!
//! capture thread --[`CaptureInput`] (SPSC byte ring)--> encode thread
//! --[`bt_host::MediaSink`] (SPSC packet ring)--> BTstack thread
//!
//! The encode thread converts the captured format to what the encoder takes,
//! downmixes, encodes in whole encoder blocks (keeping the rest for the next
//! round), packs codec frames into media payloads and queues them. It works
//! in rounds of about 10 ms of audio so packets go out evenly instead of in
//! bursts. No allocation and no lock on this path once a stream runs.

#![forbid(unsafe_code)]

pub mod asha;
pub mod channels;
pub mod convert;
pub mod crossfeed;
pub mod eq;
pub mod gain;
mod game;
pub mod le;
pub mod le_rx;
pub mod measure;
pub mod mix;
pub mod packetizer;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{JoinHandle, Thread};
use std::time::{Duration, Instant};

use bt_host::{LinkStats, LiveCodec, MediaSink};
use codec::{CodecKind, Encoder, Pcm, PcmFormat};

pub use convert::SampleType;
pub use game::set_tuning as set_game_tuning;
use packetizer::Packetizer;

/// Format of the captured audio as it arrives
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample: SampleType,
}

impl InputFormat {
    pub fn frame_bytes(&self) -> usize {
        self.channels as usize * self.sample.bytes()
    }
}

/// Depth of the capture ring (how long the encoder may fall behind before
/// audio is dropped). Latency is set by how full it runs, which stays low
/// while the encoder keeps up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BufferPreset {
    LowLatency,
    #[default]
    Standard,
    Stable,
}

impl BufferPreset {
    fn ring_bytes(self, input: &InputFormat) -> usize {
        let per_second = input.sample_rate as usize * input.frame_bytes();
        match self {
            BufferPreset::LowLatency => per_second / 5,
            // v1's fixed 256 KiB, or 200 ms if that is more
            BufferPreset::Standard => (per_second / 5).max(256 * 1024),
            BufferPreset::Stable => per_second,
        }
    }
}

pub struct PipelineConfig {
    pub encoder: Box<dyn Encoder>,
    pub input: InputFormat,
    /// Channels sent (1 or 2); input channels beyond are dropped
    pub channels: u32,
    /// Media payload size (RTP header excluded)
    pub mtu: u16,
    /// Adaptive bit rate: the encoder's own [`Encoder::abr_active`]
    pub abr: bool,
    pub buffer: BufferPreset,
    /// Developer mode's encode at send time: while the send queue holds
    /// [`HOLD_DEPTH`] packets, captured audio waits in the capture ring
    /// unencoded, so what ABR lowers meanwhile applies to it too
    pub hold: bool,
    /// True while the audio is to be sent as silence (the headphones'
    /// volume is 0, [`bt_host::BtHost::volume_is_zero`]); None: never
    pub mute: Option<Box<dyn Fn() -> bool + Send>>,
    /// The playback EQ, applied before encoding while it is on; None: none
    pub media_eq: Option<eq::EqHandle>,
    /// Crossfeed, before the EQ, while it is on and the stream is stereo;
    /// None: none
    pub crossfeed: Option<crossfeed::CrossfeedHandle>,
    /// Left and right swapped (the profile's "Swap L/R"), last before
    /// encoding, while the stream is stereo; None: as they are
    pub swap: Option<channels::ChannelsHandle>,
    /// The matrix mixer (Developer > TWS) instead of keeping the front
    /// left and right, with two outputs: the matrix first, then the
    /// crossfeed and the EQ, then its stereo width, delays and polarity;
    /// None: the fronts as they are
    pub mix: Option<mix::MixHandle>,
    /// The speakers of the input channels (dwChannelMask; 0 = the usual
    /// ones of the channel count), for the mixer
    pub channel_mask: u32,
    /// Optional fallback linear gain (`f32::to_bits()`, clamped to `0.0..=1.0`)
    /// used ONLY when a Bluetooth sink lacks AVRCP Absolute Volume. Whenever
    /// AVRCP Absolute Volume is active this remains `1.0` and the pipeline
    /// performs zero multiplications (100% bit-exact zero-DSP passthrough).
    pub software_gain: Option<Arc<AtomicU32>>,
}

/// Pads an atomic or hot-path state field to its own 64-byte CPU cache line
/// (`#[repr(align(64))]`) to eliminate false sharing between the WASAPI capture
/// producer thread and the encode / HCI TX consumer threads.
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

/// The capture thread's end: copies captured audio into the ring
#[repr(align(64))]
pub struct CaptureInput {
    producer: rtrb::Producer<u8>,
    encode_thread: Thread,
    stats: Arc<LinkStats>,
    control: Arc<Control>,
    frame_bytes: usize,
}

impl CaptureInput {
    /// Captured audio (whole frames of the pipeline's input format). Dropped
    /// and counted when the encoder fell behind and the ring is full.
    pub fn push(&mut self, data: &[u8]) {
        let frames = (data.len() / self.frame_bytes) as u64;
        self.stats.capture_frames.fetch_add(frames, Ordering::Relaxed);
        if !self.write(data) {
            self.stats.capture_dropped_frames.fetch_add(frames, Ordering::Relaxed);
            self.control.overflows.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Windows reported a gap in the captured audio, `lost_frames` long
    /// when known
    pub fn discontinuity(&mut self, lost_frames: Option<u64>) {
        self.stats.capture_discontinuities.fetch_add(1, Ordering::Relaxed);
        self.stats.capture_lost_frames.fetch_add(lost_frames.unwrap_or(0), Ordering::Relaxed);
    }

    /// Silence the capture inserted while nothing played: encoded like
    /// audio, but not counted as audio (AVRCP playback status)
    pub fn push_silence(&mut self, frames: usize) {
        let mut left = frames * self.frame_bytes;
        self.stats.silence_frames.fetch_add(frames as u64, Ordering::Relaxed);
        while left > 0 {
            let n = left.min(self.producer.slots());
            if n == 0 {
                break;
            }
            if let Ok(mut chunk) = self.producer.write_chunk(n) {
                let (a, b) = chunk.as_mut_slices();
                a.fill(0);
                b.fill(0);
                chunk.commit_all();
            }
            left -= n;
        }
        self.encode_thread.unpark();
    }

    fn write(&mut self, data: &[u8]) -> bool {
        let Ok(mut chunk) = self.producer.write_chunk(data.len()) else { return false };
        let (a, b) = chunk.as_mut_slices();
        let first = a.len();
        a.copy_from_slice(&data[..first]);
        b.copy_from_slice(&data[first..]);
        chunk.commit_all();
        self.encode_thread.unpark();
        true
    }

    pub fn frame_bytes(&self) -> usize {
        self.frame_bytes
    }
}

struct Control {
    stop: CachePadded<AtomicBool>,
    /// Drop buffered audio and restart timestamps (after a reconnect)
    reset: CachePadded<AtomicBool>,
    /// Captured buffers dropped because the ring was full, since the
    /// encode thread last reported them (written by capture producer, read/swapped
    /// by encode consumer — isolated on its own 64-byte cache line).
    overflows: CachePadded<AtomicU32>,
}

impl Control {
    fn new() -> Arc<Control> {
        Arc::new(Control {
            stop: CachePadded(AtomicBool::new(false)),
            reset: CachePadded(AtomicBool::new(false)),
            overflows: CachePadded(AtomicU32::new(0)),
        })
    }

    /// Logs the capture ring overflows every [`OVERFLOW_REPORT_INTERVAL`]
    /// (v1: "ring overflow dropped N callbacks in last 5s")
    fn report_overflows(&self, thread: &str, last: &mut Instant) {
        if last.elapsed() < OVERFLOW_REPORT_INTERVAL {
            return;
        }
        *last = Instant::now();
        let n = self.overflows.swap(0, Ordering::Relaxed);
        if n > 0 {
            tracing::warn!("{thread}: capture ring overflow dropped {n} buffer(s) in the last 5 s");
        }
    }
}

/// A running encode thread. Stopping it returns the media sink.
pub struct Pipeline {
    control: Arc<Control>,
    thread: Option<JoinHandle<MediaSink>>,
    kind: CodecKind,
    bitrate_kbps: u32,
}

impl Pipeline {
    pub fn start(config: PipelineConfig, sink: MediaSink, stats: Arc<LinkStats>) -> (Pipeline, CaptureInput) {
        let mut ring = config.buffer.ring_bytes(&config.input);
        if config.hold {
            // Room for the longest wait developer mode can set, so audio held
            // back is dropped by its age (as in the send queue), not as a
            // capture overflow
            ring = ring.max(hold_ring_bytes(&config.input));
        }
        let (producer, consumer) = rtrb::RingBuffer::new(ring);
        let control = Control::new();
        let kind = config.encoder.kind();
        let bitrate_kbps = config.encoder.bitrate_kbps();
        let frame_bytes = config.input.frame_bytes();
        // Before the stream info goes out: core never shows the last
        // stream's values for this one
        stats.set_live_codec(config.abr.then(|| live_codec(config.encoder.as_ref())));
        tracing::debug!(
            "pipeline: start {kind} at {bitrate_kbps} kbps, input {:?}, sending {} ch, mtu {}, abr {}, buffer {:?}, \
             hold {}: capture ring {ring} bytes ({} ms)",
            config.input,
            config.channels,
            config.mtu,
            config.abr,
            config.buffer,
            config.hold,
            (ring / frame_bytes.max(1)) as u64 * 1000 / u64::from(config.input.sample_rate.max(1))
        );
        let thread = {
            let control = control.clone();
            std::thread::Builder::new()
                .name("encode".into())
                .spawn(move || encode_thread(config, consumer, sink, &control))
                .expect("spawning the encode thread")
        };
        let input = CaptureInput {
            producer,
            encode_thread: thread.thread().clone(),
            stats,
            control: control.clone(),
            frame_bytes,
        };
        (Pipeline { control, thread: Some(thread), kind, bitrate_kbps }, input)
    }

    pub fn codec(&self) -> CodecKind {
        self.kind
    }

    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps
    }

    /// Drops audio buffered for the old stream, restarts the timestamps and
    /// puts ABR back to where a new stream starts
    pub fn reset(&self) {
        tracing::debug!("pipeline: reset requested");
        self.control.reset.store(true, Ordering::Release);
        if let Some(t) = &self.thread {
            t.thread().unpark();
        }
    }

    /// Stops and joins the encode thread
    pub fn stop(mut self) -> Option<MediaSink> {
        self.stop_thread()
    }

    fn stop_thread(&mut self) -> Option<MediaSink> {
        let t = self.thread.take()?;
        self.control.stop.store(true, Ordering::Release);
        t.thread().unpark();
        let sink = t.join().ok();
        if sink.is_none() {
            tracing::debug!("pipeline: the encode thread panicked");
        }
        sink
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop_thread();
    }
}

/// How often ABR looks at the queue: LDAC every 100 ms (v1); LHDC V5 once
/// per packet sent, with the queue depth seen before the round (Android)
fn abr_per_packet(kind: CodecKind) -> bool {
    kind == CodecKind::LhdcV5
}

const ABR_INTERVAL: Duration = Duration::from_millis(100);
/// How long LDAC ABR keeps the 660 kbps coexistence ceiling after the last BLE
/// mouse/keyboard input report on a 2-DH5 sink before climbing back to 990 kbps.
const HID_COEX_HOLD: Duration = Duration::from_secs(6);
/// How often an encoder that times its packets by the link's clock is given
/// the last reading of it (bt-host reads it with the link's other details)
const LINK_CLOCK_INTERVAL: Duration = Duration::from_secs(1);

/// What an ABR encoder runs at now, for [`LinkStats::live_codec`]
fn live_codec(encoder: &dyn Encoder) -> LiveCodec {
    let d = encoder.details();
    LiveCodec {
        bitrate_kbps: encoder.bitrate_kbps(),
        bitpool: d.sbc.map_or(0, |c| c.bitpool),
        frame_bytes: d.frame_bytes.map_or(0, |b| b.min(u32::from(u16::MAX)) as u16),
    }
}

/// How often the encode thread reports capture ring overflows (v1)
const OVERFLOW_REPORT_INTERVAL: Duration = Duration::from_secs(5);

/// The ABR step of one round. Only while the stream is started: a queue
/// nothing drains (suspended, reconnecting) says nothing about the radio.
/// `depth` is the queue now, `queue_before` before the round (packets, with
/// the audio held back counted as the packets it will take).
fn abr_round(
    encoder: &mut dyn Encoder,
    sink: &MediaSink,
    per_packet: bool,
    queue_before: u32,
    depth: u32,
    sent: u32,
    abr_last: &mut Instant,
) {
    if !sink.is_streaming() {
        *abr_last = Instant::now();
        return;
    }
    if per_packet {
        for _ in 0..sent {
            encoder.abr_adjust(queue_before);
        }
    } else if abr_last.elapsed() >= ABR_INTERVAL {
        *abr_last = Instant::now();
        // Intel AX200 has only 4 ACL TX buffers: when all 4 controller slots are
        // occupied and packets are already backing up in the host queue or
        // waiting >= 20 ms, add +2 virtual pressure so ABR reacts immediately.
        let stats = sink.stats();
        let ctrl_full = stats.controller_backlog.load(Ordering::Relaxed) >= 4
            && (depth >= 2 || stats.queue_wait_ms.load(Ordering::Relaxed) >= 20);
        let effective_depth = if ctrl_full { depth.saturating_add(2) } else { depth };
        encoder.abr_adjust(effective_depth);
    }
}

/// Encode at send time: the send queue depth (packets) at which captured
/// audio stays unencoded. A few packets keep the controller fed between
/// two looks of the encode thread ([`HOLD_POLL`]).
pub const HOLD_DEPTH: u32 = 4;
/// How often the encode thread looks at the send queue while it holds audio
/// back (BTstack does not wake it when a packet goes out)
const HOLD_POLL: Duration = Duration::from_millis(2);

/// The capture ring under encode at send time: the longest wait developer
/// mode can set, and a little for the round in progress
fn hold_ring_bytes(input: &InputFormat) -> usize {
    let per_second = input.sample_rate as usize * input.frame_bytes();
    per_second * (codec::dev::QUEUE_WAIT_MAX as usize + 200) / 1000
}

/// Packets per PCM frame as sent recently: what the audio held back will
/// take once encoded, for ABR (whose thresholds are in packets) and for the
/// drops when it waited too long
#[derive(Debug, Default)]
struct PacketRate {
    frames: u64,
    packets: u64,
}

impl PacketRate {
    /// About one second at 48 kHz: older rounds count half, so a bit rate
    /// ABR changed shows within a second or two
    const WINDOW_FRAMES: u64 = 48_000;

    fn add(&mut self, frames: usize, packets: u32) {
        self.frames += frames as u64;
        self.packets += u64::from(packets);
        if self.frames > Self::WINDOW_FRAMES {
            self.frames /= 2;
            self.packets /= 2;
        }
    }

    /// The packets `frames` of audio take (0 before anything was sent)
    fn packets(&self, frames: usize) -> u32 {
        if self.frames == 0 {
            return 0;
        }
        (frames as u64 * self.packets).div_ceil(self.frames).min(u64::from(u32::MAX)) as u32
    }

    fn reset(&mut self) {
        *self = PacketRate::default();
    }
}

/// Applies fallback scalar attenuation (`0.0..=1.0`) to converted PCM samples.
/// Preserves exact 24-bit MSB alignment (`& !0xFF`) for `i32` LDAC frames and
/// performs zero modification when `gain >= 0.9999`.
fn apply_software_gain(pcm16: &mut [i16], pcm32: &mut [i32], gain: f32) {
    if gain >= 0.9999 {
        return;
    }
    if gain <= 0.00001 {
        pcm16.fill(0);
        pcm32.fill(0);
        return;
    }
    let g = f64::from(gain);
    for s in pcm16.iter_mut() {
        *s = (f64::from(*s) * g).round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
    }
    for s in pcm32.iter_mut() {
        let scaled = (f64::from(*s >> 8) * g).round().clamp(-8_388_608.0, 8_388_607.0) as i32;
        *s = scaled << 8;
    }
}

/// Fast zero-allocation check for whether a raw PCM buffer contains genuine
/// audible energy above ~`-66 dBFS` (`|f32| > 0.0005`, `|i16| > 16`, or
/// `|i32| > 1_073_742`). Exits on the very first audible sample so active audio
/// costs ~10–50 ns while zero-padded silent streams while paused return `false`.
pub(crate) fn has_audible_signal(raw: &[u8], sample: SampleType) -> bool {
    match sample {
        SampleType::F32 => raw.as_chunks::<4>().0.iter().any(|&b| {
            let v = f32::from_le_bytes(b);
            v.is_finite() && v.abs() > 0.0005
        }),
        SampleType::I16 => raw.as_chunks::<2>().0.iter().any(|&b| i16::from_le_bytes(b).unsigned_abs() > 16),
        SampleType::I32 => raw.as_chunks::<4>().0.iter().any(|&b| i32::from_le_bytes(b).unsigned_abs() > 1_073_742),
    }
}

/// Frames in `d` at `rate` Hz
fn frames_in(d: Duration, rate: u32) -> usize {
    (d.as_micros() * u128::from(rate) / 1_000_000) as usize
}

fn encode_thread(
    config: PipelineConfig,
    mut ring: rtrb::Consumer<u8>,
    mut sink: MediaSink,
    control: &Control,
) -> MediaSink {
    let PipelineConfig {
        mut encoder,
        input,
        channels,
        mtu,
        abr,
        hold,
        mute,
        media_eq,
        crossfeed,
        swap,
        mix,
        channel_mask,
        software_gain,
        ..
    } = config;
    let _priority = thread_priority();
    let kind = encoder.kind();
    let fmt = encoder.pcm_format();
    let out_ch = channels.clamp(1, 2) as usize;
    let swap = swap.filter(|_| out_ch == 2);
    let in_ch = input.channels as usize;
    let frame_bytes = input.frame_bytes();
    let per_encode = encoder.pcm_frames_per_encode();
    let per_codec_frame = encoder.pcm_frames_per_codec_frame() as u32;
    // ~10 ms rounds, at least 128 frames (v1)
    let round_frames = (input.sample_rate as usize / 100).max(128);

    // Preallocated: one round read and converted, plus the rest of the last.
    // Backing slices are pinned in physical RAM via `VirtualLock` (degrading
    // gracefully if working-set quota is reached) so the MMCSS Pro Audio thread
    // never stalls on a page fault.
    // Drop order guarantee: `_lock_*` guards are declared AFTER their backing
    // `Vec`s so Rust drops them (calling `VirtualUnlock`) BEFORE deallocation.
    let mut read_buf = vec![0u8; round_frames * frame_bytes];
    let cap = (round_frames + per_encode) * out_ch;
    let mut pcm16: Vec<i16> = if fmt == PcmFormat::I16 { Vec::with_capacity(cap) } else { Vec::new() };
    let mut pcm32: Vec<i32> = if fmt == PcmFormat::I32 { Vec::with_capacity(cap) } else { Vec::new() };
    let mut dither = convert::TpdfDither::default();
    let mut encoded = vec![0u8; encoder.max_output_bytes().max(4096)];
    let _lock_read = win_sys::mem_lock::LockedRegion::try_lock_slice(&read_buf, "pipeline.read_buf");
    let _lock_encoded = win_sys::mem_lock::LockedRegion::try_lock_slice(&encoded, "pipeline.encoded");
    let mut hires_timer = win_sys::hires_timer::HighResTimer::new().ok();
    // The playback EQ, and one round of audio as float for it
    let mut eq = media_eq.map(|h| eq::EqProcessor::new(h, input.sample_rate, out_ch));
    // Crossfeed, for stereo only
    let mut xf = crossfeed.filter(|_| out_ch == 2).map(|h| crossfeed::CrossfeedProcessor::new(h, input.sample_rate));
    // The matrix mixer, with two outputs
    let mut mixer = mix.map(|h| {
        tracing::info!("encode thread: matrix mixer: {in_ch} ch (mask 0x{channel_mask:x}), 2 outputs");
        mix::Mixer::new(h, in_ch, channel_mask, mix::Outputs::Front, input.sample_rate)
    });
    let mut eq_buf =
        if eq.is_some() || xf.is_some() || mixer.is_some() { vec![0f32; round_frames * out_ch] } else { Vec::new() };
    let mut eq_was_on = false;
    let mut xf_was_on = false;
    let mut packetizer = Packetizer::new(kind, mtu, input.sample_rate);
    let mut timestamp: u32 = 0;
    let mut abr_last = Instant::now();
    let mut encode_errors = 0u64;
    let mut overflow_report = Instant::now();
    // The last round that had audio, for the gap between rounds (core's
    // stream health log)
    let mut last_round: Option<Instant> = None;
    let mut window = RoundStats::new();
    let mut live = abr.then(|| live_codec(encoder.as_ref()));
    let mut clock = EncodeClock::default();
    // Playback time of one encoder call
    let audio_per_encode = per_encode as u64 * 1_000_000_000 / u64::from(input.sample_rate.max(1));
    let mut muted = false;
    let mut rate = PacketRate::default();
    // Encode at send time: holding audio back now (for the log)
    let mut holding = false;
    // The bit rate lowered for a slow link (LinkStats::slow_link)
    let mut reduced = false;
    // Real-time BLE HID mouse/keyboard activity tracking for instant 2-DH5 LDAC
    // coexistence headroom (steps 990 -> 660 kbps in <10 ms before drops occur)
    let mut last_hid_events = sink.stats().hid_activity_events.load(Ordering::Relaxed);
    let mut last_hid_at: Option<Instant> = None;
    // The encoder times its packets by the link's clock (aptX Adaptive
    // source-timed): it gets each reading
    let link_clock = encoder.wants_link_clock();
    let mut link_clock_checked = Instant::now();
    tracing::debug!(
        "encode thread: {kind}, {:?} {} ch -> {fmt:?} {out_ch} ch at {} Hz, {per_encode} frames per encode, \
         {per_codec_frame} per codec frame (rtp timestamp step), rounds of {round_frames} frames, output buffer {} \
         bytes, priority hook {}",
        input.sample,
        in_ch,
        input.sample_rate,
        encoded.len(),
        _priority.is_some()
    );

    while !control.stop.load(Ordering::Acquire) {
        if control.reset.swap(false, Ordering::AcqRel) {
            tracing::debug!(
                "encode thread: reset, dropping {} buffered bytes, timestamp {timestamp} -> 0",
                ring.slots()
            );
            last_round = None;
            let n = ring.slots();
            if let Ok(chunk) = ring.read_chunk(n) {
                chunk.commit_all();
            }
            pcm16.clear();
            pcm32.clear();
            if let Some(m) = mixer.as_mut() {
                m.reset();
            }
            timestamp = 0;
            packetizer.reset();
            rate.reset();
            sink.stats().held_ms.store(0, Ordering::Relaxed);
            if abr {
                encoder.abr_reset();
                last_hid_at = None;
                publish_live(encoder.as_ref(), &sink, &mut live);
            }
            abr_last = Instant::now();
        }
        control.report_overflows("encode thread", &mut overflow_report);
        if link_clock && link_clock_checked.elapsed() >= LINK_CLOCK_INTERVAL {
            link_clock_checked = Instant::now();
            if let Some(reading) = sink.stats().piconet_clock() {
                encoder.link_clock(reading);
            }
        }
        let slow = sink.stats().slow_link.load(Ordering::Acquire);
        if slow != reduced {
            reduced = slow;
            let done = encoder.reduce(slow);
            // The new bit rate shows from the next packet (LiveCodec)
            tracing::info!(
                "encode thread: {} the bit rate for a slow link{}",
                if slow { "lowering" } else { "restoring" },
                if done { "" } else { ": not supported by this codec" }
            );
            if done {
                if slow || abr {
                    let now = live_codec(encoder.as_ref());
                    live = Some(now);
                    sink.stats().set_live_codec(Some(now));
                } else {
                    live = None;
                    sink.stats().set_live_codec(None);
                }
            }
        }
        if window.since.elapsed() >= SUMMARY_INTERVAL {
            window.report(encoder.as_ref(), &sink, encode_errors, timestamp);
        }
        let mut available = ring.slots() / frame_bytes;
        // The audio waiting unencoded counted as the packets it will take
        let mut held_packets = 0;
        if hold {
            if sink.is_streaming() {
                // Too old to play: dropped oldest first, as the send queue
                // drops its packets, and counted as packets lost there
                let limit = frames_in(sink.stats().queue_max_wait(), input.sample_rate);
                if available > limit {
                    let skip = available - limit;
                    if let Ok(chunk) = ring.read_chunk(skip * frame_bytes) {
                        chunk.commit_all();
                    }
                    let lost = rate.packets(skip).max(1);
                    sink.stats().queue_drops.fetch_add(lost.into(), Ordering::Relaxed);
                    tracing::trace!("encode thread: {skip} frames held back too long dropped (~{lost} packets)");
                    available = limit;
                }
                held_packets = rate.packets(available);
            }
            let held_ms = available as u64 * 1000 / u64::from(input.sample_rate.max(1));
            sink.stats().held_ms.store(held_ms as u32, Ordering::Relaxed);
            let hold_now = sink.is_streaming() && available > 0 && sink.depth() >= HOLD_DEPTH;
            if hold_now != holding {
                holding = hold_now;
                tracing::trace!(
                    "encode thread: {} ({held_ms} ms waiting)",
                    if holding { "holding" } else { "released" }
                );
            }
            if hold_now {
                // Not a gap of the encode thread: it waits on purpose
                last_round = None;
                if abr {
                    let depth = sink.depth() + held_packets;
                    abr_round(encoder.as_mut(), &sink, abr_per_packet(kind), depth, depth, 0, &mut abr_last);
                    publish_live(encoder.as_ref(), &sink, &mut live);
                }
                if let Some(t) = hires_timer.as_mut() {
                    t.sleep_precise_ns(HOLD_POLL.as_nanos() as u64);
                } else {
                    std::thread::park_timeout(HOLD_POLL);
                }
                continue;
            }
        }
        if available == 0 {
            if sink.is_streaming() {
                window.empty_waits += 1;
            }
            // Keep `park_timeout` here so `CaptureInput::push`'s `unpark()` wakes
            // the encode thread in <5 µs as soon as the next WASAPI block arrives.
            std::thread::park_timeout(Duration::from_millis(10));
            continue;
        }
        // Feed closed-loop RF congestion signal into the packetizer so multi-frame
        // codecs dynamically coalesce up to the EDR slot ceiling during congestion.
        packetizer.set_congestion_coalesce(sink.stats().rf_congested());
        if sink.is_streaming() {
            let now = Instant::now();
            if let Some(last) = last_round.replace(now) {
                sink.stats().timing.encode_gap_us.record_duration(now - last);
            }
        } else {
            last_round = None;
        }
        let frames = available.min(round_frames);
        let bytes = frames * frame_bytes;
        if let Ok(chunk) = ring.read_chunk(bytes) {
            let (a, b) = chunk.as_slices();
            read_buf[..a.len()].copy_from_slice(a);
            read_buf[a.len()..bytes].copy_from_slice(b);
            chunk.commit_all();
        }
        // Check real-time BLE HID input activity BEFORE encoding this round so
        // 2-DH5 LDAC ABR shrinks packets (677 B -> 457 B, 990 -> 660 kbps) on
        // the very next packet when the mouse moves or clicks.
        if abr && sink.is_streaming() {
            let cur_hid = sink.stats().hid_activity_events.load(Ordering::Relaxed);
            if cur_hid != last_hid_events {
                last_hid_events = cur_hid;
                last_hid_at = Some(Instant::now());
            }
            if sink.stats().coex_2dh5_hid.load(Ordering::Relaxed) {
                let mouse_active = last_hid_at.is_some_and(|t| t.elapsed() < HID_COEX_HOLD);
                if encoder.abr_coex_cap(mouse_active) {
                    publish_live(encoder.as_ref(), &sink, &mut live);
                }
            }
        }
        let now_muted = mute.as_ref().is_some_and(|m| m());
        if now_muted != muted {
            muted = now_muted;
            tracing::info!("encode thread: {}", if muted { "volume 0, sending silence" } else { "audio again" });
        }
        if muted {
            // Zero is silence in every input sample format
            read_buf[..bytes].fill(0);
        } else if has_audible_signal(&read_buf[..bytes], input.sample) {
            sink.stats().audible_frames.fetch_add(frames as u64, Ordering::Relaxed);
        }
        // Developer > Measurements: the source's channel options, the spectrum
        measure::process(&mut read_buf[..bytes], input.sample, in_ch, input.sample_rate);
        let raw = &read_buf[..bytes];
        let eq_on = eq.as_mut().is_some_and(eq::EqProcessor::active);
        if eq_on != eq_was_on {
            eq_was_on = eq_on;
            tracing::debug!("encode thread: EQ {}", if eq_on { "on" } else { "off" });
        }
        let xf_on = xf.as_mut().is_some_and(crossfeed::CrossfeedProcessor::active);
        if xf_on != xf_was_on {
            xf_was_on = xf_on;
            tracing::debug!("encode thread: crossfeed {}", if xf_on { "on" } else { "off" });
        }
        let eq_now = if eq_on { eq.as_mut() } else { None };
        let xf_now = if xf_on { xf.as_mut() } else { None };
        // A mixer that changes nothing of a stereo stream is left out: the
        // samples are then converted as without it, whatever their format
        let mixer_now = mixer.as_mut().and_then(|m| {
            m.refresh();
            (!(out_ch == 2 && m.transparent())).then_some(m)
        });
        let stages = Stages { mixer: mixer_now, xf: xf_now, eq: eq_now };
        let (from16, from32) = (pcm16.len(), pcm32.len());
        // Apply transparent 16-bit TPDF dither when quantizing non-muted float/24-bit
        // audio to 16-bit PCM (AAC/SBC); muted frames remain exact digital zero.
        let active_dither = (!muted).then_some(&mut dither);
        convert_round(
            raw,
            input.sample,
            in_ch,
            out_ch,
            fmt,
            stages,
            active_dither,
            &mut eq_buf,
            &mut pcm16,
            &mut pcm32,
        );
        // Left and right swapped: the frames this round appended
        if swap.as_ref().is_some_and(|h| h.get().swap) {
            pcm16[from16..].as_chunks_mut::<2>().0.iter_mut().for_each(|f| f.swap(0, 1));
            pcm32[from32..].as_chunks_mut::<2>().0.iter_mut().for_each(|f| f.swap(0, 1));
        }
        // Fallback software gain ONLY when a sink lacks AVRCP Absolute Volume.
        // At 1.0 (default whenever AVRCP is active), skipped entirely for
        // bit-exact zero-DSP transparency.
        if let Some(g) = software_gain.as_ref() {
            let gain = f32::from_bits(g.load(Ordering::Relaxed)).clamp(0.0, 1.0);
            if gain < 0.9999 {
                apply_software_gain(&mut pcm16[from16..], &mut pcm32[from32..], gain);
            }
        }

        let queue_before = sink.depth() + held_packets;
        let timed = tracing::enabled!(tracing::Level::DEBUG);
        let encode_start = timed.then(Instant::now);
        let mut sent = 0u32;
        let block = per_encode * out_ch;
        let total = if fmt == PcmFormat::I16 { pcm16.len() } else { pcm32.len() };
        let mut offset = 0;
        while offset + block <= total {
            let pcm = match fmt {
                PcmFormat::I16 => Pcm::I16(&pcm16[offset..offset + block]),
                PcmFormat::I32 => Pcm::I32(&pcm32[offset..offset + block]),
            };
            let started = Instant::now();
            let result = encoder.encode(pcm, &mut encoded);
            clock.add(started.elapsed(), audio_per_encode);
            match result {
                Ok(e) if e.bytes > 0 => {
                    sent += packetizer.push(&encoded[..e.bytes], e.frames, timestamp, &mut |p| {
                        sink.send(p);
                    });
                    timestamp = timestamp.wrapping_add(e.frames * per_codec_frame);
                }
                Ok(_) => {}
                Err(e) => {
                    encode_errors += 1;
                    if encode_errors == 1 || encode_errors.is_multiple_of(1000) {
                        tracing::error!("encode thread: {e} ({encode_errors} errors)");
                    }
                    tracing::trace!("encode thread: error at timestamp {timestamp}, block {offset}/{total}: {e}");
                }
            }
            offset += block;
        }
        sent += packetizer.end_round(&mut |p| {
            sink.send(p);
        });
        clock.flush(sink.stats());
        sink.stats().timing.queue_depth_max.record(sink.depth().into());
        if let Some(t) = encode_start {
            window.round(frames, available, sent, sink.depth(), t.elapsed());
        }
        // Keep the rest (less than one encoder block) for the next round
        match fmt {
            PcmFormat::I16 => {
                pcm16.copy_within(offset.., 0);
                pcm16.truncate(total - offset);
            }
            PcmFormat::I32 => {
                pcm32.copy_within(offset.., 0);
                pcm32.truncate(total - offset);
            }
        }

        if hold {
            rate.add(frames, sent);
        }
        if abr {
            let held = if hold { rate.packets(ring.slots() / frame_bytes) } else { 0 };
            let depth = sink.depth() + held;
            abr_round(encoder.as_mut(), &sink, abr_per_packet(kind), queue_before, depth, sent, &mut abr_last);
            publish_live(encoder.as_ref(), &sink, &mut live);
        } else if reduced {
            // LDAC reports the lowered bit rate only after a frame at it
            publish_live(encoder.as_ref(), &sink, &mut live);
        }
    }
    sink.stats().held_ms.store(0, Ordering::Relaxed);
    tracing::debug!("encode thread: stopped at timestamp {timestamp}, {encode_errors} encode errors");
    sink.stats().set_live_codec(None);
    sink
}

/// What a round goes through between the capture and the encoder (each
/// optional)
struct Stages<'a> {
    mixer: Option<&'a mut mix::Mixer>,
    xf: Option<&'a mut crossfeed::CrossfeedProcessor>,
    eq: Option<&'a mut eq::EqProcessor>,
}

/// One round's captured audio converted to what the encoder takes and
/// appended to `pcm16` / `pcm32`, through the matrix mixer, the crossfeed
/// and the playback EQ when given (`eq_buf`: room for the round as float).
/// Without any the samples are converted directly, exactly as without them.
#[allow(clippy::too_many_arguments)]
fn convert_round(
    raw: &[u8],
    sample: SampleType,
    in_ch: usize,
    out_ch: usize,
    fmt: PcmFormat,
    stages: Stages<'_>,
    dither: Option<&mut convert::TpdfDither>,
    eq_buf: &mut [f32],
    pcm16: &mut Vec<i16>,
    pcm32: &mut Vec<i32>,
) {
    let Stages { mut mixer, xf, eq } = stages;
    if mixer.is_none() && xf.is_none() && eq.is_none() {
        match fmt {
            PcmFormat::I16 => match dither {
                Some(d) => convert::append_i16_dithered(raw, sample, in_ch, out_ch, d, pcm16),
                None => convert::append_i16(raw, sample, in_ch, out_ch, pcm16),
            },
            PcmFormat::I32 => match dither {
                Some(d) => convert::append_i32_dithered(raw, sample, in_ch, out_ch, d, pcm32),
                None => convert::append_i32(raw, sample, in_ch, out_ch, pcm32),
            },
        }
        return;
    }
    let n = (raw.len() / (in_ch * sample.bytes()) * out_ch).min(eq_buf.len());
    let buf = &mut eq_buf[..n];
    match mixer.as_mut() {
        // The matrix's two outputs (one: their mean)
        Some(m) => {
            let used = in_ch.min(le::MAX_INPUT);
            let mut ch = [0.0f32; le::MAX_INPUT];
            for (f, out) in buf.chunks_exact_mut(out_ch).enumerate() {
                for (c, v) in ch[..used].iter_mut().enumerate() {
                    *v = le::input_sample(raw, f * in_ch + c, sample);
                }
                let s = m.apply(&ch[..used]);
                if out_ch == 2 {
                    out.copy_from_slice(&s[..2]);
                } else {
                    out[0] = 0.5 * (s[0] + s[1]);
                }
            }
        }
        None => convert::to_f32(raw, sample, in_ch, out_ch, buf),
    }
    if let Some(xf) = xf {
        xf.process(buf);
    }
    if let Some(eq) = eq {
        eq.process(buf);
    }
    // The mixer's stereo width, delays and polarity, after the EQ as on LE
    if let Some(m) = mixer {
        for out in buf.chunks_exact_mut(out_ch) {
            let mut all = [out[0], out[out_ch - 1], 0.0, 0.0];
            m.post(&mut all);
            if out_ch == 2 {
                out.copy_from_slice(&all[..2]);
            } else {
                out[0] = 0.5 * (all[0] + all[1]);
            }
        }
    }
    match fmt {
        PcmFormat::I16 => match dither {
            Some(d) => convert::append_f32_as_i16_dithered(buf, d, pcm16),
            None => convert::append_f32_as_i16(buf, pcm16),
        },
        PcmFormat::I32 => match dither {
            Some(d) => convert::append_f32_as_i32_dithered(buf, d, pcm32),
            None => convert::append_f32_as_i32(buf, pcm32),
        },
    }
}

/// Publishes what the ABR encoder runs at when it changed
fn publish_live(encoder: &dyn Encoder, sink: &MediaSink, last: &mut Option<LiveCodec>) {
    let now = live_codec(encoder);
    if *last != Some(now) {
        *last = Some(now);
        sink.stats().set_live_codec(Some(now));
    }
}

/// How often the encode thread logs its debug summary
const SUMMARY_INTERVAL: Duration = Duration::from_secs(10);

/// What the encoder calls of one round took, handed to
/// [`LinkStats::encode`] once per round (Diagnostics, developer mode)
#[derive(Debug, Default)]
pub(crate) struct EncodeClock {
    calls: u64,
    busy_ns: u64,
    audio_ns: u64,
    peak_ns: u64,
}

impl EncodeClock {
    /// One encoder call took `took` for `audio_ns` of audio
    #[inline]
    pub(crate) fn add(&mut self, took: Duration, audio_ns: u64) {
        let ns = took.as_nanos() as u64;
        self.calls += 1;
        self.busy_ns += ns;
        self.audio_ns += audio_ns;
        self.peak_ns = self.peak_ns.max(ns);
    }

    pub(crate) fn flush(&mut self, stats: &LinkStats) {
        stats.encode.add(self.calls, self.busy_ns, self.audio_ns, self.peak_ns);
        *self = EncodeClock::default();
    }
}

/// Encode thread counters for the periodic debug summary (collected only
/// while debug logging is on), reset each window
struct RoundStats {
    since: Instant,
    rounds: u64,
    frames: u64,
    packets: u64,
    /// Rounds that found more than one round of audio waiting (the thread
    /// fell behind)
    backlog_rounds: u64,
    max_backlog: usize,
    /// Wakeups that found no audio while the stream was started
    empty_waits: u64,
    queue_min: u32,
    queue_max: u32,
    encode_total: Duration,
    encode_max: Duration,
}

impl RoundStats {
    fn new() -> RoundStats {
        RoundStats {
            since: Instant::now(),
            rounds: 0,
            frames: 0,
            packets: 0,
            backlog_rounds: 0,
            max_backlog: 0,
            empty_waits: 0,
            queue_min: u32::MAX,
            queue_max: 0,
            encode_total: Duration::ZERO,
            encode_max: Duration::ZERO,
        }
    }

    fn round(&mut self, frames: usize, available: usize, packets: u32, queue: u32, took: Duration) {
        self.rounds += 1;
        self.frames += frames as u64;
        self.packets += u64::from(packets);
        if available > frames {
            self.backlog_rounds += 1;
        }
        self.max_backlog = self.max_backlog.max(available);
        self.queue_min = self.queue_min.min(queue);
        self.queue_max = self.queue_max.max(queue);
        self.encode_total += took;
        self.encode_max = self.encode_max.max(took);
    }

    fn report(&mut self, encoder: &dyn Encoder, sink: &MediaSink, encode_errors: u64, timestamp: u32) {
        let stats = sink.stats();
        tracing::debug!(
            "encode thread: last {:.1} s: {} rounds, {} frames, {} packets, encode avg {} us max {} us, \
             queue {}..{} (now {}), {} behind rounds (max {} frames waiting), {} empty waits while streaming, \
             streaming {}, {} kbps; totals \
             {} queue drops, {} capture frames dropped, {} encode errors, timestamp {timestamp}",
            self.since.elapsed().as_secs_f64(),
            self.rounds,
            self.frames,
            self.packets,
            self.encode_total.as_micros().checked_div(u128::from(self.rounds)).unwrap_or(0),
            self.encode_max.as_micros(),
            if self.rounds > 0 { self.queue_min } else { 0 },
            self.queue_max,
            sink.depth(),
            self.backlog_rounds,
            self.max_backlog,
            self.empty_waits,
            sink.is_streaming(),
            encoder.bitrate_kbps(),
            stats.queue_drops.load(Ordering::Relaxed),
            stats.capture_dropped_frames.load(Ordering::Relaxed),
            encode_errors
        );
        *self = RoundStats::new();
    }
}

/// The encode thread raises its priority (MMCSS "Pro Audio" on Windows, as
/// v1) through a hook core installs, so this crate stays free of Win32.
/// What the hook returns is dropped when the thread ends (e.g. a guard that
/// reverts the registration).
pub type ThreadPriorityHook = fn() -> Box<dyn std::any::Any>;

static PRIORITY_HOOK: std::sync::OnceLock<ThreadPriorityHook> = std::sync::OnceLock::new();

pub fn set_thread_priority_hook(hook: ThreadPriorityHook) {
    let _ = PRIORITY_HOOK.set(hook);
}

fn thread_priority() -> Option<Box<dyn std::any::Any>> {
    PRIORITY_HOOK.get().map(|h| h())
}

#[cfg(test)]
mod tests {
    use super::*;
    use codec::{Encoded, EncoderError};
    use std::sync::atomic::AtomicU32;

    /// Counts the ABR calls; emits one byte per call so packets go out
    #[derive(Default)]
    struct Calls {
        adjust: AtomicU32,
        reset: AtomicU32,
        /// Blocks encoded with a sample other than 0
        loud: AtomicU32,
    }

    struct Mock(Arc<Calls>);

    impl Encoder for Mock {
        fn kind(&self) -> CodecKind {
            CodecKind::Ldac
        }
        fn pcm_format(&self) -> PcmFormat {
            PcmFormat::I16
        }
        fn pcm_frames_per_encode(&self) -> usize {
            128
        }
        fn max_output_bytes(&self) -> usize {
            16
        }
        fn encode(&mut self, pcm: Pcm<'_>, out: &mut [u8]) -> Result<Encoded, EncoderError> {
            if let Pcm::I16(s) = pcm
                && s.iter().any(|&v| v != 0)
            {
                self.0.loud.fetch_add(1, Ordering::Relaxed);
            }
            out[0] = 0;
            Ok(Encoded { bytes: 1, frames: 1 })
        }
        fn bitrate_kbps(&self) -> u32 {
            0
        }
        fn abr_adjust(&mut self, _queue_depth: u32) {
            self.0.adjust.fetch_add(1, Ordering::Relaxed);
        }
        fn abr_active(&self) -> bool {
            true
        }
        fn abr_reset(&mut self) {
            self.0.reset.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn abr_waits_while_the_stream_is_not_started() {
        let calls = Arc::new(Calls::default());
        let mut enc = Mock(calls.clone());
        let (sink, _consumer, streaming) = bt_host::media::detached_queue(Arc::new(LinkStats::default()));
        let mut last = Instant::now() - ABR_INTERVAL * 2;
        abr_round(&mut enc, &sink, true, 40, 0, 3, &mut last);
        abr_round(&mut enc, &sink, false, 40, 0, 3, &mut last);
        assert_eq!(calls.adjust.load(Ordering::Relaxed), 0);

        streaming.store(true, Ordering::Release);
        abr_round(&mut enc, &sink, true, 40, 0, 3, &mut last);
        assert_eq!(calls.adjust.load(Ordering::Relaxed), 3);
        // The interval restarted while not streaming: not yet for the 100 ms one
        abr_round(&mut enc, &sink, false, 0, 0, 3, &mut last);
        assert_eq!(calls.adjust.load(Ordering::Relaxed), 3);
        last = Instant::now() - ABR_INTERVAL * 2;
        abr_round(&mut enc, &sink, false, 0, 0, 3, &mut last);
        assert_eq!(calls.adjust.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn sbc_abr_publishes_the_bitpool_as_the_queue_backs_up() {
        let stats = Arc::new(LinkStats::default());
        let (sink, mut consumer, streaming) = bt_host::media::detached_queue(stats.clone());
        let config = codec::EncoderConfig {
            sample_rate: 48000,
            channels: 2,
            quality: codec::Quality::High,
            mtu: 1011,
            bits_per_sample: 16,
            abr: true,
            peer: codec::PeerParams::default(),
        };
        let encoder = codec::create(CodecKind::Sbc, &config).unwrap();
        assert!(encoder.abr_active());
        let config = PipelineConfig {
            encoder,
            input: InputFormat { sample_rate: 48000, channels: 2, sample: SampleType::I16 },
            channels: 2,
            mtu: 1011,
            abr: true,
            buffer: BufferPreset::Standard,
            hold: false,
            mute: None,
            media_eq: None,
            crossfeed: None,
            swap: None,
            mix: None,
            channel_mask: 0,
            software_gain: None,
        };
        let (pipeline, mut input) = Pipeline::start(config, sink, stats.clone());
        // Published before the stream info goes out
        assert_eq!(stats.live_codec(), Some(LiveCodec { bitrate_kbps: 357, bitpool: 53, frame_bytes: 119 }));
        streaming.store(true, Ordering::Release);
        // Nothing drains the queue: it fills, and ABR lowers the bitpool
        let audio: Vec<u8> = (0..480 * 2).flat_map(|i| ((i * 7919 % 20000) as i16 - 10000).to_le_bytes()).collect();
        let until = Instant::now() + Duration::from_secs(10);
        while stats.live_codec().is_some_and(|c| c.bitpool > 49) && Instant::now() < until {
            input.push(&audio);
            std::thread::sleep(Duration::from_millis(10));
        }
        let live = stats.live_codec().unwrap();
        assert!(live.bitpool <= 49, "{live:?}");
        // Every SBC frame (128 samples at 48 kHz) timed against its audio
        let enc = stats.encode.totals();
        assert!(enc.calls > 0 && enc.busy_ns > 0);
        assert_eq!(enc.audio_ns, enc.calls * (128 * 1_000_000_000 / 48000));
        let want = codec::sbc::SbcConfig {
            sample_rate: 48000,
            channel_mode: codec::sbc::ChannelMode::JointStereo,
            blocks: 16,
            subbands: 8,
            allocation: codec::sbc::Allocation::Loudness,
            bitpool: live.bitpool,
        }
        .frame_len();
        assert_eq!(usize::from(live.frame_bytes), want);
        assert_eq!(live.bitrate_kbps, codec::sbc::bitrate_kbps(want, 48000, 128));
        // The queued packets start at 53 (their first frame's header)
        let mut bitpools = Vec::new();
        while let Ok(p) = consumer.pop() {
            bitpools.push(p.payload()[1 + 2]);
        }
        assert_eq!(bitpools.first(), Some(&53));
        // A reset goes back to the ceiling
        pipeline.reset();
        let until = Instant::now() + Duration::from_secs(5);
        while stats.live_codec().is_some_and(|c| c.bitpool != 53) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(stats.live_codec().map(|c| c.bitpool), Some(53));
        assert!(pipeline.stop().is_some());
        assert_eq!(stats.live_codec(), None);
    }

    #[test]
    fn no_live_codec_without_abr() {
        let stats = Arc::new(LinkStats::default());
        stats.set_live_codec(Some(LiveCodec { bitrate_kbps: 1, bitpool: 2, frame_bytes: 3 }));
        let (sink, _consumer, _streaming) = bt_host::media::detached_queue(stats.clone());
        let config = PipelineConfig {
            encoder: Box::new(Mock(Arc::new(Calls::default()))),
            input: InputFormat { sample_rate: 48000, channels: 2, sample: SampleType::I16 },
            channels: 2,
            mtu: 600,
            abr: false,
            buffer: BufferPreset::Standard,
            hold: false,
            mute: None,
            media_eq: None,
            crossfeed: None,
            swap: None,
            mix: None,
            channel_mask: 0,
            software_gain: None,
        };
        let (pipeline, _input) = Pipeline::start(config, sink, stats.clone());
        assert_eq!(stats.live_codec(), None);
        assert!(pipeline.stop().is_some());
    }

    #[test]
    fn a_reset_resets_abr_and_nothing_queues_while_not_streaming() {
        let calls = Arc::new(Calls::default());
        let stats = Arc::new(LinkStats::default());
        let (sink, mut consumer, streaming) = bt_host::media::detached_queue(stats.clone());
        let config = PipelineConfig {
            encoder: Box::new(Mock(calls.clone())),
            input: InputFormat { sample_rate: 48000, channels: 2, sample: SampleType::I16 },
            channels: 2,
            mtu: 600,
            abr: true,
            buffer: BufferPreset::Standard,
            hold: false,
            mute: None,
            media_eq: None,
            crossfeed: None,
            swap: None,
            mix: None,
            channel_mask: 0,
            software_gain: None,
        };
        let (pipeline, mut input) = Pipeline::start(config, sink, stats.clone());
        let audio = vec![0u8; 480 * 4];
        let wait = |what: &dyn Fn() -> bool| {
            let until = Instant::now() + Duration::from_secs(5);
            while !what() && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
            what()
        };

        // Encoded, but not queued (and not counted) while not streaming
        for _ in 0..10 {
            input.push(&audio);
        }
        std::thread::sleep(Duration::from_millis(100));
        assert!(consumer.pop().is_err());
        assert_eq!(stats.queue_drops.load(Ordering::Relaxed), 0);
        assert_eq!(calls.adjust.load(Ordering::Relaxed), 0);

        streaming.store(true, Ordering::Release);
        input.push(&audio);
        assert!(wait(&|| consumer.slots() > 0));

        pipeline.reset();
        assert!(wait(&|| calls.reset.load(Ordering::Relaxed) == 1));
        assert!(pipeline.stop().is_some());
    }

    #[test]
    fn packet_rate_counts_held_audio_as_packets() {
        let mut r = PacketRate::default();
        assert_eq!(r.packets(48_000), 0);
        r.add(480, 2);
        assert_eq!(r.packets(480), 2);
        assert_eq!(r.packets(240), 1);
        assert_eq!(r.packets(241), 2);
        assert_eq!(r.packets(0), 0);
        // Older rounds count half once a second is in
        for _ in 0..100 {
            r.add(480, 1);
        }
        assert!(r.packets(4800) < 15, "{r:?}");
        r.reset();
        assert_eq!(r.packets(480), 0);
        assert_eq!(frames_in(Duration::from_millis(350), 48_000), 16_800);
    }

    fn sbc_hold_config(
        stats: &Arc<LinkStats>,
    ) -> (Pipeline, CaptureInput, rtrb::Consumer<bt_host::media::MediaPacket>) {
        let (sink, consumer, streaming) = bt_host::media::detached_queue(stats.clone());
        let config = codec::EncoderConfig {
            sample_rate: 48000,
            channels: 2,
            quality: codec::Quality::High,
            mtu: 1011,
            bits_per_sample: 16,
            abr: true,
            peer: codec::PeerParams::default(),
        };
        let config = PipelineConfig {
            encoder: codec::create(CodecKind::Sbc, &config).unwrap(),
            input: InputFormat { sample_rate: 48000, channels: 2, sample: SampleType::I16 },
            channels: 2,
            mtu: 1011,
            abr: true,
            buffer: BufferPreset::Standard,
            hold: true,
            mute: None,
            media_eq: None,
            crossfeed: None,
            swap: None,
            mix: None,
            channel_mask: 0,
            software_gain: None,
        };
        let (pipeline, input) = Pipeline::start(config, sink, stats.clone());
        streaming.store(true, Ordering::Release);
        (pipeline, input, consumer)
    }

    #[test]
    fn held_audio_goes_out_at_the_bitpool_abr_lowered_to() {
        let stats = Arc::new(LinkStats::default());
        let (pipeline, mut input, mut consumer) = sbc_hold_config(&stats);
        // 10 ms rounds of noise, nothing drains the queue (a stalled radio)
        let audio: Vec<u8> = (0..480 * 2).flat_map(|i| ((i * 7919 % 20000) as i16 - 10000).to_le_bytes()).collect();
        let until = Instant::now() + Duration::from_secs(10);
        while stats.live_codec().is_some_and(|c| c.bitpool > 49) && Instant::now() < until {
            input.push(&audio);
            std::thread::sleep(Duration::from_millis(10));
        }
        let live = stats.live_codec().unwrap();
        assert!(live.bitpool <= 49, "{live:?}");
        // The queue stayed shallow: the rest waited unencoded
        let depth = consumer.slots() as u32;
        assert!((HOLD_DEPTH..HOLD_DEPTH + 4).contains(&depth), "{depth}");
        assert!(stats.held_ms.load(Ordering::Relaxed) > 0);
        // The radio sends again: the queued packets went out at 53, the held
        // audio at the lowered bitpool
        let mut bitpools = Vec::new();
        let until = Instant::now() + Duration::from_secs(5);
        while bitpools.len() < 20 && Instant::now() < until {
            match consumer.pop() {
                Ok(p) => bitpools.push(p.payload()[1 + 2]),
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        }
        assert_eq!(bitpools.first(), Some(&53));
        // (the packet after them may still start with a frame of the round
        // before the hold)
        assert!(bitpools.len() > depth as usize + 1, "{bitpools:?}");
        assert!(bitpools.iter().skip(depth as usize + 1).all(|&b| b <= 49), "{bitpools:?}");
        assert!(pipeline.stop().is_some());
        assert_eq!(stats.held_ms.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn audio_held_too_long_is_dropped_oldest_first() {
        let stats = Arc::new(LinkStats::default());
        stats.queue_max_wait_ms.store(100, Ordering::Relaxed);
        let (pipeline, mut input, _consumer) = sbc_hold_config(&stats);
        let audio = vec![1u8; 480 * 4];
        // 400 ms at once: more than the 100 ms the audio may wait
        for _ in 0..40 {
            input.push(&audio);
        }
        let until = Instant::now() + Duration::from_secs(5);
        let dropped = || stats.queue_drops.load(Ordering::Relaxed) > 0 && stats.held_ms.load(Ordering::Relaxed) <= 100;
        while !dropped() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(dropped(), "{} ms held", stats.held_ms.load(Ordering::Relaxed));
        // Not a capture overflow: the ring had room
        assert_eq!(stats.capture_dropped_frames.load(Ordering::Relaxed), 0);
        assert!(pipeline.stop().is_some());
    }

    #[test]
    fn volume_0_sends_silence() {
        let calls = Arc::new(Calls::default());
        let stats = Arc::new(LinkStats::default());
        let (sink, _consumer, _streaming) = bt_host::media::detached_queue(stats.clone());
        let zero = Arc::new(AtomicBool::new(true));
        let config = PipelineConfig {
            encoder: Box::new(Mock(calls.clone())),
            input: InputFormat { sample_rate: 48000, channels: 2, sample: SampleType::I16 },
            channels: 2,
            mtu: 600,
            abr: false,
            buffer: BufferPreset::Standard,
            hold: false,
            mute: Some(Box::new({
                let zero = zero.clone();
                move || zero.load(Ordering::Acquire)
            })),
            media_eq: None,
            crossfeed: None,
            swap: None,
            mix: None,
            channel_mask: 0,
            software_gain: None,
        };
        let (pipeline, mut input) = Pipeline::start(config, sink, stats.clone());
        let audio: Vec<u8> = (0..480 * 2).flat_map(|i| (i as i16 + 1).to_le_bytes()).collect();
        let pushed = |input: &mut CaptureInput| {
            let before = stats.capture_frames.load(Ordering::Relaxed);
            for _ in 0..10 {
                input.push(&audio);
            }
            std::thread::sleep(Duration::from_millis(200));
            stats.capture_frames.load(Ordering::Relaxed) > before
        };
        assert!(pushed(&mut input));
        assert_eq!(calls.loud.load(Ordering::Relaxed), 0);
        zero.store(false, Ordering::Release);
        assert!(pushed(&mut input));
        assert!(calls.loud.load(Ordering::Relaxed) > 0);
        assert!(pipeline.stop().is_some());
    }

    /// Keeps every sample it is given (16 or 32-bit as asked)
    struct Recorder(PcmFormat, Arc<std::sync::Mutex<Vec<i64>>>);

    impl Encoder for Recorder {
        fn kind(&self) -> CodecKind {
            CodecKind::Sbc
        }
        fn pcm_format(&self) -> PcmFormat {
            self.0
        }
        fn pcm_frames_per_encode(&self) -> usize {
            128
        }
        fn max_output_bytes(&self) -> usize {
            16
        }
        fn encode(&mut self, pcm: Pcm<'_>, out: &mut [u8]) -> Result<Encoded, EncoderError> {
            let mut kept = self.1.lock().unwrap();
            match pcm {
                Pcm::I16(s) => kept.extend(s.iter().map(|&v| i64::from(v))),
                Pcm::I32(s) => kept.extend(s.iter().map(|&v| i64::from(v))),
            }
            out[0] = 0;
            Ok(Encoded { bytes: 1, frames: 1 })
        }
        fn bitrate_kbps(&self) -> u32 {
            0
        }
    }

    /// What the encoder got from `audio` (whole encoder blocks), with or
    /// without an EQ handle
    fn encoded_through(audio: &[u8], input: InputFormat, fmt: PcmFormat, media_eq: Option<eq::EqHandle>) -> Vec<i64> {
        encoded_with(audio, input, fmt, media_eq, None)
    }

    /// [`encoded_through`] with a crossfeed handle too
    fn encoded_with(
        audio: &[u8],
        input: InputFormat,
        fmt: PcmFormat,
        media_eq: Option<eq::EqHandle>,
        crossfeed: Option<crossfeed::CrossfeedHandle>,
    ) -> Vec<i64> {
        encoded_mixed(audio, input, fmt, media_eq, crossfeed, None)
    }

    /// [`encoded_with`] with a matrix mixer too
    fn encoded_mixed(
        audio: &[u8],
        input: InputFormat,
        fmt: PcmFormat,
        media_eq: Option<eq::EqHandle>,
        crossfeed: Option<crossfeed::CrossfeedHandle>,
        mix: Option<mix::MixHandle>,
    ) -> Vec<i64> {
        encoded_all(audio, input, fmt, media_eq, crossfeed, mix, None)
    }

    /// [`encoded_mixed`] with the channels' swap too
    fn encoded_all(
        audio: &[u8],
        input: InputFormat,
        fmt: PcmFormat,
        media_eq: Option<eq::EqHandle>,
        crossfeed: Option<crossfeed::CrossfeedHandle>,
        mix: Option<mix::MixHandle>,
        swap: Option<channels::ChannelsHandle>,
    ) -> Vec<i64> {
        let stats = Arc::new(LinkStats::default());
        let (sink, _consumer, _streaming) = bt_host::media::detached_queue(stats.clone());
        let kept = Arc::new(std::sync::Mutex::new(Vec::new()));
        let config = PipelineConfig {
            encoder: Box::new(Recorder(fmt, kept.clone())),
            input,
            channels: 2,
            mtu: 600,
            abr: false,
            buffer: BufferPreset::Stable,
            hold: false,
            mute: None,
            media_eq,
            crossfeed,
            swap,
            mix,
            channel_mask: 0,
            software_gain: None,
        };
        let (pipeline, mut capture) = Pipeline::start(config, sink, stats);
        let frame = input.frame_bytes();
        let frames = audio.len() / frame;
        for chunk in audio.chunks(480 * frame) {
            capture.push(chunk);
        }
        let want = frames / 128 * 128 * 2;
        let until = Instant::now() + Duration::from_secs(10);
        while kept.lock().unwrap().len() < want && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(pipeline.stop().is_some());
        let out = kept.lock().unwrap().clone();
        assert_eq!(out.len(), want);
        out
    }

    fn test_audio(input: InputFormat, frames: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for n in 0..frames {
            for c in 0..input.channels as usize {
                let x = ((n as f64 * 0.0613 * (c + 1) as f64).sin() * 0.9) as f32;
                match input.sample {
                    SampleType::F32 => out.extend_from_slice(&x.to_le_bytes()),
                    SampleType::I16 => out.extend_from_slice(&((x * 32767.0) as i16).to_le_bytes()),
                    SampleType::I32 => out.extend_from_slice(&((f64::from(x) * 2147483647.0) as i32).to_le_bytes()),
                }
            }
        }
        out
    }

    /// The EQ off (or on with nothing to change) leaves what the encoder
    /// gets bit for bit as without one, for every input and encoder format
    #[test]
    fn eq_off_is_bit_identical() {
        let flat = eq::EqHandle::default();
        flat.set(eq::EqSettings::new(true, &[dsp::EqBand::peaking(1000.0, 0.0, 1.0)]));
        let off = eq::EqHandle::default();
        off.set(eq::EqSettings::new(false, &[dsp::EqBand::peaking(1000.0, 12.0, 1.0)]));
        for sample in [SampleType::F32, SampleType::I16, SampleType::I32] {
            for (rate, channels) in [(44_100, 2), (48_000, 1), (96_000, 2)] {
                let input = InputFormat { sample_rate: rate, channels, sample };
                let audio = test_audio(input, 4800);
                for fmt in [PcmFormat::I16, PcmFormat::I32] {
                    let plain = encoded_through(&audio, input, fmt, None);
                    assert_eq!(plain, encoded_through(&audio, input, fmt, Some(off.clone())), "{input:?} {fmt:?}");
                    assert_eq!(plain, encoded_through(&audio, input, fmt, Some(flat.clone())), "{input:?} {fmt:?}");
                }
            }
        }
    }

    /// The matrix mixer at its defaults leaves stereo bit for bit as
    /// without it, for every input and encoder format; from 5.1 it brings
    /// the centre into both sides (the fronts alone leave it out), and its
    /// delay holds one side back
    #[test]
    fn matrix_mixer_at_the_encoder() {
        for sample in [SampleType::F32, SampleType::I16, SampleType::I32] {
            let input = InputFormat { sample_rate: 48_000, channels: 2, sample };
            let audio = test_audio(input, 4800);
            for fmt in [PcmFormat::I16, PcmFormat::I32] {
                let plain = encoded_through(&audio, input, fmt, None);
                let mixed = encoded_mixed(&audio, input, fmt, None, None, Some(mix::MixHandle::default()));
                assert_eq!(plain, mixed, "{sample:?} {fmt:?}");
            }
        }
        // 5.1: the centre only
        let input = InputFormat { sample_rate: 48_000, channels: 6, sample: SampleType::F32 };
        let mut centre = Vec::new();
        for n in 0..4800 {
            let x = ((n as f64 * 0.0613).sin() * 0.5) as f32;
            for c in 0..6 {
                centre.extend_from_slice(&(if c == 2 { x } else { 0.0 }).to_le_bytes());
            }
        }
        let peak = |out: &[i64], c: usize| out.as_chunks::<2>().0.iter().map(|f| f[c].abs()).max().unwrap();
        let plain = encoded_through(&centre, input, PcmFormat::I16, None);
        assert_eq!((peak(&plain, 0), peak(&plain, 1)), (0, 0));
        let h = mix::MixHandle::default();
        let mixed = encoded_mixed(&centre, input, PcmFormat::I16, None, None, Some(h.clone()));
        let (l, r) = (peak(&mixed, 0), peak(&mixed, 1));
        // -3 dB of 0.5 into each side (decorrelated stereo ±1 LSB TPDF dither)
        assert!(l > 10_000 && l < 13_000 && (l - r).abs() <= 2, "{l} {r}");
        // 10 ms on the left: its first 480 frames are silent
        let mut s = h.get();
        s.delay_ms[0] = 10.0;
        h.set(s);
        let delayed = encoded_mixed(&centre, input, PcmFormat::I16, None, None, Some(h));
        let head = |c: usize| delayed.as_chunks::<2>().0[..470].iter().map(|f| f[c].abs()).max().unwrap();
        assert_eq!(head(0), 0);
        assert!(head(1) > 1000);
    }

    /// Crossfeed off leaves the audio bit for bit as without it; on, a
    /// left-only signal reaches the right side and the left gets quieter
    #[test]
    fn crossfeed_at_the_encoder() {
        let off = crossfeed::CrossfeedHandle::default();
        for sample in [SampleType::F32, SampleType::I16] {
            let input = InputFormat { sample_rate: 48_000, channels: 2, sample };
            let audio = test_audio(input, 4800);
            for fmt in [PcmFormat::I16, PcmFormat::I32] {
                let plain = encoded_through(&audio, input, fmt, None);
                assert_eq!(plain, encoded_with(&audio, input, fmt, None, Some(off.clone())), "{input:?} {fmt:?}");
            }
        }
        let on = crossfeed::CrossfeedHandle::default();
        on.set(Some(crossfeed::CrossfeedSettings::DEFAULT));
        let input = InputFormat { sample_rate: 48_000, channels: 2, sample: SampleType::F32 };
        let mut left_only = Vec::new();
        for n in 0..9600 {
            let x = ((n as f64 * 2.0 * std::f64::consts::PI * 100.0 / 48_000.0).sin() * 0.5) as f32;
            left_only.extend_from_slice(&x.to_le_bytes());
            left_only.extend_from_slice(&0f32.to_le_bytes());
        }
        let out = encoded_with(&left_only, input, PcmFormat::I16, None, Some(on));
        let peak = |c: usize| out.as_chunks::<2>().0.iter().skip(4800).map(|f| f[c].abs()).max().unwrap();
        let (l, r) = (peak(0) as f64, peak(1) as f64);
        assert!(r > 0.0 && l < 0.5 * 32767.0);
        let feed = 20.0 * (l / r).log10();
        assert!((feed - 4.5).abs() < 0.5, "feed {feed:.2} dB");
    }

    /// Swap L/R off leaves the audio as it is; on, each frame's left and
    /// right trade places, for 16 and 32-bit encoders
    #[test]
    fn swapped_channels_at_the_encoder() {
        let input = InputFormat { sample_rate: 48_000, channels: 2, sample: SampleType::F32 };
        let audio = test_audio(input, 4800);
        let h = channels::ChannelsHandle::default();
        for fmt in [PcmFormat::I16, PcmFormat::I32] {
            let plain = encoded_through(&audio, input, fmt, None);
            h.set(channels::Channels::default());
            assert_eq!(plain, encoded_all(&audio, input, fmt, None, None, None, Some(h.clone())), "{fmt:?}");
            h.set(channels::Channels { swap: true, ..channels::Channels::default() });
            let swapped = encoded_all(&audio, input, fmt, None, None, None, Some(h.clone()));
            let back: Vec<i64> = swapped.as_chunks::<2>().0.iter().flat_map(|f| [f[1], f[0]]).collect();
            assert_eq!(plain, back, "{fmt:?}");
            assert_ne!(plain, swapped);
        }
    }

    /// What the encoder gets with one point at +1 dB against what it gets
    /// without the EQ, per frequency: the designed bell at the point, the
    /// preamp everywhere else, up to 19 kHz, for float and 16-bit capture,
    /// mono, stereo and 5.1
    #[test]
    fn eq_on_is_flat_away_from_its_point_at_the_encoder() {
        use std::f64::consts::PI;
        let freqs = [50.0f64, 200.0, 1000.0, 5000.0, 10_000.0, 15_000.0, 19_000.0];
        let band = [dsp::EqBand::peaking(1000.0, 1.0, 1.41)];
        for sample in [SampleType::F32, SampleType::I16] {
            for (rate, channels) in [(44_100u32, 2u16), (48_000, 1), (48_000, 2), (48_000, 6), (96_000, 2)] {
                let input = InputFormat { sample_rate: rate, channels, sample };
                let r = f64::from(rate);
                let frames = rate as usize;
                let mut audio = Vec::new();
                for n in 0..frames {
                    for c in 0..channels as usize {
                        let x: f64 = freqs
                            .iter()
                            .enumerate()
                            .map(|(k, f)| 0.05 * (2.0 * PI * f * n as f64 / r + (k + c) as f64).sin())
                            .sum();
                        match sample {
                            SampleType::F32 => audio.extend_from_slice(&(x as f32).to_le_bytes()),
                            _ => audio.extend_from_slice(&((x * 32767.0) as i16).to_le_bytes()),
                        }
                    }
                }
                let h = eq::EqHandle::default();
                h.set(eq::EqSettings::new(true, &band));
                let plain = encoded_through(&audio, input, PcmFormat::I16, None);
                let eqd = encoded_through(&audio, input, PcmFormat::I16, Some(h));
                // A fifth of a second once settled: every multiple of 5 Hz is its own bin
                let bin = |x: &[i64], c: usize, f: f64| {
                    let (mut re, mut im) = (0.0f64, 0.0f64);
                    for (n, s) in x.as_chunks::<2>().0.iter().enumerate().skip(frames / 2).take(frames / 5) {
                        let w = 2.0 * PI * f * n as f64 / r;
                        re += s[c] as f64 * w.cos();
                        im -= s[c] as f64 * w.sin();
                    }
                    re.hypot(im)
                };
                let preamp = -eq::max_boost_db(&band, r);
                for c in 0..2 {
                    for f in freqs {
                        let got = 20.0 * (bin(&eqd, c, f) / bin(&plain, c, f)).log10();
                        let want = dsp::biquad::eq_response_db(&band, f, r) + preamp;
                        assert!(
                            (got - want).abs() < 0.1,
                            "{sample:?} {rate} Hz {channels} ch: {got:+.3} dB at {f} Hz (designed {want:+.3}), channel {c}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn eq_on_changes_the_audio_and_stays_under_full_scale() {
        let input = InputFormat { sample_rate: 48_000, channels: 2, sample: SampleType::F32 };
        // Full scale
        let audio: Vec<u8> = (0..9600)
            .flat_map(|n| {
                let x = if (n / 20) % 2 == 0 { 1.0f32 } else { -1.0 };
                [x, -x]
            })
            .flat_map(f32::to_le_bytes)
            .collect();
        let h = eq::EqHandle::default();
        h.set(eq::EqSettings::new(true, &[dsp::EqBand::peaking(1200.0, 12.0, 1.0)]));
        let plain = encoded_through(&audio, input, PcmFormat::I16, None);
        let eqd = encoded_through(&audio, input, PcmFormat::I16, Some(h));
        assert_ne!(plain, eqd);
        // Allow +2 LSB headroom for ±1 LSB TPDF dither + round-to-nearest
        let ceiling = (dsp::dynamics::db_to_lin(eq::CEILING_DB) * 32767.0) as i64 + 2;
        assert!(eqd.iter().all(|v| v.abs() <= ceiling), "{:?}", eqd.iter().map(|v| v.abs()).max());
    }

    #[test]
    fn software_gain_is_bit_exact_at_unity_and_scales_cleanly() {
        let orig16 = [0i16, 12345, -23456, i16::MAX, i16::MIN];
        let orig32 = [0i32, 0x0040_0000 << 8, -(0x0020_0000 << 8), 0x7FFF_FF00u32 as i32];

        // Unity gain (1.0): 100% bit-exact zero-DSP passthrough
        let mut a16 = orig16;
        let mut a32 = orig32;
        apply_software_gain(&mut a16, &mut a32, 1.0);
        assert_eq!(a16, orig16);
        assert_eq!(a32, orig32);

        // Half gain (0.5): scales accurately and preserves 24-bit MSB alignment
        let mut h16 = orig16;
        let mut h32 = orig32;
        apply_software_gain(&mut h16, &mut h32, 0.5);
        assert_eq!(h16[1], 6173);
        assert_eq!(h16[2], -11728);
        assert_eq!(h32[1], 0x0020_0000 << 8);
        assert_eq!(h32[2], -(0x0010_0000 << 8));
        assert!(h32.iter().all(|s| s & 0xFF == 0), "24-bit MSB alignment broken: {h32:?}");

        // Zero gain: exact digital silence
        apply_software_gain(&mut h16, &mut h32, 0.0);
        assert_eq!(h16, [0; 5]);
        assert_eq!(h32, [0; 4]);
    }

    #[test]
    fn audible_signal_detector_ignores_silence_and_detects_real_audio() {
        let zero_f32: Vec<u8> = [0.0f32, -0.0, 0.0001, -0.0001].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert!(!has_audible_signal(&zero_f32, SampleType::F32));
        let live_f32: Vec<u8> = [0.0f32, 0.01].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert!(has_audible_signal(&live_f32, SampleType::F32));

        let zero_i16: Vec<u8> = [0i16, 4, -4].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert!(!has_audible_signal(&zero_i16, SampleType::I16));
        let live_i16: Vec<u8> = [0i16, 200].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert!(has_audible_signal(&live_i16, SampleType::I16));

        let zero_i32: Vec<u8> = [0i32, 1000, -1000].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert!(!has_audible_signal(&zero_i32, SampleType::I32));
        let live_i32: Vec<u8> = [0i32, 20_000_000].iter().flat_map(|s| s.to_le_bytes()).collect();
        assert!(has_audible_signal(&live_i32, SampleType::I32));
    }
}
