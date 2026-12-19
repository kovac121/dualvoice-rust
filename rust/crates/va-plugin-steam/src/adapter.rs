//! Built-in Steam L2 `PluginAdapter` and plugin directory loader.
//!
//! 100% parity with `plugins/steam/adapter.py` and `plugins/steam/intents.yaml`:
//! - Context tags: `steam:installed`, `steam:big_picture`, `steam:in_game`
//! - Context facts: `steam.running_game`, `steam.running_game_aliases`
//! - Actions: `open_big_picture`, `exit_big_picture`, `launch_game`, `screenshot`,
//!   `close_game`, `nav_back`, `nav_confirm`
//! - All process launches strictly use parameter arrays (`os_api.launch(&[...])`), never a shell.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use va_core::contracts::{
    ActionResult, ContextSnapshot, CoreError, PluginAdapter, ProbeResult, SystemController,
    WindowInfo,
};
use va_core::plugins::{LoadedPlugin, PluginRouter, discover_plugins, normalize_key};

use crate::local::{
    GameMatchOutcome, RunningGameInfo, SteamGame, SteamLocator, SteamRegistryInfo,
    WindowsSteamLocator, detect_running_game, is_non_game_exe, matches_game_query, path_under,
    resolve_game, same_windows_path, steam_hotwords_from_library,
};
use crate::vdf::NonSteamShortcut;

const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
struct SteamCache {
    cached_at: Option<Instant>,
    cached_root: Option<PathBuf>,
    games: Vec<SteamGame>,
    shortcuts: Vec<NonSteamShortcut>,
}

/// Built-in Rust Steam L2 plugin adapter implementing `va_core::contracts::PluginAdapter`.
pub struct SteamPluginAdapter {
    locator: Arc<dyn SteamLocator>,
    config: BTreeMap<String, Value>,
    cache_ttl: Duration,
    cache: Mutex<SteamCache>,
}

impl SteamPluginAdapter {
    /// Construct a production adapter reading real Windows Registry and local Steam manifests.
    pub fn new_windows() -> Self {
        Self::with_locator(Arc::new(WindowsSteamLocator::new()))
    }

    /// Construct an adapter with a custom injectable `SteamLocator` (for tests or custom roots).
    pub fn with_locator(locator: Arc<dyn SteamLocator>) -> Self {
        Self::with_locator_and_config(locator, BTreeMap::new())
    }

    /// Construct an adapter with a custom `SteamLocator` and `plugin.yaml` config map.
    pub fn with_locator_and_config(
        locator: Arc<dyn SteamLocator>,
        config: BTreeMap<String, Value>,
    ) -> Self {
        Self {
            locator,
            config,
            cache_ttl: DEFAULT_CACHE_TTL,
            cache: Mutex::new(SteamCache::default()),
        }
    }

