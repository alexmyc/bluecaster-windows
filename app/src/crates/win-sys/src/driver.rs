//! Assigning Windows' WinUSB driver to a USB Bluetooth adapter, and putting
//! the adapter back on the driver Windows picks for it (design.md "ドライバ
//! （WinUSB）")
//!
//! What Zadig does with a generated, self-signed INF is done here with the
//! INF Windows ships: `%SystemRoot%\INF\winusb.inf` (Microsoft-signed, so no
//! certificate is installed). It is the same as Device Manager's "Update
//! driver > Browse > Let me pick > Have Disk > winusb.inf > WinUsb Device":
//!
//! 1. open the device by its instance ID
//! 2. write `DeviceInterfaceGUIDs` (REG_MULTI_SZ, BlueCaster's own GUID) into
//!    its `Device Parameters` key, the value Zadig's INF writes: WinUSB
//!    registers a device interface only for the GUIDs found there
//! 3. point the device's install parameters at winusb.inf alone
//!    (DI_ENUMSINGLEINF + DriverPath), build the class driver list from it
//!    and select its "WinUsb Device" model (install section WINUSB)
//! 4. DiInstallDevice
//!
//! Restoring puts the driver recorded by `assign_winusb` (INF name, install
//! section, class) back the same way, on the running device; Zadig's
//! library (libwdi) installs like that too and never uninstalls. On a
//! MediaTek adapter (issue #86) DiUninstallDevice alone took 20 s, while
//! installing WinUSB took about 2 s. When the recorded driver cannot be
//! installed (no record, its package gone, another driver after the
//! install), the device is removed instead: CM_Query_And_Remove_SubTree (the
//! stop, timed on its own) and DiUninstallDevice, then CM_Reenumerate_DevNode
//! on the parent (the hub): the device comes back as new and Windows ranks
//! its drivers again, picking BTHUSB or the vendor driver. WinUSB was a
//! manual choice (winusb.inf matches only `USB\MS_COMP_WINUSB`), so it is
//! not picked again. Either way the driver afterwards is compared with the
//! record.
//!
//! When Windows cannot stop the old driver to load the new one (Windows'
//! Bluetooth with a device connected, issue #86), the adapter's USB port is
//! reset instead of asking for a restart of Windows: Windows handles that as
//! unplugging the adapter, which no driver can refuse. Before the switch,
//! Windows' Bluetooth is turned off if devices were connected, so they cannot
//! reconnect; the restore turns it on again.
//!
//! Both need administrator rights (`bluecaster-driver.exe`, started elevated);
//! `driver_state` is read-only and needs none.
//!
//! Whether SetupDiBuildDriverInfoList offers winusb.inf (class USBDevice)
//! for a device of another class (Bluetooth) varies (both paths have run on
//! real adapters). If it does not, the class is changed to USBDevice first
//! (what installing a driver of another class does anyway) and the list is
//! built again; if that fails too, the device is put back as by `restore`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GET_DEVICE_INTERFACE_LIST_PRESENT, CM_Get_DevNode_PropertyW, CM_Get_Device_IDW,
    CM_Get_Device_Interface_List_SizeW, CM_Get_Device_Interface_ListW,
};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CM_Query_And_Remove_SubTreeW, CM_REENUMERATE_ASYNCHRONOUS,
    CM_REENUMERATE_FLAGS, CM_REENUMERATE_RETRY_INSTALLATION, CM_REENUMERATE_SYNCHRONOUS, CM_REMOVE_NO_RESTART,
    CM_REMOVE_UI_NOT_OK, CM_Reenumerate_DevNode, CM_Set_DevNode_PropertyW, CMP_WaitNoPendingInstallEvents, CR_SUCCESS,
    DI_ENUMSINGLEINF, DI_FLAGSEX_ALLOWEXCLUDEDDRVS, DI_NEEDREBOOT, DI_NEEDRESTART, DICS_ENABLE, DICS_FLAG_GLOBAL,
    DICS_PROPCHANGE, DIF_PROPERTYCHANGE, DIGCF_ALLCLASSES, DIGCF_PRESENT, DIIDFLAG_NOFINISHINSTALLUI, DIREG_DEV,
    DIUNINSTALLDRIVER_FLAGS, DiInstallDevice, DiUninstallDevice, DiUninstallDriverW, PNP_VETO_TYPE,
    SETUP_DI_STATE_CHANGE, SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA, SP_DEVINSTALL_PARAMS_W, SP_DRVINFO_DATA_V2_W,
    SP_DRVINFO_DETAIL_DATA_W, SP_PROPCHANGE_PARAMS, SPDIT_CLASSDRIVER, SPDIT_COMPATDRIVER, SPDRP_CLASSGUID,
    SPDRP_LOWERFILTERS, SetupDiBuildDriverInfoList, SetupDiCallClassInstaller, SetupDiCreateDevRegKeyW,
    SetupDiDestroyDriverInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDriverInfoW, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstallParamsW, SetupDiGetDriverInfoDetailW, SetupDiOpenDevRegKey, SetupDiSetClassInstallParamsW,
    SetupDiSetDeviceInstallParamsW, SetupDiSetDeviceRegistryPropertyW, SetupDiSetSelectedDriverW,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_Address, DEVPKEY_Device_DriverInfPath, DEVPKEY_Device_SafeRemovalRequiredOverride,
    DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_EMPTY, DEVPROP_TYPE_UINT32, DEVPROPTYPE,
};
use windows::Win32::Devices::Usb::{GUID_DEVINTERFACE_USB_HUB, IOCTL_USB_HUB_CYCLE_PORT, USB_CYCLE_PORT_PARAMS};
use windows::Win32::Foundation::{
    ERROR_INVALID_DEVINST_NAME, ERROR_NO_MORE_ITEMS, ERROR_NO_SUCH_DEVINST, GENERIC_WRITE, HWND,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Registry::{KEY_READ, REG_DWORD, REG_MULTI_SZ};
use windows::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows::core::{BOOL, GUID, PCWSTR};

use crate::autostart::RegKey;
use crate::controller_policy::{AdapterPin, TakeoverPolicy, classify_instance_id};
use crate::device_health::{DevNodeStatus, LadderOutcome, RepairGoal, RepairStep, run_ladder};
use crate::device_health::{locate, parent as parent_of};
use crate::driver_journal::{DriverJournal, JournalState, boot_recovery_installed};
use crate::elevation::is_elevated;
use crate::generated_package::{self, Generated, InfUser, Refusal};
use crate::usb_adapters::{DevInfoSet, OwnedHandle, format_guid, parse_multi_sz};

/// The device interface GUID BlueCaster registers for adapters it puts on
/// WinUSB (`DeviceInterfaceGUIDs`), so its own adapters can be told apart
/// from other WinUSB devices
pub const INTERFACE_GUID: &str = "{03D8E127-01B1-4A98-9F22-AC8E41AA0CFD}";
/// The registry value WinUSB reads its interface GUIDs from
pub const INTERFACE_GUIDS_VALUE: &str = "DeviceInterfaceGUIDs";
/// Setup class of winusb.inf ("USBDevice", Universal Serial Bus devices)
pub const USB_DEVICE_CLASS: GUID = GUID::from_u128(0x88BAE032_5A81_49F0_BC3D_A4FF138216D6);
/// Install section of winusb.inf's "WinUsb Device" model. Matched instead of
/// the model's description, which is translated on non-English Windows.
const WINUSB_SECTION: &str = "WINUSB";
/// How long a restore waits for Windows to install the adapter again
const RESTORE_WAIT: Duration = Duration::from_secs(30);
/// How often the restored device is looked at meanwhile
const RESTORE_POLL: Duration = Duration::from_millis(250);
/// How long a restored device's problem code must stay to be the result
const PROBLEM_SETTLE: Duration = Duration::from_secs(3);
/// How long a restore waits for driver installs Windows is running already
const PENDING_INSTALL_WAIT_MS: u32 = 10_000;
/// How long a USB port reset may take to remove the adapter
const REPLUG_GONE_WAIT: Duration = Duration::from_secs(3);
/// Hardware key value: the switch to WinUSB turned Windows' Bluetooth off
const RADIO_OFF_VALUE: &str = "BlueCasterSwitchedBluetoothOff";
/// How long switching Windows' Bluetooth off waits for the radio state to settle
const RADIO_OFF_WAIT: Duration = Duration::from_secs(3);
/// How long turning Windows' Bluetooth back on waits for its radio
const RADIO_BACK_WAIT: Duration = Duration::from_secs(15);

/// Read-only verification that the INF specified by `pin` exists in
/// `%SystemRoot%\INF` and matches `pin.pinned_version` and `pin.pinned_section`
/// (handles UTF-8/ANSI and UTF-16LE INFs). When `pin.pinned_inf` is empty,
/// dynamically resolves the matching `oem*.inf` from `%SystemRoot%\INF`.
pub fn verify_pinned_inf(pin: &AdapterPin) -> bool {
    resolve_pinned_inf_name(pin).is_some()
}

/// Resolves and verifies the INF filename in `%SystemRoot%\INF` matching `pin`.
/// If `pin.pinned_inf` is explicitly named, verifies that exact file; otherwise
/// scans `%SystemRoot%\INF\oem*.inf` dynamically for `pinned_version` +
/// `pinned_section` / `pinned_lower_filters`.
pub fn resolve_pinned_inf_name(pin: &AdapterPin) -> Option<String> {
    let matches_inf = |inf_name: &str| -> bool {
        let Ok(path_u16) = inf_path(inf_name) else {
            return false;
        };
        let path = crate::autostart::utf16_string(&path_u16);
        let Ok(bytes) = std::fs::read(&path) else {
            return false;
        };
        let text = if bytes.starts_with(&[0xFF, 0xFE]) {
            let units: Vec<u16> = bytes[2..].as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect();
            String::from_utf16_lossy(&units)
        } else {
            String::from_utf8_lossy(&bytes).into_owned()
        };
        let lower = text.to_ascii_lowercase();
        let ver_ok = pin.pinned_version.is_empty() || lower.contains(&pin.pinned_version.to_ascii_lowercase());
        let sec_ok = pin.pinned_section.is_empty() || lower.contains(&pin.pinned_section.to_ascii_lowercase());
        let filter_ok = pin.pinned_lower_filters.iter().all(|f| lower.contains(&f.to_ascii_lowercase()));
        ver_ok && sec_ok && filter_ok
    };

    if !pin.pinned_inf.is_empty() {
        return matches_inf(&pin.pinned_inf).then(|| pin.pinned_inf.clone());
    }
    if pin.pinned_version.is_empty() && pin.pinned_section.is_empty() {
        return None;
    }
    let inf_dir = windows_inf_dir()?;
    let entries = std::fs::read_dir(inf_dir).ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("oem") && lower.ends_with(".inf") && matches_inf(&name) {
            return Some(name);
        }
    }
    None
}

fn windows_inf_dir() -> Option<PathBuf> {
    let mut buf = [0u16; 260];
    // SAFETY: valid buffer and its length.
    let len = unsafe { GetWindowsDirectoryW(Some(&mut buf)) } as usize;
    if len == 0 || len >= buf.len() {
        return None;
    }
    let root = String::from_utf16_lossy(&buf[..len]);
    Some(PathBuf::from(root).join("INF"))
}

/// Which kind of driver owns a device
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverKind {
    /// WINUSB: BlueCaster can use the adapter
    WinUsb,
    /// BTHUSB or another driver of the Bluetooth class: Windows uses it
    Bluetooth,
    /// Some other driver (a vendor driver, usbccgp for a composite device)
    Other,
    /// No driver installed
    None,
}

impl DriverKind {
    /// From the device's service name and setup class name
    pub fn classify(service: &str, class_name: &str) -> DriverKind {
        if service.eq_ignore_ascii_case("WinUSB") {
            DriverKind::WinUsb
        } else if service.eq_ignore_ascii_case("BTHUSB") || class_name.eq_ignore_ascii_case("Bluetooth") {
            DriverKind::Bluetooth
        } else if service.is_empty() {
            DriverKind::None
        } else {
            DriverKind::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DriverKind::WinUsb => "winusb",
            DriverKind::Bluetooth => "bluetooth",
            DriverKind::Other => "other",
            DriverKind::None => "none",
        }
    }
}

/// The driver installed on a device (empty strings where Windows has none)
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DriverInfo {
    /// Service name: BTHUSB, WINUSB, a vendor's
    pub service: String,
    /// INF name in %SystemRoot%\INF: `bth.inf`, `winusb.inf`, `oem12.inf`
    pub inf_name: String,
    pub inf_section: String,
    /// `10.0.26100.1`
    pub version: String,
    pub provider: String,
    pub description: String,
    /// Setup class name: Bluetooth, USBDevice, USB
    pub class_name: String,
    /// Setup class GUID, `{...}`
    pub class_guid: String,
    /// Filter drivers of this device (UpperFilters, LowerFilters): service
    /// names, as a vendor's driver adds them over Windows' own
    pub upper_filters: Vec<String>,
    pub lower_filters: Vec<String>,
    /// Filter drivers of its setup class, on every device of the class
    pub class_upper_filters: Vec<String>,
    pub class_lower_filters: Vec<String>,
}

impl DriverInfo {
    /// The filter drivers in one line ("lower filters RtkBtFilter; class
    /// upper filters ..."); empty when there are none
    pub fn filters_text(&self) -> String {
        [
            ("upper filters", &self.upper_filters),
            ("lower filters", &self.lower_filters),
            ("class upper filters", &self.class_upper_filters),
            ("class lower filters", &self.class_lower_filters),
        ]
        .iter()
        .filter(|(_, list)| !list.is_empty())
        .map(|(name, list)| format!("{name} {}", list.join(" ")))
        .collect::<Vec<_>>()
        .join("; ")
    }
}

/// What `driver_state` reports
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverState {
    pub instance_id: String,
    /// Plugged in (a removed adapter keeps its settings in Windows)
    pub present: bool,
    pub kind: DriverKind,
    pub driver: DriverInfo,
    /// Device Manager's problem code, None if it works
    pub problem_code: Option<u32>,
    /// `DeviceInterfaceGUIDs` in its Device Parameters
    pub interface_guids: Vec<String>,
    /// Device Manager's status (default while not present)
    pub status: DevNodeStatus,
}

impl DriverState {
    /// On WinUSB with BlueCaster's interface GUID
    pub fn has_bluecaster_interface(&self) -> bool {
        self.interface_guids.iter().any(|g| g.eq_ignore_ascii_case(INTERFACE_GUID))
    }
}

/// The driver a device had before WinUSB was assigned; the caller keeps it
/// (the helper prints it as JSON) and passes it back to `restore`
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriverRecord {
    pub inf_name: String,
    /// Install section as Windows recorded it (`Composite.Dev.NT`); empty in
    /// records from 3.0.0-beta.3 and earlier
    pub inf_section: String,
    pub version: String,
    pub service: String,
    pub provider: String,
    pub description: String,
    pub class_guid: String,
    /// Device-level LowerFilters recorded before WinUSB assignment (e.g. `["ibtusb"]`)
    pub lower_filters: Vec<String>,
}

impl DriverRecord {
    pub fn from_info(info: &DriverInfo) -> DriverRecord {
        DriverRecord {
            inf_name: info.inf_name.clone(),
            inf_section: info.inf_section.clone(),
            version: info.version.clone(),
            service: info.service.clone(),
            provider: info.provider.clone(),
            description: info.description.clone(),
            class_guid: info.class_guid.clone(),
            lower_filters: info.lower_filters.clone(),
        }
    }

    /// The same driver package is installed again: INF name, version and
    /// service (oemNN.inf names stay the same for one package in the store)
    pub fn matches(&self, info: &DriverInfo) -> bool {
        self.inf_name.eq_ignore_ascii_case(&info.inf_name)
            && self.version == info.version
            && self.service.eq_ignore_ascii_case(&info.service)
    }

    /// Every recorded lower filter is present (case-insensitive)
    pub fn matches_filters(&self, info: &DriverInfo) -> bool {
        if self.lower_filters.is_empty() {
            return true;
        }
        self.lower_filters.len() == info.lower_filters.len()
            && self.lower_filters.iter().all(|want| info.lower_filters.iter().any(|got| got.eq_ignore_ascii_case(want)))
    }

