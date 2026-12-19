//! Full-pipeline state machine, Iron Rules, and in-memory Fake port tests for `va-core`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value};
use va_core::audit::{AuditLog, TraceRecorder, prune_timings, read_timings};
use va_core::contracts::{
    ActionResult, AppEntry, AsrBackend, AsrResult, ContextSnapshot, CoreError, Decision,
    DiscoveryPort, IndexSnapshot, PluginAdapter, ProbeResult, SystemController, TtsBackend,
    VerifyState, WindowInfo, build_index,
};
use va_core::executor::{CancelToken, Executor};
use va_core::plugins::{PluginRouter, load_plugin, load_plugin_with_adapter, validate_plugin_dir};
use va_core::profile::{LocalProfile, resolve_runtime_config};
use va_core::session::{Session, SessionState, TurnPipeline};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(prefix: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("va_core_{prefix}_{}_{seq}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn repo_plugins_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../plugins")
        .canonicalize()
        .unwrap()
}

// ---------------------------------------------------------------------------
// In-memory Fake ports
// ---------------------------------------------------------------------------

struct FakeSystem {
    window: Mutex<WindowInfo>,
    launched: Mutex<Vec<Vec<String>>>,
    activated: Mutex<Vec<String>>,
    volumes: Mutex<Vec<i32>>,
    medias: Mutex<Vec<String>>,
    keys_sent: Mutex<Vec<(Vec<String>, bool)>>,
    closed_hwnds: Mutex<Vec<u64>>,
    verify_state: Mutex<VerifyState>,
    unverified_receipt: Mutex<Option<String>>,
}

impl FakeSystem {
    fn new(window: WindowInfo) -> Self {
        Self {
            window: Mutex::new(window),
            launched: Mutex::new(Vec::new()),
            activated: Mutex::new(Vec::new()),
            volumes: Mutex::new(Vec::new()),
            medias: Mutex::new(Vec::new()),
            keys_sent: Mutex::new(Vec::new()),
            closed_hwnds: Mutex::new(Vec::new()),
            verify_state: Mutex::new(VerifyState::Verified),
            unverified_receipt: Mutex::new(None),
        }
    }

    fn set_window(&self, window: WindowInfo) {
        *self.window.lock().unwrap() = window;
    }

    fn set_verify(&self, state: VerifyState) {
        *self.verify_state.lock().unwrap() = state;
    }

    fn set_unverified_receipt(&self, receipt: Option<&str>) {
        *self.unverified_receipt.lock().unwrap() = receipt.map(str::to_string);
    }
}

impl SystemController for FakeSystem {
    fn launch(&self, argv: &[String]) -> bool {
        self.launched.lock().unwrap().push(argv.to_vec());
        true
    }

    fn activate(&self, target: &AppEntry) -> bool {
        self.activated.lock().unwrap().push(target.name.clone());
        true
    }

    fn volume(&self, delta: i32) -> bool {
        self.volumes.lock().unwrap().push(delta);
        true
    }

    fn media(&self, action: &str) -> bool {
        self.medias.lock().unwrap().push(action.to_string());
        true
    }

    fn foreground_window(&self) -> WindowInfo {
        self.window.lock().unwrap().clone()
    }

    fn send_keys(&self, keys: &[String], scancode: bool) -> bool {
        self.keys_sent
            .lock()
            .unwrap()
            .push((keys.to_vec(), scancode));
        true
    }

    fn close_window(&self, hwnd: u64) -> bool {
        self.closed_hwnds.lock().unwrap().push(hwnd);
        true
    }

    fn verify(
        &self,
        _tool: &str,
        _target: Option<&AppEntry>,
        _slots: &BTreeMap<String, Value>,
    ) -> VerifyState {
        *self.verify_state.lock().unwrap()
    }

    fn unverified_receipt(
        &self,
        _tool: &str,
        _target: Option<&AppEntry>,
        _slots: &BTreeMap<String, Value>,
    ) -> Option<String> {
        self.unverified_receipt.lock().unwrap().clone()
    }
}

