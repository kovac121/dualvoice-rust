//! Install-relative resource path resolution and machine-local personal aliases
//! (100% parity with `core/local_profile.py` and Iron Rule 5: user aliases never overwritten).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::app_names::{ExportedVocabulary, name_key};
use crate::contracts::{
    AppEntry, CoreError, IndexSnapshot, SCHEMA_VERSION, app_identity, load_app_config,
};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Atomically write formatted JSON to `path` via a sibling temporary file.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), CoreError> {
    let parent = path
        .parent()
        .ok_or_else(|| CoreError::Io("target path has no parent directory".into()))?;
    fs::create_dir_all(parent).map_err(|e| CoreError::Io(e.to_string()))?;

    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|s| s.to_str()).unwrap_or("data");
    let tmp_path = parent.join(format!("{file_name}.{}.{seq}.tmp", std::process::id()));

    let encoded =
        serde_json::to_string_pretty(value).map_err(|e| CoreError::Parse(e.to_string()))?;
    let write_res = fs::write(&tmp_path, encoded);
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(CoreError::Io(err.to_string()));
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        // On Windows, `rename` fails if destination exists; fall back to remove + rename.
        if path.exists() {
            let _ = fs::remove_file(path);
            if let Err(err2) = fs::rename(&tmp_path, path) {
                let _ = fs::remove_file(&tmp_path);
                return Err(CoreError::Io(err2.to_string()));
            }
        } else {
            let _ = fs::remove_file(&tmp_path);
            return Err(CoreError::Io(err.to_string()));
        }
    }
    Ok(())
}

