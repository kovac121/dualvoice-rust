//! Unit and integration tests for `va-gamepad` (BT 0x36 builder, anti-aliasing downsampler,
//! DS4 report mapping, ViGEmBus ABI layout, Untethered fallback, Mode A & Mode B end-to-end).

use crossbeam_channel::unbounded;
use std::collections::VecDeque;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use va_gamepad::{
    AUDIO_MASK_MIC_OFF, AUDIO_MASK_MIC_ON, BtBridgeError, BtBridgeOptions, DUALSENSE_PID,
    Ds4ReportC, Ds4ReportState, Ds4SubmitReportC, DualSenseBtMicBridge, DualSenseTransport,
    GamepadConfig, GamepadEvent, GamepadMode, GamepadService, GamepadStateMachine, HidDeviceHandle,
    HidDeviceInfo, HidDuplexHandle, HidDuplexSource, HidReportSource, IOCTL_DS4_SUBMIT_REPORT,
    IOCTL_VIGEM_CHECK_VERSION, IOCTL_VIGEM_PLUGIN_TARGET, IOCTL_VIGEM_UNPLUG_TARGET,
    IOCTL_VIGEM_WAIT_DEVICE_READY, MIC_OPUS_BYTES, MIC_OPUS_FRAME_SAMPLES,
    MIC_OUTPUT_FRAME_SAMPLES, MIC_TOC, OpusDecoderPort, PttMode, REPORT_36_SIZE,
    ReadOnlyHidWatcher, SONY_VID, VirtualDs4Sink, WatcherOptions, build_0x36_mic_report,
    crc32_ieee, decimate_48k_to_16k_pcm16, ds5_report_to_ds4, extract_mic_opus_frame,
    hid_path_to_instance_id, parse_dualsense_report, resolve_effective_binding,
};

#[allow(clippy::too_many_arguments)]
fn make_bt_gamepad_0x31(
    lx: u8,
    ly: u8,
    rx: u8,
    ry: u8,
    l2: u8,
    r2: u8,
    b0: u8,
    b1: u8,
    b2: u8,
    valid_crc: bool,
) -> Vec<u8> {
    let mut buf = vec![0u8; 78];
    buf[0] = 0x31;
    buf[1] = 0x91;
    buf[2] = lx;
    buf[3] = ly;
    buf[4] = rx;
    buf[5] = ry;
    buf[6] = l2;
    buf[7] = r2;
    buf[9] = b0;
    buf[10] = b1;
    buf[11] = b2;
    let mut crc = crc32_ieee(Some(0xA1), &buf[..74]);
    if !valid_crc {
        crc ^= 0x1234_5678;
    }
    buf[74..78].copy_from_slice(&crc.to_le_bytes());
    buf
}

fn make_bt_mic_0x31(valid_crc: bool) -> Vec<u8> {
    let mut buf = vec![0u8; 78];
    buf[0] = 0x31;
    buf[1] = 0xA2; // bit 1 set -> audio/mic report
    buf[2] = 0x01;
    buf[3] = MIC_TOC; // 0xD4
    buf[4] = 0xFF;
    buf[5] = 0xFE;
    let mut crc = crc32_ieee(Some(0xA1), &buf[..74]);
    if !valid_crc {
        crc ^= 0xFFFF_FFFF;
    }
    buf[74..78].copy_from_slice(&crc.to_le_bytes());
    buf
}

fn make_usb_0x01(b0: u8, b1: u8, b2: u8) -> Vec<u8> {
    let mut buf = vec![0u8; 64];
    buf[0] = 0x01;
    buf[1] = 0x80;
    buf[2] = 0x80;
    buf[3] = 0x80;
    buf[4] = 0x80;
    buf[8] = b0;
    buf[9] = b1;
    buf[10] = b2;
    buf
}

