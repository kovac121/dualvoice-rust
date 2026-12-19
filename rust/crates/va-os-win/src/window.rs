//! Windows `SystemController` implementation: foreground inspection, single-instance
//! window recovery, safe process launch, graceful `WM_CLOSE`, and strict three-state `verify`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use va_core::contracts::{AppEntry, SystemController, VerificationUpdate, VerifyState, WindowInfo};
use windows::Win32::Foundation::{
    BOOL, CloseHandle, ERROR_ACCESS_DENIED, ERROR_SUCCESS, HANDLE, HWND, LPARAM, LUID, RECT,
    STILL_ACTIVE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_ELEVATION, TOKEN_MANDATORY_LABEL, TOKEN_PRIVILEGES, TOKEN_QUERY, TokenElevation,
    TokenIntegrityLevel,
};
use windows::Win32::System::Diagnostics::Debug::Beep;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_READ, REG_DWORD, REG_VALUE_TYPE, RegCloseKey, RegOpenKeyExW,
    RegQueryValueExW,
};
use windows::Win32::System::Shutdown::{
    AbortSystemShutdownW, InitiateShutdownW, SHTDN_REASON_MAJOR_APPLICATION, SHUTDOWN_POWEROFF,
    SHUTDOWN_REASON,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentThreadId, GetExitCodeProcess, GetProcessId,
    OpenProcess, OpenProcessToken, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{
    SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GW_HWNDNEXT, GW_OWNER, GWL_EXSTYLE, GetClassNameW,
    GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextW,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, PostMessageW, SW_RESTORE,
    SW_SHOW, SW_SHOWNORMAL, SetForegroundWindow, ShowWindow, WM_CLOSE, WS_EX_TOOLWINDOW,
};
use windows_core::{HSTRING, PCWSTR, PWSTR};

use crate::com::{resolve_shortcut, tokenize_command_line, utf16_buf_to_string};
use crate::input;

const DENIED_STEMS: &[&str] = &[
    "cmd",
    "powershell",
    "pwsh",
    "wscript",
    "cscript",
    "mshta",
    "rundll32",
    "regsvr32",
    "python",
    "pythonw",
    "explorer",
    "bash",
    "sh",
    "msiexec",
    "wsl",
    "conhost",
    "cdb",
    "windbg",
];

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

/// `CREATE_NEW_PROCESS_GROUP` (`0x0000_0200`) detaches launched GUI apps from parent console signals.
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

/// Windows `SECURITY_MANDATORY_MEDIUM_RID` (`0x2000`). Processes with RID `< 0x2000`
/// (e.g. `0x1000` Low Integrity) cannot write to Medium-integrity registry keys or files.
pub const SECURITY_MANDATORY_MEDIUM_RID: u32 = 0x2000;

/// Convert a Windows path string to canonical backslash separators while preserving casing.
pub fn normalize_windows_separators(path: &str) -> String {
    let mut s = path.trim().replace('/', "\\");
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

/// Normalize a Windows filesystem path for case-insensitive comparison.
pub(crate) fn normalize_win_path(path: &str) -> String {
    normalize_windows_separators(path).to_lowercase()
}

/// Extract the lowercase filename stem of a Windows path (e.g. `C:\Foo\Bar.exe` -> `bar`).
pub(crate) fn win_path_stem_lower(path: &str) -> String {
    let base = path.rsplit(['\\', '/']).next().unwrap_or(path);
    match base.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => stem.to_lowercase(),
        _ => base.to_lowercase(),
    }
}

/// Extract the lowercase filename of a Windows path (e.g. `C:\Foo\Bar.exe` -> `bar.exe`).
pub(crate) fn win_path_name_lower(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_lowercase()
}

/// Verify that `path` is a safe local `.exe` target (non-UNC, absolute, non-ADS, not a shell/LOLBin).
pub fn is_safe_executable(path: &str) -> bool {
    let trimmed = path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return false;
    }
    if trimmed.starts_with("\\\\") || trimmed.starts_with("//") {
        return false;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() < 4 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return false;
    }
    if bytes[2] != b'\\' && bytes[2] != b'/' {
        return false;
    }
    if trimmed[2..].contains(':') {
        return false;
    }
    if !trimmed.to_ascii_lowercase().ends_with(".exe") {
        return false;
    }
    let stem = win_path_stem_lower(trimmed);
    !stem.is_empty() && !DENIED_STEMS.contains(&stem.as_str())
}

/// Check whether `argv` is a validated UWP launch pair (`["explorer.exe", "shell:AppsFolder\\<AUMID>"]`).
pub fn is_uwp_argv(argv: &[String]) -> bool {
    if argv.len() != 2 || !argv[0].eq_ignore_ascii_case("explorer.exe") {
        return false;
    }
    let Some(aumid) = argv[1].strip_prefix("shell:AppsFolder\\") else {
        return false;
    };
    !aumid.is_empty()
        && aumid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'!' | b'-'))
}

/// Query the full executable image path for `pid` using `QueryFullProcessImageNameW`.
pub fn query_process_exe_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let _guard = OwnedHandle(handle);

    let mut buf = vec![0u16; 32_768];
    let mut size = buf.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
        .ok()?;
    }
    if size == 0 {
        return None;
    }
    let text = String::from_utf16_lossy(&buf[..size as usize]);
    if text.is_empty() { None } else { Some(text) }
}

/// Best-effort probe of whether `pid` runs with an elevated (Administrator) token.
/// Returns `Some(true)` on `ERROR_ACCESS_DENIED` to detect UIPI input mismatch.
pub fn is_process_elevated(pid: u32) -> Option<bool> {
    if pid == 0 {
        return None;
    }
    let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
        Ok(h) => OwnedHandle(h),
        Err(err) => {
            return if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
                Some(true)
            } else {
                None
            };
        }
    };

    let mut token = HANDLE::default();
    if let Err(err) = unsafe { OpenProcessToken(handle.0, TOKEN_QUERY, &mut token) } {
        return if err.code() == ERROR_ACCESS_DENIED.to_hresult() {
            Some(true)
        } else {
            None
        };
    }
    let _token_guard = OwnedHandle(token);

    let mut elevation = TOKEN_ELEVATION::default();
    let mut returned = 0u32;
    let ok = unsafe {
        GetTokenInformation(
            token,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
    };
    if ok.is_ok() {
        Some(elevation.TokenIsElevated != 0)
    } else {
        None
    }
}

