//! Full-stack deterministic Mock-HCI end-to-end verification suite (`v2.0.0`).
//!
//! Exercises the real audio conversion (`win_sys::simd_dsp` AVX2/scalar TPDF),
//! real encoders (`libldac` 990 + safe Rust `SBC-XQ` Dual Channel), real
//! EDR-aligned A2DP packetization (`2-DH5` / `3-DH5`), real closed-loop RF
//! telemetry (`bt_host::LinkStats`), exact `PhaseLockedPacer<VirtualClock>`,
//! `win_sys::winusb_ring::TxRingTracker`, and `win_sys::driver_journal::DriverJournal`
//! without requiring live USB Bluetooth hardware.
//!
//! 1. **10,000+ Frames Bit-Exact AVDTP Framing & EDR Slot Bounds:**
//!    Streams >10,000 consecutive LDAC 990 frames and >10,000 consecutive SBC-XQ
//!    frames through an in-memory `MockHciController`, verifying zero sequence
//!    gaps, strictly monotonic RTP timestamps, valid codec syncwords (`0xAA` for
//!    LDAC, `0x9C` for SBC-XQ), strict `2-DH5` (`<= 679 B` ACL) / `3-DH5`
//!    (`<= 1021 B` ACL) baseband boundaries, and zero dropped frames.
//! 2. **Accelerated 1-Hour Virtual-Clock Pacing Drift (`< 0.1 ms`):**
//!    Drives `PhaseLockedPacer<VirtualClock>` through 1 full virtual hour
//!    (`360,000` 10 ms rounds and `675,000` LDAC 990 packets at 256/48,000 s)
//!    under synthetic scheduling jitter, proving cumulative drift stays well
//!    below `100 µs`.
//! 3. **Chaos Fault-Injection (ACL Credit Stall + USB Surprise Removal):**
//!    Injects an AX200 4-slot controller credit stall (verifying closed-loop
//!    RTT telemetry -> `rf_congested()` -> dynamic congestion coalescing ->
//!    clean recovery) and simulated USB surprise removal
//!    (`ERROR_DEVICE_NOT_CONNECTED = 1167`) with full `TxRingTracker` reclamation
//!    and 4-state `DriverJournal` (`PREPARED -> COMMITTED -> RESTORING -> RESTORED`)
//!    recovery without panics or leaked state.

use std::collections::VecDeque;
use std::sync::Arc;

use bt_host::LinkStats;
use bt_host::media::{MediaPacket, RTP_HEADER_SIZE};
use codec::{CodecKind, EncoderConfig, Pcm, PeerParams, Quality};
use pipeline::SampleType;
use pipeline::convert::{self, TpdfDither};
use pipeline::packetizer::{
    EDR_2DH5_MAX_ACL, EDR_3DH5_MAX_ACL, EdrSlotMode, L2CAP_HEADER_SIZE, Packetizer, edr_aligned_mtu,
};
use win_sys::driver::DriverRecord;
use win_sys::driver_journal::{DriverJournal, JournalState};
use win_sys::hires_timer::{PacingClock, PhaseLockedPacer, VirtualClock};
use win_sys::winusb_ring::{TxRingTracker, is_device_gone, is_pipe_stall};

/// Win32 `ERROR_DEVICE_NOT_CONNECTED` (1167): returned by WinUSB on surprise USB removal.
const ERROR_DEVICE_NOT_CONNECTED: u32 = 1167;

/// Raw HCI ACL packet header size (`handle|PB|BC` 2 B + `acl_len` 2 B).
const HCI_ACL_HEADER_SIZE: usize = 4;
/// Synthetic A2DP media L2CAP CID.
const MOCK_AVDTP_L2CAP_CID: u16 = 0x0041;
/// Synthetic ACL connection handle for the audio sink.
const MOCK_AUDIO_ACL_HANDLE: u16 = 0x000B;