#[test]
fn build_0x36_mic_report_layout_and_crc() {
    let on_pkt = build_0x36_mic_report(3, 7, true, 0x30);
    assert_eq!(on_pkt.len(), REPORT_36_SIZE);
    assert_eq!(on_pkt[0], 0x36);
    assert_eq!(on_pkt[1], 0x30);
    assert_eq!(on_pkt[2], 0x91);
    assert_eq!(on_pkt[3], 7);
    assert_eq!(on_pkt[4], AUDIO_MASK_MIC_ON);
    assert_eq!(on_pkt[4] & 0x80, 0);
    assert_eq!(on_pkt[10], 7);
    assert_eq!(on_pkt[13 + 6], 0x30);
    assert_eq!(on_pkt[13 + 9], 0x00); // mic unmuted

    let expected_crc = crc32_ieee(Some(0xA2), &on_pkt[..REPORT_36_SIZE - 4]);
    let actual_crc = u32::from_le_bytes(on_pkt[REPORT_36_SIZE - 4..].try_into().unwrap());
    assert_eq!(actual_crc, expected_crc);

    // Volume clamps cleanly to 0x7F.
    let loud_pkt = build_0x36_mic_report(0x1F, 0xFF, true, 0xFF);
    assert_eq!(loud_pkt[1], 0xF0);
    assert_eq!(loud_pkt[13 + 6], 0x7F);

    let off_pkt = build_0x36_mic_report(4, 8, false, 0);
    assert_eq!(off_pkt[4], AUDIO_MASK_MIC_OFF);
    assert_eq!(off_pkt[13 + 9], 0x10); // mic muted
}

#[test]
fn vigem_ioctl_codes_and_c_struct_sizes() {
    assert_eq!(IOCTL_VIGEM_PLUGIN_TARGET, 0x002A_A004);
    assert_eq!(IOCTL_VIGEM_UNPLUG_TARGET, 0x002A_A008);
    assert_eq!(IOCTL_VIGEM_CHECK_VERSION, 0x002A_A00C);
    assert_eq!(IOCTL_VIGEM_WAIT_DEVICE_READY, 0x002A_A010);
    assert_eq!(IOCTL_DS4_SUBMIT_REPORT, 0x002A_A80C);
    assert_eq!(std::mem::size_of::<Ds4ReportC>(), 10);
    assert_eq!(std::mem::size_of::<Ds4SubmitReportC>(), 20);
}

#[test]
fn extract_mic_opus_and_ds4_report_mapping_strips_mute_and_0xd4() {
    let mic_pkt = make_bt_mic_0x31(true);
    let opus = extract_mic_opus_frame(&mic_pkt, true).expect("valid 0xD4 mic packet");
    assert_eq!(opus.len(), MIC_OPUS_BYTES);
    assert_eq!(opus[0], 0xD4);
    // Mic packets must NEVER be converted to DS4 or parsed as gamepad reports.
    assert!(ds5_report_to_ds4(&mic_pkt, true, Some(true)).is_none());
    assert!(parse_dualsense_report(&mic_pkt, true, Some(true)).is_none());
    assert!(extract_mic_opus_frame(&make_bt_mic_0x31(false), true).is_none());

    // Clean BT 0x31 packet with thumb_ly == 0xD4 (valid stick position, NOT mic packet!).
    let gp_pkt = make_bt_gamepad_0x31(
        0x20,
        0xD4,
        0x40,
        0xC0,
        0x55,
        0xAA,
        0x20 | 0x02,
        0x03,
        0x07, // PS | Touchpad | Mute
        true,
    );
    assert!(extract_mic_opus_frame(&gp_pkt, true).is_none());
    let ds4 = ds5_report_to_ds4(&gp_pkt, true, Some(true)).expect("valid DS4 state");
    assert_eq!(
        ds4,
        Ds4ReportState {
            thumb_lx: 0x20,
            thumb_ly: 0xD4,
            thumb_rx: 0x40,
            thumb_ry: 0xC0,
            buttons: 0x22 | (0x03 << 8),
            special: 0x03, // PS & Touchpad preserved, Mute (0x04) stripped!
            trigger_l: 0x55,
            trigger_r: 0xAA,
        }
    );

    // Check analog fields decoded directly on DualSenseButtons too.
    let parsed = parse_dualsense_report(&gp_pkt, true, Some(true)).unwrap();
    assert_eq!(parsed.lx, 0x20);
    assert_eq!(parsed.ly, 0xD4);
    assert_eq!(parsed.rx, 0x40);
    assert_eq!(parsed.ry, 0xC0);
    assert_eq!(parsed.l2, 0x55);
    assert_eq!(parsed.r2, 0xAA);
    assert!(parsed.cross());
    assert!(parsed.l1());
    assert!(parsed.r1());
    assert!(parsed.mute());
    assert!(parsed.touchpad());
    assert!(parsed.ps());
}

