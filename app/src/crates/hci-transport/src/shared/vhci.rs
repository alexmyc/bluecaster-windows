//! The controller Windows sees (over USB/IP): it answers Windows'
//! initialization and settings itself, as a dual-mode Bluetooth 5.0
//! controller with one ACL buffer; what goes to the air the broker sends to
//! the adapter.
//!
//! Its answers are those of the Python worker it replaced (Bumble 0.0.236's
//! controller with winvhci's Windows shims, which Windows was seen to bring
//! up), byte for byte: the tests below hold them, recorded from it. Bumble
//! leaves some commands unanswered; so does this, and logs them.

use super::broker::{complete_with, u16_at};

/// HCI 5.0, revision 0, LMP 5.0, company 0xFFFF, subversion 0
const LOCAL_VERSION: [u8; 8] = [0x09, 0x00, 0x00, 0x09, 0xFF, 0xFF, 0x00, 0x00];
/// Supported commands (64 octets): Bumble's, with winvhci's additions
const SUPPORTED_COMMANDS: [u8; 64] = [
    0x20, 0x00, 0x80, 0x03, 0x00, 0xC0, 0x00, 0xA9, 0x2A, 0x0A, 0xF4, 0x00, 0x80, 0x02, 0xE8, 0x22, 0x00, 0x42, 0x01,
    0x00, 0x00, 0x00, 0x04, 0x00, 0x60, 0xF7, 0xFF, 0xFF, 0x7F, 0x00, 0x00, 0x00, 0x38, 0xF0, 0xF9, 0xFF, 0x01, 0x00,
    0x80, 0x04, 0x00, 0x20, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
/// LMP features, page 0: a commodity dual-mode adapter's (BthPort stops at
/// an LE-only controller)
const LMP_FEATURES: [u8; 8] = [0xBF, 0xFE, 0xCF, 0xFE, 0xDB, 0xFF, 0x7B, 0x87];
/// Highest LMP feature page
const MAX_PAGE: u8 = 3;
/// Page 1: Secure Simple Pairing (Host Support), LE Supported (Host)
const HOST_SSP: u8 = 0x01;
const HOST_LE: u8 = 0x02;
/// LE features
const LE_FEATURES: [u8; 8] = [0xFF, 0x79, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00];
/// LE supported states (Windows gives up LE at Bumble's own)
const LE_STATES: [u8; 8] = [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x03, 0x00];
/// ACL: 27 bytes, one buffer, BR/EDR and LE (the broker keeps one of the
/// adapter's for Windows)
const ACL_LENGTH: u16 = 27;
const ACL_BUFFERS: u16 = 1;
/// ISO (LE Read Buffer Size v2)
const ISO_LENGTH: u16 = 960;
const ISO_BUFFERS: u8 = 64;

/// Commands answered with success and nothing else
const SETTERS: &[u16] = &[
    0x0C01, 0x0C03, 0x0C16, 0x0C18, 0x0C1A, 0x0C1C, 0x0C1E, 0x0C20, 0x0C24, 0x0C26, 0x0C31, 0x0C33, 0x0C45, 0x0C47,
    0x0C52, 0x0C63, 0x0C7A, 0x2001, 0x2005, 0x2006, 0x2008, 0x2009, 0x200A, 0x200B, 0x200E, 0x2010, 0x2011, 0x2012,
    0x2027, 0x2029, 0x202D, 0x202E, 0x2031, 0x2035, 0x2039, 0x203C, 0x203D, 0x2041, 0x204E, 0x2074,
];
/// Commands Bumble knows the answer of but has no handler for: Unknown HCI
/// Command, no other parameters
const UNKNOWN: &[u16] = &[0x0402, 0x080F, 0x0C05, 0x0C0D, 0x0C12, 0x0C1B, 0x0C25, 0x0C38, 0x0C39, 0x0C46, 0x100B];

const OP_SCAN_ENABLE: u16 = 0x200C;
const OP_EXT_SCAN_ENABLE: u16 = 0x2042;

#[derive(Debug, Clone)]
pub(crate) struct VirtualController {
    /// Write Local Name, up to its first NUL
    local_name: Vec<u8>,
    /// LMP features page 1 (host bits)
    host_features: u8,
    sync_flow_control: bool,
    suggested_tx: (u16, u16),
    /// Windows scans: the selected peripherals' advertisements go to it
    pub scanning: bool,
    /// ...as extended reports (it enabled the extended scan)
    pub extended_scan: bool,
    /// The adapter's public address (Read BD_ADDR), once known
    pub bd_addr: Option<[u8; 6]>,
    rand: u64,
}

impl Default for VirtualController {
    fn default() -> Self {
        let seed =
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0x5EED, |d| d.as_nanos() as u64);
        Self {
            local_name: b"Bumble".to_vec(),
            host_features: 0,
            sync_flow_control: false,
            suggested_tx: (27, 328),
            scanning: false,
            extended_scan: false,
            bd_addr: None,
            rand: seed | 1,
        }
    }
}

