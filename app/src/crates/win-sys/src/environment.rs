//! What Windows knows about the PC around the adapter, for the diagnostics'
//! [Environment] section (bluecaster_core::environment): the Windows
//! version, uptime and the last wake from sleep, the power plan's USB
//! setting and fast startup, the adapter's own power settings, where USB
//! devices sit (their hub), the security products registered with Windows
//! Security, and what an old A2DP Windows Bridge left in the registry.
//!
//! Everything here only reads: no setting, device or registry value is
//! changed, nothing asks for elevation or shows a prompt. Each call is
//! small and returns plain data; deciding what it means is the core's.
//! Values that identify the PC or the user (addresses, serial numbers,
//! names) are never read out of the registry here, only the DWORDs and
//! product names listed.

use std::time::Duration;

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT, CM_Get_Device_ID_List_SizeW, CM_Get_Device_ID_ListW,
    CM_Open_DevNode_Key, CM_REGISTRY_HARDWARE, CR_SUCCESS, RegDisposition_OpenExisting,
};
use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HLOCAL, LocalFree, WIN32_ERROR};
use windows::Win32::System::Power::{
    CallNtPowerInformation, GetPwrCapabilities, GetSystemPowerStatus, LastSleepTime, LastWakeTime,
    POWER_INFORMATION_LEVEL, PowerGetActiveScheme, PowerReadACValueIndex, PowerReadDCValueIndex,
    SYSTEM_POWER_CAPABILITIES, SYSTEM_POWER_STATUS,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY, REG_SAM_FLAGS,
    RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegOpenKeyExW,
};
use windows::Win32::System::SystemInformation::{GetTickCount64, IMAGE_FILE_MACHINE};
use windows::Win32::System::Threading::{GetCurrentProcess, IsWow64Process2};
use windows::core::{GUID, HSTRING, PCWSTR};

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Which registry hive a value is read from
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hive {
    /// HKEY_LOCAL_MACHINE
    Machine,
    /// HKEY_CURRENT_USER (the account the process runs as)
    User,
}

impl Hive {
    fn key(self) -> HKEY {
        match self {
            Hive::Machine => HKEY_LOCAL_MACHINE,
            Hive::User => HKEY_CURRENT_USER,
        }
    }
}

/// A registry value as it could be read
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegValue<T> {
    Value(T),
    /// The key or the value does not exist
    Missing,
    /// Windows refused to read it (access denied, or another error code)
    Unreadable(u32),
}

impl<T: Copy> RegValue<T> {
    pub fn value(self) -> Option<T> {
        match self {
            RegValue::Value(v) => Some(v),
            _ => None,
        }
    }
}

fn reg_error<T>(err: WIN32_ERROR) -> RegValue<T> {
    if err == ERROR_FILE_NOT_FOUND || err.0 == 3 {
        // ERROR_PATH_NOT_FOUND (3): a key above it is missing
        RegValue::Missing
    } else {
        RegValue::Unreadable(err.0)
    }
}

/// A REG_DWORD value (64-bit view)
pub fn reg_dword(hive: Hive, key: &str, name: &str) -> RegValue<u32> {
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: NUL-terminated key and value names; the buffer is a u32 and
    // its size is passed.
    let err = unsafe {
        RegGetValueW(
            hive.key(),
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut data).cast()),
            Some(&mut size),
        )
    };
    if err == ERROR_SUCCESS { RegValue::Value(data) } else { reg_error(err) }
}

/// A REG_SZ value (64-bit view), at most 512 characters
pub fn reg_string(hive: Hive, key: &str, name: &str) -> RegValue<()> {
    reg_string_value(hive, key, name).map_or_else(reg_error, |_| RegValue::Value(()))
}

/// A REG_SZ value's text (64-bit view), at most 512 characters
pub fn reg_text(hive: Hive, key: &str, name: &str) -> Option<String> {
    reg_string_value(hive, key, name).ok()
}

