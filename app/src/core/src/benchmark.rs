//! Reproducible non-destructive benchmark & telemetry CLI (`--benchmark-json`).
//!
//! Aggregates real measured metrics without modifying any driver, registry key,
//! or active audio configuration:
//! 1. **Environment & Hardening:** Windows build, `x86-64-v3` ISA capability,
//!    system timer resolution, and process memory (`WorkingSetSize` /
//!    `PrivateUsage`) via `win_sys::perf`.
//! 2. **Deterministic Offline Codec & Packetizer Micro-Benchmark:** Drives the
//!    real `pipeline::convert` (24-bit MSB `i32` / 16-bit TPDF dither),
//!    real encoders (`LDAC 990`, `AAC VBR 5`, `SBC-XQ`), and real
//!    `pipeline::packetizer::Packetizer` on a 48 kHz stereo harmonic multi-tone
//!    signal, measuring per-call `min`/`p50`/`p95`/`p99`/`max`/`avg` latency
//!    (µs), real-time CPU load %, packet rate, MTU packing, wire payload
//!    bitrate, and steady-state RSS delta across the hot loop.
//! 3. **Live Resident Telemetry (Optional):** When a resident
//!    `bluecaster-core.exe` instance is running, performs a read-only IPC query
//!    (`Snapshot` + `diag.subscribe { link: true }`) to sample live stream
//!    metrics (`StreamInfo` + `LinkSample` + `EncodeLoad`), strictly scrubbed
//!    of MAC addresses and personal device names.
//! 4. **Sanitized Log Telemetry Summary (Optional):** Parses numeric stage
//!    deltas from recent `handover[t3_a2dp_streaming]` and `stream health`
//!    log entries, strictly stripping device names, MACs, and file paths.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use codec::{CodecKind, EncoderConfig, Pcm, PcmFormat, PeerParams, Quality};
use ipc::{ClientMessage, Event, LinkSample, Method, PROTOCOL_VERSION, ServerMessage, StreamState};
use pipeline::convert::{SampleType, TpdfDither, append_i16_dithered, append_i32_dithered};
use pipeline::packetizer::Packetizer;
use serde::Serialize;

/// Primary CLI trigger for machine-readable benchmark output.
pub const ARG_BENCHMARK_JSON: &str = "--benchmark-json";

const DEFAULT_TIMED_CALLS: usize = 300;
const WARMUP_CALLS: usize = 32;
const DEFAULT_LIVE_SAMPLES: usize = 4;
const SAMPLE_RATE_HZ: u32 = 48_000;
const CHANNELS: u32 = 2;
/// Standard 2-DH5 A2DP media payload ceiling (679-byte L2CAP MTU minus 12-byte RTP header).
const BENCHMARK_MEDIA_MTU: u16 = 667;

