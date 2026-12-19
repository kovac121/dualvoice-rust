//! DualSense / DualSense Edge gamepad subsystem for Voice Assistant.
//!
//! Provides two cleanly switchable modes sharing the exact same protocol parser and
//! deterministic PTT / Dynamic Island navigation state machine:
//! - **Mode A (`hid_readonly`)**: Shared strictly read-only HID listener (`GENERIC_READ`,
//!   zero output reports) with automatic `DS5 Untethered` Mute-key avoidance.
//! - **Mode B (`bt_bridge`)**: DualSense Bluetooth built-in mic (`0x36` TX / `0x31` `0xD4`
//!   Opus RX -> 48 kHz to 16 kHz anti-aliased PCM16) + Win32 `DeviceIoControl` ViGEmBus
//!   virtual DualShock 4 bridge.

pub mod bt_bridge;
pub mod hid_readonly;
pub mod protocol;

pub use bt_bridge::{
    AUDIO_MASK_MIC_OFF, AUDIO_MASK_MIC_ON, BtBridgeError, BtBridgeOptions, BtBridgePrerequisites,
    DS4_PID, DS4_VID, Ds4ReportC, Ds4ReportState, Ds4SubmitReportC, DualSenseBtMicBridge,
    DynamicOpusDecoder, HidDuplexHandle, HidDuplexSource, IOCTL_DS4_SUBMIT_REPORT,
    IOCTL_VIGEM_CHECK_VERSION, IOCTL_VIGEM_PLUGIN_TARGET, IOCTL_VIGEM_UNPLUG_TARGET,
    IOCTL_VIGEM_WAIT_DEVICE_READY, MIC_DEFAULT_VOLUME, MIC_OPUS_BYTES, MIC_OPUS_FRAME_SAMPLES,
    MIC_OPUS_RATE, MIC_OUTPUT_FRAME_SAMPLES, MIC_OUTPUT_RATE, MIC_TOC, OPUS_DLL_NAMES,
    OpusDecoderFactory, OpusDecoderPort, REPORT_36_SIZE, STATE_SNAP_SIZE, TX_INTERVAL_NANOS,
    VirtualDs4Sink, VirtualDs4SinkFactory, Win32DualSenseDuplexSource, Win32ViGEmDs4Sink,
    build_0x36_mic_report, check_bt_bridge_prerequisites, decimate_48k_to_16k_pcm16,
    ds5_report_to_ds4, extract_mic_opus_frame, hid_path_to_instance_id, opus_decoder_available,
    vigem_bus_available,
};
pub use hid_readonly::{
    ClockFn, HidDeviceHandle, HidDeviceInfo, HidReportSource, ReadOnlyHidWatcher,
    UntetheredCheckerFn, WatcherOptions, Win32DualSenseSource, is_any_process_running,
    is_ds5_untethered_running,
};
pub use protocol::{
    ALL_CANONICAL_BUTTONS, BINDING_PRESETS, DUALSENSE_EDGE_PID, DUALSENSE_PID, DualSenseButtons,
    DualSenseTransport, GamepadConfig, GamepadEvent, GamepadNavDetector, GamepadPttStateMachine,
    GamepadStateMachine, NAV_BUTTON_ACTIONS, NavAction, ProtocolError, PttAction, PttMode,
    SONY_VID, TOUCHPAD_TAP_HOLD_MS_DEFAULT, TapHoldUpdate, TouchPoint, TouchpadTapHoldRouter,
    UNTETHERED_PROCESS_NAMES, UNTETHERED_SAFE_DEFAULT_BINDING, button_label,
    canonical_binding_spec, crc32_ieee, dualsense_product_name, format_binding,
    format_binding_spec, normalize_button_name, parse_binding, parse_dualsense_report,
    parse_touch_points, resolve_effective_binding, verify_bt_input_crc32,
};

use crossbeam_channel::Sender;

pub const CRATE_NAME: &str = "va-gamepad";
pub const CORE_CRATE_NAME: &str = va_core::CRATE_NAME;

/// Active operating mode of [`GamepadService`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GamepadMode {
    /// Mode A: Shared read-only HID listener + `DS5 Untethered` avoidance.
    ReadOnlyHid,
    /// Mode B: DualSense Bluetooth Opus mic + ViGEmBus virtual DS4 bridge.
    BtMicBridge,
}

enum ActiveBackend {
    ReadOnly(ReadOnlyHidWatcher),
    BtBridge(DualSenseBtMicBridge),
}

/// Unified controller managing Mode A (`hid_readonly`) and Mode B (`bt_bridge`) with clean
/// runtime switching.
pub struct GamepadService {
    config: GamepadConfig,
    event_tx: Sender<GamepadEvent>,
    audio_tx: Option<Sender<Vec<i16>>>,
    backend: Option<ActiveBackend>,
}

impl GamepadService {
    /// Create a new stopped service (call [`GamepadService::start`] to launch background threads).
    pub fn new(
        config: GamepadConfig,
        event_tx: Sender<GamepadEvent>,
        audio_tx: Option<Sender<Vec<i16>>>,
    ) -> Self {
        Self {
            config,
            event_tx,
            audio_tx,
            backend: None,
        }
    }

