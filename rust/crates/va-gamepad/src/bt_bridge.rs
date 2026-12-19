//! Mode B: DualSense Bluetooth built-in mic (0x36 TX / 0x31 0xD4 Opus RX) +
//! Win32 `DeviceIoControl` ViGEmBus virtual DS4 bridge.
//!
//! Shares the exact same [`GamepadStateMachine`] from `protocol.rs` as Mode A so PTT
//! and Dynamic Island navigation behave identically across both modes.

use crate::hid_readonly::{
    ClockFn, HidDeviceInfo, Win32DualSenseSource, is_any_process_running, is_ds5_untethered_running,
};
use crate::protocol::{
    DualSenseTransport, GamepadConfig, GamepadEvent, GamepadStateMachine, ProtocolError,
    TouchpadTapHoldRouter, crc32_ieee, parse_binding, parse_dualsense_report,
    verify_bt_input_crc32,
};
use crossbeam_channel::Sender;
use libloading::{Library, Symbol};
use std::ffi::c_void;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// DualSense Bluetooth 0x36 / 0x31 Opus audio protocol constants
// ---------------------------------------------------------------------------

pub const REPORT_36_SIZE: usize = 398;
pub const STATE_SNAP_SIZE: usize = 63;
pub const MIC_TOC: u8 = 0xD4;
pub const MIC_OPUS_BYTES: usize = 71;
pub const MIC_OPUS_RATE: u32 = 48_000;
pub const MIC_OPUS_FRAME_SAMPLES: usize = 480; // 10 ms @ 48 kHz
pub const MIC_OUTPUT_RATE: u32 = 16_000;
pub const MIC_OUTPUT_FRAME_SAMPLES: usize = 160; // 10 ms @ 16 kHz (3:1 decimation)
pub const MIC_DEFAULT_VOLUME: u8 = 0x30;
pub const AUDIO_MASK_MIC_ON: u8 = 0x7F; // Bit 7 reserved=0, Bit 0 = controller mic ON
pub const AUDIO_MASK_MIC_OFF: u8 = 0x7E; // Bit 7 reserved=0, Bit 0 = controller mic OFF
/// Exact 512 / 48000 s cadence (93.75 Hz, ~10.667 ms).
pub const TX_INTERVAL_NANOS: u64 = 10_666_667;

const STATE_SNAPSHOT: [u8; STATE_SNAP_SIZE] = [
    0xFD, 0xE3, 0x00, 0x00, 0x7F, 0x64, 0x00, 0x09, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0A, 0x04, 0, 0, 0, 0x01, 0x00, 0x00,
    0x00, 0xFF, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

/// ViGEmBus kernel IOCTL constants (matching `core/ds5_bt_audio.py`).
pub const FILE_DEVICE_BUS_EXTENDER: u32 = 0x0000_002A;

pub const fn vigem_ctl(func: u32, access: u32) -> u32 {
    (FILE_DEVICE_BUS_EXTENDER << 16) | (access << 14) | (func << 2)
}

pub const IOCTL_VIGEM_PLUGIN_TARGET: u32 = vigem_ctl(0x801, 2);
pub const IOCTL_VIGEM_UNPLUG_TARGET: u32 = vigem_ctl(0x802, 2);
pub const IOCTL_VIGEM_CHECK_VERSION: u32 = vigem_ctl(0x803, 2);
pub const IOCTL_VIGEM_WAIT_DEVICE_READY: u32 = vigem_ctl(0x804, 2);
pub const IOCTL_DS4_SUBMIT_REPORT: u32 = vigem_ctl(0xA03, 2);
pub const VIGEM_COMMON_VERSION: u32 = 0x0001;
pub const VIGEM_TARGET_DS4_WIRED: u32 = 2;
pub const DS4_VID: u16 = 0x054C;
pub const DS4_PID: u16 = 0x09CC;

/// Errors returned by the Mode B BT mic + ViGEmBus bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BtBridgeError {
    Protocol(ProtocolError),
    OpusUnavailable(String),
    OpusDecodeFailed(i32),
    ViGEmUnavailable(String),
    Io(String),
}

impl fmt::Display for BtBridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol(err) => err.fmt(f),
            Self::OpusUnavailable(msg) => write!(f, "Opus 解码器不可用：{msg}"),
            Self::OpusDecodeFailed(code) => write!(f, "Opus 解码失败（错误码 {code}）"),
            Self::ViGEmUnavailable(msg) => write!(f, "ViGEmBus 不可用：{msg}"),
            Self::Io(msg) => write!(f, "HID/驱动 IO 错误：{msg}"),
        }
    }
}

impl std::error::Error for BtBridgeError {}

impl From<ProtocolError> for BtBridgeError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

impl From<io::Error> for BtBridgeError {
    fn from(value: io::Error) -> Self {
        Self::Io(value.to_string())
    }
}

// ---------------------------------------------------------------------------
// Pure protocol helpers
// ---------------------------------------------------------------------------

/// Build a 398-byte DualSense BT `0x36` output report toggling microphone duplex transport.
///
/// Appends IEEE 802.3 CRC-32 with Sony's `0xA2` output report seed at bytes `394..398`.
pub fn build_0x36_mic_report(
    seq: u8,
    counter: u8,
    mic_enable: bool,
    mic_volume: u8,
) -> [u8; REPORT_36_SIZE] {
    let mut pkt = [0u8; REPORT_36_SIZE];
    pkt[0] = 0x36;
    pkt[1] = (seq & 0x0F) << 4;

    // Sub-packet 0x11: audio section config mask (bit 7 clear; bit 0 = mic duplex).
    pkt[2] = 0x11 | 0x80;
    pkt[3] = 7;
    pkt[4] = if mic_enable {
        AUDIO_MASK_MIC_ON
    } else {
        AUDIO_MASK_MIC_OFF
    };
    pkt[5] = 64;
    pkt[6] = 64;
    pkt[7] = 64;
    pkt[8] = 64;
    pkt[9] = 64;
    pkt[10] = counter;

    // Sub-packet 0x10: controller state snapshot (unmute/mute mic cleanly).
    pkt[11] = 0x10 | 0x80;
    pkt[12] = STATE_SNAP_SIZE as u8;
    pkt[13..13 + STATE_SNAP_SIZE].copy_from_slice(&STATE_SNAPSHOT);
    if mic_enable {
        pkt[13 + 6] = mic_volume.min(0x7F);
        pkt[13 + 9] = 0x00; // clear power_save mic-mute bit (0x10)
    }

    let crc = crc32_ieee(Some(0xA2), &pkt[..REPORT_36_SIZE - 4]);
    pkt[REPORT_36_SIZE - 4..].copy_from_slice(&crc.to_le_bytes());
    pkt
}

