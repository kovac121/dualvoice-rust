//! Zero-allocation PCM16 ring buffer, RMS/silence gate, WAV I/O, and resampling helpers.

use std::sync::atomic::{AtomicI16, AtomicUsize, Ordering};

use va_core::contracts::CoreError;

/// Default ring buffer capacity: 30 seconds at 16 kHz mono (480,000 samples).
pub const DEFAULT_RING_CAPACITY: usize = 16_000 * 30;

/// Pre-allocated fixed-capacity ring buffer of `i16` PCM samples.
///
/// The write path (`push` / `push_slice`) is lock-free and performs zero heap allocations,
/// making it safe to call directly from real-time audio callbacks (`cpal` WASAPI).
/// If more than `capacity` samples are written without draining, the oldest samples are
/// overwritten.
pub struct PcmRingBuffer {
    buf: Box<[AtomicI16]>,
    write_pos: AtomicUsize,
    read_pos: AtomicUsize,
}

impl PcmRingBuffer {
    /// Allocate a fixed-capacity ring buffer of `capacity` `i16` samples.
    ///
    /// # Panics
    /// Panics if `capacity == 0`.
    pub fn new(capacity: usize) -> Self {
        assert!(capacity > 0, "PcmRingBuffer capacity must be > 0");
        let buf: Vec<AtomicI16> = (0..capacity).map(|_| AtomicI16::new(0)).collect();
        Self {
            buf: buf.into_boxed_slice(),
            write_pos: AtomicUsize::new(0),
            read_pos: AtomicUsize::new(0),
        }
    }

    /// Maximum number of `i16` samples retained before overwriting oldest samples.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.buf.len()
    }

    /// Number of unread samples currently available in the ring buffer.
    #[inline]
    pub fn len(&self) -> usize {
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        w.saturating_sub(r).min(self.buf.len())
    }

    /// Returns `true` if no unread samples are buffered.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Push a single `i16` sample without locking or allocating.
    #[inline]
    pub fn push(&self, sample: i16) {
        let cap = self.buf.len();
        let w = self.write_pos.load(Ordering::Relaxed);
        self.buf[w % cap].store(sample, Ordering::Relaxed);
        self.write_pos.store(w.wrapping_add(1), Ordering::Release);
    }

    /// Push a slice of `i16` samples without locking or allocating.
    #[inline]
    pub fn push_slice(&self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        let cap = self.buf.len();
        let mut w = self.write_pos.load(Ordering::Relaxed);
        for &s in samples {
            self.buf[w % cap].store(s, Ordering::Relaxed);
            w = w.wrapping_add(1);
        }
        self.write_pos.store(w, Ordering::Release);
    }

    /// Discard all buffered samples.
    #[inline]
    pub fn clear(&self) {
        let w = self.write_pos.load(Ordering::Acquire);
        self.read_pos.store(w, Ordering::Release);
    }

    /// Copy all currently buffered unread samples without advancing the read cursor.
    pub fn snapshot(&self) -> Vec<i16> {
        let cap = self.buf.len();
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        let count = w.wrapping_sub(r).min(cap);
        let start = w.wrapping_sub(count);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let idx = start.wrapping_add(i) % cap;
            out.push(self.buf[idx].load(Ordering::Relaxed));
        }
        out
    }

    /// Drain all currently buffered unread samples and advance the read cursor.
    pub fn drain_samples(&self) -> Vec<i16> {
        let cap = self.buf.len();
        let w = self.write_pos.load(Ordering::Acquire);
        let r = self.read_pos.load(Ordering::Acquire);
        let count = w.wrapping_sub(r).min(cap);
        let start = w.wrapping_sub(count);
        let mut out = Vec::with_capacity(count);
        for i in 0..count {
            let idx = start.wrapping_add(i) % cap;
            out.push(self.buf[idx].load(Ordering::Relaxed));
        }
        self.read_pos.store(w, Ordering::Release);
        out
    }

    /// Drain all buffered unread samples as little-endian signed 16-bit PCM bytes.
    pub fn take_pcm_bytes(&self) -> Vec<u8> {
        let samples = self.drain_samples();
        i16_slice_to_pcm_bytes(&samples)
    }
}

impl Default for PcmRingBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_RING_CAPACITY)
    }
}

/// Convert a slice of `i16` samples into little-endian PCM16 bytes.
pub fn i16_slice_to_pcm_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Convert a normalized `[-1.0, 1.0]` float sample to `i16`.
#[inline]
pub fn f32_to_i16_sample(x: f32) -> i16 {
    (x.clamp(-1.0, 1.0) * 32767.0) as i16
}

