//! Windows driver package INFs: just enough of the format to tell which USB
//! hardware IDs a package serves and what it installs for each. Everything
//! here follows Microsoft's public INF documentation ("INF File Sections and
//! Directives") and the INFs of this PC's driver store.
//!
//! - the text: UTF-16 with its byte order mark, else UTF-8 or ANSI (whose
//!   non-ASCII characters do not matter here)
//! - lines: `;` starts a comment outside double quotes, a `\` at the end
//!   continues the line, `[name]` starts a section (any case; a section
//!   that appears twice is one)
//! - `%token%` is replaced from the [Strings] section (a localized
//!   [Strings.xxxx] fills in what it lacks), `%%` is a `%`
//! - [Manufacturer] names the models sections, each perhaps decorated with
//!   a target ("NTamd64", "NTamd64.10.0...16299"); a models line is
//!   `description = install-section, hardware-id[, compatible-id ...]`
//! - the install section of a model takes the architecture's decoration if
//!   the INF has one (`.NTamd64`, then `.NT`, then none); its CopyFiles
//!   name file-list sections (or `@file`), its `.Services` section adds the
//!   services; `Needs` pulls in sections of this INF

use std::collections::HashMap;

/// An INF's text: UTF-16 with its byte order mark, else UTF-8 or ANSI
pub fn text(data: &[u8]) -> String {
    let utf16 = |bytes: &[u8], le: bool| {
        let units: Vec<u16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| if le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) })
            .collect();
        String::from_utf16_lossy(&units)
    };
    match data {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => String::from_utf8_lossy(data).into_owned(),
    }
}

/// The architecture decoration of this build ("amd64" of "NTamd64")
pub fn this_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else {
        "amd64"
    }
}

/// A parsed INF
#[derive(Debug, Default)]
pub struct Inf {
    /// Lower-case section name -> its lines (comments removed, continued
    /// lines joined, empty lines left out), in file order
    sections: Vec<(String, Vec<String>)>,
    /// Lower-case string key -> value
    strings: HashMap<String, String>,
}

/// One line of a section: the key before `=` (if any) and the fields after
/// it, separated by commas, unquoted and with %tokens% replaced
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub key: Option<String>,
    pub fields: Vec<String>,
}

/// What an INF installs for one hardware ID
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Install {
    /// The install section the ID maps to, as the models line names it
    pub section: String,
    /// The services its .Services section adds (AddService)
    pub services: Vec<String>,
    /// The files its CopyFiles copy: the package's own name of each
    pub files: Vec<String>,
}

impl Inf {
    pub fn parse(text: &str) -> Inf {
        let mut inf = Inf::default();
        let mut current: Option<usize> = None;
        let mut pending = String::new();
        for raw in text.lines() {
            let line = strip_comment(raw).trim();
            // A `\` at the end continues the line
            if let Some(head) = line.strip_suffix('\\') {
                pending.push_str(head);
                pending.push(' ');
                continue;
            }
            let joined;
            let line = if pending.is_empty() {
                line
            } else {
                pending.push_str(line);
                joined = std::mem::take(&mut pending);
                joined.trim()
            };
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix('[')
                && let Some(end) = rest.find(']')
            {
                let name = rest[..end].trim().to_ascii_lowercase();
                current = Some(match inf.sections.iter().position(|(n, _)| *n == name) {
                    Some(i) => i,
                    None => {
                        inf.sections.push((name, Vec::new()));
                        inf.sections.len() - 1
                    }
                });
                continue;
            }
            if let Some(i) = current {
                inf.sections[i].1.push(line.to_owned());
            }
        }
        // [Strings] first, then the localized ones for what it lacks
        let mut string_sections: Vec<&(String, Vec<String>)> =
            inf.sections.iter().filter(|(n, _)| n == "strings" || n.starts_with("strings.")).collect();
        string_sections.sort_by_key(|(n, _)| n != "strings");
        let mut strings = HashMap::new();
        for (_, lines) in string_sections {
            for line in lines {
                let Some((key, value)) = split_key(line) else { continue };
                strings.entry(key.trim().to_ascii_lowercase()).or_insert_with(|| unquote(value.trim()));
            }
        }
        inf.strings = strings;
        inf
    }

