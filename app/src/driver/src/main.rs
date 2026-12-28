//! bluecaster-driver.exe: puts a USB Bluetooth adapter on Windows' WinUSB driver
//! and back (win-sys::driver), for the core service and the UI.
//!
//! ```text
//! bluecaster-driver list [--all] [--out <file>]
//! bluecaster-driver state <instance-id> [--out <file>]
//! bluecaster-driver assign <instance-id> [--out <file>]
//! bluecaster-driver restore <instance-id> [--previous <json> | --previous @<file>] [--keys <file>] [--remove-package <inf>]... [--out <file>]
//! bluecaster-driver restore --records <dir> [--unrecorded] [--out <file>]
//! bluecaster-driver unrecorded --records <dir> [--out <file>]
//! bluecaster-driver repair <instance-id> --action enable|restart [--out <file>]
//! bluecaster-driver move <instance-id> --function <instance-id> [--remove-package <inf>]... [--out <file>]
//! bluecaster-driver remove-packages <instance-id> --remove-package <inf>... [--out <file>]
//! bluecaster-driver windows-keys <radio-address> [--out <file>]
//! bluecaster-driver remove-cable <setup> [--hifi] [--out <file>]
//! ```
//!
//! The result is one JSON object on stdout (and in `--out`), logs go to
//! stderr (and to the file of `--log <file>`, at debug level with
//! `--verbose`: every command takes both), nothing is asked interactively. `assign` and `restore` need
//! administrator rights; `list` and `state` do not.
//!
//! `windows-keys` reads the link keys and LE keys Windows' Bluetooth keeps for the radio
//! with that address (win-sys::bt_keys), for the core to take over the
//! devices paired with it. It needs administrator rights too; the keys go to
//! stdout and `--out` only, never to the log.
//!
//! `restore --keys <file>` first writes BlueCaster's link keys from that file
//! (`{"radio": "<address>", "keys": [{"address", "key"}]}`) to Windows,
//! for the devices Windows paired with that radio too, while the adapter is
//! still on WinUSB: Windows' Bluetooth reads them when the radio starts, so
//! those devices connect in Windows without pairing again. The keys Windows
//! had are given back as `replaced_keys` (stdout and `--out` only). With
//! `le_keys` in the file (as `windows-keys` prints them; developer mode
//! only) the LE keys of the devices Windows keeps LE keys of are written
//! too, Windows' old ones given back as `replaced_le_keys`. Each value
//! written is read back (`keys_verified`, `le_verified`); the log gets
//! numbers only.
//!
//! Elevation: the exe has no manifest asking for administrator rights, so
//! `list` and `state` run without a UAC prompt. The caller starts `assign`
//! and `restore` with win-sys::elevation::run_elevated (ShellExecuteEx
//! "runas"). An elevated process started that way has no stdout the caller
//! can read, hence `--out <file>`: the caller names a file and reads the
//! JSON from it after the exit code. Run unelevated, `assign` and `restore`
//! stop at once with exit code 3.
//!
//! `assign` prints the driver the adapter had before as `previous`; the
//! caller keeps it and passes it back to `restore --previous` (the whole
//! `assign` result is accepted too), which then reports whether the same
//! driver came back.
//!
//! `restore --records <dir>` restores every adapter that has an assignment
//! record in `<dir>` (the core keeps them in `<settings>\driver\`, one
//! `assign` result per adapter) and deletes the records of the adapters
//! given back. The uninstaller uses it: one UAC prompt for all adapters.
//! With `--unrecorded` it also gives back the Bluetooth adapters on WinUSB
//! that have no record (put there by Zadig, v1 or by hand): Windows chooses
//! their driver. `unrecorded --records <dir>` lists those without a UAC
//! prompt (exit code 4 when there is none), for the uninstaller to offer it
//! (issue #86).
//!
//! `repair` brings up an adapter that does not run without a restart of
//! Windows (win-sys::driver::repair): `enable` enables a disabled one,
//! `restart` restarts it, has Windows retry its installation and resets
//! its USB port, each once, until it runs; the driver stays as it is. Exit
//! code 5 when it still does not run. `move` gives WinUSB to a composite
//! adapter whose function (`--function`, one of its `MI_xx` children) has
//! it instead: the function goes back to Windows' driver, then the adapter
//! is assigned as by `assign`, whose result (`assign`) the caller keeps as
//! its record (issue #674). Both need administrator rights.
//!
//! `remove-packages` removes driver packages a tool generated for the
//! adapter (Zadig's WinUSB package: `oemNN.inf`, win-sys::generated_package)
//! from the driver store, which gives the adapter (or its function) back to
//! the best driver left. The helper checks each named package itself before
//! anything changes: an installed third-party INF, generated for this
//! adapter's USB ID alone, used by no present device but the adapter and
//! its functions; one refusal stops the whole command (exit code 1, error
//! kind "package_refused" with "package" and "reason"). Windows' own INFs
//! are never candidates, and no removal is forced. `restore` and `move` take
//! the same `--remove-package` and remove first (after the keys are written),
//! so the restored or moved driver is not outranked again. Each result lists
//! the packages with "removed" (exit code 5 when one stayed). Administrator
//! rights needed.
//!
//! `remove-cable` runs VB-Audio's own setup of VB-CABLE (or, with `--hifi`,
//! of the Hi-Fi Cable) to remove it, without a window, then has Windows scan
//! for hardware changes, which takes the removed output out of Windows'
//! lists without a restart (issue #86). The scan needs administrator rights
//! too, so both run in this one elevated step: one UAC prompt. The Hi-Fi
//! Cable goes with the setup of the package it came in when that is there
//! (ASIO Bridge goes too, as from Windows' installed apps); its own setup,
//! run as that package runs it, leaves the Hi-Fi Cable's own entry in
//! Windows' installed apps: taken out here once the driver has gone (issue
//! #86).
//!
//! A GUI-subsystem program, so that no console window flashes up when the
//! core or the uninstaller starts it (issue #86: SW_HIDE alone does not
//! hide it where Windows Terminal is the default console). Started from a
//! shell, it attaches to that shell's console for its output; redirected
//! output works either way.

#![cfg_attr(test, allow(clippy::disallowed_methods))]
#![cfg_attr(not(test), windows_subsystem = "windows")]
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use win_sys::controller_policy::{AdapterPin, TakeoverPolicy, classify_vid_pid};
use win_sys::device_health::{DevNodeStatus, RepairGoal, RepairStep, UsbFunction};
use win_sys::driver::{
    self, AssignOptions, DirtyJournalOutcome, DriverError, DriverInfo, DriverRecord, DriverState, RestoreOptions,
};
use win_sys::driver_journal::DriverJournal;
use win_sys::usb_adapters::{self, UsbDevice};

/// Exit codes, also in the JSON as "exit_code"
mod exit {
    pub const OK: u8 = 0;
    /// The operation failed (details in "error")
    pub const FAILED: u8 = 1;
    /// Bad command line
    pub const USAGE: u8 = 2;
    /// assign / restore without administrator rights
    pub const NOT_ELEVATED: u8 = 3;
    /// No such device, or not a USB device
    pub const NO_DEVICE: u8 = 4;
    /// Done, but the result is not what was asked for: after assign the
    /// adapter is not on WinUSB, after restore it did not come back or has
    /// another driver than the recorded one
    pub const UNVERIFIED: u8 = 5;
}

const USAGE: &str = "usage:
  bluecaster-driver list [--all] [--out <file> | --out-pipe <pipe>]
  bluecaster-driver state <instance-id> [--out <file> | --out-pipe <pipe>]
  bluecaster-driver verify-adapter [instance-id] [--pin <file>] [--out <file> | --out-pipe <pipe>]
  bluecaster-driver assign <instance-id> [--journal <file>] [--pin <file>] [--allow-untested] [--allow-experimental] [--force-unsupported] [--skip-recovery-check] [--out <file> | --out-pipe <pipe>]
  bluecaster-driver restore <instance-id> [--previous <json> | --previous @<file>] [--keys-pipe <pipe>] [--journal <file>] [--pin <file>] [--remove-package <inf>]... [--out <file> | --out-pipe <pipe>]
  bluecaster-driver restore --records <dir> [--unrecorded] [--out <file> | --out-pipe <pipe>]
  bluecaster-driver restore-dirty [--journal <file>] [--dry-run] [--out <file> | --out-pipe <pipe>]
  bluecaster-driver unrecorded --records <dir> [--out <file> | --out-pipe <pipe>]
  bluecaster-driver repair <instance-id> --action enable|restart [--out <file> | --out-pipe <pipe>]
  bluecaster-driver move <instance-id> --function <instance-id> [--remove-package <inf>]... [--out <file> | --out-pipe <pipe>]
  bluecaster-driver remove-packages <instance-id> --remove-package <inf>... [--out <file> | --out-pipe <pipe>]
  bluecaster-driver windows-keys <radio-address> [--out-pipe <pipe>]
  bluecaster-driver export-windows-keys <radio-address> --data-dir <dir> [--out <file> | --out-pipe <pipe>]
  bluecaster-driver write-windows-keys <instance-id> --keys-pipe <pipe> [--out <file> | --out-pipe <pipe>]
  bluecaster-driver remove-cable <setup> [--hifi] [--out <file> | --out-pipe <pipe>]
  bluecaster-driver broker-service
  bluecaster-driver broker-pipe [--pipe <name>]
every command: [--log <file>] [--verbose]";

#[derive(Debug, PartialEq)]
enum Command {
    List {
        all: bool,
    },
    State {
        instance_id: String,
    },
    VerifyAdapter {
        instance_id: Option<String>,
        pin: Option<PathBuf>,
    },
    Assign {
        instance_id: String,
        journal: Option<PathBuf>,
        pin: Option<PathBuf>,
        allow_untested: bool,
        allow_experimental: bool,
        force_unsupported: bool,
        skip_recovery_check: bool,
    },
    Restore {
        instance_id: String,
        previous: Option<String>,
        keys: Option<PathBuf>,
        keys_pipe: Option<String>,
        journal: Option<PathBuf>,
        pin: Option<PathBuf>,
        packages: Vec<String>,
    },
    RestoreDirty {
        journal: Option<PathBuf>,
        dry_run: bool,
    },
    RestoreRecords {
        dir: PathBuf,
        unrecorded: bool,
    },
    Unrecorded {
        dir: PathBuf,
    },
    Repair {
        instance_id: String,
        goal: RepairGoal,
    },
    Move {
        instance_id: String,
        function: String,
        packages: Vec<String>,
    },
    RemovePackages {
        instance_id: String,
        packages: Vec<String>,
    },
    WindowsKeys {
        radio: [u8; 6],
    },
    ExportWindowsKeys {
        radio: [u8; 6],
        data_dir: PathBuf,
    },
    WriteWindowsKeys {
        instance_id: String,
        keys_pipe: String,
    },
    RemoveCable {
        setup: PathBuf,
        hifi: bool,
    },
    BrokerService,
    BrokerPipe {
        pipe: Option<String>,
    },
}

#[derive(Debug, PartialEq)]
struct Args {
    command: Command,
    out: Option<PathBuf>,
    out_pipe: Option<String>,
}

/// A log file this big is moved to `<name>.old` before the next run writes
/// to it
const LOG_ROTATE_BYTES: u64 = 1024 * 1024;

/// `--log <file>` (append the log to it as well) and `--verbose` (debug
/// level): the core passes them so that the elevated run's log ends up in
/// its logs folder. They are taken out before the command is parsed.
fn log_args(argv: Vec<String>) -> (Option<PathBuf>, bool, Vec<String>) {
    let (mut log, mut verbose, mut rest) = (None, false, Vec::new());
    let mut it = argv.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--log" => log = it.next().map(PathBuf::from),
            "--verbose" => verbose = true,
            _ => rest.push(a),
        }
    }
    (log, verbose, rest)
}

fn init_logging(log: Option<&std::path::Path>, verbose: bool) {
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    let level = if verbose { "debug" } else { "info" };
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(level));
    let file = log.and_then(|path| {
        let is_reparse = win_sys::fs::is_reparse_point(path).unwrap_or(true);
        if !is_reparse && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() > LOG_ROTATE_BYTES) {
            let old = path.with_extension("log.old");
            if !win_sys::fs::is_reparse_point(&old).unwrap_or(true) {
                let _ = std::fs::rename(path, old);
            }
        }
        match win_sys::fs::open_append_no_reparse(path) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("warning: refusing to open log file {}: {e}", path.display());
                None
            }
        }
    });
    let file_layer =
        file.map(|f| tracing_subscriber::fmt::layer().with_writer(std::sync::Mutex::new(f)).with_ansi(false));
    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr).with_ansi(false))
        .with(file_layer)
        .try_init();
}

