# Security Model & Threat Analysis

This document defines the security architecture, privilege boundaries, fail-safe recovery invariants, cryptographic key handling, memory/protocol safety posture, and fuzz-testing workflow of **BlueCaster for Windows** (`alexmyc/bluecaster-windows`, comprising `bluecaster-core.exe` and `bluecaster-driver.exe`; see also **[SECURITY.md](../SECURITY.md)**).

---

## 1. Security Posture Summary

BlueCaster replaces Windows' kernel-mode Bluetooth audio path (`BTHUSB` / `BthA2dp`) on demand with a **user-mode Bluetooth stack** running over Microsoft's inbox, WHQL-signed **`winusb.inf`** driver:

- **Secure Boot & HVCI Intact:** Requires **zero** unsigned kernel drivers, zero test-signing (`bcdedit /set testsigning`), and zero kernel attack surface expansion.
- **Ring-3 Isolation of Wireless Protocol Parsing:** Untrusted over-the-air (OTA) L2CAP, SDP, AVDTP, AVRCP, ATT/GATT, and HID packets are processed in user mode rather than Ring 0.
- **Strict Transactional Driver Safety & Hardened `SYSTEM` Recovery:** A 4-state Write-Ahead Log (`DriverJournal`) persists native driver state under `%ProgramData%\BlueCaster\` *before* invoking `DiInstallDevice`, fails closed on corrupted, unreadable, or already-dirty journals (refusing silent overwrite until reconciled), validates USB/Bluetooth device class & PnP paths before restoration, rejects NTFS reparse points/symlinks (`FILE_FLAG_OPEN_REPARSE_POINT`), and pairs with an ACL-hardened `%ProgramFiles%\BlueCaster\bluecaster-driver.exe` `SYSTEM` boot-recovery task.
- **Zero-Plaintext Secret Handling:** Bluetooth Classic link keys and BLE LTK/IRK bonds never touch disk in plaintext — they travel over SDDL-restricted memory-only named pipes (`PIPE_REJECT_REMOTE_CLIENTS`) and rest encrypted under Windows DPAPI (`BCDPAPI1`).

---

## 2. Privilege & Trust Boundaries

### 2.1 Process & Privilege Separation Architecture (`v2.0.0`)

```mermaid
flowchart TB
    subgraph User["User Interactive Session — Medium Integrity (Standard User)"]
        Core["bluecaster-core.exe<br/>(RunLevel Limited: Tray, WASAPI, AVX2 TPDF DSP,<br/>libldac/FDK-AAC/SBC-XQ, BTstack, Overlapped WinUSB)"]
        Pipe["User Control Pipe \\.\pipe\bluecaster-SID<br/>(SDDL: User + SYSTEM, Reject Remote)"]
    end

    subgraph Broker["Minimal Privileged Driver Broker (NT AUTHORITY\LocalSystem)"]
        Svc["BlueCasterDriverBroker SCM Service<br/>(%ProgramFiles%\BlueCaster\bluecaster-driver.exe broker-service)<br/>Zero Audio Codecs · Zero BTstack · Zero Network Stack"]
        BrokerPipe["Broker Pipe \\.\pipe\BlueCaster-DriverBroker-v1<br/>(SDDL: SY/BA Full + Bound User SID R/W Only, Reject Remote,<br/>GetNamedPipeClientProcessId + Per-Command SID/Session Check)"]
        Boot["AtStartup SYSTEM Task<br/>(%ProgramFiles%\BlueCaster\bluecaster-driver.exe restore-dirty)<br/>Journal, Pin & SID: %ProgramData%\BlueCaster\<br/>icacls Write: SYSTEM + Administrators Only"]
    end

    subgraph Kernel["Windows Kernel (Signed Inbox Only)"]
        WinUSB["winusb.sys (Microsoft Signed)"]
        BthUSB["BTHUSB / Vendor Filter (e.g., ibtusb)"]
    end

    Core -->|"IPC / CLI (Restricted)"| Pipe
    Core -->|"Strict 5-Verb Typed RPC<br/>(Verifies Pipe Owner = SY/BA)"| BrokerPipe
    BrokerPipe --> Svc
    Svc -->|"PnP Driver Switch (Server %ProgramData% Paths)"| WinUSB
    Svc -->|"PnP Driver Restore (Server %ProgramData% Paths)"| BthUSB
    Boot -->|"On Boot: restore-dirty"| BthUSB
