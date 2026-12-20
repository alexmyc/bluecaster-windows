//! Group `migration`: the one-time move of the signed-in user's data into
//! the service's folder. The core in service mode cannot read the user's
//! folder, nor decrypt the user's pairing keys (DPAPI, the user's scope);
//! the agent runs as the user and can. The core asks once
//! ([`Request::Collect`]); the agent reads the files of the fixed list
//! [`Item::ALL`] in the user's folder, decrypts the secret ones and sends
//! their content; the core checks each as untrusted, encrypts the secrets
//! for its own account and records that the move ran
//! (bluecaster_core::service_data).
//!
//! Only what [`Item`] names crosses: the request has no paths, and the
//! agent cannot offer anything else (an unknown item fails to decode).
//! The LE bonds of each adapter follow in a second request
//! ([`Request::CollectAdapterLeBonds`]): the same kind of file as
//! [`Item::LeBonds`], one per adapter, named by the adapter's address
//! alone ([`AdapterLeBonds`]).
//! The keyboard and mouse list and the feature's state are not on the list
//! on purpose: a user-level process must not be able to add a keyboard to
//! the service. Neither are inputs of the elevated helpers or firmware.
//!
//! The decrypted keys cross the agent pipe once, in this reply. Nothing
//! logs a frame's body; the hub's pipe admits only this user and SYSTEM.

use serde::{Deserialize, Serialize};

use crate::{LocalHost, RemoteHost};

pub const GROUP: &str = "migration";

/// A file the move takes, by its place in the user's folder
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Item {
    Settings,
    Profiles,
    Devices,
    LeDevices,
    LeSets,
    DeviceCodecs,
    DeviceServices,
    LinkKeys,
    LeBonds,
    LeCsip,
    WindowsLeKeys,
}

impl Item {
    pub const ALL: [Item; 11] = [
        Item::Settings,
        Item::Profiles,
        Item::Devices,
        Item::LeDevices,
        Item::LeSets,
        Item::DeviceCodecs,
        Item::DeviceServices,
        Item::LinkKeys,
        Item::LeBonds,
        Item::LeCsip,
        Item::WindowsLeKeys,
    ];

    /// Its place below the folder, `/`-separated (bluecaster_core::paths
    /// has the same layout; its tests compare the two)
    pub fn relative_path(self) -> &'static str {
        match self {
            Item::Settings => "settings.json",
            Item::Profiles => "profiles.json",
            Item::Devices => "devices/devices.txt",
            Item::LeDevices => "devices/le_audio_devices.txt",
            Item::LeSets => "devices/le_audio_sets.txt",
            Item::DeviceCodecs => "devices/device_codecs.json",
            Item::DeviceServices => "devices/device_services.json",
            Item::LinkKeys => "pairing/link_keys.txt",
            Item::LeBonds => "pairing/le_audio_bonds.tlv",
            Item::LeCsip => "pairing/le_audio_csip.txt",
            Item::WindowsLeKeys => "pairing/windows_le_keys.txt",
        }
    }

    /// Encrypted for the user (win_sys::dpapi): the agent decrypts it
    pub fn secret(self) -> bool {
        matches!(self, Item::LinkKeys | Item::LeBonds | Item::LeCsip | Item::WindowsLeKeys)
    }

    /// The most it may hold (decrypted). Together they fit one frame
    /// (ipc::MAX_FRAME) as hex.
    pub fn max_bytes(self) -> usize {
        match self {
            Item::Settings | Item::DeviceCodecs | Item::DeviceServices => 256 << 10,
            Item::Profiles => 512 << 10,
            Item::Devices | Item::LeDevices | Item::LeSets => 64 << 10,
            Item::LinkKeys | Item::LeCsip | Item::WindowsLeKeys => 16 << 10,
            Item::LeBonds => 128 << 10,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Item::Settings => "settings",
            Item::Profiles => "profiles",
            Item::Devices => "devices",
            Item::LeDevices => "le_devices",
            Item::LeSets => "le_sets",
            Item::DeviceCodecs => "device_codecs",
            Item::DeviceServices => "device_services",
            Item::LinkKeys => "link_keys",
            Item::LeBonds => "le_bonds",
            Item::LeCsip => "le_csip",
            Item::WindowsLeKeys => "windows_le_keys",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Reply: `Vec<Entry>`, one per [`Item::ALL`]
    Collect,
    /// Reply: `Vec<AdapterLeBonds>`, at most [`MAX_ADAPTER_LE_BONDS`]
    CollectAdapterLeBonds,
}

/// The most adapters' LE bonds files the move takes. Together they fit one
/// frame (ipc::MAX_FRAME) as hex.
pub const MAX_ADAPTER_LE_BONDS: usize = 8;

/// The LE bonds of one adapter (`pairing/le_audio_bonds_<adapter>.tlv`,
/// bt_host::le_bond_file::adapter_file), checked and encrypted as
/// [`Item::LeBonds`]. The one part of the move that is not a fixed list:
/// the adapter's address is all the agent chooses, and it must be one
/// ([`adapter_address`]).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterLeBonds {
    /// The adapter's address as in the file's name: 12 hex digits
    pub adapter: String,
    #[serde(flatten)]
    pub found: Found,
}

