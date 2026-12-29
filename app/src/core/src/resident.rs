//! The resident mode: the core service, the IPC server for the UI, and the
//! tray icon with its own native menu (opens at once, without the UI:
//! profiles to connect, disconnect, open the app, exit). Left click opens
//! the UI's flyout.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use bluecaster_core::{Service, ServiceOptions};
use bt_host::HciCapture;
use ipc::{
    AclPacket, EncodeLoad, Event, IsoCounters, LinkCounters, LinkSample, LinkTotals, SinkSample, VoiceRxCounters,
};

use crate::state::{link_details, remote_chip};
use tao::event::{Event as TaoEvent, StartCause};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tray_icon::menu::{CheckMenuItem, ContextMenu, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};
use win_sys::notify::{Balloon, BalloonIcon, ClickAction, TrayNotifier};
use win_sys::tray_flyout::{FlyoutAction, FlyoutCodec, FlyoutDevice, FlyoutModel, TrayFlyout};

use crate::ldac_auto::{
    self, AutoSwitchMachine, HandoverTimer, LdacConfig, StandbyAudioDetector, SwitchAction, SwitchInput, WatchdogStatus,
};
use crate::state::{BalloonRequest, CoreState, TrayView};
use crate::tray_image::TrayBadge;

/// Profiles listed in the tray menu (as v1)
pub(crate) const TRAY_PROFILES: usize = 10;

/// Win32 `NOTIFYICONDATAW.szTip` holds 128 WCHARs including NUL terminator.
const TRAY_TOOLTIP_MAX_UTF16: usize = 127;

/// Edge-triggered detector that auto-dismisses the contextual "Playback paused
/// for device switch" banner as soon as media resumes externally (clicking Play
/// in Chrome/player, keyboard media key, headphone AVRCP tap, or non-SMTC
/// WASAPI Exclusive Mode playback).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExternalResumeState {
    Idle,
    /// Brief settle window right after `pause_if_playing()` so Chrome/browser
    /// SMTC has time to flip `Playing -> Paused` and drain its final audio tail.
    Settling {
        started_at: Instant,
    },
    /// Confirmed paused — any SMTC `Playing` transition, sustained non-system
    /// app audio (`> -66 dBFS`), or raw audible energy (when SMTC is absent)
    /// dismisses the banner cleanly while staying 100% immune to Windows
    /// notification chimes (`SystemSoundsSession`).
    Armed {
        baseline_audible_frames: u64,
        non_system_audio_since: Option<Instant>,
    },
}

/// Pure, unit-testable external-resume state machine.
#[derive(Debug)]
struct ExternalResumeWatcher {
    state: ExternalResumeState,
}

impl ExternalResumeWatcher {
    /// Minimum settle time after SMTC reports paused before arming audio detection.
    const PAUSE_SETTLE_MIN: Duration = Duration::from_millis(250);
    /// Settle wait when SMTC itself is unavailable (non-SMTC players).
    const NO_SMTC_SETTLE: Duration = Duration::from_millis(600);
    /// If a player stays `Playing` this long after auto-pause, it refused pause
    /// and is actively playing, so dismiss the paused banner.
    const REFUSED_PAUSE_TIMEOUT: Duration = Duration::from_secs(2);
    /// Audible PCM frames (~100 ms at 48 kHz) required to dismiss via raw audio
    /// energy ONLY when Windows SMTC itself is unavailable (e.g. WASAPI Exclusive).
    const AUDIBLE_RESUME_FRAMES: u64 = 4_800;
    /// Continuous non-system app audio duration required to dismiss while SMTC
    /// explicitly reports `Paused` (`Some(false)`) — handles starting a separate
    /// non-SMTC player while Chrome remains paused, while remaining 100% immune
    /// to Windows notification chimes (such as the "+4 s connected" balloon toast).
    const NON_SYSTEM_RESUME_WITH_SMTC_PAUSED: Duration = Duration::from_millis(600);

    fn new() -> Self {
        Self { state: ExternalResumeState::Idle }
    }

    fn arm(&mut self, now: Instant) {
        self.state = ExternalResumeState::Settling { started_at: now };
    }

    fn reset(&mut self) {
        self.state = ExternalResumeState::Idle;
    }

    /// Evaluates one poll tick. Returns `true` when external playback resumption
    /// is detected and the paused banner must be dismissed immediately.
    fn poll(
        &mut self,
        now: Instant,
        smtc_playing: Option<bool>,
        non_system_audio_active: bool,
        audible_frames: u64,
    ) -> bool {
        match self.state {
            ExternalResumeState::Idle => false,
            ExternalResumeState::Settling { started_at } => {
                let elapsed = now.saturating_duration_since(started_at);
                match smtc_playing {
                    Some(false) if elapsed >= Self::PAUSE_SETTLE_MIN => {
                        self.state = ExternalResumeState::Armed {
                            baseline_audible_frames: audible_frames,
                            non_system_audio_since: None,
                        };
                        false
                    }
                    None if elapsed >= Self::NO_SMTC_SETTLE => {
                        self.state = ExternalResumeState::Armed {
                            baseline_audible_frames: audible_frames,
                            non_system_audio_since: None,
                        };
                        false
                    }
                    Some(true) if elapsed >= Self::REFUSED_PAUSE_TIMEOUT => {
                        self.state = ExternalResumeState::Idle;
                        true
                    }
                    _ => false,
                }
            }
            ExternalResumeState::Armed { baseline_audible_frames, mut non_system_audio_since } => {
                let resumed = match smtc_playing {
                    Some(true) => true,
                    Some(false) => {
                        // Windows SMTC explicitly says the paused player is still Paused:
                        // ignore mixed `audible_frames` (which includes Windows balloon
                        // chimes from SystemSoundsSession) and ONLY dismiss if a genuine
                        // non-system app sustains audible output >= 600 ms.
                        if non_system_audio_active {
                            let since = *non_system_audio_since.get_or_insert(now);
                            now.saturating_duration_since(since) >= Self::NON_SYSTEM_RESUME_WITH_SMTC_PAUSED
                        } else {
                            non_system_audio_since = None;
                            false
                        }
                    }
                    None => {
                        let delta = audible_frames.saturating_sub(baseline_audible_frames);
                        non_system_audio_active || delta >= Self::AUDIBLE_RESUME_FRAMES
                    }
                };
                if resumed {
                    self.state = ExternalResumeState::Idle;
                    true
                } else {
                    self.state = ExternalResumeState::Armed { baseline_audible_frames, non_system_audio_since };
                    false
                }
            }
        }
    }
}

/// Zero-CPU-when-idle signal waking the `external-resume-watch` thread only
/// while the paused banner is visible.
struct ResumeBannerSignal {
    active: std::sync::Mutex<(bool, bool)>, // (banner_visible, shutdown)
    cv: std::sync::Condvar,
}

impl ResumeBannerSignal {
    fn new() -> Arc<Self> {
        Arc::new(Self { active: std::sync::Mutex::new((false, false)), cv: std::sync::Condvar::new() })
    }

    fn set_active(&self, visible: bool) {
        let mut g = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if g.0 != visible {
            g.0 = visible;
            self.cv.notify_all();
        }
    }

    fn wake(&self) {
        self.cv.notify_all();
    }

    fn shutdown(&self) {
        let mut g = self.active.lock().unwrap_or_else(|e| e.into_inner());
        g.0 = false;
        g.1 = true;
        self.cv.notify_all();
    }
}

fn run_external_resume_watcher(
    signal: Arc<ResumeBannerSignal>,
    stats: Arc<bt_host::LinkStats>,
    proxy: tao::event_loop::EventLoopProxy<UserEvent>,
    dry_run: bool,
) {
    let _com = win_sys::audio_policy::ComApartment::init_mta().ok();
    let mut watcher = ExternalResumeWatcher::new();
    let poll_interval = Duration::from_millis(180);
    let mut was_visible = false;
    loop {
        let (visible, shutdown) = {
            let mut g = signal.active.lock().unwrap_or_else(|e| e.into_inner());
            if g.1 {
                return;
            }
            if !g.0 {
                was_visible = false;
                watcher.reset();
                while !g.0 && !g.1 {
                    g = signal.cv.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                (g.0, g.1)
            } else {
                let (g2, _) = signal.cv.wait_timeout(g, poll_interval).unwrap_or_else(|e| e.into_inner());
                (g2.0, g2.1)
            }
        };
        if shutdown {
            return;
        }
        if !visible {
            was_visible = false;
            watcher.reset();
            continue;
        }
        let now = Instant::now();
        if !was_visible {
            was_visible = true;
            watcher.arm(now);
        }
        if dry_run {
            continue;
        }
        let smtc_playing = win_sys::media_keys::any_session_playing();
        let non_system_audio_active = win_sys::audio_policy::active_default_render_playback_peak().is_some();
        let audible = stats.audible_frames.load(Ordering::Relaxed);
        if watcher.poll(now, smtc_playing, non_system_audio_active, audible) {
            tracing::info!(
                "media: external playback resume detected (smtc_playing={smtc_playing:?}, non_system_audio={non_system_audio_active}, audible_frames={audible}) — dismissing paused banner"
            );
            signal.set_active(false);
            was_visible = false;
            let _ = proxy.send_event(UserEvent::AutoPausedBanner(false));
        }
    }
}

enum UserEvent {
    Tray(TrayView),
    AutoSwitchState { enabled: bool, switching: bool, status_note: Option<String> },
    AutoPausedBanner(bool),
    Menu(String),
    Click,
    Flyout(FlyoutAction),
    QuickSettingsOpened,
    Balloon(BalloonRequest),
    Quit,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct StartupOptions {
    connect_device: Option<String>,
    codec: Option<String>,
    quality: Option<String>,
    abr: Option<bool>,
    ldac_auto: bool,
    dry_run_tray: bool,
    allow_untested: bool,
    allow_experimental: bool,
    force_unsupported: bool,
    skip_recovery_check: bool,
}

fn parse_startup_options(args: &[String]) -> StartupOptions {
    let mut opts = StartupOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--connect-device" if i + 1 < args.len() => {
                opts.connect_device = Some(args[i + 1].clone());
                i += 2;
            }
            "--codec" if i + 1 < args.len() => {
                opts.codec = Some(args[i + 1].to_ascii_lowercase());
                i += 2;
            }
            "--quality" if i + 1 < args.len() => {
                opts.quality = Some(args[i + 1].to_ascii_lowercase());
                i += 2;
            }
            "--abr" => {
                opts.abr = Some(true);
                i += 1;
            }
            "--no-abr" => {
                opts.abr = Some(false);
                i += 1;
            }
            a if a == ldac_auto::ARG_LDAC_AUTO => {
                opts.ldac_auto = true;
                i += 1;
            }
            "--dry-run-tray" => {
                opts.dry_run_tray = true;
                i += 1;
            }
            "--allow-untested" => {
                opts.allow_untested = true;
                i += 1;
            }
            "--allow-experimental" => {
                opts.allow_experimental = true;
                i += 1;
            }
            "--force-unsupported" => {
                opts.force_unsupported = true;
                i += 1;
            }
            "--skip-recovery-check" => {
                opts.skip_recovery_check = true;
                i += 1;
            }
            _ => i += 1,
        }
    }
    opts
}

fn codec_preset_from_config(cfg: &LdacConfig) -> FlyoutCodec {
    match cfg.audio.preferred_codec.trim().to_ascii_lowercase().as_str() {
        "aac" => FlyoutCodec::Aac,
        "sbcxq" | "sbc-xq" | "sbc_xq" | "sbc" => FlyoutCodec::SbcXq,
        _ => FlyoutCodec::Ldac990,
    }
}

/// Resolves which of the 3 UI codec buttons (`LDAC 990` | `AAC VBR 5` | `SBC-XQ`)
/// should be highlighted: reflects the actually streaming codec while connected
/// (so SBC-only speakers like Marshall Emberton II immediately show `SBC-XQ`),
/// falling back to `ldac_config.json` while in Standby.
fn selected_codec_for_ui(view: &TrayView, cfg: &LdacConfig) -> FlyoutCodec {
    if view.streaming
        && let Some(badge) = view.codec_badge.as_deref()
    {
        let upper = badge.trim().to_ascii_uppercase();
        if upper.contains("LDAC") {
            return FlyoutCodec::Ldac990;
        }
        if upper.contains("AAC") {
            return FlyoutCodec::Aac;
        }
        if upper.contains("SBC") {
            return FlyoutCodec::SbcXq;
        }
    }
    codec_preset_from_config(cfg)
}

#[cfg(test)]
fn apply_preset_to_config(cfg: &mut LdacConfig, preset: FlyoutCodec) {
    apply_preset_for_device(cfg, preset, None);
}

fn apply_preset_for_device(cfg: &mut LdacConfig, preset: FlyoutCodec, active_device: Option<&str>) {
    match preset {
        FlyoutCodec::Ldac990 => {
            cfg.audio.preferred_codec = "ldac".into();
            cfg.audio.ldac_quality = "hq".into();
            cfg.audio.adaptive_bitrate = false;
        }
        FlyoutCodec::Aac => {
            cfg.audio.preferred_codec = "aac".into();
            cfg.audio.ldac_quality = "hq".into();
            cfg.audio.adaptive_bitrate = true;
        }
        FlyoutCodec::SbcXq => {
            cfg.audio.preferred_codec = "sbcxq".into();
            cfg.audio.ldac_quality = "hq".into();
            cfg.audio.adaptive_bitrate = true;
        }
    }
    if let Some(active) = active_device
        && let Some(h) = cfg.target_headphones.iter_mut().find(|h| h.name.eq_ignore_ascii_case(active))
    {
        h.preferred_codec = cfg.audio.preferred_codec.clone();
        return;
    }
    for h in &mut cfg.target_headphones {
        h.preferred_codec = cfg.audio.preferred_codec.clone();
    }
}

fn truncate_utf16(text: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in text.chars() {
        let len = ch.len_utf16();
        if units + len > max_units {
            break;
        }
        out.push(ch);
        units += len;
    }
    out
}

fn format_rate_khz(rate_hz: u32) -> String {
    if rate_hz == 0 {
        return String::new();
    }
    if rate_hz.is_multiple_of(1000) {
        format!("{}k", rate_hz / 1000)
    } else {
        format!("{:.1}k", f64::from(rate_hz) / 1000.0)
    }
}

fn format_codec_summary(view: &TrayView, compact: bool) -> String {
    let codec = view.codec_badge.as_deref().unwrap_or("LDAC");
    let upper = codec.to_ascii_uppercase();
    let rate = format_rate_khz(view.sample_rate);
    if upper.contains("AAC") {
        let mode = if view.abr { "VBR 5" } else { "CBR" };
        if compact {
            format!("AAC {mode} {rate}")
        } else if view.bitrate_kbps > 0 {
            format!("AAC {mode} · ~{} kbps · {} Hz", view.bitrate_kbps, view.sample_rate)
        } else {
            format!("AAC {mode} · {} Hz", view.sample_rate)
        }
    } else if upper.contains("LDAC") {
        let abr_tag = if view.abr { " ABR" } else { "" };
        if compact {
            format!("LDAC {}k {}b/{}{}", view.bitrate_kbps, view.bits, rate, abr_tag)
        } else {
            format!(
                "LDAC {} kbps · {}-bit / {} Hz{}",
                view.bitrate_kbps,
                view.bits,
                view.sample_rate,
                if view.abr { " (ABR)" } else { "" }
            )
        }
    } else if upper.contains("SBC") && upper.contains("XQ") {
        if compact {
            if view.bitrate_kbps > 0 {
                format!("SBC-XQ {}k {rate}", view.bitrate_kbps)
            } else {
                format!("SBC-XQ {rate}")
            }
        } else if view.bitrate_kbps > 0 {
            format!("SBC-XQ · {} kbps · {}-bit / {} Hz", view.bitrate_kbps, view.bits.max(16), view.sample_rate)
        } else {
            format!("SBC-XQ · {}-bit / {} Hz", view.bits.max(16), view.sample_rate)
        }
    } else if view.bitrate_kbps > 0 {
        if compact {
            format!("{codec} {}k {rate}", view.bitrate_kbps)
        } else {
            format!("{codec} {} kbps · {}-bit / {} Hz", view.bitrate_kbps, view.bits, view.sample_rate)
        }
    } else {
        codec.to_string()
    }
}

fn hid_summary_line(view: &TrayView, cfg: &LdacConfig, compact: bool) -> (String, bool) {
    if !view.hid_devices.is_empty() {
        let connected: Vec<&str> = view.hid_devices.iter().filter(|(_, c)| *c).map(|(n, _)| n.as_str()).collect();
        if !connected.is_empty() {
            let names = connected.join(", ");
            let line = if compact { format!("HID: {names} (On)") } else { format!("HID: {names} — Connected") };
            return (line, true);
        }
        let first = view.hid_devices[0].0.as_str();
        let line = if compact { format!("HID: {first} (Wait)") } else { format!("HID: {first} — Waiting...") };
        return (line, false);
    }
    if let Some(dev) = cfg.ble_hid_devices.iter().find(|d| d.enabled) {
        if view.streaming {
            let line =
                if compact { format!("HID: {} (Wait)", dev.name) } else { format!("HID: {} — Waiting...", dev.name) };
            return (line, false);
        }
        let line = if compact {
            format!("HID: {} (Native BT)", dev.name)
        } else {
            format!("HID: {} — Native Windows BT", dev.name)
        };
        return (line, false);
    }
    ("HID: None configured".into(), false)
}

/// True when the core is actively paging/handshaking with a target headphone on
/// WinUSB, before A2DP streaming is actually established.
fn is_connecting_state(view: &TrayView, status_note: Option<&str>) -> bool {
    !view.streaming && (view.connecting || status_note.is_some_and(|n| n.starts_with("Connecting ")))
}

/// Resolves the target headphone label while connecting (preferring the live
/// `TrayView` device name, falling back to `status_note` `"Connecting <name>..."`).
fn connecting_device_label<'a>(view: &'a TrayView, status_note: Option<&'a str>) -> &'a str {
    if let Some(d) = view.device_name.as_deref().filter(|s| !s.is_empty()) {
        return d;
    }
    if let Some(p) = view.active_profile.as_deref().filter(|s| !s.is_empty()) {
        return p;
    }
    if let Some(note) = status_note
        && let Some(rest) = note.strip_prefix("Connecting ")
    {
        let trimmed = rest.trim_end_matches("...").trim();
        if !trimmed.is_empty() {
            return trimmed;
        }
    }
    "Headphones"
}

/// Formats the rich Windows system tray hover tooltip, guaranteed to stay
/// within Win32's 127 UTF-16 code unit limit without mid-word truncation.
pub(crate) fn format_rich_tooltip(
    view: &TrayView,
    cfg: &LdacConfig,
    auto_enabled: bool,
    switching: bool,
    status_note: Option<&str>,
) -> String {
    let text = if switching {
        let note = status_note.unwrap_or("Switching Bluetooth adapter...");
        format!("BlueCaster Hi-Fi: Switching\n{note}")
    } else if view.streaming {
        let dev = view.device_name.as_deref().or(view.active_profile.as_deref()).unwrap_or("Bluetooth Audio");
        let codec_line = format_codec_summary(view, true);
        let (hid_line, _) = hid_summary_line(view, cfg, true);
        let vol_str = if view.volume_muted || view.volume_percent == Some(0) {
            "Vol: Muted".to_string()
        } else if let Some(pct) = view.volume_percent {
            format!("Vol: {pct}%")
        } else {
            "Vol: --".to_string()
        };
        let full = format!("BlueCaster Hi-Fi: {dev} · {codec_line}\n{hid_line}\n{vol_str}");
        if full.encode_utf16().count() <= TRAY_TOOLTIP_MAX_UTF16 {
            full
        } else {
            // Compact device name slightly while keeping codec, HID, and volume visible
            let short_dev = truncate_utf16(dev, 18);
            let short_hid = truncate_utf16(&hid_line, 34);
            format!("BlueCaster Hi-Fi: {short_dev} · {codec_line}\n{short_hid} · {vol_str}")
        }
    } else if is_connecting_state(view, status_note) {
        let dev = connecting_device_label(view, status_note);
        let (hid_line, _) = hid_summary_line(view, cfg, true);
        format!("BlueCaster Hi-Fi: Connecting {dev}...\nPaging / handshaking (auto-rollback 12s)\n{hid_line}")
    } else {
        let fallback_mode = cfg.native_bt_status_label();
        let mode = status_note.unwrap_or(fallback_mode.as_str());
        let auto = if auto_enabled { "Auto-Switch: On" } else { "Auto-Switch: Off" };
        let hid_name = cfg.ble_hid_devices.iter().find(|d| d.enabled).map(|d| d.name.as_str()).unwrap_or("Native");
        format!("BlueCaster Hi-Fi: Standby\n{mode}\n{auto} · HID: {hid_name}")
    };
    truncate_utf16(&text, TRAY_TOOLTIP_MAX_UTF16)
}