    /// Strict pinned-driver match: exact INF name, exact version, exact service,
    /// and exact LowerFilters (prevents silent drift to e.g. Intel 24.70.0.4)
    pub fn matches_strict(&self, info: &DriverInfo) -> bool {
        self.matches(info) && self.matches_filters(info)
    }

    /// The recorded driver is back, perhaps in a newer version: the same INF
    /// and service. Windows Update replaces inbox INFs (usb.inf, bth.inf) in
    /// place while the adapter is on WinUSB, so `restore` installs a newer
    /// build of the same driver (#86)
    pub fn is_back(&self, info: &DriverInfo) -> bool {
        self.inf_name.eq_ignore_ascii_case(&info.inf_name) && self.service.eq_ignore_ascii_case(&info.service)
    }
}

/// Whether a failed assignment was undone
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rollback {
    /// Nothing had changed but BlueCaster's interface GUID, which was removed
    NotNeeded,
    /// The device was put back as by `restore`
    Restored,
    /// Putting it back failed too: the user must reinstall the driver in
    /// Device Manager (or unplug and replug the adapter)
    Failed,
}

impl Rollback {
    fn note(self) -> &'static str {
        match self {
            Rollback::NotNeeded => "",
            Rollback::Restored => " (the adapter was put back on its previous driver)",
            Rollback::Failed => " (putting the adapter back failed as well)",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    #[error("administrator rights are needed to change a device's driver")]
    NotElevated,
    #[error("no device with the instance ID {0}")]
    DeviceNotFound(String),
    #[error("{0} is not a USB device")]
    NotUsb(String),
    #[error("Windows' WinUSB driver is missing ({0})")]
    WinUsbInfMissing(String),
    #[error("winusb.inf offered no \"WinUsb Device\" driver for this device (class {class}){}", .rollback.note())]
    WinUsbModelNotFound { class: String, rollback: Rollback },
    /// A driver package was not removed: not one a tool generated for this
    /// adapter, or another device uses it (generated_package::Refusal)
    #[error("{name} was not removed ({})", .reason.as_str())]
    PackageRefused { name: String, reason: Refusal },
    /// Per-machine pinned driver safety guardrail refused an unsafe transition
    #[error("pinned driver safety guardrail: {0}")]
    PinnedDriverGuard(String),
    /// Fail-closed 3-tier controller policy refused an unknown, experimental, or untested adapter
    #[error("unsupported controller refused by fail-closed policy: {0}")]
    UnsupportedAdapter(String),
    /// Mandatory boot-time SYSTEM crash recovery is not installed (and `--skip-recovery-check` was not set)
    #[error("boot recovery preflight failed: {0}")]
    BootRecoveryNotInstalled(String),
    /// Write-ahead transactional driver journal could not be durably persisted
    #[error("transactional driver journal write failed: {0}")]
    Journal(String),
    #[error("{step} failed: {source}{}", .rollback.note())]
    Win32 {
        step: &'static str,
        #[source]
        source: windows::core::Error,
        rollback: Rollback,
    },
}

impl DriverError {
    fn win32(step: &'static str) -> impl FnOnce(windows::core::Error) -> DriverError {
        move |source| DriverError::Win32 { step, source, rollback: Rollback::NotNeeded }
    }

    /// The step that failed (a Win32 failure only)
    pub fn step(&self) -> Option<&'static str> {
        match self {
            DriverError::Win32 { step, .. } => Some(step),
            _ => None,
        }
    }

    /// The Win32 or SetupAPI error code of a Win32 failure
    pub fn win32_code(&self) -> Option<u32> {
        match self {
            DriverError::Win32 { source, .. } => Some(crate::usb_adapters::win32_code(source)),
            _ => None,
        }
    }

    /// Whether the failed assignment was undone (the failures after a
    /// change only)
    pub fn rollback(&self) -> Option<Rollback> {
        match self {
            DriverError::WinUsbModelNotFound { rollback, .. } | DriverError::Win32 { rollback, .. } => Some(*rollback),
            _ => None,
        }
    }
}

impl Rollback {
    /// "not_needed", "restored", "failed": the helper's JSON
    pub fn as_str(self) -> &'static str {
        match self {
            Rollback::NotNeeded => "not_needed",
            Rollback::Restored => "restored",
            Rollback::Failed => "failed",
        }
    }
}

/// What `assign_winusb` did
#[derive(Debug, Clone)]
pub struct AssignOutcome {
    /// The driver before; pass it to `restore` later
    pub previous: DriverRecord,
    /// It was on WinUSB already; nothing was changed
    pub already_winusb: bool,
    /// The device's setup class had to be changed to USBDevice first
    pub class_changed: bool,
    pub reboot_required: bool,
    /// The driver now
    pub state: DriverState,
    /// The devices Windows had connected through the adapter, disconnected
    /// first
    pub disconnected: Vec<String>,
    /// Windows did not finish the install within INSTALL_LIMIT (its old
    /// driver never stopped)
    pub timed_out: bool,
    /// What was tried to bring WinUSB into effect without a restart of
    /// Windows, in order (empty when it took effect at once)
    pub repair_steps: Vec<RepairStep>,
}

/// How long installing WinUSB (with the restart of the device) may take.
/// Windows stops the old driver first; when it cannot (its Bluetooth still
/// holds the radio), DiInstallDevice does not return until Windows
/// restarts. Normally it takes under a second, with the restart up to ~15 s.
const INSTALL_LIMIT: Duration = Duration::from_secs(45);

/// The device set, element, and selected driver handed to the DiInstallDevice thread
struct SelectedInstallJob(DevInfoSet, SP_DEVINFO_DATA, SP_DRVINFO_DATA_V2_W);
// SAFETY: transferred exclusively to one install worker thread (same invariant as InstallJob).
unsafe impl Send for SelectedInstallJob {}

/// The device set and element, handed to the install thread
struct InstallJob(DevInfoSet, SP_DEVINFO_DATA);
// SAFETY: the set is used by one thread at a time: the install thread owns
// it, and gives it back only when done (or keeps it if Windows never
// returns; the process then exits with it).
unsafe impl Send for InstallJob {}

/// What `restore` did
#[derive(Debug, Clone)]
pub struct RestoreOutcome {
    /// It was not on WinUSB; nothing was changed
    pub already_restored: bool,
    pub reboot_required: bool,
    /// The driver now; None if the device did not come back in time
    pub state: Option<DriverState>,
    /// The driver now is the recorded one (None without a record or state)
    pub matches_previous: Option<bool>,
}

/// The driver a device has now. Read-only; no administrator rights needed.
pub fn driver_state(instance_id: &str) -> Result<DriverState, DriverError> {
    let (set, data) = open(instance_id)?;
    let driver = set.driver_info(&data);
    let devnode = locate(instance_id);
    let present = devnode.is_some();
    let status = devnode.map(DevNodeStatus::of).unwrap_or_default();
    let state = DriverState {
        instance_id: instance_id.to_string(),
        present,
        kind: DriverKind::classify(&driver.service, &driver.class_name),
        problem_code: status.problem,
        interface_guids: read_interface_guids(&set, &data),
        driver,
        status,
    };
    tracing::debug!(
        "driver: state of {instance_id}: present {}, {:?}, service {:?}, {} {} ({}), class {} {}, problem {:?}, interface GUIDs {:?}",
        state.present,
        state.kind,
        state.driver.service,
        state.driver.inf_name,
        state.driver.version,
        state.driver.provider,
        state.driver.class_name,
        state.driver.class_guid,
        state.problem_code,
        state.interface_guids
    );
    Ok(state)
}

/// Options controlling [`assign_winusb_with_options`].
#[derive(Debug, Clone, Default)]
pub struct AssignOptions {
    pub policy: TakeoverPolicy,
    pub journal_path: Option<PathBuf>,
    pub pin: Option<AdapterPin>,
    /// Explicitly bypass the mandatory `BlueCaster Hi-Fi Boot Recovery` preflight check
    /// (`--skip-recovery-check`). Defaults to `false` (mandatory enforcement).
    pub skip_recovery_check: bool,
    /// When `true` (set by `LocalSystem` broker paths), NEVER fall back to ambient
    /// workspace/CWD/env `AdapterPin::discover_for_instance` — trust `pin` ONLY.
    pub trusted_pin_only: bool,
}

/// Options controlling [`restore_with_options`].
#[derive(Debug, Clone, Default)]
pub struct RestoreOptions {
    pub journal_path: Option<PathBuf>,
    pub pin: Option<AdapterPin>,
    /// When `true` (set by `LocalSystem` broker paths), NEVER fall back to ambient
    /// workspace/CWD/env `AdapterPin::discover_for_instance`.
    pub trusted_pin_only: bool,
}

/// Puts the device on WinUSB using the default fail-closed policy, any
/// machine-local `config/adapter_pin.json` matching `instance_id`, and the
/// default transactional journal path.
pub fn assign_winusb(instance_id: &str) -> Result<AssignOutcome, DriverError> {
    let opts = AssignOptions {
        policy: TakeoverPolicy::fail_closed(),
        journal_path: DriverJournal::discover_default_path(),
        pin: AdapterPin::discover_for_instance(instance_id),
        skip_recovery_check: false,
        trusted_pin_only: false,
    };
    assign_winusb_with_options(instance_id, &opts)
}

/// Puts the device on WinUSB with explicit 3-tier controller policy, optional
/// machine pin, and durable 4-state Write-Ahead Log (`PREPARED` -> `COMMITTED`).
/// Needs administrator rights; changes the driver of a real device, so it is
/// never called from tests.
pub fn assign_winusb_with_options(instance_id: &str, opts: &AssignOptions) -> Result<AssignOutcome, DriverError> {
    if !is_elevated() {
        return Err(DriverError::NotElevated);
    }
    require_usb(instance_id)?;
    // 3-tier fail-closed controller policy check BEFORE touching any registry/driver state.
    if let Some(class) = classify_instance_id(instance_id) {
        match opts.policy.evaluate(&class) {
            Ok(Some(warn)) => tracing::warn!("driver policy: {warn}"),
            Ok(None) => tracing::debug!(
                "driver policy: {:04X}:{:04X} ({}) classified as {}",
                class.vid,
                class.pid,
                class.vendor,
                class.level.as_str()
            ),
            Err(reason) => {
                tracing::warn!("driver policy: refused WinUSB takeover for {instance_id}: {reason}");
                return Err(DriverError::UnsupportedAdapter(reason));
            }
        }
    } else if !opts.policy.force_unsupported {
        return Err(DriverError::UnsupportedAdapter(format!(
            "cannot parse USB VID/PID from {instance_id}; refusing WinUSB takeover under fail-closed policy"
        )));
    }

    let active_pin = opts
        .pin
        .clone()
        .filter(|p| p.matches_instance(instance_id))
        .or_else(|| (!opts.trusted_pin_only).then(|| AdapterPin::discover_for_instance(instance_id)).flatten());

    let (set, data) = open(instance_id)?;
    // Windows remembers unplugged devices; installing on one would only
    // take effect when it is plugged in, and could not be checked
    if locate(instance_id).is_none() {
        return Err(DriverError::DeviceNotFound(instance_id.to_string()));
    }
    let before = set.driver_info(&data);
    let previous = DriverRecord::from_info(&before);
    if DriverKind::classify(&before.service, &before.class_name) == DriverKind::WinUsb {
        tracing::info!("driver: {instance_id} is on WinUSB already");
        hide_from_safe_removal(instance_id, true);
        return Ok(AssignOutcome {
            previous,
            already_winusb: true,
            class_changed: false,
            reboot_required: false,
            state: driver_state(instance_id)?,
            disconnected: Vec::new(),
            timed_out: false,
            repair_steps: Vec::new(),
        });
    }
    let inf = inf_path("winusb.inf").map_err(DriverError::WinUsbInfMissing)?;
    if let Some(ref pin) = active_pin
        && pin.has_strict_driver_pin()
        && !verify_pinned_inf(pin)
    {
        return Err(DriverError::PinnedDriverGuard(format!(
            "{} ({}) was not verified in %SystemRoot%\\INF; refusing to switch to WinUSB",
            pin.pinned_inf, pin.pinned_version
        )));
    }

    // Mandatory preflight check: refuse WinUSB takeover unless the ACL-hardened
    // boot-time SYSTEM crash recovery task & helper are installed (unless the
    // operator explicitly opted out via `--skip-recovery-check`).
    if !boot_recovery_installed() {
        if opts.skip_recovery_check {
            tracing::warn!(
                "driver journal: boot-time SYSTEM recovery is not installed, proceeding ONLY because --skip-recovery-check was explicitly set"
            );
        } else {
            return Err(DriverError::BootRecoveryNotInstalled(
                "ACL-hardened SYSTEM Boot Recovery ('BlueCaster Hi-Fi Boot Recovery' + %ProgramFiles%\\BlueCaster\\bluecaster-driver.exe + %ProgramData%\\BlueCaster\\) is not installed; run scripts\\Install-AutoStart.ps1 as Administrator first (or pass --skip-recovery-check to bypass)".into(),
            ));
        }
    }

    // Write-Ahead Log (PREPARED): durably flush pre-takeover native driver metadata
    // BEFORE modifying DeviceInterfaceGUIDs, LowerFilters, or calling DiInstallDevice.
    let mut journal = if let Some(ref jp) = opts.journal_path {
        if opts.trusted_pin_only {
            match crate::fs::verify_trusted_owner_no_reparse(jp) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(DriverError::Journal(format!("{}: {e}", jp.display()))),
            }
        }
        let j = DriverJournal::write_prepared(jp, instance_id, previous.clone(), active_pin.clone(), false)
            .map_err(|e| DriverError::Journal(format!("{}: {e}", jp.display())))?;
        Some((jp.clone(), j))
    } else {
        None
    };

    // Check whether this adapter currently hosts Windows' active Bluetooth
    // radio BEFORE disconnecting. `disconnect_through` uses
    // `BluetoothFindFirstDevice`, which enumerates Classic BR/EDR links only —
    // active BLE links (e.g. a BLE HID mouse) are invisible to it. Turning
    // Windows' Bluetooth switch OFF whenever this adapter is Windows' active
    // radio forces BTHPORT/BTHUSB to cleanly disconnect ALL Classic AND BLE
    // links and quiesce the controller firmware before DiInstallDevice swaps
    // BTHUSB -> WINUSB, preventing stale BLE ACL frames from flooding WinUSB.
    let active_windows_radio = crate::bt_radios::radios().iter().any(|r| r.on_device(instance_id));
    let disconnected = crate::bt_radios::disconnect_through(instance_id);
    let force_quiesce = active_pin.as_ref().is_some_and(|p| p.quiesce_windows_radio);
    let should_quiesce = should_quiesce_windows_radio(!disconnected.is_empty(), active_windows_radio, force_quiesce);
    let radio_off = should_quiesce && crate::bt_radios::set_switch(false);
    if radio_off {
        mark_radio_off(instance_id, true);
        crate::bt_radios::wait_until_switched_off(RADIO_OFF_WAIT);
    } else if should_quiesce {
        tracing::info!(
            "driver: Windows' Bluetooth radio already off or unchanged before WinUSB switch (switched_on={:?})",
            crate::bt_radios::switched_on()
        );
    }
    // While Windows still runs the adapter (a restart is needed, or the
    // switch failed), its Bluetooth goes back on
    let radio_back_on = || {
        if radio_off {
            mark_radio_off(instance_id, false);
            // After a rollback that reinstalled the adapter, the radio
            // comes back a moment later
            crate::bt_radios::switch_on_when_back(RADIO_BACK_WAIT);
        }
    };
    tracing::info!(
        "driver: assigning WinUSB to {instance_id} (now {} {} {}, lower_filters {:?})",
        before.service,
        before.inf_name,
        before.version,
        before.lower_filters
    );
    tracing::debug!(
        "driver: previous driver {:?} ({}), section {}, class {} {}; INF {}",
        before.description,
        before.provider,
        before.inf_section,
        before.class_name,
        before.class_guid,
        crate::autostart::utf16_string(&inf)
    );

    // Step 2: the interface GUID, kept beside any GUIDs already there
    let guids_before = write_interface_guid(&set, &data).map_err(DriverError::win32("writing DeviceInterfaceGUIDs"))?;
    let clear_lower_filters = !before.lower_filters.is_empty();

    // Steps 3 and 4, on a thread: Windows may not return (INSTALL_LIMIT)
    let (tx, rx) = std::sync::mpsc::channel();
    let job = InstallJob(set, data);
    std::thread::spawn(move || {
        let InstallJob(set, mut data) = job;
        let mut class_changed = false;
        let mut restarted = false;
        let mut lower_filters_cleared = false;
        let mut result = if clear_lower_filters {
            match set_lower_filters(&set, &mut data, &[]) {
                Ok(()) => {
                    lower_filters_cleared = true;
                    install(&set, &mut data, &inf, &mut class_changed)
                }
                Err(e) => Err(e),
            }
        } else {
            install(&set, &mut data, &inf, &mut class_changed)
        };
        if let Ok(true) = result {
            // Windows could not stop the device to load WinUSB (issue #81:
            // the core then fails with "failed to initialize WinUSB (error
            // 50)" until the adapter is replugged or Windows restarts).
            // Restart it as Device Manager does; only what still needs a
            // restart after that is reported
            restarted = true;
            result = Ok(restart_device(&set, &mut data));
        }
        let _ = tx.send((result, class_changed, restarted, lower_filters_cleared, InstallJob(set, data)));
    });
    let (result, class_changed, restarted, lower_filters_cleared, InstallJob(set, _)) = match rx
        .recv_timeout(INSTALL_LIMIT)
    {
        Ok(done) => done,
        Err(_) => {
            // WinUSB is on the device, but its old driver never stopped:
            // a port reset loads it, otherwise the next restart of Windows
            tracing::warn!(
                "driver: installing WinUSB on {instance_id} did not finish in {INSTALL_LIMIT:?}; resetting the USB port"
            );
            let replugged = replug(instance_id).filter(running_on_winusb);
            let reboot_required = replugged.is_none();
            let state = match replugged {
                Some(state) => state,
                None => driver_state(instance_id)?,
            };
            if reboot_required {
                tracing::warn!(
                    "driver: {instance_id} now {} ({:?}), problem {:?}: restart needed",
                    state.driver.service,
                    state.kind,
                    state.problem_code
                );
                radio_back_on();
            }
            let class_changed = !state.driver.class_guid.eq_ignore_ascii_case(&before.class_guid);
            hide_from_safe_removal(instance_id, true);
            if state.kind == DriverKind::WinUsb
                && let Some((ref jp, ref mut j)) = journal
            {
                let _ = j.transition(jp, JournalState::Committed);
            }
            return Ok(AssignOutcome {
                previous,
                already_winusb: false,
                class_changed,
                reboot_required,
                state,
                disconnected,
                timed_out: true,
                repair_steps: vec![RepairStep::CyclePort],
            });
        }
    };
    tracing::debug!(
        "driver: install on {instance_id}: {}, class changed {class_changed}",
        match &result {
            Ok(reboot) => format!("ok (reboot flag {reboot})"),
            Err(Failure::ModelNotFound(class)) => format!("no WINUSB model for class {class}"),
            Err(Failure::Win32(step, e)) =>
                format!("{step} failed: {e} (error {})", crate::usb_adapters::win32_code(e)),
        }
    );
    match result {
        Ok(mut reboot_required) => {
            drop(set); // the port reset removes the device
            let mut repair_steps = if restarted { vec![RepairStep::Restart] } else { Vec::new() };
            if reboot_required {
                // Windows could not restart the device: the hub looks for
                // it again, then its port is reset, which a driver cannot
                // refuse. Each once; what still needs Windows restarted
                // after that is reported.
                let ladder =
                    bring_up(instance_id, &[RepairStep::Reenumerate, RepairStep::CyclePort], running_on_winusb);
                repair_steps.extend(ladder.tried.iter().map(|t| t.0));
                reboot_required = ladder.fixed_by.is_none();
                if reboot_required {
                    radio_back_on();
                }
            }
            hide_from_safe_removal(instance_id, true);
            let state = driver_state(instance_id)?;
            if state.kind == DriverKind::WinUsb
                && let Some((ref jp, ref mut j)) = journal
            {
                let _ = j.transition(jp, JournalState::Committed);
            }
            tracing::info!(
                "driver: {instance_id} is now on {} ({:?}){}",
                state.driver.service,
                state.kind,
                if reboot_required { ", restart needed" } else { "" }
            );
            Ok(AssignOutcome {
                previous,
                already_winusb: false,
                class_changed,
                reboot_required,
                state,
                disconnected,
                timed_out: false,
                repair_steps,
            })
        }
        Err(failure) => {
            drop(set); // release the device before putting it back
            let rollback = undo_assign(
                instance_id,
                &previous,
                active_pin.as_ref(),
                class_changed,
                guids_before,
                lower_filters_cleared,
            );
            radio_back_on();
            if matches!(rollback, Rollback::NotNeeded | Rollback::Restored)
                && let Some((ref jp, ref mut j)) = journal
            {
                let _ = j.transition(jp, JournalState::Restored);
            }
            tracing::debug!("driver: rollback of {instance_id}: {rollback:?}");
            Err(match failure {
                Failure::ModelNotFound(class) => DriverError::WinUsbModelNotFound { class, rollback },
                Failure::Win32(step, source) => DriverError::Win32 { step, source, rollback },
            })
        }
    }
}

