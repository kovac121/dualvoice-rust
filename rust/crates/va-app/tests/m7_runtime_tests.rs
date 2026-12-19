//! M7.1 game-state zero key-steal runtime tests (foreground game / Steam Big Picture).

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use serde_json::Value;
use va_app::config::AppRuntimeConfig;
use va_app::runtime::{RuntimeDeps, RuntimeHandle};
use va_app::ui_state::{AppCommand, AssistantMode, DashboardSnapshot, IslandViewState, UiUpdate};
use va_core::contracts::{
    AppEntry, AsrBackend, AsrResult, CoreError, IndexSnapshot, SystemController, TtsBackend,
    VerifyState, WindowInfo,
};
use va_core::plugins::{PluginRouter, load_plugin};
use va_gamepad::GamepadEvent;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap()
}

fn unique_temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let base = option_env!("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp"));
    let dir = base.join(format!(
        "va_app_m7_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[derive(Default)]
struct FakeSystem {
    launched: Mutex<Vec<Vec<String>>>,
    shutdowns: Mutex<Vec<u64>>,
    foreground: Mutex<WindowInfo>,
}

impl SystemController for FakeSystem {
    fn launch(&self, argv: &[String]) -> bool {
        self.launched.lock().unwrap().push(argv.to_vec());
        true
    }
    fn activate(&self, _target: &AppEntry) -> bool {
        true
    }
    fn volume(&self, _delta: i32) -> bool {
        true
    }
    fn media(&self, _action: &str) -> bool {
        true
    }
    fn schedule_shutdown(&self, delay_secs: u64) -> bool {
        self.shutdowns.lock().unwrap().push(delay_secs);
        true
    }
    fn foreground_window(&self) -> WindowInfo {
        self.foreground.lock().unwrap().clone()
    }
    fn verify(
        &self,
        _tool: &str,
        _target: Option<&AppEntry>,
        _slots: &BTreeMap<String, Value>,
    ) -> VerifyState {
        VerifyState::Verified
    }
}

struct FakeAsr;
impl AsrBackend for FakeAsr {
    fn model_name(&self) -> &str {
        "fake-asr"
    }
    fn finalize(&self, _pcm: &[u8]) -> Result<AsrResult, CoreError> {
        Ok(AsrResult::new("", "fake-asr", "fake", 1.0))
    }
}

struct FakeTts;
impl TtsBackend for FakeTts {
    fn synth(&self, _text: &str) -> Result<Vec<u8>, CoreError> {
        Ok(b"RIFF____WAVE".to_vec())
    }
}

fn wait_for<F>(rx: &Receiver<UiUpdate>, timeout: Duration, mut pred: F) -> Vec<UiUpdate>
where
    F: FnMut(&UiUpdate) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut collected = Vec::new();
    while Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(ev) => {
                let hit = pred(&ev);
                collected.push(ev);
                if hit {
                    return collected;
                }
            }
            Err(_) => continue,
        }
    }
    panic!("timed out waiting for expected UiUpdate");
}

fn latest_dashboard(updates: &[UiUpdate]) -> Option<&DashboardSnapshot> {
    updates.iter().rev().find_map(|u| match u {
        UiUpdate::Dashboard(d) => Some(d.as_ref()),
        _ => None,
    })
}

fn latest_island(updates: &[UiUpdate]) -> Option<&IslandViewState> {
    updates.iter().rev().find_map(|u| match u {
        UiUpdate::Island(i) => Some(i),
        _ => None,
    })
}

fn game_window() -> WindowInfo {
    WindowInfo {
        hwnd: 99_001,
        pid: 8888,
        exe_name: "eldenring.exe".into(),
        exe_path: r"C:\Games\EldenRing\eldenring.exe".into(),
        title: "ELDEN RING".into(),
        class_name: "UnrealWindow".into(),
        is_fullscreen: true,
        is_elevated: Some(false),
    }
}

fn desktop_window() -> WindowInfo {
    WindowInfo {
        hwnd: 100,
        pid: 100,
        exe_name: "explorer.exe".into(),
        exe_path: r"C:\Windows\explorer.exe".into(),
        title: "Desktop".into(),
        class_name: "Progman".into(),
        is_fullscreen: false,
        is_elevated: Some(false),
    }
}

