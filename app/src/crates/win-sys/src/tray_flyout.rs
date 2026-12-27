//! Native Windows 10 system tray flyout popup built with pure Win32 + GDI
//! (zero external UI framework, zero desktop window overhead).
//!
//! Styled to match Windows 10's native taskbar flyouts (Volume / Network / Action Center):
//! - Matte `#1F1F1F` / `#242424` charcoal surface (light mode `#F2F2F2`), crisp `0px` square corners,
//!   and `1px` `#333333` borders & section dividers
//! - Natural Title Case Segoe UI typography (`15px` SemiBold header, `12px` secondary metadata)
//! - Volume-free layout (native Windows taskbar speaker slider & volume keys control AVRCP directly)
//! - Contextual dark-slate auto-pause banner (`Playback paused for device switch` + `Resume Play`)
//! - Flat `0px` segmented codec selector (`LDAC 990` | `AAC VBR 5` | `SBC-XQ`) with `#0078D7` fill
//! - `Audio Endpoint & Devices` rows with `3px` `#0078D7` left accent bar, dynamic output subtitle,
//!   and green `Active` badge
//! - 3-button bottom action bar (`Auto-Switch` | `Verify Adapter` | `Restore Native BT`)
//!
//! Runs its borderless topmost popup HWND on a dedicated GUI thread so it never
//! blocks the main tray event loop or interferes with full-screen applications.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
    CreateCompatibleBitmap, CreateCompatibleDC, CreateDIBSection, CreateFontW, CreatePen, CreateSolidBrush,
    DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_RIGHT, DT_SINGLELINE,
    DT_VCENTER, DeleteDC, DeleteObject, DrawTextW, EndPaint, FF_SWISS, FW_NORMAL, FW_SEMIBOLD, FillRect,
    GetMonitorInfoW, HBRUSH, HDC, HFONT, HGDIOBJ, HPEN, InvalidateRect, LineTo, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow, MoveToEx, OUT_TT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY, SelectObject,
    SetBkMode, SetTextColor, TRANSPARENT, VARIABLE_PITCH,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW,
    GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HWND_TOPMOST, IDC_ARROW, IDC_HAND, LoadCursorW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, SW_HIDE, SW_SHOW, SWP_NOACTIVATE, SetCursor, SetForegroundWindow,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_DESTROY,
    WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WNDCLASSW, WS_CLIPCHILDREN,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use crate::tray_badge::{LED_LDAC_990, LED_STANDBY, taskbar_is_light};

const WM_FLYOUT_UPDATE: u32 = WM_APP + 1;
const WM_FLYOUT_TOGGLE: u32 = WM_APP + 2;
const WM_FLYOUT_HIDE: u32 = WM_APP + 3;
const WM_FLYOUT_QUIT: u32 = WM_APP + 4;

/// Selectable fixed codec / quality presets in the tray flyout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlyoutCodec {
    Ldac990,
    Aac,
    SbcXq,
}

impl FlyoutCodec {
    pub const ALL: [FlyoutCodec; 3] = [FlyoutCodec::Ldac990, FlyoutCodec::Aac, FlyoutCodec::SbcXq];

    pub fn label(self) -> &'static str {
        match self {
            FlyoutCodec::Ldac990 => "LDAC 990",
            FlyoutCodec::Aac => "AAC VBR 5",
            FlyoutCodec::SbcXq => "SBC-XQ",
        }
    }
}

/// One registered target headphone row in the flyout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlyoutDevice {
    pub profile_name: String,
    pub label: String,
    /// Dynamic Windows playback endpoint name shown under the active headphone
    /// (e.g. `"Output: Technics EAH-AZ80 (BlueCaster Hi-Fi)"`).
    pub output_label: Option<String>,
    pub active: bool,
    pub connecting: bool,
    pub disconnecting: bool,
}

/// Live state rendered inside the native Win32 tray flyout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlyoutModel {
    pub streaming: bool,
    pub switching: bool,
    pub title: String,
    pub subtitle: String,
    pub hid_line: String,
    pub hid_connected: bool,
    /// Optional closed-loop RF link telemetry line shown while streaming
    /// (e.g. `"RF Link: RTT 4.1 ms · ACL 1 · RSSI -2 dB · LQ 255"`).
    pub rf_telemetry_line: Option<String>,
    /// True when idempotent SMTC auto-pause paused active playback upon headphone
    /// connect — renders the contextual Windows 10 info banner with `Resume Play`.
    pub auto_paused_banner: bool,
    pub selected_codec: FlyoutCodec,
    pub devices: Vec<FlyoutDevice>,
    pub auto_switch: bool,
    pub can_restore_native: bool,
    pub status_accent: [u8; 3],
}

impl Default for FlyoutModel {
    fn default() -> Self {
        Self {
            streaming: false,
            switching: false,
            title: "BlueCaster Hi-Fi Standby".into(),
            subtitle: "Native Windows BT".into(),
            hid_line: "HID: Managed by Native Windows BT".into(),
            hid_connected: false,
            rf_telemetry_line: None,
            auto_paused_banner: false,
            selected_codec: FlyoutCodec::Ldac990,
            devices: Vec::new(),
            auto_switch: true,
            can_restore_native: false,
            status_accent: LED_STANDBY,
        }
    }
}