/// Whether `assign_winusb` should switch Windows' Bluetooth radio off before
/// swapping `BTHUSB` -> `WINUSB`.
///
/// `disconnect_through` only enumerates Classic BR/EDR links (it cannot see
/// active BLE HID links such as a Bluetooth mouse). Quiescing the radio
/// whenever this adapter hosts Windows' active Bluetooth radio (or when its
/// local `AdapterPin` enables `quiesce_windows_radio`) guarantees `BTHPORT`
/// cleanly disconnects every Classic and BLE link before `DiInstallDevice`
/// unloads `BTHUSB`.
fn should_quiesce_windows_radio(
    had_classic_connections: bool,
    active_windows_radio: bool,
    force_quiesce: bool,
) -> bool {
    had_classic_connections || active_windows_radio || force_quiesce
}

/// Whether the adapter is already restored and requires no INF reinstall.
/// When a strict machine pin is active, a non-WinUSB driver only counts as
/// already restored when it strictly matches the pin's INF, version, service,
/// and `LowerFilters`.
fn is_already_restored(now: &DriverInfo, strict_pin: bool, pinned_record: Option<&DriverRecord>) -> bool {
    if DriverKind::classify(&now.service, &now.class_name) == DriverKind::WinUsb {
        return false;
    }
    if strict_pin { pinned_record.is_some_and(|pin| pin.matches_strict(now)) } else { true }
}

/// Puts a WinUSB device back on its native driver using any discovered local
/// `adapter_pin.json` and default transactional journal path.
pub fn restore(instance_id: &str, previous: Option<&DriverRecord>) -> Result<RestoreOutcome, DriverError> {
    let opts = RestoreOptions {
        journal_path: DriverJournal::discover_default_path(),
        pin: AdapterPin::discover_for_instance(instance_id),
        trusted_pin_only: false,
    };
    restore_with_options(instance_id, previous, &opts)
}

/// Puts a WinUSB device back on the driver Windows picks for it (see the
/// module documentation), updating the 4-state transactional journal
/// (`RESTORING` -> `RESTORED`). Needs administrator rights; never called from tests.
pub fn restore_with_options(
    instance_id: &str,
    previous: Option<&DriverRecord>,
    opts: &RestoreOptions,
) -> Result<RestoreOutcome, DriverError> {
    if !is_elevated() {
        return Err(DriverError::NotElevated);
    }
    require_usb(instance_id)?;
    let (set, data) = open(instance_id)?;
    let now = set.driver_info(&data);

    let loaded_journal = match opts.journal_path.as_deref() {
        Some(jp) => {
            let res = if opts.trusted_pin_only { DriverJournal::load_trusted(jp) } else { DriverJournal::load(jp) };
            res.map_err(|e| DriverError::Journal(format!("{}: {e}", jp.display())))?
                .filter(|j| j.instance_id.eq_ignore_ascii_case(instance_id))
        }
        None => None,
    };

    let active_pin = opts
        .pin
        .clone()
        .filter(|p| p.matches_instance(instance_id))
        .or_else(|| loaded_journal.as_ref().and_then(|j| j.pin.clone()).filter(|p| p.matches_instance(instance_id)))
        .or_else(|| (!opts.trusted_pin_only).then(|| AdapterPin::discover_for_instance(instance_id)).flatten());

    let strict_pin = active_pin.as_ref().is_some_and(AdapterPin::has_strict_driver_pin);
    let refuse_unpinned = active_pin.as_ref().is_some_and(|p| p.refuse_unpinned_fallback);
    let pinned_record = active_pin.as_ref().filter(|p| p.has_strict_driver_pin()).map(|p| {
        let mut rec = p.to_driver_record();
        if rec.inf_name.is_empty()
            && let Some(resolved) = resolve_pinned_inf_name(p)
        {
            rec.inf_name = resolved;
        }
        rec
    });
    let journal_previous = loaded_journal.as_ref().map(|j| j.previous.clone()).filter(|r| !r.inf_name.is_empty());
    let effective_previous: Option<&DriverRecord> = if let Some(ref pin) = pinned_record {
        Some(pin)
    } else if previous.is_some() {
        previous
    } else {
        journal_previous.as_ref()
    };

    if is_already_restored(&now, strict_pin, pinned_record.as_ref()) {
        tracing::info!(
            "driver: {instance_id} is already on {} {} {}; no reinstall needed",
            now.service,
            now.inf_name,
            now.version
        );
        drop(set);
        hide_from_safe_removal(instance_id, false);
        remove_interface_guid(instance_id);
        let mut state = driver_state(instance_id)?;
        if strict_pin && !state.present {
            tracing::info!(
                "driver: pinned adapter config is intact but device is not present; scanning for hardware changes"
            );
            if rescan_devices(true)
                && let Some(back) = wait_for_driver_up_to(instance_id, Duration::from_secs(5))
            {
                state = back;
            } else if let Ok(refreshed) = driver_state(instance_id) {
                state = refreshed;
            }
        }
        if state.present && (state.problem_code.is_some() || state.status.need_restart) {
            tracing::info!(
                "driver: adapter is present with problem {:?} (need_restart {}); running recovery ladder",
                state.problem_code,
                state.status.need_restart
            );
            let _ = bring_up(
                instance_id,
                &[RepairStep::Enable, RepairStep::Restart, RepairStep::Reenumerate, RepairStep::CyclePort],
                |s| s.present && s.kind != DriverKind::WinUsb && s.problem_code.is_none() && !s.status.need_restart,
            );
            if let Ok(refreshed) = driver_state(instance_id) {
                state = refreshed;
            }
        }
        if has_radio_off_mark(instance_id)
            && state.present
            && state.problem_code.is_none()
            && !state.status.need_restart
            && crate::bt_radios::switch_on_when_back(RADIO_BACK_WAIT)
        {
            mark_radio_off(instance_id, false);
        }
        let matches_previous = effective_previous
            .map(|p| if strict_pin { p.matches_strict(&state.driver) } else { p.is_back(&state.driver) });
        if state.present
            && state.kind != DriverKind::WinUsb
            && state.problem_code.is_none()
            && let Some(ref jp) = opts.journal_path
            && loaded_journal.as_ref().is_some_and(DriverJournal::needs_recovery)
            && let Err(e) = DriverJournal::transition_or_create(
                jp,
                instance_id,
                JournalState::Restored,
                effective_previous.cloned(),
                active_pin.clone(),
            )
        {
            tracing::error!("driver journal: failed to mark RESTORED at {}: {e}", jp.display());
        }
        return Ok(RestoreOutcome {
            already_restored: true,
            reboot_required: state.status.need_restart,
            matches_previous,
            state: Some(state),
        });
    }
    if let Some(ref pin) = active_pin
        && pin.has_strict_driver_pin()
        && !verify_pinned_inf(pin)
    {
        return Err(DriverError::PinnedDriverGuard(format!(
            "{} ({}) missing or unverified in %SystemRoot%\\INF; refusing unpinned fallback",
            pin.pinned_inf, pin.pinned_version
        )));
    }
    if let Some(ref jp) = opts.journal_path {
        DriverJournal::transition_or_create(
            jp,
            instance_id,
            JournalState::Restoring,
            effective_previous.cloned(),
            active_pin.clone(),
        )
        .map_err(|e| DriverError::Journal(format!("{}: {e}", jp.display())))?;
    }
    tracing::info!(
        "driver: restoring {instance_id} from {} {} {} (strict_pin={strict_pin})",
        now.service,
        now.inf_name,
        now.version
    );
    hide_from_safe_removal(instance_id, false);
    let radio_was_switched_off = has_radio_off_mark(instance_id);
    tracing::debug!(
        "driver: now {} {} {} (class {}), record {:?}",
        now.service,
        now.inf_name,
        now.version,
        now.class_guid,
        effective_previous
    );
    let started = Instant::now();
    let expected_version = strict_pin.then(|| active_pin.as_ref().map(|p| p.pinned_version.as_str())).flatten();
    let in_place = match effective_previous.filter(|p| !p.inf_name.is_empty()) {
        Some(p) => reinstall_previous(set, data, p, expected_version),
        None => {
            tracing::info!("driver: no record of the driver before; removing the device");
            InPlace::Failed(set, data)
        }
    };
    let (mut reboot_required, mut state) = match in_place {
        InPlace::Done(mut reboot) => {
            let mut state = wait_for_driver(instance_id);
            if state.is_none() && strict_pin {
                tracing::info!(
                    "driver: pinned adapter not yet present after DiInstallDevice; requesting hardware rescan"
                );
                if rescan_devices(true) {
                    state = wait_for_driver_up_to(instance_id, Duration::from_secs(5));
                }
            }
            let current_or_stored = state.clone().or_else(|| driver_state(instance_id).ok());
            if let Some(p) = effective_previous
                && !p.lower_filters.is_empty()
                && current_or_stored.as_ref().is_some_and(|s| !p.matches_filters(&s.driver))
            {
                tracing::info!("driver: restoring missing LowerFilters {:?} on {instance_id}", p.lower_filters);
                if let Ok((fset, mut fdata)) = open(instance_id) {
                    if let Err(e) = set_lower_filters(&fset, &mut fdata, &p.lower_filters) {
                        tracing::warn!("driver: restoring LowerFilters failed: {:?}", e.describe());
                    } else if locate(instance_id).is_some() && restart_device(&fset, &mut fdata) {
                        reboot = true;
                    }
                    drop(fset);
                    if locate(instance_id).is_some() {
                        state = wait_for_driver(instance_id);
                    }
                }
            }
            if !reboot
                && state.as_ref().is_some_and(|s| s.present && s.kind != DriverKind::WinUsb && s.problem_code.is_some())
            {
                tracing::info!(
                    "driver: adapter came back with problem {:?}; running recovery ladder",
                    state.as_ref().and_then(|s| s.problem_code)
                );
                let ladder = bring_up(
                    instance_id,
                    &[RepairStep::Restart, RepairStep::Reenumerate, RepairStep::CyclePort],
                    |s| s.present && s.kind != DriverKind::WinUsb && s.problem_code.is_none() && !s.status.need_restart,
                );
                if ladder.fixed_by.is_some() {
                    state = driver_state(instance_id).ok().or(state);
                }
            }
            if driver_state(instance_id).is_ok_and(|s| s.kind != DriverKind::WinUsb) {
                remove_interface_guid(instance_id);
            }
            let recorded = state.as_ref().is_some_and(|s| {
                s.kind != DriverKind::WinUsb
                    && effective_previous.is_some_and(|p| {
                        if strict_pin {
                            p.matches_strict(&s.driver)
                        } else {
                            p.service.eq_ignore_ascii_case(&s.driver.service)
                        }
                    })
            });
            if recorded {
                tracing::info!("driver: put back in place in {} ms", started.elapsed().as_millis());
                (reboot, driver_state(instance_id).ok().or(state))
            } else if refuse_unpinned {
                let stored = driver_state(instance_id).ok();
                let stored_matches =
                    stored.as_ref().zip(effective_previous).is_some_and(|(s, p)| p.matches_strict(&s.driver));
                let pin_inf = active_pin.as_ref().map_or("", |p| p.pinned_inf.as_str());
                let pin_ver = active_pin.as_ref().map_or("", |p| p.pinned_version.as_str());
                if stored_matches && state.is_none() {
                    tracing::warn!(
                        "driver: pinned adapter config IS restored on {pin_inf} {pin_ver} (LowerFilters {:?}), but the USB device is not currently present",
                        stored.as_ref().map(|s| &s.driver.lower_filters)
                    );
                } else {
                    tracing::error!(
                        "driver: pinned adapter restore did not land on {pin_inf} {pin_ver} ({:?}); refusing unpinned DiUninstallDevice fallback",
                        stored.as_ref().map(|s| (
                            &s.driver.inf_name,
                            &s.driver.version,
                            &s.driver.lower_filters,
                            s.present,
                            s.problem_code
                        ))
                    );
                }
                (reboot, state.or(stored))
            } else {
                tracing::warn!(
                    "driver: after the install {instance_id} is on {:?}, not the recorded driver; removing the device",
                    state.as_ref().map(|s| s.driver.service.as_str())
                );
                let (set, data) = open(instance_id)?;
                let reboot = uninstall_and_reenumerate(&set, &data, instance_id)?;
                drop(set);
                (reboot, wait_for_driver(instance_id))
            }
        }
        InPlace::Hung => {
            tracing::warn!(
                "driver: installing the previous driver did not finish in {INSTALL_LIMIT:?}: restart needed"
            );
            (true, driver_state(instance_id).ok())
        }
        InPlace::Failed(set, data) => {
            if refuse_unpinned {
                drop(set);
                let pin_inf = active_pin.as_ref().map_or("", |p| p.pinned_inf.as_str());
                let pin_ver = active_pin.as_ref().map_or("", |p| p.pinned_version.as_str());
                return Err(DriverError::PinnedDriverGuard(format!(
                    "in-place reinstall of {pin_inf} ({pin_ver}) failed; refusing unpinned PnP fallback"
                )));
            }
            let reboot = uninstall_and_reenumerate(&set, &data, instance_id)?;
            drop(set);
            (reboot, wait_for_driver(instance_id))
        }
    };
    if reboot_required {
        tracing::info!("driver: Windows asks for a restart; resetting the USB port");
        if let Some(back) = replug(instance_id).filter(|s| s.kind != DriverKind::WinUsb && s.problem_code.is_none()) {
            reboot_required = false;
            remove_interface_guid(instance_id);
            state = driver_state(instance_id).ok().or(Some(back));
        }
    }
    let device_healthy =
        state.as_ref().is_some_and(|s| s.present && s.kind != DriverKind::WinUsb && s.problem_code.is_none());
    if radio_was_switched_off {
        if reboot_required || !device_healthy {
            tracing::info!(
                "driver: Windows' Bluetooth was switched off for WinUSB; keeping radio-off mark until adapter is running"
            );
        } else if crate::bt_radios::switch_on_when_back(RADIO_BACK_WAIT) {
            mark_radio_off(instance_id, false);
        }
    }
    let matches_previous = match (effective_previous, &state) {
        (Some(p), Some(s)) if strict_pin => Some(p.matches_strict(&s.driver)),
        (Some(p), Some(s)) => Some(p.is_back(&s.driver)),
        _ => None,
    };
    let fully_restored = device_healthy && (!strict_pin || matches_previous == Some(true));
    if fully_restored
        && let Some(ref jp) = opts.journal_path
        && let Err(e) = DriverJournal::transition_or_create(
            jp,
            instance_id,
            JournalState::Restored,
            effective_previous.cloned(),
            active_pin.clone(),
        )
    {
        tracing::error!("driver journal: failed to mark RESTORED at {}: {e}", jp.display());
    }
    if let (Some(p), Some(s)) = (effective_previous, &state)
        && p.is_back(&s.driver)
        && p.version != s.driver.version
    {
        tracing::info!("driver: recorded version {}, Windows installed {}", p.version, s.driver.version);
    }
    if let Some(s) = &state {
        tracing::info!(
            "driver: {instance_id} is now on {} {} {} (present {}, problem {:?}, matches the record: {matches_previous:?})",
            s.driver.service,
            s.driver.inf_name,
            s.driver.version,
            s.present,
            s.problem_code
        );
    } else {
        tracing::warn!("driver: {instance_id} did not come back within {RESTORE_WAIT:?}");
    }
    Ok(RestoreOutcome { already_restored: false, reboot_required, state, matches_previous })
}

