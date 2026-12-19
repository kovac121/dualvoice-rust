//! Lazy-loaded Slint 4-page Material Design 3 desktop dashboard (M5).
//!
//! Lifecycle guarantees:
//! - Tray-first boot creates NO Slint window and spawns NO Slint thread (0 MB Slint overhead).
//! - The first `LazyDashboardHost::open(...)` lazily spawns one dedicated Slint UI thread.
//! - Closing the window drops `DashboardWindow` and all Slint models/framebuffers immediately,
//!   while keeping the underlying winit event loop dormant for clean re-opening on demand.
//! - `update_snapshot(...)` is a zero-cost no-op while the dashboard is closed, and coalesces
//!   rapid updates when open.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Sender, unbounded};
use serde_json::Value;
use slint::{Color, ComponentHandle, ModelRc, SharedString, VecModel, Weak};
use va_core::contracts::AppEntry;

use crate::ui_state::{
    AppCommand, AssistantMode, DashboardPage, DashboardSnapshot, HistoryRecord, IslandPosition,
    LatencyBreakdown, source_label_zh, status_label_zh,
};

slint::include_modules!();

/// Default tail-read byte cap for bounded `pipeline.jsonl` history (2 MB).
pub const DEFAULT_HISTORY_MAX_BYTES: usize = 2_000_000;
/// Default maximum number of history requests returned to the UI.
pub const DEFAULT_HISTORY_MAX_ENTRIES: usize = 100;

/// Sentinel key representing dynamic Windows default microphone routing.
pub const SYSTEM_DEFAULT_INPUT_KEY: &str = "system_default";
/// Chinese display label for dynamic Windows default microphone routing.
pub const SYSTEM_DEFAULT_INPUT_LABEL: &str = "跟随系统默认输入";

/// DualSense shared read-only HID mode identifier.
pub const GAMEPAD_MODE_READONLY: &str = "readonly_hid";
/// DualSense Bluetooth mic + virtual DS4 bridge mode identifier.
pub const GAMEPAD_MODE_BT_BRIDGE: &str = "bt_mic_bridge";
/// Supported DualSense trigger binding presets.
pub const GAMEPAD_BINDING_PRESETS: &[&str] = &[
    "touchpad",
    "two_finger_touch",
    "mute",
    "create",
    "l1+r1",
    "create+r3",
];

/// Filter local discovered apps in real time by display name, key, built-in aliases,
/// or personal aliases (case-insensitive substring match).
pub fn filter_apps<'a>(apps: &'a [AppEntry], query: &str) -> Vec<&'a AppEntry> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return apps.iter().collect();
    }
    apps.iter()
        .filter(|app| {
            app.name.to_lowercase().contains(&needle)
                || app.key.to_lowercase().contains(&needle)
                || app
                    .aliases
                    .iter()
                    .any(|a| a.to_lowercase().contains(&needle))
                || app
                    .personal_aliases
                    .iter()
                    .any(|a| a.to_lowercase().contains(&needle))
        })
        .collect()
}

/// Format a concise single-line Chinese telemetry summary for latency and memory.
pub fn format_latency_summary(latency: &LatencyBreakdown) -> String {
    format!(
        "冷启动 {} · ASR {} · 路由 {} · 执行 {} · TTS {} · 总耗时 {} · 内存 {}",
        format_ms(latency.cold_start_ms),
        format_ms(latency.asr_ms),
        format_ms(latency.route_ms),
        format_ms(latency.exec_ms),
        format_ms(latency.tts_ms),
        format_ms(latency.total_ms),
        format_mb(latency.memory_mb),
    )
}