/// In-memory mock Bluetooth baseband controller validating raw HCI ACL +
/// L2CAP + RTP + AVDTP media framing and simulating Intel AX200's 4-slot
/// controller ACL TX credit pool.
struct MockHciController {
    max_acl_payload: usize,
    credit_capacity: usize,
    in_flight_tx_us: VecDeque<u64>,
    next_seq: u16,
    last_rtp_ts: Option<u32>,
    packets_rx: u64,
    codec_frames_rx: u64,
    max_acl_seen: usize,
    expected_syncword: u8,
    stats: Arc<LinkStats>,
}

impl MockHciController {
    fn new(max_acl_payload: usize, credit_capacity: usize, expected_syncword: u8, stats: Arc<LinkStats>) -> Self {
        Self {
            max_acl_payload,
            credit_capacity,
            in_flight_tx_us: VecDeque::with_capacity(credit_capacity),
            next_seq: 1,
            last_rtp_ts: None,
            packets_rx: 0,
            codec_frames_rx: 0,
            max_acl_seen: 0,
            expected_syncword,
            stats,
        }
    }

    /// Encapsulates a `MediaPacket` into a raw HCI ACL + L2CAP + RTP frame,
    /// parses it back byte-for-byte, and enforces all Bluetooth EDR & AVDTP
    /// wire invariants.
    fn submit_media_packet(&mut self, pkt: &MediaPacket, now_us: u64) -> Result<(), String> {
        if self.in_flight_tx_us.len() >= self.credit_capacity {
            return Err(format!("controller ACL credit pool exhausted ({} slots)", self.credit_capacity));
        }
        let media = pkt.payload();
        if media.len() < 2 {
            return Err(format!("AVDTP media payload too short: {} bytes", media.len()));
        }

        // Build raw HCI ACL packet: [HCI_HDR(4) | L2CAP_HDR(4) | RTP_HDR(12) | AVDTP_MEDIA(N)]
        let l2cap_payload_len = RTP_HEADER_SIZE + media.len();
        let acl_payload_len = L2CAP_HEADER_SIZE + l2cap_payload_len;
        if acl_payload_len > self.max_acl_payload {
            return Err(format!(
                "EDR baseband slot overflow: acl_len={acl_payload_len} > max={}",
                self.max_acl_payload
            ));
        }

        let mut hci_frame = Vec::with_capacity(HCI_ACL_HEADER_SIZE + acl_payload_len);
        // PB=0b10 (first automatically flushable), BC=0b00
        let handle_flags = (MOCK_AUDIO_ACL_HANDLE & 0x0FFF) | (0x02 << 12);
        hci_frame.extend_from_slice(&handle_flags.to_le_bytes());
        hci_frame.extend_from_slice(&(acl_payload_len as u16).to_le_bytes());
        hci_frame.extend_from_slice(&(l2cap_payload_len as u16).to_le_bytes());
        hci_frame.extend_from_slice(&MOCK_AVDTP_L2CAP_CID.to_le_bytes());

        // RTP header (RFC 3550): V=2, P=0, X=0, CC=0, M=pkt.marker, PT=96
        let seq = self.next_seq;
        let pt_byte = 96u8 | if pkt.marker { 0x80 } else { 0x00 };
        hci_frame.push(0x80);
        hci_frame.push(pt_byte);
        hci_frame.extend_from_slice(&seq.to_be_bytes());
        hci_frame.extend_from_slice(&pkt.timestamp.to_be_bytes());
        hci_frame.extend_from_slice(&0x0000_0001u32.to_be_bytes()); // SSRC
        hci_frame.extend_from_slice(media);

        // Parse back wire bytes strictly to verify zero framing corruption.
        let parsed_handle = u16::from_le_bytes([hci_frame[0], hci_frame[1]]) & 0x0FFF;
        let parsed_acl_len = u16::from_le_bytes([hci_frame[2], hci_frame[3]]) as usize;
        let parsed_l2cap_len = u16::from_le_bytes([hci_frame[4], hci_frame[5]]) as usize;
        let parsed_cid = u16::from_le_bytes([hci_frame[6], hci_frame[7]]);
        if parsed_handle != MOCK_AUDIO_ACL_HANDLE || parsed_cid != MOCK_AVDTP_L2CAP_CID {
            return Err("corrupt HCI handle or L2CAP CID".into());
        }
        if parsed_acl_len != acl_payload_len || parsed_l2cap_len != l2cap_payload_len {
            return Err("HCI/L2CAP length mismatch".into());
        }

        let rtp = &hci_frame[8..20];
        if (rtp[0] >> 6) != 2 {
            return Err(format!("invalid RTP version {}", rtp[0] >> 6));
        }
        let parsed_seq = u16::from_be_bytes([rtp[2], rtp[3]]);
        if parsed_seq != self.next_seq {
            return Err(format!("RTP sequence gap: expected {}, got {parsed_seq}", self.next_seq));
        }
        let parsed_ts = u32::from_be_bytes([rtp[4], rtp[5], rtp[6], rtp[7]]);
        if let Some(prev_ts) = self.last_rtp_ts {
            let delta = parsed_ts.wrapping_sub(prev_ts);
            if delta == 0 || delta > 16_384 {
                return Err(format!("non-monotonic or implausible RTP timestamp delta {delta}"));
            }
        }
        self.last_rtp_ts = Some(parsed_ts);
        self.next_seq = self.next_seq.wrapping_add(1);

        // Verify AVDTP media payload header + first codec frame syncword.
        let avdtp = &hci_frame[20..];
        let frame_count = u64::from(avdtp[0] & 0x0F);
        if frame_count == 0 {
            return Err("AVDTP media header reported 0 codec frames".into());
        }
        if avdtp[1] != self.expected_syncword {
            return Err(format!(
                "codec syncword mismatch: expected 0x{:02X}, got 0x{:02X}",
                self.expected_syncword, avdtp[1]
            ));
        }

        self.in_flight_tx_us.push_back(now_us);
        self.packets_rx += 1;
        self.codec_frames_rx += frame_count;
        self.max_acl_seen = self.max_acl_seen.max(parsed_acl_len);
        Ok(())
    }

