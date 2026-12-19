//! Unit & Win32 integration tests for `va_app::tray` and `va_app::island`.

use crossbeam_channel::bounded;
use va_app::island::{
    DynamicIslandWindow, compute_island_corner_radius, compute_island_dimensions,
    compute_island_geometry, compute_waveform_bars,
};
use va_app::tray::{
    TrayAction, TrayController, build_tray_menu_items, create_tray_hicon, tray_action_to_command,
};
use va_app::ui_state::{
    AppCommand, AssistantMode, DashboardPage, IslandPosition, IslandViewState, TrayStatus,
};
use va_core::app_names::CandidateChoice;
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GWL_EXSTYLE, GetForegroundWindow, GetWindowLongPtrW, MA_NOACTIVATE, SendMessageW,
    WM_MOUSEACTIVATE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
};

fn sample_choice(name: &str, location: &str) -> CandidateChoice {
    CandidateChoice {
        identity: format!("id_{name}"),
        key: name.to_lowercase(),
        name: name.to_string(),
        score: 92.5,
        exact: false,
        matched: name.to_string(),
        basis: "name".to_string(),
        source: "start_menu".to_string(),
        location: location.to_string(),
    }
}

#[test]
fn tray_menu_items_reflect_live_state() {
    // Hidden window, idle, wake unavailable, island enabled
    let hidden_idle = TrayStatus {
        mode: AssistantMode::Idle,
        tooltip: "离线语音助手".to_string(),
        window_visible: false,
        recording: false,
        wake_available: false,
        wake_enabled: false,
        island_enabled: true,
    };
    let items = build_tray_menu_items(&hidden_idle);
    assert_eq!(items[0].action, TrayAction::ToggleWindow);
    assert_eq!(items[0].label, "打开主界面");
    assert!(items[0].default);
    assert_eq!(items[1].action, TrayAction::ToggleVoice);
    assert_eq!(items[1].label, "开始说话");
    assert!(!items.iter().any(|i| i.action == TrayAction::ToggleWake));
    let island = items
        .iter()
        .find(|i| i.action == TrayAction::ToggleIsland)
        .expect("island toggle present");
    assert_eq!(island.label, "灵动岛浮窗");
    assert!(island.checked);
    assert_eq!(items.iter().filter(|i| i.separator).count(), 2);
    assert_eq!(items.last().unwrap().action, TrayAction::Quit);
    assert_eq!(items.last().unwrap().label, "退出");

    // Visible window, recording, wake available & enabled, island disabled
    let visible_rec = TrayStatus {
        mode: AssistantMode::Recording,
        tooltip: "聆听中".to_string(),
        window_visible: true,
        recording: true,
        wake_available: true,
        wake_enabled: true,
        island_enabled: false,
    };
    let items2 = build_tray_menu_items(&visible_rec);
    assert_eq!(items2[0].label, "隐藏主界面");
    assert!(items2[0].default);
    assert_eq!(items2[1].label, "停止录音");
    let wake = items2
        .iter()
        .find(|i| i.action == TrayAction::ToggleWake)
        .expect("wake toggle present when available");
    assert_eq!(wake.label, "语音唤醒监听");
    assert!(wake.checked);
    let island2 = items2
        .iter()
        .find(|i| i.action == TrayAction::ToggleIsland)
        .expect("island toggle present");
    assert!(!island2.checked);

    // Every non-separator menu item must have a unique non-zero ID
    let mut ids: Vec<u16> = items2
        .iter()
        .filter(|i| !i.separator)
        .map(|i| i.id)
        .collect();
    assert!(ids.iter().all(|&id| id > 0));
    let count = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), count);

    // Command mapping verification
    assert_eq!(
        tray_action_to_command(TrayAction::ToggleWindow, &visible_rec),
        Some(AppCommand::ToggleDashboard)
    );
    assert_eq!(
        tray_action_to_command(TrayAction::ToggleWake, &visible_rec),
        Some(AppCommand::SetWakeEnabled(false))
    );
    assert_eq!(
        tray_action_to_command(TrayAction::ToggleIsland, &visible_rec),
        Some(AppCommand::SetIslandEnabled(true))
    );
    assert_eq!(
        tray_action_to_command(TrayAction::OpenConsole, &visible_rec),
        Some(AppCommand::OpenDashboard(DashboardPage::Console))
    );
    assert_eq!(
        tray_action_to_command(TrayAction::OpenLibrary, &visible_rec),
        Some(AppCommand::OpenDashboard(DashboardPage::AppsAndAliases))
    );
    assert_eq!(
        tray_action_to_command(TrayAction::OpenHistory, &visible_rec),
        Some(AppCommand::OpenDashboard(DashboardPage::History))
    );
    assert_eq!(
        tray_action_to_command(TrayAction::OpenSettings, &visible_rec),
        Some(AppCommand::OpenDashboard(
            DashboardPage::SettingsAndDiagnostics
        ))
    );
    assert_eq!(
        tray_action_to_command(TrayAction::Quit, &visible_rec),
        Some(AppCommand::Quit)
    );
    assert_eq!(
        tray_action_to_command(TrayAction::Separator, &visible_rec),
        None
    );
}

