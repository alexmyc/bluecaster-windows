//! The vendors' driver packages on this PC that name a USB adapter
//!
//! Windows usually still has the adapter vendor's driver package after
//! BlueCaster moved the adapter to WinUSB. Its INF lists the adapter's USB
//! VID:PID together with the services and files it installs for it, which
//! tell the chip's vendor, and for Realtek the chip, when BlueCaster's
//! tables do not know the ID. The packages come from the driver store
//! (System32\DriverStore\FileRepository\<inf>_<arch>_<hash>), with the
//! name each got in %SystemRoot%\INF once installed (oemNN.inf); an
//! oemNN.inf whose package left the store counts on its own.
//!
//! Reading every INF takes a moment, so the result is kept
//! ([`this_pc`]): it is read again only when the driver store or the INF
//! folder changed, and checked for that at most every [`RECHECK`]. The
//! first read after Windows started is the slow one (every INF from a cold
//! disk): which INFs list USB IDs is kept on disk as well
//! ([`set_kept_file`]), so that read takes those few files only while the
//! driver store has not changed since.
//!
//! Everything here comes from the INFs on the user's own Windows and
//! Microsoft's public INF documentation (crate::inf).

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::chips::ChipVendor;
use crate::inf::{self, Inf};

/// A driver package that names a USB VID:PID
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    /// The INF's own name ("rtkfilter.inf"); "oemNN.inf" for one only in
    /// the INF folder
    pub inf: String,
    /// Its name in %SystemRoot%\INF once installed ("oem12.inf")
    pub published: Option<String>,
    pub provider: Option<String>,
    /// The setup class ("Bluetooth")
    pub class: Option<String>,
    /// DriverVer's version
    pub version: Option<String>,
    /// The services its install adds for this ID
    pub services: Vec<String>,
    /// The files its install copies for this ID (the package's own names);
    /// those of the whole package when `per_id` is false
    pub files: Vec<String>,
    /// `files` and `services` are this ID's install section's
    pub per_id: bool,
    /// The package's folder in the driver store (never logged: it is a path)
    folder: Option<PathBuf>,
}

impl Package {
    /// Its folder in the driver store, None for one only in the INF folder
    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    /// A package for other modules' tests: one service, no files
    #[cfg(test)]
    pub(crate) fn for_test(inf: &str, published: &str, class: &str, services: &[&str], version: &str) -> Package {
        Package {
            inf: inf.into(),
            published: (!published.is_empty()).then(|| published.into()),
            provider: Some("Vendor".into()),
            class: Some(class.into()),
            version: Some(version.into()),
            services: services.iter().map(|s| s.to_string()).collect(),
            files: Vec::new(),
            per_id: true,
            folder: None,
        }
    }

    /// A Bluetooth driver (setup class Bluetooth)
    pub fn bluetooth(&self) -> bool {
        self.class.as_deref().is_some_and(|c| c.eq_ignore_ascii_case("Bluetooth"))
    }

    /// One line for reports: "rtkfilter.inf (oem12.inf) 1.9.1051.3009,
    /// Realtek Semiconductor Corp.: RtkBtfilter.sys, rtl8761b_....dat"; at
    /// most `max_files` file names
    pub fn summary(&self, max_files: usize) -> String {
        let mut s = self.inf.clone();
        if let Some(p) = self.published.as_ref().filter(|p| !p.eq_ignore_ascii_case(&self.inf)) {
            s.push_str(&format!(" ({p})"));
        }
        if let Some(v) = &self.version {
            s.push_str(&format!(" {v}"));
        }
        if let Some(p) = &self.provider {
            s.push_str(&format!(", {p}"));
        }
        if !self.services.is_empty() {
            s.push_str(&format!(", service {}", self.services.join(" ")));
        }
        if !self.files.is_empty() {
            let shown: Vec<&str> = self.files.iter().take(max_files).map(String::as_str).collect();
            s.push_str(&format!(": {}", shown.join(", ")));
            if self.files.len() > max_files {
                s.push_str(&format!(" (+{} more)", self.files.len() - max_files));
            }
            if !self.per_id {
                s.push_str(" (whole package)");
            }
        }
        s
    }
}

/// An INF that lists USB IDs
#[derive(Debug)]
struct Listed {
    inf: Inf,
    name: String,
    published: Option<String>,
    folder: Option<PathBuf>,
}

/// Why an INF was not read
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    /// "rtkfilter.inf" (a file name, never a path)
    pub inf: String,
    pub why: String,
}

/// The driver packages of a Windows folder, by the USB IDs they list
#[derive(Debug, Default)]
pub struct Index {
    listed: Vec<Listed>,
    by_id: HashMap<(u16, u16), Vec<usize>>,
    /// INF files read
    pub infs: usize,
    /// Of them, those that list USB IDs
    pub usb_infs: usize,
    /// INFs that could not be read, and INFs whose text has "USB\VID_" but
    /// whose models sections list no USB ID (a commented-out line, another
    /// bus's ID such as `TS_USB\VID_...`)
    pub unread: Vec<Unread>,
    /// %SystemRoot%\INF\oem*.inf matched to their package in the store
    pub published: usize,
}

impl Index {
    /// Reads the INFs of the driver store and the oem*.inf of the INF
    /// folder under `windows`
    pub fn scan(windows: &Path) -> Index {
        let mut index = Index::default();
        // The store's INFs that list USB IDs, by their content
        let mut by_content: HashMap<(u64, usize), usize> = HashMap::new();
        let store = windows.join("System32").join("DriverStore").join("FileRepository");
        let mut packages: Vec<PathBuf> =
            std::fs::read_dir(&store).map(|e| e.flatten().map(|e| e.path()).collect()).unwrap_or_default();
        packages.sort();
        for folder in packages.iter().filter(|p| p.is_dir()) {
            for path in infs_in(folder) {
                if let Some((listed, key)) = index.read(&path, Some(folder.clone())) {
                    by_content.insert(key, index.add(listed));
                }
            }
        }
        // The published copies: the same bytes as their package's INF
        for path in infs_in(&windows.join("INF")) {
            let name = crate::driver_files::file_name(&path);
            if !name.to_ascii_lowercase().starts_with("oem") {
                continue;
            }
            let Ok(data) = std::fs::read(&path) else { continue };
            if let Some(&i) = by_content.get(&content_key(&data)) {
                index.listed[i].published.get_or_insert(name);
                index.published += 1;
                continue;
            }
            // A package no longer in the store (or a copy that differs)
            if let Some((listed, _)) = index.read(&path, None) {
                index.add(listed);
            }
        }
        index
    }

