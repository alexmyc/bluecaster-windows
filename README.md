# BlueCaster for Windows (`BlueCaster Hi-Fi`)

[![CI](https://github.com/alexmyc/bluecaster-windows/actions/workflows/ci.yml/badge.svg)](https://github.com/alexmyc/bluecaster-windows/actions/workflows/ci.yml)
[![Weekly Fuzz](https://github.com/alexmyc/bluecaster-windows/actions/workflows/fuzz.yml/badge.svg)](https://github.com/alexmyc/bluecaster-windows/actions/workflows/fuzz.yml)
[![Release](https://img.shields.io/github/v/release/alexmyc/bluecaster-windows?label=release)](https://github.com/alexmyc/bluecaster-windows/releases)
[![License: Apache-2.0 OR MIT](https://img.shields.io/badge/source%20license-Apache--2.0%20OR%20MIT-blue.svg)](LICENSE)
[![Distribution: Source-Only Builds](https://img.shields.io/badge/distribution-source--only%20(build%20with%20MSVC)-0078D6.svg)](#quickstart--portable-build-x86-64-v3)
[![Security Policy](https://img.shields.io/badge/security-SECURITY.md-brightgreen.svg)](SECURITY.md)

> [!NOTE]
> **Source-Only Release Policy & Non-Commercial Third-Party Terms:** Original Rust source code in this repository is dual-licensed under **Apache-2.0 OR MIT** (preserving upstream attribution to Seiya Funaoka's BlueCaster). GitHub Releases distribute source archives (`bluecaster-v*-source.zip`), CycloneDX SBOMs, and SHA-256 checksums only—compiled executables are not distributed. Building `bluecaster-core.exe` links **BTstack** (personal, non-commercial use only; commercial licenses are available from BlueKitchen GmbH) and **Fraunhofer FDK-AAC** (no patent license conveyed). See [LICENSE](LICENSE), [NOTICE](NOTICE), and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

**BlueCaster for Windows (`BlueCaster Hi-Fi`)** is a user-mode Bluetooth Classic A2DP audio stack in Rust and C/C++ FFI that streams **LDAC (up to 990 kbps)**, **AAC (VBR 5)**, and **SBC-XQ** on Windows over Microsoft's signed inbox `winusb.inf` driver, without requiring unsigned kernel drivers or disabling Secure Boot. It is an engineering fork of [BlueCaster](https://github.com/SeiyaFunaokaJP/BlueCaster) focused on deterministic Windows audio scheduling, fail-closed adapter lifecycle management, Medium-Integrity privilege separation, and single-adapter BLE HID mouse coexistence.

**Out of scope:** Bluetooth headset microphones / telephony profiles (HFP/SCO), LE Audio audio streaming, commercial binary distribution, and unattended operation on Bluetooth adapters not listed as verified in the [Hardware Validation Matrix](docs/hardware-validation-matrix.md).

---

## Problem & Architecture Overview

Windows does not ship an inbox user-selectable LDAC or high-bitrate SBC-XQ A2DP source, and installing third-party kernel drivers typically conflicts with Secure Boot, HVCI, or vendor wireless driver stability. This project runs the Bluetooth HCI, L2CAP, AVDTP, AVRCP, and BLE HOGP layers in user mode via `WinUSB`, switching the target USB Bluetooth adapter on demand when audio plays and restoring native Windows Bluetooth (`BTHUSB`) cleanly afterward.

```mermaid
flowchart LR
    App["Windows Audio Apps<br/>(WASAPI Shared / Exclusive)"]
    VBC["Dynamic Virtual Endpoint<br/>(24-bit / 48 kHz Stereo, Hidden When Idle)"]
    Cap["WASAPI Event Capture<br/>(MMCSS Pro Audio)"]
    Ring["Cache-Line Isolated SPSC Ring<br/>(rtrb · VirtualLock · Zero-Alloc)"]
    Conv["AVX2 SIMD TPDF DSP<br/>(24-bit MSB i32 / 16-bit TPDF)"]
    Enc["A2DP Encoders<br/>(LDAC 990 | AAC VBR 5 | SBC-XQ)"]
    BT["BTstack + Closed-Loop RF Telemetry<br/>(2-DH5/3-DH5 · AVRCP · BLE HOGP)"]
    USB["Overlapped WinUSB I/O Ring<br/>(VirtualLock Slabs · winusb.inf)"]
    Air["USB Bluetooth Radio<br/>(Audio Sink + BLE Mouse)"]

    App --> VBC
    VBC --> Cap
    Cap --> Ring
    Ring --> Conv
    Conv --> Enc
    Enc --> BT
    BT --> USB
    USB --> Air
```

See **[docs/architecture.md](docs/architecture.md)** for the crate layout, MMCSS threading model, and state machines.

### Key Engineering Components

- **Fail-Closed Driver Lifecycle & Crash Recovery ([`driver_journal.rs`](app/src/crates/win-sys/src/driver_journal.rs), [`Install-AutoStart.ps1`](scripts/Install-AutoStart.ps1)):** Persists pre-takeover adapter driver metadata with `FlushFileBuffers` and `MoveFileExW(MOVEFILE_WRITE_THROUGH)` in a 4-state Write-Ahead Log (`Prepared -> Committed -> Restoring -> Restored`) under ACL-locked `%ProgramData%\BlueCaster\` before calling `DiInstallDevice`. An `NT AUTHORITY\SYSTEM` boot task (`BlueCaster Hi-Fi Boot Recovery`) deployed in `%ProgramFiles%\BlueCaster\` restores native `BTHUSB` automatically if power loss or an unexpected exit leaves an adapter on `winusb.inf`, rejecting NTFS reparse points and refusing to overwrite corrupted or active dirty journals.
- **Medium-Integrity Privilege Separation ([`driver_broker.rs`](app/src/crates/win-sys/src/driver_broker.rs), [`docs/security-model.md`](docs/security-model.md)):** Runs `bluecaster-core.exe` at **Medium Integrity (`RunLevel Limited`)**, isolating untrusted over-the-air protocol parsing and C/C++ codecs away from SetupAPI and registry write privileges. PnP driver switching, journal recovery, MAC-scoped `BTHENUM` profile guarding, and `VBAudioVACWDM` virtual endpoint lifecycle actions are delegated over an SDDL-restricted local named pipe to `BlueCasterDriverBroker`, a minimal `LocalSystem` SCM service enforcing a 5-verb typed allowlist (`#[serde(deny_unknown_fields)]`), server-derived `%ProgramData%\BlueCaster\` paths, and installer user SID binding. Pairing keys never cross broker IPC: initial import and rotated-key sync use explicit UAC (`bluecaster-driver.exe export-windows-keys` / `write-windows-keys`) into user-scoped DPAPI (`BCDPAPI1`), keeping normal disconnects prompt-free.
- **Low-Jitter Real-Time Audio Path ([`hires_timer.rs`](app/src/crates/win-sys/src/hires_timer.rs), [`simd_dsp.rs`](app/src/crates/win-sys/src/simd_dsp.rs), [`winusb_ring.rs`](app/src/crates/win-sys/src/winusb_ring.rs), [`packetizer.rs`](app/src/crates/pipeline/src/packetizer.rs)):** Combines `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` with a `< 50 µs` QPC phase-locked loop (`PhaseLockedPacer`), `VirtualLock`-pinned cache-line-aligned SPSC rings (`rtrb`), runtime-dispatched AVX2 TPDF dithering (`24-bit` MSB-aligned `i32` for LDAC; `16-bit` TPDF for AAC and SBC-XQ), `2-DH5`/`3-DH5` EDR packet-size boundary alignment, closed-loop ACL RTT/RSSI/LQ tracking, and a pre-allocated overlapped WinUSB bulk OUT ring (`hEvent | 1`).
- **Windows Integration & Radio Coexistence ([`ldac_auto.rs`](app/src/core/src/ldac_auto.rs), [`audio_policy.rs`](app/src/crates/win-sys/src/audio_policy.rs), [`tray_flyout.rs`](app/src/crates/win-sys/src/tray_flyout.rs)):** Dynamically unhides and renames `CABLE In 16ch` (`<Headphone> (BlueCaster Hi-Fi)`) while leaving built-in laptop speakers untouched and unmuted, mirrors AVRCP Absolute Volume to the native Windows Volume OSD, pauses playing media cleanly before handover to avoid pre-takeover bursts, avoids background probes from stealing active phone Multipoint sessions, and supports simultaneous BLE HOGP mouse input on the same adapter.

---

> [!IMPORTANT]
> **Adapter Recovery Guarantees & Manual Restore**
>
> Switching to `winusb.inf` suspends native Windows Bluetooth on that adapter until restored. Automatic rollback runs on headphone disconnect, tray `Disconnect`, app exit, Windows logoff/shutdown (`WM_ENDSESSION`), system sleep (`PowerEvent::Suspend`), and next boot if a prior session crashed.
>
> ```powershell
> # Restore native Windows Bluetooth at any time (Administrator PowerShell):
> .\scripts\Restore-BluetoothAdapter.ps1
>
> # Read-only adapter health and pin check (makes zero system changes):
> .\scripts\Restore-BluetoothAdapter.ps1 -VerifyOnly
> ```

---

## Verification Scope & Limitations

This project distinguishes directly tested physical hardware behavior from automated CI, mock-transport simulations, and intentionally out-of-scope targets:

| Area | Verification Basis | Observed Result / Current Limitation |
|---|---|---|
| **Windows 10 x64 (`Build 19045`) + Intel AX200 (`8087:0029`)** | **Physical Hardware** | Reboot-free `BTHUSB <-> winusb.inf` switching, warm-boot firmware reuse, `LDAC 990` / `AAC VBR 5` (Sony WH-1000XM4, Technics EAH-AZ80), `SBC-XQ` (Marshall Emberton II), simultaneous Logitech MX Master 3 BLE HOGP mouse input, and WAL sleep/crash rollback verified on the maintainer's laptop |
| **DSP, Timers & Audio Pipeline Latency (`v2.0.0`)** | **Local Benchmark (`--benchmark-json`)** | Measured on maintainer Windows 10 machine (`500` rounds): AVX2 TPDF DSP `0.270 µs` (`9.43x` vs scalar, 24-bit LDAC) and `0.289 µs` (`6.96x` vs scalar, 16-bit AAC/SBC-XQ); convert+encode+packetize p50 `5.8 µs` / `0.23%` CPU (LDAC 990), `180.5 µs` / `0.85%` CPU (AAC VBR 5), `2.1 µs` / `0.08%` CPU (SBC-XQ); `123.2 µs` p50 `HighResTimer` wake jitter ([`docs/benchmarks.md`](docs/benchmarks.md)) |
| **Hot-Path Allocation & Protocol State Machines** | **CI + Mock-HCI Tests** | `2,444` workspace unit/integration tests pass (`0` failures, `clippy -D warnings`); `e2e_mock_hci.rs` verifies 30,000+ AVDTP frames, `< 0.1 ms` 1-hour virtual-clock drift, ACL credit stalls, and simulated surprise USB removal; `a2dp_no_alloc.rs` & `le_no_alloc.rs` verify `0 B` steady-state heap allocation |
| **Parser Fuzzing & Binary Security Headers** | **CI + Weekly libFuzzer** | PE32+ release checks assert `DYNAMIC_BASE`, `NX_COMPAT`, and `GUARD_CF` on every build (`19/24` crates have zero `unsafe`, `16` `#![forbid(unsafe_code)]`); `fuzz_avdtp_negotiation` & `fuzz_hid_descriptor` run weekly under Linux libFuzzer + ASan with `0` crashes recorded |
| **Windows 11 & Non-AX200 Adapters** | **Untested on Hardware** | Windows 11 uses identical Win32 APIs and builds cleanly in CI, but has not been physically tested by the maintainer. Upstream driver paths (`AX201`/`AX210`/`BE200`, Realtek, CSR, MediaTek) are blocked by default until passed with `--allow-untested` ([`docs/hardware-validation-matrix.md`](docs/hardware-validation-matrix.md)) |
| **HFP/SCO Microphone & LE Audio** | **Out of Scope** | Supports A2DP source, AVRCP, and BLE HID mouse/keyboard input only; Bluetooth headset microphone/call profiles and LC3 LE Audio streaming are not implemented |

---

## Controller Policy & Safety Overrides

Only `Intel AX200 (8087:0029)` is classified `MaintainerHardwareTested` and permitted by default; all other adapters require explicit interactive CLI flags (see [`docs/hardware-validation-matrix.md`](docs/hardware-validation-matrix.md)):

| Tier | Policy Basis | Default Behavior |
|---|---|---|
| **Tier 1 (`8087:0029`)** | `MaintainerHardwareTested` | Permitted by default |
| **Tier 1 (Other Intel, Realtek, CSR, MediaTek)** | `UpstreamDriverPath` (hardware-untested) | Refused unless interactive `--allow-untested` is passed |
| **Tier 2 (Qualcomm, unlisted vendor PIDs, others)** | `Experimental` | Refused unless interactive `--allow-experimental` is passed |
| **Tier 3 (Unrecognized VID:PID)** | `Unknown` | Refused unless interactive `--force-unsupported` is passed |

> [!WARNING]
> When running elevated or in scheduled `--ldac-auto` mode, all safety-bypass booleans in user-editable `config/ldac_config.json` are ignored.
> - `--skip-recovery-check` disables the mandatory `BlueCaster Hi-Fi Boot Recovery` preflight check; crashes while holding `winusb.inf` will require manual Administrator recovery (`scripts\Restore-BluetoothAdapter.ps1`).
> - `--allow-untested` / `--allow-experimental` / `--force-unsupported` override adapter validation guards and can require a USB reset or cold reboot if an unverified controller fails firmware initialization.

---

## Quickstart & Portable Build (`x86-64-v3`)

GitHub Releases are source-only (`bluecaster-v*-source.zip`, bundling the main repository alongside the pinned `extern/btstack` [minus unused embedded MCU `port/` assets], `extern/libldac`, and `extern/fdk-aac` source trees for offline builds, plus commit-pinned CycloneDX `sbom.json` with nested C components and `SHA256SUMS.txt`). Build locally on an `x86-64-v3` Windows 10/11 `x64` machine with Rust (`rust-toolchain.toml`), Visual Studio 2022+ C++ Desktop Workload (`MSVC`), Git, and PowerShell 5.1+:

```powershell
git clone --recursive https://github.com/alexmyc/bluecaster-windows.git
cd bluecaster-windows

# Local (.gitignored) runtime configuration:
Copy-Item config\ldac_config.example.json config\ldac_config.json
# Optional: machine-local driver INF pinning
# Copy-Item config\adapter_pin.example.json config\adapter_pin.json

# Run tests, lints, fuzz unit smoke tests, and release build (x86-64-v3 + CFG):
.\scripts\build.ps1 -Test
.\scripts\build.ps1 -Clippy
cargo test --manifest-path fuzz/Cargo.toml
.\scripts\build.ps1 -Release
```
*(Optional native CPU build for local-only use: `.\scripts\build.ps1 -Release -Native`.)*

```powershell
# Reproducible local benchmark (non-destructive, zero driver changes):
.\target\release\bluecaster-core.exe --benchmark-json --out benchmark_result.json

# Optional: configure WHQL-signed VB-CABLE (SHA-256 verified) & protected logon service:
.\scripts\Install-VirtualAudioEndpoint.ps1
.\scripts\Install-AutoStart.ps1 -StartNow
```

---

## Documentation

- **[System Architecture](docs/architecture.md)** — Pipeline stages, crate workspace layout, MMCSS threading, and state machines.
- **[Security Model & Threat Analysis](docs/security-model.md)** — Medium-Integrity broker (`BlueCasterDriverBroker`), ACL-hardened Boot Recovery, DPAPI/SDDL key handling, and fuzzing.
- **[Hardware Validation Matrix](docs/hardware-validation-matrix.md)** — Verified vs. upstream-path adapters and tested target headphones/peripherals.
- **[Benchmarks & Methodology](docs/benchmarks.md)** — `--benchmark-json` measurements and reproducible test methodology.
- **[Security Policy](SECURITY.md)**, **[Changelog](CHANGELOG.md)**, **[License](LICENSE)**, **[Notice](NOTICE)**, and **[Third-Party Notices](THIRD_PARTY_NOTICES.md)**.

---

## Licensing, Firmware & Trademarks

- **Source License:** Dual-licensed under **`Apache-2.0 OR MIT`** (`Copyright (c) 2026 Seiya Funaoka` upstream BlueCaster; `Copyright (c) 2026 BlueCaster Hi-Fi Contributors`). Releases are source archives only; no compiled binaries are published.
- **Third-Party Libraries:** Local builds compile and link BlueKitchen **BTstack** (personal, non-commercial use only; commercial licensing: `contact@bluekitchen-gmbh.com`), Android/Sony **libldac** (`Apache-2.0` + `NOTICE`, not Sony-certified), **Fraunhofer FDK-AAC** (no patent license; GPL-incompatible), Bluedroid **SBC** (`Apache-2.0`), and **liblc3** (`Apache-2.0`).

This software may read firmware from vendor Bluetooth drivers already installed on your PC, or download Realtek firmware from the `linux-firmware` project, to initialize your own adapter. No firmware is distributed with this project. Vendor license terms apply.

Intel, Logitech, Qualcomm, aptX, MediaTek, Realtek, Broadcom, Microsoft, Sony, LDAC, Bluetooth, Japan Audio Society marks, and all product names belong to their respective owners and are used only to describe compatibility. No endorsement is implied.
