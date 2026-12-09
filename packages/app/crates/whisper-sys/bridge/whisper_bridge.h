#pragma once

#include <stdbool.h>
#include <stddef.h>

#ifdef __cplusplus
extern "C" {
#endif

struct whisper_context;
struct whisper_state;

void vox_whisper_configure_logging(void);

struct whisper_context * vox_whisper_init_file(
    const char * path,
    bool use_gpu,
    bool flash_attn);

struct whisper_context * vox_whisper_init_buffer(
    const void * data,
    size_t size,
    bool use_gpu,
    bool flash_attn);

void vox_whisper_free_ctx(struct whisper_context * ctx);

struct whisper_state * vox_whisper_init_state(struct whisper_context * ctx);
void vox_whisper_free_state(struct whisper_state * state);

int vox_whisper_detect_lang(
    struct whisper_context * ctx,
    struct whisper_state * state,
    const float * pcm,
    int n_samples,
    int n_threads);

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
    int * out_lang_id);

int vox_whisper_n_segments(struct whisper_state * state);
const char * vox_whisper_segment_text(struct whisper_state * state, int idx);
const char * vox_whisper_lang_str(int lang_id);

#ifdef __cplusplus
}
#endif
