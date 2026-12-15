//! A plain LE scan for Adapter > Share with Windows (experimental): every
//! advertiser heard, with its name and appearance, whether LE Audio runs or
//! not ([`crate::BtHost::le_survey`]).

use btstack_sys::events::AdvReport;

/// AD types read here
const AD_NAME_SHORT: u8 = 0x08;
const AD_NAME_COMPLETE: u8 = 0x09;
const AD_APPEARANCE: u8 = 0x19;
/// Advertisers kept at most: a busy place has hundreds
const MAX_FOUND: usize = 128;

/// An LE advertiser heard
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NearbyLe {
    pub addr: [u8; 6],
    /// A random address (else public)
    pub random: bool,
    pub name: String,
    /// dBm, of its last report
    pub rssi: i8,
    pub appearance: u16,
    pub connectable: bool,
}

#[derive(Debug, Default)]
pub(crate) struct Survey {
    pub found: Vec<NearbyLe>,
}

impl Survey {
    pub(crate) fn on_report(&mut self, r: &AdvReport<'_>) {
        // 0x02 / 0x03: an identity the controller resolved
        let random = r.addr_type & 0x01 != 0;
        let i = match self.found.iter().position(|e| e.addr == r.addr && e.random == random) {
            Some(i) => i,
            None if self.found.len() < MAX_FOUND => {
                self.found.push(NearbyLe { addr: r.addr, random, ..NearbyLe::default() });
                self.found.len() - 1
            }
            None => return,
        };
        let e = &mut self.found[i];
        e.rssi = r.rssi;
        // A scan response says nothing about connectability
        let (scan_rsp, connectable) = if r.extended {
            (r.event_type & 0x08 != 0, r.event_type & 0x01 != 0)
        } else {
            (r.event_type == 4, r.event_type == 0 || r.event_type == 1)
        };
        if !scan_rsp {
            e.connectable = connectable;
        }
        read_ad(e, r.data);
    }

    /// Strongest first
    pub(crate) fn take(&mut self) -> Vec<NearbyLe> {
        let mut found = std::mem::take(&mut self.found);
        found.sort_by_key(|e| std::cmp::Reverse(e.rssi));
        found
    }
}

fn read_ad(e: &mut NearbyLe, data: &[u8]) {
    let mut i = 0usize;
    while i < data.len() {
        let len = data[i] as usize;
        if len == 0 {
            i += 1;
            continue;
        }
        let Some(item) = data.get(i + 1..i + 1 + len) else { break };
        i += 1 + len;
        let (ty, v) = (item[0], &item[1..]);
        match ty {
            AD_NAME_COMPLETE => e.name = String::from_utf8_lossy(v).trim().to_owned(),
            AD_NAME_SHORT if e.name.is_empty() => e.name = String::from_utf8_lossy(v).trim().to_owned(),
            AD_APPEARANCE if v.len() >= 2 => e.appearance = u16::from_le_bytes([v[0], v[1]]),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(addr_type: u8, rssi: i8, event_type: u16, data: &[u8]) -> AdvReport<'_> {
        AdvReport { event_type, addr_type, addr: [1, 2, 3, 4, 5, 6], rssi, data, extended: false }
    }

    #[test]
    fn names_appearance_and_order() {
        let mut s = Survey::default();
        // ADV_IND: flags, appearance 0x03C4 (gamepad)
        s.on_report(&report(0, -70, 0, &[2, 0x01, 0x06, 3, 0x19, 0xC4, 0x03]));
        // Its scan response carries the name
        let name = [16, 0x09, b'X', b'b', b'o', b'x', b' ', b'W', b'i', b'r', b'e', b'l', b'e', b's', b's', b' ', b'C'];
        s.on_report(&report(0, -60, 4, &name));
        let other = AdvReport { addr: [9; 6], ..report(1, -40, 3, &[]) };
        s.on_report(&other);
        let found = s.take();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].addr, [9; 6]);
        assert!(found[0].random && !found[0].connectable);
        assert_eq!(found[1].name, "Xbox Wireless C");
        assert_eq!((found[1].appearance, found[1].rssi, found[1].connectable), (0x03C4, -60, true));
    }

    #[test]
    fn a_broken_ad_structure_ends_the_parse() {
        let mut e = NearbyLe::default();
        read_ad(&mut e, &[5, 0x09, b'a']);
        assert!(e.name.is_empty());
    }
}
