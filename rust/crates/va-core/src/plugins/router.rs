//! Window-aware deterministic YAML intent loader, router, and conflict checker
//! (100% parity with `core/plugins/loader.py`, `core/plugins/router.py`, and `core/plugins/executor.py::core_decision_for`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use serde_yaml_ng::{Mapping, Value as YamlValue};

use crate::contracts::{ContextSnapshot, CoreError, Decision, PluginAdapter, SystemController};
use crate::plugins::hassil::{CompiledIntentSet, ListValueItem, SlotList, parse_expression};
use crate::plugins::schema::validate_plugin_dir;

#[derive(Debug, Clone, Default)]
pub struct WhenCondition {
    pub tags_all: BTreeSet<String>,
    pub tags_any: BTreeSet<String>,
    pub tags_none: BTreeSet<String>,
    pub exe_in: BTreeSet<String>,
    pub title_regex: Option<String>,
    compiled_title_regex: Option<Regex>,
    pub fullscreen: Option<bool>,
}

impl WhenCondition {
    pub fn from_json(data: Option<&JsonValue>) -> Result<Self, CoreError> {
        let Some(obj) = data.and_then(|v| v.as_object()) else {
            return Ok(Self::default());
        };
        if obj.get("global").and_then(|v| v.as_bool()).unwrap_or(false) {
            return Ok(Self::default());
        }
        let read_set = |key: &str, lowercase: bool| -> BTreeSet<String> {
            obj.get(key)
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| item.as_str())
                        .map(|s| {
                            if lowercase {
                                s.to_lowercase()
                            } else {
                                s.to_string()
                            }
                        })
                        .collect()
                })
                .unwrap_or_default()
        };
        let title_regex = obj
            .get("title_regex")
            .and_then(|v| v.as_str())
            .map(String::from);
        let compiled_title_regex = match &title_regex {
            Some(pat) => Some(Regex::new(pat).map_err(|e| CoreError::Parse(e.to_string()))?),
            None => None,
        };
        Ok(Self {
            tags_all: read_set("tags_all", false),
            tags_any: read_set("tags_any", false),
            tags_none: read_set("tags_none", false),
            exe_in: read_set("exe_in", true),
            title_regex,
            compiled_title_regex,
            fullscreen: obj.get("fullscreen").and_then(|v| v.as_bool()),
        })
    }

    pub fn from_yaml(data: Option<&YamlValue>) -> Result<Self, CoreError> {
        let Some(val) = data else {
            return Ok(Self::default());
        };
        let json: JsonValue =
            serde_json::to_value(val).map_err(|e| CoreError::Parse(e.to_string()))?;
        Self::from_json(Some(&json))
    }

    pub fn specificity(&self) -> i32 {
        let mut score = 30 * (self.tags_all.len() as i32);
        if !self.tags_any.is_empty() {
            score += 20;
        }
        if !self.exe_in.is_empty() {
            score += 25;
        }
        if self.title_regex.is_some() {
            score += 20;
        }
        if self.fullscreen.is_some() {
            score += 10;
        }
        if !self.tags_none.is_empty() && score == 0 {
            score += 5;
        }
        score
    }

    pub fn matches(&self, context: &ContextSnapshot) -> bool {
        if !self.tags_all.is_empty() && !self.tags_all.is_subset(&context.tags) {
            return false;
        }
        if !self.tags_any.is_empty() && self.tags_any.is_disjoint(&context.tags) {
            return false;
        }
        if !self.tags_none.is_empty() && !self.tags_none.is_disjoint(&context.tags) {
            return false;
        }
        if !self.exe_in.is_empty()
            && !self
                .exe_in
                .contains(&context.window.exe_name.to_lowercase())
        {
            return false;
        }
        if let Some(re) = &self.compiled_title_regex
            && !re.is_match(&context.window.title)
        {
            return false;
        }
        if let Some(fs) = self.fullscreen
            && context.window.is_fullscreen != fs
        {
            return false;
        }
        true
    }

    pub fn compatible_with(&self, other: &WhenCondition) -> bool {
        if !self.tags_all.is_disjoint(&other.tags_none)
            || !other.tags_all.is_disjoint(&self.tags_none)
        {
            return false;
        }
        if !self.exe_in.is_empty()
            && !other.exe_in.is_empty()
            && self.exe_in.is_disjoint(&other.exe_in)
        {
            return false;
        }
        if let (Some(a), Some(b)) = (self.fullscreen, other.fullscreen)
            && a != b
        {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionSpec {
    pub plugin_id: String,
    pub action_id: String,
    pub risk: String,
    pub confirm: bool,
    pub confirm_prompt: String,
    pub receipt: String,
    pub slots: BTreeMap<String, JsonValue>,
    pub primitive: Option<JsonValue>,
    pub description: String,
}

impl ActionSpec {
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.plugin_id, self.action_id)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginMatch {
    pub plugin_id: String,
    pub action_id: String,
    pub slots: BTreeMap<String, JsonValue>,
    pub specificity: i32,
    pub has_wildcard: bool,
    pub confirm: bool,
    pub confirm_prompt: String,
    pub receipt: String,
    pub risk: String,
    pub primitive: Option<JsonValue>,
}

impl PluginMatch {
    pub fn qualified_name(&self) -> String {
        format!("{}.{}", self.plugin_id, self.action_id)
    }
}

#[derive(Debug, Clone)]
pub struct CompiledIntentRule {
    pub plugin_id: String,
    pub index: usize,
    pub action: ActionSpec,
    pub when: WhenCondition,
    pub fixed_slots: BTreeMap<String, JsonValue>,
    pub sentences: Vec<String>,
    pub has_wildcard: bool,
    pub intents: CompiledIntentSet,
}

#[derive(Clone)]
pub struct LoadedPlugin {
    pub plugin_id: String,
    pub name: String,
    pub kind: String,
    pub path: PathBuf,
    pub config: BTreeMap<String, JsonValue>,
    pub actions: BTreeMap<String, ActionSpec>,
    pub rules: Vec<CompiledIntentRule>,
    pub adapter: Option<Arc<dyn PluginAdapter>>,
}

fn template_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{(fact:)?([a-zA-Z0-9_.\-]+)\}").unwrap())
}

fn slot_ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\{([a-z][a-z0-9_]*)\}").unwrap())
}

