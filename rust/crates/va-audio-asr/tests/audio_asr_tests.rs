use std::f32::consts::PI;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use va_audio_asr::{
    AudioCapture, BargeInPlayer, InputRouteMode, KeywordSpotter, KeywordSpotterConfig,
    OfflineParaformerBackend, OfflineParaformerConfig, PcmRingBuffer, SherpaApi, SileroVad,
    SileroVadConfig, StreamingZipformerBackend, StreamingZipformerConfig,
    build_asr_backend_with_base_dir, f32_to_pcm16_bytes, filter_hotwords_with_bpe_vocab,
    i16_slice_to_pcm_bytes, is_near_silence, list_input_devices, pcm16_bytes_rms, pcm16_to_wav,
    resample_to_16k_mono, rms_f32, rms_i16, wav_to_pcm16,
};
use va_core::contracts::AsrBackend;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .canonicalize()
        .unwrap_or_else(|_| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
}

#[test]
fn ring_buffer_wraparound_and_drain() {
    let rb = PcmRingBuffer::new(4);
    assert!(rb.is_empty());
    assert_eq!(rb.capacity(), 4);

    rb.push_slice(&[10, 20, 30]);
    assert_eq!(rb.len(), 3);
    assert_eq!(rb.snapshot(), vec![10, 20, 30]);

    // Overwrite oldest entries across capacity boundary.
    rb.push_slice(&[40, 50, 60]);
    assert_eq!(rb.len(), 4);
    assert_eq!(rb.snapshot(), vec![30, 40, 50, 60]);

    let bytes = rb.take_pcm_bytes();
    assert_eq!(bytes.len(), 8);
    assert!(rb.is_empty());

    let decoded: Vec<i16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&c| i16::from_le_bytes(c))
        .collect();
    assert_eq!(decoded, vec![30, 40, 50, 60]);

    rb.push(77);
    rb.clear();
    assert!(rb.is_empty());
}

#[test]
fn rms_and_near_silence_gate() {
    let silence = vec![0i16; 1600];
    assert_eq!(rms_i16(&silence), 0.0);
    assert!(is_near_silence(&silence, 0.001));
    assert!(is_near_silence(&[], 0.001));

    let loud_f32: Vec<f32> = (0..1600)
        .map(|i| 0.5 * (2.0 * PI * 440.0 * i as f32 / 16_000.0).sin())
        .collect();
    let r_f32 = rms_f32(&loud_f32);
    assert!((r_f32 - 0.5 / 2.0f32.sqrt()).abs() < 0.01);

    let loud_i16: Vec<i16> = loud_f32.iter().map(|&x| (x * 32767.0) as i16).collect();
    let r_i16 = rms_i16(&loud_i16);
    assert!((r_i16 - r_f32).abs() < 0.01);
    assert!(!is_near_silence(&loud_i16, 0.001));

    let pcm = i16_slice_to_pcm_bytes(&loud_i16);
    let r_bytes = pcm16_bytes_rms(&pcm).expect("valid even pcm");
    assert!((r_bytes - r_i16).abs() < 1e-5);
    assert!(pcm16_bytes_rms(&[0u8; 3]).is_err());
}

