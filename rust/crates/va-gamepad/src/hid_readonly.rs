//! Mode A: Shared read-only DualSense / DS5 Edge HID listener + DS5 Untethered avoidance.
//!
//! Strict safety invariants:
//! - Opens DualSense HID interfaces with STRICTLY `GENERIC_READ` and
//!   `FILE_SHARE_READ | FILE_SHARE_WRITE`.
//! - NEVER requests write access and NEVER sends any HID output report, leaving
//!   Steam Input, adaptive triggers, haptics, and Bluetooth radio stability untouched.
//! - Detects `DS5 Untethered` / Kopru via `CreateToolhelp32Snapshot` and automatically
//!   switches `mute` bindings to `untethered_fallback_binding` (default: `touchpad`).

use crate::protocol::{
    DualSenseTransport, GamepadConfig, GamepadEvent, GamepadStateMachine, ProtocolError,
    UNTETHERED_PROCESS_NAMES,
};
use crossbeam_channel::Sender;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// Discovered DualSense / DualSense Edge HID interface metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidDeviceInfo {
    pub path: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub name: String,
    pub input_length: usize,
    pub output_length: usize,
    pub is_bluetooth: bool,
}

/// Injectable read-only HID device handle (implemented for Win32 and unit-test fakes).
pub trait HidDeviceHandle: Send {
    /// Read one raw HID input report, returning `Ok(None)` on timeout.
    fn read(&mut self, timeout_ms: u32) -> io::Result<Option<Vec<u8>>>;

    /// Read calibration Feature Report `0x05` (read-only!) so Bluetooth DS5 upgrades
    /// from basic `0x01` to extended `0x31` input reports (which include the Mute bit).
    fn request_bt_extended_mode(&mut self) -> io::Result<bool>;
}

/// Injectable DualSense HID enumerator and read-only opener.
pub trait HidReportSource: Send + 'static {
    fn find_devices(&self) -> Vec<HidDeviceInfo>;
    fn open_readonly(&self, device: &HidDeviceInfo) -> io::Result<Box<dyn HidDeviceHandle>>;
}

/// Injectable clock for deterministic unit tests (milliseconds).
pub type ClockFn = Arc<dyn Fn() -> f64 + Send + Sync>;

/// Injectable process checker for `DS5 Untethered` detection.
pub type UntetheredCheckerFn = Arc<dyn Fn() -> bool + Send + Sync>;

/// Check whether any process whose executable name (case-insensitive) is in `names_lower`
/// is currently running on Windows using `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)`.
#[cfg(windows)]
pub fn is_any_process_running(names_lower: &[&str]) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    let Ok(snapshot) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return false;
    };
    if snapshot.is_invalid() {
        return false;
    }

    struct SnapshotGuard(windows::Win32::Foundation::HANDLE);
    impl Drop for SnapshotGuard {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
    let _guard = SnapshotGuard(snapshot);

    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_err() {
        return false;
    }
    loop {
        let len = entry
            .szExeFile
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..len])
            .trim()
            .to_ascii_lowercase();
        if names_lower.iter().any(|&target| target == name) {
            return true;
        }
        if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
            break;
        }
    }
    false
}

#[cfg(not(windows))]
pub fn is_any_process_running(_names_lower: &[&str]) -> bool {
    false
}

/// Return `true` if `DS5 Untethered` / Kopru is currently running.
pub fn is_ds5_untethered_running() -> bool {
    is_any_process_running(UNTETHERED_PROCESS_NAMES)
}

