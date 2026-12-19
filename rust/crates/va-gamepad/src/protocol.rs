//! DualSense / DualSense Edge HID report parser, binding resolver, and deterministic
//! PTT + Dynamic Island navigation state machines.
//!
//! 100% pure Rust (zero Win32 / hardware / network dependencies) and designed for
//! bit-exact parity with `core/gamepad_ptt.py` and `corpus/rust_parity/gamepad_frames.json`.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;

/// Sony Interactive Entertainment USB / Bluetooth Vendor ID.
pub const SONY_VID: u16 = 0x054C;
/// DualSense (CFI-ZCT1W) Product ID.
pub const DUALSENSE_PID: u16 = 0x0CE6;
/// DualSense Edge (CFI-ZCP1) Product ID.
pub const DUALSENSE_EDGE_PID: u16 = 0x0DF2;

/// Process executable names (lowercase) indicating DS5 Untethered / Kopru is active.
pub const UNTETHERED_PROCESS_NAMES: &[&str] = &[
    "kopru.app.exe",
    "ds5 untethered.exe",
    "ds5untethered.exe",
    "kopru.exe",
];

/// Conflict-free default fallback binding when DS5 Untethered owns the physical Mute button.
pub const UNTETHERED_SAFE_DEFAULT_BINDING: &str = "touchpad";

/// Default Mode B touchpad tap-hold split threshold (short tap passes to game, long press talks).
pub const TOUCHPAD_TAP_HOLD_MS_DEFAULT: f64 = 220.0;

/// Canonical binding presets for settings UIs.
pub const BINDING_PRESETS: &[(&str, &str)] = &[
    ("touchpad", "触控板（长按说话）"),
    ("two_finger_touch", "双指轻搭（电容触控，可选）"),
    ("mute", "Mute 静音键（Untethered 时自动切触控板）"),
    ("l1+touchpad", "L1 + 触控板"),
    ("l3+r3", "L3 + R3"),
    ("create+options", "Create + Options"),
    ("create", "Create"),
    ("l1+r1", "L1 + R1"),
    ("paddle_left", "左背键（Edge）"),
    ("paddle_right", "右背键（Edge）"),
    ("fn_left", "左 Fn（Edge）"),
    ("fn_right", "右 Fn（Edge）"),
];

/// All canonical DualSense button names in deterministic order.
pub const ALL_CANONICAL_BUTTONS: &[&str] = &[
    "mute",
    "touchpad",
    "two_finger_touch",
    "create",
    "options",
    "l1",
    "r1",
    "l2",
    "r2",
    "l3",
    "r3",
    "cross",
    "circle",
    "square",
    "triangle",
    "dpad_up",
    "dpad_down",
    "dpad_left",
    "dpad_right",
    "ps",
    "fn_left",
    "fn_right",
    "paddle_left",
    "paddle_right",
];

/// Map a DualSense Product ID to its human-readable product name.
pub const fn dualsense_product_name(pid: u16) -> Option<&'static str> {
    match pid {
        DUALSENSE_PID => Some("DualSense"),
        DUALSENSE_EDGE_PID => Some("DualSense Edge"),
        _ => None,
    }
}

/// Errors produced by DualSense protocol / binding parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProtocolError {
    UnsupportedButton(String),
    UnsupportedMode(String),
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedButton(name) => write!(f, "不支持的 DualSense 按键名：{name}"),
            Self::UnsupportedMode(mode) => write!(f, "不支持的手柄触发模式：{mode}"),
        }
    }
}

impl std::error::Error for ProtocolError {}

/// Transport framing detected when decoding a DualSense HID input report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DualSenseTransport {
    #[serde(rename = "bt_0x31")]
    Bt0x31,
    #[serde(rename = "bt_0x01")]
    Bt0x01,
    #[serde(rename = "usb_0x01")]
    Usb0x01,
}

impl DualSenseTransport {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bt0x31 => "bt_0x31",
            Self::Bt0x01 => "bt_0x01",
            Self::Usb0x01 => "usb_0x01",
        }
    }
}

