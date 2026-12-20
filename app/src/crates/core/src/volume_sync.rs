//! Volume sync: the headphones' volume (AVRCP absolute volume, 0..127) and a
//! Windows output device's master volume act as one volume — v1's
//! volume_sync.cpp.
//!
//! While streaming, the volume keys and the Windows volume flyout change the
//! headphones' volume, and the headphones' own buttons and gestures move the
//! Windows slider. Loopback capture is taken before the master volume, so the
//! audio is attenuated once, on the headphones, and keeps its full resolution.
//!
//! Only the level is synced, not mute: muting the output device is how the PC
//! is kept silent while the headphones play (loopback capture is not affected
//! by the endpoint's mute), so mute is never read nor written here
//! (mute_output.rs mutes it for the session).
//!
//! The Windows side is [`OutputVolume`](session_host::volume::OutputVolume)
//! (in this process `!Send`, or watched by the session agent), bound to one
//! device: a [`VolumeSyncer`] lives on the session thread and reopens the
//! endpoint when the default output device changes (device choice
//! [`EndpointChoice::Default`]). Both sides are traits
//! ([`Headphones`], [`EndpointProvider`]) so the logic is tested with fakes.
//!
//! LE Audio (experimental): the headphone side is the LE core's volume (the
//! VCP module, [`LeHeadphones`]); `--le-sim-volume` runs the same sync
//! against a simulated Windows volume ([`SimulatedWindowsVolume`], v1
//! le_audio::vcp::SimulatedWindowsVolume) for the emulator tests.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use le_audio::vcp_scale::SimVolumeSpec;

use crate::stream::{SourceRequest, VolumeSync};

/// After a Windows change is sent to the headphones, their volume may still
/// report older values for a moment (queued command, confirmation in
/// flight). Wait before reading it as a change made on the headphones.
pub const HOLD: Duration = Duration::from_secs(1);

/// Maximum wait before snapping Windows' master volume to the exact 1:1 AVRCP
/// level after injecting a synthetic `VK_VOLUME_UP` / `VK_VOLUME_DOWN` keypress
/// to trigger Windows 10's native top-left Volume OSD overlay.
const OSD_SNAP_FALLBACK: Duration = Duration::from_millis(55);

/// Short echo-suppression guard after triggering the native Windows 10 Volume
/// OSD so `SndVolSSO`'s own synthetic volume write is never echoed back to the
/// headphones as a Windows -> headphones command.
const OSD_ECHO_GUARD: Duration = Duration::from_millis(140);

/// Initial post-attach window during which `±1` AVRCP quantization echoes
/// (e.g. Marshall Emberton II reporting `31 -> 32` ~500 ms after connect)
/// sync silently without flashing the native Volume OSD.
const OSD_CONNECT_JITTER_WINDOW: Duration = Duration::from_secs(2);

/// The headphone side: where the headphone volume lives (AVRCP absolute
/// volume, 0..127)
pub trait Headphones {
    /// None while unknown (AVRCP not connected yet, or the link dropped)
    fn remote_volume(&self) -> Option<u8>;
    /// Asks the headphones to take this volume (0..127)
    fn request_volume(&self, volume: u8);
    /// Monotonic counter incremented ONLY on genuine hardware-originated AVRCP
    /// `NOTIFICATION_VOLUME_CHANGED` updates from the speaker/headphones (never
    /// on `SET_ABSOLUTE_VOLUME_RESPONSE` echoes). Defaults to `0` for fakes.
    fn remote_change_seq(&self) -> u64 {
        0
    }
}

impl Headphones for bt_host::BtHost {
    fn remote_volume(&self) -> Option<u8> {
        bt_host::BtHost::remote_volume(self)
    }

    fn request_volume(&self, volume: u8) {
        bt_host::BtHost::request_volume(self, volume)
    }

    fn remote_change_seq(&self) -> u64 {
        bt_host::BtHost::remote_volume_change_seq(self)
    }
}

/// LE Audio (experimental): the headset volume through the LE core's
/// modules (VCP), on the 0..127 scale of AVRCP
pub struct LeHeadphones<'a>(pub &'a bt_host::BtHost);

impl Headphones for LeHeadphones<'_> {
    fn remote_volume(&self) -> Option<u8> {
        self.0.le_remote_volume()
    }

    fn request_volume(&self, volume: u8) {
        self.0.le_request_volume(volume);
    }
}

/// The Windows side: the master volume of one output device
pub trait Endpoint {
    /// The endpoint ID this volume belongs to
    fn device_id(&self) -> &str;
    /// Master volume scalar 0.0..=1.0 (the Windows slider); None if it
    /// cannot be read (device removed, ...)
    fn volume(&self) -> Option<f32>;
    /// Sets the master volume scalar; false if it failed
    fn set_volume(&self, scalar: f32) -> bool;
    /// The volume it had is given back when syncing stops (not for the
    /// simulated volume, as in v1)
    fn restores(&self) -> bool {
        true
    }
    /// Whether the device is muted; None if it cannot be read
    fn muted(&self) -> Option<bool> {
        None
    }
    /// Sets the device's mute; false if it failed
    fn set_muted(&self, _muted: bool) -> bool {
        false
    }
    /// Whether a mute set here is kept by the endpoint's side itself (the
    /// session agent mutes it again after Windows' keys and reports them,
    /// [`session_host::volume::on_mute_key`]); false: the caller watches
    fn keeps_mute(&self) -> bool {
        false
    }
    /// Triggers Windows 10's native top-left Volume OSD overlay/animation for a
    /// hardware AVRCP volume change from the connected headphones/speaker.
    /// Returns `false` on simulated/fake endpoints so unit tests never inject
    /// real OS keystrokes.
    fn trigger_osd(&self, _dir: win_sys::volume_keys::OsdVolumeDirection) -> bool {
        false
    }
}

/// Opens [`Endpoint`]s and tells which device is the default output
pub trait EndpointProvider {
    type Endpoint: Endpoint;
    /// ID of the default output device (Console role), if there is one
    fn default_device(&self) -> Option<String>;
    /// Opens the volume of this endpoint
    fn open(&self, device_id: &str) -> Result<Self::Endpoint, String>;
}

/// The real endpoints, through the session host: in this process (COM on
/// the calling thread) or in the session agent, which watches them and
/// reports changes, so reading them on every tick asks nothing
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsEndpoints;

impl Endpoint for audio_capture::EndpointVolume {
    fn device_id(&self) -> &str {
        audio_capture::EndpointVolume::device_id(self)
    }

    fn volume(&self) -> Option<f32> {
        audio_capture::EndpointVolume::volume(self).ok()
    }

    fn set_volume(&self, scalar: f32) -> bool {
        audio_capture::EndpointVolume::set_volume(self, scalar).is_ok()
    }

