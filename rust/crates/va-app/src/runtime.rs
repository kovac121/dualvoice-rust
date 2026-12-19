//! Multi-threaded single-process Desktop Host Runtime for `va-app`.
//!
//! Architecture (`PLAN.md §2`):
//! - Bounded `crossbeam_channel`s connect UI (`AppCommand` / `UiUpdate`), Gamepad (`GamepadEvent`
//!   + Mode B BT Opus mic `Vec<i16>`), WASAPI Audio (`Vec<f32>`), and background discovery workers.
//! - Cold-start parallelization & cache-first readiness:
//!   1) Immediately emits `Booting` (`Tray` + `Island`) so the tray icon appears in < 100 ms.
//!   2) Loads cached index, declarative plugins + Steam L2, SAPI TTS (+ prerendered phrases), and
//!      ASR backend (via config factory — Iron Rule 1: NEVER `if model ==`) in parallel threads.
//!   3) Marks ready with `cold_start_ms`, then runs background app/Steam discovery refresh and
//!      updates filtered StreamingZipformer hotwords without ever overwriting `aliases.json`.
//! - Instant TTS barge-in (`AGENTS.md §5.7`): stops `BargeInPlayer` BEFORE opening/activating
//!   any microphone stream on PTT, UI voice start, or wake-word trigger.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, Select, Sender, bounded};
use serde_json::{Map, Value};
use va_audio_asr::{
    AsrConfig, AudioCapture, BargeInPlayer, InputRouteMode, KeywordSpotter, KeywordSpotterConfig,
    SileroVad, SileroVadConfig, StreamingSession, StreamingZipformerBackend,
    build_asr_backend_with_base_dir, f32_to_pcm16_bytes, i16_slice_to_pcm_bytes, is_near_silence,
    list_input_devices, pcm16_to_wav, resample_to_16k_mono, rms_f32, rms_i16, wav_to_pcm16,
};
use va_core::audit::{AuditLog, TraceRecorder};
use va_core::contracts::{
    AppEntry, AsrBackend, AsrResult, CoreError, DiscoveryPort, IndexSnapshot, SystemController,
    TtsBackend, VerifyState, app_identity,
};
use va_core::executor::CancelToken;
use va_core::plugins::PluginRouter;
use va_core::profile::{LocalProfile, write_json_atomic};
use va_core::session::{TurnOutcome, TurnPipeline};
use va_gamepad::{
    GamepadEvent, GamepadService, canonical_binding_spec, format_binding_spec,
    is_ds5_untethered_running, resolve_effective_binding,
};
use va_os_win::{
    CachedDiscovery, HotkeyPttEvent, PttHotkeyWatcher, SapiTtsBackend, SapiTtsConfig,
    WindowsDiscoveryPort, WindowsSystemController, list_sapi_voices,
};
use va_plugin_steam::{
    WindowsSteamLocator, enumerate_steam_app_entries, load_plugin_router_with_builtin_adapters,
};

use crate::config::{
    AppRuntimeConfig, GAMEPAD_MODE_BT_MIC_BRIDGE, SYSTEM_DEFAULT_INPUT,
    current_process_working_set_mb, normalize_gamepad_mode, normalize_input_mode,
};
use crate::ui_state::{
    AppCommand, AssistantMode, DashboardPage, DashboardSnapshot, HistoryRecord, IslandPosition,
    IslandViewState, LatencyBreakdown, RuntimeSettingsSnapshot, TrayStatus, UiUpdate,
    status_label_zh,
};

/// Common spoken phrases pre-rendered into the SAPI TTS in-memory WAV cache at startup.
pub const PRERENDER_PHRASES: &[&str] = &[
    "操作已完成",
    "已取消",
    "未识别到内容",
    "请确认是否执行此操作",
];

const HISTORY_MAX_BYTES: u64 = 2 * 1024 * 1024;
const HISTORY_MAX_ROWS: usize = 100;
const ISLAND_TOAST_DURATION: Duration = Duration::from_millis(2800);
const PARTIAL_UI_INTERVAL: Duration = Duration::from_millis(50);

/// Callback invoked whenever the runtime pushes a [`UiUpdate`], allowing the Win32 UI thread
/// to wake instantaneously via `PostMessageW` with zero polling.
pub type WakeUiCallback = Arc<dyn Fn() + Send + Sync>;

/// Capability trait for ASR backends that support incremental streaming and dynamic hotwords.
///
/// Keeps the runtime main loop completely decoupled from concrete model names (Iron Rule 1).
pub trait StreamingAsrPort: Send + Sync {
    fn start_stream(&self) -> Result<Box<dyn StreamingSessionPort>, CoreError>;
    fn set_hotwords(&self, hotwords: &[String]) -> usize;
}

/// Active incremental streaming ASR session handle.
pub trait StreamingSessionPort: Send {
    fn accept_samples(&mut self, samples: &[f32]);
    fn partial_text(&self) -> String;
    fn finish(self: Box<Self>) -> AsrResult;
}

impl StreamingSessionPort for StreamingSession {
    fn accept_samples(&mut self, samples: &[f32]) {
        StreamingSession::accept_samples(self, samples);
    }

    fn partial_text(&self) -> String {
        StreamingSession::partial_text(self)
    }

    fn finish(self: Box<Self>) -> AsrResult {
        StreamingSession::finish(*self)
    }
}

impl StreamingAsrPort for StreamingZipformerBackend {
    fn start_stream(&self) -> Result<Box<dyn StreamingSessionPort>, CoreError> {
        let session = StreamingZipformerBackend::start_stream(self)?;
        Ok(Box::new(session))
    }

    fn set_hotwords(&self, hotwords: &[String]) -> usize {
        StreamingZipformerBackend::set_hotwords(self, hotwords)
    }
}

/// Injectable dependencies for constructing [`RuntimeHandle`] in production or deterministic tests.
pub struct RuntimeDeps {
    pub config: AppRuntimeConfig,
    pub wake_ui: Option<WakeUiCallback>,
    pub system: Option<Arc<dyn SystemController>>,
    pub asr: Option<Arc<dyn AsrBackend>>,
    pub streaming_asr: Option<Arc<dyn StreamingAsrPort>>,
    pub tts: Option<Arc<dyn TtsBackend>>,
    pub initial_snapshot: Option<IndexSnapshot>,
    pub plugin_router: Option<Arc<PluginRouter>>,
    pub discovery_port: Option<Arc<dyn DiscoveryPort + Send + Sync>>,
    /// When `false`, skips opening real WASAPI capture, Win32 `waveOut` playback, HID gamepad,
    /// and SAPI enumeration so tests run deterministically with zero hardware side effects.
    pub enable_hardware: bool,
    /// Optional test hook invoked immediately whenever TTS barge-in aborts playback.
    pub on_barge_in: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl RuntimeDeps {
    /// Production desktop host configuration using real Windows OS, WASAPI, SAPI, and DualSense ports.
    pub fn production(config: AppRuntimeConfig, wake_ui: Option<WakeUiCallback>) -> Self {
        Self {
            config,
            wake_ui,
            system: None,
            asr: None,
            streaming_asr: None,
            tts: None,
            initial_snapshot: None,
            plugin_router: None,
            discovery_port: None,
            enable_hardware: true,
            on_barge_in: None,
        }
    }
}

/// Handle to the running multi-threaded backend orchestrator.
pub struct RuntimeHandle {
    cmd_tx: Sender<AppCommand>,
    gamepad_tx: Sender<GamepadEvent>,
    worker: Option<JoinHandle<()>>,
}

impl RuntimeHandle {
    /// Start the production multi-threaded runtime orchestrator.
    pub fn start(
        config: AppRuntimeConfig,
        wake_ui: Option<WakeUiCallback>,
    ) -> (Self, Receiver<UiUpdate>) {
        Self::start_with_deps(RuntimeDeps::production(config, wake_ui))
    }

    /// Start the runtime orchestrator with explicit injectable dependencies (ideal for tests).
    pub fn start_with_deps(deps: RuntimeDeps) -> (Self, Receiver<UiUpdate>) {
        let (ui_tx, ui_rx) = bounded::<UiUpdate>(256);
        let (cmd_tx, cmd_rx) = bounded::<AppCommand>(64);
        let (gamepad_tx, gamepad_rx) = bounded::<GamepadEvent>(64);

        let worker_gamepad_tx = gamepad_tx.clone();
        let worker = thread::Builder::new()
            .name("va-runtime-orchestrator".into())
            .spawn(move || {
                run_orchestrator(deps, ui_tx, cmd_rx, worker_gamepad_tx, gamepad_rx);
            })
            .expect("failed to spawn va-runtime-orchestrator thread");

        let handle = Self {
            cmd_tx,
            gamepad_tx,
            worker: Some(worker),
        };
        (handle, ui_rx)
    }

    /// Clone a bounded sender for dispatching [`AppCommand`]s from Tray, Island, or Dashboard.
    pub fn cmd_sender(&self) -> Sender<AppCommand> {
        self.cmd_tx.clone()
    }

    /// Dispatch a single command to the runtime (returns `false` if runtime already exited).
    pub fn send(&self, cmd: AppCommand) -> bool {
        self.cmd_tx.send(cmd).is_ok()
    }

    /// Clone the bounded [`GamepadEvent`] sender (useful for injecting simulated gamepad events in tests).
    pub fn gamepad_sender(&self) -> Sender<GamepadEvent> {
        self.gamepad_tx.clone()
    }

    /// Request clean shutdown and join the orchestrator thread.
    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(AppCommand::Quit);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for RuntimeHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ============================================================================
// Internal Support Types & Adapters
// ============================================================================

enum InternalEvent {
    DiscoveryCompleted {
        result: Result<IndexSnapshot, CoreError>,
        steam_hotwords: Vec<String>,
    },
}

struct SilentTtsBackend;

impl TtsBackend for SilentTtsBackend {
    fn synth(&self, _text: &str) -> Result<Vec<u8>, CoreError> {
        Ok(Vec::new())
    }
}

struct UnavailableAsrBackend {
    reason: String,
}

impl AsrBackend for UnavailableAsrBackend {
    fn model_name(&self) -> &str {
        "unavailable"
    }

