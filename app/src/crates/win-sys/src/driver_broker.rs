//! Minimal privileged driver broker IPC (Medium-Integrity privilege separation).
//!
//! Decouples untrusted over-the-air protocol parsing and audio DSP
//! (`bluecaster-core.exe` running at **Medium Integrity / Standard User**) from
//! privileged PnP driver switching (`DiInstallDevice`), native `BTHENUM` profile
//! quarantine, and hardware-verified VB-CABLE virtual endpoint lifecycle actions
//! (`bluecaster-driver.exe broker-service` running as `NT AUTHORITY\LocalSystem`).
//!
//! ## Security Properties (`v2.0.2`)
//! 1. **Strict 5-Verb Typed Allowlist (`#[serde(deny_unknown_fields)]`):**
//!    Only `AssignWinUsb`, `RestoreNative`, `RecoverDirtyJournal`,
//!    `GuardBtAudioProfiles`, and `ManageVirtualAudioEndpoint` exist in the wire
//!    schema (`ExportKeysToCallerPipe` and all client-supplied `journal_path`,
//!    `pin_path`, `previous`, and `keys_pipe` fields are removed and strictly
//!    rejected by `deny_unknown_fields`). Reading and writing
//!    `BTHPORT\Parameters\Keys` always require an explicit UAC-elevated
//!    (`runas`) invocation (`export-windows-keys` / `windows-keys` /
//!    `write-windows-keys`), never broker IPC.
//! 2. **Strictly Typed Non-Secret `BrokerResponse` / `BrokerResult`:**
//!    `BrokerResponse.result` uses a closed `BrokerResult` enum decorated with
//!    `#[serde(deny_unknown_fields)]` instead of raw `serde_json::Value`,
//!    guaranteeing only non-secret status fields (never `replaced_keys`,
//!    `replaced_le_keys`, `link_key`, `ltk`, or `irk`) can cross the pipe.
//! 3. **Server-Derived `%ProgramData%\BlueCaster\` Paths & Live PnP Verification:**
//!    The broker derives `driver_takeover_journal.json`, `adapter_pin.json`, and
//!    `boot-recovery.log` exclusively server-side via `DriverJournal::system_recovery_dir()`
//!    with full NTFS reparse-point rejection, re-enumerates live PnP devices to
//!    verify genuine Bluetooth USB controllers (`GUID_DEVCLASS_BLUETOOTH` / `USB`),
//!    and enforces fail-closed `ControllerPolicy` on Medium-Integrity callers.
//! 4. **Installer User SID Binding & Per-Command Authorization (`authorize_command`):**
//!    Authorizes every broker verb individually against the installing user's SID
//!    persisted in ACL-locked `%ProgramData%\BlueCaster\broker_allowed_sid.txt`
//!    (falling back to the active console session user SID only when absent in
//!    unit tests) rather than accepting arbitrary Interactive Users.
//! 5. **Anti-Pipe-Squatting:** The server creates the first instance with
//!    `FILE_FLAG_FIRST_PIPE_INSTANCE | PIPE_REJECT_REMOTE_CLIENTS` and a
//!    protected SDDL DACL granting the bound installing user SID read/write only
//!    (omitting `FILE_APPEND_DATA`). Clients verify via `GetSecurityInfo` that
//!    the pipe owner SID is `NT AUTHORITY\SYSTEM` (`S-1-5-18`) or
//!    `BUILTIN\Administrators` (`S-1-5-32-544`).

use std::io;
use std::os::windows::io::{BorrowedHandle, RawHandle};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_GENERIC_READ, FILE_SHARE_NONE, FILE_WRITE_ATTRIBUTES,
    FILE_WRITE_DATA, FlushFileBuffers, OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_WAIT, WaitNamedPipeW,
};
use windows::core::PCWSTR;

use crate::controller_policy::{SupportLevel, TakeoverPolicy, classify_vid_pid};
use crate::driver::DriverKind;
use crate::driver_journal::{system_allowed_sid_path, validate_usb_bluetooth_instance_id};
use crate::pipe_peer::{
    ADMINISTRATORS_SID, ClientIdentity, INTEGRITY_HIGH, INTEGRITY_MEDIUM, SYSTEM_SID, active_console_session,
    client_identity, server_process,
};
use crate::usb_adapters::UsbDevice;

/// Windows SCM service name for the minimal privileged PnP driver broker.
pub const BROKER_SERVICE_NAME: &str = "BlueCasterDriverBroker";
/// Display name shown in `services.msc`.
pub const BROKER_SERVICE_DISPLAY: &str = "BlueCaster Privileged Driver Broker";
/// Service description shown in `services.msc`.
pub const BROKER_SERVICE_DESCRIPTION: &str = "Minimal LocalSystem PnP & virtual-audio broker allowing Medium-Integrity BlueCaster to switch/restore verified USB Bluetooth drivers, guard BTHENUM audio profiles, and manage the VB-CABLE virtual endpoint via a strict 5-verb allowlist with server-derived %ProgramData% paths and installer SID binding.";

/// Canonical local-only named pipe served by `BlueCasterDriverBroker`.
pub const BROKER_PIPE_NAME: &str = r"\\.\pipe\BlueCaster-DriverBroker-v1";

/// Strict upper bound on any single RPC request or response frame (256 KiB).
pub const MAX_BROKER_FRAME_BYTES: usize = 256 * 1024;

/// Pipe kernel buffer size (64 KiB).
const BROKER_PIPE_BUF_BYTES: u32 = 64 * 1024;

/// Client access mask: read + write data + write attributes, intentionally
/// omitting `FILE_APPEND_DATA` (which would allow creating new pipe instances).
const CLIENT_ACCESS: u32 = 0x0012_019B;

/// Windows standard Bluetooth PnP device setup class GUID (`Bluetooth`).
const BLUETOOTH_CLASS_GUID: &str = "{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}";
/// Windows WinUSB / USBDevice PnP setup class GUID (`USBDevice`).
const USB_DEVICE_CLASS_GUID: &str = "{88BAE032-5A81-49F0-BC3D-A4FF138216D6}";
/// Windows USB controller/hub PnP setup class GUID (`USB`).
const USB_CLASS_GUID: &str = "{36FC9E60-C465-11CF-8056-444553540000}";

/// Strictly scoped virtual playback endpoint operations accepted by
/// `BlueCasterDriverBroker`. The broker NEVER accepts arbitrary audio endpoint
/// IDs from clients — it verifies immutable `VBAudioVACWDM` hardware properties
/// inside `LocalSystem` so physical speakers and wired earphones can never be
/// modified or hidden.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum VirtualAudioAction {
    /// Permanently hide VB-CABLE's inferior `CABLE Input` endpoint only.
    HideInferiorCableInput {},
    /// Dynamically rename (`<headphone_name> (BlueCaster Hi-Fi)`), unhide,
    /// enforce 2-ch 24-bit 48000 Hz stereo, Exclusive Mode + Priority,
    /// `Disable_SysFx = 1`, and VB-CABLE 48000 Hz / 2048-sample latency
    /// strictly on the hardware-verified `VBAudioVACWDM` 16ch endpoint.
    ActivateCable16ch {
        #[serde(default)]
        headphone_name: Option<String>,
    },
    /// Reset friendly name back to `BlueCaster Hi-Fi Headphones`, hide
    /// `CABLE In 16ch`, and keep inferior `CABLE Input` hidden.
    DeactivateCable16chForIdle {},
}

