//! Transactional Write-Ahead Log (WAL) driver journal.
//!
//! Persists the exact pre-takeover native driver metadata (`DriverRecord`) and
//! lifecycle state (`PREPARED` -> `COMMITTED` -> `RESTORING` -> `RESTORED`)
//! atomically and durably (`FlushFileBuffers` + `MoveFileExW`) **before** any
//! `DiInstallDevice` transition touches Windows PnP.
//!
//! If `bluecaster-core.exe` crashes, is force-killed, or loses power mid-assign
//! or mid-stream, startup recovery (both the boot `SYSTEM` supervisor task and
//! tray startup watchdog) inspects the journal: any entry in `PREPARED`,
//! `COMMITTED`, or `RESTORING` is dirty and triggers automatic native-driver
//! restoration using the durably snapshotted `previous` record (and optional
//! per-machine `AdapterPin`).

use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::controller_policy::{AdapterPin, SupportLevel, classify_instance_id};
use crate::driver::DriverRecord;

/// Default journal filename under `%ProgramData%\BlueCaster\` (or `<data_dir>\adapters\driver\`).
pub const DEFAULT_JOURNAL_FILE: &str = "driver_takeover_journal.json";

/// Default `SYSTEM` boot-recovery log filename under `%ProgramData%\BlueCaster\`.
pub const DEFAULT_BOOT_LOG_FILE: &str = "boot-recovery.log";

/// Trusted ACL-locked adapter pin filename under `%ProgramData%\BlueCaster\`.
pub const DEFAULT_ADAPTER_PIN_FILE: &str = "adapter_pin.json";

/// Trusted ACL-locked allowed caller SID filename under `%ProgramData%\BlueCaster\`.
pub const DEFAULT_ALLOWED_SID_FILE: &str = "broker_allowed_sid.txt";

/// Windows standard Bluetooth PnP device setup class GUID (`Bluetooth`).
const BLUETOOTH_CLASS_GUID: &str = "{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}";
/// Windows WinUSB / USBDevice PnP setup class GUID (`USBDevice`).
const USB_DEVICE_CLASS_GUID: &str = "{88BAE032-5A81-49F0-BC3D-A4FF138216D6}";
/// Windows USB controller/hub PnP setup class GUID (`USB`).
const USB_CLASS_GUID: &str = "{36FC9E60-C465-11CF-8056-444553540000}";

/// Operator recovery instructions emitted whenever a driver journal file is
/// corrupted or unreadable on disk (never silently overwritten).
pub const MANUAL_RECOVERY_HINT: &str = "Refusing to silently overwrite a corrupted or unreadable driver journal. \
    Run `scripts\\Restore-BluetoothAdapter.ps1` (or `bluecaster-driver.exe restore`) as Administrator to verify and \
    restore native Windows Bluetooth before removing or replacing the damaged journal file.";

/// Resolves `%SystemRoot%` via `SHGetKnownFolderPath(FOLDERID_Windows)`,
/// never from caller-modifiable environment variables.
fn windows_known_dir() -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_Windows, KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: `FOLDERID_Windows` is a valid known-folder GUID; the returned
    // COM-allocated UTF-16 pointer is freed unconditionally via `CoTaskMemFree`.
    let ptr = unsafe { SHGetKnownFolderPath(&FOLDERID_Windows, KF_FLAG_DEFAULT, None) }.ok()?;
    // SAFETY: `SHGetKnownFolderPath` returns a valid NUL-terminated UTF-16 string.
    let path = unsafe { ptr.to_string() }.ok().map(PathBuf::from);
    // SAFETY: `ptr` was allocated by `SHGetKnownFolderPath` using `CoTaskMemAlloc`.
    unsafe { CoTaskMemFree(Some(ptr.0.cast())) };
    path
}

