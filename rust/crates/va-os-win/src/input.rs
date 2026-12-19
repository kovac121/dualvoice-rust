//! Hardware scancode keyboard, volume, and media key injection via Win32 `SendInput`.
//!
//! Pure input-construction helpers (`parse_key`, `build_chord_inputs`, `build_key_sequence_inputs`,
//! `build_vk_tap_inputs`) allow thorough unit testing without injecting events into the desktop.

use std::mem::size_of;
use std::thread;
use std::time::Duration;

use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
    VK_BACK, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1, VK_F2, VK_F3, VK_F4, VK_F5, VK_F6,
    VK_F7, VK_F8, VK_F9, VK_F10, VK_F11, VK_F12, VK_HOME, VK_INSERT, VK_LCONTROL, VK_LEFT,
    VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MEDIA_NEXT_TRACK, VK_MEDIA_PLAY_PAUSE, VK_MEDIA_PREV_TRACK,
    VK_NEXT, VK_PRIOR, VK_RCONTROL, VK_RETURN, VK_RIGHT, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SNAPSHOT,
    VK_SPACE, VK_TAB, VK_UP, VK_VOLUME_DOWN, VK_VOLUME_UP,
};

/// Normalized specification for a supported key name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeySpec {
    pub canonical: &'static str,
    pub vk: u16,
    pub extended: bool,
    pub is_modifier: bool,
}

/// Normalize a key name into its canonical form (parity with `core/windows.py::normalize_key`).
pub fn normalize_key(name: &str) -> Option<&'static str> {
    parse_key(name).map(|spec| spec.canonical)
}

