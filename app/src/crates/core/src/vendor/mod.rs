//! What single vendors' devices need beyond the standard profiles, one module
//! per vendor: `channel` is the RFCOMM control channel some of them share.
//!
//! [`VENDORS`] lists them for the rest of the app: how their earbuds are
//! told apart (by the maker's id in their Device ID record, never by their
//! name: the user may choose that), and the options developer mode offers
//! for each. Developer
//! mode's overrides ([`set_overrides`]) are kept by vendor id, so a vendor
//! added here needs nothing more in the settings or the UI than the labels
//! of its options (issue #237).
//!
//! A maker whose app hides a codec behind a setting adds a [`CodecSwitch`]:
//! its module and its entry here are all it needs, the stream asks for the
//! codec through it ([`crate::stream`]). [`APP_HINTS`] lists the makers whose
//! app may hide a codec, for the hint shown when one falls back.

pub mod apple;
mod channel;
pub mod earfun;
pub mod huawei;
pub mod nothing;
pub mod oppo;
pub mod sony;
pub mod soundcore;
pub mod vivo;

use std::collections::BTreeMap;
use std::sync::RwLock;

use bt_host::{BtHost, DeviceId, ID_SOURCE_BLUETOOTH, ID_SOURCE_USB};
use codec::CodecKind;
use serde::{Deserialize, Serialize};

/// What a maker's codec switch did ([`CodecSwitch::ask`])
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// Nothing written: no control channel, no answer, no such setting, or
    /// the headphones did not take it
    Nothing,
    /// The setting was as wanted already
    AlreadySet,
    /// Written; the value it had, for [`CodecSwitch::set_back`]. A new
    /// connection is due (the headphones may restart for it).
    Written(u32),
}

/// A setting in the headphones that makes them offer codecs, as the maker's
/// app sets it
pub struct CodecSwitch {
    /// The codecs it makes them offer
    pub codecs: &'static [CodecKind],
    /// Reads the setting and, unless it is as wanted already, writes it
    pub ask: fn(&BtHost, [u8; 6], CodecKind) -> Asked,
    /// Writes back the value [`Asked::Written`] gave. True when written: a
    /// new connection is due.
    pub set_back: fn(&BtHost, [u8; 6], u32) -> bool,
}

/// A vendor whose earbuds BlueCaster speaks to over their own protocol
pub struct Vendor {
    /// Key of its overrides (settings, IPC)
    pub id: &'static str,
    /// Shown, and in the log
    pub name: &'static str,
    /// Its makers' ids in a Device ID record: (source, vendor id)
    pub ids: &'static [(u16, u16)],
    /// Service classes only its earbuds list (128-bit, lowercase): they
    /// tell them apart when there is no Device ID record. One ending in `*`
    /// is a prefix: the rest differs per model.
    pub services: &'static [&'static str],
    /// Its own service counts also when a Device ID record names another
    /// maker: earbuds whose record gives their chip's maker (vivo TWS 5 Pro:
    /// Bestechnic, issue #814; Sony, Nothing and Soundcore earbuds may do the
    /// same). See [`Vendor::claim`].
    pub service_over_device_id: bool,
    /// Developer mode's switches of its own (ids; the UI labels them)
    pub options: &'static [&'static str],
    /// Its setting that makes the headphones offer a codec, asked for by
    /// any stream that wants one of its codecs
    pub switch: Option<CodecSwitch>,
    /// Its protocol was not tried with real headphones: used only while
    /// developer mode is on
    pub untested: bool,
}

pub const OPPO: &str = "oppo";
pub const APPLE: &str = "apple";
pub const HUAWEI: &str = "huawei";
pub const VIVO: &str = "vivo";
pub const SONY: &str = "sony";
pub const NOTHING: &str = "nothing";
pub const SOUNDCORE: &str = "soundcore";
pub const EARFUN: &str = "earfun";
/// OPPO: asked for Hi-Res on every connection, the record notwithstanding
pub const OPPO_EVERY_CONNECTION: &str = "every_connection";
/// vivo: LE Audio looked for on every connection, the record notwithstanding
pub const VIVO_EVERY_CONNECTION: &str = "every_connection";

