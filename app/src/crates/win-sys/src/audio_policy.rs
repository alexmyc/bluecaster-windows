//! Audio COM pieces that the `wasapi` crate does not cover:
//!
//! - [`set_default_endpoint`]: switch the Windows default output device
//!   through the undocumented IPolicyConfig interface (virtual device mode
//!   with "switch the default device automatically", as v1's
//!   audio_device_enum.cpp does).
//! - [`set_default_capture_endpoint`]: the same for the default input
//!   device, one [`EndpointRole`] at a time (the headset microphone's cable
//!   while connected).
//! - [`EndpointVolume`]: master volume and mute of a render endpoint
//!   (IAudioEndpointVolume), the primitives of volume sync.
//! - [`session_process_ids`]: the processes that have an audio session, for
//!   the Application capture app picker (IAudioSessionControl2).
//! - [`output_sessions`], [`set_output_sessions`]: the sessions on the default
//!   output device, with their volume and mute (the app volume mixer).
//! - [`capture_sessions_active`]: whether an app records from the capture
//!   side of a render endpoint (headset mode's Auto: a virtual cable's
//!   "CABLE Output" for its "CABLE Input").
//! - [`ComApartment`]: per-thread COM initialisation (MTA).

use core::ffi::c_void;
use core::marker::PhantomData;

use std::time::{Duration, Instant};

use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_ContainerId, PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName, PKEY_DeviceInterface_FriendlyName,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, S_OK};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl, IAudioMeterInformation,
};
use windows::Win32::Media::Audio::{
    AUDIO_VOLUME_NOTIFICATION_DATA, AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE,
    DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED, ERole, IAudioClient, IAudioSessionControl2, IAudioSessionManager2,
    IMMDevice, IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, WAVEFORMATEX, eCapture, eCommunications,
    eConsole, eMultimedia, eRender,
};
use windows::Win32::Media::Audio::{
    PKEY_AudioEndpoint_Disable_SysFx, PKEY_AudioEndpoint_FormFactor, PKEY_AudioEngine_DeviceFormat,
};
use windows::Win32::System::Com::StructuredStorage::{
    PROPVARIANT, PropVariantClear, PropVariantToGUID, PropVariantToStringAlloc, PropVariantToUInt32,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, STGM_READ,
    STGM_READWRITE,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_DWORD, REG_SZ, REG_VALUE_TYPE,
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};
use windows::Win32::System::Variant::{VT_BLOB, VT_EMPTY, VT_LPWSTR, VT_UI4};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{BOOL, GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, PWSTR, implement};

// ---------------------------------------------------------------------------
// COM apartment
// ---------------------------------------------------------------------------

/// COM initialised on the calling thread for as long as this lives.
///
/// Joins the multithreaded apartment. A thread that already chose a
/// single-threaded apartment (a UI thread) keeps it: COM is usable there
/// too, and changing it is not ours to do, so nothing is undone on drop.
/// `!Send`: CoUninitialize must run on the thread that initialised.
#[derive(Debug)]
pub struct ComApartment {
    uninit: bool,
    _not_send: PhantomData<*const ()>,
}

impl ComApartment {
    pub fn init_mta() -> windows::core::Result<ComApartment> {
        // SAFETY: plain call with no reserved pointer; balanced by
        // CoUninitialize in Drop on the same thread when it succeeded.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(ComApartment { uninit: false, _not_send: PhantomData });
        }
        // S_OK and S_FALSE (already initialised) both need a CoUninitialize
        hr.ok()?;
        Ok(ComApartment { uninit: true, _not_send: PhantomData })
    }
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.uninit {
            // SAFETY: balances the successful CoInitializeEx of init_mta on
            // this same thread (the type is !Send).
            unsafe { CoUninitialize() };
        }
    }
}

// ---------------------------------------------------------------------------
// IPolicyConfig
// ---------------------------------------------------------------------------

/// CPolicyConfigClient (Windows 7 and later)
const CLSID_CPOLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
/// IPolicyConfig. The Vista variant (IPolicyConfigVista) has no
/// ResetDeviceFormat, so its vtable does not match this one; never use it.
const IID_IPOLICY_CONFIG: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);

/// IPolicyConfig's vtable, in declaration order (v1's MIDL_INTERFACE). Only
/// SetDefaultEndpoint is called, but every slot before it must be in place
/// for its offset to be right. Parameter types follow v1; the opaque ones
/// (DeviceShareMode, PROPERTYKEY references) are pointers either way.
#[repr(C)]
#[allow(non_snake_case, dead_code)]
struct IPolicyConfigVtbl {
    base: IUnknown_Vtbl,
    GetMixFormat: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut *mut WAVEFORMATEX) -> HRESULT,
    GetDeviceFormat: unsafe extern "system" fn(*mut c_void, PCWSTR, i32, *mut *mut WAVEFORMATEX) -> HRESULT,
    ResetDeviceFormat: unsafe extern "system" fn(*mut c_void, PCWSTR) -> HRESULT,
    SetDeviceFormat: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut WAVEFORMATEX, *mut WAVEFORMATEX) -> HRESULT,
    GetProcessingPeriod: unsafe extern "system" fn(*mut c_void, PCWSTR, i32, *mut i64, *mut i64) -> HRESULT,
    SetProcessingPeriod: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut i64) -> HRESULT,
    GetShareMode: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut c_void) -> HRESULT,
    SetShareMode: unsafe extern "system" fn(*mut c_void, PCWSTR, *mut c_void) -> HRESULT,
    GetPropertyValue: unsafe extern "system" fn(
        *mut c_void,
        PCWSTR,
        BOOL,
        *const c_void, // const PROPERTYKEY &
        *mut PROPVARIANT,
    ) -> HRESULT,
    SetPropertyValue: unsafe extern "system" fn(
        *mut c_void,
        PCWSTR,
        BOOL,
        *const c_void, // const PROPERTYKEY &
        *const PROPVARIANT,
    ) -> HRESULT,
    SetDefaultEndpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT,
    SetEndpointVisibility: unsafe extern "system" fn(*mut c_void, PCWSTR, i32) -> HRESULT,
}

/// A CPolicyConfigClient object, queried for IPolicyConfig
struct PolicyConfig {
    /// The IPolicyConfig pointer, held (and released) as an IUnknown
    policy: IUnknown,
}

impl PolicyConfig {
    /// COM must be initialised on the calling thread
    fn new() -> windows::core::Result<PolicyConfig> {
        // SAFETY: creating an in-process COM object; COM is initialised (the
        // caller's contract), and the IUnknown is released on drop.
        let unknown: IUnknown = unsafe { CoCreateInstance(&CLSID_CPOLICY_CONFIG_CLIENT, None, CLSCTX_ALL)? };
        let mut raw: *mut c_void = core::ptr::null_mut();
        // SAFETY: valid IID and out pointer; on success `raw` holds one
        // reference to an IPolicyConfig, which `policy` takes over.
        unsafe { unknown.query(&IID_IPOLICY_CONFIG, &mut raw) }.ok()?;
        // SAFETY: `raw` is a non-null interface pointer we own (the
        // QueryInterface succeeded); an IPolicyConfig is an IUnknown.
        let policy = unsafe { IUnknown::from_raw(raw) };
        Ok(PolicyConfig { policy })
    }

    fn set_default_endpoint(&self, device_id: &[u16], role: ERole) -> HRESULT {
        debug_assert_eq!(device_id.last(), Some(&0));
        let this = self.policy.as_raw();
        // SAFETY: a COM object's first field is its vtable pointer, and this
        // pointer came from QueryInterface(IID_IPolicyConfig), so the vtable
        // has IPolicyConfigVtbl's layout.
        let vtbl = unsafe { &**(this as *const *const IPolicyConfigVtbl) };
        // SAFETY: `this` is live while `self` is, and `device_id` is a
        // NUL-terminated device ID that outlives the call.
        unsafe { (vtbl.SetDefaultEndpoint)(this, PCWSTR(device_id.as_ptr()), role) }
    }

    fn set_endpoint_visibility(&self, device_id: &[u16], visible: bool) -> HRESULT {
        debug_assert_eq!(device_id.last(), Some(&0));
        let this = self.policy.as_raw();
        // SAFETY: `this` is a valid IPolicyConfig interface pointer with
        // IPolicyConfigVtbl layout (SetEndpointVisibility is the slot after
        // SetDefaultEndpoint).
        let vtbl = unsafe { &**(this as *const *const IPolicyConfigVtbl) };
        // SAFETY: `this` is live while `self` is, and `device_id` is a
        // NUL-terminated UTF-16 endpoint ID that outlives the call.
        unsafe { (vtbl.SetEndpointVisibility)(this, PCWSTR(device_id.as_ptr()), i32::from(visible)) }
    }

    fn set_device_format(
        &self,
        device_id: &[u16],
        endpoint_fmt: *mut WAVEFORMATEX,
        mix_fmt: *mut WAVEFORMATEX,
    ) -> HRESULT {
        debug_assert_eq!(device_id.last(), Some(&0));
        let this = self.policy.as_raw();
        // SAFETY: a COM object's first field is its vtable pointer, and this
        // pointer came from QueryInterface(IID_IPOLICY_CONFIG), so the vtable
        // has IPolicyConfigVtbl's layout.
        let vtbl = unsafe { &**(this as *const *const IPolicyConfigVtbl) };
        // SAFETY: `this` is live, `device_id` is NUL-terminated, and both
        // format pointers refer to valid WAVEFORMATEXTENSIBLE structs whose
        // first field is WAVEFORMATEX with cbSize = 22.
        unsafe { (vtbl.SetDeviceFormat)(this, PCWSTR(device_id.as_ptr()), endpoint_fmt, mix_fmt) }
    }

    fn get_property_value(&self, device_id: &[u16], fx_store: bool, key: &PROPERTYKEY) -> Result<PROPVARIANT, HRESULT> {
        debug_assert_eq!(device_id.last(), Some(&0));
        let this = self.policy.as_raw();
        // SAFETY: `this` is a valid IPolicyConfig interface pointer.
        let vtbl = unsafe { &**(this as *const *const IPolicyConfigVtbl) };
        let mut pv = PROPVARIANT::default();
        // SAFETY: `device_id` is NUL-terminated, `key` is a valid PROPERTYKEY,
        // and `pv` is an initialized out PROPVARIANT.
        let hr = unsafe {
            (vtbl.GetPropertyValue)(
                this,
                PCWSTR(device_id.as_ptr()),
                BOOL::from(fx_store),
                core::ptr::from_ref(key).cast::<c_void>(),
                &mut pv,
            )
        };
        if hr.is_ok() { Ok(pv) } else { Err(hr) }
    }

    fn set_property_value(&self, device_id: &[u16], fx_store: bool, key: &PROPERTYKEY, pv: &PROPVARIANT) -> HRESULT {
        debug_assert_eq!(device_id.last(), Some(&0));
        let this = self.policy.as_raw();
        // SAFETY: `this` is a valid IPolicyConfig interface pointer.
        let vtbl = unsafe { &**(this as *const *const IPolicyConfigVtbl) };
        // SAFETY: `device_id` is NUL-terminated, `key` is a valid PROPERTYKEY,
        // and `pv` is a valid read-only PROPVARIANT for the duration of the call.
        unsafe {
            (vtbl.SetPropertyValue)(
                this,
                PCWSTR(device_id.as_ptr()),
                BOOL::from(fx_store),
                core::ptr::from_ref(key).cast::<c_void>(),
                pv,
            )
        }
    }
}

/// Win32 `WAVEFORMATEXTENSIBLE` (40 bytes, packed(1) matching `mmreg.h`).
#[repr(C, packed(1))]
#[derive(Clone, Copy)]
struct WaveFormatExtensible {
    format: WAVEFORMATEX,
    valid_bits_per_sample: u16,
    channel_mask: u32,
    sub_format: GUID,
}

const _: () = assert!(size_of::<WaveFormatExtensible>() == 40);

/// `WAVE_FORMAT_EXTENSIBLE` (`0xFFFE`).
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;
/// `SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT` (`0x00000003`).
const SPEAKER_STEREO_MASK: u32 = 0x0000_0003;
/// `KSDATAFORMAT_SUBTYPE_PCM` (`00000001-0000-0010-8000-00aa00389b71`).
const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x0000_0001_0000_0010_8000_00aa_0038_9b71);
/// `KSDATAFORMAT_SUBTYPE_IEEE_FLOAT` (`00000003-0000-0010-8000-00aa00389b71`).
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);

fn build_stereo_extensible(sample_rate: u32, bits_per_sample: u16, sub_format: GUID) -> WaveFormatExtensible {
    let channels: u16 = 2;
    let block_align = channels * (bits_per_sample / 8);
    let avg_bytes_per_sec = sample_rate * u32::from(block_align);
    WaveFormatExtensible {
        format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE_TAG,
            nChannels: channels,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: avg_bytes_per_sec,
            nBlockAlign: block_align,
            wBitsPerSample: bits_per_sample,
            cbSize: 22,
        },
        valid_bits_per_sample: bits_per_sample,
        channel_mask: SPEAKER_STEREO_MASK,
        sub_format,
    }
}

/// Summary of an audio render endpoint across both Active and Disabled states
/// (used to discover hidden virtual playback endpoints such as `CABLE In 16ch`
/// and permanently hidden `CABLE Input`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderEndpointSummary {
    pub id: String,
    pub name: String,
    pub short_name: Option<String>,
    pub adapter_name: Option<String>,
    pub active: bool,
    pub disabled: bool,
}

/// Enumerates all render endpoints in both `DEVICE_STATE_ACTIVE` and
/// `DEVICE_STATE_DISABLED` states. COM must be initialised on the calling thread.
pub fn all_render_endpoints() -> windows::core::Result<Vec<RenderEndpointSummary>> {
    let enumerator = enumerator()?;
    let mask = DEVICE_STATE(DEVICE_STATE_ACTIVE.0 | DEVICE_STATE_DISABLED.0);
    // SAFETY: plain call on a live enumerator.
    let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, mask)? };
    // SAFETY: plain call on a live collection.
    let count = unsafe { collection.GetCount()? };
    let mut out = Vec::with_capacity(count as usize);
    for i in 0..count {
        // SAFETY: `i` is within `count`.
        let Ok(device) = (unsafe { collection.Item(i) }) else {
            continue;
        };
        let Ok(id) = endpoint_id(&device) else {
            continue;
        };
        // SAFETY: plain call on a live device.
        let state = unsafe { device.GetState() }.unwrap_or(DEVICE_STATE_DISABLED);
        // SAFETY: plain call on a live device.
        let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok();
        let name = store.as_ref().and_then(|s| string_property(s, &PKEY_Device_FriendlyName)).unwrap_or_default();
        let short_name = store.as_ref().and_then(|s| string_property(s, &PKEY_Device_DeviceDesc));
        let adapter_name = store.as_ref().and_then(|s| string_property(s, &PKEY_DeviceInterface_FriendlyName));
        out.push(RenderEndpointSummary {
            id,
            name,
            short_name,
            adapter_name,
            active: state == DEVICE_STATE_ACTIVE,
            disabled: state == DEVICE_STATE_DISABLED,
        });
    }
    Ok(out)
}

/// Clean standby display label for our hidden virtual playback endpoint.
pub const STANDBY_VIRTUAL_ENDPOINT_NAME: &str = "BlueCaster Hi-Fi Headphones";
/// Parenthesized adapter label shown in Windows Sound / Taskbar flyout.
pub const VIRTUAL_ADAPTER_BRAND: &str = "BlueCaster Hi-Fi";

/// `{b3f8fa53-0004-438e-9003-51a46e139bfc}, 2` — underlying PnP device instance
/// path (`{1}.BTHENUM\{0000110B-...}_...\...&<MAC12>_C00000000` for Classic A2DP).
const PKEY_AUDIO_ENDPOINT_DEV_ID: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc), pid: 2 };

/// Bluetooth SIG A2DP Audio Sink Service UUID (`0x110B`).
const BT_A2DP_SINK_UUID: &str = "0000110b-0000-1000-8000-00805f9b34fb";

/// Minimum live peak amplitude (`-66 dBFS`) confirming genuine audible Windows
/// playback on a native Bluetooth A2DP endpoint (excludes silent Multipoint
/// standby links and paused browser tabs).
pub const BT_A2DP_ACTIVE_PEAK_THRESHOLD: f32 = 0.0005;

/// Active native Windows Bluetooth A2DP playback detected on a target headphone.
#[derive(Clone, Debug, PartialEq)]
pub struct ActiveBtA2dpAudio {
    pub mac: String,
    pub endpoint_id: String,
    pub friendly_name: String,
    pub peak: f32,
    pub active_non_system_sessions: usize,
}

