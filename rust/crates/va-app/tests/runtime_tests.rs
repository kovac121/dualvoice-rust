//! Integration tests for `va-app::config` and `va-app::runtime` (multi-threaded orchestrator).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use serde_json::Value;
use va_app::config::{
    AppRuntimeConfig, GAMEPAD_MODE_BT_MIC_BRIDGE, GAMEPAD_MODE_READONLY_HID, SYSTEM_DEFAULT_INPUT,
    UserPreferences, current_process_working_set_mb, load_preferences, locate_default_config,
    resolve_resource_root, save_preferences,
};
use va_app::runtime::{RuntimeDeps, RuntimeHandle, StreamingAsrPort, StreamingSessionPort};
use va_app::ui_state::{
    AppCommand, AssistantMode, DashboardSnapshot, IslandPosition, IslandViewState, TrayStatus,
    UiUpdate,
};
use va_core::contracts::{
    AppEntry, AsrBackend, AsrResult, CoreError, IndexSnapshot, SystemController, TtsBackend,
    VerifyState, WindowInfo,
};
use va_core::plugins::PluginRouter;
use va_core::profile::LocalProfile;
use va_gamepad::GamepadEvent;
use va_plugin_steam::{
    StaticSteamLocator, SteamGame, SteamRegistryInfo, load_plugins_with_steam_locator,
};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("workspace parent repo root exists")
}

fn execute_config_path() -> PathBuf {
    repo_root().join("configs").join("execute.json")
}

