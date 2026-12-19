//! Session numbering, cancellation isolation, candidate confirmation (120s TTL),
//! high-risk secondary confirmation (15s TTL + `ContextToken` binding), and voice alias learning
//! (100% parity with `core/session.py`, `core/assembly.py`, and `core/backends/live.py`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::app_names::{
    AppVocabulary, Candidate, CandidateChoice, app_query, immediate_app, retrieve,
};
use crate::audit::{AuditLog, TraceRecorder, audio_metadata, next_token_id};
use crate::compound::{MAX_COMPOUND_STEPS, split_compound_clauses};
use crate::contracts::{
    AsrBackend, AsrResult, ContextToken, Decision, IndexSnapshot, SystemController, TtsBackend,
    app_identity,
};
use crate::executor::{
    CancelToken, Executor, ExecutorResult, PluginExecutor, RouteResult, RouterConfig, RuleRouter,
    is_high_risk_text, is_percent_volume_text,
};
use crate::normalize::{is_cancel_utterance, is_confirm_utterance, normalize, strip_reply_fillers};
use crate::plugins::{PluginMatch, PluginRouter, core_decision_for};
use crate::profile::LocalProfile;

pub const CHOICE_TTL_SECS: f64 = 120.0;
pub const CONFIRM_TTL_SECS: f64 = 15.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionState {
    Init,
    Idle,
    Recording,
    Processing,
    Cancelling,
}

#[derive(Debug, Clone)]
pub struct Session {
    pub state: SessionState,
    pub number: u64,
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

impl Session {
    pub fn new() -> Self {
        Self {
            state: SessionState::Init,
            number: 0,
        }
    }

    pub fn ready(&mut self) {
        self.state = SessionState::Idle;
    }

    pub fn start(&mut self) -> bool {
        if self.state != SessionState::Idle {
            return false;
        }
        self.number += 1;
        self.state = SessionState::Recording;
        true
    }

    pub fn stop(&mut self) -> bool {
        if self.state != SessionState::Recording {
            return false;
        }
        self.state = SessionState::Processing;
        true
    }

    pub fn cancel(&mut self) {
        self.number += 1;
        self.state = SessionState::Cancelling;
    }

    pub fn accept(&self, number: u64) -> bool {
        number == self.number && self.state == SessionState::Processing
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChoiceRound {
    pub choices: Vec<CandidateChoice>,
    pub feedback: String,
    pub prefix: String,
}

#[derive(Debug, Clone)]
pub struct PendingChoice {
    pub token: String,
    pub expires_at: f64,
    pub request_id: String,
    pub text: String,
    pub raw_text: String,
    pub choice_alias: String,
    pub choice_tool: String,
    pub choices: Vec<CandidateChoice>,
    pub choice_history: Vec<ChoiceRound>,
}

#[derive(Debug, Clone)]
pub struct PendingConfirmation {
    pub token: String,
    pub expires_at: f64,
    pub request_id: String,
    pub text: String,
    pub raw_text: String,
    pub plugin_match: PluginMatch,
    pub context_token: ContextToken,
    pub prompt: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnOutcome {
    pub status: String,
    pub message: String,
    pub spoken_message: String,
    pub wav: Vec<u8>,
    pub receipt_failed: bool,
    pub text: String,
    pub raw_text: String,
    pub request_id: String,
    pub parent_request_id: String,
    pub choice_token: Option<String>,
    pub choices: Vec<CandidateChoice>,
    pub confirm_token: Option<String>,
    pub confirm_prompt: String,
    pub confirm_action: String,
    pub alias_saved: Option<bool>,
}

fn multi_app_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)和|与|及|并|或|\band\b|\bor\b").unwrap())
}

fn remember_ordinal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:记住(?:并?选择|并?选)?第?([一二三123])个?|(?:选择|选)?第?([一二三123])个?(?:并?记住))$",
        )
        .unwrap()
    })
}

fn plain_ordinal_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:选|选择)?第?([一二三123])个?$").unwrap())
}

fn browse_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:按字母|字母)([a-zA-Z])(?:找|查找)?|拼写(.+)$").unwrap())
}

fn is_choice_cancel(compact: &str) -> bool {
    is_cancel_utterance(compact)
        || matches!(
            compact,
            "不打开了" | "不要打开" | "不选了" | "不要了" | "结束" | "退出"
        )
}