#[cfg(windows)]
pub(crate) mod win32_hid {
    use super::{HidDeviceHandle, HidDeviceInfo, HidReportSource};
    use crate::protocol::{SONY_VID, dualsense_product_name};
    use std::ffi::c_void;
    use std::io;
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, HDEVINFO, SP_DEVICE_INTERFACE_DATA,
        SP_DEVICE_INTERFACE_DETAIL_DATA_W, SetupDiDestroyDeviceInfoList,
        SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
    };
    use windows::Win32::Devices::HumanInterfaceDevice::{
        HIDD_ATTRIBUTES, HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData,
        HidD_GetAttributes, HidD_GetFeature, HidD_GetHidGuid, HidD_GetPreparsedData, HidP_GetCaps,
        PHIDP_PREPARSED_DATA,
    };
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GetLastError, HANDLE, WAIT_OBJECT_0,
        WAIT_TIMEOUT,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile,
    };
    use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
    use windows::core::{GUID, PCWSTR};

    pub(crate) struct HandleGuard(pub(crate) HANDLE);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub(crate) struct DevInfoGuard(pub(crate) HDEVINFO);

    impl Drop for DevInfoGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = SetupDiDestroyDeviceInfoList(self.0);
                }
            }
        }
    }

    pub(crate) fn encode_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Enumerate all device interface paths matching `class_guid`.
    pub(crate) fn enumerate_device_interface_paths(class_guid: &GUID) -> Vec<String> {
        let Ok(dev_info) = (unsafe {
            SetupDiGetClassDevsW(
                Some(class_guid),
                PCWSTR::null(),
                None,
                DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
            )
        }) else {
            return Vec::new();
        };
        if dev_info.is_invalid() {
            return Vec::new();
        }
        let _guard = DevInfoGuard(dev_info);

        let mut paths = Vec::new();
        let mut idx: u32 = 0;
        loop {
            let mut if_data = SP_DEVICE_INTERFACE_DATA {
                cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
                ..Default::default()
            };
            if unsafe { SetupDiEnumDeviceInterfaces(dev_info, None, class_guid, idx, &mut if_data) }
                .is_err()
            {
                break;
            }
            idx += 1;

            let mut required: u32 = 0;
            let _ = unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &if_data,
                    None,
                    0,
                    Some(&mut required),
                    None,
                )
            };
            if required <= 4 {
                continue;
            }

            let mut buf = vec![0u8; required as usize];
            let detail_ptr = buf.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;
            let cb_size = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
            unsafe {
                (*detail_ptr).cbSize = cb_size;
            }
            if unsafe {
                SetupDiGetDeviceInterfaceDetailW(
                    dev_info,
                    &if_data,
                    Some(detail_ptr),
                    required,
                    None,
                    None,
                )
            }
            .is_err()
            {
                continue;
            }

            // DevicePath starts immediately after the 4-byte `cbSize` DWORD.
            let wide_bytes = &buf[4..];
            let mut wide = Vec::with_capacity(wide_bytes.len() / 2);
            for &[lo, hi] in wide_bytes.as_chunks::<2>().0 {
                let unit = u16::from_le_bytes([lo, hi]);
                if unit == 0 {
                    break;
                }
                wide.push(unit);
            }
            if !wide.is_empty() {
                paths.push(String::from_utf16_lossy(&wide));
            }
        }
        paths
    }

    /// Perform an overlapped read on `handle` using pre-created manual-reset `event`.
    pub(crate) fn overlapped_read(
        handle: HANDLE,
        event: HANDLE,
        buf: &mut [u8],
        timeout_ms: u32,
    ) -> io::Result<Option<Vec<u8>>> {
        unsafe {
            let _ = ResetEvent(event);
        }
        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };
        let mut nread: u32 = 0;
        let read_res = unsafe { ReadFile(handle, Some(buf), Some(&mut nread), Some(&mut ov)) };
        if read_res.is_err() {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                return Err(io::Error::from_raw_os_error(err.0 as i32));
            }
            let wait = unsafe { WaitForSingleObject(event, timeout_ms) };
            if wait == WAIT_TIMEOUT {
                unsafe {
                    let _ = CancelIoEx(handle, Some(&ov));
                    let _ = GetOverlappedResult(handle, &ov, &mut nread, true);
                }
                return Ok(None);
            }
            if wait != WAIT_OBJECT_0 {
                return Err(io::Error::other(format!(
                    "HID WaitForSingleObject failed (0x{:08X})",
                    wait.0
                )));
            }
            unsafe { GetOverlappedResult(handle, &ov, &mut nread, false) }.map_err(|_| {
                let e = unsafe { GetLastError() };
                io::Error::from_raw_os_error(e.0 as i32)
            })?;
        }
        if nread == 0 {
            return Ok(None);
        }
        let count = (nread as usize).min(buf.len());
        Ok(Some(buf[..count].to_vec()))
    }

    /// Read Feature Report `0x05` (41 bytes) to ask BT DualSense to emit extended `0x31` reports.
    pub(crate) fn request_bt_extended_feature(handle: HANDLE) -> bool {
        let mut feat = [0u8; 41];
        feat[0] = 0x05;
        unsafe { HidD_GetFeature(handle, feat.as_mut_ptr() as *mut c_void, feat.len() as u32) }
            .as_bool()
    }

    /// Shared read-only overlapped Win32 HID handle.
    pub struct Win32ReadOnlyHidHandle {
        handle: HANDLE,
        event: HANDLE,
        buf: Vec<u8>,
    }

    // SAFETY: Win32 HANDLEs are kernel object references safe to transfer across threads;
    // all operations require `&mut self`, preventing concurrent unsynchronized access.
    unsafe impl Send for Win32ReadOnlyHidHandle {}

    impl Drop for Win32ReadOnlyHidHandle {
        fn drop(&mut self) {
            if !self.handle.is_invalid() && !self.handle.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = HANDLE::default();
            }
            if !self.event.is_invalid() && !self.event.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.event);
                }
                self.event = HANDLE::default();
            }
        }
    }

    impl HidDeviceHandle for Win32ReadOnlyHidHandle {
        fn read(&mut self, timeout_ms: u32) -> io::Result<Option<Vec<u8>>> {
            if self.handle.is_invalid() || self.handle.0.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "HID handle closed",
                ));
            }
            overlapped_read(self.handle, self.event, &mut self.buf, timeout_ms)
        }

        fn request_bt_extended_mode(&mut self) -> io::Result<bool> {
            if self.handle.is_invalid() || self.handle.0.is_null() {
                return Ok(false);
            }
            Ok(request_bt_extended_feature(self.handle))
        }
    }

    /// Win32 DualSense / DualSense Edge enumerator and strictly read-only opener.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Win32DualSenseSource;

    impl Win32DualSenseSource {
        pub fn enumerate_dualsense_devices() -> Vec<HidDeviceInfo> {
            let guid = unsafe { HidD_GetHidGuid() };
            let mut devices = Vec::new();

            for path in enumerate_device_interface_paths(&guid) {
                let wide_path = encode_wide_nul(&path);
                let Ok(handle) = (unsafe {
                    CreateFileW(
                        PCWSTR(wide_path.as_ptr()),
                        0,
                        FILE_SHARE_READ | FILE_SHARE_WRITE,
                        None,
                        OPEN_EXISTING,
                        FILE_FLAGS_AND_ATTRIBUTES(0),
                        None,
                    )
                }) else {
                    continue;
                };
                if handle.is_invalid() {
                    continue;
                }
                let _guard = HandleGuard(handle);

                let mut attrs = HIDD_ATTRIBUTES {
                    Size: std::mem::size_of::<HIDD_ATTRIBUTES>() as u32,
                    ..Default::default()
                };
                if !unsafe { HidD_GetAttributes(handle, &mut attrs) }.as_bool() {
                    continue;
                }
                if attrs.VendorID != SONY_VID {
                    continue;
                }
                let Some(name) = dualsense_product_name(attrs.ProductID) else {
                    continue;
                };

                let mut in_len: usize = 78;
                let mut out_len: usize = 0;
                let mut usage_page: u16 = 0;
                let mut usage: u16 = 0;
                let mut ppd = PHIDP_PREPARSED_DATA::default();
                if unsafe { HidD_GetPreparsedData(handle, &mut ppd) }.as_bool() {
                    let mut caps = HIDP_CAPS::default();
                    if unsafe { HidP_GetCaps(ppd, &mut caps) } == HIDP_STATUS_SUCCESS {
                        in_len = caps.InputReportByteLength as usize;
                        out_len = caps.OutputReportByteLength as usize;
                        usage_page = caps.UsagePage;
                        usage = caps.Usage;
                    }
                    unsafe {
                        let _ = HidD_FreePreparsedData(ppd);
                    }
                }

                // Only open the standard Gamepad HID collection (Generic Desktop / Game Pad).
                if usage_page != 0x01 || usage != 0x05 {
                    continue;
                }
                let is_bluetooth = in_len >= 78 || path.to_ascii_lowercase().contains("{00001124-");
                if out_len == 0 {
                    out_len = if is_bluetooth { 547 } else { 64 };
                }
                devices.push(HidDeviceInfo {
                    path,
                    vendor_id: attrs.VendorID,
                    product_id: attrs.ProductID,
                    name: name.to_string(),
                    input_length: in_len,
                    output_length: out_len,
                    is_bluetooth,
                });
            }
            devices
        }
    }

    impl HidReportSource for Win32DualSenseSource {
        fn find_devices(&self) -> Vec<HidDeviceInfo> {
            Self::enumerate_dualsense_devices()
        }

        fn open_readonly(&self, device: &HidDeviceInfo) -> io::Result<Box<dyn HidDeviceHandle>> {
            let wide_path = encode_wide_nul(&device.path);
            // STRICTLY GENERIC_READ + FILE_SHARE_READ | FILE_SHARE_WRITE (never write!).
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(wide_path.as_ptr()),
                    GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            }
            .map_err(|_| {
                let err = unsafe { GetLastError() };
                io::Error::from_raw_os_error(err.0 as i32)
            })?;
            if handle.is_invalid() {
                let err = unsafe { GetLastError() };
                return Err(io::Error::from_raw_os_error(err.0 as i32));
            }
            let event = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
                Ok(ev) if !ev.is_invalid() => ev,
                _ => {
                    let err = unsafe { GetLastError() };
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                    return Err(io::Error::from_raw_os_error(err.0 as i32));
                }
            };
            Ok(Box::new(Win32ReadOnlyHidHandle {
                handle,
                event,
                buf: vec![0u8; device.input_length.max(64)],
            }))
        }
    }
}