/// Outcome of inspecting/recovering a transactional WAL driver journal.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum DirtyJournalOutcome {
    /// No journal file exists, or its state is cleanly `RESTORED` (nothing to do).
    Clean(Option<JournalState>),
    /// Dirty journal detected, skipped because `dry_run == true`.
    DirtyDryRun { instance_id: String, state: JournalState },
    /// Dirty journal was recovered via [`restore_with_options`].
    Recovered { instance_id: String, prior_state: JournalState, outcome: RestoreOutcome },
}

/// Boot/startup supervisor entry point: inspects `journal_path` and restores the
/// recorded native Bluetooth driver whenever a crash, force-kill, or power loss
/// left the journal in `PREPARED`, `COMMITTED`, or `RESTORING`.
pub fn restore_dirty_journal(journal_path: &Path, dry_run: bool) -> Result<DirtyJournalOutcome, DriverError> {
    restore_dirty_journal_with_options(journal_path, dry_run, false)
}

/// Inspects `journal_path` and recovers any dirty takeover; when `trusted_pin_only`
/// is `true` (used by `LocalSystem` broker), only the journal's snapshotted pin
/// or server-derived `%ProgramData%\BlueCaster\adapter_pin.json` is consulted.
pub fn restore_dirty_journal_with_options(
    journal_path: &Path,
    dry_run: bool,
    trusted_pin_only: bool,
) -> Result<DirtyJournalOutcome, DriverError> {
    let entry =
        if trusted_pin_only { DriverJournal::load_trusted(journal_path) } else { DriverJournal::load(journal_path) }
            .map_err(|e| DriverError::Journal(format!("cannot read {}: {e}", journal_path.display())))?;
    let Some(entry) = entry else {
        return Ok(DirtyJournalOutcome::Clean(None));
    };
    if !entry.needs_recovery() {
        return Ok(DirtyJournalOutcome::Clean(Some(entry.state)));
    }
    if let Err(reason) = entry.validate_for_restore() {
        return Err(DriverError::Journal(format!(
            "refusing PnP restore for journal {}: {reason}",
            journal_path.display()
        )));
    }
    tracing::warn!(
        "driver journal: dirty takeover detected (state={}, instance={})",
        entry.state.as_str(),
        entry.instance_id
    );
    if dry_run {
        return Ok(DirtyJournalOutcome::DirtyDryRun { instance_id: entry.instance_id, state: entry.state });
    }
    let trusted_pin = if trusted_pin_only {
        match crate::driver_journal::system_adapter_pin_path() {
            Some(p) => AdapterPin::load_trusted_no_reparse(&p)
                .map_err(|e| DriverError::PinnedDriverGuard(format!("{}: {e}", p.display())))?
                .filter(|p| p.matches_instance(&entry.instance_id)),
            None => None,
        }
    } else {
        None
    };
    let opts =
        RestoreOptions {
            journal_path: Some(journal_path.to_path_buf()),
            pin: entry.pin.clone().or(trusted_pin).or_else(|| {
                (!trusted_pin_only).then(|| AdapterPin::discover_for_instance(&entry.instance_id)).flatten()
            }),
            trusted_pin_only,
        };
    let prev = (!entry.previous.inf_name.is_empty()).then_some(&entry.previous);
    let outcome = restore_with_options(&entry.instance_id, prev, &opts)?;
    Ok(DirtyJournalOutcome::Recovered { instance_id: entry.instance_id, prior_state: entry.state, outcome })
}

/// How putting the recorded driver back in place went
enum InPlace {
    /// Installed; whether Windows still asks for a restart
    Done(bool),
    /// DiInstallDevice did not return within INSTALL_LIMIT
    Hung,
    /// Not installed (the device is given back for the removal)
    Failed(DevInfoSet, SP_DEVINFO_DATA),
}

/// Installs the recorded driver on the running device, as `assign_winusb`
/// installs WinUSB.
///
/// Class switch, INF driver lookup (`SPDIT_COMPATDRIVER` fast path with
/// `SPDIT_CLASSDRIVER` fallback), and `SetupDiSetSelectedDriverW` run
/// synchronously BEFORE spawning the timed `DiInstallDevice` thread so that
/// `INSTALL_LIMIT` strictly bounds `DiInstallDevice` + `restart_device` alone
/// and never falsely times out because SetupAPI took time parsing an INF.
fn reinstall_previous(
    set: DevInfoSet,
    mut data: SP_DEVINFO_DATA,
    previous: &DriverRecord,
    expected_version: Option<&str>,
) -> InPlace {
    let inf = match inf_path(&previous.inf_name) {
        Ok(inf) => inf,
        Err(missing) => {
            tracing::info!("driver: the previous driver's INF is gone ({missing}); removing the device");
            return InPlace::Failed(set, data);
        }
    };
    let class = parse_guid(&previous.class_guid);
    wait_for_pending_installs();
    let prepared = prepare_previous(&set, &mut data, &inf, previous, class, expected_version);
    let driver = match prepared {
        Ok(driver) => driver,
        Err(failure) => {
            match failure {
                Failure::ModelNotFound(class) => tracing::info!(
                    "driver: {} offers no model of the record (class {class}); removing the device",
                    previous.inf_name
                ),
                Failure::Win32(step, e) => tracing::warn!(
                    "driver: preparing {} for restore: {step} failed: {e} (error {}); removing the device",
                    previous.inf_name,
                    crate::usb_adapters::win32_code(&e)
                ),
            }
            return InPlace::Failed(set, data);
        }
    };
    let inf_name = previous.inf_name.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let job = SelectedInstallJob(set, data, driver);
    std::thread::spawn(move || {
        let SelectedInstallJob(set, mut data, mut driver) = job;
        let mut result = install_already_selected(&set, &mut data, &mut driver, &inf_name);
        if let Ok(true) = result {
            result = Ok(restart_device(&set, &mut data));
        }
        let _ = tx.send((result, InstallJob(set, data)));
    });
    match rx.recv_timeout(INSTALL_LIMIT) {
        Ok((Ok(reboot), _)) => InPlace::Done(reboot),
        Ok((Err(failure), InstallJob(set, data))) => {
            match failure {
                Failure::ModelNotFound(class) => tracing::info!(
                    "driver: {} offers no model of the record (class {class}); removing the device",
                    previous.inf_name
                ),
                Failure::Win32(step, e) => tracing::warn!(
                    "driver: putting {} back in place: {step} failed: {e} (error {}); removing the device",
                    previous.inf_name,
                    crate::usb_adapters::win32_code(&e)
                ),
            }
            InPlace::Failed(set, data)
        }
        Err(_) => InPlace::Hung,
    }
}

/// Moves the device to the recorded class, looks up the exact driver model in
/// `inf` (preferring `SPDIT_COMPATDRIVER` for fast hardware-ID matching before
/// falling back to `SPDIT_CLASSDRIVER`), verifies any pinned expected driver
/// version, and selects it with `SetupDiSetSelectedDriverW`.
fn prepare_previous(
    set: &DevInfoSet,
    data: &mut SP_DEVINFO_DATA,
    inf: &[u16; 260],
    record: &DriverRecord,
    class: Option<GUID>,
    expected_version: Option<&str>,
) -> Result<SP_DRVINFO_DATA_V2_W, Failure> {
    if let Some(class) = class
        && data.ClassGuid != class
    {
        set_class(set, data, class)?;
    }
    let lookup_started = Instant::now();
    let found = find_driver_prefer_compat(set, data, inf, |section, description| {
        is_recorded_model(record, section, description)
    })?;
    let Some(mut driver) = found else {
        return Err(Failure::ModelNotFound(format_guid(&data.ClassGuid)));
    };
    let ver = format_driver_version(driver.DriverVersion);
    if let Some(want_ver) = expected_version
        && !want_ver.is_empty()
        && ver != want_ver
    {
        tracing::error!(
            "driver: {} resolved version {ver}, expected pinned {want_ver}; refusing restore",
            record.inf_name
        );
        return Err(Failure::ModelNotFound(format_guid(&data.ClassGuid)));
    }
    tracing::info!(
        "driver: selected \"{}\" {} from {} (lookup {} ms)",
        crate::autostart::utf16_string(&driver.Description),
        ver,
        record.inf_name,
        lookup_started.elapsed().as_millis()
    );
    // SAFETY: the driver came from this element's compatible or class driver list.
    unsafe { SetupDiSetSelectedDriverW(set.0, Some(data), Some(&mut driver)) }
        .map_err(step("SetupDiSetSelectedDriver"))?;
    Ok(driver)
}

/// Whether a model of the record's INF is the recorded driver: by install
/// section (Windows records it with its .NT decoration: `Composite.Dev.NT`
/// for the model section `Composite.Dev`), or by description in records
/// without one
fn is_recorded_model(record: &DriverRecord, section: &str, description: &str) -> bool {
    if record.inf_section.is_empty() {
        return !record.description.is_empty() && record.description == description;
    }
    let installed = record.inf_section.to_ascii_lowercase();
    let section = section.to_ascii_lowercase();
    !section.is_empty()
        && (installed == section || installed.strip_prefix(&section).is_some_and(|rest| rest.starts_with(".nt")))
}

/// Moves the device to another setup class (the class driver list holds
/// only drivers of the device's class)
fn set_class(set: &DevInfoSet, data: &mut SP_DEVINFO_DATA, class: GUID) -> Result<(), Failure> {
    tracing::info!("driver: changing the class from {} to {}", format_guid(&data.ClassGuid), format_guid(&class));
    // SAFETY: valid set and element; a list that does not exist is no error.
    let _ = unsafe { SetupDiDestroyDriverInfoList(set.0, Some(data), SPDIT_CLASSDRIVER) };
    let text: Vec<u16> = multi_sz(&[format_guid(&class)]);
    let bytes = u16_bytes(&text[..text.len() - 1]); // one string, one terminator
    // SAFETY: valid set and element; REG_SZ data with its terminator.
    unsafe { SetupDiSetDeviceRegistryPropertyW(set.0, data, SPDRP_CLASSGUID, Some(&bytes)) }
        .map_err(step("changing the device class"))?;
    tracing::debug!("driver: element class now {}", format_guid(&data.ClassGuid));
    Ok(())
}

/// Sets or clears `SPDRP_LOWERFILTERS` (REG_MULTI_SZ) on a device node.
/// Clearing vendor lower filters before installing WinUSB prevents a vendor's
/// Bluetooth filter from attaching below WinUSB; restoring them guarantees the
/// exact original Bluetooth driver stack comes back intact.
fn set_lower_filters(set: &DevInfoSet, data: &mut SP_DEVINFO_DATA, filters: &[String]) -> Result<(), Failure> {
    let bytes = if filters.is_empty() { None } else { Some(u16_bytes(&multi_sz(filters))) };
    tracing::info!("driver: setting LowerFilters to {filters:?}");
    // SAFETY: valid set and element; None deletes the property, Some(&bytes) is REG_MULTI_SZ.
    unsafe { SetupDiSetDeviceRegistryPropertyW(set.0, data, SPDRP_LOWERFILTERS, bytes.as_deref()) }
        .map_err(step("setting LowerFilters"))?;
    Ok(())
}