/// ACL-hardened system recovery data directory (`%ProgramData%\BlueCaster`),
/// resolved strictly via `SHGetKnownFolderPath(FOLDERID_ProgramData)` (never
/// from the `ProgramData` environment variable).
///
/// Write/modify access is restricted to `NT AUTHORITY\SYSTEM` and
/// `BUILTIN\Administrators` (read-only for `BUILTIN\Users`) by
/// `scripts\Install-AutoStart.ps1` so the `SYSTEM` boot recovery task never
/// reads journals or appends logs in a user-writable workspace.
pub fn system_recovery_dir() -> Option<PathBuf> {
    crate::service::program_data_dir().ok().map(|p| p.join("BlueCaster"))
}

/// ACL-hardened boot recovery executable path
/// (`%ProgramFiles%\BlueCaster\bluecaster-driver.exe`), resolved strictly via
/// `SHGetKnownFolderPath(FOLDERID_ProgramFiles)`.
pub fn system_binary_path() -> Option<PathBuf> {
    crate::service_files::program_files_dir().ok().map(|p| p.join("BlueCaster").join("bluecaster-driver.exe"))
}

/// Canonical `SYSTEM`-trusted journal path (`%ProgramData%\BlueCaster\driver_takeover_journal.json`).
pub fn system_journal_path() -> Option<PathBuf> {
    system_recovery_dir().map(|d| d.join(DEFAULT_JOURNAL_FILE))
}

/// Canonical `SYSTEM`-trusted boot recovery log path (`%ProgramData%\BlueCaster\boot-recovery.log`).
pub fn system_boot_log_path() -> Option<PathBuf> {
    system_recovery_dir().map(|d| d.join(DEFAULT_BOOT_LOG_FILE))
}

/// Canonical `SYSTEM`-trusted adapter pin path (`%ProgramData%\BlueCaster\adapter_pin.json`).
pub fn system_adapter_pin_path() -> Option<PathBuf> {
    system_recovery_dir().map(|d| d.join(DEFAULT_ADAPTER_PIN_FILE))
}

/// Canonical `SYSTEM`-trusted allowed broker caller SID path (`%ProgramData%\BlueCaster\broker_allowed_sid.txt`).
pub fn system_allowed_sid_path() -> Option<PathBuf> {
    system_recovery_dir().map(|d| d.join(DEFAULT_ALLOWED_SID_FILE))
}

/// Validates that `instance_id` is a well-formed Windows USB device instance
/// path (`USB\VID_XXXX&PID_YYYY[&MI_ZZ]\<instance>`), refusing malformed paths,
/// traversal segments, and non-USB buses (`PCI\`, `ACPI\`, `ROOT\`, `HID\`, etc.).
pub fn validate_usb_bluetooth_instance_id(instance_id: &str) -> Result<(), String> {
    let trimmed = instance_id.trim();
    if trimmed.is_empty() || trimmed.len() > 260 {
        return Err(format!("instance_id length invalid ({})", trimmed.len()));
    }
    if trimmed != instance_id {
        return Err("instance_id contains leading or trailing whitespace".into());
    }
    if trimmed.contains("..") {
        return Err("instance_id contains path traversal sequence '..'".into());
    }
    if !trimmed.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'\\' | b'&' | b'_' | b'-' | b'.')) {
        return Err("instance_id contains disallowed characters".into());
    }
    let parts: Vec<&str> = trimmed.split('\\').collect();
    if parts.len() != 3 || parts.iter().any(|p| p.is_empty()) {
        return Err(format!("instance_id must have exactly 3 PnP segments (USB\\VID_XXXX&PID_YYYY\\<id>): {trimmed}"));
    }
    if !parts[0].eq_ignore_ascii_case("USB") {
        return Err(format!("refusing non-USB device bus '{}' in instance_id: {trimmed}", parts[0]));
    }
    let hw_upper = parts[1].to_ascii_uppercase();
    if !hw_upper.starts_with("VID_") || crate::usb_adapters::parse_vid_pid(trimmed).is_none() {
        return Err(format!("instance_id missing valid 4-hex VID/PID hardware ID: {trimmed}"));
    }
    if parts[2] == "." || parts[2] == ".." {
        return Err("instance_id leaf segment is invalid".into());
    }
    Ok(())
}

