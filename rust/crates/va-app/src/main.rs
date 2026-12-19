//! Desktop host: Win32 tray (< 100 ms), native Direct2D Dynamic Island HUD (zero focus steal),
//! lazy-loaded Slint 4-page Material Design 3 dashboard, and multi-threaded runtime.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use va_app::config::{AppRuntimeConfig, current_process_working_set_mb};
use va_app::dashboard::LazyDashboardHost;
use va_app::island::DynamicIslandWindow;
use va_app::runtime::{RuntimeHandle, WakeUiCallback};
use va_app::tray::{TrayController, WM_UI_WAKE, post_wake_hwnd};
use va_app::ui_state::{
    AppCommand, AssistantMode, DashboardPage, DashboardSnapshot, TrayStatus, UiUpdate,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, MSG, PostQuitMessage, SetTimer, TranslateMessage,
    WM_QUIT, WM_TIMER,
};

const SMOKE_TIMER_ID: usize = 0x5641_534D;

struct LaunchArgs {
    config_path: Option<PathBuf>,
    show_window: bool,
    smoke_ms: Option<u64>,
    show_help: bool,
}

fn parse_args() -> LaunchArgs {
    let mut out = LaunchArgs {
        config_path: None,
        show_window: false,
        smoke_ms: None,
        show_help: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" | "-c" => {
                if let Some(p) = args.next() {
                    out.config_path = Some(PathBuf::from(p));
                }
            }
            "--show-window" | "--window" => {
                out.show_window = true;
            }
            "--smoke-ms" => {
                if let Some(ms) = args.next().and_then(|s| s.parse::<u64>().ok()) {
                    out.smoke_ms = Some(ms.clamp(200, 30_000));
                }
            }
            "--help" | "-h" => {
                out.show_help = true;
            }
            _ => {}
        }
    }
    out
}

fn enable_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn load_config(path: Option<&PathBuf>) -> Result<AppRuntimeConfig, String> {
    match path {
        Some(p) => AppRuntimeConfig::load_from_path(p).map_err(|e| e.to_string()),
        None => AppRuntimeConfig::load_default().map_err(|e| e.to_string()),
    }
}

struct UiLoopState {
    tray: TrayController,
    island: DynamicIslandWindow,
    dashboard: LazyDashboardHost,
    latest_dashboard: DashboardSnapshot,
    cmd_tx: crossbeam_channel::Sender<AppCommand>,
    ready_ms: Option<f64>,
    boot_start: Instant,
}

impl UiLoopState {
    fn drain(&mut self, ui_rx: &Receiver<UiUpdate>) -> bool {
        let mut should_quit = false;
        while let Ok(update) = ui_rx.try_recv() {
            match update {
                UiUpdate::Tray(status) => {
                    if self.ready_ms.is_none()
                        && matches!(
                            status.mode,
                            AssistantMode::Idle | AssistantMode::WakeListening
                        )
                    {
                        self.ready_ms = Some(self.boot_start.elapsed().as_secs_f64() * 1000.0);
                    }
                    self.tray.update(&status);
                }
                UiUpdate::Island(state) => {
                    self.island.set_state(state);
                }
                UiUpdate::Dashboard(snap) => {
                    if self.ready_ms.is_none()
                        && matches!(
                            snap.mode,
                            AssistantMode::Idle | AssistantMode::WakeListening
                        )
                    {
                        self.ready_ms = Some(self.boot_start.elapsed().as_secs_f64() * 1000.0);
                    }
                    self.latest_dashboard = *snap;
                    self.dashboard.update_snapshot(&self.latest_dashboard);
                }
                UiUpdate::OpenDashboard(page) => {
                    let close_tx = self.cmd_tx.clone();
                    self.dashboard.open(
                        page,
                        self.latest_dashboard.clone(),
                        self.cmd_tx.clone(),
                        Box::new(move || {
                            let _ = close_tx.send(AppCommand::HideDashboard);
                        }),
                    );
                }
                UiUpdate::HideDashboard => {
                    self.dashboard.close();
                }
                UiUpdate::ToggleDashboard => {
                    if self.dashboard.is_open() {
                        self.dashboard.close();
                    } else {
                        let close_tx = self.cmd_tx.clone();
                        self.dashboard.open(
                            DashboardPage::Console,
                            self.latest_dashboard.clone(),
                            self.cmd_tx.clone(),
                            Box::new(move || {
                                let _ = close_tx.send(AppCommand::HideDashboard);
                            }),
                        );
                    }
                }
                UiUpdate::Quit => {
                    should_quit = true;
                }
            }
        }
        should_quit
    }
}

