//! The PC around the adapter: the diagnostics' [Environment] section and
//! the facts a GitHub report is prefilled with.
//!
//! Reports kept asking for what Windows already knows: whether another
//! Bluetooth adapter is on (#279), a 2.4 GHz receiver next to the dongle
//! (#252), a security product (#513), an old A2DP Windows Bridge still
//! installed (#513), the power settings after a wake from sleep (#43), the
//! Windows build. [`gather`] reads those once, on demand (Copy Diagnostics,
//! the bundle, a report), never on the window's refresh; nothing is
//! changed and nothing asks for elevation or consent.
//!
//! What it reads is plain data ([`Report`]); what it means is decided by
//! the small functions below, each tested without Windows. Nothing personal
//! is put in: no addresses, instance IDs, serial numbers, device or
//! computer names, SSIDs, user names or paths. Counts, USB IDs, vendor and
//! product names of software and on/off states are.

use std::fmt::Write as _;
use std::time::Duration;

use win_sys::driver::DriverKind;
use win_sys::environment::{ProductKind, ProductState, RegValue, SecurityProduct};

use crate::adapter::Adapter;

// ---------------------------------------------------------------------------
// 2.4 GHz receivers
// ---------------------------------------------------------------------------

/// A USB receiver of a wireless mouse, keyboard or presenter that sends on
/// the 2.4 GHz band, as its USB ID tells (never its name)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReceiverKind {
    pub vendor: &'static str,
    /// "Unifying receiver", "wireless receiver"
    pub kind: &'static str,
}

const LOGITECH: u16 = 0x046D;
const MICROSOFT: u16 = 0x045E;

/// The receiver a USB ID belongs to, if it is one of the 2.4 GHz receivers
/// public USB ID lists name: Logitech's receivers from the Unifying one on
/// (046D:C52B-C54F: Unifying, Nano, Bolt, LIGHTSPEED; the older C50x-C52A
/// include 27 MHz ones and are left out) and Microsoft's 2.4 GHz
/// transceivers
pub fn receiver_kind(vid: u16, pid: u16) -> Option<ReceiverKind> {
    let kind = match (vid, pid) {
        (LOGITECH, 0xC52B | 0xC532) => "Unifying receiver",
        (LOGITECH, 0xC548) => "Bolt receiver",
        (LOGITECH, 0xC52C..=0xC54F) => "wireless receiver",
        (MICROSOFT, 0x0745 | 0x07A5 | 0x07B2 | 0x07FD) => "wireless transceiver",
        _ => return None,
    };
    let vendor = if vid == LOGITECH { "Logitech" } else { "Microsoft" };
    Some(ReceiverKind { vendor, kind })
}

/// Where a USB device is plugged in, seen from BlueCaster's adapter
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// On the same hub, and that hub is not the PC's own (a USB hub, a dock,
    /// a laptop's internal hub): the two are close
    SameHub,
    /// Under the same USB controller (the PC's own ports, or hubs below
    /// them): maybe close, maybe not
    SameController,
    /// Under another USB controller
    Elsewhere,
    /// No adapter to compare with, or the hubs were not found
    Unknown,
}

/// A USB device's place in the USB tree: its hub and the root hub above it
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsbPlace {
    pub hub: Option<String>,
    pub root_hub: Option<String>,
}

/// Where `device` is, seen from `adapter`
pub fn place(device: &UsbPlace, adapter: Option<&UsbPlace>) -> Place {
    let Some(adapter) = adapter else { return Place::Unknown };
    let same = |a: &Option<String>, b: &Option<String>| match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    };
    if same(&device.hub, &adapter.hub) {
        let root = device.hub.as_deref().is_some_and(win_sys::environment::is_root_hub);
        return if root { Place::SameController } else { Place::SameHub };
    }
    if same(&device.root_hub, &adapter.root_hub) {
        Place::SameController
    } else if device.root_hub.is_some() && adapter.root_hub.is_some() {
        Place::Elsewhere
    } else {
        Place::Unknown
    }
}

/// A 2.4 GHz receiver found, and where
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receiver {
    pub kind: ReceiverKind,
    pub vid: u16,
    pub pid: u16,
    pub place: Place,
}

/// The receivers among the present USB devices, placed against the adapter
/// (`adapter`: its instance ID)
pub fn receivers(nodes: &[win_sys::environment::UsbNode], adapter: Option<&str>) -> Vec<Receiver> {
    let adapter_place = adapter.and_then(|id| {
        nodes
            .iter()
            .find(|n| n.instance_id.eq_ignore_ascii_case(id))
            .map(|n| UsbPlace { hub: n.hub.clone(), root_hub: n.root_hub.clone() })
    });
    nodes
        .iter()
        .filter_map(|n| {
            let kind = receiver_kind(n.vid, n.pid)?;
            let at = UsbPlace { hub: n.hub.clone(), root_hub: n.root_hub.clone() };
            Some(Receiver { kind, vid: n.vid, pid: n.pid, place: place(&at, adapter_place.as_ref()) })
        })
        .collect()
}

/// The adapters among `adapters` (instance IDs) that share a hub with a
/// 2.4 GHz receiver ([`Place::SameHub`]): Home's hint while the link is
/// poor. Reads the USB tree; quick (no device is opened).
pub fn adapters_near_receiver(adapters: &[String]) -> Vec<String> {
    if adapters.is_empty() {
        return Vec::new();
    }
    let nodes = win_sys::environment::usb_nodes();
    if !nodes.iter().any(|n| receiver_kind(n.vid, n.pid).is_some()) {
        return Vec::new();
    }
    adapters
        .iter()
        .filter(|id| receivers(&nodes, Some(id)).iter().any(|r| r.place == Place::SameHub))
        .cloned()
        .collect()
}

// ---------------------------------------------------------------------------
// Bluetooth radios
// ---------------------------------------------------------------------------

/// CM_PROB_DISABLED: the device is disabled in Device Manager
const PROBLEM_DISABLED: u32 = 22;