/// `{...}` as `DriverInfo::class_guid` holds it
fn parse_guid(text: &str) -> Option<GUID> {
    let inner = text.trim().trim_start_matches('{').trim_end_matches('}');
    GUID::try_from(inner).ok()
}

/// As Zadig's library does before installing: lets installs Windows runs
/// already finish first
fn wait_for_pending_installs() {
    let start = Instant::now();
    // SAFETY: no pointers; waits at most the given time.
    let r = unsafe { CMP_WaitNoPendingInstallEvents(PENDING_INSTALL_WAIT_MS) };
    let ms = start.elapsed().as_millis();
    if r != 0 || ms >= 100 {
        tracing::info!("driver: waited {ms} ms for installs Windows was running (result {r})");
    }
}

/// After a restore in place: BlueCaster's GUID out of DeviceInterfaceGUIDs
/// (the removal deletes the whole key; in place it would stay)
fn remove_interface_guid(instance_id: &str) {
    let Ok((set, data)) = open(instance_id) else { return };
    // SAFETY: valid set and element; the existing hardware key.
    let key = unsafe { SetupDiCreateDevRegKeyW(set.0, &data, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, None, PCWSTR::null()) };
    let Ok(key) = key else { return };
    let key = RegKey(key);
    let guids = match key.query(INTERFACE_GUIDS_VALUE) {
        Ok(Some((_, d))) => parse_multi_sz(&d),
        _ => return,
    };
    let rest: Vec<String> = guids.iter().filter(|g| !g.eq_ignore_ascii_case(INTERFACE_GUID)).cloned().collect();
    if rest.len() == guids.len() {
        return;
    }
    let r = if rest.is_empty() {
        key.delete_value(INTERFACE_GUIDS_VALUE).map(|_| ())
    } else {
        key.set(INTERFACE_GUIDS_VALUE, REG_MULTI_SZ, &multi_sz(&rest)).map(|_| ())
    };
    tracing::debug!("driver: BlueCaster's {INTERFACE_GUIDS_VALUE} entry removed: {r:?}");
}

/// A REG_MULTI_SZ value: each string NUL-terminated, then one more NUL
pub fn multi_sz<S: AsRef<str>>(strings: &[S]) -> Vec<u16> {
    let mut out = Vec::new();
    for s in strings {
        out.extend(s.as_ref().encode_utf16());
        out.push(0);
    }
    out.push(0);
    out
}

/// `a.b.c.d` from a driver version packed in 64 bits (SP_DRVINFO_DATA)
pub fn format_driver_version(v: u64) -> String {
    format!("{}.{}.{}.{}", v >> 48, (v >> 32) & 0xFFFF, (v >> 16) & 0xFFFF, v & 0xFFFF)
}

enum Failure {
    ModelNotFound(String),
    Win32(&'static str, windows::core::Error),
}

impl Failure {
    fn describe(&self) -> String {
        match self {
            Failure::ModelNotFound(c) => format!("model not found for class {c}"),
            Failure::Win32(step, e) => format!("{step}: {e}"),
        }
    }
}

fn step(name: &'static str) -> impl FnOnce(windows::core::Error) -> Failure {
    move |e| Failure::Win32(name, e)
}

/// Steps 3 and 4; returns whether Windows asks for a restart
fn install(
    set: &DevInfoSet,
    data: &mut SP_DEVINFO_DATA,
    inf: &[u16; 260],
    class_changed: &mut bool,
) -> Result<bool, Failure> {
    let mut found = find_driver(set, data, inf, is_winusb_model)?;
    if found.is_none() && data.ClassGuid != USB_DEVICE_CLASS {
        // The class driver list may hold only drivers of the device's own
        // class. Move the device to winusb.inf's class first, as
        // installing it would; undone by the rollback if this fails.
        tracing::info!("driver: winusb.inf not offered for class {}", format_guid(&data.ClassGuid));
        set_class(set, data, USB_DEVICE_CLASS)?;
        *class_changed = true;
        found = find_driver(set, data, inf, is_winusb_model)?;
    }
    let Some(mut driver) = found else {
        return Err(Failure::ModelNotFound(format_guid(&data.ClassGuid)));
    };
    install_selected(set, data, &mut driver, "winusb.inf")
}

/// Calls `DiInstallDevice` on an already-selected driver; returns whether Windows
/// asks for a restart.
fn install_already_selected(
    set: &DevInfoSet,
    data: &mut SP_DEVINFO_DATA,
    driver: &mut SP_DRVINFO_DATA_V2_W,
    inf_name: &str,
) -> Result<bool, Failure> {
    tracing::debug!("driver: driver selected ({inf_name}); calling DiInstallDevice");
    let started = Instant::now();
    let mut reboot = BOOL(0);
    // SAFETY: valid set, element and its selected driver; no window (no
    // UI is shown with DIIDFLAG_NOFINISHINSTALLUI).
    unsafe { DiInstallDevice(None, set.0, data, Some(driver), DIIDFLAG_NOFINISHINSTALLUI, Some(&mut reboot)) }
        .map_err(step("DiInstallDevice"))?;
    tracing::info!("driver: installed in {} ms, reboot flag {}", started.elapsed().as_millis(), reboot.as_bool());
    Ok(reboot.as_bool())
}

/// Selects `driver` from the element's class driver list and installs it;
/// returns whether Windows asks for a restart
fn install_selected(
    set: &DevInfoSet,
    data: &mut SP_DEVINFO_DATA,
    driver: &mut SP_DRVINFO_DATA_V2_W,
    inf_name: &str,
) -> Result<bool, Failure> {
    tracing::info!(
        "driver: selected \"{}\" {} from {inf_name}",
        crate::autostart::utf16_string(&driver.Description),
        format_driver_version(driver.DriverVersion)
    );
    // SAFETY: the driver came from this element's class driver list.
    unsafe { SetupDiSetSelectedDriverW(set.0, Some(data), Some(driver)) }.map_err(step("SetupDiSetSelectedDriver"))?;
    install_already_selected(set, data, driver, inf_name)
}

/// Restarts the device (DIF_PROPERTYCHANGE / DICS_PROPCHANGE, as Device
/// Manager and devcon restart do) so that the driver just installed loads.
/// Returns whether Windows still needs a restart for it.
fn restart_device(set: &DevInfoSet, data: &mut SP_DEVINFO_DATA) -> bool {
    restart_device_ran(set, data).unwrap_or(true)
}

/// `restart_device`, None when Windows refused the restart
fn restart_device_ran(set: &DevInfoSet, data: &mut SP_DEVINFO_DATA) -> Option<bool> {
    tracing::debug!("driver: restarting the device (DIF_PROPERTYCHANGE)");
    if let Err(e) = property_change(set, data, DICS_PROPCHANGE) {
        tracing::warn!("driver: restarting the device failed: {e}");
        return None;
    }
    let mut install =
        SP_DEVINSTALL_PARAMS_W { cbSize: size_of::<SP_DEVINSTALL_PARAMS_W>() as u32, ..Default::default() };
    // SAFETY: valid set and element; out structure with its size set.
    if let Err(e) = unsafe { SetupDiGetDeviceInstallParamsW(set.0, Some(data), &mut install) } {
        tracing::warn!("driver: reading the install parameters failed: {e}");
        return Some(true);
    }
    let still = (install.Flags & (DI_NEEDRESTART | DI_NEEDREBOOT)).0 != 0;
    tracing::debug!("driver: install flags after the restart 0x{:08X}", install.Flags.0);
    tracing::info!("driver: device restarted{}", if still { ", Windows still asks for a restart" } else { "" });
    Some(still)
}

/// DIF_PROPERTYCHANGE with `change` for the whole device (all hardware
/// profiles), as Device Manager does: DICS_PROPCHANGE restarts it,
/// DICS_ENABLE enables it
fn property_change(
    set: &DevInfoSet,
    data: &mut SP_DEVINFO_DATA,
    change: SETUP_DI_STATE_CHANGE,
) -> windows::core::Result<()> {
    let params = SP_PROPCHANGE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
            cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
            InstallFunction: DIF_PROPERTYCHANGE,
        },
        StateChange: change,
        Scope: DICS_FLAG_GLOBAL,
        HwProfile: 0,
    };
    // SAFETY: valid set and element; the header starts the parameters,
    // which are passed with their full size.
    unsafe {
        SetupDiSetClassInstallParamsW(
            set.0,
            Some(data),
            Some(&params.ClassInstallHeader),
            size_of::<SP_PROPCHANGE_PARAMS>() as u32,
        )
    }?;
    // SAFETY: valid set and element with its class install parameters.
    unsafe { SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, Some(data)) }
}

/// How long a repair step waits for the device to run before the next
const SETTLE_WAIT: Duration = Duration::from_secs(5);

/// What `repair` did
#[derive(Debug, Clone)]
pub struct RepairOutcome {
    /// The steps run and the one that helped
    pub ladder: LadderOutcome,
    /// The device afterwards
    pub state: DriverState,
}

/// Brings up a device that does not run (or whose new driver is not in
/// effect yet) without a restart of Windows: the steps of `goal` in order,
/// each once, until it runs (see `device_health::RepairGoal`). None of the
/// steps changes the driver, so a repair that does not help leaves the
/// device as it was. Needs administrator rights; changes a real device, so
/// it is never called from tests.
pub fn repair(instance_id: &str, goal: RepairGoal) -> Result<RepairOutcome, DriverError> {
    if !is_elevated() {
        return Err(DriverError::NotElevated);
    }
    require_usb(instance_id)?;
    if locate(instance_id).is_none() {
        return Err(DriverError::DeviceNotFound(instance_id.to_string()));
    }
    let before = driver_state(instance_id)?;
    tracing::info!(
        "driver: repair ({goal:?}) of a device on {} ({:?}), problem {:?}, restart pending {}",
        before.driver.service,
        before.kind,
        before.status.problem,
        before.status.need_restart
    );
    let ladder = if before.status.working() {
        tracing::info!("driver: the device runs already; nothing to repair");
        LadderOutcome::default()
    } else {
        bring_up(instance_id, goal.steps(), |s| s.status.working())
    };
    Ok(RepairOutcome { ladder, state: driver_state(instance_id)? })
}

/// What `move_to_device` did
#[derive(Debug, Clone)]
pub struct MoveOutcome {
    /// The function is back on the driver Windows picks for it (false:
    /// Windows put WinUSB on it again, from a driver package of its own)
    pub function_restored: bool,
    /// Assigning WinUSB to the device itself
    pub assign: AssignOutcome,
}

/// WinUSB on one function of a composite device (`function_id`, a child of
/// `instance_id`) moved to the device itself, which BlueCaster opens (issue
/// #674): the function goes back to the driver Windows picks, then the
/// device gets WinUSB as by `assign_winusb` (with its rollback). A failure
/// in the second step leaves the function on Windows' driver, as Windows
/// set the adapter up. Needs administrator rights; never called from tests.
pub fn move_to_device(instance_id: &str, function_id: &str) -> Result<MoveOutcome, DriverError> {
    if !is_elevated() {
        return Err(DriverError::NotElevated);
    }
    require_usb(instance_id)?;
    require_usb(function_id)?;
    let device = locate(instance_id).ok_or_else(|| DriverError::DeviceNotFound(instance_id.to_string()))?;
    let function = locate(function_id).ok_or_else(|| DriverError::DeviceNotFound(function_id.to_string()))?;
    // Only a function of this very device
    if parent_of(function) != Some(device) {
        tracing::warn!("driver: the function to move is not one of the device's");
        return Err(DriverError::DeviceNotFound(function_id.to_string()));
    }
    let now = driver_state(function_id)?;
    let function_restored = if now.kind == DriverKind::WinUsb {
        tracing::info!("driver: giving the function on WinUSB back to Windows before the device gets WinUSB");
        let back = restore(function_id, None)?;
        let restored = back.state.as_ref().is_some_and(|s| s.kind != DriverKind::WinUsb);
        tracing::info!(
            "driver: the function is now on {:?}",
            back.state.as_ref().map(|s| s.driver.service.as_str()).unwrap_or("-")
        );
        restored
    } else {
        true
    };
    let assign = assign_winusb(instance_id)?;
    Ok(MoveOutcome { function_restored, assign })
}

/// A driver package a tool generated for an adapter
/// (generated_package), checked for removal
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedPackage {
    /// Its name in %SystemRoot%\INF ("oem14.inf")
    pub name: String,
    pub generated: Generated,
    /// The adapter or one of its functions runs on it now
    pub bound: bool,
}

/// What `remove_generated_packages` did with one package
#[derive(Debug, Clone)]
pub struct PackageRemoval {
    pub package: CheckedPackage,
    /// It left the driver store
    pub removed: bool,
    /// Windows' error code when it refused
    pub win32: Option<u32>,
}

/// What `remove_generated_packages` did
#[derive(Debug, Clone)]
pub struct RemovalOutcome {
    pub packages: Vec<PackageRemoval>,
    pub reboot_required: bool,
    /// The adapter afterwards; None if it did not come back in time
    pub state: Option<DriverState>,
}

/// The present devices that run on the installed INF `name`, each with
/// whether it is the adapter `instance_id` or one of its functions.
/// Read-only; no administrator rights needed.
pub fn inf_users(name: &str, instance_id: &str) -> Vec<InfUser> {
    let adapter = locate(instance_id);
    present_devices_on_inf(name)
        .into_iter()
        .map(|devinst| InfUser { adapter: adapter.is_some_and(|a| devinst == a || parent_of(devinst) == Some(a)) })
        .collect()
}

/// [`inf_users`] of several INFs with one pass over the present devices:
/// each name (as given) with its users
pub fn inf_users_of(names: &[String], instance_id: &str) -> Vec<(String, Vec<InfUser>)> {
    if names.is_empty() {
        return Vec::new();
    }
    let adapter = locate(instance_id);
    let on: Vec<(u32, String)> = present_devices_with_infs();
    names
        .iter()
        .map(|name| {
            let users = on
                .iter()
                .filter(|(_, inf)| inf.eq_ignore_ascii_case(name))
                .map(|(devinst, _)| InfUser {
                    adapter: adapter.is_some_and(|a| *devinst == a || parent_of(*devinst) == Some(a)),
                })
                .collect();
            (name.clone(), users)
        })
        .collect()
}

/// The devinsts of the present devices whose driver is the INF `name`
fn present_devices_on_inf(name: &str) -> Vec<u32> {
    present_devices_with_infs().into_iter().filter(|(_, inf)| inf.eq_ignore_ascii_case(name)).map(|(d, _)| d).collect()
}

/// Every present device with the INF its driver came from
fn present_devices_with_infs() -> Vec<(u32, String)> {
    // SAFETY: no class or enumerator, flags as documented; no window.
    let set = match unsafe { SetupDiGetClassDevsW(None, PCWSTR::null(), None, DIGCF_ALLCLASSES | DIGCF_PRESENT) } {
        Ok(set) => DevInfoSet(set),
        Err(e) => {
            tracing::debug!("driver: listing the present devices failed: {e}");
            return Vec::new();
        }
    };
    let mut found = Vec::new();
    for index in 0.. {
        let mut data = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        // SAFETY: valid set; out structure with its size set.
        if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut data) }.is_err() {
            break;
        }
        if let Some(inf) = set.property_string(&data, &DEVPKEY_Device_DriverInfPath) {
            found.push((data.DevInst, inf));
        }
    }
    found
}

/// The installed INF `name` (%SystemRoot%\INF), parsed; None without one
fn installed_inf(name: &str) -> Option<crate::inf::Inf> {
    let path = inf_path(name).ok()?;
    let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
    let data = std::fs::read(String::from_utf16_lossy(&path[..end])).ok()?;
    Some(crate::inf::Inf::parse(&crate::inf::text(&data)))
}

