//! Build-time distilled offline Steam nickname table (`app_id -> 中文外号/简称`).
//!
//! The static TSV is generated at development/release time by
//! `scripts/generate_steam_nicknames.py`, embedded with `include_str!`, and kept under
//! 200 KB for 3000–5000 top Steam titles. Runtime performs ZERO network I/O, ZERO disk
//! reads, and NEVER writes user configuration or `aliases.json`.

use std::collections::HashMap;
use std::sync::OnceLock;

pub const STEAM_NICKNAMES_TSV: &str = include_str!("../data/steam_nicknames.tsv");
pub const STEAM_NICKNAMES_BYTE_LEN: usize = STEAM_NICKNAMES_TSV.len();
pub const STEAM_NICKNAMES_MIN_ENTRIES: usize = 3000;
pub const STEAM_NICKNAMES_MAX_ENTRIES: usize = 5000;
pub const STEAM_NICKNAMES_MAX_BYTES: usize = 200 * 1024;

type NicknameTable = HashMap<&'static str, Vec<&'static str>>;

fn table() -> &'static NicknameTable {
    static TABLE: OnceLock<NicknameTable> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut map = HashMap::new();
        for line in STEAM_NICKNAMES_TSV.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Some((appid, rest)) = line.split_once('\t') else {
                continue;
            };
            let appid = appid.trim();
            if appid.is_empty() {
                continue;
            }
            let aliases: Vec<&'static str> = rest
                .split('|')
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .collect();
            if !aliases.is_empty() {
                map.insert(appid, aliases);
            }
        }
        map
    })
}

/// Look up the static nickname/alias slice for a Steam AppID.
pub fn steam_nicknames_for_appid(appid: &str) -> &'static [&'static str] {
    table().get(appid.trim()).map(Vec::as_slice).unwrap_or(&[])
}

/// Convenience owned-list wrapper matching the legacy `builtin_game_nicknames` signature.
pub fn steam_nicknames_vec(appid: &str) -> Vec<&'static str> {
    steam_nicknames_for_appid(appid).to_vec()
}

/// Number of embedded Steam AppID entries (lazily parsed, deterministic).
pub fn steam_nickname_entry_count() -> usize {
    table().len()
}

/// Size of the embedded static TSV payload in bytes.
pub const fn steam_nickname_table_bytes() -> usize {
    STEAM_NICKNAMES_BYTE_LEN
}
