//! Native Win32 + Direct2D + DirectWrite Per-Pixel Alpha Dynamic Island HUD.
//!
//! Renders an always-on-top, non-activating anti-aliased rounded pill/card over desktop
//! apps and borderless games (`WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW`,
//! `SW_SHOWNOACTIVATE`, `WM_MOUSEACTIVATE -> MA_NOACTIVATE`) via `ID2D1DCRenderTarget`
//! onto a 32-bit premultiplied BGRA DIB section presented with `UpdateLayeredWindow`.
//!
//! Zero focus stealing, zero rectangular DWM halo, 0% CPU timer overhead when hidden/idle.

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::ptr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crossbeam_channel::Sender;
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_POINT_2F, D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_FEATURE_LEVEL_DEFAULT, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory,
    ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL,
    DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP,
    HDC, HGDIOBJ, ReleaseDC, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWLP_USERDATA,
    GetSystemMetrics, GetWindowLongPtrW, HMENU, HWND_TOPMOST, KillTimer, MA_NOACTIVATE,
    RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_SHOWWINDOW, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, ULW_ALPHA,
    UnregisterClassW, UpdateLayeredWindow, WM_DESTROY, WM_ERASEBKGND, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};
use windows_core::{HRESULT, Interface, PCWSTR, Type, w};

use crate::ui_state::{AppCommand, AssistantMode, IslandPosition, IslandViewState};

const TIMER_ANIM_ID: usize = 1;
const TIMER_ANIM_INTERVAL_MS: u32 = 33; // ~30 FPS while actively animating

static ISLAND_CLASS_SEQ: AtomicU64 = AtomicU64::new(1);

/// Compute `(x, y, width, height)` clamped inside screen bounds
/// (matches `gui/island.py::compute_island_geometry`).
pub fn compute_island_geometry(
    screen_w: i32,
    screen_h: i32,
    width: i32,
    height: i32,
    position: IslandPosition,
) -> (i32, i32, i32, i32) {
    let max_w = 240.max(screen_w - 24);
    let w = width.clamp(240, max_w);
    let max_h = 48.max(screen_h - 40);
    let h = height.clamp(48, max_h);
    let x = 12.max((screen_w - w).div_euclid(2));
    let mut y = match position {
        IslandPosition::Top => 18,
        // Upper-center (~18% from top): prominent without blocking game center reticles.
        IslandPosition::Center => 36.max(((screen_h as f64) * 0.18) as i32),
    };
    let max_y = 12.max(screen_h - h - 24);
    if y > max_y {
        y = max_y;
    }
    (x, y, w, h)
}

/// Return smooth pill radius for compact mode or generous capsule radius when expanded
/// (matches `gui/island.py::compute_island_corner_radius`).
pub fn compute_island_corner_radius(width: i32, height: i32, expanded: bool, scale: f32) -> f32 {
    let s = scale.max(1.0);
    let max_r = (((width as f32) - 2.0) * 0.5)
        .min(((height as f32) - 2.0) * 0.5)
        .max(12.0);
    if expanded {
        return max_r.min(26.0 * s);
    }
    if (height as f32) <= 90.0 * s {
        return max_r;
    }
    max_r.min(32.0 * s)
}

/// Compute target `(width, height)` in physical pixels for the current Dynamic Island state.
pub fn compute_island_dimensions(state: &IslandViewState, dpi_scale: f32) -> (i32, i32) {
    let s = dpi_scale.clamp(0.75, 3.0);
    let has_choices = !state.choices.is_empty();
    let has_confirm = !has_choices && !state.confirm_prompt.trim().is_empty();
    let expanded = has_choices || has_confirm;

    let width = if expanded { 446.0 * s } else { 388.0 * s };
    let pad_y = if expanded { 14.0 * s } else { 11.0 * s };

    let primary_chars = state.primary_text.chars().count();
    let extra_primary_h = if primary_chars > 42 {
        36.0 * s
    } else if primary_chars > 20 {
        18.0 * s
    } else {
        0.0
    };
    let header_h = 44.0 * s + extra_primary_h;

    let mut total_h = pad_y * 2.0 + header_h;

    if has_choices {
        let count = state.choices.len().min(3);
        total_h += 10.0 * s; // gap between header and choice stack
        for (idx, choice) in state.choices.iter().take(count).enumerate() {
            let row_h = if choice.location.trim().is_empty() {
                44.0 * s
            } else {
                54.0 * s
            };
            total_h += row_h;
            if idx + 1 < count {
                total_h += 6.0 * s;
            }
        }
        total_h += 8.0 * s + 18.0 * s; // footer spacing + hint
    } else if has_confirm {
        let prompt_chars = state.confirm_prompt.chars().count();
        let prompt_h = if prompt_chars > 26 {
            62.0 * s
        } else {
            44.0 * s
        };
        total_h += 10.0 * s + prompt_h + 10.0 * s + 32.0 * s + 8.0 * s + 18.0 * s;
    } else if state.interruptible && state.mode == AssistantMode::Playing {
        total_h += 8.0 * s + 24.0 * s;
    }

    let min_h = (58.0 * s).round() as i32;
    (width.round() as i32, (total_h.round() as i32).max(min_h))
}

/// Compute smooth audio-reactive normalized waveform bar heights in `[0.15, 1.0]`.
pub fn compute_waveform_bars(level: f32, phase_secs: f32, bar_count: usize) -> Vec<f32> {
    if bar_count == 0 {
        return Vec::new();
    }
    let lv = level.clamp(0.0, 1.0);
    let center = (bar_count as f32 - 1.0) * 0.5;
    let mut bars = Vec::with_capacity(bar_count);
    for i in 0..bar_count {
        let dist = if center > 0.0 {
            ((i as f32) - center).abs() / center
        } else {
            0.0
        };
        let envelope = 1.0 - 0.25 * dist;
        let wave = 0.5 + 0.5 * (phase_secs * 7.5 + (i as f32) * 0.95).sin();
        let effective_level = lv.max(0.08);
        let ratio = (0.20 + 0.80 * effective_level * (0.42 + 0.58 * wave)) * envelope;
        bars.push(ratio.clamp(0.15, 1.0));
    }
    bars
}

