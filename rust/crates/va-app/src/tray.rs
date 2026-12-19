//! Native Windows System Tray icon & context menu (Win32 `Shell_NotifyIconW`).
//!
//! Zero external image files: generates an anti-aliased Material Design 3 circular
//! microphone `HICON` in-memory via a 32-bit DIB section (< 5ms). Supports Explorer
//! restarts (`TaskbarCreated`), dynamic accent color & tooltip updates, and cross-thread
//! message-loop wakeup via `WM_UI_WAKE`.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};

use crossbeam_channel::Sender;
use windows::Win32::Foundation::{BOOL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, GetDC, ReleaseDC,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CS_HREDRAW, CS_VREDRAW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, GWLP_USERDATA, GetCursorPos,
    GetWindowLongPtrW, HICON, HMENU, ICONINFO, IDI_APPLICATION, LoadIconW, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassExW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetWindowLongPtrW, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, TrackPopupMenu, UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_APP,
    WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_LBUTTONDBLCLK, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
    WNDCLASSEXW,
};
use windows_core::PCWSTR;

use crate::ui_state::{AppCommand, DashboardPage, TrayStatus};

/// Callback message sent by Explorer for tray icon mouse events.
pub const WM_TRAY: u32 = WM_APP + 1;

/// Custom message posted to wake `GetMessageW` on the UI main thread when `UiUpdate` arrives.
pub const WM_UI_WAKE: u32 = WM_APP + 10;

const TRAY_ICON_UID: u32 = 1;
const MENU_ID_BASE: u16 = 1001;

static CLASS_SEQ: AtomicU64 = AtomicU64::new(1);

/// Semantic action bound to a declarative tray menu item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Separator,
    ToggleWindow,
    ToggleVoice,
    ToggleWake,
    ToggleIsland,
    OpenConsole,
    OpenLibrary,
    OpenHistory,
    OpenSettings,
    Quit,
}

/// Declarative tray context menu item (pure & unit-testable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub id: u16,
    pub action: TrayAction,
    pub label: String,
    pub checked: bool,
    pub enabled: bool,
    pub default: bool,
    pub separator: bool,
}

/// Build current tray context menu items reflecting live assistant state
/// (matches `gui/tray.py::build_tray_menu_items`).
pub fn build_tray_menu_items(status: &TrayStatus) -> Vec<TrayMenuItem> {
    let mut items = Vec::with_capacity(11);
    let mut next_id = MENU_ID_BASE;

    let mut push_item = |list: &mut Vec<TrayMenuItem>,
                         action: TrayAction,
                         label: &str,
                         checked: bool,
                         default: bool| {
        let id = next_id;
        next_id = next_id.saturating_add(1);
        list.push(TrayMenuItem {
            id,
            action,
            label: label.to_string(),
            checked,
            enabled: true,
            default,
            separator: false,
        });
    };

    let push_sep = |list: &mut Vec<TrayMenuItem>| {
        list.push(TrayMenuItem {
            id: 0,
            action: TrayAction::Separator,
            label: String::new(),
            checked: false,
            enabled: false,
            default: false,
            separator: true,
        });
    };

    push_item(
        &mut items,
        TrayAction::ToggleWindow,
        if status.window_visible {
            "隐藏主界面"
        } else {
            "打开主界面"
        },
        false,
        true,
    );
    push_item(
        &mut items,
        TrayAction::ToggleVoice,
        if status.recording {
            "停止录音"
        } else {
            "开始说话"
        },
        false,
        false,
    );

    if status.wake_available {
        push_item(
            &mut items,
            TrayAction::ToggleWake,
            "语音唤醒监听",
            status.wake_enabled,
            false,
        );
    }

    push_item(
        &mut items,
        TrayAction::ToggleIsland,
        "灵动岛浮窗",
        status.island_enabled,
        false,
    );

    push_sep(&mut items);

    push_item(&mut items, TrayAction::OpenConsole, "控制台", false, false);
    push_item(
        &mut items,
        TrayAction::OpenLibrary,
        "应用与别名",
        false,
        false,
    );
    push_item(
        &mut items,
        TrayAction::OpenHistory,
        "请求历史",
        false,
        false,
    );
    push_item(
        &mut items,
        TrayAction::OpenSettings,
        "设置与诊断",
        false,
        false,
    );

    push_sep(&mut items);

    push_item(&mut items, TrayAction::Quit, "退出", false, false);

    items
}

