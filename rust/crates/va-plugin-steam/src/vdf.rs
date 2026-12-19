//! Pure Rust Valve KeyValues (text VDF/ACF and binary VDF) parsers.
//!
//! Offline, read-only parsers with 100% parity with `core/steam_local.py` and
//! `plugins/steam/adapter.py`:
//! - Text VDF/ACF (`libraryfolders.vdf` modern + legacy formats, `appmanifest_*.acf`)
//! - Binary `appinfo.vdf` (versions `0x07564427`, `0x07564428`, `0x07564429`)
//! - Binary `userdata/*/config/shortcuts.vdf` (Non-Steam game shortcuts)

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// A node in a parsed Valve KeyValues (VDF/ACF) document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VdfNode {
    Map(BTreeMap<String, VdfNode>),
    String(String),
}

impl VdfNode {
    pub fn as_map(&self) -> Option<&BTreeMap<String, VdfNode>> {
        match self {
            Self::Map(map) => Some(map),
            Self::String(_) => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            Self::Map(_) => None,
        }
    }

    /// Exact-case lookup in a map node.
    pub fn get(&self, key: &str) -> Option<&VdfNode> {
        self.as_map()?.get(key)
    }

    /// Case-insensitive lookup in a map node.
    pub fn get_ci(&self, key: &str) -> Option<&VdfNode> {
        let map = self.as_map()?;
        if let Some(exact) = map.get(key) {
            return Some(exact);
        }
        map.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    /// Case-insensitive string field lookup.
    pub fn get_str_ci(&self, key: &str) -> Option<&str> {
        self.get_ci(key)?.as_str()
    }

    /// Case-insensitive nested map lookup.
    pub fn get_map_ci(&self, key: &str) -> Option<&BTreeMap<String, VdfNode>> {
        self.get_ci(key)?.as_map()
    }
}

/// Returns true if a path uses UNC / network prefix (`\\` or `//`).
pub fn is_unc_path(path: &str) -> bool {
    let trimmed = path.trim();
    trimmed.starts_with("\\\\") || trimmed.starts_with("//")
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Str(String),
    LBrace,
    RBrace,
}

fn tokenize_vdf(input: &str) -> Result<Vec<Token>, String> {
    let text = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let mut chars = text.chars().peekable();
    let mut tokens = Vec::new();
    let mut line = 1usize;

    while let Some(&ch) = chars.peek() {
        if ch == '\n' {
            line += 1;
            chars.next();
            continue;
        }
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        // `//` line comment
        if ch == '/' {
            let mut lookahead = chars.clone();
            lookahead.next();
            if lookahead.peek() == Some(&'/') {
                chars.next();
                chars.next();
                for c in chars.by_ref() {
                    if c == '\n' {
                        line += 1;
                        break;
                    }
                }
                continue;
            }
        }
        if ch == '{' {
            chars.next();
            tokens.push(Token::LBrace);
            continue;
        }
        if ch == '}' {
            chars.next();
            tokens.push(Token::RBrace);
            continue;
        }
        if ch == '"' {
            chars.next();
            let mut buf = String::new();
            let mut closed = false;
            while let Some(c) = chars.next() {
                match c {
                    '"' => {
                        closed = true;
                        break;
                    }
                    '\\' => match chars.peek().copied() {
                        Some('\\') => {
                            chars.next();
                            buf.push('\\');
                        }
                        Some('"') => {
                            chars.next();
                            buf.push('"');
                        }
                        Some('n') => {
                            chars.next();
                            buf.push('\n');
                        }
                        Some('t') => {
                            chars.next();
                            buf.push('\t');
                        }
                        Some('r') => {
                            chars.next();
                            buf.push('\r');
                        }
                        Some(_) => {
                            // Preserve literal backslash for unescaped Windows paths like `C:\Steam`.
                            buf.push('\\');
                        }
                        None => {
                            return Err(format!("unterminated escape sequence at line {line}"));
                        }
                    },
                    '\n' => {
                        line += 1;
                        buf.push('\n');
                    }
                    other => buf.push(other),
                }
            }
            if !closed {
                return Err(format!("unterminated quoted string at line {line}"));
            }
            tokens.push(Token::Str(buf));
            continue;
        }

        // Unquoted token (terminated by whitespace, braces, quote, or `//`).
        let mut buf = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_whitespace() || c == '{' || c == '}' || c == '"' {
                break;
            }
            if c == '/' {
                let mut lookahead = chars.clone();
                lookahead.next();
                if lookahead.peek() == Some(&'/') {
                    break;
                }
            }
            buf.push(c);
            chars.next();
        }
        if !buf.is_empty() {
            tokens.push(Token::Str(buf));
        }
    }