/// Strict 5-verb typed RPC allowlist accepted by `BlueCasterDriverBroker`.
///
/// Client-supplied `journal_path`, `pin_path`, `previous`, and `keys_pipe` fields
/// are intentionally absent (rejected by `#[serde(deny_unknown_fields)]`): the
/// server derives `%ProgramData%\BlueCaster\` paths exclusively itself, never
/// reads or writes `BTHPORT\Parameters\Keys` over broker IPC, and never takes
/// filesystem paths or arbitrary endpoint IDs from the IPC client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrokerRequest {
    /// Switch a validated USB Bluetooth adapter to inbox `winusb.inf` after
    /// persisting a durable 4-state `DriverJournal` snapshot under
    /// `%ProgramData%\BlueCaster\`.
    AssignWinUsb {
        instance_id: String,
        #[serde(default)]
        allow_untested: bool,
        #[serde(default)]
        allow_experimental: bool,
        #[serde(default)]
        force_unsupported: bool,
        #[serde(default)]
        skip_recovery_check: bool,
    },
    /// Restore a validated USB Bluetooth adapter from `WinUSB` back to its
    /// server-recorded / pinned native Bluetooth driver (PnP restore only;
    /// key write-back uses explicit UAC `write-windows-keys`).
    RestoreNative {
        instance_id: String,
        #[serde(default)]
        remove_packages: Vec<String>,
    },
    /// Inspect and recover any dirty (`PREPARED`/`COMMITTED`/`RESTORING`) WAL
    /// driver journal under `%ProgramData%\BlueCaster\` back to native Bluetooth.
    RecoverDirtyJournal {
        #[serde(default)]
        dry_run: bool,
    },
    /// Temporarily disable (`disable = true`) or re-enable (`disable = false`)
    /// ONLY the 4 hardcoded Windows `BTHENUM` Classic audio/AVRCP/HFP service
    /// profiles (`110B`, `110C`, `110E`, `111E`) for the validated Bluetooth
    /// MAC address (prevents delayed post-`Disconnect` Windows reconnection
    /// probes from glitching 1-device-mode phone playback while preserving
    /// `BTHLE` mice and `DEV_<MAC>` pairing).
    GuardBtAudioProfiles { mac: String, disable: bool },
    /// Execute a hardware-verified `VBAudioVACWDM` virtual audio endpoint
    /// lifecycle action (`HideInferiorCableInput`, `ActivateCable16ch`, or
    /// `DeactivateCable16chForIdle`) without exposing arbitrary endpoint IDs.
    ManageVirtualAudioEndpoint { action: VirtualAudioAction },
}

/// Fixed-schema structured error detail returned by [`BrokerResult::Error`].
///
/// Strictly forbids arbitrary JSON maps (`serde_json::Value`) or key-material
/// fields (`replaced_keys`, `replaced_le_keys`, `link_key`, `ltk`, `irk`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerErrorDetail {
    pub kind: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub win32: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Strictly typed, non-secret status payload returned by `BlueCasterDriverBroker`.
///
/// Decorated with `#[serde(deny_unknown_fields)]` so no raw hex keys or
/// Windows registry key structures (`replaced_keys`, `replaced_le_keys`,
/// `link_key`, `ltk`, `irk`) can ever be serialized over the broker pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrokerResult {
    Assign {
        ok: bool,
        already_winusb: bool,
        class_changed: bool,
        reboot_required: bool,
        timed_out: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_kind: Option<String>,
    },
    Restore {
        ok: bool,
        already_restored: bool,
        reboot_required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matches_previous: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_kind: Option<String>,
    },
    RestoreDirty {
        ok: bool,
        dirty: bool,
        #[serde(default)]
        dry_run: bool,
        #[serde(default)]
        recovered: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        journal_state: Option<String>,
        #[serde(default)]
        already_restored: bool,
        #[serde(default)]
        reboot_required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        matches_previous: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state_kind: Option<String>,
    },
    GuardBtAudioProfiles {
        ok: bool,
        disabled: bool,
        profiles_changed: usize,
    },
    VirtualAudio {
        ok: bool,
        action: String,
    },
    Error {
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed_command: Option<String>,
        error: BrokerErrorDetail,
    },
}

/// Structured RPC response returned by the driver broker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrokerResponse {
    /// Matches `bluecaster-driver.exe` exit codes (`0` = OK, `1` = FAILED,
    /// `2` = USAGE/REJECTED, `3` = NOT_ELEVATED / PERMISSION_DENIED,
    /// `4` = NO_DEVICE, `5` = UNVERIFIED).
    pub exit_code: u8,
    /// Strictly typed non-secret broker result payload.
    pub result: BrokerResult,
}

impl BrokerResponse {
    pub fn rejected(reason: &str) -> Self {
        Self {
            exit_code: 2,
            result: BrokerResult::Error {
                ok: false,
                failed_command: None,
                error: BrokerErrorDetail {
                    kind: "broker_rejected".into(),
                    message: reason.to_string(),
                    rollback: None,
                    step: None,
                    win32: None,
                    package: None,
                    reason: None,
                },
            },
        }
    }

    pub fn permission_denied(reason: &str) -> Self {
        Self {
            exit_code: 3,
            result: BrokerResult::Error {
                ok: false,
                failed_command: None,
                error: BrokerErrorDetail {
                    kind: "permission_denied".into(),
                    message: reason.to_string(),
                    rollback: None,
                    step: None,
                    win32: None,
                    package: None,
                    reason: None,
                },
            },
        }
    }
}

fn is_valid_mac_address(s: &str) -> bool {
    let parts: Vec<&str> = s.split([':', '-']).collect();
    parts.len() == 6 && parts.iter().all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn is_valid_mac_or_hex(s: &str) -> bool {
    is_valid_mac_address(s) || (s.len() == 12 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn validate_optional_headphone_name(opt: Option<&str>) -> Result<(), String> {
    let Some(name) = opt else { return Ok(()) };
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 80 {
        return Err(format!("headphone_name length invalid ({})", trimmed.len()));
    }
    if trimmed.chars().any(|c| c.is_control() || matches!(c, '\\' | '/' | '<' | '>' | '"' | '|')) {
        return Err("headphone_name contains disallowed control or path characters".into());
    }
    Ok(())
}

fn is_valid_oem_inf(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.len() <= 32
        && lower.starts_with("oem")
        && lower.ends_with(".inf")
        && lower[3..lower.len() - 4].bytes().all(|b| b.is_ascii_digit())
        && lower.len() > 7
}

impl BrokerRequest {
    /// Short verb name for audit logs (never includes MACs, paths, or secrets).
    pub fn verb_name(&self) -> &'static str {
        match self {
            Self::AssignWinUsb { .. } => "assign_win_usb",
            Self::RestoreNative { .. } => "restore_native",
            Self::RecoverDirtyJournal { .. } => "recover_dirty_journal",
            Self::GuardBtAudioProfiles { .. } => "guard_bt_audio_profiles",
            Self::ManageVirtualAudioEndpoint { .. } => "manage_virtual_audio_endpoint",
        }
    }

    /// Strict syntactic & security boundary validation run BEFORE any SetupAPI
    /// or registry call executes.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::AssignWinUsb { instance_id, .. } => validate_usb_bluetooth_instance_id(instance_id),
            Self::RestoreNative { instance_id, remove_packages } => {
                validate_usb_bluetooth_instance_id(instance_id)?;
                if remove_packages.len() > 16 {
                    return Err("too many remove_packages entries".into());
                }
                for pkg in remove_packages {
                    if !is_valid_oem_inf(pkg) {
                        return Err(format!("invalid third-party package name: {pkg}"));
                    }
                }
                Ok(())
            }
            Self::RecoverDirtyJournal { .. } => Ok(()),
            Self::GuardBtAudioProfiles { mac, .. } => {
                if !is_valid_mac_or_hex(mac) {
                    return Err("invalid Bluetooth MAC format for BTHENUM audio profile guard".into());
                }
                Ok(())
            }
            Self::ManageVirtualAudioEndpoint { action } => {
                if let VirtualAudioAction::ActivateCable16ch { headphone_name } = action {
                    validate_optional_headphone_name(headphone_name.as_deref())?;
                }
                Ok(())
            }
        }
    }

    /// Defense-in-depth privilege clamp applied when the authenticated caller
    /// is unprivileged (`integrity < INTEGRITY_HIGH`): clears ALL bypass
    /// overrides (`allow_untested`, `allow_experimental`, `force_unsupported`,
    /// `skip_recovery_check`) so a Medium-Integrity caller can NEVER switch
    /// untested/experimental/unknown controllers or skip Boot Recovery.
    pub fn clamp_for_caller(&mut self, caller: &ClientIdentity) {
        if (!caller.elevated && caller.integrity < INTEGRITY_HIGH)
            && let Self::AssignWinUsb {
                allow_untested, allow_experimental, force_unsupported, skip_recovery_check, ..
            } = self
        {
            *allow_untested = false;
            *allow_experimental = false;
            *force_unsupported = false;
            *skip_recovery_check = false;
        }
    }
}