fn build_flyout_model(
    view: &TrayView,
    cfg: &LdacConfig,
    auto_enabled: bool,
    switching: bool,
    status_note: Option<&str>,
    auto_paused_banner: bool,
    disconnecting_profile: Option<&str>,
) -> FlyoutModel {
    let light = win_sys::tray_badge::taskbar_is_light();
    let connecting = is_connecting_state(view, status_note);
    let connecting_label = connecting.then(|| connecting_device_label(view, status_note));
    let badge = TrayBadge::from_stream(
        view.streaming,
        view.codec_badge.as_deref(),
        view.bitrate_kbps,
        &cfg.audio.ldac_quality,
        switching || connecting,
    );
    let accent = badge.accent_rgb(light);
    let (title, subtitle) = if switching {
        ("BlueCaster Hi-Fi · Switching".into(), status_note.unwrap_or("Handing off Bluetooth adapter cleanly").into())
    } else if view.streaming {
        let dev = view.device_name.as_deref().or(view.active_profile.as_deref()).unwrap_or("Connected Headphones");
        ("BlueCaster Hi-Fi Active".into(), format!("{dev} · {}", format_codec_summary(view, false)))
    } else if connecting {
        let dev = connecting_label.unwrap_or("Headphones");
        ("BlueCaster Hi-Fi · Connecting".into(), format!("Connecting {dev}... (handshaking A2DP)"))
    } else {
        let default_sub = cfg.native_bt_status_label();
        ("BlueCaster Hi-Fi Standby".into(), status_note.map(str::to_owned).unwrap_or(default_sub))
    };
    let (hid_line, hid_connected) = hid_summary_line(view, cfg, false);

    let mut devices: Vec<FlyoutDevice> = view
        .profiles
        .iter()
        .zip(&view.labels)
        .take(6)
        .map(|(name, label)| {
            let dev_disconnecting = disconnecting_profile.is_some_and(|d| d.eq_ignore_ascii_case(name));
            let active = !dev_disconnecting && view.streaming && view.active_profile.as_deref() == Some(name.as_str());
            let dev_connecting = !dev_disconnecting
                && connecting
                && (view.active_profile.as_deref() == Some(name.as_str())
                    || connecting_label.is_some_and(|c| c.eq_ignore_ascii_case(label)));
            let output_label = if active {
                Some(format!("Output: {}", audio_capture::format_dynamic_endpoint_name(label)))
            } else {
                None
            };
            FlyoutDevice {
                profile_name: name.clone(),
                label: label.clone(),
                output_label,
                active,
                connecting: dev_connecting,
                disconnecting: dev_disconnecting,
            }
        })
        .collect();
    if devices.is_empty() {
        for target in cfg.target_headphones.iter().filter(|h| h.enabled).take(6) {
            let dev_disconnecting = disconnecting_profile.is_some_and(|d| d.eq_ignore_ascii_case(&target.name));
            let dev_connecting = !dev_disconnecting
                && connecting
                && connecting_label.is_some_and(|c| c.eq_ignore_ascii_case(&target.name));
            devices.push(FlyoutDevice {
                profile_name: target.name.clone(),
                label: target.name.clone(),
                output_label: None,
                active: false,
                connecting: dev_connecting,
                disconnecting: dev_disconnecting,
            });
        }
    }

    let on_winusb = view.streaming
        || connecting
        || switching
        || status_note.is_some_and(|n| n.to_ascii_lowercase().contains("winusb"));

    let rf_telemetry_line = if view.streaming {
        let mut parts = Vec::with_capacity(4);
        if view.rf_acl_rtt_us > 0 {
            if view.rf_acl_rtt_us >= 1000 {
                parts.push(format!("RTT {:.1} ms", f64::from(view.rf_acl_rtt_us) / 1000.0));
            } else {
                parts.push(format!("RTT {} µs", view.rf_acl_rtt_us));
            }
        }
        parts.push(format!("ACL {}", view.rf_acl_backlog));
        if let Some(rssi) = view.rf_rssi {
            parts.push(format!("RSSI {rssi} dB"));
        }
        if let Some(lq) = view.rf_link_quality {
            parts.push(format!("LQ {lq}"));
        }
        Some(format!("RF Link: {}", parts.join(" · ")))
    } else {
        None
    };

    FlyoutModel {
        streaming: view.streaming,
        switching: switching || connecting,
        title,
        subtitle,
        hid_line,
        hid_connected,
        rf_telemetry_line,
        auto_paused_banner: view.streaming && auto_paused_banner,
        selected_codec: selected_codec_for_ui(view, cfg),
        devices,
        auto_switch: auto_enabled,
        can_restore_native: on_winusb,
        status_accent: accent,
    }
}

/// No full desktop GUI window in this lean tray-only build.
fn launch_ui(_arg: Option<&str>) {
    tracing::debug!("tray-only build: desktop GUI window is intentionally omitted");
}

fn tr(lang: &str, key: &str, default: &str) -> String {
    bluecaster_core::messages::translate(lang, key, default)
}

/// The tray menu's noise control (AirPods, #595): a heading that cannot be
/// chosen, then each listening mode
pub(crate) struct NoiseMenu {
    pub title: String,
    pub modes: Vec<NoiseItem>,
}

/// A listening mode in the tray menu: "noise:<i>" of `TrayView::noise_modes`,
/// checked when in force
pub(crate) struct NoiseItem {
    pub id: String,
    pub label: String,
    pub checked: bool,
}

/// None when the earbuds offer no listening modes
pub(crate) fn noise_menu(view: &TrayView) -> Option<NoiseMenu> {
    if view.noise_modes.is_empty() {
        return None;
    }
    let lang = view.language.as_str();
    let modes = view.noise_modes.iter().enumerate().map(|(i, &m)| {
        let (key, default) = match m {
            ipc::NoiseMode::Off => ("ui.home.noise_off", "Off"),
            ipc::NoiseMode::NoiseCancellation => ("ui.home.noise_cancellation", "Noise cancellation"),
            ipc::NoiseMode::Transparency => ("ui.home.noise_transparency", "Transparency"),
            ipc::NoiseMode::Adaptive => ("ui.home.noise_adaptive", "Adaptive"),
        };
        NoiseItem { id: format!("noise:{i}"), label: tr(lang, key, default), checked: view.noise == Some(m) }
    });
    Some(NoiseMenu { title: tr(lang, "ui.home.noise_control", "Noise control"), modes: modes.collect() })
}

/// The listening mode a "noise:<i>" menu item stands for
pub(crate) fn noise_mode_of(view: &TrayView, id: &str) -> Option<ipc::NoiseMode> {
    let i = id.strip_prefix("noise:")?.parse::<usize>().ok()?;
    view.noise_modes.get(i).copied()
}

fn build_menu(
    view: &TrayView,
    cfg: &LdacConfig,
    auto_enabled: bool,
    switching: bool,
    status_note: Option<&str>,
) -> Menu {
    let menu = Menu::new();
    let connecting = is_connecting_state(view, status_note);
    let status_text = if switching {
        "BlueCaster Hi-Fi · Switching Adapter...".to_string()
    } else if view.streaming {
        let dev = view.device_name.as_deref().unwrap_or("Audio");
        format!("BlueCaster Hi-Fi · {dev} ({})", format_codec_summary(view, true))
    } else if connecting {
        let dev = connecting_device_label(view, status_note);
        format!("BlueCaster Hi-Fi · Connecting {dev}...")
    } else {
        "BlueCaster Hi-Fi · Standby".to_string()
    };
    // 1. Disabled status header
    let _ = menu.append(&MenuItem::with_id("status", status_text, false, None));
    let _ = menu.append(&PredefinedMenuItem::separator());
    // 2. Bold default primary action (Win32 SetMenuDefaultItem at index 2)
    let _ = menu.append(&MenuItem::with_id("open_flyout", "Open BlueCaster Hi-Fi Control...", true, None));
    let _ = menu.append(&PredefinedMenuItem::separator());
    // 3. Fixed 3-codec selector (`LDAC 990` | `AAC VBR 5` | `SBC-XQ`)
    let selected = selected_codec_for_ui(view, cfg);
    let _ = menu.append(&CheckMenuItem::with_id(
        "codec:ldac_990",
        "LDAC 990",
        true,
        selected == FlyoutCodec::Ldac990,
        None,
    ));
    let _ = menu.append(&CheckMenuItem::with_id("codec:aac", "AAC VBR 5", true, selected == FlyoutCodec::Aac, None));
    let _ = menu.append(&CheckMenuItem::with_id("codec:sbc_xq", "SBC-XQ", true, selected == FlyoutCodec::SbcXq, None));
    let _ = menu.append(&PredefinedMenuItem::separator());
    // 4. Paired headphones with checkmark on active device
    for (i, (name, label)) in view.profiles.iter().zip(&view.labels).take(TRAY_PROFILES).enumerate() {
        let active = view.streaming && view.active_profile.as_deref() == Some(name.as_str());
        let _ = menu.append(&CheckMenuItem::with_id(format!("profile:{i}"), label, true, active, None));
    }
    if !view.profiles.is_empty() {
        let _ = menu.append(&PredefinedMenuItem::separator());
    }
    if let Some(noise) = noise_menu(view) {
        let _ = menu.append(&MenuItem::with_id("noise", noise.title, false, None));
        for m in noise.modes {
            let _ = menu.append(&CheckMenuItem::with_id(m.id, m.label, true, m.checked, None));
        }
        let _ = menu.append(&PredefinedMenuItem::separator());
    }
    // 5. Auto-switch toggle + Disconnect & Restore Native BT
    let _ = menu.append(&CheckMenuItem::with_id("auto_switch", "Auto-Switch on PC Audio", true, auto_enabled, None));
    let _ = menu.append(&MenuItem::with_id(
        "disconnect",
        "Disconnect & Restore Native BT",
        view.streaming || connecting || switching || status_note.is_some_and(|n| n.contains("WinUSB")),
        None,
    ));
    if ldac_auto::detect_independent_virtual_endpoint().is_none() {
        let _ = menu.append(&MenuItem::with_id(
            "install_virtual_audio",
            "Install Independent Audio Endpoint (VB-CABLE)...",
            true,
            None,
        ));
    }
    let _ = menu.append(&PredefinedMenuItem::separator());
    // 6. Exit
    let _ = menu.append(&MenuItem::with_id("exit", "Exit", true, None));
    // Mark "Open BlueCaster Hi-Fi Control..." (pos 2) bold per Windows notification-area guidelines
    let _ = win_sys::window::set_default_menu_item(menu.hpopupmenu(), 2);
    menu
}

/// The sampler's tick: link samples 4 times a second while a UI subscribes
const SAMPLE: Duration = Duration::from_millis(250);
/// Ticks between the flow's audio rates and receiver test updates (1 s)
const RATE_TICKS: u64 = 4;
/// Ticks between capture size updates (2 s)
const CAPTURE_TICKS: u64 = 8;

/// The ISO counters of an LE Audio (experimental) stream on `cis` CIS
fn iso_counters(cis: u32, s: &bt_host::LeStreamStats) -> IsoCounters {
    IsoCounters {
        cis,
        sdu_sets: s.sets_sent,
        silence: s.silence_sets,
        underruns: s.underruns,
        dropped: s.overflows,
        prefill: s.prefill,
        transport_latency_us: (s.transport_latency_us > 0).then_some(s.transport_latency_us),
    }
}

/// The counters a link sample works with (those of the last one)
#[derive(Debug, Clone, Copy)]
struct SampleCounters {
    at: Instant,
    totals: LinkTotals,
    /// LinkStats::acl_packets_sent
    acl_packets: u64,
    encode: bt_host::EncodeTotals,
    /// An LE Audio stream's bytes and SDUs sent
    le_sent: Option<(u64, u64)>,
}

/// An LE Audio stream on `cis` CIS and its sender's counters
type LeSending = (u32, bt_host::LeStreamStats);

/// The encoder's time between two samples; None when nothing was encoded
fn encode_load(prev: &bt_host::EncodeTotals, now: &bt_host::EncodeTotals, peak_ns: u64) -> Option<Box<EncodeLoad>> {
    let calls = now.calls.saturating_sub(prev.calls);
    let busy = now.busy_ns.saturating_sub(prev.busy_ns) as f64;
    let audio = now.audio_ns.saturating_sub(prev.audio_ns);
    (calls > 0 && audio > 0).then(|| {
        Box::new(EncodeLoad {
            load: busy / audio as f64,
            avg_us: busy / calls as f64 / 1000.0,
            max_us: peak_ns as f64 / 1000.0,
        })
    })
}

impl SampleCounters {
    fn now(stats: &bt_host::LinkStats, le: Option<&LeSending>, at: Instant) -> SampleCounters {
        SampleCounters {
            at,
            totals: crate::state::link_totals(stats).0,
            acl_packets: stats.acl_packets_sent.load(Ordering::Relaxed),
            encode: stats.encode.totals(),
            le_sent: le.map(|(_, s)| (s.bytes_sent, s.sdus_sent)),
        }
    }
}

/// A link sample from the counters now and those of the last sample; `le`:
/// an LE Audio stream's counters (the rates are its SDUs', drops its sets
/// dropped and send errors, the A2DP media figures 0 / None);
/// `voice`: A2DP suspended for a classic device's call link: the media
/// figures are its SCO payloads, and what only an ACL stream has (airtime,
/// the send queue, the adapter's backlog, the A2DP encoder, the device's
/// delay) is None
fn link_sample(
    time_ms: u64,
    stats: &bt_host::LinkStats,
    last: Option<SampleCounters>,
    now: Instant,
    source_rate: u32,
    le: Option<LeSending>,
    voice: bool,
) -> (LinkSample, SampleCounters) {
    let iso = le.as_ref().map(|(cis, s)| iso_counters(*cis, s));
    let le_sent = le.as_ref().map(|(_, s)| (s.bytes_sent, s.sdus_sent));
    let (total, start, starts) = crate::state::link_totals(stats);
    let acl_packets = stats.acl_packets_sent.load(Ordering::Relaxed);
    let encode_totals = stats.encode.totals();
    let encode_peak = stats.encode.peak_ns.take();
    let encode = last.and_then(|prev| encode_load(&prev.encode, &encode_totals, encode_peak)).filter(|_| !voice);
    let (bps, pps, acl_ps) = match last {
        Some(prev) => {
            let dt = now.duration_since(prev.at).as_secs_f64().max(0.001);
            let d = total.since(&prev.totals);
            let acl = acl_packets.saturating_sub(prev.acl_packets);
            (d.bytes as f64 / dt, d.packets as f64 / dt, acl as f64 / dt)
        }
        None => (0.0, 0.0, 0.0),
    };
    let link = stats.link();
    // The ACL airtime only for ACL packets
    let air =
        bluecaster_core::link::airtime_on(pps, bps, link.remote_features.as_ref()).filter(|_| !voice && iso.is_none());
    // LE Audio: what its sender handed the adapter (issue #86: Link
    // Quality showed nothing while LE Audio streamed)
    let (bps, pps) = match (le_sent, last.and_then(|p| p.le_sent.map(|s| (p.at, s)))) {
        (Some((bytes, sdus)), Some((at, (prev_bytes, prev_sdus)))) => {
            let dt = now.duration_since(at).as_secs_f64().max(0.001);
            (bytes.saturating_sub(prev_bytes) as f64 / dt, sdus.saturating_sub(prev_sdus) as f64 / dt)
        }
        (Some(_), None) => (0.0, 0.0),
        (None, _) => (bps, pps),
    };
    let mut since = total.since(&start);
    if let Some((_, s)) = &le {
        since.dropped = s.overflows + s.send_errors;
    }
    let radio = stats.radio();
    // The most the controller held since the last sample: while an A2DP
    // stream sends
    let backlog = stats.controller_backlog_peak.take();
    let a2dp = iso.is_none() && source_rate > 0 && !voice;
    let sample = LinkSample {
        time_ms,
        rssi: radio.rssi,
        afh_in_use: radio.afh_in_use,
        afh_usable: radio.afh_usable,
        afh_avoided: radio.afh_avoided,
        afh_map: radio.afh_map.map(|m| m.to_vec()),
        bytes_per_second: bps,
        packets_per_second: pps,
        queue_depth: if iso.is_some() || voice { 0 } else { stats.queue_depth.load(Ordering::Relaxed) },
        dropped: since.dropped,
        capture_dropped: since.capture_dropped,
        airtime: air.map_or(0.0, |a| a.airtime),
        avg_packet_bytes: air.map(|a| a.avg_packet_bytes),
        acl_packet: air.map(|a| AclPacket {
            name: a.packet.into(),
            slots: a.slots,
            from_features: Some(a.from_features),
        }),
        bandwidth_share: air.map(|a| a.bandwidth_share),
        queue_capacity: (iso.is_none() && !voice).then_some(bt_host::stats::MEDIA_QUEUE_PACKETS as u32),
        // With the audio held back unencoded (developer mode), which waits
        // for the radio as well
        queue_ms: (iso.is_none() && !voice)
            .then(|| stats.queue_wait_ms.load(Ordering::Relaxed) + stats.held_ms.load(Ordering::Relaxed)),
        encode,
        sink_delay_ms: if iso.is_some() || voice { None } else { stats.sink_delay().map(|d| d.as_secs_f64() * 1000.0) },
        source_rate: Some(source_rate),
        counters: Some(LinkCounters { total, stream_start: start, stream_starts: starts }),
        iso,
        controller_backlog: a2dp.then_some(backlog as u32),
        controller_backlog_ms: a2dp.then(|| bluecaster_core::link::backlog_ms(backlog, acl_ps)).flatten(),
        remote_chip: remote_chip(&link).map(Box::new),
        link_details: link_details(&link).map(Box::new),
        capture_discontinuities: Some(since.capture_discontinuities),
        capture_lost: Some(since.capture_lost),
        voice: voice.then_some(true),
        voice_rx: voice.then(|| VoiceRxCounters {
            packets: stats.voice_rx_packets.load(Ordering::Relaxed),
            bad: stats.voice_rx_bad.load(Ordering::Relaxed),
            concealed: stats.voice_rx_concealed.load(Ordering::Relaxed),
        }),
        sink: None,
    };
    (sample, SampleCounters { at: now, totals: total, acl_packets, encode: encode_totals, le_sent })
}

/// The A2DP sink tool's counters a sample works with (those of the last one)
#[derive(Debug, Clone, Copy)]
struct SinkCounters {
    at: Instant,
    packets: u64,
    bytes: u64,
}

/// The sink tool's part of a link sample from its reception now and the
/// counters of the last sample. The air time is estimated as the sending
/// side's (crate link::airtime_on): the average packet received on the
/// smallest packet type that carries it among those the source's features
/// allow (EDR 3 Mbps while they are not known), with our reply slot.
/// Packets the source sent again, and those that never arrived, are not
/// seen here, so the real share can be higher.
fn sink_sample(
    r: &bluecaster_core::sink::Reception,
    last: Option<SinkCounters>,
    now: Instant,
) -> (SinkSample, SinkCounters) {
    let (bps, pps) = match last {
        Some(prev) => {
            let dt = now.duration_since(prev.at).as_secs_f64().max(0.001);
            (r.bytes.saturating_sub(prev.bytes) as f64 / dt, r.packets.saturating_sub(prev.packets) as f64 / dt)
        }
        None => (0.0, 0.0),
    };
    let air = bluecaster_core::link::airtime_on(pps, bps, r.radio.features.as_ref());
    let s = SinkSample {
        bytes_per_second: bps,
        packets_per_second: pps,
        packets: r.report.packets,
        lost: r.report.lost,
        late: r.report.late,
        errors: r.report.errors,
        buffer_ms: r.report.buffer_ms,
        drift_ppm: r.report.drift_ppm,
        rssi: r.radio.rssi,
        afh_in_use: r.radio.afh_in_use,
        afh_map: r.radio.afh_map.map(|m| m.to_vec()),
        airtime: air.map(|a| a.airtime),
        acl_packet: air.map(|a| AclPacket {
            name: a.packet.into(),
            slots: a.slots,
            from_features: Some(a.from_features),
        }),
        same_adapter: r.same_adapter,
    };
    (s, SinkCounters { at: now, packets: r.packets, bytes: r.bytes })
}

