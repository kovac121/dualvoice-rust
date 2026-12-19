//! Dynamic FFI bindings to precompiled `sherpa-onnx-c-api.dll` and safe Rust wrappers
//! for Streaming Zipformer ASR, Offline Paraformer ASR, Keyword Spotter (KWS),
//! Silero VAD, and Offline Neural TTS.
//!
//! All `#[repr(C)]` struct definitions match
//! `vendor/sherpa-onnx/include/sherpa-onnx/c-api/c-api.h` field-for-field.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_void};
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use libloading::Library;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use va_core::contracts::{AsrBackend, AsrResult, CoreError, TtsBackend};
use va_core::pinyin::lazy_pinyin;
use windows::Win32::System::LibraryLoader::SetDllDirectoryW;
use windows::core::PCWSTR;

use crate::ring_buffer::{
    f32_to_pcm16_bytes, pcm16_bytes_rms, pcm16_bytes_to_f32, pcm16_to_wav, rms_f32,
};

// ============================================================================
// Raw C-API Struct Definitions (verified against c-api.h)
// ============================================================================

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineTransducerModelConfig {
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub joiner: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineParaformerModelConfig {
    pub encoder: *const c_char,
    pub decoder: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineZipformer2CtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineNemoCtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineToneCtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineModelConfig {
    pub transducer: SherpaOnnxOnlineTransducerModelConfig,
    pub paraformer: SherpaOnnxOnlineParaformerModelConfig,
    pub zipformer2_ctc: SherpaOnnxOnlineZipformer2CtcModelConfig,
    pub tokens: *const c_char,
    pub num_threads: i32,
    pub provider: *const c_char,
    pub debug: i32,
    pub model_type: *const c_char,
    pub modeling_unit: *const c_char,
    pub bpe_vocab: *const c_char,
    pub tokens_buf: *const c_char,
    pub tokens_buf_size: i32,
    pub nemo_ctc: SherpaOnnxOnlineNemoCtcModelConfig,
    pub t_one_ctc: SherpaOnnxOnlineToneCtcModelConfig,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxFeatureConfig {
    pub sample_rate: i32,
    pub feature_dim: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineCtcFstDecoderConfig {
    pub graph: *const c_char,
    pub max_active: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxHomophoneReplacerConfig {
    pub dict_dir: *const c_char,
    pub lexicon: *const c_char,
    pub rule_fsts: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOnlineRecognizerConfig {
    pub feat_config: SherpaOnnxFeatureConfig,
    pub model_config: SherpaOnnxOnlineModelConfig,
    pub decoding_method: *const c_char,
    pub max_active_paths: i32,
    pub enable_endpoint: i32,
    pub rule1_min_trailing_silence: f32,
    pub rule2_min_trailing_silence: f32,
    pub rule3_min_utterance_length: f32,
    pub hotwords_file: *const c_char,
    pub hotwords_score: f32,
    pub ctc_fst_decoder_config: SherpaOnnxOnlineCtcFstDecoderConfig,
    pub rule_fsts: *const c_char,
    pub rule_fars: *const c_char,
    pub blank_penalty: f32,
    pub hotwords_buf: *const c_char,
    pub hotwords_buf_size: i32,
    pub hr: SherpaOnnxHomophoneReplacerConfig,
}

impl Default for SherpaOnnxOnlineRecognizerConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
pub struct SherpaOnnxOnlineRecognizerResult {
    pub text: *const c_char,
    pub tokens: *const c_char,
    pub tokens_arr: *const *const c_char,
    pub timestamps: *mut f32,
    pub count: i32,
    pub json: *const c_char,
}

#[repr(C)]
pub struct SherpaOnnxOnlineRecognizer {
    _private: [u8; 0],
}

#[repr(C)]
pub struct SherpaOnnxOnlineStream {
    _private: [u8; 0],
}

// Offline ASR structs
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTransducerModelConfig {
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub joiner: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineParaformerModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineNemoEncDecCtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineWhisperModelConfig {
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub language: *const c_char,
    pub task: *const c_char,
    pub tail_paddings: i32,
    pub enable_token_timestamps: i32,
    pub enable_segment_timestamps: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineCanaryModelConfig {
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub src_lang: *const c_char,
    pub tgt_lang: *const c_char,
    pub use_pnc: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineCohereTranscribeModelConfig {
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub language: *const c_char,
    pub use_punct: i32,
    pub use_itn: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineFireRedAsrModelConfig {
    pub encoder: *const c_char,
    pub decoder: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineFireRedAsrCtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineMoonshineModelConfig {
    pub preprocessor: *const c_char,
    pub encoder: *const c_char,
    pub uncached_decoder: *const c_char,
    pub cached_decoder: *const c_char,
    pub merged_decoder: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTdnnModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineLMConfig {
    pub model: *const c_char,
    pub scale: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineSenseVoiceModelConfig {
    pub model: *const c_char,
    pub language: *const c_char,
    pub use_itn: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineDolphinModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineZipformerCtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineWenetCtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineOmnilingualAsrCtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineFunAsrNanoModelConfig {
    pub encoder_adaptor: *const c_char,
    pub llm: *const c_char,
    pub embedding: *const c_char,
    pub tokenizer: *const c_char,
    pub system_prompt: *const c_char,
    pub user_prompt: *const c_char,
    pub max_new_tokens: i32,
    pub temperature: f32,
    pub top_p: f32,
    pub seed: i32,
    pub language: *const c_char,
    pub itn: i32,
    pub hotwords: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineQwen3AsrModelConfig {
    pub conv_frontend: *const c_char,
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub tokenizer: *const c_char,
    pub max_total_len: i32,
    pub max_new_tokens: i32,
    pub temperature: f32,
    pub top_p: f32,
    pub seed: i32,
    pub hotwords: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineMedAsrCtcModelConfig {
    pub model: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineModelConfig {
    pub transducer: SherpaOnnxOfflineTransducerModelConfig,
    pub paraformer: SherpaOnnxOfflineParaformerModelConfig,
    pub nemo_ctc: SherpaOnnxOfflineNemoEncDecCtcModelConfig,
    pub whisper: SherpaOnnxOfflineWhisperModelConfig,
    pub tdnn: SherpaOnnxOfflineTdnnModelConfig,
    pub tokens: *const c_char,
    pub num_threads: i32,
    pub debug: i32,
    pub provider: *const c_char,
    pub model_type: *const c_char,
    pub modeling_unit: *const c_char,
    pub bpe_vocab: *const c_char,
    pub telespeech_ctc: *const c_char,
    pub sense_voice: SherpaOnnxOfflineSenseVoiceModelConfig,
    pub moonshine: SherpaOnnxOfflineMoonshineModelConfig,
    pub fire_red_asr: SherpaOnnxOfflineFireRedAsrModelConfig,
    pub dolphin: SherpaOnnxOfflineDolphinModelConfig,
    pub zipformer_ctc: SherpaOnnxOfflineZipformerCtcModelConfig,
    pub canary: SherpaOnnxOfflineCanaryModelConfig,
    pub wenet_ctc: SherpaOnnxOfflineWenetCtcModelConfig,
    pub omnilingual: SherpaOnnxOfflineOmnilingualAsrCtcModelConfig,
    pub medasr: SherpaOnnxOfflineMedAsrCtcModelConfig,
    pub funasr_nano: SherpaOnnxOfflineFunAsrNanoModelConfig,
    pub fire_red_asr_ctc: SherpaOnnxOfflineFireRedAsrCtcModelConfig,
    pub qwen3_asr: SherpaOnnxOfflineQwen3AsrModelConfig,
    pub cohere_transcribe: SherpaOnnxOfflineCohereTranscribeModelConfig,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineRecognizerConfig {
    pub feat_config: SherpaOnnxFeatureConfig,
    pub model_config: SherpaOnnxOfflineModelConfig,
    pub lm_config: SherpaOnnxOfflineLMConfig,
    pub decoding_method: *const c_char,
    pub max_active_paths: i32,
    pub hotwords_file: *const c_char,
    pub hotwords_score: f32,
    pub rule_fsts: *const c_char,
    pub rule_fars: *const c_char,
    pub blank_penalty: f32,
    pub hr: SherpaOnnxHomophoneReplacerConfig,
}

impl Default for SherpaOnnxOfflineRecognizerConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
pub struct SherpaOnnxOfflineRecognizerResult {
    pub text: *const c_char,
    pub timestamps: *mut f32,
    pub count: i32,
    pub tokens: *const c_char,
    pub tokens_arr: *const *const c_char,
    pub json: *const c_char,
    pub lang: *const c_char,
    pub emotion: *const c_char,
    pub event: *const c_char,
    pub durations: *mut f32,
    pub ys_log_probs: *mut f32,
    pub segment_timestamps: *const f32,
    pub segment_durations: *const f32,
    pub segment_texts: *const c_char,
    pub segment_texts_arr: *const *const c_char,
    pub segment_count: i32,
}

#[repr(C)]
pub struct SherpaOnnxOfflineRecognizer {
    _private: [u8; 0],
}

#[repr(C)]
pub struct SherpaOnnxOfflineStream {
    _private: [u8; 0],
}

// Keyword Spotting structs
#[repr(C)]
pub struct SherpaOnnxKeywordResult {
    pub keyword: *const c_char,
    pub tokens: *const c_char,
    pub tokens_arr: *const *const c_char,
    pub count: i32,
    pub timestamps: *mut f32,
    pub start_time: f32,
    pub json: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxKeywordSpotterConfig {
    pub feat_config: SherpaOnnxFeatureConfig,
    pub model_config: SherpaOnnxOnlineModelConfig,
    pub max_active_paths: i32,
    pub num_trailing_blanks: i32,
    pub keywords_score: f32,
    pub keywords_threshold: f32,
    pub keywords_file: *const c_char,
    pub keywords_buf: *const c_char,
    pub keywords_buf_size: i32,
}

impl Default for SherpaOnnxKeywordSpotterConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
pub struct SherpaOnnxKeywordSpotter {
    _private: [u8; 0],
}

// VAD structs
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxSileroVadModelConfig {
    pub model: *const c_char,
    pub threshold: f32,
    pub min_silence_duration: f32,
    pub min_speech_duration: f32,
    pub window_size: i32,
    pub max_speech_duration: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxTenVadModelConfig {
    pub model: *const c_char,
    pub threshold: f32,
    pub min_silence_duration: f32,
    pub min_speech_duration: f32,
    pub window_size: i32,
    pub max_speech_duration: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxVadModelConfig {
    pub silero_vad: SherpaOnnxSileroVadModelConfig,
    pub sample_rate: i32,
    pub num_threads: i32,
    pub provider: *const c_char,
    pub debug: i32,
    pub ten_vad: SherpaOnnxTenVadModelConfig,
}

impl Default for SherpaOnnxVadModelConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
pub struct SherpaOnnxSpeechSegment {
    pub start: i32,
    pub samples: *mut f32,
    pub n: i32,
}

#[repr(C)]
pub struct SherpaOnnxVoiceActivityDetector {
    _private: [u8; 0],
}

// Offline TTS structs
#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsVitsModelConfig {
    pub model: *const c_char,
    pub lexicon: *const c_char,
    pub tokens: *const c_char,
    pub data_dir: *const c_char,
    pub noise_scale: f32,
    pub noise_scale_w: f32,
    pub length_scale: f32,
    pub dict_dir: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsMatchaModelConfig {
    pub acoustic_model: *const c_char,
    pub vocoder: *const c_char,
    pub lexicon: *const c_char,
    pub tokens: *const c_char,
    pub data_dir: *const c_char,
    pub noise_scale: f32,
    pub length_scale: f32,
    pub dict_dir: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsKokoroModelConfig {
    pub model: *const c_char,
    pub voices: *const c_char,
    pub tokens: *const c_char,
    pub data_dir: *const c_char,
    pub length_scale: f32,
    pub dict_dir: *const c_char,
    pub lexicon: *const c_char,
    pub lang: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsKittenModelConfig {
    pub model: *const c_char,
    pub voices: *const c_char,
    pub tokens: *const c_char,
    pub data_dir: *const c_char,
    pub length_scale: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsZipvoiceModelConfig {
    pub tokens: *const c_char,
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub vocoder: *const c_char,
    pub data_dir: *const c_char,
    pub lexicon: *const c_char,
    pub feat_scale: f32,
    pub t_shift: f32,
    pub target_rms: f32,
    pub guidance_scale: f32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsPocketModelConfig {
    pub lm_flow: *const c_char,
    pub lm_main: *const c_char,
    pub encoder: *const c_char,
    pub decoder: *const c_char,
    pub text_conditioner: *const c_char,
    pub vocab_json: *const c_char,
    pub token_scores_json: *const c_char,
    pub voice_embedding_cache_capacity: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsSupertonicModelConfig {
    pub duration_predictor: *const c_char,
    pub text_encoder: *const c_char,
    pub vector_estimator: *const c_char,
    pub vocoder: *const c_char,
    pub tts_json: *const c_char,
    pub unicode_indexer: *const c_char,
    pub voice_style: *const c_char,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsModelConfig {
    pub vits: SherpaOnnxOfflineTtsVitsModelConfig,
    pub num_threads: i32,
    pub debug: i32,
    pub provider: *const c_char,
    pub matcha: SherpaOnnxOfflineTtsMatchaModelConfig,
    pub kokoro: SherpaOnnxOfflineTtsKokoroModelConfig,
    pub kitten: SherpaOnnxOfflineTtsKittenModelConfig,
    pub zipvoice: SherpaOnnxOfflineTtsZipvoiceModelConfig,
    pub pocket: SherpaOnnxOfflineTtsPocketModelConfig,
    pub supertonic: SherpaOnnxOfflineTtsSupertonicModelConfig,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxOfflineTtsConfig {
    pub model: SherpaOnnxOfflineTtsModelConfig,
    pub rule_fsts: *const c_char,
    pub max_num_sentences: i32,
    pub rule_fars: *const c_char,
    pub silence_scale: f32,
}

impl Default for SherpaOnnxOfflineTtsConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
pub struct SherpaOnnxGeneratedAudio {
    pub samples: *const f32,
    pub n: i32,
    pub sample_rate: i32,
}

#[repr(C)]
#[derive(Copy, Clone)]
pub struct SherpaOnnxGenerationConfig {
    pub silence_scale: f32,
    pub speed: f32,
    pub sid: i32,
    pub reference_audio: *const f32,
    pub reference_audio_len: i32,
    pub reference_sample_rate: i32,
    pub reference_text: *const c_char,
    pub num_steps: i32,
    pub extra: *const c_char,
}

impl Default for SherpaOnnxGenerationConfig {
    fn default() -> Self {
        unsafe { std::mem::zeroed() }
    }
}

#[repr(C)]
pub struct SherpaOnnxOfflineTts {
    _private: [u8; 0],
}

type TtsProgressCallbackWithArg =
    Option<unsafe extern "C" fn(samples: *const f32, n: i32, p: f32, arg: *mut c_void) -> i32>;

// ============================================================================
// Dynamic Library Loader (SherpaApi)
// ============================================================================

/// Dynamically loaded `sherpa-onnx-c-api.dll` function table.
///
/// Owns both `sherpa-onnx-c-api.dll` and any preloaded sibling `onnxruntime.dll`
/// so DLL handles remain valid for the entire lifetime of every recognizer/VAD/KWS/TTS wrapper.
pub struct SherpaApi {
    _lib: Library,
    _ort_lib: Option<Library>,
    dll_path: Option<PathBuf>,

    // Version
    get_version_str: unsafe extern "C" fn() -> *const c_char,
    get_ort_version_str: Option<unsafe extern "C" fn() -> *const c_char>,

    // Online ASR
    create_online_recognizer: unsafe extern "C" fn(
        *const SherpaOnnxOnlineRecognizerConfig,
    ) -> *const SherpaOnnxOnlineRecognizer,
    destroy_online_recognizer: unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizer),
    create_online_stream:
        unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizer) -> *const SherpaOnnxOnlineStream,
    create_online_stream_with_hotwords: unsafe extern "C" fn(
        *const SherpaOnnxOnlineRecognizer,
        *const c_char,
    ) -> *const SherpaOnnxOnlineStream,
    destroy_online_stream: unsafe extern "C" fn(*const SherpaOnnxOnlineStream),
    online_stream_accept_waveform:
        unsafe extern "C" fn(*const SherpaOnnxOnlineStream, i32, *const f32, i32),
    is_online_stream_ready: unsafe extern "C" fn(
        *const SherpaOnnxOnlineRecognizer,
        *const SherpaOnnxOnlineStream,
    ) -> i32,
    decode_online_stream:
        unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizer, *const SherpaOnnxOnlineStream),
    get_online_stream_result: unsafe extern "C" fn(
        *const SherpaOnnxOnlineRecognizer,
        *const SherpaOnnxOnlineStream,
    ) -> *const SherpaOnnxOnlineRecognizerResult,
    destroy_online_recognizer_result: unsafe extern "C" fn(*const SherpaOnnxOnlineRecognizerResult),
    online_stream_input_finished: unsafe extern "C" fn(*const SherpaOnnxOnlineStream),

    // Offline ASR
    create_offline_recognizer: unsafe extern "C" fn(
        *const SherpaOnnxOfflineRecognizerConfig,
    ) -> *const SherpaOnnxOfflineRecognizer,
    destroy_offline_recognizer: unsafe extern "C" fn(*const SherpaOnnxOfflineRecognizer),
    create_offline_stream:
        unsafe extern "C" fn(*const SherpaOnnxOfflineRecognizer) -> *const SherpaOnnxOfflineStream,
    destroy_offline_stream: unsafe extern "C" fn(*const SherpaOnnxOfflineStream),
    accept_waveform_offline:
        unsafe extern "C" fn(*const SherpaOnnxOfflineStream, i32, *const f32, i32),
    decode_offline_stream:
        unsafe extern "C" fn(*const SherpaOnnxOfflineRecognizer, *const SherpaOnnxOfflineStream),
    get_offline_stream_result: unsafe extern "C" fn(
        *const SherpaOnnxOfflineStream,
    )
        -> *const SherpaOnnxOfflineRecognizerResult,
    destroy_offline_recognizer_result:
        unsafe extern "C" fn(*const SherpaOnnxOfflineRecognizerResult),

    // Keyword Spotting
    create_keyword_spotter: unsafe extern "C" fn(
        *const SherpaOnnxKeywordSpotterConfig,
    ) -> *const SherpaOnnxKeywordSpotter,
    destroy_keyword_spotter: unsafe extern "C" fn(*const SherpaOnnxKeywordSpotter),
    create_keyword_stream:
        unsafe extern "C" fn(*const SherpaOnnxKeywordSpotter) -> *const SherpaOnnxOnlineStream,
    is_keyword_stream_ready:
        unsafe extern "C" fn(*const SherpaOnnxKeywordSpotter, *const SherpaOnnxOnlineStream) -> i32,
    decode_keyword_stream:
        unsafe extern "C" fn(*const SherpaOnnxKeywordSpotter, *const SherpaOnnxOnlineStream),
    reset_keyword_stream:
        unsafe extern "C" fn(*const SherpaOnnxKeywordSpotter, *const SherpaOnnxOnlineStream),
    get_keyword_result: unsafe extern "C" fn(
        *const SherpaOnnxKeywordSpotter,
        *const SherpaOnnxOnlineStream,
    ) -> *const SherpaOnnxKeywordResult,
    destroy_keyword_result: unsafe extern "C" fn(*const SherpaOnnxKeywordResult),

    // VAD
    create_vad: unsafe extern "C" fn(
        *const SherpaOnnxVadModelConfig,
        f32,
    ) -> *const SherpaOnnxVoiceActivityDetector,
    destroy_vad: unsafe extern "C" fn(*const SherpaOnnxVoiceActivityDetector),
    vad_accept_waveform:
        unsafe extern "C" fn(*const SherpaOnnxVoiceActivityDetector, *const f32, i32),
    vad_empty: unsafe extern "C" fn(*const SherpaOnnxVoiceActivityDetector) -> i32,
    vad_detected: unsafe extern "C" fn(*const SherpaOnnxVoiceActivityDetector) -> i32,
    vad_pop: unsafe extern "C" fn(*const SherpaOnnxVoiceActivityDetector),
    vad_front: unsafe extern "C" fn(
        *const SherpaOnnxVoiceActivityDetector,
    ) -> *const SherpaOnnxSpeechSegment,
    destroy_speech_segment: unsafe extern "C" fn(*const SherpaOnnxSpeechSegment),
    vad_reset: unsafe extern "C" fn(*const SherpaOnnxVoiceActivityDetector),
    vad_flush: unsafe extern "C" fn(*const SherpaOnnxVoiceActivityDetector),

    // Offline TTS
    create_offline_tts:
        unsafe extern "C" fn(*const SherpaOnnxOfflineTtsConfig) -> *const SherpaOnnxOfflineTts,
    destroy_offline_tts: unsafe extern "C" fn(*const SherpaOnnxOfflineTts),
    offline_tts_sample_rate: unsafe extern "C" fn(*const SherpaOnnxOfflineTts) -> i32,
    offline_tts_num_speakers: unsafe extern "C" fn(*const SherpaOnnxOfflineTts) -> i32,
    offline_tts_generate_with_config: unsafe extern "C" fn(
        *const SherpaOnnxOfflineTts,
        *const c_char,
        *const SherpaOnnxGenerationConfig,
        TtsProgressCallbackWithArg,
        *mut c_void,
    ) -> *const SherpaOnnxGeneratedAudio,
    offline_tts_generate: unsafe extern "C" fn(
        *const SherpaOnnxOfflineTts,
        *const c_char,
        i32,
        f32,
    ) -> *const SherpaOnnxGeneratedAudio,
    destroy_offline_tts_generated_audio: unsafe extern "C" fn(*const SherpaOnnxGeneratedAudio),
}

// All symbols are immutable C function pointers and Library handles are thread-safe.
unsafe impl Send for SherpaApi {}
unsafe impl Sync for SherpaApi {}

static GLOBAL_SHERPA_API: OnceLock<Arc<SherpaApi>> = OnceLock::new();
static DLL_LOAD_LOCK: Mutex<()> = Mutex::new(());

fn load_symbol<T: Copy>(lib: &Library, name: &[u8]) -> Result<T, CoreError> {
    unsafe {
        lib.get::<T>(name).map(|sym| *sym).map_err(|e| {
            let sym_name = String::from_utf8_lossy(name);
            CoreError::Io(format!(
                "missing symbol {sym_name} in sherpa-onnx-c-api.dll: {e}"
            ))
        })
    }
}

/// Candidate paths searched in strict priority order for `sherpa-onnx-c-api.dll`.
pub fn resolve_sherpa_dll_candidates(override_path: Option<&Path>) -> Vec<PathBuf> {
    const DLL_NAME: &str = "sherpa-onnx-c-api.dll";
    const VENDOR_REL: &str = "vendor/sherpa-onnx/lib/sherpa-onnx-c-api.dll";

    let mut candidates = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !candidates.contains(&p) {
            candidates.push(p);
        }
    };

    // 1. Explicit override path
    if let Some(ov) = override_path {
        if ov.is_dir() {
            push_unique(ov.join(DLL_NAME));
        } else {
            push_unique(ov.to_path_buf());
        }
    }

    // 2. Directory of current_exe()
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        push_unique(dir.join(DLL_NAME));
    }

    // 3. vendor/sherpa-onnx/lib/sherpa-onnx-c-api.dll relative to cwd / exe / ancestors (up to 4 levels)
    let mut roots = Vec::new();
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        roots.push(dir.to_path_buf());
    }
    for root in roots {
        let mut cur = Some(root.as_path());
        for _ in 0..=4 {
            if let Some(dir) = cur {
                push_unique(dir.join(VENDOR_REL));
                push_unique(dir.join("rust").join(VENDOR_REL));
                cur = dir.parent();
            } else {
                break;
            }
        }
    }

    // 4. System PATH fallback
    push_unique(PathBuf::from(DLL_NAME));
    candidates
}

fn load_library_with_sibling_ort(
    dll_path: &Path,
) -> Result<(Library, Option<Library>), libloading::Error> {
    let _guard = DLL_LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    let parent_dir = dll_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty() && p.is_dir());

    let mut ort_lib = None;
    let mut set_dir = false;

    if let Some(dir) = parent_dir {
        let mut wide: Vec<u16> = dir
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        unsafe {
            if SetDllDirectoryW(PCWSTR(wide.as_mut_ptr())).is_ok() {
                set_dir = true;
            }
        }
        let sibling_ort = dir.join("onnxruntime.dll");
        if sibling_ort.is_file() {
            // Pre-load sibling onnxruntime.dll so Windows resolves imports to the exact bundled DLL.
            if let Ok(loaded) = unsafe { Library::new(&sibling_ort) } {
                ort_lib = Some(loaded);
            }
        }
    }

    let res = unsafe { Library::new(dll_path) };

    if set_dir {
        unsafe {
            let _ = SetDllDirectoryW(PCWSTR::null());
        }
    }

    res.map(|lib| (lib, ort_lib))
}

impl SherpaApi {
    /// Return a cached process-wide `Arc<SherpaApi>` loaded using the standard search order.
    pub fn global() -> Result<Arc<Self>, CoreError> {
        if let Some(api) = GLOBAL_SHERPA_API.get() {
            return Ok(Arc::clone(api));
        }
        let loaded = Arc::new(Self::load(None)?);
        let _ = GLOBAL_SHERPA_API.set(Arc::clone(&loaded));
        Ok(GLOBAL_SHERPA_API.get().map(Arc::clone).unwrap_or(loaded))
    }

    /// Load `sherpa-onnx-c-api.dll` dynamically, optionally preferring `override_path`.
    pub fn load(override_path: Option<&Path>) -> Result<Self, CoreError> {
        let candidates = resolve_sherpa_dll_candidates(override_path);
        let mut last_err = String::new();
        let mut loaded: Option<(Library, Option<Library>, Option<PathBuf>)> = None;

        for candidate in &candidates {
            let is_bare_name = candidate.components().count() == 1;
            if !is_bare_name && !candidate.is_file() {
                continue;
            }
            match load_library_with_sibling_ort(candidate) {
                Ok((lib, ort_lib)) => {
                    loaded = Some((
                        lib,
                        ort_lib,
                        if is_bare_name {
                            None
                        } else {
                            Some(candidate.clone())
                        },
                    ));
                    break;
                }
                Err(e) => {
                    last_err = format!("{}: {e}", candidate.display());
                }
            }
        }

        let (lib, ort_lib, dll_path) = loaded.ok_or_else(|| {
            CoreError::Io(format!(
                "failed to load sherpa-onnx-c-api.dll (last error: {last_err})"
            ))
        })?;

        let api = Self {
            get_version_str: load_symbol(&lib, b"SherpaOnnxGetVersionStr\0")?,
            get_ort_version_str: load_symbol(&lib, b"SherpaOnnxGetOnnxruntimeVersionStr\0").ok(),

            create_online_recognizer: load_symbol(&lib, b"SherpaOnnxCreateOnlineRecognizer\0")?,
            destroy_online_recognizer: load_symbol(&lib, b"SherpaOnnxDestroyOnlineRecognizer\0")?,
            create_online_stream: load_symbol(&lib, b"SherpaOnnxCreateOnlineStream\0")?,
            create_online_stream_with_hotwords: load_symbol(
                &lib,
                b"SherpaOnnxCreateOnlineStreamWithHotwords\0",
            )?,
            destroy_online_stream: load_symbol(&lib, b"SherpaOnnxDestroyOnlineStream\0")?,
            online_stream_accept_waveform: load_symbol(
                &lib,
                b"SherpaOnnxOnlineStreamAcceptWaveform\0",
            )?,
            is_online_stream_ready: load_symbol(&lib, b"SherpaOnnxIsOnlineStreamReady\0")?,
            decode_online_stream: load_symbol(&lib, b"SherpaOnnxDecodeOnlineStream\0")?,
            get_online_stream_result: load_symbol(&lib, b"SherpaOnnxGetOnlineStreamResult\0")?,
            destroy_online_recognizer_result: load_symbol(
                &lib,
                b"SherpaOnnxDestroyOnlineRecognizerResult\0",
            )?,
            online_stream_input_finished: load_symbol(
                &lib,
                b"SherpaOnnxOnlineStreamInputFinished\0",
            )?,

            create_offline_recognizer: load_symbol(&lib, b"SherpaOnnxCreateOfflineRecognizer\0")?,
            destroy_offline_recognizer: load_symbol(&lib, b"SherpaOnnxDestroyOfflineRecognizer\0")?,
            create_offline_stream: load_symbol(&lib, b"SherpaOnnxCreateOfflineStream\0")?,
            destroy_offline_stream: load_symbol(&lib, b"SherpaOnnxDestroyOfflineStream\0")?,
            accept_waveform_offline: load_symbol(&lib, b"SherpaOnnxAcceptWaveformOffline\0")?,
            decode_offline_stream: load_symbol(&lib, b"SherpaOnnxDecodeOfflineStream\0")?,
            get_offline_stream_result: load_symbol(&lib, b"SherpaOnnxGetOfflineStreamResult\0")?,
            destroy_offline_recognizer_result: load_symbol(
                &lib,
                b"SherpaOnnxDestroyOfflineRecognizerResult\0",
            )?,

            create_keyword_spotter: load_symbol(&lib, b"SherpaOnnxCreateKeywordSpotter\0")?,
            destroy_keyword_spotter: load_symbol(&lib, b"SherpaOnnxDestroyKeywordSpotter\0")?,
            create_keyword_stream: load_symbol(&lib, b"SherpaOnnxCreateKeywordStream\0")?,
            is_keyword_stream_ready: load_symbol(&lib, b"SherpaOnnxIsKeywordStreamReady\0")?,
            decode_keyword_stream: load_symbol(&lib, b"SherpaOnnxDecodeKeywordStream\0")?,
            reset_keyword_stream: load_symbol(&lib, b"SherpaOnnxResetKeywordStream\0")?,
            get_keyword_result: load_symbol(&lib, b"SherpaOnnxGetKeywordResult\0")?,
            destroy_keyword_result: load_symbol(&lib, b"SherpaOnnxDestroyKeywordResult\0")?,

            create_vad: load_symbol(&lib, b"SherpaOnnxCreateVoiceActivityDetector\0")?,
            destroy_vad: load_symbol(&lib, b"SherpaOnnxDestroyVoiceActivityDetector\0")?,
            vad_accept_waveform: load_symbol(
                &lib,
                b"SherpaOnnxVoiceActivityDetectorAcceptWaveform\0",
            )?,
            vad_empty: load_symbol(&lib, b"SherpaOnnxVoiceActivityDetectorEmpty\0")?,
            vad_detected: load_symbol(&lib, b"SherpaOnnxVoiceActivityDetectorDetected\0")?,
            vad_pop: load_symbol(&lib, b"SherpaOnnxVoiceActivityDetectorPop\0")?,
            vad_front: load_symbol(&lib, b"SherpaOnnxVoiceActivityDetectorFront\0")?,
            destroy_speech_segment: load_symbol(&lib, b"SherpaOnnxDestroySpeechSegment\0")?,
            vad_reset: load_symbol(&lib, b"SherpaOnnxVoiceActivityDetectorReset\0")?,
            vad_flush: load_symbol(&lib, b"SherpaOnnxVoiceActivityDetectorFlush\0")?,

            create_offline_tts: load_symbol(&lib, b"SherpaOnnxCreateOfflineTts\0")?,
            destroy_offline_tts: load_symbol(&lib, b"SherpaOnnxDestroyOfflineTts\0")?,
            offline_tts_sample_rate: load_symbol(&lib, b"SherpaOnnxOfflineTtsSampleRate\0")?,
            offline_tts_num_speakers: load_symbol(&lib, b"SherpaOnnxOfflineTtsNumSpeakers\0")?,
            offline_tts_generate_with_config: load_symbol(
                &lib,
                b"SherpaOnnxOfflineTtsGenerateWithConfig\0",
            )?,
            offline_tts_generate: load_symbol(&lib, b"SherpaOnnxOfflineTtsGenerate\0")?,
            destroy_offline_tts_generated_audio: load_symbol(
                &lib,
                b"SherpaOnnxDestroyOfflineTtsGeneratedAudio\0",
            )?,

            _lib: lib,
            _ort_lib: ort_lib,
            dll_path,
        };

        Ok(api)
    }

    /// Return the loaded `sherpa-onnx` version string (e.g. `"1.12.x"`).
    pub fn version(&self) -> String {
        unsafe { c_str_to_string((self.get_version_str)()) }
    }

    /// Return the bundled `onnxruntime` version string if exported by the DLL.
    pub fn onnxruntime_version(&self) -> Option<String> {
        self.get_ort_version_str
            .map(|f| unsafe { c_str_to_string(f()) })
    }

    /// Resolved path of `sherpa-onnx-c-api.dll` if loaded from an explicit filesystem path.
    pub fn dll_path(&self) -> Option<&Path> {
        self.dll_path.as_deref()
    }
}

// ============================================================================
// CString / Path Helpers
// ============================================================================

fn path_to_cstring(path: &Path) -> Result<CString, CoreError> {
    let s = path.to_string_lossy();
    CString::new(s.as_ref())
        .map_err(|_| CoreError::Validation(format!("path contains interior NUL byte: {s}")))
}

fn str_to_cstring(s: &str) -> Result<CString, CoreError> {
    CString::new(s).map_err(|_| CoreError::Validation("string contains interior NUL byte".into()))
}

unsafe fn c_str_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr).to_string_lossy().into_owned() }
}

fn ensure_file(path: &Path, label: &str) -> Result<(), CoreError> {
    if !path.is_file() {
        return Err(CoreError::Io(format!(
            "missing {label} file: {}",
            path.display()
        )));
    }
    Ok(())
}

// ============================================================================
// BPE / Tokens Hotword OOV & Digit Filter (AGENTS.md §5.1)
// ============================================================================

fn load_first_column_set(path: &Path) -> HashSet<String> {
    let Ok(content) = fs::read_to_string(path) else {
        return HashSet::new();
    };
    let mut set = HashSet::new();
    for line in content.lines() {
        if let Some(first) = line.split_whitespace().next()
            && !first.is_empty()
        {
            set.insert(first.to_string());
        }
    }
    set
}

#[inline]
fn is_cjk_char(ch: char) -> bool {
    ('\u{4e00}'..='\u{9fff}').contains(&ch)
}

/// Verify that an uppercase ASCII word can be completely tokenized by SentencePiece `bpe.vocab`.
fn can_segment_bpe_word(upper_word: &str, bpe_vocab: &HashSet<String>) -> bool {
    if bpe_vocab.is_empty() {
        return true;
    }
    let prefixed = format!("\u{2581}{upper_word}");
    let try_segment = |target: &str| -> bool {
        let char_offsets: Vec<usize> = target
            .char_indices()
            .map(|(i, _)| i)
            .chain(std::iter::once(target.len()))
            .collect();
        let n = char_offsets.len() - 1;
        let mut dp = vec![false; n + 1];
        dp[0] = true;
        for i in 0..n {
            if !dp[i] {
                continue;
            }
            for j in (i + 1)..=n {
                let slice = &target[char_offsets[i]..char_offsets[j]];
                if bpe_vocab.contains(slice) {
                    dp[j] = true;
                }
            }
        }
        dp[n]
    };
    try_segment(&prefixed) || try_segment(upper_word)
}

/// Filter and normalize hotword phrases against `bpe.vocab` and `tokens.txt`.
///
/// Enforces the `AGENTS.md §5.1` fix matching `core/backends/offline.py`:
/// - Rejects any hotword containing digits (`0-9`) or OOV symbols (punctuation/emojis/foreign scripts).
/// - Rejects any CJK character missing from `tokens.txt` (when provided).
/// - Rejects any single-character CJK hotword (prevents over-triggering common characters).
/// - Rejects any single-letter ASCII fragment or ASCII word not representable by `bpe.vocab`.
/// - Joins adjacent CJK characters without spaces and uppercases valid ASCII words.
pub fn filter_hotwords_with_bpe_vocab(
    hotwords: &[String],
    bpe_vocab_path: Option<&Path>,
    tokens_path: Option<&Path>,
) -> Vec<String> {
    let bpe_vocab = bpe_vocab_path
        .map(load_first_column_set)
        .unwrap_or_default();
    let token_set = tokens_path.map(load_first_column_set).unwrap_or_default();
    let allow_ascii = bpe_vocab_path.is_none() || !bpe_vocab.is_empty();

    let mut seen: HashSet<String> = HashSet::new();
    let mut result: Vec<String> = Vec::new();

    for raw in hotwords {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.chars().count() > 24 {
            continue;
        }

        // Strict character-level gate: reject digits and any OOV symbols immediately.
        let mut tokens: Vec<(bool, String)> = Vec::new();
        let mut ascii_run = String::new();
        let mut valid = true;

        let flush_ascii = |run: &mut String,
                           tokens: &mut Vec<(bool, String)>,
                           allow_ascii: bool,
                           bpe_vocab: &HashSet<String>|
         -> bool {
            if run.is_empty() {
                return true;
            }
            let word = std::mem::take(run);
            if !allow_ascii || word.len() < 2 {
                return false;
            }
            let upper = word.to_ascii_uppercase();
            if !can_segment_bpe_word(&upper, bpe_vocab) {
                return false;
            }
            tokens.push((false, upper));
            true
        };

        for ch in trimmed.chars() {
            if ch.is_ascii_alphabetic() {
                ascii_run.push(ch);
            } else if is_cjk_char(ch) {
                if !flush_ascii(&mut ascii_run, &mut tokens, allow_ascii, &bpe_vocab) {
                    valid = false;
                    break;
                }
                let s = ch.to_string();
                if !token_set.is_empty() && !token_set.contains(&s) {
                    valid = false;
                    break;
                }
                tokens.push((true, s));
            } else if ch.is_whitespace() || ch == '-' {
                if !flush_ascii(&mut ascii_run, &mut tokens, allow_ascii, &bpe_vocab) {
                    valid = false;
                    break;
                }
            } else {
                // Reject digits (0-9) and all OOV symbols (@, #, $, ★, non-CJK/non-ASCII, etc.).
                valid = false;
                break;
            }
        }

        if valid && !flush_ascii(&mut ascii_run, &mut tokens, allow_ascii, &bpe_vocab) {
            valid = false;
        }
        if !valid || tokens.is_empty() {
            continue;
        }
        // Skip single-character Chinese hotwords to avoid over-triggering common words.
        if tokens.len() == 1 && tokens[0].0 {
            continue;
        }

        let mut parts: Vec<String> = Vec::new();
        let mut prev_cjk: Option<bool> = None;
        for (is_cjk, tok) in tokens {
            match prev_cjk {
                None => parts.push(tok),
                Some(true) if is_cjk => {
                    if let Some(last) = parts.last_mut() {
                        last.push_str(&tok);
                    }
                }
                _ => parts.push(tok),
            }
            prev_cjk = Some(is_cjk);
        }

        let formatted = parts.join(" ");
        let key = formatted.to_lowercase();
        if seen.insert(key) {
            result.push(formatted);
        }
    }

    result
}

/// Format filtered hotword phrases into a `sherpa-onnx` `hotwords_buf` string.
pub fn format_hotwords_buf(filtered_phrases: &[String], boost: f32) -> String {
    filtered_phrases
        .iter()
        .map(|phrase| format!("{phrase} :{boost:.1}"))
        .collect::<Vec<_>>()
        .join("\n")
}

// ============================================================================
// Streaming Zipformer ASR Backend
// ============================================================================

/// Configuration for [`StreamingZipformerBackend`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamingZipformerConfig {
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub joiner: PathBuf,
    pub tokens: PathBuf,
    #[serde(default)]
    pub bpe_vocab: Option<PathBuf>,
    #[serde(default)]
    pub modeling_unit: Option<String>,
    #[serde(default = "default_asr_threads")]
    pub num_threads: i32,
    #[serde(default = "default_max_active_paths")]
    pub max_active_paths: i32,
    #[serde(default = "default_hotwords_score")]
    pub hotwords_score: f32,
    #[serde(default = "default_silence_rms")]
    pub silence_rms: f32,
    #[serde(default = "default_tail_pad_s")]
    pub tail_pad_s: f32,
    #[serde(default = "default_provider")]
    pub provider: String,
}

fn default_asr_threads() -> i32 {
    2
}
fn default_max_active_paths() -> i32 {
    6
}
fn default_hotwords_score() -> f32 {
    1.6
}
fn default_silence_rms() -> f32 {
    0.001
}
fn default_tail_pad_s() -> f32 {
    0.50
}
fn default_provider() -> String {
    "cpu".to_string()
}

struct OnlineRecognizerHandle {
    api: Arc<SherpaApi>,
    ptr: *const SherpaOnnxOnlineRecognizer,
}

unsafe impl Send for OnlineRecognizerHandle {}
unsafe impl Sync for OnlineRecognizerHandle {}

impl Drop for OnlineRecognizerHandle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.api.destroy_online_recognizer)(self.ptr);
            }
        }
    }
}

/// Pure-CPU streaming bilingual Zipformer Transducer with runtime hotword boosting.
pub struct StreamingZipformerBackend {
    recognizer: Arc<OnlineRecognizerHandle>,
    tokens_path: PathBuf,
    bpe_vocab_path: Option<PathBuf>,
    hotwords_score: f32,
    silence_rms: f32,
    tail_pad_s: f32,
    hotwords_buf: Mutex<String>,
}

impl StreamingZipformerBackend {
    pub const MODEL_NAME: &'static str = "streaming-zipformer-bilingual-zh-en";

    /// Create a new streaming Zipformer backend using the global `SherpaApi`.
    pub fn new(config: StreamingZipformerConfig) -> Result<Self, CoreError> {
        let api = SherpaApi::global()?;
        Self::with_api(api, config)
    }

    /// Create a new streaming Zipformer backend using a specific `SherpaApi` instance.
    pub fn with_api(
        api: Arc<SherpaApi>,
        config: StreamingZipformerConfig,
    ) -> Result<Self, CoreError> {
        ensure_file(&config.encoder, "encoder")?;
        ensure_file(&config.decoder, "decoder")?;
        ensure_file(&config.joiner, "joiner")?;
        ensure_file(&config.tokens, "tokens")?;
        if let Some(ref bpe) = config.bpe_vocab {
            ensure_file(bpe, "bpe_vocab")?;
        }
        if !(0.0..=0.01).contains(&config.silence_rms) {
            return Err(CoreError::Validation(
                "silence_rms must be between 0.0 and 0.01".into(),
            ));
        }

        let c_encoder = path_to_cstring(&config.encoder)?;
        let c_decoder = path_to_cstring(&config.decoder)?;
        let c_joiner = path_to_cstring(&config.joiner)?;
        let c_tokens = path_to_cstring(&config.tokens)?;
        let c_bpe = match &config.bpe_vocab {
            Some(p) => Some(path_to_cstring(p)?),
            None => None,
        };
        let modeling_unit_str = config.modeling_unit.clone().unwrap_or_else(|| {
            if config.bpe_vocab.is_some() {
                "cjkchar+bpe".to_string()
            } else {
                "cjkchar".to_string()
            }
        });
        let c_modeling_unit = str_to_cstring(&modeling_unit_str)?;
        let c_provider = str_to_cstring(&config.provider)?;
        let c_decoding_method = str_to_cstring("modified_beam_search")?;

        let mut c_cfg = SherpaOnnxOnlineRecognizerConfig::default();
        c_cfg.feat_config.sample_rate = 16_000;
        c_cfg.feat_config.feature_dim = 80;
        c_cfg.model_config.transducer.encoder = c_encoder.as_ptr();
        c_cfg.model_config.transducer.decoder = c_decoder.as_ptr();
        c_cfg.model_config.transducer.joiner = c_joiner.as_ptr();
        c_cfg.model_config.tokens = c_tokens.as_ptr();
        c_cfg.model_config.num_threads = config.num_threads.max(1);
        c_cfg.model_config.provider = c_provider.as_ptr();
        c_cfg.model_config.debug = 0;
        c_cfg.model_config.modeling_unit = c_modeling_unit.as_ptr();
        if let Some(ref bpe) = c_bpe {
            c_cfg.model_config.bpe_vocab = bpe.as_ptr();
        }
        c_cfg.decoding_method = c_decoding_method.as_ptr();
        c_cfg.max_active_paths = config.max_active_paths.max(1);
        c_cfg.hotwords_score = config.hotwords_score;

        let ptr = unsafe { (api.create_online_recognizer)(&c_cfg) };
        if ptr.is_null() {
            return Err(CoreError::Io(
                "SherpaOnnxCreateOnlineRecognizer returned NULL".into(),
            ));
        }

        Ok(Self {
            recognizer: Arc::new(OnlineRecognizerHandle { api, ptr }),
            tokens_path: config.tokens,
            bpe_vocab_path: config.bpe_vocab,
            hotwords_score: config.hotwords_score,
            silence_rms: config.silence_rms,
            tail_pad_s: config.tail_pad_s.max(0.0),
            hotwords_buf: Mutex::new(String::new()),
        })
    }

    /// Filter and install per-stream hotwords (rejecting digits and OOV tokens).
    ///
    /// Returns the number of accepted hotword phrases.
    pub fn set_hotwords(&self, hotwords: &[String]) -> usize {
        let filtered = filter_hotwords_with_bpe_vocab(
            hotwords,
            self.bpe_vocab_path.as_deref(),
            Some(&self.tokens_path),
        );
        let count = filtered.len();
        let buf = format_hotwords_buf(&filtered, self.hotwords_score);
        *self.hotwords_buf.lock().unwrap_or_else(|e| e.into_inner()) = buf;
        count
    }

    /// Return the currently active formatted `hotwords_buf` string.
    pub fn hotwords_buf(&self) -> String {
        self.hotwords_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Begin a new incremental streaming recognition session (16 kHz mono `f32`).
    pub fn start_stream(&self) -> Result<StreamingSession, CoreError> {
        self.start_stream_with_rate(16_000)
    }

    /// Begin a new incremental streaming recognition session at a custom sample rate.
    pub fn start_stream_with_rate(&self, sample_rate: i32) -> Result<StreamingSession, CoreError> {
        if sample_rate <= 0 {
            return Err(CoreError::Validation("sample_rate must be positive".into()));
        }
        let hotwords = self
            .hotwords_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let stream_ptr = if !hotwords.is_empty() {
            if let Ok(c_hw) = CString::new(hotwords.as_str()) {
                let s = unsafe {
                    (self.recognizer.api.create_online_stream_with_hotwords)(
                        self.recognizer.ptr,
                        c_hw.as_ptr(),
                    )
                };
                if !s.is_null() {
                    s
                } else {
                    // Clean fallback if decoder rejected hotwords.
                    self.hotwords_buf
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clear();
                    unsafe { (self.recognizer.api.create_online_stream)(self.recognizer.ptr) }
                }
            } else {
                unsafe { (self.recognizer.api.create_online_stream)(self.recognizer.ptr) }
            }
        } else {
            unsafe { (self.recognizer.api.create_online_stream)(self.recognizer.ptr) }
        };

        if stream_ptr.is_null() {
            return Err(CoreError::Io(
                "SherpaOnnxCreateOnlineStream returned NULL".into(),
            ));
        }

        Ok(StreamingSession {
            recognizer: Arc::clone(&self.recognizer),
            stream: stream_ptr,
            sample_rate,
            silence_rms: self.silence_rms,
            tail_pad_s: self.tail_pad_s,
            max_rms: 0.0,
            has_audio: false,
            started: Instant::now(),
        })
    }
}

/// Active incremental streaming ASR session owned by the caller.
pub struct StreamingSession {
    recognizer: Arc<OnlineRecognizerHandle>,
    stream: *const SherpaOnnxOnlineStream,
    sample_rate: i32,
    silence_rms: f32,
    tail_pad_s: f32,
    max_rms: f32,
    has_audio: bool,
    started: Instant,
}

unsafe impl Send for StreamingSession {}

impl StreamingSession {
    /// Feed a chunk of mono `[-1.0, 1.0]` floating-point samples and advance decoding.
    pub fn accept_samples(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        let rms = rms_f32(samples);
        if rms > self.max_rms {
            self.max_rms = rms;
        }
        self.has_audio = true;

        unsafe {
            (self.recognizer.api.online_stream_accept_waveform)(
                self.stream,
                self.sample_rate,
                samples.as_ptr(),
                samples.len().min(i32::MAX as usize) as i32,
            );
            while (self.recognizer.api.is_online_stream_ready)(self.recognizer.ptr, self.stream)
                != 0
            {
                (self.recognizer.api.decode_online_stream)(self.recognizer.ptr, self.stream);
            }
        }
    }

    /// Query the current incremental transcript snapshot.
    pub fn partial_text(&self) -> String {
        unsafe {
            let res =
                (self.recognizer.api.get_online_stream_result)(self.recognizer.ptr, self.stream);
            if res.is_null() {
                return String::new();
            }
            let text = c_str_to_string((*res).text).trim().to_string();
            (self.recognizer.api.destroy_online_recognizer_result)(res);
            text
        }
    }

    /// Pad tail silence, flush remaining frames, and return the final [`AsrResult`].
    pub fn finish(self) -> AsrResult {
        if !self.has_audio || self.max_rms < self.silence_rms {
            let mut res = AsrResult::new(
                "",
                StreamingZipformerBackend::MODEL_NAME,
                "streaming",
                self.started.elapsed().as_secs_f64() * 1000.0,
            );
            res.raw
                .insert("gate".into(), Value::String("near_silence".into()));
            return res;
        }

        let pad_n = ((self.sample_rate as f32) * self.tail_pad_s).max(0.0) as usize;
        if pad_n > 0 {
            let zeros = vec![0.0f32; pad_n];
            unsafe {
                (self.recognizer.api.online_stream_accept_waveform)(
                    self.stream,
                    self.sample_rate,
                    zeros.as_ptr(),
                    zeros.len().min(i32::MAX as usize) as i32,
                );
            }
        }

        unsafe {
            (self.recognizer.api.online_stream_input_finished)(self.stream);
            while (self.recognizer.api.is_online_stream_ready)(self.recognizer.ptr, self.stream)
                != 0
            {
                (self.recognizer.api.decode_online_stream)(self.recognizer.ptr, self.stream);
            }
        }

        let text = self.partial_text();
        AsrResult::new(
            text,
            StreamingZipformerBackend::MODEL_NAME,
            "streaming",
            self.started.elapsed().as_secs_f64() * 1000.0,
        )
    }
}

impl Drop for StreamingSession {
    fn drop(&mut self) {
        if !self.stream.is_null() {
            unsafe {
                (self.recognizer.api.destroy_online_stream)(self.stream);
            }
        }
    }
}

impl AsrBackend for StreamingZipformerBackend {
    fn model_name(&self) -> &str {
        Self::MODEL_NAME
    }

    fn warmup(&self) -> Result<(), CoreError> {
        let mut samples = Vec::with_capacity(6400);
        for i in 0..6400 {
            let t = i as f32 / 16_000.0;
            samples.push(0.02 * (2.0 * std::f32::consts::PI * 440.0 * t).sin());
        }
        let mut session = self.start_stream()?;
        session.accept_samples(&samples);
        let _ = session.finish();
        Ok(())
    }

    fn finalize(&self, pcm: &[u8]) -> Result<AsrResult, CoreError> {
        let start = Instant::now();
        let rms = pcm16_bytes_rms(pcm)?;
        if pcm.is_empty() || rms < self.silence_rms {
            let mut res = AsrResult::new(
                "",
                Self::MODEL_NAME,
                "streaming",
                start.elapsed().as_secs_f64() * 1000.0,
            );
            res.raw
                .insert("gate".into(), Value::String("near_silence".into()));
            return Ok(res);
        }

        let samples = pcm16_bytes_to_f32(pcm)?;
        let mut session = self.start_stream()?;
        session.accept_samples(&samples);
        let mut res = session.finish();
        res.latency_ms = start.elapsed().as_secs_f64() * 1000.0;
        Ok(res)
    }
}

// ============================================================================
// Offline Paraformer ASR Backend
// ============================================================================

/// Configuration for [`OfflineParaformerBackend`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OfflineParaformerConfig {
    pub model: PathBuf,
    pub tokens: PathBuf,
    #[serde(default = "default_asr_threads")]
    pub num_threads: i32,
    #[serde(default = "default_silence_rms")]
    pub silence_rms: f32,
    #[serde(default = "default_provider")]
    pub provider: String,
}

struct OfflineRecognizerHandle {
    api: Arc<SherpaApi>,
    ptr: *const SherpaOnnxOfflineRecognizer,
}

unsafe impl Send for OfflineRecognizerHandle {}
unsafe impl Sync for OfflineRecognizerHandle {}

impl Drop for OfflineRecognizerHandle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.api.destroy_offline_recognizer)(self.ptr);
            }
        }
    }
}

/// Offline CPU bilingual Paraformer ASR backend (~78 MB INT8, zero GPU VRAM).
pub struct OfflineParaformerBackend {
    recognizer: Mutex<OfflineRecognizerHandle>,
    silence_rms: f32,
}

impl OfflineParaformerBackend {
    pub const MODEL_NAME: &'static str = "paraformer-zh-small";

    pub fn new(config: OfflineParaformerConfig) -> Result<Self, CoreError> {
        let api = SherpaApi::global()?;
        Self::with_api(api, config)
    }

    pub fn with_api(
        api: Arc<SherpaApi>,
        config: OfflineParaformerConfig,
    ) -> Result<Self, CoreError> {
        ensure_file(&config.model, "paraformer model")?;
        ensure_file(&config.tokens, "tokens")?;
        if !(0.0..=0.01).contains(&config.silence_rms) {
            return Err(CoreError::Validation(
                "silence_rms must be between 0.0 and 0.01".into(),
            ));
        }

        let c_model = path_to_cstring(&config.model)?;
        let c_tokens = path_to_cstring(&config.tokens)?;
        let c_provider = str_to_cstring(&config.provider)?;
        let c_decoding = str_to_cstring("greedy_search")?;

        let mut c_cfg = SherpaOnnxOfflineRecognizerConfig::default();
        c_cfg.feat_config.sample_rate = 16_000;
        c_cfg.feat_config.feature_dim = 80;
        c_cfg.model_config.paraformer.model = c_model.as_ptr();
        c_cfg.model_config.tokens = c_tokens.as_ptr();
        c_cfg.model_config.num_threads = config.num_threads.max(1);
        c_cfg.model_config.provider = c_provider.as_ptr();
        c_cfg.model_config.debug = 0;
        c_cfg.decoding_method = c_decoding.as_ptr();

        let ptr = unsafe { (api.create_offline_recognizer)(&c_cfg) };
        if ptr.is_null() {
            return Err(CoreError::Io(
                "SherpaOnnxCreateOfflineRecognizer returned NULL".into(),
            ));
        }

        Ok(Self {
            recognizer: Mutex::new(OfflineRecognizerHandle { api, ptr }),
            silence_rms: config.silence_rms,
        })
    }

    fn decode_samples(&self, samples: &[f32], sample_rate: i32) -> Result<String, CoreError> {
        let guard = self.recognizer.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let stream = (guard.api.create_offline_stream)(guard.ptr);
            if stream.is_null() {
                return Err(CoreError::Io(
                    "SherpaOnnxCreateOfflineStream returned NULL".into(),
                ));
            }
            (guard.api.accept_waveform_offline)(
                stream,
                sample_rate,
                samples.as_ptr(),
                samples.len().min(i32::MAX as usize) as i32,
            );
            (guard.api.decode_offline_stream)(guard.ptr, stream);
            let res = (guard.api.get_offline_stream_result)(stream);
            let text = if res.is_null() {
                String::new()
            } else {
                let t = c_str_to_string((*res).text).trim().to_string();
                (guard.api.destroy_offline_recognizer_result)(res);
                t
            };
            (guard.api.destroy_offline_stream)(stream);
            Ok(text)
        }
    }
}

impl AsrBackend for OfflineParaformerBackend {
    fn model_name(&self) -> &str {
        Self::MODEL_NAME
    }

    fn warmup(&self) -> Result<(), CoreError> {
        // Paraformer CIF warns on short all-zeros; feed 0.5s low-amplitude sine tone.
        let mut samples = Vec::with_capacity(8000);
        for i in 0..8000 {
            let t = i as f32 / 16_000.0;
            samples.push(0.02 * (2.0 * std::f32::consts::PI * 440.0 * t).sin());
        }
        let _ = self.decode_samples(&samples, 16_000)?;
        Ok(())
    }

    fn finalize(&self, pcm: &[u8]) -> Result<AsrResult, CoreError> {
        let start = Instant::now();
        let rms = pcm16_bytes_rms(pcm)?;
        if pcm.is_empty() || rms < self.silence_rms {
            let mut res = AsrResult::new(
                "",
                Self::MODEL_NAME,
                "offline",
                start.elapsed().as_secs_f64() * 1000.0,
            );
            res.raw
                .insert("gate".into(), Value::String("near_silence".into()));
            return Ok(res);
        }
        let samples = pcm16_bytes_to_f32(pcm)?;
        let text = self.decode_samples(&samples, 16_000)?;
        Ok(AsrResult::new(
            text,
            Self::MODEL_NAME,
            "offline",
            start.elapsed().as_secs_f64() * 1000.0,
        ))
    }
}

// ============================================================================
// Keyword Spotter (KWS)
// ============================================================================

/// Configuration for [`KeywordSpotter`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeywordSpotterConfig {
    pub encoder: PathBuf,
    pub decoder: PathBuf,
    pub joiner: PathBuf,
    pub tokens: PathBuf,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub keywords_file: Option<PathBuf>,
    #[serde(default = "default_kws_threads")]
    pub num_threads: i32,
    #[serde(default = "default_kws_paths")]
    pub max_active_paths: i32,
    #[serde(default = "default_trailing_blanks")]
    pub num_trailing_blanks: i32,
    #[serde(default = "default_kws_score")]
    pub keywords_score: f32,
    #[serde(default = "default_kws_threshold")]
    pub keywords_threshold: f32,
    #[serde(default = "default_provider")]
    pub provider: String,
}

fn default_kws_threads() -> i32 {
    1
}
fn default_kws_paths() -> i32 {
    4
}
fn default_trailing_blanks() -> i32 {
    1
}
fn default_kws_score() -> f32 {
    1.5
}
fn default_kws_threshold() -> f32 {
    0.25
}

const PINYIN_INITIALS: &[&str] = &[
    "zh", "ch", "sh", "b", "p", "m", "f", "d", "t", "n", "l", "g", "k", "h", "j", "q", "x", "r",
    "z", "c", "s", "y", "w",
];

/// Common wake-word characters with exact Mandarin tones matching `kws-zh-en-3m/tokens.txt`.
const COMMON_TONED_WAKE_CHARS: &[(char, &str)] = &[
    ('小', "x iǎo"),
    ('助', "zh ù"),
    ('手', "sh ǒu"),
    ('你', "n ǐ"),
    ('好', "h ǎo"),
    ('语', "y ǚ"),
    ('音', "y īn"),
    ('副', "f ù"),
    ('驾', "j ià"),
    ('游', "y óu"),
    ('戏', "x ì"),
    ('电', "d iàn"),
    ('脑', "n ǎo"),
    ('桌', "zh uō"),
    ('面', "m iàn"),
    ('管', "g uǎn"),
    ('家', "j iā"),
    ('大', "d à"),
    ('屏', "p íng"),
    ('呼', "h ū"),
    ('唤', "h uàn"),
    ('醒', "x ǐng"),
    ('哈', "h ā"),
    ('喽', "l óu"),
    ('嘿', "h ēi"),
];

fn split_initial_final(syllable: &str) -> (&str, &str) {
    for &ini in PINYIN_INITIALS {
        if let Some(rest) = syllable.strip_prefix(ini) {
            return (ini, rest);
        }
    }
    ("", syllable)
}

fn format_single_kws_line(raw: &str, token_set: &HashSet<String>) -> Result<String, CoreError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Validation("empty keyword entry".into()));
    }

    // If caller already supplied explicit tokenized syntax (e.g. "x iǎo zh ù sh ǒu @小助手"),
    // verify tokens before `@` and pass through verbatim.
    if trimmed.contains('@') || trimmed.split_whitespace().all(|t| token_set.contains(t)) {
        let token_part = trimmed.split('@').next().unwrap_or(trimmed);
        let parts: Vec<&str> = token_part.split_whitespace().collect();
        if !parts.is_empty() && parts.iter().all(|t| token_set.contains(*t)) {
            return Ok(trimmed.to_string());
        }
    }

    let cjk_chars: Vec<char> = trimmed.chars().filter(|&c| is_cjk_char(c)).collect();
    if cjk_chars.len() < 2 {
        return Err(CoreError::Validation(format!(
            "wake keyword must have at least 2 CJK characters or valid token sequence: {raw:?}"
        )));
    }

    let mut out_tokens: Vec<String> = Vec::new();
    for ch in &cjk_chars {
        if let Some(&(_, toned)) = COMMON_TONED_WAKE_CHARS.iter().find(|&&(c, _)| c == *ch) {
            let parts: Vec<&str> = toned.split_whitespace().collect();
            if parts.iter().all(|t| token_set.contains(*t)) {
                for p in parts {
                    out_tokens.push(p.to_string());
                }
                continue;
            }
        }

        let mut s = String::new();
        s.push(*ch);
        let syls = lazy_pinyin(&s);
        let syl = syls.first().map(String::as_str).unwrap_or("");
        let (ini, fin) = split_initial_final(syl);
        if !ini.is_empty() {
            if !token_set.contains(ini) {
                return Err(CoreError::Validation(format!(
                    "wake keyword initial not in tokens.txt: {ini:?} ({raw})"
                )));
            }
            out_tokens.push(ini.to_string());
        }
        let fin_norm = fin.replace('v', "ü");
        if token_set.contains(fin) {
            out_tokens.push(fin.to_string());
        } else if token_set.contains(&fin_norm) {
            out_tokens.push(fin_norm);
        } else {
            return Err(CoreError::Validation(format!(
                "wake keyword final not in tokens.txt: {fin:?} ({raw})"
            )));
        }
    }

    let display: String = cjk_chars.into_iter().collect();
    Ok(format!("{} @{display}", out_tokens.join(" ")))
}

/// Format keyword definitions into `sherpa-onnx` KWS buffer syntax verified against `tokens.txt`.
pub fn format_kws_keywords(keywords: &[String], tokens_path: &Path) -> Result<String, CoreError> {
    let token_set = load_first_column_set(tokens_path);
    if token_set.is_empty() {
        return Err(CoreError::Io(format!(
            "failed to read KWS tokens from {}",
            tokens_path.display()
        )));
    }
    let mut lines = Vec::new();
    for kw in keywords {
        let trimmed = kw.trim();
        if trimmed.is_empty() {
            continue;
        }
        lines.push(format_single_kws_line(trimmed, &token_set)?);
    }
    if lines.is_empty() {
        return Err(CoreError::Validation(
            "at least one wake keyword must be configured".into(),
        ));
    }
    Ok(lines.join("\n") + "\n")
}

/// Streaming pure-CPU wake-word spotter powered by `sherpa-onnx` KWS.
pub struct KeywordSpotter {
    api: Arc<SherpaApi>,
    spotter: *const SherpaOnnxKeywordSpotter,
    stream: *const SherpaOnnxOnlineStream,
}

unsafe impl Send for KeywordSpotter {}

impl KeywordSpotter {
    pub fn new(config: KeywordSpotterConfig) -> Result<Self, CoreError> {
        let api = SherpaApi::global()?;
        Self::with_api(api, config)
    }

    pub fn with_api(api: Arc<SherpaApi>, config: KeywordSpotterConfig) -> Result<Self, CoreError> {
        ensure_file(&config.encoder, "kws encoder")?;
        ensure_file(&config.decoder, "kws decoder")?;
        ensure_file(&config.joiner, "kws joiner")?;
        ensure_file(&config.tokens, "kws tokens")?;

        let c_encoder = path_to_cstring(&config.encoder)?;
        let c_decoder = path_to_cstring(&config.decoder)?;
        let c_joiner = path_to_cstring(&config.joiner)?;
        let c_tokens = path_to_cstring(&config.tokens)?;
        let c_provider = str_to_cstring(&config.provider)?;

        let c_kw_file: Option<CString>;
        let c_kw_buf: Option<CString>;
        let kw_buf_len: i32;

        if !config.keywords.is_empty() {
            let formatted = format_kws_keywords(&config.keywords, &config.tokens)?;
            kw_buf_len = formatted.len().min(i32::MAX as usize) as i32;
            c_kw_buf = Some(str_to_cstring(&formatted)?);
            c_kw_file = None;
        } else if let Some(ref kw_path) = config.keywords_file {
            ensure_file(kw_path, "kws keywords_file")?;
            c_kw_file = Some(path_to_cstring(kw_path)?);
            c_kw_buf = None;
            kw_buf_len = 0;
        } else {
            let defaults = vec!["小助手".to_string(), "你好助手".to_string()];
            let formatted = format_kws_keywords(&defaults, &config.tokens)?;
            kw_buf_len = formatted.len().min(i32::MAX as usize) as i32;
            c_kw_buf = Some(str_to_cstring(&formatted)?);
            c_kw_file = None;
        }

        let mut c_cfg = SherpaOnnxKeywordSpotterConfig::default();
        c_cfg.feat_config.sample_rate = 16_000;
        c_cfg.feat_config.feature_dim = 80;
        c_cfg.model_config.transducer.encoder = c_encoder.as_ptr();
        c_cfg.model_config.transducer.decoder = c_decoder.as_ptr();
        c_cfg.model_config.transducer.joiner = c_joiner.as_ptr();
        c_cfg.model_config.tokens = c_tokens.as_ptr();
        c_cfg.model_config.num_threads = config.num_threads.max(1);
        c_cfg.model_config.provider = c_provider.as_ptr();
        c_cfg.model_config.debug = 0;
        c_cfg.max_active_paths = config.max_active_paths.max(1);
        c_cfg.num_trailing_blanks = config.num_trailing_blanks.max(0);
        c_cfg.keywords_score = config.keywords_score;
        c_cfg.keywords_threshold = config.keywords_threshold;
        if let Some(ref f) = c_kw_file {
            c_cfg.keywords_file = f.as_ptr();
        }
        if let Some(ref b) = c_kw_buf {
            c_cfg.keywords_buf = b.as_ptr();
            c_cfg.keywords_buf_size = kw_buf_len;
        }

        let spotter = unsafe { (api.create_keyword_spotter)(&c_cfg) };
        if spotter.is_null() {
            return Err(CoreError::Io(
                "SherpaOnnxCreateKeywordSpotter returned NULL".into(),
            ));
        }

        let stream = unsafe { (api.create_keyword_stream)(spotter) };
        if stream.is_null() {
            unsafe {
                (api.destroy_keyword_spotter)(spotter);
            }
            return Err(CoreError::Io(
                "SherpaOnnxCreateKeywordStream returned NULL".into(),
            ));
        }

        Ok(Self {
            api,
            spotter,
            stream,
        })
    }

    /// Feed 16 kHz mono `f32` samples and return the detected wake keyword if triggered.
    pub fn accept_samples(&mut self, samples: &[f32]) -> Option<String> {
        if samples.is_empty() {
            return None;
        }
        unsafe {
            (self.api.online_stream_accept_waveform)(
                self.stream,
                16_000,
                samples.as_ptr(),
                samples.len().min(i32::MAX as usize) as i32,
            );
            while (self.api.is_keyword_stream_ready)(self.spotter, self.stream) != 0 {
                (self.api.decode_keyword_stream)(self.spotter, self.stream);
                let res = (self.api.get_keyword_result)(self.spotter, self.stream);
                if !res.is_null() {
                    let kw = c_str_to_string((*res).keyword).trim().to_string();
                    (self.api.destroy_keyword_result)(res);
                    if !kw.is_empty() {
                        (self.api.reset_keyword_stream)(self.spotter, self.stream);
                        return Some(kw);
                    }
                }
            }
        }
        None
    }

    /// Reset internal decoder state for a fresh wake listening cycle.
    pub fn reset(&mut self) {
        unsafe {
            (self.api.reset_keyword_stream)(self.spotter, self.stream);
        }
    }
}

impl Drop for KeywordSpotter {
    fn drop(&mut self) {
        unsafe {
            if !self.stream.is_null() {
                (self.api.destroy_online_stream)(self.stream);
            }
            if !self.spotter.is_null() {
                (self.api.destroy_keyword_spotter)(self.spotter);
            }
        }
    }
}

// ============================================================================
// Silero VAD
// ============================================================================

/// Configuration for [`SileroVad`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SileroVadConfig {
    pub model: PathBuf,
    #[serde(default = "default_vad_threshold")]
    pub threshold: f32,
    #[serde(default = "default_vad_min_silence")]
    pub min_silence_duration: f32,
    #[serde(default = "default_vad_min_speech")]
    pub min_speech_duration: f32,
    #[serde(default = "default_vad_max_speech")]
    pub max_speech_duration: f32,
    #[serde(default = "default_vad_window")]
    pub window_size: i32,
    #[serde(default = "default_vad_rate")]
    pub sample_rate: i32,
    #[serde(default = "default_kws_threads")]
    pub num_threads: i32,
    #[serde(default = "default_vad_buffer_s")]
    pub buffer_size_in_seconds: f32,
    #[serde(default = "default_provider")]
    pub provider: String,
}

fn default_vad_threshold() -> f32 {
    0.5
}
fn default_vad_min_silence() -> f32 {
    0.8
}
fn default_vad_min_speech() -> f32 {
    0.25
}
fn default_vad_max_speech() -> f32 {
    10.0
}
fn default_vad_window() -> i32 {
    512
}
fn default_vad_rate() -> i32 {
    16_000
}
fn default_vad_buffer_s() -> f32 {
    30.0
}

impl SileroVadConfig {
    pub fn from_model(model: impl Into<PathBuf>) -> Self {
        Self {
            model: model.into(),
            threshold: default_vad_threshold(),
            min_silence_duration: default_vad_min_silence(),
            min_speech_duration: default_vad_min_speech(),
            max_speech_duration: default_vad_max_speech(),
            window_size: default_vad_window(),
            sample_rate: default_vad_rate(),
            num_threads: default_kws_threads(),
            buffer_size_in_seconds: default_vad_buffer_s(),
            provider: default_provider(),
        }
    }
}

/// Pure-CPU Silero Voice Activity Detector powered by `sherpa-onnx`.
pub struct SileroVad {
    api: Arc<SherpaApi>,
    vad: *const SherpaOnnxVoiceActivityDetector,
    window_size: usize,
    pending: Vec<f32>,
}

unsafe impl Send for SileroVad {}

impl SileroVad {
    pub fn new(config: SileroVadConfig) -> Result<Self, CoreError> {
        let api = SherpaApi::global()?;
        Self::with_api(api, config)
    }

    pub fn with_api(api: Arc<SherpaApi>, config: SileroVadConfig) -> Result<Self, CoreError> {
        ensure_file(&config.model, "silero_vad model")?;
        let window_size = config.window_size.max(1);

        let c_model = path_to_cstring(&config.model)?;
        let c_provider = str_to_cstring(&config.provider)?;

        let mut c_cfg = SherpaOnnxVadModelConfig::default();
        c_cfg.silero_vad.model = c_model.as_ptr();
        c_cfg.silero_vad.threshold = config.threshold;
        c_cfg.silero_vad.min_silence_duration = config.min_silence_duration;
        c_cfg.silero_vad.min_speech_duration = config.min_speech_duration;
        c_cfg.silero_vad.window_size = window_size;
        c_cfg.silero_vad.max_speech_duration = config.max_speech_duration;
        c_cfg.sample_rate = config.sample_rate.max(8_000);
        c_cfg.num_threads = config.num_threads.max(1);
        c_cfg.provider = c_provider.as_ptr();
        c_cfg.debug = 0;

        let vad = unsafe { (api.create_vad)(&c_cfg, config.buffer_size_in_seconds.max(1.0)) };
        if vad.is_null() {
            return Err(CoreError::Io(
                "SherpaOnnxCreateVoiceActivityDetector returned NULL".into(),
            ));
        }

        Ok(Self {
            api,
            vad,
            window_size: window_size as usize,
            pending: Vec::with_capacity(window_size as usize * 2),
        })
    }

    /// Feed 16 kHz mono `f32` audio samples (chunked internally by `window_size`).
    ///
    /// Returns `true` if speech is currently detected.
    pub fn accept_samples(&mut self, samples: &[f32]) -> bool {
        if !samples.is_empty() {
            self.pending.extend_from_slice(samples);
        }
        while self.pending.len() >= self.window_size {
            let chunk: Vec<f32> = self.pending.drain(..self.window_size).collect();
            unsafe {
                (self.api.vad_accept_waveform)(self.vad, chunk.as_ptr(), chunk.len() as i32);
            }
        }
        self.is_speech_detected()
    }

    /// Returns `true` if the detector is currently inside speech.
    pub fn is_speech_detected(&self) -> bool {
        unsafe { (self.api.vad_detected)(self.vad) != 0 }
    }

    /// Returns `true` if at least one completed speech segment is queued.
    pub fn has_speech_segment(&self) -> bool {
        unsafe { (self.api.vad_empty)(self.vad) == 0 }
    }

    /// Pop the next completed speech segment (16 kHz mono `f32`), if available.
    pub fn pop_speech_segment(&mut self) -> Option<Vec<f32>> {
        unsafe {
            if (self.api.vad_empty)(self.vad) != 0 {
                return None;
            }
            let seg = (self.api.vad_front)(self.vad);
            if seg.is_null() {
                (self.api.vad_pop)(self.vad);
                return None;
            }
            let samples = if !(*seg).samples.is_null() && (*seg).n > 0 {
                std::slice::from_raw_parts((*seg).samples, (*seg).n as usize).to_vec()
            } else {
                Vec::new()
            };
            (self.api.destroy_speech_segment)(seg);
            (self.api.vad_pop)(self.vad);
            Some(samples)
        }
    }

    /// Flush buffered tail samples and finalize any in-progress speech segment.
    pub fn flush(&mut self) {
        if !self.pending.is_empty() {
            let rem = std::mem::take(&mut self.pending);
            unsafe {
                (self.api.vad_accept_waveform)(self.vad, rem.as_ptr(), rem.len() as i32);
            }
        }
        unsafe {
            (self.api.vad_flush)(self.vad);
        }
    }

    /// Reset internal VAD state and discard any queued segments.
    pub fn reset(&mut self) {
        self.pending.clear();
        unsafe {
            (self.api.vad_reset)(self.vad);
        }
    }
}

impl Drop for SileroVad {
    fn drop(&mut self) {
        if !self.vad.is_null() {
            unsafe {
                (self.api.destroy_vad)(self.vad);
            }
        }
    }
}

// ============================================================================
// Offline Neural TTS (VITS / Kokoro / Matcha)
// ============================================================================

/// Supported offline neural TTS model families in `sherpa-onnx`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "model_type", rename_all = "snake_case")]
pub enum SherpaTtsModelKind {
    Vits {
        model: PathBuf,
        tokens: PathBuf,
        #[serde(default)]
        lexicon: Option<PathBuf>,
        #[serde(default)]
        data_dir: Option<PathBuf>,
        #[serde(default)]
        dict_dir: Option<PathBuf>,
        #[serde(default = "default_vits_noise_scale")]
        noise_scale: f32,
        #[serde(default = "default_vits_noise_scale_w")]
        noise_scale_w: f32,
        #[serde(default = "default_length_scale")]
        length_scale: f32,
    },
    Kokoro {
        model: PathBuf,
        voices: PathBuf,
        tokens: PathBuf,
        data_dir: PathBuf,
        #[serde(default)]
        lexicon: Option<PathBuf>,
        #[serde(default)]
        dict_dir: Option<PathBuf>,
        #[serde(default)]
        lang: Option<String>,
        #[serde(default = "default_length_scale")]
        length_scale: f32,
    },
    Matcha {
        acoustic_model: PathBuf,
        vocoder: PathBuf,
        tokens: PathBuf,
        #[serde(default)]
        lexicon: Option<PathBuf>,
        #[serde(default)]
        data_dir: Option<PathBuf>,
        #[serde(default)]
        dict_dir: Option<PathBuf>,
        #[serde(default = "default_vits_noise_scale")]
        noise_scale: f32,
        #[serde(default = "default_length_scale")]
        length_scale: f32,
    },
}

fn default_vits_noise_scale() -> f32 {
    0.667
}
fn default_vits_noise_scale_w() -> f32 {
    0.8
}
fn default_length_scale() -> f32 {
    1.0
}

/// Configuration for [`SherpaOfflineTts`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SherpaOfflineTtsConfig {
    pub model: SherpaTtsModelKind,
    #[serde(default = "default_asr_threads")]
    pub num_threads: i32,
    #[serde(default = "default_provider")]
    pub provider: String,
    #[serde(default)]
    pub rule_fsts: Option<String>,
    #[serde(default)]
    pub rule_fars: Option<String>,
    #[serde(default = "default_max_sentences")]
    pub max_num_sentences: i32,
    #[serde(default = "default_silence_scale")]
    pub silence_scale: f32,
    #[serde(default)]
    pub sid: i32,
    #[serde(default = "default_tts_speed")]
    pub speed: f32,
}