/// Extract the 71-byte 48 kHz mono Opus frame from a DualSense BT `0x31` mic report.
pub fn extract_mic_opus_frame(report: &[u8], verify_crc: bool) -> Option<[u8; MIC_OPUS_BYTES]> {
    if report.len() < 78 || report[0] != 0x31 {
        return None;
    }
    if (report[1] & 0x02) == 0 || report[3] != MIC_TOC {
        return None;
    }
    if verify_crc && !verify_bt_input_crc32(&report[..78]) {
        return None;
    }
    let mut frame = [0u8; MIC_OPUS_BYTES];
    frame.copy_from_slice(&report[3..3 + MIC_OPUS_BYTES]);
    Some(frame)
}

/// Clean DualShock 4 input snapshot converted from a DualSense HID report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ds4ReportState {
    pub thumb_lx: u8,
    pub thumb_ly: u8,
    pub thumb_rx: u8,
    pub thumb_ry: u8,
    pub buttons: u16,
    pub special: u8,
    pub trigger_l: u8,
    pub trigger_r: u8,
}

impl Default for Ds4ReportState {
    fn default() -> Self {
        Self {
            thumb_lx: 0x80,
            thumb_ly: 0x80,
            thumb_rx: 0x80,
            thumb_ry: 0x80,
            buttons: 0x0008, // D-Pad neutral (8), all buttons released
            special: 0x00,   // bit0=PS, bit1=Touchpad (Mute stripped!)
            trigger_l: 0x00,
            trigger_r: 0x00,
        }
    }
}

/// Convert a clean DualSense BT `0x31` or USB/BT `0x01` report into a DS4 snapshot.
///
/// Returns `None` for `0xD4`/audio-tagged `0x31` mic frames or invalid reports so mic bytes
/// can NEVER leak into the virtual DS4 controller!
pub fn ds5_report_to_ds4(
    report: &[u8],
    verify_crc: bool,
    is_bluetooth: Option<bool>,
) -> Option<Ds4ReportState> {
    let n = report.len();
    if n < 10 {
        return None;
    }
    let rid = report[0];
    match rid {
        0x31 => {
            if n < 12 || (report[1] & 0x02) != 0 {
                return None;
            }
            if verify_crc && n >= 78 && !verify_bt_input_crc32(&report[..78]) {
                return None;
            }
            Some(Ds4ReportState {
                thumb_lx: report[2],
                thumb_ly: report[3],
                thumb_rx: report[4],
                thumb_ry: report[5],
                buttons: u16::from(report[9]) | (u16::from(report[10]) << 8),
                special: report[11] & 0x03, // PS & Touchpad only; strip Mute (0x04)
                trigger_l: report[6],
                trigger_r: report[7],
            })
        }
        0x01 => {
            let bt_mode = is_bluetooth.unwrap_or(n != 64);
            if !bt_mode && n >= 64 {
                Some(Ds4ReportState {
                    thumb_lx: report[1],
                    thumb_ly: report[2],
                    thumb_rx: report[3],
                    thumb_ry: report[4],
                    buttons: u16::from(report[8]) | (u16::from(report[9]) << 8),
                    special: report[10] & 0x03,
                    trigger_l: report[5],
                    trigger_r: report[6],
                })
            } else {
                Some(Ds4ReportState {
                    thumb_lx: report[1],
                    thumb_ly: report[2],
                    thumb_rx: report[3],
                    thumb_ry: report[4],
                    buttons: u16::from(report[5]) | (u16::from(report[6]) << 8),
                    special: report[7] & 0x03,
                    trigger_l: report[8],
                    trigger_r: report[9],
                })
            }
        }
        _ => None,
    }
}

/// Pure Rust 3:1 anti-aliasing low-pass FIR decimation from 48 kHz mono `i16` to 16 kHz mono `i16`.
///
/// Uses the exact symmetric `[1, 2, 1] / 4` kernel centered on every 3rd sample from
/// `core/ds5_bt_audio.py`, preserving exact DC gain (`1.0`) while attenuating high frequencies
/// (`-6 dB` at 12 kHz, `-12 dB` at 16 kHz, complete null at 24 kHz) with zero phase distortion.
pub fn decimate_48k_to_16k_pcm16(pcm48k: &[i16]) -> Vec<i16> {
    let out_len = pcm48k.len() / 3;
    if out_len == 0 {
        return Vec::new();
    }
    let mut dst = Vec::with_capacity(out_len);
    for i in 0..out_len {
        let k = i * 3 + 1;
        let acc =
            i32::from(pcm48k[k - 1]) + (i32::from(pcm48k[k]) << 1) + i32::from(pcm48k[k + 1]) + 2;
        let val = (acc >> 2).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
        dst.push(val);
    }
    dst
}

/// Convert a Windows HID device interface path (`\\?\hid#...#{guid}`) to PnP InstanceId.
pub fn hid_path_to_instance_id(hid_path: &str) -> String {
    let text = hid_path
        .trim()
        .strip_prefix(r"\\?\")
        .unwrap_or(hid_path.trim());
    let parts: Vec<&str> = text.split('#').collect();
    if parts.len() >= 3 {
        parts[..3].join("\\").to_ascii_uppercase()
    } else {
        String::new()
    }
}

// ---------------------------------------------------------------------------
// Dynamic libopus loader via `libloading`
// ---------------------------------------------------------------------------

/// Injectable 48 kHz mono Opus frame decoder port.
pub trait OpusDecoderPort: Send {
    fn decode_frame(&mut self, packet: &[u8]) -> Result<Vec<i16>, BtBridgeError>;
}

type OpusDecoderCreateFn =
    unsafe extern "C" fn(fs: i32, channels: i32, error: *mut i32) -> *mut c_void;
type OpusDecodeFn = unsafe extern "C" fn(
    st: *mut c_void,
    data: *const u8,
    len: i32,
    pcm: *mut i16,
    frame_size: i32,
    decode_fec: i32,
) -> i32;
type OpusDecoderDestroyFn = unsafe extern "C" fn(st: *mut c_void);

/// Candidate DLL filenames searched for `libopus`.
pub const OPUS_DLL_NAMES: &[&str] = &["opus.dll", "libopus-0.dll", "libopus.dll"];

/// Build ordered search paths for `opus.dll` / `libopus-0.dll` / `libopus.dll`.
pub fn candidate_opus_dll_paths() -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for &name in OPUS_DLL_NAMES {
            candidates.push(dir.join(name));
        }
        let vendor_opus = dir.join("vendor").join("opus");
        for &name in OPUS_DLL_NAMES {
            candidates.push(vendor_opus.join(name));
        }
        if let Some(parent) = dir.parent() {
            for &name in OPUS_DLL_NAMES {
                candidates.push(parent.join(name));
            }
            let parent_vendor = parent.join("vendor").join("opus");
            for &name in OPUS_DLL_NAMES {
                candidates.push(parent_vendor.join(name));
            }
        }
    }
    for &name in OPUS_DLL_NAMES {
        candidates.push(PathBuf::from(name));
    }
    candidates
}