#[test]
fn downsampler_preserves_dc_and_attenuates_high_frequencies() {
    // 1. Exact ratio & DC gain == 1.0
    let dc_pos = vec![1200i16; MIC_OPUS_FRAME_SAMPLES];
    let out_pos = decimate_48k_to_16k_pcm16(&dc_pos);
    assert_eq!(out_pos.len(), MIC_OUTPUT_FRAME_SAMPLES);
    assert!(out_pos.iter().all(|&v| v == 1200));

    let dc_neg = vec![-1200i16; MIC_OPUS_FRAME_SAMPLES];
    let out_neg = decimate_48k_to_16k_pcm16(&dc_neg);
    assert!(out_neg.iter().all(|&v| v == -1200));

    // Extreme values must not overflow i16.
    let max_in = vec![i16::MAX; 9];
    assert_eq!(decimate_48k_to_16k_pcm16(&max_in), vec![i16::MAX; 3]);

    // Helper: RMS of sine wave at `freq_hz` sampled at 48 kHz.
    let measure_gain = |freq_hz: f64| -> f64 {
        let n = 4800; // 100 ms @ 48 kHz
        let amp = 10_000.0;
        let input: Vec<i16> = (0..n)
            .map(|i| {
                let t = i as f64 / 48_000.0;
                (amp * (2.0 * std::f64::consts::PI * freq_hz * t).sin()).round() as i16
            })
            .collect();
        let in_rms = (input.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / n as f64).sqrt();
        let output = decimate_48k_to_16k_pcm16(&input);
        let out_rms =
            (output.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / output.len() as f64).sqrt();
        out_rms / in_rms
    };

    // Passband 1 kHz preserved near unity (> 0.98).
    let gain_1k = measure_gain(1_000.0);
    assert!(gain_1k > 0.98 && gain_1k <= 1.01, "1 kHz gain = {gain_1k}");

    // 12 kHz attenuated ~0.50 (-6 dB).
    let gain_12k = measure_gain(12_000.0);
    assert!(gain_12k < 0.55, "12 kHz gain = {gain_12k}");

    // 15 kHz attenuated ~0.30 (-10 dB); 16 kHz (phase-locked to 3:1 grid) <= sqrt(3/32) ~= 0.31.
    let gain_15k = measure_gain(15_000.0);
    assert!(gain_15k < 0.35, "15 kHz gain = {gain_15k}");
    let gain_16k = measure_gain(16_000.0);
    assert!(gain_16k < 0.35, "16 kHz gain = {gain_16k}");

    // 20 kHz heavily attenuated (< 0.08).
    let gain_20k = measure_gain(20_000.0);
    assert!(gain_20k < 0.08, "20 kHz gain = {gain_20k}");

    // 24 kHz alternating Nyquist completely nulled.
    let nyquist: Vec<i16> = (0..480)
        .map(|i| if i % 2 == 0 { 10_000 } else { -10_000 })
        .collect();
    let nyq_out = decimate_48k_to_16k_pcm16(&nyquist);
    assert!(nyq_out.iter().all(|&v| v == 0));
}