/// Pure parser extracting the uppercase colon-separated Bluetooth MAC address
/// (`XX:XX:XX:XX:XX:XX`) from a Windows MMDevice `PKEY_AUDIO_ENDPOINT_DEV_ID`
/// string ONLY when it belongs to a Classic Bluetooth A2DP Audio Sink (`0x110B`)
/// endpoint (strictly excluding Hands-Free `BTHHFENUM`, speakers, and virtual cables).
pub fn extract_bt_a2dp_mac(dev_id: &str) -> Option<String> {
    let lower = dev_id.to_ascii_lowercase();
    if !lower.contains("bthenum\\") || !lower.contains(BT_A2DP_SINK_UUID) {
        return None;
    }
    let tail = dev_id.rsplit('\\').next()?;
    let after_amp = tail.rsplit('&').next()?;
    let hex = after_amp.split('_').next()?;
    if hex.len() != 12 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let up = hex.to_ascii_uppercase();
    Some(format!("{}:{}:{}:{}:{}:{}", &up[0..2], &up[2..4], &up[4..6], &up[6..8], &up[8..10], &up[10..12]))
}

/// Matches a Windows audio endpoint's `PKEY_Device_FriendlyName` against a
/// configured target device name (handling Windows naming differences such as
/// `"EMBERTON II"` for `"Marshall Emberton II"` and `"WH-1000XM4"` for
/// `"Sony WH-1000XM4"`). Only ever called on Classic Bluetooth `BTHHFENUM\`
/// endpoints so non-BT speakers/earphones/virtual cables can never match.
pub fn friendly_name_matches_target(friendly_name: &str, target_name: &str) -> bool {
    let f = friendly_name.to_ascii_lowercase();
    let t = target_name.trim().to_ascii_lowercase();
    if t.is_empty() {
        return false;
    }
    if f.contains(&t) {
        return true;
    }
    // Strip leading brand token (e.g. "Sony WH-1000XM4" -> "wh-1000xm4",
    // "Marshall Emberton II" -> "emberton ii", "Technics EAH-AZ80" -> "eah-az80").
    let words: Vec<&str> = t.split_whitespace().collect();
    if words.len() >= 2 {
        let model = words[1..].join(" ");
        if model.len() >= 5 && f.contains(&model) {
            return true;
        }
    }
    false
}

/// Resolves a Windows native Classic Bluetooth render endpoint (either A2DP
/// `Stereo` via `BTHENUM\{0000110B-...}` OR Hands-Free `BTHHFENUM\`) to the
/// matching configured target MAC address from `targets: &[(mac, name)]`.
pub fn match_bt_target_endpoint(dev_id: &str, friendly_name: &str, targets: &[(String, String)]) -> Option<String> {
    if targets.is_empty() {
        return None;
    }
    if let Some(mac) = extract_bt_a2dp_mac(dev_id) {
        return targets.iter().find(|(t_mac, _)| t_mac.eq_ignore_ascii_case(&mac)).map(|(t_mac, _)| t_mac.clone());
    }
    if dev_id.to_ascii_lowercase().contains("bthhfenum\\") {
        return targets
            .iter()
            .find(|(_, name)| friendly_name_matches_target(friendly_name, name))
            .map(|(t_mac, _)| t_mac.clone());
    }
    None
}

/// Enumerates active (`DEVICE_STATE_ACTIVE`) Windows native Classic Bluetooth
/// render endpoints (`Stereo` A2DP OR `Hands-Free` AG Audio) matching `targets`
/// (`(mac, name)`) that are CURRENTLY carrying genuine non-system user audio
/// (`AudioSessionStateActive` with `IsSystemSoundsSession() != S_OK` AND live
/// `IAudioMeterInformation::GetPeakValue() > 0.0005`). COM must be initialised.
pub fn active_bt_playback_targets(targets: &[(String, String)]) -> Vec<ActiveBtA2dpAudio> {
    let mut out = Vec::new();
    if targets.is_empty() {
        return out;
    }
    let Ok(en) = enumerator() else { return out };
    // SAFETY: plain COM enumeration on active render endpoints only.
    let Ok(collection) = (unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }) else {
        return out;
    };
    // SAFETY: `collection` is a valid COM `IMMDeviceCollection` returned above.
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    for i in 0..count {
        // SAFETY: `i < count` is within `collection` bounds.
        let Ok(device) = (unsafe { collection.Item(i) }) else { continue };
        // SAFETY: `device` is a valid COM `IMMDevice`; read-only property store query.
        let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else { continue };
        let Some(dev_id) = string_property(&store, &PKEY_AUDIO_ENDPOINT_DEV_ID) else { continue };
        let friendly_name = string_property(&store, &PKEY_Device_FriendlyName).unwrap_or_default();
        let Some(mac) = match_bt_target_endpoint(&dev_id, &friendly_name, targets) else {
            continue;
        };
        if out.iter().any(|e: &ActiveBtA2dpAudio| e.mac.eq_ignore_ascii_case(&mac)) {
            continue;
        }
        if let Some((active_non_system_sessions, peak)) = active_non_system_audio_on_device(&device) {
            let endpoint_id = endpoint_id(&device).unwrap_or_default();
            out.push(ActiveBtA2dpAudio { mac, endpoint_id, friendly_name, peak, active_non_system_sessions });
        }
    }
    out
}

/// Enumerates uppercase Bluetooth MAC addresses (`XX:XX:XX:XX:XX:XX`) for any
/// target headphone in `target_macs` whose Windows native Classic Bluetooth A2DP
/// Stereo endpoint (`BTHENUM\{0000110b-...}`) is currently `DEVICE_STATE_ACTIVE`,
/// regardless of whether it is Windows' default playback device or currently
/// carrying audio.
///
/// Works even when wired earphones or laptop speakers remain Windows' active
/// playback device. COM must be initialised.
pub fn active_bt_a2dp_endpoints(target_macs: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if target_macs.is_empty() {
        return out;
    }
    let Ok(en) = enumerator() else { return out };
    // SAFETY: plain COM enumeration on active render endpoints only.
    let Ok(collection) = (unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }) else {
        return out;
    };
    // SAFETY: `collection` is a valid COM `IMMDeviceCollection` returned above.
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    for i in 0..count {
        // SAFETY: `i < count` is within `collection` bounds.
        let Ok(device) = (unsafe { collection.Item(i) }) else { continue };
        // SAFETY: `device` is a valid COM `IMMDevice`; read-only property store query.
        let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else { continue };
        let Some(dev_id) = string_property(&store, &PKEY_AUDIO_ENDPOINT_DEV_ID) else { continue };
        let Some(mac) = extract_bt_a2dp_mac(&dev_id) else { continue };
        if target_macs.iter().any(|t| t.eq_ignore_ascii_case(&mac))
            && !out.iter().any(|m: &String| m.eq_ignore_ascii_case(&mac))
        {
            out.push(mac);
        }
    }
    out
}

/// Enumerates active (`DEVICE_STATE_ACTIVE`) Windows native Bluetooth A2DP Stereo
/// endpoints matching `target_macs` that are CURRENTLY carrying genuine non-system
/// user audio (`AudioSessionStateActive` with `IsSystemSoundsSession() != S_OK`
/// AND live `IAudioMeterInformation::GetPeakValue() > 0.0005`).
///
/// Used by Standby auto-switch so Multipoint headphones connected in idle standby
/// while streaming from a phone are NEVER hijacked by Windows, while genuine PC
/// audio playback immediately triggers LDAC upgrade. COM must be initialised.
pub fn active_bt_a2dp_playback_endpoints(target_macs: &[String]) -> Vec<ActiveBtA2dpAudio> {
    let mut out = Vec::new();
    if target_macs.is_empty() {
        return out;
    }
    let Ok(en) = enumerator() else { return out };
    // SAFETY: plain COM enumeration on active render endpoints only.
    let Ok(collection) = (unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }) else {
        return out;
    };
    // SAFETY: `collection` is a valid COM `IMMDeviceCollection` returned above.
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    for i in 0..count {
        // SAFETY: `i < count` is within `collection` bounds.
        let Ok(device) = (unsafe { collection.Item(i) }) else { continue };
        // SAFETY: `device` is a valid COM `IMMDevice`; read-only property store query.
        let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else { continue };
        let Some(dev_id) = string_property(&store, &PKEY_AUDIO_ENDPOINT_DEV_ID) else { continue };
        let Some(mac) = extract_bt_a2dp_mac(&dev_id) else { continue };
        if !target_macs.iter().any(|t| t.eq_ignore_ascii_case(&mac)) {
            continue;
        }
        // Check per-session IAudioMeterInformation on non-system active sessions ONLY,
        // so Windows notification chimes (SystemSoundsSession) and paused/silent tabs
        // NEVER falsely appear as active media playback on this BT A2DP endpoint.
        if let Some((active_non_system_sessions, peak)) = active_non_system_audio_on_device(&device) {
            let endpoint_id = endpoint_id(&device).unwrap_or_default();
            let friendly_name = string_property(&store, &PKEY_Device_FriendlyName).unwrap_or_default();
            out.push(ActiveBtA2dpAudio { mac, endpoint_id, friendly_name, peak, active_non_system_sessions });
        }
    }
    out
}

/// Returns `Some(peak)` if Windows' current default multimedia render endpoint
/// (e.g. `Speakers`, wired USB-C earphones, a native BT Stereo endpoint, or
/// `<Device> (BlueCaster Hi-Fi)`) currently has at least one active non-system
/// audio session whose OWN per-session `IAudioMeterInformation` peak exceeds
/// `-66 dBFS` (`0.0005`).
///
/// Strictly excludes `SystemSoundsSession` (Windows toast/balloon chimes,
/// endpoint-switch notifications, and volume slider dings) even while a paused
/// browser tab keeps a silent audio session open.
pub fn active_default_render_playback_peak() -> Option<f32> {
    let en = enumerator().ok()?;
    // SAFETY: plain COM read-only query on current default multimedia render endpoint.
    let device = unsafe { en.GetDefaultAudioEndpoint(eRender, eMultimedia) }.ok()?;
    active_non_system_audio_on_device(&device).map(|(_, peak)| peak)
}

/// Returns the MMDevice endpoint ID of Windows' current default multimedia
/// render endpoint ONLY when it is a real non-Bluetooth, non-virtual output
/// (e.g. wired USB-C earphones or built-in speakers).
///
/// Used as the safe bounce-back target for [`StandbyBurstShield`] so that if
/// Windows promotes a newly connected native Bluetooth A2DP endpoint while PC
/// media is playing, default playback bounces straight back to the wired/speaker
/// endpoint without ever muting the Bluetooth endpoint's hardware AVRCP volume.
pub fn current_non_bt_default_render_endpoint_id() -> Option<String> {
    let _com = ComApartment::init_mta().ok()?;
    let en = enumerator().ok()?;
    // SAFETY: plain read-only COM query on current default multimedia render endpoint.
    let device = unsafe { en.GetDefaultAudioEndpoint(eRender, eMultimedia) }.ok()?;
    // SAFETY: `device` is a valid COM `IMMDevice`; read-only property store query.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    if let Some(dev_id) = string_property(&store, &PKEY_AUDIO_ENDPOINT_DEV_ID)
        && extract_bt_a2dp_mac(&dev_id).is_some()
    {
        return None;
    }
    if let Some(name) = string_property(&store, &PKEY_Device_FriendlyName) {
        let lower = name.to_ascii_lowercase();
        if lower.contains("vb-audio")
            || lower.contains("bluecaster hi-fi")
            || lower.contains("bluetooth hi-fi")
            || lower.contains("hands-free")
        {
            return None;
        }
    }
    endpoint_id(&device).ok()
}

/// Mutes active non-system software app sessions (`ISimpleAudioVolume`) on a
/// single native Bluetooth A2DP endpoint WITHOUT touching hardware
/// `IAudioEndpointVolume::SetMute`.
///
/// Why software-session mute only: calling `IAudioEndpointVolume::SetMute(true)`
/// on a Windows native Bluetooth A2DP endpoint causes `BthA2dp.sys` to transmit
/// `AVRCP SetAbsoluteVolume(0)` to the speaker/headphones, wiping the device's
/// hardware volume down to `0%` for the subsequent WinUSB session.
fn mute_non_system_sessions_on_device(device: &IMMDevice) -> Vec<ISimpleAudioVolume> {
    let mut muted = Vec::new();
    // SAFETY: `device` is a live COM `IMMDevice`; activates its session manager.
    let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else {
        return muted;
    };
    // SAFETY: `manager` is a valid COM `IAudioSessionManager2`.
    let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else {
        return muted;
    };
    // SAFETY: `sessions` is a valid COM `IAudioSessionEnumerator`.
    let n = unsafe { sessions.GetCount() }.unwrap_or(0);
    for s in 0..n {
        // SAFETY: `s < n` is within `sessions` bounds.
        let Ok(control) = (unsafe { sessions.GetSession(s) }) else { continue };
        // SAFETY: `control` is a valid COM `IAudioSessionControl`.
        if unsafe { control.GetState() }.is_ok_and(|st| st == AudioSessionStateExpired) {
            continue;
        }
        let Ok(control2) = control.cast::<IAudioSessionControl2>() else { continue };
        // SAFETY: `control2` is a valid COM `IAudioSessionControl2`.
        if unsafe { control2.IsSystemSoundsSession() } == S_OK {
            continue;
        }
        let Ok(simple) = control.cast::<ISimpleAudioVolume>() else { continue };
        // SAFETY: `simple` is a valid COM `ISimpleAudioVolume`.
        let was_muted = unsafe { simple.GetMute() }.map(|b| b.as_bool()).unwrap_or(false);
        // SAFETY: `simple` is valid; null event context GUID is permitted by WASAPI.
        if !was_muted && unsafe { simple.SetMute(true, std::ptr::null()) }.is_ok() {
            muted.push(simple);
        }
    }
    muted
}

/// Clears any muted non-system software app sessions (`ISimpleAudioVolume`)
/// on a render endpoint without modifying hardware `IAudioEndpointVolume`.
/// Returns how many muted sessions were unmuted.
fn unmute_non_system_sessions_on_device(device: &IMMDevice) -> usize {
    let mut unmuted = 0usize;
    // SAFETY: `device` is a live COM `IMMDevice`; activates its session manager.
    let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else {
        return 0;
    };
    // SAFETY: `manager` is a valid COM `IAudioSessionManager2`.
    let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else {
        return 0;
    };
    // SAFETY: `sessions` is a valid COM `IAudioSessionEnumerator`.
    let n = unsafe { sessions.GetCount() }.unwrap_or(0);
    for s in 0..n {
        // SAFETY: `s < n` is within `sessions` bounds.
        let Ok(control) = (unsafe { sessions.GetSession(s) }) else { continue };
        // SAFETY: `control` is a valid COM `IAudioSessionControl`.
        if unsafe { control.GetState() }.is_ok_and(|st| st == AudioSessionStateExpired) {
            continue;
        }
        let Ok(control2) = control.cast::<IAudioSessionControl2>() else { continue };
        // SAFETY: `control2` is a valid COM `IAudioSessionControl2`.
        if unsafe { control2.IsSystemSoundsSession() } == S_OK {
            continue;
        }
        let Ok(simple) = control.cast::<ISimpleAudioVolume>() else { continue };
        // SAFETY: `simple` is a valid COM `ISimpleAudioVolume`.
        let is_muted = unsafe { simple.GetMute() }.map(|b| b.as_bool()).unwrap_or(false);
        // SAFETY: `simple` is valid; null event context GUID is permitted by WASAPI.
        if is_muted && unsafe { simple.SetMute(false, std::ptr::null()) }.is_ok() {
            unmuted += 1;
        }
    }
    unmuted
}

/// Clears any stale `ISimpleAudioVolume` software mutes on non-system app
/// sessions (e.g. Chrome) bound to `endpoint_id`.
pub fn unmute_non_system_sessions_on_endpoint(endpoint_id: &str) -> usize {
    if endpoint_id.is_empty() {
        return 0;
    }
    let Ok(_com) = ComApartment::init_mta() else { return 0 };
    let Ok(en) = enumerator() else { return 0 };
    let Ok(device) = render_device(&en, Some(endpoint_id)) else { return 0 };
    unmute_non_system_sessions_on_device(&device)
}