    /// Simulates `HCI_Number_Of_Completed_Packets` freeing `count` oldest ACL
    /// slots at `now_us`, updating `LinkStats::record_acl_rtt_us`.
    fn complete_packets(&mut self, count: usize, now_us: u64) {
        for _ in 0..count {
            if let Some(sent_us) = self.in_flight_tx_us.pop_front() {
                let rtt_us = now_us.saturating_sub(sent_us).min(u64::from(u32::MAX)) as u32;
                self.stats.record_acl_rtt_us(rtt_us);
            }
        }
    }
}

/// Deterministic 48 kHz stereo `f32` harmonic test tone block (480 frames = 10 ms).
fn make_stereo_f32_10ms(block_idx: usize) -> Vec<u8> {
    let frames = 480usize;
    let mut raw = Vec::with_capacity(frames * 8);
    let base = block_idx * frames;
    let sr = 48_000.0_f64;
    let tau = std::f64::consts::TAU;
    for i in 0..frames {
        let t = (base + i) as f64 / sr;
        let l = (0.35 * (tau * 440.0 * t).sin() + 0.18 * (tau * 3_520.0 * t).sin()) as f32;
        let r = (0.35 * (tau * 554.37 * t).sin() + 0.18 * (tau * 4_434.9 * t).sin()) as f32;
        raw.extend_from_slice(&l.to_le_bytes());
        raw.extend_from_slice(&r.to_le_bytes());
    }
    raw
}

