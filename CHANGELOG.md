# Changelog

All notable changes to **BlueCaster for Windows (BlueCaster Hi-Fi)** (`alexmyc/bluecaster-windows`) are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

---

## [2.1.2] - 2026-12-29

Fix automatic native-to-WinUSB Bluetooth handover stalls/timeouts and restore clean audio routing & per-app unmute state on rollback.

### Fixed
- **Eliminated First-Session `--hid-guard` Spawn Stall & Timeout Starvation (`core::hid`, `core::resident`, `core::ldac_auto`):**
  - Added asynchronous `Service::warm_hid_guard()` pre-spawning at Standby startup (`hid-guard-warm`), removing the `2.7–4.0 s` cold-start OS/antivirus executable launch stall from the first automatic handover critical path.
  - Added `SwitchInput::LdacHciReady` (fired at `t2_hci_ready`) to reset the connect-timeout deadline once BTstack finishes HCI initialization, raised `DEFAULT_CONNECT_TIMEOUT_MS` to `15_000 ms`, and added unit test `hci_ready_refreshes_connect_timeout_budget_after_startup_stall`.
- **Post-`AssignWinUsb` WinUSB Interface Readiness Polling (`hci-transport::usb`):**
  - Added bounded WinUSB open/claim settle retries (`WINUSB_OPEN_RETRY_BUDGET = 2_000 ms`, `150 ms` interval) via `is_transient_winusb_open_error` on transient post-PnP driver swap errors (`ERROR_NOT_SUPPORTED`, `ERROR_GEN_FAILURE`, `ERROR_DEVICE_NOT_CONNECTED`, `WrongDriver`, `NoneFound`) without adding delay when the first open succeeds (`transient_winusb_open_errors_retry_while_permanent_errors_stop`).
- **Responsive Classic HCI Page Timeout & Wake-on-Incoming-ACL Retry Backoff (`bt-host::app`, `bt-host::lib`):**
  - Reduced Classic HCI page timeout from `20.48 s` (`0x8000`) to `3.84 s` (`HCI_PAGE_TIMEOUT_SLOTS = 0x1800`) and `CONNECT_TIMEOUT` to `10 s` so a single stalled page never starves multi-attempt retries.
  - Replaced blind `1,000 ms` retry sleeps with `wait_retry_backoff` (`450 ms` bounded settle in `50 ms` slices on `Shared::wait`), waking immediately when a headphone or speaker opens an incoming Classic ACL link cleanly during backoff and re-checking LE HID Central role coexistence (`handover_page_timeout_and_retry_cadence_fit_within_budget`, `shared_retry_backoff_wakes_immediately_on_incoming_acl`).
- **Clean Rollback Audio Routing & `AudioSes` Mute Unwinding (`win-sys::audio_policy`, `audio-capture::devices`, `core::ldac_auto`, `core::resident`):**
  - Added `prestage_vb_cable_16ch_preserving_default` so parallel virtual-endpoint pre-staging bounces default output back immediately if Windows `AudioSrv` auto-promotes `CABLE In 16ch` before A2DP connects.
  - Synchronized `virtual-prestage` join before hiding virtual endpoints, preserved the tracked non-BT default playback device (`last_non_bt_default_id`, e.g. wired USB-C earphones) across `hide_virtual_endpoints_for_idle_to` and `unwind_rollback_audio_routing`, released `StandbyBurstShield` immediately on restore, and added `unmute_non_system_sessions_on_endpoint` / `unmute_non_system_sessions_for_bt_target` to clear `AudioSes`-persisted per-app software mutes after `BTHUSB` reloads (`unmute_non_system_sessions_handles_unknown_endpoint_and_mac`).

---

## [2.1.1] - 2026-12-28

Security, locale portability, memory-hygiene, and reproducible offline source-archive polish closing remaining Medium and Low audit findings.