#[cfg(windows)]
pub use win32_hid::{Win32DualSenseSource, Win32ReadOnlyHidHandle};

#[cfg(not(windows))]
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32DualSenseSource;

#[cfg(not(windows))]
impl HidReportSource for Win32DualSenseSource {
    fn find_devices(&self) -> Vec<HidDeviceInfo> {
        Vec::new()
    }

    fn open_readonly(&self, _device: &HidDeviceInfo) -> io::Result<Box<dyn HidDeviceHandle>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台不支持 Windows DualSense HID 监听",
        ))
    }
}

/// Tuning parameters for [`ReadOnlyHidWatcher`] (mostly used by deterministic tests).
#[derive(Clone)]
pub struct WatcherOptions {
    pub scan_interval: Duration,
    pub read_timeout_ms: u32,
    pub untethered_check_interval_ms: f64,
    pub clock: ClockFn,
    pub untethered_checker: UntetheredCheckerFn,
}

impl Default for WatcherOptions {
    fn default() -> Self {
        let start = Instant::now();
        Self {
            scan_interval: Duration::from_millis(1500),
            read_timeout_ms: 200,
            untethered_check_interval_ms: 2000.0,
            clock: Arc::new(move || start.elapsed().as_secs_f64() * 1000.0),
            untethered_checker: Arc::new(is_ds5_untethered_running),
        }
    }
}

