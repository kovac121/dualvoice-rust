//! Offline Windows SAPI 5.4 TTS backend (`ISpVoice` + `ISpStream` -> in-memory `IStream` -> RIFF/WAVE).
//!
//! Runs COM speech synthesis on a dedicated STA worker thread so `SapiTtsBackend` is
//! safely `Send + Sync` with zero disk I/O and fast phrase caching via `prerender()`.

use std::collections::HashMap;
use std::sync::mpsc::{self, Sender};
use std::sync::{Mutex, RwLock};
use std::thread::{self, JoinHandle};

use serde::{Deserialize, Serialize};
use va_core::contracts::{CoreError, TtsBackend};
use windows::Win32::Foundation::HGLOBAL;
use windows::Win32::Media::Audio::{WAVE_FORMAT_PCM, WAVEFORMATEX};
use windows::Win32::Media::Speech::{
    IEnumSpObjectTokens, ISpObjectToken, ISpObjectTokenCategory, ISpStream, ISpVoice, SPCAT_VOICES,
    SPF_IS_NOT_XML, SpObjectTokenCategory, SpStream, SpVoice,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, IStream, STATFLAG_NONAME, STATSTG, STREAM_SEEK_SET,
};
use windows_core::{GUID, HSTRING, IUnknown, Interface, PCWSTR, w};

use crate::com::{ComGuard, pwstr_to_string_and_free};

/// `SPDFID_WaveFormatEx` (`{C31ADBAE-527F-4FF5-A230-F62BB61FF70C}`).
const SPDFID_WAVEFORMATEX: GUID = GUID::from_u128(0xc31adbae_527f_4ff5_a230_f62bb61ff70c);

/// Default PCM sample rate used for SAPI synthesis (22050 Hz, 16-bit mono, matching Python `SAFT22kHz16BitMono`).
pub const SAPI_SAMPLE_RATE: u32 = 22_050;

/// Configuration for `SapiTtsBackend`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SapiTtsConfig {
    pub voice_id: Option<String>,
    pub rate: i32,
    pub volume: u16,
}

impl Default for SapiTtsConfig {
    fn default() -> Self {
        Self {
            voice_id: None,
            rate: 0,
            volume: 100,
        }
    }
}

impl SapiTtsConfig {
    pub fn validate(&self) -> Result<(), CoreError> {
        if !(-10..=10).contains(&self.rate) {
            return Err(CoreError::Validation(
                "SAPI rate must be between -10 and 10".into(),
            ));
        }
        if self.volume > 100 {
            return Err(CoreError::Validation(
                "SAPI volume must be between 0 and 100".into(),
            ));
        }
        Ok(())
    }
}

/// Metadata for an installed Windows SAPI voice token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SapiVoiceInfo {
    pub id: String,
    pub name: String,
    pub language: String,
}