/// Bounded tail-read of `pipeline.jsonl` (max `max_bytes` from EOF, max `max_entries` requests).
///
/// Supports both grouped multi-event pipeline logs (matching Python `gui/data.py::read_history`
/// and Rust `va_core::audit::AuditLog`) and flat single-line JSONL records.
/// Malformed JSONL lines are skipped gracefully. Returned records are ordered newest-first.
pub fn read_bounded_history(
    path: &Path,
    max_bytes: usize,
    max_entries: usize,
) -> Vec<HistoryRecord> {
    if max_bytes == 0 || max_entries == 0 || !path.is_file() {
        return Vec::new();
    }
    let Ok(mut file) = File::open(path) else {
        return Vec::new();
    };
    let Ok(file_len) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    if file_len == 0 {
        return Vec::new();
    }

    let start = file_len.saturating_sub(max_bytes as u64);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let to_read = (file_len - start) as usize;
    let mut buf = Vec::with_capacity(to_read);
    if file.take(to_read as u64).read_to_end(&mut buf).is_err() {
        return Vec::new();
    }

    let slice = if start > 0 {
        // Discard potentially truncated first line when seeking into the middle of the file.
        match buf.iter().position(|&b| b == b'\n') {
            Some(nl) => &buf[nl + 1..],
            None => return Vec::new(),
        }
    } else {
        &buf[..]
    };

    let text = String::from_utf8_lossy(slice);
    let mut order: Vec<String> = Vec::new();
    let mut grouped: HashMap<String, Vec<Value>> = HashMap::new();
    let mut parents: Vec<(String, String)> = Vec::new();
    let mut flat_seq: usize = 0;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = row.as_object() else {
            continue;
        };

        let request_id = obj
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let Some(ident) = request_id else {
            // Accept flat records that carry an `id` or utterance `text` without `request_id`.
            if obj.contains_key("text") || obj.contains_key("status") {
                flat_seq += 1;
                let fallback_id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| format!("row-{flat_seq}"));
                if !grouped.contains_key(&fallback_id) {
                    order.push(fallback_id.clone());
                }
                grouped.entry(fallback_id).or_default().push(row);
            }
            continue;
        };

        if let Some(parent_id) = obj
            .get("parent_request_id")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty() && *p != ident)
        {
            parents.push((ident.clone(), parent_id.to_owned()));
        }

        if !grouped.contains_key(&ident) {
            order.push(ident.clone());
        }
        grouped.entry(ident).or_default().push(row);
    }

    // Fold child confirmation/choice requests into their parent request when present.
    let mut folded_children: HashSet<String> = HashSet::new();
    for (child, parent) in parents {
        if grouped.contains_key(&parent)
            && !folded_children.contains(&child)
            && let Some(child_events) = grouped.remove(&child)
            && let Some(parent_events) = grouped.get_mut(&parent)
        {
            parent_events.extend(child_events);
            folded_children.insert(child);
        }
    }

    let kept_ids: Vec<String> = order
        .into_iter()
        .filter(|id| grouped.contains_key(id))
        .collect();
    let skip = kept_ids.len().saturating_sub(max_entries);

    let mut records: Vec<HistoryRecord> = kept_ids
        .into_iter()
        .skip(skip)
        .filter_map(|ident| {
            let events = grouped.remove(&ident)?;
            Some(build_history_record(ident, events))
        })
        .collect();

    // Newest-first ordering for UI display.
    records.reverse();
    records
}

/// Export history records to a UTF-8 JSONL file, returning the number of lines written.
pub fn export_history_jsonl(path: &Path, records: &[HistoryRecord]) -> std::io::Result<usize> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let mut file = File::create(path)?;
    for rec in records {
        let line = serde_json::to_string(rec).map_err(std::io::Error::other)?;
        writeln!(file, "{line}")?;
    }
    Ok(records.len())
}

fn build_history_record(request_id: String, events: Vec<Value>) -> HistoryRecord {
    let mut timestamp_display = String::new();
    let mut text = String::new();
    let mut status = String::from("processing");
    let mut message = String::new();
    let mut elapsed_ms: f64 = 0.0;

    for row in &events {
        if timestamp_display.is_empty() {
            if let Some(ts) = row.get("timestamp").and_then(Value::as_str) {
                timestamp_display = format_iso_timestamp(ts);
            } else if let Some(ms) = row.get("timestamp_unix_ms").and_then(Value::as_u64) {
                timestamp_display = format_unix_ms(ms);
            }
        }

        if let Some(ms) = row
            .get("elapsed_ms")
            .or_else(|| row.get("total_ms"))
            .or_else(|| row.get("latency_ms"))
            .and_then(Value::as_f64)
            && ms.is_finite()
            && ms >= elapsed_ms
        {
            elapsed_ms = ms;
        }

        match row.get("event").and_then(Value::as_str) {
            Some("asr_result") => {
                if let Some(t) = row
                    .get("result")
                    .and_then(|r| r.get("text"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("text").and_then(Value::as_str))
                    && !t.is_empty()
                {
                    text = t.to_owned();
                }
            }
            Some("request_start") => {
                if text.is_empty()
                    && let Some(t) = row.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    text = t.to_owned();
                }
            }
            Some("execute_result") => {
                if let Some(m) = row
                    .get("result")
                    .and_then(|r| r.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| row.get("message").and_then(Value::as_str))
                    && !m.is_empty()
                {
                    message = m.to_owned();
                }
            }
            Some("request_end" | "confirmation_end") => {
                if let Some(s) = row.get("status").and_then(Value::as_str)
                    && !s.is_empty()
                {
                    status = s.to_owned();
                }
                if let Some(m) = row.get("message").and_then(Value::as_str)
                    && !m.is_empty()
                {
                    message = m.to_owned();
                }
                if text.is_empty()
                    && let Some(t) = row.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    text = t.to_owned();
                }
            }
            None => {
                // Flat summary record.
                if let Some(t) = row.get("text").and_then(Value::as_str)
                    && !t.is_empty()
                {
                    text = t.to_owned();
                }
                if let Some(s) = row.get("status").and_then(Value::as_str)
                    && !s.is_empty()
                {
                    status = s.to_owned();
                }
                if let Some(m) = row.get("message").and_then(Value::as_str)
                    && !m.is_empty()
                {
                    message = m.to_owned();
                }
            }
            _ => {}
        }
    }

    if timestamp_display.is_empty() {
        timestamp_display = "-".to_owned();
    }

    let status_label = if status == "processing" {
        "处理中".to_owned()
    } else {
        status_label_zh(&status).to_owned()
    };

    let raw_json = if events.len() == 1 {
        serde_json::to_string_pretty(&events[0]).unwrap_or_default()
    } else {
        serde_json::to_string_pretty(&events).unwrap_or_default()
    };

    HistoryRecord {
        request_id,
        timestamp_display,
        text,
        status,
        status_label,
        message,
        elapsed_ms,
        raw_json,
    }
}