#[derive(Debug, Clone, Copy, Default)]
struct HitRect {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl HitRect {
    fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn contains(self, x: f32, y: f32) -> bool {
        x >= self.left && x <= self.right && y >= self.top && y <= self.bottom
    }

    fn to_d2d(self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.left,
            top: self.top,
            right: self.right,
            bottom: self.bottom,
        }
    }
}

#[derive(Debug, Default)]
struct IslandHitLayout {
    choice_rows: Vec<(usize, HitRect, HitRect)>, // (index, row_rect, remember_btn_rect)
    confirm_yes: Option<HitRect>,
    confirm_no: Option<HitRect>,
    interrupt_pill: Option<HitRect>,
}

impl IslandHitLayout {
    fn clear(&mut self) {
        self.choice_rows.clear();
        self.confirm_yes = None;
        self.confirm_no = None;
        self.interrupt_pill = None;
    }

    fn hit_test_click(&self, state: &IslandViewState, x: f32, y: f32) -> Option<AppCommand> {
        if !state.choices.is_empty() {
            let token = state.choice_token.clone().unwrap_or_default();
            for &(index, row_rect, rem_rect) in &self.choice_rows {
                if rem_rect.contains(x, y) {
                    return Some(AppCommand::ChooseCandidate {
                        token,
                        index,
                        remember: true,
                    });
                }
                if row_rect.contains(x, y) {
                    return Some(AppCommand::ChooseCandidate {
                        token,
                        index,
                        remember: false,
                    });
                }
            }
            return None;
        }
        if !state.confirm_prompt.trim().is_empty() {
            let token = state.confirm_token.clone().unwrap_or_default();
            if self.confirm_yes.is_some_and(|r| r.contains(x, y)) {
                return Some(AppCommand::ConfirmAction {
                    token,
                    approved: true,
                });
            }
            if self.confirm_no.is_some_and(|r| r.contains(x, y)) {
                return Some(AppCommand::ConfirmAction {
                    token,
                    approved: false,
                });
            }
            return None;
        }
        if state.interruptible
            && state.mode == AssistantMode::Playing
            && self.interrupt_pill.is_some_and(|r| r.contains(x, y))
        {
            return Some(AppCommand::InterruptTts);
        }
        None
    }

    fn hit_test_hover_choice(&self, x: f32, y: f32) -> Option<usize> {
        for &(index, row_rect, _) in &self.choice_rows {
            if row_rect.contains(x, y) {
                return Some(index);
            }
        }
        None
    }
}

struct LayeredSurface {
    mem_dc: HDC,
    bitmap: HBITMAP,
    old_bitmap: HGDIOBJ,
    width: i32,
    height: i32,
}

impl LayeredSurface {
    fn new(width: i32, height: i32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        unsafe {
            let screen_dc = GetDC(HWND::default());
            let mem_dc = CreateCompatibleDC(screen_dc);
            if mem_dc.is_invalid() {
                if !screen_dc.is_invalid() {
                    ReleaseDC(HWND::default(), screen_dc);
                }
                return Err("CreateCompatibleDC failed".to_string());
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down premultiplied BGRA DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                bmiColors: [Default::default()],
            };

            let mut bits: *mut std::ffi::c_void = ptr::null_mut();
            let bitmap = match CreateDIBSection(screen_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            {
                Ok(b) => b,
                Err(e) => {
                    let _ = DeleteDC(mem_dc);
                    if !screen_dc.is_invalid() {
                        ReleaseDC(HWND::default(), screen_dc);
                    }
                    return Err(format!("CreateDIBSection failed: {e}"));
                }
            };
            if !screen_dc.is_invalid() {
                ReleaseDC(HWND::default(), screen_dc);
            }

            let old_bitmap = SelectObject(mem_dc, bitmap);
            Ok(Self {
                mem_dc,
                bitmap,
                old_bitmap,
                width: w,
                height: h,
            })
        }
    }
}

impl Drop for LayeredSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_invalid() {
                if !self.old_bitmap.is_invalid() {
                    SelectObject(self.mem_dc, self.old_bitmap);
                }
                let _ = DeleteDC(self.mem_dc);
                self.mem_dc = HDC::default();
            }
            if !self.bitmap.is_invalid() {
                let _ = DeleteObject(self.bitmap);
                self.bitmap = HBITMAP::default();
            }
        }
    }
}

struct TextFormats {
    scale: f32,
    badge: IDWriteTextFormat,
    secondary: IDWriteTextFormat,
    primary: IDWriteTextFormat,
    choice_num: IDWriteTextFormat,
    choice_title: IDWriteTextFormat,
    choice_loc: IDWriteTextFormat,
    pill_btn: IDWriteTextFormat,
    prompt: IDWriteTextFormat,
    footer: IDWriteTextFormat,
}

impl TextFormats {
    fn create(factory: &IDWriteFactory, scale: f32) -> Result<Self, String> {
        let s = scale.clamp(0.75, 3.0);
        let badge = make_text_format(
            factory,
            11.5 * s,
            DWRITE_FONT_WEIGHT_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            false,
            true,
        )?;
        let secondary = make_text_format(
            factory,
            11.0 * s,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            false,
            true,
        )?;
        let primary = make_text_format(
            factory,
            14.0 * s,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            true,
            true,
        )?;
        let choice_num = make_text_format(
            factory,
            11.5 * s,
            DWRITE_FONT_WEIGHT_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            false,
            false,
        )?;
        let choice_title = make_text_format(
            factory,
            12.5 * s,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            false,
            true,
        )?;
        let choice_loc = make_text_format(
            factory,
            10.5 * s,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            false,
            true,
        )?;
        let pill_btn = make_text_format(
            factory,
            11.0 * s,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            false,
            false,
        )?;
        let prompt = make_text_format(
            factory,
            12.0 * s,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            true,
            true,
        )?;
        let footer = make_text_format(
            factory,
            10.5 * s,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            false,
            true,
        )?;
        Ok(Self {
            scale: s,
            badge,
            secondary,
            primary,
            choice_num,
            choice_title,
            choice_loc,
            pill_btn,
            prompt,
            footer,
        })
    }
}

