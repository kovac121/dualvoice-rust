use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use va_core::contracts::WindowInfo;
use va_plugin_steam::{
    GameMatchOutcome, NonSteamShortcut, StaticSteamLocator, SteamGame, SteamRegistryInfo, VdfNode,
    detect_running_game, expand_localized_aliases, match_games, matches_game_query,
    normalize_windows_fs_path, parse_app_manifest, parse_appinfo_localized_bytes,
    parse_library_folders, parse_non_steam_shortcuts, parse_shortcuts_vdf_bytes, parse_vdf,
    path_under, pinyin_full, pinyin_initials, resolve_game, same_windows_path, scan_steam_games,
    steam_hotwords_from_library,
};

fn unique_temp_dir(label: &str) -> PathBuf {
    let base = option_env!("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = base.join(format!(
        "va_plugin_steam_{label}_{}_{}",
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

/// Build binary VDF bytes for `shortcuts.vdf` testing.
fn encode_shortcut_vdf(
    appid: i32,
    app_name: &str,
    exe: &str,
    start_dir: &str,
    is_hidden: i32,
) -> Vec<u8> {
    let mut buf = Vec::new();
    let push_cstr = |b: &mut Vec<u8>, s: &str| {
        b.extend_from_slice(s.as_bytes());
        b.push(0);
    };
    // "shortcuts" { "0" { ... } }
    buf.push(0x00);
    push_cstr(&mut buf, "shortcuts");
    buf.push(0x00);
    push_cstr(&mut buf, "0");

    buf.push(0x02);
    push_cstr(&mut buf, "appid");
    buf.extend_from_slice(&appid.to_le_bytes());

    buf.push(0x01);
    push_cstr(&mut buf, "AppName");
    push_cstr(&mut buf, app_name);

    buf.push(0x01);
    push_cstr(&mut buf, "Exe");
    push_cstr(&mut buf, exe);

    buf.push(0x01);
    push_cstr(&mut buf, "StartDir");
    push_cstr(&mut buf, start_dir);

    buf.push(0x02);
    push_cstr(&mut buf, "IsHidden");
    buf.extend_from_slice(&is_hidden.to_le_bytes());

    // nested empty "tags" map
    buf.push(0x00);
    push_cstr(&mut buf, "tags");
    buf.push(0x08);

    buf.push(0x08); // end "0"
    buf.push(0x08); // end "shortcuts"
    buf.push(0x08); // end root
    buf
}

/// Build synthetic v29 `appinfo.vdf` (magic `0x07564429` with string table).
fn encode_appinfo_v29(appid: u32, primary_name: &str, schinese: &str) -> Vec<u8> {
    let strings = ["appinfo", "common", "name", "name_localized", "schinese"];
    let mut entry_body = Vec::new();
    // 60-byte v28/v29 entry header padding
    entry_body.extend_from_slice(&[0u8; 60]);
    // map "appinfo" (idx 0)
    entry_body.push(0x00);
    entry_body.extend_from_slice(&0u32.to_le_bytes());
    // map "common" (idx 1)
    entry_body.push(0x00);
    entry_body.extend_from_slice(&1u32.to_le_bytes());
    // str "name" (idx 2)
    entry_body.push(0x01);
    entry_body.extend_from_slice(&2u32.to_le_bytes());
    entry_body.extend_from_slice(primary_name.as_bytes());
    entry_body.push(0);
    // map "name_localized" (idx 3)
    entry_body.push(0x00);
    entry_body.extend_from_slice(&3u32.to_le_bytes());
    // str "schinese" (idx 4)
    entry_body.push(0x01);
    entry_body.extend_from_slice(&4u32.to_le_bytes());
    entry_body.extend_from_slice(schinese.as_bytes());
    entry_body.push(0);
    // close name_localized, common, appinfo, root
    entry_body.extend_from_slice(&[0x08, 0x08, 0x08, 0x08]);

    // Header: magic (4) + universe (4) + string_table_offset (8) = 16 bytes
    // Entry: appid (4) + size (4) + body + terminator appid=0 (4)
    let table_offset = (16 + 4 + 4 + entry_body.len() + 4) as i64;
    let mut data = Vec::new();
    data.extend_from_slice(&0x0756_4429u32.to_le_bytes());
    data.extend_from_slice(&1u32.to_le_bytes());
    data.extend_from_slice(&table_offset.to_le_bytes());
    data.extend_from_slice(&appid.to_le_bytes());
    data.extend_from_slice(&(entry_body.len() as u32).to_le_bytes());
    data.extend_from_slice(&entry_body);
    data.extend_from_slice(&0u32.to_le_bytes());

    // String table
    data.extend_from_slice(&(strings.len() as u32).to_le_bytes());
    for s in strings {
        data.extend_from_slice(s.as_bytes());
        data.push(0);
    }
    data
}

#[test]
fn vdf_parser_handles_nested_escapes_comments_and_ci_lookup() {
    let raw = "\u{FEFF}// leading comment
\"RootKey\"
{
    // inline comment
    \"Path\"      \"D:\\\\SteamLibrary\\\\Games\"
    \"Quote\"     \"He said \\\"Hi\\\"\\nLine2\\tEnd\"
    \"Nested\"
    {
        \"InnerKey\" \"42\"
    }
}
";
    let parsed = parse_vdf(raw).expect("valid vdf");
    let root = parsed.get_ci("rootkey").expect("case-insensitive lookup");
    assert_eq!(root.get_str_ci("path"), Some(r"D:\SteamLibrary\Games"));
    assert_eq!(root.get_str_ci("quote"), Some("He said \"Hi\"\nLine2\tEnd"));
    assert_eq!(
        root.get_ci("nested").and_then(|n| n.get_str_ci("innerkey")),
        Some("42")
    );
    assert!(matches!(root.get_ci("nested"), Some(VdfNode::Map(_))));
}

#[test]
fn vdf_parser_rejects_malformed_inputs() {
    assert!(parse_vdf("\"unterminated").is_err());
    assert!(parse_vdf("\"a\" { \"b\" \"c\"").is_err());
    assert!(parse_vdf("\"a\" }").is_err());
    assert!(parse_vdf("\"key_without_value\"").is_err());
}

#[test]
fn libraryfolders_supports_modern_and_legacy_formats_and_blocks_unc() {
    let modern = r#"
    "libraryfolders"
    {
        "0"
        {
            "path"      "C:\\Program Files (x86)\\Steam"
            "label"     ""
            "apps"
            {
                "1245620" "12345"
            }
        }
        "1"
        {
            "path"      "D:\\SteamLibrary"
        }
        "2"
        {
            "path"      "\\\\nas\\SteamShare"
        }
        "3"
        {
            "path"      "d:/steamlibrary/"
        }
    }
    "#;
    let libs = parse_library_folders(modern).expect("modern libraryfolders");
    assert_eq!(
        libs,
        vec![
            PathBuf::from(r"C:\Program Files (x86)\Steam"),
            PathBuf::from(r"D:\SteamLibrary"),
        ]
    );

    let legacy = r#"
    "LibraryFolders"
    {
        "TimeNextStatsReport" "1600000000"
        "ContentStatsID"      "-12345"
        "1"                   "E:\\LegacySteam"
        "2"                   "//server/share"
    }
    "#;
    let legacy_libs = parse_library_folders(legacy).expect("legacy libraryfolders");
    assert_eq!(legacy_libs, vec![PathBuf::from(r"E:\LegacySteam")]);
}

#[test]
fn app_manifest_parses_standard_fields_and_rejects_invalid_appid() {
    let acf = r#"
    "AppState"
    {
        "appid"         "1245620"
        "Universe"      "1"
        "name"          "ELDEN RING"
        "StateFlags"    "4"
        "installdir"    "ELDEN RING"
        "LastPlayed"    "1710000000"
    }
    "#;
    let m = parse_app_manifest(acf).expect("valid acf");
    assert_eq!(m.appid, "1245620");
    assert_eq!(m.name, "ELDEN RING");
    assert_eq!(m.installdir, "ELDEN RING");
    assert_eq!(m.state_flags, Some(4));
    assert_eq!(m.last_played, Some(1710000000));

    let bad = r#"
    "AppState"
    {
        "appid" "abc"
        "name"  "Broken"
    }
    "#;
    assert!(parse_app_manifest(bad).is_err());
}

#[test]
fn binary_appinfo_and_shortcuts_vdf_match_python_behavior() {
    let expanded = expand_localized_aliases(
        &[
            "鲁特里一家死了（The Roottrees are Dead）".into(),
            "Wallpaper Engine：壁纸引擎".into(),
        ],
        "The Roottrees are Dead",
    );
    assert!(expanded.contains(&"鲁特里一家死了".to_string()));
    assert!(expanded.contains(&"壁纸引擎".to_string()));

    let appinfo_bytes = encode_appinfo_v29(
        2754380,
        "The Roottrees are Dead",
        "鲁特里一家死了（The Roottrees are Dead）",
    );
    let wanted: BTreeSet<u32> = [2754380].into_iter().collect();
    let localized = parse_appinfo_localized_bytes(&appinfo_bytes, &wanted);
    let aliases = localized.get(&2754380).expect("localized entry");
    assert!(aliases.contains(&"鲁特里一家死了".to_string()));

    let raw_appid = -1284856508i32;
    let sc_bytes = encode_shortcut_vdf(
        raw_appid,
        "时之笛",
        r#""E:\Zelda\hookshot.exe""#,
        r#"E:\Zelda\"#,
        0,
    );
    let shortcuts = parse_shortcuts_vdf_bytes(&sc_bytes).expect("shortcuts parse");
    assert_eq!(shortcuts.len(), 1);
    assert_eq!(shortcuts[0].name, "时之笛");
    assert_eq!(shortcuts[0].exe, r"E:\Zelda\hookshot.exe");
    let expected_short = raw_appid as u32;
    assert_eq!(shortcuts[0].short_appid, expected_short);
    assert_eq!(
        shortcuts[0].long_rungameid,
        ((expected_short as u64) << 32) | 0x0200_0000
    );

    // Hidden shortcut is skipped
    let hidden_bytes = encode_shortcut_vdf(1234, "隐藏游戏", r"C:\a.exe", r"C:\", 1);
    assert!(parse_shortcuts_vdf_bytes(&hidden_bytes).unwrap().is_empty());

    // UNC shortcut is skipped
    let unc_bytes = encode_shortcut_vdf(1234, "网络游戏", r"\\nas\share\a.exe", r"\\nas\share", 0);
    assert!(parse_shortcuts_vdf_bytes(&unc_bytes).unwrap().is_empty());
}

#[test]
fn game_matching_covers_exact_chinese_english_pinyin_ambiguous_and_not_found() {
    let games = vec![
        SteamGame {
            appid: "1245620".into(),
            name: "ELDEN RING".into(),
            installdir: "ELDEN RING".into(),
            library_path: PathBuf::from(r"D:\Steam"),
            install_path: PathBuf::from(r"D:\Steam\steamapps\common\ELDEN RING"),
            aliases: vec!["艾尔登法环".into()],
        },
        SteamGame {
            appid: "2358720".into(),
            name: "黑神话：悟空".into(),
            installdir: "BlackMythWukong".into(),
            library_path: PathBuf::from(r"D:\Steam"),
            install_path: PathBuf::from(r"D:\Steam\steamapps\common\BlackMythWukong"),
            aliases: vec!["黑神话悟空".into(), "Black Myth: Wukong".into()],
        },
        SteamGame {
            appid: "335300".into(),
            name: "DARK SOULS II".into(),
            installdir: "Dark Souls II".into(),
            library_path: PathBuf::from(r"D:\Steam"),
            install_path: PathBuf::from(r"D:\Steam\steamapps\common\Dark Souls II"),
            aliases: Vec::new(),
        },
        SteamGame {
            appid: "374320".into(),
            name: "DARK SOULS III".into(),
            installdir: "DARK SOULS III".into(),
            library_path: PathBuf::from(r"D:\Steam"),
            install_path: PathBuf::from(r"D:\Steam\steamapps\common\DARK SOULS III"),
            aliases: Vec::new(),
        },
    ];

    assert_eq!(pinyin_full("黑神话悟空"), "heishenhuawukong");
    assert_eq!(pinyin_initials("黑神话悟空"), "hshwk");

    // Exact English
    match resolve_game("Elden Ring", &games) {
        GameMatchOutcome::Matched(m) => assert_eq!(m.game.appid, "1245620"),
        other => panic!("expected exact English match, got {other:?}"),
    }

    // Exact Chinese alias & builtin nickname
    match resolve_game("艾尔登法环", &games) {
        GameMatchOutcome::Matched(m) => assert_eq!(m.game.appid, "1245620"),
        other => panic!("expected Chinese alias match, got {other:?}"),
    }
    match resolve_game("老头环", &games) {
        GameMatchOutcome::Matched(m) => assert_eq!(m.game.appid, "1245620"),
        other => panic!("expected builtin nickname match, got {other:?}"),
    }

    // Pinyin homophone (爱尔登法环 -> 艾尔登法环)
    match resolve_game("爱尔登法环", &games) {
        GameMatchOutcome::Matched(m) => {
            assert_eq!(m.game.appid, "1245620");
            assert!(m.score >= 80.0);
        }
        other => panic!("expected pinyin homophone match, got {other:?}"),
    }

    // Pinyin initials (hshwk -> 黑神话悟空)
    match resolve_game("hshwk", &games) {
        GameMatchOutcome::Matched(m) => assert_eq!(m.game.appid, "2358720"),
        other => panic!("expected pinyin initials match, got {other:?}"),
    }

    // Ambiguous query
    match resolve_game("Dark Souls", &games) {
        GameMatchOutcome::Ambiguous(list) => {
            assert_eq!(list.len(), 2);
            let ids: BTreeSet<String> = list.into_iter().map(|m| m.game.appid).collect();
            assert!(ids.contains("335300") && ids.contains("374320"));
        }
        other => panic!("expected ambiguous match, got {other:?}"),
    }

    // Not found
    assert_eq!(
        resolve_game("完全不存在的游戏名XYZ", &games),
        GameMatchOutcome::NotFound
    );
    assert!(match_games("   ", &games, 4).is_empty());

    // Direct query matcher
    assert!(matches_game_query(
        "鲁特里一家死了",
        &["鲁特里一家死了".into(), "The Roottrees are Dead".into()]
    ));
    assert!(!matches_game_query(
        "微信",
        &["鲁特里一家死了".into(), "The Roottrees are Dead".into()]
    ));
}

#[test]
fn path_matching_and_temp_library_scan_and_hotwords_work() {
    assert!(path_under(
        r"D:\Steam\steamapps\common\EldenRing\Game\eldenring.exe",
        Path::new(r"d:/steam/steamapps/common/eldenring")
    ));
    assert!(!path_under(
        r"D:\Steam\steamapps\common\EldenRing2\eldenring.exe",
        Path::new(r"D:\Steam\steamapps\common\EldenRing")
    ));
    assert!(same_windows_path(
        r"E:/Zelda/hookshot.exe",
        r"e:\zelda\hookshot.exe"
    ));

    let temp = TempDirGuard(unique_temp_dir("scan"));
    let steam_root = temp.0.join("Steam");
    let extra_lib = temp.0.join("ExtraLibrary");
    fs::create_dir_all(
        steam_root
            .join("steamapps")
            .join("common")
            .join("EldenRing"),
    )
    .unwrap();
    fs::create_dir_all(
        extra_lib
            .join("steamapps")
            .join("common")
            .join("BlackMythWukong"),
    )
    .unwrap();
    fs::create_dir_all(steam_root.join("appcache")).unwrap();
    fs::create_dir_all(steam_root.join("userdata").join("999").join("config")).unwrap();
    fs::write(steam_root.join("steam.exe"), b"MZ").unwrap();

    let vdf_text = format!(
        "\"libraryfolders\"\n{{\n  \"0\" {{ \"path\" \"{}\" }}\n  \"1\" {{ \"path\" \"{}\" }}\n}}\n",
        steam_root.to_string_lossy().replace('\\', "\\\\"),
        extra_lib.to_string_lossy().replace('\\', "\\\\"),
    );
    fs::write(
        steam_root.join("steamapps").join("libraryfolders.vdf"),
        vdf_text,
    )
    .unwrap();

    fs::write(
        steam_root.join("steamapps").join("appmanifest_1245620.acf"),
        r#""AppState" { "appid" "1245620" "name" "ELDEN RING" "installdir" "EldenRing" "StateFlags" "4" }"#,
    )
    .unwrap();
    fs::write(
        extra_lib.join("steamapps").join("appmanifest_2358720.acf"),
        r#""AppState" { "appid" "2358720" "name" "Black Myth: Wukong" "installdir" "BlackMythWukong" }"#,
    )
    .unwrap();
    fs::write(
        steam_root.join("appcache").join("appinfo.vdf"),
        encode_appinfo_v29(1245620, "ELDEN RING", "艾尔登法环"),
    )
    .unwrap();
    fs::write(
        steam_root
            .join("userdata")
            .join("999")
            .join("config")
            .join("shortcuts.vdf"),
        encode_shortcut_vdf(10001, "时之笛", r"E:\Zelda\hookshot.exe", r"E:\Zelda", 0),
    )
    .unwrap();

    let games = scan_steam_games(&steam_root);
    assert_eq!(games.len(), 2);
    let elden = games.iter().find(|g| g.appid == "1245620").unwrap();
    assert_eq!(elden.display_name(), "艾尔登法环");
    assert_eq!(
        elden.install_path,
        steam_root.join("steamapps/common/EldenRing")
    );

    let shortcuts = parse_non_steam_shortcuts(&steam_root);
    assert_eq!(shortcuts.len(), 1);
    assert_eq!(shortcuts[0].name, "时之笛");

    // Foreground exe under install_path detects active game even if RunningAppID == 0
    let reg = SteamRegistryInfo {
        steam_path: Some(steam_root.clone()),
        steam_exe: Some(steam_root.join("steam.exe")),
        running_appid: 0,
        big_picture_in_foreground: false,
        active_process_pid: 1234,
    };
    let fg_game_win = WindowInfo {
        hwnd: 77,
        pid: 777,
        exe_name: "eldenring.exe".into(),
        exe_path: steam_root
            .join("steamapps/common/EldenRing/eldenring.exe")
            .to_string_lossy()
            .into_owned(),
        title: "ELDEN RING".into(),
        is_fullscreen: true,
        ..WindowInfo::default()
    };
    let detected = detect_running_game(&reg, &fg_game_win, &games, &shortcuts).expect("in game");
    assert_eq!(detected.display_name, "艾尔登法环");
    assert_eq!(detected.appid, Some(1245620));

    // Hotwords export includes English names, localized names, nicknames, and shortcuts
    let hotwords = steam_hotwords_from_library(&games, &shortcuts);
    assert!(hotwords.contains(&"ELDEN RING".to_string()));
    assert!(hotwords.contains(&"艾尔登法环".to_string()));
    assert!(hotwords.contains(&"黑神话悟空".to_string()));
    assert!(hotwords.contains(&"时之笛".to_string()));

    let locator = StaticSteamLocator::new(reg);
    let loc_hotwords = locator.steam_hotwords();
    assert_eq!(loc_hotwords, hotwords);
    let _sc: NonSteamShortcut = shortcuts[0].clone();
}

#[test]
fn resolve_steam_exe_normalizes_forward_slashes_from_registry() {
    let dir = unique_temp_dir("slash_norm");
    let _guard = TempDirGuard(dir.clone());
    let steam_exe = dir.join("steam.exe");
    fs::write(&steam_exe, b"MZ").unwrap();

    let forward_exe = steam_exe.to_string_lossy().replace('\\', "/");
    let forward_root = dir.to_string_lossy().replace('\\', "/");

    let reg_exe = SteamRegistryInfo {
        steam_path: Some(PathBuf::from(&forward_root)),
        steam_exe: Some(PathBuf::from(&forward_exe)),
        ..SteamRegistryInfo::default()
    };
    let resolved = reg_exe
        .resolve_steam_exe()
        .expect("resolve forward-slash SteamExe");
    assert!(
        !resolved.to_string_lossy().contains('/'),
        "resolved steam.exe must use Windows backslashes, got {}",
        resolved.display()
    );
    assert_eq!(resolved, steam_exe);

    let reg_root_only = SteamRegistryInfo {
        steam_path: Some(PathBuf::from(&forward_root)),
        steam_exe: None,
        ..SteamRegistryInfo::default()
    };
    let resolved_from_root = reg_root_only
        .resolve_steam_exe()
        .expect("resolve from forward-slash SteamPath");
    assert!(!resolved_from_root.to_string_lossy().contains('/'));
    assert_eq!(resolved_from_root, steam_exe);

    assert_eq!(
        normalize_windows_fs_path("d:/steam/steam.exe"),
        PathBuf::from(r"d:\steam\steam.exe")
    );
    assert_eq!(
        normalize_windows_fs_path("d:/steam/"),
        PathBuf::from(r"d:\steam")
    );
}
