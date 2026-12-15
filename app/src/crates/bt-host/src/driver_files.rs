//! Where vendors' Windows Bluetooth drivers keep their firmware on this PC,
//! for the loaders that read it from there (Realtek, MediaTek, Qualcomm).
//!
//! A driver package sits in the driver store
//! (System32\DriverStore\FileRepository\<inf>_<arch>_<hash>), and its install
//! may copy files into the Windows folder, System32 or System32\drivers,
//! sometimes under another name. The copies stay after the adapter moved to
//! WinUSB, and those outside the driver store may stay after the package
//! itself was removed (issue #86). Callers check the content themselves.

use std::path::{Path, PathBuf};

use crate::inf::{self, Inf};

/// The file names to look for
pub(crate) enum Names<'a> {
    /// These names (Windows ignores their case)
    Exact(&'a [String]),
    /// Every file whose lower-case name passes this test
    Matching(&'a dyn Fn(&str) -> bool),
}

/// The driver's files on this PC, newest first: in the driver store's
/// packages whose lower-case folder name passes `package`, and in the
/// Windows folder, System32, System32\drivers and `extra`
pub(crate) fn find(windows: &Path, names: Names, package: &dyn Fn(&str) -> bool, extra: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    let store = windows.join("System32").join("DriverStore").join("FileRepository");
    if let Ok(entries) = std::fs::read_dir(store) {
        for e in entries.flatten() {
            if package(&e.file_name().to_string_lossy().to_ascii_lowercase()) {
                found.extend(in_folder(&e.path(), &names));
            }
        }
    }
    let folders =
        [windows.to_path_buf(), windows.join("System32"), windows.join("System32").join("drivers")].into_iter();
    for folder in folders.chain(extra.iter().cloned()) {
        found.extend(in_folder(&folder, &names));
    }
    found.sort();
    found.dedup();
    let modified = |p: &PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    found.sort_by_key(|p| std::cmp::Reverse(modified(p)));
    found
}

fn in_folder(folder: &Path, names: &Names) -> Vec<PathBuf> {
    match names {
        Names::Exact(list) => list.iter().map(|n| folder.join(n)).filter(|p| p.is_file()).collect(),
        Names::Matching(test) => std::fs::read_dir(folder)
            .map(|entries| {
                entries
                    .flatten()
                    .filter(|e| test(&e.file_name().to_string_lossy().to_ascii_lowercase()))
                    .map(|e| e.path())
                    .filter(|p| p.is_file())
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Any package of the driver store (OEM packages name their INF differently)
pub(crate) fn any_package(_: &str) -> bool {
    true
}

/// The file name of a path, for the log (a folder may hold the user's name)
pub(crate) fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The version of the driver store package a driver file sits in, from
/// the `DriverVer=` line of its INF's [Version] section ("26.40.3.69");
/// None for a copy outside the driver store or an INF without one
pub fn package_version(file: &Path) -> Option<String> {
    let package = file.parent()?;
    let store = package.parent()?;
    if !store.file_name().is_some_and(|n| n.eq_ignore_ascii_case("FileRepository")) {
        return None;
    }
    let mut infs: Vec<PathBuf> = std::fs::read_dir(package)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("inf")))
        .collect();
    infs.sort();
    infs.iter().find_map(|p| std::fs::read(p).ok().and_then(|data| Inf::parse(&inf::text(&data)).driver_ver()))
}

/// The INF file name of the driver store package a driver file sits in
/// ("ibtusb.inf"); None for a copy outside the driver store
pub fn package_inf(file: &Path) -> Option<String> {
    let package = file.parent()?;
    let store = package.parent()?;
    if !store.file_name().is_some_and(|n| n.eq_ignore_ascii_case("FileRepository")) {
        return None;
    }
    let mut infs: Vec<String> = std::fs::read_dir(package)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().is_some_and(|x| x.eq_ignore_ascii_case("inf")))
        .map(|p| file_name(&p))
        .collect();
    infs.sort();
    infs.into_iter().next()
}

/// A firmware file a loader did not take ([`LoadedFirmware::rejected`])
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejected {
    /// Its file name (never a path)
    pub file: String,
    /// It was in the firmware folder (else the vendor's Windows driver)
    pub folder: bool,
    /// Why ("a web page, not firmware")
    pub why: String,
}

impl Rejected {
    /// "x.dat (driver): cut short"
    pub fn line(&self) -> String {
        format!("{} ({}): {}", self.file, if self.folder { "firmware folder" } else { "driver" }, self.why)
    }
}

/// What the last firmware loader read ([`loaded_firmware`])
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoadedFirmware {
    /// The files it read from the vendor's Windows driver, in order
    /// ("BT_RAM_CODE_MT7925_1_1_hdr.bin")
    pub driver_files: Vec<String>,
    /// The version of the driver package the first of them came from
    /// ([`package_version`])
    pub driver_version: Option<String>,
    /// It read a file from the firmware folder
    pub folder: bool,
    /// The INF of the driver store package the first driver file came from
    /// ("mtkbtfilterx.inf")
    pub driver_package: Option<String>,
    /// That package's INF lists the adapter's own USB ID
    pub own_package: bool,
    /// The files it read from the firmware folder
    pub folder_files: Vec<String>,
    /// Files it found but did not take, and why
    pub rejected: Vec<Rejected>,
    /// The controller kept running its ROM code: nothing was loaded
    pub rom: bool,
}

impl LoadedFirmware {
    /// One line for reports: "driver BT_RAM_CODE_MT7925_1_1_hdr.bin
    /// (mtkbtfilterx.inf 26.40.3.69, the adapter's own package); skipped:
    /// x.bin (firmware folder): a web page, not firmware". None when the
    /// loader read and skipped nothing.
    pub fn summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.folder_files.is_empty() {
            parts.push(format!("firmware folder {}", self.folder_files.join(", ")));
        } else if self.folder {
            parts.push("firmware folder".to_owned());
        }
        if !self.driver_files.is_empty() {
            let from: Vec<String> = self.driver_package.iter().chain(self.driver_version.iter()).cloned().collect();
            let mut s = format!("driver {}", self.driver_files.join(", "));
            if !from.is_empty() || self.own_package {
                s.push_str(&format!(" ({}", from.join(" ")));
                if self.own_package {
                    s.push_str(if from.is_empty() {
                        "the adapter's own package"
                    } else {
                        ", the adapter's own package"
                    });
                }
                s.push(')');
            }
            parts.push(s);
        }
        if self.rom {
            parts.push("ROM code, nothing loaded".to_owned());
        }
        let mut line = parts.join("; ");
        if !self.rejected.is_empty() {
            let skipped: Vec<String> = self.rejected.iter().map(Rejected::line).collect();
            if !line.is_empty() {
                line.push_str("; ");
            }
            line.push_str(&format!("skipped: {}", skipped.join("; ")));
        }
        (!line.is_empty()).then_some(line)
    }
}

static LOADED: std::sync::Mutex<Option<LoadedFirmware>> = std::sync::Mutex::new(None);

fn update_loaded(f: impl FnOnce(&mut LoadedFirmware)) {
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    f(loaded.get_or_insert_with(LoadedFirmware::default));
}

/// What the firmware loader of the stack started last read, from the
/// vendor's Windows driver or the firmware folder
pub fn loaded_firmware() -> LoadedFirmware {
    LOADED.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default()
}

/// Forgets what an earlier stack's loader read
pub(crate) fn reset_loaded() {
    *LOADED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// A loader read `name` from the vendor's Windows driver, at `path` (in a
/// container there, for MediaTek)
pub(crate) fn note_driver_file(name: &str, path: &Path) {
    note_driver_file_of(name, path, false);
}

/// [`note_driver_file`]; `own`: the package's INF lists the adapter's USB ID
pub(crate) fn note_driver_file_of(name: &str, path: &Path, own: bool) {
    let version = package_version(path);
    tracing::debug!("firmware: {name} from the driver, package version {version:?}");
    update_loaded(|l| {
        if !l.driver_files.iter().any(|f| f.eq_ignore_ascii_case(name)) {
            l.driver_files.push(name.to_owned());
        }
        if l.driver_version.is_none() && l.driver_package.is_none() {
            l.driver_version = version;
            l.driver_package = package_inf(path);
            l.own_package = own;
        }
    });
}

/// A loader read `name` from the firmware folder
pub(crate) fn note_folder_file_named(name: &str) {
    update_loaded(|l| {
        l.folder = true;
        if !l.folder_files.iter().any(|f| f.eq_ignore_ascii_case(name)) {
            l.folder_files.push(name.to_owned());
        }
    });
}

/// A loader did not take a file it found (once per file and reason)
pub(crate) fn note_rejected(rejected: Rejected) {
    update_loaded(|l| {
        if !l.rejected.contains(&rejected) {
            l.rejected.push(rejected);
        }
    });
}

/// The controller kept its ROM code
pub(crate) fn note_rom() {
    update_loaded(|l| l.rom = true);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_store_the_windows_folders_and_extra_folders_are_searched() {
        let windows = std::env::temp_dir().join(format!("bc-driver-files-{}", std::process::id()));
        let package = windows.join("System32").join("DriverStore").join("FileRepository").join("vendor.inf_amd64_1");
        let other = windows.join("System32").join("DriverStore").join("FileRepository").join("other.inf_amd64_2");
        let drivers = windows.join("System32").join("drivers");
        let extra = windows.join("Extra");
        for d in [&package, &other, &drivers, &extra] {
            std::fs::create_dir_all(d).unwrap();
        }
        for p in [
            package.join("fw.dat"),
            other.join("fw.dat"),
            windows.join("fw"),
            drivers.join("fw.dat"),
            extra.join("FW.DAT"),
        ] {
            std::fs::write(p, b"x").unwrap();
        }
        let names = ["fw.dat".to_string(), "fw".to_string()];
        let only_vendor = |n: &str| n.starts_with("vendor.inf");
        let exact = find(&windows, Names::Exact(&names), &only_vendor, std::slice::from_ref(&extra));
        let matching =
            find(&windows, Names::Matching(&|n: &str| n.starts_with("fw")), &any_package, std::slice::from_ref(&extra));
        let _ = std::fs::remove_dir_all(&windows);
        // The other package is left out; the extra folder's file matches
        // whatever its case
        assert_eq!(exact.len(), 4, "{exact:?}");
        assert!(exact.iter().all(|p| !p.starts_with(&other)));
        assert_eq!(matching.len(), 5, "{matching:?}");
    }

    #[test]
    fn driver_ver_is_read_from_the_version_section() {
        let inf = "; a comment\r\n[Version]\r\nSignature=\"$WINDOWS NT$\"\r\nClass = Bluetooth\r\n\
                   DriverVer = 08/21/2025, 26.40.3.69 ; build\r\n\r\n[Strings]\r\nDriverVer=01/01/2000,1.0\r\n";
        assert_eq!(Inf::parse(inf).driver_ver().as_deref(), Some("26.40.3.69"));
    }

    #[test]
    fn package_version_needs_the_driver_store() {
        let root = std::env::temp_dir().join(format!("bc-driver-ver-{}", std::process::id()));
        let package = root.join("FileRepository").join("vendor.inf_amd64_1");
        let other = root.join("drivers");
        for d in [&package, &other] {
            std::fs::create_dir_all(d).unwrap();
        }
        let inf = "[Version]\r\nDriverVer=08/21/2025,3.1.0.2\r\n";
        std::fs::write(package.join("vendor.inf"), inf).unwrap();
        std::fs::write(package.join("fw.dat"), b"x").unwrap();
        std::fs::write(other.join("vendor.inf"), inf).unwrap();
        std::fs::write(other.join("fw.dat"), b"x").unwrap();
        let in_store = package_version(&package.join("fw.dat"));
        let outside = package_version(&other.join("fw.dat"));
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(in_store.as_deref(), Some("3.1.0.2"));
        assert_eq!(outside, None);
    }
}
