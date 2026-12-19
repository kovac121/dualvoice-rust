//! Deterministic 2-clause compound command splitting (`然后 / 顺便 / 并 / 再`).
//!
//! Compound execution is intentionally conservative:
//! - At most two clauses (`MAX_COMPOUND_STEPS = 2`) are ever accepted.
//! - Only one top-level clause boundary is evaluated; a third clause fails closed.
//! - Callers stop immediately when a clause requires high-risk confirmation, is ambiguous,
//!   or fails, and NEVER auto-confirm high-risk actions inside a compound utterance.

pub const MAX_COMPOUND_STEPS: usize = 2;

/// Canonical conjunction tokens recognized between two spoken clauses.
pub const COMPOUND_CONJUNCTIONS: &[&str] = &["然后", "顺便", "并且", "并", "再"];

fn trim_clause(raw: &str) -> String {
    raw.trim()
        .trim_matches(|ch: char| matches!(ch, ',' | '，' | '。' | '；' | ';' | '、' | '：' | ':'))
        .trim()
        .to_string()
}

fn char_count(text: &str) -> usize {
    text.chars().count()
}

fn followed_by_followup_modifier(rest: &str) -> bool {
    let first = rest.chars().next();
    matches!(
        first,
        Some(
            '大' | '小'
                | '高'
                | '低'
                | '多'
                | '少'
                | '快'
                | '慢'
                | '点'
                | '次'
                | '见'
                | '说'
                | '来'
                | '试'
                | '一'
                | '也'
                | '不'
        )
    )
}

fn is_real_conjunction(full: &str, idx: usize, delim: &str) -> bool {
    let left = trim_clause(&full[..idx]);
    let rest = &full[idx + delim.len()..];
    let right = trim_clause(rest);
    if char_count(&left) < 2 || char_count(&right) < 2 {
        return false;
    }
    match delim {
        "再" => {
            if followed_by_followup_modifier(rest.trim_start()) {
                return false;
            }
            if left.ends_with("音量")
                || left.ends_with("声音")
                || left.ends_with("调")
                || left.ends_with("把")
            {
                return false;
            }
            true
        }
        "并" => {
            if left.ends_with('合')
                || left.ends_with('兼')
                || left.ends_with('吞')
                || left.ends_with('排')
                || left.ends_with('行')
            {
                return false;
            }
            !right.starts_with('非')
        }
        _ => true,
    }
}

/// Split an utterance into top-level clauses using deterministic conjunctions.
///
/// Returns at least one clause (the trimmed original text when no conjunction applies).
/// Callers must reject outputs longer than [`MAX_COMPOUND_STEPS`].
pub fn split_compound_clauses(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let mut clauses: Vec<String> = Vec::new();
    let mut segment_start = 0usize;
    let bytes = trimmed.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        let rest = &trimmed[i..];
        let matched = COMPOUND_CONJUNCTIONS
            .iter()
            .find(|&&delim| rest.starts_with(delim));
        if let Some(&delim) = matched
            && is_real_conjunction(trimmed, i, delim)
        {
            let left = trim_clause(&trimmed[segment_start..i]);
            if !left.is_empty() {
                clauses.push(left);
            }
            segment_start = i + delim.len();
            i = segment_start;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        i += ch.len_utf8();
    }

    let tail = trim_clause(&trimmed[segment_start..]);
    if !tail.is_empty() {
        clauses.push(tail);
    }
    if clauses.is_empty() {
        clauses.push(trimmed.to_string());
    }
    clauses
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_common_compound_commands() {
        assert_eq!(
            split_compound_clauses("打开记事本然后音量调大两格"),
            vec!["打开记事本", "音量调大两格"]
        );
        assert_eq!(split_compound_clauses("暂停并静音"), vec!["暂停", "静音"]);
        assert_eq!(
            split_compound_clauses("把游戏声音小一点再截图"),
            vec!["把游戏声音小一点", "截图"]
        );
        assert_eq!(
            split_compound_clauses("打开浏览器顺便暂停"),
            vec!["打开浏览器", "暂停"]
        );
    }

    #[test]
    fn does_not_split_followup_modifiers_or_single_clause() {
        assert_eq!(split_compound_clauses("音量再大一点"), vec!["音量再大一点"]);
        assert_eq!(split_compound_clauses("音量调大两格"), vec!["音量调大两格"]);
        assert_eq!(split_compound_clauses("再大点"), vec!["再大点"]);
        assert_eq!(split_compound_clauses(""), Vec::<String>::new());
    }

    #[test]
    fn detects_too_many_clauses() {
        let clauses = split_compound_clauses("打开记事本然后暂停并截图");
        assert_eq!(clauses.len(), 3);
        assert!(clauses.len() > MAX_COMPOUND_STEPS);
    }
}