fn format_iso_timestamp(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "-".to_owned();
    }
    if let Some((date, rest)) = trimmed.split_once('T') {
        let time_part = rest
            .split(['.', 'Z', '+', '-'])
            .next()
            .unwrap_or(rest)
            .trim();
        if !date.is_empty() && !time_part.is_empty() {
            return format!("{date} {time_part}");
        }
    }
    trimmed.to_owned()
}

/// Convert Unix epoch milliseconds to a deterministic UTC `"YYYY-MM-DD HH:MM:SS"` display string.
fn format_unix_ms(unix_ms: u64) -> String {
    let total_secs = (unix_ms / 1000) as i64;
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (Gregorian calendar).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);

    format!("{year:04}-{m:02}-{d:02} {hour:02}:{minute:02}:{second:02}")
}

fn format_ms(ms: f64) -> String {
    if !ms.is_finite() || ms <= 0.0 {
        "0 ms".to_owned()
    } else {
        format!("{ms:.0} ms")
    }
}

fn format_mb(mb: f64) -> String {
    if !mb.is_finite() || mb <= 0.0 {
        "0.0 MB".to_owned()
    } else {
        format!("{mb:.1} MB")
    }
}

fn color_from_rgb(rgb: u32) -> Color {
    Color::from_rgb_u8(
        ((rgb >> 16) & 0xFF) as u8,
        ((rgb >> 8) & 0xFF) as u8,
        (rgb & 0xFF) as u8,
    )
}

// ============================================================================
// Lazy Slint Dashboard Host
// ============================================================================

type OnClosedCallback = Box<dyn Fn() + Send + Sync>;

enum WorkerMsg {
    Open {
        page: DashboardPage,
        initial_snapshot: Box<DashboardSnapshot>,
        cmd_tx: Sender<AppCommand>,
        on_closed: OnClosedCallback,
    },
    Shutdown,
}

struct LocalUiState {
    all_apps: Vec<AppEntry>,
    filtered_app_meta: Vec<(String, String)>,
    search_query: String,
    choice_token: Option<String>,
    confirm_token: Option<String>,
    cmd_tx: Sender<AppCommand>,
}

thread_local! {
    static ACTIVE_LOCAL_STATE: RefCell<Option<Rc<RefCell<LocalUiState>>>> = const { RefCell::new(None) };
}

/// Manages a lazily-instantiated Slint 4-page Material Design 3 dashboard window.
///
/// Starting the application in tray-first mode constructs `LazyDashboardHost::new()` without
/// touching Slint or spawning any GUI thread. On first `open(...)`, a dedicated Slint thread
/// is spawned. Closing the window drops `DashboardWindow` completely to free its component
/// tree, models, and software framebuffer, while allowing subsequent `open(...)` calls to
/// create a fresh window seamlessly.
pub struct LazyDashboardHost {
    is_open: Arc<AtomicBool>,
    active_weak: Arc<Mutex<Option<Weak<DashboardWindow>>>>,
    pending_snapshot: Arc<Mutex<Option<DashboardSnapshot>>>,
    snapshot_scheduled: Arc<AtomicBool>,
    worker_tx: Mutex<Option<Sender<WorkerMsg>>>,
    worker_join: Mutex<Option<JoinHandle<()>>>,
}

