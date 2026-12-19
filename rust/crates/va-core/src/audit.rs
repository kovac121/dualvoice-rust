//! Privacy-preserving stage timing (`trace.jsonl`) and local content audit (`pipeline.jsonl`)
//! (100% parity with `core/trace.py` and `core/audit.py`).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::contracts::{CoreError, SCHEMA_VERSION, hex_encode};

pub const VALID_STAGES: &[&str] = &["asr", "normalize", "retrieve", "router", "execute", "tts"];

static REQ_SEQ: AtomicU64 = AtomicU64::new(1);

pub fn next_token_id() -> String {
    let seq = REQ_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:016x}{:016x}", nanos as u64, seq)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimingSummary {
    pub count: usize,
    pub p50_ms: Option<f64>,
    pub p95_ms: Option<f64>,
}

/// Nearest-rank percentiles (`p50_ms`, `p95_ms`), matching `core/trace.py::summarize`.
pub fn summarize_durations(durations: &[f64]) -> Result<TimingSummary, CoreError> {
    if durations.iter().any(|v| !v.is_finite() || *v < 0.0) {
        return Err(CoreError::Validation(
            "durations must be finite and nonnegative".into(),
        ));
    }
    let mut values = durations.to_vec();
    values.sort_by(f64::total_cmp);
    if values.is_empty() {
        return Ok(TimingSummary {
            count: 0,
            p50_ms: None,
            p95_ms: None,
        });
    }
    let idx = |pct: f64| -> usize {
        let rank = ((values.len() as f64) * pct).ceil() as usize;
        rank.saturating_sub(1).min(values.len() - 1)
    };
    Ok(TimingSummary {
        count: values.len(),
        p50_ms: Some(values[idx(0.5)]),
        p95_ms: Some(values[idx(0.95)]),
    })
}

pub struct TraceRecorder {
    pub path: PathBuf,
    write_failures: AtomicU64,
    lock: Mutex<()>,
}

impl TraceRecorder {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            write_failures: AtomicU64::new(0),
            lock: Mutex::new(()),
        }
    }

    pub fn write_failures(&self) -> u64 {
        self.write_failures.load(Ordering::Relaxed)
    }

    pub fn record_stage(
        &self,
        stage: &str,
        status: &str,
        duration_ms: f64,
    ) -> Result<(), CoreError> {
        if !VALID_STAGES.contains(&stage) {
            return Err(CoreError::Validation("unknown stage".into()));
        }
        let duration = if duration_ms.is_finite() && duration_ms >= 0.0 {
            duration_ms
        } else {
            0.0
        };
        let line = serde_json::json!({
            "schema_version": SCHEMA_VERSION,
            "stage": stage,
            "status": status,
            "duration_ms": duration,
        });
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let res = (|| -> std::io::Result<()> {
            if let Some(parent) = self.path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            writeln!(file, "{line}")?;
            Ok(())
        })();
        if res.is_err() {
            self.write_failures.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }
}

/// Read and summarize timing records (`core/trace.py::read_timings`).
pub fn read_timings(path: &Path) -> Result<BTreeMap<String, TimingSummary>, CoreError> {
    let text = fs::read_to_string(path).map_err(|e| CoreError::Io(e.to_string()))?;
    let mut grouped: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let record: Value =
            serde_json::from_str(line).map_err(|e| CoreError::Parse(e.to_string()))?;
        let version = record.get("schema_version").and_then(|v| v.as_u64());
        let stage = record.get("stage").and_then(|v| v.as_str());
        if version != Some(SCHEMA_VERSION as u64)
            || stage.is_none_or(|s| !VALID_STAGES.contains(&s))
        {
            return Err(CoreError::Validation("invalid trace record".into()));
        }
        let duration = record
            .get("duration_ms")
            .and_then(|v| v.as_f64())
            .ok_or_else(|| CoreError::Validation("invalid duration".into()))?;
        grouped
            .entry(stage.unwrap().to_string())
            .or_default()
            .push(duration);
    }
    let mut out = BTreeMap::new();
    for (stage, vals) in grouped {
        out.insert(stage, summarize_durations(&vals)?);
    }
    Ok(out)
}