fn is_choice_reply(compact: &str) -> bool {
    is_choice_cancel(compact)
        || remember_ordinal_re().is_match(compact)
        || plain_ordinal_re().is_match(compact)
        || matches!(compact, "都不是" | "没有" | "下一组")
        || browse_re().is_match(compact)
}

fn ordinal_index(digit: &str) -> Option<usize> {
    match digit {
        "一" | "1" => Some(0),
        "二" | "2" => Some(1),
        "三" | "3" => Some(2),
        _ => None,
    }
}

fn default_status_message(status: &str) -> &'static str {
    match status {
        "ok" => "操作已完成",
        "degraded" => "操作已执行，未能确认结果",
        "error" => "操作失败",
        "blocked" => "此操作未获允许",
        "not_found" => "未找到目标应用",
        "ambiguous" => "无法确定应用，请再说一次",
        "clarify" => "无法确定操作，请再说一次",
        "busy" => "执行器正忙",
        "timeout" => "操作仍可能执行，尚未确认结果",
        "empty" => "未识别到内容",
        _ => "操作未完成",
    }
}

fn canonical_target(app: &crate::contracts::AppEntry) -> Option<(String, String)> {
    let head = app.argv.first()?;
    let args = app.argv[1..].join(" ").trim().to_string();
    Some((head.replace('/', "\\").to_lowercase(), args))
}

fn collapse_identical_exact(
    exact: Vec<crate::app_names::NameMatch>,
    vocab: &AppVocabulary,
) -> Vec<crate::app_names::NameMatch> {
    if exact.len() <= 1 {
        return exact;
    }
    let mut unique: BTreeSet<(String, String)> = BTreeSet::new();
    for m in &exact {
        let Some(app) = vocab.apps.get(&m.identity) else {
            return exact;
        };
        let Some(target) = canonical_target(app) else {
            return exact;
        };
        unique.insert(target);
    }
    if unique.len() == 1 {
        vec![exact.into_iter().next().unwrap()]
    } else {
        exact
    }
}

/// Pure, port-injected end-to-end turn pipeline covering plugin routing, adaptive app naming,
/// 120s single-use candidate selection, voice alias learning, and 15s context-bound high-risk confirmation.
pub struct TurnPipeline {
    pub asr: Arc<dyn AsrBackend>,
    pub tts: Arc<dyn TtsBackend>,
    pub system: Arc<dyn SystemController>,
    pub snapshot: Box<dyn Fn() -> IndexSnapshot + Send + Sync>,
    pub plugin_router: Option<Arc<PluginRouter>>,
    pub profile: Option<LocalProfile>,
    pub trace: Option<Arc<TraceRecorder>>,
    pub audit: Option<Arc<AuditLog>>,
    pub clock: Box<dyn Fn() -> f64 + Send + Sync>,
    pub adaptive_names: bool,
    pub execution_timeout_secs: f64,
    pub pending_choice: Option<PendingChoice>,
    pub pending_confirm: Option<PendingConfirmation>,
    browse_rows: Vec<CandidateChoice>,
    browse_offset: usize,
    rule_router: RuleRouter,
}

impl TurnPipeline {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        asr: Arc<dyn AsrBackend>,
        tts: Arc<dyn TtsBackend>,
        system: Arc<dyn SystemController>,
        snapshot: impl Fn() -> IndexSnapshot + Send + Sync + 'static,
        plugin_router: Option<Arc<PluginRouter>>,
        profile: Option<LocalProfile>,
        clock: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Self {
        Self {
            asr,
            tts,
            system,
            snapshot: Box::new(snapshot),
            plugin_router,
            profile,
            trace: None,
            audit: None,
            clock: Box::new(clock),
            adaptive_names: true,
            execution_timeout_secs: 2.0,
            pending_choice: None,
            pending_confirm: None,
            browse_rows: Vec::new(),
            browse_offset: 0,
            rule_router: RuleRouter::new(RouterConfig::default()).expect("default router config"),
        }
    }

