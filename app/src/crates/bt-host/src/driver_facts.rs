//! What Windows' driver setup tells about an adapter beyond its function
//! driver: the filter drivers on it and on its setup class, and whether the
//! vendor's Bluetooth driver package is installed and in use. Plain rules
//! over win-sys's DriverInfo and the packages of [`crate::driver_package`];
//! nothing here reads the device or the disk.
//!
//! The filter names are the services of the vendors' Windows Bluetooth
//! drivers that BlueCaster's loaders and docs already name (Realtek's
//! RtkBtFilter, MediaTek's mtkbtfilterx, Qualcomm's BtFilter, Intel's ibtusb,
//! Barrot's brbtusb of issue #616), and filters Microsoft ships with Windows.

use win_sys::driver::DriverInfo;

use crate::chips::ChipVendor;
use crate::driver_package::{Package, vendor_of};

/// Who a filter driver is from
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterKind {
    /// Part of Windows
    Windows,
    /// A Bluetooth chip vendor's driver
    Vendor(ChipVendor),
    /// Anything else: another program's (a USB redirector, a security tool,
    /// a virtual machine's USB filter)
    ThirdParty,
}

/// Filter drivers Windows itself installs on USB devices: the UMDF
/// reflector, the WDM companion filter, kernel streaming's thunk
const WINDOWS_FILTERS: [&str; 3] = ["wudfrd", "wdmcompanionfilter", "ksthunk"];

/// The kind of a filter driver by its service name (any case)
pub fn filter_kind(service: &str) -> FilterKind {
    let s = service.trim().to_ascii_lowercase();
    if WINDOWS_FILTERS.contains(&s.as_str()) {
        return FilterKind::Windows;
    }
    let vendor = if s.starts_with("rtkbtfilter") {
        Some(ChipVendor::Realtek)
    } else if s.starts_with("mtkbtfilter") {
        Some(ChipVendor::MediaTek)
    } else if s == "btfilter" {
        Some(ChipVendor::Qualcomm)
    } else if s == "ibtusb" {
        Some(ChipVendor::Intel)
    } else if s == "bcbtums" {
        Some(ChipVendor::Broadcom)
    } else if s == "brbtusb" {
        Some(ChipVendor::Barrot)
    } else {
        None
    };
    vendor.map_or(FilterKind::ThirdParty, FilterKind::Vendor)
}

/// A filter driver on a device or on its setup class
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub service: String,
    pub kind: FilterKind,
    /// On the setup class (every device of it), not on this device
    pub class_wide: bool,
    /// An upper filter (above the function driver), else a lower one
    pub upper: bool,
}

/// The filter drivers of a device: its own, then its class's
pub fn filters(d: &DriverInfo) -> Vec<Filter> {
    let lists = [
        (&d.upper_filters, false, true),
        (&d.lower_filters, false, false),
        (&d.class_upper_filters, true, true),
        (&d.class_lower_filters, true, false),
    ];
    lists
        .into_iter()
        .flat_map(|(list, class_wide, upper)| {
            list.iter().filter(|s| !s.trim().is_empty()).map(move |s| Filter {
                service: s.trim().to_owned(),
                kind: filter_kind(s),
                class_wide,
                upper,
            })
        })
        .collect()
}

/// The chip vendor the device's own filter drivers name, when they agree
/// on one: a vendor's filter over Windows' Bluetooth driver (Barrot's
/// brbtusb, issue #616) where the function service alone says only
/// "Windows Bluetooth". Class filters do not count: they sit on every
/// Bluetooth radio of the PC, whatever its chip.
pub fn vendor_from_filters(d: &DriverInfo) -> Option<ChipVendor> {
    let mut vendor = None;
    for f in filters(d).iter().filter(|f| !f.class_wide) {
        if let FilterKind::Vendor(v) = f.kind {
            match vendor {
                None => vendor = Some(v),
                Some(seen) if seen != v => return None,
                Some(_) => {}
            }
        }
    }
    vendor
}

/// The vendor of an adapter whose USB ID told none, from its own filter
/// drivers while Windows' Bluetooth driver runs it ([`vendor_from_filters`]);
/// any other vendor stays
pub fn vendor_with_filters(vendor: ChipVendor, windows_bluetooth: bool, d: &DriverInfo) -> ChipVendor {
    match vendor {
        ChipVendor::Unknown if windows_bluetooth => vendor_from_filters(d).unwrap_or(vendor),
        _ => vendor,
    }
}

