//! The settings folder and its layout: the one place that knows where each
//! file lives. `%APPDATA%\BlueCaster`, or BLUECASTER_CONFIG_DIR (development
//! and tests: tools/emu pairs with virtual devices and must not touch the
//! user's real link keys). In service mode ([`set_service_data`]) the
//! core's folder is the service's data folder instead, with the same
//! layout (crate::service_data says what lives there).
//!
//! ```text
//! BlueCaster\
//!   settings.json  profiles.json  auracast_mix.json
//!   devices\    devices.txt  le_audio_devices.txt  device_codecs.json  device_services.json
//!   pairing\    link_keys.txt  le_audio_bonds.tlv   (the secrets: never in a bundle)
//!   adapters\   adapter_caps.json  driver\<instance id>.json
//!   firmware\   *.bin *.hcd *.sfi *.ddc
//!   logs\       <YYYY-MM-DD>\core.log ui.log driver.log  hci\  crash\  probe\  bundles\  verbose.json
//!   backup\     v1\  v2\  profiles-before-codecs.json
//! ```
//!
//! Up to 2.0.x the folder was `%APPDATA%\A2DPWB` with every file at its top
//! level: [`config_dir`] renames that folder once, and the core's schema 8
//! step (crate::migrate) moves the files into their sub folders.
//!
//! The window process (bluecaster-ui) compiles this file too (`#[path]`),
//! so it uses only std, tracing and time.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The settings folder's name in %APPDATA%
pub const FOLDER_NAME: &str = "BlueCaster";
/// Its name up to 2.0.x // compat
pub const OLD_FOLDER_NAME: &str = "A2DPWB";
/// The environment variable up to 2.0.x (A2DPWB_CONFIG_DIR), still read
/// when BLUECASTER_CONFIG_DIR is not set: scripts and EncoDeck's probe set
/// it for test instances. Can be removed 6–12 months after 3.0.0. // compat
pub const OLD_CONFIG_DIR_VAR: &str = "A2DPWB_CONFIG_DIR";

/// What [`config_dir`] did to the folder of 2.0.x, for the log (tracing is
/// not set up yet when it first runs)
static FOLDER_NOTE: Mutex<Option<String>> = Mutex::new(None);

/// Whether an older program that writes to the old folder still runs (a
/// 2.0.x core, v1): while it does, the folder is not moved. The programs
/// register the check at start ([`set_old_app_check`]: it needs win-sys'
/// mutexes, which this std-only file has not); without one the folder is
/// moved at once (tests, tools).
static OLD_APP_RUNS: Mutex<Option<fn() -> bool>> = Mutex::new(None);

/// Registers the check [`move_old_folder`] makes before it touches the
/// folder of 2.0.x
pub fn set_old_app_check(check: fn() -> bool) {
    *OLD_APP_RUNS.lock().unwrap_or_else(|e| e.into_inner()) = Some(check);
}

/// Drops the check: the old programs have been stopped, and this process
/// holds their mutexes itself now (the check would see its own hold)
pub fn old_apps_stopped() {
    *OLD_APP_RUNS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn old_app_runs() -> bool {
    OLD_APP_RUNS.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|check| check())
}

/// The service's data folder, once set: service mode ([`set_service_data`])
static SERVICE_DATA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Optional portable workspace default data folder (`<workspace>\data`) used
/// when neither service mode nor `BLUECASTER_CONFIG_DIR` is set — ensures
/// Task Scheduler auto-start uses the portable workspace data & link keys.
static DEFAULT_WORKSPACE_DATA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Explicit `--workspace <dir>` data folder (`<dir>\data`). When set, takes
/// precedence over ambient user env vars (`BLUECASTER_CONFIG_DIR`) and
/// `%APPDATA%` so elevated protected-path runs never fall back outside the
/// explicitly configured workspace (unless service mode is active).
static EXPLICIT_WORKSPACE_DATA: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Sets a fallback data directory used when `BLUECASTER_CONFIG_DIR` /
/// `A2DPWB_CONFIG_DIR` / service mode are not set. Called once at startup.
pub fn set_default_config_dir(dir: PathBuf) {
    let _ = DEFAULT_WORKSPACE_DATA.set(dir);
}

/// Locks the data directory to `<workspace>\data` when `--workspace <dir>` is
/// explicitly provided on the command line (no CWD or `%APPDATA%` fallback).
pub fn set_explicit_workspace_data(dir: PathBuf) {
    let _ = EXPLICIT_WORKSPACE_DATA.set(dir);
}