struct FakeAsr {
    utterances: Mutex<VecDeque<String>>,
}

impl FakeAsr {
    fn new(items: &[&str]) -> Self {
        Self {
            utterances: Mutex::new(items.iter().map(|s| s.to_string()).collect()),
        }
    }
}

impl AsrBackend for FakeAsr {
    fn model_name(&self) -> &str {
        "fake-asr"
    }

    fn finalize(&self, _pcm: &[u8]) -> Result<AsrResult, CoreError> {
        let text = self
            .utterances
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_default();
        Ok(AsrResult::new(text, "fake-asr", "offline", 5.0))
    }
}

struct FakeTts {
    spoken: Mutex<Vec<String>>,
}

impl FakeTts {
    fn new() -> Self {
        Self {
            spoken: Mutex::new(Vec::new()),
        }
    }

    fn last_spoken(&self) -> String {
        self.spoken
            .lock()
            .unwrap()
            .last()
            .cloned()
            .unwrap_or_default()
    }
}

impl TtsBackend for FakeTts {
    fn synth(&self, text: &str) -> Result<Vec<u8>, CoreError> {
        self.spoken.lock().unwrap().push(text.to_string());
        Ok(b"RIFFfake".to_vec())
    }
}

struct FakeSteamAdapter {
    in_game: Mutex<bool>,
    running_game: String,
    closed_calls: Mutex<u32>,
}

impl FakeSteamAdapter {
    fn new(in_game: bool, running_game: &str) -> Self {
        Self {
            in_game: Mutex::new(in_game),
            running_game: running_game.to_string(),
            closed_calls: Mutex::new(0),
        }
    }
}

impl PluginAdapter for FakeSteamAdapter {
    fn probe_context(&self, _window: &WindowInfo) -> ProbeResult {
        let mut tags = BTreeSet::new();
        tags.insert("steam:installed".into());
        let mut facts = BTreeMap::new();
        if *self.in_game.lock().unwrap() {
            tags.insert("steam:in_game".into());
            facts.insert("steam.running_game".into(), self.running_game.clone());
        }
        ProbeResult { tags, facts }
    }

    fn execute(
        &self,
        action: &str,
        _slots: &BTreeMap<String, Value>,
        context: &ContextSnapshot,
        os_api: &dyn SystemController,
    ) -> ActionResult {
        if action == "close_game" {
            *self.closed_calls.lock().unwrap() += 1;
            os_api.close_window(context.window.hwnd);
            return ActionResult::new("ok", "已发送关闭游戏请求", Some(true));
        }
        ActionResult::new("ok", "操作已完成", Some(true))
    }
}