struct SharedWatcherState {
    sm: GamepadStateMachine,
    last_untethered_check_ms: f64,
}

/// Mode A background hot-plug listener pushing [`GamepadEvent`] onto a bounded/unbounded channel.
pub struct ReadOnlyHidWatcher {
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedWatcherState>>,
    event_tx: Sender<GamepadEvent>,
    untethered_checker: UntetheredCheckerFn,
    clock: ClockFn,
    thread: Option<JoinHandle<()>>,
}

impl ReadOnlyHidWatcher {
    /// Start a watcher backed by the real Win32 read-only HID enumerator.
    pub fn start_win32(
        config: &GamepadConfig,
        event_tx: Sender<GamepadEvent>,
    ) -> Result<Self, ProtocolError> {
        Self::start_with_source(
            config,
            event_tx,
            Box::new(Win32DualSenseSource),
            WatcherOptions::default(),
        )
    }

    /// Start a watcher with an injectable [`HidReportSource`] and [`WatcherOptions`].
    pub fn start_with_source(
        config: &GamepadConfig,
        event_tx: Sender<GamepadEvent>,
        source: Box<dyn HidReportSource>,
        options: WatcherOptions,
    ) -> Result<Self, ProtocolError> {
        let mut sm = GamepadStateMachine::new(config)?;
        let now_ms = (options.clock)();
        if sm.configured_binding().iter().any(|b| b == "mute") {
            let untethered_now = (options.untethered_checker)();
            let _ = sm.apply_untethered_status(untethered_now);
        }

        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(SharedWatcherState {
            sm,
            last_untethered_check_ms: now_ms,
        }));

