#![allow(dead_code)]

//! Developer A/B of the Game Mode (vendor codec) encoder: game_codec.json in
//! the configuration folder, read again whenever it changes (checked every
//! second), so a running stream switches within a second, no reconnect.
//!
//! ```json
//! { "quantiser": "floor", "filters": "fitted" }
//! ```
//!
//! "quantiser": "nearest" (default) or "floor" (the earlier one, half a step
//! low on average on real headphones); "filters": "measured" (default) or
//! "fitted" (the earlier joint-stereo analysis filters). No file, or a field
//! left out: the default.

use std::path::Path;
use std::sync::Once;
use std::time::{Duration, SystemTime};

use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Tuning {
    quantiser: Option<String>,
    filters: Option<String>,
}

/// The file in the configuration folder (logged by this name only: the
/// folder's path has the Windows user name in it)
const FILE: &str = "game_codec.json";

/// Starts watching game_codec.json (once per process)
pub fn start() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let spawned = std::thread::Builder::new().name("game-codec-tuning".into()).spawn(watch);
        if let Err(e) = spawned {
            tracing::warn!("Game Mode encoder tuning: no watcher ({e})");
        }
    });
}

fn watch() {
    let path = crate::paths::config_dir().join(FILE);
    tracing::debug!("Game Mode encoder tuning: watching {FILE} in the configuration folder");
    let mut seen: Option<Option<SystemTime>> = None;
    loop {
        let stamp = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        if seen != Some(stamp) {
            // the first look without a file changes nothing and logs nothing
            if seen.is_some() || stamp.is_some() {
                apply(&path, stamp.is_some());
            }
            seen = Some(stamp);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn apply(path: &Path, exists: bool) {
    let tuning = if exists {
        match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|s| {
            // a file being saved can be empty for a moment: the defaults
            if s.trim().is_empty() {
                Ok(Tuning::default())
            } else {
                serde_json::from_str(&s).map_err(|e| e.to_string())
            }
        }) {
            Ok(t) => t,
            Err(e) => {
                tracing::warn!("Game Mode encoder tuning: {FILE} not read ({e}); the defaults");
                Tuning::default()
            }
        }
    } else {
        Tuning::default()
    };
    let pick = |value: &Option<String>, default: &'static str, other: &'static str| -> &'static str {
        match value.as_deref().map(str::trim) {
            None => default,
            Some(v) if v.eq_ignore_ascii_case(default) => default,
            Some(v) if v.eq_ignore_ascii_case(other) => other,
            Some(v) => {
                tracing::warn!("Game Mode encoder tuning: {v:?} is neither {default:?} nor {other:?}; {default:?}");
                default
            }
        }
    };
    let quantiser = pick(&tuning.quantiser, "nearest", "floor");
    let filters = pick(&tuning.filters, "measured", "fitted");
    pipeline::set_game_tuning(quantiser == "floor", filters == "fitted");
    tracing::info!("Game Mode encoder: quantiser {quantiser}, filters {filters} (game_codec.json)");
}
