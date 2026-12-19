//! Built-in Steam L2 plugin adapter (pure Rust VDF/ACF parsing, game matching,
//! window-aware probing, and safe parameter-array game control).

pub mod adapter;
pub mod local;
pub mod nicknames;
pub mod vdf;

pub const CRATE_NAME: &str = "va-plugin-steam";
pub const CORE_CRATE_NAME: &str = va_core::CRATE_NAME;

pub use adapter::{
    SteamPluginAdapter, load_plugin_router_with_builtin_adapters,
    load_plugins_with_builtin_adapters, load_plugins_with_steam_locator,
};
pub use local::{
    GameMatch, GameMatchOutcome, RunningGameInfo, StaticSteamLocator, SteamGame, SteamLocator,
    SteamRegistryInfo, WindowsSteamLocator, builtin_game_nicknames, detect_running_game,
    display_name_for, enumerate_steam_app_entries, is_non_game_exe, match_games,
    matches_game_query, normalize_windows_fs_path, path_under, pinyin_full, pinyin_initials,
    resolve_game, same_windows_path, scan_steam_games, steam_hotwords_from_library,
};
pub use nicknames::{
    STEAM_NICKNAMES_MAX_BYTES, STEAM_NICKNAMES_MAX_ENTRIES, STEAM_NICKNAMES_MIN_ENTRIES,
    STEAM_NICKNAMES_TSV, steam_nickname_entry_count, steam_nickname_table_bytes,
    steam_nicknames_for_appid, steam_nicknames_vec,
};
pub use vdf::{
    AppManifest, NonSteamShortcut, VdfNode, expand_localized_aliases, is_unc_path,
    parse_app_manifest, parse_appinfo_localized, parse_appinfo_localized_bytes,
    parse_library_folders, parse_non_steam_shortcuts, parse_shortcuts_vdf_bytes, parse_vdf,
};
