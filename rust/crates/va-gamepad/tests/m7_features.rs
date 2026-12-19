//! M7.1 touchpad / capacitive two-finger / Mode B tap-hold tests.

use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crossbeam_channel::unbounded;
use va_gamepad::{
    BtBridgeOptions, Ds4ReportState, GamepadConfig, GamepadEvent, GamepadStateMachine,
    HidDeviceInfo, HidDuplexHandle, HidDuplexSource, OpusDecoderPort, PttMode, SONY_VID,
    TouchpadTapHoldRouter, VirtualDs4Sink, crc32_ieee, parse_dualsense_report, parse_touch_points,
};

fn make_usb_report_with_touch(
    b0: u8,
    b1: u8,
    b2: u8,
    touch_a: Option<(u8, u16, u16)>,
    touch_b: Option<(u8, u16, u16)>,
) -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    buf[0] = 0x01;
    buf[1] = 0x80;
    buf[2] = 0x80;
    buf[3] = 0x80;
    buf[4] = 0x80;
    buf[8] = b0;
    buf[9] = b1;
    buf[10] = b2;
    let write_touch = |buf: &mut Vec<u8>, offset: usize, point: Option<(u8, u16, u16)>| {
        if let Some((id, x, y)) = point {
            buf[offset] = 0x80 | (id & 0x7F);
            buf[offset + 1] = (x & 0xFF) as u8;
            buf[offset + 2] = (((x >> 8) & 0x0F) as u8) | (((y & 0x0F) as u8) << 4);
            buf[offset + 3] = ((y >> 4) & 0xFF) as u8;
        }
    };
    write_touch(&mut buf, 33, touch_a);
    write_touch(&mut buf, 37, touch_b);
    buf
}

#[test]
fn capacitive_two_finger_touch_triggers_ptt_without_physical_click() {
    let report =
        make_usb_report_with_touch(0x08, 0x00, 0x00, Some((1, 500, 300)), Some((2, 700, 400)));
    let points = parse_touch_points(&report, Some(false));
    assert!(points[0].active && points[0].x == 500 && points[0].y == 300);
    assert!(points[1].active && points[1].x == 700 && points[1].y == 400);
    let parsed = parse_dualsense_report(&report, true, Some(false)).unwrap();
    assert!(!parsed.touchpad(), "no physical click bit was set");
    assert!(parsed.two_finger_touch());
    assert_eq!(parsed.touch_contact_count(), 2);

    let cfg = GamepadConfig {
        binding: "two_finger_touch".to_string(),
        mode: PttMode::Hold,
        debounce_ms: 0.0,
        min_hold_ms: 100.0,
        ..GamepadConfig::default()
    };
    let mut sm = GamepadStateMachine::new(&cfg).unwrap();
    assert_eq!(
        sm.update_report(&report, true, Some(false), 0.0).unwrap().1,
        vec![GamepadEvent::PttStart]
    );
    let single = make_usb_report_with_touch(0x08, 0x00, 0x00, Some((1, 500, 300)), None);
    assert_eq!(
        sm.update_report(&single, true, Some(false), 200.0)
            .unwrap()
            .1,
        vec![GamepadEvent::PttCommit]
    );
}

#[test]
fn default_binding_prefers_long_press_touchpad() {
    let cfg = GamepadConfig::default();
    assert_eq!(cfg.binding, "touchpad");
    assert_eq!(cfg.touchpad_tap_hold_ms, 220.0);
}

#[test]
fn touchpad_tap_hold_router_separates_short_tap_and_long_press() {
    let mut router = TouchpadTapHoldRouter::new(220.0);
    let pending = router.update(true, 0.0);
    assert!(!pending.forward_touchpad_pressed && !pending.feed_touchpad_pressed);
    let released = router.update(false, 120.0);
    assert!(released.short_tap_completed);
    assert!(!released.long_press_started && !released.long_press_ended);

    assert!(!router.update(true, 1000.0).feed_touchpad_pressed);
    let held = router.update(true, 1230.0);
    assert!(held.long_press_started && held.feed_touchpad_pressed);
    assert!(!held.forward_touchpad_pressed);
    let long_release = router.update(false, 1400.0);
    assert!(long_release.long_press_ended && !long_release.short_tap_completed);

    // Sparse press/release spanning threshold synthesizes full long lifecycle.
    assert!(!router.update(true, 2000.0).feed_touchpad_pressed);
    let sparse = router.update(false, 2300.0);
    assert!(sparse.long_press_started && sparse.long_press_ended);
    assert!(!sparse.short_tap_completed);
}

fn make_bt_0x31(b2: u8) -> Vec<u8> {
    let mut buf = vec![0u8; 78];
    buf[0] = 0x31;
    buf[1] = 0x91;
    buf[2] = 0x80;
    buf[3] = 0x80;
    buf[4] = 0x80;
    buf[5] = 0x80;
    buf[9] = 0x08;
    buf[11] = b2;
    let crc = crc32_ieee(Some(0xA1), &buf[..74]);
    buf[74..78].copy_from_slice(&crc.to_le_bytes());
    buf
}

struct FakeDuplex {
    script: Mutex<VecDeque<(f64, Vec<u8>)>>,
    clock: Arc<Mutex<f64>>,
    closed: Arc<AtomicBool>,
}

