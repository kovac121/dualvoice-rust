//! Rust replacement for `core/plugin_cli.py` (`validate`, `test`, `conflicts`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use va_core::contracts::{ContextSnapshot, WindowInfo};
use va_core::normalize::normalize;
use va_core::plugins::{PluginRouter, validate_plugin_dir};
use va_plugin_steam::{
    load_plugin_router_with_builtin_adapters, load_plugins_with_builtin_adapters,
};

use crate::yaml_lite::parse_yaml;

/// Locate the plugins directory when `--dir` is not explicitly provided.
pub fn resolve_plugins_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    let candidates = [PathBuf::from("plugins"), PathBuf::from("../plugins")];
    for cand in &candidates {
        if cand.is_dir() {
            return cand.clone();
        }
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        for rel in ["plugins", "../plugins", "../../plugins", "../../../plugins"] {
            let cand = parent.join(rel);
            if cand.is_dir() {
                return cand;
            }
        }
    }
    PathBuf::from("plugins")
}

/// Enumerate valid plugin subdirectories under `target` (or `[target]` if it is itself a plugin).
pub fn list_plugin_dirs(target: &Path) -> Vec<PathBuf> {
    if target.join("plugin.yaml").is_file() {
        return vec![target.to_path_buf()];
    }
    let Ok(entries) = fs::read_dir(target) else {
        return Vec::new();
    };
    let mut dirs: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let Some(name) = p.file_name().and_then(|s| s.to_str()) else {
                return false;
            };
            p.is_dir()
                && !name.starts_with('.')
                && !name.starts_with('_')
                && name != "schemas"
                && p.join("plugin.yaml").is_file()
        })
        .collect();
    dirs.sort();
    dirs
}

/// Run `va-cli plugins validate [--dir <plugins_dir>]`.
pub fn cmd_validate(dir: Option<&Path>) -> i32 {
    let target = resolve_plugins_dir(dir);
    let dirs = list_plugin_dirs(&target);
    if dirs.is_empty() {
        eprintln!("error: no plugins found under {}", target.display());
        return 1;
    }

    let mut failed = 0usize;
    for plugin_dir in &dirs {
        let name = plugin_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>");
        let (_, _, errors) = validate_plugin_dir(plugin_dir);
        if errors.is_empty() {
            println!("OK   {name}");
        } else {
            failed += 1;
            println!("FAIL {name}:");
            for err in errors {
                println!("  - {err}");
            }
        }
    }

    if failed > 0 { 1 } else { 0 }
}

/// Run `va-cli plugins conflicts [--dir <plugins_dir>]`.
pub fn cmd_conflicts(dir: Option<&Path>) -> i32 {
    let target = resolve_plugins_dir(dir);
    let router = match load_plugin_router_with_builtin_adapters(&target) {
        Ok(r) => r,
        Err(err) => {
            eprintln!(
                "error: failed to load plugins from {}: {err}",
                target.display()
            );
            return 1;
        }
    };

    let conflicts = router.check_conflicts(64);
    if conflicts.is_empty() {
        println!("OK   {} plugins checked, 0 conflicts", router.plugins.len());
        0
    } else {
        for c in &conflicts {
            println!("FAIL {c}");
        }
        println!("summary: {} conflict(s) detected", conflicts.len());
        1
    }
}

fn context_from_case(raw: Option<&Value>) -> ContextSnapshot {
    let Some(obj) = raw.and_then(Value::as_object) else {
        return ContextSnapshot::default();
    };
    let exe_name = obj
        .get("exe_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let has_exe = !exe_name.is_empty();
    let hwnd = obj
        .get("hwnd")
        .and_then(Value::as_u64)
        .unwrap_or(if has_exe { 1 } else { 0 });
    let pid = obj
        .get("pid")
        .and_then(Value::as_u64)
        .map(|v| v as u32)
        .unwrap_or(if has_exe { 1000 } else { 0 });
    let exe_path = obj
        .get("exe_path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let title = obj
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let class_name = obj
        .get("class_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_fullscreen = obj
        .get("is_fullscreen")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_elevated = obj.get("is_elevated").and_then(Value::as_bool);

    let tags: BTreeSet<String> = obj
        .get("tags")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let facts: BTreeMap<String, String> = obj
        .get("facts")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    let s = match v {
                        Value::String(s) => s.clone(),
                        Value::Null => String::new(),
                        other => other.to_string(),
                    };
                    (k.clone(), s)
                })
                .collect()
        })
        .unwrap_or_default();

    ContextSnapshot {
        window: WindowInfo {
            hwnd,
            pid,
            exe_name,
            exe_path,
            title,
            class_name,
            is_fullscreen,
            is_elevated,
        },
        tags,
        facts,
    }
}

