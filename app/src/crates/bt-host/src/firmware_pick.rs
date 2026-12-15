//! Which firmware file a chip loader takes, checked before it is used
//!
//! Every loader asks for its files by name (crate::bringup::FileReader).
//! The order, the same for every vendor:
//!
//! 1. the firmware folder, then its vendor subfolder ("mediatek\"): the
//!    user's own file is the explicit choice
//! 2. the vendor's Windows driver: first the driver store packages whose INF
//!    lists the adapter's own USB ID (crate::driver_package: the right file
//!    and version for this ID), then the name search across the driver store
//!    and the Windows folders (crate::driver_files, newest first)
//!
//! Each candidate is checked with the loader's own check ([`Source::check`],
//! the structure its parser reads) and with [`plain_check`] (empty files,
//! saved web pages). A file that fails is skipped, logged by file name
//! with the reason and kept for the reports
//! (crate::driver_files::LoadedFirmware::rejected), and the next candidate
//! is tried: a broken file in the folder no longer hides the driver's good
//! one.
//!
//! [`preflight`] answers before the adapter starts whether firmware is
//! there and where from, for the Adapters screen; it never waits for the
//! driver store's read.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use crate::chips::ChipVendor;
use crate::driver_files::{self, Rejected, file_name};
use crate::driver_package::Index;

/// A loader's check of a file: Ok, or why it is not what its name says
pub type Check = fn(&str, &[u8]) -> Result<(), &'static str>;

/// What no firmware file of any vendor is: empty, or a web page saved in
/// its place (issue #66: kernel.org's page instead of the file). Each
/// loader's own check follows.
pub fn plain_check(data: &[u8]) -> Result<(), &'static str> {
    if data.is_empty() {
        return Err("an empty file");
    }
    // A UTF-8 or UTF-16 byte order mark, then blanks, then '<'
    let text: &[u8] = data
        .strip_prefix(&[0xEF, 0xBB, 0xBF])
        .or_else(|| data.strip_prefix(&[0xFF, 0xFE]))
        .or_else(|| data.strip_prefix(&[0xFE, 0xFF]))
        .unwrap_or(data);
    let first = text.iter().copied().find(|b| !b.is_ascii_whitespace() && *b != 0);
    if first == Some(b'<') {
        return Err("a web page, not firmware");
    }
    Ok(())
}

/// [`plain_check`], then the loader's
pub fn full_check(check: Check, name: &str, data: &[u8]) -> Result<(), &'static str> {
    plain_check(data)?;
    check(name, data)
}

/// The firmware files a driver file holds: (name, data)
pub type Entries = Vec<(String, Vec<u8>)>;

/// Where a vendor's loader finds its files and how it checks them
#[derive(Clone, Copy)]
pub struct Source {
    /// The vendor, for log lines ("MediaTek")
    pub vendor: &'static str,
    /// The firmware folder's vendor subfolder, as linux-firmware names it
    pub sub: &'static str,
    pub check: Check,
    /// A driver file (its lower-case name) that may hold firmware
    pub holds: fn(&str) -> bool,
    /// The firmware files a driver file holds: (name, data). A container
    /// (MediaTek's mtkbt*.dat) holds several; a plain file itself, under the
    /// name the loader asks for
    pub entries: fn(&str, &[u8]) -> Entries,
    /// The driver store packages the name search looks in (lower-case
    /// folder name)
    pub packages: fn(&str) -> bool,
    /// Further folders the name search looks in
    pub extra: fn() -> Vec<PathBuf>,
}

/// A plain driver file is the firmware file of its own name
pub fn plain_entries(file: &str, data: &[u8]) -> Entries {
    vec![(file.to_owned(), data.to_vec())]
}

pub fn no_extra() -> Vec<PathBuf> {
    Vec::new()
}

/// Where a file was taken from
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Folder,
    /// The vendor's driver; `own`: its package lists the adapter's USB ID
    Driver {
        path: PathBuf,
        own: bool,
    },
}

/// A file taken, and the files skipped on the way
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picked {
    pub data: Option<(Vec<u8>, Origin)>,
    pub rejected: Vec<Rejected>,
}