    fn muted(&self) -> Option<bool> {
        audio_capture::EndpointVolume::muted(self).ok()
    }

    fn set_muted(&self, muted: bool) -> bool {
        audio_capture::EndpointVolume::set_muted(self, muted).is_ok()
    }

    fn trigger_osd(&self, dir: win_sys::volume_keys::OsdVolumeDirection) -> bool {
        win_sys::volume_keys::trigger_native_volume_osd(dir).is_ok()
    }
}

impl Endpoint for session_host::volume::OutputVolume {
    fn device_id(&self) -> &str {
        session_host::volume::OutputVolume::device_id(self)
    }

    fn volume(&self) -> Option<f32> {
        session_host::volume::OutputVolume::volume(self)
    }

    fn set_volume(&self, scalar: f32) -> bool {
        session_host::volume::OutputVolume::set_volume(self, scalar)
    }

    fn muted(&self) -> Option<bool> {
        session_host::volume::OutputVolume::muted(self)
    }

    fn set_muted(&self, muted: bool) -> bool {
        session_host::volume::OutputVolume::set_muted(self, muted)
    }

    fn keeps_mute(&self) -> bool {
        session_host::volume::OutputVolume::keeps_mute(self)
    }

    fn trigger_osd(&self, dir: win_sys::volume_keys::OsdVolumeDirection) -> bool {
        win_sys::volume_keys::trigger_native_volume_osd(dir).is_ok()
    }
}

impl EndpointProvider for WindowsEndpoints {
    type Endpoint = session_host::volume::OutputVolume;

    fn default_device(&self) -> Option<String> {
        session_host::volume::default_output()
    }

    fn open(&self, device_id: &str) -> Result<session_host::volume::OutputVolume, String> {
        session_host::volume::open_output_volume(device_id)
    }
}

/// Which output device's volume is synced
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointChoice {
    /// The Windows default output device, followed when it changes
    Default,
    /// This endpoint
    Device(String),
}

impl EndpointChoice {
    /// The device of a stream's volume sync setting, None = no sync. Auto is
    /// the device the audio comes from: the virtual device in virtual device
    /// mode, the chosen output device in output device mode, else the
    /// default output device (in application mode that is
    /// where the volume keys act). The test tone has no Windows volume, and a
    /// recording device has its recording level in the audio already.
    pub fn for_stream(sync: &VolumeSync, source: &SourceRequest) -> Option<EndpointChoice> {
        match (sync, source) {
            (VolumeSync::Off, _)
            | (_, SourceRequest::TestTone | SourceRequest::InputDevice { .. } | SourceRequest::Received) => None,
            (VolumeSync::Device(id), _) if !id.is_empty() => Some(EndpointChoice::Device(id.clone())),
            (VolumeSync::Auto, SourceRequest::VirtualDevice { id, .. } | SourceRequest::OutputDevice { id, .. })
                if !id.is_empty() =>
            {
                Some(EndpointChoice::Device(id.clone()))
            }
            // A "device" profile without a device: the default one, as v1
            _ => Some(EndpointChoice::Default),
        }
    }
}

/// Windows scalar -> AVRCP level (v1: rounded, linear)
pub fn scalar_to_level(scalar: f32) -> u8 {
    (scalar * 127.0 + 0.5).clamp(0.0, 127.0) as u8
}

/// AVRCP level -> Windows scalar
pub fn level_to_scalar(level: u8) -> f32 {
    level.min(127) as f32 / 127.0
}

/// Level as the percentage the Windows slider shows (logs)
pub fn percent(level: u8) -> u32 {
    (level as u32 * 100 + 63) / 127
}

struct Attached<E> {
    endpoint: E,
    /// The device's volume before syncing changed it, given back on stop
    original: Option<f32>,
    /// Timestamp when this endpoint was attached (filters `±1` initial AVRCP
    /// connect quantization echoes from flashing the Volume OSD).
    attached_at: Instant,
    /// Live `IAudioEndpointVolumeCallback` handle (wakes session loop in <1 ms
    /// on Windows taskbar slider drag or native volume/mute keys even when
    /// `OutputMute` is off on an independent virtual playback endpoint).
    _watch: Option<audio_capture::EndpointVolumeWatch>,
    /// Owned local endpoint keeping COM alive alongside `_watch`.
    _watch_ep: Option<audio_capture::EndpointVolume>,
}

/// Pending exact 1:1 AVRCP volume snap after triggering Windows 10's native
/// top-left Volume OSD via `SendInput(VK_VOLUME_UP/DOWN)`.
#[derive(Clone, Copy, Debug)]
struct OsdPendingSnap {
    target_level: u8,
    pre_level: u8,
    fallback_at: Instant,
}

/// Keeps the two volumes equal; call [`tick`](VolumeSyncer::tick) a few
/// times per second while streaming (the session loop's 200 ms tick).
///
/// When the headphones' volume first becomes known, Windows takes it over;
/// after that, whichever side changed is copied to the other. Stopping (or
/// dropping, or `tick(false, ..)`) gives the device its previous volume back.
pub struct VolumeSyncer<P: EndpointProvider = WindowsEndpoints> {
    provider: P,
    choice: EndpointChoice,
    attached: Option<Attached<P::Endpoint>>,
    /// Levels last seen in sync (0..127); None = not in sync yet
    last_windows: Option<u8>,
    last_headphones: Option<u8>,
    /// Last seen hardware AVRCP notification sequence (`Headphones::remote_change_seq`).
    last_remote_seq: u64,
    /// Headphones settling after a Windows change
    hold_until: Option<Instant>,
    /// Pending exact-level snap after synthetic `SendInput` OSD trigger.
    osd_pending_snap: Option<OsdPendingSnap>,
    /// Suppresses `Windows -> headphones` echo while `SndVolSSO` processes our
    /// synthetic OSD keystroke.
    osd_settle_until: Option<Instant>,
    /// Device that could not be opened (logged once, not every tick)
    failed: Option<String>,
    /// Optional real-time waker fired from `IAudioEndpointVolumeCallback::OnNotify`
    on_external_change: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl VolumeSyncer<WindowsEndpoints> {
    /// Syncs with a real output device. COM is initialised by the endpoint
    /// on this thread; keep the syncer on the thread that ticks it.
    pub fn new(choice: EndpointChoice) -> Self {
        VolumeSyncer::with_provider(WindowsEndpoints, choice)
    }

    /// Syncs with a real output device and registers `IAudioEndpointVolumeCallback`
    /// so Windows taskbar slider drags and native volume/mute keys wake the
    /// session loop in <1 ms even when `OutputMute` is disabled (virtual device).
    pub fn new_with_wake(choice: EndpointChoice, on_external_change: Arc<dyn Fn() + Send + Sync>) -> Self {
        let mut s = VolumeSyncer::with_provider(WindowsEndpoints, choice);
        s.on_external_change = Some(on_external_change);
        s
    }
}

impl<P: EndpointProvider> VolumeSyncer<P> {
    pub fn with_provider(provider: P, choice: EndpointChoice) -> Self {
        tracing::debug!("volume sync: on, device {choice:?}");
        VolumeSyncer {
            provider,
            choice,
            attached: None,
            last_windows: None,
            last_headphones: None,
            last_remote_seq: 0,
            hold_until: None,
            osd_pending_snap: None,
            osd_settle_until: None,
            failed: None,
            on_external_change: None,
        }
    }