/// Checks each of `names` as generated_package::check_removal does, from
/// the INF on disk and the devices that run on it now, whatever the caller
/// says they are: the first refusal ends it, before anything changed.
/// Read-only.
pub fn check_generated_packages(instance_id: &str, names: &[String]) -> Result<Vec<CheckedPackage>, DriverError> {
    require_usb(instance_id)?;
    let (vid, pid) =
        crate::usb_adapters::parse_vid_pid(instance_id).ok_or_else(|| DriverError::NotUsb(instance_id.to_string()))?;
    let mut checked: Vec<CheckedPackage> = Vec::new();
    for name in names {
        if checked.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
            continue;
        }
        // A name that is no installed third-party INF never reaches the disk
        let (inf, users) = if generated_package::published_name(name) {
            (installed_inf(name), inf_users(name, instance_id))
        } else {
            (None, Vec::new())
        };
        match generated_package::check_removal(name, inf.as_ref(), vid, pid, &users) {
            Ok(generated) => checked.push(CheckedPackage {
                name: name.to_ascii_lowercase(),
                generated,
                bound: users.iter().any(|u| u.adapter),
            }),
            Err(reason) => {
                tracing::warn!(
                    "driver: driver package {name} refused for {vid:04X}:{pid:04X}: {} ({} present device(s) on it)",
                    reason.as_str(),
                    users.len()
                );
                return Err(DriverError::PackageRefused { name: name.clone(), reason });
            }
        }
    }
    Ok(checked)
}

/// Removes the driver packages `names` that a tool generated for the
/// adapter `instance_id` (Zadig's WinUSB package, generated_package): each
/// checked first (`check_generated_packages`; none is removed when one is
/// refused), then taken out of the driver store with DiUninstallDriver,
/// which also reinstalls the devices that ran on it with the best driver
/// left (the check made sure those are the adapter and its functions
/// only). The adapter's hub is enumerated again afterwards. Never a
/// forced removal, never Windows' own INFs. Needs administrator rights;
/// changes the driver store, so it is never called from tests.
pub fn remove_generated_packages(instance_id: &str, names: &[String]) -> Result<RemovalOutcome, DriverError> {
    if !is_elevated() {
        return Err(DriverError::NotElevated);
    }
    require_usb(instance_id)?;
    let Some(device) = locate(instance_id) else {
        return Err(DriverError::DeviceNotFound(instance_id.to_string()));
    };
    let checked = check_generated_packages(instance_id, names)?;
    let hub = parent_of(device);
    wait_for_pending_installs();
    let mut reboot_required = false;
    let mut packages = Vec::new();
    for package in checked {
        let g = &package.generated;
        let what = format!(
            "{} ({} {} for {:04X}:{:04X}{}, {})",
            package.name,
            g.provider,
            g.service.as_str(),
            g.vid,
            g.pid,
            g.interface.map(|i| format!("&MI_{i:02X}")).unwrap_or_default(),
            if package.bound { "in use by the adapter" } else { "not in use" }
        );
        let path = match inf_path(&package.name) {
            Ok(p) => p,
            Err(_) => {
                tracing::info!("driver: driver package {what} is gone already");
                packages.push(PackageRemoval { package, removed: true, win32: None });
                continue;
            }
        };
        let started = Instant::now();
        let mut reboot = BOOL(0);
        // SAFETY: NUL-terminated full path of an installed INF; no window.
        // Flags 0: the package leaves the driver store, its devices are
        // installed again with the best driver left.
        let r =
            unsafe { DiUninstallDriverW(None, PCWSTR(path.as_ptr()), DIUNINSTALLDRIVER_FLAGS(0), Some(&mut reboot)) };
        match r {
            Ok(()) => {
                reboot_required |= reboot.as_bool();
                tracing::info!(
                    "driver: driver package {what} removed in {} ms, reboot flag {}",
                    started.elapsed().as_millis(),
                    reboot.as_bool()
                );
                packages.push(PackageRemoval { package, removed: true, win32: None });
            }
            Err(e) => {
                let code = crate::usb_adapters::win32_code(&e);
                tracing::warn!("driver: removing driver package {what} failed: {e} (error {code})");
                packages.push(PackageRemoval { package, removed: false, win32: Some(code) });
            }
        }
    }
    let rebound = packages.iter().any(|p| p.removed && p.package.bound);
    if packages.iter().any(|p| p.removed) && !hub.is_some_and(reenumerate) && !rescan_devices(false) {
        tracing::warn!("driver: re-enumerating devices failed; replugging the adapter brings it back");
    }
    let state = if rebound { wait_for_driver(instance_id) } else { driver_state(instance_id).ok() };
    if rebound && let Some(s) = &state {
        tracing::info!("driver: the adapter is now on {} ({:?})", s.driver.service, s.kind);
    }
    Ok(RemovalOutcome { packages, reboot_required, state })
}

/// Runs the repair `steps` on a present device until `fixed` says the
/// state is right (device_health::run_ladder: each step once)
fn bring_up(instance_id: &str, steps: &[RepairStep], fixed: fn(&DriverState) -> bool) -> LadderOutcome {
    let outcome = run_ladder(
        steps,
        |step| run_step(instance_id, step, fixed),
        || driver_state(instance_id).is_ok_and(|s| fixed(&s)),
    );
    tracing::info!(
        "driver: repair steps [{}], fixed by {:?}",
        outcome
            .tried
            .iter()
            .map(|(s, ran)| format!("{}{}", s.as_str(), if *ran { "" } else { " (refused)" }))
            .collect::<Vec<_>>()
            .join(", "),
        outcome.fixed_by.map(RepairStep::as_str)
    );
    outcome
}

/// One repair step; false when Windows refused it. Waits up to SETTLE_WAIT
/// for the device to come up after it.
fn run_step(instance_id: &str, step: RepairStep, fixed: fn(&DriverState) -> bool) -> bool {
    let started = Instant::now();
    let ran = match step {
        RepairStep::Enable => open(instance_id).is_ok_and(|(set, mut data)| {
            property_change(&set, &mut data, DICS_ENABLE)
                .inspect_err(|e| tracing::warn!("driver: enabling the device failed: {e}"))
                .is_ok()
        }),
        RepairStep::Restart => {
            open(instance_id).ok().and_then(|(set, mut data)| restart_device_ran(&set, &mut data)).is_some()
        }
        // Retry the installation of the device's subtree: completes an
        // install that waits for a restart where Windows can
        RepairStep::Reenumerate => locate(instance_id)
            .is_some_and(|d| reenumerate_with(d, CM_REENUMERATE_ASYNCHRONOUS | CM_REENUMERATE_RETRY_INSTALLATION)),
        // Waits for the device itself
        RepairStep::CyclePort => replug(instance_id).is_some(),
    };
    if ran && step != RepairStep::CyclePort {
        let wait = Instant::now();
        while wait.elapsed() < SETTLE_WAIT && !driver_state(instance_id).is_ok_and(|s| fixed(&s)) {
            std::thread::sleep(RESTORE_POLL);
        }
    }
    tracing::info!(
        "driver: repair step {} {} after {} ms",
        step.as_str(),
        if ran { "done" } else { "refused" },
        started.elapsed().as_millis()
    );
    ran
}

/// The parent device node (a USB device's hub, a function's device)
fn is_winusb_model(section: &str, _description: &str) -> bool {
    section.eq_ignore_ascii_case(WINUSB_SECTION)
}

/// Tries `SPDIT_COMPATDRIVER` with `DI_ENUMSINGLEINF` first (fast hardware-ID
/// lookup in the single target INF, avoiding slow class-wide enumeration on
/// `Bluetooth` class INFs like vendor `oem*.inf` files), falling back to `SPDIT_CLASSDRIVER`
/// when the INF has no direct hardware-ID match.
fn find_driver_prefer_compat(
    set: &DevInfoSet,
    data: &mut SP_DEVINFO_DATA,
    inf: &[u16; 260],
    wanted: impl Fn(&str, &str) -> bool,
) -> Result<Option<SP_DRVINFO_DATA_V2_W>, Failure> {
    match find_driver_with_mode(set, data, inf, true, &wanted) {
        Ok(Some(driver)) => Ok(Some(driver)),
        Ok(None) => {
            // SAFETY: `set.0` and `data` are valid; destroys any compatible list before fallback.
            let _ = unsafe { SetupDiDestroyDriverInfoList(set.0, Some(data), SPDIT_COMPATDRIVER) };
            tracing::debug!("driver: no compatible match in single INF; falling back to SPDIT_CLASSDRIVER");
            find_driver_with_mode(set, data, inf, false, &wanted)
        }
        Err(e) => {
            // SAFETY: `set.0` and `data` are valid; destroys any compatible list before fallback.
            let _ = unsafe { SetupDiDestroyDriverInfoList(set.0, Some(data), SPDIT_COMPATDRIVER) };
            tracing::debug!(
                "driver: SPDIT_COMPATDRIVER lookup failed ({}); falling back to SPDIT_CLASSDRIVER",
                e.describe()
            );
            find_driver_with_mode(set, data, inf, false, &wanted)
        }
    }
}

/// Step 3: the class driver list from one INF alone (winusb.inf, or the
/// recorded driver's INF for a restore); the first model `wanted` takes by
/// its install section and description
fn find_driver(
    set: &DevInfoSet,
    data: &mut SP_DEVINFO_DATA,
    inf: &[u16; 260],
    wanted: impl Fn(&str, &str) -> bool,
) -> Result<Option<SP_DRVINFO_DATA_V2_W>, Failure> {
    find_driver_with_mode(set, data, inf, false, &wanted)
}

fn find_driver_with_mode(
    set: &DevInfoSet,
    data: &mut SP_DEVINFO_DATA,
    inf: &[u16; 260],
    compat: bool,
    wanted: &impl Fn(&str, &str) -> bool,
) -> Result<Option<SP_DRVINFO_DATA_V2_W>, Failure> {
    let list_type = if compat { SPDIT_COMPATDRIVER } else { SPDIT_CLASSDRIVER };
    let list_name = if compat { "SPDIT_COMPATDRIVER" } else { "SPDIT_CLASSDRIVER" };
    let mut params =
        SP_DEVINSTALL_PARAMS_W { cbSize: size_of::<SP_DEVINSTALL_PARAMS_W>() as u32, ..Default::default() };
    // SAFETY: valid set and element; out structure with its size set.
    unsafe { SetupDiGetDeviceInstallParamsW(set.0, Some(data), &mut params) }
        .map_err(step("SetupDiGetDeviceInstallParams"))?;
    params.Flags |= DI_ENUMSINGLEINF;
    // winusb.inf's models are not ExcludeFromSelect today; harmless if so
    params.FlagsEx |= DI_FLAGSEX_ALLOWEXCLUDEDDRVS;
    params.DriverPath = *inf;
    // SAFETY: as above, with the structure filled in.
    unsafe { SetupDiSetDeviceInstallParamsW(set.0, Some(data), &params) }
        .map_err(step("SetupDiSetDeviceInstallParams"))?;
    let build_started = Instant::now();
    tracing::debug!(
        "driver: building {list_name} list from {} for class {} (flags 0x{:08X}, ex 0x{:08X})",
        crate::autostart::utf16_string(inf),
        format_guid(&data.ClassGuid),
        params.Flags.0,
        params.FlagsEx.0
    );
    // SAFETY: valid set and element.
    unsafe { SetupDiBuildDriverInfoList(set.0, Some(data), list_type) }.map_err(step("SetupDiBuildDriverInfoList"))?;
    tracing::debug!("driver: {list_name} list built in {} ms", build_started.elapsed().as_millis());
    for index in 0.. {
        let mut driver =
            SP_DRVINFO_DATA_V2_W { cbSize: size_of::<SP_DRVINFO_DATA_V2_W>() as u32, ..Default::default() };
        // SAFETY: valid set and element; out structure with its size set.
        if let Err(e) = unsafe { SetupDiEnumDriverInfoW(set.0, Some(data), list_type, index, &mut driver) } {
            if e.code() == ERROR_NO_MORE_ITEMS.to_hresult() {
                break;
            }
            return Err(Failure::Win32("SetupDiEnumDriverInfo", e));
        }
        let section = driver_section(set, data, &driver).unwrap_or_default();
        let description = crate::autostart::utf16_string(&driver.Description);
        tracing::debug!("driver: the INF offers \"{description}\" (section {section:?})");
        if wanted(&section, &description) {
            return Ok(Some(driver));
        }
    }
    tracing::debug!("driver: no wanted model in {list_name} list for class {}", format_guid(&data.ClassGuid));
    Ok(None)
}

/// Install section name of a driver in the list
fn driver_section(set: &DevInfoSet, data: &SP_DEVINFO_DATA, driver: &SP_DRVINFO_DATA_V2_W) -> Option<String> {
    let mut size = 0u32;
    // SAFETY: size query without a buffer.
    let _ = unsafe { SetupDiGetDriverInfoDetailW(set.0, Some(data), driver, None, 0, Some(&mut size)) };
    let size = (size as usize).max(size_of::<SP_DRVINFO_DETAIL_DATA_W>());
    // u64 units keep the structure aligned
    let mut buf = vec![0u64; size.div_ceil(8)];
    let detail = buf.as_mut_ptr().cast::<SP_DRVINFO_DETAIL_DATA_W>();
    // SAFETY: the buffer holds `size` bytes, aligned; cbSize is the fixed
    // structure size, as the API requires.
    unsafe { (*detail).cbSize = size_of::<SP_DRVINFO_DETAIL_DATA_W>() as u32 };
    // SAFETY: buffer of `size` bytes.
    unsafe { SetupDiGetDriverInfoDetailW(set.0, Some(data), driver, Some(detail), size as u32, None) }.ok()?;
    // SAFETY: filled in by the call above.
    Some(crate::autostart::utf16_string(unsafe { &(*detail).SectionName }))
}

/// Adds INTERFACE_GUID to DeviceInterfaceGUIDs in the hardware key
/// (Device Parameters); returns the value as it was, None if absent
fn write_interface_guid(set: &DevInfoSet, data: &SP_DEVINFO_DATA) -> windows::core::Result<Option<Vec<u16>>> {
    // SAFETY: valid set and element; the hardware key of the device
    // (created if missing), no INF section to run.
    let key = RegKey(unsafe {
        SetupDiCreateDevRegKeyW(set.0, data, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, None, PCWSTR::null())
    }?);
    let before = key.query(INTERFACE_GUIDS_VALUE)?.map(|(_, d)| d);
    let mut guids = before.as_deref().map(parse_multi_sz).unwrap_or_default();
    if !guids.iter().any(|g| g.eq_ignore_ascii_case(INTERFACE_GUID)) {
        guids.push(INTERFACE_GUID.to_string());
        key.set(INTERFACE_GUIDS_VALUE, REG_MULTI_SZ, &multi_sz(&guids))?;
        tracing::debug!("driver: {INTERFACE_GUIDS_VALUE} written: {guids:?}");
    } else {
        tracing::debug!("driver: {INTERFACE_GUIDS_VALUE} has BlueCaster's GUID already: {guids:?}");
    }
    Ok(before)
}

fn read_interface_guids(set: &DevInfoSet, data: &SP_DEVINFO_DATA) -> Vec<String> {
    // SAFETY: valid set and element; read access only. Fails (nothing to
    // read) when the device has no hardware key.
    let Ok(key) = (unsafe { SetupDiOpenDevRegKey(set.0, data, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, KEY_READ.0) }) else {
        return Vec::new();
    };
    let key = RegKey(key);
    match key.query(INTERFACE_GUIDS_VALUE) {
        Ok(Some((ty, d))) if ty == REG_MULTI_SZ => parse_multi_sz(&d),
        Ok(Some((_, d))) => vec![crate::autostart::utf16_string(&d)], // REG_SZ written by hand
        _ => Vec::new(),
    }
}

