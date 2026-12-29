//! The Bluetooth host: BTstack on its own thread, operated through
//! [`BtHost`].
//!
//! The run loop thread owns all BTstack state (`app::HostApp`). The calls on
//! [`BtHost`] send it jobs and wait for their outcome with timeouts, and can
//! be cancelled from another thread ([`Canceller`]) — the synchronous model
//! of v1's BtStackTransport, which core's state machine builds on. Media
//! packets take a lock-free queue ([`MediaSink`]).

#![cfg_attr(test, allow(clippy::disallowed_methods))]
#![forbid(unsafe_code)]

pub mod afh;
mod app;
pub mod atheros;
pub mod bringup;
pub mod broadcom;
pub mod capture;
pub mod chips;
pub mod debug_command;
pub mod driver_facts;
mod driver_files;
pub mod driver_package;
pub mod esco_watch;
pub mod events;
pub mod firmware_pick;
pub mod hid;
/// Windows driver package INFs (in win-sys: the elevated helper reads them too)
pub use win_sys::inf;
pub mod intel;
pub mod l2cap;
mod l2cap_closes;
mod l2cap_configs;
mod le;
pub mod le_bond_file;
pub mod le_import;
pub mod le_survey;
pub mod link_details;
pub mod link_keys;
pub mod media;
pub mod mediatek;
mod mtk_debug_steps;
pub mod outputs;
pub mod probe;
pub mod qualcomm;
pub mod realtek_btnic;
pub mod rfcomm;
pub mod script;
pub mod sdp_services;
mod shared;
pub mod sink;
pub mod stall_watch;
pub mod stats;
pub mod voice;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use btstack_sys::{AclState, HciBackend, Remote, Stack};
use codec::caps::{Configuration, RemoteCaps};
use hci_transport::{TcpH4, UsbSelector, UsbTransport};

use app::{HostApp, Job, Setup};
pub use btstack_sys::{CtkdOutcome, ImportedLeBond, LeBondAdded, LeKeys, expect_transport_loss, set_ctkd};

/// The pairing keys of a device [`BtHost::take_pairing`] took out of the
/// stack (no Debug: they are secrets)
#[derive(Clone)]
pub struct PairingBackup {
    pub addr: [u8; 6],
    /// The adapter they were taken from (None: its address was not read)
    pub adapter: Option<[u8; 6]>,
    link_key: Option<([u8; 16], i32)>,
    le_bonds: Vec<ImportedLeBond>,
}

impl PairingBackup {
    /// A backup of a link key alone, as [`BtHost::take_pairing`] makes one
    /// (for tests of what keeps the backups)
    #[doc(hidden)]
    pub fn of_link_key(addr: [u8; 6], adapter: Option<[u8; 6]>, key: [u8; 16], key_type: i32) -> PairingBackup {
        PairingBackup { addr, adapter, link_key: Some((key, key_type)), le_bonds: Vec::new() }
    }

    /// The backup as one line of text, for a file encrypted like the link
    /// keys ([`PairingBackup::from_line`] reads it): the device, the
    /// adapter (`-`: not known), then `K` key type for the link key and
    /// `B` ... for each LE bond
    pub fn to_line(&self) -> String {
        let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        let mut line = format!("{} {}", hex(&self.addr), self.adapter.map_or("-".into(), |a| hex(&a)));
        if let Some((key, key_type)) = &self.link_key {
            line.push_str(&format!(" K {} {key_type}", hex(key)));
        }
        for b in &self.le_bonds {
            line.push_str(&format!(
                " B {} {} {} {} {} {} {} {} {}",
                b.identity_addr_type,
                hex(&b.identity_addr),
                hex(&b.irk),
                hex(&b.ltk),
                b.key_size,
                b.ediv,
                hex(&b.rand),
                u8::from(b.authenticated),
                u8::from(b.secure_connection)
            ));
        }
        line
    }

    /// A backup from its line ([`PairingBackup::to_line`]); None for a
    /// line that is not one
    pub fn from_line(line: &str) -> Option<PairingBackup> {
        fn bytes<const N: usize>(s: &str) -> Option<[u8; N]> {
            let s = s.as_bytes();
            if s.len() != N * 2 {
                return None;
            }
            let digit = |c: u8| char::from(c).to_digit(16);
            let mut out = [0u8; N];
            for (i, o) in out.iter_mut().enumerate() {
                *o = (digit(s[i * 2])? * 16 + digit(s[i * 2 + 1])?) as u8;
            }
            Some(out)
        }
        let mut t = line.split_whitespace();
        let addr = bytes::<6>(t.next()?)?;
        let adapter = match t.next()? {
            "-" => None,
            a => Some(bytes::<6>(a)?),
        };
        let mut backup = PairingBackup { addr, adapter, link_key: None, le_bonds: Vec::new() };
        while let Some(kind) = t.next() {
            match kind {
                "K" => backup.link_key = Some((bytes::<16>(t.next()?)?, t.next()?.parse().ok()?)),
                "B" => backup.le_bonds.push(ImportedLeBond {
                    identity_addr_type: t.next()?.parse().ok()?,
                    identity_addr: bytes::<6>(t.next()?)?,
                    irk: bytes::<16>(t.next()?)?,
                    ltk: bytes::<16>(t.next()?)?,
                    key_size: t.next()?.parse().ok()?,
                    ediv: t.next()?.parse().ok()?,
                    rand: bytes::<8>(t.next()?)?,
                    authenticated: t.next()? == "1",
                    secure_connection: t.next()? == "1",
                }),
                _ => return None,
            }
        }
        Some(backup)
    }

    /// No key was taken: nothing to put back
    pub fn is_empty(&self) -> bool {
        self.link_key.is_none() && self.le_bonds.is_empty()
    }
}
pub use capture::{HciCapture, Keep as CaptureKeep, MASKED_NOTE};
pub use driver_files::{
    LoadedFirmware, Rejected as RejectedFirmware, loaded_firmware, package_inf as driver_package_inf,
    package_version as driver_package_version,
};
pub use events::{addr_str, parse_addr};
pub use hid::{HidConfig, HidCounters, HidEvent, Passkey};
pub use l2cap::{L2capAccept, L2capCloseReason, L2capError, L2capEvent, L2capOpened, L2capReply, L2capSink};
pub use le::api::{LE_NO_ANSWER, LE_NO_LINK, LE_SECURING_CUT};
pub use le::bap::{
    CigOverrides, GAME_FLUSH_TIMEOUT_DEFAULT, SEND_LEAD_MAX, set_buffer_margin, set_buffer_trim, set_cig_overrides,
    set_game_flush_timeout, set_game_mode, set_realign_off, set_send_lead, set_short_prefill,
};
pub use le::core::LeLinkParams;
pub use le::gatt_cache as le_gatt_cache;
pub use le::gatt_client::{GattChar as LeGattChar, GattService as LeGattService};
pub use le::iso_recv::{
    ISO_STATUS_LOST, ISO_STATUS_POSSIBLY_INVALID, ISO_STATUS_VALID, LeRxHandle, LeRxStats, LeRxStream, MAX_RX_SDU,
    RxSdu,
};
pub use le::modules::asha::{
    AshaSink, INTERVAL_20_MS as ASHA_INTERVAL_20_MS, LATENCY as ASHA_LATENCY, SDU_BYTES as ASHA_SDU_BYTES,
    SUPERVISION_TIMEOUT as ASHA_SUPERVISION_TIMEOUT, UUID_AUDIO_CONTROL_POINT as ASHA_AUDIO_CONTROL_POINT,
    UUID_AUDIO_STATUS as ASHA_AUDIO_STATUS, UUID_LE_PSM_OUT as ASHA_LE_PSM_OUT,
    UUID_READ_ONLY_PROPERTIES as ASHA_READ_ONLY_PROPERTIES, UUID_SERVICE_ASHA as ASHA_SERVICE,
    UUID_VOLUME as ASHA_VOLUME, level_of_volume as asha_level_of_volume, volume_of_level as asha_volume_of_level,
};
pub use le::modules::csip::{forget_stored_file as le_forget_stored_sirk, stored_sets as le_stored_sets};
pub use le::modules::tmap_gmap::set_mic_game_any_chip;
pub use le::{
    BroadcastLatency, BroadcastLayout, HearingAidAdvert, LeAddr, LeBroadcast, LeConfig, LeDeviceId, LeDeviceInfo,
    LeReconfigureError, LeRequest, LeScanResult, LeSduSink, LeStreamRequest, LeStreamStarted, LeStreamStats,
    LeStreamStatus, SingleMode,
};
pub use media::{MediaPacket, MediaSink};
pub use rfcomm::{
    MAX_SEND_BYTES as RFCOMM_MAX_SEND_BYTES, OPEN_DEADLINE as RFCOMM_OPEN_DEADLINE, RfcommCloseReason, RfcommError,
    RfcommEvent, RfcommOpened, RfcommReply, RfcommSink, is_voice_service, parse_uuid, uuid_str,
};
pub use sdp_services::{DeviceId, ID_SOURCE_BLUETOOTH, ID_SOURCE_USB, SdpRecord, ServicesError, device_id};
use shared::{CLOSING_SUSPEND, Shared, Wait};
pub use stats::{
    EncodeTiming, EncodeTotals, LinkDetails, LinkMode, LinkRadio, LinkStats, LiveCodec, MaxGauge, RemoteFeatures,
    RemoteVersion, StreamTiming, media_flush_ms,
};
pub use voice::{HeadsetMic, HostError, VoiceEvent, VoiceRx, VoiceTx};

const INIT_TIMEOUT: Duration = Duration::from_secs(30);
/// No HCI event at all this long after power on: the controller does not
/// answer HCI Reset (BTstack resends it every 200 ms)
const INIT_NO_ANSWER: Duration = Duration::from_secs(5);
/// Must exceed HCI page timeout (~3.84 s) + L2CAP CONFIG_STALL (4 s) while
/// preventing a single stalled attempt from starving connect retries.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Short wake-on-incoming-ACL retry backoff between Classic page attempts.
const RETRY_BACKOFF: Duration = Duration::from_millis(450);
const RETRY_BACKOFF_SLICE: Duration = Duration::from_millis(50);
/// A channel the device accepted and has not configured after this: it
/// never will (a Sony ULT WEAR answers within 50 ms, or not at all, #602).
/// The connect starts over on a new link instead of waiting for
/// CONNECT_TIMEOUT.
const CONFIG_STALL: Duration = Duration::from_secs(4);
const STREAM_TIMEOUT: Duration = Duration::from_secs(10);
const DISCONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the AVRCP / HFP closes of an A2DP release may take before the
/// link is dropped anyway (headphones answer them in about 30 ms)
const PROFILE_CLOSE_WAIT: Duration = Duration::from_secs(1);
/// The capability discovery on an A2DP connection the device opened
const DEVICE_A2DP_TIMEOUT: Duration = Duration::from_secs(6);
/// A job the run loop should take at once
const JOB_TIMEOUT: Duration = Duration::from_secs(5);
/// Startup handshake for the BTstack thread to hand back its Remote + MediaSink
const LAUNCH_TIMEOUT: Duration = Duration::from_secs(15);
/// The whole chip probe: every step timing out takes 8 s
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// Makes a tool's loader on the BtHost thread, from the firmware folder
/// (BtHost::probe, BtHost::run_script)
pub(crate) type ToolLoader = Box<dyn FnOnce(&std::path::Path) -> Box<dyn bringup::ChipLoader> + Send>;

/// How long a chip script may take: its waits and every step timing out,
/// and 5 minutes per upload (thousands of acknowledged commands)
fn script_timeout(script: &script::Script) -> Duration {
    let ms: u64 = script
        .lines
        .iter()
        .map(|l| match &l.step {
            script::Step::Wait(ms) => *ms as u64,
            script::Step::Expect { timeout, .. } => *timeout as u64,
            script::Step::Upload { .. } => 300_000,
            script::Step::Hci { .. } | script::Step::Usb(_) | script::Step::Bootloader(_) => 3_000,
        })
        .sum();
    Duration::from_millis(10_000 + ms)
}
/// An RFCOMM channel open: the BTstack thread answers by its deadline
/// (rfcomm::OPEN_DEADLINE); this only guards against a run loop that hangs
const RFCOMM_OPEN_TIMEOUT: Duration = Duration::from_secs(22);
/// One inquiry of a scan: 8 x 1.28 s = 10.24 s, BlueZ's and Android's
const INQUIRY_UNITS: u8 = 8;
/// One remote name request, then it is cancelled: a device in range answers
/// within a second or two, one that does not would hold the controller for
/// the page timeout (~20 s, gap_setup)
const NAME_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// A cancelled name request completes at once
const NAME_CANCEL_TIMEOUT: Duration = Duration::from_secs(2);
/// The name requests after an inquiry, all together: at most this long, at
/// least the scan's time left or else [`NAME_REQUESTS_AFTER`]
const NAME_REQUESTS_BUDGET: Duration = Duration::from_secs(12);
/// The name requests after the scan's last inquiry
const NAME_REQUESTS_AFTER: Duration = Duration::from_secs(5);
/// Wait for the BTstack thread to end at shutdown: 10 s while the PC is awake
const THREAD_END_STEP: Duration = Duration::from_millis(20);
const THREAD_END_STEPS: u32 = 500;
/// connect_retrying: attempts in all
pub const CONNECT_ATTEMPTS: u32 = 3;
/// How long the link a device opens itself may take to come up after the
/// controller refused our page for it
const CROSSED_LINK_TIMEOUT: Duration = Duration::from_secs(5);

/// How to reach the controller
#[derive(Debug, Clone)]
pub enum TransportConfig {
    Usb(UsbSelector),
    /// H4 over TCP, "host:port" (tools/emu)
    Tcp(String),
    /// Classic audio and BLE peripherals of Windows' on the same WinUSB
    /// adapter (experimental): this host opens the adapter with a broker in
    /// front, and gives Windows a virtual controller over USB/IP
    SharedRadio {
        /// The adapter, "VID:PID"
        adapter: String,
        /// The peripherals Windows may connect to, "XX:XX:XX:XX:XX:XX"
        peers: Vec<String>,
    },
}

/// Fills the AFH host channel classification from the PC's Wi-Fi (core
/// implements it with win-sys); called on the BTstack thread every 30 s or
/// when the policy changes
pub trait AfhSource: Send {
    /// None: nothing to avoid (policy "off", no Wi-Fi). `controller` holds
    /// the current link's recent AFH maps (for "blend-*").
    fn classify(&mut self, policy: &str, controller: &afh::ControllerHistory) -> Option<AfhClassification>;

    /// Observes a live controller AFH channel map (`mode == 1`) reported by
    /// `HCI_Read_AFH_Channel_Map`. Used to persist the controller's converged
    /// RF map across WinUSB HCI Resets so the next session starts on clean
    /// channels immediately.
    fn observe_controller_map(&mut self, _map: &[u8; 10], _usable: usize, _streaming: bool, _host_constrained: bool) {}

    /// True while `classify()` is currently supplying a temporary warm-seed
    /// from the prior session's converged controller AFH map.
    fn warm_seed_active(&self) -> bool {
        false
    }