    fn finalize(&self, _pcm: &[u8]) -> Result<AsrResult, CoreError> {
        Err(CoreError::Io(self.reason.clone()))
    }
}

/// Wrapper around any [`TtsBackend`] that skips synthesis when TTS is disabled and records
/// exact per-turn synthesis latency in milliseconds.
struct GatedTtsBackend {
    inner: Arc<dyn TtsBackend>,
    enabled: Arc<AtomicBool>,
    last_ms_bits: Arc<AtomicU64>,
}

impl GatedTtsBackend {
    fn new(
        inner: Arc<dyn TtsBackend>,
        enabled: Arc<AtomicBool>,
        last_ms_bits: Arc<AtomicU64>,
    ) -> Self {
        Self {
            inner,
            enabled,
            last_ms_bits,
        }
    }
}

impl TtsBackend for GatedTtsBackend {
    fn warmup(&self) -> Result<(), CoreError> {
        self.inner.warmup()
    }

    fn prerender(&self, phrases: &[&str]) {
        self.inner.prerender(phrases);
    }

    fn synth(&self, text: &str) -> Result<Vec<u8>, CoreError> {
        if !self.enabled.load(Ordering::Acquire) || text.trim().is_empty() {
            self.last_ms_bits.store(0.0f64.to_bits(), Ordering::Release);
            return Ok(Vec::new());
        }
        let started = Instant::now();
        let res = self.inner.synth(text);
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.last_ms_bits
            .store(elapsed_ms.to_bits(), Ordering::Release);
        res
    }
}

/// Composite read-only Windows + Steam discovery port used for background index refreshes.
struct CompositeDiscoveryPort {
    win: WindowsDiscoveryPort,
    steam: WindowsSteamLocator,
}

impl CompositeDiscoveryPort {
    fn new() -> Self {
        Self {
            win: WindowsDiscoveryPort::new(),
            steam: WindowsSteamLocator::new(),
        }
    }
}

impl DiscoveryPort for CompositeDiscoveryPort {
    fn enumerate_apps(&self, source: &str) -> Result<Vec<AppEntry>, CoreError> {
        if source == "steam" {
            Ok(enumerate_steam_app_entries(&self.steam))
        } else {
            self.win.enumerate_apps(source)
        }
    }

    fn item_failures(&self) -> Vec<(String, String, String)> {
        self.win.item_failures()
    }
}

struct LoadedAsr {
    backend: Arc<dyn AsrBackend>,
    streaming: Option<Arc<dyn StreamingAsrPort>>,
    init_error: Option<String>,
}

/// Construct the configured ASR backend once, attaching the streaming capability trait when supported.
///
/// Uses serde-tagged [`AsrConfig`] and [`build_asr_backend_with_base_dir`] (Iron Rule 1).
fn load_asr_bundle(config: &AppRuntimeConfig) -> LoadedAsr {
    if let Ok(AsrConfig::StreamingZipformer(mut zcfg)) =
        serde_json::from_value::<AsrConfig>(config.raw.clone())
    {
        resolve_rel_in_place(&mut zcfg.encoder, &config.resource_root);
        resolve_rel_in_place(&mut zcfg.decoder, &config.resource_root);
        resolve_rel_in_place(&mut zcfg.joiner, &config.resource_root);
        resolve_rel_in_place(&mut zcfg.tokens, &config.resource_root);
        if let Some(ref mut bpe) = zcfg.bpe_vocab {
            resolve_rel_in_place(bpe, &config.resource_root);
        }
        match StreamingZipformerBackend::new(zcfg) {
            Ok(z) => {
                let arc = Arc::new(z);
                let backend: Arc<dyn AsrBackend> = arc.clone();
                let streaming: Arc<dyn StreamingAsrPort> = arc;
                return LoadedAsr {
                    backend,
                    streaming: Some(streaming),
                    init_error: None,
                };
            }
            Err(err) => {
                let msg = format!("ASR 初始化失败：{err}");
                return LoadedAsr {
                    backend: Arc::new(UnavailableAsrBackend {
                        reason: msg.clone(),
                    }),
                    streaming: None,
                    init_error: Some(msg),
                };
            }
        }
    }

    match build_asr_backend_with_base_dir(&config.raw, Some(&config.resource_root)) {
        Ok(backend) => LoadedAsr {
            backend,
            streaming: None,
            init_error: None,
        },
        Err(err) => {
            let msg = format!("ASR 初始化失败：{err}");
            LoadedAsr {
                backend: Arc::new(UnavailableAsrBackend {
                    reason: msg.clone(),
                }),
                streaming: None,
                init_error: Some(msg),
            }
        }
    }
}

fn resolve_rel_in_place(path: &mut PathBuf, root: &Path) {
    if !path.is_absolute() {
        *path = root.join(&*path);
    }
}

// ============================================================================
// Hotwords, History, and Timestamps
// ============================================================================

/// Collect deduplicated app names, aliases, personal aliases, and Steam game titles for hotword boosting.
pub fn collect_hotwords(snapshot: &IndexSnapshot, extra_steam: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut push = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.len() >= 2 && seen.insert(trimmed.to_lowercase()) {
            out.push(trimmed.to_string());
        }
    };