/// Return whether the current process is elevated (Administrator).
pub fn current_process_elevated() -> bool {
    is_process_elevated(std::process::id()).unwrap_or(false)
}

/// Query the Windows Mandatory Integrity Level RID of the current process token
/// (e.g. `0x1000` Low, `0x2000` Medium, `0x3000` High).
pub fn current_process_integrity_rid() -> Option<u32> {
    let mut token = HANDLE::default();
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
    let _guard = OwnedHandle(token);

    let mut needed = 0u32;
    let _ = unsafe { GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed) };
    if needed < size_of::<TOKEN_MANDATORY_LABEL>() as u32 {
        return None;
    }

    let mut buf = vec![0u8; needed as usize];
    unsafe {
        GetTokenInformation(
            token,
            TokenIntegrityLevel,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .ok()?;

    let label = unsafe { &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL) };
    let sid = label.Label.Sid;
    if sid.0.is_null() {
        return None;
    }
    let count_ptr = unsafe { GetSidSubAuthorityCount(sid) };
    if count_ptr.is_null() {
        return None;
    }
    let count = unsafe { *count_ptr };
    if count == 0 {
        return None;
    }
    let rid_ptr = unsafe { GetSidSubAuthority(sid, (count - 1) as u32) };
    if rid_ptr.is_null() {
        return None;
    }
    Some(unsafe { *rid_ptr })
}

/// Returns `true` when the current process runs below Windows Medium Integrity (`< 0x2000`),
/// e.g. when launched from an executable that inherited a `Low Mandatory Level` NTFS label.
pub fn current_process_is_low_integrity() -> bool {
    current_process_integrity_rid().is_some_and(|rid| rid < SECURITY_MANDATORY_MEDIUM_RID)
}

fn hwnd_to_u64(hwnd: HWND) -> u64 {
    hwnd.0 as usize as u64
}

fn u64_to_hwnd(raw: u64) -> HWND {
    HWND(raw as usize as *mut core::ffi::c_void)
}

fn window_text(hwnd: HWND) -> String {
    let mut buf = vec![0u16; 512];
    let len = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = vec![0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        String::new()
    } else {
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn window_pid_and_tid(hwnd: HWND) -> (u32, u32) {
    let mut pid = 0u32;
    let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    (pid, tid)
}

fn window_is_unowned_main(hwnd: HWND) -> bool {
    let owner = unsafe { GetWindow(hwnd, GW_OWNER) };
    if let Ok(owner_hwnd) = owner
        && !owner_hwnd.is_invalid()
        && !owner_hwnd.0.is_null()
    {
        return false;
    }
    let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
    (ex_style & WS_EX_TOOLWINDOW.0) == 0
}

fn window_is_fullscreen(hwnd: HWND) -> bool {
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
        return false;
    }
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    if monitor.is_invalid() {
        return false;
    }
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return false;
    }
    let mon = info.rcMonitor;
    rect.left <= mon.left
        && rect.top <= mon.top
        && rect.right >= mon.right
        && rect.bottom >= mon.bottom
}

fn window_info_for_hwnd(hwnd: HWND) -> WindowInfo {
    let (pid, _) = window_pid_and_tid(hwnd);
    let title = window_text(hwnd);
    let class_name = window_class_name(hwnd);
    let exe_path = query_process_exe_path(pid).unwrap_or_default();
    let exe_name = if exe_path.is_empty() {
        String::new()
    } else {
        win_path_name_lower(&exe_path)
    };
    let is_fullscreen = window_is_fullscreen(hwnd);
    let is_elevated = if pid > 0 {
        is_process_elevated(pid)
    } else {
        None
    };

    WindowInfo {
        hwnd: hwnd_to_u64(hwnd),
        pid,
        exe_name,
        exe_path,
        title,
        class_name,
        is_fullscreen,
        is_elevated,
    }
}

struct EnumWindowEntry {
    hwnd: HWND,
    pid: u32,
    visible: bool,
    unowned_main: bool,
}

fn enum_top_level_windows() -> Vec<EnumWindowEntry> {
    unsafe extern "system" fn callback(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<EnumWindowEntry>) };
        if unsafe { IsWindow(hwnd) }.as_bool() {
            let (pid, _) = window_pid_and_tid(hwnd);
            let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
            let unowned_main = window_is_unowned_main(hwnd);
            list.push(EnumWindowEntry {
                hwnd,
                pid,
                visible,
                unowned_main,
            });
        }
        BOOL(1)
    }

    let mut windows = Vec::new();
    let _ = unsafe {
        EnumWindows(
            Some(callback),
            LPARAM((&mut windows as *mut Vec<_>) as isize),
        )
    };
    windows
}

/// Snapshot `pid -> parent pid` for all live processes.
fn process_parent_map() -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return map;
    };
    if snapshot.is_invalid() {
        return map;
    }
    let _guard = OwnedHandle(snapshot);
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_err() {
        return map;
    }
    loop {
        map.insert(entry.th32ProcessID, entry.th32ParentProcessID);
        if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
            break;
        }
    }
    map
}

fn is_console_window_class(class_name: &str) -> bool {
    matches!(
        class_name.trim().to_ascii_lowercase().as_str(),
        "consolewindowclass" | "cascadia_hosting_window_class" | "pseudoconsolewindow"
    )
}

