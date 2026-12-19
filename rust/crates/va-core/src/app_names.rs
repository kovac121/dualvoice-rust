//! Local application vocabulary, pinyin/fuzzy retrieval, and personal-alias homophone matching
//! (100% parity with `core/app_names.py` and `core/retrieve.py`).

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use unicode_normalization::UnicodeNormalization;

use crate::contracts::{AppEntry, CoreError, IndexSnapshot, app_identity};
use crate::pinyin::{is_cjk, lazy_pinyin};

/// Exact `rapidfuzz.fuzz.ratio` (Indel normalized similarity * 100.0 over Unicode scalar values).
pub fn rapidfuzz_ratio(a: &str, b: &str) -> f64 {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let total = a_chars.len() + b_chars.len();
    if total == 0 {
        return 100.0;
    }
    let lcs = lcs_len(&a_chars, &b_chars);
    let dist = total - 2 * lcs;
    (1.0 - (dist as f64) / (total as f64)) * 100.0
}

fn lcs_len(a: &[char], b: &[char]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    // Keep DP row over the shorter slice for speed and tiny stack/heap footprint.
    let (short, long) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut prev = vec![0usize; short.len() + 1];
    let mut curr = vec![0usize; short.len() + 1];
    for &lc in long {
        for (j, &sc) in short.iter().enumerate() {
            curr[j + 1] = if lc == sc {
                prev[j] + 1
            } else {
                prev[j + 1].max(curr[j])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[short.len()]
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(is_cjk)
}

fn pinyin_key(text: &str) -> String {
    lazy_pinyin(text).concat().to_lowercase()
}

fn cjk_pinyin_syllables(text: &str) -> Vec<String> {
    let cjk: String = text.chars().filter(|&c| is_cjk(c)).collect();
    if cjk.is_empty() {
        return Vec::new();
    }
    lazy_pinyin(&cjk)
        .into_iter()
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect()
}

fn fuzzy_syllable(syl: &str) -> String {
    let mut s = if syl.starts_with("zh") || syl.starts_with("ch") || syl.starts_with("sh") {
        let mut chars = syl.chars();
        let first = chars.next().unwrap();
        let _second = chars.next();
        format!("{first}{}", chars.as_str())
    } else {
        syl.to_string()
    };
    if s.ends_with("ing") || s.ends_with("eng") || s.ends_with("ang") {
        s.pop();
    }
    s
}

fn fuzzy_pinyin_syllables(text: &str) -> Vec<String> {
    cjk_pinyin_syllables(text)
        .into_iter()
        .map(|s| fuzzy_syllable(&s))
        .collect()
}

fn best_window_pinyin_score(q_syls: &[String], t_syls: &[String]) -> f64 {
    let q_len = q_syls.len();
    let t_len = t_syls.len();
    if q_len < 2 || t_len <= q_len {
        return 0.0;
    }
    let q_joined = q_syls.concat();
    let mut best = 0.0f64;
    for i in 0..=(t_len - q_len) {
        let window = &t_syls[i..i + q_len];
        if window == q_syls {
            return 100.0;
        }
        let sc = rapidfuzz_ratio(&q_joined, &window.concat());
        if sc > best {
            best = sc;
        }
    }
    best
}

/// Normalize an app name key (NFKC + casefold + strip separators/trailing punctuation).
pub fn name_key(text: &str) -> String {
    let normalized: String = text.nfkc().collect::<String>().to_lowercase();
    let compact: String = normalized
        .chars()
        .filter(|ch| !ch.is_whitespace() && !matches!(ch, '_' | '-' | '.' | '·'))
        .collect();
    compact
        .trim_matches(|ch: char| matches!(ch, '。' | '！' | '？' | '!' | '?'))
        .to_string()
}

fn immediate_app_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:呃|嗯)[，,\s]*)?(?:(?:帮我|请)[，,\s]*)*(打开|启动|运行|激活|切换到)(?:一下)?(.+?)[。！？!?]*$",
        )
        .unwrap()
    })
}

fn immediate_guard_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)不要|别|不是|取消|算了|改为|然后|同时|并且|再|如果|之后|之前|明天|分钟|全屏|最大化|最小化|[，,；;]|删除|卸载|关机|重启|格式化|delete|uninstall|shutdown|小时|稍后|以后|下周",
        )
        .unwrap()
    })
}

