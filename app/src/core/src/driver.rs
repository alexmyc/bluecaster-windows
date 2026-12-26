//! WinUSB assignment and restore through the elevated helper
//! bluecaster-driver.exe (the core itself never runs as administrator).
//!
//! The helper writes its JSON result to a file we name (an elevated process
//! started with ShellExecuteEx gives no stdout). The "previous driver"
//! record of an assignment is kept in the settings folder's
//! `adapters\driver\`, per adapter, for the restore (and the uninstaller).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ipc::{ErrorInfo, Msg};
use serde_json::Value;
use session_host::elevation::ElevatedError;
use win_sys::bt_radios::WindowsRadio;

use crate::state::CoreState;

fn err(code: &str, key: &str) -> ErrorInfo {
    ErrorInfo { code: code.into(), message: Msg::new(key) }
}

/// File of the assignment record of an adapter
fn record_path(state: &CoreState, instance_id: &str) -> PathBuf {
    bluecaster_core::paths::driver_record_file(&state.config_dir(), instance_id)
}

/// Path of the durable 4-state transactional WAL driver journal.
///
/// In production, uses the ACL-hardened `%ProgramData%\BlueCaster\` directory
/// shared with the `NT AUTHORITY\SYSTEM` boot recovery task (falling back to
/// `config_dir` only if `ProgramData` is unset or during unit tests).
pub(crate) fn journal_path(config_dir: &Path) -> PathBuf {
    if cfg!(test) {
        return win_sys::driver_journal::DriverJournal::path_in_data_dir(config_dir);
    }
    win_sys::driver_journal::DriverJournal::system_journal_path()
        .unwrap_or_else(|| win_sys::driver_journal::DriverJournal::path_in_data_dir(config_dir))
}

pub(crate) fn run(config: &Path, args: &[&str]) -> Result<(u32, Value), ErrorInfo> {
    run_with(config, args, |e| match e {
        ElevatedError::Cancelled => err("adapter.uac_cancelled", "error.uac_cancelled"),
        _ => {
            tracing::error!("driver helper: {e}");
            err("adapter.driver_failed", "error.driver_failed")
        }
    })
}

/// `run` with the caller's errors for a failed start (UAC cancelled, ...).
///
/// **Medium-Integrity Privilege Separation (`v2.0.2`):** When `bluecaster-core`
/// runs unprivileged (`!win_sys::elevation::is_elevated()`), the PnP-only verbs
/// (`assign`, `restore` without `--keys-pipe`, `restore-dirty`) are routed over
/// the SDDL-hardened `BlueCasterDriverBroker` named pipe using server-derived
/// `%ProgramData%` paths (zero client paths, zero `BTHPORT\Parameters\Keys`
/// reading or writing over the broker). Key export, reading, and write-back
/// (`export-windows-keys`, `windows-keys`, `write-windows-keys`, or `restore
/// --keys-pipe`) ALWAYS use an explicit UAC (`runas`) elevation prompt
/// (`run_uac_only_with`).
pub(crate) fn run_with(
    config: &Path,
    args: &[&str],
    start_failed: impl FnOnce(ElevatedError) -> ErrorInfo,
) -> Result<(u32, Value), ErrorInfo> {
    if !win_sys::elevation::is_elevated()
        && let Some((code, json)) = try_run_via_broker(args)
    {
        let shown = without_keys(&json);
        tracing::info!("driver broker {} -> exit {code}: {shown:?}", shown_args(args));
        return Ok((code, json));
    }
    run_uac_only_with(config, args, start_failed)
}

/// Executes `bluecaster-driver.exe` strictly via explicit UAC (`runas`)
/// elevation, NEVER delegating through `BlueCasterDriverBroker`. Used for
/// one-time Windows key export (`export-windows-keys`) / reading (`windows-keys`).
fn run_uac_only_with(
    config: &Path,
    args: &[&str],
    start_failed: impl FnOnce(ElevatedError) -> ErrorInfo,
) -> Result<(u32, Value), ErrorInfo> {
    let mut all: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    // The elevated run's log next to the core's (the helper appends to it,
    // in a folder that must exist)
    let log = bluecaster_core::paths::driver_log_file(config, &bluecaster_core::paths::today());
    if let Some(dir) = log.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    all.extend(["--log".to_string(), log.to_string_lossy().into_owned()]);
    if crate::logging::verbose_now().is_some() {
        all.push("--verbose".into());
    }
    let run = session_host::elevation::driver_helper(&all).map_err(start_failed)?;
    let (code, json) = (run.code, run.result);
    // windows-keys and restore give link keys back: not for the log
    let shown = json.as_ref().map(without_keys);
    tracing::info!("driver helper {} -> exit {code}: {shown:?}", shown_args(args));
    Ok((code, json.unwrap_or(Value::Null)))
}

/// Imports and seals Windows Bluetooth pairing keys into user-scoped DPAPI
/// (`BCDPAPI1`) strictly via a one-time explicit UAC-elevated (`runas`)
/// invocation of `bluecaster-driver.exe export-windows-keys`. Never contacts
/// the `LocalSystem` broker.
#[allow(dead_code)]
pub fn export_windows_keys(config: &Path, radio: &str, data_dir: &Path) -> Result<(u32, Value), ErrorInfo> {
    let radio_str = bt_host::parse_addr(radio)
        .map(|a| bt_host::addr_str(&a))
        .ok_or_else(|| err("device.invalid_address", "error.invalid_address_format"))?;
    let data_dir_str = data_dir.to_string_lossy().into_owned();
    run_uac_only_with(config, &["export-windows-keys", &radio_str, "--data-dir", &data_dir_str], |e| match e {
        ElevatedError::Cancelled => err("adapter.uac_cancelled", "error.uac_cancelled"),
        _ => {
            tracing::error!("driver helper export-windows-keys: {e}");
            err("adapter.driver_failed", "error.driver_failed")
        }
    })
}

/// Reads Windows Bluetooth pairing keys strictly via an explicit UAC-elevated
/// (`runas`) invocation of `bluecaster-driver.exe windows-keys`. Never contacts
/// the `LocalSystem` broker.
pub fn read_windows_keys(config: &Path, radio: &str) -> Result<(u32, Value), ErrorInfo> {
    let radio_str = bt_host::parse_addr(radio)
        .map(|a| bt_host::addr_str(&a))
        .ok_or_else(|| err("device.invalid_address", "error.invalid_address_format"))?;
    run_uac_only_with(config, &["windows-keys", &radio_str], |e| match e {
        ElevatedError::Cancelled => err("adapter.uac_cancelled", "error.uac_cancelled"),
        _ => {
            tracing::error!("driver helper windows-keys: {e}");
            err("adapter.driver_failed", "error.driver_failed")
        }
    })
}

