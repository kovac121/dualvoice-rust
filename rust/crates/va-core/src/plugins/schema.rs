//! Static schema & safety validation for declarative YAML plugins
//! (100% parity with `core/plugins/schema.py` + Iron Rule 3 forbidden slots).

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use regex::Regex;
use serde_yaml_ng::{Mapping, Value as YamlValue};

use crate::contracts::is_forbidden_slot_name;

/// Normalize an allowed key name for `send_keys` / `macro` primitives (mirror of `core/windows.py::normalize_key`).
pub fn normalize_key(name: &str) -> Option<&'static str> {
    let lower = name.trim().to_lowercase();
    match lower.as_str() {
        "a" => Some("a"),
        "b" => Some("b"),
        "c" => Some("c"),
        "d" => Some("d"),
        "e" => Some("e"),
        "f" => Some("f"),
        "g" => Some("g"),
        "h" => Some("h"),
        "i" => Some("i"),
        "j" => Some("j"),
        "k" => Some("k"),
        "l" => Some("l"),
        "m" => Some("m"),
        "n" => Some("n"),
        "o" => Some("o"),
        "p" => Some("p"),
        "q" => Some("q"),
        "r" => Some("r"),
        "s" => Some("s"),
        "t" => Some("t"),
        "u" => Some("u"),
        "v" => Some("v"),
        "w" => Some("w"),
        "x" => Some("x"),
        "y" => Some("y"),
        "z" => Some("z"),
        "0" => Some("0"),
        "1" => Some("1"),
        "2" => Some("2"),
        "3" => Some("3"),
        "4" => Some("4"),
        "5" => Some("5"),
        "6" => Some("6"),
        "7" => Some("7"),
        "8" => Some("8"),
        "9" => Some("9"),
        "f1" => Some("f1"),
        "f2" => Some("f2"),
        "f3" => Some("f3"),
        "f4" => Some("f4"),
        "f5" => Some("f5"),
        "f6" => Some("f6"),
        "f7" => Some("f7"),
        "f8" => Some("f8"),
        "f9" => Some("f9"),
        "f10" => Some("f10"),
        "f11" => Some("f11"),
        "f12" => Some("f12"),
        "f13" => Some("f13"),
        "f14" => Some("f14"),
        "f15" => Some("f15"),
        "f16" => Some("f16"),
        "f17" => Some("f17"),
        "f18" => Some("f18"),
        "f19" => Some("f19"),
        "f20" => Some("f20"),
        "f21" => Some("f21"),
        "f22" => Some("f22"),
        "f23" => Some("f23"),
        "f24" => Some("f24"),
        "esc" | "escape" => Some("esc"),
        "enter" | "return" => Some("enter"),
        "tab" => Some("tab"),
        "space" => Some("space"),
        "backspace" => Some("backspace"),
        "up" => Some("up"),
        "down" => Some("down"),
        "left" => Some("left"),
        "right" => Some("right"),
        "alt" => Some("alt"),
        "ctrl" => Some("ctrl"),
        "shift" => Some("shift"),
        "home" => Some("home"),
        "end" => Some("end"),
        "pageup" => Some("pageup"),
        "pagedown" => Some("pagedown"),
        "insert" => Some("insert"),
        "delete" => Some("delete"),
        "printscreen" | "prtsc" | "snapshot" => Some("printscreen"),
        _ => None,
    }
}

fn get<'a>(map: &'a Mapping, key: &str) -> Option<&'a YamlValue> {
    map.get(YamlValue::String(key.to_string()))
}