/// Wrap raw 16-bit little-endian PCM bytes in a standard 44-byte RIFF/WAVE header.
pub fn wrap_pcm16_wav(pcm: &[u8], sample_rate: u32, channels: u16) -> Vec<u8> {
    let bits_per_sample: u16 = 16;
    let block_align = channels.saturating_mul(bits_per_sample / 8);
    let byte_rate = sample_rate.saturating_mul(u32::from(block_align));
    let data_size = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let riff_size = data_size.saturating_add(36);

    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // PCM fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM format tag
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits_per_sample.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_size.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

fn is_chinese_lang(language: &str) -> bool {
    const ZH_CODES: &[&str] = &["804", "404", "c04", "1004", "1404"];
    language
        .split(';')
        .map(|part| part.trim().to_ascii_lowercase())
        .any(|code| ZH_CODES.contains(&code.as_str()))
}

fn read_token_info(token: &ISpObjectToken) -> Option<SapiVoiceInfo> {
    let id = unsafe { token.GetId().ok().map(|p| pwstr_to_string_and_free(p)) }?;
    let id = id.trim().to_string();
    if id.is_empty() {
        return None;
    }

    let mut name = unsafe {
        token
            .GetStringValue(PCWSTR::null())
            .ok()
            .map(|p| pwstr_to_string_and_free(p))
            .unwrap_or_default()
    };
    let mut language = String::new();

    if let Ok(attrs) = unsafe { token.OpenKey(w!("Attributes")) } {
        if let Ok(ptr) = unsafe { attrs.GetStringValue(w!("Language")) } {
            language = unsafe { pwstr_to_string_and_free(ptr) };
        }
        if name.trim().is_empty()
            && let Ok(ptr) = unsafe { attrs.GetStringValue(w!("Name")) }
        {
            name = unsafe { pwstr_to_string_and_free(ptr) };
        }
    }

    if name.trim().is_empty() {
        name = id.clone();
    }

    Some(SapiVoiceInfo {
        id,
        name: name.trim().to_string(),
        language: language.trim().to_string(),
    })
}

fn enumerate_voice_tokens_in_com() -> Result<Vec<(ISpObjectToken, SapiVoiceInfo)>, CoreError> {
    let category: ISpObjectTokenCategory =
        unsafe { CoCreateInstance(&SpObjectTokenCategory, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| CoreError::Io(format!("CoCreateInstance(SpObjectTokenCategory): {e}")))?;

    unsafe { category.SetId(SPCAT_VOICES, false) }
        .map_err(|e| CoreError::Io(format!("ISpObjectTokenCategory::SetId: {e}")))?;

    let enumerator: IEnumSpObjectTokens =
        unsafe { category.EnumTokens(PCWSTR::null(), PCWSTR::null()) }
            .map_err(|e| CoreError::Io(format!("ISpObjectTokenCategory::EnumTokens: {e}")))?;

    let mut count = 0u32;
    unsafe { enumerator.GetCount(&mut count) }
        .map_err(|e| CoreError::Io(format!("IEnumSpObjectTokens::GetCount: {e}")))?;

    let mut out = Vec::with_capacity(count as usize);
    for idx in 0..count {
        if let Ok(token) = unsafe { enumerator.Item(idx) }
            && let Some(info) = read_token_info(&token)
        {
            out.push((token, info));
        }
    }
    Ok(out)
}

/// Enumerate all installed Windows SAPI 5 voices on the local machine.
pub fn list_sapi_voices() -> Vec<SapiVoiceInfo> {
    if ComGuard::init_sta().is_err() {
        return Vec::new();
    }
    enumerate_voice_tokens_in_com()
        .map(|items| items.into_iter().map(|(_, info)| info).collect())
        .unwrap_or_default()
}

fn apply_voice_config(voice: &ISpVoice, config: &SapiTtsConfig) -> Result<(), CoreError> {
    config.validate()?;
    let tokens = enumerate_voice_tokens_in_com()?;

    let selected = if let Some(requested) = config
        .voice_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        tokens
            .iter()
            .find(|(_, info)| info.id == requested || info.name == requested)
            .or_else(|| {
                tokens
                    .iter()
                    .find(|(_, info)| is_chinese_lang(&info.language))
            })
            .or_else(|| tokens.first())
    } else {
        tokens
            .iter()
            .find(|(_, info)| is_chinese_lang(&info.language))
            .or_else(|| tokens.first())
    };

    if let Some((token, _)) = selected {
        unsafe { voice.SetVoice(token) }
            .map_err(|e| CoreError::Io(format!("ISpVoice::SetVoice failed: {e}")))?;
    }

    unsafe { voice.SetRate(config.rate) }
        .map_err(|e| CoreError::Io(format!("ISpVoice::SetRate failed: {e}")))?;
    unsafe { voice.SetVolume(config.volume) }
        .map_err(|e| CoreError::Io(format!("ISpVoice::SetVolume failed: {e}")))?;
    Ok(())
}

fn synth_in_com(voice: &ISpVoice, text: &str) -> Result<Vec<u8>, CoreError> {
    let mem_stream: IStream = unsafe { CreateStreamOnHGlobal(HGLOBAL::default(), true) }
        .map_err(|e| CoreError::Io(format!("CreateStreamOnHGlobal failed: {e}")))?;

    let sp_stream: ISpStream =
        unsafe { CoCreateInstance(&SpStream, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| CoreError::Io(format!("CoCreateInstance(SpStream) failed: {e}")))?;

    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: SAPI_SAMPLE_RATE,
        nAvgBytesPerSec: SAPI_SAMPLE_RATE * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };

    unsafe { sp_stream.SetBaseStream(&mem_stream, &SPDFID_WAVEFORMATEX, &wfx) }
        .map_err(|e| CoreError::Io(format!("ISpStream::SetBaseStream failed: {e}")))?;

    let sp_unknown: IUnknown = sp_stream
        .cast()
        .map_err(|e| CoreError::Io(format!("ISpStream cast to IUnknown failed: {e}")))?;

    unsafe { voice.SetOutput(&sp_unknown, false) }
        .map_err(|e| CoreError::Io(format!("ISpVoice::SetOutput failed: {e}")))?;

    let text_w = HSTRING::from(text);
    let speak_res = unsafe { voice.Speak(&text_w, SPF_IS_NOT_XML.0 as u32, None) };

    // Always detach the stream from the voice before reading or closing.
    let _ = unsafe { voice.SetOutput(None, false) };
    speak_res.map_err(|e| CoreError::Io(format!("ISpVoice::Speak failed: {e}")))?;

    let mut stat = STATSTG::default();
    unsafe { mem_stream.Stat(&mut stat, STATFLAG_NONAME) }
        .map_err(|e| CoreError::Io(format!("IStream::Stat failed: {e}")))?;

    let total_len = usize::try_from(stat.cbSize).unwrap_or(0);
    unsafe { mem_stream.Seek(0, STREAM_SEEK_SET, None) }
        .map_err(|e| CoreError::Io(format!("IStream::Seek failed: {e}")))?;

    let mut pcm = vec![0u8; total_len];
    let mut offset = 0usize;
    while offset < total_len {
        let remaining = (total_len - offset).min(u32::MAX as usize) as u32;
        let mut read_now = 0u32;
        let hr = unsafe {
            mem_stream.Read(
                pcm[offset..].as_mut_ptr().cast(),
                remaining,
                Some(&mut read_now),
            )
        };
        if hr.is_err() {
            return Err(CoreError::Io(format!("IStream::Read failed: {hr:?}")));
        }
        if read_now == 0 {
            break;
        }
        offset += read_now as usize;
    }
    pcm.truncate(offset);

    let _ = unsafe { sp_stream.Close() };
    Ok(wrap_pcm16_wav(&pcm, SAPI_SAMPLE_RATE, 1))
}

enum WorkerCommand {
    Configure {
        config: SapiTtsConfig,
        reply: Sender<Result<(), CoreError>>,
    },
    Synth {
        text: String,
        reply: Sender<Result<Vec<u8>, CoreError>>,
    },
    Shutdown,
}

struct SapiWorker {
    tx: Sender<WorkerCommand>,
    join: Option<JoinHandle<()>>,
}

impl SapiWorker {
    fn spawn(initial_config: SapiTtsConfig) -> Result<Self, CoreError> {
        let (tx, rx) = mpsc::channel::<WorkerCommand>();
        let (init_tx, init_rx) = mpsc::channel::<Result<(), CoreError>>();

        let join = thread::Builder::new()
            .name("va-sapi-tts".into())
            .spawn(move || {
                let _com = match ComGuard::init_sta() {
                    Ok(guard) => guard,
                    Err(err) => {
                        let _ = init_tx.send(Err(CoreError::Io(err)));
                        return;
                    }
                };
                let voice: ISpVoice =
                    match unsafe { CoCreateInstance(&SpVoice, None, CLSCTX_INPROC_SERVER) } {
                        Ok(v) => v,
                        Err(err) => {
                            let _ = init_tx.send(Err(CoreError::Io(format!(
                                "CoCreateInstance(SpVoice): {err}"
                            ))));
                            return;
                        }
                    };
                if let Err(err) = apply_voice_config(&voice, &initial_config) {
                    let _ = init_tx.send(Err(err));
                    return;
                }
                let _ = init_tx.send(Ok(()));

                while let Ok(cmd) = rx.recv() {
                    match cmd {
                        WorkerCommand::Configure { config, reply } => {
                            let _ = reply.send(apply_voice_config(&voice, &config));
                        }
                        WorkerCommand::Synth { text, reply } => {
                            let _ = reply.send(synth_in_com(&voice, &text));
                        }
                        WorkerCommand::Shutdown => break,
                    }
                }
            })
            .map_err(|e| CoreError::Io(format!("failed to spawn SAPI worker: {e}")))?;

        match init_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                tx,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(CoreError::Io(
                    "SAPI worker exited during initialization".into(),
                ))
            }
        }
    }

    fn configure(&self, config: SapiTtsConfig) -> Result<(), CoreError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerCommand::Configure {
                config,
                reply: reply_tx,
            })
            .map_err(|_| CoreError::Io("SAPI worker unavailable".into()))?;
        reply_rx
            .recv()
            .map_err(|_| CoreError::Io("SAPI worker dropped response".into()))?
    }

    fn synth(&self, text: String) -> Result<Vec<u8>, CoreError> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.tx
            .send(WorkerCommand::Synth {
                text,
                reply: reply_tx,
            })
            .map_err(|_| CoreError::Io("SAPI worker unavailable".into()))?;
        reply_rx
            .recv()
            .map_err(|_| CoreError::Io("SAPI worker dropped response".into()))?
    }
}