/// Service mode: the core's data root is `dir` (the service passes
/// `%ProgramData%\BlueCaster`, tests a temp folder) instead of the user's
/// folder. Called once by `--headless --service-data <dir>`, before
/// anything reads a path; a second call is ignored.
pub fn set_service_data(dir: PathBuf) {
    let _ = SERVICE_DATA.set(dir);
}

/// Whether the core runs in service mode ([`set_service_data`])
pub fn service_mode() -> bool {
    SERVICE_DATA.get().is_some()
}

/// The service's data folder (None outside service mode)
pub fn service_data_dir() -> Option<&'static Path> {
    SERVICE_DATA.get().map(PathBuf::as_path)
}

/// The data root: in service mode the service's data folder, else the
/// user's folder ([`user_config_dir`])
pub fn config_dir() -> PathBuf {
    if let Some(dir) = SERVICE_DATA.get() {
        let _ = std::fs::create_dir_all(dir);
        return dir.clone();
    }
    user_config_dir()
}

/// Where [`user_config_dir`] is, without creating or moving anything (the
/// session agent: it only reads from there); None without APPDATA
pub fn user_config_location() -> Option<PathBuf> {
    if let Some(ws) = EXPLICIT_WORKSPACE_DATA.get() {
        return Some(ws.clone());
    }
    std::env::var_os("BLUECASTER_CONFIG_DIR")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os(OLD_CONFIG_DIR_VAR).filter(|v| !v.is_empty()))
        .map(PathBuf::from)
        .or_else(|| DEFAULT_WORKSPACE_DATA.get().cloned())
        .or_else(|| std::env::var_os("APPDATA").map(|a| PathBuf::from(a).join(FOLDER_NAME)))
}

/// The signed-in user's folder (`%APPDATA%\BlueCaster` or
/// BLUECASTER_CONFIG_DIR), whatever the mode: the window's own files, and
/// what the session agent reads for the one-time move into the service's
/// folder
pub fn user_config_dir() -> PathBuf {
    let dir = if let Some(ws) = EXPLICIT_WORKSPACE_DATA.get() {
        ws.clone()
    } else {
        let var = std::env::var_os("BLUECASTER_CONFIG_DIR")
            .filter(|v| !v.is_empty())
            .or_else(|| std::env::var_os(OLD_CONFIG_DIR_VAR).filter(|v| !v.is_empty()));
        match var {
            Some(d) => PathBuf::from(d),
            None => match DEFAULT_WORKSPACE_DATA.get() {
                Some(ws) => ws.clone(),
                None => match std::env::var_os("APPDATA") {
                    Some(a) => {
                        let appdata = PathBuf::from(a);
                        let dir = appdata.join(FOLDER_NAME);
                        if let Some(note) = move_old_folder(&appdata.join(OLD_FOLDER_NAME), &dir) {
                            *FOLDER_NOTE.lock().unwrap_or_else(|e| e.into_inner()) = Some(note);
                        }
                        dir
                    }
                    None => PathBuf::from("."),
                },
            },
        }
    };
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// What [`config_dir`] did to the old folder, once (the caller logs it
/// after its logging is set up)
pub fn take_folder_note() -> Option<String> {
    FOLDER_NOTE.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Moves the settings folder of 2.0.x (`old`) to `new`: a rename (atomic:
/// of the core and the window starting together, one wins and the other
/// finds `new`), else (another volume, a file held open) a copy assembled
/// in a folder of this process' own, renamed to `new` when complete, then
/// the old folder deleted. What happened, or None when there was nothing
/// to do.
///
/// Not while a 2.0.x core or v1 runs ([`set_old_app_check`]): they write
/// to `old`, and a half-moved folder under them would lose what they write
/// and their pairings. The core calls again once it has stopped them.
///
/// When `new` exists already (made for the log before the old program had
/// exited, or a 3.0.0 test build's) but holds no settings.json, the files
/// of `old` that `new` lacks are copied into it ([`merge_folders`]) and
/// `old` is deleted; settings.json goes last, so that an interrupted copy
/// is finished at the next start. A `new` with its own settings.json is
/// left as it is, and `old` beside it, with a note in the log.
pub fn move_old_folder(old: &Path, new: &Path) -> Option<String> {
    if !old.is_dir() {
        return None;
    }
    if old_app_runs() {
        return Some(format!(
            "settings folder {} not moved yet: a 2.0.x core or v1 still runs (moved once it has exited)",
            old.display()
        ));
    }
    if new.exists() {
        if settings_file(new).exists() {
            return Some(format!(
                "settings folder {} left in place: {} exists with its own settings.json",
                old.display(),
                new.display()
            ));
        }
        return Some(match merge_folders(old, new) {
            Ok(bytes) => {
                let deleted = match std::fs::remove_dir_all(old) {
                    Ok(()) => "deleted".to_string(),
                    Err(e) => format!("not deleted: {e}"),
                };
                format!(
                    "settings folder {} merged into {} ({bytes} bytes), the old one {deleted}",
                    old.display(),
                    new.display()
                )
            }
            Err(e) => format!("settings folder {} could not be merged into {}: {e}", old.display(), new.display()),
        });
    }
    let rename_error = match std::fs::rename(old, new) {
        Ok(()) => return Some(format!("settings folder {} renamed to {}", old.display(), new.display())),
        Err(_) if new.exists() => return None,
        Err(e) => e,
    };
    match copy_folder(old, new) {
        Ok(None) => None,
        Ok(Some((bytes, deleted))) => {
            let deleted = match deleted {
                Ok(()) => "deleted".to_string(),
                Err(e) => format!("not deleted: {e}"),
            };
            Some(format!(
                "settings folder {} copied to {} ({bytes} bytes; renaming failed: {rename_error}), the old one {deleted}",
                old.display(),
                new.display()
            ))
        }
        Err(e) => Some(format!(
            "settings folder {} could not be moved to {}: {rename_error}; {e}",
            old.display(),
            new.display()
        )),
    }
}

/// [`move_old_folder`] without the rename: `old` copied to a folder of this
/// process' own, renamed to `new`, then `old` deleted -> bytes copied and
/// whether `old` went. None: the other process made `new` first.
fn copy_folder(old: &Path, new: &Path) -> std::io::Result<Option<(u64, std::io::Result<()>)>> {
    let mut tmp_name = new.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".tmp-{}", std::process::id()));
    let tmp = new.with_file_name(tmp_name);
    let _ = std::fs::remove_dir_all(&tmp);
    match copy_dir(old, &tmp, &|_| true).and_then(|bytes| std::fs::rename(&tmp, new).map(|()| bytes)) {
        Ok(bytes) => Ok(Some((bytes, std::fs::remove_dir_all(old)))),
        Err(_) if new.exists() => {
            let _ = std::fs::remove_dir_all(&tmp);
            Ok(None)
        }
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            Err(e)
        }
    }
}

