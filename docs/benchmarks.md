# Benchmarks & Reproducible A/B Methodology

This guide documents how to reproduce objective telemetry for **BlueCaster for Windows** (`bluecaster-core.exe --benchmark-json`) and how to run a controlled **Windows Native Bluetooth (`BTHUSB` / `BthA2dp`) vs. BlueCaster (`WinUSB` / `BTstack`)** A/B comparison on your own hardware.

No unverified claims or synthetic estimates are used in this document; every measurement in Section 2 is direct output from `bluecaster-core.exe --benchmark-json` (`schema_version = 2`).

---

## 1. Non-Destructive CLI Telemetry (`--benchmark-json`)

`bluecaster-core.exe --benchmark-json` performs a safe, read-only benchmark with **zero driver changes**, **zero registry modifications**, and **zero PII** (all MAC addresses, personal device names, and local paths are omitted):

```powershell
# Default run (300 timed encode calls per codec + AVX2 DSP + HighResTimer + optional live IPC):
.\target\release\bluecaster-core.exe --benchmark-json --out benchmark_result.json

# Deterministic offline-only run with 500 timed calls per codec:
.\target\release\bluecaster-core.exe --benchmark-json --frames 500 --live-samples 0 --no-logs --out benchmark_offline.json

# Sample an actively streaming resident tray session (10 link samples = ~2.5 s):
.\target\release\bluecaster-core.exe --benchmark-json --live-samples 10 --out benchmark_live.json
```

### What `--benchmark-json` Measures (`schema_version = 2`)

1. **Environment & Platform State:** Windows build number, architecture, `x86-64-v3` ISA preflight (`AVX2` / `FMA` / `BMI2`), active system timer resolution (`NtQueryTimerResolution`), process resident & private memory (`GetProcessMemoryInfo`), `VirtualLock` physical RAM pinning capability (`virtual_lock_supported`), and optional VB-CABLE internal sample rate / latency configuration.
2. **AVX2 SIMD TPDF vs. Scalar Audio DSP Micro-Benchmark (`simd_dsp`):** Measures runtime-dispatched `std::arch::x86_64` AVX2 TPDF quantization against the portable scalar fallback over 2,000 iterations of a 10 ms stereo 48 kHz round (`960` `f32` samples/round) for both `f32 -> i24` MSB-aligned `i32` (LDAC 990) and `f32 -> i16` (AAC VBR 5 / SBC-XQ).
3. **High-Resolution Hardware Pacer Jitter (`hires_timer`):** Drives `win_sys::hires_timer::PhaseLockedPacer<HighResTimer>` (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` + `< 50 µs` QPC spin-tail) across 60 live 5 ms ticks on the host OS, reporting measured wake jitter percentiles (`min` / `p50` / `p95` / `p99` / `max` / `avg` µs).
4. **Offline Real-Encoder & Packetizer Micro-Benchmark (`offline_codecs`):** Drives the actual production `pipeline::convert` (AVX2 24-bit MSB TPDF `i32` for LDAC 990; AVX2 ±1 LSB 16-bit TPDF `i16` for AAC & SBC-XQ), actual production encoders (`libldac`, `fdk-aac`, safe Rust Bluedroid `codec::sbc`), and actual `pipeline::packetizer::Packetizer` over a deterministic 48 kHz stereo 4-tone harmonic signal (`440 Hz`, `2.2 kHz`, `9.8 kHz`, `16.5 kHz` at `-3 dBFS`, 32 warmup calls + `N` timed calls). Measures per-call latency distribution, real-time single-core CPU load %, packet rate, MTU packing efficiency, wire payload bitrate, and RSS delta across the timed hot loop.
5. **Live Resident Telemetry (`live_session`):** When `bluecaster-core.exe` is actively running, connects read-only to the user's SDDL-protected IPC pipe (`Snapshot` + `diag.subscribe { link: true }`) and aggregates `LinkSample` / `EncodeLoad` metrics: negotiated codec, bitrate, packet rate, queue depth, packet drops, controller ACL backlog, AVDTP sink delay, RSSI, AFH usable channels, and live encode CPU load.
6. **Sanitized Handover & Stream-Health Summary (`recent_log_telemetry`):** Aggregates numeric `handover[t3_a2dp_streaming]` stage latencies (`t0->t1` WinUSB switch, `t1->t2` HCI ready, `t2->t3` A2DP streaming) and `stream health` drop/CPU interval counts from local daily logs without copying any identifiers.
7. **Pipeline Integration Test (Mock-HCI) (`pipeline/tests/e2e_mock_hci.rs`):** Deterministic pipeline, packetizer, and clock-pacer verification (`30,000+` LDAC/SBC-XQ AVDTP frames, 1-hour virtual clock drift, ACL credit congestion coalescing, and simulated surprise-removal rollback).

---

## 2. Empirical Baseline Measurements (`v2.0.0` Release Build)

Measured directly with:

```powershell
.\target\release\bluecaster-core.exe --benchmark-json --frames 500 --live-samples 0 --no-logs
```

**Test Environment:**
- **Binary:** `bluecaster-core.exe` (`v2.0.0` release, `x86-64-v3`, `/guard:cf`, `DllCharacteristics = 0xC160`: `GUARD_CF`, `DYNAMIC_BASE`, `NX_COMPAT`, `HIGH_ENTROPY_VA`)
- **OS:** Windows 10 Build `19045` (`x86_64`), system timer resolution `0.999 ms`
- **CPU:** AMD Ryzen 9 5980HS (`x86-64-v3` supported: `AVX2`, `FMA`, `BMI2`)
- **Physical RAM Pinning (`VirtualLock`):** `supported = true` (64 KiB `PinnedSlab` locked cleanly)
- **Virtual Audio Endpoint:** VB-CABLE tuned to `48,000 Hz`, `2,048` max latency samples (`42.67 ms`)
- **Process Baseline Footprint:** `8.62 MiB` Working Set (`9,043,968 B`), `2.79 MiB` Private Commit (`2,928,640 B`)

### 2.1 AVX2 SIMD TPDF vs. Scalar Audio DSP (`960` Samples = 10 ms @ 48 kHz Stereo, `2,000` Rounds)

| Conversion Path | AVX2 SIMD (`µs`/round) | Scalar Fallback (`µs`/round) | Measured Speedup |
|---|---:|---:|---:|
| **`f32 -> i24` MSB TPDF** (`LDAC 990` `S32`) | **`0.270 µs`** | `2.545 µs` | **`9.43×`** |
| **`f32 -> i16` TPDF** (`AAC VBR 5` / `SBC-XQ`) | **`0.289 µs`** | `2.010 µs` | **`6.96×`** |

### 2.2 Hardware Pacer & Virtual-Clock Drift Verification

| Measurement | Test Condition | Measured Result |
|---|---|---|
| **Live Windows `HighResTimer` Wake Jitter** | `60` real `5 ms` ticks (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` + `< 50 µs` QPC spin-tail, normal CLI priority) | `min 0.0 µs` · **`p50 123.2 µs` (`0.12 ms`)** · `p95 392.2 µs` · `p99 407.7 µs` · `max 464.6 µs` (`avg 149.7 µs`) |
| **Accelerated 1-Hour Rational Phase-Lock Drift** | Pipeline Integration Test (Mock-HCI) (`e2e_mock_hci`): `675,000` LDAC packets (`256 / 48,000 s`) & `360,000` `10 ms` rounds under synthetic wakeup jitter | **`< 0.1 ms`** (`0 ns` rational rounding error on `u128` phase anchor) |

