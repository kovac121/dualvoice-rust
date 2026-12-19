//! Strongly typed runtime configuration and user UI preferences loader for `va-app`.
//!
//! Enforces Iron Rule 5: user UI preferences live in
//! `%LOCALAPPDATA%\VoiceAssistant\preferences.json` and NEVER touch `aliases.json`.
//! Enforces `AGENTS.md §5.6`: `input_mode` defaults to `"system_default"` and never freezes
//! a startup physical microphone device into persisted configuration.

use std::env;
use std::fs;
use std::mem::size_of;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use va_core::contracts::CoreError;
use va_core::profile::{resolve_runtime_config, write_json_atomic};
use va_gamepad::{GamepadConfig, PttMode, canonical_binding_spec};
use va_os_win::HotkeyPttConfig;
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::ui_state::IslandPosition;

/// Canonical input routing identifier for dynamic OS default microphone selection.
pub const SYSTEM_DEFAULT_INPUT: &str = "system_default";

/// Canonical DualSense Mode A identifier (shared strictly read-only HID).
pub const GAMEPAD_MODE_READONLY_HID: &str = "readonly_hid";

/// Canonical DualSense Mode B identifier (Bluetooth Opus mic + ViGEmBus virtual DS4 bridge).
pub const GAMEPAD_MODE_BT_MIC_BRIDGE: &str = "bt_mic_bridge";

/// Lightweight user UI preferences persisted in `%LOCALAPPDATA%\VoiceAssistant\preferences.json`.
///
/// Strictly separated from `aliases.json` (Iron Rule 5) and `index.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserPreferences {
    /// `"system_default"` (resolved fresh at every recording start) or an explicit device id/name.
    pub input_mode: String,
    pub tts_enabled: bool,
    pub tts_voice: String,
    pub wake_enabled: bool,
    pub island_enabled: bool,
    pub island_position: IslandPosition,
    pub gamepad_enabled: bool,
    /// `"readonly_hid"` or `"bt_mic_bridge"`.
    pub gamepad_mode: String,
    pub gamepad_binding: String,
    pub diagnostics_save_wav: bool,
}

impl Default for UserPreferences {
    fn default() -> Self {
        Self {
            input_mode: SYSTEM_DEFAULT_INPUT.to_string(),
            tts_enabled: true,
            tts_voice: String::new(),
            wake_enabled: false,
            island_enabled: true,
            island_position: IslandPosition::Center,
            gamepad_enabled: true,
            gamepad_mode: GAMEPAD_MODE_READONLY_HID.to_string(),
            gamepad_binding: "touchpad".to_string(),
            diagnostics_save_wav: false,
        }
    }
}

impl UserPreferences {
    /// Normalize fields so invalid persisted strings degrade cleanly to safe defaults.
    pub fn normalize(&mut self) {
        self.input_mode = normalize_input_mode(&self.input_mode);
        self.tts_voice = self.tts_voice.trim().to_string();
        self.gamepad_mode = normalize_gamepad_mode(&self.gamepad_mode);
        self.gamepad_binding = canonical_binding_spec(Some(self.gamepad_binding.as_str()))
            .unwrap_or_else(|_| "touchpad".to_string());
    }
}

