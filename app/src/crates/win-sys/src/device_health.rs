//! What Windows knows of a device node beyond its driver: Device Manager's
//! status (started, problem code, restart pending), the functions of a
//! composite USB device with their own drivers, and the order in which a
//! device that does not run is brought up again (the repair ladder).
//!
//! The reads here need no administrator rights and change nothing. The
//! rules (`working`, the ladder) take plain values, so they are tested
//! without a device; the steps that change a device are in the driver
//! module and run only in the elevated helper.

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_DEVNODE_STATUS_FLAGS, CM_Get_Child, CM_Get_DevNode_PropertyW, CM_Get_DevNode_Status, CM_Get_Device_IDW,
    CM_Get_Parent, CM_Get_Sibling, CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CM_PROB, CR_SUCCESS, DN_DRIVER_LOADED,
    DN_HAS_PROBLEM, DN_NEED_RESTART, DN_STARTED,
};
use windows::Win32::Devices::Properties::{
    DEVPKEY_Device_ProblemStatus, DEVPROP_TYPE_INT32, DEVPROP_TYPE_NTSTATUS, DEVPROP_TYPE_UINT32, DEVPROPTYPE,
};

use windows::core::HSTRING;

use crate::driver::{DriverInfo, DriverKind};
use crate::usb_adapters::{DevInfoSet, UsbClass, parse_usb_class_id};

/// Device Manager's problem codes (CM_PROB_*, as Microsoft documents them)
/// that BlueCaster tells apart
pub mod problem {
    /// "This device is not configured correctly"
    pub const NOT_CONFIGURED: u32 = 1;
    /// "This device cannot start"
    pub const FAILED_START: u32 = 10;
    /// "This device cannot work properly until you restart your computer"
    pub const NEED_RESTART: u32 = 14;
    /// "This device is disabled"
    pub const DISABLED: u32 = 22;
    /// "This device is not present, is not working properly, or does not
    /// have all its drivers installed"
    pub const DEVICE_NOT_THERE: u32 = 24;
    /// "The drivers for this device are not installed"
    pub const FAILED_INSTALL: u32 = 28;
    /// "This device is disabled because the firmware of the device did not
    /// give it the required resources"
    pub const HARDWARE_DISABLED: u32 = 29;
    /// "This device is not working properly because Windows cannot load the
    /// drivers required for this device"
    pub const FAILED_ADD: u32 = 31;
    /// "Windows has stopped this device because it has reported problems"
    pub const FAILED_POST_START: u32 = 43;
    /// "Currently, this hardware device is not connected to the computer"
    pub const PHANTOM: u32 = 45;
}

/// Device Manager's view of a device node
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DevNodeStatus {
    /// Plugged in (a device node Windows remembers is not)
    pub present: bool,
    /// DN_STARTED: its driver runs it
    pub started: bool,
    /// DN_DRIVER_LOADED
    pub driver_loaded: bool,
    /// DN_NEED_RESTART: a driver change waits for a restart of the device
    /// (or of Windows), with or without problem code 14
    pub need_restart: bool,
    /// The problem code while DN_HAS_PROBLEM is set
    pub problem: Option<u32>,
    /// DEVPKEY_Device_ProblemStatus: the NTSTATUS behind the problem
    pub problem_status: Option<u32>,
}

impl DevNodeStatus {
    /// Disabled by the user or a program (Device Manager's "Disable device")
    pub fn disabled(&self) -> bool {
        self.problem == Some(problem::DISABLED)
    }

    /// A driver change that has not taken effect yet
    pub fn restart_pending(&self) -> bool {
        self.need_restart || self.problem == Some(problem::NEED_RESTART)
    }

    /// The device runs: started, no problem, nothing pending
    pub fn working(&self) -> bool {
        self.present && self.started && self.problem.is_none() && !self.need_restart
    }

