//! Local Steam library discovery, Windows Registry locator, game matching,
//! foreground game detection, and dynamic hotwords export.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde::{Deserialize, Serialize};
use va_core::app_names::{name_key, rapidfuzz_ratio};
use va_core::contracts::{AppEntry, WindowInfo};
use va_core::normalize::normalize;
use va_core::pinyin::{is_cjk, lazy_pinyin};

use crate::vdf::{
    NonSteamShortcut, is_unc_path, parse_app_manifest, parse_appinfo_localized,
    parse_library_folders, parse_non_steam_shortcuts,
};

const NON_GAME_EXES: &[&str] = &[
    "explorer.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "python.exe",
    "pythonw.exe",
    "taskmgr.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
];

/// Supplementary Chinese nicknames for popular Steam games (used for fuzzy matching and ASR hotwords,
/// never overriding `display_name` when `appinfo.vdf` provides no localized name).
const BUILTIN_GAME_NICKNAMES: &[(&str, &[&str])] = &[
    ("1245620", &["艾尔登法环", "法环", "老头环"]),
    ("2358720", &["黑神话悟空", "黑神话", "黑猴"]),
    ("730", &["反恐精英", "反恐精英2", "CS2", "CSGO"]),
    ("570", &["刀塔", "刀塔2", "Dota2"]),
    ("1091500", &["赛博朋克2077", "赛博朋克", "2077"]),
    ("1086940", &["博德之门3", "博德之门"]),
    ("1174180", &["荒野大镖客2", "大镖客2", "大表哥2"]),
    ("413150", &["星露谷物语", "星露谷"]),
    ("367520", &["空洞骑士"]),
    ("1145360", &["哈迪斯", "黑帝斯"]),
    ("271590", &["侠盗猎车手5", "给他爱5", "GTA5"]),
    ("578080", &["绝地求生", "吃鸡", "PUBG"]),
    ("1172470", &["Apex英雄", "派派"]),
    ("814380", &["只狼", "只狼影逝二度"]),
    ("292030", &["巫师3", "巫师3狂猎"]),
    ("1623730", &["幻兽帕鲁", "帕鲁"]),
    ("553850", &["绝地潜兵2", "地狱潜兵2"]),
    ("431960", &["壁纸引擎", "小红车"]),
    ("105600", &["泰拉瑞亚"]),
    ("892970", &["英灵神殿"]),
    ("252490", &["腐蚀"]),
    ("1245620", &["Elden Ring"]),
];

/// Supplementary Chinese nicknames for a Steam AppID.
///
/// Merges the build-time distilled offline static table (top 3000+ titles keyed by
/// AppID) with legacy curated entries, preserving deterministic deduplicated order.
pub fn builtin_game_nicknames(appid: &str) -> Vec<&'static str> {
    let mut out: Vec<&'static str> = Vec::new();
    for name in crate::nicknames::steam_nicknames_for_appid(appid) {
        if !out.contains(name) {
            out.push(name);
        }
    }
    for &(id, names) in BUILTIN_GAME_NICKNAMES {
        if id == appid {
            for &name in names {
                if !out.contains(&name) {
                    out.push(name);
                }
            }
        }
    }
    out
}

/// Returns true if `exe_name` is a known desktop/system/Steam shell executable rather than a game.
pub fn is_non_game_exe(exe_name: &str) -> bool {
    let lower = exe_name.trim().to_lowercase();
    NON_GAME_EXES.contains(&lower.as_str())
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(is_cjk)
}

/// Full untoned ASCII pinyin string for text (e.g. `"黑神话"` -> `"heishenhua"`).
pub fn pinyin_full(text: &str) -> String {
    lazy_pinyin(text).concat().to_lowercase()
}

/// Pinyin initials for text (e.g. `"黑神话"` -> `"hsh"`).
pub fn pinyin_initials(text: &str) -> String {
    lazy_pinyin(text)
        .into_iter()
        .filter_map(|syl| syl.chars().next())
        .map(|ch| ch.to_ascii_lowercase())
        .collect()
}