/// Normalize an input route string (`""`, `"system"`, `"system_default"` -> `"system_default"`).
pub fn normalize_input_mode(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("system")
        || trimmed.eq_ignore_ascii_case(SYSTEM_DEFAULT_INPUT)
        || trimmed == "跟随系统默认输入"
    {
        SYSTEM_DEFAULT_INPUT.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Normalize a gamepad operating mode string to `"readonly_hid"` or `"bt_mic_bridge"`.
pub fn normalize_gamepad_mode(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "bt_mic_bridge" | "bt_bridge" | "bt" | "mode_b" => GAMEPAD_MODE_BT_MIC_BRIDGE.to_string(),
        _ => GAMEPAD_MODE_READONLY_HID.to_string(),
    }
}

/// Load `preferences.json` if present, otherwise return defaults.
pub fn load_preferences(path: &Path) -> Result<UserPreferences, CoreError> {
    if !path.is_file() {
        return Ok(UserPreferences::default());
    }
    let text = fs::read_to_string(path).map_err(|e| CoreError::Io(e.to_string()))?;
    let mut prefs: UserPreferences =
        serde_json::from_str(&text).map_err(|e| CoreError::Parse(e.to_string()))?;
    prefs.normalize();
    Ok(prefs)
}

/// Atomically persist `preferences.json` without touching `aliases.json` (Iron Rule 5).
pub fn save_preferences(path: &Path, prefs: &UserPreferences) -> Result<(), CoreError> {
    let mut clean = prefs.clone();
    clean.normalize();
    write_json_atomic(path, &clean)
}

/// Offline wake-word (KWS + Silero VAD) configuration parsed from `configs/execute.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WakeWordConfig {
    pub keywords: Vec<String>,
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub joiner: PathBuf,
    pub tokens: PathBuf,
    pub vad_model: PathBuf,
    pub threshold: f32,
    pub keywords_score: f32,
    pub min_silence_s: f32,
    pub wait_timeout_s: f32,
}

impl WakeWordConfig {
    /// Returns `true` iff all KWS and Silero VAD ONNX model files exist on disk.
    pub fn models_present(&self) -> bool {
        self.encoder.is_file()
            && self.decoder.is_file()
            && self.joiner.is_file()
            && self.tokens.is_file()
            && self.vad_model.is_file()
    }
}

/// Strongly typed desktop host runtime configuration resolved against install root and `%LOCALAPPDATA%`.
#[derive(Debug, Clone)]
pub struct AppRuntimeConfig {
    /// Resolved JSON configuration passed to backend factories (Iron Rule 1).
    pub raw: Value,
    pub config_path: Option<PathBuf>,
    pub resource_root: PathBuf,
    pub profile_dir: PathBuf,
    pub plugins_dir: PathBuf,
    pub trace_path: PathBuf,
    pub audit_path: PathBuf,
    pub metrics_path: PathBuf,
    pub diagnostics_dir: PathBuf,
    pub mode: String,
    pub asr_backend: String,
    pub discovery: bool,
    pub default_browser: bool,
    pub local_profile: bool,
    pub adaptive_names: bool,
    pub execution_timeout_secs: f64,
    pub silence_rms: f32,
    pub wake_word: Option<WakeWordConfig>,
    pub gamepad_ptt: GamepadConfig,
    pub hotkey_ptt: HotkeyPttConfig,
    pub preferences: UserPreferences,
}

impl AppRuntimeConfig {
    /// Auto-locate `configs/execute.json` and load using the current user's `%LOCALAPPDATA%`.
    pub fn load_default() -> Result<Self, CoreError> {
        let path = locate_default_config().ok_or_else(|| {
            CoreError::Io("unable to locate configs/execute.json relative to exe or cwd".into())
        })?;
        Self::load_from_path(&path)
    }

    /// Load runtime configuration from an explicit JSON file using the current user's `%LOCALAPPDATA%`.
    pub fn load_from_path(config_path: &Path) -> Result<Self, CoreError> {
        let local_app_data = local_app_data_dir();
        Self::load_from_path_with_local_app_data(config_path, &local_app_data)
    }

    /// Load runtime configuration from an explicit JSON file with an explicit `local_app_data` root
    /// (ideal for isolated tests).
    pub fn load_from_path_with_local_app_data(
        config_path: &Path,
        local_app_data: &Path,
    ) -> Result<Self, CoreError> {
        let text = fs::read_to_string(config_path).map_err(|e| {
            CoreError::Io(format!(
                "failed to read config {}: {e}",
                config_path.display()
            ))
        })?;
        let raw_json: Value = serde_json::from_str(&text).map_err(|e| {
            CoreError::Parse(format!(
                "failed to parse config {}: {e}",
                config_path.display()
            ))
        })?;
        let resource_root = resolve_resource_root(config_path);
        let mut cfg = Self::from_json_value(raw_json, resource_root, local_app_data)?;
        cfg.config_path = Some(config_path.to_path_buf());
        Ok(cfg)
    }