#[test]
fn state_machine_combos_nav_and_untethered_fallback_edges() {
    let cfg = GamepadConfig {
        binding: "create+r3".to_string(),
        mode: PttMode::Hold,
        debounce_ms: 0.0,
        min_hold_ms: 150.0,
        nav_cooldown_ms: 100.0,
        ..GamepadConfig::default()
    };
    let mut sm = GamepadStateMachine::new(&cfg).unwrap();
    sm.set_nav_active(true);

    // Baseline frame (neutral).
    let neutral = make_usb_0x01(0x08, 0x00, 0x00);
    let (_, ev0) = sm.update_report(&neutral, true, Some(false), 0.0).unwrap();
    assert!(ev0.is_empty());

    // Only Create pressed -> combo not satisfied yet.
    let only_create = make_usb_0x01(0x08, 0x10, 0x00);
    let (_, ev1) = sm
        .update_report(&only_create, true, Some(false), 10.0)
        .unwrap();
    assert!(ev1.is_empty());
    assert!(!sm.ptt_active());

    // Create + R3 -> PttStart immediately (debounce_ms = 0).
    let combo = make_usb_0x01(0x08, 0x10 | 0x80, 0x00);
    let (_, ev2) = sm.update_report(&combo, true, Some(false), 20.0).unwrap();
    assert_eq!(ev2, vec![GamepadEvent::PttStart]);
    assert!(sm.ptt_active());

    // Pressing Cross while PTT active must NOT fire NavConfirm (suppressed!).
    let combo_plus_cross = make_usb_0x01(0x08 | 0x20, 0x10 | 0x80, 0x00);
    let (_, ev3) = sm
        .update_report(&combo_plus_cross, true, Some(false), 50.0)
        .unwrap();
    assert!(ev3.is_empty());

    // Release combo at 200ms (held = 180ms >= 150ms) -> PttCommit.
    let (_, ev4) = sm
        .update_report(&neutral, true, Some(false), 200.0)
        .unwrap();
    assert_eq!(ev4, vec![GamepadEvent::PttCommit]);
    assert!(!sm.ptt_active());

    // Now Cross fires NavConfirm, Square fires NavRemember, Circle fires NavCancel.
    let cross = make_usb_0x01(0x08 | 0x20, 0x00, 0x00);
    assert_eq!(
        sm.update_report(&cross, true, Some(false), 250.0)
            .unwrap()
            .1,
        vec![GamepadEvent::NavConfirm]
    );
    let square = make_usb_0x01(0x08 | 0x10, 0x00, 0x00);
    assert_eq!(
        sm.update_report(&square, true, Some(false), 300.0)
            .unwrap()
            .1,
        vec![GamepadEvent::NavRemember]
    );
    let circle = make_usb_0x01(0x08 | 0x40, 0x00, 0x00);
    assert_eq!(
        sm.update_report(&circle, true, Some(false), 350.0)
            .unwrap()
            .1,
        vec![GamepadEvent::NavCancel]
    );

    // Untethered fallback checks.
    assert_eq!(
        resolve_effective_binding(Some("mute"), true, Some("l1+touchpad")).unwrap(),
        (vec!["l1".to_string(), "touchpad".to_string()], true)
    );
    assert_eq!(
        resolve_effective_binding(Some("mute"), true, Some("mute")).unwrap(),
        (vec!["touchpad".to_string()], true)
    );
}

#[test]
fn hid_path_to_instance_id_matches_python() {
    let inst = hid_path_to_instance_id(
        r"\\?\hid#{00001124-0000-1000-8000-00805f9b34fb}_vid&0002054c_pid&0ce6#8&20126488&0&0000#{4d1e55b2-f16f-11cf-88cb-001111000030}",
    );
    assert_eq!(
        inst,
        r"HID\{00001124-0000-1000-8000-00805F9B34FB}_VID&0002054C_PID&0CE6\8&20126488&0&0000"
    );
}

// ---------------------------------------------------------------------------
// Mode A end-to-end test with injectable HidReportSource
// ---------------------------------------------------------------------------

struct FakeReadOnlyHandle {
    script: VecDeque<(f64, Vec<u8>)>,
    clock_ms: Arc<Mutex<f64>>,
    bt_upgrade_calls: Arc<Mutex<usize>>,
}

