//! The tray icon as a battery level (issue #807): the percentage as digits
//! filling the icon, in the taskbar's text colour.
//!
//! GDI draws the digits white on black into a DIB; the brightness of each
//! pixel then becomes its alpha, so the edges stay smooth on any taskbar.
//! Grayscale antialiasing only: ClearType's coloured fringes would show.

use std::ffi::c_void;

use windows::Win32::Foundation::{COLORREF, RECT, SIZE};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CLIP_DEFAULT_PRECIS, CreateCompatibleDC,
    CreateDIBSection, CreateFontW, DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
    DeleteDC, DeleteObject, DrawTextW, FF_SWISS, FW_BOLD, GetTextExtentPoint32W, HFONT, HGDIOBJ, OUT_TT_PRECIS,
    SelectObject, SetBkMode, SetTextColor, TRANSPARENT, VARIABLE_PITCH,
};
use windows::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW};
use windows::core::w;

/// Whether the taskbar is light (Windows' mode, not the apps' mode): dark
/// digits then. Dark when the setting is missing, as Windows' default.
pub fn taskbar_is_light() -> bool {
    let mut value = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: NUL-terminated literals; a u32 buffer with its size
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("SystemUsesLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(std::ptr::from_mut(&mut value).cast::<c_void>()),
            Some(&mut size),
        )
    };
    status.is_ok() && value != 0
}

/// The digits of `percent` (at most 100) as a `size` x `size` RGBA image,
/// white on a dark taskbar and black on a light one. None when GDI fails.
pub fn battery_rgba(size: u32, percent: u8, light_taskbar: bool) -> Option<Vec<u8>> {
    let text: Vec<u16> = percent.min(100).to_string().encode_utf16().collect();
    let coverage = centre_rows(draw_white(size, &text)?, size as usize);
    let ink: [u8; 3] = if light_taskbar { [0, 0, 0] } else { [255, 255, 255] };
    let mut rgba = Vec::with_capacity(coverage.len() * 4);
    for alpha in coverage {
        rgba.extend_from_slice(&[ink[0], ink[1], ink[2], alpha]);
    }
    Some(rgba)
}

/// Renders a short high-contrast codec/status badge (`LDAC`, `AAC`, `SBC`,
/// `BT`, `...`) as a `size` x `size` RGBA image suitable for the Windows 10
/// system tray. When `active_bar` is true, a crisp bottom accent underline
/// distinguishes an active LDAC/AAC/SBC stream from idle native Bluetooth.
pub fn status_badge_rgba(
    size: u32,
    label: &str,
    light_taskbar: bool,
    accent: Option<[u8; 3]>,
    active_bar: bool,
) -> Option<Vec<u8>> {
    let label = label.trim();
    if label.is_empty() {
        return None;
    }
    let text: Vec<u16> = label.encode_utf16().collect();
    let side = size as usize;
    let coverage = centre_rows(draw_white(size, &text)?, side);
    let ink: [u8; 3] = accent.unwrap_or(if light_taskbar { [16, 16, 16] } else { [235, 235, 235] });
    let mut rgba = Vec::with_capacity(coverage.len() * 4);
    let bar_rows = if active_bar && side >= 16 { (side / 12).max(2) } else { 0 };
    for (idx, alpha) in coverage.into_iter().enumerate() {
        let y = idx / side;
        let x = idx % side;
        if bar_rows > 0 && y >= side - bar_rows && x >= 1 && x + 1 < side {
            rgba.extend_from_slice(&[ink[0], ink[1], ink[2], 255]);
        } else {
            rgba.extend_from_slice(&[ink[0], ink[1], ink[2], alpha]);
        }
    }
    Some(rgba)
}

/// Exact status indicator LED colors shared across the dynamic tray icon corner
/// dot and the BlueCaster Hi-Fi tray flyout header.
pub const LED_LDAC_990: [u8; 3] = [0x22, 0xC5, 0x5E]; // #22C55E Green
pub const LED_SBC_XQ: [u8; 3] = [0xF5, 0x9E, 0x0B]; // #F59E0B Yellow / Amber
pub const LED_LDAC_660: [u8; 3] = LED_SBC_XQ; // Alias retained for legacy CLI --quality sq
pub const LED_AAC: [u8; 3] = [0x00, 0x78, 0xD7]; // #0078D7 Blue
pub const LED_STANDBY: [u8; 3] = [0x8A, 0x8A, 0x8A]; // #8A8A8A Neutral Grey