/// Convert mono little-endian PCM16 bytes into `[-1.0, 1.0)` floats.
pub fn pcm16_bytes_to_f32(pcm: &[u8]) -> Result<Vec<f32>, CoreError> {
    if !pcm.len().is_multiple_of(2) {
        return Err(CoreError::Validation(
            "PCM16 byte buffer length must be even".into(),
        ));
    }
    let mut out = Vec::with_capacity(pcm.len() / 2);
    let inv = 1.0f32 / 32768.0f32;
    for &chunk in pcm.as_chunks::<2>().0 {
        let sample = i16::from_le_bytes(chunk);
        out.push(sample as f32 * inv);
    }
    Ok(out)
}

/// Convert `[-1.0, 1.0]` float samples into little-endian PCM16 bytes.
pub fn f32_to_pcm16_bytes(samples: &[f32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for &x in samples {
        out.extend_from_slice(&f32_to_i16_sample(x).to_le_bytes());
    }
    out
}

/// Compute normalized `[0.0, 1.0]` RMS amplitude of `i16` PCM samples.
pub fn rms_i16(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = s as f64;
            v * v
        })
        .sum();
    ((sum_sq / samples.len() as f64).sqrt() / 32768.0) as f32
}

/// Compute RMS amplitude of normalized `f32` PCM samples.
pub fn rms_f32(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f64 = samples
        .iter()
        .map(|&s| {
            let v = s as f64;
            v * v
        })
        .sum();
    (sum_sq / samples.len() as f64).sqrt() as f32
}

/// Compute normalized `[0.0, 1.0]` RMS amplitude of little-endian PCM16 bytes.
pub fn pcm16_bytes_rms(pcm: &[u8]) -> Result<f32, CoreError> {
    if !pcm.len().is_multiple_of(2) {
        return Err(CoreError::Validation(
            "PCM16 byte buffer length must be even".into(),
        ));
    }
    if pcm.is_empty() {
        return Ok(0.0);
    }
    let count = pcm.len() / 2;
    let sum_sq: f64 = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| {
            let v = i16::from_le_bytes(c) as f64;
            v * v
        })
        .sum();
    Ok(((sum_sq / count as f64).sqrt() / 32768.0) as f32)
}

/// Return `true` if `samples` is empty or its normalized RMS is strictly below `threshold`.
pub fn is_near_silence(samples: &[i16], threshold: f32) -> bool {
    samples.is_empty() || rms_i16(samples) < threshold
}

/// Wrap raw little-endian 16-bit PCM bytes in a standard RIFF/WAVE container.
pub fn pcm16_to_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let channels = channels.max(1);
    let sample_rate = sample_rate.max(1);
    let bits_per_sample: u16 = 16;
    let block_align: u16 = channels.saturating_mul(bits_per_sample / 8);
    let byte_rate: u32 = sample_rate.saturating_mul(block_align as u32);
    let data_len: u32 = pcm.len().min(u32::MAX as usize) as u32;
    let riff_size: u32 = 36u32.saturating_add(data_len);

    let mut wav = Vec::with_capacity(44 + data_len as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");
    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // audio format = 1 (PCM)
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&bits_per_sample.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(&pcm[..data_len as usize]);
    wav
}

/// Parse a RIFF/WAVE 16-bit PCM buffer into `(samples, sample_rate, channels)`.
///
/// Cleanly handles optional metadata chunks (`LIST`, `FACT`, `JUNK`, etc.) before `data`.
pub fn wav_to_pcm16(wav: &[u8]) -> Result<(Vec<i16>, u32, u16), CoreError> {
    if wav.len() < 12 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return Err(CoreError::Parse("invalid RIFF/WAVE header".into()));
    }

    let mut offset = 12usize;
    let mut sample_rate: Option<u32> = None;
    let mut channels: Option<u16> = None;
    let mut bits_per_sample: Option<u16> = None;
    let mut audio_format: Option<u16> = None;
    let mut data_slice: Option<&[u8]> = None;

    while offset + 8 <= wav.len() {
        let chunk_id = &wav[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            wav[offset + 4],
            wav[offset + 5],
            wav[offset + 6],
            wav[offset + 7],
        ]) as usize;
        offset += 8;

        let available = wav.len().saturating_sub(offset);
        let payload_len = chunk_size.min(available);
        let payload = &wav[offset..offset + payload_len];

        if chunk_id == b"fmt " {
            if payload.len() < 16 {
                return Err(CoreError::Parse("WAV fmt chunk too short".into()));
            }
            let fmt_tag = u16::from_le_bytes([payload[0], payload[1]]);
            let ch = u16::from_le_bytes([payload[2], payload[3]]);
            let sr = u32::from_le_bytes([payload[4], payload[5], payload[6], payload[7]]);
            let bps = u16::from_le_bytes([payload[14], payload[15]]);
            // Accept standard PCM (1) or WAVE_FORMAT_EXTENSIBLE (0xFFFE) with PCM subformat.
            let is_pcm = if fmt_tag == 1 {
                true
            } else if fmt_tag == 0xFFFE && payload.len() >= 40 {
                // SubFormat GUID starts at byte 24; first 2 bytes are 0x0001 for KSDATAFORMAT_SUBTYPE_PCM.
                u16::from_le_bytes([payload[24], payload[25]]) == 1
            } else {
                false
            };
            if !is_pcm {
                return Err(CoreError::Parse(format!(
                    "unsupported WAV audio format: {fmt_tag}"
                )));
            }
            if ch == 0 || sr == 0 {
                return Err(CoreError::Parse(
                    "invalid WAV channels or sample_rate".into(),
                ));
            }
            if bps != 16 {
                return Err(CoreError::Parse(format!(
                    "unsupported WAV bits_per_sample: {bps} (expected 16)"
                )));
            }
            audio_format = Some(fmt_tag);
            channels = Some(ch);
            sample_rate = Some(sr);
            bits_per_sample = Some(bps);
        } else if chunk_id == b"data" {
            data_slice = Some(payload);
            if audio_format.is_some() {
                break;
            }
        }

        // RIFF chunks are padded to even byte boundaries.
        let advance = chunk_size.saturating_add(chunk_size & 1);
        if advance > available {
            break;
        }
        offset += advance;
    }

    let (sr, ch, _bps) = match (sample_rate, channels, bits_per_sample) {
        (Some(sr), Some(ch), Some(bps)) => (sr, ch, bps),
        _ => return Err(CoreError::Parse("WAV missing fmt chunk".into())),
    };
    let data = data_slice.ok_or_else(|| CoreError::Parse("WAV missing data chunk".into()))?;
    let sample_count = data.len() / 2;
    let mut samples = Vec::with_capacity(sample_count);
    for &pair in data.as_chunks::<2>().0 {
        samples.push(i16::from_le_bytes(pair));
    }
    Ok((samples, sr, ch))
}