    pub fn config(&self) -> &GamepadConfig {
        &self.config
    }

    pub fn active_mode(&self) -> Option<GamepadMode> {
        match &self.backend {
            Some(ActiveBackend::ReadOnly(_)) => Some(GamepadMode::ReadOnlyHid),
            Some(ActiveBackend::BtBridge(_)) => Some(GamepadMode::BtMicBridge),
            None => None,
        }
    }

    pub fn is_running(&self) -> bool {
        match &self.backend {
            Some(ActiveBackend::ReadOnly(w)) => w.is_running(),
            Some(ActiveBackend::BtBridge(b)) => b.is_running(),
            None => false,
        }
    }

    /// Start the configured backend (no-op if `config.enabled` is `false` or already running).
    pub fn start(&mut self) -> Result<(), ProtocolError> {
        if !self.config.enabled || self.backend.is_some() {
            return Ok(());
        }
        if self.config.bt_mic_bridge {
            let bridge = DualSenseBtMicBridge::start_win32(
                &self.config,
                self.event_tx.clone(),
                self.audio_tx.clone(),
            )?;
            self.backend = Some(ActiveBackend::BtBridge(bridge));
        } else {
            let watcher = ReadOnlyHidWatcher::start_win32(&self.config, self.event_tx.clone())?;
            self.backend = Some(ActiveBackend::ReadOnly(watcher));
        }
        Ok(())
    }

    /// Stop whichever backend is active and join its threads cleanly.
    pub fn stop(&mut self) {
        if let Some(backend) = self.backend.take() {
            match backend {
                ActiveBackend::ReadOnly(mut w) => w.stop(),
                ActiveBackend::BtBridge(mut b) => b.stop(),
            }
        }
    }

    /// Apply a new [`GamepadConfig`], switching smoothly between disabled / Mode A / Mode B.
    pub fn reconfigure(&mut self, config: GamepadConfig) -> Result<(), ProtocolError> {
        // Validate the new binding before tearing down the active backend.
        let _ = parse_binding(Some(config.binding.as_str()))?;
        let was_running = self.backend.is_some();
        let mode_changed = self.config.bt_mic_bridge != config.bt_mic_bridge
            || self.config.mode != config.mode
            || (self.config.debounce_ms - config.debounce_ms).abs() > f64::EPSILON
            || (self.config.min_hold_ms - config.min_hold_ms).abs() > f64::EPSILON
            || (self.config.nav_cooldown_ms - config.nav_cooldown_ms).abs() > f64::EPSILON
            || (self.config.touchpad_tap_hold_ms - config.touchpad_tap_hold_ms).abs()
                > f64::EPSILON
            || self.config.mic_volume != config.mic_volume
            || self.config.untethered_fallback_binding != config.untethered_fallback_binding;

        if !config.enabled {
            self.stop();
            self.config = config;
            return Ok(());
        }

        if was_running && !mode_changed {
            if self.config.binding != config.binding {
                self.set_binding(&config.binding)?;
            }
            self.config = config;
            return Ok(());
        }

        self.stop();
        self.config = config;
        self.start()
    }

    /// Hot-swap the trigger binding on the active backend.
    pub fn set_binding(&mut self, spec: &str) -> Result<(), ProtocolError> {
        let canonical = canonical_binding_spec(Some(spec))?;
        match &self.backend {
            Some(ActiveBackend::ReadOnly(w)) => w.set_binding(&canonical)?,
            Some(ActiveBackend::BtBridge(b)) => b.set_binding(&canonical)?,
            None => {}
        }
        self.config.binding = canonical;
        Ok(())
    }

    /// Enable or disable Dynamic Island D-Pad/face-button navigation.
    pub fn set_nav_active(&self, active: bool) {
        match &self.backend {
            Some(ActiveBackend::ReadOnly(w)) => w.set_nav_active(active),
            Some(ActiveBackend::BtBridge(b)) => b.set_nav_active(active),
            None => {}
        }
    }

    /// Keep toggle/hold state consistent when recording stops externally.
    pub fn notify_recording_ended(&self) {
        match &self.backend {
            Some(ActiveBackend::ReadOnly(w)) => w.notify_recording_ended(),
            Some(ActiveBackend::BtBridge(b)) => b.notify_recording_ended(),
            None => {}
        }
    }

    /// Activate `0x36` (`0x7F`) Bluetooth mic streaming (returns `false` in Mode A or disconnected).
    pub fn start_bt_mic(&self) -> bool {
        match &self.backend {
            Some(ActiveBackend::BtBridge(b)) => b.start_mic(),
            _ => false,
        }
    }

    /// Stop `0x36` Bluetooth mic streaming (no-op in Mode A).
    pub fn stop_bt_mic(&self) {
        if let Some(ActiveBackend::BtBridge(b)) = &self.backend {
            b.stop_mic();
        }
    }
}

impl Drop for GamepadService {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_va_core() {
        assert_eq!(CRATE_NAME, "va-gamepad");
        assert_eq!(va_core::CRATE_NAME, "va-core");
    }
}