pub fn render_template(
    template: &str,
    slots: &BTreeMap<String, JsonValue>,
    context: &ContextSnapshot,
) -> String {
    if template.is_empty() {
        return String::new();
    }
    template_ref_re()
        .replace_all(template, |caps: &regex::Captures<'_>| {
            let is_fact = caps.get(1).is_some();
            let key = &caps[2];
            if is_fact {
                context.facts.get(key).cloned().unwrap_or_default()
            } else {
                match slots.get(key) {
                    Some(JsonValue::String(s)) => s.clone(),
                    Some(JsonValue::Null) | None => String::new(),
                    Some(other) => other.to_string(),
                }
            }
        })
        .into_owned()
}

fn coerce_slot(value: &JsonValue, spec: Option<&JsonValue>) -> Option<JsonValue> {
    let coerced_val = if let Some(f) = value.as_f64() {
        if f.fract() == 0.0 && value.is_f64() {
            JsonValue::from(f as i64)
        } else {
            value.clone()
        }
    } else {
        value.clone()
    };

    let Some(spec_obj) = spec.and_then(|s| s.as_object()) else {
        return Some(coerced_val);
    };
    let stype = spec_obj
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("text");
    match stype {
        "int_range" => {
            let num = if let Some(n) = coerced_val.as_i64() {
                n
            } else {
                coerced_val.as_str()?.trim().parse::<i64>().ok()?
            };
            let min = spec_obj.get("min")?.as_i64()?;
            let max = spec_obj.get("max")?.as_i64()?;
            if (min..=max).contains(&num) {
                Some(JsonValue::from(num))
            } else {
                None
            }
        }
        "enum" => {
            let s = coerced_val.as_str()?;
            let allowed = spec_obj.get("values")?.as_array()?;
            if allowed.iter().any(|v| v.as_str() == Some(s)) {
                Some(JsonValue::String(s.to_string()))
            } else {
                None
            }
        }
        "text" => {
            let s = coerced_val.as_str()?.trim();
            if s.is_empty() {
                None
            } else {
                Some(JsonValue::String(s.to_string()))
            }
        }
        _ => None,
    }
}

