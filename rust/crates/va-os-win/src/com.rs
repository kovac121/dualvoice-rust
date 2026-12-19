//! Internal COM helpers, read-only `.lnk` resolution, environment variable expansion,
//! and Windows command-line tokenization.

use std::path::Path;

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};
use windows_core::{HSTRING, Interface, PWSTR};

/// RAII guard for apartment-threaded COM initialization on the current thread.
pub(crate) struct ComGuard {
    should_uninit: bool,
}

impl ComGuard {
    pub(crate) fn init_sta() -> Result<Self, String> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.is_ok() {
            Ok(Self {
                should_uninit: true,
            })
        } else if hr == RPC_E_CHANGED_MODE {
            // Thread already initialized in another apartment; usable without calling CoUninitialize.
            Ok(Self {
                should_uninit: false,
            })
        } else {
            Err(format!("CoInitializeEx failed: {hr:?}"))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe { CoUninitialize() };
        }
    }
}

/// Convert a COM-allocated `PWSTR` to a Rust `String` and free it with `CoTaskMemFree`.
pub(crate) unsafe fn pwstr_to_string_and_free(ptr: PWSTR) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let text = unsafe { ptr.to_string().unwrap_or_default() };
    unsafe { CoTaskMemFree(Some(ptr.0.cast())) };
    text
}

/// Convert a null-terminated UTF-16 buffer slice to a `String`.
pub(crate) fn utf16_buf_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Expand `%VAR%` environment variables (case-insensitive on Windows), preserving unknown `%VAR%`.
pub fn expand_env_vars(input: &str) -> String {
    if !input.contains('%') {
        return input.to_string();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let rest = &input[idx + 1..];
        if let Some(close_rel) = rest.find('%') {
            let var_name = &rest[..close_rel];
            if !var_name.is_empty()
                && !var_name.contains([' ', '\t', '\\', '/'])
                && let Ok(val) = std::env::var(var_name)
            {
                out.push_str(&val);
                let target_end = idx + 1 + close_rel;
                while let Some(&(next_i, _)) = chars.peek() {
                    chars.next();
                    if next_i == target_end {
                        break;
                    }
                }
                continue;
            }
        }
        out.push(ch);
    }
    out
}

/// Metadata extracted read-only from a Windows `.lnk` shell shortcut.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutInfo {
    pub target_path: String,
    pub arguments: String,
    pub working_dir: String,
}

/// Resolve a `.lnk` file read-only via COM (`IShellLinkW` + `IPersistFile`).
/// Never calls `Resolve()` with UI and never executes the target.
pub fn resolve_shortcut(path: &Path) -> Result<ShortcutInfo, String> {
    let _com = ComGuard::init_sta()?;
    resolve_shortcut_in_com(path)
}

/// Resolve a `.lnk` file assuming COM is already initialized on the current thread.
pub(crate) fn resolve_shortcut_in_com(path: &Path) -> Result<ShortcutInfo, String> {
    let link: IShellLinkW = unsafe { CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER) }
        .map_err(|e| format!("CoCreateInstance(ShellLink) failed: {e}"))?;
    let persist: IPersistFile = link
        .cast()
        .map_err(|e| format!("QueryInterface(IPersistFile) failed: {e}"))?;

    let wide_path = HSTRING::from(path.as_os_str());
    unsafe { persist.Load(&wide_path, STGM_READ) }
        .map_err(|e| format!("IPersistFile::Load failed: {e}"))?;

    let mut target_buf = vec![0u16; 1024];
    unsafe {
        link.GetPath(&mut target_buf, std::ptr::null_mut(), 0)
            .map_err(|e| format!("IShellLinkW::GetPath failed: {e}"))?;
    }
    let raw_target = utf16_buf_to_string(&target_buf);
    let target_path = expand_env_vars(raw_target.trim());

    let mut args_buf = vec![0u16; 2048];
    let arguments = match unsafe { link.GetArguments(&mut args_buf) } {
        Ok(()) => utf16_buf_to_string(&args_buf).trim().to_string(),
        Err(_) => String::new(),
    };

    let mut dir_buf = vec![0u16; 1024];
    let working_dir = match unsafe { link.GetWorkingDirectory(&mut dir_buf) } {
        Ok(()) => expand_env_vars(utf16_buf_to_string(&dir_buf).trim()),
        Err(_) => String::new(),
    };

    Ok(ShortcutInfo {
        target_path,
        arguments,
        working_dir,
    })
}