/// Mirror of `core/app_names.py::immediate_app`.
pub fn immediate_app(text: &str) -> Option<(String, String)> {
    let caps = immediate_app_re().captures(text.trim())?;
    let verb = caps.get(1)?.as_str();
    let target = caps.get(2)?.as_str().trim();
    if immediate_guard_re().is_match(target) {
        return None;
    }
    let tool = if matches!(verb, "激活" | "切换到") {
        "activate"
    } else {
        "launch_app"
    };
    Some((tool.to_string(), target.to_string()))
}

fn app_query_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"^(?:(?:呃|嗯)[，,\s]*)?(?:(?:帮我|请)[，,\s]*)*(?:打开|启动|激活|切换到)(?:一下)?(.+?)[。！？!?]*$",
        )
        .unwrap()
    })
}

/// Mirror of `core/retrieve.py::app_query`.
pub fn app_query(text: &str) -> String {
    if let Some(caps) = app_query_re().captures(text)
        && let Some(m) = caps.get(1)
    {
        return m.as_str().trim().to_string();
    }
    text.to_string()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub key: String,
    pub name: String,
    pub score: f64,
    pub source: String,
    pub exact: bool,
}

/// Pure, deterministic app retrieval over one immutable index snapshot (`core/retrieve.py::retrieve`).
pub fn retrieve(
    text: &str,
    snapshot: &IndexSnapshot,
    limit: usize,
) -> Result<Vec<Candidate>, CoreError> {
    if !(1..=4).contains(&limit) {
        return Err(CoreError::Validation(
            "limit must be between one and four".into(),
        ));
    }
    let query = text.trim().to_lowercase();
    if query.is_empty() {
        return Ok(Vec::new());
    }
    let mut candidates = Vec::new();
    for app in &snapshot.apps {
        let mut labels: Vec<String> = Vec::with_capacity(1 + app.aliases.len());
        labels.push(app.name.trim().to_lowercase());
        for alias in &app.aliases {
            labels.push(alias.trim().to_lowercase());
        }
        let mut best_score = 0.0f64;
        let mut exact = false;
        for label in &labels {
            if *label == query {
                exact = true;
            }
            let sc = rapidfuzz_ratio(&query, label);
            if sc > best_score {
                best_score = sc;
            }
        }
        if best_score > 0.0 {
            candidates.push(Candidate {
                key: app.key.clone(),
                name: app.name.clone(),
                score: best_score,
                source: app.source.clone(),
                exact,
            });
        }
    }
    candidates.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.key.to_lowercase().cmp(&b.key.to_lowercase()))
            .then_with(|| a.key.cmp(&b.key))
    });
    candidates.truncate(limit);
    Ok(candidates)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NameMatch {
    pub identity: String,
    pub key: String,
    pub name: String,
    pub score: f64,
    pub exact: bool,
    pub matched: String,
    pub basis: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateChoice {
    pub identity: String,
    pub key: String,
    pub name: String,
    pub score: f64,
    pub exact: bool,
    pub matched: String,
    pub basis: String,
    pub source: String,
    pub location: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedLabel {
    pub text: String,
    pub basis: String,
    pub automatic: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedVocabEntry {
    pub identity: String,
    pub name: String,
    pub labels: Vec<ExportedLabel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedVocabulary {
    pub schema_version: u32,
    pub entries: Vec<ExportedVocabEntry>,
}

fn windows_path_stem(path: &str) -> String {
    let base = path.rsplit(['\\', '/']).next().unwrap_or(path);
    if let Some((stem, ext)) = base.rsplit_once('.')
        && !stem.is_empty()
        && !ext.is_empty()
    {
        return stem.to_string();
    }
    base.to_string()
}

fn windows_path_parent(path: &str) -> String {
    let normalized = path.replace('/', "\\");
    if let Some(pos) = normalized.rfind('\\') {
        let parent = &normalized[..pos];
        if parent.ends_with(':') {
            return format!("{parent}\\");
        }
        return parent.to_string();
    }
    ".".to_string()
}

fn version_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\s+v?\d+(?:\.\d+)*(?:\s*\([^)]*\))?$").unwrap())
}

fn ascii_words_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Z][a-z]*|[a-z]+").unwrap())
}

pub struct AppVocabulary {
    pub apps: BTreeMap<String, AppEntry>,
    order: Vec<String>,
}