/// Map a declarative tray action and current status to an `AppCommand`.
pub fn tray_action_to_command(action: TrayAction, status: &TrayStatus) -> Option<AppCommand> {
    match action {
        TrayAction::Separator => None,
        TrayAction::ToggleWindow => Some(AppCommand::ToggleDashboard),
        TrayAction::ToggleVoice => Some(AppCommand::ToggleVoice),
        TrayAction::ToggleWake => Some(AppCommand::SetWakeEnabled(!status.wake_enabled)),
        TrayAction::ToggleIsland => Some(AppCommand::SetIslandEnabled(!status.island_enabled)),
        TrayAction::OpenConsole => Some(AppCommand::OpenDashboard(DashboardPage::Console)),
        TrayAction::OpenLibrary => Some(AppCommand::OpenDashboard(DashboardPage::AppsAndAliases)),
        TrayAction::OpenHistory => Some(AppCommand::OpenDashboard(DashboardPage::History)),
        TrayAction::OpenSettings => Some(AppCommand::OpenDashboard(
            DashboardPage::SettingsAndDiagnostics,
        )),
        TrayAction::Quit => Some(AppCommand::Quit),
    }
}

/// Render an anti-aliased Material Design 3 circular microphone `HICON` via a 32-bit DIB section.
///
/// The returned `HICON` is owned by the caller and must be freed with `DestroyIcon`.
/// Returns a null `HICON` only if GDI allocation fails.
pub fn create_tray_hicon(accent_rgb: u32, size: i32) -> HICON {
    let s = size.clamp(16, 128);
    let accent_r = ((accent_rgb >> 16) & 0xFF) as f32 / 255.0;
    let accent_g = ((accent_rgb >> 8) & 0xFF) as f32 / 255.0;
    let accent_b = (accent_rgb & 0xFF) as f32 / 255.0;

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: s,
            biHeight: -s, // top-down DIB
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        },
        bmiColors: [Default::default()],
    };

    unsafe {
        let screen_dc = GetDC(HWND::default());
        let mut bits_ptr: *mut std::ffi::c_void = ptr::null_mut();
        let hbm_color =
            match CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0) {
                Ok(bmp) => bmp,
                Err(_) => {
                    if !screen_dc.is_invalid() {
                        ReleaseDC(HWND::default(), screen_dc);
                    }
                    return HICON::default();
                }
            };
        if !screen_dc.is_invalid() {
            ReleaseDC(HWND::default(), screen_dc);
        }
        if bits_ptr.is_null() {
            let _ = DeleteObject(hbm_color);
            return HICON::default();
        }

        let pixel_count = (s as usize) * (s as usize);
        let pixels = std::slice::from_raw_parts_mut(bits_ptr as *mut u8, pixel_count * 4);
        render_mic_icon_bgra(pixels, s, accent_r, accent_g, accent_b);

        let hbm_mask = CreateBitmap(s, s, 1, 1, None);
        if hbm_mask.is_invalid() {
            let _ = DeleteObject(hbm_color);
            return HICON::default();
        }

        let icon_info = ICONINFO {
            fIcon: BOOL(1),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let hicon = CreateIconIndirect(&icon_info).unwrap_or_default();

        let _ = DeleteObject(hbm_mask);
        let _ = DeleteObject(hbm_color);
        hicon
    }
}