pub const VENDORS: &[Vendor] = &[
    // Apple
    Vendor {
        id: APPLE,
        name: "AirPods",
        ids: &[(ID_SOURCE_BLUETOOTH, 0x004C), (ID_SOURCE_USB, 0x05AC)],
        services: &[],
        service_over_device_id: false,
        options: &[],
        switch: None,
        untested: false,
    },
    // Huawei, and Honor (the same protocol)
    Vendor {
        id: HUAWEI,
        name: "Huawei",
        ids: &[(ID_SOURCE_BLUETOOTH, 0x027D), (ID_SOURCE_BLUETOOTH, 0x09C6), (ID_SOURCE_USB, 0x12D1)],
        services: &[],
        service_over_device_id: false,
        options: &[],
        switch: None,
        untested: false,
    },
    Vendor {
        id: OPPO,
        name: "OPPO",
        ids: &[(ID_SOURCE_BLUETOOTH, 0x079A), (ID_SOURCE_USB, 0x22D9)],
        // HeyMelody's own service, named after OPPO's company id: OnePlus
        // Buds 4 list it and no Device ID record (issue #663)
        services: &[oppo::OWN_SERVICE],
        service_over_device_id: false,
        options: &[OPPO_EVERY_CONNECTION],
        switch: None,
        untested: false,
    },
    // vivo, and iQOO (the same protocol)
    Vendor {
        id: VIVO,
        name: "vivo",
        ids: &[(ID_SOURCE_BLUETOOTH, 0x0837)],
        // The service of vivo's protocol, named after vivo's company id;
        // the TWS 5 Pro's Device ID names Bestechnic (issue #814)
        services: &[vivo::OWN_SERVICE],
        service_over_device_id: true,
        options: &[VIVO_EVERY_CONNECTION],
        switch: None,
        untested: false,
    },
    // Sony: LDAC with the connection mode that favours sound quality. Their
    // Device ID record may name the chip's maker instead; their control
    // services are their own.
    Vendor {
        id: SONY,
        name: "Sony",
        ids: &[(ID_SOURCE_BLUETOOTH, 0x012D), (ID_SOURCE_USB, 0x054C)],
        services: &[sony::SERVICE_V2, sony::SERVICE_V1],
        service_over_device_id: true,
        options: &[],
        switch: Some(sony::SWITCH),
        untested: true,
    },
    // Nothing, and CMF: LDAC or LHDC V5 with the app's hi-res codec setting
    Vendor {
        id: NOTHING,
        name: "Nothing",
        ids: &[(ID_SOURCE_BLUETOOTH, 0x0CCB)],
        services: &[nothing::SERVICE],
        service_over_device_id: true,
        options: &[],
        switch: Some(nothing::SWITCH),
        untested: true,
    },
    // Anker's Soundcore: LDAC turned on as in their app. The service's last
    // digits differ per model.
    Vendor {
        id: SOUNDCORE,
        name: "Soundcore",
        ids: &[(ID_SOURCE_BLUETOOTH, 0x0CC2)],
        services: &[soundcore::SERVICES],
        service_over_device_id: true,
        options: &[],
        switch: Some(soundcore::SWITCH),
        untested: true,
    },
    // EarFun: LDAC or the aptX family, as their codec setting chooses. Their
    // Device ID record may name the chip's maker instead; their control
    // service is the common serial port one.
    Vendor {
        id: EARFUN,
        name: "EarFun",
        ids: &[(ID_SOURCE_BLUETOOTH, 0x0D72)],
        services: &[],
        service_over_device_id: false,
        options: &[],
        switch: Some(earfun::SWITCH),
        untested: true,
    },
];

/// A maker whose app may hide codecs behind a setting, or turn them off
/// while the headphones are connected to two devices: the hint when one of
/// them falls back ([`app_hint`]). By the maker's id in the Device ID
/// record only; headphones that give their chip's maker get no hint.
pub struct AppHint {
    /// (source, vendor id) as in [`Vendor::ids`]
    pub ids: &'static [(u16, u16)],
    /// The maker's name, as the hint says "the ... app"
    pub app: &'static str,
    pub codecs: &'static [CodecKind],
}

