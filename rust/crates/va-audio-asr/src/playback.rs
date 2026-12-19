//! Ultra-low-latency asynchronous WAV playback with instant barge-in abort via Win32 `waveOut`.
//!
//! Calling [`BargeInPlayer::stop`] or [`BargeInPlayer::play_wav`] immediately invokes
//! `waveOutReset` on the active audio handle and signals its wake event so ongoing
//! speech playback stops in < 5 ms (target < 20 ms).

use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::{
    CALLBACK_EVENT, HWAVEOUT, WAVE_FORMAT_PCM, WAVE_MAPPER, WAVEFORMATEX, WAVEHDR, WHDR_DONE,
    waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader,
    waveOutWrite,
};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent, WaitForSingleObject};

use crate::ring_buffer::{i16_slice_to_pcm_bytes, wav_to_pcm16};

#[derive(Clone, Copy)]
struct ActiveWaveOut {
    hwo: usize,
    event: usize,
}

struct PendingSlot {
    next: Option<(u64, Vec<u8>)>,
    shutdown: bool,
}

struct PlaybackState {
    generation: AtomicU64,
    playing: AtomicBool,
    active_hwo: Mutex<Option<ActiveWaveOut>>,
    pending: Mutex<PendingSlot>,
    wake_worker: Condvar,
}

impl PlaybackState {
    fn abort_active_hardware(&self) {
        let guard = self.active_hwo.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(active) = *guard {
            unsafe {
                let _ = waveOutReset(HWAVEOUT(active.hwo as *mut c_void));
                let _ = SetEvent(HANDLE(active.event as *mut c_void));
            }
        }
    }
}