#[test]
fn island_geometry_center_top_and_clamping() {
    // 1920x1080 center vs top
    let (cx, cy, cw, ch) = compute_island_geometry(1920, 1080, 388, 64, IslandPosition::Center);
    assert_eq!((cw, ch), (388, 64));
    assert_eq!(cx, (1920 - 388) / 2);
    assert_eq!(cy, (1080.0 * 0.18) as i32);

    let (tx, ty, tw, th) = compute_island_geometry(1920, 1080, 388, 64, IslandPosition::Top);
    assert_eq!((tx, ty, tw, th), ((1920 - 388) / 2, 18, 388, 64));

    // 2560x1440 center vs top
    let (qcx, qcy, qcw, qch) =
        compute_island_geometry(2560, 1440, 446, 260, IslandPosition::Center);
    assert_eq!((qcw, qch), (446, 260));
    assert_eq!(qcx, (2560 - 446) / 2);
    assert_eq!(qcy, (1440.0 * 0.18) as i32);

    let (qtx, qty, qtw, qth) = compute_island_geometry(2560, 1440, 446, 260, IslandPosition::Top);
    assert_eq!((qtx, qty, qtw, qth), ((2560 - 446) / 2, 18, 446, 260));

    // Clamping on tiny screen and oversized dimensions
    let (sx, sy, sw, sh) = compute_island_geometry(320, 200, 999, 999, IslandPosition::Center);
    assert_eq!(sw, 320 - 24);
    assert_eq!(sh, 200 - 40);
    assert!(sx >= 12);
    assert!(sy >= 12);
    assert!(sy + sh <= 200 - 24 || sy == 12);

    // Undersized clamping
    let (_, _, min_w, min_h) = compute_island_geometry(1920, 1080, 50, 10, IslandPosition::Top);
    assert_eq!((min_w, min_h), (240, 48));
}