/// Translates privileged PnP `bluecaster-driver` CLI invocations into the
/// hardened 5-verb [`win_sys::driver_broker::BrokerRequest`] schema.
///
/// Client-supplied `--journal`, `--pin`, and `--previous` arguments are
/// intentionally dropped because the broker derives `%ProgramData%\BlueCaster\`
/// paths exclusively server-side. `windows-keys`, `export-windows-keys`,
/// `write-windows-keys`, and `restore --keys-pipe` always return `None`
/// (explicit UAC only, never brokered).
fn broker_request_from_args(args: &[&str]) -> Option<win_sys::driver_broker::BrokerRequest> {
    use win_sys::driver_broker::BrokerRequest;
    let (&cmd, rest) = args.split_first()?;
    match cmd {
        "assign" => {
            let mut instance_id = None;
            let mut allow_untested = false;
            let mut allow_experimental = false;
            let mut force_unsupported = false;
            let mut skip_recovery_check = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--journal" | "--pin" => {
                        // Broker derives %ProgramData%\BlueCaster\ paths server-side.
                        i += 2;
                    }
                    "--allow-untested" => {
                        allow_untested = true;
                        i += 1;
                    }
                    "--allow-experimental" => {
                        allow_experimental = true;
                        i += 1;
                    }
                    "--force-unsupported" => {
                        force_unsupported = true;
                        i += 1;
                    }
                    "--skip-recovery-check" => {
                        skip_recovery_check = true;
                        i += 1;
                    }
                    s if s.starts_with("--") => return None,
                    s => {
                        instance_id = Some(s.to_string());
                        i += 1;
                    }
                }
            }
            Some(BrokerRequest::AssignWinUsb {
                instance_id: instance_id?,
                allow_untested,
                allow_experimental,
                force_unsupported,
                skip_recovery_check,
            })
        }
        "restore" => {
            let mut instance_id = None;
            let mut remove_packages = Vec::new();
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--previous" | "--journal" | "--pin" => {
                        // Broker derives previous state & %ProgramData%\BlueCaster\ paths server-side.
                        i += 2;
                    }
                    "--keys-pipe" => {
                        // LocalSystem broker never accepts or writes pairing key material.
                        return None;
                    }
                    "--remove-package" => {
                        if let Some(pkg) = rest.get(i + 1) {
                            remove_packages.push((*pkg).to_string());
                        }
                        i += 2;
                    }
                    s if s.starts_with("--") => return None,
                    s => {
                        instance_id = Some(s.to_string());
                        i += 1;
                    }
                }
            }
            Some(BrokerRequest::RestoreNative { instance_id: instance_id?, remove_packages })
        }
        "restore-dirty" => {
            let mut dry_run = false;
            let mut i = 0;
            while i < rest.len() {
                match rest[i] {
                    "--journal" => {
                        i += 2;
                    }
                    "--dry-run" => {
                        dry_run = true;
                        i += 1;
                    }
                    _ => return None,
                }
            }
            Some(BrokerRequest::RecoverDirtyJournal { dry_run })
        }
        _ => None,
    }
}

fn broker_response_to_core_json(resp: &win_sys::driver_broker::BrokerResponse) -> Value {
    use win_sys::driver_broker::BrokerResult;
    let mut obj = match &resp.result {
        BrokerResult::Assign { ok, already_winusb, class_changed, reboot_required, timed_out, state_kind } => {
            let mut v = serde_json::json!({
                "ok": ok,
                "command": "assign",
                "already_winusb": already_winusb,
                "class_changed": class_changed,
                "reboot_required": reboot_required,
                "timed_out": timed_out,
            });
            if let Some(kind) = state_kind {
                v["state"] = serde_json::json!({ "kind": kind });
            }
            v
        }
        BrokerResult::Restore { ok, already_restored, reboot_required, matches_previous, state_kind } => {
            let mut v = serde_json::json!({
                "ok": ok,
                "command": "restore",
                "already_restored": already_restored,
                "reboot_required": reboot_required,
                "matches_previous": matches_previous,
            });
            if let Some(kind) = state_kind {
                v["state"] = serde_json::json!({ "kind": kind });
            }
            v
        }
        BrokerResult::RestoreDirty {
            ok,
            dirty,
            dry_run,
            recovered,
            journal_state,
            already_restored,
            reboot_required,
            matches_previous,
            state_kind,
        } => {
            let mut v = serde_json::json!({
                "ok": ok,
                "command": "restore-dirty",
                "dirty": dirty,
                "dry_run": dry_run,
                "recovered": recovered,
                "journal_state": journal_state,
                "already_restored": already_restored,
                "reboot_required": reboot_required,
                "matches_previous": matches_previous,
            });
            if let Some(kind) = state_kind {
                v["state"] = serde_json::json!({ "kind": kind });
            }
            v
        }
        BrokerResult::GuardBtAudioProfiles { ok, disabled, profiles_changed } => {
            serde_json::json!({
                "ok": ok,
                "command": "guard-bt-audio-profiles",
                "disabled": disabled,
                "profiles_changed": profiles_changed,
            })
        }
        BrokerResult::VirtualAudio { ok, action } => {
            serde_json::json!({
                "ok": ok,
                "command": "manage-virtual-audio-endpoint",
                "action": action,
            })
        }
        BrokerResult::Error { ok, failed_command, error } => {
            let mut err_obj = serde_json::json!({
                "kind": error.kind,
                "message": error.message,
            });
            if let Some(r) = &error.rollback {
                err_obj["rollback"] = serde_json::json!(r);
            }
            if let Some(s) = &error.step {
                err_obj["step"] = serde_json::json!(s);
            }
            if let Some(w) = error.win32 {
                err_obj["win32"] = serde_json::json!(w);
            }
            if let Some(p) = &error.package {
                err_obj["package"] = serde_json::json!(p);
            }
            if let Some(r) = &error.reason {
                err_obj["reason"] = serde_json::json!(r);
            }
            let mut v = serde_json::json!({ "ok": ok, "error": err_obj });
            if let Some(cmd) = failed_command {
                v["command"] = serde_json::json!(cmd);
            }
            v
        }
    };
    obj["exit_code"] = serde_json::json!(resp.exit_code);
    obj
}

/// Attempts to satisfy a privileged PnP verb via the local `LocalSystem`
/// `BlueCasterDriverBroker` named pipe (Medium-Integrity client path).
/// Returns `None` if the verb is outside the broker allowlist or the broker
/// service is not installed/running (allowing transparent fallback).
fn try_run_via_broker(args: &[&str]) -> Option<(u32, Value)> {
    use win_sys::driver_broker::BrokerClient;
    let req = broker_request_from_args(args)?;
    match BrokerClient::call_service(&req) {
        Ok(resp) => Some((u32::from(resp.exit_code), broker_response_to_core_json(&resp))),
        Err(e) => {
            tracing::debug!("driver broker unavailable ({e}); falling back to elevated helper");
            None
        }
    }
}

/// A helper's command line as the log may show it: the command and the
/// option names, no address, instance ID or path
fn shown_args(args: &[&str]) -> String {
    args.iter()
        .enumerate()
        .filter(|(i, a)| *i == 0 || a.starts_with("--"))
        .map(|(_, a)| *a)
        .collect::<Vec<_>>()
        .join(" ")
}