fn bring_window_to_front(hwnd: HWND) -> bool {
    if hwnd.0.is_null() || !unsafe { IsWindow(hwnd) }.as_bool() {
        return false;
    }
    if unsafe { IsIconic(hwnd) }.as_bool() {
        let _ = unsafe { ShowWindow(hwnd, SW_RESTORE) };
    }
    let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
    let _ = unsafe { SetForegroundWindow(hwnd) };
    if unsafe { GetForegroundWindow() } == hwnd {
        return true;
    }

    // Fallback: attach to current foreground thread briefly to satisfy foreground lock.
    let fg = unsafe { GetForegroundWindow() };
    let cur_tid = unsafe { GetCurrentThreadId() };
    let (_, fg_tid) = if !fg.0.is_null() {
        window_pid_and_tid(fg)
    } else {
        (0, 0)
    };
    let (_, target_tid) = window_pid_and_tid(hwnd);

    let attached_fg = fg_tid != 0
        && fg_tid != cur_tid
        && unsafe { AttachThreadInput(cur_tid, fg_tid, true) }.as_bool();
    let attached_target = target_tid != 0
        && target_tid != cur_tid
        && target_tid != fg_tid
        && unsafe { AttachThreadInput(cur_tid, target_tid, true) }.as_bool();

    let _ = unsafe { BringWindowToTop(hwnd) };
    let _ = unsafe { SetForegroundWindow(hwnd) };

    if attached_target {
        let _ = unsafe { AttachThreadInput(cur_tid, target_tid, false) };
    }
    if attached_fg {
        let _ = unsafe { AttachThreadInput(cur_tid, fg_tid, false) };
    }

    unsafe { GetForegroundWindow() == hwnd }
}

fn shell_execute_open(file: &str, parameters: Option<&str>) -> Option<Option<u32>> {
    let verb = HSTRING::from("open");
    let file_w = HSTRING::from(file);
    let params_w = parameters.map(HSTRING::from);

    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file_w.as_ptr()),
        lpParameters: params_w
            .as_ref()
            .map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };

    if unsafe { ShellExecuteExW(&mut info) }.is_err() {
        return None;
    }

    if info.hProcess.is_invalid() || info.hProcess.0.is_null() {
        return Some(None);
    }
    let _guard = OwnedHandle(info.hProcess);
    let pid = unsafe { GetProcessId(info.hProcess) };
    Some(if pid > 0 { Some(pid) } else { None })
}

fn has_visible_window_for_pid(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    enum_top_level_windows()
        .into_iter()
        .any(|w| w.visible && w.pid == pid)
}

fn has_visible_window_for_exe(expected_exe: &str) -> bool {
    let expected_norm = normalize_win_path(expected_exe);
    enum_top_level_windows().into_iter().any(|w| {
        if !w.visible {
            return false;
        }
        query_process_exe_path(w.pid)
            .map(|p| normalize_win_path(&p) == expected_norm)
            .unwrap_or(false)
    })
}

fn steam_appid_from_launch_argv(argv: &[String]) -> Option<u32> {
    let exe = argv.first()?;
    if win_path_name_lower(exe) != "steam.exe" {
        return None;
    }
    let mut iter = argv.iter().skip(1);
    while let Some(arg) = iter.next() {
        let trimmed = arg.trim().trim_matches('"');
        let lower = trimmed.to_ascii_lowercase();
        if lower == "-applaunch" {
            let next = iter.next()?;
            return next.trim().trim_matches('"').parse::<u32>().ok();
        }
        if let Some(rest) = lower.strip_prefix("steam://rungameid/") {
            let id = rest.trim_matches('/').parse::<u64>().ok()?;
            if id > u32::MAX as u64 {
                return Some((id >> 32) as u32);
            }
            return Some(id as u32);
        }
    }
    None
}

fn steam_appid_from_identity(identity_hint: &str) -> Option<u32> {
    let trimmed = identity_hint.trim();
    let raw = trimmed
        .strip_prefix("steam:")
        .or_else(|| trimmed.strip_prefix("steam_shortcut:"))?;
    raw.trim().parse::<u32>().ok()
}

fn make_launch_probe(path: &str, args: &[String], pid: Option<u32>) -> LaunchProbe {
    let normalized = normalize_windows_separators(path);
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(normalized.clone());
    argv.extend(args.iter().cloned());
    if let Some(appid) = steam_appid_from_launch_argv(&argv) {
        LaunchProbe::SteamAppId { appid }
    } else {
        LaunchProbe::ExePath {
            path: normalized,
            pid,
        }
    }
}

fn launch_probe_ready(probe: &LaunchProbe, child_pid: Option<u32>) -> bool {
    match probe {
        LaunchProbe::SteamAppId { appid } => read_steam_running_appid() == Some(*appid),
        LaunchProbe::ExePath { path, pid } => {
            if let Some(pid) = pid.or(child_pid)
                && has_visible_window_for_pid(pid)
            {
                return true;
            }
            if has_visible_window_for_exe(path) {
                return true;
            }
            find_game_window_for_path_impl(path).is_some_and(|w| w.hwnd > 0)
        }
        LaunchProbe::Unverifiable => false,
    }
}

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Read `HKCU\Software\Valve\Steam\RunningAppID` for Steam launch verification.
fn read_steam_running_appid() -> Option<u32> {
    struct KeyGuard(HKEY);
    impl Drop for KeyGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }
    }

    let subkey = wide_null(r"Software\Valve\Steam");
    let mut key = HKEY::default();
    let status = unsafe {
        RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            0,
            KEY_READ,
            &mut key,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let _guard = KeyGuard(key);

    let value_name = wide_null("RunningAppID");
    let mut val_type = REG_VALUE_TYPE::default();
    let mut data = [0u8; 4];
    let mut size = 4u32;
    let status = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(value_name.as_ptr()),
            None,
            Some(&mut val_type),
            Some(data.as_mut_ptr()),
            Some(&mut size),
        )
    };
    if status != ERROR_SUCCESS || val_type != REG_DWORD || size < 4 {
        return None;
    }
    Some(u32::from_le_bytes(data))
}