#[test]
fn game_foreground_disables_raw_nav_and_high_risk_cross_confirm() {
    let tmp_local = unique_temp_dir("game_zero_steal");
    let cfg = AppRuntimeConfig::load_from_path_with_local_app_data(
        &repo_root().join("configs/execute.json"),
        &tmp_local,
    )
    .expect("load config");
    let system = Arc::new(FakeSystem::default());
    *system.foreground.lock().unwrap() = game_window();

    let core = load_plugin(&repo_root().join("plugins/core_system")).unwrap();
    let router = Arc::new(PluginRouter::new(vec![core]));

    let mut app_a = AppEntry::new(
        "chrome_beta",
        "Chrome Beta",
        vec![r"C:\Apps\ChromeBeta\chrome.exe".into()],
    );
    app_a.aliases = vec!["浏览器甲".into()];
    let mut app_b = AppEntry::new(
        "chrome_canary",
        "Chrome Canary",
        vec![r"C:\Apps\ChromeCanary\chrome.exe".into()],
    );
    app_b.aliases = vec!["浏览器乙".into()];

    let (mut runtime, ui_rx) = RuntimeHandle::start_with_deps(RuntimeDeps {
        config: cfg.clone(),
        wake_ui: None,
        system: Some(system.clone()),
        asr: Some(Arc::new(FakeAsr)),
        streaming_asr: None,
        tts: Some(Arc::new(FakeTts)),
        initial_snapshot: Some(IndexSnapshot::new(vec![app_a, app_b])),
        plugin_router: Some(router),
        discovery_port: None,
        enable_hardware: false,
        on_barge_in: None,
    });

    let _ = wait_for(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.mode == AssistantMode::Idle),
    );

    // High-risk confirmation opens while game is foreground.
    assert!(runtime.send(AppCommand::SubmitText("10分钟后关机".into())));
    let confirm_updates = wait_for(&ui_rx, Duration::from_secs(5), |u| {
        matches!(
            u,
            UiUpdate::Dashboard(d)
                if d.mode == AssistantMode::Confirm && d.confirm_token.is_some()
        )
    });
    assert!(latest_dashboard(&confirm_updates).is_some());

    // Bare Cross (`NavConfirm`) must NEVER approve high-risk confirm in game state.
    runtime
        .gamepad_sender()
        .send(GamepadEvent::NavConfirm)
        .unwrap();
    runtime
        .gamepad_sender()
        .send(GamepadEvent::NavRemember)
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert!(
        system.shutdowns.lock().unwrap().is_empty(),
        "game-state bare Cross must not confirm high-risk action"
    );

    // Game-state confirmation must complete through the voice loop on the same window.
    assert!(runtime.send(AppCommand::SubmitText("确认".into())));
    let done = wait_for(&ui_rx, Duration::from_secs(5), |u| {
        matches!(
            u,
            UiUpdate::Dashboard(d) if d.confirm_token.is_none() && d.last_result_status == "ok"
        )
    });
    assert!(latest_dashboard(&done).is_some());
    assert_eq!(*system.shutdowns.lock().unwrap(), vec![600]);

    // Candidate navigation: in game state D-Pad/Remember are ignored, outside game they work.
    *system.foreground.lock().unwrap() = game_window();
    assert!(runtime.send(AppCommand::SubmitText("打开浏览器".into())));
    let choice_updates = wait_for(&ui_rx, Duration::from_secs(5), |u| {
        matches!(
            u,
            UiUpdate::Dashboard(d)
                if d.mode == AssistantMode::Confirm && d.choice_token.is_some()
        )
    });
    let before_launch = system.launched.lock().unwrap().len();
    assert!(latest_dashboard(&choice_updates).is_some());

    runtime
        .gamepad_sender()
        .send(GamepadEvent::NavDown)
        .unwrap();
    runtime
        .gamepad_sender()
        .send(GamepadEvent::NavRemember)
        .unwrap();
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(system.launched.lock().unwrap().len(), before_launch);

    *system.foreground.lock().unwrap() = desktop_window();
    runtime
        .gamepad_sender()
        .send(GamepadEvent::NavDown)
        .unwrap();
    let nav_updates = wait_for(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Island(i) if i.selected_index == 1),
    );
    assert_eq!(latest_island(&nav_updates).unwrap().selected_index, 1);

    runtime
        .gamepad_sender()
        .send(GamepadEvent::NavRemember)
        .unwrap();
    let chosen = wait_for(&ui_rx, Duration::from_secs(5), |u| {
        matches!(
            u,
            UiUpdate::Dashboard(d) if d.choice_token.is_none() && d.last_result_status == "ok"
        )
    });
    assert!(latest_dashboard(&chosen).is_some());
    assert_eq!(system.launched.lock().unwrap().len(), before_launch + 1);

    runtime.shutdown();
    let _ = fs::remove_dir_all(&tmp_local);
}
