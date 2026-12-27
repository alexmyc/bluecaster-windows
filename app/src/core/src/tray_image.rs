//! Dynamic BlueCaster Hi-Fi system tray icon renderer:
//! - Standby / Idle: embedded geometric acoustic-wave `BlueCaster Hi-Fi` icon (resource 101)
//! - Active `LDAC 990`: crisp white/black LDAC badge + Green (`#22C55E`) LED dot
//! - Active `AAC VBR 5`: metallic silver-white AAC badge + Blue (`#0078D7`) LED dot
//! - Active `SBC-XQ` / `SBC`: matte charcoal-black SBC badge + Amber (`#F59E0B`) LED dot

use tray_icon::{Icon, TrayIcon};
use win_sys::tray_badge::{LED_AAC, LED_LDAC_660, LED_LDAC_990, LED_SBC_XQ, LED_STANDBY};

/// The app icon at the tray's size: its image from the embedded multi-res .ico
/// (resource 101: 16, 20, 24, 32, 48, 256 px).
pub(crate) fn app_icon(size: u32) -> Option<Icon> {
    Icon::from_resource(101, Some((size, size))).ok()
}

/// Logical badge drawn in the system tray
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TrayBadge {
    /// Standby / Idle in native Windows Bluetooth mode
    NativeIdle,
    /// Driver switch / connection transition in progress
    Switching,
    /// Active LDAC 990 kbps (HQ) -> LDAC badge + Green LED (`#22C55E`)
    Ldac990,
    /// Active LDAC 660 kbps (SQ) -> LDAC badge + Yellow/Amber LED (`#F59E0B`)
    Ldac660,
    /// Active AAC (VBR 5 / CBR) -> Metallic silver AAC badge + Blue LED (`#0078D7`)
    Aac,
    /// Active SBC-XQ (Dual Channel high-bitrate SBC) -> Matte black SBC badge + Amber LED (`#F59E0B`)
    SbcXq,
    /// Active plain SBC fallback -> Matte black SBC badge + Amber LED (`#F59E0B`)
    Sbc,
    /// Battery percentage override (when requested by agent shell)
    Battery(u8),
}

impl TrayBadge {
    /// Resolves the dynamic tray badge from the active stream's codec, live bitrate,
    /// configured LDAC quality (`hq` vs `sq`), and driver-switch state.
    pub(crate) fn from_stream(
        streaming: bool,
        codec: Option<&str>,
        bitrate_kbps: u32,
        ldac_quality: &str,
        switching: bool,
    ) -> TrayBadge {
        if switching {
            return TrayBadge::Switching;
        }
        if !streaming {
            return TrayBadge::NativeIdle;
        }
        match codec.map(|c| c.trim().to_ascii_uppercase()) {
            Some(c) if c.contains("LDAC") => {
                let is_660 = if bitrate_kbps > 0 {
                    bitrate_kbps < 800
                } else {
                    ldac_quality.eq_ignore_ascii_case("sq") || ldac_quality.eq_ignore_ascii_case("mq")
                };
                if is_660 { TrayBadge::Ldac660 } else { TrayBadge::Ldac990 }
            }
            Some(c) if c.contains("AAC") => TrayBadge::Aac,
            Some(c) if c.contains("SBC") && c.contains("XQ") => TrayBadge::SbcXq,
            Some(c) if c.contains("SBC") => TrayBadge::Sbc,
            _ => TrayBadge::NativeIdle,
        }
    }

    /// Exact status LED RGB color shared between the tray corner dot and the
    /// `BlueCaster Hi-Fi` tray flyout header indicator:
    /// - `LDAC 990` -> Green (`#22C55E`)
    /// - `AAC VBR 5` -> Blue (`#0078D7`)
    /// - `SBC-XQ` / `SBC` -> Yellow / Amber (`#F59E0B`)
    /// - `Standby` -> Neutral Grey (`#8A8A8A`)
    pub(crate) fn accent_rgb(&self, _light: bool) -> [u8; 3] {
        match self {
            TrayBadge::Ldac990 => LED_LDAC_990,
            TrayBadge::Ldac660 => LED_LDAC_660,
            TrayBadge::Aac => LED_AAC,
            TrayBadge::SbcXq | TrayBadge::Sbc => LED_SBC_XQ,
            TrayBadge::Switching => LED_AAC,
            TrayBadge::NativeIdle => LED_STANDBY,
            TrayBadge::Battery(_) => LED_AAC,
        }
    }
}

/// What a tray icon shows now
pub(crate) struct TrayImage {
    size: u32,
    /// The badge and taskbar theme last drawn
    shown: Option<(TrayBadge, bool)>,
}

impl TrayImage {
    pub(crate) fn new() -> TrayImage {
        TrayImage { size: win_sys::app_icon::tray_icon_size(), shown: None }
    }

    pub(crate) fn size(&self) -> u32 {
        self.size
    }

    /// A new tray icon starts without cached state
    pub(crate) fn reset(&mut self) {
        self.shown = None;
    }

