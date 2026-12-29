use std::path::Path;
#[cfg(target_os = "windows")]
use std::path::PathBuf;
#[cfg(target_os = "windows")]
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use whisper_sys::{TranscribeOptions, WhisperContext, WhisperContextParameters, WhisperState};

use super::db::DbState;
use super::{apps, audio, cleanup, engine_worker, models, parakeet, sites, tinyasr};
use crate::backend::TranscriptionResult;
use crate::memory;

#[cfg(target_os = "windows")]
struct CachedWhisper {
    path: PathBuf,
    ctx: Arc<WhisperContext>,
}

#[cfg(target_os = "windows")]
static WHISPER_CACHE: LazyLock<Mutex<Option<CachedWhisper>>> = LazyLock::new(|| Mutex::new(None));

/// Drops the cached Whisper model context (for example when switching or
/// deleting models) so its memory is released immediately.
pub fn clear_cache() {
    #[cfg(target_os = "windows")]
    if let Ok(mut guard) = WHISPER_CACHE.lock() {
        *guard = None;
    }
}

/// Error returned when a Windows x64 build compiled with AVX2 Whisper kernels
/// runs on a CPU that lacks those instructions.
pub const UNSUPPORTED_CPU_ERROR: &str = "This CPU does not support the AVX2/FMA/F16C/BMI2 instructions required for local Whisper transcription on Windows.";

