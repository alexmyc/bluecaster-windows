//! What keeps a Bluetooth adapter from working although its driver looks
//! right, and what fixes it: Device Manager's state of the adapter as
//! AdapterInfo::health (the Adapters screen), and the cause of a failed
//! start of the stack (in place of "check the WinUSB driver").
//!
//! Both are rules on plain values ([`Facts`], hci-transport's
//! [`OpenFailure`]), tested without a device. The messages are the same in
//! both places: an `error.adapter_*` key of app/lang, and the repair the
//! administrator helper can run for it (adapter.repair).

use hci_transport::usb::{OpenFailure, OpenRefusal};
use ipc::{AdapterHealth, AdapterIssue, Msg, RepairAction};
use win_sys::device_health::{DevNodeStatus, problem};
use win_sys::driver::DriverKind;
use win_sys::usb_adapters::UsbDevice;

/// Win32 errors of an open that tell the device is gone
/// (ERROR_FILE_NOT_FOUND, ERROR_DEVICE_NOT_CONNECTED, ERROR_NO_SUCH_DEVICE)
const GONE_ERRORS: [u32; 3] = [2, 1167, 433];
/// ERROR_ACCESS_DENIED: another program has the adapter open
const IN_USE_ERROR: u32 = 5;

/// What the rules look at of one adapter
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Facts {
    pub driver: Option<DriverKind>,
    pub status: DevNodeStatus,
    /// A function of the composite adapter is on WinUSB instead of the
    /// adapter (its interface number)
    pub winusb_function: Option<u8>,
    /// Windows' Bluetooth runs another radio: Windows runs one radio at a
    /// time, so its own driver on this adapter fails with Code 31, which is
    /// no fault of the adapter
    pub other_radio: bool,
    /// The stack could not take the adapter's interface although it is on
    /// WinUSB: the driver is not in effect yet (issue #81)
    pub claim_failed: bool,
    /// A repair of this adapter ran and did not help: the user must act
    pub repair_failed: bool,
    /// A restore left the adapter on WinUSB, and a driver package another
    /// tool generated for it (crate::driver_packages) is still installed
    pub generated_left: bool,
}

impl Facts {
    /// The facts of a listed device
    pub fn of(d: &UsbDevice) -> Facts {
        Facts {
            driver: Some(d.driver_kind),
            status: d.status,
            winusb_function: d.winusb_function().map(|f| f.interface.unwrap_or(0)),
            ..Facts::default()
        }
    }
}

fn health(issue: AdapterIssue, message: Msg, fix: Option<RepairAction>) -> Option<AdapterHealth> {
    Some(AdapterHealth { issue, message, fix })
}

fn msg(key: &str) -> Msg {
    Msg::new(key)
}

fn msg_code(key: &str, code: u32) -> Msg {
    Msg { key: key.into(), args: vec![code.to_string()] }
}

/// What keeps the adapter from working, None if nothing does (or nothing
/// BlueCaster can tell: no driver at all shows as such on the card, with
/// its WinUSB button)
pub fn assess(f: &Facts) -> Option<AdapterHealth> {
    let s = &f.status;
    if !s.present {
        return None;
    }
    let winusb = f.driver == Some(DriverKind::WinUsb);
    // Issue #674: WinUSB on the composite adapter's first function
    if f.winusb_function.is_some() {
        return health(AdapterIssue::WrongNode, msg("error.adapter_wrong_node"), Some(RepairAction::MoveDriver));
    }
    // Zadig's package brought it back to WinUSB after a restore
    if f.generated_left && winusb {
        return health(
            AdapterIssue::GeneratedPackage,
            msg("error.adapter_generated_package"),
            Some(RepairAction::RemovePackages),
        );
    }
    if s.disabled() {
        return health(AdapterIssue::Disabled, msg("error.adapter_disabled"), Some(RepairAction::Enable));
    }
    // A driver change not in effect: Code 14 or Windows' restart flag, or
    // WinUSB that neither started nor reports a problem, or that the stack
    // could not take
    let not_live = winusb && s.problem.is_none() && (!s.started || f.claim_failed);
    if s.restart_pending() || not_live {
        return if f.repair_failed {
            health(AdapterIssue::RestartPending, msg("error.adapter_replug"), None)
        } else {
            health(AdapterIssue::RestartPending, msg("error.adapter_restart_pending"), Some(RepairAction::Restart))
        };
    }
    let code = s.problem?;
    match code {
        // The drivers are not installed: the card says "No driver" and
        // offers WinUSB
        problem::FAILED_INSTALL => None,
        // Windows' own driver on the second radio while another runs
        problem::FAILED_ADD if !winusb && f.other_radio => None,
        problem::FAILED_START | problem::FAILED_ADD | problem::FAILED_POST_START => {
            if f.repair_failed {
                health(AdapterIssue::StartFailed, msg_code("error.adapter_faulty", code), None)
            } else {
                health(
                    AdapterIssue::StartFailed,
                    msg_code("error.adapter_start_failed", code),
                    Some(RepairAction::Restart),
                )
            }
        }
        _ if f.repair_failed => health(AdapterIssue::Problem, msg_code("error.adapter_faulty", code), None),
        _ => health(AdapterIssue::Problem, msg_code("error.adapter_problem", code), Some(RepairAction::Restart)),
    }
}