    /// Legacy helper (used by session agent shell): battery badge or idle BT badge
    pub(crate) fn show(&mut self, tray: &TrayIcon, battery: Option<u8>) {
        let badge = match battery {
            Some(b) => TrayBadge::Battery(b.min(100)),
            None => TrayBadge::NativeIdle,
        };
        self.show_badge(tray, badge);
    }

    /// Renders `badge` into `tray`; redrawn only when badge or taskbar theme changed
    pub(crate) fn show_badge(&mut self, tray: &TrayIcon, badge: TrayBadge) {
        let light = win_sys::tray_badge::taskbar_is_light();
        let want = (badge, light);
        if self.shown.as_ref() == Some(&want) {
            return;
        }
        let icon = render_badge(self.size, &want.0, light).or_else(|| app_icon(self.size));
        let Some(icon) = icon else {
            tracing::warn!("tray: cannot draw the icon");
            return;
        };
        match tray.set_icon(Some(icon)) {
            Ok(()) => self.shown = Some(want),
            Err(e) => tracing::warn!("tray: icon: {e}"),
        }
    }
}

fn render_badge(size: u32, badge: &TrayBadge, light: bool) -> Option<Icon> {
    match badge {
        // Standby / Idle: show the embedded geometric BlueCaster Hi-Fi icon
        TrayBadge::NativeIdle => {
            if let Some(icon) = app_icon(size) {
                return Some(icon);
            }
            let rgba = win_sys::tray_badge::bluetooth_icon_rgba(size, light, None, Some(LED_STANDBY))?;
            Icon::from_rgba(rgba, size, size).ok()
        }
        TrayBadge::Switching => {
            let blue = badge.accent_rgb(light);
            let rgba = win_sys::tray_badge::bluetooth_icon_rgba(size, light, Some(blue), Some(blue))?;
            Icon::from_rgba(rgba, size, size).ok()
        }
        TrayBadge::Ldac990 => {
            let rgba = win_sys::tray_badge::ldac_badge_rgba(size, Some(LED_LDAC_990))?;
            Icon::from_rgba(rgba, size, size).ok()
        }
        TrayBadge::Ldac660 => {
            let rgba = win_sys::tray_badge::ldac_badge_rgba(size, Some(LED_LDAC_660))?;
            Icon::from_rgba(rgba, size, size).ok()
        }
        TrayBadge::Aac => {
            let rgba = win_sys::tray_badge::aac_badge_rgba(size, Some(LED_AAC))?;
            Icon::from_rgba(rgba, size, size).ok()
        }
        TrayBadge::SbcXq | TrayBadge::Sbc => {
            let rgba = win_sys::tray_badge::sbc_badge_rgba(size, Some(LED_SBC_XQ))?;
            Icon::from_rgba(rgba, size, size).ok()
        }
        TrayBadge::Battery(level) => {
            let rgba = win_sys::tray_badge::battery_rgba(size, *level, light)?;
            Icon::from_rgba(rgba, size, size).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn badge_selection_and_led_colors_match_exact_spec() {
        let b990 = TrayBadge::from_stream(true, Some("LDAC"), 990, "hq", false);
        assert_eq!(b990, TrayBadge::Ldac990);
        assert_eq!(b990.accent_rgb(false), [0x22, 0xC5, 0x5E]); // Green #22C55E

        let b660 = TrayBadge::from_stream(true, Some("LDAC"), 660, "sq", false);
        assert_eq!(b660, TrayBadge::Ldac660);
        assert_eq!(b660.accent_rgb(false), [0xF5, 0x9E, 0x0B]); // Yellow/Amber #F59E0B

        // Fallback to configured quality when bitrate isn't reported yet
        assert_eq!(TrayBadge::from_stream(true, Some("LDAC"), 0, "sq", false), TrayBadge::Ldac660);
        assert_eq!(TrayBadge::from_stream(true, Some("LDAC"), 0, "hq", false), TrayBadge::Ldac990);

        let aac = TrayBadge::from_stream(true, Some("AAC"), 256, "hq", false);
        assert_eq!(aac, TrayBadge::Aac);
        assert_eq!(aac.accent_rgb(false), [0x00, 0x78, 0xD7]); // Blue #0078D7

        let sbc_xq = TrayBadge::from_stream(true, Some("SBC XQ"), 552, "hq", false);
        assert_eq!(sbc_xq, TrayBadge::SbcXq);
        assert_eq!(sbc_xq.accent_rgb(false), [0xF5, 0x9E, 0x0B]); // Amber #F59E0B

        let sbc = TrayBadge::from_stream(true, Some("SBC"), 328, "hq", false);
        assert_eq!(sbc, TrayBadge::Sbc);
        assert_eq!(sbc.accent_rgb(false), [0xF5, 0x9E, 0x0B]); // Amber #F59E0B

        let idle = TrayBadge::from_stream(false, None, 0, "hq", false);
        assert_eq!(idle, TrayBadge::NativeIdle);
        assert_eq!(idle.accent_rgb(false), [0x8A, 0x8A, 0x8A]); // Neutral Grey #8A8A8A
    }
}