    /// Releases the temporary warm-seed back to autonomous controller channel
    /// assessment once the active stream has run long enough to converge.
    fn release_warm_seed(&mut self) {}
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AfhClassification {
    /// HCI Set AFH Host Channel Classification map (79 bits, 1 = unknown)
    pub map: [u8; 10],
    pub usable: u32,
    /// Wi-Fi channels avoided, "6, 11"
    pub avoided: String,
}

pub struct HostConfig {
    pub transport: TransportConfig,
    /// The link key file, link_keys.txt (None: in memory only)
    pub link_key_file: Option<PathBuf>,
    /// Folder of the firmware files (None: the executable's folder)
    pub firmware_dir: Option<PathBuf>,
    /// Realtek USB product ID of the chip for the firmware download (0: not
    /// Realtek)
    pub realtek_pid: u16,
    /// Realtek firmware / config file stems (no extension), e.g.
    /// ("rtl8761bu_fw", "rtl8761bu_config")
    pub realtek_files: Option<(String, String)>,
    /// A Realtek firmware file loaded instead of the folder's (Realtek's
    /// Windows driver's, Developer > Debug: issue #427)
    pub realtek_firmware_file: Option<PathBuf>,
    /// Run the Intel bootloader firmware download first
    pub intel_loader: bool,
    /// Run the MediaTek MT79xx firmware download first
    pub mediatek_loader: bool,
    /// Run the Qualcomm rampatch and NVM download first
    pub qualcomm_loader: bool,
    /// Run the Qualcomm Atheros AR30xx patch and system configuration
    /// download first
    pub atheros_loader: bool,
    /// Run the download of a Realtek chip whose firmware comes from
    /// Realtek's Windows driver first (crate::realtek_btnic):
    /// its VID:PID
    pub realtek_driver_chip: Option<(u16, u16)>,
    /// VID:PID of present Broadcom adapters (PatchRAM file names)
    pub broadcom_ids: Vec<(u16, u16)>,
    /// Where the Broadcom loader remembers a failed patch per adapter
    /// (crate::broadcom); None: not kept
    pub broadcom_marks: Option<Arc<dyn broadcom::PatchMarks>>,
    /// Upper limit of the media payload (clamped)
    pub media_payload_limit: u16,
    pub capture: HciCapture,
    pub afh: Option<Box<dyn AfhSource>>,
    /// LE Audio (developer mode); None: no LE Audio
    pub le_audio: Option<LeConfig>,
    /// The LE keys of classic devices, kept without LE Audio too (issue
    /// #86, as Windows and Linux keep them): SM and the bonds file alone,
    /// nothing else of LE. Not used with `le_audio`, which sets up its own.
    /// Both None: LE stays off and hidden.
    pub le_keys: Option<LeKeysConfig>,
    /// HID host (experimental, developer mode; issue #413): keyboards and
    /// mice on the list may connect, and their input goes to Windows. None:
    /// the stack has no HID at all.
    pub hid: Option<HidConfig>,
    /// Hearing aids (ASHA, developer mode; discussion #584): the LE core
    /// with the ASHA module, also without LE Audio. Off: no ASHA at all.
    pub asha: bool,
    /// Headphone battery level: an HFP audio gateway that only makes the
    /// service level connection, where the headphones report it (and the LE
    /// Battery Service). Off: no HFP at all.
    pub battery: bool,
    /// Headset microphone (developer mode): the HFP audio gateway offers
    /// codec negotiation (LC3-SWB, mSBC, CVSD) and eSCO S4, and
    /// [`BtHost::voice_start`] opens the audio connection. Off: the
    /// battery-only audio gateway.
    pub voice: bool,
    /// Told where a chip loader (Intel's download) is while the adapter
    /// starts, for the Adapters screen
    pub on_loader: Option<bringup::LoaderHook>,
    /// Told where the shared radio is ([`TransportConfig::SharedRadio`]),
    /// for the Adapters screen
    pub on_shared_radio: Option<hci_transport::shared::SharedRadioHook>,
    /// The adapter's Bluetooth name, as headphones show it ([`local_name`])
    pub local_name: String,
    /// USB VID:PID of the adapter a firmware loader runs for: its driver
    /// packages' files come first (crate::firmware_pick); None: the name
    /// search only
    pub firmware_adapter: Option<(u16, u16)>,
}

/// See [`HostConfig::le_keys`]
#[derive(Debug, Clone)]
pub struct LeKeysConfig {
    /// The LE bonds, le_audio_bonds.tlv (LE Audio's file: the same bonds)
    pub bonds_file: PathBuf,
    /// LE keys taken from Windows that wait for a stack ([`le_import`]),
    /// added once the bonds file is open
    pub imported_bonds_file: Option<PathBuf>,
}

/// The name without a computer name
pub const APP_LOCAL_NAME: &str = "BlueCaster";
/// HCI Write Local Name: at most 248 bytes of UTF-8
const LOCAL_NAME_MAX: usize = 248;

/// The adapter's Bluetooth name: the computer's, as Windows' own Bluetooth
/// shows it, with the app's beside it so the two can be told apart
/// (issue #86): "Taro-PC (BlueCaster)"; no computer name: "BlueCaster"
pub fn local_name(computer: &str) -> String {
    let computer = computer.trim();
    if computer.is_empty() {
        return APP_LOCAL_NAME.into();
    }
    let suffix = format!(" ({APP_LOCAL_NAME})");
    let mut end = computer.len().min(LOCAL_NAME_MAX - suffix.len());
    while !computer.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", computer[..end].trim_end())
}

impl HostConfig {
    pub fn new(transport: TransportConfig) -> HostConfig {
        HostConfig {
            transport,
            link_key_file: None,
            firmware_dir: None,
            realtek_pid: 0,
            realtek_files: None,
            realtek_firmware_file: None,
            intel_loader: false,
            mediatek_loader: false,
            qualcomm_loader: false,
            atheros_loader: false,
            realtek_driver_chip: None,
            broadcom_ids: Vec::new(),
            broadcom_marks: None,
            media_payload_limit: media::MEDIA_PAYLOAD_LIMIT_DEFAULT,
            capture: HciCapture::new(),
            afh: None,
            le_audio: None,
            le_keys: None,
            hid: None,
            asha: false,
            battery: false,
            voice: false,
            on_loader: None,
            on_shared_radio: None,
            local_name: APP_LOCAL_NAME.into(),
            firmware_adapter: None,
        }
    }
}

/// How starting the stack failed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitFailure {
    /// The controller sent no HCI event at all after power on (e.g. it hangs
    /// on HCI Reset)
    NoAnswer,
    /// The transport could not be opened, or a firmware loader gave up
    Failed,
    /// The controller answered but did not finish init in time
    Timeout,
    /// Another BtHost runs in this process
    Busy,
    /// A firmware loader left the controller in a state only a power cycle
    /// ends: the adapter must be unplugged and plugged back in
    NeedsReplug,
    /// A firmware loader did not find its files, or found only unusable
    /// ones ([`firmware_failure`]), e.g. an Intel
    /// controller in its bootloader after a cold boot
    FirmwareMissing,
    /// A firmware download started and stopped part way
    /// ([`firmware_failure`] tells the step)
    FirmwareFailed,
}

/// Why a firmware loader stopped the adapter's start
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirmwareFailure {
    /// These files were not found. `folder`: they go in the firmware folder
    /// (Intel's, from linux-firmware); else the vendor's Windows driver has
    /// them, and `driver_installed` tells whether a vendor's Bluetooth
    /// package for the adapter's USB ID is installed
    /// (driver_facts::vendor_driver_installed; None: not known)
    Missing { vendor: String, files: Vec<String>, folder: bool, driver_installed: Option<bool> },
    /// The only file found in the firmware folder is not usable firmware
    Invalid { vendor: String, file: String },
    /// The download began and stopped at this step ("download")
    Download { vendor: String, step: String },
}

static FIRMWARE_FAILURE: std::sync::Mutex<Option<FirmwareFailure>> = std::sync::Mutex::new(None);

/// Why the last loader failed, after [`InitFailure::FirmwareMissing`] or
/// [`InitFailure::FirmwareFailed`]
pub fn firmware_failure() -> Option<FirmwareFailure> {
    FIRMWARE_FAILURE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub(crate) fn set_firmware_failure(f: Option<FirmwareFailure>) {
    *FIRMWARE_FAILURE.lock().unwrap_or_else(|e| e.into_inner()) = f;
}

/// How a connection attempt failed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectFailure {
    /// Page timeout: the device did not answer
    NoAnswer,
    /// Link up, then no answer on it (L2CAP RTX / connection timeout)
    LinkLost,
    /// Link up, then ended by the device itself (turning off, not accepting)
    Refused,
    /// Authentication / security refused, e.g. a stale link key
    AuthFailed,
    /// The device was connecting to us at that moment: the controller
    /// refused our own page (ACL Connection Already Exists)
    Crossed,
    /// The adapter or BTstack stopped working: only a new stack helps
    Stalled,
    /// Cancelled by the user
    Cancelled,
    /// Anything else, e.g. no A2DP service
    Other,
}

/// A device found by [`BtHost::scan`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub addr: [u8; 6],
    pub name: String,
    pub class_of_device: u32,
    pub rssi: i8,
}