fn main() -> ExitCode {
    // Started from a shell: the output goes to its console
    win_sys::console::attach_parent();
    if win_sys::cpu::check_x86_64_v3_or_report(false).is_err() {
        return ExitCode::from(exit::FAILED);
    }
    let (log, verbose, argv) = log_args(std::env::args().skip(1).collect());
    init_logging(log.as_deref(), verbose);
    tracing::info!(
        "bluecaster-driver {} ({}), elevated {}: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        win_sys::elevation::is_elevated(),
        // The command and the option names: no address or path in the log
        argv.iter()
            .enumerate()
            .filter(|(i, a)| *i == 0 || a.starts_with("--"))
            .map(|(_, a)| a.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    );

    let (code, result, out, out_pipe, is_secret_output) = match parse_args(&argv) {
        Ok(args) => {
            let secret = matches!(args.command, Command::WindowsKeys { .. });
            if secret && args.out.is_some() {
                let msg = "refusing to write plaintext Bluetooth keys to --out file; use --out-pipe or export-windows-keys --data-dir";
                eprintln!("{msg}");
                (exit::USAGE, error_json("plaintext_key_refused", msg), None, None, false)
            } else {
                let (code, result) = run(&args.command);
                (code, result, args.out, args.out_pipe, secret)
            }
        }
        Err(message) => {
            eprintln!("{message}\n{USAGE}");
            (exit::USAGE, error_json("usage", &message), None, None, false)
        }
    };
    let mut result = result;
    result["exit_code"] = json!(code);
    let text = serde_json::to_string_pretty(&result).unwrap_or_else(|_| "{}".into());
    // Link keys are secrets: the log gets their number only
    tracing::info!("exit {code}: {}", without_keys(&result));
    let mut exit_code = code;
    if let Some(pipe_name) = out_pipe {
        if let Err(e) = win_sys::secret_pipe::write_pipe(&pipe_name, text.as_bytes()) {
            eprintln!("could not write to output pipe: {e}");
            exit_code = exit::FAILED;
        } else if !is_secret_output {
            println!("{text}");
        }
    } else {
        println!("{text}");
    }
    if exit_code == code
        && let Some(path) = out
        && let Err(e) = win_sys::fs::write_atomic_str(&path, &text)
    {
        eprintln!("could not write {}: {e}", path.display());
        exit_code = exit::FAILED;
    }
    if is_secret_output {
        let mut bytes = text.into_bytes();
        win_sys::secret_pipe::zeroize_bytes(&mut bytes);
    }
    ExitCode::from(exit_code)
}

fn parse_args(argv: &[String]) -> Result<Args, String> {
    let mut positional = Vec::new();
    let mut out = None;
    let mut out_pipe = None;
    let mut previous = None;
    let mut records = None;
    let mut keys = None;
    let mut keys_pipe = None;
    let mut journal = None;
    let mut pin = None;
    let mut data_dir = None;
    let mut pipe = None;
    let mut action = None;
    let mut function = None;
    let mut packages: Vec<String> = Vec::new();
    let mut all = false;
    let mut unrecorded = false;
    let mut hifi = false;
    let mut allow_untested = false;
    let mut allow_experimental = false;
    let mut force_unsupported = false;
    let mut skip_recovery_check = false;
    let mut dry_run = false;
    let mut it = argv.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--out" => out = Some(PathBuf::from(it.next().ok_or("--out needs a file")?)),
            "--out-pipe" => out_pipe = Some(it.next().ok_or("--out-pipe needs a pipe name")?.clone()),
            "--previous" => previous = Some(it.next().ok_or("--previous needs a value")?.clone()),
            "--records" => records = Some(PathBuf::from(it.next().ok_or("--records needs a folder")?)),
            "--keys" => keys = Some(PathBuf::from(it.next().ok_or("--keys needs a file")?)),
            "--keys-pipe" => keys_pipe = Some(it.next().ok_or("--keys-pipe needs a pipe name")?.clone()),
            "--journal" => journal = Some(PathBuf::from(it.next().ok_or("--journal needs a file")?)),
            "--pin" => pin = Some(PathBuf::from(it.next().ok_or("--pin needs a file")?)),
            "--data-dir" => data_dir = Some(PathBuf::from(it.next().ok_or("--data-dir needs a folder")?)),
            "--pipe" => pipe = Some(it.next().ok_or("--pipe needs a pipe name")?.clone()),
            "--action" => action = Some(it.next().ok_or("--action needs enable or restart")?.clone()),
            "--function" => function = Some(it.next().ok_or("--function needs an instance ID")?.clone()),
            "--remove-package" => packages.push(it.next().ok_or("--remove-package needs an INF name")?.clone()),
            "--all" => all = true,
            "--unrecorded" => unrecorded = true,
            "--hifi" => hifi = true,
            "--allow-untested" => allow_untested = true,
            "--allow-experimental" => allow_experimental = true,
            "--force-unsupported" => force_unsupported = true,
            "--skip-recovery-check" => skip_recovery_check = true,
            "--dry-run" => dry_run = true,
            s if s.starts_with("--") => return Err(format!("unknown option {s}")),
            s => positional.push(s.to_string()),
        }
    }
    let mut positional = positional.into_iter();
    let command = positional.next().ok_or("no command")?;
    let mut instance_id = || positional.next().ok_or(format!("{command} needs an instance ID"));
    let command = match command.as_str() {
        "list" => Command::List { all },
        "state" => Command::State { instance_id: instance_id()? },
        "verify-adapter" | "verify-ax200" => Command::VerifyAdapter { instance_id: positional.next(), pin: pin.take() },
        "assign" => Command::Assign {
            instance_id: instance_id()?,
            journal: journal.take(),
            pin: pin.take(),
            allow_untested: std::mem::take(&mut allow_untested),
            allow_experimental: std::mem::take(&mut allow_experimental),
            force_unsupported: std::mem::take(&mut force_unsupported),
            skip_recovery_check: std::mem::take(&mut skip_recovery_check),
        },
        "restore-dirty" => Command::RestoreDirty { journal: journal.take(), dry_run: std::mem::take(&mut dry_run) },
        "restore" if previous.is_none() && keys.is_none() && keys_pipe.is_none() && records.is_some() => {
            let dir = records.take().unwrap_or_default();
            Command::RestoreRecords { dir, unrecorded: std::mem::take(&mut unrecorded) }
        }
        "unrecorded" => Command::Unrecorded { dir: records.take().ok_or("unrecorded needs --records <dir>")? },
        "restore" => Command::Restore {
            instance_id: instance_id()?,
            previous: previous.take(),
            keys: keys.take(),
            keys_pipe: keys_pipe.take(),
            journal: journal.take(),
            pin: pin.take(),
            packages: std::mem::take(&mut packages),
        },
        "repair" => {
            let instance_id = instance_id()?;
            let a = action.take().ok_or("repair needs --action enable|restart")?;
            Command::Repair { instance_id, goal: RepairGoal::parse(&a).ok_or(format!("unknown action {a}"))? }
        }
        "move" => {
            let instance_id = instance_id()?;
            Command::Move {
                instance_id,
                function: function.take().ok_or("move needs --function <instance-id>")?,
                packages: std::mem::take(&mut packages),
            }
        }
        "remove-packages" => {
            let instance_id = instance_id()?;
            if packages.is_empty() {
                return Err("remove-packages needs --remove-package <inf>".into());
            }
            Command::RemovePackages { instance_id, packages: std::mem::take(&mut packages) }
        }
        "windows-keys" => {
            let a = positional.next().ok_or("windows-keys needs the radio's address")?;
            Command::WindowsKeys { radio: parse_address(&a).ok_or(format!("bad address {a}"))? }
        }
        "export-windows-keys" => {
            let a = positional.next().ok_or("export-windows-keys needs the radio's address")?;
            let dir = data_dir.take().ok_or("export-windows-keys needs --data-dir <dir>")?;
            Command::ExportWindowsKeys { radio: parse_address(&a).ok_or(format!("bad address {a}"))?, data_dir: dir }
        }
        "write-windows-keys" => {
            let id = instance_id()?;
            let pipe_name = keys_pipe.take().ok_or("write-windows-keys needs --keys-pipe <pipe>")?;
            Command::WriteWindowsKeys { instance_id: id, keys_pipe: pipe_name }
        }
        "remove-cable" => {
            let setup = positional.next().ok_or("remove-cable needs VB-Audio's setup")?;
            Command::RemoveCable { setup: PathBuf::from(setup), hifi: std::mem::take(&mut hifi) }
        }
        "broker-service" => Command::BrokerService,
        "broker-pipe" => Command::BrokerPipe { pipe: pipe.take() },
        other => return Err(format!("unknown command {other}")),
    };
    if let Some(extra) = positional.next() {
        return Err(format!("unexpected argument {extra}"));
    }
    if previous.is_some() {
        return Err("--previous is for restore only".into());
    }
    if keys.is_some() || keys_pipe.is_some() {
        return Err("--keys / --keys-pipe is for restore or write-windows-keys of one adapter only".into());
    }
    if journal.is_some() {
        return Err("--journal is for assign, restore, and restore-dirty only".into());
    }
    if pin.is_some() {
        return Err("--pin is for assign, restore, and verify-adapter only".into());
    }
    if data_dir.is_some() {
        return Err("--data-dir is for export-windows-keys only".into());
    }
    if pipe.is_some() {
        return Err("--pipe is for broker-pipe only".into());
    }
    if allow_untested || allow_experimental || force_unsupported || skip_recovery_check {
        return Err(
            "--allow-untested / --allow-experimental / --force-unsupported / --skip-recovery-check is for assign only"
                .into(),
        );
    }
    if dry_run {
        return Err("--dry-run is for restore-dirty only".into());
    }
    if records.is_some() {
        return Err("--records is for restore without an instance ID or --previous only".into());
    }
    if unrecorded {
        return Err("--unrecorded is for restore --records only".into());
    }
    if hifi {
        return Err("--hifi is for remove-cable only".into());
    }
    if action.is_some() {
        return Err("--action is for repair only".into());
    }
    if function.is_some() {
        return Err("--function is for move only".into());
    }
    if !packages.is_empty() {
        return Err("--remove-package is for restore of one adapter, move and remove-packages only".into());
    }
    Ok(Args { command, out, out_pipe })
}

fn run(command: &Command) -> (u8, Value) {
    match command {
        Command::List { all } => list(*all),
        Command::State { instance_id } => match driver::driver_state(instance_id) {
            Ok(state) => (exit::OK, json!({ "ok": true, "command": "state", "state": StateJson::from(&state) })),
            Err(e) => driver_error("state", &e),
        },
        Command::VerifyAdapter { instance_id, pin } => verify_adapter(instance_id.as_deref(), pin.as_deref()),
        Command::Assign {
            instance_id,
            journal,
            pin,
            allow_untested,
            allow_experimental,
            force_unsupported,
            skip_recovery_check,
        } => assign(
            instance_id,
            journal.as_deref(),
            pin.as_deref(),
            *allow_untested,
            *allow_experimental,
            *force_unsupported,
            *skip_recovery_check,
        ),
        Command::Restore { instance_id, previous, keys, keys_pipe, journal, pin, packages } => restore(
            instance_id,
            previous.as_deref(),
            keys.as_deref(),
            keys_pipe.as_deref(),
            journal.as_deref(),
            pin.as_deref(),
            packages,
        ),
        Command::RestoreDirty { journal, dry_run } => restore_dirty(journal.as_deref(), *dry_run),
        Command::RestoreRecords { dir, unrecorded } => restore_records(dir, *unrecorded),
        Command::Unrecorded { dir } => list_unrecorded(dir),
        Command::Repair { instance_id, goal } => repair(instance_id, *goal),
        Command::Move { instance_id, function, packages } => move_to_device(instance_id, function, packages),
        Command::RemovePackages { instance_id, packages } => remove_packages(instance_id, packages),
        Command::WindowsKeys { radio } => windows_keys(radio),
        Command::ExportWindowsKeys { radio, data_dir } => export_windows_keys(radio, data_dir),
        Command::WriteWindowsKeys { instance_id, keys_pipe } => write_windows_keys_cmd(instance_id, keys_pipe),
        Command::RemoveCable { setup, hifi } => remove_cable(setup, *hifi),
        Command::BrokerService => run_broker_service(),
        Command::BrokerPipe { pipe } => run_broker_pipe(pipe.as_deref()),
    }
}

/// Resolves server-side `%ProgramData%\BlueCaster\` paths strictly inside
/// `LocalSystem` with reparse-point AND trusted owner SID verification (`S-1-5-18`
/// or `S-1-5-32-544`, NEVER trusting client paths or user-owned directories).
fn server_recovery_paths() -> Result<(PathBuf, PathBuf), String> {
    let dir = win_sys::driver_journal::system_recovery_dir()
        .ok_or_else(|| "cannot resolve ACL-hardened %ProgramData%\\BlueCaster\\ directory".to_string())?;
    win_sys::fs::verify_trusted_owner_no_reparse(&dir)
        .map_err(|e| format!("refusing untrusted recovery directory {}: {e}", dir.display()))?;
    Ok((
        dir.join(win_sys::driver_journal::DEFAULT_JOURNAL_FILE),
        dir.join(win_sys::driver_journal::DEFAULT_ADAPTER_PIN_FILE),
    ))
}

/// Dispatches a strictly validated 5-verb [`win_sys::driver_broker::BrokerRequest`]
/// directly inside the minimal privileged broker process. Zero audio codecs,
/// zero BTstack code, and zero network stack live in this binary.
fn broker_error(
    failed_command: Option<&str>,
    kind: &str,
    message: impl Into<String>,
) -> win_sys::driver_broker::BrokerResult {
    win_sys::driver_broker::BrokerResult::Error {
        ok: false,
        failed_command: failed_command.map(str::to_string),
        error: win_sys::driver_broker::BrokerErrorDetail {
            kind: kind.to_string(),
            message: message.into(),
            rollback: None,
            step: None,
            win32: None,
            package: None,
            reason: None,
        },
    }
}

fn dispatch_broker_request(
    caller: &win_sys::pipe_peer::ClientIdentity,
    req: win_sys::driver_broker::BrokerRequest,
) -> win_sys::driver_broker::BrokerResponse {
    use win_sys::driver_broker::{BrokerRequest, BrokerResponse, BrokerResult, verify_broker_pnp_target};
    use win_sys::pipe_peer::{INTEGRITY_HIGH, SYSTEM_SID};

    if let Err(reason) = req.validate() {
        return BrokerResponse::rejected(&reason);
    }

    match req {
        BrokerRequest::AssignWinUsb {
            instance_id,
            allow_untested,
            allow_experimental,
            force_unsupported,
            skip_recovery_check,
        } => {
            let (journal_path, pin_path) = match server_recovery_paths() {
                Ok(p) => p,
                Err(reason) => return BrokerResponse::rejected(&reason),
            };
            let live_devices = match usb_adapters::enumerate(false) {
                Ok(d) => d,
                Err(e) => {
                    return BrokerResponse {
                        exit_code: exit::FAILED,
                        result: broker_error(
                            Some("assign"),
                            "enumeration",
                            format!("live PnP enumeration failed: {e}"),
                        ),
                    };
                }
            };
            let is_privileged = caller.elevated || caller.integrity >= INTEGRITY_HIGH || caller.user_sid == SYSTEM_SID;
            let requested_policy = if is_privileged {
                TakeoverPolicy { allow_untested, allow_experimental, force_unsupported }
            } else {
                TakeoverPolicy::fail_closed()
            };
            let effective_skip_recovery = is_privileged && skip_recovery_check;
            if let Err(reason) =
                verify_broker_pnp_target(&instance_id, &live_devices, caller, requested_policy, true, None)
            {
                return BrokerResponse::rejected(&reason);
            }
            match win_sys::fs::verify_trusted_owner_no_reparse(&journal_path) {
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return BrokerResponse {
                        exit_code: exit::FAILED,
                        result: broker_error(
                            Some("assign"),
                            "journal",
                            format!("untrusted server driver journal {}: {e}", journal_path.display()),
                        ),
                    };
                }
            }
            let pin = match AdapterPin::load_trusted_no_reparse(&pin_path) {
                Ok(p) => p.filter(|pin| pin.matches_instance(&instance_id)),
                Err(e) => {
                    return BrokerResponse {
                        exit_code: exit::FAILED,
                        result: broker_error(
                            Some("assign"),
                            "pin_error",
                            format!("invalid server adapter_pin.json: {e}"),
                        ),
                    };
                }
            };
            let opts = AssignOptions {
                policy: requested_policy,
                journal_path: Some(journal_path),
                pin,
                skip_recovery_check: effective_skip_recovery,
                trusted_pin_only: true,
            };
            match driver::assign_winusb_with_options(&instance_id, &opts) {
                Ok(outcome) => {
                    let on_winusb = outcome.state.kind == driver::DriverKind::WinUsb;
                    BrokerResponse {
                        exit_code: if on_winusb { exit::OK } else { exit::UNVERIFIED },
                        result: BrokerResult::Assign {
                            ok: on_winusb,
                            already_winusb: outcome.already_winusb,
                            class_changed: outcome.class_changed,
                            reboot_required: outcome.reboot_required,
                            timed_out: outcome.timed_out,
                            state_kind: Some(outcome.state.kind.as_str().to_string()),
                        },
                    }
                }
                Err(e) => broker_driver_error("assign", &e),
            }
        }
        BrokerRequest::RestoreNative { instance_id, remove_packages } => {
            let (journal_path, pin_path) = match server_recovery_paths() {
                Ok(p) => p,
                Err(reason) => return BrokerResponse::rejected(&reason),
            };
            let dirty_journal_instance = match DriverJournal::load_trusted(&journal_path) {
                Ok(entry) => entry.filter(DriverJournal::needs_recovery).map(|j| j.instance_id),
                Err(e) => {
                    return BrokerResponse {
                        exit_code: exit::FAILED,
                        result: broker_error(
                            Some("restore"),
                            "journal",
                            format!("cannot read server driver journal: {e}"),
                        ),
                    };
                }
            };
            let live_devices = match usb_adapters::enumerate(false) {
                Ok(d) => d,
                Err(e) => {
                    return BrokerResponse {
                        exit_code: exit::FAILED,
                        result: broker_error(
                            Some("restore"),
                            "enumeration",
                            format!("live PnP enumeration failed: {e}"),
                        ),
                    };
                }
            };
            if let Err(reason) = verify_broker_pnp_target(
                &instance_id,
                &live_devices,
                caller,
                TakeoverPolicy::fail_closed(),
                false,
                dirty_journal_instance.as_deref(),
            ) {
                return BrokerResponse::rejected(&reason);
            }
            let pin = match AdapterPin::load_trusted_no_reparse(&pin_path) {
                Ok(p) => p.filter(|pin| pin.matches_instance(&instance_id)),
                Err(e) => {
                    return BrokerResponse {
                        exit_code: exit::FAILED,
                        result: broker_error(
                            Some("restore"),
                            "pin_error",
                            format!("invalid server adapter_pin.json: {e}"),
                        ),
                    };
                }
            };
            restore_from_broker(&instance_id, journal_path, pin, &remove_packages)
        }
        BrokerRequest::RecoverDirtyJournal { dry_run } => {
            let (journal_path, _) = match server_recovery_paths() {
                Ok(p) => p,
                Err(reason) => return BrokerResponse::rejected(&reason),
            };
            restore_dirty_for_broker(&journal_path, dry_run)
        }
        BrokerRequest::GuardBtAudioProfiles { mac, disable } => guard_bt_audio_profiles(&mac, disable),
        BrokerRequest::ManageVirtualAudioEndpoint { action } => manage_virtual_audio_endpoint(action),
    }
}

