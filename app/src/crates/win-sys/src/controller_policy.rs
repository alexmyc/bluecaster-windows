//! 3-tier fail-closed Bluetooth controller policy and optional per-machine
//! driver pinning (`config/adapter_pin.json`).
//!
//! - **`SupportLevel::Verified`**:
//!   - **Maintainer Hardware-Tested (`ValidationBasis::MaintainerHardwareTested`):**
//!     Intel AX200 (`USB\VID_8087&PID_0029`) — directly validated on physical
//!     hardware across WinUSB takeover, warm-boot firmware reuse, LDAC 990 /
//!     AAC VBR 5 / SBC-XQ streaming, simultaneous BLE HOGP mouse coexistence,
//!     and crash/sleep native-driver restoration.
//!   - **Upstream Driver/Loader Path (`ValidationBasis::UpstreamDriverPath`):**
//!     Other Intel AX/AC/BE, Realtek RTL8761/8821/8822/8851/8852 + OEM dongles,
//!     CSR8510, ASUS USB-BT400, and MediaTek MT7921/MT7925 PIDs carrying
//!     upstream BlueCaster WinUSB + firmware loader paths (**hardware-untested
//!     by this fork's maintainer**; see `docs/hardware-validation-matrix.md`).
//! - **`SupportLevel::Experimental`**: Controllers whose vendor or chip family
//!   has partial/untested loader support (Qualcomm ROME/WCN/AR30xx, untested
//!   MediaTek/Broadcom/Realtek PIDs, Barrot, Marvell, Actions). Refused under
//!   default fail-closed policy unless explicitly opted in (`--force-unsupported`
//!   or config `allow_experimental` / `allow_unverified_adapter`).
//! - **`SupportLevel::Unknown`**: Unrecognized USB VID:PID. Strictly refused by
//!   default (stays safely on native Windows Bluetooth) unless explicitly
//!   overridden via `--force-unsupported` / `allow_unverified_adapter = true`.
//!
//! Machine-specific INF/version pinning (for example locking a laptop's
//! built-in Intel AX200 to a specific `oemNNN.inf` and driver version) lives
//! strictly in an optional local `config/adapter_pin.json` file rather than
//! hardcoded in Rust source, so public builds work cleanly across any PC.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use crate::driver::DriverRecord;

/// Environment variable overriding the optional local `adapter_pin.json` path.
pub const ADAPTER_PIN_ENV: &str = "WINDOWS_LDAC_ADAPTER_PIN";

/// Optional explicit workspace root supplied by `--workspace <dir>` when
/// `bluecaster-core.exe` runs from ACL-locked `%ProgramFiles%\BlueCaster\`.
static WORKSPACE_OVERRIDE: OnceLock<PathBuf> = OnceLock::new();

/// Registers an explicit workspace root so `AdapterPin::discover_path()` finds
/// `<workspace>\config\adapter_pin.json` even when the binary executes from
/// `%ProgramFiles%\BlueCaster\`.
pub fn set_workspace_override(dir: PathBuf) {
    let _ = WORKSPACE_OVERRIDE.set(dir);
}

/// 3-tier Bluetooth controller support classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupportLevel {
    /// Tested WinUSB + firmware bring-up and clean native-driver restore.
    Verified,
    /// Known vendor/loader family, not broadly verified across hardware revisions.
    Experimental,
    /// Unrecognized controller; refused by default under fail-closed policy.
    Unknown,
}

impl SupportLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            SupportLevel::Verified => "verified",
            SupportLevel::Experimental => "experimental",
            SupportLevel::Unknown => "unknown",
        }
    }
}

/// Distinguishes controllers directly validated on physical hardware by this
/// fork's maintainer from controllers relying on upstream BlueCaster loader
/// paths that remain hardware-untested in this fork.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValidationBasis {
    /// Directly tested on physical hardware across takeover, streaming, BLE HID
    /// coexistence, and crash/sleep native restoration.
    MaintainerHardwareTested,
    /// Upstream BlueCaster WinUSB + firmware loader path; hardware-untested in
    /// this fork until verified by contributors.
    UpstreamDriverPath,
    /// Experimental vendor/chip loader; refused by default.
    Experimental,
    /// Unrecognized USB VID:PID; strictly refused by default.
    Unknown,
}