impl Drop for SapiWorker {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerCommand::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// Thread-safe (`Send + Sync`) offline Windows SAPI 5 TTS backend with in-memory WAV output
/// and phrase pre-rendering cache.
pub struct SapiTtsBackend {
    config: RwLock<SapiTtsConfig>,
    cache: RwLock<HashMap<String, Vec<u8>>>,
    worker: Mutex<Option<SapiWorker>>,
}

impl Default for SapiTtsBackend {
    fn default() -> Self {
        Self::new(SapiTtsConfig::default()).expect("default SapiTtsConfig is valid")
    }
}

impl SapiTtsBackend {
    pub fn new(config: SapiTtsConfig) -> Result<Self, CoreError> {
        config.validate()?;
        Ok(Self {
            config: RwLock::new(config),
            cache: RwLock::new(HashMap::new()),
            worker: Mutex::new(None),
        })
    }

    pub fn config(&self) -> SapiTtsConfig {
        self.config.read().map(|g| g.clone()).unwrap_or_default()
    }

    /// Update voice/rate/volume and clear the phrase cache.
    pub fn set_config(&self, config: SapiTtsConfig) -> Result<(), CoreError> {
        config.validate()?;
        if let Ok(mut guard) = self.config.write() {
            *guard = config.clone();
        }
        if let Ok(guard) = self.worker.lock()
            && let Some(worker) = guard.as_ref()
        {
            worker.configure(config)?;
        }
        self.clear_cache();
        Ok(())
    }