/// Clears any `AudioSes`-persisted software `ISimpleAudioVolume` mutes on active
/// native Windows Bluetooth render endpoints matching `target_mac` (after
/// `BTHUSB` reloads on handover rollback) without touching hardware AVRCP volume.
pub fn unmute_non_system_sessions_for_bt_target(target_mac: &str) -> usize {
    unmute_non_system_sessions_for_bt_target_named(target_mac, None)
}

/// Like [`unmute_non_system_sessions_for_bt_target`], also matching `BTHHFENUM\`
/// Hands-Free endpoints when `target_name` is supplied.
pub fn unmute_non_system_sessions_for_bt_target_named(target_mac: &str, target_name: Option<&str>) -> usize {
    if target_mac.trim().is_empty() {
        return 0;
    }
    let Ok(_com) = ComApartment::init_mta() else { return 0 };
    let Ok(en) = enumerator() else { return 0 };
    // SAFETY: plain COM enumeration on active render endpoints only.
    let Ok(collection) = (unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }) else {
        return 0;
    };
    // SAFETY: `collection` is a valid COM `IMMDeviceCollection`.
    let count = unsafe { collection.GetCount() }.unwrap_or(0);
    let mac_hex = target_mac.replace(':', "").to_ascii_lowercase();
    let targets = target_name.map(|name| vec![(target_mac.to_string(), name.to_string())]).unwrap_or_default();
    let mut total = 0usize;
    for i in 0..count {
        // SAFETY: `i < count` is within `collection` bounds.
        let Ok(device) = (unsafe { collection.Item(i) }) else { continue };
        // SAFETY: `device` is a valid COM `IMMDevice`; read-only property store query.
        let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else { continue };
        let Some(dev_id) = string_property(&store, &PKEY_AUDIO_ENDPOINT_DEV_ID) else { continue };
        let friendly = string_property(&store, &PKEY_Device_FriendlyName).unwrap_or_default();
        let lower_id = dev_id.to_ascii_lowercase();
        let matched = extract_bt_a2dp_mac(&dev_id).is_some_and(|m| m.eq_ignore_ascii_case(target_mac))
            || (!mac_hex.is_empty() && lower_id.contains("bthenum\\") && lower_id.contains(&mac_hex))
            || (!targets.is_empty() && match_bt_target_endpoint(&dev_id, &friendly, &targets).is_some());
        if matched {
            total += unmute_non_system_sessions_on_device(&device);
        }
    }
    total
}

/// RAII pre-takeover software session mute guard strictly scoped to ONE target
/// device's transient Windows native Classic Bluetooth A2DP Stereo endpoint
/// (`BTHENUM\{0000110B-...}` matching `target_mac`).
///
/// Uses pure software `ISimpleAudioVolume` session muting (NEVER hardware
/// `IAudioEndpointVolume::SetMute`, which would send `AVRCP SetAbsoluteVolume(0)`
/// and wipe the speaker's volume down to `0%`). On `Drop` (after `driver::assign`),
/// restores every muted app session cleanly. Never touches `Speakers`, wired
/// earphones, or `<Device> (BlueCaster Hi-Fi)`.
pub struct BtEndpointMuteGuard {
    _com: Option<ComApartment>,
    muted_sessions: Vec<ISimpleAudioVolume>,
}

impl BtEndpointMuteGuard {
    pub fn mute_target(target_mac: &str) -> Self {
        let mut guard = Self { _com: ComApartment::init_mta().ok(), muted_sessions: Vec::new() };
        let Ok(en) = enumerator() else {
            return guard;
        };
        // SAFETY: plain COM enumeration on active render endpoints.
        let Ok(collection) = (unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }) else {
            return guard;
        };
        // SAFETY: `collection` is a valid COM `IMMDeviceCollection`.
        let count = unsafe { collection.GetCount() }.unwrap_or(0);
        for i in 0..count {
            // SAFETY: `i < count` is within `collection` bounds.
            let Ok(device) = (unsafe { collection.Item(i) }) else { continue };
            // SAFETY: `device` is a valid COM `IMMDevice`; read-only property store query.
            let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else { continue };
            let Some(dev_id) = string_property(&store, &PKEY_AUDIO_ENDPOINT_DEV_ID) else { continue };
            let Some(mac) = extract_bt_a2dp_mac(&dev_id) else { continue };
            if !mac.eq_ignore_ascii_case(target_mac) {
                continue;
            }
            let sessions = mute_non_system_sessions_on_device(&device);
            if !sessions.is_empty() {
                tracing::debug!(
                    "audio_policy: transiently muted {} app session(s) on native BT A2DP endpoint for {mac} during drain (hardware AVRCP volume untouched)",
                    sessions.len()
                );
                guard.muted_sessions.extend(sessions);
            }
        }
        guard
    }
}

impl Drop for BtEndpointMuteGuard {
    fn drop(&mut self) {
        for simple in self.muted_sessions.drain(..) {
            // SAFETY: `simple` is a valid COM `ISimpleAudioVolume`; null context GUID is permitted.
            let _ = unsafe { simple.SetMute(false, std::ptr::null()) };
        }
    }
}

#[derive(Default, Clone)]
struct ShieldConfig {
    /// Eligible `(mac, name)` target pairs (enabled, non-cooldown).
    targets: Vec<(String, String)>,
    fallback_default_id: Option<String>,
}

/// Fast `< 1 ms` pre-takeover native Bluetooth routing + software-session burst
/// shield (covers both A2DP `Stereo` and `Hands-Free` AG Audio endpoints).
///
/// Runs a dedicated MTA worker thread holding a persistent `IMMDeviceEnumerator`
/// and `EndpointWatch::new_with_activation`. When `armed` is `true` (ONLY while
/// the PC is outputting sustained non-system audio in Standby, or right after
/// early `NativeBtWatcher` arrival paused active playback — NEVER when the PC
/// is silent/paused), the exact instant Windows activates or switches default
/// playback to a target device's native BT endpoint:
/// 1. Immediately bounces Windows' default render device back to the prior
///    non-BT output (`fallback_default_id`, e.g. wired earphones / Speakers),
///    preventing apps from blasting unpaused audio onto native BT.
/// 2. Software-mutes any non-system `ISimpleAudioVolume` sessions already
///    attached to that BT endpoint — NEVER calling `IAudioEndpointVolume::SetMute`
///    so Windows `BthA2dp.sys` never sends `AVRCP SetAbsoluteVolume(0)` to wipe
///    the speaker/headphones' hardware volume to `0%`.
/// 3. Invokes `on_shielded(mac, bounced_default)` so the auto-switch state
///    machine immediately pauses media and hands off to `BlueCaster Hi-Fi`
///    (including when the user manually selects `<Device> Stereo` or `<Device>
///    Hands-Free` in Windows' "Select playback device" menu!).
pub struct StandbyBurstShield {
    armed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    config: std::sync::Arc<std::sync::Mutex<ShieldConfig>>,
    tx: std::sync::mpsc::Sender<ShieldMsg>,
    thread: Option<std::thread::JoinHandle<()>>,
}

enum ShieldMsg {
    EndpointActivated(String),
    ReleaseAll,
    Stop,
}

fn is_endpoint_current_default(en: &IMMDeviceEnumerator, ep_id: &str) -> bool {
    for role in [eMultimedia, eConsole] {
        // SAFETY: plain read-only COM query on `en` for default render endpoint.
        if let Ok(dev) = unsafe { en.GetDefaultAudioEndpoint(eRender, role) }
            && endpoint_id(&dev).is_ok_and(|id| id == ep_id)
        {
            return true;
        }
    }
    false
}

fn shield_bt_endpoint_by_id(
    en: &IMMDeviceEnumerator,
    endpoint_id_str: &str,
    cfg: &ShieldConfig,
) -> Option<(String, bool, Vec<ISimpleAudioVolume>)> {
    if cfg.targets.is_empty() {
        return None;
    }
    let wide = HSTRING::from(endpoint_id_str);
    // SAFETY: `wide` is a valid NUL-terminated HSTRING; single direct device lookup (<0.5 ms).
    let device = unsafe { en.GetDevice(&wide) }.ok()?;
    // SAFETY: `device` is a valid COM `IMMDevice`; read-only property store query.
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let dev_id = string_property(&store, &PKEY_AUDIO_ENDPOINT_DEV_ID)?;
    let friendly = string_property(&store, &PKEY_Device_FriendlyName).unwrap_or_default();
    let mac = match_bt_target_endpoint(&dev_id, &friendly, &cfg.targets)?;
    let mut bounced = false;
    if let Some(fb) = cfg.fallback_default_id.as_deref()
        && fb != endpoint_id_str
        && is_endpoint_current_default(en, endpoint_id_str)
    {
        bounced = set_default_endpoint(fb).is_ok();
    }
    let sessions = mute_non_system_sessions_on_device(&device);
    Some((mac, bounced, sessions))
}

impl StandbyBurstShield {
    /// Starts the dedicated MTA pre-takeover burst shield thread.
    /// `on_shielded(mac, bounced_default)` is invoked whenever a matching target
    /// native BT endpoint (`Stereo` or `Hands-Free`) activates or becomes default
    /// while armed so the auto-switch state machine reacts immediately.
    pub fn start(on_shielded: impl Fn(String, bool) + Send + Sync + 'static) -> Option<Self> {
        let armed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let config = std::sync::Arc::new(std::sync::Mutex::new(ShieldConfig::default()));
        let (tx, rx) = std::sync::mpsc::channel::<ShieldMsg>();
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel::<bool>(1);

        let armed_cb = armed.clone();
        let tx_cb = tx.clone();
        let config_worker = config.clone();
        let thread = std::thread::Builder::new()
            .name("bt-burst-shield".into())
            .spawn(move || {
                let Ok(_com) = ComApartment::init_mta() else {
                    let _ = started_tx.send(false);
                    return;
                };
                let Ok(en) = enumerator() else {
                    let _ = started_tx.send(false);
                    return;
                };
                let watch = match crate::audio_notify::EndpointWatch::new_with_activation(
                    || {},
                    move |ep_id| {
                        if armed_cb.load(std::sync::atomic::Ordering::Acquire) {
                            let _ = tx_cb.send(ShieldMsg::EndpointActivated(ep_id));
                        }
                    },
                ) {
                    Ok(w) => w,
                    Err(e) => {
                        tracing::debug!("audio_policy: StandbyBurstShield watch unavailable: {e}");
                        let _ = started_tx.send(false);
                        return;
                    }
                };
                let _ = started_tx.send(true);
                const SHIELD_FAILSAFE_TTL: Duration = Duration::from_secs(6);
                let mut muted_sessions: Vec<(ISimpleAudioVolume, Instant)> = Vec::new();
                // `(endpoint_id, bounced_already, at)` — allows a subsequent
                // `OnDefaultDeviceChanged` bounce to notify even after an earlier
                // non-bouncing `OnDeviceStateChanged(ACTIVE)`.
                let mut woken_endpoints: Vec<(String, bool, Instant)> = Vec::new();
                loop {
                    let wait = if muted_sessions.is_empty() && woken_endpoints.is_empty() {
                        Duration::from_secs(60)
                    } else {
                        Duration::from_millis(250)
                    };
                    match rx.recv_timeout(wait) {
                        Ok(ShieldMsg::EndpointActivated(ep_id)) => {
                            let cfg_snap = config_worker.lock().map(|g| g.clone()).unwrap_or_default();
                            if let Some((mac, bounced, sessions)) = shield_bt_endpoint_by_id(&en, &ep_id, &cfg_snap) {
                                let now = Instant::now();
                                let n_muted = sessions.len();
                                for simple in sessions {
                                    muted_sessions.push((simple, now));
                                }
                                let existing = woken_endpoints
                                    .iter_mut()
                                    .find(|(id, _, at)| id == &ep_id && now.saturating_duration_since(*at) < SHIELD_FAILSAFE_TTL);
                                match existing {
                                    None => {
                                        tracing::info!(
                                            "audio_policy: instant <1ms pre-takeover routing+session shield engaged for {mac} (fallback_bounced={bounced}, sessions_muted={n_muted})"
                                        );
                                        woken_endpoints.push((ep_id, bounced, now));
                                        on_shielded(mac, bounced);
                                    }
                                    Some((_, prev_bounced, _)) if bounced && !*prev_bounced => {
                                        *prev_bounced = true;
                                        tracing::info!(
                                            "audio_policy: default-switch routing shield engaged for {mac} (fallback_bounced=true, sessions_muted={n_muted})"
                                        );
                                        on_shielded(mac, true);
                                    }
                                    Some(_) if bounced || n_muted > 0 => {
                                        tracing::debug!(
                                            "audio_policy: reinforced routing+session shield for {mac} (fallback_bounced={bounced}, sessions_muted={n_muted})"
                                        );
                                    }
                                    Some(_) => {}
                                }
                            }
                        }
                        Ok(ShieldMsg::ReleaseAll) => {
                            for (simple, _) in muted_sessions.drain(..) {
                                // SAFETY: `simple` is a valid COM `ISimpleAudioVolume`.
                                let _ = unsafe { simple.SetMute(false, std::ptr::null()) };
                            }
                            woken_endpoints.clear();
                        }
                        Ok(ShieldMsg::Stop) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            for (simple, _) in muted_sessions.drain(..) {
                                // SAFETY: `simple` is a valid COM `ISimpleAudioVolume`.
                                let _ = unsafe { simple.SetMute(false, std::ptr::null()) };
                            }
                            woken_endpoints.clear();
                            break;
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            let now = Instant::now();
                            let mut keep_sessions = Vec::with_capacity(muted_sessions.len());
                            for (simple, at) in muted_sessions.drain(..) {
                                if now.saturating_duration_since(at) >= SHIELD_FAILSAFE_TTL {
                                    tracing::debug!("audio_policy: burst shield failsafe unmute for app session");
                                    // SAFETY: `simple` is a valid COM `ISimpleAudioVolume`.
                                    let _ = unsafe { simple.SetMute(false, std::ptr::null()) };
                                } else {
                                    keep_sessions.push((simple, at));
                                }
                            }
                            muted_sessions = keep_sessions;
                            woken_endpoints.retain(|(_, _, at)| now.saturating_duration_since(*at) < SHIELD_FAILSAFE_TTL);
                        }
                    }
                }
                drop(watch);
            })
            .ok()?;

        match started_rx.recv() {
            Ok(true) => Some(Self { armed, config, tx, thread: Some(thread) }),
            _ => {
                let _ = thread.join();
                None
            }
        }
    }

    /// Arms or disarms the `< 1 ms` native BT endpoint routing+session shield
    /// and updates the eligible target `(mac, name)` list + non-BT fallback default.
    /// Strictly `false` when the PC is silent/paused so idle or phone-connected
    /// devices are completely untouched.
    pub fn set_armed(&self, armed: bool, targets: Vec<(String, String)>, fallback_default_id: Option<String>) {
        if let Ok(mut guard) = self.config.lock() {
            guard.targets = targets;
            guard.fallback_default_id = fallback_default_id;
        }
        self.armed.store(armed, std::sync::atomic::Ordering::Release);
    }

    /// Restores any software-muted app sessions and resets wake deduplication
    /// (called cleanly right after `driver::assign` disconnects `BTHUSB`, or if
    /// an activation did not proceed to takeover).
    pub fn release_all(&self) {
        let _ = self.tx.send(ShieldMsg::ReleaseAll);
    }
}