    fn current_snapshot(&self) -> IndexSnapshot {
        let base = (self.snapshot)();
        if let Some(profile) = &self.profile {
            profile.apply(&base).unwrap_or(base)
        } else {
            base
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn synth_outcome(
        &self,
        status: &str,
        message: &str,
        spoken_override: Option<String>,
        text: &str,
        raw_text: &str,
        request_id: &str,
        parent_request_id: &str,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        self.synth_outcome_with_tts(
            status,
            message,
            spoken_override,
            text,
            raw_text,
            request_id,
            parent_request_id,
            cancel,
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn synth_outcome_with_tts(
        &self,
        status: &str,
        message: &str,
        spoken_override: Option<String>,
        text: &str,
        raw_text: &str,
        request_id: &str,
        parent_request_id: &str,
        cancel: Option<&CancelToken>,
        synth_tts: bool,
    ) -> Option<TurnOutcome> {
        if cancel.is_some_and(CancelToken::is_cancelled) || status == "cancelled" {
            return None;
        }
        let msg = if message.is_empty() {
            default_status_message(status).to_string()
        } else {
            message.to_string()
        };
        let spoken = spoken_override.unwrap_or_else(|| msg.clone());
        let mut wav = Vec::new();
        let mut receipt_failed = false;
        if synth_tts && status != "empty" {
            match self.tts.synth(&spoken) {
                Ok(bytes) => wav = bytes,
                Err(_) => receipt_failed = true,
            }
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return None;
        }
        Some(TurnOutcome {
            status: status.to_string(),
            message: msg,
            spoken_message: spoken,
            wav,
            receipt_failed,
            text: text.to_string(),
            raw_text: raw_text.to_string(),
            request_id: request_id.to_string(),
            parent_request_id: parent_request_id.to_string(),
            choice_token: None,
            choices: Vec::new(),
            confirm_token: None,
            confirm_prompt: String::new(),
            confirm_action: String::new(),
            alias_saved: None,
        })
    }

    /// Process one voice/text turn. Returns `None` if cancelled.
    pub fn process_pcm(
        &mut self,
        pcm: &[u8],
        cancel: Option<&CancelToken>,
        recognized: Option<AsrResult>,
    ) -> Option<TurnOutcome> {
        if let Some(audit) = &self.audit {
            let mut extra = Map::new();
            extra.insert("audio".into(), audio_metadata(pcm, 16000));
            audit.request().emit("request_start", extra);
        }

        // 1) Active high-risk confirmation takes precedence.
        if self.pending_confirm.is_some() {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                self.pending_confirm = None;
                return None;
            }
            let asr = match recognized {
                Some(r) => r,
                None => match self.asr.finalize(pcm) {
                    Ok(r) => r,
                    Err(_) => {
                        return self.synth_outcome(
                            "error",
                            "操作失败",
                            None,
                            "",
                            "",
                            "",
                            "",
                            cancel,
                        );
                    }
                },
            };
            let heard = normalize(&asr.text);
            return self.voice_confirm_action(&heard, cancel);
        }

        // 2) Active candidate choice dialog (unless user speaks a brand new command).
        if self.pending_choice.is_some() {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                self.pending_choice = None;
                return None;
            }
            let asr = match recognized {
                Some(r) => r,
                None => match self.asr.finalize(pcm) {
                    Ok(r) => r,
                    Err(_) => {
                        return self.synth_outcome(
                            "error",
                            "操作失败",
                            None,
                            "",
                            "",
                            "",
                            "",
                            cancel,
                        );
                    }
                },
            };
            let heard = normalize(&asr.text);
            let compact = strip_reply_fillers(&heard);
            if !is_choice_reply(&compact) && self.is_fresh_command(&heard) {
                // User started a fresh command (launch, close game, volume, media, etc.);
                // drop old pending choice and route the new utterance normally.
                self.pending_choice = None;
                return self.run_fresh_turn(asr, cancel);
            }
            return self.voice_choice_with_raw(&heard, &asr.text, cancel);
        }

        self.pending_choice = None;
        self.pending_confirm = None;
        let asr = match recognized {
            Some(r) => r,
            None => match self.asr.finalize(pcm) {
                Ok(r) => r,
                Err(_) => {
                    return self.synth_outcome("error", "操作失败", None, "", "", "", "", cancel);
                }
            },
        };
        self.run_fresh_turn(asr, cancel)
    }

    fn is_fresh_command(&self, heard: &str) -> bool {
        if heard.is_empty() {
            return false;
        }
        if immediate_app(heard).is_some() {
            return true;
        }
        if split_compound_clauses(heard).len() >= 2 {
            return true;
        }
        if let Some(router) = &self.plugin_router {
            let ctx = router.collect_context(self.system.as_ref());
            if router.match_utterance(heard, &ctx).is_some() {
                return true;
            }
        }
        if self.rule_router.route(heard, &[]).status == "ready" {
            return true;
        }
        ["关闭", "退出", "关掉", "结束"]
            .iter()
            .any(|prefix| heard.starts_with(prefix) && heard.len() > prefix.len())
    }

    fn ensure_outcome_tts(
        &self,
        mut out: TurnOutcome,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return None;
        }
        if out.wav.is_empty() && out.status != "empty" && !out.spoken_message.is_empty() {
            match self.tts.synth(&out.spoken_message) {
                Ok(bytes) => out.wav = bytes,
                Err(_) => out.receipt_failed = true,
            }
        }
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return None;
        }
        Some(out)
    }