fn reg_string_value(hive: Hive, key: &str, name: &str) -> Result<String, WIN32_ERROR> {
    let mut buf = [0u16; 512];
    let mut size = std::mem::size_of_val(&buf) as u32;
    // SAFETY: NUL-terminated names; the buffer and its size in bytes.
    let err = unsafe {
        RegGetValueW(
            hive.key(),
            &HSTRING::from(key),
            &HSTRING::from(name),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    };
    if err != ERROR_SUCCESS {
        return Err(err);
    }
    Ok(crate::autostart::utf16_string(&buf))
}

/// The key exists in the 64-bit or the 32-bit view of the registry
pub fn reg_key_exists(hive: Hive, key: &str) -> bool {
    [KEY_WOW64_64KEY, KEY_WOW64_32KEY].into_iter().any(|view| open_key(hive.key(), key, view).is_some())
}

/// A key opened for reading, closed on drop
struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: opened by RegOpenKeyExW or CM_Open_DevNode_Key and closed
        // only here.
        let _ = unsafe { RegCloseKey(self.0) };
    }
}

fn open_key(root: HKEY, key: &str, view: REG_SAM_FLAGS) -> Option<Key> {
    let mut out = HKEY::default();
    // SAFETY: NUL-terminated name and an out handle.
    let err = unsafe { RegOpenKeyExW(root, &HSTRING::from(key), None, KEY_READ | view, &mut out) };
    (err == ERROR_SUCCESS).then_some(Key(out))
}

/// A DWORD of an open key (a value of it, or of its subkey `sub`)
fn key_dword(key: &Key, sub: &str, name: &str) -> Option<u32> {
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    // Lives across the call
    let sub = HSTRING::from(sub);
    let sub_name = if sub.is_empty() { PCWSTR::null() } else { PCWSTR(sub.as_ptr()) };
    // SAFETY: an open key, NUL-terminated names (or none), a u32 buffer and
    // its size.
    let err = unsafe {
        RegGetValueW(
            key.0,
            sub_name,
            &HSTRING::from(name),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut data).cast()),
            Some(&mut size),
        )
    };
    (err == ERROR_SUCCESS).then_some(data)
}

// ---------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------

/// What Windows says about itself (HKLM\SOFTWARE\Microsoft\Windows
/// NT\CurrentVersion); a field Windows does not set is None
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WindowsVersion {
    /// "Professional", "Core" (Home), "Enterprise", ...
    pub edition: Option<String>,
    /// "24H2"
    pub display_version: Option<String>,
    /// 26100
    pub build: Option<u32>,
    /// The update revision: 26100.<ubr>
    pub ubr: Option<u32>,
    /// "Client" or "Server"
    pub installation_type: Option<String>,
}

const CURRENT_VERSION: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";

pub fn windows_version() -> WindowsVersion {
    let text = |name: &str| reg_text(Hive::Machine, CURRENT_VERSION, name).filter(|s| !s.trim().is_empty());
    WindowsVersion {
        edition: text("EditionID"),
        display_version: text("DisplayVersion"),
        build: text("CurrentBuildNumber").and_then(|s| s.trim().parse().ok()),
        ubr: reg_dword(Hive::Machine, CURRENT_VERSION, "UBR").value(),
        installation_type: text("InstallationType"),
    }
}

/// The PC's own processor architecture (IMAGE_FILE_MACHINE_*: 0x8664 x64,
/// 0xAA64 ARM64), also when this program runs emulated on it; None if
/// Windows would not say
pub fn native_machine() -> Option<u16> {
    let mut process = IMAGE_FILE_MACHINE::default();
    let mut native = IMAGE_FILE_MACHINE::default();
    // SAFETY: the current process' pseudo handle and two out values.
    unsafe { IsWow64Process2(GetCurrentProcess(), &mut process, Some(&mut native)) }.ok()?;
    (native.0 != 0).then_some(native.0)
}

/// Time since Windows started (sleep included); a fast startup counts as
/// a wake, not a start
pub fn uptime() -> Duration {
    // SAFETY: plain call
    Duration::from_millis(unsafe { GetTickCount64() })
}

/// The interrupt time (100 ns units, sleep included) of an event
/// CallNtPowerInformation reports
fn interrupt_time(level: POWER_INFORMATION_LEVEL) -> Option<u64> {
    let mut t = 0u64;
    // SAFETY: no input; the output is a ULONGLONG and its size.
    let status = unsafe {
        CallNtPowerInformation(level, None, 0, Some(std::ptr::from_mut(&mut t).cast()), size_of::<u64>() as u32)
    };
    (status.is_ok() && t != 0).then_some(t)
}