    fn lines(&self, name: &str) -> Option<&[String]> {
        let name = name.to_ascii_lowercase();
        self.sections.iter().find(|(n, _)| *n == name).map(|(_, l)| l.as_slice())
    }

    /// The INF has this section (any case)
    pub fn has_section(&self, name: &str) -> bool {
        self.lines(name).is_some()
    }

    /// The entries of a section; none for a section it lacks
    pub fn entries(&self, name: &str) -> Vec<Entry> {
        self.lines(name)
            .unwrap_or_default()
            .iter()
            .map(|line| {
                let (key, value) = match split_key(line) {
                    Some((k, v)) => (Some(self.substitute(&unquote(k.trim()))), v),
                    None => (None, line.as_str()),
                };
                let fields = split_fields(value).iter().map(|f| self.substitute(&unquote(f.trim()))).collect();
                Entry { key, fields }
            })
            .collect()
    }

    /// `%token%` replaced from the strings, `%%` by `%`; an unknown token
    /// (a directory ID such as `%12%`) stays
    pub fn substitute(&self, s: &str) -> String {
        if !s.contains('%') {
            return s.to_owned();
        }
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(start) = rest.find('%') {
            out.push_str(&rest[..start]);
            let after = &rest[start + 1..];
            match after.find('%') {
                Some(0) => {
                    out.push('%');
                    rest = &after[1..];
                }
                Some(end) => {
                    let token = &after[..end];
                    match self.strings.get(&token.to_ascii_lowercase()) {
                        Some(v) => out.push_str(v),
                        None => {
                            out.push('%');
                            out.push_str(token);
                            out.push('%');
                        }
                    }
                    rest = &after[end + 1..];
                }
                None => {
                    out.push_str(&rest[start..]);
                    rest = "";
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// A value of the [Version] section ("Provider", "Class")
    pub fn version_value(&self, key: &str) -> Option<String> {
        self.entries("Version")
            .into_iter()
            .find(|e| e.key.as_deref().is_some_and(|k| k.eq_ignore_ascii_case(key)))
            .map(|e| e.fields.join(","))
            .filter(|v| !v.is_empty())
    }

    pub fn provider(&self) -> Option<String> {
        self.version_value("Provider")
    }

    /// The setup class ("Bluetooth")
    pub fn class(&self) -> Option<String> {
        self.version_value("Class")
    }

    /// The version of `DriverVer = mm/dd/yyyy,w.x.y.z` ("26.40.3.69"); None
    /// without one or with one that is not a version
    pub fn driver_ver(&self) -> Option<String> {
        let entry = self
            .entries("Version")
            .into_iter()
            .find(|e| e.key.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("DriverVer")))?;
        let version = entry.fields.get(1)?.trim();
        let valid = !version.is_empty()
            && version.split('.').count() <= 4
            && version.split('.').all(|p| !p.is_empty() && p.len() <= 5 && p.bytes().all(|b| b.is_ascii_digit()));
        valid.then(|| version.to_owned())
    }

    /// The models sections of [Manufacturer] that exist, best first for
    /// `arch`: decorated with it, decorated with "NT" alone, undecorated,
    /// then other architectures'. Each with the architecture its install
    /// sections are looked up for. An INF without [Manufacturer] (a
    /// fragment) has every section as a models section.
    fn models(&self, arch: &str) -> Vec<(String, String)> {
        if !self.has_section("Manufacturer") {
            return self.sections.iter().map(|(n, _)| (n.clone(), arch.to_owned())).collect();
        }
        let mut ranked: Vec<(u8, String, String)> = Vec::new();
        for e in self.entries("Manufacturer") {
            // `%Mfg% = Models, NTamd64, ...` or just `Models`
            let Some(base) = e.fields.first().filter(|b| !b.is_empty()) else { continue };
            ranked.push((2, base.clone(), arch.to_owned()));
            for deco in &e.fields[1..] {
                let target = deco.to_ascii_lowercase();
                let os = target.split('.').next().unwrap_or_default();
                let Some(deco_arch) = os.strip_prefix("nt") else { continue };
                let (rank, install_arch) = match deco_arch {
                    "" => (1, arch.to_owned()),
                    a if a == arch => (0, arch.to_owned()),
                    a => (3, a.to_owned()),
                };
                ranked.push((rank, format!("{base}.{deco}"), install_arch));
            }
        }
        ranked.sort_by_key(|r| r.0);
        let mut out: Vec<(String, String)> = Vec::new();
        for (_, name, install_arch) in ranked {
            if self.has_section(&name) && !out.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                out.push((name, install_arch));
            }
        }
        out
    }

    /// Every USB VID:PID of the models sections' hardware and compatible IDs
    pub fn usb_ids(&self) -> Vec<(u16, u16)> {
        let mut ids = Vec::new();
        for (section, _) in self.models(this_arch()) {
            for e in self.entries(&section) {
                if e.key.is_none() {
                    continue;
                }
                for id in e.fields.iter().skip(1).filter_map(|f| usb_id(f)) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        ids
    }

    /// Every hardware and compatible ID of every models section (all
    /// architectures), upper case, each once
    pub fn hardware_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for (section, _) in self.models(this_arch()) {
            for e in self.entries(&section) {
                if e.key.is_none() {
                    continue;
                }
                for id in e.fields.iter().skip(1).map(|f| f.trim().to_ascii_uppercase()).filter(|f| !f.is_empty()) {
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
        ids
    }

    /// The [Version] section names a catalog (`CatalogFile`, also
    /// decorated: `CatalogFile.NTamd64`)
    pub fn has_catalog(&self) -> bool {
        self.entries("Version").iter().any(|e| {
            e.key.as_deref().is_some_and(|k| {
                let k = k.to_ascii_lowercase();
                k == "catalogfile" || k.starts_with("catalogfile.")
            }) && e.fields.iter().any(|f| !f.trim().is_empty())
        })
    }

    /// What the INF installs for USB `vid`:`pid` on `arch`: the first
    /// models line that lists it (best models section first). Its files and
    /// services may be empty: the install section then copies nothing of
    /// its own or is missing.
    pub fn install_for(&self, vid: u16, pid: u16, arch: &str) -> Option<Install> {
        for (section, install_arch) in self.models(arch) {
            for e in self.entries(&section) {
                if e.key.is_none() || !e.fields.iter().skip(1).any(|f| usb_id(f) == Some((vid, pid))) {
                    continue;
                }
                let Some(name) = e.fields.first().filter(|n| !n.is_empty()) else { continue };
                return Some(self.install_section(name, &install_arch));
            }
        }
        None
    }

    fn install_section(&self, name: &str, arch: &str) -> Install {
        let mut install = Install { section: name.to_owned(), ..Default::default() };
        let decorated = [format!("{name}.NT{arch}"), format!("{name}.NT"), name.to_owned()];
        let Some(section) = decorated.into_iter().find(|s| self.has_section(s)) else { return install };
        let mut seen = Vec::new();
        self.collect_files(&section, &mut install.files, &mut seen, 0);
        seen.clear();
        self.collect_services(&format!("{section}.Services"), &mut install.services, &mut seen, 0);
        install
    }

    /// `Needs` of this INF's own sections (another INF's are not read)
    fn needed(&self, e: &Entry) -> Vec<String> {
        if !e.key.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("Needs")) {
            return Vec::new();
        }
        e.fields.iter().filter(|f| self.has_section(f)).cloned().collect()
    }

    fn collect_files(&self, section: &str, files: &mut Vec<String>, seen: &mut Vec<String>, depth: u8) {
        if depth > 4 || seen.iter().any(|s| s.eq_ignore_ascii_case(section)) {
            return;
        }
        seen.push(section.to_owned());
        for e in self.entries(section) {
            for needed in self.needed(&e) {
                self.collect_files(&needed, files, seen, depth + 1);
            }
            if !e.key.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("CopyFiles")) {
                continue;
            }
            for f in e.fields.iter().filter(|f| !f.is_empty()) {
                if let Some(file) = f.strip_prefix('@') {
                    push_unique(files, file.trim());
                    continue;
                }
                // A file-list section: `destination[,source[,,flags]]`
                for line in self.entries(f) {
                    let mut names = line.key.into_iter().chain(line.fields);
                    let dest = names.next().unwrap_or_default();
                    let source = names.next().unwrap_or_default();
                    push_unique(files, if source.is_empty() { &dest } else { &source });
                }
            }
        }
    }

    fn collect_services(&self, section: &str, services: &mut Vec<String>, seen: &mut Vec<String>, depth: u8) {
        if depth > 4 || seen.iter().any(|s| s.eq_ignore_ascii_case(section)) {
            return;
        }
        seen.push(section.to_owned());
        for e in self.entries(section) {
            for needed in self.needed(&e) {
                self.collect_services(&needed, services, seen, depth + 1);
            }
            if e.key.as_deref().is_some_and(|k| k.eq_ignore_ascii_case("AddService"))
                && let Some(name) = e.fields.first()
            {
                push_unique(services, name);
            }
        }
    }

    /// The files of the whole package ([SourceDisksFiles], also decorated
    /// with the architecture)
    pub fn source_files(&self, arch: &str) -> Vec<String> {
        let mut files = Vec::new();
        for section in ["SourceDisksFiles".to_owned(), format!("SourceDisksFiles.{arch}")] {
            for e in self.entries(&section) {
                if let Some(k) = e.key {
                    push_unique(&mut files, &k);
                }
            }
        }
        files
    }
}

fn push_unique(list: &mut Vec<String>, item: &str) {
    let item = item.trim();
    if !item.is_empty() && !list.iter().any(|x| x.eq_ignore_ascii_case(item)) {
        list.push(item.to_owned());
    }
}

/// The line without its `;` comment (a `;` in double quotes stays)
fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' if !quoted => return &line[..i],
            _ => {}
        }
    }
    line
}

/// Key and value at the first `=` outside double quotes
fn split_key(line: &str) -> Option<(&str, &str)> {
    let mut quoted = false;
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            '=' if !quoted => return Some((&line[..i], &line[i + 1..])),
            _ => {}
        }
    }
    None
}

