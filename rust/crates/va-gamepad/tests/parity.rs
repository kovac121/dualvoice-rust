//! 100% parity verification against `corpus/rust_parity/gamepad_frames.json`.

use serde::Deserialize;
use std::collections::BTreeSet;
use std::path::PathBuf;
use va_gamepad::{
    DualSenseButtons, DualSenseTransport, GamepadNavDetector, GamepadPttStateMachine, PttMode,
    canonical_binding_spec, format_binding, parse_binding, parse_dualsense_report,
    resolve_effective_binding, verify_bt_input_crc32,
};

#[derive(Debug, Deserialize)]
struct GamepadFramesFixture {
    schema_version: u32,
    binding_cases: Vec<BindingCase>,
    binding_invalid_inputs: Vec<String>,
    untethered_cases: Vec<UntetheredCase>,
    report_cases: Vec<ReportCase>,
    ptt_traces: Vec<PttTrace>,
    nav_trace: NavTrace,
}

#[derive(Debug, Deserialize)]
struct BindingCase {
    input: Option<String>,
    parsed: Vec<String>,
    canonical: String,
    formatted: String,
}

#[derive(Debug, Deserialize)]
struct UntetheredCase {
    binding: String,
    untethered_running: bool,
    untethered_fallback: String,
    effective: Vec<String>,
    avoided_mute: bool,
}