    Ok(tokens)
}

fn parse_map_body(
    tokens: &[Token],
    pos: &mut usize,
    expect_closing_brace: bool,
) -> Result<BTreeMap<String, VdfNode>, String> {
    let mut map = BTreeMap::new();
    while *pos < tokens.len() {
        match &tokens[*pos] {
            Token::RBrace => {
                if expect_closing_brace {
                    *pos += 1;
                    return Ok(map);
                }
                return Err("unexpected '}' at top level".into());
            }
            Token::LBrace => {
                return Err("unexpected '{' where key was expected".into());
            }
            Token::Str(key) => {
                let key = key.clone();
                *pos += 1;
                if *pos >= tokens.len() {
                    return Err(format!("missing value for key '{key}'"));
                }
                let val = match &tokens[*pos] {
                    Token::Str(s) => {
                        let s = s.clone();
                        *pos += 1;
                        VdfNode::String(s)
                    }
                    Token::LBrace => {
                        *pos += 1;
                        VdfNode::Map(parse_map_body(tokens, pos, true)?)
                    }
                    Token::RBrace => {
                        return Err(format!("unexpected '}}' while expecting value for '{key}'"));
                    }
                };
                map.insert(key, val);
            }
        }
    }
    if expect_closing_brace {
        return Err("unclosed '{' block in VDF".into());
    }
    Ok(map)
}

/// Parse a Valve KeyValues (text VDF/ACF) document into a `VdfNode::Map`.
pub fn parse_vdf(text: &str) -> Result<VdfNode, String> {
    let tokens = tokenize_vdf(text)?;
    let mut pos = 0;
    let map = parse_map_body(&tokens, &mut pos, false)?;
    Ok(VdfNode::Map(map))
}

/// Parse Steam's `libraryfolders.vdf` (supporting both modern `"path"` maps and legacy numeric-key strings).
///
/// Network / UNC paths (`\\...` or `//...`) are rejected for safety.
pub fn parse_library_folders(text: &str) -> Result<Vec<PathBuf>, String> {
    let root = parse_vdf(text)?;
    let section = root
        .get_ci("libraryfolders")
        .or_else(|| root.get_ci("LibraryFolders"))
        .unwrap_or(&root);
    let Some(map) = section.as_map() else {
        return Err("libraryfolders root is not a map".into());
    };

    let mut numeric_entries: Vec<(u64, &VdfNode)> = Vec::new();
    for (k, v) in map {
        if let Ok(idx) = k.parse::<u64>() {
            numeric_entries.push((idx, v));
        }
    }
    numeric_entries.sort_by_key(|(idx, _)| *idx);

    let mut folders = Vec::new();
    let mut seen = BTreeSet::new();

    for (_, node) in numeric_entries {
        let raw_path = match node {
            // Modern format: "0" { "path" "D:\\SteamLibrary" ... }
            VdfNode::Map(_) => node.get_str_ci("path"),
            // Legacy format: "1" "D:\\SteamLibrary"
            VdfNode::String(s) => Some(s.as_str()),
        };
        let Some(raw) = raw_path else {
            continue;
        };
        let cleaned = raw.trim();
        if cleaned.is_empty() || is_unc_path(cleaned) {
            continue;
        }
        let norm_key = cleaned
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase();
        if seen.insert(norm_key) {
            folders.push(PathBuf::from(cleaned));
        }
    }

    Ok(folders)
}

/// Parsed fields of a Steam `appmanifest_<appid>.acf` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppManifest {
    pub appid: String,
    pub name: String,
    pub installdir: String,
    pub state_flags: Option<u32>,
    pub last_played: Option<u64>,
}