/// A helper's result as the log may show it: lists of keys by their number
fn without_keys(result: &Value) -> Value {
    let mut shown = result.clone();
    for field in
        ["keys", "le_keys", "replaced_keys", "replaced_le_keys", "keys_written", "keys_same", "le_written", "le_same"]
    {
        if let Some(list) = result.get(field).and_then(Value::as_array) {
            shown[field] = Value::from(list.len());
        }
    }
    // The adapter's instance ID ends in its USB serial number, often its
    // Bluetooth address
    for pointer in ["/instance_id", "/state/instance_id"] {
        if let Some(id) = shown.pointer_mut(pointer).filter(|id| id.is_string()) {
            *id = Value::from("<adapter>");
        }
    }
    shown
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// BlueCaster's LE bonds as Windows keeps LE keys (`windows-keys`'
/// format): LTK and IRK least significant octet first, ERand as a number
fn le_keys_for_windows(bonds: &[bt_host::le_bond_file::StoredLeBond]) -> Vec<Value> {
    bonds
        .iter()
        .map(|b| {
            let wire = |key: [u8; 16]| {
                let mut key = key;
                key.reverse();
                hex(&key)
            };
            serde_json::json!({
                "address": bt_host::addr_str(&b.addr),
                "address_type": b.addr_type,
                "ltk": wire(b.ltk),
                "key_length": b.key_size,
                "ediv": b.ediv,
                "erand": format!("{:016x}", u64::from_be_bytes(b.rand)),
                "irk": (b.irk != [0; 16]).then(|| wire(b.irk)),
            })
        })
        .collect()
}

/// Developer > Debug: the restore hands Windows the LE keys too (issue #86)
fn le_keys_to_windows(state: &CoreState) -> bool {
    let s = state.service.settings();
    s.debug_mode && s.dev_debug.le_keys_to_windows
}

/// BlueCaster's LE bonds for the adapter with the address `radio`, from
/// that adapter's bond file (a device has other keys for another adapter);
/// None when it cannot be read
fn stored_le_bonds(config: &Path, radio: &str) -> Option<Vec<bt_host::le_bond_file::StoredLeBond>> {
    let shared = bluecaster_core::paths::le_bonds_file(config);
    match bt_host::le_bond_file::read_for_adapter(&shared, bt_host::parse_addr(radio).as_ref()) {
        Ok(bonds) => Some(bonds),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(Vec::new()),
        Err(e) => {
            tracing::warn!("LE bonds not readable: {}", e.kind());
            None
        }
    }
}

/// For `restore --keys-pipe`: builds the adapter's address and link/LE keys
/// strictly in memory (NEVER writes plaintext key JSON to disk). The caller
/// streams the bytes over a one-shot protected named pipe (`OneShotSender`)
/// that scrubs its buffer immediately on completion/drop.
fn keys_payload_for_windows(state: &CoreState, instance_id: &str) -> Option<Vec<u8>> {
    let (_, s) = state.snapshot();
    let radio = s.adapter.adapters.iter().find(|a| a.instance_id == instance_id)?.address.clone()?;
    let config = state.config_dir();
    // That adapter's own keys (bt_host::link_keys)
    let entries = bt_host::link_keys::entries_for_adapter(
        &bluecaster_core::paths::link_keys_file(&config),
        bt_host::parse_addr(&radio).as_ref(),
    );
    let keys: Vec<Value> = entries
        .iter()
        .map(|e| serde_json::json!({ "address": bt_host::addr_str(&e.addr), "key": hex(&e.key) }))
        .collect();
    let le = if le_keys_to_windows(state) {
        let bonds = stored_le_bonds(&config, &radio).unwrap_or_default();
        tracing::info!("driver: developer mode hands Windows {} LE bond(s) as well", bonds.len());
        le_keys_for_windows(&bonds)
    } else {
        Vec::new()
    };
    if keys.is_empty() && le.is_empty() {
        return None;
    }
    serde_json::to_vec(&serde_json::json!({ "radio": radio, "keys": keys, "le_keys": le })).ok()
}

/// Windows' keys that BlueCaster's replaced, added to the backup in the
/// pairing folder (per device and kind the one replaced last), encrypted
/// for the Windows user: Windows kept them readable by SYSTEM only. The
/// log gets numbers only; the LE line only when LE keys were asked for.
fn keep_replaced_keys(config: &Path, instance_id: &str, result: &Value, le_asked: bool) {
    if let Some(e) = result.get("keys_error").and_then(Value::as_str) {
        tracing::warn!("driver: keys not written to Windows: {e}");
    }
    let count = |field: &str| result.get(field).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let number = |field: &str| result.get(field).and_then(Value::as_u64).unwrap_or(0);
    if result.get("keys_written").is_some() {
        tracing::info!(
            "driver: link keys to Windows: {} written ({} read back as written), {} the same already",
            count("keys_written"),
            number("keys_verified"),
            count("keys_same")
        );
    }
    if le_asked && result.get("le_written").is_some() {
        tracing::info!(
            "driver: LE keys to Windows: {} written ({} read back as written), {} the same already",
            count("le_written"),
            number("le_verified"),
            count("le_same")
        );
    }
    let entries: Vec<(&str, &Value)> = [("link", "replaced_keys"), ("le", "replaced_le_keys")]
        .into_iter()
        .flat_map(|(kind, field)| {
            result.get(field).and_then(Value::as_array).into_iter().flatten().map(move |k| (kind, k))
        })
        .collect();
    if entries.is_empty() {
        return;
    }
    let path = bluecaster_core::paths::replaced_windows_keys_file(config);
    let mut backup: Vec<Value> =
        win_sys::dpapi::read_secret(&path).ok().and_then(|t| serde_json::from_slice(&t).ok()).unwrap_or_default();
    let date = bluecaster_core::paths::today();
    let kind_of = |b: &Value| b.get("kind").and_then(Value::as_str).unwrap_or("link").to_string();
    for (kind, k) in entries {
        let address = k.get("address").and_then(Value::as_str).unwrap_or_default();
        backup.retain(|b| !(b.get("address").and_then(Value::as_str) == Some(address) && kind_of(b) == kind));
        let mut entry = k.clone();
        entry["kind"] = Value::String(kind.to_string());
        entry["adapter"] = Value::String(instance_id.to_string());
        entry["date"] = Value::String(date.clone());
        backup.push(entry);
    }
    if let Err(e) = win_sys::dpapi::write_secret(&path, &serde_json::to_vec_pretty(&backup).unwrap_or_default()) {
        tracing::warn!("Windows' replaced keys could not be kept ({})", e.kind());
    }
}

/// What a repair of an adapter left for the user (in this run of the core;
/// a restart of Windows starts anew)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairMemo {
    /// The helper's repair steps ran and the adapter still does not work:
    /// no repair is offered again, the user must replug it
    Failed,
    /// WinUSB is installed, but the helper's steps did not bring it into
    /// effect: the user must replug the adapter (or restart Windows)
    Replug,
    /// Installing WinUSB never finished: Windows must restart
    Reboot,
}

static REPAIR_MEMO: Mutex<BTreeMap<String, RepairMemo>> = Mutex::new(BTreeMap::new());

/// What a repair left for the adapter, if anything
pub fn repair_memo(instance_id: &str) -> Option<RepairMemo> {
    REPAIR_MEMO.lock().unwrap_or_else(|e| e.into_inner()).get(&instance_id.to_ascii_uppercase()).copied()
}

fn set_repair_memo(instance_id: &str, memo: Option<RepairMemo>) {
    let mut map = REPAIR_MEMO.lock().unwrap_or_else(|e| e.into_inner());
    let key = instance_id.to_ascii_uppercase();
    match memo {
        Some(m) => map.insert(key, m),
        None => map.remove(&key),
    };
}

/// The adapter works (or is gone): what a repair left is over
pub fn forget_repair(instance_id: &str) {
    set_repair_memo(instance_id, None);
}

/// Adapters a restore left on WinUSB because of a driver package another
/// tool generated for them (in this run of the core): their health line
/// offers to remove it (adapter_health::Facts::generated_left)
static RESTORE_LEFT: Mutex<std::collections::BTreeSet<String>> = Mutex::new(std::collections::BTreeSet::new());

pub fn restore_left(instance_id: &str) -> bool {
    RESTORE_LEFT.lock().unwrap_or_else(|e| e.into_inner()).contains(&instance_id.to_ascii_uppercase())
}

pub fn set_restore_left(instance_id: &str, left: bool) {
    let mut set = RESTORE_LEFT.lock().unwrap_or_else(|e| e.into_inner());
    if left {
        set.insert(instance_id.to_ascii_uppercase());
    } else {
        set.remove(&instance_id.to_ascii_uppercase());
    }
}

/// An INF name %SystemRoot%\INF has (a name only, never a path)
fn inf_installed(name: &str) -> bool {
    if name.is_empty() || name.contains(['\\', '/', ':']) {
        return false;
    }
    std::env::var_os("SystemRoot").is_some_and(|w| PathBuf::from(w).join("INF").join(name).is_file())
}

/// The adapter's assignment record as the restore prediction needs it
fn record_facts(config: &Path, instance_id: &str) -> Option<bluecaster_core::driver_packages::RecordFacts> {
    let path = bluecaster_core::paths::driver_record_file(config, instance_id);
    let text = std::fs::read_to_string(path).ok()?;
    let json: Value = serde_json::from_str(text.trim_start_matches('\u{FEFF}')).ok()?;
    bluecaster_core::driver_packages::RecordFacts::from_json(&json, inf_installed)
}