    /// Returns a shorter wake interval when an exact-level post-OSD snap is
    /// pending (~55 ms), or `None` so the stream loop uses its normal 200 ms tick.
    pub fn next_tick_in(&self, now: Instant) -> Option<Duration> {
        self.osd_pending_snap.map(|snap| snap.fallback_at.saturating_duration_since(now))
    }

    /// The device being synced, once attached
    pub fn device_id(&self) -> Option<&str> {
        self.attached.as_ref().map(|a| a.endpoint.device_id())
    }

    /// One step. `enabled` false stops syncing (the device gets its volume
    /// back); `headphones` is passed per tick because the session replaces
    /// its stack (and with it the headphone side) on a restart.
    pub fn tick(&mut self, enabled: bool, headphones: &dyn Headphones) {
        self.tick_at(enabled, headphones, Instant::now());
    }

    /// Immediately pushes a volume change made in BlueCaster's own tray flyout
    /// slider to both AVRCP and the Windows taskbar speaker slider so both
    /// stay locked in step with zero echo or 1-second hold lag.
    pub fn push_from_app(&mut self, level: u8, headphones: &dyn Headphones) {
        self.push_from_app_at(level, headphones, Instant::now());
    }

    fn push_from_app_at(&mut self, level: u8, headphones: &dyn Headphones, now: Instant) {
        let clamped = level.min(127);
        if !self.attach(now) {
            return;
        }
        self.osd_pending_snap = None;
        self.osd_settle_until = None;
        self.last_remote_seq = headphones.remote_change_seq();
        headphones.request_volume(clamped);
        self.set_windows(clamped);
        self.hold_until = Some(now + HOLD);
    }

    fn tick_at(&mut self, enabled: bool, headphones: &dyn Headphones, now: Instant) {
        if !enabled {
            self.stop();
            return;
        }
        let Some(hp) = headphones.remote_volume() else {
            if self.last_headphones.is_some() {
                tracing::debug!("volume sync: headphone volume unknown now (no absolute volume), waiting for it");
            }
            // No AVRCP volume (yet, or the link dropped): when it comes
            // back, Windows takes over the headphones' volume again
            self.last_windows = None;
            self.last_headphones = None;
            self.osd_pending_snap = None;
            self.osd_settle_until = None;
            return;
        };
        let hp = hp.min(127);
        let remote_seq = headphones.remote_change_seq();
        if !self.attach(now) {
            return;
        }
        let Some(mut windows) = self.read_level() else { return };

        // Complete pending exact-level snap once `SndVolSSO` has applied its
        // ~2% synthetic key step (observed immediately via `OnNotify` wake) OR
        // after the 55 ms fallback deadline, keeping the live Windows 10 OSD
        // bar locked 1:1 with the headphones' exact AVRCP level.
        if let Some(snap) = self.osd_pending_snap
            && (windows != snap.pre_level || now >= snap.fallback_at)
        {
            self.osd_pending_snap = None;
            if hp == snap.target_level {
                self.set_windows(snap.target_level);
                windows = self.last_windows.unwrap_or(snap.target_level);
            }
        }

        let (Some(last_windows), Some(last_headphones)) = (self.last_windows, self.last_headphones) else {
            // Never start a fresh session silent at 0% on both Windows & AVRCP:
            // initialize both to the clean 76% default (while still remembering
            // Windows' pre-session 0% level to restore on disconnect).
            let target = if hp == 0 && windows == 0 {
                let def = crate::service::DEFAULT_INITIAL_VOLUME;
                tracing::info!(
                    "volume sync: both Windows and headphones at 0% on connect -> initializing both to {}%",
                    percent(def)
                );
                headphones.request_volume(def);
                self.hold_until = Some(now + HOLD);
                def
            } else {
                tracing::info!("volume sync: Windows volume {}% -> {}% (headphones)", percent(windows), percent(hp));
                hp
            };
            self.last_remote_seq = remote_seq;
            self.set_windows(target);
            return;
        };
        let osd_settling = self.osd_settle_until.is_some_and(|until| now < until);
        if !osd_settling && windows != last_windows {
            tracing::debug!(
                "volume sync: Windows -> headphones {windows} ({}%), was {last_windows}, headphones at {hp}",
                percent(windows)
            );
            // Volume keys, the flyout or the mixer: the headphones follow
            self.osd_pending_snap = None;
            self.osd_settle_until = None;
            self.last_remote_seq = remote_seq;
            headphones.request_volume(windows);
            self.last_windows = Some(windows);
            self.last_headphones = Some(windows);
            self.hold_until = Some(now + HOLD);
            return;
        }
        if self.hold_until.is_some_and(|until| now < until) {
            self.last_remote_seq = remote_seq;
            if hp != last_headphones {
                tracing::trace!("volume sync: headphones report {hp} while settling, ignored (echo)");
            }
            return;
        }
        if hp != last_headphones {
            let hardware_origin = remote_seq != self.last_remote_seq;
            self.last_remote_seq = remote_seq;
            let attached_at = self.attached.as_ref().map(|a| a.attached_at).unwrap_or(now);
            let is_connect_jitter = now.saturating_duration_since(attached_at) < OSD_CONNECT_JITTER_WINDOW
                && hp.abs_diff(last_headphones) <= 1;
            let is_default = self
                .attached
                .as_ref()
                .is_some_and(|a| self.provider.default_device().as_deref() == Some(a.endpoint.device_id()));
            let not_muted = self.attached.as_ref().is_some_and(|a| !a.endpoint.muted().unwrap_or(false));
            if hardware_origin && !is_connect_jitter && is_default && not_muted {
                let dir = if hp > last_headphones {
                    win_sys::volume_keys::OsdVolumeDirection::Up
                } else {
                    win_sys::volume_keys::OsdVolumeDirection::Down
                };
                tracing::debug!(
                    "volume sync: headphones -> Windows {hp} ({}%) with native OSD ({dir:?}), was {last_headphones}, Windows at {windows}",
                    percent(hp)
                );
                self.set_windows_with_osd(hp, dir, now);
            } else {
                tracing::debug!(
                    "volume sync: headphones -> Windows {hp} ({}%), was {last_headphones}, Windows at {windows}",
                    percent(hp)
                );
                // Silent sync (initial connect jitter, non-default output, muted
                // endpoint, or confirmation settle)
                self.set_windows(hp);
            }
        }
    }