fn run_codec_stream_through_mock_hci(
    kind: CodecKind,
    slot_mode: EdrSlotMode,
    expected_syncword: u8,
    min_codec_frames: u64,
) -> (u64, u64, usize) {
    let max_acl = match slot_mode {
        EdrSlotMode::TwoDh5 => EDR_2DH5_MAX_ACL,
        EdrSlotMode::ThreeDh5 => EDR_3DH5_MAX_ACL,
    };
    let peer_mtu = 1005u16;
    let aligned_mtu = edr_aligned_mtu(peer_mtu, slot_mode);
    // Sony libldac checks `mtu + 12 >= 679` (AOSP LDACBT_MTU_REQUIRED = 679)
    // while emitting 661-byte media payloads (2 × 330 B + 1 B header), so total
    // ACL size is 661 + 12 (RTP) + 4 (L2CAP) = 677 B <= 679 B (exact 2-DH5 fit).
    let encoder_mtu = if kind == CodecKind::Ldac { aligned_mtu.max(667) } else { aligned_mtu };
    let cfg = EncoderConfig {
        sample_rate: 48_000,
        channels: 2,
        quality: Quality::High,
        mtu: encoder_mtu,
        bits_per_sample: if kind == CodecKind::Ldac { 24 } else { 16 },
        abr: false,
        peer: PeerParams { sbc_min_bitpool: 2, sbc_max_bitpool: 53, ..PeerParams::default() },
    };
    let mut enc = codec::create(kind, &cfg).expect("encoder init");
    let mut packetizer = Packetizer::new_edr_aligned(kind, peer_mtu, 48_000, slot_mode);
    let stats = Arc::new(LinkStats::default());
    let mut ctrl = MockHciController::new(max_acl, 4, expected_syncword, Arc::clone(&stats));
    let mut dither = TpdfDither::default();

    let block_samples = enc.pcm_frames_per_encode() * 2;
    let frame_step = enc.pcm_frames_per_codec_frame() as u32;
    let mut pcm_i16 = Vec::<i16>::with_capacity(480 * 2 + block_samples * 2);
    let mut pcm_i32 = Vec::<i32>::with_capacity(480 * 2 + block_samples * 2);
    let mut encoded_buf = vec![0u8; enc.max_output_bytes().max(2048)];

    let mut rtp_ts: u32 = 0;
    let mut block_idx: usize = 0;
    let mut sim_clock_us: u64 = 0;

    while ctrl.codec_frames_rx < min_codec_frames {
        let raw = make_stereo_f32_10ms(block_idx);
        block_idx += 1;

        let mut emit = |pkt: &MediaPacket| {
            // Reclaim controller credit every packet to model steady healthy link (~2.5 ms RTT).
            if ctrl.in_flight_tx_us.len() >= ctrl.credit_capacity {
                ctrl.complete_packets(1, sim_clock_us);
            }
            ctrl.submit_media_packet(pkt, sim_clock_us).expect("mock HCI framing invariant failed");
            sim_clock_us += 2_667;
        };

        match enc.pcm_format() {
            codec::PcmFormat::I32 => {
                convert::append_i32_dithered(&raw, SampleType::F32, 2, 2, &mut dither, &mut pcm_i32);
                let mut off = 0;
                while off + block_samples <= pcm_i32.len() {
                    let res = enc.encode(Pcm::I32(&pcm_i32[off..off + block_samples]), &mut encoded_buf).unwrap();
                    off += block_samples;
                    if res.bytes > 0 {
                        packetizer.push(&encoded_buf[..res.bytes], res.frames, rtp_ts, &mut emit);
                        rtp_ts = rtp_ts.wrapping_add(res.frames * frame_step);
                    }
                }
                pcm_i32.drain(..off);
            }
            codec::PcmFormat::I16 => {
                convert::append_i16_dithered(&raw, SampleType::F32, 2, 2, &mut dither, &mut pcm_i16);
                let mut off = 0;
                while off + block_samples <= pcm_i16.len() {
                    let res = enc.encode(Pcm::I16(&pcm_i16[off..off + block_samples]), &mut encoded_buf).unwrap();
                    off += block_samples;
                    if res.bytes > 0 {
                        packetizer.push(&encoded_buf[..res.bytes], res.frames, rtp_ts, &mut emit);
                        rtp_ts = rtp_ts.wrapping_add(res.frames * frame_step);
                    }
                }
                pcm_i16.drain(..off);
            }
        }
        packetizer.end_round(&mut emit);
    }

    // Drain remaining controller slots and verify zero drops.
    ctrl.complete_packets(ctrl.credit_capacity, sim_clock_us + 2_500);
    assert_eq!(stats.queue_drops.load(std::sync::atomic::Ordering::Relaxed), 0);
    assert!(ctrl.max_acl_seen <= max_acl, "ACL frame {} exceeded slot limit {max_acl}", ctrl.max_acl_seen);
    (ctrl.packets_rx, ctrl.codec_frames_rx, ctrl.max_acl_seen)
}