/// Link samples while a UI subscribes (with the A2DP sink tool's reception
/// while it is on); every second the stream's rates (the
/// flow's Audio step) and the receiver test's state; every two seconds the
/// HCI capture's size
pub(crate) async fn sampler(state: Arc<CoreState>) {
    let stats = state.service.stats();
    let mut tick = tokio::time::interval(SAMPLE);
    let mut last_link: Option<SampleCounters> = None;
    let mut last_sink: Option<SinkCounters> = None;
    let mut last_rates: Option<(Instant, LinkTotals)> = None;
    let mut n: u64 = 0;
    loop {
        tick.tick().await;
        n += 1;
        let now = Instant::now();
        if n.is_multiple_of(RATE_TICKS) {
            let (mut total, _, _) = crate::state::link_totals(&stats);
            // LE Audio: its sender's SDUs, not the A2DP counters (they stood
            // still, and the flow's Audio step warned "no packets sent")
            let le = state.with_snapshot(|s| s.stream.info.as_ref().is_some_and(|i| i.le.is_some()));
            if let Some(h) = state.service.host().filter(|_| le) {
                let s = h.le_stream_stats();
                total.packets = s.sdus_sent;
                total.bytes = s.bytes_sent;
            }
            if let Some((t, prev)) = last_rates {
                let d = total.since(&prev);
                let secs = now.duration_since(t).as_secs_f64();
                state.set_rates(Some(bluecaster_core::link::audio_rates(d.packets, d.bytes, d.capture_frames, secs)));
            }
            last_rates = Some((now, total));
            state.publish_receiver();
        }
        if n.is_multiple_of(CAPTURE_TICKS) {
            state.refresh_capture();
            state.expire_verbose();
        }
        // ABR: the bit rate and SBC bitpool as they move
        state.apply_live_codec(stats.live_codec());
        // The bit rate lowered while the link is slow after a voice link
        let slow = stats.slow_link.load(std::sync::atomic::Ordering::Acquire);
        state.apply_slow_link(stats.live_codec().filter(|_| slow).map(|l| l.bitrate_kbps));
        if !state.link_subscribed() {
            last_link = None;
            last_sink = None;
            continue;
        }
        // The A2DP sink tool (developer mode), with or without a stream
        let sink = state.service.sink_reception().map(|r| {
            let (s, counters) = sink_sample(&r, last_sink, now);
            last_sink = Some(counters);
            Box::new(s)
        });
        if sink.is_none() {
            last_sink = None;
        }
        let (source_rate, le_cis, voice) = state.with_snapshot(|s| match (&s.stream.state, &s.stream.info) {
            (ipc::StreamState::Streaming, Some(i)) => {
                let call = s.stream.voice.as_ref().filter(|v| v.link == "hfp");
                // The uplink captures at the call link's rate
                (call.map_or(i.source_sample_rate, |v| v.rate), i.le.as_ref().map(|l| l.cis), call.is_some())
            }
            _ => (0, None, false),
        });
        // LE Audio (experimental): the sender's counters
        let le = le_cis.and_then(|cis| state.service.host().map(|h| (cis, h.le_stream_stats())));
        // A new subscription: no rate without the last counters, and a 0 would
        // show as a dip in the charts
        if last_link.is_none() {
            last_link = Some(SampleCounters::now(&stats, le.as_ref(), now));
            // The backlog peak from before the subscription
            stats.controller_backlog_peak.take();
            continue;
        }
        let time_ms = state.started.elapsed().as_millis() as u64;
        let (mut sample, counters) = link_sample(time_ms, &stats, last_link, now, source_rate, le, voice);
        last_link = Some(counters);
        sample.sink = sink;
        state.publish(Event::Link(sample));
    }
}

/// Quiet time after a change to Windows' audio devices before they are read
const AUDIO_ENDPOINTS_SETTLE: Duration = Duration::from_millis(500);

/// How often the core looks whether v1 runs
const V1_CHECK: Duration = Duration::from_secs(3);

/// How long the start waits for v1 to exit when asked
const V1_EXIT_WAIT: Duration = Duration::from_secs(10);