fn restore_dirty_for_broker(path: &std::path::Path, dry_run: bool) -> win_sys::driver_broker::BrokerResponse {
    use win_sys::driver_broker::{BrokerResponse, BrokerResult};
    match driver::restore_dirty_journal_with_options(path, dry_run, true) {
        Ok(DirtyJournalOutcome::Clean(state)) => BrokerResponse {
            exit_code: exit::OK,
            result: BrokerResult::RestoreDirty {
                ok: true,
                dirty: false,
                dry_run: false,
                recovered: false,
                journal_state: state.map(|s| s.as_str().to_string()),
                already_restored: false,
                reboot_required: false,
                matches_previous: None,
                state_kind: None,
            },
        },
        Ok(DirtyJournalOutcome::DirtyDryRun { state, .. }) => BrokerResponse {
            exit_code: exit::UNVERIFIED,
            result: BrokerResult::RestoreDirty {
                ok: false,
                dirty: true,
                dry_run: true,
                recovered: false,
                journal_state: Some(state.as_str().to_string()),
                already_restored: false,
                reboot_required: false,
                matches_previous: None,
                state_kind: None,
            },
        },
        Ok(DirtyJournalOutcome::Recovered { prior_state, outcome, .. }) => {
            let verified = outcome
                .state
                .as_ref()
                .is_some_and(|s| s.present && s.kind != driver::DriverKind::WinUsb && s.problem_code.is_none())
                && outcome.matches_previous != Some(false);
            BrokerResponse {
                exit_code: if verified { exit::OK } else { exit::UNVERIFIED },
                result: BrokerResult::RestoreDirty {
                    ok: verified,
                    dirty: true,
                    dry_run: false,
                    recovered: verified,
                    journal_state: Some(prior_state.as_str().to_string()),
                    already_restored: outcome.already_restored,
                    reboot_required: outcome.reboot_required,
                    matches_previous: outcome.matches_previous,
                    state_kind: outcome.state.as_ref().map(|s| s.kind.as_str().to_string()),
                },
            }
        }
        Err(e) => broker_driver_error("restore-dirty", &e),
    }
}

/// Strictly MAC-scoped `BTHENUM` audio/AVRCP/HFP profile quarantine handler
/// executed inside `BlueCasterDriverBroker` for Medium-Integrity clients.
fn guard_bt_audio_profiles(mac: &str, disable: bool) -> win_sys::driver_broker::BrokerResponse {
    use win_sys::driver_broker::{BrokerResponse, BrokerResult};
    if win_sys::bt_profile_guard::normalize_mac_hex(mac).is_none() {
        return BrokerResponse {
            exit_code: exit::USAGE,
            result: broker_error(Some("guard-bt-audio-profiles"), "invalid_mac", "invalid Bluetooth MAC format"),
        };
    }
    if !win_sys::elevation::is_elevated() {
        return BrokerResponse {
            exit_code: exit::NOT_ELEVATED,
            result: broker_error(
                Some("guard-bt-audio-profiles"),
                "not_elevated",
                "guard-bt-audio-profiles needs administrator rights",
            ),
        };
    }
    let outcome = win_sys::bt_profile_guard::set_device_audio_profiles_disabled(mac, disable);
    BrokerResponse {
        exit_code: exit::OK,
        result: BrokerResult::GuardBtAudioProfiles { ok: true, disabled: disable, profiles_changed: outcome.changed },
    }
}

/// Strictly hardware-verified `VBAudioVACWDM` virtual cable management executed
/// inside `BlueCasterDriverBroker` for Medium-Integrity clients. Never accepts
/// arbitrary endpoint IDs and never modifies physical speakers or microphones.
fn manage_virtual_audio_endpoint(
    action: win_sys::driver_broker::VirtualAudioAction,
) -> win_sys::driver_broker::BrokerResponse {
    use win_sys::audio_policy;
    use win_sys::driver_broker::{BrokerResponse, BrokerResult, VirtualAudioAction};

    let err_resp = |code: u8, kind: &str, msg: &str| BrokerResponse {
        exit_code: code,
        result: broker_error(Some("manage-virtual-audio-endpoint"), kind, msg),
    };

    if !win_sys::elevation::is_elevated() {
        return err_resp(
            exit::NOT_ELEVATED,
            "not_elevated",
            "manage-virtual-audio-endpoint needs administrator rights",
        );
    }
    let Ok(_com) = audio_policy::ComApartment::init_mta() else {
        return err_resp(exit::FAILED, "com_init", "failed to initialize COM MTA");
    };
    let endpoints = match audio_policy::all_render_endpoints() {
        Ok(e) => e,
        Err(e) => return err_resp(exit::FAILED, "audio_enum", &format!("EnumAudioEndpoints failed: {e}")),
    };

    let hide_inferior = |eps: &[audio_policy::RenderEndpointSummary]| -> usize {
        let mut hidden = 0usize;
        for ep in eps {
            if ep.active
                && audio_policy::is_vbaudio_inferior_cable_input_hardware(&ep.id)
                && audio_policy::set_endpoint_visibility(&ep.id, false).is_ok()
            {
                hidden += 1;
            }
        }
        hidden
    };

    let find_16ch = |eps: &[audio_policy::RenderEndpointSummary]| -> Option<audio_policy::RenderEndpointSummary> {
        eps.iter()
            .find(|e| e.active && audio_policy::is_vbaudio_16ch_hardware(&e.id))
            .or_else(|| eps.iter().find(|e| audio_policy::is_vbaudio_16ch_hardware(&e.id)))
            .cloned()
    };

    match action {
        VirtualAudioAction::HideInferiorCableInput {} => {
            let _hidden = hide_inferior(&endpoints);
            BrokerResponse {
                exit_code: exit::OK,
                result: BrokerResult::VirtualAudio { ok: true, action: "hide_inferior_cable_input".into() },
            }
        }
        VirtualAudioAction::ActivateCable16ch { headphone_name } => {
            let _ = hide_inferior(&endpoints);
            let Some(ep) = find_16ch(&endpoints) else {
                return err_resp(
                    exit::NO_DEVICE,
                    "no_virtual_endpoint",
                    "hardware-verified VBAudioVACWDM 16ch endpoint not found",
                );
            };
            let target_desc = headphone_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(audio_policy::STANDBY_VIRTUAL_ENDPOINT_NAME);
            let expected_full = audio_policy::format_dynamic_endpoint_name(target_desc);
            let already_named = ep.name == expected_full
                && ep.short_name.as_deref() == Some(target_desc)
                && ep.adapter_name.as_deref() == Some(audio_policy::VIRTUAL_ADAPTER_BRAND);

            if !ep.active {
                if !already_named {
                    let _ = audio_policy::set_endpoint_friendly_name(
                        &ep.id,
                        target_desc,
                        audio_policy::VIRTUAL_ADAPTER_BRAND,
                    );
                }
                if let Err(e) = audio_policy::set_endpoint_visibility(&ep.id, true) {
                    return err_resp(
                        exit::FAILED,
                        "visibility_failed",
                        &format!("SetEndpointVisibility(true) failed: {e}"),
                    );
                }
                let _ =
                    audio_policy::set_endpoint_friendly_name(&ep.id, target_desc, audio_policy::VIRTUAL_ADAPTER_BRAND);
            } else if !already_named {
                let _ =
                    audio_policy::set_endpoint_friendly_name(&ep.id, target_desc, audio_policy::VIRTUAL_ADAPTER_BRAND);
            }

            let audit = audio_policy::audio_hygiene_audit(Some(&ep.id));
            if audit.virtual_24bit_48khz_stereo != Some(true) {
                let _ = audio_policy::set_device_stereo_24bit_48khz(&ep.id);
            }
            if audit.vb_cable_sr != Some(audio_policy::VB_CABLE_TARGET_SR)
                || audit.vb_cable_latency_samples != Some(audio_policy::VB_CABLE_TARGET_LATENCY_SAMPLES)
            {
                let _ = audio_policy::configure_vb_cable_low_latency();
            }
            let hifi_ok = audit.virtual_exclusive_allowed == Some(true)
                && audit.virtual_exclusive_priority == Some(true)
                && audit.virtual_sysfx_disabled == Some(true);
            if !hifi_ok {
                let _ = audio_policy::configure_endpoint_hifi_policy(&ep.id, true);
                if let Ok(Some(cap_id)) = audio_policy::paired_capture_endpoint(&ep.id) {
                    let _ = audio_policy::set_device_stereo_24bit_48khz(&cap_id);
                    let _ = audio_policy::configure_endpoint_hifi_policy(&cap_id, false);
                }
            }
            if !ep.active
                && audio_policy::all_render_endpoints()
                    .ok()
                    .and_then(|list| list.into_iter().find(|e| e.id == ep.id))
                    .is_some_and(|e| !e.active)
            {
                let _ = audio_policy::set_endpoint_visibility(&ep.id, true);
                std::thread::sleep(std::time::Duration::from_millis(40));
            }
            BrokerResponse {
                exit_code: exit::OK,
                result: BrokerResult::VirtualAudio { ok: true, action: "activate_cable_16ch".into() },
            }
        }
        VirtualAudioAction::DeactivateCable16chForIdle {} => {
            let _hidden_inputs = hide_inferior(&endpoints);
            if let Some(ep) = find_16ch(&endpoints) {
                let _ = audio_policy::set_endpoint_friendly_name(
                    &ep.id,
                    audio_policy::STANDBY_VIRTUAL_ENDPOINT_NAME,
                    audio_policy::VIRTUAL_ADAPTER_BRAND,
                );
                if ep.active {
                    let _ = audio_policy::set_endpoint_visibility(&ep.id, false);
                }
            }
            BrokerResponse {
                exit_code: exit::OK,
                result: BrokerResult::VirtualAudio { ok: true, action: "deactivate_cable_16ch_for_idle".into() },
            }
        }
    }
}

/// Runs `BlueCasterDriverBroker` as a Windows `LocalSystem` SCM service.
fn run_broker_service() -> (u8, Value) {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use win_sys::driver_broker::{BROKER_PIPE_NAME, BROKER_SERVICE_NAME, BrokerServer};
    use win_sys::service::{Control, run_dispatcher};

    if !win_sys::elevation::is_elevated() {
        return (exit::NOT_ELEVATED, error_json("not_elevated", "broker-service must run elevated as LocalSystem"));
    }
    let res = run_dispatcher(BROKER_SERVICE_NAME, |ctx| {
        let server = match BrokerServer::bind(BROKER_PIPE_NAME, true) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("broker-service: failed to bind {BROKER_PIPE_NAME}: {e}");
                return 1;
            }
        };
        let stop = Arc::new(AtomicBool::new(false));
        let stop_worker = Arc::clone(&stop);
        let worker = match std::thread::Builder::new().name("driver-broker".into()).spawn(move || {
            if let Err(e) = server.serve_loop(&stop_worker, dispatch_broker_request) {
                tracing::error!("broker-service: serve_loop exited with error: {e}");
            }
        }) {
            Ok(t) => t,
            Err(e) => {
                tracing::error!("broker-service: failed to spawn worker thread: {e}");
                return 1;
            }
        };
        tracing::info!("broker-service: listening on {BROKER_PIPE_NAME} (5-verb allowlist active)");
        ctx.running();
        while let Some(ctrl) = ctx.next_control() {
            if matches!(ctrl, Control::Stop | Control::Shutdown) {
                tracing::info!("broker-service: received {ctrl:?}; shutting down cleanly");
                break;
            }
        }
        ctx.stopping();
        BrokerServer::signal_stop(BROKER_PIPE_NAME, &stop);
        let _ = worker.join();
        0
    });
    match res {
        Ok(()) => (exit::OK, json!({ "ok": true, "command": "broker-service" })),
        Err(e) => (exit::FAILED, error_json("service_dispatcher", &format!("SCM dispatcher failed: {e}"))),
    }
}