impl Drop for StandbyBurstShield {
    fn drop(&mut self) {
        self.armed.store(false, std::sync::atomic::Ordering::Release);
        let _ = self.tx.send(ShieldMsg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Returns `Some((active_non_system_sessions, max_peak))` when `device` has at
/// least one `AudioSessionStateActive` non-system session carrying live audio
/// above `BT_A2DP_ACTIVE_PEAK_THRESHOLD` (`-66 dBFS`). Uses per-session
/// `IAudioMeterInformation` so `SystemSoundsSession` chimes never bleed in.
fn active_non_system_audio_on_device(device: &IMMDevice) -> Option<(usize, f32)> {
    // SAFETY: `device` is a valid COM `IMMDevice`; activates its session manager.
    let manager = unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }.ok()?;
    // SAFETY: `manager` is a valid COM `IAudioSessionManager2`.
    let sessions = unsafe { manager.GetSessionEnumerator() }.ok()?;
    // SAFETY: `sessions` is a valid COM `IAudioSessionEnumerator`.
    let n = unsafe { sessions.GetCount() }.unwrap_or(0);
    let mut active_non_system_sessions = 0usize;
    let mut saw_session_meter = false;
    let mut max_session_peak = 0.0f32;
    for s in 0..n {
        // SAFETY: `s < n` is within `sessions` bounds.
        let Ok(control) = (unsafe { sessions.GetSession(s) }) else { continue };
        // SAFETY: `control` is a valid COM `IAudioSessionControl`.
        if unsafe { control.GetState() }.ok() != Some(AudioSessionStateActive) {
            continue;
        }
        let Ok(control2) = control.cast::<IAudioSessionControl2>() else { continue };
        // SAFETY: `control2` is a valid COM `IAudioSessionControl2`.
        if unsafe { control2.IsSystemSoundsSession() } == S_OK {
            continue;
        }
        active_non_system_sessions += 1;
        if let Ok(meter) = control.cast::<IAudioMeterInformation>()
            && let Ok(peak) = {
                // SAFETY: `meter` is a valid COM `IAudioMeterInformation` queried from `control`.
                unsafe { meter.GetPeakValue() }
            }
            && peak.is_finite()
        {
            saw_session_meter = true;
            if peak > max_session_peak {
                max_session_peak = peak;
            }
        }
    }
    if active_non_system_sessions == 0 {
        return None;
    }
    let peak = if saw_session_meter {
        max_session_peak
    } else {
        // SAFETY: `device` is valid; activates endpoint meter and reads peak level.
        unsafe { device.Activate::<IAudioMeterInformation>(CLSCTX_ALL, None) }
            .and_then(|meter| {
                // SAFETY: `meter` is a valid COM `IAudioMeterInformation`.
                unsafe { meter.GetPeakValue() }
            })
            .unwrap_or(0.0)
    };
    (peak.is_finite() && peak > BT_A2DP_ACTIVE_PEAK_THRESHOLD).then_some((active_non_system_sessions, peak))
}

/// `{b3f8fa53-0004-438e-9003-51a46e139bfc}, 3` — "Allow applications to take
/// exclusive control of this device" (`VT_UI4`: `1` = allowed, `0` = blocked).
const PKEY_AUDIO_ALLOW_EXCLUSIVE: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc), pid: 3 };

/// `{b3f8fa53-0004-438e-9003-51a46e139bfc}, 4` — "Give exclusive mode
/// applications priority" (`VT_UI4`: `1` = priority, `0` = normal).
const PKEY_AUDIO_EXCLUSIVE_PRIORITY: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc), pid: 4 };

/// `{b3f8fa53-0004-438e-9003-51a46e139bfc}, 6` — AudioSrv adapter name shown in
/// parentheses by Windows (`<DeviceDesc> (<AdapterName>)`).
const PKEY_AUDIO_ADAPTER_NAME: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0xb3f8fa53_0004_438e_9003_51a46e139bfc), pid: 6 };

/// Linear per-session headroom scalar (`-0.265 dBFS`) applied ONLY to active
/// shared-mode sessions on our virtual headphone endpoint while streaming so
/// `0 dBFS` peaks stay strictly below Windows shared-mode `CAudioLimiter`'s
/// `-0.14 dBFS` (`0.984`) distortion threshold and prevent LDAC/AAC MDCT
/// inter-sample peak clipping with zero EQ or dynamic coloration.
pub const SHARED_LIMITER_HEADROOM_SCALAR: f32 = 0.97;

/// Optimal VB-Audio Virtual Cable internal sample rate (`48000 Hz`, exact 1:1
/// match with LDAC/AAC capture rate for zero resampling).
pub const VB_CABLE_TARGET_SR: u32 = 48_000;

/// Optimal VB-Audio Virtual Cable internal `Max Latency` (`2048` samples =
/// `42.67 ms` at 48 kHz — 4.27× the 10 ms WASAPI engine period). Slashes
/// `106.7 ms` compared to VB-CABLE's 7168-sample (`149.33 ms`) default while
/// staying rock-solid for both shared Chrome and WASAPI Exclusive Mode playback.
pub const VB_CABLE_TARGET_LATENCY_SAMPLES: u32 = 2_048;

const VB_CABLE_REG_SUBKEY: &str = r"SOFTWARE\VB-Audio\Cable";

/// Result of enforcing exclusive mode & APO bypass on a virtual audio endpoint.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HiFiPolicyReport {
    pub exclusive_allowed: bool,
    pub exclusive_priority: bool,
    pub sysfx_disabled: bool,
}

/// Read-only Windows audio hygiene audit for transparent Hi-Fi playback.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AudioHygieneStatus {
    /// True when Windows Communications ducking is set to "Do nothing" (`3`).
    pub communications_ducking_disabled: bool,
    /// True when Windows Accessibility Mono Audio is disabled (`0`, stereo).
    pub mono_audio_disabled: bool,
    /// Virtual endpoint exclusive-mode allowed (`{b3f8fa53-...},3 == 1`).
    pub virtual_exclusive_allowed: Option<bool>,
    /// Virtual endpoint exclusive-mode priority (`{b3f8fa53-...},4 == 1`).
    pub virtual_exclusive_priority: Option<bool>,
    /// Virtual endpoint Windows System Effects / APOs disabled (`Disable_SysFx == 1`).
    pub virtual_sysfx_disabled: Option<bool>,
    /// True when virtual endpoint is locked to 2-channel 24-bit 48000 Hz stereo.
    pub virtual_24bit_48khz_stereo: Option<bool>,
    /// VB-CABLE internal sample rate (`HKLM\SOFTWARE\VB-Audio\Cable\VBAudioCableWDM_SR`).
    pub vb_cable_sr: Option<u32>,
    /// VB-CABLE internal max latency in samples (`HKLM\SOFTWARE\VB-Audio\Cable\VBAudioCableWDM_Latency`).
    pub vb_cable_latency_samples: Option<u32>,
}

fn make_ui4_propvariant(val: u32) -> PROPVARIANT {
    let mut pv = PROPVARIANT::default();
    // SAFETY: `VT_UI4` is a plain scalar value requiring no heap allocation.
    unsafe {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = val;
    }
    pv
}

fn propvariant_to_u32(pv: &PROPVARIANT) -> Option<u32> {
    // `PropVariantToUInt32` returns `Ok(0)` for `VT_EMPTY`; check `vt` explicitly
    // so absent properties return `None` instead of `Some(0)`.
    // SAFETY: reading the variant discriminant tag on an initialized PROPVARIANT.
    let vt = unsafe { pv.Anonymous.Anonymous.vt };
    if vt == VT_EMPTY {
        return None;
    }
    // SAFETY: `pv` is a non-empty initialized PROPVARIANT.
    unsafe { PropVariantToUInt32(pv) }.ok()
}

fn policy_get_u32(policy: &PolicyConfig, wid: &[u16], fx_store: bool, key: &PROPERTYKEY) -> Option<u32> {
    let mut pv = policy.get_property_value(wid, fx_store, key).ok()?;
    let val = propvariant_to_u32(&pv);
    // SAFETY: clears `pv` once.
    let _ = unsafe { PropVariantClear(&mut pv) };
    val
}

fn read_reg_dword(root: HKEY, subkey: &str, value_name: &str) -> Option<u32> {
    let mut hkey = HKEY::default();
    // SAFETY: NUL-terminated subkey; closed below on success.
    if unsafe { RegOpenKeyExW(root, &HSTRING::from(subkey), Some(0), KEY_READ, &mut hkey) }.is_err() {
        return None;
    }
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    let mut ty = REG_VALUE_TYPE(0);
    // SAFETY: `data` holds 4 bytes matching `size`.
    let status = unsafe {
        RegQueryValueExW(
            hkey,
            &HSTRING::from(value_name),
            None,
            Some(&mut ty),
            Some(core::ptr::addr_of_mut!(data).cast::<u8>()),
            Some(&mut size),
        )
    };
    // SAFETY: `hkey` was opened by `RegOpenKeyExW` above and is closed once here.
    let _ = unsafe { RegCloseKey(hkey) };
    if status.is_ok() && ty == REG_DWORD && size == 4 { Some(data) } else { None }
}

fn read_hkcu_dword(subkey: &str, value_name: &str) -> Option<u32> {
    read_reg_dword(HKEY_CURRENT_USER, subkey, value_name)
}

fn write_hklm_dword(subkey: &str, value_name: &str, value: u32) -> bool {
    let mut hkey = HKEY::default();
    // SAFETY: NUL-terminated subkey; closed below on success.
    if unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(subkey), Some(0), KEY_SET_VALUE, &mut hkey) }.is_err()
    {
        return false;
    }
    let bytes = value.to_le_bytes();
    // SAFETY: `bytes` is a 4-byte REG_DWORD payload.
    let status = unsafe { RegSetValueExW(hkey, &HSTRING::from(value_name), Some(0), REG_DWORD, Some(&bytes)) };
    // SAFETY: `hkey` was opened by `RegOpenKeyExW` above and is closed once here.
    let _ = unsafe { RegCloseKey(hkey) };
    status.is_ok()
}

/// Reads VB-Audio Virtual Cable's configured `(internal_sr, max_latency_samples)`
/// from `HKLM\SOFTWARE\VB-Audio\Cable` (read-only).
pub fn read_vb_cable_latency_config() -> Option<(u32, u32)> {
    let sr = read_reg_dword(HKEY_LOCAL_MACHINE, VB_CABLE_REG_SUBKEY, "VBAudioCableWDM_SR")?;
    let latency = read_reg_dword(HKEY_LOCAL_MACHINE, VB_CABLE_REG_SUBKEY, "VBAudioCableWDM_Latency")?;
    Some((sr, latency))
}

/// Tunes VB-Audio Virtual Cable's internal buffer from its default `7168` samples
/// (`149.33 ms`) down to [`VB_CABLE_TARGET_LATENCY_SAMPLES`] (`2048` samples =
/// `42.67 ms`) at [`VB_CABLE_TARGET_SR`] (`48000 Hz`). Idempotent no-op when
/// already configured; never touches Intel AX200 or Windows Bluetooth drivers.
pub fn configure_vb_cable_low_latency() -> bool {
    if let Some((sr, lat)) = read_vb_cable_latency_config()
        && sr == VB_CABLE_TARGET_SR
        && lat == VB_CABLE_TARGET_LATENCY_SAMPLES
    {
        return true;
    }
    let sr_ok = write_hklm_dword(VB_CABLE_REG_SUBKEY, "VBAudioCableWDM_SR", VB_CABLE_TARGET_SR);
    let lat_ok = write_hklm_dword(VB_CABLE_REG_SUBKEY, "VBAudioCableWDM_Latency", VB_CABLE_TARGET_LATENCY_SAMPLES);
    if sr_ok && lat_ok {
        tracing::info!(
            "audio_policy: tuned VB-CABLE internal buffer to {} Hz / {} samples ({:.1} ms)",
            VB_CABLE_TARGET_SR,
            VB_CABLE_TARGET_LATENCY_SAMPLES,
            f64::from(VB_CABLE_TARGET_LATENCY_SAMPLES) * 1000.0 / f64::from(VB_CABLE_TARGET_SR)
        );
    } else {
        tracing::debug!(
            "audio_policy: VB-CABLE low-latency registry write skipped/declined (sr_ok={sr_ok}, lat_ok={lat_ok})"
        );
    }
    sr_ok && lat_ok
}

