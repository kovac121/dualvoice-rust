//! M7.3 offline Steam nickname table and return-to-game adapter tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use va_core::contracts::{
    AppEntry, ContextSnapshot, PluginAdapter, SystemController, VerifyState, WindowInfo,
};
use va_plugin_steam::{
    STEAM_NICKNAMES_MAX_BYTES, STEAM_NICKNAMES_MAX_ENTRIES, STEAM_NICKNAMES_MIN_ENTRIES,
    StaticSteamLocator, SteamGame, SteamPluginAdapter, SteamRegistryInfo, builtin_game_nicknames,
    steam_hotwords_from_library, steam_nickname_entry_count, steam_nickname_table_bytes,
    steam_nicknames_for_appid,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let base = option_env!("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = base.join(format!(
        "va_plugin_steam_m7_{label}_{}_{}",
        std::process::id(),
        nanos
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn offline_nickname_table_is_compact_and_covers_popular_games() {
    let count = steam_nickname_entry_count();
    assert!(
        (STEAM_NICKNAMES_MIN_ENTRIES..=STEAM_NICKNAMES_MAX_ENTRIES).contains(&count),
        "nickname table entries out of range: {count}"
    );
    let bytes = steam_nickname_table_bytes();
    assert!(
        bytes < STEAM_NICKNAMES_MAX_BYTES,
        "nickname table exceeds 200KB budget: {bytes}"
    );

    let cases = [
        ("1245620", "老头环"),
        ("2358720", "黑猴"),
        ("2379780", "小丑牌"),
        ("582010", "猛汉王"),
    ];
    for (appid, expected) in cases {
        let aliases = steam_nicknames_for_appid(appid);
        assert!(
            aliases.contains(&expected),
            "appid {appid} missing nickname {expected}: {aliases:?}"
        );
        assert!(
            builtin_game_nicknames(appid).contains(&expected),
            "builtin_game_nicknames({appid}) missing {expected}"
        );
    }

    // Unknown appids degrade to an empty slice.
    assert!(steam_nicknames_for_appid("999999999").is_empty());
    assert!(steam_nicknames_for_appid("").is_empty());
}

#[test]
fn installed_steam_game_injects_appid_nicknames_into_hotwords() {
    let game = SteamGame {
        appid: "2379780".into(),
        name: "Balatro".into(),
        installdir: "Balatro".into(),
        library_path: PathBuf::from(r"D:\Steam"),
        install_path: PathBuf::from(r"D:\Steam\steamapps\common\Balatro"),
        aliases: Vec::new(),
    };
    assert!(game.all_names().contains(&"小丑牌".to_string()));
    assert!(game.all_names().contains(&"Balatro".to_string()));
    let hotwords = steam_hotwords_from_library(&[game], &[]);
    assert!(hotwords.contains(&"小丑牌".to_string()));
    assert!(hotwords.contains(&"Balatro".to_string()));
}

#[derive(Default)]
struct FakeReturnSystem {
    foreground: Mutex<WindowInfo>,
    game_window: Mutex<Option<WindowInfo>>,
    focused: Mutex<Vec<u64>>,
}

impl SystemController for FakeReturnSystem {
    fn launch(&self, _argv: &[String]) -> bool {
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
        self.foreground.lock().unwrap().clone()
    }
    fn find_window_for_path(&self, _target_path: &str) -> Option<WindowInfo> {
        self.game_window.lock().unwrap().clone()
    }
    fn focus_window(&self, hwnd: u64) -> bool {
        self.focused.lock().unwrap().push(hwnd);
        true
    }
    fn close_window(&self, _hwnd: u64) -> bool {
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

#[test]
fn return_to_game_focuses_running_game_window() {
    let tmp = unique_temp_dir("return_game");
    let steam_exe = tmp.join("steam.exe");
    fs::write(&steam_exe, b"MZ").unwrap();
    let install_path = tmp.join("steamapps").join("common").join("EldenRing");
    fs::create_dir_all(&install_path).unwrap();

    let locator = Arc::new(StaticSteamLocator::new(SteamRegistryInfo {
        steam_path: Some(tmp.clone()),
        steam_exe: Some(steam_exe),
        running_appid: 1245620,
        big_picture_in_foreground: false,
        active_process_pid: 1,
    }));
    locator.set_games_override(Some(vec![SteamGame {
        appid: "1245620".into(),
        name: "ELDEN RING".into(),
        installdir: "EldenRing".into(),
        library_path: tmp.clone(),
        install_path: install_path.clone(),
        aliases: vec!["艾尔登法环".into()],
    }]));

    let adapter = SteamPluginAdapter::with_locator(locator);
    let browser_win = WindowInfo {
        hwnd: 11,
        pid: 100,
        exe_name: "chrome.exe".into(),
        title: "Browser".into(),
        ..WindowInfo::default()
    };
    let game_win = WindowInfo {
        hwnd: 22,
        pid: 200,
        exe_name: "eldenring.exe".into(),
        exe_path: install_path
            .join("eldenring.exe")
            .to_string_lossy()
            .into_owned(),
        title: "ELDEN RING".into(),
        class_name: "UnrealWindow".into(),
        is_fullscreen: true,
        is_elevated: Some(false),
    };

    let probe = adapter.probe_context(&browser_win);
    assert!(probe.tags.contains("steam:in_game"));
    let context = ContextSnapshot {
        window: browser_win,
        tags: probe.tags,
        facts: probe.facts,
    };

    let system = FakeReturnSystem::default();
    *system.game_window.lock().unwrap() = Some(game_win.clone());
    let res = adapter.execute("return_to_game", &BTreeMap::new(), &context, &system);
    assert_eq!(res.status, "ok");
    assert!(res.message.contains("艾尔登法环"));
    assert_eq!(*system.focused.lock().unwrap(), vec![22]);

    // Already foreground game -> succeeds without extra focus call.
    let mut facts = BTreeMap::new();
    facts.insert("steam.running_game".into(), "ELDEN RING".into());
    let mut tags = BTreeSet::new();
    tags.insert("steam:in_game".into());
    let ctx_game = ContextSnapshot {
        window: game_win,
        tags,
        facts,
    };
    let res_already = adapter.execute("return_to_game", &BTreeMap::new(), &ctx_game, &system);
    assert_eq!(res_already.status, "ok");
    assert_eq!(system.focused.lock().unwrap().len(), 1);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn end_verb_matches_close_game_and_exit_big_picture_and_detects_non_steam_start_dir() {
    let tmp = unique_temp_dir("end_verb_non_steam");
    let steam_exe = tmp.join("steam.exe");
    fs::write(&steam_exe, b"MZ").unwrap();
    let game_dir = tmp.join("oot_dist");
    fs::create_dir_all(&game_dir).unwrap();
    let adapter_exe = game_dir.join("OoT-DS5-Adapter.exe");
    let child_game_exe = game_dir.join("soh.exe");

    let locator = Arc::new(StaticSteamLocator::new(SteamRegistryInfo {
        steam_path: Some(tmp.clone()),
        steam_exe: Some(steam_exe),
        running_appid: 0,
        big_picture_in_foreground: false,
        active_process_pid: 0,
    }));
    locator.set_shortcuts_override(Some(vec![va_plugin_steam::NonSteamShortcut {
        name: "时之笛".into(),
        exe: adapter_exe.to_string_lossy().into_owned(),
        start_dir: game_dir.to_string_lossy().into_owned(),
        short_appid: 0x1234_5678,
        long_rungameid: (0x1234_5678u64 << 32) | 0x0200_0000,
    }]));

    let plugins_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join("plugins");
    let plugins =
        va_plugin_steam::load_plugins_with_steam_locator(&plugins_dir, Arc::clone(&locator) as _)
            .expect("load plugins");
    let router = va_core::plugins::PluginRouter::new(plugins.into_values().collect());

    // Foreground window is the child game process launched under Non-Steam shortcut's StartDir.
    let child_win = WindowInfo {
        hwnd: 77,
        pid: 770,
        exe_name: "soh.exe".into(),
        exe_path: child_game_exe.to_string_lossy().into_owned(),
        title: "Ship of Harkinian".into(),
        class_name: "SDL_app".into(),
        is_fullscreen: false,
        is_elevated: Some(false),
    };
    let steam_plugin = router.plugins.get("steam").expect("steam plugin");
    let steam_probe = steam_plugin
        .adapter
        .as_ref()
        .unwrap()
        .probe_context(&child_win);
    assert!(steam_probe.tags.contains("steam:in_game"));
    assert_eq!(
        steam_probe
            .facts
            .get("steam.running_game")
            .map(String::as_str),
        Some("时之笛")
    );

    let in_game_ctx = ContextSnapshot {
        window: child_win,
        tags: steam_probe.tags,
        facts: steam_probe.facts,
    };

    for utterance in ["结束游戏", "结束当前游戏", "结束时之笛", "关闭游戏"] {
        let matched = router
            .match_utterance(utterance, &in_game_ctx)
            .unwrap_or_else(|| panic!("expected steam.close_game for {utterance:?}"));
        assert_eq!(matched.plugin_id, "steam");
        assert_eq!(matched.action_id, "close_game");
        assert!(matched.confirm);
    }

    let mut bp_tags = BTreeSet::new();
    bp_tags.insert("steam:installed".into());
    bp_tags.insert("steam:big_picture".into());
    let bp_ctx = ContextSnapshot {
        window: WindowInfo {
            hwnd: 88,
            pid: 880,
            exe_name: "steamwebhelper.exe".into(),
            title: "Steam 大屏模式".into(),
            is_fullscreen: true,
            ..WindowInfo::default()
        },
        tags: bp_tags,
        facts: BTreeMap::new(),
    };
    let bp_match = router
        .match_utterance("结束大屏模式", &bp_ctx)
        .expect("expected exit_big_picture");
    assert_eq!(bp_match.plugin_id, "steam");
    assert_eq!(bp_match.action_id, "exit_big_picture");

    let _ = fs::remove_dir_all(&tmp);
}