### Security & Hardening
- **`%ProgramData%\BlueCaster` Trusted Owner SID & Locale-Independent ACLs (`scripts/Install-AutoStart.ps1`, `win-sys::fs`, `win-sys::driver_broker`, `win-sys::driver_journal`, `win-sys::controller_policy`, `win-sys::driver`, `bluecaster-driver.exe`):**
  - Enforced pre-creation `Assert-TrustedOwnerTree` (`S-1-5-18` / `S-1-5-32-544`, non-reparse queue) before applying ACLs and inside `Test-AclLocked`, and replaced English account names in `icacls` and ACL verification with locale-independent SIDs (`*S-1-5-18`, `*S-1-5-32-544`, `*S-1-5-32-545`).
  - Added Win32 owner-SID verification (`verify_trusted_owner_no_reparse` / `read_to_string_trusted_owner_no_reparse` via `GetSecurityInfo` + `FILE_FLAG_OPEN_REPARSE_POINT`) enforced across `BlueCasterDriverBroker` and `trusted_pin_only` paths when reading `broker_allowed_sid.txt`, `driver_takeover_journal.json`, and `adapter_pin.json` (plus unit tests `verify_trusted_owner_no_reparse_rejects_untrusted_owner` and `load_allowed_user_sid_trusted_rejects_untrusted_owner`).
- **Memory Hygiene & Fail-Closed DPAPI Migration (`core::driver`, `win-sys::dpapi`):**
  - Wrapped intermediate pairing-key hex strings and reversed LE key buffers inside `snapshot_dpapi_keys_with_peers` with `zeroize::Zeroizing` so temporary heap material is scrubbed immediately after SHA-256 fingerprinting.
  - Changed `dpapi::read_secret` so legacy plaintext files fail closed (zeroizing read bytes and returning an explicit error) whenever DPAPI migration fails, covered by `plain_migration_fails_closed_when_rewrite_is_blocked`.

### Release Packaging & Documentation
- **Complete Submodule Source Bundle & Commit-Pinned SBOM (`.github/workflows/release.yml`):** Release source archives (`bluecaster-<tag>-source.zip`) now bundle `extern/btstack` (excluding unused embedded MCU `port/` assets), `extern/libldac`, and `extern/fdk-aac` at their exact committed SHAs for offline builds, assert zero `.exe`/`.dll`/`.pdb`/`.lib`/`.sys`/`.inf`/`.bin` or `.git` entries, verify offline build sentinels, and emit commit-pinned submodule SHAs plus nested C components (`micro-ecc`, `tinydir`, `rijndael`, `lc3-google`, `bluedroid-sbc`) in `sbom.json`.
- **Icon & Terminology Cleanup (`app/resources/`, `README.md`, `docs/`):** Removed legacy `app/resources/make_icon.py` and `app/resources/icon-source.png` and clarified `"EDR packet-size boundary alignment"` wording.

---

## [2.1.0] - 2026-12-27

Source-only public distribution, trademark/licensing compliance cleanup, procedural geometric iconography, and documentation polish.

### Changed
- **Source-Only Public Releases (`.github/workflows/release.yml`):** Updated the GitHub release workflow to continue compiling and validating release PE hardening flags (`GUARD_CF`, `DYNAMIC_BASE`, `NX_COMPAT`), while publishing strictly source-only archives (`bluecaster-<tag>-source.zip` verified free of `.exe`/`.dll`/`.pdb`/`.lib`), CycloneDX `sbom.json`, and `SHA256SUMS.txt`. Users build locally from source with MSVC and Rust.
- **Public Branding & Geometric Iconography (`scripts/Generate-AppIcons.py`, `app\resources\app.ico`, `core`, `win-sys`, `audio-capture`):** Renamed user-facing UI, PE `VERSIONINFO`, tray menus/flyout, virtual playback endpoint labels (`<Headphone> (BlueCaster Hi-Fi)`), and boot recovery task names to **`BlueCaster Hi-Fi`** while retaining backward-compatible recognition for legacy `Bluetooth Hi-Fi` endpoints and recovery tasks. Replaced the previous application icon with a procedurally generated geometric acoustic-wave icon containing zero text or third-party emblem likenesses.
- **Licensing, Firmware & Trademark Disclosures (`app\lang\*.json`, `NOTICE`, `THIRD_PARTY_NOTICES.md`, `README.md`):** Updated `"help.third_party"` across all twelve locale files to accurately list `BTstack` (non-commercial use only), `libldac` (`Apache-2.0`), Fraunhofer `FDK AAC` (no patent license), Bluedroid `SBC` (`Apache-2.0`), and `liblc3` (`Apache-2.0`); added explicit firmware loader and third-party trademark disclosures.
- **Documentation Scope (`README.md`):** Reworked the project overview and added an explicit `Verification Scope & Limitations` table distinguishing physical hardware testing on Windows 10 + Intel AX200 from CI, mock-HCI, and libFuzzer verification.

---

## [2.0.4] - 2026-12-26