impl ValidationBasis {
    pub fn as_str(self) -> &'static str {
        match self {
            ValidationBasis::MaintainerHardwareTested => "maintainer_hardware_tested",
            ValidationBasis::UpstreamDriverPath => "upstream_driver_path_untested",
            ValidationBasis::Experimental => "experimental",
            ValidationBasis::Unknown => "unknown",
        }
    }
}

/// Classification outcome for a USB Bluetooth controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControllerClassification {
    pub vid: u16,
    pub pid: u16,
    pub vendor: String,
    pub level: SupportLevel,
    pub validation: ValidationBasis,
    pub reason: String,
}

/// Policy controls for WinUSB takeover gating.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TakeoverPolicy {
    /// Permit hardware-untested `ValidationBasis::UpstreamDriverPath` adapters
    /// (with warning). Under the default fail-closed policy, only
    /// `ValidationBasis::MaintainerHardwareTested` controllers are allowed
    /// without explicit opt-in (`--allow-untested` or `allow_untested = true`).
    pub allow_untested: bool,
    /// Permit `SupportLevel::Experimental` adapters (with warning).
    pub allow_experimental: bool,
    /// Override fail-closed refusal for `SupportLevel::Unknown`,
    /// `SupportLevel::Experimental`, and hardware-untested adapters (`--force-unsupported`).
    pub force_unsupported: bool,
}

impl TakeoverPolicy {
    pub const fn fail_closed() -> Self {
        Self { allow_untested: false, allow_experimental: false, force_unsupported: false }
    }

    /// Evaluates whether WinUSB takeover is allowed for `class`.
    /// Returns `Ok(warning_message)` when allowed, or `Err(refusal_reason)` when blocked.
    pub fn evaluate(&self, class: &ControllerClassification) -> Result<Option<String>, String> {
        match class.validation {
            ValidationBasis::MaintainerHardwareTested => Ok(None),
            ValidationBasis::UpstreamDriverPath => {
                if self.allow_untested || self.force_unsupported {
                    Ok(Some(format!(
                        "controller {:04X}:{:04X} ({}) uses an upstream driver/loader path that is hardware-untested in this fork ({}); proceeding due to explicit opt-in",
                        class.vid, class.pid, class.vendor, class.reason
                    )))
                } else {
                    Err(format!(
                        "controller {:04X}:{:04X} ({}) uses an upstream driver/loader path that is hardware-untested in this fork ({}); refusing WinUSB takeover under fail-closed policy (pass --allow-untested or set allow_untested=true in config/ldac_config.json to opt in)",
                        class.vid, class.pid, class.vendor, class.reason
                    ))
                }
            }
            ValidationBasis::Experimental => {
                if self.allow_experimental || self.force_unsupported {
                    Ok(Some(format!(
                        "controller {:04X}:{:04X} ({}) is experimental ({}); proceeding due to explicit opt-in",
                        class.vid, class.pid, class.vendor, class.reason
                    )))
                } else {
                    Err(format!(
                        "controller {:04X}:{:04X} ({}) is experimental ({}); refusing WinUSB takeover under fail-closed policy (pass --allow-experimental / --force-unsupported or set allow_experimental=true to override)",
                        class.vid, class.pid, class.vendor, class.reason
                    ))
                }
            }
            ValidationBasis::Unknown => {
                if self.force_unsupported {
                    Ok(Some(format!(
                        "controller {:04X}:{:04X} is unknown/unverified ({}); proceeding ONLY because --force-unsupported was set",
                        class.vid, class.pid, class.reason
                    )))
                } else {
                    Err(format!(
                        "controller {:04X}:{:04X} is unknown/unverified ({}); refusing WinUSB takeover to protect native Windows Bluetooth (pass --force-unsupported or set force_unsupported=true to override)",
                        class.vid, class.pid, class.reason
                    ))
                }
            }
        }
    }
}

/// Maintainer hardware-tested Intel Wireless Bluetooth USB PIDs (Intel AX200).
const MAINTAINER_TESTED_INTEL_PIDS: &[u16] = &[0x0029];