    fn run_fresh_turn(
        &mut self,
        asr: AsrResult,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return None;
        }
        let req_id = next_token_id();
        let raw_text = asr.text.clone();
        let text = normalize(&raw_text);
        if let Some(trace) = &self.trace {
            let _ = trace.record_stage("asr", "ok", asr.latency_ms);
            let _ = trace.record_stage("normalize", "ok", 0.0);
        }
        if text.is_empty() {
            return self.synth_outcome("empty", "", None, &text, &raw_text, &req_id, "", cancel);
        }

        let clauses = split_compound_clauses(&text);
        if clauses.len() > MAX_COMPOUND_STEPS {
            return self.synth_outcome(
                "clarify",
                "一次最多执行两个操作",
                None,
                &text,
                &raw_text,
                &req_id,
                "",
                cancel,
            );
        }
        if clauses.len() == 2 {
            if clauses
                .iter()
                .any(|clause| is_high_risk_text(clause) && !clause.contains("取消"))
            {
                return self.synth_outcome(
                    "blocked",
                    "复合口令包含高危操作，已停止",
                    None,
                    &text,
                    &raw_text,
                    &req_id,
                    "",
                    cancel,
                );
            }
            let out1 =
                self.execute_single_clause(&clauses[0], &raw_text, &req_id, cancel, false)?;
            if !matches!(out1.status.as_str(), "ok" | "degraded") {
                let mut final_out = self.ensure_outcome_tts(out1, cancel)?;
                final_out.text = text.clone();
                final_out.raw_text = raw_text.clone();
                return Some(final_out);
            }
            let out2 =
                self.execute_single_clause(&clauses[1], &raw_text, &req_id, cancel, false)?;
            if !matches!(out2.status.as_str(), "ok" | "degraded") {
                let mut final_out = self.ensure_outcome_tts(out2, cancel)?;
                final_out.text = text.clone();
                final_out.raw_text = raw_text.clone();
                return Some(final_out);
            }
            let status = if out1.status == "ok" && out2.status == "ok" {
                "ok"
            } else {
                "degraded"
            };
            let message = if out1.message == out2.message {
                out1.message.clone()
            } else if out1.message.is_empty() {
                out2.message.clone()
            } else if out2.message.is_empty() {
                out1.message.clone()
            } else {
                format!("{}；{}", out1.message, out2.message)
            };
            return self.synth_outcome(
                status, &message, None, &text, &raw_text, &req_id, "", cancel,
            );
        }