/// How long ago the PC last woke from sleep or hibernation (a fast startup
/// too); None if it has not slept since Windows started
pub fn since_last_wake() -> Option<Duration> {
    since(interrupt_time(LastWakeTime)?)
}

/// How long ago the PC last went to sleep; None if it has not
pub fn since_last_sleep() -> Option<Duration> {
    since(interrupt_time(LastSleepTime)?)
}

/// From an interrupt time to how long ago that was (GetTickCount64 counts
/// the same time in ms)
fn since(interrupt_100ns: u64) -> Option<Duration> {
    let then_ms = interrupt_100ns / 10_000;
    uptime().as_millis().checked_sub(u128::from(then_ms)).map(|ms| Duration::from_millis(ms as u64))
}

/// Sleep and fast startup as Windows has them set
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SleepSetup {
    /// Fast startup (HiberbootEnabled): None if not readable
    pub fast_startup: Option<bool>,
    /// The hibernation file exists (fast startup needs it)
    pub hibernation_file: Option<bool>,
    /// Modern Standby (S0 low power idle) instead of classic sleep (S3)
    pub modern_standby: Option<bool>,
    /// Classic sleep (S3) is available
    pub s3: Option<bool>,
}

pub fn sleep_setup() -> SleepSetup {
    let fast = reg_dword(Hive::Machine, r"SYSTEM\CurrentControlSet\Control\Session Manager\Power", "HiberbootEnabled");
    let mut caps = SYSTEM_POWER_CAPABILITIES::default();
    // SAFETY: an out structure of the documented type
    let caps_ok = unsafe { GetPwrCapabilities(&mut caps) };
    SleepSetup {
        fast_startup: match fast {
            RegValue::Value(v) => Some(v != 0),
            // Not set: Windows' default, on
            RegValue::Missing => Some(true),
            RegValue::Unreadable(_) => None,
        },
        hibernation_file: caps_ok.then_some(caps.HiberFilePresent),
        modern_standby: caps_ok.then_some(caps.AoAc),
        s3: caps_ok.then_some(caps.SystemS3),
    }
}

/// The power source now
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PowerSource {
    /// On mains power; None if Windows does not know
    pub ac: Option<bool>,
    /// The PC has a battery
    pub battery: Option<bool>,
    /// Battery saver (energy saver) is on
    pub saver: bool,
}

pub fn power_source() -> PowerSource {
    let mut st = SYSTEM_POWER_STATUS::default();
    // SAFETY: an out structure of the documented type
    if unsafe { GetSystemPowerStatus(&mut st) }.is_err() {
        return PowerSource::default();
    }
    PowerSource {
        ac: match st.ACLineStatus {
            0 => Some(false),
            1 => Some(true),
            _ => None,
        },
        // 128: no system battery; 255: unknown
        battery: match st.BatteryFlag {
            255 => None,
            f => Some(f & 128 == 0),
        },
        saver: st.SystemStatusFlag & 1 != 0,
    }
}

/// The active power plan and its "USB selective suspend setting"
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlanUsb {
    /// The active plan's GUID (only Windows' own plans are named; a plan
    /// the user made has a name of their choosing, which is not read)
    pub scheme: Option<u128>,
    /// USB selective suspend on mains power and on battery: 0 disabled,
    /// 1 enabled; None if the plan does not have the setting
    pub ac: Option<u32>,
    pub dc: Option<u32>,
}

/// The USB settings' subgroup and its selective suspend setting
/// (powercfg /q lists both)
const USB_SUBGROUP: GUID = GUID::from_u128(0x2a737441_1930_4402_8d77_b2bebba308a3);
const USB_SELECTIVE_SUSPEND: GUID = GUID::from_u128(0x48e6b7a6_50f5_4782_a5d4_53bb8f07e226);

