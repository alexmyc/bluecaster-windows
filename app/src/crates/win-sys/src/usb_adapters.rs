//! USB devices that may be Bluetooth adapters (the Windows part of v1
//! bt_adapter_enum.cpp)
//!
//! Every present USB device (GUID_DEVINTERFACE_USB_DEVICE, the interface the
//! hub registers for each device, whatever its driver) is listed with what
//! decides whether BlueCaster can use it: VID:PID, the USB class from its
//! compatible IDs, the driver that owns it (BTHUSB = Windows' Bluetooth,
//! WINUSB = usable by BlueCaster, a vendor driver, or none) with the INF name
//! and version (to check a restore), and for a WinUSB device the class of
//! interface 0 read through WinUSB (v1 is_bluetooth_class: E0/01/01, or
//! the vendor class FF/01/01 with the HCI endpoints, as on the ASUS BT400).
//! A device whose driver failed to start has no such interface and is
//! found among the USB enumerator's device nodes instead.
//!
//! Which VID:PID are Realtek chips is bt-host's chips table; this module
//! knows nothing of chips. `UsbDevice::looks_like_bluetooth` is v1's
//! "worth a log line" test without the chip table.
//!
//! Also holds the SetupAPI helpers the driver module shares.

use std::time::{Duration, Instant};

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_Child, CM_Get_DevNode_PropertyW, CM_Get_Sibling, CR_SUCCESS, DIGCF_ALLCLASSES, DIGCF_DEVICEINTERFACE,
    DIGCF_PRESENT, HDEVINFO, SETUP_DI_REGISTRY_PROPERTY, SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
    SP_DEVINFO_DATA, SPDRP_CLASS, SPDRP_COMPATIBLEIDS, SPDRP_DEVICEDESC, SPDRP_FRIENDLYNAME, SPDRP_HARDWAREID,
    SPDRP_LOWERFILTERS, SPDRP_MFG, SPDRP_SERVICE, SPDRP_UPPERFILTERS, SetupDiCreateDeviceInfoList,
    SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW, SetupDiGetDevicePropertyW,
    SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDeviceInfoW,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_BusReportedDeviceDesc, DEVPKEY_Device_CompatibleIds, DEVPKEY_Device_DriverDesc,
    DEVPKEY_Device_DriverInfPath, DEVPKEY_Device_DriverInfSection, DEVPKEY_Device_DriverProvider,
    DEVPKEY_Device_DriverVersion, DEVPROP_TYPE_STRING, DEVPROP_TYPE_STRING_LIST, DEVPROPTYPE,
};
use windows::Win32::Devices::Usb::{
    GUID_DEVINTERFACE_USB_DEVICE, PIPE_TRANSFER_TIMEOUT, USB_INTERFACE_DESCRIPTOR, USBD_PIPE_TYPE, UsbdPipeTypeBulk,
    UsbdPipeTypeInterrupt, WINUSB_INTERFACE_HANDLE, WINUSB_PIPE_INFORMATION, WINUSB_SETUP_PACKET,
    WinUsb_ControlTransfer, WinUsb_FlushPipe, WinUsb_Free, WinUsb_Initialize, WinUsb_QueryInterfaceSettings,
    WinUsb_QueryPipe, WinUsb_ReadPipe, WinUsb_SetPipePolicy,
};
use windows::Win32::Foundation::{
    CloseHandle, DEVPROPKEY, ERROR_INSUFFICIENT_BUFFER, ERROR_NO_MORE_ITEMS, GENERIC_READ, GENERIC_WRITE, HANDLE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::core::{GUID, HSTRING, PCWSTR, w};

use crate::device_health::{DevNodeStatus, UsbFunction};
use crate::driver::{DriverInfo, DriverKind};

/// Interface class / subclass / protocol of a USB device or interface
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbClass {
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

impl UsbClass {
    /// E0/01/01: Bluetooth programming interface (the standard class)
    pub const BLUETOOTH: UsbClass = UsbClass { class: 0xE0, subclass: 0x01, protocol: 0x01 };
    /// FF/01/01: vendor class some Broadcom-based adapters report
    pub const VENDOR_BLUETOOTH: UsbClass = UsbClass { class: 0xFF, subclass: 0x01, protocol: 0x01 };
}

impl std::fmt::Display for UsbClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:02X}/{:02X}/{:02X}", self.class, self.subclass, self.protocol)
    }
}

/// Interface 0 as WinUSB reports it (only for WinUSB-bound devices)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterfaceProbe {
    pub class: UsbClass,
    pub num_endpoints: u8,
    /// Interrupt IN (events), bulk IN and bulk OUT (ACL data) are present
    pub hci_endpoints: bool,
}

/// One present USB device
#[derive(Debug, Clone)]
pub struct UsbDevice {
    /// e.g. `USB\VID_0BDA&PID_8771\00E04C239987`; what the driver module and
    /// the helper take to name the device
    pub instance_id: String,
    /// Path of its GUID_DEVINTERFACE_USB_DEVICE interface (for CreateFile);
    /// empty for a device without an active one (its driver failed)
    pub device_path: String,
    pub vid: u16,
    pub pid: u16,
    /// FriendlyName, else the device description
    pub name: String,
    /// The product string the device itself reports, if any
    pub bus_reported_name: Option<String>,
    pub manufacturer: String,
    pub hardware_ids: Vec<String>,
    pub compatible_ids: Vec<String>,
    /// From the compatible IDs (`USB\Class_E0&SubClass_01&Prot_01`)
    pub usb_class: Option<UsbClass>,
    /// A composite device (`USB\COMPOSITE`): the classes of its functions'
    /// device nodes (the `MI_xx` children), from their compatible IDs
    pub function_classes: Vec<UsbClass>,
    pub driver: DriverInfo,
    pub driver_kind: DriverKind,
    /// Device Manager's problem code (28 = no driver, ...), None if fine
    pub problem_code: Option<u32>,
    /// WinUSB-bound devices only: interface 0, or why it could not be
    /// read ("open failed (error 5)" = another program uses the adapter)
    pub probe: Option<Result<InterfaceProbe, String>>,
    /// Device Manager's status: started, restart pending, the problem code
    /// (`problem_code` is its `problem`)
    pub status: DevNodeStatus,
    /// A composite device (`USB\COMPOSITE`): its functions (the `MI_xx`
    /// children) with their own drivers; empty for other devices
    pub functions: Vec<UsbFunction>,
}

impl UsbDevice {
    /// A function of this composite device on WinUSB while the device
    /// itself is not: WinUSB was given to one interface (Zadig's "List All
    /// Devices" lists them) instead of the device BlueCaster opens (issue
    /// #674). The first such function.
    pub fn winusb_function(&self) -> Option<&UsbFunction> {
        if self.driver_kind == DriverKind::WinUsb {
            return None;
        }
        self.functions.iter().find(|f| f.driver_kind == DriverKind::WinUsb)
    }

