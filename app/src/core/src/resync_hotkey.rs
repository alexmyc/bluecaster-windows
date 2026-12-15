//! Settings > Shortcut keys: the system-wide key that restarts the A2DP
//! stream (stream.resync), held by the resident process. Headphones that
//! grew their playout buffer on their own (one earbud carried away from the
//! other, a walk out of range) start it from scratch with about 50 ms of
//! silence, instead of a reconnection.

use std::sync::{Arc, Mutex};

use bluecaster_core::Service;

/// The key registered now and its text
static HELD: Mutex<Option<(String, win_sys::hotkey::Hotkey)>> = Mutex::new(None);

/// Registers `spec` ("ctrl+alt+r"), or none for an empty text; the key
/// registered before goes. A key another program holds is logged and left.
pub fn apply(spec: &str, service: &Arc<Service>) {
    let mut held = HELD.lock().unwrap_or_else(|e| e.into_inner());
    if held.as_ref().is_some_and(|(s, _)| s == spec) {
        return;
    }
    // The old key first: the same combination may be registered again
    *held = None;
    if spec.is_empty() {
        tracing::info!("stream restart key: none");
        return;
    }
    let service = Arc::downgrade(service);
    let pressed = move || {
        let Some(service) = service.upgrade() else { return };
        if service.request_resync() {
            tracing::info!("stream restart key pressed: restarting the stream");
        } else {
            tracing::info!("stream restart key pressed: no A2DP stream streams");
        }
    };
    match win_sys::hotkey::Hotkey::register(spec, pressed) {
        Ok(key) => {
            tracing::info!("stream restart key: {spec}");
            *held = Some((spec.to_owned(), key));
        }
        Err(e) => tracing::warn!("stream restart key {spec}: {e}"),
    }
}