impl fmt::Display for DualSenseTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Standard IEEE 802.3 CRC-32 with optional single-byte DualSense Bluetooth header seed
/// (`0xA1` for BT `0x31` input reports, `0xA2` for BT `0x36` output reports).
pub fn crc32_ieee(seed: Option<u8>, data: &[u8]) -> u32 {
    const fn make_table() -> [u32; 256] {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut j = 0;
            while j < 8 {
                if (c & 1) != 0 {
                    c = 0xEDB8_8320 ^ (c >> 1);
                } else {
                    c >>= 1;
                }
                j += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    }

    static CRC_TABLE: [u32; 256] = make_table();

    let mut crc: u32 = 0xFFFF_FFFF;
    if let Some(s) = seed {
        crc = CRC_TABLE[((crc ^ u32::from(s)) & 0xFF) as usize] ^ (crc >> 8);
    }
    for &b in data {
        crc = CRC_TABLE[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Verify Sony's trailing IEEE 802.3 CRC-32 (seed `0xA1`) on 78-byte Bluetooth `0x31` reports.
pub fn verify_bt_input_crc32(report: &[u8]) -> bool {
    if report.len() < 78 || report[0] != 0x31 {
        return false;
    }
    let expected = u32::from_le_bytes([report[74], report[75], report[76], report[77]]);
    let actual = crc32_ieee(Some(0xA1), &report[..74]);
    actual == expected
}

/// Normalize a DualSense button name or alias into its canonical key.
pub fn normalize_button_name(name: &str) -> Result<&'static str, ProtocolError> {
    let key = name.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    let canonical = match key.as_str() {
        "mute" | "mic" | "mic_mute" => "mute",
        "touchpad" | "pad" | "tp" => "touchpad",
        "two_finger_touch"
        | "two_finger"
        | "touch_two_finger"
        | "capacitive_two_finger"
        | "two_finger_tap"
        | "双指轻搭" => "two_finger_touch",
        "create" | "share" | "select" => "create",
        "options" | "start" => "options",
        "l1" | "lb" => "l1",
        "r1" | "rb" => "r1",
        "l2" | "lt" | "l2_btn" => "l2",
        "r2" | "rt" | "r2_btn" => "r2",
        "l3" | "ls" => "l3",
        "r3" | "rs" => "r3",
        "cross" => "cross",
        "circle" => "circle",
        "square" => "square",
        "triangle" => "triangle",
        "dpad_up" | "up" => "dpad_up",
        "dpad_down" | "down" => "dpad_down",
        "dpad_left" | "left" => "dpad_left",
        "dpad_right" | "right" => "dpad_right",
        "ps" => "ps",
        "fn_left" => "fn_left",
        "fn_right" => "fn_right",
        "paddle_left" => "paddle_left",
        "paddle_right" => "paddle_right",
        _ => return Err(ProtocolError::UnsupportedButton(name.to_string())),
    };
    Ok(canonical)
}

/// Human-readable label for a single canonical DualSense button name.
pub fn button_label(canonical: &str) -> Option<&'static str> {
    match canonical {
        "mute" => Some("Mute 静音键"),
        "touchpad" => Some("触控板"),
        "two_finger_touch" => Some("双指轻搭"),
        "create" => Some("Create"),
        "options" => Some("Options"),
        "l1" => Some("L1"),
        "r1" => Some("R1"),
        "l2" => Some("L2"),
        "r2" => Some("R2"),
        "l3" => Some("L3"),
        "r3" => Some("R3"),
        "cross" => Some("×"),
        "circle" => Some("○"),
        "square" => Some("□"),
        "triangle" => Some("△"),
        "dpad_up" => Some("方向上"),
        "dpad_down" => Some("方向下"),
        "dpad_left" => Some("方向左"),
        "dpad_right" => Some("方向右"),
        "ps" => Some("PS 键"),
        "fn_left" => Some("左 Fn"),
        "fn_right" => Some("右 Fn"),
        "paddle_left" => Some("左背键"),
        "paddle_right" => Some("右背键"),
        _ => None,
    }
}

/// Parse a binding spec like `"mute"`, `"LB + RB"`, or `None` into deduplicated canonical names.
pub fn parse_binding(spec: Option<&str>) -> Result<Vec<String>, ProtocolError> {
    let Some(raw) = spec else {
        return Ok(vec!["mute".to_string()]);
    };
    let parts: Vec<&str> = raw.split('+').filter(|p| !p.trim().is_empty()).collect();
    if parts.is_empty() {
        return Ok(vec!["mute".to_string()]);
    }
    let mut seen: Vec<String> = Vec::with_capacity(parts.len());
    for part in parts {
        let norm = normalize_button_name(part)?;
        if !seen.iter().any(|existing| existing == norm) {
            seen.push(norm.to_string());
        }
    }
    Ok(seen)
}

/// Normalize any valid binding spec into its canonical `'+'`-joined representation.
pub fn canonical_binding_spec(spec: Option<&str>) -> Result<String, ProtocolError> {
    Ok(parse_binding(spec)?.join("+"))
}

/// Human-readable label for a parsed binding (e.g. `"Mute 静音键"` or `"L1 + R1"`).
pub fn format_binding<S: AsRef<str>>(binding: &[S]) -> String {
    binding
        .iter()
        .map(|name| {
            let s = name.as_ref();
            button_label(s)
                .map(str::to_string)
                .unwrap_or_else(|| s.to_ascii_uppercase())
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Human-readable label directly from a binding spec string.
pub fn format_binding_spec(spec: Option<&str>) -> Result<String, ProtocolError> {
    let parsed = parse_binding(spec)?;
    Ok(format_binding(&parsed))
}

/// Avoid the DualSense Mute button while DS5 Untethered (Kopru) is running.
///
/// Returns `(effective_binding, avoided_mute)`.
pub fn resolve_effective_binding(
    binding: Option<&str>,
    untethered_running: bool,
    untethered_fallback: Option<&str>,
) -> Result<(Vec<String>, bool), ProtocolError> {
    let parsed = parse_binding(binding)?;
    if untethered_running && parsed.iter().any(|b| b == "mute") {
        let fallback_spec = untethered_fallback.unwrap_or(UNTETHERED_SAFE_DEFAULT_BINDING);
        let mut fallback = parse_binding(Some(fallback_spec))
            .unwrap_or_else(|_| vec![UNTETHERED_SAFE_DEFAULT_BINDING.to_string()]);
        if fallback.iter().any(|b| b == "mute") {
            fallback = vec![UNTETHERED_SAFE_DEFAULT_BINDING.to_string()];
        }
        return Ok((fallback, true));
    }
    Ok((parsed, false))
}

/// One decoded capacitive touchpad contact point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TouchPoint {
    pub active: bool,
    pub tracking_id: u8,
    pub x: u16,
    pub y: u16,
}

impl TouchPoint {
    pub const fn inactive() -> Self {
        Self {
            active: false,
            tracking_id: 0,
            x: 0,
            y: 0,
        }
    }
}

/// Parse the two touchpad contact records from a DualSense input report.
///
/// USB `0x01` reports store touch data at offset 33; Bluetooth `0x31` reports shift it by
/// one byte to offset 34. Basic Bluetooth `0x01` reports carry no touch payload.
pub fn parse_touch_points(report: &[u8], is_bluetooth: Option<bool>) -> [TouchPoint; 2] {
    let mut points = [TouchPoint::inactive(), TouchPoint::inactive()];
    let Some(&rid) = report.first() else {
        return points;
    };
    let offset = match rid {
        0x01 => {
            let bt_mode = is_bluetooth.unwrap_or(report.len() != 64);
            if bt_mode || report.len() < 64 {
                return points;
            }
            33usize
        }
        0x31 => {
            if report.len() < 78 {
                return points;
            }
            34usize
        }
        _ => return points,
    };
    if report.len() < offset + 8 {
        return points;
    }
    for (idx, slot) in points.iter_mut().enumerate() {
        let base = offset + idx * 4;
        let d0 = report[base];
        let active = (d0 & 0x80) != 0;
        let tracking_id = d0 & 0x7F;
        let x = (u16::from(report[base + 2] & 0x0F) << 8) | u16::from(report[base + 1]);
        let y = (u16::from(report[base + 3]) << 4) | u16::from(report[base + 2] >> 4);
        *slot = TouchPoint {
            active,
            tracking_id,
            x,
            y,
        };
    }
    points
}

/// Decoded DualSense USB (`0x01`) or Bluetooth (`0x31` / basic `0x01`) input snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DualSenseButtons {
    pub buttons0: u8,
    pub buttons1: u8,
    pub buttons2: u8,
    pub report_id: u8,
    pub transport: DualSenseTransport,
    pub lx: u8,
    pub ly: u8,
    pub rx: u8,
    pub ry: u8,
    pub l2: u8,
    pub r2: u8,
    pub touch_points: [TouchPoint; 2],
}

impl DualSenseButtons {
    /// Construct from button bitfields with centered neutral sticks and released triggers.
    pub const fn from_buttons(
        buttons0: u8,
        buttons1: u8,
        buttons2: u8,
        report_id: u8,
        transport: DualSenseTransport,
    ) -> Self {
        Self {
            buttons0,
            buttons1,
            buttons2,
            report_id,
            transport,
            lx: 0x80,
            ly: 0x80,
            rx: 0x80,
            ry: 0x80,
            l2: 0x00,
            r2: 0x00,
            touch_points: [TouchPoint::inactive(), TouchPoint::inactive()],
        }
    }

    /// Number of active capacitive touchpad contacts (0, 1, or 2).
    pub const fn touch_contact_count(&self) -> u8 {
        (self.touch_points[0].active as u8) + (self.touch_points[1].active as u8)
    }

    /// True when both touchpad capacitive contacts are active (no physical click needed).
    pub const fn two_finger_touch(&self) -> bool {
        self.touch_points[0].active && self.touch_points[1].active
    }

    /// Check whether a canonical button name (without alias normalization) is pressed.
    pub fn is_pressed_canonical(&self, canonical: &str) -> bool {
        let dpad = self.buttons0 & 0x0F;
        match canonical {
            "dpad_up" => matches!(dpad, 0 | 1 | 7),
            "dpad_right" => matches!(dpad, 1..=3),
            "dpad_down" => matches!(dpad, 3..=5),
            "dpad_left" => matches!(dpad, 5..=7),
            "square" => (self.buttons0 & 0x10) != 0,
            "cross" => (self.buttons0 & 0x20) != 0,
            "circle" => (self.buttons0 & 0x40) != 0,
            "triangle" => (self.buttons0 & 0x80) != 0,
            "l1" => (self.buttons1 & 0x01) != 0,
            "r1" => (self.buttons1 & 0x02) != 0,
            "l2" => (self.buttons1 & 0x04) != 0,
            "r2" => (self.buttons1 & 0x08) != 0,
            "create" => (self.buttons1 & 0x10) != 0,
            "options" => (self.buttons1 & 0x20) != 0,
            "l3" => (self.buttons1 & 0x40) != 0,
            "r3" => (self.buttons1 & 0x80) != 0,
            "ps" => (self.buttons2 & 0x01) != 0,
            "touchpad" => (self.buttons2 & 0x02) != 0,
            "mute" => (self.buttons2 & 0x04) != 0,
            "fn_left" => (self.buttons2 & 0x10) != 0,
            "fn_right" => (self.buttons2 & 0x20) != 0,
            "paddle_left" => (self.buttons2 & 0x40) != 0,
            "paddle_right" => (self.buttons2 & 0x80) != 0,
            "two_finger_touch" => self.two_finger_touch(),
            _ => false,
        }
    }

    /// Check whether a button name or alias is pressed.
    pub fn is_pressed(&self, name: &str) -> Result<bool, ProtocolError> {
        let canonical = normalize_button_name(name)?;
        Ok(self.is_pressed_canonical(canonical))
    }

    /// Return true iff `binding` is non-empty and every button in `binding` is currently pressed.
    pub fn combo_pressed<S: AsRef<str>>(&self, binding: &[S]) -> bool {
        !binding.is_empty()
            && binding
                .iter()
                .all(|b| self.is_pressed(b.as_ref()).unwrap_or(false))
    }

    /// Return all canonical button names currently pressed in `ALL_CANONICAL_BUTTONS` order.
    pub fn pressed_buttons(&self) -> Vec<&'static str> {
        ALL_CANONICAL_BUTTONS
            .iter()
            .copied()
            .filter(|&name| self.is_pressed_canonical(name))
            .collect()
    }

    pub const fn cross(&self) -> bool {
        (self.buttons0 & 0x20) != 0
    }
    pub const fn circle(&self) -> bool {
        (self.buttons0 & 0x40) != 0
    }
    pub const fn square(&self) -> bool {
        (self.buttons0 & 0x10) != 0
    }
    pub const fn triangle(&self) -> bool {
        (self.buttons0 & 0x80) != 0
    }
    pub const fn l1(&self) -> bool {
        (self.buttons1 & 0x01) != 0
    }
    pub const fn r1(&self) -> bool {
        (self.buttons1 & 0x02) != 0
    }
    pub const fn l2_btn(&self) -> bool {
        (self.buttons1 & 0x04) != 0
    }
    pub const fn r2_btn(&self) -> bool {
        (self.buttons1 & 0x08) != 0
    }
    pub const fn create(&self) -> bool {
        (self.buttons1 & 0x10) != 0
    }
    pub const fn options(&self) -> bool {
        (self.buttons1 & 0x20) != 0
    }
    pub const fn l3(&self) -> bool {
        (self.buttons1 & 0x40) != 0
    }
    pub const fn r3(&self) -> bool {
        (self.buttons1 & 0x80) != 0
    }
    pub const fn ps(&self) -> bool {
        (self.buttons2 & 0x01) != 0
    }
    pub const fn touchpad(&self) -> bool {
        (self.buttons2 & 0x02) != 0
    }
    pub const fn mute(&self) -> bool {
        (self.buttons2 & 0x04) != 0
    }
    pub const fn fn_left(&self) -> bool {
        (self.buttons2 & 0x10) != 0
    }
    pub const fn fn_right(&self) -> bool {
        (self.buttons2 & 0x20) != 0
    }
    pub const fn paddle_left(&self) -> bool {
        (self.buttons2 & 0x40) != 0
    }
    pub const fn paddle_right(&self) -> bool {
        (self.buttons2 & 0x80) != 0
    }
    pub const fn dpad_up(&self) -> bool {
        matches!(self.buttons0 & 0x0F, 0 | 1 | 7)
    }
    pub const fn dpad_right(&self) -> bool {
        matches!(self.buttons0 & 0x0F, 1..=3)
    }
    pub const fn dpad_down(&self) -> bool {
        matches!(self.buttons0 & 0x0F, 3..=5)
    }
    pub const fn dpad_left(&self) -> bool {
        matches!(self.buttons0 & 0x0F, 5..=7)
    }
}

/// Decode DualSense input state from BT `0x31`, USB `0x01`, or BT basic `0x01` reports.
///
/// Rejects audio/mic-multiplexed `0x31` frames (`(report[1] & 0x02) != 0`), truncated packets,
/// unknown report IDs, and `0x31` frames failing IEEE CRC-32 when `verify_crc` is true.
pub fn parse_dualsense_report(
    report: &[u8],
    verify_crc: bool,
    is_bluetooth: Option<bool>,
) -> Option<DualSenseButtons> {
    let n = report.len();
    if n < 10 {
        return None;
    }
    let rid = report[0];
    match rid {
        0x31 => {
            if n < 12 {
                return None;
            }
            // Skip Bluetooth microphone/audio multiplexed reports (bit 1 of byte[1] set).
            if (report[1] & 0x02) != 0 {
                return None;
            }
            if verify_crc && n >= 78 && !verify_bt_input_crc32(&report[..78]) {
                return None;
            }
            Some(DualSenseButtons {
                buttons0: report[9],
                buttons1: report[10],
                buttons2: report[11],
                report_id: rid,
                transport: DualSenseTransport::Bt0x31,
                lx: report[2],
                ly: report[3],
                rx: report[4],
                ry: report[5],
                l2: report[6],
                r2: report[7],
                touch_points: parse_touch_points(report, Some(true)),
            })
        }
        0x01 => {
            let bt_mode = is_bluetooth.unwrap_or(n != 64);
            if !bt_mode && n >= 64 {
                // USB full input report (64 bytes): buttons at offsets 8, 9, 10.
                Some(DualSenseButtons {
                    buttons0: report[8],
                    buttons1: report[9],
                    buttons2: report[10],
                    report_id: rid,
                    transport: DualSenseTransport::Usb0x01,
                    lx: report[1],
                    ly: report[2],
                    rx: report[3],
                    ry: report[4],
                    l2: report[5],
                    r2: report[6],
                    touch_points: parse_touch_points(report, Some(false)),
                })
            } else {
                // Bluetooth basic compatibility report (10B logical, often padded to 78B on hidbth).
                Some(DualSenseButtons {
                    buttons0: report[5],
                    buttons1: report[6],
                    buttons2: report[7] & 0x03,
                    report_id: rid,
                    transport: DualSenseTransport::Bt0x01,
                    lx: report[1],
                    ly: report[2],
                    rx: report[3],
                    ry: report[4],
                    l2: report[8],
                    r2: report[9],
                    touch_points: [TouchPoint::inactive(), TouchPoint::inactive()],
                })
            }
        }
        _ => None,
    }
}

/// Push-to-talk trigger mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PttMode {
    #[default]
    Hold,
    Toggle,
}

impl PttMode {
    pub fn parse(mode: &str) -> Result<Self, ProtocolError> {
        match mode.trim().to_ascii_lowercase().as_str() {
            "" | "hold" => Ok(Self::Hold),
            "toggle" => Ok(Self::Toggle),
            other => Err(ProtocolError::UnsupportedMode(other.to_string())),
        }
    }
}

/// Configuration for the DualSense gamepad subsystem (Mode A read-only or Mode B BT bridge).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GamepadConfig {
    pub enabled: bool,
    pub binding: String,
    pub untethered_fallback_binding: String,
    pub mode: PttMode,
    pub min_hold_ms: f64,
    pub debounce_ms: f64,
    pub nav_cooldown_ms: f64,
    pub bt_mic_bridge: bool,
    pub mic_volume: u8,
    pub touchpad_tap_hold_ms: f64,
}