/// Configures a Windows audio endpoint via `IPolicyConfig::SetPropertyValue`
/// (executed inside `AudioSrv` so no registry ACL hacks are needed):
/// - When `enable_exclusive` is true: enables **"Allow applications to take
///   exclusive control of this device"** (`{b3f8fa53-...},3 = 1`) and **"Give
///   exclusive mode applications priority"** (`{b3f8fa53-...},4 = 1`).
/// - Always sets `PKEY_AudioEndpoint_Disable_SysFx = 1` in `FxProperties`
///   (`bFxStore = TRUE`) to bypass all Windows system audio enhancements / APOs /
///   Spatial Sound on this endpoint without touching physical speakers.
///
/// COM must be initialised on the calling thread.
pub fn configure_endpoint_hifi_policy(
    device_id: &str,
    enable_exclusive: bool,
) -> windows::core::Result<HiFiPolicyReport> {
    if device_id.is_empty() {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    let policy =
        PolicyConfig::new().inspect_err(|e| tracing::debug!("audio_policy: IPolicyConfig unavailable: {e}"))?;
    let wid: Vec<u16> = device_id.encode_utf16().chain(Some(0)).collect();
    let one = make_ui4_propvariant(1);

    let mut report = HiFiPolicyReport::default();
    if enable_exclusive {
        let hr_allow = policy.set_property_value(&wid, false, &PKEY_AUDIO_ALLOW_EXCLUSIVE, &one);
        let hr_prio = policy.set_property_value(&wid, false, &PKEY_AUDIO_EXCLUSIVE_PRIORITY, &one);
        report.exclusive_allowed = hr_allow.is_ok();
        report.exclusive_priority = hr_prio.is_ok();
        tracing::info!(
            "audio_policy: Exclusive Mode on {device_id}: allow=0x{:08x}, priority=0x{:08x}",
            hr_allow.0 as u32,
            hr_prio.0 as u32
        );
    }
    let hr_fx = policy.set_property_value(&wid, true, &PKEY_AudioEndpoint_Disable_SysFx, &one);
    report.sysfx_disabled = hr_fx.is_ok();
    tracing::info!("audio_policy: Disable_SysFx (APO/Spatial bypass) on {device_id}: 0x{:08x}", hr_fx.0 as u32);
    Ok(report)
}

/// Read-only audit of Windows global audio hygiene (Communications ducking,
/// Mono audio) and optional virtual endpoint Hi-Fi settings (Exclusive Mode,
/// `Disable_SysFx`, native 2ch 24-bit 48000 Hz stereo format).
/// COM must be initialised on the calling thread.
pub fn audio_hygiene_audit(virtual_id: Option<&str>) -> AudioHygieneStatus {
    // UserDuckingPreference: 3 = "Do nothing" (0=mute, 1=80% reduce, 2=50% reduce, 3=do nothing)
    let duck = read_hkcu_dword(r"Software\Microsoft\Multimedia\Audio", "UserDuckingPreference").unwrap_or(3);
    // AccessibilityMonoMixState: 0 = Stereo (off), 1 = Mono (on)
    let mono = read_hkcu_dword(r"Software\Microsoft\Multimedia\Audio", "AccessibilityMonoMixState").unwrap_or(0);
    let vb_cfg = read_vb_cable_latency_config();
    let mut status = AudioHygieneStatus {
        communications_ducking_disabled: duck == 3,
        mono_audio_disabled: mono == 0,
        vb_cable_sr: vb_cfg.map(|(sr, _)| sr),
        vb_cable_latency_samples: vb_cfg.map(|(_, lat)| lat),
        ..Default::default()
    };
    if let Some(id) = virtual_id.filter(|s| !s.is_empty()) {
        let wid: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
        if let Ok(policy) = PolicyConfig::new() {
            // Note: Windows treats absent Exclusive Mode keys as enabled-by-default (1),
            // whereas explicit 0 disables them and explicit 1 guarantees enabled.
            status.virtual_exclusive_allowed =
                Some(policy_get_u32(&policy, &wid, false, &PKEY_AUDIO_ALLOW_EXCLUSIVE).unwrap_or(1) != 0);
            status.virtual_exclusive_priority =
                Some(policy_get_u32(&policy, &wid, false, &PKEY_AUDIO_EXCLUSIVE_PRIORITY).unwrap_or(1) != 0);
            status.virtual_sysfx_disabled =
                Some(policy_get_u32(&policy, &wid, true, &PKEY_AudioEndpoint_Disable_SysFx) == Some(1));
        }
        if let Ok(en) = enumerator()
            && let Ok(dev) = render_device(&en, Some(id))
        {
            // When the virtual endpoint is hidden while idle (`DEVICE_STATE_DISABLED`),
            // `IAudioClient::GetMixFormat` is unavailable, so verify its persisted
            // `PKEY_AudioEngine_DeviceFormat` directly without un-hiding it.
            // SAFETY: `dev` is a valid COM `IMMDevice`; read-only state query.
            let active = unsafe { dev.GetState() }.ok() == Some(DEVICE_STATE_ACTIVE);
            status.virtual_24bit_48khz_stereo = Some(if active {
                endpoint_already_stereo_format(&dev, 48_000, 24)
            } else {
                device_format_matches_stereo_pcm(&dev, 48_000, 24)
            });
        }
    }
    status
}

/// Applies transparent linear pre-mixer headroom (`max_scalar`, e.g. `0.97` = `-0.265 dBFS`)
/// ONLY to active non-system shared-mode sessions on `device_id` whose current
/// `ISimpleAudioVolume` exceeds `max_scalar`, preventing Windows' shared-mode
/// `CAudioLimiter` (`-0.14 dBFS` threshold) from introducing clipping/IMD distortion.
/// Never touches `Speakers (Realtek(R) Audio)`, never raises lowered app sliders,
/// and returns `(pid, original_volume)` pairs so [`restore_endpoint_sessions_volume`]
/// can cleanly restore them on disconnect. COM must be initialised.
pub fn cap_endpoint_sessions_for_limiter(device_id: &str, max_scalar: f32) -> Vec<(u32, f32)> {
    let mut adjusted = Vec::new();
    let max_scalar = max_scalar.clamp(0.5, 1.0);
    let Ok(en) = enumerator() else { return adjusted };
    let Ok(device) = render_device(&en, Some(device_id)) else { return adjusted };
    // SAFETY: activating IAudioSessionManager2 on a live render endpoint.
    let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else {
        return adjusted;
    };
    // SAFETY: plain COM calls on live session manager/enumerator.
    let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else { return adjusted };
    // SAFETY: `sessions` is a valid COM `IAudioSessionEnumerator`.
    let n = unsafe { sessions.GetCount() }.unwrap_or(0);
    for s in 0..n {
        // SAFETY: `s < n` is within `sessions` bounds.
        let Ok(control) = (unsafe { sessions.GetSession(s) }) else { continue };
        // SAFETY: `control` is a valid COM `IAudioSessionControl`.
        if unsafe { control.GetState() }.is_ok_and(|st| st == AudioSessionStateExpired) {
            continue;
        }
        let (Ok(control2), Ok(simple)) =
            (control.cast::<IAudioSessionControl2>(), control.cast::<ISimpleAudioVolume>())
        else {
            continue;
        };
        // SAFETY: `control2` is a valid COM `IAudioSessionControl2`.
        if unsafe { control2.IsSystemSoundsSession() } == S_OK {
            continue;
        }
        // SAFETY: `control2` is a valid COM `IAudioSessionControl2`.
        let pid = unsafe { control2.GetProcessId() }.unwrap_or(0);
        if pid == 0 {
            continue;
        }
        // SAFETY: `simple` is a valid COM `ISimpleAudioVolume`.
        let Ok(vol) = (unsafe { simple.GetMasterVolume() }) else { continue };
        // SAFETY: `simple` is valid; null event context GUID is permitted by WASAPI.
        if vol > max_scalar + 0.002 && unsafe { simple.SetMasterVolume(max_scalar, core::ptr::null()) }.is_ok() {
            adjusted.push((pid, vol));
        }
    }
    adjusted
}

/// Restores shared-mode sessions previously capped by [`cap_endpoint_sessions_for_limiter`]
/// back to their original volume, respecting any manual slider move the user made
/// away from `applied_scalar` during the session. COM must be initialised.
pub fn restore_endpoint_sessions_volume(device_id: &str, saved: &[(u32, f32)], applied_scalar: f32) {
    if saved.is_empty() || device_id.is_empty() {
        return;
    }
    let Ok(en) = enumerator() else { return };
    let Ok(device) = render_device(&en, Some(device_id)) else { return };
    // SAFETY: `device` is a valid COM `IMMDevice`; activates its session manager.
    let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else { return };
    // SAFETY: `manager` is a valid COM `IAudioSessionManager2`.
    let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else { return };
    // SAFETY: `sessions` is a valid COM `IAudioSessionEnumerator`.
    let n = unsafe { sessions.GetCount() }.unwrap_or(0);
    for s in 0..n {
        // SAFETY: `s < n` is within `sessions` bounds.
        let Ok(control) = (unsafe { sessions.GetSession(s) }) else { continue };
        let (Ok(control2), Ok(simple)) =
            (control.cast::<IAudioSessionControl2>(), control.cast::<ISimpleAudioVolume>())
        else {
            continue;
        };
        // SAFETY: `control2` is a valid COM `IAudioSessionControl2`.
        let pid = unsafe { control2.GetProcessId() }.unwrap_or(0);
        if let Some(&(_, orig)) = saved.iter().find(|&&(p, _)| p == pid)
            && let Ok(cur) = {
                // SAFETY: `simple` is a valid COM `ISimpleAudioVolume`.
                unsafe { simple.GetMasterVolume() }
            }
            && (cur - applied_scalar).abs() < 0.015
        {
            // SAFETY: `simple` is valid; null event context GUID is permitted by WASAPI.
            let _ = unsafe { simple.SetMasterVolume(orig.clamp(0.0, 1.0), core::ptr::null()) };
        }
    }
}

/// `{a8b865dd-2e3d-4094-ad97-e593a70c75d6}, 8` — immutable kernel driver service
/// name stored on MMDevice endpoints (e.g. `"VBAudioVACWDM"` for VB-CABLE).
const PKEY_DEVICE_DRIVER_SERVICE: PROPERTYKEY =
    PROPERTYKEY { fmtid: GUID::from_u128(0xa8b865dd_2e3d_4094_ad97_e593a70c75d6), pid: 8 };

/// Extracts the `{xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx}` GUID suffix from a
/// Windows MMDevice endpoint ID (`{0.0.0.00000000}.{guid}`).
pub fn extract_endpoint_guid(device_id: &str) -> Option<&str> {
    let (_, guid) = device_id.rsplit_once('.')?;
    if guid.starts_with('{') && guid.ends_with('}') && guid.len() == 38 { Some(guid) } else { None }
}

/// Formats the user-visible Windows playback endpoint name for a connected
/// headphone (e.g. `"Technics EAH-AZ80 (BlueCaster Hi-Fi)"`).
pub fn format_dynamic_endpoint_name(headphone_name: &str) -> String {
    let clean = headphone_name.trim();
    if clean.is_empty() {
        return STANDBY_VIRTUAL_ENDPOINT_NAME.to_string();
    }
    let clean_lower = clean.to_ascii_lowercase();
    if clean_lower.contains("(bluecaster hi-fi)") || clean_lower.contains("(bluetooth hi-fi)") {
        clean.to_string()
    } else {
        format!("{clean} ({VIRTUAL_ADAPTER_BRAND})")
    }
}

/// Checks via immutable MMDevice hardware properties (`VBAudioVACWDM` driver
/// service + `EndpointFormFactor::LineLevel (2)`) whether `device_id` is VB-CABLE's
/// clean 16ch render endpoint (remains true even after dynamically renaming the
/// endpoint to `"Technics EAH-AZ80 (BlueCaster Hi-Fi)"` or `"BlueCaster Hi-Fi Headphones"`).
/// COM must be initialised on the calling thread.
pub fn is_vbaudio_16ch_hardware(device_id: &str) -> bool {
    if device_id.is_empty() {
        return false;
    }
    let Ok(en) = enumerator() else { return false };
    let Ok(device) = render_device(&en, Some(device_id)) else { return false };
    // SAFETY: plain read-only property store query on a live MMDevice.
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return false;
    };
    let service = string_property(&store, &PKEY_DEVICE_DRIVER_SERVICE).unwrap_or_default();
    if !service.eq_ignore_ascii_case("VBAudioVACWDM") {
        return false;
    }
    // CABLE Input has FormFactor = 1 (Speakers), while CABLE In 16ch has FormFactor = 2 (LineLevel).
    u32_property(&store, &PKEY_AudioEndpoint_FormFactor) == Some(2)
}

/// Checks via immutable MMDevice hardware properties (`VBAudioVACWDM` driver
/// service + `EndpointFormFactor != LineLevel (2)`) whether `device_id` is
/// VB-CABLE's inferior `CABLE Input` render endpoint (never matches `CABLE In
/// 16ch`, `Speakers (Realtek(R) Audio)`, wired earphones, or Hi-Fi Cable).
/// COM must be initialised on the calling thread.
pub fn is_vbaudio_inferior_cable_input_hardware(device_id: &str) -> bool {
    if device_id.is_empty() {
        return false;
    }
    let Ok(en) = enumerator() else { return false };
    let Ok(device) = render_device(&en, Some(device_id)) else { return false };
    // SAFETY: plain read-only property store query on a live MMDevice.
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return false;
    };
    let service = string_property(&store, &PKEY_DEVICE_DRIVER_SERVICE).unwrap_or_default();
    if !service.eq_ignore_ascii_case("VBAudioVACWDM") {
        return false;
    }
    u32_property(&store, &PKEY_AudioEndpoint_FormFactor) != Some(2)
}

/// Writes a UTF-16 `REG_SZ` string value to HKLM `MMDevices\Audio\Render\<guid>\Properties`.
fn write_mmdevice_reg_str(endpoint_guid: &str, value_name: &str, value: &str) -> bool {
    let subkey =
        format!(r"SOFTWARE\Microsoft\Windows\CurrentVersion\MMDevices\Audio\Render\{endpoint_guid}\Properties");
    let mut hkey = HKEY::default();
    // SAFETY: NUL-terminated subkey string; key closed below if opened.
    let status =
        unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, &HSTRING::from(&subkey), Some(0), KEY_SET_VALUE, &mut hkey) };
    if status.is_err() {
        return false;
    }
    let wide: Vec<u16> = value.encode_utf16().chain(Some(0)).collect();
    // SAFETY: `wide` is a valid UTF-16 NUL-terminated buffer; byte slice length is exact.
    let bytes = unsafe { std::slice::from_raw_parts(wide.as_ptr().cast::<u8>(), wide.len() * 2) };
    // SAFETY: `hkey` is open for `KEY_SET_VALUE` and `bytes` is a NUL-terminated UTF-16 REG_SZ payload.
    let set_res = unsafe { RegSetValueExW(hkey, &HSTRING::from(value_name), Some(0), REG_SZ, Some(bytes)) };
    // SAFETY: `hkey` was opened by `RegOpenKeyExW` above and is closed once here.
    let _ = unsafe { RegCloseKey(hkey) };
    set_res.is_ok()
}

/// Sets a `VT_LPWSTR` string property on `store` without leaking or double-freeing.
fn set_store_string(store: &IPropertyStore, key: &PROPERTYKEY, text: &str) -> windows::core::Result<()> {
    let mut wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
    let mut pv = core::mem::ManuallyDrop::new(PROPVARIANT::default());
    // SAFETY: `ManuallyDrop` ensures Rust never invokes `PropVariantClear` on our
    // Vec-backed `PWSTR`; `wide` stays alive for the entire synchronous `SetValue` call.
    unsafe {
        let inner = &mut *pv.Anonymous.Anonymous;
        inner.vt = VT_LPWSTR;
        inner.Anonymous.pwszVal = PWSTR(wide.as_mut_ptr());
        store.SetValue(key, &*pv)
    }
}

/// Dynamically updates a Windows MMDevice render endpoint's friendly name so
/// Windows' Taskbar Volume Flyout and Sound settings display e.g.
/// **`Technics EAH-AZ80 (BlueCaster Hi-Fi)`** or **`Sony WH-1000XM4 (BlueCaster Hi-Fi)`**
/// (or **`BlueCaster Hi-Fi Headphones`** when standby/hidden).
///
/// Strategy:
/// 1. Writes `PKEY_AUDIO_ADAPTER_NAME` (`{b3f8fa53-...},6`) and `PKEY_Device_FriendlyName`
///    (`{a45c254e-...},14`) via `IMMDevice::OpenPropertyStore(STGM_READWRITE)` when permitted,
///    falling back to direct HKLM `MMDevices\Audio\Render\<guid>\Properties` writes when
///    running elevated so AudioSrv synthesizes `<device_desc> (<adapter_label>)`.
/// 2. Always commits `PKEY_Device_DeviceDesc` (`{a45c254e-...},2`) via `IPropertyStore::Commit()`
///    last so Windows AudioSrv immediately broadcasts `OnPropertyValueChanged` to `SndVolSSO.dll`.
///
/// COM must be initialised on the calling thread.
pub fn set_endpoint_friendly_name(
    device_id: &str,
    device_desc: &str,
    adapter_label: &str,
) -> windows::core::Result<()> {
    if device_id.is_empty() || device_desc.trim().is_empty() {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    let desc = device_desc.trim();
    let adapter = adapter_label.trim();
    let full =
        if adapter.is_empty() || desc.to_ascii_lowercase().contains(&format!("({})", adapter.to_ascii_lowercase())) {
            desc.to_string()
        } else {
            format!("{desc} ({adapter})")
        };

    let enumerator = enumerator()?;
    let device = render_device(&enumerator, Some(device_id))?;

    // Attempt COM STGM_READWRITE first; update registry for protected adapter/friendly keys if needed.
    // SAFETY: plain COM call on a live MMDevice.
    let store_res = unsafe { device.OpenPropertyStore(STGM_READWRITE) };
    let mut reg_wrote_adapter = false;
    if let Some(guid) = extract_endpoint_guid(device_id) {
        if !adapter.is_empty() {
            reg_wrote_adapter = write_mmdevice_reg_str(guid, "{b3f8fa53-0004-438e-9003-51a46e139bfc},6", adapter);
        }
        let _ = write_mmdevice_reg_str(guid, "{a45c254e-df1c-4efd-8020-67d146a850e0},14", &full);
    }

    match store_res {
        Ok(store) => {
            if !adapter.is_empty() {
                let _ = set_store_string(&store, &PKEY_AUDIO_ADAPTER_NAME, adapter);
            }
            let _ = set_store_string(&store, &PKEY_Device_FriendlyName, &full);
            let desc_res = set_store_string(&store, &PKEY_Device_DeviceDesc, desc);
            // SAFETY: commits property store updates and broadcasts live notification to AudioSrv / taskbar.
            let commit_res = unsafe { store.Commit() };
            tracing::info!(
                "audio_policy: renamed endpoint {device_id} -> \"{full}\" (com_desc={:?}, reg_adapter={reg_wrote_adapter}, commit={:?})",
                desc_res.is_ok(),
                commit_res.is_ok()
            );
            desc_res.or(commit_res)
        }
        Err(e) => {
            // Fallback: write DeviceDesc directly to HKLM if elevated without COM write access.
            if let Some(guid) = extract_endpoint_guid(device_id)
                && write_mmdevice_reg_str(guid, "{a45c254e-df1c-4efd-8020-67d146a850e0},2", desc)
            {
                tracing::info!("audio_policy: renamed endpoint {device_id} -> \"{full}\" via registry fallback");
                return Ok(());
            }
            tracing::debug!("audio_policy: OpenPropertyStore(STGM_READWRITE) failed for {device_id}: {e}");
            Err(e)
        }
    }
}

/// Enables (`visible = true`) or disables/hides (`visible = false`) an audio
/// endpoint via `IPolicyConfig::SetEndpointVisibility`. When enabling, waits
/// up to 2 s for Windows AudioSrv to bring the endpoint into `DEVICE_STATE_ACTIVE`
/// so callers can immediately configure format, switch default, or open capture.
/// COM must be initialised on the calling thread.
pub fn set_endpoint_visibility(device_id: &str, visible: bool) -> windows::core::Result<()> {
    if device_id.is_empty() {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    let enumerator = enumerator()?;
    let device = render_device(&enumerator, Some(device_id))?;
    // SAFETY: plain call on a live device.
    let current = unsafe { device.GetState() }.ok();
    if visible && current == Some(DEVICE_STATE_ACTIVE) {
        tracing::debug!("audio_policy: endpoint {device_id} is already visible/active");
        return Ok(());
    }
    if !visible && current == Some(DEVICE_STATE_DISABLED) {
        tracing::debug!("audio_policy: endpoint {device_id} is already hidden/disabled");
        return Ok(());
    }
    let policy =
        PolicyConfig::new().inspect_err(|e| tracing::debug!("audio_policy: IPolicyConfig unavailable: {e}"))?;
    let wid: Vec<u16> = device_id.encode_utf16().chain(Some(0)).collect();
    let hr = policy.set_endpoint_visibility(&wid, visible);
    tracing::info!(
        "audio_policy: SetEndpointVisibility({device_id}, visible={visible}) -> HRESULT 0x{:08x}",
        hr.0 as u32
    );
    hr.ok()?;
    let wanted = if visible { DEVICE_STATE_ACTIVE } else { DEVICE_STATE_DISABLED };
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if let Ok(dev) = render_device(&enumerator, Some(device_id))
            // SAFETY: plain call on a live device.
            && unsafe { dev.GetState() }.ok() == Some(wanted)
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    Ok(())
}

/// Checks whether `device`'s persisted `PKEY_AudioEngine_DeviceFormat` matches
/// 2-channel stereo PCM at `sample_rate` Hz / `bits_per_sample`-bit (works even
/// when the endpoint is `DEVICE_STATE_DISABLED` while hidden between sessions).
fn device_format_matches_stereo_pcm(device: &IMMDevice, sample_rate: u32, bits_per_sample: u16) -> bool {
    // SAFETY: plain call on a live device.
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return false;
    };
    // SAFETY: valid PROPERTYKEY; cleared below.
    let Ok(mut v) = (unsafe { store.GetValue(&PKEY_AudioEngine_DeviceFormat) }) else {
        return false;
    };
    // SAFETY: union fields accessed only after verifying VT_BLOB and byte length.
    let dev_ok = unsafe {
        let inner = &v.Anonymous.Anonymous;
        let blob = inner.Anonymous.blob;
        if inner.vt == VT_BLOB && !blob.pBlobData.is_null() && blob.cbSize as usize >= size_of::<WAVEFORMATEX>() {
            let wf = blob.pBlobData.cast::<WAVEFORMATEX>().read_unaligned();
            let valid = if blob.cbSize as usize >= size_of::<WaveFormatExtensible>() {
                let ext = blob.pBlobData.cast::<WaveFormatExtensible>().read_unaligned();
                if ext.valid_bits_per_sample > 0 { ext.valid_bits_per_sample } else { wf.wBitsPerSample }
            } else {
                wf.wBitsPerSample
            };
            wf.nChannels == 2 && wf.nSamplesPerSec == sample_rate && valid == bits_per_sample
        } else {
            false
        }
    };
    // SAFETY: balances GetValue once.
    let _ = unsafe { PropVariantClear(&mut v) };
    dev_ok
}

/// Checks whether a render endpoint's device format (`PKEY_AudioEngine_DeviceFormat`)
/// and shared-mode mix format (`IAudioClient::GetMixFormat`) already match the
/// requested stereo PCM parameters (`2 ch`, `sample_rate`, `bits_per_sample`).
fn endpoint_already_stereo_format(device: &IMMDevice, sample_rate: u32, bits_per_sample: u16) -> bool {
    if !device_format_matches_stereo_pcm(device, sample_rate, bits_per_sample) {
        return false;
    }
    // SAFETY: activating IAudioClient on a live device.
    let Ok(client) = (unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }) else {
        return false;
    };
    // SAFETY: plain call on a live IAudioClient; pointer freed with CoTaskMemFree below.
    let Ok(mix_ptr) = (unsafe { client.GetMixFormat() }) else {
        return false;
    };
    // SAFETY: GetMixFormat returned a valid WAVEFORMATEX pointer.
    let mix = unsafe { mix_ptr.read_unaligned() };
    // SAFETY: allocated by COM for us; freed once.
    unsafe { CoTaskMemFree(Some(mix_ptr as *const c_void)) };
    mix.nChannels == 2 && mix.nSamplesPerSec == sample_rate
}