Reliability micro-patch persisting hashed pairing-key baselines and deferred sync state across `bluecaster-core.exe` restarts and system reboots.

### Fixed & Changed
- **Persisted SHA-256 Key Sync Baseline & Pre-UAC Device Notice (`core::driver`, `core::resident`):**
  - Persist domain-separated SHA-256 fingerprints of the last Windows-synced keys (zero plaintext keys and zero plaintext MACs) plus `sync_pending: bool` atomically (`win_sys::fs::write_atomic`, `read_to_string_no_reparse`) into `data\windows_key_sync_state.json`.
  - Update the persisted baseline strictly on `record_windows_key_baseline` (`import_windows`, `export_windows_keys`, or successful `write_windows_keys`), and hydrate or seed it on startup (`capture_session_key_baseline`) so deferred power-transition syncs and cancelled UAC prompts survive process restarts and OS reboots.
  - Surface a clear tray notice and warning log right before prompting UAC (`"Syncing rotated pairing keys for <device> to Windows..."`).
- **Unit Test (`core::driver`):** Added `pending_key_sync_survives_core_process_restart`.

---

## [2.0.3] - 2026-12-26

Functional wiring release completing the `v2.0.2` Confused-Deputy security split by automatically syncing rotated or newly added pairing keys back to Windows via explicit UAC when needed while preserving zero UAC prompts during normal daily use.

### Fixed & Changed
- **Conditional UAC `write_windows_keys()` Sync on Pairing Key Rotation (`core::driver`, `core::pairing`, `core::resident`):**
  - Track the baseline DPAPI-sealed Windows pairing keys (`link_keys` and `le_keys`) on `import_windows`, `export_windows_keys`, `assign_with_policy`, direct connect startup (`connect_on_start`), and `AdoptWinUsbSession`.
  - During `driver::restore()` over `BlueCasterDriverBroker`, compare current session keys against the baseline:
    - **Unchanged keys:** Execute PnP-only `RestoreNative` via the broker with **zero UAC prompts**.
    - **Added or rotated keys:** Invoke explicit UAC (`runas`) `driver::write_windows_keys()` before reloading `BTHUSB`. If UAC is declined or key write-back fails, retain `sync_pending = true` against the prior Windows baseline, still complete native Bluetooth restoration, log a warning, and surface a non-intrusive tray balloon + standby status notice (`KeySyncNotice`).
    - **Sleep / Shutdown (`ShutdownAndRestore`, `SystemSuspend`):** Restore native Bluetooth immediately (`restore_for_power_transition`) and defer modal UAC key write-back (`sync_pending = true`) until the next normal disconnect/restore.
- **Unit Tests (`core::driver`):** Added `unchanged_session_keys_skip_uac_write_windows_keys`, `rotated_or_added_session_keys_invoke_write_windows_keys_and_surface_uac_cancel_notice`, and `le_key_rotation_sets_include_le_for_uac_write_back`.
- **Release Hygiene:** Pruned superseded `v2.0.0` and `v2.0.1` GitHub releases/tags (`ExportKeysToCallerPipe` / `keys_pipe` precursors).

---

## [2.0.2] - 2026-12-26

Final Confused-Deputy security closure removing all `BTHPORT\Parameters\Keys` secret-flow paths from `BlueCasterDriverBroker` and enforcing a strictly typed, non-secret `BrokerResponse` schema across broker IPC.

### Security Fixes
- **Removed `keys_pipe` From `BrokerRequest::RestoreNative` & Separated Key Write-Back (`win_sys::driver_broker`, `bluecaster-driver`, `bluecaster-core`):**
  - Removed `keys_pipe` from `BrokerRequest::RestoreNative` (`#[serde(deny_unknown_fields)]` rejects any JSON payload containing `keys_pipe`), and removed key-pipe handling from `dispatch_broker_request` and `restore_from_broker`. `LocalSystem` broker IPC never reads from or writes to `HKLM\...\BTHPORT\Parameters\Keys`.
  - Kept routine Medium-Integrity `RestoreNative` broker calls strictly PnP-only (`BTHUSB` restoration with zero UAC prompts), and added explicit UAC-only (`runas` via `run_uac_only_with`) `bluecaster-driver.exe write-windows-keys <instance-id> --keys-pipe <pipe>` / `core::driver::write_windows_keys` for explicit Windows registry pairing key write-back.