    /// The name to show: the product string the device reports, else
    /// FriendlyName / description. FriendlyName can be stale: a vendor
    /// driver's INF writes it and switching to WinUSB leaves it behind
    /// (a UB500 showed "TP-TP+ UB500 Adapter").
    pub fn display_name(&self) -> &str {
        self.bus_reported_name.as_deref().map(str::trim).filter(|n| !n.is_empty()).unwrap_or(&self.name)
    }

    /// The compatible IDs name the Bluetooth class (E0/01/01), whatever
    /// driver owns the device
    pub fn has_bluetooth_compat_id(&self) -> bool {
        self.compatible_ids.iter().any(|id| id.to_ascii_uppercase().starts_with(r"USB\CLASS_E0&SUBCLASS_01&PROT_01"))
    }

    /// Interface 0, read through WinUSB, is Bluetooth: Some(false) for the
    /// standard class, Some(true) for the vendor class FF/01/01 with the
    /// HCI endpoints (BTstack then needs the VID:PID registered), None if
    /// not Bluetooth or not probed
    pub fn winusb_bluetooth(&self) -> Option<bool> {
        match &self.probe {
            Some(Ok(p)) if p.class == UsbClass::BLUETOOTH => Some(false),
            Some(Ok(p)) if p.class == UsbClass::VENDOR_BLUETOOTH && p.hci_endpoints => Some(true),
            _ => None,
        }
    }

    /// Windows could not read the device's descriptors: it lists it under
    /// its placeholder VID 0000 ("Unknown USB Device (Device Descriptor
    /// Request Failed)") with a problem code. A chip whose firmware hung
    /// stays so until it loses power (issue #86)
    pub fn unreadable(&self) -> bool {
        self.vid == 0 && self.problem_code.is_some()
    }

    /// WinUSB refused to open the device for the probe: another program
    /// (v1, another BlueCaster) holds it
    pub fn in_use(&self) -> bool {
        matches!(&self.probe, Some(Err(e)) if e.starts_with("open failed (error 5)"))
    }

    /// Worth listing as a possible adapter: WinUSB-bound, Bluetooth class
    /// or compatible ID, or Windows' Bluetooth setup class. A vendor-class
    /// adapter without a driver is caught only by a VID known to bt-host's
    /// chip table, which the caller adds.
    pub fn looks_like_bluetooth(&self) -> bool {
        self.driver_kind == DriverKind::WinUsb || self.says_bluetooth()
    }

    /// The device itself or its driver says Bluetooth: the Bluetooth class
    /// or compatible ID, Windows' Bluetooth setup class, or interface 0 read
    /// through WinUSB. WinUSB alone does not: Windows puts it on other
    /// devices too (a USB-C dock's Billboard Device, class 11).
    pub fn says_bluetooth(&self) -> bool {
        self.driver_kind == DriverKind::Bluetooth
            || self.has_bluetooth_compat_id()
            || self.usb_class == Some(UsbClass::BLUETOOTH)
            || self.winusb_bluetooth().is_some()
    }

    /// The device says it is something else: its class (or, composite,
    /// every function's) is one no Bluetooth adapter has (audio, HID,
    /// storage, a phone's MTP or ADB, ...). A chip maker's VID alone then
    /// does not make it an adapter: a CSR headset charging, a MediaTek phone.
    /// No class known, the vendor class or any Bluetooth function: false.
    pub fn other_class(&self) -> bool {
        if self.has_bluetooth_compat_id() || self.function_classes.contains(&UsbClass::BLUETOOTH) {
            return false;
        }
        match self.usb_class {
            Some(c) => !c.may_be_bluetooth(),
            None => !self.function_classes.is_empty() && self.function_classes.iter().all(|c| !c.may_be_bluetooth()),
        }
    }
}

impl UsbDevice {
    /// Another vendor's driver owns a vendor-class device that does not
    /// say Bluetooth (FF/01/01): a chip's debug or update interface, such
    /// as Qualcomm's "USB Debug Interface" (0A12:4000) of an audio dongle.
    /// A chip maker's VID then does not make it an adapter.
    pub fn vendor_function(&self) -> bool {
        self.driver_kind == DriverKind::Other
            && matches!(self.usb_class, Some(c) if c.class == 0xFF && c != UsbClass::VENDOR_BLUETOOTH)
    }
}

impl UsbClass {
    /// A class a Bluetooth adapter may report: Bluetooth (E0), or the vendor
    /// class (FF) some report instead, but not Android's debug interface on
    /// it (FF/42: ADB, fastboot)
    pub fn may_be_bluetooth(self) -> bool {
        match self.class {
            0xE0 => true,
            0xFF => self.subclass != 0x42,
            // Miscellaneous / application-specific: unclear, kept
            0xEF | 0xFE => true,
            _ => false,
        }
    }
}

/// The classes of a composite device's functions: its child device nodes'
/// compatible IDs (bounded, as a broken tree could loop)
fn function_classes(devinst: u32) -> Vec<UsbClass> {
    let mut classes = Vec::new();
    let mut child = 0u32;
    // SAFETY: valid devinst and out pointer.
    if unsafe { CM_Get_Child(&mut child, devinst, 0) } != CR_SUCCESS {
        return classes;
    }
    for _ in 0..32 {
        if let Some(c) = node_compatible_ids(child).iter().find_map(|id| parse_usb_class_id(id)) {
            classes.push(c);
        }
        let mut next = 0u32;
        // SAFETY: valid devinst and out pointer.
        if unsafe { CM_Get_Sibling(&mut next, child, 0) } != CR_SUCCESS {
            break;
        }
        child = next;
    }
    classes
}

/// A device node's compatible IDs (DEVPKEY_Device_CompatibleIds)
fn node_compatible_ids(devinst: u32) -> Vec<String> {
    let mut ty = DEVPROPTYPE::default();
    let mut size = 0u32;
    // SAFETY: size query: no buffer, valid out pointers.
    let _ = unsafe { CM_Get_DevNode_PropertyW(devinst, &DEVPKEY_Device_CompatibleIds, &mut ty, None, &mut size, 0) };
    if size == 0 || size > 64 * 1024 {
        return Vec::new();
    }
    let mut buf = vec![0u16; (size as usize).div_ceil(2)];
    // SAFETY: a buffer of at least `size` bytes, valid out pointers.
    let cr = unsafe {
        CM_Get_DevNode_PropertyW(
            devinst,
            &DEVPKEY_Device_CompatibleIds,
            &mut ty,
            Some(buf.as_mut_ptr().cast()),
            &mut size,
            0,
        )
    };
    if cr != CR_SUCCESS || ty != DEVPROP_TYPE_STRING_LIST {
        return Vec::new();
    }
    parse_multi_sz(&buf)
}