fn load_opus_library() -> Result<(Library, PathBuf), BtBridgeError> {
    let mut errors = Vec::new();
    for candidate in candidate_opus_dll_paths() {
        match unsafe { Library::new(&candidate) } {
            Ok(lib) => {
                let has_symbols = unsafe {
                    lib.get::<OpusDecoderCreateFn>(b"opus_decoder_create\0")
                        .is_ok()
                        && lib.get::<OpusDecodeFn>(b"opus_decode\0").is_ok()
                        && lib
                            .get::<OpusDecoderDestroyFn>(b"opus_decoder_destroy\0")
                            .is_ok()
                };
                if has_symbols {
                    return Ok((lib, candidate));
                }
                errors.push(format!(
                    "{}: 缺少 opus_decoder_* 导出符号",
                    candidate.display()
                ));
            }
            Err(err) => {
                errors.push(format!("{}: {err}", candidate.display()));
            }
        }
    }
    Err(BtBridgeError::OpusUnavailable(format!(
        "未找到 opus.dll / libopus-0.dll / libopus.dll（已尝试 {} 个候选路径）",
        errors.len()
    )))
}

/// Return `true` if a compatible `libopus` DLL can be loaded dynamically.
pub fn opus_decoder_available() -> bool {
    load_opus_library().is_ok()
}

/// 48 kHz mono Opus frame decoder backed by dynamically loaded `libopus`.
pub struct DynamicOpusDecoder {
    decoder: *mut c_void,
    decode_fn: OpusDecodeFn,
    destroy_fn: OpusDecoderDestroyFn,
    channels: usize,
    max_samples: usize,
    pcm_buf: Vec<i16>,
    library_path: PathBuf,
    // Kept alive for the lifetime of `decoder` and function pointers; dropped after `Drop::drop`.
    _lib: Library,
}

// SAFETY: An OpusDecoder instance is owned exclusively by this struct and all mutation
// happens through `&mut self`.
unsafe impl Send for DynamicOpusDecoder {}

impl DynamicOpusDecoder {
    /// Load `libopus` from standard search locations and create a 48 kHz mono decoder.
    pub fn new(sample_rate: u32, channels: u8) -> Result<Self, BtBridgeError> {
        let (lib, path) = load_opus_library()?;
        Self::from_loaded_library(lib, path, sample_rate, channels)
    }

    /// Load `libopus` from an explicit DLL path.
    pub fn from_library_path(
        path: impl AsRef<Path>,
        sample_rate: u32,
        channels: u8,
    ) -> Result<Self, BtBridgeError> {
        let path_buf = path.as_ref().to_path_buf();
        let lib = unsafe { Library::new(&path_buf) }.map_err(|e| {
            BtBridgeError::OpusUnavailable(format!("无法加载 {}：{e}", path_buf.display()))
        })?;
        Self::from_loaded_library(lib, path_buf, sample_rate, channels)
    }

    fn from_loaded_library(
        lib: Library,
        library_path: PathBuf,
        sample_rate: u32,
        channels: u8,
    ) -> Result<Self, BtBridgeError> {
        let (create_fn, decode_fn, destroy_fn) = unsafe {
            let c: Symbol<'_, OpusDecoderCreateFn> =
                lib.get(b"opus_decoder_create\0").map_err(|e| {
                    BtBridgeError::OpusUnavailable(format!("缺少 opus_decoder_create：{e}"))
                })?;
            let d: Symbol<'_, OpusDecodeFn> = lib
                .get(b"opus_decode\0")
                .map_err(|e| BtBridgeError::OpusUnavailable(format!("缺少 opus_decode：{e}")))?;
            let x: Symbol<'_, OpusDecoderDestroyFn> =
                lib.get(b"opus_decoder_destroy\0").map_err(|e| {
                    BtBridgeError::OpusUnavailable(format!("缺少 opus_decoder_destroy：{e}"))
                })?;
            (*c, *d, *x)
        };

        let mut err_code: i32 = 0;
        let decoder = unsafe { create_fn(sample_rate as i32, i32::from(channels), &mut err_code) };
        if err_code != 0 || decoder.is_null() {
            return Err(BtBridgeError::OpusUnavailable(format!(
                "opus_decoder_create 失败（错误码 {err_code}）"
            )));
        }

        let ch = usize::from(channels.max(1));
        Ok(Self {
            decoder,
            decode_fn,
            destroy_fn,
            channels: ch,
            max_samples: MIC_OPUS_FRAME_SAMPLES,
            pcm_buf: vec![0i16; MIC_OPUS_FRAME_SAMPLES * ch],
            library_path,
            _lib: lib,
        })
    }

    pub fn library_path(&self) -> &Path {
        &self.library_path
    }
}

impl OpusDecoderPort for DynamicOpusDecoder {
    fn decode_frame(&mut self, packet: &[u8]) -> Result<Vec<i16>, BtBridgeError> {
        if self.decoder.is_null() || packet.is_empty() {
            return Ok(Vec::new());
        }
        let decoded_samples = unsafe {
            (self.decode_fn)(
                self.decoder,
                packet.as_ptr(),
                packet.len() as i32,
                self.pcm_buf.as_mut_ptr(),
                self.max_samples as i32,
                0,
            )
        };
        if decoded_samples < 0 {
            return Err(BtBridgeError::OpusDecodeFailed(decoded_samples));
        }
        let total = (decoded_samples as usize) * self.channels;
        Ok(self.pcm_buf[..total.min(self.pcm_buf.len())].to_vec())
    }
}

impl Drop for DynamicOpusDecoder {
    fn drop(&mut self) {
        if !self.decoder.is_null() {
            unsafe {
                (self.destroy_fn)(self.decoder);
            }
            self.decoder = std::ptr::null_mut();
        }
    }
}