/// One listed adapter for [`diagnose_start`]
#[derive(Debug, Clone)]
pub struct Listed<'a> {
    pub instance_id: &'a str,
    pub facts: Facts,
}

/// Why the stack could not open an adapter, from how the open failed
/// (hci-transport) and the adapters' state now: the message to show in
/// place of error.btstack_init, None when neither tells more
pub fn diagnose_start(failure: Option<&OpenFailure>, adapters: &[Listed]) -> Option<Msg> {
    let failure = failure?;
    let find = |id: &str| adapters.iter().find(|a| a.instance_id.eq_ignore_ascii_case(id));
    let health_of = |id: &str| find(id).and_then(|a| assess(&a.facts)).map(|h| h.message);
    match failure {
        OpenFailure::NoneFound => {
            if let Some(m) = adapters.iter().find_map(|a| assess(&a.facts)).map(|h| h.message) {
                return Some(m);
            }
            if adapters.is_empty() {
                return Some(msg("error.adapter_none"));
            }
            adapters.iter().any(|a| a.facts.driver != Some(DriverKind::WinUsb)).then(|| msg("error.adapter_not_winusb"))
        }
        OpenFailure::WrongDriver { instance_id, .. } => {
            Some(health_of(instance_id).unwrap_or_else(|| msg("error.adapter_not_winusb")))
        }
        OpenFailure::Open { instance_id, refusal, code } | OpenFailure::Claim { instance_id, refusal, code } => {
            let claim = matches!(failure, OpenFailure::Claim { .. });
            if *refusal == OpenRefusal::Busy || *code == Some(IN_USE_ERROR) {
                return Some(msg("error.adapter_in_use"));
            }
            let listed = find(instance_id).is_some_and(|a| a.facts.status.present);
            if !listed || *refusal == OpenRefusal::Disconnected || code.is_some_and(|c| GONE_ERRORS.contains(&c)) {
                return Some(msg("error.adapter_gone"));
            }
            if let Some(m) = health_of(instance_id) {
                return Some(m);
            }
            // WinUSB is on the device, but Windows still runs the old
            // driver: interface 0 cannot be taken (issue #81)
            claim.then(|| msg("error.adapter_restart_pending"))
        }
        OpenFailure::NoHciEndpoints { .. } => Some(msg("error.adapter_wrong_interface")),
    }
}

/// Every message these rules give
pub const KEYS: [&str; 13] = [
    "error.adapter_wrong_node",
    "error.adapter_generated_package",
    "error.adapter_disabled",
    "error.adapter_restart_pending",
    "error.adapter_replug",
    "error.adapter_start_failed",
    "error.adapter_faulty",
    "error.adapter_problem",
    "error.adapter_none",
    "error.adapter_not_winusb",
    "error.adapter_in_use",
    "error.adapter_gone",
    "error.adapter_wrong_interface",
];