/// 4x4 supersampled SDF renderer for the Material 3 circular microphone badge.
fn render_mic_icon_bgra(pixels: &mut [u8], size: i32, ar: f32, ag: f32, ab: f32) {
    let s = size as f32;
    let cx = s * 0.5;
    let cy = s * 0.5;
    let k = s / 32.0;
    let pad = 1.5_f32.max(s * 0.06);
    let orb_r = (s * 0.5) - pad;
    let rim_r = orb_r - 0.8 * k;
    let rim_half_w = 0.55 * k;

    // Mic capsule center and half-extents (matches gui/tray.py proportions).
    let cap_cx = cx;
    let cap_cy = cy - 3.0 * k;
    let cap_half_w = 3.3 * k;
    let cap_half_h = 5.2 * k;
    let cap_radius = 3.3 * k;

    // Lower U-cradle arc centered at (cx, cy + 0.4*k) with radius 6.0*k.
    let arc_cx = cx;
    let arc_cy = cy + 0.4 * k;
    let arc_r = 6.0 * k;
    let stroke_half = 0.92 * k;

    // Stem & base segments.
    let stem_y0 = cy + 6.1 * k;
    let stem_y1 = cy + 8.8 * k;
    let base_x0 = cx - 3.4 * k;
    let base_x1 = cx + 3.4 * k;

    const SUB: usize = 4;
    const INV_SUB: f32 = 1.0 / (SUB as f32);
    const INV_SAMPLES: f32 = 1.0 / ((SUB * SUB) as f32);

    for py in 0..size {
        for px in 0..size {
            let mut sum_r = 0.0_f32;
            let mut sum_g = 0.0_f32;
            let mut sum_b = 0.0_f32;
            let mut sum_a = 0.0_f32;

            for sy in 0..SUB {
                let y = (py as f32) + (sy as f32 + 0.5) * INV_SUB;
                for sx in 0..SUB {
                    let x = (px as f32) + (sx as f32 + 0.5) * INV_SUB;

                    let dx = x - cx;
                    let dy = y - cy;
                    let dist_center = (dx * dx + dy * dy).sqrt();

                    // Orb coverage
                    if dist_center > orb_r + 0.5 {
                        continue;
                    }

                    // Base orb color (premultiplied accumulation for accurate subpixel blend)
                    let mut sr = ar;
                    let mut sg = ag;
                    let mut sb = ab;
                    let sa = 1.0_f32;

                    // Subtle white inner specular rim (28% alpha)
                    if (dist_center - rim_r).abs() <= rim_half_w {
                        let rim_a = 0.28_f32;
                        sr = sr * (1.0 - rim_a) + rim_a;
                        sg = sg * (1.0 - rim_a) + rim_a;
                        sb = sb * (1.0 - rim_a) + rim_a;
                    }

                    // Crisp white microphone glyph
                    let in_capsule =
                        sdf_rounded_box(x - cap_cx, y - cap_cy, cap_half_w, cap_half_h, cap_radius)
                            <= 0.0;
                    let in_arc =
                        sdf_lower_semicircle_arc(x - arc_cx, y - arc_cy, arc_r, stroke_half) <= 0.0;
                    let in_stem = sdf_segment(x, y, cx, stem_y0, cx, stem_y1) <= stroke_half;
                    let in_base =
                        sdf_segment(x, y, base_x0, stem_y1, base_x1, stem_y1) <= stroke_half;

                    if in_capsule || in_arc || in_stem || in_base {
                        sr = 1.0;
                        sg = 1.0;
                        sb = 1.0;
                    }

                    sum_r += sr * sa;
                    sum_g += sg * sa;
                    sum_b += sb * sa;
                    sum_a += sa;
                }
            }

            let out_a = (sum_a * INV_SAMPLES).clamp(0.0, 1.0);
            let (out_r, out_g, out_b) = if sum_a > 1e-5 {
                // Convert back to straight BGRA for Win32 ICONINFO 32bpp color bitmap
                (
                    (sum_r / sum_a).clamp(0.0, 1.0),
                    (sum_g / sum_a).clamp(0.0, 1.0),
                    (sum_b / sum_a).clamp(0.0, 1.0),
                )
            } else {
                (0.0, 0.0, 0.0)
            };

            let idx = ((py as usize) * (size as usize) + (px as usize)) * 4;
            pixels[idx] = (out_b * 255.0).round() as u8;
            pixels[idx + 1] = (out_g * 255.0).round() as u8;
            pixels[idx + 2] = (out_r * 255.0).round() as u8;
            pixels[idx + 3] = (out_a * 255.0).round() as u8;
        }
    }
}

#[inline]
fn sdf_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - (bx - r);
    let qy = py.abs() - (by - r);
    let out_dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

#[inline]
fn sdf_lower_semicircle_arc(px: f32, py: f32, radius: f32, half_width: f32) -> f32 {
    if py >= 0.0 {
        let d = (px * px + py * py).sqrt();
        (d - radius).abs() - half_width
    } else {
        // Round end caps at (-radius, 0) and (+radius, 0)
        let d_left = ((px + radius).powi(2) + py * py).sqrt();
        let d_right = ((px - radius).powi(2) + py * py).sqrt();
        d_left.min(d_right) - half_width
    }
}

#[inline]
fn sdf_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let dx = pax - bax * h;
    let dy = pay - bay * h;
    (dx * dx + dy * dy).sqrt()
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn fill_tip_buffer(buf: &mut [u16; 128], tip: &str) {
    buf.fill(0);
    let cleaned = if tip.trim().is_empty() {
        "离线语音助手"
    } else {
        tip.trim()
    };
    for (dst, ch) in buf
        .iter_mut()
        .take(127)
        .zip(OsStr::new(cleaned).encode_wide())
    {
        *dst = ch;
    }
}

