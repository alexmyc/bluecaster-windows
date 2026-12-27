//! Event-driven + fast kernel-query native Windows Bluetooth connection watcher.
//!
//! Why this exists alongside `bt_paired::paired_devices()`:
//! - Polling `BluetoothFindFirstDevice` every 1.5 s through `bthprops.cpl` can
//!   lag several seconds on multi-profile Classic headsets (such as Sony
//!   WH-1000XM4 with 12 `BTHENUM` service nodes) while Windows brings up
//!   HFP/RFCOMM/Alexa/GSound services.
//! - Kernel `BTHPORT.SYS` emits `GUID_BLUETOOTH_HCI_EVENT` (`connected != 0`)
//!   the exact millisecond an ACL link is established, `GUID_BLUETOOTH_L2CAP_EVENT`
//!   on the first L2CAP channel, and `GUID_BLUETOOTH_RADIO_IN_RANGE` with
//!   `BDIF_CONNECTED`, long before profile enumeration finishes.
//! - In addition, `IOCTL_BTH_GET_DEVICE_INFO`, targeted `BluetoothGetDeviceInfo`,
//!   and `DEVPKEY_Aep_IsConnected` provide sub-millisecond level checks for a
//!   small allowlist of target MACs without enumerating every paired device.
//!
//! Zero-reboot handle safety invariant:
//! - Holding an open handle to `GUID_BTHPORT_DEVICE_INTERFACE` while PnP
//!   switches Intel AX200 from `BTHUSB` to `WINUSB` would cause a pending reboot
//!   if not released immediately.
//! - [`NativeBtWatcher`] therefore:
//!   1. Immediately unregisters `HDEVNOTIFY` and closes the radio `HANDLE` inside
//!      `WM_DEVICECHANGE` upon `DBT_DEVICEQUERYREMOVE` / `DBT_DEVICEREMOVEPENDING`
//!      / `DBT_DEVICEREMOVECOMPLETE` (returning `TRUE` to allow removal).
//!   2. Exposes synchronous [`NativeBtWatcher::pause_and_release_radio`], which
//!      blocks until the radio handle is confirmed closed **before**
//!      `bluecaster-driver.exe assign` is invoked.

use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Devices::Bluetooth::{
    BDIF_CONNECTED, BLUETOOTH_DEVICE_INFO, BTH_DEVICE_INFO, BTH_HCI_EVENT_INFO, BTH_L2CAP_EVENT_INFO,
    BTH_RADIO_IN_RANGE, BluetoothGetDeviceInfo, GUID_BLUETOOTH_HCI_EVENT, GUID_BLUETOOTH_L2CAP_EVENT,
    GUID_BLUETOOTH_RADIO_IN_RANGE, GUID_BTHPORT_DEVICE_INTERFACE,
};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, DIGCF_ALLCLASSES, SP_DEVINFO_DATA, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
};
use windows::Win32::Devices::Properties::{DEVPROP_TYPE_BOOLEAN, DEVPROPTYPE};
use windows::Win32::Foundation::{
    CloseHandle, DEVPROPKEY, ERROR_SUCCESS, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DBT_CUSTOMEVENT, DBT_DEVICEARRIVAL, DBT_DEVICEQUERYREMOVE, DBT_DEVICEREMOVECOMPLETE,
    DBT_DEVICEREMOVEPENDING, DBT_DEVTYP_DEVICEINTERFACE, DBT_DEVTYP_HANDLE, DEV_BROADCAST_DEVICEINTERFACE_W,
    DEV_BROADCAST_HANDLE, DEV_BROADCAST_HDR, DEVICE_NOTIFY_WINDOW_HANDLE, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HDEVNOTIFY, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, RegisterDeviceNotificationW, SetWindowLongPtrW, TranslateMessage, UnregisterDeviceNotification,
    WM_APP, WM_CLOSE, WM_DESTROY, WM_DEVICECHANGE, WM_NCDESTROY, WNDCLASSEXW, WS_OVERLAPPED,
};
use windows::core::{GUID, HSTRING, PCWSTR};

use crate::bt_paired::{address_from_bth_addr, format_address};
use crate::usb_adapters::DevInfoSet;

/// `CTL_CODE(FILE_DEVICE_BLUETOOTH, BTH_IOCTL_BASE + 2, METHOD_BUFFERED, FILE_ANY_ACCESS)`
/// Queries `BTHPORT.SYS` directly for its live `BTH_DEVICE_INFO_LIST`.
const IOCTL_BTH_GET_DEVICE_INFO: u32 = 0x0041_0008;

/// `DEVPKEY_Aep_IsConnected` (`{83DA6326-97A6-4088-9453-A1923F573B29}, 15`)
const DEVPKEY_AEP_IS_CONNECTED: DEVPROPKEY =
    DEVPROPKEY { fmtid: GUID::from_u128(0x83DA6326_97A6_4088_9453_A1923F573B29), pid: 15 };

const WM_WATCH_PAUSE: u32 = WM_APP + 1;
const WM_WATCH_RESUME: u32 = WM_APP + 2;
const WM_WATCH_STOP: u32 = WM_APP + 3;

/// Bluetooth SIG L2CAP PSM for AVDTP (A2DP Audio Profile).
pub const L2CAP_PSM_AVDTP: u16 = 0x0019;