fn unique_temp_dir(label: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let base = option_env!("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp"));
    let dir = base.join(format!(
        "va_app_runtime_test_{}_{}_{}",
        label,
        std::process::id(),
        n
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

// ============================================================================
// Deterministic Test Fakes
// ============================================================================

#[derive(Default)]
struct FakeSystemController {
    launched: Mutex<Vec<Vec<String>>>,
    volume_deltas: Mutex<Vec<i32>>,
    closed_hwnds: Mutex<Vec<u64>>,
    foreground: Mutex<WindowInfo>,
}

impl SystemController for FakeSystemController {
    fn launch(&self, argv: &[String]) -> bool {
        self.launched.lock().unwrap().push(argv.to_vec());
        true
    }

    fn activate(&self, _target: &AppEntry) -> bool {
        true
    }

    fn volume(&self, delta: i32) -> bool {
        self.volume_deltas.lock().unwrap().push(delta);
        true
    }

    fn media(&self, _action: &str) -> bool {
        true
    }

    fn foreground_window(&self) -> WindowInfo {
        self.foreground.lock().unwrap().clone()
    }

    fn close_window(&self, hwnd: u64) -> bool {
        self.closed_hwnds.lock().unwrap().push(hwnd);
        true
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

struct FakeAsrBackend {
    transcript: Mutex<String>,
}

impl FakeAsrBackend {
    fn new(text: &str) -> Self {
        Self {
            transcript: Mutex::new(text.to_string()),
        }
    }
}

impl AsrBackend for FakeAsrBackend {
    fn model_name(&self) -> &str {
        "fake-asr"
    }

    fn finalize(&self, _pcm: &[u8]) -> Result<AsrResult, CoreError> {
        let text = self.transcript.lock().unwrap().clone();
        Ok(AsrResult::new(text, "fake-asr", "fake", 5.0))
    }
}

struct FakeStreamingAsr {
    hotwords: Mutex<Vec<String>>,
}

impl FakeStreamingAsr {
    fn new() -> Self {
        Self {
            hotwords: Mutex::new(Vec::new()),
        }
    }
}

struct FakeStreamingSession;

impl StreamingSessionPort for FakeStreamingSession {
    fn accept_samples(&mut self, _samples: &[f32]) {}
    fn partial_text(&self) -> String {
        String::new()
    }
    fn finish(self: Box<Self>) -> AsrResult {
        AsrResult::new("", "fake-streaming", "streaming", 1.0)
    }
}

impl StreamingAsrPort for FakeStreamingAsr {
    fn start_stream(&self) -> Result<Box<dyn StreamingSessionPort>, CoreError> {
        Ok(Box::new(FakeStreamingSession))
    }

    fn set_hotwords(&self, hotwords: &[String]) -> usize {
        let mut guard = self.hotwords.lock().unwrap();
        *guard = hotwords.to_vec();
        guard.len()
    }
}

#[derive(Default)]
struct FakeTtsBackend {
    spoken: Mutex<Vec<String>>,
    prerendered: Mutex<Vec<String>>,
}

impl TtsBackend for FakeTtsBackend {
    fn prerender(&self, phrases: &[&str]) {
        let mut guard = self.prerendered.lock().unwrap();
        for &p in phrases {
            guard.push(p.to_string());
        }
    }

    fn synth(&self, text: &str) -> Result<Vec<u8>, CoreError> {
        self.spoken.lock().unwrap().push(text.to_string());
        // Return non-empty dummy WAV marker bytes.
        Ok(b"RIFF____WAVE".to_vec())
    }
}

/// Wait until a predicate matches a `UiUpdate` on `rx`, returning all collected updates up to it.
fn wait_for_update<F>(rx: &Receiver<UiUpdate>, timeout: Duration, mut pred: F) -> Vec<UiUpdate>
where
    F: FnMut(&UiUpdate) -> bool,
{
    let deadline = Instant::now() + timeout;
    let mut collected = Vec::new();
    while Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(rem.min(Duration::from_millis(50))) {
            Ok(ev) => {
                let matched = pred(&ev);
                collected.push(ev);
                if matched {
                    return collected;
                }
            }
            Err(_) => continue,
        }
    }
    panic!(
        "timed out waiting for expected UiUpdate; saw {} updates: {:?}",
        collected.len(),
        collected
    );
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

fn has_tray_mode(updates: &[UiUpdate], mode: AssistantMode) -> bool {
    updates
        .iter()
        .any(|u| matches!(u, UiUpdate::Tray(TrayStatus { mode: m, .. }) if *m == mode))
}

fn sample_apps_snapshot() -> IndexSnapshot {
    let mut app_a = AppEntry::new(
        "chrome_beta",
        "Chrome Beta",
        vec![r"C:\Apps\ChromeBeta\chrome.exe".into()],
    );
    app_a.aliases = vec!["谷歌测试版".into(), "浏览器甲".into()];

    let mut app_b = AppEntry::new(
        "chrome_canary",
        "Chrome Canary",
        vec![r"C:\Apps\ChromeCanary\chrome.exe".into()],
    );
    app_b.aliases = vec!["谷歌金丝雀".into(), "浏览器乙".into()];

    let mut notepad = AppEntry::new("notepad", "记事本", vec![r"C:\Windows\notepad.exe".into()]);
    notepad.aliases = vec!["Notepad".into()];

    IndexSnapshot::new(vec![app_a, app_b, notepad])
}

fn load_test_plugins(steam_locator: Arc<StaticSteamLocator>) -> Arc<PluginRouter> {
    let plugins_dir = repo_root().join("plugins");
    let plugins = load_plugins_with_steam_locator(&plugins_dir, steam_locator)
        .expect("load repo plugins with static steam locator");
    Arc::new(PluginRouter::new(plugins.into_values().collect()))
}

// ============================================================================
// Tests
// ============================================================================

#[test]
fn config_loads_execute_json_and_preferences_never_touch_aliases() {
    let cfg_path = execute_config_path();
    assert!(
        cfg_path.is_file(),
        "expected ../configs/execute.json at {}",
        cfg_path.display()
    );
    assert!(locate_default_config().is_some());

    let root = resolve_resource_root(&cfg_path);
    assert!(root.join("plugins").is_dir());

    let tmp_local = unique_temp_dir("cfg_prefs");
    let profile_dir = tmp_local.join("VoiceAssistant");
    fs::create_dir_all(&profile_dir).unwrap();

    // Seed a personal aliases.json with a sentinel entry (Iron Rule 5).
    let aliases_path = profile_dir.join("aliases.json");
    let sentinel_aliases = r#"{
  "schema_version": 1,
  "aliases": {
    "老铁记事本": "deadbeef1234567890"
  }
}"#;
    fs::write(&aliases_path, sentinel_aliases).unwrap();

    let mut cfg = AppRuntimeConfig::load_from_path_with_local_app_data(&cfg_path, &tmp_local)
        .expect("load execute.json");
    assert_eq!(cfg.mode, "execute");
    assert_eq!(cfg.asr_backend, "streaming_zipformer");
    assert_eq!(cfg.preferences.input_mode, SYSTEM_DEFAULT_INPUT);
    assert!(cfg.preferences.tts_enabled);
    assert!(!cfg.preferences.wake_enabled);
    assert!(cfg.preferences.island_enabled);
    assert_eq!(cfg.preferences.island_position, IslandPosition::Center);
    assert_eq!(cfg.preferences.gamepad_mode, GAMEPAD_MODE_READONLY_HID);
    assert!(cfg.wake_word.is_some());
    assert!(current_process_working_set_mb() > 0.0);

    // Mutate and round-trip preferences.json.
    cfg.preferences.tts_enabled = false;
    cfg.preferences.island_position = IslandPosition::Top;
    cfg.preferences.gamepad_mode = GAMEPAD_MODE_BT_MIC_BRIDGE.to_string();
    cfg.preferences.gamepad_binding = "L1 + R1".to_string();
    cfg.preferences.diagnostics_save_wav = true;
    cfg.save_preferences().expect("save preferences");

    let reloaded: UserPreferences =
        load_preferences(&cfg.preferences_path()).expect("reload preferences");
    assert_eq!(reloaded.input_mode, SYSTEM_DEFAULT_INPUT);
    assert!(!reloaded.tts_enabled);
    assert_eq!(reloaded.island_position, IslandPosition::Top);
    assert_eq!(reloaded.gamepad_mode, GAMEPAD_MODE_BT_MIC_BRIDGE);
    assert_eq!(reloaded.gamepad_binding, "l1+r1");
    assert!(reloaded.diagnostics_save_wav);

    // Direct save_preferences also keeps aliases.json byte-for-byte untouched!
    save_preferences(&cfg.preferences_path(), &reloaded).expect("re-save preferences");
    let aliases_after = fs::read_to_string(&aliases_path).expect("read aliases.json");
    assert_eq!(aliases_after, sentinel_aliases);

    let _ = fs::remove_dir_all(&tmp_local);
}

#[test]
fn runtime_full_lifecycle_volume_disambiguation_confirm_and_clean_shutdown() {
    let tmp_local = unique_temp_dir("full_lifecycle");
    let cfg =
        AppRuntimeConfig::load_from_path_with_local_app_data(&execute_config_path(), &tmp_local)
            .expect("load config");

    let system = Arc::new(FakeSystemController::default());
    let asr = Arc::new(FakeAsrBackend::new(""));
    let streaming = Arc::new(FakeStreamingAsr::new());
    let tts = Arc::new(FakeTtsBackend::default());
    let wake_hits = Arc::new(AtomicUsize::new(0));
    let barge_in_hits = Arc::new(AtomicUsize::new(0));

    // Prepare Steam locator with a running game so `"关闭当前游戏"` triggers high-risk `needs_confirm`.
    let fake_steam_dir = tmp_local.join("steam");
    let fake_steam_exe = fake_steam_dir.join("steam.exe");
    fs::create_dir_all(&fake_steam_dir).unwrap();
    fs::write(&fake_steam_exe, b"MZ").unwrap();
    let game_install_dir = fake_steam_dir
        .join("steamapps")
        .join("common")
        .join("BlackMythWukong");
    let game_exe_path = game_install_dir.join("b1-Win64-Shipping.exe");

    let steam_locator = Arc::new(StaticSteamLocator::new(SteamRegistryInfo {
        steam_path: Some(fake_steam_dir.clone()),
        steam_exe: Some(fake_steam_exe),
        running_appid: 2_358_720,
        big_picture_in_foreground: false,
        active_process_pid: 4242,
    }));
    steam_locator.set_games_override(Some(vec![SteamGame {
        appid: "2358720".into(),
        name: "Black Myth: Wukong".into(),
        installdir: "BlackMythWukong".into(),
        library_path: fake_steam_dir,
        install_path: game_install_dir,
        aliases: vec!["黑神话：悟空".into(), "黑神话".into()],
    }]));
    *system.foreground.lock().unwrap() = WindowInfo {
        hwnd: 99_001,
        pid: 8888,
        exe_name: "b1-Win64-Shipping.exe".into(),
        exe_path: game_exe_path.to_string_lossy().into_owned(),
        title: "Black Myth: Wukong".into(),
        class_name: "UnrealWindow".into(),
        is_fullscreen: true,
        is_elevated: Some(false),
    };

    let plugin_router = load_test_plugins(Arc::clone(&steam_locator));

    let wake_hits_cb = Arc::clone(&wake_hits);
    let barge_hits_cb = Arc::clone(&barge_in_hits);
    let (mut runtime, ui_rx) = RuntimeHandle::start_with_deps(RuntimeDeps {
        config: cfg.clone(),
        wake_ui: Some(Arc::new(move || {
            wake_hits_cb.fetch_add(1, Ordering::Relaxed);
        })),
        system: Some(system.clone()),
        asr: Some(asr),
        streaming_asr: Some(streaming.clone()),
        tts: Some(tts.clone()),
        initial_snapshot: Some(sample_apps_snapshot()),
        plugin_router: Some(plugin_router),
        discovery_port: None,
        enable_hardware: false,
        on_barge_in: Some(Arc::new(move || {
            barge_hits_cb.fetch_add(1, Ordering::Relaxed);
        })),
    });

    // 1) Boot -> Ready emits Booting Tray + Island, then Idle Tray + Island + Dashboard.
    let boot_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.mode == AssistantMode::Idle),
    );
    assert!(has_tray_mode(&boot_updates, AssistantMode::Booting));
    assert!(has_tray_mode(&boot_updates, AssistantMode::Idle));
    assert!(wake_hits.load(Ordering::Relaxed) >= 3);
    let ready_dash = latest_dashboard(&boot_updates).expect("ready dashboard");
    assert!(ready_dash.latency.cold_start_ms > 0.0);
    assert!(ready_dash.latency.memory_mb > 0.0);
    assert_eq!(ready_dash.apps.len(), 3);
    // Prerendered phrases were warmed up on TTS backend.
    assert!(
        tts.prerendered
            .lock()
            .unwrap()
            .iter()
            .any(|p| p == "操作已完成")
    );
    // Initial hotwords were pushed to streaming ASR.
    assert!(!streaming.hotwords.lock().unwrap().is_empty());

    // 2) SubmitText("音量调大两格") -> executes volume(+2), emits ok result & updates history/latency.
    assert!(runtime.send(AppCommand::SubmitText("音量调大两格".into())));
    let vol_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.last_result_status == "ok" && d.final_text.contains("音量")),
    );
    let vol_dash = latest_dashboard(&vol_updates).expect("volume dashboard");
    assert_eq!(*system.volume_deltas.lock().unwrap(), vec![2]);
    assert!(vol_dash.latency.total_ms >= 0.0);
    assert!(!vol_dash.history.is_empty());
    assert_eq!(vol_dash.history[0].status, "ok");

    // 3) Candidate disambiguation + Gamepad NavDown + NavRemember saves personal alias & emits spoken receipt.
    // Use a non-game desktop foreground so game-state zero-steal policy does not suppress D-Pad nav.
    *system.foreground.lock().unwrap() = WindowInfo {
        hwnd: 4444,
        pid: 100,
        exe_name: "explorer.exe".into(),
        exe_path: r"C:\Windows\explorer.exe".into(),
        title: "Desktop".into(),
        class_name: "Progman".into(),
        is_fullscreen: false,
        is_elevated: Some(false),
    };
    assert!(runtime.send(AppCommand::SubmitText("打开浏览器".into())));
    let choice_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.mode == AssistantMode::Confirm && d.choice_token.is_some()),
    );
    let choice_dash = latest_dashboard(&choice_updates).expect("choice dashboard");
    assert!(choice_dash.choices.len() >= 2);
    assert_eq!(choice_dash.selected_choice, 0);
    let second_choice_name = choice_dash.choices[1].name.clone();

    // Move selection down with D-Pad Down -> Island reflects selected_index == 1.
    runtime
        .gamepad_sender()
        .send(GamepadEvent::NavDown)
        .expect("send NavDown");
    let nav_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Island(i) if i.selected_index == 1),
    );
    assert_eq!(latest_island(&nav_updates).unwrap().selected_index, 1);

    // Press NavRemember -> launches chosen app, persists personal alias, and speaks confirmation receipt.
    let spoken_before = tts.spoken.lock().unwrap().len();
    runtime
        .gamepad_sender()
        .send(GamepadEvent::NavRemember)
        .expect("send NavRemember");
    let remember_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.choice_token.is_none() && d.last_result_status == "ok"),
    );
    let rem_dash = latest_dashboard(&remember_updates).expect("remember dashboard");
    assert!(
        rem_dash.last_result_message.contains("已记住称呼"),
        "expected spoken alias receipt, got: {}",
        rem_dash.last_result_message
    );
    {
        let spoken_now = tts.spoken.lock().unwrap();
        assert!(spoken_now.len() > spoken_before);
        assert!(spoken_now.last().unwrap().contains("已记住称呼"));
    }

    // Verify personal alias persisted in aliases.json AND reflected in live snapshot!
    let profile = LocalProfile::new(&cfg.profile_dir);
    let saved_aliases = profile.aliases().expect("read aliases.json");
    assert!(
        saved_aliases.contains_key("浏览器"),
        "expected '浏览器' in aliases.json, got: {:?}",
        saved_aliases
    );
    assert!(
        rem_dash
            .apps
            .iter()
            .any(|a| a.name == second_choice_name
                && a.personal_aliases.iter().any(|p| p == "浏览器"))
    );

    // 4) High-risk confirmation ("关闭当前游戏") + ConfirmAction { approved: false } cancels cleanly.
    assert!(runtime.send(AppCommand::SubmitText("关闭当前游戏".into())));
    let confirm_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.mode == AssistantMode::Confirm && d.confirm_token.is_some()),
    );
    let confirm_dash = latest_dashboard(&confirm_updates).expect("confirm dashboard");
    let token = confirm_dash
        .confirm_token
        .clone()
        .expect("confirm token present");
    assert!(confirm_dash.confirm_prompt.contains("确认关闭当前游戏"));

    assert!(runtime.send(AppCommand::ConfirmAction {
        token,
        approved: false,
    }));
    let cancel_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.confirm_token.is_none() && d.last_result_message.contains("已取消")),
    );
    assert!(latest_dashboard(&cancel_updates).is_some());
    assert!(
        system.closed_hwnds.lock().unwrap().is_empty(),
        "rejected high-risk confirmation must never close the game window"
    );

    // 5) SetInputRoute("system_default") preserves dynamic default mode & persists preferences.json.
    assert!(runtime.send(AppCommand::SetInputRoute("USB Microphone".into())));
    let _ = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.settings.input_mode == "USB Microphone"),
    );
    assert!(runtime.send(AppCommand::SetInputRoute(SYSTEM_DEFAULT_INPUT.into())));
    let route_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.settings.input_mode == SYSTEM_DEFAULT_INPUT),
    );
    assert_eq!(
        latest_dashboard(&route_updates)
            .unwrap()
            .settings
            .input_mode,
        SYSTEM_DEFAULT_INPUT
    );
    let persisted = load_preferences(&cfg.preferences_path()).expect("load preferences");
    assert_eq!(persisted.input_mode, SYSTEM_DEFAULT_INPUT);

    // 6) Verify barge-in fires immediately on StartVoice / PttStart.
    let barge_before = barge_in_hits.load(Ordering::Relaxed);
    assert!(runtime.send(AppCommand::StartVoice));
    let _ = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Island(i) if i.mode == AssistantMode::Recording),
    );
    assert!(barge_in_hits.load(Ordering::Relaxed) > barge_before);
    assert!(runtime.send(AppCommand::CancelVoice));
    let _ = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Tray(t) if t.mode == AssistantMode::Idle),
    );

    // 7) AddAlias & RemoveAlias commands update aliases.json and live apps cleanly.
    assert!(runtime.send(AppCommand::AddAlias {
        app_key: "notepad".into(),
        alias: "小本本".into(),
    }));
    let add_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.apps.iter().any(|a| a.key == "notepad" && a.personal_aliases.iter().any(|p| p == "小本本"))),
    );
    assert!(latest_dashboard(&add_updates).is_some());

    assert!(runtime.send(AppCommand::RemoveAlias {
        alias: "小本本".into(),
    }));
    let rm_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.apps.iter().any(|a| a.key == "notepad" && !a.personal_aliases.iter().any(|p| p == "小本本"))),
    );
    assert!(latest_dashboard(&rm_updates).is_some());

    // 8) Quit shuts down all threads cleanly with zero hang!
    assert!(runtime.send(AppCommand::Quit));
    let _ = wait_for_update(&ui_rx, Duration::from_secs(5), |u| {
        matches!(u, UiUpdate::Quit)
    });
    let shutdown_start = Instant::now();
    runtime.shutdown();
    assert!(
        shutdown_start.elapsed() < Duration::from_secs(2),
        "runtime shutdown must complete cleanly without hanging"
    );

    // Ensure temp artifacts exist and clean up.
    assert!(Path::new(&cfg.audit_path).is_file());
    let _ = fs::remove_dir_all(&tmp_local);
}