/// Huawei and OPPO are left out: BlueCaster sets their modes itself
pub const APP_HINTS: &[AppHint] = &[
    AppHint { ids: &[(ID_SOURCE_BLUETOOTH, 0x012D), (ID_SOURCE_USB, 0x054C)], app: "Sony", codecs: &[CodecKind::Ldac] },
    // Anker
    AppHint { ids: &[(ID_SOURCE_BLUETOOTH, 0x0CC2)], app: "Soundcore", codecs: &[CodecKind::Ldac] },
    AppHint { ids: &[(ID_SOURCE_BLUETOOTH, 0x0CCB)], app: "Nothing", codecs: &[CodecKind::Ldac, CodecKind::LhdcV5] },
    AppHint {
        ids: &[(ID_SOURCE_BLUETOOTH, 0x0D72)],
        app: "EarFun",
        codecs: &[CodecKind::Ldac, CodecKind::Aptx, CodecKind::AptxHd, CodecKind::AptxLl, CodecKind::AptxAdaptive],
    },
    AppHint { ids: &[(ID_SOURCE_BLUETOOTH, 0x038F)], app: "Xiaomi", codecs: &[CodecKind::Ldac, CodecKind::LhdcV5] },
];

/// The maker whose app may hide `codec` on headphones of this Device ID
pub fn app_hint(d: DeviceId, codec: CodecKind) -> Option<&'static str> {
    APP_HINTS.iter().find(|h| h.ids.contains(&(d.source, d.vendor)) && h.codecs.contains(&codec)).map(|h| h.app)
}

pub fn vendor(id: &str) -> Option<&'static Vendor> {
    VENDORS.iter().find(|v| v.id == id)
}

impl Vendor {
    /// Whether a Device ID is one of this vendor's
    pub fn made(&self, d: DeviceId) -> bool {
        self.ids.contains(&(d.source, d.vendor))
    }

    /// Whether SDP records list a service only this vendor's earbuds have
    pub fn lists_own_service(&self, records: &[bt_host::SdpRecord]) -> bool {
        records.iter().flat_map(|r| &r.classes).any(|c| self.services.iter().any(|s| service_matches(s, c)))
    }
}

/// Whether a service class is the one of a [`Vendor::services`] entry
fn service_matches(service: &str, class: &str) -> bool {
    match service.strip_suffix('*') {
        Some(prefix) => class.get(..prefix.len()).is_some_and(|c| c.eq_ignore_ascii_case(prefix)),
        None => class.eq_ignore_ascii_case(service),
    }
}

/// The vendor whose id a Device ID record gives
pub fn of(d: DeviceId) -> Option<&'static Vendor> {
    VENDORS.iter().find(|v| v.made(d))
}

/// What makes a device a vendor's, or not ([`Vendor::claim`])
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Claim {
    /// Its Device ID is one of the vendor's
    DeviceId,
    /// It lists the vendor's own service and gives no Device ID
    ServiceWithoutDeviceId,
    /// It lists the vendor's own service, and its Device ID names another
    /// maker (often the chip's): only for vendors with
    /// [`Vendor::service_over_device_id`]
    ServiceOverDeviceId,
    /// Neither: another maker's Device ID, or no Device ID and no service of
    /// the vendor's
    Neither,
}

impl Claim {
    /// Whether the device is the vendor's
    pub fn theirs(self) -> bool {
        self != Claim::Neither
    }
}

