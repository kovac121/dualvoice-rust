//! Read-only Windows application discovery (Start Menu / Desktop `.lnk`, COM `shell:AppsFolder`
//! UWP apps, Registry App Paths + Uninstall, default browser, and cache-first background refresh).
//!
//! Iron Rule 4: NEVER spawns `powershell.exe` or `cmd.exe`.
//! Iron Rule 5: Personal aliases in `aliases.json` are NEVER overwritten by discovery.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use va_core::app_names::AppVocabulary;
use va_core::contracts::{AppEntry, CoreError, DiscoveryPort, IndexSnapshot, build_index};
use va_core::profile::LocalProfile;
use windows::Win32::Foundation::ERROR_NO_MORE_ITEMS;
use windows::Win32::System::Registry::{
    HKEY, HKEY_CLASSES_ROOT, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY,
    KEY_WOW64_64KEY, REG_DWORD, REG_EXPAND_SZ, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE, RegCloseKey,
    RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::UI::Shell::{
    BHID_EnumItems, IEnumShellItems, IShellItem, IShellItem2, SHCreateItemFromParsingName,
    SIGDN_NORMALDISPLAY,
};
use windows_core::{GUID, HSTRING, Interface, PCWSTR, PWSTR, w};

use crate::com::{
    ComGuard, expand_env_vars, parse_command_executable, pwstr_to_string_and_free,
    resolve_shortcut_in_com,
};
use crate::window::{is_safe_executable, normalize_win_path, win_path_stem_lower};

/// `PKEY_AppUserModel_ID` (`{9F4C2855-9F79-4B39-A8D0-E1D42DE1D5F3}`, pid 5).
const PKEY_APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};

struct OwnedRegKey(HKEY);

impl Drop for OwnedRegKey {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { RegCloseKey(self.0) };
        }
    }
}

fn open_reg_key(root: HKEY, subkey: &str, sam: REG_SAM_FLAGS) -> Option<OwnedRegKey> {
    let subkey_w = HSTRING::from(subkey);
    let mut handle = HKEY::default();
    let err = unsafe { RegOpenKeyExW(root, &subkey_w, 0, sam, &mut handle) };
    if err.is_ok() {
        Some(OwnedRegKey(handle))
    } else {
        None
    }
}

fn query_reg_string(key: HKEY, value_name: Option<&str>) -> Option<String> {
    let name_w = value_name.map(HSTRING::from);
    let name_ptr = name_w
        .as_ref()
        .map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr()));
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut byte_len = 0u32;

    let err = unsafe {
        RegQueryValueExW(
            key,
            name_ptr,
            None,
            Some(&mut reg_type),
            None,
            Some(&mut byte_len),
        )
    };
    if err.is_err() || byte_len == 0 {
        return None;
    }
    if reg_type != REG_SZ && reg_type != REG_EXPAND_SZ {
        return None;
    }

    let u16_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; u16_len];
    let mut actual_bytes = (buf.len() * 2) as u32;
    let err = unsafe {
        RegQueryValueExW(
            key,
            name_ptr,
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr().cast()),
            Some(&mut actual_bytes),
        )
    };
    if err.is_err() {
        return None;
    }

    let valid_u16 = ((actual_bytes as usize) / 2).min(buf.len());
    let slice = &buf[..valid_u16];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    let raw = String::from_utf16_lossy(&slice[..end]);
    Some(expand_env_vars(&raw))
}

fn query_reg_dword(key: HKEY, value_name: &str) -> Option<u32> {
    let name_w = HSTRING::from(value_name);
    let mut reg_type = REG_VALUE_TYPE(0);
    let mut value = 0u32;
    let mut byte_len = std::mem::size_of::<u32>() as u32;
    let err = unsafe {
        RegQueryValueExW(
            key,
            PCWSTR(name_w.as_ptr()),
            None,
            Some(&mut reg_type),
            Some((&mut value as *mut u32).cast()),
            Some(&mut byte_len),
        )
    };
    if err.is_ok() && reg_type == REG_DWORD {
        Some(value)
    } else {
        None
    }
}

fn enum_reg_subkeys(key: HKEY) -> Vec<String> {
    let mut names = Vec::new();
    let mut index = 0u32;
    let mut buf = vec![0u16; 512];

    loop {
        let mut len = buf.len() as u32;
        let err = unsafe {
            RegEnumKeyExW(
                key,
                index,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
                None,
                PWSTR::null(),
                None,
                None,
            )
        };
        if err == ERROR_NO_MORE_ITEMS {
            break;
        }
        if err.is_ok() {
            names.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        index += 1;
    }
    names
}

fn is_network_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.starts_with("\\\\") || s.starts_with("//")
}

