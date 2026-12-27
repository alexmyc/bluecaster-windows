//! Per-device Windows native Bluetooth audio/control profile guard (`BTHENUM`).
//!
//! When `BlueCaster Hi-Fi` restores the host Bluetooth adapter back to native
//! Windows Bluetooth (`BTHUSB`) after an explicit user `Disconnect` (`ManualRestore`),
//! Windows PnP restarts the disconnected device's `BTHENUM` profile drivers
//! (`BthA2dp` `0x110B`, `Microsoft_Bluetooth_AvrcpTransport` `0x110C`/`0x110E`,
//! and `BthHFEnum` / `BTAGService` `0x111E`). Within ~10–30 s of `BTHUSB` radio-on,
//! Windows can send a background outbound reconnection/AVRCP/HFP probe to the
//! just-disconnected headphone, briefly cutting out and auto-pausing active phone
//! playback on 1-device-mode earbuds.
//!
//! This module prevents those disruptive post-restore probes by setting/clearing
//! `CONFIGFLAG_DISABLED` strictly on the disconnected device's 4 `BTHENUM` audio /
//! AVRCP / HFP child devnodes while `WINUSB` is active (before `BTHUSB` loads), and
//! clearing it cleanly on future `Connect`, natural `device_off`, startup recovery,
//! or app exit.
//!
//! Safety invariants:
//! - NEVER touches `USB\*` host Bluetooth controller devnodes.
//! - NEVER touches `BTHLE\*` (BLE HID peripherals such as mice or keyboards).
//! - NEVER touches `BTHENUM\DEV_<MAC>` (Windows pairing record stays intact).
//! - NEVER touches sibling headphones or non-audio Bluetooth services.

use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS, DICS_DISABLE, DICS_ENABLE, DICS_FLAG_GLOBAL,
    DIF_PROPERTYCHANGE, DIGCF_ALLCLASSES, SP_CLASSINSTALL_HEADER, SP_DEVINFO_DATA, SP_PROPCHANGE_PARAMS,
    SPDRP_CONFIGFLAGS, SetupDiCallClassInstaller, SetupDiEnumDeviceInfo, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW,
    SetupDiSetDeviceRegistryPropertyW,
};
use windows::Win32::Foundation::ERROR_NO_MORE_ITEMS;
use windows::core::{HSTRING, PCWSTR};

use crate::elevation::is_elevated;
use crate::usb_adapters::DevInfoSet;

/// Windows SetupAPI `CONFIGFLAG_DISABLED` (`regstr.h`).
const CONFIGFLAG_DISABLED: u32 = 0x0000_0001;

/// Windows Classic Bluetooth audio & media-control profile UUIDs under `BTHENUM\`:
/// - `0000110B`: Audio Sink (`BthA2dp.sys`, Stereo)
/// - `0000110C`: AVRCP Target (`Microsoft_Bluetooth_AvrcpTransport`)
/// - `0000110E`: AVRCP Controller (`Microsoft_Bluetooth_AvrcpTransport`)
/// - `0000111E`: Hands-Free AG (`BthHFEnum.sys` / `BTAGService`)
const TARGET_PROFILE_UUIDS: [&str; 4] = [
    "{0000110B-0000-1000-8000-00805F9B34FB}",
    "{0000110C-0000-1000-8000-00805F9B34FB}",
    "{0000110E-0000-1000-8000-00805F9B34FB}",
    "{0000111E-0000-1000-8000-00805F9B34FB}",
];

/// Summary of a per-MAC `BTHENUM` audio profile guard update.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProfileGuardOutcome {
    /// Total matching `BTHENUM` audio/control devnodes found for the MAC.
    pub matched: usize,
    /// Devnodes whose disabled state was actually changed.
    pub changed: usize,
    /// Devnodes that were already in the requested state.
    pub already_in_state: usize,
    /// Devnodes that failed to update (best-effort; never aborts restore).
    pub failed: usize,
}

