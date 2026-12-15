//! What this PC's driver packages and an adapter's filter drivers mean for
//! the adapter (AdapterInfo::driver_packages): packages another tool
//! generated for it (Zadig's WinUSB package), the vendor's Bluetooth driver
//! (installed and in use, installed only, missing), the filter drivers, and
//! what Windows will put the adapter on after "Restore original driver".
//! Then what a restore's result means against that prediction.
//!
//! Rules on plain values (bt_host::driver_package's index, win-sys's
//! DriverInfo, the assignment record as read), tested without a device.
//! The index is read by bt_host::driver_package, once; nothing here scans
//! the driver store again.

use bt_host::driver_facts::{self, FilterKind, VendorDriver};
use bt_host::driver_package::Index;
use ipc::{AdapterDriverPackages, FilterDriver, GeneratedPackage, Msg, RestoreOutlook};
use win_sys::driver::DriverInfo;
use win_sys::generated_package::{InfUser, Refusal};

/// The driver an adapter had before BlueCaster assigned WinUSB, as its
/// record names it, with whether its INF is still installed
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordFacts {
    /// "oem12.inf", "bth.inf"
    pub inf_name: String,
    pub service: String,
    /// The adapter was on WinUSB already (Zadig's): nothing of BlueCaster's
    /// to restore
    pub already_winusb: bool,
    /// %SystemRoot%\INF still has the INF
    pub inf_present: bool,
}

impl RecordFacts {
    /// A record the restore can put back in place: a driver other than
    /// WinUSB whose INF is still there
    pub fn usable(&self) -> bool {
        !self.already_winusb
            && !self.inf_name.is_empty()
            && self.inf_present
            && !self.service.eq_ignore_ascii_case("WinUSB")
    }

    /// From an assignment record's JSON (the helper's `assign` result);
    /// `inf_present` tells whether an INF name is installed
    pub fn from_json(record: &serde_json::Value, inf_present: impl Fn(&str) -> bool) -> Option<RecordFacts> {
        let previous = record.get("previous").filter(|p| p.is_object()).unwrap_or(record);
        let text = |k: &str| previous.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let inf_name = text("inf_name");
        if inf_name.is_empty() && text("service").is_empty() {
            return None;
        }
        Some(RecordFacts {
            inf_present: !inf_name.is_empty() && inf_present(&inf_name),
            service: text("service"),
            already_winusb: record.get("already_winusb").and_then(|v| v.as_bool()) == Some(true),
            inf_name,
        })
    }
}

/// What Windows will put an adapter on WinUSB on after a restore that
/// removes nothing: `generated` the packages another tool generated for its
/// USB ID, `vendor_installed` a vendor Bluetooth package lists the ID.
///
/// A generated package for one interface takes that function whatever the
/// device gets; one for the whole device loses only to the recorded driver,
/// which the restore installs in place (no ranking); without a usable
/// record Windows ranks the drivers and the generated package's hardware-ID
/// match wins over Windows' Bluetooth driver.
pub fn predict_restore(
    record: Option<&RecordFacts>,
    generated: &[GeneratedPackage],
    vendor_installed: bool,
) -> RestoreOutlook {
    let usable = record.is_some_and(RecordFacts::usable);
    if generated.iter().any(|g| g.interface.is_some()) || (!generated.is_empty() && !usable) {
        return RestoreOutlook::Generated;
    }
    if usable {
        RestoreOutlook::Recorded
    } else if vendor_installed {
        RestoreOutlook::Vendor
    } else {
        RestoreOutlook::Windows
    }
}

/// An adapter's filter drivers as the protocol has them
pub fn filter_list(d: &DriverInfo) -> Vec<FilterDriver> {
    driver_facts::filters(d)
        .into_iter()
        .map(|f| FilterDriver {
            vendor: match f.kind {
                FilterKind::Vendor(v) => Some(v.name().to_string()),
                _ => None,
            },
            kind: match f.kind {
                FilterKind::Windows => ipc::FilterKind::Windows,
                FilterKind::Vendor(_) => ipc::FilterKind::Vendor,
                FilterKind::ThirdParty => ipc::FilterKind::ThirdParty,
            },
            service: f.service,
            class_wide: f.class_wide,
            upper: f.upper,
        })
        .collect()
}

