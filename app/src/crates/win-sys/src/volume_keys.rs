//! Low-level Windows keyboard hook (`WH_KEYBOARD_LL`) that intercepts hardware
//! volume keys (`VK_VOLUME_UP`, `VK_VOLUME_DOWN`, `VK_VOLUME_MUTE`) strictly
//! while BlueCaster is actively streaming to Bluetooth headphones.
//!
//! Safety & gaming responsiveness guarantees:
//! - When `active` is `false` (Standby / Native Windows BT / idle), the hook
//!   checks one relaxed/acquire `AtomicBool` and immediately delegates to
//!   `CallNextHookEx` with zero mutex acquisition and zero latency impact.
//! - When `active` is `true`, non-injected hardware volume key events are
//!   dispatched via a non-blocking bounded channel to a dedicated worker thread
//!   so `LowLevelKeyboardProc` never stalls Windows' input hook chain.
//! - On `Drop`, posts `WM_QUIT` to the hook thread, unhooks `WH_KEYBOARD_LL`,
//!   resets the global active flag, and joins both threads cleanly.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;

use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput,
    VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

/// Default AVRCP step size (~4.7% of 0..=127 per key press).
pub const VOLUME_STEP: i32 = 6;

/// Hardware volume key intercepted while streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VolumeKey {
    Up,
    Down,
    Mute,
}

/// Direction of a hardware AVRCP volume change from the connected headphones
/// or speaker, used to animate Windows 10's native top-left Volume OSD.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OsdVolumeDirection {
    Up,
    Down,
}

/// Computes the temporary pre-stage Windows master volume scalar (`0.0..=1.0`)
/// applied right before injecting a single synthetic `VK_VOLUME_UP` /
/// `VK_VOLUME_DOWN` (~2% Windows Shell step) so `SndVolSSO` displays and
/// animates Windows 10's native top-left Volume OSD directly onto
/// `target_scalar` without overshooting or double-stepping.
pub fn osd_prestage_scalar(target_scalar: f32, dir: OsdVolumeDirection) -> f32 {
    let target = target_scalar.clamp(0.0, 1.0);
    match dir {
        OsdVolumeDirection::Up => (target - 0.02).clamp(0.0, 0.98),
        OsdVolumeDirection::Down => (target + 0.02).clamp(0.02, 1.0),
    }
}

/// Injects a single extended `VK_VOLUME_UP` or `VK_VOLUME_DOWN` keypress via
/// `SendInput` so Windows 10's `SndVolSSO` / `NativeHWNDHost` shows and
/// animates the native top-left Volume OSD overlay identically to native
/// Windows Bluetooth headphones.
pub fn trigger_native_volume_osd(dir: OsdVolumeDirection) -> windows::core::Result<()> {
    let vk = match dir {
        OsdVolumeDirection::Up => VK_VOLUME_UP,
        OsdVolumeDirection::Down => VK_VOLUME_DOWN,
    };
    let input = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: vk, dwFlags: flags, ..Default::default() } },
    };
    let inputs = [input(KEYEVENTF_EXTENDEDKEY), input(KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP)];
    // SAFETY: `inputs` is a valid 2-element keyboard INPUT slice.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        let e = windows::core::Error::from_thread();
        tracing::debug!("volume_keys: trigger_native_volume_osd({dir:?}) sent {sent}/2 ({e})");
        return Err(e);
    }
    Ok(())
}

/// Maps a Windows virtual-key code (`KBDLLHOOKSTRUCT.vkCode`) to a [`VolumeKey`].
pub fn map_vk(vk: u32) -> Option<VolumeKey> {
    if vk == u32::from(VK_VOLUME_UP.0) {
        Some(VolumeKey::Up)
    } else if vk == u32::from(VK_VOLUME_DOWN.0) {
        Some(VolumeKey::Down)
    } else if vk == u32::from(VK_VOLUME_MUTE.0) {
        Some(VolumeKey::Mute)
    } else {
        None
    }
}

/// Adds `delta` to an AVRCP volume level (`0..=127`) with saturation.
pub fn apply_volume_delta(current: u8, delta: i32) -> u8 {
    (i32::from(current.min(127)) + delta).clamp(0, 127) as u8
}