fn default_max_sentences() -> i32 {
    1
}
fn default_silence_scale() -> f32 {
    0.2
}
fn default_tts_speed() -> f32 {
    1.0
}

struct OfflineTtsHandle {
    api: Arc<SherpaApi>,
    ptr: *const SherpaOnnxOfflineTts,
    sid: i32,
    speed: f32,
    silence_scale: f32,
    num_speakers: i32,
    sample_rate: i32,
}

unsafe impl Send for OfflineTtsHandle {}
unsafe impl Sync for OfflineTtsHandle {}

impl Drop for OfflineTtsHandle {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                (self.api.destroy_offline_tts)(self.ptr);
            }
        }
    }
}

/// Offline CPU neural TTS adapter implementing [`va_core::contracts::TtsBackend`].
pub struct SherpaOfflineTts {
    handle: Mutex<OfflineTtsHandle>,
    cache: Mutex<HashMap<String, Vec<u8>>>,
}

impl SherpaOfflineTts {
    pub fn new(config: SherpaOfflineTtsConfig) -> Result<Self, CoreError> {
        let api = SherpaApi::global()?;
        Self::with_api(api, config)
    }

    pub fn with_api(
        api: Arc<SherpaApi>,
        config: SherpaOfflineTtsConfig,
    ) -> Result<Self, CoreError> {
        if !(0.5..=2.0).contains(&config.speed) {
            return Err(CoreError::Validation(
                "TTS speed must be between 0.5 and 2.0".into(),
            ));
        }
        if config.sid < 0 {
            return Err(CoreError::Validation(
                "TTS speaker sid must be non-negative".into(),
            ));
        }

        struct CStringArena(Vec<CString>);
        impl CStringArena {
            fn push_path(&mut self, p: &Path) -> Result<*const c_char, CoreError> {
                let cs = path_to_cstring(p)?;
                let ptr = cs.as_ptr();
                self.0.push(cs);
                Ok(ptr)
            }
            fn push_str(&mut self, s: &str) -> Result<*const c_char, CoreError> {
                let cs = str_to_cstring(s)?;
                let ptr = cs.as_ptr();
                self.0.push(cs);
                Ok(ptr)
            }
        }

        let mut arena = CStringArena(Vec::new());

        let mut c_cfg = SherpaOnnxOfflineTtsConfig::default();
        c_cfg.model.num_threads = config.num_threads.max(1);
        c_cfg.model.provider = arena.push_str(&config.provider)?;
        c_cfg.model.debug = 0;
        c_cfg.max_num_sentences = config.max_num_sentences.max(1);
        c_cfg.silence_scale = config.silence_scale;

        if let Some(ref fsts) = config.rule_fsts
            && !fsts.is_empty()
        {
            c_cfg.rule_fsts = arena.push_str(fsts)?;
        }
        if let Some(ref fars) = config.rule_fars
            && !fars.is_empty()
        {
            c_cfg.rule_fars = arena.push_str(fars)?;
        }

        match &config.model {
            SherpaTtsModelKind::Vits {
                model,
                tokens,
                lexicon,
                data_dir,
                dict_dir,
                noise_scale,
                noise_scale_w,
                length_scale,
            } => {
                ensure_file(model, "VITS TTS model")?;
                ensure_file(tokens, "VITS TTS tokens")?;
                c_cfg.model.vits.model = arena.push_path(model)?;
                c_cfg.model.vits.tokens = arena.push_path(tokens)?;
                c_cfg.model.vits.lexicon = match lexicon {
                    Some(p) => arena.push_path(p)?,
                    None => ptr::null(),
                };
                c_cfg.model.vits.data_dir = match data_dir {
                    Some(p) => arena.push_path(p)?,
                    None => ptr::null(),
                };
                c_cfg.model.vits.dict_dir = match dict_dir {
                    Some(p) => arena.push_path(p)?,
                    None => ptr::null(),
                };
                c_cfg.model.vits.noise_scale = *noise_scale;
                c_cfg.model.vits.noise_scale_w = *noise_scale_w;
                c_cfg.model.vits.length_scale = *length_scale;
            }
            SherpaTtsModelKind::Kokoro {
                model,
                voices,
                tokens,
                data_dir,
                lexicon,
                dict_dir,
                lang,
                length_scale,
            } => {
                ensure_file(model, "Kokoro TTS model")?;
                ensure_file(voices, "Kokoro TTS voices")?;
                ensure_file(tokens, "Kokoro TTS tokens")?;
                c_cfg.model.kokoro.model = arena.push_path(model)?;
                c_cfg.model.kokoro.voices = arena.push_path(voices)?;
                c_cfg.model.kokoro.tokens = arena.push_path(tokens)?;
                c_cfg.model.kokoro.data_dir = arena.push_path(data_dir)?;
                c_cfg.model.kokoro.lexicon = match lexicon {
                    Some(p) => arena.push_path(p)?,
                    None => ptr::null(),
                };
                c_cfg.model.kokoro.dict_dir = match dict_dir {
                    Some(p) => arena.push_path(p)?,
                    None => ptr::null(),
                };
                c_cfg.model.kokoro.lang = match lang {
                    Some(s) => arena.push_str(s)?,
                    None => ptr::null(),
                };
                c_cfg.model.kokoro.length_scale = *length_scale;
            }
            SherpaTtsModelKind::Matcha {
                acoustic_model,
                vocoder,
                tokens,
                lexicon,
                data_dir,
                dict_dir,
                noise_scale,
                length_scale,
            } => {
                ensure_file(acoustic_model, "Matcha acoustic_model")?;
                ensure_file(vocoder, "Matcha vocoder")?;
                ensure_file(tokens, "Matcha tokens")?;
                c_cfg.model.matcha.acoustic_model = arena.push_path(acoustic_model)?;
                c_cfg.model.matcha.vocoder = arena.push_path(vocoder)?;
                c_cfg.model.matcha.tokens = arena.push_path(tokens)?;
                c_cfg.model.matcha.lexicon = match lexicon {
                    Some(p) => arena.push_path(p)?,
                    None => ptr::null(),
                };
                c_cfg.model.matcha.data_dir = match data_dir {
                    Some(p) => arena.push_path(p)?,
                    None => ptr::null(),
                };
                c_cfg.model.matcha.dict_dir = match dict_dir {
                    Some(p) => arena.push_path(p)?,
                    None => ptr::null(),
                };
                c_cfg.model.matcha.noise_scale = *noise_scale;
                c_cfg.model.matcha.length_scale = *length_scale;
            }
        }

        let tts_ptr = unsafe { (api.create_offline_tts)(&c_cfg) };
        drop(arena);
        if tts_ptr.is_null() {
            return Err(CoreError::Io(
                "SherpaOnnxCreateOfflineTts returned NULL".into(),
            ));
        }

        let num_speakers = unsafe { (api.offline_tts_num_speakers)(tts_ptr) }.max(1);
        let sample_rate = unsafe { (api.offline_tts_sample_rate)(tts_ptr) }.max(8_000);
        if config.sid >= num_speakers {
            unsafe {
                (api.destroy_offline_tts)(tts_ptr);
            }
            return Err(CoreError::Validation(format!(
                "TTS sid {} out of range (0..{})",
                config.sid,
                num_speakers - 1
            )));
        }

        Ok(Self {
            handle: Mutex::new(OfflineTtsHandle {
                api,
                ptr: tts_ptr,
                sid: config.sid,
                speed: config.speed,
                silence_scale: config.silence_scale,
                num_speakers,
                sample_rate,
            }),
            cache: Mutex::new(HashMap::new()),
        })
    }