/// Supervised foreground broker loop (used for interactive diagnostics or local tests).
fn run_broker_pipe(pipe_override: Option<&str>) -> (u8, Value) {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use win_sys::driver_broker::{BROKER_PIPE_NAME, BrokerServer};

    let pipe_name = pipe_override.unwrap_or(BROKER_PIPE_NAME);
    let require_console = pipe_override.is_none();
    let server = match BrokerServer::bind(pipe_name, require_console) {
        Ok(s) => s,
        Err(e) => return (exit::FAILED, error_json("broker_bind", &format!("failed to bind {pipe_name}: {e}"))),
    };
    let stop = Arc::new(AtomicBool::new(false));
    tracing::info!("broker-pipe: listening on {pipe_name}");
    match server.serve_loop(&stop, dispatch_broker_request) {
        Ok(()) => (exit::OK, json!({ "ok": true, "command": "broker-pipe", "pipe": pipe_name })),
        Err(e) => (exit::FAILED, error_json("broker_loop", &format!("broker loop failed: {e}"))),
    }
}

/// VB-Audio's setup arguments that remove a cable without a window:
/// VB-CABLE's as community packages run it. The Hi-Fi Cable's with the
/// setup of the package it came in (ASIO Bridge's UninstallString), which
/// takes out the driver, ASIO Bridge and their entries in Windows'
/// installed apps (issue #86); with the cable's own setup, as that package
/// passes them.
fn remove_args(setup: &std::path::Path, hifi: bool) -> &'static [&'static str] {
    if !hifi {
        &["-u", "-h"]
    } else if hifi_package_setup(setup) {
        &["-r", "-h", "-u"]
    } else {
        &["-h", "-u", "-H"]
    }
}

/// "HiFiCableAsioBridgeSetup.exe": the package's setup, not the cable's own
/// ("VBCABLE_Setup_x64.exe")
fn hifi_package_setup(setup: &std::path::Path) -> bool {
    setup.file_name().is_some_and(|n| n.to_string_lossy().to_lowercase().starts_with("hificable"))
}

/// Runs VB-Audio's setup to remove the cable and waits for it, then scans
/// for hardware changes (waiting for that too), so that the output leaves
/// Windows' lists without a restart. The setup's exit code is reported, not
/// judged: whether the cable went is what the caller checks.
fn remove_cable(setup: &std::path::Path, hifi: bool) -> (u8, Value) {
    if !win_sys::elevation::is_elevated() {
        return (exit::NOT_ELEVATED, error_json("not_elevated", "remove-cable needs administrator rights"));
    }
    let name = if hifi { "Hi-Fi Cable" } else { "VB-CABLE" };
    let started = std::time::Instant::now();
    let status = {
        use std::os::windows::process::CommandExt;
        /// No console window for the setup
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut command = std::process::Command::new(setup);
        command.args(remove_args(setup, hifi)).creation_flags(CREATE_NO_WINDOW);
        // In its own folder, as the uninstaller starts it
        if let Some(dir) = setup.parent().filter(|d| !d.as_os_str().is_empty()) {
            command.current_dir(dir);
        }
        command.status()
    };
    let setup_exit = match status {
        Ok(status) => status.code(),
        Err(e) => {
            tracing::error!("{name}: VB-Audio's setup did not start: {}", e.kind());
            return (exit::FAILED, error_json("setup", &format!("the setup did not start: {}", e.kind())));
        }
    };
    tracing::info!("{name}: setup exit {setup_exit:?} after {} ms", started.elapsed().as_millis());
    let started = std::time::Instant::now();
    let rescanned = driver::rescan_devices(true);
    tracing::info!("{name}: scan for hardware changes {rescanned} in {} ms", started.elapsed().as_millis());
    let entry_removed = hifi && remove_hifi_entry();
    (
        exit::OK,
        json!({
            "ok": true,
            "command": "remove-cable",
            "setup_exit": setup_exit,
            "rescanned": rescanned,
            "entry_removed": entry_removed,
        }),
    )
}

/// The Hi-Fi Cable's own entry in Windows' installed apps (the core's
/// HIFI_KEY, the uninstaller's HiFiUninstKey)
const HIFI_UNINSTALL_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\VB:VBHIFI {87459874-1236-4469}";
/// How long the Hi-Fi Cable's driver file may take to go after its setup
const HIFI_DRIVER_GONE_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// The Hi-Fi Cable's driver file is in place (as the core's check)
fn hifi_driver_installed() -> bool {
    let dir = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| r"C:\Windows".into());
    std::fs::read_dir(dir.join(r"System32\drivers")).is_ok_and(|list| {
        list.flatten().any(|f| {
            let n = f.file_name().to_string_lossy().to_lowercase();
            n.starts_with("vbaudio_hfvaio") && n.ends_with(".sys")
        })
    })
}