/// Resolve install-relative resource paths and `%LOCALAPPDATA%\VoiceAssistant` user paths.
pub fn resolve_runtime_config(
    raw_config: &Value,
    resource_root: &Path,
    local_app_data: &Path,
) -> Result<Value, CoreError> {
    let Some(obj) = raw_config.as_object() else {
        return Err(CoreError::Validation("config must be a JSON object".into()));
    };
    let mut cfg: Map<String, Value> = obj.clone();
    if !cfg
        .get("local_profile")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Ok(Value::Object(cfg));
    }

    let folder = local_app_data.join("VoiceAssistant");
    cfg.insert(
        "resource_root".into(),
        Value::String(resource_root.to_string_lossy().into_owned()),
    );
    cfg.insert(
        "profile_dir".into(),
        Value::String(folder.to_string_lossy().into_owned()),
    );
    cfg.insert("adaptive_names".into(), Value::Bool(true));

    let resolve_rel = |map: &mut Map<String, Value>, keys: &[&str]| {
        for &k in keys {
            if let Some(rel) = map.get(k).and_then(|v| v.as_str())
                && !rel.is_empty()
            {
                let full = resource_root.join(rel);
                map.insert(
                    k.to_string(),
                    Value::String(full.to_string_lossy().into_owned()),
                );
            }
        }
    };

    resolve_rel(
        &mut cfg,
        &[
            "model",
            "encoder",
            "decoder",
            "joiner",
            "tokens",
            "bpe_vocab",
            "llm_config",
            "plugins_dir",
        ],
    );

    if let Some(Value::Object(wake)) = cfg.get_mut("wake_word") {
        resolve_rel(
            wake,
            &["encoder", "decoder", "joiner", "tokens", "vad_model"],
        );
    }

    if let Some(Value::Object(tts)) = cfg.get_mut("tts") {
        resolve_rel(
            tts,
            &[
                "model", "tokens", "lexicon", "voices", "data_dir", "dict_dir",
            ],
        );
        if let Some(raw_fsts) = tts.get("rule_fsts").cloned() {
            match raw_fsts {
                Value::String(s) if !s.trim().is_empty() => {
                    let joined = s
                        .split(',')
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(|p| resource_root.join(p).to_string_lossy().into_owned())
                        .collect::<Vec<_>>()
                        .join(",");
                    tts.insert("rule_fsts".into(), Value::String(joined));
                }
                Value::Array(arr) => {
                    let resolved: Vec<Value> = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .map(str::trim)
                        .filter(|p| !p.is_empty())
                        .map(|p| {
                            Value::String(resource_root.join(p).to_string_lossy().into_owned())
                        })
                        .collect();
                    tts.insert("rule_fsts".into(), Value::Array(resolved));
                }
                _ => {}
            }
        }
    }

    let logs = folder.join("logs");
    cfg.insert(
        "trace_path".into(),
        Value::String(logs.join("trace.jsonl").to_string_lossy().into_owned()),
    );
    cfg.insert(
        "audit_path".into(),
        Value::String(logs.join("pipeline.jsonl").to_string_lossy().into_owned()),
    );
    cfg.insert(
        "metrics_path".into(),
        Value::String(logs.join("metrics.jsonl").to_string_lossy().into_owned()),
    );
    cfg.insert(
        "diagnostics_dir".into(),
        Value::String(folder.join("recordings").to_string_lossy().into_owned()),
    );

    // Personal developer YAML is never implicitly imported on another machine.
    cfg.remove("user_overrides_config");
    cfg.remove("index_config");
    Ok(Value::Object(cfg))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct AliasesFile {
    schema_version: u32,
    aliases: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAppRow {
    identity: String,
    key: String,
    name: String,
    argv: Vec<String>,
    #[serde(default)]
    aliases: Vec<String>,
    #[serde(default)]
    source: String,
    #[serde(default)]
    identity_hint: String,
    #[serde(default)]
    personal_aliases: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedIndexFile {
    schema_version: u32,
    apps: Vec<PersistedAppRow>,
    #[serde(default)]
    failures: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct LocalProfile {
    pub directory: PathBuf,
    pub alias_path: PathBuf,
}

impl LocalProfile {
    pub fn new(directory: impl Into<PathBuf>) -> Self {
        let dir = directory.into();
        let alias_path = dir.join("aliases.json");
        Self {
            directory: dir,
            alias_path,
        }
    }

    pub fn aliases(&self) -> Result<BTreeMap<String, String>, CoreError> {
        if !self.alias_path.exists() {
            return Ok(BTreeMap::new());
        }
        let text =
            fs::read_to_string(&self.alias_path).map_err(|e| CoreError::Io(e.to_string()))?;
        let parsed: AliasesFile = serde_json::from_str(&text)
            .map_err(|_| CoreError::Validation("invalid personal aliases".into()))?;
        if parsed.schema_version != SCHEMA_VERSION {
            return Err(CoreError::Validation("invalid personal aliases".into()));
        }
        Ok(parsed.aliases)
    }

    pub fn remember(&self, alias: &str, app: &AppEntry) -> Result<(), CoreError> {
        let alias = alias.trim();
        if alias.is_empty() || alias.chars().count() > 80 || alias.chars().any(|c| (c as u32) < 32)
        {
            return Err(CoreError::Validation("invalid alias".into()));
        }
        let mut current = self.aliases()?;
        let target_key = name_key(alias);
        current.retain(|k, _| name_key(k) != target_key);
        current.insert(alias.to_string(), app_identity(app));
        write_json_atomic(
            &self.alias_path,
            &AliasesFile {
                schema_version: SCHEMA_VERSION,
                aliases: current,
            },
        )
    }

    pub fn remove_alias(&self, alias: &str) -> Result<bool, CoreError> {
        let mut current = self.aliases()?;
        let before = current.len();
        let target_key = name_key(alias);
        current.retain(|k, _| k != alias && name_key(k) != target_key);
        if current.len() == before {
            return Ok(false);
        }
        write_json_atomic(
            &self.alias_path,
            &AliasesFile {
                schema_version: SCHEMA_VERSION,
                aliases: current,
            },
        )?;
        Ok(true)
    }

    /// Overlay personal aliases onto `snapshot` without ever modifying `aliases.json`
    /// or resurrecting uninstalled apps.
    pub fn apply(&self, snapshot: &IndexSnapshot) -> Result<IndexSnapshot, CoreError> {
        let aliases = self.aliases()?;
        let mut apps = Vec::with_capacity(snapshot.apps.len());
        for app in &snapshot.apps {
            let ident = app_identity(app);
            let personal: Vec<String> = aliases
                .iter()
                .filter_map(|(k, v)| if v == &ident { Some(k.clone()) } else { None })
                .collect();
            let prev_personal: BTreeSet<&str> =
                app.personal_aliases.iter().map(String::as_str).collect();
            let mut merged_aliases: Vec<String> = Vec::new();
            let mut seen = BTreeSet::new();
            for a in &app.aliases {
                if !prev_personal.contains(a.as_str()) && seen.insert(a.clone()) {
                    merged_aliases.push(a.clone());
                }
            }
            for p in &personal {
                if seen.insert(p.clone()) {
                    merged_aliases.push(p.clone());
                }
            }
            let mut updated = app.clone();
            updated.aliases = merged_aliases;
            updated.personal_aliases = personal;
            apps.push(updated);
        }
        Ok(IndexSnapshot {
            apps,
            failures: snapshot.failures.clone(),
            schema_version: SCHEMA_VERSION,
        })
    }

    /// Persist cache files (`index.json`, `vocabulary.json`) without ever overwriting existing `aliases.json`.
    pub fn refresh(
        &self,
        snapshot: &IndexSnapshot,
        vocabulary: &ExportedVocabulary,
    ) -> Result<(), CoreError> {
        fs::create_dir_all(&self.directory).map_err(|e| CoreError::Io(e.to_string()))?;
        let rows: Vec<PersistedAppRow> = snapshot
            .apps
            .iter()
            .map(|a| PersistedAppRow {
                identity: app_identity(a),
                key: a.key.clone(),
                name: a.name.clone(),
                argv: a.argv.clone(),
                aliases: a.aliases.clone(),
                source: a.source.clone(),
                identity_hint: a.identity_hint.clone(),
                personal_aliases: a.personal_aliases.clone(),
            })
            .collect();
        write_json_atomic(
            &self.directory.join("index.json"),
            &CachedIndexFile {
                schema_version: SCHEMA_VERSION,
                apps: rows,
                failures: snapshot.failures.clone(),
            },
        )?;
        write_json_atomic(&self.directory.join("vocabulary.json"), vocabulary)?;
        if !self.alias_path.exists() {
            write_json_atomic(
                &self.alias_path,
                &AliasesFile {
                    schema_version: SCHEMA_VERSION,
                    aliases: BTreeMap::new(),
                },
            )?;
        }
        Ok(())
    }

    pub fn cached_snapshot(&self) -> Option<IndexSnapshot> {
        let index_path = self.directory.join("index.json");
        let text = fs::read_to_string(index_path).ok()?;
        let parsed: CachedIndexFile = serde_json::from_str(&text).ok()?;
        if parsed.schema_version != SCHEMA_VERSION || parsed.apps.is_empty() {
            return None;
        }
        let mut apps = Vec::with_capacity(parsed.apps.len());
        for row in parsed.apps {
            if row.key.is_empty() || row.name.is_empty() || row.argv.is_empty() {
                continue;
            }
            apps.push(AppEntry {
                key: row.key,
                name: row.name,
                argv: row.argv,
                aliases: row.aliases,
                source: if row.source.is_empty() {
                    "base".into()
                } else {
                    row.source
                },
                identity_hint: row.identity_hint,
                personal_aliases: row.personal_aliases,
            });
        }
        if apps.is_empty() {
            return None;
        }
        Some(IndexSnapshot {
            apps,
            failures: parsed.failures,
            schema_version: SCHEMA_VERSION,
        })
    }

    pub fn import_aliases(
        &self,
        yaml_path: &Path,
        snapshot: &IndexSnapshot,
    ) -> Result<usize, CoreError> {
        let mut imported = 0usize;
        for old in load_app_config(yaml_path)? {
            let mut matches: Vec<&AppEntry> = snapshot
                .apps
                .iter()
                .filter(|a| a.name.to_lowercase() == old.name.to_lowercase())
                .collect();
            if matches.len() > 1 {
                let old_argv: Vec<String> = old.argv.iter().map(|s| s.to_lowercase()).collect();
                matches.retain(|a| {
                    a.argv.iter().map(|s| s.to_lowercase()).collect::<Vec<_>>() == old_argv
                });
            }
            if matches.len() == 1 {
                for alias in &old.aliases {
                    self.remember(alias, matches[0])?;
                    imported += 1;
                }
            }
        }
        Ok(imported)
    }
}