    pub fn num_speakers(&self) -> i32 {
        self.handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .num_speakers
    }

    pub fn sample_rate(&self) -> i32 {
        self.handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .sample_rate
    }

    pub fn set_voice(&self, sid: i32, speed: Option<f32>) -> Result<(), CoreError> {
        let mut guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        if sid < 0 || sid >= guard.num_speakers {
            return Err(CoreError::Validation(format!(
                "TTS sid {sid} out of range (0..{})",
                guard.num_speakers - 1
            )));
        }
        if let Some(spd) = speed {
            if !(0.5..=2.0).contains(&spd) {
                return Err(CoreError::Validation(
                    "TTS speed must be between 0.5 and 2.0".into(),
                ));
            }
            guard.speed = spd;
        }
        guard.sid = sid;
        drop(guard);
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).clear();
        Ok(())
    }
}

impl TtsBackend for SherpaOfflineTts {
    fn prerender(&self, phrases: &[&str]) {
        for &phrase in phrases {
            let already = self
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains_key(phrase);
            if !already && let Ok(wav) = self.synth(phrase) {
                self.cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(phrase.to_string(), wav);
            }
        }
    }

    fn synth(&self, text: &str) -> Result<Vec<u8>, CoreError> {
        if let Some(cached) = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(text)
            .cloned()
        {
            return Ok(cached);
        }

        let c_text = str_to_cstring(text)?;
        let guard = self.handle.lock().unwrap_or_else(|e| e.into_inner());
        let gen_cfg = SherpaOnnxGenerationConfig {
            sid: guard.sid,
            speed: guard.speed,
            silence_scale: guard.silence_scale,
            ..Default::default()
        };

        unsafe {
            let mut audio = (guard.api.offline_tts_generate_with_config)(
                guard.ptr,
                c_text.as_ptr(),
                &gen_cfg,
                None,
                ptr::null_mut(),
            );
            if audio.is_null() {
                audio = (guard.api.offline_tts_generate)(
                    guard.ptr,
                    c_text.as_ptr(),
                    guard.sid,
                    guard.speed,
                );
            }
            if audio.is_null() {
                return Err(CoreError::Io(
                    "sherpa-onnx offline TTS generation failed".into(),
                ));
            }
            let samples = if !(*audio).samples.is_null() && (*audio).n > 0 {
                std::slice::from_raw_parts((*audio).samples, (*audio).n as usize)
            } else {
                &[]
            };
            let sr = (*audio).sample_rate.max(8_000) as u32;
            let pcm = f32_to_pcm16_bytes(samples);
            (guard.api.destroy_offline_tts_generated_audio)(audio);
            Ok(pcm16_to_wav(&pcm, sr, 1))
        }
    }
}