/// The driver store package folders whose INF lists `adapter`, Bluetooth
/// ones first, newest first
fn own_package_folders(index: Option<&Index>, adapter: Option<(u16, u16)>) -> Vec<PathBuf> {
    let (Some(index), Some((vid, pid))) = (index, adapter) else { return Vec::new() };
    index.packages(vid, pid).iter().filter_map(|p| p.folder().map(Path::to_path_buf)).collect()
}

/// The driver files of `folders` that `holds` names
fn files_in(folders: &[PathBuf], holds: fn(&str) -> bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for folder in folders {
        let Ok(entries) = std::fs::read_dir(folder) else { continue };
        let mut here: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| holds(&e.file_name().to_string_lossy().to_ascii_lowercase()))
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        here.sort();
        found.extend(here);
    }
    found
}

/// The driver files to look into: the adapter's own packages' first, then
/// the name search's (the count of the first)
fn driver_candidates(
    windows: Option<&Path>,
    index: Option<&Index>,
    adapter: Option<(u16, u16)>,
    src: &Source,
) -> (Vec<PathBuf>, usize) {
    let mut paths = files_in(&own_package_folders(index, adapter), src.holds);
    let own = paths.len();
    if let Some(windows) = windows {
        let holds = src.holds;
        let test = move |n: &str| holds(n);
        for p in driver_files::find(windows, driver_files::Names::Matching(&test), &src.packages, &(src.extra)()) {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    (paths, own)
}

/// The file `name` for a loader: the folder's, else the driver's, each
/// checked ([`Source`]). `windows`: %SystemRoot% (None: no driver search);
/// `index`: this PC's driver packages, for the adapter's own ones.
pub fn pick(
    dir: &Path,
    windows: Option<&Path>,
    index: Option<&Index>,
    adapter: Option<(u16, u16)>,
    src: &Source,
    name: &str,
) -> Picked {
    let mut rejected = Vec::new();
    if name.contains(['\\', '/']) {
        return Picked { data: None, rejected };
    }
    for path in [dir.join(name), dir.join(src.sub).join(name)] {
        let Ok(data) = std::fs::read(&path) else { continue };
        match full_check(src.check, name, &data) {
            Ok(()) => return Picked { data: Some((data, Origin::Folder)), rejected },
            Err(why) => rejected.push(Rejected { file: name.to_owned(), folder: true, why: why.to_owned() }),
        }
    }
    let (paths, own) = driver_candidates(windows, index, adapter, src);
    for (i, path) in paths.iter().enumerate() {
        let Ok(raw) = std::fs::read(path) else { continue };
        let file = file_name(path);
        let entries = (src.entries)(&file.to_ascii_lowercase(), &raw);
        for (entry, data) in entries.into_iter().filter(|(e, _)| e.eq_ignore_ascii_case(name)) {
            match full_check(src.check, name, &data) {
                Ok(()) => {
                    return Picked {
                        data: Some((data, Origin::Driver { path: path.clone(), own: i < own })),
                        rejected,
                    };
                }
                Err(why) => {
                    // The container's name too when the file was in one
                    let shown =
                        if entry.eq_ignore_ascii_case(&file) { file.clone() } else { format!("{entry} in {file}") };
                    let r = Rejected { file: shown, folder: false, why: why.to_owned() };
                    if !rejected.contains(&r) {
                        rejected.push(r);
                    }
                }
            }
        }
    }
    Picked { data: None, rejected }
}

/// [`pick`] as a loader's FileReader on this PC: logs what it took and
/// skipped (file names only) and records it (crate::driver_files)
pub fn reader(dir: PathBuf, adapter: Option<(u16, u16)>, src: Source) -> crate::bringup::FileReader {
    Box::new(move |name: &str| {
        let windows = std::env::var_os("SystemRoot").map(PathBuf::from);
        // Read before the stack started (core waits for it); never waited
        // for here, on the stack's thread
        let index = crate::driver_package::this_pc_if_ready();
        let picked = pick(&dir, windows.as_deref(), index.as_deref(), adapter, &src, name);
        for r in &picked.rejected {
            tracing::warn!("{} firmware: skipped {}", src.vendor, r.line());
            driver_files::note_rejected(r.clone());
        }
        let (data, origin) = picked.data?;
        match &origin {
            Origin::Folder => {
                tracing::info!("{} firmware: {name} from the firmware folder, {} bytes", src.vendor, data.len());
                driver_files::note_folder_file_named(name);
            }
            Origin::Driver { path, own } => {
                tracing::info!(
                    "{} firmware: {name} from the {}Windows driver ({}{}), {} bytes",
                    src.vendor,
                    if *own { "adapter's own " } else { "vendor's " },
                    file_name(path),
                    driver_files::package_inf(path).map(|i| format!(", {i}")).unwrap_or_default(),
                    data.len()
                );
                driver_files::note_driver_file_of(name, path, *own);
            }
        }
        Some(data)
    })
}

// ---------------------------------------------------------------------------
// Before the start
// ---------------------------------------------------------------------------

/// Whether an adapter's firmware is there before it starts, and where from
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Preflight {
    /// A checked firmware file is there
    pub available: bool,
    /// From the firmware folder (else the vendor's driver)
    pub folder: bool,
    /// The firmware files found ("BT_RAM_CODE_MT7925_1_1_hdr.bin")
    pub files: Vec<String>,
    /// The driver store package they are in ("mtkbtfilterx.inf")
    pub package: Option<String>,
    /// Its version
    pub version: Option<String>,
    /// That package's INF lists the adapter's USB ID
    pub own_package: bool,
    /// Files found but not usable
    pub rejected: Vec<Rejected>,
    /// The chip works without it (Broadcom's patch)
    pub optional: bool,
}

impl Preflight {
    /// One line for reports: "driver BT_RAM_CODE_MT7925_1_1_hdr.bin
    /// (mtkbtfilterx.inf 26.40.3.69, the adapter's own package)" or "not
    /// found", then what was skipped
    pub fn summary(&self) -> String {
        let mut s = if !self.available {
            if self.optional { "none (optional)".to_owned() } else { "not found".to_owned() }
        } else if self.folder {
            format!("firmware folder {}", self.files.join(", "))
        } else {
            let mut from: Vec<String> = Vec::new();
            let package: Vec<String> = self.package.iter().chain(self.version.iter()).cloned().collect();
            if !package.is_empty() {
                from.push(package.join(" "));
            }
            if self.own_package {
                from.push("the adapter's own package".to_owned());
            }
            let mut s = format!("driver {}", self.files.join(", "));
            if !from.is_empty() {
                s.push_str(&format!(" ({})", from.join(", ")));
            }
            s
        };
        if !self.rejected.is_empty() {
            let skipped: Vec<String> = self.rejected.iter().map(Rejected::line).collect();
            s.push_str(&format!("; skipped: {}", skipped.join("; ")));
        }
        s
    }
}

/// The firmware of one loader family: the names it may have
pub struct Family {
    pub src: Source,
    /// The firmware file names (lower-case) of this adapter's chip
    pub wants: Box<dyn Fn(&str) -> bool + Send + Sync>,
    pub optional: bool,
}

/// The folder files of `dir` and its subfolder that `wants`
fn folder_files(dir: &Path, sub: &str, wants: &dyn Fn(&str) -> bool) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for d in [dir.to_path_buf(), dir.join(sub)] {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        let mut here: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| wants(&e.file_name().to_string_lossy().to_ascii_lowercase()))
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect();
        here.sort();
        found.extend(here);
    }
    found
}