/// Asynchronous Win32 `waveOut` WAV player supporting instant barge-in interruption.
pub struct BargeInPlayer {
    state: Arc<PlaybackState>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl BargeInPlayer {
    /// Create a new barge-in playback controller and spawn its background playback worker thread.
    pub fn new() -> Self {
        let state = Arc::new(PlaybackState {
            generation: AtomicU64::new(0),
            playing: AtomicBool::new(false),
            active_hwo: Mutex::new(None),
            pending: Mutex::new(PendingSlot {
                next: None,
                shutdown: false,
            }),
            wake_worker: Condvar::new(),
        });

        let worker_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("va-barge-in-player".into())
            .spawn(move || playback_worker_loop(worker_state))
            .expect("failed to spawn va-barge-in-player thread");

        Self {
            state,
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Immediately abort any active playback and play `wav_bytes` asynchronously.
    pub fn play_wav(&self, wav_bytes: Vec<u8>) {
        let my_gen = self.state.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.state.abort_active_hardware();

        if wav_bytes.is_empty() {
            let mut slot = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            slot.next = None;
            self.state.playing.store(false, Ordering::Release);
            return;
        }

        self.state.playing.store(true, Ordering::Release);
        {
            let mut slot = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            slot.next = Some((my_gen, wav_bytes));
        }
        self.state.wake_worker.notify_one();
    }

    /// Immediately interrupt any active or queued playback (`waveOutReset`).
    pub fn stop(&self) {
        self.state.generation.fetch_add(1, Ordering::AcqRel);
        {
            let mut slot = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            slot.next = None;
        }
        self.state.playing.store(false, Ordering::Release);
        self.state.abort_active_hardware();
    }

    /// Returns `true` if audio is currently playing (or queued to start immediately).
    #[inline]
    pub fn is_playing(&self) -> bool {
        self.state.playing.load(Ordering::Acquire)
    }
}

impl Default for BargeInPlayer {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BargeInPlayer {
    fn drop(&mut self) {
        self.state.generation.fetch_add(1, Ordering::AcqRel);
        self.state.playing.store(false, Ordering::Release);
        {
            let mut slot = self.state.pending.lock().unwrap_or_else(|e| e.into_inner());
            slot.next = None;
            slot.shutdown = true;
        }
        self.state.abort_active_hardware();
        self.state.wake_worker.notify_one();

        if let Some(handle) = self.worker.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

fn playback_worker_loop(state: Arc<PlaybackState>) {
    loop {
        let item = {
            let mut slot = state.pending.lock().unwrap_or_else(|e| e.into_inner());
            while slot.next.is_none() && !slot.shutdown {
                slot = state
                    .wake_worker
                    .wait(slot)
                    .unwrap_or_else(|e| e.into_inner());
            }
            if slot.shutdown {
                break;
            }
            slot.next.take()
        };

        let Some((gen_id, wav_bytes)) = item else {
            continue;
        };

        if state.generation.load(Ordering::Acquire) != gen_id {
            continue;
        }

        play_single_wav(&state, gen_id, &wav_bytes);

        if state.generation.load(Ordering::Acquire) == gen_id {
            state.playing.store(false, Ordering::Release);
        }
    }
}

fn play_single_wav(state: &PlaybackState, gen_id: u64, wav_bytes: &[u8]) {
    let Ok((samples, sample_rate, channels)) = wav_to_pcm16(wav_bytes) else {
        return;
    };
    if samples.is_empty() {
        return;
    }

    let mut pcm_bytes = i16_slice_to_pcm_bytes(&samples);
    let block_align = channels.saturating_mul(2);
    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate.saturating_mul(block_align as u32),
        nBlockAlign: block_align,
        wBitsPerSample: 16,
        cbSize: 0,
    };

    // Auto-reset event avoids busy-spinning after the initial WOM_OPEN signal.
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };

    let mut hwo = HWAVEOUT::default();
    let open_res = unsafe {
        waveOutOpen(
            Some(&mut hwo),
            WAVE_MAPPER,
            &wfx,
            event.0 as usize,
            0,
            CALLBACK_EVENT,
        )
    };
    if open_res != 0 {
        unsafe {
            let _ = CloseHandle(event);
        }
        return;
    }

    // Publish handle under lock while checking whether stop() already raced ahead.
    {
        let mut guard = state.active_hwo.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation.load(Ordering::Acquire) != gen_id {
            drop(guard);
            unsafe {
                let _ = waveOutClose(hwo);
                let _ = CloseHandle(event);
            }
            return;
        }
        *guard = Some(ActiveWaveOut {
            hwo: hwo.0 as usize,
            event: event.0 as usize,
        });
    }

    let mut hdr = WAVEHDR {
        lpData: windows::core::PSTR(pcm_bytes.as_mut_ptr()),
        dwBufferLength: pcm_bytes.len().min(u32::MAX as usize) as u32,
        ..Default::default()
    };

    let prepared = unsafe { waveOutPrepareHeader(hwo, &mut hdr, size_of::<WAVEHDR>() as u32) } == 0;
    if prepared && state.generation.load(Ordering::Acquire) == gen_id {
        unsafe {
            let _ = ResetEvent(event);
        }
        let write_ok = unsafe { waveOutWrite(hwo, &mut hdr, size_of::<WAVEHDR>() as u32) } == 0;
        if write_ok {
            while state.generation.load(Ordering::Acquire) == gen_id {
                if (hdr.dwFlags & WHDR_DONE) != 0 {
                    break;
                }
                unsafe {
                    let _ = WaitForSingleObject(event, 50);
                }
            }
        }
    }

    // Unpublish handle before tearing it down so concurrent stop() never touches a closed handle.
    {
        let mut guard = state.active_hwo.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
    }

    unsafe {
        if state.generation.load(Ordering::Acquire) != gen_id || (hdr.dwFlags & WHDR_DONE) == 0 {
            let _ = waveOutReset(hwo);
        }
        if prepared {
            let _ = waveOutUnprepareHeader(hwo, &mut hdr, size_of::<WAVEHDR>() as u32);
        }
        let _ = waveOutClose(hwo);
        let _ = CloseHandle(event);
    }
}