// ---------------------------------------------------------------------------
// ViGEmBus C ABI structs & injectable virtual DS4 / duplex HID ports
// ---------------------------------------------------------------------------

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VigemCheckVersion {
    pub size: u32,
    pub version: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VigemPluginTarget {
    pub size: u32,
    pub serial_no: u32,
    pub target_type: u32,
    pub vendor_id: u16,
    pub product_id: u16,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VigemUnplugTarget {
    pub size: u32,
    pub serial_no: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct VigemWaitReady {
    pub size: u32,
    pub serial_no: u32,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ds4ReportC {
    pub thumb_lx: u8,
    pub thumb_ly: u8,
    pub thumb_rx: u8,
    pub thumb_ry: u8,
    pub buttons: u16,
    pub special: u8,
    pub trigger_l: u8,
    pub trigger_r: u8,
}

impl From<Ds4ReportState> for Ds4ReportC {
    fn from(s: Ds4ReportState) -> Self {
        Self {
            thumb_lx: s.thumb_lx,
            thumb_ly: s.thumb_ly,
            thumb_rx: s.thumb_rx,
            thumb_ry: s.thumb_ry,
            buttons: s.buttons,
            special: s.special,
            trigger_l: s.trigger_l,
            trigger_r: s.trigger_r,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ds4SubmitReportC {
    pub size: u32,
    pub serial_no: u32,
    pub report: Ds4ReportC,
}

impl Ds4SubmitReportC {
    pub const fn new(serial_no: u32, state: Ds4ReportState) -> Self {
        Self {
            size: std::mem::size_of::<Self>() as u32,
            serial_no,
            report: Ds4ReportC {
                thumb_lx: state.thumb_lx,
                thumb_ly: state.thumb_ly,
                thumb_rx: state.thumb_rx,
                thumb_ry: state.thumb_ry,
                buttons: state.buttons,
                special: state.special,
                trigger_l: state.trigger_l,
                trigger_r: state.trigger_r,
            },
        }
    }
}

/// Injectable virtual DualShock 4 sink (backed by ViGEmBus in production).
pub trait VirtualDs4Sink: Send {
    fn connect(&mut self) -> Result<(), BtBridgeError>;
    fn submit(&mut self, state: Ds4ReportState) -> bool;
    fn close(&mut self);
}

/// Injectable full-duplex HID handle for BT DualSense (`0x31` RX + `0x36` TX).
///
/// Split into a reader handle and a cloneable/thread-safe writer so the 93.75 Hz TX thread
/// and 530 Hz RX thread never contend on the read lock.
pub trait HidDuplexHandle: Send + Sync {
    fn read(&self, timeout_ms: u32) -> io::Result<Option<Vec<u8>>>;
    fn write_report(&self, report: &[u8]) -> io::Result<bool>;
    fn request_bt_extended_mode(&self) -> io::Result<bool>;
    fn close(&self);
}

/// Injectable enumerator/opener for full-duplex DualSense HID handles.
pub trait HidDuplexSource: Send + 'static {
    fn find_devices(&self) -> Vec<HidDeviceInfo>;
    fn open_duplex(&self, device: &HidDeviceInfo) -> io::Result<Arc<dyn HidDuplexHandle>>;
}

/// Factory creating an [`OpusDecoderPort`] upon controller connect.
pub type OpusDecoderFactory =
    Arc<dyn Fn() -> Result<Box<dyn OpusDecoderPort>, BtBridgeError> + Send + Sync>;

/// Factory creating a [`VirtualDs4Sink`] upon controller connect.
pub type VirtualDs4SinkFactory = Arc<dyn Fn() -> Box<dyn VirtualDs4Sink> + Send + Sync>;

// ---------------------------------------------------------------------------
// Win32 ViGEmBus + Duplex HID implementation
// ---------------------------------------------------------------------------

#[cfg(windows)]
mod win32_bridge {
    use super::*;
    use crate::hid_readonly::win32_hid::{
        encode_wide_nul, enumerate_device_interface_paths, overlapped_read,
        request_bt_extended_feature,
    };
    use windows::Win32::Devices::HumanInterfaceDevice::{
        HIDP_CAPS, HIDP_STATUS_SUCCESS, HidD_FreePreparsedData, HidD_GetPreparsedData,
        HidP_GetCaps, PHIDP_PREPARSED_DATA,
    };
    use windows::Win32::Foundation::{
        CloseHandle, ERROR_IO_PENDING, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        WAIT_OBJECT_0,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FILE_FLAG_OVERLAPPED, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING, WriteFile,
    };
    use windows::Win32::System::IO::{
        CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
    };
    use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
    use windows::core::{GUID, PCWSTR};

    /// `GUID_DEVINTERFACE_BUSENUM_VIGEM` (`{96E42B22-F5E9-42F8-B043-ED0F932F014F}`).
    pub const GUID_DEVINTERFACE_BUSENUM_VIGEM: GUID = GUID::from_values(
        0x96E4_2B22,
        0xF5E9,
        0x42F8,
        [0xB0, 0x43, 0xED, 0x0F, 0x93, 0x2F, 0x01, 0x4F],
    );

    pub fn find_vigem_bus_path() -> Option<String> {
        enumerate_device_interface_paths(&GUID_DEVINTERFACE_BUSENUM_VIGEM)
            .into_iter()
            .next()
    }

    /// Return `true` if Nefarius ViGEmBus kernel driver is present.
    pub fn vigem_bus_available() -> bool {
        find_vigem_bus_path().is_some()
    }

    /// Native Win32 `DeviceIoControl` client talking directly to Nefarius ViGEmBus.
    pub struct Win32ViGEmDs4Sink {
        serial_no: u32,
        handle: HANDLE,
        plugged: bool,
    }

    // SAFETY: Win32 HANDLE owned exclusively by this struct; all methods require `&mut self`.
    unsafe impl Send for Win32ViGEmDs4Sink {}

    impl Win32ViGEmDs4Sink {
        pub const fn new(serial_no: u32) -> Self {
            Self {
                serial_no,
                handle: HANDLE(std::ptr::null_mut()),
                plugged: false,
            }
        }

        fn ioctl_in<T>(&self, code: u32, payload: &T) -> io::Result<()> {
            let mut returned: u32 = 0;
            unsafe {
                DeviceIoControl(
                    self.handle,
                    code,
                    Some(payload as *const T as *const c_void),
                    std::mem::size_of::<T>() as u32,
                    None,
                    0,
                    Some(&mut returned),
                    None,
                )
            }
            .map_err(|_| {
                let err = unsafe { GetLastError() };
                io::Error::from_raw_os_error(err.0 as i32)
            })
        }
    }

    impl Default for Win32ViGEmDs4Sink {
        fn default() -> Self {
            Self::new(1)
        }
    }

    impl VirtualDs4Sink for Win32ViGEmDs4Sink {
        fn connect(&mut self) -> Result<(), BtBridgeError> {
            if self.plugged {
                return Ok(());
            }
            let path = find_vigem_bus_path().ok_or_else(|| {
                BtBridgeError::ViGEmUnavailable("未检测到 ViGEmBus 虚拟手柄驱动".into())
            })?;
            let wide = encode_wide_nul(&path);
            let handle = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAGS_AND_ATTRIBUTES(0),
                    None,
                )
            }
            .map_err(|_| {
                let err = unsafe { GetLastError() };
                BtBridgeError::ViGEmUnavailable(format!("无法打开 ViGEmBus（WinError {}）", err.0))
            })?;
            if handle.is_invalid() {
                let err = unsafe { GetLastError() };
                return Err(BtBridgeError::ViGEmUnavailable(format!(
                    "无法打开 ViGEmBus（WinError {}）",
                    err.0
                )));
            }
            self.handle = handle;

            let setup_res = (|| -> Result<(), BtBridgeError> {
                let cv = VigemCheckVersion {
                    size: std::mem::size_of::<VigemCheckVersion>() as u32,
                    version: VIGEM_COMMON_VERSION,
                };
                self.ioctl_in(IOCTL_VIGEM_CHECK_VERSION, &cv).map_err(|_| {
                    BtBridgeError::ViGEmUnavailable("ViGEmBus 驱动版本不兼容".into())
                })?;

                let pl = VigemPluginTarget {
                    size: std::mem::size_of::<VigemPluginTarget>() as u32,
                    serial_no: self.serial_no,
                    target_type: VIGEM_TARGET_DS4_WIRED,
                    vendor_id: DS4_VID,
                    product_id: DS4_PID,
                };
                self.ioctl_in(IOCTL_VIGEM_PLUGIN_TARGET, &pl).map_err(|e| {
                    BtBridgeError::ViGEmUnavailable(format!("ViGEmBus 创建虚拟 DS4 失败：{e}"))
                })?;

                let wr = VigemWaitReady {
                    size: std::mem::size_of::<VigemWaitReady>() as u32,
                    serial_no: self.serial_no,
                };
                let _ = self.ioctl_in(IOCTL_VIGEM_WAIT_DEVICE_READY, &wr);

                // Brief settle for Windows HID class driver to arm initial read IRP.
                thread::sleep(Duration::from_millis(150));
                self.plugged = true;
                let _ = self.submit(Ds4ReportState::default());
                Ok(())
            })();

            if let Err(err) = setup_res {
                self.close();
                return Err(err);
            }
            Ok(())
        }

        fn submit(&mut self, state: Ds4ReportState) -> bool {
            if !self.plugged || self.handle.is_invalid() || self.handle.0.is_null() {
                return false;
            }
            let sr = Ds4SubmitReportC::new(self.serial_no, state);
            self.ioctl_in(IOCTL_DS4_SUBMIT_REPORT, &sr).is_ok()
        }

        fn close(&mut self) {
            if !self.handle.is_invalid() && !self.handle.0.is_null() {
                if self.plugged {
                    let up = VigemUnplugTarget {
                        size: std::mem::size_of::<VigemUnplugTarget>() as u32,
                        serial_no: self.serial_no,
                    };
                    let _ = self.ioctl_in(IOCTL_VIGEM_UNPLUG_TARGET, &up);
                }
                unsafe {
                    let _ = CloseHandle(self.handle);
                }
                self.handle = HANDLE(std::ptr::null_mut());
                self.plugged = false;
            }
        }
    }

    impl Drop for Win32ViGEmDs4Sink {
        fn drop(&mut self) {
            self.close();
        }
    }

    struct DuplexReadSide {
        handle: HANDLE,
        event: HANDLE,
        buf: Vec<u8>,
    }

    struct DuplexWriteSide {
        handle: HANDLE,
        event: HANDLE,
        out_len: usize,
    }

    // SAFETY: Each side is guarded by its own `Mutex`, preventing concurrent unsynchronized use.
    unsafe impl Send for DuplexReadSide {}
    unsafe impl Send for DuplexWriteSide {}

    /// Separate overlapped Win32 read/write HID handles for BT DualSense.
    pub struct Win32DuplexHandle {
        read_side: Mutex<DuplexReadSide>,
        write_side: Mutex<DuplexWriteSide>,
    }

    impl Win32DuplexHandle {
        fn new(
            h_read: HANDLE,
            h_write: HANDLE,
            input_len: usize,
            output_len: usize,
        ) -> io::Result<Self> {
            let ev_read = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|_| io::Error::from_raw_os_error(unsafe { GetLastError() }.0 as i32))?;
            let ev_write = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
                Ok(ev) => ev,
                Err(_) => {
                    let err = unsafe { GetLastError() };
                    unsafe {
                        let _ = CloseHandle(ev_read);
                    }
                    return Err(io::Error::from_raw_os_error(err.0 as i32));
                }
            };
            Ok(Self {
                read_side: Mutex::new(DuplexReadSide {
                    handle: h_read,
                    event: ev_read,
                    buf: vec![0u8; input_len.max(64)],
                }),
                write_side: Mutex::new(DuplexWriteSide {
                    handle: h_write,
                    event: ev_write,
                    out_len: output_len.max(78),
                }),
            })
        }
    }

    impl HidDuplexHandle for Win32DuplexHandle {
        fn read(&self, timeout_ms: u32) -> io::Result<Option<Vec<u8>>> {
            let mut side = self.read_side.lock().expect("duplex read mutex poisoned");
            if side.handle.is_invalid() || side.handle.0.is_null() {
                return Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "HID read handle closed",
                ));
            }
            let handle = side.handle;
            let event = side.event;
            overlapped_read(handle, event, &mut side.buf, timeout_ms)
        }

        fn write_report(&self, report: &[u8]) -> io::Result<bool> {
            let side = self.write_side.lock().expect("duplex write mutex poisoned");
            if side.handle.is_invalid() || side.handle.0.is_null() {
                return Ok(false);
            }
            let mut padded = vec![0u8; side.out_len];
            let copy_len = report.len().min(side.out_len);
            padded[..copy_len].copy_from_slice(&report[..copy_len]);

            unsafe {
                let _ = ResetEvent(side.event);
            }
            let mut ov = OVERLAPPED {
                hEvent: side.event,
                ..Default::default()
            };
            let mut written: u32 = 0;
            let ok = unsafe {
                WriteFile(
                    side.handle,
                    Some(&padded),
                    Some(&mut written),
                    Some(&mut ov),
                )
            };
            if ok.is_err() {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Ok(false);
                }
                let wait = unsafe { WaitForSingleObject(side.event, 300) };
                if wait != WAIT_OBJECT_0 {
                    unsafe {
                        let _ = CancelIoEx(side.handle, Some(&ov));
                        let _ = GetOverlappedResult(side.handle, &ov, &mut written, true);
                    }
                    return Ok(false);
                }
                return Ok(
                    unsafe { GetOverlappedResult(side.handle, &ov, &mut written, false) }.is_ok(),
                );
            }
            Ok(true)
        }

        fn request_bt_extended_mode(&self) -> io::Result<bool> {
            let side = self.read_side.lock().expect("duplex read mutex poisoned");
            if side.handle.is_invalid() || side.handle.0.is_null() {
                return Ok(false);
            }
            Ok(request_bt_extended_feature(side.handle))
        }

        fn close(&self) {
            if let Ok(mut side) = self.read_side.lock() {
                if !side.handle.is_invalid() && !side.handle.0.is_null() {
                    unsafe {
                        let _ = CloseHandle(side.handle);
                    }
                    side.handle = HANDLE(std::ptr::null_mut());
                }
                if !side.event.is_invalid() && !side.event.0.is_null() {
                    unsafe {
                        let _ = CloseHandle(side.event);
                    }
                    side.event = HANDLE(std::ptr::null_mut());
                }
            }
            if let Ok(mut side) = self.write_side.lock() {
                if !side.handle.is_invalid() && !side.handle.0.is_null() {
                    unsafe {
                        let _ = CloseHandle(side.handle);
                    }
                    side.handle = HANDLE(std::ptr::null_mut());
                }
                if !side.event.is_invalid() && !side.event.0.is_null() {
                    unsafe {
                        let _ = CloseHandle(side.event);
                    }
                    side.event = HANDLE(std::ptr::null_mut());
                }
            }
        }
    }

    impl Drop for Win32DuplexHandle {
        fn drop(&mut self) {
            self.close();
        }
    }

    /// Win32 full-duplex enumerator & opener for Bluetooth DualSense.
    #[derive(Debug, Default, Clone, Copy)]
    pub struct Win32DualSenseDuplexSource;

    impl HidDuplexSource for Win32DualSenseDuplexSource {
        fn find_devices(&self) -> Vec<HidDeviceInfo> {
            Win32DualSenseSource::enumerate_dualsense_devices()
        }

        fn open_duplex(&self, device: &HidDeviceInfo) -> io::Result<Arc<dyn HidDuplexHandle>> {
            let wide = encode_wide_nul(&device.path);
            let h_read = unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    GENERIC_READ.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            }
            .map_err(|_| io::Error::from_raw_os_error(unsafe { GetLastError() }.0 as i32))?;
            if h_read.is_invalid() {
                return Err(io::Error::from_raw_os_error(
                    unsafe { GetLastError() }.0 as i32,
                ));
            }

            let h_write = match unsafe {
                CreateFileW(
                    PCWSTR(wide.as_ptr()),
                    GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            } {
                Ok(h) if !h.is_invalid() => h,
                _ => {
                    let err = unsafe { GetLastError() };
                    unsafe {
                        let _ = CloseHandle(h_read);
                    }
                    return Err(io::Error::from_raw_os_error(err.0 as i32));
                }
            };

            let mut out_len = if device.is_bluetooth { 547 } else { 64 };
            let mut ppd = PHIDP_PREPARSED_DATA::default();
            if unsafe { HidD_GetPreparsedData(h_read, &mut ppd) }.as_bool() {
                let mut caps = HIDP_CAPS::default();
                if unsafe { HidP_GetCaps(ppd, &mut caps) } == HIDP_STATUS_SUCCESS
                    && caps.OutputReportByteLength > 0
                {
                    out_len = caps.OutputReportByteLength as usize;
                }
                unsafe {
                    let _ = HidD_FreePreparsedData(ppd);
                }
            }

            match Win32DuplexHandle::new(h_read, h_write, device.input_length, out_len) {
                Ok(h) => Ok(Arc::new(h)),
                Err(e) => {
                    unsafe {
                        let _ = CloseHandle(h_read);
                        let _ = CloseHandle(h_write);
                    }
                    Err(e)
                }
            }
        }
    }
}