/// User interaction emitted from the tray flyout back to the resident core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlyoutAction {
    ResumePlayback,
    SelectCodec(FlyoutCodec),
    SelectDevice(String),
    DisconnectDevice(String),
    ToggleAutoSwitch,
    VerifyAdapter,
    RestoreNativeBt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BoxRect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl BoxRect {
    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    fn to_win32(self) -> RECT {
        RECT { left: self.left, top: self.top, right: self.right, bottom: self.bottom }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HitTarget {
    ResumePlay,
    Codec(usize),
    Device(usize),
    AutoSwitch,
    VerifyAdapter,
    RestoreNative,
}

#[derive(Debug, Clone)]
struct Layout {
    width: i32,
    height: i32,
    header_rect: BoxRect,
    hid_badge_rect: BoxRect,
    rf_telemetry_rect: Option<BoxRect>,
    banner_div_y: Option<i32>,
    banner_rect: Option<BoxRect>,
    resume_btn: Option<BoxRect>,
    codec_div_y: i32,
    codec_label_rect: BoxRect,
    codec_frame: BoxRect,
    codec_btns: [BoxRect; 3],
    dev_div_y: i32,
    dev_label_rect: BoxRect,
    dev_btns: Vec<BoxRect>,
    footer_div_y: i32,
    footer_rect: BoxRect,
    auto_btn: BoxRect,
    verify_btn: BoxRect,
    restore_btn: BoxRect,
}

fn scale(px: i32, dpi: u32) -> i32 {
    ((px * dpi as i32) + 48) / 96
}

fn compute_layout(model: &FlyoutModel, dpi: u32) -> Layout {
    let s = |px: i32| scale(px, dpi);
    let width = s(364);
    let pad = s(16);
    let inner_w = width - pad * 2;
    let mut y = s(14);

    // 1. Header (15px SemiBold title + 12px codec/status subtitle)
    let header_rect = BoxRect { left: pad, top: y, right: width - pad, bottom: y + s(40) };
    y = header_rect.bottom + s(8);

    // 2. Compact HID status badge strip (0px sharp corners)
    let hid_badge_rect = BoxRect { left: pad, top: y, right: width - pad, bottom: y + s(24) };
    y = hid_badge_rect.bottom;

    // 2b. Optional closed-loop RF link telemetry strip (RTT, ACL backlog, RSSI, LQ)
    let rf_telemetry_rect = if model.rf_telemetry_line.is_some() {
        y += s(5);
        let r = BoxRect { left: pad, top: y, right: width - pad, bottom: y + s(16) };
        y = r.bottom + s(10);
        Some(r)
    } else {
        y += s(12);
        None
    };

    // 3. Optional Contextual Auto-Pause Banner (only shown when playback was paused for device switch)
    let (banner_div_y, banner_rect, resume_btn) = if model.auto_paused_banner {
        let div_y = y;
        y += s(10);
        let br = BoxRect { left: pad, top: y, right: width - pad, bottom: y + s(52) };
        let btn_w = s(84);
        let btn_h = s(26);
        let btn_top = br.top + (br.bottom - br.top - btn_h) / 2;
        let rb =
            BoxRect { left: br.right - s(10) - btn_w, top: btn_top, right: br.right - s(10), bottom: btn_top + btn_h };
        y = br.bottom + s(12);
        (Some(div_y), Some(br), Some(rb))
    } else {
        (None, None, None)
    };

    // 4. Segmented 0px Codec Selector ("Codec")
    let codec_div_y = y;
    y += s(10);
    let codec_label_rect = BoxRect { left: pad, top: y, right: width - pad, bottom: y + s(18) };
    y = codec_label_rect.bottom + s(6);

    let seg_h = s(32);
    let seg_w = inner_w / 3;
    let codec_frame = BoxRect { left: pad, top: y, right: width - pad, bottom: y + seg_h };
    let mut codec_btns = [BoxRect { left: 0, top: 0, right: 0, bottom: 0 }; 3];
    for (i, slot) in codec_btns.iter_mut().enumerate() {
        let left = pad + (i as i32) * seg_w;
        let right = if i == 2 { width - pad } else { left + seg_w };
        *slot = BoxRect { left, top: y, right, bottom: y + seg_h };
    }
    y = codec_frame.bottom + s(14);

    // 5. Audio Endpoint & Devices section (active row has 2 lines incl. dynamic output endpoint)
    let dev_div_y = y;
    y += s(10);
    let dev_label_rect = BoxRect { left: pad, top: y, right: width - pad, bottom: y + s(18) };
    y = dev_label_rect.bottom + s(6);

    let mut dev_btns = Vec::new();
    let count = model.devices.len().min(6);
    for dev in model.devices.iter().take(count) {
        let row_h = if dev.active && dev.output_label.is_some() { s(48) } else { s(36) };
        dev_btns.push(BoxRect { left: 1, top: y, right: width - 1, bottom: y + row_h });
        y += row_h;
    }
    if count > 0 {
        y += s(8);
    } else {
        y += s(18);
    }

    // 6. Clean flat 3-button bottom action bar (#242424): Auto-Switch | Verify Adapter | Restore Native BT
    let footer_div_y = y;
    let footer_h = s(42);
    let footer_rect = BoxRect { left: 1, top: footer_div_y + 1, right: width - 1, bottom: footer_div_y + footer_h };
    let w_auto = (width * 34) / 100;
    let w_verify = (width * 29) / 100;
    let x1 = w_auto;
    let x2 = w_auto + w_verify;
    let auto_btn = BoxRect { left: 1, top: footer_div_y + 1, right: x1, bottom: footer_div_y + footer_h };
    let verify_btn = BoxRect { left: x1 + 1, top: footer_div_y + 1, right: x2, bottom: footer_div_y + footer_h };
    let restore_btn =
        BoxRect { left: x2 + 1, top: footer_div_y + 1, right: width - 1, bottom: footer_div_y + footer_h };
    let height = footer_div_y + footer_h + 1;

    Layout {
        width,
        height,
        header_rect,
        hid_badge_rect,
        rf_telemetry_rect,
        banner_div_y,
        banner_rect,
        resume_btn,
        codec_div_y,
        codec_label_rect,
        codec_frame,
        codec_btns,
        dev_div_y,
        dev_label_rect,
        dev_btns,
        footer_div_y,
        footer_rect,
        auto_btn,
        verify_btn,
        restore_btn,
    }
}

fn hit_test(layout: &Layout, x: i32, y: i32) -> Option<HitTarget> {
    if let Some(rb) = layout.resume_btn
        && rb.contains(x, y)
    {
        return Some(HitTarget::ResumePlay);
    }
    for (i, r) in layout.codec_btns.iter().enumerate() {
        if r.contains(x, y) {
            return Some(HitTarget::Codec(i));
        }
    }
    for (i, r) in layout.dev_btns.iter().enumerate() {
        if r.contains(x, y) {
            return Some(HitTarget::Device(i));
        }
    }
    if layout.auto_btn.contains(x, y) {
        return Some(HitTarget::AutoSwitch);
    }
    if layout.verify_btn.contains(x, y) {
        return Some(HitTarget::VerifyAdapter);
    }
    if layout.restore_btn.contains(x, y) {
        return Some(HitTarget::RestoreNative);
    }
    None
}

/// Computes bottom-right popup coordinates clamped strictly inside `work`.
fn place_in_work_area(work: RECT, w: i32, h: i32, margin: i32) -> (i32, i32) {
    let x = (work.right - w - margin).max(work.left + margin);
    let y = (work.bottom - h - margin).max(work.top + margin);
    (x, y)
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(u32::from(r) | (u32::from(g) << 8) | (u32::from(b) << 16))
}

struct Palette {
    bg: COLORREF,
    footer_bg: COLORREF,
    badge_bg: COLORREF,
    segment_bg: COLORREF,
    hover_bg: COLORREF,
    row_active_bg: COLORREF,
    border: COLORREF,
    badge_border: COLORREF,
    banner_bg: COLORREF,
    banner_border: COLORREF,
    banner_btn_bg: COLORREF,
    banner_btn_border: COLORREF,
    banner_icon: COLORREF,
    text: COLORREF,
    muted_text: COLORREF,
    disabled_text: COLORREF,
    accent: COLORREF,
    accent_hover: COLORREF,
    accent_text: COLORREF,
    accent_soft_text: COLORREF,
    active_green: COLORREF,
    danger_hover_bg: COLORREF,
    danger_text: COLORREF,
}

fn palette(light: bool) -> Palette {
    if light {
        Palette {
            bg: rgb(242, 242, 242),            // #F2F2F2 Windows 10 Light flyout
            footer_bg: rgb(232, 232, 232),     // #E8E8E8
            badge_bg: rgb(230, 230, 230),      // #E6E6E6
            segment_bg: rgb(230, 230, 230),    // #E6E6E6
            hover_bg: rgb(218, 218, 218),      // #DADADA
            row_active_bg: rgb(228, 237, 246), // subtle Windows blue tint
            border: rgb(204, 204, 204),        // #CCCCCC 1px borders/dividers
            badge_border: rgb(196, 196, 196),
            banner_bg: rgb(227, 238, 249),     // #E3EEF9 light slate info strip
            banner_border: rgb(181, 208, 234), // #B5D0EA
            banner_btn_bg: rgb(214, 230, 245),
            banner_btn_border: rgb(140, 180, 216),
            banner_icon: rgb(0, 120, 215), // #0078D7
            text: rgb(0, 0, 0),            // #000000
            muted_text: rgb(96, 96, 96),   // #606060
            disabled_text: rgb(148, 148, 148),
            accent: rgb(0, 120, 215), // #0078D7 Windows 10 accent blue
            accent_hover: rgb(0, 102, 184),
            accent_text: rgb(255, 255, 255),
            accent_soft_text: rgb(0, 102, 184),
            active_green: rgb(16, 124, 16), // #107C10
            danger_hover_bg: rgb(242, 215, 215),
            danger_text: rgb(196, 43, 28),
        }
    } else {
        Palette {
            bg: rgb(31, 31, 31),                 // #1F1F1F Windows 10 Dark flyout
            footer_bg: rgb(36, 36, 36),          // #242424 bottom action bar
            badge_bg: rgb(41, 41, 41),           // #292929 compact HID badge
            segment_bg: rgb(43, 43, 43),         // #2B2B2B inactive segment
            hover_bg: rgb(51, 51, 51),           // #333333 Windows 10 hover highlight
            row_active_bg: rgb(42, 42, 42),      // #2A2A2A subtle active device tint
            border: rgb(51, 51, 51),             // #333333 1px border & dividers
            badge_border: rgb(62, 62, 62),       // #3E3E3E subtle badge frame
            banner_bg: rgb(30, 42, 56),          // #1E2A38 dark-slate Windows 10 info strip
            banner_border: rgb(51, 72, 96),      // #334860 slate border
            banner_btn_bg: rgb(43, 58, 75),      // #2B3A4B Resume Play button
            banner_btn_border: rgb(75, 99, 125), // #4B637D
            banner_icon: rgb(76, 194, 255),      // #4CC2FF crisp pause bars
            text: rgb(255, 255, 255),            // #FFFFFF
            muted_text: rgb(166, 166, 166),      // #A6A6A6
            disabled_text: rgb(112, 112, 112),   // #707070
            accent: rgb(0, 120, 215),            // #0078D7 Windows 10 accent blue
            accent_hover: rgb(26, 134, 219),
            accent_text: rgb(255, 255, 255),
            accent_soft_text: rgb(76, 194, 255),
            active_green: rgb(34, 197, 94), // #22C55E matching LDAC 990 green LED
            danger_hover_bg: rgb(74, 35, 38),
            danger_text: rgb(255, 138, 138),
        }
    }
}

struct WindowState {
    shared_model: Arc<Mutex<FlyoutModel>>,
    model: FlyoutModel,
    on_action: Arc<dyn Fn(FlyoutAction) + Send + Sync>,
    visible: bool,
    hover: Option<HitTarget>,
    last_hide: Instant,
}

impl WindowState {
    fn refresh_model(&mut self) {
        if let Ok(m) = self.shared_model.lock() {
            self.model = m.clone();
        }
    }

    fn emit(&self, action: FlyoutAction) {
        (self.on_action)(action);
    }
}

fn make_font_face(height: i32, weight: i32, face: PCWSTR) -> HFONT {
    // SAFETY: NUL-terminated font family literal; GDI returns a valid handle or falls back.
    unsafe {
        CreateFontW(
            -height,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_TT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            (VARIABLE_PITCH.0 | FF_SWISS.0) as u32,
            face,
        )
    }
}

fn make_font(height: i32, weight: i32) -> HFONT {
    make_font_face(height, weight, w!("Segoe UI"))
}

fn draw_text(dc: HDC, text: &str, rect: BoxRect, color: COLORREF, flags: u32) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    let mut r = rect.to_win32();
    // SAFETY: Valid GDI DC with selected font; `wide` and `r` remain live for the call.
    unsafe {
        SetTextColor(dc, color);
        DrawTextW(dc, &mut wide, &mut r, windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(flags));
    }
}

fn fill_rect(dc: HDC, r: BoxRect, color: COLORREF) {
    // SAFETY: Standard GDI solid brush creation, FillRect, and cleanup.
    unsafe {
        let brush: HBRUSH = CreateSolidBrush(color);
        let wr = r.to_win32();
        FillRect(dc, &wr, brush);
        let _ = DeleteObject(HGDIOBJ::from(brush));
    }
}

fn draw_line(dc: HDC, x1: i32, y1: i32, x2: i32, y2: i32, color: COLORREF) {
    // SAFETY: Standard GDI 1px line draw and deterministic pen cleanup.
    unsafe {
        let pen: HPEN = CreatePen(PS_SOLID, 1, color);
        let old_p = SelectObject(dc, HGDIOBJ::from(pen));
        let _ = MoveToEx(dc, x1, y1, None);
        let _ = LineTo(dc, x2, y2);
        SelectObject(dc, old_p);
        let _ = DeleteObject(HGDIOBJ::from(pen));
    }
}

fn draw_rect_border(dc: HDC, r: BoxRect, color: COLORREF) {
    draw_line(dc, r.left, r.top, r.right, r.top, color);
    draw_line(dc, r.left, r.bottom - 1, r.right, r.bottom - 1, color);
    draw_line(dc, r.left, r.top, r.left, r.bottom, color);
    draw_line(dc, r.right - 1, r.top, r.right - 1, r.bottom, color);
}

/// Draws a 4x4 supersampled anti-aliased circular status LED dot composited over
/// `bg` into a small top-down DIB and blits it onto `dc` at `(x, y)`.
fn draw_status_led(dc: HDC, x: i32, y: i32, diameter: i32, led_rgb: [u8; 3], bg: COLORREF) {
    let side = diameter.max(6);
    let bg_r = (bg.0 & 0xFF) as f32;
    let bg_g = ((bg.0 >> 8) & 0xFF) as f32;
    let bg_b = ((bg.0 >> 16) & 0xFF) as f32;

    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: side,
            biHeight: -side,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
    // SAFETY: Temporary 32-bit DIB blitted onto `dc` and freed before returning.
    unsafe {
        let tmp_dc = CreateCompatibleDC(Some(dc));
        if tmp_dc.is_invalid() {
            return;
        }
        let Ok(dib) = CreateDIBSection(Some(tmp_dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(tmp_dc);
            return;
        };
        if !bits.is_null() {
            let old = SelectObject(tmp_dc, HGDIOBJ::from(dib));
            let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (side * side) as usize);
            let center = side as f32 * 0.5;
            let radius = center - 0.5;
            const SUB: usize = 4;
            let inv_sub = 1.0 / (SUB as f32);
            let inv_samples = 1.0 / ((SUB * SUB) as f32);
            for py in 0..side as usize {
                for px in 0..side as usize {
                    let mut hits = 0.0f32;
                    for sy in 0..SUB {
                        let ny = py as f32 + (sy as f32 + 0.5) * inv_sub;
                        for sx in 0..SUB {
                            let nx = px as f32 + (sx as f32 + 0.5) * inv_sub;
                            if (nx - center).hypot(ny - center) <= radius {
                                hits += 1.0;
                            }
                        }
                    }
                    let a = hits * inv_samples;
                    let r = (f32::from(led_rgb[0]) * a + bg_r * (1.0 - a)).round().clamp(0.0, 255.0) as u32;
                    let g = (f32::from(led_rgb[1]) * a + bg_g * (1.0 - a)).round().clamp(0.0, 255.0) as u32;
                    let b = (f32::from(led_rgb[2]) * a + bg_b * (1.0 - a)).round().clamp(0.0, 255.0) as u32;
                    pixels[py * side as usize + px] = (r << 16) | (g << 8) | b;
                }
            }
            let _ = BitBlt(dc, x, y, side, side, Some(tmp_dc), 0, 0, SRCCOPY);
            SelectObject(tmp_dc, old);
        }
        let _ = DeleteObject(HGDIOBJ::from(dib));
        let _ = DeleteDC(tmp_dc);
    }
}

fn paint_flyout(hwnd: HWND, st: &WindowState) {
    let dpi = window_dpi(hwnd);
    let layout = compute_layout(&st.model, dpi);
    let light = taskbar_is_light();
    let pal = palette(light);
    let s = |px: i32| scale(px, dpi);

    let mut ps = PAINTSTRUCT::default();
    // SAFETY: Matching BeginPaint / EndPaint with double-buffered compatible DC.
    unsafe {
        let hdc = BeginPaint(hwnd, &mut ps);
        if hdc.is_invalid() {
            return;
        }
        let mem_dc = CreateCompatibleDC(Some(hdc));
        let bmp = CreateCompatibleBitmap(hdc, layout.width, layout.height);
        let old_bmp = SelectObject(mem_dc, HGDIOBJ::from(bmp));
        SetBkMode(mem_dc, TRANSPARENT);

        // Matte Windows 10 surface + crisp 0px 1px outer border
        let full = BoxRect { left: 0, top: 0, right: layout.width, bottom: layout.height };
        fill_rect(mem_dc, full, pal.bg);

        let f_title = make_font(s(15), FW_SEMIBOLD.0 as i32);
        let f_sub = make_font(s(12), FW_NORMAL.0 as i32);
        let f_small = make_font(s(11), FW_NORMAL.0 as i32);
        let f_btn = make_font(s(12), FW_NORMAL.0 as i32);
        let f_btn_semi = make_font(s(12), FW_SEMIBOLD.0 as i32);
        let f_dev = make_font(s(13), FW_NORMAL.0 as i32);
        let f_dev_semi = make_font(s(13), FW_SEMIBOLD.0 as i32);
        let old_font = SelectObject(mem_dc, HGDIOBJ::from(f_title));

        // 1. Header: anti-aliased status LED dot + 15px SemiBold title + 12px codec/status subtitle
        let led_d = s(10).max(8);
        let title_h = s(21);
        let led_y = layout.header_rect.top + (title_h - led_d) / 2;
        draw_status_led(mem_dc, layout.header_rect.left, led_y, led_d, st.model.status_accent, pal.bg);

        let title_r = BoxRect {
            left: layout.header_rect.left + led_d + s(8),
            top: layout.header_rect.top,
            right: layout.header_rect.right,
            bottom: layout.header_rect.top + title_h,
        };
        draw_text(
            mem_dc,
            &st.model.title,
            title_r,
            pal.text,
            (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
        );

        SelectObject(mem_dc, HGDIOBJ::from(f_sub));
        let sub_r = BoxRect {
            left: layout.header_rect.left,
            top: layout.header_rect.top + s(22),
            right: layout.header_rect.right,
            bottom: layout.header_rect.bottom,
        };
        draw_text(
            mem_dc,
            &st.model.subtitle,
            sub_r,
            pal.muted_text,
            (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
        );

        // 2. Compact 0px HID Status Badge
        fill_rect(mem_dc, layout.hid_badge_rect, pal.badge_bg);
        draw_rect_border(mem_dc, layout.hid_badge_rect, pal.badge_border);
        let hid_d = s(7).max(6);
        let hid_led_x = layout.hid_badge_rect.left + s(9);
        let hid_led_y = (layout.hid_badge_rect.top + layout.hid_badge_rect.bottom - hid_d) / 2;
        let hid_rgb = if st.model.hid_connected { LED_LDAC_990 } else { LED_STANDBY };
        draw_status_led(mem_dc, hid_led_x, hid_led_y, hid_d, hid_rgb, pal.badge_bg);

        SelectObject(mem_dc, HGDIOBJ::from(f_small));
        let hid_text_r = BoxRect {
            left: hid_led_x + hid_d + s(7),
            top: layout.hid_badge_rect.top,
            right: layout.hid_badge_rect.right - s(8),
            bottom: layout.hid_badge_rect.bottom,
        };
        draw_text(
            mem_dc,
            &st.model.hid_line,
            hid_text_r,
            if st.model.hid_connected { pal.text } else { pal.muted_text },
            (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
        );

        // 2b. Optional Closed-Loop RF Link Telemetry Strip
        if let (Some(rf_r), Some(rf_line)) = (layout.rf_telemetry_rect, st.model.rf_telemetry_line.as_deref()) {
            SelectObject(mem_dc, HGDIOBJ::from(f_small));
            draw_text(
                mem_dc,
                rf_line,
                rf_r,
                pal.muted_text,
                (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
            );
        }

        // 3. Optional Contextual Auto-Pause Banner (dark-slate info strip + Resume Play button)
        if let (Some(div_y), Some(br), Some(rb)) = (layout.banner_div_y, layout.banner_rect, layout.resume_btn) {
            draw_line(mem_dc, 1, div_y, layout.width - 1, div_y, pal.border);
            fill_rect(mem_dc, br, pal.banner_bg);
            draw_rect_border(mem_dc, br, pal.banner_border);

            // Crisp pause glyph (||) aligned on left of banner
            let bar_w = s(3).max(2);
            let bar_h = s(12).max(10);
            let bar_gap = s(3).max(2);
            let bar_x = br.left + s(11);
            let bar_y = br.top + s(10);
            fill_rect(
                mem_dc,
                BoxRect { left: bar_x, top: bar_y, right: bar_x + bar_w, bottom: bar_y + bar_h },
                pal.banner_icon,
            );
            fill_rect(
                mem_dc,
                BoxRect {
                    left: bar_x + bar_w + bar_gap,
                    top: bar_y,
                    right: bar_x + bar_w * 2 + bar_gap,
                    bottom: bar_y + bar_h,
                },
                pal.banner_icon,
            );

            let text_left = bar_x + bar_w * 2 + bar_gap + s(9);
            let text_right = rb.left - s(8);
            SelectObject(mem_dc, HGDIOBJ::from(f_btn_semi));
            draw_text(
                mem_dc,
                "Playback paused for device switch",
                BoxRect { left: text_left, top: br.top + s(7), right: text_right, bottom: br.top + s(25) },
                pal.text,
                (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
            );
            SelectObject(mem_dc, HGDIOBJ::from(f_small));
            draw_text(
                mem_dc,
                "Press Play when ready",
                BoxRect { left: text_left, top: br.top + s(26), right: text_right, bottom: br.bottom - s(7) },
                pal.muted_text,
                (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
            );

            // Resume Play button (0px square corners)
            let resume_hover = st.hover == Some(HitTarget::ResumePlay);
            fill_rect(mem_dc, rb, if resume_hover { pal.accent } else { pal.banner_btn_bg });
            draw_rect_border(mem_dc, rb, if resume_hover { pal.accent } else { pal.banner_btn_border });
            SelectObject(mem_dc, HGDIOBJ::from(f_small));
            draw_text(
                mem_dc,
                "Resume Play",
                rb,
                if resume_hover { pal.accent_text } else { pal.text },
                (DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
            );
        }

        // 4. Segmented 0px Codec Selector ("Codec")
        draw_line(mem_dc, 1, layout.codec_div_y, layout.width - 1, layout.codec_div_y, pal.border);
        SelectObject(mem_dc, HGDIOBJ::from(f_sub));
        draw_text(
            mem_dc,
            "Codec",
            layout.codec_label_rect,
            pal.muted_text,
            (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
        );

        for (i, codec) in FlyoutCodec::ALL.iter().enumerate() {
            let active = st.model.selected_codec == *codec;
            let hovered = st.hover == Some(HitTarget::Codec(i));
            let (bg, fg) = if active {
                (if hovered { pal.accent_hover } else { pal.accent }, pal.accent_text)
            } else if hovered {
                (pal.hover_bg, pal.text)
            } else {
                (pal.segment_bg, pal.text)
            };
            fill_rect(mem_dc, layout.codec_btns[i], bg);
            SelectObject(mem_dc, HGDIOBJ::from(if active { f_btn_semi } else { f_btn }));
            draw_text(
                mem_dc,
                codec.label(),
                layout.codec_btns[i],
                fg,
                (DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
            );
            if i > 0 {
                let x = layout.codec_btns[i].left;
                draw_line(mem_dc, x, layout.codec_frame.top, x, layout.codec_frame.bottom, pal.border);
            }
        }
        draw_rect_border(mem_dc, layout.codec_frame, pal.border);

        // 5. Audio Endpoint & Devices rows
        draw_line(mem_dc, 1, layout.dev_div_y, layout.width - 1, layout.dev_div_y, pal.border);
        SelectObject(mem_dc, HGDIOBJ::from(f_sub));
        draw_text(
            mem_dc,
            "Audio Endpoint & Devices",
            layout.dev_label_rect,
            pal.muted_text,
            (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
        );

        for (i, r) in layout.dev_btns.iter().enumerate() {
            if let Some(dev) = st.model.devices.get(i) {
                let hovered = st.hover == Some(HitTarget::Device(i));
                let show_danger = dev.disconnecting || (dev.active && hovered);
                if show_danger {
                    fill_rect(mem_dc, *r, pal.danger_hover_bg);
                } else if hovered {
                    fill_rect(mem_dc, *r, pal.hover_bg);
                } else if dev.active || dev.connecting {
                    fill_rect(mem_dc, *r, pal.row_active_bg);
                }
                // Crisp 3px left accent bar: red when disconnecting/hovering-to-disconnect, #0078D7 when active/connecting
                if dev.active || dev.connecting || dev.disconnecting {
                    let bar_col = if show_danger { pal.danger_text } else { pal.accent };
                    fill_rect(
                        mem_dc,
                        BoxRect {
                            left: r.left,
                            top: r.top + s(4),
                            right: r.left + s(3).max(3),
                            bottom: r.bottom - s(4),
                        },
                        bar_col,
                    );
                }

                let right_tag_w = s(106);
                let (tag, tag_col, tag_semi) = if dev.disconnecting {
                    ("Disconnecting...", pal.danger_text, true)
                } else if dev.active && hovered {
                    ("Disconnect", pal.danger_text, true)
                } else if dev.active {
                    ("Active", pal.active_green, true)
                } else if dev.connecting {
                    ("Connecting...", pal.accent_soft_text, false)
                } else {
                    ("Connect", pal.muted_text, false)
                };

                if dev.active
                    && let Some(out_lbl) = &dev.output_label
                {
                    SelectObject(mem_dc, HGDIOBJ::from(f_dev_semi));
                    draw_text(
                        mem_dc,
                        &dev.label,
                        BoxRect { left: s(16), top: r.top + s(6), right: r.right - right_tag_w, bottom: r.top + s(24) },
                        pal.text,
                        (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                    );
                    SelectObject(mem_dc, HGDIOBJ::from(f_small));
                    draw_text(
                        mem_dc,
                        out_lbl,
                        BoxRect { left: s(16), top: r.top + s(25), right: r.right - s(16), bottom: r.bottom - s(5) },
                        pal.muted_text,
                        (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                    );
                    SelectObject(mem_dc, HGDIOBJ::from(if tag_semi { f_btn_semi } else { f_sub }));
                    draw_text(
                        mem_dc,
                        tag,
                        BoxRect {
                            left: r.right - right_tag_w,
                            top: r.top + s(6),
                            right: r.right - s(16),
                            bottom: r.top + s(24),
                        },
                        tag_col,
                        (DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
                    );
                } else {
                    SelectObject(
                        mem_dc,
                        HGDIOBJ::from(if dev.active || dev.connecting || dev.disconnecting {
                            f_dev_semi
                        } else {
                            f_dev
                        }),
                    );
                    draw_text(
                        mem_dc,
                        &dev.label,
                        BoxRect { left: s(16), top: r.top, right: r.right - right_tag_w, bottom: r.bottom },
                        pal.text,
                        (DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS).0,
                    );
                    SelectObject(mem_dc, HGDIOBJ::from(if tag_semi { f_btn_semi } else { f_sub }));
                    draw_text(
                        mem_dc,
                        tag,
                        BoxRect { left: r.right - right_tag_w, top: r.top, right: r.right - s(16), bottom: r.bottom },
                        tag_col,
                        (DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
                    );
                }
            }
        }

        // 6. Clean Flat 3-Button Bottom Action Bar (#242424): Auto-Switch | Verify Adapter | Restore Native BT
        fill_rect(mem_dc, layout.footer_rect, pal.footer_bg);
        draw_line(mem_dc, 1, layout.footer_div_y, layout.width - 1, layout.footer_div_y, pal.border);

        // Button 1: Auto-Switch: On / Off (with 3px #0078D7 left accent bar when On)
        if st.hover == Some(HitTarget::AutoSwitch) {
            fill_rect(mem_dc, layout.auto_btn, pal.hover_bg);
        }
        if st.model.auto_switch {
            fill_rect(
                mem_dc,
                BoxRect {
                    left: layout.auto_btn.left,
                    top: layout.auto_btn.top + s(7),
                    right: layout.auto_btn.left + s(3).max(3),
                    bottom: layout.auto_btn.bottom - s(7),
                },
                pal.accent,
            );
        }
        SelectObject(mem_dc, HGDIOBJ::from(f_small));
        draw_text(
            mem_dc,
            if st.model.auto_switch { "Auto-Switch: On" } else { "Auto-Switch: Off" },
            layout.auto_btn,
            if st.model.auto_switch { pal.text } else { pal.muted_text },
            (DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
        );

        draw_line(
            mem_dc,
            layout.auto_btn.right,
            layout.footer_div_y + 1,
            layout.auto_btn.right,
            layout.height - 1,
            pal.border,
        );

        // Button 2: Verify Adapter
        if st.hover == Some(HitTarget::VerifyAdapter) {
            fill_rect(mem_dc, layout.verify_btn, pal.hover_bg);
        }
        draw_text(
            mem_dc,
            "Verify Adapter",
            layout.verify_btn,
            pal.text,
            (DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
        );

        draw_line(
            mem_dc,
            layout.verify_btn.right,
            layout.footer_div_y + 1,
            layout.verify_btn.right,
            layout.height - 1,
            pal.border,
        );

        // Button 3: Restore Native BT
        if st.hover == Some(HitTarget::RestoreNative) && st.model.can_restore_native {
            fill_rect(mem_dc, layout.restore_btn, pal.danger_hover_bg);
        } else if st.hover == Some(HitTarget::RestoreNative) {
            fill_rect(mem_dc, layout.restore_btn, pal.hover_bg);
        }
        draw_text(
            mem_dc,
            "Restore Native BT",
            layout.restore_btn,
            if st.model.can_restore_native { pal.danger_text } else { pal.disabled_text },
            (DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX).0,
        );

        // Crisp 0px 1px outer frame drawn last so borders stay razor-sharp
        draw_rect_border(mem_dc, full, pal.border);

        let _ = BitBlt(hdc, 0, 0, layout.width, layout.height, Some(mem_dc), 0, 0, SRCCOPY);

        SelectObject(mem_dc, old_font);
        let _ = DeleteObject(HGDIOBJ::from(f_title));
        let _ = DeleteObject(HGDIOBJ::from(f_sub));
        let _ = DeleteObject(HGDIOBJ::from(f_small));
        let _ = DeleteObject(HGDIOBJ::from(f_btn));
        let _ = DeleteObject(HGDIOBJ::from(f_btn_semi));
        let _ = DeleteObject(HGDIOBJ::from(f_dev));
        let _ = DeleteObject(HGDIOBJ::from(f_dev_semi));
        SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(HGDIOBJ::from(bmp));
        let _ = DeleteDC(mem_dc);
        let _ = EndPaint(hwnd, &ps);
    }
}

fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: `GetDpiForWindow` returns 0 if invalid, handled via fallback to 96 DPI.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi >= 96 { dpi } else { 96 }
}

/// Resolves the work area and effective DPI of the Windows Primary Monitor
/// hosting the system tray (`Shell_TrayWnd`), completely independent of the
/// current mouse cursor position or foreground windows on secondary monitors.
///
/// On multi-monitor setups (e.g. primary monitor on the left with the system
/// tray adjacent to the right monitor seam), anchoring to `Shell_TrayWnd` +
/// `MONITOR_DEFAULTTOPRIMARY` prevents cursor drift or dynamic height updates
/// (`WM_FLYOUT_UPDATE`) from ever opening or moving the flyout onto another
/// monitor.
fn primary_tray_monitor_work_and_dpi(hwnd: HWND) -> (RECT, u32) {
    // SAFETY: Pure Win32 queries for the primary taskbar window / primary monitor.
    unsafe {
        let tray_hwnd = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()).ok().filter(|h| !h.is_invalid());
        let mon = match tray_hwnd {
            Some(tray) => MonitorFromWindow(tray, MONITOR_DEFAULTTOPRIMARY),
            None => MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY),
        };
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let work = if GetMonitorInfoW(mon, &mut info).as_bool() {
            info.rcWork
        } else {
            RECT { left: 0, top: 0, right: 1920, bottom: 1040 }
        };
        let mut dpi_x = 0u32;
        let mut dpi_y = 0u32;
        let dpi = if GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() && dpi_x >= 96 {
            dpi_x
        } else {
            window_dpi(hwnd)
        };
        (work, dpi)
    }
}

fn position_flyout(hwnd: HWND, st: &mut WindowState, activate: bool) {
    st.refresh_model();
    let (work, dpi) = primary_tray_monitor_work_and_dpi(hwnd);
    let layout = compute_layout(&st.model, dpi);
    // Flush bottom-right primary taskbar anchor with crisp Windows 10 0px square corners
    let (x, y) = place_in_work_area(work, layout.width, layout.height, 0);
    let _ = crate::window::set_dark_title_bar(hwnd.0 as isize, !taskbar_is_light());
    // SAFETY: Positions and (when activating) shows this thread's own popup window.
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, layout.width, layout.height, SWP_NOACTIVATE);
        if activate {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
    st.visible = true;
}

fn position_and_show(hwnd: HWND, st: &mut WindowState) {
    position_flyout(hwnd, st, true);
}

fn hide_window(hwnd: HWND, st: &mut WindowState) {
    st.visible = false;
    st.hover = None;
    st.last_hide = Instant::now();
    // SAFETY: Hides this thread's own popup window.
    unsafe {
        let _ = ShowWindow(hwnd, SW_HIDE);
    }
}

fn loword_i32(v: isize) -> i32 {
    (v as u16) as i16 as i32
}

fn hiword_i32(v: isize) -> i32 {
    ((v >> 16) as u16) as i16 as i32
}

unsafe extern "system" fn flyout_wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: `GWLP_USERDATA` stores a non-null `*mut WindowState` while the window lives.
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowState;
    if ptr.is_null() {
        // SAFETY: Standard Win32 default window procedure fallback when no state is attached.
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // SAFETY: Valid single-threaded ownership on the flyout GUI thread.
    let st = unsafe { &mut *ptr };

    match msg {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            paint_flyout(hwnd, st);
            LRESULT(0)
        }
        WM_FLYOUT_UPDATE => {
            let dpi = primary_tray_monitor_work_and_dpi(hwnd).1;
            let old_h = compute_layout(&st.model, dpi).height;
            st.refresh_model();
            if st.visible {
                let new_h = compute_layout(&st.model, dpi).height;
                if new_h != old_h {
                    // Resize in place anchored to the primary monitor without stealing focus
                    position_flyout(hwnd, st, false);
                } else {
                    // SAFETY: Triggers repaint of this window.
                    let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
                }
            }
            LRESULT(0)
        }
        WM_FLYOUT_TOGGLE => {
            // Avoid instant re-open when clicking the tray icon itself dismissed
            // the flyout via WM_ACTIVATE(WA_INACTIVE) moments earlier.
            if st.visible {
                hide_window(hwnd, st);
            } else if st.last_hide.elapsed() > Duration::from_millis(180) {
                position_and_show(hwnd, st);
            }
            LRESULT(0)
        }
        WM_FLYOUT_HIDE => {
            hide_window(hwnd, st);
            LRESULT(0)
        }
        WM_FLYOUT_QUIT => {
            // SAFETY: Destroys this window and exits its thread's message loop.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_ACTIVATE => {
            let low = (wparam.0 & 0xFFFF) as u32;
            if low == WA_INACTIVE && st.visible {
                hide_window(hwnd, st);
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 && st.visible {
                hide_window(hwnd, st);
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            let clickable = match st.hover {
                Some(HitTarget::RestoreNative) => st.model.can_restore_native,
                Some(HitTarget::Device(i)) => st.model.devices.get(i).is_some_and(|d| !d.disconnecting),
                Some(_) => true,
                None => false,
            };
            let id = if clickable { IDC_HAND } else { IDC_ARROW };
            // SAFETY: Loads a standard system cursor and applies it.
            unsafe {
                if let Ok(cur) = LoadCursorW(None, id) {
                    SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let x = loword_i32(lparam.0);
            let y = hiword_i32(lparam.0);
            let layout = compute_layout(&st.model, window_dpi(hwnd));
            let next = hit_test(&layout, x, y);
            if next != st.hover {
                st.hover = next;
                // SAFETY: Repaints hover highlight.
                let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let x = loword_i32(lparam.0);
            let y = hiword_i32(lparam.0);
            let layout = compute_layout(&st.model, window_dpi(hwnd));
            match hit_test(&layout, x, y) {
                Some(HitTarget::ResumePlay) => st.emit(FlyoutAction::ResumePlayback),
                Some(HitTarget::Codec(i)) => {
                    if let Some(&codec) = FlyoutCodec::ALL.get(i) {
                        st.emit(FlyoutAction::SelectCodec(codec));
                    }
                }
                Some(HitTarget::Device(i)) => {
                    if let Some(dev) = st.model.devices.get_mut(i) {
                        if dev.disconnecting {
                            // Already disconnecting; ignore duplicate click
                        } else if dev.active || dev.connecting {
                            let name = dev.profile_name.clone();
                            dev.disconnecting = true;
                            // SAFETY: Immediate red `Disconnecting...` repaint before async restore completes.
                            let _ = unsafe { InvalidateRect(Some(hwnd), None, false) };
                            st.emit(FlyoutAction::DisconnectDevice(name));
                        } else {
                            let name = dev.profile_name.clone();
                            st.emit(FlyoutAction::SelectDevice(name));
                        }
                    }
                }
                Some(HitTarget::AutoSwitch) => st.emit(FlyoutAction::ToggleAutoSwitch),
                Some(HitTarget::VerifyAdapter) => {
                    st.emit(FlyoutAction::VerifyAdapter);
                    hide_window(hwnd, st);
                }
                Some(HitTarget::RestoreNative) if st.model.can_restore_native => {
                    st.emit(FlyoutAction::RestoreNativeBt);
                    hide_window(hwnd, st);
                }
                Some(HitTarget::RestoreNative) | None => {}
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: Ends the flyout thread's GetMessageW loop cleanly.
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // SAFETY: Standard Win32 default message processing.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

/// Handle to the native Win32 system tray flyout popup.
pub struct TrayFlyout {
    hwnd_raw: isize,
    model: Arc<Mutex<FlyoutModel>>,
    alive: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl TrayFlyout {
    /// Spawns the hidden native Win32 flyout popup thread ready to toggle on click.
    pub fn new(initial: FlyoutModel, on_action: impl Fn(FlyoutAction) + Send + Sync + 'static) -> Result<Self, String> {
        let model = Arc::new(Mutex::new(initial.clone()));
        let alive = Arc::new(AtomicBool::new(true));
        let on_action: Arc<dyn Fn(FlyoutAction) + Send + Sync> = Arc::new(on_action);
        let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();

        let model_thread = model.clone();
        let alive_thread = alive.clone();
        let join = std::thread::Builder::new()
            .name("tray-flyout".into())
            .spawn(move || {
                run_flyout_thread(initial, model_thread, on_action, alive_thread, ready_tx);
            })
            .map_err(|e| format!("spawn tray-flyout thread: {e}"))?;

        match ready_rx.recv() {
            Ok(Ok(hwnd_raw)) => Ok(Self { hwnd_raw, model, alive, join: Some(join) }),
            Ok(Err(e)) => {
                let _ = join.join();
                Err(e)
            }
            Err(_) => {
                let _ = join.join();
                Err("tray-flyout thread ended before window creation".into())
            }
        }
    }

    /// Updates the flyout's live state (re-renders immediately if visible).
    pub fn update(&self, next: FlyoutModel) {
        if let Ok(mut guard) = self.model.lock() {
            *guard = next;
        }
        self.post(WM_FLYOUT_UPDATE);
    }

    /// Shows or hides the flyout popup anchored above the taskbar notification area.
    pub fn toggle(&self) {
        self.post(WM_FLYOUT_TOGGLE);
    }

    /// Hides the flyout popup if currently visible.
    pub fn hide(&self) {
        self.post(WM_FLYOUT_HIDE);
    }

    fn post(&self, msg: u32) {
        if !self.alive.load(Ordering::Acquire) {
            return;
        }
        let hwnd = HWND(self.hwnd_raw as *mut _);
        // SAFETY: Asynchronous Win32 message post to our live flyout HWND.
        let _ = unsafe { PostMessageW(Some(hwnd), msg, WPARAM(0), LPARAM(0)) };
    }
}

impl Drop for TrayFlyout {
    fn drop(&mut self) {
        self.post(WM_FLYOUT_QUIT);
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

fn run_flyout_thread(
    initial: FlyoutModel,
    shared_model: Arc<Mutex<FlyoutModel>>,
    on_action: Arc<dyn Fn(FlyoutAction) + Send + Sync>,
    alive: Arc<AtomicBool>,
    ready_tx: mpsc::Sender<Result<isize, String>>,
) {
    // SAFETY: Standard Win32 window class registration, HWND creation, and message loop
    // owning a heap-allocated `WindowState` freed strictly after `GetMessageW` exits.
    unsafe {
        let hinst = match GetModuleHandleW(None) {
            Ok(m) => HINSTANCE(m.0),
            Err(e) => {
                alive.store(false, Ordering::Release);
                let _ = ready_tx.send(Err(format!("GetModuleHandleW: {e}")));
                return;
            }
        };
        let class_name = w!("WindowsLdacTrayFlyout");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(flyout_wndproc),
            hInstance: hinst,
            lpszClassName: class_name,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let hwnd = match CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class_name,
            w!("BlueCaster Hi-Fi"),
            WS_POPUP | WS_CLIPCHILDREN,
            0,
            0,
            364,
            300,
            None,
            None,
            Some(hinst),
            None,
        ) {
            Ok(h) => h,
            Err(e) => {
                alive.store(false, Ordering::Release);
                let _ = ready_tx.send(Err(format!("CreateWindowExW: {e}")));
                return;
            }
        };

        let boxed = Box::new(WindowState {
            shared_model,
            model: initial,
            on_action,
            visible: false,
            hover: None,
            last_hide: Instant::now() - Duration::from_secs(5),
        });
        let raw = Box::into_raw(boxed);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, raw as isize);

        let _ = ready_tx.send(Ok(hwnd.0 as isize));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        alive.store(false, Ordering::Release);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        drop(Box::from_raw(raw));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_free_layout_hit_testing_and_dpi_scaling_do_not_overlap() {
        let model = FlyoutModel {
            streaming: true,
            auto_paused_banner: true,
            can_restore_native: true,
            devices: vec![
                FlyoutDevice {
                    profile_name: "Technics EAH-AZ80".into(),
                    label: "Technics EAH-AZ80".into(),
                    output_label: Some("Output: Technics EAH-AZ80 (BlueCaster Hi-Fi)".into()),
                    active: true,
                    connecting: false,
                    disconnecting: false,
                },
                FlyoutDevice {
                    profile_name: "Sony WH-1000XM4".into(),
                    label: "Sony WH-1000XM4".into(),
                    output_label: None,
                    active: false,
                    connecting: false,
                    disconnecting: false,
                },
            ],
            ..FlyoutModel::default()
        };
        for dpi in [96u32, 120, 144, 192] {
            let l = compute_layout(&model, dpi);
            assert!(l.width > 320 && l.height > 260, "dpi={dpi}: {}x{}", l.width, l.height);
            let rb = l.resume_btn.expect("auto-pause Resume Play button present");
            assert_eq!(hit_test(&l, rb.left + 4, rb.top + 4), Some(HitTarget::ResumePlay));
            for i in 0..3 {
                assert_eq!(hit_test(&l, l.codec_btns[i].left + 4, l.codec_btns[i].top + 4), Some(HitTarget::Codec(i)));
            }
            for i in 0..2 {
                assert_eq!(hit_test(&l, l.dev_btns[i].left + 4, l.dev_btns[i].top + 4), Some(HitTarget::Device(i)));
            }
            assert_eq!(hit_test(&l, l.auto_btn.left + 4, l.auto_btn.top + 4), Some(HitTarget::AutoSwitch));
            assert_eq!(hit_test(&l, l.verify_btn.left + 4, l.verify_btn.top + 4), Some(HitTarget::VerifyAdapter));
            assert_eq!(hit_test(&l, l.restore_btn.left + 4, l.restore_btn.top + 4), Some(HitTarget::RestoreNative));
            // Segmented codec buttons & footer buttons abut cleanly without overlap
            for w in l.codec_btns.windows(2) {
                assert!(w[0].right <= w[1].left, "dpi={dpi}: segmented codec buttons overlapped");
            }
            assert!(l.auto_btn.right <= l.verify_btn.left && l.verify_btn.right <= l.restore_btn.left);
            // Active device row is taller to fit the Output subtitle cleanly
            assert!(l.dev_btns[0].bottom - l.dev_btns[0].top > l.dev_btns[1].bottom - l.dev_btns[1].top);
        }

        // Without banner, layout shrinks cleanly and ResumePlay hit target disappears
        let no_banner = FlyoutModel { auto_paused_banner: false, ..model };
        let l_with = compute_layout(&FlyoutModel { auto_paused_banner: true, ..no_banner.clone() }, 96);
        let l_without = compute_layout(&no_banner, 96);
        assert!(l_without.resume_btn.is_none());
        assert!(l_with.height > l_without.height);
    }

    #[test]
    fn popup_placement_stays_inside_work_area() {
        let work = RECT { left: 0, top: 0, right: 1920, bottom: 1040 };
        let (x, y) = place_in_work_area(work, 364, 340, 0);
        assert_eq!((x, y), (1920 - 364, 1040 - 340));
        // On a dual-monitor layout with primary on left (0..1920) and secondary
        // on right (1920..3840), flyout remains strictly within primary bounds
        // without spilling even 1 px onto the secondary monitor.
        assert!(x >= work.left && x + 364 <= work.right);
        assert!(y >= work.top && y + 340 <= work.bottom);
        let tiny = RECT { left: 0, top: 0, right: 320, bottom: 300 };
        let (cx, cy) = place_in_work_area(tiny, 364, 340, 12);
        assert_eq!((cx, cy), (12, 12));
    }
}
