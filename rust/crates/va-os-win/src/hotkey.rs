//! Standard global push-to-talk hotkey listener (supports `F24` and other safe keys).
//!
//! Policy (`PLAN.md §7.1`): users map their controller button to this standard Windows
//! hotkey in their own external remapping tool; this module contains ZERO third-party
//! process special cases and never writes HID output reports.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::input::{KeySpec, parse_key};

/// Configuration for the standard global PTT hotkey entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HotkeyPttConfig {
    pub enabled: bool,
    /// Canonical key name (default `"f24"`).
    pub key: String,
    pub min_hold_ms: f64,
    pub debounce_ms: f64,
}

impl Default for HotkeyPttConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            key: "f24".to_string(),
            min_hold_ms: 180.0,
            debounce_ms: 25.0,
        }
    }
}

impl HotkeyPttConfig {
    pub fn normalize(&mut self) {
        self.key = self.key.trim().to_ascii_lowercase();
        if self.key.is_empty() {
            self.key = "f24".to_string();
        }
        if !self.min_hold_ms.is_finite() {
            self.min_hold_ms = 180.0;
        }
        if !self.debounce_ms.is_finite() {
            self.debounce_ms = 25.0;
        }
        self.min_hold_ms = self.min_hold_ms.max(0.0);
        self.debounce_ms = self.debounce_ms.max(0.0);
    }

    pub fn resolved_key(&self) -> Option<KeySpec> {
        parse_key(&self.key)
    }

    pub fn is_valid(&self) -> bool {
        self.resolved_key().is_some()
    }
}

/// Events emitted by the global PTT hotkey state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyPttEvent {
    Start,
    Commit,
    Cancel,
}

impl HotkeyPttEvent {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "ptt_start",
            Self::Commit => "ptt_submit",
            Self::Cancel => "ptt_cancel",
        }
    }
}

/// Pure deterministic hold-to-talk state machine for a single global hotkey.
#[derive(Debug, Clone)]
pub struct HotkeyPttMachine {
    debounce_ms: f64,
    min_hold_ms: f64,
    raw_pressed: bool,
    raw_since_ms: f64,
    stable_pressed: bool,
    active: bool,
    active_since_ms: f64,
}

impl HotkeyPttMachine {
    pub fn new(debounce_ms: f64, min_hold_ms: f64) -> Self {
        Self {
            debounce_ms: if debounce_ms.is_finite() {
                debounce_ms.max(0.0)
            } else {
                0.0
            },
            min_hold_ms: if min_hold_ms.is_finite() {
                min_hold_ms.max(0.0)
            } else {
                0.0
            },
            raw_pressed: false,
            raw_since_ms: 0.0,
            stable_pressed: false,
            active: false,
            active_since_ms: 0.0,
        }
    }

    pub const fn active(&self) -> bool {
        self.active
    }

    pub fn reset(&mut self) -> Vec<HotkeyPttEvent> {
        let was_active = self.active;
        self.raw_pressed = false;
        self.raw_since_ms = 0.0;
        self.stable_pressed = false;
        self.active = false;
        self.active_since_ms = 0.0;
        if was_active {
            vec![HotkeyPttEvent::Cancel]
        } else {
            Vec::new()
        }
    }

    pub fn update_ms(&mut self, pressed: bool, now_ms: f64) -> Vec<HotkeyPttEvent> {
        if pressed != self.raw_pressed {
            self.raw_pressed = pressed;
            self.raw_since_ms = now_ms;
            if self.debounce_ms > 0.0 {
                return Vec::new();
            }
        }
        if pressed == self.stable_pressed {
            return Vec::new();
        }
        if self.debounce_ms > 0.0 && (now_ms - self.raw_since_ms) < self.debounce_ms {
            return Vec::new();
        }
        self.stable_pressed = pressed;
        if pressed {
            self.active = true;
            self.active_since_ms = now_ms;
            vec![HotkeyPttEvent::Start]
        } else if self.active {
            let held = now_ms - self.active_since_ms;
            self.active = false;
            if held < self.min_hold_ms {
                vec![HotkeyPttEvent::Cancel]
            } else {
                vec![HotkeyPttEvent::Commit]
            }
        } else {
            Vec::new()
        }
    }

    pub fn update_secs(&mut self, pressed: bool, now_s: f64) -> Vec<HotkeyPttEvent> {
        self.update_ms(pressed, now_s * 1000.0)
    }
}

/// Injectable key-down probe for deterministic tests.
pub trait KeyStateSource: Send + 'static {
    fn is_key_down(&self, vk: u16) -> bool;
}

/// Win32 `GetAsyncKeyState`-backed global key state probe.
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32KeyStateSource;

