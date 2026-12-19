//! Shared runtime environment, dry-run controller, discovery helpers, and CLI command runners
//! (`text`, `repl`, `voice`, `wav`, `scan`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::bounded;
use serde::Serialize;
use serde_json::Value;
use va_audio_asr::{
    AsrConfig, AudioCapture, BargeInPlayer, InputRouteMode, KeywordSpotter, KeywordSpotterConfig,
    SileroVad, SileroVadConfig, StreamingZipformerBackend, build_asr_backend_with_base_dir,
    filter_hotwords_with_bpe_vocab, i16_slice_to_pcm_bytes, resample_to_16k_mono, wav_to_pcm16,
};
use va_core::audit::{AuditLog, TraceRecorder};
use va_core::contracts::{
    AppEntry, AsrBackend, AsrResult, CoreError, IndexSnapshot, SystemController, TtsBackend,
    VerifyState, WindowInfo, app_identity,
};
use va_core::plugins::PluginRouter;
use va_core::profile::{LocalProfile, resolve_runtime_config};
use va_core::session::{TurnOutcome, TurnPipeline};
use va_os_win::{
    CachedDiscovery, SapiTtsBackend, WindowsDiscoveryPort, WindowsSystemController,
    default_browser_entry,
};
use va_plugin_steam::{
    SteamPluginAdapter, WindowsSteamLocator, enumerate_steam_app_entries,
    load_plugin_router_with_builtin_adapters,
};
use windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::GetCurrentProcess;

use crate::plugins_cmd::resolve_plugins_dir;

/// Current process memory metrics reported by Windows `K32GetProcessMemoryInfo`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ProcessMemoryInfo {
    pub working_set_mb: f64,
    pub private_mb: f64,
}

/// Query the current process's Working Set and Private Usage in megabytes.
pub fn process_memory_mb() -> Option<ProcessMemoryInfo> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(
            GetCurrentProcess(),
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )
    };
    if ok.as_bool() {
        const MB: f64 = 1024.0 * 1024.0;
        Some(ProcessMemoryInfo {
            working_set_mb: counters.WorkingSetSize as f64 / MB,
            private_mb: counters.PrivateUsage as f64 / MB,
        })
    } else {
        None
    }
}

/// Resolved runtime configuration and resource roots for a CLI invocation.
#[derive(Debug, Clone)]
pub struct RuntimeEnv {
    pub config_path: Option<PathBuf>,
    pub resource_root: PathBuf,
    pub profile_dir: PathBuf,
    pub plugins_dir: PathBuf,
    pub config: Value,
}

