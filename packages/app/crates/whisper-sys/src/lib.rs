use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::Path;
use std::ptr;
use std::sync::Arc;

#[repr(C)]
struct RawWhisperContext {
    _private: [u8; 0],
}

#[repr(C)]
struct RawWhisperState {
    _private: [u8; 0],
}

unsafe extern "C" {
    fn vox_whisper_init_file(
        path: *const c_char,
        use_gpu: bool,
        flash_attn: bool,
    ) -> *mut RawWhisperContext;
    fn vox_whisper_init_buffer(
        data: *const c_void,
        size: usize,
        use_gpu: bool,
        flash_attn: bool,
    ) -> *mut RawWhisperContext;
    fn vox_whisper_free_ctx(ctx: *mut RawWhisperContext);

    fn vox_whisper_init_state(ctx: *mut RawWhisperContext) -> *mut RawWhisperState;
    fn vox_whisper_free_state(state: *mut RawWhisperState);

    fn vox_whisper_detect_lang(
        ctx: *mut RawWhisperContext,
        state: *mut RawWhisperState,
        pcm: *const f32,
        n_samples: c_int,
        n_threads: c_int,
    ) -> c_int;

    fn vox_whisper_transcribe(
        ctx: *mut RawWhisperContext,
        state: *mut RawWhisperState,
        pcm: *const f32,
        n_samples: c_int,
        reuse_mel: bool,
        n_threads: c_int,
        beam_size: c_int,
        no_timestamps: bool,
        language: *const c_char,
        initial_prompt: *const c_char,
        out_lang_id: *mut c_int,
    ) -> c_int;

    fn vox_whisper_n_segments(state: *mut RawWhisperState) -> c_int;
    fn vox_whisper_segment_text(state: *mut RawWhisperState, idx: c_int) -> *const c_char;
    fn vox_whisper_lang_str(lang_id: c_int) -> *const c_char;
}

struct WhisperContextInner {
    raw: *mut RawWhisperContext,
}

// SAFETY: Once initialized, `whisper_context` holds immutable model weights and
// vocabulary metadata; per-call mutable state lives exclusively in `WhisperState`.
unsafe impl Send for WhisperContextInner {}
unsafe impl Sync for WhisperContextInner {}

impl Drop for WhisperContextInner {
    fn drop(&mut self) {
        unsafe { vox_whisper_free_ctx(self.raw) };
    }
}

/// Loaded Whisper model weights and backend buffers.
pub struct WhisperContext {
    inner: Arc<WhisperContextInner>,
}

/// Parameters controlling how a Whisper model is loaded.
#[derive(Debug, Clone, Copy)]
pub struct WhisperContextParameters {
    pub use_gpu: bool,
    pub flash_attn: bool,
}

impl Default for WhisperContextParameters {
    fn default() -> Self {
        Self {
            use_gpu: cfg!(feature = "metal"),
            flash_attn: false,
        }
    }
}

impl WhisperContext {
    pub fn new_with_params(
        path: &Path,
        params: WhisperContextParameters,
    ) -> Result<Self, String> {
        let path_str = path
            .to_str()
            .ok_or_else(|| "Model path is not valid UTF-8".to_string())?;
        let c_path =
            CString::new(path_str).map_err(|_| "Model path contains interior NUL".to_string())?;
        let raw = unsafe { vox_whisper_init_file(c_path.as_ptr(), params.use_gpu, params.flash_attn) };
        if raw.is_null() {
            return Err(format!("whisper.cpp failed to load model from {}", path.display()));
        }
        Ok(Self {
            inner: Arc::new(WhisperContextInner { raw }),
        })
    }

    pub fn new_from_buffer_with_params(
        buffer: &[u8],
        params: WhisperContextParameters,
    ) -> Result<Self, String> {
        if buffer.is_empty() {
            return Err("Model buffer is empty".to_string());
        }
        let raw = unsafe {
            vox_whisper_init_buffer(
                buffer.as_ptr().cast::<c_void>(),
                buffer.len(),
                params.use_gpu,
                params.flash_attn,
            )
        };
        if raw.is_null() {
            return Err("whisper.cpp failed to load model from buffer".to_string());
        }
        Ok(Self {
            inner: Arc::new(WhisperContextInner { raw }),
        })
    }

    pub fn create_state(&self) -> Result<WhisperState, String> {
        let raw = unsafe { vox_whisper_init_state(self.inner.raw) };
        if raw.is_null() {
            return Err("whisper.cpp failed to allocate inference state".to_string());
        }
        Ok(WhisperState {
            raw,
            ctx: Arc::clone(&self.inner),
        })
    }
}

/// Mutable inference state bound to a [`WhisperContext`].
///
/// Holds an `Arc` to the parent context so the context always outlives `raw`,
/// regardless of struct field drop order in callers.
pub struct WhisperState {
    raw: *mut RawWhisperState,
    ctx: Arc<WhisperContextInner>,
}