#[test]
fn island_corner_radius_dimensions_and_waveform() {
    // Full semicircle pill for compact height <= 90
    let r_compact = compute_island_corner_radius(388, 64, false, 1.0);
    assert!((r_compact - 31.0).abs() < 0.01);

    // Generous rounded card radius when expanded
    let r_expanded = compute_island_corner_radius(446, 260, true, 1.0);
    assert!((r_expanded - 26.0).abs() < 0.01);

    // Scaled expanded radius at 1.5x DPI
    let r_expanded_hidpi = compute_island_corner_radius(669, 390, true, 1.5);
    assert!((r_expanded_hidpi - 39.0).abs() < 0.01);

    // Dimensions: compact < choices & compact < confirm
    let compact_state = IslandViewState {
        visible: true,
        mode: AssistantMode::Recording,
        badge: "聆听中".to_string(),
        primary_text: "打开网易云".to_string(),
        ..Default::default()
    };
    let (cw, ch) = compute_island_dimensions(&compact_state, 1.0);
    assert_eq!(cw, 388);
    assert!((58..=80).contains(&ch));

    let choices_state = IslandViewState {
        visible: true,
        mode: AssistantMode::Idle,
        badge: "需选择应用".to_string(),
        primary_text: "找到多个匹配应用".to_string(),
        choices: vec![
            sample_choice("网易云音乐", r"C:\Program Files\Netease\CloudMusic"),
            sample_choice("网易邮箱大师", r"C:\Program Files\Netease\MailMaster"),
        ],
        choice_token: Some("tok-1".to_string()),
        ..Default::default()
    };
    let (chw, chh) = compute_island_dimensions(&choices_state, 1.0);
    assert!(chw > cw);
    assert!(chh > ch + 100);

    let confirm_state = IslandViewState {
        visible: true,
        mode: AssistantMode::Confirm,
        badge: "待确认".to_string(),
        primary_text: "危险操作需要确认".to_string(),
        confirm_prompt: "即将关闭 Steam 与当前游戏，请确认是否继续？".to_string(),
        confirm_token: Some("tok-confirm".to_string()),
        ..Default::default()
    };
    let (cfw, cfh) = compute_island_dimensions(&confirm_state, 1.0);
    assert!(cfw > cw);
    assert!(cfh > ch + 90);

    // Waveform bars
    assert!(compute_waveform_bars(0.5, 0.0, 0).is_empty());
    let quiet = compute_waveform_bars(0.0, 0.2, 5);
    let loud = compute_waveform_bars(0.95, 0.2, 5);
    let shifted = compute_waveform_bars(0.95, 1.5, 5);
    assert_eq!(quiet.len(), 5);
    assert_eq!(loud.len(), 5);
    assert!(quiet.iter().all(|&v| (0.15..=1.0).contains(&v)));
    assert!(loud.iter().all(|&v| (0.15..=1.0).contains(&v)));
    let quiet_avg: f32 = quiet.iter().sum::<f32>() / 5.0;
    let loud_avg: f32 = loud.iter().sum::<f32>() / 5.0;
    assert!(
        loud_avg > quiet_avg,
        "loud waveform ({loud_avg}) should exceed quiet ({quiet_avg})"
    );
    assert_ne!(loud, shifted, "waveform should animate as phase advances");
}

#[test]
fn create_tray_hicon_produces_valid_icon_and_cleans_up() {
    for &(rgb, size) in &[
        (AssistantMode::Idle.accent_rgb(), 32),
        (AssistantMode::Recording.accent_rgb(), 32),
        (AssistantMode::WakeListening.accent_rgb(), 48),
        (AssistantMode::Playing.accent_rgb(), 16),
    ] {
        let hicon = create_tray_hicon(rgb, size);
        assert!(
            !hicon.is_invalid(),
            "create_tray_hicon({rgb:#08X}, {size}) returned invalid HICON"
        );
        unsafe {
            DestroyIcon(hicon).expect("DestroyIcon should succeed");
        }
    }
}

#[test]
fn tray_controller_lifecycle_and_updates() {
    let (tx, _rx) = bounded(16);
    let mut status = TrayStatus {
        mode: AssistantMode::Idle,
        tooltip: "离线语音助手 · 就绪".to_string(),
        window_visible: false,
        recording: false,
        wake_available: true,
        wake_enabled: false,
        island_enabled: true,
    };
    let mut tray = TrayController::new(status.clone(), tx).expect("TrayController::new");
    assert!(!tray.hwnd().is_invalid());
    assert!(tray.post_wake());

    // Update mode accent & tooltip
    status.mode = AssistantMode::Recording;
    status.recording = true;
    status.tooltip = "离线语音助手 · 聆听中".to_string();
    tray.update(&status);
    assert_eq!(tray.status().mode, AssistantMode::Recording);
    assert_eq!(tray.status().tooltip, "离线语音助手 · 聆听中");

    drop(tray);
}