/// Locate a configuration file when `--config` is not explicitly supplied.
pub fn locate_default_config() -> Option<PathBuf> {
    let cwd_candidates = [
        PathBuf::from("configs/execute.json"),
        PathBuf::from("../configs/execute.json"),
    ];
    for cand in &cwd_candidates {
        if cand.is_file() {
            return Some(cand.clone());
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        for rel in [
            "configs/execute.json",
            "../configs/execute.json",
            "../../configs/execute.json",
            "../../../configs/execute.json",
            "../../../../configs/execute.json",
        ] {
            let cand = parent.join(rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

fn infer_resource_root(config_path: Option<&Path>) -> PathBuf {
    if let Some(cfg) = config_path {
        let abs = fs::canonicalize(cfg).unwrap_or_else(|_| cfg.to_path_buf());
        if let Some(parent) = abs.parent() {
            if parent
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case("configs"))
                && let Some(grandparent) = parent.parent()
            {
                return grandparent.to_path_buf();
            }
            return parent.to_path_buf();
        }
    }
    for cand in [PathBuf::from("."), PathBuf::from("..")] {
        if cand.join("plugins").is_dir() || cand.join("model").is_dir() {
            return fs::canonicalize(&cand).unwrap_or(cand);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn local_app_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("va-cli-localappdata"))
}

/// Load and resolve runtime configuration paths via `va_core::profile::resolve_runtime_config`.
pub fn load_runtime_env(explicit_config: Option<&Path>) -> Result<RuntimeEnv, String> {
    let config_path = match explicit_config {
        Some(p) => {
            if !p.is_file() {
                return Err(format!("config file not found: {}", p.display()));
            }
            Some(p.to_path_buf())
        }
        None => locate_default_config(),
    };

    let raw_config: Value = if let Some(ref path) = config_path {
        let text = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
        serde_json::from_str(&text)
            .map_err(|e| format!("invalid JSON in {}: {e}", path.display()))?
    } else {
        serde_json::json!({
            "mode": "execute",
            "local_profile": true,
            "adaptive_names": true,
            "default_browser": true,
            "execution_timeout": 2.0,
            "plugins_dir": "plugins",
        })
    };

    let resource_root = infer_resource_root(config_path.as_deref());
    let local_app_data = local_app_data_dir();
    let resolved = resolve_runtime_config(&raw_config, &resource_root, &local_app_data)
        .map_err(|e| format!("failed to resolve runtime config: {e}"))?;

    let profile_dir = resolved
        .get("profile_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| local_app_data.join("VoiceAssistant"));

    let plugins_dir = resolved
        .get("plugins_dir")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| resolve_plugins_dir(None));

    Ok(RuntimeEnv {
        config_path,
        resource_root,
        profile_dir,
        plugins_dir,
        config: resolved,
    })
}

/// Result of cache-first discovery + default browser + Steam games merge.
pub struct DiscoveryOutput {
    pub snapshot: IndexSnapshot,
    pub hotwords: Vec<String>,
    pub from_cache: bool,
    pub steam_count: usize,
    pub elapsed_ms: f64,
}

/// Merge discovered Windows apps, default browser entry, and installed Steam games cleanly.
pub fn discover_snapshot_and_hotwords(
    env: &RuntimeEnv,
    force_refresh: bool,
) -> Result<DiscoveryOutput, String> {
    let start = Instant::now();
    let profile = LocalProfile::new(&env.profile_dir);
    let cached_discovery = CachedDiscovery::new(profile.clone());
    let port = WindowsDiscoveryPort::new();

    let (mut snapshot, from_cache) = if force_refresh {
        let fresh = cached_discovery
            .refresh_sync(&port)
            .map_err(|e| format!("discovery refresh failed: {e}"))?;
        (fresh, false)
    } else {
        cached_discovery
            .load_or_refresh(&port)
            .map_err(|e| format!("discovery load failed: {e}"))?
    };

    let mut seen_ids: BTreeSet<String> = snapshot.apps.iter().map(app_identity).collect();
    let mut seen_keys: BTreeSet<String> =
        snapshot.apps.iter().map(|a| a.key.to_lowercase()).collect();

    let include_browser = env
        .config
        .get("default_browser")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if include_browser
        && !snapshot.apps.iter().any(|a| a.source == "default_browser")
        && let Some(browser) = default_browser_entry()
    {
        let ident = app_identity(&browser);
        if seen_ids.insert(ident) {
            seen_keys.insert(browser.key.to_lowercase());
            snapshot.apps.push(browser);
        }
    }

    let locator = WindowsSteamLocator::new();
    let steam_entries = enumerate_steam_app_entries(&locator);
    for entry in steam_entries {
        let ident = app_identity(&entry);
        let key_lower = entry.key.to_lowercase();
        if seen_ids.insert(ident) && seen_keys.insert(key_lower) {
            snapshot.apps.push(entry);
        }
    }
    let steam_count = snapshot.apps.iter().filter(|a| a.source == "steam").count();

    // Re-apply personal aliases over merged apps (including newly merged Steam games).
    if let Ok(applied) = profile.apply(&snapshot) {
        snapshot = applied;
    }

    let mut hotwords = Vec::new();
    let mut seen_hw = BTreeSet::new();
    let mut push_hw = |word: &str| {
        let trimmed = word.trim();
        if !trimmed.is_empty() && seen_hw.insert(trimmed.to_lowercase()) {
            hotwords.push(trimmed.to_string());
        }
    };
    for app in &snapshot.apps {
        push_hw(&app.name);
        for alias in &app.aliases {
            push_hw(alias);
        }
        for alias in &app.personal_aliases {
            push_hw(alias);
        }
    }
    let steam_adapter = SteamPluginAdapter::new_windows();
    for hw in steam_adapter.steam_hotwords() {
        push_hw(&hw);
    }

    Ok(DiscoveryOutput {
        snapshot,
        hotwords,
        from_cache,
        steam_count,
        elapsed_ms: start.elapsed().as_secs_f64() * 1000.0,
    })
}

/// Recorded OS action produced during `--dry-run`.
#[derive(Debug, Clone, Serialize)]
pub struct RecordedAction {
    pub kind: String,
    pub detail: Value,
}

/// Safe in-memory `SystemController` that records planned actions without mutating Windows.
#[derive(Default)]
pub struct DryRunSystemController {
    actions: Mutex<Vec<RecordedAction>>,
    foreground: Mutex<WindowInfo>,
}

impl DryRunSystemController {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn take_actions(&self) -> Vec<RecordedAction> {
        let mut guard = self.actions.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *guard)
    }

    fn push(&self, kind: &str, detail: Value) {
        self.actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(RecordedAction {
                kind: kind.to_string(),
                detail,
            });
    }
}

impl SystemController for DryRunSystemController {
    fn launch(&self, argv: &[String]) -> bool {
        self.push("launch", serde_json::json!({ "argv": argv }));
        true
    }

    fn activate(&self, target: &AppEntry) -> bool {
        self.push(
            "activate",
            serde_json::json!({ "key": target.key, "name": target.name }),
        );
        true
    }

    fn volume(&self, delta: i32) -> bool {
        self.push("volume", serde_json::json!({ "delta": delta }));
        true
    }

    fn media(&self, action: &str) -> bool {
        self.push("media", serde_json::json!({ "action": action }));
        true
    }

    fn app_volume(&self, target: &str, delta: i32) -> bool {
        self.push(
            "app_volume",
            serde_json::json!({ "target": target, "delta": delta }),
        );
        true
    }

    fn switch_to(&self, target: &str) -> bool {
        self.push("switch_out", serde_json::json!({ "target": target }));
        true
    }

    fn schedule_reminder(&self, delay_secs: u64, message: &str) -> bool {
        self.push(
            "reminder",
            serde_json::json!({ "delay_secs": delay_secs, "message": message }),
        );
        true
    }

    fn cancel_reminders(&self) -> bool {
        self.push("cancel_reminder", serde_json::json!({}));
        true
    }

    fn schedule_shutdown(&self, delay_secs: u64) -> bool {
        self.push(
            "schedule_shutdown",
            serde_json::json!({ "delay_secs": delay_secs }),
        );
        true
    }

    fn cancel_shutdown(&self) -> bool {
        self.push("cancel_shutdown", serde_json::json!({}));
        true
    }

    fn foreground_window(&self) -> WindowInfo {
        self.foreground
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn focus_window(&self, hwnd: u64) -> bool {
        self.push("focus_window", serde_json::json!({ "hwnd": hwnd }));
        true
    }

    fn send_keys(&self, keys: &[String], scancode: bool) -> bool {
        self.push(
            "send_keys",
            serde_json::json!({ "keys": keys, "scancode": scancode }),
        );
        true
    }

    fn close_window(&self, hwnd: u64) -> bool {
        self.push("close_window", serde_json::json!({ "hwnd": hwnd }));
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

/// Zero-overhead no-op ASR backend used for text/REPL modes where text is injected directly.
pub struct NoopAsrBackend;

impl AsrBackend for NoopAsrBackend {
    fn model_name(&self) -> &str {
        "text-cli"
    }

    fn finalize(&self, _pcm: &[u8]) -> Result<AsrResult, CoreError> {
        Ok(AsrResult::new("", "text-cli", "text", 0.0))
    }
}

/// Zero-overhead no-op TTS backend used when `--no-tts` or `--dry-run` is active.
pub struct NoopTtsBackend;

impl TtsBackend for NoopTtsBackend {
    fn synth(&self, _text: &str) -> Result<Vec<u8>, CoreError> {
        Ok(Vec::new())
    }
}

fn load_router_if_present(env: &RuntimeEnv) -> Result<Option<Arc<PluginRouter>>, String> {
    if !env.plugins_dir.is_dir() {
        return Ok(None);
    }
    let router = load_plugin_router_with_builtin_adapters(&env.plugins_dir)
        .map_err(|e| format!("failed to load plugins: {e}"))?;
    Ok(Some(Arc::new(router)))
}

fn build_tts(use_tts: bool) -> Arc<dyn TtsBackend> {
    if use_tts {
        Arc::new(SapiTtsBackend::default())
    } else {
        Arc::new(NoopTtsBackend)
    }
}

fn build_pipeline(
    env: &RuntimeEnv,
    asr: Arc<dyn AsrBackend>,
    tts: Arc<dyn TtsBackend>,
    system: Arc<dyn SystemController>,
    snapshot: IndexSnapshot,
    plugin_router: Option<Arc<PluginRouter>>,
    dry_run: bool,
) -> TurnPipeline {
    let origin = Instant::now();
    let shared_snapshot = Arc::new(snapshot);
    let snap_clone = Arc::clone(&shared_snapshot);
    let profile = Some(LocalProfile::new(&env.profile_dir));

    let mut pipeline = TurnPipeline::new(
        asr,
        tts,
        system,
        move || (*snap_clone).clone(),
        plugin_router,
        profile,
        move || origin.elapsed().as_secs_f64(),
    );
    pipeline.adaptive_names = env
        .config
        .get("adaptive_names")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    pipeline.execution_timeout_secs = env
        .config
        .get("execution_timeout")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && *v > 0.0 && *v <= 30.0)
        .unwrap_or(2.0);

    if !dry_run {
        if let Some(trace_path) = env
            .config
            .get("trace_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            pipeline.trace = Some(Arc::new(TraceRecorder::new(trace_path)));
        }
        if let Some(audit_path) = env
            .config
            .get("audit_path")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            pipeline.audit = Some(Arc::new(AuditLog::new(audit_path, BTreeMap::new())));
        }
    }

    pipeline
}

fn play_outcome_sync(player: &BargeInPlayer, wav: Vec<u8>) {
    if wav.is_empty() {
        return;
    }
    player.play_wav(wav);
    let deadline = Instant::now() + Duration::from_secs(15);
    while player.is_playing() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(15));
    }
}

fn print_outcome_human(
    outcome: &TurnOutcome,
    latency_ms: f64,
    dry_run: bool,
    planned: &[RecordedAction],
) {
    println!(
        "[{}] {} ({:.1} ms)",
        outcome.status, outcome.message, latency_ms
    );
    if !outcome.text.is_empty() {
        println!("  text: {}", outcome.text);
    }
    if !outcome.choices.is_empty() {
        println!("  choices:");
        for (idx, c) in outcome.choices.iter().enumerate() {
            println!("    {}. {} ({}, {:.1})", idx + 1, c.name, c.source, c.score);
        }
    }
    if !outcome.confirm_prompt.is_empty() {
        println!(
            "  confirm: {} [action={}]",
            outcome.confirm_prompt, outcome.confirm_action
        );
    }
    if dry_run && !planned.is_empty() {
        println!("  dry-run planned actions:");
        for act in planned {
            println!("    - {}: {}", act.kind, act.detail);
        }
    }
}

fn print_outcome_json(
    outcome: &TurnOutcome,
    latency_ms: f64,
    dry_run: bool,
    planned: &[RecordedAction],
    extra: Option<Value>,
) {
    let mut obj = serde_json::json!({
        "status": outcome.status,
        "message": outcome.message,
        "spoken_message": outcome.spoken_message,
        "text": outcome.text,
        "raw_text": outcome.raw_text,
        "choices": outcome.choices,
        "confirm_prompt": outcome.confirm_prompt,
        "confirm_action": outcome.confirm_action,
        "latency_ms": (latency_ms * 100.0).round() / 100.0,
        "dry_run": dry_run,
    });
    if dry_run && let Some(map) = obj.as_object_mut() {
        map.insert(
            "planned_actions".into(),
            serde_json::to_value(planned).unwrap_or(Value::Array(Vec::new())),
        );
    }
    if let (Some(map), Some(Value::Object(ex))) = (obj.as_object_mut(), extra) {
        for (k, v) in ex {
            map.insert(k, v);
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&obj).unwrap_or_else(|_| "{}".into())
    );
}

/// Options for `va-cli text`.
pub struct TextOptions {
    pub utterance: String,
    pub config: Option<PathBuf>,
    pub dry_run: bool,
    pub no_tts: bool,
    pub json: bool,
}

/// Run `va-cli text "<utterance>" [--config <path>] [--dry-run] [--no-tts] [--json]`.
pub fn cmd_text(opts: TextOptions) -> i32 {
    let start = Instant::now();
    let env = match load_runtime_env(opts.config.as_deref()) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let discovery = match discover_snapshot_and_hotwords(&env, false) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let router = match load_router_if_present(&env) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };

    let dry_controller = Arc::new(DryRunSystemController::new());
    let system: Arc<dyn SystemController> = if opts.dry_run {
        dry_controller.clone()
    } else {
        Arc::new(WindowsSystemController::new())
    };
    let use_tts = !opts.no_tts && !opts.dry_run;
    let tts = build_tts(use_tts);
    let mut pipeline = build_pipeline(
        &env,
        Arc::new(NoopAsrBackend),
        tts,
        system,
        discovery.snapshot,
        router,
        opts.dry_run,
    );

    let turn_start = Instant::now();
    let injected = AsrResult::new(opts.utterance, "text-cli", "text", 0.0);
    let Some(outcome) = pipeline.process_pcm(&[], None, Some(injected)) else {
        eprintln!("error: turn cancelled");
        return 1;
    };
    let turn_ms = turn_start.elapsed().as_secs_f64() * 1000.0;
    let total_ms = start.elapsed().as_secs_f64() * 1000.0;
    let planned = dry_controller.take_actions();

    if opts.json {
        print_outcome_json(
            &outcome,
            turn_ms,
            opts.dry_run,
            &planned,
            Some(serde_json::json!({
                "total_ms": (total_ms * 100.0).round() / 100.0,
            })),
        );
    } else {
        print_outcome_human(&outcome, turn_ms, opts.dry_run, &planned);
    }

    if use_tts && !outcome.wav.is_empty() {
        let player = BargeInPlayer::new();
        play_outcome_sync(&player, outcome.wav);
    }
    0
}

/// Options for `va-cli repl`.
pub struct ReplOptions {
    pub config: Option<PathBuf>,
    pub dry_run: bool,
    pub no_tts: bool,
}

/// Run `va-cli repl [--config <path>] [--dry-run] [--no-tts]`.
pub fn cmd_repl(opts: ReplOptions) -> i32 {
    let start = Instant::now();
    let env = match load_runtime_env(opts.config.as_deref()) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let discovery = match discover_snapshot_and_hotwords(&env, false) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let router = match load_router_if_present(&env) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };

    let dry_controller = Arc::new(DryRunSystemController::new());
    let system: Arc<dyn SystemController> = if opts.dry_run {
        dry_controller.clone()
    } else {
        Arc::new(WindowsSystemController::new())
    };
    let use_tts = !opts.no_tts && !opts.dry_run;
    let tts = build_tts(use_tts);
    if use_tts {
        let _ = tts.warmup();
    }
    let player = BargeInPlayer::new();

    let mut pipeline = build_pipeline(
        &env,
        Arc::new(NoopAsrBackend),
        tts,
        system,
        discovery.snapshot,
        router,
        opts.dry_run,
    );

    println!(
        "va-cli REPL ready ({:.1} ms, dry_run={}, tts={}). Type :quit to exit.",
        start.elapsed().as_secs_f64() * 1000.0,
        opts.dry_run,
        use_tts
    );

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut line = String::new();
    let mut reader = stdin.lock();

    loop {
        print!("> ");
        let _ = stdout.flush();
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                eprintln!("stdin error: {err}");
                return 1;
            }
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, ":quit" | ":exit" | "quit" | "exit") {
            break;
        }
        if trimmed == ":status" {
            println!(
                "  pending_choice={}, pending_confirm={}",
                pipeline.pending_choice.is_some(),
                pipeline.pending_confirm.is_some()
            );
            continue;
        }

        // Barge-in: immediately abort any ongoing TTS on every new turn.
        player.stop();

        let turn_start = Instant::now();
        let injected = AsrResult::new(trimmed, "text-cli", "text", 0.0);
        if let Some(outcome) = pipeline.process_pcm(&[], None, Some(injected)) {
            let turn_ms = turn_start.elapsed().as_secs_f64() * 1000.0;
            let planned = dry_controller.take_actions();
            print_outcome_human(&outcome, turn_ms, opts.dry_run, &planned);
            if use_tts && !outcome.wav.is_empty() {
                player.play_wav(outcome.wav);
            }
        }
    }

    player.stop();
    0
}

