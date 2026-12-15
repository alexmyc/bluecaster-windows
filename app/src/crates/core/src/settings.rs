//! settings.json, read and written in v1's format. Keys v2 does not know are
//! kept (written back as they were), so going back to v1 loses nothing.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use bt_host::media::{MEDIA_PAYLOAD_LIMIT_DEFAULT, clamp_media_payload_limit};

/// settings.json's format: 1 is v1's (which wrote no schema_version), 2 is
/// v2's, 3 has LE Audio on by default, 4 remembers each device's volume by
/// default, 5 has one Auto-select for every device, 6 one Windows Volume
/// Sync, media keys and remember volume for every device, 7 has what
/// forgetting a device left behind gone, 8 the folder's sub folders (3.0.0;
/// see migrate.rs), 9 Both for everyone (LE Audio out of developer mode,
/// the Bluetooth mode removed)
pub const SCHEMA_VERSION: u32 = 10;
/// The first schema_version v2 wrote: a lower one is v1's folder
pub const FIRST_V2_SCHEMA: u32 = 2;

fn v1_schema() -> u32 {
    1
}
/// The languages of app/lang
pub const LANGUAGES: [&str; 12] = ["en", "ja", "de", "fr", "es", "ko", "zh-CN", "zh-TW", "uk", "ru", "tr", "pt-BR"];

/// One of LANGUAGES for a BCP 47 name ("ja-JP", "zh-Hant-HK", "it-IT"):
/// None when the app has no strings for it
pub fn app_language_for(tag: &str) -> Option<&'static str> {
    let tag = tag.trim().to_ascii_lowercase().replace('_', "-");
    let mut parts = tag.split('-');
    let primary = parts.next().unwrap_or_default();
    if primary == "zh" {
        // Traditional script, or a region that writes it, unless the script
        // says otherwise
        let rest: Vec<&str> = parts.collect();
        let traditional = if rest.contains(&"hant") {
            true
        } else if rest.contains(&"hans") {
            false
        } else {
            rest.iter().any(|r| matches!(*r, "tw" | "hk" | "mo"))
        };
        return Some(if traditional { "zh-TW" } else { "zh-CN" });
    }
    if primary == "pt" {
        // The only Portuguese the app has, for every region
        return Some("pt-BR");
    }
    LANGUAGES.iter().copied().find(|l| *l == primary)
}

/// A new settings file's language: the one chosen in the installer, else
/// the first of the user's Windows display languages the app has, else
/// English (v1's installer wrote the setup's language into settings.json;
/// the display languages also cover the portable copy)
fn default_language() -> String {
    let mut tags: Vec<String> = win_sys::locale::setup_language().into_iter().collect();
    tags.extend(win_sys::locale::preferred_ui_languages());
    pick_language(&tags).into()
}

fn pick_language(tags: &[String]) -> &'static str {
    tags.iter().find_map(|t| app_language_for(t)).unwrap_or("en")
}
fn default_device_order() -> String {
    "name".into()
}

fn default_theme() -> String {
    "system".into()
}
fn default_battery_low() -> u8 {
    20
}
fn default_true() -> bool {
    true
}
fn default_afh() -> String {
    "auto".into()
}
/// A pre-release build ("2.0.2-beta.5") offers pre-releases by default: its
/// user is on the beta channel already
fn default_prereleases() -> bool {
    is_prerelease(env!("CARGO_PKG_VERSION"))
}
fn is_prerelease(version: &str) -> bool {
    version.contains('-')
}
/// An alpha build ("3.0.0-beta.2.alpha.1") offers alphas by default
/// (developer mode on)
fn default_alphas() -> bool {
    crate::update::is_alpha(env!("CARGO_PKG_VERSION"))
}

/// The shared radio's peripherals: Windows' connections go to these, at
/// most this many listed
pub const SHARED_RADIO_MAX_PEERS: usize = 8;

/// A peripheral of the shared radio's list (Adapter > Share with Windows)
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SharedPeer {
    /// "XX:XX:XX:XX:XX:XX"
    pub address: String,
    /// As it advertised when it was added (may be empty)
    #[serde(default)]
    pub name: String,
}

/// Both modes: a device's choices ([`Settings::device_modes`])
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct DeviceModes {
    /// The mode it connects in first: [`LE_MODE_CLASSIC`] or [`LE_MODE_LE`]
    /// ("": LE Audio)
    #[serde(skip_serializing_if = "String::is_empty")]
    pub default: String,
    /// Classic not used: neither first nor as the fallback
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub classic_off: bool,
    /// LE Audio not used
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub le_off: bool,
    /// Codec keys Home's codec list leaves out ("sbc", "aac", "lc3_ll",
    /// ...); Auto and the fallback still take them
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub codecs_off: Vec<String>,
    /// All of the device's playback EQs off (both sides', the call codecs'
    /// own), their settings kept
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub eq_off: bool,
}

impl DeviceModes {
    /// The side is used (`le`: LE Audio, else classic)
    pub fn side_on(&self, le: bool) -> bool {
        if le { !self.le_off } else { !self.classic_off }
    }

    /// The side it connects in first, the other one off or not: LE Audio
    /// unless classic is chosen, or LE Audio is off
    pub fn first_le(&self) -> bool {
        if self.le_off {
            return false;
        }
        if self.classic_off {
            return true;
        }
        self.default != LE_MODE_CLASSIC
    }
}

/// [`Settings::le_mode`]: classic devices only
pub const LE_MODE_CLASSIC: &str = "classic";
/// [`Settings::le_mode`]: LE Audio when available
pub const LE_MODE_LE: &str = "le";
/// [`Settings::le_mode`]: both, one entry per device
pub const LE_MODE_BOTH: &str = "both";