/// All present USB devices (hubs included; filter with
/// `looks_like_bluetooth` and the chip table). With `probe_winusb`, each
/// WinUSB-bound device is opened for a moment to read interface 0; one in
/// use by another program (v1, or a running BlueCaster) cannot be opened and
/// says so in `probe`, nothing else happens to it.
///
/// A device whose function driver failed to start (Code 31, as a vendor
/// Bluetooth driver after a restore) has no active USB device interface;
/// those come from a second pass over the USB enumerator's device nodes,
/// with an empty `device_path` and their `problem_code`, so the adapter
/// can still be given WinUSB.
pub fn enumerate(probe_winusb: bool) -> windows::core::Result<Vec<UsbDevice>> {
    // SAFETY: interface class GUID and flags as documented; no window.
    let set = DevInfoSet(unsafe {
        SetupDiGetClassDevsW(
            Some(&GUID_DEVINTERFACE_USB_DEVICE),
            PCWSTR::null(),
            None,
            DIGCF_DEVICEINTERFACE | DIGCF_PRESENT,
        )
    }?);
    let mut result = Vec::new();
    for index in 0.. {
        let mut intf =
            SP_DEVICE_INTERFACE_DATA { cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32, ..Default::default() };
        // SAFETY: valid set, GUID and out structure with its size set.
        let next = unsafe { SetupDiEnumDeviceInterfaces(set.0, None, &GUID_DEVINTERFACE_USB_DEVICE, index, &mut intf) };
        if let Err(e) = next {
            if e.code() != ERROR_NO_MORE_ITEMS.to_hresult() {
                tracing::debug!("usb_adapters: SetupDiEnumDeviceInterfaces stopped: {e}");
            }
            break;
        }
        let Some((path, data)) = set.interface_detail(&intf) else { continue };
        let Some(instance_id) = set.instance_id(&data) else { continue };
        if let Some(d) = set.usb_device(&data, instance_id, path, probe_winusb) {
            result.push(d);
        }
    }
    match devices_without_interface(&result) {
        Ok(extra) => result.extend(extra),
        Err(e) => tracing::debug!("usb_adapters: listing USB device nodes failed: {e}"),
    }
    tracing::debug!(
        "usb_adapters: {} USB device(s), {} look like Bluetooth (probe {probe_winusb})",
        result.len(),
        result.iter().filter(|d| d.looks_like_bluetooth()).count()
    );
    Ok(result)
}

/// Present device nodes of the USB enumerator that `listed` does not have
/// (no active USB device interface: a failed or missing driver)
fn devices_without_interface(listed: &[UsbDevice]) -> windows::core::Result<Vec<UsbDevice>> {
    // SAFETY: enumerator name and flags as documented; no window.
    let set = DevInfoSet(unsafe { SetupDiGetClassDevsW(None, w!("USB"), None, DIGCF_ALLCLASSES | DIGCF_PRESENT) }?);
    let listed: Vec<&str> = listed.iter().map(|d| d.instance_id.as_str()).collect();
    let mut result = Vec::new();
    for index in 0.. {
        let mut data = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        // SAFETY: valid set; out structure with its size set.
        if let Err(e) = unsafe { SetupDiEnumDeviceInfo(set.0, index, &mut data) } {
            if e.code() != ERROR_NO_MORE_ITEMS.to_hresult() {
                tracing::debug!("usb_adapters: SetupDiEnumDeviceInfo stopped: {e}");
            }
            break;
        }
        let Some(instance_id) = set.instance_id(&data) else { continue };
        if !is_unlisted_usb_device(&instance_id, &listed) {
            continue;
        }
        if let Some(d) = set.usb_device(&data, instance_id, String::new(), false) {
            tracing::debug!(
                "usb_adapters: {} has no USB device interface (problem code {:?})",
                d.instance_id,
                d.problem_code
            );
            result.push(d);
        }
    }
    Ok(result)
}