/// Upstream BlueCaster Tier-1 Intel Wireless Bluetooth USB PIDs (AX200, AX201,
/// AX210, AX211, BE200, 9260, 9560, 8265, 8260, 7265, 7260, 3168, 3165).
const VERIFIED_INTEL_PIDS: &[u16] = &[0x0025, 0x0026, 0x0029, 0x0032, 0x0033, 0x0036, 0x07DC, 0x0A2A, 0x0A2B, 0x0AAA];

/// Verified Realtek USB Bluetooth PIDs (under Realtek VID 0x0BDA).
const VERIFIED_REALTEK_PIDS: &[u16] = &[
    0x8771, 0xA728, 0xA729, 0x2550, 0x876E, 0x877C, // RTL8761BU
    0xB82C, 0xB00B, 0xB027, 0xB028, 0xB029, 0xB030, 0xB031, 0xB033, // RTL8822BU
    0xC821, 0xC031, 0xC829, 0xC831, 0xC851, // RTL8821CU
    0xC82C, // RTL8822CU
    0xD723, 0xB010, 0xB011, // RTL8723DU
    0xC852, // RTL8852AU
    0xB85B, 0x4853, 0xB81B, 0xB85D, // RTL8852BU / BE
    0xC85A, 0xC801, 0xC802, 0xC803, // RTL8852CU
    0xB851, 0x8150, 0x8151, 0x8152, 0xB58E, 0xB59E, 0xB60E, 0xB850, 0xB85E, // RTL8851BU
];

/// Verified OEM USB Bluetooth dongles and modules (VID, PID, label).
const VERIFIED_OEM_IDS: &[(u16, u16, &str)] = &[
    // TP-Link UB500 / UB600 / Realtek OEM dongles
    (0x2357, 0x0604, "Realtek (TP-Link UB500)"),
    (0x2357, 0x0607, "Realtek (TP-Link)"),
    (0x37AD, 0x0600, "Realtek (TP-Link UB600)"),
    (0x0B05, 0x190E, "Realtek (ASUS USB-BT500)"),
    (0x0B05, 0x100E, "Realtek (ASUS)"),
    (0x0B05, 0x185C, "Realtek (ASUS)"),
    (0x0B05, 0x1865, "Realtek (ASUS)"),
    (0x0B05, 0x18EA, "Realtek (ASUS)"),
    (0x0B05, 0x18EB, "Realtek (ASUS)"),
    (0x0B05, 0x18EF, "Realtek (ASUS)"),
    (0x2B89, 0x8761, "Realtek (RTL8761BU)"),
    (0x2B89, 0x3CFA, "Realtek (RTL8761BU)"),
    (0x2B89, 0x6275, "Realtek (RTL8761BU)"),
    (0x2C0A, 0x8761, "Realtek (RTL8761BU)"),
    (0x2550, 0x8761, "Realtek (RTL8761BU)"),
    (0x3188, 0x8771, "Realtek (RTL8761BU)"),
    (0x33F2, 0x1688, "Realtek (RTL8761BU)"),
    (0x6655, 0x8771, "Realtek (RTL8761BU)"),
    // CSR8510 ROM dongle
    (0x0A12, 0x0001, "CSR (CSR8510)"),
    // Broadcom verified USB dongle (ASUS USB-BT400)
    (0x0B05, 0x17CB, "Broadcom (ASUS USB-BT400)"),
    // MediaTek verified MT7921 / MT7925
    (0x0E8D, 0x7925, "MediaTek (MT7925)"),
    (0x13D3, 0x3606, "MediaTek (MT7921)"),
];

/// Parses `(VID, PID)` from a Windows USB device instance ID such as
/// `USB\VID_8087&PID_0029\...`.
pub fn parse_usb_vid_pid(instance_id: &str) -> Option<(u16, u16)> {
    let upper = instance_id.to_ascii_uppercase();
    let vid_pos = upper.find("VID_")?;
    let pid_pos = upper.find("PID_")?;
    let vid = u16::from_str_radix(upper.get(vid_pos + 4..vid_pos + 8)?, 16).ok()?;
    let pid = u16::from_str_radix(upper.get(pid_pos + 4..pid_pos + 8)?, 16).ok()?;
    Some((vid, pid))
}