/// The mode `le_mode` names, else the one `le_audio_experimental` meant
pub fn le_mode_of(le_mode: &str, le_audio_experimental: bool) -> &'static str {
    match le_mode {
        LE_MODE_CLASSIC => LE_MODE_CLASSIC,
        LE_MODE_LE => LE_MODE_LE,
        LE_MODE_BOTH => LE_MODE_BOTH,
        _ if le_audio_experimental => LE_MODE_LE,
        _ => LE_MODE_CLASSIC,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// Missing in v1's files
    #[serde(default = "v1_schema")]
    pub schema_version: u32,
    #[serde(default = "default_language")]
    pub language: String,
    #[serde(default = "default_theme")]
    pub theme: String,

    pub start_with_windows: bool,
    pub start_minimized: bool,
    #[serde(default = "default_true")]
    pub minimize_to_tray: bool,
    /// A click on the tray icon opens the main window instead of the tray
    /// flyout (issue #86; off by default)
    pub tray_click_opens_window: bool,
    /// The flyout opens above Windows 11's Quick Settings, along with them,
    /// and a click on the tray icon opens the main window (off by default)
    pub flyout_with_quick_settings: bool,
    /// The order of the saved devices on Home, in the side list and in
    /// Audio Devices: "name" (by name, the default) or "added"
    #[serde(default = "default_device_order")]
    pub device_order: String,
    /// A notification when a device connects (issue #86): its name, codec,
    /// what the codec runs with and the battery. On by default.
    #[serde(default = "default_true")]
    pub notify_connected: bool,
    /// The low-battery notification: below this level (percent; 20, 10
    /// or 5), 0: never (issue #86)
    #[serde(default = "default_battery_low")]
    pub battery_low_percent: u8,
    /// The system-wide key that restarts the A2DP stream (stream.resync),
    /// as "ctrl+alt+r"; empty: none (the default)
    #[serde(default)]
    pub resync_hotkey: String,
    /// The first-run setup was finished or skipped (issue #86): the window
    /// opens it by itself only before that, not each time no device is
    /// saved. A file written before this key is a folder in use already:
    /// true; a new folder starts with false.
    #[serde(default = "default_true")]
    pub setup_done: bool,

    #[serde(default = "default_true")]
    pub check_updates_on_startup: bool,
    /// ISO date of the last automatic check
    pub last_update_check: String,
    /// Also offer releases marked as pre-release on GitHub (beta channel);
    /// on by default in a pre-release build
    #[serde(default = "default_prereleases")]
    pub include_prereleases: bool,
    /// Developer > also offer alphas (in force only while debug_mode is
    /// on); on by default in an alpha build
    #[serde(default = "default_alphas")]
    pub include_alphas: bool,

    /// The headphones' buttons act as Windows media keys (every device)
    #[serde(default = "default_true")]
    pub media_keys: bool,
    /// A session whose device went away connects it again by itself, and
    /// takes it when it comes back. Off: the session ends and the adapter is
    /// released, so headphones turned off can go to a phone instead.
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,
    /// No VB-Cable when last looked: once it is there, it is taken into use
    /// one time (issue #86; the core's watch_cables)
    pub awaiting_vb_cable: bool,
    /// No Hi-Fi Cable when last looked: once it is there, it is taken into
    /// use one time (issue #86; the core's watch_cables)
    #[serde(default)]
    pub awaiting_hifi_cable: bool,
    /// The suggestion to install VB-CABLE was closed
    #[serde(default)]
    pub vb_cable_note_hidden: bool,
    /// The suggestion to get the Hi-Fi Cable was closed
    #[serde(default)]
    pub hifi_cable_note_hidden: bool,
    /// The virtual cables' dialog was opened by itself once after an update
    /// (issue #86). A new folder goes through the setup, which shows the
    /// cables: true; a file written before this key: false.
    #[serde(default)]
    pub cables_dialog_shown: bool,
    /// The warning before options the device does not list are unlocked was
    /// accepted once: it is not asked again for any device or codec (issue #86)
    #[serde(default)]
    pub unlisted_options_warned: bool,
    /// Each device's volume (address -> AVRCP volume 0..127), set again when
    /// it connects (issue #86: one device's volume must not carry over to
    /// another)
    pub saved_volumes: BTreeMap<String, i32>,
    /// Before schema 6: per-device overrides of media_keys and of remembering
    /// the volume. The first is one setting for every device now, the second
    /// always on (issue #86); read (and ignored), not written.
    #[serde(skip_serializing)]
    pub device_options: Option<serde_json::Value>,
    /// Windows Volume Sync for every device (issue #86; each profile had its
    /// own before schema 6): on, the audio device's volume and the captured
    /// device's Windows volume follow each other (a profile can still follow
    /// another device, set in developer mode); off for every stream
    #[serde(default = "default_true")]
    pub volume_sync: bool,
    /// The default output device is muted while streaming, while debug_mode
    /// is on too (issues #86, #223). A key of its own: the `mute_output` of
    /// earlier versions was on by default.
    #[serde(rename = "output_mute")]
    pub mute_output: bool,
    /// Developer > "Volume Mixer" (off by default, issue #86): the mixer
    /// screen, the flyout's app list and the output mute above are there
    /// only with this on as well as debug_mode
    pub volume_mixer: bool,
    /// Developer > "Show every audio device" (off by default, issue #86):
    /// the Output and Input Source lists offer every output, the 16-channel
    /// cable and the other side's cable too (only with debug_mode on)
    pub all_audio_devices: bool,
    /// 3.0.5-beta.11's one crossfeed for every device (issue #699): read
    /// once into each profile by [`crate::migrate::prepare`], not written
    #[serde(rename = "crossfeed", skip_serializing)]
    pub legacy_crossfeed: ipc::Crossfeed,
    /// Developer > "Keyboard and mouse through BlueCaster" (experimental,
    /// dangerous; issue #413): in force only with debug_mode on
    /// ([`Settings::hid_host`]). Only crate::hid's confirmation turns it on.
    pub hid_host: bool,

    pub debug_mode: bool,
    /// Adapter > Share with Windows (experimental, developer mode): on, and
    /// with an adapter and peripherals, the next stack runs the shared
    /// radio. Kept while developer mode is off, which turns sharing off.
    pub shared_radio_enabled: bool,
    /// The WinUSB adapter ("VID:PID") classic audio shares with Windows
    pub shared_radio_adapter: String,
    /// The LE peripherals Windows may connect to on the shared adapter
    pub shared_radio_peers: Vec<SharedPeer>,
    /// Developer mode: overrides of the codec and media path (in force only
    /// while debug_mode is on)
    pub dev_overrides: codec::dev::DevOverrides,
    /// Developer mode: when each vendor's own protocol is used, and its
    /// options, by vendor id (in force only while debug_mode is on)
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub dev_vendors: crate::vendor::Overrides,
    /// Developer mode: how the core logs (in force only while debug_mode is
    /// on; otherwise [`DevLog::default`])
    pub dev_log: DevLog,
    /// Developer > Debug: experiments for one adapter's transport (in force
    /// only while debug_mode is on)
    #[serde(default, skip_serializing_if = "DevDebug::is_default")]
    pub dev_debug: DevDebug,
    /// Developer > Features: the experimental features developer mode shows
    /// and runs (each only while debug_mode is on)
    pub dev_features: ipc::DevFeatures,

    /// Realtek chip for the firmware download: 0 = auto; a Realtek PID for
    /// OEM adapters whose VID is not Realtek's
    pub bt_chip_pid: u16,
    /// Firmware stem for chips not in the chip table (e.g. "rtl8761bu")
    pub bt_chip_fw_stem: String,
    /// A Realtek chip loads the firmware folder's files even where Realtek's
    /// Windows driver on this PC has its firmware, which is loaded by
    /// default (issue #86; adapter::configure)
    pub realtek_custom_firmware: bool,
    /// The adapter to use when several are on WinUSB: its Windows device
    /// instance ID, opened first (adapter::configure); empty: automatic
    /// (the first one found)
    pub adapter_id: String,
    /// The adapter Auracast broadcasts go on (developer mode), its instance
    /// ID: Bluetooth restarts on it for a broadcast and back on
    /// `adapter_id` for the next scan or connection; empty: the same as
    /// everything else
    pub auracast_adapter_id: String,
    /// Adapters > "Hide devices that are not Bluetooth adapters" (on by
    /// default): the adapter list leaves out USB devices that only look
    /// like one (a dock's Billboard Device on WinUSB, a chip's debug
    /// interface with its own driver); off, the looser rules of before
    /// show them too, in case an adapter is left out (adapter::scan)
    pub adapter_filter: bool,

    /// AFH host channel classification: "auto", "off" or Wi-Fi channels "6,11"
    #[serde(default = "default_afh")]
    pub afh: String,

    /// Peer receiver test: measuring receiver, host[:port] or "auto"
    pub remote_sink: String,

    pub last_profile: String,

    /// LE Audio: BTstack starts with LE (SM, GATT, ISO) and LE Audio
    /// profiles can stream. Kept in step with `le_mode` (on unless
    /// "classic"); new settings have Both (schema 9).
    // Absent: off and "", as before schema 9 (new settings: Both)
    #[serde(default)]
    pub le_audio_experimental: bool,
    /// Adapters > the Bluetooth mode of audio devices (experimental, with
    /// LE Audio): "classic" | "le" (LE Audio when available, the device's
    /// LE side only) | "both" (one entry for both sides, a default mode and
    /// the other as a fallback). "": from `le_audio_experimental` (on: "le").
    /// Saved with `le_audio_experimental` kept in step (on unless "classic").
    #[serde(default)]
    pub le_mode: String,
    /// Both modes (`le_mode` "both"): each device's choices, by its address
    /// in capitals; absent: LE Audio first, both modes and every codec used
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub device_modes: BTreeMap<String, DeviceModes>,
    /// The user's own names of adapters: by the adapter's address in
    /// capitals, or its Windows instance ID while the address is unknown
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub adapter_labels: BTreeMap<String, String>,
    /// Hearing aids (ASHA, a proof of concept): BTstack starts with
    /// Bluetooth LE for them, with or without LE Audio. Adapters > "Use
    /// hearing aids" (discussion #584); off for new settings.
    pub hearing_aids: bool,
    /// Before 2.0.1: GMAP low latency for every LE Audio profile. Now a
    /// profile option (`le_low_latency`); kept only so the file round-trips.
    pub le_audio_low_latency: bool,

    /// Codecs > "Auto-select the codec with the highest quality", for every
    /// device (issue #86; each device had its own before schema 5): on,
    /// every profile streams as Auto with Auto's defaults; off, each one
    /// with the codec chosen for it (a profile with none chosen, "auto",
    /// still as Auto). LE Audio profiles (LC3) are not affected.
    pub auto_codec: bool,

    // `auto_order` (2.0.2 betas: Codecs > Auto's order, for every device)
    // is no longer read: each device has its own order now (the profile's
    // `codec_order`, issue #86 round 8). A file that has it keeps it in
    // `other`.
    /// Before v1.1 the max media packet size was a setting; it now seeds
    /// profiles saved without one. Read, not written.
    #[serde(skip_serializing)]
    pub max_media_payload: Option<i64>,

    /// Keys of other versions, kept as they are
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}