impl AppVocabulary {
    pub fn new(snapshot: &IndexSnapshot) -> Self {
        let mut apps = BTreeMap::new();
        let mut order = Vec::new();
        for app in &snapshot.apps {
            let ident = app_identity(app);
            if !apps.contains_key(&ident) {
                order.push(ident.clone());
            }
            apps.insert(ident, app.clone());
        }
        Self { apps, order }
    }

    pub fn labels(&self, app: &AppEntry) -> Vec<(String, &'static str, bool)> {
        let mut labels: Vec<(String, &'static str, bool)> = Vec::new();
        for a in &app.personal_aliases {
            labels.push((a.clone(), "personal_alias", true));
        }
        labels.push((app.name.clone(), "name", true));
        for a in &app.aliases {
            labels.push((a.clone(), "alias", true));
        }
        if let Some(first) = app.argv.first() {
            let stem = windows_path_stem(first);
            if !stem.is_empty() {
                labels.push((stem, "filename_hint", false));
            }
        }
        let short = version_suffix_re().replace(&app.name, "");
        if short != app.name {
            labels.push((short.into_owned(), "version_hint", false));
        }
        let words: Vec<&str> = ascii_words_re()
            .find_iter(&app.name)
            .map(|m| m.as_str())
            .collect();
        if words.len() > 1 {
            let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
            labels.push((initials, "initials_hint", false));
        }
        labels
    }

    pub fn lookup(&self, text: &str, limit: usize) -> Vec<NameMatch> {
        let query = name_key(text);
        if query.is_empty() {
            return Vec::new();
        }
        let query_len = query.chars().count();
        let query_cjk = has_cjk(&query);
        let query_pure_cjk = query_cjk && query.chars().all(is_cjk);
        let query_py = if query_cjk {
            pinyin_key(&query)
        } else {
            String::new()
        };
        let query_syls = if query_cjk {
            cjk_pinyin_syllables(&query)
        } else {
            Vec::new()
        };
        let query_fuzzy_syls = if query_cjk {
            fuzzy_pinyin_syllables(&query)
        } else {
            Vec::new()
        };
        let query_fuzzy = query_fuzzy_syls.concat();

        let mut matches: Vec<NameMatch> = Vec::new();
        for ident in &self.order {
            let app = &self.apps[ident];
            let mut best: Option<NameMatch> = None;
            for (label, basis, safe) in self.labels(app) {
                let normalized = name_key(&label);
                let norm_len = normalized.chars().count();
                let mut exact = safe && normalized == query;
                let mut score = rapidfuzz_ratio(&query, &normalized);
                let mut used_basis = basis;

                // Exact syllable-for-syllable homophone of a remembered personal_alias
                if !exact
                    && basis == "personal_alias"
                    && query_pure_cjk
                    && query_len >= 2
                    && norm_len == query_len
                    && normalized.chars().all(is_cjk)
                    && !query_syls.is_empty()
                    && query_syls == cjk_pinyin_syllables(&normalized)
                {
                    exact = true;
                    score = 100.0;
                    used_basis = "personal_alias";
                }

                if !exact && query_len >= 2 && normalized.contains(&query) {
                    let sub_score = if query_cjk { 95.0 } else { 88.0 };
                    if sub_score > score {
                        score = sub_score;
                        used_basis = "substring_hint";
                    }
                }

                if !exact && query_cjk && query_len >= 2 && has_cjk(&normalized) {
                    let py_score = rapidfuzz_ratio(&query_py, &pinyin_key(&normalized));
                    if py_score >= 85.0 && py_score > score {
                        score = py_score.min(99.0);
                        used_basis = "pinyin_hint";
                    }
                    let t_syls = cjk_pinyin_syllables(&normalized);
                    if query_syls.len() >= 2 && t_syls.len() > query_syls.len() {
                        let win_score = best_window_pinyin_score(&query_syls, &t_syls);
                        if win_score >= 92.0 {
                            let cand_score = (win_score * 0.94).min(94.0);
                            if cand_score > score {
                                score = cand_score;
                                used_basis = "pinyin_substring";
                            }
                        }
                    }
                    let t_fuzzy_syls = fuzzy_pinyin_syllables(&normalized);
                    if query_fuzzy_syls.len() >= 2 && !t_fuzzy_syls.is_empty() {
                        if query_fuzzy_syls.len().abs_diff(t_fuzzy_syls.len()) <= 1 {
                            let fuzzy_score = rapidfuzz_ratio(&query_fuzzy, &t_fuzzy_syls.concat());
                            if fuzzy_score >= 88.0 {
                                let cand_score = (fuzzy_score * 0.92).min(92.0);
                                if cand_score > score {
                                    score = cand_score;
                                    used_basis = "pinyin_hint";
                                }
                            }
                        } else if t_fuzzy_syls.len() > query_fuzzy_syls.len() {
                            let fwin = best_window_pinyin_score(&query_fuzzy_syls, &t_fuzzy_syls);
                            if fwin >= 95.0 {
                                let cand_score = (fwin * 0.90).min(90.0);
                                if cand_score > score {
                                    score = cand_score;
                                    used_basis = "pinyin_substring";
                                }
                            }
                        }
                    }
                }

                let item = NameMatch {
                    identity: ident.clone(),
                    key: app.key.clone(),
                    name: app.name.clone(),
                    score,
                    exact,
                    matched: label,
                    basis: used_basis.to_string(),
                    source: app.source.clone(),
                };
                let is_better = match &best {
                    None => true,
                    Some(prev) => {
                        (item.exact, item.score).partial_cmp(&(prev.exact, prev.score))
                            == Some(std::cmp::Ordering::Greater)
                    }
                };
                if is_better {
                    best = Some(item);
                }
            }
            if let Some(b) = best
                && (b.exact || b.score >= 60.0)
            {
                matches.push(b);
            }
        }

        let preferred: Vec<NameMatch> = matches
            .iter()
            .filter(|m| m.exact && m.basis == "personal_alias")
            .cloned()
            .collect();
        if !preferred.is_empty() {
            matches = preferred;
        }
        matches.sort_by(|a, b| {
            (!a.exact)
                .cmp(&(!b.exact))
                .then_with(|| b.score.total_cmp(&a.score))
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.key.cmp(&b.key))
        });
        matches.truncate(limit);
        matches
    }