/// Downmix interleaved `f32` audio to mono and linearly resample to 16 kHz `i16`.
///
/// Appends results into `out` without clearing existing contents. Callers on a
/// real-time audio thread can clear and reuse a pre-allocated `Vec<i16>` to avoid
/// per-callback heap allocations.
pub fn resample_to_16k_mono(input: &[f32], src_rate: u32, channels: usize, out: &mut Vec<i16>) {
    if input.is_empty() || src_rate == 0 || channels == 0 {
        return;
    }
    let frames = input.len() / channels;
    if frames == 0 {
        return;
    }

    let mono_at = |frame_idx: usize| -> f32 {
        let base = frame_idx * channels;
        if channels == 1 {
            input[base]
        } else {
            let mut sum = 0.0f32;
            for c in 0..channels {
                sum += input[base + c];
            }
            sum / channels as f32
        }
    };

    if src_rate == 16_000 {
        for i in 0..frames {
            out.push(f32_to_i16_sample(mono_at(i)));
        }
        return;
    }

    let target_len = ((frames as f64 * 16_000.0 / src_rate as f64).round() as usize).max(1);
    if frames == 1 {
        let s = f32_to_i16_sample(mono_at(0));
        for _ in 0..target_len {
            out.push(s);
        }
        return;
    }

    let scale = frames as f64 / target_len as f64;
    let last = frames - 1;
    for i in 0..target_len {
        let pos = i as f64 * scale;
        let idx = pos as usize;
        let sample = if idx >= last {
            mono_at(last)
        } else {
            let frac = (pos - idx as f64) as f32;
            let a = mono_at(idx);
            let b = mono_at(idx + 1);
            a + (b - a) * frac
        };
        out.push(f32_to_i16_sample(sample));
    }
}

/// Downmix interleaved `f32` audio to mono and linearly resample to `dst_rate` `f32`.
pub fn resample_to_mono_f32(
    input: &[f32],
    src_rate: u32,
    channels: usize,
    dst_rate: u32,
    out: &mut Vec<f32>,
) {
    if input.is_empty() || src_rate == 0 || channels == 0 || dst_rate == 0 {
        return;
    }
    let frames = input.len() / channels;
    if frames == 0 {
        return;
    }

    let mono_at = |frame_idx: usize| -> f32 {
        let base = frame_idx * channels;
        if channels == 1 {
            input[base]
        } else {
            let mut sum = 0.0f32;
            for c in 0..channels {
                sum += input[base + c];
            }
            sum / channels as f32
        }
    };

    if src_rate == dst_rate {
        for i in 0..frames {
            out.push(mono_at(i));
        }
        return;
    }

    let target_len = ((frames as f64 * dst_rate as f64 / src_rate as f64).round() as usize).max(1);
    if frames == 1 {
        let s = mono_at(0);
        for _ in 0..target_len {
            out.push(s);
        }
        return;
    }

    let scale = frames as f64 / target_len as f64;
    let last = frames - 1;
    for i in 0..target_len {
        let pos = i as f64 * scale;
        let idx = pos as usize;
        let sample = if idx >= last {
            mono_at(last)
        } else {
            let frac = (pos - idx as f64) as f32;
            let a = mono_at(idx);
            let b = mono_at(idx + 1);
            a + (b - a) * frac
        };
        out.push(sample);
    }
}
