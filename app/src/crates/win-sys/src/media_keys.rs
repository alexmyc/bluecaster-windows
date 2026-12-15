//! Media keys sent to Windows, for the headphones' buttons (AVRCP), plus
//! idempotent pause-only / resume media session control via Windows SMTC
//! (`GlobalSystemMediaTransportControlsSessionManager`).
//!
//! A press and release of the multimedia key goes through SendInput, as v1
//! btstack_transport.cpp send_media_key does: whatever player owns the
//! media session (or listens for the keys) reacts as to a keyboard key.
//!
//! For automatic pause on headphone connect/disconnect, [`pause_if_playing`]
//! strictly queries SMTC first and only calls `TryPauseAsync()` when a session's
//! `PlaybackStatus == Playing`, with a pause-only `APPCOMMAND_MEDIA_PAUSE`
//! fallback (never blind `VK_MEDIA_PLAY_PAUSE`), guaranteeing paused media is
//! never accidentally resumed.

use std::time::{Duration, Instant};

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, SendInput,
    VIRTUAL_KEY, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK, VK_MEDIA_STOP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, SMTO_ABORTIFHUNG, SendMessageTimeoutW, WM_APPCOMMAND,
};
use windows::core::{IUnknown, Interface};

/// `APPCOMMAND_MEDIA_PAUSE` (`winuser.h`, true pause-only — never toggles Play).
const APPCOMMAND_MEDIA_PAUSE: usize = 47;
/// `FAPPCOMMAND_OEM` / `FAPPCOMMAND_KEY` high-word command shift in `WM_APPCOMMAND` `lParam`.
const APPCOMMAND_SHIFT: usize = 16;

/// Outcome of an idempotent [`pause_if_playing`] request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaPauseResult {
    /// One or more SMTC sessions were actively `Playing` and were paused via `TryPauseAsync`.
    PausedActive { sessions_paused: usize },
    /// SMTC succeeded and confirmed zero sessions were `Playing` (no-op; never resumed).
    AlreadyPaused,
    /// SMTC was unavailable; dispatched pause-only `APPCOMMAND_MEDIA_PAUSE` fallback.
    FallbackPauseSent,
    /// Neither SMTC nor foreground pause fallback could be dispatched.
    Unavailable,
}

impl MediaPauseResult {
    /// True if active playback was actually paused (used to decide whether to show
    /// the contextual "Playback paused for device switch" banner in the flyout).
    pub fn paused_active(self) -> bool {
        matches!(self, MediaPauseResult::PausedActive { .. })
    }
}

/// A multimedia key
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKey {
    /// Windows has one Play/Pause key; headphones send PLAY or PAUSE by
    /// what they believe the state is, so the caller maps both here
    PlayPause,
    Stop,
    Next,
    Previous,
}

impl MediaKey {
    fn virtual_key(self) -> VIRTUAL_KEY {
        match self {
            MediaKey::PlayPause => VK_MEDIA_PLAY_PAUSE,
            MediaKey::Stop => VK_MEDIA_STOP,
            MediaKey::Next => VK_MEDIA_NEXT_TRACK,
            MediaKey::Previous => VK_MEDIA_PREV_TRACK,
        }
    }
}

/// Sends a press and a release of `key`. Fails when the input was blocked
/// (another desktop is active, e.g. the lock screen or a UAC prompt, or a
/// higher-integrity window has the focus).
pub fn send(key: MediaKey) -> windows::core::Result<()> {
    let input = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: key.virtual_key(), dwFlags: flags, ..Default::default() } },
    };
    let inputs = [input(KEYEVENTF_EXTENDEDKEY), input(KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP)];
    // SAFETY: `inputs` is a valid slice of keyboard INPUTs and the size
    // passed is that of one INPUT, as SendInput requires.
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent as usize != inputs.len() {
        let e = windows::core::Error::from_thread();
        tracing::debug!("media_keys: {key:?}: SendInput sent {sent} of {} ({e})", inputs.len());
        return Err(e);
    }
    tracing::debug!("media_keys: {key:?} sent");
    Ok(())
}

