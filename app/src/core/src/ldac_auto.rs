//! Windows 10/11 Hi-Fi Bluetooth (`LDAC` / `AAC` / `SBC-XQ`) configuration,
//! transactional boot watchdog, transparent zero-DSP audio capture sync, and
//! event-driven auto-switch state machine.
//!
//! Safety invariants:
//! - Never modifies any live Windows driver during `dry_run` or unit tests.
//! - On boot, audits the transactional WAL driver journal and live USB
//!   Bluetooth controller state, restoring native `BTHUSB` automatically if
//!   left dirty/stranded on WinUSB outside an active session (never in `dry_run`).
//! - Machine-specific adapter pinning (`config/adapter_pin.json`) and personal
//!   device allowlists (`config/ldac_config.json`) live strictly in local
//!   configuration files, never hardcoded in source.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use win_sys::bt_watch::BtConnectSource;
use win_sys::controller_policy::AdapterPin;
use win_sys::driver::{self, DriverKind, DriverState};
use win_sys::driver_journal::DriverJournal;

/// Environment override for tests / custom config file locations.
pub const CONFIG_ENV_VAR: &str = "WINDOWS_LDAC_CONFIG";

/// CLI flags handled directly by `ldac_auto` (read-only or config/audio setup)
pub const ARG_DRY_RUN: &str = "--ldac-dry-run";
pub const ARG_LIST_PAIRED: &str = "--ldac-list-paired";
pub const ARG_ADD_DEVICE: &str = "--ldac-add-device";
pub const ARG_SETUP_VIRTUAL_AUDIO: &str = "--ldac-setup-virtual-audio";
/// Resident mode flag: start with standby auto-switch forced ON (used by Task Scheduler auto-start).
pub const ARG_LDAC_AUTO: &str = "--ldac-auto";

/// Default lightweight standby poll interval (ms) for checking active PC
/// audio output to paired Bluetooth headphone endpoints.
pub const DEFAULT_POLL_INTERVAL_MS: u64 = 200;

/// Short settle window applied ONLY to the same headphone MAC right after an
/// automatic external-disconnect restore (a different headphone has 0 s cooldown).
pub const AUTO_RESTORE_SETTLE: Duration = Duration::from_secs(2);

/// Short debounce used when headphones explicitly terminate the link
/// (`HCI 0x13: Remote User Terminated Connection` / `status.device_off`, e.g.
/// powered off or placed into charging case) so native BT restores immediately
/// and switching to another device saves ~3.1 s.
pub const DEVICE_OFF_DISCONNECT_DEBOUNCE: Duration = Duration::from_millis(400);

/// Default debounce before auto-restoring native Windows Bluetooth after an
/// unexpected link drop (`device_off == false`).
pub const DEFAULT_DISCONNECT_DEBOUNCE_MS: u64 = 3500;

/// Default connect-timeout watchdog (ms): if `StreamState::Streaming` is not
/// established within 15 s after HCI becomes ready (`t2_hci_ready`),
/// automatically abort and restore native Windows Bluetooth.
pub const DEFAULT_CONNECT_TIMEOUT_MS: u64 = 15_000;

/// Global post-restore `BTHUSB` settle guard across all targets (`1.0 s`) so
/// immediate Windows PnP re-enumeration noise right after `bluecaster-driver restore`
/// cannot fire a phantom trigger while switching cleanly to another device.
pub const POST_RESTORE_SETTLE: Duration = Duration::from_secs(1);

/// Grace period during which intentional local codec/device switches do not
/// trigger the external-disconnect auto-restore timer.
pub const LOCAL_SWITCH_GRACE: Duration = Duration::from_secs(12);

fn default_disconnect_debounce_ms() -> u64 {
    DEFAULT_DISCONNECT_DEBOUNCE_MS
}