/// Options for `va-cli wav`.
pub struct WavOptions {
    pub wav_path: PathBuf,
    pub config: Option<PathBuf>,
    pub dry_run: bool,
    pub no_tts: bool,
    pub json: bool,
}

/// Run `va-cli wav <path.wav> [--config <path>] [--dry-run] [--no-tts] [--json]`.
pub fn cmd_wav(opts: WavOptions) -> i32 {
    let total_start = Instant::now();
    let env = match load_runtime_env(opts.config.as_deref()) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };

    let wav_bytes = match fs::read(&opts.wav_path) {
        Ok(b) => b,
        Err(err) => {
            eprintln!(
                "error: failed to read WAV {}: {err}",
                opts.wav_path.display()
            );
            return 1;
        }
    };
    let (raw_samples, sample_rate, channels) = match wav_to_pcm16(&wav_bytes) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("error: invalid WAV file {}: {err}", opts.wav_path.display());
            return 1;
        }
    };
    let samples_16k = if sample_rate == 16_000 && channels == 1 {
        raw_samples
    } else {
        let f32_input: Vec<f32> = raw_samples
            .iter()
            .map(|&s| f32::from(s) / 32_768.0)
            .collect();
        let mut resampled = Vec::new();
        resample_to_16k_mono(&f32_input, sample_rate, channels as usize, &mut resampled);
        resampled
    };
    let pcm = i16_slice_to_pcm_bytes(&samples_16k);

    let discovery = match discover_snapshot_and_hotwords(&env, false) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let router = match load_router_if_present(&env) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };

    let asr_load_start = Instant::now();
    let asr = match build_asr_backend_with_base_dir(&env.config, Some(&env.resource_root)) {
        Ok(backend) => backend,
        Err(err) => {
            eprintln!("error: failed to initialize ASR backend: {err}");
            return 1;
        }
    };
    let asr_load_ms = asr_load_start.elapsed().as_secs_f64() * 1000.0;

    let asr_start = Instant::now();
    let asr_result = match asr.finalize(&pcm) {
        Ok(res) => res,
        Err(err) => {
            eprintln!("error: ASR recognition failed: {err}");
            return 1;
        }
    };
    let asr_ms = asr_start.elapsed().as_secs_f64() * 1000.0;

    let dry_controller = Arc::new(DryRunSystemController::new());
    let system: Arc<dyn SystemController> = if opts.dry_run {
        dry_controller.clone()
    } else {
        Arc::new(WindowsSystemController::new())
    };
    let use_tts = !opts.no_tts && !opts.dry_run;
    let tts = build_tts(use_tts);

    let mut pipeline = build_pipeline(
        &env,
        asr,
        tts,
        system,
        discovery.snapshot,
        router,
        opts.dry_run,
    );

    let pipe_start = Instant::now();
    let Some(outcome) = pipeline.process_pcm(&pcm, None, Some(asr_result)) else {
        eprintln!("error: turn cancelled");
        return 1;
    };
    let pipeline_ms = pipe_start.elapsed().as_secs_f64() * 1000.0;
    let total_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    let planned = dry_controller.take_actions();

    if opts.json {
        print_outcome_json(
            &outcome,
            pipeline_ms,
            opts.dry_run,
            &planned,
            Some(serde_json::json!({
                "wav_path": opts.wav_path.to_string_lossy(),
                "input_sample_rate": sample_rate,
                "input_channels": channels,
                "timings_ms": {
                    "discovery_ms": (discovery.elapsed_ms * 100.0).round() / 100.0,
                    "asr_load_ms": (asr_load_ms * 100.0).round() / 100.0,
                    "asr_ms": (asr_ms * 100.0).round() / 100.0,
                    "pipeline_ms": (pipeline_ms * 100.0).round() / 100.0,
                    "total_ms": (total_ms * 100.0).round() / 100.0,
                }
            })),
        );
    } else {
        print_outcome_human(&outcome, pipeline_ms, opts.dry_run, &planned);
        println!(
            "  timings: discovery={:.1}ms, asr_load={:.1}ms, asr={:.1}ms, pipeline={:.1}ms, total={:.1}ms",
            discovery.elapsed_ms, asr_load_ms, asr_ms, pipeline_ms, total_ms
        );
    }

    if use_tts && !outcome.wav.is_empty() {
        let player = BargeInPlayer::new();
        play_outcome_sync(&player, outcome.wav);
    }
    0
}