fn is_uninstaller_or_noise_shortcut(link_stem: &str, target_path: &str) -> bool {
    let stem = link_stem.trim().to_lowercase();
    let target_stem = win_path_stem_lower(target_path);

    if target_stem.starts_with("unins")
        || target_stem.contains("uninstall")
        || matches!(target_stem.as_str(), "msiexec" | "hh" | "setup")
    {
        return true;
    }

    const NOISE_SUBSTRINGS: &[&str] = &[
        "uninstall",
        "卸载",
        "帮助",
        "readme",
        "自述",
        "manual",
        "手册",
        "documentation",
        "license",
        "许可",
        "changelog",
        "release notes",
        "website",
        "visit ",
        "主页",
        "官网",
    ];
    if NOISE_SUBSTRINGS.iter().any(|kw| stem.contains(kw)) {
        return true;
    }

    stem == "help" || stem.ends_with(" help") || stem.starts_with("help ")
}

fn collect_lnk_files(dir: &Path, recursive: bool, max_depth: usize, out: &mut Vec<PathBuf>) {
    if !dir.is_dir() || is_network_path(dir) {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if path.is_dir() {
            if recursive && max_depth > 0 {
                collect_lnk_files(&path, true, max_depth - 1, out);
            }
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            out.push(path);
        }
    }
}

