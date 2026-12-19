//! Deterministic text normalization (100% parity with `core/normalize.py`).

use std::collections::BTreeMap;

use crate::contracts::CoreError;
use crate::pinyin::is_cjk;

include!(concat!(env!("OUT_DIR"), "/t2s_table.rs"));

const ACTION_PREFIXES: &[&str] = &[
    "打开",
    "启动",
    "运行",
    "开一下",
    "拉起",
    "激活",
    "切换",
    "切到",
    "关闭",
    "退出",
    "关掉",
    "结束",
    "音量",
    "声音",
    "大声",
    "小声",
    "响",
    "轻",
    "调大",
    "调小",
    "暂停",
    "停一下",
    "播放",
    "继续",
    "下一",
    "上一",
    "切歌",
    "换一首",
    "截屏",
    "截图",
    "截个图",
    "拍一张",
    "保存画面",
    "进入",
    "返回",
    "退回",
    "玩",
    "把",
    "确认",
    "确定",
    "取消",
    "算了",
    "不要",
    "不用",
    "不关了",
    "记住",
    "选择",
    "选",
    "都不是",
    "没有",
];

const INTERJECTION_CHARS: &[char] = &[
    '呃', '额', '嗯', '恩', '啊', '哎', '唉', '诶', '欸', '哦', '噢', '唔',
];
const INTERJECTION_SEPS: &[char] = &[' ', ',', '，', '、', '。', '！', '？', '!', '?', '…'];

const PREFIX_TOKENS: &[&str] = &[
    "那个", "就是", "帮我", "帮忙", "请你", "麻烦", "给我", "呃", "额", "嗯", "恩", "啊", "哎",
    "唉", "诶", "欸", "哦", "噢", "唔", "请",
];
const PREFIX_SEPS: &[char] = &[' ', ',', '，', '、', '…'];

const LAUNCH_VERBS: &[&str] = &[
    "开一下",
    "切换到",
    "打开",
    "启动",
    "运行",
    "拉起",
    "激活",
    "切到",
];
const LAUNCH_HEADS: &[&str] = &[
    "开一下",
    "切换到",
    "打开",
    "启动",
    "运行",
    "拉起",
    "激活",
    "切到",
    "玩",
];
const VERB_FILLERS: &[&str] = &[
    "一下", "那个", "呃", "额", "嗯", "恩", "啊", "哎", "诶", "哦",
];
const SELF_CORRECTION_STOP_VERBS: &[&str] = &["关闭", "退出", "关掉", "结束"];

const TRAILING_PUNCT: &[char] = &['。', '！', '？', '!', '?', '，', ',', '、'];
const MODAL_GENERAL: &[char] = &['吧', '呀', '啊', '啦', '嘛', '哦', '噢', '呢', '哈', '呐'];
const MODAL_NO_BA: &[char] = &['呀', '啊', '啦', '嘛', '哦', '噢', '呢', '哈', '呐'];
const BA_PROTECTED_PREV: &[char] = &['贴', '唱', '网', '酒', '茶', '书', '水', '氧', '咖', '吧'];

const REPLY_LEAD_TOKENS: &[&str] = &[
    "那个", "呃", "额", "嗯", "恩", "啊", "哎", "唉", "诶", "欸", "哦", "噢", "唔",
];

const CONFIRM_WORDS: &[&str] = &[
    "确认", "确定", "是的", "好的", "好", "对", "执行", "关掉", "关闭",
];
const CANCEL_WORDS: &[&str] = &[
    "取消",
    "算了",
    "不要",
    "不关了",
    "不用了",
    "停止",
    "不执行",
    "否",
];

