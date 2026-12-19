//! On-device Parakeet (TDT transducer) transcription.
//!
//! whisper-rs cannot run Parakeet, so we drive the GGUF through the `crispasr`
//! engine (CrispStrobe/CrispASR — a ggml/Metal C++ runtime, the same engine the
//! `cstr/parakeet-tdt-0.6b-v3-GGUF` files target).
//!
//! Whenever `libcrispasr.1.dylib` is present alongside the `crispasr` binary
//! (release bundles and `build-parakeet-engine.sh` installs), we run it inside
//! our persistent pipe-isolated `--engine-worker` via `crispasr_session_*`,
//! passing 16 kHz mono f32 PCM in memory (no temp WAV, no cold Metal reload).
//! When only the CLI binary is present (for example `VOXFUSION_PARAKEET_BIN`
//! overrides in development), we fall back to invoking `crispasr` directly.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::{audio, engine_worker, whisper};

#[cfg(target_os = "windows")]
const BIN_NAME: &str = "crispasr.exe";
#[cfg(not(target_os = "windows"))]
const BIN_NAME: &str = "crispasr";
#[cfg(target_os = "macos")]
const LIB_NAME: &str = "libcrispasr.1.dylib";
#[cfg(not(target_os = "macos"))]
const LIB_NAME: &str = "libcrispasr.so.1";

/// Resolves the `crispasr` engine binary. Search order:
/// 1. `VOXFUSION_PARAKEET_BIN` env override (absolute path)
/// 2. bundled resource: `<resources>/bin/crispasr` (release builds)
/// 3. app data: `<app_data>/bin/crispasr` (dev — build-parakeet-engine.sh)
fn resolve_binary() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("VOXFUSION_PARAKEET_BIN") {
        let pb = PathBuf::from(path);
        if pb.exists() {
            return Some(pb);
        }
    }
    if let Some(resources) = crate::paths::resource_dir() {
        let pb = resources.join("bin").join(BIN_NAME);
        if pb.exists() {
            return Some(pb);
        }
    }
    let pb = crate::paths::data_dir().join("bin").join(BIN_NAME);
    if pb.exists() {
        return Some(pb);
    }
    None
}

/// Resolves `libcrispasr.1.dylib` next to the active `crispasr` binary so our
/// warm `--engine-worker` can call `crispasr_session_*` directly. Canonicalizes
/// the path because macOS hardened-runtime programs refuse relative `dlopen` paths.
pub fn resolve_library() -> Option<PathBuf> {
    let bin = resolve_binary()?;
    let lib = bin.parent()?.join(LIB_NAME);
    lib.exists()
        .then(|| std::fs::canonicalize(&lib).unwrap_or(lib))
}

/// Whether the engine binary exists at any known location. Checked before a
/// Parakeet model can be made active — see [`super::models`].
pub fn engine_available() -> bool {
    resolve_binary().is_some()
}

/// Error for a missing engine, shown to the user when transcription or model
/// selection is attempted without it.
fn missing_engine_error() -> String {
    "The crispasr engine that runs Parakeet models is missing from this build. \
     Reinstall VoxFusion, or run packages/app/scripts/build-parakeet-engine.sh in development."
        .to_string()
}

/// Writes mono 16 kHz f32 samples as a 16-bit PCM WAV the engine can read,
/// alongside the source file. Held under the audio shutdown gate so shutdown
/// cannot finish cleanup before this file exists. Returns the temp path
/// (caller deletes it).
fn write_temp_wav_16k(audio_path: &Path, samples: &[f32]) -> Result<PathBuf, String> {
    audio::while_not_shutting_down(|| {
        let temp_path = audio_path.with_extension("parakeet16k.wav");
        let spec = hound::WavSpec {
            channels: 1,
            sample_rate: 16000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&temp_path, spec)
            .map_err(|e| format!("Failed to create temp WAV: {}", e))?;
        for &sample in samples {
            let scaled = (sample.clamp(-1.0, 1.0) * 32767.0) as i16;
            if let Err(e) = writer.write_sample(scaled) {
                drop(writer);
                let _ = std::fs::remove_file(&temp_path);
                return Err(format!("Failed to write WAV sample: {}", e));
            }
        }
        if let Err(e) = writer.finalize() {
            let _ = std::fs::remove_file(&temp_path);
            return Err(format!("Failed to finalize temp WAV: {}", e));
        }
        Ok(temp_path)
    })
}

pub struct ParakeetOutput {
    pub text: String,
    pub warm: bool,
    pub load_ms: u64,
    pub infer_ms: u64,
}

