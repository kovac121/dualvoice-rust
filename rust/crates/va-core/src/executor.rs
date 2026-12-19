//! Fail-closed deterministic rule router, core executor, and plugin executor
//! (100% parity with `core/router.py`, `core/executor.py`, and `core/plugins/executor.py`).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::app_names::Candidate;
use crate::contracts::{
    AppEntry, ContextSnapshot, CoreError, Decision, IndexSnapshot, SystemController, VerifyState,
};
use crate::plugins::{LoadedPlugin, PluginMatch, core_decision_for};

const DENIED_EXECUTABLES: &[&str] = &[
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "rundll32.exe",
    "regsvr32.exe",
    "python.exe",
    "pythonw.exe",
    "explorer.exe",
];

struct GlobalExecGate {
    busy: Mutex<bool>,
    cvar: Condvar,
}

fn global_exec_gate() -> &'static GlobalExecGate {
    static GATE: OnceLock<GlobalExecGate> = OnceLock::new();
    GATE.get_or_init(|| GlobalExecGate {
        busy: Mutex::new(false),
        cvar: Condvar::new(),
    })
}

/// Sendable RAII permit guaranteeing serialized execution across worker threads.
struct ExecPermit;

impl Drop for ExecPermit {
    fn drop(&mut self) {
        let gate = global_exec_gate();
        let mut busy = gate.busy.lock().unwrap_or_else(|e| e.into_inner());
        *busy = false;
        gate.cvar.notify_one();
    }
}

fn acquire_exec_permit(timeout: Duration) -> Option<ExecPermit> {
    let gate = global_exec_gate();
    let deadline = Instant::now() + timeout;
    let mut busy = gate.busy.lock().unwrap_or_else(|e| e.into_inner());
    while *busy {
        let now = Instant::now();
        if now >= deadline {
            return None;
        }
        let wait = deadline - now;
        let (guard, timeout_res) = gate
            .cvar
            .wait_timeout(busy, wait)
            .unwrap_or_else(|e| e.into_inner());
        busy = guard;
        if timeout_res.timed_out() && *busy {
            return None;
        }
    }
    *busy = true;
    Some(ExecPermit)
}

fn high_risk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)删除|卸载|关机|重启|格式化|delete|uninstall|shutdown").unwrap()
    })
}

fn volume_percent_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[%％]|百分之").unwrap())
}

fn volume_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^音量调(大|小)([0-9]+)?格?$").unwrap())
}

fn app_volume_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:把)?(游戏|音乐|浏览器|聊天)(?:的)?(?:声音|音量)(?:调)?(大|高|响|加|小|低|减)([0-9]+)?(?:格|一点|一些|点)?$",
        )
        .unwrap()
    })
}

fn app_rule_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(打开|启动|激活|切换到)(.+)$").unwrap())
}

fn uwp_arg_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^shell:AppsFolder\\[A-Za-z0-9_.!\-]+$").unwrap())
}

pub fn is_high_risk_text(text: &str) -> bool {
    high_risk_re().is_match(text)
}

pub fn is_percent_volume_text(text: &str) -> bool {
    text.contains("音量") && volume_percent_re().is_match(text)
}

#[derive(Debug, Clone, Default)]
pub struct CancelToken(Arc<AtomicBool>);

impl CancelToken {
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RouterConfig {
    pub candidate_threshold: f64,
    pub ambiguity_margin: f64,
    pub confidence_threshold: f64,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self {
            candidate_threshold: 90.0,
            ambiguity_margin: 5.0,
            confidence_threshold: 0.8,
        }
    }
}