- **Strictly Typed `BrokerResult` Enum (`BrokerResponse.result`, `#[serde(deny_unknown_fields)]`):**
  - Replaced raw `serde_json::Value` in `BrokerResponse.result` with a closed `BrokerResult` enum (`Assign`, `Restore`, `RestoreDirty`, `GuardBtAudioProfiles`, `VirtualAudio`, `Error`) decorated with `#[serde(deny_unknown_fields)]` and fixed `BrokerErrorDetail` fields — preventing `replaced_keys`, `replaced_le_keys`, `link_key`, `ltk`, `irk`, or arbitrary JSON structures from ever crossing broker IPC.
  - Added `broker_response_to_core_json` in `app/src/core/src/driver.rs` to project typed non-secret `BrokerResult` variants for existing caller telemetry and failure mapping.
- **Regression Tests & Boundary Documentation:**
  - Added `rejects_restore_native_with_keys_pipe` and `broker_responses_never_serialize_key_material` unit tests in `win_sys::driver_broker` plus updated `broker_request_translation_covers_allowlisted_verbs_only` and `broker_command_lines_and_dispatch_reject_bad_mac`.
  - Documented the explicit **Per-Command `SYSTEM` Read & Write Boundary** table across all 5 broker verbs in `docs/security-model.md`.

---

## [2.0.1] - 2026-12-26

Security hardening release closing two Confused-Deputy privilege-boundary vulnerabilities identified during security audit of the `v2.0.0` `BlueCasterDriverBroker` IPC layer, plus documentation precision updates.

### Security Fixes (Confused-Deputy Closure)
- **Removed `ExportKeysToCallerPipe` From `BlueCasterDriverBroker` & Added Pipe SQOS (`win_sys::driver_broker`, `win_sys::secret_pipe`, `bluecaster-driver`, `bluecaster-core`):**
  - Completely removed `BrokerRequest::ExportKeysToCallerPipe` from the IPC schema (`serde(deny_unknown_fields)` rejects any legacy payload). Medium-Integrity callers can no longer ask `LocalSystem` to read `BTHPORT\Parameters\Keys`.
  - Pairing key import/reading (`export_windows_keys` / `read_windows_keys`) now executes strictly via a one-time, explicit UAC-elevated (`runas`) `bluecaster-driver.exe export-windows-keys` / `windows-keys` invocation sealing keys directly into user-scoped DPAPI (`BCDPAPI1`), while routine streaming reads the DPAPI-sealed files without contacting the broker.
  - Hardened client-side pipe openings in `win_sys::secret_pipe` (`poke_cancel_client`, `read_pipe`, `write_pipe`) with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` so a privileged writer/reader connecting to a caller-created pipe can never be impersonated.
- **Removed Client-Supplied Paths & `previous` Metadata (`BrokerRequest` 5-Verb Hardening):**
  - Removed `journal_path`, `pin_path`, and `previous` fields from `AssignWinUsb`, `RestoreNative`, and `RecoverDirtyJournal` (strictly rejected by `serde(deny_unknown_fields)`).
  - The broker now derives `driver_takeover_journal.json`, `adapter_pin.json`, and `boot-recovery.log` exclusively server-side via `DriverJournal::system_recovery_dir()` (`%ProgramData%\BlueCaster\`, with NTFS reparse-point checks and `trusted_pin_only = true`), re-enumerates live PnP devices to confirm genuine Bluetooth USB controllers (`verify_broker_pnp_target`), enforces fail-closed `ControllerPolicy` (disallowing all bypass flags for Medium-Integrity callers), and resolves previous native driver state strictly server-side.
- **Installer User SID Binding, Per-Command Authorization & Negative Tests (`Install-AutoStart.ps1`, `win_sys::driver_broker`):**
  - `Install-AutoStart.ps1` now persists the installing user's SID into ACL-locked `%ProgramData%\BlueCaster\broker_allowed_sid.txt` (write: `SYSTEM` + `Administrators` only, non-reparse) and syncs optional `adapter_pin.json` into `%ProgramData%\BlueCaster\adapter_pin.json`.
  - Both the pipe kernel DACL and per-command `authorize_command()` strictly verify caller user SIDs against `broker_allowed_sid.txt` across all 5 verbs (`AssignWinUsb`, `RestoreNative`, `RecoverDirtyJournal`, `GuardBtAudioProfiles`, `ManageVirtualAudioEndpoint`) rather than permitting arbitrary Interactive Users.
  - Added dedicated negative security unit tests covering `export_keys_to_caller_pipe` JSON rejection, client path/`previous` field rejection, Medium-Integrity non-BT/unverified PnP rejection, and mismatched caller SID rejection (`PermissionDenied` / exit `3`).

### Documentation Precision
- Updated `docs/security-model.md`, `docs/architecture.md`, `README.md`, `docs/benchmarks.md`, and `Install-AutoStart.ps1` to reflect the hardened 5-verb broker model and accurately label `pipeline/tests/e2e_mock_hci.rs` as **Pipeline Integration Test (Mock-HCI)**.

---

## [2.0.0] - 2026-12-26

Major low-level systems engineering & privilege-separation release — introducing sub-millisecond hardware clocking, physical RAM pinning, explicit AVX2 SIMD TPDF audio DSP, EDR baseband slot alignment with closed-loop RF telemetry, a zero-allocation Overlapped WinUSB I/O descriptor ring, true Medium-Integrity privilege separation (`BlueCasterDriverBroker`), and a full-stack Mock-HCI drift & chaos integration suite — while preserving **19/24** zero-`unsafe` crates (**16** `#![forbid(unsafe_code)]`) and **100%** backwards compatibility with existing user configs and failover guarantees.

