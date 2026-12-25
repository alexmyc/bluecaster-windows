//! Minimal privileged driver broker IPC (Medium-Integrity privilege separation).
//!
//! Decouples untrusted over-the-air protocol parsing and audio DSP
//! (`bluecaster-core.exe` running at **Medium Integrity / Standard User**) from
//! privileged PnP driver switching (`DiInstallDevice`) and `BTHPORT` key export
//! (`bluecaster-driver.exe broker-service` running as `NT AUTHORITY\LocalSystem`).
//!
//! ## Security Properties
//! 1. **Strict 6-Verb Typed Allowlist (`#[serde(deny_unknown_fields)]`):**
//!    Only `AssignWinUsb`, `RestoreNative`, `RecoverDirtyJournal`,
//!    `ExportKeysToCallerPipe`, `GuardBtAudioProfiles`, and
//!    `ManageVirtualAudioEndpoint` exist in the wire schema. Arbitrary
//!    commands, executable paths, shell invocations, arbitrary audio endpoint
//!    IDs, or non-USB PnP targets are rejected before touching SetupAPI or
//!    Windows Core Audio.
//! 2. **Kernel-Verified Caller Identity (`GetNamedPipeClientProcessId` +
//!    `ImpersonateNamedPipeClient` + `OpenThreadToken`):** Rejects Low-Integrity
//!    / AppContainer sandboxes and unprivileged Session-0 callers.
//! 3. **Anti-Pipe-Squatting:** The server creates the first instance with
//!    `FILE_FLAG_FIRST_PIPE_INSTANCE | PIPE_REJECT_REMOTE_CLIENTS` and a
//!    protected SDDL DACL granting Interactive Users read/write only (omitting
//!    `FILE_APPEND_DATA` so unprivileged users cannot spawn rogue instances).
//!    Clients in production verify via `GetSecurityInfo` that the pipe owner SID
//!    is `NT AUTHORITY\SYSTEM` (`S-1-5-18`) or `BUILTIN\Administrators`
//!    (`S-1-5-32-544`).
//! 4. **Zero-Plaintext Secret Isolation:** `ExportKeysToCallerPipe` never returns
//!    link keys inside the broker JSON response or on disk; it streams keys
//!    strictly to the caller's one-shot SDDL-restricted memory-only named pipe
//!    (`win_sys::secret_pipe`).

use std::io;
use std::os::windows::io::{BorrowedHandle, RawHandle};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;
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

use crate::driver_journal::validate_usb_bluetooth_instance_id;
use crate::pipe_peer::{
    ADMINISTRATORS_SID, ClientIdentity, INTEGRITY_HIGH, INTEGRITY_MEDIUM, SYSTEM_SID, active_console_session,
    client_identity, server_process,
};
use crate::secret_pipe::is_valid_pipe_name;

/// Windows SCM service name for the minimal privileged PnP driver broker.
pub const BROKER_SERVICE_NAME: &str = "BlueCasterDriverBroker";
/// Display name shown in `services.msc`.
pub const BROKER_SERVICE_DISPLAY: &str = "BlueCaster Privileged Driver Broker";
/// Service description shown in `services.msc`.
pub const BROKER_SERVICE_DESCRIPTION: &str = "Minimal LocalSystem PnP & virtual-audio broker allowing Medium-Integrity BlueCaster to switch/restore USB Bluetooth drivers, guard BTHENUM audio profiles, and manage the VB-CABLE virtual endpoint via a strict 6-verb allowlist.";

/// Canonical local-only named pipe served by `BlueCasterDriverBroker`.
pub const BROKER_PIPE_NAME: &str = r"\\.\pipe\BlueCaster-DriverBroker-v1";

/// Strict upper bound on any single RPC request or response frame (256 KiB).
pub const MAX_BROKER_FRAME_BYTES: usize = 256 * 1024;

/// Pipe kernel buffer size (64 KiB).
const BROKER_PIPE_BUF_BYTES: u32 = 64 * 1024;