/// Takes the Hi-Fi Cable's entry out of Windows' installed apps once its
/// driver has gone: the setup leaves it when run without a window, and the
/// entry then only opens that setup again (issue #86). Not while the driver
/// is still there (Windows restarts first), and never ASIO Bridge's entry:
/// that program stays installed. Whether an entry was removed.
fn remove_hifi_entry() -> bool {
    let started = std::time::Instant::now();
    while hifi_driver_installed() {
        if started.elapsed() >= HIFI_DRIVER_GONE_WAIT {
            tracing::info!("Hi-Fi Cable: its driver is still there, its entry stays");
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    match win_sys::autostart::hklm_delete_key(HIFI_UNINSTALL_KEY) {
        Ok(removed) => {
            tracing::info!("Hi-Fi Cable: entry in the installed apps removed {removed}");
            removed
        }
        Err(e) => {
            tracing::warn!("Hi-Fi Cable: entry in the installed apps not removed: HRESULT 0x{:08x}", e.code().0 as u32);
            false
        }
    }
}

/// "XX:XX:XX:XX:XX:XX" (or with dashes) in display order
fn parse_address(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.split([':', '-']).collect();
    let mut a = [0u8; 6];
    if parts.len() != 6 {
        return None;
    }
    for (b, p) in a.iter_mut().zip(parts) {
        if p.len() != 2 {
            return None;
        }
        *b = u8::from_str_radix(p, 16).ok()?;
    }
    Some(a)
}

fn windows_keys(radio: &[u8; 6]) -> (u8, Value) {
    if !win_sys::elevation::is_elevated() {
        return (exit::NOT_ELEVATED, error_json("not_elevated", "windows-keys needs administrator rights"));
    }
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    match win_sys::bt_keys::read_keys(radio) {
        Ok(keys) => {
            let list: Vec<Value> = keys
                .iter()
                .flat_map(|k| &k.link_keys)
                .map(|k| json!({ "address": win_sys::bt_paired::format_address(&k.address), "key": hex(&k.key) }))
                .collect();
            // As Windows keeps them: LTK and IRK least significant octet
            // first, ERand as a number (16 hex digits)
            let le: Vec<Value> = keys
                .iter()
                .flat_map(|k| &k.le_keys)
                .map(|k| {
                    json!({
                        "address": win_sys::bt_paired::format_address(&k.address),
                        "address_type": k.address_type,
                        "ltk": hex(&k.ltk),
                        "key_length": k.key_length,
                        "ediv": k.ediv,
                        "erand": k.erand.map(|r| format!("{r:016x}")),
                        "irk": k.irk.map(|i| hex(&i)),
                        "auth_req": k.auth_req,
                    })
                })
                .collect();
            // Names, types and sizes only: what Windows keeps, not the data
            let names = |values: &[win_sys::bt_keys::ValueName]| -> Vec<Value> {
                values
                    .iter()
                    .map(|v| json!({ "name": v.name, "kind": v.kind, "size": v.size, "count": v.count }))
                    .collect()
            };
            (
                exit::OK,
                json!({
                    "ok": true,
                    "command": "windows-keys",
                    "radio_found": keys.is_some(),
                    "keys": list,
                    "le_keys": le,
                    "radio_values": keys.as_ref().map(|k| names(&k.radio_values)).unwrap_or_default(),
                    "le_values": keys.as_ref().map(|k| names(&k.le_values)).unwrap_or_default(),
                }),
            )
        }
        Err(e) => (exit::FAILED, error_json("registry", &e.to_string())),
    }
}

fn list(all: bool) -> (u8, Value) {
    match usb_adapters::enumerate(true) {
        Ok(devices) => {
            let adapters: Vec<AdapterJson> =
                devices.iter().filter(|d| all || d.looks_like_bluetooth()).map(AdapterJson::from).collect();
            (
                exit::OK,
                json!({
                    "ok": true,
                    "command": "list",
                    "elevated": win_sys::elevation::is_elevated(),
                    "adapters": adapters,
                }),
            )
        }
        Err(e) => (exit::FAILED, error_json("enumeration", &e.to_string())),
    }
}

/// Zero-plaintext export: reads Windows `BTHPORT\Parameters\Keys\<radio>` in
/// memory and writes DPAPI-encrypted `link_keys.txt`, `link_keys_<RADIO>.txt`,
/// and `windows_le_keys.txt` directly into `<data_dir>\pairing\`. Never writes
/// any unencrypted key material to disk or stdout.
fn export_windows_keys(radio: &[u8; 6], data_dir: &std::path::Path) -> (u8, Value) {
    if !win_sys::elevation::is_elevated() {
        return (exit::NOT_ELEVATED, error_json("not_elevated", "export-windows-keys needs administrator rights"));
    }
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let rev_hex = |bytes: &[u8; 16]| {
        let mut r = *bytes;
        r.reverse();
        hex(&r)
    };
    let radio_hex: String = radio.iter().map(|b| format!("{b:02X}")).collect();
    let pairing_dir = data_dir.join("pairing");
    match win_sys::bt_keys::read_keys(radio) {
        Ok(Some(keys)) => {
            let mut lk_text = String::from("# BTstack link key database \u{2014} exported from Windows\n");
            let mut classic_addrs = Vec::with_capacity(keys.link_keys.len());
            for k in &keys.link_keys {
                let addr = win_sys::bt_paired::format_address(&k.address);
                let dash = addr.replace(':', "-");
                lk_text.push_str(&format!("{dash} {} 4\n", hex(&k.key)));
                classic_addrs.push(addr);
            }
            let shared_lk = pairing_dir.join("link_keys.txt");
            let radio_lk = pairing_dir.join(format!("link_keys_{radio_hex}.txt"));
            let mut lk_bytes = lk_text.into_bytes();
            let write_lk = win_sys::dpapi::write_secret(&shared_lk, &lk_bytes)
                .and_then(|()| win_sys::dpapi::write_secret(&radio_lk, &lk_bytes));
            win_sys::secret_pipe::zeroize_bytes(&mut lk_bytes);
            if let Err(e) = write_lk {
                return (exit::FAILED, error_json("dpapi_write", &format!("failed to write DPAPI link keys: {e}")));
            }

            let mut le_text = String::new();
            let mut le_summary = Vec::with_capacity(keys.le_keys.len());
            for le in &keys.le_keys {
                let addr = win_sys::bt_paired::format_address(&le.address);
                let addr_type = le.address_type.unwrap_or(0);
                let ltk = rev_hex(&le.ltk);
                let irk = le.irk.as_ref().map(rev_hex).unwrap_or_else(|| "0".repeat(32));
                let key_len = le.key_length.filter(|k| (7..=16).contains(k)).unwrap_or(16);
                let ediv = le.ediv.unwrap_or(0);
                let erand = le.erand.map(|r| format!("{r:016x}")).unwrap_or_else(|| "0".repeat(16));
                let auth_req = le.auth_req.unwrap_or(0);
                let auth = u8::from((auth_req & 0x04) != 0);
                let sc = u8::from(((auth_req & 0x08) != 0) || (ediv == 0 && erand == "0000000000000000"));
                let classic_col =
                    if classic_addrs.iter().any(|c| c.eq_ignore_ascii_case(&addr)) { addr.as_str() } else { "-" };
                le_text.push_str(&format!(
                    "{classic_col} {addr_type} {addr} {irk} {ltk} {key_len} {ediv} {erand} {auth} {sc}\n"
                ));
                le_summary.push(json!({
                    "address": addr,
                    "address_type": addr_type,
                    "standalone": classic_col == "-",
                    "has_irk": le.irk.is_some(),
                    "secure_connection": sc == 1,
                }));
            }
            if !le_text.is_empty() {
                let le_path = pairing_dir.join("windows_le_keys.txt");
                let mut le_bytes = le_text.into_bytes();
                let write_le = win_sys::dpapi::write_secret(&le_path, &le_bytes);
                win_sys::secret_pipe::zeroize_bytes(&mut le_bytes);
                if let Err(e) = write_le {
                    return (exit::FAILED, error_json("dpapi_write", &format!("failed to write DPAPI LE keys: {e}")));
                }
            }
            (
                exit::OK,
                json!({
                    "ok": true,
                    "command": "export-windows-keys",
                    "radio_found": true,
                    "dpapi_encrypted": true,
                    "classic_count": classic_addrs.len(),
                    "classic_addresses": classic_addrs,
                    "le_count": le_summary.len(),
                    "le_bonds": le_summary,
                }),
            )
        }
        Ok(None) => (
            exit::OK,
            json!({
                "ok": true,
                "command": "export-windows-keys",
                "radio_found": false,
                "dpapi_encrypted": true,
                "classic_count": 0,
                "le_count": 0,
            }),
        ),
        Err(e) => (exit::FAILED, error_json("registry", &e.to_string())),
    }
}

fn verify_adapter(instance_id: Option<&str>, pin_path: Option<&std::path::Path>) -> (u8, Value) {
    let loaded_pin = pin_path.and_then(AdapterPin::load).or_else(AdapterPin::discover_any);
    let devices = match usb_adapters::enumerate(false) {
        Ok(d) => d,
        Err(e) => return (exit::FAILED, error_json("enumeration", &e.to_string())),
    };
    let dev = if let Some(id) = instance_id {
        devices.into_iter().find(|d| d.instance_id.eq_ignore_ascii_case(id))
    } else if let Some(ref p) = loaded_pin {
        devices.into_iter().find(|d| p.matches_instance(&d.instance_id))
    } else {
        devices.into_iter().find(UsbDevice::looks_like_bluetooth)
    };
    let Some(dev) = dev else {
        return (
            exit::NO_DEVICE,
            json!({
                "ok": false,
                "command": "verify-adapter",
                "error": { "kind": "no_device", "message": "Target USB Bluetooth adapter not present" }
            }),
        );
    };
    let active_pin = loaded_pin.filter(|p| p.matches_instance(&dev.instance_id));
    let pin_inf_verified = active_pin.as_ref().map(driver::verify_pinned_inf);
    let expected = active_pin.as_ref().filter(|p| p.has_strict_driver_pin()).map(AdapterPin::to_driver_record);
    let class = classify_vid_pid(dev.vid, dev.pid);
    match driver::driver_state(&dev.instance_id) {
        Ok(state) => {
            let on_winusb = state.kind == driver::DriverKind::WinUsb;
            let driver_config_pinned = expected.as_ref().map(|e| e.matches_strict(&state.driver));
            let healthy_native = state.present && !on_winusb && state.problem_code.is_none();
            let on_pinned = match driver_config_pinned {
                Some(matched) => healthy_native && matched,
                None => healthy_native,
            };
            let code = if on_pinned || on_winusb { exit::OK } else { exit::UNVERIFIED };
            (
                code,
                json!({
                    "ok": on_pinned,
                    "command": "verify-adapter",
                    "instance_id": dev.instance_id,
                    "support_level": class.level.as_str(),
                    "vendor": class.vendor,
                    "pin_configured": active_pin.is_some(),
                    "pin_inf_verified": pin_inf_verified,
                    "driver_config_pinned": driver_config_pinned,
                    "on_pinned": on_pinned,
                    "on_winusb": on_winusb,
                    "expected": expected.as_ref().map(RecordJson::from),
                    "state": StateJson::from(&state),
                }),
            )
        }
        Err(e) => driver_error("verify-adapter", &e),
    }
}

fn assign(
    instance_id: &str,
    journal_path: Option<&std::path::Path>,
    pin_path: Option<&std::path::Path>,
    allow_untested: bool,
    allow_experimental: bool,
    force_unsupported: bool,
    skip_recovery_check: bool,
) -> (u8, Value) {
    let opts = AssignOptions {
        policy: TakeoverPolicy { allow_untested, allow_experimental, force_unsupported },
        journal_path: journal_path.map(PathBuf::from).or_else(DriverJournal::discover_default_path),
        pin: pin_path.and_then(AdapterPin::load).or_else(|| AdapterPin::discover_for_instance(instance_id)),
        skip_recovery_check,
        trusted_pin_only: false,
    };
    match driver::assign_winusb_with_options(instance_id, &opts) {
        Ok(outcome) => assign_result(instance_id, &outcome),
        Err(e) => driver_error("assign", &e),
    }
}

fn restore_dirty(journal_path: Option<&std::path::Path>, dry_run: bool) -> (u8, Value) {
    restore_dirty_with_options(journal_path, dry_run, false)
}

fn restore_dirty_with_options(
    journal_path: Option<&std::path::Path>,
    dry_run: bool,
    trusted_pin_only: bool,
) -> (u8, Value) {
    let Some(path) = journal_path.map(PathBuf::from).or_else(DriverJournal::discover_default_path) else {
        return (
            exit::OK,
            json!({ "ok": true, "command": "restore-dirty", "dirty": false, "status": "no_journal_path" }),
        );
    };
    match driver::restore_dirty_journal_with_options(&path, dry_run, trusted_pin_only) {
        Ok(DirtyJournalOutcome::Clean(state)) => (
            exit::OK,
            json!({
                "ok": true,
                "command": "restore-dirty",
                "journal": path.display().to_string(),
                "dirty": false,
                "journal_state": state.map(|s| s.as_str()),
            }),
        ),
        Ok(DirtyJournalOutcome::DirtyDryRun { instance_id, state }) => (
            exit::UNVERIFIED,
            json!({
                "ok": false,
                "command": "restore-dirty",
                "journal": path.display().to_string(),
                "dirty": true,
                "dry_run": true,
                "instance_id": instance_id,
                "journal_state": state.as_str(),
            }),
        ),
        Ok(DirtyJournalOutcome::Recovered { instance_id, prior_state, outcome }) => {
            let verified = outcome
                .state
                .as_ref()
                .is_some_and(|s| s.present && s.kind != driver::DriverKind::WinUsb && s.problem_code.is_none())
                && outcome.matches_previous != Some(false);
            (
                if verified { exit::OK } else { exit::UNVERIFIED },
                json!({
                    "ok": verified,
                    "command": "restore-dirty",
                    "journal": path.display().to_string(),
                    "dirty": true,
                    "recovered": verified,
                    "prior_state": prior_state.as_str(),
                    "instance_id": instance_id,
                    "already_restored": outcome.already_restored,
                    "reboot_required": outcome.reboot_required,
                    "matches_previous": outcome.matches_previous,
                    "state": outcome.state.as_ref().map(StateJson::from),
                }),
            )
        }
        Err(e) => driver_error("restore-dirty", &e),
    }
}

/// An assignment's result: what the core keeps as the adapter's record
fn assign_result(instance_id: &str, outcome: &driver::AssignOutcome) -> (u8, Value) {
    let on_winusb = outcome.state.kind == driver::DriverKind::WinUsb;
    let code = if on_winusb { exit::OK } else { exit::UNVERIFIED };
    (
        code,
        json!({
            "ok": on_winusb,
            "command": "assign",
            "instance_id": instance_id,
            "previous": RecordJson::from(&outcome.previous),
            "already_winusb": outcome.already_winusb,
            "class_changed": outcome.class_changed,
            "reboot_required": outcome.reboot_required,
            "timed_out": outcome.timed_out,
            "repair_steps": outcome.repair_steps.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            "state": StateJson::from(&outcome.state),
            "disconnected": outcome.disconnected,
        }),
    )
}

/// `repair`: exit code 0 when the adapter runs afterwards, 5 when not
fn repair(instance_id: &str, goal: RepairGoal) -> (u8, Value) {
    match driver::repair(instance_id, goal) {
        Ok(outcome) => {
            let works = outcome.state.status.working();
            (
                if works { exit::OK } else { exit::UNVERIFIED },
                json!({
                    "ok": works,
                    "command": "repair",
                    "instance_id": instance_id,
                    "action": format!("{goal:?}").to_ascii_lowercase(),
                    "steps": outcome.ladder.tried.iter().map(|(s, ran)| json!({ "step": s.as_str(), "ran": ran })).collect::<Vec<_>>(),
                    "fixed_by": outcome.ladder.fixed_by.map(RepairStep::as_str),
                    "state": StateJson::from(&outcome.state),
                }),
            )
        }
        Err(e) => driver_error("repair", &e),
    }
}

/// `move`: the assignment's result as `assign`, and whether the function
/// went back to Windows' driver
fn move_to_device(instance_id: &str, function: &str, packages: &[String]) -> (u8, Value) {
    // The packages first: the function goes back to Windows' driver with
    // them, and is not given WinUSB again by them afterwards
    let removed = match remove_first("move", instance_id, packages) {
        Ok(r) => r,
        Err(e) => return e,
    };
    match driver::move_to_device(instance_id, function) {
        Ok(outcome) => {
            let (code, assign) = assign_result(instance_id, &outcome.assign);
            let code = worse(code, removed.as_ref().map_or(exit::OK, |r| r.0));
            let mut result = json!({
                "ok": code == exit::OK,
                "command": "move",
                "instance_id": instance_id,
                "function_restored": outcome.function_restored,
                "assign": assign,
            });
            add_removal(&mut result, removed);
            (code, result)
        }
        Err(e) => {
            let (code, mut result) = driver_error("move", &e);
            add_removal(&mut result, removed);
            (code, result)
        }
    }
}

/// The packages' removal as JSON, and its exit code: 5 when one stayed
fn removal_json(outcome: &driver::RemovalOutcome) -> (u8, Value) {
    let list: Vec<Value> = outcome
        .packages
        .iter()
        .map(|p| {
            let g = &p.package.generated;
            json!({
                "name": p.package.name,
                "provider": g.provider,
                "service": g.service.as_str(),
                "id": format!("{:04X}:{:04X}", g.vid, g.pid),
                "interface": g.interface,
                "bound": p.package.bound,
                "removed": p.removed,
                "win32": p.win32,
            })
        })
        .collect();
    let all = outcome.packages.iter().all(|p| p.removed);
    (
        if all { exit::OK } else { exit::UNVERIFIED },
        json!({ "packages": list, "reboot_required": outcome.reboot_required }),
    )
}

/// `--remove-package` of restore and move: checked, then removed, before
/// the command's own work. Err: the result to end with (a refusal, or the
/// removal failed before it began); Ok(None) when none was named.
fn remove_first(command: &str, instance_id: &str, packages: &[String]) -> Result<Option<(u8, Value)>, (u8, Value)> {
    if packages.is_empty() {
        return Ok(None);
    }
    match driver::remove_generated_packages(instance_id, packages) {
        Ok(outcome) => Ok(Some(removal_json(&outcome))),
        Err(e) => Err(driver_error(command, &e)),
    }
}

/// The removal's packages in a command's result
fn add_removal(result: &mut Value, removed: Option<(u8, Value)>) {
    if let Some((_, r)) = removed {
        result["packages"] = r["packages"].clone();
        result["packages_reboot_required"] = r["reboot_required"].clone();
    }
}

/// `remove-packages`: exit code 0 when every package left the driver
/// store, 5 when one stayed
fn remove_packages(instance_id: &str, packages: &[String]) -> (u8, Value) {
    match driver::remove_generated_packages(instance_id, packages) {
        Ok(outcome) => {
            let (code, mut result) = removal_json(&outcome);
            result["ok"] = json!(code == exit::OK);
            result["command"] = json!("remove-packages");
            result["instance_id"] = json!(instance_id);
            result["state"] = json!(outcome.state.as_ref().map(StateJson::from));
            (code, result)
        }
        Err(e) => driver_error("remove-packages", &e),
    }
}

fn restore(
    instance_id: &str,
    previous: Option<&str>,
    keys: Option<&std::path::Path>,
    keys_pipe: Option<&str>,
    journal_path: Option<&std::path::Path>,
    pin_path: Option<&std::path::Path>,
    packages: &[String],
) -> (u8, Value) {
    let previous = match previous.map(parse_previous).transpose() {
        Ok(p) => p,
        Err(message) => return (exit::USAGE, error_json("usage", &message)),
    };
    let keys_arg = match read_keys_input(keys, keys_pipe) {
        Ok(k) => k,
        Err(e) => return e,
    };
    let active_pin = pin_path
        .and_then(AdapterPin::load)
        .filter(|p| p.matches_instance(instance_id))
        .or_else(|| AdapterPin::discover_for_instance(instance_id));
    let opts = RestoreOptions {
        journal_path: journal_path.map(PathBuf::from).or_else(DriverJournal::discover_default_path),
        pin: active_pin,
        trusted_pin_only: false,
    };
    restore_with_keys_and_options(instance_id, previous.as_ref(), keys_arg, packages, &opts)
}

/// Privileged broker restore entry point: uses ONLY server-derived `%ProgramData%`
/// journal/pin paths and `trusted_pin_only = true` (PnP restore only; zero client
/// `previous`, zero client paths, zero `BTHPORT\Parameters\Keys` reads or writes).
fn restore_from_broker(
    instance_id: &str,
    journal_path: PathBuf,
    pin: Option<AdapterPin>,
    packages: &[String],
) -> win_sys::driver_broker::BrokerResponse {
    use win_sys::driver_broker::{BrokerResponse, BrokerResult};
    let opts = RestoreOptions { journal_path: Some(journal_path), pin, trusted_pin_only: true };
    let strict_pin = opts.pin.as_ref().is_some_and(AdapterPin::has_strict_driver_pin);
    if !packages.is_empty()
        && let Err(e) = driver::check_generated_packages(instance_id, packages)
    {
        return broker_driver_error("restore", &e);
    }
    let removed_code = if packages.is_empty() {
        exit::OK
    } else {
        match driver::remove_generated_packages(instance_id, packages) {
            Ok(outcome) => {
                if outcome.packages.iter().all(|p| p.removed) {
                    exit::OK
                } else {
                    exit::UNVERIFIED
                }
            }
            Err(e) => return broker_driver_error("restore", &e),
        }
    };
    match driver::restore_with_options(instance_id, None, &opts) {
        Ok(outcome) => {
            let pinned_ok = if strict_pin {
                outcome.matches_previous == Some(true)
            } else {
                outcome.matches_previous != Some(false)
            };
            let verified = outcome
                .state
                .as_ref()
                .is_some_and(|s| s.present && s.kind != driver::DriverKind::WinUsb && s.problem_code.is_none())
                && pinned_ok;
            let code = worse(if verified { exit::OK } else { exit::UNVERIFIED }, removed_code);
            BrokerResponse {
                exit_code: code,
                result: BrokerResult::Restore {
                    ok: verified,
                    already_restored: outcome.already_restored,
                    reboot_required: outcome.reboot_required,
                    matches_previous: outcome.matches_previous,
                    state_kind: outcome.state.as_ref().map(|s| s.kind.as_str().to_string()),
                },
            }
        }
        Err(e) => broker_driver_error("restore", &e),
    }
}

/// Explicit UAC-only key write-back command (`runas` — NEVER exposed via
/// `BlueCasterDriverBroker`). Reads the memory-only JSON payload over
/// `--keys-pipe` and writes pairing keys to `HKLM\...\BTHPORT\Parameters\Keys`,
/// returning replaced keys strictly to the interactive elevated caller (`--out` /
/// `--out-pipe`), never over the broker pipe.
fn write_windows_keys_cmd(instance_id: &str, keys_pipe: &str) -> (u8, Value) {
    if !win_sys::elevation::is_elevated() {
        return (exit::NOT_ELEVATED, error_json("not_elevated", "write-windows-keys needs administrator rights"));
    }
    let parsed = match read_keys_input(None, Some(keys_pipe)) {
        Ok(Some(k)) => k,
        Ok(None) => return (exit::USAGE, error_json("usage", "write-windows-keys needs --keys-pipe")),
        Err(e) => return e,
    };
    let (radio, keys) = parsed;
    let write_res = win_sys::bt_keys::write_keys(&radio, &keys.link, &keys.le).map_err(|e| {
        tracing::warn!("write-windows-keys: writing the keys to Windows failed: {e}");
        e.to_string()
    });
    let ok = write_res.is_ok();
    let mut result = json!({
        "ok": ok,
        "command": "write-windows-keys",
        "instance_id": instance_id,
    });
    add_written_keys(&mut result, Some(write_res));
    (if ok { exit::OK } else { exit::FAILED }, result)
}

type ParsedKeys = ([u8; 6], KeysToWrite);

fn read_keys_input(keys: Option<&std::path::Path>, keys_pipe: Option<&str>) -> Result<Option<ParsedKeys>, (u8, Value)> {
    if let Some(pipe_name) = keys_pipe {
        match win_sys::secret_pipe::read_pipe(pipe_name) {
            Ok(mut bytes) => {
                let parsed = std::str::from_utf8(&bytes)
                    .map_err(|e| format!("--keys-pipe is not UTF-8: {e}"))
                    .and_then(parse_keys_text);
                win_sys::secret_pipe::zeroize_bytes(&mut bytes);
                parsed.map(Some).map_err(|message| (exit::USAGE, error_json("usage", &message)))
            }
            Err(e) => Err((exit::FAILED, error_json("keys_pipe", &format!("cannot read --keys-pipe: {e}")))),
        }
    } else {
        keys.map(parse_keys).transpose().map_err(|message| (exit::USAGE, error_json("usage", &message)))
    }
}

fn restore_with_keys_and_options(
    instance_id: &str,
    previous: Option<&DriverRecord>,
    keys: Option<ParsedKeys>,
    packages: &[String],
    opts: &RestoreOptions,
) -> (u8, Value) {
    let strict_pin = opts.pin.as_ref().is_some_and(AdapterPin::has_strict_driver_pin);
    // A package that may not go stops the restore before anything changed.
    if !packages.is_empty()
        && let Err(e) = driver::check_generated_packages(instance_id, packages)
    {
        return driver_error("restore", &e);
    }
    // Written while the adapter is still on WinUSB: Windows' Bluetooth
    // reads the keys when it starts the radio.
    let written = keys.and_then(|(radio, keys)| {
        let on_winusb = driver::driver_state(instance_id).is_ok_and(|s| s.kind == driver::DriverKind::WinUsb);
        if !on_winusb || !win_sys::elevation::is_elevated() {
            return None;
        }
        Some(win_sys::bt_keys::write_keys(&radio, &keys.link, &keys.le).map_err(|e| {
            tracing::warn!("restore: writing the keys to Windows failed: {e}");
            e.to_string()
        }))
    });
    // With the keys in place, the generated packages go first: with them
    // Windows would rank WinUSB above its Bluetooth driver again.
    let removed = match remove_first("restore", instance_id, packages) {
        Ok(r) => r,
        Err((code, mut result)) => {
            add_written_keys(&mut result, written);
            return (code, result);
        }
    };
    match driver::restore_with_options(instance_id, previous, opts) {
        Ok(outcome) => {
            let pinned_ok = if strict_pin {
                outcome.matches_previous == Some(true)
            } else {
                outcome.matches_previous != Some(false)
            };
            let verified = outcome
                .state
                .as_ref()
                .is_some_and(|s| s.present && s.kind != driver::DriverKind::WinUsb && s.problem_code.is_none())
                && pinned_ok;
            let code =
                worse(if verified { exit::OK } else { exit::UNVERIFIED }, removed.as_ref().map_or(exit::OK, |r| r.0));
            let mut result = json!({
                "ok": verified,
                "command": "restore",
                "instance_id": instance_id,
                "already_restored": outcome.already_restored,
                "reboot_required": outcome.reboot_required,
                "matches_previous": outcome.matches_previous,
                "state": outcome.state.as_ref().map(StateJson::from),
            });
            add_written_keys(&mut result, written);
            add_removal(&mut result, removed);
            (code, result)
        }
        Err(e) => {
            let (code, mut result) = driver_error("restore", &e);
            add_written_keys(&mut result, written);
            add_removal(&mut result, removed);
            (code, result)
        }
    }
}

/// BlueCaster's keys from the file of `restore --keys`
#[derive(Debug, Default)]
struct KeysToWrite {
    link: Vec<win_sys::bt_keys::WindowsLinkKey>,
    /// Only when developer mode asked for them (issue #86)
    le: Vec<win_sys::bt_keys::WindowsLeKey>,
}

fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, b) in out.iter_mut().enumerate() {
        *b = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// The file of `restore --keys`: the radio, BlueCaster's link keys and, if
/// asked for, its LE keys as Windows keeps them (`windows-keys`' format)
fn parse_keys(path: &std::path::Path) -> Result<([u8; 6], KeysToWrite), String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    parse_keys_text(&text)
}

fn parse_keys_text(text: &str) -> Result<([u8; 6], KeysToWrite), String> {
    let value: Value =
        serde_json::from_str(text.trim_start_matches('\u{FEFF}')).map_err(|e| format!("--keys is not JSON: {e}"))?;
    let radio =
        value.get("radio").and_then(Value::as_str).and_then(parse_address).ok_or("--keys names no radio address")?;
    let list = |name: &str| value.get(name).and_then(Value::as_array).cloned().unwrap_or_default();
    let link = list("keys")
        .iter()
        .filter_map(|k| {
            Some(win_sys::bt_keys::WindowsLinkKey {
                address: parse_address(k.get("address")?.as_str()?)?,
                key: unhex(k.get("key")?.as_str()?)?,
            })
        })
        .collect();
    let le = list("le_keys")
        .iter()
        .filter_map(|k| {
            let number = |name: &str| k.get(name).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
            Some(win_sys::bt_keys::WindowsLeKey {
                address: parse_address(k.get("address")?.as_str()?)?,
                address_type: number("address_type"),
                ltk: unhex(k.get("ltk")?.as_str()?)?,
                key_length: number("key_length"),
                ediv: number("ediv"),
                erand: k.get("erand").and_then(Value::as_str).and_then(|t| u64::from_str_radix(t, 16).ok()),
                irk: k.get("irk").and_then(Value::as_str).and_then(unhex),
                auth_req: None,
            })
        })
        .collect();
    Ok((radio, KeysToWrite { link, le }))
}

/// What writing the keys did, in the restore's result: the devices written
/// and Windows' keys they replaced (for the core's backup)
fn add_written_keys(result: &mut Value, written: Option<Result<Option<win_sys::bt_keys::WrittenKeys>, String>>) {
    let hex = |bytes: &[u8]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let address = |a: &[u8; 6]| win_sys::bt_paired::format_address(a);
    match written {
        None => {}
        Some(Err(e)) => result["keys_error"] = json!(e),
        Some(Ok(None)) => result["keys_written"] = json!([]),
        Some(Ok(Some(w))) => {
            result["keys_written"] = json!(w.replaced.iter().map(|k| address(&k.address)).collect::<Vec<_>>());
            result["keys_same"] = json!(w.same.iter().map(address).collect::<Vec<_>>());
            result["keys_verified"] = json!(w.verified);
            result["replaced_keys"] = json!(
                w.replaced
                    .iter()
                    .map(|k| json!({ "address": address(&k.address), "key": hex(&k.key) }))
                    .collect::<Vec<_>>()
            );
            result["le_written"] = json!(w.le_replaced.iter().map(|k| address(&k.address)).collect::<Vec<_>>());
            result["le_same"] = json!(w.le_same.iter().map(address).collect::<Vec<_>>());
            result["le_verified"] = json!(w.le_verified);
            // As Windows kept them, for the core's backup
            result["replaced_le_keys"] = json!(
                w.le_replaced
                    .iter()
                    .map(|k| {
                        json!({
                            "address": address(&k.address),
                            "address_type": k.address_type,
                            "ltk": hex(&k.ltk),
                            "key_length": k.key_length,
                            "ediv": k.ediv,
                            "erand": k.erand.map(|r| format!("{r:016x}")),
                            "irk": k.irk.map(|i| hex(&i)),
                            "auth_req": k.auth_req,
                        })
                    })
                    .collect::<Vec<_>>()
            );
        }
    }
}

/// The result as the log may show it: lists of keys and of devices by
/// their number only (no address or key in a log)
fn without_keys(result: &Value) -> Value {
    let mut shown = result.clone();
    for field in
        ["keys", "le_keys", "replaced_keys", "replaced_le_keys", "keys_written", "keys_same", "le_written", "le_same"]
    {
        if let Some(list) = result.get(field).and_then(Value::as_array) {
            shown[field] = json!(list.len());
        }
    }
    // The adapter's instance ID ends in its USB serial number, often its
    // Bluetooth address: every one, at any depth (a move's assign result,
    // a composite adapter's functions)
    mask_instance_ids(&mut shown);
    shown
}

fn mask_instance_ids(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, item) in map.iter_mut() {
                if k == "instance_id" && item.is_string() {
                    *item = Value::from("<adapter>");
                } else {
                    mask_instance_ids(item);
                }
            }
        }
        Value::Array(list) => list.iter_mut().for_each(mask_instance_ids),
        _ => {}
    }
}