// ============================================================================
// Trait-based ASR Config & Factory (Iron Rule 1)
// ============================================================================

/// Configuration descriptor for constructing an [`AsrBackend`] via [`build_asr_backend`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "asr_backend", rename_all = "snake_case")]
pub enum AsrConfig {
    StreamingZipformer(StreamingZipformerConfig),
    Paraformer(OfflineParaformerConfig),
}

fn resolve_path(raw: &str, base_dir: Option<&Path>) -> PathBuf {
    let p = PathBuf::from(raw);
    if p.is_absolute() {
        p
    } else if let Some(base) = base_dir {
        base.join(p)
    } else {
        p
    }
}

fn req_path(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    base_dir: Option<&Path>,
) -> Result<PathBuf, CoreError> {
    let val = obj
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CoreError::Validation(format!("missing ASR config field: {key}")))?;
    Ok(resolve_path(val, base_dir))
}

fn opt_path(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    base_dir: Option<&Path>,
) -> Option<PathBuf> {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| resolve_path(s, base_dir))
}

/// Build an [`AsrBackend`] from JSON configuration (compatible with `configs/execute.json`).
pub fn build_asr_backend(config: &Value) -> Result<Arc<dyn AsrBackend>, CoreError> {
    build_asr_backend_with_base_dir(config, None)
}