#[test]
fn wav_round_trip_and_optional_chunks() {
    let samples: Vec<i16> = (0..640)
        .map(|i| ((i as f32 * 0.1).sin() * 12_000.0) as i16)
        .collect();
    let pcm = i16_slice_to_pcm_bytes(&samples);
    let wav = pcm16_to_wav(&pcm, 16_000, 1);

    let (parsed, sr, ch) = wav_to_pcm16(&wav).expect("standard wav roundtrip");
    assert_eq!(sr, 16_000);
    assert_eq!(ch, 1);
    assert_eq!(parsed, samples);

    // Build a WAV with optional LIST (odd size with pad byte) and fact chunks before data.
    let mut custom = Vec::new();
    custom.extend_from_slice(b"RIFF");
    custom.extend_from_slice(&0u32.to_le_bytes()); // placeholder
    custom.extend_from_slice(b"WAVE");
    // fmt chunk (16 bytes)
    custom.extend_from_slice(&wav[12..36]);
    // fact chunk (4 bytes)
    custom.extend_from_slice(b"fact");
    custom.extend_from_slice(&4u32.to_le_bytes());
    custom.extend_from_slice(&(samples.len() as u32).to_le_bytes());
    // LIST chunk (odd length 5 + 1 pad byte)
    custom.extend_from_slice(b"LIST");
    custom.extend_from_slice(&5u32.to_le_bytes());
    custom.extend_from_slice(b"INFO!");
    custom.push(0u8); // RIFF word-alignment pad
    // data chunk
    custom.extend_from_slice(&wav[36..]);
    let riff_size = (custom.len() - 8) as u32;
    custom[4..8].copy_from_slice(&riff_size.to_le_bytes());

    let (parsed2, sr2, ch2) = wav_to_pcm16(&custom).expect("wav with LIST/fact chunks");
    assert_eq!(sr2, 16_000);
    assert_eq!(ch2, 1);
    assert_eq!(parsed2, samples);
}

#[test]
fn resampler_48k_stereo_to_16k_mono() {
    // 480 stereo frames at 48 kHz => 160 mono frames at 16 kHz.
    // Left = 0.5, Right = 0.1 => Mono average = 0.3 => ~9830 i16.
    let mut stereo = Vec::with_capacity(480 * 2);
    for _ in 0..480 {
        stereo.push(0.5f32);
        stereo.push(0.1f32);
    }
    let mut out = Vec::with_capacity(200);
    resample_to_16k_mono(&stereo, 48_000, 2, &mut out);
    assert_eq!(out.len(), 160);
    for &s in &out {
        assert!((s as i32 - 9830).abs() <= 2, "unexpected sample: {s}");
    }
}

#[test]
fn bpe_vocab_hotword_filter_rejects_digits_and_oov() {
    let root = repo_root();
    let model_dir = root.join("model/streaming-zipformer-bilingual-zh-en");
    let bpe_path = model_dir.join("bpe.vocab");
    let tok_path = model_dir.join("tokens.txt");

    let bpe_opt = bpe_path.is_file().then_some(bpe_path.as_path());
    let tok_opt = tok_path.is_file().then_some(tok_path.as_path());

    let input: Vec<String> = vec![
        "微信2".into(),
        "QQ123".into(),
        "12345".into(),
        "测试@游戏".into(),
        "★Steam".into(),
        "foo$bar".into(),
        "开".into(),
        "X".into(),
        "微信".into(),
        "Steam".into(),
        "网易云音乐".into(),
        "Visual Studio".into(),
        "打开 Steam".into(),
        "steam".into(), // duplicate case-insensitive
    ];

    let filtered = filter_hotwords_with_bpe_vocab(&input, bpe_opt, tok_opt);
    assert!(
        !filtered
            .iter()
            .any(|s| s.contains('2') || s.contains("123"))
    );
    assert!(
        !filtered
            .iter()
            .any(|s| s.contains('@') || s.contains('★') || s.contains('$'))
    );
    assert!(!filtered.iter().any(|s| s == "开" || s == "X"));
    assert_eq!(
        filtered,
        vec![
            "微信".to_string(),
            "STEAM".to_string(),
            "网易云音乐".to_string(),
            "VISUAL STUDIO".to_string(),
            "打开 STEAM".to_string(),
        ]
    );
}

#[test]
fn audio_capture_route_mode_and_device_enumeration() {
    let _devices = list_input_devices();
    let capture = AudioCapture::with_capacity(16_000);
    assert_eq!(capture.route_mode(), InputRouteMode::SystemDefault);
    assert_eq!(capture.current_rms(), 0.0);
    assert!(!capture.is_capturing());

    capture.set_route_mode(InputRouteMode::Specific("NonExistentMic".into()));
    assert_eq!(
        capture.route_mode(),
        InputRouteMode::Specific("NonExistentMic".into())
    );
    assert!(capture.start_session().is_err());

    capture.set_route_mode(InputRouteMode::SystemDefault);
    capture.cancel_session();
    assert!(!capture.is_capturing());
}