/// Parse a Steam `appmanifest_<appid>.acf` document.
pub fn parse_app_manifest(text: &str) -> Result<AppManifest, String> {
    let root = parse_vdf(text)?;
    let state = root.get_ci("AppState").unwrap_or(&root);
    if state.as_map().is_none() {
        return Err("AppState is not a map".into());
    }

    let appid = state
        .get_str_ci("appid")
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| "missing or invalid numeric 'appid' in appmanifest".to_string())?
        .to_string();

    let name = state
        .get_str_ci("name")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing or empty 'name' in appmanifest".to_string())?
        .to_string();

    let installdir = state
        .get_str_ci("installdir")
        .map(str::trim)
        .unwrap_or("")
        .to_string();

    let state_flags = state
        .get_str_ci("StateFlags")
        .and_then(|s| s.trim().parse::<u32>().ok());

    let last_played = state
        .get_str_ci("LastPlayed")
        .and_then(|s| s.trim().parse::<u64>().ok());

    Ok(AppManifest {
        appid,
        name,
        installdir,
        state_flags,
        last_played,
    })
}

// ---------------------------------------------------------------------------
// Localized alias expansion & binary VDF (`appinfo.vdf` / `shortcuts.vdf`)
// ---------------------------------------------------------------------------

fn paren_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*[（(][^()（）]+[)）]\s*$").unwrap())
}

fn colon_split_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[：:]\s*").unwrap())
}

/// Expand localized Steam game names into searchable aliases (exact mirror of `core/steam_local.py::_expand_localized_aliases`).
pub fn expand_localized_aliases(raw_names: &[String], primary_name: &str) -> Vec<String> {
    let mut aliases = Vec::new();
    let mut seen = BTreeSet::new();
    seen.insert(primary_name.to_lowercase());

    let mut add = |value: &str| {
        let cleaned = value.trim();
        if !cleaned.is_empty() && seen.insert(cleaned.to_lowercase()) {
            aliases.push(cleaned.to_string());
        }
    };

    for raw in raw_names {
        if raw.trim().is_empty() {
            continue;
        }
        add(raw);
        let stripped = paren_suffix_re().replace(raw, "");
        let stripped_trim = stripped.trim();
        if !stripped_trim.is_empty() && stripped_trim != raw {
            add(stripped_trim);
        }
        let target = if stripped_trim.is_empty() {
            raw.as_str()
        } else {
            stripped_trim
        };
        let parts: Vec<&str> = colon_split_re().split(target).collect();
        if parts.len() == 2 && parts.iter().all(|p| p.trim().chars().count() >= 2) {
            for part in parts {
                add(part);
            }
        }
    }

    aliases
}

#[derive(Debug, Clone)]
enum BinVdfVal {
    Map(Vec<(String, BinVdfVal)>),
    Str(String),
    Int32(i32),
    Other,
}

impl BinVdfVal {
    fn as_map(&self) -> Option<&[(String, BinVdfVal)]> {
        match self {
            Self::Map(entries) => Some(entries.as_slice()),
            _ => None,
        }
    }

    fn get_ci(&self, key: &str) -> Option<&BinVdfVal> {
        self.as_map()?
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(s) => Some(s.as_str()),
            _ => None,
        }
    }

    fn as_i32(&self) -> Option<i32> {
        match self {
            Self::Int32(n) => Some(*n),
            _ => None,
        }
    }
}