/// Configures a render endpoint's default device format and shared-mode mix
/// format via `IPolicyConfig::SetDeviceFormat` to clean **2-channel stereo,
/// 24-bit, 48000 Hz** (skipping the write when the endpoint is already set to
/// that exact stereo format). COM must be initialised on the calling thread.
pub fn set_device_stereo_24bit_48khz(device_id: &str) -> windows::core::Result<()> {
    set_device_format_stereo_pcm(device_id, 48_000, 24)
}

/// Configures a render endpoint's default device format and shared-mode mix
/// format via `IPolicyConfig::SetDeviceFormat` to 2-channel stereo PCM at
/// `sample_rate` Hz / `bits_per_sample`-bit. COM must be initialised.
pub fn set_device_format_stereo_pcm(
    device_id: &str,
    sample_rate: u32,
    bits_per_sample: u16,
) -> windows::core::Result<()> {
    if device_id.is_empty() {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    let enumerator = enumerator()?;
    let device = render_device(&enumerator, Some(device_id))?;
    if endpoint_already_stereo_format(&device, sample_rate, bits_per_sample) {
        tracing::debug!(
            "audio_policy: {device_id} already configured as 2ch {bits_per_sample}-bit {sample_rate} Hz stereo"
        );
        return Ok(());
    }
    let policy =
        PolicyConfig::new().inspect_err(|e| tracing::debug!("audio_policy: IPolicyConfig unavailable: {e}"))?;
    let wid: Vec<u16> = device_id.encode_utf16().chain(Some(0)).collect();
    let mut endpoint_fmt = build_stereo_extensible(sample_rate, bits_per_sample, KSDATAFORMAT_SUBTYPE_PCM);
    let mut mix_fmt = build_stereo_extensible(sample_rate, 32, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
    let hr = policy.set_device_format(
        &wid,
        core::ptr::addr_of_mut!(endpoint_fmt).cast::<WAVEFORMATEX>(),
        core::ptr::addr_of_mut!(mix_fmt).cast::<WAVEFORMATEX>(),
    );
    tracing::info!(
        "audio_policy: SetDeviceFormat({device_id}, 2ch {bits_per_sample}-bit {sample_rate} Hz stereo) -> HRESULT 0x{:08x}",
        hr.0 as u32
    );
    hr.ok()
}

/// Make `device_id` the default output device for the Console and
/// Multimedia roles, as v1 does (Communications is left alone, so calls keep
/// their own device). COM must be initialised on the calling thread.
///
/// This changes a system-wide user setting.
pub fn set_default_endpoint(device_id: &str) -> windows::core::Result<()> {
    if device_id.is_empty() {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    let policy =
        PolicyConfig::new().inspect_err(|e| tracing::debug!("audio_policy: IPolicyConfig unavailable: {e}"))?;
    if tracing::enabled!(tracing::Level::DEBUG) {
        let previous = enumerator()
            .and_then(|en| render_device(&en, None))
            .and_then(|d| endpoint_id(&d))
            .unwrap_or_else(|e| format!("(none: {e})"));
        tracing::debug!("audio_policy: default output {previous} -> {device_id}");
    }
    let wid: Vec<u16> = device_id.encode_utf16().chain(Some(0)).collect();
    let hr_console = policy.set_default_endpoint(&wid, eConsole);
    let hr_multimedia = policy.set_default_endpoint(&wid, eMultimedia);
    tracing::debug!(
        "audio_policy: SetDefaultEndpoint eConsole 0x{:08x}, eMultimedia 0x{:08x}",
        hr_console.0 as u32,
        hr_multimedia.0 as u32
    );
    if hr_console.is_err() || hr_multimedia.is_err() {
        tracing::warn!(
            "SetDefaultEndpoint failed: eConsole=0x{:08x}, eMultimedia=0x{:08x}",
            hr_console.0 as u32,
            hr_multimedia.0 as u32
        );
    }
    hr_console.ok()?;
    hr_multimedia.ok()
}

/// A role Windows keeps a default device for
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EndpointRole {
    Console,
    Multimedia,
    /// What call apps (Teams, Discord, ...) use by default
    Communications,
}

impl EndpointRole {
    pub const ALL: [EndpointRole; 3] = [EndpointRole::Console, EndpointRole::Multimedia, EndpointRole::Communications];

    fn erole(self) -> ERole {
        match self {
            EndpointRole::Console => eConsole,
            EndpointRole::Multimedia => eMultimedia,
            EndpointRole::Communications => eCommunications,
        }
    }
}

/// Make the capture endpoint `device_id` the default input device for
/// `role`. COM must be initialised on the calling thread.
///
/// This changes a system-wide user setting.
pub fn set_default_capture_endpoint(device_id: &str, role: EndpointRole) -> windows::core::Result<()> {
    if device_id.is_empty() {
        return Err(windows::Win32::Foundation::E_INVALIDARG.into());
    }
    let policy =
        PolicyConfig::new().inspect_err(|e| tracing::debug!("audio_policy: IPolicyConfig unavailable: {e}"))?;
    let wid: Vec<u16> = device_id.encode_utf16().chain(Some(0)).collect();
    let hr = policy.set_default_endpoint(&wid, role.erole());
    tracing::debug!("audio_policy: default input {device_id} ({role:?}): 0x{:08x}", hr.0 as u32);
    hr.ok()
}

/// The default capture endpoint for `role`; None when Windows has none.
/// COM must be initialised on the calling thread.
pub fn default_capture_endpoint(role: EndpointRole) -> windows::core::Result<Option<String>> {
    let enumerator = enumerator()?;
    // SAFETY: plain call on a live enumerator.
    match unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, role.erole()) } {
        Ok(device) => endpoint_id(&device).map(Some),
        // E_NOTFOUND: no capture endpoint at all
        Err(e) if e.code().0 as u32 == 0x8007_0490 => Ok(None),
        Err(e) => Err(e),
    }
}

/// The capture endpoint paired with the render endpoint `render_device_id`
/// ("CABLE Output" for "CABLE Input"; same container, else same adapter
/// name): the first one, None when none is. COM must be initialised on the
/// calling thread.
pub fn paired_capture_endpoint(render_device_id: &str) -> windows::core::Result<Option<String>> {
    let Some(captures) = paired_captures(render_device_id)? else { return Ok(None) };
    Ok(captures.iter().find_map(|d| endpoint_id(d).ok()))
}

// ---------------------------------------------------------------------------
// Device helpers
// ---------------------------------------------------------------------------

fn enumerator() -> windows::core::Result<IMMDeviceEnumerator> {
    // SAFETY: creating an in-process COM object; COM is initialised (the
    // callers' contract).
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

/// A render endpoint by ID, or the default one (Console role) for None
fn render_device(enumerator: &IMMDeviceEnumerator, device_id: Option<&str>) -> windows::core::Result<IMMDevice> {
    match device_id {
        Some(id) => {
            let wid: Vec<u16> = id.encode_utf16().chain(Some(0)).collect();
            // SAFETY: `wid` is NUL-terminated and outlives the call.
            unsafe { enumerator.GetDevice(PCWSTR(wid.as_ptr())) }
        }
        // SAFETY: plain call on a live enumerator.
        None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) },
    }
}

fn endpoint_id(device: &IMMDevice) -> windows::core::Result<String> {
    // SAFETY: plain call on a live device; the returned string is ours.
    let pwstr = unsafe { device.GetId()? };
    // SAFETY: GetId returned a valid NUL-terminated string.
    let id = unsafe { pwstr.to_string() };
    // SAFETY: the string was allocated by COM for us and is freed once.
    unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
    id.map_err(|_| windows::Win32::Foundation::E_UNEXPECTED.into())
}

// ---------------------------------------------------------------------------
// Endpoint volume
// ---------------------------------------------------------------------------

/// Private event context GUID tagged on BlueCaster's own `IAudioEndpointVolume`
/// writes so `IAudioEndpointVolumeCallback::OnNotify` can tell BlueCaster's
/// synced writes (`is_self = true`) apart from user actions via the Windows
/// taskbar speaker slider or keyboard volume/mute keys (`is_self = false`).
const BLUECASTER_VOLUME_CONTEXT: GUID = GUID::from_u128(0xbc10_a2d9_4e7b_4c5a_8f32_71e5_90d4_21c8);

/// Payload extracted from `IAudioEndpointVolumeCallback::OnNotify`.
#[derive(Clone, Copy, Debug)]
pub struct VolumeNotify {
    pub muted: bool,
    pub master_volume: f32,
    /// True when this change was written by BlueCaster's own `EndpointVolume`.
    pub is_self: bool,
}

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeCallback {
    notify: Box<dyn Fn(VolumeNotify) + Send + Sync>,
}

// Called on Windows' audio notification thread: must return promptly and never
// call back into `IAudioEndpointVolume` (signal a condvar/channel instead).
impl IAudioEndpointVolumeCallback_Impl for VolumeCallback_Impl {
    fn OnNotify(&self, pnotify: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if !pnotify.is_null() {
            // SAFETY: Windows provides a valid `AUDIO_VOLUME_NOTIFICATION_DATA`
            // pointer for the duration of `OnNotify`.
            let data = unsafe { &*pnotify };
            (self.notify)(VolumeNotify {
                muted: data.bMuted.as_bool(),
                master_volume: data.fMasterVolume,
                is_self: data.guidEventContext == BLUECASTER_VOLUME_CONTEXT,
            });
        }
        Ok(())
    }
}

/// Active `IAudioEndpointVolumeCallback` registration; unregisters on `Drop`.
/// `!Send`: create and drop on the same COM-initialized thread as its endpoint.
pub struct EndpointVolumeWatch {
    volume: IAudioEndpointVolume,
    callback: IAudioEndpointVolumeCallback,
    _not_send: PhantomData<*const ()>,
}

impl Drop for EndpointVolumeWatch {
    fn drop(&mut self) {
        // SAFETY: unregisters the exact callback registered in `EndpointVolume::watch`.
        if let Err(e) = unsafe { self.volume.UnregisterControlChangeNotify(&self.callback) } {
            tracing::debug!("audio_policy: UnregisterControlChangeNotify failed: HRESULT 0x{:08x}", e.code().0 as u32);
        }
    }
}

/// Master volume and mute of one render endpoint (IAudioEndpointVolume).
///
/// Bound to the device it was opened on: with `None`, the device that was
/// the default when it was opened. To follow the default device, compare
/// [`EndpointVolume::device_id`] with the current default and reopen.
/// `!Send`: use it on the thread that opened it, with COM initialised
/// there for its lifetime.
#[derive(Debug)]
pub struct EndpointVolume {
    volume: IAudioEndpointVolume,
    id: String,
}

impl EndpointVolume {
    pub fn open(device_id: Option<&str>) -> windows::core::Result<EndpointVolume> {
        let enumerator = enumerator()?;
        let device = render_device(&enumerator, device_id)?;
        let id = endpoint_id(&device)?;
        // SAFETY: activating a documented endpoint service on a live device.
        let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None)? };
        tracing::trace!("audio_policy: endpoint volume opened on {id} (asked for {device_id:?})");
        Ok(EndpointVolume { volume, id })
    }

    /// Registers an `IAudioEndpointVolumeCallback` on this endpoint so user
    /// drags on the Windows taskbar speaker slider and native volume/mute keys
    /// fire `on_notify` immediately (<1 ms). `on_notify` must only signal and
    /// never call COM methods directly.
    pub fn watch(
        &self,
        on_notify: impl Fn(VolumeNotify) + Send + Sync + 'static,
    ) -> windows::core::Result<EndpointVolumeWatch> {
        let callback: IAudioEndpointVolumeCallback = VolumeCallback { notify: Box::new(on_notify) }.into();
        // SAFETY: `self.volume` and `callback` are live COM interfaces; balanced
        // by `UnregisterControlChangeNotify` in `EndpointVolumeWatch::drop`.
        unsafe { self.volume.RegisterControlChangeNotify(&callback)? };
        Ok(EndpointVolumeWatch { volume: self.volume.clone(), callback, _not_send: PhantomData })
    }

    /// The endpoint ID this volume belongs to
    pub fn device_id(&self) -> &str {
        &self.id
    }

    /// Master volume as the scalar the Windows slider shows, 0.0..=1.0
    pub fn volume(&self) -> windows::core::Result<f32> {
        // SAFETY: plain call on a live interface.
        unsafe { self.volume.GetMasterVolumeLevelScalar() }
    }

    /// Set the master volume scalar (clamped to 0.0..=1.0), tagged with
    /// `BLUECASTER_VOLUME_CONTEXT` so Windows Shell updates the taskbar slider
    /// while our own `OnNotify` recognizes BlueCaster's writes.
    pub fn set_volume(&self, level: f32) -> windows::core::Result<()> {
        let level = if level.is_nan() { 0.0 } else { level.clamp(0.0, 1.0) };
        tracing::trace!("audio_policy: volume of {} set to {level:.3}", self.id);
        // SAFETY: plain call with a static context GUID.
        unsafe { self.volume.SetMasterVolumeLevelScalar(level, &BLUECASTER_VOLUME_CONTEXT) }
    }

    pub fn muted(&self) -> windows::core::Result<bool> {
        // SAFETY: plain call on a live interface.
        Ok(unsafe { self.volume.GetMute()? }.as_bool())
    }

    pub fn set_muted(&self, muted: bool) -> windows::core::Result<()> {
        tracing::trace!("audio_policy: mute of {} set to {muted}", self.id);
        // SAFETY: plain call with a static context GUID.
        unsafe { self.volume.SetMute(muted, &BLUECASTER_VOLUME_CONTEXT) }
    }
}

// ---------------------------------------------------------------------------
// Endpoint properties
// ---------------------------------------------------------------------------