/// Classifies a USB Bluetooth controller by `(vid, pid)` into the 3-tier
/// [`SupportLevel`] matrix.
pub fn classify_vid_pid(vid: u16, pid: u16) -> ControllerClassification {
    if vid == 0x8087 && MAINTAINER_TESTED_INTEL_PIDS.contains(&pid) {
        return ControllerClassification {
            vid,
            pid,
            vendor: "Intel".into(),
            level: SupportLevel::Verified,
            validation: ValidationBasis::MaintainerHardwareTested,
            reason: "maintainer hardware-tested Intel AX200 (8087:0029): WinUSB takeover, LDAC/AAC/SBC-XQ, BLE HID coexistence, and native restore verified".into(),
        };
    }
    if vid == 0x8087 && VERIFIED_INTEL_PIDS.contains(&pid) {
        return ControllerClassification {
            vid,
            pid,
            vendor: "Intel".into(),
            level: SupportLevel::Verified,
            validation: ValidationBasis::UpstreamDriverPath,
            reason: "upstream BlueCaster Intel driver/loader path (hardware-untested in this fork)".into(),
        };
    }
    if vid == 0x0BDA && VERIFIED_REALTEK_PIDS.contains(&pid) {
        return ControllerClassification {
            vid,
            pid,
            vendor: "Realtek".into(),
            level: SupportLevel::Verified,
            validation: ValidationBasis::UpstreamDriverPath,
            reason: "upstream BlueCaster Realtek driver/loader path (hardware-untested in this fork)".into(),
        };
    }
    if let Some(&(_, _, vendor)) = VERIFIED_OEM_IDS.iter().find(|&&(v, p, _)| v == vid && p == pid) {
        return ControllerClassification {
            vid,
            pid,
            vendor: vendor.into(),
            level: SupportLevel::Verified,
            validation: ValidationBasis::UpstreamDriverPath,
            reason: "upstream BlueCaster driver/loader path (hardware-untested in this fork)".into(),
        };
    }
    // Experimental tier: known BT vendors with partial or untested hardware revisions
    match vid {
        0x8087 => ControllerClassification {
            vid,
            pid,
            vendor: "Intel".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "unverified Intel PID; bootloader/restore behavior not explicitly confirmed".into(),
        },
        0x0BDA => ControllerClassification {
            vid,
            pid,
            vendor: "Realtek".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "Realtek PID outside upstream Bluetooth firmware list".into(),
        },
        0x0E8D => ControllerClassification {
            vid,
            pid,
            vendor: "MediaTek".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "MediaTek controller not on upstream supported hardware list".into(),
        },
        0x0CF3 => ControllerClassification {
            vid,
            pid,
            vendor: "Qualcomm".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "Qualcomm loader is experimental/untested on Windows WinUSB".into(),
        },
        0x0A5C => ControllerClassification {
            vid,
            pid,
            vendor: "Broadcom".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "Broadcom PatchRAM controller requires hardware verification".into(),
        },
        0x0A12 => ControllerClassification {
            vid,
            pid,
            vendor: "CSR".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "non-standard CSR PID".into(),
        },
        0x33FA if matches!(pid, 0x0001 | 0x0010 | 0x0012) => ControllerClassification {
            vid,
            pid,
            vendor: "Barrot".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "Barrot ROM dongle (experimental)".into(),
        },
        0x1286 if matches!(pid, 0x2044 | 0x2046 | 0x204B | 0x204C | 0x204E) => ControllerClassification {
            vid,
            pid,
            vendor: "Marvell".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "Marvell AVASTAR combo adapter (untested)".into(),
        },
        0x10D7 if pid == 0xB012 => ControllerClassification {
            vid,
            pid,
            vendor: "Actions".into(),
            level: SupportLevel::Experimental,
            validation: ValidationBasis::Experimental,
            reason: "Actions ATS2851 dongle (untested, broken HCI command quirks)".into(),
        },
        _ => ControllerClassification {
            vid,
            pid,
            vendor: "Unknown".into(),
            level: SupportLevel::Unknown,
            validation: ValidationBasis::Unknown,
            reason: "USB VID:PID is not a recognized supported Bluetooth controller".into(),
        },
    }
}

