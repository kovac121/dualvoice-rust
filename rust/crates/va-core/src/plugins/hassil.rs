//! Compatible subset of Home Assistant `hassil` sentence compiler, matcher, and sampler.
//!
//! Supported syntax (100% compatible with `../plugins/*/intents.yaml`):
//! - `<rule>` expansion rules
//! - `[opt]` and `[a|b]` optional groups
//! - `(a|b)` required alternation groups (arbitrarily nested)
//! - `{slot}` slot references backed by `values` (`{in, out}` or plain strings), `range` (`from..=to`), or `wildcard: true`
//! - `ignore_whitespace: true` with ASCII case-insensitive literal matching

use std::collections::BTreeMap;

use serde_json::Value;

use crate::contracts::CoreError;

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Empty,
    Literal(String),
    Sequence(Vec<Expr>),
    Alternative(Vec<Expr>),
    Optional(Vec<Expr>),
    RuleRef(String),
    SlotRef(String),
}

#[derive(Debug, Clone)]
pub struct ListValueItem {
    pub pattern: Expr,
    pub out: Value,
}

#[derive(Debug, Clone)]
pub enum SlotList {
    Values(Vec<ListValueItem>),
    Range { from: i64, to: i64 },
    Wildcard,
}

#[derive(Debug, Clone)]
pub struct CompiledIntentSet {
    pub sentences: Vec<Expr>,
    pub rules: BTreeMap<String, Expr>,
    pub lists: BTreeMap<String, SlotList>,
    pub ignore_whitespace: bool,
}

impl CompiledIntentSet {
    pub fn compile(
        sentences: &[String],
        raw_rules: &BTreeMap<String, String>,
        lists: BTreeMap<String, SlotList>,
        ignore_whitespace: bool,
    ) -> Result<Self, CoreError> {
        let mut parsed_sentences = Vec::with_capacity(sentences.len());
        for s in sentences {
            parsed_sentences.push(parse_expression(s)?);
        }
        let mut parsed_rules = BTreeMap::new();
        for (name, body) in raw_rules {
            parsed_rules.insert(name.clone(), parse_expression(body)?);
        }
        Ok(Self {
            sentences: parsed_sentences,
            rules: parsed_rules,
            lists,
            ignore_whitespace,
        })
    }

    pub fn recognize(&self, input: &str) -> Option<BTreeMap<String, Value>> {
        let trimmed = input.trim();
        for sentence in &self.sentences {
            let mut env = BTreeMap::new();
            let results = self.match_expr(sentence, trimmed, 0, &mut env, 0);
            for (end_pos, entities) in results {
                let rem = if self.ignore_whitespace {
                    trimmed[end_pos..].trim()
                } else {
                    &trimmed[end_pos..]
                };
                if rem.is_empty() {
                    return Some(entities);
                }
            }
        }
        None
    }

    /// Generate up to `max_samples` concrete sentences (for `check_conflicts`).
    pub fn sample_sentences(&self, max_samples: usize) -> Vec<String> {
        if max_samples == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for sentence in &self.sentences {
            if out.len() >= max_samples {
                break;
            }
            let remaining = max_samples - out.len();
            let mut produced = self.sample_expr(sentence, remaining, 0);
            for s in produced.drain(..) {
                let compact: String = s.chars().filter(|c| !c.is_whitespace()).collect();
                if !compact.is_empty() && !out.contains(&compact) {
                    out.push(compact);
                    if out.len() >= max_samples {
                        break;
                    }
                }
            }
        }
        out
    }