/// Parse a plugin or user key name into a `KeySpec` (virtual key + extended flag).
pub fn parse_key(name: &str) -> Option<KeySpec> {
    let key = name.trim().to_ascii_lowercase();
    if key.is_empty() {
        return None;
    }

    // Single ASCII letter or digit.
    if key.len() == 1 {
        let b = key.as_bytes()[0];
        if b.is_ascii_lowercase() {
            const LETTERS: [&str; 26] = [
                "a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l", "m", "n", "o", "p",
                "q", "r", "s", "t", "u", "v", "w", "x", "y", "z",
            ];
            let idx = (b - b'a') as usize;
            return Some(KeySpec {
                canonical: LETTERS[idx],
                vk: u16::from(b'A') + idx as u16,
                extended: false,
                is_modifier: false,
            });
        }
        if b.is_ascii_digit() {
            const DIGITS: [&str; 10] = ["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"];
            let idx = (b - b'0') as usize;
            return Some(KeySpec {
                canonical: DIGITS[idx],
                vk: u16::from(b'0') + idx as u16,
                extended: false,
                is_modifier: false,
            });
        }
    }

    let spec = match key.as_str() {
        "f1" => KeySpec {
            canonical: "f1",
            vk: VK_F1.0,
            extended: false,
            is_modifier: false,
        },
        "f2" => KeySpec {
            canonical: "f2",
            vk: VK_F2.0,
            extended: false,
            is_modifier: false,
        },
        "f3" => KeySpec {
            canonical: "f3",
            vk: VK_F3.0,
            extended: false,
            is_modifier: false,
        },
        "f4" => KeySpec {
            canonical: "f4",
            vk: VK_F4.0,
            extended: false,
            is_modifier: false,
        },
        "f5" => KeySpec {
            canonical: "f5",
            vk: VK_F5.0,
            extended: false,
            is_modifier: false,
        },
        "f6" => KeySpec {
            canonical: "f6",
            vk: VK_F6.0,
            extended: false,
            is_modifier: false,
        },
        "f7" => KeySpec {
            canonical: "f7",
            vk: VK_F7.0,
            extended: false,
            is_modifier: false,
        },
        "f8" => KeySpec {
            canonical: "f8",
            vk: VK_F8.0,
            extended: false,
            is_modifier: false,
        },
        "f9" => KeySpec {
            canonical: "f9",
            vk: VK_F9.0,
            extended: false,
            is_modifier: false,
        },
        "f10" => KeySpec {
            canonical: "f10",
            vk: VK_F10.0,
            extended: false,
            is_modifier: false,
        },
        "f11" => KeySpec {
            canonical: "f11",
            vk: VK_F11.0,
            extended: false,
            is_modifier: false,
        },
        "f12" => KeySpec {
            canonical: "f12",
            vk: VK_F12.0,
            extended: false,
            is_modifier: false,
        },
        "f13" => KeySpec {
            canonical: "f13",
            vk: 0x7C,
            extended: false,
            is_modifier: false,
        },
        "f14" => KeySpec {
            canonical: "f14",
            vk: 0x7D,
            extended: false,
            is_modifier: false,
        },
        "f15" => KeySpec {
            canonical: "f15",
            vk: 0x7E,
            extended: false,
            is_modifier: false,
        },
        "f16" => KeySpec {
            canonical: "f16",
            vk: 0x7F,
            extended: false,
            is_modifier: false,
        },
        "f17" => KeySpec {
            canonical: "f17",
            vk: 0x80,
            extended: false,
            is_modifier: false,
        },
        "f18" => KeySpec {
            canonical: "f18",
            vk: 0x81,
            extended: false,
            is_modifier: false,
        },
        "f19" => KeySpec {
            canonical: "f19",
            vk: 0x82,
            extended: false,
            is_modifier: false,
        },
        "f20" => KeySpec {
            canonical: "f20",
            vk: 0x83,
            extended: false,
            is_modifier: false,
        },
        "f21" => KeySpec {
            canonical: "f21",
            vk: 0x84,
            extended: false,
            is_modifier: false,
        },
        "f22" => KeySpec {
            canonical: "f22",
            vk: 0x85,
            extended: false,
            is_modifier: false,
        },
        "f23" => KeySpec {
            canonical: "f23",
            vk: 0x86,
            extended: false,
            is_modifier: false,
        },
        "f24" => KeySpec {
            canonical: "f24",
            vk: 0x87,
            extended: false,
            is_modifier: false,
        },

        "ctrl" | "control" | "lctrl" => KeySpec {
            canonical: "ctrl",
            vk: VK_LCONTROL.0,
            extended: false,
            is_modifier: true,
        },
        "rctrl" => KeySpec {
            canonical: "rctrl",
            vk: VK_RCONTROL.0,
            extended: true,
            is_modifier: true,
        },
        "alt" | "menu" | "lalt" => KeySpec {
            canonical: "alt",
            vk: VK_LMENU.0,
            extended: false,
            is_modifier: true,
        },
        "ralt" => KeySpec {
            canonical: "ralt",
            vk: VK_RMENU.0,
            extended: true,
            is_modifier: true,
        },
        "shift" | "lshift" => KeySpec {
            canonical: "shift",
            vk: VK_LSHIFT.0,
            extended: false,
            is_modifier: true,
        },
        "rshift" => KeySpec {
            canonical: "rshift",
            vk: VK_RSHIFT.0,
            extended: false,
            is_modifier: true,
        },
        "win" | "lwin" | "meta" | "super" => KeySpec {
            canonical: "win",
            vk: VK_LWIN.0,
            extended: true,
            is_modifier: true,
        },
        "rwin" => KeySpec {
            canonical: "rwin",
            vk: VK_RWIN.0,
            extended: true,
            is_modifier: true,
        },

        "esc" | "escape" => KeySpec {
            canonical: "esc",
            vk: VK_ESCAPE.0,
            extended: false,
            is_modifier: false,
        },
        "enter" | "return" => KeySpec {
            canonical: "enter",
            vk: VK_RETURN.0,
            extended: false,
            is_modifier: false,
        },
        "tab" => KeySpec {
            canonical: "tab",
            vk: VK_TAB.0,
            extended: false,
            is_modifier: false,
        },
        "space" => KeySpec {
            canonical: "space",
            vk: VK_SPACE.0,
            extended: false,
            is_modifier: false,
        },
        "backspace" => KeySpec {
            canonical: "backspace",
            vk: VK_BACK.0,
            extended: false,
            is_modifier: false,
        },

        "up" => KeySpec {
            canonical: "up",
            vk: VK_UP.0,
            extended: true,
            is_modifier: false,
        },
        "down" => KeySpec {
            canonical: "down",
            vk: VK_DOWN.0,
            extended: true,
            is_modifier: false,
        },
        "left" => KeySpec {
            canonical: "left",
            vk: VK_LEFT.0,
            extended: true,
            is_modifier: false,
        },
        "right" => KeySpec {
            canonical: "right",
            vk: VK_RIGHT.0,
            extended: true,
            is_modifier: false,
        },
        "home" => KeySpec {
            canonical: "home",
            vk: VK_HOME.0,
            extended: true,
            is_modifier: false,
        },
        "end" => KeySpec {
            canonical: "end",
            vk: VK_END.0,
            extended: true,
            is_modifier: false,
        },
        "pageup" | "pgup" => KeySpec {
            canonical: "pageup",
            vk: VK_PRIOR.0,
            extended: true,
            is_modifier: false,
        },
        "pagedown" | "pgdn" => KeySpec {
            canonical: "pagedown",
            vk: VK_NEXT.0,
            extended: true,
            is_modifier: false,
        },
        "insert" | "ins" => KeySpec {
            canonical: "insert",
            vk: VK_INSERT.0,
            extended: true,
            is_modifier: false,
        },
        "delete" | "del" => KeySpec {
            canonical: "delete",
            vk: VK_DELETE.0,
            extended: true,
            is_modifier: false,
        },
        "printscreen" | "prtsc" | "snapshot" => KeySpec {
            canonical: "printscreen",
            vk: VK_SNAPSHOT.0,
            extended: true,
            is_modifier: false,
        },
        _ => return None,
    };

    Some(spec)
}

