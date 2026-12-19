use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use va_core::contracts::{
    AppEntry, CoreError, DiscoveryPort, SystemController, TtsBackend, VerifyState,
};
use va_core::profile::LocalProfile;
use va_os_win::{
    CachedDiscovery, SAPI_SAMPLE_RATE, SapiTtsBackend, SapiTtsConfig, WindowsDiscoveryPort,
    WindowsSystemController, build_chord_inputs, build_key_sequence_inputs, build_vk_tap_inputs,
    current_process_integrity_rid, current_process_is_low_integrity, default_browser_entry,
    expand_env_vars, is_safe_executable, is_uwp_argv, list_sapi_voices, normalize_key,
    normalize_windows_separators, parse_command_executable, parse_display_icon_exe, parse_key,
    tokenize_command_line, wrap_pcm16_wav,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT_KEYBOARD, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, VK_F12,
    VK_LCONTROL, VK_LWIN, VK_MEDIA_PLAY_PAUSE, VK_RCONTROL, VK_UP, VK_VOLUME_UP,
};

#[test]
fn key_parsing_and_sendinput_scancode_construction() {
    assert_eq!(normalize_key("  ESC "), Some("esc"));
    assert_eq!(normalize_key("Return"), Some("enter"));
    assert_eq!(normalize_key("F12"), Some("f12"));
    assert_eq!(normalize_key("PrintScreen"), Some("printscreen"));
    assert_eq!(normalize_key("win"), Some("win"));
    assert_eq!(normalize_key("nonexistent_key"), None);

    let f12 = parse_key("f12").expect("f12 should parse");
    assert_eq!(f12.vk, VK_F12.0);
    assert!(!f12.extended);

    let up = parse_key("up").expect("up should parse");
    assert_eq!(up.vk, VK_UP.0);
    assert!(up.extended);

    let rctrl = parse_key("rctrl").expect("rctrl should parse");
    assert_eq!(rctrl.vk, VK_RCONTROL.0);
    assert!(rctrl.extended);
    assert!(rctrl.is_modifier);

    let win = parse_key("win").expect("win should parse");
    assert_eq!(win.vk, VK_LWIN.0);
    assert!(win.extended);
    assert!(win.is_modifier);

    // Chord: Ctrl + Shift + Esc with hardware scancodes (press in order, release in reverse)
    let chord = vec!["ctrl".into(), "shift".into(), "esc".into()];
    let (down, up_ev) = build_chord_inputs(&chord, true).expect("valid chord");
    assert_eq!(down.len(), 3);
    assert_eq!(up_ev.len(), 3);

    unsafe {
        for inp in &down {
            assert_eq!(inp.r#type, INPUT_KEYBOARD);
            assert_ne!(inp.Anonymous.ki.wScan, 0, "scancode should be populated");
            assert_eq!(
                inp.Anonymous.ki.wVk.0, 0,
                "wVk should be 0 in scancode mode"
            );
            assert!(inp.Anonymous.ki.dwFlags.contains(KEYEVENTF_SCANCODE));
            assert!(!inp.Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));
        }
        // Release order must be reverse of press order (esc, shift, ctrl)
        assert_eq!(up_ev[0].Anonymous.ki.wScan, down[2].Anonymous.ki.wScan);
        assert_eq!(up_ev[1].Anonymous.ki.wScan, down[1].Anonymous.ki.wScan);
        assert_eq!(up_ev[2].Anonymous.ki.wScan, down[0].Anonymous.ki.wScan);
        for inp in &up_ev {
            assert!(inp.Anonymous.ki.dwFlags.contains(KEYEVENTF_SCANCODE));
            assert!(inp.Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));
        }
    }

    // Extended key chord: Win + D and Arrow Up
    let seq = build_key_sequence_inputs(&["win".into(), "d".into()], true).expect("win+d");
    assert_eq!(seq.len(), 4);
    unsafe {
        assert!(seq[0].Anonymous.ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(!seq[1].Anonymous.ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(seq[2].Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));
        assert!(seq[3].Anonymous.ki.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(seq[3].Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));
    }

    // Virtual key mode (scancode = false)
    let vk_seq = build_key_sequence_inputs(&["ctrl".into(), "w".into()], false).expect("ctrl+w");
    unsafe {
        assert_eq!(vk_seq[0].Anonymous.ki.wVk, VK_LCONTROL);
        assert_eq!(vk_seq[0].Anonymous.ki.wScan, 0);
        assert!(!vk_seq[0].Anonymous.ki.dwFlags.contains(KEYEVENTF_SCANCODE));
    }

    // Reject empty, >4 keys, or unknown key
    assert!(build_chord_inputs(&[], true).is_none());
    assert!(
        build_chord_inputs(
            &[
                "ctrl".into(),
                "alt".into(),
                "shift".into(),
                "win".into(),
                "a".into()
            ],
            true
        )
        .is_none()
    );
    assert!(build_chord_inputs(&["ctrl".into(), "badkey".into()], true).is_none());

    // Volume & media virtual-key tap construction
    let vol_inputs = build_vk_tap_inputs(VK_VOLUME_UP, 3);
    assert_eq!(vol_inputs.len(), 6);
    unsafe {
        assert_eq!(vol_inputs[0].Anonymous.ki.wVk, VK_VOLUME_UP);
        assert!(!vol_inputs[0].Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));
        assert!(vol_inputs[1].Anonymous.ki.dwFlags.contains(KEYEVENTF_KEYUP));
    }
    let media_inputs = build_vk_tap_inputs(VK_MEDIA_PLAY_PAUSE, 1);
    assert_eq!(media_inputs.len(), 2);
}