/// Parse an uninstall `DisplayIcon` string (e.g. `"C:\Program Files\App\app.exe",0`) into a local `.exe`.
pub fn parse_display_icon_exe(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Strip trailing `,index` icon selector (e.g. `,0` or `,-101`).
    let without_idx = if let Some((head, tail)) = trimmed.rsplit_once(',') {
        let t = tail.trim();
        if !t.is_empty()
            && t.trim_start_matches('-')
                .bytes()
                .all(|b| b.is_ascii_digit())
        {
            head.trim()
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    let unquoted = without_idx.trim_matches('"').trim();
    if is_safe_executable(unquoted) {
        Some(unquoted.to_string())
    } else {
        None
    }
}

/// Resolve the user's configured HTTPS default browser executable from Windows Registry
/// without retaining URL placeholders or browser-specific flags.
pub fn default_browser_entry() -> Option<AppEntry> {
    let choice_key = open_reg_key(
        HKEY_CURRENT_USER,
        r"Software\Microsoft\Windows\Shell\Associations\UrlAssociations\https\UserChoice",
        KEY_READ,
    )?;
    let prog_id = query_reg_string(choice_key.0, Some("ProgId"))?;
    let prog_id = prog_id.trim();
    if prog_id.is_empty() {
        return None;
    }

    let cmd_subkey = format!(r"{prog_id}\shell\open\command");
    let cmd_key = open_reg_key(HKEY_CLASSES_ROOT, &cmd_subkey, KEY_READ)?;
    let command = query_reg_string(cmd_key.0, None)?;
    let executable = parse_command_executable(&command)?;

    if !is_safe_executable(&executable) || !Path::new(&executable).is_file() {
        return None;
    }

    Some(AppEntry {
        key: "system_default_browser".into(),
        name: "系统默认浏览器".into(),
        argv: vec![executable],
        aliases: vec!["浏览器".into(), "默认浏览器".into()],
        source: "default_browser".into(),
        identity_hint: "system:https".into(),
        personal_aliases: Vec::new(),
    })
}

/// Read-only Windows implementation of `va_core::contracts::DiscoveryPort`.
pub struct WindowsDiscoveryPort {
    failures: Mutex<Vec<(String, String, String)>>,
}

impl Default for WindowsDiscoveryPort {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsDiscoveryPort {
    pub fn new() -> Self {
        Self {
            failures: Mutex::new(Vec::new()),
        }
    }

    fn clear_failures(&self, source: &str) {
        if let Ok(mut list) = self.failures.lock() {
            list.retain(|(src, _, _)| src != source);
        }
    }

    fn record_failure(&self, source: &str, item: impl Into<String>, err: impl Into<String>) {
        if let Ok(mut list) = self.failures.lock() {
            list.push((source.to_string(), item.into(), err.into()));
        }
    }

    fn enumerate_start_menu(&self) -> Result<Vec<AppEntry>, CoreError> {
        let _com = ComGuard::init_sta().map_err(CoreError::Io)?;
        let mut links: Vec<PathBuf> = Vec::new();

        for var in ["APPDATA", "PROGRAMDATA"] {
            if let Ok(base) = std::env::var(var) {
                let root = PathBuf::from(base).join(r"Microsoft\Windows\Start Menu\Programs");
                if is_network_path(&root) {
                    self.record_failure("start_menu", var, "network directory not scanned");
                    continue;
                }
                collect_lnk_files(&root, true, 8, &mut links);
            }
        }

        // Also scan User Desktop and Public Desktop `.lnk` files (top-level).
        for var in ["USERPROFILE", "PUBLIC"] {
            if let Ok(base) = std::env::var(var) {
                let desktop = PathBuf::from(base).join("Desktop");
                if is_network_path(&desktop) {
                    self.record_failure("start_menu", var, "network directory not scanned");
                    continue;
                }
                collect_lnk_files(&desktop, false, 0, &mut links);
            }
        }

        let mut apps = Vec::new();
        let mut seen_targets: HashSet<(String, String, String)> = HashSet::new();

        for link in links {
            let Some(stem_os) = link.file_stem() else {
                continue;
            };
            let stem = stem_os.to_string_lossy().trim().to_string();
            if stem.is_empty() {
                continue;
            }
            match resolve_shortcut_in_com(&link) {
                Ok(info) => {
                    let target = info.target_path.trim();
                    if target.is_empty() {
                        continue;
                    }
                    if target.starts_with("\\\\") || target.starts_with("//") {
                        self.record_failure(
                            "start_menu",
                            link.to_string_lossy(),
                            "network target not scanned",
                        );
                        continue;
                    }
                    let target_lower = target.to_ascii_lowercase();
                    if target_lower.starts_with("http://")
                        || target_lower.starts_with("https://")
                        || target_lower.starts_with("mailto:")
                        || !is_safe_executable(target)
                        || !Path::new(target).is_file()
                    {
                        continue;
                    }
                    if is_uninstaller_or_noise_shortcut(&stem, target) {
                        continue;
                    }

                    let dedup_key = (
                        stem.to_lowercase(),
                        normalize_win_path(target),
                        info.arguments,
                    );
                    if !seen_targets.insert(dedup_key) {
                        continue;
                    }

                    let link_str = link.to_string_lossy().into_owned();
                    apps.push(AppEntry {
                        key: stem.to_lowercase(),
                        name: stem,
                        argv: vec![link_str.clone()],
                        aliases: Vec::new(),
                        source: "start_menu".into(),
                        identity_hint: link_str.to_lowercase(),
                        personal_aliases: Vec::new(),
                    });
                }
                Err(err) => {
                    self.record_failure("start_menu", link.to_string_lossy(), err);
                }
            }
        }

        Ok(apps)
    }

    fn enumerate_uwp(&self) -> Result<Vec<AppEntry>, CoreError> {
        let _com = ComGuard::init_sta().map_err(CoreError::Io)?;
        let folder: IShellItem =
            unsafe { SHCreateItemFromParsingName(w!("shell:AppsFolder"), None) }
                .map_err(|e| CoreError::Io(format!("SHCreateItemFromParsingName failed: {e}")))?;

        let enumerator: IEnumShellItems = unsafe { folder.BindToHandler(None, &BHID_EnumItems) }
            .map_err(|e| CoreError::Io(format!("BindToHandler(BHID_EnumItems) failed: {e}")))?;

        let mut apps = Vec::new();
        let mut seen_aumid: HashSet<String> = HashSet::new();

        loop {
            let mut batch: [Option<IShellItem>; 1] = [None];
            let mut fetched = 0u32;
            let res = unsafe { enumerator.Next(&mut batch, Some(&mut fetched)) };
            if res.is_err() || fetched == 0 {
                break;
            }
            let Some(item) = batch[0].take() else {
                break;
            };

            let Ok(item2) = item.cast::<IShellItem2>() else {
                continue;
            };
            let aumid = match unsafe { item2.GetString(&PKEY_APP_USER_MODEL_ID) } {
                Ok(ptr) => unsafe { pwstr_to_string_and_free(ptr) },
                Err(_) => continue,
            };
            let aumid = aumid.trim();
            if !aumid.contains('!')
                || !aumid
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'!' | b'-'))
            {
                continue;
            }
            if !seen_aumid.insert(aumid.to_lowercase()) {
                continue;
            }

            let name = match unsafe { item.GetDisplayName(SIGDN_NORMALDISPLAY) } {
                Ok(ptr) => unsafe { pwstr_to_string_and_free(ptr) },
                Err(err) => {
                    self.record_failure("uwp", aumid, format!("{err}"));
                    continue;
                }
            };
            let name = name.trim().to_string();
            if name.is_empty() {
                continue;
            }

            apps.push(AppEntry {
                key: name.to_lowercase(),
                name,
                argv: vec!["explorer.exe".into(), format!("shell:AppsFolder\\{aumid}")],
                aliases: Vec::new(),
                source: "uwp".into(),
                identity_hint: format!("uwp:{aumid}"),
                personal_aliases: Vec::new(),
            });
        }

        Ok(apps)
    }

    fn enumerate_registry(&self) -> Result<Vec<AppEntry>, CoreError> {
        let mut apps = Vec::new();
        let mut seen_exe_paths: HashSet<String> = HashSet::new();

        let hives: [(HKEY, u64); 2] = [
            (HKEY_CURRENT_USER, HKEY_CURRENT_USER.0 as usize as u64),
            (HKEY_LOCAL_MACHINE, HKEY_LOCAL_MACHINE.0 as usize as u64),
        ];
        let views: [REG_SAM_FLAGS; 2] = [KEY_WOW64_32KEY, KEY_WOW64_64KEY];

        // 1. App Paths
        for &(hive, hive_id) in &hives {
            for &view in &views {
                let Some(root) = open_reg_key(
                    hive,
                    r"Software\Microsoft\Windows\CurrentVersion\App Paths",
                    KEY_READ | view,
                ) else {
                    continue;
                };
                for subkey_name in enum_reg_subkeys(root.0) {
                    let Some(subkey) = open_reg_key(root.0, &subkey_name, KEY_READ | view) else {
                        continue;
                    };
                    let Some(raw) = query_reg_string(subkey.0, None) else {
                        continue;
                    };
                    let target = raw.trim().trim_matches('"').to_string();
                    if !is_safe_executable(&target) || !Path::new(&target).is_file() {
                        self.record_failure("registry", &subkey_name, "target unavailable");
                        continue;
                    }
                    let stem = Path::new(&subkey_name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&subkey_name)
                        .trim()
                        .to_string();
                    if stem.is_empty() || is_uninstaller_or_noise_shortcut(&stem, &target) {
                        continue;
                    }
                    seen_exe_paths.insert(normalize_win_path(&target));
                    apps.push(AppEntry {
                        key: stem.to_lowercase(),
                        name: stem,
                        argv: vec![target],
                        aliases: Vec::new(),
                        source: "registry".into(),
                        identity_hint: format!(
                            "{hive_id}:{}:{}",
                            view.0,
                            subkey_name.to_lowercase()
                        ),
                        personal_aliases: Vec::new(),
                    });
                }
            }
        }

        // 2. Uninstall keys (read-only supplementary discovery for installed desktop apps).
        for &(hive, hive_id) in &hives {
            for &view in &views {
                let Some(root) = open_reg_key(
                    hive,
                    r"Software\Microsoft\Windows\CurrentVersion\Uninstall",
                    KEY_READ | view,
                ) else {
                    continue;
                };
                for subkey_name in enum_reg_subkeys(root.0) {
                    let Some(subkey) = open_reg_key(root.0, &subkey_name, KEY_READ | view) else {
                        continue;
                    };
                    if query_reg_dword(subkey.0, "SystemComponent") == Some(1) {
                        continue;
                    }
                    if query_reg_string(subkey.0, Some("ParentKeyName")).is_some()
                        || query_reg_string(subkey.0, Some("ReleaseType")).is_some()
                    {
                        continue;
                    }
                    let Some(display_name) = query_reg_string(subkey.0, Some("DisplayName")) else {
                        continue;
                    };
                    let display_name = display_name.trim().to_string();
                    if display_name.is_empty() {
                        continue;
                    }

                    let candidate_exe = query_reg_string(subkey.0, Some("DisplayIcon"))
                        .and_then(|raw| parse_display_icon_exe(&raw))
                        .filter(|p| Path::new(p).is_file());

                    let Some(target) = candidate_exe else {
                        continue;
                    };
                    if is_uninstaller_or_noise_shortcut(&display_name, &target) {
                        continue;
                    }
                    let norm = normalize_win_path(&target);
                    if !seen_exe_paths.insert(norm) {
                        continue;
                    }

                    apps.push(AppEntry {
                        key: display_name.to_lowercase(),
                        name: display_name,
                        argv: vec![target],
                        aliases: Vec::new(),
                        source: "registry".into(),
                        identity_hint: format!(
                            "uninstall:{hive_id}:{}:{}",
                            view.0,
                            subkey_name.to_lowercase()
                        ),
                        personal_aliases: Vec::new(),
                    });
                }
            }
        }

        Ok(apps)
    }
}

impl DiscoveryPort for WindowsDiscoveryPort {
    fn enumerate_apps(&self, source: &str) -> Result<Vec<AppEntry>, CoreError> {
        self.clear_failures(source);
        match source {
            "default_browser" => match default_browser_entry() {
                Some(entry) => Ok(vec![entry]),
                None => Err(CoreError::Io(
                    "default browser executable unavailable".into(),
                )),
            },
            "start_menu" => self.enumerate_start_menu(),
            "uwp" => self.enumerate_uwp(),
            "registry" => self.enumerate_registry(),
            // Steam games are handled by `va-plugin-steam`; keep this fallback clean and non-failing.
            "steam" => Ok(Vec::new()),
            other => Err(CoreError::Validation(format!(
                "unsupported discovery source: {other}"
            ))),
        }
    }

    fn item_failures(&self) -> Vec<(String, String, String)> {
        self.failures
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

/// Cache-first discovery manager backed by `va_core::profile::LocalProfile`.
///
/// Loads immediately from `index.json` when available, overlays personal aliases from
/// `aliases.json` (never modifying `aliases.json`), and supports synchronous or
/// background full re-indexing.
#[derive(Debug, Clone)]
pub struct CachedDiscovery {
    profile: LocalProfile,
    base: Vec<AppEntry>,
    overrides: Vec<AppEntry>,
    sources: Vec<String>,
}

impl CachedDiscovery {
    pub fn new(profile: LocalProfile) -> Self {
        Self {
            profile,
            base: Vec::new(),
            overrides: Vec::new(),
            sources: vec![
                "default_browser".into(),
                "start_menu".into(),
                "registry".into(),
                "uwp".into(),
            ],
        }
    }

    pub fn with_base(mut self, base: Vec<AppEntry>) -> Self {
        self.base = base;
        self
    }

    pub fn with_overrides(mut self, overrides: Vec<AppEntry>) -> Self {
        self.overrides = overrides;
        self
    }

    pub fn with_sources(mut self, sources: Vec<String>) -> Self {
        self.sources = sources;
        self
    }

    pub fn profile(&self) -> &LocalProfile {
        &self.profile
    }

    /// Load cached snapshot from disk and overlay personal aliases without mutating `aliases.json`.
    pub fn load_cached(&self) -> Option<IndexSnapshot> {
        let cached = self.profile.cached_snapshot()?;
        self.profile.apply(&cached).ok().or(Some(cached))
    }

    /// Run a full discovery scan, overlay personal aliases, and persist `index.json` +
    /// `vocabulary.json` via `LocalProfile::refresh()` without touching existing `aliases.json`.
    pub fn refresh_sync(&self, port: &dyn DiscoveryPort) -> Result<IndexSnapshot, CoreError> {
        let source_refs: Vec<&str> = self.sources.iter().map(String::as_str).collect();
        let raw = build_index(port, &self.base, &self.overrides, &source_refs, true);
        let applied = self.profile.apply(&raw)?;
        let vocabulary = AppVocabulary::new(&applied).export();
        self.profile.refresh(&applied, &vocabulary)?;
        Ok(applied)
    }

    /// Cache-first load: returns `(snapshot, true)` if loaded from cache, or runs a full
    /// synchronous scan and returns `(snapshot, false)` on cold cache.
    pub fn load_or_refresh(
        &self,
        port: &dyn DiscoveryPort,
    ) -> Result<(IndexSnapshot, bool), CoreError> {
        if let Some(cached) = self.load_cached() {
            return Ok((cached, true));
        }
        let fresh = self.refresh_sync(port)?;
        Ok((fresh, false))
    }

    /// Spawn a background worker thread to refresh the index and persist the cache,
    /// invoking `on_complete` when the refreshed snapshot is ready.
    pub fn spawn_refresh<F>(
        &self,
        port: Arc<dyn DiscoveryPort + Send + Sync>,
        on_complete: F,
    ) -> Result<JoinHandle<Result<IndexSnapshot, CoreError>>, CoreError>
    where
        F: FnOnce(&IndexSnapshot) + Send + 'static,
    {
        let this = self.clone();
        thread::Builder::new()
            .name("va-discovery-refresh".into())
            .spawn(move || {
                let result = this.refresh_sync(port.as_ref());
                if let Ok(ref snapshot) = result {
                    on_complete(snapshot);
                }
                result
            })
            .map_err(|e| CoreError::Io(format!("failed to spawn discovery thread: {e}")))
    }
}