        let thread_stop = Arc::clone(&stop);
        let thread_shared = Arc::clone(&shared);
        let thread_tx = event_tx.clone();
        let thread_clock = Arc::clone(&options.clock);
        let thread_checker = Arc::clone(&options.untethered_checker);
        let scan_interval = options.scan_interval.max(Duration::from_millis(10));
        let read_timeout_ms = options.read_timeout_ms.max(10);
        let check_interval_ms = options.untethered_check_interval_ms.max(50.0);

        let handle = thread::Builder::new()
            .name("dualsense-ro-hid".to_string())
            .spawn(move || {
                run_watcher_loop(
                    source,
                    thread_stop,
                    thread_shared,
                    thread_tx,
                    thread_clock,
                    thread_checker,
                    scan_interval,
                    read_timeout_ms,
                    check_interval_ms,
                );
            })
            .expect("failed to spawn dualsense-ro-hid thread");

        Ok(Self {
            stop,
            shared,
            event_tx,
            untethered_checker: options.untethered_checker,
            clock: options.clock,
            thread: Some(handle),
        })
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|h| !h.is_finished())
    }

    pub fn set_nav_active(&self, active: bool) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.sm.set_nav_active(active);
        }
    }

    pub fn notify_recording_ended(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            guard.sm.sync_external_inactive();
        }
    }

    pub fn active_binding_label(&self) -> String {
        self.shared
            .lock()
            .map(|g| g.sm.active_binding_label())
            .unwrap_or_default()
    }

    pub fn untethered_detected(&self) -> bool {
        self.shared
            .lock()
            .map(|g| g.sm.untethered_detected())
            .unwrap_or(false)
    }

    /// Hot-swap the configured binding without closing the HID handle.
    pub fn set_binding(&self, spec: &str) -> Result<(), ProtocolError> {
        let untethered_now = (self.untethered_checker)();
        let now_ms = (self.clock)();
        let events = {
            let mut guard = self.shared.lock().expect("watcher mutex poisoned");
            guard.last_untethered_check_ms = now_ms;
            guard.sm.set_configured_binding(spec, untethered_now)?
        };
        for ev in events {
            let _ = self.event_tx.send(ev);
        }
        Ok(())
    }

    /// Signal the background thread to stop and join it cleanly.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for ReadOnlyHidWatcher {
    fn drop(&mut self) {
        self.stop();
    }
}

fn sleep_interruptible(stop: &AtomicBool, dur: Duration) {
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        let step = (deadline - now).min(Duration::from_millis(25));
        thread::sleep(step);
    }
}