fn read_u32_le(data: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = data.get(offset..offset + 4)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

fn read_i64_le(data: &[u8], offset: usize) -> Option<i64> {
    let slice: [u8; 8] = data.get(offset..offset + 8)?.try_into().ok()?;
    Some(i64::from_le_bytes(slice))
}

fn read_u64_le(data: &[u8], offset: usize) -> Option<u64> {
    let slice: [u8; 8] = data.get(offset..offset + 8)?.try_into().ok()?;
    Some(u64::from_le_bytes(slice))
}

fn read_cstr(data: &[u8], offset: usize, limit: usize) -> Option<(String, usize)> {
    let slice = data.get(offset..limit)?;
    let nul = slice.iter().position(|&b| b == 0)?;
    let s = String::from_utf8_lossy(&slice[..nul]).into_owned();
    Some((s, offset + nul + 1))
}

fn read_bin_vdf_map(
    data: &[u8],
    mut offset: usize,
    limit: usize,
    str_table: Option<&[String]>,
    depth: usize,
) -> (Vec<(String, BinVdfVal)>, usize) {
    let mut entries = Vec::new();
    if depth > 64 {
        return (entries, limit);
    }
    while offset < limit {
        let tag = data[offset];
        offset += 1;
        if tag == 8 {
            break;
        }
        let key = if let Some(table) = str_table {
            let Some(idx) = read_u32_le(data, offset) else {
                return (entries, limit);
            };
            offset += 4;
            match table.get(idx as usize) {
                Some(s) => s.clone(),
                None => return (entries, limit),
            }
        } else {
            let Some((k, next)) = read_cstr(data, offset, limit) else {
                return (entries, limit);
            };
            offset = next;
            k
        };

        match tag {
            0 => {
                let (child, next) = read_bin_vdf_map(data, offset, limit, str_table, depth + 1);
                offset = next;
                entries.push((key, BinVdfVal::Map(child)));
            }
            1 => {
                let Some((val, next)) = read_cstr(data, offset, limit) else {
                    return (entries, limit);
                };
                offset = next;
                entries.push((key, BinVdfVal::Str(val)));
            }
            2 | 4 | 6 => {
                let Some(raw) = read_u32_le(data, offset) else {
                    return (entries, limit);
                };
                offset += 4;
                entries.push((key, BinVdfVal::Int32(raw as i32)));
            }
            3 => {
                if read_u32_le(data, offset).is_none() {
                    return (entries, limit);
                }
                offset += 4;
                entries.push((key, BinVdfVal::Other));
            }
            5 => {
                // UTF-16LE null-terminated wide string
                let mut units = Vec::new();
                while offset + 2 <= limit {
                    let u = u16::from_le_bytes([data[offset], data[offset + 1]]);
                    offset += 2;
                    if u == 0 {
                        break;
                    }
                    units.push(u);
                }
                let s = String::from_utf16_lossy(&units);
                entries.push((key, BinVdfVal::Str(s)));
            }
            7 => {
                if read_u64_le(data, offset).is_none() {
                    return (entries, limit);
                }
                offset += 8;
                entries.push((key, BinVdfVal::Other));
            }
            _ => return (entries, limit),
        }
    }
    (entries, offset)
}

/// Extract localized aliases for `wanted_appids` from raw `appinfo.vdf` bytes.
pub fn parse_appinfo_localized_bytes(
    data: &[u8],
    wanted_appids: &BTreeSet<u32>,
) -> BTreeMap<u32, Vec<String>> {
    let mut result = BTreeMap::new();
    if wanted_appids.is_empty() || data.len() < 16 {
        return result;
    }

    let Some(magic) = read_u32_le(data, 0) else {
        return result;
    };
    let mut pos = 8usize;
    let mut str_table: Option<Vec<String>> = None;

    if magic == 0x0756_4429 {
        let Some(table_offset_raw) = read_i64_le(data, pos) else {
            return result;
        };
        pos += 8;
        if table_offset_raw <= 0 {
            return result;
        }
        let table_offset = table_offset_raw as usize;
        let Some(count) = read_u32_le(data, table_offset) else {
            return result;
        };
        let mut tpos = table_offset + 4;
        let mut table = Vec::with_capacity((count as usize).min(65536));
        for _ in 0..count {
            let Some((s, next)) = read_cstr(data, tpos, data.len()) else {
                return result;
            };
            table.push(s);
            tpos = next;
        }
        str_table = Some(table);
    } else if !matches!(magic, 0x0756_4427 | 0x0756_4428) {
        return result;
    }

    let header_skip = if matches!(magic, 0x0756_4428 | 0x0756_4429) {
        60usize
    } else {
        40usize
    };

    let mut remaining = wanted_appids.clone();
    while pos + 8 <= data.len() && !remaining.is_empty() {
        let Some(appid) = read_u32_le(data, pos) else {
            break;
        };
        pos += 4;
        if appid == 0 {
            break;
        }
        let Some(size) = read_u32_le(data, pos) else {
            break;
        };
        pos += 4;
        let Some(entry_end) = pos.checked_add(size as usize) else {
            break;
        };
        if entry_end > data.len() {
            break;
        }
        if remaining.remove(&appid) {
            let vdf_start = pos + header_skip;
            if vdf_start < entry_end {
                let (parsed_entries, _) =
                    read_bin_vdf_map(data, vdf_start, entry_end, str_table.as_deref(), 0);
                let parsed = BinVdfVal::Map(parsed_entries);
                if let Some(common) = parsed.get_ci("appinfo").and_then(|v| v.get_ci("common")) {
                    let primary = common
                        .get_ci("name")
                        .and_then(BinVdfVal::as_str)
                        .unwrap_or("");
                    if let Some(localized) = common.get_ci("name_localized") {
                        let raw_names: Vec<String> =
                            ["schinese", "sc_schinese", "tchinese", "english"]
                                .iter()
                                .filter_map(|lang| localized.get_ci(lang)?.as_str())
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .collect();
                        let aliases = expand_localized_aliases(&raw_names, primary);
                        if !aliases.is_empty() {
                            result.insert(appid, aliases);
                        }
                    }
                }
            }
        }
        pos = entry_end;
    }

    result
}

/// Read-only offline reader for Steam's local `appcache/appinfo.vdf`.
pub fn parse_appinfo_localized(
    appinfo_path: &Path,
    wanted_appids: &BTreeSet<u32>,
) -> BTreeMap<u32, Vec<String>> {
    if wanted_appids.is_empty() || !appinfo_path.is_file() {
        return BTreeMap::new();
    }
    let Ok(data) = fs::read(appinfo_path) else {
        return BTreeMap::new();
    };
    parse_appinfo_localized_bytes(&data, wanted_appids)
}

/// Parsed Non-Steam game shortcut from `userdata/*/config/shortcuts.vdf`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NonSteamShortcut {
    pub name: String,
    pub exe: String,
    pub start_dir: String,
    pub short_appid: u32,
    pub long_rungameid: u64,
}