    /// The synced device is muted, and not by this session: `mutes_output`
    /// says the session keeps the default output device muted
    pub fn muted_by_user(&self, mutes_output: bool) -> bool {
        let Some(a) = self.attached.as_ref() else { return false };
        let ours = mutes_output
            && match &self.choice {
                EndpointChoice::Default => true,
                EndpointChoice::Device(id) => self.provider.default_device().as_deref() == Some(id.as_str()),
            };
        !ours && a.endpoint.muted().unwrap_or(false)
    }

    /// Sets mute state directly on the synced Windows endpoint (used when an
    /// independent virtual playback endpoint is active and `OutputMute` is off,
    /// so clicking Mute in BlueCaster's tray updates Windows' speaker icon too).
    pub fn set_endpoint_muted(&mut self, muted: bool) -> bool {
        if !self.attach(Instant::now()) {
            return false;
        }
        self.attached.as_ref().is_some_and(|a| a.endpoint.set_muted(muted))
    }

    /// Stops syncing: the device gets the volume it had before
    pub fn stop(&mut self) {
        self.detach();
    }

    /// Opens the chosen endpoint; with the default device, reopens when the
    /// default changed (the old device gets its volume back)
    fn attach(&mut self, now: Instant) -> bool {
        let id = match &self.choice {
            EndpointChoice::Device(id) => id.clone(),
            EndpointChoice::Default => match self.provider.default_device() {
                Some(id) => id,
                None => {
                    tracing::trace!("volume sync: no default output device");
                    return false;
                }
            },
        };
        if self.attached.as_ref().is_some_and(|a| a.endpoint.device_id() == id) {
            return true;
        }
        tracing::debug!("volume sync: opening {id} (was {:?})", self.attached.as_ref().map(|a| a.endpoint.device_id()));
        self.detach();
        match self.provider.open(&id) {
            Ok(endpoint) => {
                tracing::info!(
                    "volume sync: syncing the headphone volume with the {}",
                    if self.choice == EndpointChoice::Default {
                        "default output device"
                    } else {
                        "selected output device"
                    }
                );
                let (watch_ep, watch) = if let Some(wake) = self.on_external_change.clone() {
                    if let Ok(ep) = audio_capture::EndpointVolume::open(Some(&id)) {
                        let w = ep
                            .watch(move |ev| {
                                if !ev.is_self {
                                    wake();
                                }
                            })
                            .ok();
                        (Some(ep), w)
                    } else {
                        (None, None)
                    }
                } else {
                    (None, None)
                };
                self.attached =
                    Some(Attached { endpoint, original: None, attached_at: now, _watch: watch, _watch_ep: watch_ep });
                self.failed = None;
                true
            }
            Err(e) => {
                if self.failed.as_deref() != Some(id.as_str()) {
                    tracing::warn!("volume sync: cannot open the output device's volume: {e}");
                    self.failed = Some(id);
                }
                false
            }
        }
    }

    fn detach(&mut self) {
        if let Some(a) = self.attached.take()
            && let Some(original) = a.original
            && a.endpoint.restores()
        {
            // Outside streaming the device plays on its own again: give it
            // its previous volume back
            if a.endpoint.set_volume(original) {
                tracing::info!("volume sync: Windows volume restored to {}%", percent(scalar_to_level(original)));
            } else {
                tracing::debug!("volume sync: restoring the Windows volume failed");
            }
        }
        self.last_windows = None;
        self.last_headphones = None;
        self.last_remote_seq = 0;
        self.hold_until = None;
        self.osd_pending_snap = None;
        self.osd_settle_until = None;
    }

    fn read_level(&self) -> Option<u8> {
        self.attached.as_ref()?.endpoint.volume().map(scalar_to_level)
    }

    fn set_windows(&mut self, level: u8) {
        let Some(a) = self.attached.as_mut() else { return };
        if a.original.is_none() {
            a.original = a.endpoint.volume();
            tracing::debug!("volume sync: Windows volume before syncing {:?}", a.original);
        }
        let ok = a.endpoint.set_volume(level_to_scalar(level));
        // What the device actually took (it may have volume steps)
        let taken = a.endpoint.volume().map(scalar_to_level);
        tracing::debug!("volume sync: Windows set to {level}: ok {ok}, took {taken:?}");
        self.last_windows = Some(taken.unwrap_or(level));
        self.last_headphones = Some(level);
    }

    /// Pre-stages Windows' virtual endpoint master volume by `±2%` and sends a
    /// single synthetic `VK_VOLUME_UP` / `VK_VOLUME_DOWN` so Windows 10's
    /// `SndVolSSO` displays & animates the native top-left Volume OSD directly
    /// onto `level`, then schedules an exact 1:1 snap (`osd_pending_snap`) with
    /// zero audible jump (loopback capture is pre-master-volume) and zero echo.
    fn set_windows_with_osd(&mut self, level: u8, dir: win_sys::volume_keys::OsdVolumeDirection, now: Instant) {
        let Some(a) = self.attached.as_mut() else { return };
        if a.original.is_none() {
            a.original = a.endpoint.volume();
            tracing::debug!("volume sync: Windows volume before syncing {:?}", a.original);
        }
        let pre_scalar = win_sys::volume_keys::osd_prestage_scalar(level_to_scalar(level), dir);
        let _ = a.endpoint.set_volume(pre_scalar);
        let pre_level = a.endpoint.volume().map(scalar_to_level).unwrap_or_else(|| scalar_to_level(pre_scalar));
        if a.endpoint.trigger_osd(dir) {
            self.last_windows = Some(level);
            self.last_headphones = Some(level);
            self.osd_pending_snap =
                Some(OsdPendingSnap { target_level: level, pre_level, fallback_at: now + OSD_SNAP_FALLBACK });
            self.osd_settle_until = Some(now + OSD_ECHO_GUARD);
        } else {
            // Simulated endpoint or SendInput blocked (e.g. lock screen): apply exact volume directly
            self.set_windows(level);
        }
    }
}

impl<P: EndpointProvider> Drop for VolumeSyncer<P> {
    fn drop(&mut self) {
        self.stop();
    }
}

/// The endpoint ID of the simulated Windows volume
pub const SIMULATED_DEVICE: &str = "simulated";

/// Test only: one simulated output device, the default one, whose volume
/// (0..127) lives in memory; the real Windows volume is never touched. Clones
/// share the volume.
#[derive(Debug, Clone, Default)]
pub struct SimulatedEndpoints {
    level: Rc<Cell<u8>>,
}

impl SimulatedEndpoints {
    pub fn new(level: u8) -> SimulatedEndpoints {
        SimulatedEndpoints { level: Rc::new(Cell::new(level.min(127))) }
    }