/// Choose preferred display name (matches `plugins/steam/adapter.py::_display_name`).
pub fn display_name_for(primary: &str, aliases: &[String]) -> String {
    if let Some(cjk_short) = aliases
        .iter()
        .find(|a| has_cjk(a) && !a.contains('（') && !a.contains('('))
    {
        return cjk_short.clone();
    }
    if let Some(cjk_any) = aliases.iter().find(|a| has_cjk(a)) {
        return cjk_any.clone();
    }
    primary.to_string()
}

/// Installed Steam game parsed from `appmanifest_<appid>.acf` and `appinfo.vdf`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteamGame {
    pub appid: String,
    pub name: String,
    pub installdir: String,
    pub library_path: PathBuf,
    pub install_path: PathBuf,
    pub aliases: Vec<String>,
}

impl SteamGame {
    pub fn appid_u32(&self) -> Option<u32> {
        self.appid.parse::<u32>().ok()
    }

    pub fn display_name(&self) -> String {
        display_name_for(&self.name, &self.aliases)
    }

    /// All searchable names: display name, manifest name, localized aliases, and builtin nicknames.
    pub fn all_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = BTreeSet::new();
        let mut push = |value: &str| {
            let trimmed = value.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_lowercase()) {
                out.push(trimmed.to_string());
            }
        };
        let display = self.display_name();
        push(&display);
        push(&self.name);
        for alias in &self.aliases {
            push(alias);
        }
        for nick in builtin_game_nicknames(&self.appid) {
            push(nick);
        }
        out
    }

    /// Convert into an `AppEntry` compatible with `va_core` unified application retrieval and execution.
    pub fn to_app_entry(&self, steam_exe: &Path) -> AppEntry {
        let mut aliases = Vec::new();
        let mut seen = BTreeSet::new();
        seen.insert(self.name.to_lowercase());
        for a in &self.aliases {
            let t = a.trim();
            if !t.is_empty() && seen.insert(t.to_lowercase()) {
                aliases.push(t.to_string());
            }
        }
        for nick in builtin_game_nicknames(&self.appid) {
            if seen.insert(nick.to_lowercase()) {
                aliases.push(nick.to_string());
            }
        }
        AppEntry {
            key: self.name.to_lowercase(),
            name: self.name.clone(),
            argv: vec![
                steam_exe.to_string_lossy().into_owned(),
                "-applaunch".into(),
                self.appid.clone(),
            ],
            aliases,
            source: "steam".into(),
            identity_hint: format!("steam:{}", self.appid),
            personal_aliases: Vec::new(),
        }
    }
}

/// Snapshot of local Steam registry state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SteamRegistryInfo {
    pub steam_path: Option<PathBuf>,
    pub steam_exe: Option<PathBuf>,
    pub running_appid: u32,
    pub big_picture_in_foreground: bool,
    pub active_process_pid: u32,
}

/// Normalize a local Windows filesystem path from Steam registry values
/// (e.g. `HKCU\Software\Valve\Steam\SteamExe = "d:/steam/steam.exe"` -> `d:\steam\steam.exe`).
pub fn normalize_windows_fs_path(raw: &str) -> PathBuf {
    let mut normalized = raw.trim().replace('/', "\\");
    while normalized.len() > 3 && normalized.ends_with('\\') {
        normalized.pop();
    }
    PathBuf::from(normalized)
}