fn yaml_get<'a>(map: &'a Mapping, key: &str) -> Option<&'a YamlValue> {
    map.get(YamlValue::String(key.to_string()))
}

fn build_hassil_lists(
    action: &ActionSpec,
    declared_lists: &BTreeMap<String, JsonValue>,
    sentences: &[String],
) -> Result<(BTreeMap<String, SlotList>, bool), CoreError> {
    let mut raw_lists = declared_lists.clone();
    let mut referenced = BTreeSet::new();
    for sentence in sentences {
        for cap in slot_ref_re().captures_iter(sentence) {
            referenced.insert(cap[1].to_string());
        }
    }

    for name in &referenced {
        if !raw_lists.contains_key(name) {
            let default_spec = serde_json::json!({"type": "text"});
            let slot_spec = action.slots.get(name).unwrap_or(&default_spec);
            let stype = slot_spec
                .get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("text");
            let generated = match stype {
                "int_range" => {
                    let min = slot_spec.get("min").and_then(|v| v.as_i64()).unwrap_or(0);
                    let max = slot_spec.get("max").and_then(|v| v.as_i64()).unwrap_or(0);
                    serde_json::json!({"range": {"from": min, "to": max}})
                }
                "enum" => {
                    let vals = slot_spec
                        .get("values")
                        .cloned()
                        .unwrap_or_else(|| JsonValue::Array(Vec::new()));
                    serde_json::json!({"values": vals})
                }
                _ => serde_json::json!({"wildcard": true}),
            };
            raw_lists.insert(name.clone(), generated);
        }
    }

    let mut compiled = BTreeMap::new();
    let mut has_wildcard = false;

    for (name, def) in raw_lists {
        let Some(obj) = def.as_object() else {
            continue;
        };
        if obj
            .get("wildcard")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            if referenced.contains(&name) {
                has_wildcard = true;
            }
            compiled.insert(name, SlotList::Wildcard);
        } else if let Some(range) = obj.get("range").and_then(|v| v.as_object()) {
            let from = range.get("from").and_then(|v| v.as_i64()).unwrap_or(0);
            let to = range.get("to").and_then(|v| v.as_i64()).unwrap_or(0);
            compiled.insert(name, SlotList::Range { from, to });
        } else if let Some(values) = obj.get("values").and_then(|v| v.as_array()) {
            let mut items = Vec::with_capacity(values.len());
            for entry in values {
                if let Some(s) = entry.as_str() {
                    items.push(ListValueItem {
                        pattern: parse_expression(s)?,
                        out: JsonValue::String(s.to_string()),
                    });
                } else if let Some(pair) = entry.as_object()
                    && let Some(pat_str) = pair.get("in").and_then(|v| v.as_str())
                {
                    let out_val = pair
                        .get("out")
                        .cloned()
                        .unwrap_or_else(|| JsonValue::String(pat_str.to_string()));
                    items.push(ListValueItem {
                        pattern: parse_expression(pat_str)?,
                        out: out_val,
                    });
                }
            }
            compiled.insert(name, SlotList::Values(items));
        }
    }
    Ok((compiled, has_wildcard))
}