### Sub-Millisecond Clocking, Memory Pinning & AVX2 SIMD TPDF Audio DSP
- **QPC + High-Resolution Waitable Timer Pacer (`win_sys::hires_timer`):** Added `QpcClock`, `HighResTimer` (`CREATE_WAITABLE_TIMER_HIGH_RESOLUTION` + `< 50 µs` `spin_loop` tail), and exact `u128` rational `PhaseLockedPacer<C>` — measuring **`123.2 µs` p50** wake jitter on live Windows 10 ticks (`0 ns` rational rounding error / `< 0.1 ms` drift across 1 full virtual hour).
- **Physical RAM Locking & Cache-Line Isolation (`win_sys::mem_lock`, `pipeline`, `bt-host`):** Added `LockedRegion` / `PinnedSlab` (`VirtualLock` / `VirtualUnlock` RAII with graceful quota fallback; `virtual_lock_supported = true`) pinning real-time audio scratchpads and USB I/O slabs, plus `#[repr(align(64))] CachePadded<T>` separating hot capture, encode, and BTstack/HCI atomics across 64-byte cache lines to eliminate false sharing.
- **Runtime-Dispatched AVX2 SIMD TPDF Dithering (`win_sys::simd_dsp`, `pipeline::convert`):** Added 8-lane SplitMix64-seeded `xorshift32` AVX2 kernels (with portable scalar fallback) for both `f32 -> i24` MSB-aligned `i32` (`-141 dBFS` floor, **`0.270 µs`/10 ms round**, **`9.43×` speedup** over scalar) and `f32 -> i16` (`-93 dBFS` flat floor, **`0.289 µs`/10 ms round**, **`6.96×` speedup** over scalar). Zero heap allocations verified by counting-allocator tests (`a2dp_no_alloc.rs`), lowering `SBC-XQ` encode+convert latency to **`2.1 µs` p50 (`0.078%` CPU)** and `AAC VBR 5` to **`180.5 µs` p50 (`0.851%` CPU)**.

### Bluetooth Baseband EDR Slot Alignment & Closed-Loop RF Telemetry
- **Strict `2-DH5` / `3-DH5` Baseband Alignment (`pipeline::packetizer`):** Added `EdrSlotMode` (`TwoDh5` `679 B` ACL / `663 B` media; `ThreeDh5` `1021 B` ACL / `1005 B` media), `edr_aligned_mtu`, and `Packetizer::new_edr_aligned`, eliminating split-slot overflow across `LDAC 990` (`677 B` ACL) and `SBC-XQ` (`569 B` ACL).
- **Closed-Loop ACL RTT & Live Tray Telemetry (`bt-host::stats`, `bt-host::app`, `tray_flyout.rs`):** Added per-handle `HCI_Number_Of_Completed_Packets` RTT tracking (`acl_rtt_ewma_us`, `acl_rtt_peak_us`), lock-free RSSI and Link Quality gauges (`rf_telemetry_snapshot()`), dynamic congestion coalescing (`set_congestion_coalesce()`), and a live `RF Link: RTT ... · ACL ... · RSSI ... · LQ ...` status line in the Windows system tray flyout while streaming.

