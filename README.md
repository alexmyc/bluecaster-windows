# BlueCaster for Windows (Bluetooth Hi-Fi)

[![CI](https://github.com/alexmyc/bluecaster-windows/actions/workflows/ci.yml/badge.svg)](https://github.com/alexmyc/bluecaster-windows/actions/workflows/ci.yml)
[![Weekly Fuzz](https://github.com/alexmyc/bluecaster-windows/actions/workflows/fuzz.yml/badge.svg)](https://github.com/alexmyc/bluecaster-windows/actions/workflows/fuzz.yml)
[![Release](https://img.shields.io/github/v/release/alexmyc/bluecaster-windows?label=release)](https://github.com/alexmyc/bluecaster-windows/releases)
[![License: Apache-2.0 OR MIT](https://img.shields.io/badge/source%20license-Apache--2.0%20OR%20MIT-blue.svg)](LICENSE)
[![Binaries: Non-Commercial (BTstack)](https://img.shields.io/badge/binaries-personal%20%2F%20non--commercial%20(BTstack)-orange.svg)](THIRD_PARTY_NOTICES.md)
[![OS: Win10 Tested | Win11 Compatible](https://img.shields.io/badge/OS-Win10%20Tested%20%7C%20Win11%20Compatible-0078D6.svg)](docs/hardware-validation-matrix.md)
[![Security Policy](https://img.shields.io/badge/security-SECURITY.md-brightgreen.svg)](SECURITY.md)

> [!NOTE]
> **License & Non-Commercial Binary Notice:** Source code in this repository is dual-licensed under **Apache-2.0 OR MIT** (preserving upstream BlueCaster attribution to Seiya Funaoka). Compiled `bluecaster-core.exe` binaries statically link **BTstack** (personal, non-commercial use only; commercial licenses available from BlueKitchen GmbH) and **Fraunhofer FDK-AAC** (no patent license; GPL-incompatible). See [LICENSE](LICENSE), [NOTICE](NOTICE), and [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

**BlueCaster for Windows (Bluetooth Hi-Fi)** (`bluecaster-windows`) is a user-mode Bluetooth Classic A2DP audio stack in Rust and C/C++ FFI that streams **LDAC 990 kbps**, **AAC VBR 5**, and **SBC-XQ** on Windows over Microsoft's signed inbox `winusb.inf` driver — without disabling Secure Boot, installing unsigned kernel drivers, or buying an external USB dongle. It is built for Windows audio enthusiasts and systems engineers who want high-bitrate wireless audio and simultaneous BLE mouse coexistence on a laptop's built-in Bluetooth adapter, backed by crash-safe native Bluetooth recovery. **You should not use this** if you need Bluetooth headset microphone/telephony profiles (HFP/SCO), LE Audio streaming, commercial binary redistribution, or an unattended plug-and-play setup on hardware not yet tested in the [Hardware Validation Matrix](docs/hardware-validation-matrix.md).

*Hardened Windows systems fork of [BlueCaster](https://github.com/SeiyaFunaokaJP/BlueCaster) (displayed as **Bluetooth Hi-Fi** in the Windows system tray and virtual playback endpoint).*
*OS Validation Status: **Windows 10 (Build 19045): Maintainer Hardware-Tested | Windows 11: Architecturally Compatible (Pending Maintainer Hardware Run)**.*

### Engineering Highlights at a Glance (`v2.0.4`)

| Dimension | Verified Result | Evidence |
|---|---|---|
| **AVX2 SIMD TPDF Audio DSP** | **`0.270 µs`** (`9.43×` vs scalar) 24-bit MSB `LDAC` · **`0.289 µs`** (`6.96×` vs scalar) 16-bit `AAC`/`SBC-XQ` per 10 ms round | [`simd_dsp.rs`](app/src/crates/win-sys/src/simd_dsp.rs), [`--benchmark-json`](docs/benchmarks.md) |
| **Audio Pipeline Latency** | **`5.8 µs`** p50 (`0.23%` CPU) LDAC 990 · **`180.5 µs`** p50 (`0.85%` CPU) AAC VBR 5 · **`2.1 µs`** p50 (`0.08%` CPU) SBC-XQ | [`--benchmark-json`](docs/benchmarks.md) |
| **Sub-ms Clocking & Memory Discipline** | **`123.2 µs`** p50 Windows `HighResTimer` wake jitter · **`< 0.1 ms`** 1-hour virtual-clock drift · **`0 B`** hot-loop Rust heap alloc · `VirtualLock` RAM pinning & 64 B cache-line isolation | [`hires_timer.rs`](app/src/crates/win-sys/src/hires_timer.rs), [`mem_lock.rs`](app/src/crates/win-sys/src/mem_lock.rs), [`a2dp_no_alloc.rs`](app/src/crates/pipeline/tests/a2dp_no_alloc.rs) |
| **Zero-Alloc Overlapped WinUSB & EDR Packing** | Pre-allocated `VirtualLock` `OVERLAPPED` bulk TX ring (`hEvent \| 1`), `2-DH5`/`3-DH5` baseband slot alignment, live closed-loop ACL RTT / RSSI / LQ telemetry | [`winusb_ring.rs`](app/src/crates/win-sys/src/winusb_ring.rs), [`packetizer.rs`](app/src/crates/pipeline/src/packetizer.rs) |
| **Privilege Separation & Binary Hardening** | **Medium-Integrity (`RunLevel Limited`) `bluecaster-core.exe`** + minimal `LocalSystem` **5-verb** `BlueCasterDriverBroker` (server-derived `%ProgramData%` paths, installer SID binding, per-command authorization, zero `BTHPORT\Parameters\Keys` broker reads/writes, strictly typed `BrokerResult`, UAC-only key export & restart-persistent conditional UAC key write-back on rotation); **`19/24`** zero-`unsafe` crates (**`16`** `#![forbid(unsafe_code)]`); CI-asserted PE **`GUARD_CF` + `DYNAMIC_BASE` + `NX_COMPAT`** | [`driver_broker.rs`](app/src/crates/win-sys/src/driver_broker.rs), [`docs/security-model.md`](docs/security-model.md) |
| **Automated Verification & Chaos Testing** | **`2,436`** passing workspace tests (`0` failures, `0` warnings) incl. **Pipeline Integration Test (Mock-HCI)** (30,000+ frames, 1-hour drift, ACL stall & USB surprise-removal chaos) + weekly libFuzzer + ASan (`0` crashes) | [`e2e_mock_hci.rs`](app/src/crates/pipeline/tests/e2e_mock_hci.rs), [`.github/workflows/ci.yml`](.github/workflows/ci.yml) |
| **Crash & Driver Safety** | 4-state atomic WAL `DriverJournal` + ACL-locked `%ProgramFiles%\BlueCaster\` & `%ProgramData%\BlueCaster\` `SYSTEM` Boot Recovery | [`driver_journal.rs`](app/src/crates/win-sys/src/driver_journal.rs), [`Install-AutoStart.ps1`](scripts/Install-AutoStart.ps1) |

---

> [!IMPORTANT]
> **First-Screen Safety & One-Command Native Bluetooth Restore**
>
> While streaming, BlueCaster temporarily binds your USB Bluetooth adapter to Microsoft's inbox `winusb.inf` driver, suspending native Windows Bluetooth on that adapter until restored.
>
> - **Automatic Fail-Safe Rollback:** Restores native Windows Bluetooth automatically on headphone disconnect, tray `Disconnect`, app exit, Windows logoff/shutdown (`WM_ENDSESSION`), system sleep (`PowerEvent::Suspend`), and crash/power-loss reboot via a strict 4-state Write-Ahead Log (`DriverJournal`) plus an ACL-hardened `NT AUTHORITY\SYSTEM` Boot Recovery task deployed in `%ProgramFiles%\BlueCaster\` with journal & logs isolated in `%ProgramData%\BlueCaster\`.
> - **One-Command Manual Restore (any time, Administrator PowerShell):**
>   ```powershell
>   .\scripts\Restore-BluetoothAdapter.ps1
>   # Or directly via the driver helper:
>   .\target\release\bluecaster-driver.exe restore
>   ```
> - **Read-Only Health Check (zero system changes):**
>   ```powershell
>   .\scripts\Restore-BluetoothAdapter.ps1 -VerifyOnly
>   ```

---

## What Changed vs. Upstream BlueCaster

While Seiya Funaoka's upstream [BlueCaster](https://github.com/SeiyaFunaokaJP/BlueCaster) proved that a user-mode WinUSB + BTstack A2DP stack works on Windows without unsigned kernel drivers, daily driving it on a laptop's sole built-in Bluetooth adapter requires strict PnP lifecycle safeguards, crash/sleep recovery, secret protection, and single-radio peripheral coexistence. This fork hardens that prototype into a daily-driver Windows audio subsystem with transactional WAL driver recovery, ACL-locked `%ProgramFiles%\BlueCaster\` deployment, DPAPI/SDDL key handling, native Windows tray + Volume OSD UX, and simultaneous BLE HID mouse coexistence:

- **Strict 4-State WAL `DriverJournal` & ACL-Hardened `SYSTEM` Boot Recovery ([driver_journal.rs](app/src/crates/win-sys/src/driver_journal.rs), [fs.rs](app/src/crates/win-sys/src/fs.rs), [Install-AutoStart.ps1](scripts/Install-AutoStart.ps1)):** Persists pre-takeover driver metadata with `FlushFileBuffers` + `MoveFileExW(MOVEFILE_WRITE_THROUGH)` *before* `DiInstallDevice`, resolves `%ProgramData%\BlueCaster\` and `%ProgramFiles%\BlueCaster\` strictly via `SHGetKnownFolderPath` (never environment variables), fails closed on corrupted/unreadable or already-dirty journals (refusing silent overwrite until reconciled), requires valid Bluetooth class/service metadata (or recognized BT controller VID:PID) before `restore-dirty` touches PnP, rejects NTFS reparse points/symlinks (`FILE_FLAG_OPEN_REPARSE_POINT`), deploys both `bluecaster-driver.exe` and `bluecaster-core.exe` into ACL-locked `%ProgramFiles%\BlueCaster\` (printing SHA-256 hashes), installs & verifies Boot Recovery before interactive auto-start, and enforces mandatory Boot Recovery preflight before takeover (`--skip-recovery-check` to bypass).
- **Fail-Closed `ControllerPolicy` & Per-Machine Pinning Decoupling ([controller_policy.rs](app/src/crates/win-sys/src/controller_policy.rs), [docs/hardware-validation-matrix.md](docs/hardware-validation-matrix.md), [adapter_pin.example.json](config/adapter_pin.example.json)):** Separates `MaintainerHardwareTested` from hardware-untested `UpstreamDriverPath`, `Experimental`, and `Unknown` controllers—allowing **only** `MaintainerHardwareTested` (`Intel AX200 8087:0029`) by default while requiring explicit opt-in (`--allow-untested` / `allow_untested = true`) for hardware-untested adapters—and decouples optional INF/version pinning into `.gitignore`d `config/adapter_pin.json`.
- **Reboot-Free Built-In Adapter Switching & Crash-Safe Persistence ([driver.rs](app/src/crates/win-sys/src/driver.rs), [clippy.toml](clippy.toml), [Restore-BluetoothAdapter.ps1](scripts/Restore-BluetoothAdapter.ps1)):** Adds full BLE+Classic radio quiescing before `BTHUSB -> winusb.inf`, automatic USB port reset recovery when PnP reports pending restart, and crash-safe persistence enforced workspace-wide via `clippy.toml` (`disallowed-methods` banning raw `std::fs::write` in production code).
- **Zero-Plaintext Secret Transport, Memory Hardening & Fuzzing ([secret_pipe.rs](app/src/crates/win-sys/src/secret_pipe.rs), [dpapi.rs](app/src/crates/win-sys/src/dpapi.rs), [docs/security-model.md](docs/security-model.md), [fuzz/](fuzz/)):** Streams `BTHPORT\Parameters\Keys` exclusively across one-shot SDDL-restricted memory-only named pipes (`PIPE_REJECT_REMOTE_CLIENTS`) with volatile zeroization into Windows DPAPI (`BCDPAPI1`), enforces Control Flow Guard (`/guard:cf`), ASLR, and NX across Rust and C/C++ FFI (verified on release PE headers in CI), and adds OS-independent pure-Rust `fuzz/` harnesses (`fuzz_avdtp_negotiation`, `fuzz_hid_descriptor`).
- **Zero-Blast, Anti-Phone-Hijack Windows UX ([tray_flyout.rs](app/src/crates/win-sys/src/tray_flyout.rs), [tray_badge.rs](app/src/crates/win-sys/src/tray_badge.rs), [ldac_auto.rs](app/src/core/src/ldac_auto.rs), [bt_profile_guard.rs](app/src/crates/win-sys/src/bt_profile_guard.rs), [Install-VirtualAudioEndpoint.ps1](scripts/Install-VirtualAudioEndpoint.ps1)):** Replaces the GPUI desktop window with a lightweight native Win32 tray flyout, dynamic `LDAC` / `AAC` / `SBC` tray badges, a hidden-when-idle dynamic virtual playback endpoint (`CABLE In 16ch`), AVRCP Absolute Volume sync driving the native Windows top-left Volume OSD, idempotent SMTC pause-only pre-takeover burst protection, explicit-intent standby rules (never stealing active phone connections), and post-`Disconnect` native profile quarantine.
- **Sub-ms Hardware Clocking, Physical RAM Pinning, AVX2 TPDF DSP & Overlapped WinUSB Ring ([hires_timer.rs](app/src/crates/win-sys/src/hires_timer.rs), [mem_lock.rs](app/src/crates/win-sys/src/mem_lock.rs), [simd_dsp.rs](app/src/crates/win-sys/src/simd_dsp.rs), [winusb_ring.rs](app/src/crates/win-sys/src/winusb_ring.rs), [packetizer.rs](app/src/crates/pipeline/src/packetizer.rs)):** Replaces coarse sleeps with `CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` + `< 50 µs` QPC spin-tail `PhaseLockedPacer` (`123.2 µs` p50 live wake jitter, `< 0.1 ms` 1-hour virtual-clock drift), pins audio/USB slabs via `VirtualLock` with `#[repr(align(64))]` cache-line isolation, dispatches runtime AVX2 8-lane TPDF dithering (`9.43×` speedup on 24-bit LDAC, `6.96×` on 16-bit AAC/SBC-XQ), aligns AVDTP frames strictly to `2-DH5`/`3-DH5` baseband slots with live closed-loop ACL RTT/RSSI/LQ telemetry, and drives direct `WinUsb_WritePipe` (`hEvent | 1`) over a pre-allocated overlapped slab ring.
- **True Medium-Integrity Privilege Separation (`BlueCasterDriverBroker`) ([driver_broker.rs](app/src/crates/win-sys/src/driver_broker.rs), [Install-AutoStart.ps1](scripts/Install-AutoStart.ps1), [docs/security-model.md](docs/security-model.md)):** Runs `bluecaster-core.exe` unprivileged at **Medium Integrity (`RunLevel Limited`)** while delegating strictly 5 allowlisted PnP/virtual-audio verbs (`AssignWinUsb`, `RestoreNative`, `RecoverDirtyJournal`, `GuardBtAudioProfiles`, `ManageVirtualAudioEndpoint`) with closed non-secret `BrokerResult` replies to a minimal `LocalSystem` SCM broker (`bluecaster-driver.exe broker-service`, zero codecs/BTstack/network) with server-derived `%ProgramData%\BlueCaster\` paths, live PnP + fail-closed `ControllerPolicy` verification, installer user SID binding (`broker_allowed_sid.txt`), per-command `authorize_command`, `GetSecurityInfo` (`SYSTEM`/`Administrators` owner) verification, zero `BTHPORT\Parameters\Keys` reads or writes over broker IPC, zero-UAC normal disconnects when pairing keys are unchanged, and automatic explicit UAC `write-windows-keys` sync only when session pairing keys are added or rotated.
- **Pipeline Integration Test (Mock-HCI), Zero-Alloc & Benchmarks ([e2e_mock_hci.rs](app/src/crates/pipeline/tests/e2e_mock_hci.rs), [a2dp_no_alloc.rs](app/src/crates/pipeline/tests/a2dp_no_alloc.rs), [benchmark.rs](app/src/core/src/benchmark.rs)):** Verifies 30,000+ bit-exact AVDTP frames across `LDAC 990` (`2-DH5`/`3-DH5`) and `SBC-XQ`, 1-hour accelerated clock drift `< 0.1 ms`, AX200 4-slot ACL credit stall recovery, simulated USB surprise removal (`ERROR_DEVICE_NOT_CONNECTED = 1167`) + WAL rollback, zero steady-state allocations across all active codecs, and reproducible `--benchmark-json` (`schema_version = 2`) telemetry.

---

## System Architecture

```mermaid
flowchart LR
    App["Windows Audio Apps<br/>(WASAPI Shared / Exclusive)"]
    VBC["Dynamic Virtual Endpoint<br/>(24-bit / 48 kHz Stereo, Hidden When Idle)"]
    Cap["WASAPI Event Capture<br/>(MMCSS Pro Audio)"]
    Ring["Cache-Line Isolated SPSC Ring<br/>(rtrb · VirtualLock · Zero-Alloc)"]
    Conv["AVX2 SIMD TPDF DSP<br/>(LDAC: 24-bit MSB i32 · 9.43x)<br/>(AAC/SBC-XQ: 16-bit TPDF · 6.96x)"]
    Enc["Lossy A2DP Encoders<br/>(LDAC 990 | AAC VBR 5 | SBC-XQ)"]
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

See **[docs/architecture.md](docs/architecture.md)** for the crate dependency graph, MMCSS threading model, and `AutoSwitchMachine` + `DriverJournal` state machines.

---

## Hardware Validation Summary

BlueCaster enforces a fail-closed controller policy and clearly separates hardware directly validated by this fork's maintainer from upstream driver paths that remain hardware-untested here (full breakdown in **[docs/hardware-validation-matrix.md](docs/hardware-validation-matrix.md)**):

| Tier | Validation Basis | Default Policy | Controllers |
|---|---|---|---|
| **Tier 1 (Maintainer Tested)** | **Maintainer Hardware-Tested** | **Allowed by default** | **Intel Wi-Fi 6 AX200 (`8087:0029`)** — physically verified across reboot-free `BTHUSB <-> winusb.inf`, warm-boot firmware reuse, `LDAC 990` / `AAC VBR 5` / `SBC-XQ`, simultaneous Logitech MX Master 3 BLE mouse coexistence, and crash/sleep rollback |
| **Tier 1 (Upstream Path)** | **Upstream Driver/Loader Path (Hardware-Untested)** | **Refused by default** *(explicit interactive `--allow-untested` CLI flag required)* | Other Intel (`AX201`, `AX210`, `AX211`, `BE200`, `9260`, `9560`, `8265`), Realtek (`RTL8761BU`..`8852BU`, TP-Link UB500/UB600, ASUS USB-BT500), CSR8510, ASUS USB-BT400, MediaTek (`MT7921`, `MT7925`) |
| **Tier 2** | **Experimental** | **Refused by default** *(explicit interactive `--allow-experimental` CLI flag required)* | Qualcomm ROME / WCN / AR30xx, unlisted vendor PIDs, Barrot, Marvell, Actions |
| **Tier 3** | **Unknown** | **Strictly refused** *(explicit interactive `--force-unsupported` CLI flag required)* | Any unrecognized USB `VID:PID` |

> [!WARNING]
> **Safety-Bypass CLI Flags — Understand the Risk Before Overriding:**
> *(When running elevated or in scheduled `--ldac-auto` mode, all four bypass booleans in user-writable `config/ldac_config.json` are ignored — they can only be enabled via explicit interactive CLI flags.)*
> - `--skip-recovery-check`: Disables the mandatory `Bluetooth Hi-Fi Boot Recovery` preflight check. If the process crashes, is force-killed, or loses power while holding `winusb.inf`, Windows will **not** automatically restore native Bluetooth on the next boot (manual Administrator recovery via `scripts\Restore-BluetoothAdapter.ps1` will be required).
> - `--allow-untested`: Permits WinUSB takeover on `UpstreamDriverPath` adapters that have **not** been physically verified by this fork's maintainer. Keep a wired mouse/touchpad ready in case the adapter requires a manual restore or USB reset.
> - `--allow-experimental`: Permits WinUSB takeover on controllers with partial/unverified firmware or warm-boot behavior (e.g., Qualcomm, unlisted vendor PIDs), which may fail to initialize or require a cold power cycle to recover native Bluetooth.
> - `--force-unsupported`: Overrides all VID:PID controller guards, including unrecognized USB devices (`Tier 3`). Passing an incorrect USB instance ID can unbind a non-Bluetooth USB peripheral until manually restored in Device Manager.

---

## Engineering & Security Highlights

- **Secure Boot & HVCI Safe:** 100% user-mode Bluetooth stack over Microsoft's signed inbox `winusb.inf` driver; zero unsigned kernel code.
- **Memory & Binary Hardening:** **19 of 24** active workspace crates contain zero `unsafe` code (**16** enforced via `#![forbid(unsafe_code)]`), compiled for portable **`x86-64-v3`** (with startup CPUID preflight) and hardened with MSVC Control Flow Guard (`/guard:cf`), 64-bit ASLR, NX, and static CRT. Counting-allocator hot-path tests (`a2dp_no_alloc.rs`, `le_no_alloc.rs`) prove zero steady-state Rust heap allocations per audio round across `LDAC 990`, `SBC-XQ`, and `AAC VBR 5`.
- **SHA-Pinned CI, Release PE Verification & Fuzz Harnesses (CI Smoke-Tested + Scheduled Weekly Runs):** GitHub Actions CI ([.github/workflows/ci.yml](.github/workflows/ci.yml)) pins all third-party actions to immutable commit SHAs (monitored weekly by [.github/dependabot.yml](.github/dependabot.yml)), runs `cargo fmt`, `cargo clippy --workspace --all-targets -- -D warnings`, full `cargo test --workspace`, `cargo-deny`, `cargo-audit`, builds `--release --locked` binaries and asserts `GUARD_CF` + `DYNAMIC_BASE` + `NX_COMPAT` PE headers, and smoke-tests pure-Rust fuzz targets (`fuzz_avdtp_negotiation`, `fuzz_hid_descriptor`); [.github/workflows/fuzz.yml](.github/workflows/fuzz.yml) runs scheduled weekly 5-minute `cargo fuzz` passes on Linux with libFuzzer + ASan and cached corpora.
- **Measured Pipeline Efficiency (`v2.0.0`):** On Windows 10 x64 (`--benchmark-json --frames 500`), AVX2 TPDF DSP runs at `0.270 µs` (`9.43×` vs scalar) for 24-bit LDAC and `0.289 µs` (`6.96×` vs scalar) for 16-bit AAC/SBC-XQ; full convert + encode + packetize latency measures `5.8 µs` p50 (`0.23%` CPU) for `LDAC 990`, `180.5 µs` p50 (`0.85%` CPU, `0 B` RSS delta) for `AAC VBR 5`, and `2.1 µs` p50 (`0.08%` CPU, `0 B` RSS delta) for `SBC-XQ`; live Windows `HighResTimer` wake jitter measures `123.2 µs` p50. See **[docs/benchmarks.md](docs/benchmarks.md)**.

---

## Quickstart & Portable Build (`x86-64-v3`)

### Prerequisites
- **OS:** **Windows 10 (Build 19045): Maintainer Hardware-Tested | Windows 11: Architecturally Compatible (Pending Maintainer Hardware Run)** (`x64`)
- **CPU:** Any `x86-64-v3` processor (Intel 4th-Gen Haswell+ / AMD Ryzen Zen 1+)
- **Toolchain:** Rust (`rust-toolchain.toml`), Visual Studio 2022+ C++ Desktop Workload (`MSVC`), Git, Windows PowerShell 5.1+

### 1. Clone & Configure
```powershell
git clone --recursive https://github.com/alexmyc/bluecaster-windows.git
cd bluecaster-windows

# Copy sanitized templates to your local (.gitignored) config files:
Copy-Item config\ldac_config.example.json config\ldac_config.json
# Optional: only if you want to pin a specific built-in adapter INF/version:
# Copy-Item config\adapter_pin.example.json config\adapter_pin.json
```

### 2. Verify, Fuzz-Check & Build
```powershell
# Non-destructive workspace unit, protocol & security tests (zero driver changes):
.\scripts\build.ps1 -Test

# Lint with warnings denied & smoke-test pure-Rust fuzz targets:
.\scripts\build.ps1 -Clippy
cargo test --manifest-path fuzz/Cargo.toml

# Build portable x86-64-v3 + Control Flow Guard release binaries:
.\scripts\build.ps1 -Release
```
*(For a local-only `-C target-cpu=native` build on your own machine, pass `.\scripts\build.ps1 -Release -Native`.)*

### 3. Run Non-Destructive Benchmark & Telemetry Check
```powershell
.\target\release\bluecaster-core.exe --benchmark-json --out benchmark_result.json
```

### 4. Optional: Virtual Playback Endpoint & Protected Auto-Start
```powershell
# Downloads official WHQL-signed VB-CABLE on demand (SHA-256 verified), hides CABLE Input,
# configures CABLE In 16ch at 24-bit/48 kHz stereo, and hides it when idle:
.\scripts\Install-VirtualAudioEndpoint.ps1

# Launch system tray manually:
.\scripts\Start-BlueCaster.ps1

# Or register logon auto-start + ACL-locked %ProgramFiles%\BlueCaster\ SYSTEM Boot Recovery:
.\scripts\Install-AutoStart.ps1 -StartNow
```

---

## Documentation

- **[System Architecture](docs/architecture.md)** — Pipeline, crate dependency graph, MMCSS threading model, and state machines.
- **[Hardware Validation Matrix](docs/hardware-validation-matrix.md)** — Maintainer hardware-tested vs. upstream-loader-path adapters and tested headphones/peripherals.
- **[Security Model & Threat Analysis](docs/security-model.md)** — Trust boundaries, Medium-Integrity privilege separation (`BlueCasterDriverBroker`), ACL-hardened Boot Recovery, DPAPI/SDDL key handling, and fuzzing guide.
- **[Security Policy](SECURITY.md)** — Supported versions and private vulnerability reporting.
- **[Reproducible Benchmarks & A/B Methodology](docs/benchmarks.md)** — Empirical `--benchmark-json` measurements (`v2.0.0`) and A/B test protocol.
- **[Changelog](CHANGELOG.md)** — Release history (`v2.0.4`, `v2.0.3`, `v2.0.2`, `v1.0.0`).
- **[License](LICENSE)**, **[Notice](NOTICE)** & **[Third-Party Notices](THIRD_PARTY_NOTICES.md)** — Complete licensing, patent, and trademark compliance documentation.

---

## Licensing, Patents & Trademarks

- **Source Code:** Dual-licensed under **`Apache-2.0 OR MIT`** (`Copyright (c) 2026 Seiya Funaoka` upstream BlueCaster; `Copyright (c) 2026 BlueCaster for Windows Contributors`).
- **BTstack & FDK-AAC:** Compiled binaries statically link BlueKitchen **BTstack** (personal, non-commercial use only; commercial licensing: `contact@bluekitchen-gmbh.com`) and Fraunhofer **FDK-AAC** (no patent license; GPL-incompatible).
- **Trademarks:** *LDAC* is a trademark of Sony Group Corporation. *Bluetooth* is a registered trademark of Bluetooth SIG, Inc. This independent open-source project is **not** certified by or affiliated with Sony Group Corporation, Bluetooth SIG, Inc., Fraunhofer-Gesellschaft, or VB-Audio Software.
