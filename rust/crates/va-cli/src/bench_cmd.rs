//! Cold-start, memory footprint, and TTS barge-in abort latency benchmark (`va-cli bench`).

use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use va_audio_asr::{
    AsrConfig, BargeInPlayer, StreamingZipformerBackend, build_asr_backend_with_base_dir,
    f32_to_pcm16_bytes, pcm16_to_wav,
};
use va_core::contracts::{AsrBackend, TtsBackend};
use va_gamepad::check_bt_bridge_prerequisites;
use va_os_win::SapiTtsBackend;
use va_plugin_steam::load_plugin_router_with_builtin_adapters;

use crate::runner::{discover_snapshot_and_hotwords, load_runtime_env, process_memory_mb};

/// Run `va-cli bench [--config <path>]`.
pub fn cmd_bench(config: Option<PathBuf>) -> i32 {
    let total_start = Instant::now();
    let env = match load_runtime_env(config.as_deref()) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("error: {err}");
            return 1;
        }
    };

    // 1. Cache-first discovery + Steam merge
    let disc_start = Instant::now();
    let discovery = match discover_snapshot_and_hotwords(&env, false) {
        Ok(d) => d,
        Err(err) => {
            eprintln!("error: discovery benchmark failed: {err}");
            return 1;
        }
    };
    let disc_ms = disc_start.elapsed().as_secs_f64() * 1000.0;

    // 2. Declarative plugins + Steam L2 load
    let plug_start = Instant::now();
    let plugin_count = if env.plugins_dir.is_dir() {
        match load_plugin_router_with_builtin_adapters(&env.plugins_dir) {
            Ok(router) => router.plugins.len(),
            Err(err) => {
                eprintln!("error: plugin load failed: {err}");
                return 1;
            }
        }
    } else {
        0
    };
    let plug_ms = plug_start.elapsed().as_secs_f64() * 1000.0;

    // 3. ASR init + hotwords filtering + warmup (keep backend alive through memory measurement)
    let asr_start = Instant::now();
    let mut accepted_hotwords = 0usize;
    let mut _asr_keepalive: Option<std::sync::Arc<dyn va_core::contracts::AsrBackend>> = None;
    let asr_label = match serde_json::from_value::<AsrConfig>(env.config.clone()) {
        Ok(AsrConfig::StreamingZipformer(mut zip_cfg)) => {
            if !zip_cfg.encoder.is_absolute() {
                zip_cfg.encoder = env.resource_root.join(&zip_cfg.encoder);
            }
            if !zip_cfg.decoder.is_absolute() {
                zip_cfg.decoder = env.resource_root.join(&zip_cfg.decoder);
            }
            if !zip_cfg.joiner.is_absolute() {
                zip_cfg.joiner = env.resource_root.join(&zip_cfg.joiner);
            }
            if !zip_cfg.tokens.is_absolute() {
                zip_cfg.tokens = env.resource_root.join(&zip_cfg.tokens);
            }
            if let Some(ref bpe) = zip_cfg.bpe_vocab
                && !bpe.is_absolute()
            {
                zip_cfg.bpe_vocab = Some(env.resource_root.join(bpe));
            }
            match StreamingZipformerBackend::new(zip_cfg) {
                Ok(backend) => {
                    accepted_hotwords = backend.set_hotwords(&discovery.hotwords);
                    let _ = backend.warmup();
                    let label = backend.model_name().to_string();
                    _asr_keepalive = Some(std::sync::Arc::new(backend));
                    label
                }
                Err(err) => format!("unavailable ({err})"),
            }
        }
        _ => match build_asr_backend_with_base_dir(&env.config, Some(&env.resource_root)) {
            Ok(backend) => {
                let _ = backend.warmup();
                let label = backend.model_name().to_string();
                _asr_keepalive = Some(backend);
                label
            }
            Err(err) => format!("unavailable ({err})"),
        },
    };
    let asr_ms = asr_start.elapsed().as_secs_f64() * 1000.0;

    // 4. SAPI TTS warmup + phrase prerender
    let tts_start = Instant::now();
    let tts = SapiTtsBackend::default();
    let tts_ok = tts.warmup().is_ok();
    if tts_ok {
        tts.prerender(&["操作已完成", "已取消"]);
    }
    let tts_ms = tts_start.elapsed().as_secs_f64() * 1000.0;

    let cold_ready_ms = total_start.elapsed().as_secs_f64() * 1000.0;
    let mem = process_memory_mb();

    // 5. BargeInPlayer::stop() latency on a 2-second synthetic WAV (16 kHz mono sine wave)
    let sample_rate = 16_000u32;
    let mut samples = Vec::with_capacity(sample_rate as usize * 2);
    for i in 0..(sample_rate as usize * 2) {
        let t = i as f32 / sample_rate as f32;
        samples.push(0.08 * (2.0 * std::f32::consts::PI * 440.0 * t).sin());
    }
    let synthetic_wav = pcm16_to_wav(&f32_to_pcm16_bytes(&samples), sample_rate, 1);

    let player = BargeInPlayer::new();
    player.play_wav(synthetic_wav);
    thread::sleep(Duration::from_millis(80));
    let stop_start = Instant::now();
    player.stop();
    let stop_ms = stop_start.elapsed().as_secs_f64() * 1000.0;
    let stopped_cleanly = !player.is_playing();

    println!("=== va-cli Benchmark ===");
    println!(
        "  1. Discovery (cache={:<5}): {:7.1} ms  (apps={}, steam={})",
        discovery.from_cache,
        disc_ms,
        discovery.snapshot.apps.len(),
        discovery.steam_count
    );
    println!(
        "  2. Plugin Router Load   : {:7.1} ms  (plugins={})",
        plug_ms, plugin_count
    );
    println!(
        "  3. ASR Init + Warmup    : {:7.1} ms  (backend={}, hotwords={})",
        asr_ms, asr_label, accepted_hotwords
    );
    println!(
        "  4. SAPI TTS Warmup      : {:7.1} ms  (ok={})",
        tts_ms, tts_ok
    );
    println!("  ----------------------------------------");
    println!("  Total Cold-Start Ready  : {:7.1} ms", cold_ready_ms);
    if let Some(m) = mem {
        println!(
            "  Process Memory          : WorkingSet={:.2} MB | Private={:.2} MB",
            m.working_set_mb, m.private_mb
        );
    } else {
        println!("  Process Memory          : unavailable");
    }
    println!(
        "  Barge-In Stop (2s WAV)  : {:7.3} ms  (stopped_cleanly={})",
        stop_ms, stopped_cleanly
    );
    let bt_prereqs = check_bt_bridge_prerequisites();
    println!(
        "  Gamepad Env             : ds5_untethered={}, opus={}, vigem={}",
        bt_prereqs.untethered_running, bt_prereqs.opus_ok, bt_prereqs.vigem_ok
    );

    if stopped_cleanly { 0 } else { 1 }
}