/// Optional wake-word + Silero VAD components loaded from `config["wake_word"]`.
struct OptionalWakeComponents {
    _kws: Option<KeywordSpotter>,
    vad: Option<SileroVad>,
}

fn try_load_wake_components(env: &RuntimeEnv) -> OptionalWakeComponents {
    let Some(wake) = env.config.get("wake_word").and_then(Value::as_object) else {
        return OptionalWakeComponents {
            _kws: None,
            vad: None,
        };
    };

    let resolve_field = |key: &str| -> Option<PathBuf> {
        let raw = wake.get(key)?.as_str()?.trim();
        if raw.is_empty() {
            return None;
        }
        let p = PathBuf::from(raw);
        let full = if p.is_absolute() {
            p
        } else {
            env.resource_root.join(p)
        };
        full.is_file().then_some(full)
    };

    let kws = (|| -> Option<KeywordSpotter> {
        let encoder = resolve_field("encoder")?;
        let decoder = resolve_field("decoder")?;
        let joiner = resolve_field("joiner")?;
        let tokens = resolve_field("tokens")?;
        let keywords: Vec<String> = wake
            .get("keywords")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let cfg = KeywordSpotterConfig {
            encoder,
            decoder,
            joiner,
            tokens,
            keywords,
            keywords_file: None,
            num_threads: 1,
            max_active_paths: 4,
            num_trailing_blanks: 1,
            keywords_score: wake
                .get("keywords_score")
                .and_then(Value::as_f64)
                .unwrap_or(1.5) as f32,
            keywords_threshold: wake
                .get("threshold")
                .and_then(Value::as_f64)
                .unwrap_or(0.25) as f32,
            provider: "cpu".into(),
        };
        KeywordSpotter::new(cfg).ok()
    })();

    let vad = resolve_field("vad_model").and_then(|model| {
        let mut cfg = SileroVadConfig::from_model(model);
        if let Some(min_sil) = wake.get("min_silence_s").and_then(Value::as_f64) {
            cfg.min_silence_duration = min_sil as f32;
        }
        SileroVad::new(cfg).ok()
    });

    OptionalWakeComponents { _kws: kws, vad }
}