*Note on live final-tick delta:* Because `PhaseLockedPacer` anchors tick `k` to `epoch + k * period` rather than chaining `now + period`, scheduling jitter on tick `k` never accumulates into tick `k + 1` (the `355.2 µs` end-of-run delta reflects single-tick normal-priority Windows scheduler latency on tick 60, not cumulative clock drift).

### 2.3 Offline Convert + Encode + Packetize Results (`48 kHz` Stereo, `667 B` Media MTU, `500` Timed Calls)

| Profile | PCM Input | Configured Bitrate | Measured Wire Payload | Packet Rate | Avg / Max Packet | Frames / Pkt | Encode Latency (`p50` / `p95` / `p99`) | Real-Time CPU Load | Hot-Loop RSS Delta |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|
| **LDAC 990** (`libldac`, `EQMID_HQ`) | AVX2 24-bit MSB TPDF `i32` | `990 kbps` | `991.50 kbps` | `187.50 pkt/s` | `661.0 B` / `661 B` (`677 B` ACL `<= 2-DH5`) | `2.00` | **`5.8` / `7.2` / `7.4 µs`** (`avg 6.17 µs`) | **`0.231%`** | `+8 KiB` (initial page fault) |
| **AAC VBR 5** (`fdk-aac`, Afterburner, `20 kHz` BW) | AVX2 16-bit TPDF `i16` | `250 kbps` cap (`244.1 kbps` AU peak + `16 B` LATM reserve) | `145.56 kbps` *(VBR 5 on 4-tone signal)* | `46.88 pkt/s` | `388.2 B` / `400 B` | `1.00` | **`180.5` / `191.8` / `209.8 µs`** (`avg 181.58 µs`) | **`0.851%`** | **`0 B`** |
| **SBC-XQ** (Rust Bluedroid, Dual-Ch BP `43`) | AVX2 16-bit TPDF `i16` | `552 kbps` | `553.00 kbps` | `125.25 pkt/s` | `551.9 B` / `553 B` (`569 B` ACL `<= 2-DH5`) | `2.99` | **`2.1` / `2.1` / `2.2 µs`** (`avg 2.09 µs`) | **`0.078%`** | **`0 B`** |