fn refresh_untethered_binding(
    shared: &Mutex<SharedWatcherState>,
    checker: &UntetheredCheckerFn,
    tx: &Sender<GamepadEvent>,
    now_ms: f64,
    check_interval_ms: f64,
    force: bool,
) {
    let should_check = {
        let guard = shared.lock().expect("watcher mutex poisoned");
        let has_mute = guard.sm.configured_binding().iter().any(|b| b == "mute");
        has_mute && (force || (now_ms - guard.last_untethered_check_ms) >= check_interval_ms)
    };
    if !should_check {
        return;
    }
    let untethered_now = checker();
    let events = {
        let mut guard = shared.lock().expect("watcher mutex poisoned");
        guard.last_untethered_check_ms = now_ms;
        guard.sm.apply_untethered_status(untethered_now)
    };
    for ev in events {
        let _ = tx.send(ev);
    }
}

#[allow(clippy::too_many_arguments)]
fn run_watcher_loop(
    source: Box<dyn HidReportSource>,
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedWatcherState>>,
    tx: Sender<GamepadEvent>,
    clock: ClockFn,
    checker: UntetheredCheckerFn,
    scan_interval: Duration,
    read_timeout_ms: u32,
    check_interval_ms: f64,
) {
    while !stop.load(Ordering::Relaxed) {
        refresh_untethered_binding(&shared, &checker, &tx, clock(), check_interval_ms, false);
        let mut devices = source.find_devices();
        if devices.is_empty() {
            sleep_interruptible(&stop, scan_interval);
            continue;
        }
        // Prefer wired / virtual USB DualSense (64B 0x01) over Bluetooth when both exist.
        devices.sort_by_key(|d| d.is_bluetooth);
        let dev = devices.remove(0);

        let Ok(mut handle) = source.open_readonly(&dev) else {
            sleep_interruptible(&stop, scan_interval);
            continue;
        };

        refresh_untethered_binding(&shared, &checker, &tx, clock(), check_interval_ms, true);

        let is_bt_dev = dev.is_bluetooth || dev.input_length >= 78;
        let transport_label = if is_bt_dev {
            DualSenseTransport::Bt0x31.as_str()
        } else {
            DualSenseTransport::Usb0x01.as_str()
        };
        let (active_binding, untethered_detected) = {
            let guard = shared.lock().expect("watcher mutex poisoned");
            (
                guard.sm.active_binding_label(),
                guard.sm.untethered_detected(),
            )
        };
        let _ = tx.send(GamepadEvent::Connected {
            product_name: dev.name.clone(),
            transport: transport_label.to_string(),
            active_binding,
            untethered_detected,
        });

        let mut bt_upgrade_attempted = false;
        if is_bt_dev {
            bt_upgrade_attempted = true;
            let _ = handle.request_bt_extended_mode();
        }

        while !stop.load(Ordering::Relaxed) {
            let raw = match handle.read(read_timeout_ms) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    refresh_untethered_binding(
                        &shared,
                        &checker,
                        &tx,
                        clock(),
                        check_interval_ms,
                        false,
                    );
                    continue;
                }
                Err(_) => break,
            };

            let now_ms = clock();
            refresh_untethered_binding(&shared, &checker, &tx, now_ms, check_interval_ms, false);

            let (parsed_transport, events) = {
                let mut guard = shared.lock().expect("watcher mutex poisoned");
                match guard.sm.update_report(&raw, true, Some(is_bt_dev), now_ms) {
                    Some((buttons, evs)) => (Some(buttons.transport), evs),
                    None => (None, Vec::new()),
                }
            };

            if parsed_transport == Some(DualSenseTransport::Bt0x01) && !bt_upgrade_attempted {
                bt_upgrade_attempted = true;
                let _ = handle.request_bt_extended_mode();
            }

            for ev in events {
                let _ = tx.send(ev);
            }
        }

        drop(handle);
        let cancel_events = {
            let mut guard = shared.lock().expect("watcher mutex poisoned");
            guard.sm.reset()
        };
        for ev in cancel_events {
            let _ = tx.send(ev);
        }
        let _ = tx.send(GamepadEvent::Disconnected);

        if !stop.load(Ordering::Relaxed) {
            sleep_interruptible(&stop, scan_interval);
        }
    }
}
