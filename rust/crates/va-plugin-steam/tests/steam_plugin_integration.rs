use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use va_core::contracts::{
    AppEntry, AsrBackend, AsrResult, ContextSnapshot, CoreError, IndexSnapshot, PluginAdapter,
    SystemController, TtsBackend, VerifyState, WindowInfo,
};
use va_core::executor::PluginExecutor;
use va_core::normalize::normalize;
use va_core::plugins::PluginRouter;
use va_core::session::TurnPipeline;
use va_plugin_steam::{
    NonSteamShortcut, StaticSteamLocator, SteamPluginAdapter, SteamRegistryInfo,
    enumerate_steam_app_entries, load_plugins_with_builtin_adapters,
    load_plugins_with_steam_locator, path_under, same_windows_path,
};

fn real_plugins_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("repo root")
        .join("plugins")
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let base = option_env!("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!(
        "va_steam_integ_{label}_{}_{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct FakeSystemState {
    window: WindowInfo,
    extra_windows: Vec<WindowInfo>,
    launched: Vec<Vec<String>>,
    keys_sent: Vec<(Vec<String>, bool)>,
    focused_hwnds: Vec<u64>,
    closed_hwnds: Vec<u64>,
    running_pids: BTreeSet<u32>,
    close_stops_pid: bool,
    descendant_window: Option<WindowInfo>,
}

struct FakeSystem {
    state: Mutex<FakeSystemState>,
}

impl FakeSystem {
    fn new(window: WindowInfo, extra_windows: Vec<WindowInfo>) -> Self {
        let mut running_pids = BTreeSet::new();
        if window.pid > 0 {
            running_pids.insert(window.pid);
        }
        for w in &extra_windows {
            if w.pid > 0 {
                running_pids.insert(w.pid);
            }
        }
        Self {
            state: Mutex::new(FakeSystemState {
                window,
                extra_windows,
                launched: Vec::new(),
                keys_sent: Vec::new(),
                focused_hwnds: Vec::new(),
                closed_hwnds: Vec::new(),
                running_pids,
                close_stops_pid: true,
                descendant_window: None,
            }),
        }
    }

    fn set_descendant_window(&self, window: WindowInfo) {
        let mut s = self.state.lock().unwrap();
        if window.pid > 0 {
            s.running_pids.insert(window.pid);
        }
        s.descendant_window = Some(window);
    }

    fn set_window(&self, window: WindowInfo) {
        let mut s = self.state.lock().unwrap();
        if window.pid > 0 {
            s.running_pids.insert(window.pid);
        }
        s.window = window;
    }

    fn set_close_stops_pid(&self, stops: bool) {
        self.state.lock().unwrap().close_stops_pid = stops;
    }

    fn launched(&self) -> Vec<Vec<String>> {
        self.state.lock().unwrap().launched.clone()
    }

    fn keys_sent(&self) -> Vec<(Vec<String>, bool)> {
        self.state.lock().unwrap().keys_sent.clone()
    }

    fn closed_hwnds(&self) -> Vec<u64> {
        self.state.lock().unwrap().closed_hwnds.clone()
    }
}