#[test]
fn dynamic_island_styles_offscreen_render_and_no_focus_steal() {
    let fg_before = unsafe { GetForegroundWindow() };

    let (tx, _rx) = bounded(16);
    let mut island = DynamicIslandWindow::new(tx).expect("DynamicIslandWindow::new");
    let hwnd = island.hwnd();
    assert!(!hwnd.is_invalid());
    assert!(!island.is_visible());
    assert!(!island.is_animating());

    // Verify all 4 critical extended window styles from AGENTS.md §5.5
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32;
    let required = WS_EX_LAYERED.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0;
    assert_eq!(
        ex_style & required,
        required,
        "missing required HUD ex-styles: got {ex_style:#010X}, required {required:#010X}"
    );

    // Verify WM_MOUSEACTIVATE strictly returns MA_NOACTIVATE (3)
    let ma_ret = unsafe { SendMessageW(hwnd, WM_MOUSEACTIVATE, WPARAM(0), LPARAM(0)) };
    assert_eq!(ma_ret.0, MA_NOACTIVATE as isize);

    // 1. Compact recording state (offscreen Direct2D + DirectWrite render)
    let compact = IslandViewState {
        visible: true,
        mode: AssistantMode::Recording,
        badge: "聆听中".to_string(),
        accent_rgb: AssistantMode::Recording.accent_rgb(),
        primary_text: "打开英雄联盟".to_string(),
        secondary_text: "实时识别".to_string(),
        level: 0.72,
        position: IslandPosition::Center,
        ..Default::default()
    };
    let (cw, ch) = island
        .render_offscreen(&compact)
        .expect("offscreen render compact");
    assert!(cw >= 240 && ch >= 48);
    assert!(!island.is_visible(), "render_offscreen must stay hidden");

    // 2. Expanded candidate choices state with gamepad connected
    let choices = IslandViewState {
        visible: true,
        mode: AssistantMode::Idle,
        badge: "请选择".to_string(),
        accent_rgb: AssistantMode::Idle.accent_rgb(),
        primary_text: "找到 3 个相似应用".to_string(),
        choices: vec![
            sample_choice("Steam", r"C:\Program Files (x86)\Steam\steam.exe"),
            sample_choice("SteamVR", r"D:\Games\SteamLibrary\SteamVR"),
            sample_choice("Steam Link", ""),
        ],
        choice_token: Some("choice-42".to_string()),
        selected_index: 1,
        gamepad_connected: true,
        position: IslandPosition::Center,
        ..Default::default()
    };
    let (chw, chh) = island
        .render_offscreen(&choices)
        .expect("offscreen render choices");
    assert!(chw >= cw && chh > ch);

    // 3. Expanded high-risk confirmation state
    let confirm = IslandViewState {
        visible: true,
        mode: AssistantMode::Confirm,
        badge: "待确认".to_string(),
        accent_rgb: AssistantMode::Confirm.accent_rgb(),
        primary_text: "确认执行高危操作".to_string(),
        confirm_prompt: "确定要关闭当前全屏游戏进程吗？".to_string(),
        confirm_token: Some("confirm-7".to_string()),
        selected_index: 0,
        gamepad_connected: false,
        position: IslandPosition::Top,
        ..Default::default()
    };
    let (cfw, cfh) = island
        .render_offscreen(&confirm)
        .expect("offscreen render confirm");
    assert!(cfw >= cw && cfh > ch);

    // 4. Interruptible TTS playing state
    let playing = IslandViewState {
        visible: true,
        mode: AssistantMode::Playing,
        badge: "语音回执".to_string(),
        accent_rgb: AssistantMode::Playing.accent_rgb(),
        primary_text: "已为你打开 Steam 大屏模式".to_string(),
        level: 0.45,
        interruptible: true,
        position: IslandPosition::Center,
        ..Default::default()
    };
    let (pw, ph) = island
        .render_offscreen(&playing)
        .expect("offscreen render playing");
    assert!(pw >= 240 && ph > ch);

    // Verify foreground window was never stolen
    let fg_after_offscreen = unsafe { GetForegroundWindow() };
    assert_eq!(fg_before, fg_after_offscreen);
    assert_ne!(fg_after_offscreen, hwnd);

    // Advance animation safely while hidden (stays hidden, timer stays off)
    island.tick_animation();
    assert!(!island.is_animating());

    // Hide explicitly and drop cleanly
    island.set_state(IslandViewState {
        visible: false,
        ..Default::default()
    });
    assert!(!island.is_visible());
    assert!(!island.is_animating());
    drop(island);
}