impl HidDeviceHandle for FakeReadOnlyHandle {
    fn read(&mut self, _timeout_ms: u32) -> io::Result<Option<Vec<u8>>> {
        let Some((ts, pkt)) = self.script.pop_front() else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "disconnected"));
        };
        *self.clock_ms.lock().unwrap() = ts;
        Ok(Some(pkt))
    }

    fn request_bt_extended_mode(&mut self) -> io::Result<bool> {
        *self.bt_upgrade_calls.lock().unwrap() += 1;
        Ok(true)
    }
}

struct FakeReadOnlySource {
    handle: Mutex<Option<FakeReadOnlyHandle>>,
    is_bluetooth: bool,
    input_length: usize,
}

impl HidReportSource for FakeReadOnlySource {
    fn find_devices(&self) -> Vec<HidDeviceInfo> {
        if self.handle.lock().unwrap().is_none() {
            return Vec::new();
        }
        vec![HidDeviceInfo {
            path: "fake://ds5".to_string(),
            vendor_id: SONY_VID,
            product_id: DUALSENSE_PID,
            name: "DualSense".to_string(),
            input_length: self.input_length,
            output_length: if self.is_bluetooth { 547 } else { 64 },
            is_bluetooth: self.is_bluetooth,
        }]
    }

    fn open_readonly(&self, _device: &HidDeviceInfo) -> io::Result<Box<dyn HidDeviceHandle>> {
        let h = self
            .handle
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "already opened"))?;
        Ok(Box::new(h))
    }
}

#[test]
fn readonly_watcher_end_to_end_untethered_fallback_and_bt_upgrade() {
    let clock_ms = Arc::new(Mutex::new(10_000.0));
    let bt_upgrades = Arc::new(Mutex::new(0usize));
    let untethered = Arc::new(AtomicBool::new(true));

    // Virtual USB 0x01 report: Mute press must be IGNORED while Untethered is active,
    // Touchpad (b2=0x02) must drive PttStart -> PttCommit!
    let script = VecDeque::from(vec![
        (10_000.0, make_usb_0x01(0x08, 0x00, 0x04)), // Mute pressed -> ignored
        (10_050.0, make_usb_0x01(0x08, 0x00, 0x04)),
        (10_200.0, make_usb_0x01(0x08, 0x00, 0x00)), // Mute released -> ignored
        (10_400.0, make_usb_0x01(0x08, 0x00, 0x02)), // Touchpad pressed
        (10_440.0, make_usb_0x01(0x08, 0x00, 0x02)), // Debounced -> PttStart
        (10_750.0, make_usb_0x01(0x08, 0x00, 0x00)), // Touchpad released
        (10_790.0, make_usb_0x01(0x08, 0x00, 0x00)), // Debounced -> PttCommit
    ]);

    let source = FakeReadOnlySource {
        handle: Mutex::new(Some(FakeReadOnlyHandle {
            script,
            clock_ms: Arc::clone(&clock_ms),
            bt_upgrade_calls: Arc::clone(&bt_upgrades),
        })),
        is_bluetooth: false,
        input_length: 64,
    };

    let (tx, rx) = unbounded();
    let cfg = GamepadConfig {
        binding: "mute".to_string(),
        ..GamepadConfig::default()
    };
    let clock_clone = Arc::clone(&clock_ms);
    let unt_clone = Arc::clone(&untethered);
    let mut watcher = ReadOnlyHidWatcher::start_with_source(
        &cfg,
        tx,
        Box::new(source),
        WatcherOptions {
            scan_interval: Duration::from_millis(20),
            read_timeout_ms: 20,
            untethered_check_interval_ms: 500.0,
            clock: Arc::new(move || *clock_clone.lock().unwrap()),
            untethered_checker: Arc::new(move || unt_clone.load(Ordering::Relaxed)),
        },
    )
    .unwrap();

    assert_eq!(watcher.active_binding_label(), "触控板");
    assert!(watcher.untethered_detected());

    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(50)) {
            let done = matches!(ev, GamepadEvent::Disconnected);
            events.push(ev);
            if done {
                break;
            }
        }
    }
    watcher.stop();

    assert_eq!(
        events,
        vec![
            GamepadEvent::Connected {
                product_name: "DualSense".to_string(),
                transport: DualSenseTransport::Usb0x01.as_str().to_string(),
                active_binding: "触控板".to_string(),
                untethered_detected: true,
            },
            GamepadEvent::PttStart,
            GamepadEvent::PttCommit,
            GamepadEvent::Disconnected,
        ]
    );
    assert_eq!(*bt_upgrades.lock().unwrap(), 0);
}