/// Load a declarative plugin directory with an optional built-in Rust L2 adapter.
pub fn load_plugin_with_adapter(
    plugin_dir: &Path,
    adapter: Option<Arc<dyn PluginAdapter>>,
) -> Result<LoadedPlugin, CoreError> {
    let (plugin_val, intents_val, errors) = validate_plugin_dir(plugin_dir);
    if !errors.is_empty() || plugin_val.is_none() || intents_val.is_none() {
        let dir_name = plugin_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("<unknown>");
        return Err(CoreError::Validation(format!(
            "invalid plugin {dir_name}: {}",
            errors.join("; ")
        )));
    }

    let pmap = plugin_val.as_ref().unwrap().as_mapping().unwrap();
    let imap = intents_val.as_ref().unwrap().as_mapping().unwrap();

    let plugin_id = yaml_get(pmap, "id").unwrap().as_str().unwrap().to_string();
    let name = yaml_get(pmap, "name")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();
    let kind = yaml_get(pmap, "kind")
        .unwrap()
        .as_str()
        .unwrap()
        .to_string();

    let config: BTreeMap<String, JsonValue> = yaml_get(pmap, "config")
        .and_then(|v| serde_json::to_value(v).ok())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    let mut actions = BTreeMap::new();
    for (raw_aid, raw_spec) in yaml_get(pmap, "actions").unwrap().as_mapping().unwrap() {
        let action_id = raw_aid.as_str().unwrap().to_string();
        let smap = raw_spec.as_mapping().unwrap();
        let slots: BTreeMap<String, JsonValue> = yaml_get(smap, "slots")
            .and_then(|v| serde_json::to_value(v).ok())
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();
        let primitive: Option<JsonValue> =
            yaml_get(smap, "primitive").and_then(|v| serde_json::to_value(v).ok());
        actions.insert(
            action_id.clone(),
            ActionSpec {
                plugin_id: plugin_id.clone(),
                action_id,
                risk: yaml_get(smap, "risk")
                    .and_then(|v| v.as_str())
                    .unwrap_or("low")
                    .to_string(),
                confirm: yaml_get(smap, "confirm")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false),
                confirm_prompt: yaml_get(smap, "confirm_prompt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                receipt: yaml_get(smap, "receipt")
                    .and_then(|v| v.as_str())
                    .unwrap_or("操作已完成")
                    .to_string(),
                slots,
                primitive,
                description: yaml_get(smap, "description")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
            },
        );
    }

    let mut expansion_rules = BTreeMap::new();
    if let Some(rmap) = yaml_get(imap, "rules").and_then(|v| v.as_mapping()) {
        for (rk, rv) in rmap {
            if let (Some(k), Some(v)) = (rk.as_str(), rv.as_str()) {
                expansion_rules.insert(k.to_string(), v.to_string());
            }
        }
    }

    let declared_lists: BTreeMap<String, JsonValue> = yaml_get(imap, "lists")
        .and_then(|v| serde_json::to_value(v).ok())
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    let mut compiled_rules = Vec::new();
    for (idx, raw_entry) in yaml_get(imap, "intents")
        .unwrap()
        .as_sequence()
        .unwrap()
        .iter()
        .enumerate()
    {
        let emap = raw_entry.as_mapping().unwrap();
        let action_id = yaml_get(emap, "action").unwrap().as_str().unwrap();
        let action = actions[action_id].clone();
        let when = WhenCondition::from_yaml(yaml_get(emap, "when"))?;
        let sentences: Vec<String> = yaml_get(emap, "sentences")
            .unwrap()
            .as_sequence()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        let fixed_slots: BTreeMap<String, JsonValue> = yaml_get(emap, "slots")
            .and_then(|v| serde_json::to_value(v).ok())
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default();

        let (lists, has_wildcard) = build_hassil_lists(&action, &declared_lists, &sentences)?;
        let intents = CompiledIntentSet::compile(&sentences, &expansion_rules, lists, true)?;
        compiled_rules.push(CompiledIntentRule {
            plugin_id: plugin_id.clone(),
            index: idx,
            action,
            when,
            fixed_slots,
            sentences,
            has_wildcard,
            intents,
        });
    }

    Ok(LoadedPlugin {
        plugin_id,
        name,
        kind,
        path: plugin_dir.to_path_buf(),
        config,
        actions,
        rules: compiled_rules,
        adapter,
    })
}

pub fn load_plugin(plugin_dir: &Path) -> Result<LoadedPlugin, CoreError> {
    load_plugin_with_adapter(plugin_dir, None)
}

/// Discover and load all enabled plugins under `plugins_root` with optional built-in Rust adapters.
pub fn discover_plugins(
    plugins_root: &Path,
    adapters: &BTreeMap<String, Arc<dyn PluginAdapter>>,
) -> (Vec<LoadedPlugin>, Vec<(String, String)>) {
    let mut loaded = Vec::new();
    let mut failures = Vec::new();
    let Ok(entries) = fs::read_dir(plugins_root) else {
        return (loaded, failures);
    };
    let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|d| d.path())).collect();
    children.sort();

    for child in children {
        let Some(name) = child.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !child.is_dir() || name.starts_with('.') || name.starts_with('_') || name == "schemas" {
            continue;
        }
        if !child.join("plugin.yaml").is_file() {
            continue;
        }
        let (plugin_val, _, errors) = validate_plugin_dir(&child);
        if !errors.is_empty() {
            failures.push((name.to_string(), errors.join("; ")));
            continue;
        }
        if let Some(pmap) = plugin_val.as_ref().and_then(|v| v.as_mapping())
            && yaml_get(pmap, "enabled").and_then(|v| v.as_bool()) == Some(false)
        {
            continue;
        }
        let adapter = adapters.get(name).cloned();
        match load_plugin_with_adapter(&child, adapter) {
            Ok(plug) => loaded.push(plug),
            Err(err) => failures.push((name.to_string(), err.to_string())),
        }
    }
    (loaded, failures)
}