*Note on call granularity:* One `LDAC` / `SBC-XQ` encode call processes `128` PCM frames (`2.67 ms` of audio), whereas one `AAC-LC` encode call processes `1,024` PCM frames (`21.33 ms` of audio). Accordingly, `180.5 µs` per `21.33 ms` AAC access unit corresponds to `0.851%` of a single CPU core.

---

## 3. Reproducible A/B Comparison Methodology: Windows Native Bluetooth vs. BlueCaster

Use the following controlled protocol to evaluate objective differences on your own PC, Bluetooth adapter, and headphones/speakers.

### 3.1 Controlled Test Variables (Hold Constant Across Both Runs)
1. **Same Hardware & Placement:** Keep the PC, Bluetooth antenna orientation, distance to headphones (`~0.5–1.0 m`), and 2.4 GHz Wi-Fi traffic identical across both runs.
2. **Same Source Material & Volume:** Use lossless `48 kHz` / `24-bit` WAV/FLAC test tracks (plus a calibrated pink-noise / logarithmic sweep file for spectral analysis) at matched AVRCP playback volume.
3. **Optional Coexistence Stress Condition:** If testing single-radio BLE mouse coexistence, perform a continuous 60-second circular mouse movement + rapid click test at the same polling cadence in both runs.

### 3.2 Run A — Windows Native Bluetooth Baseline (`BTHUSB` / `BthA2dp`)
1. Confirm the adapter is on native Windows Bluetooth:
   ```powershell
   .\scripts\Restore-BluetoothAdapter.ps1 -VerifyOnly
   ```
2. Connect the headphones via Windows Bluetooth Settings and note the negotiated codec/format (Windows 10/11 native `BthA2dp` negotiates **SBC Joint Stereo ~328 kbps** or **AAC CBR** — never LDAC or Dual-Channel SBC-XQ).
3. Record objective observables:
   - **End-to-End Acoustic Latency:** Play an impulse / cross-correlation test signal (or use a loopback capture microphone placed against the earcup) and measure mouth-to-ear delay via cross-correlation (`pipeline::measure::analysis::delay` or REW / Audacity impulse alignment).
   - **High-Frequency Cutoff & Noise Floor:** Capture a 20 Hz–24 kHz sine sweep via a measurement microphone (or direct digital A2DP sink capture via `a2dp-sink`) and inspect high-frequency roll-off (e.g., ~16–17 kHz on Windows native SBC/AAC vs. ~20 kHz on `AAC VBR 5` and full 22–24 kHz on `LDAC 990` @ 48 kHz).
   - **Coexistence Glitch Count:** Observe audible dropouts during the 60-second BLE mouse movement test.

### 3.3 Run B — BlueCaster (`WinUSB` / `BTstack`)
1. Start BlueCaster (`.\scripts\Start-BlueCaster.ps1`) and connect the same target device in `LDAC 990`, `AAC VBR 5`, and `SBC-XQ` modes.
2. While actively streaming (both mouse-idle and during the 60-second BLE mouse movement test), capture live telemetry with `--benchmark-json`:
   ```powershell
   .\target\release\bluecaster-core.exe --benchmark-json --live-samples 20 --out bench_live_ldac990.json
   ```
3. Inspect the objective telemetry fields in `live_session` and `recent_log_telemetry`:
   - `negotiated_bitrate_kbps` (`990` / `250` / `552`)
   - `avg_packets_per_second` (`~187.5` for LDAC 990, `~46.9` for AAC VBR 5, `~125.0` for SBC-XQ)
   - `dropped_packets` and `capture_dropped_frames` (target: **`0`**)
   - `max_queue_depth` and `max_controller_backlog_ms`
   - `sink_delay_ms` (AVDTP Delay Reporting value from the headphones)
   - `encode_load_pct`, `encode_avg_us`, `encode_max_us`
   - `afh_in_use_channels` / `afh_usable_channels` and `rssi_dbm`
4. Repeat the identical acoustic latency (`pipeline::measure`) and frequency-sweep capture from Run A and compare the two datasets side-by-side.
5. Disconnect or restore native Windows Bluetooth and verify clean rollback:
   ```powershell
   .\scripts\Restore-BluetoothAdapter.ps1 -VerifyOnly
   ```