/// The generated packages of `vid`:`pid` in `index`, each with how the
/// present devices use it (`users`: win_sys::driver::inf_users of the
/// adapter, read only for the packages found)
pub fn generated_packages(
    index: &Index,
    vid: u16,
    pid: u16,
    users: impl Fn(&str) -> Vec<InfUser>,
) -> Vec<GeneratedPackage> {
    index
        .generated(vid, pid)
        .into_iter()
        .map(|g| {
            let used = users(&g.published);
            GeneratedPackage {
                bound: used.iter().any(|u| u.adapter),
                in_use_elsewhere: used.iter().any(|u| !u.adapter),
                provider: g.generated.provider.clone(),
                service: g.generated.service.as_str().to_string(),
                interface: g.generated.interface,
                original: g.original,
                published: g.published,
            }
        })
        .collect()
}

/// AdapterInfo::driver_packages of an adapter: `driver` its driver now,
/// `on_winusb` whether that is WinUSB (the restore outlook is for those
/// only), `record` its assignment record if any
pub fn driver_packages(
    index: &Index,
    vid: u16,
    pid: u16,
    driver: &DriverInfo,
    on_winusb: bool,
    record: Option<&RecordFacts>,
    users: impl Fn(&str) -> Vec<InfUser>,
) -> AdapterDriverPackages {
    let generated = generated_packages(index, vid, pid, users);
    let availability = driver_facts::availability(&index.packages(vid, pid), &driver.inf_name);
    let vendor_driver = match availability.vendor_driver {
        VendorDriver::Bound => ipc::VendorDriver::Bound,
        VendorDriver::NotBound => ipc::VendorDriver::NotBound,
        VendorDriver::NotInstalled => ipc::VendorDriver::NotInstalled,
    };
    let restore_outlook = on_winusb
        .then(|| predict_restore(record, &generated, availability.vendor_driver != VendorDriver::NotInstalled));
    AdapterDriverPackages {
        generated,
        vendor_driver,
        vendor_versions: availability.versions,
        filters: filter_list(driver),
        restore_outlook,
    }
}

/// The generated packages the restore dialog (and the repair) offers to
/// remove: those no other present device uses
pub fn removable(p: &AdapterDriverPackages) -> Vec<String> {
    p.generated.iter().filter(|g| !g.in_use_elsewhere).map(|g| g.published.clone()).collect()
}

/// Of `asked` (what the user confirmed), the names that are generated
/// packages of the adapter now: the core passes on nothing else (the helper
/// checks again on its own)
pub fn confirmed(asked: &[String], p: Option<&AdapterDriverPackages>) -> Vec<String> {
    let offered = p.map(removable).unwrap_or_default();
    let mut out: Vec<String> = Vec::new();
    for name in asked {
        if offered.iter().any(|o| o.eq_ignore_ascii_case(name)) && !out.iter().any(|o| o.eq_ignore_ascii_case(name)) {
            out.push(name.to_ascii_lowercase());
        }
    }
    out
}

/// What the user is told after a restore that did not end as asked
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreProblem {
    /// The request error's code
    pub code: &'static str,
    pub message: Msg,
}

/// How a restore ended, as the helper reported it
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoreResult {
    /// The helper's exit code
    pub exit: u32,
    /// The driver kind afterwards ("winusb", "bluetooth", ...), if known
    pub kind: Option<String>,
    /// A package the helper refused, and why
    pub refused: Option<(String, Refusal)>,
    /// Generated packages for the adapter still installed afterwards
    pub generated_left: Vec<String>,
}

/// The message for a restore that did not end as asked, against what was
/// predicted before it (`outlook`); None when it did
pub fn restore_problem(outlook: Option<RestoreOutlook>, r: &RestoreResult) -> Option<RestoreProblem> {
    let problem = |code: &'static str, key: &str, args: Vec<String>| {
        Some(RestoreProblem { code, message: Msg { key: key.into(), args } })
    };
    if let Some((name, reason)) = &r.refused {
        return match reason {
            Refusal::InUse => problem("adapter.package_in_use", "error.driver_package_in_use", vec![name.clone()]),
            _ => problem("adapter.package_refused", "error.driver_package_refused", vec![name.clone()]),
        };
    }
    match r.exit {
        0 => None,
        4 => problem("adapter.device_gone", "error.adapter_gone", Vec::new()),
        5 if r.kind.as_deref() == Some("winusb") && !r.generated_left.is_empty() => {
            problem("adapter.restore_generated", "error.adapter_generated_package", Vec::new())
        }
        // Back in Windows, on another driver than the record's: the
        // prediction knew its package had gone
        5 if r.kind.as_deref().is_some_and(|k| k != "winusb" && k != "none")
            && matches!(outlook, Some(RestoreOutlook::Vendor | RestoreOutlook::Windows)) =>
        {
            problem("adapter.restore_other_driver", "error.driver_restore_other_driver", Vec::new())
        }
        5 => problem("adapter.restore_unverified", "error.driver_restore_unverified", Vec::new()),
        _ => problem("adapter.driver_failed", "error.driver_failed", Vec::new()),
    }
}