/// AdapterInfo::driver_packages of a listed device: None until the driver
/// packages are read (bt_host::driver_package::this_pc_if_ready, which
/// never waits)
pub fn driver_packages(config: &Path, d: &win_sys::usb_adapters::UsbDevice) -> Option<ipc::AdapterDriverPackages> {
    let index = bt_host::driver_package::this_pc_if_ready()?;
    let on_winusb = d.driver_kind == win_sys::driver::DriverKind::WinUsb;
    let record = on_winusb.then(|| record_facts(config, &d.instance_id)).flatten();
    // Who runs on the generated packages: one pass over the present
    // devices, and only when there are such packages
    let names: Vec<String> = index.generated(d.vid, d.pid).into_iter().map(|g| g.published).collect();
    let users = win_sys::driver::inf_users_of(&names, &d.instance_id);
    Some(bluecaster_core::driver_packages::driver_packages(
        &index,
        d.vid,
        d.pid,
        &d.driver,
        on_winusb,
        record.as_ref(),
        |name| users.iter().find(|(n, _)| n == name).map(|(_, u)| u.clone()).unwrap_or_default(),
    ))
}

/// The generated packages of `vid`:`pid` still installed, read anew after a
/// change to the driver store (waits a moment for the read)
fn generated_left(vid: u16, pid: u16) -> Vec<String> {
    bt_host::driver_package::recheck_soon();
    let _ = bt_host::driver_package::this_pc_if_ready();
    bt_host::driver_package::this_pc_within(std::time::Duration::from_secs(10))
        .map(|index| index.generated(vid, pid).into_iter().map(|g| g.published).collect())
        .unwrap_or_default()
}

/// A failed driver change's message, naming a third-party filter driver on
/// the adapter or its class where the message alone is generic; the log
/// gets the filters either way
fn with_filters(e: ErrorInfo, adapter: Option<&ipc::AdapterInfo>) -> ErrorInfo {
    let Some(p) = adapter.and_then(|a| a.driver_packages.as_ref()) else { return e };
    let third: Vec<&str> =
        p.filters.iter().filter(|f| f.kind == ipc::FilterKind::ThirdParty).map(|f| f.service.as_str()).collect();
    if !third.is_empty() {
        tracing::warn!("driver: third-party filter drivers on the adapter or its class: {}", third.join(", "));
    }
    match bluecaster_core::driver_packages::filter_problem(&e.message.key, &p.filters) {
        Some(message) => ErrorInfo { message, ..e },
        None => e,
    }
}

/// The listed adapter with this instance ID
fn listed(state: &CoreState, instance_id: &str) -> Option<ipc::AdapterInfo> {
    state.snapshot().1.adapter.adapters.into_iter().find(|a| a.instance_id == instance_id)
}

/// "--remove-package" for each of the confirmed packages
fn package_args(packages: &[String]) -> Vec<String> {
    packages.iter().flat_map(|p| ["--remove-package".to_string(), p.clone()]).collect()
}

/// "0xE0000248" for a SetupAPI or HRESULT code, "5" for a Win32 error
fn error_number(code: u64) -> String {
    if code > 0xFFFF { format!("0x{code:08X}") } else { code.to_string() }
}

/// SetupAPI's ERROR_DEVICE_INSTALLATION_NOT_ALLOWED, as GetLastError and as
/// an HRESULT: a Group Policy forbids installing drivers for the device
const INSTALL_NOT_ALLOWED: [u64; 2] = [0xE000_0248, 0x800F_0248];

/// The message for a failed assignment (also of a move), from the helper's
/// exit code and result: what went wrong and whether the adapter is back
/// on its driver. Zadig's package is advised only where Windows' own
/// winusb.inf cannot be used (docs/setup.md#zadig).
fn assign_error(code: u32, result: &Value) -> ErrorInfo {
    let error = result.get("error").cloned().unwrap_or(Value::Null);
    let text = |k: &str| error.get(k).and_then(Value::as_str).map(str::to_owned);
    let rolled_back_failed = text("rollback").as_deref() == Some("failed");
    let fail = |key: &str| err("adapter.driver_failed", key);
    match code {
        // Unplugged, or not a USB device any more
        4 => err("adapter.device_gone", "error.adapter_gone"),
        // Installed, but Windows chose another driver over WinUSB: a
        // package matching the adapter's hardware ID (Zadig's) outranks it
        5 => fail("error.driver_assign_unverified"),
        1 if rolled_back_failed => fail("error.driver_rollback_failed"),
        1 => match text("kind").as_deref() {
            Some("winusb_inf_missing") => fail("error.driver_winusb_missing"),
            Some("winusb_model_not_found") => fail("error.driver_no_winusb_model"),
            Some("win32") => match error.get("win32").and_then(Value::as_u64) {
                Some(c) if INSTALL_NOT_ALLOWED.contains(&c) => fail("error.driver_policy_blocked"),
                c => ErrorInfo {
                    code: "adapter.driver_failed".into(),
                    message: Msg {
                        key: "error.driver_assign_refused".into(),
                        args: vec![c.map(error_number).unwrap_or_else(|| "?".into())],
                    },
                },
            },
            _ => fail("error.driver_failed"),
        },
        _ => fail("error.driver_failed"),
    }
}

/// Keeps an assignment's result as the adapter's record (for the restore
/// and the uninstaller), and the adapter list after it
fn assigned(state: &Arc<CoreState>, instance_id: &str, result: &Value) -> Result<Value, ErrorInfo> {
    let path = record_path(state, instance_id);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = win_sys::fs::write_atomic(&path, &serde_json::to_vec_pretty(result).unwrap_or_default()) {
        tracing::warn!("cannot keep the driver record ({})", e.kind());
    }
    let reboot = result.get("reboot_required").and_then(Value::as_bool) == Some(true);
    let timed_out = result.get("timed_out").and_then(Value::as_bool) == Some(true);
    // The helper already restarted the device, had Windows retry and reset
    // its port: what is left is the user's (a replug, or a restart of
    // Windows when the install never finished)
    set_repair_memo(
        instance_id,
        match (reboot, timed_out) {
            (false, _) => None,
            (true, false) => Some(RepairMemo::Replug),
            (true, true) => Some(RepairMemo::Reboot),
        },
    );
    let mut adapters = state.refresh_adapters();
    state.driver_changed();
    // Even after the helper restarted the device, Windows may load WinUSB
    // only after a replug or a restart (issue #81: until then opening the
    // adapter fails with "failed to initialize WinUSB (error 50)")
    if reboot {
        tracing::warn!(
            "driver: WinUSB takes effect after the adapter is replugged or Windows restarts (install timed out: {timed_out})"
        );
        for a in adapters.iter_mut().filter(|a| a.instance_id == instance_id) {
            a.restart_needed = true;
        }
    }
    Ok(serde_json::to_value(adapters).unwrap_or(Value::Null))
}