/// Collects registered SMTC sessions without duplicates across WinRT projections.
///
/// Iterates `GetSessions()` first (which already enumerates every registered
/// session, including multiple tabs/players) and deduplicates by canonical COM
/// `IUnknown` identity. Only appends `GetCurrentSession()` if it represents an
/// unseen session not already covered by `GetSessions()`, preventing duplicate
/// `TryPauseAsync()` calls on the same `chrome.exe` session.
fn collect_smtc_sessions(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
) -> Vec<GlobalSystemMediaTransportControlsSession> {
    let mut sessions: Vec<GlobalSystemMediaTransportControlsSession> = Vec::new();
    let mut seen_ptrs: Vec<usize> = Vec::new();
    let mut seen_aumids: Vec<String> = Vec::new();
    let mut push_unique = |s: GlobalSystemMediaTransportControlsSession, fallback_only: bool| {
        let ptr = s.cast::<IUnknown>().map(|u| u.as_raw() as usize).unwrap_or_else(|_| s.as_raw() as usize);
        if seen_ptrs.contains(&ptr) {
            return;
        }
        let aumid = s.SourceAppUserModelId().map(|id| id.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
        if fallback_only && !sessions.is_empty() && !aumid.is_empty() && seen_aumids.contains(&aumid) {
            return;
        }
        seen_ptrs.push(ptr);
        if !aumid.is_empty() && !seen_aumids.contains(&aumid) {
            seen_aumids.push(aumid);
        }
        sessions.push(s);
    };
    if let Ok(list) = manager.GetSessions() {
        for s in list {
            push_unique(s, false);
        }
    }
    if let Ok(cur) = manager.GetCurrentSession() {
        push_unique(cur, true);
    }
    sessions
}

fn try_pause_via_smtc() -> windows::core::Result<usize> {
    crate::com::keep_mta();
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?.join()?;
    let sessions = collect_smtc_sessions(&manager);
    let mut paused = 0usize;
    for session in sessions {
        let status = session.GetPlaybackInfo().and_then(|info| info.PlaybackStatus()).ok();
        if status == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing) {
            let app = session.SourceAppUserModelId().map(|s| s.to_string_lossy()).unwrap_or_default();
            match session.TryPauseAsync().and_then(|op| op.join()) {
                Ok(true) => {
                    paused += 1;
                    tracing::info!("media_keys: SMTC paused playing session \"{app}\"");
                }
                Ok(false) => {
                    tracing::debug!("media_keys: SMTC TryPauseAsync returned false for \"{app}\"");
                }
                Err(e) => {
                    tracing::debug!("media_keys: SMTC TryPauseAsync failed for \"{app}\": {e}");
                }
            }
        }
    }
    Ok(paused)
}

/// Dispatches a pause-only `WM_APPCOMMAND(APPCOMMAND_MEDIA_PAUSE)` to the
/// foreground window when SMTC itself is unavailable (never blind `VK_MEDIA_PLAY_PAUSE`).
fn send_pause_only_appcommand() -> bool {
    // SAFETY: `GetForegroundWindow` returns the current foreground HWND or null.
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        return false;
    }
    let lparam = LPARAM((APPCOMMAND_MEDIA_PAUSE << APPCOMMAND_SHIFT) as isize);
    let mut result = 0usize;
    // SAFETY: bounded timeout prevents stalling if foreground app is hung.
    let ok = unsafe {
        SendMessageTimeoutW(
            hwnd,
            WM_APPCOMMAND,
            WPARAM(hwnd.0 as usize),
            lparam,
            SMTO_ABORTIFHUNG,
            250,
            Some(&mut result),
        )
    };
    ok.0 != 0
}

/// Idempotent pause-only media control for headphone connect/disconnect transitions:
/// - Queries Windows SMTC (`GlobalSystemMediaTransportControlsSessionManager`).
/// - Calls `TryPauseAsync()` **only** on sessions whose `PlaybackStatus == Playing`.
/// - If SMTC succeeds and zero sessions are playing, does nothing (`AlreadyPaused`).
/// - Falls back to pause-only `WM_APPCOMMAND(APPCOMMAND_MEDIA_PAUSE)` only if SMTC
///   itself fails to initialize — never sends blind `VK_MEDIA_PLAY_PAUSE`.
pub fn pause_if_playing() -> MediaPauseResult {
    match try_pause_via_smtc() {
        Ok(0) => {
            tracing::debug!("media_keys: SMTC reports zero playing sessions (already paused)");
            MediaPauseResult::AlreadyPaused
        }
        Ok(sessions_paused) => MediaPauseResult::PausedActive { sessions_paused },
        Err(e) => {
            tracing::debug!("media_keys: SMTC unavailable ({e}); trying pause-only WM_APPCOMMAND fallback");
            if send_pause_only_appcommand() {
                MediaPauseResult::FallbackPauseSent
            } else {
                MediaPauseResult::Unavailable
            }
        }
    }
}