/// A message of these rules as the core's own (whose keys are static)
pub fn core_msg(m: &Msg) -> crate::messages::Msg {
    let key = KEYS.iter().find(|k| **k == m.key).copied().unwrap_or("error.btstack_init");
    crate::messages::Msg { args: m.args.clone(), ..crate::messages::Msg::new(key) }
}

/// How the open failed, as the log may show it: no instance ID
pub fn failure_summary(failure: &OpenFailure) -> String {
    match failure {
        OpenFailure::NoneFound => "no adapter found".into(),
        OpenFailure::WrongDriver { driver, .. } => format!("not on WinUSB (driver {driver:?})"),
        OpenFailure::Open { refusal, code, .. } => format!("open refused ({refusal:?}, error {code:?})"),
        OpenFailure::Claim { refusal, code, .. } => format!("interface 0 refused ({refusal:?}, error {code:?})"),
        OpenFailure::NoHciEndpoints { .. } => "interface 0 has no HCI endpoints".into(),
    }
}

/// The request error code for a stack that could not start: "no adapter
/// on WinUSB" has its own (the UI offers WinUSB for it)
pub fn init_error_code(message: &Msg) -> &'static str {
    if message.key == "error.adapter_not_winusb" { "adapter.driver_missing" } else { "adapter.init_failed" }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> DevNodeStatus {
        DevNodeStatus { present: true, started: true, driver_loaded: true, ..Default::default() }
    }

    fn with_problem(code: u32) -> DevNodeStatus {
        DevNodeStatus { started: false, problem: Some(code), ..running() }
    }

    fn facts(driver: DriverKind, status: DevNodeStatus) -> Facts {
        Facts { driver: Some(driver), status, ..Facts::default() }
    }

    fn key(f: &Facts) -> Option<(AdapterIssue, String, Vec<String>, Option<RepairAction>)> {
        assess(f).map(|h| (h.issue, h.message.key, h.message.args, h.fix))
    }

    #[test]
    fn a_working_adapter_has_nothing_to_tell() {
        assert_eq!(assess(&facts(DriverKind::WinUsb, running())), None);
        assert_eq!(assess(&facts(DriverKind::Bluetooth, running())), None);
        // Not plugged in: not listed, nothing to tell
        assert_eq!(assess(&Facts::default()), None);
    }

    #[test]
    fn each_problem_code_gets_its_message_and_fix() {
        use AdapterIssue::*;
        let s = |k: &str| k.to_string();
        assert_eq!(
            key(&facts(DriverKind::WinUsb, with_problem(problem::DISABLED))),
            Some((Disabled, s("error.adapter_disabled"), vec![], Some(RepairAction::Enable)))
        );
        assert_eq!(
            key(&facts(DriverKind::WinUsb, with_problem(problem::NEED_RESTART))),
            Some((RestartPending, s("error.adapter_restart_pending"), vec![], Some(RepairAction::Restart)))
        );
        for code in [problem::FAILED_START, problem::FAILED_ADD, problem::FAILED_POST_START] {
            assert_eq!(
                key(&facts(DriverKind::WinUsb, with_problem(code))),
                Some((
                    StartFailed,
                    s("error.adapter_start_failed"),
                    vec![code.to_string()],
                    Some(RepairAction::Restart)
                )),
                "code {code}"
            );
        }
        // No driver: the card's own "No driver" and its WinUSB button
        assert_eq!(assess(&facts(DriverKind::None, with_problem(problem::FAILED_INSTALL))), None);
        // Anything else: the code, and a restart to try
        assert_eq!(
            key(&facts(DriverKind::WinUsb, with_problem(39))),
            Some((Problem, s("error.adapter_problem"), vec![s("39")], Some(RepairAction::Restart)))
        );
    }

    #[test]
    fn winusb_not_in_effect_is_a_pending_restart() {
        // Windows' restart flag without a problem code
        let pending = DevNodeStatus { need_restart: true, ..running() };
        assert_eq!(assess(&facts(DriverKind::WinUsb, pending)).map(|h| h.issue), Some(AdapterIssue::RestartPending));
        // WinUSB that did not start, with no problem code
        let idle = DevNodeStatus { started: false, ..running() };
        assert_eq!(assess(&facts(DriverKind::WinUsb, idle)).map(|h| h.issue), Some(AdapterIssue::RestartPending));
        // ... which is normal for Windows' driver on a second radio
        assert_eq!(assess(&facts(DriverKind::Bluetooth, idle)), None);
        // The stack could not take its interface (error 50, issue #81)
        let f = Facts { claim_failed: true, ..facts(DriverKind::WinUsb, running()) };
        assert_eq!(assess(&f).map(|h| h.issue), Some(AdapterIssue::RestartPending));
    }

    #[test]
    fn a_repair_that_did_not_help_leaves_it_to_the_user() {
        let failed = |status| Facts { repair_failed: true, ..facts(DriverKind::WinUsb, status) };
        let h = assess(&failed(with_problem(problem::NEED_RESTART))).unwrap();
        assert_eq!((h.message.key.as_str(), h.fix), ("error.adapter_replug", None));
        let h = assess(&failed(with_problem(problem::FAILED_POST_START))).unwrap();
        assert_eq!((h.message.key.as_str(), h.fix), ("error.adapter_faulty", None));
        assert_eq!(h.message.args, ["43"]);
        let h = assess(&failed(with_problem(39))).unwrap();
        assert_eq!((h.message.key.as_str(), h.fix), ("error.adapter_faulty", None));
        // Enabling is always offered: the user disabled it again
        assert_eq!(assess(&failed(with_problem(problem::DISABLED))).unwrap().fix, Some(RepairAction::Enable));
    }

    #[test]
    fn code_31_of_windows_driver_beside_another_radio_is_no_fault() {
        let f = Facts { other_radio: true, ..facts(DriverKind::Bluetooth, with_problem(problem::FAILED_ADD)) };
        assert_eq!(assess(&f), None);
        // Alone, or on WinUSB, it is
        let alone = Facts { other_radio: false, ..f.clone() };
        assert_eq!(assess(&alone).map(|h| h.issue), Some(AdapterIssue::StartFailed));
        let winusb = Facts { driver: Some(DriverKind::WinUsb), ..f };
        assert_eq!(assess(&winusb).map(|h| h.issue), Some(AdapterIssue::StartFailed));
    }

    #[test]
    fn winusb_on_a_function_is_moved_to_the_adapter() {
        let f = Facts { winusb_function: Some(0), ..facts(DriverKind::Other, running()) };
        let h = assess(&f).unwrap();
        assert_eq!((h.issue, h.fix), (AdapterIssue::WrongNode, Some(RepairAction::MoveDriver)));
        assert_eq!(h.message.key, "error.adapter_wrong_node");
    }

    #[test]
    fn a_generated_package_left_after_a_restore_is_offered_for_removal() {
        let f = Facts { generated_left: true, ..facts(DriverKind::WinUsb, running()) };
        let h = assess(&f).unwrap();
        assert_eq!((h.issue, h.fix), (AdapterIssue::GeneratedPackage, Some(RepairAction::RemovePackages)));
        assert_eq!(h.message.key, "error.adapter_generated_package");
        // Back in Windows meanwhile (by hand): nothing to say
        assert_eq!(assess(&Facts { generated_left: true, ..facts(DriverKind::Bluetooth, running()) }), None);
        // The function on WinUSB comes first: moving it is the fix
        let both = Facts { winusb_function: Some(0), ..f };
        assert_eq!(assess(&both).map(|h| h.issue), Some(AdapterIssue::WrongNode));
    }

    const ID: &str = r"USB\VID_0BDA&PID_8771\00E04C239987";

    fn listed(facts: Facts) -> Vec<Listed<'static>> {
        vec![Listed { instance_id: ID, facts }]
    }

    fn diagnosed(failure: OpenFailure, adapters: &[Listed]) -> Option<String> {
        diagnose_start(Some(&failure), adapters).map(|m| m.key)
    }

    #[test]
    fn a_failed_start_names_the_cause() {
        let ok = listed(facts(DriverKind::WinUsb, running()));
        let open = |refusal, code| OpenFailure::Open { instance_id: ID.into(), refusal, code };
        let claim = |refusal, code| OpenFailure::Claim { instance_id: ID.into(), refusal, code };
        // Another program has it
        assert_eq!(diagnosed(open(OpenRefusal::Busy, None), &ok).as_deref(), Some("error.adapter_in_use"));
        assert_eq!(diagnosed(open(OpenRefusal::Other, Some(5)), &ok).as_deref(), Some("error.adapter_in_use"));
        // Unplugged meanwhile
        assert_eq!(diagnosed(open(OpenRefusal::Disconnected, None), &ok).as_deref(), Some("error.adapter_gone"));
        assert_eq!(diagnosed(open(OpenRefusal::Other, Some(1167)), &ok).as_deref(), Some("error.adapter_gone"));
        assert_eq!(diagnosed(open(OpenRefusal::Other, None), &[]).as_deref(), Some("error.adapter_gone"));
        // WinUSB assigned, Windows still runs the old driver (error 50)
        assert_eq!(
            diagnosed(claim(OpenRefusal::Other, Some(50)), &ok).as_deref(),
            Some("error.adapter_restart_pending")
        );
        // An open that failed otherwise on a healthy adapter: nothing more
        assert_eq!(diagnosed(open(OpenRefusal::Other, Some(31)), &ok), None);
        // Its state tells: disabled, problem code
        let disabled = listed(facts(DriverKind::WinUsb, with_problem(problem::DISABLED)));
        assert_eq!(diagnosed(open(OpenRefusal::Other, Some(31)), &disabled).as_deref(), Some("error.adapter_disabled"));
        let code43 = listed(facts(DriverKind::WinUsb, with_problem(problem::FAILED_POST_START)));
        assert_eq!(diagnosed(claim(OpenRefusal::Other, None), &code43).as_deref(), Some("error.adapter_start_failed"));
        // Not the Bluetooth interface
        assert_eq!(
            diagnosed(OpenFailure::NoHciEndpoints { instance_id: ID.into() }, &ok).as_deref(),
            Some("error.adapter_wrong_interface")
        );
        // No failure recorded (another transport): no diagnosis
        assert_eq!(diagnose_start(None, &ok), None);
    }

    #[test]
    fn messages_reach_the_core_with_their_key_and_code() {
        for key in KEYS {
            assert_eq!(core_msg(&msg(key)).key, key);
        }
        let m = core_msg(&msg_code("error.adapter_start_failed", 43));
        assert_eq!((m.key, m.args), ("error.adapter_start_failed", vec!["43".to_string()]));
        assert_eq!(core_msg(&msg("error.other")).key, "error.btstack_init");
        // Every key has its English text
        for key in KEYS {
            assert_ne!(crate::messages::Msg::new(key).english(), key, "{key} missing from en.json");
        }
    }

    #[test]
    fn no_adapter_on_winusb_is_told_as_such_or_by_its_state() {
        let windows = listed(facts(DriverKind::Bluetooth, running()));
        let wrong = OpenFailure::WrongDriver { instance_id: ID.into(), driver: Some("BTHUSB".into()) };
        assert_eq!(diagnosed(wrong.clone(), &windows).as_deref(), Some("error.adapter_not_winusb"));
        assert_eq!(diagnosed(OpenFailure::NoneFound, &windows).as_deref(), Some("error.adapter_not_winusb"));
        assert_eq!(init_error_code(&msg("error.adapter_not_winusb")), "adapter.driver_missing");
        assert_eq!(init_error_code(&msg("error.adapter_in_use")), "adapter.init_failed");
        // The composite adapter's function has WinUSB (issue #674)
        let composite = listed(Facts { winusb_function: Some(0), ..facts(DriverKind::Other, running()) });
        assert_eq!(diagnosed(wrong, &composite).as_deref(), Some("error.adapter_wrong_node"));
        assert_eq!(diagnosed(OpenFailure::NoneFound, &composite).as_deref(), Some("error.adapter_wrong_node"));
        // Nothing plugged in
        assert_eq!(diagnosed(OpenFailure::NoneFound, &[]).as_deref(), Some("error.adapter_none"));
        // On WinUSB and fine, yet none found (filtered out): nothing more
        assert_eq!(diagnosed(OpenFailure::NoneFound, &listed(facts(DriverKind::WinUsb, running()))), None);
    }
}