/// Pixel-aligned crisp bitmap glyph patterns (each string is one row; '#' = ink).
fn bitmap_glyph_small(ch: char, wide: bool) -> &'static [&'static str] {
    if wide {
        // 3x7 bold geometric glyphs (exact fit for 20 px LDAC & 16 px AAC/SBC)
        match ch {
            'L' => &["#..", "#..", "#..", "#..", "#..", "#..", "###"],
            'D' => &["##.", "#.#", "#.#", "#.#", "#.#", "#.#", "##."],
            'A' => &[".#.", "#.#", "#.#", "###", "#.#", "#.#", "#.#"],
            'C' => &[".##", "#..", "#..", "#..", "#..", "#..", ".##"],
            'S' => &[".##", "#..", "#..", ".#.", "..#", "..#", "##."],
            'B' => &["##.", "#.#", "#.#", "##.", "#.#", "#.#", "##."],
            _ => &["..."],
        }
    } else {
        // Compact 16 px LDAC glyphs (L and C are 2px wide so all 4 letters + right curve fit in 16px)
        match ch {
            'L' => &["#.", "#.", "#.", "#.", "#.", "#.", "##"],
            'D' => &["##.", "#.#", "#.#", "#.#", "#.#", "#.#", "##."],
            'A' => &[".#.", "#.#", "#.#", "###", "#.#", "#.#", "#.#"],
            'C' => &["##", "#.", "#.", "#.", "#.", "#.", "##"],
            'S' => &[".##", "#..", "#..", ".#.", "..#", "..#", "##."],
            'B' => &["##.", "#.#", "#.#", "##.", "#.#", "#.#", "##."],
            _ => &[".."],
        }
    }
}

/// 4x9 crisp geometric glyphs for 24 px (150% DPI) badges.
fn bitmap_glyph_med(ch: char) -> &'static [&'static str] {
    match ch {
        'L' => &["#...", "#...", "#...", "#...", "#...", "#...", "#...", "#...", "####"],
        'D' => &["###.", "#..#", "#..#", "#..#", "#..#", "#..#", "#..#", "#..#", "###."],
        'A' => &[".##.", "#..#", "#..#", "#..#", "####", "#..#", "#..#", "#..#", "#..#"],
        'C' => &[".###", "#...", "#...", "#...", "#...", "#...", "#...", "#...", ".###"],
        'S' => &[".###", "#...", "#...", ".##.", "..##", "...#", "...#", "#..#", ".##."],
        'B' => &["###.", "#..#", "#..#", "###.", "#..#", "#..#", "#..#", "#..#", "###."],
        _ => &["...."],
    }
}

/// 5x11 crisp bold geometric glyphs for 32 px (200% DPI) badges.
fn bitmap_glyph_large(ch: char) -> &'static [&'static str] {
    match ch {
        'L' => &["##...", "##...", "##...", "##...", "##...", "##...", "##...", "##...", "##...", "#####", "#####"],
        'D' => &["####.", "##..#", "##..#", "##..#", "##..#", "##..#", "##..#", "##..#", "##..#", "####.", "###.."],
        'A' => &["..#..", ".###.", "##.##", "##.##", "##.##", "#####", "#####", "##.##", "##.##", "##.##", "##.##"],
        'C' => &[".####", "#####", "##...", "##...", "##...", "##...", "##...", "##...", "##...", "#####", ".####"],
        'S' => &[".####", "#####", "##...", "##...", ".###.", "..###", "...##", "...##", "##.##", "#####", ".###."],
        'B' => &["####.", "#####", "##..#", "##..#", "####.", "####.", "##..#", "##..#", "##..#", "#####", "####."],
        _ => &["....."],
    }
}

/// Signed distance to a rounded rectangle centered at `(cx, cy)` with half-extents `(hx, hy)` and corner radius `r`.
fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let out = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    out + inside - r
}