// SAFETY: `WhisperState` owns its C `whisper_state` exclusively and is only
// accessed through `&mut self`.
unsafe impl Send for WhisperState {}

impl Drop for WhisperState {
    fn drop(&mut self) {
        unsafe { vox_whisper_free_state(self.raw) };
    }
}

/// Per-transcription inference options.
#[derive(Debug, Clone, Copy)]
pub struct TranscribeOptions<'a> {
    pub n_threads: i32,
    pub beam_size: i32,
    pub no_timestamps: bool,
    pub language: Option<&'a str>,
    pub initial_prompt: Option<&'a str>,
    /// When `true`, skips recomputing the mel spectrogram and reuses the mel
    /// and cached encoder output computed by a prior [`WhisperState::detect_lang`] call.
    pub reuse_mel: bool,
}

/// Output of a completed [`WhisperState::transcribe`] call.
#[derive(Debug, Clone)]
pub struct TranscribeOutput {
    pub text: String,
    pub detected_lang: Option<String>,
}

impl WhisperState {
    /// Computes the mel spectrogram for `pcm` and runs Whisper's language
    /// auto-detector at offset 0. The resulting mel spectrogram and encoder
    /// activations remain cached in this state for a subsequent
    /// [`Self::transcribe`] call with `reuse_mel = true`.
    pub fn detect_lang(&mut self, pcm: &[f32], n_threads: i32) -> Result<i32, String> {
        let n_samples = c_int::try_from(pcm.len())
            .map_err(|_| "Audio buffer exceeds maximum Whisper sample count".to_string())?;
        if n_samples <= 0 {
            return Err("Audio buffer is empty".to_string());
        }
        let lang_id = unsafe {
            vox_whisper_detect_lang(
                self.ctx.raw,
                self.raw,
                pcm.as_ptr(),
                n_samples,
                n_threads.max(1),
            )
        };
        if lang_id < 0 {
            return Err(format!("whisper language auto-detection failed (code {lang_id})"));
        }
        Ok(lang_id)
    }

    /// Runs Whisper transcription on `pcm` (or reuses the mel spectrogram from
    /// [`Self::detect_lang`] when `options.reuse_mel` is `true`).
    pub fn transcribe(
        &mut self,
        pcm: &[f32],
        options: TranscribeOptions<'_>,
    ) -> Result<TranscribeOutput, String> {
        let (pcm_ptr, n_samples) = if options.reuse_mel {
            (ptr::null(), 0)
        } else {
            let n = c_int::try_from(pcm.len())
                .map_err(|_| "Audio buffer exceeds maximum Whisper sample count".to_string())?;
            if n <= 0 {
                return Err("Audio buffer is empty".to_string());
            }
            (pcm.as_ptr(), n)
        };

        let c_lang = options
            .language
            .filter(|s| !s.is_empty())
            .map(CString::new)
            .transpose()
            .map_err(|_| "Language code contains interior NUL".to_string())?;
        let c_prompt = options
            .initial_prompt
            .filter(|s| !s.is_empty())
            .map(CString::new)
            .transpose()
            .map_err(|_| "Initial prompt contains interior NUL".to_string())?;

        let mut lang_id: c_int = -1;
        let rc = unsafe {
            vox_whisper_transcribe(
                self.ctx.raw,
                self.raw,
                pcm_ptr,
                n_samples,
                options.reuse_mel,
                options.n_threads.max(1),
                options.beam_size,
                options.no_timestamps,
                c_lang.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                c_prompt.as_ref().map_or(ptr::null(), |s| s.as_ptr()),
                &mut lang_id,
            )
        };
        if rc != 0 {
            return Err(format!("whisper transcription failed (code {rc})"));
        }

        let n_segments = unsafe { vox_whisper_n_segments(self.raw) };
        let mut text = String::new();
        for idx in 0..n_segments {
            let ptr = unsafe { vox_whisper_segment_text(self.raw, idx) };
            if !ptr.is_null() {
                let seg = unsafe { CStr::from_ptr(ptr) }.to_string_lossy();
                text.push_str(&seg);
            }
        }

        let detected_lang = (lang_id >= 0)
            .then(|| get_lang_str(lang_id))
            .flatten()
            .map(str::to_string);

        Ok(TranscribeOutput {
            text: text.trim().to_string(),
            detected_lang,
        })
    }
}

/// Maps a Whisper numeric language identifier to its ISO language code.
pub fn get_lang_str(lang_id: i32) -> Option<&'static str> {
    if lang_id < 0 {
        return None;
    }
    let ptr = unsafe { vox_whisper_lang_str(lang_id) };
    if ptr.is_null() {
        return None;
    }
    unsafe { CStr::from_ptr(ptr) }.to_str().ok()
}