/// After a failed assignment: if the driver is still the one from before
/// (nothing but the interface GUID / LowerFilters changed), put them back as
/// they were; otherwise restore the pinned INF (when configured) or uninstall
/// and re-enumerate as `restore` does.
fn undo_assign(
    instance_id: &str,
    previous: &DriverRecord,
    active_pin: Option<&AdapterPin>,
    class_changed: bool,
    guids_before: Option<Vec<u16>>,
    lower_filters_cleared: bool,
) -> Rollback {
    let (set, mut data) = match open(instance_id) {
        Ok(o) => o,
        Err(e) => {
            tracing::debug!("driver: undo: cannot open {instance_id}: {e}");
            return Rollback::Failed;
        }
    };
    let now = set.driver_info(&data);
    tracing::debug!(
        "driver: undo: now {} {} {}, class changed {class_changed}, same driver as before {}",
        now.service,
        now.inf_name,
        now.version,
        previous.matches(&now)
    );
    if !class_changed && previous.matches(&now) {
        if lower_filters_cleared
            && !previous.lower_filters.is_empty()
            && let Err(e) = set_lower_filters(&set, &mut data, &previous.lower_filters)
        {
            tracing::warn!("driver: undo: restoring LowerFilters failed: {}", e.describe());
        }
        // SAFETY: valid set and element; the existing hardware key.
        let key =
            unsafe { SetupDiCreateDevRegKeyW(set.0, &data, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, None, PCWSTR::null()) };
        match key {
            Ok(key) => {
                let key = RegKey(key);
                let had = guids_before.is_some();
                let r = match guids_before {
                    Some(d) => key.set(INTERFACE_GUIDS_VALUE, REG_MULTI_SZ, &d).map(|_| true),
                    None => key.delete_value(INTERFACE_GUIDS_VALUE),
                };
                tracing::debug!(
                    "driver: undo: {INTERFACE_GUIDS_VALUE} {}: {r:?}",
                    if had { "put back" } else { "removed" }
                );
            }
            Err(e) => tracing::debug!("driver: undo: cannot open the device key: {e}"),
        }
        return Rollback::NotNeeded;
    }
    tracing::warn!("driver: assignment failed half way; putting {instance_id} back");
    if let Some(pin) = active_pin.filter(|p| p.has_strict_driver_pin() && p.refuse_unpinned_fallback) {
        let rec = pin.to_driver_record();
        return match reinstall_previous(set, data, &rec, Some(pin.pinned_version.as_str())) {
            InPlace::Done(_) => {
                if let Ok((fset, mut fdata)) = open(instance_id) {
                    let _ = set_lower_filters(&fset, &mut fdata, &rec.lower_filters);
                    let _ = restart_device(&fset, &mut fdata);
                }
                if wait_for_driver(instance_id).is_some_and(|s| rec.matches_strict(&s.driver)) {
                    Rollback::Restored
                } else {
                    Rollback::Failed
                }
            }
            InPlace::Hung | InPlace::Failed(_, _) => Rollback::Failed,
        };
    }
    match uninstall_and_reenumerate(&set, &data, instance_id) {
        Ok(_) => {
            drop(set);
            if wait_for_driver(instance_id).is_some() { Rollback::Restored } else { Rollback::Failed }
        }
        Err(e) => {
            tracing::error!("driver: putting {instance_id} back failed: {e}");
            Rollback::Failed
        }
    }
}

/// Removes the device and lets Windows find it again; returns whether a
/// restart is needed
fn uninstall_and_reenumerate(set: &DevInfoSet, data: &SP_DEVINFO_DATA, instance_id: &str) -> Result<bool, DriverError> {
    // The parent (the hub port) must be found before the device is gone
    let devnode = locate(instance_id);
    let parent = devnode.and_then(parent_of);
    tracing::debug!("driver: uninstalling {instance_id} (parent devnode {parent:?})");
    if let Some(devnode) = devnode {
        stop_device(devnode);
    }
    let mut reboot = BOOL(0);
    let start = Instant::now();
    // SAFETY: valid set and element; no window, default flags (the driver
    // package stays in the driver store).
    unsafe { DiUninstallDevice(HWND::default(), set.0, data, 0, Some(&mut reboot)) }
        .map_err(DriverError::win32("DiUninstallDevice"))?;
    tracing::info!("driver: uninstalled in {} ms, reboot {}", start.elapsed().as_millis(), reboot.as_bool());
    let start = Instant::now();
    let reenumerated = parent.is_some_and(reenumerate);
    tracing::info!(
        "driver: re-enumeration of the parent requested in {} ms: {reenumerated}",
        start.elapsed().as_millis()
    );
    if !reenumerated {
        // No parent known (the device was not present) or it failed: the
        // whole tree
        if !rescan_devices(false) {
            tracing::warn!("driver: re-enumerating devices failed; replugging the adapter brings it back");
        }
    }
    Ok(reboot.as_bool())
}

/// Takes the running device out before DiUninstallDevice, which otherwise
/// does it inside: done apart, the log shows whether a slow restore (issue
/// #86, MediaTek) is spent stopping the WinUSB stack or in the uninstall
/// itself, and who refuses the removal if anyone does. A refusal is only
/// logged: DiUninstallDevice still runs and asks for a restart if needed.
fn stop_device(devnode: u32) {
    let mut veto = PNP_VETO_TYPE(0);
    let mut name = [0u16; 260];
    let start = Instant::now();
    // SAFETY: a devinst from CM_Locate_DevNode; out pointer and buffer valid
    // for the call. No UI; the device stays removed until it is uninstalled.
    let cr = unsafe {
        CM_Query_And_Remove_SubTreeW(
            devnode,
            Some(&mut veto),
            Some(&mut name),
            CM_REMOVE_UI_NOT_OK | CM_REMOVE_NO_RESTART,
        )
    };
    let ms = start.elapsed().as_millis();
    if cr == CR_SUCCESS {
        tracing::info!("driver: device stopped in {ms} ms");
        return;
    }
    // App and service names are logged; device instance IDs and paths are not
    let name = crate::autostart::utf16_string(&name);
    let by = if name.is_empty() {
        "-"
    } else if name.contains('\\') {
        "a device or file"
    } else {
        name.as_str()
    };
    tracing::info!("driver: stopping the device refused after {ms} ms: CR {}, veto type {}, by {by}", cr.0, veto.0);
}

/// Asks Windows to look for devices under `devinst` again, without waiting:
/// `wait_for_driver` watches for the adapter itself. A synchronous request
/// returns only once the whole subtree is done, which on a composite adapter
/// (MediaTek's, issue #86) is the interfaces, the radio and a node per
/// paired device.
fn reenumerate(devinst: u32) -> bool {
    reenumerate_with(devinst, CM_REENUMERATE_ASYNCHRONOUS)
}

fn reenumerate_with(devinst: u32, flags: CM_REENUMERATE_FLAGS) -> bool {
    // SAFETY: a devinst from CM_Locate_DevNode / CM_Get_Parent.
    let cr = unsafe { CM_Reenumerate_DevNode(devinst, flags) };
    if cr != CR_SUCCESS {
        tracing::debug!("driver: CM_Reenumerate_DevNode({devinst}) returned CR {}", cr.0);
    }
    cr == CR_SUCCESS
}

/// Device Manager's "Scan for hardware changes": the whole device tree
/// enumerated again; `wait` returns only once that is done. A device whose
/// driver was removed leaves Windows' lists then, without a restart (issue
/// #86: the Hi-Fi Cable's output stayed in Sound until a rescan). Needs
/// administrator rights (CR_ACCESS_DENIED otherwise).
pub fn rescan_devices(wait: bool) -> bool {
    let mut root = 0u32;
    // SAFETY: a NULL device ID locates the root of the device tree.
    let cr = unsafe { CM_Locate_DevNodeW(&mut root, PCWSTR::null(), CM_LOCATE_DEVNODE_NORMAL) };
    if cr != CR_SUCCESS {
        tracing::debug!("driver: locating the device tree's root returned CR {}", cr.0);
        return false;
    }
    reenumerate_with(root, if wait { CM_REENUMERATE_SYNCHRONOUS } else { CM_REENUMERATE_ASYNCHRONOUS })
}

/// After a re-enumeration: waits until Windows has installed the device
/// again and returns its state, None if it did not come back in time.
///
/// Only the device itself is waited for, not every install it sets off
/// (issue #86: on a composite adapter, such as MediaTek's, the interfaces,
/// the radio and a device node per paired device follow it, and waiting
/// for all of them took most of the restore's time).
fn wait_for_driver(instance_id: &str) -> Option<DriverState> {
    wait_for_driver_up_to(instance_id, RESTORE_WAIT)
}

fn wait_for_driver_up_to(instance_id: &str, limit: Duration) -> Option<DriverState> {
    let start = Instant::now();
    let mut problem_since: Option<Instant> = None;
    loop {
        // A device back without a driver (problem 28) may only be waiting
        // for its install to start, so that is accepted only at the end
        if let Ok(state) = driver_state(instance_id)
            && state.present
            && state.kind != DriverKind::None
        {
            match state.problem_code {
                None => {
                    tracing::info!("driver: back after {} ms", start.elapsed().as_millis());
                    return Some(state);
                }
                // A problem may only last while the driver starts; one that
                // stays is the answer (Code 31: Windows runs another radio)
                Some(code) => {
                    let since = *problem_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= PROBLEM_SETTLE {
                        tracing::info!(
                            "driver: back after {} ms with problem code {code}",
                            start.elapsed().as_millis()
                        );
                        return Some(state);
                    }
                }
            }
        } else {
            problem_since = None;
        }
        if start.elapsed() >= limit {
            let last = driver_state(instance_id);
            tracing::debug!("driver: waited {:?} for {instance_id}; last state {last:?}", start.elapsed());
            return last.ok().filter(|s| s.present);
        }
        std::thread::sleep(RESTORE_POLL);
    }
}

/// Whether Windows lists the device under "Safely Remove Hardware". An
/// adapter on WinUSB is listed (a removable USB device whose driver does
/// not say that pulling it out is fine, as Windows' Bluetooth driver does),
/// with an Eject entry that only takes the adapter away from BlueCaster
/// (issue #86). `hide` takes it off the list, `!hide` leaves it to Windows
/// again. Best effort: the list is all that depends on it.
fn hide_from_safe_removal(instance_id: &str, hide: bool) {
    let Some(devinst) = locate(instance_id) else { return };
    // DEVPROP_FALSE: safe removal not required. No value (type empty)
    // deletes the property.
    let (ty, value): (_, Option<&[u8]>) =
        if hide { (DEVPROP_TYPE_BOOLEAN, Some(&[0])) } else { (DEVPROP_TYPE_EMPTY, None) };
    // SAFETY: valid devinst, a key constant and a buffer of the type's size.
    let cr = unsafe { CM_Set_DevNode_PropertyW(devinst, &DEVPKEY_Device_SafeRemovalRequiredOverride, ty, value, 0) };
    tracing::debug!("driver: safe removal override {}: {}", if hide { "set" } else { "removed" }, cr.0);
}

/// Marks (or unmarks) in the device's hardware key that the switch to WinUSB
/// turned Windows' Bluetooth off, so that the restore turns it on again
fn mark_radio_off(instance_id: &str, marked: bool) {
    let Ok((set, data)) = open(instance_id) else { return };
    // SAFETY: valid set and element; the hardware key (created if missing).
    let key = unsafe { SetupDiCreateDevRegKeyW(set.0, &data, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, None, PCWSTR::null()) };
    let Ok(key) = key else { return };
    let key = RegKey(key);
    let r = if marked {
        key.set(RADIO_OFF_VALUE, REG_DWORD, &[1, 0])
    } else {
        key.delete_value(RADIO_OFF_VALUE).map(|_| ())
    };
    tracing::debug!("driver: {RADIO_OFF_VALUE} {}: {r:?}", if marked { "set" } else { "removed" });
}

/// Whether the switch to WinUSB turned Windows' Bluetooth off (non-destructive check)
fn has_radio_off_mark(instance_id: &str) -> bool {
    let Ok((set, data)) = open(instance_id) else { return false };
    // SAFETY: valid set and element; read access only.
    unsafe { SetupDiOpenDevRegKey(set.0, &data, DICS_FLAG_GLOBAL.0, 0, DIREG_DEV, KEY_READ.0) }
        .ok()
        .map(RegKey)
        .is_some_and(|key| matches!(key.query(RADIO_OFF_VALUE), Ok(Some(_))))
}

/// Resets the adapter's USB port (IOCTL_USB_HUB_CYCLE_PORT), which Windows
/// handles as unplugging and plugging the adapter in again. A driver that
/// would not stop for a reinstall (Windows' Bluetooth with a device
/// connected) cannot refuse that, so the driver just installed loads
/// without a restart of Windows. Returns the state once the device is back.
fn replug(instance_id: &str) -> Option<DriverState> {
    let devinst = locate(instance_id)?;
    let Some((hub, port)) = hub_port(devinst) else {
        tracing::info!("driver: no USB hub port found for the adapter; cannot reset it");
        return None;
    };
    // SAFETY: NUL-terminated interface path; the hub's IOCTLs need write
    // access (administrator rights).
    let handle = unsafe {
        CreateFileW(
            PCWSTR(hub.as_ptr()),
            GENERIC_WRITE.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            None,
        )
    };
    let handle = match handle {
        Ok(h) => OwnedHandle(h),
        Err(e) => {
            tracing::warn!("driver: cannot open the USB hub: {e}");
            return None;
        }
    };
    let mut params = USB_CYCLE_PORT_PARAMS { ConnectionIndex: port, StatusReturned: 0 };
    let mut returned = 0u32;
    let size = size_of::<USB_CYCLE_PORT_PARAMS>() as u32;
    let started = Instant::now();
    // SAFETY: valid handle; the parameters are both input and output, with
    // their size passed.
    let r = unsafe {
        DeviceIoControl(
            handle.0,
            IOCTL_USB_HUB_CYCLE_PORT,
            Some(std::ptr::from_ref(&params).cast()),
            size,
            Some(std::ptr::from_mut(&mut params).cast()),
            size,
            Some(&mut returned),
            None,
        )
    };
    drop(handle);
    let status = params.StatusReturned;
    if let Err(e) = r {
        tracing::warn!("driver: resetting USB port {port} failed: {e} (status {status})");
        return None;
    }
    tracing::info!("driver: USB port {port} reset (status {status}); waiting for the adapter");
    // The adapter leaves first; the state before that is the old one
    while locate(instance_id).is_some() && started.elapsed() < REPLUG_GONE_WAIT {
        std::thread::sleep(Duration::from_millis(100));
    }
    tracing::debug!(
        "driver: adapter {} after {} ms",
        if locate(instance_id).is_some() { "still listed" } else { "gone" },
        started.elapsed().as_millis()
    );
    wait_for_driver(instance_id)
}

/// The interface path of the USB hub the device is plugged into (NUL
/// included) and the port number. A composite adapter's interface sits
/// below its USB device, so the tree is walked up to the hub.
fn hub_port(devinst: u32) -> Option<(Vec<u16>, u32)> {
    let mut dev = devinst;
    for _ in 0..4 {
        let parent = parent_of(dev)?;
        if let Some(path) = hub_interface(parent) {
            // A USB device's address is its port number on the hub
            let mut ty = DEVPROPTYPE::default();
            let mut buf = [0u8; 4];
            let mut size = 4u32;
            // SAFETY: valid key, out type and a buffer of the size passed.
            let cr = unsafe {
                CM_Get_DevNode_PropertyW(dev, &DEVPKEY_Device_Address, &mut ty, Some(buf.as_mut_ptr()), &mut size, 0)
            };
            if cr != CR_SUCCESS || ty != DEVPROP_TYPE_UINT32 {
                tracing::debug!("driver: no port number (CR {}, type {})", cr.0, ty.0);
                return None;
            }
            return Some((path, u32::from_le_bytes(buf)));
        }
        dev = parent;
    }
    None
}

