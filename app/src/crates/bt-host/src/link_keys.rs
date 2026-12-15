//! Link keys in link_keys.txt (the settings folder's `pairing\`, the caller
//! names the file), in v1's format, so
//! headphones paired with v1 connect without pairing again:
//!
//! ```text
//! # BTstack link key database — do not edit while app is running
//! XX-XX-XX-XX-XX-XX <32 hex digits of the key> <key type>
//! ```
//!
//! Kept in memory and written in full (temp file + rename) on every change,
//! encrypted for the Windows user ([`win_sys::dpapi`]); a plain-text file
//! (v1, older v3 builds) is read and rewritten encrypted.
//!
//! Each adapter has its own file beside it ([`adapter_file`]:
//! `link_keys_A1B2C3D4E5F6.txt`), as the LE bonds have: a device keeps a key
//! for each address it paired with, so the key made with one adapter is no
//! use to another, and in one file a pairing on one adapter replaced the
//! other's key. The stack starts on the shared file and takes the adapter's
//! own once it read the adapter's address
//! ([`FileLinkKeyStore::open_for_adapter`]; the first start on an adapter
//! copies the shared file, each line marked `copied` until the adapter
//! stores its own key of that device: deleting a copied key leaves the
//! shared file's alone, it is another adapter's). The shared file stays
//! the latest key of each
//! device, whichever adapter made it: the adapter files write their keys
//! through to it, and what reads keys without an adapter (the device list,
//! the copy to the service) reads it.
//!
//! A key an LE pairing derived on an adapter (`crate::ctkd` in btstack-sys)
//! is marked `derived` in that adapter's file, the line's fourth word as
//! `copied` is, until a classic pairing replaces it. The shared file keeps
//! three words per line: older builds and the service's copy read it.

use std::path::{Path, PathBuf};

use btstack_sys::LinkKeyStore;

/// v1 kept at most 32 keys; the oldest goes first
const MAX_LINK_KEYS: usize = 32;
/// The classic keys LE pairings replaced (issue #671), beside the link keys
const REPLACED_FILE: &str = "link_keys_replaced.txt";
/// The devices that turned down the key an LE pairing derived
/// ([`LinkKeyStore::refuse_from_le`]), beside the shared file: one
/// `XX-XX-XX-XX-XX-XX` per line, no keys in it. A device's own behaviour,
/// so one file for every adapter; forgetting the device clears it
/// ([`forget_except`]). Not taken to the service: learned again there.
const REFUSED_FILE: &str = "link_keys_refused.txt";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkKeyEntry {
    pub addr: [u8; 6],
    pub key: [u8; 16],
    pub key_type: i32,
}

pub struct FileLinkKeyStore {
    path: PathBuf,
    entries: Vec<LinkKeyEntry>,
    /// An adapter's file: the shared file its keys are written through to
    shared: Option<PathBuf>,
    /// An adapter's file: the devices whose key came with the copy of the
    /// shared file (another adapter may have made it), not from a pairing
    /// on this adapter
    copied: Vec<[u8; 6]>,
    /// An adapter's file: the devices whose key an LE pairing on this
    /// adapter derived (never a copied one)
    derived: Vec<[u8; 6]>,
}

/// The fourth word of a line in an adapter's file whose key was copied
/// from the shared file (older builds read three words and only the
/// shared file)
const COPIED: &str = "copied";
/// The fourth word of a line in an adapter's file whose key an LE pairing
/// on that adapter derived
const DERIVED: &str = "derived";

/// The link key file of the adapter with the public address `local`
/// (display order), beside the shared file `shared`: `link_keys.txt` ->
/// `link_keys_A1B2C3D4E5F6.txt`
pub fn adapter_file(shared: &Path, local: &[u8; 6]) -> PathBuf {
    crate::le_bond_file::adapter_file(shared, local)
}

/// The adapters' link key files beside the shared file `shared`
pub fn adapter_files(shared: &Path) -> Vec<PathBuf> {
    crate::le_bond_file::adapter_files(shared)
}