/// adapter.repair: what AdapterInfo::health offers for a listed adapter,
/// through the helper (one administrator prompt)
pub fn repair(
    state: &Arc<CoreState>,
    instance_id: &str,
    action: ipc::RepairAction,
    remove_packages: &[String],
) -> Result<Value, ErrorInfo> {
    let Some(adapter) = listed(state, instance_id) else {
        return Err(err("adapter.device_gone", "error.adapter_gone"));
    };
    // Only what the user confirmed and the adapter's list still offers
    let packages = bluecaster_core::driver_packages::confirmed(remove_packages, adapter.driver_packages.as_ref());
    if packages.len() != remove_packages.len() {
        tracing::info!(
            "driver: {} of {} driver package(s) to remove are not offered for the adapter (any more)",
            remove_packages.len() - packages.len(),
            remove_packages.len()
        );
    }
    tracing::info!(
        "driver: repair {action:?} of {:04X}:{:04X} ({:?}, problem {:?})",
        adapter.vid,
        adapter.pid,
        adapter.health.as_ref().map(|h| h.issue),
        adapter.problem_code
    );
    state.service.release_adapter();
    let config = state.config_dir();
    match action {
        ipc::RepairAction::MoveDriver => {
            let function = win_sys::usb_adapters::enumerate(false)
                .ok()
                .and_then(|list| list.into_iter().find(|d| d.instance_id == instance_id))
                .and_then(|d| d.winusb_function().map(|f| f.instance_id.clone()));
            let Some(function) = function else {
                // Moved meanwhile (or by hand): the list tells the rest
                state.refresh_adapters();
                return Ok(serde_json::to_value(state.snapshot().1.adapter.adapters).unwrap_or(Value::Null));
            };
            let mut args: Vec<String> =
                vec!["move".into(), instance_id.to_string(), "--function".into(), function.clone()];
            args.extend(package_args(&packages));
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (code, result) = run(&config, &args)?;
            if !packages.is_empty() {
                bt_host::driver_package::recheck_soon();
            }
            tracing::info!(
                "driver: move: exit {code}, function back on Windows' driver {:?}",
                result.get("function_restored").and_then(|v| v.as_bool())
            );
            match result.get("assign").filter(|a| a.is_object()) {
                Some(assign) if code == 0 => assigned(state, instance_id, assign),
                _ => {
                    state.refresh_adapters();
                    if let Some((name, reason)) = bluecaster_core::driver_packages::refusal_of(&result) {
                        let r = bluecaster_core::driver_packages::RestoreResult {
                            refused: Some((name, reason)),
                            ..Default::default()
                        };
                        if let Some(p) = bluecaster_core::driver_packages::restore_problem(None, &r) {
                            return Err(ErrorInfo { code: p.code.into(), message: p.message });
                        }
                    }
                    Err(with_filters(assign_error(code, &result), Some(&adapter)))
                }
            }
        }
        ipc::RepairAction::RemovePackages => remove_packages_now(state, &adapter, &packages),
        ipc::RepairAction::Enable | ipc::RepairAction::Restart => {
            let goal = if action == ipc::RepairAction::Enable { "enable" } else { "restart" };
            let (code, result) = run(&config, &["repair", instance_id, "--action", goal])?;
            tracing::info!(
                "driver: repair: exit {code}, fixed by {:?}",
                result.get("fixed_by").and_then(|v| v.as_str())
            );
            match code {
                0 => {
                    forget_repair(instance_id);
                    state.refresh_adapters();
                    state.driver_changed();
                    Ok(serde_json::to_value(state.snapshot().1.adapter.adapters).unwrap_or(Value::Null))
                }
                // Each step ran once: no repair is offered again, the
                // adapter's line says what the user can do
                5 => {
                    set_repair_memo(instance_id, Some(RepairMemo::Failed));
                    let list = state.refresh_adapters();
                    let message = list
                        .iter()
                        .find(|a| a.instance_id == instance_id)
                        .and_then(|a| a.health.as_ref())
                        .map(|h| h.message.clone())
                        .unwrap_or_else(|| Msg::new("error.adapter_replug"));
                    Err(ErrorInfo { code: "adapter.repair_failed".into(), message })
                }
                4 => {
                    state.refresh_adapters();
                    Err(err("adapter.device_gone", "error.adapter_gone"))
                }
                _ => {
                    state.refresh_adapters();
                    Err(err("adapter.driver_failed", "error.driver_failed"))
                }
            }
        }
    }
}

/// adapter.repair's remove_packages: the confirmed generated packages out
/// of the driver store, which gives the adapter back to Windows' driver
fn remove_packages_now(
    state: &Arc<CoreState>,
    adapter: &ipc::AdapterInfo,
    packages: &[String],
) -> Result<Value, ErrorInfo> {
    if packages.is_empty() {
        state.refresh_adapters();
        return Ok(serde_json::to_value(state.snapshot().1.adapter.adapters).unwrap_or(Value::Null));
    }
    let mut args: Vec<String> = vec!["remove-packages".into(), adapter.instance_id.clone()];
    args.extend(package_args(packages));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, result) = run(&state.config_dir(), &args)?;
    let left = generated_left(adapter.vid, adapter.pid);
    let r = bluecaster_core::driver_packages::RestoreResult {
        exit: code,
        kind: result.pointer("/state/kind").and_then(Value::as_str).map(str::to_owned),
        refused: bluecaster_core::driver_packages::refusal_of(&result),
        generated_left: left,
    };
    let removed = result
        .get("packages")
        .and_then(|v| v.as_array())
        .map_or(0, |l| l.iter().filter(|p| p.get("removed").and_then(|v| v.as_bool()) == Some(true)).count());
    tracing::info!(
        "driver: driver packages of {:04X}:{:04X}: exit {code}, {removed} removed, {} left, adapter now {:?}",
        adapter.vid,
        adapter.pid,
        r.generated_left.len(),
        r.kind
    );
    if r.kind.as_deref() != Some("winusb") {
        set_restore_left(&adapter.instance_id, false);
        forget_repair(&adapter.instance_id);
    }
    state.refresh_adapters();
    state.driver_changed();
    match bluecaster_core::driver_packages::restore_problem(None, &r) {
        // The removal went, yet the adapter is still on WinUSB: as a
        // restore's
        None if r.kind.as_deref() == Some("winusb") => {
            Err(err("adapter.restore_unverified", "error.driver_restore_unverified"))
        }
        None => Ok(serde_json::to_value(state.snapshot().1.adapter.adapters).unwrap_or(Value::Null)),
        Some(p) => Err(ErrorInfo { code: p.code.into(), message: p.message }),
    }
}

pub fn assign(state: &Arc<CoreState>, instance_id: &str) -> Result<Value, ErrorInfo> {
    assign_with_policy(state, instance_id, false, false, false, false)
}

/// Assigns WinUSB to `instance_id` using the 4-state transactional WAL journal,
/// mandatory Boot Recovery preflight (`skip_recovery_check` bypasses only when
/// explicitly set), and 3-tier fail-closed controller policy (`allow_untested`
/// / `allow_experimental` / `force_unsupported`).
pub fn assign_with_policy(
    state: &Arc<CoreState>,
    instance_id: &str,
    allow_untested: bool,
    allow_experimental: bool,
    force_unsupported: bool,
    skip_recovery_check: bool,
) -> Result<Value, ErrorInfo> {
    let adapter = listed(state, instance_id);
    // The stack must let go of the adapter (it may be ours already)
    state.service.release_adapter();
    let config = state.config_dir();
    let journal = journal_path(&config).to_string_lossy().into_owned();
    let pin_path = win_sys::controller_policy::AdapterPin::discover_path().map(|p| p.to_string_lossy().into_owned());
    let mut args = vec!["assign", instance_id, "--journal", &journal];
    if let Some(ref p) = pin_path {
        args.extend(["--pin", p.as_str()]);
    }
    if allow_untested {
        args.push("--allow-untested");
    }
    if allow_experimental {
        args.push("--allow-experimental");
    }
    if force_unsupported {
        args.push("--force-unsupported");
    }
    if skip_recovery_check {
        args.push("--skip-recovery-check");
    }
    let (code, result) = run(&config, &args)?;
    if code != 0 {
        state.refresh_adapters();
        let err_kind = result.pointer("/error/kind").and_then(Value::as_str);
        if matches!(err_kind, Some("unsupported_adapter" | "boot_recovery_missing")) {
            let msg = result
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("adapter refused by fail-closed policy");
            tracing::warn!("driver: preflight/policy refused WinUSB takeover ({err_kind:?}): {msg}");
            return Err(ErrorInfo {
                code: if err_kind == Some("boot_recovery_missing") {
                    "adapter.boot_recovery_missing".into()
                } else {
                    "adapter.unsupported".into()
                },
                message: Msg { key: "error.driver_assign_unverified".into(), args: vec![msg.to_string()] },
            });
        }
        let e = with_filters(assign_error(code, &result), adapter.as_ref());
        tracing::warn!("driver: assignment failed (exit {code}): {}", e.message.key);
        return Err(e);
    }
    assigned(state, instance_id, &result)
}

