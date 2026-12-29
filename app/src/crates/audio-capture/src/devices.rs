//! Render and capture devices: the lists (with v1's virtual device heuristic), the
//! default device, its mix rate and format, switching the default
//! (IPolicyConfig) and the endpoint volume primitives of volume sync.
//!
//! Every function initialises COM on the calling thread for its own
//! duration (MTA, or whatever apartment the thread already has).

use wasapi::{DeviceEnumerator, Direction};
use win_sys::audio_policy::{self, ComApartment, EndpointHints};
pub use win_sys::audio_policy::{
    AudioHygieneStatus, HiFiPolicyReport, RenderEndpointSummary, SHARED_LIMITER_HEADROOM_SCALAR,
    STANDBY_VIRTUAL_ENDPOINT_NAME, VB_CABLE_TARGET_LATENCY_SAMPLES, VB_CABLE_TARGET_SR, VIRTUAL_ADAPTER_BRAND,
    configure_vb_cable_low_latency, format_dynamic_endpoint_name, read_vb_cable_latency_config,
};

use crate::CaptureError;

/// E_NOTFOUND (HRESULT_FROM_WIN32(ERROR_NOT_FOUND)): no such endpoint, or
/// no default one
const E_NOTFOUND: u32 = 0x8007_0490;
/// E_INVALIDARG: what GetDevice returns for an ID that is not an endpoint
/// ID at all (a stale or mangled setting)
const E_INVALIDARG: u32 = 0x8007_0057;

fn not_found(code: i32) -> bool {
    matches!(code as u32, E_NOTFOUND | E_INVALIDARG)
}

fn com() -> Result<ComApartment, CaptureError> {
    ComApartment::init_mta().map_err(|e| CaptureError::windows("CoInitializeEx", e.code().0, e.message()))
}

/// An active render endpoint
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeviceInfo {
    /// WASAPI endpoint ID (IMMDevice::GetId)
    pub id: String,
    /// Friendly name, e.g. "Speakers (Realtek(R) Audio)"
    pub name: String,
    /// The endpoint's own name without the adapter's, e.g. "Speakers"
    /// (PKEY_Device_DeviceDesc); None when Windows has none
    pub short_name: Option<String>,
    /// The adapter's name, e.g. "VB-Audio Hi-Fi Cable"
    /// (PKEY_DeviceInterface_FriendlyName); None when Windows has none
    pub adapter_name: Option<String>,
    /// The default output device (Console role)
    pub is_default: bool,
    /// Looks like a virtual device (VB-Cable, VoiceMeeter, ...): v1's
    /// heuristic, used to suggest devices for virtual device mode
    pub is_virtual: bool,
    /// A monitor's or TV's audio (HDMI, DisplayPort)
    pub is_display: bool,
    /// The capture endpoint paired with a virtual device ("CABLE Output"
    /// for a cable's "CABLE Input"), by name: where apps record what is
    /// rendered to it. None for other devices
    pub capture_name: Option<String>,
    /// The sample rate Windows runs that recording side at
    pub capture_rate: Option<u32>,
    /// That recording side is Windows' default input (Console role)
    pub capture_is_default: bool,
}

/// Active render endpoints, in Windows' order
pub fn render_devices() -> Result<Vec<DeviceInfo>, CaptureError> {
    let _com = com()?;
    let enumerator = DeviceEnumerator::new().map_err(|e| CaptureError::from_wasapi("device enumerator", e))?;
    let default_id = enumerator.get_default_device(&Direction::Render).and_then(|d| d.get_id()).ok();
    let collection = enumerator
        .get_device_collection(&Direction::Render)
        .map_err(|e| CaptureError::from_wasapi("EnumAudioEndpoints", e))?;
    let mut out = Vec::new();
    for device in &collection {
        let Ok(device) = device else { continue };
        let Ok(id) = device.get_id() else { continue };
        let name = device.get_friendlyname().unwrap_or_default();
        let short_name = device.get_description().ok().filter(|s| !s.trim().is_empty());
        let adapter_name = device.get_interface_friendlyname().ok().filter(|s| !s.trim().is_empty());
        let hints = audio_policy::endpoint_hints(&id).unwrap_or_default();
        out.push(DeviceInfo {
            is_default: default_id.as_deref() == Some(id.as_str()),
            is_virtual: is_virtual_device(&name, &hints),
            is_display: hints.form_factor == Some(DISPLAY_FORM_FACTOR),
            id,
            name,
            short_name,
            adapter_name,
            capture_name: None,
            capture_rate: None,
            capture_is_default: false,
        });
    }
    let ids: Vec<String> = out.iter().map(|d| d.id.clone()).collect();
    match audio_policy::paired_capture_sides(&ids) {
        // Only a virtual device's recording side is what is rendered to it:
        // a headset's or a sound card's is its own microphone, line in or
        // stereo mix (issue #86: a headset listed as "Microphone (...)")
        Ok(sides) => out.iter_mut().zip(sides).filter(|(d, _)| d.is_virtual).for_each(|(d, side)| {
            let side = side.unwrap_or_default();
            d.capture_name = side.name;
            d.capture_rate = side.rate;
            d.capture_is_default = side.is_default;
        }),
        Err(e) => tracing::debug!("audio devices: capture sides not read: HRESULT 0x{:08x}", e.code().0 as u32),
    }
    if tracing::enabled!(tracing::Level::DEBUG) {
        tracing::debug!("audio devices: {} active render endpoints, default {default_id:?}", out.len());
        for d in &out {
            tracing::debug!(
                "audio devices: \"{}\" id {}{}{}{}",
                d.name,
                d.id,
                if d.is_default { " (default)" } else { "" },
                if d.is_virtual {
                    " (virtual)"
                } else if d.is_display {
                    " (display)"
                } else {
                    ""
                },
                d.capture_name.as_deref().map(|c| format!(" (records as \"{c}\")")).unwrap_or_default()
            );
        }
    }
    Ok(out)
}