impl SteamRegistryInfo {
    /// Resolve validated local `steam.exe` path (rejecting UNC paths and non-existent files,
    /// and normalizing forward slashes from `HKCU\Software\Valve\Steam\SteamExe` to backslashes).
    pub fn resolve_steam_exe(&self) -> Option<PathBuf> {
        if let Some(exe) = &self.steam_exe {
            let raw = exe.to_string_lossy();
            if !raw.is_empty() && !is_unc_path(&raw) {
                let normalized = normalize_windows_fs_path(&raw);
                if normalized
                    .extension()
                    .and_then(|s| s.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
                    && normalized.is_file()
                {
                    return Some(normalized);
                }
            }
        }
        if let Some(root) = &self.steam_path {
            let raw = root.to_string_lossy();
            if !raw.is_empty() && !is_unc_path(&raw) {
                let candidate = normalize_windows_fs_path(&raw).join("steam.exe");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }
}

/// Injectable environment seam for reading Steam registry state, installed games,
/// Non-Steam shortcuts, and process elevation status.
pub trait SteamLocator: Send + Sync {
    fn read_registry(&self) -> SteamRegistryInfo;

    fn scan_games(&self, steam_root: &Path) -> Vec<SteamGame> {
        scan_steam_games(steam_root)
    }

    fn scan_shortcuts(&self, steam_root: &Path) -> Vec<NonSteamShortcut> {
        parse_non_steam_shortcuts(steam_root)
    }

    fn is_current_process_elevated(&self) -> bool {
        false
    }
}

/// Read-only local scan of `libraryfolders.vdf`, `appmanifest_*.acf`, and `appcache/appinfo.vdf`.
pub fn scan_steam_games(steam_root: &Path) -> Vec<SteamGame> {
    let root_str = steam_root.to_string_lossy();
    if root_str.is_empty() || is_unc_path(&root_str) {
        return Vec::new();
    }

    let mut libraries: Vec<PathBuf> = vec![steam_root.to_path_buf()];
    let mut seen_libs = BTreeSet::new();
    seen_libs.insert(norm_win_path_key(&root_str));

    let vdf_path = steam_root.join("steamapps").join("libraryfolders.vdf");
    if let Ok(text) = fs::read_to_string(&vdf_path)
        && let Ok(parsed_libs) = parse_library_folders(&text)
    {
        for lib in parsed_libs {
            let key = norm_win_path_key(&lib.to_string_lossy());
            if !key.is_empty() && seen_libs.insert(key) {
                libraries.push(lib);
            }
        }
    }

    let mut games_by_appid: BTreeMap<u32, SteamGame> = BTreeMap::new();
    let mut wanted_appids = BTreeSet::new();

    for lib in &libraries {
        let steamapps = lib.join("steamapps");
        if !steamapps.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&steamapps) else {
            continue;
        };
        let mut manifests: Vec<PathBuf> = entries
            .filter_map(|e| e.ok().map(|d| d.path()))
            .filter(|p| {
                p.is_file()
                    && p.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                        let lower = n.to_ascii_lowercase();
                        lower.starts_with("appmanifest_") && lower.ends_with(".acf")
                    })
            })
            .collect();
        manifests.sort();

        for manifest_path in manifests {
            let Ok(text) = fs::read_to_string(&manifest_path) else {
                continue;
            };
            let Ok(manifest) = parse_app_manifest(&text) else {
                continue;
            };
            let Ok(appid_num) = manifest.appid.parse::<u32>() else {
                continue;
            };
            let install_path = if manifest.installdir.is_empty() {
                steamapps.clone()
            } else {
                steamapps.join("common").join(&manifest.installdir)
            };
            wanted_appids.insert(appid_num);
            games_by_appid.insert(
                appid_num,
                SteamGame {
                    appid: manifest.appid,
                    name: manifest.name,
                    installdir: manifest.installdir,
                    library_path: lib.clone(),
                    install_path,
                    aliases: Vec::new(),
                },
            );
        }
    }

    let localized = parse_appinfo_localized(
        &steam_root.join("appcache").join("appinfo.vdf"),
        &wanted_appids,
    );
    for (appid, aliases) in localized {
        if let Some(game) = games_by_appid.get_mut(&appid) {
            game.aliases = aliases;
        }
    }

    games_by_appid.into_values().collect()
}

/// Enumerate Steam games + Non-Steam shortcuts as `AppEntry` records for `va_core::contracts::IndexSnapshot`.
pub fn enumerate_steam_app_entries(locator: &dyn SteamLocator) -> Vec<AppEntry> {
    let reg = locator.read_registry();
    let Some(steam_exe) = reg.resolve_steam_exe() else {
        return Vec::new();
    };
    let Some(steam_root) = reg.steam_path.as_deref() else {
        return Vec::new();
    };
    let mut apps: Vec<AppEntry> = locator
        .scan_games(steam_root)
        .into_iter()
        .map(|g| g.to_app_entry(&steam_exe))
        .collect();

    let exe_str = steam_exe.to_string_lossy().into_owned();
    for sc in locator.scan_shortcuts(steam_root) {
        apps.push(AppEntry {
            key: sc.name.to_lowercase(),
            name: sc.name,
            argv: vec![
                exe_str.clone(),
                "--".into(),
                format!("steam://rungameid/{}", sc.long_rungameid),
            ],
            aliases: Vec::new(),
            source: "steam".into(),
            identity_hint: format!("steam_shortcut:{}", sc.short_appid),
            personal_aliases: Vec::new(),
        });
    }
    apps
}