fn make_text_format(
    factory: &IDWriteFactory,
    font_size: f32,
    weight: DWRITE_FONT_WEIGHT,
    align: DWRITE_TEXT_ALIGNMENT,
    wrap: bool,
    ellipsis: bool,
) -> Result<IDWriteTextFormat, String> {
    unsafe {
        let fmt = factory
            .CreateTextFormat(
                w!("Microsoft YaHei UI"),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                font_size,
                w!("zh-CN"),
            )
            .map_err(|e| format!("CreateTextFormat failed: {e}"))?;
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(if wrap {
            DWRITE_PARAGRAPH_ALIGNMENT_NEAR
        } else {
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER
        });
        let _ = fmt.SetWordWrapping(if wrap {
            DWRITE_WORD_WRAPPING_WRAP
        } else {
            DWRITE_WORD_WRAPPING_NO_WRAP
        });
        if ellipsis && let Ok(sign) = factory.CreateEllipsisTrimmingSign(&fmt) {
            let trimming = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0,
                delimiterCount: 0,
            };
            let _ = fmt.SetTrimming(&trimming, &sign);
        }
        Ok(fmt)
    }
}

struct IslandInner {
    state: IslandViewState,
    visible_on_screen: bool,
    timer_running: bool,
    phase_secs: f32,
    last_tick: Instant,
    hovered_choice: Option<usize>,
    last_rect: (i32, i32, i32, i32),
    hit_layout: IslandHitLayout,
    cmd_tx: Sender<AppCommand>,
    _d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    dc_target: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    formats: TextFormats,
    surface: Option<LayeredSurface>,
}

impl IslandInner {
    fn should_animate(state: &IslandViewState) -> bool {
        state.visible
            && matches!(
                state.mode,
                AssistantMode::Recording | AssistantMode::Processing | AssistantMode::Playing
            )
    }

    fn current_dpi_scale(hwnd: HWND) -> f32 {
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        if dpi == 0 {
            1.0
        } else {
            (dpi as f32 / 96.0).clamp(1.0, 3.0)
        }
    }

    fn ensure_formats(&mut self, scale: f32) -> Result<(), String> {
        if (self.formats.scale - scale).abs() > 0.05 {
            self.formats = TextFormats::create(&self.dwrite_factory, scale)?;
        }
        Ok(())
    }

    fn ensure_surface(&mut self, w: i32, h: i32) -> Result<(), String> {
        let need_new = match &self.surface {
            Some(s) => s.width != w || s.height != h,
            None => true,
        };
        if need_new {
            self.surface = Some(LayeredSurface::new(w, h)?);
        }
        Ok(())
    }

    fn sync_timer(&mut self, hwnd: HWND) {
        let want_timer = self.visible_on_screen && Self::should_animate(&self.state);
        if want_timer && !self.timer_running {
            self.last_tick = Instant::now();
            unsafe {
                let _ = SetTimer(hwnd, TIMER_ANIM_ID, TIMER_ANIM_INTERVAL_MS, None);
            }
            self.timer_running = true;
        } else if !want_timer && self.timer_running {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_ANIM_ID);
            }
            self.timer_running = false;
        }
    }

    fn render_to_surface(
        &mut self,
        state: &IslandViewState,
        scale: f32,
    ) -> Result<(i32, i32, i32, i32), String> {
        self.ensure_formats(scale)?;
        let (target_w, target_h) = compute_island_dimensions(state, scale);
        let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(640);
        let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(480);
        let (x, y, w, h) =
            compute_island_geometry(screen_w, screen_h, target_w, target_h, state.position);
        self.ensure_surface(w, h)?;

        let mem_dc = self
            .surface
            .as_ref()
            .ok_or_else(|| "layered surface missing".to_string())?
            .mem_dc;

        let bind_rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };

        self.hit_layout.clear();

        unsafe {
            self.dc_target
                .BindDC(mem_dc, &bind_rect)
                .map_err(|e| format!("BindDC failed: {e}"))?;
            self.dc_target.BeginDraw();
            self.dc_target
                .SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            self.dc_target
                .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            self.dc_target.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            draw_island_content(
                &self.dc_target,
                &self.brush,
                &self.formats,
                state,
                self.phase_secs,
                self.hovered_choice,
                w,
                h,
                scale,
                &mut self.hit_layout,
            );

            self.dc_target
                .EndDraw(None, None)
                .map_err(|e| format!("EndDraw failed: {e}"))?;
        }

        self.last_rect = (x, y, w, h);
        Ok((x, y, w, h))
    }

    fn present_layered(&mut self, hwnd: HWND, show_window: bool) -> Result<(i32, i32), String> {
        let scale = Self::current_dpi_scale(hwnd);
        let snapshot = self.state.clone();
        let (x, y, w, h) = self.render_to_surface(&snapshot, scale)?;

        if let Some(surface) = &self.surface {
            unsafe {
                let screen_dc = GetDC(HWND::default());
                let pt_dst = POINT { x, y };
                let size = SIZE { cx: w, cy: h };
                let pt_src = POINT { x: 0, y: 0 };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };
                let _ = UpdateLayeredWindow(
                    hwnd,
                    screen_dc,
                    Some(&pt_dst),
                    Some(&size),
                    surface.mem_dc,
                    Some(&pt_src),
                    COLORREF(0),
                    Some(&blend),
                    ULW_ALPHA,
                );
                if !screen_dc.is_invalid() {
                    ReleaseDC(HWND::default(), screen_dc);
                }

                if show_window {
                    if !self.visible_on_screen {
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        self.visible_on_screen = true;
                    }
                    let _ = SetWindowPos(
                        hwnd,
                        HWND_TOPMOST,
                        x,
                        y,
                        w,
                        h,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    );
                }
            }
        }
        self.sync_timer(hwnd);
        Ok((w, h))
    }

    fn hide(&mut self, hwnd: HWND) {
        if self.timer_running {
            unsafe {
                let _ = KillTimer(hwnd, TIMER_ANIM_ID);
            }
            self.timer_running = false;
        }
        if self.visible_on_screen {
            unsafe {
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
            self.visible_on_screen = false;
        }
        self.hovered_choice = None;
    }

    fn tick_animation(&mut self, hwnd: HWND) {
        let now = Instant::now();
        let dt = now
            .duration_since(self.last_tick)
            .as_secs_f32()
            .clamp(0.0, 0.1);
        self.last_tick = now;
        let speed = if self.state.mode == AssistantMode::Processing {
            0.7
        } else {
            1.15
        };
        self.phase_secs = (self.phase_secs + dt * speed) % 1000.0;
        if self.visible_on_screen && Self::should_animate(&self.state) {
            let _ = self.present_layered(hwnd, false);
        } else {
            self.sync_timer(hwnd);
        }
    }
}

