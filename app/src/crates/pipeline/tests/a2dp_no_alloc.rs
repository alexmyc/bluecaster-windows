//! The A2DP hot path allocates nothing per audio round once a stream is
//! running: sample conversion (including 16-bit TPDF dithering for SBC-XQ and
//! AAC, and bit-transparent 24-bit MSB scaling for LDAC 990), codec encoding,
//! and A2DP media packetization. Counted by a per-thread global allocator so
//! the test harness's own threads do not count.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use bt_host::media::MediaPacket;
use codec::{CodecKind, EncoderConfig, Pcm, Quality};
use pipeline::SampleType;
use pipeline::convert::{self, TpdfDither};
use pipeline::packetizer::Packetizer;

struct Counting;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

fn count() {
    if COUNTING.with(Cell::get) {
        ALLOCATIONS.with(|a| a.set(a.get() + 1));
    }
}

// SAFETY: forwards to the system allocator; the counting touches only
// const-initialized thread locals (no allocation, no reentrancy).
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: same contract as the caller's.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        count();
        // SAFETY: same contract as the caller's.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: same contract as the caller's.
        unsafe { System.dealloc(ptr, layout) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

fn allocations_in(f: impl FnOnce()) -> u64 {
    ALLOCATIONS.with(|a| a.set(0));
    COUNTING.with(|c| c.set(true));
    f();
    COUNTING.with(|c| c.set(false));
    ALLOCATIONS.with(Cell::get)
}

/// 10 ms of stereo float32 capture at 48 kHz (480 frames = 3,840 bytes).
fn stereo_f32_block(block_index: usize) -> Vec<u8> {
    let frames = 480usize;
    let mut out = Vec::with_capacity(frames * 2 * 4);
    let base = block_index * frames;
    for i in 0..frames {
        let t = (base + i) as f32 / 48_000.0;
        let l = (t * 440.0 * std::f32::consts::TAU).sin() * 0.45;
        let r = (t * 660.0 * std::f32::consts::TAU).sin() * 0.45;
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
    }
    out
}

#[test]
fn a2dp_ldac_990_hot_loop_does_not_allocate() {
    let cfg = EncoderConfig {
        sample_rate: 48_000,
        channels: 2,
        quality: Quality::High,
        mtu: 667,
        bits_per_sample: 24,
        abr: false,
        peer: Default::default(),
    };
    let mut enc = codec::create(CodecKind::Ldac, &cfg).expect("LDAC encoder");
    let mut packetizer = Packetizer::new(CodecKind::Ldac, cfg.mtu, cfg.sample_rate);
    let block_samples = enc.pcm_frames_per_encode() * 2;
    let frame_step = enc.pcm_frames_per_codec_frame() as u32;

    let mut pcm_i32 = Vec::<i32>::with_capacity(480 * 2 + block_samples * 2);
    let mut out_buf = vec![0u8; enc.max_output_bytes()];
    let mut dither = TpdfDither::default();
    let blocks: Vec<Vec<u8>> = (0..320).map(stereo_f32_block).collect();
    let mut ts: u32 = 0;

    let mut run_round = |raw: &[u8]| -> (u64, usize) {
        let mut round_pkts = 0u64;
        let mut round_bytes = 0usize;
        convert::append_i32_dithered(raw, SampleType::F32, 2, 2, &mut dither, &mut pcm_i32);
        let mut off = 0usize;
        let mut send = |pkt: &MediaPacket| {
            round_pkts += 1;
            round_bytes += usize::from(pkt.len);
        };
        while off + block_samples <= pcm_i32.len() {
            let encoded = enc.encode(Pcm::I32(&pcm_i32[off..off + block_samples]), &mut out_buf).unwrap();
            off += block_samples;
            if encoded.bytes > 0 {
                packetizer.push(&out_buf[..encoded.bytes], encoded.frames, ts, &mut send);
                ts = ts.wrapping_add(encoded.frames * frame_step);
            }
        }
        pcm_i32.drain(..off);
        packetizer.end_round(&mut send);
        (round_pkts, round_bytes)
    };

    for block in &blocks[..20] {
        let _ = run_round(block);
    }

    let mut measured_packets = 0u64;
    let mut measured_bytes = 0usize;
    let allocations = allocations_in(|| {
        for block in &blocks[20..] {
            let (p, b) = run_round(block);
            measured_packets += p;
            measured_bytes += b;
        }
    });

    assert_eq!(allocations, 0, "LDAC 990 A2DP hot loop allocated {allocations} times in 300 rounds");
    assert!(measured_packets > 200, "expected >200 LDAC packets, got {measured_packets}");
    assert!(measured_bytes > 100_000, "expected >100 KB LDAC payload, got {measured_bytes}");
}

#[test]
fn a2dp_sbc_xq_dithered_hot_loop_does_not_allocate() {
    let cfg = EncoderConfig {
        sample_rate: 48_000,
        channels: 2,
        quality: Quality::High,
        mtu: 660,
        bits_per_sample: 16,
        abr: false,
        peer: Default::default(),
    };
    let mut enc = codec::create(CodecKind::SbcXq, &cfg).expect("SBC-XQ encoder");
    let mut packetizer = Packetizer::new(CodecKind::SbcXq, cfg.mtu, cfg.sample_rate);
    let mut dither = TpdfDither::default();
    let block_samples = enc.pcm_frames_per_encode() * 2;
    let frame_step = enc.pcm_frames_per_codec_frame() as u32;

    let mut pcm_i16 = Vec::<i16>::with_capacity(480 * 2 + block_samples * 2);
    let mut out_buf = vec![0u8; enc.max_output_bytes()];
    let blocks: Vec<Vec<u8>> = (0..320).map(stereo_f32_block).collect();
    let mut ts: u32 = 0;

    let mut run_round = |raw: &[u8]| -> (u64, usize) {
        let mut round_pkts = 0u64;
        let mut round_bytes = 0usize;
        convert::append_i16_dithered(raw, SampleType::F32, 2, 2, &mut dither, &mut pcm_i16);
        let mut off = 0usize;
        let mut send = |pkt: &MediaPacket| {
            round_pkts += 1;
            round_bytes += usize::from(pkt.len);
        };
        while off + block_samples <= pcm_i16.len() {
            let encoded = enc.encode(Pcm::I16(&pcm_i16[off..off + block_samples]), &mut out_buf).unwrap();
            off += block_samples;
            if encoded.bytes > 0 {
                packetizer.push(&out_buf[..encoded.bytes], encoded.frames, ts, &mut send);
                ts = ts.wrapping_add(encoded.frames * frame_step);
            }
        }
        pcm_i16.drain(..off);
        packetizer.end_round(&mut send);
        (round_pkts, round_bytes)
    };

    for block in &blocks[..20] {
        let _ = run_round(block);
    }

    let mut measured_packets = 0u64;
    let mut measured_bytes = 0usize;
    let allocations = allocations_in(|| {
        for block in &blocks[20..] {
            let (p, b) = run_round(block);
            measured_packets += p;
            measured_bytes += b;
        }
    });

    assert_eq!(allocations, 0, "SBC-XQ + TPDF dither A2DP hot loop allocated {allocations} times in 300 rounds");
    assert!(measured_packets > 300, "expected >300 SBC-XQ packets, got {measured_packets}");
    assert!(measured_bytes > 150_000, "expected >150 KB SBC-XQ payload, got {measured_bytes}");
}

#[test]
fn a2dp_aac_vbr5_dithered_hot_loop_does_not_allocate() {
    let cfg = EncoderConfig {
        sample_rate: 48_000,
        channels: 2,
        quality: Quality::High,
        mtu: 660,
        bits_per_sample: 16,
        abr: false,
        peer: Default::default(),
    };
    let mut enc = codec::create(CodecKind::Aac, &cfg).expect("AAC encoder");
    let mut packetizer = Packetizer::new(CodecKind::Aac, cfg.mtu, cfg.sample_rate);
    let mut dither = TpdfDither::default();
    let block_samples = enc.pcm_frames_per_encode() * 2;
    let frame_step = enc.pcm_frames_per_codec_frame() as u32;

    let mut pcm_i16 = Vec::<i16>::with_capacity(480 * 2 + block_samples * 2);
    let mut out_buf = vec![0u8; enc.max_output_bytes()];
    let blocks: Vec<Vec<u8>> = (0..320).map(stereo_f32_block).collect();
    let mut ts: u32 = 0;

    let mut run_round = |raw: &[u8]| -> (u64, usize) {
        let mut round_pkts = 0u64;
        let mut round_bytes = 0usize;
        convert::append_i16_dithered(raw, SampleType::F32, 2, 2, &mut dither, &mut pcm_i16);
        let mut off = 0usize;
        let mut send = |pkt: &MediaPacket| {
            round_pkts += 1;
            round_bytes += usize::from(pkt.len);
        };
        while off + block_samples <= pcm_i16.len() {
            let encoded = enc.encode(Pcm::I16(&pcm_i16[off..off + block_samples]), &mut out_buf).unwrap();
            off += block_samples;
            if encoded.bytes > 0 {
                packetizer.push(&out_buf[..encoded.bytes], encoded.frames, ts, &mut send);
                ts = ts.wrapping_add(encoded.frames * frame_step);
            }
        }
        pcm_i16.drain(..off);
        packetizer.end_round(&mut send);
        (round_pkts, round_bytes)
    };

    for block in &blocks[..20] {
        let _ = run_round(block);
    }

    let mut measured_packets = 0u64;
    let mut measured_bytes = 0usize;
    let allocations = allocations_in(|| {
        for block in &blocks[20..] {
            let (p, b) = run_round(block);
            measured_packets += p;
            measured_bytes += b;
        }
    });

    assert_eq!(allocations, 0, "AAC VBR 5 + TPDF dither A2DP hot loop allocated {allocations} times in 300 rounds");
    assert!(measured_packets > 100, "expected >100 AAC packets, got {measured_packets}");
    assert!(measured_bytes > 50_000, "expected >50 KB AAC payload, got {measured_bytes}");
}