/// Convert a `core_tool` L1 primitive match into a validated core `Decision`.
pub fn core_decision_for(m: &PluginMatch) -> Option<Decision> {
    let prim = m.primitive.as_ref()?.as_object()?;
    let tool = prim.get("core_tool")?.as_str()?;
    let mut slots: BTreeMap<String, JsonValue> = prim
        .get("fixed_slots")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    match tool {
        "volume" => {
            let sign = prim
                .get("volume_sign")
                .and_then(|v| v.as_i64())
                .unwrap_or(1);
            let magnitude = m.slots.get("delta").and_then(|v| v.as_i64()).unwrap_or(1);
            slots.insert("delta".into(), JsonValue::from(sign * magnitude));
        }
        "media" => {
            if let Some(action) = m.slots.get("action") {
                slots.insert("action".into(), action.clone());
            }
        }
        "launch_app" | "activate" => {
            let app = m
                .slots
                .get("app")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            slots.insert("app".into(), JsonValue::String(app.to_string()));
        }
        "app_volume" => {
            let sign = prim
                .get("volume_sign")
                .and_then(|v| v.as_i64())
                .unwrap_or(1);
            let magnitude = m.slots.get("delta").and_then(|v| v.as_i64()).unwrap_or(1);
            let target = m
                .slots
                .get("target")
                .and_then(|v| v.as_str())
                .unwrap_or("game");
            slots.insert("target".into(), JsonValue::String(target.to_string()));
            slots.insert("delta".into(), JsonValue::from(sign * magnitude));
        }
        "switch_out" => {
            let target = m
                .slots
                .get("target")
                .and_then(|v| v.as_str())
                .unwrap_or("browser");
            slots.insert("target".into(), JsonValue::String(target.to_string()));
        }
        "reminder" => {
            if let Some(minutes) = m.slots.get("minutes") {
                slots.insert("minutes".into(), minutes.clone());
            }
            if let Some(message) = m.slots.get("message") {
                slots.insert("message".into(), message.clone());
            }
        }
        "schedule_shutdown" => {
            if let Some(minutes) = m.slots.get("minutes") {
                slots.insert("minutes".into(), minutes.clone());
            }
        }
        _ => {}
    }

    Decision::new(tool, slots, 1.0, "rule").ok()
}

pub struct PluginRouter {
    pub plugins: BTreeMap<String, LoadedPlugin>,
    rules: Vec<CompiledIntentRule>,
}

impl PluginRouter {
    pub fn new(plugins: Vec<LoadedPlugin>) -> Self {
        let mut map = BTreeMap::new();
        let mut rules = Vec::new();
        for plugin in plugins {
            rules.extend(plugin.rules.iter().cloned());
            map.insert(plugin.plugin_id.clone(), plugin);
        }
        rules.sort_by(|a, b| {
            b.when
                .specificity()
                .cmp(&a.when.specificity())
                .then_with(|| a.has_wildcard.cmp(&b.has_wildcard))
                .then_with(|| a.plugin_id.cmp(&b.plugin_id))
                .then_with(|| a.index.cmp(&b.index))
        });
        Self {
            plugins: map,
            rules,
        }
    }

    pub fn from_dir(
        plugins_root: &Path,
        adapters: &BTreeMap<String, Arc<dyn PluginAdapter>>,
    ) -> (Self, Vec<(String, String)>) {
        let (loaded, failures) = discover_plugins(plugins_root, adapters);
        (Self::new(loaded), failures)
    }

