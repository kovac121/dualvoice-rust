//! M6 Philosophy Mechanical Guard Tests (`../docs/design.md §0.4` & `PLAN.md §M6`)
//! plus end-to-end `va-cli` binary integration tests.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use va_core::app_names::AppVocabulary;
use va_core::contracts::{
    AppEntry, Decision, FORBIDDEN_SLOT_NAMES, IndexSnapshot, SystemController, VerifyState,
};
use va_core::executor::Executor;
use va_core::plugins::validate_plugin_dir;
use va_core::profile::LocalProfile;
use va_plugin_steam::load_plugin_router_with_builtin_adapters;

fn rust_workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("rust workspace root")
}

fn repo_root() -> PathBuf {
    rust_workspace_root()
        .parent()
        .expect("repo root")
        .to_path_buf()
}

fn real_plugins_dir() -> PathBuf {
    repo_root().join("plugins")
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn all_workspace_src_rs_files() -> Vec<PathBuf> {
    let crates_dir = rust_workspace_root().join("crates");
    let mut files = Vec::new();
    let entries = fs::read_dir(&crates_dir).expect("read crates directory");
    let mut dirs: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    dirs.sort();
    for crate_dir in dirs {
        let src_dir = crate_dir.join("src");
        if src_dir.is_dir() {
            collect_rs_files(&src_dir, &mut files);
        }
    }
    assert!(
        !files.is_empty(),
        "expected Rust source files under {}",
        crates_dir.display()
    );
    files
}

/// Strip `//` line comments and `/* ... */` block comments while preserving line numbers.
fn strip_rust_comments(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = String::with_capacity(source.len());
    let mut i = 0usize;
    let mut in_string = false;
    let mut in_char = false;
    let mut block_depth = 0usize;

    while i < bytes.len() {
        if block_depth > 0 {
            if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
                block_depth += 1;
                i += 2;
                continue;
            }
            if bytes[i] == b'*' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
                block_depth -= 1;
                i += 2;
                continue;
            }
            if bytes[i] == b'\n' {
                out.push('\n');
            }
            i += 1;
            continue;
        }

        if in_string {
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            if ch == '\\' && i + 1 < bytes.len() {
                i += ch.len_utf8();
                let next = source[i..].chars().next().unwrap();
                out.push(next);
                i += next.len_utf8();
                continue;
            }
            if ch == '"' {
                in_string = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if in_char {
            let ch = source[i..].chars().next().unwrap();
            out.push(ch);
            if ch == '\\' && i + 1 < bytes.len() {
                i += ch.len_utf8();
                let next = source[i..].chars().next().unwrap();
                out.push(next);
                i += next.len_utf8();
                continue;
            }
            if ch == '\'' {
                in_char = false;
            }
            i += ch.len_utf8();
            continue;
        }

        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            block_depth = 1;
            i += 2;
            continue;
        }
        if bytes[i] == b'"' {
            in_string = true;
            out.push('"');
            i += 1;
            continue;
        }
        if bytes[i] == b'\'' {
            // Distinguish char literals (`'a'`, `'\n'`) from lifetimes (`'static`, `'a`).
            let next_is_escape = i + 1 < bytes.len() && bytes[i + 1] == b'\\';
            let next_is_single_char = i + 2 < bytes.len() && bytes[i + 2] == b'\'';
            if next_is_escape || next_is_single_char {
                in_char = true;
            }
            out.push('\'');
            i += 1;
            continue;
        }

        let ch = source[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Remove double-quoted string literal contents so error text/docs inside quotes don't
/// trigger identifier checks, while preserving quotes themselves.
fn blank_string_literals(code: &str) -> String {
    let mut out = String::with_capacity(code.len());
    let mut chars = code.chars().peekable();
    let mut in_str = false;
    while let Some(ch) = chars.next() {
        if in_str {
            if ch == '\\' {
                if let Some(esc) = chars.next()
                    && esc == '\n'
                {
                    out.push('\n');
                }
            } else if ch == '"' {
                in_str = false;
                out.push('"');
            } else if ch == '\n' {
                out.push('\n');
            }
        } else {
            out.push(ch);
            if ch == '"' {
                in_str = true;
            }
        }
    }
    out
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn contains_ident_eq_branch(line: &str, ident: &str) -> bool {
    let bytes = line.as_bytes();
    let needle = ident.as_bytes();
    if bytes.len() < needle.len() + 2 {
        return false;
    }
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let before_ok = i == 0 || !is_ident_char(bytes[i - 1]);
            let after_idx = i + needle.len();
            let after_ok = after_idx == bytes.len() || !is_ident_char(bytes[after_idx]);
            if before_ok && after_ok {
                let rest = line[after_idx..].trim_start();
                if rest.starts_with("==") || rest.starts_with("!=") {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Iron Rule 1 (`design.md §0.4`): zero `model ==` or `model_name ==` branching in `crates/*/src/`.
#[test]
fn guard_zero_model_eq_branches() {
    let files = all_workspace_src_rs_files();
    let mut violations = Vec::new();

    for path in files {
        let content = fs::read_to_string(&path).expect("read rs file");
        let stripped = blank_string_literals(&strip_rust_comments(&content));
        for (idx, line) in stripped.lines().enumerate() {
            if contains_ident_eq_branch(line, "model")
                || contains_ident_eq_branch(line, "model_name")
            {
                violations.push(format!("{}:{}: {}", path.display(), idx + 1, line.trim()));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Iron Rule 1 violation: found model == branching:\n{}",
        violations.join("\n")
    );
}

static TEMP_DIR_SEQ: AtomicUsize = AtomicUsize::new(1);

fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TEMP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let base = rust_workspace_root().join("target").join("va-cli-test-tmp");
    let dir = base.join(format!("{prefix}_{}_{}_{}", std::process::id(), nanos, seq));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// Iron Rule 3 (`design.md §0.4`): `Decision`, plugin schema validation, and all real
/// `plugins/*/intents.yaml` + `plugin.yaml` contain ZERO forbidden execution fields (`cmd/path/url/id`).
#[test]
fn guard_zero_forbidden_slot_fields() {
    // 1. Decision::new must reject forbidden slot keys at top-level and nested levels.
    for &key in FORBIDDEN_SLOT_NAMES {
        let mut top = BTreeMap::new();
        top.insert(key.to_string(), Value::String("x".into()));
        assert!(
            Decision::new("launch_app", top, 1.0, "rule").is_err(),
            "Decision::new must reject top-level slot '{key}'"
        );

        let mut upper = BTreeMap::new();
        upper.insert(key.to_uppercase(), Value::String("x".into()));
        assert!(
            Decision::new("launch_app", upper, 1.0, "rule").is_err(),
            "Decision::new must reject uppercase slot '{}'",
            key.to_uppercase()
        );

        let mut nested_obj = BTreeMap::new();
        nested_obj.insert("meta".into(), serde_json::json!({ key: "bad" }));
        assert!(
            Decision::new("launch_app", nested_obj, 1.0, "rule").is_err(),
            "Decision::new must reject nested object key '{key}'"
        );

        let mut nested_arr = BTreeMap::new();
        nested_arr.insert("items".into(), serde_json::json!([{ key: "bad" }]));
        assert!(
            Decision::new("launch_app", nested_arr, 1.0, "rule").is_err(),
            "Decision::new must reject nested array object key '{key}'"
        );
    }

    // 2. Plugin schema validator must reject forbidden slot names in plugin.yaml & intents.yaml.
    for &key in FORBIDDEN_SLOT_NAMES {
        let tmp = make_temp_dir("va_guard_slot");
        let plugin_yaml = format!(
            "schema_version: 1\nid: bad_plug\nname: Bad\nkind: l1\nactions:\n  act:\n    risk: low\n    slots:\n      {key}:\n        type: text\n    primitive:\n      send_keys: [\"esc\"]\n"
        );
        let intents_yaml = format!(
            "schema_version: 1\nintents:\n  - action: act\n    sentences:\n      - \"测试 {{{key}}}\"\n"
        );
        fs::write(tmp.join("plugin.yaml"), plugin_yaml).unwrap();
        fs::write(tmp.join("intents.yaml"), intents_yaml).unwrap();
        let (_, _, errors) = validate_plugin_dir(&tmp);
        let _ = fs::remove_dir_all(&tmp);
        assert!(
            !errors.is_empty(),
            "validate_plugin_dir must reject forbidden slot '{key}'"
        );
    }

    // 3. Scan every real plugin under ../plugins/*/intents.yaml for `{cmd}`, `{path}`, `{url}`, `{id}`.
    let plugins_dir = real_plugins_dir();
    let mut checked_plugins = 0usize;
    for entry in fs::read_dir(&plugins_dir)
        .expect("read plugins dir")
        .flatten()
    {
        let p = entry.path();
        if !p.is_dir() || !p.join("intents.yaml").is_file() {
            continue;
        }
        checked_plugins += 1;
        let intents_raw = fs::read_to_string(p.join("intents.yaml")).expect("read intents.yaml");
        for &key in FORBIDDEN_SLOT_NAMES {
            let placeholder = format!("{{{key}}}");
            assert!(
                !intents_raw.contains(&placeholder),
                "forbidden slot placeholder {placeholder} found in {}",
                p.join("intents.yaml").display()
            );
        }
        let (_, _, errs) = validate_plugin_dir(&p);
        assert!(
            errs.is_empty(),
            "plugin {} failed validation: {errs:?}",
            p.display()
        );
    }
    assert!(
        checked_plugins >= 2,
        "expected at least 2 real plugins under {}",
        plugins_dir.display()
    );
}

/// Iron Rule 4 (`design.md §0.4`): zero shell execution (`cmd`, `powershell`, `pwsh`, `shell=True`, `"/c"`).
#[test]
fn guard_zero_shell_execution() {
    let files = all_workspace_src_rs_files();
    let forbidden_command_patterns = [
        "command::new(\"cmd\")",
        "command::new(\"cmd.exe\")",
        "command::new(\"powershell\")",
        "command::new(\"powershell.exe\")",
        "command::new(\"pwsh\")",
        "command::new(\"pwsh.exe\")",
        "shell=true",
        "shell = true",
        ".arg(\"/c\")",
        ".args([\"/c\"",
        ".args(&[\"/c\"",
        "\"/c\"",
    ];

    let mut violations = Vec::new();
    for path in files {
        let content = fs::read_to_string(&path).expect("read rs file");
        let stripped = strip_rust_comments(&content);
        for (idx, line) in stripped.lines().enumerate() {
            let compact = line
                .to_ascii_lowercase()
                .replace("command::new( ", "command::new(")
                .replace("command::new(\t", "command::new(");
            for pat in &forbidden_command_patterns {
                if compact.contains(pat) {
                    violations.push(format!(
                        "{}:{} matched '{}': {}",
                        path.display(),
                        idx + 1,
                        pat,
                        line.trim()
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Iron Rule 4 violation: forbidden shell execution pattern detected:\n{}",
        violations.join("\n")
    );
}

/// Iron Rule 2 (`design.md §0.4`): `Cargo.lock` contains ZERO HTTP/network/TLS client crates.
#[test]
fn guard_cargo_lock_offline_no_network_clients() {
    let lock_path = rust_workspace_root().join("Cargo.lock");
    let lock_text = fs::read_to_string(&lock_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", lock_path.display()));

    const FORBIDDEN_CRATES: &[&str] = &[
        "reqwest",
        "ureq",
        "hyper",
        "hyper-util",
        "curl",
        "surf",
        "isahc",
        "h2",
        "rustls",
        "native-tls",
        "tungstenite",
        "attohttpc",
        "minreq",
        "awc",
        "octocrab",
        "openssl",
        "schannel",
    ];

    let mut package_names = Vec::new();
    let mut in_package = false;
    for line in lock_text.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            in_package = true;
            continue;
        }
        if trimmed.starts_with('[') {
            in_package = false;
            continue;
        }
        if in_package
            && let Some(rest) = trimmed.strip_prefix("name = \"")
            && let Some(name) = rest.strip_suffix('"')
        {
            package_names.push(name.to_string());
        }
    }

    assert!(
        !package_names.is_empty(),
        "failed to parse any [[package]] entries from Cargo.lock"
    );

    let hits: Vec<String> = package_names
        .into_iter()
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            FORBIDDEN_CRATES.contains(&lower.as_str())
        })
        .collect();

    assert!(
        hits.is_empty(),
        "Iron Rule 2 violation: forbidden network/HTTP/TLS crates found in Cargo.lock: {hits:?}"
    );
}

/// Iron Rule 5 (`design.md §0.4`): `LocalProfile::refresh()` and `apply()` NEVER overwrite `aliases.json`.
#[test]
fn guard_user_aliases_never_overwritten() {
    let tmp = make_temp_dir("va_guard_aliases");
    let profile = LocalProfile::new(&tmp);

    let app_a = AppEntry {
        key: "notepad".into(),
        name: "Notepad".into(),
        argv: vec![r"C:\Windows\System32\notepad.exe".into()],
        aliases: vec!["记事本".into()],
        source: "start_menu".into(),
        identity_hint: "start_menu:notepad".into(),
        personal_aliases: Vec::new(),
    };
    let app_b = AppEntry {
        key: "calc".into(),
        name: "Calculator".into(),
        argv: vec![r"C:\Windows\System32\calc.exe".into()],
        aliases: vec!["计算器".into()],
        source: "start_menu".into(),
        identity_hint: "start_menu:calc".into(),
        personal_aliases: Vec::new(),
    };

    profile
        .remember("我的小本本", &app_a)
        .expect("remember personal alias");
    let original_bytes = fs::read(&profile.alias_path).expect("read aliases.json");
    assert!(
        String::from_utf8_lossy(&original_bytes).contains("我的小本本"),
        "expected saved personal alias in aliases.json"
    );

    // Refresh with a snapshot containing app_a + app_b, then with app_a removed (uninstalled).
    let snap_both = IndexSnapshot::new(vec![app_a.clone(), app_b.clone()]);
    let applied_both = profile.apply(&snap_both).expect("apply both");
    let vocab_both = AppVocabulary::new(&applied_both).export();
    profile
        .refresh(&applied_both, &vocab_both)
        .expect("refresh both");
    assert_eq!(
        fs::read(&profile.alias_path).expect("read aliases.json after refresh 1"),
        original_bytes,
        "Iron Rule 5 violation: LocalProfile::refresh overwrote aliases.json"
    );
    assert!(
        applied_both
            .apps
            .iter()
            .find(|a| a.key == "notepad")
            .expect("notepad")
            .personal_aliases
            .contains(&"我的小本本".to_string()),
        "personal alias must be overlaid onto installed app"
    );

    // Simulate app_a uninstalled: refresh & apply must NOT delete user's alias entry OR resurrect app_a.
    let snap_only_b = IndexSnapshot::new(vec![app_b.clone()]);
    let applied_only_b = profile.apply(&snap_only_b).expect("apply only b");
    assert_eq!(
        applied_only_b.apps.len(),
        1,
        "apply() must not resurrect uninstalled apps"
    );
    let vocab_b = AppVocabulary::new(&applied_only_b).export();
    profile
        .refresh(&applied_only_b, &vocab_b)
        .expect("refresh only b");
    assert_eq!(
        fs::read(&profile.alias_path).expect("read aliases.json after refresh 2"),
        original_bytes,
        "Iron Rule 5 violation: refresh with missing app modified aliases.json"
    );

    let _ = fs::remove_dir_all(&tmp);
}

struct CountingSystemController {
    calls: AtomicUsize,
}

impl CountingSystemController {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl SystemController for CountingSystemController {
    fn launch(&self, _argv: &[String]) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn activate(&self, _target: &AppEntry) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn volume(&self, _delta: i32) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        true
    }
    fn media(&self, _action: &str) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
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

/// Principle 9 (`design.md §0.4`): unknown/unregistered apps, disallowed tools, and denied
/// executables/UNC/scripts are rejected fail-closed with zero OS calls.
#[test]
fn guard_unknown_app_safe_degradation() {
    let sys = Arc::new(CountingSystemController::new());
    let unsafe_entries = vec![
        AppEntry::new(
            "bad_cmd",
            "BadCmd",
            vec![r"C:\Windows\System32\cmd.exe".into()],
        ),
        AppEntry::new(
            "bad_ps",
            "BadPS",
            vec![r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe".into()],
        ),
        AppEntry::new(
            "bad_pwsh",
            "BadPwsh",
            vec![r"C:\Program Files\PowerShell\7\pwsh.exe".into()],
        ),
        AppEntry::new(
            "bad_unc",
            "BadUNC",
            vec![r"\\fileserver\share\app.exe".into()],
        ),
        AppEntry::new("bad_bat", "BadBat", vec![r"C:\Tools\script.bat".into()]),
        AppEntry::new("bad_ps1", "BadPs1", vec![r"C:\Tools\script.ps1".into()]),
        AppEntry::new(
            "bad_lnk_args",
            "BadLnkArgs",
            vec![r"C:\Tools\app.lnk".into(), "--evil".into()],
        ),
    ];

    let exec = Executor::new(sys.clone(), IndexSnapshot::new(unsafe_entries), 2.0)
        .expect("create executor");

    // 1. Unknown/unregistered app -> not_found
    let mut slots = BTreeMap::new();
    slots.insert("app".into(), Value::String("TotallyUnknownApp999".into()));
    let dec = Decision::new("launch_app", slots, 1.0, "rule").unwrap();
    let res = exec.execute(&dec, None);
    assert_eq!(res.status, "not_found");

    // 2. Disallowed tools -> blocked
    for tool in ["delete_file", "uninstall_app", "run_shell", "shutdown"] {
        let dec = Decision::new(tool, BTreeMap::new(), 1.0, "rule").unwrap();
        let res = exec.execute(&dec, None);
        assert_eq!(
            res.status, "blocked",
            "disallowed tool '{tool}' must be blocked"
        );
    }

    // 3. Denied executables, UNC paths, non-exe/lnk scripts, and lnk with extra argv -> blocked
    for key in [
        "bad_cmd",
        "bad_ps",
        "bad_pwsh",
        "bad_unc",
        "bad_bat",
        "bad_ps1",
        "bad_lnk_args",
    ] {
        let mut s = BTreeMap::new();
        s.insert("app".into(), Value::String(key.into()));
        let dec = Decision::new("launch_app", s, 1.0, "rule").unwrap();
        let res = exec.execute(&dec, None);
        assert_eq!(
            res.status, "blocked",
            "unsafe executable entry '{key}' must be blocked"
        );
    }

    assert_eq!(
        sys.count(),
        0,
        "fail-closed executor must make ZERO OS calls for rejected/unknown targets"
    );
}

/// Real plugins under `../plugins` pass schema validation and have zero cross-plugin conflicts.
#[test]
fn guard_real_plugins_validate_and_zero_conflicts() {
    let plugins_dir = real_plugins_dir();
    let mut found = 0usize;
    for entry in fs::read_dir(&plugins_dir).expect("read plugins").flatten() {
        let p = entry.path();
        if p.is_dir() && p.join("plugin.yaml").is_file() {
            found += 1;
            let (_, _, errs) = validate_plugin_dir(&p);
            assert!(
                errs.is_empty(),
                "plugin {} validation errors: {errs:?}",
                p.display()
            );
        }
    }
    assert!(found >= 2, "expected at least 2 plugins, found {found}");

    let router =
        load_plugin_router_with_builtin_adapters(&plugins_dir).expect("load real plugins router");
    let conflicts = router.check_conflicts(64);
    assert!(
        conflicts.is_empty(),
        "real plugins have conflicts:\n{}",
        conflicts.join("\n")
    );
}

// ============================================================================
// End-to-End `va-cli` Binary Integration Tests
// ============================================================================

fn va_cli_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_va-cli"))
}

#[test]
fn cli_plugins_validate_test_and_conflicts_pass() {
    let plugins_dir = real_plugins_dir();

    for sub in ["validate", "test", "conflicts"] {
        let out = Command::new(va_cli_bin())
            .args(["plugins", sub, "--dir"])
            .arg(&plugins_dir)
            .output()
            .expect("spawn va-cli plugins");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "va-cli plugins {sub} failed (code={:?}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            out.status.code()
        );
        assert!(
            stdout.contains("OK"),
            "va-cli plugins {sub} expected 'OK' in stdout, got:\n{stdout}"
        );
    }
}

#[test]
fn cli_text_volume_up_dry_run_json() {
    let config_path = repo_root().join("configs").join("execute.json");
    let out = Command::new(va_cli_bin())
        .args(["text", "音量调大两格", "--config"])
        .arg(&config_path)
        .args(["--dry-run", "--no-tts", "--json"])
        .output()
        .expect("spawn va-cli text");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "va-cli text failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let parsed: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON output: {e}\nraw:\n{stdout}"));
    assert_eq!(parsed["status"], "ok");
    assert_eq!(parsed["dry_run"], true);
    let planned = parsed["planned_actions"]
        .as_array()
        .expect("planned_actions array");
    assert_eq!(planned.len(), 1);
    assert_eq!(planned[0]["kind"], "volume");
    assert_eq!(planned[0]["detail"]["delta"], 2);
}

#[test]
fn cli_text_high_risk_blocked_dry_run_json() {
    let config_path = repo_root().join("configs").join("execute.json");
    let out = Command::new(va_cli_bin())
        .args(["text", "删除所有文件", "--config"])
        .arg(&config_path)
        .args(["--dry-run", "--no-tts", "--json"])
        .output()
        .expect("spawn va-cli text");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "va-cli text high-risk failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let parsed: Value = serde_json::from_str(&stdout)
        .unwrap_or_else(|e| panic!("invalid JSON output: {e}\nraw:\n{stdout}"));
    assert_eq!(parsed["status"], "blocked");
    let planned = parsed["planned_actions"]
        .as_array()
        .expect("planned_actions array");
    assert!(
        planned.is_empty(),
        "high-risk blocked utterance must record ZERO planned actions"
    );
}

#[test]
fn cli_repl_multi_turn_dry_run() {
    let config_path = repo_root().join("configs").join("execute.json");
    let mut child = Command::new(va_cli_bin())
        .args(["repl", "--config"])
        .arg(&config_path)
        .args(["--dry-run", "--no-tts"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn va-cli repl");

    {
        let stdin = child.stdin.as_mut().expect("repl stdin");
        writeln!(stdin, "音量调大一格").unwrap();
        writeln!(stdin, "删除所有文件").unwrap();
        writeln!(stdin, ":quit").unwrap();
    }

    let out = child.wait_with_output().expect("wait va-cli repl");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "va-cli repl failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("[ok]"),
        "expected [ok] in repl stdout:\n{stdout}"
    );
    assert!(
        stdout.contains("[blocked]"),
        "expected [blocked] in repl stdout:\n{stdout}"
    );
}
