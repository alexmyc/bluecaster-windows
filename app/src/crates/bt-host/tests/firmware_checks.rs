//! The checks each firmware loader applies before it takes a file
//! (crate::firmware_pick): a good sample of each format passes; a web page,
//! an empty file, a cut-short file and another format do not. Every sample
//! is built here from the layout the loader's own parser reads; no vendor
//! firmware is used.

use bt_host::firmware_pick::{Check, full_check};
use bt_host::{atheros, broadcom, intel, mediatek, qualcomm, realtek_btnic};

const WEB_PAGE: &[u8] = b"<!DOCTYPE html>\n<html><head><title>linux-firmware</title></head></html>";

fn le32(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

/// Asserts `good` passes `check` under `name`, and that a web page, an
/// empty file, `good` cut to `cut` bytes and every `bad` sample do not
fn assert_check(check: Check, name: &str, good: &[u8], cut: usize, bad: &[&[u8]]) {
    assert_eq!(full_check(check, name, good), Ok(()), "{name}: the good sample");
    assert_eq!(full_check(check, name, WEB_PAGE), Err("a web page, not firmware"), "{name}");
    assert_eq!(full_check(check, name, b""), Err("an empty file"), "{name}");
    assert!(full_check(check, name, &good[..cut]).is_err(), "{name}: cut to {cut} bytes");
    for b in bad {
        assert!(full_check(check, name, b).is_err(), "{name}: {b:02X?}");
    }
}

/// A MediaTek MT79xx file: 32-byte header, 64-byte global descriptor with
/// the section count at 12, one 64-byte map per section (offset at word 1,
/// size at word 4, type at word 7), then the data
fn mediatek_file() -> Vec<u8> {
    let mut f = vec![0u8; 32 + 64 + 64];
    f[..14].copy_from_slice(b"20261201000000");
    f[32 + 12..32 + 16].copy_from_slice(&le32(1));
    let map = 32 + 64;
    f[map + 4..map + 8].copy_from_slice(&le32(160));
    f[map + 16..map + 20].copy_from_slice(&le32(16));
    f.extend([0x5A; 16]);
    f
}

#[test]
fn mediatek_files() {
    let f = mediatek_file();
    let mut no_sections = f.clone();
    no_sections[32 + 12] = 0;
    let mut outside = f.clone();
    outside[32 + 64 + 4..32 + 64 + 8].copy_from_slice(&le32(10_000));
    for name in ["BT_RAM_CODE_MT7922_1_1_hdr.bin", "BT_RAM_CODE_MT7925_1_1_hdr.bin"] {
        assert_check(mediatek::check_file, name, &f, f.len() - 1, &[&no_sections, &outside]);
    }
    // The MT7663's patch: a 30-byte header naming the platform
    let mut patch = vec![0u8; 30];
    patch[0x10..0x14].copy_from_slice(b"7663");
    patch.extend([0x11; 64]);
    let mut other = patch.clone();
    other[0x10..0x14].copy_from_slice(b"7961");
    assert_check(mediatek::check_file, "mt7663_patch_e2_hdr.bin", &patch, 30, &[&other]);
}

#[test]
fn mediatek_containers() {
    // "MTK-", the count at 4, from 0x10 an entry of 0x4C bytes: the name,
    // offset at 0x40, size at 0x44
    let file = mediatek_file();
    let mut c = vec![0u8; 0x10 + 2 * 0x4C];
    c[..4].copy_from_slice(b"MTK-");
    c[4] = 2;
    let at = c.len() as u32;
    for (i, name) in ["BT_RAM_CODE_MT7925_1_1_hdr.bin", "OTHER.bin"].iter().enumerate() {
        let e = 0x10 + i * 0x4C;
        c[e..e + name.len()].copy_from_slice(name.as_bytes());
        c[e + 0x40..e + 0x44].copy_from_slice(&le32(at));
        c[e + 0x44..e + 0x48].copy_from_slice(&le32(file.len() as u32));
    }
    c.extend(&file);
    let entries = mediatek::driver_container_entries(&c);
    assert_eq!(entries.len(), 2);
    assert_eq!((entries[0].0.as_str(), entries[0].1.as_slice()), ("BT_RAM_CODE_MT7925_1_1_hdr.bin", file.as_slice()));
    assert_eq!(full_check(mediatek::check_file, &entries[0].0, &entries[0].1), Ok(()));
    // An entry past the end is left out; another file has none
    let cut = &c[..c.len() - 1];
    assert!(mediatek::driver_container_entries(cut).is_empty());
    assert!(mediatek::driver_container_entries(WEB_PAGE).is_empty());
}

/// A Qualcomm TLV file: type, 24-bit length, then the body
fn tlv(kind: u8, body: usize) -> Vec<u8> {
    let mut f = vec![kind];
    f.extend_from_slice(&(body as u32).to_le_bytes()[..3]);
    f.extend((0..body).map(|i| i as u8));
    f
}

#[test]
fn qualcomm_files() {
    let rampatch = tlv(1, 64);
    let nvm = tlv(2, 32);
    assert_check(qualcomm::check_file, "AthrBT_0x00130201.dfu", &rampatch, 40, &[&nvm, &tlv(1, 20)]);
    assert_check(qualcomm::check_file, "rampatch_usb_00130201.bin", &rampatch, 40, &[]);
    assert_check(qualcomm::check_file, "ramps_0x00130201_0112.dfu", &nvm, 20, &[&rampatch]);
    assert_check(qualcomm::check_file, "nvm_usb_00130201.bin", &nvm, 20, &[]);
    assert!(qualcomm::check_file("readme.txt", &rampatch).is_err());
}

/// An AR30xx file: a 20-byte header (the rest's length at 8, the kind at
/// 16), then the rest
fn atheros_file(kind: u32, rest: usize) -> Vec<u8> {
    let mut f = vec![0u8; 20];
    f[8..12].copy_from_slice(&le32(rest as u32));
    f[16..20].copy_from_slice(&le32(kind));
    f.extend((0..rest).map(|i| i as u8));
    f
}

#[test]
fn atheros_files() {
    let patch = atheros_file(4, 64);
    let syscfg = atheros_file(2, 32);
    assert_check(atheros::check_named, "AthrBT_0x31010000.dfu", &patch, 50, &[&syscfg, &atheros_file(4, 4)]);
    assert_check(atheros::check_named, "ramps_0x31010000_40.dfu", &syscfg, 40, &[&patch]);
    // The same name as Qualcomm's rampatch, another format: each loader
    // checks its own
    assert!(qualcomm::check_file("AthrBT_0x31010000.dfu", &patch).is_err());
}

/// An Intel HEX record with its checksum
fn record(kind: u8, address: u16, data: &[u8]) -> String {
    let mut bytes = vec![data.len() as u8, (address >> 8) as u8, address as u8, kind];
    bytes.extend_from_slice(data);
    let sum = bytes.iter().fold(0u8, |s, b| s.wrapping_add(*b));
    bytes.push(sum.wrapping_neg());
    format!(":{}\r\n", bytes.iter().map(|b| format!("{b:02X}")).collect::<String>())
}

#[test]
fn broadcom_patches() {
    let hex = [record(4, 0, &[0x00, 0x21]), record(0, 0x1000, &[1, 2, 3, 4]), record(1, 0, &[])].concat().into_bytes();
    let name = "BCM20702A1_001.002.014.1443.1467.hex";
    let mut checksum = hex.clone();
    checksum[20] = if checksum[20] == b'0' { b'1' } else { b'0' };
    // Cut before the end record
    let cut = hex.len() - record(1, 0, &[]).len();
    assert_check(broadcom::check_file, name, &hex, cut, &[&checksum, b"\x00\x01binary"]);
    assert_eq!(broadcom::check_file("BCM20702A1.hex", &hex), Err("no build number in its name"));
}

#[test]
fn intel_files() {
    // An .sfi: the CSS header version at 8 (RSA), then a command buffer
    let mut sfi: Vec<u8> = (0..700).map(|i| (i % 251) as u8).collect();
    sfi[8..12].copy_from_slice(&le32(0x0001_0000));
    let mut unknown = sfi.clone();
    unknown[8..12].copy_from_slice(&le32(0x1234_5678));
    assert_check(intel::check_file, "ibt-0040-0041.sfi", &sfi, 10, &[&unknown]);
    // A .ddc: records of length, ID, value
    let ddc = [0x03, 0x01, 0x00, 0xAA, 0x04, 0x02, 0x00, 0xBB, 0xCC];
    assert_check(intel::check_file, "ibt-0040-0041.ddc", &ddc, 7, &[&[0x01, 0x00]]);
    // A .bseq: a command and its event
    let bseq = [0x01, 0x03, 0x0C, 0x00, 0x02, 0x0E, 0x04, 0x01, 0x03, 0x0C, 0x00];
    assert_check(intel::check_file, "ibt-hw-37.8.bseq", &bseq, 6, &[&[0x07, 0x00]]);
    // Intel's driver binary: one without images is no source
    assert!(intel::check_file("ibtusb.sys", b"MZ\x90\x00").is_err());
}

/// A BTNIC003 container with one section: opcode, length, 0, then the
/// 0x408-byte description (the payload length at 0x400) and the payload
fn btnic_file() -> Vec<u8> {
    let mut f = b"BTNIC003".to_vec();
    f.extend([0x01; 8]);
    f.extend(le32(0));
    f.extend(le32(1));
    let payload = 32;
    f.extend(le32(1));
    f.extend(le32((0x408 + payload) as u32));
    f.extend(le32(0));
    let mut desc = vec![0u8; 0x408];
    desc[0] = 0x14;
    desc[2] = 1;
    desc[0x400..0x404].copy_from_slice(&le32(payload as u32));
    f.extend(desc);
    f.extend([0x77; 32]);
    f
}

/// An RTBTCore patch without sections, ending in the project ID record and
/// the extension signature
fn core_file(project: u8) -> Vec<u8> {
    let mut f = b"RTBTCore".to_vec();
    f.extend([0x02; 8]);
    f.extend(le32(0));
    f.extend([project, 0x01, 0x00, 0x51, 0x04, 0xFD, 0x77]);
    f
}

#[test]
fn realtek_driver_files() {
    let btnic = btnic_file();
    assert_check(realtek_btnic::check_file, "rtl8852bd_mp_chip_new.dat", &btnic, btnic.len() - 1, &[&core_file(44)]);
    let core = core_file(44);
    assert_check(realtek_btnic::check_file, "rtl8922a_mp_chip_new.dat", &core, 20, &[&core_file(47), &btnic]);
    assert_eq!(full_check(realtek_btnic::check_file, "rtl8852bt_mp_chip_new.dat", &core_file(47)), Ok(()));
    assert!(realtek_btnic::check_file("rtl0000_mp_chip_new.dat", &core).is_err());
}

#[test]
fn realtek_btstack_files() {
    // BTstack's download: "Realtech" or "RTBTCore", the extension signature
    // at the end (bt_host::chips, as the Adapters screen checks them)
    let mut fw = b"Realtech".to_vec();
    fw.extend([0x11; 40]);
    fw.extend([20, 0x01, 0x00, 0x51, 0x04, 0xFD, 0x77]);
    assert!(bt_host::chips::firmware_content_valid(&fw));
    assert!(!bt_host::chips::firmware_content_valid(&fw[..fw.len() - 1]));
    assert!(!bt_host::chips::firmware_content_valid(WEB_PAGE));
    assert!(!bt_host::chips::firmware_content_valid(b""));
}