/// v2 replaces v1 like a newer version: a running v1 is asked to exit (and
/// waited for, so that the adapter is free), then v1's mutex is held so
/// that a v1 started later quits at once. None if v1 still runs (it did not
/// exit, or runs elevated): [`watch_v1`] then takes the mutex once it exits.
pub(crate) fn replace_v1() -> Option<win_sys::single_instance::SingleInstance> {
    use win_sys::single_instance::{SingleInstance, V1_MUTEX_NAME, ask_v1_to_exit, is_held};
    if is_held(V1_MUTEX_NAME) {
        let asked = ask_v1_to_exit();
        tracing::info!("A2DPWB v1 runs: asked {asked} window(s) to exit");
        let until = Instant::now() + V1_EXIT_WAIT;
        while is_held(V1_MUTEX_NAME) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    match SingleInstance::acquire(V1_MUTEX_NAME) {
        Ok(Some(g)) => Some(g),
        Ok(None) => {
            tracing::warn!("A2DPWB v1 still runs: it may hold the Bluetooth adapter");
            None
        }
        Err(e) => {
            tracing::warn!("v1 mutex: {e}");
            None
        }
    }
}

/// How long the start waits for a 2.0.x core to exit when asked (it stops
/// its stream and releases the adapter first)
const OLD_CORE_EXIT_WAIT: Duration = Duration::from_secs(8);

/// How often the core tries to take the 2.0.x core's mutex while it could
/// not (the old core did not exit when asked)
const OLD_CORE_CHECK: Duration = Duration::from_secs(5);

/// A 2.0.x core (A2DPWB) that runs is asked to exit, like `--quit` does,
/// and waited for; then its mutex is held too, so that a 2.0.x core started
/// later (an old shortcut) quits at once and its UI talks to this core over
/// the old pipe name. None if it still runs: [`hold_old_core_mutex`] takes
/// the mutex once it has exited.
pub(crate) fn replace_old_core() -> Option<win_sys::single_instance::SingleInstance> {
    crate::quit::stop_old_core(OLD_CORE_EXIT_WAIT);
    match win_sys::single_instance::SingleInstance::acquire(&ipc::old_core_mutex_name()) {
        Ok(g) => g,
        Err(e) => {
            tracing::warn!("2.0.x core mutex: {e}");
            None
        }
    }
}

/// Takes the 2.0.x core's mutex once it is free and holds it from then on
pub(crate) async fn hold_old_core_mutex() {
    let name = ipc::old_core_mutex_name();
    let mut tick = tokio::time::interval(OLD_CORE_CHECK);
    loop {
        tick.tick().await;
        if let Ok(Some(guard)) = win_sys::single_instance::SingleInstance::acquire(&name) {
            tracing::info!("the 2.0.x core has exited: {name} is held now");
            std::future::pending::<()>().await;
            drop(guard);
        }
    }
}

/// While v1 still runs (it did not exit when asked): the UI asks the user to
/// exit it. Once it has exited, v1's mutex is taken and held from then on.
pub(crate) async fn watch_v1(state: Arc<CoreState>) {
    use win_sys::single_instance::{SingleInstance, V1_MUTEX_NAME};
    let mut tick = tokio::time::interval(V1_CHECK);
    loop {
        tick.tick().await;
        if let Ok(Some(guard)) = SingleInstance::acquire(V1_MUTEX_NAME) {
            state.set_v1_running(false);
            // Held for as long as the core runs
            std::future::pending::<()>().await;
            drop(guard);
        }
        state.set_v1_running(true);
    }
}

/// Windows' audio devices: the cables there at start, then every change
/// (a cable installed by its own setup, outside BlueCaster), a burst of
/// them (one install adds several devices) taken as one
pub(crate) fn watch_audio_endpoints(state: &Arc<CoreState>) {
    watch_audio_endpoints_with_wake(state, || {});
}

pub(crate) fn watch_audio_endpoints_with_wake(state: &Arc<CoreState>, on_change: impl Fn() + Send + Sync + 'static) {
    if let Ok(mut devices) = session_host::devices::render_devices() {
        crate::state::include_hidden_vb_cable_16ch(&mut devices);
        state.watch_cables(&devices);
    }
    let (tx, rx) = mpsc::channel::<()>();
    // In this process, or in the session agent (watched again by each new one)
    let _watch = match session_host::endpoints::watch_endpoints(move || {
        on_change();
        let _ = tx.send(());
    }) {
        Ok(w) => w,
        Err(e) => {
            tracing::warn!("audio endpoints: not watched: {e}");
            return;
        }
    };
    while rx.recv().is_ok() {
        while rx.recv_timeout(AUDIO_ENDPOINTS_SETTLE).is_ok() {}
        tracing::debug!("audio endpoints changed");
        state.audio_endpoints_changed();
    }
}

/// Shows a balloon from the core (tray thread)
fn show_balloon(notifier: &TrayNotifier, b: BalloonRequest) {
    let balloon =
        Balloon { title: b.title, text: b.text, icon: BalloonIcon::Info, on_click: b.url.map(ClickAction::OpenUrl) };
    if let Err(e) = notifier.show(balloon) {
        tracing::warn!("tray balloon: {e}");
    }
}

/// The resident core's exit code when the service add-on is installed:
/// the service hosts the core, this one does not start
pub const EXIT_SERVICE_HOSTS: i32 = 6;

/// Whether the service add-on hosts the core, so that this per-user core
/// must not start the Bluetooth stack: any installed service (running or
/// not, even one that needs an update or a repair), never for a test
/// instance (which has pipes and an adapter of its own)
pub(crate) fn service_hosts_core(state: &ipc::service_state::ServiceState, test_instance: bool) -> bool {
    !test_instance && matches!(state, ipc::service_state::ServiceState::Installed { .. })
}

/// Windows does not throttle the core (win_sys::qos): as a service it
/// would otherwise get too little CPU time for its USB traffic, and audio
/// would drop out
pub(crate) fn run_at_full_speed() {
    match win_sys::qos::run_at_full_speed() {
        Ok(()) => tracing::info!("power throttling: off for this process"),
        Err(e) => tracing::warn!("power throttling: could not be turned off: {e}"),
    }
}

pub fn run(args: &[String]) -> i32 {
    let background = args.iter().any(|a| a == "--background" || a == "--minimized");
    // The service and a per-user core never share the adapter. The Run
    // value and the UI's start of this core end here; the service's agent
    // shows the tray instead.
    let test_instance = ipc::service_state::test_instance();
    if !test_instance && service_hosts_core(&ipc::service_state::service_state(), test_instance) {
        tracing::info!("the service is installed: this core does not start");
        return EXIT_SERVICE_HOSTS;
    }
    run_at_full_speed();
    let _instance = match win_sys::single_instance::SingleInstance::acquire(&ipc::core_mutex_name()) {
        Ok(Some(g)) => g,
        Ok(None) => {
            // Already running: a start from the shortcut opens the UI
            tracing::info!("the core runs already");
            if !background {
                launch_ui(None);
            }
            return 0;
        }
        Err(e) => {
            tracing::error!("single instance check failed: {e}");
            return 1;
        }
    };
    // Before the service starts, so that a 2.0.x core has released the
    // adapter
    let old_core_guard = replace_old_core();
    let holds_old_core_mutex = old_core_guard.is_some();
    // Before the service starts, so that v1 has released the adapter. A
    // development instance (BLUECASTER_INSTANCE) leaves v1 alone.
    let replaces_v1 = ipc::instance_suffix().is_empty();
    let v1_guard = if replaces_v1 { replace_v1() } else { None };
    let watches_v1 = replaces_v1 && v1_guard.is_none();
    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let (tx, rx) = mpsc::channel();
    let capture = HciCapture::new();
    crate::know_saved_names(&capture, &bluecaster_core::paths::config_dir());
    // Now that the 2.0.x core and v1 have been stopped: moves their folder
    // if the first call (main, before the log) had to leave it. This
    // process holds their mutexes itself now, which the check would take
    // for the old program; while one of them still runs the folder waits
    // for the next start.
    if holds_old_core_mutex && !watches_v1 {
        bluecaster_core::paths::old_apps_stopped();
    }
    let config_dir = bluecaster_core::paths::config_dir();
    if let Some(note) = bluecaster_core::paths::take_folder_note() {
        tracing::info!("{note}");
    }
    let startup = parse_startup_options(args);
    let ldac_cfg_path = ldac_auto::config_path();
    // Whenever running elevated (Administrator) OR in scheduled `--ldac-auto` mode,
    // ignore dangerous safety-bypass booleans from user-writable `config\ldac_config.json`;
    // allow them ONLY via explicit interactive CLI flags.
    let mut loaded_cfg =
        LdacConfig::load_for_mode(&ldac_cfg_path, startup.ldac_auto, win_sys::elevation::is_elevated());
    if startup.dry_run_tray {
        loaded_cfg.auto_switch.dry_run = true;
    }
    if startup.allow_untested {
        loaded_cfg.adapter.allow_untested = true;
    }
    if startup.allow_experimental {
        loaded_cfg.adapter.allow_experimental = true;
    }
    if startup.force_unsupported {
        loaded_cfg.adapter.force_unsupported = true;
    }
    if startup.skip_recovery_check {
        loaded_cfg.adapter.skip_recovery_check = true;
    }
    if let Some(codec) = &startup.codec {
        loaded_cfg.audio.preferred_codec = codec.clone();
        for h in &mut loaded_cfg.target_headphones {
            h.preferred_codec = codec.clone();
        }
    }
    if let Some(quality) = &startup.quality {
        loaded_cfg.audio.ldac_quality = quality.clone();
    }
    // LDAC is always fixed (no ABR oscillation); AAC defaults to iOS-grade VBR 5
    // unless explicitly overridden with `--no-abr` (CBR).
    if loaded_cfg.audio.preferred_codec.eq_ignore_ascii_case("aac") {
        loaded_cfg.audio.adaptive_bitrate = startup.abr.unwrap_or(true);
    } else {
        loaded_cfg.audio.adaptive_bitrate = false;
    }
    let startup_dry_run = startup.dry_run_tray;
    if !startup_dry_run {
        // Permanently hide inferior `CABLE Input` and keep `CABLE In 16ch` hidden
        // while idle so zero `CABLE` devices appear in Windows' playback popup
        // until headphones actively connect.
        ldac_auto::enforce_virtual_endpoint_policy_on_startup();
    }
    let ldac_cfg = Arc::new(std::sync::Mutex::new(loaded_cfg));
    if let Ok(cfg) = ldac_cfg.lock()
        && let Err(e) = cfg.sync_to_data_dir(&config_dir)
    {
        tracing::warn!("ldac_auto: could not sync ldac_config.json to data dir: {e}");
    }
    // Avoid opening WinUSB eagerly during Standby (Native BT) or racing
    // direct-connect startup; BLE HID runs automatically on the same BTstack
    // instance as soon as a stream opens WinUSB.
    let service = Arc::new(Service::new_without_hid_keep(
        ServiceOptions { config_dir, hci_tcp: None, capture, afh: None, usb: Default::default() },
        tx,
    ));
    service.set_connect_auto_pause(!startup_dry_run);
    // Keyboards and mice (experimental): this executable is the guard that
    // releases held keys if the core dies
    if let Ok(exe) = std::env::current_exe() {
        service.enable_hid_guard(exe);
        if !startup_dry_run {
            service.warm_hid_guard();
        }
    }
    let state = {
        let (p1, p2, p3) = (proxy.clone(), proxy.clone(), proxy.clone());
        CoreState::new(
            service.clone(),
            Box::new(move |v| {
                let _ = p1.send_event(UserEvent::Tray(v));
            }),
            Box::new(move || {
                let _ = p2.send_event(UserEvent::Quit);
            }),
            Box::new(move |b| {
                let _ = p3.send_event(UserEvent::Balloon(b));
            }),
        )
    };
    // When launched with `--ldac-auto` (e.g. elevated Task Scheduler auto-start),
    // skip writing a competing non-elevated HKCU\...\Run entry.
    if !startup.ldac_auto {
        state.refresh_autostart(replaces_v1);
    }
    // Settings > Shortcut keys
    state.apply_resync_hotkey();
    // Create the auto-switch command channel before `service-events` so live
    // StreamState transitions feed `HandoverTimer` (`t2_hci_ready`, `t3_a2dp_streaming`)
    // and external-disconnect tracking with <1 ms latency.
    let (auto_tx, auto_rx) = mpsc::channel::<AutoCmd>();
    let banner_signal = ResumeBannerSignal::new();
    {
        let state = state.clone();
        let auto_tx_ep = auto_tx.clone();
        std::thread::Builder::new()
            .name("audio-endpoints".into())
            .spawn(move || {
                watch_audio_endpoints_with_wake(&state, move || {
                    let _ = auto_tx_ep.send(AutoCmd::AudioEndpointsChanged);
                })
            })
            .expect("spawning the audio endpoint thread");
    }
    {
        let state = state.clone();
        let auto_tx_ev = auto_tx.clone();
        let banner_sig_ev = banner_signal.clone();
        std::thread::Builder::new()
            .name("service-events".into())
            .spawn(move || {
                while let Ok(e) = rx.recv() {
                    if let bluecaster_core::ServiceEvent::State(stream_state, ref msg) = e {
                        let _ = auto_tx_ev.send(AutoCmd::StreamStateChanged {
                            state: stream_state,
                            msg_key: msg.key.to_string(),
                            at: Instant::now(),
                        });
                    } else if let bluecaster_core::ServiceEvent::Button(ref btn) = e
                        && btn.pressed
                    {
                        // Wake external-resume watcher immediately on headphone AVRCP Play/Pause tap
                        banner_sig_ev.wake();
                    }
                    state.on_service_event(e);
                }
            })
            .expect("spawning the service event thread");
    }
    state.watch_idle_listen();
    {
        let state = state.clone();
        let quit = proxy.clone();
        std::thread::Builder::new()
            .name("ipc".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build() {
                    Ok(rt) => rt,
                    Err(e) => {
                        tracing::error!("IPC runtime: {e}");
                        return;
                    }
                };
                rt.block_on(async move {
                    tokio::spawn(sampler(state.clone()));
                    if watches_v1 {
                        tokio::spawn(watch_v1(state.clone()));
                    }
                    if !holds_old_core_mutex {
                        tokio::spawn(hold_old_core_mutex());
                    }
                    let (name, old_name) = match win_sys::pipe::current_user_sid() {
                        Ok(sid) => (ipc::pipe_name(&sid), ipc::old_pipe_name(&sid)),
                        Err(e) => {
                            tracing::error!("cannot read the user SID: {e}");
                            return;
                        }
                    };
                    if let Err(e) = crate::server::serve(state, name, old_name).await {
                        tracing::error!("IPC server: {e}");
                        let _ = quit.send_event(UserEvent::Quit);
                    }
                });
            })
            .expect("spawning the IPC thread");
    }
    {
        let p = proxy.clone();
        MenuEvent::set_event_handler(Some(move |e: MenuEvent| {
            let _ = p.send_event(UserEvent::Menu(e.id.0));
        }));
        let p = proxy.clone();
        TrayIconEvent::set_event_handler(Some(move |e: TrayIconEvent| {
            if let TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } = e {
                let _ = p.send_event(UserEvent::Click);
            }
        }));
    }
    state.check_update_if_due();
    let _ = background;

    // Boot watchdog & event-driven auto-switch background thread
    let initial_auto_enabled = ldac_cfg.lock().map(|c| c.auto_switch.enabled).unwrap_or(true);
    let skip_boot_restore = startup.connect_device.is_some();
    {
        let state = state.clone();
        let cfg_arc = ldac_cfg.clone();
        let cfg_path = ldac_cfg_path.clone();
        let proxy = proxy.clone();
        let auto_tx_shield = auto_tx.clone();
        let connect_on_start = startup.connect_device.clone();
        std::thread::Builder::new()
            .name("ldac-auto-switch".into())
            .spawn(move || {
                run_auto_switch_loop(
                    state,
                    cfg_arc,
                    cfg_path,
                    auto_rx,
                    auto_tx_shield,
                    proxy,
                    skip_boot_restore,
                    connect_on_start,
                )
            })
            .expect("spawning ldac auto-switch thread");
    }

    // Native Windows volume keys (VK_VOLUME_UP/DOWN/MUTE) and the Windows
    // taskbar speaker slider are handled natively by Windows and synchronized
    // bidirectionally to AVRCP via `VolumeSyncer` + `IAudioEndpointVolumeCallback`.
    tracing::info!("volume: unified Windows taskbar speaker slider <-> AVRCP sync enabled (native volume keys)");

    // Lightweight 1-second ABR bitrate watcher while streaming so live
    // 990 <-> 660 kbps transitions show immediately in tooltip & flyout.
    {
        let state = state.clone();
        let svc = service.clone();
        std::thread::Builder::new()
            .name("tray-bitrate-watch".into())
            .spawn(move || {
                let mut last_kbps: Option<u32> = None;
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                    let streaming = state.with_snapshot(|s| s.stream.state == ipc::StreamState::Streaming);
                    if !streaming {
                        last_kbps = None;
                        continue;
                    }
                    let cur = svc.stats().live_codec().map(|c| c.bitrate_kbps).filter(|&b| b > 0);
                    if cur != last_kbps {
                        last_kbps = cur;
                        state.refresh_tray();
                    }
                }
            })
            .expect("spawning tray bitrate watcher");
    }

    // Zero-CPU-when-idle external playback resume watcher: wakes ONLY while the
    // "Playback paused for device switch" banner is visible and immediately
    // dismisses it when media resumes via Chrome, media key, headphone tap, or
    // non-SMTC exclusive-mode player.
    {
        let sig = banner_signal.clone();
        let stats = service.stats();
        let p = proxy.clone();
        std::thread::Builder::new()
            .name("external-resume-watch".into())
            .spawn(move || run_external_resume_watcher(sig, stats, p, startup_dry_run))
            .expect("spawning external resume watcher");
    }

    // Graceful shutdown hook (WM_ENDSESSION + Ctrl+C / console close):
    // synchronously restores native BTHUSB if the controller is on WinUSB
    // before Windows terminates the process or logs off.
    let shutdown_invoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _shutdown_watcher = {
        let auto_tx_sd = auto_tx.clone();
        let invoked = shutdown_invoked.clone();
        let proxy_sd = proxy.clone();
        match win_sys::power::SessionShutdownNotifier::new(move |reason| {
            if invoked.swap(true, Ordering::SeqCst) {
                return;
            }
            tracing::info!("shutdown hook ({reason:?}): requesting synchronous native Bluetooth restore");
            let (ack_tx, ack_rx) = mpsc::channel();
            if auto_tx_sd.send(AutoCmd::ShutdownAndRestore(Some(ack_tx))).is_ok() {
                let _ = ack_rx.recv_timeout(Duration::from_secs(12));
            }
            let _ = proxy_sd.send_event(UserEvent::Quit);
        }) {
            Ok(w) => Some(w),
            Err(e) => {
                tracing::warn!("shutdown hook unavailable: {e}");
                None
            }
        }
    };

    // Native Win32 interactive taskbar flyout popup (toggled on Left-Click)
    let flyout = {
        let p = proxy.clone();
        let init_cfg = ldac_cfg.lock().map(|c| c.clone()).unwrap_or_default();
        let init_view = TrayView { language: "en".into(), ..TrayView::default() };
        let init_model = build_flyout_model(&init_view, &init_cfg, initial_auto_enabled, false, None, false, None);
        match TrayFlyout::new(init_model, move |action| {
            let _ = p.send_event(UserEvent::Flyout(action));
        }) {
            Ok(f) => {
                tracing::info!("tray flyout: native Win32 popup ready");
                Some(f)
            }
            Err(e) => {
                tracing::warn!("tray flyout: unavailable: {e}");
                None
            }
        }
    };

    let mut tray: Option<TrayIcon> = None;
    // Balloons from the tray icon; on this thread (not Send)
    let mut notifier: Option<TrayNotifier> = None;
    let mut view: Option<TrayView> = None;
    let mut auto_enabled = initial_auto_enabled;
    let mut switching = false;
    let mut status_note: Option<String> = None;
    let mut auto_paused_banner = false;
    let mut disconnecting_profile: Option<String> = None;
    let mut image = crate::tray_image::TrayImage::new();
    let cfg_path_ui = ldac_cfg_path.clone();
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let sync_ui = |tray: &Option<TrayIcon>,
                       image: &mut crate::tray_image::TrayImage,
                       flyout: &Option<TrayFlyout>,
                       v: &TrayView,
                       auto_enabled: bool,
                       switching: bool,
                       status_note: Option<&str>,
                       auto_paused_banner: bool,
                       disconnecting_profile: Option<&str>| {
            let cfg_snap = ldac_cfg.lock().map(|c| c.clone()).unwrap_or_default();
            let tip = format_rich_tooltip(v, &cfg_snap, auto_enabled, switching, status_note);
            if let Some(t) = tray {
                t.set_menu(Some(Box::new(build_menu(v, &cfg_snap, auto_enabled, switching, status_note))));
                let _ = t.set_tooltip(Some(&tip));
                let badge = TrayBadge::from_stream(
                    v.streaming,
                    v.codec_badge.as_deref(),
                    v.bitrate_kbps,
                    &cfg_snap.audio.ldac_quality,
                    switching || is_connecting_state(v, status_note),
                );
                image.show_badge(t, badge);
            }
            if let Some(f) = flyout {
                f.update(build_flyout_model(
                    v,
                    &cfg_snap,
                    auto_enabled,
                    switching,
                    status_note,
                    auto_paused_banner,
                    disconnecting_profile,
                ));
            }
            banner_signal.set_active(v.streaming && auto_paused_banner);
        };
        let apply_codec_preset = |preset: FlyoutCodec,
                                  view: &Option<TrayView>,
                                  tray: &Option<TrayIcon>,
                                  image: &mut crate::tray_image::TrayImage,
                                  flyout: &Option<TrayFlyout>,
                                  auto_enabled: bool,
                                  switching: bool,
                                  status_note: Option<&str>,
                                  auto_paused_banner: bool,
                                  disconnecting_profile: Option<&str>| {
            let active_name = view
                .as_ref()
                .filter(|v| v.streaming)
                .and_then(|v| v.active_profile.as_deref());
            let updated = if let Ok(mut guard) = ldac_cfg.lock() {
                apply_preset_for_device(&mut guard, preset, active_name);
                let _ = guard.save(&cfg_path_ui);
                let _ = guard.sync_to_data_dir(&state.config_dir());
                Some(guard.clone())
            } else {
                None
            };
            if let Some(cfg_next) = updated {
                // Keep live Service settings synchronized (`auto_codec = false`,
                // `volume_sync = true`, `mute_output = true`) before restarting.
                let fresh_settings = bluecaster_core::settings::Settings::load(&state.config_dir());
                state.service.set_settings(fresh_settings);
                state.refresh_profiles_from_disk();
                if let Some(v) = view.as_ref().filter(|v| v.streaming)
                    && let Some(active) = &v.active_profile
                {
                    // Immediately update dynamic tray badge (LDAC <-> AAC <-> SBC) and LED color
                    // (Green / Blue / Amber) so visual feedback is instantaneous on click.
                    let mut preview = v.clone();
                    match preset {
                        FlyoutCodec::Ldac990 => {
                            preview.codec_badge = Some("LDAC".into());
                            preview.bitrate_kbps = 990;
                            preview.bits = 24;
                            preview.abr = false;
                        }
                        FlyoutCodec::Aac => {
                            preview.codec_badge = Some("AAC".into());
                            preview.bitrate_kbps = 256;
                            preview.bits = 16;
                            preview.abr = true;
                        }
                        FlyoutCodec::SbcXq => {
                            preview.codec_badge = Some("SBC XQ".into());
                            preview.bitrate_kbps = 492;
                            preview.bits = 16;
                            preview.abr = true;
                        }
                    }
                    sync_ui(
                        tray,
                        image,
                        flyout,
                        &preview,
                        auto_enabled,
                        switching,
                        status_note,
                        auto_paused_banner,
                        disconnecting_profile,
                    );

                    tracing::info!("tray: switching active stream {active} to codec preset {preset:?}");
                    let _ = auto_tx.send(AutoCmd::LocalSwitchStarted);
                    if let Err(e) = state.start_profile(active) {
                        tracing::warn!("tray: codec switch failed for {active}: {}", e.code);
                    }
                } else if let Some(v) = view.as_ref() {
                    let _ = cfg_next;
                    sync_ui(
                        tray,
                        image,
                        flyout,
                        v,
                        auto_enabled,
                        switching,
                        status_note,
                        auto_paused_banner,
                        disconnecting_profile,
                    );
                }
            }
        };
        let connect_profile_by_name = |name: &str, view: &Option<TrayView>| {
            let (target, already_on_winusb) = ldac_cfg
                .lock()
                .ok()
                .map(|c| {
                    let t = c.target_headphones.iter().find(|h| h.enabled && h.name == name).cloned();
                    let on_winusb = matches!(ldac_auto::check_adapter_live(&c), WatchdogStatus::StrandedOnWinUsb);
                    (t, on_winusb)
                })
                .unwrap_or((None, false));
            if let Some(ref target) = target
                && !view.as_ref().is_some_and(|v| v.streaming)
                && !already_on_winusb
            {
                let _ = auto_tx.send(AutoCmd::ManualConnect(target.clone()));
            } else {
                if let Ok(guard) = ldac_cfg.lock() {
                    let _ = guard.sync_to_data_dir(&state.config_dir());
                }
                state.refresh_profiles_from_disk();
                if let Some(t) = target {
                    let _ = auto_tx.send(AutoCmd::AdoptWinUsbSession(t));
                } else {
                    let _ = auto_tx.send(AutoCmd::LocalSwitchStarted);
                }
                if let Err(e) = state.start_profile(name) {
                    tracing::warn!("tray: cannot start {name}: {}", e.code);
                }
            }
        };
        match event {
            TaoEvent::NewEvents(StartCause::Init) => {
                let v = view.clone().unwrap_or(TrayView {
                    tooltip: "BlueCaster Hi-Fi: Standby".into(),
                    language: "en".into(),
                    ..TrayView::default()
                });
                let cfg_snap = ldac_cfg.lock().map(|c| c.clone()).unwrap_or_default();
                let tip = format_rich_tooltip(&v, &cfg_snap, auto_enabled, switching, status_note.as_deref());
                let size = image.size();
                let icon = crate::tray_image::app_icon(size);
                tracing::info!("tray icon: {size} px");
                let mut b = TrayIconBuilder::new()
                    .with_menu(Box::new(build_menu(&v, &cfg_snap, auto_enabled, switching, status_note.as_deref())))
                    .with_menu_on_left_click(false)
                    .with_tooltip(&tip);
                if let Some(i) = icon {
                    b = b.with_icon(i);
                }
                match b.build() {
                    Ok(t) => {
                        notifier = Some(TrayNotifier::new(t.window_handle() as isize));
                        let badge = TrayBadge::from_stream(
                            v.streaming,
                            v.codec_badge.as_deref(),
                            v.bitrate_kbps,
                            &cfg_snap.audio.ldac_quality,
                            switching,
                        );
                        image.show_badge(&t, badge);
                        tray = Some(t);
                    }
                    Err(e) => tracing::error!("tray icon: {e}"),
                }
                if let Some(f) = &flyout {
                    f.update(build_flyout_model(
                        &v,
                        &cfg_snap,
                        auto_enabled,
                        switching,
                        status_note.as_deref(),
                        auto_paused_banner,
                        disconnecting_profile.as_deref(),
                    ));
                }
                // Windows 11 Quick Settings hook is gated off on Windows 10 (build < 22000)
                if win_sys::process::windows_build() >= 22000 {
                    let p = proxy.clone();
                    win_sys::quick_settings::watch_opened(move || {
                        let _ = p.send_event(UserEvent::QuickSettingsOpened);
                    });
                }
            }
            TaoEvent::UserEvent(UserEvent::Tray(v)) => {
                if !v.streaming && !switching && !is_connecting_state(&v, status_note.as_deref()) {
                    auto_paused_banner = false;
                    banner_signal.set_active(false);
                    disconnecting_profile = None;
                } else if v.streaming && auto_paused_banner {
                    // Ensure external-resume watcher is armed even if `AutoPausedBanner(true)`
                    // arrived on the UI thread 1 ms before `Tray(streaming=true)`.
                    banner_signal.set_active(true);
                }
                sync_ui(
                    &tray,
                    &mut image,
                    &flyout,
                    &v,
                    auto_enabled,
                    switching,
                    status_note.as_deref(),
                    auto_paused_banner,
                    disconnecting_profile.as_deref(),
                );
                view = Some(v);
            }
            TaoEvent::UserEvent(UserEvent::AutoSwitchState { enabled, switching: sw, status_note: note }) => {
                auto_enabled = enabled;
                switching = sw;
                status_note = note;
                if sw {
                    auto_paused_banner = false;
                } else if !view.as_ref().is_some_and(|v| v.streaming) {
                    disconnecting_profile = None;
                }
                if let Some(v) = &view {
                    sync_ui(
                        &tray,
                        &mut image,
                        &flyout,
                        v,
                        auto_enabled,
                        switching,
                        status_note.as_deref(),
                        auto_paused_banner,
                        disconnecting_profile.as_deref(),
                    );
                }
            }
            TaoEvent::UserEvent(UserEvent::AutoPausedBanner(shown)) => {
                auto_paused_banner = shown;
                banner_signal.set_active(shown && view.as_ref().is_some_and(|v| v.streaming));
                if let Some(v) = &view {
                    sync_ui(
                        &tray,
                        &mut image,
                        &flyout,
                        v,
                        auto_enabled,
                        switching,
                        status_note.as_deref(),
                        auto_paused_banner,
                        disconnecting_profile.as_deref(),
                    );
                }
            }
            TaoEvent::UserEvent(UserEvent::Click) => {
                if let Some(f) = &flyout {
                    f.toggle();
                }
            }
            TaoEvent::UserEvent(UserEvent::Flyout(action)) => match action {
                FlyoutAction::ResumePlayback => {
                    auto_paused_banner = false;
                    if let Some(v) = &view {
                        sync_ui(
                            &tray,
                            &mut image,
                            &flyout,
                            v,
                            auto_enabled,
                            switching,
                            status_note.as_deref(),
                            false,
                            disconnecting_profile.as_deref(),
                        );
                    }
                    if !startup_dry_run {
                        std::thread::Builder::new()
                            .name("smtc-resume".into())
                            .spawn(|| {
                                let _ = win_sys::media_keys::resume_playback();
                            })
                            .ok();
                    }
                }
                FlyoutAction::SelectCodec(preset) => {
                    auto_paused_banner = false;
                    apply_codec_preset(
                        preset,
                        &view,
                        &tray,
                        &mut image,
                        &flyout,
                        auto_enabled,
                        switching,
                        status_note.as_deref(),
                        false,
                        disconnecting_profile.as_deref(),
                    );
                }
                FlyoutAction::SelectDevice(name) => {
                    auto_paused_banner = false;
                    disconnecting_profile = None;
                    connect_profile_by_name(&name, &view);
                }
                FlyoutAction::DisconnectDevice(name) => {
                    auto_paused_banner = false;
                    disconnecting_profile = Some(name);
                    if let Some(v) = &view {
                        sync_ui(
                            &tray,
                            &mut image,
                            &flyout,
                            v,
                            auto_enabled,
                            true,
                            Some("Restoring native Windows BT..."),
                            false,
                            disconnecting_profile.as_deref(),
                        );
                    }
                    if !startup_dry_run {
                        let _ = win_sys::media_keys::pause_if_playing();
                    }
                    state.stop();
                    let _ = auto_tx.send(AutoCmd::ManualRestore);
                }
                FlyoutAction::ToggleAutoSwitch => {
                    let _ = auto_tx.send(AutoCmd::ToggleAuto);
                }
                FlyoutAction::VerifyAdapter => {
                    let _ = auto_tx.send(AutoCmd::VerifyOrRestoreAdapter);
                }
                FlyoutAction::RestoreNativeBt => {
                    auto_paused_banner = false;
                    disconnecting_profile = view.as_ref().and_then(|v| v.active_profile.clone());
                    if let Some(v) = &view {
                        sync_ui(
                            &tray,
                            &mut image,
                            &flyout,
                            v,
                            auto_enabled,
                            switching,
                            status_note.as_deref(),
                            false,
                            disconnecting_profile.as_deref(),
                        );
                    }
                    if !startup_dry_run {
                        let _ = win_sys::media_keys::pause_if_playing();
                    }
                    state.stop();
                    let _ = auto_tx.send(AutoCmd::ManualRestore);
                }
            },
            TaoEvent::UserEvent(UserEvent::QuickSettingsOpened) => {}
            TaoEvent::UserEvent(UserEvent::Balloon(b)) => match &notifier {
                Some(n) => show_balloon(n, b),
                None => tracing::info!("no tray icon for the balloon \"{}\"", b.title),
            },
            TaoEvent::UserEvent(UserEvent::Menu(id)) => match id.as_str() {
                "open_flyout" => {
                    if let Some(f) = &flyout {
                        f.toggle();
                    }
                }
                "codec:ldac_990" => {
                    auto_paused_banner = false;
                    apply_codec_preset(
                        FlyoutCodec::Ldac990,
                        &view,
                        &tray,
                        &mut image,
                        &flyout,
                        auto_enabled,
                        switching,
                        status_note.as_deref(),
                        false,
                        disconnecting_profile.as_deref(),
                    );
                }
                "codec:sbc_xq" => {
                    auto_paused_banner = false;
                    apply_codec_preset(
                        FlyoutCodec::SbcXq,
                        &view,
                        &tray,
                        &mut image,
                        &flyout,
                        auto_enabled,
                        switching,
                        status_note.as_deref(),
                        false,
                        disconnecting_profile.as_deref(),
                    );
                }
                "codec:aac" => {
                    auto_paused_banner = false;
                    apply_codec_preset(
                        FlyoutCodec::Aac,
                        &view,
                        &tray,
                        &mut image,
                        &flyout,
                        auto_enabled,
                        switching,
                        status_note.as_deref(),
                        false,
                        disconnecting_profile.as_deref(),
                    );
                }
                "auto_switch" => {
                    let _ = auto_tx.send(AutoCmd::ToggleAuto);
                }
                "disconnect" => {
                    auto_paused_banner = false;
                    disconnecting_profile = view.as_ref().and_then(|v| v.active_profile.clone());
                    if let Some(v) = &view {
                        sync_ui(
                            &tray,
                            &mut image,
                            &flyout,
                            v,
                            auto_enabled,
                            true,
                            Some("Restoring native Windows BT..."),
                            false,
                            disconnecting_profile.as_deref(),
                        );
                    }
                    if !startup_dry_run {
                        let _ = win_sys::media_keys::pause_if_playing();
                    }
                    state.stop();
                    let _ = auto_tx.send(AutoCmd::ManualRestore);
                }
                "install_virtual_audio" => {
                    let state_c = state.clone();
                    let cfg_c = ldac_cfg.clone();
                    std::thread::Builder::new()
                        .name("install-vbcable".into())
                        .spawn(move || {
                            let prev_default = audio_capture::default_render_device();
                            match crate::vb_cable::install() {
                                Ok(true) => {
                                    // Permanently hide inferior CABLE Input, configure CABLE In 16ch
                                    // to 2ch 24-bit 48000 Hz stereo, restore user's Speakers, and hide
                                    // CABLE In 16ch until headphones actively connect.
                                    let _ = audio_capture::ensure_inferior_cable_input_hidden();
                                    if let Some(c16) = audio_capture::find_vb_cable_16ch_endpoint() {
                                        let _ = audio_capture::set_endpoint_visibility(&c16.id, true);
                                        let _ = audio_capture::set_device_stereo_24bit_48khz(&c16.id);
                                        let _ = audio_capture::configure_endpoint_hifi_policy(&c16.id, true);
                                        if let Some(cap_id) = audio_capture::paired_capture_device(&c16.id) {
                                            let _ = audio_capture::set_device_stereo_24bit_48khz(&cap_id);
                                            let _ = audio_capture::configure_endpoint_hifi_policy(&cap_id, false);
                                        }
                                    }
                                    audio_capture::deactivate_vb_cable_16ch_for_idle(prev_default.as_deref());
                                    if let Ok(guard) = cfg_c.lock() {
                                        let _ = guard.sync_to_data_dir(&state_c.config_dir());
                                    }
                                    state_c.refresh_profiles_from_disk();
                                    state_c.refresh_tray();
                                    tracing::info!("tray: independent CABLE In 16ch playback endpoint configured (hidden while idle)");
                                }
                                Ok(false) => {
                                    tracing::warn!("tray: VB-CABLE installed; Windows needs a sign-out/restart to enumerate it");
                                }
                                Err(e) => {
                                    tracing::warn!("tray: VB-CABLE install cancelled or failed: {}", e.code);
                                }
                            }
                        })
                        .ok();
                }
                "exit" => {
                    if let Some(f) = &flyout {
                        f.hide();
                    }
                    if !shutdown_invoked.swap(true, Ordering::SeqCst) {
                        let (ack_tx, ack_rx) = mpsc::channel();
                        if auto_tx.send(AutoCmd::ShutdownAndRestore(Some(ack_tx))).is_ok() {
                            let _ = ack_rx.recv_timeout(Duration::from_secs(12));
                        }
                    }
                    state.quit();
                }
                other => {
                    if let Some(mode) = view.as_ref().and_then(|v| noise_mode_of(v, other)) {
                        if !state.service.set_noise_control(mode) {
                            tracing::info!("tray: the earbuds take no {mode:?} now");
                        }
                    } else if let Some(i) = other.strip_prefix("profile:").and_then(|i| i.parse::<usize>().ok()) {
                        let name = view.as_ref().and_then(|v| v.profiles.get(i).cloned());
                        if let Some(name) = name {
                            let is_active = view
                                .as_ref()
                                .is_some_and(|v| v.streaming && v.active_profile.as_deref() == Some(name.as_str()));
                            if is_active {
                                auto_paused_banner = false;
                                disconnecting_profile = Some(name);
                                if let Some(v) = &view {
                                    sync_ui(
                                        &tray,
                                        &mut image,
                                        &flyout,
                                        v,
                                        auto_enabled,
                                        true,
                                        Some("Restoring native Windows BT..."),
                                        false,
                                        disconnecting_profile.as_deref(),
                                    );
                                }
                                if !startup_dry_run {
                                    let _ = win_sys::media_keys::pause_if_playing();
                                }
                                state.stop();
                                let _ = auto_tx.send(AutoCmd::ManualRestore);
                            } else {
                                disconnecting_profile = None;
                                connect_profile_by_name(&name, &view);
                            }
                        }
                    }
                }
            },
            TaoEvent::UserEvent(UserEvent::Quit) => {
                tracing::info!("exiting");
                banner_signal.shutdown();
                if let Some(f) = &flyout {
                    f.hide();
                }
                if !shutdown_invoked.swap(true, Ordering::SeqCst) {
                    let (ack_tx, ack_rx) = mpsc::channel();
                    if auto_tx.send(AutoCmd::ShutdownAndRestore(Some(ack_tx))).is_ok() {
                        let _ = ack_rx.recv_timeout(Duration::from_secs(12));
                    }
                }
                notifier = None;
                tray = None;
                // Streaming stops and the adapter is released before exit
                service.shutdown();
                if !startup_dry_run {
                    ldac_auto::hide_virtual_endpoints_for_idle();
                    ldac_auto::unquarantine_all_native_bt_profiles(&state.config_dir());
                }
                *control_flow = ControlFlow::Exit;
            }
            _ => {}
        }
    })
}