/// Options for `va-cli voice` / `va-cli --voice`.
pub struct VoiceOptions {
    pub config: Option<PathBuf>,
    pub no_tts: bool,
}

/// Run `va-cli voice [--config <path>] [--no-tts]`.
pub fn cmd_voice(opts: VoiceOptions) -> i32 {
    let cold_start = Instant::now();
    let env = match load_runtime_env(opts.config.as_deref()) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let discovery = match discover_snapshot_and_hotwords(&env, false) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let router = match load_router_if_present(&env) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };

    // Load ASR backend via tagged serde config (never `if model ==`), keeping a typed
    // streaming handle when a streaming backend is configured and falling back to the
    // trait factory otherwise.
    let (asr, streaming_handle, accepted_hotwords): (
        Arc<dyn AsrBackend>,
        Option<Arc<StreamingZipformerBackend>>,
        usize,
    ) = match serde_json::from_value::<AsrConfig>(env.config.clone()) {
        Ok(AsrConfig::StreamingZipformer(mut zip_cfg)) => {
            if !zip_cfg.encoder.is_absolute() {
                zip_cfg.encoder = env.resource_root.join(&zip_cfg.encoder);
            }
            if !zip_cfg.decoder.is_absolute() {
                zip_cfg.decoder = env.resource_root.join(&zip_cfg.decoder);
            }
            if !zip_cfg.joiner.is_absolute() {
                zip_cfg.joiner = env.resource_root.join(&zip_cfg.joiner);
            }
            if !zip_cfg.tokens.is_absolute() {
                zip_cfg.tokens = env.resource_root.join(&zip_cfg.tokens);
            }
            if let Some(ref bpe) = zip_cfg.bpe_vocab
                && !bpe.is_absolute()
            {
                zip_cfg.bpe_vocab = Some(env.resource_root.join(bpe));
            }
            match StreamingZipformerBackend::new(zip_cfg) {
                Ok(backend) => {
                    let count = backend.set_hotwords(&discovery.hotwords);
                    let arc = Arc::new(backend);
                    let dyn_arc: Arc<dyn AsrBackend> = arc.clone();
                    (dyn_arc, Some(arc), count)
                }
                Err(err) => {
                    eprintln!("error: failed to initialize streaming ASR backend: {err}");
                    return 1;
                }
            }
        }
        _ => match build_asr_backend_with_base_dir(&env.config, Some(&env.resource_root)) {
            Ok(backend) => (backend, None, 0),
            Err(err) => {
                eprintln!("error: failed to initialize ASR backend: {err}");
                return 1;
            }
        },
    };

    let capture = AudioCapture::new();
    capture.set_route_mode(InputRouteMode::SystemDefault);

    let mut wake = try_load_wake_components(&env);
    let use_tts = !opts.no_tts;
    let tts = build_tts(use_tts);
    if use_tts {
        let _ = tts.warmup();
    }
    let player = BargeInPlayer::new();

    let mut pipeline = build_pipeline(
        &env,
        Arc::clone(&asr),
        tts,
        Arc::new(WindowsSystemController::new()),
        discovery.snapshot,
        router,
        false,
    );

    let cold_ms = cold_start.elapsed().as_secs_f64() * 1000.0;
    let mem_str = match process_memory_mb() {
        Some(m) => format!(
            "working_set={:.1} MB, private={:.1} MB",
            m.working_set_mb, m.private_mb
        ),
        None => "memory=unavailable".into(),
    };

    println!(
        "va-cli voice ready in {:.1} ms | asr={} | hotwords={} | kws={} | vad={} | {}",
        cold_ms,
        asr.model_name(),
        accepted_hotwords,
        wake._kws.is_some(),
        wake.vad.is_some(),
        mem_str
    );
    println!(
        "Press [Enter] to start recording, press [Enter] again to stop & execute (type 'q' + Enter to quit)."
    );

    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut line = String::new();

    loop {
        print!("\n[idle] Press Enter to talk (q to quit): ");
        let _ = stdout.flush();
        line.clear();
        if stdin.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let cmd = line.trim();
        if matches!(cmd, "q" | "quit" | "exit" | ":quit") {
            break;
        }

        // Barge-in: abort any playing TTS immediately (< 20 ms target).
        let was_playing = player.is_playing();
        let stop_start = Instant::now();
        player.stop();
        if was_playing {
            let abort_ms = stop_start.elapsed().as_secs_f64() * 1000.0;
            println!("  [barge-in] TTS aborted in {:.2} ms", abort_ms);
        }

        if let Some(ref mut vad) = wake.vad {
            vad.reset();
        }

        let (chunk_tx, chunk_rx) = bounded::<Vec<f32>>(64);
        let stream_worker = if let Some(ref zip) = streaming_handle {
            match zip.start_stream() {
                Ok(mut session) => {
                    let mut vad_opt = wake.vad.take();
                    thread::Builder::new()
                        .name("va-cli-stream-asr".into())
                        .spawn(move || {
                            let mut last_partial = String::new();
                            while let Ok(chunk) = chunk_rx.recv() {
                                if let Some(ref mut vad) = vad_opt {
                                    let _ = vad.accept_samples(&chunk);
                                }
                                session.accept_samples(&chunk);
                                let partial = session.partial_text();
                                if !partial.is_empty() && partial != last_partial {
                                    print!("\r[识别中] {partial}   ");
                                    let _ = io::stdout().flush();
                                    last_partial = partial;
                                }
                            }
                            let res = session.finish();
                            (res, vad_opt)
                        })
                        .ok()
                }
                Err(err) => {
                    eprintln!("warning: failed to start streaming session: {err}");
                    None
                }
            }
        } else {
            None
        };

        let start_res = if stream_worker.is_some() {
            capture.start_session_with_sender(Some(chunk_tx))
        } else {
            drop(chunk_tx);
            capture.start_session()
        };
        if let Err(err) = start_res {
            eprintln!("error: failed to open microphone: {err}");
            if let Some(handle) = stream_worker
                && let Ok((_, vad_back)) = handle.join()
            {
                wake.vad = vad_back;
            }
            continue;
        }

        println!("[recording] Speak now, then press Enter to stop...");
        line.clear();
        let _ = stdin.read_line(&mut line);

        let pcm = capture.stop_session();
        println!();

        let recognized = if let Some(handle) = stream_worker {
            match handle.join() {
                Ok((res, vad_back)) => {
                    wake.vad = vad_back;
                    Some(res)
                }
                Err(_) => None,
            }
        } else {
            asr.finalize(&pcm).ok()
        };

        let turn_start = Instant::now();
        if let Some(outcome) = pipeline.process_pcm(&pcm, None, recognized) {
            let turn_ms = turn_start.elapsed().as_secs_f64() * 1000.0;
            print_outcome_human(&outcome, turn_ms, false, &[]);
            if use_tts && !outcome.wav.is_empty() {
                player.play_wav(outcome.wav);
            }
        }
    }

    player.stop();
    0
}