/// Checks a file's content once per (path, size, time): the screen asks
/// every few seconds and drivers' containers are megabytes
type Stamp = (PathBuf, u64, Option<SystemTime>, usize);
/// A file's firmware entries with their check results
type Checked = Vec<(String, Result<(), &'static str>)>;
static CHECKED: Mutex<Option<HashMap<Stamp, Checked>>> = Mutex::new(None);

/// The firmware entries of a file with their check results, `driver`: as a
/// driver file (its entries), else as a folder file of its own name
fn checked_entries(path: &Path, src: &Source, driver: bool) -> Checked {
    let meta = std::fs::metadata(path).ok();
    let key = (
        path.to_path_buf(),
        meta.as_ref().map_or(0, |m| m.len()),
        meta.and_then(|m| m.modified().ok()),
        src.check as usize ^ usize::from(driver),
    );
    if let Some(found) = CHECKED.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|m| m.get(&key)) {
        return found.clone();
    }
    let file = file_name(path);
    let found: Checked = match std::fs::read(path) {
        Ok(data) if driver => (src.entries)(&file.to_ascii_lowercase(), &data)
            .into_iter()
            .map(|(n, d)| {
                let r = full_check(src.check, &n, &d);
                (n, r)
            })
            .collect(),
        Ok(data) => vec![(file.clone(), full_check(src.check, &file, &data))],
        Err(_) => Vec::new(),
    };
    let mut cache = CHECKED.lock().unwrap_or_else(|e| e.into_inner());
    let map = cache.get_or_insert_with(HashMap::new);
    if map.len() > 256 {
        map.clear();
    }
    map.insert(key, found.clone());
    found
}