/// A device node of the USB enumerator worth adding to the interface list:
/// a device with a VID:PID (not a root hub, not one interface of a
/// composite device, `&MI_xx`) not listed already
fn is_unlisted_usb_device(instance_id: &str, listed: &[&str]) -> bool {
    let upper = instance_id.to_ascii_uppercase();
    let Some(hw) = upper.strip_prefix(r"USB\").and_then(|rest| rest.split('\\').next()) else { return false };
    !hw.starts_with("ROOT_HUB")
        && !hw.contains("&MI_")
        && parse_vid_pid(hw).is_some()
        && !listed.iter().any(|l| l.eq_ignore_ascii_case(instance_id))
}

/// VID and PID from an instance ID or device path (`VID_0BDA&PID_8771`,
/// either case)
pub fn parse_vid_pid(s: &str) -> Option<(u16, u16)> {
    let upper = s.to_ascii_uppercase();
    let hex4 = |tag: &str| -> Option<u16> {
        let at = upper.find(tag)? + tag.len();
        u16::from_str_radix(upper.get(at..at + 4)?, 16).ok()
    };
    Some((hex4("VID_")?, hex4("PID_")?))
}

/// The class triple of a compatible ID `USB\Class_E0&SubClass_01&Prot_01`
/// (None for `USB\Class_E0&SubClass_01`, `USB\COMPOSITE`, ...)
pub fn parse_usb_class_id(id: &str) -> Option<UsbClass> {
    let upper = id.to_ascii_uppercase();
    let rest = upper.strip_prefix(r"USB\CLASS_")?;
    let mut parts = rest.split('&');
    let class = u8::from_str_radix(parts.next()?, 16).ok()?;
    let subclass = u8::from_str_radix(parts.next()?.strip_prefix("SUBCLASS_")?, 16).ok()?;
    let protocol = u8::from_str_radix(parts.next()?.strip_prefix("PROT_")?, 16).ok()?;
    Some(UsbClass { class, subclass, protocol })
}

/// Interface 0 of a WinUSB device: its class and whether it has the HCI
/// endpoints (v1 is_bluetooth_class / has_hci_endpoints)
fn probe_interface(path: &str) -> Result<InterfaceProbe, String> {
    tracing::debug!("usb_adapters: probing {path}");
    // SAFETY: NUL-terminated path; the handle is closed below.
    let file = unsafe {
        CreateFileW(
            &HSTRING::from(path),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|e| format!("open failed (error {})", win32_code(&e)))?;
    let file = OwnedHandle(file);
    let mut usb = WINUSB_INTERFACE_HANDLE::default();
    // SAFETY: an open, overlapped handle of a WinUSB device; out pointer.
    unsafe { WinUsb_Initialize(file.0, &mut usb) }
        .map_err(|e| format!("WinUsb_Initialize failed (error {})", win32_code(&e)))?;
    let mut desc = USB_INTERFACE_DESCRIPTOR::default();
    // SAFETY: initialised WinUSB handle; out structure.
    let settings = unsafe { WinUsb_QueryInterfaceSettings(usb, 0, &mut desc) };
    let result = match settings {
        Err(e) => Err(format!("interface query failed (error {})", win32_code(&e))),
        Ok(()) => {
            let (mut intr_in, mut bulk_in, mut bulk_out) = (false, false, false);
            for i in 0..desc.bNumEndpoints {
                let mut pipe = WINUSB_PIPE_INFORMATION::default();
                // SAFETY: initialised WinUSB handle; index below the count.
                if let Err(e) = unsafe { WinUsb_QueryPipe(usb, 0, i, &mut pipe) } {
                    tracing::debug!("usb_adapters: probe: WinUsb_QueryPipe({i}) failed (error {})", win32_code(&e));
                    continue;
                }
                tracing::debug!(
                    "usb_adapters: probe: pipe 0x{:02x} type {}, max packet {}, interval {}",
                    pipe.PipeId,
                    pipe.PipeType.0,
                    pipe.MaximumPacketSize,
                    pipe.Interval
                );
                let input = pipe.PipeId & 0x80 != 0;
                match pipe.PipeType {
                    t if t == UsbdPipeTypeInterrupt && input => intr_in = true,
                    t if t == UsbdPipeTypeBulk => {
                        if input {
                            bulk_in = true
                        } else {
                            bulk_out = true
                        }
                    }
                    USBD_PIPE_TYPE(_) => {}
                }
            }
            Ok(InterfaceProbe {
                class: UsbClass {
                    class: desc.bInterfaceClass,
                    subclass: desc.bInterfaceSubClass,
                    protocol: desc.bInterfaceProtocol,
                },
                num_endpoints: desc.bNumEndpoints,
                hci_endpoints: intr_in && bulk_in && bulk_out,
            })
        }
    };
    // SAFETY: initialised above and freed only here (before the file).
    let _ = unsafe { WinUsb_Free(usb) };
    tracing::debug!(
        "usb_adapters: probe: interface 0 alt {}, {} endpoint(s): {result:?}",
        desc.bAlternateSetting,
        desc.bNumEndpoints
    );
    result
}

/// HCI Read_BD_ADDR (OGF 4, OCF 9), no parameters
const READ_BD_ADDR: [u8; 3] = [0x09, 0x10, 0x00];

/// The Bluetooth address of a WinUSB adapter no program has open, in the
/// order it is written ("E8" first): one HCI Read_BD_ADDR and its answer,
/// no reset and nothing else sent. An adapter that needs its firmware first
/// may not answer, or answer with its ROM's address: the caller leaves
/// those out.
pub fn read_bd_addr(path: &str, timeout: Duration) -> Result<[u8; 6], String> {
    // SAFETY: NUL-terminated path; the handle is closed on drop.
    let file = unsafe {
        CreateFileW(
            &HSTRING::from(path),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
            None,
        )
    }
    .map_err(|e| format!("open failed (error {})", win32_code(&e)))?;
    let file = OwnedHandle(file);
    let mut usb = WINUSB_INTERFACE_HANDLE::default();
    // SAFETY: an open, overlapped handle of a WinUSB device; out pointer.
    unsafe { WinUsb_Initialize(file.0, &mut usb) }
        .map_err(|e| format!("WinUsb_Initialize failed (error {})", win32_code(&e)))?;
    let result = ask_bd_addr(usb, timeout);
    // SAFETY: initialised above and freed only here (before the file).
    let _ = unsafe { WinUsb_Free(usb) };
    result
}

/// See [`read_bd_addr`]: the command on the control pipe, the answer from
/// interface 0's interrupt pipe
fn ask_bd_addr(usb: WINUSB_INTERFACE_HANDLE, timeout: Duration) -> Result<[u8; 6], String> {
    let mut desc = USB_INTERFACE_DESCRIPTOR::default();
    // SAFETY: initialised WinUSB handle; out structure.
    unsafe { WinUsb_QueryInterfaceSettings(usb, 0, &mut desc) }
        .map_err(|e| format!("interface query failed (error {})", win32_code(&e)))?;
    let events = (0..desc.bNumEndpoints)
        .find_map(|i| {
            let mut pipe = WINUSB_PIPE_INFORMATION::default();
            // SAFETY: initialised WinUSB handle; index below the count.
            unsafe { WinUsb_QueryPipe(usb, 0, i, &mut pipe) }.ok()?;
            (pipe.PipeType == UsbdPipeTypeInterrupt && pipe.PipeId & 0x80 != 0).then_some(pipe.PipeId)
        })
        .ok_or("no event pipe")?;
    // A read ends after this long without data; the command likewise (the
    // control pipe waits 5 s otherwise)
    let slice: u32 = 100;
    for pipe in [0, events] {
        // SAFETY: initialised WinUSB handle; the value is a u32 as the policy takes.
        let _ = unsafe { WinUsb_SetPipePolicy(usb, pipe, PIPE_TRANSFER_TIMEOUT, 4, (&raw const slice).cast()) };
    }
    // Events left from before the adapter was closed
    // SAFETY: initialised WinUSB handle and a pipe of it.
    let _ = unsafe { WinUsb_FlushPipe(usb, events) };
    let setup = WINUSB_SETUP_PACKET {
        RequestType: 0x20, // host to device, class, device
        Request: 0,
        Value: 0,
        Index: 0,
        Length: READ_BD_ADDR.len() as u16,
    };
    let mut command = READ_BD_ADDR;
    let mut sent = 0u32;
    // SAFETY: initialised WinUSB handle; the buffer and the count outlive the call.
    unsafe { WinUsb_ControlTransfer(usb, setup, Some(&mut command), Some(&mut sent), None) }
        .map_err(|e| format!("command not sent (error {})", win32_code(&e)))?;
    let deadline = Instant::now() + timeout;
    let mut stream = Vec::new();
    let mut packet = [0u8; 512];
    while Instant::now() < deadline {
        let mut got = 0u32;
        // SAFETY: as above; a read that times out returns an error.
        if unsafe { WinUsb_ReadPipe(usb, events, Some(&mut packet), Some(&mut got), None) }.is_err() {
            continue;
        }
        stream.extend_from_slice(&packet[..got as usize]);
        if let Some(answer) = bd_addr_answer(&mut stream) {
            return answer.map_err(|status| format!("the controller refused (status 0x{status:02X})"));
        }
    }
    Err("no answer".into())
}

/// The answer to Read_BD_ADDR in a stream of HCI events: the address, or
/// the controller's error status; None while it has not come. Whole events
/// before it are dropped from `stream`, a part of one stays.
fn bd_addr_answer(stream: &mut Vec<u8>) -> Option<Result<[u8; 6], u8>> {
    const COMMAND_COMPLETE: u8 = 0x0E;
    const COMMAND_STATUS: u8 = 0x0F;
    let opcode = &READ_BD_ADDR[..2];
    while stream.len() >= 2 && stream.len() >= 2 + stream[1] as usize {
        let event: Vec<u8> = stream.drain(..2 + stream[1] as usize).collect();
        let params = &event[2..];
        match event[0] {
            // Num_HCI_Command_Packets, opcode, status, address (low byte first)
            COMMAND_COMPLETE if params.len() >= 4 && &params[1..3] == opcode => {
                if params[3] != 0 {
                    return Some(Err(params[3]));
                }
                let mut address: [u8; 6] = params.get(4..10)?.try_into().ok()?;
                address.reverse();
                return Some(Ok(address));
            }
            // Status, Num_HCI_Command_Packets, opcode: a refusal
            COMMAND_STATUS if params.len() >= 4 && &params[2..4] == opcode && params[0] != 0 => {
                return Some(Err(params[0]));
            }
            _ => {}
        }
    }
    None
}

/// The Win32 error code inside an HRESULT_FROM_WIN32 (or the HRESULT)
pub(crate) fn win32_code(e: &windows::core::Error) -> u32 {
    let hr = e.code().0 as u32;
    if hr & 0xFFFF_0000 == 0x8007_0000 { hr & 0xFFFF } else { hr }
}

/// `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`, as the registry writes GUIDs
pub fn format_guid(g: &GUID) -> String {
    format!(
        "{{{:08X}-{:04X}-{:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        g.data1,
        g.data2,
        g.data3,
        g.data4[0],
        g.data4[1],
        g.data4[2],
        g.data4[3],
        g.data4[4],
        g.data4[5],
        g.data4[6],
        g.data4[7]
    )
}

/// Strings of a REG_MULTI_SZ buffer (u16 units)
pub(crate) fn parse_multi_sz(data: &[u16]) -> Vec<String> {
    data.split(|&c| c == 0).take_while(|s| !s.is_empty()).map(String::from_utf16_lossy).collect()
}

pub(crate) struct OwnedHandle(pub(crate) HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: opened by CreateFileW and closed only here.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// A SetupAPI device information set, destroyed on drop (with any driver
/// lists built on it)
pub(crate) struct DevInfoSet(pub(crate) HDEVINFO);

impl Drop for DevInfoSet {
    fn drop(&mut self) {
        // SAFETY: the set was created by this wrapper's owner and is
        // destroyed only here.
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

impl DevInfoSet {
    /// A set holding just the device `instance_id` (present or not)
    pub(crate) fn open(instance_id: &str) -> windows::core::Result<(DevInfoSet, SP_DEVINFO_DATA)> {
        // SAFETY: no class, no window.
        let set = DevInfoSet(unsafe { SetupDiCreateDeviceInfoList(None, None) }?);
        let mut data = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        // SAFETY: valid set, NUL-terminated ID, out structure with its size.
        unsafe { SetupDiOpenDeviceInfoW(set.0, &HSTRING::from(instance_id), None, 0, Some(&mut data)) }?;
        Ok((set, data))
    }

    pub(crate) fn interface_detail(&self, intf: &SP_DEVICE_INTERFACE_DATA) -> Option<(String, SP_DEVINFO_DATA)> {
        let mut size = 0u32;
        // SAFETY: size query (no buffer); fails with INSUFFICIENT_BUFFER.
        let _ = unsafe { SetupDiGetDeviceInterfaceDetailW(self.0, intf, None, 0, Some(&mut size), None) };
        if (size as usize) < size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() {
            return None;
        }
        // u32 units keep the structure aligned
        let mut buf = vec![0u32; (size as usize).div_ceil(4)];
        let detail = buf.as_mut_ptr().cast::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>();
        // SAFETY: the buffer is at least `size` bytes and aligned; cbSize is
        // the fixed structure size, as the API requires.
        unsafe { (*detail).cbSize = size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32 };
        let mut data = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        // SAFETY: buffer of `size` bytes as queried; valid out structure.
        unsafe { SetupDiGetDeviceInterfaceDetailW(self.0, intf, Some(detail), size, None, Some(&mut data)) }.ok()?;
        // SAFETY: DevicePath is a NUL-terminated string inside the buffer,
        // which has `size` bytes in u16 units after its offset.
        let path = unsafe {
            let start = std::ptr::addr_of!((*detail).DevicePath).cast::<u16>();
            let units = (size as usize - (start as usize - detail as usize)) / 2;
            let s = std::slice::from_raw_parts(start, units);
            crate::autostart::utf16_string(s)
        };
        Some((path, data))
    }

    /// A device of the set as `enumerate` lists it; None without a VID:PID
    /// or for VMware's virtual USB controller adapters (as v1 skips them).
    /// The probe needs `path`, so runs only for a device with an interface.
    fn usb_device(
        &self,
        data: &SP_DEVINFO_DATA,
        instance_id: String,
        path: String,
        probe_winusb: bool,
    ) -> Option<UsbDevice> {
        let (vid, pid) = parse_vid_pid(&instance_id).or_else(|| parse_vid_pid(&path))?;
        if vid == 0x0E0F {
            tracing::debug!("usb_adapters: {instance_id}: VMware virtual device, skipped");
            return None;
        }
        let driver = self.driver_info(data);
        let driver_kind = DriverKind::classify(&driver.service, &driver.class_name);
        let compatible_ids = self.registry_multi_sz(data, SPDRP_COMPATIBLEIDS);
        let usb_class = compatible_ids.iter().find_map(|id| parse_usb_class_id(id));
        let composite = compatible_ids.iter().any(|id| id.eq_ignore_ascii_case(r"USB\COMPOSITE"));
        let function_classes = if composite { function_classes(data.DevInst) } else { Vec::new() };
        let functions = if composite { crate::device_health::functions(data.DevInst) } else { Vec::new() };
        let probe =
            (probe_winusb && driver_kind == DriverKind::WinUsb && !path.is_empty()).then(|| probe_interface(&path));
        let status = DevNodeStatus::of(data.DevInst);
        let device = UsbDevice {
            name: self
                .registry_string(data, SPDRP_FRIENDLYNAME)
                .or_else(|| self.registry_string(data, SPDRP_DEVICEDESC))
                .unwrap_or_default(),
            bus_reported_name: self.property_string(data, &DEVPKEY_Device_BusReportedDeviceDesc),
            manufacturer: self.registry_string(data, SPDRP_MFG).unwrap_or_default(),
            hardware_ids: self.registry_multi_sz(data, SPDRP_HARDWAREID),
            problem_code: status.problem,
            instance_id,
            device_path: path,
            vid,
            pid,
            compatible_ids,
            usb_class,
            function_classes,
            driver,
            driver_kind,
            probe,
            status,
            functions,
        };
        tracing::debug!(
            "usb_adapters: {} {:04X}:{:04X} {:?}: service {:?} ({:?}, {} {}), class {:?}, problem {:?}, \
             compatible Bluetooth ID {}, probe {:?} -> {}",
            device.instance_id,
            device.vid,
            device.pid,
            device.display_name(),
            device.driver.service,
            device.driver_kind,
            device.driver.inf_name,
            device.driver.version,
            device.usb_class.map(|c| c.to_string()),
            device.problem_code,
            device.has_bluetooth_compat_id(),
            device.probe,
            if device.looks_like_bluetooth() { "looks like Bluetooth" } else { "not Bluetooth by itself" }
        );
        if device.looks_like_bluetooth() || !device.functions.is_empty() {
            // VID:PID, flags, codes and services only: no instance ID
            tracing::debug!(
                "usb_adapters: {:04X}:{:04X} status: started {}, restart pending {}, problem {:?} (status 0x{:08X}); \
                 functions [{}]",
                device.vid,
                device.pid,
                device.status.started,
                device.status.need_restart,
                device.status.problem,
                device.status.problem_status.unwrap_or(0),
                device
                    .functions
                    .iter()
                    .map(|f| format!(
                        "MI_{:02X} {} {:?} problem {:?}",
                        f.interface.unwrap_or(0xFF),
                        f.driver.service,
                        f.class.map(|c| c.to_string()),
                        f.status.problem
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Some(device)
    }

    pub(crate) fn instance_id(&self, data: &SP_DEVINFO_DATA) -> Option<String> {
        let mut buf = [0u16; 512];
        let mut needed = 0u32;
        // SAFETY: valid set and element; the buffer length is passed.
        unsafe { SetupDiGetDeviceInstanceIdW(self.0, data, Some(&mut buf), Some(&mut needed)) }.ok()?;
        Some(crate::autostart::utf16_string(&buf))
    }

    fn registry_raw(&self, data: &SP_DEVINFO_DATA, prop: SETUP_DI_REGISTRY_PROPERTY) -> Option<Vec<u16>> {
        let mut needed = 0u32;
        // SAFETY: size query without a buffer.
        let first = unsafe { SetupDiGetDeviceRegistryPropertyW(self.0, data, prop, None, None, Some(&mut needed)) };
        match first {
            Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
            _ => return None, // absent (or empty)
        }
        let mut buf = vec![0u8; needed as usize + 4];
        // SAFETY: buffer of the size queried (plus spare).
        unsafe { SetupDiGetDeviceRegistryPropertyW(self.0, data, prop, None, Some(&mut buf), Some(&mut needed)) }
            .ok()?;
        buf.truncate(needed as usize);
        Some(buf.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect())
    }

    pub(crate) fn registry_string(&self, data: &SP_DEVINFO_DATA, prop: SETUP_DI_REGISTRY_PROPERTY) -> Option<String> {
        let s = crate::autostart::utf16_string(&self.registry_raw(data, prop)?);
        (!s.is_empty()).then_some(s)
    }

    pub(crate) fn registry_multi_sz(&self, data: &SP_DEVINFO_DATA, prop: SETUP_DI_REGISTRY_PROPERTY) -> Vec<String> {
        self.registry_raw(data, prop).map(|d| parse_multi_sz(&d)).unwrap_or_default()
    }

    /// A string device property (DEVPKEY_*), None if absent
    pub(crate) fn property_string(&self, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> Option<String> {
        let mut ty = DEVPROPTYPE::default();
        let mut buf = vec![0u8; 1024];
        let mut needed = 0u32;
        loop {
            // SAFETY: valid set, element and key; the buffer length is
            // passed.
            let r =
                unsafe { SetupDiGetDevicePropertyW(self.0, data, key, &mut ty, Some(&mut buf), Some(&mut needed), 0) };
            match r {
                Ok(()) => break,
                Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && needed as usize > buf.len() => {
                    buf.resize(needed as usize, 0)
                }
                Err(_) => return None,
            }
        }
        if ty != DEVPROP_TYPE_STRING {
            return None;
        }
        buf.truncate(needed as usize);
        let units: Vec<u16> = buf.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
        let s = crate::autostart::utf16_string(&units);
        (!s.is_empty()).then_some(s)
    }

    /// A UINT32 device property, None if absent or of another type
    pub(crate) fn property_u32(&self, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> Option<u32> {
        let mut ty = DEVPROPTYPE::default();
        let mut buf = [0u8; 4];
        // SAFETY: valid set, element and key; the buffer length is passed.
        unsafe { SetupDiGetDevicePropertyW(self.0, data, key, &mut ty, Some(&mut buf), None, 0) }.ok()?;
        (ty == windows::Win32::Devices::Properties::DEVPROP_TYPE_UINT32).then(|| u32::from_le_bytes(buf))
    }

    /// A GUID device property, None if absent or of another type
    pub(crate) fn property_guid(&self, data: &SP_DEVINFO_DATA, key: &DEVPROPKEY) -> Option<GUID> {
        let mut ty = DEVPROPTYPE::default();
        let mut buf = [0u8; 16];
        // SAFETY: valid set, element and key; the buffer length is passed.
        unsafe { SetupDiGetDevicePropertyW(self.0, data, key, &mut ty, Some(&mut buf), None, 0) }.ok()?;
        if ty != windows::Win32::Devices::Properties::DEVPROP_TYPE_GUID {
            return None;
        }
        let [a0, a1, a2, a3, b0, b1, c0, c1, d @ ..] = buf;
        Some(GUID::from_values(
            u32::from_le_bytes([a0, a1, a2, a3]),
            u16::from_le_bytes([b0, b1]),
            u16::from_le_bytes([c0, c1]),
            d,
        ))
    }

    /// The driver that owns the device now (all fields empty if none)
    pub(crate) fn driver_info(&self, data: &SP_DEVINFO_DATA) -> DriverInfo {
        let class_guid = if data.ClassGuid == GUID::zeroed() { String::new() } else { format_guid(&data.ClassGuid) };
        DriverInfo {
            upper_filters: self.registry_multi_sz(data, SPDRP_UPPERFILTERS),
            lower_filters: self.registry_multi_sz(data, SPDRP_LOWERFILTERS),
            class_upper_filters: class_filters(&class_guid, "UpperFilters"),
            class_lower_filters: class_filters(&class_guid, "LowerFilters"),
            service: self.registry_string(data, SPDRP_SERVICE).unwrap_or_default(),
            inf_name: self.property_string(data, &DEVPKEY_Device_DriverInfPath).unwrap_or_default(),
            inf_section: self.property_string(data, &DEVPKEY_Device_DriverInfSection).unwrap_or_default(),
            version: self.property_string(data, &DEVPKEY_Device_DriverVersion).unwrap_or_default(),
            provider: self.property_string(data, &DEVPKEY_Device_DriverProvider).unwrap_or_default(),
            description: self.property_string(data, &DEVPKEY_Device_DriverDesc).unwrap_or_default(),
            class_name: self.registry_string(data, SPDRP_CLASS).unwrap_or_default(),
            class_guid,
        }
    }
}

/// The filter drivers a setup class puts on all its devices (`value`:
/// UpperFilters or LowerFilters of the class's key); none for no class
fn class_filters(class_guid: &str, value: &str) -> Vec<String> {
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_MULTI_SZ, RegGetValueW};
    if class_guid.is_empty() {
        return Vec::new();
    }
    let key = HSTRING::from(format!(r"SYSTEM\CurrentControlSet\Control\Class\{class_guid}"));
    let name = HSTRING::from(value);
    let mut size = 0u32;
    // SAFETY: size query: no data buffer, valid out pointer.
    let err =
        unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, &key, &name, RRF_RT_REG_MULTI_SZ, None, None, Some(&mut size)) };
    if err != ERROR_SUCCESS || size == 0 || size > 64 * 1024 {
        return Vec::new();
    }
    let mut data = vec![0u16; (size as usize).div_ceil(2) + 1];
    let mut got = (data.len() * 2) as u32;
    // SAFETY: `data` holds `got` bytes.
    let err = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            &key,
            &name,
            RRF_RT_REG_MULTI_SZ,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut got),
        )
    };
    if err != ERROR_SUCCESS {
        return Vec::new();
    }
    data.truncate((got as usize).div_ceil(2));
    parse_multi_sz(&data)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run by hand: asks every device on WinUSB (opens the free ones for a
    /// moment). cargo test -p win-sys asks_winusb_devices -- --ignored --nocapture
    #[test]
    #[ignore]
    fn asks_winusb_devices_for_their_address() {
        for d in enumerate(false).unwrap().iter().filter(|d| d.driver_kind == DriverKind::WinUsb) {
            let t = Instant::now();
            let answer = read_bd_addr(&d.device_path, Duration::from_millis(300)).map(|_| "an address");
            println!("{:04X}:{:04X}: {answer:?} after {} ms", d.vid, d.pid, t.elapsed().as_millis());
        }
    }

    #[test]
    fn finds_the_address_among_other_events() {
        // A vendor event, then the answer in two packets
        let mut stream = vec![0xFF, 0x02, 0x17, 0x00, 0x0E, 0x0A, 0x01, 0x09, 0x10];
        assert_eq!(bd_addr_answer(&mut stream), None);
        assert_eq!(stream, [0x0E, 0x0A, 0x01, 0x09, 0x10]);
        stream.extend([0x00, 0x00, 0x20, 0xC8, 0xB8, 0x48, 0xE8]);
        assert_eq!(bd_addr_answer(&mut stream), Some(Ok([0xE8, 0x48, 0xB8, 0xC8, 0x20, 0x00])));
        // Another command's answer is not it
        let mut other = vec![0x0E, 0x04, 0x01, 0x03, 0x0C, 0x00];
        assert_eq!(bd_addr_answer(&mut other), None);
        assert!(other.is_empty());
        // Refused: Command Complete with a status, or Command Status
        assert_eq!(bd_addr_answer(&mut vec![0x0E, 0x04, 0x01, 0x09, 0x10, 0x0C]), Some(Err(0x0C)));
        assert_eq!(bd_addr_answer(&mut vec![0x0F, 0x04, 0x01, 0x01, 0x09, 0x10]), Some(Err(0x01)));
        assert_eq!(bd_addr_answer(&mut vec![0x0F, 0x04, 0x00, 0x01, 0x09, 0x10]), None);
    }

    #[test]
    fn vid_pid_from_ids_and_paths() {
        assert_eq!(parse_vid_pid(r"USB\VID_0BDA&PID_8771\00E04C239987"), Some((0x0BDA, 0x8771)));
        assert_eq!(
            parse_vid_pid(r"\\?\usb#vid_2357&pid_0604#00e04c000001#{a5dcbf10-6530-11d2-901f-00c04fb951ed}"),
            Some((0x2357, 0x0604))
        );
        assert_eq!(parse_vid_pid(r"USB\ROOT_HUB30\4&1234"), None);
        assert_eq!(parse_vid_pid(r"USB\VID_0BDA&PID_87"), None);
    }

    #[test]
    fn class_from_compatible_ids() {
        assert_eq!(parse_usb_class_id(r"USB\Class_E0&SubClass_01&Prot_01"), Some(UsbClass::BLUETOOTH));
        assert_eq!(parse_usb_class_id(r"USB\Class_ff&SubClass_01&Prot_01"), Some(UsbClass::VENDOR_BLUETOOTH));
        assert_eq!(parse_usb_class_id(r"USB\Class_E0&SubClass_01"), None);
        assert_eq!(parse_usb_class_id(r"USB\COMPOSITE"), None);
        assert_eq!(UsbClass::BLUETOOTH.to_string(), "E0/01/01");
    }

    #[test]
    fn other_classes_are_told_apart() {
        let class = |id: &str| parse_usb_class_id(id).unwrap();
        let mut d = UsbDevice {
            instance_id: r"USB\VID_0A12&PID_1243\1".into(),
            device_path: String::new(),
            vid: 0x0A12,
            pid: 0x1243,
            name: String::new(),
            bus_reported_name: None,
            manufacturer: String::new(),
            hardware_ids: vec![],
            compatible_ids: vec![],
            usb_class: None,
            function_classes: vec![],
            driver: DriverInfo::default(),
            driver_kind: DriverKind::None,
            problem_code: None,
            probe: None,
            status: DevNodeStatus::default(),
            functions: vec![],
        };
        // Nothing known, the vendor class (a BT400): may be an adapter
        assert!(!d.other_class());
        d.usb_class = Some(UsbClass::VENDOR_BLUETOOTH);
        assert!(!d.other_class());
        // A CSR headset charging (HID), a phone in MTP mode, mass storage
        for id in [
            r"USB\Class_03&SubClass_00&Prot_00",
            r"USB\Class_06&SubClass_01&Prot_01",
            r"USB\Class_08&SubClass_06&Prot_50",
        ] {
            d.usb_class = Some(class(id));
            assert!(d.other_class(), "{id}");
        }
        // Composite: a phone (MTP + ADB) is something else; a combo card
        // with a Bluetooth function, or a function of unknown kind, is not
        d.usb_class = None;
        d.function_classes =
            vec![class(r"USB\Class_06&SubClass_01&Prot_01"), class(r"USB\Class_FF&SubClass_42&Prot_01")];
        assert!(d.other_class());
        d.function_classes = vec![UsbClass::BLUETOOTH, class(r"USB\Class_E0&SubClass_01&Prot_01")];
        assert!(!d.other_class());
        d.function_classes =
            vec![class(r"USB\Class_03&SubClass_00&Prot_00"), class(r"USB\Class_FF&SubClass_00&Prot_00")];
        assert!(!d.other_class());
        // The Bluetooth compatible ID always wins
        d.function_classes = vec![];
        d.usb_class = Some(class(r"USB\Class_03&SubClass_00&Prot_00"));
        d.compatible_ids = vec![r"USB\Class_E0&SubClass_01&Prot_01".into()];
        assert!(!d.other_class());
    }

    #[test]
    fn devices_on_winusb_or_a_vendor_driver_that_are_no_adapter() {
        let class = |id: &str| parse_usb_class_id(id).unwrap();
        let mut d = UsbDevice {
            instance_id: r"USB\VID_2109&PID_8822\1".into(),
            device_path: String::new(),
            vid: 0x2109,
            pid: 0x8822,
            name: String::new(),
            bus_reported_name: None,
            manufacturer: String::new(),
            hardware_ids: vec![],
            compatible_ids: vec![],
            usb_class: Some(class(r"USB\Class_11&SubClass_00&Prot_00")),
            function_classes: vec![],
            driver: DriverInfo::default(),
            driver_kind: DriverKind::WinUsb,
            problem_code: None,
            probe: None,
            status: DevNodeStatus::default(),
            functions: vec![],
        };
        // A USB-C Billboard Device, on WinUSB by Windows: it only looks
        // like an adapter, and says it is something else
        assert!(d.looks_like_bluetooth());
        assert!(!d.says_bluetooth());
        assert!(d.other_class());
        // An adapter put on WinUSB: the Bluetooth or the vendor class
        d.usb_class = Some(UsbClass::BLUETOOTH);
        assert!(d.says_bluetooth());
        d.usb_class = Some(UsbClass::VENDOR_BLUETOOTH);
        assert!(d.looks_like_bluetooth());
        assert!(!d.other_class());
        // Qualcomm's USB Debug Interface: FF/00/00 with its own driver
        d.vid = 0x0A12;
        d.pid = 0x4000;
        d.usb_class = Some(class(r"USB\Class_FF&SubClass_00&Prot_00"));
        d.driver_kind = DriverKind::Other;
        assert!(d.vendor_function());
        // A vendor-class adapter with its vendor's driver, or with none
        d.usb_class = Some(UsbClass::VENDOR_BLUETOOTH);
        assert!(!d.vendor_function());
        d.usb_class = Some(class(r"USB\Class_FF&SubClass_00&Prot_00"));
        d.driver_kind = DriverKind::None;
        assert!(!d.vendor_function());
    }

    #[test]
    fn guid_and_multi_sz_formats() {
        let g = GUID::from_u128(0x88BAE032_5A81_49F0_BC3D_A4FF138216D6);
        assert_eq!(format_guid(&g), "{88BAE032-5A81-49F0-BC3D-A4FF138216D6}");
        let data: Vec<u16> = "a\0bc\0\0".encode_utf16().collect();
        assert_eq!(parse_multi_sz(&data), ["a", "bc"]);
        assert!(parse_multi_sz(&[0, 0]).is_empty());
    }

    #[test]
    fn devnodes_added_without_interface() {
        let listed = [r"USB\VID_0BDA&PID_8771\00E04C239987"];
        // TP-Link UB500 whose vendor driver failed (Code 31): no interface
        assert!(is_unlisted_usb_device(r"USB\VID_2357&PID_0604\00E04C000001", &listed));
        // already listed through its interface (any case)
        assert!(!is_unlisted_usb_device(r"usb\vid_0bda&pid_8771\00e04c239987", &listed));
        // root hubs, a composite device's interfaces, other enumerators
        assert!(!is_unlisted_usb_device(r"USB\ROOT_HUB30\4&1234&0&0", &listed));
        assert!(!is_unlisted_usb_device(r"USB\VID_8087&PID_0026&MI_00\6&2B0A&0&0000", &listed));
        assert!(!is_unlisted_usb_device(r"BTH\MS_BTHPAN\7&1234", &listed));
        assert!(!is_unlisted_usb_device(r"USB\VID_8087&PID", &listed));
    }

    /// A UB500 with TP-Link's BTHUSB driver failed (Code 31), as the second
    /// pass lists it: still offered as an adapter
    #[test]
    fn failed_driver_still_looks_like_bluetooth() {
        let driver = DriverInfo {
            service: "BTHUSB".into(),
            inf_name: "oem91.inf".into(),
            class_name: "Bluetooth".into(),
            ..Default::default()
        };
        let mut d = UsbDevice {
            instance_id: r"USB\VID_2357&PID_0604\00E04C000001".into(),
            device_path: String::new(),
            vid: 0x2357,
            pid: 0x0604,
            name: "TP-Link Bluetooth USB Adapter".into(),
            bus_reported_name: None,
            manufacturer: String::new(),
            hardware_ids: vec![],
            compatible_ids: vec![r"USB\Class_E0&SubClass_01&Prot_01".into(), r"USB\Class_E0&SubClass_01".into()],
            usb_class: Some(UsbClass::BLUETOOTH),
            function_classes: vec![],
            driver_kind: DriverKind::classify(&driver.service, &driver.class_name),
            driver,
            problem_code: Some(31),
            probe: None,
            status: DevNodeStatus::default(),
            functions: vec![],
        };
        assert_eq!(d.driver_kind, DriverKind::Bluetooth);
        assert!(d.looks_like_bluetooth());
        assert!(!d.unreadable());
        // no driver left at all: the compatible ID still tells
        d.driver = DriverInfo::default();
        d.driver_kind = DriverKind::None;
        assert!(d.looks_like_bluetooth());
        // Windows could not read it: its placeholder VID, Code 43 (issue #86)
        d.instance_id = r"USB\VID_0000&PID_0002\5&2C6E2E2E&0&10".into();
        (d.vid, d.pid) = parse_vid_pid(&d.instance_id).unwrap();
        d.problem_code = Some(43);
        assert!(d.unreadable());
    }

    /// MediaTek's composite adapter (issue #674): WinUSB given to its first
    /// function while the device stays on usbccgp
    #[test]
    fn winusb_on_a_function_instead_of_the_device() {
        let function = |mi: u8, service: &str| UsbFunction {
            instance_id: format!(r"USB\VID_0E8D&PID_0616&MI_{mi:02X}\7&1&0&000{mi}"),
            interface: Some(mi),
            class: Some(UsbClass::BLUETOOTH),
            driver: DriverInfo { service: service.into(), ..Default::default() },
            driver_kind: DriverKind::classify(service, ""),
            status: DevNodeStatus::default(),
        };
        let mut d = UsbDevice {
            instance_id: r"USB\VID_0E8D&PID_0616\000000000".into(),
            device_path: String::new(),
            vid: 0x0E8D,
            pid: 0x0616,
            name: String::new(),
            bus_reported_name: None,
            manufacturer: String::new(),
            hardware_ids: vec![],
            compatible_ids: vec![r"USB\COMPOSITE".into()],
            usb_class: None,
            function_classes: vec![UsbClass::BLUETOOTH],
            driver: DriverInfo { service: "usbccgp".into(), ..Default::default() },
            driver_kind: DriverKind::Other,
            problem_code: None,
            probe: None,
            status: DevNodeStatus::default(),
            functions: vec![function(0, "BTHUSB"), function(1, "BTHUSB")],
        };
        // As Windows sets it up: no confusion
        assert_eq!(d.winusb_function(), None);
        // WinUSB on MI_00
        d.functions[0] = function(0, "WinUSB");
        assert_eq!(d.winusb_function().and_then(|f| f.interface), Some(0));
        // The device itself on WinUSB has no functions any more; if a stale
        // list said otherwise, the device is what counts
        d.driver_kind = DriverKind::WinUsb;
        assert_eq!(d.winusb_function(), None);
    }

    /// Read-only enumeration; WinUSB devices in use (e.g. by v1) are only
    /// reported as such
    #[test]
    fn enumerate_runs() {
        let devices = enumerate(true).unwrap();
        for d in devices.iter().filter(|d| d.looks_like_bluetooth()) {
            eprintln!(
                "{:04X}:{:04X} {} [{}] driver={} {} {} kind={:?} class={:?} probe={:?}",
                d.vid,
                d.pid,
                d.name,
                d.instance_id,
                d.driver.service,
                d.driver.inf_name,
                d.driver.version,
                d.driver_kind,
                d.usb_class,
                d.probe
            );
        }
    }
}
