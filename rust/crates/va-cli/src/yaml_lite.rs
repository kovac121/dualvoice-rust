//! Lightweight, zero-dependency YAML subset parser producing `serde_json::Value`.
//!
//! Designed for parsing declarative plugin `tests.yaml` and `intents.yaml` files inside `va-cli`
//! without adding extra crate dependencies.

use serde_json::{Map, Number, Value};

#[derive(Debug, Clone)]
struct Line<'a> {
    indent: usize,
    text: &'a str,
    line_no: usize,
}

/// Parse a YAML document (mappings, sequences, flow collections, scalars) into `serde_json::Value`.
pub fn parse_yaml(input: &str) -> Result<Value, String> {
    let mut lines = Vec::new();
    for (idx, raw) in input.lines().enumerate() {
        let stripped = strip_inline_comment(raw);
        let trimmed_end = stripped.trim_end();
        let trimmed = trimmed_end.trim_start();
        if trimmed.is_empty() || trimmed == "---" || trimmed == "..." {
            continue;
        }
        let indent = trimmed_end.len() - trimmed.len();
        lines.push(Line {
            indent,
            text: trimmed,
            line_no: idx + 1,
        });
    }
    if lines.is_empty() {
        return Ok(Value::Null);
    }
    let mut pos = 0;
    let indent = lines[0].indent;
    parse_block(&lines, &mut pos, indent)
}

fn strip_inline_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => {
                    return &line[..i];
                }
                _ => {}
            }
        }
        i += 1;
    }
    line
}

fn is_seq_item(text: &str) -> bool {
    text == "-" || text.starts_with("- ")
}