/// What to do with one file of `restore --records`
#[derive(Debug, PartialEq)]
enum RecordPlan {
    Restore {
        instance_id: String,
    },
    /// Nothing to restore; `remove`: the record is of no use any more
    Skip {
        reason: &'static str,
        remove: bool,
    },
}

fn plan_record(text: &str) -> RecordPlan {
    let Ok(value) = serde_json::from_str::<Value>(text.trim_start_matches('\u{FEFF}')) else {
        return RecordPlan::Skip { reason: "not_a_record", remove: false };
    };
    let Some(instance_id) = value.get("instance_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
        return RecordPlan::Skip { reason: "not_a_record", remove: false };
    };
    // The adapter was on WinUSB (Zadig's, or another tool's) before BlueCaster
    // was asked to assign it: nothing of BlueCaster's to undo
    if value.get("already_winusb").and_then(Value::as_bool) == Some(true) {
        return RecordPlan::Skip { reason: "winusb_before", remove: true };
    }
    RecordPlan::Restore { instance_id: instance_id.to_string() }
}

/// The more telling exit code of two adapters
fn worse(a: u8, b: u8) -> u8 {
    let rank = |c: u8| match c {
        exit::OK => 0,
        exit::NO_DEVICE => 1,
        exit::UNVERIFIED => 2,
        exit::FAILED => 3,
        _ => 4,
    };
    if rank(b) > rank(a) { b } else { a }
}

/// The records in `dir` and what to do with each (no folder: none)
fn read_records(dir: &std::path::Path) -> Result<Vec<(PathBuf, RecordPlan)>, (u8, Value)> {
    let mut paths: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("json")))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err((exit::FAILED, error_json("records", &format!("cannot read {}: {e}", dir.display())))),
    };
    paths.sort();
    Ok(paths
        .into_iter()
        .map(|p| {
            let plan = match std::fs::read_to_string(&p) {
                Ok(text) => plan_record(&text),
                Err(_) => RecordPlan::Skip { reason: "unreadable", remove: false },
            };
            (p, plan)
        })
        .collect())
}

/// A Bluetooth adapter on WinUSB: by its Bluetooth class, or its interface
/// read through WinUSB. Not `looks_like_bluetooth`, which takes any WinUSB
/// device: a device put on WinUSB for something else is not ours to touch.
fn winusb_bluetooth(d: &UsbDevice) -> bool {
    d.driver_kind == driver::DriverKind::WinUsb
        && (d.has_bluetooth_compat_id()
            || d.usb_class == Some(usb_adapters::UsbClass::BLUETOOTH)
            || d.winusb_bluetooth().is_some())
}

/// Of the Bluetooth adapters on WinUSB, those no record gives back
fn without_record(on_winusb: Vec<String>, plans: &[(PathBuf, RecordPlan)]) -> Vec<String> {
    let recorded: Vec<&str> = plans
        .iter()
        .filter_map(|(_, plan)| match plan {
            RecordPlan::Restore { instance_id } => Some(instance_id.as_str()),
            RecordPlan::Skip { .. } => None,
        })
        .collect();
    on_winusb.into_iter().filter(|id| !recorded.iter().any(|r| r.eq_ignore_ascii_case(id))).collect()
}

fn unrecorded_adapters(plans: &[(PathBuf, RecordPlan)]) -> Result<Vec<String>, (u8, Value)> {
    let devices =
        usb_adapters::enumerate(true).map_err(|e| (exit::FAILED, error_json("enumeration", &e.to_string())))?;
    let ids = devices.iter().filter(|d| winusb_bluetooth(d)).map(|d| d.instance_id.clone()).collect();
    Ok(without_record(ids, plans))
}

/// `unrecorded --records <dir>`: the Bluetooth adapters on WinUSB without
/// a record; exit code 4 when there is none
fn list_unrecorded(dir: &std::path::Path) -> (u8, Value) {
    let ids = match read_records(dir).and_then(|plans| unrecorded_adapters(&plans)) {
        Ok(ids) => ids,
        Err(e) => return e,
    };
    let code = if ids.is_empty() { exit::NO_DEVICE } else { exit::OK };
    (code, json!({ "ok": true, "command": "unrecorded", "adapters": ids }))
}

/// `restore --records <dir>`: every recorded adapter; a record is deleted
/// once its adapter is back on its own driver. An unplugged adapter keeps
/// its record (exit code 4 for the whole run). `unrecorded`: also the
/// Bluetooth adapters on WinUSB without a record, Windows choosing their
/// driver.
fn restore_records(dir: &std::path::Path, unrecorded: bool) -> (u8, Value) {
    let plans = match read_records(dir) {
        Ok(p) => p,
        Err(e) => return e,
    };
    let others = if unrecorded {
        match unrecorded_adapters(&plans) {
            Ok(ids) => ids,
            Err(e) => return e,
        }
    } else {
        Vec::new()
    };
    if (!others.is_empty() || plans.iter().any(|(_, plan)| matches!(plan, RecordPlan::Restore { .. })))
        && !win_sys::elevation::is_elevated()
    {
        return driver_error("restore", &DriverError::NotElevated);
    }
    let mut code = exit::OK;
    let mut adapters = Vec::new();
    for (path, plan) in plans {
        let (one, mut result, remove) = match plan {
            RecordPlan::Restore { instance_id } => {
                let (one, result) =
                    restore(&instance_id, Some(&format!("@{}", path.display())), None, None, None, None, &[]);
                (one, result, one == exit::OK)
            }
            RecordPlan::Skip { reason, remove } => (exit::OK, json!({ "ok": true, "skipped": reason }), remove),
        };
        if remove && let Err(e) = std::fs::remove_file(&path) {
            tracing::warn!("cannot delete the record {}: {e}", path.display());
        }
        result["record"] = json!(path.display().to_string());
        result["exit_code"] = json!(one);
        code = worse(code, one);
        adapters.push(result);
    }
    for id in others {
        let (one, mut result) = restore(&id, None, None, None, None, None, &[]);
        result["unrecorded"] = json!(true);
        result["exit_code"] = json!(one);
        code = worse(code, one);
        adapters.push(result);
    }
    (
        code,
        json!({
            "ok": code == exit::OK,
            "command": "restore",
            "records": dir.display().to_string(),
            "adapters": adapters,
        }),
    )
}

/// The record from `--previous`: JSON text or @file, either the record
/// itself or a whole `assign` result holding it as "previous"
fn parse_previous(arg: &str) -> Result<DriverRecord, String> {
    let text = match arg.strip_prefix('@') {
        Some(path) => std::fs::read_to_string(path).map_err(|e| format!("cannot read {path}: {e}"))?,
        None => arg.to_string(),
    };
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{FEFF}'))
        .map_err(|e| format!("--previous is not JSON: {e}"))?;
    let record = match value.get("previous") {
        Some(inner) if inner.is_object() => inner.clone(),
        _ => value,
    };
    let record: RecordJson =
        serde_json::from_value(record).map_err(|e| format!("--previous is not a driver record: {e}"))?;
    Ok(record.into())
}

fn driver_error_code_and_kind(e: &DriverError) -> (u8, &'static str) {
    match e {
        DriverError::NotElevated => (exit::NOT_ELEVATED, "not_elevated"),
        DriverError::DeviceNotFound(_) => (exit::NO_DEVICE, "device_not_found"),
        DriverError::NotUsb(_) => (exit::NO_DEVICE, "not_usb"),
        DriverError::WinUsbInfMissing(_) => (exit::FAILED, "winusb_inf_missing"),
        DriverError::WinUsbModelNotFound { .. } => (exit::FAILED, "winusb_model_not_found"),
        DriverError::PackageRefused { .. } => (exit::FAILED, "package_refused"),
        DriverError::PinnedDriverGuard(_) => (exit::FAILED, "pinned_driver_guard"),
        DriverError::UnsupportedAdapter(_) => (exit::UNVERIFIED, "unsupported_adapter"),
        DriverError::BootRecoveryNotInstalled(_) => (exit::UNVERIFIED, "boot_recovery_missing"),
        DriverError::Journal(_) => (exit::FAILED, "journal"),
        DriverError::Win32 { .. } => (exit::FAILED, "win32"),
    }
}