/// Active capture endpoints (microphones, line in, the recording sides of
/// cables), in Windows' order. `is_default`: the default recording device
/// (Console role); `is_virtual` and `is_display` as for render devices;
/// no capture side of their own.
pub fn capture_devices() -> Result<Vec<DeviceInfo>, CaptureError> {
    let _com = com()?;
    let enumerator = DeviceEnumerator::new().map_err(|e| CaptureError::from_wasapi("device enumerator", e))?;
    let default_id = enumerator.get_default_device(&Direction::Capture).and_then(|d| d.get_id()).ok();
    let collection = enumerator
        .get_device_collection(&Direction::Capture)
        .map_err(|e| CaptureError::from_wasapi("EnumAudioEndpoints", e))?;
    let mut out = Vec::new();
    for device in &collection {
        let Ok(device) = device else { continue };
        let Ok(id) = device.get_id() else { continue };
        let name = device.get_friendlyname().unwrap_or_default();
        let hints = audio_policy::endpoint_hints(&id).unwrap_or_default();
        out.push(DeviceInfo {
            is_default: default_id.as_deref() == Some(id.as_str()),
            is_virtual: is_virtual_device(&name, &hints),
            is_display: hints.form_factor == Some(DISPLAY_FORM_FACTOR),
            short_name: device.get_description().ok().filter(|s| !s.trim().is_empty()),
            adapter_name: device.get_interface_friendlyname().ok().filter(|s| !s.trim().is_empty()),
            id,
            name,
            capture_name: None,
            capture_rate: None,
            capture_is_default: false,
        });
    }
    tracing::debug!("audio devices: {} active capture endpoints, default {default_id:?}", out.len());
    Ok(out)
}

/// ID of the default render device (Console role), if there is one
pub fn default_render_device() -> Option<String> {
    let _com = com().ok()?;
    DeviceEnumerator::new().and_then(|e| e.get_default_device(&Direction::Render)).and_then(|d| d.get_id()).ok()
}

/// Make `id` the default output device (Console and Multimedia roles, as v1
/// does), through the undocumented IPolicyConfig interface. Changes the
/// user's system setting: the caller restores the previous default.
pub fn set_default_render_device(id: &str) -> Result<(), CaptureError> {
    if id.is_empty() {
        return Err(CaptureError::DeviceNotFound(String::new()));
    }
    let _com = com()?;
    tracing::debug!("audio devices: setting default render endpoint to {id}");
    audio_policy::set_default_endpoint(id).map_err(|e| {
        tracing::debug!("audio devices: SetDefaultEndpoint({id}) failed: HRESULT 0x{:08x}", e.code().0 as u32);
        if not_found(e.code().0) {
            CaptureError::DeviceNotFound(id.to_owned())
        } else {
            CaptureError::windows("SetDefaultEndpoint", e.code().0, e.message())
        }
    })
}

/// All render endpoints in both Active and Disabled states so hidden virtual
/// endpoints (`CABLE In 16ch`, permanently hidden `CABLE Input`) can still be
/// discovered and managed cleanly.
pub fn all_render_endpoints() -> Result<Vec<RenderEndpointSummary>, CaptureError> {
    let _com = com()?;
    audio_policy::all_render_endpoints()
        .map_err(|e| CaptureError::windows("EnumAudioEndpoints(all)", e.code().0, e.message()))
}

/// Shows (`visible = true`) or hides/disables (`visible = false`) an audio
/// endpoint via `IPolicyConfig::SetEndpointVisibility`.
pub fn set_endpoint_visibility(id: &str, visible: bool) -> Result<(), CaptureError> {
    if id.is_empty() {
        return Err(CaptureError::DeviceNotFound(String::new()));
    }
    let _com = com()?;
    audio_policy::set_endpoint_visibility(id, visible).map_err(|e| {
        if not_found(e.code().0) {
            CaptureError::DeviceNotFound(id.to_owned())
        } else {
            CaptureError::windows("SetEndpointVisibility", e.code().0, e.message())
        }
    })
}

/// Configures a render endpoint's default format and shared-mode mix format to
/// **2-channel stereo, 24-bit, 48000 Hz** via `IPolicyConfig::SetDeviceFormat`.
pub fn set_device_stereo_24bit_48khz(id: &str) -> Result<(), CaptureError> {
    if id.is_empty() {
        return Err(CaptureError::DeviceNotFound(String::new()));
    }
    let _com = com()?;
    audio_policy::set_device_stereo_24bit_48khz(id).map_err(|e| {
        if not_found(e.code().0) {
            CaptureError::DeviceNotFound(id.to_owned())
        } else {
            CaptureError::windows("SetDeviceFormat", e.code().0, e.message())
        }
    })
}

fn is_hifi_cable_name(name: &str, adapter: Option<&str>) -> bool {
    let n = name.to_lowercase();
    let a = adapter.unwrap_or_default().to_lowercase();
    n.contains("hi-fi cable")
        || n.contains("hifi cable")
        || n.contains("hifi-cable")
        || a.contains("hi-fi cable")
        || a.contains("hifi cable")
}

/// Dynamically renames a Windows MMDevice render endpoint (e.g. `Technics EAH-AZ80 (BlueCaster Hi-Fi)`).
pub fn set_endpoint_friendly_name(id: &str, device_desc: &str, adapter_label: &str) -> Result<(), CaptureError> {
    if id.is_empty() {
        return Err(CaptureError::DeviceNotFound(String::new()));
    }
    let _com = com()?;
    audio_policy::set_endpoint_friendly_name(id, device_desc, adapter_label).map_err(|e| {
        if not_found(e.code().0) {
            CaptureError::DeviceNotFound(id.to_owned())
        } else {
            CaptureError::windows("SetEndpointFriendlyName", e.code().0, e.message())
        }
    })
}

/// True for VB-Audio Virtual Cable's clean `CABLE In 16ch` render endpoint,
/// including after BlueCaster Hi-Fi dynamically renames it to
/// `<Headphone> (BlueCaster Hi-Fi)` or `BlueCaster Hi-Fi Headphones` (plus legacy
/// `Bluetooth Hi-Fi` naming).
pub fn is_vb_cable_16ch(name: &str, short_name: Option<&str>, adapter_name: Option<&str>) -> bool {
    if is_hifi_cable_name(name, adapter_name) {
        return false;
    }
    let n = name.to_lowercase();
    let s = short_name.unwrap_or_default().to_lowercase();
    let a = adapter_name.unwrap_or_default().to_lowercase();
    // Never match inferior CABLE Input
    if s == "cable input" || (n.contains("cable input") && !n.contains("16ch")) {
        return false;
    }
    let is_16ch = n.contains("16ch") || s.contains("16ch");
    let is_vb_cable = a.contains("vb-audio virtual cable")
        || n.contains("vb-audio virtual cable")
        || (n.contains("cable in 16ch") || s.contains("cable in 16ch"));
    if is_16ch && is_vb_cable {
        return true;
    }
    // Dynamically renamed BlueCaster Hi-Fi virtual playback endpoint (plus legacy name)
    a == "bluecaster hi-fi"
        || n.contains("(bluecaster hi-fi)")
        || s.contains("bluecaster hi-fi")
        || n.contains("bluecaster hi-fi headphones")
        || a == "bluetooth hi-fi"
        || n.contains("(bluetooth hi-fi)")
        || s.contains("bluetooth hi-fi")
        || n.contains("bluetooth hi-fi headphones")
}