struct FakeDiscoveryPort {
    apps: Vec<AppEntry>,
}

impl va_core::contracts::DiscoveryPort for FakeDiscoveryPort {
    fn enumerate_apps(&self, source: &str) -> Result<Vec<AppEntry>, CoreError> {
        if source == "start_menu" {
            Ok(self.apps.clone())
        } else {
            Ok(Vec::new())
        }
    }
}

#[test]
fn runtime_background_discovery_replay_wav_and_export_history() {
    let tmp_local = unique_temp_dir("bg_discovery_replay");
    let profile_dir = tmp_local.join("VoiceAssistant");
    fs::create_dir_all(&profile_dir).unwrap();

    // Pre-seed aliases.json to confirm background discovery never overwrites it (Iron Rule 5).
    let aliases_path = profile_dir.join("aliases.json");
    let sentinel = r#"{
  "schema_version": 1,
  "aliases": {
    "我的剪辑": "0123456789abcdef"
  }
}"#;
    fs::write(&aliases_path, sentinel).unwrap();

    let cfg =
        AppRuntimeConfig::load_from_path_with_local_app_data(&execute_config_path(), &tmp_local)
            .expect("load config");

    let system = Arc::new(FakeSystemController::default());
    let asr = Arc::new(FakeAsrBackend::new("音量调小一格"));
    let streaming = Arc::new(FakeStreamingAsr::new());
    let tts = Arc::new(FakeTtsBackend::default());

    let mut discovered_app = AppEntry::new(
        "vscode",
        "Visual Studio Code",
        vec![r"C:\Apps\VSCode\Code.exe".into()],
    );
    discovered_app.source = "start_menu".into();
    let discovery = Arc::new(FakeDiscoveryPort {
        apps: vec![discovered_app],
    });

    let (mut runtime, ui_rx) = RuntimeHandle::start_with_deps(RuntimeDeps {
        config: cfg.clone(),
        wake_ui: None,
        system: Some(system.clone()),
        asr: Some(asr),
        streaming_asr: Some(streaming.clone()),
        tts: Some(tts),
        initial_snapshot: Some(IndexSnapshot::new(Vec::new())),
        plugin_router: None,
        discovery_port: Some(discovery),
        enable_hardware: false,
        on_barge_in: None,
    });

    // Background discovery automatically populates snapshot and pushes hotwords.
    let disc_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.apps.iter().any(|a| a.key == "vscode")),
    );
    assert!(latest_dashboard(&disc_updates).is_some());
    assert!(
        streaming
            .hotwords
            .lock()
            .unwrap()
            .iter()
            .any(|w| w == "Visual Studio Code")
    );
    assert_eq!(fs::read_to_string(&aliases_path).unwrap(), sentinel);

    // Create a non-silent 16 kHz mono WAV and replay via ReplayDiagnosticWav.
    let mut pcm = Vec::with_capacity(1600 * 2);
    for i in 0..1600 {
        let s = ((i as f32 * 0.2).sin() * 8000.0) as i16;
        pcm.extend_from_slice(&s.to_le_bytes());
    }
    let wav_bytes = va_audio_asr::pcm16_to_wav(&pcm, 16_000, 1);
    let wav_path = tmp_local.join("diag_test.wav");
    fs::write(&wav_path, wav_bytes).unwrap();

    assert!(runtime.send(AppCommand::ReplayDiagnosticWav(
        wav_path.to_string_lossy().into_owned()
    )));
    let replay_updates = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.last_result_status == "ok" && d.final_text.contains("音量")),
    );
    assert!(latest_dashboard(&replay_updates).is_some());
    assert_eq!(*system.volume_deltas.lock().unwrap(), vec![-1]);

    // ExportHistory writes JSON file cleanly.
    let export_path = tmp_local.join("history_export.json");
    assert!(runtime.send(AppCommand::ExportHistory(
        export_path.to_string_lossy().into_owned()
    )));
    let _ = wait_for_update(
        &ui_rx,
        Duration::from_secs(5),
        |u| matches!(u, UiUpdate::Dashboard(d) if d.status_line.contains("已导出历史记录")),
    );
    assert!(export_path.is_file());

    runtime.shutdown();
    let _ = fs::remove_dir_all(&tmp_local);
}