/// The helper's refusal of a package in its error JSON
/// (`{"error": {"kind": "package_refused", "package", "reason"}}`)
pub fn refusal_of(result: &serde_json::Value) -> Option<(String, Refusal)> {
    let e = result.get("error")?;
    if e.get("kind")?.as_str()? != "package_refused" {
        return None;
    }
    let name = e.get("package")?.as_str()?.to_string();
    Some((name, Refusal::parse(e.get("reason")?.as_str()?)?))
}

/// One line for the log and the diagnostics: the generated packages, the
/// vendor driver and the filters that matter ("" when nothing does)
pub fn summary(p: &AdapterDriverPackages) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !p.generated.is_empty() {
        let names: Vec<String> = p
            .generated
            .iter()
            .map(|g| {
                let mut n = format!("{} ({} {}", g.published, g.provider, g.service);
                if let Some(i) = g.interface {
                    n.push_str(&format!(", MI_{i:02X}"));
                }
                if g.bound {
                    n.push_str(", in use");
                }
                if g.in_use_elsewhere {
                    n.push_str(", used by another device");
                }
                n.push(')');
                n
            })
            .collect();
        parts.push(format!("generated packages {}", names.join(", ")));
    }
    parts.push(format!(
        "vendor driver {}",
        match p.vendor_driver {
            ipc::VendorDriver::Bound => "in use",
            ipc::VendorDriver::NotBound => "installed, not in use",
            ipc::VendorDriver::NotInstalled => "not installed",
        }
    ));
    if p.vendor_versions.len() > 1 {
        parts.push(format!("vendor versions {}", p.vendor_versions.join(", ")));
    }
    for (kind, label) in
        [(ipc::FilterKind::Vendor, "vendor filter"), (ipc::FilterKind::ThirdParty, "third-party filter")]
    {
        let names: Vec<String> = p
            .filters
            .iter()
            .filter(|f| f.kind == kind)
            .map(|f| match &f.vendor {
                Some(v) => format!("{} ({v}{})", f.service, if f.class_wide { ", class" } else { "" }),
                None if f.class_wide => format!("{} (class)", f.service),
                None => f.service.clone(),
            })
            .collect();
        if !names.is_empty() {
            parts.push(format!("{label} {}", names.join(", ")));
        }
    }
    if let Some(o) = p.restore_outlook {
        parts.push(format!("restore gives {}", outlook_name(o)));
    }
    parts.join("; ")
}

fn outlook_name(o: RestoreOutlook) -> &'static str {
    match o {
        RestoreOutlook::Recorded => "the recorded driver",
        RestoreOutlook::Vendor => "the vendor driver",
        RestoreOutlook::Windows => "Windows' driver",
        RestoreOutlook::Generated => "WinUSB again (generated package)",
    }
}

