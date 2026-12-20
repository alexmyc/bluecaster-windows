# Changelog

All notable changes to **BlueCaster for Windows (Bluetooth Hi-Fi)** (`alexmyc/bluecaster-windows`) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [1.0.0] - 2026-12-20

First production release of **BlueCaster for Windows (Bluetooth Hi-Fi)** — a hardened, user-mode Windows Bluetooth Classic A2DP audio stack in Rust and C/C++ FFI running over Microsoft's inbox signed `winusb.inf` driver without disabling Secure Boot or requiring an external USB dongle.

### Architecture & Audio Engine
- **3-Codec Lean A2DP Stack (`LDAC 990` | `AAC VBR 5` | `SBC-XQ`):**
  - **LDAC 990 (`libldac`, `EQMID_HQ`):** Fixed `990 kbps`, 24-bit MSB-aligned `i32` / 48 kHz PCM input path with no pre-encoding DSP or bit-depth truncation (`5.4 µs` p50 encode latency, `0.20%` single-core CPU, `187.5 pkt/s`).
  - **AAC VBR 5 (`fdk-aac`):** 16-bit ±1 LSB TPDF-dithered input, `AACENC_AFTERBURNER = 1`, explicit `20 kHz` bandwidth override, and `16 B` LATM framing reserve subtracted from `AACENC_PEAK_BITRATE` (`188.1 µs` p50 per 21.33 ms AU, `0.88%` CPU, `0 B` hot-loop RSS delta).
  - **SBC-XQ (Safe Rust Bluedroid Port):** Dual Channel, 16 blocks, 8 subbands, bitpool `43` (`~552 kbps`, clamped to peer `max_bitpool`), with `Packetizer::end_round` partial-frame holding (`125 pkt/s`, `2.6 µs` p50 encode latency, `0.10%` CPU, `0 B` hot-loop RSS delta).
- **Single-Radio BLE HID Mouse Coexistence:** Simultaneous Bluetooth Classic A2DP audio streaming and BLE HOGP mouse input (verified on Intel AX200 with Logitech MX Master 3) with persistent Adaptive Frequency Hopping (`afh_warm_seed.json`) and a dedicated stuck-input watchdog (`hid_guard`).
- **Native Windows Audio UX:**
  - Dynamic hidden-when-idle virtual playback endpoint (`CABLE In 16ch`, 24-bit/48 kHz stereo, SysFx disabled, Exclusive Mode enabled, `-0.14 dB` `CAudioLimiter` peak headroom) that never mutes or hijacks built-in laptop speakers.
  - Native Win32 system tray flyout with dynamic `LDAC` / `AAC` / `SBC` badges, bidirectional AVRCP Absolute Volume sync driving Windows' native top-left Volume OSD, idempotent SMTC pause-only pre-takeover burst protection, explicit-intent standby rules (zero phone hijacking), and post-disconnect native profile quarantine.
- **Zero-Allocation Hot Path & Telemetry:** Lock-free `rtrb` SPSC rings, MMCSS `Pro Audio` real-time thread priority, EcoQoS suppression (`PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION`), counting-allocator zero-alloc proofs (`a2dp_no_alloc.rs`, `le_no_alloc.rs`), and non-destructive `--benchmark-json` CLI telemetry.