/// True for VB-Audio Virtual Cable's inferior `CABLE Input` render endpoint
/// (left-channel imbalance / poor quality), which BlueCaster permanently hides.
pub fn is_inferior_vb_cable_input(name: &str, short_name: Option<&str>, adapter_name: Option<&str>) -> bool {
    if is_hifi_cable_name(name, adapter_name) || is_vb_cable_16ch(name, short_name, adapter_name) {
        return false;
    }
    let n = name.to_lowercase();
    let s = short_name.unwrap_or_default().to_lowercase();
    let a = adapter_name.unwrap_or_default().to_lowercase();
    a.contains("vb-audio virtual cable")
        || n.contains("vb-audio virtual cable")
        || (n.contains("cable input") && !n.contains("hi-fi"))
        || (s == "cable input")
}

/// True for any VB-Audio Virtual Cable render endpoint (`CABLE Input` or `CABLE In 16ch`).
pub fn is_any_vb_cable_endpoint(name: &str, short_name: Option<&str>, adapter_name: Option<&str>) -> bool {
    is_vb_cable_16ch(name, short_name, adapter_name) || is_inferior_vb_cable_input(name, short_name, adapter_name)
}

/// Selects the `CABLE In 16ch (VB-Audio Virtual Cable)` endpoint from a list of
/// render endpoints (Active or Disabled), never selecting `CABLE Input`.
pub fn pick_vb_cable_16ch(endpoints: &[RenderEndpointSummary]) -> Option<&RenderEndpointSummary> {
    endpoints
        .iter()
        .find(|e| e.active && is_vb_cable_16ch(&e.name, e.short_name.as_deref(), e.adapter_name.as_deref()))
        .or_else(|| {
            endpoints.iter().find(|e| is_vb_cable_16ch(&e.name, e.short_name.as_deref(), e.adapter_name.as_deref()))
        })
}

/// Picks the best active non-virtual real render device to restore as default
/// playback (preferring `Speakers (Realtek(R) Audio)`, then any built-in sound
/// card, then any non-virtual output), excluding `exclude_id` and VB-CABLE.
pub fn pick_non_virtual_fallback_id(devices: &[DeviceInfo], exclude_id: Option<&str>) -> Option<String> {
    let real = || {
        devices.iter().filter(|d| {
            !d.is_virtual
                && exclude_id != Some(d.id.as_str())
                && !is_any_vb_cable_endpoint(&d.name, d.short_name.as_deref(), d.adapter_name.as_deref())
        })
    };
    real()
        .find(|d| {
            !d.is_display && d.name.to_lowercase().contains("speakers") && d.name.to_lowercase().contains("realtek")
        })
        .or_else(|| real().find(|d| !d.is_display && d.name.to_lowercase().contains("speakers")))
        .or_else(|| real().find(|d| !d.is_display))
        .or_else(|| real().next())
        .map(|d| d.id.clone())
}

/// Finds `CABLE In 16ch` (including when dynamically renamed to `<Headphone> (BlueCaster Hi-Fi)`
/// or `BlueCaster Hi-Fi Headphones`) across both Active and Disabled states, using
/// immutable `VBAudioVACWDM` + `FormFactor == LineLevel(2)` hardware detection first.
pub fn find_vb_cable_16ch_endpoint() -> Option<RenderEndpointSummary> {
    let endpoints = all_render_endpoints().ok()?;
    let _com = com().ok();
    if let Some(ep) = endpoints
        .iter()
        .find(|e| e.active && audio_policy::is_vbaudio_16ch_hardware(&e.id))
        .or_else(|| endpoints.iter().find(|e| audio_policy::is_vbaudio_16ch_hardware(&e.id)))
    {
        return Some(ep.clone());
    }
    pick_vb_cable_16ch(&endpoints).cloned()
}

/// True if `id` refers to `CABLE In 16ch` (active, disabled, or dynamically renamed).
pub fn is_vb_cable_16ch_id(id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    if com().is_ok() && audio_policy::is_vbaudio_16ch_hardware(id) {
        return true;
    }
    all_render_endpoints().ok().is_some_and(|eps| {
        eps.iter().any(|e| e.id == id && is_vb_cable_16ch(&e.name, e.short_name.as_deref(), e.adapter_name.as_deref()))
    })
}

/// True if `id` refers to any VB-Audio Virtual Cable render endpoint (`CABLE Input` or `CABLE In 16ch`).
pub fn is_any_vb_cable_id(id: &str) -> bool {
    if id.is_empty() {
        return false;
    }
    if com().is_ok() && audio_policy::is_vbaudio_16ch_hardware(id) {
        return true;
    }
    all_render_endpoints().ok().is_some_and(|eps| {
        eps.iter().any(|e| {
            e.id == id && is_any_vb_cable_endpoint(&e.name, e.short_name.as_deref(), e.adapter_name.as_deref())
        })
    })
}

/// Picks the best active non-virtual real render device on this system (e.g. `Speakers (Realtek(R) Audio)`).
pub fn pick_non_virtual_fallback_render_device(exclude_id: Option<&str>) -> Option<String> {
    let devices = render_devices().ok()?;
    pick_non_virtual_fallback_id(&devices, exclude_id)
}

/// Attempts a privileged virtual-audio lifecycle action via
/// `BlueCasterDriverBroker` when running at Medium Integrity (`!is_elevated()`).
/// Returns `true` when the broker handled the action cleanly (`exit_code == 0`).
fn try_broker_virtual_audio(action: win_sys::driver_broker::VirtualAudioAction) -> bool {
    if cfg!(test) || win_sys::elevation::is_elevated() {
        return false;
    }
    let req = win_sys::driver_broker::BrokerRequest::ManageVirtualAudioEndpoint { action };
    match win_sys::driver_broker::BrokerClient::call_service(&req) {
        Ok(resp) if resp.exit_code == 0 => true,
        Ok(resp) => {
            tracing::debug!("virtual audio broker returned exit {}: {:?}", resp.exit_code, resp.result);
            false
        }
        Err(e) => {
            tracing::debug!("virtual audio broker unavailable ({e}); trying local Core Audio call");
            false
        }
    }
}