impl VirtualController {
    /// Windows' command (H4, the broker left it): the events that answer
    /// it, none for the ones Bumble leaves unanswered
    pub(crate) fn command(&mut self, packet: &[u8]) -> Option<Vec<u8>> {
        if packet.len() < 4 {
            return None;
        }
        let op = u16_at(packet, 1);
        let p = &packet[4..];
        let ret: Vec<u8> = match op {
            _ if SETTERS.contains(&op) => vec![0],
            OP_SCAN_ENABLE | OP_EXT_SCAN_ENABLE => {
                self.scanning = p.first().is_some_and(|&e| e != 0);
                self.extended_scan = op == OP_EXT_SCAN_ENABLE;
                vec![0]
            }
            _ if UNKNOWN.contains(&op) => vec![0x01],
            // Write Local Name
            0x0C13 => {
                let end = p.iter().position(|&b| b == 0).unwrap_or(p.len());
                self.local_name = p[..end].to_vec();
                vec![0]
            }
            // Read Local Name: 248 octets
            0x0C14 => {
                let mut r = vec![0u8; 249];
                let n = self.local_name.len().min(248);
                r[1..1 + n].copy_from_slice(&self.local_name[..n]);
                r
            }
            // Read Class of Device
            0x0C23 => vec![0, 0, 0, 0],
            // Synchronous Flow Control Enable
            0x0C2E => vec![0, u8::from(self.sync_flow_control)],
            0x0C2F => {
                self.sync_flow_control = p.first().is_some_and(|&e| e != 0);
                vec![0]
            }
            // Simple Pairing Mode
            0x0C55 => vec![0, u8::from(self.host_features & HOST_SSP != 0)],
            0x0C56 => {
                self.host_bit(HOST_SSP, p.first().is_some_and(|&e| e != 0));
                vec![0]
            }
            // Read Inquiry Response Transmit Power Level
            0x0C58 => vec![0, 0],
            // LE Host Support
            0x0C6C => vec![0, u8::from(self.host_features & HOST_LE != 0), 0],
            0x0C6D => {
                self.host_bit(HOST_LE, p.first().is_some_and(|&e| e != 0));
                vec![0]
            }
            // Authenticated Payload Timeout: read 30 s, write
            0x0C7B => [&[0], handle(p).as_slice(), &[0xB8, 0x0B]].concat(),
            0x0C7C => [&[0][..], handle(p).as_slice()].concat(),
            0x1001 => [&[0][..], &LOCAL_VERSION].concat(),
            0x1002 => [&[0][..], &SUPPORTED_COMMANDS].concat(),
            0x1003 => [&[0][..], &LMP_FEATURES].concat(),
            0x1004 => {
                let page = p.first().copied().unwrap_or(0);
                let mut features = [0u8; 8];
                if page == 0 {
                    features = LMP_FEATURES;
                } else if page == 1 {
                    features[0] = self.host_features;
                }
                // Bumble: pages past the last answer zeros, beyond that
                // Invalid Command Parameters
                let status = if u16::from(page) * 8 > u16::from(MAX_PAGE + 1) * 8 { 0x12 } else { 0 };
                [&[status, page, MAX_PAGE][..], &features].concat()
            }
            0x1005 => {
                let mut r = vec![0];
                r.extend_from_slice(&ACL_LENGTH.to_le_bytes());
                r.push(0);
                r.extend_from_slice(&ACL_BUFFERS.to_le_bytes());
                r.extend_from_slice(&0u16.to_le_bytes());
                r
            }
            // Read BD_ADDR: the adapter's (Bumble's own until known)
            0x1009 => [&[0][..], &self.bd_addr.unwrap_or([0x01, 0x00, 0x00, 0x03, 0xBC, 0x02])].concat(),
            // LE Read Buffer Size (v1, v2)
            0x2002 => [&[0][..], &ACL_LENGTH.to_le_bytes(), &[ACL_BUFFERS as u8]].concat(),
            0x2060 => {
                [&[0][..], &ACL_LENGTH.to_le_bytes(), &[ACL_BUFFERS as u8], &ISO_LENGTH.to_le_bytes(), &[ISO_BUFFERS]]
                    .concat()
            }
            0x2003 => [&[0][..], &LE_FEATURES].concat(),
            // LE Read Advertising Physical Channel Tx Power
            0x2007 => vec![0, 0],
            // LE Read Filter Accept List Size, Resolving List Size
            0x200F | 0x202A => vec![0, 8],
            // LE Read Channel Map: all 37 data channels
            0x2015 => [&[0], handle(p).as_slice(), &[0xFF, 0xFF, 0xFF, 0xFF, 0x1F]].concat(),
            // LE Rand
            0x2018 => [&[0][..], &self.next_rand().to_le_bytes()].concat(),
            0x201C => [&[0][..], &LE_STATES].concat(),
            // LE Suggested Default Data Length
            0x2023 => [&[0][..], &self.suggested_tx.0.to_le_bytes(), &self.suggested_tx.1.to_le_bytes()].concat(),
            0x2024 => {
                if p.len() >= 4 {
                    self.suggested_tx = (u16_at(p, 0), u16_at(p, 2));
                }
                vec![0]
            }
            // LE Read Maximum Data Length: 27 / 10000 µs both ways
            0x202F => vec![0, 0x1B, 0x00, 0x10, 0x27, 0x1B, 0x00, 0x10, 0x27],
            // LE Read PHY: 1M both ways
            0x2030 => [&[0], handle(p).as_slice(), &[1, 1]].concat(),
            // LE Set Extended Advertising Parameters: selected Tx power 0
            0x2036 => vec![0, 0],
            // LE Read Maximum Advertising Data Length: 1650
            0x203A => vec![0, 0x72, 0x06],
            // LE Read Number of Supported Advertising Sets
            0x203B => vec![0, 0xF0],
            // LE Read Transmit Power
            0x204B => vec![0, 0, 0],
            _ => {
                tracing::debug!(target: "shared_radio", "Windows command {op:04x} left unanswered");
                return None;
            }
        };
        Some(complete_with(op, &ret))
    }