struct TrayWindowState {
    status: TrayStatus,
    accent_rgb: u32,
    hicon: HICON,
    owns_icon: bool,
    taskbar_created_msg: u32,
    icon_added: bool,
    cmd_tx: Sender<AppCommand>,
}

impl TrayWindowState {
    fn make_nid(
        &self,
        hwnd: HWND,
        flags: windows::Win32::UI::Shell::NOTIFY_ICON_DATA_FLAGS,
    ) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: TRAY_ICON_UID,
            uFlags: flags,
            uCallbackMessage: WM_TRAY,
            hIcon: self.hicon,
            ..Default::default()
        };
        fill_tip_buffer(&mut nid.szTip, &self.status.tooltip);
        nid
    }

    fn add_icon(&mut self, hwnd: HWND) -> bool {
        let nid = self.make_nid(hwnd, NIF_MESSAGE | NIF_ICON | NIF_TIP);
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
        self.icon_added = ok;
        ok
    }

    fn remove_icon(&mut self, hwnd: HWND) {
        if self.icon_added {
            let nid = self.make_nid(hwnd, Default::default());
            let _ = unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
            self.icon_added = false;
        }
    }

    fn show_context_menu(&self, hwnd: HWND) {
        let items = build_tray_menu_items(&self.status);
        if items.is_empty() {
            return;
        }
        unsafe {
            let Ok(hmenu) = CreatePopupMenu() else {
                return;
            };
            for item in &items {
                if item.separator {
                    let _ = AppendMenuW(hmenu, MF_SEPARATOR, 0, PCWSTR::null());
                    continue;
                }
                let mut flags = MF_STRING;
                if item.checked {
                    flags |= MF_CHECKED;
                }
                if !item.enabled {
                    flags |= MF_GRAYED;
                }
                let wide = to_wide_null(&item.label);
                let _ = AppendMenuW(hmenu, flags, usize::from(item.id), PCWSTR(wide.as_ptr()));
                if item.default {
                    let _ = SetMenuDefaultItem(hmenu, u32::from(item.id), 0);
                }
            }

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                hmenu,
                TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_RETURNCMD,
                pt.x,
                pt.y,
                0,
                hwnd,
                None,
            );
            // Standard Win32 idiom so clicking outside dismisses the tray menu cleanly.
            let _ = PostMessageW(hwnd, WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(hmenu);

            if selected.0 > 0 {
                let selected_id = selected.0 as u16;
                if let Some(item) = items
                    .iter()
                    .find(|it| !it.separator && it.id == selected_id)
                    && let Some(cmd) = tray_action_to_command(item.action, &self.status)
                {
                    let _ = self.cmd_tx.try_send(cmd);
                }
            }
        }
    }
}

/// Native Win32 system tray controller hosted on the UI main thread.
pub struct TrayController {
    hwnd: HWND,
    hinstance: HINSTANCE,
    class_name_wide: Vec<u16>,
    state: *mut TrayWindowState,
}