/// The third-party filters of a device and its class (what may block a
/// driver change), by service name
pub fn third_party_filters(d: &DriverInfo) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for f in filters(d).into_iter().filter(|f| f.kind == FilterKind::ThirdParty) {
        if !out.iter().any(|s| s.eq_ignore_ascii_case(&f.service)) {
            out.push(f.service);
        }
    }
    out
}

/// Whether the vendor's Bluetooth driver for an adapter is on this PC
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorDriver {
    /// Installed, and the adapter runs on it
    Bound,
    /// Installed, but the adapter runs on another driver (WinUSB, or the
    /// one Windows ranked higher)
    NotBound,
    /// No vendor Bluetooth package lists the adapter's USB ID
    NotInstalled,
}

/// What the driver packages for one USB ID tell about its vendor driver
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Availability {
    pub vendor_driver: VendorDriver,
    /// The vendor the packages are for, when they agree
    pub vendor: Option<ChipVendor>,
    /// The vendor packages' versions, newest first, each once ("unknown"
    /// for one without)
    pub versions: Vec<String>,
}

/// [`Availability`] from the packages that list an adapter's USB ID
/// (driver_package::Index::packages) and the INF the adapter runs on now
/// (DriverInfo::inf_name: "oem12.inf")
pub fn availability(packages: &[Package], running_inf: &str) -> Availability {
    let vendor_packages: Vec<(&Package, ChipVendor)> =
        packages.iter().filter_map(|p| Some((p, vendor_of(p)?))).collect();
    let vendor = vendor_packages.first().map(|(_, v)| *v).filter(|v| vendor_packages.iter().all(|(_, x)| x == v));
    let bound = !running_inf.is_empty()
        && vendor_packages.iter().any(|(p, _)| {
            p.published.as_deref().unwrap_or(&p.inf).eq_ignore_ascii_case(running_inf)
                || p.inf.eq_ignore_ascii_case(running_inf)
        });
    let vendor_driver = if vendor_packages.is_empty() {
        VendorDriver::NotInstalled
    } else if bound {
        VendorDriver::Bound
    } else {
        VendorDriver::NotBound
    };
    // Index::packages sorts the newest first
    let mut versions: Vec<String> = Vec::new();
    for (p, _) in &vendor_packages {
        let v = p.version.clone().unwrap_or_else(|| "unknown".into());
        if !versions.contains(&v) {
            versions.push(v);
        }
    }
    Availability { vendor_driver, vendor, versions }
}