/// Classifies a USB instance ID (`USB\VID_XXXX&PID_YYYY\...`).
pub fn classify_instance_id(instance_id: &str) -> Option<ControllerClassification> {
    let (vid, pid) = parse_usb_vid_pid(instance_id)?;
    Some(classify_vid_pid(vid, pid))
}

/// Optional per-machine driver pin loaded from local `config/adapter_pin.json`.
///
/// Decouples machine-local INF slot names (such as `oemXX.inf`) and pinned
/// driver versions + `LowerFilters` from the codebase so the same binary works
/// safely on every PC while still enforcing strict version locking wherever
/// `adapter_pin.json` is configured.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdapterPin {
    pub schema_version: u32,
    /// Optional exact PnP instance ID to match (case-insensitive).
    pub instance_id: String,
    /// Optional hardware ID prefix to match, e.g. `USB\VID_8087&PID_0029\`.
    pub vid_pid_prefix: String,
    /// Optional human-friendly label for UI/logs (e.g. "Intel Wireless Bluetooth").
    pub label: String,
    /// Optional pinned INF filename in `%SystemRoot%\INF` (e.g. `oemXX.inf`).
    /// When empty, `pinned_version` + `pinned_section` can match dynamically.
    pub pinned_inf: String,
    #[serde(alias = "pinned_inf_section")]
    pub pinned_section: String,
    pub pinned_version: String,
    pub pinned_service: String,
    pub pinned_provider: String,
    pub pinned_description: String,
    pub pinned_class_guid: String,
    pub pinned_lower_filters: Vec<String>,
    /// When true, never fall back to unpinned `DiUninstallDevice` + PnP re-ranking
    /// (prevents Windows Update from silently replacing a pinned driver version).
    pub refuse_unpinned_fallback: bool,
    /// When true, always quiesce Windows' Bluetooth radio before `BTHUSB -> WinUSB`
    /// to drain active BLE links invisible to `BluetoothFindFirstDevice`.
    pub quiesce_windows_radio: bool,
}

impl AdapterPin {
    /// True when this pin configuration applies to `instance_id`.
    pub fn matches_instance(&self, instance_id: &str) -> bool {
        if !self.instance_id.is_empty() && self.instance_id.eq_ignore_ascii_case(instance_id) {
            return true;
        }
        if !self.vid_pid_prefix.is_empty() {
            let p = self.vid_pid_prefix.as_str();
            return instance_id.len() > p.len() && instance_id[..p.len()].eq_ignore_ascii_case(p);
        }
        false
    }

    /// True when this pin carries an explicit INF/version/service restore target.
    pub fn has_strict_driver_pin(&self) -> bool {
        !self.pinned_inf.is_empty() && !self.pinned_version.is_empty() && !self.pinned_service.is_empty()
    }

    /// Converts the pin into a [`DriverRecord`] used for strict matching & restore.
    pub fn to_driver_record(&self) -> DriverRecord {
        DriverRecord {
            inf_name: self.pinned_inf.clone(),
            inf_section: self.pinned_section.clone(),
            version: self.pinned_version.clone(),
            service: self.pinned_service.clone(),
            provider: self.pinned_provider.clone(),
            description: self.pinned_description.clone(),
            class_guid: self.pinned_class_guid.clone(),
            lower_filters: self.pinned_lower_filters.clone(),
        }
    }

    /// Short display label for status lines (e.g. `Intel Wireless Bluetooth 1.0.0.0`).
    pub fn display_label(&self) -> String {
        let name = if self.label.is_empty() { "Pinned Adapter" } else { self.label.as_str() };
        if self.pinned_version.is_empty() { name.to_string() } else { format!("{name} {}", self.pinned_version) }
    }

    /// Loads an [`AdapterPin`] from a specific JSON file path.
    pub fn load(path: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(path).ok()?;
        let pin: AdapterPin = serde_json::from_str(text.trim_start_matches('\u{FEFF}')).ok()?;
        if pin.instance_id.is_empty() && pin.vid_pid_prefix.is_empty() {
            return None;
        }
        Some(pin)
    }

    /// Loads an [`AdapterPin`] strictly rejecting NTFS reparse points/junctions
    /// and propagating corruption or I/O errors (`Ok(None)` ONLY on `NotFound`
    /// or empty identifier fields).
    pub fn load_no_reparse(path: &Path) -> std::io::Result<Option<Self>> {
        Self::load_no_reparse_with(path, crate::fs::read_to_string_no_reparse)
    }