// ---------------------------------------------------------------------------
// Mode B end-to-end test with fake Duplex HID + Opus + ViGEmBus DS4
// ---------------------------------------------------------------------------

struct FakeDuplexHandle {
    script: Mutex<VecDeque<(f64, Vec<u8>)>>,
    clock_ms: Arc<Mutex<f64>>,
    written: Arc<Mutex<Vec<Vec<u8>>>>,
    closed: Arc<AtomicBool>,
}

impl HidDuplexHandle for FakeDuplexHandle {
    fn read(&self, _timeout_ms: u32) -> io::Result<Option<Vec<u8>>> {
        let next = self.script.lock().unwrap().pop_front();
        let Some((ts, pkt)) = next else {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "disconnected"));
        };
        *self.clock_ms.lock().unwrap() = ts;
        std::thread::sleep(Duration::from_millis(8));
        Ok(Some(pkt))
    }

    fn write_report(&self, report: &[u8]) -> io::Result<bool> {
        self.written.lock().unwrap().push(report.to_vec());
        Ok(true)
    }

    fn request_bt_extended_mode(&self) -> io::Result<bool> {
        Ok(true)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

struct FakeDuplexSource {
    handle: Mutex<Option<Arc<FakeDuplexHandle>>>,
}

impl HidDuplexSource for FakeDuplexSource {
    fn find_devices(&self) -> Vec<HidDeviceInfo> {
        if self.handle.lock().unwrap().is_none() {
            return Vec::new();
        }
        vec![HidDeviceInfo {
            path: "fake://bt-ds5".to_string(),
            vendor_id: SONY_VID,
            product_id: DUALSENSE_PID,
            name: "DualSense".to_string(),
            input_length: 78,
            output_length: 547,
            is_bluetooth: true,
        }]
    }

    fn open_duplex(&self, _device: &HidDeviceInfo) -> io::Result<Arc<dyn HidDuplexHandle>> {
        let h = self
            .handle
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "already opened"))?;
        Ok(h)
    }
}

struct FakeOpusDecoder {
    frames_decoded: Arc<Mutex<usize>>,
}

impl OpusDecoderPort for FakeOpusDecoder {
    fn decode_frame(&mut self, _packet: &[u8]) -> Result<Vec<i16>, BtBridgeError> {
        *self.frames_decoded.lock().unwrap() += 1;
        Ok(vec![500i16; MIC_OPUS_FRAME_SAMPLES])
    }
}

struct FakeDs4Sink {
    reports: Arc<Mutex<Vec<Ds4ReportState>>>,
    connected: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
}

impl VirtualDs4Sink for FakeDs4Sink {
    fn connect(&mut self) -> Result<(), BtBridgeError> {
        self.connected.store(true, Ordering::SeqCst);
        Ok(())
    }

    fn submit(&mut self, state: Ds4ReportState) -> bool {
        self.reports.lock().unwrap().push(state);
        true
    }