/// Whether a vendor's Bluetooth driver package for this USB ID is
/// installed, from the driver store as far as it was read (None until it
/// was): the one answer behind "install the vendor's driver" in a firmware
/// error and on the Adapters screen
pub fn vendor_driver_installed(vid: u16, pid: u16) -> Option<bool> {
    let index = crate::driver_package::this_pc_if_ready()?;
    Some(availability(&index.packages(vid, pid), "").vendor_driver != VendorDriver::NotInstalled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(upper: &[&str], lower: &[&str], class_upper: &[&str], class_lower: &[&str]) -> DriverInfo {
        let v = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        DriverInfo {
            service: "BTHUSB".into(),
            upper_filters: v(upper),
            lower_filters: v(lower),
            class_upper_filters: v(class_upper),
            class_lower_filters: v(class_lower),
            ..Default::default()
        }
    }

    #[test]
    fn filters_are_windows_vendor_or_third_party() {
        assert_eq!(filter_kind("RtkBtFilter"), FilterKind::Vendor(ChipVendor::Realtek));
        assert_eq!(filter_kind("RtkBtFilter2"), FilterKind::Vendor(ChipVendor::Realtek));
        assert_eq!(filter_kind("MTKBTFilterx"), FilterKind::Vendor(ChipVendor::MediaTek));
        assert_eq!(filter_kind("BtFilter"), FilterKind::Vendor(ChipVendor::Qualcomm));
        assert_eq!(filter_kind("ibtusb"), FilterKind::Vendor(ChipVendor::Intel));
        assert_eq!(filter_kind("brbtusb"), FilterKind::Vendor(ChipVendor::Barrot));
        assert_eq!(filter_kind("WUDFRd"), FilterKind::Windows);
        assert_eq!(filter_kind("ksthunk"), FilterKind::Windows);
        assert_eq!(filter_kind("SomeUsbRedirector"), FilterKind::ThirdParty);
        // Only whole names: a name that merely contains one is not it
        assert_eq!(filter_kind("mybtfilter"), FilterKind::ThirdParty);
        assert_eq!(filter_kind("ibtusb2"), FilterKind::ThirdParty);
    }

    #[test]
    fn the_device_and_class_filters_are_listed_in_order() {
        let d = info(&["UpFlt"], &["brbtusb"], &[], &["WUDFRd", " "]);
        let f = filters(&d);
        assert_eq!(
            f.iter().map(|f| (f.service.as_str(), f.class_wide, f.upper)).collect::<Vec<_>>(),
            [("UpFlt", false, true), ("brbtusb", false, false), ("WUDFRd", true, false)]
        );
        assert_eq!(third_party_filters(&d), ["UpFlt"]);
        assert!(third_party_filters(&info(&[], &["ibtusb"], &[], &["WUDFRd"])).is_empty());
        // A third-party class filter counts too (it is on the device's stack)
        assert_eq!(third_party_filters(&info(&[], &[], &["VmUsbFlt"], &[])), ["VmUsbFlt"]);
    }

    #[test]
    fn a_vendor_filter_names_the_vendor_windows_bluetooth_hides() {
        // Issue #616: Barrot's filter over BTHUSB
        let barrot = info(&[], &["brbtusb"], &[], &[]);
        assert_eq!(vendor_from_filters(&barrot), Some(ChipVendor::Barrot));
        assert_eq!(vendor_with_filters(ChipVendor::Unknown, true, &barrot), ChipVendor::Barrot);
        // A vendor the USB ID told stays; on WinUSB the filters are not asked
        assert_eq!(vendor_with_filters(ChipVendor::Realtek, true, &barrot), ChipVendor::Realtek);
        assert_eq!(vendor_with_filters(ChipVendor::Unknown, false, &barrot), ChipVendor::Unknown);
        // A class filter is on every radio: it tells nothing of this one
        assert_eq!(vendor_from_filters(&info(&[], &[], &[], &["RtkBtFilter"])), None);
        // Two vendors' filters: not told
        assert_eq!(vendor_from_filters(&info(&["ibtusb"], &["brbtusb"], &[], &[])), None);
        assert_eq!(vendor_from_filters(&info(&["SomeFlt"], &[], &[], &[])), None);
    }

    fn package(inf: &str, published: &str, class: &str, services: &[&str], version: &str) -> Package {
        Package::for_test(inf, published, class, services, version)
    }

    #[test]
    fn the_vendor_driver_is_bound_installed_or_missing() {
        let rtk_new = package("rtkfilter.inf", "oem12.inf", "Bluetooth", &["RtkBtFilter"], "1.10.0.1");
        let rtk_old = package("rtkfilter.inf", "oem9.inf", "Bluetooth", &["RtkBtFilter"], "1.9.0.1");
        let zadig = package("adapter.inf", "oem14.inf", "USBDevice", &["WinUSB"], "6.1.7600.16385");
        let both = [rtk_new.clone(), rtk_old.clone(), zadig.clone()];
        let a = availability(&both, "oem12.inf");
        assert_eq!(a.vendor_driver, VendorDriver::Bound);
        assert_eq!(a.vendor, Some(ChipVendor::Realtek));
        assert_eq!(a.versions, ["1.10.0.1", "1.9.0.1"]);
        // On WinUSB (BlueCaster's or Zadig's): installed, not bound
        assert_eq!(availability(&both, "winusb.inf").vendor_driver, VendorDriver::NotBound);
        assert_eq!(availability(&both, "oem14.inf").vendor_driver, VendorDriver::NotBound);
        // Only Windows' own and a generated package: no vendor driver
        let inbox = package("bth.inf", "", "Bluetooth", &["BTHUSB"], "10.0.1");
        let a = availability(&[inbox, zadig], "bth.inf");
        assert_eq!((a.vendor_driver, a.vendor, a.versions.len()), (VendorDriver::NotInstalled, None, 0));
        assert_eq!(availability(&[], "").vendor_driver, VendorDriver::NotInstalled);
    }
}