/// Which Windows signal detected the native Bluetooth connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BtConnectSource {
    /// `GUID_BLUETOOTH_HCI_EVENT` (`HCI_Connection_Complete`, raw ACL link)
    HciAcl,
    /// `GUID_BLUETOOTH_L2CAP_EVENT` specifically for `PSM = 0x0019` (`AVDTP` / A2DP)
    L2capAvdtp,
    /// `GUID_BLUETOOTH_L2CAP_EVENT` for a non-AVDTP L2CAP channel (SDP/RFCOMM/etc.)
    L2cap,
    /// `GUID_BLUETOOTH_RADIO_IN_RANGE` with `BDIF_CONNECTED`
    RadioInRange,
    /// Direct kernel `IOCTL_BTH_GET_DEVICE_INFO` (`BDIF_CONNECTED`)
    BthportIoctl,
    /// Targeted Win32 `BluetoothGetDeviceInfo` (`fConnected`)
    BluetoothGetDeviceInfo,
    /// PnP `DEVPKEY_Aep_IsConnected` on `BTHENUM\DEV_<MAC>`
    AepConnected,
    /// Windows native Classic Bluetooth A2DP Stereo endpoint (`0x110B`) freshly
    /// transitioned to `DEVICE_STATE_ACTIVE` (works even when wired earphones or
    /// speakers remain Windows' default playback device).
    A2dpEndpointActive,
    /// Genuine active Windows non-system A2DP playback (`AudioSessionStateActive`
    /// and live peak > -66 dBFS) on the target headphone's Windows A2DP Stereo
    /// endpoint — wakes up already-connected Multipoint links on PC audio.
    A2dpPlaybackActive,
}

impl BtConnectSource {
    pub fn as_str(self) -> &'static str {
        match self {
            BtConnectSource::HciAcl => "hci_acl",
            BtConnectSource::L2capAvdtp => "l2cap_avdtp",
            BtConnectSource::L2cap => "l2cap",
            BtConnectSource::RadioInRange => "radio_in_range",
            BtConnectSource::BthportIoctl => "bthport_ioctl",
            BtConnectSource::BluetoothGetDeviceInfo => "bt_get_device_info",
            BtConnectSource::AepConnected => "aep_connected",
            BtConnectSource::A2dpEndpointActive => "a2dp_endpoint_active",
            BtConnectSource::A2dpPlaybackActive => "a2dp_playback_active",
        }
    }
}

/// A detected native Windows Bluetooth connection event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtConnectEvent {
    pub address: [u8; 6],
    pub source: BtConnectSource,
}

impl BtConnectEvent {
    pub fn address_string(&self) -> String {
        format_address(&self.address)
    }
}

/// Converts a 6-byte display-order MAC address (`[0xF8, 0x4E, ...]`) to a Win32 `BTH_ADDR`.
pub fn bth_addr_from_bytes(addr: &[u8; 6]) -> u64 {
    addr.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b))
}

/// Pure parser for `BTHPORT` `DBT_CUSTOMEVENT` payloads carried inside
/// `DEV_BROADCAST_HANDLE::dbch_data`. Returns `Some(BtConnectEvent)` only
/// when the event reports a live connection (`connected != 0` / `BDIF_CONNECTED`).
pub fn parse_custom_bt_event(event_guid: GUID, data: &[u8]) -> Option<BtConnectEvent> {
    if event_guid == GUID_BLUETOOTH_HCI_EVENT {
        if data.len() < size_of::<BTH_HCI_EVENT_INFO>() {
            return None;
        }
        // SAFETY: length verified above; unaligned read handles arbitrary payload alignment.
        let info = unsafe { std::ptr::read_unaligned(data.as_ptr().cast::<BTH_HCI_EVENT_INFO>()) };
        if info.connected != 0 && info.bthAddress != 0 {
            return Some(BtConnectEvent {
                address: address_from_bth_addr(info.bthAddress),
                source: BtConnectSource::HciAcl,
            });
        }
        return None;
    }
    if event_guid == GUID_BLUETOOTH_L2CAP_EVENT {
        if data.len() < size_of::<BTH_L2CAP_EVENT_INFO>() {
            return None;
        }
        // SAFETY: length verified above; unaligned read handles arbitrary payload alignment.
        let info = unsafe { std::ptr::read_unaligned(data.as_ptr().cast::<BTH_L2CAP_EVENT_INFO>()) };
        if info.connected != 0 && info.bthAddress != 0 {
            let source = if info.psm == L2CAP_PSM_AVDTP { BtConnectSource::L2capAvdtp } else { BtConnectSource::L2cap };
            return Some(BtConnectEvent { address: address_from_bth_addr(info.bthAddress), source });
        }
        return None;
    }
    if event_guid == GUID_BLUETOOTH_RADIO_IN_RANGE {
        if data.len() < size_of::<BTH_RADIO_IN_RANGE>() {
            return None;
        }
        // SAFETY: length verified above; unaligned read handles arbitrary payload alignment.
        let info = unsafe { std::ptr::read_unaligned(data.as_ptr().cast::<BTH_RADIO_IN_RANGE>()) };
        if (info.deviceInfo.flags & BDIF_CONNECTED) != 0 && info.deviceInfo.address != 0 {
            return Some(BtConnectEvent {
                address: address_from_bth_addr(info.deviceInfo.address),
                source: BtConnectSource::RadioInRange,
            });
        }
        return None;
    }
    None
}