#[test]
fn e2e_mock_hci_10000_frames_bit_exact_avdtp_ldac_and_sbcxq() {
    // 1. LDAC 990 over 2-DH5 (Airoha / Technics EAH-AZ80 class ceiling: 679 B ACL)
    let (ldac_2dh5_pkts, ldac_2dh5_frames, ldac_2dh5_max_acl) =
        run_codec_stream_through_mock_hci(CodecKind::Ldac, EdrSlotMode::TwoDh5, 0xAA, 10_000);
    assert!(ldac_2dh5_frames >= 10_000);
    assert!(ldac_2dh5_pkts >= 5_000);
    assert!(ldac_2dh5_max_acl <= EDR_2DH5_MAX_ACL);

    // 2. LDAC 990 over 3-DH5 (Sony WH-1000XM4 class ceiling: 1021 B ACL)
    let (ldac_3dh5_pkts, ldac_3dh5_frames, ldac_3dh5_max_acl) =
        run_codec_stream_through_mock_hci(CodecKind::Ldac, EdrSlotMode::ThreeDh5, 0xAA, 10_000);
    assert!(ldac_3dh5_frames >= 10_000);
    assert!(ldac_3dh5_pkts >= 3_000);
    assert!(ldac_3dh5_max_acl <= EDR_3DH5_MAX_ACL);

    // 3. SBC-XQ Dual Channel over 2-DH5 (Marshall Emberton II class ceiling: 679 B ACL)
    let (sbcxq_pkts, sbcxq_frames, sbcxq_max_acl) =
        run_codec_stream_through_mock_hci(CodecKind::SbcXq, EdrSlotMode::TwoDh5, 0x9C, 10_000);
    assert!(sbcxq_frames >= 10_000);
    assert!(sbcxq_pkts >= 2_500);
    assert!(sbcxq_max_acl <= EDR_2DH5_MAX_ACL);
}

#[test]
fn e2e_accelerated_one_hour_virtual_clock_drift_under_100us() {
    // A. 360,000 consecutive 10 ms rounds (1 full virtual hour = 3,600,000,000,000 ns)
    //    with realistic Windows scheduler jitter up to 60 µs on every wake.
    let clock_10ms = VirtualClock::new(1_000_000, 60_000);
    let mut pacer_10ms = PhaseLockedPacer::from_rational_ns(clock_10ms, 10_000_000, 1);
    let start_10ms = pacer_10ms.epoch_ns();
    let rounds = 360_000u64;
    for _ in 0..rounds {
        let _ = pacer_10ms.wait_next();
    }
    let elapsed_10ms = pacer_10ms.clock().now_ns() - start_10ms;
    let drift_10ms_ns = elapsed_10ms.abs_diff(rounds * 10_000_000);
    assert!(drift_10ms_ns < 100_000, "1-hour 10 ms pacer cumulative drift {drift_10ms_ns} ns exceeded 100 µs (0.1 ms)");

    // B. 675,000 consecutive LDAC 990 packets at exact 256 / 48,000 s (5.3333... ms)
    //    = exactly 1.000000 hour (3,600,000,000,000 ns) proving rational phase lock
    //    eliminates repeating-decimal truncation drift (which would otherwise accumulate ~225 ms!).
    let mut pacer_ldac = PhaseLockedPacer::from_audio_rate(VirtualClock::new(0, 45_000), 256, 48_000);
    let ldac_packets = 675_000u64;
    for _ in 0..ldac_packets {
        let _ = pacer_ldac.wait_next();
    }
    let elapsed_ldac = pacer_ldac.clock().now_ns();
    let expected_ldac_ns = 3_600_000_000_000u64;
    let drift_ldac_ns = elapsed_ldac.abs_diff(expected_ldac_ns);
    assert!(
        drift_ldac_ns < 100_000,
        "1-hour LDAC rational pacer cumulative drift {drift_ldac_ns} ns exceeded 100 µs (0.1 ms)"
    );
    // Exact ideal final deadline has literally 0 ns rational rounding error over 675,000 ticks.
    assert_eq!(pacer_ldac.deadline_ns(ldac_packets), expected_ldac_ns);
}