fn sample_app(key: &str, name: &str, path: &str) -> AppEntry {
    AppEntry {
        key: key.into(),
        name: name.into(),
        argv: vec![path.into()],
        aliases: Vec::new(),
        source: "steam".into(),
        identity_hint: format!("steam:{key}"),
        personal_aliases: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn session_numbering_and_cancel_isolation() {
    let mut s = Session::new();
    assert_eq!(s.state, SessionState::Init);
    assert!(!s.start());

    s.ready();
    assert_eq!(s.state, SessionState::Idle);
    assert!(s.start());
    let first_num = s.number;
    assert_eq!(s.state, SessionState::Recording);
    assert!(s.stop());
    assert!(s.accept(first_num));

    s.cancel();
    assert_eq!(s.state, SessionState::Cancelling);
    assert!(!s.accept(first_num));
    assert_ne!(s.number, first_num);
}

#[test]
fn high_risk_15s_confirmation_approve_expire_and_window_change() {
    let plugins_root = repo_plugins_root();
    let core_p = load_plugin(&plugins_root.join("core_system")).unwrap();
    let steam_adapter = Arc::new(FakeSteamAdapter::new(true, "ELDEN RING"));
    let steam_p = load_plugin_with_adapter(
        &plugins_root.join("steam"),
        Some(Arc::clone(&steam_adapter) as Arc<dyn PluginAdapter>),
    )
    .unwrap();
    let router = Arc::new(PluginRouter::new(vec![core_p, steam_p]));

    let clock_val = Arc::new(Mutex::new(100.0f64));
    let clock_clone = Arc::clone(&clock_val);

    let system = Arc::new(FakeSystem::new(WindowInfo {
        hwnd: 99,
        pid: 4200,
        exe_name: "eldenring.exe".into(),
        title: "ELDEN RING".into(),
        is_fullscreen: true,
        ..WindowInfo::default()
    }));
    let asr = Arc::new(FakeAsr::new(&[
        "关闭当前游戏",
        "呃确认吧",
        "关闭当前游戏",
        "确认",
        "关闭当前游戏",
        "确认",
    ]));
    let tts = Arc::new(FakeTts::new());

    let mut pipe = TurnPipeline::new(
        asr,
        tts,
        Arc::clone(&system) as Arc<dyn SystemController>,
        || IndexSnapshot::new(vec![]),
        Some(router),
        None,
        move || *clock_clone.lock().unwrap(),
    );

    // 1) Approve within 15s on same window -> executes!
    let r1 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r1.status, "needs_confirm");
    assert!(r1.confirm_prompt.contains("ELDEN RING"));
    let tok1 = r1.confirm_token.clone().unwrap();

    *clock_val.lock().unwrap() = 110.0;
    let r2 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r2.status, "ok");
    assert_eq!(*steam_adapter.closed_calls.lock().unwrap(), 1);
    assert_eq!(*system.closed_hwnds.lock().unwrap(), vec![99]);

    // Replay of already-consumed single-use token fails closed.
    let replay = pipe.confirm_action(&tok1, true, None).unwrap();
    assert_eq!(replay.status, "clarify");
    assert_eq!(*steam_adapter.closed_calls.lock().unwrap(), 1);

    // 2) Window changes before user says confirm -> context_token mismatch invalidates!
    *clock_val.lock().unwrap() = 200.0;
    let r3 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r3.status, "needs_confirm");

    system.set_window(WindowInfo {
        hwnd: 200,
        pid: 8888,
        exe_name: "explorer.exe".into(),
        title: "Desktop".into(),
        ..WindowInfo::default()
    });
    *clock_val.lock().unwrap() = 203.0;
    let r4 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r4.status, "clarify");
    assert!(r4.message.contains("当前窗口已变化"));
    assert_eq!(*steam_adapter.closed_calls.lock().unwrap(), 1);

    // 3) Expire after 15s -> fails closed!
    *clock_val.lock().unwrap() = 300.0;
    let r5 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r5.status, "needs_confirm");
    *clock_val.lock().unwrap() = 315.5;
    let r6 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r6.status, "clarify");
    assert!(r6.message.contains("确认已失效"));
    assert_eq!(*steam_adapter.closed_calls.lock().unwrap(), 1);
}