impl Vendor {
    /// Whether a device with this Device ID (if any), listing the vendor's
    /// own service or not, is the vendor's while its mode is Auto: its
    /// Device ID is one of the vendor's; or it gives no Device ID and lists
    /// the vendor's own service; or, for a vendor with
    /// [`Vendor::service_over_device_id`], it lists that service whatever
    /// maker its Device ID names
    pub fn claim(&self, d: Option<DeviceId>, lists_own_service: bool) -> Claim {
        match d {
            Some(d) if self.made(d) => Claim::DeviceId,
            None if lists_own_service => Claim::ServiceWithoutDeviceId,
            Some(_) if lists_own_service && self.service_over_device_id => Claim::ServiceOverDeviceId,
            _ => Claim::Neither,
        }
    }
}

/// When a vendor's protocol is used
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    /// For the earbuds whose Device ID or own service tells them
    /// ([`Vendor::claim`])
    #[default]
    Auto,
    /// For any earbuds, whatever their Device ID
    Always,
    Never,
}

/// Developer mode's override of one vendor
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Override {
    pub mode: Mode,
    /// Its options turned on ([`Vendor::options`])
    pub options: Vec<String>,
}

impl Override {
    pub fn is_default(&self) -> bool {
        self.mode == Mode::Auto && self.options.is_empty()
    }
}

/// By vendor id; absent: the default
pub type Overrides = BTreeMap<String, Override>;

static OVERRIDES: RwLock<Overrides> = RwLock::new(BTreeMap::new());

/// Sets the overrides in force (none while developer mode is off); logs
/// when they change
pub fn set_overrides(mut o: Overrides) {
    o.retain(|id, v| vendor(id).is_some() && !v.is_default());
    let mut cur = OVERRIDES.write().unwrap_or_else(|e| e.into_inner());
    if *cur != o {
        if o.is_empty() {
            tracing::info!("vendor overrides: off");
        } else {
            tracing::warn!("vendor overrides: {o:?}");
        }
        *cur = o;
    }
}

/// When the vendor's protocol is used now
pub fn mode(id: &str) -> Mode {
    OVERRIDES.read().unwrap_or_else(|e| e.into_inner()).get(id).map_or(Mode::Auto, |o| o.mode)
}