/// The first USB hub interface of a device node, None if it is no hub
fn hub_interface(devinst: u32) -> Option<Vec<u16>> {
    let mut id = [0u16; 512];
    // SAFETY: valid devinst; the buffer length is passed.
    if unsafe { CM_Get_Device_IDW(devinst, &mut id, 0) } != CR_SUCCESS {
        return None;
    }
    let mut len = 0u32;
    // SAFETY: NUL-terminated ID that lives for the call; out pointer.
    let cr = unsafe {
        CM_Get_Device_Interface_List_SizeW(
            &mut len,
            &GUID_DEVINTERFACE_USB_HUB,
            PCWSTR(id.as_ptr()),
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if cr != CR_SUCCESS || len <= 1 {
        return None;
    }
    let mut list = vec![0u16; len as usize];
    // SAFETY: as above, with a buffer of the size Windows gave.
    let cr = unsafe {
        CM_Get_Device_Interface_ListW(
            &GUID_DEVINTERFACE_USB_HUB,
            PCWSTR(id.as_ptr()),
            &mut list,
            CM_GET_DEVICE_INTERFACE_LIST_PRESENT,
        )
    };
    if cr != CR_SUCCESS {
        return None;
    }
    let end = list.iter().position(|&c| c == 0)?;
    if end == 0 {
        return None;
    }
    list.truncate(end + 1);
    Some(list)
}

/// Present on WinUSB and working: the switch is done
fn running_on_winusb(state: &DriverState) -> bool {
    state.present && state.kind == DriverKind::WinUsb && state.problem_code.is_none() && !state.status.need_restart
}

fn open(instance_id: &str) -> Result<(DevInfoSet, SP_DEVINFO_DATA), DriverError> {
    DevInfoSet::open(instance_id).map_err(|e| {
        tracing::debug!(
            "driver: SetupDiOpenDeviceInfo({instance_id}): {e} (error {})",
            crate::usb_adapters::win32_code(&e)
        );
        if e.code() == ERROR_NO_SUCH_DEVINST.to_hresult() || e.code() == ERROR_INVALID_DEVINST_NAME.to_hresult() {
            DriverError::DeviceNotFound(instance_id.to_string())
        } else {
            DriverError::Win32 { step: "SetupDiOpenDeviceInfo", source: e, rollback: Rollback::NotNeeded }
        }
    })
}

/// Only USB devices: a guard against an instance ID of anything else
/// (a PCI controller, a system device) reaching the install code
fn require_usb(instance_id: &str) -> Result<(), DriverError> {
    if instance_id.len() > 4 && instance_id[..4].eq_ignore_ascii_case("USB\\") {
        Ok(())
    } else {
        Err(DriverError::NotUsb(instance_id.to_string()))
    }
}

/// `%SystemRoot%\INF\<name>` as SP_DEVINSTALL_PARAMS.DriverPath wants it;
/// the error names what is missing
fn inf_path(name: &str) -> Result<[u16; 260], String> {
    if name.is_empty() || name.contains(['\\', '/', ':']) {
        return Err(format!("not an INF name: {name:?}"));
    }
    let mut dir = [0u16; 260];
    // SAFETY: the buffer length is passed.
    let n = unsafe { GetWindowsDirectoryW(Some(&mut dir)) } as usize;
    if n == 0 || n >= dir.len() {
        return Err("%SystemRoot% not found".into());
    }
    let path = format!(r"{}\INF\{name}", String::from_utf16_lossy(&dir[..n]));
    if !std::path::Path::new(&path).is_file() {
        return Err(path);
    }
    let mut out = [0u16; 260];
    let units: Vec<u16> = path.encode_utf16().collect();
    if units.len() >= out.len() {
        return Err(path);
    }
    out[..units.len()].copy_from_slice(&units);
    Ok(out)
}

fn u16_bytes(data: &[u16]) -> Vec<u8> {
    data.iter().flat_map(|u| u.to_le_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_sz_layout() {
        let v = multi_sz(&[INTERFACE_GUID]);
        assert_eq!(v.len(), INTERFACE_GUID.len() + 2);
        assert_eq!(&v[v.len() - 2..], &[0, 0]);
        assert_eq!(parse_multi_sz(&v), [INTERFACE_GUID]);
        let two = multi_sz(&["{A}", "{B}"]);
        assert_eq!(String::from_utf16(&two).unwrap(), "{A}\0{B}\0\0");
        assert_eq!(multi_sz::<&str>(&[]), [0]);
    }

    #[test]
    fn interface_guid_is_well_formed() {
        let inner = INTERFACE_GUID.trim_start_matches('{').trim_end_matches('}');
        let g = GUID::try_from(inner).expect("valid GUID");
        assert_eq!(format_guid(&g), INTERFACE_GUID);
    }

    #[test]
    fn driver_version_unpacks() {
        let v = (10u64 << 48) | (26100u64 << 16) | 9444; // 10.0.26100.9444
        assert_eq!(format_driver_version(v), "10.0.26100.9444");
    }

    #[test]
    fn classify_drivers() {
        assert_eq!(DriverKind::classify("WINUSB", "USBDevice"), DriverKind::WinUsb);
        assert_eq!(DriverKind::classify("WinUSB", "Bluetooth"), DriverKind::WinUsb);
        assert_eq!(DriverKind::classify("BTHUSB", "Bluetooth"), DriverKind::Bluetooth);
        assert_eq!(DriverKind::classify("ibtusb", "Bluetooth"), DriverKind::Bluetooth);
        assert_eq!(DriverKind::classify("usbccgp", "USB"), DriverKind::Other);
        assert_eq!(DriverKind::classify("", ""), DriverKind::None);
    }

    #[test]
    fn filters_in_one_line() {
        assert_eq!(DriverInfo::default().filters_text(), "");
        let info = DriverInfo {
            lower_filters: vec!["RtkBtFilter".into()],
            class_upper_filters: vec!["a".into(), "b".into()],
            ..Default::default()
        };
        assert_eq!(info.filters_text(), "lower filters RtkBtFilter; class upper filters a b");
    }

    #[test]
    fn record_matching() {
        let info = DriverInfo {
            service: "BTHUSB".into(),
            inf_name: "bth.inf".into(),
            version: "10.0.26100.1".into(),
            class_name: "Bluetooth".into(),
            ..Default::default()
        };
        let rec = DriverRecord::from_info(&info);
        assert!(rec.matches(&info));
        assert!(rec.matches(&DriverInfo { inf_name: "BTH.INF".into(), service: "bthusb".into(), ..info.clone() }));
        assert!(!rec.matches(&DriverInfo { version: "10.0.26100.2".into(), ..info.clone() }));
        assert!(!rec.matches(&DriverInfo { service: "WINUSB".into(), inf_name: "winusb.inf".into(), ..info.clone() }));
        // Windows Update replaced the inbox INF while the adapter was on WinUSB
        assert!(rec.is_back(&DriverInfo { version: "10.0.26100.2".into(), ..info.clone() }));
        assert!(!rec.is_back(&DriverInfo { service: "WINUSB".into(), inf_name: "winusb.inf".into(), ..info.clone() }));
        assert!(!rec.is_back(&DriverInfo { inf_name: "oem12.inf".into(), ..info }));
    }

    #[test]
    fn pinned_driver_strict_matching_and_quiesce_policy() {
        let pin = AdapterPin {
            schema_version: 1,
            instance_id: r"USB\VID_8087&PID_0029\00000001".into(),
            vid_pid_prefix: r"USB\VID_8087&PID_0029\".into(),
            label: "Example Wireless".into(),
            pinned_inf: "oem99.inf".into(),
            pinned_section: "vendor_bt".into(),
            pinned_version: "1.2.3.4".into(),
            pinned_service: "BTHUSB".into(),
            pinned_provider: "Example Vendor".into(),
            pinned_description: "Example Wireless Bluetooth".into(),
            pinned_class_guid: "{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}".into(),
            pinned_lower_filters: vec!["vendorflt".into()],
            refuse_unpinned_fallback: true,
            quiesce_windows_radio: true,
        };
        assert!(pin.matches_instance(r"USB\VID_8087&PID_0029\00000001"));
        assert!(pin.matches_instance(r"usb\vid_8087&pid_0029\2"));
        assert!(!pin.matches_instance(r"USB\VID_8087&PID_0032\1"));
        assert!(!pin.matches_instance(r"USB\VID_8087&PID_0029\"));

        let rec = pin.to_driver_record();
        let exact = DriverInfo {
            service: "BTHUSB".into(),
            inf_name: "oem99.inf".into(),
            inf_section: "vendor_bt".into(),
            version: "1.2.3.4".into(),
            provider: "Example Vendor".into(),
            description: "Example Wireless Bluetooth".into(),
            class_name: "Bluetooth".into(),
            class_guid: "{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}".into(),
            lower_filters: vec!["vendorflt".into()],
            ..Default::default()
        };
        assert!(rec.matches_strict(&exact));
        assert!(!rec.matches_strict(&DriverInfo { version: "9.9.9.9".into(), ..exact.clone() }));
        assert!(!rec.matches_strict(&DriverInfo { inf_name: "oem88.inf".into(), ..exact.clone() }));
        assert!(!rec.matches_strict(&DriverInfo { lower_filters: vec![], ..exact.clone() }));

        assert!(is_already_restored(&exact, true, Some(&rec)));
        assert!(!is_already_restored(&DriverInfo { service: "WINUSB".into(), ..exact.clone() }, true, Some(&rec)));
        assert!(!is_already_restored(&DriverInfo { version: "9.9.9.9".into(), ..exact.clone() }, true, Some(&rec)));
        assert!(!is_already_restored(&DriverInfo { lower_filters: vec![], ..exact }, true, Some(&rec)));

        // Always quiesce active Windows radio or pin-forced quiesce even when
        // zero Classic devices are connected (BLE HID mice are invisible to
        // BluetoothFindFirstDevice).
        assert!(should_quiesce_windows_radio(false, true, false));
        assert!(should_quiesce_windows_radio(false, false, true));
        assert!(should_quiesce_windows_radio(true, false, false));
        assert!(!should_quiesce_windows_radio(false, false, false));
    }

    #[test]
    fn recorded_model_by_section_or_description() {
        let record = DriverRecord {
            inf_name: "usb.inf".into(),
            inf_section: "Composite.Dev.NT".into(),
            description: "USB Composite Device".into(),
            ..Default::default()
        };
        assert!(is_recorded_model(&record, "Composite.Dev", "anything"));
        assert!(is_recorded_model(&record, "composite.dev.nt", ""));
        assert!(!is_recorded_model(&record, "Composite.DevX", "USB Composite Device"));
        assert!(!is_recorded_model(&record, "Composite", "USB Composite Device"));
        assert!(!is_recorded_model(&record, "", "USB Composite Device"));
        // Records from before the section was kept
        let old = DriverRecord { inf_section: String::new(), ..record };
        assert!(is_recorded_model(&old, "Composite.Dev", "USB Composite Device"));
        assert!(!is_recorded_model(&old, "Composite.Dev", "USB Generic Parent"));
        assert!(!is_recorded_model(&DriverRecord::default(), "Composite.Dev", ""));
    }

    #[test]
    fn errors_tell_their_step_code_and_rollback() {
        let e = DriverError::Win32 {
            step: "DiInstallDevice",
            source: windows::core::Error::from_hresult(windows::core::HRESULT(0x8007_0005_u32 as i32)),
            rollback: Rollback::Restored,
        };
        assert_eq!(
            (e.step(), e.win32_code(), e.rollback()),
            (Some("DiInstallDevice"), Some(5), Some(Rollback::Restored))
        );
        // A SetupAPI error keeps its own value
        let e = DriverError::Win32 {
            step: "DiInstallDevice",
            source: windows::core::Error::from_hresult(windows::core::HRESULT(0xE000_0248_u32 as i32)),
            rollback: Rollback::NotNeeded,
        };
        assert_eq!(e.win32_code(), Some(0xE000_0248));
        let e = DriverError::WinUsbModelNotFound { class: "{X}".into(), rollback: Rollback::Failed };
        assert_eq!((e.step(), e.win32_code(), e.rollback()), (None, None, Some(Rollback::Failed)));
        assert_eq!(DriverError::NotElevated.rollback(), None);
        assert_eq!(Rollback::NotNeeded.as_str(), "not_needed");
    }

    #[test]
    fn class_guids_parse() {
        assert_eq!(parse_guid("{88BAE032-5A81-49F0-BC3D-A4FF138216D6}"), Some(USB_DEVICE_CLASS));
        assert_eq!(parse_guid("88bae032-5a81-49f0-bc3d-a4ff138216d6"), Some(USB_DEVICE_CLASS));
        assert_eq!(parse_guid(""), None);
    }

    #[test]
    fn inf_names_only() {
        assert!(inf_path("usb.inf").is_ok());
        assert!(inf_path("").is_err());
        assert!(inf_path(r"..\system32\x.inf").is_err());
        assert!(inf_path("C:x.inf").is_err());
        assert!(inf_path("oem99999.inf").is_err());
    }

    #[test]
    fn only_usb_instance_ids_pass_the_guard() {
        assert!(require_usb(r"USB\VID_0BDA&PID_8771\00E04C239987").is_ok());
        assert!(require_usb(r"usb\vid_0bda&pid_8771\1").is_ok());
        assert!(matches!(require_usb(r"PCI\VEN_8086&DEV_A0F0\3"), Err(DriverError::NotUsb(_))));
        assert!(matches!(require_usb("USB\\"), Err(DriverError::NotUsb(_))));
    }

    #[test]
    fn winusb_inf_is_found() {
        let p = inf_path("winusb.inf").expect("winusb.inf ships with Windows 8 and later");
        let s = crate::autostart::utf16_string(&p);
        assert!(s.to_ascii_lowercase().ends_with(r"\inf\winusb.inf"), "{s}");
    }

    #[test]
    fn unknown_device_is_not_found() {
        assert!(matches!(driver_state(r"USB\VID_FFFF&PID_FFFF\BLUECASTER_TEST"), Err(DriverError::DeviceNotFound(_))));
    }

    #[test]
    fn restore_dirty_journal_refuses_non_usb_and_non_bluetooth_targets() {
        let dir = std::env::temp_dir().join(format!("bluecaster-restore-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let jpath = dir.join(crate::driver_journal::DEFAULT_JOURNAL_FILE);

        let crafted_pci = DriverJournal {
            schema_version: 1,
            state: JournalState::Committed,
            instance_id: r"PCI\VEN_10DE&DEV_249C\4&1234&0&0000".into(),
            owner_pid: 1,
            updated_unix_secs: 1,
            previous: DriverRecord::default(),
            pin: None,
            already_winusb: false,
        };
        crafted_pci.save_atomic(&jpath).unwrap();
        let err = restore_dirty_journal(&jpath, false).unwrap_err();
        assert!(matches!(err, DriverError::Journal(_)), "expected Journal refusal, got {err:?}");

        let crafted_storage = DriverJournal {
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
        crafted_storage.save_atomic(&jpath).unwrap();
        let err2 = restore_dirty_journal(&jpath, false).unwrap_err();
        assert!(matches!(err2, DriverError::Journal(_)), "expected Journal refusal, got {err2:?}");

        // Crafted empty-metadata entry on an unknown USB VID:PID MUST also be refused
        let crafted_empty = DriverJournal {
            schema_version: 1,
            state: JournalState::Committed,
            instance_id: r"USB\VID_0781&PID_5583\0001".into(),
            owner_pid: 1,
            updated_unix_secs: 1,
            previous: DriverRecord::default(),
            pin: None,
            already_winusb: false,
        };
        crafted_empty.save_atomic(&jpath).unwrap();
        let err3 = restore_dirty_journal(&jpath, false).unwrap_err();
        assert!(matches!(err3, DriverError::Journal(_)), "expected Journal refusal for empty metadata, got {err3:?}");

        // Default assign options enforce mandatory boot recovery preflight & fail-closed untested policy
        let defaults = AssignOptions::default();
        assert!(!defaults.skip_recovery_check);
        assert!(!defaults.policy.allow_untested);
        assert!(!defaults.policy.allow_experimental);
        assert!(!defaults.policy.force_unsupported);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Read-only: the driver state of every present USB device that looks
    /// like Bluetooth
    #[test]
    fn driver_state_of_present_devices() {
        for d in crate::usb_adapters::enumerate(false).unwrap().iter().filter(|d| d.looks_like_bluetooth()) {
            let s = driver_state(&d.instance_id).unwrap();
            assert!(s.present);
            assert_eq!(s.driver, d.driver);
            eprintln!(
                "{} -> {:?} {:?} guids={:?} bluecaster={}",
                s.instance_id,
                s.kind,
                s.driver,
                s.interface_guids,
                s.has_bluecaster_interface()
            );
        }
    }
}