/// Normalizes a Bluetooth MAC address (`00:11:22:33:44:55`, `00-11-...`, or
/// `001122334455`) into 12 uppercase hexadecimal characters. Returns `None` if
/// the input is not a valid 48-bit MAC address.
pub fn normalize_mac_hex(mac: &str) -> Option<String> {
    let hex: String = mac
        .chars()
        .filter(|c| *c != ':' && *c != '-' && !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    (hex.len() == 12 && hex.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hex)
}

/// Pure classifier returning `true` ONLY when `instance_id` is one of the 4
/// Windows `BTHENUM` Classic audio/AVRCP/HFP profile devnodes (`110B`, `110C`,
/// `110E`, `111E`) belonging to `mac_hex` (12 uppercase hex chars).
///
/// Explicitly rejects `USB\*`, `BTHLE\*`, `BTHENUM\DEV_*`, non-audio UUIDs,
/// and other devices' MAC addresses.
pub fn is_target_bt_audio_profile_node(instance_id: &str, mac_hex: &str) -> bool {
    if mac_hex.len() != 12 || !mac_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return false;
    }
    let up = instance_id.to_ascii_uppercase();
    let Some(rest) = up.strip_prefix(r"BTHENUM\") else {
        return false;
    };
    let Some((service_part, instance_part)) = rest.split_once('\\') else {
        return false;
    };
    let is_audio_uuid = TARGET_PROFILE_UUIDS.iter().any(|uuid| service_part.starts_with(uuid));
    if !is_audio_uuid {
        return false;
    }
    let mac_up = mac_hex.to_ascii_uppercase();
    let needle_with_suffix = format!("&{mac_up}_");
    let needle_at_end = format!("&{mac_up}");
    instance_part.contains(&needle_with_suffix) || instance_part.ends_with(&needle_at_end)
}

/// Enables or disables Windows' native `BTHENUM` audio/AVRCP/HFP profile
/// devnodes (`110B`, `110C`, `110E`, `111E`) for the single target Bluetooth
/// MAC `mac`.
///
/// Requires administrator privileges (returns a zeroed outcome without error
/// when non-elevated). Never modifies `USB\VID_8087&PID_0029`, `BTHLE`, or
/// other paired devices.
pub fn set_device_audio_profiles_disabled(mac: &str, disabled: bool) -> ProfileGuardOutcome {
    let mut outcome = ProfileGuardOutcome::default();
    let Some(mac_hex) = normalize_mac_hex(mac) else {
        tracing::warn!("bt_profile_guard: invalid MAC {mac:?}");
        return outcome;
    };
    if !is_elevated() {
        tracing::debug!("bt_profile_guard: skipping {mac_hex} (not elevated)");
        return outcome;
    }

    let enumerator = HSTRING::from("BTHENUM");
    // SAFETY: valid enumerator string and flags (`DIGCF_ALLCLASSES` includes
    // non-present devnodes while AX200 is on WinUSB). Owned by `DevInfoSet`.
    let set = match unsafe { SetupDiGetClassDevsW(None, PCWSTR(enumerator.as_ptr()), None, DIGCF_ALLCLASSES) } {
        Ok(h) => DevInfoSet(h),
        Err(e) => {
            tracing::warn!("bt_profile_guard: SetupDiGetClassDevsW(BTHENUM) failed: {e}");
            return outcome;
        }
    };

    let mut idx = 0u32;
    loop {
        let mut data = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        // SAFETY: valid HDEVINFO and sized `SP_DEVINFO_DATA`.
        if let Err(e) = unsafe { SetupDiEnumDeviceInfo(set.0, idx, &mut data) } {
            if e.code() != ERROR_NO_MORE_ITEMS.to_hresult() {
                tracing::debug!("bt_profile_guard: SetupDiEnumDeviceInfo({idx}) ended: {e}");
            }
            break;
        }
        idx += 1;

        let Some(instance_id) = device_instance_id(&set, &data) else {
            continue;
        };
        if !is_target_bt_audio_profile_node(&instance_id, &mac_hex) {
            continue;
        }
        outcome.matched += 1;

        let current_flags = read_config_flags(&set, &data).unwrap_or(0);
        let currently_disabled = (current_flags & CONFIGFLAG_DISABLED) != 0;
        if currently_disabled == disabled {
            outcome.already_in_state += 1;
            continue;
        }

        let present = is_devnode_present(&instance_id);
        let updated = if present {
            apply_present_state_change(&set, &mut data, disabled)
        } else {
            let new_flags =
                if disabled { current_flags | CONFIGFLAG_DISABLED } else { current_flags & !CONFIGFLAG_DISABLED };
            write_config_flags(&set, &mut data, new_flags)
        };
        if updated {
            outcome.changed += 1;
        } else {
            outcome.failed += 1;
        }
    }

    tracing::info!(
        "bt_profile_guard: {} native BT audio/AVRCP/HFP profiles for {} (matched={}, changed={}, already={}, failed={})",
        if disabled { "quarantined" } else { "restored" },
        mac_hex,
        outcome.matched,
        outcome.changed,
        outcome.already_in_state,
        outcome.failed,
    );
    outcome
}