/// [`preflight`] with this Windows folder and driver package index
pub fn preflight_in(
    family: &Family,
    dir: &Path,
    windows: Option<&Path>,
    index: Option<&Index>,
    adapter: (u16, u16),
) -> Preflight {
    let mut out = Preflight { optional: family.optional, ..Preflight::default() };
    let wants = &family.wants;
    for path in folder_files(dir, family.src.sub, wants.as_ref()) {
        for (name, result) in checked_entries(&path, &family.src, false) {
            match result {
                Ok(()) => {
                    if !out.files.contains(&name) {
                        out.files.push(name);
                    }
                }
                Err(why) => out.rejected.push(Rejected { file: name, folder: true, why: why.to_owned() }),
            }
        }
    }
    if !out.files.is_empty() {
        out.available = true;
        out.folder = true;
        return out;
    }
    let (paths, own) = driver_candidates(windows, index, Some(adapter), &family.src);
    for (i, path) in paths.iter().enumerate() {
        let file = file_name(path);
        let mut good = Vec::new();
        for (name, result) in checked_entries(path, &family.src, true) {
            if !wants(&name.to_ascii_lowercase()) {
                continue;
            }
            match result {
                Ok(()) => good.push(name),
                Err(why) => {
                    let shown =
                        if name.eq_ignore_ascii_case(&file) { file.clone() } else { format!("{name} in {file}") };
                    let r = Rejected { file: shown, folder: false, why: why.to_owned() };
                    if !out.rejected.contains(&r) {
                        out.rejected.push(r);
                    }
                }
            }
        }
        if !good.is_empty() {
            good.sort();
            good.dedup();
            out.available = true;
            out.files = good;
            out.package = driver_files::package_inf(path);
            out.version = driver_files::package_version(path);
            out.own_package = i < own;
            return out;
        }
    }
    out
}

/// The loader family of an adapter, None for a chip no loader of
/// BlueCaster loads firmware into here (Realtek chips of BTstack's table
/// have their own check, chips::firmware_check)
pub fn family(vendor: ChipVendor, vid: u16, pid: u16) -> Option<Family> {
    match vendor {
        ChipVendor::MediaTek if crate::chips::chip_supported(vendor, vid, pid) => Some(crate::mediatek::family(pid)),
        ChipVendor::Qualcomm if crate::chips::QUALCOMM_AR30XX.contains(&(vid, pid)) => Some(crate::atheros::family()),
        ChipVendor::Qualcomm if crate::chips::chip_supported(vendor, vid, pid) => Some(crate::qualcomm::family()),
        ChipVendor::Intel => Some(crate::intel::family()),
        ChipVendor::Broadcom => crate::broadcom::family(vid, pid),
        ChipVendor::Realtek => {
            crate::realtek_btnic::adapter_chip(vid, pid).map(|(_, file)| crate::realtek_btnic::family(file))
        }
        _ => None,
    }
}