    /// Reads the INFs of these driver-store package folders only (a quick
    /// look at the packages that hold a given file); no published names
    pub fn of_folders(folders: &[PathBuf]) -> Index {
        let mut index = Index::default();
        for folder in folders {
            for path in infs_in(folder) {
                if let Some((listed, _)) = index.read(&path, Some(folder.clone())) {
                    index.add(listed);
                }
            }
        }
        index
    }

    /// Reads the INFs a kept list names (an earlier scan of the same
    /// driver store, [`Kept`]); None if one of them is gone or no longer
    /// lists USB IDs: the whole store is read then
    fn scan_kept(windows: &Path, kept: &Kept) -> Option<Index> {
        let store = windows.join("System32").join("DriverStore").join("FileRepository");
        let mut index = Index::default();
        for e in &kept.listed {
            let folder = e.folder.as_ref().map(|f| store.join(f));
            let path = folder.as_ref().map_or_else(|| windows.join("INF"), Clone::clone).join(&e.name);
            let (mut listed, _) = index.read(&path, folder)?;
            listed.published.clone_from(&e.published);
            index.add(listed);
        }
        index.infs = kept.infs;
        index.published = kept.published;
        index.unread.clone_from(&kept.unread);
        Some(index)
    }

    /// What [`Index::scan_kept`] needs to read this index again
    fn kept(&self, at: Stamp) -> Kept {
        let listed = self
            .listed
            .iter()
            .map(|l| KeptInf {
                name: l.name.clone(),
                published: l.published.clone(),
                folder: l.folder.as_ref().and_then(|f| f.file_name()).map(|f| f.to_string_lossy().into_owned()),
            })
            .collect();
        Kept { stamp: at, infs: self.infs, published: self.published, unread: self.unread.clone(), listed }
    }

    /// Reads one INF; Some when it lists USB IDs (with its content key)
    fn read(&mut self, path: &Path, folder: Option<PathBuf>) -> Option<(Listed, (u64, usize))> {
        let name = crate::driver_files::file_name(path);
        self.infs += 1;
        let data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) => {
                self.unread.push(Unread { inf: name, why: format!("not readable ({})", e.kind()) });
                return None;
            }
        };
        let text = inf::text(&data);
        // Most INFs name no USB device: those are not parsed. A generated
        // package (Zadig's) writes its one ID as `USB\%DeviceID%`.
        let upper = text.to_ascii_uppercase();
        let names_usb_id = upper.contains("USB\\VID_");
        if !names_usb_id && !upper.contains("USB\\%") {
            return None;
        }
        let parsed = Inf::parse(&text);
        if parsed.usb_ids().is_empty() {
            if names_usb_id {
                self.unread.push(Unread { inf: name, why: "no USB ID in its models sections".into() });
            }
            return None;
        }
        self.usb_infs += 1;
        let key = content_key(&data);
        let published = folder.is_none().then(|| name.clone());
        Some((Listed { inf: parsed, name, published, folder }, key))
    }

    fn add(&mut self, listed: Listed) -> usize {
        let i = self.listed.len();
        for id in listed.inf.usb_ids() {
            self.by_id.entry(id).or_default().push(i);
        }
        self.listed.push(listed);
        i
    }

    /// The packages that list USB `vid`:`pid`, Bluetooth ones first, then
    /// the newest version
    pub fn packages(&self, vid: u16, pid: u16) -> Vec<Package> {
        let arch = inf::this_arch();
        let mut out: Vec<Package> = self
            .by_id
            .get(&(vid, pid))
            .into_iter()
            .flatten()
            .map(|&i| {
                let l = &self.listed[i];
                let install = l.inf.install_for(vid, pid, arch);
                let (services, files, per_id) = match install {
                    Some(i) if !i.files.is_empty() => (i.services, i.files, true),
                    Some(i) => (i.services, l.inf.source_files(arch), false),
                    None => (Vec::new(), l.inf.source_files(arch), false),
                };
                Package {
                    inf: l.name.clone(),
                    published: l.published.clone(),
                    provider: l.inf.provider(),
                    class: l.inf.class(),
                    version: l.inf.driver_ver(),
                    services,
                    files,
                    per_id,
                    folder: l.folder.clone(),
                }
            })
            .collect();
        out.sort_by(|a, b| {
            b.bluetooth().cmp(&a.bluetooth()).then_with(|| version_key(&b.version).cmp(&version_key(&a.version)))
        });
        out
    }

    /// The package name an installed INF ("oem12.inf") came with
    /// ("rtkfilter.inf"), for the INFs that list USB IDs
    pub fn original_name(&self, published: &str) -> Option<&str> {
        self.listed
            .iter()
            .find(|l| l.folder.is_some() && l.published.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(published)))
            .map(|l| l.name.as_str())
    }

    /// The packages a tool generated for USB `vid`:`pid` alone (Zadig's
    /// WinUSB package, win_sys::generated_package), installed ones only
    /// (they have their oemNN.inf name), sorted by that name
    pub fn generated(&self, vid: u16, pid: u16) -> Vec<GeneratedPackage> {
        let mut out: Vec<GeneratedPackage> = self
            .by_id
            .get(&(vid, pid))
            .into_iter()
            .flatten()
            .filter_map(|&i| {
                let l = &self.listed[i];
                let published = l.published.clone()?;
                let generated = win_sys::generated_package::classify(&l.inf)?;
                Some(GeneratedPackage { published, original: l.name.clone(), generated })
            })
            .collect();
        out.sort_by_key(|g| inf_number(&g.published));
        out.dedup_by(|a, b| a.published.eq_ignore_ascii_case(&b.published));
        out
    }

    /// Every USB VID:PID some INF lists
    pub fn usb_ids(&self) -> impl Iterator<Item = (u16, u16)> + '_ {
        self.by_id.keys().copied()
    }
}