fn device_instance_id(set: &DevInfoSet, data: &SP_DEVINFO_DATA) -> Option<String> {
    let mut required = 0u32;
    // SAFETY: size query with `None` buffer.
    let _ = unsafe { SetupDiGetDeviceInstanceIdW(set.0, data, None, Some(&mut required)) };
    if required == 0 {
        return None;
    }
    let mut buf = vec![0u16; required as usize];
    // SAFETY: buffer matches `required` u16 elements.
    unsafe { SetupDiGetDeviceInstanceIdW(set.0, data, Some(&mut buf), None) }.ok()?;
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    Some(String::from_utf16_lossy(&buf[..end]))
}

fn is_devnode_present(instance_id: &str) -> bool {
    let mut devinst = 0u32;
    let id = HSTRING::from(instance_id);
    // SAFETY: valid NUL-terminated instance ID and out pointer.
    unsafe { CM_Locate_DevNodeW(&mut devinst, &id, CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS }
}

fn read_config_flags(set: &DevInfoSet, data: &SP_DEVINFO_DATA) -> Option<u32> {
    let mut bytes = [0u8; 4];
    let mut required = 0u32;
    // SAFETY: 4-byte aligned output slice for `REG_DWORD` `SPDRP_CONFIGFLAGS`.
    unsafe {
        SetupDiGetDeviceRegistryPropertyW(set.0, data, SPDRP_CONFIGFLAGS, None, Some(&mut bytes), Some(&mut required))
    }
    .ok()?;
    (required as usize == 4).then(|| u32::from_le_bytes(bytes))
}

fn write_config_flags(set: &DevInfoSet, data: &mut SP_DEVINFO_DATA, flags: u32) -> bool {
    let bytes = flags.to_le_bytes();
    // SAFETY: 4-byte `REG_DWORD` buffer for `SPDRP_CONFIGFLAGS`.
    match unsafe { SetupDiSetDeviceRegistryPropertyW(set.0, data, SPDRP_CONFIGFLAGS, Some(&bytes)) } {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!("bt_profile_guard: writing SPDRP_CONFIGFLAGS=0x{flags:x} failed: {e}");
            false
        }
    }
}