/// Permanently hides every `CABLE Input (VB-Audio Virtual Cable)` render
/// endpoint via `IPolicyConfig::SetEndpointVisibility(id, FALSE)`. If `CABLE
/// Input` happens to be Windows' current default output, switches default back
/// to a real playback device (e.g. `Speakers (Realtek(R) Audio)`) first.
/// Returns the endpoint IDs that were matched as inferior `CABLE Input`.
pub fn ensure_inferior_cable_input_hidden() -> Vec<String> {
    let Ok(endpoints) = all_render_endpoints() else {
        return Vec::new();
    };
    let mut matched = Vec::new();
    let mut any_active = false;
    for ep in endpoints
        .into_iter()
        .filter(|e| is_inferior_vb_cable_input(&e.name, e.short_name.as_deref(), e.adapter_name.as_deref()))
    {
        matched.push(ep.id.clone());
        if ep.active {
            any_active = true;
            if default_render_device().as_deref() == Some(ep.id.as_str())
                && let Some(real_id) = pick_non_virtual_fallback_render_device(Some(&ep.id))
            {
                let _ = set_default_render_device(&real_id);
            }
            if !win_sys::elevation::is_elevated() {
                continue;
            }
            match set_endpoint_visibility(&ep.id, false) {
                Ok(()) => {
                    tracing::info!("virtual audio: permanently hid inferior endpoint \"{}\" ({})", ep.name, ep.id)
                }
                Err(e) => tracing::warn!("virtual audio: could not hide inferior endpoint \"{}\": {e}", ep.name),
            }
        }
    }
    if any_active && !win_sys::elevation::is_elevated() {
        if try_broker_virtual_audio(win_sys::driver_broker::VirtualAudioAction::HideInferiorCableInput {}) {
            tracing::info!("virtual audio: permanently hid inferior CABLE Input via driver broker");
        } else {
            for id in &matched {
                let _ = set_endpoint_visibility(id, false);
            }
        }
    }
    matched
}

