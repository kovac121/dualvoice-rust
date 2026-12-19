use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use va_app::dashboard::{
    DEFAULT_HISTORY_MAX_BYTES, DEFAULT_HISTORY_MAX_ENTRIES, LazyDashboardHost,
    export_history_jsonl, filter_apps, format_latency_summary, read_bounded_history,
};
use va_app::ui_state::{DashboardPage, DashboardSnapshot, LatencyBreakdown};
use va_core::contracts::AppEntry;

fn temp_test_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!(
        "va-app-dashboard-{tag}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

fn sample_apps() -> Vec<AppEntry> {
    let mut chrome = AppEntry::new(
        "google_chrome",
        "Google Chrome",
        vec!["C:\\Program Files\\Google\\Chrome\\Application\\chrome.exe".into()],
    );
    chrome.source = "start_menu".into();
    chrome.aliases = vec!["Chrome".into(), "谷歌浏览器".into()];
    chrome.personal_aliases = vec!["我的浏览器".into(), "上网".into()];

    let mut steam = AppEntry::new(
        "steam_client",
        "Steam",
        vec!["C:\\Program Files (x86)\\Steam\\steam.exe".into()],
    );
    steam.source = "steam".into();
    steam.aliases = vec!["蒸汽平台".into()];
    steam.personal_aliases = vec!["游戏平台".into()];

    let mut elden = AppEntry::new(
        "steam_1245620",
        "ELDEN RING",
        vec!["steam://rungameid/1245620".into()],
    );
    elden.source = "steam".into();
    elden.aliases = vec!["艾尔登法环".into()];
    elden.personal_aliases = vec!["老头环".into()];

    vec![chrome, steam, elden]
}

#[test]
fn filter_apps_matches_name_key_builtin_and_personal_aliases_case_insensitively() {
    let apps = sample_apps();

    // Empty / whitespace returns everything in original order.
    let all = filter_apps(&apps, "   ");
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].key, "google_chrome");
    assert_eq!(all[2].key, "steam_1245620");

    // Display name (case-insensitive).
    let by_name = filter_apps(&apps, "eLdEn");
    assert_eq!(by_name.len(), 1);
    assert_eq!(by_name[0].key, "steam_1245620");

    // Key match (case-insensitive).
    let by_key = filter_apps(&apps, "STEAM_CLIENT");
    assert_eq!(by_key.len(), 1);
    assert_eq!(by_key[0].name, "Steam");

    // Built-in alias match.
    let by_alias = filter_apps(&apps, "谷歌");
    assert_eq!(by_alias.len(), 1);
    assert_eq!(by_alias[0].key, "google_chrome");

    // Personal alias match.
    let by_personal = filter_apps(&apps, "老头环");
    assert_eq!(by_personal.len(), 1);
    assert_eq!(by_personal[0].key, "steam_1245620");

    // Another personal alias.
    let by_personal2 = filter_apps(&apps, "我的浏览器");
    assert_eq!(by_personal2.len(), 1);
    assert_eq!(by_personal2[0].key, "google_chrome");

    // Non-matching query.
    assert!(filter_apps(&apps, "不存在的软件xyz").is_empty());
}