/// Policy describing how the installer-pinned user SID was resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllowedSidPolicy<'a> {
    /// Installer-persisted SID read strictly from non-reparse
    /// `%ProgramData%\BlueCaster\broker_allowed_sid.txt`.
    PinnedSid(&'a str),
    /// Active console session user SID fallback used ONLY when the SID file is
    /// absent in isolated unit tests (`!require_console_session` or `cfg!(test)`).
    ConsoleFallbackSid(&'a str),
    /// Production fail-closed state when `broker_allowed_sid.txt` is missing,
    /// corrupt, or a reparse point.
    MissingRequiredSid(&'a str),
}

/// Validates syntactic format of a canonical Windows SID string (`S-1-...`).
pub fn is_valid_windows_sid(s: &str) -> bool {
    let trimmed = s.trim();
    if trimmed.len() < 7 || trimmed.len() > 128 || !trimmed.starts_with("S-1-") {
        return false;
    }
    trimmed[4..].split('-').all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
}

/// Reads the ACL-locked installer user SID file without following symlinks or
/// NTFS junctions. Returns `Ok(None)` strictly on `ErrorKind::NotFound`.
pub fn load_allowed_user_sid(path: &Path) -> io::Result<Option<String>> {
    load_allowed_user_sid_with(path, crate::fs::read_to_string_no_reparse)
}

/// Reads `%ProgramData%\BlueCaster\broker_allowed_sid.txt` inside production
/// `LocalSystem` broker paths: rejects reparse points AND enforces that both
/// `%ProgramData%\BlueCaster` and `broker_allowed_sid.txt` are owned strictly
/// by `SYSTEM` (`S-1-5-18`) or `Administrators` (`S-1-5-32-544`).
pub fn load_allowed_user_sid_trusted(path: &Path) -> io::Result<Option<String>> {
    load_allowed_user_sid_with(path, crate::fs::read_to_string_trusted_owner_no_reparse)
}

fn load_allowed_user_sid_with(path: &Path, reader: fn(&Path) -> io::Result<String>) -> io::Result<Option<String>> {
    let text = match reader(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let trimmed = text.trim_start_matches('\u{FEFF}').trim().to_string();
    if !is_valid_windows_sid(&trimmed) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid Windows SID inside {}", path.display()),
        ));
    }
    Ok(Some(trimmed))
}

/// Enforces per-command authorization (`authorize_command` + explicit SID and
/// session binding) for every remaining broker verb (`AssignWinUsb`,
/// `RestoreNative`, `RecoverDirtyJournal`, `GuardBtAudioProfiles`,
/// `ManageVirtualAudioEndpoint`).
pub fn authorize_command_with_policy(
    caller: &ClientIdentity,
    req: &BrokerRequest,
    require_console_session: bool,
    active_console: Option<u32>,
    allowed_sid: AllowedSidPolicy<'_>,
) -> io::Result<()> {
    req.validate().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

    if caller.integrity < INTEGRITY_MEDIUM {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing Low/Untrusted integrity caller pid={} integrity=0x{:x}", caller.pid, caller.integrity),
        ));
    }
    if caller.user_sid == SYSTEM_SID {
        return Ok(());
    }

    match allowed_sid {
        AllowedSidPolicy::PinnedSid(expected_sid) | AllowedSidPolicy::ConsoleFallbackSid(expected_sid) => {
            if !caller.user_sid.eq_ignore_ascii_case(expected_sid) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing unauthorized user SID '{}' for {} (expected '{}')",
                        caller.user_sid,
                        req.verb_name(),
                        expected_sid
                    ),
                ));
            }
        }
        AllowedSidPolicy::MissingRequiredSid(reason) => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing {} without verified allowed SID: {reason}", req.verb_name()),
            ));
        }
    }

    let is_elevated_admin = caller.elevated || caller.integrity >= INTEGRITY_HIGH;
    if !is_elevated_admin && require_console_session {
        if caller.session_id == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing unprivileged Session-0 caller pid={}", caller.pid),
            ));
        }
        if let Some(console) = active_console
            && caller.session_id != console
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "refusing non-console session caller pid={} session={} active_console={console}",
                    caller.pid, caller.session_id
                ),
            ));
        }
    }

    match req {
        BrokerRequest::AssignWinUsb {
            allow_untested,
            allow_experimental,
            force_unsupported,
            skip_recovery_check,
            ..
        } => {
            if !is_elevated_admin
                && (*allow_untested || *allow_experimental || *force_unsupported || *skip_recovery_check)
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "Medium-Integrity callers cannot request ControllerPolicy or recovery bypass flags",
                ));
            }
            Ok(())
        }
        BrokerRequest::RestoreNative { .. }
        | BrokerRequest::RecoverDirtyJournal { .. }
        | BrokerRequest::GuardBtAudioProfiles { .. }
        | BrokerRequest::ManageVirtualAudioEndpoint { .. } => Ok(()),
    }
}

/// Convenience production entry point for per-command authorization using
/// server-derived `%ProgramData%\BlueCaster\broker_allowed_sid.txt`.
pub fn authorize_command(caller: &ClientIdentity, req: &BrokerRequest) -> io::Result<()> {
    let active_console = active_console_session();
    let fallback_sid = crate::pipe::current_user_sid().ok();
    let loaded_sid = system_allowed_sid_path().map(|p| load_allowed_user_sid_trusted(&p));
    match loaded_sid {
        Some(Ok(Some(sid))) => {
            authorize_command_with_policy(caller, req, true, active_console, AllowedSidPolicy::PinnedSid(&sid))
        }
        Some(Ok(None)) if cfg!(test) => match fallback_sid.as_deref() {
            Some(sid) => authorize_command_with_policy(
                caller,
                req,
                false,
                active_console,
                AllowedSidPolicy::ConsoleFallbackSid(sid),
            ),
            None => authorize_command_with_policy(
                caller,
                req,
                false,
                active_console,
                AllowedSidPolicy::MissingRequiredSid("no current user SID available"),
            ),
        },
        Some(Ok(None)) => authorize_command_with_policy(
            caller,
            req,
            true,
            active_console,
            AllowedSidPolicy::MissingRequiredSid(
                "broker_allowed_sid.txt not present in %ProgramData%\\BlueCaster\\; run Install-AutoStart.ps1 as Administrator",
            ),
        ),
        Some(Err(e)) => authorize_command_with_policy(
            caller,
            req,
            true,
            active_console,
            AllowedSidPolicy::MissingRequiredSid(&format!("failed to read broker_allowed_sid.txt: {e}")),
        ),
        None => authorize_command_with_policy(
            caller,
            req,
            true,
            active_console,
            AllowedSidPolicy::MissingRequiredSid("cannot resolve %ProgramData%\\BlueCaster\\ directory"),
        ),
    }
}

/// Server-side live PnP enumeration + fail-closed `ControllerPolicy` guard.
///
/// Re-verifies `instance_id` against live enumerated `UsbDevice`s so a
/// Medium-Integrity caller can never switch non-Bluetooth USB hardware
/// (docks, hubs, storage, HID) or bypass `ControllerPolicy` checks.
pub fn verify_broker_pnp_target(
    instance_id: &str,
    live_devices: &[UsbDevice],
    caller: &ClientIdentity,
    requested_policy: TakeoverPolicy,
    for_assign: bool,
    dirty_journal_instance: Option<&str>,
) -> Result<(), String> {
    validate_usb_bluetooth_instance_id(instance_id)?;

    let is_privileged = caller.elevated || caller.integrity >= INTEGRITY_HIGH || caller.user_sid == SYSTEM_SID;
    let effective_policy = if is_privileged { requested_policy } else { TakeoverPolicy::fail_closed() };

    if let Some(dev) = live_devices.iter().find(|d| d.instance_id.eq_ignore_ascii_case(instance_id)) {
        let class_guid = dev.driver.class_guid.trim();
        if !class_guid.is_empty()
            && !class_guid.eq_ignore_ascii_case(BLUETOOTH_CLASS_GUID)
            && !class_guid.eq_ignore_ascii_case(USB_DEVICE_CLASS_GUID)
            && !class_guid.eq_ignore_ascii_case(USB_CLASS_GUID)
        {
            return Err(format!("refusing PnP target {instance_id} with non-Bluetooth/USB setup class '{class_guid}'"));
        }
        if dev.other_class() || dev.vendor_function() {
            return Err(format!("refusing non-Bluetooth USB device class on {instance_id}"));
        }
        let class = classify_vid_pid(dev.vid, dev.pid);
        let is_genuine_bt = dev.says_bluetooth()
            || (dev.driver_kind == DriverKind::WinUsb && !matches!(class.level, SupportLevel::Unknown));
        if !is_genuine_bt {
            return Err(format!(
                "refusing USB device {instance_id} ({:04X}:{:04X}) without verified Bluetooth interface/class",
                dev.vid, dev.pid
            ));
        }
        if for_assign {
            effective_policy.evaluate(&class)?;
        } else if effective_policy.evaluate(&class).is_err()
            && !dirty_journal_instance.is_some_and(|j| j.eq_ignore_ascii_case(instance_id))
        {
            return Err(format!("refusing restore of unverified adapter {instance_id} without matching dirty journal"));
        }
        Ok(())
    } else if !for_assign && dirty_journal_instance.is_some_and(|j| j.eq_ignore_ascii_case(instance_id)) {
        Ok(())
    } else {
        Err(format!("target Bluetooth controller {instance_id} is not present in live PnP enumeration"))
    }
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

struct OwnedPipe(HANDLE);

// SAFETY: Win32 named pipe handles are process-wide kernel handles safe to move between threads.
unsafe impl Send for OwnedPipe {}

impl OwnedPipe {
    fn as_borrowed(&self) -> BorrowedHandle<'_> {
        // SAFETY: `self.0` is a valid non-null handle owned by `self` for the lifetime of the borrow.
        unsafe { BorrowedHandle::borrow_raw(self.0.0 as RawHandle) }
    }
}