impl TrayController {
    /// Create the hidden tray message window and register the notification-area icon.
    pub fn new(initial_status: TrayStatus, cmd_tx: Sender<AppCommand>) -> Result<Self, String> {
        unsafe {
            let hmod =
                GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
            let hinstance: HINSTANCE = hmod.into();

            let seq = CLASS_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let class_name = format!("VoiceAssistantTray_{pid}_{seq}");
            let class_name_wide = to_wide_null(&class_name);
            let window_title = to_wide_null("VoiceAssistantTray");

            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(tray_wnd_proc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(class_name_wide.as_ptr()),
                ..Default::default()
            };

            let atom = RegisterClassExW(&wc);
            if atom == 0 {
                return Err("RegisterClassExW for tray window failed".to_string());
            }

            let hwnd = match CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class_name_wide.as_ptr()),
                PCWSTR(window_title.as_ptr()),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = UnregisterClassW(PCWSTR(class_name_wide.as_ptr()), hinstance);
                    return Err(format!("CreateWindowExW for tray window failed: {e}"));
                }
            };

            let accent_rgb = initial_status.mode.accent_rgb();
            let custom_icon = create_tray_hicon(accent_rgb, 32);
            let (hicon, owns_icon) = if !custom_icon.is_invalid() {
                (custom_icon, true)
            } else {
                (LoadIconW(None, IDI_APPLICATION).unwrap_or_default(), false)
            };

            let taskbar_wide = to_wide_null("TaskbarCreated");
            let taskbar_created_msg = RegisterWindowMessageW(PCWSTR(taskbar_wide.as_ptr()));

            let mut state = Box::new(TrayWindowState {
                status: initial_status,
                accent_rgb,
                hicon,
                owns_icon,
                taskbar_created_msg,
                icon_added: false,
                cmd_tx,
            });
            state.add_icon(hwnd);

            let state_ptr = Box::into_raw(state);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, state_ptr as isize);

            Ok(Self {
                hwnd,
                hinstance,
                class_name_wide,
                state: state_ptr,
            })
        }
    }

    /// Underlying hidden Win32 window handle (can receive `WM_UI_WAKE` to wake `GetMessageW`).
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Post a custom `WM_UI_WAKE` wakeup message to this tray window.
    pub fn post_wake(&self) -> bool {
        post_wake_hwnd(self.hwnd)
    }

    /// Whether `Shell_NotifyIconW(NIM_ADD)` succeeded.
    pub fn is_icon_added(&self) -> bool {
        unsafe { (*self.state).icon_added }
    }

    /// Current cached tray status snapshot.
    pub fn status(&self) -> &TrayStatus {
        unsafe { &(*self.state).status }
    }

    /// Update the tray icon accent color (when mode accent changed) and tooltip via `NIM_MODIFY`.
    pub fn update(&mut self, status: &TrayStatus) {
        unsafe {
            let state = &mut *self.state;
            let new_accent = status.mode.accent_rgb();
            let accent_changed = new_accent != state.accent_rgb;
            let tip_changed = status.tooltip != state.status.tooltip;
            state.status = status.clone();

            let mut flags = windows::Win32::UI::Shell::NOTIFY_ICON_DATA_FLAGS(0);
            let mut old_icon_to_destroy: Option<HICON> = None;

            if accent_changed {
                let new_icon = create_tray_hicon(new_accent, 32);
                if !new_icon.is_invalid() {
                    if state.owns_icon && !state.hicon.is_invalid() {
                        old_icon_to_destroy = Some(state.hicon);
                    }
                    state.hicon = new_icon;
                    state.owns_icon = true;
                    state.accent_rgb = new_accent;
                    flags |= NIF_ICON;
                }
            }
            if tip_changed {
                flags |= NIF_TIP;
            }

            if flags.0 != 0 && state.icon_added {
                let nid = state.make_nid(self.hwnd, flags);
                let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
            }

            if let Some(old_icon) = old_icon_to_destroy {
                let _ = DestroyIcon(old_icon);
            }
        }
    }
}

/// Post a wakeup message (`WM_UI_WAKE`) to a tray window handle from any thread.
pub fn post_wake_hwnd(hwnd: HWND) -> bool {
    if hwnd.is_invalid() {
        return false;
    }
    unsafe { PostMessageW(hwnd, WM_UI_WAKE, WPARAM(0), LPARAM(0)).is_ok() }
}

impl Drop for TrayController {
    fn drop(&mut self) {
        unsafe {
            if !self.state.is_null() {
                (*self.state).remove_icon(self.hwnd);
            }
            if !self.hwnd.is_invalid() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
                self.hwnd = HWND::default();
            }
            if !self.state.is_null() {
                let mut boxed = Box::from_raw(self.state);
                self.state = ptr::null_mut();
                if boxed.owns_icon && !boxed.hicon.is_invalid() {
                    let _ = DestroyIcon(boxed.hicon);
                    boxed.hicon = HICON::default();
                }
            }
            let _ = UnregisterClassW(PCWSTR(self.class_name_wide.as_ptr()), self.hinstance);
        }
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state_ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut TrayWindowState;
    if let Some(state) = unsafe { state_ptr.as_mut() } {
        if msg == WM_TRAY {
            let ev = (lparam.0 as u32) & 0xFFFF;
            if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                let _ = state.cmd_tx.try_send(AppCommand::ToggleDashboard);
            } else if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                state.show_context_menu(hwnd);
            }
            return LRESULT(0);
        }
        if msg == WM_UI_WAKE {
            return LRESULT(0);
        }
        if state.taskbar_created_msg != 0 && msg == state.taskbar_created_msg {
            state.add_icon(hwnd);
            return LRESULT(0);
        }
        if msg == WM_CLOSE {
            let _ = state.cmd_tx.try_send(AppCommand::Quit);
            return LRESULT(0);
        }
    }
    if msg == WM_DESTROY {
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}