/// Build a single `INPUT` record for pressing or releasing `spec`.
pub fn make_key_input(spec: KeySpec, scancode: bool, key_up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if spec.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }

    let (w_vk, w_scan) = if scancode {
        let scan = unsafe { MapVirtualKeyW(u32::from(spec.vk), MAPVK_VK_TO_VSC) } as u16;
        if scan != 0 {
            flags |= KEYEVENTF_SCANCODE;
            (VIRTUAL_KEY(0), scan)
        } else {
            (VIRTUAL_KEY(spec.vk), 0)
        }
    } else {
        (VIRTUAL_KEY(spec.vk), 0)
    };

    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: w_vk,
                wScan: w_scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// Build separate `(press_inputs, release_inputs)` for a key chord (`1..=4` keys).
///
/// Keys are pressed in order (modifiers first when provided first) and released in reverse order.
pub fn build_chord_inputs(keys: &[String], scancode: bool) -> Option<(Vec<INPUT>, Vec<INPUT>)> {
    if keys.is_empty() || keys.len() > 4 {
        return None;
    }
    let mut specs = Vec::with_capacity(keys.len());
    for key in keys {
        specs.push(parse_key(key)?);
    }

    let down: Vec<INPUT> = specs
        .iter()
        .map(|&spec| make_key_input(spec, scancode, false))
        .collect();
    let up: Vec<INPUT> = specs
        .iter()
        .rev()
        .map(|&spec| make_key_input(spec, scancode, true))
        .collect();

    Some((down, up))
}

/// Build a flattened `[press..., release_reversed...]` `INPUT` sequence for inspection or testing.
pub fn build_key_sequence_inputs(keys: &[String], scancode: bool) -> Option<Vec<INPUT>> {
    let (mut down, up) = build_chord_inputs(keys, scancode)?;
    down.extend(up);
    Some(down)
}

/// Build virtual-key down/up pairs (used for volume and media keys which lack XT scancodes).
pub fn build_vk_tap_inputs(vk: VIRTUAL_KEY, times: usize) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(times.saturating_mul(2));
    for _ in 0..times {
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYBD_EVENT_FLAGS(0),
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
        inputs.push(INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        });
    }
    inputs
}

fn dispatch_inputs(inputs: &[INPUT]) -> bool {
    if inputs.is_empty() {
        return true;
    }
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    sent as usize == inputs.len()
}

/// Send a key or chord (`1..=4` keys) via Win32 `SendInput`.
pub fn send_keys(keys: &[String], scancode: bool) -> bool {
    let Some((down, up)) = build_chord_inputs(keys, scancode) else {
        return false;
    };
    if !dispatch_inputs(&down) {
        return false;
    }
    let hold_ms = if down.len() == 1 { 30 } else { 40 };
    thread::sleep(Duration::from_millis(hold_ms));
    dispatch_inputs(&up)
}

/// Adjust system volume using `VK_VOLUME_UP` / `VK_VOLUME_DOWN` via `SendInput`.
///
/// `delta == 0` is a no-op returning `true`; otherwise clamped to `1..=10` steps.
pub fn send_volume(delta: i32) -> bool {
    if delta == 0 {
        return true;
    }
    let count = delta.unsigned_abs().min(10) as usize;
    let vk = if delta > 0 {
        VK_VOLUME_UP
    } else {
        VK_VOLUME_DOWN
    };
    let inputs = build_vk_tap_inputs(vk, count);
    dispatch_inputs(&inputs)
}

/// Dispatch a media transport key (`play` / `pause` / `next` / `previous`) via `SendInput`.
pub fn send_media(action: &str) -> bool {
    let vk = match action {
        "play" | "pause" => VK_MEDIA_PLAY_PAUSE,
        "next" => VK_MEDIA_NEXT_TRACK,
        "previous" => VK_MEDIA_PREV_TRACK,
        _ => return false,
    };
    let inputs = build_vk_tap_inputs(vk, 1);
    dispatch_inputs(&inputs)
}