#[cfg(windows)]
pub use win32_bridge::{
    GUID_DEVINTERFACE_BUSENUM_VIGEM, Win32DualSenseDuplexSource, Win32DuplexHandle,
    Win32ViGEmDs4Sink, find_vigem_bus_path, vigem_bus_available,
};

#[cfg(not(windows))]
pub fn vigem_bus_available() -> bool {
    false
}

#[cfg(not(windows))]
#[derive(Debug, Default)]
pub struct Win32ViGEmDs4Sink;

#[cfg(not(windows))]
impl VirtualDs4Sink for Win32ViGEmDs4Sink {
    fn connect(&mut self) -> Result<(), BtBridgeError> {
        Err(BtBridgeError::ViGEmUnavailable(
            "当前平台不支持 ViGEmBus".into(),
        ))
    }
    fn submit(&mut self, _state: Ds4ReportState) -> bool {
        false
    }
    fn close(&mut self) {}
}

#[cfg(not(windows))]
#[derive(Debug, Default, Clone, Copy)]
pub struct Win32DualSenseDuplexSource;

#[cfg(not(windows))]
impl HidDuplexSource for Win32DualSenseDuplexSource {
    fn find_devices(&self) -> Vec<HidDeviceInfo> {
        Vec::new()
    }
    fn open_duplex(&self, _device: &HidDeviceInfo) -> io::Result<Arc<dyn HidDuplexHandle>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "当前平台不支持 Windows DualSense HID 双工",
        ))
    }
}