/// Converts an AVRCP volume level (`0..=127`) to rounded percentage (`0..=100`).
pub fn level_to_percent(level: u8) -> u8 {
    ((u32::from(level.min(127)) * 100 + 63) / 127) as u8
}

/// Converts a percentage (`0..=100`) to rounded AVRCP volume level (`0..=127`).
pub fn percent_to_level(percent: u8) -> u8 {
    ((u32::from(percent.min(100)) * 127 + 50) / 100) as u8
}

static HOOK_ACTIVE: AtomicBool = AtomicBool::new(false);
static HOOK_TX: Mutex<Option<mpsc::SyncSender<VolumeKey>>> = Mutex::new(None);
/// Serializes hook installation so only one process-wide `WH_KEYBOARD_LL`
/// volume hook is active at a time.
static HOOK_OWNED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn low_level_keyboard_proc(n_code: i32, w_param: WPARAM, l_param: LPARAM) -> LRESULT {
    if n_code >= 0 && HOOK_ACTIVE.load(Ordering::Acquire) {
        let msg = w_param.0 as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;
        if is_down || is_up {
            // SAFETY: Windows guarantees `l_param` points to a valid
            // `KBDLLHOOKSTRUCT` for `WH_KEYBOARD_LL` when `n_code >= 0`.
            let kb = unsafe { &*(l_param.0 as *const KBDLLHOOKSTRUCT) };
            let injected = (kb.flags.0 & LLKHF_INJECTED.0) != 0;
            if !injected && let Some(key) = map_vk(kb.vkCode) {
                if is_down
                    && let Ok(guard) = HOOK_TX.try_lock()
                    && let Some(tx) = guard.as_ref()
                {
                    let _ = tx.try_send(key);
                }
                // Consume both key-down and matching key-up so Windows does not
                // adjust the laptop's built-in speaker endpoint while streaming.
                return LRESULT(1);
            }
        }
    }
    // SAFETY: Standard Win32 hook chaining; first argument is ignored by Windows.
    unsafe { CallNextHookEx(None, n_code, w_param, l_param) }
}

/// Active low-level volume key hook. Unhooks and stops its threads on `Drop`.
pub struct VolumeKeyHook {
    active: Arc<AtomicBool>,
    thread_id: u32,
    hook_join: Option<JoinHandle<()>>,
    dispatch_join: Option<JoinHandle<()>>,
}

impl VolumeKeyHook {
    /// Installs the `WH_KEYBOARD_LL` volume key hook in an initially inactive
    /// state (call [`Self::set_active`] with `true` while streaming).
    pub fn install(on_key: impl Fn(VolumeKey) + Send + 'static) -> Result<Self, String> {
        if HOOK_OWNED.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire).is_err() {
            return Err("volume key hook is already installed in this process".into());
        }

        let (key_tx, key_rx) = mpsc::sync_channel::<VolumeKey>(32);
        {
            let mut slot = HOOK_TX.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(key_tx);
        }
        HOOK_ACTIVE.store(false, Ordering::Release);

        let dispatch_join = match std::thread::Builder::new().name("volume-key-dispatch".into()).spawn(move || {
            while let Ok(key) = key_rx.recv() {
                on_key(key);
            }
        }) {
            Ok(j) => j,
            Err(e) => {
                *HOOK_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
                HOOK_OWNED.store(false, Ordering::Release);
                return Err(format!("spawn volume-key-dispatch thread: {e}"));
            }
        };

        let (ready_tx, ready_rx) = mpsc::channel::<Result<u32, String>>();
        let hook_join = match std::thread::Builder::new().name("volume-key-hook".into()).spawn(move || {
            let mut msg = MSG::default();
            // SAFETY: Thread-local Win32 message queue creation and low-level
            // keyboard hook lifetime bound strictly to this message loop.
            unsafe {
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                let hook = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(low_level_keyboard_proc), None, 0) {
                    Ok(h) => h,
                    Err(e) => {
                        let _ = ready_tx.send(Err(format!("SetWindowsHookExW(WH_KEYBOARD_LL): {e}")));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(GetCurrentThreadId()));
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
                let _ = UnhookWindowsHookEx(hook);
            }
        }) {
            Ok(j) => j,
            Err(e) => {
                *HOOK_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let _ = dispatch_join.join();
                HOOK_OWNED.store(false, Ordering::Release);
                return Err(format!("spawn volume-key-hook thread: {e}"));
            }
        };

