//! 100% golden parity tests against M0 Python fixtures in `../corpus/rust_parity/`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use va_core::app_names::{
    AppVocabulary, app_query, immediate_app, name_key, rapidfuzz_ratio, retrieve,
};
use va_core::contracts::{
    ActionResult, AppEntry, ContextSnapshot, IndexSnapshot, PluginAdapter, SystemController,
    WindowInfo,
};
use va_core::normalize::{
    is_cancel_utterance, is_confirm_utterance, normalize, normalize_with_aliases,
    strip_reply_fillers,
};
use va_core::pinyin::{is_cjk, lazy_pinyin};
use va_core::plugins::{
    PluginRouter, WhenCondition, load_plugin, load_plugin_with_adapter, validate_plugin_dir,
};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .expect("repo root")
}

fn read_parity_json(name: &str) -> Value {
    let path = repo_root().join("corpus/rust_parity").join(name);
    let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

#[test]
fn parity_normalize_all_cases() {
    let data = read_parity_json("normalize.json");

    let cases = data["normalize_cases"].as_array().unwrap();
    assert!(!cases.is_empty());
    for case in cases {
        let input = case["input"].as_str().unwrap();
        let expected = case["expected"].as_str().unwrap();
        let actual = normalize(input);
        assert_eq!(actual, expected, "normalize({input:?}) mismatch");
        assert_eq!(
            normalize(&actual),
            expected,
            "normalize idempotency failed for {input:?}"
        );
    }

    for case in data["alias_cases"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let expected = case["expected"].as_str().unwrap();
        let aliases: BTreeMap<String, String> =
            serde_json::from_value(case["aliases"].clone()).unwrap();
        let actual = normalize_with_aliases(input, &aliases)
            .unwrap_or_else(|e| panic!("unexpected error for {input:?}: {e}"));
        assert_eq!(actual, expected, "normalize_with_aliases({input:?})");
    }

    for case in data["alias_error_cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let input = case["input"].as_str().unwrap();
        let aliases: BTreeMap<String, String> =
            serde_json::from_value(case["aliases"].clone()).unwrap();
        assert!(
            normalize_with_aliases(input, &aliases).is_err(),
            "expected error for alias error case {name}"
        );
    }

    for case in data["reply_cases"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        assert_eq!(
            strip_reply_fillers(input),
            case["stripped"].as_str().unwrap(),
            "strip_reply_fillers({input:?})"
        );
        assert_eq!(
            is_confirm_utterance(input),
            case["is_confirm"].as_bool().unwrap(),
            "is_confirm_utterance({input:?})"
        );
        assert_eq!(
            is_cancel_utterance(input),
            case["is_cancel"].as_bool().unwrap(),
            "is_cancel_utterance({input:?})"
        );
    }
}

#[test]
fn parity_pinyin_and_app_names_all_cases() {
    let data = read_parity_json("pinyin_app_names.json");

    for case in data["lazy_pinyin_cases"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let expected: Vec<String> = serde_json::from_value(case["expected"].clone()).unwrap();
        assert_eq!(lazy_pinyin(input), expected, "lazy_pinyin({input:?})");
    }

    for case in data["name_key_cases"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let expected = case["expected"].as_str().unwrap();
        assert_eq!(name_key(input), expected, "name_key({input:?})");
    }

    for case in data["immediate_app_cases"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let expected: Option<(String, String)> = case["expected"].as_array().map(|arr| {
            (
                arr[0].as_str().unwrap().to_string(),
                arr[1].as_str().unwrap().to_string(),
            )
        });
        assert_eq!(immediate_app(input), expected, "immediate_app({input:?})");
    }

    let catalog: Vec<AppEntry> = serde_json::from_value(data["catalog"].clone()).unwrap();
    let snapshot = IndexSnapshot::new(catalog);
    let vocab = AppVocabulary::new(&snapshot);

    for case in data["lookup_cases"].as_array().unwrap() {
        let query = case["query"].as_str().unwrap();
        let limit = case["limit"].as_u64().unwrap() as usize;
        let expected = case["matches"].as_array().unwrap();
        let actual = vocab.lookup(query, limit);
        assert_eq!(
            actual.len(),
            expected.len(),
            "lookup({query:?}) count mismatch: actual={actual:?} expected={expected:?}"
        );
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert_eq!(
                a.identity,
                e["identity"].as_str().unwrap(),
                "query={query:?} identity"
            );
            assert_eq!(a.key, e["key"].as_str().unwrap(), "query={query:?} key");
            assert_eq!(a.name, e["name"].as_str().unwrap(), "query={query:?} name");
            assert_eq!(
                a.exact,
                e["exact"].as_bool().unwrap(),
                "query={query:?} exact"
            );
            assert_eq!(
                a.matched,
                e["matched"].as_str().unwrap(),
                "query={query:?} matched"
            );
            assert_eq!(
                a.basis,
                e["basis"].as_str().unwrap(),
                "query={query:?} basis"
            );
            assert_eq!(
                a.source,
                e["source"].as_str().unwrap(),
                "query={query:?} source"
            );
            let exp_score = e["score"].as_f64().unwrap();
            assert!(
                (a.score - exp_score).abs() < 1e-6,
                "query={query:?} score mismatch: actual={} expected={}",
                a.score,
                exp_score
            );
        }
    }

    for case in data["retrieve_cases"].as_array().unwrap() {
        let query = case["query"].as_str().unwrap();
        let limit = case["limit"].as_u64().unwrap() as usize;
        let expected = case["candidates"].as_array().unwrap();
        let actual = retrieve(query, &snapshot, limit).unwrap();
        assert_eq!(
            actual.len(),
            expected.len(),
            "retrieve({query:?}) count mismatch"
        );
        for (a, e) in actual.iter().zip(expected.iter()) {
            assert_eq!(a.key, e["key"].as_str().unwrap(), "retrieve({query:?}) key");
            assert_eq!(
                a.name,
                e["name"].as_str().unwrap(),
                "retrieve({query:?}) name"
            );
            assert_eq!(
                a.source,
                e["source"].as_str().unwrap(),
                "retrieve({query:?}) source"
            );
            assert_eq!(
                a.exact,
                e["exact"].as_bool().unwrap(),
                "retrieve({query:?}) exact"
            );
            let exp_score = e["score"].as_f64().unwrap();
            assert!(
                (a.score - exp_score).abs() < 1e-6,
                "retrieve({query:?}) score mismatch: actual={} expected={}",
                a.score,
                exp_score
            );
        }
    }

    for case in data["app_query_cases"].as_array().unwrap() {
        let input = case["input"].as_str().unwrap();
        let expected = case["expected"].as_str().unwrap();
        assert_eq!(app_query(input), expected, "app_query({input:?})");
    }
}