pub fn plan_usb() -> PlanUsb {
    let mut scheme: *mut GUID = std::ptr::null_mut();
    // SAFETY: no user key; an out pointer that Windows allocates with
    // LocalAlloc, freed below
    if unsafe { PowerGetActiveScheme(None, &mut scheme) } != ERROR_SUCCESS || scheme.is_null() {
        return PlanUsb::default();
    }
    // SAFETY: the call succeeded and returned a valid GUID
    let guid = unsafe { *scheme };
    // SAFETY: allocated by PowerGetActiveScheme, freed once
    let _ = unsafe { LocalFree(Some(HLOCAL(scheme.cast()))) };
    let (mut ac, mut dc) = (0u32, 0u32);
    // SAFETY: the plan's, the subgroup's and the setting's GUIDs, an out value
    let ac_ok =
        unsafe { PowerReadACValueIndex(None, Some(&guid), Some(&USB_SUBGROUP), Some(&USB_SELECTIVE_SUSPEND), &mut ac) }
            == ERROR_SUCCESS;
    // SAFETY: as above
    let dc_ok =
        unsafe { PowerReadDCValueIndex(None, Some(&guid), Some(&USB_SUBGROUP), Some(&USB_SELECTIVE_SUSPEND), &mut dc) }
            == ERROR_SUCCESS.0;
    PlanUsb { scheme: Some(guid.to_u128()), ac: ac_ok.then_some(ac), dc: dc_ok.then_some(dc) }
}

// ---------------------------------------------------------------------------
// Devices
// ---------------------------------------------------------------------------

/// The power values of a device's "Device Parameters" key (and its WDF
/// subkey) that decide whether Windows may suspend it or let it wake the PC.
/// Only these DWORDs are read: the key also holds the adapter's address.
pub const DEVICE_POWER_VALUES: &[(&str, &str)] = &[
    // WinUSB's own power policy (from its INF or set later)
    ("", "DeviceIdleEnabled"),
    ("", "DefaultIdleState"),
    ("", "DefaultIdleTimeout"),
    ("", "UserSetDeviceIdleEnabled"),
    ("", "SystemWakeEnabled"),
    // Device Manager's Power Management tab of a KMDF driver (WinUSB's):
    // "Allow the computer to turn off this device" and "Allow this device
    // to wake the computer"
    ("WDF", "IdleInWorkingState"),
    ("WDF", "WakeFromSleepState"),
    // What the USB hub driver keeps for the device
    ("", "EnhancedPowerManagementEnabled"),
    ("", "SelectiveSuspendEnabled"),
    ("", "DeviceSelectiveSuspended"),
    ("", "RemoteWakeEnabled"),
];

/// The values of [`DEVICE_POWER_VALUES`] the device has, in that order;
/// empty if its key cannot be opened
pub fn device_power(instance_id: &str) -> Vec<(&'static str, u32)> {
    let Some(devinst) = locate(instance_id) else { return Vec::new() };
    let mut key = HKEY::default();
    // SAFETY: a located device node, read access, the hardware key
    // ("Device Parameters"), opened only if it exists, an out handle
    let cr = unsafe {
        CM_Open_DevNode_Key(devinst, KEY_READ.0, 0, RegDisposition_OpenExisting, &mut key, CM_REGISTRY_HARDWARE)
    };
    if cr != CR_SUCCESS {
        return Vec::new();
    }
    let key = Key(key);
    DEVICE_POWER_VALUES.iter().filter_map(|&(sub, name)| key_dword(&key, sub, name).map(|v| (name, v))).collect()
}

use crate::device_health::{device_id, locate, parent};

/// A present USB device (not one function of a composite device) and the
/// hub it is plugged into
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbNode {
    /// `USB\VID_046D&PID_C52B\...`: never shown, it may end in a serial number
    pub instance_id: String,
    pub vid: u16,
    pub pid: u16,
    /// The hub's instance ID (`USB\ROOT_HUB30\...` for the PC's own ports)
    pub hub: Option<String>,
    /// The root hub above it (the USB controller's): the hub itself for a
    /// device on the PC's own ports
    pub root_hub: Option<String>,
}

