#include "whisper_bridge.h"

#include "ggml.h"
#include "whisper.h"

#include <cstdio>
#include <cstdlib>
#include <mutex>

namespace {

void vox_log_callback(enum ggml_log_level level, const char * text, void * user_data) {
    (void) user_data;
    if (!text) {
        return;
    }
    if (level == GGML_LOG_LEVEL_ERROR || level == GGML_LOG_LEVEL_WARN) {
        std::fputs(text, stderr);
    }
}

void ensure_logging_configured() {
    static std::once_flag once;
    std::call_once(once, []() {
        const char * verbose = std::getenv("VOXFUSION_WHISPER_VERBOSE");
        if (verbose && verbose[0] != '\0' && verbose[0] != '0') {
            return;
        }
        ggml_log_set(vox_log_callback, nullptr);
        whisper_log_set(vox_log_callback, nullptr);
    });
}

struct whisper_context_params make_context_params(bool use_gpu, bool flash_attn) {
    struct whisper_context_params cparams = whisper_context_default_params();
    cparams.use_gpu = use_gpu;
    cparams.flash_attn = flash_attn;
    return cparams;
}

} // namespace

extern "C" {

void vox_whisper_configure_logging(void) {
    ensure_logging_configured();
}

struct whisper_context * vox_whisper_init_file(
    const char * path,
    bool use_gpu,
    bool flash_attn) {
    if (!path) {
        return nullptr;
    }
    ensure_logging_configured();
    struct whisper_context_params cparams = make_context_params(use_gpu, flash_attn);
    return whisper_init_from_file_with_params_no_state(path, cparams);
}

struct whisper_context * vox_whisper_init_buffer(
    const void * data,
    size_t size,
    bool use_gpu,
    bool flash_attn) {
    if (!data || size == 0) {
        return nullptr;
    }
    ensure_logging_configured();
    struct whisper_context_params cparams = make_context_params(use_gpu, flash_attn);
    return whisper_init_from_buffer_with_params_no_state(
        const_cast<void *>(data),
        size,
        cparams);
}

void vox_whisper_free_ctx(struct whisper_context * ctx) {
    if (ctx) {
        whisper_free(ctx);
    }
}

struct whisper_state * vox_whisper_init_state(struct whisper_context * ctx) {
    if (!ctx) {
        return nullptr;
    }
    return whisper_init_state(ctx);
}

void vox_whisper_free_state(struct whisper_state * state) {
    if (state) {
        whisper_free_state(state);
    }
}

int vox_whisper_detect_lang(
    struct whisper_context * ctx,
    struct whisper_state * state,
    const float * pcm,
    int n_samples,
    int n_threads) {
    if (!ctx || !state || !pcm || n_samples <= 0) {
        return -1;
    }
    if (whisper_pcm_to_mel_with_state(ctx, state, pcm, n_samples, n_threads) != 0) {
        return -2;
    }
    return whisper_lang_auto_detect_with_state(ctx, state, 0, n_threads, nullptr);
}

int vox_whisper_transcribe(
    struct whisper_context * ctx,
    struct whisper_state * state,
    const float * pcm,
    int n_samples,
    bool reuse_mel,
    int n_threads,
    int beam_size,
    bool no_timestamps,
    const char * language,
    const char * initial_prompt,
    int * out_lang_id) {
    if (!ctx || !state) {
        return -1;
    }
    if (!reuse_mel && (!pcm || n_samples <= 0)) {
        return -2;
    }

    const enum whisper_sampling_strategy strategy =
        beam_size <= 1 ? WHISPER_SAMPLING_GREEDY : WHISPER_SAMPLING_BEAM_SEARCH;
    struct whisper_full_params fp = whisper_full_default_params(strategy);
    if (beam_size <= 1) {
        fp.greedy.best_of = 1;
    } else {
        fp.beam_search.beam_size = beam_size;
        fp.beam_search.patience = -1.0f;
    }

    fp.n_threads = n_threads;
    fp.no_context = true;
    fp.no_timestamps = no_timestamps;
    fp.print_progress = false;
    fp.print_special = false;
    fp.print_realtime = false;
    fp.print_timestamps = false;
    fp.suppress_nst = true;
    fp.temperature = 0.0f;
    fp.temperature_inc = 0.0f;
    fp.translate = false;
    fp.language = (language && language[0] != '\0') ? language : nullptr;
    fp.initial_prompt = (initial_prompt && initial_prompt[0] != '\0') ? initial_prompt : nullptr;

    const int rc = reuse_mel
        ? whisper_full_with_state(ctx, state, fp, nullptr, 0)
        : whisper_full_with_state(ctx, state, fp, pcm, n_samples);

    if (rc == 0 && out_lang_id) {
        *out_lang_id = whisper_full_lang_id_from_state(state);
    }
    return rc;
}

int vox_whisper_n_segments(struct whisper_state * state) {
    if (!state) {
        return 0;
    }
    return whisper_full_n_segments_from_state(state);
}

const char * vox_whisper_segment_text(struct whisper_state * state, int idx) {
    if (!state || idx < 0) {
        return nullptr;
    }
    return whisper_full_get_segment_text_from_state(state, idx);
}

const char * vox_whisper_lang_str(int lang_id) {
    return whisper_lang_str(lang_id);
}

} // extern "C"