/// Daily log files kept by default
pub const LOG_KEEP_DAYS: u32 = 7;
/// What a day's log file takes by default before its debug and trace lines
/// stop
pub const LOG_DAY_CAP_MB: u32 = 100;

/// Developer > Debug (issue #86): LE Audio on a MediaTek adapter kept on
/// the bulk pipe instead of its interrupt interface (hci_transport::
/// iso_intr), another padding or queue, and one HCI command sent after
/// init (bt_host::debug_command);
/// the driver restore handing Windows the LE keys too
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevDebug {
    /// ISO stays on the bulk pipe, not the interrupt interface
    pub mtk_iso_bulk: bool,
    /// Outgoing ISO packets zero-padded to this length; 0: the default
    /// (hci_transport::iso_intr::DEFAULT_PAD)
    pub mtk_iso_pad: u16,
    /// "FD98 08 01": opcode, then parameter bytes, in hex; empty: none
    pub mtk_command: String,
    /// LE Audio SDUs queued per CIS on a MediaTek controller (within its
    /// ISO buffers); 0: the default
    pub mtk_iso_queue: u8,
    /// The command goes once the firmware loader is done, before HCI init,
    /// instead of after it
    pub mtk_command_before_reset: bool,
    /// "40 02 12345678 9ABCDEF0": request type, request, register, value in
    /// hex, written once the firmware is loaded (bt_host::debug_command::
    /// parse_register); empty: none
    pub mtk_register: String,
    /// Restore original driver writes BlueCaster's LE keys to Windows too
    /// (core driver.rs; only where Windows keeps LE keys of the device)
    pub le_keys_to_windows: bool,
    /// LE Audio CIG (bt_host::CigOverrides): max transport latency C->P
    /// and P->C in ms, 0: as planned
    pub le_latency_c_to_p_ms: u16,
    pub le_latency_p_to_c_ms: u16,
    /// RTN C->P and P->C; None: as planned
    pub le_rtn_c_to_p: Option<u8>,
    pub le_rtn_p_to_c: Option<u8>,
    /// Interleaved CIS packing instead of sequential
    pub le_interleaved: bool,
    /// LE Audio jitter buffer: frames buffered over the controller queue
    /// at the start (0..=7); None: the default (3)
    pub le_buffer_margin: Option<u8>,
    /// LE Audio (unicast): the jitter buffer covers the sender's lead, not
    /// the SDUs the controller queues per CIS (a MediaTek controller's 12:
    /// 100 ms less audio held back)
    pub le_short_prefill: bool,
    /// LE Audio jitter buffer: a set is dropped once the buffer held more
    /// than its first prefill for a while (what underruns and clock drift
    /// added)
    pub le_buffer_trim: bool,
    /// LE Audio: SDU sets the CIS sender runs ahead of real time (1..=4);
    /// 0: the default (2)
    pub le_send_lead: u8,
    /// LE Audio: a CIS that plays a frame behind the others is left as it
    /// is (bt-host's iso_send realigns it otherwise)
    pub le_realign_off: bool,
    /// The LE Audio microphone's preset ("32_2_1"), taken as it is; empty:
    /// as planned
    pub le_mic_preset: String,
    /// The LE Audio media preset ("32_2_2"), taken as it is, without low
    /// latency; empty: as planned (issue #86: does the SDU size or the
    /// microphone's direction make an MT7925 start at once?)
    pub le_media_preset: String,
    /// With both presets set and the microphone in the stream: the media
    /// preset with the Game context next to the microphone preset
    /// (Conversational), as a whole or the usual way (issue #743)
    pub le_game_context: bool,
    /// Without low latency, the Game context next to the microphone for one
    /// stereo headset of any controller, not only Qualcomm's (issue #799)
    pub le_mic_game_any_chip: bool,
    /// A stream with the microphone that failed is retried without it on
    /// the same link instead of a new one
    pub le_mic_retry_same_link: bool,
    /// Game Mode (vendor codec, experimental) is offered to headphones that
    /// list it, as their own preset; only in a build with the le-game-codec
    /// feature (the setting does nothing otherwise)
    pub le_game_mode: bool,
    /// Game Mode's flush timeout C->P: the ISO intervals an SDU may be sent
    /// in (1..=8); 0: the default (bt_host::GAME_FLUSH_TIMEOUT_DEFAULT)
    pub le_game_flush_timeout: u8,
}