    /// The status of a present device node (`present` false if it is not)
    pub fn of(devinst: u32) -> DevNodeStatus {
        let mut flags = CM_DEVNODE_STATUS_FLAGS::default();
        let mut code = CM_PROB::default();
        // SAFETY: valid out pointers; an unknown devinst only returns an error.
        if unsafe { CM_Get_DevNode_Status(&mut flags, &mut code, devinst, 0) } != CR_SUCCESS {
            return DevNodeStatus::default();
        }
        let has = |f: CM_DEVNODE_STATUS_FLAGS| flags.0 & f.0 != 0;
        let problem = (has(DN_HAS_PROBLEM) && code.0 != 0).then_some(code.0);
        DevNodeStatus {
            present: true,
            started: has(DN_STARTED),
            driver_loaded: has(DN_DRIVER_LOADED),
            need_restart: has(DN_NEED_RESTART),
            problem,
            problem_status: problem.and_then(|_| problem_status(devinst)),
        }
    }
}

/// DEVPKEY_Device_ProblemStatus of a device node (an NTSTATUS), if it has one
fn problem_status(devinst: u32) -> Option<u32> {
    let mut ty = DEVPROPTYPE::default();
    let mut buf = [0u8; 4];
    let mut size = 4u32;
    // SAFETY: valid key, out type and a buffer of the size passed.
    let cr = unsafe {
        CM_Get_DevNode_PropertyW(devinst, &DEVPKEY_Device_ProblemStatus, &mut ty, Some(buf.as_mut_ptr()), &mut size, 0)
    };
    let number = [DEVPROP_TYPE_NTSTATUS, DEVPROP_TYPE_UINT32, DEVPROP_TYPE_INT32].contains(&ty);
    (cr == CR_SUCCESS && size == 4 && number).then(|| u32::from_le_bytes(buf)).filter(|&s| s != 0)
}

/// One function of a composite USB device: the `MI_xx` child device node
/// usbccgp makes for an interface (or a group of interfaces), with its own
/// driver
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbFunction {
    /// `USB\VID_0E8D&PID_0616&MI_00\...`: what the driver module and the
    /// helper take to name it (never logged)
    pub instance_id: String,
    /// The first interface number of the function (`MI_00` -> 0)
    pub interface: Option<u8>,
    /// From its compatible IDs
    pub class: Option<UsbClass>,
    pub driver: DriverInfo,
    pub driver_kind: DriverKind,
    pub status: DevNodeStatus,
}

/// The interface number of a function's instance ID (`&MI_02` -> 2)
pub fn interface_number(instance_id: &str) -> Option<u8> {
    let upper = instance_id.to_ascii_uppercase();
    let at = upper.find("&MI_")? + 4;
    u8::from_str_radix(upper.get(at..at + 2)?, 16).ok()
}

/// The device node of a present device, by its instance ID
pub(crate) fn locate(instance_id: &str) -> Option<u32> {
    let mut devinst = 0u32;
    // SAFETY: NUL-terminated ID and out pointer.
    let cr = unsafe { CM_Locate_DevNodeW(&mut devinst, &HSTRING::from(instance_id), CM_LOCATE_DEVNODE_NORMAL) };
    (cr == CR_SUCCESS).then_some(devinst)
}

/// The parent device node (a USB device's hub, a function's device)
pub(crate) fn parent(devinst: u32) -> Option<u32> {
    let mut parent = 0u32;
    // SAFETY: valid devinst and out pointer.
    (unsafe { CM_Get_Parent(&mut parent, devinst, 0) } == CR_SUCCESS).then_some(parent)
}

/// The device instance ID of a device node
pub(crate) fn device_id(devinst: u32) -> Option<String> {
    let mut id = [0u16; 512];
    // SAFETY: valid devinst; the buffer length is passed.
    if unsafe { CM_Get_Device_IDW(devinst, &mut id, 0) } != CR_SUCCESS {
        return None;
    }
    let s = crate::autostart::utf16_string(&id);
    (!s.is_empty()).then_some(s)
}

