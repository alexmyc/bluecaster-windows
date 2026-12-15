//! Crossfeed (issue #699): each device profile's own (`crossfeed` in
//! profiles.json), in force only in developer mode. The encode threads share
//! one [`CrossfeedHandle`]: the profile that starts streaming sets it, and a
//! change saved while it streams applies at once.

use std::sync::LazyLock;

use pipeline::crossfeed::{CrossfeedHandle, CrossfeedSettings};

static HANDLE: LazyLock<CrossfeedHandle> = LazyLock::new(CrossfeedHandle::default);

/// The crossfeed the encode threads read
pub fn handle() -> CrossfeedHandle {
    HANDLE.clone()
}

/// What the encode thread takes for `preset` (None: off)
pub fn settings(preset: ipc::Crossfeed) -> Option<CrossfeedSettings> {
    match preset {
        ipc::Crossfeed::Off => None,
        ipc::Crossfeed::VeryStrong => Some(CrossfeedSettings::VERY_STRONG),
        ipc::Crossfeed::Strong => Some(CrossfeedSettings::STRONG),
        ipc::Crossfeed::Default => Some(CrossfeedSettings::DEFAULT),
        ipc::Crossfeed::ChuMoy => Some(CrossfeedSettings::CHU_MOY),
        ipc::Crossfeed::JanMeier => Some(CrossfeedSettings::JAN_MEIER),
    }
}

/// What plays for a profile's crossfeed (None: a stream without a profile)
/// with developer mode on or off
pub fn in_force(c: Option<&ipc::CrossfeedSetting>, developer: bool) -> ipc::Crossfeed {
    c.filter(|_| developer).and_then(ipc::CrossfeedSetting::in_force).unwrap_or(ipc::Crossfeed::Off)
}

/// The stream's crossfeed from now on
pub fn apply(c: Option<&ipc::CrossfeedSetting>, developer: bool) {
    let preset = in_force(c, developer);
    let settings = settings(preset);
    if HANDLE.get() != settings {
        tracing::info!("crossfeed: {preset:?}");
        HANDLE.set(settings);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets() {
        assert_eq!(settings(ipc::Crossfeed::Off), None);
        assert_eq!(settings(ipc::Crossfeed::JanMeier).map(|s| (s.cut_hz, s.feed_tenths_db)), Some((650, 95)));
        assert_eq!(settings(ipc::Crossfeed::VeryStrong).map(|s| (s.cut_hz, s.feed_tenths_db)), Some((1000, 20)));
        let on = ipc::CrossfeedSetting { enabled: true, preset: ipc::Crossfeed::ChuMoy };
        // In force only in developer mode, and only while on
        assert_eq!(in_force(Some(&on), false), ipc::Crossfeed::Off);
        assert_eq!(in_force(Some(&on), true), ipc::Crossfeed::ChuMoy);
        assert_eq!(in_force(None, true), ipc::Crossfeed::Off);
        let off = ipc::CrossfeedSetting { enabled: false, ..on };
        assert_eq!(in_force(Some(&off), true), ipc::Crossfeed::Off);
        // A preset never chosen plays as Default
        let unset = ipc::CrossfeedSetting { enabled: true, preset: ipc::Crossfeed::Off };
        assert_eq!(in_force(Some(&unset), true), ipc::Crossfeed::Default);
    }

    #[test]
    fn saved_in_the_profile_only_when_set() {
        let p = crate::profiles::Profile::default();
        assert!(serde_json::to_value(&p).unwrap().get("crossfeed").is_none());
        let on = crate::profiles::Profile {
            crossfeed: ipc::CrossfeedSetting { enabled: true, preset: ipc::Crossfeed::JanMeier },
            ..p.clone()
        };
        let json = serde_json::to_value(&on).unwrap();
        assert_eq!(json["crossfeed"], serde_json::json!({"enabled": true, "preset": "jan_meier"}));
        let back: crate::profiles::Profile = serde_json::from_value(json).unwrap();
        assert_eq!(back.crossfeed, on.crossfeed);
        assert!(p.only_live_processing_differs(&on));
    }

    /// 3.0.5-beta.11's setting for every device is read, never written
    #[test]
    fn legacy_setting_is_read_not_written() {
        let s: crate::settings::Settings = serde_json::from_str(r#"{"crossfeed":"chu_moy"}"#).unwrap();
        assert_eq!(s.legacy_crossfeed, ipc::Crossfeed::ChuMoy);
        assert!(serde_json::to_value(&s).unwrap().get("crossfeed").is_none());
    }
}