impl DiscoveredDevice {
    /// Major device class "Audio/Video"
    pub fn is_audio(&self) -> bool {
        (self.class_of_device >> 8) & 0x1F == 0x04
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKey {
    PlayPause,
    Stop,
    Next,
    Previous,
}

/// A headphone button as it arrived ([`HostEvent::Button`]), also one with
/// no Windows media key
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Play,
    Pause,
    Stop,
    Next,
    Previous,
    FastForward,
    Rewind,
    VolumeUp,
    VolumeDown,
    Mute,
}

/// Things that happen without a call
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostEvent {
    /// The A2DP connection went down (also see [`BtHost::check_disconnected`])
    ConnectionLost,
    /// The headphones reported their volume (0..127)
    Volume(u8),
    /// The headphones reported their battery level (percent)
    Battery(u8),
    /// The headphones refused the HFP connection that reports the battery
    /// level, typically because another device (a phone) holds their HFP
    BatteryRefused,
    /// A headphone button to pass to Windows as a media key
    MediaKey(MediaKey),
    /// A headphone button was pressed or released (AVRCP), or pressed (LE
    /// Audio's media control, which has no release), whatever the "media
    /// keys" setting: for the IPC clients
    Button { button: Button, pressed: bool, le_audio: bool },
    /// The HCI transport stopped working for good
    TransportFailed,
    /// The HFP audio connection ([`BtHost::voice_start`])
    Voice(VoiceEvent),
    /// The voice codecs the headphones listed on their HFP service level
    /// connection ("cvsd", "msbc", "lc3_swb")
    VoiceCodecs(Vec<&'static str>),
    /// A keyboard or mouse of the HID host (experimental)
    Hid(HidEvent),
    /// The A2DP sink tool's state changed ([`BtHost::sink_state`])
    Sink,
    /// A remote device initiated an ACL connection while no stream ran
    DeviceConnected([u8; 6]),
}

/// Settings and readings shared with the BTstack thread without locks
pub(crate) struct Controls {
    /// Last volume the headphones reported (0..127), -1 unknown
    pub volume: AtomicI32,
    /// Monotonic counter incremented ONLY on hardware-originated
    /// `AVRCP_SUBEVENT_NOTIFICATION_VOLUME_CHANGED` notifications from the
    /// remote speaker/headphones (never on `SET_ABSOLUTE_VOLUME_RESPONSE`).
    pub remote_volume_seq: AtomicU64,
    /// Queued volume request, -1 none
    pub volume_request: AtomicI32,
    /// Volume to set when AVRCP connects, -1 keep the headphones' own
    pub restore_volume: AtomicI32,
    pub media_keys: AtomicBool,
    afh_policy: Mutex<String>,
    pub afh_version: AtomicU32,
    /// Upper limit of the media payload, for streams established afterwards
    pub media_payload_limit: AtomicU32,
}

impl Controls {
    pub fn afh_policy(&self) -> String {
        self.afh_policy.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Ends the blocking waits of a [`BtHost`] from another thread (a user stop)
#[derive(Clone)]
pub struct Canceller(Arc<Shared>);

impl Canceller {
    pub fn cancel(&self) {
        self.0.update(|s| s.cancel = true);
    }
}

/// Why [`BtHost::configure`] failed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigureError {
    NotConnected,
    /// BTstack or the device refused the configuration
    Refused,
    /// No answer in time, or cancelled
    NoAnswer,
}

/// A stream set up again by [`BtHost::reconnect`]
#[derive(Debug, Clone)]
pub struct Reconnected {
    /// The device's capabilities as it lists them now
    pub remote: RemoteCaps,
    /// The configuration built from them
    pub config: Configuration,
    /// Media payload size of the new stream (RTP header excluded)
    pub mtu: u16,
}

/// An authentication that failed because it collided with one the device
/// started (Command Disallowed, LMP transaction collision), not because the
/// device refused the link key
fn auth_collision(status: u8) -> bool {
    use btstack_sys::consts::{
        ERROR_CODE_COMMAND_DISALLOWED, ERROR_CODE_DIFFERENT_TRANSACTION_COLLISION,
        ERROR_CODE_LMP_ERROR_TRANSACTION_COLLISION,
    };
    matches!(
        status,
        ERROR_CODE_COMMAND_DISALLOWED
            | ERROR_CODE_LMP_ERROR_TRANSACTION_COLLISION
            | ERROR_CODE_DIFFERENT_TRANSACTION_COLLISION
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectError {
    /// Not connected, configured or started (worth another attempt)
    Failed,
    /// The device no longer offers a stream like the one before
    CodecGone,
}

/// The stream of the last successful configuration, for [`BtHost::reconnect`]
struct LastStream {
    addr: [u8; 6],
    config: Configuration,
    /// What the device offered then
    caps: RemoteCaps,
}

/// An A2DP connection the device opened itself
enum DeviceA2dp {
    /// With the capabilities BTstack discovered
    Caps(RemoteCaps),
    /// The device also configured and opened the stream
    Stream((u8, Option<Vec<u8>>)),
}

pub struct BtHost {
    shared: Arc<Shared>,
    controls: Arc<Controls>,
    stats: Arc<LinkStats>,
    jobs: mpsc::Sender<Job>,
    remote: Remote,
    thread: Mutex<Option<JoinHandle<()>>>,
    media: Mutex<Option<MediaSink>>,
    events: Mutex<Option<mpsc::Receiver<HostEvent>>>,
    tcp: bool,
    remote_addr: Mutex<Option<[u8; 6]>>,
    last: Mutex<Option<LastStream>>,
    capture: HciCapture,
    /// LE Audio is configured (HostConfig::le_audio was Some)
    le_on: bool,
    /// The LE core runs: LE Audio, or keyboards and mice (which may be LE
    /// devices) without it
    le_core_on: bool,
    /// HFP audio is offered (HostConfig::voice)
    voice_on: bool,
    /// The HID host runs (HostConfig::hid was Some)
    hid_on: bool,
    /// Hearing aids (HostConfig::asha)
    asha_on: bool,
    hid_counters: Arc<HidCounters>,
    /// Where the HID host's input goes (with hid_on)
    hid_sink: Option<Arc<dyn hid_input::sink::InputSink>>,
    /// What the LE worker API reads without a round trip
    le: Arc<le::core::LeShared>,
    /// More headphones (developer mode): the further headphones' slots
    outputs: Arc<outputs::OutputsShared>,
}

/// The transport; `voice` (HostConfig::voice): USB carries SCO over
/// interface 1 (an H2 transport), otherwise it has no SCO path at all
fn backend(
    transport: &TransportConfig,
    voice: bool,
    on_shared_radio: Option<hci_transport::shared::SharedRadioHook>,
) -> Box<dyn HciBackend> {
    match transport {
        TransportConfig::Tcp(addr) => Box::new(TcpH4::new(addr.clone())),
        TransportConfig::SharedRadio { adapter, peers } => {
            Box::new(hci_transport::shared::SharedRadio::new(adapter, peers, on_shared_radio))
        }
        TransportConfig::Usb(sel) => {
            let mut sel = sel.clone();
            // Realtek controllers BTstack's driver knows, and a few others
            // that do not identify as Bluetooth class
            sel.known.extend(btstack_sys::realtek_usb_ids());
            sel.known.extend([(0x0A12, 0x0001), (0x8087, 0x0029), (0x8087, 0x0032)]);
            // MediaTek modules under their maker's VID: the MediaTek path
            // for ISO data (#674)
            sel.mediatek.extend(chips::mediatek_usb_ids());
            // HFP/SCO interface 1 is permanently disabled in lean Hi-Fi LDAC build
            let _ = voice;
            Box::new(UsbTransport::new(sel).with_sco(false))
        }
    }
}

/// BTstack's Realtek firmware table: VID, PID, firmware name ("rtl8852bu_fw")
pub fn realtek_usb_firmware() -> &'static [(u16, u16, &'static str)] {
    btstack_sys::realtek_usb_firmware()
}

/// The BTstack thread raises its priority (MMCSS "Pro Audio" on Windows, as
/// the encode thread and the USB ACL writer: every media packet passes
/// through it) through a hook core installs, so this crate stays free of
/// Win32. What the hook returns is dropped when the thread ends.
pub type ThreadPriorityHook = fn() -> Box<dyn std::any::Any>;

static RUNLOOP_PRIORITY_HOOK: std::sync::OnceLock<ThreadPriorityHook> = std::sync::OnceLock::new();

pub fn set_runloop_priority_hook(hook: ThreadPriorityHook) {
    let _ = RUNLOOP_PRIORITY_HOOK.set(hook);
}

fn exe_dir() -> PathBuf {
    std::env::current_exe().ok().and_then(|p| p.parent().map(|p| p.to_path_buf())).unwrap_or_else(|| ".".into())
}

impl BtHost {
    /// Starts BTstack and waits until HCI works
    pub fn start(config: HostConfig, stats: Arc<LinkStats>) -> Result<BtHost, InitFailure> {
        let host = BtHost::launch(config, stats, None)?;
        match host.wait_init() {
            Ok(()) => Ok(host),
            Err(f) => {
                drop(host); // shuts the stack down, releasing the adapter
                Err(f)
            }
        }
    }

    /// The chip probe (crate::probe) on the adapter `config` opens, in place
    /// of HCI init: read commands only. The stack is shut down afterwards,
    /// releasing the adapter. Err only when no stack could run at all.
    pub fn probe(config: HostConfig) -> Result<probe::ProbeReport, InitFailure> {
        BtHost::run_tool(config, Box::new(|_| Box::new(probe::Probe::new())), PROBE_TIMEOUT)
    }

    /// A chip script (crate::script) on the adapter `config` opens, in place
    /// of HCI init; its uploads read the firmware folder. Whether the script
    /// may run (writes, denied opcodes) is the caller's to decide. The stack
    /// is shut down afterwards.
    pub fn run_script(config: HostConfig, script: script::Script) -> Result<probe::ProbeReport, InitFailure> {
        let timeout = script_timeout(&script);
        BtHost::run_tool(
            config,
            Box::new(move |dir| {
                let dir = dir.to_path_buf();
                let reader = Box::new(move |name: &str| std::fs::read(dir.join(name)).ok());
                Box::new(script::ScriptLoader::new(script, reader))
            }),
            timeout,
        )
    }

    fn run_tool(config: HostConfig, tool: ToolLoader, timeout: Duration) -> Result<probe::ProbeReport, InitFailure> {
        let (tx, rx) = mpsc::channel();
        let host = BtHost::launch(config, Arc::new(LinkStats::default()), Some((tx, tool)))?;
        let report = rx.recv_timeout(timeout).unwrap_or_else(|_| probe::ProbeReport {
            error: Some("it did not finish in time".into()),
            ..probe::ProbeReport::default()
        });
        drop(host);
        Ok(report)
    }

    /// BTstack on its thread with the transport: HCI init (or the Intel
    /// loader first), or with `tool` that loader instead (the probe, a
    /// script), its report to the sender
    fn launch(
        mut config: HostConfig,
        stats: Arc<LinkStats>,
        tool: Option<(mpsc::Sender<probe::ProbeReport>, ToolLoader)>,
    ) -> Result<BtHost, InitFailure> {
        let (probe, tool) = match tool {
            Some((tx, make)) => (Some(tx), Some(make)),
            None => (None, None),
        };
        let shared = Arc::new(Shared::default());
        let outputs_shared = Arc::new(outputs::OutputsShared::default());
        let controls = Arc::new(Controls {
            volume: AtomicI32::new(-1),
            remote_volume_seq: AtomicU64::new(0),
            volume_request: AtomicI32::new(-1),
            restore_volume: AtomicI32::new(-1),
            media_keys: AtomicBool::new(true),
            afh_policy: Mutex::new("auto".into()),
            afh_version: AtomicU32::new(0),
            media_payload_limit: AtomicU32::new(
                media::clamp_media_payload_limit(config.media_payload_limit as u32) as u32
            ),
        });
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (events_tx, events_rx) = mpsc::channel::<HostEvent>();
        let (remote_tx, remote_rx) = mpsc::channel::<(Remote, MediaSink)>();
        let shared_radio = matches!(config.transport, TransportConfig::SharedRadio { .. });
        let tcp = matches!(config.transport, TransportConfig::Tcp(_));
        // No adapter of our own to set up: the emulator's controller, or the
        // shared radio's (an Intel adapter's firmware loads first, below)
        let virtual_controller = !matches!(config.transport, TransportConfig::Usb(_));
        let capture = config.capture.clone();
        let le_on = config.le_audio.is_some();
        let voice_on = config.voice;
        let hid_on = config.hid.is_some();
        let asha_on = config.asha;
        // The sink is chosen here, so that the core can ask it what reached
        // Windows (hid_sink) while the engine passes input to it
        let hid_sink = config.hid.as_mut().map(|h| {
            let sink = hid::sink_for(h);
            h.sink = Some(sink.clone());
            sink
        });
        // Keyboards and mice over LE and hearing aids need the LE core, also
        // without LE Audio
        let le_core_on = le_on || hid_on || asha_on;
        let hid_counters = Arc::new(HidCounters::default());
        let hid_counters_app = hid_counters.clone();
        let le_shared = Arc::new(le::core::LeShared::default());
        tracing::debug!(
            "host start: transport {:?}, realtek pid 0x{:04X} files {:?}, intel loader {}, mediatek loader {}, qualcomm loader {}, atheros loader {}, realtek driver chip {:04X?}, broadcom {:04X?}, payload limit {}, le audio {}, battery {}",
            config.transport,
            config.realtek_pid,
            config.realtek_files,
            config.intel_loader,
            config.mediatek_loader,
            config.qualcomm_loader,
            config.atheros_loader,
            config.realtek_driver_chip,
            config.broadcom_ids,
            config.media_payload_limit,
            le_on,
            config.battery
        );
        let early_remote: Arc<Mutex<Option<Remote>>> = Arc::new(Mutex::new(None));
        let thread = {
            let (shared, controls, stats) = (shared.clone(), controls.clone(), stats.clone());
            let (le_shared, le_jobs) = (le_shared.clone(), jobs_tx.clone());
            let outputs_app = outputs_shared.clone();
            let le_events = events_tx.clone();
            let hid_events = events_tx.clone();
            let early_remote = early_remote.clone();
            std::thread::Builder::new()
                .name("bt-runloop".into())
                .spawn(move || {
                    let _priority = RUNLOOP_PRIORITY_HOOK.get().map(|h| h());
                    let HostConfig {
                        transport,
                        link_key_file,
                        firmware_dir,
                        realtek_pid,
                        realtek_files,
                        realtek_firmware_file,
                        intel_loader,
                        mediatek_loader,
                        qualcomm_loader,
                        atheros_loader,
                        realtek_driver_chip,
                        broadcom_ids,
                        broadcom_marks,
                        media_payload_limit: _,
                        capture,
                        afh,
                        le_audio,
                        le_keys,
                        hid,
                        asha,
                        battery,
                        voice,
                        on_loader,
                        on_shared_radio,
                        local_name,
                        firmware_adapter,
                    } = config;
                    let failed_shared = shared.clone();
                    let result = btstack_sys::run(move |stack, remote| {
                        *early_remote.lock().unwrap_or_else(|e| e.into_inner()) = Some(remote);
                        // LE Audio, keyboards and mice, or the LE keys of
                        // classic devices (SM): the controller's LE support
                        // visible to BTstack (before hci_init / the transport)
                        if le_audio.is_some() || le_keys.is_some() || hid.is_some() || asha || shared_radio {
                            stack.set_le_hidden(false);
                        }
                        // Keyboards and mice without LE Audio: the
                        // controller resolves the private addresses of the
                        // bonded ones (LE Audio's connection code, which the
                        // hearing aids use too, works with those addresses:
                        // never with LE Audio or hearing aids)
                        if hid.is_some() && le_audio.is_none() && !asha {
                            stack.set_address_resolution_hidden(false);
                        }
                        let hid_engine = hid::HidEngine::new(hid.as_ref(), hid_counters_app, hid_events);
                        hid_engine.borrow_mut().set_stats(stats.clone());
                        // HFP/SCO telephony is intentionally stripped in this lean Hi-Fi LDAC build
                        let _ = voice;
                        // LE Audio's profiles only with LE Audio; keyboards
                        // and mice alone get the LE core with HID over GATT
                        // and the bonds of le_keys
                        let audio = le_audio.is_some();
                        let le_config = le_audio.or_else(|| {
                            (hid.is_some() || asha).then(|| LeConfig {
                                bonds_file: le_keys.as_ref().map(|k| k.bonds_file.clone()),
                                imported_bonds_file: le_keys.as_ref().and_then(|k| k.imported_bonds_file.clone()),
                                ..LeConfig::default()
                            })
                        });
                        let le = le_config.map(|cfg| {
                            let poster = le::core::LePoster::new(le_jobs, remote);
                            let mut core = le::core::LeCore::new(
                                cfg,
                                le_shared,
                                controls.clone(),
                                poster,
                                le_events,
                                battery,
                                local_name.clone(),
                                audio,
                                asha,
                                hid.as_ref().map(|_| hid_engine.clone()),
                            );
                            core.capture = capture.clone();
                            core
                        });
                        capture.reset_tracking();
                        let logger = capture.clone();
                        let closes = shared.clone();
                        stack.set_packet_logger(Some(Box::new(move |t, incoming, p| {
                            closes.track_l2cap_closes(t, incoming, p);
                            closes.track_l2cap_configs(t, incoming, p);
                            logger.log_packet(t, incoming, p)
                        })));
                        let (sink, consumer, media_streaming) = media::queue(stats.clone(), remote);
                        let _ = remote_tx.send((remote, sink));
                        // A Broadcom adapter the patch of Broadcom's Windows
                        // driver is for (crate::broadcom)
                        let broadcom_loader = !virtual_controller
                            && broadcom_ids.iter().any(|&(vid, pid)| broadcom::patch_files(vid, pid).is_some());
                        let setup = Setup {
                            virtual_controller,
                            shared_radio,
                            link_key_file,
                            firmware_dir: firmware_dir.unwrap_or_else(exe_dir),
                            realtek_pid: if virtual_controller { 0 } else { realtek_pid },
                            realtek_files,
                            realtek_firmware_file,
                            broadcom_ids,
                            broadcom_marks,
                            battery,
                            voice,
                            on_loader,
                            probe,
                            local_name,
                            le_keys,
                            hid,
                            hid_engine,
                            firmware_adapter,
                        };
                        let mut app = HostApp::new(
                            shared,
                            controls,
                            stats,
                            jobs_rx,
                            events_tx,
                            consumer,
                            media_streaming,
                            setup,
                            afh,
                            le,
                        );
                        app.outputs = outputs::Outputs::new(outputs_app);
                        // What this start's loader reads (the Adapters page)
                        driver_files::reset_loaded();
                        set_firmware_failure(None);
                        let backend = backend(&transport, voice, on_shared_radio);
                        if let Some(make) = tool {
                            // A tool, no HCI init (also over TCP: the
                            // emulator's controller)
                            stack.install_transport(backend);
                            app.start_tool(stack, make);
                        } else if let TransportConfig::SharedRadio { adapter, .. } = &transport
                            && let Ok(selector) = UsbSelector::from_arg(adapter)
                            && selector.vid_pid.is_some_and(|(vid, pid)| {
                                chips::vendor_for_usb(vid, pid, None) == chips::ChipVendor::Intel
                            })
                        {
                            // The shared radio on an Intel adapter: its
                            // firmware loads over WinUSB first, then the
                            // shared radio opens it again (after_loader)
                            app.after_loader = Some(backend);
                            stack.install_transport(Box::new(UsbTransport::new(selector)));
                            app.start_intel_loader(stack);
                        } else if intel_loader && !virtual_controller {
                            // Intel controllers boot into a bootloader and
                            // need ibt-*.sfi / .ddc before HCI init; the
                            // loader is done at once if the firmware runs
                            stack.install_transport(backend);
                            app.start_intel_loader(stack);
                        } else if mediatek_loader && !virtual_controller {
                            // MediaTek's ROM refuses HCI until its RAM
                            // code is downloaded and Bluetooth switched on
                            stack.install_transport(backend);
                            app.start_mediatek_loader(stack);
                        } else if qualcomm_loader && !virtual_controller {
                            // Qualcomm's ROM needs its rampatch and NVM (sent
                            // with USB requests) before it is used
                            stack.install_transport(backend);
                            app.start_qualcomm_loader(stack);
                        } else if atheros_loader && !virtual_controller {
                            // The AR30xx ROM needs its patch and system
                            // configuration (sent with USB requests) first
                            stack.install_transport(backend);
                            app.start_atheros_loader(stack);
                        } else if let Some((vid, pid)) = realtek_driver_chip.filter(|_| !virtual_controller)
                            && let Some((chip, file)) = realtek_btnic::adapter_chip(vid, pid)
                        {
                            // Its ROM needs the firmware of Realtek's Windows
                            // driver, sent in the driver's own sequence
                            stack.install_transport(backend);
                            app.start_realtek_driver_loader(stack, chip, file);
                        } else if broadcom_loader {
                            // Its ROM takes the patch of Broadcom's Windows
                            // driver, unless the firmware folder has a .hcd
                            stack.install_transport(backend);
                            app.start_broadcom_loader(stack);
                        } else {
                            app.setup_hci_and_power_on(stack, Some(backend));
                        }
                        Box::new(app)
                    });
                    if result.is_err() {
                        failed_shared.update(|s| s.init_done = Some(Err(InitFailure::Busy)));
                    }
                    tracing::info!("BTstack run loop exited");
                })
                .map_err(|_| InitFailure::Failed)?
        };
        let (remote, sink) = match remote_rx.recv_timeout(LAUNCH_TIMEOUT) {
            Ok(r) => r,
            Err(_) => {
                tracing::error!(
                    "BTstack thread did not complete launch handshake within {LAUNCH_TIMEOUT:?}; requesting run loop exit"
                );
                if let Some(r) = *early_remote.lock().unwrap_or_else(|e| e.into_inner()) {
                    r.request_exit();
                }
                // Bounded wait so a stuck run loop can never deadlock holding Service::host
                let deadline = Instant::now() + Duration::from_secs(2);
                while !thread.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(25));
                }
                if thread.is_finished() {
                    let _ = thread.join();
                } else {
                    tracing::warn!("BTstack thread did not exit within 2 s after launch timeout; detaching");
                }
                return Err(shared.lock().init_done.and_then(|r| r.err()).unwrap_or(InitFailure::Failed));
            }
        };
        let host = BtHost {
            shared,
            controls,
            stats,
            jobs: jobs_tx,
            remote,
            thread: Mutex::new(Some(thread)),
            media: Mutex::new(Some(sink)),
            events: Mutex::new(Some(events_rx)),
            tcp,
            remote_addr: Mutex::new(None),
            last: Mutex::new(None),
            capture,
            le_on,
            le_core_on,
            voice_on,
            hid_on,
            asha_on,
            hid_counters,
            hid_sink,
            le: le_shared,
            outputs: outputs_shared,
        };
        Ok(host)
    }

    fn wait_init(&self) -> Result<(), InitFailure> {
        let started = Instant::now();
        let r = self.shared.wait(INIT_TIMEOUT, false, |s| {
            if s.init_done.is_some() {
                return true;
            }
            // A controller that answers nothing will not answer later either
            s.power_on_at.is_some_and(|t| t.elapsed() >= INIT_NO_ANSWER) && s.controller_events == 0
        });
        let s = self.shared.lock();
        tracing::debug!(
            "init wait: {r:?} after {} ms, init_done {:?}, controller events {}, realtek rom {}",
            started.elapsed().as_millis(),
            s.init_done,
            s.controller_events,
            s.realtek_rom
        );
        match (r, s.init_done) {
            (_, Some(Ok(()))) => {
                tracing::info!("HCI ready after {} ms", started.elapsed().as_millis());
                Ok(())
            }
            (_, Some(Err(f))) => {
                tracing::error!("HCI initialization failed: {f:?}");
                Err(f)
            }
            (Wait::Done, None) => {
                tracing::error!(
                    "HCI initialization failed: the controller did not answer HCI Reset within {} ms",
                    INIT_NO_ANSWER.as_millis()
                );
                Err(InitFailure::NoAnswer)
            }
            _ => {
                tracing::error!("HCI initialization timed out");
                Err(InitFailure::Timeout)
            }
        }
    }

    /// Runs `f` on the BTstack thread and returns its result; None if the run
    /// loop did not take it within `timeout` (it may still run later)
    fn call<R: Send + 'static>(
        &self,
        timeout: Duration,
        f: impl FnOnce(&mut HostApp, &Stack) -> R + Send + 'static,
    ) -> Option<R> {
        let (tx, rx) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |app, stack| {
            let _ = tx.send(f(app, stack));
        });
        self.jobs.send(job).ok()?;
        self.remote.wake();
        let r = rx.recv_timeout(timeout).ok();
        if r.is_none() {
            tracing::warn!("the BTstack run loop did not take a request within {} ms", timeout.as_millis());
        }
        r
    }

    /// Runs `f` on the BTstack thread without waiting
    fn post(&self, f: impl FnOnce(&mut HostApp, &Stack) + Send + 'static) {
        if self.jobs.send(Box::new(f)).is_ok() {
            self.remote.wake();
        }
    }

    pub fn stats(&self) -> &Arc<LinkStats> {
        &self.stats
    }

    pub fn capture(&self) -> &HciCapture {
        &self.capture
    }

    pub fn canceller(&self) -> Canceller {
        Canceller(self.shared.clone())
    }

    /// Events that happen without a call (once; None afterwards)
    pub fn take_events(&self) -> Option<mpsc::Receiver<HostEvent>> {
        self.events.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    /// The media queue's producer end, for the encode thread; give it back
    /// with [`BtHost::return_media_sink`] when the stream ends
    pub fn take_media_sink(&self) -> Option<MediaSink> {
        self.media.lock().unwrap_or_else(|e| e.into_inner()).take()
    }

    pub fn return_media_sink(&self, sink: MediaSink) {
        *self.media.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }

    pub fn hci_ready(&self) -> bool {
        self.shared.lock().hci_ready
    }

    /// The Realtek controller runs its ROM code: the firmware was not loaded
    pub fn realtek_rom_firmware(&self) -> bool {
        self.shared.lock().realtek_rom
    }

    /// The controller's own address, once it has answered
    /// The headphones' battery level in percent, once they reported it
    pub fn battery(&self) -> Option<u8> {
        self.shared.lock().battery
    }

    pub fn local_address(&self) -> Option<String> {
        self.shared.lock().local_address.clone()
    }

    /// The HCI version the controller reports (the Bluetooth core version:
    /// 12 = 5.3), once it is the running firmware's: after init, and on a
    /// Realtek adapter after the download was read back (issue #427)
    pub fn hci_version(&self) -> Option<u8> {
        let s = self.shared.lock();
        s.hci_version.filter(|_| s.hci_version_settled)
    }

    /// The controller's Bluetooth SIG company ID (its chip's maker), once it
    /// has answered Read Local Version
    pub fn controller_company(&self) -> Option<u16> {
        self.shared.lock().controller_company
    }

    /// The controller has LE Audio's isochronous channels (its supported
    /// commands at HCI init; also known with LE Audio off). Streaming still
    /// needs ISO buffers ([`BtHost::le_iso_buffers`]).
    pub fn le_audio_capable(&self) -> bool {
        self.shared.lock().le_audio_capable
    }

    // ---- RFCOMM client channels ----

    /// Opens an RFCOMM channel to the service `uuid` of `addr`, the device
    /// being streamed to, over the link the stack has to it (it never
    /// connects for this: else [`RfcommError::NotConnected`]). Answered
    /// within [`RFCOMM_OPEN_DEADLINE`]. `sink` receives the channel's data
    /// and its close, on the BTstack thread.
    pub fn rfcomm_open(&self, addr: [u8; 6], uuid: [u8; 16], sink: RfcommSink) -> Result<RfcommOpened, RfcommError> {
        self.rfcomm_open_service(addr, rfcomm::Service::Uuid(uuid), sink)
    }

    /// [`BtHost::rfcomm_open`] of a server channel of `addr`, for a service
    /// its SDP does not list
    pub fn rfcomm_open_channel(
        &self,
        addr: [u8; 6],
        channel: u8,
        sink: RfcommSink,
    ) -> Result<RfcommOpened, RfcommError> {
        self.rfcomm_open_service(addr, rfcomm::Service::Channel(channel), sink)
    }

    fn rfcomm_open_service(
        &self,
        addr: [u8; 6],
        service: rfcomm::Service,
        sink: RfcommSink,
    ) -> Result<RfcommOpened, RfcommError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| {
            // Only to the device being streamed to, once connected (not
            // while the connection is set up, which may be given up on):
            // its channels close with the A2DP connection (close_device)
            if app.a2dp_cid == 0 || app.remote_addr != Some(addr) || !app.shared.lock().connected {
                let _ = tx.send(Err(RfcommError::NotConnected));
                return;
            }
            app.rfcomm.open(s, addr, service, sink, tx)
        });
        match rx.recv_timeout(RFCOMM_OPEN_TIMEOUT) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The run loop did not answer: the channel is closed if it
                // opens later
                tracing::warn!("RFCOMM: open to {} timed out", addr_str(&addr));
                Err(RfcommError::NoAnswer)
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(RfcommError::NotConnected),
        }
    }

    /// Queues `data` on channel `id`, without waiting: the order of the
    /// calls is the order on the air. The reply tells whether it was queued.
    pub fn rfcomm_send(&self, id: u32, data: Vec<u8>) -> RfcommReply {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| {
            let _ = tx.send(app.rfcomm.send(s, id, &data));
        });
        RfcommReply(rx)
    }

    /// Closes channel `id` after what was queued before, without waiting
    /// (no [`RfcommEvent::Closed`] follows)
    pub fn rfcomm_close(&self, id: u32) -> RfcommReply {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| {
            let _ = tx.send(app.rfcomm.close(s, id));
        });
        RfcommReply(rx)
    }

    // ---- classic L2CAP channels ----

    /// Opens a basic-mode L2CAP channel to `psm` of `addr`, the device being
    /// streamed to, over the link the stack has to it (it never connects
    /// for this: else [`L2capError::NotConnected`]). `sink` receives the
    /// channel's packets and its close, on the BTstack thread.
    pub fn l2cap_open(&self, addr: [u8; 6], psm: u16, sink: L2capSink) -> Result<L2capOpened, L2capError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| {
            if !app.streams_to(addr) {
                let _ = tx.send(Err(L2capError::NotConnected));
                return;
            }
            app.l2cap.open(s, addr, psm, sink, tx)
        });
        match rx.recv_timeout(RFCOMM_OPEN_TIMEOUT) {
            Ok(r) => r,
            // The channel is closed if it opens later
            Err(mpsc::RecvTimeoutError::Timeout) => Err(L2capError::NoAnswer),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(L2capError::NotConnected),
        }
    }

    /// Channels `addr`, the device being streamed to, opens to `psm` are
    /// offered to `accept` until [`BtHost::l2cap_unlisten`] or the end of
    /// the A2DP connection. Returns the listener's id.
    pub fn l2cap_listen(&self, addr: [u8; 6], psm: u16, accept: L2capAccept) -> Result<u32, L2capError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| {
            let r = if app.streams_to(addr) {
                app.l2cap.listen(s, addr, psm, accept)
            } else {
                Err(L2capError::NotConnected)
            };
            let _ = tx.send(r);
        });
        rx.recv_timeout(JOB_TIMEOUT).unwrap_or(Err(L2capError::NoAnswer))
    }

    pub fn l2cap_unlisten(&self, id: u32) -> L2capReply {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| {
            let _ = tx.send(app.l2cap.unlisten(s, id));
        });
        L2capReply(rx)
    }

    /// Queues one packet on channel `id`, without waiting: the order of the
    /// calls is the order on the air
    pub fn l2cap_send(&self, id: u32, data: Vec<u8>) -> L2capReply {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| {
            let _ = tx.send(app.l2cap.send(s, id, data));
        });
        L2capReply(rx)
    }

    /// Closes channel `id` after what was queued before, without waiting
    /// (no [`L2capEvent::Closed`] follows)
    pub fn l2cap_close(&self, id: u32) -> L2capReply {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| {
            let _ = tx.send(app.l2cap.close(s, id));
        });
        L2capReply(rx)
    }

    // ---- scanning ----

    /// GAP inquiry for about `seconds` ([`BtHost::scan_with`])
    pub fn scan(&self, seconds: u32) -> Vec<DiscoveredDevice> {
        self.scan_with(seconds, &mut |_| {})
    }

    /// GAP inquiry for about `seconds` (3..60): inquiries of 10.24 s one
    /// after the other, as BlueZ and Android run them (a device one misses
    /// answers the next), with the name requests for devices that did not
    /// send their name in between. `on_found` gets the list each time a
    /// device answers or a name comes, so it can be shown at once;
    /// [`BtHost::stop_scan`] ends the scan early.
    pub fn scan_with(&self, seconds: u32, on_found: &mut dyn FnMut(&[DiscoveredDevice])) -> Vec<DiscoveredDevice> {
        if !self.hci_ready() {
            return Vec::new();
        }
        let total = Duration::from_secs(seconds.clamp(3, 600).into());
        tracing::info!("starting inquiry (~{} s)", total.as_secs());
        let deadline = Instant::now() + total;
        let mut shown = self.shared.update(|s| {
            s.cancel = false;
            s.scan_stop = false;
            s.discovered.clear();
            s.discovered_paging.clear();
            s.inquiry_done = true;
            s.found_rev
        });
        let mut asked = Vec::new();
        let mut first = true;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            // The last inquiry may run a little over rather than be too
            // short to find anything
            if !first && left < Duration::from_secs(2) {
                break;
            }
            first = false;
            let units = left.as_millis().div_ceil(1280).clamp(2, INQUIRY_UNITS.into()) as u8;
            if !self.inquiry(units, &mut shown, on_found) {
                break;
            }
            let budget = deadline.saturating_duration_since(Instant::now());
            let names_until = Instant::now() + budget.clamp(NAME_REQUESTS_AFTER, NAME_REQUESTS_BUDGET);
            self.request_names(names_until, &mut asked, &mut shown, on_found);
            if self.scan_stopped() {
                break;
            }
        }
        let found = self.shared.lock().discovered.clone();
        tracing::info!("inquiry complete, {} device(s) found", found.len());
        found
    }

    /// A plain LE scan of about `seconds` (2..30), for Adapter > Share with
    /// Windows: every advertiser heard, strongest first. None while no
    /// stack runs or an LE Audio scan runs.
    pub fn le_survey(&self, seconds: u32) -> Option<Vec<le_survey::NearbyLe>> {
        if !self.hci_ready() {
            return None;
        }
        if self.call(JOB_TIMEOUT, |app, stack| app.start_le_survey(stack)) != Some(true) {
            return None;
        }
        std::thread::sleep(Duration::from_secs(seconds.clamp(2, 30).into()));
        self.call(JOB_TIMEOUT, |app, stack| app.stop_le_survey(stack))
    }

    /// Ends a running scan early: it returns what it found so far
    pub fn stop_scan(&self) {
        // cancel ends the LE scan of a scan too
        self.shared.update(|s| {
            s.scan_stop = true;
            s.cancel = true;
        });
    }

    /// The running (or last) scan was stopped
    pub fn scan_stopped(&self) -> bool {
        let s = self.shared.lock();
        s.scan_stop || s.cancel
    }

    /// Hands the scan's list to `on_found` when it changed since `shown`
    fn report_found(&self, shown: &mut u64, on_found: &mut dyn FnMut(&[DiscoveredDevice])) {
        let list = {
            let s = self.shared.lock();
            if s.found_rev == *shown {
                return;
            }
            *shown = s.found_rev;
            s.discovered.clone()
        };
        tracing::debug!("scan: {} device(s) listed", list.len());
        on_found(&list);
    }

    /// One inquiry of `units` x 1.28 s; the devices are reported as they
    /// answer. False when the scan ends here (stopped, or no inquiry).
    fn inquiry(&self, units: u8, shown: &mut u64, on_found: &mut dyn FnMut(&[DiscoveredDevice])) -> bool {
        self.shared.update(|s| s.inquiry_done = false);
        match self.call(JOB_TIMEOUT, move |_, s| s.inquiry_start(units)) {
            Some(0) => {}
            r => {
                tracing::warn!("gap_inquiry_start failed ({r:?})");
                self.shared.update(|s| s.inquiry_done = true);
                return false;
            }
        }
        let until = Instant::now() + Duration::from_millis(units as u64 * 1280 + 5000);
        loop {
            let rev = *shown;
            let w = self.shared.wait(until.saturating_duration_since(Instant::now()), false, |s| {
                s.inquiry_done || s.scan_stop || s.cancel || s.found_rev != rev
            });
            self.report_found(shown, on_found);
            if self.shared.lock().inquiry_done {
                return !self.scan_stopped();
            }
            let stopped = self.scan_stopped();
            if stopped || w == Wait::TimedOut {
                if stopped {
                    tracing::debug!("scan stopped");
                } else {
                    tracing::warn!("inquiry timed out");
                }
                self.call(Duration::from_secs(2), |_, s| s.inquiry_stop());
                // Inquiry Cancel completes it (BTstack reports that as the
                // inquiry's end)
                let _ = self.shared.wait(Duration::from_secs(2), false, |s| s.inquiry_done);
                self.shared.update(|s| s.inquiry_done = true);
                return false;
            }
        }
    }

    /// Asks the devices found without a name (none in their extended
    /// inquiry response) for it, one at a time and each once a scan: audio
    /// devices first, until `until`. Between inquiries: a page during an
    /// inquiry stalls many controllers.
    fn request_names(
        &self,
        until: Instant,
        asked: &mut Vec<[u8; 6]>,
        shown: &mut u64,
        on_found: &mut dyn FnMut(&[DiscoveredDevice]),
    ) {
        let mut ask: Vec<(bool, [u8; 6], u8, u16)> = {
            let s = self.shared.lock();
            if s.scan_stop || s.cancel {
                return;
            }
            s.discovered
                .iter()
                .filter(|d| d.name.is_empty() && !asked.contains(&d.addr))
                .filter_map(|d| {
                    let &(_, psrm, clock) = s.discovered_paging.iter().find(|x| x.0 == d.addr)?;
                    Some((d.is_audio(), d.addr, psrm, clock))
                })
                .collect()
        };
        if ask.is_empty() {
            return;
        }
        ask.sort_by_key(|x| !x.0);
        tracing::debug!("name requests: {} device(s) without a name", ask.len());
        for (audio, addr, psrm, clock) in ask {
            tracing::debug!(
                "name request: {} (audio {audio}, psrm {psrm}, clock offset 0x{clock:04X})",
                addr_str(&addr)
            );
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                tracing::info!("no time left to ask the other devices for their names");
                break;
            }
            asked.push(addr);
            self.shared.update(|s| s.name_done = false);
            if self.call(JOB_TIMEOUT, move |_, s| s.remote_name_request(&addr, psrm, clock | 0x8000)) != Some(0) {
                tracing::warn!("remote name request to {} not sent", addr_str(&addr));
                continue;
            }
            let _ = self.shared.wait(left.min(NAME_REQUEST_TIMEOUT), false, |s| s.name_done || s.scan_stop || s.cancel);
            let stopped = self.scan_stopped();
            if !self.shared.lock().name_done {
                if !stopped {
                    tracing::warn!("remote name request to {} timed out", addr_str(&addr));
                }
                // A device that does not answer would hold the controller
                // for the page timeout; cancelled, the request completes at
                // once (BTstack runs one at a time)
                self.call(JOB_TIMEOUT, move |_, s| s.cmd_remote_name_request_cancel(&addr));
                if self.shared.wait(NAME_CANCEL_TIMEOUT, false, |s| s.name_done) != Wait::Done {
                    tracing::warn!("remote name request to {} did not end", addr_str(&addr));
                    break;
                }
            }
            self.report_found(shown, on_found);
            if stopped {
                tracing::debug!("name requests stopped");
                break;
            }
        }
    }

    // ---- connection ----

    /// Connects A2DP signaling to `addr` and discovers its codecs
    pub fn connect(&self, addr: [u8; 6]) -> Result<RemoteCaps, ConnectFailure> {
        if !self.hci_ready() {
            tracing::debug!("connect {}: HCI not ready", addr_str(&addr));
            return Err(ConnectFailure::Other);
        }
        if self.stalled() {
            tracing::debug!("connect {}: stack stalled", addr_str(&addr));
            self.set_failure(ConnectFailure::Stalled);
            return Err(ConnectFailure::Stalled);
        }
        *self.remote_addr.lock().unwrap_or_else(|e| e.into_inner()) = Some(addr);
        self.shared.update(|s| {
            s.disconnect_occurred = false;
            s.last_connect_failure = None;
            // The link the device opened itself (turned on) is up already:
            // no Connection Complete names it
            s.target_acl_handle = s.acl_link_to(&addr);
            s.target_acl_down_reason = 0;
            s.target_auth_status = None;
            s.target_encrypted = false;
            // A fresh user-initiated operation: clear a cancel left by an
            // earlier stop, or the wait below aborts at once
            s.cancel = false;
            s.connect_done = None;
        });
        tracing::info!("connecting to {}", addr_str(&addr));
        let adopted = self.caps_from_device(addr);
        self.shared.update(|s| {
            if adopted.is_none() {
                s.remote_caps = Default::default();
            }
            s.stream_done = None;
        });
        if let Some(remote) = adopted {
            return Ok(remote);
        }
        self.release_leftover_avdtp(addr);
        self.establish_and_wait(addr)
    }

    /// The capabilities of an A2DP connection the device opened itself, as
    /// headphones turned on while the PC is idle do. Closing it to open our
    /// own makes some (Sony) end the link and leave the PC's pages
    /// unanswered for a while (issue #602). None without one, or when the
    /// device configured the stream itself: our connection replaces that.
    fn caps_from_device(&self, addr: [u8; 6]) -> Option<RemoteCaps> {
        match self.a2dp_from_device(addr)? {
            DeviceA2dp::Caps(remote) => {
                tracing::info!("{} connected A2DP itself, adopting incoming signaling channel", addr_str(&addr));
                let _ = self.call(Duration::from_secs(2), move |app, s| app.adopt_incoming_a2dp(s, addr));
                Some(remote)
            }
            DeviceA2dp::Stream(_) => None,
        }
    }

    fn set_failure(&self, f: ConnectFailure) {
        self.shared.update(|s| s.last_connect_failure = Some(f));
    }

    pub fn last_connect_failure(&self) -> Option<ConnectFailure> {
        self.shared.lock().last_connect_failure
    }

    fn establish_and_wait(&self, addr: [u8; 6]) -> Result<RemoteCaps, ConnectFailure> {
        let started = Instant::now();
        if let Err(f) = self.wait_for_closing_link(addr) {
            self.set_failure(f);
            return Err(f);
        }
        match self.call(JOB_TIMEOUT, move |app, s| app.establish(s, addr)) {
            Some(Ok(())) => {}
            Some(Err(0x0C)) => {
                // ERROR_CODE_COMMAND_DISALLOWED: the remote device often opened an
                // incoming AVDTP signaling channel right as we called establish().
                // Adopt that incoming channel instead of aborting the connection.
                tracing::info!(
                    "a2dp_source_establish_stream returned COMMAND_DISALLOWED for {}; checking for incoming A2DP connection",
                    addr_str(&addr)
                );
                if let Some(remote) = self.caps_from_device(addr) {
                    return Ok(remote);
                }
                tracing::warn!(
                    "a2dp_source_establish_stream failed (Some(Err(12))) and no incoming A2DP could be adopted"
                );
                self.set_failure(ConnectFailure::Other);
                return Err(ConnectFailure::Other);
            }
            r => {
                tracing::warn!("a2dp_source_establish_stream failed ({r:?})");
                self.set_failure(ConnectFailure::Other);
                return Err(ConnectFailure::Other);
            }
        }
        let waited = self.wait_for_connect();
        // An SDP query that never opened its channel leaves it armed
        self.call(Duration::from_secs(2), |_, s| s.secure_next_sdp(None));
        let waited = match waited {
            Ok(w) => w,
            Err((cid, waited)) => {
                tracing::warn!(
                    "the device accepted channel 0x{cid:04x} but has not configured it after {} ms: dropping the link to start over",
                    waited.as_millis()
                );
                self.abort_pending_connection();
                self.set_failure(ConnectFailure::LinkLost);
                return Err(ConnectFailure::LinkLost);
            }
        };
        match waited {
            Wait::Done => {}
            w => {
                let cancelled = w == Wait::Cancelled;
                tracing::warn!("connection {}", if cancelled { "cancelled" } else { "timed out" });
                let stuck = !cancelled && self.check_stalled(addr);
                if !stuck && !cancelled {
                    // An answer that never came (e.g. a lost SDP response)
                    self.set_failure(ConnectFailure::LinkLost);
                    self.classify_link_lost();
                }
                let f = if stuck {
                    ConnectFailure::Stalled
                } else if cancelled {
                    ConnectFailure::Cancelled
                } else {
                    self.last_connect_failure().unwrap_or(ConnectFailure::LinkLost)
                };
                tracing::debug!(
                    "connect {}: wait ended {w:?} after {} ms, stuck {stuck}, failure {f:?}",
                    addr_str(&addr),
                    started.elapsed().as_millis()
                );
                self.abort_pending_connection();
                let f = if !stuck && !cancelled && self.page_outlived_cancel() { ConnectFailure::Stalled } else { f };
                // Set after the abort, whose failed CONNECTION_ESTABLISHED is
                // classified as a lost link
                self.set_failure(f);
                return Err(f);
            }
        }
        if self.shared.lock().connect_done != Some(true) {
            self.classify_link_lost();
            let f = self.last_connect_failure().unwrap_or(ConnectFailure::Other);
            tracing::debug!("connect {}: failed after {} ms ({f:?})", addr_str(&addr), started.elapsed().as_millis());
            self.abort_pending_connection();
            self.set_failure(f);
            return Err(f);
        }
        let caps = self.shared.lock().remote_caps.clone();
        tracing::debug!(
            "connect {}: signaling up after {} ms, remote caps {caps:?}",
            addr_str(&addr),
            started.elapsed().as_millis()
        );
        Ok(caps)
    }

    /// Waits for the connect to finish, up to CONNECT_TIMEOUT. Err: a channel
    /// on the target link stalled ([`CONFIG_STALL`]), with its ID and wait.
    fn wait_for_connect(&self) -> Result<Wait, (u16, Duration)> {
        const SLICE: Duration = Duration::from_millis(250);
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let w = self.shared.wait(left.min(SLICE), true, |s| s.connect_done.is_some());
            if w != Wait::TimedOut || left <= SLICE {
                return Ok(w);
            }
            let handle = self.shared.lock().target_acl_handle;
            if let Some(stall) = handle.and_then(|h| self.shared.l2cap_config_stalled(h, CONFIG_STALL)) {
                return Err(stall);
            }
        }
    }

    /// Waits until a link to `addr` that is going down has gone. BTstack
    /// drops a Create Connection meanwhile without a word: the SDP query
    /// behind it then waits for a link nobody pages, every later connection
    /// queues behind that query, and nothing moves until the device connects
    /// by itself (a session restarted just after its link came up).
    fn wait_for_closing_link(&self, addr: [u8; 6]) -> Result<(), ConnectFailure> {
        let deadline = Instant::now() + DISCONNECT_TIMEOUT;
        while self.call(Duration::from_secs(2), move |_, s| s.acl_state(&addr)) == Some(AclState::Closing) {
            if self.shared.lock().cancel {
                return Err(ConnectFailure::Cancelled);
            }
            if Instant::now() >= deadline {
                tracing::warn!("the link to {} did not go down", addr_str(&addr));
                return Err(ConnectFailure::LinkLost);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    /// LinkLost -> Refused when the device ended the link itself
    fn classify_link_lost(&self) {
        if self.last_connect_failure() != Some(ConnectFailure::LinkLost) {
            return;
        }
        // L2CAP reports a link that went down as "baseband disconnect" before
        // HCI Disconnection Complete reaches us: wait for it to learn why
        self.shared.wait(Duration::from_millis(1000), false, |s| {
            s.target_acl_down_reason != 0 || s.target_acl_handle.is_none()
        });
        let reason = self.shared.lock().target_acl_down_reason;
        tracing::debug!("link lost: ACL down reason 0x{reason:02X} ({})", events::hci_error_string(reason));
        use btstack_sys::consts::*;
        if matches!(
            reason,
            ERROR_CODE_REMOTE_USER_TERMINATED_CONNECTION
                | ERROR_CODE_REMOTE_DEVICE_TERMINATED_CONNECTION_DUE_TO_LOW_RESOURCES
                | ERROR_CODE_REMOTE_DEVICE_TERMINATED_CONNECTION_DUE_TO_POWER_OFF
        ) {
            tracing::info!("the device ended the link itself (0x{reason:02x})");
            self.set_failure(ConnectFailure::Refused);
        }
    }

    /// The stack cannot be used any more: the transport lost the adapter, or
    /// a connect wait timed out on a controller that stopped answering. Shut
    /// down and start a new BtHost.
    pub fn stalled(&self) -> bool {
        self.shared.lock().stalled
    }

    /// After a connect wait timed out: is the stack stuck rather than the
    /// remote silent? Sets stalled.
    fn check_stalled(&self, addr: [u8; 6]) -> bool {
        if self.stalled() {
            return true;
        }
        let why = match self.call(Duration::from_secs(2), move |_, s| s.acl_state(&addr)) {
            None => Some("the BTstack run loop does not respond"),
            // A page can outrun the page timeout and still end (issue #86:
            // 27 s on an RTL8761B): the abort cancels it, and a retry needs
            // no new stack while the controller answers
            Some(_) if !self.controller_responds(Duration::from_secs(2)) => {
                Some("the controller does not answer HCI commands")
            }
            // A failed page ends the wait: neither a link nor a page means
            // the connection never paged (wait_for_closing_link), and only
            // a new stack or the device itself moves it
            Some(AclState::None) => Some("the connection never paged the device"),
            _ => None,
        };
        let Some(why) = why else {
            tracing::debug!("stall check: the stack answers, the remote was silent");
            return false;
        };
        tracing::error!("Bluetooth stack stalled: {why}");
        self.shared.update(|s| s.stalled = true);
        true
    }

    /// After the abort of a timed out connection: a page its cancel did not
    /// end stays in the way of every retry. Sets stalled.
    fn page_outlived_cancel(&self) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.call(Duration::from_secs(2), |app, s| app.still_paging(s)) == Some(true) {
            if Instant::now() >= deadline {
                tracing::error!("Bluetooth stack stalled: the controller never finished the connection");
                self.shared.update(|s| s.stalled = true);
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// Whether the controller still answers an HCI command (Read BD_ADDR)
    /// within `timeout`; false when the adapter is gone or BTstack can no
    /// longer send commands (e.g. after the PC slept with the adapter open)
    pub fn controller_responds(&self, timeout: Duration) -> bool {
        if !self.hci_ready() || self.stalled() {
            return false;
        }
        let deadline = Instant::now() + timeout;
        self.shared.update(|s| {
            s.probe_answered = false;
            s.probe_pending = true;
        });
        // A command still waiting for its answer holds the next one back
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.call(left.max(Duration::from_millis(1)), |app, s| app.probe(s)) {
                Some(true) => break,
                Some(false) if !left.is_zero() => std::thread::sleep(Duration::from_millis(50)),
                _ => {
                    tracing::warn!("no HCI command could be sent for {} ms", timeout.as_millis());
                    self.shared.update(|s| s.probe_pending = false);
                    return false;
                }
            }
        }
        let left = deadline.saturating_duration_since(Instant::now());
        let answered = self.shared.wait(left, false, |s| s.probe_answered) == Wait::Done;
        self.shared.update(|s| s.probe_pending = false);
        if !answered {
            tracing::warn!("the controller did not answer HCI Read BD_ADDR within {} ms", timeout.as_millis());
        } else {
            tracing::debug!(
                "controller probe: answered within {} ms",
                timeout.saturating_sub(deadline.saturating_duration_since(Instant::now())).as_millis()
            );
        }
        answered
    }

    /// [`BtHost::connect`], tried again after a transient failure (no answer,
    /// link lost) up to [`CONNECT_ATTEMPTS`] times: a link can fail right
    /// after it came up and work on the next attempt. After an
    /// authentication failure (stale link key: the device was reset or paired
    /// elsewhere) the key is dropped and pairing tried once more; when that
    /// pairing fails too (the device is not in pairing mode), the key is
    /// stored again. An authentication that collided with the device's own
    /// (Command Disallowed, LMP transaction collision: the key is fine) is
    /// tried once more with the key kept.
    pub fn connect_retrying(
        &self,
        addr: [u8; 6],
        cancelled: &dyn Fn() -> bool,
        on_retry: &mut dyn FnMut(u32, u32),
    ) -> Result<RemoteCaps, ConnectFailure> {
        let mut dropped = None;
        let result = self.connect_retrying_keys(addr, cancelled, on_retry, &mut dropped);
        if result.is_err()
            && let Some((key, key_type)) = dropped
        {
            let restored = self
                .call(Duration::from_secs(2), move |_, s| {
                    // A key from a pairing that did succeed stays
                    let absent = s.link_key(&addr).is_none();
                    if absent {
                        s.store_link_key(&addr, &key, key_type);
                    }
                    absent
                })
                .unwrap_or(false);
            if restored {
                tracing::info!("pairing again failed: the dropped link key of {} is stored again", addr_str(&addr));
            }
        }
        result
    }

    /// The HCI status of the failed authentication on the link just tried.
    /// BTstack reports the failed L2CAP channel before the Authentication
    /// Complete reaches our handler, so it may take a moment.
    fn target_auth_status(&self) -> Option<u8> {
        let _ = self.shared.wait(Duration::from_millis(300), false, |s| s.target_auth_status.is_some());
        self.shared.lock().target_auth_status
    }

    /// Waits up to `duration` between connect retries in [`RETRY_BACKOFF_SLICE`]
    /// steps, waking immediately (`Ok(true)`) if `addr` establishes an incoming
    /// Classic ACL link while we pause, or `Err(ConnectFailure::Cancelled)`.
    fn wait_retry_backoff(
        &self,
        addr: [u8; 6],
        duration: Duration,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<bool, ConnectFailure> {
        let deadline = Instant::now() + duration;
        loop {
            if cancelled() {
                return Err(ConnectFailure::Cancelled);
            }
            if self.shared.lock().acl_link_to(&addr).is_some() {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(false);
            }
            match self.shared.wait(left.min(RETRY_BACKOFF_SLICE), true, |s| s.acl_link_to(&addr).is_some()) {
                Wait::Done => return Ok(true),
                Wait::Cancelled => return Err(ConnectFailure::Cancelled),
                Wait::TimedOut => {}
            }
        }
    }

    fn connect_retrying_keys(
        &self,
        addr: [u8; 6],
        cancelled: &dyn Fn() -> bool,
        on_retry: &mut dyn FnMut(u32, u32),
        dropped: &mut Option<([u8; 16], i32)>,
    ) -> Result<RemoteCaps, ConnectFailure> {
        let mut repaired = false;
        let mut collided = false;
        let mut crossed = false;
        let mut role_enforced = false;
        let mut paged_again = false;
        let mut older_key_tried = false;
        // The key that just failed is one an LE pairing derived
        let mut failed_key_from_le = false;
        let mut attempt = 1;
        loop {
            // If an incoming Classic ACL from the device arrived before our
            // first page and left Intel AX200 in Peripheral role while LE HID
            // peripherals (e.g. MX Master 3) are configured, switch to Central
            // or drop & re-page as Central so BLE HID is never locked out.
            if !role_enforced && self.shared.lock().acl_link_to(&addr).is_some() {
                role_enforced = true;
                if !self.ensure_central_role_for_hid(addr, &cancelled)? {
                    continue;
                }
            }
            // A link already up: the one a codec switch kept, which the
            // device may still be closing
            let reused = self.shared.lock().acl_link_to(&addr).is_some();
            let err = match self.connect(addr) {
                Ok(caps) => return Ok(caps),
                Err(e) => e,
            };
            tracing::debug!(
                "connect attempt {attempt}/{CONNECT_ATTEMPTS} to {}: {err:?} (re-paired {repaired})",
                addr_str(&addr)
            );
            if cancelled() {
                return Err(ConnectFailure::Cancelled);
            }
            if err == ConnectFailure::AuthFailed && !repaired {
                let status = self.target_auth_status();
                let collision = status.is_some_and(auth_collision);
                // The stored key encrypted the link: the device took it, and
                // the failure came from the link going down (BTstack drops a
                // link when the device's RFCOMM request reaches the host
                // before the Encryption Change). Pairing again would drop a
                // good key and fail on headphones not in pairing mode.
                let encrypted = self.shared.lock().target_encrypted;
                if (collision || encrypted) && !collided {
                    collided = true;
                    if encrypted {
                        tracing::warn!(
                            "authentication failed (0x{:02X}) after the stored link key encrypted the link: trying again with it",
                            status.unwrap_or(0)
                        );
                    } else {
                        tracing::warn!(
                            "authentication collided with the device's own (0x{:02X}): trying again with the stored link key",
                            status.unwrap_or(0)
                        );
                    }
                    on_retry(attempt + 1, CONNECT_ATTEMPTS);
                    self.drop_acl_link(Duration::from_secs(5));
                    if self.wait_retry_backoff(addr, Duration::from_millis(1000), cancelled)? {
                        role_enforced = false;
                    }
                    continue;
                }
                // Issue #671: an LE pairing replaced the classic key with
                // one derived from it, and the device (OnePlus Buds Pro 4)
                // kept using its older one. That key comes back once
                // before pairing again, which needs pairing mode.
                if !older_key_tried {
                    older_key_tried = true;
                    // JBL Tour Pro 3 agree to a derived key over LE and turn
                    // it down here: remembered, so their next LE pairing
                    // leaves the classic key alone (the store logs it). Not
                    // when the key encrypted the link or the authentication
                    // collided: the device took the key (#602).
                    failed_key_from_le = crate::link_keys::key_turned_down(collision, encrypted)
                        && self
                            .call(Duration::from_secs(2), move |_, s| s.refuse_link_key_from_le(&addr))
                            .unwrap_or(false);
                    // A restored older key (#671) leaves the mark: the
                    // derived key was turned down all the same
                    let restored = self
                        .call(Duration::from_secs(2), move |_, s| s.restore_replaced_link_key(&addr))
                        .unwrap_or(false);
                    if restored {
                        failed_key_from_le = false;
                        tracing::warn!(
                            "authentication failed with the link key an LE pairing gave: trying the older one again"
                        );
                        on_retry(attempt + 1, CONNECT_ATTEMPTS);
                        self.drop_acl_link(Duration::from_secs(5));
                        if self.wait_retry_backoff(addr, Duration::from_millis(1000), cancelled)? {
                            role_enforced = false;
                        }
                        continue;
                    }
                }
                repaired = true;
                tracing::warn!("authentication failed, dropping the stored link key and pairing again");
                tracing::debug!("authentication status {status:02X?}");
                *dropped = self
                    .call(Duration::from_secs(2), move |_, s| {
                        let key = s.link_key(&addr);
                        s.drop_link_key(&addr);
                        key
                    })
                    .flatten();
                if failed_key_from_le {
                    // Not stored again when the pairing fails: the device
                    // does not take it, and with no key it pairs once in
                    // pairing mode
                    *dropped = None;
                }
                on_retry(attempt + 1, CONNECT_ATTEMPTS);
                self.drop_acl_link(Duration::from_secs(5));
                continue;
            }
            if err == ConnectFailure::Refused && reused && !paged_again {
                // Issue #671: after a codec switch kept the link, Sennheiser
                // MOMENTUM headphones ended it as the new connection began
                // (the profiles of the stream before had just closed). A new
                // page a moment later connects.
                paged_again = true;
                tracing::info!("the device ended the link that was already up: connecting again with a new link");
                on_retry(attempt + 1, CONNECT_ATTEMPTS);
                self.drop_acl_link(Duration::from_secs(5));
                if self.wait_retry_backoff(addr, Duration::from_millis(1000), cancelled)? {
                    role_enforced = false;
                }
                continue;
            }
            if err == ConnectFailure::Crossed && !crossed {
                // Headphones that were just turned on page the PC they used
                // last. The controller then refuses our page, and the link
                // of theirs comes up a moment later: connect over that one —
                // UNLESS it left our single-radio adapter in Peripheral role
                // while LE HID mice/keyboards are configured (which blocks
                // Intel AX200's dual-mode LE Central initiator).
                crossed = true;
                let up = self.shared.wait(CROSSED_LINK_TIMEOUT, true, |s| s.acl_link_to(&addr).is_some());
                if up == Wait::Cancelled || cancelled() {
                    return Err(ConnectFailure::Cancelled);
                }
                tracing::info!(
                    "the device was connecting at the same moment: {}",
                    if up == Wait::Done {
                        "checking link role before connecting over its link"
                    } else {
                        "its link did not come up, trying again"
                    }
                );
                if up == Wait::Done && !role_enforced {
                    role_enforced = true;
                    let _ = self.ensure_central_role_for_hid(addr, &cancelled)?;
                }
                continue;
            }
            let transient =
                matches!(err, ConnectFailure::NoAnswer | ConnectFailure::LinkLost | ConnectFailure::Crossed);
            if !transient || attempt >= CONNECT_ATTEMPTS {
                return Err(err);
            }
            tracing::warn!("connection attempt {attempt}/{CONNECT_ATTEMPTS} failed ({err:?}), trying again");
            attempt += 1;
            on_retry(attempt, CONNECT_ATTEMPTS);
            self.drop_acl_link(Duration::from_secs(5));
            // Give both controllers a short bounded settle window, waking
            // immediately if the remote opens an incoming ACL link cleanly.
            if self.wait_retry_backoff(addr, RETRY_BACKOFF, cancelled)? {
                role_enforced = false;
            }
        }
    }

    /// Ensures an existing Classic ACL link to `addr` holds Central (Master)
    /// role whenever LE HID peripherals (e.g. Logitech MX Master 3) are
    /// configured. On Intel AX200 dual-mode firmware, staying Peripheral on an
    /// incoming BR/EDR ACL link (e.g. Qualcomm CSR Marshall Emberton II racing
    /// to reconnect after `BTHUSB` disconnect) blocks the controller's LE
    /// Central whitelist initiator and leaves the BLE mouse dead.
    ///
    /// First requests an LMP Role Switch to Central (`gap_request_role(0)`). If
    /// the peer declines and keeps us Peripheral after `350 ms`, drops the
    /// incoming ACL link, re-arms the LE HID initiator, waits `300 ms` so the
    /// mouse connects unobstructed, and returns `Ok(false)` so the caller pages
    /// outgoing as Central.
    fn ensure_central_role_for_hid(
        &self,
        addr: [u8; 6],
        cancelled: &impl Fn() -> bool,
    ) -> Result<bool, ConnectFailure> {
        let initial = self.call(Duration::from_secs(2), move |app, s| {
            let has_le_hid = !app.setup.hid_engine.borrow().le.is_empty();
            let handle = app.shared.lock().acl_link_to(&addr);
            let central = handle.and_then(|h| s.acl_role_central(h));
            if has_le_hid && central == Some(false) {
                let status = s.gap_request_central_role(&addr);
                tracing::info!(
                    "incoming ACL to {} is Peripheral with LE HID active — requesting Central role (status 0x{status:02x})",
                    addr_str(&addr)
                );
                (true, handle, central)
            } else {
                (false, handle, central)
            }
        });
        let Some((true, Some(handle), Some(false))) = initial else {
            return Ok(true);
        };
        // Wait up to 350 ms for the peer to accept the LMP Role Switch.
        for _ in 0..10 {
            if cancelled() {
                return Err(ConnectFailure::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(35));
            let central = self.call(Duration::from_secs(1), move |_, s| s.acl_role_central(handle)).flatten();
            if central != Some(false) {
                tracing::info!("ACL link to {} switched to Central role — proceeding", addr_str(&addr));
                return Ok(true);
            }
        }
        tracing::info!(
            "peer {} refused Central role switch (still Peripheral, blocks LE HID) — dropping incoming link to re-page as Central",
            addr_str(&addr)
        );
        *self.remote_addr.lock().unwrap_or_else(|e| e.into_inner()) = Some(addr);
        let _ = self.call(Duration::from_secs(1), move |app, _| {
            app.remote_addr = Some(addr);
        });
        self.drop_acl_link(Duration::from_secs(3));
        let _ = self.call(Duration::from_secs(2), |app, s| {
            if let Some(le) = app.le.as_mut() {
                le.run(s, |ctx| ctx.rearm_background_hid());
            }
        });
        // Give MX Master 3 a 300 ms unobstructed LE Central connect window
        // while the speaker re-enters Page Scan.
        for _ in 0..6 {
            if cancelled() {
                return Err(ConnectFailure::Cancelled);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(false)
    }

    /// HCI Disconnect of the ACL link to the last remote, waiting for
    /// Disconnection Complete. A link that came up and then went silent
    /// otherwise stays until the supervision timeout, and the next attempt
    /// would reuse it. Closing the profiles does not end a link either:
    /// BTstack looks for an idle one only once, 10 s after it came up, so
    /// the link of a stream stays and keeps the headphones from going to
    /// another device (issue #270).
    ///
    /// AVRCP and HFP closes sent with the A2DP release are given
    /// [`PROFILE_CLOSE_WAIT`] to be confirmed first: Airoha-based Sony
    /// headphones stopped answering pages, also from phones, after the link
    /// went down 20 ms after those closes (issue #602). The L2CAP channels
    /// closed on the way (RFCOMM's goes after its last DLC) are confirmed
    /// within the same time.
    pub fn drop_acl_link(&self, timeout: Duration) {
        if !self.hci_ready() {
            return;
        }
        let started = Instant::now();
        let closing = self.shared.lock().profiles_closing;
        if closing != 0 {
            let done = self.shared.wait(PROFILE_CLOSE_WAIT, false, |s| s.profiles_closing == 0);
            tracing::debug!(
                "drop ACL: profile closes 0x{closing:02X} {} after {} ms",
                if done == Wait::Done { "confirmed" } else { "not confirmed" },
                started.elapsed().as_millis()
            );
        }
        // BTstack sends the channel closes that follow a confirmed one (the
        // RFCOMM multiplexer's) in the same run loop pass: a job runs after
        // them
        let _ = self.call(Duration::from_secs(2), |_, _| ());
        let open = self.shared.l2cap_closes_open();
        if open != 0 {
            let left = PROFILE_CLOSE_WAIT.saturating_sub(started.elapsed()).max(Duration::from_millis(200));
            let done = self.shared.wait_l2cap_closes(left);
            tracing::debug!(
                "drop ACL: {open} L2CAP close(s) {} after {} ms",
                if done == Wait::Done { "confirmed" } else { "not confirmed" },
                started.elapsed().as_millis()
            );
        }
        self.shared.update(|s| {
            s.acl_down = false;
            s.profiles_closing = 0;
        });
        if self.call(Duration::from_secs(2), |app, s| app.drop_acl(s)) != Some(true) {
            tracing::debug!("drop ACL: no link to drop");
            return;
        }
        if self.shared.wait(timeout, false, |s| s.acl_down) != Wait::Done {
            tracing::warn!("no Disconnection Complete within {} ms", timeout.as_millis());
        }
    }

    /// Closes an AVDTP connection BTstack still knows for `addr`
    fn release_leftover_avdtp(&self, addr: [u8; 6]) {
        self.shared.update(|s| s.released = false);
        let Some(wait) = self.call(Duration::from_secs(2), move |app, s| app.release_leftover(s, addr)).flatten()
        else {
            return;
        };
        tracing::debug!("leftover AVDTP connection to {} released (wait {wait})", addr_str(&addr));
        // An open signaling channel is released asynchronously; one that
        // never opened is freed at once
        if wait && self.shared.wait(DISCONNECT_TIMEOUT, false, |s| s.released) != Wait::Done {
            tracing::warn!("leftover AVDTP release timed out");
        }
        self.call(Duration::from_secs(2), |app, s| app.forget_connection(s));
        self.shared.update(|s| {
            s.connected = false;
            s.streaming = false;
            s.disconnect_occurred = false;
            s.connect_done = None;
            s.stream_done = None;
        });
    }

    /// After a failed or timed-out connect the AVDTP connection may still be
    /// alive inside BTstack, and the next establish would fail with
    /// COMMAND_DISALLOWED. Also the disconnect of a live one.
    fn abort_pending_connection(&self) {
        self.shared.update(|s| s.released = false);
        let wait = self.call(JOB_TIMEOUT, |app, s| app.abort(s)).unwrap_or(false);
        tracing::debug!("abort pending connection: release wait {wait}");
        // A plain wait, not a cancellable one: cleanup must finish even when
        // a user stop latched the cancel
        if wait && self.shared.wait(DISCONNECT_TIMEOUT, false, |s| s.released) != Wait::Done {
            tracing::warn!("AVDTP signaling release timed out");
        }
        // This was never a live stream: the release / HCI disconnect handlers
        // must not make the streaming loop think a connection was lost
        self.call(Duration::from_secs(2), |app, s| app.forget_connection(s));
        self.shared.update(|s| {
            s.connected = false;
            s.streaming = false;
            s.disconnect_occurred = false;
            s.connect_done = None;
            s.stream_done = None;
        });
    }

    /// SET_CONFIGURATION and wait for the stream. Returns the media payload
    /// size to encode for.
    pub fn configure(&self, config: &Configuration) -> Result<u16, ConfigureError> {
        if !self.shared.lock().connected {
            tracing::debug!("configure: not connected");
            return Err(ConfigureError::NotConnected);
        }
        tracing::debug!("configure: {config:?}");
        self.shared.update(|s| s.stream_done = None);
        let c = config.clone();
        match self.call(JOB_TIMEOUT, move |app, s| app.set_config(s, &c)) {
            Some(0) => {}
            r => {
                tracing::warn!("set configuration failed ({r:?})");
                return Err(ConfigureError::Refused);
            }
        }
        if self.shared.wait(STREAM_TIMEOUT, true, |s| s.stream_done.is_some()) != Wait::Done {
            tracing::warn!("stream configuration timed out or cancelled");
            return Err(ConfigureError::NoAnswer);
        }
        let s = self.shared.lock();
        if s.stream_done != Some(true) {
            tracing::debug!("configure: stream not established ({:?})", s.stream_done);
            return Err(ConfigureError::Refused);
        }
        let mtu = s.media_mtu;
        let caps = s.remote_caps.clone();
        drop(s);
        tracing::debug!("configure: stream established, media payload {mtu}");
        self.remember_stream(config, caps);
        Ok(mtu)
    }

    fn remember_stream(&self, config: &Configuration, caps: RemoteCaps) {
        if let Some(addr) = *self.remote_addr.lock().unwrap_or_else(|e| e.into_inner()) {
            *self.last.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(LastStream { addr, config: config.clone(), caps });
        }
    }

    /// AVDTP Start; waits until it is acknowledged
    pub fn start_stream(&self) -> bool {
        if !self.shared.lock().connected {
            tracing::debug!("start stream: not connected");
            return false;
        }
        self.shared.update(|s| s.start_done = None);
        match self.call(JOB_TIMEOUT, |app, s| app.start_stream(s)) {
            Some(0) => {}
            r => {
                tracing::warn!("start stream failed ({r:?})");
                return false;
            }
        }
        if self.shared.wait(STREAM_TIMEOUT, true, |s| s.start_done.is_some()) != Wait::Done {
            tracing::warn!("stream start timed out or cancelled");
            return false;
        }
        let done = self.shared.lock().start_done;
        tracing::debug!("start stream: {done:?}");
        done == Some(true)
    }

    /// AVDTP Suspend, then AVDTP Start once the Suspend is answered
    /// ([`CLOSING_SUSPEND`], as [`BtHost::disconnect`] waits for it): a Start
    /// sent while the Suspend is pending never goes out, BTstack's initiator
    /// has one command in flight. The headphones start their buffer from
    /// scratch. False if either step failed.
    pub fn restart_stream(&self) -> bool {
        if !self.shared.lock().streaming {
            tracing::debug!("restart stream: not streaming");
            return false;
        }
        self.stop_stream();
        if self.shared.wait(PROFILE_CLOSE_WAIT, false, |s| s.profiles_closing & CLOSING_SUSPEND == 0) != Wait::Done {
            tracing::warn!("restart stream: the suspend was not answered");
            return false;
        }
        self.start_stream()
    }

    /// AVDTP Suspend
    pub fn stop_stream(&self) {
        if !self.shared.lock().streaming {
            return;
        }
        tracing::debug!("stop stream: suspending");
        self.call(JOB_TIMEOUT, |app, s| app.pause_stream(s));
        self.shared.update(|s| s.streaming = false);
    }

    /// Opens the HFP audio connection on the current service level
    /// connection (needs [`HostConfig::voice`]). `tx` supplies payload bytes
    /// on the BTstack thread, `rx` receives payloads there, from
    /// [`VoiceEvent::Established`] until [`VoiceEvent::Released`] or
    /// [`BtHost::voice_stop`]. The result of the connection comes as
    /// [`HostEvent::Voice`].
    pub fn voice_start(&self, tx: Box<dyn VoiceTx>, rx: Box<dyn VoiceRx>) -> Result<(), HostError> {
        self.call(JOB_TIMEOUT, move |app, s| {
            let enabled = app.setup.voice;
            let acl = app.hfp_acl;
            app.voice.start(s, enabled, acl, tx, rx)
        })
        .unwrap_or(Err(HostError::NoAnswer))
    }

    /// The best voice codec the next audio connections may use (HFP codec
    /// id: 1 CVSD, 2 mSBC, 3 LC3-SWB; None: Auto, the best both sides
    /// have). One the headphones lack falls back to the next lower one
    /// ([`voice::ag_codecs`]); an audio connection open now keeps its codec.
    pub fn voice_codec(&self, max: Option<u8>) {
        self.call(JOB_TIMEOUT, move |app, s| {
            let (enabled, acl) = (app.setup.voice, app.hfp_acl);
            app.voice.set_max_codec(s, enabled, acl, max)
        });
    }

    /// Turns the A2DP sink tool on ([`sink`]): other devices can find the
    /// PC for `setup.visible`, connect and stream to it; the media packets
    /// go to `setup.media`. The source's state lives in the returned
    /// [`sink::SinkShared`]. None when the stack did not answer.
    pub fn sink_enable(&self, setup: sink::SinkSetup) -> Option<Arc<sink::SinkShared>> {
        self.call(JOB_TIMEOUT, move |app, s| {
            let events = app.events.clone();
            app.sink.enable(s, setup, &events);
            app.sink.shared.clone()
        })
    }

    /// Turns the A2DP sink tool off: a source's connection closes, the
    /// stack offers what it did before
    pub fn sink_disable(&self) {
        self.call(JOB_TIMEOUT, |app, s| app.sink.disable(s, app::CLASS_OF_DEVICE, app::TARGET_FEATURES));
    }

    /// The A2DP sink tool's state
    pub fn sink_state(&self) -> Option<sink::SinkState> {
        self.call(JOB_TIMEOUT, |app, _| app.sink.shared.state())
    }

    /// The stack offers HFP audio ([`HostConfig::voice`])
    pub fn voice_enabled(&self) -> bool {
        self.voice_on
    }

    /// The stack runs the HID host ([`HostConfig::hid`])
    pub fn hid_enabled(&self) -> bool {
        self.hid_on
    }

    /// Where the HID host's input goes: what reached Windows from which
    /// device, and the self-test. None without the HID host.
    pub fn hid_sink(&self) -> Option<Arc<dyn hid_input::sink::InputSink>> {
        self.hid_sink.clone()
    }

    /// What the HID host did so far (counts only)
    pub fn hid_counters(&self) -> &Arc<HidCounters> {
        &self.hid_counters
    }

    /// The keyboards and mice that may connect from now on, classic and LE;
    /// the links of the others are closed (empty lists close all). LE ones
    /// are connected in the background whenever they advertise.
    pub fn hid_set_devices(&self, devices: Vec<[u8; 6]>, le_devices: Vec<LeAddr>) {
        self.post(move |app, s| {
            app.hid.set_devices(s, devices);
            if let Some(le) = app.le.as_mut().filter(|le| le.initialized()) {
                le.run(s, |ctx| ctx.hid_set_le(le_devices));
            }
        });
    }

    /// The stack can connect LE keyboards and mice: its LE core runs, HCI
    /// works and the adapter has LE. False for a while after the start.
    pub fn hid_le_ready(&self) -> bool {
        self.hid_on && self.le_core_ready() && self.le.le_supported.load(Ordering::Acquire)
    }

    /// The adapter turned out to have no Bluetooth LE (known once HCI
    /// works)
    pub fn hid_le_unavailable(&self) -> bool {
        self.hid_on && self.le_core_ready() && !self.le.le_supported.load(Ordering::Acquire)
    }

    /// Connects an LE keyboard or mouse on the list (pairing it first if
    /// needed): in the background, as soon as it advertises; a device that
    /// refused pairing before is tried again. [`HostEvent::Hid`] tells when
    /// it is connected.
    pub fn hid_le_connect(&self, addr: LeAddr) -> Result<(), u8> {
        if !self.le_core_on {
            return Err(btstack_sys::consts::ERROR_CODE_COMMAND_DISALLOWED);
        }
        self.call(JOB_TIMEOUT, move |app, s| match app.le.as_mut().filter(|le| le.initialized()) {
            Some(le) => le.run(s, |ctx| ctx.hid_le_connect(addr)),
            None => Err(btstack_sys::consts::ERROR_CODE_COMMAND_DISALLOWED),
        })
        .unwrap_or(Err(0xFF))
    }

    /// Opens the HID channels to a device on the list (pairing it first if
    /// needed). [`HostEvent::Hid`] tells how it went.
    pub fn hid_connect(&self, addr: [u8; 6]) -> Result<(), u8> {
        self.call(JOB_TIMEOUT, move |app, s| app.hid.connect(s, addr)).unwrap_or(Err(0xFF))
    }

    pub fn hid_disconnect(&self, addr: [u8; 6]) {
        self.post(move |app, s| app.hid.disconnect(s, addr));
    }

    /// The user adds the keyboard or mouse `addr`: until
    /// [`BtHost::hid_pairing_end`], its pairing may show a number the user
    /// types on it ([`HidEvent::Passkey`]). Every other device pairs as
    /// before. Returns the window's generation for hid_pairing_end.
    pub fn hid_pairing_begin(&self, addr: [u8; 6], le: bool) -> u32 {
        let generation = hid::next_pairing_generation();
        if self.hid_on {
            self.post(move |app, s| app.setup.hid_engine.borrow_mut().pairing_begin(s, addr, le, generation));
        }
        generation
    }

    /// Ends the pairing window of `addr` (with `generation`: only that one)
    pub fn hid_pairing_end(&self, addr: [u8; 6], generation: Option<u32>) {
        if self.hid_on {
            self.post(move |app, s| app.setup.hid_engine.borrow_mut().pairing_end(s, Some(&addr), generation));
        }
    }

    /// The keyboards and mice connected now
    pub fn hid_connected(&self) -> Vec<[u8; 6]> {
        self.call(JOB_TIMEOUT, |app, _| app.hid.connected()).unwrap_or_default()
    }

    /// What [`BtHost::voice_start`] would answer now, without opening
    /// anything: Ok when the audio connection can be asked for; Refused
    /// when the controller cannot carry SCO over the transport
    pub fn voice_check(&self) -> Result<(), HostError> {
        self.call(JOB_TIMEOUT, |app, s| app.voice.check(app.setup.voice, app.hfp_acl, s.transport_is_h2()))
            .unwrap_or(Err(HostError::NoAnswer))
    }

    /// Takes over an audio connection the headphones opened themselves
    /// ([`VoiceEvent::Established`] with [`BtHost::voice_start`] answering
    /// Busy): `tx` and `rx` carry it from now on. NotConnected when none is
    /// open, Busy when it already has its `tx` / `rx`, Refused when SCO
    /// cannot flow on it.
    pub fn voice_attach(&self, tx: Box<dyn VoiceTx>, rx: Box<dyn VoiceRx>) -> Result<(), HostError> {
        self.call(JOB_TIMEOUT, move |app, s| app.voice.attach(s, tx, rx)).unwrap_or(Err(HostError::NoAnswer))
    }

    /// Closes the HFP audio connection (if any); `tx` and `rx` are dropped
    /// on the BTstack thread. [`VoiceEvent::Released`] follows (at once
    /// when BTstack refuses the release).
    pub fn voice_stop(&self) -> Result<(), HostError> {
        self.call(JOB_TIMEOUT, |app, s| {
            if let Some(e) = app.voice.stop(s) {
                let _ = app.events.send(e);
            }
        })
        .ok_or(HostError::NoAnswer)
    }

    pub fn disconnect(&self) {
        self.stop_stream();
        // The Suspend is answered before its channels close: they used to
        // close 1 ms after it (issue #602)
        if self.shared.lock().profiles_closing & CLOSING_SUSPEND != 0 {
            let started = Instant::now();
            let done = self.shared.wait(PROFILE_CLOSE_WAIT, false, |s| s.profiles_closing & CLOSING_SUSPEND == 0);
            tracing::debug!(
                "disconnect: suspend {} after {} ms",
                if done == Wait::Done { "answered" } else { "not answered" },
                started.elapsed().as_millis()
            );
        }
        tracing::info!("disconnecting A2DP");
        self.abort_pending_connection();
    }

    /// Drops `addr`'s link key from the running stack and the files (every
    /// adapter's): the device can no longer connect by itself. False when
    /// the stack did not answer.
    pub fn forget_link_key(&self, addr: [u8; 6]) -> bool {
        // Without LE Audio the LE keys derived from the link key go with it
        // (with it they are the LE Audio device's bond, forgotten there)
        let le_keys_too = !self.le_on;
        self.call(Duration::from_secs(2), move |app, s| {
            s.drop_link_key(&addr);
            app.forget_link_key_in_other_files(&addr);
            if le_keys_too {
                s.delete_le_keys_of_classic(&addr);
            }
        })
        .is_some()
    }

    /// Takes the pairing keys of `addr` out of the running stack, the
    /// adapter's own ones only (its link key with `classic`, its LE bonds
    /// with `le`), and hands them back for [`BtHost::restore_pairing`]: the
    /// next connection pairs anew, and if that fails the keys go back. The
    /// other adapters' keys of the device stay (they may still work there).
    /// None when the stack did not answer.
    pub fn take_pairing(&self, addr: [u8; 6], classic: bool, le: bool) -> Option<PairingBackup> {
        self.call(Duration::from_secs(2), move |app, s| {
            let link_key = if classic { s.link_key(&addr) } else { None };
            if link_key.is_some() {
                s.drop_link_key(&addr);
            }
            let le_bonds = if le { s.le_bonds_of(&addr) } else { Vec::new() };
            for b in &le_bonds {
                s.le_delete_bonding(b.identity_addr_type, &b.identity_addr);
            }
            tracing::info!(
                "pairing of {} taken out on this adapter: link key {}, {} LE bond(s)",
                addr_str(&addr),
                if link_key.is_some() { "yes" } else { "none" },
                le_bonds.len()
            );
            PairingBackup { addr, adapter: app.adapter_address(), link_key, le_bonds }
        })
    }

    /// Puts back what [`BtHost::take_pairing`] took, where the device has
    /// no new keys yet (a pairing anew that succeeded stays). How many keys
    /// went back; None when they could not go back now (the stack did not
    /// answer, or it runs another adapter): the caller keeps the backup.
    pub fn restore_pairing(&self, backup: &PairingBackup) -> Option<usize> {
        let backup = backup.clone();
        self.call(Duration::from_secs(2), move |app, s| {
            if backup.adapter.is_some() && app.adapter_address() != backup.adapter {
                tracing::warn!("pairing of {}: another adapter runs now, not put back", addr_str(&backup.addr));
                return None;
            }
            let mut back = 0;
            if let Some((key, key_type)) = backup.link_key
                && s.link_key(&backup.addr).is_none()
            {
                s.store_link_key(&backup.addr, &key, key_type);
                back += 1;
            }
            if s.le_bonds_of(&backup.addr).is_empty() {
                back += backup.le_bonds.iter().filter(|b| s.restore_le_bond(b)).count();
            }
            tracing::info!("pairing of {}: {back} key(s) put back", addr_str(&backup.addr));
            Some(back)
        })
        .flatten()
    }

    /// Drops the LE bond of the identity `addr` (and the SIRK kept with it)
    /// from the running stack, which writes its bonds file. False when no
    /// stack with LE holds the bonds: the caller edits the files
    /// ([`le_bond_file::forget`], [`le_forget_stored_sirk`]).
    pub fn forget_le_bond(&self, addr: [u8; 6]) -> bool {
        self.call(Duration::from_secs(2), move |app, s| {
            if !s.le_initialized() {
                return false;
            }
            let entries: Vec<_> = (0..s.le_device_db_max_count())
                .filter_map(|i| s.le_device_db_info(i))
                .filter(|e| e.addr == addr)
                .collect();
            for e in &entries {
                s.le_delete_bonding(e.addr_type, &e.addr);
            }
            app.forget_le_bond_in_other_files(&addr);
            if let Some(le) = app.le.as_mut().filter(|le| le.initialized()) {
                le.run(s, |ctx| le::modules::csip::forget_stored(ctx, addr));
            }
            true
        })
        .unwrap_or(false)
    }

    /// Drops `addr`'s link key alone from the running stack and its file
    /// (one from an LE pairing, issue #86). False when the stack did not
    /// answer.
    pub fn forget_link_key_only(&self, addr: [u8; 6]) -> bool {
        self.call(Duration::from_secs(2), move |app, s| {
            s.drop_link_key(&addr);
            app.forget_link_key_in_other_files(&addr);
        })
        .is_some()
    }

    /// Stores a link key in the running stack and its file (one taken from
    /// Windows): the device connects with it from then on. False when the
    /// stack did not answer.
    pub fn store_link_key(&self, addr: [u8; 6], key: [u8; 16], key_type: i32) -> bool {
        self.call(Duration::from_secs(2), move |_, s| s.store_link_key(&addr, &key, key_type)).is_some()
    }

    /// The LE keys of the classic device `addr` (derived from its link key,
    /// see [`set_ctkd`]), else why there are none; None when the stack did
    /// not answer
    pub fn le_keys(&self, addr: [u8; 6]) -> Option<Result<LeKeys, CtkdOutcome>> {
        self.call(Duration::from_secs(2), move |_, s| s.le_keys_or_why(&addr))
    }

    /// Adds an LE bond of the classic device `classic` taken from Windows
    /// (see [`le_import`] while LE is off); None when the stack did not
    /// answer
    pub fn add_le_bond(&self, classic: [u8; 6], bond: ImportedLeBond) -> Option<LeBondAdded> {
        self.call(Duration::from_secs(2), move |_, s| s.add_le_bond_of_classic(&classic, &bond))
    }

    /// Adds a standalone BLE peripheral bond (e.g. Logitech MX Master 3 HOGP)
    /// taken from Windows without a Classic BR/EDR mapping.
    pub fn add_standalone_le_bond(&self, bond: ImportedLeBond) -> Option<LeBondAdded> {
        self.call(Duration::from_secs(2), move |_, s| s.add_le_bond_standalone(&bond))
    }

    /// The service records `addr` lists in SDP, asked over the link the
    /// stack has to it (it never connects for this). Answered within
    /// [`sdp_services::DEADLINE`] and a little more.
    pub fn device_services(&self, addr: [u8; 6]) -> Result<Vec<SdpRecord>, ServicesError> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.post(move |app, s| app.sdp_services.start(s, addr, tx));
        match rx.recv_timeout(sdp_services::DEADLINE + Duration::from_secs(2)) {
            Ok(r) => r,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(ServicesError::NoAnswer),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ServicesError::NotConnected),
        }
    }

    /// The name `addr` gives now, asked over the link the stack has to it:
    /// a profile may carry another (issue #237: an old one without it).
    /// None when it does not answer.
    pub fn remote_name(&self, addr: [u8; 6]) -> Option<String> {
        self.shared.update(|s| {
            s.name_done = false;
            s.remote_name = None;
        });
        // Sent directly: a command in flight may hold it back a moment
        let mut sent = false;
        for _ in 0..10 {
            if self.call(JOB_TIMEOUT, move |_, s| s.cmd_remote_name_request(&addr)) == Some(0) {
                sent = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !sent {
            tracing::warn!("remote name request to {} not sent", addr_str(&addr));
            return None;
        }
        if self.shared.wait(NAME_REQUEST_TIMEOUT, true, |s| s.name_done) != Wait::Done {
            tracing::warn!("remote name request to {} timed out", addr_str(&addr));
            self.call(JOB_TIMEOUT, move |_, s| s.cmd_remote_name_request_cancel(&addr));
            let _ = self.shared.wait(NAME_CANCEL_TIMEOUT, false, |s| s.name_done);
            return None;
        }
        self.shared.lock().remote_name.take().filter(|(a, _)| *a == addr).map(|(_, name)| name)
    }

    pub fn is_connected(&self) -> bool {
        self.shared.lock().connected
    }

    pub fn is_streaming(&self) -> bool {
        self.shared.lock().streaming
    }

    /// The headphones ended the last lost connection themselves: turned off
    /// (Remote Device Terminated due to Power Off) or switched away by their
    /// user (Remote User Terminated). Not a link that faded (out of range).
    pub fn lost_to_the_device(&self) -> bool {
        matches!(self.shared.lock().link_lost_reason, 0x13 | 0x15)
    }

    /// The device opened a link to the PC since the last call (resets), as
    /// headphones turned back on do
    pub fn device_came_back(&self, addr: [u8; 6]) -> bool {
        self.link_came_up() == Some(addr)
    }

    /// The device that last opened a link to the PC since the last call
    /// (resets), whichever it is
    pub fn link_came_up(&self) -> Option<[u8; 6]> {
        self.shared.update(|s| std::mem::take(&mut s.acl_up_from))
    }

    /// How long the ACL link to `addr` has been up, if it is
    pub fn link_age(&self, addr: [u8; 6]) -> Option<Duration> {
        self.shared.lock().acl_link_age(&addr)
    }

    /// The device opened an ACL link to the PC itself (turned on, it
    /// connected to the PC), it is still up, and no stream ran on it yet.
    /// Not the link of a stream that just ended. Claims it: true once.
    pub fn take_link_from_device(&self, addr: [u8; 6]) -> bool {
        self.shared
            .update(|s| s.acl_links.iter_mut().find(|(_, a, own)| *a == addr && *own).map(|l| l.2 = false).is_some())
    }

    /// Once per lost connection (resets)
    pub fn check_disconnected(&self) -> bool {
        self.shared.update(|s| std::mem::take(&mut s.disconnect_occurred))
    }

    /// Ends blocking waits (a user stop). Stays in effect for reconnect
    /// attempts until the next user-initiated connect or scan.
    pub fn cancel_pending_waits(&self) {
        self.shared.update(|s| s.cancel = true);
    }

    pub fn media_mtu(&self) -> u16 {
        match self.shared.lock().media_mtu {
            0 => 679,
            m => m,
        }
    }

    pub fn remote_caps(&self) -> RemoteCaps {
        self.shared.lock().remote_caps.clone()
    }

    /// Connects again to the last device and starts the stream. The
    /// configuration is built anew from the capabilities the device lists
    /// now by `rebuild` (its SEIDs or codec settings may have changed, as v1
    /// read them afresh); None from it: the device no longer offers the
    /// stream.
    pub fn reconnect(
        &self,
        rebuild: &dyn Fn(&RemoteCaps) -> Option<Configuration>,
    ) -> Result<Reconnected, ReconnectError> {
        let Some((addr, config, caps)) = self
            .last
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|l| (l.addr, l.config.clone(), l.caps.clone()))
        else {
            tracing::warn!("cannot reconnect: no earlier stream");
            return Err(ReconnectError::Failed);
        };
        if !self.hci_ready() || self.stalled() {
            tracing::warn!("cannot reconnect: the Bluetooth adapter stopped working");
            return Err(ReconnectError::Failed);
        }
        // The cancel of a user stop stays latched across reconnect attempts:
        // a stop arriving between attempts must not be swallowed
        if self.shared.lock().cancel {
            tracing::info!("reconnect aborted (cancel requested)");
            return Err(ReconnectError::Failed);
        }
        match self.a2dp_from_device(addr) {
            Some(DeviceA2dp::Caps(remote)) => {
                tracing::info!("{} connected A2DP itself, starting the stream on it", addr_str(&addr));
                self.shared.update(|s| {
                    s.disconnect_occurred = false;
                    s.stream_done = None;
                    s.start_done = None;
                    s.last_connect_failure = None;
                });
                return self.configure_and_start(remote, &config, rebuild);
            }
            Some(DeviceA2dp::Stream(configured)) => {
                if let Some(r) = self.start_device_stream(addr, caps, &configured, rebuild) {
                    return r;
                }
            }
            None => {}
        }
        self.shared.update(|s| {
            s.connected = false;
            s.streaming = false;
            s.remote_caps = Default::default();
            s.disconnect_occurred = false;
            s.connect_done = None;
            s.stream_done = None;
            s.start_done = None;
            s.last_connect_failure = None;
        });
        tracing::info!("reconnecting to {}", addr_str(&addr));
        tracing::debug!("reconnect: previous configuration {config:?}");
        let remote = match self.establish_again(addr) {
            Ok(remote) => remote,
            // Issue #775: on the link headphones turned back on opened, every
            // authentication of ours collided with theirs (EDIFIER W830NB,
            // 0x2A three times). A link of our own, as Connect opens, works.
            Err(ConnectFailure::AuthFailed) if let Some(status) = self.auth_collided() => {
                tracing::warn!(
                    "the device's authentication collided with ours (0x{status:02X}): reconnecting over a new link"
                );
                self.drop_acl_link(Duration::from_secs(5));
                for _ in 0..10 {
                    if self.shared.lock().cancel {
                        return Err(ReconnectError::Failed);
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
                match self.establish_again(addr) {
                    Ok(remote) => remote,
                    Err(_) => {
                        tracing::warn!("reconnection failed");
                        return Err(ReconnectError::Failed);
                    }
                }
            }
            Err(_) => {
                tracing::warn!("reconnection failed");
                return Err(ReconnectError::Failed);
            }
        };
        self.configure_and_start(remote, &config, rebuild)
    }

    /// The A2DP connection of a reconnect, over the link to `addr` that is up
    /// or a new one
    fn establish_again(&self, addr: [u8; 6]) -> Result<RemoteCaps, ConnectFailure> {
        self.shared.update(|s| {
            s.target_acl_handle = s.acl_link_to(&addr);
            s.target_acl_down_reason = 0;
            s.target_auth_status = None;
            s.target_encrypted = false;
        });
        self.release_leftover_avdtp(addr);
        self.establish_and_wait(addr)
    }

    /// The failed authentication on the link just tried collided with one
    /// the device started (Command Disallowed, LMP transaction collision):
    /// the link key is fine. Its HCI status, None for any other failure.
    fn auth_collided(&self) -> Option<u8> {
        self.target_auth_status().filter(|&s| auth_collision(s))
    }

    /// An A2DP connection the device opened itself, as headphones turned
    /// back on may do: closing it to open our own makes them announce a
    /// disconnect (issue #270). BTstack first gives the device a moment to
    /// configure the stream; when it does, BTstack discovers no
    /// capabilities. None without such a connection, or when neither comes.
    fn a2dp_from_device(&self, addr: [u8; 6]) -> Option<DeviceA2dp> {
        if self.call(Duration::from_secs(2), move |app, s| app.has_a2dp_from_device(s, addr)) != Some(true) {
            return None;
        }
        let opened = |s: &shared::State| s.stream_done == Some(true) && s.stream_config.is_some();
        if self.shared.wait(DEVICE_A2DP_TIMEOUT, true, |s| s.connected || opened(s)) != Wait::Done {
            tracing::debug!("the A2DP connection of {} reported no capabilities", addr_str(&addr));
            return None;
        }
        let s = self.shared.lock();
        if s.connected {
            Some(DeviceA2dp::Caps(s.remote_caps.clone()))
        } else {
            s.stream_config.clone().map(DeviceA2dp::Stream)
        }
    }

    /// Streams on the stream the device configured and opened itself, when
    /// it is the one we would set up: the capabilities of the last stream
    /// stand in for the ones not discovered. None: it is not, and the
    /// connection is replaced by ours.
    fn start_device_stream(
        &self,
        addr: [u8; 6],
        remote: RemoteCaps,
        configured: &(u8, Option<Vec<u8>>),
        rebuild: &dyn Fn(&RemoteCaps) -> Option<Configuration>,
    ) -> Option<Result<Reconnected, ReconnectError>> {
        let config = rebuild(&remote)?;
        let c = config.clone();
        let theirs = configured.clone();
        if self.call(Duration::from_secs(2), move |app, _| app.adopt_device_stream(&c, &theirs)) != Some(true) {
            tracing::info!(
                "{} configured the stream itself (local SEID {}, {:02X?}), not as {} would be: replacing it",
                addr_str(&addr),
                configured.0,
                configured.1.as_deref().unwrap_or_default(),
                config.kind.name()
            );
            return None;
        }
        tracing::info!("{} opened the stream itself, starting {} on it", addr_str(&addr), config.kind.name());
        self.shared.update(|s| {
            s.remote_caps = remote.clone();
            s.connected = true;
            s.disconnect_occurred = false;
            s.start_done = None;
            s.last_connect_failure = None;
        });
        let mtu = self.media_mtu();
        self.remember_stream(&config, remote.clone());
        if !self.start_stream() {
            tracing::warn!("reconnect: stream start failed");
            self.disconnect();
            return Some(Err(ReconnectError::Failed));
        }
        tracing::info!("reconnected and streaming (mtu {mtu})");
        Some(Ok(Reconnected { remote, config, mtu }))
    }

    /// The stream of a connection just (re)established, with a configuration
    /// built from the capabilities it reported: what [`BtHost::reconnect`]
    /// does after connecting, for a caller that connected with
    /// [`BtHost::connect`] (a new stack)
    pub fn configure_and_start(
        &self,
        remote: RemoteCaps,
        before: &Configuration,
        rebuild: &dyn Fn(&RemoteCaps) -> Option<Configuration>,
    ) -> Result<Reconnected, ReconnectError> {
        let Some(config) = rebuild(&remote) else {
            tracing::warn!("reconnect: the device no longer offers {}", before.kind.name());
            self.disconnect();
            return Err(ReconnectError::CodecGone);
        };
        if config != *before {
            tracing::info!("reconnect: the device's capabilities changed: {before:?} -> {config:?}");
        }
        let mtu = match self.configure(&config) {
            Ok(m) => m,
            Err(_) => {
                tracing::warn!("reconnect: codec configuration failed");
                self.disconnect();
                return Err(ReconnectError::Failed);
            }
        };
        if !self.start_stream() {
            tracing::warn!("reconnect: stream start failed");
            self.disconnect();
            return Err(ReconnectError::Failed);
        }
        tracing::info!("reconnected and streaming (mtu {mtu})");
        Ok(Reconnected { remote, config, mtu })
    }

    // ---- volume, buttons, AFH ----

    /// Headphone volume over AVRCP absolute volume (0..127): the last value
    /// they reported, None while unknown
    pub fn remote_volume(&self) -> Option<u8> {
        u8::try_from(self.controls.volume.load(Ordering::Acquire)).ok()
    }

    /// Monotonic counter incremented on each hardware-originated AVRCP
    /// `NOTIFICATION_VOLUME_CHANGED` event from the connected headphones/speaker.
    pub fn remote_volume_change_seq(&self) -> u64 {
        self.controls.remote_volume_seq.load(Ordering::Acquire)
    }

    /// For the encode thread: true while the headphones' volume is 0 (sent
    /// or reported). Many headphones still play faintly at absolute volume
    /// 0, so the audio is silenced there too (issue #86).
    pub fn volume_is_zero(&self) -> impl Fn() -> bool + Send + 'static {
        let controls = self.controls.clone();
        move || controls.volume.load(Ordering::Acquire) == 0
    }

    /// Sets the headphones' volume; while one request is in flight, newer
    /// values replace the queued one
    pub fn request_volume(&self, volume: u8) {
        tracing::debug!("volume request: {volume}");
        self.controls.volume_request.store(volume.min(127) as i32, Ordering::Release);
        self.post(move |app, s| {
            app.sync_speaker_gain(s, Some(volume));
            app.send_pending_volume(s)
        });
    }

    /// Volume to set as soon as AVRCP connects, before any audio (None: keep
    /// the headphones' own). Follows the headphones' volume when the link
    /// drops, so a reconnect restores the last one.
    pub fn set_restore_volume(&self, volume: Option<u8>) {
        tracing::debug!("restore volume: {volume:?}");
        self.controls.restore_volume.store(volume.map_or(-1, |v| v.min(127) as i32), Ordering::Release);
    }

    pub fn restore_volume(&self) -> Option<u8> {
        u8::try_from(self.controls.restore_volume.load(Ordering::Acquire)).ok()
    }

    /// Headphone buttons as media keys ([`HostEvent::MediaKey`]), default on
    pub fn set_media_keys(&self, enabled: bool) {
        tracing::debug!("media keys: {enabled}");
        self.controls.media_keys.store(enabled, Ordering::Release);
    }

    /// AFH policy: "auto", "off", Wi-Fi channels such as "6,11" or
    /// "blend-mild" / "-medium" / "-strong" (experimental); takes
    /// effect within seconds, also on a running link
    pub fn set_afh_policy(&self, policy: &str) {
        let mut p = self.controls.afh_policy.lock().unwrap_or_else(|e| e.into_inner());
        if *p != policy {
            tracing::debug!("AFH policy: {:?} -> {policy:?}", *p);
            *p = policy.to_string();
            self.controls.afh_version.fetch_add(1, Ordering::AcqRel);
        }
    }

    /// Upper limit of the media payload (clamped to the valid range); applies
    /// to streams established afterwards
    pub fn set_media_payload_limit(&self, limit: u16) {
        tracing::debug!("media payload limit: {limit} (clamped {})", media::clamp_media_payload_limit(limit as u32));
        self.controls
            .media_payload_limit
            .store(media::clamp_media_payload_limit(limit as u32) as u32, Ordering::Release);
    }

    pub fn is_tcp(&self) -> bool {
        self.tcp
    }

    /// Powers HCI off (releasing the adapter, also while it is still
    /// initializing) and stops the BTstack thread. Afterwards every call
    /// fails; a new stack needs a new BtHost.
    pub fn shutdown(&self) {
        self.stop_thread(false);
    }

    /// Shutdown for an adapter that went away as expected (the PC is going
    /// to sleep): no HCI power off, which cannot reach it any more, and a
    /// thread still closing the device is left to end on its own (after
    /// resume) without an error
    pub fn shutdown_lost(&self) {
        self.stop_thread(true);
    }

    fn stop_thread(&self, lost: bool) {
        let Some(thread) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        if lost {
            tracing::info!("the Bluetooth adapter went away, closing it without HCI power off");
        } else {
            self.power_off();
        }
        self.remote.request_exit();
        // The run loop deinitializes BTstack and closes the transport. The
        // wait counts steps, not the clock: Windows' clock goes on in sleep,
        // and the PC may sleep right in this wait
        let mut steps = 0;
        while !thread.is_finished() && steps < THREAD_END_STEPS {
            std::thread::sleep(THREAD_END_STEP);
            steps += 1;
        }
        if thread.is_finished() {
            let _ = thread.join();
        } else if lost {
            tracing::info!("the BTstack thread is still closing the Bluetooth adapter");
        } else {
            tracing::error!("the BTstack thread did not end");
        }
        self.shared.update(|s| {
            s.hci_ready = false;
            s.connected = false;
            s.streaming = false;
        });
        tracing::info!("BTstack shut down");
    }

    fn power_off(&self) {
        tracing::info!("powering off HCI");
        self.shared.update(|s| s.hci_off = false);
        let dispatched = self.call(Duration::from_secs(3), |_, s| {
            if s.hci_initialized() && s.hci_state() != btstack_sys::HciState::Off {
                s.power_off();
                true
            } else {
                false
            }
        });
        match dispatched {
            Some(true) => {
                if self.shared.wait(Duration::from_secs(5), false, |s| s.hci_off) == Wait::Done {
                    tracing::info!("HCI powered off");
                } else {
                    tracing::warn!("HCI power off timed out");
                }
            }
            Some(false) => tracing::debug!("power off: HCI not on, nothing to do"),
            None => tracing::warn!("the run loop did not take the power off request"),
        }
    }
}

impl Drop for BtHost {
    fn drop(&mut self) {
        self.stop_thread(false);
    }
}

#[cfg(test)]
mod local_name_tests {
    use super::local_name;

    #[test]
    fn the_computer_name_with_the_app_beside_it() {
        assert_eq!(local_name("Taro-PC"), "Taro-PC (BlueCaster)");
        assert_eq!(local_name("  "), "BlueCaster");
        assert_eq!(local_name("太郎のPC"), "太郎のPC (BlueCaster)");
    }

    #[test]
    fn at_most_248_bytes_cut_on_a_character() {
        let long = "あ".repeat(100); // 300 bytes
        let name = local_name(&long);
        assert!(name.len() <= 248, "{}", name.len());
        assert!(name.ends_with(" (BlueCaster)"));
        assert!(name.starts_with("あああ"));
    }
}

#[cfg(test)]
mod pairing_backup_tests {
    use super::*;

    #[test]
    fn a_backup_reads_back_from_its_line() {
        let bond = ImportedLeBond {
            identity_addr_type: 1,
            identity_addr: [1, 2, 3, 4, 5, 6],
            irk: [0x11; 16],
            ltk: [0x22; 16],
            key_size: 16,
            ediv: 0xBEEF,
            rand: [0x33; 8],
            authenticated: true,
            secure_connection: false,
        };
        let backup = PairingBackup {
            addr: [1, 2, 3, 4, 5, 6],
            adapter: Some([0xA1; 6]),
            link_key: Some(([0x44; 16], 7)),
            le_bonds: vec![bond, ImportedLeBond { secure_connection: true, ..bond }],
        };
        let read = PairingBackup::from_line(&backup.to_line()).unwrap();
        assert_eq!((read.addr, read.adapter, read.link_key), (backup.addr, backup.adapter, backup.link_key));
        assert_eq!(read.le_bonds, backup.le_bonds);
        // A link key alone, the adapter not known
        let alone = PairingBackup::of_link_key([9; 6], None, [8; 16], 4);
        let read = PairingBackup::from_line(&alone.to_line()).unwrap();
        assert_eq!((read.adapter, read.link_key, read.le_bonds.len()), (None, Some(([8; 16], 4)), 0));
        for bad in ["", "010203040506", "010203040506 - K 44", "010203040506 - X"] {
            assert!(PairingBackup::from_line(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn handover_page_timeout_and_retry_cadence_fit_within_budget() {
        let page_timeout = Duration::from_micros(u64::from(app::HCI_PAGE_TIMEOUT_SLOTS) * 625);
        assert_eq!(page_timeout, Duration::from_millis(3840));
        assert!(CONNECT_TIMEOUT > page_timeout + CONFIG_STALL);
        // Two full page timeouts + backoffs still leave plenty of room for Attempt 3 inside 12 s.
        let two_retries = page_timeout * 2 + RETRY_BACKOFF * 2;
        assert!(two_retries < Duration::from_millis(9_000), "two retries took {two_retries:?}");
    }

    #[test]
    fn shared_retry_backoff_wakes_immediately_on_incoming_acl() {
        let shared = Arc::new(Shared::default());
        let addr = [0x68, 0x59, 0x32, 0x2A, 0x21, 0xCB];
        let shared_tx = Arc::clone(&shared);
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            shared_tx.update(|s| {
                s.acl_links.push((0x0200, addr, true));
            });
        });
        let started = Instant::now();
        let w = shared.wait(Duration::from_millis(1_000), true, |s| s.acl_link_to(&addr).is_some());
        let elapsed = started.elapsed();
        t.join().unwrap();
        assert_eq!(w, Wait::Done);
        assert!(elapsed < Duration::from_millis(500), "backoff waited too long: {elapsed:?}");
    }
}