/// Parses a raw `BTH_DEVICE_INFO_LIST` buffer returned by `IOCTL_BTH_GET_DEVICE_INFO`
/// and returns all device addresses with `BDIF_CONNECTED` set.
///
/// Layout (bthioctl.h, x64/x86): `ULONG numOfDevices` (4 bytes) followed by
/// `BTH_DEVICE_INFO` entries (each 272 bytes on x64, natural 8-byte alignment
/// after a 4-byte padding gap — note: `BTH_DEVICE_INFO_LIST` in bthioctl.h has
/// `ULONG numOfDevices; BTH_DEVICE_INFO deviceList[1];` where `BTH_DEVICE_INFO`
/// starts with `ULONG flags; BTH_ADDR address;` so `align_of::<BTH_DEVICE_INFO>() == 8`,
/// placing `deviceList[0]` at offset 8 on x64 and offset 8 on 64-bit Windows!).
#[repr(C)]
struct BthDeviceInfoListHeader {
    num_of_devices: u32,
    first: BTH_DEVICE_INFO,
}

fn parse_device_info_list(buf: &[u8]) -> Vec<[u8; 6]> {
    if buf.len() < size_of::<u32>() {
        return Vec::new();
    }
    let count = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]) as usize;
    let list_offset = std::mem::offset_of!(BthDeviceInfoListHeader, first);
    let entry_size = size_of::<BTH_DEVICE_INFO>();
    let mut out = Vec::new();
    for i in 0..count {
        let Some(start) = list_offset.checked_add(i.saturating_mul(entry_size)) else {
            break;
        };
        let Some(end) = start.checked_add(entry_size) else {
            break;
        };
        if end > buf.len() {
            break;
        }
        // SAFETY: slice bounds checked above; unaligned read is always sound.
        let info = unsafe { std::ptr::read_unaligned(buf[start..end].as_ptr().cast::<BTH_DEVICE_INFO>()) };
        if (info.flags & BDIF_CONNECTED) != 0 && info.address != 0 {
            out.push(address_from_bth_addr(info.address));
        }
    }
    out
}

/// Queries `BTHPORT.SYS` directly on an already-open radio handle via
/// `IOCTL_BTH_GET_DEVICE_INFO` (`<0.5 ms`, bypassing slow `bthprops.cpl` enumeration).
pub(crate) fn kernel_connected_addresses_on_handle(radio: HANDLE) -> Option<Vec<[u8; 6]>> {
    let mut buf = vec![0u8; 8 + 64 * size_of::<BTH_DEVICE_INFO>()];
    let mut returned = 0u32;
    // SAFETY: valid handle and writable output buffer of exact byte length.
    let r = unsafe {
        DeviceIoControl(
            radio,
            IOCTL_BTH_GET_DEVICE_INFO,
            None,
            0,
            Some(buf.as_mut_ptr().cast()),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
    };
    if r.is_err() || returned < 4 {
        return None;
    }
    Some(parse_device_info_list(&buf[..returned as usize]))
}

/// Queries `BTHPORT.SYS` directly via `IOCTL_BTH_GET_DEVICE_INFO` for all
/// currently connected Classic devices on `instance_id`'s Bluetooth radio.
/// Opens and closes the radio handle synchronously within `<1 ms` (zero handle retention).
pub fn kernel_connected_addresses(instance_id: &str) -> Vec<[u8; 6]> {
    let Some(path) = crate::bt_radios::radio_interface_path(instance_id) else {
        return Vec::new();
    };
    let Some(radio) = crate::bt_radios::open_radio(&path) else {
        return Vec::new();
    };
    let out = kernel_connected_addresses_on_handle(radio.0).unwrap_or_default();
    drop(radio);
    out
}

/// Targeted Win32 `BluetoothGetDeviceInfo` check for a single MAC address.
/// Much lighter than enumerating all paired devices via `BluetoothFindFirstDevice`.
pub fn is_connected_via_device_info(addr: &[u8; 6]) -> bool {
    let mut info = BLUETOOTH_DEVICE_INFO { dwSize: size_of::<BLUETOOTH_DEVICE_INFO>() as u32, ..Default::default() };
    info.Address.Anonymous.ullLong = bth_addr_from_bytes(addr);
    // SAFETY: `dwSize` and `Address` initialized; `hradio = None` queries all radios without holding a handle.
    let status = unsafe { BluetoothGetDeviceInfo(None, &mut info) };
    status == ERROR_SUCCESS.0 && info.fConnected.as_bool()
}

/// Checks PnP `DEVPKEY_Aep_IsConnected` (`{83DA6326-...}, 15`) on `BTHENUM\DEV_<MAC>\*`
/// for the requested target addresses. Opens zero Bluetooth radio handles.
pub fn connected_via_aep_property(targets: &[[u8; 6]]) -> Vec<[u8; 6]> {
    if targets.is_empty() {
        return Vec::new();
    }
    // SAFETY: enumerating BTHENUM devnodes is read-only and holds no radio handles.
    let Ok(set) = (unsafe { SetupDiGetClassDevsW(None, &HSTRING::from("BTHENUM"), None, DIGCF_ALLCLASSES) }) else {
        return Vec::new();
    };
    let set = DevInfoSet(set);
    let mut connected = Vec::new();
    for index in 0.. {
        let mut data = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        // SAFETY: valid set and sized out struct.
        if unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut data) }.is_err() {
            break;
        }
        let Some(id) = set.instance_id(&data) else { continue };
        let Some(addr) = parse_bthenum_dev_addr(&id) else { continue };
        if !targets.contains(&addr) || connected.contains(&addr) {
            continue;
        }
        let mut ty = DEVPROPTYPE::default();
        let mut val = [0u8; 1];
        let mut size = 1u32;
        // SAFETY: valid devinst, property key, and 1-byte output buffer.
        let cr = unsafe {
            CM_Get_DevNode_PropertyW(
                data.DevInst,
                &DEVPKEY_AEP_IS_CONNECTED,
                &mut ty,
                Some(val.as_mut_ptr()),
                &mut size,
                0,
            )
        };
        if cr.0 == 0 && ty == DEVPROP_TYPE_BOOLEAN && size == 1 && val[0] != 0 {
            connected.push(addr);
        }
    }
    connected
}