/// Prepares the `CABLE In 16ch` virtual playback endpoint for active streaming:
/// ensures `CABLE Input` stays hidden, dynamically renames the endpoint to
/// `<Headphone> (BlueCaster Hi-Fi)` (when `headphone_name` is provided), unhides
/// it, locks its mix/device format to **2-channel stereo, 24-bit, 48000 Hz**
/// (no upsampling), enables **WASAPI Exclusive Mode + Priority**, disables
/// Windows system audio enhancements / APOs (`Disable_SysFx = 1`), and prepares
/// paired `CABLE Output` identically so Exclusive Mode passthrough is bit-exact.
///
/// Fast-path: when the endpoint was already pre-staged (Active, renamed, and
/// already verified 24-bit/48 kHz + Exclusive + SysFx-off), skips redundant COM
/// and registry writes so `t2 -> t3` stream startup completes in `<10 ms`.
pub fn activate_vb_cable_16ch(id: &str, headphone_name: Option<&str>) -> Result<(), CaptureError> {
    let target_desc = headphone_name.map(str::trim).filter(|s| !s.is_empty()).unwrap_or(STANDBY_VIRTUAL_ENDPOINT_NAME);
    let expected_full_name = format_dynamic_endpoint_name(target_desc);

    // Medium-Integrity path: delegate privileged MMDevice rename, visibility,
    // format, Disable_SysFx, and VB-CABLE registry updates to LocalSystem
    // `BlueCasterDriverBroker` (strictly scoped to hardware-verified VBAudioVACWDM).
    if !win_sys::elevation::is_elevated()
        && try_broker_virtual_audio(win_sys::driver_broker::VirtualAudioAction::ActivateCable16ch {
            headphone_name: headphone_name.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        })
    {
        if let Ok(vol) = EndpointVolume::open(Some(id))
            && vol.muted().unwrap_or(false)
        {
            let _ = vol.set_muted(false);
        }
        return Ok(());
    }

    // Single endpoint inventory pass: check whether CABLE Input is active and
    // whether CABLE In 16ch is already Active with the desired friendly name.
    let endpoints = all_render_endpoints().unwrap_or_default();
    if endpoints
        .iter()
        .any(|e| e.active && is_inferior_vb_cable_input(&e.name, e.short_name.as_deref(), e.adapter_name.as_deref()))
    {
        let _ = ensure_inferior_cable_input_hidden();
    }
    let existing = endpoints.iter().find(|e| e.id == id);
    let already_active = existing.is_some_and(|e| e.active);
    let already_named = existing.is_some_and(|e| {
        e.name == expected_full_name
            && e.short_name.as_deref() == Some(target_desc)
            && e.adapter_name.as_deref() == Some(VIRTUAL_ADAPTER_BRAND)
    });

    if !already_active {
        // Rename before unhiding so Windows' taskbar flyout sees the fresh headphone name on arrival.
        if !already_named && let Err(e) = set_endpoint_friendly_name(id, target_desc, VIRTUAL_ADAPTER_BRAND) {
            tracing::debug!("virtual audio: pre-unhide friendly rename skipped/deferred for {id}: {e}");
        }
        set_endpoint_visibility(id, true)?;
        // Re-commit once Active so AudioSrv broadcasts live friendly name.
        if let Err(e) = set_endpoint_friendly_name(id, target_desc, VIRTUAL_ADAPTER_BRAND) {
            tracing::warn!("virtual audio: could not rename endpoint {id} to \"{target_desc}\": {e}");
        }
    } else if !already_named && let Err(e) = set_endpoint_friendly_name(id, target_desc, VIRTUAL_ADAPTER_BRAND) {
        tracing::warn!("virtual audio: could not rename endpoint {id} to \"{target_desc}\": {e}");
    }

    // Only write format & Hi-Fi policy if not already cleanly configured
    // (saves ~100-150 ms of redundant COM/registry writes on every connect).
    let audit = audio_hygiene_audit(Some(id));
    if audit.virtual_24bit_48khz_stereo != Some(true)
        && let Err(e) = set_device_stereo_24bit_48khz(id)
    {
        tracing::warn!("virtual audio: could not enforce 2ch 24-bit 48000 Hz format on {id}: {e}");
    }
    let hifi_ok = audit.virtual_exclusive_allowed == Some(true)
        && audit.virtual_exclusive_priority == Some(true)
        && audit.virtual_sysfx_disabled == Some(true);
    if audit.vb_cable_sr != Some(VB_CABLE_TARGET_SR)
        || audit.vb_cable_latency_samples != Some(VB_CABLE_TARGET_LATENCY_SAMPLES)
    {
        let _ = configure_vb_cable_low_latency();
    }
    if !hifi_ok {
        if let Err(e) = configure_endpoint_hifi_policy(id, true) {
            tracing::warn!("virtual audio: could not configure Exclusive Mode / APO bypass on {id}: {e}");
        }
        if let Some(cap_id) = paired_capture_device(id) {
            if let Err(e) = set_device_stereo_24bit_48khz(&cap_id) {
                tracing::debug!("virtual audio: paired capture format check on {cap_id}: {e}");
            }
            if let Err(e) = configure_endpoint_hifi_policy(&cap_id, false) {
                tracing::debug!("virtual audio: paired capture APO bypass on {cap_id}: {e}");
            }
        }
    }

    // Ensure a fresh headphone session never inherits a stale mute flag
    if let Ok(vol) = EndpointVolume::open(Some(id))
        && vol.muted().unwrap_or(false)
    {
        let _ = vol.set_muted(false);
    }
    // Brief settle check when freshly unhidden: confirm Windows AudioSrv reports
    // the endpoint Active before handing it to WASAPI loopback (prevents 0x88890004).
    if !already_active && find_vb_cable_16ch_endpoint().is_some_and(|e| e.id == id && !e.active) {
        let _ = set_endpoint_visibility(id, true);
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
    Ok(())
}

/// Pre-stages `CABLE In 16ch` (renamed to `<headphone_name> (BlueCaster Hi-Fi)`,
/// unhidden, and Hi-Fi policy verified) in parallel while BTstack initializes
/// HCI and pages the headphone. Never leaves Windows' default playback device
/// stranded on the virtual cable — if Windows AudioSrv auto-promotes `CABLE In
/// 16ch` while unhiding, immediately bounces default back to the prior real
/// non-virtual endpoint.
pub fn prestage_vb_cable_16ch(headphone_name: &str) {
    prestage_vb_cable_16ch_preserving_default(headphone_name, None);
}

/// Variant of [`prestage_vb_cable_16ch`] allowing callers to pass their tracked
/// `last_non_bt_default_id` so wired earphones / speakers are preserved even if
/// Windows AudioSrv auto-promotes `CABLE In 16ch` upon unhide before A2DP connects.
pub fn prestage_vb_cable_16ch_preserving_default(headphone_name: &str, preferred_non_virtual_default: Option<&str>) {
    let Some(ep) = find_vb_cable_16ch_endpoint() else {
        return;
    };
    let restore_default = preferred_non_virtual_default
        .filter(|id| !id.is_empty() && !is_any_vb_cable_id(id))
        .map(str::to_string)
        .or_else(|| default_render_device().filter(|id| !is_any_vb_cable_id(id)));
    if let Err(e) = activate_vb_cable_16ch(&ep.id, Some(headphone_name)) {
        tracing::debug!("virtual audio: parallel pre-stage for \"{headphone_name}\" skipped: {e}");
        return;
    }
    if default_render_device().as_deref() == Some(ep.id.as_str())
        && let Some(prev) = restore_default.or_else(|| pick_non_virtual_fallback_render_device(Some(&ep.id)))
        && let Err(e) = set_default_render_device(&prev)
    {
        tracing::warn!("virtual audio: could not restore pre-stage default playback {prev}: {e}");
    } else {
        tracing::debug!("virtual audio: pre-staged \"{headphone_name} ({VIRTUAL_ADAPTER_BRAND})\" in parallel");
    }
}

/// Configures Windows Exclusive Mode (allow + priority) and disables Windows
/// system audio enhancements / APOs (`PKEY_AudioEndpoint_Disable_SysFx = 1`)
/// on `id`.
pub fn configure_endpoint_hifi_policy(id: &str, enable_exclusive: bool) -> Result<HiFiPolicyReport, CaptureError> {
    let _com = com()?;
    audio_policy::configure_endpoint_hifi_policy(id, enable_exclusive)
        .map_err(|e| CaptureError::windows("SetPropertyValue(HiFiPolicy)", e.code().0, e.message()))
}

/// Read-only audit of Windows global audio hygiene and virtual endpoint Hi-Fi settings.
pub fn audio_hygiene_audit(virtual_id: Option<&str>) -> AudioHygieneStatus {
    let Ok(_com) = com() else { return AudioHygieneStatus::default() };
    audio_policy::audio_hygiene_audit(virtual_id)
}

/// Applies transparent linear pre-mixer headroom (`SHARED_LIMITER_HEADROOM_SCALAR`)
/// to active shared-mode sessions on `device_id` to prevent Windows `CAudioLimiter`
/// distortion without affecting `Speakers` or WASAPI Exclusive Mode.
pub fn cap_endpoint_sessions_for_limiter(device_id: &str, max_scalar: f32) -> Vec<(u32, f32)> {
    let Ok(_com) = com() else { return Vec::new() };
    audio_policy::cap_endpoint_sessions_for_limiter(device_id, max_scalar)
}

/// Restores shared-mode sessions previously capped by [`cap_endpoint_sessions_for_limiter`].
pub fn restore_endpoint_sessions_volume(device_id: &str, saved: &[(u32, f32)], applied_scalar: f32) {
    if saved.is_empty() {
        return;
    }
    if com().is_ok() {
        audio_policy::restore_endpoint_sessions_volume(device_id, saved, applied_scalar);
    }
}

/// Restores Windows' real default playback device (e.g. `Speakers (Realtek(R) Audio)`),
/// resets the virtual endpoint's display name to `BlueCaster Hi-Fi Headphones`, and
/// hides both `CABLE In 16ch` and `CABLE Input` via `IPolicyConfig::SetEndpointVisibility(..., FALSE)`
/// so zero virtual cable devices clutter Windows' "Select playback device" popup while idle.
pub fn deactivate_vb_cable_16ch_for_idle(preferred_restore_id: Option<&str>) {
    let _ = ensure_inferior_cable_input_hidden();
    let Some(ep) = find_vb_cable_16ch_endpoint() else {
        return;
    };
    let current_default = default_render_device();
    let default_is_cable = current_default.as_deref().is_some_and(|d| d == ep.id || is_any_vb_cable_id(d));
    let active_real_ids: Vec<String> = render_devices()
        .unwrap_or_default()
        .into_iter()
        .filter(|d| {
            !d.is_virtual
                && d.id != ep.id
                && !is_any_vb_cable_endpoint(&d.name, d.short_name.as_deref(), d.adapter_name.as_deref())
        })
        .map(|d| d.id)
        .collect();
    let valid_preferred = preferred_restore_id
        .filter(|id| !id.is_empty() && !is_any_vb_cable_id(id) && active_real_ids.iter().any(|a| a == id));
    if default_is_cable || valid_preferred.is_some_and(|p| current_default.as_deref() != Some(p)) {
        let restore_id =
            valid_preferred.map(str::to_string).or_else(|| pick_non_virtual_fallback_render_device(Some(&ep.id)));
        if let Some(real_id) = restore_id {
            if let Err(e) = set_default_render_device(&real_id) {
                if let Some(fallback_id) = pick_non_virtual_fallback_render_device(Some(&ep.id))
                    && fallback_id != real_id
                {
                    let _ = set_default_render_device(&fallback_id);
                } else {
                    tracing::warn!("virtual audio: could not restore real default playback device {real_id}: {e}");
                }
            } else {
                tracing::info!("virtual audio: restored default playback device before hiding virtual endpoint");
                std::thread::sleep(std::time::Duration::from_millis(35));
            }
        }
    }
    // Restore clean standby friendly name before hiding so Sound Control Panel never shows stale headphone branding.
    // Medium-Integrity path: after restoring per-session default playback above,
    // delegate HKLM friendly-name reset & visibility hiding to LocalSystem broker.
    if !win_sys::elevation::is_elevated()
        && try_broker_virtual_audio(win_sys::driver_broker::VirtualAudioAction::DeactivateCable16chForIdle {})
    {
        tracing::info!("virtual audio: reset & hid \"{}\" while idle via driver broker", ep.name);
        return;
    }
    let _ = set_endpoint_friendly_name(&ep.id, STANDBY_VIRTUAL_ENDPOINT_NAME, VIRTUAL_ADAPTER_BRAND);
    if ep.active {
        match set_endpoint_visibility(&ep.id, false) {
            Ok(()) => tracing::info!("virtual audio: hid \"{}\" while idle (zero tray audio clutter)", ep.name),
            Err(e) => tracing::warn!("virtual audio: could not hide \"{}\" while idle: {e}", ep.name),
        }
    }
}

/// ID of the default capture device for `role`, if there is one
pub fn default_capture_device(role: audio_policy::EndpointRole) -> Option<String> {
    let _com = com().ok()?;
    audio_policy::default_capture_endpoint(role).ok().flatten()
}

/// The capture endpoint paired with the render endpoint `id` ("CABLE
/// Output" for "CABLE Input"), if there is one
pub fn paired_capture_device(id: &str) -> Option<String> {
    let _com = com().ok()?;
    audio_policy::paired_capture_endpoint(id)
        .inspect_err(|e| {
            tracing::debug!("audio devices: capture side of {id} not read: HRESULT 0x{:08x}", e.code().0 as u32)
        })
        .ok()
        .flatten()
}

/// Make the capture endpoint `id` the default input device for `role`.
/// Changes the user's system setting: the caller restores the previous
/// default.
pub fn set_default_capture_device(id: &str, role: audio_policy::EndpointRole) -> Result<(), CaptureError> {
    if id.is_empty() {
        return Err(CaptureError::DeviceNotFound(String::new()));
    }
    let _com = com()?;
    audio_policy::set_default_capture_endpoint(id, role).map_err(|e| {
        if not_found(e.code().0) {
            CaptureError::DeviceNotFound(id.to_owned())
        } else {
            CaptureError::windows("SetDefaultEndpoint", e.code().0, e.message())
        }
    })
}

/// Whether an application records from the capture side paired with the
/// render endpoint `id` (a virtual cable's "CABLE Output" for "CABLE
/// Input"; [`audio_policy::capture_sessions_active`]): an audio session on
/// it is active. `Ok(None)`: no capture endpoint pairs with it (same
/// container, else same adapter name).
pub fn mic_capture_active(id: &str) -> Result<Option<bool>, CaptureError> {
    let _com = com()?;
    audio_policy::capture_sessions_active(id).map_err(|e| {
        if not_found(e.code().0) {
            CaptureError::DeviceNotFound(id.to_owned())
        } else {
            CaptureError::windows("capture sessions", e.code().0, e.message())
        }
    })
}

/// Who records from the capture side paired with the render endpoint `id`
/// ([`mic_capture_active`]), for the log: "app.exe from “CABLE Output”"
/// (the executable's file name, not its path); empty when nobody does or
/// it cannot be read
pub fn mic_recorders(id: &str) -> Vec<String> {
    let Ok(_com) = com() else { return Vec::new() };
    let mut out: Vec<String> = audio_policy::capture_session_recorders(id)
        .unwrap_or_default()
        .into_iter()
        .map(|(pid, endpoint)| {
            let exe = win_sys::process::image_path(pid)
                .map(|p| p.rsplit(['\\', '/']).next().unwrap_or_default().to_owned())
                .unwrap_or_else(|| format!("process {pid}"));
            format!("{exe} from “{endpoint}”")
        })
        .collect();
    out.dedup();
    out
}

/// Shared-mode mix rate of a render device (None = the default one), for
/// the "auto" sample rate: what a loopback capture delivers without a
/// preferred rate. None if the device cannot be opened.
pub fn mix_rate(device_id: Option<&str>) -> Option<u32> {
    let _com = com().ok()?;
    let enumerator = DeviceEnumerator::new().ok()?;
    let device = match device_id {
        Some(id) => enumerator.get_device(id).ok()?,
        None => enumerator.get_default_device(&Direction::Render).ok()?,
    };
    let client = device.get_iaudioclient().ok()?;
    let mix = client.get_mixformat().ok()?;
    tracing::debug!("audio devices: mix rate of {device_id:?}: {} Hz", mix.get_samplespersec());
    Some(mix.get_samplespersec())
}

/// A render device's shared-mode format, for the profile editor's "capture
/// device" line and its warning when a profile asks for another rate or bit
/// depth (v1 capture.device_format)
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MixFormat {
    /// The mix rate: what a loopback capture delivers without resampling
    pub rate: u32,
    pub channels: u16,
    /// Valid bits per sample of the format chosen in Windows' Sound
    /// settings (PKEY_AudioEngine_DeviceFormat, as v1 showed), else of the
    /// mix format (32: the engine mixes in float)
    pub bits: u16,
}

/// [`MixFormat`] of a render device (None = the default one). None if the
/// device cannot be opened.
pub fn mix_format(device_id: Option<&str>) -> Option<MixFormat> {
    let _com = com().ok()?;
    let enumerator = DeviceEnumerator::new().ok()?;
    let device = match device_id {
        Some(id) => enumerator.get_device(id).ok()?,
        None => enumerator.get_default_device(&Direction::Render).ok()?,
    };
    let client = device.get_iaudioclient().ok()?;
    let mix = client.get_mixformat().ok()?;
    let bits =
        device.get_device_format().ok().map_or(0, |f| valid_bits(f.get_validbitspersample(), f.get_bitspersample()));
    let format = MixFormat {
        rate: mix.get_samplespersec(),
        channels: mix.get_nchannels(),
        bits: if bits > 0 { bits } else { valid_bits(mix.get_validbitspersample(), mix.get_bitspersample()) },
    };
    tracing::debug!(
        "audio devices: format of {device_id:?}: {format:?} (device format {} bit, mix {} bit)",
        bits,
        mix.get_bitspersample()
    );
    Some(format)
}

/// wValidBitsPerSample, which a plain WAVEFORMATEX leaves at 0 (its
/// container size counts then)
fn valid_bits(valid: u16, container: u16) -> u16 {
    if valid > 0 && valid <= container { valid } else { container }
}

/// EndpointFormFactor::DigitalAudioDisplayDevice
const DISPLAY_FORM_FACTOR: u32 = 9;

/// v1 AudioDeviceEnumerator::is_virtual_device: name patterns first, then
/// the endpoint's form factor and container ID
pub(crate) fn is_virtual_device(name: &str, hints: &EndpointHints) -> bool {
    const PATTERNS: [&str; 10] = [
        "cable",            // VB-Cable
        "bluecaster hi-fi", // Dynamically renamed BlueCaster Hi-Fi virtual playback endpoint
        "bluetooth hi-fi",  // Legacy virtual playback endpoint name
        "voicemeeter",      // VoiceMeeter
        "virtual audio",    // generic
        "sar",              // Synchronous Audio Router
        "blackhole",        // BlackHole
        "stereo mix",       // Stereo Mix
        "what u hear",      // Creative
        "vbvmvaio",         // VoiceMeeter driver name
    ];
    let lower = name.to_lowercase();
    if PATTERNS.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // EndpointFormFactor::UnknownFormFactor
    const UNKNOWN_FORM_FACTOR: u32 = 8;
    if hints.form_factor == Some(UNKNOWN_FORM_FACTOR) {
        return true;
    }
    // Virtual devices typically have no container: the null container
    // {00000000-0000-0000-ffff-ffffffffffff} or an all-zero GUID
    const NULL_CONTAINER: u128 = 0x0000_0000_0000_0000_ffff_ffff_ffff_ffff;
    matches!(hints.container_id, Some(NULL_CONTAINER) | Some(0))
}

/// Master volume (the scalar the Windows slider shows, 0.0..=1.0) and mute
/// of a render endpoint: the primitives of volume sync. The 0..127 mapping
/// and the sync logic are core's.
///
/// Bound to the endpoint it was opened on: with `None`, the one that was the
/// default then. To follow the default device, compare
/// [`EndpointVolume::device_id`] with [`default_render_device`] and reopen.
/// Not `Send`: use it on the thread that opened it (it keeps COM
/// initialised there while it lives).
#[derive(Debug)]
pub struct EndpointVolume {
    // Dropped before the apartment
    inner: audio_policy::EndpointVolume,
    _com: ComApartment,
}

impl EndpointVolume {
    pub fn open(device_id: Option<&str>) -> Result<EndpointVolume, CaptureError> {
        let com = com()?;
        let inner =
            audio_policy::EndpointVolume::open(device_id).map_err(|e| match (not_found(e.code().0), device_id) {
                (true, Some(id)) => CaptureError::DeviceNotFound(id.to_owned()),
                (true, None) => CaptureError::NoDevice,
                _ => CaptureError::Activation { hresult: e.code().0 as u32, message: e.message() },
            })?;
        Ok(EndpointVolume { inner, _com: com })
    }

    /// The endpoint this volume belongs to
    pub fn device_id(&self) -> &str {
        self.inner.device_id()
    }

    /// Master volume scalar, 0.0..=1.0
    pub fn volume(&self) -> Result<f32, CaptureError> {
        self.inner.volume().map_err(|e| CaptureError::windows("GetMasterVolumeLevelScalar", e.code().0, e.message()))
    }

    /// Set the master volume scalar (clamped to 0.0..=1.0)
    pub fn set_volume(&self, level: f32) -> Result<(), CaptureError> {
        self.inner
            .set_volume(level)
            .map_err(|e| CaptureError::windows("SetMasterVolumeLevelScalar", e.code().0, e.message()))
    }

    pub fn muted(&self) -> Result<bool, CaptureError> {
        self.inner.muted().map_err(|e| CaptureError::windows("GetMute", e.code().0, e.message()))
    }

    pub fn set_muted(&self, muted: bool) -> Result<(), CaptureError> {
        self.inner.set_muted(muted).map_err(|e| CaptureError::windows("SetMute", e.code().0, e.message()))
    }

    /// Registers an `IAudioEndpointVolumeCallback` on this endpoint. Must be
    /// dropped on the same thread; callback must only signal (never call COM).
    pub fn watch(
        &self,
        on_notify: impl Fn(win_sys::audio_policy::VolumeNotify) + Send + Sync + 'static,
    ) -> Result<win_sys::audio_policy::EndpointVolumeWatch, CaptureError> {
        self.inner
            .watch(on_notify)
            .map_err(|e| CaptureError::windows("RegisterControlChangeNotify", e.code().0, e.message()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL: EndpointHints = EndpointHints {
        form_factor: Some(1), // Speakers
        container_id: Some(0x1234_5678_9abc_def0_1234_5678_9abc_def0),
    };

    #[test]
    fn an_unknown_output_has_no_capture_side() {
        assert!(matches!(mic_capture_active("{0.0.0.00000000}.{not-a-device}"), Err(CaptureError::DeviceNotFound(_))));
    }

    #[test]
    fn virtual_by_name() {
        assert!(is_virtual_device("CABLE Input (VB-Audio Virtual Cable)", &REAL));
        assert!(is_virtual_device("VoiceMeeter Input (VB-Audio VoiceMeeter VAIO)", &REAL));
        assert!(is_virtual_device("Stereo Mix (Realtek Audio)", &REAL));
        assert!(is_virtual_device("blackhole 2ch", &REAL));
        assert!(!is_virtual_device("Speakers (Realtek(R) Audio)", &REAL));
        assert!(!is_virtual_device("Headphones (WH-1000XM4)", &REAL));
    }

    #[test]
    fn virtual_by_properties() {
        let unknown_form = EndpointHints { form_factor: Some(8), ..REAL };
        assert!(is_virtual_device("Speakers", &unknown_form));
        let null_container = EndpointHints { container_id: Some(0xffff_ffff_ffff_ffff), ..REAL };
        assert!(is_virtual_device("Speakers", &null_container));
        let zero_container = EndpointHints { container_id: Some(0), ..REAL };
        assert!(is_virtual_device("Speakers", &zero_container));
        // Unreadable properties say nothing
        assert!(!is_virtual_device("Speakers", &EndpointHints::default()));
    }

    #[test]
    fn device_list_is_consistent() {
        let devices = render_devices().unwrap();
        let defaults = devices.iter().filter(|d| d.is_default).count();
        assert!(defaults <= 1);
        if let Some(def) = default_render_device() {
            assert!(devices.iter().any(|d| d.id == def && d.is_default));
            assert!(mix_rate(None).is_some_and(|r| r >= 8_000));
            assert_eq!(mix_rate(Some(&def)), mix_rate(None));
            let vol = EndpointVolume::open(None).unwrap();
            assert_eq!(vol.device_id(), def);
            assert!((0.0..=1.0).contains(&vol.volume().unwrap()));
            vol.muted().unwrap();
        }
        assert_eq!(mix_rate(Some("no such device")), None);
        assert_eq!(mix_format(Some("no such device")), None);
        let err = EndpointVolume::open(Some("no such device")).unwrap_err();
        assert!(matches!(err, CaptureError::DeviceNotFound(_)), "{err}");
    }

    #[test]
    fn mix_format_matches_mix_rate() {
        // No output device (a CI runner): nothing to compare
        let Some(f) = mix_format(None) else {
            assert_eq!(mix_rate(None), None);
            return;
        };
        assert_eq!(Some(f.rate), mix_rate(None));
        assert!(f.channels >= 1, "{f:?}");
        assert!(matches!(f.bits, 8 | 16 | 20 | 24 | 32 | 64), "{f:?}");
        if let Some(def) = default_render_device() {
            assert_eq!(mix_format(Some(&def)), Some(f));
        }
    }

    #[test]
    fn valid_bits_falls_back_to_the_container() {
        assert_eq!(valid_bits(24, 32), 24);
        assert_eq!(valid_bits(0, 16), 16);
        assert_eq!(valid_bits(32, 24), 24);
    }

    #[test]
    fn set_default_rejects_empty_id() {
        // Only the argument check runs: tests never change the default device
        assert!(matches!(set_default_render_device(""), Err(CaptureError::DeviceNotFound(_))));
        assert!(matches!(set_endpoint_visibility("", false), Err(CaptureError::DeviceNotFound(_))));
        assert!(matches!(set_device_stereo_24bit_48khz(""), Err(CaptureError::DeviceNotFound(_))));
    }

    #[test]
    fn vb_cable_16ch_vs_inferior_cable_input_classification_and_fallback() {
        let ep_input = RenderEndpointSummary {
            id: "{input}".into(),
            name: "CABLE Input (VB-Audio Virtual Cable)".into(),
            short_name: Some("CABLE Input".into()),
            adapter_name: Some("VB-Audio Virtual Cable".into()),
            active: true,
            disabled: false,
        };
        let ep_16ch_hidden = RenderEndpointSummary {
            id: "{16ch}".into(),
            name: "CABLE In 16ch (VB-Audio Virtual Cable)".into(),
            short_name: Some("CABLE In 16ch".into()),
            adapter_name: Some("VB-Audio Virtual Cable".into()),
            active: false,
            disabled: true,
        };
        let ep_speakers = RenderEndpointSummary {
            id: "{spk}".into(),
            name: "Speakers (Realtek(R) Audio)".into(),
            short_name: Some("Speakers".into()),
            adapter_name: Some("Realtek(R) Audio".into()),
            active: true,
            disabled: false,
        };
        let ep_hifi = RenderEndpointSummary {
            id: "{hifi}".into(),
            name: "Hi-Fi Cable Input (VB-Audio Hi-Fi Cable)".into(),
            short_name: Some("Hi-Fi Cable Input".into()),
            adapter_name: Some("VB-Audio Hi-Fi Cable".into()),
            active: true,
            disabled: false,
        };

        assert!(is_inferior_vb_cable_input(
            &ep_input.name,
            ep_input.short_name.as_deref(),
            ep_input.adapter_name.as_deref()
        ));
        assert!(!is_vb_cable_16ch(&ep_input.name, ep_input.short_name.as_deref(), ep_input.adapter_name.as_deref()));

        assert!(is_vb_cable_16ch(
            &ep_16ch_hidden.name,
            ep_16ch_hidden.short_name.as_deref(),
            ep_16ch_hidden.adapter_name.as_deref()
        ));
        assert!(!is_inferior_vb_cable_input(
            &ep_16ch_hidden.name,
            ep_16ch_hidden.short_name.as_deref(),
            ep_16ch_hidden.adapter_name.as_deref()
        ));

        assert!(!is_any_vb_cable_endpoint(
            &ep_speakers.name,
            ep_speakers.short_name.as_deref(),
            ep_speakers.adapter_name.as_deref()
        ));
        assert!(!is_any_vb_cable_endpoint(
            &ep_hifi.name,
            ep_hifi.short_name.as_deref(),
            ep_hifi.adapter_name.as_deref()
        ));

        // Even when CABLE In 16ch is hidden/disabled while idle, picker selects it exclusively (never CABLE Input)
        let all = [ep_speakers, ep_input, ep_16ch_hidden.clone(), ep_hifi];
        let picked = pick_vb_cable_16ch(&all).unwrap();
        assert_eq!(picked.id, "{16ch}");

        // Fallback real playback device prefers Speakers (Realtek(R) Audio)
        let dev = |id: &str, name: &str, is_virtual: bool, is_display: bool| DeviceInfo {
            id: id.into(),
            name: name.into(),
            short_name: None,
            adapter_name: None,
            is_default: false,
            is_virtual,
            is_display,
            capture_name: None,
            capture_rate: None,
            capture_is_default: false,
        };
        let list = [
            dev("{16ch}", "CABLE In 16ch (VB-Audio Virtual Cable)", true, false),
            dev("{hdmi}", "Monitor (NVIDIA High Definition Audio)", false, true),
            dev("{spk}", "Speakers (Realtek(R) Audio)", false, false),
        ];
        assert_eq!(pick_non_virtual_fallback_id(&list, Some("{16ch}")).as_deref(), Some("{spk}"));

        // Dynamically renamed virtual endpoints still match our clean 16ch endpoint (and are virtual)
        assert!(is_vb_cable_16ch(
            "Technics EAH-AZ80 (BlueCaster Hi-Fi)",
            Some("Technics EAH-AZ80"),
            Some("BlueCaster Hi-Fi")
        ));
        assert!(is_vb_cable_16ch(
            "BlueCaster Hi-Fi Headphones (BlueCaster Hi-Fi)",
            Some("BlueCaster Hi-Fi Headphones"),
            Some("BlueCaster Hi-Fi")
        ));
        assert!(is_vb_cable_16ch(
            "Technics EAH-AZ80 (Bluetooth Hi-Fi)",
            Some("Technics EAH-AZ80"),
            Some("Bluetooth Hi-Fi")
        ));
        assert!(!is_inferior_vb_cable_input(
            "Technics EAH-AZ80 (BlueCaster Hi-Fi)",
            Some("Technics EAH-AZ80"),
            Some("BlueCaster Hi-Fi")
        ));
        assert!(is_virtual_device("Technics EAH-AZ80 (BlueCaster Hi-Fi)", &EndpointHints::default()));
        assert!(matches!(
            set_endpoint_friendly_name("", "Technics EAH-AZ80", VIRTUAL_ADAPTER_BRAND),
            Err(CaptureError::DeviceNotFound(_))
        ));
    }
}