/// Tokenize a Windows command-line string following standard CommandLineToArgvW quoting rules.
///
/// Used purely for parsing registry command templates (e.g. `HKCR\<ProgId>\shell\open\command`)
/// and `.lnk` argument strings into an explicit `argv` vector — never passed to a shell.
pub fn tokenize_command_line(command: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let chars: Vec<char> = command.chars().collect();
    let len = chars.len();
    let mut i = 0;

    while i < len {
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }

        let mut token = String::new();
        let mut in_quotes = false;
        while i < len {
            let ch = chars[i];
            if ch == '\\' {
                let mut slashes = 0usize;
                while i < len && chars[i] == '\\' {
                    slashes += 1;
                    i += 1;
                }
                if i < len && chars[i] == '"' {
                    for _ in 0..(slashes / 2) {
                        token.push('\\');
                    }
                    if slashes % 2 == 1 {
                        token.push('"');
                        i += 1;
                    } else {
                        in_quotes = !in_quotes;
                        i += 1;
                    }
                } else {
                    for _ in 0..slashes {
                        token.push('\\');
                    }
                }
            } else if ch == '"' {
                if in_quotes && i + 1 < len && chars[i + 1] == '"' {
                    token.push('"');
                    i += 2;
                } else {
                    in_quotes = !in_quotes;
                    i += 1;
                }
            } else if ch.is_whitespace() && !in_quotes {
                break;
            } else {
                token.push(ch);
                i += 1;
            }
        }
        tokens.push(token);
    }

    tokens
}

/// Extract the leading `.exe` executable path from a Windows registry command string
/// (such as `HKCR\<ProgId>\shell\open\command`), discarding URL placeholders and flags.
///
/// Mirrors `core/discovery.py::_default_browser` safety rules:
/// - Rejects UNC/network paths (`\\` or `//`).
/// - Rejects relative paths or non-`.exe` targets.
/// - Handles both quoted paths (`"C:\Program Files\...\chrome.exe" -- "%1"`)
///   and unquoted paths (`C:\Apps\browser.exe %1`), as well as unquoted paths with spaces
///   ending in `.exe`.
pub fn parse_command_executable(command: &str) -> Option<String> {
    let expanded = expand_env_vars(command);
    let trimmed = expanded.trim_start();
    if trimmed.is_empty() {
        return None;
    }

    let candidate = if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        let inner = &rest[..end];
        if inner.contains(['\r', '\n']) {
            return None;
        }
        inner.trim().to_string()
    } else {
        // First try standard whitespace-delimited token (matches core/discovery.py regex).
        let first = trimmed.split_whitespace().next()?;
        if first.to_ascii_lowercase().ends_with(".exe") {
            first.to_string()
        } else {
            // Fallback for legacy unquoted paths with spaces like `C:\Program Files\App\app.exe %1`.
            let lower = trimmed.to_ascii_lowercase();
            let exe_pos = lower.find(".exe")?;
            let end = exe_pos + 4;
            if end < trimmed.len() && !trimmed.as_bytes()[end].is_ascii_whitespace() {
                return None;
            }
            trimmed[..end].trim().to_string()
        }
    };

    if candidate.is_empty()
        || !candidate.to_ascii_lowercase().ends_with(".exe")
        || candidate.starts_with("\\\\")
        || candidate.starts_with("//")
        || candidate.contains('\0')
    {
        return None;
    }

    // Require an absolute drive-letter path (e.g., `C:\...`), rejecting ADS (`:` after index 2).
    let bytes = candidate.as_bytes();
    if bytes.len() < 4 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    if bytes[2] != b'\\' && bytes[2] != b'/' {
        return None;
    }
    if candidate[2..].contains(':') {
        return None;
    }

    Some(candidate)
}