/// Every present device of the USB enumerator with a VID:PID, with its hub
pub fn usb_nodes() -> Vec<UsbNode> {
    ids_of_enumerator("USB")
        .into_iter()
        .filter_map(|id| {
            let upper = id.to_ascii_uppercase();
            let hw = upper.strip_prefix(r"USB\")?.split('\\').next()?;
            if hw.contains("&MI_") || hw.starts_with("ROOT_HUB") {
                return None;
            }
            let (vid, pid) = crate::usb_adapters::parse_vid_pid(hw)?;
            let devinst = locate(&id)?;
            let hub = parent(devinst);
            let hub_id = hub.and_then(device_id);
            // Up to the root hub: a few levels of hubs at most
            let mut root = hub;
            let mut root_id = hub_id.clone();
            for _ in 0..8 {
                match &root_id {
                    Some(r) if !is_root_hub(r) => {
                        root = root.and_then(parent);
                        root_id = root.and_then(device_id);
                    }
                    _ => break,
                }
            }
            Some(UsbNode { instance_id: id, vid, pid, hub: hub_id, root_hub: root_id.filter(|r| is_root_hub(r)) })
        })
        .collect()
}

/// `USB\ROOT_HUB30\...`, `USB\ROOT_HUB20\...`: a USB controller's own hub
pub fn is_root_hub(instance_id: &str) -> bool {
    instance_id.get(..12).is_some_and(|p| p.eq_ignore_ascii_case(r"USB\ROOT_HUB"))
}

/// The instance ID of a device's hub, for a composite device's function
/// (`&MI_xx`) the hub of the device it belongs to
pub fn hub_of(instance_id: &str) -> Option<String> {
    let mut dev = locate(instance_id)?;
    if instance_id.to_ascii_uppercase().contains("&MI_") {
        dev = parent(dev)?;
    }
    parent(dev).and_then(device_id)
}

/// Present device instance IDs of an enumerator ("USB")
fn ids_of_enumerator(enumerator: &str) -> Vec<String> {
    let filter = HSTRING::from(enumerator);
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    // The list can grow between the two calls: a few tries
    for _ in 0..3 {
        let mut len = 0u32;
        // SAFETY: an out length and a NUL-terminated filter
        if unsafe { CM_Get_Device_ID_List_SizeW(&mut len, &filter, flags) } != CR_SUCCESS || len == 0 {
            return Vec::new();
        }
        let mut buf = vec![0u16; len as usize];
        // SAFETY: a buffer of the length asked for, the same filter
        match unsafe { CM_Get_Device_ID_ListW(&filter, &mut buf, flags) } {
            CR_SUCCESS => return crate::usb_adapters::parse_multi_sz(&buf),
            // CR_BUFFER_SMALL (26): try again
            cr if cr.0 == 26 => continue,
            _ => return Vec::new(),
        }
    }
    Vec::new()
}

// ---------------------------------------------------------------------------
// Security
// ---------------------------------------------------------------------------

/// What a security product does (Windows Security's categories)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductKind {
    Antivirus,
    Firewall,
    Antispyware,
}

/// A product's state as Windows Security reports it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProductState {
    On,
    Off,
    Snoozed,
    Expired,
    Unknown,
}

/// A security product registered with Windows Security
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecurityProduct {
    pub kind: ProductKind,
    /// "Microsoft Defender Antivirus", "ESET Security"
    pub name: String,
    pub state: ProductState,
}

/// The products registered with Windows Security (antivirus, firewall,
/// antispyware). Err on Windows editions without it (Server) or when it
/// does not answer.
pub fn security_products() -> Result<Vec<SecurityProduct>, String> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    };
    use windows::Win32::System::SecurityCenter::{
        IWSCProductList, WSC_SECURITY_PRODUCT_STATE_EXPIRED, WSC_SECURITY_PRODUCT_STATE_OFF,
        WSC_SECURITY_PRODUCT_STATE_ON, WSC_SECURITY_PRODUCT_STATE_SNOOZED, WSC_SECURITY_PROVIDER_ANTISPYWARE,
        WSC_SECURITY_PROVIDER_ANTIVIRUS, WSC_SECURITY_PROVIDER_FIREWALL, WSCProductList,
    };

    // SAFETY: joins (or creates) the multithreaded apartment on this thread;
    // undone below when it succeeded
    let joined = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
    let list = || -> windows::core::Result<Vec<SecurityProduct>> {
        let mut out = Vec::new();
        for (provider, kind) in [
            (WSC_SECURITY_PROVIDER_ANTIVIRUS, ProductKind::Antivirus),
            (WSC_SECURITY_PROVIDER_FIREWALL, ProductKind::Firewall),
            (WSC_SECURITY_PROVIDER_ANTISPYWARE, ProductKind::Antispyware),
        ] {
            // SAFETY: Windows Security's documented class, in process
            let products: IWSCProductList = unsafe { CoCreateInstance(&WSCProductList, None, CLSCTX_INPROC_SERVER) }?;
            // SAFETY: a valid provider value, once per list
            unsafe { products.Initialize(provider) }?;
            // SAFETY: plain getter
            let count = unsafe { products.Count() }?.max(0) as u32;
            for i in 0..count.min(16) {
                // SAFETY: an index below the count
                let Ok(p) = (unsafe { products.get_Item(i) }) else { continue };
                // SAFETY: plain getters of the product
                let name = unsafe { p.ProductName() }.map(|b| b.to_string()).unwrap_or_default();
                // SAFETY: as above
                let state = match unsafe { p.ProductState() } {
                    Ok(s) if s == WSC_SECURITY_PRODUCT_STATE_ON => ProductState::On,
                    Ok(s) if s == WSC_SECURITY_PRODUCT_STATE_OFF => ProductState::Off,
                    Ok(s) if s == WSC_SECURITY_PRODUCT_STATE_SNOOZED => ProductState::Snoozed,
                    Ok(s) if s == WSC_SECURITY_PRODUCT_STATE_EXPIRED => ProductState::Expired,
                    _ => ProductState::Unknown,
                };
                if !name.trim().is_empty() {
                    out.push(SecurityProduct { kind, name: name.trim().to_owned(), state });
                }
            }
        }
        Ok(out)
    };
    let result = list().map_err(|e| format!("0x{:08X}", e.code().0 as u32));
    if joined {
        // SAFETY: pairs the successful CoInitializeEx above
        unsafe { CoUninitialize() };
    }
    result
}