    pub fn is_cached(&self, text: &str) -> bool {
        self.cache
            .read()
            .map(|guard| guard.contains_key(text))
            .unwrap_or(false)
    }

    pub fn cache_len(&self) -> usize {
        self.cache.read().map(|guard| guard.len()).unwrap_or(0)
    }

    pub fn clear_cache(&self) {
        if let Ok(mut guard) = self.cache.write() {
            guard.clear();
        }
    }

    fn ensure_worker_and_synth(&self, text: &str) -> Result<Vec<u8>, CoreError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| CoreError::Io("SAPI worker lock poisoned".into()))?;
        if guard.is_none() {
            let cfg = self.config();
            *guard = Some(SapiWorker::spawn(cfg)?);
        }
        guard
            .as_ref()
            .expect("worker just initialized")
            .synth(text.to_string())
    }
}

impl TtsBackend for SapiTtsBackend {
    fn warmup(&self) -> Result<(), CoreError> {
        let mut guard = self
            .worker
            .lock()
            .map_err(|_| CoreError::Io("SAPI worker lock poisoned".into()))?;
        if guard.is_none() {
            let cfg = self.config();
            *guard = Some(SapiWorker::spawn(cfg)?);
        }
        Ok(())
    }

    fn prerender(&self, phrases: &[&str]) {
        for &phrase in phrases {
            if phrase.is_empty() || self.is_cached(phrase) {
                continue;
            }
            if let Ok(wav) = self.ensure_worker_and_synth(phrase)
                && let Ok(mut guard) = self.cache.write()
            {
                guard.insert(phrase.to_string(), wav);
            }
        }
    }

    fn synth(&self, text: &str) -> Result<Vec<u8>, CoreError> {
        if let Ok(guard) = self.cache.read()
            && let Some(cached) = guard.get(text)
        {
            return Ok(cached.clone());
        }
        self.ensure_worker_and_synth(text)
    }
}