    fn close(&mut self) {
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[test]
fn bt_bridge_strips_0xd4_forwards_clean_ds4_and_streams_16k_pcm() {
    let clock_ms = Arc::new(Mutex::new(100_000.0));
    let written = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let ds4_reports = Arc::new(Mutex::new(Vec::<Ds4ReportState>::new()));
    let ds4_connected = Arc::new(AtomicBool::new(false));
    let ds4_closed = Arc::new(AtomicBool::new(false));
    let frames_decoded = Arc::new(Mutex::new(0usize));

    let script = VecDeque::from(vec![
        (
            100_000.0,
            make_bt_gamepad_0x31(0x11, 0x80, 0x80, 0x80, 0, 0, 0x08, 0, 0x04, true),
        ),
        (
            100_040.0,
            make_bt_gamepad_0x31(0x22, 0x80, 0x80, 0x80, 0, 0, 0x08, 0, 0x04, true),
        ), // -> PttStart
        (100_100.0, make_bt_mic_0x31(true)),
        (100_110.0, make_bt_mic_0x31(true)),
        (
            100_120.0,
            make_bt_gamepad_0x31(0x33, 0x80, 0x80, 0x80, 0, 0, 0x08, 0, 0x04, true),
        ),
        (
            100_400.0,
            make_bt_gamepad_0x31(0x80, 0x80, 0x80, 0x80, 0, 0, 0x08, 0, 0x00, true),
        ),
        (
            100_440.0,
            make_bt_gamepad_0x31(0x80, 0x80, 0x80, 0x80, 0, 0, 0x08, 0, 0x00, true),
        ), // -> PttCommit
    ]);

    let handle = Arc::new(FakeDuplexHandle {
        script: Mutex::new(script),
        clock_ms: Arc::clone(&clock_ms),
        written: Arc::clone(&written),
        closed: Arc::clone(&closed),
    });
    let source = FakeDuplexSource {
        handle: Mutex::new(Some(handle)),
    };

    let (ev_tx, ev_rx) = unbounded();
    let (aud_tx, aud_rx) = unbounded();
    let cfg = GamepadConfig {
        bt_mic_bridge: true,
        binding: "mute".to_string(),
        ..GamepadConfig::default()
    };

    let clock_clone = Arc::clone(&clock_ms);
    let dec_counter = Arc::clone(&frames_decoded);
    let sink_reports = Arc::clone(&ds4_reports);
    let sink_conn = Arc::clone(&ds4_connected);
    let sink_closed = Arc::clone(&ds4_closed);

    let mut bridge = DualSenseBtMicBridge::start_with_ports(
        &cfg,
        ev_tx,
        Some(aud_tx),
        Box::new(source),
        BtBridgeOptions {
            scan_interval: Duration::from_millis(20),
            read_timeout_ms: 20,
            clock: Arc::new(move || *clock_clone.lock().unwrap()),
            decoder_factory: Arc::new(move || {
                Ok(Box::new(FakeOpusDecoder {
                    frames_decoded: Arc::clone(&dec_counter),
                }))
            }),
            ds4_sink_factory: Arc::new(move || {
                Box::new(FakeDs4Sink {
                    reports: Arc::clone(&sink_reports),
                    connected: Arc::clone(&sink_conn),
                    closed: Arc::clone(&sink_closed),
                })
            }),
        },
    )
    .unwrap();

    let mut events = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(3);
    while std::time::Instant::now() < deadline {
        if let Ok(ev) = ev_rx.recv_timeout(Duration::from_millis(30)) {
            match &ev {
                GamepadEvent::PttStart => {
                    assert!(bridge.start_mic());
                }
                GamepadEvent::PttCommit => {
                    bridge.stop_mic();
                }
                _ => {}
            }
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
                product_name: "DualSense（无线麦桥接）".to_string(),
                transport: DualSenseTransport::Bt0x31.as_str().to_string(),
                active_binding: "Mute 静音键".to_string(),
                untethered_detected: false,
            },
            GamepadEvent::PttStart,
            GamepadEvent::PttCommit,
            GamepadEvent::Disconnected,
        ]
    );

    // Exactly 5 clean gamepad reports reached ViGEmBus DS4; 0xD4 mic packets NEVER leaked!
    let reports = ds4_reports.lock().unwrap();
    assert_eq!(reports.len(), 5);
    let lx_vals: Vec<u8> = reports.iter().map(|r| r.thumb_lx).collect();
    assert_eq!(lx_vals, vec![0x11, 0x22, 0x33, 0x80, 0x80]);
    assert!(reports.iter().all(|r| (r.special & 0x04) == 0));

    // Verify 0x36 TX sent both mic ON (0x7F) and teardown OFF (0x7E).
    let tx_pkts = written.lock().unwrap();
    assert!(
        tx_pkts
            .iter()
            .any(|p| p[0] == 0x36 && p[4] == AUDIO_MASK_MIC_ON)
    );
    assert!(
        tx_pkts
            .iter()
            .any(|p| p[0] == 0x36 && p[4] == AUDIO_MASK_MIC_OFF)
    );

    // Verify any decoded PCM chunks are 160 samples @ 16 kHz with exact value 500.
    while let Ok(chunk) = aud_rx.try_recv() {
        assert_eq!(chunk.len(), MIC_OUTPUT_FRAME_SAMPLES);
        assert!(chunk.iter().all(|&s| s == 500));
    }

    assert!(ds4_connected.load(Ordering::SeqCst));
    assert!(ds4_closed.load(Ordering::SeqCst));
    assert!(closed.load(Ordering::SeqCst));
}

#[test]
fn bt_bridge_reports_graceful_error_when_opus_unavailable() {
    let clock_ms = Arc::new(Mutex::new(0.0));
    let written = Arc::new(Mutex::new(Vec::new()));
    let closed = Arc::new(AtomicBool::new(false));
    let handle = Arc::new(FakeDuplexHandle {
        script: Mutex::new(VecDeque::new()),
        clock_ms: Arc::clone(&clock_ms),
        written,
        closed: Arc::clone(&closed),
    });
    let source = FakeDuplexSource {
        handle: Mutex::new(Some(handle)),
    };
    let (ev_tx, ev_rx) = unbounded();
    let cfg = GamepadConfig {
        bt_mic_bridge: true,
        ..GamepadConfig::default()
    };

    let mut bridge = DualSenseBtMicBridge::start_with_ports(
        &cfg,
        ev_tx,
        None,
        Box::new(source),
        BtBridgeOptions {
            scan_interval: Duration::from_millis(20),
            read_timeout_ms: 20,
            clock: Arc::new(move || *clock_ms.lock().unwrap()),
            decoder_factory: Arc::new(|| {
                Err(BtBridgeError::OpusUnavailable(
                    "opus.dll not installed".into(),
                ))
            }),
            ds4_sink_factory: Arc::new(|| {
                Box::new(FakeDs4Sink {
                    reports: Arc::new(Mutex::new(Vec::new())),
                    connected: Arc::new(AtomicBool::new(false)),
                    closed: Arc::new(AtomicBool::new(false)),
                })
            }),
        },
    )
    .unwrap();

    let ev = ev_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("should receive BridgeError");
    bridge.stop();

    match ev {
        GamepadEvent::BridgeError(msg) => assert!(msg.contains("opus.dll")),
        other => panic!("expected BridgeError, got {other:?}"),
    }
    assert!(closed.load(Ordering::SeqCst));
}

#[test]
fn gamepad_service_disabled_and_validation() {
    let (ev_tx, _ev_rx) = unbounded();
    let cfg = GamepadConfig {
        enabled: false,
        ..GamepadConfig::default()
    };
    let mut svc = GamepadService::new(cfg, ev_tx, None);
    svc.start().unwrap();
    assert_eq!(svc.active_mode(), None);
    assert!(!svc.is_running());

    // Invalid binding rejected before starting.
    let bad = GamepadConfig {
        enabled: true,
        binding: "not_a_real_button".to_string(),
        ..GamepadConfig::default()
    };
    assert!(svc.reconfigure(bad).is_err());
    assert_eq!(svc.active_mode(), None);

    // Setting valid binding while stopped updates config cleanly.
    svc.set_binding("LB + RB").unwrap();
    assert_eq!(svc.config().binding, "l1+r1");
    let _ = GamepadMode::ReadOnlyHid;
    let _ = GamepadMode::BtMicBridge;
}