#[derive(Debug, Clone, Serialize)]
pub struct BenchmarkReport {
    pub schema_version: u32,
    pub binary_version: String,
    pub environment: EnvironmentInfo,
    pub simd_dsp: SimdDspBenchmark,
    pub hires_timer: HiResTimerBenchmark,
    pub virtual_lock_supported: bool,
    pub offline_codecs: Vec<CodecBenchmarkResult>,
    pub live_session: Option<LiveSessionSummary>,
    pub recent_log_telemetry: Option<LogTelemetrySummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SimdDspBenchmark {
    pub avx2_detected: bool,
    pub samples_per_round: usize,
    pub iterations: usize,
    pub f32_to_i24_avx2_us_per_round: f64,
    pub f32_to_i24_scalar_us_per_round: f64,
    pub f32_to_i24_speedup_x: f64,
    pub f32_to_i16_avx2_us_per_round: f64,
    pub f32_to_i16_scalar_us_per_round: f64,
    pub f32_to_i16_speedup_x: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct HiResTimerBenchmark {
    pub available: bool,
    pub ticks: usize,
    pub period_us: u64,
    pub wake_jitter_us: LatencyDistributionUs,
    pub cumulative_drift_us: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct EnvironmentInfo {
    pub os: &'static str,
    pub arch: &'static str,
    pub windows_build: u32,
    pub x86_64_v3_supported: bool,
    pub x86_64_v3_missing: Vec<&'static str>,
    pub timer_resolution_ms: Option<f64>,
    pub process_memory_bytes: Option<ProcessMemoryJson>,
    pub vb_cable_internal_sr_hz: Option<u32>,
    pub vb_cable_max_latency_samples: Option<u32>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct ProcessMemoryJson {
    pub working_set_bytes: u64,
    pub peak_working_set_bytes: u64,
    pub private_bytes: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct LatencyDistributionUs {
    pub min: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub max: f64,
    pub avg: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct CodecBenchmarkResult {
    pub profile: &'static str,
    pub codec: &'static str,
    pub sample_rate_hz: u32,
    pub channels: u32,
    pub bits_per_sample: u8,
    pub media_mtu_bytes: u16,
    pub warmup_calls: usize,
    pub timed_calls: usize,
    pub pcm_frames_per_call: usize,
    pub audio_duration_ms: f64,
    pub configured_bitrate_kbps: u32,
    pub wire_payload_kbps: f64,
    pub packets_emitted: u64,
    pub packets_per_second: f64,
    pub avg_packet_bytes: f64,
    pub max_packet_bytes: usize,
    pub avg_frames_per_packet: f64,
    pub encode_latency_us: LatencyDistributionUs,
    pub realtime_cpu_load_pct: f64,
    pub rss_before_bytes: Option<u64>,
    pub rss_after_bytes: Option<u64>,
    pub rss_delta_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codec_specific: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LiveSessionSummary {
    pub stream_state: String,
    pub codec: Option<String>,
    pub negotiated_bitrate_kbps: Option<u32>,
    pub sample_rate_hz: Option<u32>,
    pub bits_per_sample: Option<u32>,
    pub abr: Option<bool>,
    pub link_samples_collected: usize,
    pub avg_packets_per_second: Option<f64>,
    pub avg_bytes_per_second: Option<f64>,
    pub max_queue_depth: Option<u32>,
    pub dropped_packets: Option<u64>,
    pub capture_dropped_frames: Option<u64>,
    pub max_controller_backlog: Option<u32>,
    pub max_controller_backlog_ms: Option<f64>,
    pub sink_delay_ms: Option<f64>,
    pub rssi_dbm: Option<i8>,
    pub afh_in_use_channels: Option<u32>,
    pub afh_usable_channels: Option<u32>,
    pub encode_load_pct: Option<f64>,
    pub encode_avg_us: Option<f64>,
    pub encode_max_us: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandoverStatsSummary {
    pub samples: usize,
    pub min_total_ms: u64,
    pub median_total_ms: u64,
    pub max_total_ms: u64,
    pub median_t0_to_t1_ms: Option<u64>,
    pub median_t1_to_t2_ms: Option<u64>,
    pub median_t2_to_t3_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamHealthLogSummary {
    pub intervals_parsed: usize,
    pub zero_drop_intervals: usize,
    pub total_dropped_packets: u64,
    pub max_cpu_pct: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogTelemetrySummary {
    pub handover: Option<HandoverStatsSummary>,
    pub stream_health: Option<StreamHealthLogSummary>,
}

struct CliOptions {
    timed_calls: usize,
    live_samples: usize,
    out_path: Option<PathBuf>,
    include_logs: bool,
}

fn parse_args(args: &[String]) -> CliOptions {
    let mut opts = CliOptions {
        timed_calls: DEFAULT_TIMED_CALLS,
        live_samples: DEFAULT_LIVE_SAMPLES,
        out_path: None,
        include_logs: true,
    };
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--frames" => {
                if let Some(val) = args.get(i + 1).and_then(|s| s.parse::<usize>().ok()) {
                    opts.timed_calls = val.clamp(10, 20_000);
                    i += 1;
                }
            }
            "--live-samples" => {
                if let Some(val) = args.get(i + 1).and_then(|s| s.parse::<usize>().ok()) {
                    opts.live_samples = val.min(20);
                    i += 1;
                }
            }
            "--out" => {
                if let Some(path) = args.get(i + 1) {
                    opts.out_path = Some(PathBuf::from(path));
                    i += 1;
                }
            }
            "--no-logs" => {
                opts.include_logs = false;
            }
            _ => {}
        }
        i += 1;
    }
    opts
}

/// Entry point invoked from `main()` when `--benchmark-json` is passed.
pub fn run(args: &[String]) -> i32 {
    let opts = parse_args(args);
    let report = match build_report(&opts) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("bluecaster-core --benchmark-json: {e}");
            return 1;
        }
    };
    let json = match serde_json::to_string_pretty(&report) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("bluecaster-core --benchmark-json: serialize failed: {e}");
            return 1;
        }
    };
    if let Some(out) = &opts.out_path {
        let mut with_nl = json.clone();
        with_nl.push('\n');
        if let Err(e) = win_sys::fs::write_atomic_str(out, &with_nl) {
            eprintln!("bluecaster-core --benchmark-json: failed to write {}: {e}", out.display());
            return 1;
        }
    }
    println!("{json}");
    0
}

fn build_report(opts: &CliOptions) -> Result<BenchmarkReport, String> {
    let cpu = win_sys::cpu::detect_x86_64_v3();
    let mem = win_sys::perf::process_memory_bytes().map(|m| ProcessMemoryJson {
        working_set_bytes: m.working_set_bytes,
        peak_working_set_bytes: m.peak_working_set_bytes,
        private_bytes: m.private_bytes,
    });
    let vb = audio_capture::read_vb_cable_latency_config();
    let environment = EnvironmentInfo {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        windows_build: audio_capture::windows_build(),
        x86_64_v3_supported: cpu.supported(),
        x86_64_v3_missing: cpu.missing_features(),
        timer_resolution_ms: win_sys::perf::timer_resolution().map(|d| round3(d.as_secs_f64() * 1000.0)),
        process_memory_bytes: mem,
        vb_cable_internal_sr_hz: vb.as_ref().map(|v| v.0),
        vb_cable_max_latency_samples: vb.as_ref().map(|v| v.1),
    };

    let simd_dsp = run_simd_dsp_benchmark(2_000);
    let hires_timer = run_hires_timer_benchmark(60, 5_000);
    let virtual_lock_supported = win_sys::mem_lock::PinnedSlab::new(64 * 1024, "benchmark_probe").is_locked();
    let offline_codecs = run_offline_suite(opts.timed_calls)?;

    let live_session = if opts.live_samples > 0 { query_live_session(opts.live_samples) } else { None };

    let recent_log_telemetry = if opts.include_logs {
        let data_dir =
            crate::ldac_auto::discover_workspace_data_dir().unwrap_or_else(bluecaster_core::paths::config_dir);
        let log_dir = bluecaster_core::paths::log_dir(&data_dir);
        summarize_recent_logs(&log_dir)
    } else {
        None
    };

    Ok(BenchmarkReport {
        schema_version: 2,
        binary_version: env!("CARGO_PKG_VERSION").to_string(),
        environment,
        simd_dsp,
        hires_timer,
        virtual_lock_supported,
        offline_codecs,
        live_session,
        recent_log_telemetry,
    })
}

/// Benchmarks AVX2 SIMD TPDF vs portable scalar TPDF PCM conversion over
/// 10 ms stereo 48 kHz rounds (`960` f32 samples per round).
pub fn run_simd_dsp_benchmark(iterations: usize) -> SimdDspBenchmark {
    use std::hint::black_box;
    use win_sys::simd_dsp::{
        SimdTpdfState, avx2_available, convert_f32_to_i16_tpdf, convert_f32_to_i16_tpdf_scalar,
        convert_f32_to_i24_msb_tpdf, convert_f32_to_i24_msb_tpdf_scalar,
    };

    const SAMPLES_PER_ROUND: usize = 960; // 480 stereo frames = 10 ms @ 48 kHz
    let iterations = iterations.max(10);
    let src: Vec<f32> = (0..SAMPLES_PER_ROUND)
        .map(|i| {
            let t = i as f32 / 48_000.0;
            (t * 440.0 * std::f32::consts::TAU).sin() * 0.5
        })
        .collect();
    let mut dst_i24 = vec![0i32; SAMPLES_PER_ROUND];
    let mut dst_i16 = vec![0i16; SAMPLES_PER_ROUND];
    let mut state = SimdTpdfState::default();

    // Warmup both kernels.
    for _ in 0..32 {
        convert_f32_to_i24_msb_tpdf(black_box(&src), black_box(&mut dst_i24), &mut state);
        convert_f32_to_i16_tpdf(black_box(&src), black_box(&mut dst_i16), &mut state);
    }

    let t0 = Instant::now();
    for _ in 0..iterations {
        convert_f32_to_i24_msb_tpdf(black_box(&src), black_box(&mut dst_i24), &mut state);
    }
    let i24_avx2_us = t0.elapsed().as_secs_f64() * 1e6 / iterations as f64;

    let t1 = Instant::now();
    for _ in 0..iterations {
        convert_f32_to_i24_msb_tpdf_scalar(black_box(&src), black_box(&mut dst_i24), &mut state);
    }
    let i24_scalar_us = t1.elapsed().as_secs_f64() * 1e6 / iterations as f64;

    let t2 = Instant::now();
    for _ in 0..iterations {
        convert_f32_to_i16_tpdf(black_box(&src), black_box(&mut dst_i16), &mut state);
    }
    let i16_avx2_us = t2.elapsed().as_secs_f64() * 1e6 / iterations as f64;

    let t3 = Instant::now();
    for _ in 0..iterations {
        convert_f32_to_i16_tpdf_scalar(black_box(&src), black_box(&mut dst_i16), &mut state);
    }
    let i16_scalar_us = t3.elapsed().as_secs_f64() * 1e6 / iterations as f64;

    SimdDspBenchmark {
        avx2_detected: avx2_available(),
        samples_per_round: SAMPLES_PER_ROUND,
        iterations,
        f32_to_i24_avx2_us_per_round: round3(i24_avx2_us),
        f32_to_i24_scalar_us_per_round: round3(i24_scalar_us),
        f32_to_i24_speedup_x: if i24_avx2_us > 0.0 { round2(i24_scalar_us / i24_avx2_us) } else { 1.0 },
        f32_to_i16_avx2_us_per_round: round3(i16_avx2_us),
        f32_to_i16_scalar_us_per_round: round3(i16_scalar_us),
        f32_to_i16_speedup_x: if i16_avx2_us > 0.0 { round2(i16_scalar_us / i16_avx2_us) } else { 1.0 },
    }
}

/// Measures real Windows `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` + QPC spin-tail
/// wake jitter (`min`/`p50`/`p95`/`p99`/`max`/`avg` µs) and cumulative drift.
pub fn run_hires_timer_benchmark(ticks: usize, period_us: u64) -> HiResTimerBenchmark {
    use win_sys::hires_timer::{HighResTimer, PacingClock, PhaseLockedPacer};
    let ticks = ticks.max(5);
    let period_ns = period_us.saturating_mul(1_000);
    let Ok(timer) = HighResTimer::new() else {
        return HiResTimerBenchmark {
            available: false,
            ticks: 0,
            period_us,
            wake_jitter_us: LatencyDistributionUs { min: 0.0, p50: 0.0, p95: 0.0, p99: 0.0, max: 0.0, avg: 0.0 },
            cumulative_drift_us: 0.0,
        };
    };
    let mut pacer = PhaseLockedPacer::from_rational_ns(timer, u128::from(period_ns), 1);
    // Warm up 2 ticks so timer handle and CPU P-state settle.
    let _ = pacer.wait_next();
    let _ = pacer.wait_next();
    pacer.reset();
    let start_ns = pacer.epoch_ns();
    let mut jitter_ns = Vec::with_capacity(ticks);
    for _ in 0..ticks {
        let (_actual_ns, err_ns) = pacer.wait_next();
        jitter_ns.push(err_ns.unsigned_abs());
    }
    let end_ns = pacer.clock().now_ns();
    let expected_end = start_ns.saturating_add((ticks as u64).saturating_mul(period_ns));
    let cumulative_drift_us = round2(end_ns.abs_diff(expected_end) as f64 / 1000.0);
    HiResTimerBenchmark {
        available: true,
        ticks,
        period_us,
        wake_jitter_us: compute_latency_us(&mut jitter_ns),
        cumulative_drift_us,
    }
}

/// Runs deterministic offline benchmarks for all 3 active codecs (`LDAC 990`,
/// `AAC VBR 5`, `SBC-XQ`) exercising the real conversion, encoding, and
/// packetization hot path.
pub fn run_offline_suite(timed_calls: usize) -> Result<Vec<CodecBenchmarkResult>, String> {
    let mut results = Vec::with_capacity(3);

    // 1. LDAC 990 kbps (24-bit / 48 kHz stereo, fixed EQMID_HQ)
    let ldac_cfg = EncoderConfig {
        sample_rate: SAMPLE_RATE_HZ,
        channels: CHANNELS,
        quality: Quality::High,
        mtu: BENCHMARK_MEDIA_MTU,
        bits_per_sample: 24,
        abr: false,
        peer: PeerParams::default(),
    };
    results.push(benchmark_codec("LDAC 990", CodecKind::Ldac, &ldac_cfg, timed_calls, None)?);

    // 2. AAC VBR 5 (16-bit TPDF-dithered / 48 kHz stereo, VBR mode 5, 256 kbps A2DP ceiling)
    let aac_cfg = EncoderConfig {
        sample_rate: SAMPLE_RATE_HZ,
        channels: CHANNELS,
        quality: Quality::High,
        mtu: BENCHMARK_MEDIA_MTU,
        bits_per_sample: 16,
        abr: true,
        peer: PeerParams { aac_max_bitrate: 256_000, ..PeerParams::default() },
    };
    let aac_extra = {
        let probe = codec::aac::AacEncoder::new(&aac_cfg).map_err(|e| format!("AAC probe init: {e}"))?;
        Some(serde_json::json!({
            "afterburner": probe.afterburner(),
            "bandwidth_hz": probe.bandwidth_hz(),
            "vbr_mode": probe.bitrate_mode(),
            "peak_bitrate_bps": probe.peak_bitrate_bps(),
            "latm_header_reserve_bytes": codec::aac::LATM_HEADER_RESERVE_BYTES,
        }))
    };
    results.push(benchmark_codec("AAC VBR 5", CodecKind::Aac, &aac_cfg, timed_calls, aac_extra)?);

    // 3. SBC-XQ Dual Channel (16-bit TPDF-dithered / 48 kHz stereo, bitpool 43 -> ~552 kbps)
    let sbc_xq_cfg = EncoderConfig {
        sample_rate: SAMPLE_RATE_HZ,
        channels: CHANNELS,
        quality: Quality::High,
        mtu: BENCHMARK_MEDIA_MTU,
        bits_per_sample: 16,
        abr: false,
        peer: PeerParams { sbc_min_bitpool: 2, sbc_max_bitpool: 53, ..PeerParams::default() },
    };
    let sbc_extra = Some(serde_json::json!({
        "channel_mode": "dual_channel",
        "bitpool": codec::sbc::xq_bitpool(Quality::High, SAMPLE_RATE_HZ),
        "blocks": 16,
        "subbands": 8,
    }));
    results.push(benchmark_codec("SBC-XQ", CodecKind::SbcXq, &sbc_xq_cfg, timed_calls, sbc_extra)?);

    Ok(results)
}

/// Generates a deterministic 48 kHz stereo `f32` multi-tone signal (-3 dBFS
/// composite across 440 Hz, 2.2 kHz, 9.8 kHz, and 16.5 kHz) as raw little-endian
/// bytes matching WASAPI shared-mode float32 capture buffers.
fn generate_stereo_f32_bytes(pcm_frames: usize) -> Vec<u8> {
    let mut raw = Vec::with_capacity(pcm_frames * 2 * 4);
    let sr = f64::from(SAMPLE_RATE_HZ);
    let tau = std::f64::consts::TAU;
    for i in 0..pcm_frames {
        let t = i as f64 / sr;
        let left = (0.30 * (tau * 440.0 * t).sin()
            + 0.22 * (tau * 2_200.0 * t).sin()
            + 0.14 * (tau * 9_800.0 * t).sin()
            + 0.08 * (tau * 16_500.0 * t).sin()) as f32;
        let right = (0.30 * (tau * 554.37 * t).sin()
            + 0.22 * (tau * 2_771.8 * t).sin()
            + 0.14 * (tau * 10_465.0 * t).sin()
            + 0.08 * (tau * 17_200.0 * t).sin()) as f32;
        raw.extend_from_slice(&left.to_le_bytes());
        raw.extend_from_slice(&right.to_le_bytes());
    }
    raw
}

fn benchmark_codec(
    profile: &'static str,
    kind: CodecKind,
    config: &EncoderConfig,
    timed_calls: usize,
    codec_specific: Option<serde_json::Value>,
) -> Result<CodecBenchmarkResult, String> {
    let mut encoder = codec::create(kind, config).map_err(|e| format!("{profile} init failed: {e}"))?;
    let frames_per_call = encoder.pcm_frames_per_encode();
    let pcm_per_codec_frame = encoder.pcm_frames_per_codec_frame() as u32;
    let raw_f32 = generate_stereo_f32_bytes(frames_per_call);
    let sample_count = frames_per_call * config.channels as usize;

    // Pre-allocate all scratch buffers outside the timed loop (mirrors the
    // zero-allocation hot path in `pipeline/src/lib.rs`).
    let mut pcm_i16: Vec<i16> = Vec::with_capacity(sample_count);
    let mut pcm_i32: Vec<i32> = Vec::with_capacity(sample_count);
    let mut encoded_buf = vec![0u8; encoder.max_output_bytes().max(2048)];
    let mut dither = TpdfDither::default();
    let mut packetizer = Packetizer::new(kind, config.mtu, config.sample_rate);
    let mut rtp_ts: u32 = 0;

    // Warm up caches, encoder internal tables, and virtual memory pages.
    for _ in 0..WARMUP_CALLS {
        let enc =
            encode_one_call(encoder.as_mut(), &raw_f32, &mut dither, &mut pcm_i16, &mut pcm_i32, &mut encoded_buf)?;
        if enc.bytes > 0 {
            packetizer.push(&encoded_buf[..enc.bytes], enc.frames, rtp_ts, &mut |_| {});
            rtp_ts = rtp_ts.wrapping_add(enc.frames.saturating_mul(pcm_per_codec_frame));
        }
    }
    packetizer.flush(&mut |_| {});
    packetizer.reset();

    let mut latencies_ns: Vec<u64> = Vec::with_capacity(timed_calls);
    let mut total_packets: u64 = 0;
    let mut total_payload_bytes: u64 = 0;
    let mut max_packet_bytes: usize = 0;
    let mut total_codec_frames: u64 = 0;

    let rss_before = win_sys::perf::process_memory_bytes().map(|m| m.working_set_bytes);

    for _ in 0..timed_calls {
        let t0 = Instant::now();
        let enc =
            encode_one_call(encoder.as_mut(), &raw_f32, &mut dither, &mut pcm_i16, &mut pcm_i32, &mut encoded_buf)?;
        if enc.bytes > 0 {
            total_codec_frames += u64::from(enc.frames);
            packetizer.push(&encoded_buf[..enc.bytes], enc.frames, rtp_ts, &mut |pkt| {
                total_packets += 1;
                let len = usize::from(pkt.len);
                total_payload_bytes += len as u64;
                if len > max_packet_bytes {
                    max_packet_bytes = len;
                }
            });
            rtp_ts = rtp_ts.wrapping_add(enc.frames.saturating_mul(pcm_per_codec_frame));
        }
        latencies_ns.push(t0.elapsed().as_nanos() as u64);
    }

    packetizer.flush(&mut |pkt| {
        total_packets += 1;
        let len = usize::from(pkt.len);
        total_payload_bytes += len as u64;
        if len > max_packet_bytes {
            max_packet_bytes = len;
        }
    });

    let rss_after = win_sys::perf::process_memory_bytes().map(|m| m.working_set_bytes);
    let rss_delta = match (rss_before, rss_after) {
        (Some(b), Some(a)) => Some(a as i64 - b as i64),
        _ => None,
    };

    let total_pcm_frames = (timed_calls * frames_per_call) as f64;
    let audio_duration_s = total_pcm_frames / f64::from(config.sample_rate);
    let audio_duration_ms = audio_duration_s * 1000.0;
    let total_encode_ns: u64 = latencies_ns.iter().copied().sum();
    let audio_duration_ns = audio_duration_s * 1_000_000_000.0;

    let wire_payload_kbps =
        if audio_duration_s > 0.0 { (total_payload_bytes as f64 * 8.0) / audio_duration_s / 1000.0 } else { 0.0 };
    let packets_per_second = if audio_duration_s > 0.0 { total_packets as f64 / audio_duration_s } else { 0.0 };
    let avg_packet_bytes = if total_packets > 0 { total_payload_bytes as f64 / total_packets as f64 } else { 0.0 };
    let avg_frames_per_packet = if total_packets > 0 { total_codec_frames as f64 / total_packets as f64 } else { 0.0 };
    let realtime_cpu_load_pct =
        if audio_duration_ns > 0.0 { (total_encode_ns as f64 / audio_duration_ns) * 100.0 } else { 0.0 };

    Ok(CodecBenchmarkResult {
        profile,
        codec: kind.name(),
        sample_rate_hz: config.sample_rate,
        channels: config.channels,
        bits_per_sample: config.bits_per_sample,
        media_mtu_bytes: config.mtu,
        warmup_calls: WARMUP_CALLS,
        timed_calls,
        pcm_frames_per_call: frames_per_call,
        audio_duration_ms: round2(audio_duration_ms),
        configured_bitrate_kbps: encoder.bitrate_kbps(),
        wire_payload_kbps: round2(wire_payload_kbps),
        packets_emitted: total_packets,
        packets_per_second: round2(packets_per_second),
        avg_packet_bytes: round2(avg_packet_bytes),
        max_packet_bytes,
        avg_frames_per_packet: round2(avg_frames_per_packet),
        encode_latency_us: compute_latency_us(&mut latencies_ns),
        realtime_cpu_load_pct: round3(realtime_cpu_load_pct),
        rss_before_bytes: rss_before,
        rss_after_bytes: rss_after,
        rss_delta_bytes: rss_delta,
        codec_specific,
    })
}

fn encode_one_call(
    encoder: &mut dyn codec::Encoder,
    raw_f32: &[u8],
    dither: &mut TpdfDither,
    pcm_i16: &mut Vec<i16>,
    pcm_i32: &mut Vec<i32>,
    out: &mut [u8],
) -> Result<codec::Encoded, String> {
    match encoder.pcm_format() {
        PcmFormat::I32 => {
            pcm_i32.clear();
            append_i32_dithered(raw_f32, SampleType::F32, 2, 2, dither, pcm_i32);
            encoder.encode(Pcm::I32(pcm_i32), out).map_err(|e| format!("encode I32: {e}"))
        }
        PcmFormat::I16 => {
            pcm_i16.clear();
            append_i16_dithered(raw_f32, SampleType::F32, 2, 2, dither, pcm_i16);
            encoder.encode(Pcm::I16(pcm_i16), out).map_err(|e| format!("encode I16: {e}"))
        }
    }
}

/// Computes `min`, `p50`, `p95`, `p99`, `max`, and `avg` in microseconds from
/// raw nanosecond samples.
pub fn compute_latency_us(samples_ns: &mut [u64]) -> LatencyDistributionUs {
    if samples_ns.is_empty() {
        return LatencyDistributionUs { min: 0.0, p50: 0.0, p95: 0.0, p99: 0.0, max: 0.0, avg: 0.0 };
    }
    samples_ns.sort_unstable();
    let n = samples_ns.len();
    let to_us = |ns: u64| round2(ns as f64 / 1000.0);
    let pct = |num: usize, den: usize| -> f64 {
        let idx = ((n.saturating_sub(1)) * num) / den;
        to_us(samples_ns[idx.min(n - 1)])
    };
    let sum: u128 = samples_ns.iter().map(|&v| u128::from(v)).sum();
    let avg_ns = (sum as f64) / (n as f64);
    LatencyDistributionUs {
        min: to_us(samples_ns[0]),
        p50: pct(50, 100),
        p95: pct(95, 100),
        p99: pct(99, 100),
        max: to_us(samples_ns[n - 1]),
        avg: round2(avg_ns / 1000.0),
    }
}

fn query_live_session(target_samples: usize) -> Option<LiveSessionSummary> {
    if !win_sys::single_instance::is_held(&ipc::core_mutex_name()) {
        return None;
    }
    let sid = win_sys::pipe::current_user_sid().ok()?;
    let names = [ipc::pipe_name(&sid), ipc::old_pipe_name(&sid)];
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().ok()?;
    rt.block_on(async {
        let timeout = Duration::from_secs(3);
        tokio::time::timeout(timeout, fetch_live_ipc(&names, target_samples)).await.ok().flatten()
    })
}

async fn fetch_live_ipc(names: &[String], target_samples: usize) -> Option<LiveSessionSummary> {
    let pipe = crate::quit::open_first(names).await.ok()?;
    let (mut rd, mut wr) = tokio::io::split(pipe);
    let hello = ClientMessage::Hello {
        protocol: PROTOCOL_VERSION,
        client: format!("bluecaster-benchmark/{}", env!("CARGO_PKG_VERSION")),
    };
    ipc::write_frame(&mut wr, &hello).await.ok()?;

    let mut state_name = "idle".to_string();
    let mut codec_name: Option<String> = None;
    let mut bitrate_kbps: Option<u32> = None;
    let mut sample_rate_hz: Option<u32> = None;
    let mut bits_per_sample: Option<u32> = None;
    let mut abr: Option<bool> = None;
    let mut is_streaming = false;

    // Wait for Welcome + initial Snapshot.
    for _ in 0..8 {
        let msg: Option<ServerMessage> = ipc::read_frame(&mut rd).await.ok()?;
        match msg? {
            ServerMessage::Welcome { .. } => {}
            ServerMessage::Snapshot { state, .. } => {
                state_name = format!("{:?}", state.stream.state).to_ascii_lowercase();
                is_streaming = state.stream.state == StreamState::Streaming;
                if let Some(info) = state.stream.info {
                    codec_name = Some(info.codec);
                    bitrate_kbps = Some(info.bitrate_kbps);
                    sample_rate_hz = Some(info.sample_rate);
                    bits_per_sample = (info.bits > 0).then_some(info.bits);
                    abr = Some(info.abr);
                }
                break;
            }
            ServerMessage::Reject { .. } => return None,
            _ => {}
        }
    }

    let mut samples: Vec<LinkSample> = Vec::with_capacity(target_samples);
    if is_streaming && target_samples > 0 {
        let sub =
            ClientMessage::Request { id: 1, call: Method::DiagSubscribe { logs: None, link: true, receiver: None } };
        if ipc::write_frame(&mut wr, &sub).await.is_ok() {
            while samples.len() < target_samples {
                match tokio::time::timeout(Duration::from_millis(600), ipc::read_frame::<_, ServerMessage>(&mut rd))
                    .await
                {
                    Ok(Ok(Some(ServerMessage::Event { event, .. }))) => {
                        if let Event::Link(sample) = *event {
                            samples.push(sample);
                        }
                    }
                    Ok(Ok(Some(ServerMessage::Response { .. }))) => {}
                    _ => break,
                }
            }
        }
    }

    Some(summarize_live_samples(state_name, codec_name, bitrate_kbps, sample_rate_hz, bits_per_sample, abr, &samples))
}

fn summarize_live_samples(
    stream_state: String,
    codec: Option<String>,
    negotiated_bitrate_kbps: Option<u32>,
    sample_rate_hz: Option<u32>,
    bits_per_sample: Option<u32>,
    abr: Option<bool>,
    samples: &[LinkSample],
) -> LiveSessionSummary {
    if samples.is_empty() {
        return LiveSessionSummary {
            stream_state,
            codec,
            negotiated_bitrate_kbps,
            sample_rate_hz,
            bits_per_sample,
            abr,
            link_samples_collected: 0,
            avg_packets_per_second: None,
            avg_bytes_per_second: None,
            max_queue_depth: None,
            dropped_packets: None,
            capture_dropped_frames: None,
            max_controller_backlog: None,
            max_controller_backlog_ms: None,
            sink_delay_ms: None,
            rssi_dbm: None,
            afh_in_use_channels: None,
            afh_usable_channels: None,
            encode_load_pct: None,
            encode_avg_us: None,
            encode_max_us: None,
        };
    }

    let n = samples.len() as f64;
    let avg_pps = samples.iter().map(|s| s.packets_per_second).sum::<f64>() / n;
    let avg_bps = samples.iter().map(|s| s.bytes_per_second).sum::<f64>() / n;
    let max_queue = samples.iter().map(|s| s.queue_depth).max();
    let dropped = samples.last().map(|s| s.dropped);
    let cap_dropped = samples.last().map(|s| s.capture_dropped);
    let max_backlog = samples.iter().filter_map(|s| s.controller_backlog).max();
    let max_backlog_ms = samples.iter().filter_map(|s| s.controller_backlog_ms).reduce(f64::max);
    let sink_delay = samples.iter().rev().find_map(|s| s.sink_delay_ms);
    let rssi = samples.iter().rev().find_map(|s| s.rssi);
    let afh_in_use = samples.iter().rev().find_map(|s| s.afh_in_use);
    let afh_usable = samples.iter().rev().find_map(|s| s.afh_usable);
    let enc_loads: Vec<_> = samples.iter().filter_map(|s| s.encode.as_deref()).collect();
    let (enc_load_pct, enc_avg_us, enc_max_us) = if enc_loads.is_empty() {
        (None, None, None)
    } else {
        let m = enc_loads.len() as f64;
        let load = enc_loads.iter().map(|e| e.load * 100.0).sum::<f64>() / m;
        let avg = enc_loads.iter().map(|e| e.avg_us).sum::<f64>() / m;
        let max = enc_loads.iter().map(|e| e.max_us).fold(0.0_f64, f64::max);
        (Some(round3(load)), Some(round2(avg)), Some(round2(max)))
    };

    LiveSessionSummary {
        stream_state,
        codec,
        negotiated_bitrate_kbps,
        sample_rate_hz,
        bits_per_sample,
        abr,
        link_samples_collected: samples.len(),
        avg_packets_per_second: Some(round2(avg_pps)),
        avg_bytes_per_second: Some(round2(avg_bps)),
        max_queue_depth: max_queue,
        dropped_packets: dropped,
        capture_dropped_frames: cap_dropped,
        max_controller_backlog: max_backlog,
        max_controller_backlog_ms: max_backlog_ms.map(round2),
        sink_delay_ms: sink_delay.map(round2),
        rssi_dbm: rssi,
        afh_in_use_channels: afh_in_use,
        afh_usable_channels: afh_usable,
        encode_load_pct: enc_load_pct,
        encode_avg_us: enc_avg_us,
        encode_max_us: enc_max_us,
    }
}

/// Parses sanitized numeric metrics from the most recent `core.log` under
/// `log_dir` (`YYYY-MM-DD/core.log`). Never emits device names, MAC addresses,
/// or local file paths.
fn summarize_recent_logs(log_dir: &Path) -> Option<LogTelemetrySummary> {
    let latest = find_latest_core_log(log_dir)?;
    let text = std::fs::read_to_string(&latest).ok()?;
    parse_sanitized_log_metrics(&text)
}

fn find_latest_core_log(log_dir: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(log_dir).ok()?;
    let mut dated: Vec<(String, PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let candidate = e.path().join("core.log");
            candidate.is_file().then_some((name, candidate))
        })
        .collect();
    dated.sort_by(|a, b| a.0.cmp(&b.0));
    dated.pop().map(|(_, p)| p)
}

/// Parses numeric handover timings and stream-health intervals from log lines
/// without copying any strings, MAC addresses, or personal identifiers.
pub fn parse_sanitized_log_metrics(text: &str) -> Option<LogTelemetrySummary> {
    let mut totals = Vec::new();
    let mut t0_t1 = Vec::new();
    let mut t1_t2 = Vec::new();
    let mut t2_t3 = Vec::new();

    let mut health_intervals = 0usize;
    let mut zero_drop_intervals = 0usize;
    let mut total_drops = 0u64;
    let mut max_cpu: Option<f64> = None;

    for line in text.lines() {
        if line.contains("handover[t3_a2dp_streaming]") {
            if let Some(total) = extract_u64_after(line, "total=") {
                totals.push(total);
            }
            if let Some(v) = extract_u64_after(line, "t0->t1=") {
                t0_t1.push(v);
            }
            if let Some(v) = extract_u64_after(line, "t1->t2=") {
                t1_t2.push(v);
            }
            if let Some(v) = extract_u64_after(line, "t2->t3=") {
                t2_t3.push(v);
            }
        } else if line.contains("stream health ") && line.contains("drops ") {
            health_intervals += 1;
            if let Some(drops) = extract_u64_after(line, "drops ") {
                total_drops = total_drops.saturating_add(drops);
                if drops == 0 {
                    zero_drop_intervals += 1;
                }
            }
            if let Some(cpu) = extract_f64_after(line, "CPU ") {
                max_cpu = Some(max_cpu.map_or(cpu, |m| m.max(cpu)));
            }
        }
    }

    let handover = if totals.is_empty() {
        None
    } else {
        totals.sort_unstable();
        Some(HandoverStatsSummary {
            samples: totals.len(),
            min_total_ms: totals[0],
            median_total_ms: median_u64(&mut totals).unwrap_or(0),
            max_total_ms: *totals.last().unwrap_or(&0),
            median_t0_to_t1_ms: median_u64(&mut t0_t1),
            median_t1_to_t2_ms: median_u64(&mut t1_t2),
            median_t2_to_t3_ms: median_u64(&mut t2_t3),
        })
    };

    let stream_health = if health_intervals == 0 {
        None
    } else {
        Some(StreamHealthLogSummary {
            intervals_parsed: health_intervals,
            zero_drop_intervals,
            total_dropped_packets: total_drops,
            max_cpu_pct: max_cpu.map(round2),
        })
    };

    if handover.is_none() && stream_health.is_none() {
        None
    } else {
        Some(LogTelemetrySummary { handover, stream_health })
    }
}

fn extract_u64_after(line: &str, needle: &str) -> Option<u64> {
    let idx = line.find(needle)? + needle.len();
    let rest = &line[idx..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() { None } else { digits.parse().ok() }
}

fn extract_f64_after(line: &str, needle: &str) -> Option<f64> {
    let idx = line.find(needle)? + needle.len();
    let rest = &line[idx..];
    let token: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    if token.is_empty() { None } else { token.parse().ok() }
}

fn median_u64(vals: &mut [u64]) -> Option<u64> {
    if vals.is_empty() {
        return None;
    }
    vals.sort_unstable();
    Some(vals[vals.len() / 2])
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_compute_exact_p50_p95_p99() {
        let mut samples: Vec<u64> = (1..=100).map(|i| i * 1_000).collect();
        samples.reverse();
        let d = compute_latency_us(&mut samples);
        assert_eq!(d.min, 1.0);
        assert_eq!(d.max, 100.0);
        assert_eq!(d.p50, 50.0);
        assert_eq!(d.p95, 95.0);
        assert_eq!(d.p99, 99.0);
        assert_eq!(d.avg, 50.5);
    }

    #[test]
    fn offline_benchmark_exercises_all_three_active_codecs() {
        let results = run_offline_suite(64).expect("offline codec suite should succeed");
        assert_eq!(results.len(), 3);
        let profiles: Vec<&str> = results.iter().map(|r| r.profile).collect();
        assert_eq!(profiles, vec!["LDAC 990", "AAC VBR 5", "SBC-XQ"]);

        // LDAC 990: 24-bit / 48 kHz -> ~990 kbps
        let ldac = &results[0];
        assert_eq!(ldac.bits_per_sample, 24);
        assert_eq!(ldac.configured_bitrate_kbps, 990);
        assert!(ldac.packets_emitted > 0);
        assert!(ldac.wire_payload_kbps > 800.0, "ldac wire_kbps={}", ldac.wire_payload_kbps);
        assert!(ldac.encode_latency_us.p99 >= ldac.encode_latency_us.p50);

        // AAC VBR 5: 16-bit / 48 kHz with Afterburner + 20 kHz bandwidth
        let aac = &results[1];
        assert_eq!(aac.bits_per_sample, 16);
        assert!(aac.packets_emitted >= 64);
        assert!(aac.wire_payload_kbps > 100.0 && aac.wire_payload_kbps <= 265.0);
        let extra = aac.codec_specific.as_ref().expect("AAC metadata present");
        assert_eq!(extra["afterburner"], serde_json::json!(true));
        assert_eq!(extra["vbr_mode"], serde_json::json!(5));
        assert_eq!(extra["bandwidth_hz"], serde_json::json!(20_000));

        // SBC-XQ: 16-bit / 48 kHz Dual Channel bitpool 43 (~552 kbps)
        let sbc = &results[2];
        assert_eq!(sbc.bits_per_sample, 16);
        assert!(sbc.configured_bitrate_kbps >= 540, "sbc_xq bitrate={}", sbc.configured_bitrate_kbps);
        assert!(sbc.packets_emitted > 0);
        assert!(sbc.avg_frames_per_packet >= 2.0, "expected MTU frame packing");
    }

    #[test]
    fn log_parser_extracts_numeric_timings_without_pii() {
        let fake_log = "\
2026-12-15 10:00:01 INFO handover[t3_a2dp_streaming]: target=\"Private Headphones\" (11:22:33:44:55:66) source=manual total=2450 ms (t0->t1=1100 ms, t1->t2=350 ms, t2->t3=1000 ms)
2026-12-15 10:00:11 INFO stream health 1: 10.0s, sent 1400, drops 0, CPU 1.2%, threads 14
2026-12-15 10:00:21 INFO stream health 1: 10.0s, sent 1400, drops 2, CPU 1.8%, threads 14
";
        let summary = parse_sanitized_log_metrics(fake_log).expect("should parse log");
        let h = summary.handover.as_ref().expect("handover parsed");
        assert_eq!(h.samples, 1);
        assert_eq!(h.median_total_ms, 2450);
        assert_eq!(h.median_t0_to_t1_ms, Some(1100));
        assert_eq!(h.median_t1_to_t2_ms, Some(350));
        assert_eq!(h.median_t2_to_t3_ms, Some(1000));

        let sh = summary.stream_health.as_ref().expect("health parsed");
        assert_eq!(sh.intervals_parsed, 2);
        assert_eq!(sh.zero_drop_intervals, 1);
        assert_eq!(sh.total_dropped_packets, 2);
        assert_eq!(sh.max_cpu_pct, Some(1.8));

        let serialized = serde_json::to_string(&summary).unwrap();
        assert!(!serialized.contains("Private Headphones"));
        assert!(!serialized.contains("11:22:33:44:55:66"));
    }

    #[test]
    fn simd_dsp_and_hires_timer_benchmarks_measure_real_values() {
        let dsp = run_simd_dsp_benchmark(40);
        assert_eq!(dsp.samples_per_round, 960);
        assert!(dsp.f32_to_i24_avx2_us_per_round >= 0.0);
        assert!(dsp.f32_to_i16_avx2_us_per_round >= 0.0);

        let hr = run_hires_timer_benchmark(8, 2_000);
        assert!(hr.available);
        assert_eq!(hr.ticks, 8);
        assert!(hr.wake_jitter_us.p99 >= hr.wake_jitter_us.p50);
    }
}
