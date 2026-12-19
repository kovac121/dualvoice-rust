//! Windows OS integration (`SystemController`, discovery, window recovery, hardware scancode input, and SAPI TTS).

pub mod audio_session;
pub mod com;
pub mod discovery;
pub mod hotkey;
pub mod input;
pub mod sapi_tts;
pub mod window;

pub const CRATE_NAME: &str = "va-os-win";
pub const CORE_CRATE_NAME: &str = va_core::CRATE_NAME;

pub use audio_session::{
    BROWSER_PROCESS_EXES, CHAT_PROCESS_EXES, MUSIC_PROCESS_EXES, adjust_app_volume,
    normalize_volume_target, session_matches_target,
};
pub use com::{
    ShortcutInfo, expand_env_vars, parse_command_executable, resolve_shortcut,
    tokenize_command_line,
};
pub use discovery::{
    CachedDiscovery, WindowsDiscoveryPort, default_browser_entry, parse_display_icon_exe,
};
pub use hotkey::{
    HotkeyClockFn, HotkeyEventCallback, HotkeyPttConfig, HotkeyPttEvent, HotkeyPttMachine,
    KeyStateSource, PttHotkeyWatcher, Win32KeyStateSource,
};
pub use input::{
    KeySpec, build_chord_inputs, build_key_sequence_inputs, build_vk_tap_inputs, make_key_input,
    normalize_key, parse_key, send_keys, send_media, send_volume,
};
pub use sapi_tts::{
    SAPI_SAMPLE_RATE, SapiTtsBackend, SapiTtsConfig, SapiVoiceInfo, list_sapi_voices,
    wrap_pcm16_wav,
};
pub use window::{
    LastAction, SECURITY_MANDATORY_MEDIUM_RID, WindowsSystemController, current_process_elevated,
    current_process_integrity_rid, current_process_is_low_integrity, is_process_elevated,
    is_safe_executable, is_uwp_argv, normalize_windows_separators, query_process_exe_path,
};