/// Blends an anti-aliased 4x4 supersampled corner status LED dot (with crisp
/// dark outline halo) onto an existing `size x size` RGBA icon buffer.
fn overlay_status_led(rgba: &mut [u8], size: usize, dot: [u8; 3]) {
    let s = size as f32;
    let dot_r = (s * 0.168).max(2.15);
    let halo_r = dot_r + (s * 0.055).max(0.95);
    let cx = s - halo_r - 0.35;
    let cy = s - halo_r - 0.35;
    const SUB: usize = 4;
    let inv_sub = 1.0 / (SUB as f32);
    let inv_samples = 1.0 / ((SUB * SUB) as f32);
    let halo_col = [18.0f32, 18.0, 22.0];

    let min_x = (cx - halo_r - 1.5).floor().max(0.0) as usize;
    let min_y = (cy - halo_r - 1.5).floor().max(0.0) as usize;
    for py in min_y..size {
        for px in min_x..size {
            let mut dr = 0.0f32;
            let mut dg = 0.0f32;
            let mut db = 0.0f32;
            let mut da = 0.0f32;
            for sy in 0..SUB {
                let y = py as f32 + (sy as f32 + 0.5) * inv_sub;
                for sx in 0..SUB {
                    let x = px as f32 + (sx as f32 + 0.5) * inv_sub;
                    let d = (x - cx).hypot(y - cy);
                    if d <= dot_r {
                        dr += f32::from(dot[0]);
                        dg += f32::from(dot[1]);
                        db += f32::from(dot[2]);
                        da += 1.0;
                    } else if d <= halo_r {
                        dr += halo_col[0];
                        dg += halo_col[1];
                        db += halo_col[2];
                        da += 1.0;
                    }
                }
            }
            if da <= 0.0 {
                continue;
            }
            let cov = da * inv_samples;
            let sr = dr / da;
            let sg = dg / da;
            let sb = db / da;
            let idx = (py * size + px) * 4;
            let dst_a = f32::from(rgba[idx + 3]) / 255.0;
            let out_a = cov + dst_a * (1.0 - cov);
            if out_a > 0.0 {
                let r = (sr * cov + f32::from(rgba[idx]) * dst_a * (1.0 - cov)) / out_a;
                let g = (sg * cov + f32::from(rgba[idx + 1]) * dst_a * (1.0 - cov)) / out_a;
                let b = (sb * cov + f32::from(rgba[idx + 2]) * dst_a * (1.0 - cov)) / out_a;
                rgba[idx] = r.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = g.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = b.round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

fn blit_glyph_rows(rgba: &mut [u8], size: usize, rows: &[&str], x0: usize, y0: usize, ink: [u8; 3]) {
    for (dy, row) in rows.iter().enumerate() {
        let py = y0 + dy;
        if py >= size {
            continue;
        }
        for (dx, ch) in row.chars().enumerate() {
            if ch != '#' {
                continue;
            }
            let px = x0 + dx;
            if px >= size {
                continue;
            }
            let idx = (py * size + px) * 4;
            rgba[idx] = ink[0];
            rgba[idx + 1] = ink[1];
            rgba[idx + 2] = ink[2];
            rgba[idx + 3] = 255;
        }
    }
}

/// Renders the iconic **LDAC** codec tray badge — crisp high-contrast white/black
/// framed horizontal badge with bold **`LDAC`** lettering, the signature solid
/// black right-side curved/notched accent block, and an optional bottom-right
/// status indicator LED (`#22C55E` Green for LDAC 990, `#F59E0B` Yellow for LDAC 660).
/// Pixel-aligned for razor-sharp readability at 16, 20, 24, and 32 px.
pub fn ldac_badge_rgba(size: u32, status_dot: Option<[u8; 3]>) -> Option<Vec<u8>> {
    if !(12..=256).contains(&size) {
        return None;
    }
    let side = size as usize;
    let mut rgba = vec![0u8; side * side * 4];

    // Frame geometry biased slightly upward so the bottom-right LED dot never covers 'C'
    let border: usize = if side >= 28 { 2 } else { 1 };
    let (top, bot) = match side {
        12..=17 => (2usize, side.saturating_sub(3)),
        18..=21 => (3usize, side.saturating_sub(4)),
        22..=26 => (3usize, side.saturating_sub(4)),
        _ => ((side * 14) / 100, (side * 80) / 100),
    };
    let left = 0usize;
    let right = side;
    let frame_h = bot.saturating_sub(top).max(border * 2 + 1);
    let mid_y = top as f32 + frame_h as f32 * 0.5;
    let half_h = (frame_h.saturating_sub(border * 2) as f32 * 0.5).max(1.0);

    // Signature right-side curved solid black accent block (concave-left ')' bow)
    let (cap_min, cap_curve) = match side {
        12..=17 => (0.6f32, 1.15f32),
        18..=21 => (1.5f32, 1.35f32),
        22..=26 => (1.9f32, 1.85f32),
        _ => (side as f32 * 0.085, side as f32 * 0.095),
    };
    let inner_right = (right - border) as f32;

    for py in top..bot {
        let on_top_bot = py < top + border || py >= bot - border;
        let ny = (((py as f32 + 0.5) - mid_y) / half_h).clamp(-1.0, 1.0);
        let curve_x = inner_right - cap_min - cap_curve * (ny * ny);
        for px in left..right {
            let on_left_right = px < left + border || px >= right - border;
            let idx = (py * side + px) * 4;
            if on_top_bot || on_left_right || (px as f32 + 0.5) >= curve_x {
                // High-contrast crisp LDAC black frame & right-side curved accent block
                rgba[idx] = 14;
                rgba[idx + 1] = 14;
                rgba[idx + 2] = 16;
                rgba[idx + 3] = 255;
            } else {
                // Pure bright white interior
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 255;
            }
        }
    }

    // Pixel-aligned bold black "LDAC" lettering
    let ink = [10u8, 10, 12];
    if side <= 17 {
        // 16 px: L(2) _ D(3) _ A(3) _ C(2) = 13 px starting at x=2, y centered in frame
        let gh = 7usize;
        let y0 = top + (frame_h.saturating_sub(gh)) / 2;
        let glyphs = [
            bitmap_glyph_small('L', false),
            bitmap_glyph_small('D', false),
            bitmap_glyph_small('A', false),
            bitmap_glyph_small('C', false),
        ];
        let mut x = border + 1;
        for g in glyphs {
            blit_glyph_rows(&mut rgba, side, g, x, y0, ink);
            x += g[0].len() + 1;
        }
    } else if side <= 22 {
        // 20 px: L(3) _ D(3) _ A(3) _ C(3) = 15 px starting at x=2, leaving cols 17..20 for curved black cap
        let gh = 7usize;
        let y0 = top + (frame_h.saturating_sub(gh)) / 2;
        let glyphs = [
            bitmap_glyph_small('L', true),
            bitmap_glyph_small('D', true),
            bitmap_glyph_small('A', true),
            bitmap_glyph_small('C', true),
        ];
        let mut x = border + 1;
        for g in glyphs {
            blit_glyph_rows(&mut rgba, side, g, x, y0, ink);
            x += g[0].len() + 1;
        }
    } else if side <= 27 {
        // 24 px: L(4) _ D(4) _ A(4) _ C(4) = 19 px starting at x=2, leaving cols 21..24 for curved cap
        let gh = 9usize;
        let y0 = top + (frame_h.saturating_sub(gh)) / 2;
        let mut x = border + 1;
        for ch in ['L', 'D', 'A', 'C'] {
            let g = bitmap_glyph_med(ch);
            blit_glyph_rows(&mut rgba, side, g, x, y0, ink);
            x += g[0].len() + 1;
        }
    } else {
        // 32 px+: 5x11 bold glyphs (scaled cleanly if > 36 px)
        let scale = (side / 32).max(1);
        let gh = 11 * scale;
        let y0 = top + (frame_h.saturating_sub(gh)) / 2;
        let mut x = border + (2 * scale);
        for ch in ['L', 'D', 'A', 'C'] {
            let g = bitmap_glyph_large(ch);
            for (dy, row) in g.iter().enumerate() {
                for (dx, c) in row.chars().enumerate() {
                    if c != '#' {
                        continue;
                    }
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = x + dx * scale + sx;
                            let py = y0 + dy * scale + sy;
                            if px < side && py < side {
                                let idx = (py * side + px) * 4;
                                rgba[idx] = ink[0];
                                rgba[idx + 1] = ink[1];
                                rgba[idx + 2] = ink[2];
                                rgba[idx + 3] = 255;
                            }
                        }
                    }
                }
            }
            x += (g[0].len() + 1) * scale;
        }
    }

    if let Some(dot) = status_dot {
        overlay_status_led(&mut rgba, side, dot);
    }
    Some(rgba)
}

/// Renders a rounded-square codec plate (used for metallic silver-white **AAC**
/// and matte charcoal-black **SBC** badges) with crisp pixel-aligned 3-letter
/// glyphs and an optional bottom-right status LED indicator dot.
fn square_codec_badge_rgba(
    size: u32,
    letters: [char; 3],
    metallic_silver: bool,
    status_dot: Option<[u8; 3]>,
) -> Option<Vec<u8>> {
    if !(12..=256).contains(&size) {
        return None;
    }
    let side = size as usize;
    let s = side as f32;
    let mut rgba = vec![0u8; side * side * 4];

    let pad = (s * 0.03).max(0.5);
    let cx = s * 0.5;
    let cy = s * 0.5;
    let half = s * 0.5 - pad;
    let radius = (s * 0.16).max(2.0);
    let border_w = (s * 0.055).max(1.0);
    const SUB: usize = 4;
    let inv_sub = 1.0 / (SUB as f32);
    let inv_samples = 1.0 / ((SUB * SUB) as f32);

    for py in 0..side {
        // Subtle horizontal brushed-metal variation on silver AAC plate
        let brush = if metallic_silver && py % 2 == 0 { 4.0f32 } else { -3.0f32 };
        for px in 0..side {
            let mut r_acc = 0.0f32;
            let mut g_acc = 0.0f32;
            let mut b_acc = 0.0f32;
            let mut a_acc = 0.0f32;
            for sy in 0..SUB {
                let y = py as f32 + (sy as f32 + 0.5) * inv_sub;
                for sx in 0..SUB {
                    let x = px as f32 + (sx as f32 + 0.5) * inv_sub;
                    let d = sd_rounded_box(x, y, cx, cy, half, half, radius);
                    if d <= 0.0 {
                        let t = ((x + y) / (2.0 * s)).clamp(0.0, 1.0);
                        let (r, g, b) = if metallic_silver {
                            if d > -border_w {
                                // Metallic silver bezel border
                                (116.0, 122.0, 132.0)
                            } else {
                                // Brushed silver-white sheen (#FAFBFD top-left -> #B4BBC5 bottom-right)
                                (
                                    (250.0 - 70.0 * t + brush).clamp(0.0, 255.0),
                                    (251.0 - 64.0 * t + brush).clamp(0.0, 255.0),
                                    (253.0 - 56.0 * t + brush).clamp(0.0, 255.0),
                                )
                            }
                        } else if d > -border_w {
                            (64.0, 68.0, 76.0)
                        } else {
                            (22.0 + 8.0 * (1.0 - t), 24.0 + 8.0 * (1.0 - t), 28.0 + 8.0 * (1.0 - t))
                        };
                        r_acc += r;
                        g_acc += g;
                        b_acc += b;
                        a_acc += 1.0;
                    }
                }
            }
            if a_acc > 0.0 {
                let idx = (py * side + px) * 4;
                rgba[idx] = (r_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (g_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (b_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (a_acc * inv_samples * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    let ink = if metallic_silver { [12u8, 12, 16] } else { [248u8, 250, 252] };
    // Bias text slightly upward when a bottom-right status LED is drawn so both stay crystal clear
    let y_shift: isize = if status_dot.is_some() { -(side as isize / 16).max(1) } else { 0 };
    if side <= 18 {
        // 16 px: 3x7 bold letters (3 + 1 + 3 + 1 + 3 = 11 px centered in 16 px)
        let gh = 7usize;
        let total_w = 11usize;
        let x0 = (side.saturating_sub(total_w)) / 2;
        let y0 = ((side.saturating_sub(gh)) / 2).saturating_add_signed(y_shift);
        let mut x = x0;
        for ch in letters {
            let g = bitmap_glyph_small(ch, true);
            blit_glyph_rows(&mut rgba, side, g, x, y0, ink);
            x += g[0].len() + 1;
        }
    } else if side <= 26 {
        // 20 & 24 px: 4x9 bold letters (4 + 1 + 4 + 1 + 4 = 14 px centered)
        let gh = 9usize;
        let total_w = 14usize;
        let x0 = (side.saturating_sub(total_w)) / 2;
        let y0 = ((side.saturating_sub(gh)) / 2).saturating_add_signed(y_shift);
        let mut x = x0;
        for ch in letters {
            let g = bitmap_glyph_med(ch);
            blit_glyph_rows(&mut rgba, side, g, x, y0, ink);
            x += g[0].len() + 1;
        }
    } else {
        // 32 px+: 5x11 bold letters (with 2px gap -> 19 px centered, scaled if > 40 px)
        let scale = (side / 32).max(1);
        let gap = 2 * scale;
        let gh = 11 * scale;
        let total_w = (3 * 5 * scale) + 2 * gap;
        let x0 = (side.saturating_sub(total_w)) / 2;
        let y0 = ((side.saturating_sub(gh)) / 2).saturating_add_signed(y_shift);
        let mut x = x0;
        for ch in letters {
            let g = bitmap_glyph_large(ch);
            for (dy, row) in g.iter().enumerate() {
                for (dx, c) in row.chars().enumerate() {
                    if c != '#' {
                        continue;
                    }
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = x + dx * scale + sx;
                            let py = y0 + dy * scale + sy;
                            if px < side && py < side {
                                let idx = (py * side + px) * 4;
                                rgba[idx] = ink[0];
                                rgba[idx + 1] = ink[1];
                                rgba[idx + 2] = ink[2];
                                rgba[idx + 3] = 255;
                            }
                        }
                    }
                }
            }
            x += 5 * scale + gap;
        }
    }

    if let Some(dot) = status_dot {
        overlay_status_led(&mut rgba, side, dot);
    }
    Some(rgba)
}

/// Renders the metallic silver-white **AAC** tray badge with bold black **`AAC`**
/// lettering and an optional bottom-right status LED indicator dot (`#0078D7` Blue).
pub fn aac_badge_rgba(size: u32, status_dot: Option<[u8; 3]>) -> Option<Vec<u8>> {
    square_codec_badge_rgba(size, ['A', 'A', 'C'], true, status_dot)
}

/// Renders the matte charcoal-black **SBC** tray badge with bold white **`SBC`**
/// lettering and an optional bottom-right status LED indicator dot.
pub fn sbc_badge_rgba(size: u32, status_dot: Option<[u8; 3]>) -> Option<Vec<u8>> {
    square_codec_badge_rgba(size, ['S', 'B', 'C'], false, status_dot)
}

/// Distance from point `(px, py)` to line segment `(ax, ay)-(bx, by)`.
fn dist_to_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;
    if len_sq <= 1e-6 {
        return ((px - ax).powi(2) + (py - ay).powi(2)).sqrt();
    }
    let t = (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0);
    let cx = ax + t * dx;
    let cy = ay + t * dy;
    ((px - cx).powi(2) + (py - cy).powi(2)).sqrt()
}

/// Renders a crisp, 4x4 supersampled anti-aliased native Windows Bluetooth rune
/// icon at `size` x `size` RGBA, with an optional haloed status indicator dot
/// in the bottom-right corner (gold for LDAC, cyan for AAC, green for SBC,
/// blue for switching; `None` for clean Standby / Native Windows BT).
pub fn bluetooth_icon_rgba(
    size: u32,
    light_taskbar: bool,
    rune_color: Option<[u8; 3]>,
    status_dot: Option<[u8; 3]>,
) -> Option<Vec<u8>> {
    if size == 0 || size > 256 {
        return None;
    }
    let side = size as usize;
    let rune_ink = rune_color.unwrap_or(if light_taskbar { [28, 34, 42] } else { [242, 246, 252] });
    // Classic Bluetooth rune segments in normalized [0..1] x [0..1] icon space,
    // shifted slightly left when a status dot is present so both stay legible.
    let cx = if status_dot.is_some() { 0.44f32 } else { 0.50f32 };
    let top = 0.10f32;
    let bot = 0.90f32;
    let rx = cx + 0.23f32;
    let lx = cx - 0.21f32;
    let upper_y = 0.30f32;
    let lower_y = 0.70f32;
    let segments: [(f32, f32, f32, f32); 5] = [
        (cx, top, cx, bot),         // vertical spine
        (cx, top, rx, upper_y),     // upper triangle top edge
        (rx, upper_y, lx, lower_y), // upper-right through center to lower-left
        (cx, bot, rx, lower_y),     // lower triangle bottom edge
        (rx, lower_y, lx, upper_y), // lower-right through center to upper-left
    ];
    let stroke_half = if size <= 16 { 0.056f32 } else { 0.048f32 };
    let dot_cx = 0.77f32;
    let dot_cy = 0.77f32;
    let dot_r = 0.175f32;
    let halo_r = 0.245f32;

    let mut rgba = vec![0u8; side * side * 4];
    const SUB: usize = 4;
    let inv_sub = 1.0f32 / (SUB as f32);
    let inv_side = 1.0f32 / (side as f32);
    let inv_samples = 1.0f32 / ((SUB * SUB) as f32);

    for py in 0..side {
        for px in 0..side {
            let mut r_acc = 0.0f32;
            let mut g_acc = 0.0f32;
            let mut b_acc = 0.0f32;
            let mut a_acc = 0.0f32;
            for sy in 0..SUB {
                let ny = (py as f32 + (sy as f32 + 0.5) * inv_sub) * inv_side;
                for sx in 0..SUB {
                    let nx = (px as f32 + (sx as f32 + 0.5) * inv_sub) * inv_side;
                    if let Some(dot) = status_dot {
                        let dd = ((nx - dot_cx).powi(2) + (ny - dot_cy).powi(2)).sqrt();
                        if dd <= dot_r {
                            r_acc += f32::from(dot[0]);
                            g_acc += f32::from(dot[1]);
                            b_acc += f32::from(dot[2]);
                            a_acc += 1.0;
                            continue;
                        }
                        if dd <= halo_r {
                            // Transparent knockout ring so status dot pops cleanly over the rune
                            continue;
                        }
                    }
                    let mut hit = false;
                    for &(ax, ay, bx, by) in &segments {
                        if dist_to_segment(nx, ny, ax, ay, bx, by) <= stroke_half {
                            hit = true;
                            break;
                        }
                    }
                    if hit {
                        r_acc += f32::from(rune_ink[0]);
                        g_acc += f32::from(rune_ink[1]);
                        b_acc += f32::from(rune_ink[2]);
                        a_acc += 1.0;
                    }
                }
            }
            let idx = (py * side + px) * 4;
            if a_acc > 0.0 {
                rgba[idx] = (r_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 1] = (g_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 2] = (b_acc / a_acc).round().clamp(0.0, 255.0) as u8;
                rgba[idx + 3] = (a_acc * inv_samples * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }
    Some(rgba)
}

/// Moves the drawn rows to the middle: GDI centres the line with its
/// descent, which leaves digits low
fn centre_rows(coverage: Vec<u8>, side: usize) -> Vec<u8> {
    let inked = |y: &usize| coverage[y * side..(y + 1) * side].iter().any(|&a| a > 0);
    let (Some(top), Some(bottom)) = ((0..side).find(inked), (0..side).rev().find(inked)) else {
        return coverage;
    };
    let shift = (side - 1 - bottom) as isize - top as isize;
    let shift = shift / 2;
    if shift == 0 {
        return coverage;
    }
    let mut out = vec![0u8; coverage.len()];
    for y in top..=bottom {
        let to = (y as isize + shift) as usize;
        out[to * side..(to + 1) * side].copy_from_slice(&coverage[y * side..(y + 1) * side]);
    }
    out
}

/// Selects a GDI object into a DC for its scope, then puts the old one back
/// and deletes the new one
struct Selected {
    dc: windows::Win32::Graphics::Gdi::HDC,
    old: HGDIOBJ,
    new: HGDIOBJ,
}

impl Selected {
    fn new(dc: windows::Win32::Graphics::Gdi::HDC, new: HGDIOBJ) -> Selected {
        // SAFETY: a valid DC and object, both owned by the caller
        let old = unsafe { SelectObject(dc, new) };
        Selected { dc, old, new }
    }
}

impl Drop for Selected {
    fn drop(&mut self) {
        // SAFETY: puts back what new() replaced, then frees the object it
        // created (no longer selected)
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.new);
        }
    }
}

fn font(height: i32) -> HFONT {
    // SAFETY: a NUL-terminated face name; GDI falls back to a similar font
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            FW_BOLD.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_TT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            (VARIABLE_PITCH.0 | FF_SWISS.0) as u32,
            w!("Segoe UI"),
        )
    }
}

/// Coverage (0-255) per pixel, rows from the top, of `text` drawn as large
/// as fits into `size` x `size`
fn draw_white(size: u32, text: &[u16]) -> Option<Vec<u8>> {
    let side = i32::try_from(size).ok().filter(|&s| s > 0 && s <= 256)?;
    // SAFETY: a memory DC compatible with the screen, deleted below
    let dc = unsafe { CreateCompatibleDC(None) };
    if dc.is_invalid() {
        return None;
    }
    let out = draw_in(dc, side, text);
    // SAFETY: the DC created above; everything selected into it is back out
    unsafe {
        let _ = DeleteDC(dc);
    }
    out
}

fn draw_in(dc: windows::Win32::Graphics::Gdi::HDC, side: i32, text: &[u16]) -> Option<Vec<u8>> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side,
            // Negative: rows from the top
            biHeight: -side,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    // SAFETY: a 32-bit top-down DIB; `bits` receives its pixels, which live
    // as long as the bitmap (selected below, deleted by Selected's drop)
    let bitmap = unsafe { CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }.ok()?;
    if bits.is_null() {
        // SAFETY: the bitmap created above, not selected anywhere
        unsafe {
            let _ = DeleteObject(bitmap.into());
        }
        return None;
    }
    let _bitmap = Selected::new(dc, bitmap.into());

    // The largest font whose digits fit: two digits fill the icon, "100"
    // gets a smaller one
    let mut height = side + side / 4;
    let chosen = loop {
        let f = font(height);
        if f.is_invalid() {
            return None;
        }
        let selected = Selected::new(dc, f.into());
        let mut extent = SIZE::default();
        // SAFETY: the DC with the font selected; text and its length
        let fits = unsafe { GetTextExtentPoint32W(dc, text, &mut extent) }.as_bool()
            && extent.cx <= side
            && extent.cy <= side + side / 2;
        if fits || height <= 6 {
            break selected;
        }
        drop(selected);
        height -= 1;
    };

    let mut rect = RECT { left: 0, top: 0, right: side, bottom: side };
    let mut owned = text.to_vec();
    // SAFETY: the DC with the bitmap and font selected; a writable copy of
    // the text, as DrawTextW may modify it
    unsafe {
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00FF_FFFF));
        DrawTextW(dc, &mut owned, &mut rect, DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX);
    }
    drop(chosen);

    let count = (side * side) as usize;
    // SAFETY: the DIB's pixels: `count` BGRA u32s, alive while _bitmap is
    let pixels = unsafe { std::slice::from_raw_parts(bits.cast::<u32>(), count) };
    // The brightest channel: the coverage of white text on black
    let coverage = pixels.iter().map(|p| ((p >> 16) & 0xFF).max((p >> 8) & 0xFF).max(p & 0xFF) as u8).collect();
    Some(coverage)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ink_columns(rgba: &[u8], size: usize) -> (usize, usize) {
        let inked: Vec<usize> = (0..size).filter(|&x| (0..size).any(|y| rgba[(y * size + x) * 4 + 3] > 64)).collect();
        (*inked.first().unwrap(), *inked.last().unwrap())
    }

    #[test]
    fn digits_are_drawn_inside_the_icon() {
        for size in [16u32, 20, 24, 32] {
            for percent in [5u8, 42, 100] {
                let rgba = battery_rgba(size, percent, false).unwrap();
                assert_eq!(rgba.len(), (size * size * 4) as usize);
                let (first, last) = ink_columns(&rgba, size as usize);
                assert!(last > first, "{percent}% at {size} px: nothing drawn");
                // Every pixel is white, only its alpha varies
                assert!(rgba.chunks(4).all(|p| p[..3] == [255, 255, 255]));
            }
        }
    }

    #[test]
    fn digits_stand_in_the_middle() {
        for size in [16usize, 20, 24] {
            let rgba = battery_rgba(size as u32, 42, false).unwrap();
            let inked = |y: &usize| (0..size).any(|x| rgba[(y * size + x) * 4 + 3] > 0);
            let top = (0..size).find(inked).unwrap();
            let below = size - 1 - (0..size).rev().find(inked).unwrap();
            assert!(top.abs_diff(below) <= 1, "{size} px: {top} above, {below} below");
        }
    }

    #[test]
    fn a_light_taskbar_gets_black_digits() {
        let rgba = battery_rgba(16, 80, true).unwrap();
        assert!(rgba.chunks(4).all(|p| p[..3] == [0, 0, 0]));
        assert!(rgba.chunks(4).any(|p| p[3] == 255));
    }

    #[test]
    fn two_digits_fill_most_of_the_width() {
        let rgba = battery_rgba(20, 88, false).unwrap();
        let (first, last) = ink_columns(&rgba, 20);
        assert!(last - first >= 12, "88 spans columns {first}..{last}");
    }

    #[test]
    fn status_badges_render_for_codecs_and_idle() {
        for size in [16u32, 20, 24, 32] {
            for (label, accent, bar) in [
                ("LDAC", Some([255, 204, 0]), true),
                ("AAC", Some([90, 200, 250]), true),
                ("SBC", None, true),
                ("BT", None, false),
            ] {
                let rgba = status_badge_rgba(size, label, false, accent, bar).unwrap();
                assert_eq!(rgba.len(), (size * size * 4) as usize);
                let (first, last) = ink_columns(&rgba, size as usize);
                assert!(last > first, "{label} at {size} px: nothing drawn");
            }
        }
        assert!(status_badge_rgba(16, "", false, None, false).is_none());
    }

    #[test]
    fn bluetooth_icon_renders_at_all_sizes_with_optional_status_dot() {
        for size in [16u32, 20, 24, 32] {
            let idle = bluetooth_icon_rgba(size, false, None, None).unwrap();
            assert_eq!(idle.len(), (size * size * 4) as usize);
            let (first, last) = ink_columns(&idle, size as usize);
            assert!(last > first, "idle rune at {size} px drew nothing");

            let gold = [255u8, 200, 42];
            let ldac = bluetooth_icon_rgba(size, false, None, Some(gold)).unwrap();
            assert_eq!(ldac.len(), (size * size * 4) as usize);
            // Bottom-right status dot must emit gold pixels
            let has_gold = ldac.chunks(4).any(|p| p[3] > 200 && p[0] > 220 && p[1] > 170 && p[2] < 80);
            assert!(has_gold, "LDAC gold status dot missing at {size} px");
        }
        assert!(bluetooth_icon_rgba(0, false, None, None).is_none());
    }

    #[test]
    fn dynamic_ldac_aac_and_sbc_badges_render_with_exact_led_colors() {
        for size in [16u32, 20, 24, 32] {
            // LDAC 990: crisp white/black badge + Green (#22C55E) LED dot
            let ldac990 = ldac_badge_rgba(size, Some(LED_LDAC_990)).unwrap();
            assert_eq!(ldac990.len(), (size * size * 4) as usize);
            let has_white = ldac990.chunks(4).any(|p| p[3] == 255 && p[0] > 240 && p[1] > 240 && p[2] > 240);
            let has_black = ldac990.chunks(4).any(|p| p[3] == 255 && p[0] < 24 && p[1] < 24 && p[2] < 24);
            let has_green = ldac990.chunks(4).any(|p| p[3] > 200 && p[1] > 170 && p[0] < 80 && p[2] < 130);
            assert!(has_white && has_black && has_green, "LDAC 990 badge at {size} px missing elements");

            // LDAC 660: crisp white/black badge + Yellow/Amber (#F59E0B) LED dot
            let ldac660 = ldac_badge_rgba(size, Some(LED_LDAC_660)).unwrap();
            let has_amber = ldac660.chunks(4).any(|p| p[3] > 200 && p[0] > 210 && p[1] > 130 && p[2] < 60);
            assert!(has_amber, "LDAC 660 yellow/amber LED missing at {size} px");

            // AAC: metallic silver-white plate + bold black lettering + Blue (#0078D7) LED dot
            let aac = aac_badge_rgba(size, Some(LED_AAC)).unwrap();
            assert_eq!(aac.len(), (size * size * 4) as usize);
            let has_silver = aac.chunks(4).any(|p| p[3] == 255 && p[0] > 200 && p[1] > 200 && p[2] > 205);
            let has_blue = aac.chunks(4).any(|p| p[3] > 200 && p[2] > 180 && p[0] < 40);
            assert!(has_silver && has_blue, "AAC badge at {size} px missing silver plate or blue LED");

            // SBC-XQ / SBC: matte charcoal-black plate + bold white lettering + Amber (#F59E0B) LED dot
            let sbc = sbc_badge_rgba(size, Some(LED_SBC_XQ)).unwrap();
            assert_eq!(sbc.len(), (size * size * 4) as usize);
            let has_sbc_amber = sbc.chunks(4).any(|p| p[3] > 200 && p[0] > 210 && p[1] > 130 && p[2] < 60);
            assert!(has_sbc_amber, "SBC-XQ yellow/amber LED missing at {size} px");
        }
        assert!(ldac_badge_rgba(8, None).is_none());
        assert!(aac_badge_rgba(0, None).is_none());
    }
}
