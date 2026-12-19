//! WASAPI audio capture, precompiled `sherpa-onnx-c-api` FFI, and low-latency TTS barge-in.

pub mod input;
pub mod playback;
pub mod ring_buffer;
pub mod sherpa_ffi;

pub const CRATE_NAME: &str = "va-audio-asr";
pub const CORE_CRATE_NAME: &str = va_core::CRATE_NAME;

pub use input::{AudioCapture, InputDeviceInfo, InputRouteMode, list_input_devices};
pub use playback::BargeInPlayer;
pub use ring_buffer::{
    DEFAULT_RING_CAPACITY, PcmRingBuffer, f32_to_i16_sample, f32_to_pcm16_bytes,
    i16_slice_to_pcm_bytes, is_near_silence, pcm16_bytes_rms, pcm16_bytes_to_f32, pcm16_to_wav,
    resample_to_16k_mono, resample_to_mono_f32, rms_f32, rms_i16, wav_to_pcm16,
};
pub use sherpa_ffi::{
    AsrConfig, KeywordSpotter, KeywordSpotterConfig, OfflineParaformerBackend,
    OfflineParaformerConfig, SherpaApi, SherpaOfflineTts, SherpaOfflineTtsConfig,
    SherpaTtsModelKind, SileroVad, SileroVadConfig, StreamingSession, StreamingZipformerBackend,
    StreamingZipformerConfig, build_asr_backend, build_asr_backend_with_base_dir,
    filter_hotwords_with_bpe_vocab, format_hotwords_buf, format_kws_keywords,
    resolve_sherpa_dll_candidates,
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn vendor_sherpa_onnx_present() {
        let vendor = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/sherpa-onnx");
        for rel in [
            "include/sherpa-onnx/c-api/c-api.h",
            "lib/sherpa-onnx-c-api.lib",
            "lib/sherpa-onnx-c-api.dll",
            "lib/onnxruntime.dll",
        ] {
            let path = vendor.join(rel);
            assert!(
                path.is_file(),
                "missing precompiled sherpa-onnx artifact: {}",
                path.display()
            );
        }
        assert_eq!(CRATE_NAME, "va-audio-asr");
    }
}