/// Copies what `from` has and `to` lacks into `to`, recursively (files that
/// exist in `to` are kept), settings.json at the top level last -> bytes
/// copied
fn merge_folders(from: &Path, to: &Path) -> std::io::Result<u64> {
    const SETTINGS: &str = "settings.json";
    let bytes = merge_dir(from, to, &|n| !n.eq_ignore_ascii_case(SETTINGS))?;
    let settings = from.join(SETTINGS);
    if settings.is_file() && !to.join(SETTINGS).exists() {
        return Ok(bytes + std::fs::copy(&settings, to.join(SETTINGS))?);
    }
    Ok(bytes)
}

fn merge_dir(from: &Path, to: &Path, keep: &dyn Fn(&std::ffi::OsStr) -> bool) -> std::io::Result<u64> {
    std::fs::create_dir_all(to)?;
    let mut bytes = 0;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if !keep(&entry.file_name()) {
            continue;
        }
        let dest = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            bytes += merge_dir(&entry.path(), &dest, &|_| true)?;
        } else if !dest.exists() {
            bytes += std::fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(bytes)
}

/// Copies `from` into `to` (created), recursively; `keep` decides on each
/// entry of `from` itself (not deeper). Links are left out.
pub fn copy_dir(from: &Path, to: &Path, keep: &dyn Fn(&std::ffi::OsStr) -> bool) -> std::io::Result<u64> {
    std::fs::create_dir_all(to)?;
    let mut bytes = 0;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        let name = entry.file_name();
        if !keep(&name) {
            continue;
        }
        let ty = entry.file_type()?;
        let dest = to.join(&name);
        if ty.is_dir() {
            bytes += copy_dir(&entry.path(), &dest, &|_| true)?;
        } else if ty.is_file() {
            bytes += std::fs::copy(entry.path(), &dest)?;
        }
    }
    Ok(bytes)
}

// ---- Top level -----------------------------------------------------------

pub fn settings_file(config: &Path) -> PathBuf {
    config.join("settings.json")
}