    /// The simulated Windows volume (0..127)
    pub fn level(&self) -> u8 {
        self.level.get()
    }

    /// A change made "in Windows" (the volume keys)
    pub fn set_level(&self, level: u8) {
        self.level.set(level.min(127));
    }
}

/// The simulated device's volume ([`SimulatedEndpoints`])
#[derive(Debug)]
pub struct SimulatedEndpoint {
    level: Rc<Cell<u8>>,
}

impl Endpoint for SimulatedEndpoint {
    fn device_id(&self) -> &str {
        SIMULATED_DEVICE
    }

    fn volume(&self) -> Option<f32> {
        Some(level_to_scalar(self.level.get()))
    }

    fn set_volume(&self, scalar: f32) -> bool {
        let level = scalar_to_level(scalar);
        self.level.set(level);
        // The emulator tests read these lines (tools/emu/le_audio_tests/vcp.py)
        tracing::info!("VCP test: simulated Windows volume set to {level}/127 (by VolumeSync)");
        true
    }

    fn restores(&self) -> bool {
        false
    }
}

impl EndpointProvider for SimulatedEndpoints {
    type Endpoint = SimulatedEndpoint;

    fn default_device(&self) -> Option<String> {
        Some(SIMULATED_DEVICE.into())
    }

    fn open(&self, device_id: &str) -> Result<SimulatedEndpoint, String> {
        if device_id == SIMULATED_DEVICE {
            Ok(SimulatedEndpoint { level: self.level.clone() })
        } else {
            Err(format!("no simulated device {device_id}"))
        }
    }
}

/// Test only (`--cli --le-audio --le-sim-volume <spec>`, v1
/// le_audio::vcp::SimulatedWindowsVolume): VolumeSync with the headset
/// against a simulated Windows volume that starts at `spec.start` and
/// changes to each step's level at its time after the first tick (the
/// volume keys), so the emulator tests exercise the real sync logic.
pub struct SimulatedWindowsVolume {
    spec: SimVolumeSpec,
    endpoints: SimulatedEndpoints,
    syncer: Option<VolumeSyncer<SimulatedEndpoints>>,
    started: Option<Instant>,
    next: usize,
}

impl SimulatedWindowsVolume {
    pub fn new(spec: SimVolumeSpec) -> SimulatedWindowsVolume {
        let endpoints = SimulatedEndpoints::new(spec.start);
        SimulatedWindowsVolume { spec, endpoints, syncer: None, started: None, next: 0 }
    }

    /// From `--le-sim-volume "<level>[,<seconds>:<level>...]"`; None if
    /// malformed
    pub fn parse(spec: &str) -> Option<SimulatedWindowsVolume> {
        SimVolumeSpec::parse(spec).map(SimulatedWindowsVolume::new)
    }

    /// The simulated Windows volume now (0..127)
    pub fn level(&self) -> u8 {
        self.endpoints.level()
    }

    /// Call every 100-200 ms while streaming; the first call starts it
    pub fn tick(&mut self, headphones: &dyn Headphones) {
        self.tick_at(headphones, Instant::now());
    }