impl RouterConfig {
    pub fn validate(&self) -> Result<(), CoreError> {
        let valid = |v: f64, max: f64| v.is_finite() && (0.0..=max).contains(&v);
        if !valid(self.candidate_threshold, 100.0)
            || !valid(self.ambiguity_margin, 100.0)
            || !valid(self.confidence_threshold, 1.0)
        {
            return Err(CoreError::Validation("invalid routing threshold".into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteResult {
    pub status: String,
    pub decision: Option<Decision>,
    pub message: String,
}

impl RouteResult {
    pub fn ready(decision: Option<Decision>) -> Self {
        Self {
            status: "ready".into(),
            decision,
            message: String::new(),
        }
    }

    pub fn with_message(status: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            decision: None,
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct RuleRouter {
    pub config: RouterConfig,
}

impl RuleRouter {
    pub fn new(config: RouterConfig) -> Result<Self, CoreError> {
        config.validate()?;
        Ok(Self { config })
    }

    pub fn route(&self, text: &str, candidates: &[Candidate]) -> RouteResult {
        if is_high_risk_text(text) {
            return RouteResult::with_message("blocked", "高危操作已拦截");
        }
        if is_percent_volume_text(text) {
            return RouteResult::with_message(
                "clarify",
                "暂不支持百分比音量，请说明调大或调小几格",
            );
        }
        if let Some(caps) = volume_rule_re().captures(text) {
            let dir = if &caps[1] == "大" { 1i64 } else { -1i64 };
            let mag: i64 = caps
                .get(2)
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(1);
            let delta = dir * mag;
            if delta.abs() > 10 {
                return RouteResult::with_message("clarify", "音量变化超出范围");
            }
            let mut slots = BTreeMap::new();
            slots.insert("delta".into(), Value::from(delta));
            return RouteResult::ready(Decision::new("volume", slots, 1.0, "rule").ok());
        }
        if let Some(caps) = app_volume_rule_re().captures(text) {
            let target = match &caps[1] {
                "游戏" => "game",
                "音乐" => "music",
                "浏览器" => "browser",
                "聊天" => "chat",
                _ => "game",
            };
            let dir = if matches!(&caps[2], "大" | "高" | "响" | "加") {
                1i64
            } else {
                -1i64
            };
            let mag: i64 = caps
                .get(3)
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(1);
            let delta = dir * mag;
            if delta.abs() > 10 || delta == 0 {
                return RouteResult::with_message("clarify", "音量变化超出范围");
            }
            let mut slots = BTreeMap::new();
            slots.insert("target".into(), Value::String(target.into()));
            slots.insert("delta".into(), Value::from(delta));
            return RouteResult::ready(Decision::new("app_volume", slots, 1.0, "rule").ok());
        }
        let media = match text {
            "暂停" => Some("pause"),
            "播放" => Some("play"),
            "下一首" => Some("next"),
            "上一首" => Some("previous"),
            _ => None,
        };
        if let Some(action) = media {
            let mut slots = BTreeMap::new();
            slots.insert("action".into(), Value::String(action.into()));
            return RouteResult::ready(Decision::new("media", slots, 1.0, "rule").ok());
        }
        if let Some(caps) = app_rule_re().captures(text)
            && !candidates.is_empty()
        {
            let mut ranked = candidates.to_vec();
            ranked.sort_by(|a, b| b.score.total_cmp(&a.score));
            if ranked[0].score >= self.config.candidate_threshold {
                if ranked.len() > 1
                    && (ranked[0].score - ranked[1].score) <= self.config.ambiguity_margin
                {
                    return RouteResult::with_message("clarify", "请选择目标应用");
                }
                let tool = if matches!(&caps[1], "激活" | "切换到") {
                    "activate"
                } else {
                    "launch_app"
                };
                let mut slots = BTreeMap::new();
                slots.insert("app".into(), Value::String(ranked[0].name.clone()));
                return RouteResult::ready(Decision::new(tool, slots, 1.0, "rule").ok());
            }
        }
        RouteResult::with_message("clarify", "无法确定操作")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutorResult {
    pub status: String,
    pub message: String,
}

impl ExecutorResult {
    pub fn new(status: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            message: message.into(),
        }
    }
}

fn is_windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn windows_filename(path: &str) -> &str {
    path.rsplit(['\\', '/']).next().unwrap_or(path)
}

fn validate_target_argv(target: &AppEntry) -> Result<(), CoreError> {
    if target.argv.is_empty()
        || target
            .argv
            .iter()
            .any(|arg| arg.is_empty() || arg.contains('\0'))
    {
        return Err(CoreError::Validation("invalid argv".into()));
    }
    let exe = &target.argv[0];
    let uwp = target.source == "uwp"
        && target.argv.len() == 2
        && exe.eq_ignore_ascii_case("explorer.exe")
        && uwp_arg_re().is_match(&target.argv[1]);
    if uwp {
        return Ok(());
    }
    if !is_windows_absolute(exe) || exe.starts_with("\\\\") || exe.starts_with("//") {
        return Err(CoreError::Validation("unsafe executable path".into()));
    }
    let filename = windows_filename(exe).to_lowercase();
    let suffix = filename
        .rsplit_once('.')
        .map(|(_, ext)| format!(".{ext}"))
        .unwrap_or_default();
    if !matches!(suffix.as_str(), ".exe" | ".lnk") {
        return Err(CoreError::Validation("disallowed executable suffix".into()));
    }
    if DENIED_EXECUTABLES.contains(&filename.as_str()) {
        return Err(CoreError::Validation("denied executable".into()));
    }
    if suffix == ".lnk" && target.argv.len() != 1 {
        return Err(CoreError::Validation("lnk must not take extra argv".into()));
    }
    Ok(())
}

pub struct Executor {
    system: Arc<dyn SystemController>,
    index: IndexSnapshot,
    timeout: Duration,
}

impl Executor {
    pub fn new(
        system: Arc<dyn SystemController>,
        index: IndexSnapshot,
        timeout_secs: f64,
    ) -> Result<Self, CoreError> {
        if !timeout_secs.is_finite() || timeout_secs <= 0.0 || timeout_secs > 30.0 {
            return Err(CoreError::Validation("invalid timeout".into()));
        }
        Ok(Self {
            system,
            index,
            timeout: Duration::from_secs_f64(timeout_secs),
        })
    }

    pub fn execute(&self, decision: &Decision, cancel: Option<&CancelToken>) -> ExecutorResult {
        if decision.validate().is_err() {
            return ExecutorResult::new("blocked", "无效操作参数");
        }
        let tool = decision.tool.as_str();
        let slots = &decision.slots;
        let mut resolved_target: Option<AppEntry> = None;

        match tool {
            "launch_app" | "activate" => {
                if slots.len() != 1 {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                let Some(app_name) = slots.get("app").and_then(|v| v.as_str()) else {
                    return ExecutorResult::new("blocked", "无效操作参数");
                };
                let query = app_name.trim().to_lowercase();
                let matches: Vec<&AppEntry> = self
                    .index
                    .apps
                    .iter()
                    .filter(|a| {
                        a.key.to_lowercase() == query
                            || a.name.to_lowercase() == query
                            || a.aliases.iter().any(|al| al.to_lowercase() == query)
                    })
                    .collect();
                if matches.len() != 1 {
                    return ExecutorResult::new(
                        if matches.is_empty() {
                            "not_found"
                        } else {
                            "ambiguous"
                        },
                        "无法确定应用",
                    );
                }
                let target = matches[0].clone();
                if validate_target_argv(&target).is_err() {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                resolved_target = Some(target);
            }
            "volume" => {
                if slots.len() != 1 {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                let Some(delta) = slots.get("delta").and_then(|v| v.as_i64()) else {
                    return ExecutorResult::new("blocked", "无效操作参数");
                };
                if !(-10..=10).contains(&delta) {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
            }
            "media" => {
                if slots.len() != 1 {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                let Some(action) = slots.get("action").and_then(|v| v.as_str()) else {
                    return ExecutorResult::new("blocked", "无效操作参数");
                };
                if !matches!(action, "play" | "pause" | "next" | "previous") {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
            }
            "app_volume" => {
                if slots.len() != 2 {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                let Some(target) = slots.get("target").and_then(|v| v.as_str()) else {
                    return ExecutorResult::new("blocked", "无效操作参数");
                };
                if !matches!(target, "game" | "music" | "browser" | "chat") {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                let Some(delta) = slots.get("delta").and_then(|v| v.as_i64()) else {
                    return ExecutorResult::new("blocked", "无效操作参数");
                };
                if !(-10..=10).contains(&delta) || delta == 0 {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
            }
            "switch_out" => {
                if slots.len() != 1 {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                let Some(target) = slots.get("target").and_then(|v| v.as_str()) else {
                    return ExecutorResult::new("blocked", "无效操作参数");
                };
                if !matches!(target, "browser" | "chat") {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
            }
            "reminder" => {
                let Some(minutes) = slots.get("minutes").and_then(|v| v.as_i64()) else {
                    return ExecutorResult::new("blocked", "无效操作参数");
                };
                if !(1..=1440).contains(&minutes) {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                let message = slots.get("message").and_then(|v| v.as_str()).unwrap_or("");
                if message.len() > 200 || slots.len() > 2 {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
            }
            "schedule_shutdown" => {
                if slots.len() != 1 {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
                let Some(minutes) = slots.get("minutes").and_then(|v| v.as_i64()) else {
                    return ExecutorResult::new("blocked", "无效操作参数");
                };
                if !(1..=1440).contains(&minutes) {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
            }
            "cancel_reminder" | "cancel_shutdown" => {
                if !slots.is_empty() {
                    return ExecutorResult::new("blocked", "无效操作参数");
                }
            }
            _ => return ExecutorResult::new("blocked", "此操作未获允许"),
        }

        if cancel.is_some_and(CancelToken::is_cancelled) {
            return ExecutorResult::new("cancelled", "已取消");
        }
        let Some(guard) = acquire_exec_permit(self.timeout) else {
            return ExecutorResult::new("busy", "执行器正忙");
        };

        let system = Arc::clone(&self.system);
        let tool_owned = tool.to_string();
        let slots_owned = slots.clone();
        let cancel_owned = cancel.cloned();
        let (tx, rx) = mpsc::channel();

        // Spawn worker thread that owns the execution lock until completion (so timed-out workers
        // keep the lock and subsequent calls fail-closed with `busy`, matching Python `core/executor.py`).
        let _handle = thread::spawn(move || {
            let _lock = guard;
            let res = if cancel_owned.as_ref().is_some_and(CancelToken::is_cancelled) {
                ExecutorResult::new("cancelled", "已取消")
            } else {
                let accepted = match tool_owned.as_str() {
                    "launch_app" => system.launch(&resolved_target.as_ref().unwrap().argv),
                    "activate" => system.activate(resolved_target.as_ref().unwrap()),
                    "volume" => system.volume(slots_owned["delta"].as_i64().unwrap() as i32),
                    "media" => system.media(slots_owned["action"].as_str().unwrap()),
                    "app_volume" => system.app_volume(
                        slots_owned["target"].as_str().unwrap(),
                        slots_owned["delta"].as_i64().unwrap() as i32,
                    ),
                    "switch_out" => system.switch_to(slots_owned["target"].as_str().unwrap()),
                    "reminder" => {
                        let minutes = slots_owned["minutes"].as_i64().unwrap().max(0) as u64;
                        let message = slots_owned
                            .get("message")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        system.schedule_reminder(minutes.saturating_mul(60), message)
                    }
                    "cancel_reminder" => system.cancel_reminders(),
                    "schedule_shutdown" => {
                        let minutes = slots_owned["minutes"].as_i64().unwrap().max(0) as u64;
                        system.schedule_shutdown(minutes.saturating_mul(60))
                    }
                    "cancel_shutdown" => system.cancel_shutdown(),
                    _ => false,
                };
                if !accepted {
                    ExecutorResult::new("error", "系统操作未获受理")
                } else {
                    match system.verify(&tool_owned, resolved_target.as_ref(), &slots_owned) {
                        VerifyState::Verified => ExecutorResult::new("ok", "操作已完成"),
                        VerifyState::Unverified => {
                            let message = system
                                .unverified_receipt(
                                    &tool_owned,
                                    resolved_target.as_ref(),
                                    &slots_owned,
                                )
                                .unwrap_or_else(|| "操作已执行，未能确认结果".to_string());
                            ExecutorResult::new("degraded", message)
                        }
                        VerifyState::Failed => ExecutorResult::new("error", "操作未验证"),
                    }
                }
            };
            let _ = tx.send(res);
        });

        match rx.recv_timeout(self.timeout) {
            Ok(res) => res,
            Err(_) => ExecutorResult::new("timeout", "操作仍可能执行，尚未确认结果"),
        }
    }
}

pub struct PluginExecutor {
    system: Arc<dyn SystemController>,
    plugins: BTreeMap<String, LoadedPlugin>,
    index: IndexSnapshot,
    timeout_secs: f64,
}

impl PluginExecutor {
    pub fn new(
        system: Arc<dyn SystemController>,
        plugins: BTreeMap<String, LoadedPlugin>,
        index: IndexSnapshot,
        timeout_secs: f64,
    ) -> Self {
        Self {
            system,
            plugins,
            index,
            timeout_secs,
        }
    }

    pub fn execute(
        &self,
        plugin_match: &PluginMatch,
        context: &ContextSnapshot,
        cancel: Option<&CancelToken>,
    ) -> ExecutorResult {
        if let Some(decision) = core_decision_for(plugin_match) {
            return match Executor::new(
                Arc::clone(&self.system),
                self.index.clone(),
                self.timeout_secs,
            ) {
                Ok(exec) => exec.execute(&decision, cancel),
                Err(_) => ExecutorResult::new("blocked", "无效操作参数"),
            };
        }

        let Some(plugin) = self.plugins.get(&plugin_match.plugin_id).cloned() else {
            return ExecutorResult::new("blocked", "未知插件，未执行");
        };
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return ExecutorResult::new("cancelled", "已取消");
        }
        let timeout = Duration::from_secs_f64(self.timeout_secs.clamp(0.05, 30.0));
        let Some(guard) = acquire_exec_permit(timeout) else {
            return ExecutorResult::new("busy", "执行器正忙");
        };

        let system = Arc::clone(&self.system);
        let match_owned = plugin_match.clone();
        let ctx_owned = context.clone();
        let cancel_owned = cancel.cloned();
        let (tx, rx) = mpsc::channel();

        let _handle = thread::spawn(move || {
            let _lock = guard;
            let res = if cancel_owned.as_ref().is_some_and(CancelToken::is_cancelled) {
                ExecutorResult::new("cancelled", "已取消")
            } else if let Some(prim) = &match_owned.primitive {
                run_primitive(
                    prim,
                    &match_owned.receipt,
                    &ctx_owned,
                    system.as_ref(),
                    cancel_owned.as_ref(),
                )
            } else if let Some(adapter) = &plugin.adapter {
                let outcome = adapter.execute(
                    &match_owned.action_id,
                    &match_owned.slots,
                    &ctx_owned,
                    system.as_ref(),
                );
                ExecutorResult::new(outcome.status, outcome.message)
            } else {
                ExecutorResult::new("blocked", "插件未提供可执行实现")
            };
            let _ = tx.send(res);
        });

        match rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(_) => ExecutorResult::new("timeout", "操作仍可能执行，尚未确认结果"),
        }
    }
}

fn run_primitive(
    primitive: &Value,
    receipt: &str,
    context: &ContextSnapshot,
    system: &dyn SystemController,
    cancel: Option<&CancelToken>,
) -> ExecutorResult {
    let Some(obj) = primitive.as_object() else {
        return ExecutorResult::new("blocked", "不支持的声明式原语");
    };
    if let Some(keys_val) = obj.get("send_keys").and_then(|v| v.as_array()) {
        let keys: Vec<String> = keys_val
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        let scancode = obj
            .get("scancode")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let ok = system.send_keys(&keys, scancode);
        return ExecutorResult::new(
            if ok { "ok" } else { "error" },
            if ok { receipt } else { "发送按键失败" },
        );
    }
    if obj
        .get("close_foreground_window")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        if context.window.hwnd == 0 {
            return ExecutorResult::new("error", "未检测到活动窗口");
        }
        let ok = system.close_window(context.window.hwnd);
        return ExecutorResult::new(
            if ok { "ok" } else { "error" },
            if ok {
                receipt
            } else {
                "关闭窗口未获受理"
            },
        );
    }
    if let Some(steps) = obj.get("macro").and_then(|v| v.as_array()) {
        for step in steps {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return ExecutorResult::new("cancelled", "已取消");
            }
            let Some(step_obj) = step.as_object() else {
                return ExecutorResult::new("error", "组合操作执行失败");
            };
            let keys: Vec<String> = step_obj
                .get("send_keys")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            let scancode = step_obj
                .get("scancode")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            if !system.send_keys(&keys, scancode) {
                return ExecutorResult::new("error", "组合操作执行失败");
            }
            let delay = step_obj
                .get("delay_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(0)
                .min(1000);
            if delay > 0 {
                thread::sleep(Duration::from_millis(delay));
            }
        }
        return ExecutorResult::new("ok", receipt);
    }
    ExecutorResult::new("blocked", "不支持的声明式原语")
}