fn broker_driver_error(command: &str, e: &DriverError) -> win_sys::driver_broker::BrokerResponse {
    let (code, kind) = driver_error_code_and_kind(e);
    tracing::error!("{command}: {e}");
    let (package, reason) = match e {
        DriverError::PackageRefused { name, reason } => (Some(name.clone()), Some(reason.as_str().to_string())),
        _ => (None, None),
    };
    win_sys::driver_broker::BrokerResponse {
        exit_code: code,
        result: win_sys::driver_broker::BrokerResult::Error {
            ok: false,
            failed_command: Some(command.to_string()),
            error: win_sys::driver_broker::BrokerErrorDetail {
                kind: kind.to_string(),
                message: e.to_string(),
                rollback: e.rollback().map(|r| r.as_str().to_string()),
                step: e.step().map(str::to_string),
                win32: e.win32_code(),
                package,
                reason,
            },
        },
    }
}

fn driver_error(command: &str, e: &DriverError) -> (u8, Value) {
    let (code, kind) = driver_error_code_and_kind(e);
    tracing::error!("{command}: {e}");
    let mut v = error_json(kind, &e.to_string());
    v["command"] = json!(command);
    if let DriverError::PackageRefused { name, reason } = e {
        v["error"]["package"] = json!(name);
        v["error"]["reason"] = json!(reason.as_str());
    }
    add_error_details(&mut v, e.rollback(), e.step(), e.win32_code());
    (code, v)
}

/// For the core to tell the cause: whether the adapter is back on its
/// driver, the step that failed and its error code
fn add_error_details(v: &mut Value, rollback: Option<driver::Rollback>, step: Option<&str>, win32: Option<u32>) {
    if let Some(r) = rollback {
        v["error"]["rollback"] = json!(r.as_str());
    }
    if let Some(step) = step {
        v["error"]["step"] = json!(step);
    }
    if let Some(code) = win32 {
        v["error"]["win32"] = json!(code);
    }
}

fn error_json(kind: &str, message: &str) -> Value {
    json!({ "ok": false, "error": { "kind": kind, "message": message } })
}

/// The driver record as JSON (passed back to `restore --previous`)
#[derive(Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
struct RecordJson {
    inf_name: String,
    inf_section: String,
    version: String,
    service: String,
    provider: String,
    description: String,
    class_guid: String,
    lower_filters: Vec<String>,
}

impl From<&DriverRecord> for RecordJson {
    fn from(r: &DriverRecord) -> Self {
        RecordJson {
            inf_name: r.inf_name.clone(),
            inf_section: r.inf_section.clone(),
            version: r.version.clone(),
            service: r.service.clone(),
            provider: r.provider.clone(),
            description: r.description.clone(),
            class_guid: r.class_guid.clone(),
            lower_filters: r.lower_filters.clone(),
        }
    }
}

impl From<RecordJson> for DriverRecord {
    fn from(r: RecordJson) -> Self {
        DriverRecord {
            inf_name: r.inf_name,
            inf_section: r.inf_section,
            version: r.version,
            service: r.service,
            provider: r.provider,
            description: r.description,
            class_guid: r.class_guid,
            lower_filters: r.lower_filters,
        }
    }
}

#[derive(Serialize)]
struct DriverJson {
    service: String,
    inf_name: String,
    inf_section: String,
    version: String,
    provider: String,
    description: String,
    class_name: String,
    class_guid: String,
    lower_filters: Vec<String>,
}

impl From<&DriverInfo> for DriverJson {
    fn from(d: &DriverInfo) -> Self {
        DriverJson {
            service: d.service.clone(),
            inf_name: d.inf_name.clone(),
            inf_section: d.inf_section.clone(),
            version: d.version.clone(),
            provider: d.provider.clone(),
            description: d.description.clone(),
            class_name: d.class_name.clone(),
            class_guid: d.class_guid.clone(),
            lower_filters: d.lower_filters.clone(),
        }
    }
}

#[derive(Serialize)]
struct StateJson {
    instance_id: String,
    present: bool,
    kind: &'static str,
    driver: DriverJson,
    problem_code: Option<u32>,
    interface_guids: Vec<String>,
    bluecaster_interface: bool,
    status: StatusJson,
}

impl From<&DriverState> for StateJson {
    fn from(s: &DriverState) -> Self {
        StateJson {
            instance_id: s.instance_id.clone(),
            present: s.present,
            kind: s.kind.as_str(),
            driver: DriverJson::from(&s.driver),
            problem_code: s.problem_code,
            interface_guids: s.interface_guids.clone(),
            bluecaster_interface: s.has_bluecaster_interface(),
            status: StatusJson::from(&s.status),
        }
    }
}

/// Device Manager's status of a device node
#[derive(Serialize)]
struct StatusJson {
    started: bool,
    driver_loaded: bool,
    /// A driver change waits for a restart (of the device or Windows)
    need_restart: bool,
    disabled: bool,
    problem_code: Option<u32>,
    /// The NTSTATUS behind the problem
    problem_status: Option<u32>,
}

impl From<&DevNodeStatus> for StatusJson {
    fn from(s: &DevNodeStatus) -> Self {
        StatusJson {
            started: s.started,
            driver_loaded: s.driver_loaded,
            need_restart: s.need_restart,
            disabled: s.disabled(),
            problem_code: s.problem,
            problem_status: s.problem_status,
        }
    }
}

/// A function of a composite adapter (an `MI_xx` child)
#[derive(Serialize)]
struct FunctionJson {
    instance_id: String,
    interface: Option<u8>,
    /// From its compatible IDs, "E0/01/01"
    class: Option<String>,
    kind: &'static str,
    service: String,
    status: StatusJson,
}

impl From<&UsbFunction> for FunctionJson {
    fn from(f: &UsbFunction) -> Self {
        FunctionJson {
            instance_id: f.instance_id.clone(),
            interface: f.interface,
            class: f.class.map(|c| c.to_string()),
            kind: f.driver_kind.as_str(),
            service: f.driver.service.clone(),
            status: StatusJson::from(&f.status),
        }
    }
}

#[derive(Serialize)]
struct ProbeJson {
    ok: bool,
    /// Interface 0 class, "E0/01/01"
    class: Option<String>,
    hci_endpoints: Option<bool>,
    /// Why it could not be read ("open failed (error 5)": in use)
    error: Option<String>,
}

#[derive(Serialize)]
struct AdapterJson {
    instance_id: String,
    /// "0BDA:8771"
    id: String,
    vid: u16,
    pid: u16,
    name: String,
    bus_reported_name: Option<String>,
    manufacturer: String,
    /// From the compatible IDs, "E0/01/01"
    usb_class: Option<String>,
    kind: &'static str,
    driver: DriverJson,
    problem_code: Option<u32>,
    /// WinUSB devices: interface 0 read through WinUSB
    probe: Option<ProbeJson>,
    /// "standard" (E0/01/01) or "vendor" (FF/01/01 with HCI endpoints),
    /// from the WinUSB probe
    bluetooth_interface: Option<&'static str>,
    /// 3-tier fail-closed policy support level ("verified", "experimental", "unknown")
    support_level: &'static str,
    looks_like_bluetooth: bool,
    status: StatusJson,
    /// A composite device's functions
    functions: Vec<FunctionJson>,
}