fn find_game_window_for_path_impl(target_path: &str) -> Option<WindowInfo> {
    let trimmed = target_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let norm_target = normalize_win_path(trimmed);
    let prefix = format!("{}\\", norm_target.trim_end_matches('\\'));
    let is_exe_target = norm_target.ends_with(".exe");
    let matches_target = |raw: &str| -> bool {
        let norm = normalize_win_path(raw);
        if norm.is_empty() {
            return false;
        }
        norm == norm_target || (!is_exe_target && norm.starts_with(&prefix))
    };

    let parents = process_parent_map();
    let fg_hwnd = unsafe { GetForegroundWindow() };
    let mut best: Option<(i32, WindowInfo)> = None;

    for w in enum_top_level_windows() {
        if !w.visible || !w.unowned_main {
            continue;
        }
        let info = window_info_for_hwnd(w.hwnd);
        if info.hwnd == 0 || info.exe_path.is_empty() || info.pid == 0 {
            continue;
        }
        // relation: 0 = unrelated, 1 = process directly runs target path,
        // 2 = child/descendant of a process running target path (launcher/wrapper case).
        let mut relation = if matches_target(&info.exe_path) { 1 } else { 0 };
        if relation == 0 {
            let mut pid = info.pid;
            let mut seen = HashSet::new();
            seen.insert(pid);
            for _ in 0..16 {
                let Some(&ppid) = parents.get(&pid) else {
                    break;
                };
                if ppid == 0 || ppid == pid || !seen.insert(ppid) {
                    break;
                }
                if let Some(ancestor_exe) = query_process_exe_path(ppid)
                    && matches_target(&ancestor_exe)
                {
                    relation = 2;
                    break;
                }
                pid = ppid;
            }
        }
        if relation == 0 {
            continue;
        }

        let mut score = 0i32;
        if !is_console_window_class(&info.class_name) {
            score += 100;
        }
        if info.is_fullscreen {
            score += 25;
        }
        if fg_hwnd == w.hwnd {
            score += 50;
        }
        if relation == 2 {
            // Prefer the real child game over a wrapper/launcher window.
            score += 15;
        }
        if !info.title.trim().is_empty() {
            score += 5;
        }
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score > *best_score)
        {
            best = Some((score, info));
        }
    }

    best.map(|(_, win)| win)
}

/// Summary of the most recent launch/activation action recorded for verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastAction {
    pub tool: String,
    pub argv: Vec<String>,
    pub expected_exe_path: Option<String>,
    pub spawned_pid: Option<u32>,
    pub restored_existing: bool,
    pub unverified_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum LaunchProbe {
    /// Direct executable or resolved shortcut target; `pid` is the spawned process if known.
    ExePath { path: String, pid: Option<u32> },
    /// Steam-brokered game launch (`steam.exe -applaunch <id>` or `steam://rungameid/<id>`).
    SteamAppId { appid: u32 },
    /// Shell/UWP dispatch with no inspectable target executable identity.
    Unverifiable,
}

struct LaunchRecord {
    child: Option<Child>,
    spawned_pid: Option<u32>,
    expected_exe_path: Option<String>,
    restored_existing: bool,
    unverified_only: bool,
    probe: LaunchProbe,
    async_watch_started: bool,
}

const ASYNC_LAUNCH_VERIFY_TIMEOUT: Duration = Duration::from_secs(4);
const ASYNC_LAUNCH_VERIFY_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Default)]
struct ControllerState {
    launches: HashMap<Vec<String>, LaunchRecord>,
    last_action: Option<LastAction>,
}

/// Native Windows implementation of `va_core::contracts::SystemController`.
pub struct WindowsSystemController {
    ignored_pids: Vec<u32>,
    state: Mutex<ControllerState>,
    reminder_generation: Arc<AtomicU64>,
    verification_updates: Arc<Mutex<Vec<VerificationUpdate>>>,
}