#[test]
fn read_bounded_history_groups_events_skips_malformed_and_orders_newest_first() {
    let dir = temp_test_dir("group");
    let path = dir.join("pipeline.jsonl");

    let lines = [
        // Request 1: ISO timestamp + asr_result + execute_result + request_end
        r#"{"request_id":"req-1","event":"asr_result","timestamp":"2026-12-19T08:10:05.321Z","result":{"text":"打开计算器"},"elapsed_ms":42.5}"#,
        r#"{"request_id":"req-1","event":"execute_result","result":{"message":"已打开计算器"},"elapsed_ms":85.0}"#,
        r#"{"request_id":"req-1","event":"request_end","status":"ok","message":"已打开计算器","elapsed_ms":91.2}"#,
        // Malformed lines that must be skipped gracefully
        "not valid json {{{",
        r#"{"no_id_and_no_fields": 123}"#,
        "",
        // Request 2: parent + child confirmation folding + Rust timestamp_unix_ms
        r#"{"request_id":"req-2","event":"asr_result","timestamp_unix_ms":1797667860000,"result":{"text":"关闭当前游戏"},"elapsed_ms":30.0}"#,
        r#"{"request_id":"req-2","event":"request_end","status":"needs_confirm","message":"确认关闭游戏吗","elapsed_ms":45.0}"#,
        r#"{"request_id":"req-2-confirm","parent_request_id":"req-2","event":"confirmation_end","status":"ok","message":"已安全关闭游戏","elapsed_ms":120.0}"#,
        // Request 3: error status
        r#"{"request_id":"req-3","event":"request_start","timestamp":"2026-12-19T08:12:00+08:00","text":"打开未知软件"}"#,
        r#"{"request_id":"req-3","event":"request_end","status":"not_found","message":"未找到对应应用","elapsed_ms":18.4}"#,
    ];
    fs::write(&path, lines.join("\n") + "\n").expect("write pipeline.jsonl");

    let records = read_bounded_history(
        &path,
        DEFAULT_HISTORY_MAX_BYTES,
        DEFAULT_HISTORY_MAX_ENTRIES,
    );
    assert_eq!(records.len(), 3);

    // Newest first: req-3, req-2, req-1
    assert_eq!(records[0].request_id, "req-3");
    assert_eq!(records[0].timestamp_display, "2026-12-19 08:12:00");
    assert_eq!(records[0].text, "打开未知软件");
    assert_eq!(records[0].status, "not_found");
    assert_eq!(records[0].status_label, "未找到应用");
    assert_eq!(records[0].message, "未找到对应应用");
    assert!((records[0].elapsed_ms - 18.4).abs() < 0.01);

    assert_eq!(records[1].request_id, "req-2");
    assert_eq!(records[1].text, "关闭当前游戏");
    assert_eq!(records[1].status, "ok");
    assert_eq!(records[1].status_label, "已确认完成");
    assert_eq!(records[1].message, "已安全关闭游戏");
    assert!((records[1].elapsed_ms - 120.0).abs() < 0.01);
    assert!(records[1].timestamp_display.contains(':'));
    assert!(records[1].raw_json.contains("req-2-confirm"));

    assert_eq!(records[2].request_id, "req-1");
    assert_eq!(records[2].timestamp_display, "2026-12-19 08:10:05");
    assert_eq!(records[2].text, "打开计算器");
    assert_eq!(records[2].status_label, "已确认完成");

    // Export JSONL smoke check
    let export_path = dir.join("exported.jsonl");
    let written = export_history_jsonl(&export_path, &records).expect("export history");
    assert_eq!(written, 3);
    let exported_text = fs::read_to_string(&export_path).expect("read exported");
    assert_eq!(exported_text.lines().count(), 3);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn read_bounded_history_enforces_entry_cap_and_byte_tail_cap() {
    let dir = temp_test_dir("caps");
    let path = dir.join("big_pipeline.jsonl");

    // Write 140 requests with padding so file exceeds a small byte cap too.
    {
        let mut f = File::create(&path).expect("create big_pipeline.jsonl");
        let pad = "x".repeat(120);
        for i in 1..=140 {
            writeln!(
                f,
                r#"{{"request_id":"req-{i:03}","event":"request_end","timestamp":"2026-12-19T09:00:00Z","text":"指令 {i}","status":"ok","message":"{pad}","elapsed_ms":{i}.0}}"#,
            )
            .expect("write row");
        }
    }

    // 1. Entry cap = 100 with generous 2 MB byte limit -> returns req-140 down to req-041.
    let capped_entries = read_bounded_history(&path, DEFAULT_HISTORY_MAX_BYTES, 100);
    assert_eq!(capped_entries.len(), 100);
    assert_eq!(capped_entries[0].request_id, "req-140");
    assert_eq!(capped_entries[99].request_id, "req-041");

    // 2. Small byte tail cap (e.g. 2000 bytes) -> drops early lines & partial first line,
    //    always keeping the newest complete lines cleanly.
    let capped_bytes = read_bounded_history(&path, 2000, 100);
    assert!(!capped_bytes.is_empty());
    assert!(capped_bytes.len() < 20);
    assert_eq!(capped_bytes[0].request_id, "req-140");
    for rec in &capped_bytes {
        assert_eq!(rec.status_label, "已确认完成");
        assert!(!rec.text.is_empty());
    }

    // 3. Missing file / zero caps return empty.
    assert!(read_bounded_history(&dir.join("missing.jsonl"), 2_000_000, 100).is_empty());
    assert!(read_bounded_history(&path, 0, 100).is_empty());
    assert!(read_bounded_history(&path, 2_000_000, 0).is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn format_latency_summary_renders_all_metrics() {
    let latency = LatencyBreakdown {
        cold_start_ms: 420.4,
        asr_ms: 68.2,
        route_ms: 1.8,
        exec_ms: 12.1,
        tts_ms: 35.0,
        total_ms: 117.1,
        memory_mb: 108.45,
    };
    let summary = format_latency_summary(&latency);
    assert!(summary.contains("420 ms"));
    assert!(summary.contains("68 ms"));
    assert!(summary.contains("117 ms"));
    assert!(summary.contains("108.5 MB"));

    let zeroed = format_latency_summary(&LatencyBreakdown {
        cold_start_ms: f64::NAN,
        memory_mb: -5.0,
        ..Default::default()
    });
    assert!(zeroed.contains("0 ms"));
    assert!(zeroed.contains("0.0 MB"));
}

#[test]
fn lazy_dashboard_host_starts_closed_and_noop_updates_without_initializing_slint() {
    let host = LazyDashboardHost::new();
    assert!(!host.is_open());

    // Calling update_snapshot / set_page / close while closed must be zero-cost no-ops
    // and never touch Slint or mark the host open.
    let snap = DashboardSnapshot::default();
    host.update_snapshot(&snap);
    host.set_page(DashboardPage::SettingsAndDiagnostics);
    host.close();
    assert!(!host.is_open());
}