/// Recovers any dirty WAL driver journal (`PREPARED` / `COMMITTED` / `RESTORING`)
/// via the elevated `bluecaster-driver restore-dirty` command.
pub fn restore_dirty(state: &Arc<CoreState>) -> Result<Value, ErrorInfo> {
    state.service.release_adapter();
    let config = state.config_dir();
    let journal = journal_path(&config).to_string_lossy().into_owned();
    let (code, result) = run(&config, &["restore-dirty", "--journal", &journal])?;
    state.refresh_adapters();
    if code == 0 {
        state.driver_changed();
        Ok(result)
    } else {
        Err(err("adapter.driver_failed", "error.driver_failed"))
    }
}

/// Devices (upper-case address) and what to compare of their keys
type KeyList = Vec<(String, String)>;

/// How `ours` and `windows` agree, device by device
fn count_keys(ours: &KeyList, windows: &KeyList) -> ipc::KeyCounts {
    let mut c = ipc::KeyCounts::default();
    for (address, key) in ours {
        match windows.iter().find(|(a, _)| a == address) {
            Some((_, k)) if k == key => c.same += 1,
            Some(_) => c.differ += 1,
            None => c.only_bluecaster += 1,
        }
    }
    c.only_windows = windows.iter().filter(|(a, _)| !ours.iter().any(|(o, _)| o == a)).count() as u32;
    c
}

/// An LE device's keys as compared: LTK, EDIV and ERand in Windows' form
fn le_entry(v: &Value) -> Option<(String, String)> {
    let address = v.get("address")?.as_str()?.to_uppercase();
    let text = |name: &str| v.get(name).and_then(Value::as_str).unwrap_or_default().to_lowercase();
    let ediv = v.get("ediv").and_then(Value::as_u64).unwrap_or(0);
    let erand = match text("erand") {
        e if e.is_empty() => "0000000000000000".to_string(),
        e => e,
    };
    Some((address, format!("{} {ediv} {erand}", text("ltk"))))
}

/// dev.compare_windows_keys: BlueCaster's keys against Windows' for the
/// adapter `adapter` (the helper reads Windows', one administrator
/// prompt). Numbers only, in the answer and in the log.
pub fn compare_windows_keys(state: &Arc<CoreState>, adapter: &str) -> Result<Value, ErrorInfo> {
    if !state.service.settings().debug_mode {
        return Err(err("developer.off", "ipc.error.developer_only"));
    }
    let radio = bt_host::parse_addr(adapter)
        .map(|a| bt_host::addr_str(&a))
        .ok_or_else(|| err("device.invalid_address", "error.invalid_address_format"))?;
    let (code, result) = read_windows_keys(&state.config_dir(), &radio)?;
    if code != 0 || result.get("ok").and_then(Value::as_bool) != Some(true) {
        tracing::warn!("keys compared with Windows: helper exit {code}");
        return Err(err("adapter.import_failed", "ipc.error.import_failed"));
    }
    let list = |field: &str| result.get(field).and_then(Value::as_array).cloned().unwrap_or_default();
    let windows_classic: KeyList = list("keys")
        .iter()
        .filter_map(|k| Some((k.get("address")?.as_str()?.to_uppercase(), k.get("key")?.as_str()?.to_lowercase())))
        .collect();
    let windows_le: KeyList = list("le_keys").iter().filter_map(le_entry).collect();
    let config = state.config_dir();
    let entries = bt_host::link_keys::entries_for_adapter(
        &bluecaster_core::paths::link_keys_file(&config),
        bt_host::parse_addr(&radio).as_ref(),
    );
    let ours_classic: KeyList =
        entries.iter().map(|e| (bt_host::addr_str(&e.addr).to_uppercase(), hex(&e.key))).collect();
    let le = stored_le_bonds(&config, &radio).map(|bonds| {
        let ours: KeyList = le_keys_for_windows(&bonds).iter().filter_map(le_entry).collect();
        count_keys(&ours, &windows_le)
    });
    let names = |field: &str| -> Vec<ipc::WindowsValueName> {
        list(field).iter().filter_map(|v| serde_json::from_value(v.clone()).ok()).collect()
    };
    let comparison = ipc::KeysComparison {
        adapter_found: result.get("radio_found").and_then(Value::as_bool) == Some(true),
        classic: count_keys(&ours_classic, &windows_classic),
        le,
        radio_values: names("radio_values"),
        le_values: names("le_values"),
    };
    tracing::info!("keys compared with Windows: {comparison:?}");
    Ok(serde_json::to_value(comparison).unwrap_or(Value::Null))
}

/// adapter.restore_driver; `remove_packages`: the generated packages the
/// user agreed to remove with it (only those the adapter's list offers go
/// to the helper, which checks them again)
pub fn restore(state: &Arc<CoreState>, instance_id: &str, remove_packages: &[String]) -> Result<Value, ErrorInfo> {
    let adapter = listed(state, instance_id);
    let facts = adapter.as_ref().and_then(|a| a.driver_packages.clone());
    let packages = bluecaster_core::driver_packages::confirmed(remove_packages, facts.as_ref());
    let outlook = facts.as_ref().and_then(|p| p.restore_outlook);
    if let Some(a) = &adapter {
        tracing::info!(
            "driver: restoring {:04X}:{:04X}: predicted {outlook:?}, {} generated package(s), {} to remove",
            a.vid,
            a.pid,
            facts.as_ref().map_or(0, |p| p.generated.len()),
            packages.len()
        );
    }
    state.service.release_adapter();
    let config = state.config_dir();
    let path = record_path(state, instance_id);
    let journal = journal_path(&config).to_string_lossy().into_owned();
    let pin_path = win_sys::controller_policy::AdapterPin::discover_path().map(|p| p.to_string_lossy().into_owned());
    let previous = path.exists().then(|| format!("@{}", path.display()));
    let mut args = vec!["restore", instance_id, "--journal", &journal];
    if let Some(ref p) = pin_path {
        args.extend(["--pin", p.as_str()]);
    }
    if let Some(p) = previous.as_deref() {
        args.extend(["--previous", p]);
    }
    let package_args = package_args(&packages);
    args.extend(package_args.iter().map(String::as_str));
    let use_broker = !win_sys::elevation::is_elevated() && win_sys::driver_broker::BrokerClient::is_service_available();
    // Routine Medium-Integrity `RestoreNative` via `BlueCasterDriverBroker`
    // restores the native PnP driver (`BTHUSB`) without key material or UAC.
    // Explicit Windows key write-back uses `write_windows_keys` (direct UAC)
    // or the direct elevated helper fallback with memory-only `--keys-pipe`.
    let keys_sender = if use_broker {
        None
    } else {
        keys_payload_for_windows(state, instance_id).and_then(
            |payload| match win_sys::secret_pipe::OneShotSender::spawn(payload) {
                Ok(sender) => Some(sender),
                Err(e) => {
                    tracing::warn!("driver: could not create memory key pipe ({e}); Windows keeps its own keys");
                    None
                }
            },
        )
    };
    let keys_pipe_name = keys_sender.as_ref().map(|s| s.pipe_name().to_string());
    if let Some(pipe_name) = keys_pipe_name.as_deref() {
        args.extend(["--keys-pipe", pipe_name]);
    }
    let ran = run(&config, &args);
    if let Some(sender) = keys_sender {
        sender.finish();
    }
    let (code, result) = ran?;
    keep_replaced_keys(&state.config_dir(), instance_id, &result, le_keys_to_windows(state));
    // What the restore left, against the prediction
    let kind = result.pointer("/state/kind").and_then(Value::as_str).map(str::to_owned);
    let left = match (&adapter, kind.as_deref()) {
        (Some(a), Some("winusb")) => generated_left(a.vid, a.pid),
        _ => Vec::new(),
    };
    let r = bluecaster_core::driver_packages::RestoreResult {
        exit: code,
        kind,
        refused: bluecaster_core::driver_packages::refusal_of(&result),
        generated_left: left,
    };
    let problem = bluecaster_core::driver_packages::restore_problem(outlook, &r);
    if code != 0 || !packages.is_empty() {
        tracing::info!(
            "driver: restore ended on {:?} (exit {code}), predicted {outlook:?}; {} generated package(s) left, {:?}",
            r.kind,
            r.generated_left.len(),
            problem.as_ref().map(|p| p.message.key.as_str())
        );
    }
    set_restore_left(instance_id, problem.as_ref().is_some_and(|p| p.code == "adapter.restore_generated"));
    if !packages.is_empty() {
        bt_host::driver_package::recheck_soon();
    }
    state.refresh_adapters();
    match code {
        0 => {
            let _ = std::fs::remove_file(&path);
            forget_repair(instance_id);
            state.driver_changed();
            if let Some(other) = other_radio_in_use(instance_id) {
                return Err(ErrorInfo {
                    code: "adapter.restore_other_radio".into(),
                    message: Msg { key: "error.driver_restore_other_radio".into(), args: vec![other] },
                });
            }
            Ok(serde_json::to_value(state.snapshot().1.adapter.adapters).unwrap_or(Value::Null))
        }
        // Not as asked: why, as far as the prediction and the packages
        // left tell (Zadig's WinUSB package outranks Windows' driver, the
        // recorded package had gone, a package was refused)
        _ => {
            let e = match problem {
                Some(p) => ErrorInfo { code: p.code.into(), message: p.message },
                None => err("adapter.driver_failed", "error.driver_failed"),
            };
            Err(with_filters(e, adapter.as_ref()))
        }
    }
}