#[test]
fn candidate_120s_single_use_voice_remember_and_homophone_fast_path() {
    let dir = temp_dir("voice_remember");
    let profile = LocalProfile::new(&dir);
    let oot = sample_app("oot", "塞尔达传说：时之笛", r"C:\Games\soh\soh.exe");
    let roottrees = sample_app(
        "roottrees",
        "The Roottrees are Dead",
        r"C:\Games\roottrees\roottrees.exe",
    );
    let base_snapshot = IndexSnapshot::new(vec![oot.clone(), roottrees.clone()]);
    let snap_clone = base_snapshot.clone();

    let clock_val = Arc::new(Mutex::new(10.0f64));
    let clock_clone = Arc::clone(&clock_val);

    let system = Arc::new(FakeSystem::new(WindowInfo::default()));
    let asr = Arc::new(FakeAsr::new(&[
        "打开十只敌",
        "呃记住第一个吧",
        "打开十只敌",
        "打开石知敌",
    ]));
    let tts = Arc::new(FakeTts::new());

    let mut pipe = TurnPipeline::new(
        asr,
        Arc::clone(&tts) as Arc<dyn TtsBackend>,
        Arc::clone(&system) as Arc<dyn SystemController>,
        move || snap_clone.clone(),
        None,
        Some(profile.clone()),
        move || *clock_clone.lock().unwrap(),
    );

    // 1) Fuzzy lookup offers concise TTS choice list
    let r1 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r1.status, "needs_choice");
    assert_eq!(r1.choices[0].name, "塞尔达传说：时之笛");
    assert_eq!(tts.last_spoken(), "1，塞尔达传说：时之笛。选哪个？");
    let token1 = r1.choice_token.clone().unwrap();

    // 2) Voice remember alias saves to LocalProfile and speaks confirmation
    let r2 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r2.status, "ok");
    assert_eq!(r2.alias_saved, Some(true));
    assert_eq!(tts.last_spoken(), "已记住称呼，操作已完成");
    assert!(profile.aliases().unwrap().contains_key("十只敌"));
    assert_eq!(system.launched.lock().unwrap().len(), 1);

    // Single-use token replay must be rejected
    let replay = pipe
        .confirm_choice(&token1, Some(&r1.choices[0].identity), false, None)
        .unwrap();
    assert_eq!(replay.status, "clarify");
    assert_eq!(system.launched.lock().unwrap().len(), 1);

    // 3) Next time exact personal alias launches directly without asking
    let r3 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r3.status, "ok");
    assert_eq!(system.launched.lock().unwrap().len(), 2);

    // 4) Exact homophone of remembered personal alias ("十字底" == "十只敌" pinyin) also launches directly!
    let r4 = pipe.process_pcm(b"", None, None).unwrap();
    assert_eq!(r4.status, "ok");
    assert_eq!(system.launched.lock().unwrap().len(), 3);

    // 5) 120s TTL expiry check
    let _ = pipe.process_pcm(
        b"",
        None,
        Some(AsrResult::new("打开欧布西迪安", "fake", "offline", 1.0)),
    );
    assert!(pipe.pending_choice.is_some());
    *clock_val.lock().unwrap() = 131.0;
    let expired = pipe
        .process_pcm(
            b"",
            None,
            Some(AsrResult::new("第一个", "fake", "offline", 1.0)),
        )
        .unwrap();
    assert_eq!(expired.status, "clarify");
    assert!(expired.message.contains("确认已失效"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn iron_rules_executor_safety_three_state_verify_and_profile_never_overwrites() {
    // Iron Rule 3: Decision forbids cmd/path/url/id (including nested)
    for bad_key in ["cmd", "path", "url", "id", "CMD", "Path"] {
        let mut slots = BTreeMap::new();
        slots.insert(bad_key.to_string(), Value::String("evil".into()));
        assert!(Decision::new("launch_app", slots, 1.0, "rule").is_err());
    }

    // Iron Rule 4: Executor blocks shell interpreters, UNC paths, relative paths, .lnk+args
    let bad_apps = vec![
        AppEntry::new("cmd", "CMD", vec![r"C:\Windows\System32\cmd.exe".into()]),
        AppEntry::new(
            "ps",
            "PS",
            vec![r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into()],
        ),
        AppEntry::new("unc", "UNC", vec![r"\\server\share\app.exe".into()]),
        AppEntry::new("rel", "REL", vec!["notepad.exe".into()]),
        AppEntry::new(
            "lnk_args",
            "LNK",
            vec![r"C:\Apps\demo.lnk".into(), "--arg".into()],
        ),
    ];
    let good_uwp = AppEntry {
        key: "calc".into(),
        name: "计算器".into(),
        argv: vec![
            "explorer.exe".into(),
            r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App".into(),
        ],
        aliases: Vec::new(),
        source: "uwp".into(),
        identity_hint: String::new(),
        personal_aliases: Vec::new(),
    };
    let good_exe = AppEntry::new(
        "notepad",
        "记事本",
        vec![r"C:\Windows\System32\notepad.exe".into()],
    );

    let mut all_apps = bad_apps;
    all_apps.push(good_uwp);
    all_apps.push(good_exe.clone());
    let snapshot = IndexSnapshot::new(all_apps);

    let system = Arc::new(FakeSystem::new(WindowInfo::default()));
    let exec = Executor::new(
        Arc::clone(&system) as Arc<dyn SystemController>,
        snapshot.clone(),
        1.0,
    )
    .unwrap();

    for key in ["cmd", "ps", "unc", "rel", "lnk_args"] {
        let mut slots = BTreeMap::new();
        slots.insert("app".into(), Value::String(key.into()));
        let dec = Decision::new("launch_app", slots, 1.0, "rule").unwrap();
        assert_eq!(
            exec.execute(&dec, None).status,
            "blocked",
            "must block {key}"
        );
    }
    assert!(system.launched.lock().unwrap().is_empty());

    // Valid UWP app passes
    let mut uwp_slots = BTreeMap::new();
    uwp_slots.insert("app".into(), Value::String("计算器".into()));
    let uwp_dec = Decision::new("launch_app", uwp_slots, 1.0, "rule").unwrap();
    assert_eq!(exec.execute(&uwp_dec, None).status, "ok");

    // Three-state verification mapping
    let mut ok_slots = BTreeMap::new();
    ok_slots.insert("app".into(), Value::String("记事本".into()));
    let ok_dec = Decision::new("launch_app", ok_slots, 1.0, "rule").unwrap();

    system.set_verify(VerifyState::Verified);
    assert_eq!(exec.execute(&ok_dec, None).status, "ok");

    system.set_verify(VerifyState::Unverified);
    let degraded = exec.execute(&ok_dec, None);
    assert_eq!(degraded.status, "degraded");
    assert_eq!(degraded.message, "操作已执行，未能确认结果");
    system.set_unverified_receipt(Some("正在打开 记事本"));
    let pending = exec.execute(&ok_dec, None);
    assert_eq!(pending.status, "degraded");
    assert_eq!(pending.message, "正在打开 记事本");
    system.set_unverified_receipt(None);

    system.set_verify(VerifyState::Failed);
    assert_eq!(exec.execute(&ok_dec, None).status, "error");

    // Pre-cancelled token never dispatches
    let cancel = CancelToken::new();
    cancel.cancel();
    assert_eq!(exec.execute(&ok_dec, Some(&cancel)).status, "cancelled");

    // Iron Rule 5: LocalProfile::refresh never overwrites user's existing aliases.json
    let dir = temp_dir("profile_preserve");
    let profile = LocalProfile::new(&dir);
    profile.remember("我的本子", &good_exe).unwrap();
    let vocab = va_core::app_names::AppVocabulary::new(&snapshot).export();
    profile.refresh(&snapshot, &vocab).unwrap();
    assert!(profile.aliases().unwrap().contains_key("我的本子"));
    assert!(profile.cached_snapshot().is_some());

    // Runtime config resolution drops developer overrides
    let resolved = resolve_runtime_config(
        &serde_json::json!({
            "local_profile": true,
            "plugins_dir": "plugins",
            "user_overrides_config": "index/user_overrides.yaml",
            "index_config": "index/base.yaml"
        }),
        &dir,
        &dir,
    )
    .unwrap();
    assert!(resolved.get("user_overrides_config").is_none());
    assert!(resolved.get("index_config").is_none());
    assert_eq!(resolved["adaptive_names"], Value::Bool(true));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn schema_rejects_bad_plugin_and_conflict_checker_catches_duplicates() {
    let dir = temp_dir("plugin_schema_conflicts");

    // Bad plugin: forbidden slot `cmd`, high risk without confirm, disallowed key
    let bad = dir.join("bad_plugin");
    fs::create_dir_all(&bad).unwrap();
    fs::write(
        bad.join("plugin.yaml"),
        r#"
schema_version: 1
id: bad_plugin
name: 坏插件
kind: l1
actions:
  danger:
    risk: high
    slots:
      cmd:
        type: text
    primitive:
      send_keys: ["win+r"]
"#,
    )
    .unwrap();
    fs::write(
        bad.join("intents.yaml"),
        r#"
schema_version: 1
intents:
  - action: danger
    sentences:
      - "危险{cmd}"
"#,
    )
    .unwrap();
    let (_, _, errors) = validate_plugin_dir(&bad);
    let joined = errors.join("\n");
    assert!(joined.contains("confirm: true"), "errors={joined}");
    assert!(joined.contains("cmd/path/url/id"), "errors={joined}");
    assert!(joined.contains("disallowed key"), "errors={joined}");

    // Conflicting plugins pair
    let croot = dir.join("conflicts");
    for pid in ["alpha_plug", "beta_plug"] {
        let pdir = croot.join(pid);
        fs::create_dir_all(&pdir).unwrap();
        fs::write(
            pdir.join("plugin.yaml"),
            format!(
                "schema_version: 1\nid: {pid}\nname: {pid}\nkind: l1\nactions:\n  ping:\n    risk: low\n    primitive:\n      send_keys: [\"esc\"]\n"
            ),
        )
        .unwrap();
        fs::write(
            pdir.join("intents.yaml"),
            "schema_version: 1\nintents:\n  - action: ping\n    when:\n      global: true\n    sentences:\n      - \"测试冲突口令\"\n",
        )
        .unwrap();
    }
    let (router, failures) = PluginRouter::from_dir(&croot, &BTreeMap::new());
    assert!(failures.is_empty());
    let conflicts = router.check_conflicts(30);
    assert_eq!(conflicts.len(), 1);
    assert!(conflicts[0].contains("测试冲突口令"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn audit_trace_and_index_merge() {
    struct FakeDiscovery;
    impl DiscoveryPort for FakeDiscovery {
        fn enumerate_apps(&self, source: &str) -> Result<Vec<AppEntry>, CoreError> {
            if source == "start_menu" {
                Ok(vec![AppEntry::new(
                    "notepad",
                    "Discovered Notepad",
                    vec![r"C:\Windows\System32\notepad.exe".into()],
                )])
            } else {
                Ok(vec![])
            }
        }
    }

    let user_override = AppEntry::new(
        "notepad",
        "我的记事本",
        vec![r"C:\Windows\System32\notepad.exe".into()],
    );
    let snap = build_index(
        &FakeDiscovery,
        &[],
        &[user_override],
        &["start_menu"],
        false,
    );
    assert_eq!(snap.apps.len(), 1);
    assert_eq!(snap.apps[0].name, "我的记事本");

    let dir = temp_dir("audit_trace");
    let trace_path = dir.join("trace-old.jsonl");
    let recorder = TraceRecorder::new(&trace_path);
    recorder.record_stage("asr", "ok", 10.0).unwrap();
    recorder.record_stage("asr", "ok", 20.0).unwrap();
    recorder.record_stage("asr", "ok", 30.0).unwrap();
    assert_eq!(recorder.write_failures(), 0);

    let summary = read_timings(&trace_path).unwrap();
    assert_eq!(summary["asr"].count, 3);
    assert_eq!(summary["asr"].p50_ms, Some(20.0));
    assert_eq!(summary["asr"].p95_ms, Some(30.0));

    let removed = prune_timings(&dir, u64::MAX).unwrap();
    assert_eq!(removed, vec!["trace-old.jsonl"]);

    let audit_path = dir.join("pipeline.jsonl");
    let audit = AuditLog::new(&audit_path, BTreeMap::new());
    let req = audit.request();
    let mut payload = Map::new();
    payload.insert("status".into(), Value::String("ok".into()));
    req.emit("request_end", payload);
    assert_eq!(audit.write_failures(), 0);
    let content = fs::read_to_string(&audit_path).unwrap();
    assert!(content.contains("\"event\":\"request_end\""));

    let _ = fs::remove_dir_all(&dir);
}