impl Default for GamepadConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            binding: "touchpad".to_string(),
            untethered_fallback_binding: UNTETHERED_SAFE_DEFAULT_BINDING.to_string(),
            mode: PttMode::Hold,
            min_hold_ms: 180.0,
            debounce_ms: 25.0,
            nav_cooldown_ms: 160.0,
            bt_mic_bridge: false,
            mic_volume: 0x30,
            touchpad_tap_hold_ms: TOUCHPAD_TAP_HOLD_MS_DEFAULT,
        }
    }
}

/// High-level events emitted by both Mode A (`hid_readonly`) and Mode B (`bt_bridge`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GamepadEvent {
    PttStart,
    PttCommit,
    PttCancel,
    PttToggle,
    NavUp,
    NavDown,
    NavLeft,
    NavRight,
    NavConfirm,
    NavRemember,
    NavCancel,
    Connected {
        product_name: String,
        transport: String,
        active_binding: String,
        untethered_detected: bool,
    },
    Disconnected,
    BindingChanged {
        active_binding: String,
        untethered_detected: bool,
    },
    BridgeError(String),
}

/// Low-level PTT transition matching `core/gamepad_ptt.py` strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PttAction {
    Start,
    Submit,
    Cancel,
}

impl PttAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "ptt_start",
            Self::Submit => "ptt_submit",
            Self::Cancel => "ptt_cancel",
        }
    }

    pub const fn to_event(self) -> GamepadEvent {
        match self {
            Self::Start => GamepadEvent::PttStart,
            Self::Submit => GamepadEvent::PttCommit,
            Self::Cancel => GamepadEvent::PttCancel,
        }
    }
}