/// Export deduplicated Steam game names, localized aliases, shortcuts, and common nicknames
/// for StreamingZipformer dynamic hotword boosting.
pub fn steam_hotwords_from_library(
    games: &[SteamGame],
    shortcuts: &[NonSteamShortcut],
) -> Vec<String> {
    let mut words = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |value: &str| {
        let trimmed = value.trim();
        if !trimmed.is_empty() && seen.insert(trimmed.to_lowercase()) {
            words.push(trimmed.to_string());
        }
    };

    for game in games {
        for name in game.all_names() {
            push(&name);
        }
    }
    for sc in shortcuts {
        push(&sc.name);
    }
    words
}

// ---------------------------------------------------------------------------
// Path comparison & active game detection
// ---------------------------------------------------------------------------

fn win_path_segments(raw: &str) -> Vec<String> {
    let normalized = raw.trim().replace('/', "\\");
    let mut parts = Vec::new();
    for seg in normalized.split('\\') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if parts.len() > 1 {
                parts.pop();
            }
            continue;
        }
        parts.push(seg.to_lowercase());
    }
    parts
}

fn norm_win_path_key(raw: &str) -> String {
    win_path_segments(raw).join("\\")
}

/// Returns true if Windows path `child` equals or is located inside directory `parent`.
pub fn path_under(child: &str, parent: &Path) -> bool {
    let parent_str = parent.to_string_lossy();
    if child.trim().is_empty() || parent_str.trim().is_empty() {
        return false;
    }
    let c = win_path_segments(child);
    let p = win_path_segments(&parent_str);
    !p.is_empty() && c.len() >= p.len() && c[..p.len()] == p[..]
}

/// Case-insensitive normalized Windows path equality.
pub fn same_windows_path(a: &str, b: &str) -> bool {
    if a.trim().is_empty() || b.trim().is_empty() {
        return false;
    }
    norm_win_path_key(a) == norm_win_path_key(b)
}

/// Resolved currently running Steam or Non-Steam game metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunningGameInfo {
    pub display_name: String,
    pub all_names: Vec<String>,
    pub target_path: String,
    pub appid: Option<u32>,
}