/// The address `adapter` names; None unless it is 12 hex digits
pub fn adapter_address(adapter: &str) -> Option<[u8; 6]> {
    if adapter.len() != 12 {
        return None;
    }
    from_hex(adapter)?.try_into().ok()
}

/// The adapter of a bonds file's name (`le_audio_bonds_<12 hex digits>.tlv`,
/// in upper case); None for any other name
pub fn adapter_of_le_bonds_file(name: &str) -> Option<String> {
    let adapter = name.strip_prefix("le_audio_bonds_")?.strip_suffix(".tlv")?;
    adapter_address(adapter).map(|_| adapter.to_ascii_uppercase())
}

/// What the agent found for one item
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Found {
    Missing,
    /// Larger than [`Item::max_bytes`]: not sent
    TooLarge,
    /// Not readable, or not decryptable by the user
    Unreadable,
    /// The content (decrypted), in hex
    Data {
        hex: String,
    },
}

impl std::fmt::Debug for Found {
    // Never the content: it may be keys
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Found::Missing => f.write_str("Missing"),
            Found::TooLarge => f.write_str("TooLarge"),
            Found::Unreadable => f.write_str("Unreadable"),
            Found::Data { hex } => write!(f, "Data({} bytes)", hex.len() / 2),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub item: Item,
    #[serde(flatten)]
    pub found: Found,
}

pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(DIGITS[usize::from(b >> 4)] as char);
        s.push(DIGITS[usize::from(b & 15)] as char);
    }
    s
}

/// The bytes of [`to_hex`]'s text; None for anything else (odd length,
/// another character)
pub fn from_hex(hex: &str) -> Option<Vec<u8>> {
    let b = hex.as_bytes();
    let (pairs, rest) = b.as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    let digit = |c: u8| char::from(c).to_digit(16).map(|d| d as u8);
    pairs.iter().map(|[hi, lo]| Some(digit(*hi)? << 4 | digit(*lo)?)).collect()
}

/// The facade's method. Blocks until the agent answers: not for the
/// BTstack thread or an audio thread.
pub trait MigrationHost {
    /// The user's data of the fixed list. Err: no agent, or it failed.
    fn migration_collect(&self) -> Result<Vec<Entry>, crate::HostError>;
    /// The user's LE bonds of each adapter. Err: no agent, or it failed.
    fn migration_collect_adapter_le_bonds(&self) -> Result<Vec<AdapterLeBonds>, crate::HostError>;
}

impl MigrationHost for LocalHost {
    /// In-process there is no other folder to move from
    fn migration_collect(&self) -> Result<Vec<Entry>, crate::HostError> {
        Ok(Vec::new())
    }

    fn migration_collect_adapter_le_bonds(&self) -> Result<Vec<AdapterLeBonds>, crate::HostError> {
        Ok(Vec::new())
    }
}