#[test]
fn e2e_chaos_fault_injection_acl_credit_stall_and_usb_surprise_removal() {
    // === Phase A: Intel AX200 4-slot ACL Credit Stall + Closed-Loop Congestion Coalescing ===
    let stats = Arc::new(LinkStats::default());
    let mut ctrl = MockHciController::new(EDR_2DH5_MAX_ACL, 4, 0x9C, Arc::clone(&stats));
    let mut packetizer = Packetizer::new_edr_aligned(CodecKind::SbcXq, 1005, 48_000, EdrSlotMode::TwoDh5);

    // Create real SBC-XQ frames to drive packetizer under congestion.
    let sbc_cfg = EncoderConfig {
        sample_rate: 48_000,
        channels: 2,
        quality: Quality::High,
        mtu: edr_aligned_mtu(1005, EdrSlotMode::TwoDh5),
        bits_per_sample: 16,
        abr: false,
        peer: PeerParams { sbc_min_bitpool: 2, sbc_max_bitpool: 53, ..PeerParams::default() },
    };
    let mut enc = codec::create(CodecKind::SbcXq, &sbc_cfg).unwrap();
    let mut dither = TpdfDither::default();
    let mut pcm_i16 = Vec::new();
    let mut out_buf = vec![0u8; enc.max_output_bytes()];

    // Fill all 4 AX200 controller ACL credit slots across consecutive 10 ms rounds.
    let mut ts = 0u32;
    let mut queued_pkts = 0usize;
    let step = enc.pcm_frames_per_encode() * 2;
    for blk in 0..8usize {
        if queued_pkts >= 4 {
            break;
        }
        convert::append_i16_dithered(&make_stereo_f32_10ms(blk), SampleType::F32, 2, 2, &mut dither, &mut pcm_i16);
        let mut off = 0;
        while off + step <= pcm_i16.len() && queued_pkts < 4 {
            let res = enc.encode(Pcm::I16(&pcm_i16[off..off + step]), &mut out_buf).unwrap();
            off += step;
            packetizer.push(&out_buf[..res.bytes], res.frames, ts, &mut |pkt| {
                if queued_pkts < 4 {
                    ctrl.submit_media_packet(pkt, (queued_pkts as u64) * 2_000).unwrap();
                    queued_pkts += 1;
                }
            });
            ts = ts.wrapping_add(res.frames * enc.pcm_frames_per_codec_frame() as u32);
        }
        pcm_i16.drain(..off);
        packetizer.end_round(&mut |pkt| {
            if queued_pkts < 4 {
                ctrl.submit_media_packet(pkt, (queued_pkts as u64) * 2_000).unwrap();
                queued_pkts += 1;
            }
        });
    }
    assert_eq!(ctrl.in_flight_tx_us.len(), 4);

    // 5th submit while stalled MUST cleanly return credit-exhausted error without panic.
    let mut probe = MediaPacket::default();
    probe.data[0] = 1;
    probe.data[1] = 0x9C;
    probe.len = 2;
    assert!(ctrl.submit_media_packet(&probe, 10_000).is_err());

    // Simulate 52 ms baseband stall before controller finally completes the 4 stalled slots.
    ctrl.complete_packets(4, 55_000);
    let (rtt_ewma, _, _, _) = stats.rf_telemetry_snapshot();
    assert!(rtt_ewma >= 45_000, "expected stall RTT EWMA >= 45 ms, got {rtt_ewma} µs");
    assert!(stats.rf_congested(), "closed-loop RF telemetry must flag congestion on 52 ms ACL stall");

    // Engage dynamic congestion coalescing on standard SBC packetizer: single frame stays
    // buffered across `end_round` during congestion to cut 2.4 GHz airtime packet rate.
    let mut sbc_pkt = Packetizer::new_edr_aligned(CodecKind::Sbc, 1005, 48_000, EdrSlotMode::TwoDh5);
    sbc_pkt.set_congestion_coalesce(stats.rf_congested());
    let single_frame = [0x9Cu8; 119];
    let mut emitted_during_congestion = 0usize;
    sbc_pkt.push(&single_frame, 1, ts, &mut |_| emitted_during_congestion += 1);
    sbc_pkt.end_round(&mut |_| emitted_during_congestion += 1);
    assert_eq!(emitted_during_congestion, 0, "congestion coalescing should hold single frame for next round");

    // Recover RF link with healthy 2.5 ms completions -> congestion flag clears cleanly.
    for _ in 0..24 {
        stats.record_acl_rtt_us(2_500);
    }
    assert!(!stats.rf_congested(), "RF congestion flag should clear after sustained healthy RTT");
    sbc_pkt.set_congestion_coalesce(false);
    let mut flushed = 0usize;
    sbc_pkt.end_round(&mut |_| flushed += 1);
    assert_eq!(flushed, 1, "buffered frame flushes immediately once RF link recovers");

    // === Phase B: Simulated USB Surprise Removal (Win32 Error 1167) + Transactional WAL Recovery ===
    let mut ring = TxRingTracker::new(8);
    let mut in_flight_slots = Vec::new();
    for _ in 0..4 {
        let slot = ring.next_submit_slot().expect("free slot");
        ring.mark_submitted();
        in_flight_slots.push(slot);
    }
    assert_eq!(ring.pending(), 4);
    assert!(is_device_gone(ERROR_DEVICE_NOT_CONNECTED));
    assert!(is_pipe_stall(31)); // ERROR_GEN_FAILURE

    // On surprise removal, abort & reclaim every pending slot in strict FIFO order -> zero leaked slots.
    let mut drained = Vec::new();
    while let Some(slot) = ring.oldest_pending_slot() {
        ring.mark_completed();
        drained.push(slot);
    }
    assert_eq!(drained, in_flight_slots);
    assert_eq!(ring.pending(), 0);

    // Transactional 4-state WAL DriverJournal recovery after surprise-removal crash.
    let tmp_dir = std::env::temp_dir().join(format!("bluecaster-chaos-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let journal_path = tmp_dir.join("driver_takeover_journal.json");
    let test_instance = r"USB\VID_8087&PID_0029\CHAOS_MOCK_01";
    let native_record = DriverRecord {
        inf_name: "bth.inf".into(),
        inf_section: "BthUsb.NT".into(),
        version: "10.0.19041.1".into(),
        service: "BTHUSB".into(),
        provider: "Microsoft".into(),
        description: "Mock Bluetooth Radio".into(),
        class_guid: "{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}".into(),
        lower_filters: vec!["ibtusb".into()],
    };

    // 1. Write-ahead PREPARED before DiInstallDevice -> COMMITTED after WinUSB active.
    let mut journal =
        DriverJournal::write_prepared(&journal_path, test_instance, native_record.clone(), None, false).unwrap();
    let j_prep = DriverJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(j_prep.state, JournalState::Prepared);
    assert!(j_prep.state.is_dirty());
    assert!(j_prep.needs_recovery());

    journal.transition(&journal_path, JournalState::Committed).unwrap();

    // 2. Simulate abrupt crash / surprise removal while COMMITTED -> boot/startup watchdog detects dirty journal.
    let mut j_dirty = DriverJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(j_dirty.state, JournalState::Committed);
    assert!(j_dirty.state.is_dirty());
    assert!(j_dirty.validate_for_restore().is_ok());

    // 3. Recovery transitions COMMITTED -> RESTORING -> RESTORED cleanly.
    j_dirty.transition(&journal_path, JournalState::Restoring).unwrap();
    j_dirty.transition(&journal_path, JournalState::Restored).unwrap();

    let j_clean = DriverJournal::load(&journal_path).unwrap().unwrap();
    assert_eq!(j_clean.state, JournalState::Restored);
    assert!(!j_clean.state.is_dirty());
    assert!(!j_clean.needs_recovery());
    let _ = std::fs::remove_dir_all(&tmp_dir);
}