    fn host_bit(&mut self, bit: u8, on: bool) {
        if on {
            self.host_features |= bit;
        } else {
            self.host_features &= !bit;
        }
    }

    /// xorshift64*: LE Rand needs no more (Windows takes its keys from its
    /// own generator)
    fn next_rand(&mut self) -> u64 {
        let mut x = self.rand;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rand = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

fn handle(p: &[u8]) -> [u8; 2] {
    [p.first().copied().unwrap_or(0), p.get(1).copied().unwrap_or(0)]
}

/// Legacy event types as extended ones
const LEGACY_TO_EXT: [u16; 5] = [0x13, 0x15, 0x12, 0x10, 0x1B];

/// A selected peripheral's advertising report (BTstack's discovery format:
/// 0xDA legacy, 0xDB extended) as Windows' scan reports it: an LE Meta
/// Extended Advertising Report when it scans extended, else a legacy one
/// (extended-only advertising is dropped then)
pub(crate) fn advertising_report(event: &[u8], extended: bool) -> Option<Vec<u8>> {
    if event.len() < 2 || event[1] as usize != event.len() - 2 {
        return None;
    }
    let (ext_type, address, ext_body, rssi, data, kind): (u16, &[u8], Vec<u8>, u8, &[u8], u8);
    if event[0] == 0xDA && event.len() >= 12 && event.len() == 12 + event[11] as usize {
        let legacy = event[2];
        data = &event[12..];
        if legacy as usize >= LEGACY_TO_EXT.len() || data.len() > 31 {
            return None;
        }
        kind = legacy;
        address = &event[3..10];
        rssi = event[10];
        ext_type = LEGACY_TO_EXT[legacy as usize];
        let mut b = vec![1, 0, 0xFF, 0x7F, rssi];
        b.extend_from_slice(&[0; 9]);
        ext_body = b;
    } else if event[0] == 0xDB && event.len() >= 26 && event.len() == 26 + event[25] as usize {
        ext_type = u16_at(event, 2);
        address = &event[4..11];
        ext_body = event[11..25].to_vec();
        rssi = event[15];
        data = &event[26..];
        if !extended && (ext_type & 0x10 == 0 || data.len() > 31) {
            return None;
        }
        kind = if ext_type & 8 != 0 {
            4
        } else if ext_type & 4 != 0 {
            1
        } else if ext_type & 1 != 0 {
            0
        } else if ext_type & 2 != 0 {
            2
        } else {
            3
        };
    } else {
        return None;
    }
    let mut body = Vec::with_capacity(32 + data.len());
    if extended {
        body.extend_from_slice(&[13, 1]);
        body.extend_from_slice(&ext_type.to_le_bytes());
        body.extend_from_slice(address);
        body.extend_from_slice(&ext_body);
        body.push(data.len() as u8);
        body.extend_from_slice(data);
    } else {
        body.extend_from_slice(&[2, 1, kind]);
        body.extend_from_slice(address);
        body.push(data.len() as u8);
        body.extend_from_slice(data);
        body.push(rssi);
    }
    if body.len() > 255 {
        return None;
    }
    let mut e = vec![4, 0x3E, body.len() as u8];
    e.extend_from_slice(&body);
    Some(e)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.split_whitespace().collect();
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    fn cmd(op: u16, params: &str) -> Vec<u8> {
        let p = hex(params);
        let mut c = vec![1, op as u8, (op >> 8) as u8, p.len() as u8];
        c.extend_from_slice(&p);
        c
    }

    /// (opcode, parameters, return parameters) as Bumble's controller
    /// answered them (recorded from Bumble 0.0.236 + winvhci, in this
    /// order: some of them change what later ones answer)
    const RECORDED: &[(u16, &str, &str)] = &[
        (0x0C03, "", "00"),
        (0x1001, "", "0009000009ffff0000"),
        (
            0x1002,
            "",
            "002000800300c000a92a0af4008002e822004201000000040060f7ffff7f00000038f0f9ff01008004002000000000000000000000000000000000000000000000",
        ),
        (0x1003, "", "00bffecffedbff7b87"),
        (0x1004, "00", "000003bffecffedbff7b87"),
        (0x1004, "01", "0001030000000000000000"),
        (0x1004, "02", "0002030000000000000000"),
        (0x1004, "03", "0003030000000000000000"),
        (0x1004, "04", "0004030000000000000000"),
        (0x1004, "05", "1205030000000000000000"),
        (0x1005, "", "001b000001000000"),
        (0x1009, "", "0001000003bc02"),
        (0x100B, "", "01"),
        (0x0C01, "ffffffffffffbf3d", "00"),
        (0x0C63, "0000000000000000", "00"),
        (0x0C05, "00", "01"),
        (0x0C0D, "00000000000001", "01"),
        (0x0C12, "00000000000001", "01"),
        (0x0C14, "", "0042756d626c65"),
        (0x0C16, "a01f", "00"),
        (0x0C18, "0020", "00"),
        (0x0C1A, "03", "00"),
        (0x0C1B, "", "01"),
        (0x0C1C, "00080012", "00"),
        (0x0C1E, "00100012", "00"),
        (0x0C20, "00", "00"),
        (0x0C23, "", "00000000"),
        (0x0C24, "0c0104", "00"),
        (0x0C25, "", "01"),
        (0x0C26, "6000", "00"),
        (0x0C2E, "", "0000"),
        (0x0C2F, "01", "00"),
        (0x0C2E, "", "0001"),
        (0x0C31, "00", "00"),
        (0x0C33, "fd034008000200", "00"),
        (0x0C38, "", "01"),
        (0x0C39, "", "01"),
        (0x0C45, "02", "00"),
        (0x0C46, "", "01"),
        (0x0C47, "01", "00"),
        (0x0C55, "", "0000"),
        (0x0C56, "01", "00"),
        (0x0C55, "", "0001"),
        (0x1004, "01", "0001030100000000000000"),
        (0x0C58, "", "0000"),
        (0x0C6C, "", "000000"),
        (0x0C6D, "0100", "00"),
        (0x0C6C, "", "000100"),
        (0x1004, "01", "0001030300000000000000"),
        (0x0C56, "00", "00"),
        (0x1004, "01", "0001030200000000000000"),
        (0x0C7A, "01", "00"),
        (0x0C7B, "4000", "004000b80b"),
        (0x0C7C, "4000b80b", "004000"),
        (0x080F, "0f00", "01"),
        (0x2001, "ff1f0a0000000000", "00"),
        (0x2002, "", "001b0001"),
        (0x2060, "", "001b0001c00340"),
        (0x2003, "", "00ff79010000000000"),
        (0x2005, "c1c2c3c4c5c6", "00"),
        (0x2006, "a000a000000000000000000000 0700", "00"),
        (0x2007, "", "0000"),
        (0x200A, "00", "00"),
        (0x200B, "01600030000000", "00"),
        (0x200C, "0100", "00"),
        (0x200C, "0000", "00"),
        (0x200E, "", "00"),
        (0x200F, "", "0008"),
        (0x2010, "", "00"),
        (0x2011, "00abcdef012345", "00"),
        (0x2012, "00abcdef012345", "00"),
        (0x2015, "4000", "004000ffffffff1f"),
        (0x201C, "", "00ffffffffffff0300"),
        (0x2023, "", "001b004801"),
        (0x2024, "fb004808", "00"),
        (0x2023, "", "00fb004808"),
        (0x2029, "", "00"),
        (0x202A, "", "0008"),
        (0x202D, "01", "00"),
        (0x202E, "8403", "00"),
        (0x202F, "", "001b0010271b001027"),
        (0x2030, "4000", "0040000101"),
        (0x2031, "000303", "00"),
        (0x2035, "00c1c2c3c4c5c6", "00"),
        (0x2036, "001300a00000a00000070000000000000000007f0100010000", "0000"),
        (0x2039, "0000", "00"),
        (0x203A, "", "007206"),
        (0x203B, "", "00f0"),
        (0x203C, "00", "00"),
        (0x203D, "", "00"),
        (0x2041, "0000010160003000", "00"),
        (0x2042, "010000000000", "00"),
        (0x2042, "000000000000", "00"),
        (0x204B, "", "000000"),
        (0x204E, "0000000000000001", "00"),
        (0x2074, "2001", "00"),
        (0x0402, "", "01"),
        (0x0C13, "426c756543617374657220746573740000", "00"),
        (0x0C14, "", "00426c75654361737465722074657374"),
    ];

    /// Left unanswered by Bumble's controller
    const UNANSWERED: &[(u16, &str)] = &[
        (0x0C17, ""),
        (0x0C19, ""),
        (0x0C1D, ""),
        (0x0C2D, "000000"),
        (0x0C44, ""),
        (0x0C51, ""),
        (0x0C79, ""),
        (0x080E, ""),
        (0x2014, "ffffffff1f"),
        (0x2017, ""),
        (0x201D, "00"),
        (0x201F, ""),
        (0x2025, ""),
        (0x2026, ""),
        (0x2028, ""),
        (0x202B, ""),
        (0x202C, ""),
        (0x204A, ""),
        (0xFC01, ""),
        (0x0401, "338b9e0800"),
    ];

    #[test]
    fn answers_as_recorded() {
        let mut c = VirtualController::default();
        for &(op, params, ret) in RECORDED {
            let mut want = hex(ret);
            // Read Local Name pads to 248 octets
            if op == 0x0C14 {
                want.resize(249, 0);
            }
            assert_eq!(c.command(&cmd(op, params)), Some(complete_with(op, &want)), "{op:04x} {params}");
        }
    }

    #[test]
    fn leaves_what_bumble_left() {
        let mut c = VirtualController::default();
        for &(op, params) in UNANSWERED {
            assert_eq!(c.command(&cmd(op, params)), None, "{op:04x}");
        }
    }

    #[test]
    fn scan_state_and_address() {
        let mut c = VirtualController::default();
        c.command(&cmd(0x2042, "010000000000"));
        assert!(c.scanning && c.extended_scan);
        c.command(&cmd(0x200C, "0000"));
        assert!(!c.scanning && !c.extended_scan);
        c.bd_addr = Some([1, 2, 3, 4, 5, 6]);
        assert_eq!(c.command(&cmd(0x1009, "")), Some(complete_with(0x1009, &[0, 1, 2, 3, 4, 5, 6])));
        let a = c.command(&cmd(0x2018, "")).unwrap();
        let b = c.command(&cmd(0x2018, "")).unwrap();
        assert_eq!(a.len(), 15);
        assert_ne!(a, b);
    }

    #[test]
    fn legacy_report() {
        let r = hex("da 0d 00 01 01 02 03 04 05 06 c6 03 02 01 06");
        assert_eq!(advertising_report(&r, false), Some(hex("04 3e 0f 02 01 00 01 01 02 03 04 05 06 03 02 01 06 c6")));
        assert_eq!(&advertising_report(&r, true).unwrap()[3..7], &hex("0d 01 13 00")[..]);
        assert_eq!(advertising_report(&r[..r.len() - 1], false), None);
    }

    #[test]
    fn extended_report() {
        let row = hex("13 00 00 06 05 04 03 02 01 01 00 ff 7f c6 00 00 00 00 00 00 00 00 00 03 02 01 06");
        let mut event = vec![4, 0x3E, (2 + row.len()) as u8, 13, 1];
        event.extend_from_slice(&row);
        let mut db = vec![0xDB, row.len() as u8];
        db.extend_from_slice(&row);
        assert_eq!(advertising_report(&db, true), Some(event));
    }
}