/// Delete expired `trace-*.jsonl` directly inside an explicit non-symlink directory.
pub fn prune_timings(
    directory: &Path,
    older_than_unix_secs: u64,
) -> Result<Vec<String>, CoreError> {
    let meta = fs::symlink_metadata(directory).map_err(|e| CoreError::Io(e.to_string()))?;
    if meta.file_type().is_symlink() {
        return Err(CoreError::Validation(
            "log directory must not be a symlink".into(),
        ));
    }
    let root = fs::canonicalize(directory).map_err(|e| CoreError::Io(e.to_string()))?;
    let mut removed = Vec::new();
    for entry in fs::read_dir(&root).map_err(|e| CoreError::Io(e.to_string()))? {
        let entry = entry.map_err(|e| CoreError::Io(e.to_string()))?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.starts_with("trace-") || !name.ends_with(".jsonl") {
            continue;
        }
        let fmeta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if fmeta.file_type().is_symlink() || !fmeta.is_file() {
            continue;
        }
        let Ok(canon) = fs::canonicalize(&path) else {
            continue;
        };
        if canon.parent() != Some(root.as_path()) {
            continue;
        }
        let modified_secs = fmeta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
            .unwrap_or(u64::MAX);
        if modified_secs < older_than_unix_secs {
            fs::remove_file(&path).map_err(|e| CoreError::Io(e.to_string()))?;
            removed.push(name.to_string());
        }
    }
    removed.sort();
    Ok(removed)
}

pub fn audio_metadata(pcm: &[u8], sample_rate: u32) -> Value {
    let mut hasher = Sha256::new();
    hasher.update(pcm);
    let rate = sample_rate.max(1);
    let duration_ms = (pcm.len() as f64) / 2.0 / (rate as f64) * 1000.0;
    serde_json::json!({
        "bytes": pcm.len(),
        "sample_rate": rate,
        "channels": 1,
        "sample_width": 2,
        "duration_ms": duration_ms,
        "sha256": hex_encode(&hasher.finalize()),
    })
}

pub struct AuditLog {
    pub path: PathBuf,
    pub environment: BTreeMap<String, Value>,
    write_failures: AtomicU64,
    lock: Mutex<()>,
}

impl AuditLog {
    pub fn new(path: impl Into<PathBuf>, environment: BTreeMap<String, Value>) -> Self {
        Self {
            path: path.into(),
            environment,
            write_failures: AtomicU64::new(0),
            lock: Mutex::new(()),
        }
    }

    pub fn write_failures(&self) -> u64 {
        self.write_failures.load(Ordering::Relaxed)
    }

    pub fn request(&self) -> RequestAudit<'_> {
        RequestAudit {
            log: self,
            request_id: next_token_id(),
            sequence: AtomicU64::new(0),
            start: Instant::now(),
        }
    }
}

pub struct RequestAudit<'a> {
    log: &'a AuditLog,
    pub request_id: String,
    sequence: AtomicU64,
    start: Instant,
}

impl RequestAudit<'_> {
    pub fn emit(&self, event: &str, extra: Map<String, Value>) {
        let _guard = self.log.lock.lock().unwrap_or_else(|e| e.into_inner());
        let seq = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        let unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut record = Map::new();
        record.insert("schema_version".into(), Value::from(SCHEMA_VERSION));
        record.insert("request_id".into(), Value::String(self.request_id.clone()));
        record.insert("sequence".into(), Value::from(seq));
        record.insert("event".into(), Value::String(event.to_string()));
        record.insert("pid".into(), Value::from(std::process::id()));
        record.insert("timestamp_unix_ms".into(), Value::from(unix_ms));
        record.insert(
            "elapsed_ms".into(),
            Value::from(self.start.elapsed().as_secs_f64() * 1000.0),
        );
        for (k, v) in extra {
            record.insert(k, v);
        }
        let res = (|| -> std::io::Result<()> {
            if let Some(parent) = self.log.path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            let line =
                serde_json::to_string(&Value::Object(record)).map_err(std::io::Error::other)?;
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.log.path)?;
            writeln!(file, "{line}")?;
            Ok(())
        })();
        if res.is_err() {
            self.log.write_failures.fetch_add(1, Ordering::Relaxed);
        }
    }
}