fn parse_block(lines: &[Line<'_>], pos: &mut usize, min_indent: usize) -> Result<Value, String> {
    if *pos >= lines.len() || lines[*pos].indent < min_indent {
        return Ok(Value::Null);
    }
    if is_seq_item(lines[*pos].text) {
        parse_sequence(lines, pos, lines[*pos].indent)
    } else if split_key_value(lines[*pos].text).is_some() {
        parse_mapping(lines, pos, lines[*pos].indent)
    } else {
        let text = lines[*pos].text;
        *pos += 1;
        parse_scalar_or_flow(text)
    }
}

fn parse_sequence(lines: &[Line<'_>], pos: &mut usize, seq_indent: usize) -> Result<Value, String> {
    let mut items = Vec::new();
    while *pos < lines.len() {
        let line = &lines[*pos];
        if line.indent < seq_indent || (line.indent == seq_indent && !is_seq_item(line.text)) {
            break;
        }
        if line.indent > seq_indent {
            return Err(format!(
                "line {}: unexpected indentation in sequence",
                line.line_no
            ));
        }

        let after_dash = line.text.strip_prefix('-').unwrap_or("").trim_start();
        let item_indent = line.indent + 2;
        *pos += 1;

        if after_dash.is_empty() {
            if *pos < lines.len() && lines[*pos].indent > seq_indent {
                let child_indent = lines[*pos].indent;
                items.push(parse_block(lines, pos, child_indent)?);
            } else {
                items.push(Value::Null);
            }
        } else if let Some((k, v_part)) = split_key_value(after_dash) {
            let mut map = Map::new();
            let key = unquote_key(k)?;
            let first_val = parse_mapping_value(v_part, lines, pos, item_indent)?;
            map.insert(key, first_val);

            // Consume subsequent mapping entries belonging to this sequence item.
            while *pos < lines.len() {
                let next = &lines[*pos];
                if next.indent < item_indent {
                    break;
                }
                if next.indent > item_indent {
                    return Err(format!(
                        "line {}: unexpected indentation in sequence mapping item",
                        next.line_no
                    ));
                }
                if is_seq_item(next.text) {
                    break;
                }
                let Some((nk, nv_part)) = split_key_value(next.text) else {
                    return Err(format!(
                        "line {}: expected 'key: value' inside mapping",
                        next.line_no
                    ));
                };
                *pos += 1;
                let nkey = unquote_key(nk)?;
                let nval = parse_mapping_value(nv_part, lines, pos, item_indent)?;
                map.insert(nkey, nval);
            }
            items.push(Value::Object(map));
        } else {
            items.push(parse_scalar_or_flow(after_dash)?);
        }
    }
    Ok(Value::Array(items))
}

fn parse_mapping(lines: &[Line<'_>], pos: &mut usize, map_indent: usize) -> Result<Value, String> {
    let mut map = Map::new();
    while *pos < lines.len() {
        let line = &lines[*pos];
        if line.indent < map_indent {
            break;
        }
        if line.indent > map_indent {
            return Err(format!(
                "line {}: unexpected indentation in mapping",
                line.line_no
            ));
        }
        if is_seq_item(line.text) {
            break;
        }
        let Some((k, v_part)) = split_key_value(line.text) else {
            return Err(format!(
                "line {}: expected 'key: value' in mapping, got {:?}",
                line.line_no, line.text
            ));
        };
        *pos += 1;
        let key = unquote_key(k)?;
        let val = parse_mapping_value(v_part, lines, pos, map_indent)?;
        map.insert(key, val);
    }
    Ok(Value::Object(map))
}

fn parse_mapping_value(
    v_part: &str,
    lines: &[Line<'_>],
    pos: &mut usize,
    parent_indent: usize,
) -> Result<Value, String> {
    let trimmed = v_part.trim();
    if trimmed.is_empty() {
        if *pos < lines.len() {
            let next = &lines[*pos];
            // In YAML, block sequences under a mapping key may sit at parent_indent or deeper.
            if next.indent > parent_indent
                || (next.indent == parent_indent && is_seq_item(next.text))
            {
                let child_indent = next.indent;
                return parse_block(lines, pos, child_indent);
            }
        }
        Ok(Value::Null)
    } else {
        parse_scalar_or_flow(trimmed)
    }
}

/// Split a YAML mapping entry into `(key, value)` at the first `:` that is followed by
/// whitespace or end-of-line, ignoring colons inside quotes or flow brackets.
fn split_key_value(text: &str) -> Option<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.saturating_sub(1),
                b':' if depth == 0 => {
                    let at_end = i + 1 == bytes.len();
                    let next_ws = !at_end && bytes[i + 1].is_ascii_whitespace();
                    if at_end || next_ws {
                        let key = text[..i].trim();
                        if key.is_empty() {
                            return None;
                        }
                        let val = if at_end {
                            ""
                        } else {
                            text[i + 1..].trim_start()
                        };
                        return Some((key, val));
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn unquote_key(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        parse_double_quoted(trimmed)
    } else if trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2 {
        Ok(trimmed[1..trimmed.len() - 1].replace("''", "'"))
    } else {
        Ok(trimmed.to_string())
    }
}

fn parse_double_quoted(raw: &str) -> Result<String, String> {
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('/') => out.push('/'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn parse_scalar_or_flow(raw: &str) -> Result<Value, String> {
    let s = raw.trim();
    if s.is_empty() {
        return Ok(Value::Null);
    }
    if s.starts_with('{') && s.ends_with('}') {
        return parse_flow_map(&s[1..s.len() - 1]);
    }
    if s.starts_with('[') && s.ends_with(']') {
        return parse_flow_seq(&s[1..s.len() - 1]);
    }
    if s.starts_with('"') && s.ends_with('"') && s.len() >= 2 {
        return Ok(Value::String(parse_double_quoted(s)?));
    }
    if s.starts_with('\'') && s.ends_with('\'') && s.len() >= 2 {
        return Ok(Value::String(s[1..s.len() - 1].replace("''", "'")));
    }

    match s {
        "null" | "Null" | "NULL" | "~" => return Ok(Value::Null),
        "true" | "True" | "TRUE" => return Ok(Value::Bool(true)),
        "false" | "False" | "FALSE" => return Ok(Value::Bool(false)),
        _ => {}
    }

    if let Ok(n) = s.parse::<i64>() {
        return Ok(Value::Number(Number::from(n)));
    }
    if s.contains('.')
        && let Ok(f) = s.parse::<f64>()
        && let Some(num) = Number::from_f64(f)
    {
        return Ok(Value::Number(num));
    }

    Ok(Value::String(s.to_string()))
}

fn split_flow_items(inner: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let bytes = inner.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let b = bytes[i];
        if in_double {
            if b == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if b == b'"' {
                in_double = false;
            }
        } else if in_single {
            if b == b'\'' {
                if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else {
            match b {
                b'"' => in_double = true,
                b'\'' => in_single = true,
                b'[' | b'{' => depth += 1,
                b']' | b'}' => depth = depth.saturating_sub(1),
                b',' if depth == 0 => {
                    let chunk = inner[start..i].trim();
                    if !chunk.is_empty() {
                        parts.push(chunk);
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        i += 1;
    }

    let tail = inner[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn parse_flow_seq(inner: &str) -> Result<Value, String> {
    let mut out = Vec::new();
    for item in split_flow_items(inner) {
        out.push(parse_scalar_or_flow(item)?);
    }
    Ok(Value::Array(out))
}

fn parse_flow_map(inner: &str) -> Result<Value, String> {
    let mut map = Map::new();
    for entry in split_flow_items(inner) {
        let Some((k, v)) = split_key_value(entry) else {
            return Err(format!("invalid flow mapping entry: {entry:?}"));
        };
        let key = unquote_key(k)?;
        let val = parse_scalar_or_flow(v)?;
        map.insert(key, val);
    }
    Ok(Value::Object(map))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_plugin_tests_yaml() {
        let sample = r#"
schema_version: 1
cases:
  - name: 音量调大三格
    utterance: 帮我把声音调大三格
    context: {}
    expect:
      plugin: core_system
      action: volume_up
      slots: { delta: 3 }
      confirm: false
  - name: 游戏内按中文游戏名关闭游戏触发二次确认
    utterance: 关闭鲁特里一家死了
    context:
      exe_name: roottrees.exe
      is_fullscreen: true
      tags: ["steam:installed", "steam:in_game"]
      facts:
        steam.running_game: 鲁特里一家死了
        steam.running_game_aliases: 鲁特里一家死了|The Roottrees are Dead
    expect:
      plugin: steam
      action: close_game
      confirm: true
      confirm_prompt_contains: "鲁特里一家死了"
"#;
        let parsed = parse_yaml(sample).expect("parse sample");
        assert_eq!(parsed["schema_version"], 1);
        let cases = parsed["cases"].as_array().expect("cases array");
        assert_eq!(cases.len(), 2);
        assert_eq!(cases[0]["expect"]["slots"]["delta"], 3);
        assert_eq!(cases[0]["expect"]["confirm"], false);
        assert_eq!(cases[1]["context"]["tags"][0], "steam:installed");
        assert_eq!(
            cases[1]["context"]["facts"]["steam.running_game_aliases"],
            "鲁特里一家死了|The Roottrees are Dead"
        );
    }
}