    pub fn candidates(&self, text: &str, limit: usize) -> Vec<CandidateChoice> {
        self.lookup(text, limit)
            .into_iter()
            .map(|m| {
                let location = self
                    .apps
                    .get(&m.identity)
                    .and_then(|a| a.argv.first())
                    .map(|p| windows_path_parent(p))
                    .unwrap_or_default();
                CandidateChoice {
                    identity: m.identity,
                    key: m.key,
                    name: m.name,
                    score: m.score,
                    exact: m.exact,
                    matched: m.matched,
                    basis: m.basis,
                    source: m.source,
                    location,
                }
            })
            .collect()
    }

    pub fn browse(&self, prefix: &str) -> Vec<CandidateChoice> {
        let key_prefix = name_key(prefix);
        let mut pairs: Vec<(&String, &AppEntry)> = self.apps.iter().collect();
        pairs.sort_by(|a, b| {
            a.1.name
                .to_lowercase()
                .cmp(&b.1.name.to_lowercase())
                .then_with(|| a.0.cmp(b.0))
        });
        pairs
            .into_iter()
            .filter(|(_, app)| {
                key_prefix.is_empty()
                    || self
                        .labels(app)
                        .iter()
                        .any(|(label, _, _)| name_key(label).starts_with(&key_prefix))
            })
            .map(|(ident, app)| CandidateChoice {
                identity: ident.clone(),
                key: app.key.clone(),
                name: app.name.clone(),
                score: 0.0,
                exact: false,
                matched: app.name.clone(),
                basis: "browse".into(),
                source: app.source.clone(),
                location: app
                    .argv
                    .first()
                    .map(|p| windows_path_parent(p))
                    .unwrap_or_default(),
            })
            .collect()
    }

    pub fn export(&self) -> ExportedVocabulary {
        let entries = self
            .order
            .iter()
            .map(|ident| {
                let app = &self.apps[ident];
                let labels = self
                    .labels(app)
                    .into_iter()
                    .map(|(text, basis, automatic)| ExportedLabel {
                        text,
                        basis: basis.to_string(),
                        automatic,
                    })
                    .collect();
                ExportedVocabEntry {
                    identity: ident.clone(),
                    name: app.name.clone(),
                    labels,
                }
            })
            .collect();
        ExportedVocabulary {
            schema_version: 1,
            entries,
        }
    }
}