impl KeyStateSource for Win32KeyStateSource {
    fn is_key_down(&self, vk: u16) -> bool {
        #[cfg(windows)]
        {
            use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
            let state = unsafe { GetAsyncKeyState(i32::from(vk)) };
            (state as u16 & 0x8000) != 0
        }
        #[cfg(not(windows))]
        {
            let _ = vk;
            false
        }
    }
}

/// Injectable clock (milliseconds).
pub type HotkeyClockFn = Arc<dyn Fn() -> f64 + Send + Sync>;
/// Event callback invoked from the hotkey listener thread.
pub type HotkeyEventCallback = Arc<dyn Fn(HotkeyPttEvent) + Send + Sync>;

/// Background global PTT hotkey watcher.
pub struct PttHotkeyWatcher {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    key_name: String,
}

impl PttHotkeyWatcher {
    /// Start polling a global key via Win32 `GetAsyncKeyState`.
    pub fn start_win32(
        config: &HotkeyPttConfig,
        on_event: HotkeyEventCallback,
    ) -> Result<Self, String> {
        let start = std::time::Instant::now();
        Self::start_with_source(
            config,
            Box::new(Win32KeyStateSource),
            Duration::from_millis(10),
            Arc::new(move || start.elapsed().as_secs_f64() * 1000.0),
            on_event,
        )
    }

    /// Start with an injectable key source, poll interval, and clock (for tests).
    pub fn start_with_source(
        config: &HotkeyPttConfig,
        source: Box<dyn KeyStateSource>,
        poll_interval: Duration,
        clock: HotkeyClockFn,
        on_event: HotkeyEventCallback,
    ) -> Result<Self, String> {
        let mut cfg = config.clone();
        cfg.normalize();
        let spec = cfg
            .resolved_key()
            .ok_or_else(|| format!("不支持的全局热键：{}", cfg.key))?;
        if !cfg.enabled {
            return Ok(Self {
                stop: Arc::new(AtomicBool::new(true)),
                thread: None,
                key_name: spec.canonical.to_string(),
            });
        }

        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let poll_interval = poll_interval.max(Duration::from_millis(2));
        let key_name = spec.canonical.to_string();
        let vk = spec.vk;
        let min_hold_ms = cfg.min_hold_ms;
        let debounce_ms = cfg.debounce_ms;

        let handle = thread::Builder::new()
            .name("va-global-ptt-hotkey".to_string())
            .spawn(move || {
                let mut machine = HotkeyPttMachine::new(debounce_ms, min_hold_ms);
                while !thread_stop.load(Ordering::Relaxed) {
                    let pressed = source.is_key_down(vk);
                    let now_ms = clock();
                    for event in machine.update_ms(pressed, now_ms) {
                        on_event(event);
                    }
                    let mut slept = Duration::ZERO;
                    while slept < poll_interval && !thread_stop.load(Ordering::Relaxed) {
                        let step = (poll_interval - slept).min(Duration::from_millis(5));
                        thread::sleep(step);
                        slept += step;
                    }
                }
                for event in machine.reset() {
                    on_event(event);
                }
            })
            .map_err(|e| format!("无法启动全局热键线程：{e}"))?;

        Ok(Self {
            stop,
            thread: Some(handle),
            key_name,
        })
    }

    pub fn key_name(&self) -> &str {
        &self.key_name
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|h| !h.is_finished())
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for PttHotkeyWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hotkey_machine_debounce_hold_short_tap_and_commit() {
        let mut m = HotkeyPttMachine::new(20.0, 180.0);
        assert!(m.update_ms(true, 0.0).is_empty());
        assert_eq!(m.update_ms(true, 25.0), vec![HotkeyPttEvent::Start]);
        assert_eq!(m.update_ms(false, 300.0), Vec::<HotkeyPttEvent>::new());
        assert_eq!(m.update_ms(false, 330.0), vec![HotkeyPttEvent::Commit]);

        let mut short = HotkeyPttMachine::new(0.0, 180.0);
        assert_eq!(short.update_ms(true, 0.0), vec![HotkeyPttEvent::Start]);
        assert_eq!(short.update_ms(false, 50.0), vec![HotkeyPttEvent::Cancel]);
    }

    #[test]
    fn f24_is_a_valid_canonical_hotkey() {
        let cfg = HotkeyPttConfig::default();
        assert_eq!(cfg.key, "f24");
        let spec = cfg.resolved_key().expect("f24 supported");
        assert_eq!(spec.canonical, "f24");
        assert_eq!(spec.vk, 0x87);
        assert!(parse_key("F24").is_some());
    }
}