/// Options for `va-cli scan`.
pub struct ScanOptions {
    pub config: Option<PathBuf>,
    pub refresh: bool,
}

/// Run `va-cli scan [--config <path>] [--refresh]`.
pub fn cmd_scan(opts: ScanOptions) -> i32 {
    let env = match load_runtime_env(opts.config.as_deref()) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };
    let discovery = match discover_snapshot_and_hotwords(&env, opts.refresh) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };

    let mut counts_by_source: BTreeMap<String, usize> = BTreeMap::new();
    for app in &discovery.snapshot.apps {
        *counts_by_source.entry(app.source.clone()).or_insert(0) += 1;
    }

    let bpe_vocab = env
        .config
        .get("bpe_vocab")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    let tokens = env
        .config
        .get("tokens")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_file());
    let filtered_hw = if bpe_vocab.is_some() || tokens.is_some() {
        Some(
            filter_hotwords_with_bpe_vocab(
                &discovery.hotwords,
                bpe_vocab.as_deref(),
                tokens.as_deref(),
            )
            .len(),
        )
    } else {
        None
    };

    println!(
        "Scan complete ({:.1} ms, from_cache={}, total_apps={})",
        discovery.elapsed_ms,
        discovery.from_cache,
        discovery.snapshot.apps.len()
    );
    if let Some(ref cfg) = env.config_path {
        println!("  config                 : {}", cfg.display());
    }
    for (src, count) in &counts_by_source {
        println!("  source {:<16} : {}", src, count);
    }
    println!(
        "  hotwords               : {} raw{}",
        discovery.hotwords.len(),
        filtered_hw
            .map(|n| format!(" ({n} accepted by ASR vocab)"))
            .unwrap_or_default()
    );
    if !discovery.snapshot.failures.is_empty() {
        println!(
            "  non-fatal item errors  : {}",
            discovery.snapshot.failures.len()
        );
    }
    0
}