/// Endpoint properties that hint at a virtual device (v1's
/// is_virtual_device heuristic reads these after the name patterns)
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EndpointHints {
    /// PKEY_AudioEndpoint_FormFactor (EndpointFormFactor; 8 = Unknown)
    pub form_factor: Option<u32>,
    /// PKEY_Device_ContainerId as a u128 (GUID::to_u128)
    pub container_id: Option<u128>,
}

/// Read the [`EndpointHints`] of a render or capture endpoint. COM must be
/// initialised on the calling thread.
pub fn endpoint_hints(device_id: &str) -> windows::core::Result<EndpointHints> {
    let enumerator = enumerator()?;
    let device = render_device(&enumerator, Some(device_id))?;
    // SAFETY: plain call on a live device.
    let store = unsafe { device.OpenPropertyStore(STGM_READ)? };
    let read = |key: &PROPERTYKEY| -> Option<PROPVARIANT> {
        // SAFETY: `key` is a valid PROPERTYKEY; the value is ours to clear.
        unsafe { store.GetValue(key) }.ok()
    };
    let mut hints = EndpointHints::default();
    if let Some(mut v) = read(&PKEY_AudioEndpoint_FormFactor) {
        // SAFETY: `v` is an initialised PROPVARIANT; VT_EMPTY (property not
        // set) makes the conversion fail, which reads as "unknown".
        hints.form_factor = unsafe { PropVariantToUInt32(&v) }.ok();
        // SAFETY: clears the value GetValue gave us, once.
        let _ = unsafe { PropVariantClear(&mut v) };
    }
    if let Some(mut v) = read(&PKEY_Device_ContainerId) {
        // SAFETY: as above, for a VT_CLSID value.
        hints.container_id = unsafe { PropVariantToGUID(&v) }.ok().map(|g| g.to_u128());
        // SAFETY: clears the value GetValue gave us, once.
        let _ = unsafe { PropVariantClear(&mut v) };
    }
    tracing::trace!("audio_policy: hints of {device_id}: {hints:?}");
    Ok(hints)
}

// ---------------------------------------------------------------------------
// Audio sessions
// ---------------------------------------------------------------------------

/// A session on the default output device
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputSession {
    pub process_id: u32,
    pub system_sounds: bool,
    /// 0.0-1.0
    pub volume: f32,
    pub muted: bool,
}

/// The sessions on the default output device, without expired ones. COM must
/// be initialised on the calling thread.
fn default_output_sessions() -> windows::core::Result<Vec<(OutputSession, ISimpleAudioVolume)>> {
    let enumerator = enumerator()?;
    // SAFETY: plain call on a live enumerator.
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole)? };
    // SAFETY: activating a documented endpoint service on a live device.
    let manager = unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)? };
    // SAFETY: plain call on a live session manager.
    let sessions = unsafe { manager.GetSessionEnumerator()? };
    // SAFETY: plain call on a live session enumerator.
    let n = unsafe { sessions.GetCount()? };
    let mut out = Vec::new();
    for s in 0..n {
        // SAFETY: `s` is within the enumerator's count.
        let Ok(control) = (unsafe { sessions.GetSession(s) }) else {
            continue;
        };
        // SAFETY: plain call on a live session control.
        if unsafe { control.GetState() }.is_ok_and(|state| state == AudioSessionStateExpired) {
            continue;
        }
        let (Ok(control2), Ok(simple)) =
            (control.cast::<IAudioSessionControl2>(), control.cast::<ISimpleAudioVolume>())
        else {
            continue;
        };
        // SAFETY: plain calls on live session interfaces.
        let session = unsafe {
            OutputSession {
                process_id: control2.GetProcessId().unwrap_or(0),
                system_sounds: control2.IsSystemSoundsSession() == S_OK,
                volume: simple.GetMasterVolume().unwrap_or(1.0),
                muted: simple.GetMute().is_ok_and(|m| m.as_bool()),
            }
        };
        out.push((session, simple));
    }
    Ok(out)
}

/// The sessions on the default output device. COM must be initialised on the
/// calling thread.
pub fn output_sessions() -> windows::core::Result<Vec<OutputSession>> {
    Ok(default_output_sessions()?.into_iter().map(|(s, _)| s).collect())
}

/// Sets the volume (0.0-1.0) and / or the mute of the sessions `which` picks;
/// returns how many. COM must be initialised on the calling thread.
pub fn set_output_sessions(
    which: impl Fn(&OutputSession) -> bool,
    volume: Option<f32>,
    muted: Option<bool>,
) -> windows::core::Result<usize> {
    let mut count = 0;
    for (session, simple) in default_output_sessions()? {
        if !which(&session) {
            continue;
        }
        if let Some(v) = volume {
            // SAFETY: plain call on a live interface; no event context.
            unsafe { simple.SetMasterVolume(v, core::ptr::null())? };
        }
        if let Some(m) = muted {
            // SAFETY: plain call on a live interface; no event context.
            unsafe { simple.SetMute(m, core::ptr::null())? };
        }
        count += 1;
    }
    Ok(count)
}

/// Process IDs of the app audio sessions on all active output devices, in
/// enumeration order, with duplicates (one per session). Leaves out the
/// system sounds session. COM must be initialised on the calling thread.
pub fn session_process_ids() -> windows::core::Result<Vec<u32>> {
    let enumerator = enumerator()?;
    // SAFETY: plain call on a live enumerator.
    let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)? };
    // SAFETY: plain call on a live collection.
    let count = unsafe { devices.GetCount()? };
    let mut pids = Vec::new();
    for i in 0..count {
        // SAFETY: `i` is within the collection's count.
        let Ok(device) = (unsafe { devices.Item(i) }) else {
            continue;
        };
        // SAFETY: activating a documented endpoint service on a live device.
        let Ok(manager) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }) else {
            continue;
        };
        // SAFETY: plain call on a live session manager.
        let Ok(sessions) = (unsafe { manager.GetSessionEnumerator() }) else {
            continue;
        };
        // SAFETY: plain call on a live session enumerator.
        let n = unsafe { sessions.GetCount() }.unwrap_or(0);
        for s in 0..n {
            // SAFETY: `s` is within the enumerator's count.
            let Ok(control) = (unsafe { sessions.GetSession(s) }) else {
                continue;
            };
            let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                continue;
            };
            // S_OK = the system sounds session, not an app
            // SAFETY: plain call on a live session control.
            if unsafe { control2.IsSystemSoundsSession() } == S_OK {
                continue;
            }
            // A session shared by several processes returns
            // AUDCLNT_S_NO_SINGLE_PROCESS, a success code, with one of them
            // SAFETY: plain call on a live session control.
            if let Ok(pid) = unsafe { control2.GetProcessId() }
                && pid != 0
            {
                pids.push(pid);
            }
        }
    }
    tracing::trace!("audio_policy: {count} output device(s), app sessions of {pids:?}");
    Ok(pids)
}

// ---------------------------------------------------------------------------
// Recording from a render endpoint's capture side
// ---------------------------------------------------------------------------

/// What pairs a render endpoint with capture endpoints
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Pairing {
    /// PKEY_Device_ContainerId; None for the null / all-zero container
    /// (internal and software devices share it, so it pairs nothing)
    container: Option<u128>,
    /// PKEY_DeviceInterface_FriendlyName: the adapter's name ("VB-Audio
    /// Virtual Cable" for both "CABLE Input" and "CABLE Output")
    adapter: Option<String>,
    /// Immutable driver service (`{a8b865dd-...},8`, e.g. `"VBAudioVACWDM"`):
    /// keeps `CABLE In 16ch` paired with `CABLE Output` for WASAPI Exclusive
    /// Mode passthrough even after dynamically renaming the playback endpoint
    /// to `<Headphone> (BlueCaster Hi-Fi)`.
    driver_service: Option<String>,
}

/// The null container {00000000-0000-0000-ffff-ffffffffffff}
const NULL_CONTAINER: u128 = 0x0000_0000_0000_0000_ffff_ffff_ffff_ffff;

/// The capture endpoints (indices into `captures`) paired with `render`:
/// those in the render endpoint's container; else those of the same adapter;
/// else (for virtual audio cables whose playback adapter label was renamed)
/// those sharing the immutable virtual cable driver service (`VBAudioVACWDM`).
fn paired(render: &Pairing, captures: &[Pairing]) -> Vec<usize> {
    let which = |f: &dyn Fn(&Pairing) -> bool| -> Vec<usize> {
        captures.iter().enumerate().filter(|(_, c)| f(c)).map(|(i, _)| i).collect()
    };
    let same_container = match render.container {
        Some(id) => which(&|c| c.container == Some(id)),
        None => Vec::new(),
    };
    if !same_container.is_empty() {
        return same_container;
    }
    let same_adapter = match render.adapter.as_deref() {
        Some(name) => which(&|c| c.adapter.as_deref() == Some(name)),
        None => Vec::new(),
    };
    if !same_adapter.is_empty() {
        return same_adapter;
    }
    match render.driver_service.as_deref() {
        Some(svc) if svc.eq_ignore_ascii_case("VBAudioVACWDM") => {
            which(&|c| c.driver_service.as_deref().is_some_and(|s| s.eq_ignore_ascii_case(svc)))
        }
        _ => Vec::new(),
    }
}

fn pairing(device: &IMMDevice) -> Pairing {
    // SAFETY: plain call on a live device.
    let Ok(store) = (unsafe { device.OpenPropertyStore(STGM_READ) }) else {
        return Pairing::default();
    };
    let read = |key: &PROPERTYKEY| -> Option<PROPVARIANT> {
        // SAFETY: `key` is a valid PROPERTYKEY; the value is ours to clear.
        unsafe { store.GetValue(key) }.ok()
    };
    let mut out = Pairing::default();
    if let Some(mut v) = read(&PKEY_Device_ContainerId) {
        // SAFETY: an initialised PROPVARIANT (VT_CLSID; VT_EMPTY fails).
        out.container =
            unsafe { PropVariantToGUID(&v) }.ok().map(|g| g.to_u128()).filter(|&id| id != 0 && id != NULL_CONTAINER);
        // SAFETY: clears the value GetValue gave us, once.
        let _ = unsafe { PropVariantClear(&mut v) };
    }
    out.adapter = string_property(&store, &PKEY_DeviceInterface_FriendlyName);
    out.driver_service = string_property(&store, &PKEY_DEVICE_DRIVER_SERVICE);
    out
}

/// A `u32` property of an endpoint's store (None when missing or not numeric)
fn u32_property(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<u32> {
    // SAFETY: `key` is a valid PROPERTYKEY; the value is ours to clear.
    let mut v = unsafe { store.GetValue(key) }.ok()?;
    let out = propvariant_to_u32(&v);
    // SAFETY: clears the value GetValue gave us, once.
    let _ = unsafe { PropVariantClear(&mut v) };
    out
}

/// A string property of an endpoint's store (None when missing or blank)
fn string_property(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: `key` is a valid PROPERTYKEY; the value is ours to clear.
    let mut v = unsafe { store.GetValue(key) }.ok()?;
    let mut out = None;
    // SAFETY: an initialised PROPVARIANT (VT_LPWSTR; VT_EMPTY fails).
    if let Ok(pwstr) = unsafe { PropVariantToStringAlloc(&v) } {
        // SAFETY: a valid NUL-terminated string from COM.
        out = unsafe { pwstr.to_string() }.ok().filter(|s| !s.trim().is_empty());
        // SAFETY: allocated by COM for us, freed once.
        unsafe { CoTaskMemFree(Some(pwstr.0 as *const c_void)) };
    }
    // SAFETY: clears the value GetValue gave us, once.
    let _ = unsafe { PropVariantClear(&mut v) };
    out
}

/// The sample rate of the format Windows runs an endpoint in
/// (PKEY_AudioEngine_DeviceFormat, the Sound settings' "Default Format": a
/// VT_BLOB holding a WAVEFORMATEX or WAVEFORMATEXTENSIBLE)
fn format_rate(store: &IPropertyStore) -> Option<u32> {
    // SAFETY: a valid PROPERTYKEY; the value is ours to clear.
    let mut v = unsafe { store.GetValue(&PKEY_AudioEngine_DeviceFormat) }.ok()?;
    // SAFETY: the union is read as a blob only when its type says it is one;
    // the blob's bytes are read within its size, before the value is cleared.
    let rate = unsafe {
        let inner = &v.Anonymous.Anonymous;
        let blob = inner.Anonymous.blob;
        (inner.vt == VT_BLOB && !blob.pBlobData.is_null() && blob.cbSize as usize >= size_of::<WAVEFORMATEX>())
            .then(|| blob.pBlobData.cast::<WAVEFORMATEX>().read_unaligned().nSamplesPerSec)
    };
    // SAFETY: clears the value GetValue gave us, once.
    let _ = unsafe { PropVariantClear(&mut v) };
    rate.filter(|&r| r > 0)
}

/// A render endpoint's recording side: its friendly name, the sample rate
/// Windows runs it at and whether it is Windows' default input
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureSide {
    pub name: Option<String>,
    pub rate: Option<u32>,
    /// Windows' default input (Console role)
    pub is_default: bool,
}

/// The recording side of each render endpoint in `render_ids`: the capture
/// endpoint paired with it ("CABLE Output (VB-Audio Virtual Cable)" for
/// "CABLE Input"; same container, else same adapter name), None where none
/// is. What apps pick as the microphone when the headset microphone is
/// rendered to that endpoint.
pub fn paired_capture_sides(render_ids: &[String]) -> windows::core::Result<Vec<Option<CaptureSide>>> {
    let enumerator = enumerator()?;
    // SAFETY: plain call on a live enumerator.
    let devices = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
    // SAFETY: plain call on a live collection.
    let count = unsafe { devices.GetCount()? };
    let default = default_capture_endpoint(EndpointRole::Console).ok().flatten();
    let mut captures = Vec::new();
    for i in 0..count {
        // SAFETY: `i` is within the collection's count.
        let Ok(device) = (unsafe { devices.Item(i) }) else { continue };
        // SAFETY: plain call on a live device.
        let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok();
        let side = CaptureSide {
            name: store.as_ref().and_then(|s| string_property(s, &PKEY_Device_FriendlyName)),
            rate: store.as_ref().and_then(format_rate),
            is_default: default.is_some() && endpoint_id(&device).ok() == default,
        };
        captures.push((pairing(&device), side));
    }
    let keys: Vec<Pairing> = captures.iter().map(|(p, _)| p.clone()).collect();
    Ok(render_ids
        .iter()
        .map(|id| {
            let render = pairing(&render_device(&enumerator, Some(id)).ok()?);
            // Several (one adapter with more cables): the first named one
            paired(&render, &keys).into_iter().map(|i| &captures[i].1).find(|c| c.name.is_some()).cloned()
        })
        .collect())
}

/// Whether a session on `device` records (AudioSessionStateActive), this
/// process's own left out
fn recording(device: &IMMDevice) -> windows::core::Result<bool> {
    Ok(!recording_pids(device, true)?.is_empty())
}

/// The processes of the sessions on `device` that record, this process's own
/// left out (0: a session that names none); `first`: stop at the first one
fn recording_pids(device: &IMMDevice, first: bool) -> windows::core::Result<Vec<u32>> {
    // SAFETY: activating a documented endpoint service on a live device.
    let manager = unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)? };
    session_pids(&manager, first)
}

/// [`recording_pids`] of a session manager
fn session_pids(manager: &IAudioSessionManager2, first: bool) -> windows::core::Result<Vec<u32>> {
    let own = std::process::id();
    let mut out = Vec::new();
    // SAFETY: plain call on a live session manager.
    let sessions = unsafe { manager.GetSessionEnumerator()? };
    // SAFETY: plain call on a live session enumerator.
    let n = unsafe { sessions.GetCount()? };
    for s in 0..n {
        // SAFETY: `s` is within the enumerator's count.
        let Ok(control) = (unsafe { sessions.GetSession(s) }) else {
            continue;
        };
        // SAFETY: plain call on a live session control.
        if !unsafe { control.GetState() }.is_ok_and(|state| state == AudioSessionStateActive) {
            continue;
        }
        // A session of several processes answers with one of them
        let pid = control
            .cast::<IAudioSessionControl2>()
            .ok()
            // SAFETY: plain call on a live session control.
            .and_then(|c| unsafe { c.GetProcessId() }.ok());
        if pid != Some(own) {
            out.push(pid.unwrap_or(0));
            if first {
                break;
            }
        }
    }
    Ok(out)
}