#[cfg(target_os = "windows")]
fn ensure_supported_windows_cpu() -> Result<(), String> {
    #[cfg(all(target_arch = "x86_64", voxfusion_whisper_avx2))]
    {
        let supported = std::arch::is_x86_feature_detected!("sse4.2")
            && std::arch::is_x86_feature_detected!("avx")
            && std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("fma")
            && std::arch::is_x86_feature_detected!("f16c")
            && std::arch::is_x86_feature_detected!("bmi2");
        if !supported {
            return Err(UNSUPPORTED_CPU_ERROR.to_string());
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn open_whisper_context(model_path: &Path) -> Result<WhisperContext, String> {
    ensure_supported_windows_cpu()?;

    let ctx_params = WhisperContextParameters {
        use_gpu: false,
        // CPU builds run significantly faster through standard SGEMM attention
        // than CPU Flash Attention.
        flash_attn: false,
    };

    // MinGW's narrow `std::ifstream` inside whisper.cpp uses the active ANSI
    // codepage rather than UTF-8, so non-ASCII profile paths fail to open by
    // path. Read through Rust's wide Win32 path APIs in that case.
    if model_path.to_str().is_some_and(|s| s.is_ascii()) {
        WhisperContext::new_with_params(model_path, ctx_params)
            .map_err(|e| format!("Failed to load model: {}", e))
    } else {
        let bytes = std::fs::read(model_path)
            .map_err(|e| format!("Failed to read model file: {}", e))?;
        WhisperContext::new_from_buffer_with_params(&bytes, ctx_params)
            .map_err(|e| format!("Failed to load model from buffer: {}", e))
    }
}

#[cfg(not(target_os = "windows"))]
fn open_whisper_context(model_path: &Path) -> Result<WhisperContext, String> {
    let ctx_params = WhisperContextParameters {
        use_gpu: cfg!(target_os = "macos"),
        // Metal Flash Attention requires Apple Silicon simdgroup matrix ops;
        // keep it off on Intel Macs and CPU builds so attention stays on SGEMM.
        flash_attn: cfg!(all(target_os = "macos", target_arch = "aarch64")),
    };
    WhisperContext::new_with_params(model_path, ctx_params)
        .map_err(|e| format!("Failed to load model: {}", e))
}

#[cfg(target_os = "windows")]
fn cached_whisper_context(model_path: &Path) -> Result<(Arc<WhisperContext>, bool), String> {
    ensure_supported_windows_cpu()?;

    if let Ok(guard) = WHISPER_CACHE.lock()
        && let Some(cached) = guard.as_ref()
        && cached.path == model_path
    {
        return Ok((cached.ctx.clone(), true));
    }

    let ctx = Arc::new(open_whisper_context(model_path)?);
    if let Ok(mut guard) = WHISPER_CACHE.lock() {
        *guard = Some(CachedWhisper {
            path: model_path.to_path_buf(),
            ctx: ctx.clone(),
        });
    }
    Ok((ctx, false))
}

fn cap_prompt_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    s.chars().take(max_chars).collect()
}

/// OpenAI Whisper's standard beam width (5) with deterministic top-k search
/// preserves accuracy across homophones, accents, and dictionary terms while
/// cutting decoder compute vs beam 8.
#[cfg(not(target_os = "windows"))]
const WHISPER_BEAM_SIZE: i32 = 5;

/// Single Whisper encoder window length at 16 kHz (30 seconds). Recordings up
/// to one window use `no_timestamps = true` (best short-clip punctuation and
/// multilingual accuracy); longer recordings enable timestamps so chunk
/// boundaries align to natural speech pauses instead of slicing mid-word at
/// fixed 30 s intervals.
const SINGLE_CHUNK_SAMPLES: usize = 30 * 16_000;

/// Conservative silence gate (~-54 dBFS peak AND ~-68 dBFS RMS): strictly below
/// quiet human speech, but catches accidental silent taps where Whisper would
/// otherwise hallucinate text from the style/dictionary prompt.
const SILENCE_PEAK_THRESHOLD: f32 = 0.002;
const SILENCE_RMS_THRESHOLD: f32 = 0.0004;

/// Whether the active model is on disk and ready to transcribe.
pub fn check_model_status(active: &models::ActiveModel) -> Result<bool, String> {
    let active_id = models::active_model_id(active);
    let model = models::find_model(&active_id).ok_or_else(|| "Unknown active model".to_string())?;
    Ok(models::is_downloaded(model))
}

/// Returns an optimal CPU thread count for `ggml` workloads.
///
/// On Apple Silicon, using every core including Efficiency cores causes `ggml`
/// per-op barrier stalls; summing non-Efficiency performance tiers (which
/// handles both 2-tier M1–M4 and 3-tier M6 chips) and clamping to 4..=8 gives
/// consistently faster inference.
pub fn optimal_thread_count() -> i32 {
    #[cfg(target_os = "macos")]
    {
        if let Some(p_cores) = macos_performance_cores() {
            return p_cores.clamp(4, 8);
        }
    }
    std::thread::available_parallelism()
        .map(|count| (count.get().saturating_sub(1).max(1) as i32).min(8))
        .unwrap_or(4)
}

#[cfg(target_os = "macos")]
fn macos_performance_cores() -> Option<i32> {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};

    unsafe extern "C" {
        fn sysctlbyname(
            name: *const c_char,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> c_int;
    }

    let read_i32 = |key: &str| -> Option<i32> {
        let c_key = CString::new(key).ok()?;
        let mut val: i32 = 0;
        let mut len = std::mem::size_of::<i32>();
        let rc = unsafe {
            sysctlbyname(
                c_key.as_ptr(),
                (&mut val as *mut i32).cast(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        (rc == 0 && val > 0).then_some(val)
    };

    let read_str = |key: &str| -> Option<String> {
        let c_key = CString::new(key).ok()?;
        let mut buf = [0u8; 64];
        let mut len = buf.len();
        let rc = unsafe {
            sysctlbyname(
                c_key.as_ptr(),
                buf.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 || len == 0 {
            return None;
        }
        buf[buf.len() - 1] = 0;
        CStr::from_bytes_until_nul(&buf)
            .ok()
            .and_then(|s| s.to_str().ok())
            .map(str::to_owned)
    };

    let mut total = 0i32;
    for level in 0..4 {
        let Some(cpus) = read_i32(&format!("hw.perflevel{level}.physicalcpu")) else {
            break;
        };
        let is_efficiency = read_str(&format!("hw.perflevel{level}.name"))
            .is_some_and(|name| name.eq_ignore_ascii_case("Efficiency"));
        if !is_efficiency {
            total += cpus;
        }
    }
    (total > 0).then_some(total)
}

/// True when `samples` contains no audible speech (empty or below digital/room
/// silence thresholds).
fn is_silence(samples: &[f32]) -> bool {
    if samples.is_empty() {
        return true;
    }
    let mut peak = 0.0f32;
    let mut sum_sq = 0.0f64;
    for &s in samples {
        let a = s.abs();
        if a > peak {
            peak = a;
        }
        sum_sq += (s as f64) * (s as f64);
    }
    let rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    peak < SILENCE_PEAK_THRESHOLD && rms < SILENCE_RMS_THRESHOLD
}

fn read_wav_as_f32(path: &Path) -> Result<Vec<f32>, String> {
    let mut reader =
        hound::WavReader::open(path).map_err(|e| format!("Failed to open WAV: {}", e))?;
    let spec = reader.spec();
    let channels = spec.channels as usize;
    let sample_rate = spec.sample_rate;

    let samples: Vec<f32> = read_samples_as_f32(&mut reader, spec)?;

    let mono: Vec<f32> = if channels > 1 {
        samples
            .chunks(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32)
            .collect()
    } else {
        samples
    };

    if sample_rate != 16000 {
        let ratio = sample_rate as f64 / 16000.0;
        let output_len = (mono.len() as f64 / ratio) as usize;
        let mut resampled = Vec::with_capacity(output_len);
        for i in 0..output_len {
            let src_pos = i as f64 * ratio;
            let src_idx = src_pos as usize;
            let frac = (src_pos - src_idx as f64) as f32;
            let sample = if src_idx + 1 < mono.len() {
                mono[src_idx] * (1.0 - frac) + mono[src_idx + 1] * frac
            } else if src_idx < mono.len() {
                mono[src_idx]
            } else {
                0.0
            };
            resampled.push(sample);
        }
        Ok(resampled)
    } else {
        Ok(mono)
    }
}

fn read_samples_as_f32<R: std::io::Read>(
    reader: &mut hound::WavReader<R>,
    spec: hound::WavSpec,
) -> Result<Vec<f32>, String> {
    match spec.sample_format {
        hound::SampleFormat::Float => reader
            .samples::<f32>()
            .map(|sample| sample.map_err(|e| format!("Failed to read float sample: {}", e)))
            .collect(),
        hound::SampleFormat::Int if spec.bits_per_sample <= 16 => {
            let max_val = (1u32 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i16>()
                .map(|sample| {
                    sample
                        .map(|value| value as f32 / max_val)
                        .map_err(|e| format!("Failed to read 16-bit sample: {}", e))
                })
                .collect()
        }
        hound::SampleFormat::Int => {
            let max_val = (1u64 << (spec.bits_per_sample - 1)) as f32;
            reader
                .samples::<i32>()
                .map(|sample| {
                    sample
                        .map(|value| value as f32 / max_val)
                        .map_err(|e| format!("Failed to read int sample: {}", e))
                })
                .collect()
        }
    }
}

fn fetch_dictionary_words(conn: &rusqlite::Connection) -> Option<String> {
    let mut stmt = conn
        .prepare("SELECT word FROM dictionary_words ORDER BY created_at DESC LIMIT 50")
        .ok()?;
    let words: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .ok()?
        .filter_map(|r| r.ok())
        .collect();
    if words.is_empty() {
        None
    } else {
        Some(words.join(", "))
    }
}

/// Deletes `path` when dropped if `active`, so opting out of history leaves no
/// temporary recording on disk on any exit path (success, error, or panic).
struct DiscardOnDrop<'a> {
    path: &'a Path,
    active: bool,
}

impl Drop for DiscardOnDrop<'_> {
    fn drop(&mut self) {
        if self.active
            && let Err(err) = audio::discard_recording(self.path)
        {
            log::warn!(target: "audio", "discard_recording_failed error={err}");
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn transcribe_audio(
    db_state: &DbState,
    active: &models::ActiveModel,
    audio_path: &Path,
    bundle_id: Option<&str>,
    app_name: Option<&str>,
    domain: Option<&str>,
    fallback_style: &str,
    retain_recording: bool,
    command_mode: bool,
) -> Result<TranscriptionResult, String> {
    // Declared before `_discard` so `_discard` runs first while `audio_path` is
    // still protected from a concurrent Clear History.
    let _transcribing = audio::transcribing(audio_path);
    let _discard = DiscardOnDrop {
        path: audio_path,
        active: !retain_recording,
    };
    let (model, model_path, _model_use) = models::begin_transcription(active)?;
    memory::check_speech_memory()?;

    let start = Instant::now();

    let read_start = Instant::now();
    let audio_data = read_wav_as_f32(audio_path)?;
    let read_ms = read_start.elapsed().as_millis() as u64;
    let audio_duration_ms = if !audio_data.is_empty() {
        Some((audio_data.len() as f64 / 16.0) as i64)
    } else {
        None
    };

    if is_silence(&audio_data) {
        log::info!(
            target: "engine",
            "transcription_skipped_silence model={} engine={} audio_duration_ms={:?} read_ms={read_ms}",
            model.id,
            model.engine.as_str(),
            audio_duration_ms
        );
        return Ok(TranscriptionResult {
            word_count: 0,
            text: String::new(),
            processing_time_ms: start.elapsed().as_millis() as i64,
            audio_duration_ms,
        });
    }

    let (style_key, default_dict, app_dict, site_dict) = {
        let conn = db_state.conn.lock().map_err(|e| e.to_string())?;
        // Command Mode preserves custom vocabulary hints but bypasses dictation
        // style overrides so spoken instructions reach the CLI verbatim.
        let style_key = if command_mode {
            apps::DEFAULT_STYLE_KEY.to_string()
        } else {
            apps::resolve_style_key(&conn, bundle_id, domain, Some(fallback_style))
        };
        let (default_dict, app_dict, site_dict) = resolve_dictionary_parts(&conn, bundle_id, domain);
        (style_key, default_dict, app_dict, site_dict)
    };

    // Keep only one Metal model resident on small Macs. Release the previous
    // cleanup worker before loading speech, including on a manual retry.
    if memory::small_mac() || memory::pressure().elevated() {
        cleanup::evict("speech_memory");
    }
    let (mut text, detected_lang, warm, load_ms, infer_ms) = match model.engine {
        models::Engine::Parakeet => {
            let dictionary = merge_dictionaries(
                default_dict.as_deref(),
                app_dict.as_deref(),
                site_dict.as_deref(),
            );
            let out =
                parakeet::transcribe(&model_path, audio_path, &audio_data, dictionary.as_deref())?;
            (out.text, None, out.warm, out.load_ms, out.infer_ms)
        }
        models::Engine::Qwen3 => {
            // Prioritize matching site and app entries ahead of global entries
            // so the Qwen3 prompt budget never drops context-specific words.
            let dictionary = merge_dictionaries(
                site_dict.as_deref(),
                app_dict.as_deref(),
                default_dict.as_deref(),
            );
            let out = parakeet::transcribe_qwen3(
                &model_path,
                audio_path,
                &audio_data,
                dictionary.as_deref(),
            )?;
            (out.text, None, out.warm, out.load_ms, out.infer_ms)
        }
        models::Engine::TinyAsr(languages) => {
            // Only so many phrases are used: matching site and app entries
            // come first, as for Qwen3.
            let dictionary = merge_dictionaries(
                site_dict.as_deref(),
                app_dict.as_deref(),
                default_dict.as_deref(),
            );
            let out = tinyasr::transcribe(
                &model_path,
                &audio_data,
                languages,
                dictionary.as_deref(),
            )?;
            (out.text, out.detected_lang, out.warm, out.load_ms, out.infer_ms)
        }
        models::Engine::Whisper => {
            let dictionary = merge_dictionaries(
                default_dict.as_deref(),
                app_dict.as_deref(),
                site_dict.as_deref(),
            );
            transcribe_whisper(&model_path, &audio_data, &style_key, dictionary.as_deref())?
        }
        models::Engine::Llama => {
            return Err("Text cleanup models cannot be used for speech transcription.".to_string());
        }
    };

    drop(audio_data);
    let mut cleanup_ms = 0u64;
    if !command_mode && cleanup::is_enabled() && !text.trim().is_empty() {
        let language_ok = match detected_lang.as_deref() {
            Some(lang) => cleanup::supports_language(lang),
            None => cleanup::supports_script(&text),
        };
        if !language_ok {
            log::info!(
                target: "cleanup",
                "cleanup_skipped_unsupported_language lang={:?}",
                detected_lang
            );
        } else if memory::pressure().elevated() {
            log::info!(target: "cleanup", "cleanup_skipped_memory_pressure");
        } else if cleanup::engine_available() {
            match models::begin_cleanup() {
                Ok((_cleanup_model, cleanup_path, _cleanup_guard)) => {
                    if memory::small_mac() {
                        engine_worker::evict("cleanup_memory");
                    }
                    match cleanup::clean_text(
                        &cleanup_path,
                        app_name,
                        domain,
                        &style_key,
                        &text,
                    ) {
                        Ok(outcome) => {
                            let warm = outcome.warm;
                            let load_ms = outcome.load_ms;
                            let infer_ms = outcome.infer_ms;
                            if cleanup::apply_if_epoch_active(
                                outcome.epoch,
                                &mut text,
                                outcome.text,
                            ) {
                                cleanup_ms = load_ms + infer_ms;
                                log::info!(
                                    target: "cleanup",
                                    "cleanup_applied warm={warm} load_ms={load_ms} infer_ms={infer_ms} style={style_key} lang={:?}",
                                    detected_lang
                                );
                            } else {
                                log::info!(
                                    target: "cleanup",
                                    "cleanup_discarded_disabled"
                                );
                            }
                        }
                        Err(error) => {
                            log::warn!(
                                target: "cleanup",
                                "cleanup_failed_fallback error={error}"
                            );
                        }
                    }
                }
                Err(error) => {
                    log::debug!(target: "cleanup", "cleanup_not_ready reason={error}");
                }
            }
        }
    }

    let processing_time_ms = start.elapsed().as_millis() as i64;

    log::info!(
        target: "engine",
        "transcription_stage_timings model={} engine={} warm={warm} read_ms={read_ms} load_ms={load_ms} infer_ms={infer_ms} cleanup_ms={cleanup_ms} total_ms={processing_time_ms} audio_duration_ms={:?}",
        model.id,
        model.engine.as_str(),
        audio_duration_ms
    );

    // One transcription lifecycle for both engines. When history saving is
    // off, `_discard` deletes this temporary recording on exit without pruning
    // older saved recordings. When history saving is on, pruning happens only
    // after `save_transcription` succeeds so an opt-out mid-transcription
    // never evicts an older saved recording.
    Ok(TranscriptionResult {
        word_count: text.split_whitespace().count() as i64,
        text,
        processing_time_ms,
        audio_duration_ms,
    })
}

fn resolve_dictionary_parts(
    conn: &rusqlite::Connection,
    bundle_id: Option<&str>,
    domain: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    let default_dict = fetch_dictionary_words(conn);
    let app_dict = bundle_id
        .filter(|s| !s.is_empty())
        .and_then(|id| apps::fetch_app_dictionary_words(conn, id));
    let site_dict = domain
        .filter(|s| !s.is_empty())
        .and_then(|site| sites::fetch_site_dictionary_words(conn, site));
    (default_dict, app_dict, site_dict)
}

#[cfg(test)]
fn resolve_dictionary(
    conn: &rusqlite::Connection,
    bundle_id: Option<&str>,
    domain: Option<&str>,
) -> Option<String> {
    let (default_dict, app_dict, site_dict) = resolve_dictionary_parts(conn, bundle_id, domain);
    merge_dictionaries(
        default_dict.as_deref(),
        app_dict.as_deref(),
        site_dict.as_deref(),
    )
}

pub(super) fn load_whisper_state(model_path: &Path) -> Result<WhisperState, String> {
    let ctx = open_whisper_context(model_path)?;
    ctx.create_state()
        .map_err(|e| format!("Failed to create state: {}", e))
}

/// Runs a short silent pass to compile and cache Metal shader pipelines before
/// the user's first real dictation.
pub(super) fn run_whisper_warmup(
    state: &mut WhisperState,
    silence: &[f32],
    thread_count: i32,
) -> Result<(), String> {
    state
        .transcribe(
            silence,
            TranscribeOptions {
                n_threads: thread_count,
                beam_size: 1,
                no_timestamps: true,
                language: Some(apps::DEFAULT_LOCALE),
                initial_prompt: None,
                reuse_mel: false,
            },
        )
        .map_err(|e| format!("Whisper warmup failed: {e}"))?;
    Ok(())
}

/// Runs Whisper transcription on an already-loaded `WhisperState` with
/// single-encode reuse, beam-5 deterministic search on macOS/Linux (greedy on
/// Windows CPU), hybrid timestamps for >30 s audio, and localized style/dictionary prompts.
pub(super) fn run_whisper_with_state(
    state: &mut WhisperState,
    audio_data: &[f32],
    style_key: &str,
    dictionary: Option<&str>,
    thread_count: i32,
) -> Result<(String, Option<String>), String> {
    // Only run an explicit pre-pass language detect when a non-default style
    // needs the detected language to pick its localized style prompt. When it
    // succeeds, `reuse_mel = true` reuses both the mel spectrogram and the
    // cached chunk-0 encoder output so we still run the 32-layer encoder once.
    let (detected_lang, style_text, reuse_mel) = if style_key != apps::DEFAULT_STYLE_KEY {
        match state.detect_lang(audio_data, thread_count) {
            Ok(lang_id) => {
                let lang = whisper_sys::get_lang_str(lang_id)
                    .unwrap_or(apps::DEFAULT_LOCALE)
                    .to_string();
                let style_text = apps::style_prompt_text(style_key, &lang);
                (Some(lang), style_text, true)
            }
            Err(e) => {
                eprintln!("[whisper] lang_detect failed: {:?}", e);
                let style_text = apps::style_prompt_text(style_key, apps::DEFAULT_LOCALE);
                (Some(apps::DEFAULT_LOCALE.to_string()), style_text, false)
            }
        }
    } else {
        (None, "", false)
    };

    let composed_prompt = compose_prompt(style_text, dictionary);
    let capped_prompt = composed_prompt.as_deref().map(|p| cap_prompt_chars(p, 700));

    #[cfg(not(target_os = "windows"))]
    let beam_size = WHISPER_BEAM_SIZE;
    #[cfg(target_os = "windows")]
    let beam_size = 1;

    let output = state
        .transcribe(
            audio_data,
            TranscribeOptions {
                n_threads: thread_count,
                beam_size,
                no_timestamps: audio_data.len() <= SINGLE_CHUNK_SAMPLES,
                language: detected_lang.as_deref(),
                initial_prompt: capped_prompt.as_deref(),
                reuse_mel,
            },
        )
        .map_err(|e| format!("Transcription failed: {}", e))?;

    let final_lang = detected_lang.or(output.detected_lang);
    Ok((output.text, final_lang))
}

fn transcribe_whisper(
    model_path: &Path,
    audio_data: &[f32],
    style_key: &str,
    dictionary: Option<&str>,
) -> Result<(String, Option<String>, bool, u64, u64), String> {
    let thread_count = optimal_thread_count();

    match engine_worker::transcribe_whisper(
        model_path,
        audio_data,
        style_key,
        dictionary,
        thread_count,
    )? {
        Some(res) => {
            return Ok((
                res.text,
                res.detected_lang,
                res.warm,
                res.load_ms,
                res.infer_ms,
            ));
        }
        None => {}
    }

    // In-process path: Windows uses `WHISPER_CACHE`; non-Windows uses this
    // fallback only when the worker is unavailable (test harnesses).
    #[cfg(target_os = "windows")]
    {
        let t_load = Instant::now();
        let (ctx, warm) = cached_whisper_context(model_path)?;
        let mut state = ctx
            .create_state()
            .map_err(|e| format!("Failed to create state: {}", e))?;
        let load_ms = t_load.elapsed().as_millis() as u64;
        let t_infer = Instant::now();
        let (text, lang) =
            run_whisper_with_state(&mut state, audio_data, style_key, dictionary, thread_count)?;
        let infer_ms = t_infer.elapsed().as_millis() as u64;
        Ok((text, lang, warm, load_ms, infer_ms))
    }

    #[cfg(not(target_os = "windows"))]
    {
        let t_load = Instant::now();
        let mut state = load_whisper_state(model_path)?;
        let load_ms = t_load.elapsed().as_millis() as u64;
        let t_infer = Instant::now();
        let (text, lang) =
            run_whisper_with_state(&mut state, audio_data, style_key, dictionary, thread_count)?;
        let infer_ms = t_infer.elapsed().as_millis() as u64;
        crate::memory::release_free_pages();
        Ok((text, lang, false, load_ms, infer_ms))
    }
}

fn merge_dictionaries(
    default_dict: Option<&str>,
    app_dict: Option<&str>,
    site_dict: Option<&str>,
) -> Option<String> {
    let parts: Vec<&str> = [default_dict, app_dict, site_dict]
        .into_iter()
        .filter_map(|d| d.map(|s| s.trim()).filter(|s| !s.is_empty()))
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(", "))
    }
}

fn compose_prompt(style_text: &str, dictionary: Option<&str>) -> Option<String> {
    let mut parts: Vec<String> = Vec::new();
    let style_trimmed = style_text.trim();
    if !style_trimmed.is_empty() {
        parts.push(style_trimmed.to_string());
    }
    if let Some(dict) = dictionary.map(|d| d.trim()).filter(|d| !d.is_empty()) {
        parts.push(dict.to_string());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dictionary_db() -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE dictionary_words (word TEXT, created_at TEXT);
             CREATE TABLE app_dictionary_words (bundle_id TEXT, word TEXT, created_at TEXT);
             CREATE TABLE site_dictionary_words (domain TEXT, word TEXT, created_at TEXT);
             INSERT INTO dictionary_words VALUES ('VoxFusion', '2026-01-01');
             INSERT INTO app_dictionary_words VALUES ('test.editor', 'SolidJS', '2026-01-01');
             INSERT INTO app_dictionary_words VALUES ('other.app', 'UnrelatedApp', '2026-01-01');
             INSERT INTO site_dictionary_words VALUES ('project.test', 'CrispASR', '2026-01-01');
             INSERT INTO site_dictionary_words VALUES ('other.test', 'UnrelatedSite', '2026-01-01');",
        )
        .unwrap();
        conn
    }

    #[test]
    fn dictionary_includes_only_global_and_matching_contexts() {
        let conn = dictionary_db();
        assert_eq!(
            resolve_dictionary(&conn, Some("test.editor"), Some("project.test")).as_deref(),
            Some("VoxFusion, SolidJS, CrispASR"),
        );
        assert_eq!(
            resolve_dictionary(&conn, Some("test.editor"), None).as_deref(),
            Some("VoxFusion, SolidJS"),
        );
        assert_eq!(
            resolve_dictionary(&conn, None, Some("project.test")).as_deref(),
            Some("VoxFusion, CrispASR"),
        );
    }

    #[test]
    fn missing_context_keeps_global_dictionary_and_empty_dictionary_has_no_prompt() {
        let conn = dictionary_db();
        for context in [None, Some(""), Some("unknown")] {
            assert_eq!(
                resolve_dictionary(&conn, context, context).as_deref(),
                Some("VoxFusion")
            );
        }
        conn.execute("DELETE FROM dictionary_words", []).unwrap();
        assert_eq!(resolve_dictionary(&conn, None, None), None);
        assert_eq!(compose_prompt("", None), None);
    }

    #[test]
    fn whisper_keeps_style_and_dictionary_in_its_prompt() {
        assert_eq!(
            compose_prompt("Example prose.", Some("VoxFusion, SolidJS")).as_deref(),
            Some("Example prose.\n\nVoxFusion, SolidJS")
        );
        assert_eq!(cap_prompt_chars("Привет", 3), "При");
    }
}