    fn tick_at(&mut self, headphones: &dyn Headphones, now: Instant) {
        let level = self.endpoints.level();
        let started = *self.started.get_or_insert_with(|| {
            tracing::info!("VCP test: simulated Windows volume {level}/127 (the real Windows volume is not used)");
            now
        });
        let elapsed = now.saturating_duration_since(started).as_millis();
        while let Some(&(at_ms, level)) = self.spec.steps.get(self.next) {
            if elapsed < u128::from(at_ms) {
                break;
            }
            self.endpoints.set_level(level);
            tracing::info!("VCP test: simulated Windows volume changed to {}/127 (volume keys)", level.min(127));
            self.next += 1;
        }
        let endpoints = &self.endpoints;
        let syncer =
            self.syncer.get_or_insert_with(|| VolumeSyncer::with_provider(endpoints.clone(), EndpointChoice::Default));
        syncer.tick_at(true, headphones, now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::HashMap;
    use std::rc::Rc;

    /// Output devices: volume scalar and mute per ID, and the default
    #[derive(Default)]
    struct Devices {
        volume: RefCell<HashMap<String, f32>>,
        muted: RefCell<HashMap<String, bool>>,
        default: RefCell<Option<String>>,
        /// Volume steps the device snaps to (0 = continuous)
        steps: Cell<u32>,
        opens: Cell<u32>,
        /// When true, `FakeEndpoint::trigger_osd` records OSD directions and
        /// simulates `SndVolSSO`'s ~2% Shell step (snapped to even percentages).
        simulate_osd: Cell<bool>,
        osd_events: RefCell<Vec<win_sys::volume_keys::OsdVolumeDirection>>,
    }

    impl Devices {
        fn with(ids: &[(&str, f32)]) -> Rc<Devices> {
            let d = Rc::new(Devices::default());
            for (id, v) in ids {
                d.volume.borrow_mut().insert(id.to_string(), *v);
                d.muted.borrow_mut().insert(id.to_string(), false);
            }
            *d.default.borrow_mut() = ids.first().map(|(id, _)| id.to_string());
            d
        }
        fn level(&self, id: &str) -> u8 {
            scalar_to_level(self.volume.borrow()[id])
        }
        fn set_level(&self, id: &str, level: u8) {
            self.volume.borrow_mut().insert(id.into(), level_to_scalar(level));
        }
    }

    struct FakeEndpoint {
        id: String,
        devices: Rc<Devices>,
    }

    impl Endpoint for FakeEndpoint {
        fn device_id(&self) -> &str {
            &self.id
        }
        fn volume(&self) -> Option<f32> {
            self.devices.volume.borrow().get(&self.id).copied()
        }
        fn set_volume(&self, scalar: f32) -> bool {
            let steps = self.devices.steps.get();
            let v = if steps > 0 { (scalar * steps as f32).round() / steps as f32 } else { scalar };
            self.devices.volume.borrow_mut().insert(self.id.clone(), v.clamp(0.0, 1.0));
            true
        }
        fn muted(&self) -> Option<bool> {
            self.devices.muted.borrow().get(&self.id).copied()
        }
        fn trigger_osd(&self, dir: win_sys::volume_keys::OsdVolumeDirection) -> bool {
            if !self.devices.simulate_osd.get() {
                return false;
            }
            self.devices.osd_events.borrow_mut().push(dir);
            true
        }
    }

    struct FakeProvider(Rc<Devices>);

    impl EndpointProvider for FakeProvider {
        type Endpoint = FakeEndpoint;
        fn default_device(&self) -> Option<String> {
            self.0.default.borrow().clone()
        }
        fn open(&self, id: &str) -> Result<FakeEndpoint, String> {
            if !self.0.volume.borrow().contains_key(id) {
                return Err(format!("no device {id}"));
            }
            self.0.opens.set(self.0.opens.get() + 1);
            Ok(FakeEndpoint { id: id.into(), devices: self.0.clone() })
        }
    }

    /// Headphones that take a requested volume when told to (AVRCP
    /// confirmation), so tests can model the delay
    #[derive(Default)]
    struct FakeHeadphones {
        volume: Cell<Option<u8>>,
        remote_seq: Cell<u64>,
        requests: RefCell<Vec<u8>>,
    }

    impl FakeHeadphones {
        fn at(v: u8) -> FakeHeadphones {
            FakeHeadphones { volume: Cell::new(Some(v)), remote_seq: Cell::new(0), requests: RefCell::default() }
        }
        /// Simulates a physical hardware button/touch volume change on the headphones/speaker.
        fn hardware_change(&self, v: u8) {
            self.volume.set(Some(v));
            self.remote_seq.set(self.remote_seq.get() + 1);
        }
        fn confirm(&self) {
            if let Some(&v) = self.requests.borrow().last() {
                self.volume.set(Some(v));
            }
        }
    }

    impl Headphones for FakeHeadphones {
        fn remote_volume(&self) -> Option<u8> {
            self.volume.get()
        }
        fn request_volume(&self, v: u8) {
            self.requests.borrow_mut().push(v);
        }
        fn remote_change_seq(&self) -> u64 {
            self.remote_seq.get()
        }
    }

    fn syncer(devices: &Rc<Devices>, choice: EndpointChoice) -> VolumeSyncer<FakeProvider> {
        VolumeSyncer::with_provider(FakeProvider(devices.clone()), choice)
    }

    #[test]
    fn mapping_round_trips() {
        for level in 0..=127u8 {
            assert_eq!(scalar_to_level(level_to_scalar(level)), level);
        }
        assert_eq!(scalar_to_level(-0.5), 0);
        assert_eq!(scalar_to_level(1.5), 127);
        assert_eq!(scalar_to_level(0.5), 64);
        assert_eq!(percent(127), 100);
        assert_eq!(percent(64), 50);
        assert_eq!(percent(0), 0);
    }

    #[test]
    fn a_mute_counts_unless_the_session_keeps_the_output_muted() {
        let d = Devices::with(&[("spk", 0.8), ("cable", 0.5)]);
        let hp = FakeHeadphones::at(40);
        let mut s = syncer(&d, EndpointChoice::Default);
        assert!(!s.muted_by_user(false), "not attached yet");
        s.tick_at(true, &hp, Instant::now());
        assert!(!s.muted_by_user(false));
        d.muted.borrow_mut().insert("spk".into(), true);
        assert!(s.muted_by_user(false));
        // The session's own mute of the default output is no sign
        assert!(!s.muted_by_user(true));
        // Another device than the default one: its mute is the user's
        let mut other = syncer(&d, EndpointChoice::Device("cable".into()));
        other.tick_at(true, &hp, Instant::now());
        d.muted.borrow_mut().insert("cable".into(), true);
        assert!(other.muted_by_user(true));
    }

    #[test]
    fn windows_takes_the_headphones_volume_first() {
        let d = Devices::with(&[("spk", 0.8)]);
        let hp = FakeHeadphones::at(40);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        assert_eq!(d.level("spk"), 40);
        assert!(hp.requests.borrow().is_empty());
        assert_eq!(s.device_id(), Some("spk"));
    }

    #[test]
    fn nothing_before_avrcp_volume_is_known() {
        let d = Devices::with(&[("spk", 0.8)]);
        let hp = FakeHeadphones::default();
        let mut s = syncer(&d, EndpointChoice::Default);
        s.tick_at(true, &hp, Instant::now());
        assert_eq!(d.level("spk"), scalar_to_level(0.8));
        assert_eq!(d.opens.get(), 0);
    }

    #[test]
    fn windows_change_goes_to_the_headphones_with_echo_suppression() {
        let d = Devices::with(&[("spk", 0.5)]);
        let hp = FakeHeadphones::at(64);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);

        // Volume key: Windows 64 -> 80
        d.set_level("spk", 80);
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        assert_eq!(*hp.requests.borrow(), vec![80]);

        // The headphones still report the old value for a moment: not a
        // change made on the headphones, Windows keeps 80
        s.tick_at(true, &hp, t0 + Duration::from_millis(400));
        s.tick_at(true, &hp, t0 + Duration::from_millis(1100));
        assert_eq!(d.level("spk"), 80);

        // Confirmed: nothing more to do, no echo back to the headphones
        hp.confirm();
        s.tick_at(true, &hp, t0 + Duration::from_millis(1400));
        s.tick_at(true, &hp, t0 + Duration::from_millis(1600));
        assert_eq!(d.level("spk"), 80);
        assert_eq!(*hp.requests.borrow(), vec![80]);
    }

    #[test]
    fn headphone_change_goes_to_windows() {
        let d = Devices::with(&[("spk", 0.5)]);
        let hp = FakeHeadphones::at(64);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);

        // Button on the headphones
        hp.volume.set(Some(30));
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        assert_eq!(d.level("spk"), 30);
        // No echo: Windows moved because of us, the headphones are not asked
        s.tick_at(true, &hp, t0 + Duration::from_millis(400));
        assert!(hp.requests.borrow().is_empty());
    }

    #[test]
    fn headphone_change_after_the_hold_is_taken() {
        let d = Devices::with(&[("spk", 0.5)]);
        let hp = FakeHeadphones::at(64);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        d.set_level("spk", 70);
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        hp.confirm();
        // Within the hold a headphone change waits ...
        hp.volume.set(Some(20));
        s.tick_at(true, &hp, t0 + Duration::from_millis(600));
        assert_eq!(d.level("spk"), 70);
        // ... and is applied after it
        s.tick_at(true, &hp, t0 + Duration::from_millis(1300));
        assert_eq!(d.level("spk"), 20);
    }

    #[test]
    fn device_volume_steps_do_not_echo() {
        let d = Devices::with(&[("spk", 0.5)]);
        d.steps.set(10); // 10% steps: 33 cannot be set exactly
        let hp = FakeHeadphones::at(33);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        let taken = d.level("spk");
        assert_ne!(taken, 33);
        // What the device took is the reference: no request goes out
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        assert!(hp.requests.borrow().is_empty());
    }