enum AutoCmd {
    ToggleAuto,
    ManualConnect(ldac_auto::TargetHeadphone),
    AdoptWinUsbSession(ldac_auto::TargetHeadphone),
    LocalSwitchStarted,
    ManualRestore,
    VerifyOrRestoreAdapter,
    /// Real-time `ServiceEvent::State` forwarding for millisecond `t2_hci_ready` / `t3_a2dp_streaming` tracking
    StreamStateChanged {
        state: bluecaster_core::StreamState,
        msg_key: String,
        at: Instant,
    },
    /// Immediate `IMMNotificationClient` wakeup when Windows audio endpoints change
    /// (zero Bluetooth radio handles; eliminates poll lag on active-PC handover).
    AudioEndpointsChanged,
    /// Immediate `< 1 ms` notification from [`StandbyBurstShield`] when a target
    /// native BT endpoint (`Stereo` or `Hands-Free`) activated or was selected as
    /// Windows' default playback device while armed (`bounced == true` means the
    /// shield already bounced Windows default back to wired earphones/Speakers to
    /// guarantee zero loud audio blast).
    NativeBtShielded {
        mac: String,
        bounced: bool,
    },
    /// Early kernel `BTHPORT.SYS` `HciAcl` / `L2capAvdtp` arrival while in Standby:
    /// used STRICTLY to pause active PC media 500–1,200 ms BEFORE Windows `BthA2dp`
    /// creates `<Device> Stereo` (zero pre-takeover audio blast, zero driver yank).
    EarlyTargetArriving {
        mac: String,
        source: win_sys::bt_watch::BtConnectSource,
    },
    /// Windows is entering Sleep / Hibernate (`PBT_APMSUSPEND`): restore native
    /// `BTHUSB` cleanly if WinUSB is currently held.
    SystemSuspend,
    /// Windows woke from Sleep / Hibernate (`PBT_APMRESUME*`): re-verify driver
    /// & journal state and resume Standby monitoring.
    SystemResume,
    /// Graceful process exit (`Exit` menu, `WM_ENDSESSION`, or `Ctrl+C`):
    /// restore native `BTHUSB` synchronously if held, then signal `ack`.
    ShutdownAndRestore(Option<mpsc::Sender<()>>),
}

/// Safely shields a newly connected native Windows BT A2DP endpoint from
/// blasting loud unpaused audio while pausing playing media cleanly (`~350 ms`)
/// and letting both WASAPI buffers drain and the Bluetooth link handshake
/// settle (`min_settle`) BEFORE `BTHUSB -> WinUSB` takeover.
///
/// Uses software-only `ISimpleAudioVolume` session muting (`BtEndpointMuteGuard`)
/// — NEVER hardware `IAudioEndpointVolume::SetMute`, which would send
/// `AVRCP SetAbsoluteVolume(0)` and wipe speaker volume down to `0%`.
/// Returns `(paused_active, mute_guard)` — the caller keeps `mute_guard`
/// alive across `driver::assign` and drops it cleanly afterward.
fn pre_takeover_shield_and_pause(
    target_mac: &str,
    target_name: &str,
    source: &str,
    min_settle: Duration,
    already_early_paused: bool,
) -> (bool, win_sys::audio_policy::BtEndpointMuteGuard) {
    const PRE_TAKEOVER_PAUSE_WAIT: Duration = Duration::from_millis(350);
    let started = Instant::now();
    let mute_guard = win_sys::audio_policy::BtEndpointMuteGuard::mute_target(target_mac);
    let res = win_sys::media_keys::pause_if_playing_and_wait(PRE_TAKEOVER_PAUSE_WAIT);
    if let Some(remaining) = min_settle.checked_sub(started.elapsed()) {
        std::thread::sleep(remaining);
    }
    tracing::info!(
        "ldac_auto: pre-takeover shield+pause for {target_name} ({source}) -> {res:?} (early_paused={already_early_paused}, settled {} ms)",
        started.elapsed().as_millis()
    );
    (already_early_paused || res.paused_active(), mute_guard)
}