    /// Reads `%ProgramData%\BlueCaster\adapter_pin.json` inside `LocalSystem`
    /// broker paths: rejects reparse points AND enforces trusted owner SID
    /// (`S-1-5-18` or `S-1-5-32-544`) on both directory and file.
    pub fn load_trusted_no_reparse(path: &Path) -> std::io::Result<Option<Self>> {
        Self::load_no_reparse_with(path, crate::fs::read_to_string_trusted_owner_no_reparse)
    }

    fn load_no_reparse_with(
        path: &Path,
        reader: fn(&Path) -> std::io::Result<String>,
    ) -> std::io::Result<Option<Self>> {
        let text = match reader(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let pin: AdapterPin = serde_json::from_str(text.trim_start_matches('\u{FEFF}'))
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if pin.instance_id.is_empty() && pin.vid_pid_prefix.is_empty() {
            return Ok(None);
        }
        Ok(Some(pin))
    }

    /// Discovers `config/adapter_pin.json`. When `--workspace <dir>` is
    /// explicitly supplied, resolves strictly `<dir>\config\adapter_pin.json`
    /// without falling back to `current_exe()`, `current_dir()` ancestors, or
    /// ambient environment variables.
    pub fn discover_path() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok();
        #[cfg(not(test))]
        let cwd = std::env::current_dir().ok();
        #[cfg(test)]
        let cwd: Option<PathBuf> = None;
        Self::discover_path_with(WORKSPACE_OVERRIDE.get().map(PathBuf::as_path), exe.as_deref(), cwd.as_deref())
    }