/// A package a tool generated for one USB ID ([`Index::generated`])
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedPackage {
    /// "oem14.inf"
    pub published: String,
    /// The name it came with ("tp-link_ub500_adapter.inf"); the published
    /// name for one no longer in the driver store
    pub original: String,
    pub generated: win_sys::generated_package::Generated,
}

/// 14 of "oem14.inf", for sorting
fn inf_number(name: &str) -> u32 {
    name.to_ascii_lowercase().trim_start_matches("oem").trim_end_matches(".inf").parse().unwrap_or(u32::MAX)
}

fn infs_in(folder: &Path) -> Vec<PathBuf> {
    let mut infs: Vec<PathBuf> = std::fs::read_dir(folder)
        .map(|entries| {
            entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("inf")) && p.is_file())
                .collect()
        })
        .unwrap_or_default();
    infs.sort();
    infs
}

fn content_key(data: &[u8]) -> (u64, usize) {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut h);
    (h.finish(), data.len())
}

/// "1.9.1051.3009" as numbers to compare; no version sorts last
fn version_key(v: &Option<String>) -> Vec<u32> {
    v.as_deref().map(|v| v.split('.').map(|p| p.parse().unwrap_or(0)).collect()).unwrap_or_default()
}

/// The INFs of a scan that list USB IDs, kept on disk ([`set_kept_file`]):
/// file names of the driver store's package folders and of the INF folder
/// only, nothing of the user's
#[derive(Debug, Clone, PartialEq, Eq)]
struct Kept {
    /// The driver store's and the INF folder's stamp at that scan
    stamp: Stamp,
    infs: usize,
    published: usize,
    unread: Vec<Unread>,
    listed: Vec<KeptInf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KeptInf {
    name: String,
    published: Option<String>,
    /// Its package folder's name in the driver store; None: the INF folder
    folder: Option<String>,
}

/// The kept list's format: another one (an older app's) is not used
const KEPT_FORMAT: u64 = 1;

fn time_json(t: Option<SystemTime>) -> serde_json::Value {
    match t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()) {
        Some(d) => serde_json::json!([d.as_secs(), d.subsec_nanos()]),
        None => serde_json::Value::Null,
    }
}

fn json_time(v: &serde_json::Value) -> Option<Option<SystemTime>> {
    if v.is_null() {
        return Some(None);
    }
    let a = v.as_array().filter(|a| a.len() == 2)?;
    let (secs, nanos) = (a[0].as_u64()?, u32::try_from(a[1].as_u64()?).ok()?);
    Some(SystemTime::UNIX_EPOCH.checked_add(Duration::new(secs, nanos)))
}

impl Kept {
    fn to_json(&self) -> String {
        let text = |s: &Option<String>| s.as_deref().map_or(serde_json::Value::Null, |s| s.into());
        serde_json::json!({
            "format": KEPT_FORMAT,
            "arch": inf::this_arch(),
            "driver_store": time_json(self.stamp.0),
            "inf_folder": time_json(self.stamp.1),
            "infs": self.infs,
            "published": self.published,
            "unread": self.unread.iter().map(|u| serde_json::json!({ "inf": u.inf, "why": u.why })).collect::<Vec<_>>(),
            "listed": self.listed.iter().map(|l| serde_json::json!({
                "name": l.name,
                "published": text(&l.published),
                "folder": text(&l.folder),
            })).collect::<Vec<_>>(),
        })
        .to_string()
    }

    /// A kept list of this format and architecture; None for anything else
    /// (a damaged or foreign file is read as none)
    fn from_json(text: &str) -> Option<Kept> {
        let v: serde_json::Value = serde_json::from_str(text).ok()?;
        if v.get("format")?.as_u64()? != KEPT_FORMAT || v.get("arch")?.as_str()? != inf::this_arch() {
            return None;
        }
        let name_ok = |s: &str| !s.is_empty() && !s.contains(['\\', '/', ':']) && s != "..";
        let text = |v: &serde_json::Value| -> Option<Option<String>> {
            match v {
                serde_json::Value::Null => Some(None),
                serde_json::Value::String(s) if name_ok(s) => Some(Some(s.clone())),
                _ => None,
            }
        };
        let count = |k: &str| v.get(k)?.as_u64().and_then(|n| usize::try_from(n).ok());
        let mut listed = Vec::new();
        for l in v.get("listed")?.as_array()? {
            let name = l.get("name")?.as_str().filter(|s| name_ok(s))?.to_owned();
            listed.push(KeptInf { name, published: text(l.get("published")?)?, folder: text(l.get("folder")?)? });
        }
        let mut unread = Vec::new();
        for u in v.get("unread")?.as_array()? {
            unread.push(Unread { inf: u.get("inf")?.as_str()?.to_owned(), why: u.get("why")?.as_str()?.to_owned() });
        }
        Some(Kept {
            stamp: (json_time(v.get("driver_store")?)?, json_time(v.get("inf_folder")?)?),
            infs: count("infs")?,
            published: count("published")?,
            unread,
            listed,
        })
    }
}

/// Where the kept list is (the app's settings area); None: not kept
static KEPT_FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// Keeps the list of the driver store's INFs that list USB IDs in `path`,
/// read by the first read of this run when the store has not changed since
/// it was written. Deleting the file only makes that read slow again.
pub fn set_kept_file(path: PathBuf) {
    *KEPT_FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
}

/// The index of `windows` as of `at`: from the kept list when it was made
/// at the same stamp, else the whole driver store (and the list is kept
/// anew)
fn read_index(windows: &Path, at: Stamp) -> (Index, &'static str) {
    let file = KEPT_FILE.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let kept = file.as_ref().and_then(|f| std::fs::read_to_string(f).ok()).and_then(|t| Kept::from_json(&t));
    if let Some(kept) = kept.filter(|k| k.stamp == at && at != (None, None))
        && let Some(index) = Index::scan_kept(windows, &kept)
    {
        return (index, "the kept list");
    }
    let index = Index::scan(windows);
    if let Some(file) = file
        && let Err(e) = win_sys::fs::write_atomic_str(&file, &index.kept(at).to_json())
    {
        tracing::debug!("driver packages: the list was not kept ({})", e.kind());
    }
    (index, "the driver store")
}

type ReadListener = Arc<dyn Fn() + Send + Sync>;
static ON_READ: Mutex<Option<ReadListener>> = Mutex::new(None);

