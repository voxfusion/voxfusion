//! On-device TinyASR transcription (Telegram's `tinyasr`, compiled in from
//! `crates/tinyasr`). Runs on the CPU.
//!
//! A language pack recognizes one language at a time and does not pick it
//! itself, so `tinylid` first finds which of the model's languages is spoken.

use std::io::Read;
use std::path::Path;
use std::time::Instant;

use super::{engine_worker, whisper};

/// Finds speech in the recording; every pack needs it.
const VAD_MODEL: &[u8] = include_bytes!("../../../crates/tinyasr/models/silero_vad.onnx.gz");
/// Identifies the spoken language.
const LANGUAGE_MODEL: &[u8] = include_bytes!("../../../crates/tinyasr/models/tinylid.bin.gz");

fn gunzip(reader: impl Read) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    flate2::read::GzDecoder::new(reader)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Failed to unpack TinyASR model: {e}"))?;
    Ok(bytes)
}

/// A language pack loaded together with the helper models it needs.
pub(super) struct TinyAsr {
    models: tinyasr::Models,
    language: tinyasr::lid::Model,
}

impl TinyAsr {
    pub fn open(model_path: &Path, threads: i32) -> Result<Self, String> {
        let load_error = |e: &str| format!("Failed to load TinyASR model: {e}");
        let threads = threads.max(1) as usize;

        let file = std::fs::File::open(model_path).map_err(|e| load_error(&e.to_string()))?;
        let asr = gunzip(std::io::BufReader::new(file))?;
        let vad = gunzip(VAD_MODEL)?;
        let mut models = tinyasr::Models::load(tinyasr::Files { asr: &asr, vad: &vad })
            .map_err(load_error)?;
        models.set_threads(threads);

        let mut language =
            tinyasr::lid::Model::from_bytes(&gunzip(LANGUAGE_MODEL)?).map_err(load_error)?;
        language.set_vad(&vad).map_err(load_error)?;
        language.set_threads(threads);

        Ok(Self { models, language })
    }

    /// Returns the text and which of `languages` it was recognized in. The
    /// model's main language comes first in `languages`.
    pub fn transcribe(
        &self,
        pcm: &[f32],
        languages: &[&str],
        dictionary: Option<&str>,
    ) -> Result<(String, Option<String>), String> {
        // Too little speech to identify, such as a single short word, is taken
        // to be in the model's main language.
        let language = match self.language.detect(pcm, languages) {
            Some((language, _)) => language,
            None => languages.first().copied().unwrap_or_default().to_string(),
        };

        let mut transcription =
            tinyasr::Transcription::new(&self.models, &language, tinyasr::DEFAULT_BEAM)?;
        let phrases: Vec<&str> = dictionary
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|phrase| !phrase.is_empty())
            .collect();
        transcription.set_context_phrases(&phrases, tinyasr::DEFAULT_CONTEXT_SCORE);
        transcription.push(pcm);
        transcription.finish();

        let mut text = String::new();
        for word in transcription.flatten() {
            // `join` marks words written without a space before them (Chinese).
            if !text.is_empty() && !word.join {
                text.push(' ');
            }
            text.push_str(&word.text);
        }
        Ok((text, Some(language)))
    }
}

/// Transcribes 16 kHz mono samples through the warm worker, or in this process
/// where there is none (Windows).
pub fn transcribe(
    model_path: &Path,
    samples: &[f32],
    languages: &[&str],
    dictionary: Option<&str>,
) -> Result<engine_worker::WorkerInference, String> {
    let threads = whisper::optimal_thread_count();
    if let Some(out) =
        engine_worker::transcribe_tinyasr(model_path, samples, languages, dictionary, threads)?
    {
        return Ok(out);
    }

    let t_load = Instant::now();
    let engine = TinyAsr::open(model_path, threads)?;
    let load_ms = t_load.elapsed().as_millis() as u64;
    let t_infer = Instant::now();
    let (text, detected_lang) = engine.transcribe(samples, languages, dictionary)?;
    Ok(engine_worker::WorkerInference {
        text,
        detected_lang,
        warm: false,
        load_ms,
        infer_ms: t_infer.elapsed().as_millis() as u64,
    })
}