/// Parse binary `shortcuts.vdf` bytes into Non-Steam game shortcuts.
pub fn parse_shortcuts_vdf_bytes(data: &[u8]) -> Result<Vec<NonSteamShortcut>, String> {
    if data.is_empty() {
        return Ok(Vec::new());
    }
    let (root_entries, _) = read_bin_vdf_map(data, 0, data.len(), None, 0);
    let root = BinVdfVal::Map(root_entries);
    let Some(shortcuts_map) = root.get_ci("shortcuts").and_then(BinVdfVal::as_map) else {
        return Ok(Vec::new());
    };

    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for (_, item) in shortcuts_map {
        if item.as_map().is_none() {
            continue;
        }
        let is_hidden = item
            .get_ci("ishidden")
            .and_then(BinVdfVal::as_i32)
            .unwrap_or(0);
        if is_hidden != 0 {
            continue;
        }
        let name = item
            .get_ci("appname")
            .and_then(BinVdfVal::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let raw_exe = item
            .get_ci("exe")
            .and_then(BinVdfVal::as_str)
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .to_string();
        let Some(raw_appid) = item.get_ci("appid").and_then(BinVdfVal::as_i32) else {
            continue;
        };
        if name.is_empty() || is_unc_path(&raw_exe) {
            continue;
        }
        let short_appid = raw_appid as u32;
        let dedup_key = (name.to_lowercase(), short_appid);
        if !seen.insert(dedup_key) {
            continue;
        }
        let long_rungameid = ((short_appid as u64) << 32) | 0x0200_0000;
        let start_dir = item
            .get_ci("startdir")
            .and_then(BinVdfVal::as_str)
            .unwrap_or("")
            .trim()
            .trim_matches('"')
            .to_string();
        found.push(NonSteamShortcut {
            name,
            exe: raw_exe,
            start_dir,
            short_appid,
            long_rungameid,
        });
    }
    Ok(found)
}

/// Read all Non-Steam shortcuts under `<steam_root>/userdata/*/config/shortcuts.vdf`.
pub fn parse_non_steam_shortcuts(steam_root: &Path) -> Vec<NonSteamShortcut> {
    let userdata = steam_root.join("userdata");
    if !userdata.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&userdata) else {
        return Vec::new();
    };
    let mut user_dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|d| d.path()))
        .filter(|p| p.is_dir())
        .collect();
    user_dirs.sort();

    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    for dir in user_dirs {
        let shortcut_file = dir.join("config").join("shortcuts.vdf");
        let Ok(bytes) = fs::read(&shortcut_file) else {
            continue;
        };
        let Ok(items) = parse_shortcuts_vdf_bytes(&bytes) else {
            continue;
        };
        for item in items {
            let key = (item.name.to_lowercase(), item.short_appid);
            if seen.insert(key) {
                found.push(item);
            }
        }
    }
    found
}