/// Native Win32 + Direct2D + DirectWrite per-pixel alpha Dynamic Island HUD window.
pub struct DynamicIslandWindow {
    hwnd: HWND,
    hinstance: HINSTANCE,
    class_name_wide: Vec<u16>,
    inner: *mut IslandInner,
}

impl DynamicIslandWindow {
    /// Create the hidden non-activating always-on-top layered HUD window and Direct2D resources.
    pub fn new(cmd_tx: Sender<AppCommand>) -> Result<Self, String> {
        unsafe {
            let hmod =
                GetModuleHandleW(None).map_err(|e| format!("GetModuleHandleW failed: {e}"))?;
            let hinstance: HINSTANCE = hmod.into();

            let seq = ISLAND_CLASS_SEQ.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let class_name = format!("VoiceAssistantIsland_{pid}_{seq}");
            let class_name_wide = to_wide_null(&class_name);
            let title_wide = to_wide_null("VoiceAssistantIsland");

            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(island_wnd_proc),
                hInstance: hinstance,
                lpszClassName: PCWSTR(class_name_wide.as_ptr()),
                ..Default::default()
            };
            let atom = RegisterClassExW(&wc);
            if atom == 0 {
                return Err("RegisterClassExW for DynamicIslandWindow failed".to_string());
            }

            // CRITICAL PITFALL FIX (AGENTS.md §5.5):
            // Layered + NoActivate + TopMost + ToolWindow guarantees 0 focus stealing in games.
            let ex_style = WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TOOLWINDOW;
            let hwnd = match CreateWindowExW(
                ex_style,
                PCWSTR(class_name_wide.as_ptr()),
                PCWSTR(title_wide.as_ptr()),
                WS_POPUP,
                0,
                0,
                388,
                62,
                HWND::default(),
                HMENU::default(),
                hinstance,
                None,
            ) {
                Ok(h) => h,
                Err(e) => {
                    let _ = UnregisterClassW(PCWSTR(class_name_wide.as_ptr()), hinstance);
                    return Err(format!(
                        "CreateWindowExW for DynamicIslandWindow failed: {e}"
                    ));
                }
            };

            let d2d_factory: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).map_err(|e| {
                    let _ = DestroyWindow(hwnd);
                    let _ = UnregisterClassW(PCWSTR(class_name_wide.as_ptr()), hinstance);
                    format!("D2D1CreateFactory failed: {e}")
                })?;

            let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
                .map_err(|e| {
                    let _ = DestroyWindow(hwnd);
                    let _ = UnregisterClassW(PCWSTR(class_name_wide.as_ptr()), hinstance);
                    format!("DWriteCreateFactory failed: {e}")
                })?;

            let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                usage: D2D1_RENDER_TARGET_USAGE_NONE,
                minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
            };

            let dc_target = d2d_factory.CreateDCRenderTarget(&rt_props).map_err(|e| {
                let _ = DestroyWindow(hwnd);
                let _ = UnregisterClassW(PCWSTR(class_name_wide.as_ptr()), hinstance);
                format!("CreateDCRenderTarget failed: {e}")
            })?;

            let brush =
                create_solid_color_brush(&dc_target, &rgb_color(0xFFFFFF, 1.0)).map_err(|e| {
                    let _ = DestroyWindow(hwnd);
                    let _ = UnregisterClassW(PCWSTR(class_name_wide.as_ptr()), hinstance);
                    format!("CreateSolidColorBrush failed: {e}")
                })?;

            let scale = IslandInner::current_dpi_scale(hwnd);
            let formats = TextFormats::create(&dwrite_factory, scale).inspect_err(|_| {
                let _ = DestroyWindow(hwnd);
                let _ = UnregisterClassW(PCWSTR(class_name_wide.as_ptr()), hinstance);
            })?;

            let inner = Box::new(IslandInner {
                state: IslandViewState::default(),
                visible_on_screen: false,
                timer_running: false,
                phase_secs: 0.0,
                last_tick: Instant::now(),
                hovered_choice: None,
                last_rect: (0, 0, 388, 62),
                hit_layout: IslandHitLayout::default(),
                cmd_tx,
                _d2d_factory: d2d_factory,
                dwrite_factory,
                dc_target,
                brush,
                formats,
                surface: None,
            });

            let inner_ptr = Box::into_raw(inner);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, inner_ptr as isize);

            Ok(Self {
                hwnd,
                hinstance,
                class_name_wide,
                inner: inner_ptr,
            })
        }
    }

    /// Underlying Win32 window handle.
    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    /// Whether the HUD window is currently shown on screen.
    pub fn is_visible(&self) -> bool {
        unsafe { (*self.inner).visible_on_screen }
    }

    /// Whether the 30 FPS animation timer is currently active.
    pub fn is_animating(&self) -> bool {
        unsafe { (*self.inner).timer_running }
    }

    /// Update state, resize/reposition if needed, hide immediately if `!state.visible`,
    /// start/stop animation timer, and render via `UpdateLayeredWindow`.
    pub fn set_state(&mut self, state: IslandViewState) {
        unsafe {
            let inner = &mut *self.inner;
            let choices_changed = inner.state.choices != state.choices;
            if choices_changed {
                inner.hovered_choice = None;
            }
            inner.state = state;
            if !inner.state.visible {
                inner.hide(self.hwnd);
                return;
            }
            let _ = inner.present_layered(self.hwnd, true);
        }
    }

    /// Render an `IslandViewState` to the Direct2D premultiplied DIB surface without
    /// showing the window on screen (useful for headless/offscreen verification tests).
    pub fn render_offscreen(&mut self, state: &IslandViewState) -> Result<(i32, i32), String> {
        unsafe {
            let inner = &mut *self.inner;
            let scale = IslandInner::current_dpi_scale(self.hwnd);
            let (_, _, w, h) = inner.render_to_surface(state, scale)?;
            Ok((w, h))
        }
    }

    /// Advance animation phase and re-render while active.
    pub fn tick_animation(&mut self) {
        unsafe {
            (*self.inner).tick_animation(self.hwnd);
        }
    }
}