impl DevDebug {
    pub fn is_default(&self) -> bool {
        *self == DevDebug::default()
    }
}

/// Developer mode's logging: retention, the daily size cap, verbose logging
/// that does not run out, and the stream health line every interval
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DevLog {
    /// Daily log files kept (1..=365)
    pub keep_days: u32,
    /// MB a day's file takes before its debug and trace lines stop
    /// (10..=10240)
    pub day_cap_mb: u32,
    /// Verbose logging that stays on (no 24 h / 1 h limit) and covers the
    /// start-up: "debug", "trace", or "" (off)
    pub always_verbose: String,
    /// The stream health line every 10 s for the whole stream, not only in
    /// its first minute (issue #84: comparing sessions)
    pub health_every_interval: bool,
    /// An HCI capture started by hand keeps the audio
    pub capture_audio: bool,
    /// An HCI capture started by hand keeps Bluetooth addresses, device
    /// names, pairing keys, and keyboard and mouse input
    pub capture_private: bool,
}

impl Default for DevLog {
    fn default() -> Self {
        DevLog {
            keep_days: LOG_KEEP_DAYS,
            day_cap_mb: LOG_DAY_CAP_MB,
            always_verbose: String::new(),
            health_every_interval: false,
            capture_audio: false,
            capture_private: false,
        }
    }
}

impl DevLog {
    /// Values in range; an unknown level is off
    pub fn clamped(&self) -> DevLog {
        DevLog {
            keep_days: self.keep_days.clamp(1, 365),
            day_cap_mb: self.day_cap_mb.clamp(10, 10240),
            always_verbose: match self.always_verbose.as_str() {
                "debug" | "trace" => self.always_verbose.clone(),
                _ => String::new(),
            },
            health_every_interval: self.health_every_interval,
            capture_audio: self.capture_audio,
            capture_private: self.capture_private,
        }
    }
}

/// "dark", "light" or "system"; anything else is dark, as v1 read it
pub fn normalize_theme(theme: &str) -> &'static str {
    match theme {
        "light" => "light",
        "system" => "system",
        _ => "dark",
    }
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            schema_version: SCHEMA_VERSION,
            language: default_language(),
            theme: default_theme(),
            start_with_windows: false,
            start_minimized: false,
            minimize_to_tray: true,
            tray_click_opens_window: false,
            flyout_with_quick_settings: false,
            device_order: default_device_order(),
            notify_connected: true,
            battery_low_percent: default_battery_low(),
            resync_hotkey: String::new(),
            setup_done: false,
            check_updates_on_startup: true,
            last_update_check: String::new(),
            include_prereleases: default_prereleases(),
            include_alphas: default_alphas(),
            media_keys: true,
            auto_reconnect: true,
            awaiting_vb_cable: false,
            awaiting_hifi_cable: false,
            vb_cable_note_hidden: false,
            hifi_cable_note_hidden: false,
            cables_dialog_shown: true,
            unlisted_options_warned: false,
            saved_volumes: BTreeMap::new(),
            device_options: None,
            volume_sync: true,
            mute_output: false,
            volume_mixer: false,
            all_audio_devices: false,
            legacy_crossfeed: ipc::Crossfeed::Off,
            hid_host: false,
            debug_mode: false,
            shared_radio_enabled: false,
            shared_radio_adapter: String::new(),
            shared_radio_peers: Vec::new(),
            dev_overrides: codec::dev::DevOverrides::default(),
            dev_vendors: Default::default(),
            dev_log: DevLog::default(),
            dev_debug: DevDebug::default(),
            dev_features: ipc::DevFeatures::default(),
            bt_chip_pid: 0,
            bt_chip_fw_stem: String::new(),
            realtek_custom_firmware: false,
            adapter_id: String::new(),
            auracast_adapter_id: String::new(),
            afh: default_afh(),
            remote_sink: String::new(),
            last_profile: String::new(),
            le_audio_experimental: true,
            le_mode: LE_MODE_BOTH.to_owned(),
            device_modes: BTreeMap::new(),
            adapter_labels: BTreeMap::new(),
            hearing_aids: false,
            adapter_filter: true,
            le_audio_low_latency: false,
            auto_codec: true,
            max_media_payload: None,
            other: BTreeMap::new(),
        }
    }
}