    pub fn collect_context(&self, system: &dyn SystemController) -> ContextSnapshot {
        let window = system.foreground_window();
        let mut tags = BTreeSet::new();
        let mut facts = BTreeMap::new();
        for plugin in self.plugins.values() {
            if let Some(adapter) = &plugin.adapter {
                let probe = adapter.probe_context(&window);
                tags.extend(probe.tags);
                facts.extend(probe.facts);
            }
        }
        ContextSnapshot {
            window,
            tags,
            facts,
        }
    }

    pub fn match_utterance(&self, text: &str, context: &ContextSnapshot) -> Option<PluginMatch> {
        let cleaned = text.trim();
        if cleaned.is_empty() {
            return None;
        }
        for rule in &self.rules {
            if !rule.when.matches(context) {
                continue;
            }
            let Some(entities) = rule.intents.recognize(cleaned) else {
                continue;
            };
            let mut raw_slots = rule.fixed_slots.clone();
            for (k, v) in entities {
                let cleaned_v = match v {
                    JsonValue::String(s) => JsonValue::String(s.trim().to_string()),
                    other => other,
                };
                raw_slots.insert(k, cleaned_v);
            }
            let Some(validated) = Self::validate_slots(rule, &raw_slots) else {
                continue;
            };
            if let Some(plugin) = self.plugins.get(&rule.plugin_id)
                && let Some(adapter) = &plugin.adapter
                && !adapter.accept_match(&rule.action.action_id, &validated, context)
            {
                continue;
            }
            let action = &rule.action;
            let confirm_prompt = render_template(&action.confirm_prompt, &validated, context);
            let receipt = render_template(&action.receipt, &validated, context);
            return Some(PluginMatch {
                plugin_id: rule.plugin_id.clone(),
                action_id: action.action_id.clone(),
                slots: validated,
                specificity: rule.when.specificity(),
                has_wildcard: rule.has_wildcard,
                confirm: action.confirm,
                confirm_prompt,
                receipt,
                risk: action.risk.clone(),
                primitive: action.primitive.clone(),
            });
        }
        None
    }

    fn validate_slots(
        rule: &CompiledIntentRule,
        raw_slots: &BTreeMap<String, JsonValue>,
    ) -> Option<BTreeMap<String, JsonValue>> {
        let mut result = BTreeMap::new();
        for (name, spec) in &rule.action.slots {
            let missing_or_empty = match raw_slots.get(name) {
                None | Some(JsonValue::Null) => true,
                Some(JsonValue::String(s)) if s.is_empty() => true,
                _ => false,
            };
            if missing_or_empty {
                if let Some(default_val) = spec.get("default") {
                    result.insert(name.clone(), default_val.clone());
                    continue;
                }
                let required = spec
                    .get("required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                if required {
                    return None;
                }
                continue;
            }
            let coerced = coerce_slot(&raw_slots[name], Some(spec))?;
            result.insert(name.clone(), coerced);
        }
        for (name, val) in raw_slots {
            if !rule.action.slots.contains_key(name) {
                let coerced = coerce_slot(val, None)?;
                result.insert(name.clone(), coerced);
            }
        }
        Some(result)
    }

    /// Detect overlapping non-wildcard sentences across plugins with equal specificity & compatible contexts.
    pub fn check_conflicts(&self, max_samples_per_rule: usize) -> Vec<String> {
        let mut conflicts = Vec::new();
        let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();

        for rule in &self.rules {
            if rule.has_wildcard {
                continue;
            }
            let samples = rule.intents.sample_sentences(max_samples_per_rule);
            for other in &self.rules {
                if other.plugin_id == rule.plugin_id
                    && other.action.action_id == rule.action.action_id
                {
                    continue;
                }
                if other.has_wildcard {
                    continue;
                }
                if other.when.specificity() != rule.when.specificity() {
                    continue;
                }
                if !rule.when.compatible_with(&other.when) {
                    continue;
                }
                for sample in &samples {
                    if other.intents.recognize(sample).is_some() {
                        let a = rule.action.qualified_name();
                        let b = other.action.qualified_name();
                        let (first, second) = if a <= b { (a, b) } else { (b, a) };
                        let key = (first.clone(), second.clone(), sample.clone());
                        if seen.insert(key) {
                            conflicts.push(format!(
                                "conflict: '{sample}' matches both {first} and {second} at specificity={}",
                                rule.when.specificity()
                            ));
                        }
                        break;
                    }
                }
            }
        }
        conflicts
    }
}