/// Writes BlueCaster's saved pairing keys back to Windows'
/// `HKLM\...\BTHPORT\Parameters\Keys` strictly via an explicit UAC-elevated
/// (`runas`) invocation of `bluecaster-driver.exe write-windows-keys` using a
/// memory-only `--keys-pipe`. Never contacts `BlueCasterDriverBroker`.
#[allow(dead_code)]
pub fn write_windows_keys(state: &Arc<CoreState>, instance_id: &str) -> Result<Value, ErrorInfo> {
    let config = state.config_dir();
    let Some(payload) = keys_payload_for_windows(state, instance_id) else {
        return Ok(serde_json::json!({ "ok": true, "command": "write-windows-keys", "keys_written": [] }));
    };
    let sender = win_sys::secret_pipe::OneShotSender::spawn(payload).map_err(|e| {
        tracing::warn!("driver: could not create memory key pipe ({e})");
        err("adapter.driver_failed", "error.driver_failed")
    })?;
    let pipe_name = sender.pipe_name().to_string();
    let ran =
        run_uac_only_with(&config, &["write-windows-keys", instance_id, "--keys-pipe", &pipe_name], |e| match e {
            ElevatedError::Cancelled => err("adapter.uac_cancelled", "error.uac_cancelled"),
            _ => {
                tracing::error!("driver helper write-windows-keys: {e}");
                err("adapter.driver_failed", "error.driver_failed")
            }
        });
    sender.finish();
    let (code, result) = ran?;
    keep_replaced_keys(&config, instance_id, &result, le_keys_to_windows(state));
    if code == 0 { Ok(result) } else { Err(err("adapter.driver_failed", "error.driver_failed")) }
}

/// After a restore that left the adapter on its driver but not working:
/// the name of another radio Windows' Bluetooth runs. Windows runs one
/// radio at a time (BTHUSB event 6, the adapter fails with Code 31), so
/// the restored one stays off until that one is disabled.
fn other_radio_in_use(instance_id: &str) -> Option<String> {
    let state = win_sys::driver::driver_state(instance_id).ok()?;
    let name = blocking_radio(instance_id, state.problem_code, &win_sys::bt_radios::radios())?;
    tracing::warn!(
        "driver: {instance_id} is back on {} but has problem code {:?}; Windows runs {name:?}",
        state.driver.service,
        state.problem_code
    );
    Some(name)
}