```

| Component | Purpose | Privilege Level | Binary Location / ACL | Network Access |
|---|---|---|---|---|
| `bluecaster-core.exe` | System tray, WASAPI capture, AVX2 TPDF DSP, active encoders (`libldac`, `fdk-aac`, Rust `SBC-XQ`), BTstack HCI/A2DP/AVRCP/HOGP, Overlapped WinUSB I/O | **Medium Integrity (`RunLevel Limited` / Standard User)** via `Install-AutoStart.ps1` (zero `SeLoadDriverPrivilege` / `SeDebugPrivilege` / HKLM write rights); pairing key import uses one-time UAC (`export-windows-keys`) into DPAPI (`BCDPAPI1`) | **Protected `%ProgramFiles%\BlueCaster\bluecaster-core.exe`** (`icacls /inheritance:r`, write: `SYSTEM` + `Administrators`, `Users: RX`), receiving explicit `--workspace <dir>` so local `config\` and `data\` resolve cleanly | Optional on-demand VB-CABLE HTTPS download with SHA-256 verification only |
| `BlueCasterDriverBroker` (`bluecaster-driver.exe broker-service`) | Minimal SCM PnP & virtual-audio broker executing strictly the 5 allowlisted verbs (`AssignWinUsb`, `RestoreNative`, `RecoverDirtyJournal`, `GuardBtAudioProfiles`, `ManageVirtualAudioEndpoint`) using server-derived `%ProgramData%\BlueCaster\` paths, typed non-secret `BrokerResult` replies, and installer SID binding (zero audio codecs, zero BTstack code, zero network stack, zero `BTHPORT\Parameters\Keys` reads or writes over broker IPC) | `NT AUTHORITY\LocalSystem` | **Protected `%ProgramFiles%\BlueCaster\bluecaster-driver.exe`** (`icacls /inheritance:r`, write: `SYSTEM` + `Administrators`, `Users: RX`); local-only named pipe `\\.\pipe\BlueCaster-DriverBroker-v1` (`FILE_FLAG_FIRST_PIPE_INSTANCE`, `PIPE_REJECT_REMOTE_CLIENTS`, bound strictly to `%ProgramData%\BlueCaster\broker_allowed_sid.txt` without `FILE_APPEND_DATA`) | None |
| `BlueCaster Hi-Fi Boot Recovery` | Inspects `%ProgramData%\BlueCaster\driver_takeover_journal.json` on OS boot and restores native `BTHUSB` if left dirty, logging to `%ProgramData%\BlueCaster\boot-recovery.log` | `NT AUTHORITY\SYSTEM` | **Protected `%ProgramFiles%\BlueCaster\bluecaster-driver.exe`** (`Users: RX`) and **protected `%ProgramData%\BlueCaster\`** (`Users: R`) — `icacls /inheritance:r` restricts write/modify strictly to `SYSTEM` and `Administrators`; enforces `FILE_FLAG_OPEN_REPARSE_POINT` + `FILE_ATTRIBUTE_REPARSE_POINT` rejection and validates `USB\VID_XXXX&PID_YYYY\...` + Bluetooth device class before PnP restoration | None |

### 2.2 Trust Boundaries & Mitigations

| Trust Boundary | Untrusted Input | Mitigation |
|---|---|---|
| **RF / Bluetooth Radio -> WinUSB -> BTstack** | Malformed HCI events, AVDTP capabilities, AVRCP metadata, SDP attributes, BLE GATT/HOGP descriptors from nearby devices | Ring-3 execution; `#![forbid(unsafe_code)]` Rust TLV & HID parsers (`codec::caps`, `hid-input`); bounded SEP tables (`AVDTP_MAX_SEP_NUM = 62`); pure-Rust `fuzz/` harnesses; MSVC `/guard:cf`, ASLR, NX |
| **Local Multi-User / Remote SMB -> Named Pipes** | Unauthorized local processes or remote network clients connecting to IPC or secret pipes | Protected SDDL DACLs (`D:P(...)`) granting access strictly to owning user SID + `SYSTEM` (+ `BA` on elevated secret pipe); `PIPE_REJECT_REMOTE_CLIENTS`; `MAX_FRAME = 4 MiB` |
| **User Filesystem -> `SYSTEM` Boot Recovery** | Unprivileged local user attempting to replace a `SYSTEM` binary, squat `%ProgramData%\BlueCaster\`, hijack `ProgramData`/`ProgramFiles` env vars, plant a symlink/junction for arbitrary-file-append LPE, or craft a malicious PnP target in the recovery journal | `Install-AutoStart.ps1` follows a strict atomic install order: verifies `Assert-TrustedOwnerTree` (`S-1-5-18` / `S-1-5-32-544`, non-reparse) before touching existing targets, deploys & ACL-locks `%ProgramFiles%\BlueCaster\` (`*S-1-5-32-545:RX`), creates & ACL-locks `%ProgramData%\BlueCaster\` (`*S-1-5-32-545:R`), strips inherited ACEs via `icacls /inheritance:r` with locale-independent SIDs (`*S-1-5-18` + `*S-1-5-32-544` write-only), refuses pre-existing reparse points, and registers + verifies the `SYSTEM` `AtStartup` task *before* creating interactive logon auto-start. At runtime, `win-sys` resolves system paths exclusively via `SHGetKnownFolderPath` (`FOLDERID_ProgramData` / `FOLDERID_ProgramFiles` / `FOLDERID_Windows` — immune to env-var spoofing), enforces mandatory Boot Recovery preflight before `assign_winusb` (`--skip-recovery-check` to bypass), verifies both non-reparse handles (`FILE_FLAG_OPEN_REPARSE_POINT` + `GetFileInformationByHandle`) AND trusted owner SIDs (`GetSecurityInfo` `S-1-5-18`/`S-1-5-32-544` via `verify_trusted_owner_no_reparse` / `read_to_string_trusted_owner_no_reparse`) inside `BlueCasterDriverBroker` before reading `broker_allowed_sid.txt`, `driver_takeover_journal.json`, or `adapter_pin.json`, and requires valid Bluetooth class/service metadata (or a recognized Bluetooth controller VID:PID) in `DriverJournal::validate_for_restore` before PnP restoration |
| **User Filesystem -> Saved Keys & State** | Offline theft, cross-user read, or power-loss torn writes | DPAPI user/service scope (`CRYPTPROTECT_UI_FORBIDDEN`, never `LOCAL_MACHINE`) with custom domain entropy; workspace-enforced `win_sys::fs::write_atomic` (`clippy.toml` `disallowed-methods` bans raw `std::fs::write` in production code) |
| **External USB Devices -> Driver Switch** | Unrecognized, experimental, or hardware-untested Bluetooth dongles | Fail-closed `SupportLevel` + `ValidationBasis` policy (`docs/hardware-validation-matrix.md`); **only `MaintainerHardwareTested` (`Intel AX200 8087:0029`)** is allowed by default, while hardware-untested `UpstreamDriverPath` adapters require explicit `--allow-untested` opt-in |

### 2.3 Elevated Workspace Config Boundary (`ldac_config.json` & `adapter_pin.json`)

When `Install-AutoStart.ps1` launches ACL-locked `%ProgramFiles%\BlueCaster\bluecaster-core.exe` with explicit `--workspace <dir>`, `config\` and `data\` resolve strictly inside `<dir>` with CWD ancestor walking disabled. Because the workspace `config\` directory remains user-editable, every configuration field read by elevated `bluecaster-core.exe` (and forwarded to `bluecaster-driver.exe`) is bounded and validated as follows:

| File | Field(s) | Validation / Trust Boundary Enforcement |
|---|---|---|
| `config/ldac_config.json` | `adapter.instance_id` | Validated by `validate_usb_bluetooth_instance_id()` (strict 3-segment `USB\VID_XXXX&PID_YYYY\<id>`, no traversal/disallowed chars) and classified against the fail-closed `ControllerPolicy` matrix before any SetupAPI call |
| `config/ldac_config.json` | `adapter.allow_untested`, `allow_experimental`, `force_unsupported`, `skip_recovery_check` | **Ignored (forced `false`)** whenever `bluecaster-core.exe` runs with Administrator/elevated privileges (`win_sys::elevation::is_elevated()`) OR in scheduled `--ldac-auto` mode (`LdacConfig::load_for_mode`) — these bypass overrides are **interactive CLI-only** (`--allow-untested`, `--allow-experimental`, `--force-unsupported`, `--skip-recovery-check`), and never bypass SetupAPI PnP class/USB checks, reparse-point checks, or dirty/corrupt `DriverJournal` overwrite refusals |
| `config/ldac_config.json` | `adapter.restore_on_boot_if_stranded` | Boolean controlling optional tray-startup recovery nudge; independent of the `SYSTEM` Boot Recovery task and fail-closed WAL journal invariants |
| `config/ldac_config.json` | `target_headphones[].address`, `ble_hid_devices[].address` | Parsed strictly as 6-byte Bluetooth MACs via `bt_host::parse_addr` (invalid entries ignored); used only as BTstack peer addresses — never passed to shell or filesystem paths |
| `config/ldac_config.json` | `audio.*` (`capture_mode`, `target_app`, `preferred_codec`, `ldac_quality`, `preferred_rate_hz`, `bit_depth`, `zero_dsp_transparent`) | Matched against fixed enums (`ldac` / `aac` / `sbc` / `sbcxq`, `hq`/`sq`/`mq`, `48000`/`96000`, `16`/`24`); `target_app` matches running WASAPI session process basenames only (never executed) |
| `config/ldac_config.json` | `auto_switch.*` (`disconnect_debounce_ms`, `connect_timeout_ms`, `reconnect_cooldown_secs`, `poll_interval_ms`, `enabled`, `dry_run`) | Plain numeric timers and booleans clamped to safe minimums (e.g., poll/debounce bounds); never influence driver paths or file permissions |
| `config/adapter_pin.json` | `instance_id`, `vid_pid_prefix`, `pinned_inf`, `pinned_section`, `pinned_version`, `pinned_service`, `pinned_class_guid`, `pinned_lower_filters`, `refuse_unpinned_fallback`, `quiesce_windows_radio` | Read strictly from `<workspace>\config\adapter_pin.json` when `--workspace` is set (zero CWD fallback); matched against live SetupAPI Driver Store entries (`SetupDiBuildDriverInfoList` + INF version/service verification under `%SystemRoot%\INF`) — never executes arbitrary paths or installs unsigned INFs |

### 2.4 Medium-Integrity Privilege Separation (`BlueCasterDriverBroker` — Hardened in `v2.0.2`)

Because `bluecaster-core.exe` parses untrusted over-the-air Bluetooth frames and executes C/C++ media encoders (`BTstack`, `libldac`, `fdk-aac`), **`v2.0.1`–`v2.0.2`** harden the Medium-Integrity (`RunLevel Limited`) / `LocalSystem` SCM Driver Broker (`win_sys::driver_broker` and `bluecaster-driver.exe broker-service`) into a strict **5-verb, zero-key-material Confused-Deputy-resistant** boundary:

| RPC Verb (`#[serde(deny_unknown_fields)]`) | Validated Inputs | Privilege / Security Enforcement |
|---|---|---|
| `AssignWinUsb` | Validated 3-segment `USB\VID_XXXX&PID_YYYY\<id>` only (all client `journal_path` / `pin_path` fields removed & rejected) | Rejects non-USB buses (`PCI\`, `ACPI\`, `ROOT\`) and `..` traversal; server re-enumerates live PnP devices (`usb_adapters::enumerate`), confirms genuine Bluetooth USB class (`GUID_DEVCLASS_BLUETOOTH` / `USB`), enforces fail-closed `ControllerPolicy` (denying and clearing all bypass flags for Medium-Integrity callers), and resolves journal/pin paths strictly under ACL-locked `%ProgramData%\BlueCaster\` (`trusted_pin_only = true`, reparse-rejected) |
| `RestoreNative` | Validated `USB\VID_XXXX&PID_YYYY\<id>`, optional `oemNN.inf` list (`<= 16`) (`keys_pipe`, `previous`, `journal_path`, `pin_path` all removed & rejected) | PnP driver restoration ONLY (`BTHUSB`): verifies target against live PnP state or active server dirty journal; derives previous native driver metadata strictly server-side from ACL-locked `%ProgramData%\BlueCaster\` journal/pin/PnP; rejects non-OEM INF names; **never** reads or writes `BTHPORT\Parameters\Keys` |
| `RecoverDirtyJournal` | `dry_run` flag only (client `journal_path` removed & rejected) | Inspects strictly server-derived `%ProgramData%\BlueCaster\driver_takeover_journal.json` with reparse-point rejection and restores native `BTHUSB` if dirty (`trusted_pin_only = true`) |
| `GuardBtAudioProfiles` | Validated 6-octet / 12-hex MAC `mac`, `disable: bool` | Toggles `CONFIGFLAG_DISABLED` strictly on the 4 hardcoded Windows `BTHENUM` Classic audio/AVRCP/HFP service GUIDs (`110B`, `110C`, `110E`, `111E`) for that MAC only (prevents post-`Disconnect` Windows reconnection probes from glitching 1-device-mode phone sessions while leaving `BTHLE` mice and `DEV_<MAC>` pairing untouched) |
| `ManageVirtualAudioEndpoint` | Typed enum `VirtualAudioAction` (`HideInferiorCableInput`, `ActivateCable16ch { headphone_name }`, `DeactivateCable16chForIdle`) — **zero client-supplied endpoint IDs** | Verifies immutable `VBAudioVACWDM` hardware properties inside `LocalSystem` before renaming (`<Device> (BlueCaster Hi-Fi)`), unhiding/hiding, setting 2-ch 24-bit/48 kHz stereo, Exclusive Mode, `Disable_SysFx = 1`, or tuning VB-CABLE 48000/2048 latency; physically incapable of altering `Speakers`, wired earphones, or microphones |

#### Per-Command `SYSTEM` Read & Write Boundary (`v2.0.2`)

Every `LocalSystem` broker verb is bounded to fixed server-side targets, and `BrokerResponse.result` returns strictly a closed `BrokerResult` enum (`#[serde(deny_unknown_fields)]`) so key structures (`replaced_keys`, `replaced_le_keys`, `link_key`, `ltk`, `irk`) or arbitrary JSON maps can never cross broker IPC:

| Broker Verb (`BrokerRequest`) | Allowed `SYSTEM` Reads | Allowed `SYSTEM` Writes | Explicitly Forbidden (`SYSTEM` Broker Never Touches) |
|---|---|---|---|
| `AssignWinUsb` | Live SetupAPI USB PnP tree; `%ProgramData%\BlueCaster\{broker_allowed_sid.txt, adapter_pin.json, driver_takeover_journal.json}` (no-reparse) | `%ProgramData%\BlueCaster\driver_takeover_journal.json` (`PREPARED -> COMMITTED / RESTORING`); PnP `DiInstallDevice(winusb.inf)` on validated USB BT target | `HKLM\...\BTHPORT\Parameters\Keys`; user profile paths; client-supplied files; non-Bluetooth/PCI/HID devices |
| `RestoreNative` | Live SetupAPI USB PnP tree; `%ProgramData%\BlueCaster\{broker_allowed_sid.txt, adapter_pin.json, driver_takeover_journal.json}` (no-reparse) | `%ProgramData%\BlueCaster\driver_takeover_journal.json` (`RESTORING -> RESTORED`); PnP native Bluetooth restore (`oemNN.inf` cleanup <= 16 if confirmed) | `HKLM\...\BTHPORT\Parameters\Keys` reads OR writes (`keys_pipe` rejected); DPAPI secrets; client `previous`/`journal_path`/`pin_path` |
| `RecoverDirtyJournal` | Live SetupAPI USB PnP tree; `%ProgramData%\BlueCaster\{broker_allowed_sid.txt, adapter_pin.json, driver_takeover_journal.json}` (no-reparse) | `%ProgramData%\BlueCaster\driver_takeover_journal.json` -> `RESTORED`; PnP native Bluetooth restore for dirty journal `instance_id` | `HKLM\...\BTHPORT\Parameters\Keys`; client-supplied journal paths; non-Bluetooth USB devices |
| `GuardBtAudioProfiles` | `%ProgramData%\BlueCaster\broker_allowed_sid.txt`; `HKLM\SYSTEM\CurrentControlSet\Enum\BTHENUM\...` keys matching `{110B,110C,110E,111E}` for validated `mac` | `ConfigFlags` (`CONFIGFLAG_DISABLED`) strictly on the 4 `BTHENUM` Classic audio service nodes of `mac` | `HKLM\...\BTHPORT\Parameters\Keys`; `BTHLE` HID peripherals; pairing keys; sibling Bluetooth MACs |
| `ManageVirtualAudioEndpoint` | `%ProgramData%\BlueCaster\broker_allowed_sid.txt`; COM `MMDeviceEnumerator` render/capture endpoints matching immutable `VBAudioVACWDM` hardware properties | Visibility, friendly name, 24-bit/48 kHz format, Exclusive Mode, `Disable_SysFx`, and `VB-Audio\CABLE` latency on verified `VBAudioVACWDM` only | Physical speakers, wired headphones, microphones, client-supplied endpoint IDs, `BTHPORT\Parameters\Keys`, PnP drivers |

> **Zero Key Material Over Broker IPC (`v2.0.2`–`v2.0.4`):** Both `ExportKeysToCallerPipe` (`v2.0.1`) and `RestoreNative.keys_pipe` (`v2.0.2`) are permanently deleted from `BrokerRequest` (`#[serde(deny_unknown_fields)]`), and `BrokerResponse` replaces raw `serde_json::Value` with a closed `BrokerResult` enum (`#[serde(deny_unknown_fields)]`). Reading Windows `BTHPORT\Parameters\Keys` (`export-windows-keys` / `windows-keys`) AND writing pairing keys back to Windows (`write-windows-keys` / `restore --keys-pipe`) strictly require an explicit UAC-elevated (`runas`) invocation with caller memory-only pipes/DPAPI, never broker IPC. Routine Medium-Integrity `RestoreNative` compares session keys against a restart-persistent, reparse-safe `data\windows_key_sync_state.json` baseline of domain-separated SHA-256 key fingerprints (`v2.0.4`, zero plaintext keys or MACs on disk): unchanged daily disconnects restore `BTHUSB` PnP cleanly with **zero UAC prompts**, while added or rotated session keys survive restarts/reboots (`sync_pending = true`), surface `"Syncing rotated pairing keys for <device> to Windows..."`, and automatically trigger one-time explicit UAC `write_windows_keys()` without stranding the adapter if declined.

**Bidirectional Authentication, Installer SID Binding & Anti-Spoofing (`win_sys::driver_broker`):**
1. **Installer User SID Binding & Per-Command Authorization (`authorize_command`):** `Install-AutoStart.ps1` persists the installing user's Windows SID (`[System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value`) into ACL-locked `%ProgramData%\BlueCaster\broker_allowed_sid.txt` (write: `SYSTEM` + `Administrators` only, non-reparse). Both the broker pipe kernel SDDL DACL and per-command `authorize_command()` reject any non-`SYSTEM` caller whose token user SID does not match `%ProgramData%\BlueCaster\broker_allowed_sid.txt` (falling back to the active console session user SID only in unit tests when absent) instead of accepting arbitrary Interactive Users.
2. **Server verifies client token & session:** Reads request frame (`<= 256 KiB`), calls `GetNamedPipeClientProcessId` + `ImpersonateNamedPipeClient` + `OpenThreadToken` (`RevertToSelf` immediately, aborting on failure), rejects Low-Integrity / AppContainer callers (`integrity < 0x2000`), rejects Session-0 / non-console callers, and enforces per-command authorization across all 5 verbs.
3. **Client verifies server:** Opens `\\.\pipe\BlueCaster-DriverBroker-v1` with `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION` (and `win_sys::secret_pipe` applies the same SQOS flags on all client-created pipes so a privileged writer/reader can never be impersonated) and calls `GetSecurityInfo` (`OWNER_SECURITY_INFORMATION`), refusing any pipe not owned by `NT AUTHORITY\SYSTEM` (`S-1-5-18`) or `BUILTIN\Administrators` (`S-1-5-32-544`).
4. **Graceful Local-Dev Fallback:** When `bluecaster-core.exe` runs unprivileged without `BlueCasterDriverBroker` installed, `app/src/core/src/driver.rs` falls back transparently to `session_host::elevation::driver_helper` (UAC prompt).

---

## 3. Strict Transactional Fail-Safe Driver Recovery

Every driver transition is persisted in `%ProgramData%\BlueCaster\driver_takeover_journal.json` (falling back to `<data_dir>\adapters\driver\driver_takeover_journal.json` only if `ProgramData` is unset) via `win_sys::fs::write_atomic` (parent/target reparse check -> PID-unique sibling temp file -> `FlushFileBuffers` / `sync_all` -> `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)`):

```mermaid
stateDiagram-v2
    [*] --> PREPARED : Write-ahead snapshot of DriverRecord + optional AdapterPin\n(flushed BEFORE DiInstallDevice; aborts if journal is corrupt OR already dirty)
    PREPARED --> COMMITTED : DiInstallDevice(winusb.inf) succeeded
    PREPARED --> RESTORING : Assign failed or aborted\n(or crash recovery on boot)
    COMMITTED --> RESTORING : Headphone disconnect / Sleep /\nWM_ENDSESSION / Exit / Boot recovery
    RESTORING --> RESTORED : Native INF + LowerFilters verified OK
    RESTORED --> [*]
```

### Fail-Closed Corruption, Dirty-Overwrite & Recovery Invariants

- **Strict `NotFound` vs. Error Separation (`win_sys::driver_journal::DriverJournal::load`):** Reads via `read_to_string_no_reparse`. Only `ErrorKind::NotFound` returns `Ok(None)`. Malformed JSON (`ErrorKind::InvalidData`), reparse-point refusals (`ErrorKind::InvalidInput`), missing required fields, `PermissionDenied`, and all other I/O errors propagate strictly as `Err(...)`.
- **Refusal to Silently Overwrite Corrupt OR Active Dirty Journals:** Both `DriverJournal::write_prepared` and `DriverJournal::transition_or_create` fail closed (`InvalidData` / I/O error on corruption, `AlreadyExists` on active dirty state): `write_prepared` refuses to overwrite any dirty journal (`Prepared`, `Committed`, or `Restoring`), and `transition_or_create` refuses to overwrite a dirty journal belonging to a different adapter — preventing a second adapter takeover from clobbering an unrecovered first adapter's recovery record until reconciled (`bluecaster-driver.exe restore-dirty` or `scripts\Restore-BluetoothAdapter.ps1`) and cleanly `Restored`.
- **Fail-Closed Removal Guards (`Install-AutoStart.ps1 -Uninstall` & `service_setup.rs remove`):** Both uninstallers inspect `%ProgramData%\BlueCaster\driver_takeover_journal.json` with reparse-point rejection before removing recovery binaries or data (`service_setup.rs` enforces this on **both** `remove(true)` and `remove(false)` so removing `bluecaster-driver.exe` can never orphan an unrecovered dirty journal), run `bluecaster-driver.exe restore-dirty` when dirty (verifying `RESTORED` afterward), abort immediately if the service fails to stop cleanly or `bluecaster-driver.exe` is missing while a journal is dirty/unreadable/corrupt, and preserve the journal + recovery binary alongside `Restore-BluetoothAdapter.ps1` instructions.
- **Strict Device-Path & Non-Empty Class/Service Guard on `SYSTEM` Recovery:** Before `restore-dirty` executes SetupAPI restoration, `DriverJournal::validate_for_restore` verifies that `instance_id` is a valid 3-segment `USB\VID_XXXX&PID_YYYY\<id>` path without traversal characters AND requires valid non-empty Bluetooth class/service metadata (or a recognized Bluetooth controller VID:PID in `controller_policy`) — never skipping empty metadata on unknown USB devices.
- **Mandatory Boot Recovery Preflight Check:** Before performing takeover, `driver::assign_winusb_with_options` enforces `boot_recovery_installed()` (resolved strictly via `SHGetKnownFolderPath`) and refuses takeover unless `%ProgramFiles%\BlueCaster\bluecaster-driver.exe`, `%ProgramData%\BlueCaster\`, and the `BlueCaster Hi-Fi Boot Recovery` (or legacy `Bluetooth Hi-Fi Boot Recovery`) task are installed (bypassable only via explicit `--skip-recovery-check`).
- **Automatic Recovery Triggers:** Graceful `Exit` / `WM_ENDSESSION`, `PowerEvent::Suspend` (Sleep / Modern Standby / Hibernate), `AtStartup` `SYSTEM` task (`restore-dirty`), and standalone `scripts/Restore-BluetoothAdapter.ps1`.

---

## 4. Cryptographic Key Protection & Secret Hygiene

1. **Encrypted At-Rest Storage (`win_sys::dpapi` & `core::driver`):** All saved Classic link keys and BLE LTK/IRK bonds are encrypted under Windows DPAPI (`CryptProtectData`, `CRYPTPROTECT_UI_FORBIDDEN`, never `CRYPTPROTECT_LOCAL_MACHINE`), prefixed with magic `BCDPAPI1`, bound to domain-separated entropy (`"BlueCaster pairing keys"` vs. `"BlueCaster service pairing keys"`), with plaintext output zeroed via `ptr::write_bytes(..., 0)` before `LocalFree`. Legacy plaintext files fail closed (`dpapi::read_secret` zeroizes plaintext bytes and returns an explicit error if DPAPI re-encryption fails), and intermediate hex strings / key buffers inside `snapshot_dpapi_keys_with_peers` are wrapped in RAII `zeroize::Zeroizing` guards so heap temporaries are scrubbed immediately after SHA-256 fingerprinting.
2. **Memory-Only Secret Transfer (`win_sys::secret_pipe`):** `bluecaster-driver.exe windows-keys` refuses plaintext file export (`--out`) by default (requiring `--unsafe-plaintext-out` explicitly). Production runs stream keys exclusively through a one-shot memory-only named pipe (`D:P(A;;GA;;;{user_sid})(A;;GA;;;SY)(A;;GA;;;BA)`, `PIPE_REJECT_REMOTE_CLIENTS`, `nMaxInstances = 1`), scrubbing RAM buffers with `win_sys::secret_pipe::zeroize_bytes()` (`write_volatile` + compiler fence).
3. **Restricted Control IPC (`win_sys::pipe`):** User control pipe `\\.\pipe\bluecaster-<user_sid>` applies `D:P(A;;GA;;;{sid})(A;;GA;;;SY)`, `reject_remote_clients(true)`, and `MAX_FRAME = 4 MiB`.

---

## 5. Memory Safety, Binary Hardening & Fuzz Testing

### 5.1 Workspace Safety Inventory & Atomic-Write Lint

Workspace lints (`Cargo.toml` + `clippy.toml`) enforce `unsafe_op_in_unsafe_fn = "deny"`, `clippy::undocumented_unsafe_blocks = "deny"`, and `disallowed-methods` banning raw `std::fs::write` in production code (requiring `win_sys::fs::write_atomic`). Out of **24 active workspace crates**, **19 contain zero `unsafe` code**:

| Category | Crates | `unsafe` Posture |
|---|---|---|
| **Enforced `#![forbid(unsafe_code)]` (16 crates)** | `bluecaster-core-exe`, `bluecaster-driver`, `bluecaster-core`, `audio-capture`, `bt-host`, `codec` (including safe Rust Bluedroid SBC-XQ port), `hci-transport`, `hid-input`, `input-helper`, `ipc`, `le-audio` *(compiled-inert)*, `pcm-link`, `pipeline`, `session-host`, `test-signal`, `voice-link` *(compiled-inert)* | **Compiler-forbidden (`#![forbid(unsafe_code)]`)** |
| **Pure-Safe Supporting Crates (3 crates)** | `a2dp-sink` *(compiled-inert)*, `dsp`, `extern-version` | **0 `unsafe` blocks** |
| **Isolated Win32 / C FFI Boundaries (5 crates + 1 vendored)** | `win-sys`, `btstack-sys` (BTstack C), `ldac-sys` (`libldac` C), `fdkaac-sys` (`fdk-aac` C++), `lc3-sys` (`liblc3` C, *compiled-inert*), vendored `nusb` | All `unsafe` isolated behind safe Rust wrappers with mandatory `// SAFETY:` proofs |

### 5.2 Compiler & PE Binary Hardening

- **Target-Scoped `.cargo/config.toml`:** `[target.x86_64-pc-windows-msvc]` enables `+crt-static`, `target-cpu=x86-64-v3`, and `control-flow-guard=yes`; `[target.aarch64-pc-windows-msvc]` enables `+crt-static` and `control-flow-guard=yes` without x86-64 CPU flags.
- **MSVC C/C++ Hardening & CI PE Gate:** `/guard:cf` (Control Flow Guard) and `/GS` (stack security cookies) across all C/C++ FFI build scripts; `.github/workflows/ci.yml` builds `--release --locked` binaries on every push/PR and parses the PE32+ `DllCharacteristics` header of `bluecaster-core.exe` and `bluecaster-driver.exe` to assert `GUARD_CF`, `DYNAMIC_BASE` (ASLR), and `NX_COMPAT`.
- **CPUID Preflight:** `win_sys::cpu::check_x86_64_v3_or_report()` checks `AVX2`/`FMA`/`BMI2` before running vectorized code so older CPUs show a clean error instead of `STATUS_ILLEGAL_INSTRUCTION`.

### 5.3 Fuzz Harnesses (CI Smoke-Tested + Scheduled Weekly Runs) (`fuzz/`)

Two `#![forbid(unsafe_code)]`, OS-independent pure-Rust fuzz targets live under `fuzz/fuzz_targets/` to stress untrusted over-the-air protocol and descriptor parsers:

1. **`fuzz_avdtp_negotiation`** — fuzzes `codec::caps` (`SbcCapabilities`, `AacCapabilities`, variable-length `RemoteCaps::add_vendor` TLV parsing, `choose`, and `configuration_vbr`).
2. **`fuzz_hid_descriptor`** — fuzzes `hid-input` (`ReportDescriptor::parse`, `Decoder::decode`, `apply_feature_report`, and the `Decoder::release_all()` zero-stuck-input invariant).

Every push and PR smoke-tests both harnesses in [.github/workflows/ci.yml](../.github/workflows/ci.yml), and [.github/workflows/fuzz.yml](../.github/workflows/fuzz.yml) runs a scheduled weekly 5-minute coverage-guided `cargo +nightly fuzz run` campaign (with libFuzzer + ASan) on `ubuntu-latest` and uploads any crash artifacts automatically.

- **Verified Baseline CI Fuzz Run:** [Weekly Parser Fuzzing #2 (`run 49571476448`)](https://github.com/alexmyc/bluecaster-windows/actions/runs/49571476448) — nightly `libFuzzer` + AddressSanitizer on `fuzz_avdtp_negotiation` and `fuzz_hid_descriptor` (`0` crashes, coverage corpus persisted via `actions/cache`).

**Running Locally:**

```powershell
# 1. Cross-platform / Windows CI smoke check & deterministic seed corpus tests (stable Rust):
cargo check --manifest-path fuzz/Cargo.toml
cargo test --manifest-path fuzz/Cargo.toml
cargo run --manifest-path fuzz/Cargo.toml --bin fuzz_avdtp_negotiation
cargo run --manifest-path fuzz/Cargo.toml --bin fuzz_hid_descriptor
```

```bash
# 2. Coverage-guided libFuzzer campaign (Linux / WSL with nightly + cargo-fuzz):
cargo install cargo-fuzz
cargo +nightly fuzz run fuzz_avdtp_negotiation --fuzz-dir fuzz --features libfuzzer -- -max_total_time=300
cargo +nightly fuzz run fuzz_hid_descriptor --fuzz-dir fuzz --features libfuzzer -- -max_total_time=300
```

---

## 6. Hardening & Verification Roadmap

| Priority | Initiative | Status / Next Step |
|---|---|---|
| **Done** | ACL-Locked `%ProgramFiles%\BlueCaster\` + `%ProgramData%\BlueCaster\` `SYSTEM` Boot Recovery, Reparse-Point Guard & Strict `DriverJournal` (Corrupt + Dirty-Overwrite Refusal + PnP Class Validation) | Shipped (`Install-AutoStart.ps1`, `fs.rs`, `driver_journal.rs`, `driver.rs`) |
| **Done** | Pure-Rust OTA Parser Fuzz Harnesses (`fuzz_avdtp_negotiation`, `fuzz_hid_descriptor`), SHA-Pinned CI + Weekly `fuzz.yml`, and A2DP Hot-Path Zero-Alloc Verification (`a2dp_no_alloc.rs`) | Shipped (`fuzz/`, `pipeline/tests/a2dp_no_alloc.rs`, `.github/workflows/`) |
| **Done** | **Medium-Integrity De-Elevation Broker Service (`v2.0.4`)** | Shipped (`win_sys::driver_broker`, `bluecaster-driver.exe broker-service`: 5-verb allowlist, zero `BTHPORT\Parameters\Keys` reads/writes over broker IPC, strictly typed non-secret `BrokerResult` enum, server-derived `%ProgramData%` paths, installer SID binding, per-command `authorize_command`, UAC-only key export, and restart-persistent SHA-256 key-rotation detection triggering UAC `write_windows_keys()` only when keys change) |
| **Done** | **Pipeline Integration Test (Mock-HCI) (`v2.0.0`)** | Shipped (`pipeline/tests/e2e_mock_hci.rs`: 10,000+ frames LDAC/SBC-XQ, 1-hour virtual clock drift `< 0.1 ms`, ACL stall + USB surprise removal chaos) |
| **P2** | **Adaptive Closed-Loop Audio Resampling PI Tracking** | Extend fixed QPC hardware pacing (`win_sys::hires_timer`) with dynamic WASAPI-to-Bluetooth fractional sample-rate drift compensation (`dsp::drift`) |