#[allow(clippy::too_many_arguments)]
fn run_auto_switch_loop(
    state: Arc<CoreState>,
    cfg_arc: Arc<std::sync::Mutex<LdacConfig>>,
    cfg_path: std::path::PathBuf,
    rx: mpsc::Receiver<AutoCmd>,
    auto_tx_shield: mpsc::Sender<AutoCmd>,
    proxy: tao::event_loop::EventLoopProxy<UserEvent>,
    skip_boot_restore: bool,
    connect_on_start: Option<String>,
) {
    let mut cfg = cfg_arc.lock().map(|c| c.clone()).unwrap_or_default();
    let mut sm = AutoSwitchMachine::new(&cfg.auto_switch);
    let mut handover: Option<HandoverTimer> = None;
    let mut standby_detector = StandbyAudioDetector::default();
    let mut last_non_bt_default_id: Option<String> = win_sys::audio_policy::current_non_bt_default_render_endpoint_id();
    let mut prestage_thread: Option<std::thread::JoinHandle<()>> = None;
    let auto_tx_bt = auto_tx_shield.clone();
    let auto_tx_pwr = auto_tx_shield.clone();
    let adapter_id = cfg.effective_instance_id().unwrap_or_default();
    let adapter_label = cfg.adapter_display_label();
    let native_status_label = cfg.native_bt_status_label();

    // Sleep / Hibernate power-state listener: automatically restores native
    // BTHUSB before sleep so waking up never strands the controller on WinUSB.
    let _power_notifier = if !cfg.auto_switch.dry_run {
        match win_sys::power::PowerNotifier::new(move |ev| match ev {
            win_sys::power::PowerEvent::Suspend => {
                let _ = auto_tx_pwr.send(AutoCmd::SystemSuspend);
            }
            win_sys::power::PowerEvent::Resume => {
                let _ = auto_tx_pwr.send(AutoCmd::SystemResume);
            }
        }) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!("power: sleep/resume watcher unavailable: {e}");
                None
            }
        }
    } else {
        None
    };
    // Layer 2 `< 1 ms` pre-takeover native BT routing + software-session shield:
    // armed ONLY while the PC is outputting sustained non-system audio in Standby
    // (or right after Layer 1 early-arrival pause) — bounces Windows' default
    // output straight back to the prior wired/speaker device without EVER calling
    // hardware `IAudioEndpointVolume::SetMute` (zero AVRCP 0% volume wipe).
    let burst_shield = if !cfg.auto_switch.dry_run {
        win_sys::audio_policy::StandbyBurstShield::start(move |mac, bounced| {
            let _ = auto_tx_shield.send(AutoCmd::NativeBtShielded { mac, bounced });
        })
    } else {
        None
    };
    let sync_burst_shield = |sm: &AutoSwitchMachine,
                             cfg: &LdacConfig,
                             det: &StandbyAudioDetector,
                             fallback_id: &Option<String>,
                             now: Instant| {
        if let Some(shield) = &burst_shield {
            let armed = sm.active_target().is_none()
                && sm.auto_enabled
                && !cfg.auto_switch.dry_run
                && !sm.in_post_restore_settle(now)
                && (det.is_pc_audio_sustained() || det.has_any_early_pause(now));
            if armed {
                let targets: Vec<(String, String)> = cfg
                    .target_headphones
                    .iter()
                    .filter(|h| h.enabled && !sm.is_mac_in_cooldown(&h.address, now))
                    .map(|h| (h.address.clone(), h.name.clone()))
                    .collect();
                shield.set_armed(!targets.is_empty(), targets, fallback_id.clone());
            } else {
                shield.set_armed(false, Vec::new(), None);
            }
        }
    };
    // Idempotent SMTC auto-pause gating: armed on genuine headphone connect /
    // device switch, suppressed during intentional in-session codec switches.
    // `pre_switch_paused_active` preserves whether our instant pre-takeover
    // pause (at `t0_detected`, BEFORE `BTHUSB -> WinUSB` swap) actually paused
    // playing media so the paused banner reliably appears once Streaming starts.
    let mut connect_pause_armed = false;
    let mut pre_switch_paused_active = false;
    let mut local_codec_switch_pending = false;
    // Crash-recovery: clear any BTHENUM audio profile quarantine left from an abrupt exit.
    if !cfg.auto_switch.dry_run {
        ldac_auto::unquarantine_all_native_bt_profiles(&state.config_dir());
    }

    let send_ui = |sm: &AutoSwitchMachine, note: Option<String>| {
        let _ = proxy.send_event(UserEvent::AutoSwitchState {
            enabled: sm.auto_enabled,
            switching: sm.is_switching(),
            status_note: note,
        });
    };
    let send_auto_paused_banner = |shown: bool| {
        let _ = proxy.send_event(UserEvent::AutoPausedBanner(shown));
    };
    let send_balloon = |title: &str, text: String| {
        let _ = proxy.send_event(UserEvent::Balloon(BalloonRequest { title: title.into(), text, url: None }));
    };
    let proxy_key_sync = proxy.clone();
    crate::driver::set_key_sync_pre_uac_hook(move |msg| {
        let _ = proxy_key_sync.send_event(UserEvent::Balloon(BalloonRequest {
            title: "BlueCaster Hi-Fi — Syncing Pairing Keys".into(),
            text: msg.to_string(),
            url: None,
        }));
    });

    // Boot watchdog: inspect WAL driver journal + live adapter state; recover if dirty/stranded on WinUSB
    match ldac_auto::check_boot_watchdog(&cfg, &state.config_dir()) {
        WatchdogStatus::HealthyNative { label, pinned } => {
            tracing::info!("boot watchdog: Bluetooth adapter healthy ({label}, pinned={pinned})");
            send_ui(&sm, Some(native_status_label.clone()));
        }
        WatchdogStatus::DirtyJournal { state: jstate, instance_id } => {
            if skip_boot_restore {
                tracing::info!("boot watchdog: journal state={jstate} for requested direct connect session");
                send_ui(&sm, Some(format!("{adapter_label} WinUSB Ready")));
            } else {
                tracing::warn!("boot watchdog: dirty WAL driver journal found (state={jstate}, adapter={instance_id})");
                if cfg.adapter.restore_on_boot_if_stranded && !cfg.auto_switch.dry_run {
                    send_ui(&sm, Some("Recovering dirty driver journal...".into()));
                    match crate::driver::restore_dirty(&state) {
                        Ok(_) => {
                            tracing::info!("boot watchdog: recovered dirty driver journal cleanly");
                            send_balloon(
                                "BlueCaster Hi-Fi Watchdog",
                                format!("Recovered native Windows Bluetooth ({adapter_label}) after unexpected exit"),
                            );
                            send_ui(&sm, Some(native_status_label.clone()));
                        }
                        Err(e) => {
                            tracing::error!("boot watchdog: dirty journal recovery failed ({})", e.code);
                            send_balloon(
                                "BlueCaster Hi-Fi Watchdog",
                                "Driver journal recovery failed — click Restore Native BT or run the emergency restore script"
                                    .into(),
                            );
                        }
                    }
                } else {
                    send_ui(&sm, Some("Dirty driver journal (dry-run)".into()));
                }
            }
        }
        WatchdogStatus::CorruptJournal(msg) => {
            tracing::error!("boot watchdog: corrupted/unreadable driver journal: {msg}");
            send_balloon(
                "BlueCaster Watchdog — Manual Recovery Required",
                "Driver journal is corrupted or unreadable (refusing to overwrite). Run scripts\\Restore-BluetoothAdapter.ps1 as Administrator."
                    .into(),
            );
            send_ui(&sm, Some("Driver journal corrupted — run Restore-BluetoothAdapter.ps1".into()));
        }
        WatchdogStatus::StrandedOnWinUsb => {
            if skip_boot_restore {
                tracing::info!("boot watchdog: adapter is on WinUSB for requested direct connect session");
                send_ui(&sm, Some(format!("{adapter_label} WinUSB Ready")));
            } else {
                tracing::warn!("boot watchdog: adapter found stranded on WinUSB at startup");
                if cfg.adapter.restore_on_boot_if_stranded && !cfg.auto_switch.dry_run && !adapter_id.is_empty() {
                    send_ui(&sm, Some(format!("Restoring stranded {adapter_label}...")));
                    match crate::driver::restore(&state, &adapter_id, &[]) {
                        Ok(_) => {
                            tracing::info!("boot watchdog: restored native Bluetooth ({adapter_label})");
                            if let Some(note) = take_key_sync_ui_note(&send_balloon, true) {
                                send_ui(&sm, Some(note));
                            } else {
                                send_balloon(
                                    "BlueCaster Hi-Fi Watchdog",
                                    format!("Restored {adapter_label} to native Windows Bluetooth"),
                                );
                                send_ui(&sm, Some(native_status_label.clone()));
                            }
                        }
                        Err(e) => {
                            tracing::error!("boot watchdog: adapter restore failed ({})", e.code);
                            if take_key_sync_ui_note(&send_balloon, false).is_none() {
                                send_balloon(
                                    "BlueCaster Hi-Fi Watchdog",
                                    "Bluetooth adapter stranded on WinUSB — click Restore Native BT".into(),
                                );
                            }
                        }
                    }
                } else {
                    send_ui(&sm, Some("Adapter on WinUSB (dry-run)".into()));
                }
            }
        }
        WatchdogStatus::UnexpectedDriver { inf_name, version, .. } => {
            tracing::warn!("boot watchdog: adapter on unexpected driver {inf_name} {version}");
            send_ui(&sm, Some(format!("Adapter ({inf_name} {version})")));
        }
        WatchdogStatus::AdapterMissing(msg) => {
            tracing::warn!("boot watchdog: Bluetooth adapter not present ({msg})");
            send_ui(&sm, Some("Bluetooth adapter not detected".into()));
        }
    }

    // Explicit-intent Standby policy (zero background phone-connection hijacking):
    // - Never trigger WinUSB takeover from passive/background BT probes when the
    //   PC is silent/paused (`pc_audio_sustained == false`).
    // - Layer 1 (`NativeBtWatcher`): when the PC IS outputting sustained audio
    //   and a target device begins Classic ACL / AVDTP setup with `BTHPORT.SYS`,
    //   immediately pause playing media 500–1,200 ms BEFORE Windows creates
    //   `<Device> Stereo` (zero audio blast, zero mid-handshake driver yank, and
    //   synchronous `pause_and_release_radio()` before every `driver::assign`).
    let bt_watcher = if !cfg.auto_switch.dry_run && !adapter_id.is_empty() {
        let w = win_sys::bt_watch::NativeBtWatcher::start(adapter_id.clone(), move |ev| {
            if matches!(
                ev.source,
                win_sys::bt_watch::BtConnectSource::HciAcl | win_sys::bt_watch::BtConnectSource::L2capAvdtp
            ) {
                let _ = auto_tx_bt.send(AutoCmd::EarlyTargetArriving { mac: ev.address_string(), source: ev.source });
            }
        });
        if let Some(ref watcher) = w
            && (skip_boot_restore || connect_on_start.is_some())
        {
            watcher.pause_and_release_radio();
        }
        w
    } else {
        None
    };
    if !cfg.auto_switch.dry_run {
        tracing::info!(
            "ldac_auto: Standby monitor active — background BT probes ignored when PC is silent (switches to BlueCaster Hi-Fi only on sustained PC audio or explicit tray Connect; early pre-endpoint pause={})",
            bt_watcher.is_some()
        );
    }

    // Optional startup direct connect (e.g. Phase4-3-TestLDAC.ps1 on active WinUSB)
    if let Some(wanted) = connect_on_start {
        let wanted_lc = wanted.trim().to_ascii_lowercase();
        let matched = cfg
            .target_headphones
            .iter()
            .find(|h| {
                h.enabled
                    && (h.name.to_ascii_lowercase().contains(&wanted_lc)
                        || h.address.eq_ignore_ascii_case(wanted.trim()))
            })
            .cloned();
        if let Some(target) = matched {
            tracing::info!("startup: direct-connecting target headphone {} ({})", target.name, target.address);
            if !adapter_id.is_empty() {
                crate::driver::capture_session_key_baseline(&state, &adapter_id);
            }
            let _ = cfg.sync_to_data_dir(&state.config_dir());
            state.refresh_profiles_from_disk();
            let now = Instant::now();
            let mut timer = HandoverTimer::start(&target, "direct_connect", now);
            timer.mark_winusb_ready(now);
            handover = Some(timer);
            // Track this WinUSB session in AutoSwitchMachine so powering off /
            // putting away the headphones automatically restores native AX200 BT.
            let _ = sm.handle(SwitchInput::AdoptWinUsbSession(target.clone()), now);
            connect_pause_armed = true;
            local_codec_switch_pending = false;
            send_ui(&sm, Some(format!("Connecting {}...", target.name)));
            if let Err(e) = state.start_profile(&target.name) {
                tracing::warn!("startup: direct connect failed for {}: {}", target.name, e.code);
            }
        } else {
            tracing::warn!("startup: --connect-device {:?} matched no enabled target headphone", wanted);
        }
    }

    let idle_poll = Duration::from_millis(100);
    let confirm_poll = Duration::from_millis(50);
    let active_poll = Duration::from_millis(100);
    loop {
        let poll = if sm.active_target().is_some() {
            active_poll
        } else if standby_detector.is_pending() {
            confirm_poll
        } else {
            idle_poll
        };
        match rx.recv_timeout(poll) {
            Ok(AutoCmd::ShutdownAndRestore(ack)) => {
                if let Some(ref w) = bt_watcher {
                    w.pause_and_release_radio();
                }
                if !cfg.auto_switch.dry_run {
                    let holds_winusb = sm.active_target().is_some()
                        || matches!(ldac_auto::check_adapter_live(&cfg), WatchdogStatus::StrandedOnWinUsb);
                    if holds_winusb {
                        tracing::info!("shutdown: restoring native Windows Bluetooth before exit");
                        let _ = win_sys::media_keys::pause_if_playing();
                        state.stop();
                        join_prestage_thread(&mut prestage_thread);
                        ldac_auto::hide_virtual_endpoints_for_idle_to(last_non_bt_default_id.as_deref());
                        ldac_auto::unquarantine_all_native_bt_profiles(&state.config_dir());
                        if !adapter_id.is_empty() {
                            if let Err(e) = crate::driver::restore_for_power_transition(&state, &adapter_id, &[]) {
                                tracing::error!("shutdown: native Bluetooth restore failed ({})", e.code);
                            }
                        } else {
                            let _ = crate::driver::restore_dirty(&state);
                        }
                    } else {
                        join_prestage_thread(&mut prestage_thread);
                        ldac_auto::unquarantine_all_native_bt_profiles(&state.config_dir());
                    }
                }
                if let Some(tx) = ack {
                    let _ = tx.send(());
                }
                return;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(ref w) = bt_watcher {
                    w.pause_and_release_radio();
                }
                if !cfg.auto_switch.dry_run {
                    join_prestage_thread(&mut prestage_thread);
                    ldac_auto::unquarantine_all_native_bt_profiles(&state.config_dir());
                }
                return;
            }
            Ok(AutoCmd::SystemSuspend) => {
                if !cfg.auto_switch.dry_run {
                    let holds_winusb = sm.active_target().is_some()
                        || matches!(ldac_auto::check_adapter_live(&cfg), WatchdogStatus::StrandedOnWinUsb);
                    if holds_winusb {
                        tracing::info!("power: system suspending — restoring native Windows Bluetooth before sleep");
                        connect_pause_armed = false;
                        pre_switch_paused_active = false;
                        local_codec_switch_pending = false;
                        standby_detector.reset();
                        handover = None;
                        send_auto_paused_banner(false);
                        let _ = win_sys::media_keys::pause_if_playing();
                        state.stop();
                        join_prestage_thread(&mut prestage_thread);
                        ldac_auto::hide_virtual_endpoints_for_idle_to(last_non_bt_default_id.as_deref());
                        ldac_auto::unquarantine_all_native_bt_profiles(&state.config_dir());
                        if let Some(ref w) = bt_watcher {
                            w.pause_and_release_radio();
                        }
                        if !adapter_id.is_empty() {
                            match crate::driver::restore_for_power_transition(&state, &adapter_id, &[]) {
                                Ok(_) => {
                                    let _ = sm.handle(SwitchInput::DriverRestoreOk, Instant::now());
                                    send_ui(&sm, Some(native_status_label.clone()));
                                }
                                Err(e) => {
                                    tracing::error!("power: suspend native BT restore failed ({})", e.code);
                                    let _ = sm.handle(SwitchInput::DriverRestoreFailed(e.code), Instant::now());
                                }
                            }
                        }
                    }
                }
            }
            Ok(AutoCmd::SystemResume) => {
                tracing::info!("power: system resumed — checking Bluetooth adapter and WAL journal");
                standby_detector.reset();
                if let Some(ref w) = bt_watcher {
                    w.resume();
                }
                if !cfg.auto_switch.dry_run && sm.active_target().is_none() {
                    match ldac_auto::check_boot_watchdog(&cfg, &state.config_dir()) {
                        WatchdogStatus::DirtyJournal { .. } if cfg.adapter.restore_on_boot_if_stranded => {
                            if crate::driver::restore_dirty(&state).is_ok() {
                                send_ui(&sm, Some(native_status_label.clone()));
                            }
                        }
                        WatchdogStatus::StrandedOnWinUsb
                            if cfg.adapter.restore_on_boot_if_stranded && !adapter_id.is_empty() =>
                        {
                            if crate::driver::restore(&state, &adapter_id, &[]).is_ok() {
                                send_ui(
                                    &sm,
                                    Some(
                                        take_key_sync_ui_note(&send_balloon, true)
                                            .unwrap_or_else(|| native_status_label.clone()),
                                    ),
                                );
                            } else {
                                let _ = take_key_sync_ui_note(&send_balloon, false);
                            }
                        }
                        WatchdogStatus::CorruptJournal(msg) => {
                            tracing::error!("power resume: corrupted/unreadable driver journal: {msg}");
                            send_ui(&sm, Some("Driver journal corrupted — run Restore-BluetoothAdapter.ps1".into()));
                        }
                        WatchdogStatus::HealthyNative { .. } => {
                            send_ui(&sm, Some(native_status_label.clone()));
                        }
                        _ => {}
                    }
                }
            }
            Ok(AutoCmd::ToggleAuto) => {
                sm.auto_enabled = !sm.auto_enabled;
                cfg.auto_switch.enabled = sm.auto_enabled;
                if let Ok(mut guard) = cfg_arc.lock() {
                    guard.auto_switch.enabled = sm.auto_enabled;
                }
                let _ = cfg.save(&cfg_path);
                send_ui(&sm, None);
            }
            Ok(AutoCmd::VerifyOrRestoreAdapter) => match ldac_auto::check_adapter_live(&cfg) {
                WatchdogStatus::HealthyNative { label, pinned } => {
                    let detail = if pinned {
                        format!("{label} is healthy on its pinned native Bluetooth driver.")
                    } else {
                        format!("Bluetooth adapter is healthy on native Windows Bluetooth ({label}).")
                    };
                    send_balloon("Adapter Verified", detail);
                }
                WatchdogStatus::StrandedOnWinUsb if sm.active_target().is_some() => {
                    let pin = cfg.effective_pin();
                    let backup_note = match pin.as_ref() {
                        Some(p) if win_sys::driver::verify_pinned_inf(p) => {
                            format!("Pinned {} backup verified.", p.display_label())
                        }
                        Some(p) => format!("Warning: pinned {} INF check failed.", p.display_label()),
                        None => "Dynamic native Bluetooth restore ready.".into(),
                    };
                    send_balloon(
                        "Adapter Verified",
                        format!(
                            "{adapter_label} is active in BlueCaster Hi-Fi WinUSB mode. {backup_note} Click Restore Native BT when done."
                        ),
                    );
                }
                WatchdogStatus::StrandedOnWinUsb if !cfg.auto_switch.dry_run && !adapter_id.is_empty() => {
                    connect_pause_armed = false;
                    pre_switch_paused_active = false;
                    local_codec_switch_pending = false;
                    standby_detector.reset();
                    send_auto_paused_banner(false);
                    let _ = win_sys::media_keys::pause_if_playing();
                    state.stop();
                    join_prestage_thread(&mut prestage_thread);
                    ldac_auto::hide_virtual_endpoints_for_idle_to(last_non_bt_default_id.as_deref());
                    match crate::driver::restore(&state, &adapter_id, &[]) {
                        Ok(_) => {
                            if let Some(ref w) = bt_watcher {
                                w.resume();
                            }
                            let _ = sm.handle(SwitchInput::DriverRestoreOk, Instant::now());
                            handover = None;
                            send_ui(
                                &sm,
                                Some(
                                    take_key_sync_ui_note(&send_balloon, true)
                                        .unwrap_or_else(|| native_status_label.clone()),
                                ),
                            );
                        }
                        Err(e) => {
                            tracing::error!("tray: adapter restore failed ({})", e.code);
                            let _ = sm.handle(SwitchInput::DriverRestoreFailed(e.code.clone()), Instant::now());
                            let _ = take_key_sync_ui_note(&send_balloon, false);
                            send_ui(&sm, Some("Adapter on WinUSB (restore failed)".into()));
                        }
                    }
                }
                other => {
                    send_balloon("Adapter Status", format!("State: {}", other.as_str()));
                }
            },
            Ok(AutoCmd::StreamStateChanged { state: stream_state, msg_key, at }) => {
                if let Some(timer) = handover.as_mut() {
                    if stream_state == bluecaster_core::StreamState::Connecting && msg_key == "status.connecting_device"
                    {
                        timer.mark_hci_ready(at);
                    } else if stream_state == bluecaster_core::StreamState::Streaming {
                        timer.mark_a2dp_streaming(at);
                    }
                }
                if sm.active_target().is_some() {
                    if stream_state == bluecaster_core::StreamState::Connecting && msg_key == "status.connecting_device"
                    {
                        let _ = sm.handle(SwitchInput::LdacHciReady, at);
                    } else if stream_state == bluecaster_core::StreamState::Streaming {
                        let a1 = sm.handle(SwitchInput::LdacStreamConnected, at);
                        // Send `AutoSwitchState(switching=false)` BEFORE `AutoPausedBanner(true)`
                        // so the UI thread never races and wipes the banner.
                        send_ui(&sm, None);
                        if local_codec_switch_pending {
                            local_codec_switch_pending = false;
                            connect_pause_armed = false;
                            pre_switch_paused_active = false;
                            let _ = state.service.take_connect_pause_outcome();
                            tracing::debug!("media: skipping connect auto-pause after intentional codec switch");
                        } else if connect_pause_armed {
                            connect_pause_armed = false;
                            let pre_paused = std::mem::take(&mut pre_switch_paused_active);
                            if !cfg.auto_switch.dry_run {
                                // Combine our instant pre-takeover pause (`t0_detected`) with
                                // `stream::run`'s pre-route pause outcome so the paused banner
                                // reliably displays whenever handover paused active playback.
                                let stream_paused = match state.service.take_connect_pause_outcome() {
                                    Some(paused) => paused,
                                    None if pre_paused => false,
                                    None => win_sys::media_keys::pause_if_playing().paused_active(),
                                };
                                if pre_paused || stream_paused {
                                    send_auto_paused_banner(true);
                                }
                            }
                        }
                        let mut ctx = AutoExecCtx {
                            state: &state,
                            cfg_arc: &cfg_arc,
                            cfg: &cfg,
                            bt_watcher: bt_watcher.as_ref(),
                            burst_shield: burst_shield.as_ref(),
                            prestage_thread: &mut prestage_thread,
                            last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                        };
                        execute_auto_actions(
                            &mut ctx,
                            &mut sm,
                            a1,
                            &mut handover,
                            &send_ui,
                            &send_auto_paused_banner,
                            &send_balloon,
                        );
                    } else if stream_state != bluecaster_core::StreamState::Connecting {
                        // Immediate busy-on-phone / connect-refused abort before streaming ever started
                        // (e.g. `0x13 Remote User Terminated Connection` / `0x6a`): recovers in 0 s
                        // without pausing wired/speaker media.
                        let a_refused = if stream_state == bluecaster_core::StreamState::Error {
                            sm.handle(SwitchInput::LdacConnectFailed { reason: msg_key.clone() }, at)
                        } else {
                            Vec::new()
                        };
                        if !a_refused.is_empty() {
                            let mut ctx = AutoExecCtx {
                                state: &state,
                                cfg_arc: &cfg_arc,
                                cfg: &cfg,
                                bt_watcher: bt_watcher.as_ref(),
                                burst_shield: burst_shield.as_ref(),
                                prestage_thread: &mut prestage_thread,
                                last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                            };
                            execute_auto_actions(
                                &mut ctx,
                                &mut sm,
                                a_refused,
                                &mut handover,
                                &send_ui,
                                &send_auto_paused_banner,
                                &send_balloon,
                            );
                        } else {
                            let device_off = msg_key == "status.device_off";
                            if device_off {
                                send_auto_paused_banner(false);
                                if !cfg.auto_switch.dry_run {
                                    let _ = win_sys::media_keys::pause_if_playing();
                                }
                            }
                            let a1 = sm.handle(SwitchInput::LdacStreamDisconnected { device_off }, at);
                            let mut ctx = AutoExecCtx {
                                state: &state,
                                cfg_arc: &cfg_arc,
                                cfg: &cfg,
                                bt_watcher: bt_watcher.as_ref(),
                                burst_shield: burst_shield.as_ref(),
                                prestage_thread: &mut prestage_thread,
                                last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                            };
                            execute_auto_actions(
                                &mut ctx,
                                &mut sm,
                                a1,
                                &mut handover,
                                &send_ui,
                                &send_auto_paused_banner,
                                &send_balloon,
                            );
                        }
                    }
                }
            }
            Ok(AutoCmd::ManualConnect(target)) => {
                standby_detector.reset();
                let now = Instant::now();
                if let Some(id) = win_sys::audio_policy::current_non_bt_default_render_endpoint_id() {
                    last_non_bt_default_id = Some(id);
                }
                sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                let actions = sm.handle(SwitchInput::ManualConnect(target.clone()), now);
                if !actions.is_empty() {
                    connect_pause_armed = true;
                    local_codec_switch_pending = false;
                    let (paused, _mute_guard) = if !cfg.auto_switch.dry_run {
                        let (p, g) = pre_takeover_shield_and_pause(
                            &target.address,
                            &target.name,
                            "manual_tray",
                            Duration::ZERO,
                            false,
                        );
                        (p, Some(g))
                    } else {
                        (false, None)
                    };
                    pre_switch_paused_active = paused;
                    handover = Some(HandoverTimer::start(&target, "manual_tray", now));
                    let mut ctx = AutoExecCtx {
                        state: &state,
                        cfg_arc: &cfg_arc,
                        cfg: &cfg,
                        bt_watcher: bt_watcher.as_ref(),
                        burst_shield: burst_shield.as_ref(),
                        prestage_thread: &mut prestage_thread,
                        last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                    };
                    execute_auto_actions(
                        &mut ctx,
                        &mut sm,
                        actions,
                        &mut handover,
                        &send_ui,
                        &send_auto_paused_banner,
                        &send_balloon,
                    );
                    drop(_mute_guard);
                    if let Some(shield) = &burst_shield {
                        shield.release_all();
                    }
                }
            }
            Ok(AutoCmd::AdoptWinUsbSession(target)) => {
                standby_detector.reset();
                if !adapter_id.is_empty() {
                    crate::driver::capture_session_key_baseline(&state, &adapter_id);
                }
                let now = Instant::now();
                let different_device =
                    sm.active_target().is_none_or(|cur| !cur.address.eq_ignore_ascii_case(&target.address));
                if different_device {
                    connect_pause_armed = true;
                    pre_switch_paused_active = false;
                    local_codec_switch_pending = false;
                }
                let _ = sm.handle(SwitchInput::AdoptWinUsbSession(target), now);
                sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
            }
            Ok(AutoCmd::LocalSwitchStarted) => {
                local_codec_switch_pending = true;
                connect_pause_armed = false;
                pre_switch_paused_active = false;
                let _ = sm.handle(SwitchInput::LocalSwitchStarted, Instant::now());
            }
            Ok(AutoCmd::ManualRestore) => {
                connect_pause_armed = false;
                pre_switch_paused_active = false;
                local_codec_switch_pending = false;
                standby_detector.reset();
                sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, Instant::now());
                if let Some(shield) = &burst_shield {
                    shield.release_all();
                }
                send_auto_paused_banner(false);
                if !cfg.auto_switch.dry_run {
                    let _ = win_sys::media_keys::pause_if_playing();
                }
                let actions = sm.handle(SwitchInput::ManualRestore, Instant::now());
                if !actions.is_empty() {
                    let mut ctx = AutoExecCtx {
                        state: &state,
                        cfg_arc: &cfg_arc,
                        cfg: &cfg,
                        bt_watcher: bt_watcher.as_ref(),
                        burst_shield: burst_shield.as_ref(),
                        prestage_thread: &mut prestage_thread,
                        last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                    };
                    execute_auto_actions(
                        &mut ctx,
                        &mut sm,
                        actions,
                        &mut handover,
                        &send_ui,
                        &send_auto_paused_banner,
                        &send_balloon,
                    );
                } else if !cfg.auto_switch.dry_run
                    && matches!(ldac_auto::check_adapter_live(&cfg), WatchdogStatus::StrandedOnWinUsb)
                {
                    let mut ctx = AutoExecCtx {
                        state: &state,
                        cfg_arc: &cfg_arc,
                        cfg: &cfg,
                        bt_watcher: bt_watcher.as_ref(),
                        burst_shield: burst_shield.as_ref(),
                        prestage_thread: &mut prestage_thread,
                        last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                    };
                    execute_auto_actions(
                        &mut ctx,
                        &mut sm,
                        vec![SwitchAction::StopStreamAndRestoreAdapter],
                        &mut handover,
                        &send_ui,
                        &send_auto_paused_banner,
                        &send_balloon,
                    );
                }
            }
            Ok(AutoCmd::EarlyTargetArriving { mac, source }) => {
                // Layer 1 zero-blast early media pause: when the PC is ALREADY playing
                // sustained non-system audio (e.g. wired earphones / Speakers) and a
                // freshly powered-on target starts Classic ACL / AVDTP setup with
                // `BTHPORT.SYS`, pause playing media 500–1,200 ms BEFORE Windows
                // activates `<Device> Stereo`. Never touches phone sessions when PC is
                // silent/paused, and NEVER yanks `BTHUSB -> WinUSB` mid-handshake
                // (except when `mac`'s native `BTHENUM` A2DP node was quarantined from
                // an earlier explicit `Disconnect`, so `<Device> Stereo` cannot appear
                // and there is no `BthA2dp` handshake to interrupt).
                let now = Instant::now();
                if sm.active_target().is_none()
                    && sm.auto_enabled
                    && !cfg.auto_switch.dry_run
                    && !sm.in_post_restore_settle(now)
                    && standby_detector.is_pc_audio_sustained()
                    && !standby_detector.is_known_active_a2dp(&mac)
                    && !standby_detector.has_fresh_early_pause(&mac, now)
                    && !sm.is_mac_in_cooldown(&mac, now)
                    && let Some(target) = cfg.find_target(&mac).filter(|t| t.enabled).cloned()
                {
                    let res = win_sys::media_keys::pause_if_playing_and_wait(Duration::from_millis(350));
                    tracing::info!(
                        "ldac_auto: early pre-endpoint pause for {} ({}) via {} -> {:?} (media paused BEFORE native BT endpoint activates)",
                        target.name,
                        target.address,
                        source.as_str(),
                        res
                    );
                    let after_pause = Instant::now();
                    if ldac_auto::is_mac_quarantined(&state.config_dir(), &mac) {
                        // Device was previously quarantined by explicit `Disconnect`:
                        // Windows `BthA2dp` is disabled so `<Device> Stereo` will not
                        // appear. Media is now cleanly paused — switch directly and
                        // unquarantine while AX200 is on WinUSB.
                        let actions = sm.handle(SwitchInput::NativeTargetConnected(target.clone()), after_pause);
                        if !actions.is_empty() {
                            sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, after_pause);
                            pre_switch_paused_active = res.paused_active();
                            connect_pause_armed = true;
                            local_codec_switch_pending = false;
                            handover = Some(HandoverTimer::start(&target, "early_reconnect_quarantined", after_pause));
                            let mut ctx = AutoExecCtx {
                                state: &state,
                                cfg_arc: &cfg_arc,
                                cfg: &cfg,
                                bt_watcher: bt_watcher.as_ref(),
                                burst_shield: burst_shield.as_ref(),
                                prestage_thread: &mut prestage_thread,
                                last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                            };
                            execute_auto_actions(
                                &mut ctx,
                                &mut sm,
                                actions,
                                &mut handover,
                                &send_ui,
                                &send_auto_paused_banner,
                                &send_balloon,
                            );
                            if let Some(shield) = &burst_shield {
                                shield.release_all();
                            }
                        }
                    } else {
                        standby_detector.note_early_arrival_pause(&mac, res.paused_active(), after_pause);
                        sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, after_pause);
                    }
                }
            }
            Ok(AutoCmd::NativeBtShielded { mac, bounced }) => {
                // `< 1 ms` event from `StandbyBurstShield`: either Windows promoted a
                // newly connected target BT endpoint OR the user explicitly selected
                // `<Device> Stereo` / `<Device> Hands-Free` in Windows' "Select playback
                // device" menu while playing on wired earphones/Speakers. Because the
                // shield bounced default output back to wired earphones/Speakers to
                // prevent any loud blast, hand off immediately to `BlueCaster Hi-Fi`!
                if sm.active_target().is_none() && sm.auto_enabled && !cfg.auto_switch.dry_run {
                    let now = Instant::now();
                    if sm.in_post_restore_settle(now) {
                        standby_detector.reset();
                        sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                        if let Some(shield) = &burst_shield {
                            shield.release_all();
                        }
                    } else if bounced
                        && (standby_detector.is_pc_audio_sustained() || standby_detector.has_any_early_pause(now))
                        && !sm.is_mac_in_cooldown(&mac, now)
                        && let Some(target) = cfg.find_target(&mac).filter(|t| t.enabled).cloned()
                    {
                        let early_paused = standby_detector.take_early_pause_active(&target.address, now);
                        let actions = sm.handle(SwitchInput::NativeTargetConnected(target.clone()), now);
                        if !actions.is_empty() {
                            sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                            let (paused, _mute_guard) = pre_takeover_shield_and_pause(
                                &target.address,
                                &target.name,
                                "bt_default_shielded",
                                Duration::from_millis(350),
                                early_paused,
                            );
                            pre_switch_paused_active = paused;
                            connect_pause_armed = true;
                            local_codec_switch_pending = false;
                            handover = Some(HandoverTimer::start(&target, "bt_default_shielded", now));
                            let mut ctx = AutoExecCtx {
                                state: &state,
                                cfg_arc: &cfg_arc,
                                cfg: &cfg,
                                bt_watcher: bt_watcher.as_ref(),
                                burst_shield: burst_shield.as_ref(),
                                prestage_thread: &mut prestage_thread,
                                last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                            };
                            execute_auto_actions(
                                &mut ctx,
                                &mut sm,
                                actions,
                                &mut handover,
                                &send_ui,
                                &send_auto_paused_banner,
                                &send_balloon,
                            );
                            drop(_mute_guard);
                            if let Some(shield) = &burst_shield {
                                shield.release_all();
                            }
                        } else if let Some(shield) = &burst_shield {
                            shield.release_all();
                        }
                    } else {
                        // Non-bouncing `DEVICE_STATE_ACTIVE` arrival: evaluate via StandbyAudioDetector
                        let snap = ldac_auto::sample_standby_audio(&cfg);
                        if let Some((target, source)) =
                            standby_detector.poll(&snap, |m| sm.is_mac_in_cooldown(m, now), now)
                        {
                            let early_paused = standby_detector.take_early_pause_active(&target.address, now);
                            let actions = sm.handle(SwitchInput::NativeTargetConnected(target.clone()), now);
                            if !actions.is_empty() {
                                sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                                let (paused, _mute_guard) = pre_takeover_shield_and_pause(
                                    &target.address,
                                    &target.name,
                                    source.as_str(),
                                    Duration::from_millis(350),
                                    early_paused,
                                );
                                pre_switch_paused_active = paused;
                                connect_pause_armed = true;
                                local_codec_switch_pending = false;
                                handover = Some(HandoverTimer::start(&target, source.as_str(), now));
                                let mut ctx = AutoExecCtx {
                                    state: &state,
                                    cfg_arc: &cfg_arc,
                                    cfg: &cfg,
                                    bt_watcher: bt_watcher.as_ref(),
                                    burst_shield: burst_shield.as_ref(),
                                    prestage_thread: &mut prestage_thread,
                                    last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                                };
                                execute_auto_actions(
                                    &mut ctx,
                                    &mut sm,
                                    actions,
                                    &mut handover,
                                    &send_ui,
                                    &send_auto_paused_banner,
                                    &send_balloon,
                                );
                                drop(_mute_guard);
                                if let Some(shield) = &burst_shield {
                                    shield.release_all();
                                }
                            } else if let Some(shield) = &burst_shield {
                                shield.release_all();
                            }
                        } else {
                            sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                        }
                    }
                }
            }
            Ok(AutoCmd::AudioEndpointsChanged) => {
                // Immediate `< 1 ms` event-driven evaluation when Windows audio endpoints
                // change (e.g. a target device's native A2DP Stereo endpoint arrives while
                // the PC is already playing music on wired earphones or speakers, or right
                // after Layer 1 early-arrival pause drained Chrome before `<Device> Stereo`).
                if sm.active_target().is_none() && sm.auto_enabled && !cfg.auto_switch.dry_run {
                    let now = Instant::now();
                    if sm.in_post_restore_settle(now) {
                        standby_detector.reset();
                        sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                        if let Some(shield) = &burst_shield {
                            shield.release_all();
                        }
                    } else {
                        let snap = ldac_auto::sample_standby_audio(&cfg);
                        if let Some((target, source)) =
                            standby_detector.poll(&snap, |mac| sm.is_mac_in_cooldown(mac, now), now)
                        {
                            let early_paused = standby_detector.take_early_pause_active(&target.address, now);
                            let actions = sm.handle(SwitchInput::NativeTargetConnected(target.clone()), now);
                            if !actions.is_empty() {
                                sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                                let (paused, _mute_guard) = pre_takeover_shield_and_pause(
                                    &target.address,
                                    &target.name,
                                    source.as_str(),
                                    Duration::from_millis(350),
                                    early_paused,
                                );
                                pre_switch_paused_active = paused;
                                connect_pause_armed = true;
                                local_codec_switch_pending = false;
                                handover = Some(HandoverTimer::start(&target, source.as_str(), now));
                                let mut ctx = AutoExecCtx {
                                    state: &state,
                                    cfg_arc: &cfg_arc,
                                    cfg: &cfg,
                                    bt_watcher: bt_watcher.as_ref(),
                                    burst_shield: burst_shield.as_ref(),
                                    prestage_thread: &mut prestage_thread,
                                    last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                                };
                                execute_auto_actions(
                                    &mut ctx,
                                    &mut sm,
                                    actions,
                                    &mut handover,
                                    &send_ui,
                                    &send_auto_paused_banner,
                                    &send_balloon,
                                );
                                drop(_mute_guard);
                                if let Some(shield) = &burst_shield {
                                    shield.release_all();
                                }
                            } else if let Some(shield) = &burst_shield {
                                shield.release_all();
                            }
                        } else {
                            if !standby_detector.has_any_early_pause(now)
                                && let Some(id) = win_sys::audio_policy::current_non_bt_default_render_endpoint_id()
                            {
                                last_non_bt_default_id = Some(id);
                            }
                            sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                            if !standby_detector.has_any_early_pause(now)
                                && let Some(shield) = &burst_shield
                            {
                                shield.release_all();
                            }
                        }
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let now = Instant::now();
                let (stream_state, msg_key) = state.with_snapshot(|s| (s.stream.state, s.stream.message.key.clone()));
                if sm.active_target().is_some() {
                    standby_detector.reset();
                    sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                    if stream_state == ipc::StreamState::Streaming {
                        if let Some(timer) = handover.as_mut() {
                            timer.mark_a2dp_streaming(now);
                        }
                        let a1 = sm.handle(SwitchInput::LdacStreamConnected, now);
                        send_ui(&sm, None);
                        if local_codec_switch_pending {
                            local_codec_switch_pending = false;
                            connect_pause_armed = false;
                            pre_switch_paused_active = false;
                            let _ = state.service.take_connect_pause_outcome();
                        } else if connect_pause_armed {
                            connect_pause_armed = false;
                            let pre_paused = std::mem::take(&mut pre_switch_paused_active);
                            if !cfg.auto_switch.dry_run {
                                let stream_paused = match state.service.take_connect_pause_outcome() {
                                    Some(paused) => paused,
                                    None if pre_paused => false,
                                    None => win_sys::media_keys::pause_if_playing().paused_active(),
                                };
                                if pre_paused || stream_paused {
                                    send_auto_paused_banner(true);
                                }
                            }
                        }
                        let mut ctx = AutoExecCtx {
                            state: &state,
                            cfg_arc: &cfg_arc,
                            cfg: &cfg,
                            bt_watcher: bt_watcher.as_ref(),
                            burst_shield: burst_shield.as_ref(),
                            prestage_thread: &mut prestage_thread,
                            last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                        };
                        execute_auto_actions(
                            &mut ctx,
                            &mut sm,
                            a1,
                            &mut handover,
                            &send_ui,
                            &send_auto_paused_banner,
                            &send_balloon,
                        );
                    } else if stream_state != ipc::StreamState::Connecting {
                        let a_refused = if stream_state == ipc::StreamState::Error {
                            sm.handle(SwitchInput::LdacConnectFailed { reason: msg_key.clone() }, now)
                        } else {
                            Vec::new()
                        };
                        if !a_refused.is_empty() {
                            let mut ctx = AutoExecCtx {
                                state: &state,
                                cfg_arc: &cfg_arc,
                                cfg: &cfg,
                                bt_watcher: bt_watcher.as_ref(),
                                burst_shield: burst_shield.as_ref(),
                                prestage_thread: &mut prestage_thread,
                                last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                            };
                            execute_auto_actions(
                                &mut ctx,
                                &mut sm,
                                a_refused,
                                &mut handover,
                                &send_ui,
                                &send_auto_paused_banner,
                                &send_balloon,
                            );
                        } else {
                            let device_off = msg_key == "status.device_off";
                            let a1 = sm.handle(SwitchInput::LdacStreamDisconnected { device_off }, now);
                            let mut ctx = AutoExecCtx {
                                state: &state,
                                cfg_arc: &cfg_arc,
                                cfg: &cfg,
                                bt_watcher: bt_watcher.as_ref(),
                                burst_shield: burst_shield.as_ref(),
                                prestage_thread: &mut prestage_thread,
                                last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                            };
                            execute_auto_actions(
                                &mut ctx,
                                &mut sm,
                                a1,
                                &mut handover,
                                &send_ui,
                                &send_auto_paused_banner,
                                &send_balloon,
                            );
                        }
                    }
                    let a2 = sm.handle(SwitchInput::Tick, now);
                    let mut ctx = AutoExecCtx {
                        state: &state,
                        cfg_arc: &cfg_arc,
                        cfg: &cfg,
                        bt_watcher: bt_watcher.as_ref(),
                        burst_shield: burst_shield.as_ref(),
                        prestage_thread: &mut prestage_thread,
                        last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                    };
                    execute_auto_actions(
                        &mut ctx,
                        &mut sm,
                        a2,
                        &mut handover,
                        &send_ui,
                        &send_auto_paused_banner,
                        &send_balloon,
                    );
                } else if sm.auto_enabled && !cfg.auto_switch.dry_run {
                    // Explicit-intent automatic Standby takeover ONLY:
                    // 1. Settled native BT A2DP Stereo arrival while PC default playback
                    //    is ALREADY outputting sustained (>=250 ms) non-system audio
                    //    (or right after Layer 1 early-arrival pause drained media cleanly).
                    // 2. Direct BT A2DP audible PC audio (>=200 ms, > -66 dBFS).
                    // Silent/paused PCs and idle Multipoint devices NEVER trigger WinUSB
                    // takeover, so active phone listening sessions are never hijacked.
                    let in_settle = sm.in_post_restore_settle(now);
                    if !in_settle {
                        let snap = ldac_auto::sample_standby_audio(&cfg);
                        if let Some((target, source)) =
                            standby_detector.poll(&snap, |mac| sm.is_mac_in_cooldown(mac, now), now)
                        {
                            let early_paused = standby_detector.take_early_pause_active(&target.address, now);
                            let actions = sm.handle(SwitchInput::NativeTargetConnected(target.clone()), now);
                            if !actions.is_empty() {
                                sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                                let (paused, _mute_guard) = pre_takeover_shield_and_pause(
                                    &target.address,
                                    &target.name,
                                    source.as_str(),
                                    Duration::from_millis(350),
                                    early_paused,
                                );
                                pre_switch_paused_active = paused;
                                connect_pause_armed = true;
                                local_codec_switch_pending = false;
                                handover = Some(HandoverTimer::start(&target, source.as_str(), now));
                                let mut ctx = AutoExecCtx {
                                    state: &state,
                                    cfg_arc: &cfg_arc,
                                    cfg: &cfg,
                                    bt_watcher: bt_watcher.as_ref(),
                                    burst_shield: burst_shield.as_ref(),
                                    prestage_thread: &mut prestage_thread,
                                    last_non_bt_default_id: last_non_bt_default_id.as_deref(),
                                };
                                execute_auto_actions(
                                    &mut ctx,
                                    &mut sm,
                                    actions,
                                    &mut handover,
                                    &send_ui,
                                    &send_auto_paused_banner,
                                    &send_balloon,
                                );
                                drop(_mute_guard);
                                if let Some(shield) = &burst_shield {
                                    shield.release_all();
                                }
                            } else if let Some(shield) = &burst_shield {
                                shield.release_all();
                            }
                        } else {
                            if !standby_detector.has_any_early_pause(now)
                                && let Some(id) = win_sys::audio_policy::current_non_bt_default_render_endpoint_id()
                            {
                                last_non_bt_default_id = Some(id);
                            }
                            sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                        }
                    } else {
                        standby_detector.reset();
                        sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                    }
                } else {
                    standby_detector.reset();
                    sync_burst_shield(&sm, &cfg, &standby_detector, &last_non_bt_default_id, now);
                }
            }
        }
    }
}