/// A failed driver change on an adapter with a third-party filter driver
/// (on it or its class): the message names the filter in place of a
/// generic one; the log gets the filters either way. None without one, or
/// for a failure whose own message says more.
pub fn filter_problem(message_key: &str, filters: &[FilterDriver]) -> Option<Msg> {
    let third: Vec<&str> =
        filters.iter().filter(|f| f.kind == ipc::FilterKind::ThirdParty).map(|f| f.service.as_str()).collect();
    let first = third.first()?;
    // Unplugged, a policy, a rollback that failed: their own messages
    // tell the cause or the one thing to do
    const GENERIC: [&str; 4] = [
        "error.driver_failed",
        "error.driver_assign_refused",
        "error.driver_assign_unverified",
        "error.driver_restore_unverified",
    ];
    GENERIC.contains(&message_key).then(|| Msg { key: "error.driver_filter".into(), args: vec![(*first).to_string()] })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(inf: &str, service: &str, present: bool) -> RecordFacts {
        RecordFacts { inf_name: inf.into(), service: service.into(), already_winusb: false, inf_present: present }
    }

    fn generated(name: &str, interface: Option<u8>) -> GeneratedPackage {
        GeneratedPackage {
            published: name.into(),
            original: "adapter.inf".into(),
            provider: "libwdi".into(),
            service: "WinUSB".into(),
            interface,
            bound: false,
            in_use_elsewhere: false,
        }
    }

    #[test]
    fn the_restore_is_predicted_from_the_record_and_the_packages() {
        use RestoreOutlook::*;
        let bth = record("bth.inf", "BTHUSB", true);
        let vendor = record("oem12.inf", "BTHUSB", true);
        let gone = record("oem12.inf", "BTHUSB", false);
        let zadig = [generated("oem14.inf", None)];
        // The recorded driver goes back in place
        assert_eq!(predict_restore(Some(&bth), &[], false), Recorded);
        assert_eq!(predict_restore(Some(&vendor), &[], true), Recorded);
        // ... even beside a generated package for the device (no ranking)
        assert_eq!(predict_restore(Some(&bth), &zadig, false), Recorded);
        // Its package is gone: Windows ranks, the vendor's or its own wins
        assert_eq!(predict_restore(Some(&gone), &[], true), Vendor);
        assert_eq!(predict_restore(Some(&gone), &[], false), Windows);
        assert_eq!(predict_restore(None, &[], false), Windows);
        // ... unless a generated package outranks them: WinUSB again
        assert_eq!(predict_restore(Some(&gone), &zadig, true), Generated);
        assert_eq!(predict_restore(None, &zadig, true), Generated);
        // Zadig's own record (WinUSB before BlueCaster): no record to use
        let zadig_record = RecordFacts { already_winusb: true, ..record("oem14.inf", "WinUSB", true) };
        assert_eq!(predict_restore(Some(&zadig_record), &zadig, false), Generated);
        assert_eq!(predict_restore(Some(&record("oem14.inf", "WINUSB", true)), &[], false), Windows);
        // A function's package takes the function whatever the device gets
        assert_eq!(predict_restore(Some(&bth), &[generated("oem20.inf", Some(0))], false), Generated);
    }

    #[test]
    fn a_record_is_read_from_the_assignment_result() {
        let json = serde_json::json!({
            "instance_id": "x",
            "already_winusb": false,
            "previous": { "inf_name": "oem12.inf", "service": "BTHUSB", "version": "1" },
        });
        let r = RecordFacts::from_json(&json, |n| n == "oem12.inf").unwrap();
        assert_eq!(r, record("oem12.inf", "BTHUSB", true));
        assert!(r.usable());
        let r = RecordFacts::from_json(&json, |_| false).unwrap();
        assert!(!r.usable());
        // The record alone (as --previous takes it)
        let bare = serde_json::json!({ "inf_name": "bth.inf", "service": "BTHUSB" });
        assert_eq!(RecordFacts::from_json(&bare, |_| true).map(|r| r.inf_name), Some("bth.inf".into()));
        assert_eq!(RecordFacts::from_json(&serde_json::json!({}), |_| true), None);
    }

    #[test]
    fn only_listed_packages_no_other_device_uses_are_passed_on() {
        let mut used = generated("oem97.inf", None);
        used.in_use_elsewhere = true;
        let p = AdapterDriverPackages {
            generated: vec![generated("oem14.inf", None), used, generated("oem121.inf", None)],
            ..Default::default()
        };
        assert_eq!(removable(&p), ["oem14.inf", "oem121.inf"]);
        let asked = ["OEM14.INF", "oem97.inf", "oem3.inf", "oem14.inf", "winusb.inf"].map(String::from);
        assert_eq!(confirmed(&asked, Some(&p)), ["oem14.inf"]);
        assert!(confirmed(&asked, None).is_empty());
    }

    fn result(exit: u32, kind: &str, left: &[&str]) -> RestoreResult {
        RestoreResult {
            exit,
            kind: Some(kind.into()),
            refused: None,
            generated_left: left.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn key(outlook: Option<RestoreOutlook>, r: &RestoreResult) -> Option<(&'static str, String, Vec<String>)> {
        restore_problem(outlook, r).map(|p| (p.code, p.message.key, p.message.args))
    }

    #[test]
    fn a_restore_that_did_not_end_as_predicted_says_how() {
        use RestoreOutlook::*;
        assert_eq!(key(Some(Recorded), &result(0, "bluetooth", &[])), None);
        // Still on WinUSB, a generated package left: remove it
        assert_eq!(
            key(Some(Recorded), &result(5, "winusb", &["oem14.inf"])).map(|k| k.1),
            Some("error.adapter_generated_package".into())
        );
        // Still on WinUSB, nothing known keeps it there
        assert_eq!(
            key(Some(Windows), &result(5, "winusb", &[])).map(|k| k.1),
            Some("error.driver_restore_unverified".into())
        );
        // Back in Windows on another driver, as predicted when the record's
        // package had gone
        assert_eq!(
            key(Some(Vendor), &result(5, "bluetooth", &[])).map(|k| k.1),
            Some("error.driver_restore_other_driver".into())
        );
        assert_eq!(
            key(Some(Recorded), &result(5, "bluetooth", &[])).map(|k| k.1),
            Some("error.driver_restore_unverified".into())
        );
        assert_eq!(key(None, &result(4, "none", &[])).map(|k| k.0), Some("adapter.device_gone"));
        assert_eq!(key(None, &result(1, "winusb", &[])).map(|k| k.1), Some("error.driver_failed".into()));
        // A refused package: named, by its reason
        let refused =
            |reason| RestoreResult { refused: Some(("oem14.inf".into(), reason)), ..result(1, "winusb", &[]) };
        assert_eq!(
            key(None, &refused(Refusal::InUse)),
            Some(("adapter.package_in_use", "error.driver_package_in_use".into(), vec!["oem14.inf".into()]))
        );
        assert_eq!(
            key(None, &refused(Refusal::NotGenerated)).map(|k| k.1),
            Some("error.driver_package_refused".into())
        );
        let json =
            serde_json::json!({ "error": { "kind": "package_refused", "package": "oem14.inf", "reason": "in_use" } });
        assert_eq!(refusal_of(&json), Some(("oem14.inf".into(), Refusal::InUse)));
        assert_eq!(refusal_of(&serde_json::json!({ "error": { "kind": "win32" } })), None);
    }

    #[test]
    fn a_third_party_filter_is_named_for_a_generic_failure() {
        let d = DriverInfo {
            lower_filters: vec!["brbtusb".into()],
            class_upper_filters: vec!["VmUsbFlt".into()],
            ..Default::default()
        };
        let filters = filter_list(&d);
        assert_eq!(filters[0].vendor.as_deref(), Some("Barrot"));
        assert_eq!((filters[1].kind, filters[1].class_wide), (ipc::FilterKind::ThirdParty, true));
        let m = filter_problem("error.driver_assign_refused", &filters).unwrap();
        assert_eq!((m.key.as_str(), m.args.as_slice()), ("error.driver_filter", ["VmUsbFlt".to_string()].as_slice()));
        // A cause of its own keeps its message; a vendor filter alone is no cause
        assert_eq!(filter_problem("error.driver_policy_blocked", &filters), None);
        assert_eq!(filter_problem("error.driver_failed", &filters[..1]), None);
    }

    #[test]
    fn the_summary_names_what_matters() {
        let mut g = generated("oem14.inf", None);
        g.bound = true;
        let p = AdapterDriverPackages {
            generated: vec![g, generated("oem97.inf", Some(0))],
            vendor_driver: ipc::VendorDriver::NotBound,
            vendor_versions: vec!["2.0".into(), "1.0".into()],
            filters: filter_list(&DriverInfo {
                lower_filters: vec!["ibtusb".into(), "Xflt".into()],
                ..Default::default()
            }),
            restore_outlook: Some(RestoreOutlook::Generated),
        };
        assert_eq!(
            summary(&p),
            "generated packages oem14.inf (libwdi WinUSB, in use), oem97.inf (libwdi WinUSB, MI_00); \
             vendor driver installed, not in use; vendor versions 2.0, 1.0; vendor filter ibtusb (Intel); \
             third-party filter Xflt; restore gives WinUSB again (generated package)"
        );
    }
}