impl Default for LazyDashboardHost {
    fn default() -> Self {
        Self::new()
    }
}

impl LazyDashboardHost {
    /// Construct an idle host. Performs ZERO Slint initialization and spawns ZERO threads.
    pub fn new() -> Self {
        Self {
            is_open: Arc::new(AtomicBool::new(false)),
            active_weak: Arc::new(Mutex::new(None)),
            pending_snapshot: Arc::new(Mutex::new(None)),
            snapshot_scheduled: Arc::new(AtomicBool::new(false)),
            worker_tx: Mutex::new(None),
            worker_join: Mutex::new(None),
        }
    }

    /// Returns `true` while a live `DashboardWindow` is open.
    pub fn is_open(&self) -> bool {
        self.is_open.load(Ordering::Acquire)
    }

    /// Open the Slint dashboard on `page`, or bring it to the front and switch pages if already open.
    pub fn open(
        &self,
        page: DashboardPage,
        initial_snapshot: DashboardSnapshot,
        cmd_tx: Sender<AppCommand>,
        on_closed: Box<dyn Fn() + Send + Sync>,
    ) {
        if self.is_open() {
            let weak_opt = self
                .active_weak
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(weak) = weak_opt {
                let page_idx = page as i32;
                let snap = initial_snapshot.clone();
                let tx_clone = cmd_tx.clone();
                let dispatched = weak.upgrade_in_event_loop(move |win| {
                    ACTIVE_LOCAL_STATE.with(|cell| {
                        if let Some(state_rc) = cell.borrow().as_ref() {
                            state_rc.borrow_mut().cmd_tx = tx_clone;
                            apply_snapshot_to_window(&win, &mut state_rc.borrow_mut(), &snap);
                        }
                    });
                    win.set_active_page(page_idx);
                    win.window().set_minimized(false);
                    let _ = win.show();
                });
                if dispatched.is_ok() {
                    return;
                }
            }
        }

        let tx = self.ensure_worker_thread();
        let _ = tx.send(WorkerMsg::Open {
            page,
            initial_snapshot: Box::new(initial_snapshot),
            cmd_tx,
            on_closed,
        });
    }

    /// Push a runtime state snapshot into the live Slint window.
    ///
    /// Zero-cost no-op when the dashboard is closed. Coalesces rapid updates when open.
    pub fn update_snapshot(&self, snapshot: &DashboardSnapshot) {
        if !self.is_open() {
            return;
        }
        let weak_opt = self
            .active_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(weak) = weak_opt else {
            return;
        };

        {
            let mut slot = self
                .pending_snapshot
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *slot = Some(snapshot.clone());
        }

        if self
            .snapshot_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let pending = Arc::clone(&self.pending_snapshot);
        let scheduled = Arc::clone(&self.snapshot_scheduled);
        let res = weak.upgrade_in_event_loop(move |win| {
            scheduled.store(false, Ordering::Release);
            let next_snap = pending.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(snap) = next_snap {
                ACTIVE_LOCAL_STATE.with(|cell| {
                    if let Some(state_rc) = cell.borrow().as_ref() {
                        apply_snapshot_to_window(&win, &mut state_rc.borrow_mut(), &snap);
                    }
                });
            }
        });
        if res.is_err() {
            self.snapshot_scheduled.store(false, Ordering::Release);
        }
    }

    /// Switch the active page if the dashboard is currently open.
    pub fn set_page(&self, page: DashboardPage) {
        if !self.is_open() {
            return;
        }
        let weak_opt = self
            .active_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(weak) = weak_opt {
            let page_idx = page as i32;
            let _ = weak.upgrade_in_event_loop(move |win| {
                win.set_active_page(page_idx);
            });
        }
    }

    /// Close and destroy the Slint window if open, freeing its UI memory.
    pub fn close(&self) {
        if !self.is_open() {
            return;
        }
        let weak_opt = self
            .active_weak
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(weak) = weak_opt {
            let _ = weak.upgrade_in_event_loop(|win| {
                let _ = win.hide();
                let _ = slint::quit_event_loop();
            });
        }
    }

    fn ensure_worker_thread(&self) -> Sender<WorkerMsg> {
        let mut guard = self.worker_tx.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tx) = guard.as_ref() {
            return tx.clone();
        }

        let (tx, rx) = unbounded::<WorkerMsg>();
        let is_open = Arc::clone(&self.is_open);
        let active_weak = Arc::clone(&self.active_weak);
        let pending_snapshot = Arc::clone(&self.pending_snapshot);
        let snapshot_scheduled = Arc::clone(&self.snapshot_scheduled);