    /// Construct from an in-memory JSON config value, resolving paths via
    /// `va_core::profile::resolve_runtime_config` and loading `%LOCALAPPDATA%\VoiceAssistant\preferences.json`.
    pub fn from_json_value(
        raw_json: Value,
        resource_root: PathBuf,
        local_app_data: &Path,
    ) -> Result<Self, CoreError> {
        let resolved = resolve_runtime_config(&raw_json, &resource_root, local_app_data)?;
        let obj = resolved
            .as_object()
            .ok_or_else(|| CoreError::Validation("runtime config must be a JSON object".into()))?;

        let profile_dir = obj
            .get("profile_dir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| local_app_data.join("VoiceAssistant"));

        let plugins_dir = resolve_opt_path(obj.get("plugins_dir"), &resource_root)
            .unwrap_or_else(|| resource_root.join("plugins"));
        let trace_path = resolve_opt_path(obj.get("trace_path"), &resource_root)
            .unwrap_or_else(|| profile_dir.join("logs").join("trace.jsonl"));
        let audit_path = resolve_opt_path(obj.get("audit_path"), &resource_root)
            .unwrap_or_else(|| profile_dir.join("logs").join("pipeline.jsonl"));
        let metrics_path = resolve_opt_path(obj.get("metrics_path"), &resource_root)
            .unwrap_or_else(|| profile_dir.join("logs").join("metrics.jsonl"));
        let diagnostics_dir = resolve_opt_path(obj.get("diagnostics_dir"), &resource_root)
            .unwrap_or_else(|| profile_dir.join("recordings"));

        let mode = obj
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("execute")
            .trim()
            .to_string();
        let asr_backend = obj
            .get("asr_backend")
            .and_then(Value::as_str)
            .unwrap_or("streaming_zipformer")
            .trim()
            .to_string();

        let discovery = obj
            .get("discovery")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let default_browser = obj
            .get("default_browser")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let local_profile = obj
            .get("local_profile")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let adaptive_names = obj
            .get("adaptive_names")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let execution_timeout_secs = obj
            .get("execution_timeout")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(2.0);
        let silence_rms = obj
            .get("silence_rms")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(0.001) as f32;

        let wake_word = parse_wake_word_config(obj.get("wake_word"), &resource_root);
        let gamepad_ptt = parse_gamepad_config(obj.get("gamepad_ptt"));
        let hotkey_ptt = parse_hotkey_config(obj.get("hotkey_ptt"));

        let prefs_path = profile_dir.join("preferences.json");
        let mut preferences = if prefs_path.is_file() {
            load_preferences(&prefs_path).unwrap_or_default()
        } else {
            // Seed initial defaults from execute.json gamepad_ptt section when no preferences.json exists yet.
            UserPreferences {
                gamepad_enabled: gamepad_ptt.enabled,
                gamepad_mode: if gamepad_ptt.bt_mic_bridge {
                    GAMEPAD_MODE_BT_MIC_BRIDGE.to_string()
                } else {
                    GAMEPAD_MODE_READONLY_HID.to_string()
                },
                gamepad_binding: canonical_binding_spec(Some(gamepad_ptt.binding.as_str()))
                    .unwrap_or_else(|_| "mute".to_string()),
                ..UserPreferences::default()
            }
        };
        preferences.normalize();

        Ok(Self {
            raw: resolved,
            config_path: None,
            resource_root,
            profile_dir,
            plugins_dir,
            trace_path,
            audit_path,
            metrics_path,
            diagnostics_dir,
            mode,
            asr_backend,
            discovery,
            default_browser,
            local_profile,
            adaptive_names,
            execution_timeout_secs,
            silence_rms,
            wake_word,
            gamepad_ptt,
            hotkey_ptt,
            preferences,
        })
    }

    /// Path to the user UI preferences file (`%LOCALAPPDATA%\VoiceAssistant\preferences.json`).
    pub fn preferences_path(&self) -> PathBuf {
        self.profile_dir.join("preferences.json")
    }

    /// Persist `self.preferences` atomically to `preferences.json` without touching `aliases.json`.
    pub fn save_preferences(&self) -> Result<(), CoreError> {
        save_preferences(&self.preferences_path(), &self.preferences)
    }

    /// Reload `preferences.json` from disk into `self.preferences`.
    pub fn reload_preferences(&mut self) -> Result<(), CoreError> {
        self.preferences = load_preferences(&self.preferences_path())?;
        Ok(())
    }

    /// Returns `true` when offline wake-word models are configured and present on disk.
    pub fn wake_available(&self) -> bool {
        self.wake_word
            .as_ref()
            .is_some_and(WakeWordConfig::models_present)
    }

    /// Merge static `gamepad_ptt` config with live user preferences.
    pub fn effective_gamepad_config(&self) -> GamepadConfig {
        let mut cfg = self.gamepad_ptt.clone();
        cfg.enabled = self.preferences.gamepad_enabled;
        cfg.bt_mic_bridge = self.preferences.gamepad_mode == GAMEPAD_MODE_BT_MIC_BRIDGE;
        cfg.binding = canonical_binding_spec(Some(self.preferences.gamepad_binding.as_str()))
            .unwrap_or_else(|_| "mute".to_string());
        cfg
    }
}

/// Auto-locate `configs/execute.json` relative to the executable directory, current working
/// directory, or parent workspace directories (`../configs/execute.json`).
pub fn locate_default_config() -> Option<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        push_ancestors(dir, 4, &mut roots);
    }
    if let Ok(cwd) = env::current_dir() {
        push_ancestors(&cwd, 4, &mut roots);
    }

    for root in roots {
        let candidate = root.join("configs").join("execute.json");
        if candidate.is_file() {
            return Some(clean_abs_path(&candidate));
        }
    }
    None
}