/// The pinned `libcrispasr` (`2cb51b114a`) session API auto-chunks multilingual
/// Parakeet audio past 20 s, whereas the `crispasr` CLI decodes up to 30 s in a
/// single pass. Keep clips above 20 s on the CLI path to preserve the exact
/// existing decode behavior.
const WARM_SESSION_MAX_SAMPLES: usize = 20 * 16_000;

/// Transcribes the given 16 kHz mono samples with the Parakeet GGUF at
/// `model_path` via the warm `libcrispasr` worker when available (for clips
/// up to 20 s), falling back to the `crispasr` CLI binary otherwise.
pub fn transcribe(
    model_path: &Path,
    audio_path: &Path,
    samples: &[f32],
    dictionary: Option<&str>,
) -> Result<ParakeetOutput, String> {
    let threads = whisper::optimal_thread_count();

    // Fast path: persistent pipe worker calling `libcrispasr` in memory.
    if samples.len() <= WARM_SESSION_MAX_SAMPLES {
        match engine_worker::transcribe_parakeet(model_path, samples, dictionary, threads) {
            Ok(Some(res)) => {
                return Ok(ParakeetOutput {
                    text: res.text,
                    warm: res.warm,
                    load_ms: res.load_ms,
                    infer_ms: res.infer_ms,
                });
            }
            Ok(None) => {}
            Err(err) if err == crate::memory::LOW_MEMORY_ERROR || crate::memory::pressure().elevated() => {
                return Err(err);
            }
            Err(err) => {
                log::warn!(target: "engine", "parakeet_worker_fallback error={err}");
            }
        }
    }

    // Fallback path: invoke the `crispasr` CLI subprocess directly.
    crate::memory::check_speech_memory()?;
    let binary = resolve_binary().ok_or_else(missing_engine_error)?;
    let wav_path = write_temp_wav_16k(audio_path, samples)?;
    let t0 = std::time::Instant::now();

    let mut command = Command::new(&binary);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .stdin(Stdio::null())
        .arg("-m")
        .arg(model_path)
        .arg("-f")
        .arg(&wav_path)
        .arg("-t")
        .arg(threads.to_string())
        .arg("-nt") // no timestamps
        .arg("-np"); // print only the transcription
    if let Some(words) = dictionary.filter(|words| !words.trim().is_empty()) {
        // Parakeet uses contextual vocabulary biasing, not Whisper prompts.
        // Pass one literal argument so spaces and shell characters stay data.
        command.arg("--hotwords").arg(words);
    }
    let result = command.output();

    let _ = std::fs::remove_file(&wav_path);

    let output = result.map_err(|e| {
        format!(
            "Failed to launch Parakeet engine ({}): {}. The 'crispasr' engine binary is required to run Parakeet models.",
            binary.display(),
            e
        )
    })?;

    if !output.status.success() {
        return Err(match output.status.code() {
            Some(code) => format!("Parakeet engine failed with exit code {code}."),
            None => "Parakeet engine terminated unexpectedly.".to_string(),
        });
    }

    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(ParakeetOutput {
        text,
        warm: false,
        load_ms: 0,
        infer_ms: t0.elapsed().as_millis() as u64,
    })
}

/// Maximum chunk length for a single Qwen3-ASR pass. Longer single-pass audio
/// degrades in the pinned CrispASR Qwen3 runtime (1.7B drops speech past 60s
/// and 0.6B drifts at 180s), whereas <=30s chunks transcribe reliably.
const QWEN3_MAX_CHUNK_SAMPLES: usize = 30 * 16_000;
/// Lower bound of the quiet-pause search window when splitting long Qwen3 audio
/// so cuts land between words rather than mid-syllable.
const QWEN3_SPLIT_MIN_SAMPLES: usize = 22 * 16_000;
/// Window size (100 ms) used to measure local speech energy near a chunk cut.
const QWEN3_ENERGY_WINDOW: usize = 1_600;