### Pre-Allocated Overlapped WinUSB I/O Descriptor Ring
- **Zero-Alloc Bulk OUT Ring (`win_sys::winusb_ring`, `hci-transport::usb`):** Replaced heap-allocated channel buffers on the USB ACL/ISO TX path with a lock-free `rtrb` SPSC byte ring feeding `OverlappedBulkTxRing` — 8 pre-allocated, `VirtualLock`-pinned `OVERLAPPED` slabs invoking `WinUsb_WritePipe` / `WinUsb_GetOverlappedResult` / `WinUsb_AbortPipe` / `WinUsb_ResetPipe` with low-bit `hEvent | 1` (bypassing `nusb`'s IOCP cleanly while keeping `hci-transport` `#![forbid(unsafe_code)]`).

### True Medium-Integrity Privilege Separation (`BlueCasterDriverBroker`)
- **Minimal `LocalSystem` SCM Driver Broker (`win_sys::driver_broker`, `bluecaster-driver.exe broker-service`):** Isolates SetupAPI `DiInstallDevice`, `BTHPORT\Parameters\Keys` reads, MAC-scoped `BTHENUM` audio-profile guarding, and hardware-verified `VBAudioVACWDM` virtual endpoint lifecycle actions inside a minimal SCM service containing zero audio codecs, zero BTstack code, and zero network stack. Exposes a strict 6-verb `#[serde(deny_unknown_fields)]` RPC allowlist (`AssignWinUsb`, `RestoreNative`, `RecoverDirtyJournal`, `ExportKeysToCallerPipe`, `GuardBtAudioProfiles`, `ManageVirtualAudioEndpoint`) over an SDDL-protected local-only named pipe (`\\.\pipe\BlueCaster-DriverBroker-v1`, `FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`) with bidirectional authentication (`GetNamedPipeClientProcessId` + token integrity/session verification on server; `GetSecurityInfo` `SYSTEM`/`Administrators` pipe-owner check on client; danger-flag clamping for Medium-Integrity callers).
- **Unprivileged Medium-Integrity `bluecaster-core.exe` (`core::driver`, `Install-AutoStart.ps1`):** `Install-AutoStart.ps1` now installs and starts `BlueCasterDriverBroker` and registers `BlueCaster Hi-Fi Auto-Start` at **`RunLevel Limited` (Medium Integrity / Standard User)**, routing all 6 privileged verbs cleanly over the broker pipe (including MAC-scoped `BTHENUM` post-disconnect profile quarantine and hardware-verified `VBAudioVACWDM` virtual endpoint lifecycle actions) with automatic UAC fallback for local dev runs.
- **Codec Fallback & UX Anti-Regression Polish (`core::ldac_auto`, `core::stream`, `core::resident`):** Preserved `SBC-XQ` bitpool `38` (`492 kbps` / `93.75 pkt/s` / adaptive floor `33`) under smart `LDAC -> AAC -> SBC-XQ` fallback for SBC-only speakers, preserved per-device `AAC VBR 5` when global audio switches to `LDAC 990`, and removed an unreachable tooltip branch.

### Pipeline Integration Test (Mock-HCI) Verification & Benchmarks
- **Deterministic Pipeline Integration Test (Mock-HCI) (`pipeline/tests/e2e_mock_hci.rs`):** Added end-to-end tests proving 30,000+ bit-exact AVDTP frames (`LDAC 990` `2-DH5`/`3-DH5` + `SBC-XQ` `2-DH5`, zero drops/gaps), 1-hour virtual-clock drift `< 0.1 ms`, AX200 4-slot ACL credit stall congestion + recovery, and simulated USB surprise removal (`ERROR_DEVICE_NOT_CONNECTED = 1167`) + 4-state `DriverJournal` rollback.
- **Extended `--benchmark-json` (`schema_version = 2`):** Now benchmarks AVX2 vs. scalar TPDF DSP throughput, live Windows `HighResTimer` wake jitter percentiles, `VirtualLock` availability, and all three active codecs (`2,428` workspace tests passing, `0` warnings, PE `GUARD_CF` + `DYNAMIC_BASE` + `NX_COMPAT` verified).

---

## [1.0.0] - 2026-12-20

First production release of **BlueCaster for Windows (BlueCaster Hi-Fi)** — a hardened, user-mode Windows Bluetooth Classic A2DP audio stack in Rust and C/C++ FFI running over Microsoft's inbox signed `winusb.inf` driver without disabling Secure Boot or requiring an external USB dongle.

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