/// Resolve the resource root directory (containing `model/`, `plugins/`, `configs/`) for a config file.
pub fn resolve_resource_root(config_path: &Path) -> PathBuf {
    let abs = clean_abs_path(config_path);
    let Some(parent) = abs.parent() else {
        return PathBuf::from(".");
    };

    let parent_is_configs = parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("configs"));
    if parent_is_configs && let Some(grandparent) = parent.parent() {
        return grandparent.to_path_buf();
    }

    if parent.join("model").is_dir() || parent.join("plugins").is_dir() {
        return parent.to_path_buf();
    }
    if let Some(grandparent) = parent.parent()
        && (grandparent.join("model").is_dir() || grandparent.join("plugins").is_dir())
    {
        return grandparent.to_path_buf();
    }

    parent.to_path_buf()
}

/// Return the current Windows user's `%LOCALAPPDATA%` directory (with safe fallback).
pub fn local_app_data_dir() -> PathBuf {
    if let Ok(val) = env::var("LOCALAPPDATA")
        && !val.trim().is_empty()
    {
        return PathBuf::from(val);
    }
    if let Ok(profile) = env::var("USERPROFILE")
        && !profile.trim().is_empty()
    {
        return PathBuf::from(profile).join("AppData").join("Local");
    }
    env::temp_dir()
}

/// Query the current process working set memory usage in MiB via Win32 `GetProcessMemoryInfo`.
pub fn current_process_working_set_mb() -> f64 {
    let mut pmc = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc,
            size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    };
    if ok.is_ok() {
        (pmc.WorkingSetSize as f64) / (1024.0 * 1024.0)
    } else {
        0.0
    }
}

fn push_ancestors(start: &Path, max_depth: usize, out: &mut Vec<PathBuf>) {
    let mut cur = Some(start);
    for _ in 0..max_depth {
        let Some(dir) = cur else {
            break;
        };
        let pb = dir.to_path_buf();
        if !out.contains(&pb) {
            out.push(pb);
        }
        cur = dir.parent();
    }
}

fn clean_abs_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let resolved = fs::canonicalize(&abs).unwrap_or(abs);
    strip_verbatim_prefix(resolved)
}

/// Strip Windows `\\?\` extended-length prefix so C/ONNX DLLs accept resolved paths cleanly.
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path
    }
}

fn resolve_opt_path(val: Option<&Value>, root: &Path) -> Option<PathBuf> {
    let s = val?.as_str()?.trim();
    if s.is_empty() {
        return None;
    }
    let p = PathBuf::from(s);
    if p.is_absolute() {
        Some(p)
    } else {
        Some(root.join(p))
    }
}