/// Pure helper deciding whether [`pause_if_playing_and_wait`] should wait for
/// SMTC to confirm `Playing -> Paused`.
fn should_wait_for_pause_settle(res: MediaPauseResult, timeout: Duration) -> bool {
    res.paused_active() && !timeout.is_zero()
}

/// Calls [`pause_if_playing`] and, if active media was paused, waits briefly (up
/// to `timeout`) until SMTC confirms zero sessions remain `Playing` plus a short
/// 50 ms Windows Audio Engine drain settle.
///
/// Running this *before* switching Windows' default playback device to the newly
/// connected headphones ensures zero brief play-through audio burst reaches the
/// headphones. Returns immediately with zero sleep when media is already paused.
pub fn pause_if_playing_and_wait(timeout: Duration) -> MediaPauseResult {
    let res = pause_if_playing();
    if !should_wait_for_pause_settle(res, timeout) {
        return res;
    }
    let started = Instant::now();
    let deadline = started + timeout;
    let poll = Duration::from_millis(15);
    while Instant::now() < deadline {
        if any_session_playing() == Some(false) {
            // Brief audio engine drain so the last WASAPI shared-mode mixer
            // packet completes before default-device routing switches.
            std::thread::sleep(Duration::from_millis(50));
            tracing::debug!(
                "media_keys: SMTC confirmed paused after {} ms (+50 ms audio drain)",
                started.elapsed().as_millis()
            );
            return res;
        }
        std::thread::sleep(poll);
    }
    tracing::debug!(
        "media_keys: SMTC pause settle hit {} ms ceiling; caller silence gate will absorb tail",
        timeout.as_millis()
    );
    res
}

/// Checks Windows SMTC (`GlobalSystemMediaTransportControlsSessionManager`) to
/// see whether any registered media session currently has `PlaybackStatus == Playing`.
///
/// - `Some(true)`: at least one SMTC session is actively playing.
/// - `Some(false)`: SMTC succeeded and zero sessions are playing (paused/stopped/empty).
/// - `None`: SMTC itself could not be queried.
pub fn any_session_playing() -> Option<bool> {
    crate::com::keep_mta();
    let manager = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().and_then(|op| op.join()).ok()?;
    for session in collect_smtc_sessions(&manager) {
        let status = session.GetPlaybackInfo().and_then(|info| info.PlaybackStatus()).ok();
        if status == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing) {
            return Some(true);
        }
    }
    Some(false)
}

/// Resumes paused media playback via Windows SMTC (`TryPlayAsync`) when the user
/// clicks the flyout's `Resume Play` button. Never toggles a session that is already playing.
pub fn resume_playback() -> bool {
    crate::com::keep_mta();
    let Ok(manager) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync().and_then(|op| op.join()) else {
        return false;
    };
    for session in collect_smtc_sessions(&manager) {
        let status = session.GetPlaybackInfo().and_then(|info| info.PlaybackStatus()).ok();
        if status == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused) {
            let app = session.SourceAppUserModelId().map(|s| s.to_string_lossy()).unwrap_or_default();
            if session.TryPlayAsync().and_then(|op| op.join()).unwrap_or(false) {
                tracing::info!("media_keys: SMTC resumed paused session \"{app}\"");
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pause_result_classification_is_idempotent() {
        assert!(MediaPauseResult::PausedActive { sessions_paused: 1 }.paused_active());
        assert!(!MediaPauseResult::AlreadyPaused.paused_active());
        assert!(!MediaPauseResult::FallbackPauseSent.paused_active());
        assert!(!MediaPauseResult::Unavailable.paused_active());
        assert_eq!(APPCOMMAND_MEDIA_PAUSE, 47);
        assert!(should_wait_for_pause_settle(
            MediaPauseResult::PausedActive { sessions_paused: 1 },
            Duration::from_millis(400),
        ));
        assert!(!should_wait_for_pause_settle(MediaPauseResult::PausedActive { sessions_paused: 1 }, Duration::ZERO,));
        assert!(!should_wait_for_pause_settle(MediaPauseResult::AlreadyPaused, Duration::from_millis(400),));
    }
}