### Transactional Driver Lifecycle & Recovery
- **Strict 4-State WAL `DriverJournal` (`PREPARED -> COMMITTED -> RESTORING -> RESTORED`):** Flushed durably (`FlushFileBuffers` + `MoveFileExW(MOVEFILE_WRITE_THROUGH)`) under `%ProgramData%\BlueCaster\` *before* `DiInstallDevice`.
- **Fail-Closed Journal Invariants:** Separates `NotFound` from I/O/corruption errors, refuses silent overwrites of corrupt or dirty journals across both `write_prepared` and `transition_or_create` (including cross-adapter protection), validates 3-segment `USB\VID_XXXX&PID_YYYY\<id>` paths and Bluetooth class/service metadata before `restore-dirty`, and rejects NTFS reparse points/symlinks.
- **Reboot-Free Built-In Adapter Switching:** BLE + Classic radio quiescing before `BTHUSB -> winusb.inf`, automatic USB port reset recovery when PnP reports pending restart, and optional per-machine INF/version pinning decoupled into `.gitignore`d `config/adapter_pin.json`.
- **Fail-Closed `ControllerPolicy`:** Allows only `MaintainerHardwareTested` (`Intel AX200 8087:0029`) by default; hardware-untested `UpstreamDriverPath`, `Experimental`, and `Unknown` controllers are refused by default unless explicitly opted in via interactive CLI flags.
- **Comprehensive Rollback Triggers:** Automatic native `BTHUSB` restoration on headphone disconnect, tray `Disconnect`, graceful exit, Windows shutdown/logoff (`WM_ENDSESSION`), system sleep (`PowerEvent::Suspend`), `AtStartup` `SYSTEM` Boot Recovery task, and standalone `scripts\Restore-BluetoothAdapter.ps1`.

### Windows Security Hardening
- **Protected-Path Deployment & Locked ACLs (`Install-AutoStart.ps1`):** Deploys both `bluecaster-driver.exe` and `bluecaster-core.exe` into `%ProgramFiles%\BlueCaster\` with `icacls /inheritance:r` (write restricted strictly to `SYSTEM` and `Administrators`, `Users: RX`), prints SHA-256 hashes, isolates recovery state in ACL-locked `%ProgramData%\BlueCaster\` (`Users: R`), resolves known folders strictly via `SHGetKnownFolderPath`, and enforces mandatory Boot Recovery preflight before takeover.
- **Strict Removal & Privilege Boundaries:**
  - Both `Install-AutoStart.ps1 -Uninstall` and `service_setup.rs` (`remove(true)` and `remove(false)`) refuse removal when a service fails to stop cleanly or a WAL journal is dirty/corrupt/unreadable/reparse-pointed.
  - Explicit `--workspace <dir>` disables executable/CWD ancestor walking and ambient environment fallback.
  - Safety-bypass booleans (`allow_untested`, `allow_experimental`, `force_unsupported`, `skip_recovery_check`) read from user-writable `config\ldac_config.json` are unconditionally ignored whenever running elevated or in `--ldac-auto` mode (interactive CLI flags only).
  - `Install-VirtualAudioEndpoint.ps1 -Uninstall` validates `UninstallString` targets strictly as non-reparse `.exe` files inside `%ProgramFiles%`, `%ProgramFiles(x86)%`, or `%SystemRoot%`.
- **Zero-Plaintext Key Handling & Binary Mitigations:** One-shot SDDL-restricted memory-only named pipes (`PIPE_REJECT_REMOTE_CLIENTS`) with volatile zeroization into Windows DPAPI (`BCDPAPI1`); **19 of 24** active workspace crates contain zero `unsafe` code (**16** enforced via `#![forbid(unsafe_code)]`); portable `x86-64-v3` with startup CPUID preflight; MSVC Control Flow Guard (`/guard:cf`), 64-bit ASLR, and NX enforced across Rust and C/C++ FFI.

### Verification & CI/CD
- **Automated Test & Supply-Chain Suite:** `2,400+` workspace unit, protocol, zero-alloc, and security tests; `cargo fmt` (`newline_style = "Unix"`), `cargo clippy --workspace --all-targets -- -D warnings` (banning raw `std::fs::write` in production via `clippy.toml`), `cargo-deny`, `cargo-audit`, and automated PE32+ `GUARD_CF` + `DYNAMIC_BASE` + `NX_COMPAT` header assertions in CI.
- **OTA Parser Fuzzing:** Pure-Rust `#![forbid(unsafe_code)]` harnesses (`fuzz_avdtp_negotiation`, `fuzz_hid_descriptor`) smoke-tested on every push/PR in `ci.yml` and fuzzed weekly with nightly `libFuzzer` + AddressSanitizer in `fuzz.yml` (`0` crashes on baseline run).
- **Reproducible SHA-Pinned Release Pipeline:** Added `.github/workflows/release.yml` (all actions pinned to 40-char commit SHAs) producing verified Windows x64 zip packages, `SHA256SUMS.txt`, and CycloneDX `sbom.json`, plus `.gitattributes` / `.editorconfig` LF normalization and `.github/dependabot.yml`.