#[test]
fn sherpa_onnx_dll_and_models_integration() {
    let api = SherpaApi::global().expect("sherpa-onnx-c-api.dll must load");
    let ver = api.version();
    assert!(!ver.is_empty(), "SherpaOnnxGetVersionStr returned empty");
    let ort_ver = api.onnxruntime_version().unwrap_or_default();
    println!(
        "Loaded sherpa-onnx v{ver} (onnxruntime v{ort_ver}) from {:?}",
        api.dll_path()
    );

    let root = repo_root();

    // 1. StreamingZipformer integration + hotword OOV/digit filtering
    let zip_dir = root.join("model/streaming-zipformer-bilingual-zh-en");
    if zip_dir.is_dir() {
        let t0 = Instant::now();
        let backend = StreamingZipformerBackend::new(StreamingZipformerConfig {
            encoder: zip_dir.join("encoder-epoch-99-avg-1.int8.onnx"),
            decoder: zip_dir.join("decoder-epoch-99-avg-1.onnx"),
            joiner: zip_dir.join("joiner-epoch-99-avg-1.int8.onnx"),
            tokens: zip_dir.join("tokens.txt"),
            bpe_vocab: Some(zip_dir.join("bpe.vocab")),
            modeling_unit: None,
            num_threads: 2,
            max_active_paths: 6,
            hotwords_score: 1.6,
            silence_rms: 0.001,
            tail_pad_s: 0.30,
            provider: "cpu".into(),
        })
        .expect("StreamingZipformerBackend init failed");
        println!(
            "StreamingZipformer init latency: {:.1} ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );

        // Include digit-containing & OOV hotwords to verify clean filtering with zero decoder error.
        let accepted = backend.set_hotwords(&[
            "微信2".into(),
            "QQ123".into(),
            "测试@OOV".into(),
            "微信".into(),
            "Steam".into(),
            "网易云音乐".into(),
        ]);
        assert_eq!(accepted, 3);
        let hw_buf = backend.hotwords_buf();
        assert!(hw_buf.contains("微信 :1.6"));
        assert!(hw_buf.contains("STEAM :1.6"));
        assert!(!hw_buf.contains('2'));

        // Near-silence gate on finalize()
        let silence_pcm = vec![0u8; 16_000];
        let silent_res = backend.finalize(&silence_pcm).expect("silent finalize");
        assert_eq!(silent_res.text, "");
        assert_eq!(
            silent_res.raw.get("gate").and_then(|v| v.as_str()),
            Some("near_silence")
        );

        // Synthetic tone through streaming API + finalize()
        let tone_f32: Vec<f32> = (0..8000)
            .map(|i| 0.05 * (2.0 * PI * 440.0 * i as f32 / 16_000.0).sin())
            .collect();
        let mut session = backend.start_stream().expect("start_stream with hotwords");
        session.accept_samples(&tone_f32[..4000]);
        let _partial = session.partial_text();
        session.accept_samples(&tone_f32[4000..]);
        let stream_res = session.finish();
        assert_eq!(stream_res.model, StreamingZipformerBackend::MODEL_NAME);
        assert_eq!(stream_res.mode, "streaming");

        let tone_pcm = f32_to_pcm16_bytes(&tone_f32);
        let fin_res = backend.finalize(&tone_pcm).expect("tone finalize");
        assert_eq!(fin_res.model, StreamingZipformerBackend::MODEL_NAME);

        // Trait factory with configs/execute.json
        let exec_cfg_path = root.join("configs/execute.json");
        if exec_cfg_path.is_file() {
            let text = std::fs::read_to_string(&exec_cfg_path).expect("read execute.json");
            let val: serde_json::Value = serde_json::from_str(&text).expect("parse execute.json");
            let dyn_asr = build_asr_backend_with_base_dir(&val, Some(&root))
                .expect("build_asr_backend_with_base_dir");
            assert_eq!(dyn_asr.model_name(), StreamingZipformerBackend::MODEL_NAME);
        }
    }

    // 2. OfflineParaformer integration (if present)
    let para_dir = root.join("model/paraformer-zh-small");
    if para_dir.is_dir() {
        let t0 = Instant::now();
        let para = OfflineParaformerBackend::new(OfflineParaformerConfig {
            model: para_dir.join("model.int8.onnx"),
            tokens: para_dir.join("tokens.txt"),
            num_threads: 2,
            silence_rms: 0.001,
            provider: "cpu".into(),
        })
        .expect("OfflineParaformerBackend init failed");
        println!(
            "OfflineParaformer init latency: {:.1} ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        para.warmup().expect("paraformer warmup");
        let silent_res = para.finalize(&vec![0u8; 3200]).expect("para silent");
        assert_eq!(silent_res.text, "");
    }

    // 3. KeywordSpotter integration
    let kws_dir = root.join("model/kws-zh-en-3m");
    if kws_dir.is_dir() {
        let t0 = Instant::now();
        let mut kws = KeywordSpotter::new(KeywordSpotterConfig {
            encoder: kws_dir.join("encoder-epoch-13-avg-2-chunk-16-left-64.int8.onnx"),
            decoder: kws_dir.join("decoder-epoch-13-avg-2-chunk-16-left-64.onnx"),
            joiner: kws_dir.join("joiner-epoch-13-avg-2-chunk-16-left-64.int8.onnx"),
            tokens: kws_dir.join("tokens.txt"),
            keywords: vec!["小助手".into(), "你好助手".into()],
            keywords_file: None,
            num_threads: 1,
            max_active_paths: 4,
            num_trailing_blanks: 1,
            keywords_score: 1.5,
            keywords_threshold: 0.25,
            provider: "cpu".into(),
        })
        .expect("KeywordSpotter init failed");
        println!(
            "KeywordSpotter init latency: {:.1} ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let zeros = vec![0.0f32; 3200];
        assert_eq!(kws.accept_samples(&zeros), None);
        kws.reset();
    }

    // 4. SileroVad integration
    let vad_model = root.join("model/vad/silero_vad.onnx");
    if vad_model.is_file() {
        let t0 = Instant::now();
        let mut vad =
            SileroVad::new(SileroVadConfig::from_model(&vad_model)).expect("SileroVad init failed");
        println!(
            "SileroVad init latency: {:.1} ms",
            t0.elapsed().as_secs_f64() * 1000.0
        );
        let silence = vec![0.0f32; 1600];
        assert!(!vad.accept_samples(&silence));
        vad.flush();
        assert_eq!(vad.pop_speech_segment(), None);
        vad.reset();
    }
}

#[test]
fn barge_in_player_stop_latency_under_20ms() {
    // 2-second 16 kHz mono low-volume sine WAV
    let sample_rate = 16_000u32;
    let total_samples = sample_rate as usize * 2;
    let samples: Vec<f32> = (0..total_samples)
        .map(|i| 0.01 * (2.0 * PI * 440.0 * i as f32 / sample_rate as f32).sin())
        .collect();
    let wav = pcm16_to_wav(&f32_to_pcm16_bytes(&samples), sample_rate, 1);

    let player = BargeInPlayer::new();
    player.play_wav(wav);
    // Give playback worker time to open waveOut and submit buffer.
    thread::sleep(Duration::from_millis(80));
    let was_playing = player.is_playing();

    let t0 = Instant::now();
    player.stop();
    let stop_ms = t0.elapsed().as_secs_f64() * 1000.0;
    println!("BargeInPlayer::stop() latency: {stop_ms:.3} ms (was_playing={was_playing})");

    assert!(!player.is_playing());
    assert!(
        stop_ms < 20.0,
        "BargeInPlayer::stop() exceeded 20ms budget: {stop_ms:.3} ms"
    );
}
