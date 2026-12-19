//! Core contracts, immutable index types, context snapshots, and port traits.
//!
//! Iron rules enforced here:
//! - Semantic slots in `Decision` / plugin specs must NEVER contain `cmd`, `path`, `url`, or `id`.
//! - All OS / model / plugin side effects pass through trait ports (`SystemController`,
//!   `AsrBackend`, `TtsBackend`, `PluginAdapter`).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const SCHEMA_VERSION: u32 = 1;
pub const FORBIDDEN_SLOT_NAMES: &[&str] = &["cmd", "path", "url", "id"];
pub const SOURCES: &[&str] = &["start_menu", "registry", "steam", "uwp"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    Validation(String),
    Io(String),
    Parse(String),
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(msg) | Self::Io(msg) | Self::Parse(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for CoreError {}

/// Check whether a key is a forbidden execution field name (Iron Rule 3).
pub fn is_forbidden_slot_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    FORBIDDEN_SLOT_NAMES.contains(&lower.as_str())
}

/// Recursively validate a JSON value for forbidden semantic slot keys and finite numbers.
pub fn validate_slots_map(slots: &BTreeMap<String, Value>) -> Result<(), CoreError> {
    fn check_value(value: &Value) -> Result<(), CoreError> {
        match value {
            Value::Object(map) => {
                for (k, v) in map {
                    if is_forbidden_slot_name(k) {
                        return Err(CoreError::Validation(
                            "execution fields are forbidden in semantic slots".into(),
                        ));
                    }
                    check_value(v)?;
                }
            }
            Value::Array(items) => {
                for item in items {
                    check_value(item)?;
                }
            }
            Value::Number(n) => {
                if let Some(f) = n.as_f64()
                    && !f.is_finite()
                {
                    return Err(CoreError::Validation(
                        "slots must contain finite numbers".into(),
                    ));
                }
            }
            Value::Null | Value::Bool(_) | Value::String(_) => {}
        }
        Ok(())
    }

    for (k, v) in slots {
        if is_forbidden_slot_name(k) {
            return Err(CoreError::Validation(
                "execution fields are forbidden in semantic slots".into(),
            ));
        }
        check_value(v)?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AsrResult {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub text: String,
    pub model: String,
    pub mode: String,
    pub latency_ms: f64,
    #[serde(default)]
    pub raw: BTreeMap<String, Value>,
}

impl AsrResult {
    pub fn new(
        text: impl Into<String>,
        model: impl Into<String>,
        mode: impl Into<String>,
        latency_ms: f64,
    ) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            text: text.into(),
            model: model.into(),
            mode: mode.into(),
            latency_ms,
            raw: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Decision {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub tool: String,
    pub slots: BTreeMap<String, Value>,
    pub confidence: f64,
    pub source: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub llm_raw: String,
}

impl Decision {
    pub fn new(
        tool: impl Into<String>,
        slots: BTreeMap<String, Value>,
        confidence: f64,
        source: impl Into<String>,
    ) -> Result<Self, CoreError> {
        let decision = Self {
            schema_version: SCHEMA_VERSION,
            tool: tool.into(),
            slots,
            confidence,
            source: source.into(),
            model: String::new(),
            llm_raw: String::new(),
        };
        decision.validate()?;
        Ok(decision)
    }

    pub fn validate(&self) -> Result<(), CoreError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(CoreError::Validation("unsupported schema_version".into()));
        }
        validate_slots_map(&self.slots)?;
        if self.tool.trim().is_empty() {
            return Err(CoreError::Validation("tool must be nonempty".into()));
        }
        if !self.confidence.is_finite() || !(0.0..=1.0).contains(&self.confidence) {
            return Err(CoreError::Validation(
                "confidence must be between zero and one".into(),
            ));
        }
        Ok(())
    }
}

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    #[serde(default)]
    pub hwnd: u64,
    #[serde(default)]
    pub pid: u32,
    #[serde(default)]
    pub exe_name: String,
    #[serde(default)]
    pub exe_path: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub class_name: String,
    #[serde(default)]
    pub is_fullscreen: bool,
    #[serde(default)]
    pub is_elevated: Option<bool>,
}

impl WindowInfo {
    /// Safe inspection view without raw host paths.
    pub fn to_public_value(&self) -> Value {
        serde_json::json!({
            "hwnd": self.hwnd,
            "pid": self.pid,
            "exe_name": self.exe_name,
            "title": self.title,
            "class_name": self.class_name,
            "is_fullscreen": self.is_fullscreen,
            "is_elevated": self.is_elevated,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContextToken {
    pub pid: u32,
    pub exe_name: String,
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnapshot {
    #[serde(default)]
    pub window: WindowInfo,
    #[serde(default)]
    pub tags: BTreeSet<String>,
    #[serde(default)]
    pub facts: BTreeMap<String, String>,
}

impl ContextSnapshot {
    pub fn context_token(&self) -> ContextToken {
        ContextToken {
            pid: self.window.pid,
            exe_name: self.window.exe_name.clone(),
            tags: self.tags.iter().cloned().collect(),
        }
    }

    pub fn to_public_value(&self) -> Value {
        serde_json::json!({
            "window": self.window.to_public_value(),
            "tags": self.tags.iter().collect::<Vec<_>>(),
            "facts": self.facts,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppEntry {
    pub key: String,
    pub name: String,
    pub argv: Vec<String>,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(default = "default_base_source")]
    pub source: String,
    #[serde(default)]
    pub identity_hint: String,
    #[serde(default)]
    pub personal_aliases: Vec<String>,
}

fn default_base_source() -> String {
    "base".to_string()
}

impl AppEntry {
    pub fn new(key: impl Into<String>, name: impl Into<String>, argv: Vec<String>) -> Self {
        Self {
            key: key.into(),
            name: name.into(),
            argv,
            aliases: Vec::new(),
            source: "base".into(),
            identity_hint: String::new(),
            personal_aliases: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexSnapshot {
    pub apps: Vec<AppEntry>,
    #[serde(default)]
    pub failures: Vec<(String, String)>,
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
}

impl IndexSnapshot {
    pub fn new(apps: Vec<AppEntry>) -> Self {
        Self {
            apps,
            failures: Vec::new(),
            schema_version: SCHEMA_VERSION,
        }
    }
}

/// Format a slice of strings identically to Python's `repr(tuple(items))` so
/// SHA-256 app identities remain 100% compatible with existing Python `aliases.json`.
pub fn python_str_tuple_repr(items: &[String]) -> String {
    fn escape_py_str(s: &str) -> String {
        let use_double = s.contains('\'') && !s.contains('"');
        let quote = if use_double { '"' } else { '\'' };
        let mut out = String::with_capacity(s.len() + 2);
        out.push(quote);
        for ch in s.chars() {
            match ch {
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if c == quote => {
                    out.push('\\');
                    out.push(c);
                }
                c => out.push(c),
            }
        }
        out.push(quote);
        out
    }

    let mut out = String::from("(");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push_str(", ");
        }
        out.push_str(&escape_py_str(item));
    }
    if items.len() == 1 {
        out.push(',');
    }
    out.push(')');
    out
}

/// Deterministic SHA-256 identity of an `AppEntry`, identical to Python `core.local_profile.identity`.
pub fn app_identity(app: &AppEntry) -> String {
    let hint = if !app.identity_hint.is_empty() {
        app.identity_hint.clone()
    } else {
        format!(
            "{}\0{}",
            app.key.to_lowercase(),
            python_str_tuple_repr(&app.argv)
        )
    };
    let mut hasher = Sha256::new();
    hasher.update(app.source.as_bytes());
    hasher.update(b"\0");
    hasher.update(hint.as_bytes());
    hex_encode(&hasher.finalize())
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

pub trait DiscoveryPort {
    fn enumerate_apps(&self, source: &str) -> Result<Vec<AppEntry>, CoreError>;

    fn item_failures(&self) -> Vec<(String, String, String)> {
        Vec::new()
    }
}

/// Read-only discovery merge with `overrides > base > discovered`.
pub fn build_index(
    port: &dyn DiscoveryPort,
    base: &[AppEntry],
    overrides: &[AppEntry],
    sources: &[&str],
    preserve_collisions: bool,
) -> IndexSnapshot {
    let mut merged: BTreeMap<String, AppEntry> = BTreeMap::new();
    let mut failures: Vec<(String, String)> = Vec::new();

    for &source in sources {
        match port.enumerate_apps(source) {
            Ok(mut candidates) => {
                candidates.sort_by(|a, b| {
                    a.key
                        .to_lowercase()
                        .cmp(&b.key.to_lowercase())
                        .then_with(|| a.argv.cmp(&b.argv))
                });
                for mut app in candidates {
                    let mut key = app.key.to_lowercase();
                    if preserve_collisions
                        && let Some(prev) = merged.get(&key)
                        && prev.argv != app.argv
                    {
                        let mut hasher = Sha256::new();
                        let repr = format!(
                            "({}, {})",
                            python_str_tuple_repr(&[app.source.clone()])
                                .trim_start_matches('(')
                                .trim_end_matches(",)"),
                            python_str_tuple_repr(&app.argv)
                        );
                        hasher.update(repr.as_bytes());
                        let digest = hex_encode(&hasher.finalize());
                        key = format!("{key}~{}", &digest[..12]);
                        app.key = key.clone();
                    }
                    merged.entry(key).or_insert(app);
                }
            }
            Err(err) => {
                failures.push((source.to_string(), err.to_string()));
            }
        }
    }

    for app in base.iter().chain(overrides.iter()) {
        merged.insert(app.key.to_lowercase(), app.clone());
    }

    for (source, name, err) in port.item_failures() {
        failures.push((source, format!("{name}: {err}")));
    }

    IndexSnapshot {
        apps: merged.into_values().collect(),
        failures,
        schema_version: SCHEMA_VERSION,
    }
}

/// Load a schema v1 YAML app list (`base_index.yaml` / `user_overrides.yaml`) without mutating it.
pub fn load_app_config(path: &Path) -> Result<Vec<AppEntry>, CoreError> {
    let text = fs::read_to_string(path).map_err(|e| CoreError::Io(e.to_string()))?;
    let raw: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(&text).map_err(|e| CoreError::Parse(e.to_string()))?;
    let map = raw
        .as_mapping()
        .ok_or_else(|| CoreError::Validation("expected schema_version and apps".into()))?;
    let expected_keys: BTreeSet<&str> = ["schema_version", "apps"].into_iter().collect();
    let actual_keys: BTreeSet<&str> = map.keys().filter_map(|k| k.as_str()).collect();
    if actual_keys != expected_keys || map.len() != 2 {
        return Err(CoreError::Validation(
            "expected schema_version and apps".into(),
        ));
    }
    let version = map
        .get(serde_yaml_ng::Value::String("schema_version".into()))
        .and_then(|v| v.as_i64());
    if version != Some(1) {
        return Err(CoreError::Validation("unsupported schema_version".into()));
    }
    let apps_seq = map
        .get(serde_yaml_ng::Value::String("apps".into()))
        .and_then(|v| v.as_sequence())
        .ok_or_else(|| CoreError::Validation("apps must be a list".into()))?;

    let allowed_fields: BTreeSet<&str> = ["key", "name", "argv", "aliases"].into_iter().collect();
    let mut result = Vec::with_capacity(apps_seq.len());
    let mut seen_keys = BTreeSet::new();

    for row in apps_seq {
        let row_map = row
            .as_mapping()
            .ok_or_else(|| CoreError::Validation("invalid app fields".into()))?;
        for k in row_map.keys() {
            match k.as_str() {
                Some(s) if allowed_fields.contains(s) => {}
                _ => return Err(CoreError::Validation("invalid app fields".into())),
            }
        }
        let get_nonempty_str = |field: &str| -> Result<String, CoreError> {
            match row_map
                .get(serde_yaml_ng::Value::String(field.into()))
                .and_then(|v| v.as_str())
            {
                Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
                _ => Err(CoreError::Validation("key and name required".into())),
            }
        };
        let key = get_nonempty_str("key")?;
        let name = get_nonempty_str("name")?;
        let argv_seq = row_map
            .get(serde_yaml_ng::Value::String("argv".into()))
            .and_then(|v| v.as_sequence())
            .ok_or_else(|| CoreError::Validation("invalid argv".into()))?;
        if argv_seq.is_empty() {
            return Err(CoreError::Validation("argv required".into()));
        }
        let mut argv = Vec::with_capacity(argv_seq.len());
        for item in argv_seq {
            match item.as_str() {
                Some(s) if !s.is_empty() => argv.push(s.to_string()),
                _ => return Err(CoreError::Validation("invalid argv".into())),
            }
        }
        let mut aliases = Vec::new();
        if let Some(val) = row_map.get(serde_yaml_ng::Value::String("aliases".into())) {
            let seq = val
                .as_sequence()
                .ok_or_else(|| CoreError::Validation("invalid aliases".into()))?;
            for item in seq {
                match item.as_str() {
                    Some(s) if !s.is_empty() => aliases.push(s.to_string()),
                    _ => return Err(CoreError::Validation("invalid aliases".into())),
                }
            }
        }
        let key_lower = key.to_lowercase();
        if !seen_keys.insert(key_lower) {
            return Err(CoreError::Validation("duplicate keys".into()));
        }
        result.push(AppEntry {
            key,
            name,
            argv,
            aliases,
            source: "base".into(),
            identity_hint: String::new(),
            personal_aliases: Vec::new(),
        });
    }
    Ok(result)
}

/// Three-state post-action verification (never fake success when unverifiable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VerifyState {
    Verified,
    Failed,
    Unverified,
}

/// Deferred verification result produced after an initially `Unverified` asynchronous action
/// (for example a Steam-brokered launch or launcher/wrapper child window) becomes observable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationUpdate {
    pub target_key: String,
    pub target_name: String,
    pub state: VerifyState,
    pub message: String,
}

/// Operating system seam: resolved targets never come from model output.
pub trait SystemController: Send + Sync {
    fn launch(&self, argv: &[String]) -> bool;
    fn activate(&self, target: &AppEntry) -> bool;
    fn volume(&self, delta: i32) -> bool;
    fn media(&self, action: &str) -> bool;

    /// Adjust the per-process WASAPI audio session volume for a semantic target role
    /// (`game`, `music`, `browser`, `chat`). Positive `delta` raises, negative lowers.
    fn app_volume(&self, _target: &str, _delta: i32) -> bool {
        false
    }

    /// Switch focus to a semantic destination (`browser`, `chat`), launching it if needed.
    fn switch_to(&self, _target: &str) -> bool {
        false
    }

    /// Schedule a local offline reminder after `delay_secs`.
    fn schedule_reminder(&self, _delay_secs: u64, _message: &str) -> bool {
        false
    }

    /// Cancel all pending reminders.
    fn cancel_reminders(&self) -> bool {
        false
    }

    /// Schedule a confirmed system shutdown after `delay_secs`.
    fn schedule_shutdown(&self, _delay_secs: u64) -> bool {
        false
    }

    /// Abort a pending scheduled shutdown.
    fn cancel_shutdown(&self) -> bool {
        false
    }

    fn foreground_window(&self) -> WindowInfo {
        WindowInfo::default()
    }

    fn find_window_for_path(&self, _target_path: &str) -> Option<WindowInfo> {
        None
    }

    /// Find the active game window for a Steam game install path or Non-Steam shortcut
    /// executable, including windows owned by child processes of launcher/wrapper exes.
    ///
    /// Defaults to [`SystemController::find_window_for_path`] for test doubles and ports that
    /// cannot inspect process ancestry.
    fn find_game_window_for_path(&self, target_path: &str) -> Option<WindowInfo> {
        self.find_window_for_path(target_path)
    }

    fn focus_window(&self, _hwnd: u64) -> bool {
        false
    }

    fn send_keys(&self, _keys: &[String], _scancode: bool) -> bool {
        false
    }

    fn close_window(&self, _hwnd: u64) -> bool {
        false
    }

    fn process_running(&self, _pid: u32) -> bool {
        false
    }

    fn verify(
        &self,
        _tool: &str,
        _target: Option<&AppEntry>,
        _slots: &BTreeMap<String, Value>,
    ) -> VerifyState {
        VerifyState::Unverified
    }

    /// Optional clearer receipt when `verify` returned `Unverified` for an accepted action.
    ///
    /// Implementations can distinguish "asynchronous request accepted, evidence pending"
    /// from truly unknown outcomes instead of forcing every unverified result into a generic
    /// failure-sounding message.
    fn unverified_receipt(
        &self,
        _tool: &str,
        _target: Option<&AppEntry>,
        _slots: &BTreeMap<String, Value>,
    ) -> Option<String> {
        None
    }

    /// Drain completed background verification results (e.g. delayed launch evidence).
    fn take_verification_updates(&self) -> Vec<VerificationUpdate> {
        Vec::new()
    }
}

pub trait AsrBackend: Send + Sync {
    fn model_name(&self) -> &str;
    fn warmup(&self) -> Result<(), CoreError> {
        Ok(())
    }
    fn finalize(&self, pcm: &[u8]) -> Result<AsrResult, CoreError>;
}

pub trait TtsBackend: Send + Sync {
    fn warmup(&self) -> Result<(), CoreError> {
        Ok(())
    }
    fn prerender(&self, _phrases: &[&str]) {}
    fn synth(&self, text: &str) -> Result<Vec<u8>, CoreError>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResult {
    pub tags: BTreeSet<String>,
    pub facts: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResult {
    pub status: String,
    pub message: String,
    pub verified: Option<bool>,
}

impl ActionResult {
    pub fn new(
        status: impl Into<String>,
        message: impl Into<String>,
        verified: Option<bool>,
    ) -> Self {
        Self {
            status: status.into(),
            message: message.into(),
            verified,
        }
    }
}

pub trait PluginAdapter: Send + Sync {
    fn probe_context(&self, _window: &WindowInfo) -> ProbeResult {
        ProbeResult::default()
    }

    fn accept_match(
        &self,
        _action_id: &str,
        _slots: &BTreeMap<String, Value>,
        _context: &ContextSnapshot,
    ) -> bool {
        true
    }

    fn execute(
        &self,
        action: &str,
        slots: &BTreeMap<String, Value>,
        context: &ContextSnapshot,
        os_api: &dyn SystemController,
    ) -> ActionResult;
}