    for app in &snapshot.apps {
        push(&app.name);
        for alias in &app.personal_aliases {
            push(alias);
        }
        for alias in &app.aliases {
            push(alias);
        }
    }
    for term in extra_steam {
        push(term);
    }
    out
}

/// Read bounded request history from `pipeline.jsonl` (max 2 MiB tail, max 100 entries, newest first).
pub fn load_bounded_history(audit_path: &Path) -> Vec<HistoryRecord> {
    let Ok(mut file) = File::open(audit_path) else {
        return Vec::new();
    };
    let Ok(meta) = file.metadata() else {
        return Vec::new();
    };
    let file_len = meta.len();
    let truncated = file_len > HISTORY_MAX_BYTES;
    if truncated
        && file
            .seek(SeekFrom::End(-(HISTORY_MAX_BYTES as i64)))
            .is_err()
    {
        return Vec::new();
    }

    let mut buf = Vec::with_capacity(file_len.min(HISTORY_MAX_BYTES) as usize);
    if file.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if truncated {
        // Drop potentially partial first line after seeking into the middle of the file.
        let _ = lines.next();
    }

    let mut records = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(obj) = val.as_object() else {
            continue;
        };
        let event = obj.get("event").and_then(Value::as_str).unwrap_or("");
        if !matches!(event, "turn_result" | "result" | "outcome") {
            continue;
        }

        let request_id = obj
            .get("request_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let unix_ms = obj
            .get("timestamp_unix_ms")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let text_val = obj
            .get("text")
            .or_else(|| obj.get("raw_text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string();
        let message = obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let elapsed_ms = obj.get("elapsed_ms").and_then(Value::as_f64).unwrap_or(0.0);

        records.push(HistoryRecord {
            request_id,
            timestamp_display: format_unix_ms_display(unix_ms),
            text: text_val,
            status_label: status_label_zh(&status).to_string(),
            status,
            message,
            elapsed_ms,
            raw_json: trimmed.to_string(),
        });
    }

    records.reverse();
    records.truncate(HISTORY_MAX_ROWS);
    records
}

fn format_unix_ms_display(unix_ms: u64) -> String {
    if unix_ms == 0 {
        return String::new();
    }
    // Display UTC+8 / UTC civil timestamp deterministically without external date crates.
    let total_secs = (unix_ms / 1000) as i64;
    let secs_of_day = total_secs.rem_euclid(86_400);
    let days = total_secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn now_unix_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ============================================================================
// Runtime Controller & Multi-threaded Orchestrator
// ============================================================================

struct WakeEngine {
    kws: KeywordSpotter,
    vad: SileroVad,
    min_silence_s: f32,
    wait_timeout_s: f32,
}

/// Mutable state owned exclusively by the orchestrator thread.
pub struct RuntimeController {
    config: AppRuntimeConfig,
    profile: LocalProfile,
    audit: Arc<AuditLog>,
    ui_tx: Sender<UiUpdate>,
    wake_ui: Option<WakeUiCallback>,
    enable_hardware: bool,
    on_barge_in: Option<Arc<dyn Fn() + Send + Sync>>,

    // Ports & engines
    asr: Arc<dyn AsrBackend>,
    streaming_asr: Option<Arc<dyn StreamingAsrPort>>,
    sapi_tts: Option<Arc<SapiTtsBackend>>,
    tts_enabled_flag: Arc<AtomicBool>,
    last_tts_ms_bits: Arc<AtomicU64>,
    pipeline: TurnPipeline,
    shared_snapshot: Arc<RwLock<IndexSnapshot>>,
    base_snapshot: IndexSnapshot,
    discovery_port: Option<Arc<dyn DiscoveryPort + Send + Sync>>,
    internal_tx: Sender<InternalEvent>,
    audio_chunk_tx: Sender<Vec<f32>>,
    audio_capture: Option<AudioCapture>,
    player: BargeInPlayer,
    gamepad_service: Option<GamepadService>,
    hotkey_service: Option<PttHotkeyWatcher>,
    wake_engine: Option<WakeEngine>,

    // Live session / UI state
    mode: AssistantMode,
    window_visible: bool,
    status_line: String,
    partial_text: String,
    final_text: String,
    last_result_status: String,
    last_result_message: String,
    audio_level: f32,
    island_visible: bool,
    island_primary: String,
    island_secondary: String,
    island_hide_at: Option<Instant>,
    interruptible: bool,
    choice_token: Option<String>,
    choices: Vec<va_core::app_names::CandidateChoice>,
    selected_choice: usize,
    confirm_token: Option<String>,
    confirm_prompt: String,
    prompt_deadline: Option<Instant>,
    latency: LatencyBreakdown,
    history: Vec<HistoryRecord>,
    settings: RuntimeSettingsSnapshot,

    // Active recording / wake capture state
    active_cancel: CancelToken,
    active_stream: Option<Box<dyn StreamingSessionPort>>,
    recorded_pcm: Vec<u8>,
    using_bt_mic: bool,
    playing_tts: bool,
    last_partial_push: Instant,
    wake_capturing: bool,
    wake_started_at: Option<Instant>,
    wake_heard_speech: bool,
    wake_silence_since: Option<Instant>,
    discovery_in_flight: bool,
    discovery_threads: Vec<JoinHandle<()>>,
    steam_hotwords: Vec<String>,
    quit_requested: bool,
}

impl RuntimeController {
    fn emit_ui(&self, update: UiUpdate) {
        let _ = self.ui_tx.try_send(update);
        if let Some(ref wake) = self.wake_ui {
            wake();
        }
    }

    fn idle_mode(&self) -> AssistantMode {
        if self.settings.wake_enabled && self.settings.wake_available && self.wake_engine.is_some()
        {
            AssistantMode::WakeListening
        } else {
            AssistantMode::Idle
        }
    }

    fn build_tray_status(&self) -> TrayStatus {
        let tooltip = format!("离线语音助手 — {}", self.mode.badge_zh());
        TrayStatus {
            mode: self.mode,
            tooltip,
            window_visible: self.window_visible,
            recording: self.mode == AssistantMode::Recording,
            wake_available: self.settings.wake_available,
            wake_enabled: self.settings.wake_enabled,
            island_enabled: self.settings.island_enabled,
        }
    }

    fn build_island_state(&self) -> IslandViewState {
        let visible = self.settings.island_enabled
            && (self.island_visible
                || matches!(
                    self.mode,
                    AssistantMode::Booting
                        | AssistantMode::Recording
                        | AssistantMode::Processing
                        | AssistantMode::Confirm
                ));
        IslandViewState {
            visible,
            mode: self.mode,
            badge: self.mode.badge_zh().to_string(),
            accent_rgb: self.mode.accent_rgb(),
            primary_text: self.island_primary.clone(),
            secondary_text: self.island_secondary.clone(),
            level: self.audio_level,
            choices: self.choices.clone(),
            choice_token: self.choice_token.clone(),
            confirm_prompt: self.confirm_prompt.clone(),
            confirm_token: self.confirm_token.clone(),
            interruptible: self.interruptible,
            selected_index: self.selected_choice,
            gamepad_connected: self.settings.gamepad_connected,
            position: self.settings.island_position,
        }
    }

    fn build_dashboard_snapshot(&mut self) -> DashboardSnapshot {
        self.latency.memory_mb = current_process_working_set_mb();
        let apps = self
            .shared_snapshot
            .read()
            .map(|s| s.apps.clone())
            .unwrap_or_default();
        DashboardSnapshot {
            mode: self.mode,
            status_line: self.status_line.clone(),
            partial_text: self.partial_text.clone(),
            final_text: self.final_text.clone(),
            last_result_status: self.last_result_status.clone(),
            last_result_message: self.last_result_message.clone(),
            audio_level: self.audio_level,
            choice_token: self.choice_token.clone(),
            choices: self.choices.clone(),
            selected_choice: self.selected_choice,
            confirm_token: self.confirm_token.clone(),
            confirm_prompt: self.confirm_prompt.clone(),
            latency: self.latency.clone(),
            apps,
            history: self.history.clone(),
            settings: self.settings.clone(),
        }
    }

    fn emit_all(&mut self) {
        let tray = self.build_tray_status();
        let island = self.build_island_state();
        let dash = self.build_dashboard_snapshot();
        self.emit_ui(UiUpdate::Tray(tray));
        self.emit_ui(UiUpdate::Island(island));
        self.emit_ui(UiUpdate::Dashboard(Box::new(dash)));
    }

    fn emit_tray_and_island(&self) {
        self.emit_ui(UiUpdate::Tray(self.build_tray_status()));
        self.emit_ui(UiUpdate::Island(self.build_island_state()));
    }

    fn emit_dashboard(&mut self) {
        let dash = self.build_dashboard_snapshot();
        self.emit_ui(UiUpdate::Dashboard(Box::new(dash)));
    }

    /// Immediately abort any ongoing TTS playback (< 20 ms via `waveOutReset`) and invalidate
    /// any active turn cancel token (`AGENTS.md §5.7`).
    fn barge_in(&mut self) {
        self.player.stop();
        if let Some(ref hook) = self.on_barge_in {
            hook();
        }
        self.playing_tts = false;
        self.interruptible = false;
        self.active_cancel.cancel();
    }

    fn refresh_hotwords(&self) {
        let Some(ref streaming) = self.streaming_asr else {
            return;
        };
        let snapshot = self
            .shared_snapshot
            .read()
            .map(|s| s.clone())
            .unwrap_or_else(|_| IndexSnapshot::new(Vec::new()));
        let words = collect_hotwords(&snapshot, &self.steam_hotwords);
        let _ = streaming.set_hotwords(&words);
    }

    fn reapply_personal_aliases(&mut self) {
        let applied = self
            .profile
            .apply(&self.base_snapshot)
            .unwrap_or_else(|_| self.base_snapshot.clone());
        if let Ok(mut guard) = self.shared_snapshot.write() {
            *guard = applied;
        }
        self.refresh_hotwords();
    }

    /// True when the foreground window is a game or Steam Big Picture.
    ///
    /// In this state raw D-Pad / cross / circle / square navigation is disabled by default
    /// so shared read-only gamepad buttons never interfere with gameplay; confirmations must
    /// be handled through the voice loop or expire silently.
    fn is_game_zero_steal_active(&self) -> bool {
        let win = self.pipeline.system.foreground_window();
        if win.hwnd == 0 {
            return false;
        }
        let exe = win.exe_name.to_ascii_lowercase();
        let non_game = matches!(
            exe.as_str(),
            "explorer.exe"
                | "steam.exe"
                | "steamwebhelper.exe"
                | "searchhost.exe"
                | "shellexperiencehost.exe"
                | "taskmgr.exe"
                | "applicationframehost.exe"
        );
        if win.is_fullscreen && !non_game {
            return true;
        }
        if let Some(router) = &self.pipeline.plugin_router {
            let ctx = router.collect_context(self.pipeline.system.as_ref());
            if ctx.tags.contains("steam:big_picture") {
                return true;
            }
            if ctx.tags.contains("steam:in_game") {
                let title = win.title.to_lowercase();
                if let Some(game) = ctx.facts.get("steam.running_game")
                    && !game.is_empty()
                    && title.contains(&game.to_lowercase())
                {
                    return true;
                }
                if let Some(aliases) = ctx.facts.get("steam.running_game_aliases")
                    && aliases
                        .split('|')
                        .any(|alias| !alias.is_empty() && title.contains(&alias.to_lowercase()))
                {
                    return true;
                }
            }
        }
        false
    }

    fn sync_gamepad_nav(&self) {
        let active = (self.choice_token.is_some() || self.confirm_token.is_some())
            && !self.is_game_zero_steal_active();
        if let Some(ref gp) = self.gamepad_service {
            gp.set_nav_active(active);
        }
    }

    fn set_audio_route_mode(&self, route: &str) {
        if let Some(ref capture) = self.audio_capture {
            let mode = if route == SYSTEM_DEFAULT_INPUT {
                InputRouteMode::SystemDefault
            } else {
                InputRouteMode::Specific(route.to_string())
            };
            capture.set_route_mode(mode);
        }
    }

    fn ensure_wake_listening(&mut self) {
        if !self.enable_hardware || !self.settings.wake_enabled || !self.settings.wake_available {
            return;
        }
        if self.wake_engine.is_none()
            && let Some(ref wcfg) = self.config.wake_word
        {
            let kws_cfg = KeywordSpotterConfig {
                encoder: wcfg.encoder.clone(),
                decoder: wcfg.decoder.clone(),
                joiner: wcfg.joiner.clone(),
                tokens: wcfg.tokens.clone(),
                keywords: wcfg.keywords.clone(),
                keywords_file: None,
                num_threads: 1,
                max_active_paths: 4,
                num_trailing_blanks: 1,
                keywords_score: wcfg.keywords_score,
                keywords_threshold: wcfg.threshold,
                provider: "cpu".to_string(),
            };
            let mut vad_cfg = SileroVadConfig::from_model(&wcfg.vad_model);
            vad_cfg.min_silence_duration = wcfg.min_silence_s;

            match (KeywordSpotter::new(kws_cfg), SileroVad::new(vad_cfg)) {
                (Ok(kws), Ok(vad)) => {
                    self.wake_engine = Some(WakeEngine {
                        kws,
                        vad,
                        min_silence_s: wcfg.min_silence_s,
                        wait_timeout_s: wcfg.wait_timeout_s,
                    });
                }
                (Err(e), _) | (_, Err(e)) => {
                    self.status_line = format!("唤醒引擎初始化失败：{e}");
                    self.settings.wake_enabled = false;
                    return;
                }
            }
        }

        if let Some(ref mut engine) = self.wake_engine {
            engine.kws.reset();
            engine.vad.reset();
        }
        if let Some(ref capture) = self.audio_capture
            && !capture.is_capturing()
        {
            let _ = capture.start_session_with_sender(Some(self.audio_chunk_tx.clone()));
        }
        if self.mode == AssistantMode::Idle {
            self.mode = AssistantMode::WakeListening;
        }
    }

    fn stop_wake_listening(&mut self) {
        self.wake_capturing = false;
        self.wake_started_at = None;
        self.wake_heard_speech = false;
        self.wake_silence_since = None;
        if self.mode == AssistantMode::WakeListening {
            if let Some(ref capture) = self.audio_capture
                && capture.is_capturing()
            {
                capture.cancel_session();
            }
            self.mode = AssistantMode::Idle;
        }
    }

    fn begin_voice_capture(&mut self, from_wake: bool) {
        // Barge-in MUST run BEFORE opening/activating any microphone stream!
        self.barge_in();
        self.island_hide_at = None;
        self.active_cancel = CancelToken::new();
        self.partial_text.clear();
        self.recorded_pcm.clear();
        self.audio_level = 0.0;
        self.using_bt_mic = false;
        self.wake_capturing = from_wake;
        self.wake_started_at = if from_wake {
            Some(Instant::now())
        } else {
            None
        };
        self.wake_heard_speech = false;
        self.wake_silence_since = None;
        self.last_partial_push = Instant::now();

        if let Some(ref streaming) = self.streaming_asr {
            self.active_stream = streaming.start_stream().ok();
        } else {
            self.active_stream = None;
        }

        if self.enable_hardware {
            let prefer_bt = self.settings.gamepad_mode == GAMEPAD_MODE_BT_MIC_BRIDGE;
            if !from_wake
                && prefer_bt
                && let Some(ref gp) = self.gamepad_service
                && gp.start_bt_mic()
            {
                self.using_bt_mic = true;
            }
            if !self.using_bt_mic
                && let Some(ref capture) = self.audio_capture
            {
                if from_wake && capture.is_capturing() {
                    // Reuse the already-open WASAPI stream cleanly, discarding pre-wake audio.
                    let _ = capture.take_pcm_bytes();
                } else {
                    if capture.is_capturing() {
                        capture.cancel_session();
                    }
                    if let Err(err) =
                        capture.start_session_with_sender(Some(self.audio_chunk_tx.clone()))
                    {
                        self.mode = AssistantMode::Error;
                        self.status_line = format!("无法打开麦克风：{err}");
                        self.island_visible = true;
                        self.island_primary = self.status_line.clone();
                        self.island_secondary.clear();
                        self.island_hide_at = Some(Instant::now() + ISLAND_TOAST_DURATION);
                        self.emit_all();
                        return;
                    }
                }
            }
        }

        self.mode = AssistantMode::Recording;
        self.island_visible = true;
        self.island_primary = if from_wake {
            "已唤醒，请说指令…".to_string()
        } else {
            "正在聆听…".to_string()
        };
        self.island_secondary.clear();
        self.status_line = self.island_primary.clone();
        self.emit_all();
    }

    fn commit_voice_capture(&mut self) {
        if self.mode != AssistantMode::Recording {
            return;
        }
        let turn_started = Instant::now();
        let was_bt = self.using_bt_mic;
        self.using_bt_mic = false;
        self.wake_capturing = false;
        self.wake_started_at = None;
        self.wake_heard_speech = false;
        self.wake_silence_since = None;

        let pcm = if was_bt {
            if let Some(ref gp) = self.gamepad_service {
                gp.stop_bt_mic();
            }
            std::mem::take(&mut self.recorded_pcm)
        } else if self.enable_hardware {
            if let Some(ref capture) = self.audio_capture {
                capture.stop_session()
            } else {
                std::mem::take(&mut self.recorded_pcm)
            }
        } else {
            std::mem::take(&mut self.recorded_pcm)
        };

        if let Some(ref gp) = self.gamepad_service {
            gp.notify_recording_ended();
        }

        self.audio_level = 0.0;
        self.mode = AssistantMode::Processing;
        self.island_primary = if self.partial_text.is_empty() {
            "正在识别并执行…".to_string()
        } else {
            format!("「{}」", self.partial_text)
        };
        self.status_line = "正在处理…".to_string();
        self.emit_tray_and_island();

        // Save optional diagnostic WAV before running ASR so failures remain replayable.
        if self.settings.diagnostics_save_wav && !pcm.is_empty() {
            self.save_diagnostic_wav(&pcm);
        }

        let streamed_result = self.active_stream.take().map(|s| s.finish());
        self.execute_audio_pcm(&pcm, streamed_result, turn_started);
    }

    fn execute_audio_pcm(
        &mut self,
        pcm: &[u8],
        streamed_result: Option<AsrResult>,
        turn_started: Instant,
    ) {
        let cancel = self.active_cancel.clone();

        // Near-silence gate: never hallucinate text from pure silence.
        let i16_samples = pcm_bytes_to_i16_vec(pcm);
        let near_silent = is_near_silence(&i16_samples, self.config.silence_rms);
        let recognized = if let Some(res) = streamed_result {
            if near_silent && res.text.trim().is_empty() {
                AsrResult::new("", res.model, res.mode, res.latency_ms)
            } else {
                res
            }
        } else if near_silent {
            AsrResult::new("", self.asr.model_name(), "silence_gate", 0.0)
        } else {
            let asr_start = Instant::now();
            match self.asr.finalize(pcm) {
                Ok(mut res) => {
                    if res.latency_ms <= 0.0 {
                        res.latency_ms = asr_start.elapsed().as_secs_f64() * 1000.0;
                    }
                    res
                }
                Err(err) => {
                    self.record_error_outcome(&format!("语音识别失败：{err}"), turn_started);
                    return;
                }
            }
        };

        let asr_ms = recognized.latency_ms;
        self.last_tts_ms_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        let pipe_start = Instant::now();
        let outcome = self
            .pipeline
            .process_pcm(pcm, Some(&cancel), Some(recognized));
        let pipe_ms = pipe_start.elapsed().as_secs_f64() * 1000.0;
        let tts_ms = f64::from_bits(self.last_tts_ms_bits.load(Ordering::Acquire));
        let exec_and_route_ms = (pipe_ms - tts_ms).max(0.0);

        match outcome {
            Some(out) => {
                self.handle_turn_outcome(out, asr_ms, exec_and_route_ms, tts_ms, turn_started);
            }
            None => {
                self.finish_cancelled_turn();
            }
        }
    }

    fn cancel_voice(&mut self) {
        self.barge_in();
        self.active_stream = None;
        self.recorded_pcm.clear();
        self.partial_text.clear();
        self.audio_level = 0.0;
        self.wake_capturing = false;
        self.wake_started_at = None;
        self.wake_heard_speech = false;
        self.wake_silence_since = None;

        if self.using_bt_mic {
            if let Some(ref gp) = self.gamepad_service {
                gp.stop_bt_mic();
            }
            self.using_bt_mic = false;
        }
        if self.enable_hardware
            && let Some(ref capture) = self.audio_capture
            && capture.is_capturing()
        {
            capture.cancel_session();
        }
        if let Some(ref gp) = self.gamepad_service {
            gp.notify_recording_ended();
        }

        // Also clear any pending confirmation / candidate dialog if user cancels.
        self.pipeline.pending_choice = None;
        self.pipeline.pending_confirm = None;
        self.clear_interactive_prompts();
        self.finish_cancelled_turn();
    }

    fn finish_cancelled_turn(&mut self) {
        self.island_visible = false;
        self.island_hide_at = None;
        self.island_primary.clear();
        self.island_secondary.clear();
        self.status_line = "已取消".to_string();
        self.mode = self.idle_mode();
        if self.settings.wake_enabled && self.settings.wake_available {
            self.ensure_wake_listening();
        }
        self.emit_all();
    }

    fn clear_interactive_prompts(&mut self) {
        self.choice_token = None;
        self.choices.clear();
        self.selected_choice = 0;
        self.confirm_token = None;
        self.confirm_prompt.clear();
        self.prompt_deadline = None;
        self.sync_gamepad_nav();
    }

    fn record_error_outcome(&mut self, msg: &str, started: Instant) {
        self.clear_interactive_prompts();
        let total_ms = started.elapsed().as_secs_f64() * 1000.0;
        self.latency.total_ms = total_ms;
        self.last_result_status = "error".to_string();
        self.last_result_message = msg.to_string();
        self.status_line = msg.to_string();
        self.mode = AssistantMode::Error;
        self.island_visible = true;
        self.island_primary = msg.to_string();
        self.island_secondary.clear();
        self.island_hide_at = Some(Instant::now() + ISLAND_TOAST_DURATION);
        self.emit_all();
    }

    fn handle_turn_outcome(
        &mut self,
        outcome: TurnOutcome,
        asr_ms: f64,
        exec_and_route_ms: f64,
        tts_ms: f64,
        turn_started: Instant,
    ) {
        let total_ms = turn_started.elapsed().as_secs_f64() * 1000.0;
        self.latency.asr_ms = asr_ms;
        self.latency.route_ms = exec_and_route_ms * 0.25;
        self.latency.exec_ms = exec_and_route_ms * 0.75;
        self.latency.tts_ms = tts_ms;
        self.latency.total_ms = total_ms;

        if outcome.alias_saved == Some(true) {
            self.reapply_personal_aliases();
        }

        let display_message =
            if outcome.alias_saved == Some(true) && !outcome.spoken_message.trim().is_empty() {
                outcome.spoken_message.clone()
            } else {
                outcome.message.clone()
            };

        if !outcome.text.is_empty() {
            self.final_text = outcome.text.clone();
        } else if !outcome.raw_text.is_empty() {
            self.final_text = outcome.raw_text.clone();
        }
        self.partial_text.clear();
        self.last_result_status = outcome.status.clone();
        self.last_result_message = display_message.clone();
        self.status_line = display_message.clone();

        // Persist structured turn summary to `pipeline.jsonl` and update bounded history.
        self.append_audit_outcome(&outcome, &display_message, total_ms);
        self.history = load_bounded_history(&self.config.audit_path);

        let should_play_wav = self.settings.tts_enabled && !outcome.wav.is_empty();

        if outcome.status == "needs_choice" {
            self.confirm_token = None;
            self.confirm_prompt.clear();
            self.choice_token = outcome.choice_token.clone();
            self.choices = outcome.choices.clone();
            self.selected_choice = 0;
            self.sync_gamepad_nav();

            self.mode = AssistantMode::Confirm;
            self.island_visible = true;
            self.island_hide_at = None;
            self.prompt_deadline = Some(Instant::now() + Duration::from_secs(120));
            self.island_primary = if self.choices.is_empty() {
                "未找到匹配应用".to_string()
            } else {
                "请选择目标应用".to_string()
            };
            self.island_secondary = self.final_text.clone();
            self.interruptible = true;

            if should_play_wav && self.enable_hardware {
                self.player.play_wav(outcome.wav);
                self.playing_tts = true;
            }
        } else if outcome.status == "needs_confirm" {
            self.choice_token = None;
            self.choices.clear();
            self.selected_choice = 0;
            self.confirm_token = outcome.confirm_token.clone();
            self.confirm_prompt = outcome.confirm_prompt.clone();
            self.sync_gamepad_nav();

            self.mode = AssistantMode::Confirm;
            self.island_visible = true;
            self.island_hide_at = None;
            self.prompt_deadline = Some(Instant::now() + Duration::from_secs(15));
            self.island_primary = outcome.confirm_prompt.clone();
            self.island_secondary = self.final_text.clone();
            self.interruptible = true;

            if should_play_wav && self.enable_hardware {
                self.player.play_wav(outcome.wav);
                self.playing_tts = true;
            }
        } else {
            self.clear_interactive_prompts();
            self.island_visible = true;
            self.island_primary = display_message;
            self.island_secondary = self.final_text.clone();
            self.island_hide_at = Some(Instant::now() + ISLAND_TOAST_DURATION);

            if should_play_wav {
                self.interruptible = true;
                self.playing_tts = true;
                self.mode = AssistantMode::Playing;
                if self.enable_hardware {
                    self.player.play_wav(outcome.wav);
                }
            } else {
                self.interruptible = false;
                self.playing_tts = false;
                self.mode = if outcome.status == "error" {
                    AssistantMode::Error
                } else {
                    self.idle_mode()
                };
            }
        }

        if self.mode == AssistantMode::WakeListening {
            self.ensure_wake_listening();
        }
        self.emit_all();
    }

    fn append_audit_outcome(&self, outcome: &TurnOutcome, display_message: &str, elapsed_ms: f64) {
        let mut extra = Map::new();
        extra.insert("status".into(), Value::String(outcome.status.clone()));
        extra.insert("message".into(), Value::String(display_message.to_string()));
        extra.insert(
            "spoken_message".into(),
            Value::String(outcome.spoken_message.clone()),
        );
        extra.insert("text".into(), Value::String(outcome.text.clone()));
        extra.insert("raw_text".into(), Value::String(outcome.raw_text.clone()));
        extra.insert("elapsed_ms".into(), Value::from(elapsed_ms));
        if let Some(saved) = outcome.alias_saved {
            extra.insert("alias_saved".into(), Value::Bool(saved));
        }
        let req = self.audit.request();
        req.emit("turn_result", extra);
    }

    fn save_diagnostic_wav(&mut self, pcm: &[u8]) {
        let dir = &self.config.diagnostics_dir;
        if fs::create_dir_all(dir).is_err() {
            return;
        }
        let filename = format!("rec-{}.wav", now_unix_ms());
        let path = dir.join(filename);
        let wav = pcm16_to_wav(pcm, 16_000, 1);
        if fs::write(&path, wav).is_ok() {
            self.settings.last_diagnostic_wav = path.to_string_lossy().into_owned();
        }
    }

    fn spawn_background_discovery(&mut self) {
        if self.discovery_in_flight {
            return;
        }
        let port: Arc<dyn DiscoveryPort + Send + Sync> = match &self.discovery_port {
            Some(p) => Arc::clone(p),
            None if self.enable_hardware => Arc::new(CompositeDiscoveryPort::new()),
            None => return,
        };
        self.discovery_in_flight = true;

        let profile = self.profile.clone();
        let internal_tx = self.internal_tx.clone();
        let include_browser = self.config.default_browser;
        let collect_steam = self.enable_hardware;

        let mut sources: Vec<String> = Vec::new();
        if include_browser {
            sources.push("default_browser".into());
        }
        sources.extend([
            "start_menu".into(),
            "registry".into(),
            "uwp".into(),
            "steam".into(),
        ]);

        if let Ok(handle) = thread::Builder::new()
            .name("va-discovery-bg".into())
            .spawn(move || {
                let cached = CachedDiscovery::new(profile).with_sources(sources);
                let result = cached.refresh_sync(port.as_ref());
                let steam_hotwords = if collect_steam {
                    WindowsSteamLocator::new().steam_hotwords()
                } else {
                    Vec::new()
                };
                let _ = internal_tx.send(InternalEvent::DiscoveryCompleted {
                    result,
                    steam_hotwords,
                });
            })
        {
            self.discovery_threads.push(handle);
        } else {
            self.discovery_in_flight = false;
        }
    }

    fn handle_discovery_completed(
        &mut self,
        result: Result<IndexSnapshot, CoreError>,
        steam_hotwords: Vec<String>,
    ) {
        self.discovery_in_flight = false;
        self.steam_hotwords = steam_hotwords;
        match result {
            Ok(snapshot) => {
                self.base_snapshot = snapshot.clone();
                if let Ok(mut guard) = self.shared_snapshot.write() {
                    *guard = snapshot;
                }
                self.refresh_hotwords();
                let count = self
                    .shared_snapshot
                    .read()
                    .map(|s| s.apps.len())
                    .unwrap_or(0);
                self.status_line = format!("就绪；已索引 {count} 个应用");
            }
            Err(err) => {
                self.status_line = format!("应用扫描失败：{err}");
            }
        }
        self.emit_dashboard();
    }

    fn handle_submit_text(&mut self, text: String) {
        self.barge_in();
        self.active_cancel = CancelToken::new();
        let started = Instant::now();
        let recognized = AsrResult::new(text, "text-input", "text", 0.0);
        self.last_tts_ms_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        let cancel = self.active_cancel.clone();
        let outcome = self
            .pipeline
            .process_pcm(&[], Some(&cancel), Some(recognized));
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let tts_ms = f64::from_bits(self.last_tts_ms_bits.load(Ordering::Acquire));
        let exec_ms = (elapsed_ms - tts_ms).max(0.0);
        match outcome {
            Some(out) => self.handle_turn_outcome(out, 0.0, exec_ms, tts_ms, started),
            None => self.finish_cancelled_turn(),
        }
    }

    fn handle_choose_candidate(&mut self, token: String, index: usize, remember: bool) {
        self.barge_in();
        self.active_cancel = CancelToken::new();
        let started = Instant::now();
        let target_identity = self.choices.get(index).map(|c| c.identity.clone());
        let cancel = self.active_cancel.clone();
        self.last_tts_ms_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        let outcome = self.pipeline.confirm_choice(
            &token,
            target_identity.as_deref(),
            remember,
            Some(&cancel),
        );
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let tts_ms = f64::from_bits(self.last_tts_ms_bits.load(Ordering::Acquire));
        let exec_ms = (elapsed_ms - tts_ms).max(0.0);
        match outcome {
            Some(out) => self.handle_turn_outcome(out, 0.0, exec_ms, tts_ms, started),
            None => self.finish_cancelled_turn(),
        }
    }

    fn handle_confirm_action(&mut self, token: String, approved: bool) {
        self.barge_in();
        self.active_cancel = CancelToken::new();
        let started = Instant::now();
        let cancel = self.active_cancel.clone();
        self.last_tts_ms_bits
            .store(0.0f64.to_bits(), Ordering::Release);
        let outcome = self
            .pipeline
            .confirm_action(&token, approved, Some(&cancel));
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        let tts_ms = f64::from_bits(self.last_tts_ms_bits.load(Ordering::Acquire));
        let exec_ms = (elapsed_ms - tts_ms).max(0.0);
        match outcome {
            Some(out) => self.handle_turn_outcome(out, 0.0, exec_ms, tts_ms, started),
            None => self.finish_cancelled_turn(),
        }
    }

    fn handle_add_alias(&mut self, app_key: String, alias: String) {
        let target = self.shared_snapshot.read().ok().and_then(|snap| {
            snap.apps
                .iter()
                .find(|a| {
                    a.key.eq_ignore_ascii_case(&app_key)
                        || app_identity(a) == app_key
                        || a.name.eq_ignore_ascii_case(&app_key)
                })
                .cloned()
        });

        let Some(app) = target else {
            self.status_line = format!("未找到目标应用：{app_key}");
            self.emit_dashboard();
            return;
        };

        match self.profile.remember(&alias, &app) {
            Ok(()) => {
                self.reapply_personal_aliases();
                self.status_line = format!("已记住称呼「{}」→ {}", alias.trim(), app.name);
            }
            Err(err) => {
                self.status_line = format!("保存别名失败：{err}");
            }
        }
        self.emit_dashboard();
    }

    fn handle_remove_alias(&mut self, alias: String) {
        match self.profile.remove_alias(&alias) {
            Ok(true) => {
                self.reapply_personal_aliases();
                self.status_line = format!("已删除个人别名「{}」", alias.trim());
            }
            Ok(false) => {
                self.status_line = format!("未找到个人别名「{}」", alias.trim());
            }
            Err(err) => {
                self.status_line = format!("删除别名失败：{err}");
            }
        }
        self.emit_dashboard();
    }

    fn handle_export_history(&mut self, dest: String) {
        let trimmed = dest.trim();
        if trimmed.is_empty() {
            self.status_line = "导出路径不能为空".to_string();
            self.emit_dashboard();
            return;
        }
        let path = PathBuf::from(trimmed);
        let res = if path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        {
            let content = self
                .history
                .iter()
                .map(|r| r.raw_json.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = fs::create_dir_all(parent);
            }
            fs::write(&path, content).map_err(|e| CoreError::Io(e.to_string()))
        } else {
            write_json_atomic(&path, &self.history)
        };
        match res {
            Ok(()) => self.status_line = format!("已导出历史记录至 {}", path.display()),
            Err(err) => self.status_line = format!("导出历史失败：{err}"),
        }
        self.emit_dashboard();
    }

    fn handle_replay_diagnostic_wav(&mut self, raw_path: String) {
        let target = if raw_path.trim().is_empty() {
            self.settings.last_diagnostic_wav.clone()
        } else {
            raw_path.trim().to_string()
        };
        if target.is_empty() {
            self.status_line = "没有可回放的诊断录音".to_string();
            self.emit_dashboard();
            return;
        }
        let bytes = match fs::read(&target) {
            Ok(b) => b,
            Err(err) => {
                self.status_line = format!("读取诊断录音失败：{err}");
                self.emit_dashboard();
                return;
            }
        };
        let (samples, sample_rate, channels) = match wav_to_pcm16(&bytes) {
            Ok(parsed) => parsed,
            Err(err) => {
                self.status_line = format!("解析 WAV 失败：{err}");
                self.emit_dashboard();
                return;
            }
        };
        let pcm16k = if sample_rate == 16_000 && channels == 1 {
            i16_slice_to_pcm_bytes(&samples)
        } else {
            let f32_samples: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
            let mut resampled = Vec::new();
            resample_to_16k_mono(&f32_samples, sample_rate, channels as usize, &mut resampled);
            i16_slice_to_pcm_bytes(&resampled)
        };
        self.barge_in();
        self.active_cancel = CancelToken::new();
        let started = Instant::now();
        self.execute_audio_pcm(&pcm16k, None, started);
    }

    fn persist_preferences(&mut self) {
        if let Err(err) = self.config.save_preferences() {
            self.status_line = format!("偏好设置保存失败：{err}");
        }
    }

    fn reconfigure_gamepad(&mut self) {
        let gp_cfg = self.config.effective_gamepad_config();
        let untethered = self.enable_hardware && is_ds5_untethered_running();
        let active_binding = resolve_effective_binding(
            Some(gp_cfg.binding.as_str()),
            untethered,
            Some(gp_cfg.untethered_fallback_binding.as_str()),
        )
        .map(|(b, _)| b.join("+"))
        .unwrap_or_else(|_| gp_cfg.binding.clone());
        self.settings.gamepad_active_binding =
            format_binding_spec(Some(&active_binding)).unwrap_or(active_binding);
        self.settings.untethered_detected = untethered;

        if self.enable_hardware
            && let Some(ref mut gp) = self.gamepad_service
            && let Err(err) = gp.reconfigure(gp_cfg)
        {
            self.status_line = format!("手柄配置更新失败：{err}");
        }
    }

    fn handle_command(&mut self, cmd: AppCommand) {
        match cmd {
            AppCommand::StartVoice => self.begin_voice_capture(false),
            AppCommand::StopVoice => self.commit_voice_capture(),
            AppCommand::ToggleVoice => {
                if self.mode == AssistantMode::Recording {
                    self.commit_voice_capture();
                } else {
                    self.begin_voice_capture(false);
                }
            }
            AppCommand::CancelVoice => self.cancel_voice(),
            AppCommand::InterruptTts => {
                self.barge_in();
                if self.mode == AssistantMode::Playing {
                    self.mode = self.idle_mode();
                    self.island_hide_at = Some(Instant::now() + Duration::from_millis(400));
                }
                self.emit_all();
            }
            AppCommand::SubmitText(text) => self.handle_submit_text(text),
            AppCommand::ChooseCandidate {
                token,
                index,
                remember,
            } => self.handle_choose_candidate(token, index, remember),
            AppCommand::ConfirmAction { token, approved } => {
                self.handle_confirm_action(token, approved);
            }
            AppCommand::AddAlias { app_key, alias } => self.handle_add_alias(app_key, alias),
            AppCommand::RemoveAlias { alias } => self.handle_remove_alias(alias),
            AppCommand::RescanApps => {
                self.status_line = "正在重新扫描应用索引…".to_string();
                self.emit_dashboard();
                self.spawn_background_discovery();
            }
            AppCommand::RefreshHistory => {
                self.history = load_bounded_history(&self.config.audit_path);
                self.emit_dashboard();
            }
            AppCommand::ExportHistory(path) => self.handle_export_history(path),
            AppCommand::SetInputRoute(route) => {
                let norm = normalize_input_mode(&route);
                self.config.preferences.input_mode = norm.clone();
                self.settings.input_mode = norm.clone();
                self.set_audio_route_mode(&norm);
                self.persist_preferences();
                self.emit_dashboard();
            }
            AppCommand::SetTtsEnabled(enabled) => {
                self.config.preferences.tts_enabled = enabled;
                self.settings.tts_enabled = enabled;
                self.tts_enabled_flag.store(enabled, Ordering::Release);
                if !enabled {
                    self.barge_in();
                }
                self.persist_preferences();
                self.emit_dashboard();
            }
            AppCommand::SetTtsVoice(voice) => {
                let cleaned = voice.trim().to_string();
                self.config.preferences.tts_voice = cleaned.clone();
                self.settings.tts_voice = cleaned.clone();
                if let Some(ref sapi) = self.sapi_tts {
                    let mut cfg = sapi.config();
                    cfg.voice_id = if cleaned.is_empty() {
                        None
                    } else {
                        Some(cleaned)
                    };
                    if sapi.set_config(cfg).is_ok() {
                        let sapi_bg = Arc::clone(sapi);
                        let _ = thread::Builder::new()
                            .name("va-tts-prerender".into())
                            .spawn(move || {
                                sapi_bg.prerender(PRERENDER_PHRASES);
                            });
                    }
                }
                self.persist_preferences();
                self.emit_dashboard();
            }
            AppCommand::SetWakeEnabled(enabled) => {
                let effective = enabled && self.settings.wake_available;
                self.config.preferences.wake_enabled = effective;
                self.settings.wake_enabled = effective;
                if effective {
                    self.ensure_wake_listening();
                } else {
                    self.stop_wake_listening();
                }
                self.persist_preferences();
                self.emit_all();
            }
            AppCommand::SetIslandEnabled(enabled) => {
                self.config.preferences.island_enabled = enabled;
                self.settings.island_enabled = enabled;
                if !enabled {
                    self.island_visible = false;
                }
                self.persist_preferences();
                self.emit_all();
            }
            AppCommand::SetIslandPosition(pos) => {
                self.config.preferences.island_position = pos;
                self.settings.island_position = pos;
                self.persist_preferences();
                self.emit_tray_and_island();
                self.emit_dashboard();
            }
            AppCommand::SetGamepadEnabled(enabled) => {
                self.config.preferences.gamepad_enabled = enabled;
                self.settings.gamepad_enabled = enabled;
                self.reconfigure_gamepad();
                self.persist_preferences();
                self.emit_dashboard();
            }
            AppCommand::SetGamepadMode(mode) => {
                let norm = normalize_gamepad_mode(&mode);
                self.config.preferences.gamepad_mode = norm.clone();
                self.settings.gamepad_mode = norm;
                self.reconfigure_gamepad();
                self.persist_preferences();
                self.emit_dashboard();
            }
            AppCommand::SetGamepadBinding(binding) => {
                match canonical_binding_spec(Some(binding.as_str())) {
                    Ok(canon) => {
                        self.config.preferences.gamepad_binding = canon.clone();
                        self.settings.gamepad_binding = canon;
                        self.reconfigure_gamepad();
                        self.persist_preferences();
                    }
                    Err(err) => {
                        self.status_line = format!("无效手柄按键绑定：{err}");
                    }
                }
                self.emit_dashboard();
            }
            AppCommand::SetDiagnosticsSaveWav(enabled) => {
                self.config.preferences.diagnostics_save_wav = enabled;
                self.settings.diagnostics_save_wav = enabled;
                self.persist_preferences();
                self.emit_dashboard();
            }
            AppCommand::ReplayDiagnosticWav(path) => self.handle_replay_diagnostic_wav(path),
            AppCommand::OpenDashboard(page) => {
                self.window_visible = true;
                self.history = load_bounded_history(&self.config.audit_path);
                self.emit_ui(UiUpdate::OpenDashboard(page));
                self.emit_ui(UiUpdate::Tray(self.build_tray_status()));
                self.emit_dashboard();
            }
            AppCommand::HideDashboard => {
                self.window_visible = false;
                self.emit_ui(UiUpdate::HideDashboard);
                self.emit_ui(UiUpdate::Tray(self.build_tray_status()));
            }
            AppCommand::ToggleDashboard => {
                self.window_visible = !self.window_visible;
                self.emit_ui(UiUpdate::ToggleDashboard);
                self.emit_ui(UiUpdate::Tray(self.build_tray_status()));
                if self.window_visible {
                    self.history = load_bounded_history(&self.config.audit_path);
                    self.emit_dashboard();
                }
            }
            AppCommand::Quit => {
                self.barge_in();
                if self.enable_hardware
                    && let Some(ref capture) = self.audio_capture
                {
                    capture.cancel_session();
                }
                if let Some(ref mut gp) = self.gamepad_service {
                    gp.stop();
                }
                if let Some(ref mut hk) = self.hotkey_service {
                    hk.stop();
                }
                self.quit_requested = true;
                self.emit_ui(UiUpdate::Quit);
            }
        }
    }

    fn handle_gamepad_event(&mut self, event: GamepadEvent) {
        if matches!(
            &event,
            GamepadEvent::NavUp
                | GamepadEvent::NavDown
                | GamepadEvent::NavLeft
                | GamepadEvent::NavRight
                | GamepadEvent::NavConfirm
                | GamepadEvent::NavRemember
                | GamepadEvent::NavCancel
        ) && self.is_game_zero_steal_active()
        {
            return;
        }
        match event {
            GamepadEvent::PttStart => {
                self.barge_in();
                self.begin_voice_capture(false);
            }
            GamepadEvent::PttCommit => {
                self.commit_voice_capture();
            }
            GamepadEvent::PttCancel => {
                self.cancel_voice();
            }
            GamepadEvent::PttToggle => {
                if self.mode == AssistantMode::Recording {
                    self.commit_voice_capture();
                } else {
                    self.barge_in();
                    self.begin_voice_capture(false);
                }
            }
            GamepadEvent::NavUp => {
                if !self.choices.is_empty() {
                    self.selected_choice = if self.selected_choice == 0 {
                        self.choices.len() - 1
                    } else {
                        self.selected_choice - 1
                    };
                    self.emit_tray_and_island();
                    self.emit_dashboard();
                }
            }
            GamepadEvent::NavDown => {
                if !self.choices.is_empty() {
                    self.selected_choice = (self.selected_choice + 1) % self.choices.len();
                    self.emit_tray_and_island();
                    self.emit_dashboard();
                }
            }
            GamepadEvent::NavLeft | GamepadEvent::NavRight => {}
            GamepadEvent::NavConfirm => {
                if let Some(token) = self.choice_token.clone() {
                    self.handle_choose_candidate(token, self.selected_choice, false);
                } else if let Some(token) = self.confirm_token.clone() {
                    self.handle_confirm_action(token, true);
                }
            }
            GamepadEvent::NavRemember => {
                if let Some(token) = self.choice_token.clone() {
                    self.handle_choose_candidate(token, self.selected_choice, true);
                }
            }
            GamepadEvent::NavCancel => {
                if let Some(token) = self.confirm_token.clone() {
                    self.handle_confirm_action(token, false);
                } else if self.choice_token.is_some() || self.mode == AssistantMode::Recording {
                    self.cancel_voice();
                }
            }
            GamepadEvent::Connected {
                product_name,
                transport: _,
                active_binding,
                untethered_detected,
            } => {
                self.settings.gamepad_connected = true;
                self.settings.gamepad_product = product_name;
                self.settings.gamepad_active_binding =
                    format_binding_spec(Some(&active_binding)).unwrap_or(active_binding);
                self.settings.untethered_detected = untethered_detected;
                self.emit_tray_and_island();
                self.emit_dashboard();
            }
            GamepadEvent::Disconnected => {
                self.settings.gamepad_connected = false;
                self.settings.gamepad_product.clear();
                self.emit_tray_and_island();
                self.emit_dashboard();
            }
            GamepadEvent::BindingChanged {
                active_binding,
                untethered_detected,
            } => {
                self.settings.gamepad_active_binding =
                    format_binding_spec(Some(&active_binding)).unwrap_or(active_binding);
                self.settings.untethered_detected = untethered_detected;
                self.emit_dashboard();
            }
            GamepadEvent::BridgeError(msg) => {
                self.status_line = format!("手柄桥接提示：{msg}");
                self.emit_dashboard();
            }
        }
    }

    fn handle_audio_chunk_f32(&mut self, chunk: Vec<f32>) {
        if chunk.is_empty() {
            return;
        }
        let rms = rms_f32(&chunk);
        self.audio_level = (rms * 5.0).clamp(0.0, 1.0);

        if self.mode == AssistantMode::WakeListening {
            if let Some(ref mut engine) = self.wake_engine
                && let Some(_kw) = engine.kws.accept_samples(&chunk)
            {
                engine.vad.reset();
                self.begin_voice_capture(true);
            }
            return;
        }

        if self.mode != AssistantMode::Recording {
            return;
        }

        if !self.enable_hardware {
            self.recorded_pcm
                .extend_from_slice(&f32_to_pcm16_bytes(&chunk));
        }
        self.feed_streaming_samples(&chunk);

        if self.wake_capturing {
            let mut should_commit = false;
            if let Some(ref mut engine) = self.wake_engine {
                let speech = engine.vad.accept_samples(&chunk);
                if speech {
                    self.wake_heard_speech = true;
                    self.wake_silence_since = None;
                } else if self.wake_heard_speech {
                    if engine.vad.has_speech_segment() {
                        let _ = engine.vad.pop_speech_segment();
                        should_commit = true;
                    } else {
                        let since = self.wake_silence_since.get_or_insert_with(Instant::now);
                        if since.elapsed().as_secs_f32() >= engine.min_silence_s {
                            should_commit = true;
                        }
                    }
                }
                if let Some(started) = self.wake_started_at
                    && started.elapsed().as_secs_f32() >= engine.wait_timeout_s
                {
                    should_commit = true;
                }
            }
            if should_commit {
                self.commit_voice_capture();
            }
        }
    }

    fn handle_bt_mic_chunk_i16(&mut self, samples: Vec<i16>) {
        if samples.is_empty() || self.mode != AssistantMode::Recording || !self.using_bt_mic {
            return;
        }
        let rms = rms_i16(&samples);
        self.audio_level = (rms * 5.0).clamp(0.0, 1.0);
        self.recorded_pcm
            .extend_from_slice(&i16_slice_to_pcm_bytes(&samples));
        let floats: Vec<f32> = samples.iter().map(|&s| s as f32 / 32768.0).collect();
        self.feed_streaming_samples(&floats);
    }

    fn feed_streaming_samples(&mut self, chunk: &[f32]) {
        let mut partial_changed = false;
        if let Some(ref mut stream) = self.active_stream {
            stream.accept_samples(chunk);
            let next = stream.partial_text();
            if !next.is_empty() && next != self.partial_text {
                self.partial_text = next;
                self.island_primary = format!("「{}」", self.partial_text);
                partial_changed = true;
            }
        }
        if partial_changed || self.last_partial_push.elapsed() >= PARTIAL_UI_INTERVAL {
            self.last_partial_push = Instant::now();
            self.emit_ui(UiUpdate::Island(self.build_island_state()));
            if self.window_visible || partial_changed {
                self.emit_dashboard();
            }
        }
    }

    fn reconcile_verification_updates(&mut self) {
        let updates = self.pipeline.system.take_verification_updates();
        if updates.is_empty() {
            return;
        }
        let mut changed = false;
        for update in updates {
            if update.state != VerifyState::Verified {
                continue;
            }
            let matches_live = self.last_result_status == "degraded"
                && (self.last_result_message.contains(&update.target_name)
                    || self.final_text.contains(&update.target_name));
            if matches_live {
                self.last_result_status = "ok".to_string();
                self.last_result_message = update.message.clone();
                self.status_line = update.message.clone();
                if self.island_visible
                    && matches!(
                        self.mode,
                        AssistantMode::Idle
                            | AssistantMode::WakeListening
                            | AssistantMode::Error
                            | AssistantMode::Playing
                    )
                {
                    self.island_primary = update.message.clone();
                }
                if let Some(first) = self.history.first_mut()
                    && first.status == "degraded"
                    && (first.text.contains(&update.target_name)
                        || first.message.contains(&update.target_name))
                {
                    first.status = "ok".to_string();
                    first.status_label = status_label_zh("ok").to_string();
                    first.message = update.message.clone();
                }
                changed = true;
            }
            if let Some(audit) = &self.pipeline.audit {
                let mut extra = Map::new();
                extra.insert("status".into(), Value::String("ok".into()));
                extra.insert("message".into(), Value::String(update.message.clone()));
                extra.insert(
                    "target_key".into(),
                    Value::String(update.target_key.clone()),
                );
                extra.insert("async_verified".into(), Value::Bool(true));
                audit.request().emit("verification_update", extra);
            }
        }
        if changed {
            self.emit_all();
        }
    }

    fn handle_tick(&mut self) {
        self.reconcile_verification_updates();
        let mut dirty_island = false;
        let mut dirty_all = false;

        if let Some(deadline) = self.prompt_deadline
            && Instant::now() >= deadline
            && self.mode == AssistantMode::Confirm
        {
            self.pipeline.pending_choice = None;
            self.pipeline.pending_confirm = None;
            self.clear_interactive_prompts();
            self.island_visible = false;
            self.island_hide_at = None;
            self.island_primary.clear();
            self.island_secondary.clear();
            self.status_line = "待确认已超时收起".to_string();
            self.mode = self.idle_mode();
            if self.mode == AssistantMode::WakeListening {
                self.ensure_wake_listening();
            }
            dirty_all = true;
        }

        if self.choice_token.is_some() || self.confirm_token.is_some() {
            self.sync_gamepad_nav();
        }

        if self.playing_tts && self.enable_hardware && !self.player.is_playing() {
            self.playing_tts = false;
            if self.mode == AssistantMode::Playing {
                self.interruptible = false;
                self.mode = self.idle_mode();
                if self.mode == AssistantMode::WakeListening {
                    self.ensure_wake_listening();
                }
                dirty_all = true;
            }
        }

        if let Some(deadline) = self.island_hide_at
            && Instant::now() >= deadline
        {
            let can_hide = matches!(
                self.mode,
                AssistantMode::Idle | AssistantMode::WakeListening | AssistantMode::Error
            );
            if can_hide {
                self.island_hide_at = None;
                self.island_visible = false;
                dirty_island = true;
                if self.mode == AssistantMode::Error {
                    self.mode = self.idle_mode();
                    dirty_all = true;
                }
            }
        }

        if dirty_all {
            self.emit_all();
        } else if dirty_island {
            self.emit_ui(UiUpdate::Island(self.build_island_state()));
        }
    }

    fn next_select_timeout(&self) -> Duration {
        if self.playing_tts || self.mode == AssistantMode::Recording {
            return Duration::from_millis(50);
        }
        let now = Instant::now();
        let mut next = Duration::from_millis(250);
        for deadline in [self.island_hide_at, self.prompt_deadline]
            .into_iter()
            .flatten()
        {
            if deadline <= now {
                return Duration::from_millis(10);
            }
            next = next.min((deadline - now).min(Duration::from_millis(100)));
        }
        next
    }

    fn join_background_threads(&mut self) {
        for handle in self.discovery_threads.drain(..) {
            let _ = handle.join();
        }
    }
}

fn pcm_bytes_to_i16_vec(pcm: &[u8]) -> Vec<i16> {
    let count = pcm.len() / 2;
    let mut out = Vec::with_capacity(count);
    for &chunk in pcm.as_chunks::<2>().0 {
        out.push(i16::from_le_bytes(chunk));
    }
    out
}

fn emit_booting_state(
    ui_tx: &Sender<UiUpdate>,
    wake_ui: Option<&WakeUiCallback>,
    config: &AppRuntimeConfig,
) {
    let tray = TrayStatus {
        mode: AssistantMode::Booting,
        tooltip: "离线语音助手 — 初始化中".to_string(),
        window_visible: false,
        recording: false,
        wake_available: config.wake_available(),
        wake_enabled: config.preferences.wake_enabled && config.wake_available(),
        island_enabled: config.preferences.island_enabled,
    };
    let island = IslandViewState {
        visible: config.preferences.island_enabled,
        mode: AssistantMode::Booting,
        badge: AssistantMode::Booting.badge_zh().to_string(),
        accent_rgb: AssistantMode::Booting.accent_rgb(),
        primary_text: "正在初始化语音引擎…".to_string(),
        secondary_text: String::new(),
        level: 0.0,
        choices: Vec::new(),
        choice_token: None,
        confirm_prompt: String::new(),
        confirm_token: None,
        interruptible: false,
        selected_index: 0,
        gamepad_connected: false,
        position: config.preferences.island_position,
    };
    let _ = ui_tx.try_send(UiUpdate::Tray(tray));
    let _ = ui_tx.try_send(UiUpdate::Island(island));
    if let Some(wake) = wake_ui {
        wake();
    }
}

fn run_orchestrator(
    deps: RuntimeDeps,
    ui_tx: Sender<UiUpdate>,
    cmd_rx: Receiver<AppCommand>,
    gamepad_tx: Sender<GamepadEvent>,
    gamepad_rx: Receiver<GamepadEvent>,
) {
    let boot_start = Instant::now();
    let config = deps.config;
    let wake_ui = deps.wake_ui;
    let enable_hardware = deps.enable_hardware;

    // 1) Immediately emit Booting state so Win32 Tray appears in < 100 ms.
    emit_booting_state(&ui_tx, wake_ui.as_ref(), &config);

    // 2) Cold-start parallelization: load cached index, plugins, TTS (+ prerender), and ASR in parallel.
    let profile = LocalProfile::new(&config.profile_dir);
    let injected_snapshot = deps.initial_snapshot;
    let injected_plugins = deps.plugin_router;
    let injected_tts = deps.tts;
    let injected_asr = deps.asr;
    let injected_streaming = deps.streaming_asr;
    let injected_system = deps.system;

    let (
        (base_snapshot, initial_history, available_inputs, available_voices),
        plugin_router,
        (tts_backend, sapi_tts),
        loaded_asr,
    ) = thread::scope(|s| {
        let profile_ref = &profile;
        let audit_path = config.audit_path.clone();
        let t_cache = s.spawn(move || {
            let base = if let Some(snap) = injected_snapshot {
                profile_ref.apply(&snap).unwrap_or(snap)
            } else if let Some(cached) = profile_ref.cached_snapshot() {
                profile_ref.apply(&cached).unwrap_or(cached)
            } else {
                IndexSnapshot::new(Vec::new())
            };
            let history = load_bounded_history(&audit_path);
            let (inputs, voices) = if enable_hardware {
                let mut ins = vec![SYSTEM_DEFAULT_INPUT.to_string()];
                for dev in list_input_devices() {
                    if !ins.contains(&dev.id) {
                        ins.push(dev.id);
                    }
                }
                let mut vs = vec![String::new()];
                for v in list_sapi_voices() {
                    vs.push(v.name);
                }
                (ins, vs)
            } else {
                (vec![SYSTEM_DEFAULT_INPUT.to_string()], vec![String::new()])
            };
            (base, history, inputs, voices)
        });

        let plugins_dir = config.plugins_dir.clone();
        let t_plugins = s.spawn(move || {
            if let Some(router) = injected_plugins {
                Some(router)
            } else if plugins_dir.is_dir() {
                load_plugin_router_with_builtin_adapters(&plugins_dir)
                    .ok()
                    .map(Arc::new)
            } else {
                None
            }
        });

        let tts_voice_pref = config.preferences.tts_voice.clone();
        let t_tts = s.spawn(
            move || -> (Arc<dyn TtsBackend>, Option<Arc<SapiTtsBackend>>) {
                if let Some(tts) = injected_tts {
                    tts.prerender(PRERENDER_PHRASES);
                    return (tts, None);
                }
                if !enable_hardware {
                    return (Arc::new(SilentTtsBackend), None);
                }
                let sapi_cfg = SapiTtsConfig {
                    voice_id: if tts_voice_pref.is_empty() {
                        None
                    } else {
                        Some(tts_voice_pref)
                    },
                    ..SapiTtsConfig::default()
                };
                match SapiTtsBackend::new(sapi_cfg) {
                    Ok(sapi) => {
                        let _ = sapi.warmup();
                        sapi.prerender(PRERENDER_PHRASES);
                        let arc = Arc::new(sapi);
                        (arc.clone(), Some(arc))
                    }
                    Err(_) => (Arc::new(SilentTtsBackend), None),
                }
            },
        );

        let cfg_ref = &config;
        let t_asr = s.spawn(move || -> LoadedAsr {
            if let Some(asr) = injected_asr {
                return LoadedAsr {
                    backend: asr,
                    streaming: injected_streaming,
                    init_error: None,
                };
            }
            load_asr_bundle(cfg_ref)
        });

        (
            t_cache.join().expect("cache init thread panicked"),
            t_plugins.join().expect("plugin init thread panicked"),
            t_tts.join().expect("tts init thread panicked"),
            t_asr.join().expect("asr init thread panicked"),
        )
    });

    // Apply initial hotwords immediately from cached snapshot.
    if let Some(ref streaming) = loaded_asr.streaming
        && !base_snapshot.apps.is_empty()
    {
        let words = collect_hotwords(&base_snapshot, &[]);
        let _ = streaming.set_hotwords(&words);
    }

    let cold_start_ms = boot_start.elapsed().as_secs_f64() * 1000.0;
    let shared_snapshot = Arc::new(RwLock::new(base_snapshot.clone()));
    let snapshot_reader = Arc::clone(&shared_snapshot);

    let system: Arc<dyn SystemController> =
        injected_system.unwrap_or_else(|| Arc::new(WindowsSystemController::new()));

    let tts_enabled_flag = Arc::new(AtomicBool::new(config.preferences.tts_enabled));
    let last_tts_ms_bits = Arc::new(AtomicU64::new(0.0f64.to_bits()));
    let gated_tts: Arc<dyn TtsBackend> = Arc::new(GatedTtsBackend::new(
        tts_backend,
        Arc::clone(&tts_enabled_flag),
        Arc::clone(&last_tts_ms_bits),
    ));

    let trace = Arc::new(TraceRecorder::new(&config.trace_path));
    let mut env_map = BTreeMap::new();
    env_map.insert("mode".into(), Value::String(config.mode.clone()));
    env_map.insert(
        "asr_backend".into(),
        Value::String(config.asr_backend.clone()),
    );
    let audit = Arc::new(AuditLog::new(&config.audit_path, env_map));

    let mut pipeline = TurnPipeline::new(
        Arc::clone(&loaded_asr.backend),
        gated_tts,
        system,
        move || {
            snapshot_reader
                .read()
                .map(|s| s.clone())
                .unwrap_or_else(|_| IndexSnapshot::new(Vec::new()))
        },
        plugin_router,
        Some(profile.clone()),
        now_unix_secs_f64,
    );
    pipeline.trace = Some(trace);
    pipeline.audit = Some(Arc::clone(&audit));
    pipeline.adaptive_names = config.adaptive_names;
    pipeline.execution_timeout_secs = config.execution_timeout_secs;

    let (bt_mic_tx, bt_mic_rx) = bounded::<Vec<i16>>(128);
    let (audio_chunk_tx, audio_chunk_rx) = bounded::<Vec<f32>>(128);
    let (internal_tx, internal_rx) = bounded::<InternalEvent>(32);

    let audio_capture = if enable_hardware {
        let cap = AudioCapture::new();
        let mode = if config.preferences.input_mode == SYSTEM_DEFAULT_INPUT {
            InputRouteMode::SystemDefault
        } else {
            InputRouteMode::Specific(config.preferences.input_mode.clone())
        };
        cap.set_route_mode(mode);
        Some(cap)
    } else {
        None
    };

    let gp_cfg = config.effective_gamepad_config();
    let untethered = enable_hardware && is_ds5_untethered_running();
    let active_binding_spec = resolve_effective_binding(
        Some(gp_cfg.binding.as_str()),
        untethered,
        Some(gp_cfg.untethered_fallback_binding.as_str()),
    )
    .map(|(b, _)| b.join("+"))
    .unwrap_or_else(|_| gp_cfg.binding.clone());
    let gamepad_active_binding =
        format_binding_spec(Some(&active_binding_spec)).unwrap_or(active_binding_spec);

    let gamepad_service = if enable_hardware {
        let mut svc = GamepadService::new(gp_cfg, gamepad_tx.clone(), Some(bt_mic_tx));
        let _ = svc.start();
        Some(svc)
    } else {
        None
    };

    let hotkey_service = if enable_hardware {
        let hk_tx = gamepad_tx.clone();
        PttHotkeyWatcher::start_win32(
            &config.hotkey_ptt,
            Arc::new(move |ev| {
                let gamepad_ev = match ev {
                    HotkeyPttEvent::Start => GamepadEvent::PttStart,
                    HotkeyPttEvent::Commit => GamepadEvent::PttCommit,
                    HotkeyPttEvent::Cancel => GamepadEvent::PttCancel,
                };
                let _ = hk_tx.try_send(gamepad_ev);
            }),
        )
        .ok()
    } else {
        None
    };

    let wake_available = config.wake_available();
    let wake_enabled = config.preferences.wake_enabled && wake_available;
    let settings = RuntimeSettingsSnapshot {
        input_mode: config.preferences.input_mode.clone(),
        available_inputs,
        tts_enabled: config.preferences.tts_enabled,
        tts_voice: config.preferences.tts_voice.clone(),
        available_voices,
        wake_available,
        wake_enabled,
        island_enabled: config.preferences.island_enabled,
        island_position: config.preferences.island_position,
        gamepad_enabled: config.preferences.gamepad_enabled,
        gamepad_mode: config.preferences.gamepad_mode.clone(),
        gamepad_binding: config.preferences.gamepad_binding.clone(),
        gamepad_active_binding,
        gamepad_connected: false,
        gamepad_product: String::new(),
        untethered_detected: untethered,
        diagnostics_save_wav: config.preferences.diagnostics_save_wav,
        last_diagnostic_wav: String::new(),
    };

    let app_count = base_snapshot.apps.len();
    let (initial_mode, initial_status) = if let Some(err_msg) = loaded_asr.init_error {
        (AssistantMode::Error, err_msg)
    } else if enable_hardware && va_os_win::current_process_is_low_integrity() {
        (
            AssistantMode::Idle,
            format!(
                "警告：低完整性模式运行（已索引 {app_count} 个应用）— 启动 Steam 将因权限受限提示注册表不可写，请将程序移出受限目录或恢复中等完整性"
            ),
        )
    } else {
        (
            AssistantMode::Idle,
            format!("就绪；已索引 {app_count} 个应用"),
        )
    };

    let mut ctrl = RuntimeController {
        config,
        profile,
        audit,
        ui_tx,
        wake_ui,
        enable_hardware,
        on_barge_in: deps.on_barge_in,
        asr: loaded_asr.backend,
        streaming_asr: loaded_asr.streaming,
        sapi_tts,
        tts_enabled_flag,
        last_tts_ms_bits,
        pipeline,
        shared_snapshot,
        base_snapshot,
        discovery_port: deps.discovery_port,
        internal_tx,
        audio_chunk_tx,
        audio_capture,
        player: BargeInPlayer::new(),
        gamepad_service,
        hotkey_service,
        wake_engine: None,
        mode: initial_mode,
        window_visible: false,
        status_line: initial_status,
        partial_text: String::new(),
        final_text: String::new(),
        last_result_status: String::new(),
        last_result_message: String::new(),
        audio_level: 0.0,
        island_visible: false,
        island_primary: String::new(),
        island_secondary: String::new(),
        island_hide_at: None,
        interruptible: false,
        choice_token: None,
        choices: Vec::new(),
        selected_choice: 0,
        confirm_token: None,
        confirm_prompt: String::new(),
        prompt_deadline: None,
        latency: LatencyBreakdown {
            cold_start_ms,
            memory_mb: current_process_working_set_mb(),
            ..LatencyBreakdown::default()
        },
        history: initial_history,
        settings,
        active_cancel: CancelToken::new(),
        active_stream: None,
        recorded_pcm: Vec::new(),
        using_bt_mic: false,
        playing_tts: false,
        last_partial_push: Instant::now(),
        wake_capturing: false,
        wake_started_at: None,
        wake_heard_speech: false,
        wake_silence_since: None,
        discovery_in_flight: false,
        discovery_threads: Vec::new(),
        steam_hotwords: Vec::new(),
        quit_requested: false,
    };

    if ctrl.settings.wake_enabled && ctrl.mode == AssistantMode::Idle {
        ctrl.ensure_wake_listening();
    }

    // 3) Emit Ready state immediately!
    ctrl.emit_all();

    // 4) Trigger background discovery refresh (cache-first readiness).
    if ctrl.config.discovery && (ctrl.enable_hardware || ctrl.discovery_port.is_some()) {
        ctrl.spawn_background_discovery();
    }

    // 5) Main multi-channel event loop.
    while !ctrl.quit_requested {
        let timeout = ctrl.next_select_timeout();
        let mut sel = Select::new();
        let idx_cmd = sel.recv(&cmd_rx);
        let idx_gp = sel.recv(&gamepad_rx);
        let idx_audio = sel.recv(&audio_chunk_rx);
        let idx_bt = sel.recv(&bt_mic_rx);
        let idx_int = sel.recv(&internal_rx);

        match sel.select_timeout(timeout) {
            Ok(oper) => match oper.index() {
                i if i == idx_cmd => match oper.recv(&cmd_rx) {
                    Ok(cmd) => ctrl.handle_command(cmd),
                    Err(_) => break,
                },
                i if i == idx_gp => {
                    if let Ok(ev) = oper.recv(&gamepad_rx) {
                        ctrl.handle_gamepad_event(ev);
                    }
                }
                i if i == idx_audio => {
                    if let Ok(chunk) = oper.recv(&audio_chunk_rx) {
                        ctrl.handle_audio_chunk_f32(chunk);
                    }
                }
                i if i == idx_bt => {
                    if let Ok(samples) = oper.recv(&bt_mic_rx) {
                        ctrl.handle_bt_mic_chunk_i16(samples);
                    }
                }
                i if i == idx_int => {
                    if let Ok(InternalEvent::DiscoveryCompleted {
                        result,
                        steam_hotwords,
                    }) = oper.recv(&internal_rx)
                    {
                        ctrl.handle_discovery_completed(result, steam_hotwords);
                    }
                }
                _ => {}
            },
            Err(_) => {
                ctrl.handle_tick();
            }
        }
    }

    ctrl.join_background_threads();
    let _ = DashboardPage::Console;
    let _ = IslandPosition::Center;
}