impl HidDuplexHandle for FakeDuplex {
    fn read(&self, _timeout_ms: u32) -> io::Result<Option<Vec<u8>>> {
        let next = self.script.lock().unwrap().pop_front();
        let Some((ts, pkt)) = next else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
        };
        *self.clock.lock().unwrap() = ts;
        std::thread::sleep(Duration::from_millis(4));
        Ok(Some(pkt))
    }
    fn write_report(&self, _report: &[u8]) -> io::Result<bool> {
        Ok(true)
    }
    fn request_bt_extended_mode(&self) -> io::Result<bool> {
        Ok(true)
    }
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

struct FakeSource {
    handle: Mutex<Option<Arc<FakeDuplex>>>,
}

impl HidDuplexSource for FakeSource {
    fn find_devices(&self) -> Vec<HidDeviceInfo> {
        if self.handle.lock().unwrap().is_none() {
            return Vec::new();
        }
        vec![HidDeviceInfo {
            path: "fake://bt".into(),
            vendor_id: SONY_VID,
            product_id: 0x0CE6,
            name: "DualSense".into(),
            input_length: 78,
            output_length: 547,
            is_bluetooth: true,
        }]
    }
    fn open_duplex(&self, _device: &HidDeviceInfo) -> io::Result<Arc<dyn HidDuplexHandle>> {
        self.handle
            .lock()
            .unwrap()
            .take()
            .map(|h| h as Arc<dyn HidDuplexHandle>)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "already opened"))
    }
}

struct FakeDecoder;
impl OpusDecoderPort for FakeDecoder {
    fn decode_frame(&mut self, _packet: &[u8]) -> Result<Vec<i16>, va_gamepad::BtBridgeError> {
        Ok(Vec::new())
    }
}

struct FakeSink {
    reports: Arc<Mutex<Vec<Ds4ReportState>>>,
}
impl VirtualDs4Sink for FakeSink {
    fn connect(&mut self) -> Result<(), va_gamepad::BtBridgeError> {
        Ok(())
    }
    fn submit(&mut self, state: Ds4ReportState) -> bool {
        self.reports.lock().unwrap().push(state);
        true
    }
    fn close(&mut self) {}
}

#[test]
fn mode_b_touchpad_tap_hold_passes_short_tap_and_intercepts_long_press() {
    let clock = Arc::new(Mutex::new(1000.0f64));
    let reports = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let script = VecDeque::from(vec![
        // Short tap: pressed at 1000, released at 1100 -> passthrough click only.
        (1000.0, make_bt_0x31(0x02)),
        (1100.0, make_bt_0x31(0x00)),
        // Long press: pressed at 2000, held past 220ms -> PttStart, release -> PttCommit.
        (2000.0, make_bt_0x31(0x02)),
        (2300.0, make_bt_0x31(0x02)),
        (2450.0, make_bt_0x31(0x00)),
    ]);
    let handle = Arc::new(FakeDuplex {
        script: Mutex::new(script),
        clock: Arc::clone(&clock),
        closed: Arc::clone(&closed),
    });
    let source = FakeSource {
        handle: Mutex::new(Some(handle)),
    };
    let (ev_tx, ev_rx) = unbounded();
    let cfg = GamepadConfig {
        bt_mic_bridge: true,
        ..GamepadConfig::default()
    };
    let reports_cb = Arc::clone(&reports);
    let clock_cb = Arc::clone(&clock);
    let mut bridge = va_gamepad::DualSenseBtMicBridge::start_with_ports(
        &cfg,
        ev_tx,
        None,
        Box::new(source),
        BtBridgeOptions {
            scan_interval: Duration::from_millis(10),
            read_timeout_ms: 10,
            clock: Arc::new(move || *clock_cb.lock().unwrap()),
            decoder_factory: Arc::new(|| Ok(Box::new(FakeDecoder))),
            ds4_sink_factory: Arc::new(move || {
                Box::new(FakeSink {
                    reports: Arc::clone(&reports_cb),
                })
            }),
        },
    )
    .unwrap();

    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if let Ok(ev) = ev_rx.recv_timeout(Duration::from_millis(30)) {
            let done = matches!(ev, GamepadEvent::Disconnected);
            events.push(ev);
            if done {
                break;
            }
        }
    }
    bridge.stop();

    assert_eq!(
        events,
        vec![
            GamepadEvent::Connected {
                product_name: "DualSense（无线麦桥接）".into(),
                transport: "bt_0x31".into(),
                active_binding: "触控板".into(),
                untethered_detected: false,
            },
            GamepadEvent::PttStart,
            GamepadEvent::PttCommit,
            GamepadEvent::Disconnected,
        ]
    );

    let reports = reports.lock().unwrap();
    // Short tap yields synthetic touchpad press + release at release time.
    assert!(reports.iter().any(|r| (r.special & 0x02) != 0));
    // Long-press frames never forward touchpad to the game.
    let long_forwarded = reports.iter().skip(3).any(|r| (r.special & 0x02) != 0);
    assert!(!long_forwarded, "long press must not click in game");
    assert!(closed.load(Ordering::SeqCst));
}