    fn skip_ws(&self, input: &str, mut pos: usize) -> usize {
        if !self.ignore_whitespace {
            return pos;
        }
        while let Some(ch) = input[pos..].chars().next() {
            if ch.is_whitespace() {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        pos
    }

    fn match_expr(
        &self,
        expr: &Expr,
        input: &str,
        pos: usize,
        env: &mut BTreeMap<String, Value>,
        depth: usize,
    ) -> Vec<(usize, BTreeMap<String, Value>)> {
        if depth > 64 {
            return Vec::new();
        }
        match expr {
            Expr::Empty => vec![(pos, env.clone())],
            Expr::Literal(lit) => self.match_literal(lit, input, pos, env),
            Expr::Sequence(items) => self.match_sequence(items, input, pos, env, depth + 1),
            Expr::Alternative(alts) => {
                let mut out = Vec::new();
                for alt in alts {
                    let mut branch_env = env.clone();
                    out.extend(self.match_expr(alt, input, pos, &mut branch_env, depth + 1));
                }
                out
            }
            Expr::Optional(alts) => {
                let mut out = Vec::new();
                for alt in alts {
                    let mut branch_env = env.clone();
                    out.extend(self.match_expr(alt, input, pos, &mut branch_env, depth + 1));
                }
                out.push((pos, env.clone()));
                out
            }
            Expr::RuleRef(name) => {
                if let Some(rule_expr) = self.rules.get(name) {
                    self.match_expr(rule_expr, input, pos, env, depth + 1)
                } else {
                    Vec::new()
                }
            }
            Expr::SlotRef(name) => self.match_slot(name, input, pos, env, depth + 1),
        }
    }

    fn match_sequence(
        &self,
        items: &[Expr],
        input: &str,
        pos: usize,
        env: &BTreeMap<String, Value>,
        depth: usize,
    ) -> Vec<(usize, BTreeMap<String, Value>)> {
        if items.is_empty() {
            return vec![(pos, env.clone())];
        }
        let first = &items[0];
        let rest = &items[1..];

        // Special-case wildcard followed by remaining items: try every valid non-empty
        // character boundary (greedy longest first, matching hassil).
        if let Expr::SlotRef(name) = first
            && matches!(self.lists.get(name), Some(SlotList::Wildcard))
        {
            let start = self.skip_ws(input, pos);
            if start >= input.len() {
                return Vec::new();
            }
            let mut boundaries: Vec<usize> = input[start..]
                .char_indices()
                .map(|(off, ch)| start + off + ch.len_utf8())
                .collect();
            // Longest match first
            boundaries.reverse();
            let mut results = Vec::new();
            for end in boundaries {
                let captured = input[start..end].trim();
                if captured.is_empty() {
                    continue;
                }
                let mut next_env = env.clone();
                next_env.insert(name.clone(), Value::String(captured.to_string()));
                let tail = self.match_sequence(rest, input, end, &next_env, depth + 1);
                results.extend(tail);
            }
            return results;
        }

        let mut cur_env = env.clone();
        let first_matches = self.match_expr(first, input, pos, &mut cur_env, depth + 1);
        if rest.is_empty() {
            return first_matches;
        }
        let mut results = Vec::new();
        for (next_pos, next_env) in first_matches {
            results.extend(self.match_sequence(rest, input, next_pos, &next_env, depth + 1));
        }
        results
    }

    fn match_literal(
        &self,
        lit: &str,
        input: &str,
        mut pos: usize,
        env: &BTreeMap<String, Value>,
    ) -> Vec<(usize, BTreeMap<String, Value>)> {
        for expected_ch in lit.chars() {
            if self.ignore_whitespace && expected_ch.is_whitespace() {
                continue;
            }
            pos = self.skip_ws(input, pos);
            let Some(actual_ch) = input[pos..].chars().next() else {
                return Vec::new();
            };
            if !expected_ch.eq_ignore_ascii_case(&actual_ch) {
                return Vec::new();
            }
            pos += actual_ch.len_utf8();
        }
        vec![(pos, env.clone())]
    }

    fn match_slot(
        &self,
        name: &str,
        input: &str,
        pos: usize,
        env: &BTreeMap<String, Value>,
        depth: usize,
    ) -> Vec<(usize, BTreeMap<String, Value>)> {
        let Some(list) = self.lists.get(name) else {
            return Vec::new();
        };
        match list {
            SlotList::Values(items) => {
                let mut out = Vec::new();
                for item in items {
                    let mut tmp_env = env.clone();
                    for (end_pos, mut matched_env) in
                        self.match_expr(&item.pattern, input, pos, &mut tmp_env, depth + 1)
                    {
                        matched_env.insert(name.to_string(), item.out.clone());
                        out.push((end_pos, matched_env));
                    }
                }
                out
            }
            SlotList::Range { from, to } => {
                let start = self.skip_ws(input, pos);
                let rem = &input[start..];
                let mut len = 0usize;
                for (i, ch) in rem.char_indices() {
                    if (i == 0 && ch == '-') || ch.is_ascii_digit() {
                        len = i + ch.len_utf8();
                    } else {
                        break;
                    }
                }
                if len == 0 {
                    return Vec::new();
                }
                let Ok(val) = rem[..len].parse::<i64>() else {
                    return Vec::new();
                };
                if val < *from || val > *to {
                    return Vec::new();
                }
                let mut next_env = env.clone();
                next_env.insert(name.to_string(), Value::from(val));
                vec![(start + len, next_env)]
            }
            SlotList::Wildcard => {
                // Standalone wildcard (end of expression)
                let start = self.skip_ws(input, pos);
                let captured = input[start..].trim();
                if captured.is_empty() {
                    return Vec::new();
                }
                let mut next_env = env.clone();
                next_env.insert(name.to_string(), Value::String(captured.to_string()));
                vec![(input.len(), next_env)]
            }
        }
    }

    fn sample_expr(&self, expr: &Expr, limit: usize, depth: usize) -> Vec<String> {
        if limit == 0 || depth > 32 {
            return Vec::new();
        }
        match expr {
            Expr::Empty => vec![String::new()],
            Expr::Literal(lit) => vec![lit.clone()],
            Expr::Sequence(items) => {
                let mut acc = vec![String::new()];
                for item in items {
                    let parts = self.sample_expr(item, limit, depth + 1);
                    if parts.is_empty() {
                        return Vec::new();
                    }
                    let mut next = Vec::new();
                    'outer: for prefix in &acc {
                        for part in &parts {
                            next.push(format!("{prefix}{part}"));
                            if next.len() >= limit {
                                break 'outer;
                            }
                        }
                    }
                    acc = next;
                }
                acc
            }
            Expr::Alternative(alts) => {
                let mut out = Vec::new();
                for alt in alts {
                    if out.len() >= limit {
                        break;
                    }
                    let rem = limit - out.len();
                    out.extend(self.sample_expr(alt, rem, depth + 1));
                }
                out
            }
            Expr::Optional(alts) => {
                let mut out = vec![String::new()];
                for alt in alts {
                    if out.len() >= limit {
                        break;
                    }
                    let rem = limit - out.len();
                    out.extend(self.sample_expr(alt, rem, depth + 1));
                }
                out
            }
            Expr::RuleRef(name) => {
                if let Some(rule_expr) = self.rules.get(name) {
                    self.sample_expr(rule_expr, limit, depth + 1)
                } else {
                    Vec::new()
                }
            }
            Expr::SlotRef(name) => match self.lists.get(name) {
                Some(SlotList::Values(items)) => {
                    let mut out = Vec::new();
                    for item in items {
                        if out.len() >= limit {
                            break;
                        }
                        let rem = limit - out.len();
                        out.extend(self.sample_expr(&item.pattern, rem, depth + 1));
                    }
                    out
                }
                Some(SlotList::Range { from, to }) => {
                    (*from..=*to).take(limit).map(|n| n.to_string()).collect()
                }
                Some(SlotList::Wildcard) | None => Vec::new(),
            },
        }
    }
}

/// Parse a `hassil` sentence / rule / value pattern string into an `Expr` AST.
pub fn parse_expression(src: &str) -> Result<Expr, CoreError> {
    let chars: Vec<char> = src.chars().collect();
    let mut pos = 0usize;
    let expr = parse_alternatives(&chars, &mut pos, None)?;
    if pos != chars.len() {
        return Err(CoreError::Parse(format!(
            "unexpected trailing token '{}' in hassil expression '{src}'",
            chars[pos]
        )));
    }
    Ok(expr)
}

fn parse_alternatives(
    chars: &[char],
    pos: &mut usize,
    stop: Option<char>,
) -> Result<Expr, CoreError> {
    let mut alts = Vec::new();
    loop {
        alts.push(parse_sequence(chars, pos, stop)?);
        if *pos < chars.len() && chars[*pos] == '|' {
            *pos += 1;
        } else {
            break;
        }
    }
    if alts.len() == 1 {
        Ok(alts.pop().unwrap())
    } else {
        Ok(Expr::Alternative(alts))
    }
}

fn parse_sequence(chars: &[char], pos: &mut usize, stop: Option<char>) -> Result<Expr, CoreError> {
    let mut items = Vec::new();
    let mut literal = String::new();

    let flush_lit = |lit: &mut String, items: &mut Vec<Expr>| {
        if !lit.is_empty() {
            items.push(Expr::Literal(std::mem::take(lit)));
        }
    };

    while *pos < chars.len() {
        let ch = chars[*pos];
        if Some(ch) == stop || ch == '|' {
            break;
        }
        match ch {
            '(' => {
                flush_lit(&mut literal, &mut items);
                *pos += 1;
                let inner = parse_alternatives(chars, pos, Some(')'))?;
                if *pos >= chars.len() || chars[*pos] != ')' {
                    return Err(CoreError::Parse("unclosed '(' in hassil expression".into()));
                }
                *pos += 1;
                items.push(inner);
            }
            '[' => {
                flush_lit(&mut literal, &mut items);
                *pos += 1;
                let inner = parse_alternatives(chars, pos, Some(']'))?;
                if *pos >= chars.len() || chars[*pos] != ']' {
                    return Err(CoreError::Parse("unclosed '[' in hassil expression".into()));
                }
                *pos += 1;
                let opt = match inner {
                    Expr::Alternative(alts) => Expr::Optional(alts),
                    other => Expr::Optional(vec![other]),
                };
                items.push(opt);
            }
            '<' => {
                flush_lit(&mut literal, &mut items);
                *pos += 1;
                let name = read_until(chars, pos, '>')?;
                if name.is_empty() {
                    return Err(CoreError::Parse("empty rule reference '<>'".into()));
                }
                items.push(Expr::RuleRef(name));
            }
            '{' => {
                flush_lit(&mut literal, &mut items);
                *pos += 1;
                let name = read_until(chars, pos, '}')?;
                if name.is_empty() {
                    return Err(CoreError::Parse("empty slot reference '{}'".into()));
                }
                items.push(Expr::SlotRef(name));
            }
            '\\' => {
                *pos += 1;
                if *pos < chars.len() {
                    literal.push(chars[*pos]);
                    *pos += 1;
                }
            }
            ')' | ']' | '>' | '}' => {
                return Err(CoreError::Parse(format!(
                    "unexpected closing delimiter '{ch}' in hassil expression"
                )));
            }
            _ => {
                literal.push(ch);
                *pos += 1;
            }
        }
    }
    flush_lit(&mut literal, &mut items);
    match items.len() {
        0 => Ok(Expr::Empty),
        1 => Ok(items.pop().unwrap()),
        _ => Ok(Expr::Sequence(items)),
    }
}

fn read_until(chars: &[char], pos: &mut usize, delim: char) -> Result<String, CoreError> {
    let mut out = String::new();
    while *pos < chars.len() {
        let ch = chars[*pos];
        *pos += 1;
        if ch == delim {
            return Ok(out.trim().to_string());
        }
        out.push(ch);
    }
    Err(CoreError::Parse(format!(
        "unclosed delimiter expecting '{delim}' in hassil expression"
    )))
}