#[derive(Debug, Deserialize)]
struct ExpectedReport {
    buttons0: u8,
    buttons1: u8,
    buttons2: u8,
    report_id: u8,
    transport: String,
    pressed: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct ReportCase {
    name: String,
    hex: String,
    verify_crc: bool,
    is_bluetooth: Option<bool>,
    crc_valid: bool,
    expected: Option<ExpectedReport>,
}

#[derive(Debug, Deserialize)]
struct PttStep {
    op: String,
    #[serde(default)]
    pressed: bool,
    #[serde(default)]
    now: f64,
    events: Vec<String>,
    active: bool,
}

#[derive(Debug, Deserialize)]
struct PttTrace {
    mode: String,
    debounce_ms: f64,
    min_hold_ms: f64,
    steps: Vec<PttStep>,
}

#[derive(Debug, Deserialize)]
struct NavStep {
    op: String,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    b0: u8,
    #[serde(default)]
    b1: u8,
    #[serde(default)]
    b2: u8,
    #[serde(default)]
    now: f64,
    #[serde(default)]
    excluded: Vec<String>,
    #[serde(default)]
    suppressed: bool,
    events: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct NavTrace {
    cooldown_ms: f64,
    steps: Vec<NavStep>,
}

fn load_fixture() -> GamepadFramesFixture {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let fixture_path = manifest_dir
        .join("..")
        .join("..")
        .join("..")
        .join("corpus")
        .join("rust_parity")
        .join("gamepad_frames.json");
    let raw = std::fs::read_to_string(&fixture_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", fixture_path.display()));
    let parsed: GamepadFramesFixture = serde_json::from_str(&raw)
        .unwrap_or_else(|e| panic!("failed to parse {}: {e}", fixture_path.display()));
    assert_eq!(parsed.schema_version, 1);
    parsed
}

fn decode_hex(hex: &str) -> Vec<u8> {
    assert_eq!(hex.len() % 2, 0, "hex string must have even length");
    (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).expect("valid hex byte"))
        .collect()
}

#[test]
fn parity_binding_cases_and_invalid_inputs() {
    let fixture = load_fixture();
    for case in &fixture.binding_cases {
        let input = case.input.as_deref();
        let parsed =
            parse_binding(input).unwrap_or_else(|e| panic!("parse_binding({input:?}) failed: {e}"));
        assert_eq!(parsed, case.parsed, "parsed mismatch for {input:?}");
        assert_eq!(
            canonical_binding_spec(input).unwrap(),
            case.canonical,
            "canonical mismatch for {input:?}"
        );
        assert_eq!(
            format_binding(&parsed),
            case.formatted,
            "formatted mismatch for {input:?}"
        );
    }

    for invalid in &fixture.binding_invalid_inputs {
        assert!(
            parse_binding(Some(invalid.as_str())).is_err(),
            "expected invalid binding {invalid:?} to fail"
        );
    }
}

#[test]
fn parity_untethered_cases() {
    let fixture = load_fixture();
    for case in &fixture.untethered_cases {
        let (effective, avoided_mute) = resolve_effective_binding(
            Some(case.binding.as_str()),
            case.untethered_running,
            Some(case.untethered_fallback.as_str()),
        )
        .unwrap_or_else(|e| panic!("resolve_effective_binding failed for {case:?}: {e}"));
        assert_eq!(effective, case.effective, "effective mismatch for {case:?}");
        assert_eq!(
            avoided_mute, case.avoided_mute,
            "avoided_mute mismatch for {case:?}"
        );
    }
}

#[test]
fn parity_report_cases() {
    let fixture = load_fixture();
    for case in &fixture.report_cases {
        let bytes = decode_hex(&case.hex);
        assert_eq!(
            verify_bt_input_crc32(&bytes),
            case.crc_valid,
            "CRC validity mismatch on report case {}",
            case.name
        );

        let actual = parse_dualsense_report(&bytes, case.verify_crc, case.is_bluetooth);
        match (&actual, &case.expected) {
            (None, None) => {}
            (Some(got), Some(exp)) => {
                assert_eq!(
                    got.buttons0, exp.buttons0,
                    "buttons0 mismatch on {}",
                    case.name
                );
                assert_eq!(
                    got.buttons1, exp.buttons1,
                    "buttons1 mismatch on {}",
                    case.name
                );
                assert_eq!(
                    got.buttons2, exp.buttons2,
                    "buttons2 mismatch on {}",
                    case.name
                );
                assert_eq!(
                    got.report_id, exp.report_id,
                    "report_id mismatch on {}",
                    case.name
                );
                assert_eq!(
                    got.transport.as_str(),
                    exp.transport.as_str(),
                    "transport mismatch on {}",
                    case.name
                );
                let got_pressed: BTreeSet<String> = got
                    .pressed_buttons()
                    .into_iter()
                    .map(str::to_string)
                    .collect();
                let exp_pressed: BTreeSet<String> = exp.pressed.iter().cloned().collect();
                assert_eq!(
                    got_pressed, exp_pressed,
                    "pressed set mismatch on {}",
                    case.name
                );
            }
            (got, exp) => panic!(
                "report case {} mismatch: got {:?}, expected {:?}",
                case.name, got, exp
            ),
        }
    }
}

#[test]
fn parity_ptt_traces() {
    let fixture = load_fixture();
    for trace in &fixture.ptt_traces {
        let mode = PttMode::parse(&trace.mode).expect("valid ptt mode");
        let mut sm =
            GamepadPttStateMachine::new(Some("mute"), mode, trace.debounce_ms, trace.min_hold_ms)
                .unwrap();

        for (idx, step) in trace.steps.iter().enumerate() {
            let events: Vec<String> = match step.op.as_str() {
                "update" => sm
                    .update_secs(step.pressed, step.now)
                    .into_iter()
                    .map(|a| a.as_str().to_string())
                    .collect(),
                "reset" => sm
                    .reset()
                    .into_iter()
                    .map(|a| a.as_str().to_string())
                    .collect(),
                "sync_external_inactive" => {
                    sm.sync_external_inactive();
                    Vec::new()
                }
                other => panic!("unknown ptt trace op: {other}"),
            };
            assert_eq!(
                events, step.events,
                "ptt trace ({}) step #{idx} events mismatch",
                trace.mode
            );
            assert_eq!(
                sm.active(),
                step.active,
                "ptt trace ({}) step #{idx} active mismatch",
                trace.mode
            );
        }
    }
}

#[test]
fn parity_nav_trace() {
    let fixture = load_fixture();
    let mut nav = GamepadNavDetector::new(fixture.nav_trace.cooldown_ms);
    for (idx, step) in fixture.nav_trace.steps.iter().enumerate() {
        let events: Vec<String> = match step.op.as_str() {
            "set_active" => {
                nav.set_active(step.active);
                Vec::new()
            }
            "update" => {
                let buttons = DualSenseButtons::from_buttons(
                    step.b0,
                    step.b1,
                    step.b2,
                    0x31,
                    DualSenseTransport::Bt0x31,
                );
                nav.update_secs(&buttons, step.now, &step.excluded, step.suppressed)
                    .into_iter()
                    .map(|a| a.as_str().to_string())
                    .collect()
            }
            other => panic!("unknown nav trace op: {other}"),
        };
        assert_eq!(events, step.events, "nav trace step #{idx} events mismatch");
    }
}