impl Settings {
    /// Whether adapter_filter applies: its switch is in developer mode
    /// only, so outside it the filter is on whatever was saved (the saved
    /// value stays for when developer mode is on again)
    pub fn adapter_filter_on(&self) -> bool {
        self.adapter_filter || !self.debug_mode
    }

    /// The logging in force: developer mode's, else the defaults
    pub fn log(&self) -> DevLog {
        if self.debug_mode { self.dev_log.clamped() } else { DevLog::default() }
    }

    pub fn path(dir: &Path) -> PathBuf {
        crate::paths::settings_file(dir)
    }

    /// Missing or unreadable: defaults (a broken file is kept as .bad)
    pub fn load(dir: &Path) -> Settings {
        let path = Settings::path(dir);
        let text = match std::fs::read_to_string(&path) {
            Ok(t) => t,
            Err(e) => {
                tracing::debug!("settings: {} not read ({e}), using defaults", path.display());
                return Settings::default();
            }
        };
        match serde_json::from_str::<Settings>(&text) {
            Ok(mut s) => {
                let volumes = s.saved_volumes.len();
                s.saved_volumes.retain(|_, v| (0..=127).contains(v));
                if s.saved_volumes.len() != volumes {
                    tracing::debug!(
                        "settings: dropped {} saved volume(s) out of range",
                        volumes - s.saved_volumes.len()
                    );
                }
                s.theme = normalize_theme(&s.theme).into();
                s.other.remove("mute_output");
                // No longer a choice (issue #86)
                s.other.remove("remember_volume");
                // Before 2.0.2: "Enable experimental codecs". No codec is
                // experimental any more (issue #86): a file with it off
                // uses every codec too
                s.other.remove("experimental_codecs");
                tracing::debug!(
                    "settings: loaded {} (schema {}, {} unknown key(s))",
                    path.display(),
                    s.schema_version,
                    s.other.len()
                );
                tracing::trace!("settings: {s:?}");
                s
            }
            Err(e) => {
                tracing::warn!("settings: {} is not valid ({e}), using defaults", path.display());
                let _ = std::fs::copy(&path, path.with_extension("json.bad"));
                Settings::default()
            }
        }
    }

    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        let mut s = self.clone();
        s.schema_version = SCHEMA_VERSION;
        let text = serde_json::to_string_pretty(&s).map_err(std::io::Error::other)?;
        let path = Settings::path(dir);
        // Serialize concurrent saves from multiple threads, then write atomically
        // via temp file + FlushFileBuffers + MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH).
        static SAVE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _one = SAVE.lock().unwrap_or_else(|e| e.into_inner());
        let r = win_sys::fs::write_atomic_str(&path, &text);
        tracing::debug!("settings: saved {}: {r:?}", path.display());
        r
    }

    /// The releases an update check offers: alphas in developer mode only,
    /// and they bring the pre-releases with them
    pub fn update_channel(&self) -> crate::update::Channel {
        use crate::update::Channel;
        if self.include_alphas && self.debug_mode {
            Channel::Alpha
        } else if self.include_prereleases {
            Channel::Beta
        } else {
            Channel::Stable
        }
    }

    /// LE Audio / Auracast is stripped in this lean Classic Hi-Fi + BLE HOGP build
    /// so the controller runs Classic A2DP (LDAC/AAC/SBC) + BLE HID (MX Master 3)
    /// with address resolution enabled and zero LE Audio GATT/MCP/CSIP overhead.
    pub fn le_audio(&self) -> bool {
        false
    }

    /// The mode in force: always [`LE_MODE_BOTH`] since the Bluetooth mode
    /// was removed (each device's card order says which side connects
    /// first, its side switches which sides it uses); `le_mode` is kept in
    /// the file only for older versions
    pub fn le_mode_chosen(&self) -> &'static str {
        LE_MODE_BOTH
    }

    /// Both modes in force: one entry per device, its default mode first,
    /// the other one when that fails
    pub fn dual_mode(&self) -> bool {
        self.le_audio()
    }

    /// ASHA hearing aids are stripped in this lean Classic Hi-Fi + BLE HOGP build.
    pub fn hearing_aids(&self) -> bool {
        false
    }

    /// Keyboards and mice through BlueCaster in force: only in developer
    /// mode (issue #413; turning developer mode off turns it off)
    pub fn hid_host(&self) -> bool {
        self.hid_host && self.debug_mode
    }

    /// The shared radio in force: its adapter and peripherals, only in
    /// developer mode with sharing on (the list stays while it is off)
    pub fn shared_radio(&self) -> Option<(String, Vec<String>)> {
        let peers: Vec<String> = self.shared_radio_peers.iter().map(|p| p.address.clone()).collect();
        let on = self.debug_mode && self.dev_features.peripherals && self.shared_radio_enabled;
        (on && !self.shared_radio_adapter.is_empty() && !peers.is_empty())
            .then(|| (self.shared_radio_adapter.clone(), peers))
    }

    /// A device's crossfeed in force: developer mode with Features >
    /// Crossfeed on
    pub fn crossfeed(&self) -> bool {
        self.debug_mode && self.dev_features.crossfeed
    }

    /// The codecs of developer mode (Opus 05, Samsung SSC) offered and used
    pub fn developer_codecs(&self) -> bool {
        self.debug_mode && self.dev_features.developer_codecs
    }

    /// More headphones (Developer > Tools): further headphones may be added
    /// to a stream
    pub fn multi_output(&self) -> bool {
        self.debug_mode && self.dev_features.multi_output
    }

    /// A Realtek chip of BTstack's table other than the RTL8761B may take
    /// the patch of the adapter's own driver package without a config file
    /// (Developer > Features); the RTL8761B always may
    /// (bt_host::realtek_btnic::package_patch_proven)
    pub fn realtek_package_patch(&self, fw_stem: &str) -> bool {
        bt_host::realtek_btnic::package_patch_proven(fw_stem)
            || (self.debug_mode && self.dev_features.realtek_package_patch)
    }

    /// The experimental AFH blend modes run (else they run as Auto)
    pub fn afh_blend(&self) -> bool {
        self.debug_mode && self.dev_features.afh_blend
    }

    /// Whether a stream mutes the default output device
    pub fn mutes_output(&self) -> bool {
        self.mute_output && self.volume_mixer && self.debug_mode
    }

    /// A profile's "Set as Windows default output/input while connected"
    /// in force: as stored in developer mode, on for everyone else (issue
    /// #86: apps without an output picker and the microphone need them)
    pub fn default_device_switch(&self, stored: bool) -> bool {
        stored || !self.debug_mode
    }

    /// A profile's source with the default output switch in force
    /// ([`Settings::default_device_switch`]); the received audio only in
    /// developer mode (System Loopback without it)
    pub fn source_in_force(&self, source: crate::stream::SourceRequest) -> crate::stream::SourceRequest {
        use crate::stream::SourceRequest::{OutputDevice, Received, SystemLoopback, VirtualDevice};
        match source {
            Received if !self.debug_mode => SystemLoopback,
            VirtualDevice { id, name, auto_switch } => {
                VirtualDevice { id, name, auto_switch: self.default_device_switch(auto_switch) }
            }
            OutputDevice { id, name, auto_switch } => {
                OutputDevice { id, name, auto_switch: self.default_device_switch(auto_switch) }
            }
            other => other,
        }
    }

    /// The SBC frame setup a stream takes from its profile: the fixed one
    /// outside developer mode (issue #86)
    pub fn sbc_frame(&self, wanted: codec::sbc::SbcParams) -> codec::sbc::SbcParams {
        if self.debug_mode { wanted } else { Default::default() }
    }

    /// The media packet size limit of a settings file from before v1.1, for
    /// profiles saved without one
    pub fn legacy_max_media_payload(&self) -> u16 {
        self.max_media_payload
            .map(|v| clamp_media_payload_limit(v.clamp(0, u32::MAX as i64) as u32))
            .unwrap_or(MEDIA_PAYLOAD_LIMIT_DEFAULT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shared_radio_runs_only_in_developer_mode() {
        let mut s = Settings {
            shared_radio_enabled: true,
            shared_radio_adapter: "8087:0033".into(),
            shared_radio_peers: vec![SharedPeer { address: "AC:8E:BD:28:83:A3".into(), name: "Xbox".into() }],
            dev_features: ipc::DevFeatures::ALL_ON,
            ..Settings::default()
        };
        assert_eq!(s.shared_radio(), None);
        s.debug_mode = true;
        assert_eq!(s.shared_radio(), Some(("8087:0033".into(), vec!["AC:8E:BD:28:83:A3".to_owned()])));
        // Off, or with no peripherals: none; the list stays
        s.shared_radio_enabled = false;
        assert_eq!(s.shared_radio(), None);
        s.shared_radio_enabled = true;
        s.shared_radio_peers.clear();
        assert_eq!(s.shared_radio(), None);
    }

    #[test]
    fn language_from_the_windows_display_languages() {
        assert_eq!(app_language_for("ja-JP"), Some("ja"));
        assert_eq!(app_language_for("en-GB"), Some("en"));
        assert_eq!(app_language_for("de"), Some("de"));
        assert_eq!(app_language_for("fr-CA"), Some("fr"));
        assert_eq!(app_language_for("es-419"), Some("es"));
        assert_eq!(app_language_for("ko-KR"), Some("ko"));
        assert_eq!(app_language_for("zh-CN"), Some("zh-CN"));
        assert_eq!(app_language_for("zh-SG"), Some("zh-CN"));
        assert_eq!(app_language_for("zh-Hans-HK"), Some("zh-CN"));
        assert_eq!(app_language_for("zh-TW"), Some("zh-TW"));
        assert_eq!(app_language_for("zh-HK"), Some("zh-TW"));
        assert_eq!(app_language_for("zh-Hant-TW"), Some("zh-TW"));
        assert_eq!(app_language_for("uk-UA"), Some("uk"));
        assert_eq!(app_language_for("ru-RU"), Some("ru"));
        assert_eq!(app_language_for("tr-TR"), Some("tr"));
        assert_eq!(app_language_for("pt-BR"), Some("pt-BR"));
        assert_eq!(app_language_for("pt-PT"), Some("pt-BR"));
        assert_eq!(app_language_for("it-IT"), None);
        assert_eq!(app_language_for(""), None);
        let tags = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(pick_language(&tags(&["it-IT", "fr-FR", "en-US"])), "fr");
        assert_eq!(pick_language(&tags(&["it-IT"])), "en");
        assert_eq!(pick_language(&[]), "en");
        // A file without the key gets one of them
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(LANGUAGES.contains(&s.language.as_str()));
    }

    #[test]
    fn both_modes_always_but_while_windows_sharing_is_set_up() {
        // Whatever mode an older file has, without developer mode too
        // Lean Classic Hi-Fi + BLE HOGP build: LE Audio and hearing aids stay off
        let mut s = Settings { le_mode: LE_MODE_CLASSIC.into(), le_audio_experimental: false, ..Settings::default() };
        assert!(!s.debug_mode && !s.le_audio() && !s.dual_mode() && !s.hearing_aids());
        s.debug_mode = true;
        assert!(!s.hearing_aids());
        s.dev_features = ipc::DevFeatures::ALL_ON;
        s.shared_radio_enabled = true;
        s.shared_radio_adapter = "8087:0033".into();
        s.shared_radio_peers = vec![SharedPeer { address: "AC:8E:BD:28:83:A3".into(), name: String::new() }];
        assert!(!s.le_audio() && !s.dual_mode() && !s.hearing_aids());
    }

    #[test]
    fn a_feature_turned_off_in_developer_mode_is_not_in_force() {
        // A file without the switches: every feature off
        let mut s: Settings = serde_json::from_str(
            r#"{"debug_mode":true,"le_mode":"both","afh":"blend-mild","shared_radio_enabled":true,
                "shared_radio_adapter":"8087:0033","shared_radio_peers":[{"address":"AC:8E:BD:28:83:A3","name":""}]}"#,
        )
        .unwrap();
        assert_eq!(s.dev_features, ipc::DevFeatures::default());
        assert!(!s.afh_blend() && !s.crossfeed() && !s.developer_codecs() && s.shared_radio().is_none());
        s.dev_features = ipc::DevFeatures::ALL_ON;
        assert!(s.afh_blend() && s.crossfeed() && s.developer_codecs());
        assert!(s.shared_radio().is_some());
        s.dev_features = ipc::DevFeatures {
            peripherals: false,
            afh_blend: false,
            crossfeed: false,
            developer_codecs: false,
            ..Default::default()
        };
        assert!(!s.afh_blend() && !s.crossfeed() && !s.developer_codecs());
        assert_eq!(s.shared_radio(), None);
        // The features' own settings are kept
        assert_eq!((s.le_mode_chosen(), s.afh.as_str()), (LE_MODE_BOTH, "blend-mild"));
        // Developer mode off: none of them, whatever the switches say
        s.dev_features = ipc::DevFeatures::ALL_ON;
        s.debug_mode = false;
        assert!(!s.afh_blend() && !s.crossfeed() && !s.developer_codecs());
        // Lean Classic Hi-Fi build keeps LE Audio disabled
        assert!(!s.le_audio() && !s.dual_mode());
    }

    #[test]
    fn other_realtek_chips_take_their_package_patch_in_developer_mode_only() {
        let mut s = Settings::default();
        // The RTL8761B always may; the others not by default
        assert!(s.realtek_package_patch("rtl8761bu_fw") && s.realtek_package_patch("rtl8761bu_fw.bin"));
        assert!(!s.realtek_package_patch("rtl8852bu_fw") && !s.realtek_package_patch("rtl8821cu_fw.bin"));
        // The switch alone, or developer mode alone, is not enough
        s.dev_features.realtek_package_patch = true;
        assert!(!s.realtek_package_patch("rtl8852bu_fw"));
        s.debug_mode = true;
        assert!(s.realtek_package_patch("rtl8852bu_fw"));
        s.dev_features.realtek_package_patch = false;
        assert!(!s.realtek_package_patch("rtl8852bu_fw") && s.realtek_package_patch("rtl8761bu_fw"));
    }

    #[test]
    fn dev_log_counts_only_in_developer_mode() {
        let mut s: Settings = serde_json::from_str(r#"{"dev_log":{"keep_days":0,"always_verbose":"loud"}}"#).unwrap();
        assert_eq!(s.dev_log.day_cap_mb, LOG_DAY_CAP_MB);
        assert_eq!(s.log(), DevLog::default());
        s.debug_mode = true;
        let l = s.log();
        assert_eq!((l.keep_days, l.always_verbose.as_str()), (1, ""));
        s.dev_log.always_verbose = "trace".into();
        s.dev_log.day_cap_mb = 1 << 20;
        assert_eq!((s.log().always_verbose.as_str(), s.log().day_cap_mb), ("trace", 10240));
    }

    #[test]
    fn the_adapter_filter_turned_off_counts_only_in_developer_mode() {
        let mut s = Settings { adapter_filter: false, ..Settings::default() };
        assert!(s.adapter_filter_on());
        s.debug_mode = true;
        assert!(!s.adapter_filter_on());
        s.adapter_filter = true;
        assert!(s.adapter_filter_on());
    }

    #[test]
    fn default_device_switch_counts_only_in_developer_mode() {
        use crate::stream::SourceRequest;
        let off = || SourceRequest::VirtualDevice { id: "{x}".into(), name: "CABLE".into(), auto_switch: false };
        let out_off =
            || SourceRequest::OutputDevice { id: "{spk}".into(), name: "Speakers".into(), auto_switch: false };
        let mut s = Settings::default();
        assert!(s.default_device_switch(false));
        assert_eq!(s.source_in_force(off()).default_switch(), Some("{x}"));
        assert_eq!(s.source_in_force(out_off()).default_switch(), Some("{spk}"));
        assert_eq!(s.source_in_force(SourceRequest::SystemLoopback), SourceRequest::SystemLoopback);
        s.debug_mode = true;
        assert!(!s.default_device_switch(false));
        assert!(s.default_device_switch(true));
        assert_eq!(s.source_in_force(off()), off());
        assert_eq!(s.source_in_force(out_off()), out_off());
    }

    #[test]
    fn the_received_audio_is_a_source_only_in_developer_mode() {
        use crate::stream::SourceRequest;
        let mut s = Settings::default();
        assert_eq!(s.source_in_force(SourceRequest::Received), SourceRequest::SystemLoopback);
        s.debug_mode = true;
        assert_eq!(s.source_in_force(SourceRequest::Received), SourceRequest::Received);
    }

    #[test]
    fn sbc_frame_counts_only_in_developer_mode() {
        let wanted = codec::sbc::SbcParams { blocks: 8, subbands: 4, ..Default::default() };
        let mut s = Settings::default();
        assert!(s.sbc_frame(wanted).is_default());
        s.debug_mode = true;
        assert_eq!(s.sbc_frame(wanted), wanted);
    }

    #[test]
    fn v1_file_round_trips_unknown_keys() {
        let v1 = r#"{"language":"ja","theme":"light","media_keys":false,"saved_volumes":{"AA:BB:CC:DD:EE:FF":64,"X":999},
                    "le_audio_experimental":true,"max_media_payload":1500,"window_x":10}"#;
        let s: Settings = serde_json::from_str(v1).unwrap();
        assert_eq!(s.language, "ja");
        assert!(!s.media_keys);
        assert!(s.minimize_to_tray);
        assert!(s.notify_connected);
        assert_eq!(s.battery_low_percent, 20);
        assert_eq!(s.legacy_max_media_payload(), 1500);
        assert!(s.le_audio_experimental);
        assert!(!s.le_audio_low_latency);
        assert!(!s.other.contains_key("le_audio_experimental"));
        let out = serde_json::to_value(&s).unwrap();
        assert_eq!(out["window_x"], 10);
        // v1 wrote both LE Audio keys
        assert_eq!(out["le_audio_experimental"], true);
        assert_eq!(out["le_audio_low_latency"], false);
        // v1 wrote no schema; save() writes the current one (migrate.rs)
        assert_eq!(out["schema_version"], 1);
        assert!(out.get("max_media_payload").is_none());
    }

    #[test]
    fn auto_order_of_the_betas_is_loaded_and_left_alone() {
        // 2.0.2 betas: Auto's order for every device; each device has its
        // own now (the profile's codec_order, issue #86 round 8)
        let s: Settings = serde_json::from_str(r#"{"auto_codec":false,"auto_order":["aac","sbc"]}"#).unwrap();
        assert!(!s.auto_codec);
        assert_eq!(serde_json::to_value(&s).unwrap()["auto_order"], serde_json::json!(["aac", "sbc"]));
    }

    #[test]
    fn old_device_options_are_read_but_not_written() {
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert!(s.volume_sync && s.media_keys);
        // Schema 5's per-device overrides: read without error, never in force
        // nor written back (nor kept as an unknown key)
        let s: Settings = serde_json::from_str(
            r#"{"media_keys":true,"volume_sync":false,
                "device_options":{"AA:BB:CC:DD:EE:FF":{"media_keys":false}}}"#,
        )
        .unwrap();
        assert!(s.media_keys && !s.volume_sync);
        assert!(s.device_options.is_some() && s.other.is_empty());
        let out = serde_json::to_value(&s).unwrap();
        assert!(out.get("device_options").is_none());
        assert_eq!(out["volume_sync"], false);
    }

    #[test]
    fn lhdcv5_ignore_sink_max_loads_for_every_codec() {
        // 2.0.2-beta.17 saved it under LHDC V5's name
        let s: Settings = serde_json::from_str(r#"{"dev_overrides":{"lhdcv5_ignore_sink_max":true}}"#).unwrap();
        assert!(s.dev_overrides.ignore_sink_max);
        let out = serde_json::to_value(&s).unwrap();
        assert_eq!(out["dev_overrides"]["ignore_sink_max"], true);
        assert!(out["dev_overrides"].get("lhdcv5_ignore_sink_max").is_none());
    }

    #[test]
    fn the_removed_realtek_driver_setting_still_loads() {
        // Developer > Debug until issue #86 made the driver's firmware the
        // default: a saved file keeps loading, the key is dropped
        let s: Settings =
            serde_json::from_str(r#"{"dev_debug":{"realtek_driver_firmware":true,"le_keys_to_windows":true}}"#)
                .unwrap();
        assert!(s.dev_debug.le_keys_to_windows);
        let out = serde_json::to_value(&s).unwrap();
        assert!(out["dev_debug"].get("realtek_driver_firmware").is_none());
    }

    #[test]
    fn prereleases_by_default_in_a_prerelease_build() {
        assert!(is_prerelease("2.0.2-beta.5"));
        assert!(!is_prerelease("2.0.2"));
        let expected = env!("CARGO_PKG_VERSION").contains('-');
        assert_eq!(Settings::default().include_prereleases, expected);
        let s: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(s.include_prereleases, expected);
        // A saved choice stays
        let s: Settings = serde_json::from_str(r#"{"include_prereleases":false}"#).unwrap();
        assert!(!s.include_prereleases);
    }

    #[test]
    fn alphas_only_in_developer_mode() {
        use crate::update::Channel;
        let alpha = crate::update::is_alpha(env!("CARGO_PKG_VERSION"));
        assert_eq!(Settings::default().include_alphas, alpha);
        let mut s: Settings = serde_json::from_str(r#"{"include_prereleases":false,"include_alphas":true}"#).unwrap();
        assert_eq!(s.update_channel(), Channel::Stable);
        s.include_prereleases = true;
        assert_eq!(s.update_channel(), Channel::Beta);
        s.debug_mode = true;
        assert_eq!(s.update_channel(), Channel::Alpha);
        s.include_prereleases = false;
        assert_eq!(s.update_channel(), Channel::Alpha);
        s.include_alphas = false;
        assert_eq!(s.update_channel(), Channel::Stable);
    }

    #[test]
    fn setup_runs_by_itself_in_a_new_folder_only() {
        // No file yet: the first run
        assert!(!Settings::default().setup_done);
        // A file of an earlier version: a folder in use already
        let s: Settings = serde_json::from_str(r#"{"schema_version":8,"language":"en"}"#).unwrap();
        assert!(s.setup_done);
        let s = Settings { setup_done: true, ..Settings::default() };
        let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert!(back.setup_done);
        // Saved before the setup ended (its last step saves settings)
        let back: Settings = serde_json::from_value(serde_json::to_value(Settings::default()).unwrap()).unwrap();
        assert!(!back.setup_done);
    }

    #[test]
    fn cables_dialog_opens_by_itself_after_an_update_only() {
        // No file yet: the setup shows the cables
        assert!(Settings::default().cables_dialog_shown);
        let back: Settings = serde_json::from_value(serde_json::to_value(Settings::default()).unwrap()).unwrap();
        assert!(back.cables_dialog_shown);
        // A file of an earlier version: once
        let s: Settings = serde_json::from_str(r#"{"schema_version":8,"language":"en","setup_done":true}"#).unwrap();
        assert!(!s.cables_dialog_shown);
        let s = Settings { cables_dialog_shown: true, ..s };
        let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert!(back.cables_dialog_shown);
    }

    #[test]
    fn unlisted_options_warning_is_kept_once_accepted() {
        assert!(!Settings::default().unlisted_options_warned);
        let s: Settings = serde_json::from_str(r#"{"schema_version":8,"language":"en"}"#).unwrap();
        assert!(!s.unlisted_options_warned);
        let s = Settings { unlisted_options_warned: true, ..Settings::default() };
        let back: Settings = serde_json::from_value(serde_json::to_value(&s).unwrap()).unwrap();
        assert!(back.unlisted_options_warned);
    }

    #[test]
    fn unknown_theme_is_dark_as_in_v1() {
        let dir = std::env::temp_dir().join(format!("bluecaster-theme-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        for (v1, v2) in [("white", "dark"), ("light", "light"), ("system", "system"), ("", "dark")] {
            std::fs::write(Settings::path(&dir), format!(r#"{{"theme":"{v1}"}}"#)).unwrap();
            assert_eq!(Settings::load(&dir).theme, v2, "{v1}");
        }
        // A file without one follows Windows, as a new install does
        std::fs::write(Settings::path(&dir), "{}").unwrap();
        assert_eq!(Settings::load(&dir).theme, "system");
        assert_eq!(Settings::default().theme, "system");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saves_at_the_same_time_all_succeed() {
        let dir = std::env::temp_dir().join(format!("bluecaster-save-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let dir = dir.clone();
                std::thread::spawn(move || (0..20).all(|_| Settings::default().save(&dir).is_ok()))
            })
            .collect();
        assert!(threads.into_iter().all(|t| t.join().unwrap()));
        assert!(!Settings::path(&dir).with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropped_settings_do_not_carry_over() {
        let dir = std::env::temp_dir().join(format!("bluecaster-experimental-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            Settings::path(&dir),
            r#"{"schema_version":7,"mute_output":true,"remember_volume":false,"debug_mode":true}"#,
        )
        .unwrap();
        // The old mute (on by default) does not carry over; neither does
        // turning the remembered volume off
        let s = Settings::load(&dir);
        assert!(!s.mute_output);
        assert!(s.other.is_empty());

        std::fs::write(Settings::path(&dir), r#"{"schema_version":5,"experimental_codecs":false}"#).unwrap();
        assert!(Settings::load(&dir).other.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