/// The radio that keeps a failed adapter off: one not on that adapter
fn blocking_radio(instance_id: &str, problem: Option<u32>, radios: &[WindowsRadio]) -> Option<String> {
    problem?;
    let other = radios.iter().find(|r| !r.on_device(instance_id))?;
    Some(if other.name.is_empty() {
        other.instance_ids.first().cloned().unwrap_or_default()
    } else {
        other.name.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radio(name: &str, ids: &[&str]) -> WindowsRadio {
        WindowsRadio {
            instance_ids: ids.iter().map(|s| s.to_string()).collect(),
            name: name.into(),
            address: None,
            hci_version: None,
            lmp_version: None,
            manufacturer: None,
        }
    }

    const TPLINK: &str = r"USB\VID_2357&PID_0604\E848B8C82000";
    const INTEL: &str = r"USB\VID_8087&PID_0033\5&3B72E4CF&0&14";

    #[test]
    fn replaced_windows_keys_are_kept_but_never_logged() {
        let config = std::env::temp_dir().join(format!("bluecaster-replaced-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&config);
        std::fs::create_dir_all(bluecaster_core::paths::pairing_dir(&config)).unwrap();
        let result = |key: &str| {
            serde_json::json!({
                "ok": true,
                "keys_written": ["AA:BB:CC:DD:EE:FF"],
                "keys_same": [],
                "replaced_keys": [{ "address": "AA:BB:CC:DD:EE:FF", "key": key }],
            })
        };
        let shown = without_keys(&result("11").clone()).to_string();
        assert!(!shown.contains("\"11\"") && !shown.contains("AA:BB"), "{shown}");
        keep_replaced_keys(&config, TPLINK, &result("11"), false);
        // Replaced again: the one replaced last is kept
        keep_replaced_keys(&config, TPLINK, &result("22"), false);
        // Nothing replaced: the backup stays
        keep_replaced_keys(&config, TPLINK, &serde_json::json!({ "keys_written": [] }), false);
        let path = bluecaster_core::paths::replaced_windows_keys_file(&config);
        let on_disk = std::fs::read(&path).unwrap();
        let backup: Vec<Value> = serde_json::from_slice(&win_sys::dpapi::read_secret(&path).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&config);
        assert!(win_sys::dpapi::is_encrypted(&on_disk));
        assert!(!String::from_utf8_lossy(&on_disk).contains("AA:BB"));
        assert_eq!(backup.len(), 1);
        assert_eq!(backup[0]["key"], "22");
        assert_eq!(backup[0]["adapter"], TPLINK);
        assert_eq!(backup[0]["kind"], "link");
    }

    #[test]
    fn keys_are_counted_without_naming_them() {
        let list = |v: &[(&str, &str)]| v.iter().map(|(a, k)| (a.to_string(), k.to_string())).collect::<KeyList>();
        let ours = list(&[("A", "1"), ("B", "2"), ("C", "3")]);
        let windows = list(&[("A", "1"), ("B", "9"), ("D", "4")]);
        assert_eq!(
            count_keys(&ours, &windows),
            ipc::KeyCounts { same: 1, differ: 1, only_bluecaster: 1, only_windows: 1 }
        );
        // An LE device: LTK, EDIV and ERand; a missing ERand is 0
        let w = serde_json::json!({ "address": "c0:11:22:33:44:55", "ltk": "AB", "ediv": 0 });
        let o =
            serde_json::json!({ "address": "C0:11:22:33:44:55", "ltk": "ab", "ediv": 0, "erand": "0000000000000000" });
        assert_eq!(le_entry(&w), le_entry(&o));
        let other = serde_json::json!({ "address": "C0:11:22:33:44:55", "ltk": "ab", "ediv": 1 });
        assert_ne!(le_entry(&other), le_entry(&o));
    }

    #[test]
    fn le_bonds_go_to_windows_in_its_order() {
        let mut ltk = [0u8; 16];
        ltk[0] = 0xAB; // most significant, as BTstack keeps it
        let bond = bt_host::le_bond_file::StoredLeBond {
            addr_type: 1,
            addr: [0xC0, 0x11, 0x22, 0x33, 0x44, 0x55],
            irk: [0; 16],
            ltk,
            ediv: 0x1234,
            rand: [1, 2, 3, 4, 5, 6, 7, 8],
            key_size: 16,
            authenticated: false,
            secure_connection: false,
        };
        let v = &le_keys_for_windows(&[bond])[0];
        assert_eq!(v["address"], "C0:11:22:33:44:55");
        assert_eq!(v["ltk"], "000000000000000000000000000000ab");
        assert_eq!(v["erand"], "0102030405060708");
        assert_eq!(
            (v["ediv"].as_u64(), v["key_length"].as_u64(), v["address_type"].as_u64()),
            (Some(0x1234), Some(16), Some(1))
        );
        // No IRK
        assert!(v["irk"].is_null());
    }

    fn failure(kind: &str, extra: Value) -> Value {
        let mut error = serde_json::json!({ "kind": kind, "message": "x" });
        if let (Some(e), Some(x)) = (error.as_object_mut(), extra.as_object()) {
            e.extend(x.clone());
        }
        serde_json::json!({ "ok": false, "error": error })
    }

    #[test]
    fn a_failed_assignment_names_its_cause() {
        let key = |code: u32, result: Value| assign_error(code, &result).message.key;
        // Zadig only where Windows' WinUSB cannot be used
        assert_eq!(key(1, failure("winusb_inf_missing", Value::Null)), "error.driver_winusb_missing");
        assert_eq!(
            key(1, failure("winusb_model_not_found", serde_json::json!({ "rollback": "restored" }))),
            "error.driver_no_winusb_model"
        );
        assert_eq!(key(5, serde_json::json!({ "ok": false })), "error.driver_assign_unverified");
        // Not put back: the user must replug it, whatever failed
        for kind in ["winusb_model_not_found", "win32"] {
            assert_eq!(
                key(1, failure(kind, serde_json::json!({ "rollback": "failed" }))),
                "error.driver_rollback_failed"
            );
        }
        // A policy forbids driver installs: Zadig would not help either
        for code in [0xE000_0248_u64, 0x800F_0248] {
            assert_eq!(
                key(1, failure("win32", serde_json::json!({ "win32": code, "rollback": "not_needed" }))),
                "error.driver_policy_blocked"
            );
        }
        // Any other refusal: its number
        let e = assign_error(1, &failure("win32", serde_json::json!({ "win32": 5, "step": "DiInstallDevice" })));
        assert_eq!((e.message.key.as_str(), e.message.args.clone()), ("error.driver_assign_refused", vec!["5".into()]));
        let e = assign_error(1, &failure("win32", serde_json::json!({ "win32": 0xE000_0203_u64 })));
        assert_eq!(e.message.args, ["0xE0000203"]);
        // Unplugged meanwhile
        let gone = assign_error(4, &failure("device_not_found", Value::Null));
        assert_eq!((gone.code.as_str(), gone.message.key.as_str()), ("adapter.device_gone", "error.adapter_gone"));
        // Anything else: the log has the rest
        assert_eq!(key(2, failure("usage", Value::Null)), "error.driver_failed");
        assert_eq!(key(3, failure("not_elevated", Value::Null)), "error.driver_failed");
        assert_eq!(key(1, failure("enumeration", Value::Null)), "error.driver_failed");
    }

    #[test]
    fn a_repair_that_did_not_help_is_remembered_until_it_works() {
        let id = r"USB\VID_0BDA&PID_8771\REPAIR_MEMO_TEST";
        assert_eq!(repair_memo(id), None);
        set_repair_memo(id, Some(RepairMemo::Failed));
        assert_eq!(repair_memo(&id.to_lowercase()), Some(RepairMemo::Failed));
        forget_repair(id);
        assert_eq!(repair_memo(id), None);
    }

    #[test]
    fn another_radio_keeps_the_restored_adapter_off() {
        let intel = [radio("Intel Wireless Bluetooth", &[INTEL, r"USB\ROOT_HUB30\4&1"])];
        assert_eq!(blocking_radio(TPLINK, Some(31), &intel).as_deref(), Some("Intel Wireless Bluetooth"));
        // Working after the restore: nothing to say
        assert_eq!(blocking_radio(TPLINK, None, &intel), None);
        // Failed, but Windows runs no other radio: not this cause
        assert_eq!(blocking_radio(TPLINK, Some(31), &[radio("TP-Link", &[TPLINK])]), None);
        assert_eq!(blocking_radio(TPLINK, Some(31), &[]), None);
        // A radio without a name is named by its device
        assert_eq!(blocking_radio(TPLINK, Some(31), &[radio("", &[INTEL])]).as_deref(), Some(INTEL));
    }

    #[test]
    fn broker_request_translation_covers_allowlisted_verbs_only() {
        use win_sys::driver_broker::BrokerRequest;
        let a = broker_request_from_args(&[
            "assign",
            INTEL,
            "--journal",
            r"C:\ProgramData\BlueCaster\j.json",
            "--pin",
            r"C:\ProgramData\BlueCaster\pin.json",
            "--allow-untested",
        ])
        .unwrap();
        assert!(matches!(a, BrokerRequest::AssignWinUsb { allow_untested: true, .. }));

        let r = broker_request_from_args(&[
            "restore",
            INTEL,
            "--previous",
            "@ignored.json",
            "--remove-package",
            "oem12.inf",
        ])
        .unwrap();
        assert!(matches!(r, BrokerRequest::RestoreNative { .. }));

        // Passing `--keys-pipe` to restore OR invoking `write-windows-keys`
        // MUST bypass the broker and require explicit UAC.
        assert!(
            broker_request_from_args(&["restore", INTEL, "--keys-pipe", r"\\.\pipe\BluetoothHiFi-Keys-1-1",]).is_none()
        );
        assert!(
            broker_request_from_args(
                &["write-windows-keys", INTEL, "--keys-pipe", r"\\.\pipe\BluetoothHiFi-Keys-1-1",]
            )
            .is_none()
        );

        let d = broker_request_from_args(&["restore-dirty", "--journal", r"C:\j.json"]).unwrap();
        assert!(matches!(d, BrokerRequest::RecoverDirtyJournal { dry_run: false }));

        // Key export/read/write, cable removal, and repair NEVER translate to broker requests (explicit UAC only).
        assert!(broker_request_from_args(&["windows-keys", "AA:BB:CC:DD:EE:FF"]).is_none());
        assert!(
            broker_request_from_args(&["export-windows-keys", "AA:BB:CC:DD:EE:FF", "--data-dir", r"D:\d"]).is_none()
        );
        assert!(broker_request_from_args(&["remove-cable", r"C:\setup.exe"]).is_none());
        assert!(broker_request_from_args(&["repair", INTEL, "--action", "restart"]).is_none());

        let err_resp = win_sys::driver_broker::BrokerResponse::rejected("bad adapter");
        let core_json = broker_response_to_core_json(&err_resp);
        assert_eq!(core_json["exit_code"], 2);
        assert_eq!(core_json["error"]["kind"], "broker_rejected");
    }
}