/// Snapshot of runtime prerequisites for Mode B (`bt_mic_bridge`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtBridgePrerequisites {
    pub vigem_ok: bool,
    pub opus_ok: bool,
    pub steam_running: bool,
    pub untethered_running: bool,
}

/// Inspect local runtime prerequisites for Mode B (ViGEmBus driver, libopus DLL, Steam, Untethered).
pub fn check_bt_bridge_prerequisites() -> BtBridgePrerequisites {
    BtBridgePrerequisites {
        vigem_ok: vigem_bus_available(),
        opus_ok: opus_decoder_available(),
        steam_running: is_any_process_running(&["steam.exe"]),
        untethered_running: is_ds5_untethered_running(),
    }
}

// ---------------------------------------------------------------------------
// DualSenseBtMicBridge background service
// ---------------------------------------------------------------------------

/// Tuning and injectable factories for [`DualSenseBtMicBridge`].
#[derive(Clone)]
pub struct BtBridgeOptions {
    pub scan_interval: Duration,
    pub read_timeout_ms: u32,
    pub clock: ClockFn,
    pub decoder_factory: OpusDecoderFactory,
    pub ds4_sink_factory: VirtualDs4SinkFactory,
}

impl Default for BtBridgeOptions {
    fn default() -> Self {
        let start = Instant::now();
        Self {
            scan_interval: Duration::from_millis(1500),
            read_timeout_ms: 200,
            clock: Arc::new(move || start.elapsed().as_secs_f64() * 1000.0),
            decoder_factory: Arc::new(|| {
                DynamicOpusDecoder::new(MIC_OPUS_RATE, 1)
                    .map(|dec| Box::new(dec) as Box<dyn OpusDecoderPort>)
            }),
            ds4_sink_factory: Arc::new(|| Box::new(Win32ViGEmDs4Sink::default())),
        }
    }
}

struct MicTxState {
    active: bool,
    active_handle: Option<Arc<dyn HidDuplexHandle>>,
    tx_stop: Arc<AtomicBool>,
    tx_thread: Option<JoinHandle<()>>,
    tx_seq: u8,
    tx_counter: u8,
    mic_volume: u8,
}

/// Mode B background service:
/// - Streams `0x36` TX at 93.75 Hz (`0x7F` while recording mic, `0x7E` teardown).
/// - Reads `0x31` RX at 530 Hz, stripping `0xD4` Opus frames before forwarding clean
///   gamepad packets to ViGEmBus virtual DS4.
/// - Decodes 48 kHz mono Opus -> 16 kHz mono PCM16 (`Vec<i16>`) over `audio_tx`.
/// - Feeds decoded DualSense buttons into the exact same [`GamepadStateMachine`] as Mode A.
pub struct DualSenseBtMicBridge {
    stop: Arc<AtomicBool>,
    sm: Arc<Mutex<GamepadStateMachine>>,
    mic: Arc<Mutex<MicTxState>>,
    event_tx: Sender<GamepadEvent>,
    thread: Option<JoinHandle<()>>,
}

impl DualSenseBtMicBridge {
    /// Start Mode B backed by Win32 duplex HID, `DynamicOpusDecoder`, and `Win32ViGEmDs4Sink`.
    pub fn start_win32(
        config: &GamepadConfig,
        event_tx: Sender<GamepadEvent>,
        audio_tx: Option<Sender<Vec<i16>>>,
    ) -> Result<Self, ProtocolError> {
        Self::start_with_ports(
            config,
            event_tx,
            audio_tx,
            Box::new(Win32DualSenseDuplexSource),
            BtBridgeOptions::default(),
        )
    }