pub fn profiles_file(config: &Path) -> PathBuf {
    config.join("profiles.json")
}

/// The Auracast matrix mixer and its presets (developer mode)
pub fn auracast_mix_file(config: &Path) -> PathBuf {
    config.join("auracast_mix.json")
}

/// The last broadcast started (stream.start_broadcast's parameters, but
/// for the Broadcast_Code: [`auracast_code_file`]): the Auracast form
/// shows it again
pub fn auracast_last_file(config: &Path) -> PathBuf {
    config.join("auracast_last.json")
}

/// The test signal chosen in Developer > Measurements (its text form)
pub fn measure_signal_file(config: &Path) -> PathBuf {
    config.join("measure_signal.txt")
}

/// The TWS matrix mixer (LE Audio to a device), whether it is on, and its
/// presets (developer mode)
pub fn tws_mix_file(config: &Path) -> PathBuf {
    config.join("tws_mix.json")
}

/// A capture started by hand (diagnostics): `hci_<stamp>.pklg` at the top
/// of the folder (in a bundle if it is a masked one)
pub fn capture_file(config: &Path, stamp: &str) -> PathBuf {
    config.join(format!("hci_{stamp}.pklg"))
}

// ---- devices\ ----------------------------------------------------------

/// The known devices and what they offered
pub fn devices_dir(config: &Path) -> PathBuf {
    config.join("devices")
}

pub fn devices_file(config: &Path) -> PathBuf {
    devices_dir(config).join("devices.txt")
}

pub fn le_devices_file(config: &Path) -> PathBuf {
    devices_dir(config).join("le_audio_devices.txt")
}

/// The coordinated sets of the saved LE Audio devices (member addresses)
pub fn le_sets_file(config: &Path) -> PathBuf {
    devices_dir(config).join("le_audio_sets.txt")
}

/// The LC3 presets each LE Audio device allowed at its last stream
pub fn device_le_presets_file(config: &Path) -> PathBuf {
    devices_dir(config).join("device_le_presets.json")
}

pub fn device_codecs_file(config: &Path) -> PathBuf {
    devices_dir(config).join("device_codecs.json")
}

/// The services each classic device listed last (issue #86)
pub fn device_services_file(config: &Path) -> PathBuf {
    devices_dir(config).join("device_services.json")
}

// ---- pairing\ ----------------------------------------------------------

/// The secrets (link keys, LE bonds, CSIP sets): never in a bundle. The
/// key files are encrypted for the Windows user (win_sys::dpapi), except
/// keys_for_windows.json, which the elevated helper reads.
pub fn pairing_dir(config: &Path) -> PathBuf {
    config.join("pairing")
}

pub fn link_keys_file(config: &Path) -> PathBuf {
    pairing_dir(config).join("link_keys.txt")
}

pub fn le_bonds_file(config: &Path) -> PathBuf {
    pairing_dir(config).join("le_audio_bonds.tlv")
}

/// The Broadcast_Code of the last broadcast started, encrypted for the
/// Windows user (the rest of it is in [`auracast_last_file`])
pub fn auracast_code_file(config: &Path) -> PathBuf {
    pairing_dir(config).join("auracast_code.bin")
}

/// The keys a re-pair took out until the device's next connection settled
/// them (Service::repair_pairing), encrypted for the Windows user
pub fn repair_backup_file(config: &Path) -> PathBuf {
    pairing_dir(config).join("repair_backup.txt")
}

/// LE keys taken from Windows until a stack with LE adds them (issue #86)
pub fn windows_le_keys_file(config: &Path) -> PathBuf {
    pairing_dir(config).join("windows_le_keys.txt")
}

/// BlueCaster's link keys for the driver helper to write to Windows when an
/// adapter goes back to it; there only while the helper runs
pub fn keys_for_windows_file(config: &Path) -> PathBuf {
    pairing_dir(config).join("keys_for_windows.json")
}

/// Windows' link keys that BlueCaster's replaced, as they were
pub fn replaced_windows_keys_file(config: &Path) -> PathBuf {
    pairing_dir(config).join("replaced_windows_keys.json")
}

// ---- adapters\ ---------------------------------------------------------

pub fn adapters_dir(config: &Path) -> PathBuf {
    config.join("adapters")
}

pub fn adapter_caps_file(config: &Path) -> PathBuf {
    adapters_dir(config).join("adapter_caps.json")
}