/// A Bluetooth adapter of this PC as the summary needs it
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioIn {
    /// Its instance ID: to find it again, never printed
    pub instance_id: String,
    pub vid: u16,
    pub pid: u16,
    /// The chip's vendor by VID ("Intel", "Unknown")
    pub vendor: String,
    /// The driver service ("BTHUSB", "WinUSB", "ibtusb")
    pub service: String,
    pub winusb: bool,
    /// Device Manager's problem code, if any
    pub problem: Option<u32>,
    /// Windows' own Bluetooth runs it, with the chip maker it reports
    /// (Bluetooth SIG company ID)
    pub windows_runs: bool,
    pub company: Option<u16>,
    /// The adapter BlueCaster uses
    pub in_use: bool,
}

impl RadioIn {
    /// Its radio can be on: not disabled, not failed
    pub fn enabled(&self) -> bool {
        self.problem.is_none()
    }
}

/// The Bluetooth radios of this PC
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Radios {
    /// The USB adapters (any driver)
    pub usb: Vec<RadioIn>,
    /// Radios Windows' Bluetooth runs that are not on USB (a laptop's
    /// UART or SDIO radio): their chip maker's company ID, if known
    pub other_bus: Vec<Option<u16>>,
    /// Windows' Bluetooth is switched on (Settings); None if not known
    pub windows_on: Option<bool>,
}

impl Radios {
    /// Adapters besides BlueCaster's that are enabled: their radio can be
    /// on next to BlueCaster's (#279). An adapter on WinUSB that BlueCaster
    /// does not use stays silent and does not count.
    pub fn other_enabled(&self) -> u32 {
        let usb = self.usb.iter().filter(|r| !r.winusb && r.enabled()).count();
        (usb + self.other_bus.len()) as u32
    }
}