/// Microsoft Defender's controlled folder access: 0 off, 1 on, 2 audit
/// only (and more for its block modes); a policy wins over the setting
pub fn controlled_folder_access() -> RegValue<u32> {
    const POLICY: &str =
        r"SOFTWARE\Policies\Microsoft\Windows Defender\Windows Defender Exploit Guard\Controlled Folder Access";
    const SETTING: &str =
        r"SOFTWARE\Microsoft\Windows Defender\Windows Defender Exploit Guard\Controlled Folder Access";
    match reg_dword(Hive::Machine, POLICY, "EnableControlledFolderAccess") {
        RegValue::Value(v) => RegValue::Value(v),
        _ => reg_dword(Hive::Machine, SETTING, "EnableControlledFolderAccess"),
    }
}

/// Core isolation's memory integrity (HVCI) is on
pub fn memory_integrity() -> RegValue<u32> {
    reg_dword(
        Hive::Machine,
        r"SYSTEM\CurrentControlSet\Control\DeviceGuard\Scenarios\HypervisorEnforcedCodeIntegrity",
        "Enabled",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_hubs_are_told_apart() {
        assert!(is_root_hub(r"USB\ROOT_HUB30\4&1A2B3C4D&0&0"));
        assert!(is_root_hub(r"usb\root_hub20\4&1"));
        assert!(!is_root_hub(r"USB\VID_05E3&PID_0610\5&1"));
        assert!(!is_root_hub(r"USB\ROOT"));
    }

    #[test]
    fn missing_registry_values_are_missing() {
        assert_eq!(reg_dword(Hive::Machine, r"SOFTWARE\BlueCaster-test-no-such-key", "X"), RegValue::Missing);
        assert!(!reg_key_exists(Hive::User, r"Software\BlueCaster-test-no-such-key"));
    }

    /// Read-only: this PC's values (cargo test -p win-sys
    /// environment_reads -- --ignored --nocapture)
    #[test]
    #[ignore = "reads this PC's settings"]
    fn environment_reads() {
        println!("{:?}", windows_version());
        println!("native machine {:04X?}", native_machine());
        println!("uptime {:?}, last wake {:?}, last sleep {:?}", uptime(), since_last_wake(), since_last_sleep());
        println!("{:?} {:?} {:?}", sleep_setup(), power_source(), plan_usb());
        println!("{:?}", security_products());
        println!("CFA {:?}, HVCI {:?}", controlled_folder_access(), memory_integrity());
        for n in usb_nodes() {
            println!("{:04X}:{:04X} root hub {}", n.vid, n.pid, n.hub.as_deref().is_some_and(is_root_hub));
        }
    }

    #[test]
    fn reads_without_failing() {
        // Read-only and quick; the values differ from PC to PC
        let v = windows_version();
        assert!(v.build.is_some_and(|b| b >= 10240), "{v:?}");
        assert!(uptime() > Duration::ZERO);
        let _ = since_last_wake();
        let _ = sleep_setup();
        let _ = plan_usb();
        let _ = usb_nodes();
    }
}