/// Thin mirror of `plugins/steam/adapter.py::Adapter.accept_match` for routing parity.
struct SteamAcceptAdapter;

impl PluginAdapter for SteamAcceptAdapter {
    fn accept_match(
        &self,
        action_id: &str,
        slots: &BTreeMap<String, Value>,
        context: &ContextSnapshot,
    ) -> bool {
        if action_id != "close_game" {
            return true;
        }
        let Some(query) = slots
            .get("game")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return true;
        };
        let mut candidates = Vec::new();
        if let Some(aliases) = context.facts.get("steam.running_game_aliases") {
            for part in aliases.split('|') {
                if !part.trim().is_empty() {
                    candidates.push(part.trim().to_string());
                }
            }
        }
        if let Some(running) = context.facts.get("steam.running_game")
            && !running.trim().is_empty()
        {
            candidates.push(running.trim().to_string());
        }
        if candidates.is_empty() {
            return false;
        }
        let q = name_key(query);
        if q.is_empty() {
            return false;
        }
        let q_len = q.chars().count();
        let q_cjk = q.chars().any(is_cjk);
        let q_py = if q_cjk {
            lazy_pinyin(&q).concat().to_lowercase()
        } else {
            String::new()
        };
        for cand in candidates {
            let c = name_key(&cand);
            if c.is_empty() {
                continue;
            }
            if q == c || (q_len >= 2 && (c.contains(&q) || q.contains(&c))) {
                return true;
            }
            if rapidfuzz_ratio(&q, &c) >= 65.0 {
                return true;
            }
            if q_cjk && q_len >= 2 && c.chars().any(is_cjk) {
                let c_py = lazy_pinyin(&c).concat().to_lowercase();
                if rapidfuzz_ratio(&q_py, &c_py) >= 80.0 {
                    return true;
                }
            }
        }
        false
    }

    fn execute(
        &self,
        _action: &str,
        _slots: &BTreeMap<String, Value>,
        _context: &ContextSnapshot,
        _os_api: &dyn SystemController,
    ) -> ActionResult {
        ActionResult::new("ok", "stub", Some(true))
    }
}