fn apply_present_state_change(set: &DevInfoSet, data: &mut SP_DEVINFO_DATA, disabled: bool) -> bool {
    let params = SP_PROPCHANGE_PARAMS {
        ClassInstallHeader: SP_CLASSINSTALL_HEADER {
            cbSize: size_of::<SP_CLASSINSTALL_HEADER>() as u32,
            InstallFunction: DIF_PROPERTYCHANGE,
        },
        StateChange: if disabled { DICS_DISABLE } else { DICS_ENABLE },
        Scope: DICS_FLAG_GLOBAL,
        HwProfile: 0,
    };
    // SAFETY: `SP_PROPCHANGE_PARAMS` starts with `SP_CLASSINSTALL_HEADER` sized properly.
    let set_params = unsafe {
        SetupDiSetClassInstallParamsW(
            set.0,
            Some(data),
            Some(&params.ClassInstallHeader),
            size_of::<SP_PROPCHANGE_PARAMS>() as u32,
        )
    };
    if let Err(e) = set_params {
        tracing::warn!("bt_profile_guard: SetupDiSetClassInstallParamsW failed: {e}");
        return false;
    }
    // SAFETY: `DIF_PROPERTYCHANGE` parameters set above for `data`.
    let applied = unsafe { SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set.0, Some(data)) };
    // SAFETY: `set.0` and `data` remain valid; passing `None`/`0` clears class install params.
    let _ = unsafe { SetupDiSetClassInstallParamsW(set.0, Some(data), None, 0) };
    match applied {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                "bt_profile_guard: DIF_PROPERTYCHANGE(disabled={disabled}) failed: {e}; falling back to ConfigFlags"
            );
            let cur = read_config_flags(set, data).unwrap_or(0);
            let next = if disabled { cur | CONFIGFLAG_DISABLED } else { cur & !CONFIGFLAG_DISABLED };
            write_config_flags(set, data, next)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_mac_accepts_common_formats() {
        assert_eq!(normalize_mac_hex("00:11:22:33:44:02").as_deref(), Some("001122334402"));
        assert_eq!(normalize_mac_hex("00-11-22-33-44-02").as_deref(), Some("001122334402"));
        assert_eq!(normalize_mac_hex(" 001122334402 ").as_deref(), Some("001122334402"));
        assert_eq!(normalize_mac_hex("not-a-mac"), None);
        assert_eq!(normalize_mac_hex("00:11:22:33:44"), None);
    }

    #[test]
    fn classifier_matches_only_target_mac_audio_control_profiles() {
        let dev = "001122334402";
        // All 4 audio/control profile devnodes must match
        assert!(is_target_bt_audio_profile_node(
            r"BTHENUM\{0000110B-0000-1000-8000-00805F9B34FB}_VID&00010094_PID&0004\8&11223344&0&001122334402_C00000000",
            dev,
        ));
        assert!(is_target_bt_audio_profile_node(
            r"BTHENUM\{0000110C-0000-1000-8000-00805F9B34FB}_VID&00010094_PID&0004\8&11223344&0&001122334402_C00000000",
            dev,
        ));
        assert!(is_target_bt_audio_profile_node(
            r"BTHENUM\{0000110E-0000-1000-8000-00805F9B34FB}_VID&00010094_PID&0004\8&11223344&0&001122334402_C00000000",
            dev,
        ));
        assert!(is_target_bt_audio_profile_node(
            r"BTHENUM\{0000111E-0000-1000-8000-00805F9B34FB}_VID&00010094_PID&0004\8&11223344&0&001122334402_C00000000",
            dev,
        ));
        // LOCALMFG format matches its own MAC only
        assert!(is_target_bt_audio_profile_node(
            r"BTHENUM\{0000110B-0000-1000-8000-00805F9B34FB}_LOCALMFG&0002\8&11223344&0&001122334403_C00000000",
            "001122334403",
        ));

        // Sibling headphone MAC must NEVER match
        assert!(!is_target_bt_audio_profile_node(
            r"BTHENUM\{0000110B-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&0D58\8&11223344&0&001122334401_C00000000",
            dev,
        ));
        // Pairing node DEV_<MAC> must NEVER match (preserve pairing)
        assert!(!is_target_bt_audio_profile_node(
            r"BTHENUM\DEV_001122334402\8&11223344&0&BLUETOOTHDEVICE_001122334402",
            dev,
        ));
        // Non-audio vendor UUIDs must NEVER match
        assert!(!is_target_bt_audio_profile_node(
            r"BTHENUM\{0000FF01-0000-1000-8000-00805F9B34FF}_VID&00010094_PID&0004\8&11223344&0&001122334402_C00000000",
            dev,
        ));
        // USB Bluetooth adapter & BLE HID mouse must NEVER match
        assert!(!is_target_bt_audio_profile_node(r"USB\VID_8087&PID_0029\00000001", dev));
        assert!(!is_target_bt_audio_profile_node(r"BTHLE\DEV_001122334404\8&1234&0&001122334404", dev));
    }
}