/// Pure, deterministic PTT state machine (debouncing, `min_hold_ms`, Hold vs Toggle).
#[derive(Debug, Clone)]
pub struct GamepadPttStateMachine {
    pub binding: Vec<String>,
    pub mode: PttMode,
    debounce_ms: f64,
    min_hold_ms: f64,
    raw_pressed: bool,
    raw_since_ms: f64,
    stable_pressed: bool,
    active: bool,
    active_since_ms: f64,
}

impl GamepadPttStateMachine {
    pub fn new(
        binding: Option<&str>,
        mode: PttMode,
        debounce_ms: f64,
        min_hold_ms: f64,
    ) -> Result<Self, ProtocolError> {
        Ok(Self {
            binding: parse_binding(binding)?,
            mode,
            debounce_ms: debounce_ms.max(0.0),
            min_hold_ms: min_hold_ms.max(0.0),
            raw_pressed: false,
            raw_since_ms: 0.0,
            stable_pressed: false,
            active: false,
            active_since_ms: 0.0,
        })
    }

    pub fn from_parsed(
        binding: Vec<String>,
        mode: PttMode,
        debounce_ms: f64,
        min_hold_ms: f64,
    ) -> Self {
        Self {
            binding,
            mode,
            debounce_ms: debounce_ms.max(0.0),
            min_hold_ms: min_hold_ms.max(0.0),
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

    /// Reset on disconnect or binding switch; emits `PttAction::Cancel` if currently active.
    pub fn reset(&mut self) -> Vec<PttAction> {
        let was_active = self.active;
        self.raw_pressed = false;
        self.raw_since_ms = 0.0;
        self.stable_pressed = false;
        self.active = false;
        self.active_since_ms = 0.0;
        if was_active {
            vec![PttAction::Cancel]
        } else {
            Vec::new()
        }
    }

    /// Inform the state machine that recording stopped externally (GUI click / timeout).
    pub fn sync_external_inactive(&mut self) {
        self.active = false;
    }

    /// Advance with timestamp in milliseconds (`now_ms`).
    pub fn update_ms(&mut self, pressed: bool, now_ms: f64) -> Vec<PttAction> {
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
        match self.mode {
            PttMode::Hold => {
                if pressed {
                    self.active = true;
                    self.active_since_ms = now_ms;
                    vec![PttAction::Start]
                } else if self.active {
                    let held_ms = now_ms - self.active_since_ms;
                    self.active = false;
                    if held_ms < self.min_hold_ms {
                        vec![PttAction::Cancel]
                    } else {
                        vec![PttAction::Submit]
                    }
                } else {
                    Vec::new()
                }
            }
            PttMode::Toggle => {
                if pressed {
                    if !self.active {
                        self.active = true;
                        self.active_since_ms = now_ms;
                        vec![PttAction::Start]
                    } else {
                        self.active = false;
                        vec![PttAction::Submit]
                    }
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// Convenience wrapper accepting timestamps in seconds (matching Python `time.monotonic()`).
    pub fn update_secs(&mut self, pressed: bool, now_s: f64) -> Vec<PttAction> {
        self.update_ms(pressed, now_s * 1000.0)
    }
}

/// Low-level navigation action matching `NAV_BUTTON_ACTIONS` in `core/gamepad_ptt.py`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavAction {
    Up,
    Down,
    Left,
    Right,
    Confirm,
    Remember,
    Cancel,
}

impl NavAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Down => "down",
            Self::Left => "left",
            Self::Right => "right",
            Self::Confirm => "confirm",
            Self::Remember => "remember",
            Self::Cancel => "cancel",
        }
    }

    pub const fn to_event(self) -> GamepadEvent {
        match self {
            Self::Up => GamepadEvent::NavUp,
            Self::Down => GamepadEvent::NavDown,
            Self::Left => GamepadEvent::NavLeft,
            Self::Right => GamepadEvent::NavRight,
            Self::Confirm => GamepadEvent::NavConfirm,
            Self::Remember => GamepadEvent::NavRemember,
            Self::Cancel => GamepadEvent::NavCancel,
        }
    }
}

/// Canonical navigation button mapping matching `core/gamepad_ptt.py`:
/// D-Pad directions, Cross -> Confirm, Square -> Remember, Circle -> Cancel.
pub const NAV_BUTTON_ACTIONS: &[(&str, NavAction)] = &[
    ("dpad_up", NavAction::Up),
    ("dpad_down", NavAction::Down),
    ("dpad_left", NavAction::Left),
    ("dpad_right", NavAction::Right),
    ("cross", NavAction::Confirm),
    ("square", NavAction::Remember),
    ("circle", NavAction::Cancel),
];

/// Edge-triggered D-Pad / face-button detector active only while an overlay menu is open.
#[derive(Debug, Clone)]
pub struct GamepadNavDetector {
    cooldown_ms: f64,
    active: bool,
    await_baseline: bool,
    prev: HashMap<&'static str, bool>,
    last_fired_ms: HashMap<&'static str, f64>,
}

impl GamepadNavDetector {
    pub fn new(cooldown_ms: f64) -> Self {
        Self {
            cooldown_ms: cooldown_ms.max(0.0),
            active: false,
            await_baseline: true,
            prev: HashMap::with_capacity(NAV_BUTTON_ACTIONS.len()),
            last_fired_ms: HashMap::with_capacity(NAV_BUTTON_ACTIONS.len()),
        }
    }

    pub const fn active(&self) -> bool {
        self.active
    }

    pub fn set_active(&mut self, active: bool) {
        if active == self.active {
            return;
        }
        self.active = active;
        self.prev.clear();
        self.await_baseline = true;
    }

    pub fn reset(&mut self) {
        self.prev.clear();
        self.last_fired_ms.clear();
        self.await_baseline = true;
    }

    /// Advance navigation edge detection with timestamp in milliseconds (`now_ms`).
    pub fn update_ms<S: AsRef<str>>(
        &mut self,
        buttons: &DualSenseButtons,
        now_ms: f64,
        excluded: &[S],
        suppressed: bool,
    ) -> Vec<NavAction> {
        if !self.active {
            return Vec::new();
        }
        let mut current: [(&'static str, bool); 7] = [("", false); 7];
        for (slot, &(btn, _)) in current.iter_mut().zip(NAV_BUTTON_ACTIONS.iter()) {
            let is_excluded = excluded.iter().any(|e| e.as_ref() == btn);
            *slot = (btn, !is_excluded && buttons.is_pressed_canonical(btn));
        }
        if self.await_baseline {
            self.prev.clear();
            for &(btn, state) in &current {
                self.prev.insert(btn, state);
            }
            self.await_baseline = false;
            return Vec::new();
        }
        let mut emitted = Vec::new();
        if !suppressed {
            for (&(btn, action), &(_, is_now)) in NAV_BUTTON_ACTIONS.iter().zip(current.iter()) {
                let was = self.prev.get(btn).copied().unwrap_or(false);
                if is_now && !was {
                    let last = self.last_fired_ms.get(btn).copied().unwrap_or(-1.0e12);
                    if (now_ms - last) >= self.cooldown_ms {
                        self.last_fired_ms.insert(btn, now_ms);
                        emitted.push(action);
                    }
                }
            }
        }
        for &(btn, state) in &current {
            self.prev.insert(btn, state);
        }
        emitted
    }

    /// Convenience wrapper accepting timestamps in seconds.
    pub fn update_secs<S: AsRef<str>>(
        &mut self,
        buttons: &DualSenseButtons,
        now_s: f64,
        excluded: &[S],
        suppressed: bool,
    ) -> Vec<NavAction> {
        self.update_ms(buttons, now_s * 1000.0, excluded, suppressed)
    }
}

/// Result of advancing [`TouchpadTapHoldRouter`] with one input frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TapHoldUpdate {
    /// Whether the touchpad press should be presented to the PTT state machine / voice trigger.
    pub feed_touchpad_pressed: bool,
    /// Whether the physical touchpad click should be forwarded to the virtual DS4 right now.
    pub forward_touchpad_pressed: bool,
    /// True for one frame when a short tap is released (caller forwards a synthetic click).
    pub short_tap_completed: bool,
    /// True for one frame when the hold threshold was reached and voice interception began.
    pub long_press_started: bool,
    /// True for one frame when an intercepted long press is released.
    pub long_press_ended: bool,
}

/// Mode B touchpad Tap-Hold splitter (~220 ms default).
///
/// - Press held shorter than `threshold_ms` is a game click: it is withheld from the virtual
///   DS4 while held and replayed as a short tap on release (`short_tap_completed`).
/// - Press held at least `threshold_ms` is intercepted as push-to-talk: it drives the voice
///   state machine (`feed_touchpad_pressed = true`) and is NEVER forwarded to the game.
#[derive(Debug, Clone)]
pub struct TouchpadTapHoldRouter {
    threshold_ms: f64,
    raw_pressed: bool,
    raw_since_ms: f64,
    long_active: bool,
}

impl TouchpadTapHoldRouter {
    pub fn new(threshold_ms: f64) -> Self {
        Self {
            threshold_ms: if threshold_ms.is_finite() {
                threshold_ms.max(0.0)
            } else {
                TOUCHPAD_TAP_HOLD_MS_DEFAULT
            },
            raw_pressed: false,
            raw_since_ms: 0.0,
            long_active: false,
        }
    }

    pub const fn threshold_ms(&self) -> f64 {
        self.threshold_ms
    }

    pub const fn long_active(&self) -> bool {
        self.long_active
    }

    pub fn reset(&mut self) {
        self.raw_pressed = false;
        self.raw_since_ms = 0.0;
        self.long_active = false;
    }

    pub fn update(&mut self, physical_pressed: bool, now_ms: f64) -> TapHoldUpdate {
        let mut out = TapHoldUpdate::default();

        if physical_pressed && !self.raw_pressed {
            self.raw_pressed = true;
            self.raw_since_ms = now_ms;
            self.long_active = false;
        }

        if physical_pressed && self.raw_pressed {
            if !self.long_active && (now_ms - self.raw_since_ms) >= self.threshold_ms {
                self.long_active = true;
                out.long_press_started = true;
            }
            out.feed_touchpad_pressed = self.long_active;
            // Never forward a held touchpad press: either still undecided or intercepted.
            out.forward_touchpad_pressed = false;
            return out;
        }

        if !physical_pressed && self.raw_pressed {
            self.raw_pressed = false;
            if self.long_active {
                self.long_active = false;
                out.long_press_ended = true;
            } else if (now_ms - self.raw_since_ms) >= self.threshold_ms {
                // Released after the hold threshold between two sparse frames: synthesize
                // the full long-press lifecycle so hold-to-talk still starts then commits.
                self.long_active = false;
                out.long_press_started = true;
                out.long_press_ended = true;
            } else {
                out.short_tap_completed = true;
            }
            self.raw_since_ms = 0.0;
        }
        out.feed_touchpad_pressed = false;
        out.forward_touchpad_pressed = false;
        out
    }
}

/// Unified clock-injectable state machine driving both PTT and Dynamic Island navigation.
///
/// Shared identically by Mode A (`hid_readonly`) and Mode B (`bt_bridge`).
#[derive(Debug, Clone)]
pub struct GamepadStateMachine {
    ptt: GamepadPttStateMachine,
    nav: GamepadNavDetector,
    configured_binding: Vec<String>,
    untethered_fallback: Vec<String>,
    untethered_detected: bool,
}

impl GamepadStateMachine {
    pub fn new(config: &GamepadConfig) -> Result<Self, ProtocolError> {
        let configured_binding = parse_binding(Some(config.binding.as_str()))?;
        let untethered_fallback = parse_binding(Some(config.untethered_fallback_binding.as_str()))
            .unwrap_or_else(|_| vec![UNTETHERED_SAFE_DEFAULT_BINDING.to_string()]);
        let ptt = GamepadPttStateMachine::from_parsed(
            configured_binding.clone(),
            config.mode,
            config.debounce_ms,
            config.min_hold_ms,
        );
        let nav = GamepadNavDetector::new(config.nav_cooldown_ms);
        Ok(Self {
            ptt,
            nav,
            configured_binding,
            untethered_fallback,
            untethered_detected: false,
        })
    }

    pub fn configured_binding(&self) -> &[String] {
        &self.configured_binding
    }

    pub fn active_binding(&self) -> &[String] {
        &self.ptt.binding
    }

    pub fn active_binding_label(&self) -> String {
        format_binding(&self.ptt.binding)
    }

    pub fn active_binding_canonical(&self) -> String {
        self.ptt.binding.join("+")
    }

    pub const fn untethered_detected(&self) -> bool {
        self.untethered_detected
    }

    pub const fn ptt_active(&self) -> bool {
        self.ptt.active()
    }

    pub const fn nav_active(&self) -> bool {
        self.nav.active()
    }

    pub fn set_nav_active(&mut self, active: bool) {
        self.nav.set_active(active);
    }

    pub fn sync_external_inactive(&mut self) {
        self.ptt.sync_external_inactive();
    }

    /// Hot-swap the configured binding (re-applying Untethered avoidance if active).
    pub fn set_configured_binding(
        &mut self,
        spec: &str,
        untethered_running: bool,
    ) -> Result<Vec<GamepadEvent>, ProtocolError> {
        let configured = parse_binding(Some(spec))?;
        self.configured_binding = configured;
        Ok(self.apply_untethered_status(untethered_running))
    }

    /// Recompute effective binding based on whether DS5 Untethered is running.
    ///
    /// Emits `PttCancel` (if active) followed by `BindingChanged` when effective state changes.
    pub fn apply_untethered_status(&mut self, untethered_running: bool) -> Vec<GamepadEvent> {
        let configured_spec = self.configured_binding.join("+");
        let fallback_spec = self.untethered_fallback.join("+");
        let (effective, avoiding) = resolve_effective_binding(
            Some(configured_spec.as_str()),
            untethered_running,
            Some(fallback_spec.as_str()),
        )
        .unwrap_or_else(|_| (self.configured_binding.clone(), false));

        if effective == self.ptt.binding && avoiding == self.untethered_detected {
            return Vec::new();
        }
        let mut events: Vec<GamepadEvent> = self
            .ptt
            .reset()
            .into_iter()
            .map(PttAction::to_event)
            .collect();
        self.ptt.binding = effective;
        self.untethered_detected = avoiding;
        events.push(GamepadEvent::BindingChanged {
            active_binding: self.active_binding_label(),
            untethered_detected: avoiding,
        });
        events
    }

    /// Advance PTT and navigation state machines using decoded buttons at `now_ms`.
    pub fn update_buttons(&mut self, buttons: &DualSenseButtons, now_ms: f64) -> Vec<GamepadEvent> {
        let pressed = buttons.combo_pressed(&self.ptt.binding);
        let ptt_actions = self.ptt.update_ms(pressed, now_ms);
        let suppressed = pressed || self.ptt.active();
        let nav_actions = self
            .nav
            .update_ms(buttons, now_ms, &self.ptt.binding, suppressed);

        let mut events = Vec::with_capacity(ptt_actions.len() + nav_actions.len());
        for action in ptt_actions {
            events.push(action.to_event());
        }
        for action in nav_actions {
            events.push(action.to_event());
        }
        events
    }

    /// Parse a raw DualSense HID report and feed it into the state machine at `now_ms`.
    pub fn update_report(
        &mut self,
        report: &[u8],
        verify_crc: bool,
        is_bluetooth: Option<bool>,
        now_ms: f64,
    ) -> Option<(DualSenseButtons, Vec<GamepadEvent>)> {
        let parsed = parse_dualsense_report(report, verify_crc, is_bluetooth)?;
        let events = self.update_buttons(&parsed, now_ms);
        Some((parsed, events))
    }

    /// Reset on disconnect; emits `GamepadEvent::PttCancel` if a PTT session was active.
    pub fn reset(&mut self) -> Vec<GamepadEvent> {
        self.nav.reset();
        self.ptt
            .reset()
            .into_iter()
            .map(PttAction::to_event)
            .collect()
    }
}