    fn discover_path_with(
        explicit_workspace: Option<&Path>,
        exe: Option<&Path>,
        cwd: Option<&Path>,
    ) -> Option<PathBuf> {
        if let Some(ws) = explicit_workspace {
            let candidate = ws.join("config").join("adapter_pin.json");
            return candidate.is_file().then_some(candidate);
        }
        if let Ok(p) = std::env::var(ADAPTER_PIN_ENV) {
            let trimmed = p.trim();
            if !trimmed.is_empty() {
                let pb = PathBuf::from(trimmed);
                if pb.is_file() {
                    return Some(pb);
                }
            }
        }
        if let Ok(cfg) = std::env::var("WINDOWS_LDAC_CONFIG") {
            let pb = PathBuf::from(cfg.trim());
            if let Some(dir) = pb.parent() {
                let candidate = dir.join("adapter_pin.json");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        if let Some(exe) = exe {
            for ancestor in exe.ancestors().skip(1).take(5) {
                let candidate = ancestor.join("config").join("adapter_pin.json");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        if let Some(cwd) = cwd {
            for ancestor in cwd.ancestors().take(4) {
                let candidate = ancestor.join("config").join("adapter_pin.json");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// Discovers and loads an [`AdapterPin`] if one is configured on this machine
    /// and matches `instance_id`.
    pub fn discover_for_instance(instance_id: &str) -> Option<Self> {
        let path = Self::discover_path()?;
        let pin = Self::load(&path)?;
        pin.matches_instance(instance_id).then_some(pin)
    }

    /// Discovers and loads any local [`AdapterPin`] configured on this machine.
    pub fn discover_any() -> Option<Self> {
        let path = Self::discover_path()?;
        Self::load(&path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_tier_support_level_and_fail_closed_policy() {
        let intel = classify_instance_id(r"USB\VID_8087&PID_0029\00000001").unwrap();
        assert_eq!(intel.level, SupportLevel::Verified);
        assert_eq!(intel.validation, ValidationBasis::MaintainerHardwareTested);
        assert_eq!(TakeoverPolicy::fail_closed().evaluate(&intel), Ok(None));

        let ax210 = classify_vid_pid(0x8087, 0x0032);
        assert_eq!(ax210.level, SupportLevel::Verified);
        assert_eq!(ax210.validation, ValidationBasis::UpstreamDriverPath);
        assert!(
            TakeoverPolicy::fail_closed().evaluate(&ax210).is_err(),
            "hardware-untested UpstreamDriverPath must fail closed by default"
        );
        assert!(
            TakeoverPolicy { allow_untested: true, allow_experimental: false, force_unsupported: false }
                .evaluate(&ax210)
                .is_ok()
        );
        assert!(
            TakeoverPolicy { allow_untested: false, allow_experimental: true, force_unsupported: false }
                .evaluate(&ax210)
                .is_err()
        );

        let realtek = classify_vid_pid(0x0BDA, 0x8771);
        assert_eq!(realtek.level, SupportLevel::Verified);
        assert_eq!(realtek.validation, ValidationBasis::UpstreamDriverPath);
        assert!(TakeoverPolicy::fail_closed().evaluate(&realtek).is_err());
        assert!(
            TakeoverPolicy { allow_untested: true, allow_experimental: false, force_unsupported: false }
                .evaluate(&realtek)
                .is_ok()
        );

        let qualcomm = classify_vid_pid(0x0CF3, 0xE300);
        assert_eq!(qualcomm.level, SupportLevel::Experimental);
        assert_eq!(qualcomm.validation, ValidationBasis::Experimental);
        assert!(TakeoverPolicy::fail_closed().evaluate(&qualcomm).is_err());
        assert!(
            TakeoverPolicy { allow_untested: false, allow_experimental: true, force_unsupported: false }
                .evaluate(&qualcomm)
                .is_ok()
        );

        let unknown = classify_vid_pid(0xFFFF, 0x1234);
        assert_eq!(unknown.level, SupportLevel::Unknown);
        assert!(TakeoverPolicy::fail_closed().evaluate(&unknown).is_err());
        assert!(
            TakeoverPolicy { allow_untested: true, allow_experimental: true, force_unsupported: false }
                .evaluate(&unknown)
                .is_err()
        );
        assert!(
            TakeoverPolicy { allow_untested: false, allow_experimental: false, force_unsupported: true }
                .evaluate(&unknown)
                .is_ok()
        );
    }

    #[test]
    fn adapter_pin_matching_and_round_trip() {
        let pin = AdapterPin {
            schema_version: 1,
            instance_id: r"USB\VID_8087&PID_0029\00000001".into(),
            vid_pid_prefix: r"USB\VID_8087&PID_0029\".into(),
            label: "Intel AX200".into(),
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
        assert!(pin.matches_instance(r"usb\vid_8087&pid_0029\other"));
        assert!(!pin.matches_instance(r"USB\VID_8087&PID_0032\00000001"));
        assert!(pin.has_strict_driver_pin());
        let json = serde_json::to_string_pretty(&pin).unwrap();
        let parsed: AdapterPin = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, pin);
    }

    #[test]
    #[allow(clippy::disallowed_methods)]
    fn explicit_workspace_disables_cwd_fallback_for_adapter_pin() {
        let base = std::env::temp_dir().join(format!("bluecaster-pin-boundary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let decoy_cwd = base.join("decoy_cwd");
        let decoy_nested = decoy_cwd.join("nested");
        let decoy_pin = decoy_cwd.join("config").join("adapter_pin.json");
        let explicit_ws = base.join("explicit_ws");
        std::fs::create_dir_all(decoy_cwd.join("config")).unwrap();
        std::fs::create_dir_all(&decoy_nested).unwrap();
        std::fs::create_dir_all(explicit_ws.join("config")).unwrap();
        std::fs::write(&decoy_pin, "{}").unwrap();

        // Without explicit workspace, CWD ancestor walk finds `decoy_pin`.
        assert_eq!(AdapterPin::discover_path_with(None, None, Some(&decoy_nested)), Some(decoy_pin.clone()));

        // With explicit `--workspace` where no `adapter_pin.json` exists, returns `None` (never walks CWD).
        assert_eq!(AdapterPin::discover_path_with(Some(&explicit_ws), None, Some(&decoy_nested)), None);

        // Once `adapter_pin.json` exists inside `explicit_ws`, it resolves strictly to that file.
        let ws_pin = explicit_ws.join("config").join("adapter_pin.json");
        std::fs::write(&ws_pin, "{}").unwrap();
        assert_eq!(AdapterPin::discover_path_with(Some(&explicit_ws), None, Some(&decoy_nested)), Some(ws_pin));

        let _ = std::fs::remove_dir_all(&base);
    }
}