/// Checks read-only whether the ACL-hardened boot-time `SYSTEM` recovery helper
/// (`%ProgramFiles%\BlueCaster\bluecaster-driver.exe`), protected data folder
/// (`%ProgramData%\BlueCaster\`), and (when elevated) Task Scheduler entry
/// (`BlueCaster Hi-Fi Boot Recovery` or legacy `Bluetooth Hi-Fi Boot Recovery`)
/// are installed and free of reparse points.
pub fn boot_recovery_installed() -> bool {
    let bin_ok = system_binary_path().is_some_and(|p| p.is_file() && !crate::fs::is_reparse_point(&p).unwrap_or(true));
    if !bin_ok {
        return false;
    }
    let dir_ok = system_recovery_dir().is_some_and(|d| d.is_dir() && !crate::fs::is_reparse_point(&d).unwrap_or(true));
    if !dir_ok {
        return false;
    }
    if crate::elevation::is_elevated() {
        return windows_known_dir().map(|w| w.join("System32").join("Tasks")).is_some_and(|tasks| {
            tasks.join("BlueCaster Hi-Fi Boot Recovery").is_file()
                || tasks.join("Bluetooth Hi-Fi Boot Recovery").is_file()
        });
    }
    true
}

/// Transactional 4-state lifecycle of a WinUSB takeover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum JournalState {
    /// Written & flushed BEFORE `DiInstallDevice` modifies the adapter.
    Prepared,
    /// `DiInstallDevice` completed and the adapter is active on WinUSB.
    Committed,
    /// Native driver restoration is in progress.
    Restoring,
    /// Native driver restoration completed and was verified healthy.
    Restored,
}

impl JournalState {
    pub fn as_str(self) -> &'static str {
        match self {
            JournalState::Prepared => "PREPARED",
            JournalState::Committed => "COMMITTED",
            JournalState::Restoring => "RESTORING",
            JournalState::Restored => "RESTORED",
        }
    }

    /// True if a crash or power cut in this state left the adapter needing
    /// automatic native-driver recovery.
    pub fn is_dirty(self) -> bool {
        matches!(self, JournalState::Prepared | JournalState::Committed | JournalState::Restoring)
    }
}

/// Durable journal record persisted via [`crate::fs::write_atomic`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DriverJournal {
    pub schema_version: u32,
    pub state: JournalState,
    pub instance_id: String,
    pub owner_pid: u32,
    pub updated_unix_secs: u64,
    /// Pre-takeover native driver metadata captured BEFORE `DiInstallDevice`.
    pub previous: DriverRecord,
    /// Optional per-machine pin active when the takeover began (preserved so
    /// `SYSTEM` boot recovery honors the exact same pin even without user env).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<AdapterPin>,
    /// True if the adapter was already on WinUSB prior to our takeover
    /// (nothing of ours to undo).
    #[serde(default)]
    pub already_winusb: bool,
}