fn main() {
    let boot_start = Instant::now();
    enable_dpi_awareness();

    let args = parse_args();
    if args.show_help {
        println!(
            "voice-assistant — 本地离线低延迟 Windows 语音副驾\n\
             用法:\n\
               voice-assistant.exe [--config <path>] [--show-window] [--smoke-ms <ms>]\n\
             默认以系统托盘静默启动（零 Slint 内存开销），左键托盘图标按需打开 4 页控制台。"
        );
        return;
    }

    let config = match load_config(args.config_path.as_ref()) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("配置加载失败: {err}");
            std::process::exit(1);
        }
    };

    if va_os_win::current_process_is_low_integrity() {
        eprintln!(
            "[警告] 当前 voice-assistant 进程运行在 Windows 低完整性级别（Low Integrity），\
             通常是因为可执行文件继承了目录的低完整性标签（如 Codex 沙箱目录）。\
             这会导致子进程（如 Steam）无法写入注册表（提示“Steam 注册表路径当前不可写”）、\
             日志/索引无法保存、UIPI 拦截游戏窗口操作。请将程序打包/复制到普通目录，\
             或对目标 .exe 执行 `icacls <exe> /setintegritylevel Medium` 后重启。"
        );
    }

    let wake_hwnd = Arc::new(AtomicIsize::new(0));
    let wake_hwnd_cb = Arc::clone(&wake_hwnd);
    let wake_ui: WakeUiCallback = Arc::new(move || {
        let raw = wake_hwnd_cb.load(Ordering::Acquire);
        if raw != 0 {
            let _ = post_wake_hwnd(HWND(raw as *mut std::ffi::c_void));
        }
    });

    let initial_tray = TrayStatus {
        mode: AssistantMode::Booting,
        tooltip: "语音助手 · 正在启动".to_string(),
        window_visible: false,
        recording: false,
        wake_available: config.wake_available(),
        wake_enabled: config.preferences.wake_enabled,
        island_enabled: config.preferences.island_enabled,
    };

    let (mut runtime, ui_rx) = RuntimeHandle::start(config, Some(wake_ui));
    let cmd_tx = runtime.cmd_sender();

    let tray = match TrayController::new(initial_tray, cmd_tx.clone()) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("系统托盘初始化失败: {err}");
            runtime.shutdown();
            std::process::exit(1);
        }
    };
    let tray_ready_ms = boot_start.elapsed().as_secs_f64() * 1000.0;
    wake_hwnd.store(tray.hwnd().0 as isize, Ordering::Release);

    let island = match DynamicIslandWindow::new(cmd_tx.clone()) {
        Ok(w) => w,
        Err(err) => {
            eprintln!("灵动岛 HUD 初始化失败: {err}");
            runtime.shutdown();
            std::process::exit(1);
        }
    };

    let tray_hwnd = tray.hwnd();
    let mut ui = UiLoopState {
        tray,
        island,
        dashboard: LazyDashboardHost::new(),
        latest_dashboard: DashboardSnapshot::default(),
        cmd_tx: cmd_tx.clone(),
        ready_ms: None,
        boot_start,
    };

    if args.show_window {
        let _ = cmd_tx.send(AppCommand::OpenDashboard(DashboardPage::Console));
    }
    let _ = ui.tray.post_wake();

    let smoke_deadline = args
        .smoke_ms
        .map(|ms| boot_start + Duration::from_millis(ms));
    if smoke_deadline.is_some() {
        unsafe {
            let _ = SetTimer(tray_hwnd, SMOKE_TIMER_ID, 50, None);
        }
    }

    let mut msg = MSG::default();
    loop {
        if ui.drain(&ui_rx) {
            break;
        }

        if let Some(deadline) = smoke_deadline
            && (ui.ready_ms.is_some() || Instant::now() >= deadline)
        {
            let ws_mb = current_process_working_set_mb();
            println!(
                "{}",
                serde_json::json!({
                    "tray_ready_ms": (tray_ready_ms * 10.0).round() / 10.0,
                    "cold_start_ready_ms": ui.ready_ms.map(|v| (v * 10.0).round() / 10.0),
                    "working_set_mb": (ws_mb * 100.0).round() / 100.0,
                    "mode": format!("{:?}", ui.latest_dashboard.mode),
                    "dashboard_lazy_open": ui.dashboard.is_open(),
                    "apps_loaded": ui.latest_dashboard.apps.len(),
                })
            );
            break;
        }

        let ret = unsafe { GetMessageW(&mut msg, HWND::default(), 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        if msg.message == WM_QUIT {
            break;
        }
        if msg.message == WM_TIMER && msg.wParam.0 == SMOKE_TIMER_ID {
            // Wakeup tick for smoke-mode deadline check on next iteration.
            continue;
        }
        if msg.message == WM_UI_WAKE {
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if smoke_deadline.is_some() {
        unsafe {
            let _ = KillTimer(tray_hwnd, SMOKE_TIMER_ID);
        }
    }
    ui.dashboard.close();
    drop(ui);
    runtime.shutdown();
    unsafe {
        PostQuitMessage(0);
    }
}