impl Drop for DynamicIslandWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.inner.is_null() {
                (*self.inner).hide(self.hwnd);
            }
            if !self.hwnd.is_invalid() {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
                self.hwnd = HWND::default();
            }
            if !self.inner.is_null() {
                drop(Box::from_raw(self.inner));
                self.inner = ptr::null_mut();
            }
            let _ = UnregisterClassW(PCWSTR(self.class_name_wide.as_ptr()), self.hinstance);
        }
    }
}

unsafe extern "system" fn island_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            // CRITICAL: Clicking any choice card or button must NEVER steal focus from games.
            LRESULT(MA_NOACTIVATE as isize)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            if wparam.0 == TIMER_ANIM_ID {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut IslandInner;
                if let Some(inner) = unsafe { ptr.as_mut() } {
                    inner.tick_animation(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut IslandInner;
            if let Some(inner) = unsafe { ptr.as_mut() } {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                if let Some(cmd) = inner.hit_layout.hit_test_click(&inner.state, x, y) {
                    let _ = inner.cmd_tx.try_send(cmd);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut IslandInner;
            if let Some(inner) = unsafe { ptr.as_mut() }
                && !inner.state.choices.is_empty()
            {
                let x = (lparam.0 & 0xFFFF) as i16 as f32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                let hovered = inner.hit_layout.hit_test_hover_choice(x, y);
                if hovered != inner.hovered_choice {
                    inner.hovered_choice = hovered;
                    if inner.visible_on_screen {
                        let _ = inner.present_layered(hwnd, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_island_content(
    rt: &ID2D1DCRenderTarget,
    brush: &ID2D1SolidColorBrush,
    formats: &TextFormats,
    state: &IslandViewState,
    phase_secs: f32,
    hovered_choice: Option<usize>,
    width: i32,
    height: i32,
    scale: f32,
    hit_layout: &mut IslandHitLayout,
) {
    let w = width as f32;
    let h = height as f32;
    let s = scale.clamp(0.75, 3.0);
    let has_choices = !state.choices.is_empty();
    let has_confirm = !has_choices && !state.confirm_prompt.trim().is_empty();
    let expanded = has_choices || has_confirm;

    let accent_rgb = if state.accent_rgb != 0 {
        state.accent_rgb
    } else {
        state.mode.accent_rgb()
    };
    let radius = compute_island_corner_radius(width, height, expanded, s);

    // 1. Dark frosted Material 3 obsidian capsule backdrop (#161922 @ 92% alpha)
    let outer_rect = D2D1_ROUNDED_RECT {
        rect: D2D_RECT_F {
            left: 1.0,
            top: 1.0,
            right: w - 1.0,
            bottom: h - 1.0,
        },
        radiusX: radius,
        radiusY: radius,
    };
    unsafe {
        brush.SetColor(&rgb_color(0x16_19_22, 0.92));
        rt.FillRoundedRectangle(&outer_rect, brush);

        // Subtle inner specular highlight rim
        let inner_r = (radius - 1.4).max(2.0);
        let specular_rect = D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: 2.2,
                top: 2.2,
                right: w - 2.2,
                bottom: h - 2.2,
            },
            radiusX: inner_r,
            radiusY: inner_r,
        };
        brush.SetColor(&rgb_color(0xFF_FF_FF, 0.09));
        rt.DrawRoundedRectangle(&specular_rect, brush, 1.0, None);

        // Outer translucent rim border (accent-tinted when active)
        let border_color = if state.mode.is_active() {
            blend_rgb(accent_rgb, 0x16_19_22, 0.68, 0.92)
        } else {
            rgb_color(0x2E_36_4A, 0.85)
        };
        brush.SetColor(&border_color);
        rt.DrawRoundedRectangle(&outer_rect, brush, (1.4 * s).max(1.2), None);
    }

    // 2. Header row: circular equalizer orb + badge/secondary + primary text
    let pad_x = if expanded { 18.0 * s } else { 20.0 * s };
    let pad_y = if expanded { 14.0 * s } else { 11.0 * s };
    let eq_size = 36.0 * s;
    let eq_cx = pad_x + eq_size * 0.5;
    let eq_cy = pad_y + 22.0 * s;

    unsafe {
        // Equalizer backdrop glow circle
        let eq_ellipse = D2D1_ELLIPSE {
            point: D2D_POINT_2F { x: eq_cx, y: eq_cy },
            radiusX: eq_size * 0.5,
            radiusY: eq_size * 0.5,
        };
        brush.SetColor(&rgb_color(accent_rgb, 0.18));
        rt.FillEllipse(&eq_ellipse, brush);

        // Audio-reactive 5-bar waveform inside the orb
        let bars = match state.mode {
            AssistantMode::Recording | AssistantMode::Playing => {
                let effective = if state.mode == AssistantMode::Playing {
                    state.level.max(0.24)
                } else {
                    state.level
                };
                compute_waveform_bars(effective, phase_secs, 5)
            }
            AssistantMode::Processing => compute_waveform_bars(0.38, phase_secs * 0.85, 5),
            _ => vec![0.26, 0.48, 0.62, 0.48, 0.26],
        };
        let span = eq_size * 0.54;
        let step = span / 4.0;
        let x0 = eq_cx - span * 0.5;
        let bar_w = (2.6 * s).max(2.0);
        let max_half = eq_size * 0.29;
        brush.SetColor(&rgb_color(accent_rgb, 1.0));
        for (idx, ratio) in bars.iter().enumerate() {
            let bx = x0 + (idx as f32) * step;
            let half_h = (max_half * ratio).max(bar_w * 0.5);
            let bar_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: bx - bar_w * 0.5,
                    top: eq_cy - half_h,
                    right: bx + bar_w * 0.5,
                    bottom: eq_cy + half_h,
                },
                radiusX: bar_w * 0.5,
                radiusY: bar_w * 0.5,
            };
            rt.FillRoundedRectangle(&bar_rr, brush);
        }
    }

    // Header text column
    let text_left = pad_x + eq_size + 12.0 * s;
    let text_right = w - pad_x;
    let top_row_h = 17.0 * s;

    let badge_str = if state.badge.trim().is_empty() {
        state.mode.badge_zh()
    } else {
        state.badge.as_str()
    };
    let badge_rect = D2D_RECT_F {
        left: text_left,
        top: pad_y,
        right: (text_left + 120.0 * s).min(text_right),
        bottom: pad_y + top_row_h,
    };
    unsafe {
        draw_text(
            rt,
            brush,
            &formats.badge,
            badge_str,
            badge_rect,
            rgb_color(accent_rgb, 1.0),
        );
    }

    if !state.secondary_text.trim().is_empty() {
        let sec_rect = D2D_RECT_F {
            left: (text_left + 96.0 * s).min(text_right),
            top: pad_y,
            right: text_right,
            bottom: pad_y + top_row_h,
        };
        unsafe {
            draw_text(
                rt,
                brush,
                &formats.secondary,
                &state.secondary_text,
                sec_rect,
                rgb_color(0x94_A3_B8, 0.95),
            );
        }
    }

    let primary_chars = state.primary_text.chars().count();
    let primary_h = if primary_chars > 42 {
        56.0 * s
    } else if primary_chars > 20 {
        38.0 * s
    } else {
        24.0 * s
    };
    let primary_top = pad_y + top_row_h + 2.0 * s;
    let primary_rect = D2D_RECT_F {
        left: text_left,
        top: primary_top,
        right: text_right,
        bottom: (primary_top + primary_h).min(h - pad_y),
    };
    let primary_str = if state.primary_text.is_empty() {
        badge_str
    } else {
        state.primary_text.as_str()
    };
    unsafe {
        draw_text(
            rt,
            brush,
            &formats.primary,
            primary_str,
            primary_rect,
            rgb_color(0xF1_F5_F9, 1.0),
        );
    }

    let mut cursor_y = (pad_y + 44.0 * s).max(primary_top + primary_h);

    // 3. Expanded body: candidate choices OR high-risk confirmation OR interruptible TTS pill
    if has_choices {
        cursor_y += 8.0 * s;
        let count = state.choices.len().min(3);
        let active_idx = hovered_choice.unwrap_or_else(|| state.selected_index % count.max(1));

        for (idx, choice) in state.choices.iter().take(count).enumerate() {
            let has_loc = !choice.location.trim().is_empty();
            let row_h = if has_loc { 54.0 * s } else { 44.0 * s };
            let row_rect = HitRect::new(pad_x, cursor_y, w - pad_x, cursor_y + row_h);
            let selected = idx == active_idx;

            let card_rr = D2D1_ROUNDED_RECT {
                rect: row_rect.to_d2d(),
                radiusX: 13.0 * s,
                radiusY: 13.0 * s,
            };
            unsafe {
                brush.SetColor(&rgb_color(
                    if selected { 0x23_34_54 } else { 0x1C_22_30 },
                    0.96,
                ));
                rt.FillRoundedRectangle(&card_rr, brush);

                brush.SetColor(&rgb_color(
                    if selected { 0x60_A5_FA } else { 0x2A_33_47 },
                    if selected { 0.95 } else { 0.65 },
                ));
                rt.DrawRoundedRectangle(&card_rr, brush, (1.3 * s).max(1.0), None);
            }

            // Numbered circle badge (1, 2, 3)
            let badge_d = 24.0 * s;
            let badge_cx = row_rect.left + 10.0 * s + badge_d * 0.5;
            let badge_cy = row_rect.top + row_h * 0.5;
            unsafe {
                let circle = D2D1_ELLIPSE {
                    point: D2D_POINT_2F {
                        x: badge_cx,
                        y: badge_cy,
                    },
                    radiusX: badge_d * 0.5,
                    radiusY: badge_d * 0.5,
                };
                brush.SetColor(&rgb_color(
                    if selected { 0x3B_82_F6 } else { 0x2A_35_4D },
                    1.0,
                ));
                rt.FillEllipse(&circle, brush);

                let num_rect = D2D_RECT_F {
                    left: badge_cx - badge_d * 0.5,
                    top: badge_cy - badge_d * 0.5,
                    right: badge_cx + badge_d * 0.5,
                    bottom: badge_cy + badge_d * 0.5,
                };
                let num_text = (idx + 1).to_string();
                draw_text(
                    rt,
                    brush,
                    &formats.choice_num,
                    &num_text,
                    num_rect,
                    rgb_color(if selected { 0xFF_FF_FF } else { 0x93_C5_FD }, 1.0),
                );
            }

            // Right-side "记住" pill button
            let rem_w = 56.0 * s;
            let rem_h = 24.0 * s;
            let rem_rect = HitRect::new(
                row_rect.right - 10.0 * s - rem_w,
                badge_cy - rem_h * 0.5,
                row_rect.right - 10.0 * s,
                badge_cy + rem_h * 0.5,
            );
            unsafe {
                let rem_rr = D2D1_ROUNDED_RECT {
                    rect: rem_rect.to_d2d(),
                    radiusX: rem_h * 0.5,
                    radiusY: rem_h * 0.5,
                };
                brush.SetColor(&rgb_color(0x1E_3A_5F, 0.98));
                rt.FillRoundedRectangle(&rem_rr, brush);
                draw_text(
                    rt,
                    brush,
                    &formats.pill_btn,
                    "记住",
                    rem_rect.to_d2d(),
                    rgb_color(0xBF_DB_FE, 1.0),
                );
            }

            // Candidate name & optional truncated location
            let info_left = row_rect.left + 10.0 * s + badge_d + 10.0 * s;
            let info_right = (rem_rect.left - 8.0 * s).max(info_left + 40.0 * s);
            if has_loc {
                let name_rect = D2D_RECT_F {
                    left: info_left,
                    top: row_rect.top + 8.0 * s,
                    right: info_right,
                    bottom: row_rect.top + 28.0 * s,
                };
                let loc_rect = D2D_RECT_F {
                    left: info_left,
                    top: row_rect.top + 29.0 * s,
                    right: info_right,
                    bottom: row_rect.bottom - 6.0 * s,
                };
                let loc_display = truncate_left(&choice.location, 30);
                unsafe {
                    draw_text(
                        rt,
                        brush,
                        &formats.choice_title,
                        &choice.name,
                        name_rect,
                        rgb_color(0xF1_F5_F9, 1.0),
                    );
                    draw_text(
                        rt,
                        brush,
                        &formats.choice_loc,
                        &loc_display,
                        loc_rect,
                        rgb_color(0x94_A3_B8, 0.92),
                    );
                }
            } else {
                let name_rect = D2D_RECT_F {
                    left: info_left,
                    top: row_rect.top + 4.0 * s,
                    right: info_right,
                    bottom: row_rect.bottom - 4.0 * s,
                };
                unsafe {
                    draw_text(
                        rt,
                        brush,
                        &formats.choice_title,
                        &choice.name,
                        name_rect,
                        rgb_color(0xF1_F5_F9, 1.0),
                    );
                }
            }

            hit_layout.choice_rows.push((idx, row_rect, rem_rect));
            cursor_y += row_h + 6.0 * s;
        }

        // Footer hint (includes exact gamepad hint when connected)
        let footer_text = if state.gamepad_connected {
            "十字键选择 · X确认 · △记住 · ○取消"
        } else {
            "直接说「第1/2/3个」「记住第1个」或点击卡片选择"
        };
        let footer_rect = D2D_RECT_F {
            left: pad_x + 2.0 * s,
            top: cursor_y + 2.0 * s,
            right: w - pad_x,
            bottom: h - pad_y + 2.0 * s,
        };
        unsafe {
            draw_text(
                rt,
                brush,
                &formats.footer,
                footer_text,
                footer_rect,
                rgb_color(0x94_A3_B8, 0.92),
            );
        }
    } else if has_confirm {
        cursor_y += 8.0 * s;
        let prompt_chars = state.confirm_prompt.chars().count();
        let prompt_h = if prompt_chars > 26 {
            60.0 * s
        } else {
            42.0 * s
        };
        let prompt_box = HitRect::new(pad_x, cursor_y, w - pad_x, cursor_y + prompt_h);
        let prompt_rr = D2D1_ROUNDED_RECT {
            rect: prompt_box.to_d2d(),
            radiusX: 12.0 * s,
            radiusY: 12.0 * s,
        };
        unsafe {
            brush.SetColor(&rgb_color(0x2B_20_09, 0.95));
            rt.FillRoundedRectangle(&prompt_rr, brush);
            brush.SetColor(&rgb_color(0xF5_9E_0B, 0.45));
            rt.DrawRoundedRectangle(&prompt_rr, brush, 1.2, None);

            let prompt_text_rect = D2D_RECT_F {
                left: prompt_box.left + 12.0 * s,
                top: prompt_box.top + 8.0 * s,
                right: prompt_box.right - 12.0 * s,
                bottom: prompt_box.bottom - 6.0 * s,
            };
            draw_text(
                rt,
                brush,
                &formats.prompt,
                &state.confirm_prompt,
                prompt_text_rect,
                rgb_color(0xFE_F3_C7, 1.0),
            );
        }

        cursor_y += prompt_h + 10.0 * s;
        let btn_h = 30.0 * s;
        let yes_w = 104.0 * s;
        let no_w = 88.0 * s;
        let yes_rect = HitRect::new(pad_x, cursor_y, pad_x + yes_w, cursor_y + btn_h);
        let no_rect = HitRect::new(
            yes_rect.right + 10.0 * s,
            cursor_y,
            yes_rect.right + 10.0 * s + no_w,
            cursor_y + btn_h,
        );
        let active_btn = state.selected_index % 2;

        unsafe {
            let yes_rr = D2D1_ROUNDED_RECT {
                rect: yes_rect.to_d2d(),
                radiusX: btn_h * 0.5,
                radiusY: btn_h * 0.5,
            };
            brush.SetColor(&rgb_color(0xDC_26_26, 0.98));
            rt.FillRoundedRectangle(&yes_rr, brush);
            if active_btn == 0 {
                brush.SetColor(&rgb_color(0xFD_E6_8A, 0.95));
                rt.DrawRoundedRectangle(&yes_rr, brush, (1.6 * s).max(1.2), None);
            }
            draw_text(
                rt,
                brush,
                &formats.pill_btn,
                "确认",
                yes_rect.to_d2d(),
                rgb_color(0xFF_FF_FF, 1.0),
            );

            let no_rr = D2D1_ROUNDED_RECT {
                rect: no_rect.to_d2d(),
                radiusX: btn_h * 0.5,
                radiusY: btn_h * 0.5,
            };
            brush.SetColor(&rgb_color(0x20_28_38, 0.96));
            rt.FillRoundedRectangle(&no_rr, brush);
            if active_btn == 1 {
                brush.SetColor(&rgb_color(0x93_C5_FD, 0.95));
                rt.DrawRoundedRectangle(&no_rr, brush, (1.6 * s).max(1.2), None);
            }
            draw_text(
                rt,
                brush,
                &formats.pill_btn,
                "取消",
                no_rect.to_d2d(),
                rgb_color(0xF1_F5_F9, 1.0),
            );
        }

        hit_layout.confirm_yes = Some(yes_rect);
        hit_layout.confirm_no = Some(no_rect);

        cursor_y += btn_h + 8.0 * s;
        let footer_text = if state.gamepad_connected {
            "十字键切换 · X确认 · ○取消"
        } else {
            "直接说「确认」或「取消」· 也可点击下方按钮"
        };
        let footer_rect = D2D_RECT_F {
            left: pad_x + 2.0 * s,
            top: cursor_y,
            right: w - pad_x,
            bottom: h - pad_y + 2.0 * s,
        };
        unsafe {
            draw_text(
                rt,
                brush,
                &formats.footer,
                footer_text,
                footer_rect,
                rgb_color(0x94_A3_B8, 0.92),
            );
        }
    } else if state.interruptible && state.mode == AssistantMode::Playing {
        let pill_h = 22.0 * s;
        let pill_top = (h - pad_y - pill_h).max(cursor_y + 4.0 * s);
        let pill_rect = HitRect::new(pad_x, pill_top, w - pad_x, pill_top + pill_h);
        let pill_rr = D2D1_ROUNDED_RECT {
            rect: pill_rect.to_d2d(),
            radiusX: pill_h * 0.5,
            radiusY: pill_h * 0.5,
        };
        unsafe {
            brush.SetColor(&rgb_color(0x24_2B_3D, 0.90));
            rt.FillRoundedRectangle(&pill_rr, brush);
            draw_text(
                rt,
                brush,
                &formats.pill_btn,
                "点击或按住说话可随时打断",
                pill_rect.to_d2d(),
                rgb_color(0xC4_B5_FD, 0.96),
            );
        }
        hit_layout.interrupt_pill = Some(pill_rect);
    }
}

unsafe fn draw_text(
    rt: &ID2D1DCRenderTarget,
    brush: &ID2D1SolidColorBrush,
    format: &IDWriteTextFormat,
    text: &str,
    rect: D2D_RECT_F,
    color: D2D1_COLOR_F,
) {
    if text.is_empty() {
        return;
    }
    let wide: Vec<u16> = OsStr::new(text).encode_wide().collect();
    unsafe {
        brush.SetColor(&color);
        rt.DrawText(
            &wide,
            format,
            &rect,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

fn rgb_color(rgb: u32, alpha: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: ((rgb >> 16) & 0xFF) as f32 / 255.0,
        g: ((rgb >> 8) & 0xFF) as f32 / 255.0,
        b: (rgb & 0xFF) as f32 / 255.0,
        a: alpha.clamp(0.0, 1.0),
    }
}

fn blend_rgb(fg: u32, bg: u32, ratio: f32, alpha: f32) -> D2D1_COLOR_F {
    let t = ratio.clamp(0.0, 1.0);
    let fr = ((fg >> 16) & 0xFF) as f32 / 255.0;
    let fg_g = ((fg >> 8) & 0xFF) as f32 / 255.0;
    let fb = (fg & 0xFF) as f32 / 255.0;
    let br = ((bg >> 16) & 0xFF) as f32 / 255.0;
    let bg_g = ((bg >> 8) & 0xFF) as f32 / 255.0;
    let bb = (bg & 0xFF) as f32 / 255.0;
    D2D1_COLOR_F {
        r: fr * t + br * (1.0 - t),
        g: fg_g * t + bg_g * (1.0 - t),
        b: fb * t + bb * (1.0 - t),
        a: alpha.clamp(0.0, 1.0),
    }
}

fn truncate_left(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars || max_chars < 2 {
        return text.to_string();
    }
    let tail: String = text
        .chars()
        .skip(count.saturating_sub(max_chars - 1))
        .collect();
    format!("…{tail}")
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

/// Invoke `ID2D1RenderTarget::CreateSolidColorBrush(color, NULL, &brush)` directly through
/// its fixed COM vtable slot (index 8), avoiding a `Foundation_Numerics` Cargo feature
/// dependency when `brushProperties` is `NULL`.
unsafe fn create_solid_color_brush(
    rt: &ID2D1DCRenderTarget,
    color: &D2D1_COLOR_F,
) -> windows_core::Result<ID2D1SolidColorBrush> {
    type CreateSolidColorBrushFn = unsafe extern "system" fn(
        this: *mut core::ffi::c_void,
        color: *const D2D1_COLOR_F,
        brush_properties: *const core::ffi::c_void,
        solid_color_brush: *mut *mut core::ffi::c_void,
    ) -> HRESULT;

    unsafe {
        let this = rt.as_raw();
        let vtbl = *(this as *const *const usize);
        let func: CreateSolidColorBrushFn = std::mem::transmute(*vtbl.add(8));
        let mut out: *mut core::ffi::c_void = ptr::null_mut();
        func(this, color, ptr::null(), &mut out).and_then(|| Type::from_abi(out))
    }
}
