//! Per-process WASAPI audio session volume control (`ISimpleAudioVolume`).
//!
//! Supports semantic voice targets such as `"game"` (foreground game process),
//! `"music"` (Spotify / QQ Music / NetEase Cloud Music / etc.), `"browser"`, and `"chat"`.
//! Pure matching helpers are unit tested without touching audio hardware.

use va_core::contracts::CoreError;

pub const MUSIC_PROCESS_EXES: &[&str] = &[
    "spotify.exe",
    "qqmusic.exe",
    "cloudmusic.exe",
    "netease cloud music.exe",
    "foobar2000.exe",
    "musicbee.exe",
    "aimp.exe",
    "itunes.exe",
    "applemusic.exe",
    "kugou.exe",
    "kugou music.exe",
    "sodamusic.exe",
];

pub const CHAT_PROCESS_EXES: &[&str] = &[
    "wechat.exe",
    "weixin.exe",
    "qq.exe",
    "discord.exe",
    "telegram.exe",
    "slack.exe",
    "teams.exe",
    "ms-teams.exe",
    "kook.exe",
    "yy.exe",
    "dingtalk.exe",
    "feishu.exe",
];

pub const BROWSER_PROCESS_EXES: &[&str] = &[
    "chrome.exe",
    "msedge.exe",
    "firefox.exe",
    "brave.exe",
    "opera.exe",
    "vivaldi.exe",
    "360se.exe",
    "360chrome.exe",
    "qqbrowser.exe",
    "sogouexplorer.exe",
    "ucbrowser.exe",
];

const NON_GAME_FOREGROUND_EXES: &[&str] = &[
    "explorer.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "searchhost.exe",
    "shellexperiencehost.exe",
    "taskmgr.exe",
    "applicationframehost.exe",
];

/// Normalize a spoken/CLI target to its canonical semantic role.
pub fn normalize_volume_target(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "game" | "游戏" => Some("game"),
        "music" | "音乐" => Some("music"),
        "browser" | "浏览器" => Some("browser"),
        "chat" | "聊天" => Some("chat"),
        _ => None,
    }
}

/// Pure predicate deciding whether a WASAPI session process belongs to a semantic target.
pub fn session_matches_target(process_exe: &str, target: &str, foreground_exe: &str) -> bool {
    let exe = process_exe.trim().to_ascii_lowercase();
    if exe.is_empty() {
        return false;
    }
    let foreground = foreground_exe.trim().to_ascii_lowercase();
    match normalize_volume_target(target) {
        Some("game") => {
            !foreground.is_empty()
                && !NON_GAME_FOREGROUND_EXES.contains(&foreground.as_str())
                && exe == foreground
        }
        Some("music") => MUSIC_PROCESS_EXES.contains(&exe.as_str()),
        Some("browser") => BROWSER_PROCESS_EXES.contains(&exe.as_str()),
        Some("chat") => CHAT_PROCESS_EXES.contains(&exe.as_str()),
        _ => false,
    }
}

/// Adjust all matching WASAPI audio sessions for `target` by `delta` volume steps (10% each).
pub fn adjust_app_volume(target: &str, delta: i32) -> bool {
    if delta == 0 || delta.abs() > 10 {
        return false;
    }
    let Some(role) = normalize_volume_target(target) else {
        return false;
    };
    let controller = crate::window::WindowsSystemController::new();
    let foreground_exe =
        <crate::window::WindowsSystemController as va_core::contracts::SystemController>::foreground_window(&controller)
            .exe_name;
    adjust_app_volume_with_foreground(role, delta, &foreground_exe).unwrap_or(false)
}

fn adjust_app_volume_with_foreground(
    target: &str,
    delta: i32,
    foreground_exe: &str,
) -> Result<bool, CoreError> {
    #[cfg(windows)]
    {
        win_impl::adjust_app_volume_win32(target, delta, foreground_exe)
    }
    #[cfg(not(windows))]
    {
        let _ = (target, delta, foreground_exe);
        Err(CoreError::Io(
            "per-process WASAPI volume is only supported on Windows".into(),
        ))
    }
}

#[cfg(windows)]
mod win_impl {
    use super::session_matches_target;
    use va_core::contracts::CoreError;
    use windows::Win32::Media::Audio::{
        IAudioSessionControl2, IAudioSessionManager2, IMMDeviceEnumerator, ISimpleAudioVolume,
        MMDeviceEnumerator, eMultimedia, eRender,
    };
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows_core::Interface;

    use crate::com::ComGuard;
    use crate::window::{query_process_exe_path, win_path_name_lower};

    pub fn adjust_app_volume_win32(
        target: &str,
        delta: i32,
        foreground_exe: &str,
    ) -> Result<bool, CoreError> {
        let _com = ComGuard::init_sta().map_err(CoreError::Io)?;
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(|e| {
                    CoreError::Io(format!("CoCreateInstance(MMDeviceEnumerator): {e}"))
                })?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eMultimedia)
                .map_err(|e| CoreError::Io(format!("GetDefaultAudioEndpoint: {e}")))?;
            let manager: IAudioSessionManager2 = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| CoreError::Io(format!("Activate(IAudioSessionManager2): {e}")))?;
            let sessions = manager
                .GetSessionEnumerator()
                .map_err(|e| CoreError::Io(format!("GetSessionEnumerator: {e}")))?;
            let count = sessions
                .GetCount()
                .map_err(|e| CoreError::Io(format!("GetSessionCount: {e}")))?;

            let mut adjusted = 0usize;
            for idx in 0..count {
                let Ok(control) = sessions.GetSession(idx) else {
                    continue;
                };
                let Ok(control2) = control.cast::<IAudioSessionControl2>() else {
                    continue;
                };
                let Ok(pid) = control2.GetProcessId() else {
                    continue;
                };
                if pid == 0 {
                    continue;
                }
                let Some(exe_path) = query_process_exe_path(pid) else {
                    continue;
                };
                let exe_name = win_path_name_lower(&exe_path);
                if !session_matches_target(&exe_name, target, foreground_exe) {
                    continue;
                }
                let Ok(volume) = control.cast::<ISimpleAudioVolume>() else {
                    continue;
                };
                let current = volume.GetMasterVolume().unwrap_or(1.0f32);
                let step = (delta as f32) * 0.1;
                let next = (current + step).clamp(0.0, 1.0);
                if volume.SetMasterVolume(next, std::ptr::null()).is_ok() {
                    adjusted += 1;
                }
            }
            Ok(adjusted > 0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_target_matching() {
        assert!(session_matches_target(
            "eldenring.exe",
            "game",
            "eldenring.exe"
        ));
        assert!(session_matches_target(
            "ELDENRING.EXE",
            "game",
            "eldenring.exe"
        ));
        assert!(!session_matches_target(
            "explorer.exe",
            "game",
            "explorer.exe"
        ));
        assert!(session_matches_target("Spotify.exe", "music", "chrome.exe"));
        assert!(session_matches_target(
            "QQMusic.exe",
            "music",
            "explorer.exe"
        ));
        assert!(session_matches_target(
            "msedge.exe",
            "browser",
            "explorer.exe"
        ));
        assert!(session_matches_target("WeChat.exe", "chat", "explorer.exe"));
        assert!(!session_matches_target(
            "notepad.exe",
            "music",
            "notepad.exe"
        ));
    }

    #[test]
    fn normalize_targets_and_reject_invalid() {
        assert_eq!(normalize_volume_target("game"), Some("game"));
        assert_eq!(normalize_volume_target("音乐"), Some("music"));
        assert_eq!(normalize_volume_target("unknown"), None);
    }
}