        self.execute_single_clause(&text, &raw_text, &req_id, cancel, true)
    }

    fn execute_single_clause(
        &mut self,
        text: &str,
        raw_text: &str,
        req_id: &str,
        cancel: Option<&CancelToken>,
        synth_tts: bool,
    ) -> Option<TurnOutcome> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return None;
        }
        let req_id = req_id.to_string();
        let raw_text = raw_text.to_string();
        let text = text.to_string();

        let snapshot = self.current_snapshot();
        let target_hint = app_query(&text);
        let candidates = retrieve(&target_hint, &snapshot, 4).unwrap_or_default();
        self.browse_rows.clear();
        self.browse_offset = 0;

        let mut execution_snapshot = snapshot.clone();
        let mut plugin_match: Option<PluginMatch> = None;
        let mut probed_context = None;
        let mut outcome: Option<RouteResult> = None;
        let mut intent: Option<(String, String)> = None;

        if let Some(router) = &self.plugin_router {
            let ctx = router.collect_context(self.system.as_ref());
            let matched = router.match_utterance(&text, &ctx);
            let high_risk_allowed = matched.as_ref().is_some_and(|pm| {
                let safe_cancel =
                    matches!(pm.action_id.as_str(), "cancel_shutdown" | "cancel_reminder");
                (pm.confirm && pm.risk == "high") || safe_cancel
            });
            if is_percent_volume_text(&text) {
                outcome = Some(RouteResult::with_message(
                    "clarify",
                    "暂不支持百分比音量，请说明调大或调小几格",
                ));
            } else if is_high_risk_text(&text) && !high_risk_allowed {
                outcome = Some(RouteResult::with_message("blocked", "高危操作已拦截"));
            } else if let Some(pm) = matched {
                let core_dec = core_decision_for(&pm);
                if let Some(dec) = &core_dec
                    && matches!(dec.tool.as_str(), "launch_app" | "activate")
                    && self.adaptive_names
                {
                    let app_slot = dec
                        .slots
                        .get("app")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    intent = Some((dec.tool.clone(), app_slot));
                } else if pm.confirm {
                    let prompt = if pm.confirm_prompt.is_empty() {
                        "请确认是否执行此操作".to_string()
                    } else {
                        pm.confirm_prompt.clone()
                    };
                    let token = next_token_id();
                    let expires = (self.clock)() + CONFIRM_TTL_SECS;
                    let qname = pm.qualified_name();
                    let pending = PendingConfirmation {
                        token: token.clone(),
                        expires_at: expires,
                        request_id: req_id.clone(),
                        text: text.clone(),
                        raw_text: raw_text.clone(),
                        plugin_match: pm,
                        context_token: ctx.context_token(),
                        prompt: prompt.clone(),
                    };
                    self.pending_confirm = Some(pending);
                    let mut out = self.synth_outcome(
                        "needs_confirm",
                        &prompt,
                        None,
                        &text,
                        &raw_text,
                        &req_id,
                        "",
                        cancel,
                    )?;
                    out.confirm_token = Some(token);
                    out.confirm_prompt = prompt;
                    out.confirm_action = qname;
                    return Some(out);
                } else if let Some(dec) = core_dec {
                    if matches!(dec.tool.as_str(), "launch_app" | "activate") {
                        let prefix = if dec.tool == "launch_app" {
                            "打开"
                        } else {
                            "切换到"
                        };
                        let app_slot = dec.slots.get("app").and_then(|v| v.as_str()).unwrap_or("");
                        outcome = Some(
                            self.rule_router
                                .route(&format!("{prefix}{app_slot}"), &candidates),
                        );
                    } else {
                        outcome = Some(RouteResult::ready(Some(dec)));
                    }
                } else {
                    outcome = Some(RouteResult::ready(None));
                    plugin_match = Some(pm);
                }
            }
            probed_context = Some(ctx);
        } else if self.adaptive_names {
            intent = immediate_app(&text);
        }

        if outcome.is_none()
            && let Some((tool, alias)) = intent
        {
            let vocab = AppVocabulary::new(&snapshot);
            let matches = vocab.lookup(&alias, 4);
            let exact =
                collapse_identical_exact(matches.into_iter().filter(|m| m.exact).collect(), &vocab);
            if exact.is_empty() && multi_app_re().is_match(&alias) {
                return self.synth_outcome(
                    "clarify",
                    "请一次说明一个应用",
                    None,
                    &text,
                    &raw_text,
                    &req_id,
                    "",
                    cancel,
                );
            }
            if exact.len() == 1 {
                let app = vocab.apps[&exact[0].identity].clone();
                execution_snapshot = IndexSnapshot::new(vec![app.clone()]);
                let mut slots = BTreeMap::new();
                slots.insert("app".into(), Value::String(app.name));
                outcome = Some(RouteResult::ready(
                    Decision::new(tool, slots, 1.0, "rule").ok(),
                ));
            } else {
                let choices = vocab.candidates(&alias, 3);
                let pending = PendingChoice {
                    token: next_token_id(),
                    expires_at: (self.clock)() + CHOICE_TTL_SECS,
                    request_id: req_id.clone(),
                    text: text.clone(),
                    raw_text: raw_text.clone(),
                    choice_alias: alias,
                    choice_tool: tool,
                    choices,
                    choice_history: Vec::new(),
                };
                return self.offer_choice(pending, None, cancel);
            }
        } else if outcome.is_none() {
            let empty: &[Candidate] = &[];
            let routed = self.rule_router.route(
                &text,
                if self.adaptive_names {
                    empty
                } else {
                    &candidates
                },
            );
            if self.adaptive_names
                && routed.status == "ready"
                && routed
                    .decision
                    .as_ref()
                    .is_some_and(|d| matches!(d.tool.as_str(), "launch_app" | "activate"))
            {
                outcome = Some(RouteResult::with_message(
                    "clarify",
                    "请明确说出打开或切换及应用名称",
                ));
            } else {
                outcome = Some(routed);
            }
        }

        let routed =
            outcome.unwrap_or_else(|| RouteResult::with_message("clarify", "无法确定操作"));
        let exec_res = if routed.status == "ready" {
            if let (Some(pm), Some(ctx), Some(router)) =
                (plugin_match, probed_context, &self.plugin_router)
            {
                PluginExecutor::new(
                    Arc::clone(&self.system),
                    router.plugins.clone(),
                    execution_snapshot,
                    self.execution_timeout_secs,
                )
                .execute(&pm, &ctx, cancel)
            } else if let Some(dec) = routed.decision {
                match Executor::new(
                    Arc::clone(&self.system),
                    execution_snapshot,
                    self.execution_timeout_secs,
                ) {
                    Ok(exec) => exec.execute(&dec, cancel),
                    Err(_) => ExecutorResult::new("blocked", "无效操作参数"),
                }
            } else {
                ExecutorResult::new("blocked", "无效操作参数")
            }
        } else {
            ExecutorResult::new(routed.status, routed.message)
        };

        self.synth_outcome_with_tts(
            &exec_res.status,
            &exec_res.message,
            None,
            &text,
            &raw_text,
            &req_id,
            "",
            cancel,
            synth_tts,
        )
    }

    fn offer_choice(
        &mut self,
        pending: PendingChoice,
        custom_prefix: Option<&str>,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        let listing = pending
            .choices
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{}，{}", i + 1, c.name))
            .collect::<Vec<_>>()
            .join("；");
        let spoken = if !listing.is_empty() {
            format!("{listing}。选哪个？")
        } else {
            "没找到匹配应用，请重新说或按字母查找".to_string()
        };
        let lead = custom_prefix.unwrap_or(if !pending.choices.is_empty() {
            "请选择目标应用"
        } else {
            "未找到匹配，可说按字母 C 找或拼写名称"
        });
        let full_message = format!(
            "{lead}{}。可说第几个、记住第几个、都不是、按字母 C 找、拼写名称、下一组或取消",
            if listing.is_empty() {
                String::new()
            } else {
                format!("。{listing}")
            }
        );

        let token = pending.token.clone();
        let choices = pending.choices.clone();
        let text = pending.text.clone();
        let raw_text = pending.raw_text.clone();
        let req_id = pending.request_id.clone();

        let mut out = self.synth_outcome(
            "needs_choice",
            &full_message,
            Some(spoken),
            &text,
            &raw_text,
            &req_id,
            "",
            cancel,
        )?;
        self.pending_choice = Some(pending);
        out.choice_token = Some(token);
        out.choices = choices;
        Some(out)
    }

    pub fn voice_confirm_action(
        &mut self,
        heard: &str,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        let Some(pending) = self.pending_confirm.clone() else {
            return self.synth_outcome(
                "clarify",
                "确认已失效，未执行",
                None,
                heard,
                heard,
                "",
                "",
                cancel,
            );
        };
        if (self.clock)() > pending.expires_at || cancel.is_some_and(CancelToken::is_cancelled) {
            self.pending_confirm = None;
            return self.synth_outcome(
                "clarify",
                "确认已失效，未执行",
                None,
                heard,
                heard,
                "",
                "",
                cancel,
            );
        }
        if is_confirm_utterance(heard) {
            return self.confirm_action(&pending.token, true, cancel);
        }
        self.pending_confirm = None;
        if is_cancel_utterance(heard) {
            return self.synth_outcome(
                "clarify",
                "已取消，未执行",
                None,
                heard,
                heard,
                "",
                "",
                cancel,
            );
        }
        self.synth_outcome(
            "clarify",
            "未听到明确确认，已取消操作",
            None,
            heard,
            heard,
            "",
            "",
            cancel,
        )
    }

    pub fn confirm_action(
        &mut self,
        token: &str,
        approved: bool,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        let pending = self.pending_confirm.take();
        let Some(pending) = pending else {
            return self.synth_outcome(
                "clarify",
                "确认已失效，未执行",
                None,
                "",
                "",
                "",
                "",
                cancel,
            );
        };
        if pending.token != token
            || (self.clock)() > pending.expires_at
            || cancel.is_some_and(CancelToken::is_cancelled)
        {
            return self.synth_outcome(
                "clarify",
                "确认已失效，未执行",
                None,
                "",
                "",
                "",
                "",
                cancel,
            );
        }
        if !approved {
            return self.synth_outcome("clarify", "已取消，未执行", None, "", "", "", "", cancel);
        }
        let Some(router) = &self.plugin_router else {
            return self.synth_outcome("blocked", "插件系统未启用", None, "", "", "", "", cancel);
        };

        let live_context = router.collect_context(self.system.as_ref());
        let exec_res = if live_context.context_token() != pending.context_token {
            ExecutorResult::new("clarify", "当前窗口已变化，确认已失效，未执行")
        } else {
            PluginExecutor::new(
                Arc::clone(&self.system),
                router.plugins.clone(),
                self.current_snapshot(),
                self.execution_timeout_secs,
            )
            .execute(&pending.plugin_match, &live_context, cancel)
        };
        self.synth_outcome(
            &exec_res.status,
            &exec_res.message,
            None,
            &pending.text,
            &pending.raw_text,
            &next_token_id(),
            &pending.request_id,
            cancel,
        )
    }

    pub fn voice_choice(
        &mut self,
        heard: &str,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        self.voice_choice_with_raw(heard, heard, cancel)
    }

    fn voice_choice_with_raw(
        &mut self,
        heard: &str,
        raw_heard: &str,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        let Some(pending) = self.pending_choice.clone() else {
            return self.synth_outcome(
                "clarify",
                "确认已失效，请重新说出名称",
                None,
                heard,
                raw_heard,
                "",
                "",
                cancel,
            );
        };
        if (self.clock)() > pending.expires_at {
            self.pending_choice = None;
            return self.synth_outcome(
                "clarify",
                "确认已失效，请重新说出名称",
                None,
                heard,
                raw_heard,
                "",
                "",
                cancel,
            );
        }

        let compact = strip_reply_fillers(heard);
        if is_choice_cancel(&compact) {
            self.pending_choice = None;
            return self.synth_outcome(
                "clarify",
                "已取消，未执行",
                None,
                heard,
                raw_heard,
                "",
                "",
                cancel,
            );
        }

        if let Some(caps) = remember_ordinal_re().captures(&compact) {
            let digit = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map(|m| m.as_str())
                .unwrap_or("");
            if let Some(idx) = ordinal_index(digit)
                && let Some(choice) = pending.choices.get(idx)
            {
                return self.confirm_choice(&pending.token, Some(&choice.identity), true, cancel);
            }
        }

        if let Some(caps) = plain_ordinal_re().captures(&compact)
            && let Some(idx) = ordinal_index(&caps[1])
            && let Some(choice) = pending.choices.get(idx)
        {
            return self.confirm_choice(&pending.token, Some(&choice.identity), false, cancel);
        }

        if matches!(compact.as_str(), "都不是" | "没有" | "下一组") {
            let next_page = compact == "下一组" && !self.browse_rows.is_empty();
            return self.browse_choices("", next_page, cancel);
        }

        if let Some(caps) = browse_re().captures(&compact) {
            let prefix = caps
                .get(1)
                .or_else(|| caps.get(2))
                .map(|m| m.as_str())
                .unwrap_or("");
            return self.browse_choices(prefix, false, cancel);
        }

        self.pending_choice = None;
        let prompt = if pending.choices.is_empty() {
            "未识别选择，请说按字母 C 找、拼写名称或取消"
        } else {
            "未识别选择，请说第一个、都不是或取消"
        };
        let refreshed = PendingChoice {
            token: next_token_id(),
            ..pending
        };
        let mut out = self.offer_choice(refreshed, Some(prompt), cancel)?;
        out.text = heard.to_string();
        out.raw_text = raw_heard.to_string();
        Some(out)
    }

    pub fn browse_choices(
        &mut self,
        prefix: &str,
        next_page: bool,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        let pending = self.pending_choice.take();
        let Some(mut pending) = pending else {
            return self.synth_outcome(
                "clarify",
                "确认已失效，请重新说出名称",
                None,
                "",
                "",
                "",
                "",
                cancel,
            );
        };
        if (self.clock)() > pending.expires_at || cancel.is_some_and(CancelToken::is_cancelled) {
            return self.synth_outcome(
                "clarify",
                "确认已失效，请重新说出名称",
                None,
                "",
                "",
                "",
                "",
                cancel,
            );
        }

        let snapshot = self.current_snapshot();
        let vocab = AppVocabulary::new(&snapshot);
        if next_page {
            self.browse_offset += 3;
        } else {
            self.browse_rows = vocab.browse(prefix);
            self.browse_offset = 0;
        }
        let rows: Vec<CandidateChoice> = self
            .browse_rows
            .iter()
            .skip(self.browse_offset)
            .take(3)
            .cloned()
            .collect();
        pending.choice_history.push(ChoiceRound {
            choices: pending.choices,
            feedback: if next_page {
                "next".into()
            } else if !prefix.is_empty() {
                "search".into()
            } else {
                "reject_all".into()
            },
            prefix: prefix.to_string(),
        });
        pending.choices = rows;
        pending.token = next_token_id();
        let lead = if pending.choices.is_empty() {
            "本组没有应用，请重新按字母或拼写查找"
        } else {
            "请选择目标应用"
        };
        self.offer_choice(pending, Some(lead), cancel)
    }

    pub fn confirm_choice(
        &mut self,
        token: &str,
        target_identity: Option<&str>,
        remember: bool,
        cancel: Option<&CancelToken>,
    ) -> Option<TurnOutcome> {
        let pending = self.pending_choice.take();
        let Some(pending) = pending else {
            return self.synth_outcome(
                "clarify",
                "确认已失效，请重新说出名称",
                None,
                "",
                "",
                "",
                "",
                cancel,
            );
        };
        if pending.token != token
            || (self.clock)() > pending.expires_at
            || cancel.is_some_and(CancelToken::is_cancelled)
        {
            return self.synth_outcome(
                "clarify",
                "确认已失效，请重新说出名称",
                None,
                "",
                "",
                "",
                "",
                cancel,
            );
        }
        let Some(target) = target_identity else {
            self.pending_choice = Some(pending);
            return self.browse_choices("", false, cancel);
        };
        if !pending.choices.iter().any(|c| c.identity == target) {
            return self.synth_outcome("clarify", "无效选择，未执行", None, "", "", "", "", cancel);
        }

        let snapshot = self.current_snapshot();
        let Some(app) = snapshot
            .apps
            .iter()
            .find(|a| app_identity(a) == target)
            .cloned()
        else {
            return self.synth_outcome(
                "not_found",
                "应用已不可用，请重新说出名称",
                None,
                "",
                "",
                "",
                "",
                cancel,
            );
        };

        let mut slots = BTreeMap::new();
        slots.insert("app".into(), Value::String(app.name.clone()));
        let exec_res = match Decision::new(pending.choice_tool.clone(), slots, 1.0, "confirmation")
            .and_then(|dec| {
                Executor::new(
                    Arc::clone(&self.system),
                    IndexSnapshot::new(vec![app.clone()]),
                    self.execution_timeout_secs,
                )
                .map(|exec| exec.execute(&dec, cancel))
            }) {
            Ok(res) => res,
            Err(_) => ExecutorResult::new("blocked", "无效操作参数"),
        };

        let mut alias_saved = None;
        if remember
            && let Some(profile) = &self.profile
            && !matches!(exec_res.status.as_str(), "cancelled" | "blocked" | "busy")
        {
            alias_saved = Some(profile.remember(&pending.choice_alias, &app).is_ok());
        }

        let spoken_override = if alias_saved == Some(true) {
            let base = if exec_res.message.is_empty() {
                default_status_message(&exec_res.status)
            } else {
                &exec_res.message
            };
            Some(format!("已记住称呼，{base}"))
        } else {
            None
        };

        let mut out = self.synth_outcome(
            &exec_res.status,
            &exec_res.message,
            spoken_override,
            &pending.text,
            &pending.raw_text,
            &next_token_id(),
            &pending.request_id,
            cancel,
        )?;
        out.alias_saved = alias_saved;
        Some(out)
    }
}
