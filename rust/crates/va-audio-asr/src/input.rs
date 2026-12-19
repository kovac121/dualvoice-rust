//! Dynamic WASAPI microphone routing and zero-alloc real-time PCM16 capture.
//!
//! Follows `AGENTS.md §5.6`:
//! - In `InputRouteMode::SystemDefault`, the system default input device is resolved
//!   fresh on every `start_session()` call rather than freezing a startup device.
//! - Changing `InputRouteMode` never interrupts an active recording session.
//! - No microphone stream is opened until `start_session()` is explicitly called.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, Stream, StreamConfig};
use crossbeam_channel::{Sender, bounded};
use serde::{Deserialize, Serialize};
use va_core::contracts::CoreError;

use crate::ring_buffer::{DEFAULT_RING_CAPACITY, PcmRingBuffer, resample_to_16k_mono, rms_i16};

/// Metadata describing an available WASAPI input device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Microphone selection mode persisted in user settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputRouteMode {
    /// Dynamically resolve the OS default input device at each session start.
    #[default]
    SystemDefault,
    /// Use a specific device by `id` or exact `name`.
    Specific(String),
}

/// Enumerate available WASAPI input devices.
pub fn list_input_devices() -> Vec<InputDeviceInfo> {
    let host = cpal::default_host();
    let default_name = host.default_input_device().and_then(|d| d.name().ok());

    let Ok(devices) = host.input_devices() else {
        return Vec::new();
    };

    let mut seen_counts: HashMap<String, usize> = HashMap::new();
    let mut default_marked = false;
    let mut result = Vec::new();

    for device in devices {
        let Ok(name) = device.name() else {
            continue;
        };
        let count = seen_counts.entry(name.clone()).or_insert(0);
        let id = if *count == 0 {
            name.clone()
        } else {
            format!("{name}#{count}")
        };
        *count += 1;

        let is_default = if !default_marked {
            if let Some(ref def) = default_name {
                if def == &name {
                    default_marked = true;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        } else {
            false
        };

        result.push(InputDeviceInfo {
            id,
            name,
            is_default,
        });
    }

    result
}

enum CaptureCmd {
    Start {
        mode: InputRouteMode,
        chunk_tx: Option<Sender<Vec<f32>>>,
        reply: Sender<Result<(), CoreError>>,
    },
    Stop {
        reply: Sender<()>,
    },
    Shutdown,
}

/// WASAPI audio capture controller with pre-allocated ring buffer and live RMS meter.
///
/// Safe to share across threads (`Send + Sync`): the underlying `!Send` `cpal::Stream`
/// is owned by an internal dedicated control thread.
pub struct AudioCapture {
    route_mode: Mutex<InputRouteMode>,
    chunk_tx: Mutex<Option<Sender<Vec<f32>>>>,
    ring: Arc<PcmRingBuffer>,
    rms_bits: Arc<AtomicU32>,
    capturing: Arc<AtomicBool>,
    cmd_tx: Sender<CaptureCmd>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl AudioCapture {
    /// Create a new capture controller with default 30-second 16 kHz ring buffer capacity.
    pub fn new() -> Self {
        Self::with_capacity(DEFAULT_RING_CAPACITY)
    }

    /// Create a new capture controller with a custom ring buffer sample capacity.
    pub fn with_capacity(capacity: usize) -> Self {
        let ring = Arc::new(PcmRingBuffer::new(capacity));
        let rms_bits = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        let capturing = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = bounded::<CaptureCmd>(8);

        let worker_ring = Arc::clone(&ring);
        let worker_rms = Arc::clone(&rms_bits);
        let worker_capturing = Arc::clone(&capturing);

        let handle = thread::Builder::new()
            .name("va-audio-capture".into())
            .spawn(move || {
                capture_worker_loop(cmd_rx, worker_ring, worker_rms, worker_capturing);
            })
            .expect("failed to spawn va-audio-capture thread");

        Self {
            route_mode: Mutex::new(InputRouteMode::SystemDefault),
            chunk_tx: Mutex::new(None),
            ring,
            rms_bits,
            capturing,
            cmd_tx,
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Current microphone routing mode.
    pub fn route_mode(&self) -> InputRouteMode {
        self.route_mode
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Update microphone routing mode for future sessions without interrupting an active capture.
    pub fn set_route_mode(&self, mode: InputRouteMode) {
        *self.route_mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    /// Attach or detach a bounded channel sender to receive 16 kHz mono `f32` audio chunks
    /// during future sessions (for streaming ASR, KWS, or Silero VAD).
    pub fn set_chunk_sender(&self, tx: Option<Sender<Vec<f32>>>) {
        *self.chunk_tx.lock().unwrap_or_else(|e| e.into_inner()) = tx;
    }

    /// Start a new recording session using the current `InputRouteMode`.
    ///
    /// In `SystemDefault` mode, the Windows default input device is queried fresh on every call.
    pub fn start_session(&self) -> Result<(), CoreError> {
        let tx = self
            .chunk_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        self.start_session_with_sender(tx)
    }

    /// Start a new recording session with an explicit streaming chunk channel.
    pub fn start_session_with_sender(
        &self,
        chunk_tx: Option<Sender<Vec<f32>>>,
    ) -> Result<(), CoreError> {
        let mode = self.route_mode();
        let (reply_tx, reply_rx) = bounded(1);
        self.cmd_tx
            .send(CaptureCmd::Start {
                mode,
                chunk_tx,
                reply: reply_tx,
            })
            .map_err(|_| CoreError::Io("audio capture thread terminated".into()))?;
        reply_rx
            .recv()
            .map_err(|_| CoreError::Io("audio capture thread dropped reply".into()))?
    }

    /// Stop the active capture session and return collected 16 kHz mono PCM16 LE bytes.
    pub fn stop_session(&self) -> Vec<u8> {
        self.capturing.store(false, Ordering::Release);
        let (reply_tx, reply_rx) = bounded(1);
        if self
            .cmd_tx
            .send(CaptureCmd::Stop { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.recv();
        }
        self.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.ring.take_pcm_bytes()
    }

    /// Drain currently buffered 16 kHz mono PCM16 LE bytes without stopping the session.
    pub fn take_pcm_bytes(&self) -> Vec<u8> {
        self.ring.take_pcm_bytes()
    }

    /// Stop the active capture session and discard all buffered audio.
    pub fn cancel_session(&self) {
        self.capturing.store(false, Ordering::Release);
        let (reply_tx, reply_rx) = bounded(1);
        if self
            .cmd_tx
            .send(CaptureCmd::Stop { reply: reply_tx })
            .is_ok()
        {
            let _ = reply_rx.recv();
        }
        self.rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
        self.ring.clear();
    }

    /// Live normalized `[0.0, 1.0]` RMS level from the most recent capture callback.
    #[inline]
    pub fn current_rms(&self) -> f32 {
        f32::from_bits(self.rms_bits.load(Ordering::Relaxed))
    }

    /// Returns `true` if a recording session is currently active.
    #[inline]
    pub fn is_capturing(&self) -> bool {
        self.capturing.load(Ordering::Acquire)
    }

    /// Access the underlying pre-allocated ring buffer (useful for testing or inspection).
    pub fn ring_buffer(&self) -> &Arc<PcmRingBuffer> {
        &self.ring
    }
}

impl Default for AudioCapture {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.capturing.store(false, Ordering::Release);
        let _ = self.cmd_tx.send(CaptureCmd::Shutdown);
        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

fn capture_worker_loop(
    cmd_rx: crossbeam_channel::Receiver<CaptureCmd>,
    ring: Arc<PcmRingBuffer>,
    rms_bits: Arc<AtomicU32>,
    capturing: Arc<AtomicBool>,
) {
    let mut active_stream: Option<Stream> = None;

    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            CaptureCmd::Start {
                mode,
                chunk_tx,
                reply,
            } => {
                // Stop any existing stream first.
                capturing.store(false, Ordering::Release);
                active_stream.take();
                ring.clear();
                rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);

                match open_input_stream(
                    &mode,
                    Arc::clone(&ring),
                    Arc::clone(&rms_bits),
                    Arc::clone(&capturing),
                    chunk_tx,
                ) {
                    Ok(stream) => {
                        capturing.store(true, Ordering::Release);
                        if let Err(err) = stream.play() {
                            capturing.store(false, Ordering::Release);
                            let _ = reply.send(Err(CoreError::Io(format!(
                                "failed to start WASAPI input stream: {err}"
                            ))));
                        } else {
                            active_stream = Some(stream);
                            let _ = reply.send(Ok(()));
                        }
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err));
                    }
                }
            }
            CaptureCmd::Stop { reply } => {
                capturing.store(false, Ordering::Release);
                active_stream.take();
                rms_bits.store(0.0f32.to_bits(), Ordering::Relaxed);
                let _ = reply.send(());
            }
            CaptureCmd::Shutdown => {
                capturing.store(false, Ordering::Release);
                active_stream.take();
                break;
            }
        }
    }
}

fn resolve_input_device(mode: &InputRouteMode) -> Result<cpal::Device, CoreError> {
    let host = cpal::default_host();
    match mode {
        InputRouteMode::SystemDefault => host
            .default_input_device()
            .ok_or_else(|| CoreError::Io("no default audio input device available".into())),
        InputRouteMode::Specific(target) => {
            let devices = host
                .input_devices()
                .map_err(|e| CoreError::Io(format!("failed to enumerate input devices: {e}")))?;
            let mut seen_counts: HashMap<String, usize> = HashMap::new();
            for device in devices {
                let Ok(name) = device.name() else {
                    continue;
                };
                let count = seen_counts.entry(name.clone()).or_insert(0);
                let id = if *count == 0 {
                    name.clone()
                } else {
                    format!("{name}#{count}")
                };
                *count += 1;
                if id == *target || name == *target {
                    return Ok(device);
                }
            }
            Err(CoreError::Validation(format!(
                "requested input device not available: {target}"
            )))
        }
    }
}

fn open_input_stream(
    mode: &InputRouteMode,
    ring: Arc<PcmRingBuffer>,
    rms_bits: Arc<AtomicU32>,
    capturing: Arc<AtomicBool>,
    chunk_tx: Option<Sender<Vec<f32>>>,
) -> Result<Stream, CoreError> {
    let device = resolve_input_device(mode)?;
    let supported = device
        .default_input_config()
        .map_err(|e| CoreError::Io(format!("failed to query default input config: {e}")))?;

    let sample_format = supported.sample_format();
    let sample_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let stream_config: StreamConfig = supported.into();

    // Pre-allocate callback scratch buffers once outside the RT audio callback.
    let prealloc_frames = (sample_rate as usize / 2).max(4096);
    let prealloc_samples = prealloc_frames * channels.max(1);

    let err_fn = |err| {
        let _ = err;
    };

    let stream = match sample_format {
        SampleFormat::F32 => {
            let mut scratch_i16: Vec<i16> = Vec::with_capacity(prealloc_frames);
            device.build_input_stream(
                &stream_config,
                move |data: &[f32], _| {
                    if !capturing.load(Ordering::Relaxed) {
                        return;
                    }
                    process_f32_block(
                        data,
                        sample_rate,
                        channels,
                        &mut scratch_i16,
                        &ring,
                        &rms_bits,
                        chunk_tx.as_ref(),
                    );
                },
                err_fn,
                None,
            )
        }
        SampleFormat::I16 => {
            let mut scratch_f32: Vec<f32> = Vec::with_capacity(prealloc_samples);
            let mut scratch_i16: Vec<i16> = Vec::with_capacity(prealloc_frames);
            device.build_input_stream(
                &stream_config,
                move |data: &[i16], _| {
                    if !capturing.load(Ordering::Relaxed) {
                        return;
                    }
                    scratch_f32.clear();
                    let inv = 1.0f32 / 32768.0f32;
                    for &s in data {
                        scratch_f32.push(s as f32 * inv);
                    }
                    process_f32_block(
                        &scratch_f32,
                        sample_rate,
                        channels,
                        &mut scratch_i16,
                        &ring,
                        &rms_bits,
                        chunk_tx.as_ref(),
                    );
                },
                err_fn,
                None,
            )
        }
        SampleFormat::U16 => {
            let mut scratch_f32: Vec<f32> = Vec::with_capacity(prealloc_samples);
            let mut scratch_i16: Vec<i16> = Vec::with_capacity(prealloc_frames);
            device.build_input_stream(
                &stream_config,
                move |data: &[u16], _| {
                    if !capturing.load(Ordering::Relaxed) {
                        return;
                    }
                    scratch_f32.clear();
                    let inv = 1.0f32 / 32768.0f32;
                    for &s in data {
                        let signed = (s as i32) - 32768;
                        scratch_f32.push(signed as f32 * inv);
                    }
                    process_f32_block(
                        &scratch_f32,
                        sample_rate,
                        channels,
                        &mut scratch_i16,
                        &ring,
                        &rms_bits,
                        chunk_tx.as_ref(),
                    );
                },
                err_fn,
                None,
            )
        }
        other => {
            return Err(CoreError::Io(format!(
                "unsupported WASAPI input sample format: {other:?}"
            )));
        }
    }
    .map_err(|e| CoreError::Io(format!("failed to build WASAPI input stream: {e}")))?;

    Ok(stream)
}

#[inline]
fn process_f32_block(
    data: &[f32],
    sample_rate: u32,
    channels: usize,
    scratch_i16: &mut Vec<i16>,
    ring: &PcmRingBuffer,
    rms_bits: &AtomicU32,
    chunk_tx: Option<&Sender<Vec<f32>>>,
) {
    scratch_i16.clear();
    resample_to_16k_mono(data, sample_rate, channels, scratch_i16);
    if scratch_i16.is_empty() {
        return;
    }

    // Zero-allocation write into pre-allocated lock-free ring buffer.
    ring.push_slice(scratch_i16);

    // Update live RMS meter atomically for Dynamic Island waveform.
    let rms = rms_i16(scratch_i16);
    rms_bits.store(rms.to_bits(), Ordering::Relaxed);

    // Optionally forward normalized 16 kHz mono f32 chunks without blocking RT callback.
    if let Some(tx) = chunk_tx {
        let inv = 1.0f32 / 32768.0f32;
        let chunk: Vec<f32> = scratch_i16.iter().map(|&s| s as f32 * inv).collect();
        let _ = tx.try_send(chunk);
    }
}