fn default_connect_timeout_ms() -> u64 {
    DEFAULT_CONNECT_TIMEOUT_MS
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AdapterGuardConfig {
    /// USB Bluetooth controller instance ID (empty = auto-discover from `adapter_pin.json` or USB enumeration).
    pub instance_id: String,
    /// Optional legacy inline INF pin (canonical machine pins live in `config/adapter_pin.json`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pinned_inf: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pinned_version: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pinned_lower_filters: Vec<String>,
    pub restore_on_boot_if_stranded: bool,
    /// Explicit opt-in to allow WinUSB takeover on hardware-untested
    /// `UpstreamDriverPath` controllers (only `MaintainerHardwareTested` is
    /// allowed without opt-in under the default fail-closed policy).
    #[serde(default)]
    pub allow_untested: bool,
    /// Explicit opt-in to allow WinUSB takeover on `Experimental` Bluetooth controllers.
    #[serde(default)]
    pub allow_experimental: bool,
    /// Explicit override to allow WinUSB takeover on `Unknown` USB controllers (fail-closed by default).
    #[serde(default)]
    pub force_unsupported: bool,
    /// Explicit override to bypass the mandatory Boot Recovery installation preflight check.
    #[serde(default)]
    pub skip_recovery_check: bool,
}

impl Default for AdapterGuardConfig {
    fn default() -> Self {
        AdapterGuardConfig {
            instance_id: String::new(),
            pinned_inf: String::new(),
            pinned_version: String::new(),
            pinned_lower_filters: Vec::new(),
            restore_on_boot_if_stranded: true,
            allow_untested: false,
            allow_experimental: false,
            force_unsupported: false,
            skip_recovery_check: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AudioCaptureConfig {
    /// "app" (per-process WASAPI loopback, bypasses Realtek/Dolby APO) or "loopback"
    pub capture_mode: String,
    /// Executable name for per-process loopback (default: "chrome.exe")
    pub target_app: String,
    pub fallback_to_system_loopback: bool,
    /// "ldac", "aac", "sbc", or "auto"
    pub preferred_codec: String,
    /// "hq" (990/909 kbps), "sq" (660/606 kbps), or "mq" (330/303 kbps)
    pub ldac_quality: String,
    pub adaptive_bitrate: bool,
    /// 48000 (Chrome YouTube Music native) or 96000 (Hi-Res)
    pub preferred_rate_hz: u32,
    /// 24 (MSB-aligned I32 for LDAC) or 16
    pub bit_depth: u32,
    /// Enforce zero EQ, zero crossfeed, zero HFP/SCO coloration
    pub zero_dsp_transparent: bool,
}

impl Default for AudioCaptureConfig {
    fn default() -> Self {
        AudioCaptureConfig {
            capture_mode: "app".into(),
            target_app: "chrome.exe".into(),
            fallback_to_system_loopback: false,
            preferred_codec: "ldac".into(),
            ldac_quality: "hq".into(),
            adaptive_bitrate: false,
            preferred_rate_hz: 48_000,
            bit_depth: 24,
            zero_dsp_transparent: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AutoSwitchConfig {
    pub enabled: bool,
    /// Legacy seconds field (kept for config compatibility; superseded by
    /// `disconnect_debounce_ms` when non-zero).
    pub disconnect_debounce_secs: u64,
    /// Millisecond debounce after external headphone disconnect before
    /// auto-restoring native Windows Bluetooth (default: 3500 ms).
    #[serde(default = "default_disconnect_debounce_ms")]
    pub disconnect_debounce_ms: u64,
    /// Milliseconds allowed to establish A2DP streaming once HCI is ready
    /// (`t2_hci_ready`) before automatically rolling back to native Windows
    /// Bluetooth (default: 15000 ms).
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    pub reconnect_cooldown_secs: u64,
    pub poll_interval_ms: u64,
    pub dry_run: bool,
}

impl AutoSwitchConfig {
    pub fn effective_disconnect_debounce(&self) -> Duration {
        if self.disconnect_debounce_ms > 0 {
            Duration::from_millis(self.disconnect_debounce_ms)
        } else {
            Duration::from_secs(self.disconnect_debounce_secs.max(1))
        }
    }

    pub fn effective_connect_timeout(&self) -> Duration {
        let ms = if self.connect_timeout_ms > 0 { self.connect_timeout_ms } else { DEFAULT_CONNECT_TIMEOUT_MS };
        Duration::from_millis(ms.clamp(5_000, 60_000))
    }
}

impl Default for AutoSwitchConfig {
    fn default() -> Self {
        AutoSwitchConfig {
            enabled: true,
            disconnect_debounce_secs: 4,
            disconnect_debounce_ms: DEFAULT_DISCONNECT_DEBOUNCE_MS,
            connect_timeout_ms: DEFAULT_CONNECT_TIMEOUT_MS,
            reconnect_cooldown_secs: 15,
            poll_interval_ms: DEFAULT_POLL_INTERVAL_MS,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct TargetHeadphone {
    pub name: String,
    /// Normalized uppercase MAC (`XX:XX:XX:XX:XX:XX`)
    pub address: String,
    pub enabled: bool,
    pub preferred_codec: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
}

impl Default for TargetHeadphone {
    fn default() -> Self {
        TargetHeadphone {
            name: String::new(),
            address: String::new(),
            enabled: true,
            preferred_codec: "ldac".into(),
            notes: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BleHidDevice {
    pub name: String,
    pub address: String,
    /// "random" (static random, e.g. Logitech MX Master 3) or "public"
    pub address_type: String,
    pub enabled: bool,
}

impl Default for BleHidDevice {
    fn default() -> Self {
        BleHidDevice { name: String::new(), address: String::new(), address_type: "random".into(), enabled: true }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct LdacConfig {
    pub schema_version: u32,
    pub adapter: AdapterGuardConfig,
    pub audio: AudioCaptureConfig,
    pub auto_switch: AutoSwitchConfig,
    pub target_headphones: Vec<TargetHeadphone>,
    pub ble_hid_devices: Vec<BleHidDevice>,
}

impl Default for LdacConfig {
    fn default() -> Self {
        LdacConfig {
            schema_version: 1,
            adapter: AdapterGuardConfig::default(),
            audio: AudioCaptureConfig::default(),
            auto_switch: AutoSwitchConfig::default(),
            target_headphones: Vec::new(),
            ble_hid_devices: Vec::new(),
        }
    }
}

/// Normalizes a Bluetooth MAC address to uppercase `XX:XX:XX:XX:XX:XX`, or None if invalid.
pub fn normalize_mac(raw: &str) -> Option<String> {
    let cleaned = raw.trim().replace('-', ":");
    let addr = bt_host::parse_addr(&cleaned)?;
    Some(bt_host::addr_str(&addr).to_uppercase())
}

/// Optional explicit workspace root supplied via `--workspace <dir>` when
/// `bluecaster-core.exe` runs from ACL-locked `%ProgramFiles%\BlueCaster\`.
static WORKSPACE_OVERRIDE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Registers an explicit workspace root (`--workspace <dir>`) so `config\` and
/// `data\` continue resolving cleanly when `bluecaster-core.exe` runs from
/// `%ProgramFiles%\BlueCaster\`.
pub fn set_workspace_override(dir: PathBuf) {
    let _ = WORKSPACE_OVERRIDE.set(dir);
}

fn looks_like_workspace_root(dir: &Path) -> bool {
    let cfg_dir = dir.join("config");
    cfg_dir.join("ldac_config.json").is_file()
        || cfg_dir.join("adapter_pin.json").is_file()
        || (cfg_dir.is_dir() && dir.join("data").is_dir())
}

/// Discovers the portable workspace root from explicit `--workspace <dir>`,
/// relative to the running executable (`<root>/target/release/bluecaster-core.exe`),
/// or from the current working directory ONLY when `--workspace` is NOT set.
pub fn discover_workspace_root() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    #[cfg(not(test))]
    let cwd = std::env::current_dir().ok();
    #[cfg(test)]
    let cwd: Option<PathBuf> = None;
    discover_workspace_root_with(WORKSPACE_OVERRIDE.get().map(PathBuf::as_path), exe.as_deref(), cwd.as_deref())
}

fn discover_workspace_root_with(
    explicit_workspace: Option<&Path>,
    exe: Option<&Path>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(ws) = explicit_workspace {
        // Explicit `--workspace <dir>` strictly disables executable and CWD ancestor walking.
        return Some(ws.to_path_buf());
    }
    if let Some(exe) = exe {
        for ancestor in exe.ancestors().skip(1).take(5) {
            if looks_like_workspace_root(ancestor) {
                return Some(ancestor.to_path_buf());
            }
        }
    }
    if let Some(cwd) = cwd {
        for ancestor in cwd.ancestors().take(4) {
            if looks_like_workspace_root(ancestor) {
                return Some(ancestor.to_path_buf());
            }
        }
    }
    None
}

/// Resolves the active `ldac_config.json` path strictly under `--workspace <dir>`
/// when explicitly supplied; otherwise from `WINDOWS_LDAC_CONFIG`, portable
/// workspace discovery, or per-user config directory.
pub fn config_path() -> PathBuf {
    if let Some(ws) = WORKSPACE_OVERRIDE.get() {
        return ws.join("config").join("ldac_config.json");
    }
    if let Some(p) = std::env::var_os(CONFIG_ENV_VAR).filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(root) = discover_workspace_root() {
        return root.join("config").join("ldac_config.json");
    }
    bluecaster_core::paths::config_dir().join("ldac_config.json")
}

/// Discovers the portable workspace `data` directory strictly under
/// `--workspace <dir>` when explicitly supplied; otherwise from workspace root
/// or `WINDOWS_LDAC_CONFIG` sibling layout.
pub fn discover_workspace_data_dir() -> Option<PathBuf> {
    if let Some(ws) = WORKSPACE_OVERRIDE.get() {
        return Some(ws.join("data"));
    }
    if let Some(root) = discover_workspace_root() {
        let data = root.join("data");
        if data.is_dir() {
            return Some(data);
        }
    }
    if let Some(cfg_env) = std::env::var_os(CONFIG_ENV_VAR).filter(|v| !v.is_empty()) {
        let cfg_path = PathBuf::from(cfg_env);
        if let Some(ws) = cfg_path.parent().and_then(Path::parent) {
            let data = ws.join("data");
            if data.is_dir() {
                return Some(data);
            }
        }
    }
    None
}

/// Detects the installed independent virtual playback endpoint exclusively
/// targeting **`CABLE In 16ch (VB-Audio Virtual Cable)`** across BOTH Active
/// and Disabled states (so it is still discovered while hidden between
/// sessions), never selecting the inferior `CABLE Input` endpoint.
pub fn detect_independent_virtual_endpoint() -> Option<(String, String)> {
    let endpoints = audio_capture::all_render_endpoints().ok()?;
    pick_independent_virtual_endpoint(&endpoints)
}

fn pick_independent_virtual_endpoint(endpoints: &[audio_capture::RenderEndpointSummary]) -> Option<(String, String)> {
    // 1. Exclusively bind to VB-Audio Virtual Cable's clean `CABLE In 16ch`
    //    endpoint (Active or Disabled), never inferior `CABLE Input`.
    if let Some(ep) = audio_capture::pick_vb_cable_16ch(endpoints) {
        return Some((ep.id.clone(), ep.name.clone()));
    }
    // 2. Optional VB-Audio Hi-Fi Cable if present without standard VB-CABLE.
    if let Some(ep) = endpoints.iter().find(|e| e.active && bluecaster_core::profiles::is_hifi_cable(&e.name)) {
        return Some((ep.id.clone(), ep.name.clone()));
    }
    None
}

/// Startup policy: permanently hides inferior `CABLE Input (VB-Audio Virtual Cable)`
/// and ensures `CABLE In 16ch` is hidden while BlueCaster is idle/waiting so
/// zero `CABLE` devices clutter Windows' "Select playback device" menu until
/// headphones actively connect.
pub fn enforce_virtual_endpoint_policy_on_startup() {
    let _ = audio_capture::ensure_inferior_cable_input_hidden();
    audio_capture::deactivate_vb_cable_16ch_for_idle(None);
}

/// Idle/disconnect/exit safety net: restores a real playback device (e.g.
/// `Speakers (Realtek(R) Audio)` or tracked wired earphones) if Windows is on
/// any VB-CABLE endpoint, then hides both `CABLE In 16ch` and `CABLE Input`.
pub fn hide_virtual_endpoints_for_idle() {
    hide_virtual_endpoints_for_idle_to(None);
}

/// Variant of [`hide_virtual_endpoints_for_idle`] that prefers restoring
/// `preferred_restore_id` (e.g. tracked wired USB-C earphones) if active.
pub fn hide_virtual_endpoints_for_idle_to(preferred_restore_id: Option<&str>) {
    audio_capture::deactivate_vb_cable_16ch_for_idle(preferred_restore_id);
}

impl LdacConfig {
    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        let mut cfg: Self = serde_json::from_str(text.trim_start_matches('\u{FEFF}')).unwrap_or_default();
        for h in &mut cfg.target_headphones {
            if let Some(m) = normalize_mac(&h.address) {
                h.address = m;
            }
        }
        for d in &mut cfg.ble_hid_devices {
            if let Some(m) = normalize_mac(&d.address) {
                d.address = m;
            }
        }
        cfg
    }

    /// Forces all safety-bypass booleans (`allow_untested`, `allow_experimental`,
    /// `force_unsupported`, `skip_recovery_check`) back to `false`.
    ///
    /// Returns `true` if any bypass flag had been enabled in the JSON file.
    pub fn strip_workspace_safety_bypasses(&mut self) -> bool {
        let had_bypass = self.adapter.allow_untested
            || self.adapter.allow_experimental
            || self.adapter.force_unsupported
            || self.adapter.skip_recovery_check;
        self.adapter.allow_untested = false;
        self.adapter.allow_experimental = false;
        self.adapter.force_unsupported = false;
        self.adapter.skip_recovery_check = false;
        had_bypass
    }

    /// Loads `ldac_config.json` for the active launch mode and privilege level.
    ///
    /// Whenever running in background/scheduled `--ldac-auto` mode OR with
    /// elevated Administrator privileges (`auto_mode || elevated`), all
    /// safety-bypass flags from user-writable `config\ldac_config.json` are
    /// unconditionally ignored (forced to `false`) so those dangerous overrides
    /// can only be enabled via explicit interactive CLI flags.
    pub fn load_for_mode(path: &Path, auto_mode: bool, elevated: bool) -> Self {
        let mut cfg = Self::load(path);
        if auto_mode {
            cfg.auto_switch.enabled = true;
        }
        if (auto_mode || elevated) && cfg.strip_workspace_safety_bypasses() {
            tracing::warn!(
                "ldac_auto: ignoring safety-bypass flags (allow_untested / allow_experimental / \
                 force_unsupported / skip_recovery_check) from workspace ldac_config.json \
                 (auto_mode={auto_mode}, elevated={elevated}); pass explicit interactive CLI flags \
                 if an override is intended"
            );
        }
        cfg
    }

    /// Returns the effective fail-closed controller [`win_sys::controller_policy::TakeoverPolicy`].
    #[cfg(test)]
    pub fn takeover_policy(&self) -> win_sys::controller_policy::TakeoverPolicy {
        win_sys::controller_policy::TakeoverPolicy {
            allow_untested: self.adapter.allow_untested,
            allow_experimental: self.adapter.allow_experimental,
            force_unsupported: self.adapter.force_unsupported,
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let json =
            serde_json::to_string_pretty(self).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        win_sys::fs::write_atomic_str(path, &format!("{json}\n"))
    }

    /// Resolves the optional local `adapter_pin.json` policy (or legacy inline
    /// `adapter.pinned_*` fields from `ldac_config.json`).
    pub fn effective_pin(&self) -> Option<AdapterPin> {
        let from_file = if !self.adapter.instance_id.trim().is_empty() {
            AdapterPin::discover_for_instance(&self.adapter.instance_id)
        } else {
            AdapterPin::discover_any()
        };
        if from_file.is_some() {
            return from_file;
        }
        if !self.adapter.pinned_inf.is_empty() || !self.adapter.pinned_version.is_empty() {
            return Some(AdapterPin {
                schema_version: 1,
                instance_id: self.adapter.instance_id.clone(),
                vid_pid_prefix: String::new(),
                label: "Pinned Adapter".into(),
                pinned_inf: self.adapter.pinned_inf.clone(),
                pinned_section: self.adapter.pinned_lower_filters.first().cloned().unwrap_or_default(),
                pinned_version: self.adapter.pinned_version.clone(),
                pinned_service: "BTHUSB".into(),
                pinned_provider: String::new(),
                pinned_description: String::new(),
                pinned_class_guid: String::new(),
                pinned_lower_filters: self.adapter.pinned_lower_filters.clone(),
                refuse_unpinned_fallback: true,
                quiesce_windows_radio: true,
            });
        }
        None
    }

    /// Resolves the target USB Bluetooth controller instance ID:
    /// 1. Explicit `adapter.instance_id` in `ldac_config.json`,
    /// 2. Local `config/adapter_pin.json`,
    /// 3. Auto-discovered USB Bluetooth adapter via SetupAPI (preferring `Verified`).
    pub fn effective_instance_id(&self) -> Option<String> {
        let trimmed = self.adapter.instance_id.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
        if let Some(pin) = AdapterPin::discover_any()
            && !pin.instance_id.trim().is_empty()
        {
            return Some(pin.instance_id);
        }
        let adapters = win_sys::usb_adapters::enumerate(false).ok()?;
        let verified = adapters.iter().find(|d| {
            win_sys::controller_policy::classify_vid_pid(d.vid, d.pid).level
                == win_sys::controller_policy::SupportLevel::Verified
        });
        verified.or_else(|| adapters.first()).map(|d| d.instance_id.clone())
    }

    /// Human-readable adapter label for UI and logs (displays the local
    /// `adapter_pin.json` label & version when configured, or `"Bluetooth adapter"`).
    pub fn adapter_display_label(&self) -> String {
        self.effective_pin().map(|p| p.display_label()).unwrap_or_else(|| "Bluetooth adapter".into())
    }

    /// Standby status subtitle shown in the tray tooltip and flyout.
    pub fn native_bt_status_label(&self) -> String {
        match self.effective_pin() {
            Some(pin) => format!("Native BT ({})", pin.display_label()),
            None => "Native Windows BT".into(),
        }
    }

    /// Returns the matching enabled target headphone for `mac`, if allowlisted.
    pub fn find_target(&self, mac: &str) -> Option<&TargetHeadphone> {
        let norm = normalize_mac(mac)?;
        self.target_headphones.iter().find(|h| h.enabled && h.address.eq_ignore_ascii_case(&norm))
    }

    /// Adds or updates a target headphone in the allowlist (e.g. Technics EAH-AZ80).
    /// Returns `Ok(true)` if newly added, `Ok(false)` if an existing MAC entry was updated.
    pub fn register_target_headphone(&mut self, name: &str, mac: &str) -> Result<bool, String> {
        let norm = normalize_mac(mac).ok_or_else(|| format!("invalid Bluetooth MAC address: {mac}"))?;
        let clean_name = name.trim();
        let display = if clean_name.is_empty() { norm.clone() } else { clean_name.to_string() };
        if let Some(existing) = self.target_headphones.iter_mut().find(|h| h.address.eq_ignore_ascii_case(&norm)) {
            existing.name = display;
            existing.enabled = true;
            return Ok(false);
        }
        self.target_headphones.push(TargetHeadphone {
            name: display,
            address: norm,
            enabled: true,
            preferred_codec: self.audio.preferred_codec.clone(),
            notes: "Registered from paired Windows Bluetooth device".into(),
        });
        Ok(true)
    }

    /// Builds a transparent, zero-DSP Classic A2DP LDAC profile for a target headphone.
    /// Automatically uses an independent virtual playback endpoint (`virtual` +
    /// `auto_switch_device: true`) when present so `Speakers (Realtek(R) Audio)`
    /// stays 100% untouched, falling back cleanly to `chrome.exe` per-process loopback.
    pub fn build_transparent_profile(&self, target: &TargetHeadphone) -> bluecaster_core::profiles::Profile {
        self.build_transparent_profile_with_virtual(target, detect_independent_virtual_endpoint().as_ref())
    }

    pub fn build_transparent_profile_with_virtual(
        &self,
        target: &TargetHeadphone,
        virtual_ep: Option<&(String, String)>,
    ) -> bluecaster_core::profiles::Profile {
        let mut p = bluecaster_core::profiles::Profile::default();
        p.name = target.name.clone();
        p.device_address = target.address.clone();
        p.device_name = target.name.clone();
        p.codec = if target.preferred_codec.is_empty() {
            self.audio.preferred_codec.clone()
        } else {
            target.preferred_codec.clone()
        };
        p.quality = if p.codec.eq_ignore_ascii_case("ldac") { self.audio.ldac_quality.clone() } else { "hq".into() };
        // Fixed deterministic LDAC 990 (no ABR oscillation); AAC defaults to iOS-grade
        // VBR 5 unless explicitly forced to CBR (`preferred_codec == "aac" && !adaptive_bitrate`);
        // SBC-XQ ALWAYS carries the 4-frame / 2-DH5 MTU-660 sweet spot — bitpool 38
        // (164 B/frame -> 4 frames = 657/659 B media = 673/679 B 2-DH5, 492 kbps,
        // 93.75 pkt/s — 25% fewer RF packets/sec than bp 43's 125 pkt/s 3-frame
        // cliff, eliminating first-3-second jitter underruns on SBC-only speakers)
        // with adaptive bitpool floor 33 (432 kbps) — even when reached via smart
        // `LDAC -> AAC -> SBC-XQ` fallback (`preferred_codec == "ldac"`).
        p.sbcxq_bitpool = 38;
        p.sbcxq_min_bitpool = 33;
        if p.codec.eq_ignore_ascii_case("sbcxq") {
            p.abr = true;
        } else if p.codec.eq_ignore_ascii_case("aac") {
            p.abr = !(self.audio.preferred_codec.eq_ignore_ascii_case("aac") && !self.audio.adaptive_bitrate);
        } else {
            p.abr = false;
        }
        p.sample_rate = self.audio.preferred_rate_hz;
        p.bit_depth = self.audio.bit_depth;
        if let Some((id, _raw_name)) = virtual_ep {
            // Independent virtual playback endpoint anchored by stable MMDevice ID;
            // dynamically named `<Headphone> (BlueCaster Hi-Fi)` while active and
            // restored to `BlueCaster Hi-Fi Headphones` before hiding on disconnect.
            p.capture_mode = "virtual".into();
            p.audio_device_id = id.clone();
            p.audio_device_name = audio_capture::format_dynamic_endpoint_name(&target.name);
            p.auto_switch_device = true;
        } else {
            p.capture_mode = self.audio.capture_mode.clone();
            if self.audio.capture_mode.eq_ignore_ascii_case("app") {
                p.app_exe = self.audio.target_app.clone();
                p.app_name = if self.audio.target_app.eq_ignore_ascii_case("chrome.exe") {
                    "Google Chrome (chrome.exe)".into()
                } else {
                    self.audio.target_app.clone()
                };
            }
        }
        // Smart codec priority: LDAC 990 -> AAC VBR 5 -> SBC-XQ (Dual Channel) -> SBC fallback
        p.codec_order = vec!["ldac".into(), "aac".into(), "sbcxq".into(), "sbc".into()];
        // Strictly Hi-Fi transparent & zero telephony interference
        p.le_audio = false;
        p.hearing_aid = false;
        p.headset_mic = "off".into();
        p.mic_muted = true;
        // Unified bidirectional Windows taskbar speaker slider <-> AVRCP sync
        // (with OutputMute keeping the laptop's physical speakers silent).
        p.volume_sync = "auto".into();
        if self.audio.zero_dsp_transparent {
            p.media_eq = Default::default();
            p.crossfeed = Default::default();
        }
        p
    }

    /// Synchronizes `ldac_config.json` into BlueCaster's data directory (`settings.json`,
    /// `profiles.json`, `devices.txt`, `hid_devices.txt`). Does NOT touch any driver.
    pub fn sync_to_data_dir(&self, data_dir: &Path) -> std::io::Result<()> {
        let mut settings = bluecaster_core::settings::Settings::load(data_dir);
        settings.le_audio_experimental = false;
        settings.le_mode = bluecaster_core::settings::LE_MODE_CLASSIC.to_owned();
        settings.check_updates_on_startup = false;
        // Critical: disable global `auto_codec` override so fixed profile codec
        // and quality (`LDAC 990`, `AAC VBR 5`, `SBC-XQ`) are never wiped out
        // by `Profile::as_auto()`.
        settings.auto_codec = false;
        // Enable unified bidirectional Windows taskbar speaker slider <-> AVRCP
        // Absolute Volume sync, and isolate the laptop's physical speakers via
        // `OutputMute` (requires `mute_output && volume_mixer && debug_mode`) so
        // speakers stay silent while the Windows master slider stays live.
        settings.volume_sync = true;
        settings.mute_output = true;
        settings.volume_mixer = true;
        settings.debug_mode = true;
        // Never retain a 0-level entry that would connect silent on startup.
        settings.saved_volumes.retain(|_, v| *v > 0);
        settings.adapter_id = self.adapter.instance_id.clone();
        settings.setup_done = true;
        let has_hid = self.ble_hid_devices.iter().any(|d| d.enabled && normalize_mac(&d.address).is_some());
        if has_hid {
            settings.hid_host = true;
        }
        settings.save(data_dir)?;

        let mut profiles = bluecaster_core::profiles::load(data_dir);
        for target in self.target_headphones.iter().filter(|h| h.enabled) {
            let built = self.build_transparent_profile(target);
            if let Some(existing) =
                profiles.iter_mut().find(|p| !p.le_audio && p.device_address.eq_ignore_ascii_case(&target.address))
            {
                *existing = built;
            } else {
                profiles.push(built);
            }
            bluecaster_core::devices::save(data_dir, &target.address, &target.name)?;
        }
        bluecaster_core::profiles::save(data_dir, &profiles)?;

        // Sync BLE HID devices into hid_devices.txt atomically
        let hid_file = bluecaster_core::hid::devices_file(data_dir);
        let mut hid_lines = String::new();
        for dev in self.ble_hid_devices.iter().filter(|d| d.enabled) {
            if let Some(mac) = normalize_mac(&dev.address) {
                let name = dev.name.replace(['|', '\r', '\n'], " ");
                let kind = if dev.address_type.eq_ignore_ascii_case("public") { "le:public" } else { "le:random" };
                hid_lines.push_str(&format!("{mac}|{name}|{kind}\n"));
            }
        }
        win_sys::fs::write_atomic_str(&hid_file, &hid_lines)?;
        Ok(())
    }
}

/// Result of the read-only adapter boot watchdog & WAL journal inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchdogStatus {
    /// Adapter is healthy on native Windows Bluetooth (matching `adapter_pin.json` if configured).
    HealthyNative { label: String, pinned: bool },
    /// Transactional WAL driver journal was left dirty by a crash, force-kill, or power cut.
    DirtyJournal { state: String, instance_id: String },
    /// Transactional WAL driver journal is corrupted or unreadable (refusing silent overwrite).
    CorruptJournal(String),
    /// Adapter is currently bound to WinUSB outside an active BlueCaster Hi-Fi session.
    StrandedOnWinUsb,
    /// Adapter is on an unexpected driver/version or missing pinned LowerFilters.
    UnexpectedDriver {
        inf_name: String,
        version: String,
        service: String,
        lower_filters: Vec<String>,
        problem_code: Option<u32>,
    },
    /// Adapter node not found / not present.
    AdapterMissing(String),
}

impl WatchdogStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            WatchdogStatus::HealthyNative { pinned: true, .. } => "healthy_pinned_native",
            WatchdogStatus::HealthyNative { pinned: false, .. } => "healthy_native",
            WatchdogStatus::DirtyJournal { .. } => "dirty_journal",
            WatchdogStatus::CorruptJournal(_) => "corrupt_journal",
            WatchdogStatus::StrandedOnWinUsb => "stranded_on_winusb",
            WatchdogStatus::UnexpectedDriver { .. } => "unexpected_driver",
            WatchdogStatus::AdapterMissing(_) => "adapter_missing",
        }
    }

    pub fn is_healthy(&self) -> bool {
        matches!(self, WatchdogStatus::HealthyNative { .. })
    }
}

/// Pure classification of an adapter's live `DriverState` against an optional local `AdapterPin`.
pub fn classify_adapter_state(state: &DriverState, pin: Option<&AdapterPin>) -> WatchdogStatus {
    if !state.present {
        return WatchdogStatus::AdapterMissing("adapter not present".into());
    }
    if state.kind == DriverKind::WinUsb {
        return WatchdogStatus::StrandedOnWinUsb;
    }
    if let Some(p) = pin {
        let rec = p.to_driver_record();
        if rec.matches_strict(&state.driver) && state.problem_code.is_none() {
            WatchdogStatus::HealthyNative { label: p.display_label(), pinned: true }
        } else {
            WatchdogStatus::UnexpectedDriver {
                inf_name: state.driver.inf_name.clone(),
                version: state.driver.version.clone(),
                service: state.driver.service.clone(),
                lower_filters: state.driver.lower_filters.clone(),
                problem_code: state.problem_code,
            }
        }
    } else if state.kind == DriverKind::Bluetooth && state.problem_code.is_none() {
        let label = format!("{} {}", state.driver.inf_name, state.driver.version).trim().to_string();
        WatchdogStatus::HealthyNative {
            label: if label.is_empty() { "Native Bluetooth".into() } else { label },
            pinned: false,
        }
    } else {
        WatchdogStatus::UnexpectedDriver {
            inf_name: state.driver.inf_name.clone(),
            version: state.driver.version.clone(),
            service: state.driver.service.clone(),
            lower_filters: state.driver.lower_filters.clone(),
            problem_code: state.problem_code,
        }
    }
}

/// Read-only live inspection of the configured (or auto-discovered) Bluetooth adapter.
pub fn check_adapter_live(cfg: &LdacConfig) -> WatchdogStatus {
    let Some(id) = cfg.effective_instance_id() else {
        return WatchdogStatus::AdapterMissing("no USB Bluetooth adapter configured or detected".into());
    };
    let pin = cfg.effective_pin();
    match driver::driver_state(&id) {
        Ok(state) => classify_adapter_state(&state, pin.as_ref()),
        Err(e) => WatchdogStatus::AdapterMissing(e.to_string()),
    }
}

fn effective_journal_path(data_dir: &Path) -> PathBuf {
    if cfg!(test) {
        return DriverJournal::path_in_data_dir(data_dir);
    }
    DriverJournal::system_journal_path().unwrap_or_else(|| DriverJournal::path_in_data_dir(data_dir))
}

/// Read-only boot watchdog inspection: checks the transactional WAL driver
/// journal first (catching crashes/force-kills/power cuts), then inspects the
/// live USB Bluetooth controller driver state.
pub fn check_boot_watchdog(cfg: &LdacConfig, data_dir: &Path) -> WatchdogStatus {
    let jpath = effective_journal_path(data_dir);
    match DriverJournal::load(&jpath) {
        Ok(Some(journal)) if journal.needs_recovery() => {
            return WatchdogStatus::DirtyJournal {
                state: journal.state.as_str().to_string(),
                instance_id: journal.instance_id,
            };
        }
        Ok(_) => {}
        Err(e) => {
            tracing::error!("boot watchdog: {e}");
            return WatchdogStatus::CorruptJournal(e.to_string());
        }
    }
    check_adapter_live(cfg)
}

/// Returns enabled target headphone MAC addresses as 6-byte display-order arrays.
pub fn target_mac_bytes(cfg: &LdacConfig) -> Vec<[u8; 6]> {
    cfg.target_headphones.iter().filter(|h| h.enabled).filter_map(|h| bt_host::parse_addr(&h.address)).collect()
}

/// Persisted record of Bluetooth MAC addresses whose Windows `BTHENUM` audio /
/// AVRCP / HFP profiles were temporarily quarantined on explicit `Disconnect`
/// (`ManualRestore`), so startup recovery and clean exit always restore them.
const QUARANTINE_FILE: &str = "quarantined_bt_profiles.json";

fn load_quarantined_macs(data_dir: &Path) -> BTreeSet<String> {
    let path = data_dir.join(QUARANTINE_FILE);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return BTreeSet::new();
    };
    serde_json::from_str::<Vec<String>>(&text)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|m| win_sys::bt_profile_guard::normalize_mac_hex(&m))
        .collect()
}

fn save_quarantined_macs(data_dir: &Path, macs: &BTreeSet<String>) {
    let path = data_dir.join(QUARANTINE_FILE);
    if macs.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    let list: Vec<&String> = macs.iter().collect();
    if let Ok(json) = serde_json::to_string_pretty(&list) {
        let _ = win_sys::fs::write_atomic_str(&path, &json);
    }
}

/// Applies `BTHENUM` audio-profile quarantine/unquarantine directly when
/// running elevated, or via the strictly MAC-scoped `GuardBtAudioProfiles`
/// verb on `BlueCasterDriverBroker` when running at Medium Integrity.
fn apply_bt_profile_quarantine(mac_hex: &str, disable: bool) {
    if !cfg!(test) && !win_sys::elevation::is_elevated() {
        let req = win_sys::driver_broker::BrokerRequest::GuardBtAudioProfiles { mac: mac_hex.to_string(), disable };
        match win_sys::driver_broker::BrokerClient::call_service(&req) {
            Ok(resp) if resp.exit_code == 0 => {
                tracing::info!("bt_profile_guard: broker applied disable={disable} cleanly");
                return;
            }
            Ok(resp) => {
                tracing::warn!("bt_profile_guard: broker returned exit {}: {:?}", resp.exit_code, resp.result);
            }
            Err(e) => {
                tracing::debug!("bt_profile_guard: driver broker unavailable ({e}); trying local call");
            }
        }
    }
    let _ = win_sys::bt_profile_guard::set_device_audio_profiles_disabled(mac_hex, disable);
}

/// Temporarily disables Windows' native `BTHENUM` audio / AVRCP / HFP profiles
/// (`110B`, `110C`, `110E`, `111E`) for ONLY the just-disconnected target `mac`
/// right before `bluecaster-driver restore` reloads `BTHUSB`.
///
/// Prevents Windows' native Bluetooth Audio / AVRCP / HFP stack from sending a
/// delayed post-restore reconnection probe that glitches/pauses active phone
/// playback on 1-device-mode earbuds, while leaving `BTHLE` HID peripherals,
/// sibling audio devices, and the host Bluetooth controller untouched.
pub fn quarantine_native_bt_profiles(data_dir: &Path, mac: &str) {
    let Some(mac_hex) = win_sys::bt_profile_guard::normalize_mac_hex(mac) else {
        return;
    };
    apply_bt_profile_quarantine(&mac_hex, true);
    let mut set = load_quarantined_macs(data_dir);
    set.insert(mac_hex);
    save_quarantined_macs(data_dir, &set);
}

/// Re-enables Windows' native `BTHENUM` audio / AVRCP / HFP profiles for `mac`
/// if it was previously quarantined by an explicit `Disconnect` (`ManualRestore`).
/// Fast no-op when `mac` is not quarantined.
pub fn unquarantine_native_bt_profiles(data_dir: &Path, mac: &str) {
    let Some(mac_hex) = win_sys::bt_profile_guard::normalize_mac_hex(mac) else {
        return;
    };
    let mut set = load_quarantined_macs(data_dir);
    if !set.remove(&mac_hex) {
        return;
    }
    apply_bt_profile_quarantine(&mac_hex, false);
    save_quarantined_macs(data_dir, &set);
}

/// True if `mac` currently has its native Windows `BTHENUM` audio profiles
/// quarantined from an earlier explicit `Disconnect` (`ManualRestore`).
pub fn is_mac_quarantined(data_dir: &Path, mac: &str) -> bool {
    let Some(hex) = win_sys::bt_profile_guard::normalize_mac_hex(mac) else {
        return false;
    };
    load_quarantined_macs(data_dir).contains(&hex)
}

/// Restores every MAC previously quarantined in `quarantined_bt_profiles.json`
/// (called on clean shutdown and on startup crash-recovery so Windows native
/// Bluetooth is never left with disabled audio profiles).
pub fn unquarantine_all_native_bt_profiles(data_dir: &Path) {
    let set = load_quarantined_macs(data_dir);
    if set.is_empty() {
        return;
    }
    for mac_hex in &set {
        apply_bt_profile_quarantine(mac_hex, false);
    }
    save_quarantined_macs(data_dir, &BTreeSet::new());
}

/// Single-pass read-only Standby audio state snapshot (zero Bluetooth radio
/// handles and zero `BTHPORT.SYS` IOCTLs in Standby).
#[derive(Debug, Clone, Default)]
pub struct StandbyAudioSnapshot {
    /// Enabled target devices whose native Windows BT A2DP Stereo endpoint
    /// (`0x110B`) is currently `DEVICE_STATE_ACTIVE`.
    pub active_bt_endpoints: Vec<TargetHeadphone>,
    /// First enabled target device whose native Windows BT A2DP Stereo endpoint
    /// is actively carrying non-system user audio (`peak > -66 dBFS`).
    pub active_bt_playback: Option<TargetHeadphone>,
    /// True when Windows' current default multimedia render endpoint (e.g.
    /// `Speakers`, wired USB-C earphones, or BT Stereo) currently has an active
    /// non-system audio session with live per-session peak `> -66 dBFS`.
    pub pc_default_audio_active: bool,
}

/// Samples Windows Core Audio endpoints in a single read-only COM MTA pass.
/// Holds zero Bluetooth radio handles and performs zero `BTHPORT` IOCTLs.
pub fn sample_standby_audio(cfg: &LdacConfig) -> StandbyAudioSnapshot {
    let targets: Vec<(String, String)> =
        cfg.target_headphones.iter().filter(|h| h.enabled).map(|h| (h.address.clone(), h.name.clone())).collect();
    if targets.is_empty() {
        return StandbyAudioSnapshot::default();
    }
    let macs: Vec<String> = targets.iter().map(|(m, _)| m.clone()).collect();
    let Ok(_com) = win_sys::audio_policy::ComApartment::init_mta() else {
        return StandbyAudioSnapshot::default();
    };
    let active_macs = win_sys::audio_policy::active_bt_a2dp_endpoints(&macs);
    let active_bt_endpoints: Vec<TargetHeadphone> =
        active_macs.iter().filter_map(|mac| cfg.find_target(mac).cloned()).collect();
    let active_bt_playback = win_sys::audio_policy::active_bt_playback_targets(&targets)
        .into_iter()
        .find_map(|ep| cfg.find_target(&ep.mac).cloned());
    let pc_default_audio_active =
        active_bt_playback.is_some() || win_sys::audio_policy::active_default_render_playback_peak().is_some();
    StandbyAudioSnapshot { active_bt_endpoints, active_bt_playback, pc_default_audio_active }
}

/// Settled, strictly phone-safe Standby active-PC-audio handover detector
/// (zero `BTHPORT` ACL polling — relies strictly on Windows Core Audio A2DP
/// Stereo endpoints so Bluetooth Classic handshakes & BLE HID coexistence stay
/// 100% undisturbed):
///
/// 1. **Continuous Sustained PC Playback Tracking (`>= 250 ms`, `800 ms` holdover):**
///    Tracks whether Windows' default playback device (wired earphones,
///    `Speakers`, etc.) is outputting sustained non-system user audio (`> -66 dBFS`,
///    strictly excluding Windows notification chimes).
/// 2. **Fresh Native BT A2DP Stereo Arrival While PC Is Playing (`A2dpEndpointActive`):**
///    When `pc_audio_sustained` is already `true` and an allowlisted target device
///    freshly enters `DEVICE_STATE_ACTIVE` (woken in `< 1 ms` by `IMMNotificationClient`),
///    triggers so `resident.rs` immediately shields the native BT endpoint with
///    a transient mute guard, pauses media cleanly, and lets both audio drain
///    and the BT link settle (~250–300 ms) before switching `BTHUSB -> WinUSB`.
/// 3. **Direct BT A2DP Playback (`200 ms`):** Sustained non-system audible audio
///    (`> -66 dBFS`) routed directly to a target device's native BT Stereo endpoint
///    (handles pressing Play AFTER headphones were already connected).
///
/// Strict anti-hijack invariants:
/// - When the PC is silent or paused (`!pc_audio_sustained && active_bt_playback.is_none()`),
///   NEVER triggers — even on fresh BT A2DP endpoint arrivals.
/// - Whenever `pc_audio_sustained` transitions `false -> true`, all already-present
///   A2DP endpoints are seeded into `known_active_a2dp` WITHOUT triggering, so an
///   idle Multipoint headphone on your phone is NEVER hijacked when you play audio
///   on PC speakers or wired earphones.
#[derive(Debug, Default)]
pub struct StandbyAudioDetector {
    seeded: bool,
    known_active_a2dp: BTreeSet<String>,
    /// When continuous non-system PC default audio began.
    pc_audio_since: Option<Instant>,
    /// Last tick where non-system PC default audio was observed (for brief handoff holdover).
    pc_audio_last_seen: Option<Instant>,
    /// True once non-system PC default audio has been sustained for `>= 250 ms`.
    pc_audio_sustained: bool,
    /// Set ONLY when `NativeBtWatcher` detected a freshly arriving target MAC
    /// while `pc_audio_sustained == true` and paused active PC playback BEFORE
    /// Windows `BthA2dp.sys` activated `<Device> Stereo`: `(UPPER_MAC, at, paused_active)`.
    early_arrival_pause: Option<(String, Instant, bool)>,
    pending_direct: Option<(String, Instant)>,
}

impl StandbyAudioDetector {
    pub const PC_AUDIO_SUSTAINED_CONFIRM: Duration = Duration::from_millis(250);
    pub const PC_AUDIO_HOLDOVER: Duration = Duration::from_millis(800);
    pub const DIRECT_BT_CONFIRM: Duration = Duration::from_millis(200);
    pub const EARLY_ARRIVAL_PAUSE_TTL: Duration = Duration::from_secs(6);

    pub fn reset(&mut self) {
        self.seeded = false;
        self.known_active_a2dp.clear();
        self.pc_audio_since = None;
        self.pc_audio_last_seen = None;
        self.pc_audio_sustained = false;
        self.early_arrival_pause = None;
        self.pending_direct = None;
    }

    /// True while confirming direct BT playback (tightens Standby poll to `50 ms`).
    pub fn is_pending(&self) -> bool {
        self.pending_direct.is_some()
    }

    /// True when Windows' default playback device is already outputting
    /// sustained (`>= 250 ms`) non-system user audio (arms the pre-endpoint
    /// early pause guard and burst shield; strictly `false` when PC is
    /// silent/paused so phone sessions are never touched).
    pub fn is_pc_audio_sustained(&self) -> bool {
        self.pc_audio_sustained
    }

    /// True if `mac` already had an active native Windows BT A2DP Stereo
    /// endpoint on the last Standby poll.
    pub fn is_known_active_a2dp(&self, mac: &str) -> bool {
        self.known_active_a2dp.contains(&mac.to_ascii_uppercase())
    }

    /// Records that active PC playback was proactively paused on early `BTHPORT`
    /// ACL/L2CAP arrival for `mac` BEFORE `<Device> Stereo` became active.
    pub fn note_early_arrival_pause(&mut self, mac: &str, paused_active: bool, now: Instant) {
        self.early_arrival_pause = Some((mac.to_ascii_uppercase(), now, paused_active));
    }

    /// True if an unexpired early-arrival pause is already recorded for `mac`.
    pub fn has_fresh_early_pause(&self, mac: &str, now: Instant) -> bool {
        let upper = mac.to_ascii_uppercase();
        self.early_arrival_pause.as_ref().is_some_and(|(m, at, _)| {
            *m == upper && now.saturating_duration_since(*at) <= Self::EARLY_ARRIVAL_PAUSE_TTL
        })
    }

    /// True if any unexpired early-arrival pause is currently awaiting Windows
    /// native BT A2DP endpoint activation (keeps the routing shield armed).
    pub fn has_any_early_pause(&self, now: Instant) -> bool {
        self.early_arrival_pause
            .as_ref()
            .is_some_and(|(_, at, _)| now.saturating_duration_since(*at) <= Self::EARLY_ARRIVAL_PAUSE_TTL)
    }

    /// Consumes and returns whether the early-arrival pause for `mac` actually
    /// paused active media (preserves the flyout paused banner).
    pub fn take_early_pause_active(&mut self, mac: &str, now: Instant) -> bool {
        let upper = mac.to_ascii_uppercase();
        if let Some((m, at, active)) = self.early_arrival_pause.as_ref()
            && *m == upper
            && now.saturating_duration_since(*at) <= Self::EARLY_ARRIVAL_PAUSE_TTL
        {
            let active = *active;
            self.early_arrival_pause = None;
            return active;
        }
        false
    }

    pub fn poll(
        &mut self,
        snapshot: &StandbyAudioSnapshot,
        is_cooldown: impl Fn(&str) -> bool,
        now: Instant,
    ) -> Option<(TargetHeadphone, BtConnectSource)> {
        let current_a2dp: BTreeSet<String> =
            snapshot.active_bt_endpoints.iter().map(|t| t.address.to_ascii_uppercase()).collect();

        // Update continuous sustained PC playback state (strictly non-system audio).
        if snapshot.pc_default_audio_active {
            let since = *self.pc_audio_since.get_or_insert(now);
            self.pc_audio_last_seen = Some(now);
            if now.saturating_duration_since(since) >= Self::PC_AUDIO_SUSTAINED_CONFIRM {
                self.pc_audio_sustained = true;
            }
        } else if self.pc_audio_sustained
            && self
                .pc_audio_last_seen
                .is_some_and(|last| now.saturating_duration_since(last) <= Self::PC_AUDIO_HOLDOVER)
        {
            // Keep armed across brief quiet passages or Windows default-output switch gaps.
        } else {
            self.pc_audio_since = None;
            self.pc_audio_last_seen = None;
            self.pc_audio_sustained = false;
        }

        // Expire stale early-arrival pause entries.
        if self
            .early_arrival_pause
            .as_ref()
            .is_some_and(|(_, at, _)| now.saturating_duration_since(*at) > Self::EARLY_ARRIVAL_PAUSE_TTL)
        {
            self.early_arrival_pause = None;
        }

        // First Standby poll seeds known endpoints cleanly (never fires during
        // silent/paused PC). Once PC media IS playing sustained non-system audio
        // (`pc_audio_sustained == true`) — OR right after `NativeBtWatcher`
        // proactively paused playing media for an arriving target — ANY active
        // native Windows BT A2DP target (not in cooldown) upgrades to Bluetooth
        // Hi-Fi. This handles BOTH:
        //  - Powering on a device while already playing on wired earphones/speakers
        //    (Layer 1 early pause -> zero blast -> A2dpEndpointActive), AND
        //  - Connecting a device to Windows native BT while PC is silent, then
        //    pressing Play on wired earphones/speakers (e.g. Emberton II off ->
        //    EAH-AZ80 connects -> Play on wired earphones).
        // When PC is silent/paused (`!pc_audio_sustained && !has_any_early_pause`),
        // NEVER triggers, preserving 100% protection against hijacking phone links.
        if !self.seeded {
            self.known_active_a2dp = current_a2dp;
            self.seeded = true;
        } else if self.pc_audio_sustained || self.has_any_early_pause(now) {
            // Prefer freshly arrived endpoints first, then any already-connected
            // native Windows BT target once PC audio is genuinely sustained.
            let candidate = snapshot
                .active_bt_endpoints
                .iter()
                .find(|t| {
                    let mac = t.address.to_ascii_uppercase();
                    let armed_for_mac = self.pc_audio_sustained || self.has_fresh_early_pause(&mac, now);
                    armed_for_mac && !self.known_active_a2dp.contains(&mac) && !is_cooldown(&mac)
                })
                .or_else(|| {
                    if !self.pc_audio_sustained {
                        return None;
                    }
                    snapshot.active_bt_endpoints.iter().find(|t| {
                        let mac = t.address.to_ascii_uppercase();
                        !is_cooldown(&mac)
                    })
                });
            self.known_active_a2dp = current_a2dp;
            if let Some(target) = candidate {
                self.pending_direct = None;
                return Some((target.clone(), BtConnectSource::A2dpEndpointActive));
            }
        } else {
            self.known_active_a2dp = current_a2dp;
        }

        // Direct audible non-system audio on target's native BT A2DP Stereo endpoint
        // (handles pressing Play AFTER headphones were already connected).
        let Some(target) = snapshot.active_bt_playback.as_ref().filter(|t| !is_cooldown(&t.address)) else {
            self.pending_direct = None;
            return None;
        };

        let mac = target.address.to_ascii_uppercase();
        if self.pc_audio_sustained {
            self.pending_direct = None;
            return Some((target.clone(), BtConnectSource::A2dpPlaybackActive));
        }
        match &self.pending_direct {
            Some((prev_mac, since)) if *prev_mac == mac => {
                if now.saturating_duration_since(*since) >= Self::DIRECT_BT_CONFIRM {
                    self.pending_direct = None;
                    Some((target.clone(), BtConnectSource::A2dpPlaybackActive))
                } else {
                    None
                }
            }
            _ => {
                self.pending_direct = Some((mac, now));
                None
            }
        }
    }
}

/// Sustained-playback confirmation gate (`250 ms`) on Windows native A2DP
/// Stereo audio before initiating Standby → WinUSB takeover. Filters out
/// sub-quarter-second UI blips and ignores silent/idle endpoints completely,
/// ensuring automatic LDAC switching only occurs on genuine PC audio output.
#[cfg(test)]
#[derive(Debug, Default)]
pub struct MultipointPlaybackGate {
    pending: Option<(String, Instant)>,
}

#[cfg(test)]
impl MultipointPlaybackGate {
    pub const CONFIRM_DURATION: Duration = Duration::from_millis(250);

    /// Feeds the currently active native Windows A2DP playback target (if any).
    /// Returns `Some(target)` once the same target has had sustained audible
    /// non-system Windows audio for at least [`CONFIRM_DURATION`].
    pub fn poll(&mut self, active: Option<TargetHeadphone>, now: Instant) -> Option<TargetHeadphone> {
        let Some(target) = active else {
            self.pending = None;
            return None;
        };
        let mac = target.address.to_ascii_uppercase();
        match &self.pending {
            Some((prev_mac, since)) if *prev_mac == mac => {
                if now.saturating_duration_since(*since) >= Self::CONFIRM_DURATION {
                    self.pending = None;
                    Some(target)
                } else {
                    None
                }
            }
            _ => {
                self.pending = Some((mac, now));
                None
            }
        }
    }
}

/// Fast multi-signal standby detection for enabled `target_headphones` only:
/// combines direct kernel `IOCTL_BTH_GET_DEVICE_INFO`, targeted single-MAC
/// `BluetoothGetDeviceInfo`, and PnP `DEVPKEY_Aep_IsConnected`.
pub fn connected_native_targets_fast(cfg: &LdacConfig) -> Vec<(TargetHeadphone, BtConnectSource)> {
    let macs = target_mac_bytes(cfg);
    if macs.is_empty() {
        return Vec::new();
    }
    let instance_id = cfg.effective_instance_id().unwrap_or_default();
    win_sys::bt_watch::connected_targets_fast(&instance_id, &macs)
        .into_iter()
        .filter_map(|ev| {
            let addr = ev.address_string();
            cfg.find_target(&addr).cloned().map(|target| (target, ev.source))
        })
        .collect()
}

/// Read-only query of Windows paired devices matching enabled `target_headphones`
/// that are currently connected in native Windows Bluetooth mode.
pub fn connected_native_targets(cfg: &LdacConfig) -> Vec<TargetHeadphone> {
    let fast = connected_native_targets_fast(cfg);
    if !fast.is_empty() {
        return fast.into_iter().map(|(t, _)| t).collect();
    }
    let Ok(paired) = win_sys::bt_paired::paired_devices() else {
        return Vec::new();
    };
    paired.into_iter().filter(|d| d.connected).filter_map(|d| cfg.find_target(&d.address_string()).cloned()).collect()
}

/// Read-only discovery of paired Windows A2DP audio devices NOT yet in `target_headphones`
/// (e.g. Technics EAH-AZ80 right after pairing in Windows Settings).
pub fn unregistered_paired_audio_devices(cfg: &LdacConfig) -> Vec<win_sys::bt_paired::PairedDevice> {
    let Ok(paired) = win_sys::bt_paired::paired_devices() else {
        return Vec::new();
    };
    paired.into_iter().filter(|d| d.is_a2dp_sink() && cfg.find_target(&d.address_string()).is_none()).collect()
}

/// Pure event-driven auto-switch state machine (no I/O, 100% unit-testable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchPhase {
    NativeIdle,
    SwitchingToLdac {
        target: TargetHeadphone,
    },
    LdacActive {
        target: TargetHeadphone,
        /// True once the session reached `StreamState::Streaming` at least once
        /// (avoids auto-restoring during initial headphone connection handshake).
        has_streamed: bool,
        /// Timestamp when the WinUSB connect attempt began (`has_streamed == false`).
        /// If `StreamState::Streaming` is not reached within `connect_timeout` (12 s),
        /// automatically aborts and restores native Windows Bluetooth.
        connecting_since: Option<Instant>,
        /// Start timestamp of an external headphone disconnect.
        disconnected_since: Option<Instant>,
        /// True when the disconnect was an explicit remote power-off / charging-case
        /// termination (`HCI 0x13` / `status.device_off`), using the fast 400 ms
        /// debounce instead of the 3.5 s link-loss debounce.
        disconnect_device_off: bool,
        /// Suppresses disconnect detection during intentional local codec or
        /// device switches initiated by the user.
        local_switch_until: Option<Instant>,
    },
    RestoringNative,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchInput {
    NativeTargetConnected(TargetHeadphone),
    /// Tracks an active WinUSB headphone session launched directly (e.g.
    /// `--connect-device` or tray connect while already on WinUSB) so
    /// headphone disconnect still auto-restores native Windows Bluetooth.
    AdoptWinUsbSession(TargetHeadphone),
    DriverSwitchOk,
    DriverSwitchFailed(String),
    /// Driver switch completed and BTstack finished HCI initialization (`t2_hci_ready`).
    /// Refreshes the connect-timeout deadline so cold-start guard/WinUSB overhead
    /// never steals time from Bluetooth paging and connection retries.
    LdacHciReady,
    /// Intentional local codec/device reconnect (ignored by disconnect timer).
    LocalSwitchStarted,
    LdacStreamConnected,
    /// Headphone actively refused or failed connection before `Streaming` was ever
    /// reached (e.g. `0x13 Remote User Terminated Connection` / `0x6a` because the
    /// earbuds are currently streaming audio on a phone). Aborts immediately instead
    /// of waiting for the 12 s connect timeout.
    LdacConnectFailed {
        reason: String,
    },
    /// Headphone stream left `Streaming`; `device_off` is true when BTstack
    /// observed remote power-off / charging-case termination (`status.device_off`).
    LdacStreamDisconnected {
        device_off: bool,
    },
    ManualConnect(TargetHeadphone),
    ManualRestore,
    DriverRestoreOk,
    DriverRestoreFailed(String),
    Tick,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwitchAction {
    SwitchToWinUsbAndConnect(TargetHeadphone),
    StartLdacStream(TargetHeadphone),
    StopStreamAndRestoreAdapter,
    Notify(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreKind {
    /// Headphones powered off / placed into charging case (already off -> global BTHUSB settle).
    AutoDisconnect,
    /// Headphone explicitly refused connection during handshake (e.g. `0x13`/`0x6a`,
    /// busy streaming on phone) -> immediate abort without pausing PC media + latch.
    ConnectRefused,
    /// Target headphone failed to reach `Streaming` within `connect_timeout` (12 s) ->
    /// auto-rollback to native Windows Bluetooth without pausing PC media + latch.
    ConnectTimeout,
    /// User explicitly clicked Restore Native BT (headphones may still be powered on -> 15 s cooldown).
    Manual,
}

/// Millisecond breakdown of an auto-switch handover from standby detection
/// through WinUSB switch, HCI bring-up, and active A2DP streaming.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoverSummary {
    pub total_ms: u128,
    pub t0_to_t1_ms: Option<u128>,
    pub t1_to_t2_ms: Option<u128>,
    pub t2_to_t3_ms: Option<u128>,
}

/// Tracks stage timestamps (`t0_detected` -> `t1_winusb_ready` -> `t2_hci_ready`
/// -> `t3_a2dp_streaming`) for each headphone handover so WH-1000XM4 vs EAH-AZ80
/// detection and transition latencies are directly observable in `core.log`.
#[derive(Debug, Clone)]
pub struct HandoverTimer {
    pub target_name: String,
    pub target_address: String,
    pub source: String,
    pub t0_detected: Instant,
    pub t1_winusb_ready: Option<Instant>,
    pub t2_hci_ready: Option<Instant>,
    pub t3_a2dp_streaming: Option<Instant>,
}

impl HandoverTimer {
    pub fn start(target: &TargetHeadphone, source: &str, now: Instant) -> Self {
        tracing::info!("handover[t0_detected]: target=\"{}\" ({}) source={}", target.name, target.address, source);
        Self {
            target_name: target.name.clone(),
            target_address: target.address.clone(),
            source: source.to_string(),
            t0_detected: now,
            t1_winusb_ready: None,
            t2_hci_ready: None,
            t3_a2dp_streaming: None,
        }
    }

    pub fn mark_winusb_ready(&mut self, now: Instant) -> Option<u128> {
        if self.t1_winusb_ready.is_some() {
            return None;
        }
        self.t1_winusb_ready = Some(now);
        let dt = now.saturating_duration_since(self.t0_detected).as_millis();
        tracing::info!(
            "handover[t1_winusb_ready]: target=\"{}\" ({}) +{} ms since t0_detected",
            self.target_name,
            self.target_address,
            dt
        );
        Some(dt)
    }

    pub fn mark_hci_ready(&mut self, now: Instant) -> Option<u128> {
        if self.t2_hci_ready.is_some() {
            return None;
        }
        self.t2_hci_ready = Some(now);
        let since_t0 = now.saturating_duration_since(self.t0_detected).as_millis();
        let since_t1 = self.t1_winusb_ready.map(|t1| now.saturating_duration_since(t1).as_millis());
        tracing::info!(
            "handover[t2_hci_ready]: target=\"{}\" ({}) +{} ms since t0_detected (t1->t2={} ms)",
            self.target_name,
            self.target_address,
            since_t0,
            since_t1.map_or_else(|| "n/a".into(), |v| v.to_string())
        );
        Some(since_t0)
    }

    pub fn mark_a2dp_streaming(&mut self, now: Instant) -> Option<HandoverSummary> {
        if self.t3_a2dp_streaming.is_some() {
            return None;
        }
        self.t3_a2dp_streaming = Some(now);
        let total_ms = now.saturating_duration_since(self.t0_detected).as_millis();
        let t0_to_t1_ms = self.t1_winusb_ready.map(|t1| t1.saturating_duration_since(self.t0_detected).as_millis());
        let t1_to_t2_ms = match (self.t1_winusb_ready, self.t2_hci_ready) {
            (Some(t1), Some(t2)) => Some(t2.saturating_duration_since(t1).as_millis()),
            _ => None,
        };
        let t2_to_t3_ms = self.t2_hci_ready.map(|t2| now.saturating_duration_since(t2).as_millis());
        let fmt = |v: Option<u128>| v.map_or_else(|| "n/a".into(), |m| format!("{m} ms"));
        tracing::info!(
            "handover[t3_a2dp_streaming]: target=\"{}\" ({}) source={} total={} ms (t0->t1={}, t1->t2={}, t2->t3={})",
            self.target_name,
            self.target_address,
            self.source,
            total_ms,
            fmt(t0_to_t1_ms),
            fmt(t1_to_t2_ms),
            fmt(t2_to_t3_ms)
        );
        Some(HandoverSummary { total_ms, t0_to_t1_ms, t1_to_t2_ms, t2_to_t3_ms })
    }
}

pub struct AutoSwitchMachine {
    pub phase: SwitchPhase,
    pub auto_enabled: bool,
    pub disconnect_debounce: Duration,
    pub connect_timeout: Duration,
    pub reconnect_cooldown: Duration,
    /// Brief global post-restore `BTHUSB` settle window (3 s) across all targets
    /// so Windows PnP re-enumeration noise cannot fire a phantom handover.
    global_settle_until: Option<Instant>,
    /// Per-MAC cooldown deadlines so restoring after one headphone powers off
    /// or fails to connect never loops or permanently blocks another headset.
    mac_cooldowns: BTreeMap<String, Instant>,
    /// Tracks which device and reason triggered `RestoringNative`.
    pending_restore: Option<(String, RestoreKind)>,
}

impl AutoSwitchMachine {
    pub fn new(cfg: &AutoSwitchConfig) -> Self {
        AutoSwitchMachine {
            phase: SwitchPhase::NativeIdle,
            auto_enabled: cfg.enabled,
            disconnect_debounce: cfg.effective_disconnect_debounce(),
            connect_timeout: cfg.effective_connect_timeout(),
            reconnect_cooldown: Duration::from_secs(cfg.reconnect_cooldown_secs),
            global_settle_until: None,
            mac_cooldowns: BTreeMap::new(),
            pending_restore: None,
        }
    }

    /// True if the in-progress restore should pause active PC media before
    /// switching audio back to Speakers (true for active-session disconnect or
    /// manual restore; false for failed/refused connects that never switched audio).
    pub fn should_pause_media_on_restore(&self) -> bool {
        matches!(self.pending_restore, Some((_, RestoreKind::AutoDisconnect | RestoreKind::Manual)))
    }

    /// Returns the Bluetooth MAC address whose native Windows `BTHENUM` audio /
    /// AVRCP / HFP profiles should be quarantined right before `BTHUSB` reloads
    /// so Windows cannot send a post-restore reconnection/AVRCP/HFP probe while
    /// the user switches the device to their phone (`ManualRestore` only).
    pub fn quarantine_mac_on_restore(&self) -> Option<&str> {
        match &self.pending_restore {
            Some((mac, RestoreKind::Manual)) => Some(mac.as_str()),
            _ => None,
        }
    }

    /// Returns the Bluetooth MAC address leaving WinUSB during an automatic
    /// (non-manual) restore (`AutoDisconnect`, `ConnectRefused`, `ConnectTimeout`)
    /// so any earlier manual quarantine on it is cleared while `BTHUSB` is unloaded.
    pub fn unquarantine_mac_on_restore(&self) -> Option<&str> {
        match &self.pending_restore {
            Some((mac, RestoreKind::AutoDisconnect | RestoreKind::ConnectRefused | RestoreKind::ConnectTimeout)) => {
                Some(mac.as_str())
            }
            _ => None,
        }
    }

    /// Returns the Bluetooth MAC address when `RestoringNative` is rolling
    /// back a failed or timed-out automatic/manual connect (`ConnectRefused` or
    /// `ConnectTimeout`) so any `AudioSes`-persisted mute from pre-takeover
    /// shielding can be cleared after `BTHUSB` reloads.
    pub fn rollback_target_mac_on_restore(&self) -> Option<&str> {
        match &self.pending_restore {
            Some((mac, RestoreKind::ConnectRefused | RestoreKind::ConnectTimeout)) => Some(mac.as_str()),
            _ => None,
        }
    }

    /// True if `mac` is currently blocked by the global post-restore settle
    /// guard or its per-MAC reconnect cooldown.
    pub fn is_mac_in_cooldown(&self, mac: &str, now: Instant) -> bool {
        self.in_cooldown(mac, now)
    }

    pub fn is_switching(&self) -> bool {
        matches!(self.phase, SwitchPhase::SwitchingToLdac { .. } | SwitchPhase::RestoringNative)
    }

    pub fn active_target(&self) -> Option<&TargetHeadphone> {
        match &self.phase {
            SwitchPhase::SwitchingToLdac { target } | SwitchPhase::LdacActive { target, .. } => Some(target),
            _ => None,
        }
    }

    /// True while AX200 has switched to WinUSB for a target headphone and
    /// A2DP streaming has not yet been established (`has_streamed == false`).
    #[cfg(test)]
    pub fn connecting_target(&self) -> Option<&TargetHeadphone> {
        match &self.phase {
            SwitchPhase::LdacActive { target, has_streamed: false, .. } => Some(target),
            _ => None,
        }
    }

    /// True while inside the post-restore `BTHUSB` PnP settle guard window.
    pub fn in_post_restore_settle(&self, now: Instant) -> bool {
        self.global_settle_until.is_some_and(|until| now < until)
    }

    fn set_mac_cooldown(&mut self, mac: &str, until: Instant) {
        self.mac_cooldowns.insert(mac.to_ascii_uppercase(), until);
    }

    fn in_cooldown(&self, mac: &str, now: Instant) -> bool {
        self.in_post_restore_settle(now)
            || self.mac_cooldowns.get(&mac.to_ascii_uppercase()).is_some_and(|&until| now < until)
    }

    pub fn handle(&mut self, input: SwitchInput, now: Instant) -> Vec<SwitchAction> {
        let mut actions = Vec::new();
        match input {
            SwitchInput::NativeTargetConnected(target) => {
                if !self.auto_enabled || self.phase != SwitchPhase::NativeIdle {
                    return actions;
                }
                if self.in_cooldown(&target.address, now) {
                    return actions;
                }
                self.phase = SwitchPhase::SwitchingToLdac { target: target.clone() };
                actions.push(SwitchAction::Notify(format!(
                    "Detected {} — switching Bluetooth adapter to Hi-Fi mode",
                    target.name
                )));
                actions.push(SwitchAction::SwitchToWinUsbAndConnect(target));
            }
            SwitchInput::AdoptWinUsbSession(target) => match &mut self.phase {
                SwitchPhase::NativeIdle => {
                    self.mac_cooldowns.remove(&target.address.to_ascii_uppercase());
                    self.phase = SwitchPhase::LdacActive {
                        target,
                        has_streamed: false,
                        connecting_since: Some(now),
                        disconnected_since: None,
                        disconnect_device_off: false,
                        local_switch_until: None,
                    };
                }
                SwitchPhase::LdacActive {
                    target: cur,
                    disconnected_since,
                    disconnect_device_off,
                    local_switch_until,
                    ..
                } => {
                    *cur = target;
                    *disconnected_since = None;
                    *disconnect_device_off = false;
                    *local_switch_until = Some(now + LOCAL_SWITCH_GRACE);
                }
                _ => {}
            },
            SwitchInput::ManualConnect(target) => {
                if self.phase != SwitchPhase::NativeIdle {
                    return actions;
                }
                self.global_settle_until = None;
                self.mac_cooldowns.remove(&target.address.to_ascii_uppercase());
                self.phase = SwitchPhase::SwitchingToLdac { target: target.clone() };
                actions.push(SwitchAction::SwitchToWinUsbAndConnect(target));
            }
            SwitchInput::DriverSwitchOk => {
                if let SwitchPhase::SwitchingToLdac { target } = &self.phase {
                    let target = target.clone();
                    self.phase = SwitchPhase::LdacActive {
                        target: target.clone(),
                        has_streamed: false,
                        connecting_since: Some(now),
                        disconnected_since: None,
                        disconnect_device_off: false,
                        local_switch_until: None,
                    };
                    actions.push(SwitchAction::StartLdacStream(target));
                }
            }
            SwitchInput::DriverSwitchFailed(reason) => {
                if let SwitchPhase::SwitchingToLdac { target } = &self.phase {
                    let mac = target.address.clone();
                    self.phase = SwitchPhase::NativeIdle;
                    self.set_mac_cooldown(&mac, now + self.reconnect_cooldown);
                    actions.push(SwitchAction::Notify(format!(
                        "BlueCaster Hi-Fi switch aborted ({reason}); staying on native Windows Bluetooth"
                    )));
                }
            }
            SwitchInput::LdacHciReady => {
                if let SwitchPhase::LdacActive { has_streamed: false, connecting_since, .. } = &mut self.phase {
                    *connecting_since = Some(now);
                }
            }
            SwitchInput::LocalSwitchStarted => {
                if let SwitchPhase::LdacActive {
                    disconnected_since, disconnect_device_off, local_switch_until, ..
                } = &mut self.phase
                {
                    *disconnected_since = None;
                    *disconnect_device_off = false;
                    *local_switch_until = Some(now + LOCAL_SWITCH_GRACE);
                }
            }
            SwitchInput::LdacStreamConnected => {
                if let SwitchPhase::LdacActive {
                    has_streamed,
                    connecting_since,
                    disconnected_since,
                    disconnect_device_off,
                    local_switch_until,
                    ..
                } = &mut self.phase
                {
                    *has_streamed = true;
                    *connecting_since = None;
                    *disconnected_since = None;
                    *disconnect_device_off = false;
                    *local_switch_until = None;
                }
            }
            SwitchInput::LdacConnectFailed { reason } => {
                if let SwitchPhase::LdacActive { target, has_streamed: false, .. } = &self.phase {
                    let mac = target.address.clone();
                    let name = target.name.clone();
                    self.phase = SwitchPhase::RestoringNative;
                    self.pending_restore = Some((mac, RestoreKind::ConnectRefused));
                    actions.push(SwitchAction::Notify(format!(
                        "{name} busy or refused connection ({reason}) — restoring native Windows Bluetooth"
                    )));
                    actions.push(SwitchAction::StopStreamAndRestoreAdapter);
                }
            }
            SwitchInput::LdacStreamDisconnected { device_off } => {
                if let SwitchPhase::LdacActive {
                    has_streamed,
                    disconnected_since,
                    disconnect_device_off,
                    local_switch_until,
                    ..
                } = &mut self.phase
                {
                    if !*has_streamed {
                        return actions;
                    }
                    if device_off {
                        // Remote power-off / charging-case disconnect overrides any local switch grace
                        *local_switch_until = None;
                        *disconnect_device_off = true;
                    } else if local_switch_until.is_some_and(|until| now < until) {
                        return actions;
                    }
                    if disconnected_since.is_none() {
                        *disconnected_since = Some(now);
                    }
                }
            }
            SwitchInput::Tick => {
                let restore_trigger =
                    match &self.phase {
                        // Connect-timeout watchdog: if A2DP streaming was never established
                        // within `connect_timeout` (12 s), abort and roll back to native BT.
                        SwitchPhase::LdacActive {
                            target, has_streamed: false, connecting_since: Some(since), ..
                        } if now.duration_since(*since) >= self.connect_timeout => Some((
                            target.address.clone(),
                            RestoreKind::ConnectTimeout,
                            format!(
                                "{} did not connect within {} s — restoring native Windows Bluetooth",
                                target.name,
                                self.connect_timeout.as_secs()
                            ),
                        )),
                        // External headphone disconnect after streaming was active:
                        // explicit power-off / charging-case (`device_off`) restores after 400 ms
                        // (saving ~3.1 s when switching to another headphone), whereas unexpected
                        // link drops wait the full `disconnect_debounce` (3.5 s).
                        SwitchPhase::LdacActive {
                            target,
                            has_streamed: true,
                            disconnected_since: Some(since),
                            disconnect_device_off,
                            local_switch_until,
                            ..
                        } => {
                            let debounce = if *disconnect_device_off {
                                DEVICE_OFF_DISCONNECT_DEBOUNCE.min(self.disconnect_debounce)
                            } else {
                                self.disconnect_debounce
                            };
                            if local_switch_until.is_some_and(|until| now < until) {
                                None
                            } else if now.duration_since(*since) >= debounce {
                                Some((
                                    target.address.clone(),
                                    RestoreKind::AutoDisconnect,
                                    "Headphones disconnected — restoring native Windows Bluetooth".into(),
                                ))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    };
                if let Some((mac, kind, msg)) = restore_trigger {
                    self.phase = SwitchPhase::RestoringNative;
                    self.pending_restore = Some((mac, kind));
                    actions.push(SwitchAction::Notify(msg));
                    actions.push(SwitchAction::StopStreamAndRestoreAdapter);
                }
            }
            SwitchInput::ManualRestore => {
                let mac = match &self.phase {
                    SwitchPhase::LdacActive { target, .. } | SwitchPhase::SwitchingToLdac { target } => {
                        Some(target.address.clone())
                    }
                    _ => None,
                };
                if let Some(mac) = mac {
                    self.phase = SwitchPhase::RestoringNative;
                    self.pending_restore = Some((mac, RestoreKind::Manual));
                    actions.push(SwitchAction::StopStreamAndRestoreAdapter);
                }
            }
            SwitchInput::DriverRestoreOk => {
                self.phase = SwitchPhase::NativeIdle;
                // Always enforce global post-restore BTHUSB settle guard across
                // ALL targets so Windows PnP re-enumeration cannot fire a phantom trigger.
                self.global_settle_until = Some(now + POST_RESTORE_SETTLE);
                if let Some((mac, kind)) = self.pending_restore.take() {
                    let cd = match kind {
                        RestoreKind::AutoDisconnect => AUTO_RESTORE_SETTLE.min(self.reconnect_cooldown),
                        RestoreKind::ConnectRefused | RestoreKind::ConnectTimeout | RestoreKind::Manual => {
                            self.reconnect_cooldown
                        }
                    };
                    if !cd.is_zero() {
                        self.set_mac_cooldown(&mac, now + cd);
                    }
                }
                actions.push(SwitchAction::Notify("Restored native Windows Bluetooth".into()));
            }
            SwitchInput::DriverRestoreFailed(reason) => {
                if matches!(self.phase, SwitchPhase::RestoringNative) {
                    self.phase = SwitchPhase::NativeIdle;
                    self.global_settle_until = Some(now + POST_RESTORE_SETTLE);
                    if let Some((mac, _)) = self.pending_restore.take() {
                        self.set_mac_cooldown(&mac, now + self.reconnect_cooldown);
                    }
                    actions.push(SwitchAction::Notify(format!(
                        "Bluetooth driver restore failed ({reason}) — click Restore Native BT or run the emergency restore script"
                    )));
                }
            }
        }
        actions
    }
}

/// Runs CLI diagnostics/setup (`--ldac-dry-run`, `--ldac-list-paired`,
/// `--ldac-add-device`, `--ldac-setup-virtual-audio`). Returns `Some(exit_code)`
/// if one of these flags was handled.
pub fn dispatch_cli(args: &[String]) -> Option<i32> {
    if let Some(ws_data) = discover_workspace_data_dir() {
        bluecaster_core::paths::set_default_config_dir(ws_data);
    }
    if args.iter().any(|a| a == ARG_DRY_RUN) {
        win_sys::console::attach_parent();
        return Some(run_dry_run());
    }
    if args.iter().any(|a| a == ARG_LIST_PAIRED) {
        win_sys::console::attach_parent();
        return Some(run_list_paired());
    }
    if args.iter().any(|a| a == ARG_SETUP_VIRTUAL_AUDIO) {
        win_sys::console::attach_parent();
        return Some(run_setup_virtual_audio());
    }
    if let Some(pos) = args.iter().position(|a| a == ARG_ADD_DEVICE) {
        win_sys::console::attach_parent();
        let mac = args.get(pos + 1).map(String::as_str).unwrap_or("");
        let name = args.get(pos + 2).map(String::as_str).unwrap_or("");
        return Some(run_add_device(mac, name));
    }
    None
}

/// One-shot setup helper invoked by `Install-VirtualAudioEndpoint.ps1`:
/// 1. Permanently hides inferior `CABLE Input (VB-Audio Virtual Cable)`.
/// 2. Locates `CABLE In 16ch (VB-Audio Virtual Cable)`, temporarily ensures it
///    is active to set its format to 2-channel stereo, 24-bit, 48000 Hz via
///    `IPolicyConfig::SetDeviceFormat`.
/// 3. Restores real default playback (`Speakers (Realtek(R) Audio)`) and hides
///    `CABLE In 16ch` while idle so zero `CABLE` devices clutter the tray menu.
/// 4. Syncs `ldac_config.json` -> `profiles.json` targeting `CABLE In 16ch`.
fn run_setup_virtual_audio() -> i32 {
    let hidden_inputs = audio_capture::ensure_inferior_cable_input_hidden();
    let Some(cable_16ch) = audio_capture::find_vb_cable_16ch_endpoint() else {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "ok": false,
                "error": "CABLE In 16ch (VB-Audio Virtual Cable) endpoint not found",
                "hidden_cable_inputs": hidden_inputs,
            }))
            .unwrap_or_else(|_| "{}".into())
        );
        return 1;
    };

    let prev_default = audio_capture::default_render_device()
        .filter(|id| !audio_capture::is_any_vb_cable_id(id))
        .or_else(|| audio_capture::pick_non_virtual_fallback_render_device(Some(&cable_16ch.id)));

    // Temporarily ensure active so SetDeviceFormat & Exclusive/APO policies succeed cleanly
    let unhide_ok = audio_capture::set_endpoint_visibility(&cable_16ch.id, true).is_ok();
    let format_res = audio_capture::set_device_stereo_24bit_48khz(&cable_16ch.id);
    let format_ok = format_res.is_ok();
    let format_err = format_res.err().map(|e| e.to_string());
    let hifi_policy = audio_capture::configure_endpoint_hifi_policy(&cable_16ch.id, true).ok();
    let vb_low_latency_ok = audio_capture::configure_vb_cable_low_latency();
    let vb_cable_cfg = audio_capture::read_vb_cable_latency_config();
    if let Some(cap_id) = audio_capture::paired_capture_device(&cable_16ch.id) {
        let _ = audio_capture::set_device_stereo_24bit_48khz(&cap_id);
        let _ = audio_capture::configure_endpoint_hifi_policy(&cap_id, false);
    }

    // Restore real default playback device and hide CABLE In 16ch while idle
    audio_capture::deactivate_vb_cable_16ch_for_idle(prev_default.as_deref());

    let cfg_path = config_path();
    let cfg = LdacConfig::load(&cfg_path);
    let data_dir = bluecaster_core::paths::config_dir();
    let sync_ok = cfg.sync_to_data_dir(&data_dir).is_ok();

    let hidden_after = audio_capture::find_vb_cable_16ch_endpoint().is_some_and(|e| e.disabled);
    let ok = unhide_ok && format_ok && sync_ok;
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "ok": ok,
            "cable_16ch_id": cable_16ch.id,
            "cable_16ch_name": cable_16ch.name,
            "format_configured": "2ch 24-bit 48000 Hz stereo",
            "format_ok": format_ok,
            "format_error": format_err,
            "exclusive_mode_allowed": hifi_policy.map(|p| p.exclusive_allowed),
            "exclusive_mode_priority": hifi_policy.map(|p| p.exclusive_priority),
            "sysfx_enhancements_disabled": hifi_policy.map(|p| p.sysfx_disabled),
            "vb_cable_low_latency_ok": vb_low_latency_ok,
            "vb_cable_internal_sr": vb_cable_cfg.map(|(sr, _)| sr),
            "vb_cable_max_latency_samples": vb_cable_cfg.map(|(_, lat)| lat),
            "hidden_cable_inputs": hidden_inputs,
            "cable_16ch_hidden_while_idle": hidden_after,
            "profiles_synced": sync_ok,
        }))
        .unwrap_or_else(|_| "{}".into())
    );
    if ok { 0 } else { 1 }
}

fn run_dry_run() -> i32 {
    if let Some(ws_data) = discover_workspace_data_dir() {
        bluecaster_core::paths::set_default_config_dir(ws_data);
    }
    let path = config_path();
    let cfg = LdacConfig::load(&path);
    let data_dir = bluecaster_core::paths::config_dir();
    let watchdog = check_boot_watchdog(&cfg, &data_dir);
    let pin = cfg.effective_pin();
    let pin_verified = pin.as_ref().map(driver::verify_pinned_inf);
    let pin_ok = pin_verified.unwrap_or(true);
    let effective_id = cfg.effective_instance_id();
    let classification = effective_id.as_deref().and_then(win_sys::controller_policy::classify_instance_id);
    let jpath = effective_journal_path(&data_dir);
    let (journal, journal_error) = match DriverJournal::load(&jpath) {
        Ok(j) => (j, None),
        Err(e) => (None, Some(e.to_string())),
    };
    let boot_recovery_ok = win_sys::driver_journal::boot_recovery_installed();
    let paired = win_sys::bt_paired::paired_devices().unwrap_or_default();
    let connected_targets = connected_native_targets(&cfg);
    let unregistered_audio = unregistered_paired_audio_devices(&cfg);
    let chrome_pid = audio_capture::find_process(&cfg.audio.target_app);
    let build = audio_capture::windows_build();
    let app_loopback_ok = audio_capture::app_capture_supported();
    let virtual_ep = detect_independent_virtual_endpoint();
    let hygiene = audio_capture::audio_hygiene_audit(virtual_ep.as_ref().map(|(id, _)| id.as_str()));

    let ok = watchdog.is_healthy() && pin_ok && app_loopback_ok && journal_error.is_none();
    let out: Value = json!({
        "ok": ok,
        "mode": "dry_run_read_only",
        "driver_changes_performed": 0,
        "config_path": path.display().to_string(),
        "config_exists": path.is_file(),
        "windows_build": build,
        "app_loopback_min_build": audio_capture::APP_CAPTURE_MIN_BUILD,
        "app_loopback_supported": app_loopback_ok,
        "chrome_target_app": cfg.audio.target_app,
        "chrome_running_pid": chrome_pid,
        "zero_dsp_transparent": cfg.audio.zero_dsp_transparent,
        "audio_hygiene": {
            "native_rate_hz": cfg.audio.preferred_rate_hz,
            "native_bit_depth": cfg.audio.bit_depth,
            "communications_ducking_disabled": hygiene.communications_ducking_disabled,
            "mono_audio_disabled": hygiene.mono_audio_disabled,
            "virtual_endpoint_id": virtual_ep.as_ref().map(|(id, _)| id.as_str()),
            "virtual_exclusive_allowed": hygiene.virtual_exclusive_allowed,
            "virtual_exclusive_priority": hygiene.virtual_exclusive_priority,
            "virtual_sysfx_disabled": hygiene.virtual_sysfx_disabled,
            "virtual_24bit_48khz_stereo": hygiene.virtual_24bit_48khz_stereo,
            "vb_cable_internal_sr": hygiene.vb_cable_sr,
            "vb_cable_max_latency_samples": hygiene.vb_cable_latency_samples,
            "shared_limiter_headroom_scalar": audio_capture::SHARED_LIMITER_HEADROOM_SCALAR,
        },
        "adapter": {
            "instance_id": effective_id,
            "label": cfg.adapter_display_label(),
            "support_level": classification.as_ref().map(|c| c.level.as_str()),
            "pin_configured": pin.is_some(),
            "pin_inf_verified": pin_verified,
            "journal_path": jpath.display().to_string(),
            "journal_state": journal.as_ref().map(|j| j.state.as_str()),
            "journal_dirty": journal.as_ref().is_some_and(DriverJournal::needs_recovery),
            "journal_error": journal_error,
            "boot_recovery_installed": boot_recovery_ok,
            "watchdog_status": watchdog.as_str(),
        },
        "target_headphones": cfg.target_headphones,
        "ble_hid_devices": cfg.ble_hid_devices,
        "windows_paired_count": paired.len(),
        "connected_targets_now": connected_targets.iter().map(|t| &t.address).collect::<Vec<_>>(),
        "unregistered_paired_audio_devices": unregistered_audio.iter().map(|d| json!({
            "name": d.name,
            "address": d.address_string(),
            "connected": d.connected,
        })).collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_else(|_| "{}".into()));
    if ok { 0 } else { 1 }
}

fn run_list_paired() -> i32 {
    let path = config_path();
    let cfg = LdacConfig::load(&path);
    let paired = win_sys::bt_paired::paired_devices().unwrap_or_default();
    let list: Vec<Value> = paired
        .iter()
        .filter(|d| d.is_a2dp_sink())
        .map(|d| {
            let addr = d.address_string();
            json!({
                "name": d.name,
                "address": addr,
                "connected": d.connected,
                "registered": cfg.find_target(&addr).is_some(),
            })
        })
        .collect();
    println!(
        "{}",
        serde_json::to_string_pretty(&json!({
            "config_path": path.display().to_string(),
            "audio_devices": list,
        }))
        .unwrap_or_else(|_| "{}".into())
    );
    0
}

fn run_add_device(mac: &str, name: &str) -> i32 {
    let path = config_path();
    let mut cfg = LdacConfig::load(&path);
    match cfg.register_target_headphone(name, mac) {
        Ok(added) => match cfg.save(&path) {
            Ok(()) => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&json!({
                        "ok": true,
                        "action": if added { "added" } else { "updated" },
                        "config_path": path.display().to_string(),
                        "address": normalize_mac(mac),
                        "name": name.trim(),
                    }))
                    .unwrap_or_else(|_| "{}".into())
                );
                0
            }
            Err(e) => {
                eprintln!("failed to save {}: {e}", path.display());
                1
            }
        },
        Err(e) => {
            eprintln!("usage: bluecaster-core --ldac-add-device <XX:XX:XX:XX:XX:XX> \"<Device Name>\"\nerror: {e}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_headphone(name: &str, address: &str, codec: &str) -> TargetHeadphone {
        TargetHeadphone {
            name: name.into(),
            address: address.into(),
            enabled: true,
            preferred_codec: codec.into(),
            notes: String::new(),
        }
    }

    #[test]
    fn default_config_is_sanitized_with_zero_personal_devices_and_fail_closed_adapter() {
        let cfg = LdacConfig::default();
        assert_eq!(cfg.audio.capture_mode, "app");
        assert_eq!(cfg.audio.target_app, "chrome.exe");
        assert!(cfg.audio.zero_dsp_transparent);
        assert!(cfg.target_headphones.is_empty(), "default config must not embed personal MAC addresses");
        assert!(cfg.ble_hid_devices.is_empty(), "default config must not embed personal BLE HID MACs");
        assert!(cfg.adapter.instance_id.is_empty(), "default config must not embed machine-local PnP bus IDs");
        assert!(!cfg.adapter.allow_experimental, "fail-closed policy must default allow_experimental=false");
        assert!(!cfg.adapter.force_unsupported, "fail-closed policy must default force_unsupported=false");
    }

    #[test]
    fn register_target_normalizes_and_deduplicates() {
        let mut cfg = LdacConfig::default();
        assert_eq!(cfg.register_target_headphone("Test Headphone A", "00-11-22-33-44-01"), Ok(true));
        assert_eq!(cfg.target_headphones.len(), 1);
        assert_eq!(cfg.target_headphones[0].address, "00:11:22:33:44:01");
        assert!(cfg.find_target("00-11-22-33-44-01").is_some());
        assert!(cfg.find_target("AA:BB:CC:DD:EE:FF").is_none());
        // Updating same MAC does not duplicate
        assert_eq!(cfg.register_target_headphone("Headphone A Renamed", "00:11:22:33:44:01"), Ok(false));
        assert_eq!(cfg.target_headphones.len(), 1);
        assert_eq!(cfg.target_headphones[0].name, "Headphone A Renamed");
        assert!(cfg.register_target_headphone("Bad", "not-a-mac").is_err());
    }

    #[test]
    fn transparent_profile_disables_dsp_hfp_and_le_audio() {
        let cfg = LdacConfig::default();
        let target = test_headphone("Test Headphone A", "00:11:22:33:44:01", "ldac");
        let p = cfg.build_transparent_profile_with_virtual(&target, None);
        assert_eq!(p.device_address, "00:11:22:33:44:01");
        assert_eq!(p.codec, "ldac");
        assert_eq!(p.quality, "hq");
        assert_eq!(p.bit_depth, 24);
        assert_eq!(p.capture_mode, "app");
        assert_eq!(p.app_exe, "chrome.exe");
        assert_eq!(p.headset_mic, "off");
        assert!(!p.le_audio);
        assert_eq!(p.codec_order, vec!["ldac", "aac", "sbcxq", "sbc"]);
        assert!(p.media_eq.is_default());
        assert_eq!(p.crossfeed, ipc::CrossfeedSetting::default());
    }

    #[test]
    fn auto_switch_state_machine_debounce_local_switch_and_adopt() {
        let cfg = AutoSwitchConfig {
            enabled: true,
            disconnect_debounce_secs: 4,
            disconnect_debounce_ms: 3500,
            connect_timeout_ms: 12_000,
            reconnect_cooldown_secs: 15,
            poll_interval_ms: 200,
            dry_run: true,
        };
        let mut sm = AutoSwitchMachine::new(&cfg);
        let dev_a = test_headphone("Test Headphone A", "00:11:22:33:44:01", "ldac");
        let dev_b = test_headphone("Test Headphone B", "00:11:22:33:44:02", "ldac");
        let t0 = Instant::now();

        // Target connects on native Windows BT -> switches to Hi-Fi mode
        let a = sm.handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0);
        assert!(matches!(a.last(), Some(SwitchAction::SwitchToWinUsbAndConnect(_))));
        assert!(sm.is_switching());

        // Driver switch succeeds -> starts stream (not yet streamed; connecting watchdog armed)
        let a = sm.handle(SwitchInput::DriverSwitchOk, t0 + Duration::from_secs(2));
        assert_eq!(a, vec![SwitchAction::StartLdacStream(dev_a.clone())]);
        assert_eq!(sm.connecting_target().map(|t| t.address.as_str()), Some("00:11:22:33:44:01"));

        // Disconnected before initial connect finishes (and < 12 s) -> must NOT auto-restore prematurely
        assert!(
            sm.handle(SwitchInput::LdacStreamDisconnected { device_off: false }, t0 + Duration::from_secs(3))
                .is_empty()
        );
        assert!(sm.handle(SwitchInput::Tick, t0 + Duration::from_secs(10)).is_empty());

        // Stream connects at +9s into connecting phase -> watchdog cleared, disconnect debounce now armed
        assert!(sm.handle(SwitchInput::LdacStreamConnected, t0 + Duration::from_secs(11)).is_empty());
        assert!(sm.connecting_target().is_none());

        // Intentional local codec switch (LDAC 990 -> AAC) is ignored by disconnect timer
        assert!(sm.handle(SwitchInput::LocalSwitchStarted, t0 + Duration::from_secs(15)).is_empty());
        assert!(
            sm.handle(SwitchInput::LdacStreamDisconnected { device_off: false }, t0 + Duration::from_secs(16))
                .is_empty()
        );
        assert!(sm.handle(SwitchInput::Tick, t0 + Duration::from_secs(21)).is_empty());
        assert!(sm.handle(SwitchInput::LdacStreamConnected, t0 + Duration::from_secs(22)).is_empty());

        // Brief external drop (< 3.5 s) then reconnect -> does NOT restore adapter
        assert!(
            sm.handle(SwitchInput::LdacStreamDisconnected { device_off: false }, t0 + Duration::from_secs(30))
                .is_empty()
        );
        assert!(sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(32_500)).is_empty());
        assert!(sm.handle(SwitchInput::LdacStreamConnected, t0 + Duration::from_millis(33_000)).is_empty());
        assert!(sm.handle(SwitchInput::Tick, t0 + Duration::from_secs(38)).is_empty());

        // Explicit power-off / charging-case disconnect (`device_off: true`, HCI 0x13) -> fast 400 ms restore!
        assert!(
            sm.handle(SwitchInput::LdacStreamDisconnected { device_off: true }, t0 + Duration::from_secs(40))
                .is_empty()
        );
        assert!(sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(40_300)).is_empty());
        let a = sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(40_400));
        assert!(a.contains(&SwitchAction::StopStreamAndRestoreAdapter));
        assert_eq!(sm.phase, SwitchPhase::RestoringNative);

        // Auto-disconnect restore finishes -> NativeIdle + 1.0 s global BTHUSB PnP settle + 2.0 s same-MAC settle
        let _ = sm.handle(SwitchInput::DriverRestoreOk, t0 + Duration::from_secs(46));
        assert_eq!(sm.phase, SwitchPhase::NativeIdle);
        // Same MAC inside 2 s AUTO_RESTORE_SETTLE is ignored
        assert!(
            sm.handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0 + Duration::from_millis(47_500)).is_empty()
        );

        // Cross-device fast switch: after dev_b powers off & restores, phantom dev_a event within 1.0 s settle is blocked,
        // while a genuine dev_a connection right after 1.0 s triggers immediately
        let mut cross_sm = AutoSwitchMachine::new(&cfg);
        let _ = cross_sm.handle(SwitchInput::AdoptWinUsbSession(dev_b.clone()), t0);
        let _ = cross_sm.handle(SwitchInput::LdacStreamConnected, t0 + Duration::from_secs(1));
        let _ = cross_sm.handle(SwitchInput::LdacStreamDisconnected { device_off: true }, t0 + Duration::from_secs(5));
        let _ = cross_sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(5_400));
        let _ = cross_sm.handle(SwitchInput::DriverRestoreOk, t0 + Duration::from_secs(10));
        // 210 ms after restore (when Windows re-enumerates BTHUSB): MUST be blocked by 1.0 s settle guard!
        assert!(
            cross_sm
                .handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0 + Duration::from_millis(10_210))
                .is_empty(),
            "phantom BTHUSB re-enumeration event within 1.0 s settle guard must be suppressed"
        );
        // At +1.1 s after restore: genuine dev_a connection triggers immediately!
        let after_settle =
            cross_sm.handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0 + Duration::from_millis(11_100));
        assert!(matches!(after_settle.last(), Some(SwitchAction::SwitchToWinUsbAndConnect(_))));

        // Same MAC after 2.0 s AUTO_RESTORE_SETTLE triggers cleanly again
        let a = sm.handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0 + Duration::from_millis(48_100));
        assert!(matches!(a.last(), Some(SwitchAction::SwitchToWinUsbAndConnect(_))));

        // ManualRestore still applies the full 15 s cooldown for that MAC
        let _ = sm.handle(SwitchInput::DriverSwitchOk, t0 + Duration::from_secs(51));
        let _ = sm.handle(SwitchInput::ManualRestore, t0 + Duration::from_secs(52));
        let _ = sm.handle(SwitchInput::DriverRestoreOk, t0 + Duration::from_secs(54));
        assert!(sm.handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0 + Duration::from_secs(62)).is_empty());
        let a_after = sm.handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0 + Duration::from_secs(70));
        assert!(matches!(a_after.last(), Some(SwitchAction::SwitchToWinUsbAndConnect(_))));

        // Connect-timeout watchdog: if target is powered OFF / unreachable after switching to WinUSB,
        // it automatically aborts and restores native BT at 12 s and applies 15 s MAC cooldown!
        let mut timeout_sm = AutoSwitchMachine::new(&cfg);
        let _ = timeout_sm.handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0);
        let _ = timeout_sm.handle(SwitchInput::DriverSwitchOk, t0 + Duration::from_secs(2));
        assert!(timeout_sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(13_900)).is_empty());
        let rb = timeout_sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(14_000));
        assert!(rb.contains(&SwitchAction::StopStreamAndRestoreAdapter), "must auto-rollback after 12 s timeout");
        assert_eq!(timeout_sm.phase, SwitchPhase::RestoringNative);
        let _ = timeout_sm.handle(SwitchInput::DriverRestoreOk, t0 + Duration::from_secs(16));
        assert_eq!(timeout_sm.phase, SwitchPhase::NativeIdle);
        // 15 s cooldown applied so unreachable headset cannot re-trigger in a loop
        assert!(
            timeout_sm
                .handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0 + Duration::from_secs(25))
                .is_empty()
        );
        // After 15 s cooldown expires, dev_a can connect again
        let retry_ok =
            timeout_sm.handle(SwitchInput::NativeTargetConnected(dev_a.clone()), t0 + Duration::from_secs(32));
        assert!(matches!(retry_ok.last(), Some(SwitchAction::SwitchToWinUsbAndConnect(_))));

        // Direct WinUSB session (--connect-device) adopted -> unexpected drop waits full 3.5 s, power-off uses fast 400 ms
        let mut direct_sm = AutoSwitchMachine::new(&cfg);
        assert!(direct_sm.handle(SwitchInput::AdoptWinUsbSession(dev_a.clone()), t0).is_empty());
        assert!(direct_sm.handle(SwitchInput::LdacStreamConnected, t0 + Duration::from_secs(2)).is_empty());
        assert!(
            direct_sm
                .handle(SwitchInput::LdacStreamDisconnected { device_off: false }, t0 + Duration::from_secs(10))
                .is_empty()
        );
        assert!(direct_sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(13_400)).is_empty());
        let a = direct_sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(13_500));
        assert!(a.contains(&SwitchAction::StopStreamAndRestoreAdapter));

        // Restore failure returns to NativeIdle instead of wedging in RestoringNative
        let _ =
            direct_sm.handle(SwitchInput::DriverRestoreFailed("uac_cancelled".into()), t0 + Duration::from_secs(15));
        assert_eq!(direct_sm.phase, SwitchPhase::NativeIdle);

        // ManualConnect works even when auto-switch is disabled
        let mut manual_sm = AutoSwitchMachine::new(&AutoSwitchConfig { enabled: false, ..cfg });
        let a = manual_sm.handle(SwitchInput::ManualConnect(dev_a), t0);
        assert!(matches!(a.as_slice(), [SwitchAction::SwitchToWinUsbAndConnect(_)]));
    }

    #[test]
    fn watchdog_classifies_pinned_unpinned_stranded_and_upgraded_states() {
        let pin = AdapterPin {
            schema_version: 1,
            instance_id: r"USB\VID_8087&PID_0029\00000001".into(),
            vid_pid_prefix: r"USB\VID_8087&PID_0029\".into(),
            label: "Test BT Controller".into(),
            pinned_inf: "oem999.inf".into(),
            pinned_section: "ibtusb".into(),
            pinned_version: "1.2.3.4".into(),
            pinned_service: "BTHUSB".into(),
            pinned_provider: "Test Vendor".into(),
            pinned_description: "Test Wireless Bluetooth".into(),
            pinned_class_guid: "{E0CBF06C-CD8B-4647-BB8A-263B43F0F974}".into(),
            pinned_lower_filters: vec!["ibtusb".into()],
            refuse_unpinned_fallback: true,
            quiesce_windows_radio: true,
        };
        let healthy = DriverState {
            instance_id: r"USB\VID_8087&PID_0029\00000001".into(),
            present: true,
            kind: DriverKind::Bluetooth,
            driver: driver::DriverInfo {
                service: "BTHUSB".into(),
                inf_name: "oem999.inf".into(),
                inf_section: "ibtusb".into(),
                version: "1.2.3.4".into(),
                lower_filters: vec!["ibtusb".into()],
                ..Default::default()
            },
            problem_code: None,
            interface_guids: Vec::new(),
            status: Default::default(),
        };
        assert_eq!(
            classify_adapter_state(&healthy, Some(&pin)),
            WatchdogStatus::HealthyNative { label: "Test BT Controller 1.2.3.4".into(), pinned: true }
        );
        // Without a machine-specific pin, any healthy native BTHUSB controller is accepted
        assert!(matches!(classify_adapter_state(&healthy, None), WatchdogStatus::HealthyNative { pinned: false, .. }));

        let stranded = DriverState { kind: DriverKind::WinUsb, ..healthy.clone() };
        assert_eq!(classify_adapter_state(&stranded, Some(&pin)), WatchdogStatus::StrandedOnWinUsb);
        assert_eq!(classify_adapter_state(&stranded, None), WatchdogStatus::StrandedOnWinUsb);

        let upgraded =
            DriverState { driver: driver::DriverInfo { version: "9.9.9.9".into(), ..healthy.driver }, ..healthy };
        assert!(matches!(classify_adapter_state(&upgraded, Some(&pin)), WatchdogStatus::UnexpectedDriver { .. }));
        assert!(matches!(classify_adapter_state(&upgraded, None), WatchdogStatus::HealthyNative { pinned: false, .. }));
    }

    #[test]
    fn sync_enforces_fixed_ldac_and_unified_windows_volume_sync() {
        let dir = std::env::temp_dir().join(format!("windows-ldac-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        // Seed stale settings.json mimicking upstream defaults + 0 volume entry
        let mut stale = bluecaster_core::settings::Settings {
            auto_codec: true,
            volume_sync: false,
            mute_output: false,
            ..Default::default()
        };
        stale.saved_volumes.insert("00:11:22:33:44:02".into(), 0);
        stale.saved_volumes.insert("00:11:22:33:44:01".into(), 96);
        stale.save(&dir).unwrap();

        let mut cfg = LdacConfig::default();
        cfg.target_headphones.push(test_headphone("Test Headphone A", "00:11:22:33:44:01", "ldac"));
        cfg.sync_to_data_dir(&dir).unwrap();

        let synced = bluecaster_core::settings::Settings::load(&dir);
        assert!(!synced.auto_codec, "auto_codec must be false so fixed LDAC 990/AAC/SBC-XQ presets are honored");
        assert!(synced.volume_sync, "volume_sync must be true for unified Windows taskbar speaker slider");
        assert!(synced.mutes_output(), "mutes_output must be true so physical laptop speakers stay silent");
        assert_eq!(synced.saved_volumes.get("00:11:22:33:44:02"), None, "zero-volume entry must be pruned");
        assert_eq!(synced.saved_volumes.get("00:11:22:33:44:01"), Some(&96), "healthy volume kept");

        let profiles = bluecaster_core::profiles::load(&dir);
        assert!(profiles.iter().all(|p| p.codec == "ldac" && !p.abr && p.volume_sync == "auto"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn virtual_endpoint_profile_auto_switches_without_hijacking_speakers() {
        let cfg = LdacConfig::default();
        let target = test_headphone("Test Headphone A", "00:11:22:33:44:01", "ldac");
        let ep =
            |id: &str, name: &str, short: &str, adapter: &str, active: bool| audio_capture::RenderEndpointSummary {
                id: id.into(),
                name: name.into(),
                short_name: Some(short.into()),
                adapter_name: Some(adapter.into()),
                active,
                disabled: !active,
            };
        // Even with inferior CABLE Input active and CABLE In 16ch hidden while idle,
        // discovery MUST exclusively select CABLE In 16ch and NEVER CABLE Input.
        let endpoints = vec![
            ep("{realtek}", "Speakers (Realtek(R) Audio)", "Speakers", "Realtek(R) Audio", true),
            ep("{input}", "CABLE Input (VB-Audio Virtual Cable)", "CABLE Input", "VB-Audio Virtual Cable", true),
            ep("{16ch}", "CABLE In 16ch (VB-Audio Virtual Cable)", "CABLE In 16ch", "VB-Audio Virtual Cable", false),
        ];
        let picked = pick_independent_virtual_endpoint(&endpoints).expect("CABLE In 16ch detected");
        assert_eq!(picked.0, "{16ch}");

        // With ONLY inferior CABLE Input present, picker refuses it (returns None)
        let only_bad = vec![
            ep("{realtek}", "Speakers (Realtek(R) Audio)", "Speakers", "Realtek(R) Audio", true),
            ep("{input}", "CABLE Input (VB-Audio Virtual Cable)", "CABLE Input", "VB-Audio Virtual Cable", true),
        ];
        assert_eq!(pick_independent_virtual_endpoint(&only_bad), None);

        let p = cfg.build_transparent_profile_with_virtual(&target, Some(&picked));
        assert_eq!(p.capture_mode, "virtual");
        assert_eq!(p.audio_device_id, "{16ch}");
        assert!(p.auto_switch_device);
        assert_eq!(p.volume_sync, "auto");
        assert!(!p.abr);

        let mut req = p.to_request(0).unwrap();
        req.mute_output = true;
        assert!(!req.mutes_output(&req.source), "virtual auto-switch endpoint must never trigger OutputMute");
    }

    #[test]
    fn handover_timer_computes_exact_stage_deltas() {
        let dev = test_headphone("Test Headphone A", "00:11:22:33:44:01", "ldac");
        let t0 = Instant::now();
        let mut timer = HandoverTimer::start(&dev, "hci_acl", t0);
        assert_eq!(timer.mark_winusb_ready(t0 + Duration::from_millis(2450)), Some(2450));
        // Second call is idempotent
        assert_eq!(timer.mark_winusb_ready(t0 + Duration::from_millis(2600)), None);
        assert_eq!(timer.mark_hci_ready(t0 + Duration::from_millis(2750)), Some(2750));
        let summary = timer.mark_a2dp_streaming(t0 + Duration::from_millis(3820)).expect("streaming summary");
        assert_eq!(summary.total_ms, 3820);
        assert_eq!(summary.t0_to_t1_ms, Some(2450));
        assert_eq!(summary.t1_to_t2_ms, Some(300));
        assert_eq!(summary.t2_to_t3_ms, Some(1070));
        assert_eq!(AutoSwitchConfig::default().poll_interval_ms, DEFAULT_POLL_INTERVAL_MS);
    }

    #[test]
    fn multipoint_playback_gate_requires_sustained_pc_audio_and_never_triggers_when_idle() {
        let dev_b = test_headphone("Test Headphone B", "00:11:22:33:44:02", "ldac");
        let mut gate = MultipointPlaybackGate::default();
        let t0 = Instant::now();

        // Idle Multipoint (streaming on phone, silent on PC) -> NEVER triggers
        assert_eq!(gate.poll(None, t0), None);
        assert_eq!(gate.poll(None, t0 + Duration::from_secs(10)), None);

        // Brief 200 ms UI sound burst followed by silence -> resets, NEVER triggers
        assert_eq!(gate.poll(Some(dev_b.clone()), t0 + Duration::from_secs(11)), None);
        assert_eq!(gate.poll(None, t0 + Duration::from_millis(11_200)), None);
        assert_eq!(gate.poll(Some(dev_b.clone()), t0 + Duration::from_millis(11_400)), None);
        assert_eq!(gate.poll(Some(dev_b.clone()), t0 + Duration::from_millis(11_600)), None);

        // Sustained >= 250 ms non-system PC audio -> triggers cleanly!
        let fired = gate.poll(Some(dev_b.clone()), t0 + Duration::from_millis(11_800));
        assert_eq!(fired.as_ref().map(|t| t.address.as_str()), Some("00:11:22:33:44:02"));
    }

    #[test]
    fn standby_only_triggers_on_sustained_pc_audio_or_explicit_manual_connect() {
        let t0 = Instant::now();
        let dev_b = test_headphone("Test Headphone B", "00:11:22:33:44:02", "ldac");

        // 1. Silent / background probes (no PC audio on BT A2DP endpoint) NEVER trigger auto takeover
        let mut gate = MultipointPlaybackGate::default();
        assert_eq!(gate.poll(None, t0), None);
        assert_eq!(gate.poll(None, t0 + Duration::from_secs(30)), None);
        // Sub-250 ms blip resets cleanly without triggering
        assert_eq!(gate.poll(Some(dev_b.clone()), t0 + Duration::from_secs(31)), None);
        assert_eq!(gate.poll(None, t0 + Duration::from_millis(31_200)), None);

        // 2. Sustained >= 250 ms non-silent PC audio triggers NativeTargetConnected -> WinUSB
        assert_eq!(gate.poll(Some(dev_b.clone()), t0 + Duration::from_secs(32)), None);
        let triggered = gate.poll(Some(dev_b.clone()), t0 + Duration::from_millis(32_260));
        assert_eq!(triggered.as_ref().map(|t| t.address.as_str()), Some("00:11:22:33:44:02"));

        // 3. Refused connect (busy on phone) aborts immediately without pausing wired/speaker media
        let cfg = AutoSwitchConfig::default();
        let mut sm = AutoSwitchMachine::new(&cfg);
        let a_auto = sm.handle(SwitchInput::NativeTargetConnected(dev_b.clone()), t0 + Duration::from_secs(33));
        assert!(a_auto.iter().any(|a| matches!(a, SwitchAction::SwitchToWinUsbAndConnect(_))));
        let _ = sm.handle(SwitchInput::DriverSwitchOk, t0 + Duration::from_secs(34));
        let refused = sm.handle(
            SwitchInput::LdacConnectFailed { reason: "0x13 remote ended".into() },
            t0 + Duration::from_secs(35),
        );
        assert!(refused.contains(&SwitchAction::StopStreamAndRestoreAdapter));
        assert!(!sm.should_pause_media_on_restore(), "failed connect must NOT pause wired/speaker playback");
        let _ = sm.handle(SwitchInput::DriverRestoreOk, t0 + Duration::from_secs(37));
        assert!(sm.is_mac_in_cooldown(&dev_b.address, t0 + Duration::from_secs(40)));

        // 4. Explicit user `Connect` works immediately even with auto_enabled=false and inside cooldown
        sm.auto_enabled = false;
        let manual = sm.handle(SwitchInput::ManualConnect(dev_b.clone()), t0 + Duration::from_secs(40));
        assert_eq!(manual, vec![SwitchAction::SwitchToWinUsbAndConnect(dev_b)]);
    }

    #[test]
    fn manual_restore_quarantines_target_while_auto_disconnect_does_not() {
        let cfg = AutoSwitchConfig::default();
        let dev_b = test_headphone("Test Headphone B", "00:11:22:33:44:02", "ldac");
        let t0 = Instant::now();

        // Explicit Disconnect (`ManualRestore`) marks ONLY that MAC for BTHENUM profile quarantine
        let mut sm = AutoSwitchMachine::new(&cfg);
        let _ = sm.handle(SwitchInput::ManualConnect(dev_b.clone()), t0);
        let _ = sm.handle(SwitchInput::DriverSwitchOk, t0 + Duration::from_secs(2));
        let _ = sm.handle(SwitchInput::LdacStreamConnected, t0 + Duration::from_secs(4));
        let actions = sm.handle(SwitchInput::ManualRestore, t0 + Duration::from_secs(10));
        assert!(actions.contains(&SwitchAction::StopStreamAndRestoreAdapter));
        assert_eq!(sm.quarantine_mac_on_restore(), Some("00:11:22:33:44:02"));
        assert_eq!(sm.unquarantine_mac_on_restore(), None);
        let _ = sm.handle(SwitchInput::DriverRestoreOk, t0 + Duration::from_secs(12));
        assert_eq!(sm.quarantine_mac_on_restore(), None);

        // Natural power-off / charging-case (`device_off`) does NOT quarantine (and clears prior quarantine)
        let _ = sm.handle(SwitchInput::ManualConnect(dev_b.clone()), t0 + Duration::from_secs(20));
        let _ = sm.handle(SwitchInput::DriverSwitchOk, t0 + Duration::from_secs(22));
        let _ = sm.handle(SwitchInput::LdacStreamConnected, t0 + Duration::from_secs(24));
        let _ = sm.handle(SwitchInput::LdacStreamDisconnected { device_off: true }, t0 + Duration::from_secs(30));
        let actions = sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(30_450));
        assert!(actions.contains(&SwitchAction::StopStreamAndRestoreAdapter));
        assert_eq!(sm.quarantine_mac_on_restore(), None);
        assert_eq!(sm.unquarantine_mac_on_restore(), Some("00:11:22:33:44:02"));
    }

    #[test]
    fn standby_audio_detector_speeds_up_active_pc_handover_without_phone_hijack() {
        let dev_b = test_headphone("Test Headphone B", "00:11:22:33:44:02", "ldac");
        let dev_a = test_headphone("Test Headphone A", "00:11:22:33:44:01", "ldac");
        let dev_c = test_headphone("Test Speaker C", "00:11:22:33:44:03", "sbcxq");
        let t0 = Instant::now();
        let no_cd = |_: &str| false;

        // 1. Target connects to native Windows BT while PC is silent -> NEVER switches while silent!
        //    Then user presses Play on wired earphones: sub-250ms transient is ignored, and once
        //    sustained >= 250 ms it cleanly upgrades to dev_b!
        let mut det = StandbyAudioDetector::default();
        let idle_snap = StandbyAudioSnapshot {
            active_bt_endpoints: vec![dev_b.clone()],
            active_bt_playback: None,
            pc_default_audio_active: false,
        };
        assert_eq!(det.poll(&idle_snap, no_cd, t0), None);
        assert_eq!(det.poll(&idle_snap, no_cd, t0 + Duration::from_millis(500)), None);
        let playing_with_existing_b = StandbyAudioSnapshot {
            active_bt_endpoints: vec![dev_b.clone()],
            active_bt_playback: None,
            pc_default_audio_active: true,
        };
        assert_eq!(det.poll(&playing_with_existing_b, no_cd, t0 + Duration::from_secs(1)), None);
        let fired_existing_b = det.poll(&playing_with_existing_b, no_cd, t0 + Duration::from_millis(1_300));
        assert_eq!(
            fired_existing_b.as_ref().map(|(t, s)| (t.address.as_str(), *s)),
            Some(("00:11:22:33:44:02", BtConnectSource::A2dpEndpointActive)),
            "connected native Windows BT target must auto-switch once sustained PC audio starts"
        );

        // 2. While PC IS playing on wired earphones, dev_c freshly settles into
        //    DEVICE_STATE_ACTIVE -> freshly arrived dev_c takes priority over pre-existing dev_b!
        let dev_c_fresh_a2dp = StandbyAudioSnapshot {
            active_bt_endpoints: vec![dev_b.clone(), dev_c.clone()],
            active_bt_playback: None,
            pc_default_audio_active: true,
        };
        let fired_c = det.poll(&dev_c_fresh_a2dp, no_cd, t0 + Duration::from_millis(2_050));
        assert_eq!(
            fired_c.as_ref().map(|(t, s)| (t.address.as_str(), *s)),
            Some(("00:11:22:33:44:03", BtConnectSource::A2dpEndpointActive))
        );

        // 3. Same clean protection for dev_a even during a brief <= 800 ms output-switch dip
        let dev_a_fresh_a2dp_during_dip = StandbyAudioSnapshot {
            active_bt_endpoints: vec![dev_b.clone(), dev_a.clone()],
            active_bt_playback: None,
            pc_default_audio_active: false,
        };
        let fired_a = det.poll(&dev_a_fresh_a2dp_during_dip, no_cd, t0 + Duration::from_millis(2_300));
        assert_eq!(
            fired_a.as_ref().map(|(t, s)| (t.address.as_str(), *s)),
            Some(("00:11:22:33:44:01", BtConnectSource::A2dpEndpointActive))
        );

        // 4. Silent/paused PC (> 800 ms silence): fresh A2DP arrival NEVER triggers (0% phone hijack!)
        let mut silent_det = StandbyAudioDetector::default();
        assert!(!silent_det.is_pc_audio_sustained());
        assert_eq!(silent_det.poll(&StandbyAudioSnapshot::default(), no_cd, t0), None);
        assert!(!silent_det.is_pc_audio_sustained(), "burst shield must stay disarmed while PC is silent");
        let silent_fresh = StandbyAudioSnapshot {
            active_bt_endpoints: vec![dev_b.clone(), dev_c.clone()],
            active_bt_playback: None,
            pc_default_audio_active: false,
        };
        assert_eq!(silent_det.poll(&silent_fresh, no_cd, t0 + Duration::from_secs(2)), None);
        assert_eq!(silent_det.poll(&silent_fresh, no_cd, t0 + Duration::from_secs(5)), None);
        assert!(!silent_det.is_pc_audio_sustained());

        // 5. Direct sustained audio routed to already-present dev_b triggers cleanly after 200 ms
        let dev_b_direct_audio = StandbyAudioSnapshot {
            active_bt_endpoints: vec![dev_b.clone()],
            active_bt_playback: Some(dev_b.clone()),
            pc_default_audio_active: true,
        };
        assert_eq!(silent_det.poll(&dev_b_direct_audio, no_cd, t0 + Duration::from_secs(20)), None);
        assert_eq!(silent_det.poll(&dev_b_direct_audio, no_cd, t0 + Duration::from_millis(20_150)), None);
        let direct = silent_det.poll(&dev_b_direct_audio, no_cd, t0 + Duration::from_millis(20_210));
        assert_eq!(
            direct.as_ref().map(|(t, s)| (t.address.as_str(), *s)),
            Some(("00:11:22:33:44:02", BtConnectSource::A2dpPlaybackActive))
        );

        // 6. Cooled-down MAC is skipped during cooldown and upgrades cleanly once cooldown expires
        let mut cd_det = StandbyAudioDetector::default();
        let pc_playing_empty = StandbyAudioSnapshot { pc_default_audio_active: true, ..Default::default() };
        assert_eq!(cd_det.poll(&pc_playing_empty, no_cd, t0), None);
        assert_eq!(cd_det.poll(&pc_playing_empty, no_cd, t0 + Duration::from_millis(300)), None);
        let arriving_in_cd = StandbyAudioSnapshot {
            active_bt_endpoints: vec![dev_b.clone()],
            active_bt_playback: None,
            pc_default_audio_active: true,
        };
        assert_eq!(cd_det.poll(&arriving_in_cd, |_| true, t0 + Duration::from_millis(400)), None);
        assert_eq!(
            cd_det.poll(&arriving_in_cd, no_cd, t0 + Duration::from_millis(500)).map(|(t, _)| t.address),
            Some("00:11:22:33:44:02".into())
        );

        // 7. Early pre-endpoint pause flow: PC playing -> BTHPORT ACL arrives -> media paused early
        //    -> PC audio goes silent for 1.5 s (past 800 ms holdover!) -> Stereo activates -> STILL
        //    triggers A2dpEndpointActive cleanly and preserves `take_early_pause_active() == true`!
        let mut early_det = StandbyAudioDetector::default();
        assert_eq!(early_det.poll(&pc_playing_empty, no_cd, t0), None);
        assert_eq!(early_det.poll(&pc_playing_empty, no_cd, t0 + Duration::from_millis(300)), None);
        assert!(early_det.is_pc_audio_sustained());
        assert!(!early_det.is_known_active_a2dp(&dev_c.address));
        early_det.note_early_arrival_pause(&dev_c.address, true, t0 + Duration::from_millis(400));
        assert!(early_det.has_fresh_early_pause(&dev_c.address, t0 + Duration::from_millis(1_000)));
        assert_eq!(early_det.poll(&StandbyAudioSnapshot::default(), no_cd, t0 + Duration::from_millis(1_900)), None);
        assert!(!early_det.is_pc_audio_sustained(), "media has been paused > 800 ms");
        assert!(early_det.has_any_early_pause(t0 + Duration::from_millis(1_900)));
        let settled_c = StandbyAudioSnapshot {
            active_bt_endpoints: vec![dev_c.clone()],
            active_bt_playback: None,
            pc_default_audio_active: false,
        };
        let triggered_early = early_det.poll(&settled_c, no_cd, t0 + Duration::from_millis(2_000));
        assert_eq!(
            triggered_early.as_ref().map(|(t, s)| (t.address.as_str(), *s)),
            Some(("00:11:22:33:44:03", BtConnectSource::A2dpEndpointActive))
        );
        assert!(early_det.take_early_pause_active(&dev_c.address, t0 + Duration::from_millis(2_000)));
        assert!(!early_det.has_any_early_pause(t0 + Duration::from_millis(2_000)));

        // 8. Early pause TTL expires cleanly after > 6 s if the remote device never brings up A2DP
        let mut ttl_det = StandbyAudioDetector::default();
        assert_eq!(ttl_det.poll(&pc_playing_empty, no_cd, t0), None);
        assert_eq!(ttl_det.poll(&pc_playing_empty, no_cd, t0 + Duration::from_millis(300)), None);
        ttl_det.note_early_arrival_pause(&dev_a.address, true, t0 + Duration::from_millis(400));
        assert_eq!(ttl_det.poll(&StandbyAudioSnapshot::default(), no_cd, t0 + Duration::from_secs(7)), None);
        assert!(!ttl_det.has_any_early_pause(t0 + Duration::from_secs(7)));
    }

    #[test]
    fn quarantine_persistence_roundtrip() {
        let dir = std::env::temp_dir().join(format!("windows-ldac-quarantine-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut set = load_quarantined_macs(&dir);
        assert!(set.is_empty());
        set.insert("001122334402".into());
        save_quarantined_macs(&dir, &set);
        assert_eq!(load_quarantined_macs(&dir), set);

        save_quarantined_macs(&dir, &BTreeSet::new());
        assert!(!dir.join(QUARANTINE_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explicit_workspace_disables_cwd_ancestor_fallback() {
        let base = std::env::temp_dir().join(format!("bluecaster-ws-boundary-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let decoy_cwd = base.join("decoy_cwd");
        let decoy_nested = decoy_cwd.join("sub").join("dir");
        let explicit_ws = base.join("explicit_ws");
        std::fs::create_dir_all(decoy_cwd.join("config")).unwrap();
        std::fs::create_dir_all(decoy_cwd.join("data")).unwrap();
        std::fs::create_dir_all(&decoy_nested).unwrap();
        std::fs::create_dir_all(&explicit_ws).unwrap();

        // Without explicit workspace, CWD ancestor walk discovers `decoy_cwd`.
        assert_eq!(discover_workspace_root_with(None, None, Some(&decoy_nested)), Some(decoy_cwd.clone()));
        // With explicit `--workspace`, CWD ancestor walk is strictly disabled even if `explicit_ws` is empty.
        assert_eq!(discover_workspace_root_with(Some(&explicit_ws), None, Some(&decoy_nested)), Some(explicit_ws));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn auto_mode_ignores_workspace_safety_bypass_flags() {
        let dir = std::env::temp_dir().join(format!("bluecaster-auto-bypass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("ldac_config.json");
        std::fs::write(
            &cfg_path,
            r#"{
                "schema_version": 1,
                "adapter": {
                    "allow_untested": true,
                    "allow_experimental": true,
                    "force_unsupported": true,
                    "skip_recovery_check": true
                }
            }"#,
        )
        .unwrap();

        // Both scheduled `--ldac-auto` mode AND any elevated Administrator launch (even without
        // `--ldac-auto`) must unconditionally strip all four workspace bypass flags.
        for (auto_mode, elevated) in [(true, false), (false, true), (true, true)] {
            let cfg = LdacConfig::load_for_mode(&cfg_path, auto_mode, elevated);
            assert_eq!(cfg.auto_switch.enabled, auto_mode || LdacConfig::default().auto_switch.enabled);
            assert!(
                !cfg.adapter.allow_untested,
                "allow_untested must be ignored (auto={auto_mode}, elevated={elevated})"
            );
            assert!(
                !cfg.adapter.allow_experimental,
                "allow_experimental must be ignored (auto={auto_mode}, elevated={elevated})"
            );
            assert!(
                !cfg.adapter.force_unsupported,
                "force_unsupported must be ignored (auto={auto_mode}, elevated={elevated})"
            );
            assert!(
                !cfg.adapter.skip_recovery_check,
                "skip_recovery_check must be ignored (auto={auto_mode}, elevated={elevated})"
            );

            // Fail-closed controller policy must continue refusing unknown, experimental, and untested adapters.
            let policy = cfg.takeover_policy();
            assert!(policy.evaluate(&win_sys::controller_policy::classify_vid_pid(0xFFFF, 0x1234)).is_err());
            assert!(policy.evaluate(&win_sys::controller_policy::classify_vid_pid(0x0CF3, 0xE300)).is_err());
            assert!(policy.evaluate(&win_sys::controller_policy::classify_vid_pid(0x0BDA, 0x8771)).is_err());
            assert!(policy.evaluate(&win_sys::controller_policy::classify_vid_pid(0x8087, 0x0029)).is_ok());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sbc_xq_fallback_preserves_bitpool_38_and_per_device_aac_vbr5_survives_global_ldac() {
        let mut cfg = LdacConfig::default();
        // Global audio is LDAC 990 (adaptive_bitrate = false)
        cfg.audio.preferred_codec = "ldac".into();
        cfg.audio.adaptive_bitrate = false;

        // 1. SBC-only speaker registered with preferred_codec = "ldac" relies on smart fallback
        //    (`ldac -> aac -> sbcxq -> sbc`): MUST still carry bitpool 38 & floor 33 so it
        //    negotiates 492 kbps / 4-frame MTU-660 / 93.75 pkt/s instead of the 125 pkt/s cliff.
        let sbc_speaker = test_headphone("Test SBC Speaker", "00:11:22:33:44:03", "ldac");
        let sp = cfg.build_transparent_profile_with_virtual(&sbc_speaker, None);
        assert_eq!(sp.codec, "ldac");
        assert!(!sp.abr, "LDAC itself must stay strictly fixed (abr=false)");
        assert_eq!(sp.sbcxq_bitpool, 38);
        assert_eq!(sp.sbcxq_min_bitpool, 33);
        let req = sp.to_request(1000).unwrap();
        assert_eq!(req.sbcxq_bitpool, 38);
        assert_eq!(req.sbcxq_min_bitpool, 33);

        // 2. Per-device AAC VBR 5 headphone MUST stay VBR 5 even when global preset is LDAC 990
        //    (`adaptive_bitrate = false`).
        let aac_hp = test_headphone("Test AAC Headphone", "00:11:22:33:44:04", "aac");
        let ap = cfg.build_transparent_profile_with_virtual(&aac_hp, None);
        assert_eq!(ap.codec, "aac");
        assert!(ap.abr, "per-device AAC must stay VBR 5 when global audio preset is LDAC");

        // 3. Explicit global AAC CBR override (`preferred_codec == "aac" && !adaptive_bitrate`) is honored.
        cfg.audio.preferred_codec = "aac".into();
        cfg.audio.adaptive_bitrate = false;
        let ap_cbr = cfg.build_transparent_profile_with_virtual(&aac_hp, None);
        assert!(!ap_cbr.abr, "explicit AAC CBR override must disable VBR");
    }

    #[test]
    fn hci_ready_refreshes_connect_timeout_budget_after_startup_stall() {
        let cfg = AutoSwitchConfig {
            enabled: true,
            disconnect_debounce_secs: 4,
            disconnect_debounce_ms: 3500,
            connect_timeout_ms: 12_000,
            reconnect_cooldown_secs: 15,
            poll_interval_ms: 200,
            dry_run: true,
        };
        let mut sm = AutoSwitchMachine::new(&cfg);
        let dev = test_headphone("Test Speaker", "00:11:22:33:44:03", "sbc");
        let t0 = Instant::now();

        let _ = sm.handle(SwitchInput::NativeTargetConnected(dev), t0);
        let _ = sm.handle(SwitchInput::DriverSwitchOk, t0 + Duration::from_secs(1));
        // Simulate a 4 s cold-start stall before HCI reports ready (`t2_hci_ready`).
        let _ = sm.handle(SwitchInput::LdacHciReady, t0 + Duration::from_secs(5));
        // At +14 s from t0 (+9 s from LdacHciReady), 12 s timeout must NOT fire prematurely.
        assert!(sm.handle(SwitchInput::Tick, t0 + Duration::from_secs(14)).is_empty());
        // At +17.1 s from t0 (+12.1 s from LdacHciReady), rollback triggers cleanly without pausing wired media.
        let rb = sm.handle(SwitchInput::Tick, t0 + Duration::from_millis(17_100));
        assert!(rb.contains(&SwitchAction::StopStreamAndRestoreAdapter));
        assert_eq!(sm.rollback_target_mac_on_restore(), Some("00:11:22:33:44:03"));
        assert!(!sm.should_pause_media_on_restore());
    }
}