/// Interactive-user client access mask: read + write data + write attributes,
/// intentionally omitting `FILE_APPEND_DATA` (which would allow creating new
/// pipe instances). Matches `win_sys::pipe_peer::CLIENT_ACCESS`.
const CLIENT_ACCESS: u32 = 0x0012_019B;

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
    /// Dynamically rename (`<headphone_name> (Bluetooth Hi-Fi)`), unhide,
    /// enforce 2-ch 24-bit 48000 Hz stereo, Exclusive Mode + Priority,
    /// `Disable_SysFx = 1`, and VB-CABLE 48000 Hz / 2048-sample latency
    /// strictly on the hardware-verified `VBAudioVACWDM` 16ch endpoint.
    ActivateCable16ch {
        #[serde(default)]
        headphone_name: Option<String>,
    },
    /// Reset friendly name back to `Bluetooth Hi-Fi Headphones`, hide
    /// `CABLE In 16ch`, and keep inferior `CABLE Input` hidden.
    DeactivateCable16chForIdle {},
}

/// Strict 6-verb typed RPC allowlist accepted by `BlueCasterDriverBroker`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verb", rename_all = "snake_case", deny_unknown_fields)]
pub enum BrokerRequest {
    /// Switch a validated USB Bluetooth adapter to inbox `winusb.inf` after
    /// persisting a durable 4-state `DriverJournal` snapshot.
    AssignWinUsb {
        instance_id: String,
        #[serde(default)]
        journal_path: Option<String>,
        #[serde(default)]
        pin_path: Option<String>,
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
    /// recorded / pinned native Bluetooth driver (optionally consuming keys
    /// from the caller's one-shot memory-only `--keys-pipe`).
    RestoreNative {
        instance_id: String,
        #[serde(default)]
        previous: Option<String>,
        #[serde(default)]
        keys_pipe: Option<String>,
        #[serde(default)]
        journal_path: Option<String>,
        #[serde(default)]
        pin_path: Option<String>,
        #[serde(default)]
        remove_packages: Vec<String>,
    },
    /// Inspect and recover any dirty (`PREPARED`/`COMMITTED`/`RESTORING`) WAL
    /// driver journal back to native Bluetooth.
    RecoverDirtyJournal {
        #[serde(default)]
        journal_path: Option<String>,
        #[serde(default)]
        dry_run: bool,
    },
    /// Read Windows `BTHPORT\Parameters\Keys\<radio>` in memory and stream the
    /// result strictly over the caller's SDDL-protected memory-only pipe
    /// (`win_sys::secret_pipe`). Never writes plaintext keys to disk or returns
    /// key material inside the broker response envelope.
    ExportKeysToCallerPipe { radio_address: String, out_pipe: String },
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

/// Structured RPC response returned by the driver broker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BrokerResponse {
    /// Matches `bluecaster-driver.exe` exit codes (`0` = OK, `1` = FAILED,
    /// `2` = USAGE/REJECTED, `3` = NOT_ELEVATED, `4` = NO_DEVICE, `5` = UNVERIFIED).
    pub exit_code: u8,
    /// Structured JSON payload matching `bluecaster-driver.exe` output schema.
    pub result: Value,
}

impl BrokerResponse {
    pub fn rejected(reason: &str) -> Self {
        Self {
            exit_code: 2,
            result: serde_json::json!({
                "ok": false,
                "error": { "kind": "broker_rejected", "message": reason },
                "exit_code": 2,
            }),
        }
    }
}

fn validate_optional_path(label: &str, opt: Option<&str>) -> Result<(), String> {
    let Some(p) = opt else { return Ok(()) };
    if p.is_empty() || p.len() > 260 {
        return Err(format!("{label} path length invalid ({})", p.len()));
    }
    if p.contains('\0') || p.contains("..") {
        return Err(format!("{label} contains disallowed path traversal or NUL byte"));
    }
    Ok(())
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
            Self::ExportKeysToCallerPipe { .. } => "export_keys_to_caller_pipe",
            Self::GuardBtAudioProfiles { .. } => "guard_bt_audio_profiles",
            Self::ManageVirtualAudioEndpoint { .. } => "manage_virtual_audio_endpoint",
        }
    }

    /// Strict syntactic & security boundary validation run BEFORE any SetupAPI
    /// or registry call executes.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::AssignWinUsb { instance_id, journal_path, pin_path, .. } => {
                validate_usb_bluetooth_instance_id(instance_id)?;
                validate_optional_path("journal_path", journal_path.as_deref())?;
                validate_optional_path("pin_path", pin_path.as_deref())?;
                Ok(())
            }
            Self::RestoreNative { instance_id, previous, keys_pipe, journal_path, pin_path, remove_packages } => {
                validate_usb_bluetooth_instance_id(instance_id)?;
                if let Some(prev) = previous.as_deref()
                    && (prev.len() > 64 * 1024 || prev.contains('\0'))
                {
                    return Err("previous driver record exceeds limit or contains NUL".into());
                }
                if let Some(pipe) = keys_pipe.as_deref()
                    && !is_valid_pipe_name(pipe)
                {
                    return Err("keys_pipe must target a valid BluetoothHiFi secret pipe".into());
                }
                validate_optional_path("journal_path", journal_path.as_deref())?;
                validate_optional_path("pin_path", pin_path.as_deref())?;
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
            Self::RecoverDirtyJournal { journal_path, .. } => {
                validate_optional_path("journal_path", journal_path.as_deref())?;
                Ok(())
            }
            Self::ExportKeysToCallerPipe { radio_address, out_pipe } => {
                if !is_valid_mac_address(radio_address) {
                    return Err("invalid radio_address MAC format".into());
                }
                if !is_valid_pipe_name(out_pipe) {
                    return Err("out_pipe must target a valid BluetoothHiFi secret pipe".into());
                }
                Ok(())
            }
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
    /// is unprivileged (`integrity < INTEGRITY_HIGH`): strips danger override
    /// flags (`allow_experimental`, `force_unsupported`, `skip_recovery_check`)
    /// so a Medium-Integrity compromise can never force-switch an unsupported
    /// controller or bypass the `SYSTEM` Boot Recovery preflight.
    pub fn clamp_for_caller(&mut self, caller: &ClientIdentity) {
        if caller.integrity < INTEGRITY_HIGH
            && let Self::AssignWinUsb { allow_experimental, force_unsupported, skip_recovery_check, .. } = self
        {
            *allow_experimental = false;
            *force_unsupported = false;
            *skip_recovery_check = false;
        }
    }
}