/// Build an [`AsrBackend`] from JSON configuration, resolving relative model paths against `base_dir`.
pub fn build_asr_backend_with_base_dir(
    config: &Value,
    base_dir: Option<&Path>,
) -> Result<Arc<dyn AsrBackend>, CoreError> {
    let obj = config
        .as_object()
        .ok_or_else(|| CoreError::Validation("ASR config must be a JSON object".into()))?;
    let backend = obj
        .get("asr_backend")
        .and_then(Value::as_str)
        .unwrap_or("paraformer")
        .trim()
        .to_ascii_lowercase();

    match backend.as_str() {
        "streaming_zipformer" => {
            let cfg = StreamingZipformerConfig {
                encoder: req_path(obj, "encoder", base_dir)?,
                decoder: req_path(obj, "decoder", base_dir)?,
                joiner: req_path(obj, "joiner", base_dir)?,
                tokens: req_path(obj, "tokens", base_dir)?,
                bpe_vocab: opt_path(obj, "bpe_vocab", base_dir),
                modeling_unit: obj
                    .get("modeling_unit")
                    .and_then(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                num_threads: obj.get("num_threads").and_then(Value::as_i64).unwrap_or(2) as i32,
                max_active_paths: obj
                    .get("max_active_paths")
                    .and_then(Value::as_i64)
                    .unwrap_or(6) as i32,
                hotwords_score: obj
                    .get("hotwords_score")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.6) as f32,
                silence_rms: obj
                    .get("silence_rms")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.001) as f32,
                tail_pad_s: obj
                    .get("tail_pad_s")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.50) as f32,
                provider: obj
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("cpu")
                    .to_string(),
            };
            Ok(Arc::new(StreamingZipformerBackend::new(cfg)?))
        }
        "paraformer" => {
            let cfg = OfflineParaformerConfig {
                model: req_path(obj, "model", base_dir)?,
                tokens: req_path(obj, "tokens", base_dir)?,
                num_threads: obj.get("num_threads").and_then(Value::as_i64).unwrap_or(2) as i32,
                silence_rms: obj
                    .get("silence_rms")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.001) as f32,
                provider: obj
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("cpu")
                    .to_string(),
            };
            Ok(Arc::new(OfflineParaformerBackend::new(cfg)?))
        }
        other => Err(CoreError::Validation(format!(
            "unsupported ASR backend: {other}"
        ))),
    }
}