impl Default for WindowsSystemController {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsSystemController {
    pub fn new() -> Self {
        Self {
            ignored_pids: Vec::new(),
            state: Mutex::new(ControllerState::default()),
            reminder_generation: Arc::new(AtomicU64::new(0)),
            verification_updates: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Create a controller that skips the given PIDs (e.g. own HUD/GUI windows)
    /// when inspecting `foreground_window()`.
    pub fn with_ignored_pids(ignored_pids: impl IntoIterator<Item = u32>) -> Self {
        Self {
            ignored_pids: ignored_pids.into_iter().filter(|&p| p > 0).collect(),
            state: Mutex::new(ControllerState::default()),
            reminder_generation: Arc::new(AtomicU64::new(0)),
            verification_updates: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Inspect the last recorded OS action (for diagnostics/testing).
    pub fn last_action(&self) -> Option<LastAction> {
        self.state.lock().ok().and_then(|st| st.last_action.clone())
    }

    fn is_own_window(&self, pid: u32, title: &str) -> bool {
        self.ignored_pids.contains(&pid) || title.starts_with("离线语音验证版")
    }

    /// Restore a unique existing visible or hidden primary main window for `executable`
    /// (pitfall fix from `AGENTS.md §5.3` and `core/windows.py::_restore_existing`).
    fn restore_existing_single_window(&self, executable: &str) -> bool {
        let expected_norm = normalize_win_path(executable);
        let expected_stem = win_path_stem_lower(executable);
        let all_windows = enum_top_level_windows();

        let mut visible_main: Vec<HWND> = Vec::new();
        let mut hidden_primary: Vec<HWND> = Vec::new();

        for w in all_windows {
            let Some(actual) = query_process_exe_path(w.pid) else {
                continue;
            };
            if normalize_win_path(&actual) != expected_norm {
                continue;
            }
            if w.visible {
                if w.unowned_main {
                    visible_main.push(w.hwnd);
                }
            } else if w.unowned_main {
                let title = window_text(w.hwnd);
                if title.trim().to_lowercase() == expected_stem {
                    hidden_primary.push(w.hwnd);
                }
            }
        }

        let target_hwnd = if visible_main.len() == 1 {
            Some(visible_main[0])
        } else if visible_main.len() > 1 {
            let title_matched: Vec<HWND> = visible_main
                .into_iter()
                .filter(|&hwnd| window_text(hwnd).trim().to_lowercase() == expected_stem)
                .collect();
            if title_matched.len() == 1 {
                Some(title_matched[0])
            } else {
                None
            }
        } else if hidden_primary.len() == 1 {
            Some(hidden_primary[0])
        } else {
            None
        };

        target_hwnd.is_some_and(bring_window_to_front)
    }

    fn resolve_expected_exe_path(argv: &[String]) -> Option<String> {
        let first = argv.first()?;
        if first.to_ascii_lowercase().ends_with(".lnk") {
            let info = resolve_shortcut(Path::new(first)).ok()?;
            if info.target_path.is_empty() {
                None
            } else {
                Some(info.target_path)
            }
        } else {
            Some(first.clone())
        }
    }

    fn record_launch(&self, argv: &[String], record: LaunchRecord) {
        if let Ok(mut st) = self.state.lock() {
            st.last_action = Some(LastAction {
                tool: "launch_app".into(),
                argv: argv.to_vec(),
                expected_exe_path: record.expected_exe_path.clone(),
                spawned_pid: record.spawned_pid,
                restored_existing: record.restored_existing,
                unverified_only: record.unverified_only,
            });
            st.launches.insert(argv.to_vec(), record);
        }
    }
}

impl WindowsSystemController {
    fn switch_to_role(&self, target: &str) -> bool {
        match target {
            "browser" => {
                let Some(entry) = crate::discovery::default_browser_entry() else {
                    return false;
                };
                let Some(exe) = entry.argv.first() else {
                    return false;
                };
                if let Some(win) = self.find_window_for_path(exe)
                    && win.hwnd > 0
                {
                    return self.focus_window(win.hwnd);
                }
                self.launch(&entry.argv)
            }
            "chat" => {
                let candidates: Vec<HWND> = enum_top_level_windows()
                    .into_iter()
                    .filter(|w| w.visible && w.unowned_main)
                    .filter(|w| {
                        query_process_exe_path(w.pid)
                            .map(|p| {
                                let name = win_path_name_lower(&p);
                                crate::audio_session::CHAT_PROCESS_EXES.contains(&name.as_str())
                            })
                            .unwrap_or(false)
                    })
                    .map(|w| w.hwnd)
                    .collect();
                candidates
                    .first()
                    .copied()
                    .is_some_and(bring_window_to_front)
            }
            _ => false,
        }
    }

    fn verify_launch(&self, target: Option<&AppEntry>) -> VerifyState {
        let Some(app) = target else {
            return VerifyState::Failed;
        };
        let mut spawn_watch: Option<(LaunchProbe, String, String)> = None;
        let result = {
            let mut state = match self.state.lock() {
                Ok(guard) => guard,
                Err(_) => return VerifyState::Unverified,
            };
            let Some(record) = state.launches.get_mut(&app.argv) else {
                return VerifyState::Failed;
            };

            if record.unverified_only {
                if let Some(expected) = &record.expected_exe_path
                    && has_visible_window_for_exe(expected)
                {
                    return VerifyState::Verified;
                }
                return VerifyState::Unverified;
            }

            let mut probe = record.probe.clone();
            if let Some(appid) = steam_appid_from_identity(&app.identity_hint)
                && app
                    .argv
                    .first()
                    .is_some_and(|exe| win_path_name_lower(exe) == "steam.exe")
            {
                probe = LaunchProbe::SteamAppId { appid };
            }
            if let LaunchProbe::ExePath { path, pid: None } = &probe {
                probe = LaunchProbe::ExePath {
                    path: path.clone(),
                    pid: record.spawned_pid,
                };
            }

            let deadline = Instant::now() + Duration::from_millis(600);
            let child_pid = record
                .spawned_pid
                .or_else(|| record.child.as_ref().map(|c| c.id()));
            let mut hard_exit_failure = false;
            let mut verified = false;

            loop {
                if let Some(child) = record.child.as_mut()
                    && let Ok(Some(status)) = child.try_wait()
                    && !status.success()
                {
                    hard_exit_failure = true;
                }

                if launch_probe_ready(&probe, child_pid) {
                    verified = true;
                    break;
                }
                if hard_exit_failure || Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }

            let final_state = if verified {
                VerifyState::Verified
            } else if hard_exit_failure {
                VerifyState::Failed
            } else {
                VerifyState::Unverified
            };
            if final_state == VerifyState::Unverified
                && !record.async_watch_started
                && !matches!(probe, LaunchProbe::Unverifiable)
            {
                record.async_watch_started = true;
                spawn_watch = Some((probe, app.key.clone(), app.name.clone()));
            }
            final_state
        };

        if let Some((probe, key, name)) = spawn_watch {
            self.spawn_async_launch_probe(probe, key, name);
        }
        result
    }

    fn spawn_async_launch_probe(
        &self,
        probe: LaunchProbe,
        target_key: String,
        target_name: String,
    ) {
        let updates = Arc::clone(&self.verification_updates);
        let _ = thread::Builder::new()
            .name("va-verify-async".into())
            .spawn(move || {
                let deadline = Instant::now() + ASYNC_LAUNCH_VERIFY_TIMEOUT;
                loop {
                    if launch_probe_ready(&probe, None) {
                        let message = format!("已确认启动：{target_name}");
                        if let Ok(mut q) = updates.lock() {
                            if q.len() >= 16 {
                                q.remove(0);
                            }
                            q.push(VerificationUpdate {
                                target_key: target_key.clone(),
                                target_name: target_name.clone(),
                                state: VerifyState::Verified,
                                message,
                            });
                        }
                        return;
                    }
                    if Instant::now() >= deadline {
                        return;
                    }
                    thread::sleep(ASYNC_LAUNCH_VERIFY_INTERVAL);
                }
            });
    }

    fn enable_shutdown_privilege() -> bool {
        fn wide(s: &str) -> Vec<u16> {
            s.encode_utf16().chain(std::iter::once(0)).collect()
        }
        let mut token = HANDLE::default();
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut token,
            )
        }
        .is_err()
        {
            return false;
        }
        let _guard = OwnedHandle(token);
        let name = wide("SeShutdownPrivilege");
        let mut luid = LUID::default();
        if unsafe { LookupPrivilegeValueW(PCWSTR::null(), PCWSTR(name.as_ptr()), &mut luid) }
            .is_err()
        {
            return false;
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        unsafe { AdjustTokenPrivileges(token, false, Some(&privileges), 0, None, None).is_ok() }
    }
}

impl SystemController for WindowsSystemController {
    fn launch(&self, argv: &[String]) -> bool {
        if argv.is_empty() || argv.iter().any(|a| a.is_empty() || a.contains('\0')) {
            return false;
        }

        // Case 1: UWP AppUserModelID via `explorer.exe shell:AppsFolder\<AUMID>`.
        if is_uwp_argv(argv) {
            if let Some(pid) = shell_execute_open("explorer.exe", Some(&argv[1])) {
                self.record_launch(
                    argv,
                    LaunchRecord {
                        child: None,
                        spawned_pid: pid,
                        expected_exe_path: None,
                        restored_existing: false,
                        unverified_only: true,
                        probe: LaunchProbe::Unverifiable,
                        async_watch_started: false,
                    },
                );
                return true;
            }
            return false;
        }

        let first = &argv[0];
        let lower_first = first.to_ascii_lowercase();

        // Case 2: `.lnk` shortcut (strictly single argument, local absolute path).
        if lower_first.ends_with(".lnk") {
            if argv.len() != 1 || first.starts_with("\\\\") || first.starts_with("//") {
                return false;
            }
            let lnk_path = Path::new(first);
            if !lnk_path.is_absolute() || !lnk_path.is_file() {
                return false;
            }

            match resolve_shortcut(lnk_path) {
                Ok(info) if !info.target_path.is_empty() => {
                    if !is_safe_executable(&info.target_path) {
                        return false;
                    }
                    if info.arguments.is_empty()
                        && self.restore_existing_single_window(&info.target_path)
                    {
                        self.record_launch(
                            argv,
                            LaunchRecord {
                                probe: make_launch_probe(&info.target_path, &[], None),
                                child: None,
                                spawned_pid: None,
                                expected_exe_path: Some(info.target_path),
                                restored_existing: true,
                                unverified_only: false,
                                async_watch_started: false,
                            },
                        );
                        return true;
                    }

                    let target_path = normalize_windows_separators(&info.target_path);
                    let parsed_args = tokenize_command_line(&info.arguments);
                    let mut cmd = Command::new(&target_path);
                    cmd.args(&parsed_args)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .creation_flags(CREATE_NEW_PROCESS_GROUP);
                    let working_dir = normalize_windows_separators(&info.working_dir);
                    if !working_dir.is_empty() && Path::new(&working_dir).is_dir() {
                        cmd.current_dir(&working_dir);
                    } else if let Some(parent) = Path::new(&target_path).parent()
                        && parent.is_dir()
                    {
                        cmd.current_dir(parent);
                    }
                    match cmd.spawn() {
                        Ok(child) => {
                            let pid = child.id();
                            self.record_launch(
                                argv,
                                LaunchRecord {
                                    probe: make_launch_probe(&target_path, &parsed_args, Some(pid)),
                                    child: Some(child),
                                    spawned_pid: Some(pid),
                                    expected_exe_path: Some(target_path),
                                    restored_existing: false,
                                    unverified_only: false,
                                    async_watch_started: false,
                                },
                            );
                            true
                        }
                        Err(_) => false,
                    }
                }
                // Only fall back to ShellExecuteExW on `.lnk` when COM target is unavailable
                // (e.g. MSI advertised shortcuts without a direct target path).
                _ => {
                    if let Some(pid) = shell_execute_open(first, None) {
                        self.record_launch(
                            argv,
                            LaunchRecord {
                                child: None,
                                spawned_pid: pid,
                                expected_exe_path: None,
                                restored_existing: false,
                                unverified_only: true,
                                probe: LaunchProbe::Unverifiable,
                                async_watch_started: false,
                            },
                        );
                        true
                    } else {
                        false
                    }
                }
            }
        } else {
            // Case 3: Direct `.exe` launch via parameter array (Iron Rule 4: zero shell).
            if !is_safe_executable(first) {
                return false;
            }
            if argv.len() == 1 && self.restore_existing_single_window(first) {
                self.record_launch(
                    argv,
                    LaunchRecord {
                        probe: make_launch_probe(first, &[], None),
                        child: None,
                        spawned_pid: None,
                        expected_exe_path: Some(first.clone()),
                        restored_existing: true,
                        unverified_only: false,
                        async_watch_started: false,
                    },
                );
                return true;
            }

            let exe_path = normalize_windows_separators(first);
            let mut cmd = Command::new(&exe_path);
            cmd.args(&argv[1..])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NEW_PROCESS_GROUP);
            if let Some(parent) = Path::new(&exe_path).parent()
                && parent.is_dir()
            {
                cmd.current_dir(parent);
            }
            match cmd.spawn() {
                Ok(child) => {
                    let pid = child.id();
                    self.record_launch(
                        argv,
                        LaunchRecord {
                            probe: make_launch_probe(&exe_path, &argv[1..], Some(pid)),
                            child: Some(child),
                            spawned_pid: Some(pid),
                            expected_exe_path: Some(exe_path),
                            restored_existing: false,
                            unverified_only: false,
                            async_watch_started: false,
                        },
                    );
                    true
                }
                Err(_) => false,
            }
        }
    }

    fn activate(&self, target: &AppEntry) -> bool {
        if target.argv.is_empty() || is_uwp_argv(&target.argv) {
            return false;
        }
        let Some(expected_path) = Self::resolve_expected_exe_path(&target.argv) else {
            return false;
        };

        // Prefer exact path match (including hidden single-instance primary fallback).
        if let Some(win) = self.find_window_for_path(&expected_path)
            && win.hwnd > 0
        {
            return self.focus_window(win.hwnd);
        }

        // Fallback: match unique visible unowned main window by exe filename.
        let expected_name = win_path_name_lower(&expected_path);
        let matches: Vec<HWND> = enum_top_level_windows()
            .into_iter()
            .filter(|w| w.visible && w.unowned_main)
            .filter(|w| {
                query_process_exe_path(w.pid)
                    .map(|p| win_path_name_lower(&p) == expected_name)
                    .unwrap_or(false)
            })
            .map(|w| w.hwnd)
            .collect();

        if matches.len() == 1 {
            bring_window_to_front(matches[0])
        } else {
            false
        }
    }

    fn volume(&self, delta: i32) -> bool {
        input::send_volume(delta)
    }

    fn media(&self, action: &str) -> bool {
        input::send_media(action)
    }

    fn app_volume(&self, target: &str, delta: i32) -> bool {
        crate::audio_session::adjust_app_volume(target, delta)
    }

    fn switch_to(&self, target: &str) -> bool {
        self.switch_to_role(target)
    }

    fn schedule_reminder(&self, delay_secs: u64, _message: &str) -> bool {
        if delay_secs == 0 || delay_secs > 86_400 {
            return false;
        }
        let generation = self.reminder_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let shared = Arc::clone(&self.reminder_generation);
        thread::Builder::new()
            .name("va-reminder".into())
            .spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(delay_secs);
                loop {
                    if shared.load(Ordering::SeqCst) != generation {
                        return;
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let wait = (deadline - now).min(Duration::from_millis(200));
                    thread::sleep(wait);
                }
                if shared.load(Ordering::SeqCst) == generation {
                    unsafe {
                        let _ = Beep(1000, 160);
                    }
                    thread::sleep(Duration::from_millis(120));
                    if shared.load(Ordering::SeqCst) == generation {
                        unsafe {
                            let _ = Beep(1320, 260);
                        }
                    }
                }
            })
            .is_ok()
    }

    fn cancel_reminders(&self) -> bool {
        self.reminder_generation.fetch_add(1, Ordering::SeqCst);
        true
    }

    fn schedule_shutdown(&self, delay_secs: u64) -> bool {
        if delay_secs == 0 || delay_secs > 86_400 {
            return false;
        }
        if !Self::enable_shutdown_privilege() {
            return false;
        }
        let code = unsafe {
            InitiateShutdownW(
                PCWSTR::null(),
                PCWSTR::null(),
                delay_secs as u32,
                SHUTDOWN_POWEROFF,
                SHUTDOWN_REASON(SHTDN_REASON_MAJOR_APPLICATION.0),
            )
        };
        code == 0
    }

    fn cancel_shutdown(&self) -> bool {
        if !Self::enable_shutdown_privilege() {
            return false;
        }
        unsafe { AbortSystemShutdownW(PCWSTR::null()) }.is_ok()
    }

    fn foreground_window(&self) -> WindowInfo {
        let hwnd = unsafe { GetForegroundWindow() };
        if hwnd.0.is_null() {
            return WindowInfo::default();
        }
        let info = window_info_for_hwnd(hwnd);
        if !self.is_own_window(info.pid, &info.title) {
            return info;
        }

        // Walk Z-order behind our own HUD/GUI window to find the actual active user window.
        let mut cursor = unsafe { GetWindow(hwnd, GW_HWNDNEXT) }.ok();
        while let Some(cur) = cursor {
            if cur.0.is_null() {
                break;
            }
            let visible = unsafe { IsWindowVisible(cur) }.as_bool();
            let iconic = unsafe { IsIconic(cur) }.as_bool();
            if visible && !iconic && window_is_unowned_main(cur) {
                let cand_title = window_text(cur);
                let (cand_pid, _) = window_pid_and_tid(cur);
                if !cand_title.is_empty() && !self.is_own_window(cand_pid, &cand_title) {
                    return window_info_for_hwnd(cur);
                }
            }
            cursor = unsafe { GetWindow(cur, GW_HWNDNEXT) }.ok();
        }
        info
    }

    fn find_window_for_path(&self, target_path: &str) -> Option<WindowInfo> {
        let trimmed = target_path.trim();
        if trimmed.is_empty() {
            return None;
        }
        let norm_target = normalize_win_path(trimmed);
        let prefix = format!("{}\\", norm_target.trim_end_matches('\\'));
        let expected_stem = win_path_stem_lower(trimmed);
        let is_exe_target = norm_target.ends_with(".exe");

        let all_windows = enum_top_level_windows();
        let mut exact_visible: Vec<HWND> = Vec::new();
        let mut prefix_visible: Vec<HWND> = Vec::new();
        let mut hidden_primary: Vec<HWND> = Vec::new();

        for w in all_windows {
            if !w.unowned_main {
                continue;
            }
            let Some(exe_path) = query_process_exe_path(w.pid) else {
                continue;
            };
            let norm_exe = normalize_win_path(&exe_path);
            if w.visible {
                if norm_exe == norm_target {
                    exact_visible.push(w.hwnd);
                } else if norm_exe.starts_with(&prefix) {
                    prefix_visible.push(w.hwnd);
                }
            } else if is_exe_target && norm_exe == norm_target {
                let title = window_text(w.hwnd);
                if title.trim().to_lowercase() == expected_stem {
                    hidden_primary.push(w.hwnd);
                }
            }
        }

        let pick_best = |candidates: Vec<HWND>| -> Option<HWND> {
            if candidates.is_empty() {
                return None;
            }
            if candidates.len() == 1 {
                return Some(candidates[0]);
            }
            candidates
                .iter()
                .copied()
                .find(|&hwnd| window_text(hwnd).trim().to_lowercase() == expected_stem)
                .or_else(|| candidates.first().copied())
        };

        let chosen = pick_best(exact_visible)
            .or_else(|| pick_best(prefix_visible))
            .or_else(|| {
                if hidden_primary.len() == 1 {
                    Some(hidden_primary[0])
                } else {
                    None
                }
            })?;

        Some(window_info_for_hwnd(chosen))
    }

    fn find_game_window_for_path(&self, target_path: &str) -> Option<WindowInfo> {
        let trimmed = target_path.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(win) = find_game_window_for_path_impl(trimmed) {
            return Some(win);
        }
        self.find_window_for_path(trimmed)
    }

    fn focus_window(&self, hwnd: u64) -> bool {
        if hwnd == 0 {
            return false;
        }
        bring_window_to_front(u64_to_hwnd(hwnd))
    }

    fn send_keys(&self, keys: &[String], scancode: bool) -> bool {
        input::send_keys(keys, scancode)
    }

    fn close_window(&self, hwnd: u64) -> bool {
        if hwnd == 0 {
            return false;
        }
        let handle = u64_to_hwnd(hwnd);
        if !unsafe { IsWindow(handle) }.as_bool() {
            return false;
        }
        unsafe { PostMessageW(handle, WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok()
    }

    fn process_running(&self, pid: u32) -> bool {
        if pid == 0 {
            return false;
        }
        let handle = match unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) } {
            Ok(h) => OwnedHandle(h),
            Err(err) => {
                // Access denied means the process exists at a higher privilege/protected level.
                return err.code() == ERROR_ACCESS_DENIED.to_hresult();
            }
        };

        let mut exit_code = 0u32;
        if unsafe { GetExitCodeProcess(handle.0, &mut exit_code) }.is_err() {
            return false;
        }
        exit_code == STILL_ACTIVE.0 as u32
    }

    fn verify(
        &self,
        tool: &str,
        target: Option<&AppEntry>,
        _slots: &BTreeMap<String, Value>,
    ) -> VerifyState {
        match tool {
            "launch_app" => self.verify_launch(target),
            "activate" => {
                let Some(app) = target else {
                    return VerifyState::Failed;
                };
                let Some(expected_path) = Self::resolve_expected_exe_path(&app.argv) else {
                    return VerifyState::Failed;
                };
                let expected_name = win_path_name_lower(&expected_path);
                let fg = self.foreground_window();
                if fg.hwnd != 0 && fg.exe_name == expected_name {
                    VerifyState::Verified
                } else {
                    VerifyState::Failed
                }
            }
            // Volume, media, and key dispatches cannot be independently read back reliably.
            _ => VerifyState::Unverified,
        }
    }

    fn unverified_receipt(
        &self,
        tool: &str,
        target: Option<&AppEntry>,
        slots: &BTreeMap<String, Value>,
    ) -> Option<String> {
        match tool {
            "launch_app" => target.map(|app| format!("正在打开 {}", app.name)),
            "activate" => target.map(|app| format!("正在切换到 {}", app.name)),
            "volume" | "app_volume" => Some("已发送音量调节指令".to_string()),
            "media" => Some("已发送媒体控制指令".to_string()),
            "switch_out" => Some(match slots.get("target").and_then(Value::as_str) {
                Some("browser") => "正在切换到浏览器".to_string(),
                Some("chat") => "正在切换到聊天".to_string(),
                _ => "已发送切换请求".to_string(),
            }),
            _ => None,
        }
    }

    fn take_verification_updates(&self) -> Vec<VerificationUpdate> {
        self.verification_updates
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }
}

/// Helper kept crate-internal for formatting UTF-16 buffers if needed by sibling modules.
#[allow(dead_code)]
pub(crate) fn decode_utf16_slice(buf: &[u16]) -> String {
    utf16_buf_to_string(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steam_launch_argv_and_identity_parse_appids() {
        let app_launch = vec![
            r"d:\steam\steam.exe".to_string(),
            "-applaunch".to_string(),
            "2754380".to_string(),
        ];
        assert_eq!(steam_appid_from_launch_argv(&app_launch), Some(2754380));

        let shortcut = vec![
            r"d:\steam\steam.exe".to_string(),
            "--".to_string(),
            "steam://rungameid/12928327391830343680".to_string(),
        ];
        assert_eq!(steam_appid_from_launch_argv(&shortcut), Some(3010110788));

        let regular = vec![
            r"d:\steam\steam.exe".to_string(),
            "--".to_string(),
            "steam://rungameid/2754380".to_string(),
        ];
        assert_eq!(steam_appid_from_launch_argv(&regular), Some(2754380));
        assert_eq!(
            steam_appid_from_launch_argv(&[r"C:\Apps\notepad.exe".to_string()]),
            None
        );

        assert_eq!(steam_appid_from_identity("steam:2754380"), Some(2754380));
        assert_eq!(
            steam_appid_from_identity("steam_shortcut:3010110788"),
            Some(3010110788)
        );
        assert_eq!(steam_appid_from_identity(""), None);

        match make_launch_probe(
            r"d:/steam/steam.exe",
            &["-applaunch".into(), "2754380".into()],
            Some(42),
        ) {
            LaunchProbe::SteamAppId { appid } => assert_eq!(appid, 2754380),
            other => panic!("expected Steam probe, got {other:?}"),
        }
        match make_launch_probe(r"C:\Apps\Notepad.exe", &[], Some(7)) {
            LaunchProbe::ExePath { path, pid } => {
                assert_eq!(path, r"C:\Apps\Notepad.exe");
                assert_eq!(pid, Some(7));
            }
            other => panic!("expected ExePath probe, got {other:?}"),
        }
    }
}