/// Which INFs of the driver store list USB IDs, kept for the first read
/// after Windows started (bt_host::driver_package::set_kept_file): names
/// of Windows' files only, checked against the store when read, safe to
/// delete
pub fn driver_packages_file(config: &Path) -> PathBuf {
    adapters_dir(config).join("driver_packages.json")
}

/// The WinUSB assignment records (`<instance id>.json`), read by the
/// uninstaller too
pub fn driver_records_dir(config: &Path) -> PathBuf {
    adapters_dir(config).join("driver")
}

/// The assignment record of an adapter
pub fn driver_record_file(config: &Path, instance_id: &str) -> PathBuf {
    let safe: String = instance_id.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    driver_records_dir(config).join(format!("{safe}.json"))
}

// ---- firmware\ ---------------------------------------------------------

/// Where the adapters' firmware files live (created)
pub fn firmware_dir(config: &Path) -> PathBuf {
    let dir = config.join("firmware");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

/// Firmware files a version before 2.0.3 left in the settings folder itself
/// (Realtek *_fw.bin / *_config.bin, Broadcom *.hcd, Intel *.sfi / *.ddc)
/// move to [`firmware_dir`]; a file already there is not replaced
pub fn move_loose_firmware(config: &Path) {
    let Ok(entries) = std::fs::read_dir(config) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_ascii_lowercase();
        let firmware = name.ends_with("_fw.bin")
            || name.ends_with("_config.bin")
            || name.ends_with(".hcd")
            || name.ends_with(".sfi")
            || name.ends_with(".ddc");
        if !firmware || !e.path().is_file() {
            continue;
        }
        let to = firmware_dir(config).join(e.file_name());
        if to.exists() {
            continue;
        }
        match std::fs::rename(e.path(), &to) {
            Ok(()) => tracing::info!("firmware file {} moved to {}", e.path().display(), to.display()),
            Err(err) => tracing::warn!("cannot move {} to {}: {err}", e.path().display(), to.display()),
        }
    }
}

// ---- logs\ -------------------------------------------------------------

pub fn log_dir(config: &Path) -> PathBuf {
    config.join("logs")
}

/// One folder per day (local date, "YYYY-MM-DD")
pub fn day_log_dir(config: &Path, day: &str) -> PathBuf {
    log_dir(config).join(day)
}

/// The core's log of a day
pub fn core_log_file(config: &Path, day: &str) -> PathBuf {
    day_log_dir(config, day).join(LogFile::Core.name())
}

/// The window's log of a day
pub fn ui_log_file(config: &Path, day: &str) -> PathBuf {
    day_log_dir(config, day).join(LogFile::Ui.name())
}

/// The elevated driver helper's log of a day (it appends)
pub fn driver_log_file(config: &Path, day: &str) -> PathBuf {
    day_log_dir(config, day).join(LogFile::Driver.name())
}

/// Verbose logging that stays on across a restart
pub fn verbose_file(config: &Path) -> PathBuf {
    log_dir(config).join("verbose.json")
}

/// The HCI flight recorder's files (bt_host::HciCapture::save_recent)
pub fn recorder_dir(config: &Path) -> PathBuf {
    log_dir(config).join("hci")
}

/// The flight recorder written for a diagnostic bundle, deleted once read
pub fn recorder_tmp_file(config: &Path, stamp: &str) -> PathBuf {
    log_dir(config).join(format!("recorder-{stamp}.tmp"))
}

/// Crash reports (win_sys::crash)
pub fn crash_dir(config: &Path) -> PathBuf {
    log_dir(config).join("crash")
}

/// Chip probe reports (crate::probe_report)
pub fn probe_dir(config: &Path) -> PathBuf {
    log_dir(config).join("probe")
}

/// Diagnostic bundles (.zip)
pub fn bundles_dir(config: &Path) -> PathBuf {
    log_dir(config).join("bundles")
}

// ---- backup\ -----------------------------------------------------------

pub fn backup_dir(config: &Path) -> PathBuf {
    config.join("backup")
}

/// The folder as v1 left it (crate::migrate)
pub fn backup_v1_dir(config: &Path) -> PathBuf {
    backup_dir(config).join("v1")
}

/// The small files as 2.0.x left them (before schema 8), to go back to 2.0.x
pub fn backup_v2_dir(config: &Path) -> PathBuf {
    backup_dir(config).join("v2")
}

/// profiles.json before profiles were first folded into one per device
pub fn profiles_backup_file(config: &Path) -> PathBuf {
    backup_dir(config).join("profiles-before-codecs.json")
}

// ---- Day folders of the logs ---------------------------------------------