    /// Start Mode B with injectable HID, Opus decoder, and ViGEmBus DS4 ports.
    pub fn start_with_ports(
        config: &GamepadConfig,
        event_tx: Sender<GamepadEvent>,
        audio_tx: Option<Sender<Vec<i16>>>,
        source: Box<dyn HidDuplexSource>,
        options: BtBridgeOptions,
    ) -> Result<Self, ProtocolError> {
        let sm = Arc::new(Mutex::new(GamepadStateMachine::new(config)?));
        let stop = Arc::new(AtomicBool::new(false));
        let mic = Arc::new(Mutex::new(MicTxState {
            active: false,
            active_handle: None,
            tx_stop: Arc::new(AtomicBool::new(true)),
            tx_thread: None,
            tx_seq: 0,
            tx_counter: 0,
            mic_volume: config.mic_volume,
        }));

        let thread_stop = Arc::clone(&stop);
        let thread_sm = Arc::clone(&sm);
        let thread_mic = Arc::clone(&mic);
        let thread_tx = event_tx.clone();
        let scan_interval = options.scan_interval.max(Duration::from_millis(10));
        let read_timeout_ms = options.read_timeout_ms.max(10);
        let touchpad_tap_hold_ms = config.touchpad_tap_hold_ms;
        let tap_hold_enabled = parse_binding(Some(config.binding.as_str()))
            .map(|b| b.iter().any(|name| name == "touchpad"))
            .unwrap_or(false);

        let handle = thread::Builder::new()
            .name("dualsense-bt-bridge".to_string())
            .spawn(move || {
                run_bt_bridge_loop(
                    source,
                    thread_stop,
                    thread_sm,
                    thread_mic,
                    thread_tx,
                    audio_tx,
                    options.clock,
                    options.decoder_factory,
                    options.ds4_sink_factory,
                    scan_interval,
                    read_timeout_ms,
                    touchpad_tap_hold_ms,
                    tap_hold_enabled,
                );
            })
            .expect("failed to spawn dualsense-bt-bridge thread");

        Ok(Self {
            stop,
            sm,
            mic,
            event_tx,
            thread: Some(handle),
        })
    }

    pub fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|h| !h.is_finished())
    }

    pub fn mic_active(&self) -> bool {
        self.mic.lock().map(|g| g.active).unwrap_or(false)
    }

    pub fn set_nav_active(&self, active: bool) {
        if let Ok(mut guard) = self.sm.lock() {
            guard.set_nav_active(active);
        }
    }

    pub fn notify_recording_ended(&self) {
        if let Ok(mut guard) = self.sm.lock() {
            guard.sync_external_inactive();
        }
    }

    pub fn set_binding(&self, spec: &str) -> Result<(), ProtocolError> {
        let events = {
            let mut guard = self.sm.lock().expect("bt bridge sm mutex poisoned");
            guard.set_configured_binding(spec, false)?
        };
        for ev in events {
            let _ = self.event_tx.send(ev);
        }
        Ok(())
    }

    /// Begin streaming `0x36` (`mask = 0x7F`) at 93.75 Hz so the BT DualSense sends `0xD4` Opus frames.
    pub fn start_mic(&self) -> bool {
        start_mic_inner(&self.mic, &self.stop)
    }

    /// Stop `0x36` mic streaming and send 3 clean `0x36` (`mask = 0x7E`) disable frames.
    pub fn stop_mic(&self) {
        stop_mic_inner(&self.mic);
    }

    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.stop_mic();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for DualSenseBtMicBridge {
    fn drop(&mut self) {
        self.stop();
    }
}

fn start_mic_inner(mic: &Arc<Mutex<MicTxState>>, global_stop: &Arc<AtomicBool>) -> bool {
    let mut guard = mic.lock().expect("bt bridge mic mutex poisoned");
    let Some(handle) = guard.active_handle.clone() else {
        return false;
    };
    if guard.active {
        return true;
    }
    guard.active = true;
    let tx_stop = Arc::new(AtomicBool::new(false));
    guard.tx_stop = Arc::clone(&tx_stop);
    let mic_arc = Arc::clone(mic);
    let stop_arc = Arc::clone(global_stop);
    let mic_volume = guard.mic_volume;

    let tx_handle = thread::Builder::new()
        .name("dualsense-0x36-tx".to_string())
        .spawn(move || {
            let interval = Duration::from_nanos(TX_INTERVAL_NANOS);
            let mut next_t = Instant::now();
            while !tx_stop.load(Ordering::Relaxed) && !stop_arc.load(Ordering::Relaxed) {
                let (seq, counter) = {
                    let mut g = mic_arc.lock().expect("bt bridge mic mutex poisoned");
                    let pair = (g.tx_seq, g.tx_counter);
                    g.tx_seq = (g.tx_seq + 1) & 0x0F;
                    g.tx_counter = g.tx_counter.wrapping_add(1);
                    pair
                };
                let pkt = build_0x36_mic_report(seq, counter, true, mic_volume);
                match handle.write_report(&pkt) {
                    Ok(true) => {}
                    _ => break,
                }
                next_t += interval;
                let now = Instant::now();
                if next_t > now {
                    thread::sleep(next_t - now);
                } else {
                    next_t = now;
                }
            }
        })
        .expect("failed to spawn dualsense-0x36-tx thread");
    guard.tx_thread = Some(tx_handle);
    true
}

fn stop_mic_inner(mic: &Arc<Mutex<MicTxState>>) {
    let (was_active, tx_thread, handle) = {
        let mut guard = mic.lock().expect("bt bridge mic mutex poisoned");
        let was_active = guard.active;
        guard.active = false;
        guard.tx_stop.store(true, Ordering::SeqCst);
        let tx_thread = guard.tx_thread.take();
        let handle = guard.active_handle.clone();
        (was_active, tx_thread, handle)
    };
    if let Some(t) = tx_thread {
        let _ = t.join();
    }
    if was_active && let Some(h) = handle {
        for _ in 0..3 {
            let (seq, counter) = {
                let mut guard = mic.lock().expect("bt bridge mic mutex poisoned");
                let pair = (guard.tx_seq, guard.tx_counter);
                guard.tx_seq = (guard.tx_seq + 1) & 0x0F;
                guard.tx_counter = guard.tx_counter.wrapping_add(1);
                pair
            };
            let pkt = build_0x36_mic_report(seq, counter, false, 0);
            if !matches!(h.write_report(&pkt), Ok(true)) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

fn sleep_interruptible(stop: &AtomicBool, dur: Duration) {
    let deadline = Instant::now() + dur;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            break;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(25)));
    }
}