impl From<&UsbDevice> for AdapterJson {
    fn from(d: &UsbDevice) -> Self {
        AdapterJson {
            instance_id: d.instance_id.clone(),
            id: format!("{:04X}:{:04X}", d.vid, d.pid),
            vid: d.vid,
            pid: d.pid,
            name: d.name.clone(),
            bus_reported_name: d.bus_reported_name.clone(),
            manufacturer: d.manufacturer.clone(),
            usb_class: d.usb_class.map(|c| c.to_string()),
            kind: d.driver_kind.as_str(),
            driver: DriverJson::from(&d.driver),
            problem_code: d.problem_code,
            probe: d.probe.as_ref().map(|p| match p {
                Ok(p) => ProbeJson {
                    ok: true,
                    class: Some(p.class.to_string()),
                    hci_endpoints: Some(p.hci_endpoints),
                    error: None,
                },
                Err(e) => ProbeJson { ok: false, class: None, hci_endpoints: None, error: Some(e.clone()) },
            }),
            bluetooth_interface: d.winusb_bluetooth().map(|vendor| if vendor { "vendor" } else { "standard" }),
            support_level: classify_vid_pid(d.vid, d.pid).level.as_str(),
            looks_like_bluetooth: d.looks_like_bluetooth(),
            status: StatusJson::from(&d.status),
            functions: d.functions.iter().map(FunctionJson::from).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_file_gives_link_and_le_keys() {
        let ltk = "00112233445566778899aabbccddeeff";
        let text = format!(
            r#"{{"radio":"AA:BB:CC:DD:EE:FF",
                "keys":[{{"address":"11:22:33:44:55:66","key":"{ltk}"}},{{"address":"bad","key":"{ltk}"}}],
                "le_keys":[{{"address":"C0:11:22:33:44:55","address_type":1,"ltk":"{ltk}","key_length":16,
                             "ediv":4660,"erand":"0102030405060708","irk":null}}]}}"#
        );
        let (radio, keys) = parse_keys_text(&text).unwrap();
        assert_eq!(radio, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF]);
        assert_eq!(keys.link.len(), 1);
        assert_eq!(keys.le.len(), 1);
        let le = &keys.le[0];
        assert_eq!((le.address_type, le.key_length, le.ediv), (Some(1), Some(16), Some(4660)));
        assert_eq!(le.erand, Some(0x0102_0304_0506_0708));
        assert_eq!(le.irk, None);
        assert_eq!(le.ltk[15], 0xFF);
        // A file without LE keys writes none
        let (_, keys) = parse_keys_text(r#"{"radio":"AA:BB:CC:DD:EE:FF","keys":[]}"#).unwrap();
        assert!(keys.le.is_empty());
        assert!(parse_keys_text(r#"{"keys":[]}"#).is_err());
    }

    #[test]
    fn no_address_or_key_reaches_the_log() {
        let result = json!({
            "ok": true,
            "keys_written": ["11:22:33:44:55:66"],
            "keys_same": [],
            "keys_verified": 1,
            "replaced_keys": [{ "address": "11:22:33:44:55:66", "key": "00" }],
            "le_written": ["C0:11:22:33:44:55"],
            "le_same": [],
            "replaced_le_keys": [{ "address": "C0:11:22:33:44:55", "ltk": "00" }],
        });
        let shown = without_keys(&result).to_string();
        assert!(!shown.contains("11:22") && !shown.contains("\"00\""), "{shown}");
        assert_eq!(without_keys(&result)["keys_written"], 1);
        assert_eq!(without_keys(&result)["le_written"], 1);
    }

    fn args(s: &[&str]) -> Result<Args, String> {
        parse_args(&s.iter().map(|a| a.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn unrecorded_are_those_no_record_restores() {
        let plans = vec![
            (PathBuf::from("a.json"), RecordPlan::Restore { instance_id: r"USB\VID_0BDA&PID_8771\A".into() }),
            (PathBuf::from("b.json"), RecordPlan::Skip { reason: "winusb_before", remove: true }),
        ];
        let on_winusb = vec![r"usb\vid_0bda&pid_8771\a".to_string(), r"USB\VID_0A12&PID_0001\B".to_string()];
        assert_eq!(without_record(on_winusb, &plans), [r"USB\VID_0A12&PID_0001\B"]);
        assert!(without_record(Vec::new(), &plans).is_empty());
    }

    #[test]
    fn log_options_come_out_first() {
        let argv: Vec<String> = ["assign", "--log", r"C:\l\bluecaster-driver.log", "X", "--verbose", "--out", "o.json"]
            .map(String::from)
            .into();
        let (log, verbose, rest) = log_args(argv);
        assert_eq!(log, Some(PathBuf::from(r"C:\l\bluecaster-driver.log")));
        assert!(verbose);
        assert_eq!(rest, ["assign", "X", "--out", "o.json"]);
        let (log, verbose, _) = log_args(vec!["list".into()]);
        assert_eq!((log, verbose), (None, false));
    }

    #[test]
    fn remove_cable_command_line() {
        assert_eq!(
            args(&["remove-cable", r"C:\VB\VBCABLE_Setup_x64.exe", "--hifi", "--out", "o.json"]).unwrap(),
            Args {
                command: Command::RemoveCable { setup: PathBuf::from(r"C:\VB\VBCABLE_Setup_x64.exe"), hifi: true },
                out: Some(PathBuf::from("o.json")),
                out_pipe: None,
            }
        );
        assert_eq!(
            args(&["remove-cable", "s.exe"]).unwrap().command,
            Command::RemoveCable { setup: PathBuf::from("s.exe"), hifi: false }
        );
        assert!(args(&["remove-cable"]).is_err());
        assert!(args(&["list", "--hifi"]).is_err());
        let own = std::path::Path::new(r"C:\Program Files\VB\CABLEHiFi\VBCABLE_Setup_x64.exe");
        let package = std::path::Path::new(r"C:\Program Files (x86)\VB\ASIOBridge\HiFiCableAsioBridgeSetup.exe");
        assert_eq!(remove_args(own, false), ["-u", "-h"]);
        assert_eq!(remove_args(own, true), ["-h", "-u", "-H"]);
        assert_eq!(remove_args(package, true), ["-r", "-h", "-u"]);
    }

    #[test]
    fn command_line() {
        assert_eq!(args(&["list"]).unwrap(), Args { command: Command::List { all: false }, out: None, out_pipe: None });
        assert_eq!(
            args(&["list", "--all", "--out", r"C:\t\r.json"]).unwrap(),
            Args { command: Command::List { all: true }, out: Some(PathBuf::from(r"C:\t\r.json")), out_pipe: None }
        );
        assert_eq!(
            args(&[
                "assign",
                r"USB\VID_0BDA&PID_8771\1",
                "--allow-untested",
                "--skip-recovery-check",
                "--force-unsupported"
            ])
            .unwrap()
            .command,
            Command::Assign {
                instance_id: r"USB\VID_0BDA&PID_8771\1".into(),
                journal: None,
                pin: None,
                allow_untested: true,
                allow_experimental: false,
                force_unsupported: true,
                skip_recovery_check: true,
            }
        );
        assert_eq!(
            args(&["restore", "X", "--previous", "{}"]).unwrap().command,
            Command::Restore {
                instance_id: "X".into(),
                previous: Some("{}".into()),
                keys: None,
                keys_pipe: None,
                journal: None,
                pin: None,
                packages: vec![],
            }
        );
        assert_eq!(
            args(&["restore", "X"]).unwrap().command,
            Command::Restore {
                instance_id: "X".into(),
                previous: None,
                keys: None,
                keys_pipe: None,
                journal: None,
                pin: None,
                packages: vec![],
            }
        );
        assert_eq!(
            args(&["restore", "X", "--keys-pipe", r"\\.\pipe\BluetoothHiFi-Keys-1-1"]).unwrap().command,
            Command::Restore {
                instance_id: "X".into(),
                previous: None,
                keys: None,
                keys_pipe: Some(r"\\.\pipe\BluetoothHiFi-Keys-1-1".into()),
                journal: None,
                pin: None,
                packages: vec![],
            }
        );
        assert_eq!(
            args(&["restore-dirty", "--journal", r"C:\j.json", "--dry-run"]).unwrap().command,
            Command::RestoreDirty { journal: Some(PathBuf::from(r"C:\j.json")), dry_run: true }
        );
        assert!(args(&["restore", "--records", "D", "--keys", "k.json"]).is_err());
        assert!(args(&["assign", "X", "--keys", "k.json"]).is_err());
        assert!(args(&[]).is_err());
        assert!(args(&["assign"]).is_err());
        assert!(args(&["assign", "X", "Y"]).is_err());
        assert!(args(&["assign", "X", "--previous", "{}"]).is_err());
        assert!(args(&["list", "--out"]).is_err());
        assert!(args(&["list", "--force"]).is_err());
        assert!(args(&["format"]).is_err());
        assert_eq!(
            args(&["restore", "--records", r"C:\u\BlueCaster\driver", "--out", "o.json"]).unwrap(),
            Args {
                command: Command::RestoreRecords { dir: PathBuf::from(r"C:\u\BlueCaster\driver"), unrecorded: false },
                out: Some(PathBuf::from("o.json")),
                out_pipe: None,
            }
        );
        assert!(args(&["restore", "--records"]).is_err());
        assert!(args(&["restore", "X", "--records", "D"]).is_err());
        assert!(args(&["restore", "--records", "D", "--previous", "{}"]).is_err());
        assert!(args(&["list", "--records", "D"]).is_err());
        assert_eq!(
            args(&["restore", "--records", "D", "--unrecorded"]).unwrap().command,
            Command::RestoreRecords { dir: PathBuf::from("D"), unrecorded: true }
        );
        assert_eq!(
            args(&["unrecorded", "--records", "D"]).unwrap().command,
            Command::Unrecorded { dir: PathBuf::from("D") }
        );
        assert!(args(&["unrecorded"]).is_err());
        assert!(args(&["restore", "X", "--unrecorded"]).is_err());
        assert!(args(&["list", "--unrecorded"]).is_err());
        assert_eq!(
            args(&["windows-keys", "00:1A:7D:da:71:13"]).unwrap().command,
            Command::WindowsKeys { radio: [0x00, 0x1A, 0x7D, 0xDA, 0x71, 0x13] }
        );
        assert!(args(&["windows-keys"]).is_err());
        assert!(args(&["windows-keys", "00:1A:7D:DA:71"]).is_err());
        assert!(args(&["windows-keys", "00:1A:7D:DA:71:1G"]).is_err());
    }

    #[test]
    fn record_plans() {
        let assigned = json!({
            "ok": true, "command": "assign", "instance_id": r"USB\VID_2357&PID_0604\E848B8C82000",
            "already_winusb": false, "previous": { "inf_name": "oem91.inf", "service": "BTHUSB" },
        });
        assert_eq!(
            plan_record(&format!("\u{FEFF}{assigned}")),
            RecordPlan::Restore { instance_id: r"USB\VID_2357&PID_0604\E848B8C82000".into() }
        );
        let mut before = assigned.clone();
        before["already_winusb"] = json!(true);
        assert_eq!(plan_record(&before.to_string()), RecordPlan::Skip { reason: "winusb_before", remove: true });
        assert_eq!(plan_record("null"), RecordPlan::Skip { reason: "not_a_record", remove: false });
        assert_eq!(plan_record("{}"), RecordPlan::Skip { reason: "not_a_record", remove: false });
        assert_eq!(plan_record("garbage"), RecordPlan::Skip { reason: "not_a_record", remove: false });
    }

    #[test]
    fn worst_exit_code() {
        assert_eq!(worse(exit::OK, exit::OK), exit::OK);
        assert_eq!(worse(exit::OK, exit::NO_DEVICE), exit::NO_DEVICE);
        assert_eq!(worse(exit::UNVERIFIED, exit::NO_DEVICE), exit::UNVERIFIED);
        assert_eq!(worse(exit::UNVERIFIED, exit::FAILED), exit::FAILED);
        assert_eq!(worse(exit::NOT_ELEVATED, exit::FAILED), exit::NOT_ELEVATED);
    }

    #[test]
    fn records_folder_without_work() {
        // A missing folder, and records with nothing to restore: no elevation
        // needed, the useless record goes, the unreadable one stays
        let (code, v) = restore_records(std::path::Path::new(r"Z:\no\such\folder"), false);
        assert_eq!(code, exit::OK);
        assert_eq!(v["adapters"].as_array().unwrap().len(), 0);
        let dir = std::env::temp_dir().join(format!("bluecaster_driver_records_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.json"), r#"{"instance_id":"USB\\X","already_winusb":true}"#).unwrap();
        std::fs::write(dir.join("b.json"), "not json").unwrap();
        std::fs::write(dir.join("c.txt"), "ignored").unwrap();
        let (code, v) = restore_records(&dir, false);
        assert_eq!(code, exit::OK);
        assert_eq!(v["adapters"].as_array().unwrap().len(), 2);
        assert!(!dir.join("a.json").exists());
        assert!(dir.join("b.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn previous_record_roundtrip() {
        let record = DriverRecord {
            inf_name: "oem28.inf".into(),
            inf_section: "ibtusb.NT".into(),
            version: "24.40.11.1".into(),
            service: "BTHUSB".into(),
            provider: "Intel Corporation".into(),
            description: "インテル(R) ワイヤレス Bluetooth(R)".into(),
            class_guid: "{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}".into(),
            lower_filters: vec!["ibtusb".into()],
        };
        let text = serde_json::to_string(&RecordJson::from(&record)).unwrap();
        assert_eq!(parse_previous(&text).unwrap(), record);
        // The whole assign result is accepted too
        let assign_result = json!({ "ok": true, "command": "assign", "previous": RecordJson::from(&record) });
        assert_eq!(parse_previous(&assign_result.to_string()).unwrap(), record);
        // Missing fields are empty, unknown ones ignored
        let partial = parse_previous(r#"{"inf_name":"bth.inf","service":"BTHUSB","extra":1}"#).unwrap();
        assert_eq!(partial.inf_name, "bth.inf");
        assert_eq!(partial.version, "");
        assert!(parse_previous("not json").is_err());
        assert!(parse_previous(r#"{"inf_name": 5}"#).is_err());
    }

    #[test]
    fn previous_from_file() {
        let path = std::env::temp_dir().join(format!("bluecaster_driver_prev_{}.json", std::process::id()));
        // With a BOM, as PowerShell's Out-File writes it
        std::fs::write(&path, "\u{FEFF}{\"inf_name\":\"bth.inf\",\"version\":\"10.0.1\",\"service\":\"BTHUSB\"}")
            .unwrap();
        let record = parse_previous(&format!("@{}", path.display())).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(record.service, "BTHUSB");
        assert!(parse_previous("@Z:\\missing\\file.json").is_err());
    }

    #[test]
    fn repair_and_move_command_lines() {
        assert_eq!(
            args(&["repair", "X", "--action", "restart"]).unwrap().command,
            Command::Repair { instance_id: "X".into(), goal: RepairGoal::Restart }
        );
        assert_eq!(
            args(&["repair", "X", "--action", "enable", "--out", "o.json"]).unwrap().command,
            Command::Repair { instance_id: "X".into(), goal: RepairGoal::Enable }
        );
        assert!(args(&["repair", "X"]).is_err());
        assert!(args(&["repair", "X", "--action", "format"]).is_err());
        assert!(args(&["repair", "--action", "restart"]).is_err());
        assert!(args(&["assign", "X", "--action", "restart"]).is_err());
        assert_eq!(
            args(&["move", "P", "--function", "P&MI_00"]).unwrap().command,
            Command::Move { instance_id: "P".into(), function: "P&MI_00".into(), packages: vec![] }
        );
        assert!(args(&["move", "P"]).is_err());
        assert!(args(&["assign", "P", "--function", "F"]).is_err());
    }

    #[test]
    fn package_removal_command_lines() {
        let names = |n: &[&str]| n.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            args(&["remove-packages", "X", "--remove-package", "oem14.inf", "--remove-package", "oem97.inf"])
                .unwrap()
                .command,
            Command::RemovePackages { instance_id: "X".into(), packages: names(&["oem14.inf", "oem97.inf"]) }
        );
        assert_eq!(
            args(&["restore", "X", "--previous", "{}", "--remove-package", "oem14.inf"]).unwrap().command,
            Command::Restore {
                instance_id: "X".into(),
                previous: Some("{}".into()),
                keys: None,
                keys_pipe: None,
                journal: None,
                pin: None,
                packages: names(&["oem14.inf"]),
            }
        );
        assert_eq!(
            args(&["move", "P", "--function", "F", "--remove-package", "oem20.inf"]).unwrap().command,
            Command::Move { instance_id: "P".into(), function: "F".into(), packages: names(&["oem20.inf"]) }
        );
        // Nothing named, or named where nothing is removed
        assert!(args(&["remove-packages", "X"]).is_err());
        assert!(args(&["remove-packages", "--remove-package", "oem14.inf"]).is_err());
        assert!(args(&["remove-packages", "X", "--remove-package"]).is_err());
        assert!(args(&["assign", "X", "--remove-package", "oem14.inf"]).is_err());
        assert!(args(&["restore", "--records", "D", "--remove-package", "oem14.inf"]).is_err());
    }

    #[test]
    fn a_refused_package_is_reported_with_its_reason() {
        let e = DriverError::PackageRefused {
            name: "winusb.inf".into(),
            reason: win_sys::generated_package::Refusal::BadName,
        };
        let (code, v) = driver_error("remove-packages", &e);
        assert_eq!(code, exit::FAILED);
        assert_eq!(
            (&v["error"]["kind"], &v["error"]["package"], &v["error"]["reason"]),
            (&json!("package_refused"), &json!("winusb.inf"), &json!("bad_name"))
        );
    }

    #[test]
    fn no_instance_id_reaches_the_log_at_any_depth() {
        let result = json!({
            "instance_id": r"USB\VID_0E8D&PID_0616\E848B8C82000",
            "assign": { "instance_id": "A", "state": { "instance_id": "B" } },
            "adapters": [{ "instance_id": "C", "functions": [{ "instance_id": "D", "interface": 0 }] }],
        });
        let shown = without_keys(&result).to_string();
        for id in ["E848B8C82000", "\"A\"", "\"B\"", "\"C\"", "\"D\""] {
            assert!(!shown.contains(id), "{shown}");
        }
        assert_eq!(without_keys(&result)["adapters"][0]["functions"][0]["interface"], 0);
    }

    #[test]
    fn errors_name_the_step_code_and_rollback() {
        let mut v = error_json("win32", "DiInstallDevice failed");
        add_error_details(&mut v, Some(driver::Rollback::NotNeeded), Some("DiInstallDevice"), Some(0xE000_0248));
        assert_eq!(v["error"]["step"], "DiInstallDevice");
        assert_eq!(v["error"]["win32"], 0xE000_0248_u32);
        assert_eq!(v["error"]["rollback"], "not_needed");
        let (_, v) = driver_error("assign", &DriverError::WinUsbInfMissing("x".into()));
        assert!(v["error"].get("rollback").is_none() && v["error"].get("win32").is_none());
        assert!(v["error"].get("step").is_none());
    }

    #[test]
    fn errors_map_to_exit_codes() {
        assert_eq!(driver_error("assign", &DriverError::NotElevated).0, exit::NOT_ELEVATED);
        assert_eq!(driver_error("assign", &DriverError::DeviceNotFound("X".into())).0, exit::NO_DEVICE);
        let (code, v) = driver_error(
            "assign",
            &DriverError::WinUsbModelNotFound { class: "{X}".into(), rollback: driver::Rollback::Restored },
        );
        assert_eq!(code, exit::FAILED);
        assert_eq!(v["error"]["kind"], "winusb_model_not_found");
        assert_eq!(v["error"]["rollback"], "restored");
        assert_eq!(v["ok"], false);
    }

    #[test]
    fn broker_command_lines_and_dispatch_reject_bad_mac() {
        use win_sys::driver_broker::{BrokerRequest, BrokerResult};
        assert_eq!(args(&["broker-service"]).unwrap().command, Command::BrokerService);
        assert_eq!(args(&["broker-pipe"]).unwrap().command, Command::BrokerPipe { pipe: None });
        assert_eq!(
            args(&["broker-pipe", "--pipe", r"\\.\pipe\BlueCaster-Test"]).unwrap().command,
            Command::BrokerPipe { pipe: Some(r"\\.\pipe\BlueCaster-Test".into()) }
        );
        assert!(args(&["list", "--pipe", r"\\.\pipe\BlueCaster-Test"]).is_err());

        assert_eq!(
            args(&["write-windows-keys", "X", "--keys-pipe", r"\\.\pipe\BluetoothHiFi-Keys-1-1"]).unwrap().command,
            Command::WriteWindowsKeys { instance_id: "X".into(), keys_pipe: r"\\.\pipe\BluetoothHiFi-Keys-1-1".into() }
        );
        assert!(args(&["write-windows-keys", "X"]).is_err());

        let medium_caller = win_sys::pipe_peer::ClientIdentity {
            pid: 1001,
            session_id: 1,
            user_sid: "S-1-5-21-1-2-3-1001".into(),
            elevated: false,
            integrity: win_sys::pipe_peer::INTEGRITY_MEDIUM,
            image: None,
        };
        let resp = dispatch_broker_request(
            &medium_caller,
            BrokerRequest::GuardBtAudioProfiles { mac: "not-a-mac".into(), disable: true },
        );
        assert_eq!(resp.exit_code, exit::USAGE);
        assert!(matches!(resp.result, BrokerResult::Error { ref error, .. } if error.kind == "broker_rejected"));

        let bad_target = dispatch_broker_request(
            &medium_caller,
            BrokerRequest::AssignWinUsb {
                instance_id: r"PCI\VEN_8086&DEV_2723\1".into(),
                allow_untested: true,
                allow_experimental: false,
                force_unsupported: false,
                skip_recovery_check: false,
            },
        );
        assert_eq!(bad_target.exit_code, exit::USAGE);
        assert!(matches!(bad_target.result, BrokerResult::Error { ref error, .. } if error.kind == "broker_rejected"));
    }
}