    #[test]
    fn mute_is_left_alone() {
        let d = Devices::with(&[("spk", 0.5)]);
        let hp = FakeHeadphones::at(64);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        // Muting the PC keeps its speakers silent; the headphones play on
        d.muted.borrow_mut().insert("spk".into(), true);
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        assert!(hp.requests.borrow().is_empty());
        // Headphones at 0 set the level to 0 but do not mute Windows
        hp.volume.set(Some(0));
        s.tick_at(true, &hp, t0 + Duration::from_millis(400));
        assert_eq!(d.level("spk"), 0);
        d.muted.borrow_mut().insert("spk".into(), false);
        s.tick_at(true, &hp, t0 + Duration::from_millis(600));
        assert!(!d.muted.borrow()["spk"]);
        assert_eq!(d.level("spk"), 0);
        s.stop();
        assert!(!d.muted.borrow()["spk"]);
    }

    #[test]
    fn stop_restores_the_original_volume() {
        let d = Devices::with(&[("spk", 0.75)]);
        let hp = FakeHeadphones::at(20);
        let mut s = syncer(&d, EndpointChoice::Default);
        s.tick_at(true, &hp, Instant::now());
        assert_eq!(d.level("spk"), 20);
        s.tick_at(false, &hp, Instant::now());
        assert_eq!(d.volume.borrow()["spk"], 0.75);
        // Dropping also restores
        let mut s = syncer(&d, EndpointChoice::Default);
        s.tick_at(true, &hp, Instant::now());
        drop(s);
        assert_eq!(d.volume.borrow()["spk"], 0.75);
    }

    #[test]
    fn link_drop_resyncs_from_the_headphones() {
        let d = Devices::with(&[("spk", 0.5)]);
        let hp = FakeHeadphones::at(64);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        hp.volume.set(None);
        d.set_level("spk", 100); // changed while the link was down
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        hp.volume.set(Some(50));
        s.tick_at(true, &hp, t0 + Duration::from_millis(400));
        // The headphones' volume wins after the link is back
        assert_eq!(d.level("spk"), 50);
        assert!(hp.requests.borrow().is_empty());
    }

    #[test]
    fn follows_the_default_device() {
        let d = Devices::with(&[("spk", 0.9), ("usb", 0.6)]);
        let hp = FakeHeadphones::at(40);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        assert_eq!(d.level("spk"), 40);

        // The default changes: the old device gets its volume back and the
        // new one takes the headphones' volume
        *d.default.borrow_mut() = Some("usb".into());
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        assert_eq!(d.volume.borrow()["spk"], 0.9);
        assert_eq!(d.level("usb"), 40);
        assert_eq!(s.device_id(), Some("usb"));
        assert!(hp.requests.borrow().is_empty());
        s.stop();
        assert_eq!(d.volume.borrow()["usb"], 0.6);
    }

    #[test]
    fn fixed_device_ignores_the_default() {
        let d = Devices::with(&[("spk", 0.9), ("cable", 0.6)]);
        let hp = FakeHeadphones::at(40);
        let mut s = syncer(&d, EndpointChoice::Device("cable".into()));
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        *d.default.borrow_mut() = Some("cable".into());
        *d.default.borrow_mut() = Some("spk".into());
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        assert_eq!(d.level("cable"), 40);
        assert_eq!(d.level("spk"), scalar_to_level(0.9));
        assert_eq!(d.opens.get(), 1);
    }

    #[test]
    fn missing_device_is_retried_quietly() {
        let d = Devices::with(&[("spk", 0.5)]);
        let hp = FakeHeadphones::at(40);
        let mut s = syncer(&d, EndpointChoice::Device("gone".into()));
        s.tick_at(true, &hp, Instant::now());
        s.tick_at(true, &hp, Instant::now());
        assert_eq!(s.device_id(), None);
        d.volume.borrow_mut().insert("gone".into(), 1.0);
        s.tick_at(true, &hp, Instant::now());
        assert_eq!(d.level("gone"), 40);
    }

    #[test]
    fn simulated_volume_takes_the_headset_volume_then_follows_its_steps() {
        // --le-sim-volume 64,3:90 against a headset at 50/127 (VCP 100/255)
        let spec = SimVolumeSpec { start: 64, steps: vec![(3000, 90)] };
        let mut sim = SimulatedWindowsVolume::new(spec);
        let hp = FakeHeadphones::at(50);
        let t0 = Instant::now();
        sim.tick_at(&hp, t0);
        // Windows takes the headset's volume over, nothing is written
        assert_eq!(sim.level(), 50);
        assert!(hp.requests.borrow().is_empty());
        sim.tick_at(&hp, t0 + Duration::from_millis(2900));
        assert!(hp.requests.borrow().is_empty());
        // The volume keys at 3 s: the headset follows
        sim.tick_at(&hp, t0 + Duration::from_millis(3000));
        assert_eq!(sim.level(), 90);
        assert_eq!(*hp.requests.borrow(), vec![90]);
        hp.confirm();
        sim.tick_at(&hp, t0 + Duration::from_millis(4500));
        assert_eq!(*hp.requests.borrow(), vec![90]);
        // A button on the headset: the simulated Windows volume follows
        hp.volume.set(Some(100));
        sim.tick_at(&hp, t0 + Duration::from_millis(4700));
        assert_eq!(sim.level(), 100);
        assert_eq!(*hp.requests.borrow(), vec![90]);
    }

    #[test]
    fn simulated_volume_from_the_command_line() {
        // As the emulator cases give it
        let sim = SimulatedWindowsVolume::parse("64,3:90").unwrap();
        assert_eq!(sim.level(), 64);
        assert_eq!(sim.spec.steps, [(3000, 90)]);
        assert!(SimulatedWindowsVolume::parse("64").is_some());
        assert!(SimulatedWindowsVolume::parse("200").is_none());
        assert!(SimulatedWindowsVolume::parse("64,x").is_none());
    }

    #[test]
    fn simulated_volume_waits_for_the_headset_volume() {
        let mut sim = SimulatedWindowsVolume::new(SimVolumeSpec { start: 64, steps: Vec::new() });
        let hp = FakeHeadphones::default();
        sim.tick_at(&hp, Instant::now());
        assert_eq!(sim.level(), 64);
        hp.volume.set(Some(20));
        sim.tick_at(&hp, Instant::now());
        assert_eq!(sim.level(), 20);
        assert!(hp.requests.borrow().is_empty());
    }

    #[test]
    fn simulated_endpoints_are_not_restored() {
        let sim = SimulatedEndpoints::new(64);
        assert_eq!(sim.default_device().as_deref(), Some(SIMULATED_DEVICE));
        assert!(sim.open("other").is_err());
        let hp = FakeHeadphones::at(30);
        let mut s = VolumeSyncer::with_provider(sim.clone(), EndpointChoice::Default);
        s.tick_at(true, &hp, Instant::now());
        assert_eq!(sim.level(), 30);
        s.stop();
        assert_eq!(sim.level(), 30);
    }