/// The keys the adapter with the public address `local` uses while no
/// stack holds them: its own file, or the shared file for an adapter that
/// has none yet (or an adapter not known)
pub fn entries_for_adapter(shared: &Path, local: Option<&[u8; 6]>) -> Vec<LinkKeyEntry> {
    let file = local.map(|l| adapter_file(shared, l)).filter(|own| own.exists());
    FileLinkKeyStore::open(file.as_deref().unwrap_or(shared)).entries
}

fn parse_line(line: &str) -> Option<LinkKeyEntry> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.starts_with('#') || line.is_empty() {
        return None;
    }
    let mut parts = line.split_whitespace();
    let addr = crate::events::parse_addr(parts.next()?)?;
    let hex = parts.next()?;
    // 32 hex digits, read as bytes: a line with other characters is skipped
    // (slicing the str at byte offsets could split a character and panic)
    let hex = hex.as_bytes();
    if hex.len() != 32 {
        return None;
    }
    let mut key = [0u8; 16];
    let digit = |c: u8| char::from(c).to_digit(16);
    for (i, k) in key.iter_mut().enumerate() {
        *k = (digit(hex[i * 2])? * 16 + digit(hex[i * 2 + 1])?) as u8;
    }
    let key_type = parts.next()?.parse().ok()?;
    Some(LinkKeyEntry { addr, key, key_type })
}

fn format_entry(e: &LinkKeyEntry) -> String {
    let addr: Vec<String> = e.addr.iter().map(|b| format!("{b:02X}")).collect();
    let key: String = e.key.iter().map(|b| format!("{b:02x}")).collect();
    format!("{} {} {}\n", addr.join("-"), key, e.key_type)
}

impl FileLinkKeyStore {
    /// Loads the file (missing, unreadable or not decryptable: empty); its
    /// folder is made when a key is saved
    pub fn open(file: &Path) -> FileLinkKeyStore {
        let store = Self::load(file);
        tracing::info!("link keys: {} loaded", store.entries.len());
        store
    }

    fn load(file: &Path) -> FileLinkKeyStore {
        let path = file.to_path_buf();
        let lines: Vec<(LinkKeyEntry, Option<String>)> = win_sys::dpapi::read_secret(&path)
            .map(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .lines()
                    .filter_map(|l| Some((parse_line(l)?, l.split_whitespace().nth(3).map(str::to_string))))
                    .take(MAX_LINK_KEYS)
                    .collect()
            })
            .unwrap_or_default();
        let marked =
            |mark: &str| lines.iter().filter(|(_, m)| m.as_deref() == Some(mark)).map(|(e, _)| e.addr).collect();
        let (copied, derived) = (marked(COPIED), marked(DERIVED));
        let entries = lines.into_iter().map(|(e, _)| e).collect();
        FileLinkKeyStore { path, entries, shared: None, copied, derived }
    }

    /// The keys of the adapter with the public address `local`: its own
    /// file beside the shared file `shared`, a copy of the shared file the
    /// first time; its changes are written through to the shared file
    pub fn open_for_adapter(shared: &Path, local: &[u8; 6]) -> FileLinkKeyStore {
        let path = adapter_file(shared, local);
        let mut store = if path.exists() {
            let store = FileLinkKeyStore::open(&path);
            tracing::info!("link keys: the keys of this adapter, its own file");
            store
        } else {
            let mut store = FileLinkKeyStore::open(shared);
            store.path = path;
            store.copied = store.entries.iter().map(|e| e.addr).collect();
            // Another adapter's derived key is no key this one derived
            store.derived.clear();
            store.save();
            tracing::info!("link keys: the first start on this adapter: its keys start as a copy of the shared file");
            store
        };
        store.shared = Some(shared.to_path_buf());
        store
    }

    /// Where the classic keys an LE pairing replaced are kept
    /// ([`LinkKeyStore::keep_replaced`]): beside the file, in its format
    fn replaced(&self) -> FileLinkKeyStore {
        Self::load(&self.path.with_file_name(REPLACED_FILE))
    }

    /// `addr` taken out of the kept replaced keys; its entry if there was one
    fn remove_replaced(&self, addr: &[u8; 6]) -> Option<LinkKeyEntry> {
        let mut kept = self.replaced();
        let i = kept.entries.iter().position(|e| &e.addr == addr)?;
        let entry = kept.entries.remove(i);
        kept.save();
        Some(entry)
    }

    pub fn entries(&self) -> &[LinkKeyEntry] {
        &self.entries
    }

    fn save(&self) {
        let mut text = String::from("# BTstack link key database \u{2014} do not edit while app is running\n");
        for e in &self.entries {
            let line = format_entry(e);
            let mark = if self.copied.contains(&e.addr) {
                Some(COPIED)
            } else if self.derived.contains(&e.addr) {
                Some(DERIVED)
            } else {
                None
            };
            match mark {
                Some(m) => text.push_str(&format!("{} {m}\n", line.trim_end())),
                None => text.push_str(&line),
            }
        }
        if let Err(e) = win_sys::dpapi::write_secret(&self.path, text.as_bytes()) {
            tracing::error!("link keys: cannot write the file: {e}");
        }
    }
}