fn join_prestage_thread(prestage_thread: &mut Option<std::thread::JoinHandle<()>>) {
    if let Some(handle) = prestage_thread.take() {
        let _ = handle.join();
    }
}

fn unwind_rollback_audio_routing(mac: &str, target_name: Option<&str>, preferred_default_id: Option<&str>) {
    if let Some(id) = preferred_default_id
        && !id.is_empty()
        && !audio_capture::is_any_vb_cable_id(id)
    {
        let _ = win_sys::audio_policy::unmute_non_system_sessions_on_endpoint(id);
        let active_real =
            audio_capture::render_devices().ok().is_some_and(|devs| devs.iter().any(|d| d.id == id && !d.is_virtual));
        let cur = audio_capture::default_render_device();
        if active_real && cur.as_deref() != Some(id) {
            match audio_capture::set_default_render_device(id) {
                Ok(()) => tracing::info!("ldac_auto: restored pre-handover default audio endpoint on rollback"),
                Err(e) => tracing::debug!("ldac_auto: rollback default restore to {id} skipped: {e}"),
            }
        }
    }
    let _ = win_sys::audio_policy::unmute_non_system_sessions_for_bt_target_named(mac, target_name);
    let mac = mac.to_string();
    let target_name = target_name.map(str::to_string);
    let preferred_default_id = preferred_default_id.map(str::to_string);
    let _ = std::thread::Builder::new().name("rollback-audio-unwind".into()).spawn(move || {
        for delay_ms in [600u64, 1200u64] {
            std::thread::sleep(Duration::from_millis(delay_ms));
            let cleared_bt =
                win_sys::audio_policy::unmute_non_system_sessions_for_bt_target_named(&mac, target_name.as_deref());
            let cleared_fb = preferred_default_id
                .as_deref()
                .map(win_sys::audio_policy::unmute_non_system_sessions_on_endpoint)
                .unwrap_or(0);
            if cleared_bt > 0 || cleared_fb > 0 {
                tracing::info!(
                    "ldac_auto: cleared {cleared_bt} BT + {cleared_fb} fallback stale muted app session(s) on rollback"
                );
            }
        }
    });
}

struct AutoExecCtx<'a> {
    state: &'a Arc<CoreState>,
    cfg_arc: &'a Arc<std::sync::Mutex<LdacConfig>>,
    cfg: &'a LdacConfig,
    bt_watcher: Option<&'a win_sys::bt_watch::NativeBtWatcher>,
    burst_shield: Option<&'a win_sys::audio_policy::StandbyBurstShield>,
    prestage_thread: &'a mut Option<std::thread::JoinHandle<()>>,
    last_non_bt_default_id: Option<&'a str>,
}

fn take_key_sync_ui_note(send_balloon: &impl Fn(&str, String), ok: bool) -> Option<String> {
    let notice = crate::driver::take_key_sync_notice()?;
    send_balloon(&notice.title, notice.message);
    ok.then_some(notice.status_note)
}