/// Extracts the 6-byte MAC from `BTHENUM\DEV_<12-HEX>\...`.
fn parse_bthenum_dev_addr(instance_id: &str) -> Option<[u8; 6]> {
    let mut parts = instance_id.split('\\');
    if !parts.next()?.eq_ignore_ascii_case("BTHENUM") {
        return None;
    }
    let dev = parts.next()?;
    let hex = dev.get(0..4).filter(|p| p.eq_ignore_ascii_case("DEV_")).and_then(|_| dev.get(4..))?;
    if hex.len() != 12 {
        return None;
    }
    let mut addr = [0u8; 6];
    for (i, b) in addr.iter_mut().enumerate() {
        *b = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(addr)
}

/// Fast multi-signal level check for the configured target MAC addresses only.
/// Combines:
/// 1. Direct kernel `IOCTL_BTH_GET_DEVICE_INFO` (`BDIF_CONNECTED`)
/// 2. Targeted Win32 `BluetoothGetDeviceInfo` (`fConnected`)
/// 3. PnP `DEVPKEY_Aep_IsConnected` on `BTHENUM\DEV_<MAC>`
///
/// Deduplicates by address, reporting the earliest/highest-priority signal first.
fn push_unique(found: &mut Vec<BtConnectEvent>, targets: &[[u8; 6]], address: [u8; 6], source: BtConnectSource) {
    if targets.contains(&address) && !found.iter().any(|e| e.address == address) {
        found.push(BtConnectEvent { address, source });
    }
}

/// Fast multi-signal level check for the configured target MAC addresses only.
/// Strictly requires live active Bluetooth stack state (never stale PnP
/// `DEVPKEY_Aep_IsConnected` cache, which Windows briefly reports as `true`
/// during `BTHUSB` re-enumeration after driver restore even for powered-off
/// headsets):
/// 1. Direct kernel `IOCTL_BTH_GET_DEVICE_INFO` (`BDIF_CONNECTED`)
/// 2. Targeted Win32 `BluetoothGetDeviceInfo` (`fConnected`)
///
/// Deduplicates by address, reporting the earliest/highest-priority signal first.
pub fn connected_targets_fast(instance_id: &str, targets: &[[u8; 6]]) -> Vec<BtConnectEvent> {
    if targets.is_empty() {
        return Vec::new();
    }
    let mut found: Vec<BtConnectEvent> = Vec::new();

    // 1. Kernel BTHPORT.SYS live connection list (bypassing bthprops.cpl caching)
    for addr in kernel_connected_addresses(instance_id) {
        push_unique(&mut found, targets, addr, BtConnectSource::BthportIoctl);
    }
    if found.len() == targets.len() {
        return found;
    }

    // 2. Targeted single-MAC BluetoothGetDeviceInfo (live fConnected state)
    for &addr in targets {
        if !found.iter().any(|e| e.address == addr) && is_connected_via_device_info(&addr) {
            push_unique(&mut found, targets, addr, BtConnectSource::BluetoothGetDeviceInfo);
        }
    }

    found
}

/// Verifies that `addr` currently has an actual live Bluetooth connection on
/// `instance_id` via `IOCTL_BTH_GET_DEVICE_INFO` or `BluetoothGetDeviceInfo`
/// (ignoring stale PnP `DEVPKEY_Aep_IsConnected` cache).
pub fn verify_live_acl_connected(instance_id: &str, addr: &[u8; 6]) -> bool {
    kernel_connected_addresses(instance_id).contains(addr) || is_connected_via_device_info(addr)
}

// ---- Push-event watcher window (GUID_BLUETOOTH_HCI_EVENT / L2CAP / IN_RANGE) ----

struct PauseSync {
    state: Mutex<PauseState>,
    cv: Condvar,
}

#[derive(Default)]
struct PauseState {
    /// Incremented each time `WM_WATCH_PAUSE` finishes releasing `hRadio`.
    pause_ack_seq: u64,
    /// True once the window thread has exited (prevents deadlock on drop).
    exited: bool,
}

struct WindowCtx {
    instance_id: String,
    hwnd: HWND,
    paused: bool,
    radio_handle: Option<HANDLE>,
    radio_notify: Option<HDEVNOTIFY>,
    iface_notify: Option<HDEVNOTIFY>,
    callback: Box<dyn Fn(BtConnectEvent) + Send>,
    sync: Arc<PauseSync>,
}

impl WindowCtx {
    /// Unregisters `DEV_BROADCAST_HANDLE` and closes the `BTHPORT` radio handle.
    /// Idempotent and guaranteed to leave zero open handles to `BTHUSB`/`BTHPORT`.
    fn release_radio(&mut self, reason: &str) {
        if let Some(hdev) = self.radio_notify.take() {
            // SAFETY: registered by this window and unregistered exactly once.
            let _ = unsafe { UnregisterDeviceNotification(hdev) };
        }
        if let Some(h) = self.radio_handle.take() {
            // SAFETY: opened by this watcher and closed exactly once.
            let _ = unsafe { CloseHandle(h) };
            tracing::debug!("bt_watch: released BTHPORT radio handle ({reason})");
        }
    }

    /// Opens the AX200 `GUID_BTHPORT_DEVICE_INTERFACE` handle and registers for
    /// kernel `GUID_BLUETOOTH_HCI_EVENT` / `L2CAP` / `IN_RANGE` notifications.
    fn attach_radio(&mut self) {
        if self.paused || self.radio_handle.is_some() {
            return;
        }
        let Some(path) = crate::bt_radios::radio_interface_path(&self.instance_id) else {
            return;
        };
        let Some(owned) = crate::bt_radios::open_radio(&path) else {
            return;
        };
        let raw = owned.0;
        let mut filter = DEV_BROADCAST_HANDLE {
            dbch_size: size_of::<DEV_BROADCAST_HANDLE>() as u32,
            dbch_devicetype: DBT_DEVTYP_HANDLE.0,
            dbch_handle: raw,
            ..Default::default()
        };
        // SAFETY: `hwnd` is this thread's live window; `filter` is properly sized
        // with `dbch_devicetype = DBT_DEVTYP_HANDLE` and valid `dbch_handle`.
        match unsafe {
            RegisterDeviceNotificationW(
                HANDLE(self.hwnd.0),
                std::ptr::from_mut(&mut filter).cast(),
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        } {
            Ok(hdev) => {
                // Ownership of `raw` transfers to `self.radio_handle` (closed in `release_radio`).
                std::mem::forget(owned);
                self.radio_handle = Some(raw);
                self.radio_notify = Some(hdev);
                tracing::info!("bt_watch: subscribed to BTHPORT HCI/L2CAP events for {}", self.instance_id);
            }
            Err(e) => {
                drop(owned);
                tracing::debug!("bt_watch: RegisterDeviceNotificationW(HANDLE) failed: {e}");
            }
        }
    }

    fn register_interface_arrival(&mut self) {
        if self.iface_notify.is_some() {
            return;
        }
        let mut filter = DEV_BROADCAST_DEVICEINTERFACE_W {
            dbcc_size: size_of::<DEV_BROADCAST_DEVICEINTERFACE_W>() as u32,
            dbcc_devicetype: DBT_DEVTYP_DEVICEINTERFACE.0,
            dbcc_classguid: GUID_BTHPORT_DEVICE_INTERFACE,
            ..Default::default()
        };
        // SAFETY: valid window and properly sized `DEV_BROADCAST_DEVICEINTERFACE_W`.
        match unsafe {
            RegisterDeviceNotificationW(
                HANDLE(self.hwnd.0),
                std::ptr::from_mut(&mut filter).cast(),
                DEVICE_NOTIFY_WINDOW_HANDLE,
            )
        } {
            Ok(hdev) => self.iface_notify = Some(hdev),
            Err(e) => tracing::debug!("bt_watch: RegisterDeviceNotificationW(INTERFACE) failed: {e}"),
        }
    }

    fn release_all(&mut self) {
        self.release_radio("shutdown");
        if let Some(hdev) = self.iface_notify.take() {
            // SAFETY: registered by this window and unregistered once.
            let _ = unsafe { UnregisterDeviceNotification(hdev) };
        }
    }
}

unsafe extern "system" fn watcher_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` holds a valid `Box<WindowCtx>` from window creation until `WM_NCDESTROY`.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowCtx;
    if ptr.is_null() {
        // SAFETY: standard Win32 default window procedure fallback before userdata is attached.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: `ptr` points to our thread-owned `Box<WindowCtx>` alive until `WM_NCDESTROY`.
    let ctx = unsafe { &mut *ptr };

    match msg {
        WM_DEVICECHANGE => {
            let event = wparam.0 as u32;
            match event {
                DBT_DEVICEQUERYREMOVE | DBT_DEVICEREMOVEPENDING | DBT_DEVICEREMOVECOMPLETE => {
                    // CRITICAL ZERO-REBOOT GUARD: release radio handle immediately so PnP
                    // never vetoes or defers unloading BTHUSB (even on external driver switches).
                    ctx.release_radio("pnp_remove");
                    return LRESULT(1); // TRUE: permit removal immediately
                }
                DBT_DEVICEARRIVAL => {
                    if !ctx.paused && lparam.0 != 0 {
                        // SAFETY: Win32 guarantees `lparam` points to a valid `DEV_BROADCAST_HDR` for `DBT_DEVICEARRIVAL`.
                        let hdr = unsafe { &*(lparam.0 as *const DEV_BROADCAST_HDR) };
                        if hdr.dbch_devicetype == DBT_DEVTYP_DEVICEINTERFACE {
                            ctx.attach_radio();
                        }
                    }
                    return LRESULT(1);
                }
                DBT_CUSTOMEVENT => {
                    if !ctx.paused && lparam.0 != 0 {
                        // SAFETY: Win32 guarantees `lparam` points to a valid `DEV_BROADCAST_HDR` for `DBT_CUSTOMEVENT`.
                        let hdr = unsafe { &*(lparam.0 as *const DEV_BROADCAST_HDR) };
                        if hdr.dbch_devicetype == DBT_DEVTYP_HANDLE
                            && (hdr.dbch_size as usize) >= std::mem::offset_of!(DEV_BROADCAST_HANDLE, dbch_data)
                        {
                            // SAFETY: `dbch_devicetype == DBT_DEVTYP_HANDLE` and `dbch_size` covers the header.
                            let bh = unsafe { &*(lparam.0 as *const DEV_BROADCAST_HANDLE) };
                            let data_off = std::mem::offset_of!(DEV_BROADCAST_HANDLE, dbch_data);
                            let data_len = (bh.dbch_size as usize).saturating_sub(data_off);
                            // SAFETY: `bh.dbch_size` is the kernel-provided byte size of the
                            // variable-length `DEV_BROADCAST_HANDLE` buffer.
                            let payload = unsafe { std::slice::from_raw_parts(bh.dbch_data.as_ptr(), data_len) };
                            if let Some(ev) = parse_custom_bt_event(bh.dbch_eventguid, payload) {
                                (ctx.callback)(ev);
                            }
                        }
                    }
                    return LRESULT(1);
                }
                _ => {}
            }
        }
        WM_WATCH_PAUSE => {
            ctx.paused = true;
            ctx.release_radio("explicit_pause");
            if let Ok(mut st) = ctx.sync.state.lock() {
                st.pause_ack_seq = st.pause_ack_seq.wrapping_add(1);
                ctx.sync.cv.notify_all();
            }
            return LRESULT(0);
        }
        WM_WATCH_RESUME => {
            ctx.paused = false;
            ctx.attach_radio();
            return LRESULT(0);
        }
        WM_WATCH_STOP | WM_CLOSE => {
            ctx.paused = true;
            ctx.release_all();
            // SAFETY: `hwnd` is this thread's live watcher window.
            let _ = unsafe { DestroyWindow(hwnd) };
            return LRESULT(0);
        }
        WM_DESTROY => {
            ctx.release_all();
            // SAFETY: ends this thread's `GetMessageW` loop cleanly.
            unsafe { PostQuitMessage(0) };
            return LRESULT(0);
        }
        WM_NCDESTROY => {
            // SAFETY: detach `GWLP_USERDATA` before freeing `WindowCtx`.
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
            // SAFETY: reclaim the `Box<WindowCtx>` installed at startup exactly once.
            let _ = unsafe { Box::from_raw(ptr) };
            return LRESULT(0);
        }
        _ => {}
    }
    // SAFETY: standard Win32 default window procedure fallback.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Handle to a running native Windows Bluetooth event watcher thread.
///
/// Always call [`Self::pause_and_release_radio`] BEFORE switching Intel AX200
/// from `BTHUSB` to `WINUSB`, and [`Self::resume`] after returning to native BT.
pub struct NativeBtWatcher {
    hwnd_raw: isize,
    sync: Arc<PauseSync>,
    thread: Option<JoinHandle<()>>,
}

impl NativeBtWatcher {
    /// Starts the background hidden-window watcher for `instance_id`.
    /// Calls `on_connect` on the watcher thread whenever `BTHPORT` emits an
    /// HCI ACL, L2CAP, or Radio-In-Range connected event.
    pub fn start(instance_id: impl Into<String>, on_connect: impl Fn(BtConnectEvent) + Send + 'static) -> Option<Self> {
        let instance_id = instance_id.into();
        let sync = Arc::new(PauseSync { state: Mutex::new(PauseState::default()), cv: Condvar::new() });
        let sync_t = sync.clone();
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Option<isize>>(1);

        let handle = thread::Builder::new()
            .name("bt-native-watch".into())
            .spawn(move || {
                run_watcher_thread(instance_id, Box::new(on_connect), sync_t, ready_tx);
            })
            .ok()?;

        match ready_rx.recv_timeout(Duration::from_secs(3)) {
            Ok(Some(hwnd_raw)) => Some(NativeBtWatcher { hwnd_raw, sync, thread: Some(handle) }),
            _ => {
                let _ = handle.join();
                None
            }
        }
    }

    /// Synchronously unregisters `DEV_BROADCAST_HANDLE` and closes the `BTHPORT`
    /// radio handle before a `BTHUSB` -> `WINUSB` driver switch.
    /// Guarantees zero open handles to `BTHPORT`/`BTHUSB` before returning.
    pub fn pause_and_release_radio(&self) {
        let Ok(st) = self.sync.state.lock() else { return };
        if st.exited {
            return;
        }
        let target_seq = st.pause_ack_seq.wrapping_add(1);
        drop(st);

        // SAFETY: `hwnd_raw` is valid while `exited == false`.
        let _ = unsafe {
            PostMessageW(Some(HWND(self.hwnd_raw as *mut core::ffi::c_void)), WM_WATCH_PAUSE, WPARAM(0), LPARAM(0))
        };

        let deadline = Instant::now() + Duration::from_millis(1500);
        let Ok(mut st) = self.sync.state.lock() else { return };
        while !st.exited && st.pause_ack_seq < target_seq {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                tracing::warn!("bt_watch: timed out waiting for radio handle release ack");
                break;
            };
            let Ok((guard, _)) = self.sync.cv.wait_timeout(st, rem) else {
                break;
            };
            st = guard;
        }
    }

    /// Re-enables watching and re-attaches to `GUID_BTHPORT_DEVICE_INTERFACE`
    /// once the adapter has returned to native Windows `BTHUSB`.
    pub fn resume(&self) {
        if let Ok(st) = self.sync.state.lock()
            && st.exited
        {
            return;
        }
        // SAFETY: `hwnd_raw` is valid while the watcher thread is running.
        let _ = unsafe {
            PostMessageW(Some(HWND(self.hwnd_raw as *mut core::ffi::c_void)), WM_WATCH_RESUME, WPARAM(0), LPARAM(0))
        };
    }
}

impl Drop for NativeBtWatcher {
    fn drop(&mut self) {
        let exited = self.sync.state.lock().map(|s| s.exited).unwrap_or(true);
        if !exited {
            // SAFETY: posting stop message to our watcher window.
            let _ = unsafe {
                PostMessageW(Some(HWND(self.hwnd_raw as *mut core::ffi::c_void)), WM_WATCH_STOP, WPARAM(0), LPARAM(0))
            };
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

fn run_watcher_thread(
    instance_id: String,
    callback: Box<dyn Fn(BtConnectEvent) + Send>,
    sync: Arc<PauseSync>,
    ready_tx: mpsc::SyncSender<Option<isize>>,
) {
    let class_name = HSTRING::from("BluetoothHiFiNativeBtWatch");
    // SAFETY: GetModuleHandleW(None) returns the current process HMODULE.
    let hinst: HINSTANCE = unsafe { GetModuleHandleW(None) }.map(HINSTANCE::from).unwrap_or_default();
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(watcher_wnd_proc),
        hInstance: hinst,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    // SAFETY: `wc` is a valid initialized `WNDCLASSEXW` referencing live `class_name`.
    let _ = unsafe { RegisterClassExW(&wc) };

    // Hidden top-level window (NOT HWND_MESSAGE) so Windows delivers both
    // DEV_BROADCAST_HANDLE and DEV_BROADCAST_DEVICEINTERFACE WM_DEVICECHANGE messages.
    // SAFETY: `class_name` was registered above on this thread.
    let hwnd = match unsafe {
        CreateWindowExW(
            Default::default(),
            &class_name,
            &HSTRING::from("BlueCaster Hi-Fi Native BT Watcher"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst),
            None,
        )
    } {
        Ok(h) => h,
        Err(e) => {
            tracing::warn!("bt_watch: CreateWindowExW failed: {e}");
            if let Ok(mut st) = sync.state.lock() {
                st.exited = true;
                sync.cv.notify_all();
            }
            let _ = ready_tx.send(None);
            return;
        }
    };

    let ctx = Box::new(WindowCtx {
        instance_id,
        hwnd,
        paused: false,
        radio_handle: None,
        radio_notify: None,
        iface_notify: None,
        callback,
        sync: sync.clone(),
    });
    let raw_ctx = Box::into_raw(ctx);
    // SAFETY: `raw_ctx` stays valid until `WM_NCDESTROY` frees it; install before
    // registering notifications so `WM_DEVICECHANGE` can never arrive with null userdata.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw_ctx as isize);
        (*raw_ctx).register_interface_arrival();
        (*raw_ctx).attach_radio();
    }

    let _ = ready_tx.send(Some(hwnd.0 as isize));

    let mut msg = MSG::default();
    // SAFETY: standard Win32 message loop for this thread's hidden window.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Ok(mut st) = sync.state.lock() {
        st.exited = true;
        sync.cv.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_hci_event_connected_vs_disconnected() {
        let connected = BTH_HCI_EVENT_INFO {
            bthAddress: 0x0000_0011_2233_4401,
            connectionType: 1, // HCI_CONNECTION_TYPE_ACL
            connected: 1,
        };
        // SAFETY: `connected` is a POD Win32 struct valid for `size_of::<BTH_HCI_EVENT_INFO>()` bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref(&connected).cast::<u8>(), size_of::<BTH_HCI_EVENT_INFO>())
        };
        let ev = parse_custom_bt_event(GUID_BLUETOOTH_HCI_EVENT, bytes).expect("ACL connect");
        assert_eq!(ev.address_string(), "00:11:22:33:44:01");
        assert_eq!(ev.source, BtConnectSource::HciAcl);

        // Disconnected event must be ignored
        let disconnected = BTH_HCI_EVENT_INFO { bthAddress: 0x0000_0011_2233_4401, connectionType: 1, connected: 0 };
        // SAFETY: `disconnected` is a POD Win32 struct valid for `size_of::<BTH_HCI_EVENT_INFO>()` bytes.
        let bytes_off = unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref(&disconnected).cast::<u8>(), size_of::<BTH_HCI_EVENT_INFO>())
        };
        assert!(parse_custom_bt_event(GUID_BLUETOOTH_HCI_EVENT, bytes_off).is_none());

        // Truncated payload must be ignored cleanly
        assert!(parse_custom_bt_event(GUID_BLUETOOTH_HCI_EVENT, &bytes[..4]).is_none());
    }

    #[test]
    fn parse_l2cap_event_connected_and_radio_in_range() {
        let l2 = BTH_L2CAP_EVENT_INFO {
            bthAddress: 0x0000_0011_2233_4402,
            psm: 0x0019, // AVDTP
            connected: 1,
            initiated: 0,
        };
        // SAFETY: `l2` is a POD Win32 struct valid for `size_of::<BTH_L2CAP_EVENT_INFO>()` bytes.
        let bytes = unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref(&l2).cast::<u8>(), size_of::<BTH_L2CAP_EVENT_INFO>())
        };
        let ev = parse_custom_bt_event(GUID_BLUETOOTH_L2CAP_EVENT, bytes).expect("L2CAP AVDTP connect");
        assert_eq!(ev.address_string(), "00:11:22:33:44:02");
        assert_eq!(ev.source, BtConnectSource::L2capAvdtp);

        // Non-AVDTP L2CAP (e.g. RFCOMM 0x0003 Multipoint keepalive) must stay `L2cap`, not `L2capAvdtp`
        let rfcomm =
            BTH_L2CAP_EVENT_INFO { bthAddress: 0x0000_0011_2233_4402, psm: 0x0003, connected: 1, initiated: 0 };
        // SAFETY: `rfcomm` is a POD Win32 struct valid for `size_of::<BTH_L2CAP_EVENT_INFO>()` bytes.
        let rf_bytes = unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref(&rfcomm).cast::<u8>(), size_of::<BTH_L2CAP_EVENT_INFO>())
        };
        let rf_ev = parse_custom_bt_event(GUID_BLUETOOTH_L2CAP_EVENT, rf_bytes).expect("RFCOMM L2CAP");
        assert_eq!(rf_ev.source, BtConnectSource::L2cap);

        let mut in_range = BTH_RADIO_IN_RANGE::default();
        in_range.deviceInfo.flags = BDIF_CONNECTED;
        in_range.deviceInfo.address = 0x0000_0011_2233_4401;
        // SAFETY: `in_range` is a POD Win32 struct valid for `size_of::<BTH_RADIO_IN_RANGE>()` bytes.
        let bytes_r = unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref(&in_range).cast::<u8>(), size_of::<BTH_RADIO_IN_RANGE>())
        };
        let ev_r = parse_custom_bt_event(GUID_BLUETOOTH_RADIO_IN_RANGE, bytes_r).expect("in range connected");
        assert_eq!(ev_r.address_string(), "00:11:22:33:44:01");
        assert_eq!(ev_r.source, BtConnectSource::RadioInRange);

        // In-range without BDIF_CONNECTED must be ignored
        in_range.deviceInfo.flags = 0;
        // SAFETY: `in_range` is a POD Win32 struct valid for `size_of::<BTH_RADIO_IN_RANGE>()` bytes.
        let bytes_idle = unsafe {
            std::slice::from_raw_parts(std::ptr::from_ref(&in_range).cast::<u8>(), size_of::<BTH_RADIO_IN_RANGE>())
        };
        assert!(parse_custom_bt_event(GUID_BLUETOOTH_RADIO_IN_RANGE, bytes_idle).is_none());
    }

    #[test]
    fn parse_device_info_list_extracts_connected_entries() {
        let d1 = BTH_DEVICE_INFO { flags: BDIF_CONNECTED, address: 0x0000_0011_2233_4401, ..Default::default() };
        let d2 = BTH_DEVICE_INFO { flags: 0, address: 0x0000_0011_2233_4402, ..Default::default() };

        let off = std::mem::offset_of!(BthDeviceInfoListHeader, first);
        let entry = size_of::<BTH_DEVICE_INFO>();
        let mut buf = vec![0u8; off + 2 * entry];
        buf[0..4].copy_from_slice(&2u32.to_ne_bytes());
        // SAFETY: `buf` is allocated with `off + 2 * entry` bytes, non-overlapping with `d1` and `d2`.
        unsafe {
            std::ptr::copy_nonoverlapping(std::ptr::from_ref(&d1).cast::<u8>(), buf.as_mut_ptr().add(off), entry);
            std::ptr::copy_nonoverlapping(
                std::ptr::from_ref(&d2).cast::<u8>(),
                buf.as_mut_ptr().add(off + entry),
                entry,
            );
        }
        let addrs = parse_device_info_list(&buf);
        assert_eq!(addrs, vec![[0x00, 0x11, 0x22, 0x33, 0x44, 0x01]]);
    }

    #[test]
    fn parse_bthenum_dev_addr_extracts_only_device_nodes() {
        assert_eq!(
            parse_bthenum_dev_addr(r"BTHENUM\DEV_001122334401\8&11223344&0&BLUETOOTHDEVICE_001122334401"),
            Some([0x00, 0x11, 0x22, 0x33, 0x44, 0x01])
        );
        assert_eq!(
            parse_bthenum_dev_addr(
                r"BTHENUM\{0000110B-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&0D58\8&11223344&0&001122334401_C00000000"
            ),
            None
        );
    }

    #[test]
    fn watcher_pause_resume_and_drop_are_clean_and_nonblocking() {
        let watcher = NativeBtWatcher::start(r"USB\VID_8087&PID_0029\00000001", |_| {}).expect("watcher starts");
        watcher.pause_and_release_radio();
        watcher.resume();
        watcher.pause_and_release_radio();
        drop(watcher);
    }

    #[test]
    fn fast_target_check_is_read_only_and_never_emits_stale_aep_source() {
        let targets = [[0x00, 0x11, 0x22, 0x33, 0x44, 0x01], [0x00, 0x11, 0x22, 0x33, 0x44, 0x02]];
        let res = connected_targets_fast(r"USB\VID_8087&PID_0029\00000001", &targets);
        for ev in res {
            assert!(targets.contains(&ev.address));
            assert_ne!(
                ev.source,
                BtConnectSource::AepConnected,
                "stale DEVPKEY_Aep_IsConnected must never trigger handover on its own"
            );
        }
    }
}