impl SystemController for FakeSystem {
    fn launch(&self, argv: &[String]) -> bool {
        self.state.lock().unwrap().launched.push(argv.to_vec());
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

    fn foreground_window(&self) -> WindowInfo {
        self.state.lock().unwrap().window.clone()
    }

    fn find_window_for_path(&self, target_path: &str) -> Option<WindowInfo> {
        let s = self.state.lock().unwrap();
        let target = Path::new(target_path);
        for w in std::iter::once(&s.window).chain(s.extra_windows.iter()) {
            if !w.exe_path.is_empty()
                && (path_under(&w.exe_path, target) || same_windows_path(&w.exe_path, target_path))
            {
                return Some(w.clone());
            }
        }
        None
    }

    fn find_game_window_for_path(&self, target_path: &str) -> Option<WindowInfo> {
        let s = self.state.lock().unwrap();
        if let Some(descendant) = &s.descendant_window {
            let target = Path::new(target_path);
            let has_root = std::iter::once(&s.window)
                .chain(s.extra_windows.iter())
                .any(|w| {
                    !w.exe_path.is_empty()
                        && (path_under(&w.exe_path, target)
                            || same_windows_path(&w.exe_path, target_path))
                });
            if has_root {
                return Some(descendant.clone());
            }
        }
        drop(s);
        self.find_window_for_path(target_path)
    }

    fn focus_window(&self, hwnd: u64) -> bool {
        self.state.lock().unwrap().focused_hwnds.push(hwnd);
        true
    }

    fn send_keys(&self, keys: &[String], scancode: bool) -> bool {
        self.state
            .lock()
            .unwrap()
            .keys_sent
            .push((keys.to_vec(), scancode));
        true
    }

    fn close_window(&self, hwnd: u64) -> bool {
        let mut s = self.state.lock().unwrap();
        s.closed_hwnds.push(hwnd);
        if s.close_stops_pid {
            let mut to_remove = Vec::new();
            if s.window.hwnd == hwnd {
                to_remove.push(s.window.pid);
            }
            for w in &s.extra_windows {
                if w.hwnd == hwnd {
                    to_remove.push(w.pid);
                }
            }
            for pid in to_remove {
                s.running_pids.remove(&pid);
            }
        }
        true
    }

    fn process_running(&self, pid: u32) -> bool {
        self.state.lock().unwrap().running_pids.contains(&pid)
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

struct FakeAsr {
    utterances: Mutex<VecDeque<String>>,
}

impl FakeAsr {
    fn new(utterances: &[&str]) -> Self {
        Self {
            utterances: Mutex::new(utterances.iter().map(|s| (*s).to_string()).collect()),
        }
    }

    fn push(&self, utterance: &str) {
        self.utterances
            .lock()
            .unwrap()
            .push_back(utterance.to_string());
    }
}

impl AsrBackend for FakeAsr {
    fn model_name(&self) -> &str {
        "fake-asr"
    }

    fn finalize(&self, _pcm: &[u8]) -> Result<AsrResult, CoreError> {
        let text = self
            .utterances
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default();
        Ok(AsrResult::new(text, "fake-asr", "offline", 5.0))
    }
}

struct FakeTts;

impl TtsBackend for FakeTts {
    fn synth(&self, _text: &str) -> Result<Vec<u8>, CoreError> {
        Ok(b"RIFFfake".to_vec())
    }
}

fn setup_temp_steam(root: &Path) -> (PathBuf, PathBuf, PathBuf, Arc<StaticSteamLocator>) {
    let steam_dir = root.join("Steam");
    let elden_dir = steam_dir.join("steamapps").join("common").join("EldenRing");
    let wukong_dir = steam_dir
        .join("steamapps")
        .join("common")
        .join("BlackMythWukong");
    fs::create_dir_all(&elden_dir).unwrap();
    fs::create_dir_all(&wukong_dir).unwrap();
    let steam_exe = steam_dir.join("steam.exe");
    fs::write(&steam_exe, b"MZ").unwrap();

    fs::write(
        steam_dir.join("steamapps").join("appmanifest_1245620.acf"),
        r#""AppState" { "appid" "1245620" "name" "ELDEN RING" "installdir" "EldenRing" }"#,
    )
    .unwrap();
    fs::write(
        steam_dir.join("steamapps").join("appmanifest_2358720.acf"),
        r#""AppState" { "appid" "2358720" "name" "黑神话：悟空" "installdir" "BlackMythWukong" }"#,
    )
    .unwrap();

    let locator = Arc::new(StaticSteamLocator::new(SteamRegistryInfo {
        steam_path: Some(steam_dir.clone()),
        steam_exe: Some(steam_exe.clone()),
        running_appid: 0,
        big_picture_in_foreground: false,
        active_process_pid: 4321,
    }));
    (steam_dir, steam_exe, elden_dir, locator)
}

#[test]
fn loads_real_plugins_with_builtin_adapters_and_passes_all_steam_tests_yaml_cases() {
    let plugins_dir = real_plugins_dir();
    let builtin = load_plugins_with_builtin_adapters(&plugins_dir).expect("load real plugins");
    assert!(builtin.contains_key("core_system"));
    assert!(builtin.contains_key("steam"));
    assert!(builtin["steam"].adapter.is_some());

    // Use an empty static locator so declarative context-only tests never depend on host Steam state.
    let empty_locator = Arc::new(StaticSteamLocator::default());
    let loaded =
        load_plugins_with_steam_locator(&plugins_dir, empty_locator).expect("load with locator");
    let router = PluginRouter::new(loaded.into_values().collect());
    assert!(
        router.check_conflicts(64).is_empty(),
        "real plugins must have zero routing conflicts"
    );

    // Verify plugins/steam/tests.yaml exists and every single case in it is tested below.
    let tests_yaml = fs::read_to_string(plugins_dir.join("steam").join("tests.yaml")).unwrap();

    struct Case<'a> {
        utterance: &'a str,
        exe_name: &'a str,
        title: &'a str,
        is_fullscreen: bool,
        tags: &'a [&'a str],
        facts: &'a [(&'a str, &'a str)],
        expect_plugin: Option<&'a str>,
        expect_action: Option<&'a str>,
        expect_confirm: Option<bool>,
        expect_prompt_contains: Option<&'a str>,
        expect_slot: Option<(&'a str, &'a str)>,
    }

    let cases = [
        Case {
            utterance: "帮我打开大屏模式",
            exe_name: "explorer.exe",
            title: "",
            is_fullscreen: false,
            tags: &["steam:installed"],
            facts: &[],
            expect_plugin: Some("steam"),
            expect_action: Some("open_big_picture"),
            expect_confirm: Some(false),
            expect_prompt_contains: None,
            expect_slot: None,
        },
        Case {
            utterance: "退出大屏模式",
            exe_name: "steamwebhelper.exe",
            title: "Steam 大屏模式",
            is_fullscreen: true,
            tags: &["steam:installed", "steam:big_picture"],
            facts: &[],
            expect_plugin: Some("steam"),
            expect_action: Some("exit_big_picture"),
            expect_confirm: Some(false),
            expect_prompt_contains: None,
            expect_slot: None,
        },
        Case {
            utterance: "返回",
            exe_name: "steamwebhelper.exe",
            title: "Steam 大屏模式",
            is_fullscreen: false,
            tags: &["steam:installed", "steam:big_picture"],
            facts: &[],
            expect_plugin: Some("steam"),
            expect_action: Some("nav_back"),
            expect_confirm: None,
            expect_prompt_contains: None,
            expect_slot: None,
        },
        Case {
            utterance: "返回",
            exe_name: "explorer.exe",
            title: "",
            is_fullscreen: false,
            tags: &["steam:installed"],
            facts: &[],
            expect_plugin: None,
            expect_action: None,
            expect_confirm: None,
            expect_prompt_contains: None,
            expect_slot: None,
        },
        Case {
            utterance: "玩一下艾尔登法环",
            exe_name: "explorer.exe",
            title: "",
            is_fullscreen: false,
            tags: &["steam:installed"],
            facts: &[],
            expect_plugin: Some("steam"),
            expect_action: Some("launch_game"),
            expect_confirm: None,
            expect_prompt_contains: None,
            expect_slot: Some(("app", "艾尔登法环")),
        },
        Case {
            utterance: "帮我截个图",
            exe_name: "eldenring.exe",
            title: "",
            is_fullscreen: true,
            tags: &["steam:installed", "steam:in_game"],
            facts: &[("steam.running_game", "ELDEN RING")],
            expect_plugin: Some("steam"),
            expect_action: Some("screenshot"),
            expect_confirm: Some(false),
            expect_prompt_contains: None,
            expect_slot: None,
        },
        Case {
            utterance: "帮我截个图",
            exe_name: "explorer.exe",
            title: "",
            is_fullscreen: false,
            tags: &["steam:installed"],
            facts: &[],
            expect_plugin: None,
            expect_action: None,
            expect_confirm: None,
            expect_prompt_contains: None,
            expect_slot: None,
        },
        Case {
            utterance: "关闭当前游戏",
            exe_name: "eldenring.exe",
            title: "",
            is_fullscreen: true,
            tags: &["steam:installed", "steam:in_game"],
            facts: &[("steam.running_game", "ELDEN RING")],
            expect_plugin: Some("steam"),
            expect_action: Some("close_game"),
            expect_confirm: Some(true),
            expect_prompt_contains: Some("ELDEN RING"),
            expect_slot: None,
        },
        Case {
            utterance: "关闭鲁特里一家死了",
            exe_name: "roottrees.exe",
            title: "",
            is_fullscreen: true,
            tags: &["steam:installed", "steam:in_game"],
            facts: &[
                ("steam.running_game", "鲁特里一家死了"),
                (
                    "steam.running_game_aliases",
                    "鲁特里一家死了|The Roottrees are Dead",
                ),
            ],
            expect_plugin: Some("steam"),
            expect_action: Some("close_game"),
            expect_confirm: Some(true),
            expect_prompt_contains: Some("鲁特里一家死了"),
            expect_slot: None,
        },
        Case {
            utterance: "关闭微信",
            exe_name: "roottrees.exe",
            title: "",
            is_fullscreen: true,
            tags: &["steam:installed", "steam:in_game"],
            facts: &[
                ("steam.running_game", "鲁特里一家死了"),
                (
                    "steam.running_game_aliases",
                    "鲁特里一家死了|The Roottrees are Dead",
                ),
            ],
            expect_plugin: None,
            expect_action: None,
            expect_confirm: None,
            expect_prompt_contains: None,
            expect_slot: None,
        },
        Case {
            utterance: "关闭游戏",
            exe_name: "explorer.exe",
            title: "",
            is_fullscreen: false,
            tags: &["steam:installed"],
            facts: &[],
            expect_plugin: None,
            expect_action: None,
            expect_confirm: None,
            expect_prompt_contains: None,
            expect_slot: None,
        },
    ];

    for case in &cases {
        assert!(
            tests_yaml.contains(case.utterance),
            "utterance '{}' should exist in plugins/steam/tests.yaml",
            case.utterance
        );
        let ctx = ContextSnapshot {
            window: WindowInfo {
                exe_name: case.exe_name.into(),
                title: case.title.into(),
                is_fullscreen: case.is_fullscreen,
                ..WindowInfo::default()
            },
            tags: case.tags.iter().map(|s| (*s).to_string()).collect(),
            facts: case
                .facts
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
        };
        let normalized = normalize(case.utterance);
        let matched = router.match_utterance(&normalized, &ctx);
        match (case.expect_plugin, case.expect_action) {
            (Some(exp_plug), Some(exp_act)) => {
                let m = matched.unwrap_or_else(|| {
                    panic!(
                        "expected {exp_plug}.{exp_act} for '{}' (norm='{}')",
                        case.utterance, normalized
                    )
                });
                assert_eq!(m.plugin_id, exp_plug, "utterance '{}'", case.utterance);
                assert_eq!(m.action_id, exp_act, "utterance '{}'", case.utterance);
                if let Some(exp_confirm) = case.expect_confirm {
                    assert_eq!(m.confirm, exp_confirm, "utterance '{}'", case.utterance);
                }
                if let Some(sub) = case.expect_prompt_contains {
                    assert!(
                        m.confirm_prompt.contains(sub),
                        "confirm_prompt '{}' did not contain '{sub}'",
                        m.confirm_prompt
                    );
                }
                if let Some((slot_k, slot_v)) = case.expect_slot {
                    assert_eq!(
                        m.slots.get(slot_k).and_then(Value::as_str),
                        Some(slot_v),
                        "utterance '{}'",
                        case.utterance
                    );
                }
            }
            _ => {
                assert!(
                    matched.is_none(),
                    "expected no match for '{}', got {:?}",
                    case.utterance,
                    matched
                );
            }
        }
    }
}

#[test]
fn steam_big_picture_nav_and_unified_game_launch_end_to_end() {
    let temp = TempDirGuard(unique_temp_dir("bp"));
    let (_, steam_exe, _, locator) = setup_temp_steam(&temp.0);

    let plugins =
        load_plugins_with_steam_locator(&real_plugins_dir(), locator.clone()).expect("plugins");
    let router = Arc::new(PluginRouter::new(plugins.into_values().collect()));

    let apps = enumerate_steam_app_entries(locator.as_ref());
    assert_eq!(apps.len(), 2);
    let snapshot = IndexSnapshot::new(apps);

    let system = Arc::new(FakeSystem::new(
        WindowInfo {
            hwnd: 10,
            pid: 100,
            exe_name: "explorer.exe".into(),
            title: "Desktop".into(),
            ..WindowInfo::default()
        },
        Vec::new(),
    ));
    let asr = Arc::new(FakeAsr::new(&[
        "帮我打开大屏模式",
        "打开黑神话悟空",
        "玩一下黑神话",
    ]));
    let tts = Arc::new(FakeTts);

    let mut pipe = TurnPipeline::new(
        asr.clone(),
        tts,
        system.clone(),
        move || snapshot.clone(),
        Some(router),
        None,
        || 100.0,
    );

    let r1 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(r1.status, "ok");
    assert_eq!(
        system.launched().last().unwrap(),
        &vec![
            steam_exe.to_string_lossy().into_owned(),
            "--".into(),
            "steam://open/bigpicture".into()
        ]
    );

    let r2 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(r2.status, "ok");
    assert_eq!(
        system.launched().last().unwrap(),
        &vec![
            steam_exe.to_string_lossy().into_owned(),
            "-applaunch".into(),
            "2358720".into()
        ]
    );

    let r3 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(r3.status, "ok");
    assert_eq!(
        system.launched().last().unwrap(),
        &vec![
            steam_exe.to_string_lossy().into_owned(),
            "-applaunch".into(),
            "2358720".into()
        ]
    );

    // Switch foreground to Big Picture mode -> nav_back, nav_confirm, exit_big_picture work
    locator.set_big_picture_in_foreground(true);
    system.set_window(WindowInfo {
        hwnd: 20,
        pid: 200,
        exe_name: "steamwebhelper.exe".into(),
        title: "Steam 大屏模式".into(),
        is_fullscreen: true,
        ..WindowInfo::default()
    });
    asr.push("返回");
    asr.push("确定");
    asr.push("退出大屏模式");

    let r4 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(r4.status, "ok");
    assert_eq!(
        system.keys_sent().last().unwrap(),
        &(vec!["esc".into()], true)
    );

    let r5 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(r5.status, "ok");
    assert_eq!(
        system.keys_sent().last().unwrap(),
        &(vec!["enter".into()], true)
    );

    let r6 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(r6.status, "ok");
    assert_eq!(
        system.launched().last().unwrap(),
        &vec![
            steam_exe.to_string_lossy().into_owned(),
            "--".into(),
            "steam://close/bigpicture".into()
        ]
    );
}

#[test]
fn steam_in_game_screenshot_uipi_and_close_game_confirmation_lifecycle() {
    let temp = TempDirGuard(unique_temp_dir("ingame"));
    let (_, _, elden_dir, locator) = setup_temp_steam(&temp.0);
    locator.set_running_appid(1245620);
    locator.set_elevated(false);

    let plugins =
        load_plugins_with_steam_locator(&real_plugins_dir(), locator.clone()).expect("plugins");
    let router = Arc::new(PluginRouter::new(plugins.into_values().collect()));

    let game_window = WindowInfo {
        hwnd: 40,
        pid: 400,
        exe_name: "eldenring.exe".into(),
        exe_path: elden_dir
            .join("eldenring.exe")
            .to_string_lossy()
            .into_owned(),
        title: "ELDEN RING".into(),
        is_fullscreen: true,
        is_elevated: Some(false),
        ..WindowInfo::default()
    };
    let system = Arc::new(FakeSystem::new(game_window.clone(), Vec::new()));
    let asr = Arc::new(FakeAsr::new(&[
        "帮我截个图",
        "截屏",
        "关闭当前游戏",
        "取消",
        "关闭游戏",
        "确认",
        "关闭老头环",
        "确认",
    ]));
    let tts = Arc::new(FakeTts);

    let mut pipe = TurnPipeline::new(
        asr,
        tts,
        system.clone(),
        || IndexSnapshot::new(Vec::new()),
        Some(router),
        None,
        || 100.0,
    );

    // 1) Normal screenshot sends hardware scancode f12
    let s1 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(s1.status, "ok");
    assert_eq!(system.keys_sent(), vec![(vec!["f12".into()], true)]);

    // 2) Elevated game window with non-elevated assistant -> explicit UIPI error
    let mut elevated_win = game_window.clone();
    elevated_win.is_elevated = Some(true);
    system.set_window(elevated_win);
    let s2 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(s2.status, "error");
    assert!(s2.message.contains("管理员权限"));
    assert_eq!(system.keys_sent().len(), 1);

    // Restore non-elevated game window
    system.set_window(game_window.clone());

    // 3) Close game -> needs_confirm (nothing closed) -> 取消 (still nothing closed)
    let c1 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(c1.status, "needs_confirm");
    assert!(c1.message.contains("ELDEN RING"));
    assert!(system.closed_hwnds().is_empty());

    let c2 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(c2.status, "clarify");
    assert!(system.closed_hwnds().is_empty());

    // 4) Close game -> Alt-Tab away before confirming -> context mismatch blocks close
    let c3 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(c3.status, "needs_confirm");
    system.set_window(WindowInfo {
        hwnd: 99,
        pid: 999,
        exe_name: "notepad.exe".into(),
        title: "记事本".into(),
        ..WindowInfo::default()
    });
    let c4 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(c4.status, "clarify");
    assert!(c4.message.contains("窗口已变化"));
    assert!(system.closed_hwnds().is_empty());

    // 5) Back in game -> close by builtin Chinese nickname "老头环" -> confirm -> verified close!
    system.set_window(game_window);
    let c5 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(c5.status, "needs_confirm");
    let c6 = pipe.process_pcm(b"\x00\x00", None, None).unwrap();
    assert_eq!(c6.status, "ok");
    assert_eq!(system.closed_hwnds(), vec![40]);
    assert!(c6.message.contains("ELDEN RING"));
}

#[test]
fn close_game_targets_actual_game_window_not_foreground_ide_and_handles_degraded_exit() {
    let temp = TempDirGuard(unique_temp_dir("ide_guard"));
    let (_, steam_exe, elden_dir, locator) = setup_temp_steam(&temp.0);
    locator.set_running_appid(1245620);

    let mut config = BTreeMap::new();
    config.insert("close_wait_ms".into(), Value::from(60));
    let adapter = SteamPluginAdapter::with_locator_and_config(locator.clone(), config);

    let ide_window = WindowInfo {
        hwnd: 999,
        pid: 9999,
        exe_name: "antigravity.exe".into(),
        exe_path: r"C:\Apps\antigravity.exe".into(),
        title: "IDE".into(),
        is_fullscreen: false,
        ..WindowInfo::default()
    };
    let game_window = WindowInfo {
        hwnd: 42,
        pid: 4200,
        exe_name: "eldenring.exe".into(),
        exe_path: elden_dir
            .join("eldenring.exe")
            .to_string_lossy()
            .into_owned(),
        title: "ELDEN RING".into(),
        is_fullscreen: true,
        is_elevated: Some(false),
        ..WindowInfo::default()
    };

    // Case A: foreground is IDE, game window exists in background -> closes hwnd=42, NEVER hwnd=999
    let system_with_game = FakeSystem::new(ide_window.clone(), vec![game_window]);
    let probe = adapter.probe_context(&ide_window);
    assert!(probe.tags.contains("steam:in_game"));
    let ctx = ContextSnapshot {
        window: ide_window.clone(),
        tags: probe.tags,
        facts: probe.facts,
    };
    let res = adapter.execute("close_game", &BTreeMap::new(), &ctx, &system_with_game);
    assert_eq!(res.status, "ok");
    assert_eq!(res.verified, Some(true));
    assert_eq!(system_with_game.closed_hwnds(), vec![42]);

    // Case B: process stays running while saving -> degraded with verified=None
    let system_slow_exit = FakeSystem::new(
        WindowInfo {
            hwnd: 42,
            pid: 4200,
            exe_name: "eldenring.exe".into(),
            exe_path: elden_dir
                .join("eldenring.exe")
                .to_string_lossy()
                .into_owned(),
            is_fullscreen: true,
            is_elevated: Some(false),
            ..WindowInfo::default()
        },
        Vec::new(),
    );
    system_slow_exit.set_close_stops_pid(false);
    let res_degraded = adapter.execute("close_game", &BTreeMap::new(), &ctx, &system_slow_exit);
    assert_eq!(res_degraded.status, "degraded");
    assert_eq!(res_degraded.verified, None);

    // Case C: no matching game window anywhere -> refuses to close IDE window
    let system_no_game = FakeSystem::new(ide_window, Vec::new());
    let res_err = adapter.execute("close_game", &BTreeMap::new(), &ctx, &system_no_game);
    assert_eq!(res_err.status, "error");
    assert!(system_no_game.closed_hwnds().is_empty());

    // Direct adapter launch_game uses parameter array `[steam.exe, -applaunch, appid]`
    let mut launch_slots = BTreeMap::new();
    launch_slots.insert("app".into(), Value::String("黑神话".into()));
    let launch_res = adapter.execute("launch_game", &launch_slots, &ctx, &system_no_game);
    assert_eq!(launch_res.status, "ok");
    assert_eq!(
        system_no_game.launched(),
        vec![vec![
            steam_exe.to_string_lossy().into_owned(),
            "-applaunch".into(),
            "2358720".into()
        ]]
    );

    // Non-Steam shortcut in foreground triggers steam:in_game when RunningAppID == 0
    locator.set_running_appid(0);
    locator.set_shortcuts_override(Some(vec![NonSteamShortcut {
        name: "时之笛".into(),
        exe: r"E:\Zelda\hookshot.exe".into(),
        start_dir: r"E:\Zelda".into(),
        short_appid: 3010110788,
        long_rungameid: (3010110788u64 << 32) | 0x0200_0000,
    }]));
    adapter.clear_cache();
    let sc_win = WindowInfo {
        hwnd: 55,
        pid: 555,
        exe_name: "hookshot.exe".into(),
        exe_path: r"E:\Zelda\hookshot.exe".into(),
        title: "Ocarina of Time".into(),
        is_fullscreen: true,
        ..WindowInfo::default()
    };
    let sc_probe = adapter.probe_context(&sc_win);
    assert!(sc_probe.tags.contains("steam:in_game"));
    assert_eq!(
        sc_probe.facts.get("steam.running_game").map(String::as_str),
        Some("时之笛")
    );

    // Hotwords helper on adapter
    let hotwords = adapter.steam_hotwords();
    assert!(hotwords.contains(&"ELDEN RING".to_string()));
    assert!(hotwords.contains(&"时之笛".to_string()));
}

#[test]
fn close_game_non_steam_shortcut_wrapper_prefers_child_game_window_over_adapter_console() {
    let temp = TempDirGuard(unique_temp_dir("shortcut_wrapper"));
    let (_, _, _, locator) = setup_temp_steam(&temp.0);
    let adapter_exe = r"C:\Tools\Adapter\OoT-DS5-Adapter.exe".to_string();
    locator.set_running_appid(3010110788);
    locator.set_shortcuts_override(Some(vec![NonSteamShortcut {
        name: "时之笛".into(),
        exe: adapter_exe.clone(),
        start_dir: r"C:\Tools\Adapter".into(),
        short_appid: 3010110788,
        long_rungameid: (3010110788u64 << 32) | 0x0200_0000,
    }]));

    let mut config = BTreeMap::new();
    config.insert("close_wait_ms".into(), Value::from(60));
    let adapter = SteamPluginAdapter::with_locator_and_config(locator.clone(), config);

    let console_window = WindowInfo {
        hwnd: 70,
        pid: 700,
        exe_name: "oot-ds5-adapter.exe".into(),
        exe_path: adapter_exe.clone(),
        title: "塞尔达传说：时之笛 - DualSense 适配".into(),
        class_name: "ConsoleWindowClass".into(),
        is_fullscreen: false,
        is_elevated: Some(false),
    };
    let game_window = WindowInfo {
        hwnd: 71,
        pid: 710,
        exe_name: "hookshot.exe".into(),
        exe_path: r"E:\The Legend of Zelda Ocarina of TIme v2.3.2\hookshot.exe".into(),
        title: "Ocarina of Time".into(),
        class_name: "Hookshot".into(),
        is_fullscreen: true,
        is_elevated: Some(false),
    };

    // Foreground is the shortcut's wrapper console (as when Steam opens the shortcut); the real
    // game window belongs to the descendant `hookshot.exe` process.
    let system = FakeSystem::new(console_window.clone(), vec![game_window.clone()]);
    system.set_descendant_window(game_window.clone());

    let probe = adapter.probe_context(&console_window);
    assert!(probe.tags.contains("steam:in_game"));
    assert_eq!(
        probe.facts.get("steam.running_game").map(String::as_str),
        Some("时之笛")
    );
    let ctx = ContextSnapshot {
        window: console_window,
        tags: probe.tags,
        facts: probe.facts,
    };
    let res = adapter.execute("close_game", &BTreeMap::new(), &ctx, &system);
    assert_eq!(res.status, "ok");
    assert_eq!(res.verified, Some(true));
    assert_eq!(
        system.closed_hwnds(),
        vec![71],
        "must close the real child game window instead of the wrapper console"
    );
}

#[test]
fn plugin_executor_runs_steam_adapter_actions_cleanly() {
    let temp = TempDirGuard(unique_temp_dir("pexec"));
    let (_, steam_exe, _, locator) = setup_temp_steam(&temp.0);
    let plugins =
        load_plugins_with_steam_locator(&real_plugins_dir(), locator).expect("load plugins");
    let router = PluginRouter::new(plugins.values().cloned().collect());

    let system = Arc::new(FakeSystem::new(
        WindowInfo {
            hwnd: 1,
            pid: 10,
            exe_name: "explorer.exe".into(),
            ..WindowInfo::default()
        },
        Vec::new(),
    ));
    let ctx = router.collect_context(system.as_ref());
    assert!(ctx.tags.contains("steam:installed"));
    let pm = router
        .match_utterance("打开大屏模式", &ctx)
        .expect("matched open_big_picture");
    let exec = PluginExecutor::new(system.clone(), plugins, IndexSnapshot::new(Vec::new()), 2.0);
    let outcome = exec.execute(&pm, &ctx, None);
    assert_eq!(outcome.status, "ok");
    assert_eq!(
        system.launched(),
        vec![vec![
            steam_exe.to_string_lossy().into_owned(),
            "--".into(),
            "steam://open/bigpicture".into()
        ]]
    );
}