/// Fullwidth ASCII (U+FF01..=U+FF5E) -> ASCII + ideographic space (U+3000) -> ' '.
pub fn translate_width(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        let cp = ch as u32;
        if (0xFF01..=0xFF5E).contains(&cp) {
            out.push(char::from_u32(cp - 0xFEE0).unwrap_or(ch));
        } else if ch == '\u{3000}' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Offline OpenCC `t2s` (Traditional to Simplified Chinese) using compile-time tables.
pub fn traditional_to_simplified(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let char_indices: Vec<(usize, char)> = text.char_indices().collect();
    let n = char_indices.len();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;

    while i < n {
        let (byte_start, ch) = char_indices[i];
        let max_end = (i + T2S_MAX_PHRASE_CHARS).min(n);
        let mut matched = false;
        for end in (i + 2..=max_end).rev() {
            let byte_end = if end < n {
                char_indices[end].0
            } else {
                text.len()
            };
            let slice = &text[byte_start..byte_end];
            if let Ok(idx) = T2S_PHRASES.binary_search_by_key(&slice, |&(k, _)| k) {
                out.push_str(T2S_PHRASES[idx].1);
                i = end;
                matched = true;
                break;
            }
        }
        if matched {
            continue;
        }
        if let Ok(idx) = T2S_CHARS.binary_search_by_key(&ch, |&(k, _)| k) {
            out.push_str(T2S_CHARS[idx].1);
        } else {
            out.push(ch);
        }
        i += 1;
    }
    out
}

fn is_cjk_or_alnum(ch: char) -> bool {
    is_cjk(ch) || ch.is_ascii_alphanumeric()
}

fn starts_with_action_lookahead(s: &str) -> bool {
    for &prefix in ACTION_PREFIXES {
        if s.starts_with(prefix) {
            return true;
        }
    }
    if let Some(rest) = s.strip_prefix('第')
        && let Some(ch) = rest.chars().next()
        && matches!(ch, '一' | '二' | '三' | '1' | '2' | '3')
    {
        return true;
    }
    false
}

/// Mirror of `_LEADING_INTERJECTION`:
/// `^(?:[呃额嗯恩啊哎唉诶欸哦噢唔]+(?:[ ,，、。！？!?…]+))+(?=[\u4e00-\u9fffA-Za-z0-9])`
fn strip_leading_interjection(s: &str) -> &str {
    let mut pos = 0usize;
    let mut best = 0usize;
    loop {
        let start = pos;
        while let Some(ch) = s[pos..].chars().next() {
            if INTERJECTION_CHARS.contains(&ch) {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if pos == start {
            break;
        }
        let sep_start = pos;
        while let Some(ch) = s[pos..].chars().next() {
            if INTERJECTION_SEPS.contains(&ch) {
                pos += ch.len_utf8();
            } else {
                break;
            }
        }
        if pos == sep_start {
            break;
        }
        if let Some(next_ch) = s[pos..].chars().next()
            && is_cjk_or_alnum(next_ch)
        {
            best = pos;
        }
    }
    &s[best..]
}

/// Mirror of `_PREFIX`:
/// `^(?:(?:呃|...|给我)(?:[ ,，、…]*))+` followed by `_ACTION_LOOKAHEAD`.
fn strip_prefix(s: &str) -> &str {
    // Recursive/greedy search finding longest match ending right before an action lookahead.
    // Because regex is greedy from left to right, collect all valid end positions and pick the largest.
    fn explore(s: &str, pos: usize, best: &mut usize, depth: usize) {
        if depth > 32 {
            return;
        }
        if pos > 0 && starts_with_action_lookahead(&s[pos..]) && pos > *best {
            *best = pos;
        }
        let rest = &s[pos..];
        for &tok in PREFIX_TOKENS {
            if let Some(after_tok) = rest.strip_prefix(tok) {
                let mut next = pos + tok.len();
                // Consume zero or more separators; try longest first (greedy).
                let mut sep_positions = vec![next];
                let mut cur = after_tok;
                while let Some(ch) = cur.chars().next() {
                    if PREFIX_SEPS.contains(&ch) {
                        next += ch.len_utf8();
                        cur = &cur[ch.len_utf8()..];
                        sep_positions.push(next);
                    } else {
                        break;
                    }
                }
                for p in sep_positions.into_iter().rev() {
                    explore(s, p, best, depth + 1);
                }
            }
        }
    }

    let mut best = 0usize;
    explore(s, 0, &mut best, 0);
    &s[best..]
}

/// Mirror of `_VERB_FILLER`:
/// `^(打开|启动|运行|开一下|拉起|激活|切换到|切到)(?:[ ,，、]*(?:一下|那个|呃|额|嗯|恩|啊|哎|诶|哦))+(?=[ ]*[\u4e00-\u9fffA-Za-z0-9])`
fn strip_verb_filler(s: &str) -> String {
    for &verb in LAUNCH_VERBS {
        if let Some(after_verb) = s.strip_prefix(verb) {
            let mut pos = 0usize;
            let mut best = 0usize;
            loop {
                let mut p = pos;
                while let Some(ch) = after_verb[p..].chars().next() {
                    if matches!(ch, ' ' | ',' | '，' | '、') {
                        p += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                let mut matched_filler = None;
                for &f in VERB_FILLERS {
                    if after_verb[p..].starts_with(f) {
                        matched_filler = Some(f);
                        break;
                    }
                }
                if let Some(f) = matched_filler {
                    pos = p + f.len();
                    let rem = after_verb[pos..].trim_start_matches(' ');
                    if let Some(next_ch) = rem.chars().next()
                        && is_cjk_or_alnum(next_ch)
                    {
                        best = pos;
                    }
                } else {
                    break;
                }
            }
            if best > 0 {
                let tail = after_verb[best..].trim_start_matches(' ');
                if SELF_CORRECTION_STOP_VERBS
                    .iter()
                    .any(|&stop| tail.starts_with(stop) && tail.len() > stop.len())
                {
                    return tail.to_string();
                }
                return format!("{verb}{}", &after_verb[best..]);
            }
            break;
        }
    }
    s.to_string()
}

fn strip_trailing_punct(s: &str) -> &str {
    s.trim_end_matches(|ch: char| TRAILING_PUNCT.contains(&ch))
}

fn starts_with_launch_head(s: &str) -> bool {
    LAUNCH_HEADS.iter().any(|&h| s.starts_with(h))
}

fn is_exact_launch_head(s: &str) -> bool {
    LAUNCH_HEADS.contains(&s)
}

fn trim_modal_seps_end(s: &str) -> &str {
    s.trim_end_matches([' ', ',', '，', '、'])
}

/// Mirror of `_TRAILING_MODAL_GENERAL`: `(?:[ ,，、]*[吧呀啊啦嘛哦噢呢哈呐]+)+$`
fn strip_trailing_modal_general(s: &str) -> &str {
    let mut cur = s;
    loop {
        let stripped = cur.trim_end_matches(|ch: char| MODAL_GENERAL.contains(&ch));
        if stripped.len() == cur.len() {
            break;
        }
        cur = trim_modal_seps_end(stripped);
    }
    cur
}

/// Mirror of `_TRAILING_MODAL_LAUNCH`:
/// `(?:(?:[ ,，、]*一下(?:[吧呀啊啦嘛哦噢呢哈呐]+)?)|(?:[ ,，、]*[呀啊啦嘛哦噢呢哈呐]+)|(?:(?<=[^\s贴唱网酒茶书水氧咖吧])[ ,，、]*吧))+$`
fn strip_trailing_modal_launch(s: &str) -> &str {
    let mut cur = s;
    loop {
        // Branch 1: `[ ,，、]*一下(?:[吧呀啊啦嘛哦噢呢哈呐]+)?$`
        let no_tail_modal = cur.trim_end_matches(|ch: char| MODAL_GENERAL.contains(&ch));
        if let Some(before_yixia) = no_tail_modal.strip_suffix("一下") {
            cur = trim_modal_seps_end(before_yixia);
            continue;
        }
        // Branch 2: `[ ,，、]*[呀啊啦嘛哦噢呢哈呐]+$`
        let no_non_ba = cur.trim_end_matches(|ch: char| MODAL_NO_BA.contains(&ch));
        if no_non_ba.len() < cur.len() {
            cur = trim_modal_seps_end(no_non_ba);
            continue;
        }
        // Branch 3: `(?<=[^\s贴唱网酒茶书水氧咖吧])[ ,，、]*吧$`
        if let Some(before_ba) = cur.strip_suffix('吧') {
            let before_seps = trim_modal_seps_end(before_ba);
            if let Some(prev_ch) = before_seps.chars().next_back()
                && !prev_ch.is_whitespace()
                && !BA_PROTECTED_PREV.contains(&prev_ch)
            {
                cur = before_seps;
                continue;
            }
        }
        break;
    }
    cur
}

fn chinese_digit(ch: char) -> Option<u32> {
    match ch {
        '零' => Some(0),
        '一' => Some(1),
        '二' | '两' => Some(2),
        '三' => Some(3),
        '四' => Some(4),
        '五' => Some(5),
        '六' => Some(6),
        '七' => Some(7),
        '八' => Some(8),
        '九' => Some(9),
        _ => None,
    }
}

fn parse_canonical_chinese_int(text: &str) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() == 1
        && let Some(d) = chinese_digit(chars[0])
    {
        return Some(d.to_string());
    }
    if let Some(ten_pos) = chars.iter().position(|&c| c == '十') {
        if chars.iter().filter(|&&c| c == '十').count() != 1 {
            return None;
        }
        let high = match ten_pos {
            0 => 1,
            1 => {
                let d = chinese_digit(chars[0])?;
                if d == 0 {
                    return None;
                }
                d
            }
            _ => return None,
        };
        let low = match chars.len() - ten_pos - 1 {
            0 => 0,
            1 => {
                let c = chars[ten_pos + 1];
                if c == '两' {
                    return None;
                }
                let d = chinese_digit(c)?;
                if d == 0 {
                    return None;
                }
                d
            }
            _ => return None,
        };
        return Some((high * 10 + low).to_string());
    }
    None
}

fn is_chinese_num_char(ch: char) -> bool {
    matches!(
        ch,
        '零' | '一' | '二' | '两' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十' | '百'
    )
}

/// Mirror of `_NUMBER = re.compile(r'(?P<verb>音量调[大小])(?P<number>[零一二两三四五六七八九十百]+)(?=格)')`
fn replace_volume_numbers(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut idx = 0usize;
    while idx < s.len() {
        let rem = &s[idx..];
        let matched_verb = if rem.starts_with("音量调大") {
            Some("音量调大")
        } else if rem.starts_with("音量调小") {
            Some("音量调小")
        } else {
            None
        };
        if let Some(verb) = matched_verb {
            let after_verb = &rem[verb.len()..];
            let mut num_len = 0usize;
            for ch in after_verb.chars() {
                if is_chinese_num_char(ch) {
                    num_len += ch.len_utf8();
                } else {
                    break;
                }
            }
            if num_len > 0 && after_verb[num_len..].starts_with('格') {
                let num_str = &after_verb[..num_len];
                out.push_str(verb);
                if let Some(parsed) = parse_canonical_chinese_int(num_str) {
                    out.push_str(&parsed);
                } else {
                    out.push_str(num_str);
                }
                idx += verb.len() + num_len;
                continue;
            }
        }
        let ch = rem.chars().next().unwrap();
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

/// Clean short voice confirmation/choice replies (mirror of `core/normalize.py::strip_reply_fillers`).
pub fn strip_reply_fillers(text: &str) -> String {
    let width = translate_width(text);
    let mut cleaned: String = width
        .chars()
        .filter(|ch| {
            !ch.is_whitespace()
                && !matches!(ch, '，' | '。' | '！' | '？' | '!' | '?' | ',' | '、' | '…')
        })
        .collect();
    if cleaned.is_empty() {
        return String::new();
    }

    // Strip leading reply fillers (only keep result if nonempty)
    let mut lead = cleaned.as_str();
    loop {
        let mut advanced = false;
        for &tok in REPLY_LEAD_TOKENS {
            if let Some(rest) = lead.strip_prefix(tok) {
                lead = rest;
                advanced = true;
                break;
            }
        }
        if !advanced {
            break;
        }
    }
    if !lead.is_empty() {
        cleaned = lead.to_string();
    }

    let tail = cleaned.trim_end_matches(|ch: char| MODAL_GENERAL.contains(&ch));
    if !tail.is_empty() {
        cleaned = tail.to_string();
    }
    cleaned
}

pub fn is_confirm_utterance(text: &str) -> bool {
    let compact = strip_reply_fillers(text);
    CONFIRM_WORDS.contains(&compact.as_str())
}

pub fn is_cancel_utterance(text: &str) -> bool {
    let compact = strip_reply_fillers(text);
    CANCEL_WORDS.contains(&compact.as_str())
}

/// Normalize text with default offline Traditional->Simplified conversion and no aliases.
pub fn normalize(text: &str) -> String {
    normalize_with_options(text, None, traditional_to_simplified)
        .expect("built-in t2s converter is idempotent")
}

/// Normalize text with optional whole-target launch aliases (validated against chained/dirty aliases).
pub fn normalize_with_aliases(
    text: &str,
    aliases: &BTreeMap<String, String>,
) -> Result<String, CoreError> {
    normalize_with_options(text, Some(aliases), traditional_to_simplified)
}

/// Normalize text with custom converter and optional aliases.
pub fn normalize_with_options<F>(
    text: &str,
    aliases: Option<&BTreeMap<String, String>>,
    converter: F,
) -> Result<String, CoreError>
where
    F: Fn(&str) -> String,
{
    let step1 = translate_width(text).trim().to_string();
    let converted = converter(&step1);
    if converter(&converted) != converted {
        return Err(CoreError::Validation(
            "converter must return idempotent strings".into(),
        ));
    }
    let mut result = translate_width(&converted).trim().to_string();
    result = strip_leading_interjection(&result).to_string();
    result = strip_prefix(&result).to_string();
    result = strip_verb_filler(&result);

    let no_punct = strip_trailing_punct(&result).trim().to_string();
    if !no_punct.is_empty() {
        result = no_punct;
    }

    if starts_with_launch_head(&result) {
        let candidate = strip_trailing_modal_launch(&result).trim().to_string();
        if !candidate.is_empty() && !is_exact_launch_head(&candidate) {
            result = candidate;
        }
    } else {
        let candidate = strip_trailing_modal_general(&result).trim().to_string();
        if !candidate.is_empty() {
            result = candidate;
        }
    }

    if let Some(configured) = aliases {
        for (key, value) in configured {
            if key.is_empty() || value.is_empty() {
                return Err(CoreError::Validation(
                    "aliases must contain nonempty strings".into(),
                ));
            }
            if key != translate_width(key).trim() || value != translate_width(value).trim() {
                return Err(CoreError::Validation(
                    "aliases must use normalized width and spacing".into(),
                ));
            }
            if converter(key) != *key || converter(value) != *value {
                return Err(CoreError::Validation(
                    "aliases must use simplified Chinese".into(),
                ));
            }
            if let Some(chained) = configured.get(value)
                && chained != value
            {
                return Err(CoreError::Validation(
                    "chained aliases are unsupported".into(),
                ));
            }
        }
    }

    for verb in ["打开", "启动"] {
        if let Some(raw_target) = result.strip_prefix(verb) {
            let target = raw_target.trim();
            let mapped = aliases
                .and_then(|cfg| cfg.get(target))
                .map(String::as_str)
                .unwrap_or(target);
            result = format!("{verb}{mapped}");
            break;
        }
    }

    Ok(replace_volume_numbers(&result))
}