/// Calls `f` on the reading thread after each read of the driver packages
/// ended (the first one, and one after the driver store changed): what
/// lists the adapters takes the new index then. One listener; a new one
/// replaces it.
pub fn on_read(f: impl Fn() + Send + Sync + 'static) {
    *ON_READ.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
}

/// Starts reading the driver packages now, on their own thread (the core
/// at its start: the adapter list and a stack's start then find them read)
pub fn start_reading() {
    let _ = this_pc_if_ready();
}

/// Whether a read of the driver packages runs now
pub fn reading() -> bool {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).reading
}

/// How often the kept index is checked against the driver store
pub const RECHECK: Duration = Duration::from_secs(30);
/// How long [`this_pc`] waits for a read of the driver store: the first
/// one after Windows started can take many seconds (measured: 16 s for
/// 950 INFs, 0.4 s once Windows has them in memory)
pub const WAIT: Duration = Duration::from_secs(60);

type Stamp = (Option<SystemTime>, Option<SystemTime>);

#[derive(Default)]
struct Cache {
    latest: Option<Arc<Index>>,
    /// The stamp `latest` was read at
    stamp: Stamp,
    checked: Option<Instant>,
    /// A read runs on its own thread
    reading: bool,
}

static CACHE: Mutex<Cache> = Mutex::new(Cache { latest: None, stamp: (None, None), checked: None, reading: false });
static READ_DONE: Condvar = Condvar::new();

/// When the driver store and the INF folder last changed (a package added
/// or removed changes its folder)
fn stamp(windows: &Path) -> Stamp {
    let modified = |p: PathBuf| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    (modified(windows.join("System32").join("DriverStore").join("FileRepository")), modified(windows.join("INF")))
}

fn windows_dir() -> Option<PathBuf> {
    std::env::var_os("SystemRoot").map(PathBuf::from)
}

/// Starts a read on its own thread when none is kept or the kept one is
/// out of date, unless one runs already
fn refresh(cache: &mut Cache, windows: &Path) {
    if cache.reading {
        return;
    }
    if cache.latest.is_some() {
        if cache.checked.is_some_and(|c| c.elapsed() < RECHECK) {
            return;
        }
        cache.checked = Some(Instant::now());
        if stamp(windows) == cache.stamp {
            return;
        }
    }
    cache.reading = true;
    let windows = windows.to_path_buf();
    let read = move || {
        let started = Instant::now();
        let at = stamp(&windows);
        let (index, from) = read_index(&windows, at);
        let index = Arc::new(index);
        tracing::debug!(
            "driver packages: {} INFs, {} list USB IDs, {} not read; from {from} in {} ms",
            index.infs,
            index.usb_infs,
            index.unread.len(),
            started.elapsed().as_millis()
        );
        {
            let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            *cache = Cache { latest: Some(index), stamp: at, checked: Some(Instant::now()), reading: false };
            READ_DONE.notify_all();
        }
        // Outside the lock: the listener lists the adapters, which asks
        // for the index again
        let listener = ON_READ.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(f) = listener {
            f();
        }
    };
    if let Err(e) = std::thread::Builder::new().name("driver-packages".into()).spawn(read) {
        tracing::debug!("driver packages: no thread for the read ({e})");
        cache.reading = false;
    }
}

/// After BlueCaster changed the driver store (removed a package): the next
/// look at the index checks the store at once instead of after [`RECHECK`]
pub fn recheck_soon() {
    CACHE.lock().unwrap_or_else(|e| e.into_inner()).checked = None;
}

/// The driver packages of this PC as far as read: never waits. The first
/// call starts the read on its own thread and gets None; later calls get
/// the index (an older one while a new read runs after the driver store
/// changed). For what runs often, as the adapter list.
pub fn this_pc_if_ready() -> Option<Arc<Index>> {
    let windows = windows_dir()?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    refresh(&mut cache, &windows);
    cache.latest.clone()
}

/// The driver packages of this PC, waiting at most `timeout` for a read
/// that runs or is needed; the kept index (perhaps None) after that
pub fn this_pc_within(timeout: Duration) -> Option<Arc<Index>> {
    let windows = windows_dir()?;
    let deadline = Instant::now() + timeout;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    refresh(&mut cache, &windows);
    while cache.reading {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        cache = READ_DONE.wait_timeout(cache, left).unwrap_or_else(|e| e.into_inner()).0;
    }
    cache.latest.clone()
}

/// The driver packages of this PC, read once and again only after the
/// driver store or the INF folder changed ([`WAIT`] at most); None without
/// %SystemRoot%
pub fn this_pc() -> Option<Arc<Index>> {
    this_pc_within(WAIT)
}