    /// Override the internal library scan cache TTL (useful in tests).
    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    /// Force-clear cached Steam games and Non-Steam shortcuts.
    pub fn clear_cache(&self) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = SteamCache::default();
    }

    /// Return cached or freshly scanned installed Steam games.
    pub fn installed_games(&self) -> Vec<SteamGame> {
        let reg = self.locator.read_registry();
        self.games_and_shortcuts(&reg).0
    }

    /// Export installed Steam game names, localized aliases, shortcuts, and common nicknames
    /// for StreamingZipformer dynamic hotword boosting.
    pub fn steam_hotwords(&self) -> Vec<String> {
        let reg = self.locator.read_registry();
        let (games, shortcuts) = self.games_and_shortcuts(&reg);
        steam_hotwords_from_library(&games, &shortcuts)
    }

    fn games_and_shortcuts(
        &self,
        reg: &SteamRegistryInfo,
    ) -> (Vec<SteamGame>, Vec<NonSteamShortcut>) {
        let Some(root) = reg.steam_path.as_ref() else {
            return (Vec::new(), Vec::new());
        };
        if root.as_os_str().is_empty() {
            return (Vec::new(), Vec::new());
        }

        let now = Instant::now();
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let cache_valid = guard
            .cached_at
            .is_some_and(|t| now.duration_since(t) < self.cache_ttl)
            && guard.cached_root.as_deref() == Some(root.as_path());
        if !cache_valid {
            guard.games = self.locator.scan_games(root);
            guard.shortcuts = self.locator.scan_shortcuts(root);
            guard.cached_root = Some(root.clone());
            guard.cached_at = Some(now);
        }
        (guard.games.clone(), guard.shortcuts.clone())
    }

    fn running_game_info(
        &self,
        reg: &SteamRegistryInfo,
        window: &WindowInfo,
    ) -> Option<RunningGameInfo> {
        let (games, shortcuts) = self.games_and_shortcuts(reg);
        detect_running_game(reg, window, &games, &shortcuts)
    }

    /// Resolve the actual active game window; never falls back to unrelated desktop/IDE windows.
    ///
    /// Non-Steam shortcuts often point at a launcher/wrapper executable (e.g. a console adapter)
    /// that spawns the real game process. Prefer the game window discovered across the shortcut's
    /// process tree instead of blindly trusting the foreground wrapper console window.
    fn resolve_game_window(
        &self,
        reg: &SteamRegistryInfo,
        context: &ContextSnapshot,
        os_api: &dyn SystemController,
    ) -> Option<WindowInfo> {
        let info = self.running_game_info(reg, &context.window);
        let target_path = info.as_ref().map(|i| i.target_path.as_str()).unwrap_or("");
        if !target_path.is_empty() {
            if let Some(found) = os_api.find_game_window_for_path(target_path)
                && found.hwnd > 0
            {
                return Some(found);
            }
            let win = &context.window;
            if win.hwnd > 0
                && !win.exe_path.is_empty()
                && (path_under(&win.exe_path, Path::new(target_path))
                    || same_windows_path(&win.exe_path, target_path))
            {
                return Some(win.clone());
            }
            return None;
        }

        let win = &context.window;
        if win.hwnd > 0 && !is_non_game_exe(&win.exe_name) && win.is_fullscreen {
            return Some(win.clone());
        }
        None
    }

    fn screenshot_key(&self) -> &'static str {
        self.config
            .get("screenshot_key")
            .and_then(Value::as_str)
            .and_then(normalize_key)
            .unwrap_or("f12")
    }

    fn close_wait_ms(&self) -> u64 {
        self.config
            .get("close_wait_ms")
            .and_then(Value::as_i64)
            .map(|v| v.clamp(0, 3000) as u64)
            .unwrap_or(800)
    }

    fn execute_launch_game(
        &self,
        reg: &SteamRegistryInfo,
        slots: &BTreeMap<String, Value>,
        os_api: &dyn SystemController,
    ) -> ActionResult {
        let Some(steam_exe) = reg.resolve_steam_exe() else {
            return ActionResult::new("error", "未检测到本机 Steam 安装", None);
        };
        let query = slots
            .get("app")
            .or_else(|| slots.get("game"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if query.is_empty() {
            return ActionResult::new("clarify", "请说明要启动的游戏名称", None);
        }

        let (games, shortcuts) = self.games_and_shortcuts(reg);
        let exe_str = steam_exe.to_string_lossy().into_owned();

        match resolve_game(query, &games) {
            GameMatchOutcome::Matched(matched) => {
                let argv = vec![exe_str, "-applaunch".into(), matched.game.appid.clone()];
                let ok = os_api.launch(&argv);
                let display = matched.game.display_name();
                ActionResult::new(
                    if ok { "ok" } else { "error" },
                    if ok {
                        format!("正在启动游戏《{display}》")
                    } else {
                        format!("启动游戏《{display}》失败")
                    },
                    if ok { None } else { Some(false) },
                )
            }
            GameMatchOutcome::Ambiguous(_) => ActionResult::new(
                "ambiguous",
                "找到多个匹配的 Steam 游戏，请说更完整的名称",
                None,
            ),
            GameMatchOutcome::NotFound => {
                let matched_shortcuts: Vec<&NonSteamShortcut> = shortcuts
                    .iter()
                    .filter(|sc| matches_game_query(query, std::slice::from_ref(&sc.name)))
                    .collect();
                if matched_shortcuts.len() == 1 {
                    let sc = matched_shortcuts[0];
                    let argv = vec![
                        exe_str,
                        "--".into(),
                        format!("steam://rungameid/{}", sc.long_rungameid),
                    ];
                    let ok = os_api.launch(&argv);
                    ActionResult::new(
                        if ok { "ok" } else { "error" },
                        if ok {
                            format!("正在启动游戏《{}》", sc.name)
                        } else {
                            format!("启动游戏《{}》失败", sc.name)
                        },
                        if ok { None } else { Some(false) },
                    )
                } else if matched_shortcuts.len() > 1 {
                    ActionResult::new("ambiguous", "找到多个匹配的游戏，请说更完整的名称", None)
                } else {
                    ActionResult::new(
                        "not_found",
                        format!("未找到已安装的 Steam 游戏《{query}》"),
                        None,
                    )
                }
            }
        }
    }
}

impl PluginAdapter for SteamPluginAdapter {
    fn probe_context(&self, window: &WindowInfo) -> ProbeResult {
        let reg = self.locator.read_registry();
        if reg.resolve_steam_exe().is_none() {
            return ProbeResult::default();
        }

        let mut result = ProbeResult::default();
        result.tags.insert("steam:installed".into());

        let exe_lower = window.exe_name.to_lowercase();
        let title_lower = window.title.to_lowercase();
        if matches!(exe_lower.as_str(), "steamwebhelper.exe" | "steam.exe")
            && (title_lower.contains("big picture")
                || window.title.contains("大屏")
                || reg.big_picture_in_foreground
                || window.is_fullscreen)
        {
            result.tags.insert("steam:big_picture".into());
        }

        if let Some(running) = self.running_game_info(&reg, window) {
            result.tags.insert("steam:in_game".into());
            result
                .facts
                .insert("steam.running_game".into(), running.display_name);
            if !running.all_names.is_empty() {
                result.facts.insert(
                    "steam.running_game_aliases".into(),
                    running.all_names.join("|"),
                );
            }
        }

        result
    }

    fn accept_match(
        &self,
        action_id: &str,
        slots: &BTreeMap<String, Value>,
        context: &ContextSnapshot,
    ) -> bool {
        if action_id != "close_game" {
            return true;
        }
        let query = slots
            .get("game")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if query.is_empty() || matches!(query, "游戏" | "当前游戏" | "这个游戏" | "该游戏")
        {
            return true;
        }

        let mut candidates: Vec<String> = Vec::new();
        if let Some(raw_aliases) = context.facts.get("steam.running_game_aliases") {
            for part in raw_aliases.split('|') {
                if !part.is_empty() {
                    candidates.push(part.to_string());
                }
            }
        }
        if let Some(running_name) = context.facts.get("steam.running_game")
            && !running_name.is_empty()
        {
            candidates.push(running_name.clone());
        }
        let reg = self.locator.read_registry();
        if let Some(info) = self.running_game_info(&reg, &context.window) {
            candidates.extend(info.all_names);
        }

        matches_game_query(query, &candidates)
    }

    fn execute(
        &self,
        action: &str,
        slots: &BTreeMap<String, Value>,
        context: &ContextSnapshot,
        os_api: &dyn SystemController,
    ) -> ActionResult {
        let reg = self.locator.read_registry();
        let steam_exe = reg.resolve_steam_exe();

        match action {
            "open_big_picture" => {
                let Some(exe) = steam_exe else {
                    return ActionResult::new("error", "未检测到本机 Steam 安装", None);
                };
                let ok = os_api.launch(&[
                    exe.to_string_lossy().into_owned(),
                    "--".into(),
                    "steam://open/bigpicture".into(),
                ]);
                ActionResult::new(
                    if ok { "ok" } else { "error" },
                    if ok {
                        "正在打开 Steam 大屏模式"
                    } else {
                        "打开 Steam 大屏模式失败"
                    },
                    if ok { None } else { Some(false) },
                )
            }
            "exit_big_picture" => {
                let Some(exe) = steam_exe else {
                    return ActionResult::new("error", "未检测到本机 Steam 安装", None);
                };
                let ok = os_api.launch(&[
                    exe.to_string_lossy().into_owned(),
                    "--".into(),
                    "steam://close/bigpicture".into(),
                ]);
                ActionResult::new(
                    if ok { "ok" } else { "error" },
                    if ok {
                        "正在退出 Steam 大屏模式"
                    } else {
                        "退出 Steam 大屏模式失败"
                    },
                    if ok { None } else { Some(false) },
                )
            }
            "launch_game" => self.execute_launch_game(&reg, slots, os_api),
            "screenshot" => {
                let Some(target_win) = self.resolve_game_window(&reg, context, os_api) else {
                    return ActionResult::new("error", "未找到运行中的游戏窗口，无法截图", None);
                };
                if target_win.is_elevated == Some(true)
                    && !self.locator.is_current_process_elevated()
                {
                    return ActionResult::new(
                        "error",
                        "当前游戏以管理员权限运行，无法发送截图按键",
                        None,
                    );
                }
                if target_win.hwnd > 0 && os_api.focus_window(target_win.hwnd) {
                    thread::sleep(Duration::from_millis(50));
                }
                let key = self.screenshot_key();
                let ok = os_api.send_keys(&[key.to_string()], true);
                ActionResult::new(
                    if ok { "ok" } else { "error" },
                    if ok {
                        "已截图"
                    } else {
                        "发送截图按键失败"
                    },
                    if ok { None } else { Some(false) },
                )
            }
            "return_to_game" => {
                let game = context
                    .facts
                    .get("steam.running_game")
                    .filter(|s| !s.is_empty())
                    .map(String::as_str)
                    .unwrap_or("当前游戏");
                let Some(target_win) = self.resolve_game_window(&reg, context, os_api) else {
                    return ActionResult::new(
                        "error",
                        format!("未找到运行中的游戏窗口《{game}》，无法切回"),
                        None,
                    );
                };
                if context.window.hwnd == target_win.hwnd && target_win.hwnd > 0 {
                    return ActionResult::new(
                        "ok",
                        format!("已在游戏《{game}》窗口中"),
                        Some(true),
                    );
                }
                if target_win.is_elevated == Some(true)
                    && !self.locator.is_current_process_elevated()
                {
                    return ActionResult::new(
                        "error",
                        format!("《{game}》以管理员权限运行，无法切回窗口"),
                        None,
                    );
                }
                if target_win.hwnd > 0 && os_api.focus_window(target_win.hwnd) {
                    ActionResult::new("ok", format!("已回到游戏《{game}》"), Some(true))
                } else {
                    ActionResult::new("error", format!("切回游戏《{game}》窗口失败"), Some(false))
                }
            }
            "close_game" => {
                let game = context
                    .facts
                    .get("steam.running_game")
                    .filter(|s| !s.is_empty())
                    .map(String::as_str)
                    .unwrap_or("当前游戏");
                let Some(target_win) = self.resolve_game_window(&reg, context, os_api) else {
                    return ActionResult::new(
                        "error",
                        format!("未找到运行中的游戏窗口《{game}》，未关闭其他窗口"),
                        None,
                    );
                };
                if target_win.hwnd == 0 {
                    return ActionResult::new(
                        "error",
                        format!("未找到运行中的游戏窗口《{game}》，未关闭其他窗口"),
                        None,
                    );
                }
                if target_win.is_elevated == Some(true)
                    && !self.locator.is_current_process_elevated()
                {
                    return ActionResult::new(
                        "error",
                        format!("《{game}》以管理员权限运行，无法关闭窗口"),
                        None,
                    );
                }
                if !os_api.close_window(target_win.hwnd) {
                    return ActionResult::new(
                        "error",
                        format!("发送关闭请求给《{game}》失败"),
                        None,
                    );
                }
                let wait_ms = self.close_wait_ms();
                if target_win.pid > 0 {
                    let deadline = Instant::now() + Duration::from_millis(wait_ms);
                    loop {
                        if !os_api.process_running(target_win.pid) {
                            return ActionResult::new(
                                "ok",
                                format!("已关闭游戏《{game}》"),
                                Some(true),
                            );
                        }
                        if Instant::now() >= deadline {
                            break;
                        }
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                ActionResult::new(
                    "degraded",
                    format!("已发送关闭请求给《{game}》，请等待游戏保存退出"),
                    None,
                )
            }
            "nav_back" => {
                let ok = os_api.send_keys(&["esc".into()], true);
                ActionResult::new(
                    if ok { "ok" } else { "error" },
                    if ok {
                        "已返回"
                    } else {
                        "发送按键失败"
                    },
                    if ok { None } else { Some(false) },
                )
            }
            "nav_confirm" => {
                let ok = os_api.send_keys(&["enter".into()], true);
                ActionResult::new(
                    if ok { "ok" } else { "error" },
                    if ok {
                        "已确认"
                    } else {
                        "发送按键失败"
                    },
                    if ok { None } else { Some(false) },
                )
            }
            _ => ActionResult::new("blocked", "不支持的 Steam 动作", None),
        }
    }
}

/// Load all enabled plugins under `plugins_dir` and attach built-in Rust adapters
/// (`SteamPluginAdapter::new_windows()` for `"steam"`, using its `plugin.yaml` config).
pub fn load_plugins_with_builtin_adapters(
    plugins_dir: &Path,
) -> Result<BTreeMap<String, LoadedPlugin>, CoreError> {
    load_plugins_with_steam_locator(plugins_dir, Arc::new(WindowsSteamLocator::new()))
}

/// Load all enabled plugins under `plugins_dir` and attach a `SteamPluginAdapter`
/// backed by the supplied `SteamLocator` to the `"steam"` plugin.
pub fn load_plugins_with_steam_locator(
    plugins_dir: &Path,
    locator: Arc<dyn SteamLocator>,
) -> Result<BTreeMap<String, LoadedPlugin>, CoreError> {
    if !plugins_dir.is_dir() {
        return Err(CoreError::Io(format!(
            "plugins directory not found: {}",
            plugins_dir.display()
        )));
    }
    let (loaded, failures) = discover_plugins(plugins_dir, &BTreeMap::new());
    if !failures.is_empty() {
        let details = failures
            .into_iter()
            .map(|(name, err)| format!("{name}: {err}"))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(CoreError::Validation(format!(
            "plugin load failures: {details}"
        )));
    }

    let mut plugins = BTreeMap::new();
    for mut plugin in loaded {
        if plugin.plugin_id == "steam" {
            let adapter = SteamPluginAdapter::with_locator_and_config(
                Arc::clone(&locator),
                plugin.config.clone(),
            );
            plugin.adapter = Some(Arc::new(adapter));
        }
        plugins.insert(plugin.plugin_id.clone(), plugin);
    }
    Ok(plugins)
}

/// Convenience helper: load all plugins with built-in adapters into a `PluginRouter`.
pub fn load_plugin_router_with_builtin_adapters(
    plugins_dir: &Path,
) -> Result<PluginRouter, CoreError> {
    let plugins = load_plugins_with_builtin_adapters(plugins_dir)?;
    Ok(PluginRouter::new(plugins.into_values().collect()))
}