/// Evaluates whether the kernel-verified pipe client identity is authorized to
/// invoke the privileged driver broker.
///
/// - Always rejects Low-Integrity / AppContainer / Untrusted callers (`integrity < INTEGRITY_MEDIUM`).
/// - Always allows `SYSTEM` and elevated (`High`/`System`) callers.
/// - When `require_console_session` is true (production SCM service), allows
///   Medium-Integrity callers ONLY from an interactive user session (`session_id != 0`)
///   matching the active physical console session (when one is attached).
pub fn authorize_caller(
    caller: &ClientIdentity,
    require_console_session: bool,
    active_console: Option<u32>,
) -> Result<(), String> {
    if caller.integrity < INTEGRITY_MEDIUM {
        return Err(format!(
            "refusing Low/Untrusted integrity caller pid={} integrity=0x{:x}",
            caller.pid, caller.integrity
        ));
    }
    if caller.elevated || caller.integrity >= INTEGRITY_HIGH || caller.user_sid == SYSTEM_SID {
        return Ok(());
    }
    if require_console_session {
        if caller.session_id == 0 {
            return Err(format!("refusing unprivileged Session-0 caller pid={}", caller.pid));
        }
        if let Some(console) = active_console
            && caller.session_id != console
        {
            return Err(format!(
                "refusing non-console session caller pid={} session={} active_console={console}",
                caller.pid, caller.session_id
            ));
        }
    }
    Ok(())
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

fn create_broker_pipe_instance(name: &str, first: bool) -> io::Result<OwnedPipe> {
    let own = crate::pipe::current_user_sid()?;
    // Protected DACL: SYSTEM, Administrators, own user SID get Generic All;
    // Interactive Users get read + write ONLY (no FILE_APPEND_DATA instance creation).
    let sddl = wide_str(&format!("D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{own})(A;;0x{CLIENT_ACCESS:x};;;IU)"));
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
}

impl BrokerServer {
    /// Creates the first exclusive instance of `pipe_name` (fails if another
    /// process already owns the pipe name).
    pub fn bind(pipe_name: &str, require_console_session: bool) -> io::Result<Self> {
        let pipe = create_broker_pipe_instance(pipe_name, true)?;
        Ok(Self { pipe_name: pipe_name.to_string(), pipe, require_console_session })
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
                    Ok(caller) => {
                        let console = active_console_session();
                        if let Err(reason) = authorize_caller(&caller, self.require_console_session, console) {
                            tracing::warn!("driver-broker: {reason}");
                            BrokerResponse::rejected(&reason)
                        } else {
                            match serde_json::from_slice::<BrokerRequest>(&raw) {
                                Ok(mut req) => {
                                    req.clamp_for_caller(&caller);
                                    if let Err(reason) = req.validate() {
                                        tracing::warn!(
                                            "driver-broker: rejected {} from pid={}: {reason}",
                                            req.verb_name(),
                                            caller.pid
                                        );
                                        BrokerResponse::rejected(&reason)
                                    } else {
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
                                Err(e) => {
                                    let reason = format!("malformed or disallowed broker request: {e}");
                                    tracing::warn!("driver-broker: pid={} {reason}", caller.pid);
                                    BrokerResponse::rejected(&reason)
                                }
                            }
                        }
                    }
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
/// validated 4-verb RPCs to `BlueCasterDriverBroker`.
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

    #[test]
    fn broker_request_validation_enforces_strict_four_verb_allowlist() {
        // Valid 4 verbs pass validation.
        let assign = BrokerRequest::AssignWinUsb {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            journal_path: None,
            pin_path: None,
            allow_untested: false,
            allow_experimental: false,
            force_unsupported: false,
            skip_recovery_check: false,
        };
        assert!(assign.validate().is_ok());

        let restore = BrokerRequest::RestoreNative {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            previous: None,
            keys_pipe: Some(r"\\.\pipe\BluetoothHiFi-Keys-1234-abcdef0123456789".into()),
            journal_path: None,
            pin_path: None,
            remove_packages: vec!["oem42.inf".into()],
        };
        assert!(restore.validate().is_ok());

        let recover = BrokerRequest::RecoverDirtyJournal { journal_path: None, dry_run: true };
        assert!(recover.validate().is_ok());

        let export = BrokerRequest::ExportKeysToCallerPipe {
            radio_address: "AA:BB:CC:DD:EE:FF".into(),
            out_pipe: r"\\.\pipe\BluetoothHiFi-Out-1234-abcdef0123456789".into(),
        };
        assert!(export.validate().is_ok());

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
        // Control chars, path separators, or oversized names in ActivateCable16ch must be rejected
        for bad_name in [r"..\evil", "bad\nname", "", &"A".repeat(81)] {
            let req = BrokerRequest::ManageVirtualAudioEndpoint {
                action: VirtualAudioAction::ActivateCable16ch { headphone_name: Some(bad_name.into()) },
            };
            assert!(req.validate().is_err(), "expected rejection for headphone_name={bad_name:?}");
        }
        // Arbitrary client-supplied endpoint IDs must be rejected by serde deny_unknown_fields
        let smuggled_ep = br#"{"verb":"manage_virtual_audio_endpoint","action":{"action":"deactivate_cable16ch_for_idle","endpoint_id":"{speakers}"}}"#;
        assert!(serde_json::from_slice::<BrokerRequest>(smuggled_ep).is_err());

        // Non-USB / traversal / malformed instance IDs are rejected.
        for bad_id in
            [r"PCI\VEN_8086&DEV_2723\1", r"ACPI\PNP0A08\0", r"ROOT\SYSTEM\0000", r"USB\VID_8087&PID_0029\..\evil", ""]
        {
            let req = BrokerRequest::AssignWinUsb {
                instance_id: bad_id.into(),
                journal_path: None,
                pin_path: None,
                allow_untested: false,
                allow_experimental: false,
                force_unsupported: false,
                skip_recovery_check: false,
            };
            assert!(req.validate().is_err(), "expected rejection for {bad_id:?}");
        }

        // Arbitrary file path or non-BluetoothHiFi pipe in ExportKeysToCallerPipe is rejected.
        let bad_export = BrokerRequest::ExportKeysToCallerPipe {
            radio_address: "AA:BB:CC:DD:EE:FF".into(),
            out_pipe: r"C:\Users\Public\stolen_keys.json".into(),
        };
        assert!(bad_export.validate().is_err());

        // Non-OEM package names are rejected.
        let bad_pkg = BrokerRequest::RestoreNative {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            previous: None,
            keys_pipe: None,
            journal_path: None,
            pin_path: None,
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
    fn broker_caller_authorization_rejects_low_integrity_and_unprivileged_session0() {
        let mk = |integrity: u32, session_id: u32, elevated: bool, sid: &str| ClientIdentity {
            pid: 4242,
            session_id,
            user_sid: sid.into(),
            elevated,
            integrity,
            image: None,
        };

        // Low integrity (0x1000) is always rejected.
        assert!(authorize_caller(&mk(0x1000, 1, false, "S-1-5-21-1-2-3-1001"), true, Some(1)).is_err());
        // Unprivileged Session 0 is rejected in console-required mode.
        assert!(authorize_caller(&mk(INTEGRITY_MEDIUM, 0, false, "S-1-5-21-1-2-3-1001"), true, Some(1)).is_err());
        // Unprivileged non-console session (e.g. session 2 while console is 1) is rejected.
        assert!(authorize_caller(&mk(INTEGRITY_MEDIUM, 2, false, "S-1-5-21-1-2-3-1001"), true, Some(1)).is_err());
        // Medium-Integrity interactive console user is allowed!
        assert!(authorize_caller(&mk(INTEGRITY_MEDIUM, 1, false, "S-1-5-21-1-2-3-1001"), true, Some(1)).is_ok());
        // High-Integrity Admin or SYSTEM is allowed regardless of session.
        assert!(authorize_caller(&mk(INTEGRITY_HIGH, 2, true, "S-1-5-21-1-2-3-500"), true, Some(1)).is_ok());
        assert!(authorize_caller(&mk(0x4000, 0, true, SYSTEM_SID), true, Some(1)).is_ok());

        // Medium-Integrity danger flag clamp strips force/skip/experimental overrides.
        let mut req = BrokerRequest::AssignWinUsb {
            instance_id: r"USB\VID_8087&PID_0029\TEST_INSTANCE_01".into(),
            journal_path: None,
            pin_path: None,
            allow_untested: true,
            allow_experimental: true,
            force_unsupported: true,
            skip_recovery_check: true,
        };
        req.clamp_for_caller(&mk(INTEGRITY_MEDIUM, 1, false, "S-1-5-21-1-2-3-1001"));
        match req {
            BrokerRequest::AssignWinUsb {
                allow_untested,
                allow_experimental,
                force_unsupported,
                skip_recovery_check,
                ..
            } => {
                assert!(allow_untested);
                assert!(!allow_experimental);
                assert!(!force_unsupported);
                assert!(!skip_recovery_check);
            }
            _ => unreachable!(),
        }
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
                        BrokerRequest::RecoverDirtyJournal { dry_run, .. } => BrokerResponse {
                            exit_code: 0,
                            result: serde_json::json!({
                                "ok": true,
                                "command": "restore-dirty",
                                "dirty": false,
                                "dry_run": dry_run,
                                "caller_pid": caller.pid,
                            }),
                        },
                        _ => BrokerResponse::rejected("unexpected verb in test"),
                    }
                })
                .expect("serve loop");
        });

        // 1. Valid typed RPC round-trip.
        let resp = BrokerClient::call_pipe(
            &pipe_name,
            &BrokerRequest::RecoverDirtyJournal { journal_path: None, dry_run: true },
            false,
        )
        .expect("valid RPC round-trip");
        assert_eq!(resp.exit_code, 0);
        assert_eq!(resp.result["ok"], true);
        assert_eq!(resp.result["caller_pid"], std::process::id());

        // 2. Raw unknown verb sent directly over the pipe must be rejected with exit_code 2.
        let raw_client = BrokerClient::open_pipe(&pipe_name, false, 2_000).expect("raw client open");
        write_frame(raw_client.0, br#"{"verb":"run_arbitrary_exe","path":"cmd.exe"}"#).expect("write raw frame");
        let reply: BrokerResponse = serde_json::from_slice(&read_frame(raw_client.0).expect("read reply")).unwrap();
        assert_eq!(reply.exit_code, 2);
        assert_eq!(reply.result["error"]["kind"], "broker_rejected");
        drop(raw_client);

        // 3. Clean server shutdown via stop signal.
        BrokerServer::signal_stop(&pipe_name, &stop);
        handle.join().expect("broker thread join");
    }
}