fn is_valid_id(id: &str) -> bool {
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    first.is_ascii_lowercase()
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// Validate a plugin directory (`plugin.yaml` + `intents.yaml`).
/// Returns `(Option<plugin_yaml>, Option<intents_yaml>, errors)`.
pub fn validate_plugin_dir(
    plugin_dir: &Path,
) -> (Option<YamlValue>, Option<YamlValue>, Vec<String>) {
    let mut errors = Vec::new();
    let plugin_file = plugin_dir.join("plugin.yaml");
    let intents_file = plugin_dir.join("intents.yaml");

    if !plugin_file.is_file() {
        errors.push("missing plugin.yaml".into());
        return (None, None, errors);
    }
    if !intents_file.is_file() {
        errors.push("missing intents.yaml".into());
        return (None, None, errors);
    }

    let plugin_text = match fs::read_to_string(&plugin_file) {
        Ok(s) => s,
        Err(e) => return (None, None, vec![format!("plugin.yaml: invalid YAML ({e})")]),
    };
    let plugin_data: YamlValue = match serde_yaml_ng::from_str(&plugin_text) {
        Ok(v) => v,
        Err(e) => return (None, None, vec![format!("plugin.yaml: invalid YAML ({e})")]),
    };

    let intents_text = match fs::read_to_string(&intents_file) {
        Ok(s) => s,
        Err(e) => {
            return (
                Some(plugin_data),
                None,
                vec![format!("intents.yaml: invalid YAML ({e})")],
            );
        }
    };
    let intents_data: YamlValue = match serde_yaml_ng::from_str(&intents_text) {
        Ok(v) => v,
        Err(e) => {
            return (
                Some(plugin_data),
                None,
                vec![format!("intents.yaml: invalid YAML ({e})")],
            );
        }
    };

    validate_plugin_yaml(&plugin_data, &mut errors);
    validate_intents_yaml(&intents_data, &mut errors);
    if !errors.is_empty() {
        return (Some(plugin_data), Some(intents_data), errors);
    }

    let pmap = plugin_data.as_mapping().unwrap();
    let imap = intents_data.as_mapping().unwrap();

    let dir_name = plugin_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let plugin_id = get(pmap, "id").and_then(|v| v.as_str()).unwrap_or("");
    if plugin_id != dir_name {
        errors.push(format!(
            "plugin.yaml:id '{plugin_id}' must match directory name '{dir_name}'"
        ));
    }

    let kind = get(pmap, "kind").and_then(|v| v.as_str()).unwrap_or("");
    let adapter_name = get(pmap, "adapter").and_then(|v| v.as_str());
    if kind == "l1" && adapter_name.is_some() {
        errors.push("plugin.yaml: kind 'l1' plugins must not declare an adapter".into());
    }
    if kind == "l2" && adapter_name.is_none() {
        errors.push("plugin.yaml: kind 'l2' plugins must declare 'adapter'".into());
    }

    let actions_map = get(pmap, "actions").and_then(|v| v.as_mapping()).unwrap();
    let mut action_ids = BTreeSet::new();

    for (raw_aid, raw_spec) in actions_map {
        let Some(action_id) = raw_aid.as_str() else {
            errors.push("plugin.yaml:actions: action key must be a string".into());
            continue;
        };
        action_ids.insert(action_id.to_string());
        let Some(spec) = raw_spec.as_mapping() else {
            errors.push(format!(
                "plugin.yaml:actions.{action_id}: must be a mapping"
            ));
            continue;
        };
        let risk = get(spec, "risk").and_then(|v| v.as_str()).unwrap_or("");
        let confirm = get(spec, "confirm")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if risk == "high" && !confirm {
            errors.push(format!(
                "plugin.yaml:actions.{action_id}: high-risk actions must set confirm: true"
            ));
        }
        let confirm_prompt = get(spec, "confirm_prompt")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if confirm && confirm_prompt.is_empty() {
            errors.push(format!(
                "plugin.yaml:actions.{action_id}: confirm: true requires confirm_prompt"
            ));
        }

        if let Some(slots_map) = get(spec, "slots").and_then(|v| v.as_mapping()) {
            for (raw_sname, raw_sspec) in slots_map {
                let Some(slot_name) = raw_sname.as_str() else {
                    continue;
                };
                if is_forbidden_slot_name(slot_name) {
                    errors.push(format!(
                        "plugin.yaml:actions.{action_id}.slots.{slot_name}: execution field names (cmd/path/url/id) are forbidden in semantic slots"
                    ));
                }
                if let Some(sspec) = raw_sspec.as_mapping() {
                    let stype = get(sspec, "type").and_then(|v| v.as_str()).unwrap_or("");
                    if stype == "int_range" {
                        let min = get(sspec, "min").and_then(|v| v.as_i64());
                        let max = get(sspec, "max").and_then(|v| v.as_i64());
                        if min.is_none() || max.is_none() || min.unwrap() > max.unwrap() {
                            errors.push(format!(
                                "plugin.yaml:actions.{action_id}.slots.{slot_name}: invalid int_range"
                            ));
                        }
                    } else if stype == "enum" {
                        let vals = get(sspec, "values").and_then(|v| v.as_sequence());
                        if vals.is_none_or(|v| v.is_empty()) {
                            errors.push(format!(
                                "plugin.yaml:actions.{action_id}.slots.{slot_name}: enum requires values"
                            ));
                        }
                    }
                }
            }
        }

        let primitive = get(spec, "primitive").and_then(|v| v.as_mapping());
        if kind == "l1" && primitive.is_none() {
            errors.push(format!(
                "plugin.yaml:actions.{action_id}: kind 'l1' action must define a safe primitive"
            ));
        }
        if let Some(prim) = primitive {
            validate_primitive(action_id, prim, risk, confirm, &mut errors);
        }
    }

    if let Some(lists_map) = get(imap, "lists").and_then(|v| v.as_mapping()) {
        for raw_sname in lists_map.keys() {
            if let Some(slot_name) = raw_sname.as_str()
                && is_forbidden_slot_name(slot_name)
            {
                errors.push(format!(
                    "intents.yaml:lists.{slot_name}: execution field names are forbidden"
                ));
            }
        }
    }

    if let Some(intents_seq) = get(imap, "intents").and_then(|v| v.as_sequence()) {
        for (idx, raw_entry) in intents_seq.iter().enumerate() {
            let Some(entry) = raw_entry.as_mapping() else {
                continue;
            };
            let action_id = get(entry, "action").and_then(|v| v.as_str()).unwrap_or("");
            if !action_ids.contains(action_id) {
                errors.push(format!(
                    "intents.yaml:intents[{idx}]: unknown action '{action_id}'"
                ));
            }
            if let Some(when_map) = get(entry, "when").and_then(|v| v.as_mapping())
                && let Some(pattern) = get(when_map, "title_regex").and_then(|v| v.as_str())
                && let Err(exc) = Regex::new(pattern)
            {
                errors.push(format!(
                    "intents.yaml:intents[{idx}].when.title_regex: invalid regex ({exc})"
                ));
            }
            if let Some(fixed_slots) = get(entry, "slots").and_then(|v| v.as_mapping()) {
                for raw_key in fixed_slots.keys() {
                    if let Some(slot_key) = raw_key.as_str()
                        && is_forbidden_slot_name(slot_key)
                    {
                        errors.push(format!(
                            "intents.yaml:intents[{idx}].slots.{slot_key}: execution field names are forbidden"
                        ));
                    }
                }
            }
        }
    }

    (Some(plugin_data), Some(intents_data), errors)
}

fn validate_plugin_yaml(data: &YamlValue, errors: &mut Vec<String>) {
    let Some(map) = data.as_mapping() else {
        errors.push("plugin.yaml:<root>: must be a mapping".into());
        return;
    };
    if get(map, "schema_version").and_then(|v| v.as_i64()) != Some(1) {
        errors.push("plugin.yaml:schema_version: must be 1".into());
    }
    match get(map, "id").and_then(|v| v.as_str()) {
        Some(id) if is_valid_id(id) => {}
        _ => errors.push("plugin.yaml:id: must be a lowercase identifier".into()),
    }
    match get(map, "name").and_then(|v| v.as_str()) {
        Some(name) if !name.trim().is_empty() => {}
        _ => errors.push("plugin.yaml:name: must be a nonempty string".into()),
    }
    match get(map, "kind").and_then(|v| v.as_str()) {
        Some("l1" | "l2") => {}
        _ => errors.push("plugin.yaml:kind: must be 'l1' or 'l2'".into()),
    }
    match get(map, "actions").and_then(|v| v.as_mapping()) {
        Some(actions) if !actions.is_empty() => {
            for (k, v) in actions {
                let aid = k.as_str().unwrap_or("<invalid>");
                let Some(amap) = v.as_mapping() else {
                    errors.push(format!("plugin.yaml:actions.{aid}: must be a mapping"));
                    continue;
                };
                match get(amap, "risk").and_then(|r| r.as_str()) {
                    Some("low" | "medium" | "high") => {}
                    _ => errors.push(format!(
                        "plugin.yaml:actions.{aid}.risk: must be low, medium, or high"
                    )),
                }
            }
        }
        _ => errors.push("plugin.yaml:actions: must be a nonempty mapping".into()),
    }
}

fn validate_intents_yaml(data: &YamlValue, errors: &mut Vec<String>) {
    let Some(map) = data.as_mapping() else {
        errors.push("intents.yaml:<root>: must be a mapping".into());
        return;
    };
    if get(map, "schema_version").and_then(|v| v.as_i64()) != Some(1) {
        errors.push("intents.yaml:schema_version: must be 1".into());
    }
    match get(map, "intents").and_then(|v| v.as_sequence()) {
        Some(seq) if !seq.is_empty() => {
            for (idx, item) in seq.iter().enumerate() {
                let Some(entry) = item.as_mapping() else {
                    errors.push(format!("intents.yaml:intents[{idx}]: must be a mapping"));
                    continue;
                };
                if get(entry, "action")
                    .and_then(|v| v.as_str())
                    .is_none_or(|s| s.trim().is_empty())
                {
                    errors.push(format!("intents.yaml:intents[{idx}].action: required"));
                }
                match get(entry, "sentences").and_then(|v| v.as_sequence()) {
                    Some(sents) if !sents.is_empty() => {
                        for (sidx, s) in sents.iter().enumerate() {
                            if s.as_str().is_none_or(|t| t.trim().is_empty()) {
                                errors.push(format!(
                                    "intents.yaml:intents[{idx}].sentences[{sidx}]: must be nonempty string"
                                ));
                            }
                        }
                    }
                    _ => errors.push(format!(
                        "intents.yaml:intents[{idx}].sentences: must be nonempty list"
                    )),
                }
            }
        }
        _ => errors.push("intents.yaml:intents: must be a nonempty list".into()),
    }
}

fn validate_primitive(
    action_id: &str,
    primitive: &Mapping,
    risk: &str,
    confirm: bool,
    errors: &mut Vec<String>,
) {
    let kinds: Vec<&str> = ["core_tool", "send_keys", "close_foreground_window", "macro"]
        .into_iter()
        .filter(|k| get(primitive, k).is_some())
        .collect();
    if kinds.len() != 1 {
        errors.push(format!(
            "plugin.yaml:actions.{action_id}.primitive: must specify exactly one of core_tool, send_keys, close_foreground_window, or macro"
        ));
        return;
    }
    if let Some(keys) = get(primitive, "send_keys").and_then(|v| v.as_sequence()) {
        for key_val in keys {
            let key = key_val.as_str().unwrap_or("");
            if normalize_key(key).is_none() {
                errors.push(format!(
                    "plugin.yaml:actions.{action_id}.primitive.send_keys: disallowed key '{key}'"
                ));
            }
        }
    }
    if let Some(steps) = get(primitive, "macro").and_then(|v| v.as_sequence()) {
        for (step_idx, step_val) in steps.iter().enumerate() {
            if let Some(step_map) = step_val.as_mapping()
                && let Some(keys) = get(step_map, "send_keys").and_then(|v| v.as_sequence())
            {
                for key_val in keys {
                    let key = key_val.as_str().unwrap_or("");
                    if normalize_key(key).is_none() {
                        errors.push(format!(
                            "plugin.yaml:actions.{action_id}.primitive.macro[{step_idx}]: disallowed key '{key}'"
                        ));
                    }
                }
            }
        }
    }
    if get(primitive, "close_foreground_window")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        && (risk != "high" || !confirm)
    {
        errors.push(format!(
            "plugin.yaml:actions.{action_id}: close_foreground_window requires risk: high and confirm: true"
        ));
    }
}