/// The functions of a composite device (its child device nodes), bounded as
/// a broken tree could loop
pub(crate) fn functions(devinst: u32) -> Vec<UsbFunction> {
    let mut list = Vec::new();
    let mut child = 0u32;
    // SAFETY: valid devinst and out pointer.
    if unsafe { CM_Get_Child(&mut child, devinst, 0) } != CR_SUCCESS {
        return list;
    }
    for _ in 0..32 {
        if let Some(f) = function(child) {
            list.push(f);
        }
        let mut next = 0u32;
        // SAFETY: valid devinst and out pointer.
        if unsafe { CM_Get_Sibling(&mut next, child, 0) } != CR_SUCCESS {
            break;
        }
        child = next;
    }
    list
}

fn function(devinst: u32) -> Option<UsbFunction> {
    let instance_id = device_id(devinst)?;
    let (set, data) = DevInfoSet::open(&instance_id).ok()?;
    let driver = set.driver_info(&data);
    let class = set
        .registry_multi_sz(&data, windows::Win32::Devices::DeviceAndDriverInstallation::SPDRP_COMPATIBLEIDS)
        .iter()
        .find_map(|id| parse_usb_class_id(id));
    Some(UsbFunction {
        interface: interface_number(&instance_id),
        class,
        driver_kind: DriverKind::classify(&driver.service, &driver.class_name),
        driver,
        status: DevNodeStatus::of(devinst),
        instance_id,
    })
}

/// How a device that does not run is brought up again, in this order: each
/// step only when the one before did not help, each at most once
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairStep {
    /// Device Manager's "Enable device"
    Enable,
    /// Device Manager's restart of a device (as after a driver change)
    Restart,
    /// "Scan for hardware changes" on the USB hub it is plugged into
    Reenumerate,
    /// A reset of its USB port: Windows handles it as unplugging the
    /// device and plugging it back in
    CyclePort,
}

impl RepairStep {
    pub fn as_str(self) -> &'static str {
        match self {
            RepairStep::Enable => "enable",
            RepairStep::Restart => "restart",
            RepairStep::Reenumerate => "reenumerate",
            RepairStep::CyclePort => "cycle_port",
        }
    }
}

/// What the user asked to repair
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairGoal {
    /// The device is disabled: enable it (then as `Restart` if it does not
    /// start)
    Enable,
    /// The device does not run, or its new driver is not in effect yet
    Restart,
}

impl RepairGoal {
    /// The steps, in order
    pub fn steps(self) -> &'static [RepairStep] {
        match self {
            RepairGoal::Enable => {
                &[RepairStep::Enable, RepairStep::Restart, RepairStep::Reenumerate, RepairStep::CyclePort]
            }
            RepairGoal::Restart => &[RepairStep::Restart, RepairStep::Reenumerate, RepairStep::CyclePort],
        }
    }

    pub fn parse(s: &str) -> Option<RepairGoal> {
        match s {
            "enable" => Some(RepairGoal::Enable),
            "restart" => Some(RepairGoal::Restart),
            _ => None,
        }
    }
}

/// How a run of the ladder went
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LadderOutcome {
    /// Each step run, and whether Windows did it (a refused step is not
    /// checked and the next one runs)
    pub tried: Vec<(RepairStep, bool)>,
    /// The step after which the device worked
    pub fixed_by: Option<RepairStep>,
}