/// Run `va-cli plugins test [--dir <plugins_dir>]`.
pub fn cmd_test(dir: Option<&Path>) -> i32 {
    let target = resolve_plugins_dir(dir);
    let dirs = list_plugin_dirs(&target);
    if dirs.is_empty() {
        eprintln!("error: no plugins found under {}", target.display());
        return 1;
    }

    let plugins_root = if target.join("plugin.yaml").is_file() {
        target.parent().unwrap_or(&target).to_path_buf()
    } else {
        target.clone()
    };

    let mut failures: Vec<String> = Vec::new();
    for pdir in &dirs {
        let name = pdir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>");
        let (_, _, errs) = validate_plugin_dir(pdir);
        for err in errs {
            failures.push(format!("{name}: {err}"));
        }
    }

    let plugins = match load_plugins_with_builtin_adapters(&plugins_root) {
        Ok(map) => map,
        Err(err) => {
            eprintln!("FAIL load plugins: {err}");
            return 1;
        }
    };
    let router = PluginRouter::new(plugins.into_values().collect());

    let mut passed = 0usize;
    for pdir in &dirs {
        let name = pdir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>");
        let tests_file = pdir.join("tests.yaml");
        if !tests_file.is_file() {
            continue;
        }
        let raw_text = match fs::read_to_string(&tests_file) {
            Ok(s) => s,
            Err(err) => {
                failures.push(format!("{name}: failed to read tests.yaml ({err})"));
                continue;
            }
        };
        let suite = match parse_yaml(&raw_text) {
            Ok(v) => v,
            Err(err) => {
                failures.push(format!("{name}: invalid tests.yaml ({err})"));
                continue;
            }
        };
        if suite.get("schema_version").and_then(Value::as_i64) != Some(1) {
            failures.push(format!("{name}: tests.yaml must have schema_version: 1"));
            continue;
        }
        let Some(cases) = suite.get("cases").and_then(Value::as_array) else {
            failures.push(format!("{name}: tests.yaml must have a cases list"));
            continue;
        };

        for (idx, case) in cases.iter().enumerate() {
            let label = case.get("name").and_then(Value::as_str).unwrap_or("");
            let case_name = format!("{name}::case[{idx}]({label})");
            let raw_utt = case.get("utterance").and_then(Value::as_str).unwrap_or("");
            let utterance = normalize(raw_utt);
            let ctx = context_from_case(case.get("context"));
            let matched = router.match_utterance(&utterance, &ctx);
            let expect = case.get("expect").and_then(Value::as_object);

            if expect
                .and_then(|e| e.get("matched"))
                .and_then(Value::as_bool)
                == Some(false)
            {
                let expect_plugin = expect.and_then(|e| e.get("plugin")).and_then(Value::as_str);
                if let Some(m) = matched
                    && expect_plugin.is_none_or(|ep| m.plugin_id == ep)
                {
                    failures.push(format!(
                        "{case_name}: expected no match for '{utterance}', got {} {:?}",
                        m.qualified_name(),
                        m.slots
                    ));
                } else {
                    passed += 1;
                }
                continue;
            }

            let Some(m) = matched else {
                failures.push(format!(
                    "{case_name}: expected match for '{utterance}', got None"
                ));
                continue;
            };

            let mut ok = true;
            if let Some(exp) = expect {
                if let Some(exp_plugin) = exp.get("plugin").and_then(Value::as_str)
                    && m.plugin_id != exp_plugin
                {
                    failures.push(format!(
                        "{case_name}: expected plugin '{exp_plugin}', got '{}'",
                        m.plugin_id
                    ));
                    ok = false;
                }
                if ok
                    && let Some(exp_action) = exp.get("action").and_then(Value::as_str)
                    && m.action_id != exp_action
                {
                    failures.push(format!(
                        "{case_name}: expected action '{exp_action}', got '{}'",
                        m.action_id
                    ));
                    ok = false;
                }
                if ok && let Some(exp_slots_obj) = exp.get("slots").and_then(Value::as_object) {
                    let exp_slots: BTreeMap<String, Value> = exp_slots_obj
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect();
                    if m.slots != exp_slots {
                        failures.push(format!(
                            "{case_name}: expected slots {exp_slots:?}, got {:?}",
                            m.slots
                        ));
                        ok = false;
                    }
                }
                if ok
                    && let Some(exp_confirm) = exp.get("confirm").and_then(Value::as_bool)
                    && m.confirm != exp_confirm
                {
                    failures.push(format!(
                        "{case_name}: expected confirm={exp_confirm}, got {}",
                        m.confirm
                    ));
                    ok = false;
                }
                if ok
                    && let Some(needle) = exp.get("confirm_prompt_contains").and_then(Value::as_str)
                    && !m.confirm_prompt.contains(needle)
                {
                    failures.push(format!(
                        "{case_name}: confirm_prompt '{}' missing '{needle}'",
                        m.confirm_prompt
                    ));
                    ok = false;
                }
            }
            if ok {
                passed += 1;
            }
        }
    }

    let conflicts = router.check_conflicts(64);
    failures.extend(conflicts);

    if failures.is_empty() {
        println!("OK   {passed} plugin test cases passed, 0 conflicts");
        0
    } else {
        for item in &failures {
            println!("FAIL {item}");
        }
        println!("summary: {passed} passed, {} failed", failures.len());
        1
    }
}
