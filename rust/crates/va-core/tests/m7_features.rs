//! M7.3 game companion actions, reminder/shutdown, and 2-clause compound command tests.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use va_core::contracts::{
    AppEntry, AsrBackend, AsrResult, CoreError, IndexSnapshot, SystemController, TtsBackend,
    VerifyState, WindowInfo,
};
use va_core::plugins::{PluginRouter, load_plugin};
use va_core::session::TurnPipeline;

#[derive(Default)]
struct FakeSystem {
    launched: Mutex<Vec<Vec<String>>>,
    volumes: Mutex<Vec<i32>>,
    medias: Mutex<Vec<String>>,
    app_volumes: Mutex<Vec<(String, i32)>>,
    switches: Mutex<Vec<String>>,
    reminders: Mutex<Vec<(u64, String)>>,
    cancel_reminder_calls: Mutex<u32>,
    shutdowns: Mutex<Vec<u64>>,
    cancel_shutdown_calls: Mutex<u32>,
}

impl SystemController for FakeSystem {
    fn launch(&self, argv: &[String]) -> bool {
        self.launched.lock().unwrap().push(argv.to_vec());
        true
    }
    fn activate(&self, _target: &AppEntry) -> bool {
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
    fn app_volume(&self, target: &str, delta: i32) -> bool {
        self.app_volumes
            .lock()
            .unwrap()
            .push((target.to_string(), delta));
        true
    }
    fn switch_to(&self, target: &str) -> bool {
        self.switches.lock().unwrap().push(target.to_string());
        true
    }
    fn schedule_reminder(&self, delay_secs: u64, message: &str) -> bool {
        self.reminders
            .lock()
            .unwrap()
            .push((delay_secs, message.to_string()));
        true
    }
    fn cancel_reminders(&self) -> bool {
        *self.cancel_reminder_calls.lock().unwrap() += 1;
        true
    }
    fn schedule_shutdown(&self, delay_secs: u64) -> bool {
        self.shutdowns.lock().unwrap().push(delay_secs);
        true
    }
    fn cancel_shutdown(&self) -> bool {
        *self.cancel_shutdown_calls.lock().unwrap() += 1;
        true
    }
    fn foreground_window(&self) -> WindowInfo {
        WindowInfo {
            hwnd: 42,
            pid: 100,
            exe_name: "explorer.exe".into(),
            title: "Desktop".into(),
            ..WindowInfo::default()
        }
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

struct NoopAsr;
impl AsrBackend for NoopAsr {
    fn model_name(&self) -> &str {
        "noop"
    }
    fn finalize(&self, _pcm: &[u8]) -> Result<AsrResult, CoreError> {
        Ok(AsrResult::new("", "noop", "offline", 0.0))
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
}
impl TtsBackend for FakeTts {
    fn synth(&self, text: &str) -> Result<Vec<u8>, CoreError> {
        self.spoken.lock().unwrap().push(text.to_string());
        Ok(b"RIFFfake".to_vec())
    }
}

fn repo_plugins_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../plugins")
        .canonicalize()
        .unwrap()
}

fn notepad_snapshot() -> IndexSnapshot {
    IndexSnapshot::new(vec![AppEntry::new(
        "notepad",
        "记事本",
        vec![r"C:\Windows\System32\notepad.exe".into()],
    )])
}

fn build_pipeline(system: Arc<FakeSystem>, tts: Arc<FakeTts>) -> TurnPipeline {
    let core = load_plugin(&repo_plugins_root().join("core_system")).unwrap();
    let router = Arc::new(PluginRouter::new(vec![core]));
    TurnPipeline::new(
        Arc::new(NoopAsr),
        tts,
        system,
        notepad_snapshot,
        Some(router),
        None,
        || 100.0,
    )
}

fn run(pipe: &mut TurnPipeline, text: &str) -> va_core::session::TurnOutcome {
    let injected = AsrResult::new(text, "test", "text", 0.0);
    pipe.process_pcm(&[], None, Some(injected))
        .expect("turn outcome")
}

#[test]
fn per_process_volume_targets_game_and_music() {
    let system = Arc::new(FakeSystem::default());
    let tts = Arc::new(FakeTts::new());
    let mut pipe = build_pipeline(Arc::clone(&system), tts);

    let out = run(&mut pipe, "游戏声音小一点");
    assert_eq!(out.status, "ok");
    let out = run(&mut pipe, "音乐大一点");
    assert_eq!(out.status, "ok");
    assert_eq!(
        *system.app_volumes.lock().unwrap(),
        vec![("game".to_string(), -1), ("music".to_string(), 1)]
    );
}

#[test]
fn compound_two_clause_executes_in_order_and_stops_on_failure_or_three_clauses() {
    let system = Arc::new(FakeSystem::default());
    let tts = Arc::new(FakeTts::new());
    let mut pipe = build_pipeline(Arc::clone(&system), Arc::clone(&tts));

    let out = run(&mut pipe, "打开记事本然后暂停");
    assert_eq!(out.status, "ok");
    assert_eq!(system.launched.lock().unwrap().len(), 1);
    assert_eq!(*system.medias.lock().unwrap(), vec!["pause".to_string()]);
    assert_eq!(tts.spoken.lock().unwrap().len(), 1);

    // 3 clauses: fail closed, zero extra OS calls.
    let before_launched = system.launched.lock().unwrap().len();
    let before_media = system.medias.lock().unwrap().len();
    let out = run(&mut pipe, "打开记事本然后暂停并截图");
    assert_eq!(out.status, "clarify");
    assert_eq!(system.launched.lock().unwrap().len(), before_launched);
    assert_eq!(system.medias.lock().unwrap().len(), before_media);

    // Ambiguous first clause stops before second clause executes.
    let before_media = system.medias.lock().unwrap().len();
    let out = run(&mut pipe, "随便说点啥然后暂停");
    assert_eq!(out.status, "clarify");
    assert_eq!(system.medias.lock().unwrap().len(), before_media);

    // High-risk clause blocks entire compound command.
    let before_launched = system.launched.lock().unwrap().len();
    let out = run(&mut pipe, "打开记事本然后关机");
    assert_eq!(out.status, "blocked");
    assert_eq!(system.launched.lock().unwrap().len(), before_launched);
    assert!(system.shutdowns.lock().unwrap().is_empty());
}

#[test]
fn reminder_shutdown_and_cancel_actions_route_through_core_tools() {
    let system = Arc::new(FakeSystem::default());
    let tts = Arc::new(FakeTts::new());
    let mut pipe = build_pipeline(Arc::clone(&system), tts);

    let out = run(&mut pipe, "十分钟后提醒我喝水");
    assert_eq!(out.status, "ok");
    assert_eq!(
        *system.reminders.lock().unwrap(),
        vec![(600, "喝水".to_string())]
    );

    let out = run(&mut pipe, "取消提醒");
    assert_eq!(out.status, "ok");
    assert_eq!(*system.cancel_reminder_calls.lock().unwrap(), 1);

    let out = run(&mut pipe, "10分钟后关机");
    assert_eq!(out.status, "needs_confirm");
    let token = out.confirm_token.expect("confirm token");
    assert!(system.shutdowns.lock().unwrap().is_empty());
    let confirmed = pipe.confirm_action(&token, true, None).unwrap();
    assert_eq!(confirmed.status, "ok");
    assert_eq!(*system.shutdowns.lock().unwrap(), vec![600]);

    let out = run(&mut pipe, "取消关机");
    assert_eq!(out.status, "ok");
    assert_eq!(*system.cancel_shutdown_calls.lock().unwrap(), 1);
}

#[test]
fn switch_out_browser_and_chat_routes_to_system_controller() {
    let system = Arc::new(FakeSystem::default());
    let tts = Arc::new(FakeTts::new());
    let mut pipe = build_pipeline(Arc::clone(&system), tts);
    assert_eq!(run(&mut pipe, "切到浏览器").status, "ok");
    assert_eq!(run(&mut pipe, "切换到聊天").status, "ok");
    assert_eq!(
        *system.switches.lock().unwrap(),
        vec!["browser".to_string(), "chat".to_string()]
    );
}

#[test]
fn self_correction_normalizes_to_stop_command_and_is_idempotent() {
    let cases = [
        ("呃呃打开啊关闭游戏吧", "关闭游戏"),
        ("打开呃结束游戏吧", "结束游戏"),
        ("启动那个退出大屏", "退出大屏"),
        ("打开帮我助手", "打开帮我助手"),
    ];
    for (raw, expected) in cases {
        let norm = va_core::normalize::normalize(raw);
        assert_eq!(norm, expected, "normalize({raw:?})");
        assert_eq!(
            va_core::normalize::normalize(&norm),
            expected,
            "idempotent({raw:?})"
        );
    }
}

#[test]
fn pending_choice_accepts_end_cancel_escapes_fresh_commands_and_keeps_actual_text() {
    let system = Arc::new(FakeSystem::default());
    let tts = Arc::new(FakeTts::new());
    let mut pipe = build_pipeline(Arc::clone(&system), tts);

    // Trigger an empty-candidate pending_choice dialog.
    let first = run(&mut pipe, "打开不存在的神秘软件");
    assert_eq!(first.status, "needs_choice");
    assert!(first.choices.is_empty());
    assert!(pipe.pending_choice.is_some());

    // Unrecognized reply must preserve the new utterance's raw_text/text instead of echoing the old one.
    let retry = run(&mut pipe, "呜呜");
    assert_eq!(retry.status, "needs_choice");
    assert_eq!(retry.raw_text, "呜呜");
    assert_eq!(retry.text, "呜呜");
    assert!(!retry.message.contains("请说第一个"));

    // Saying "结束" cancels pending_choice cleanly.
    let ended = run(&mut pipe, "结束");
    assert_eq!(ended.status, "clarify");
    assert_eq!(ended.message, "已取消，未执行");
    assert!(pipe.pending_choice.is_none());

    // Enter pending_choice again, then issue a non-launch fresh command ("音量调大两格").
    let second = run(&mut pipe, "打开不存在的神秘软件");
    assert_eq!(second.status, "needs_choice");
    assert!(pipe.pending_choice.is_some());

    let vol = run(&mut pipe, "音量调大两格");
    assert_eq!(vol.status, "ok");
    assert!(pipe.pending_choice.is_none());

    // Enter pending_choice again, then issue an explicit stop command ("结束提醒").
    let third = run(&mut pipe, "打开不存在的神秘软件");
    assert_eq!(third.status, "needs_choice");
    let cancel_rem = run(&mut pipe, "结束提醒");
    assert_eq!(cancel_rem.status, "ok");
    assert!(pipe.pending_choice.is_none());
    assert_eq!(*system.cancel_reminder_calls.lock().unwrap(), 1);
}