fn make_context(raw: &Value) -> ContextSnapshot {
    let empty = serde_json::Map::new();
    let obj = raw.as_object().unwrap_or(&empty);
    let window = WindowInfo {
        hwnd: obj.get("hwnd").and_then(|v| v.as_u64()).unwrap_or(0),
        pid: obj.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        exe_name: obj
            .get("exe_name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        exe_path: obj
            .get("exe_path")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        title: obj
            .get("title")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        class_name: String::new(),
        is_fullscreen: obj
            .get("is_fullscreen")
            .and_then(|v| v.as_bool())
            .unwrap_or(false),
        is_elevated: None,
    };
    let tags: BTreeSet<String> = obj
        .get("tags")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let facts: BTreeMap<String, String> = obj
        .get("facts")
        .and_then(|v| v.as_object())
        .map(|map| {
            map.iter()
                .map(|(k, v)| {
                    let s = v
                        .as_str()
                        .map(String::from)
                        .unwrap_or_else(|| v.to_string());
                    (k.clone(), s)
                })
                .collect()
        })
        .unwrap_or_default();
    ContextSnapshot {
        window,
        tags,
        facts,
    }
}

#[test]
fn parity_plugins_routing_and_conflicts() {
    let data = read_parity_json("plugins_routing.json");
    let plugins_root = repo_root().join("plugins");

    // 1. Builtin plugin schema validation
    for pname in ["core_system", "steam"] {
        let (_, _, errs) = validate_plugin_dir(&plugins_root.join(pname));
        assert!(
            errs.is_empty(),
            "builtin plugin {pname} validation errors: {errs:?}"
        );
    }

    // 2. WhenCondition specificity, matches, compatibility
    let sample_contexts: BTreeMap<String, ContextSnapshot> = data["sample_contexts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|sc| {
            (
                sc["name"].as_str().unwrap().to_string(),
                make_context(&sc["context"]),
            )
        })
        .collect();

    let when_cases = data["when_cases"].as_array().unwrap();
    let compiled_whens: Vec<(String, WhenCondition, &Value)> = when_cases
        .iter()
        .map(|wc| {
            (
                wc["name"].as_str().unwrap().to_string(),
                WhenCondition::from_json(Some(&wc["when"])).unwrap(),
                wc,
            )
        })
        .collect();

    for (name, cond, wc) in &compiled_whens {
        assert_eq!(
            cond.specificity(),
            wc["specificity"].as_i64().unwrap() as i32,
            "when {name} specificity"
        );
        for (ctx_name, expected_match) in wc["matches"].as_object().unwrap() {
            assert_eq!(
                cond.matches(&sample_contexts[ctx_name]),
                expected_match.as_bool().unwrap(),
                "when {name} matches({ctx_name})"
            );
        }
        for (other_name, other_cond, _) in &compiled_whens {
            let expected_compat = wc["compatible_with"][other_name].as_bool().unwrap();
            assert_eq!(
                cond.compatible_with(other_cond),
                expected_compat,
                "when {name} compatible_with({other_name})"
            );
        }
    }

    // 3. Routing parity across core_system + steam
    let core_plugin = load_plugin(&plugins_root.join("core_system")).unwrap();
    let steam_plugin = load_plugin_with_adapter(
        &plugins_root.join("steam"),
        Some(Arc::new(SteamAcceptAdapter)),
    )
    .unwrap();
    let router = PluginRouter::new(vec![core_plugin, steam_plugin]);

    for case in data["routing_cases"].as_array().unwrap() {
        let cname = case["name"].as_str().unwrap();
        let utterance = case["utterance"].as_str().unwrap();
        let ctx = make_context(&case["context"]);
        let expected = &case["expected"];
        let actual = router.match_utterance(utterance, &ctx);

        let expect_matched = expected["matched"].as_bool().unwrap();
        assert_eq!(
            actual.is_some(),
            expect_matched,
            "routing case {cname} ({utterance:?}) matched mismatch: actual={actual:?}"
        );
        if let Some(m) = actual {
            assert_eq!(
                m.plugin_id,
                expected["plugin_id"].as_str().unwrap(),
                "{cname} plugin_id"
            );
            assert_eq!(
                m.action_id,
                expected["action_id"].as_str().unwrap(),
                "{cname} action_id"
            );
            assert_eq!(
                m.specificity,
                expected["specificity"].as_i64().unwrap() as i32,
                "{cname} specificity"
            );
            assert_eq!(
                m.has_wildcard,
                expected["has_wildcard"].as_bool().unwrap(),
                "{cname} has_wildcard"
            );
            assert_eq!(
                m.confirm,
                expected["confirm"].as_bool().unwrap(),
                "{cname} confirm"
            );
            assert_eq!(
                m.confirm_prompt,
                expected["confirm_prompt"].as_str().unwrap(),
                "{cname} confirm_prompt"
            );
            assert_eq!(
                m.receipt,
                expected["receipt"].as_str().unwrap(),
                "{cname} receipt"
            );
            assert_eq!(m.risk, expected["risk"].as_str().unwrap(), "{cname} risk");

            let exp_slots: BTreeMap<String, Value> =
                serde_json::from_value(expected["slots"].clone()).unwrap();
            assert_eq!(m.slots, exp_slots, "{cname} slots");

            let exp_prim: Option<Value> = if expected["primitive"].is_null() {
                None
            } else {
                Some(expected["primitive"].clone())
            };
            assert_eq!(m.primitive, exp_prim, "{cname} primitive");
        }
    }

    // 4. Builtin plugins must have zero conflicts
    let builtin_conflicts = router.check_conflicts(30);
    assert!(
        builtin_conflicts.is_empty(),
        "unexpected builtin plugin conflicts: {builtin_conflicts:?}"
    );
}