/// Results kept per adapter: the screen asks every few seconds
/// An adapter and its firmware folder
type KeptKey = (ChipVendor, u16, u16, PathBuf);
static KEPT: Mutex<Vec<(KeptKey, Instant, Preflight)>> = Mutex::new(Vec::new());
/// How long a result is kept
pub const KEEP: Duration = Duration::from_secs(10);

/// Whether firmware for this adapter is there, before it starts: None for
/// a chip without a loader here. Never waits for the driver store's read
/// (without it, only the name search runs).
pub fn preflight(vendor: ChipVendor, vid: u16, pid: u16, dir: &Path) -> Option<Preflight> {
    let key = (vendor, vid, pid, dir.to_path_buf());
    {
        let kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, at, p)) = kept.iter().find(|(k, _, _)| *k == key)
            && at.elapsed() < KEEP
        {
            return Some(p.clone());
        }
    }
    let family = family(vendor, vid, pid)?;
    let windows = std::env::var_os("SystemRoot").map(PathBuf::from);
    let index = crate::driver_package::this_pc_if_ready();
    let found = preflight_in(&family, dir, windows.as_deref(), index.as_deref(), (vid, pid));
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    kept.retain(|(k, _, _)| *k != key);
    kept.push((key, Instant::now(), found.clone()));
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_magic(_: &str, data: &[u8]) -> Result<(), &'static str> {
        if data.starts_with(b"FW") { Ok(()) } else { Err("not a test firmware") }
    }

    const SRC: Source = Source {
        vendor: "Test",
        sub: "test",
        check: check_magic,
        holds: |f| f.ends_with(".fw"),
        entries: plain_entries,
        packages: |_| true,
        extra: no_extra,
    };

    #[test]
    fn web_pages_and_empty_files_are_no_firmware() {
        assert_eq!(plain_check(b""), Err("an empty file"));
        assert_eq!(plain_check(b"<!DOCTYPE html><html>"), Err("a web page, not firmware"));
        assert_eq!(plain_check(b"\xEF\xBB\xBF  \r\n<html>"), Err("a web page, not firmware"));
        let utf16: Vec<u8> =
            [0xFF, 0xFE].into_iter().chain("<html>".encode_utf16().flat_map(u16::to_le_bytes)).collect();
        assert_eq!(plain_check(&utf16), Err("a web page, not firmware"));
        // Intel HEX text (Broadcom) and binary files pass
        assert_eq!(plain_check(b":020000040000FA\n"), Ok(()));
        assert_eq!(plain_check(&[0x06, 0, 0, 0, 1]), Ok(()));
    }

    /// A Windows folder with a driver store: `own.inf` lists 1234:ABCD and
    /// holds `fw` under the name x.fw, `other.inf` holds a newer x.fw
    fn store(root: &Path, own: &[u8], other: &[u8]) -> PathBuf {
        let windows = root.join("Windows");
        let repo = windows.join("System32").join("DriverStore").join("FileRepository");
        let own_dir = repo.join("own.inf_amd64_1");
        let other_dir = repo.join("other.inf_amd64_2");
        for d in [&own_dir, &other_dir] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(
            own_dir.join("own.inf"),
            "[Version]\r\nClass=Bluetooth\r\nDriverVer=01/01/2025,1.2.3.4\r\n[Manufacturer]\r\nM=S\r\n[S]\r\nA=I,USB\\VID_1234&PID_ABCD\r\n",
        )
        .unwrap();
        std::fs::write(own_dir.join("x.fw"), own).unwrap();
        std::fs::write(
            other_dir.join("other.inf"),
            "[Version]\r\nClass=Bluetooth\r\nDriverVer=01/01/2026,9.0.0.0\r\n[Manufacturer]\r\nM=S\r\n[S]\r\nA=I,USB\\VID_5555&PID_0001\r\n",
        )
        .unwrap();
        std::fs::write(other_dir.join("x.fw"), other).unwrap();
        windows
    }

    fn temp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bc-fwpick-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_folder_first_then_the_adapters_own_package_then_the_search() {
        let root = temp("order");
        let windows = store(&root, b"FW own", b"FW other");
        let dir = root.join("firmware");
        std::fs::create_dir_all(dir.join("test")).unwrap();
        let index = Index::scan(&windows);
        let at = |adapter| pick(&dir, Some(&windows), Some(&index), adapter, &SRC, "x.fw");

        // No folder file: the adapter's own package, else the search
        let own = at(Some((0x1234, 0xABCD)));
        assert_eq!(own.data.as_ref().map(|(d, _)| d.as_slice()), Some(&b"FW own"[..]));
        assert!(matches!(own.data, Some((_, Origin::Driver { own: true, .. }))));
        let found = at(Some((0x9999, 0x0001))).data.unwrap();
        assert!(matches!(found.1, Origin::Driver { own: false, .. }));
        // The search without an index still finds a copy
        assert!(pick(&dir, Some(&windows), None, None, &SRC, "x.fw").data.is_some());

        // The vendor subfolder's file is the user's choice
        std::fs::write(dir.join("test").join("x.fw"), b"FW mine").unwrap();
        assert_eq!(at(Some((0x1234, 0xABCD))).data, Some((b"FW mine".to_vec(), Origin::Folder)));

        // A web page in the folder is skipped, said, and the driver's taken
        std::fs::write(dir.join("x.fw"), b"<!DOCTYPE html>").unwrap();
        std::fs::write(dir.join("test").join("x.fw"), b"").unwrap();
        let p = at(Some((0x1234, 0xABCD)));
        assert_eq!(p.data.map(|(d, _)| d), Some(b"FW own".to_vec()));
        assert_eq!(
            p.rejected,
            vec![
                Rejected { file: "x.fw".into(), folder: true, why: "a web page, not firmware".into() },
                Rejected { file: "x.fw".into(), folder: true, why: "an empty file".into() },
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_bad_copy_in_the_driver_is_skipped_for_a_good_one() {
        let root = temp("bad");
        let windows = store(&root, b"MZ broken", b"FW other");
        let dir = root.join("firmware");
        let index = Index::scan(&windows);
        let p = pick(&dir, Some(&windows), Some(&index), Some((0x1234, 0xABCD)), &SRC, "x.fw");
        assert_eq!(p.data.map(|(d, _)| d), Some(b"FW other".to_vec()));
        assert_eq!(
            p.rejected,
            vec![Rejected { file: "x.fw".into(), folder: false, why: "not a test firmware".into() }]
        );
        // Nothing usable: None, every file named
        let windows = store(&root, b"bad", b"<html>");
        let p = pick(&dir, Some(&windows), Some(&Index::scan(&windows)), Some((0x1234, 0xABCD)), &SRC, "x.fw");
        assert!(p.data.is_none());
        assert_eq!(p.rejected.len(), 2);
        // A path is never a name
        assert!(pick(&dir, Some(&windows), None, None, &SRC, "..\\x.fw").data.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn preflight_tells_the_source_the_package_and_its_version() {
        let root = temp("pre");
        let windows = store(&root, b"FW own", b"FW other");
        let dir = root.join("firmware");
        std::fs::create_dir_all(&dir).unwrap();
        let index = Index::scan(&windows);
        let family = Family { src: SRC, wants: Box::new(|n| n.ends_with(".fw")), optional: false };
        let p = preflight_in(&family, &dir, Some(&windows), Some(&index), (0x1234, 0xABCD));
        assert_eq!(
            (p.available, p.folder, p.files.clone(), p.package.as_deref(), p.version.as_deref(), p.own_package),
            (true, false, vec!["x.fw".to_string()], Some("own.inf"), Some("1.2.3.4"), true)
        );
        assert_eq!(p.summary(), "driver x.fw (own.inf 1.2.3.4, the adapter's own package)");
        // Another adapter: the search's copy, no claim of its own package
        let p = preflight_in(&family, &dir, Some(&windows), Some(&index), (0x9999, 0x0001));
        assert!(p.available && !p.own_package);
        // A folder file wins; a broken one is named and does not
        std::fs::write(dir.join("y.fw"), b"<html>").unwrap();
        let p = preflight_in(&family, &dir, Some(&windows), Some(&index), (0x1234, 0xABCD));
        assert!(p.available && !p.folder);
        assert_eq!(p.rejected.len(), 1);
        assert!(p.summary().ends_with("skipped: y.fw (firmware folder): a web page, not firmware"), "{}", p.summary());
        std::fs::write(dir.join("y.fw"), b"FW mine").unwrap();
        let p = preflight_in(&family, &dir, Some(&windows), Some(&index), (0x1234, 0xABCD));
        assert_eq!((p.available, p.folder, p.summary()), (true, true, "firmware folder y.fw".to_string()));
        // None anywhere
        let none = Family { src: SRC, wants: Box::new(|n| n == "z.fw"), optional: false };
        let p = preflight_in(&none, &dir, Some(&windows), Some(&index), (0x1234, 0xABCD));
        assert_eq!((p.available, p.summary()), (false, "not found".to_string()));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Which firmware each adapter ID would get on this PC, and from which
    /// package: read only, file and INF names only. The IDs come from
    /// BLUECASTER_FW_IDS ("2357:0604,8087:0033"), the firmware folder from
    /// BLUECASTER_FW_DIR (none: an empty folder).
    /// `cargo test -p bt-host this_pcs_firmware_choice -- --ignored --nocapture`
    #[test]
    #[ignore = "reads this PC's driver store"]
    fn this_pcs_firmware_choice() {
        let ids = std::env::var("BLUECASTER_FW_IDS").unwrap_or_default();
        let dir = std::env::var_os("BLUECASTER_FW_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("bc-no-firmware-folder"));
        let index = crate::driver_package::this_pc().expect("the driver store");
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        for id in ids.split(',').filter(|s| !s.trim().is_empty()) {
            let (v, p) = id.trim().split_once(':').unwrap();
            let (vid, pid) = (u16::from_str_radix(v, 16).unwrap(), u16::from_str_radix(p, 16).unwrap());
            let packages = index.packages(vid, pid);
            let mut vendor = crate::chips::vendor_for_usb(vid, pid, None);
            if vendor == ChipVendor::Unknown
                && let Some(found) = crate::driver_package::identify(&packages)
            {
                vendor = found.vendor;
            }
            println!("{vid:04X}:{pid:04X} {}", vendor.name());
            for p in &packages {
                println!("  package {}", p.summary(6));
            }
            let realtek = crate::chips::resolve_realtek_pid(vid, pid, crate::realtek_usb_firmware());
            if let Some((fw, _)) = realtek.and_then(|chip| crate::chips::firmware_files(chip, "")) {
                let stem = fw.strip_suffix(".bin").unwrap_or(&fw).to_owned();
                let own = crate::realtek_btnic::own_driver_firmware(&stem, vid, pid);
                let generic = crate::realtek_btnic::driver_firmware(&stem);
                let by_content = crate::realtek_btnic::own_package_patch_by_content(&packages, &stem);
                let show = |p: &Option<PathBuf>| {
                    p.as_ref().map_or("none".to_owned(), |p| {
                        format!(
                            "{} ({} {})",
                            file_name(p),
                            driver_files::package_inf(p).unwrap_or_else(|| "outside the driver store".into()),
                            driver_files::package_version(p).unwrap_or_default()
                        )
                    })
                };
                println!(
                    "  Realtek {stem}: own package {}, newest driver copy {}, own package by content {}",
                    show(&own),
                    show(&generic),
                    show(&by_content)
                );
                let chosen = own.or(generic).or(by_content);
                println!("  -> BTstack download: {}", show(&chosen));
            }
            match family(vendor, vid, pid) {
                Some(f) => {
                    let p = preflight_in(&f, &dir, Some(&windows), Some(&index), (vid, pid));
                    println!("  -> loader firmware: {}", p.summary());
                }
                None if realtek.is_none() => println!("  -> no firmware loader for it"),
                None => {}
            }
        }
    }
}