/// Splits `samples` into chunks of at most `QWEN3_MAX_CHUNK_SAMPLES`, choosing
/// the quietest 100 ms pause in `[22s..30s]` whenever a recording exceeds 30s.
fn split_qwen3_chunks(mut samples: &[f32]) -> Vec<&[f32]> {
    let mut chunks = Vec::new();
    while samples.len() > QWEN3_MAX_CHUNK_SAMPLES {
        let search_start = QWEN3_SPLIT_MIN_SAMPLES;
        let search_end = QWEN3_MAX_CHUNK_SAMPLES;
        let mut best_cut = search_end;
        let mut best_energy = f64::INFINITY;

        let mut pos = search_start;
        while pos + QWEN3_ENERGY_WINDOW <= search_end {
            let energy: f64 = samples[pos..pos + QWEN3_ENERGY_WINDOW]
                .iter()
                .map(|&s| (s as f64) * (s as f64))
                .sum();
            if energy < best_energy {
                best_energy = energy;
                best_cut = pos + QWEN3_ENERGY_WINDOW / 2;
            }
            pos += QWEN3_ENERGY_WINDOW / 2;
        }

        chunks.push(&samples[..best_cut]);
        samples = &samples[best_cut..];
    }
    if !samples.is_empty() {
        chunks.push(samples);
    }
    chunks
}

/// Transcribes 16 kHz mono samples with a Qwen3-ASR GGUF via the warm
/// `libcrispasr` worker when available, falling back to the `crispasr` CLI
/// binary otherwise.
pub fn transcribe_qwen3(
    model_path: &Path,
    audio_path: &Path,
    samples: &[f32],
    dictionary: Option<&str>,
) -> Result<ParakeetOutput, String> {
    if samples.is_empty() {
        return Ok(ParakeetOutput {
            text: String::new(),
            warm: false,
            load_ms: 0,
            infer_ms: 0,
        });
    }

    let threads = whisper::optimal_thread_count();
    let mut parts = Vec::new();
    let mut any_warm = false;
    let mut total_load_ms = 0u64;
    let mut total_infer_ms = 0u64;

    for chunk in split_qwen3_chunks(samples) {
        let out = transcribe_qwen3_chunk(model_path, audio_path, chunk, dictionary, threads)?;
        any_warm |= out.warm;
        total_load_ms += out.load_ms;
        total_infer_ms += out.infer_ms;
        let trimmed = out.text.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_string());
        }
    }

    Ok(ParakeetOutput {
        text: parts.join(" "),
        warm: any_warm,
        load_ms: total_load_ms,
        infer_ms: total_infer_ms,
    })
}

fn transcribe_qwen3_chunk(
    model_path: &Path,
    audio_path: &Path,
    samples: &[f32],
    dictionary: Option<&str>,
    threads: i32,
) -> Result<ParakeetOutput, String> {
    match engine_worker::transcribe_qwen3(model_path, samples, dictionary, threads) {
        Ok(Some(res)) => {
            return Ok(ParakeetOutput {
                text: res.text,
                warm: res.warm,
                load_ms: res.load_ms,
                infer_ms: res.infer_ms,
            });
        }
        Ok(None) => {}
        Err(err) if err == crate::memory::LOW_MEMORY_ERROR || crate::memory::pressure().elevated() => {
            return Err(err);
        }
        Err(err) => {
            log::warn!(target: "engine", "qwen3_worker_fallback error={err}");
        }
    }

    // Fallback path: invoke the `crispasr` CLI subprocess directly.
    // Disable external LID so CrispASR never tries to download a separate LID
    // model or misclassify Russian speech, and pass the same sanitized system
    // context as the warm worker via `--ask`.
    crate::memory::check_speech_memory()?;
    let binary = resolve_binary().ok_or_else(missing_engine_error)?;
    let wav_path = write_temp_wav_16k(audio_path, samples)?;
    let t0 = std::time::Instant::now();

    let mut command = Command::new(&binary);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .stdin(Stdio::null())
        .arg("-m")
        .arg(model_path)
        .arg("--backend")
        .arg("qwen3")
        .arg("--lid-backend")
        .arg("off")
        .arg("-f")
        .arg(&wav_path)
        .arg("-t")
        .arg(threads.to_string())
        .arg("-n")
        .arg("1024")
        .arg("-nt")
        .arg("-np");
    let context = engine_worker::sanitize_qwen3_context(dictionary);
    if !context.is_empty() {
        command.arg("--ask").arg(context);
    }
    let result = command.output();

    let _ = std::fs::remove_file(&wav_path);

    let output = result.map_err(|e| {
        format!(
            "Failed to launch Qwen3-ASR engine ({}): {}. The 'crispasr' engine binary is required to run Qwen3-ASR models.",
            binary.display(),
            e
        )
    })?;

    if !output.status.success() {
        return Err(match output.status.code() {
            Some(code) => format!("Qwen3-ASR engine failed with exit code {code}."),
            None => "Qwen3-ASR engine terminated unexpectedly.".to_string(),
        });
    }

    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(ParakeetOutput {
        text,
        warm: false,
        load_ms: 0,
        infer_ms: t0.elapsed().as_millis() as u64,
    })
}