fn now_unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl DriverJournal {
    /// Reads a journal from `path`; returns `Ok(None)` ONLY when the file does
    /// not exist (`ErrorKind::NotFound`). Corrupted JSON (`InvalidData`),
    /// permission errors (`PermissionDenied`), and all other I/O failures are
    /// propagated strictly as `Err(...)` so callers never silently clobber a
    /// damaged journal.
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        Self::load_with(path, crate::fs::read_to_string_no_reparse)
    }

    /// Reads a journal from `path` while enforcing that both `%ProgramData%\BlueCaster`
    /// and the journal file itself are non-reparse AND owned strictly by
    /// `SYSTEM` (`S-1-5-18`) or `Administrators` (`S-1-5-32-544`).
    pub fn load_trusted(path: &Path) -> io::Result<Option<Self>> {
        Self::load_with(path, crate::fs::read_to_string_trusted_owner_no_reparse)
    }

    fn load_with(path: &Path, reader: fn(&Path) -> io::Result<String>) -> io::Result<Option<Self>> {
        let text = match reader(path) {
            Ok(t) => t,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("cannot read driver journal {}: {e}. {MANUAL_RECOVERY_HINT}", path.display()),
                ));
            }
        };
        let entry: DriverJournal = serde_json::from_str(text.trim_start_matches('\u{FEFF}')).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("corrupted driver journal {}: {e}. {MANUAL_RECOVERY_HINT}", path.display()),
            )
        })?;
        if entry.schema_version == 0 || entry.instance_id.trim().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "invalid driver journal {} (schema_version={}, empty instance_id={}). {MANUAL_RECOVERY_HINT}",
                    path.display(),
                    entry.schema_version,
                    entry.instance_id.trim().is_empty()
                ),
            ));
        }
        Ok(Some(entry))
    }

    /// True when the journal represents an unfinished/active takeover that must
    /// be restored to native Bluetooth on crash/boot recovery.
    pub fn needs_recovery(&self) -> bool {
        !self.already_winusb && self.state.is_dirty()
    }

    /// Validates that this journal entry targets a legitimate USB Bluetooth
    /// controller before `SYSTEM` `restore-dirty` invokes Windows PnP restoration.
    ///
    /// Never skips empty `class_guid` / `service` fields on unrecognized devices:
    /// requires EITHER complete valid Bluetooth class + service metadata OR a
    /// recognized Bluetooth controller match in `controller_policy::classify_instance_id`.
    pub fn validate_for_restore(&self) -> Result<(), String> {
        validate_usb_bluetooth_instance_id(&self.instance_id)?;
        let class_guid = self.previous.class_guid.trim();
        let service = self.previous.service.trim();

        let class_valid = !class_guid.is_empty()
            && (class_guid.eq_ignore_ascii_case(BLUETOOTH_CLASS_GUID)
                || class_guid.eq_ignore_ascii_case(USB_DEVICE_CLASS_GUID)
                || class_guid.eq_ignore_ascii_case(USB_CLASS_GUID));
        if !class_guid.is_empty() && !class_valid {
            return Err(format!("refusing non-Bluetooth/USB setup class GUID '{class_guid}'"));
        }

        let service_valid = !service.is_empty() && {
            let svc_upper = service.to_ascii_uppercase();
            svc_upper.starts_with("BTH")
                || svc_upper == "WINUSB"
                || svc_upper == "IBTUSB"
                || svc_upper == "RTKBTFILTER"
                || svc_upper == "BCMBTUSB"
                || svc_upper == "MTKBTFILTERX"
        };
        if !service.is_empty() && !service_valid {
            return Err(format!("refusing non-Bluetooth driver service '{service}'"));
        }

        let recognized_bt_controller =
            classify_instance_id(&self.instance_id).is_some_and(|c| !matches!(c.level, SupportLevel::Unknown));
        if !(class_valid && service_valid) && !recognized_bt_controller {
            return Err(format!(
                "refusing PnP restore for {} with incomplete Bluetooth metadata \
                 (class_guid='{}', service='{}') on unrecognized USB VID:PID",
                self.instance_id, class_guid, service
            ));
        }
        Ok(())
    }

    /// Durably writes and flushes this journal entry via [`crate::fs::write_atomic`].
    pub fn save_atomic(&self, path: &Path) -> io::Result<()> {
        let mut text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        text.push('\n');
        crate::fs::write_atomic_str(path, &text)
    }

    /// Step 1 (Write-Ahead): durably writes `PREPARED` BEFORE `DiInstallDevice`.
    ///
    /// Fails closed if an existing journal file at `path` is corrupted,
    /// unreadable, or currently active/dirty (`Prepared`, `Committed`, or
    /// `Restoring`) so an unrecovered adapter takeover can never be silently
    /// clobbered by a second takeover attempt.
    pub fn write_prepared(
        path: &Path,
        instance_id: &str,
        previous: DriverRecord,
        pin: Option<AdapterPin>,
        already_winusb: bool,
    ) -> io::Result<Self> {
        validate_usb_bluetooth_instance_id(instance_id).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        // Strict fail-closed pre-check:
        // - Corruption / reparse / permission errors abort before touching disk.
        // - An active dirty journal (`Prepared` / `Committed` / `Restoring`)
        //   MUST be recovered/reconciled before a new takeover may overwrite it.
        if let Some(existing) = Self::load(path)?
            && existing.state.is_dirty()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "refusing to overwrite active dirty driver journal {} (existing state={}, instance={}); \
                     recover or reconcile the previous takeover first (`bluecaster-driver.exe restore-dirty` \
                     or `scripts\\Restore-BluetoothAdapter.ps1`)",
                    path.display(),
                    existing.state.as_str(),
                    existing.instance_id,
                ),
            ));
        }
        let entry = DriverJournal {
            schema_version: 1,
            state: JournalState::Prepared,
            instance_id: instance_id.to_string(),
            owner_pid: std::process::id(),
            updated_unix_secs: now_unix_secs(),
            previous,
            pin,
            already_winusb,
        };
        entry.save_atomic(path)?;
        tracing::info!(
            "driver journal: PREPARED written and flushed to {} (state={})",
            path.display(),
            entry.state.as_str()
        );
        Ok(entry)
    }

    /// Transitions this journal entry to `next` and flushes it atomically.
    pub fn transition(&mut self, path: &Path, next: JournalState) -> io::Result<()> {
        self.state = next;
        self.owner_pid = std::process::id();
        self.updated_unix_secs = now_unix_secs();
        self.save_atomic(path)?;
        tracing::info!("driver journal: transitioned to {} ({})", next.as_str(), path.display());
        Ok(())
    }

    /// Updates an existing journal on disk to `next`, or creates one from
    /// `fallback_previous` ONLY when no journal exists (`ErrorKind::NotFound`)
    /// or the previous journal is already `Restored`.
    /// Propagates corruption (`InvalidData`) and I/O errors strictly without
    /// silently overwriting a damaged journal, and refuses (`AlreadyExists`)
    /// to overwrite a dirty journal (`Prepared`, `Committed`, or `Restoring`)
    /// belonging to a different adapter.
    pub fn transition_or_create(
        path: &Path,
        instance_id: &str,
        next: JournalState,
        fallback_previous: Option<DriverRecord>,
        pin: Option<AdapterPin>,
    ) -> io::Result<Self> {
        let mut entry = match Self::load(path)? {
            Some(mut existing) if existing.instance_id.eq_ignore_ascii_case(instance_id) => {
                if existing.pin.is_none() {
                    existing.pin = pin;
                }
                existing
            }
            Some(
                existing @ DriverJournal {
                    state: JournalState::Prepared | JournalState::Committed | JournalState::Restoring,
                    ..
                },
            ) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "refusing to overwrite active dirty driver journal {} belonging to another adapter \
                         (existing state={}, existing instance={}, requested instance={}); \
                         recover or reconcile the previous takeover first (`bluecaster-driver.exe restore-dirty` \
                         or `scripts\\Restore-BluetoothAdapter.ps1`)",
                        path.display(),
                        existing.state.as_str(),
                        existing.instance_id,
                        instance_id,
                    ),
                ));
            }
            None | Some(DriverJournal { state: JournalState::Restored, .. }) => DriverJournal {
                schema_version: 1,
                state: next,
                instance_id: instance_id.to_string(),
                owner_pid: std::process::id(),
                updated_unix_secs: now_unix_secs(),
                previous: fallback_previous.unwrap_or_default(),
                pin,
                already_winusb: false,
            },
        };
        entry.transition(path, next)?;
        Ok(entry)
    }

    /// Resolves the canonical journal path inside `data_dir`.
    pub fn path_in_data_dir(data_dir: &Path) -> PathBuf {
        data_dir.join("adapters").join("driver").join(DEFAULT_JOURNAL_FILE)
    }

    /// Canonical `SYSTEM`-trusted journal path (`%ProgramData%\BlueCaster\driver_takeover_journal.json`).
    pub fn system_journal_path() -> Option<PathBuf> {
        system_journal_path()
    }

    /// Discovers the canonical recovery journal path when no explicit
    /// `--journal` flag was supplied: prefers the ACL-hardened system recovery
    /// location (`%ProgramData%\BlueCaster\driver_takeover_journal.json`) so
    /// elevated operations and `NT AUTHORITY\SYSTEM` boot recovery never rely
    /// on a user-writable workspace path.
    pub fn discover_default_path() -> Option<PathBuf> {
        if let Some(sys) = Self::system_journal_path() {
            return Some(sys);
        }
        if let Ok(dir) = std::env::var("BLUECASTER_CONFIG_DIR") {
            let trimmed = dir.trim();
            if !trimmed.is_empty() {
                return Some(Self::path_in_data_dir(Path::new(trimmed)));
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            for ancestor in exe.ancestors().skip(1).take(5) {
                let data = ancestor.join("data");
                if data.is_dir() {
                    return Some(Self::path_in_data_dir(&data));
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch_journal(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bluecaster-journal-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.join(DEFAULT_JOURNAL_FILE)
    }

    #[test]
    fn four_state_transactional_lifecycle_and_dirty_detection() {
        let path = scratch_journal("lifecycle");
        assert!(DriverJournal::load(&path).unwrap().is_none());

        let prev = DriverRecord {
            inf_name: "bth.inf".into(),
            inf_section: "BthUsb".into(),
            version: "10.0.19041.1".into(),
            service: "BTHUSB".into(),
            provider: "Microsoft".into(),
            description: "Generic Bluetooth Adapter".into(),
            class_guid: "{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}".into(),
            lower_filters: vec![],
        };

        // 1. PREPARED (dirty — crash mid-assign requires recovery)
        let mut j =
            DriverJournal::write_prepared(&path, r"USB\VID_0BDA&PID_8771\0001", prev.clone(), None, false).unwrap();
        assert_eq!(j.state, JournalState::Prepared);
        assert!(j.needs_recovery());
        let reloaded = DriverJournal::load(&path).unwrap().unwrap();
        assert_eq!(reloaded.state, JournalState::Prepared);
        assert_eq!(reloaded.previous, prev);

        // 2. COMMITTED (dirty — crash mid-stream requires recovery)
        j.transition(&path, JournalState::Committed).unwrap();
        assert!(DriverJournal::load(&path).unwrap().unwrap().needs_recovery());

        // 3. RESTORING (dirty — crash mid-restore requires retry)
        j.transition(&path, JournalState::Restoring).unwrap();
        assert!(DriverJournal::load(&path).unwrap().unwrap().needs_recovery());

        // 4. RESTORED (clean — boot watchdog does nothing)
        j.transition(&path, JournalState::Restored).unwrap();
        let final_j = DriverJournal::load(&path).unwrap().unwrap();
        assert_eq!(final_j.state, JournalState::Restored);
        assert!(!final_j.needs_recovery());

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn already_winusb_journal_never_triggers_recovery() {
        let path = scratch_journal("already");
        let j =
            DriverJournal::write_prepared(&path, r"USB\VID_0BDA&PID_8771\0002", DriverRecord::default(), None, true)
                .unwrap();
        assert!(!j.needs_recovery());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn corrupted_journal_returns_invalid_data_and_refuses_silent_overwrite() {
        let path = scratch_journal("corrupt");
        let corrupt_payload = "{ not valid json — torn write";
        std::fs::write(&path, corrupt_payload).unwrap();

        let err = DriverJournal::load(&path).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("Restore-BluetoothAdapter.ps1"));

        // Both write_prepared and transition_or_create MUST refuse to overwrite
        let prep_err =
            DriverJournal::write_prepared(&path, r"USB\VID_8087&PID_0029\0001", DriverRecord::default(), None, false)
                .unwrap_err();
        assert_eq!(prep_err.kind(), io::ErrorKind::InvalidData);

        let trans_err = DriverJournal::transition_or_create(
            &path,
            r"USB\VID_8087&PID_0029\0001",
            JournalState::Restoring,
            None,
            None,
        )
        .unwrap_err();
        assert_eq!(trans_err.kind(), io::ErrorKind::InvalidData);

        // Original corrupt file bytes must remain intact for operator forensics
        assert_eq!(std::fs::read_to_string(&path).unwrap(), corrupt_payload);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn unreadable_journal_path_returns_io_error_and_refuses_overwrite() {
        let path = scratch_journal("unreadable");
        // Creating a directory at the journal file path triggers a non-NotFound
        // OS error (PermissionDenied on Windows) when reading as a file.
        std::fs::create_dir_all(&path).unwrap();

        let err = DriverJournal::load(&path).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains("Restore-BluetoothAdapter.ps1"));

        let prep_err =
            DriverJournal::write_prepared(&path, r"USB\VID_8087&PID_0029\0001", DriverRecord::default(), None, false)
                .unwrap_err();
        assert_ne!(prep_err.kind(), io::ErrorKind::NotFound);

        let trans_err = DriverJournal::transition_or_create(
            &path,
            r"USB\VID_8087&PID_0029\0001",
            JournalState::Restoring,
            None,
            None,
        )
        .unwrap_err();
        assert_ne!(trans_err.kind(), io::ErrorKind::NotFound);
        assert!(path.is_dir(), "unreadable entry must not be silently replaced");

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn write_prepared_refuses_overwriting_dirty_journal_until_restored() {
        let path = scratch_journal("dirty-guard");
        let adapter_a = r"USB\VID_8087&PID_0029\0001";
        let adapter_b = r"USB\VID_0BDA&PID_8771\0002";

        let mut j = DriverJournal::write_prepared(&path, adapter_a, DriverRecord::default(), None, false).unwrap();

        // While PREPARED, COMMITTED, or RESTORING, both a different adapter AND the same adapter must be refused.
        for state in [JournalState::Prepared, JournalState::Committed, JournalState::Restoring] {
            if j.state != state {
                j.transition(&path, state).unwrap();
            }
            for candidate in [adapter_b, adapter_a] {
                let err =
                    DriverJournal::write_prepared(&path, candidate, DriverRecord::default(), None, false).unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "state={state:?}, candidate={candidate}");
                assert!(err.to_string().contains("restore-dirty"));
            }
            let intact = DriverJournal::load(&path).unwrap().unwrap();
            assert_eq!(intact.instance_id, adapter_a);
            assert_eq!(intact.state, state);
        }

        // Once cleanly RESTORED, a new takeover journal is permitted.
        j.transition(&path, JournalState::Restored).unwrap();
        let next = DriverJournal::write_prepared(&path, adapter_b, DriverRecord::default(), None, false).unwrap();
        assert_eq!(next.instance_id, adapter_b);
        assert_eq!(next.state, JournalState::Prepared);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn transition_or_create_refuses_overwriting_dirty_journal_for_other_adapter() {
        let path = scratch_journal("cross-adapter-transition");
        let adapter_a = r"USB\VID_8087&PID_0029\0001";
        let adapter_b = r"USB\VID_0BDA&PID_8771\0002";

        let prev_a = DriverRecord {
            inf_name: "bth.inf".into(),
            service: "BTHUSB".into(),
            class_guid: BLUETOOTH_CLASS_GUID.into(),
            ..Default::default()
        };
        let mut j = DriverJournal::write_prepared(&path, adapter_a, prev_a.clone(), None, false).unwrap();
        j.transition(&path, JournalState::Committed).unwrap();

        // Calling transition_or_create for Adapter B while Adapter A is dirty (Committed, Prepared, Restoring)
        // must fail with AlreadyExists and leave Adapter A's journal completely untouched.
        for state in [JournalState::Committed, JournalState::Prepared, JournalState::Restoring] {
            j.transition(&path, state).unwrap();
            let err =
                DriverJournal::transition_or_create(&path, adapter_b, JournalState::Restoring, None, None).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists, "state={state:?}");
            assert!(err.to_string().contains("restore-dirty"));

            let intact = DriverJournal::load(&path).unwrap().unwrap();
            assert_eq!(intact.instance_id, adapter_a);
            assert_eq!(intact.state, state);
            assert_eq!(intact.previous, prev_a);
        }

        // Transitioning Adapter A itself still succeeds and marks it Restored.
        let restored =
            DriverJournal::transition_or_create(&path, adapter_a, JournalState::Restored, None, None).unwrap();
        assert_eq!(restored.instance_id, adapter_a);
        assert_eq!(restored.state, JournalState::Restored);

        // Once Adapter A is Restored, transition_or_create for Adapter B is permitted.
        let b = DriverJournal::transition_or_create(&path, adapter_b, JournalState::Restoring, None, None).unwrap();
        assert_eq!(b.instance_id, adapter_b);
        assert_eq!(b.state, JournalState::Restoring);

        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn validate_usb_bluetooth_instance_id_and_restore_class_guards() {
        assert!(validate_usb_bluetooth_instance_id(r"USB\VID_8087&PID_0029\6&1A2B3C4&0&1").is_ok());
        assert!(validate_usb_bluetooth_instance_id(r"USB\VID_0BDA&PID_8771\00E04C239987").is_ok());
        assert!(validate_usb_bluetooth_instance_id(r"USB\VID_0A12&PID_0001&MI_00\7&1234&0&0000").is_ok());

        for bad in [
            "",
            r"PCI\VEN_10DE&DEV_249C\4&1234&0&0000",
            r"ACPI\PNP0C02\0",
            r"ROOT\SYSTEM\0000",
            r"HID\VID_046D&PID_B023\8&1234&0&0000",
            r"USB\VID_ZZZZ&PID_0029\0001",
            r"USB\VID_8087&PID_0029\..\evil",
            r"USB\VID_8087&PID_0029",
            r"USB\VID_8087&PID_0029\0001\extra",
            "USB\\VID_8087&PID_0029\\0001 ",
        ] {
            assert!(validate_usb_bluetooth_instance_id(bad).is_err(), "expected rejection for {bad:?}");
        }

        // Non-Bluetooth class GUID or storage service must be rejected by validate_for_restore.
        let mut storage_entry = DriverJournal {
            schema_version: 1,
            state: JournalState::Committed,
            instance_id: r"USB\VID_0781&PID_5583\0001".into(),
            owner_pid: 1,
            updated_unix_secs: 1,
            previous: DriverRecord {
                service: "USBSTOR".into(),
                class_guid: "{4D36E967-E325-11CE-BFC1-08002BE10318}".into(),
                ..Default::default()
            },
            pin: None,
            already_winusb: false,
        };
        assert!(storage_entry.validate_for_restore().is_err());

        storage_entry.previous.class_guid = BLUETOOTH_CLASS_GUID.into();
        assert!(storage_entry.validate_for_restore().is_err(), "USBSTOR service must still be rejected");

        storage_entry.previous.service = "BTHUSB".into();
        assert!(storage_entry.validate_for_restore().is_ok());

        // Crafted empty-metadata entry on an unrecognized USB VID:PID MUST be rejected
        let empty_unknown = DriverJournal {
            schema_version: 1,
            state: JournalState::Committed,
            instance_id: r"USB\VID_0781&PID_5583\0001".into(),
            owner_pid: 1,
            updated_unix_secs: 1,
            previous: DriverRecord::default(),
            pin: None,
            already_winusb: false,
        };
        assert!(empty_unknown.validate_for_restore().is_err(), "empty metadata on unknown VID:PID must be rejected");

        // Partial metadata (missing class_guid OR missing service) on unknown VID:PID MUST also be rejected
        let mut partial_unknown = empty_unknown.clone();
        partial_unknown.previous.service = "BTHUSB".into();
        assert!(
            partial_unknown.validate_for_restore().is_err(),
            "missing class_guid on unknown VID:PID must be rejected"
        );
        partial_unknown.previous.service.clear();
        partial_unknown.previous.class_guid = BLUETOOTH_CLASS_GUID.into();
        assert!(partial_unknown.validate_for_restore().is_err(), "missing service on unknown VID:PID must be rejected");

        // Recognized Bluetooth controller VID:PID (Intel AX200) with empty metadata is accepted
        let empty_recognized = DriverJournal { instance_id: r"USB\VID_8087&PID_0029\0001".into(), ..empty_unknown };
        assert!(empty_recognized.validate_for_restore().is_ok());

        // KnownFolder resolution returns a real ProgramData\BlueCaster path (not env-var dependent)
        let recovery_dir = system_recovery_dir().expect("FOLDERID_ProgramData must resolve on Windows");
        assert!(recovery_dir.ends_with("BlueCaster"), "unexpected recovery dir: {}", recovery_dir.display());
    }
}