#[allow(clippy::too_many_arguments)]
fn run_bt_bridge_loop(
    source: Box<dyn HidDuplexSource>,
    stop: Arc<AtomicBool>,
    sm: Arc<Mutex<GamepadStateMachine>>,
    mic: Arc<Mutex<MicTxState>>,
    event_tx: Sender<GamepadEvent>,
    audio_tx: Option<Sender<Vec<i16>>>,
    clock: ClockFn,
    decoder_factory: OpusDecoderFactory,
    ds4_sink_factory: VirtualDs4SinkFactory,
    scan_interval: Duration,
    read_timeout_ms: u32,
    touchpad_tap_hold_ms: f64,
    tap_hold_enabled: bool,
) {
    while !stop.load(Ordering::Relaxed) {
        let devices = source.find_devices();
        let bt_dev = devices
            .iter()
            .find(|d| d.is_bluetooth)
            .or_else(|| devices.first())
            .cloned();
        let Some(dev) = bt_dev else {
            sleep_interruptible(&stop, scan_interval);
            continue;
        };

        let Ok(handle) = source.open_duplex(&dev) else {
            sleep_interruptible(&stop, scan_interval);
            continue;
        };

        let mut decoder = match decoder_factory() {
            Ok(d) => d,
            Err(err) => {
                handle.close();
                let _ = event_tx.send(GamepadEvent::BridgeError(err.to_string()));
                sleep_interruptible(&stop, scan_interval);
                continue;
            }
        };

        let mut ds4_sink = ds4_sink_factory();
        if let Err(err) = ds4_sink.connect() {
            handle.close();
            let _ = event_tx.send(GamepadEvent::BridgeError(err.to_string()));
            sleep_interruptible(&stop, scan_interval);
            continue;
        }

        {
            let mut guard = mic.lock().expect("bt bridge mic mutex poisoned");
            guard.active_handle = Some(Arc::clone(&handle));
        }

        let is_bt_dev = dev.is_bluetooth || dev.input_length >= 78;
        let active_binding = sm
            .lock()
            .map(|g| g.active_binding_label())
            .unwrap_or_default();
        let _ = event_tx.send(GamepadEvent::Connected {
            product_name: format!("{}（无线麦桥接）", dev.name),
            transport: if is_bt_dev {
                DualSenseTransport::Bt0x31.as_str().to_string()
            } else {
                DualSenseTransport::Usb0x01.as_str().to_string()
            },
            active_binding,
            untethered_detected: false,
        });

        if is_bt_dev {
            let _ = handle.request_bt_extended_mode();
        }

        let mut tap_hold = if tap_hold_enabled {
            Some(TouchpadTapHoldRouter::new(touchpad_tap_hold_ms))
        } else {
            None
        };

        while !stop.load(Ordering::Relaxed) {
            let raw = match handle.read(read_timeout_ms) {
                Ok(Some(bytes)) => bytes,
                Ok(None) => continue,
                Err(_) => break,
            };

            // 1. Strip 0xD4 Opus mic packets FIRST -> NEVER forward to ViGEmBus DS4!
            if let Some(opus_frame) = extract_mic_opus_frame(&raw, true) {
                let mic_on = mic.lock().map(|g| g.active).unwrap_or(false);
                if mic_on && let Ok(pcm48) = decoder.decode_frame(&opus_frame) {
                    let pcm16 = decimate_48k_to_16k_pcm16(&pcm48);
                    if !pcm16.is_empty()
                        && let Some(tx) = &audio_tx
                    {
                        let _ = tx.try_send(pcm16);
                    }
                }
                continue;
            }

            let now_ms = clock();
            let mut parsed_buttons = parse_dualsense_report(&raw, true, Some(is_bt_dev));
            let raw_ds4 = ds5_report_to_ds4(&raw, true, Some(is_bt_dev));

            // 2. Mode B touchpad Tap-Hold split: short tap passes through to the game,
            //    long press is intercepted as push-to-talk and never forwarded as a click.
            if let Some(router) = tap_hold.as_mut() {
                let physical_touchpad = raw_ds4
                    .as_ref()
                    .map(|st| (st.special & 0x02) != 0)
                    .unwrap_or(false);
                let tap = router.update(physical_touchpad, now_ms);

                if let Some(mut state) = raw_ds4 {
                    if tap.short_tap_completed {
                        let mut pressed = state;
                        pressed.special |= 0x02;
                        let _ = ds4_sink.submit(pressed);
                        state.special &= !0x02;
                        let _ = ds4_sink.submit(state);
                    } else {
                        if tap.forward_touchpad_pressed {
                            state.special |= 0x02;
                        } else {
                            state.special &= !0x02;
                        }
                        let _ = ds4_sink.submit(state);
                    }
                }

                if let Some(buttons) = parsed_buttons.as_mut() {
                    let mut events = Vec::new();
                    if tap.long_press_started {
                        // Enter interception immediately: drive a debounced synthetic press at
                        // the threshold frame so sparse 0x31 frames still emit PttStart.
                        buttons.buttons2 |= 0x02;
                        let mut guard = sm.lock().expect("bt bridge sm mutex poisoned");
                        let _ = guard.update_buttons(buttons, now_ms - 1000.0);
                        events.extend(guard.update_buttons(buttons, now_ms - 500.0));
                        if tap.long_press_ended {
                            buttons.buttons2 &= !0x02;
                            let _ = guard.update_buttons(buttons, now_ms - 1000.0);
                            events.extend(guard.update_buttons(buttons, now_ms));
                        }
                    } else if tap.long_press_ended {
                        // Leave interception: force a debounced release so PttCommit fires
                        // reliably even across sparse frames.
                        buttons.buttons2 &= !0x02;
                        let mut guard = sm.lock().expect("bt bridge sm mutex poisoned");
                        let _ = guard.update_buttons(buttons, now_ms - 1000.0);
                        events.extend(guard.update_buttons(buttons, now_ms));
                    } else if tap.feed_touchpad_pressed {
                        buttons.buttons2 |= 0x02;
                        let mut guard = sm.lock().expect("bt bridge sm mutex poisoned");
                        events.extend(guard.update_buttons(buttons, now_ms));
                    } else {
                        buttons.buttons2 &= !0x02;
                        let mut guard = sm.lock().expect("bt bridge sm mutex poisoned");
                        events.extend(guard.update_buttons(buttons, now_ms));
                    }
                    for ev in events {
                        let _ = event_tx.send(ev);
                    }
                }
                continue;
            }

            // 3. Forward clean gamepad frame to virtual DS4 via ViGEmBus.
            if let Some(ds4_state) = raw_ds4 {
                let _ = ds4_sink.submit(ds4_state);
            }

            // 4. Drive shared PTT + Dynamic Island navigation state machine.
            let events = if let Some(buttons) = parsed_buttons {
                let mut guard = sm.lock().expect("bt bridge sm mutex poisoned");
                guard.update_buttons(&buttons, now_ms)
            } else {
                Vec::new()
            };
            for ev in events {
                let _ = event_tx.send(ev);
            }
        }

        // Clean teardown on disconnect or stop.
        stop_mic_inner(&mic);
        {
            let mut guard = mic.lock().expect("bt bridge mic mutex poisoned");
            guard.active_handle = None;
        }
        handle.close();
        ds4_sink.close();
        let cancel_events = {
            let mut guard = sm.lock().expect("bt bridge sm mutex poisoned");
            guard.reset()
        };
        for ev in cancel_events {
            let _ = event_tx.send(ev);
        }
        let _ = event_tx.send(GamepadEvent::Disconnected);

        if !stop.load(Ordering::Relaxed) {
            sleep_interruptible(&stop, scan_interval);
        }
    }
}