#[test]
fn command_line_tokenization_and_browser_command_parsing() {
    let tokens = tokenize_command_line(
        r#""C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe" --single-argument "%1""#,
    );
    assert_eq!(
        tokens,
        vec![
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            "--single-argument",
            "%1",
        ]
    );

    let escaped = tokenize_command_line(r#"app.exe --title="hello \"world\"" --flag"#);
    assert_eq!(
        escaped,
        vec!["app.exe", r#"--title=hello "world""#, "--flag"]
    );

    assert_eq!(
        parse_command_executable(
            r#""C:\Program Files\Google\Chrome\Application\chrome.exe" -- "%1""#
        )
        .as_deref(),
        Some(r"C:\Program Files\Google\Chrome\Application\chrome.exe")
    );
    assert_eq!(
        parse_command_executable(r#"C:\Apps\firefox.exe -url "%1""#).as_deref(),
        Some(r"C:\Apps\firefox.exe")
    );
    assert_eq!(
        parse_command_executable(r#"C:\Program Files\My Browser\browser.exe %1"#).as_deref(),
        Some(r"C:\Program Files\My Browser\browser.exe")
    );

    // Reject UNC, relative, non-exe, and ADS paths
    assert!(parse_command_executable(r#"\\server\share\browser.exe "%1""#).is_none());
    assert!(parse_command_executable(r#"browser.exe "%1""#).is_none());
    assert!(parse_command_executable(r#""C:\Tools\script.bat" "%1""#).is_none());
    assert!(parse_command_executable(r#""C:\Tools\app.exe:stream.exe" "%1""#).is_none());

    assert_eq!(
        parse_display_icon_exe(r#""C:\Program Files\App\app.exe",0"#).as_deref(),
        Some(r"C:\Program Files\App\app.exe")
    );
    assert!(parse_display_icon_exe(r#""C:\Windows\System32\cmd.exe",0"#).is_none());

    // Environment expansion preserves unknown vars and expands known ones
    if let Ok(sysroot) = std::env::var("SystemRoot") {
        let expanded = expand_env_vars(r"%SystemRoot%\notepad.exe");
        assert_eq!(expanded, format!(r"{sysroot}\notepad.exe"));
    }
    assert_eq!(
        expand_env_vars(r"%VA_NONEXISTENT_VAR_99999%\app.exe"),
        r"%VA_NONEXISTENT_VAR_99999%\app.exe"
    );
}

#[test]
fn executable_and_uwp_safety_validation() {
    assert!(is_safe_executable(r"C:\Windows\notepad.exe"));
    assert!(is_safe_executable(r"F:\Steam\steam.exe"));
    assert!(!is_safe_executable(r"C:\Windows\System32\cmd.exe"));
    assert!(!is_safe_executable(
        r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe"
    ));
    assert!(!is_safe_executable(r"C:\Windows\explorer.exe"));
    assert!(!is_safe_executable(r"\\fileserver\share\app.exe"));
    assert!(!is_safe_executable(r"relative\app.exe"));
    assert!(!is_safe_executable(r"C:\Apps\app.exe:ads.exe"));

    assert!(is_uwp_argv(&[
        "explorer.exe".into(),
        "shell:AppsFolder\\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into()
    ]));
    assert!(!is_uwp_argv(&[
        "explorer.exe".into(),
        "shell:AppsFolder\\bad;cmd".into()
    ]));
    assert!(!is_uwp_argv(&["cmd.exe".into(), "/c".into()]));
}

#[test]
fn sapi_tts_synthesizes_valid_wav_and_caches_prerendered_phrases() {
    let voices = list_sapi_voices();
    // Should run cleanly without panicking; Windows machines normally have at least 1 voice.
    if voices.is_empty() {
        // Still validate WAV header wrapper even if headless image has no voices.
        let wav = wrap_pcm16_wav(&[0u8; 400], SAPI_SAMPLE_RATE, 1);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 444);
        return;
    }

    let backend = SapiTtsBackend::new(SapiTtsConfig::default()).expect("valid SAPI config");
    backend.warmup().expect("SAPI warmup should succeed");

    let wav = backend.synth("测试").expect("SAPI synth should succeed");
    assert!(
        wav.len() > 44,
        "WAV output must contain non-empty PCM payload"
    );
    assert_eq!(&wav[0..4], b"RIFF");
    assert_eq!(&wav[8..12], b"WAVE");
    assert_eq!(&wav[12..16], b"fmt ");
    assert_eq!(&wav[36..40], b"data");

    let riff_size = u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize;
    let data_size = u32::from_le_bytes(wav[40..44].try_into().unwrap()) as usize;
    assert_eq!(riff_size + 8, wav.len());
    assert_eq!(data_size + 44, wav.len());
    assert!(data_size > 0);

    // Prerender + cache hit
    assert!(!backend.is_cached("操作已完成"));
    backend.prerender(&["操作已完成"]);
    assert!(backend.is_cached("操作已完成"));
    assert_eq!(backend.cache_len(), 1);

    let cached_1 = backend.synth("操作已完成").expect("cached synth 1");
    let cached_2 = backend.synth("操作已完成").expect("cached synth 2");
    assert_eq!(cached_1, cached_2);
    assert_eq!(&cached_1[0..4], b"RIFF");
    assert_eq!(&cached_1[8..12], b"WAVE");
}

#[test]
fn discovery_start_menu_uwp_and_default_browser_run_cleanly() {
    let port = WindowsDiscoveryPort::new();

    let start_menu = port
        .enumerate_apps("start_menu")
        .expect("start_menu discovery should not fail");
    for app in &start_menu {
        assert_eq!(app.source, "start_menu");
        assert_eq!(app.argv.len(), 1);
        assert!(app.argv[0].to_ascii_lowercase().ends_with(".lnk"));
    }

    let uwp = port
        .enumerate_apps("uwp")
        .expect("uwp COM discovery should not fail");
    for app in &uwp {
        assert_eq!(app.source, "uwp");
        assert!(is_uwp_argv(&app.argv));
    }

    if let Some(browser) = default_browser_entry() {
        assert_eq!(browser.key, "system_default_browser");
        assert_eq!(browser.source, "default_browser");
        assert!(browser.aliases.iter().any(|a| a == "浏览器"));
        assert_eq!(browser.argv.len(), 1);
        assert!(is_safe_executable(&browser.argv[0]));
    }
}

struct StubDiscoveryPort;

impl DiscoveryPort for StubDiscoveryPort {
    fn enumerate_apps(&self, source: &str) -> Result<Vec<AppEntry>, CoreError> {
        if source == "start_menu" {
            Ok(vec![AppEntry {
                key: "notepad".into(),
                name: "记事本".into(),
                argv: vec![r"C:\Windows\notepad.exe".into()],
                aliases: vec!["Notepad".into()],
                source: "start_menu".into(),
                identity_hint: "stub:notepad".into(),
                personal_aliases: Vec::new(),
            }])
        } else {
            Ok(Vec::new())
        }
    }
}

#[test]
fn cached_discovery_preserves_personal_aliases_and_supports_background_refresh() {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::path::PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("va-os-win-test-{stamp}"));
    let profile = LocalProfile::new(&dir);

    let app = AppEntry {
        key: "notepad".into(),
        name: "记事本".into(),
        argv: vec![r"C:\Windows\notepad.exe".into()],
        aliases: vec!["Notepad".into()],
        source: "start_menu".into(),
        identity_hint: "stub:notepad".into(),
        personal_aliases: Vec::new(),
    };
    profile
        .remember("小本本", &app)
        .expect("remember personal alias");

    let cached = CachedDiscovery::new(profile.clone()).with_sources(vec!["start_menu".into()]);
    assert!(cached.load_cached().is_none());

    let (snap, from_cache) = cached
        .load_or_refresh(&StubDiscoveryPort)
        .expect("cold refresh");
    assert!(!from_cache);
    assert_eq!(snap.apps.len(), 1);
    assert!(
        snap.apps[0]
            .personal_aliases
            .contains(&"小本本".to_string())
    );

    // Subsequent load hits cache and keeps personal alias intact
    let (snap2, from_cache2) = cached
        .load_or_refresh(&StubDiscoveryPort)
        .expect("warm cache load");
    assert!(from_cache2);
    assert!(
        snap2.apps[0]
            .personal_aliases
            .contains(&"小本本".to_string())
    );

    // Background refresh completes and never overwrites aliases.json
    let notified = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&notified);
    let handle = cached
        .spawn_refresh(Arc::new(StubDiscoveryPort), move |snapshot| {
            if !snapshot.apps.is_empty() {
                flag.store(true, Ordering::SeqCst);
            }
        })
        .expect("spawn refresh");
    let bg_snap = handle.join().expect("thread join").expect("bg refresh ok");
    assert!(notified.load(Ordering::SeqCst));
    assert!(
        bg_snap.apps[0]
            .personal_aliases
            .contains(&"小本本".to_string())
    );
    assert_eq!(profile.aliases().unwrap().len(), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn system_controller_basic_queries_and_three_state_verify() {
    let ctrl = WindowsSystemController::new();

    // Current process must be running; PID 0 must not.
    assert!(ctrl.process_running(std::process::id()));
    assert!(!ctrl.process_running(0));

    // Foreground window query never panics.
    let _fg = ctrl.foreground_window();

    // Iron Rule 4: denied shell binaries are always rejected.
    assert!(!ctrl.launch(&[
        r"C:\Windows\System32\cmd.exe".into(),
        "/c".into(),
        "echo hi".into()
    ]));
    assert!(!ctrl.launch(&[]));

    // Three-state verification: volume/media -> Unverified; unlaunched app -> Failed.
    let empty_slots = BTreeMap::new();
    assert_eq!(
        ctrl.verify("volume", None, &empty_slots),
        VerifyState::Unverified
    );
    assert_eq!(
        ctrl.verify("media", None, &empty_slots),
        VerifyState::Unverified
    );
    assert_eq!(
        ctrl.verify("launch_app", None, &empty_slots),
        VerifyState::Failed
    );

    // Clearer receipts distinguish accepted async starts from generic unknown outcomes.
    let app = AppEntry::new("notepad", "记事本", vec![r"C:\Windows\notepad.exe".into()]);
    assert_eq!(
        ctrl.unverified_receipt("launch_app", Some(&app), &empty_slots)
            .as_deref(),
        Some("正在打开 记事本")
    );
    assert_eq!(
        ctrl.unverified_receipt("volume", None, &empty_slots)
            .as_deref(),
        Some("已发送音量调节指令")
    );
    assert!(ctrl.take_verification_updates().is_empty());

    // Windows Mandatory Integrity Level query must succeed and match low-integrity helper.
    let rid = current_process_integrity_rid().expect("query process integrity RID");
    assert!(rid > 0);
    assert_eq!(current_process_is_low_integrity(), rid < 0x2000);

    // Path separator normalization turns forward slashes from registry (e.g. SteamExe) into backslashes.
    assert_eq!(
        normalize_windows_separators("d:/steam/steam.exe"),
        r"d:\steam\steam.exe"
    );
    assert_eq!(normalize_windows_separators("d:/steam/"), r"d:\steam");
    assert_eq!(normalize_windows_separators("D:\\"), "D:\\");
}