/// Detect the active Steam or Non-Steam game from registry `RunningAppID`,
/// Non-Steam shortcut executable path, or installed Steam game `install_path`.
pub fn detect_running_game(
    reg: &SteamRegistryInfo,
    window: &WindowInfo,
    games: &[SteamGame],
    shortcuts: &[NonSteamShortcut],
) -> Option<RunningGameInfo> {
    if reg.running_appid > 0 {
        let appid_str = reg.running_appid.to_string();
        if let Some(game) = games.iter().find(|g| g.appid == appid_str) {
            return Some(RunningGameInfo {
                display_name: game.display_name(),
                all_names: game.all_names(),
                target_path: game.install_path.to_string_lossy().into_owned(),
                appid: Some(reg.running_appid),
            });
        }
        if let Some(sc) = shortcuts
            .iter()
            .find(|s| s.short_appid == reg.running_appid)
        {
            let target_path = if window.hwnd > 0
                && !window.exe_path.is_empty()
                && !is_non_game_exe(&window.exe_name)
                && (same_windows_path(&sc.exe, &window.exe_path)
                    || (win_path_segments(&sc.start_dir).len() >= 2
                        && path_under(&window.exe_path, Path::new(&sc.start_dir))))
            {
                window.exe_path.clone()
            } else if !sc.exe.is_empty() {
                sc.exe.clone()
            } else {
                sc.start_dir.clone()
            };
            return Some(RunningGameInfo {
                display_name: sc.name.clone(),
                all_names: vec![sc.name.clone()],
                target_path,
                appid: Some(reg.running_appid),
            });
        }
        return Some(RunningGameInfo {
            display_name: "当前游戏".into(),
            all_names: Vec::new(),
            target_path: String::new(),
            appid: Some(reg.running_appid),
        });
    }

    if window.hwnd > 0 && !window.exe_path.is_empty() {
        for sc in shortcuts {
            if !sc.exe.is_empty() && same_windows_path(&sc.exe, &window.exe_path) {
                return Some(RunningGameInfo {
                    display_name: sc.name.clone(),
                    all_names: vec![sc.name.clone()],
                    target_path: sc.exe.clone(),
                    appid: None,
                });
            }
        }
        if !is_non_game_exe(&window.exe_name) {
            for sc in shortcuts {
                if win_path_segments(&sc.start_dir).len() >= 2
                    && path_under(&window.exe_path, Path::new(&sc.start_dir))
                {
                    return Some(RunningGameInfo {
                        display_name: sc.name.clone(),
                        all_names: vec![sc.name.clone()],
                        target_path: window.exe_path.clone(),
                        appid: None,
                    });
                }
            }
            for game in games {
                if !game.installdir.is_empty() && path_under(&window.exe_path, &game.install_path) {
                    return Some(RunningGameInfo {
                        display_name: game.display_name(),
                        all_names: game.all_names(),
                        target_path: game.install_path.to_string_lossy().into_owned(),
                        appid: game.appid_u32(),
                    });
                }
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Game name matching engine
// ---------------------------------------------------------------------------

/// Check whether a spoken game query matches any candidate name/alias
/// (exact mirror of `plugins/steam/adapter.py::_matches_game_query`, plus pinyin initials).
pub fn matches_game_query(query: &str, candidates: &[String]) -> bool {
    let cleaned = normalize(query);
    let q = name_key(if cleaned.is_empty() { query } else { &cleaned });
    if q.is_empty() {
        return false;
    }
    let q_len = q.chars().count();
    let q_cjk = has_cjk(&q);
    let q_py = if q_cjk {
        pinyin_full(&q)
    } else {
        String::new()
    };

    for cand in candidates {
        let c = name_key(cand);
        if c.is_empty() {
            continue;
        }
        if q == c || (q_len >= 2 && (c.contains(&q) || q.contains(&c))) {
            return true;
        }
        if rapidfuzz_ratio(&q, &c) >= 65.0 {
            return true;
        }
        if q_cjk && q_len >= 2 && has_cjk(&c) {
            let c_py = pinyin_full(&c);
            if rapidfuzz_ratio(&q_py, &c_py) >= 80.0 {
                return true;
            }
        }
        if !q_cjk && q_len >= 3 && has_cjk(&c) && q.chars().all(|ch| ch.is_ascii_alphabetic()) {
            let initials = pinyin_initials(&c);
            if !initials.is_empty() && initials == q {
                return true;
            }
        }
    }
    false
}

/// Ranked game match result.
#[derive(Debug, Clone, PartialEq)]
pub struct GameMatch {
    pub game: SteamGame,
    pub score: f64,
    pub exact: bool,
    pub matched_label: String,
    pub basis: String,
}

/// High-level disambiguation outcome for a spoken Steam game query.
#[derive(Debug, Clone, PartialEq)]
pub enum GameMatchOutcome {
    Matched(GameMatch),
    Ambiguous(Vec<GameMatch>),
    NotFound,
}

/// Rank installed Steam games against a spoken query using normalization, exact/alias,
/// substring, pinyin full + initials, and `rapidfuzz_ratio` fuzzy similarity.
pub fn match_games(query: &str, games: &[SteamGame], limit: usize) -> Vec<GameMatch> {
    let normalized = normalize(query);
    let q = name_key(if normalized.is_empty() {
        query
    } else {
        &normalized
    });
    if q.is_empty() || limit == 0 {
        return Vec::new();
    }
    let q_len = q.chars().count();
    let q_cjk = has_cjk(&q);
    let q_py = if q_cjk {
        pinyin_full(&q)
    } else {
        String::new()
    };
    let q_ascii_alpha = !q_cjk && q_len >= 3 && q.chars().all(|ch| ch.is_ascii_alphabetic());

    let mut ranked = Vec::new();
    for game in games {
        let mut best: Option<GameMatch> = None;
        for label in game.all_names() {
            let c = name_key(&label);
            if c.is_empty() {
                continue;
            }
            let mut exact = false;
            let mut score = rapidfuzz_ratio(&q, &c);
            let mut basis = "fuzzy";

            if q == c {
                exact = true;
                score = 100.0;
                basis = if label.eq_ignore_ascii_case(&game.name) {
                    "exact"
                } else {
                    "alias"
                };
            } else if q_len >= 2 && (c.contains(&q) || q.contains(&c)) {
                let sub_score = if q_cjk { 95.0 } else { 88.0 };
                if sub_score > score {
                    score = sub_score;
                    basis = "substring";
                }
            }

            if !exact && q_cjk && q_len >= 2 && has_cjk(&c) {
                let c_py = pinyin_full(&c);
                let py_score = rapidfuzz_ratio(&q_py, &c_py);
                if py_score >= 80.0 && py_score > score {
                    score = py_score.min(99.0);
                    basis = "pinyin";
                }
            }

            if !exact && q_ascii_alpha && has_cjk(&c) {
                let initials = pinyin_initials(&c);
                if !initials.is_empty() && initials == q && score < 90.0 {
                    score = 90.0;
                    basis = "pinyin_initials";
                }
            }

            let candidate = GameMatch {
                game: game.clone(),
                score,
                exact,
                matched_label: label,
                basis: basis.to_string(),
            };
            let is_better = match &best {
                None => true,
                Some(prev) => {
                    (candidate.exact, candidate.score).partial_cmp(&(prev.exact, prev.score))
                        == Some(std::cmp::Ordering::Greater)
                }
            };
            if is_better {
                best = Some(candidate);
            }
        }
        if let Some(m) = best
            && (m.exact || m.score >= 65.0)
        {
            ranked.push(m);
        }
    }

    ranked.sort_by(|a, b| {
        (!a.exact)
            .cmp(&(!b.exact))
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.game.name.to_lowercase().cmp(&b.game.name.to_lowercase()))
            .then_with(|| a.game.appid.cmp(&b.game.appid))
    });
    ranked.truncate(limit);
    ranked
}

/// Resolve a spoken game query into a single confident match, an ambiguous list, or `NotFound`.
pub fn resolve_game(query: &str, games: &[SteamGame]) -> GameMatchOutcome {
    let matches = match_games(query, games, 5);
    if matches.is_empty() {
        return GameMatchOutcome::NotFound;
    }
    let exact: Vec<GameMatch> = matches.iter().filter(|m| m.exact).cloned().collect();
    if exact.len() == 1 {
        return GameMatchOutcome::Matched(exact.into_iter().next().unwrap());
    }
    if exact.len() > 1 {
        return GameMatchOutcome::Ambiguous(exact);
    }
    if matches.len() == 1 {
        if matches[0].score >= 75.0 {
            return GameMatchOutcome::Matched(matches.into_iter().next().unwrap());
        }
        return GameMatchOutcome::Ambiguous(matches);
    }
    // Multiple fuzzy/substring matches: accept top match only if clearly separated.
    if matches[0].score >= 85.0 && (matches[0].score - matches[1].score) >= 8.0 {
        return GameMatchOutcome::Matched(matches.into_iter().next().unwrap());
    }
    GameMatchOutcome::Ambiguous(matches)
}

// ---------------------------------------------------------------------------
// Injectable static locator for deterministic unit/integration tests
// ---------------------------------------------------------------------------

/// Thread-safe injectable `SteamLocator` for tests and offline tooling.
#[derive(Debug, Default)]
pub struct StaticSteamLocator {
    registry: RwLock<SteamRegistryInfo>,
    games_override: RwLock<Option<Vec<SteamGame>>>,
    shortcuts_override: RwLock<Option<Vec<NonSteamShortcut>>>,
    elevated: RwLock<bool>,
}

impl StaticSteamLocator {
    pub fn new(registry: SteamRegistryInfo) -> Self {
        Self {
            registry: RwLock::new(registry),
            games_override: RwLock::new(None),
            shortcuts_override: RwLock::new(None),
            elevated: RwLock::new(false),
        }
    }

    pub fn set_registry(&self, registry: SteamRegistryInfo) {
        *self.registry.write().unwrap_or_else(|e| e.into_inner()) = registry;
    }

    pub fn set_running_appid(&self, appid: u32) {
        self.registry
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .running_appid = appid;
    }

    pub fn set_big_picture_in_foreground(&self, active: bool) {
        self.registry
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .big_picture_in_foreground = active;
    }

    pub fn set_games_override(&self, games: Option<Vec<SteamGame>>) {
        *self
            .games_override
            .write()
            .unwrap_or_else(|e| e.into_inner()) = games;
    }

    pub fn set_shortcuts_override(&self, shortcuts: Option<Vec<NonSteamShortcut>>) {
        *self
            .shortcuts_override
            .write()
            .unwrap_or_else(|e| e.into_inner()) = shortcuts;
    }

    pub fn set_elevated(&self, elevated: bool) {
        *self.elevated.write().unwrap_or_else(|e| e.into_inner()) = elevated;
    }

    /// Export installed Steam game names & aliases as hotwords.
    pub fn steam_hotwords(&self) -> Vec<String> {
        let reg = self.read_registry();
        let Some(root) = reg.steam_path.as_deref() else {
            return Vec::new();
        };
        let games = self.scan_games(root);
        let shortcuts = self.scan_shortcuts(root);
        steam_hotwords_from_library(&games, &shortcuts)
    }
}

impl SteamLocator for StaticSteamLocator {
    fn read_registry(&self) -> SteamRegistryInfo {
        self.registry
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn scan_games(&self, steam_root: &Path) -> Vec<SteamGame> {
        if let Some(games) = self
            .games_override
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return games.clone();
        }
        scan_steam_games(steam_root)
    }

    fn scan_shortcuts(&self, steam_root: &Path) -> Vec<NonSteamShortcut> {
        if let Some(shortcuts) = self
            .shortcuts_override
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
        {
            return shortcuts.clone();
        }
        parse_non_steam_shortcuts(steam_root)
    }

    fn is_current_process_elevated(&self) -> bool {
        *self.elevated.read().unwrap_or_else(|e| e.into_inner())
    }
}

// ---------------------------------------------------------------------------
// Native Windows Registry + Elevation Locator
// ---------------------------------------------------------------------------

/// Native Windows `SteamLocator` backed by read-only Registry queries
/// (`HKCU\Software\Valve\Steam`, `HKCU\Software\Valve\Steam\ActiveProcess`,
/// `HKLM\SOFTWARE\WOW6432Node\Valve\Steam`) and process token elevation probe.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsSteamLocator;

impl WindowsSteamLocator {
    pub fn new() -> Self {
        Self
    }

    /// Export installed Steam game names & aliases as hotwords.
    pub fn steam_hotwords(&self) -> Vec<String> {
        let reg = self.read_registry();
        let Some(root) = reg.steam_path.as_deref() else {
            return Vec::new();
        };
        let games = self.scan_games(root);
        let shortcuts = self.scan_shortcuts(root);
        steam_hotwords_from_library(&games, &shortcuts)
    }
}

#[cfg(windows)]
mod win_impl {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
    };
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_DWORD, REG_EXPAND_SZ, REG_SZ,
        REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW, RegQueryValueExW,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::PCWSTR;

    use super::SteamRegistryInfo;

    struct RegKeyGuard(HKEY);

    impl Drop for RegKeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    struct HandleGuard(HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide(s: &str) -> Vec<u16> {
        OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn open_key(root: HKEY, subkey: &str) -> Option<RegKeyGuard> {
        let wide = to_wide(subkey);
        let mut hkey = HKEY::default();
        let status = unsafe { RegOpenKeyExW(root, PCWSTR(wide.as_ptr()), 0, KEY_READ, &mut hkey) };
        if status == ERROR_SUCCESS {
            Some(RegKeyGuard(hkey))
        } else {
            None
        }
    }

    fn query_string(key: HKEY, value_name: &str) -> Option<String> {
        let wide_name = to_wide(value_name);
        let mut val_type = REG_VALUE_TYPE::default();
        let mut size_bytes = 0u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut val_type),
                None,
                Some(&mut size_bytes),
            )
        };
        if status != ERROR_SUCCESS
            || size_bytes == 0
            || (val_type != REG_SZ && val_type != REG_EXPAND_SZ)
        {
            return None;
        }
        let mut buf = vec![0u8; size_bytes as usize];
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut val_type),
                Some(buf.as_mut_ptr()),
                Some(&mut size_bytes),
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        let u16_len = (size_bytes as usize) / 2;
        let mut units = Vec::with_capacity(u16_len);
        let (chunks, _) = buf[..u16_len * 2].as_chunks::<2>();
        for &chunk in chunks {
            units.push(u16::from_le_bytes(chunk));
        }
        while units.last() == Some(&0) {
            units.pop();
        }
        let s = String::from_utf16_lossy(&units).trim().to_string();
        if s.is_empty() { None } else { Some(s) }
    }

    fn query_dword(key: HKEY, value_name: &str) -> Option<u32> {
        let wide_name = to_wide(value_name);
        let mut val_type = REG_VALUE_TYPE::default();
        let mut data = [0u8; 4];
        let mut size_bytes = 4u32;
        let status = unsafe {
            RegQueryValueExW(
                key,
                PCWSTR(wide_name.as_ptr()),
                None,
                Some(&mut val_type),
                Some(data.as_mut_ptr()),
                Some(&mut size_bytes),
            )
        };
        if status != ERROR_SUCCESS || val_type != REG_DWORD || size_bytes < 4 {
            return None;
        }
        Some(u32::from_le_bytes(data))
    }

    pub fn read_windows_steam_registry() -> SteamRegistryInfo {
        let mut info = SteamRegistryInfo::default();

        if let Some(key) = open_key(HKEY_CURRENT_USER, r"Software\Valve\Steam") {
            if let Some(path) = query_string(key.0, "SteamPath") {
                info.steam_path = Some(super::normalize_windows_fs_path(&path));
            }
            if let Some(exe) = query_string(key.0, "SteamExe") {
                info.steam_exe = Some(super::normalize_windows_fs_path(&exe));
            }
            info.running_appid = query_dword(key.0, "RunningAppID").unwrap_or(0);
            info.big_picture_in_foreground =
                query_dword(key.0, "BigPictureInForeground").unwrap_or(0) != 0;
        }

        if let Some(active) = open_key(HKEY_CURRENT_USER, r"Software\Valve\Steam\ActiveProcess") {
            info.active_process_pid = query_dword(active.0, "pid").unwrap_or(0);
        }

        if info.steam_path.is_none() {
            for subkey in [r"SOFTWARE\WOW6432Node\Valve\Steam", r"SOFTWARE\Valve\Steam"] {
                if let Some(key) = open_key(HKEY_LOCAL_MACHINE, subkey)
                    && let Some(path) = query_string(key.0, "InstallPath")
                {
                    info.steam_path = Some(super::normalize_windows_fs_path(&path));
                    break;
                }
            }
        }

        info
    }

    pub fn current_process_elevated() -> bool {
        let mut token = HANDLE::default();
        let opened = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if opened.is_err() {
            return false;
        }
        let _guard = HandleGuard(token);
        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenElevation,
                Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut returned,
            )
        };
        ok.is_ok() && elevation.TokenIsElevated != 0
    }
}

impl SteamLocator for WindowsSteamLocator {
    fn read_registry(&self) -> SteamRegistryInfo {
        #[cfg(windows)]
        {
            win_impl::read_windows_steam_registry()
        }
        #[cfg(not(windows))]
        {
            SteamRegistryInfo::default()
        }
    }

    fn is_current_process_elevated(&self) -> bool {
        #[cfg(windows)]
        {
            win_impl::current_process_elevated()
        }
        #[cfg(not(windows))]
        {
            false
        }
    }
}