impl Drop for OwnedPipe {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: handle owned exclusively by this wrapper.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

fn write_exact_handle(h: HANDLE, data: &[u8]) -> io::Result<()> {
    let mut off = 0;
    while off < data.len() {
        let mut written = 0u32;
        // SAFETY: `h` is open for write and `data[off..]` is valid for the call.
        unsafe { WriteFile(h, Some(&data[off..]), Some(&mut written), None) }.map_err(io::Error::other)?;
        if written == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "broker pipe write returned 0 bytes"));
        }
        off += written as usize;
    }
    Ok(())
}

fn read_exact_handle(h: HANDLE, dst: &mut [u8]) -> io::Result<()> {
    let mut off = 0;
    while off < dst.len() {
        let mut read = 0u32;
        // SAFETY: `h` is open for read and `dst[off..]` is valid for the call.
        unsafe { ReadFile(h, Some(&mut dst[off..]), Some(&mut read), None) }.map_err(io::Error::other)?;
        if read == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "broker pipe closed before frame completed"));
        }
        off += read as usize;
    }
    Ok(())
}

fn write_frame(h: HANDLE, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_BROKER_FRAME_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "broker frame exceeds 256 KiB limit"));
    }
    let len_hdr = (payload.len() as u32).to_le_bytes();
    write_exact_handle(h, &len_hdr)?;
    write_exact_handle(h, payload)?;
    // SAFETY: `h` is a valid open pipe handle.
    let _ = unsafe { FlushFileBuffers(h) };
    Ok(())
}

fn read_frame(h: HANDLE) -> io::Result<Vec<u8>> {
    let mut len_hdr = [0u8; 4];
    read_exact_handle(h, &mut len_hdr)?;
    let len = u32::from_le_bytes(len_hdr) as usize;
    if len == 0 || len > MAX_BROKER_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("broker frame length {len} outside 1..={MAX_BROKER_FRAME_BYTES}"),
        ));
    }
    let mut buf = vec![0u8; len];
    read_exact_handle(h, &mut buf)?;
    Ok(buf)
}

fn create_broker_pipe_instance(name: &str, first: bool, allowed_sid: Option<&str>) -> io::Result<OwnedPipe> {
    let own = crate::pipe::current_user_sid()?;
    // Protected DACL: SYSTEM, Administrators, and own process SID get Generic All.
    // When installer SID binding is configured (`allowed_sid`), grant read + write
    // ONLY (no FILE_APPEND_DATA) strictly to that specific user SID rather than
    // accepting arbitrary Interactive Users (`IU`).
    let client_ace = allowed_sid.map(|sid| format!("(A;;0x{CLIENT_ACCESS:x};;;{sid})")).unwrap_or_default();
    let sddl = wide_str(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{own}){client_ace}"));
    let mut sd = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `sddl` is NUL-terminated; `sd` receives a LocalAlloc'd descriptor freed below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut sd, None)
    }
    .map_err(io::Error::other)?;
    let attrs = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: false.into(),
    };
    let wide_name = wide_str(name);
    let mut open_mode = PIPE_ACCESS_DUPLEX;
    if first {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let pipe_mode = PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS;
    // SAFETY: `wide_name` is NUL-terminated and `attrs` holds a valid security descriptor.
    let handle = unsafe {
        CreateNamedPipeW(
            PCWSTR(wide_name.as_ptr()),
            open_mode,
            pipe_mode,
            1,
            BROKER_PIPE_BUF_BYTES,
            BROKER_PIPE_BUF_BYTES,
            5_000,
            Some(&attrs),
        )
    };
    // SAFETY: `sd` was allocated by `ConvertStringSecurityDescriptorToSecurityDescriptorW`.
    unsafe { LocalFree(Some(HLOCAL(sd.0))) };
    if handle.is_invalid() {
        return Err(io::Error::last_os_error());
    }
    Ok(OwnedPipe(handle))
}

fn poke_stop_client(name: &str) {
    let wide = wide_str(name);
    // SAFETY: `wide` is a NUL-terminated local pipe path.
    if let Ok(h) = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            None,
        )
    } && !h.is_invalid()
    {
        // SAFETY: valid handle returned by `CreateFileW`.
        let _ = unsafe { CloseHandle(h) };
    }
}

/// Synchronous server loop for `BlueCasterDriverBroker`.
///
/// Serves sequential requests over a single SDDL-hardened, local-only named
/// pipe instance (serializing SetupAPI `DiInstallDevice` transitions naturally).
pub struct BrokerServer {
    pipe_name: String,
    pipe: OwnedPipe,
    require_console_session: bool,
    allowed_sid_path: Option<PathBuf>,
}

impl BrokerServer {
    /// Creates the first exclusive instance of `pipe_name` (fails if another
    /// process already owns the pipe name). When `require_console_session` is
    /// true (SCM service), binds the pipe DACL & per-command verifier to
    /// `%ProgramData%\BlueCaster\broker_allowed_sid.txt`.
    pub fn bind(pipe_name: &str, require_console_session: bool) -> io::Result<Self> {
        let sid_path = require_console_session.then(system_allowed_sid_path).flatten();
        Self::bind_with_allowed_sid_path(pipe_name, require_console_session, sid_path)
    }

    /// Creates a broker pipe server bound explicitly to `allowed_sid_path`
    /// (used in unit tests to verify fail-closed installer SID enforcement).
    pub fn bind_with_allowed_sid_path(
        pipe_name: &str,
        require_console_session: bool,
        allowed_sid_path: Option<PathBuf>,
    ) -> io::Result<Self> {
        let dacl_sid = if require_console_session {
            allowed_sid_path.as_deref().map(load_allowed_user_sid_trusted).transpose()?.flatten()
        } else {
            allowed_sid_path.as_deref().and_then(|p| load_allowed_user_sid(p).ok().flatten())
        };
        let pipe = create_broker_pipe_instance(pipe_name, true, dacl_sid.as_deref())?;
        Ok(Self { pipe_name: pipe_name.to_string(), pipe, require_console_session, allowed_sid_path })
    }

    pub fn pipe_name(&self) -> &str {
        &self.pipe_name
    }

    /// Wakes a blocked `serve_one` / `serve_loop` cleanly during service shutdown.
    pub fn signal_stop(pipe_name: &str, stop_flag: &AtomicBool) {
        stop_flag.store(true, Ordering::Release);
        poke_stop_client(pipe_name);
    }