/// "YYYYMMDD_HHMMSS", local time: file names that sort by time
pub fn local_stamp() -> String {
    let t = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    format!("{:04}{:02}{:02}_{:02}{:02}{:02}", t.year(), u8::from(t.month()), t.day(), t.hour(), t.minute(), t.second())
}

/// "YYYY-MM-DD": a day folder's name
pub fn day_name(date: time::Date) -> String {
    format!("{:04}-{:02}-{:02}", date.year(), u8::from(date.month()), date.day())
}

/// Today's day folder name, local time
pub fn today() -> String {
    day_name(time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc()).date())
}

/// "YYYY-MM-DD"
pub fn is_day_name(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 10 && b.iter().enumerate().all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() })
}

/// The day folders beyond the newest `keep` (at least one stays), oldest
/// first
pub fn expired_day_dirs(logs: &Path, keep: usize) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(logs) else { return Vec::new() };
    let mut days: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter(|n| is_day_name(n))
        .collect();
    days.sort();
    let n = days.len().saturating_sub(keep.max(1));
    days[..n].iter().map(|d| logs.join(d)).collect()
}

/// Deletes the day folders beyond the newest `keep`; how many went
pub fn prune_day_dirs(logs: &Path, keep: usize) -> usize {
    expired_day_dirs(logs, keep).iter().filter(|p| std::fs::remove_dir_all(p).is_ok()).count()
}

/// The log files of a day folder
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFile {
    Core,
    Ui,
    Driver,
}

impl LogFile {
    pub fn name(self) -> &'static str {
        match self {
            LogFile::Core => "core.log",
            LogFile::Ui => "ui.log",
            LogFile::Driver => "driver.log",
        }
    }
}

/// A process' log file in today's folder (`logs\<YYYY-MM-DD>\core.log`),
/// opened again in the next day's folder after local midnight (the day of
/// `offset`, read once at start as the timestamps'), the folder created on
/// demand (the window may start before the core). At each new day, the
/// day folders beyond the newest `keep()` are deleted.
pub struct DayLogFile {
    config: PathBuf,
    which: LogFile,
    offset: time::UtcOffset,
    keep: fn() -> usize,
    day: Option<time::Date>,
    file: Option<std::fs::File>,
}

impl DayLogFile {
    pub fn new(config: &Path, which: LogFile, offset: time::UtcOffset, keep: fn() -> usize) -> DayLogFile {
        DayLogFile { config: config.to_path_buf(), which, offset, keep, day: None, file: None }
    }

    fn today(&self) -> time::Date {
        time::OffsetDateTime::now_utc().to_offset(self.offset).date()
    }

    /// Opens the file of `day` (and prunes) unless it is open already
    fn open(&mut self, day: time::Date) -> std::io::Result<&mut std::fs::File> {
        if self.day != Some(day) || self.file.is_none() {
            self.file = None;
            let dir = day_log_dir(&self.config, &day_name(day));
            std::fs::create_dir_all(&dir)?;
            let file = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(self.which.name()))?;
            self.file = Some(file);
            if self.day != Some(day) {
                self.day = Some(day);
                prune_day_dirs(&log_dir(&self.config), (self.keep)());
            }
        }
        Ok(self.file.as_mut().expect("opened above"))
    }

    /// The file it writes to now (None before the first line)
    pub fn path(&self) -> Option<PathBuf> {
        self.day.map(|d| day_log_dir(&self.config, &day_name(d)).join(self.which.name()))
    }
}