/// The radios from the adapter list (`adapters`, any driver), the radios
/// Windows' Bluetooth runs, and which adapter BlueCaster uses (`in_use`,
/// an instance ID)
pub fn radios(
    adapters: &[Adapter],
    windows: &[win_sys::bt_radios::WindowsRadio],
    in_use: Option<&str>,
    windows_on: Option<bool>,
) -> Radios {
    let usb: Vec<RadioIn> = adapters
        .iter()
        .map(|a| {
            let d = &a.device;
            let run = windows.iter().find(|r| r.on_device(&d.instance_id));
            RadioIn {
                instance_id: d.instance_id.clone(),
                vid: d.vid,
                pid: d.pid,
                vendor: a.vendor.name().to_owned(),
                service: d.driver.service.clone(),
                winusb: d.driver_kind == DriverKind::WinUsb,
                problem: d.problem_code,
                windows_runs: run.is_some(),
                company: run.and_then(|r| r.manufacturer),
                in_use: in_use.is_some_and(|id| d.instance_id.eq_ignore_ascii_case(id)),
            }
        })
        .collect();
    let other_bus = windows
        .iter()
        .filter(|r| !shared_radio_controller(r))
        .filter(|r| !adapters.iter().any(|a| r.on_device(&a.device.instance_id)))
        .filter(|r| !r.instance_ids.iter().any(|id| id.get(..4).is_some_and(|p| p.eq_ignore_ascii_case(r"USB\"))))
        .map(|r| r.manufacturer)
        .collect();
    Radios { usb, other_bus, windows_on }
}

/// The virtual controller Windows is given while the adapter is shared
/// (hci_transport::shared): a radio of Windows' stack on BlueCaster's own
/// adapter, not another one
pub fn shared_radio_controller(r: &win_sys::bt_radios::WindowsRadio) -> bool {
    r.instance_ids
        .iter()
        .any(|id| win_sys::usb_adapters::parse_vid_pid(id) == Some(hci_transport::shared::VIRTUAL_CONTROLLER_USB_ID))
}

fn company(id: Option<u16>) -> Option<String> {
    let id = id?;
    Some(match bt_host::chips::company_name(id) {
        Some(n) => n.to_owned(),
        None => format!("company 0x{id:04X}"),
    })
}

/// What Windows tells of a USB adapter, for its block of the diagnostics
/// (crate::diag::adapter_block): whether BlueCaster uses it, else whether
/// it is enabled and whether Windows' Bluetooth runs it, with the chip
/// maker that radio reports
pub fn radio_state(a: &RadioIn) -> String {
    if a.winusb {
        return if a.in_use { "used by BlueCaster" } else { "on WinUSB, not used by BlueCaster" }.to_owned();
    }
    let mut s = match a.problem {
        None => "enabled".to_owned(),
        Some(PROBLEM_DISABLED) => "disabled".to_owned(),
        Some(c) => format!("problem code {c}"),
    };
    if a.windows_runs {
        s.push_str(", Windows' Bluetooth runs it");
        if let Some(c) = company(a.company) {
            let _ = write!(s, " (chip: {c})");
        }
    }
    s
}

/// The radios' summary. Each USB adapter's own facts are in its block of
/// the diagnostics ([`radio_state`]); the radios that are not on USB have
/// no block and are listed here.
fn radio_lines(out: &mut String, r: &Radios) {
    let winusb = r.usb.iter().filter(|a| a.winusb).count();
    let _ = write!(
        out,
        "  Bluetooth adapters: {winusb} on WinUSB, {} on another driver, {} not on USB; {} other enabled",
        r.usb.len() - winusb,
        r.other_bus.len(),
        r.other_enabled()
    );
    match r.windows_on {
        Some(on) => {
            let _ = writeln!(out, "; Windows' Bluetooth {}", if on { "on" } else { "off" });
        }
        None => out.push('\n'),
    }
    for c in &r.other_bus {
        let _ = writeln!(
            out,
            "    not on USB, Windows' Bluetooth runs it{}",
            company(*c).map(|c| format!(" (chip: {c})")).unwrap_or_default()
        );
    }
}

// ---------------------------------------------------------------------------
// Wi-Fi
// ---------------------------------------------------------------------------

/// The band of a connected Wi-Fi channel number. Windows gives the number
/// without the band unless the app has location permission (the current
/// connection's details count as location since Windows 11 24H2), so a
/// number used on two bands stays open: 2.4 GHz 1-14, 5 GHz 32-177, and
/// 6 GHz 1-233 in steps of 4 (1, 5, 9, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band {
    Ghz2_4,
    Ghz5,
    Ghz6,
    /// 1, 5, 9, 13
    Ghz2_4Or6,
    /// 149-177 in steps of 4
    Ghz5Or6,
    Unknown,
}

impl Band {
    pub fn text(self) -> &'static str {
        match self {
            Band::Ghz2_4 => "2.4 GHz",
            Band::Ghz5 => "5 GHz",
            Band::Ghz6 => "6 GHz",
            Band::Ghz2_4Or6 => "2.4 or 6 GHz",
            Band::Ghz5Or6 => "5 or 6 GHz",
            Band::Unknown => "band unknown",
        }
    }
}

pub fn band(channel: u32) -> Band {
    let six = channel % 4 == 1 && channel <= 233;
    match channel {
        1..=14 if six => Band::Ghz2_4Or6,
        1..=14 => Band::Ghz2_4,
        // 5 GHz: 32-144 (36, 40, ...; the even ones between for wider
        // channels), then 149-177 (149, 153, ...), which 6 GHz uses too
        149..=177 if six => Band::Ghz5Or6,
        32..=177 if !six => Band::Ghz5,
        _ if six => Band::Ghz6,
        _ => Band::Unknown,
    }
}

/// One Wi-Fi adapter: its product name, and the channel it is connected on
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WifiIn {
    pub description: String,
    pub connected: bool,
    pub channel: Option<u32>,
}

/// What the Wi-Fi is on, for the report form ("2.4 GHz", "5 or 6 GHz",
/// "none"); None when it cannot be told
pub fn wifi_fact(wifi: &[WifiIn]) -> Option<String> {
    let bands: Vec<Band> = wifi.iter().filter(|w| w.connected).filter_map(|w| w.channel).map(band).collect();
    if bands.is_empty() {
        return Some("none".into());
    }
    // A 2.4 GHz connection is what matters (it shares Bluetooth's band)
    if bands.contains(&Band::Ghz2_4) {
        return Some("2.4".into());
    }
    if bands.iter().all(|b| matches!(b, Band::Ghz5 | Band::Ghz6 | Band::Ghz5Or6)) {
        return Some("5/6".into());
    }
    None
}

fn wifi_lines(out: &mut String, wifi: &Result<Vec<WifiIn>, String>) {
    match wifi {
        Err(e) => {
            let _ = writeln!(out, "  Wi-Fi: not readable ({e})");
        }
        Ok(list) if list.is_empty() => out.push_str("  Wi-Fi: no Wi-Fi adapter\n"),
        Ok(list) => {
            for w in list {
                let state = match (w.connected, w.channel) {
                    (true, Some(c)) => format!("connected, channel {c} ({})", band(c).text()),
                    (true, None) => "connected, channel unknown".to_owned(),
                    (false, _) => "not connected".to_owned(),
                };
                let _ = writeln!(out, "  Wi-Fi: {}: {state}", w.description.trim());
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Security, the old app, power, Windows
// ---------------------------------------------------------------------------

/// Security products and Windows' own protections
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Security {
    pub products: Result<Vec<SecurityProduct>, String>,
    pub controlled_folder_access: RegValue<u32>,
    pub memory_integrity: RegValue<u32>,
}

fn state_text(s: ProductState) -> &'static str {
    match s {
        ProductState::On => "on",
        ProductState::Off => "off",
        ProductState::Snoozed => "snoozed",
        ProductState::Expired => "expired",
        ProductState::Unknown => "state unknown",
    }
}

/// "Microsoft Defender Antivirus (antivirus, antispyware: on)", one entry
/// per product name
fn product_list(products: &[SecurityProduct]) -> String {
    let mut names: Vec<(&str, Vec<&'static str>, ProductState)> = Vec::new();
    for p in products {
        let kind = match p.kind {
            ProductKind::Antivirus => "antivirus",
            ProductKind::Firewall => "firewall",
            ProductKind::Antispyware => "antispyware",
        };
        match names.iter_mut().find(|(n, _, _)| *n == p.name) {
            Some((_, kinds, _)) => kinds.push(kind),
            None => names.push((&p.name, vec![kind], p.state)),
        }
    }
    names
        .iter()
        .map(|(n, kinds, state)| format!("{n} ({}: {})", kinds.join(", "), state_text(*state)))
        .collect::<Vec<_>>()
        .join("; ")
}

fn security_line(out: &mut String, s: &Security) {
    let products = match &s.products {
        Ok(p) if p.is_empty() => "none registered".to_owned(),
        Ok(p) => product_list(p),
        Err(e) => format!("not readable ({e})"),
    };
    let cfa = match s.controlled_folder_access {
        RegValue::Value(0) | RegValue::Missing => "off".to_owned(),
        RegValue::Value(1) => "on".to_owned(),
        RegValue::Value(2) => "audit only".to_owned(),
        RegValue::Value(v) => format!("mode {v}"),
        RegValue::Unreadable(_) => "unknown".to_owned(),
    };
    let hvci = match s.memory_integrity {
        RegValue::Value(0) | RegValue::Missing => "off",
        RegValue::Value(_) => "on",
        RegValue::Unreadable(_) => "unknown",
    };
    let _ = writeln!(out, "  Security: {products}");
    let _ = writeln!(out, "  Controlled folder access {cfa}, memory integrity {hvci}");
}

/// What A2DP Windows Bridge (v1, 2.0.x) left: each found item's short
/// description. Only reported: a third-party tool (EncoDeck) relies on
/// the old pipe and mutex, which the core itself keeps (compat.rs).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OldApp {
    pub found: Vec<&'static str>,
    /// The per-user checks were skipped (service mode: the account is not
    /// the user's)
    pub user_part_skipped: bool,
}

/// A folder the old app kept its files in
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldFolder {
    /// 2.0.x's program, `%LOCALAPPDATA%\A2DP Windows Bridge\a2dpwb-core.exe`
    /// (an empty folder left behind does not count)
    Program,
    /// The settings folder `%APPDATA%\A2DPWB`, which BlueCaster takes over
    /// at its first start: still there, something keeps it or writes to it
    Settings,
}

/// The registry entries, processes and folders of the old app, by what
/// was found (pure: `key`, `value`, `running` and `folder` answer each
/// check). Not the old mutexes: BlueCaster's core holds them itself while
/// it runs (compat.rs).
pub fn old_app(
    key: impl Fn(win_sys::environment::Hive, &str) -> bool,
    value: impl Fn(&str, &str) -> bool,
    running: &[String],
    folder: impl Fn(OldFolder) -> bool,
    user: bool,
) -> OldApp {
    use win_sys::environment::Hive;
    const UNINSTALL: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\";
    // The installer's OldV2Guid, V1UninstKey and NsisUninstKey (BlueCaster.iss)
    let v2 = format!("{UNINSTALL}{{DE4C0AE2-6745-4C09-9478-7FA6C48527F4}}_is1");
    let v1 = format!("{UNINSTALL}{{4D8EA889-0FE6-4753-A25F-2C1A3E4BF658}}_is1");
    let nsis = format!("{UNINSTALL}A2DP Windows Bridge");
    let mut found = Vec::new();
    if user && key(Hive::User, &v2) {
        found.push("2.0.x Apps entry");
    }
    if user && key(Hive::User, &nsis) {
        found.push("2.0.0-2.0.2 Apps entry");
    }
    if (user && key(Hive::User, &v1)) || key(Hive::Machine, &v1) {
        found.push("v1 Apps entry");
    }
    if user && value(r"Software\Microsoft\Windows\CurrentVersion\Run", crate::compat::OLD_RUN_VALUE_NAME) {
        found.push("old start-with-Windows entry");
    }
    let runs = |exe: &str| running.iter().any(|p| p.eq_ignore_ascii_case(exe));
    if runs(crate::compat::OLD_CORE_EXE) {
        found.push("2.0.x core running");
    }
    // v1's program and 2.0.x's window share the name
    if runs(crate::compat::V1_EXE) {
        found.push("A2DPWB.exe running");
    }
    if user && folder(OldFolder::Program) {
        found.push("2.0.x program files");
    }
    if user && folder(OldFolder::Settings) {
        found.push("old settings folder (A2DPWB)");
    }
    OldApp { found, user_part_skipped: !user }
}

fn old_app_line(out: &mut String, o: &OldApp) {
    let found = if o.found.is_empty() { "nothing found".to_owned() } else { o.found.join(", ") };
    let skipped = if o.user_part_skipped { " (per-user entries not checked: service)" } else { "" };
    let _ = writeln!(out, "  A2DP Windows Bridge: {found}{skipped}");
}

/// Windows' own power plans by GUID; a plan made by the user is "custom"
/// (its name is the user's)
pub fn plan_name(guid: u128) -> &'static str {
    match guid {
        0x381b4222_f694_41f0_9685_ff5bb260df2e => "Balanced",
        0x8c5e7fda_e8bf_4a96_9a85_a6e23a8c635c => "High performance",
        0xa1841308_3541_4fab_bc81_f71556f20b4a => "Power saver",
        0xe9a42b02_d5df_448d_aa00_03f14749eb61 => "Ultimate Performance",
        _ => "custom",
    }
}

/// Power and sleep as they bear on a USB adapter
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Power {
    pub source: win_sys::environment::PowerSource,
    pub plan: win_sys::environment::PlanUsb,
    pub sleep: win_sys::environment::SleepSetup,
    pub uptime: Duration,
    pub last_wake: Option<Duration>,
    /// The adapter's own values (win_sys::environment::DEVICE_POWER_VALUES)
    pub adapter: Vec<(&'static str, u32)>,
    /// There is an adapter in use to read them from
    pub adapter_known: bool,
}

/// "3 d 4 h", "2 h 10 min", "12 min", "40 s"
pub fn duration_text(d: Duration) -> String {
    let s = d.as_secs();
    let (days, hours, mins) = (s / 86_400, s / 3600 % 24, s / 60 % 60);
    if days > 0 {
        format!("{days} d {hours} h")
    } else if hours > 0 {
        format!("{hours} h {mins} min")
    } else if mins > 0 {
        format!("{mins} min")
    } else {
        format!("{s} s")
    }
}

fn on_off(v: Option<u32>) -> &'static str {
    match v {
        Some(0) => "disabled",
        Some(_) => "enabled",
        None => "not set",
    }
}

fn power_lines(out: &mut String, p: &Power) {
    let source = match (p.source.ac, p.source.battery) {
        (_, Some(false)) => "mains (no battery)",
        (Some(true), _) => "mains",
        (Some(false), _) => "battery",
        (None, _) => "unknown",
    };
    let saver = if p.source.saver { ", battery saver on" } else { "" };
    let plan = p.plan.scheme.map_or("unknown", plan_name);
    let _ = writeln!(
        out,
        "  Power: {source}{saver}; plan {plan}, USB selective suspend {} on mains, {} on battery",
        on_off(p.plan.ac),
        on_off(p.plan.dc)
    );
    let sleep = match (p.sleep.modern_standby, p.sleep.s3) {
        (Some(true), _) => "Modern Standby",
        (_, Some(true)) => "S3",
        _ => "unknown",
    };
    let fast = match (p.sleep.fast_startup, p.sleep.hibernation_file) {
        (Some(true), Some(true)) => "on",
        (Some(true), Some(false)) => "set, but no hibernation file (off)",
        (Some(true), None) => "on (hibernation file unknown)",
        (Some(false), _) => "off",
        (None, _) => "unknown",
    };
    let wake = match p.last_wake {
        Some(d) => format!("{} ago", duration_text(d)),
        None => "none since Windows started".to_owned(),
    };
    let _ = writeln!(
        out,
        "  Sleep: {sleep}, fast startup {fast}; up {}, last wake from sleep {wake}",
        duration_text(p.uptime)
    );
    if !p.adapter_known {
        return;
    }
    let values = if p.adapter.is_empty() {
        "none set".to_owned()
    } else {
        p.adapter.iter().map(|(n, v)| format!("{n} {v}")).collect::<Vec<_>>().join(", ")
    };
    let _ = writeln!(out, "  Adapter power values: {values}");
}

/// "Windows 11 Pro 24H2, build 26100.2605"
pub fn windows_text(v: &win_sys::environment::WindowsVersion) -> String {
    let build = v.build.unwrap_or(0);
    let server = v.installation_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("Server"));
    let product = if server {
        "Windows Server"
    } else if build >= 22000 {
        "Windows 11"
    } else {
        "Windows 10"
    };
    let edition = v.edition.as_deref().map(edition_name).unwrap_or_default();
    let mut s = product.to_owned();
    for part in [edition, v.display_version.as_deref().unwrap_or_default()] {
        if !part.is_empty() && !server {
            s.push(' ');
            s.push_str(part);
        }
    }
    if build > 0 {
        let _ = write!(s, ", build {build}");
        if let Some(ubr) = v.ubr {
            let _ = write!(s, ".{ubr}");
        }
    }
    s
}

/// The edition as Windows names it, from its EditionID
fn edition_name(id: &str) -> &str {
    match id {
        "Core" => "Home",
        "CoreN" => "Home N",
        "CoreSingleLanguage" => "Home Single Language",
        "Professional" => "Pro",
        "ProfessionalN" => "Pro N",
        "ProfessionalEducation" => "Pro Education",
        "ProfessionalWorkstation" => "Pro for Workstations",
        "EnterpriseS" => "Enterprise LTSC",
        "IoTEnterpriseS" => "IoT Enterprise LTSC",
        other => other,
    }
}

/// "x64", "ARM64"
pub fn machine_name(machine: u16) -> String {
    match machine {
        0x8664 => "x64".into(),
        0xAA64 => "ARM64".into(),
        0x014C => "x86".into(),
        m => format!("machine 0x{m:04X}"),
    }
}

/// The app's architecture as Rust names it -> Windows' name
fn arch_name(arch: &str) -> &str {
    match arch {
        "x86_64" => "x64",
        "aarch64" => "ARM64",
        "x86" => "x86",
        other => other,
    }
}

// ---------------------------------------------------------------------------
// The report
// ---------------------------------------------------------------------------

/// Everything [`gather`] read
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub windows: win_sys::environment::WindowsVersion,
    /// The PC's processor architecture (IMAGE_FILE_MACHINE_*)
    pub machine: Option<u16>,
    /// The app's ("x86_64")
    pub app_arch: &'static str,
    /// The core runs as a Windows service (else in the user's session)
    pub service: bool,
    pub radios: Radios,
    pub receivers: Vec<Receiver>,
    pub wifi: Result<Vec<WifiIn>, String>,
    pub security: Security,
    pub old_app: OldApp,
    pub power: Power,
}

/// What [`gather`] needs to know about the app
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// The adapter BlueCaster uses (or would use): its instance ID
    pub in_use: Option<String>,
    /// Settings::adapter_filter_on, as the adapter list uses it
    pub filter: bool,
    pub service: bool,
}

/// Reads the environment (read-only, about a tenth of a second)
pub fn gather(ctx: &Context) -> Report {
    use win_sys::environment as env;
    let adapters = crate::adapter::adapters(false, ctx.filter);
    let windows_radios = win_sys::bt_radios::radios();
    let in_use = ctx.in_use.as_deref();
    let radios = radios(&adapters, &windows_radios, in_use, win_sys::bt_radios::switched_on());
    let nodes = env::usb_nodes();
    let wifi = win_sys::wlan::survey()
        .map(|s| {
            s.interfaces
                .into_iter()
                .map(|i| WifiIn { description: i.description, connected: i.connected, channel: i.channel })
                .collect()
        })
        .map_err(|e| format!("0x{:08X}", e.code().0 as u32));
    let running: Vec<String> = win_sys::process::processes().unwrap_or_default().into_iter().map(|p| p.exe).collect();
    let folder = |var: &str| std::env::var_os(var).map(std::path::PathBuf::from);
    let (local, roaming) = (folder("LOCALAPPDATA"), folder("APPDATA"));
    let old_app = old_app(
        env::reg_key_exists,
        |key, name| env::reg_string(env::Hive::User, key, name) != RegValue::Missing,
        &running,
        |f| match f {
            OldFolder::Program => local
                .as_ref()
                .is_some_and(|l| l.join(crate::compat::OLD_INSTALL_DIR).join(crate::compat::OLD_CORE_EXE).is_file()),
            OldFolder::Settings => {
                roaming.as_ref().is_some_and(|r| r.join(crate::compat::OLD_SETTINGS_FOLDER).is_dir())
            }
        },
        !ctx.service,
    );
    Report {
        windows: env::windows_version(),
        machine: env::native_machine(),
        app_arch: std::env::consts::ARCH,
        service: ctx.service,
        receivers: receivers(&nodes, in_use),
        radios,
        wifi,
        security: Security {
            products: env::security_products(),
            controlled_folder_access: env::controlled_folder_access(),
            memory_integrity: env::memory_integrity(),
        },
        old_app,
        power: Power {
            source: env::power_source(),
            plan: env::plan_usb(),
            sleep: env::sleep_setup(),
            uptime: env::uptime(),
            last_wake: env::since_last_wake(),
            adapter: in_use.map(env::device_power).unwrap_or_default(),
            adapter_known: in_use.is_some(),
        },
    }
}

impl Report {
    /// "Windows 11 Pro 24H2 (build 26100.2605, x64)": the report form's
    /// Windows field
    pub fn windows_field(&self) -> String {
        let full = windows_text(&self.windows);
        let (name, build) = full.split_once(", ").unwrap_or((&full, ""));
        let machine = self.machine.map(machine_name).unwrap_or_else(|| arch_name(self.app_arch).to_owned());
        if build.is_empty() { format!("{name} ({machine})") } else { format!("{name} ({build}, {machine})") }
    }

    /// The facts a GitHub report is prefilled with
    pub fn facts(&self) -> ipc::ReportFacts {
        ipc::ReportFacts {
            windows: Some(self.windows_field()),
            other_adapters: Some(self.radios.other_enabled()),
            wifi_band: self.wifi.as_ref().ok().and_then(|w| wifi_fact(w)),
        }
    }

    /// The diagnostics' [Environment] section
    pub fn section(&self) -> String {
        let mut out = String::from("\n[Environment]\n");
        let machine = self.machine.map(machine_name).unwrap_or_else(|| "unknown".into());
        let app = arch_name(self.app_arch);
        let emulated = if self.machine.is_some_and(|m| machine_name(m) != app) { ", emulated" } else { "" };
        let _ = writeln!(
            out,
            "  Windows: {} on {machine}; app {app}{emulated}, {}",
            windows_text(&self.windows),
            if self.service { "as a Windows service" } else { "in the user's session" }
        );
        radio_lines(&mut out, &self.radios);
        if self.receivers.is_empty() {
            out.push_str("  2.4 GHz receivers: none recognised\n");
        }
        for r in &self.receivers {
            let place = match r.place {
                Place::SameHub => "on the same USB hub as the adapter",
                Place::SameController => "on the same USB controller as the adapter",
                Place::Elsewhere => "on another USB controller",
                Place::Unknown => "place unknown",
            };
            let _ = writeln!(
                out,
                "  2.4 GHz receiver: {} {} [{:04X}:{:04X}], {place}",
                r.kind.vendor, r.kind.kind, r.vid, r.pid
            );
        }
        wifi_lines(&mut out, &self.wifi);
        security_line(&mut out, &self.security);
        old_app_line(&mut out, &self.old_app);
        power_lines(&mut out, &self.power);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use win_sys::environment::{Hive, PlanUsb, PowerSource, SleepSetup, UsbNode, WindowsVersion};

    #[test]
    fn receivers_by_usb_id() {
        let k = |vid, pid| receiver_kind(vid, pid).map(|r| (r.vendor, r.kind));
        assert_eq!(k(0x046D, 0xC52B), Some(("Logitech", "Unifying receiver")));
        assert_eq!(k(0x046D, 0xC532), Some(("Logitech", "Unifying receiver")));
        assert_eq!(k(0x046D, 0xC548), Some(("Logitech", "Bolt receiver")));
        assert_eq!(k(0x046D, 0xC539), Some(("Logitech", "wireless receiver")));
        assert_eq!(k(0x046D, 0xC54F), Some(("Logitech", "wireless receiver")));
        assert_eq!(k(0x045E, 0x07FD), Some(("Microsoft", "wireless transceiver")));
        // Wired Logitech mice and keyboards, older 27 MHz receivers, others
        assert_eq!(k(0x046D, 0xC24A), None);
        assert_eq!(k(0x046D, 0xC339), None);
        assert_eq!(k(0x046D, 0xC512), None);
        assert_eq!(k(0x046D, 0xC550), None);
        assert_eq!(k(0x045E, 0x0800), None);
        assert_eq!(k(0x2357, 0x0604), None);
    }

    fn node(id: &str, vid: u16, pid: u16, hub: &str, root: &str) -> UsbNode {
        UsbNode { instance_id: id.into(), vid, pid, hub: Some(hub.into()), root_hub: Some(root.into()) }
    }

    const ROOT1: &str = r"USB\ROOT_HUB30\4&1";
    const ROOT2: &str = r"USB\ROOT_HUB30\4&2";
    const HUB: &str = r"USB\VID_05E3&PID_0610\5&1";

    #[test]
    fn receivers_are_placed_against_the_adapter() {
        let adapter = r"USB\VID_2357&PID_0604\E848B8C82000";
        let nodes = [
            node(adapter, 0x2357, 0x0604, HUB, ROOT1),
            node(r"USB\VID_046D&PID_C52B\5&a", 0x046D, 0xC52B, HUB, ROOT1),
            node(r"USB\VID_046D&PID_C548\5&b", 0x046D, 0xC548, ROOT1, ROOT1),
            node(r"USB\VID_045E&PID_07FD\5&c", 0x045E, 0x07FD, ROOT2, ROOT2),
            node(r"USB\VID_046D&PID_C24A\5&d", 0x046D, 0xC24A, HUB, ROOT1),
        ];
        let r = receivers(&nodes, Some(&adapter.to_ascii_lowercase()));
        let places: Vec<(u16, Place)> = r.iter().map(|r| (r.pid, r.place)).collect();
        assert_eq!(places, [(0xC52B, Place::SameHub), (0xC548, Place::SameController), (0x07FD, Place::Elsewhere)]);
        // Without an adapter: found, not placed
        assert!(receivers(&nodes, None).iter().all(|r| r.place == Place::Unknown));
        // Both on the PC's own ports: the same root hub is no "same hub"
        let a = UsbPlace { hub: Some(ROOT1.into()), root_hub: Some(ROOT1.into()) };
        assert_eq!(place(&a, Some(&a.clone())), Place::SameController);
        assert_eq!(place(&UsbPlace::default(), Some(&a)), Place::Unknown);
    }

    fn radio(vid: u16, pid: u16, service: &str, winusb: bool, problem: Option<u32>) -> RadioIn {
        RadioIn {
            instance_id: format!(r"USB\VID_{vid:04X}&PID_{pid:04X}\1"),
            vid,
            pid,
            vendor: "Intel".into(),
            service: service.into(),
            winusb,
            problem,
            windows_runs: !winusb && problem.is_none(),
            company: Some(0x0002),
            in_use: winusb,
        }
    }

    #[test]
    fn radio_summary_counts_the_enabled_others() {
        let r = Radios {
            usb: vec![
                radio(0x2357, 0x0604, "WinUSB", true, None),
                radio(0x8087, 0x0033, "BTHUSB", false, None),
                radio(0x0BDA, 0xA728, "BTHUSB", false, Some(PROBLEM_DISABLED)),
                RadioIn { in_use: false, ..radio(0x0BDA, 0x8771, "WinUSB", true, None) },
            ],
            other_bus: vec![Some(0x001D)],
            windows_on: Some(true),
        };
        // The enabled Intel and the radio on another bus; not the disabled
        // one, not BlueCaster's, not the idle one on WinUSB
        assert_eq!(r.other_enabled(), 2);
        let mut out = String::new();
        radio_lines(&mut out, &r);
        assert_eq!(
            out,
            "  Bluetooth adapters: 2 on WinUSB, 2 on another driver, 1 not on USB; 2 other enabled; Windows' Bluetooth on\n\
             \x20   not on USB, Windows' Bluetooth runs it (chip: Qualcomm)\n"
        );
        // Each USB adapter's own state goes in its block
        let states: Vec<String> = r.usb.iter().map(radio_state).collect();
        assert_eq!(
            states,
            [
                "used by BlueCaster",
                "enabled, Windows' Bluetooth runs it (chip: Intel)",
                "disabled",
                "on WinUSB, not used by BlueCaster"
            ]
        );
        assert_eq!(Radios::default().other_enabled(), 0);
    }

    #[test]
    fn wifi_bands_from_channel_numbers() {
        assert_eq!(band(6), Band::Ghz2_4);
        assert_eq!(band(11), Band::Ghz2_4);
        assert_eq!(band(14), Band::Ghz2_4);
        assert_eq!(band(1), Band::Ghz2_4Or6);
        assert_eq!(band(13), Band::Ghz2_4Or6);
        assert_eq!(band(36), Band::Ghz5);
        assert_eq!(band(144), Band::Ghz5);
        assert_eq!(band(149), Band::Ghz5Or6);
        assert_eq!(band(177), Band::Ghz5Or6);
        assert_eq!(band(37), Band::Ghz6);
        assert_eq!(band(233), Band::Ghz6);
        assert_eq!(band(0), Band::Unknown);
        assert_eq!(band(20), Band::Unknown);
        let w = |connected, channel| WifiIn { description: "Wi-Fi 6E AX211".into(), connected, channel };
        assert_eq!(wifi_fact(&[]).as_deref(), Some("none"));
        assert_eq!(wifi_fact(&[w(false, None)]).as_deref(), Some("none"));
        assert_eq!(wifi_fact(&[w(true, Some(6))]).as_deref(), Some("2.4"));
        assert_eq!(wifi_fact(&[w(true, Some(36)), w(true, Some(6))]).as_deref(), Some("2.4"));
        assert_eq!(wifi_fact(&[w(true, Some(36))]).as_deref(), Some("5/6"));
        assert_eq!(wifi_fact(&[w(true, Some(161))]).as_deref(), Some("5/6"));
        // Channel 1 may be 6 GHz: not told
        assert_eq!(wifi_fact(&[w(true, Some(1))]), None);
    }

    #[test]
    fn old_app_leftovers_are_reported_not_removed() {
        let none = old_app(|_, _| false, |_, _| false, &[], |_| false, true);
        assert!(none.found.is_empty());
        let v2 = |hive: Hive, key: &str| hive == Hive::User && key.contains("DE4C0AE2");
        let all = old_app(
            v2,
            |key, name| key.ends_with("Run") && name == "A2DPWB",
            &["explorer.exe".into(), "A2DPWB-CORE.EXE".into(), "a2dpwb.exe".into()],
            |f| f == OldFolder::Program,
            true,
        );
        assert_eq!(
            all.found,
            [
                "2.0.x Apps entry",
                "old start-with-Windows entry",
                "2.0.x core running",
                "A2DPWB.exe running",
                "2.0.x program files"
            ]
        );
        // v1 installed for all users
        let v1 = old_app(|h, k| h == Hive::Machine && k.contains("4D8EA889"), |_, _| false, &[], |_| false, true);
        assert_eq!(v1.found, ["v1 Apps entry"]);
        // As a service: HKCU and the profile folders are not the user's
        let service = old_app(v2, |_, _| true, &[], |_| true, false);
        assert!(service.found.is_empty() && service.user_part_skipped);
    }

    #[test]
    fn durations_and_names() {
        assert_eq!(duration_text(Duration::from_secs(40)), "40 s");
        assert_eq!(duration_text(Duration::from_secs(12 * 60 + 5)), "12 min");
        assert_eq!(duration_text(Duration::from_secs(2 * 3600 + 10 * 60)), "2 h 10 min");
        assert_eq!(duration_text(Duration::from_secs(3 * 86_400 + 4 * 3600 + 59)), "3 d 4 h");
        assert_eq!(plan_name(0x381b4222_f694_41f0_9685_ff5bb260df2e), "Balanced");
        assert_eq!(plan_name(1), "custom");
        assert_eq!(machine_name(0xAA64), "ARM64");
        let v = WindowsVersion {
            edition: Some("Professional".into()),
            display_version: Some("24H2".into()),
            build: Some(26100),
            ubr: Some(2605),
            installation_type: Some("Client".into()),
        };
        assert_eq!(windows_text(&v), "Windows 11 Pro 24H2, build 26100.2605");
        let ten = WindowsVersion {
            build: Some(19045),
            display_version: Some("22H2".into()),
            edition: Some("Core".into()),
            ..v.clone()
        };
        assert_eq!(windows_text(&ten), "Windows 10 Home 22H2, build 19045.2605");
        assert_eq!(windows_text(&WindowsVersion::default()), "Windows 10");
    }

    /// A report as a PC with everything to tell
    fn sample() -> Report {
        Report {
            windows: WindowsVersion {
                edition: Some("Core".into()),
                display_version: Some("24H2".into()),
                build: Some(26100),
                ubr: Some(4652),
                installation_type: Some("Client".into()),
            },
            machine: Some(0xAA64),
            app_arch: "x86_64",
            service: false,
            radios: Radios {
                usb: vec![radio(0x2357, 0x0604, "WinUSB", true, None), radio(0x8087, 0x0033, "BTHUSB", false, None)],
                other_bus: Vec::new(),
                windows_on: Some(true),
            },
            receivers: vec![Receiver {
                kind: receiver_kind(0x046D, 0xC52B).unwrap(),
                vid: 0x046D,
                pid: 0xC52B,
                place: Place::SameHub,
            }],
            wifi: Ok(vec![WifiIn {
                description: "Intel(R) Wi-Fi 6E AX211 160MHz".into(),
                connected: true,
                channel: Some(6),
            }]),
            security: Security {
                products: Ok(vec![
                    SecurityProduct {
                        kind: ProductKind::Antivirus,
                        name: "ESET Security".into(),
                        state: ProductState::On,
                    },
                    SecurityProduct {
                        kind: ProductKind::Antispyware,
                        name: "ESET Security".into(),
                        state: ProductState::On,
                    },
                    SecurityProduct {
                        kind: ProductKind::Firewall,
                        name: "Windows Firewall".into(),
                        state: ProductState::Off,
                    },
                ]),
                controlled_folder_access: RegValue::Missing,
                memory_integrity: RegValue::Value(1),
            },
            old_app: OldApp { found: vec!["2.0.x Apps entry"], user_part_skipped: false },
            power: Power {
                source: PowerSource { ac: Some(false), battery: Some(true), saver: true },
                plan: PlanUsb { scheme: Some(0x381b4222_f694_41f0_9685_ff5bb260df2e), ac: Some(1), dc: Some(0) },
                sleep: SleepSetup {
                    fast_startup: Some(true),
                    hibernation_file: Some(true),
                    modern_standby: Some(true),
                    s3: Some(false),
                },
                uptime: Duration::from_secs(3 * 86_400 + 3600),
                last_wake: Some(Duration::from_secs(125 * 60)),
                adapter: vec![("IdleInWorkingState", 1), ("SystemWakeEnabled", 0)],
                adapter_known: true,
            },
        }
    }

    #[test]
    fn the_section_reads_as_it_should() {
        assert_eq!(
            sample().section(),
            "\n[Environment]\n\
             \x20 Windows: Windows 11 Home 24H2, build 26100.4652 on ARM64; app x64, emulated, in the user's session\n\
             \x20 Bluetooth adapters: 1 on WinUSB, 1 on another driver, 0 not on USB; 1 other enabled; Windows' Bluetooth on\n\
             \x20 2.4 GHz receiver: Logitech Unifying receiver [046D:C52B], on the same USB hub as the adapter\n\
             \x20 Wi-Fi: Intel(R) Wi-Fi 6E AX211 160MHz: connected, channel 6 (2.4 GHz)\n\
             \x20 Security: ESET Security (antivirus, antispyware: on); Windows Firewall (firewall: off)\n\
             \x20 Controlled folder access off, memory integrity on\n\
             \x20 A2DP Windows Bridge: 2.0.x Apps entry\n\
             \x20 Power: battery, battery saver on; plan Balanced, USB selective suspend enabled on mains, disabled on battery\n\
             \x20 Sleep: Modern Standby, fast startup on; up 3 d 1 h, last wake from sleep 2 h 5 min ago\n\
             \x20 Adapter power values: IdleInWorkingState 1, SystemWakeEnabled 0\n"
        );
        let f = sample().facts();
        assert_eq!(f.windows.as_deref(), Some("Windows 11 Home 24H2 (build 26100.4652, ARM64)"));
        assert_eq!(f.other_adapters, Some(1));
        assert_eq!(f.wifi_band.as_deref(), Some("2.4"));
    }

    #[test]
    fn the_section_has_nothing_to_mask() {
        // What the masker would replace is not there in the first place:
        // the section of a full report comes out of it unchanged
        let text = sample().section();
        let mut m = crate::diag::Masker::new();
        m.know_computer("DESKTOP-7Q2X9ZB");
        assert_eq!(m.mask(&text), text);
        // A product name that happens to hold the computer's name is masked
        let mut r = sample();
        r.security.products = Ok(vec![SecurityProduct {
            kind: ProductKind::Antivirus,
            name: "Guard for DESKTOP-7Q2X9ZB".into(),
            state: ProductState::On,
        }]);
        let masked = m.mask(&r.section());
        assert!(masked.contains("Guard for <computer> (antivirus: on)"), "{masked}");
    }

    #[test]
    fn unreadable_parts_say_so() {
        let mut r = sample();
        r.wifi = Err("0x80070005".into());
        r.security.products = Err("0x80040154".into());
        r.security.controlled_folder_access = RegValue::Unreadable(5);
        r.power.adapter_known = false;
        r.power.last_wake = None;
        r.old_app = OldApp { found: Vec::new(), user_part_skipped: true };
        r.receivers.clear();
        let s = r.section();
        assert!(s.contains("  Wi-Fi: not readable (0x80070005)\n"), "{s}");
        assert!(s.contains("  Security: not readable (0x80040154)\n"), "{s}");
        assert!(s.contains("Controlled folder access unknown"), "{s}");
        assert!(s.contains("last wake from sleep none since Windows started"), "{s}");
        assert!(s.contains("  A2DP Windows Bridge: nothing found (per-user entries not checked: service)\n"), "{s}");
        assert!(s.contains("  2.4 GHz receivers: none recognised\n"), "{s}");
        assert!(!s.contains("Adapter power values"), "{s}");
        assert_eq!(r.facts().wifi_band, None);
    }

    /// Read-only, on this PC (cargo test -p bluecaster-core
    /// environment_of_this_pc -- --ignored --nocapture)
    #[test]
    #[ignore = "reads this PC's environment"]
    fn environment_of_this_pc() {
        let in_use = crate::adapter::adapters(false, true)
            .into_iter()
            .find(|a| a.device.driver_kind == DriverKind::WinUsb)
            .map(|a| a.device.instance_id);
        let started = std::time::Instant::now();
        let r = gather(&Context { in_use, filter: true, service: false });
        let took = started.elapsed();
        let mut m = crate::diag::Masker::new();
        if let Some(n) = win_sys::computer::computer_name() {
            m.know_computer(&n);
        }
        println!("{}", m.mask(&r.section()));
        println!("{:?}", r.facts());
        println!("took {took:?}");
    }
}