        match ready_rx.recv() {
            Ok(Ok(thread_id)) => Ok(Self {
                active: Arc::new(AtomicBool::new(false)),
                thread_id,
                hook_join: Some(hook_join),
                dispatch_join: Some(dispatch_join),
            }),
            Ok(Err(e)) => {
                *HOOK_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let _ = hook_join.join();
                let _ = dispatch_join.join();
                HOOK_OWNED.store(false, Ordering::Release);
                Err(e)
            }
            Err(_) => {
                *HOOK_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
                let _ = hook_join.join();
                let _ = dispatch_join.join();
                HOOK_OWNED.store(false, Ordering::Release);
                Err("volume-key-hook thread exited before initialization".into())
            }
        }
    }

    /// Enables or disables interception of hardware volume keys.
    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
        HOOK_ACTIVE.store(active, Ordering::Release);
    }

    /// Whether hardware volume key interception is currently active.
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }
}

impl Drop for VolumeKeyHook {
    fn drop(&mut self) {
        HOOK_ACTIVE.store(false, Ordering::Release);
        self.active.store(false, Ordering::Release);
        // SAFETY: `self.thread_id` belongs to our hook thread whose message
        // queue was created before `ready_tx` returned it.
        let _ = unsafe { PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0)) };
        if let Some(j) = self.hook_join.take() {
            let _ = j.join();
        }
        *HOOK_TX.lock().unwrap_or_else(|e| e.into_inner()) = None;
        if let Some(j) = self.dispatch_join.take() {
            let _ = j.join();
        }
        HOOK_OWNED.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vk_mapping_identifies_volume_keys_only() {
        assert_eq!(map_vk(u32::from(VK_VOLUME_UP.0)), Some(VolumeKey::Up));
        assert_eq!(map_vk(u32::from(VK_VOLUME_DOWN.0)), Some(VolumeKey::Down));
        assert_eq!(map_vk(u32::from(VK_VOLUME_MUTE.0)), Some(VolumeKey::Mute));
        assert_eq!(map_vk(0x41), None); // 'A'
        assert_eq!(map_vk(0xB3), None); // VK_MEDIA_PLAY_PAUSE
    }

    #[test]
    fn step_clamps_within_avrcp_range() {
        assert_eq!(apply_volume_delta(96, VOLUME_STEP), 102);
        assert_eq!(apply_volume_delta(125, VOLUME_STEP), 127);
        assert_eq!(apply_volume_delta(3, -VOLUME_STEP), 0);
        assert_eq!(apply_volume_delta(0, -VOLUME_STEP), 0);
        assert_eq!(apply_volume_delta(200, 0), 127);
    }

    #[test]
    fn percent_round_trips_cleanly() {
        assert_eq!(level_to_percent(0), 0);
        assert_eq!(level_to_percent(96), 76);
        assert_eq!(level_to_percent(127), 100);
        assert_eq!(percent_to_level(0), 0);
        assert_eq!(percent_to_level(76), 97);
        assert_eq!(percent_to_level(100), 127);
        for pct in 0..=100u8 {
            let lvl = percent_to_level(pct);
            assert!(lvl <= 127);
            let back = level_to_percent(lvl);
            assert!(back.abs_diff(pct) <= 1, "pct={pct} -> lvl={lvl} -> back={back}");
        }
    }

    #[test]
    fn osd_prestage_scalar_stays_bounded_and_offset_by_two_percent() {
        assert!((osd_prestage_scalar(0.25, OsdVolumeDirection::Up) - 0.23).abs() < 1e-5);
        assert!((osd_prestage_scalar(0.25, OsdVolumeDirection::Down) - 0.27).abs() < 1e-5);
        assert!((osd_prestage_scalar(1.0, OsdVolumeDirection::Up) - 0.98).abs() < 1e-5);
        assert!((osd_prestage_scalar(0.0, OsdVolumeDirection::Down) - 0.02).abs() < 1e-5);
        assert!((osd_prestage_scalar(0.01, OsdVolumeDirection::Up) - 0.0).abs() < 1e-5);
        assert!((osd_prestage_scalar(0.99, OsdVolumeDirection::Down) - 1.0).abs() < 1e-5);
    }
}