    /// Accepts and handles a single client connection, disconnecting the pipe
    /// instance cleanly before returning.
    pub fn serve_one<F>(&self, stop_flag: &AtomicBool, mut handler: F) -> io::Result<bool>
    where
        F: FnMut(&ClientIdentity, BrokerRequest) -> BrokerResponse,
    {
        // SAFETY: `self.pipe.0` is a valid synchronous server pipe handle.
        let connected = unsafe { ConnectNamedPipe(self.pipe.0, None) };
        match connected {
            Ok(()) => {}
            Err(e) if crate::usb_adapters::win32_code(&e) == ERROR_PIPE_CONNECTED.0 => {}
            Err(e) => return Err(io::Error::other(e)),
        }
        if stop_flag.load(Ordering::Acquire) {
            // SAFETY: valid connected server pipe handle.
            let _ = unsafe { DisconnectNamedPipe(self.pipe.0) };
            return Ok(false);
        }

        let response = match read_frame(self.pipe.0) {
            Ok(raw) => {
                // Windows permits `ImpersonateNamedPipeClient` strictly after the first read.
                match client_identity(self.pipe.as_borrowed()) {
                    Ok(caller) => match serde_json::from_slice::<BrokerRequest>(&raw) {
                        Ok(mut req) => {
                            if let Err(reason) = req.validate() {
                                tracing::warn!(
                                    "driver-broker: rejected {} from pid={}: {reason}",
                                    req.verb_name(),
                                    caller.pid
                                );
                                BrokerResponse::rejected(&reason)
                            } else {
                                let console = active_console_session();
                                let fallback_sid = crate::pipe::current_user_sid().ok();
                                let auth_res = match self.allowed_sid_path.as_deref() {
                                    Some(p) => {
                                        let sid_res = if self.require_console_session {
                                            load_allowed_user_sid_trusted(p)
                                        } else {
                                            load_allowed_user_sid(p)
                                        };
                                        match sid_res {
                                            Ok(Some(sid)) => authorize_command_with_policy(
                                                &caller,
                                                &req,
                                                self.require_console_session,
                                                console,
                                                AllowedSidPolicy::PinnedSid(&sid),
                                            ),
                                            Ok(None) if cfg!(test) && !self.require_console_session => {
                                                match fallback_sid.as_deref() {
                                                    Some(sid) => authorize_command_with_policy(
                                                        &caller,
                                                        &req,
                                                        false,
                                                        console,
                                                        AllowedSidPolicy::ConsoleFallbackSid(sid),
                                                    ),
                                                    None => authorize_command_with_policy(
                                                        &caller,
                                                        &req,
                                                        false,
                                                        console,
                                                        AllowedSidPolicy::MissingRequiredSid(
                                                            "no fallback console SID available",
                                                        ),
                                                    ),
                                                }
                                            }
                                            Ok(None) => authorize_command_with_policy(
                                                &caller,
                                                &req,
                                                self.require_console_session,
                                                console,
                                                AllowedSidPolicy::MissingRequiredSid(
                                                    "broker_allowed_sid.txt is missing; run Install-AutoStart.ps1 as Administrator",
                                                ),
                                            ),
                                            Err(e) => authorize_command_with_policy(
                                                &caller,
                                                &req,
                                                self.require_console_session,
                                                console,
                                                AllowedSidPolicy::MissingRequiredSid(&format!(
                                                    "cannot read broker_allowed_sid.txt: {e}"
                                                )),
                                            ),
                                        }
                                    }
                                    None => match fallback_sid.as_deref() {
                                        Some(sid) => authorize_command_with_policy(
                                            &caller,
                                            &req,
                                            self.require_console_session,
                                            console,
                                            AllowedSidPolicy::ConsoleFallbackSid(sid),
                                        ),
                                        None => authorize_command_with_policy(
                                            &caller,
                                            &req,
                                            self.require_console_session,
                                            console,
                                            AllowedSidPolicy::MissingRequiredSid("no fallback console SID available"),
                                        ),
                                    },
                                };
                                if let Err(e) = auth_res {
                                    let reason = e.to_string();
                                    tracing::warn!(
                                        "driver-broker: denied {} from pid={}: {reason}",
                                        req.verb_name(),
                                        caller.pid
                                    );
                                    if e.kind() == io::ErrorKind::InvalidInput {
                                        BrokerResponse::rejected(&reason)
                                    } else {
                                        BrokerResponse::permission_denied(&reason)
                                    }
                                } else {
                                    req.clamp_for_caller(&caller);
                                    let image_name = caller
                                        .image
                                        .as_deref()
                                        .and_then(|p| p.file_name())
                                        .and_then(|n| n.to_str())
                                        .unwrap_or("<unknown>");
                                    tracing::info!(
                                        "driver-broker: authorized {} from pid={} session={} integrity=0x{:x} image={image_name}",
                                        req.verb_name(),
                                        caller.pid,
                                        caller.session_id,
                                        caller.integrity
                                    );
                                    handler(&caller, req)
                                }
                            }
                        }
                        Err(e) => {
                            let reason = format!("malformed or disallowed broker request: {e}");
                            tracing::warn!("driver-broker: pid={} {reason}", caller.pid);
                            BrokerResponse::rejected(&reason)
                        }
                    },
                    Err(e) => {
                        let reason = format!("cannot verify pipe caller identity: {e}");
                        tracing::warn!("driver-broker: {reason}");
                        BrokerResponse::rejected(&reason)
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                // Clean probe / stop-poke with zero bytes.
                // SAFETY: valid connected server pipe handle.
                let _ = unsafe { DisconnectNamedPipe(self.pipe.0) };
                return Ok(true);
            }
            Err(e) => {
                let reason = format!("invalid broker frame: {e}");
                tracing::warn!("driver-broker: {reason}");
                BrokerResponse::rejected(&reason)
            }
        };

        if let Ok(encoded) = serde_json::to_vec(&response) {
            let _ = write_frame(self.pipe.0, &encoded);
        }
        // SAFETY: valid connected server pipe handle.
        let _ = unsafe { DisconnectNamedPipe(self.pipe.0) };
        Ok(true)
    }

    /// Runs the broker loop until `stop_flag` becomes `true`.
    pub fn serve_loop<F>(&self, stop_flag: &Arc<AtomicBool>, mut handler: F) -> io::Result<()>
    where
        F: FnMut(&ClientIdentity, BrokerRequest) -> BrokerResponse,
    {
        while !stop_flag.load(Ordering::Acquire) {
            if !self.serve_one(stop_flag, &mut handler)? {
                break;
            }
        }
        Ok(())
    }
}

/// Synchronous client used by Medium-Integrity `bluecaster-core.exe` to issue
/// validated 5-verb RPCs to `BlueCasterDriverBroker`.
pub struct BrokerClient;

impl BrokerClient {
    /// Checks whether the canonical `BlueCasterDriverBroker` pipe is live and
    /// owned by `SYSTEM` or `Administrators`.
    pub fn is_service_available() -> bool {
        Self::open_pipe(BROKER_PIPE_NAME, true, 150).is_ok()
    }

    /// Calls the canonical `BlueCasterDriverBroker` service, verifying that the
    /// pipe owner SID is `NT AUTHORITY\SYSTEM` (`S-1-5-18`) or
    /// `BUILTIN\Administrators` (`S-1-5-32-544`) to defeat local pipe squatting.
    pub fn call_service(request: &BrokerRequest) -> io::Result<BrokerResponse> {
        Self::call_pipe(BROKER_PIPE_NAME, request, true)
    }

    /// Calls a specific broker pipe (used by unit tests with `verify_privileged_owner = false`).
    pub fn call_pipe(
        pipe_name: &str,
        request: &BrokerRequest,
        verify_privileged_owner: bool,
    ) -> io::Result<BrokerResponse> {
        request.validate().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let pipe = Self::open_pipe(pipe_name, verify_privileged_owner, 3_000)?;
        let encoded = serde_json::to_vec(request).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        write_frame(pipe.0, &encoded)?;
        let reply_bytes = read_frame(pipe.0)?;
        serde_json::from_slice(&reply_bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    fn open_pipe(pipe_name: &str, verify_privileged_owner: bool, wait_ms: u32) -> io::Result<OwnedPipe> {
        let wide = wide_str(pipe_name);
        // SAFETY: `wide` is a NUL-terminated local pipe name.
        let _ = unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), wait_ms) };
        // SAFETY: `wide` is a NUL-terminated local pipe name; requests only
        // client read/write + `SECURITY_IDENTIFICATION` (server may identify
        // our token, never impersonate us for arbitrary system actions).
        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                FILE_GENERIC_READ.0 | FILE_WRITE_DATA.0 | FILE_WRITE_ATTRIBUTES.0,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                None,
            )
        }
        .map_err(|e| io::Error::from_raw_os_error(e.code().0 & 0xFFFF))?;
        let owned = OwnedPipe(handle);
        if verify_privileged_owner {
            let srv = server_process(owned.as_borrowed())?;
            let owner = srv.owner_sid.as_deref().unwrap_or("");
            if owner != SYSTEM_SID && owner != ADMINISTRATORS_SID {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing untrusted broker pipe owner SID '{owner}' (expected SYSTEM or Administrators)"),
                ));
            }
        }
        Ok(owned)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device_health::DevNodeStatus;
    use crate::driver::DriverInfo;
    use crate::usb_adapters::UsbClass;

    #[test]
    fn broker_request_validation_enforces_strict_five_verb_allowlist() {
        // Valid 5 verbs pass validation.
        let assign = BrokerRequest::AssignWinUsb {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            allow_untested: false,
            allow_experimental: false,
            force_unsupported: false,
            skip_recovery_check: false,
        };
        assert!(assign.validate().is_ok());

        let restore = BrokerRequest::RestoreNative {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            remove_packages: vec!["oem42.inf".into()],
        };
        assert!(restore.validate().is_ok());

        let recover = BrokerRequest::RecoverDirtyJournal { dry_run: true };
        assert!(recover.validate().is_ok());

        let guard_bt = BrokerRequest::GuardBtAudioProfiles { mac: "AA:BB:CC:DD:EE:FF".into(), disable: true };
        assert!(guard_bt.validate().is_ok());
        let guard_bt_hex = BrokerRequest::GuardBtAudioProfiles { mac: "AABBCCDDEEFF".into(), disable: false };
        assert!(guard_bt_hex.validate().is_ok());
        assert!(BrokerRequest::GuardBtAudioProfiles { mac: "BTHENUM\\*".into(), disable: true }.validate().is_err());

        let va_hide =
            BrokerRequest::ManageVirtualAudioEndpoint { action: VirtualAudioAction::HideInferiorCableInput {} };
        assert!(va_hide.validate().is_ok());
        let va_act = BrokerRequest::ManageVirtualAudioEndpoint {
            action: VirtualAudioAction::ActivateCable16ch { headphone_name: Some("Test Headphone A".into()) },
        };
        assert!(va_act.validate().is_ok());
        let va_deact =
            BrokerRequest::ManageVirtualAudioEndpoint { action: VirtualAudioAction::DeactivateCable16chForIdle {} };
        assert!(va_deact.validate().is_ok());
        // Control chars, path separators, or oversized names in ActivateCable16ch must be rejected.
        for bad_name in [r"..\evil", "bad\nname", "", &"A".repeat(81)] {
            let req = BrokerRequest::ManageVirtualAudioEndpoint {
                action: VirtualAudioAction::ActivateCable16ch { headphone_name: Some(bad_name.into()) },
            };
            assert!(req.validate().is_err(), "expected rejection for headphone_name={bad_name:?}");
        }
        // Arbitrary client-supplied endpoint IDs must be rejected by serde deny_unknown_fields.
        let smuggled_ep = br#"{"verb":"manage_virtual_audio_endpoint","action":{"action":"deactivate_cable16ch_for_idle","endpoint_id":"{speakers}"}}"#;
        assert!(serde_json::from_slice::<BrokerRequest>(smuggled_ep).is_err());

        // Non-USB / traversal / malformed instance IDs are rejected.
        for bad_id in
            [r"PCI\VEN_8086&DEV_2723\1", r"ACPI\PNP0A08\0", r"ROOT\SYSTEM\0000", r"USB\VID_8087&PID_0029\..\evil", ""]
        {
            let req = BrokerRequest::AssignWinUsb {
                instance_id: bad_id.into(),
                allow_untested: false,
                allow_experimental: false,
                force_unsupported: false,
                skip_recovery_check: false,
            };
            assert!(req.validate().is_err(), "expected rejection for {bad_id:?}");
        }

        // Non-OEM package names are rejected.
        let bad_pkg = BrokerRequest::RestoreNative {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            remove_packages: vec![r"..\winusb.inf".into()],
        };
        assert!(bad_pkg.validate().is_err());

        // Unknown verbs and unknown fields are rejected at serde deserialization.
        let unknown_verb = br#"{"verb":"exec_shell","cmd":"whoami"}"#;
        assert!(serde_json::from_slice::<BrokerRequest>(unknown_verb).is_err());

        let extra_field = br#"{"verb":"recover_dirty_journal","dry_run":true,"extra_smuggled":1}"#;
        assert!(serde_json::from_slice::<BrokerRequest>(extra_field).is_err());
    }

    #[test]
    fn rejects_removed_export_keys_verb_json() {
        let legacy_export = br#"{"verb":"export_keys_to_caller_pipe","radio_address":"AA:BB:CC:DD:EE:FF","out_pipe":"\\\\.\\pipe\\BluetoothHiFi-Out-1-1"}"#;
        assert!(serde_json::from_slice::<BrokerRequest>(legacy_export).is_err());
    }

    #[test]
    fn rejects_restore_native_with_keys_pipe() {
        for payload in [
            br#"{"verb":"restore_native","instance_id":"USB\\VID_8087&PID_0029\\TEST01","keys_pipe":"\\\\.\\pipe\\BluetoothHiFi-Keys-1-1"}"#.as_slice(),
            br#"{"verb":"restore_native","instance_id":"USB\\VID_8087&PID_0029\\TEST01","keys_pipe":null}"#.as_slice(),
        ] {
            assert!(
                serde_json::from_slice::<BrokerRequest>(payload).is_err(),
                "expected serde deny_unknown_fields rejection for {}",
                String::from_utf8_lossy(payload)
            );
        }
    }

    #[test]
    fn broker_responses_never_serialize_key_material() {
        let samples = [
            BrokerResponse {
                exit_code: 0,
                result: BrokerResult::Assign {
                    ok: true,
                    already_winusb: false,
                    class_changed: true,
                    reboot_required: false,
                    timed_out: false,
                    state_kind: Some("winusb".into()),
                },
            },
            BrokerResponse {
                exit_code: 0,
                result: BrokerResult::Restore {
                    ok: true,
                    already_restored: false,
                    reboot_required: false,
                    matches_previous: Some(true),
                    state_kind: Some("bluetooth".into()),
                },
            },
            BrokerResponse {
                exit_code: 0,
                result: BrokerResult::RestoreDirty {
                    ok: true,
                    dirty: true,
                    dry_run: false,
                    recovered: true,
                    journal_state: Some("committed".into()),
                    already_restored: false,
                    reboot_required: false,
                    matches_previous: Some(true),
                    state_kind: Some("bluetooth".into()),
                },
            },
            BrokerResponse {
                exit_code: 0,
                result: BrokerResult::GuardBtAudioProfiles { ok: true, disabled: true, profiles_changed: 4 },
            },
            BrokerResponse {
                exit_code: 0,
                result: BrokerResult::VirtualAudio { ok: true, action: "activate_cable_16ch".into() },
            },
            BrokerResponse::rejected("invalid request"),
            BrokerResponse::permission_denied("denied"),
        ];
        for resp in samples {
            let encoded = serde_json::to_string(&resp).expect("serialize typed BrokerResponse");
            for forbidden in ["replaced_keys", "replaced_le_keys", "link_key", "\"ltk\"", "\"irk\""] {
                assert!(!encoded.contains(forbidden), "BrokerResponse must never serialize {forbidden}: {encoded}");
            }
            let decoded: BrokerResponse = serde_json::from_str(&encoded).expect("round-trip BrokerResponse");
            assert_eq!(decoded, resp);
        }

        for forged in [
            br#"{"exit_code":0,"result":{"command":"restore","ok":true,"already_restored":false,"reboot_required":false,"replaced_keys":[]}}"#.as_slice(),
            br#"{"exit_code":0,"result":{"command":"restore","ok":true,"already_restored":false,"reboot_required":false,"replaced_le_keys":[]}}"#.as_slice(),
            br#"{"exit_code":0,"result":{"command":"restore","ok":true,"already_restored":false,"reboot_required":false,"link_key":"00"}}"#.as_slice(),
            br#"{"exit_code":0,"result":{"command":"restore","ok":true,"already_restored":false,"reboot_required":false,"ltk":"00"}}"#.as_slice(),
            br#"{"exit_code":0,"result":{"command":"restore","ok":true,"already_restored":false,"reboot_required":false,"irk":"00"}}"#.as_slice(),
            br#"{"exit_code":0,"result":{"arbitrary":"value"}}"#.as_slice(),
        ] {
            assert!(
                serde_json::from_slice::<BrokerResponse>(forged).is_err(),
                "expected strict BrokerResponse deserialization rejection for {}",
                String::from_utf8_lossy(forged)
            );
        }
    }

    #[test]
    fn rejects_client_supplied_paths_and_previous_fields() {
        for payload in [
            br#"{"verb":"assign_win_usb","instance_id":"USB\\VID_8087&PID_0029\\TEST01","journal_path":"C:\\evil\\j.json"}"#.as_slice(),
            br#"{"verb":"assign_win_usb","instance_id":"USB\\VID_8087&PID_0029\\TEST01","pin_path":"C:\\evil\\pin.json"}"#.as_slice(),
            br#"{"verb":"restore_native","instance_id":"USB\\VID_8087&PID_0029\\TEST01","previous":"@C:\\evil\\prev.json"}"#.as_slice(),
            br#"{"verb":"restore_native","instance_id":"USB\\VID_8087&PID_0029\\TEST01","journal_path":"C:\\evil\\j.json"}"#.as_slice(),
            br#"{"verb":"restore_native","instance_id":"USB\\VID_8087&PID_0029\\TEST01","pin_path":"C:\\evil\\pin.json"}"#.as_slice(),
            br#"{"verb":"recover_dirty_journal","journal_path":"C:\\evil\\j.json","dry_run":true}"#.as_slice(),
        ] {
            assert!(
                serde_json::from_slice::<BrokerRequest>(payload).is_err(),
                "expected serde deny_unknown_fields rejection for {}",
                String::from_utf8_lossy(payload)
            );
        }
    }

    #[test]
    fn per_command_authorization_enforces_integrity_session_and_sid_across_all_verbs() {
        let mk = |integrity: u32, session_id: u32, elevated: bool, sid: &str| ClientIdentity {
            pid: 4242,
            session_id,
            user_sid: sid.into(),
            elevated,
            integrity,
            image: None,
        };
        let pinned = AllowedSidPolicy::PinnedSid("S-1-5-21-1-2-3-1001");
        let assign_clean = BrokerRequest::AssignWinUsb {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            allow_untested: false,
            allow_experimental: false,
            force_unsupported: false,
            skip_recovery_check: false,
        };

        // Low integrity (0x1000) is always rejected.
        assert_eq!(
            authorize_command_with_policy(
                &mk(0x1000, 1, false, "S-1-5-21-1-2-3-1001"),
                &assign_clean,
                true,
                Some(1),
                pinned
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        // Unprivileged Session 0 is rejected in console-required mode.
        assert_eq!(
            authorize_command_with_policy(
                &mk(INTEGRITY_MEDIUM, 0, false, "S-1-5-21-1-2-3-1001"),
                &assign_clean,
                true,
                Some(1),
                pinned
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        // Unprivileged non-console session (e.g. session 2 while console is 1) is rejected.
        assert_eq!(
            authorize_command_with_policy(
                &mk(INTEGRITY_MEDIUM, 2, false, "S-1-5-21-1-2-3-1001"),
                &assign_clean,
                true,
                Some(1),
                pinned
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        // Missing SID file in production fails closed.
        assert_eq!(
            authorize_command_with_policy(
                &mk(INTEGRITY_MEDIUM, 1, false, "S-1-5-21-1-2-3-1001"),
                &assign_clean,
                true,
                Some(1),
                AllowedSidPolicy::MissingRequiredSid("missing"),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::PermissionDenied
        );
        // Matching Medium-Integrity interactive console user is authorized for all 5 verbs without bypass flags.
        let matching_medium = mk(INTEGRITY_MEDIUM, 1, false, "S-1-5-21-1-2-3-1001");
        for req in [
            assign_clean.clone(),
            BrokerRequest::RestoreNative {
                instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
                remove_packages: Vec::new(),
            },
            BrokerRequest::RecoverDirtyJournal { dry_run: true },
            BrokerRequest::GuardBtAudioProfiles { mac: "AA:BB:CC:DD:EE:FF".into(), disable: true },
            BrokerRequest::ManageVirtualAudioEndpoint { action: VirtualAudioAction::DeactivateCable16chForIdle {} },
        ] {
            assert!(authorize_command_with_policy(&matching_medium, &req, true, Some(1), pinned).is_ok());
        }
        // SYSTEM is authorized regardless of session.
        assert!(
            authorize_command_with_policy(&mk(0x4000, 0, true, SYSTEM_SID), &assign_clean, true, Some(1), pinned)
                .is_ok()
        );

        // Medium-Integrity caller requesting ANY bypass flag is denied AND clamped.
        let mut req_bypass = BrokerRequest::AssignWinUsb {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            allow_untested: true,
            allow_experimental: true,
            force_unsupported: true,
            skip_recovery_check: true,
        };
        assert_eq!(
            authorize_command_with_policy(&matching_medium, &req_bypass, true, Some(1), pinned).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        req_bypass.clamp_for_caller(&matching_medium);
        match req_bypass {
            BrokerRequest::AssignWinUsb {
                allow_untested,
                allow_experimental,
                force_unsupported,
                skip_recovery_check,
                ..
            } => {
                assert!(!allow_untested);
                assert!(!allow_experimental);
                assert!(!force_unsupported);
                assert!(!skip_recovery_check);
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn rejects_mismatched_caller_sid_against_broker_allowed_sid_file() {
        let dir = std::env::temp_dir().join(format!("bluecaster-sid-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sid_file = dir.join("broker_allowed_sid.txt");
        let foreign_sid = "S-1-5-21-999-888-777-1001";
        crate::fs::write_atomic_str(&sid_file, &format!("{foreign_sid}\n")).expect("write SID file");
        assert_eq!(load_allowed_user_sid(&sid_file).unwrap().as_deref(), Some(foreign_sid));

        let caller_sid = crate::pipe::current_user_sid().unwrap();
        assert_ne!(caller_sid, foreign_sid);
        let caller = ClientIdentity {
            pid: std::process::id(),
            session_id: 1,
            user_sid: caller_sid,
            elevated: false,
            integrity: INTEGRITY_MEDIUM,
            image: None,
        };
        let pinned_from_disk = load_allowed_user_sid(&sid_file).unwrap().unwrap();
        for req in [
            BrokerRequest::AssignWinUsb {
                instance_id: r"USB\VID_8087&PID_0029\TEST01".into(),
                allow_untested: false,
                allow_experimental: false,
                force_unsupported: false,
                skip_recovery_check: false,
            },
            BrokerRequest::RestoreNative {
                instance_id: r"USB\VID_8087&PID_0029\TEST01".into(),
                remove_packages: Vec::new(),
            },
            BrokerRequest::RecoverDirtyJournal { dry_run: true },
            BrokerRequest::GuardBtAudioProfiles { mac: "AA:BB:CC:DD:EE:FF".into(), disable: true },
            BrokerRequest::ManageVirtualAudioEndpoint { action: VirtualAudioAction::HideInferiorCableInput {} },
        ] {
            let err = authorize_command_with_policy(
                &caller,
                &req,
                true,
                Some(1),
                AllowedSidPolicy::PinnedSid(&pinned_from_disk),
            )
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }

        // Live named-pipe BrokerServer bound to mismatched SID file must reject with PermissionDenied (exit 3).
        let pipe_name = format!(r"\\.\pipe\BlueCaster-TestBrokerSidMismatch-{}", std::process::id());
        let server = BrokerServer::bind_with_allowed_sid_path(&pipe_name, false, Some(sid_file.clone()))
            .expect("bind SID-pinned test broker");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            let _ = server.serve_loop(&stop_srv, |_c, _r| BrokerResponse {
                exit_code: 0,
                result: BrokerResult::RestoreDirty {
                    ok: true,
                    dirty: false,
                    dry_run: true,
                    recovered: false,
                    journal_state: None,
                    already_restored: false,
                    reboot_required: false,
                    matches_previous: None,
                    state_kind: None,
                },
            });
        });

        let resp = BrokerClient::call_pipe(&pipe_name, &BrokerRequest::RecoverDirtyJournal { dry_run: true }, false)
            .expect("call SID-pinned pipe");
        assert_eq!(resp.exit_code, 3);
        match resp.result {
            BrokerResult::Error { error, .. } => assert_eq!(error.kind, "permission_denied"),
            other => panic!("expected BrokerResult::Error, got {other:?}"),
        }

        BrokerServer::signal_stop(&pipe_name, &stop);
        handle.join().expect("broker thread join");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn mk_usb_device(
        instance_id: &str,
        (vid, pid): (u16, u16),
        usb_class: Option<UsbClass>,
        class_guid: &str,
        service: &str,
        driver_kind: DriverKind,
        compat: &[&str],
    ) -> UsbDevice {
        UsbDevice {
            instance_id: instance_id.into(),
            device_path: format!(r"\\?\usb#test#{pid:04x}"),
            vid,
            pid,
            name: "Test USB Device".into(),
            bus_reported_name: None,
            manufacturer: "Test".into(),
            hardware_ids: Vec::new(),
            compatible_ids: compat.iter().map(|s| (*s).into()).collect(),
            usb_class,
            function_classes: Vec::new(),
            driver: DriverInfo { service: service.into(), class_guid: class_guid.into(), ..DriverInfo::default() },
            driver_kind,
            problem_code: None,
            probe: None,
            status: DevNodeStatus { present: true, started: true, ..DevNodeStatus::default() },
            functions: Vec::new(),
        }
    }

    #[test]
    fn medium_integrity_pnp_and_policy_rejects_non_bt_and_unverified_controllers() {
        let medium_caller = ClientIdentity {
            pid: 1001,
            session_id: 1,
            user_sid: "S-1-5-21-1-2-3-1001".into(),
            elevated: false,
            integrity: INTEGRITY_MEDIUM,
            image: None,
        };
        let requested_bypass =
            TakeoverPolicy { allow_untested: true, allow_experimental: true, force_unsupported: true };

        let non_bt_hid = mk_usb_device(
            r"USB\VID_046D&PID_C52B\HIDTEST01",
            (0x046D, 0xC52B),
            Some(UsbClass { class: 0x03, subclass: 0x01, protocol: 0x02 }),
            "{745A17A0-74D3-11D0-B6FE-00A0C90F57DA}",
            "HidUsb",
            DriverKind::Other,
            &[r"USB\Class_03&SubClass_01&Prot_02"],
        );
        let unknown_winusb = mk_usb_device(
            r"USB\VID_1234&PID_5678\UNKNOWNWINUSB",
            (0x1234, 0x5678),
            Some(UsbClass { class: 0xFF, subclass: 0x00, protocol: 0x00 }),
            USB_DEVICE_CLASS_GUID,
            "WINUSB",
            DriverKind::WinUsb,
            &[r"USB\Class_FF&SubClass_00&Prot_00"],
        );
        let untested_realtek = mk_usb_device(
            r"USB\VID_0BDA&PID_8771\UNTESTED01",
            (0x0BDA, 0x8771),
            Some(UsbClass::BLUETOOTH),
            BLUETOOTH_CLASS_GUID,
            "BTHUSB",
            DriverKind::Bluetooth,
            &[r"USB\Class_E0&SubClass_01&Prot_01"],
        );
        let tested_ax200 = mk_usb_device(
            r"USB\VID_8087&PID_0029\AX200TEST01",
            (0x8087, 0x0029),
            Some(UsbClass::BLUETOOTH),
            BLUETOOTH_CLASS_GUID,
            "BTHUSB",
            DriverKind::Bluetooth,
            &[r"USB\Class_E0&SubClass_01&Prot_01"],
        );
        let devices = vec![non_bt_hid.clone(), unknown_winusb.clone(), untested_realtek.clone(), tested_ax200.clone()];

        // 1. Non-Bluetooth USB HID device must be rejected even if requested_policy has all bypasses on.
        assert!(
            verify_broker_pnp_target(&non_bt_hid.instance_id, &devices, &medium_caller, requested_bypass, true, None)
                .is_err()
        );
        // 2. Unknown vendor WinUSB device must be rejected.
        assert!(
            verify_broker_pnp_target(
                &unknown_winusb.instance_id,
                &devices,
                &medium_caller,
                requested_bypass,
                true,
                None
            )
            .is_err()
        );
        // 3. Hardware-untested UpstreamDriverPath controller must be rejected for Medium-Integrity even with bypass flags.
        assert!(
            verify_broker_pnp_target(
                &untested_realtek.instance_id,
                &devices,
                &medium_caller,
                requested_bypass,
                true,
                None
            )
            .is_err()
        );
        // 4. Absent instance_id must be rejected on assign.
        assert!(
            verify_broker_pnp_target(
                r"USB\VID_8087&PID_0029\MISSING01",
                &devices,
                &medium_caller,
                requested_bypass,
                true,
                None
            )
            .is_err()
        );
        // 5. Maintainer hardware-tested Intel AX200 passes cleanly.
        assert!(
            verify_broker_pnp_target(&tested_ax200.instance_id, &devices, &medium_caller, requested_bypass, true, None)
                .is_ok()
        );
    }

    #[test]
    fn broker_named_pipe_roundtrip_verifies_caller_identity_and_rejects_malformed_requests() {
        let pipe_name = format!(r"\\.\pipe\BlueCaster-TestBroker-{}", std::process::id());
        let server = BrokerServer::bind(&pipe_name, false).expect("bind test broker pipe");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);

        let handle = std::thread::spawn(move || {
            server
                .serve_loop(&stop_srv, |caller, req| {
                    assert_eq!(caller.pid, std::process::id());
                    assert!(caller.integrity >= INTEGRITY_MEDIUM);
                    match req {
                        BrokerRequest::RecoverDirtyJournal { dry_run } => BrokerResponse {
                            exit_code: 0,
                            result: BrokerResult::RestoreDirty {
                                ok: true,
                                dirty: false,
                                dry_run,
                                recovered: false,
                                journal_state: None,
                                already_restored: false,
                                reboot_required: false,
                                matches_previous: None,
                                state_kind: None,
                            },
                        },
                        _ => BrokerResponse::rejected("unexpected verb in test"),
                    }
                })
                .expect("serve loop");
        });

        // 1. Valid typed RPC round-trip.
        let resp = BrokerClient::call_pipe(&pipe_name, &BrokerRequest::RecoverDirtyJournal { dry_run: true }, false)
            .expect("valid RPC round-trip");
        assert_eq!(resp.exit_code, 0);
        match resp.result {
            BrokerResult::RestoreDirty { ok, dirty, dry_run, .. } => {
                assert!(ok);
                assert!(!dirty);
                assert!(dry_run);
            }
            other => panic!("expected BrokerResult::RestoreDirty, got {other:?}"),
        }

        // 2. Raw unknown verb sent directly over the pipe must be rejected with exit_code 2.
        let raw_client = BrokerClient::open_pipe(&pipe_name, false, 2_000).expect("raw client open");
        write_frame(raw_client.0, br#"{"verb":"run_arbitrary_exe","path":"cmd.exe"}"#).expect("write raw frame");
        let reply: BrokerResponse = serde_json::from_slice(&read_frame(raw_client.0).expect("read reply")).unwrap();
        assert_eq!(reply.exit_code, 2);
        match reply.result {
            BrokerResult::Error { error, .. } => assert_eq!(error.kind, "broker_rejected"),
            other => panic!("expected BrokerResult::Error, got {other:?}"),
        }
        drop(raw_client);

        // 3. Clean server shutdown via stop signal.
        BrokerServer::signal_stop(&pipe_name, &stop);
        handle.join().expect("broker thread join");
    }

    #[test]
    fn load_allowed_user_sid_trusted_rejects_untrusted_owner() {
        let dir = std::env::temp_dir().join(format!("bluecaster-sid-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sid_file = dir.join("broker_allowed_sid.txt");
        let caller_sid = crate::pipe::current_user_sid().unwrap();
        crate::fs::write_atomic_str(&sid_file, &format!("{caller_sid}\n")).expect("write SID file");

        let owner = crate::fs::file_owner_sid_no_reparse(&sid_file).unwrap();
        if !crate::fs::is_trusted_owner_sid(&owner) {
            let err = load_allowed_user_sid_trusted(&sid_file).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        } else {
            assert_eq!(load_allowed_user_sid_trusted(&sid_file).unwrap().as_deref(), Some(caller_sid.as_str()));
            if !crate::fs::is_trusted_owner_sid(&caller_sid) {
                let st = std::process::Command::new("icacls")
                    .arg(&sid_file)
                    .args(["/setowner", &format!("*{caller_sid}")])
                    .status()
                    .unwrap();
                assert!(st.success(), "icacls /setowner failed");
                let err = load_allowed_user_sid_trusted(&sid_file).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