/// Runs `steps` in order until `fixed` says the device works: `run` does a
/// step (false: Windows refused it). Every step runs at most once, so a
/// device that does not come back ends the ladder, never a loop.
pub fn run_ladder(
    steps: &[RepairStep],
    mut run: impl FnMut(RepairStep) -> bool,
    mut fixed: impl FnMut() -> bool,
) -> LadderOutcome {
    let mut out = LadderOutcome::default();
    for &step in steps {
        let ran = run(step);
        out.tried.push((step, ran));
        if ran && fixed() {
            out.fixed_by = Some(step);
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_rules() {
        let running = DevNodeStatus { present: true, started: true, driver_loaded: true, ..Default::default() };
        assert!(running.working());
        assert!(!running.disabled() && !running.restart_pending());
        let pending = DevNodeStatus { need_restart: true, ..running };
        assert!(pending.restart_pending() && !pending.working());
        let code14 = DevNodeStatus { problem: Some(problem::NEED_RESTART), started: false, ..running };
        assert!(code14.restart_pending());
        let disabled = DevNodeStatus { problem: Some(problem::DISABLED), started: false, ..running };
        assert!(disabled.disabled() && !disabled.working());
        assert!(!DevNodeStatus::default().working());
        // Started but with a problem (Code 43 after start)
        let failed = DevNodeStatus { problem: Some(problem::FAILED_POST_START), ..running };
        assert!(!failed.working());
    }

    #[test]
    fn interface_numbers_of_functions() {
        assert_eq!(interface_number(r"USB\VID_0E8D&PID_0616&MI_00\7&1234&0&0000"), Some(0));
        assert_eq!(interface_number(r"usb\vid_0e8d&pid_0616&mi_0a\7&1"), Some(10));
        assert_eq!(interface_number(r"USB\VID_0E8D&PID_0616\5&1"), None);
        assert_eq!(interface_number(r"USB\VID_0E8D&PID_0616&MI_"), None);
    }

    #[test]
    fn the_ladder_stops_at_the_first_step_that_helps_and_never_repeats() {
        // Fixed by the re-enumeration: the port is not reset
        let mut ran = Vec::new();
        let mut checks = 0;
        let out = run_ladder(
            RepairGoal::Restart.steps(),
            |s| {
                ran.push(s);
                true
            },
            || {
                checks += 1;
                checks == 2
            },
        );
        assert_eq!(ran, [RepairStep::Restart, RepairStep::Reenumerate]);
        assert_eq!(out.fixed_by, Some(RepairStep::Reenumerate));
        // Nothing helps: each step once, then the ladder ends
        let out = run_ladder(RepairGoal::Enable.steps(), |_| true, || false);
        assert_eq!(out.tried.len(), 4);
        assert_eq!(out.fixed_by, None);
        let steps: Vec<RepairStep> = out.tried.iter().map(|t| t.0).collect();
        assert_eq!(steps, RepairGoal::Enable.steps());
        // A refused step is not checked; the next one runs
        let mut checks = 0;
        let out = run_ladder(
            RepairGoal::Restart.steps(),
            |s| s != RepairStep::Restart,
            || {
                checks += 1;
                true
            },
        );
        assert_eq!(checks, 1);
        assert_eq!(out.tried, [(RepairStep::Restart, false), (RepairStep::Reenumerate, true)]);
        assert_eq!(out.fixed_by, Some(RepairStep::Reenumerate));
    }

    #[test]
    fn goals_parse() {
        assert_eq!(RepairGoal::parse("enable"), Some(RepairGoal::Enable));
        assert_eq!(RepairGoal::parse("restart"), Some(RepairGoal::Restart));
        assert_eq!(RepairGoal::parse("cycle"), None);
        assert_eq!(RepairStep::CyclePort.as_str(), "cycle_port");
    }

    /// Read-only: the status of every present USB device that looks like
    /// Bluetooth, and of its functions
    #[test]
    fn status_of_present_devices() {
        for d in crate::usb_adapters::enumerate(false).unwrap().iter().filter(|d| d.looks_like_bluetooth()) {
            assert!(d.status.present);
            assert_eq!(d.status.problem, d.problem_code);
            eprintln!("{:04X}:{:04X} {:?}", d.vid, d.pid, d.status);
            for f in &d.functions {
                eprintln!("  MI_{:02X?} {:?} {} {:?}", f.interface, f.class, f.driver.service, f.status);
            }
        }
    }
}