fn parse_wake_word_config(val: Option<&Value>, root: &Path) -> Option<WakeWordConfig> {
    let map = val?.as_object()?;
    let encoder = resolve_opt_path(map.get("encoder"), root)?;
    let decoder = resolve_opt_path(map.get("decoder"), root)?;
    let joiner = resolve_opt_path(map.get("joiner"), root)?;
    let tokens = resolve_opt_path(map.get("tokens"), root)?;
    let vad_model = resolve_opt_path(map.get("vad_model"), root)?;
    let keywords: Vec<String> = map
        .get("keywords")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    Some(WakeWordConfig {
        keywords,
        encoder,
        decoder,
        joiner,
        tokens,
        vad_model,
        threshold: map.get("threshold").and_then(Value::as_f64).unwrap_or(0.25) as f32,
        keywords_score: map
            .get("keywords_score")
            .and_then(Value::as_f64)
            .unwrap_or(1.5) as f32,
        min_silence_s: map
            .get("min_silence_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.8) as f32,
        wait_timeout_s: map
            .get("wait_timeout_s")
            .and_then(Value::as_f64)
            .unwrap_or(6.0) as f32,
    })
}

fn parse_hotkey_config(val: Option<&Value>) -> HotkeyPttConfig {
    let mut cfg = HotkeyPttConfig::default();
    let Some(map) = val.and_then(Value::as_object) else {
        return cfg;
    };
    if let Some(enabled) = map.get("enabled").and_then(Value::as_bool) {
        cfg.enabled = enabled;
    }
    if let Some(key) = map.get("key").and_then(Value::as_str) {
        cfg.key = key.to_string();
    }
    if let Some(min_hold) = map.get("min_hold_ms").and_then(Value::as_f64) {
        cfg.min_hold_ms = min_hold;
    }
    if let Some(debounce) = map.get("debounce_ms").and_then(Value::as_f64) {
        cfg.debounce_ms = debounce;
    }
    cfg.normalize();
    if !cfg.is_valid() {
        cfg.key = "f24".to_string();
    }
    cfg
}

fn parse_gamepad_config(val: Option<&Value>) -> GamepadConfig {
    let mut cfg = GamepadConfig::default();
    let Some(map) = val.and_then(Value::as_object) else {
        return cfg;
    };
    if let Some(enabled) = map.get("enabled").and_then(Value::as_bool) {
        cfg.enabled = enabled;
    }
    if let Some(binding) = map.get("binding").and_then(Value::as_str)
        && let Ok(canon) = canonical_binding_spec(Some(binding))
    {
        cfg.binding = canon;
    }
    if let Some(fallback) = map
        .get("untethered_fallback_binding")
        .and_then(Value::as_str)
        && let Ok(canon) = canonical_binding_spec(Some(fallback))
    {
        cfg.untethered_fallback_binding = canon;
    }
    if let Some(mode_str) = map.get("mode").and_then(Value::as_str)
        && let Ok(mode) = PttMode::parse(mode_str)
    {
        cfg.mode = mode;
    }
    if let Some(min_hold) = map.get("min_hold_ms").and_then(Value::as_f64) {
        cfg.min_hold_ms = min_hold.max(0.0);
    }
    if let Some(debounce) = map.get("debounce_ms").and_then(Value::as_f64) {
        cfg.debounce_ms = debounce.max(0.0);
    }
    if let Some(nav_cd) = map.get("nav_cooldown_ms").and_then(Value::as_f64) {
        cfg.nav_cooldown_ms = nav_cd.max(0.0);
    }
    if let Some(bt) = map.get("bt_mic_bridge").and_then(Value::as_bool) {
        cfg.bt_mic_bridge = bt;
    }
    if let Some(vol) = map.get("mic_volume").and_then(Value::as_u64) {
        cfg.mic_volume = vol.min(u8::MAX as u64) as u8;
    }
    if let Some(tap_ms) = map.get("touchpad_tap_hold_ms").and_then(Value::as_f64)
        && tap_ms.is_finite()
        && tap_ms >= 0.0
    {
        cfg.touchpad_tap_hold_ms = tap_ms;
    }
    cfg
}