/// Deletes `addr`'s key from the shared file `file` and every adapter's
/// file while no stack holds them (a running stack:
/// [`crate::BtHost::forget_link_key`])
pub fn forget(file: &Path, addr: &[u8; 6]) {
    forget_except(file, None, addr);
}

/// [`forget`], but the file `held` (the one a running stack holds and
/// deletes from itself) is left alone. The device is no longer remembered
/// as turning down derived keys either: forgotten, BlueCaster knows
/// nothing of it (a factory reset also fails with the stored key).
pub fn forget_except(file: &Path, held: Option<&Path>, addr: &[u8; 6]) {
    for f in std::iter::once(file.to_path_buf()).chain(adapter_files(file)) {
        if Some(f.as_path()) != held {
            FileLinkKeyStore::open(&f).delete(addr);
        }
    }
    set_refused(file, addr, false);
}

/// The devices of [`REFUSED_FILE`] beside the shared file `shared`
fn refused(shared: &Path) -> Vec<[u8; 6]> {
    std::fs::read_to_string(shared.with_file_name(REFUSED_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| crate::events::parse_addr(l.split_whitespace().next()?))
        .collect()
}

/// Adds `addr` to or takes it out of [`REFUSED_FILE`] beside the shared
/// file `shared`; the file is written only on a change
fn set_refused(shared: &Path, addr: &[u8; 6], on: bool) {
    let mut list = refused(shared);
    if list.contains(addr) == on {
        return;
    }
    list.retain(|a| a != addr);
    if on {
        list.push(*addr);
    }
    let text: String = list
        .iter()
        .map(|a| {
            let a: Vec<String> = a.iter().map(|b| format!("{b:02X}")).collect();
            format!("{}\n", a.join("-"))
        })
        .collect();
    let path = shared.with_file_name(REFUSED_FILE);
    if let Err(e) = win_sys::fs::write_atomic_str(&path, &text) {
        tracing::error!("link keys: cannot write {REFUSED_FILE}: {e}");
    }
}

/// Whether a failed classic authentication says the device turned the
/// stored key down ([`LinkKeyStore::refuse_from_le`]): not when that key
/// encrypted the link or the authentication collided with the device's own
/// (#602), which a second try may still hit; the device took the key
pub(crate) fn key_turned_down(collision: bool, encrypted: bool) -> bool {
    !(collision || encrypted)
}

/// Stores `addr`'s key in the file of the adapter with the public address
/// `local` (and through it the shared file `file`) while no stack holds
/// them; without an adapter in the shared file alone
pub fn store_for_adapter(file: &Path, local: Option<&[u8; 6]>, addr: &[u8; 6], key: &[u8; 16], key_type: i32) {
    match local {
        Some(l) => FileLinkKeyStore::open_for_adapter(file, l).put(addr, key, key_type),
        None => store(file, addr, key, key_type),
    }
}

/// Stores `addr`'s key in `file` while no stack holds the file (a running
/// stack: [`crate::BtHost::store_link_key`])
pub fn store(file: &Path, addr: &[u8; 6], key: &[u8; 16], key_type: i32) {
    FileLinkKeyStore::open(file).put(addr, key, key_type);
}

impl LinkKeyStore for FileLinkKeyStore {
    fn get(&mut self, addr: &[u8; 6]) -> Option<([u8; 16], i32)> {
        let found = self.entries.iter().find(|e| &e.addr == addr).map(|e| (e.key, e.key_type));
        tracing::debug!(
            "link keys: lookup for {}: {}",
            crate::events::addr_str(addr),
            match &found {
                Some((_, t)) => format!("found (type {t})"),
                None => "none".into(),
            }
        );
        found
    }

    fn put(&mut self, addr: &[u8; 6], key: &[u8; 16], key_type: i32) {
        // This adapter's own key from now on, from a classic pairing (ctkd
        // marks a derived one after this)
        self.copied.retain(|a| a != addr);
        self.derived.retain(|a| a != addr);
        match self.entries.iter_mut().find(|e| &e.addr == addr) {
            Some(e) => {
                e.key = *key;
                e.key_type = key_type;
            }
            None => {
                if self.entries.len() >= MAX_LINK_KEYS {
                    let oldest = self.entries.remove(0);
                    self.copied.retain(|a| *a != oldest.addr);
                    self.derived.retain(|a| *a != oldest.addr);
                }
                self.entries.push(LinkKeyEntry { addr: *addr, key: *key, key_type });
            }
        }
        self.save();
        tracing::info!("link keys: stored the key of {}", crate::events::addr_str(addr));
        tracing::debug!("link keys: key type {key_type}, {} stored in all", self.entries.len());
        // The shared file keeps the latest key of each device
        if let Some(shared) = &self.shared {
            store(shared, addr, key, key_type);
        }
    }

    fn delete(&mut self, addr: &[u8; 6]) {
        let gone: Vec<LinkKeyEntry> = self.entries.iter().filter(|e| &e.addr == addr).cloned().collect();
        if !gone.is_empty() {
            let was_copied = self.copied.contains(addr);
            self.copied.retain(|a| a != addr);
            self.derived.retain(|a| a != addr);
            self.entries.retain(|e| &e.addr != addr);
            self.save();
            tracing::info!("link keys: deleted the key of {}", crate::events::addr_str(addr));
            // The shared file's copy goes with it if it is this pairing's
            // (another adapter's key of the device stays, and so does one
            // this adapter only copied from the shared file)
            if let Some(shared) = self.shared.as_ref().filter(|_| !was_copied) {
                let mut s = FileLinkKeyStore::open(shared);
                if s.entries.iter().any(|e| gone.contains(e)) {
                    s.delete(addr);
                }
            }
        }
        // A forgotten or newly paired device has no use for an older key
        if self.remove_replaced(addr).is_some() {
            tracing::debug!("link keys: dropped the replaced key of {}", crate::events::addr_str(addr));
        }
    }

    fn keep_replaced(&mut self, addr: &[u8; 6], key: &[u8; 16], key_type: i32) {
        let mut kept = self.replaced();
        kept.entries.retain(|e| &e.addr != addr);
        if kept.entries.len() >= MAX_LINK_KEYS {
            kept.entries.remove(0);
        }
        kept.entries.push(LinkKeyEntry { addr: *addr, key: *key, key_type });
        kept.save();
        tracing::info!("link keys: kept the replaced key of {}", crate::events::addr_str(addr));
    }

    fn take_replaced(&mut self, addr: &[u8; 6]) -> Option<([u8; 16], i32)> {
        self.remove_replaced(addr).map(|e| (e.key, e.key_type))
    }

    fn mark_from_le(&mut self, addr: &[u8; 6]) {
        // An adapter's own file only: the shared file keeps three words
        if self.shared.is_none() || self.copied.contains(addr) || !self.entries.iter().any(|e| &e.addr == addr) {
            return;
        }
        if !self.derived.contains(addr) {
            self.derived.push(*addr);
            self.save();
        }
    }

    fn is_from_le(&mut self, addr: &[u8; 6]) -> bool {
        self.derived.contains(addr) && !self.copied.contains(addr) && self.entries.iter().any(|e| &e.addr == addr)
    }

    fn refuse_from_le(&mut self, addr: &[u8; 6]) {
        let Some(shared) = self.shared.as_deref() else { return };
        set_refused(shared, addr, true);
        tracing::info!(
            "link keys: a device turned down the key its LE pairing gave: its later LE pairings leave its classic key alone"
        );
    }

    fn refuses_from_le(&mut self, addr: &[u8; 6]) -> bool {
        refused(self.shared.as_deref().unwrap_or(&self.path)).contains(addr)
    }

    fn at(&self, index: usize) -> Option<([u8; 6], [u8; 16], i32)> {
        self.entries.get(index).map(|e| (e.addr, e.key, e.key_type))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines of a link key file, decrypted
    fn lines_of(file: &Path) -> Vec<String> {
        let bytes = win_sys::dpapi::read_secret(file).unwrap();
        String::from_utf8_lossy(&bytes).lines().filter(|l| !l.starts_with('#')).map(str::to_string).collect()
    }

    #[test]
    fn a_derived_key_is_marked_in_its_adapters_file_only() {
        let dir = std::env::temp_dir().join(format!("bluecaster-lk-derived-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shared = dir.join("link_keys.txt");
        let dev = [1, 2, 3, 4, 5, 6];
        let (a, b) = ([0xA1; 6], [0xB2; 6]);
        // An LE pairing on adapter A derives the key
        let mut on_a = FileLinkKeyStore::open_for_adapter(&shared, &a);
        assert!(!on_a.is_from_le(&dev));
        on_a.put(&dev, &[1; 16], 7);
        on_a.mark_from_le(&dev);
        assert!(on_a.is_from_le(&dev));
        // The fourth word of A's line; A's file opened again reads it
        assert_eq!(lines_of(&adapter_file(&shared, &a)), [format!("01-02-03-04-05-06 {} 7 derived", "01".repeat(16))]);
        assert!(FileLinkKeyStore::open_for_adapter(&shared, &a).is_from_le(&dev));
        // The shared file keeps three words per line
        assert!(lines_of(&shared).iter().all(|l| l.split_whitespace().count() == 3));
        // Adapter B's first start copies the key: copied, never derived
        let mut on_b = FileLinkKeyStore::open_for_adapter(&shared, &b);
        assert!(!on_b.is_from_le(&dev));
        on_b.mark_from_le(&dev);
        assert!(!on_b.is_from_le(&dev));
        assert!(lines_of(&adapter_file(&shared, &b))[0].ends_with(" copied"));
        // A classic pairing on B leaves A's mark alone
        on_b.put(&dev, &[2; 16], 4);
        assert!(!on_b.is_from_le(&dev));
        assert!(FileLinkKeyStore::open_for_adapter(&shared, &a).is_from_le(&dev));
        assert!(lines_of(&shared).iter().all(|l| l.split_whitespace().count() == 3));
        // A classic pairing on A clears it; so does deleting the key
        on_a.put(&dev, &[3; 16], 4);
        assert!(!on_a.is_from_le(&dev));
        on_a.mark_from_le(&dev);
        on_a.delete(&dev);
        on_a.put(&dev, &[3; 16], 4);
        assert!(!on_a.is_from_le(&dev));
        // Without an adapter (the shared file itself) nothing is marked
        let mut plain = FileLinkKeyStore::open(&shared);
        plain.mark_from_le(&dev);
        assert!(!plain.is_from_le(&dev));
        assert!(lines_of(&shared).iter().all(|l| l.split_whitespace().count() == 3));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refusal_holds_for_every_adapter_until_the_device_is_forgotten() {
        let dir = std::env::temp_dir().join(format!("bluecaster-lk-refused-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let shared = dir.join("link_keys.txt");
        let (dev, other) = ([1, 2, 3, 4, 5, 6], [6, 5, 4, 3, 2, 1]);
        let (a, b) = ([0xA1; 6], [0xB2; 6]);
        let mut on_a = FileLinkKeyStore::open_for_adapter(&shared, &a);
        on_a.put(&dev, &[1; 16], 7);
        on_a.mark_from_le(&dev);
        on_a.refuse_from_le(&dev);
        on_a.refuse_from_le(&other);
        assert!(on_a.refuses_from_le(&dev));
        // No keys in the file, beside the shared one; every adapter reads it
        assert_eq!(
            std::fs::read_to_string(dir.join(REFUSED_FILE)).unwrap(),
            "01-02-03-04-05-06
06-05-04-03-02-01
"
        );
        assert!(FileLinkKeyStore::open_for_adapter(&shared, &b).refuses_from_le(&dev));
        assert!(FileLinkKeyStore::open(&shared).refuses_from_le(&dev));
        // A classic pairing, or the key dropped (ctkd's Dropped, pairing
        // again), leaves it
        on_a.put(&dev, &[2; 16], 4);
        on_a.delete(&dev);
        assert!(on_a.refuses_from_le(&dev));
        // Forgetting the device clears it, with a stack running or not
        forget_except(&shared, Some(&adapter_file(&shared, &a)), &dev);
        assert!(!on_a.refuses_from_le(&dev));
        assert!(on_a.refuses_from_le(&other));
        forget(&shared, &other);
        assert!(!on_a.refuses_from_le(&other));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_key_that_encrypted_the_link_or_collided_was_not_turned_down() {
        assert!(key_turned_down(false, false));
        assert!(!key_turned_down(true, false));
        assert!(!key_turned_down(false, true));
        assert!(!key_turned_down(true, true));
    }

    #[test]
    fn a_replaced_key_is_kept_once_and_goes_with_the_device() {
        let dir = std::env::temp_dir().join(format!("bluecaster-lk-replaced-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("link_keys.txt");
        let addr = [0x00, 0xA2, 0xD0, 0x00, 0x00, 0x02];
        let mut store = FileLinkKeyStore::open(&file);
        store.put(&addr, &[1; 16], 7);
        store.keep_replaced(&addr, &[2; 16], 4);
        // Encrypted beside the link keys, not among them
        let kept = std::fs::read(dir.join(REPLACED_FILE)).unwrap();
        assert!(win_sys::dpapi::is_encrypted(&kept));
        assert_eq!(store.get(&addr), Some(([1; 16], 7)));
        // Taken once
        assert_eq!(store.take_replaced(&addr), Some(([2; 16], 4)));
        assert_eq!(store.take_replaced(&addr), None);
        // Forgetting the device drops what was kept of it
        store.keep_replaced(&addr, &[2; 16], 4);
        store.delete(&addr);
        assert_eq!(store.take_replaced(&addr), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v1_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("bluecaster-lk-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("link_keys.txt");
        std::fs::write(
            &file,
            "# BTstack link key database \u{2014} do not edit while app is running\n\
             00-A2-D0-00-00-02 00112233445566778899aabbccddeeff 4\n\
             garbage line\n",
        )
        .unwrap();
        let mut store = FileLinkKeyStore::open(&file);
        // The plain-text file was rewritten encrypted
        let on_disk = std::fs::read(&file).unwrap();
        assert!(win_sys::dpapi::is_encrypted(&on_disk));
        assert!(!String::from_utf8_lossy(&on_disk).contains("00112233"));
        let addr = [0x00, 0xA2, 0xD0, 0x00, 0x00, 0x02];
        let (key, t) = store.get(&addr).unwrap();
        assert_eq!(key[0], 0x00);
        assert_eq!(key[15], 0xFF);
        assert_eq!(t, 4);
        store.put(&[1, 2, 3, 4, 5, 6], &[7; 16], 5);
        let reread = FileLinkKeyStore::open(&file);
        assert_eq!(reread.entries().len(), 2);
        assert_eq!(reread.entries()[1].addr, [1, 2, 3, 4, 5, 6]);
        store.delete(&addr);
        assert_eq!(FileLinkKeyStore::open(&file).entries().len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn each_adapter_has_its_own_keys() {
        let dir = std::env::temp_dir().join(format!("bluecaster-lk-adapters-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let shared = dir.join("link_keys.txt");
        let dev = [1, 2, 3, 4, 5, 6];
        let (a, b) = ([0xA1; 6], [0xB2; 6]);
        store(&shared, &dev, &[1; 16], 4);
        // The first start on an adapter copies the shared file
        let mut on_a = FileLinkKeyStore::open_for_adapter(&shared, &a);
        assert_eq!(on_a.get(&dev).unwrap().0, [1; 16]);
        assert_eq!(adapter_file(&shared, &a).file_name().unwrap(), "link_keys_A1A1A1A1A1A1.txt");
        // A pairing on adapter B: its own file and the shared one have the
        // new key, adapter A keeps its own
        let mut on_b = FileLinkKeyStore::open_for_adapter(&shared, &b);
        on_b.put(&dev, &[2; 16], 5);
        assert_eq!(FileLinkKeyStore::open_for_adapter(&shared, &a).get(&dev).unwrap().0, [1; 16]);
        assert_eq!(FileLinkKeyStore::open(&shared).get(&dev).unwrap().0, [2; 16]);
        assert_eq!(entries_for_adapter(&shared, Some(&b))[0].key, [2; 16]);
        assert_eq!(entries_for_adapter(&shared, Some(&[0xC3; 6]))[0].key, [2; 16]);
        // A key an adapter only copied from the shared file (B's here) does
        // not take the shared file's with it, also after a restart
        let c = [0xC3; 6];
        drop(FileLinkKeyStore::open_for_adapter(&shared, &c));
        let mut on_c = FileLinkKeyStore::open_for_adapter(&shared, &c);
        assert_eq!(on_c.get(&dev).unwrap().0, [2; 16]);
        on_c.delete(&dev);
        assert!(on_c.get(&dev).is_none());
        assert_eq!(FileLinkKeyStore::open(&shared).get(&dev).unwrap().0, [2; 16]);
        // A's key going does not take B's copy in the shared file
        on_a.delete(&dev);
        assert_eq!(FileLinkKeyStore::open(&shared).get(&dev).unwrap().0, [2; 16]);
        // B's does
        on_b.delete(&dev);
        assert!(FileLinkKeyStore::open(&shared).entries().is_empty());
        // Forgetting a device takes it from every file
        on_a.put(&dev, &[3; 16], 4);
        on_b.put(&dev, &[4; 16], 4);
        forget(&shared, &dev);
        for f in [shared.clone(), adapter_file(&shared, &a), adapter_file(&shared, &b)] {
            assert!(FileLinkKeyStore::open(&f).entries().is_empty(), "{}", f.display());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn bad_lines_are_skipped() {
        let addr = "00-A2-D0-00-00-02";
        let good = parse_line(&format!("{addr} 00112233445566778899aabbccddeeFF 4")).unwrap();
        assert_eq!(good.key[1], 0x11);
        assert_eq!(good.key[15], 0xFF);
        // 32 bytes but not ASCII: no panic, no entry
        for key in [
            "\u{e9}112233445566778899aabbccddeeff",
            "0\u{e9}112233445566778899aabbccddeef",
            "0011223344556677889\u{3042}bccddeeff0",
        ] {
            assert_eq!(key.len(), 32, "{key}");
            assert!(parse_line(&format!("{addr} {key} 4")).is_none(), "{key}");
        }
        for bad in [
            "+0112233445566778899aabbccddeeff 4",
            "0g112233445566778899aabbccddeeff 4",
            "00112233445566778899aabbccddeeff",
            "00112233445566778899aabbccddeef 4",
        ] {
            assert!(parse_line(&format!("{addr} {bad}")).is_none(), "{bad}");
        }
    }
}