/// The comma-separated fields outside double quotes
fn split_fields(value: &str) -> Vec<&str> {
    let mut fields = Vec::new();
    let mut quoted = false;
    let mut start = 0;
    for (i, c) in value.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => {
                fields.push(&value[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    fields.push(&value[start..]);
    fields
}

/// A field without its double quotes (`""` in them is one `"`)
fn unquote(s: &str) -> String {
    match s.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        Some(inner) => inner.replace("\"\"", "\""),
        None => s.to_owned(),
    }
}

/// The VID:PID of a USB hardware ID: `USB\VID_0BDA&PID_B853`, also with
/// `&REV_xxxx` or `&MI_xx` after it (any case)
pub fn usb_id(id: &str) -> Option<(u16, u16)> {
    let id = id.trim().to_ascii_uppercase();
    let rest = id.strip_prefix(r"USB\VID_")?;
    let (vid, rest) = rest.split_at_checked(4)?;
    let rest = rest.strip_prefix("&PID_")?;
    let (pid, rest) = rest.split_at_checked(4)?;
    if !(rest.is_empty() || rest.starts_with('&')) {
        return None;
    }
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit()).then(|| u16::from_str_radix(s, 16).ok()).flatten();
    Some((hex(vid)?, hex(pid)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
; A vendor's filter package ; with comments
[Version]
Signature   = \"$WINDOWS NT$\"
Class=Bluetooth
Provider    = %VENDOR%
DriverVer = 09/11/2023,1.9.1051.3009 ; build

[SourceDisksFiles]
Filter.sys = 1
chip_a_fw.dat = 1
chip_b_fw.dat = 1

[DestinationDirs]
Sys.Copy = 12

[Sys.Copy]
Filter.sys
[ChipA.Copy]
chip_a_fw,chip_a_fw.dat,,0x00002000
[ChipB.Copy]
chip_b_fw.dat

[Manufacturer]
%VENDOR% = Models, NTamd64.10.0...16299, NTarm64

[Models.NTamd64.10.0...16299]
%Dev.A% = InstA, USB\\VID_0BDA&PID_B853 ;8852BD
%Dev.B% = InstB, USB\\VID_1234&PID_5678&REV_0001, USB\\Class_E0&SubClass_01&Prot_01
; %Dev.C% = InstA, USB\\VID_0BDA&PID_0001

[Models.NTarm64]
%Dev.A% = InstArm, USB\\VID_0BDA&PID_B853

[InstA.NT]
Include=bth.inf
Needs=BthUsb.NT, Common
CopyFiles=ChipA.Copy
[Common]
CopyFiles=Sys.Copy, @extra.bin
[InstA.NT.Services]
Needs = BthUsb.NT.Services
AddService = VendorFilter, , Filter_Service_Inst
[InstB]
CopyFiles = ChipB.Copy
[InstArm.NTarm64]
CopyFiles = ChipB.Copy

[Strings]
VENDOR = \"Vendor Semiconductor Corp.\"
Dev.A = \"Adapter A; with \"\"quotes\"\"\"
[Strings.0411]
VENDOR = \"Localized\"
Dev.B = \"B\"
";

    #[test]
    fn version_values_and_strings() {
        let inf = Inf::parse(SAMPLE);
        assert_eq!(inf.provider().as_deref(), Some("Vendor Semiconductor Corp."));
        assert_eq!(inf.class().as_deref(), Some("Bluetooth"));
        assert_eq!(inf.driver_ver().as_deref(), Some("1.9.1051.3009"));
        // A `;` and quotes in a quoted string; a localized one fills in
        assert_eq!(inf.substitute("%Dev.A%"), "Adapter A; with \"quotes\"");
        assert_eq!(inf.substitute("%dev.b%/%12%/100%%"), "B/%12%/100%");
    }

    #[test]
    fn the_install_of_an_id_in_a_decorated_models_section() {
        let inf = Inf::parse(SAMPLE);
        let a = inf.install_for(0x0BDA, 0xB853, "amd64").unwrap();
        assert_eq!(a.section, "InstA");
        assert_eq!(a.services, ["VendorFilter"]);
        // The section's own CopyFiles, those of a needed section and @file;
        // the source name of a renamed copy
        assert_eq!(a.files, ["Filter.sys", "extra.bin", "chip_a_fw.dat"]);
        // A REV suffix, an undecorated install section
        let b = inf.install_for(0x1234, 0x5678, "amd64").unwrap();
        assert_eq!((b.section.as_str(), b.files.as_slice()), ("InstB", ["chip_b_fw.dat".to_string()].as_slice()));
        assert!(b.services.is_empty());
        // ARM64 takes its own models section and install section
        let arm = inf.install_for(0x0BDA, 0xB853, "arm64").unwrap();
        assert_eq!(arm.files, ["chip_b_fw.dat"]);
        // A commented-out line and an unlisted ID
        assert_eq!(inf.install_for(0x0BDA, 0x0001, "amd64"), None);
        assert_eq!(inf.install_for(0x0BDA, 0xB854, "amd64"), None);
        let mut ids = inf.usb_ids();
        ids.sort();
        assert_eq!(ids, [(0x0BDA, 0xB853), (0x1234, 0x5678)]);
        assert_eq!(inf.source_files("amd64"), ["Filter.sys", "chip_a_fw.dat", "chip_b_fw.dat"]);
    }

    #[test]
    fn utf16_and_utf8_texts_parse_alike() {
        let mut le = vec![0xFF, 0xFE];
        le.extend(SAMPLE.encode_utf16().flat_map(u16::to_le_bytes));
        let mut be = vec![0xFE, 0xFF];
        be.extend(SAMPLE.encode_utf16().flat_map(u16::to_be_bytes));
        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend(SAMPLE.as_bytes());
        for data in [le, be, bom, SAMPLE.replace('\n', "\r\n").into_bytes()] {
            let inf = Inf::parse(&text(&data));
            assert_eq!(inf.driver_ver().as_deref(), Some("1.9.1051.3009"));
            assert_eq!(inf.install_for(0x0BDA, 0xB853, "amd64").map(|i| i.services), Some(vec!["VendorFilter".into()]));
        }
    }

    #[test]
    fn continued_lines_and_undecorated_manufacturers() {
        let inf = Inf::parse(
            "[Manufacturer]\r\nModels\r\n[Models]\r\n\"Desc\" = Inst, \\\r\n  USB\\VID_AAAA&PID_0001&MI_00\r\n\
             [Inst]\r\nCopyFiles=@a.sys\r\n[Inst.Services]\r\nAddService=Svc,0x2,Svc_Inst\r\n",
        );
        let i = inf.install_for(0xAAAA, 0x0001, "amd64").unwrap();
        assert_eq!((i.files, i.services), (vec!["a.sys".to_string()], vec!["Svc".to_string()]));
    }

    #[test]
    fn a_package_that_does_not_list_the_id() {
        let inf = Inf::parse(
            "[Version]\nClass=Net\n[Manufacturer]\n%M%=M,NTamd64\n[M.NTamd64]\nX=I,PCI\\VEN_10EC&DEV_8852\n",
        );
        assert_eq!(inf.install_for(0x10EC, 0x8852, "amd64"), None);
        assert!(inf.usb_ids().is_empty());
        assert_eq!(inf.driver_ver(), None);
    }

    #[test]
    fn a_fragment_without_manufacturer_is_searched_whole() {
        let inf = Inf::parse("[RsBthFilterD]\r\n%Desc% = RsBthFilterD, USB\\VID_37AD&PID_0600 ;TPLink BT6\r\n");
        assert_eq!(inf.install_for(0x37AD, 0x0600, "amd64").map(|i| i.section).as_deref(), Some("RsBthFilterD"));
    }

    #[test]
    fn usb_ids_are_read_strictly() {
        assert_eq!(usb_id(r"USB\VID_0BDA&PID_B853"), Some((0x0BDA, 0xB853)));
        assert_eq!(usb_id(r"usb\vid_0bda&pid_b853&rev_0001"), Some((0x0BDA, 0xB853)));
        assert_eq!(usb_id(r"USB\VID_0BDA&PID_B853&MI_00"), Some((0x0BDA, 0xB853)));
        assert_eq!(usb_id(r"USB\VID_0BDA&PID_B8531"), None);
        assert_eq!(usb_id(r"USB\VID_0BDA"), None);
        assert_eq!(usb_id(r"PCI\VEN_10EC&DEV_8852"), None);
        assert_eq!(usb_id(r"USB\Class_E0&SubClass_01&Prot_01"), None);
    }

    #[test]
    fn driver_ver_needs_a_version() {
        let ver = |s: &str| Inf::parse(s).driver_ver();
        assert_eq!(ver("[version]\ndriverver=1/2/2024,1.2.3.4").as_deref(), Some("1.2.3.4"));
        assert_eq!(ver("[Strings]\nDriverVer=01/01/2000,1.0\n"), None);
        assert_eq!(ver("[Version]\nDriverVer=%Date%,%Ver%\n"), None);
        assert_eq!(ver("[Version]\nDriverVer=08/21/2025\n"), None);
        assert_eq!(ver(""), None);
    }
}