impl std::io::Write for DayLogFile {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let day = self.today();
        self.open(day)?.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match &mut self.file {
            Some(f) => f.flush(),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(name: &str) -> TempDir {
            let d = std::env::temp_dir().join(format!("bluecaster-paths-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            TempDir(d)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn loose_firmware_moves_into_its_folder_once() {
        let t = TempDir::new("fw");
        let dir = &t.0;
        std::fs::write(dir.join("rtl8761bu_fw.bin"), [1u8]).unwrap();
        std::fs::write(dir.join("rtl8761bu_config.bin"), [2u8]).unwrap();
        std::fs::write(dir.join("profiles.json"), "{}").unwrap();
        move_loose_firmware(dir);
        assert_eq!(std::fs::read(dir.join("firmware").join("rtl8761bu_fw.bin")).unwrap(), [1]);
        assert!(dir.join("firmware").join("rtl8761bu_config.bin").is_file());
        assert!(!dir.join("rtl8761bu_fw.bin").exists());
        assert!(dir.join("profiles.json").is_file());
        // A file that is there already stays; the loose one is left alone
        std::fs::write(dir.join("rtl8761bu_fw.bin"), [9u8]).unwrap();
        move_loose_firmware(dir);
        assert_eq!(std::fs::read(dir.join("firmware").join("rtl8761bu_fw.bin")).unwrap(), [1]);
    }

    #[test]
    fn the_layout() {
        let c = Path::new(r"C:\cfg");
        assert_eq!(devices_file(c), Path::new(r"C:\cfg\devices\devices.txt"));
        assert_eq!(le_devices_file(c), Path::new(r"C:\cfg\devices\le_audio_devices.txt"));
        assert_eq!(device_codecs_file(c), Path::new(r"C:\cfg\devices\device_codecs.json"));
        assert_eq!(device_services_file(c), Path::new(r"C:\cfg\devices\device_services.json"));
        assert_eq!(link_keys_file(c), Path::new(r"C:\cfg\pairing\link_keys.txt"));
        assert_eq!(le_bonds_file(c), Path::new(r"C:\cfg\pairing\le_audio_bonds.tlv"));
        assert_eq!(adapter_caps_file(c), Path::new(r"C:\cfg\adapters\adapter_caps.json"));
        assert_eq!(
            driver_record_file(c, r"USB\VID_0BDA&PID_A729\1"),
            Path::new(r"C:\cfg\adapters\driver\USB_VID_0BDA_PID_A729_1.json")
        );
        assert_eq!(core_log_file(c, "2026-10-27"), Path::new(r"C:\cfg\logs\2026-10-27\core.log"));
        assert_eq!(ui_log_file(c, "2026-10-27"), Path::new(r"C:\cfg\logs\2026-10-27\ui.log"));
        assert_eq!(driver_log_file(c, "2026-10-27"), Path::new(r"C:\cfg\logs\2026-10-27\driver.log"));
        assert_eq!(verbose_file(c), Path::new(r"C:\cfg\logs\verbose.json"));
        assert_eq!(backup_v1_dir(c), Path::new(r"C:\cfg\backup\v1"));
        assert_eq!(backup_v2_dir(c), Path::new(r"C:\cfg\backup\v2"));
        assert_eq!(profiles_backup_file(c), Path::new(r"C:\cfg\backup\profiles-before-codecs.json"));
        assert!(is_day_name("2026-10-27") && !is_day_name("2026-10-2x") && !is_day_name("hci"));
        assert_eq!(day_name(time::Date::from_calendar_date(2026, time::Month::January, 5).unwrap()), "2026-01-05");
    }

    #[test]
    fn the_old_folder_is_renamed_once() {
        let t = TempDir::new("rename");
        let (old, new) = (t.0.join("A2DPWB"), t.0.join("BlueCaster"));
        std::fs::create_dir_all(old.join("logs").join("hci")).unwrap();
        std::fs::write(old.join("settings.json"), "{}").unwrap();
        std::fs::write(old.join("logs").join("hci").join("hci-1.pklg"), "x").unwrap();
        let note = move_old_folder(&old, &new).unwrap();
        assert!(note.contains("renamed"), "{note}");
        assert!(!old.exists());
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), "{}");
        assert!(new.join("logs").join("hci").join("hci-1.pklg").is_file());
        // Once: a new folder with its own settings is never replaced, an old
        // one coming back stays beside it
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("settings.json"), "old").unwrap();
        let note = move_old_folder(&old, &new).unwrap();
        assert!(note.contains("left in place"), "{note}");
        assert!(old.join("settings.json").is_file());
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), "{}");
        // Nothing to move
        assert_eq!(move_old_folder(&t.0.join("none"), &t.0.join("other")), None);
        assert!(!t.0.join("other").exists());
    }

    #[test]
    fn the_old_folder_is_merged_into_a_new_one_without_settings() {
        // The window made the new folder for its log before the 2.0.x core
        // had exited; the core then finds both
        let t = TempDir::new("merge");
        let (old, new) = (t.0.join("A2DPWB"), t.0.join("BlueCaster"));
        std::fs::create_dir_all(old.join("logs")).unwrap();
        std::fs::create_dir_all(new.join("logs").join("2026-11-06")).unwrap();
        std::fs::write(old.join("settings.json"), "{}").unwrap();
        std::fs::write(old.join("link_keys.txt"), "keys").unwrap();
        std::fs::write(old.join("logs").join("a2dpwb-core.2026-11-05.log"), "old log").unwrap();
        std::fs::write(new.join("logs").join("2026-11-06").join("ui.log"), "new log").unwrap();
        let note = move_old_folder(&old, &new).unwrap();
        assert!(note.contains("merged") && note.contains("deleted"), "{note}");
        assert!(!old.exists());
        assert_eq!(std::fs::read_to_string(new.join("settings.json")).unwrap(), "{}");
        assert_eq!(std::fs::read_to_string(new.join("link_keys.txt")).unwrap(), "keys");
        assert!(new.join("logs").join("a2dpwb-core.2026-11-05.log").is_file());
        assert_eq!(std::fs::read_to_string(new.join("logs").join("2026-11-06").join("ui.log")).unwrap(), "new log");
        // A file the new folder has already is kept
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("link_keys.txt"), "other keys").unwrap();
        std::fs::remove_file(new.join("settings.json")).unwrap();
        move_old_folder(&old, &new).unwrap();
        assert_eq!(std::fs::read_to_string(new.join("link_keys.txt")).unwrap(), "keys");
    }

    #[test]
    fn the_old_folder_is_copied_when_renaming_fails() {
        let t = TempDir::new("copy");
        let (old, new) = (t.0.join("A2DPWB"), t.0.join("BlueCaster"));
        std::fs::create_dir_all(old.join("driver")).unwrap();
        std::fs::write(old.join("link_keys.txt"), "keys").unwrap();
        std::fs::write(old.join("driver").join("a.json"), "{}").unwrap();
        let (bytes, deleted) = copy_folder(&old, &new).unwrap().unwrap();
        assert_eq!(bytes, 6);
        assert!(deleted.is_ok() && !old.exists());
        assert_eq!(std::fs::read_to_string(new.join("link_keys.txt")).unwrap(), "keys");
        assert!(new.join("driver").join("a.json").is_file());
        // The copy's own folder is gone
        let left: Vec<String> =
            std::fs::read_dir(&t.0).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert_eq!(left, ["BlueCaster"]);
        // Another process made the new folder first: this copy goes
        std::fs::create_dir_all(old.join("x")).unwrap();
        std::fs::write(new.join("x"), "a file where the copy's folder would go").unwrap();
        // (renaming the copy onto an existing folder fails)
        assert!(copy_folder(&old, &new).unwrap().is_none());
        assert!(old.exists());
        // The copy helper itself, with an entry left out at the top
        let to = t.0.join("copy-of-new");
        let bytes = copy_dir(&new, &to, &|n| n != "driver" && n != "x").unwrap();
        assert_eq!(bytes, 4);
        assert!(to.join("link_keys.txt").is_file() && !to.join("driver").exists());
    }

    #[test]
    fn day_log_writes_into_todays_folder_and_prunes_old_days() {
        let t = TempDir::new("daylog");
        let logs = log_dir(&t.0);
        for d in ["2000-01-01", "2000-01-02", "2000-01-03", "2000-01-04"] {
            std::fs::create_dir_all(logs.join(d)).unwrap();
            std::fs::write(logs.join(d).join("core.log"), "old").unwrap();
        }
        std::fs::create_dir_all(logs.join("hci")).unwrap();
        std::fs::create_dir_all(logs.join("crash")).unwrap();
        let mut f = DayLogFile::new(&t.0, LogFile::Core, time::UtcOffset::UTC, || 3);
        assert_eq!(f.path(), None);
        f.write_all(b"one\n").unwrap();
        f.write_all(b"two\n").unwrap();
        f.flush().unwrap();
        let today = day_name(time::OffsetDateTime::now_utc().date());
        assert_eq!(f.path().unwrap(), core_log_file(&t.0, &today));
        assert_eq!(std::fs::read_to_string(core_log_file(&t.0, &today)).unwrap(), "one\ntwo\n");
        // Today's and the newest two before it stay; other folders are not days
        let mut left: Vec<String> =
            std::fs::read_dir(&logs).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        assert_eq!(left, ["2000-01-03", "2000-01-04", today.as_str(), "crash", "hci"]);
        // The window's file in the same folder, appended to
        drop(f);
        let mut ui = DayLogFile::new(&t.0, LogFile::Ui, time::UtcOffset::UTC, || 365);
        ui.write_all(b"ui\n").unwrap();
        assert!(ui_log_file(&t.0, &today).is_file());
        assert!(core_log_file(&t.0, &today).is_file());
        assert_eq!(prune_day_dirs(&logs, 0), 2);
        assert!(core_log_file(&t.0, &today).is_file());
    }
}