/// Whether an application records from the capture endpoints paired with
/// the render endpoint `render_device_id` (a virtual cable's "CABLE Output"
/// for its "CABLE Input"): an audio session on one of them in the Active
/// state, this process's own left out.
///
/// Paired: the active capture endpoints in the render endpoint's container
/// (PKEY_Device_ContainerId; the null container of internal and software
/// devices pairs nothing), else those of the same adapter
/// (PKEY_DeviceInterface_FriendlyName). `Ok(None)`: no capture endpoint is
/// paired with it. An error: the render endpoint or the capture endpoints
/// cannot be read. COM must be initialised on the calling thread.
pub fn capture_sessions_active(render_device_id: &str) -> windows::core::Result<Option<bool>> {
    let Some(captures) = paired_captures(render_device_id)? else { return Ok(None) };
    for (i, device) in captures.iter().enumerate() {
        // A capture endpoint whose sessions cannot be read counts as idle
        match recording(device) {
            Ok(true) => return Ok(Some(true)),
            Ok(false) => {}
            Err(e) => tracing::trace!("audio_policy: sessions of paired capture endpoint {i}: {e}"),
        }
    }
    Ok(Some(false))
}

/// [`capture_sessions_active`] for polling often: the capture endpoints
/// paired with a render endpoint and their session managers are looked up
/// once, each [`CaptureSessions::active`] only lists their sessions (well
/// under a millisecond instead of an endpoint enumeration). COM must be
/// initialised on the thread that opens and uses it.
pub struct CaptureSessions {
    managers: Vec<IAudioSessionManager2>,
}

impl CaptureSessions {
    /// None when `render_device_id` has no paired capture endpoint
    pub fn open(render_device_id: &str) -> windows::core::Result<Option<CaptureSessions>> {
        let Some(captures) = paired_captures(render_device_id)? else { return Ok(None) };
        let managers = captures
            .iter()
            // SAFETY: activating a documented endpoint service on a live device.
            .filter_map(|d| unsafe { d.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) }.ok())
            .collect();
        Ok(Some(CaptureSessions { managers }))
    }

    /// Whether an application records from them now (this process left out)
    pub fn active(&self) -> bool {
        self.managers.iter().any(|m| session_pids(m, true).is_ok_and(|pids| !pids.is_empty()))
    }
}

/// Who records from the capture endpoints paired with `render_device_id`
/// ([`capture_sessions_active`]): each recording session's process (0: a
/// session that names none) with the capture endpoint's friendly name. COM
/// must be initialised on the calling thread.
pub fn capture_session_recorders(render_device_id: &str) -> windows::core::Result<Vec<(u32, String)>> {
    let mut out = Vec::new();
    for device in paired_captures(render_device_id)?.unwrap_or_default() {
        let Ok(pids) = recording_pids(&device, false) else { continue };
        // SAFETY: plain call on a live device.
        let name = unsafe { device.OpenPropertyStore(STGM_READ) }
            .ok()
            .and_then(|store| string_property(&store, &PKEY_Device_FriendlyName))
            .unwrap_or_default();
        out.extend(pids.into_iter().map(|pid| (pid, name.clone())));
    }
    Ok(out)
}

/// The active capture endpoints paired with `render_device_id` (same
/// container, else same adapter); None when none is
fn paired_captures(render_device_id: &str) -> windows::core::Result<Option<Vec<IMMDevice>>> {
    let enumerator = enumerator()?;
    let render = pairing(&render_device(&enumerator, Some(render_device_id))?);
    // SAFETY: plain call on a live enumerator.
    let devices = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
    // SAFETY: plain call on a live collection.
    let count = unsafe { devices.GetCount()? };
    let mut captures = Vec::new();
    for i in 0..count {
        // SAFETY: `i` is within the collection's count.
        if let Ok(device) = unsafe { devices.Item(i) } {
            captures.push((pairing(&device), device));
        }
    }
    let keys: Vec<Pairing> = captures.iter().map(|(p, _)| p.clone()).collect();
    let paired = paired(&render, &keys);
    if paired.is_empty() {
        tracing::trace!("audio_policy: no capture endpoint paired with {render_device_id} ({render:?})");
        return Ok(None);
    }
    Ok(Some(paired.into_iter().map(|i| captures[i].1.clone()).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn com_apartment_nests() {
        let a = ComApartment::init_mta().unwrap();
        let b = ComApartment::init_mta().unwrap();
        drop(b);
        drop(a);
    }

    #[test]
    fn read_default_endpoint_volume() {
        let _com = ComApartment::init_mta().unwrap();
        // A PC without any output device has no default endpoint
        let Ok(v) = EndpointVolume::open(None) else {
            return;
        };
        assert!(!v.device_id().is_empty());
        let level = v.volume().unwrap();
        assert!((0.0..=1.0).contains(&level));
        let _ = v.muted().unwrap();
        // Same endpoint by ID
        let again = EndpointVolume::open(Some(v.device_id())).unwrap();
        assert_eq!(again.device_id(), v.device_id());
        // Every endpoint has a container ID (real or the null one)
        let hints = endpoint_hints(v.device_id()).unwrap();
        assert!(hints.container_id.is_some(), "{hints:?}");
        // Register & unregister IAudioEndpointVolumeCallback without altering state
        let watch = v.watch(|_| {}).unwrap();
        drop(watch);
    }

    #[test]
    fn capture_endpoints_pair_by_container_then_adapter() {
        let ep = |container: Option<u128>, adapter: Option<&str>, svc: Option<&str>| Pairing {
            container,
            adapter: adapter.map(Into::into),
            driver_service: svc.map(Into::into),
        };
        let headset = ep(Some(7), Some("USB Audio"), None);
        let caps = [
            ep(None, Some("Realtek(R) Audio"), Some("IntcAzAudAddService")),
            headset.clone(),
            ep(None, Some("VB-Audio Virtual Cable"), Some("VBAudioVACWDM")),
        ];
        // The same container: the headset's microphone
        assert_eq!(paired(&headset, &caps), vec![1]);
        // No container of its own: the cable's capture side by its adapter
        assert_eq!(paired(&ep(None, Some("VB-Audio Virtual Cable"), Some("VBAudioVACWDM")), &caps), vec![2]);
        // Dynamically renamed virtual cable ("BlueCaster Hi-Fi"): still pairs via immutable VBAudioVACWDM service!
        assert_eq!(paired(&ep(None, Some("BlueCaster Hi-Fi"), Some("VBAudioVACWDM")), &caps), vec![2]);
        // A container no capture endpoint has: the adapter decides
        assert_eq!(paired(&ep(Some(9), Some("Realtek(R) Audio"), None), &caps), vec![0]);
        // Nothing in common
        assert!(paired(&ep(Some(9), Some("HDMI"), None), &caps).is_empty());
        assert!(paired(&ep(None, None, None), &caps).is_empty());
    }

    /// Prints, for every output device, what pairs it and whether an app
    /// records from its capture side (VB-CABLE: record "CABLE Output" to
    /// see Some(true) for "CABLE Input")
    #[test]
    #[ignore]
    fn print_capture_sessions() {
        let _com = ComApartment::init_mta().unwrap();
        let enumerator = enumerator().unwrap();
        // SAFETY: plain calls on a live enumerator and collection.
        let devices = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE).unwrap() };
        // SAFETY: as above.
        for i in 0..unsafe { devices.GetCount().unwrap() } {
            // SAFETY: `i` is within the collection's count.
            let device = unsafe { devices.Item(i).unwrap() };
            let id = endpoint_id(&device).unwrap();
            println!(
                "{id} {:?}: {:?} {:?}",
                pairing(&device),
                capture_sessions_active(&id),
                capture_session_recorders(&id)
            );
        }
        // SAFETY: as above.
        let captures = unsafe { enumerator.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE).unwrap() };
        // SAFETY: as above.
        for i in 0..unsafe { captures.GetCount().unwrap() } {
            // SAFETY: `i` is within the collection's count.
            let device = unsafe { captures.Item(i).unwrap() };
            println!("capture {} {:?}: {:?}", endpoint_id(&device).unwrap(), pairing(&device), recording(&device));
        }
    }

    #[test]
    fn sessions_enumerate() {
        let _com = ComApartment::init_mta().unwrap();
        let pids = session_process_ids().unwrap();
        assert!(!pids.contains(&0));
    }

    #[test]
    fn policy_config_is_available() {
        // Creating the object and querying IPolicyConfig changes nothing;
        // SetDefaultEndpoint / SetEndpointVisibility / SetDeviceFormat are
        // never called on real endpoints by unit tests.
        let _com = ComApartment::init_mta().unwrap();
        PolicyConfig::new().expect("CPolicyConfigClient / IPolicyConfig");
        assert!(set_default_endpoint("").is_err());
        assert!(set_endpoint_visibility("", false).is_err());
        assert!(set_device_stereo_24bit_48khz("").is_err());
        // Read-only enumeration of active + disabled endpoints works cleanly
        let _ = all_render_endpoints().expect("all_render_endpoints");
    }

    #[test]
    fn stereo_24bit_48khz_waveformat_matches_windows_layout() {
        let ep = build_stereo_extensible(48_000, 24, KSDATAFORMAT_SUBTYPE_PCM);
        let fmt = ep.format;
        let tag = fmt.wFormatTag;
        let ch = fmt.nChannels;
        let rate = fmt.nSamplesPerSec;
        let avg = fmt.nAvgBytesPerSec;
        let blk = fmt.nBlockAlign;
        let bits = fmt.wBitsPerSample;
        let cb = fmt.cbSize;
        let valid = ep.valid_bits_per_sample;
        let mask = ep.channel_mask;
        let sub = ep.sub_format;
        assert_eq!((tag, ch, rate, avg, blk, bits, cb), (0xFFFE, 2, 48_000, 288_000, 6, 24, 22));
        assert_eq!((valid, mask, sub), (24, 0x0000_0003, KSDATAFORMAT_SUBTYPE_PCM));

        let mix = build_stereo_extensible(48_000, 32, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT);
        let mfmt = mix.format;
        let mavg = mfmt.nAvgBytesPerSec;
        let mblk = mfmt.nBlockAlign;
        let mbits = mfmt.wBitsPerSample;
        let msub = mix.sub_format;
        assert_eq!((mavg, mblk, mbits, msub), (384_000, 8, 32, KSDATAFORMAT_SUBTYPE_IEEE_FLOAT));
    }

    #[test]
    fn endpoint_guid_extraction_and_dynamic_name_formatting() {
        assert_eq!(
            extract_endpoint_guid("{0.0.0.00000000}.{cd68d19b-cc9d-4ada-ab71-8812c3fc0da2}"),
            Some("{cd68d19b-cc9d-4ada-ab71-8812c3fc0da2}")
        );
        assert_eq!(extract_endpoint_guid("invalid"), None);
        assert_eq!(format_dynamic_endpoint_name("Technics EAH-AZ80"), "Technics EAH-AZ80 (BlueCaster Hi-Fi)");
        assert_eq!(format_dynamic_endpoint_name("Sony WH-1000XM4"), "Sony WH-1000XM4 (BlueCaster Hi-Fi)");
        assert_eq!(
            format_dynamic_endpoint_name("Technics EAH-AZ80 (BlueCaster Hi-Fi)"),
            "Technics EAH-AZ80 (BlueCaster Hi-Fi)"
        );
        // Legacy branded strings still avoid double-suffixing
        assert_eq!(
            format_dynamic_endpoint_name("Technics EAH-AZ80 (Bluetooth Hi-Fi)"),
            "Technics EAH-AZ80 (Bluetooth Hi-Fi)"
        );
        assert_eq!(format_dynamic_endpoint_name("  "), STANDBY_VIRTUAL_ENDPOINT_NAME);
        assert!(set_endpoint_friendly_name("", "Technics EAH-AZ80", VIRTUAL_ADAPTER_BRAND).is_err());
        assert!(configure_endpoint_hifi_policy("", true).is_err());
        // Headroom scalar is strictly below CAudioLimiter's -0.14 dBFS (0.984) threshold
        const { assert!(SHARED_LIMITER_HEADROOM_SCALAR < 0.980 && SHARED_LIMITER_HEADROOM_SCALAR >= 0.95) };
        // Read-only hygiene audit & VB-CABLE latency constants succeed cleanly without modifying system state
        assert_eq!(VB_CABLE_TARGET_SR, 48_000);
        assert_eq!(VB_CABLE_TARGET_LATENCY_SAMPLES, 2_048);
        let _ = read_vb_cable_latency_config();
        let _com = ComApartment::init_mta().unwrap();
        assert_eq!(propvariant_to_u32(&PROPVARIANT::default()), None, "VT_EMPTY must map to None, not Some(0)");
        assert_eq!(propvariant_to_u32(&make_ui4_propvariant(1)), Some(1));
        let _ = audio_hygiene_audit(None);

        // Classic A2DP Sink DevId parsing (standard Windows BTHENUM strings)
        assert_eq!(
            extract_bt_a2dp_mac(
                r"{1}.BTHENUM\{0000110B-0000-1000-8000-00805F9B34FB}_VID&00010094_PID&0004\8&11223344&0&001122334402_C00000000"
            ),
            Some("00:11:22:33:44:02".into())
        );
        assert_eq!(
            extract_bt_a2dp_mac(
                r"{1}.BTHENUM\{0000110B-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&0D58\8&11223344&0&001122334401_C00000000"
            ),
            Some("00:11:22:33:44:01".into())
        );
        // Hands-Free (BTHHFENUM), Speakers (HDAUDIO), and VB-CABLE (ROOT\MEDIA) must NOT match
        assert_eq!(extract_bt_a2dp_mac(r"{1}.BTHHFENUM\BTHHFPAUDIO\9&1D60F554&0&97"), None);
        assert_eq!(extract_bt_a2dp_mac(r"{1}.ROOT\MEDIA\0001"), None);
        assert_eq!(
            extract_bt_a2dp_mac(r"{1}.HDAUDIO\FUNC_01&VEN_10EC&DEV_0294&SUBSYS_00000000&REV_1000\5&11223344&0&0001"),
            None
        );

        // Classic BT Stereo (BTHENUM) + Hands-Free (BTHHFENUM) target endpoint matching
        let targets = vec![
            ("00:11:22:33:44:02".to_string(), "Test Earbuds B".to_string()),
            ("00:11:22:33:44:01".to_string(), "Test Headphones A".to_string()),
            ("00:11:22:33:44:03".to_string(), "Test Speaker C".to_string()),
        ];
        assert_eq!(
            match_bt_target_endpoint(
                r"{1}.BTHHFENUM\BTHHFPAUDIO\9&1D60F554&0&97",
                "Headset (Test Earbuds B Hands-Free AG Audio)",
                &targets
            ),
            Some("00:11:22:33:44:02".into())
        );
        assert_eq!(
            match_bt_target_endpoint(
                r"{1}.BTHHFENUM\BTHHFPAUDIO\9&1D60F554&0&98",
                "Headset (SPEAKER C Hands-Free AG Audio)",
                &targets
            ),
            Some("00:11:22:33:44:03".into())
        );
        assert_eq!(
            match_bt_target_endpoint(
                r"{1}.BTHHFENUM\BTHHFPAUDIO\9&1D60F554&0&99",
                "Headset (HEADPHONES A Hands-Free AG Audio)",
                &targets
            ),
            Some("00:11:22:33:44:01".into())
        );
        assert_eq!(
            match_bt_target_endpoint(
                r"{1}.BTHHFENUM\BTHHFPAUDIO\9&1D60F554&0&00",
                "Headset (Other Buds Hands-Free AG Audio)",
                &targets
            ),
            None
        );
        // Non-BT devices must NEVER match even if name shares a substring
        assert_eq!(
            match_bt_target_endpoint(r"{1}.ROOT\MEDIA\0001", "Test Earbuds B (BlueCaster Hi-Fi)", &targets),
            None
        );

        // StandbyBurstShield starts, arms/disarms, releases, and joins cleanly without touching system endpoints
        let non_bt_fallback = current_non_bt_default_render_endpoint_id();
        let shield = StandbyBurstShield::start(|_, _| {}).expect("StandbyBurstShield starts cleanly");
        shield.set_armed(true, targets, non_bt_fallback);
        shield.set_armed(false, Vec::new(), None);
        shield.release_all();
        drop(shield);
    }

    #[test]
    fn unmute_non_system_sessions_handles_unknown_endpoint_and_mac() {
        assert_eq!(unmute_non_system_sessions_on_endpoint(""), 0);
        assert_eq!(unmute_non_system_sessions_on_endpoint("{0.0.0.00000000}.{does-not-exist}"), 0);
        assert_eq!(unmute_non_system_sessions_for_bt_target(""), 0);
        assert_eq!(unmute_non_system_sessions_for_bt_target("DE:AD:BE:EF:00:01"), 0);
    }
}