/// A Realtek chip told by a package's firmware files
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RealtekChip {
    /// A chip of BTstack's Realtek download: its PID in chips::REALTEK_CHIPS
    Family(u16),
    /// A chip whose firmware only Realtek's Windows driver has
    /// (crate::realtek_btnic::CHIPS): its name
    Driver(&'static str),
}

/// What the driver packages tell about an adapter's chip
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identified {
    pub vendor: ChipVendor,
    /// Realtek: the chip, when the files name exactly one
    pub realtek: Option<RealtekChip>,
    /// The package it was told by
    pub package: Package,
}

/// The vendor a Bluetooth driver package is for, from its services and
/// files (the names vendors' Windows drivers use), else its provider.
/// None for another class or a package that tells no vendor (Windows'
/// own Bluetooth driver, WinUSB).
pub fn vendor_of(p: &Package) -> Option<ChipVendor> {
    if !p.bluetooth() {
        return None;
    }
    let services: Vec<String> = p.services.iter().map(|s| s.to_ascii_lowercase()).collect();
    let files: Vec<String> = p.files.iter().map(|f| f.to_ascii_lowercase()).collect();
    let service = |test: &dyn Fn(&str) -> bool| services.iter().any(|s| test(s));
    let file = |test: &dyn Fn(&str) -> bool| files.iter().any(|f| test(f));
    let by_name = [
        // Realtek's Bluetooth filter (RtkBtfilter, RtkBtFilter2) and its
        // firmware (rtl8761b_mp_chip_..._new.dat)
        (
            ChipVendor::Realtek,
            service(&|s| s.starts_with("rtkbtfilter")) || file(&|f| f.starts_with("rtl") && f.contains("mp_chip")),
        ),
        // MediaTek's Bluetooth filter (mtkbtfilterx) and RAM code
        (
            ChipVendor::MediaTek,
            service(&|s| s.starts_with("mtkbt"))
                || file(&|f| f.starts_with("mtkbt") || f.starts_with("bt_ram_code_mt")),
        ),
        // Intel's Bluetooth driver (ibtusb) and its ibt-*.sfi firmware
        (ChipVendor::Intel, service(&|s| s == "ibtusb") || file(&|f| f.starts_with("ibt") && f.ends_with(".sfi"))),
        // Qualcomm's and Qualcomm Atheros' firmware: .dfu patches
        (ChipVendor::Qualcomm, file(&|f| f.ends_with(".dfu"))),
        // Broadcom's Bluetooth driver (bcbtums) and its .hex PatchRAM
        (ChipVendor::Broadcom, service(&|s| s == "bcbtums") || file(&|f| f.starts_with("bcm") && f.ends_with(".hex"))),
        // Barrot's Bluetooth filter (brbtusb)
        (ChipVendor::Barrot, service(&|s| s == "brbtusb") || file(&|f| f == "brbtusb.sys")),
    ];
    let named: Vec<ChipVendor> = by_name.iter().filter(|(_, hit)| *hit).map(|(v, _)| *v).collect();
    if let [one] = named.as_slice() {
        return Some(*one);
    }
    if !named.is_empty() {
        return None; // names of two vendors: not told
    }
    let provider = p.provider.as_deref().unwrap_or_default().to_ascii_lowercase();
    [
        ("realtek", ChipVendor::Realtek),
        ("mediatek", ChipVendor::MediaTek),
        ("intel", ChipVendor::Intel),
        ("qualcomm", ChipVendor::Qualcomm),
        ("atheros", ChipVendor::Qualcomm),
        ("broadcom", ChipVendor::Broadcom),
        ("barrot", ChipVendor::Barrot),
    ]
    .into_iter()
    .find(|(name, _)| provider.contains(name))
    .map(|(_, v)| v)
}

/// The Realtek chip a package's files are firmware of, when they are the
/// firmware of exactly one chip BlueCaster loads: the RTL8761B's file of
/// Realtek's driver, or a file of crate::realtek_btnic's chips
pub fn realtek_chip_of(files: &[String]) -> Option<RealtekChip> {
    let mut chips: Vec<RealtekChip> = Vec::new();
    for f in files {
        let f = f.to_ascii_lowercase();
        let chip = if crate::realtek_btnic::rtl8761b_driver_file(&f) {
            Some(RealtekChip::Family(crate::realtek_btnic::RTL8761B_FAMILY_PID))
        } else {
            crate::realtek_btnic::CHIPS.iter().map(|c| c.2).find(|c| c.file == f).map(|c| RealtekChip::Driver(c.name))
        };
        if let Some(c) = chip
            && !chips.contains(&c)
        {
            chips.push(c);
        }
    }
    match chips.as_slice() {
        [one] => Some(*one),
        _ => None,
    }
}

/// What `packages` (those listing one USB ID) tell about its chip: the
/// vendor all the Bluetooth packages that tell one agree on, and for
/// Realtek the chip when they name exactly one. None when none tells a
/// vendor or two tell different ones.
pub fn identify(packages: &[Package]) -> Option<Identified> {
    let told: Vec<(ChipVendor, &Package)> = packages.iter().filter_map(|p| Some((vendor_of(p)?, p))).collect();
    let vendor = told.first()?.0;
    if told.iter().any(|(v, _)| *v != vendor) {
        return None;
    }
    let mut realtek = None;
    if vendor == ChipVendor::Realtek {
        let chips: Vec<RealtekChip> = told.iter().filter_map(|(_, p)| realtek_chip_of(&p.files)).collect();
        if let Some(first) = chips.first()
            && chips.iter().all(|c| c == first)
        {
            realtek = Some(*first);
        }
    }
    // The package that named the chip, else the first (newest)
    let package = told
        .iter()
        .find(|(_, p)| realtek.is_some() && realtek_chip_of(&p.files) == realtek)
        .or(told.first())
        .map(|(_, p)| (*p).clone())?;
    Some(Identified { vendor, realtek, package })
}

/// USB IDs already logged as identified (one line each per run)
static LOGGED: Mutex<Vec<(u16, u16)>> = Mutex::new(Vec::new());

/// The chip of USB `vid`:`pid` as the driver packages of `index` tell it,
/// for an ID BlueCaster's tables do not know (the caller asks only then).
/// Logs once per ID which package told it.
pub fn identify_usb(index: &Index, vid: u16, pid: u16) -> Option<Identified> {
    let found = identify(&index.packages(vid, pid))?;
    let mut logged = LOGGED.lock().unwrap_or_else(|e| e.into_inner());
    if !logged.contains(&(vid, pid)) {
        logged.push((vid, pid));
        let chip = match found.realtek {
            Some(RealtekChip::Family(pid)) => {
                format!(" {}", crate::chips::realtek_chip_name(pid).unwrap_or("(chip table)"))
            }
            Some(RealtekChip::Driver(name)) => format!(" {name}"),
            None => String::new(),
        };
        tracing::info!(
            "chip: {vid:04X}:{pid:04X} identified from the Windows driver: {}{chip}, {} {}",
            found.vendor.name(),
            found.package.inf,
            found.package.version.as_deref().unwrap_or("(no version)")
        );
    }
    Some(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn package(class: &str, provider: &str, services: &[&str], files: &[&str]) -> Package {
        Package {
            inf: "x.inf".into(),
            published: None,
            provider: Some(provider.into()),
            class: Some(class.into()),
            version: Some("1.0".into()),
            services: services.iter().map(|s| s.to_string()).collect(),
            files: files.iter().map(|s| s.to_string()).collect(),
            per_id: true,
            folder: None,
        }
    }

    #[test]
    fn the_vendor_from_services_and_files() {
        let bt = |services: &[&str], files: &[&str]| vendor_of(&package("Bluetooth", "OEM Inc.", services, files));
        assert_eq!(
            bt(&["RtkBtFilter"], &["RtkBtfilter.sys", "rtl8761b_mp_chip_bt40_fw_asic_rom_patch_new.dat"]),
            Some(ChipVendor::Realtek)
        );
        assert_eq!(bt(&[], &["rtl8852bd_mp_chip_new.dat"]), Some(ChipVendor::Realtek));
        assert_eq!(bt(&["MTKBTFilterx"], &["mtkbtfilterx.sys"]), Some(ChipVendor::MediaTek));
        assert_eq!(bt(&[], &["BT_RAM_CODE_MT7925_1_1_hdr.bin"]), Some(ChipVendor::MediaTek));
        assert_eq!(bt(&["ibtusb"], &["ibtusb.sys", "ibt-0040-0041.sfi"]), Some(ChipVendor::Intel));
        assert_eq!(bt(&["BTFilter"], &["ramps_0x00130201.dfu"]), Some(ChipVendor::Qualcomm));
        assert_eq!(bt(&["bcbtums"], &["BCM20702A1_001.002.014.1443.1467.hex"]), Some(ChipVendor::Broadcom));
        assert_eq!(bt(&["brbtusb"], &[]), Some(ChipVendor::Barrot));
        // Windows' own driver tells none; two vendors' names tell none
        assert_eq!(bt(&["BTHUSB"], &["bthusb.sys"]), None);
        assert_eq!(bt(&["ibtusb"], &["rtl8761b_mp_chip_bt40_fw_asic_rom_patch_new.dat"]), None);
    }

    #[test]
    fn the_provider_only_when_nothing_else_tells() {
        let by = |provider: &str| vendor_of(&package("Bluetooth", provider, &["Filter"], &["filter.sys"]));
        assert_eq!(by("Realtek Semiconductor Corp."), Some(ChipVendor::Realtek));
        assert_eq!(by("Qualcomm Atheros"), Some(ChipVendor::Qualcomm));
        assert_eq!(by("Microsoft"), None);
        // Another class tells nothing, whatever it holds
        assert_eq!(vendor_of(&package("Net", "Realtek", &["rtwlanu"], &["rtl8852bu_mp_chip.bin"])), None);
    }

    #[test]
    fn the_realtek_chip_from_the_firmware_files() {
        let files = |f: &[&str]| f.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            realtek_chip_of(&files(&["RtkBtfilter.sys", "rtl8761b_mp_chip_bt40_fw_asic_rom_patch_new.dat"])),
            Some(RealtekChip::Family(0x8771))
        );
        // The installed copy's name without the extension
        assert_eq!(
            realtek_chip_of(&files(&["rtl8761b_mp_chip_bt40_fw_asic_rom_patch_new"])),
            Some(RealtekChip::Family(0x8771))
        );
        assert_eq!(realtek_chip_of(&files(&["RTL8852BD_MP_CHIP_NEW.DAT"])), Some(RealtekChip::Driver("RTL8852BD")));
        // Two chips' files: not told
        assert_eq!(realtek_chip_of(&files(&["rtl8852bd_mp_chip_new.dat", "rtl8922a_mp_chip_new.dat"])), None);
        assert_eq!(realtek_chip_of(&files(&["rtl8822cu_mp_chip_fw.bin"])), None);
    }

    #[test]
    fn identify_needs_agreement() {
        let rtk = package("Bluetooth", "OEM", &["RtkBtFilter"], &["rtl8852bd_mp_chip_new.dat"]);
        let found = identify(std::slice::from_ref(&rtk)).unwrap();
        assert_eq!((found.vendor, found.realtek), (ChipVendor::Realtek, Some(RealtekChip::Driver("RTL8852BD"))));
        // Windows' own package beside it changes nothing
        let inbox = package("Bluetooth", "Microsoft", &["BTHUSB"], &["bthusb.sys"]);
        assert_eq!(identify(&[inbox.clone(), rtk.clone()]).map(|f| f.vendor), Some(ChipVendor::Realtek));
        assert_eq!(identify(std::slice::from_ref(&inbox)), None);
        // Two vendors: not told
        let mtk = package("Bluetooth", "MediaTek", &["mtkbtfilterx"], &[]);
        assert_eq!(identify(&[rtk.clone(), mtk]), None);
        // A Realtek package without loadable firmware: the vendor only
        let plain = package("Bluetooth", "Realtek", &["RtkBtFilter2"], &["rtkbtfilter2.sys"]);
        assert_eq!(identify(&[plain]).map(|f| (f.vendor, f.realtek)), Some((ChipVendor::Realtek, None)));
    }

    /// A small driver store: a Realtek OEM package in UTF-16, a Wi-Fi
    /// package of the same ID, an inbox-like package that names no vendor,
    /// and the published copy of the first in the INF folder
    #[test]
    fn a_driver_store_is_indexed_by_usb_id() {
        let windows = std::env::temp_dir().join(format!("bc-drvpkg-{}", std::process::id()));
        let store = windows.join("System32").join("DriverStore").join("FileRepository");
        let write = |dir: &str, name: &str, data: &[u8]| {
            let d = store.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join(name), data).unwrap();
        };
        let rtk = "[Version]\r\nClass=Bluetooth\r\nProvider=%P%\r\nDriverVer=01/02/2025,2.0.0.7\r\n\
                   [Manufacturer]\r\n%P%=M,NTamd64.10.0,NTarm64.10.0\r\n\
                   [M.NTamd64.10.0]\r\n%D%=Inst, USB\\VID_1234&PID_ABCD ;OEM\r\n\
                   [M.NTarm64.10.0]\r\n%D%=Inst, USB\\VID_1234&PID_ABCD\r\n\
                   [Inst.NT]\r\nCopyFiles=Fw\r\n[Fw]\r\nrtl8852bd_mp_chip_new.dat\r\n\
                   [Inst.NT.Services]\r\nAddService=RtkBtFilter2,,S\r\n\
                   [Strings]\r\nP=\"OEM Corp.\"\r\nD=\"Adapter\"\r\n";
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(rtk.encode_utf16().flat_map(u16::to_le_bytes));
        write("oemrtk.inf_amd64_1", "oemrtk.inf", &utf16);
        write(
            "wifi.inf_amd64_2",
            "wifi.inf",
            b"[Version]\nClass=Net\nProvider=Realtek\n[Manufacturer]\nR=W\n[W]\nX=I,USB\\VID_1234&PID_ABCD&MI_02\n",
        );
        write(
            "plain.inf_amd64_3",
            "plain.inf",
            b"[Version]\nClass=Bluetooth\n[Manufacturer]\nM\n[M]\nX=I,USB\\VID_1234&PID_0001\n",
        );
        // Names a USB ID outside any models section: counted as unread
        write(
            "odd.inf_amd64_4",
            "odd.inf",
            b"[Version]\nClass=Bluetooth\n[Ids]\nUSB\\VID_1234&PID_0002\n[Manufacturer]\nM\n",
        );
        let inf_dir = windows.join("INF");
        std::fs::create_dir_all(&inf_dir).unwrap();
        std::fs::write(inf_dir.join("oem7.inf"), &utf16).unwrap();
        std::fs::write(inf_dir.join("oem8.inf"), b"[Manufacturer]\nM\n[M]\nX=I,USB\\VID_5555&PID_0001\n").unwrap();
        std::fs::write(inf_dir.join("usb.inf"), b"[Manufacturer]\nM\n[M]\nX=I,USB\\VID_6666&PID_0001\n").unwrap();
        let index = Index::scan(&windows);
        let _ = std::fs::remove_dir_all(&windows);

        let found = index.packages(0x1234, 0xABCD);
        assert_eq!(found.len(), 2, "{found:?}");
        let p = &found[0];
        assert!(p.bluetooth(), "the Bluetooth package first");
        assert_eq!(
            (p.inf.as_str(), p.published.as_deref(), p.version.as_deref(), p.provider.as_deref()),
            ("oemrtk.inf", Some("oem7.inf"), Some("2.0.0.7"), Some("OEM Corp."))
        );
        assert_eq!(
            (p.services.as_slice(), p.files.as_slice(), p.per_id),
            (["RtkBtFilter2".to_string()].as_slice(), ["rtl8852bd_mp_chip_new.dat".to_string()].as_slice(), true)
        );
        assert!(p.folder().is_some());
        let found = identify(&found).unwrap();
        assert_eq!((found.vendor, found.realtek), (ChipVendor::Realtek, Some(RealtekChip::Driver("RTL8852BD"))));
        assert_eq!(index.original_name("OEM7.INF"), Some("oemrtk.inf"));
        assert_eq!(identify(&index.packages(0x1234, 0x0001)), None);
        // An oem*.inf not in the store counts on its own; other INFs of the
        // INF folder do not
        assert_eq!(index.packages(0x5555, 0x0001).first().map(|p| p.inf.as_str()), Some("oem8.inf"));
        assert!(index.packages(0x6666, 0x0001).is_empty());
        assert!(index.packages(0x1234, 0x0002).is_empty());
        assert_eq!(index.unread.iter().map(|u| u.inf.as_str()).collect::<Vec<_>>(), ["odd.inf"]);
        assert_eq!((index.usb_infs, index.published), (4, 1));
    }

    /// The kept list reads the same index from the INFs that list USB IDs
    /// alone, and is refused when one of them is gone or the list is not
    /// this format's
    #[test]
    fn the_kept_list_reads_the_same_index() {
        let windows = std::env::temp_dir().join(format!("bc-drvpkg-kept-{}", std::process::id()));
        let store = windows.join("System32").join("DriverStore").join("FileRepository");
        let inf_dir = windows.join("INF");
        let bt = b"[Version]\nClass=Bluetooth\nProvider=Maker\nDriverVer=01/02/2025,1.2.3.4\n[Manufacturer]\nM\n\
                   [M]\nX=Inst,USB\\VID_1234&PID_ABCD\n[Inst]\nCopyFiles=F\n[F]\nfw.bin\n";
        for (dir, name, data) in [
            ("bt.inf_amd64_1", "bt.inf", &bt[..]),
            ("net.inf_amd64_2", "net.inf", b"[Version]\nClass=Net\n[Manufacturer]\nM\n[M]\nX=I,PCI\\VEN_1\n"),
        ] {
            std::fs::create_dir_all(store.join(dir)).unwrap();
            std::fs::write(store.join(dir).join(name), data).unwrap();
        }
        std::fs::create_dir_all(&inf_dir).unwrap();
        std::fs::write(inf_dir.join("oem3.inf"), bt).unwrap();
        std::fs::write(inf_dir.join("oem4.inf"), b"[Manufacturer]\nM\n[M]\nX=I,USB\\VID_5555&PID_0001\n").unwrap();
        let at = stamp(&windows);
        let full = Index::scan(&windows);
        let text = full.kept(at).to_json();
        // Names only: no folder path
        assert!(!text.contains("System32") && !text.contains("bc-drvpkg-kept"), "{text}");
        let kept = Kept::from_json(&text).unwrap();
        assert_eq!(kept.stamp, at);
        let again = Index::scan_kept(&windows, &kept).unwrap();
        for id in [(0x1234, 0xABCD), (0x5555, 0x0001)] {
            assert_eq!(again.packages(id.0, id.1), full.packages(id.0, id.1), "{id:04X?}");
        }
        assert_eq!((again.infs, again.usb_infs, again.published), (full.infs, full.usb_infs, full.published));
        assert_eq!(again.original_name("oem3.inf"), Some("bt.inf"));
        // A listed INF gone: the store is read again
        std::fs::remove_file(inf_dir.join("oem4.inf")).unwrap();
        assert!(Index::scan_kept(&windows, &kept).is_none());
        let _ = std::fs::remove_dir_all(&windows);
        // Another format, another architecture, a path for a name: not used
        assert!(Kept::from_json(&text.replace("\"format\":1", "\"format\":2")).is_none());
        assert!(Kept::from_json(&text.replace(inf::this_arch(), "mips")).is_none());
        assert!(Kept::from_json(&text.replace("\"bt.inf\"", "\"..\\\\bt.inf\"")).is_none());
        assert!(Kept::from_json("not json").is_none());
    }

    /// A package Zadig generated is indexed by the ID its DeviceID string
    /// names, with its published name; a vendor's package of the same ID is
    /// not taken for one
    #[test]
    fn generated_packages_are_found_by_their_device_id() {
        let windows = std::env::temp_dir().join(format!("bc-drvpkg-gen-{}", std::process::id()));
        let store = windows.join("System32").join("DriverStore").join("FileRepository");
        let zadig = "[Strings]\r\nDeviceID = \"VID_2357&PID_0604\"\r\nV = \"Maker\"\r\n\
                     [Version]\r\nClass = \"USBDevice\"\r\nProvider = \"libwdi\"\r\nCatalogFile = a.cat\r\n\
                     [Manufacturer]\r\n%V% = D,NTamd64,NTarm64\r\n\
                     [D.NTamd64]\r\n\"A\" = I, USB\\%DeviceID%\r\n[D.NTarm64]\r\n\"A\" = I, USB\\%DeviceID%\r\n\
                     [I]\r\nInclude = winusb.inf\r\n[I.Services]\r\nAddService = WinUSB,2,S\r\n";
        let mut utf16 = vec![0xFF, 0xFE];
        utf16.extend(zadig.encode_utf16().flat_map(u16::to_le_bytes));
        let vendor = zadig.replace("\"libwdi\"", "\"Maker Inc.\"").replace("a.cat", "b.cat");
        for (dir, name, data) in [
            ("adapter.inf_amd64_1", "adapter.inf", utf16.clone()),
            ("maker.inf_amd64_2", "maker.inf", vendor.clone().into_bytes()),
        ] {
            std::fs::create_dir_all(store.join(dir)).unwrap();
            std::fs::write(store.join(dir).join(name), data).unwrap();
        }
        let inf_dir = windows.join("INF");
        std::fs::create_dir_all(&inf_dir).unwrap();
        std::fs::write(inf_dir.join("oem14.inf"), &utf16).unwrap();
        std::fs::write(inf_dir.join("oem3.inf"), vendor.as_bytes()).unwrap();
        let index = Index::scan(&windows);
        let _ = std::fs::remove_dir_all(&windows);
        let found = index.generated(0x2357, 0x0604);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].published.as_str(), found[0].original.as_str()), ("oem14.inf", "adapter.inf"));
        assert_eq!(found[0].generated.provider, "libwdi");
        assert_eq!(index.packages(0x2357, 0x0604).len(), 2);
        assert!(index.generated(0x2357, 0x0605).is_empty());
        // Neither names "USB\VID_" literally: not counted as unread
        assert!(index.unread.is_empty(), "{:?}", index.unread);
    }

    /// Reads this PC's driver store and prints what it found: how many
    /// INFs, which could not be read and why, and the vendors told for the
    /// Bluetooth USB IDs. No paths or device IDs are printed.
    /// `cargo test -p bt-host this_pcs_driver_packages -- --ignored --nocapture`
    #[test]
    #[ignore = "reads this PC's driver store"]
    fn this_pcs_driver_packages() {
        let windows = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        let started = Instant::now();
        let index = Index::scan(&windows);
        println!(
            "{} INFs read, {} list USB IDs, {} published copies matched, {} not read, {} ms",
            index.infs,
            index.usb_infs,
            index.published,
            index.unread.len(),
            started.elapsed().as_millis()
        );
        for u in &index.unread {
            println!("  not read: {} ({})", u.inf, u.why);
        }
        let mut ids: Vec<(u16, u16)> = index.usb_ids().collect();
        ids.sort();
        let generated: Vec<GeneratedPackage> = ids.iter().flat_map(|&(v, p)| index.generated(v, p)).collect();
        println!("{} generated packages:", generated.len());
        for g in &generated {
            let x = &g.generated;
            println!(
                "  {:04X}:{:04X}{} {} ({}, {} {})",
                x.vid,
                x.pid,
                x.interface.map(|i| format!("&MI_{i:02X}")).unwrap_or_default(),
                g.published,
                g.original,
                x.provider,
                x.service.as_str()
            );
        }
        let mut by_vendor: std::collections::BTreeMap<String, (usize, std::collections::BTreeSet<String>)> =
            Default::default();
        let mut bluetooth = 0;
        for (vid, pid) in ids {
            let packages = index.packages(vid, pid);
            if !packages.iter().any(Package::bluetooth) {
                continue;
            }
            bluetooth += 1;
            let told = identify(&packages);
            let key = match &told {
                Some(f) => format!(
                    "{}{}",
                    f.vendor.name(),
                    match f.realtek {
                        Some(RealtekChip::Family(p)) =>
                            format!(" / {}", crate::chips::realtek_chip_name(p).unwrap_or("?")),
                        Some(RealtekChip::Driver(n)) => format!(" / {n}"),
                        None => String::new(),
                    }
                ),
                None => "(none)".into(),
            };
            let entry = by_vendor.entry(key).or_default();
            entry.0 += 1;
            for p in packages.iter().filter(|p| p.bluetooth()) {
                entry.1.insert(format!(
                    "{} [{}; {}]",
                    p.inf,
                    p.provider.as_deref().unwrap_or("?"),
                    p.services.join(" ")
                ));
            }
        }
        println!("{bluetooth} USB IDs with a Bluetooth package:");
        for (k, (n, packages)) in by_vendor {
            println!("  {k}: {n} IDs, from {}", packages.into_iter().collect::<Vec<_>>().join(", "));
        }
        // The second call is the cached one
        let t = Instant::now();
        let _ = this_pc();
        let first = t.elapsed();
        let t = Instant::now();
        let _ = this_pc();
        println!("this_pc: first {} ms, cached {} us", first.as_millis(), t.elapsed().as_micros());
        // The kept list of this store: the same index from its USB INFs
        let windows = windows_dir().unwrap();
        let at = stamp(&windows);
        let full = Index::scan(&windows);
        let kept = Kept::from_json(&full.kept(at).to_json()).unwrap();
        let t = Instant::now();
        let again = Index::scan_kept(&windows, &kept).expect("the kept list reads");
        println!(
            "kept list: {} of {} INFs in {} ms, {} bytes",
            kept.listed.len(),
            full.infs,
            t.elapsed().as_millis(),
            full.kept(at).to_json().len()
        );
        for (vid, pid) in full.usb_ids() {
            assert_eq!(again.packages(vid, pid), full.packages(vid, pid), "{vid:04X}:{pid:04X}");
            assert_eq!(again.generated(vid, pid), full.generated(vid, pid), "{vid:04X}:{pid:04X}");
        }
    }
}