fn execute_auto_actions(
    ctx: &mut AutoExecCtx<'_>,
    sm: &mut AutoSwitchMachine,
    actions: Vec<SwitchAction>,
    handover: &mut Option<HandoverTimer>,
    send_ui: &impl Fn(&AutoSwitchMachine, Option<String>),
    send_auto_paused_banner: &impl Fn(bool),
    send_balloon: &impl Fn(&str, String),
) {
    let state = ctx.state;
    let cfg_arc = ctx.cfg_arc;
    let cfg = ctx.cfg;
    let bt_watcher = ctx.bt_watcher;
    for action in actions {
        match action {
            SwitchAction::Notify(msg) => {
                tracing::info!("ldac_auto: {msg}");
                send_balloon("BlueCaster Hi-Fi", msg);
            }
            SwitchAction::SwitchToWinUsbAndConnect(target) => {
                send_ui(sm, Some(format!("Switching for {}...", target.name)));
                let adapter_id = cfg.effective_instance_id().unwrap_or_default();
                let native_label = cfg.native_bt_status_label();
                if cfg.auto_switch.dry_run {
                    tracing::info!("ldac_auto: dry_run active — skipping live WinUSB switch for {}", target.name);
                    *handover = None;
                    let _ = sm.handle(SwitchInput::DriverSwitchFailed("dry_run enabled".into()), Instant::now());
                    send_ui(sm, Some("Native BT (dry-run)".into()));
                    continue;
                }
                if adapter_id.is_empty() {
                    *handover = None;
                    let _ = sm.handle(SwitchInput::DriverSwitchFailed("no_bluetooth_adapter".into()), Instant::now());
                    send_ui(sm, Some("No Bluetooth adapter detected".into()));
                    continue;
                }
                // MANDATORY ZERO-REBOOT GUARD: synchronously release the BTHPORT radio
                // handle BEFORE `driver::assign` switches the adapter to WinUSB.
                if let Some(watcher) = bt_watcher {
                    watcher.pause_and_release_radio();
                }
                match crate::driver::assign_with_policy(
                    state,
                    &adapter_id,
                    cfg.adapter.allow_untested,
                    cfg.adapter.allow_experimental,
                    cfg.adapter.force_unsupported,
                    cfg.adapter.skip_recovery_check,
                ) {
                    Ok(_) => {
                        // Clear any earlier manual-disconnect BTHENUM quarantine for this
                        // target while adapter is on WinUSB (BTHUSB unloaded -> zero PnP churn).
                        ldac_auto::unquarantine_native_bt_profiles(&state.config_dir(), &target.address);
                        let now = Instant::now();
                        if let Some(timer) = handover.as_mut() {
                            timer.mark_winusb_ready(now);
                        }
                        let next = sm.handle(SwitchInput::DriverSwitchOk, now);
                        execute_auto_actions(ctx, sm, next, handover, send_ui, send_auto_paused_banner, send_balloon);
                    }
                    Err(e) => {
                        if let Some(watcher) = bt_watcher {
                            watcher.resume();
                        }
                        *handover = None;
                        let next = sm.handle(SwitchInput::DriverSwitchFailed(e.code), Instant::now());
                        execute_auto_actions(ctx, sm, next, handover, send_ui, send_auto_paused_banner, send_balloon);
                        send_ui(sm, Some(native_label));
                    }
                }
            }
            SwitchAction::StartLdacStream(target) => {
                send_ui(sm, Some(format!("Connecting {}...", target.name)));
                // Pre-stage `<Headphone> (BlueCaster Hi-Fi)` in parallel while BTstack
                // initializes HCI & pages the headphone (saves ~250-300 ms on t2->t3
                // without leaving Windows' default output stranded if A2DP fails).
                if !cfg.auto_switch.dry_run {
                    join_prestage_thread(ctx.prestage_thread);
                    let prestage_name = target.name.clone();
                    let preserve_default = ctx.last_non_bt_default_id.map(str::to_string);
                    *ctx.prestage_thread = std::thread::Builder::new()
                        .name("virtual-prestage".into())
                        .spawn(move || {
                            audio_capture::prestage_vb_cable_16ch_preserving_default(
                                &prestage_name,
                                preserve_default.as_deref(),
                            );
                        })
                        .ok();
                }
                // Self-heal profiles.json before starting so the stream ALWAYS
                // targets our dedicated `CABLE In 16ch` / `<Headphone> (BlueCaster Hi-Fi)`
                // virtual endpoint and never a stale native BT or speaker fallback.
                if let Ok(live_cfg) = cfg_arc.lock() {
                    let _ = live_cfg.sync_to_data_dir(&state.config_dir());
                } else {
                    let _ = cfg.sync_to_data_dir(&state.config_dir());
                }
                state.refresh_profiles_from_disk();
                if let Err(e) = state.start_profile(&target.name) {
                    tracing::warn!("ldac_auto: failed to start profile {}: {}", target.name, e.code);
                }
            }
            SwitchAction::StopStreamAndRestoreAdapter => {
                *handover = None;
                let adapter_id = cfg.effective_instance_id().unwrap_or_default();
                let native_label = cfg.native_bt_status_label();
                let rollback_mac = sm.rollback_target_mac_on_restore().map(str::to_string);
                let rollback_name =
                    rollback_mac.as_deref().and_then(|mac| cfg.find_target(mac).map(|t| t.name.clone()));
                if let Some(shield) = ctx.burst_shield {
                    shield.release_all();
                }
                send_auto_paused_banner(false);
                send_ui(sm, Some("Restoring native Windows BT...".into()));
                // Pause active media ONLY when leaving an active headphone session
                // (or explicit ManualRestore) — never pause wired earphones/speakers
                // when an attempted connect was refused/timed out (busy on phone).
                if !cfg.auto_switch.dry_run && sm.should_pause_media_on_restore() {
                    let _ = win_sys::media_keys::pause_if_playing();
                }
                state.stop();
                if !cfg.auto_switch.dry_run {
                    join_prestage_thread(ctx.prestage_thread);
                    // Ensure default playback is back on real output and virtual endpoint is hidden
                    ldac_auto::hide_virtual_endpoints_for_idle_to(ctx.last_non_bt_default_id);
                    // On explicit Disconnect (`ManualRestore`), quarantine ONLY the just-disconnected
                    // device's BTHENUM audio/AVRCP/HFP profile nodes BEFORE `BTHUSB` reloads so Windows
                    // cannot send a delayed post-restore reconnection probe that glitches/pauses active
                    // phone playback. On natural power-off (`device_off`) or failed connect, clear any
                    // prior quarantine so future native connections & Auto-Switch work seamlessly.
                    if let Some(mac) = sm.quarantine_mac_on_restore() {
                        ldac_auto::quarantine_native_bt_profiles(&state.config_dir(), mac);
                    } else if let Some(mac) = sm.unquarantine_mac_on_restore() {
                        ldac_auto::unquarantine_native_bt_profiles(&state.config_dir(), mac);
                    }
                    let restore_res = if !adapter_id.is_empty() {
                        crate::driver::restore(state, &adapter_id, &[])
                    } else {
                        crate::driver::restore_dirty(state)
                    };
                    match restore_res {
                        Ok(_) => {
                            if let Some(ref mac) = rollback_mac {
                                unwind_rollback_audio_routing(
                                    mac,
                                    rollback_name.as_deref(),
                                    ctx.last_non_bt_default_id,
                                );
                            }
                            if let Some(watcher) = bt_watcher {
                                watcher.resume();
                            }
                            let next = sm.handle(SwitchInput::DriverRestoreOk, Instant::now());
                            execute_auto_actions(
                                ctx,
                                sm,
                                next,
                                handover,
                                send_ui,
                                send_auto_paused_banner,
                                send_balloon,
                            );
                            send_ui(sm, Some(take_key_sync_ui_note(send_balloon, true).unwrap_or(native_label)));
                        }
                        Err(e) => {
                            tracing::error!("ldac_auto: automatic native BT restore failed ({})", e.code);
                            let _ = take_key_sync_ui_note(send_balloon, false);
                            let next = sm.handle(SwitchInput::DriverRestoreFailed(e.code), Instant::now());
                            execute_auto_actions(
                                ctx,
                                sm,
                                next,
                                handover,
                                send_ui,
                                send_auto_paused_banner,
                                send_balloon,
                            );
                            send_ui(sm, Some("Adapter on WinUSB (click Restore Native BT)".into()));
                        }
                    }
                } else {
                    let next = sm.handle(SwitchInput::DriverRestoreOk, Instant::now());
                    execute_auto_actions(ctx, sm, next, handover, send_ui, send_auto_paused_banner, send_balloon);
                    send_ui(sm, Some("Native BT (dry-run)".into()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installed_service_keeps_the_per_user_core_from_starting() {
        use ipc::service_state::ServiceState;
        let installed =
            |running, trusted_path| ServiceState::Installed { version: "3.0.3".into(), running, trusted_path };
        assert!(!service_hosts_core(&ServiceState::NotInstalled, false));
        assert!(service_hosts_core(&installed(true, true), false));
        // Stopped, or registered with another program: still never two
        // cores on one adapter
        assert!(service_hosts_core(&installed(false, true), false));
        assert!(service_hosts_core(&installed(true, false), false));
        // A test instance has its own adapter and pipes
        assert!(!service_hosts_core(&installed(true, true), true));
    }

    #[test]
    fn link_samples_from_the_counters() {
        let stats = bt_host::LinkStats::default();
        let r = Ordering::Relaxed;
        let t0 = Instant::now();
        let (first, total) = link_sample(0, &stats, None, t0, 48000, None, false);
        assert_eq!(first.packets_per_second, 0.0);
        assert!(first.acl_packet.is_none());
        assert_eq!(first.queue_capacity, Some(64));
        assert_eq!((first.controller_backlog, first.controller_backlog_ms), (Some(0), None));
        assert!(first.remote_chip.is_none() && first.link_details.is_none());
        assert_eq!(first.sink_delay_ms, None);
        assert_eq!(first.encode, None);
        // One second later: 120 packets of 1005 bytes, 2 dropped, after a
        // stream that started at 10 packets; the device reported its delay
        stats.set_sink_delay(Some(1875));
        stats.start_packets.store(10, r);
        stats.stream_starts.store(1, r);
        stats.packets_sent.store(120, r);
        stats.bytes_sent.store(120 * 1005, r);
        stats.queue_drops.store(2, r);
        // 240 ACL packets (two per media packet), the controller held 12 at most
        stats.acl_packets_sent.store(240, r);
        stats.controller_backlog_peak.record(12);
        // Two Windows capture gaps, one of them 10 ms long, before the
        // stream started and three more since
        stats.start_capture_discontinuities.store(2, r);
        stats.start_capture_lost.store(480, r);
        stats.capture_discontinuities.store(5, r);
        stats.capture_lost_frames.store(480 + 960, r);
        // 375 SBC frames (1 s at 48 kHz) took 15 ms, the longest 120 us
        stats.encode.add(375, 15_000_000, 1_000_000_000, 120_000);
        let (s, _) = link_sample(1000, &stats, Some(total), t0 + Duration::from_secs(1), 48000, None, false);
        assert!((s.packets_per_second - 120.0).abs() < 1e-6);
        assert_eq!(s.acl_packet, Some(AclPacket { name: "3-DH5".into(), slots: 6, from_features: Some(false) }));
        assert_eq!(s.controller_backlog, Some(12));
        assert!((s.controller_backlog_ms.unwrap() - 50.0).abs() < 1e-6);
        assert!((s.avg_packet_bytes.unwrap() - 1005.0).abs() < 1e-6);
        assert!((s.airtime - 120.0 * 6.0 * 625e-6).abs() < 1e-9);
        assert_eq!(s.dropped, 2);
        let c = s.counters.unwrap();
        assert_eq!((c.total.packets, c.stream_start.packets, c.stream_starts), (120, 10, 1));
        assert_eq!(s.source_rate, Some(48000));
        assert_eq!(s.sink_delay_ms, Some(187.5));
        assert_eq!(s.encode.as_deref(), Some(&EncodeLoad { load: 0.015, avg_us: 40.0, max_us: 120.0 }));
        assert!(s.iso.is_none());
        assert_eq!((s.capture_discontinuities, s.capture_lost), (Some(3), Some(960)));
        assert_eq!((c.total.capture_discontinuities, c.total.capture_lost), (5, 1440));
    }

    #[test]
    fn sink_samples_from_the_reception() {
        let t0 = Instant::now();
        let mut r = bluecaster_core::sink::Reception {
            packets: 1000,
            bytes: 1000 * 500,
            radio: bt_host::sink::SinkRadio {
                rssi: Some(-3),
                afh_in_use: Some(40),
                afh_map: Some([0xFF; 10]),
                features: None,
            },
            same_adapter: true,
            report: ipc::SinkState {
                packets: 990,
                lost: 2,
                late: 1,
                buffer_ms: Some(140),
                drift_ppm: Some(-35),
                ..Default::default()
            },
        };
        let (first, c) = sink_sample(&r, None, t0);
        assert_eq!((first.packets_per_second, first.airtime), (0.0, None));
        assert_eq!((first.lost, first.late, first.buffer_ms, first.drift_ppm), (2, 1, Some(140), Some(-35)));
        assert_eq!((first.rssi, first.afh_in_use, first.same_adapter), (Some(-3), Some(40), true));
        // A second later: 90 packets of 500 bytes, one 3-DH3 each and
        // the reply slot (features not known: EDR 3 Mbps)
        r.packets += 90;
        r.bytes += 90 * 500;
        let (s, _) = sink_sample(&r, Some(c), t0 + Duration::from_secs(1));
        assert!((s.packets_per_second - 90.0).abs() < 1e-6 && (s.bytes_per_second - 45000.0).abs() < 1e-6);
        assert_eq!(s.acl_packet, Some(AclPacket { name: "3-DH3".into(), slots: 4, from_features: Some(false) }));
        assert!((s.airtime.unwrap() - 90.0 * 4.0 * 625e-6).abs() < 1e-9);
        // A source with EDR 2 Mbps only (5-slot packets): 2-DH5, as its
        // features allow
        r.radio.features = Some(bt_host::stats::RemoteFeatures([0x03, 0, 0, 0x02, 0, 0x01, 0, 0]));
        let (s, _) = sink_sample(&r, Some(c), t0 + Duration::from_secs(1));
        assert_eq!(s.acl_packet, Some(AclPacket { name: "2-DH5".into(), slots: 6, from_features: Some(true) }));
    }

    #[test]
    fn le_audio_samples_carry_the_iso_counters() {
        let stats = bt_host::LinkStats::default();
        let r = Ordering::Relaxed;
        let t0 = Instant::now();
        let le = bt_host::LeStreamStats {
            sets_encoded: 990,
            sets_sent: 1000,
            sdus_sent: 2000,
            bytes_sent: 310000,
            silence_sets: 12,
            underruns: 1,
            overflows: 3,
            send_errors: 1,
            prefill: 6,
            transport_latency_us: 4200,
            ..Default::default()
        };
        let earlier = bt_host::LeStreamStats { sdus_sent: 1800, bytes_sent: 279000, ..le };
        let (_, total) = link_sample(0, &stats, None, t0, 48000, Some((2, earlier)), false);
        stats.packets_sent.store(120, r);
        stats.bytes_sent.store(120 * 1005, r);
        stats.queue_depth.store(5, r);
        let (s, _) = link_sample(1000, &stats, Some(total), t0 + Duration::from_secs(1), 48000, Some((2, le)), false);
        assert_eq!(
            s.iso,
            Some(IsoCounters {
                cis: 2,
                sdu_sets: 1000,
                silence: 12,
                underruns: 1,
                dropped: 3,
                prefill: 6,
                transport_latency_us: Some(4200),
            })
        );
        // The rates are the SDUs' (not the A2DP counters'), drops its own
        assert_eq!((s.bytes_per_second, s.packets_per_second), (31000.0, 200.0));
        assert_eq!(s.dropped, 4);
        // No A2DP media figures while LE Audio streams
        assert_eq!((s.airtime, s.queue_depth), (0.0, 0));
        assert!(s.acl_packet.is_none() && s.queue_capacity.is_none());
        assert!(s.controller_backlog.is_none());
        assert_eq!(s.source_rate, Some(48000));
    }

    #[test]
    fn rich_tray_tooltip_shows_mode_codec_hid_volume_and_stays_under_win32_limit() {
        let cfg = LdacConfig::default();

        // Active LDAC 990 + Logitech MX Master 3 Connected + dynamic endpoint label + auto-pause banner
        let active = TrayView {
            streaming: true,
            device_name: Some("Technics EAH-AZ80".into()),
            active_profile: Some("Technics EAH-AZ80".into()),
            profiles: vec!["Technics EAH-AZ80".into(), "Sony WH-1000XM4".into()],
            labels: vec!["Technics EAH-AZ80".into(), "Sony WH-1000XM4".into()],
            codec_badge: Some("LDAC".into()),
            bitrate_kbps: 990,
            sample_rate: 48000,
            bits: 24,
            abr: false,
            volume_percent: Some(76),
            volume_muted: false,
            hid_devices: vec![("Logitech MX Master 3".into(), true)],
            ..TrayView::default()
        };
        let tip = format_rich_tooltip(&active, &cfg, true, false, None);
        assert!(tip.encode_utf16().count() <= TRAY_TOOLTIP_MAX_UTF16, "len={} tip={tip:?}", tip.encode_utf16().count());
        assert!(
            tip.starts_with("BlueCaster Hi-Fi:")
                && tip.contains("LDAC 990k")
                && tip.contains("MX Master 3")
                && tip.contains("76%"),
            "{tip}"
        );
        let m990 = build_flyout_model(&active, &cfg, true, false, None, true, None);
        assert_eq!(m990.title, "BlueCaster Hi-Fi Active");
        assert_eq!(m990.status_accent, [0x22, 0xC5, 0x5E]);
        assert!(m990.auto_paused_banner);
        assert_eq!(m990.devices[0].output_label.as_deref(), Some("Output: Technics EAH-AZ80 (BlueCaster Hi-Fi)"));
        assert!(m990.devices[0].active);
        assert!(!m990.devices[0].disconnecting);
        assert!(m990.devices[1].output_label.is_none());

        // Clicking Active -> transitions row to red Disconnecting... until restore completes
        let mdisc = build_flyout_model(
            &active,
            &cfg,
            true,
            true,
            Some("Restoring native Windows BT..."),
            false,
            Some("Technics EAH-AZ80"),
        );
        assert!(mdisc.devices[0].disconnecting);
        assert!(!mdisc.devices[0].active);
        assert!(!mdisc.devices[1].disconnecting);

        // Active SBC-XQ (Marshall Emberton II) -> Yellow/Amber LED (#F59E0B) + SBC-XQ selected
        let sbc_xq = TrayView {
            streaming: true,
            device_name: Some("Marshall Emberton II".into()),
            active_profile: Some("Marshall Emberton II".into()),
            codec_badge: Some("SBC XQ".into()),
            bitrate_kbps: 552,
            sample_rate: 48000,
            bits: 16,
            abr: false,
            volume_percent: Some(72),
            volume_muted: false,
            hid_devices: vec![("Logitech MX Master 3".into(), true)],
            ..TrayView::default()
        };
        let tip_sbc = format_rich_tooltip(&sbc_xq, &cfg, true, false, None);
        assert!(tip_sbc.encode_utf16().count() <= TRAY_TOOLTIP_MAX_UTF16);
        assert!(tip_sbc.contains("SBC-XQ 552k 48k"), "{tip_sbc}");
        let msbc = build_flyout_model(&sbc_xq, &cfg, true, false, None, false, None);
        assert_eq!(msbc.status_accent, [0xF5, 0x9E, 0x0B]);
        assert_eq!(msbc.selected_codec, FlyoutCodec::SbcXq);
        assert!(msbc.subtitle.contains("SBC-XQ · 552 kbps"), "{}", msbc.subtitle);
        assert!(!msbc.auto_paused_banner);

        // Active AAC VBR 5 + Muted -> Blue LED (#0078D7)
        let aac = TrayView {
            streaming: true,
            device_name: Some("Sony WH-1000XM4".into()),
            codec_badge: Some("AAC".into()),
            bitrate_kbps: 256,
            sample_rate: 48000,
            bits: 16,
            abr: true,
            volume_percent: Some(0),
            volume_muted: true,
            hid_devices: vec![("Logitech MX Master 3".into(), true)],
            ..TrayView::default()
        };
        let tip_aac = format_rich_tooltip(&aac, &cfg, true, false, None);
        assert!(tip_aac.encode_utf16().count() <= TRAY_TOOLTIP_MAX_UTF16);
        assert!(
            tip_aac.starts_with("BlueCaster Hi-Fi:") && tip_aac.contains("AAC VBR 5") && tip_aac.contains("Muted"),
            "{tip_aac}"
        );
        let maac = build_flyout_model(&aac, &cfg, true, false, None, false, None);
        assert_eq!(maac.status_accent, [0x00, 0x78, 0xD7]);

        // Connecting (paging/handshaking before A2DP streaming) -> distinct Connecting state, NEVER Active/Connected
        let connecting = TrayView {
            streaming: false,
            connecting: true,
            device_name: Some("Sony WH-1000XM4".into()),
            active_profile: Some("Sony WH-1000XM4".into()),
            profiles: vec!["Sony WH-1000XM4".into()],
            labels: vec!["Sony WH-1000XM4".into()],
            ..TrayView::default()
        };
        let tip_conn = format_rich_tooltip(&connecting, &cfg, true, false, Some("Connecting Sony WH-1000XM4..."));
        assert!(tip_conn.encode_utf16().count() <= TRAY_TOOLTIP_MAX_UTF16);
        assert!(tip_conn.contains("Connecting Sony WH-1000XM4...") && !tip_conn.contains("Active"), "{tip_conn}");
        let mconn =
            build_flyout_model(&connecting, &cfg, true, false, Some("Connecting Sony WH-1000XM4..."), true, None);
        assert_eq!(mconn.title, "BlueCaster Hi-Fi · Connecting");
        assert!(mconn.subtitle.contains("Connecting Sony WH-1000XM4..."));
        assert!(!mconn.streaming);
        assert!(!mconn.auto_paused_banner, "auto-pause banner only shows while streaming");
        assert!(mconn.devices[0].connecting);
        assert!(mconn.can_restore_native);

        // Standby / Native Windows BT -> Neutral Grey LED (#8A8A8A)
        let idle = TrayView::default();
        let tip_idle = format_rich_tooltip(&idle, &cfg, true, false, Some("Native Windows BT"));
        assert!(tip_idle.encode_utf16().count() <= TRAY_TOOLTIP_MAX_UTF16);
        assert!(
            tip_idle.starts_with("BlueCaster Hi-Fi: Standby")
                && tip_idle.contains("Native Windows BT")
                && tip_idle.contains("Auto-Switch: On"),
            "{tip_idle}"
        );
        let midle = build_flyout_model(&idle, &cfg, true, false, None, false, None);
        assert_eq!(midle.title, "BlueCaster Hi-Fi Standby");
        assert_eq!(midle.status_accent, [0x8A, 0x8A, 0x8A]);
    }

    #[test]
    fn codec_presets_and_startup_options_parse_cleanly() {
        let mut cfg = LdacConfig::default();
        let _ = cfg.register_target_headphone("Test Headphone A", "00:11:22:33:44:01");
        assert_eq!(codec_preset_from_config(&cfg), FlyoutCodec::Ldac990);
        apply_preset_to_config(&mut cfg, FlyoutCodec::Aac);
        assert_eq!(codec_preset_from_config(&cfg), FlyoutCodec::Aac);
        assert!(cfg.audio.adaptive_bitrate, "AAC preset enables iOS-grade VBR 5");
        apply_preset_to_config(&mut cfg, FlyoutCodec::SbcXq);
        assert_eq!(codec_preset_from_config(&cfg), FlyoutCodec::SbcXq);
        assert_eq!(cfg.audio.preferred_codec, "sbcxq");
        assert!(cfg.audio.adaptive_bitrate, "SBC-XQ uses anti-chop adaptive bitpool (floor 33 / 432 kbps)");
        apply_preset_to_config(&mut cfg, FlyoutCodec::Ldac990);
        assert_eq!(codec_preset_from_config(&cfg), FlyoutCodec::Ldac990);
        assert!(!cfg.audio.adaptive_bitrate, "LDAC 990 must stay strictly fixed (abr=false)");

        // Per-device switching while streaming updates only the active device
        let _ = cfg.register_target_headphone("Test Speaker C", "00:11:22:33:44:03");
        apply_preset_for_device(&mut cfg, FlyoutCodec::SbcXq, Some("Test Speaker C"));
        let spk = cfg.target_headphones.iter().find(|h| h.name == "Test Speaker C").unwrap();
        let hp = cfg.target_headphones.iter().find(|h| h.name == "Test Headphone A").unwrap();
        assert_eq!(spk.preferred_codec, "sbcxq");
        assert_eq!(hp.preferred_codec, "ldac");
        let prof = cfg.build_transparent_profile_with_virtual(spk, None);
        assert_eq!(prof.codec, "sbcxq");
        assert!(prof.abr, "SBC-XQ profile must enable adaptive bitpool anti-chop");
        assert_eq!(
            prof.sbcxq_bitpool, 38,
            "SBC-XQ starts at 4-frame/2-DH5 sweet spot (bp 38 / 492 kbps / 93.75 pkt/s)"
        );
        assert_eq!(prof.sbcxq_min_bitpool, 33);
        assert_eq!(prof.codec_order, vec!["ldac", "aac", "sbcxq", "sbc"]);
        let hp_prof = cfg.build_transparent_profile_with_virtual(hp, None);
        assert_eq!(hp_prof.codec, "ldac");
        assert!(!hp_prof.abr, "LDAC 990 profile must keep abr=false");

        let args: Vec<String> = [
            "--background",
            "--ldac-auto",
            "--connect-device",
            "Test Headphone A",
            "--codec",
            "ldac",
            "--quality",
            "hq",
            "--abr",
            "--dry-run-tray",
            "--allow-experimental",
            "--force-unsupported",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let opts = parse_startup_options(&args);
        assert_eq!(opts.connect_device.as_deref(), Some("Test Headphone A"));
        assert_eq!(opts.codec.as_deref(), Some("ldac"));
        assert_eq!(opts.quality.as_deref(), Some("hq"));
        assert_eq!(opts.abr, Some(true));
        assert!(opts.ldac_auto);
        assert!(opts.dry_run_tray);
        assert!(opts.allow_experimental);
        assert!(opts.force_unsupported);
    }

    #[test]
    fn external_resume_watcher_dismisses_on_smtc_or_audible_audio_without_false_triggers() {
        let t0 = Instant::now();

        // 1. Standard SMTC path: brief post-pause Playing tail is absorbed, then
        //    Paused arms the watcher, and external Play immediately dismisses.
        let mut w = ExternalResumeWatcher::new();
        w.arm(t0);
        assert!(!w.poll(t0 + Duration::from_millis(80), Some(true), true, 1000), "ignore immediate post-pause tail");
        assert!(!w.poll(t0 + Duration::from_millis(180), Some(false), false, 1000), "wait pause settle min");
        assert!(
            !w.poll(t0 + Duration::from_millis(300), Some(false), false, 1200),
            "transitions to Armed at baseline 1200"
        );
        assert!(!w.poll(t0 + Duration::from_millis(500), Some(false), false, 1200), "stays visible while paused");
        assert!(w.poll(t0 + Duration::from_millis(680), Some(true), true, 1200), "SMTC Playing dismisses immediately");
        assert!(!w.poll(t0 + Duration::from_millis(900), Some(true), true, 50_000), "idle after dismiss");

        // 2. Non-SMTC path (e.g. WASAPI Exclusive player): zero-padded silence keeps
        //    audible_frames flat, while >= 100 ms of genuine audio dismisses immediately.
        let mut w2 = ExternalResumeWatcher::new();
        w2.arm(t0);
        assert!(!w2.poll(t0 + Duration::from_millis(300), None, false, 2000));
        assert!(!w2.poll(t0 + Duration::from_millis(650), None, false, 2000), "armed at baseline 2000");
        assert!(!w2.poll(t0 + Duration::from_millis(1200), None, false, 2000), "silence never falsely dismisses");
        assert!(!w2.poll(t0 + Duration::from_millis(1300), None, false, 6000), "sub-100ms transient waits");
        assert!(w2.poll(t0 + Duration::from_millis(1400), None, false, 6800), ">=4800 audible frames dismisses");

        // 3. Refused-pause guard: if player stays Playing past 2 s, banner auto-dismisses.
        let mut w3 = ExternalResumeWatcher::new();
        w3.arm(t0);
        assert!(!w3.poll(t0 + Duration::from_millis(1500), Some(true), true, 5000));
        assert!(w3.poll(t0 + Duration::from_millis(2100), Some(true), true, 90_000));

        // 4. Long Windows notification chimes (e.g. 2.5 s "+4 s connected" balloon sound
        //    pushing mixed `audible_frames` past 120,000 while SMTC is Paused and
        //    `non_system_audio_active == false`) MUST NEVER falsely dismiss the banner!
        //    Only genuine non-system app playback sustained >= 600 ms (or SMTC Playing) dismisses.
        let mut w4 = ExternalResumeWatcher::new();
        w4.arm(t0);
        assert!(!w4.poll(t0 + Duration::from_millis(300), Some(false), false, 1000), "arms at baseline 1000");
        assert!(
            !w4.poll(t0 + Duration::from_millis(4500), Some(false), false, 120_000),
            "2.5 s Windows toast chime must NEVER dismiss banner while SMTC is Paused"
        );
        assert!(
            !w4.poll(t0 + Duration::from_millis(6200), Some(false), false, 250_000),
            "repeated SystemSounds chimes must NEVER dismiss banner while SMTC is Paused"
        );
        // Separate non-SMTC app starts genuine non-system audio -> dismisses after 600 ms
        assert!(!w4.poll(t0 + Duration::from_millis(7000), Some(false), true, 260_000));
        assert!(!w4.poll(t0 + Duration::from_millis(7400), Some(false), true, 280_000));
        assert!(
            w4.poll(t0 + Duration::from_millis(7650), Some(false), true, 295_000),
            "sustained >=600 ms non-system app playback dismisses banner cleanly"
        );
    }
}