    #[test]
    fn choice_for_stream() {
        let virt = SourceRequest::VirtualDevice { id: "cable".into(), name: "CABLE".into(), auto_switch: true };
        let app = SourceRequest::Application { exe: "x.exe".into() };
        assert_eq!(EndpointChoice::for_stream(&VolumeSync::Off, &SourceRequest::SystemLoopback), None);
        assert_eq!(EndpointChoice::for_stream(&VolumeSync::Auto, &SourceRequest::TestTone), None);
        assert_eq!(
            EndpointChoice::for_stream(&VolumeSync::Auto, &SourceRequest::SystemLoopback),
            Some(EndpointChoice::Default)
        );
        assert_eq!(EndpointChoice::for_stream(&VolumeSync::Auto, &app), Some(EndpointChoice::Default));
        let output =
            SourceRequest::OutputDevice { id: "{speakers}".into(), name: "Speakers".into(), auto_switch: true };
        assert_eq!(
            EndpointChoice::for_stream(&VolumeSync::Auto, &output),
            Some(EndpointChoice::Device("{speakers}".into()))
        );
        assert_eq!(EndpointChoice::for_stream(&VolumeSync::Auto, &virt), Some(EndpointChoice::Device("cable".into())));
        assert_eq!(
            EndpointChoice::for_stream(&VolumeSync::Device("spk".into()), &virt),
            Some(EndpointChoice::Device("spk".into()))
        );
        assert_eq!(EndpointChoice::for_stream(&VolumeSync::Device(String::new()), &app), Some(EndpointChoice::Default));
    }

    #[test]
    fn both_zero_on_connect_initializes_to_default_and_restores_zero_on_stop() {
        let d = Devices::with(&[("spk", 0.0)]);
        let hp = FakeHeadphones::at(0);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        assert_eq!(d.level("spk"), crate::service::DEFAULT_INITIAL_VOLUME);
        assert_eq!(*hp.requests.borrow(), vec![crate::service::DEFAULT_INITIAL_VOLUME]);
        // Disconnecting restores the user's pre-session 0% Windows speaker volume
        s.stop();
        assert_eq!(d.level("spk"), 0);
    }

    #[test]
    fn push_from_app_updates_windows_and_headphones_immediately_without_echo() {
        let d = Devices::with(&[("spk", 0.0)]);
        let hp = FakeHeadphones::at(96);
        let mut s = syncer(&d, EndpointChoice::Default);
        let t0 = Instant::now();
        s.tick_at(true, &hp, t0);
        assert_eq!(d.level("spk"), 96);

        // User drags BlueCaster's tray slider to 64 immediately after a Windows change
        d.set_level("spk", 100);
        s.tick_at(true, &hp, t0 + Duration::from_millis(50));
        assert_eq!(*hp.requests.borrow(), vec![100]);

        s.push_from_app_at(64, &hp, t0 + Duration::from_millis(100));
        assert_eq!(d.level("spk"), 64);
        assert_eq!(*hp.requests.borrow(), vec![100, 64]);

        // Echoes within HOLD do not bounce Windows back to 100
        s.tick_at(true, &hp, t0 + Duration::from_millis(200));
        assert_eq!(d.level("spk"), 64);
        assert_eq!(*hp.requests.borrow(), vec![100, 64]);

        // Pre-session Windows volume (0%) still restored on stop
        s.stop();
        assert_eq!(d.level("spk"), 0);
    }

    #[test]
    fn hardware_avrcp_volume_triggers_native_osd_with_exact_snap_and_zero_echo() {
        use win_sys::volume_keys::OsdVolumeDirection;

        let d = Devices::with(&[("virt", 0.44)]);
        d.simulate_osd.set(true);
        let hp = FakeHeadphones::at(31);
        let mut s = syncer(&d, EndpointChoice::Device("virt".into()));
        let t0 = Instant::now();

        // 1. Initial connect sync NEVER flashes OSD
        s.tick_at(true, &hp, t0);
        assert_eq!(d.level("virt"), 31);
        assert!(d.osd_events.borrow().is_empty());

        // 2. Early +560 ms ±1 connect quantization echo (31 -> 32) syncs silently (no phantom OSD)
        hp.hardware_change(32);
        s.tick_at(true, &hp, t0 + Duration::from_millis(560));
        assert_eq!(d.level("virt"), 32);
        assert!(d.osd_events.borrow().is_empty());

        // 3. Real hardware button press UP on Marshall Emberton II (32 -> 40, +6%):
        //    pre-stages ~2% below target, fires OsdVolumeDirection::Up, snaps 1:1 with zero echo!
        hp.hardware_change(40);
        let t1 = t0 + Duration::from_secs(3);
        s.tick_at(true, &hp, t1);
        assert_eq!(*d.osd_events.borrow(), vec![OsdVolumeDirection::Up]);
        assert!(s.next_tick_in(t1).is_some(), "schedules fast snap wake");
        // SndVolSSO processes synthetic VK_VOLUME_UP 10 ms later and lands on even 30% (38/127)
        d.set_level("virt", 38);
        s.tick_at(true, &hp, t1 + Duration::from_millis(10));
        assert_eq!(d.level("virt"), 40, "immediately snaps live OSD bar to exact 1:1 AVRCP level");
        assert!(hp.requests.borrow().is_empty(), "SndVolSSO write must NEVER echo back to headphones");
        // After echo guard expires, no drift or echo occurs
        s.tick_at(true, &hp, t1 + Duration::from_millis(200));
        assert_eq!(d.level("virt"), 40);
        assert!(hp.requests.borrow().is_empty());

        // 4. Hardware button press DOWN (40 -> 32) when SendInput doesn't move Windows:
        //    fallback snap at 55 ms still guarantees exact 1:1 level 32!
        hp.hardware_change(32);
        let t2 = t0 + Duration::from_secs(5);
        s.tick_at(true, &hp, t2);
        assert_eq!(*d.osd_events.borrow(), vec![OsdVolumeDirection::Up, OsdVolumeDirection::Down]);
        s.tick_at(true, &hp, t2 + Duration::from_millis(60));
        assert_eq!(d.level("virt"), 32);
        assert!(hp.requests.borrow().is_empty());

        // 5. Confirmation-only quantization settle (no remote_change_seq bump) does NOT flash OSD
        hp.volume.set(Some(30));
        s.tick_at(true, &hp, t0 + Duration::from_secs(7));
        assert_eq!(d.level("virt"), 30);
        assert_eq!(d.osd_events.borrow().len(), 2, "SetAbsoluteVolume confirmation must never trigger OSD");
    }
}