        let handle = thread::Builder::new()
            .name("va-slint-dashboard".to_owned())
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    match msg {
                        WorkerMsg::Shutdown => break,
                        WorkerMsg::Open {
                            page,
                            initial_snapshot,
                            cmd_tx,
                            on_closed,
                        } => {
                            run_dashboard_session(
                                page,
                                *initial_snapshot,
                                cmd_tx,
                                on_closed,
                                &is_open,
                                &active_weak,
                                &pending_snapshot,
                                &snapshot_scheduled,
                            );
                        }
                    }
                }
            })
            .expect("failed to spawn Slint dashboard worker thread");

        *guard = Some(tx.clone());
        *self.worker_join.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        tx
    }
}

impl Drop for LazyDashboardHost {
    fn drop(&mut self) {
        self.close();
        if let Some(tx) = self
            .worker_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(WorkerMsg::Shutdown);
        }
        if let Some(handle) = self
            .worker_join
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_dashboard_session(
    page: DashboardPage,
    initial_snapshot: DashboardSnapshot,
    cmd_tx: Sender<AppCommand>,
    on_closed: OnClosedCallback,
    is_open: &Arc<AtomicBool>,
    active_weak: &Arc<Mutex<Option<Weak<DashboardWindow>>>>,
    pending_snapshot: &Arc<Mutex<Option<DashboardSnapshot>>>,
    snapshot_scheduled: &Arc<AtomicBool>,
) {
    let window = match DashboardWindow::new() {
        Ok(win) => win,
        Err(err) => {
            eprintln!("[va-app] failed to construct Slint DashboardWindow: {err}");
            on_closed();
            return;
        }
    };

    let local_state = Rc::new(RefCell::new(LocalUiState {
        all_apps: Vec::new(),
        filtered_app_meta: Vec::new(),
        search_query: String::new(),
        choice_token: None,
        confirm_token: None,
        cmd_tx,
    }));

    wire_window_callbacks(&window, &local_state);
    window.set_active_page(page as i32);
    apply_snapshot_to_window(&window, &mut local_state.borrow_mut(), &initial_snapshot);

    window.window().on_close_requested(|| {
        let _ = slint::quit_event_loop();
        slint::CloseRequestResponse::HideWindow
    });

    ACTIVE_LOCAL_STATE.with(|cell| {
        *cell.borrow_mut() = Some(Rc::clone(&local_state));
    });
    *active_weak.lock().unwrap_or_else(|e| e.into_inner()) = Some(window.as_weak());
    snapshot_scheduled.store(false, Ordering::Release);
    is_open.store(true, Ordering::Release);

    if let Err(err) = window.show() {
        eprintln!("[va-app] failed to show Slint DashboardWindow: {err}");
    } else if let Err(err) = slint::run_event_loop() {
        eprintln!("[va-app] Slint event loop exited with error: {err}");
    }

    // Explicitly tear down and drop the Slint window & models to reclaim UI memory.
    is_open.store(false, Ordering::Release);
    snapshot_scheduled.store(false, Ordering::Release);
    *active_weak.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *pending_snapshot.lock().unwrap_or_else(|e| e.into_inner()) = None;
    ACTIVE_LOCAL_STATE.with(|cell| {
        *cell.borrow_mut() = None;
    });
    let _ = window.hide();
    drop(window);
    drop(local_state);

    on_closed();
}

fn wire_window_callbacks(window: &DashboardWindow, local_state: &Rc<RefCell<LocalUiState>>) {
    let send_cmd = |state: &Rc<RefCell<LocalUiState>>, cmd: AppCommand| {
        let _ = state.borrow().cmd_tx.send(cmd);
    };

    {
        let st = Rc::clone(local_state);
        window.on_toggle_voice(move || send_cmd(&st, AppCommand::ToggleVoice));
    }
    {
        let st = Rc::clone(local_state);
        window.on_cancel_voice(move || send_cmd(&st, AppCommand::CancelVoice));
    }
    {
        let st = Rc::clone(local_state);
        window.on_interrupt_tts(move || send_cmd(&st, AppCommand::InterruptTts));
    }
    {
        let st = Rc::clone(local_state);
        window.on_submit_text(move |text| {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                send_cmd(&st, AppCommand::SubmitText(trimmed.to_owned()));
            }
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_choose_candidate(move |idx, remember| {
            let token = st.borrow().choice_token.clone().unwrap_or_default();
            if idx >= 0 && !token.is_empty() {
                send_cmd(
                    &st,
                    AppCommand::ChooseCandidate {
                        token,
                        index: idx as usize,
                        remember,
                    },
                );
            }
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_confirm_action(move |approved| {
            let token = st.borrow().confirm_token.clone().unwrap_or_default();
            if !token.is_empty() {
                send_cmd(&st, AppCommand::ConfirmAction { token, approved });
            }
        });
    }
    {
        let st = Rc::clone(local_state);
        let weak = window.as_weak();
        window.on_app_search_changed(move |query| {
            let mut state = st.borrow_mut();
            state.search_query = query.to_string();
            if let Some(win) = weak.upgrade() {
                rebuild_filtered_apps_model(&win, &mut state);
            }
        });
    }
    {
        let st = Rc::clone(local_state);
        let weak = window.as_weak();
        window.on_select_app(move |idx| {
            let state = st.borrow();
            if let Some(win) = weak.upgrade() {
                update_selected_app_props(&win, &state, idx);
            }
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_add_alias(move |app_key, alias| {
            let key = app_key.trim();
            let a = alias.trim();
            if !key.is_empty() && !a.is_empty() {
                send_cmd(
                    &st,
                    AppCommand::AddAlias {
                        app_key: key.to_owned(),
                        alias: a.to_owned(),
                    },
                );
            }
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_remove_alias(move |alias| {
            let a = alias.trim();
            if !a.is_empty() {
                send_cmd(
                    &st,
                    AppCommand::RemoveAlias {
                        alias: a.to_owned(),
                    },
                );
            }
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_rescan_apps(move || send_cmd(&st, AppCommand::RescanApps));
    }
    {
        let st = Rc::clone(local_state);
        window.on_refresh_history(move || send_cmd(&st, AppCommand::RefreshHistory));
    }
    {
        let st = Rc::clone(local_state);
        window.on_export_history(move || send_cmd(&st, AppCommand::ExportHistory(String::new())));
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_input_route(move |selected| {
            let value =
                if selected.as_str() == SYSTEM_DEFAULT_INPUT_LABEL || selected.trim().is_empty() {
                    SYSTEM_DEFAULT_INPUT_KEY.to_owned()
                } else {
                    selected.to_string()
                };
            send_cmd(&st, AppCommand::SetInputRoute(value));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_tts_enabled(move |enabled| send_cmd(&st, AppCommand::SetTtsEnabled(enabled)));
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_tts_voice(move |voice| {
            send_cmd(&st, AppCommand::SetTtsVoice(voice.to_string()));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_wake_enabled(move |enabled| {
            send_cmd(&st, AppCommand::SetWakeEnabled(enabled));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_island_enabled(move |enabled| {
            send_cmd(&st, AppCommand::SetIslandEnabled(enabled));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_island_position(move |is_top| {
            let pos = if is_top {
                IslandPosition::Top
            } else {
                IslandPosition::Center
            };
            send_cmd(&st, AppCommand::SetIslandPosition(pos));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_gamepad_enabled(move |enabled| {
            send_cmd(&st, AppCommand::SetGamepadEnabled(enabled));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_gamepad_mode(move |mode| {
            send_cmd(&st, AppCommand::SetGamepadMode(mode.to_string()));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_gamepad_binding(move |spec| {
            send_cmd(&st, AppCommand::SetGamepadBinding(spec.to_string()));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_set_diagnostics_save_wav(move |enabled| {
            send_cmd(&st, AppCommand::SetDiagnosticsSaveWav(enabled));
        });
    }
    {
        let st = Rc::clone(local_state);
        window.on_replay_diagnostic_wav(move |path| {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                send_cmd(&st, AppCommand::ReplayDiagnosticWav(trimmed.to_owned()));
            }
        });
    }
}

fn apply_snapshot_to_window(
    window: &DashboardWindow,
    state: &mut LocalUiState,
    snapshot: &DashboardSnapshot,
) {
    // Page 0: Console
    window.set_mode_badge(SharedString::from(snapshot.mode.badge_zh()));
    window.set_mode_accent(color_from_rgb(snapshot.mode.accent_rgb()));
    window.set_is_recording(snapshot.mode == AssistantMode::Recording);
    window.set_is_playing(snapshot.mode == AssistantMode::Playing);
    window.set_is_active(snapshot.mode.is_active());
    window.set_status_line(SharedString::from(if snapshot.status_line.is_empty() {
        "纯本地离线语音助手"
    } else {
        snapshot.status_line.as_str()
    }));
    window.set_audio_level(snapshot.audio_level.clamp(0.0, 1.0));
    window.set_partial_text(SharedString::from(snapshot.partial_text.as_str()));
    window.set_final_text(SharedString::from(snapshot.final_text.as_str()));
    window.set_last_result_status(SharedString::from(snapshot.last_result_status.as_str()));
    let status_label = if snapshot.last_result_status.is_empty() {
        ""
    } else {
        status_label_zh(&snapshot.last_result_status)
    };
    window.set_last_result_status_label(SharedString::from(status_label));
    window.set_last_result_message(SharedString::from(snapshot.last_result_message.as_str()));

    state.choice_token = snapshot.choice_token.clone();
    let choice_rows: Vec<ChoiceRowItem> = snapshot
        .choices
        .iter()
        .enumerate()
        .map(|(idx, c)| {
            let detail = match (c.matched.is_empty(), c.location.is_empty()) {
                (false, false) => format!("命中「{}」· {}", c.matched, c.location),
                (false, true) => format!("命中「{}」", c.matched),
                (true, false) => c.location.clone(),
                (true, true) => c.key.clone(),
            };
            ChoiceRowItem {
                index: idx as i32,
                display_index: (idx + 1) as i32,
                name: SharedString::from(c.name.as_str()),
                source_label: SharedString::from(source_label_zh(&c.source)),
                detail: SharedString::from(detail),
                score_text: SharedString::from(format!("{:.0}%", c.score.clamp(0.0, 100.0))),
            }
        })
        .collect();
    window.set_choices(ModelRc::from(Rc::new(VecModel::from(choice_rows))));
    window.set_selected_choice(snapshot.selected_choice as i32);

    state.confirm_token = snapshot.confirm_token.clone();
    window.set_confirm_prompt(SharedString::from(snapshot.confirm_prompt.as_str()));

    window.set_cold_start_text(SharedString::from(format_ms(
        snapshot.latency.cold_start_ms,
    )));
    window.set_asr_ms_text(SharedString::from(format_ms(snapshot.latency.asr_ms)));
    window.set_route_ms_text(SharedString::from(format_ms(snapshot.latency.route_ms)));
    window.set_exec_ms_text(SharedString::from(format_ms(snapshot.latency.exec_ms)));
    window.set_tts_ms_text(SharedString::from(format_ms(snapshot.latency.tts_ms)));
    window.set_total_ms_text(SharedString::from(format_ms(snapshot.latency.total_ms)));
    window.set_memory_mb_text(SharedString::from(format_mb(snapshot.latency.memory_mb)));

    // Page 1: Apps & Aliases
    state.all_apps = snapshot.apps.clone();
    window.set_total_app_count(snapshot.apps.len() as i32);
    rebuild_filtered_apps_model(window, state);

    // Page 2: Request History
    let history_rows: Vec<HistoryRowItem> = snapshot
        .history
        .iter()
        .map(|h| HistoryRowItem {
            request_id: SharedString::from(h.request_id.as_str()),
            timestamp_display: SharedString::from(h.timestamp_display.as_str()),
            text: SharedString::from(h.text.as_str()),
            status: SharedString::from(h.status.as_str()),
            status_label: SharedString::from(if h.status_label.is_empty() {
                status_label_zh(&h.status)
            } else {
                h.status_label.as_str()
            }),
            message: SharedString::from(h.message.as_str()),
            elapsed_display: SharedString::from(format_ms(h.elapsed_ms)),
            raw_json: SharedString::from(h.raw_json.as_str()),
        })
        .collect();
    let hist_len = history_rows.len() as i32;
    window.set_history(ModelRc::from(Rc::new(VecModel::from(history_rows))));
    let current_hist = window.get_selected_history_index();
    if hist_len == 0 || current_hist < 0 || current_hist >= hist_len {
        window.set_selected_history_index(0);
    }

    // Page 3: Settings & Diagnostics
    let s = &snapshot.settings;
    let mut input_items: Vec<SharedString> = vec![SharedString::from(SYSTEM_DEFAULT_INPUT_LABEL)];
    for dev in &s.available_inputs {
        let trimmed = dev.trim();
        if !trimmed.is_empty()
            && trimmed != SYSTEM_DEFAULT_INPUT_KEY
            && trimmed != SYSTEM_DEFAULT_INPUT_LABEL
            && !input_items.iter().any(|x| x.as_str() == trimmed)
        {
            input_items.push(SharedString::from(trimmed));
        }
    }
    let desired_input_label =
        if s.input_mode.trim().is_empty() || s.input_mode == SYSTEM_DEFAULT_INPUT_KEY {
            SYSTEM_DEFAULT_INPUT_LABEL
        } else {
            s.input_mode.as_str()
        };
    let input_idx = match input_items
        .iter()
        .position(|x| x.as_str() == desired_input_label)
    {
        Some(idx) => idx,
        None => {
            input_items.push(SharedString::from(desired_input_label));
            input_items.len() - 1
        }
    };
    window.set_available_inputs(ModelRc::from(Rc::new(VecModel::from(input_items))));
    window.set_selected_input_index(input_idx as i32);
    window.set_selected_input_label(SharedString::from(desired_input_label));

    window.set_tts_enabled(s.tts_enabled);
    let mut voice_items: Vec<SharedString> = s
        .available_voices
        .iter()
        .filter(|v| !v.trim().is_empty())
        .map(|v| SharedString::from(v.as_str()))
        .collect();
    let voice_idx = if !s.tts_voice.is_empty() {
        match voice_items.iter().position(|v| v.as_str() == s.tts_voice) {
            Some(idx) => idx as i32,
            None => {
                voice_items.push(SharedString::from(s.tts_voice.as_str()));
                (voice_items.len() - 1) as i32
            }
        }
    } else if !voice_items.is_empty() {
        0
    } else {
        -1
    };
    let voice_label = if voice_idx >= 0 {
        voice_items[voice_idx as usize].clone()
    } else {
        SharedString::new()
    };
    window.set_available_voices(ModelRc::from(Rc::new(VecModel::from(voice_items))));
    window.set_selected_voice_index(voice_idx);
    window.set_selected_voice_label(voice_label);

    window.set_wake_available(s.wake_available);
    window.set_wake_enabled(s.wake_available && s.wake_enabled);
    window.set_island_enabled(s.island_enabled);
    window.set_island_position_top(s.island_position == IslandPosition::Top);

    window.set_gamepad_enabled(s.gamepad_enabled);
    window.set_gamepad_mode(SharedString::from(if s.gamepad_mode.is_empty() {
        GAMEPAD_MODE_READONLY
    } else {
        s.gamepad_mode.as_str()
    }));
    window.set_gamepad_binding(SharedString::from(if s.gamepad_binding.is_empty() {
        "mute"
    } else {
        s.gamepad_binding.as_str()
    }));
    window.set_gamepad_active_binding(SharedString::from(if s.gamepad_active_binding.is_empty() {
        s.gamepad_binding.as_str()
    } else {
        s.gamepad_active_binding.as_str()
    }));
    window.set_gamepad_connected(s.gamepad_connected);
    window.set_gamepad_product(SharedString::from(s.gamepad_product.as_str()));
    window.set_untethered_detected(s.untethered_detected);

    window.set_diagnostics_save_wav(s.diagnostics_save_wav);
    window.set_last_diagnostic_wav(SharedString::from(s.last_diagnostic_wav.as_str()));
}

fn rebuild_filtered_apps_model(window: &DashboardWindow, state: &mut LocalUiState) {
    let filtered = filter_apps(&state.all_apps, &state.search_query);
    state.filtered_app_meta = filtered
        .iter()
        .map(|app| (app.key.clone(), app.name.clone()))
        .collect();

    let rows: Vec<AppRowItem> = filtered
        .into_iter()
        .map(|app| {
            let personal: Vec<SharedString> = app
                .personal_aliases
                .iter()
                .map(|a| SharedString::from(a.as_str()))
                .collect();
            AppRowItem {
                key: SharedString::from(app.key.as_str()),
                name: SharedString::from(app.name.as_str()),
                source_label: SharedString::from(source_label_zh(&app.source)),
                aliases_summary: SharedString::from(app.aliases.join(" / ")),
                personal_aliases: ModelRc::from(Rc::new(VecModel::from(personal))),
            }
        })
        .collect();

    let count = rows.len() as i32;
    window.set_apps(ModelRc::from(Rc::new(VecModel::from(rows))));

    let current = window.get_selected_app_index();
    let clamped = if count == 0 || current < 0 || current >= count {
        0
    } else {
        current
    };
    window.set_selected_app_index(clamped);
    update_selected_app_props(window, state, clamped);
}

fn update_selected_app_props(window: &DashboardWindow, state: &LocalUiState, idx: i32) {
    if idx >= 0
        && let Some((key, name)) = state.filtered_app_meta.get(idx as usize)
    {
        window.set_selected_app_key(SharedString::from(key.as_str()));
        window.set_selected_app_name(SharedString::from(name.as_str()));
    } else {
        window.set_selected_app_key(SharedString::new());
        window.set_selected_app_name(SharedString::new());
    }
}