/// Whether one of the vendor's options is on now
pub fn option(id: &str, option: &str) -> bool {
    OVERRIDES.read().unwrap_or_else(|e| e.into_inner()).get(id).is_some_and(|o| o.options.iter().any(|x| x == option))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overrides_by_vendor_id() {
        let mut o = Overrides::new();
        o.insert(OPPO.into(), Override { mode: Mode::Always, options: vec![OPPO_EVERY_CONNECTION.into()] });
        o.insert(HUAWEI.into(), Override::default());
        o.insert("acme".into(), Override { mode: Mode::Never, options: Vec::new() });
        set_overrides(o);
        assert_eq!(mode(OPPO), Mode::Always);
        assert!(option(OPPO, OPPO_EVERY_CONNECTION));
        assert_eq!(mode(HUAWEI), Mode::Auto);
        // Unknown vendors and defaults are not kept
        assert_eq!(OVERRIDES.read().unwrap().len(), 1);
        set_overrides(Overrides::new());
        assert_eq!(mode(OPPO), Mode::Auto);
        assert!(!option(OPPO, OPPO_EVERY_CONNECTION));
    }

    #[test]
    fn earbuds_without_a_device_id_by_their_own_service() {
        let record = |class: &str| bt_host::SdpRecord { classes: vec![class.into()], ..Default::default() };
        let oppo = vendor(OPPO).unwrap();
        // As OnePlus Buds 4 list it (issue #663)
        assert!(oppo.lists_own_service(&[record("0000110b-0000-1000-8000-00805f9b34fb"), record(oppo::OWN_SERVICE)]));
        // The shared GAIA-style service tells no vendor
        assert!(!oppo.lists_own_service(&[record("00001107-d102-11e1-9b23-00025b00a5a5")]));
        assert!(!vendor(HUAWEI).unwrap().lists_own_service(&[record(oppo::OWN_SERVICE)]));
        // vivo's own service, in the case its SDP gives it (issue #814)
        let vivo = vendor(VIVO).unwrap();
        assert!(vivo.lists_own_service(&[record("00000837-D102-11E1-9B23-00025B00A5A5")]));
        assert!(!vivo.lists_own_service(&[record(oppo::OWN_SERVICE)]));
        // Only vivo's service counts over another maker's Device ID among
        // the tested vendors: the TWS 5 Pro's names Bestechnic (issue #814).
        // Sony's, Nothing's and Soundcore's too (developer mode only)
        let over: Vec<&str> = VENDORS.iter().filter(|v| v.service_over_device_id).map(|v| v.id).collect();
        assert_eq!(over, [VIVO, SONY, NOTHING, SOUNDCORE]);
        // Either of Sony's two control services
        let sony = vendor(SONY).unwrap();
        assert!(sony.lists_own_service(&[record("956C7B26-D49A-4BA8-B03F-B17D393CB6E2")]));
        assert!(sony.lists_own_service(&[record(sony::SERVICE_V1)]));
        assert!(!sony.lists_own_service(&[record(oppo::OWN_SERVICE)]));
        let nothing = vendor(NOTHING).unwrap();
        assert!(nothing.lists_own_service(&[record("AEAC4A03-DFF5-498F-843A-34487CF133EB")]));
        assert!(!nothing.lists_own_service(&[record(sony::SERVICE_V2)]));
        // EarFun's serial port service is not theirs alone
        assert!(!vendor(EARFUN).unwrap().lists_own_service(&[record("00001101-0000-1000-8000-00805f9b34fb")]));
    }

    #[test]
    fn a_service_by_its_prefix() {
        let record = |class: &str| bt_host::SdpRecord { classes: vec![class.into()], ..Default::default() };
        let soundcore = vendor(SOUNDCORE).unwrap();
        // Any model's digits, in either case
        assert!(soundcore.lists_own_service(&[record("0cf12d31-fac3-4553-bd80-d6832e7b3947")]));
        assert!(soundcore.lists_own_service(&[record("0CF12D31-FAC3-4553-BD80-D6832E7D1402")]));
        // Another digit before the model's, or another service
        assert!(!soundcore.lists_own_service(&[record("0cf12d31-fac3-4553-bd80-d6832e6b3947")]));
        assert!(!soundcore.lists_own_service(&[record("00001101-0000-1000-8000-00805f9b34fb")]));
        assert!(!soundcore.lists_own_service(&[record("0cf12d31")]));
        assert!(!vendor(SONY).unwrap().lists_own_service(&[record("0cf12d31-fac3-4553-bd80-d6832e7b3947")]));
        // Without the star, a whole UUID only
        assert!(!service_matches("0cf12d31-fac3-4553-bd80-d6832e7", "0cf12d31-fac3-4553-bd80-d6832e7b3947"));
    }

    #[test]
    fn own_service_over_a_chip_makers_device_id() {
        let id = |vendor| Some(DeviceId { source: ID_SOURCE_BLUETOOTH, vendor, product: 1 });
        for v in [VIVO, SONY, NOTHING, SOUNDCORE] {
            let v = vendor(v).unwrap();
            let own = Some(DeviceId { source: v.ids[0].0, vendor: v.ids[0].1, product: 1 });
            assert_eq!(v.claim(own, false), Claim::DeviceId, "{}", v.id);
            assert_eq!(v.claim(None, true), Claim::ServiceWithoutDeviceId, "{}", v.id);
            // The chip's maker (Qualcomm, Airoha, Bestechnic), or another
            // vendor's id: the service tells them
            for other in [0x000A, 0x0094, 0x02B0, 0x027D] {
                assert_eq!(v.claim(id(other), true), Claim::ServiceOverDeviceId, "{}", v.id);
                assert_eq!(v.claim(id(other), false), Claim::Neither, "{}", v.id);
            }
            assert_eq!(v.claim(None, false), Claim::Neither, "{}", v.id);
        }
        // OPPO goes by the Device ID when there is one (and Huawei, Apple
        // and EarFun list no service of their own)
        let oppo = vendor(OPPO).unwrap();
        assert_eq!(oppo.claim(id(0x000A), true), Claim::Neither);
        assert_eq!(oppo.claim(None, true), Claim::ServiceWithoutDeviceId);
        assert_eq!(oppo.claim(id(0x079A), false), Claim::DeviceId);
        for v in [HUAWEI, APPLE, EARFUN] {
            assert!(vendor(v).unwrap().services.is_empty());
        }
        assert!(Claim::ServiceOverDeviceId.theirs() && !Claim::Neither.theirs());
    }

    #[test]
    fn switches_and_hints() {
        // Untested switches so far
        let switched: Vec<_> = VENDORS.iter().filter(|v| v.switch.is_some()).map(|v| (v.id, v.untested)).collect();
        assert_eq!(switched, [(SONY, true), (NOTHING, true), (SOUNDCORE, true), (EARFUN, true)]);
        let id = |source, vendor| DeviceId { source, vendor, product: 0 };
        assert_eq!(app_hint(id(1, 0x012D), CodecKind::Ldac), Some("Sony"));
        assert_eq!(app_hint(id(2, 0x054C), CodecKind::Ldac), Some("Sony"));
        assert_eq!(app_hint(id(1, 0x012D), CodecKind::AptxHd), None);
        assert_eq!(app_hint(id(1, 0x0D72), CodecKind::AptxAdaptive), Some("EarFun"));
        assert_eq!(app_hint(id(1, 0x0CCB), CodecKind::LhdcV5), Some("Nothing"));
        assert_eq!(app_hint(id(1, 0x0CC2), CodecKind::Ldac), Some("Soundcore"));
        assert_eq!(app_hint(id(1, 0x038F), CodecKind::LhdcV5), Some("Xiaomi"));
        // The chip's maker (Qualcomm, Airoha, BES), another source, Huawei: none
        assert_eq!(app_hint(id(1, 0x000A), CodecKind::Ldac), None);
        assert_eq!(app_hint(id(1, 0x0094), CodecKind::Ldac), None);
        assert_eq!(app_hint(id(1, 0x02B0), CodecKind::Ldac), None);
        assert_eq!(app_hint(id(2, 0x012D), CodecKind::Ldac), None);
        assert_eq!(app_hint(id(1, 0x027D), CodecKind::Ldac), None);
    }

    #[test]
    fn each_vendor_once() {
        for v in VENDORS {
            assert_eq!(VENDORS.iter().filter(|x| x.id == v.id).count(), 1, "{}", v.id);
        }
        let id = |source, vendor| DeviceId { source, vendor, product: 0 };
        assert_eq!(of(id(1, 0x079A)).map(|v| v.id), Some(OPPO));
        assert_eq!(of(id(1, 0x027D)).map(|v| v.id), Some(HUAWEI));
        assert_eq!(of(id(1, 0x09C6)).map(|v| v.id), Some(HUAWEI));
        assert_eq!(of(id(1, 0x004C)).map(|v| v.id), Some(APPLE));
        assert_eq!(of(id(2, 0x05AC)).map(|v| v.id), Some(APPLE));
        assert_eq!(of(id(1, 0x0837)).map(|v| v.id), Some(VIVO));
        // The source counts: 0x004C of the USB-IF is not Apple
        assert_eq!(of(id(2, 0x004C)).map(|v| v.id), None);
        assert_eq!(of(id(1, 0x012D)).map(|v| v.id), Some(SONY));
        assert_eq!(of(id(2, 0x054C)).map(|v| v.id), Some(SONY));
        assert_eq!(of(id(1, 0x0CCB)).map(|v| v.id), Some(NOTHING));
        assert_eq!(of(id(1, 0x0CC2)).map(|v| v.id), Some(SOUNDCORE));
        assert_eq!(of(id(1, 0x0D72)).map(|v| v.id), Some(EARFUN));
        // A chip maker's id (Qualcomm)
        assert_eq!(of(id(1, 0x000A)).map(|v| v.id), None);
        for v in VENDORS {
            assert_eq!(VENDORS.iter().filter(|x| x.ids.iter().any(|i| v.ids.contains(i))).count(), 1, "{}", v.id);
        }
    }
}