impl MigrationHost for RemoteHost {
    fn migration_collect(&self) -> Result<Vec<Entry>, crate::HostError> {
        self.call(GROUP, &Request::Collect)
    }

    fn migration_collect_adapter_le_bonds(&self) -> Result<Vec<AdapterLeBonds>, crate::HostError> {
        self.call(GROUP, &Request::CollectAdapterLeBonds)
    }
}

/// [`MigrationHost::migration_collect`] of this process's host
pub fn collect() -> Result<Vec<Entry>, crate::HostError> {
    crate::host().migration_collect()
}

/// [`MigrationHost::migration_collect_adapter_le_bonds`] of this process's
/// host
pub fn collect_adapter_le_bonds() -> Result<Vec<AdapterLeBonds>, crate::HostError> {
    crate::host().migration_collect_adapter_le_bonds()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trips_and_refuses_other_text() {
        assert_eq!(to_hex(&[0, 0xab, 0x10]), "00ab10");
        assert_eq!(from_hex("00AB10").unwrap(), [0, 0xab, 0x10]);
        assert_eq!(from_hex("").unwrap(), Vec::<u8>::new());
        assert!(from_hex("abc").is_none() && from_hex("zz").is_none() && from_hex("é1").is_none());
    }

    #[test]
    fn the_list_is_fixed_and_fits_one_frame() {
        let total: usize = Item::ALL.iter().map(|i| i.max_bytes() * 2 + 64).sum();
        assert!(total < ipc::MAX_FRAME, "{total}");
        for i in Item::ALL {
            let p = i.relative_path();
            assert!(!p.contains("..") && !p.starts_with('/') && !p.contains(':') && !p.contains('\\'), "{p}");
            assert!(!p.contains("hid"), "the keyboard and mouse files never move by themselves: {p}");
        }
        // The shape on the wire; the content never in Debug
        let e = Entry { item: Item::LinkKeys, found: Found::Data { hex: "0a0b".into() } };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(json, r#"{"item":"link_keys","state":"data","hex":"0a0b"}"#);
        assert_eq!(serde_json::from_str::<Entry>(&json).unwrap(), e);
        assert!(!format!("{e:?}").contains("0a0b"));
        // Something not on the list does not decode
        assert!(serde_json::from_str::<Entry>(r#"{"item":"hid_devices","state":"missing"}"#).is_err());
    }

    #[test]
    fn an_adapters_bonds_are_named_by_its_address_only() {
        let total = MAX_ADAPTER_LE_BONDS * (Item::LeBonds.max_bytes() * 2 + 64);
        assert!(total < ipc::MAX_FRAME, "{total}");
        assert_eq!(adapter_address("A1B2C3D4E5F6"), Some([0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6]));
        for bad in ["", "A1B2C3D4E5", "A1B2C3D4E5F6A7", "A1B2C3D4E5FX", "..\\..\\x.tlv", "A1:B2:C3:D4:"] {
            assert_eq!(adapter_address(bad), None, "{bad}");
        }
        assert_eq!(adapter_of_le_bonds_file("le_audio_bonds_a1b2c3d4e5f6.tlv").as_deref(), Some("A1B2C3D4E5F6"));
        for other in [
            "le_audio_bonds.tlv",
            "le_audio_bonds_A1B2C3D4E5F6.tmp",
            "le_audio_bonds_A1B2.tlv",
            "le_audio_bonds_A1B2C3D4E5FX.tlv",
            "le_audio_csip.txt",
        ] {
            assert_eq!(adapter_of_le_bonds_file(other), None, "{other}");
        }
        // The shape on the wire; the content never in Debug
        let b = AdapterLeBonds { adapter: "A1B2C3D4E5F6".into(), found: Found::Data { hex: "0a0b".into() } };
        let json = serde_json::to_string(&b).unwrap();
        assert_eq!(json, r#"{"adapter":"A1B2C3D4E5F6","state":"data","hex":"0a0b"}"#);
        assert_eq!(serde_json::from_str::<AdapterLeBonds>(&json).unwrap(), b);
        assert!(!format!("{b:?}").contains("0a0b"));
    }
}
