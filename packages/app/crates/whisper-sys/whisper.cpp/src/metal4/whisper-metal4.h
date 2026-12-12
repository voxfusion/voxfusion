#pragma once

#include <stddef.h>
#include <stdint.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

struct ggml_tensor;
struct whisper_metal4_weights;
struct whisper_metal4_context;
struct whisper_metal_dec_context;

struct whisper_metal4_layer_weights {
    const struct ggml_tensor * attn_ln_0_w;
    const struct ggml_tensor * attn_ln_0_b;
    const struct ggml_tensor * attn_q_w;
    const struct ggml_tensor * attn_q_b;
    const struct ggml_tensor * attn_k_w;
    const struct ggml_tensor * attn_v_w;
    const struct ggml_tensor * attn_v_b;
    const struct ggml_tensor * attn_ln_1_w;
    const struct ggml_tensor * attn_ln_1_b;
    const struct ggml_tensor * mlp_ln_w;
    const struct ggml_tensor * mlp_ln_b;
    const struct ggml_tensor * mlp_0_w;
    const struct ggml_tensor * mlp_0_b;
    const struct ggml_tensor * mlp_1_w;
    const struct ggml_tensor * mlp_1_b;
};

struct whisper_metal4_cross_weights {
    const struct ggml_tensor * cross_attn_k_w;
    const struct ggml_tensor * cross_attn_v_w;
    const struct ggml_tensor * cross_attn_v_b;
};

struct whisper_metal4_model_desc {
    int n_mels;
    int n_audio_ctx;
    int n_audio_state;
    int n_audio_head;
    int n_audio_layer;
    int n_text_layer;
    float eps;

    const struct ggml_tensor * e_pe;
    const struct ggml_tensor * e_conv_1_w;
    const struct ggml_tensor * e_conv_1_b;
    const struct ggml_tensor * e_conv_2_w;
    const struct ggml_tensor * e_conv_2_b;
    const struct ggml_tensor * e_ln_w;
    const struct ggml_tensor * e_ln_b;

    const struct whisper_metal4_layer_weights * enc_layers;
    const struct whisper_metal4_cross_weights * cross_layers;
};

// Immutable read-only weights & compiled pipelines owned by whisper_context.
// Returns NULL if Metal 4 is unavailable (macOS < 26, non-Metal-4 GPU, or unsupported shape).
struct whisper_metal4_weights * whisper_metal4_weights_init(const struct whisper_metal4_model_desc * desc);
void whisper_metal4_weights_free(struct whisper_metal4_weights * weights);
void * whisper_metal4_weights_get_device(const struct whisper_metal4_weights * weights);

// Per-state mutable scratch buffers & command queue owned by whisper_state.
struct whisper_metal4_context * whisper_metal4_state_init(const struct whisper_metal4_weights * weights);
void whisper_metal4_state_free(struct whisper_metal4_context * ctx);
void * whisper_metal4_state_get_queue(struct whisper_metal4_context * ctx);

// Runs full conv + encoder + cross-KV projection in one Metal 4 command buffer.
// mel_in: [n_mels, 2*n_ctx] row-major float (same layout as whisper_state::inp_mel).
// If dec_ctx != NULL: writes head-contiguous [n_text_layer, n_head, n_ctx_pad, 64] F16 cross-KV
// directly into dec_ctx's GPU buffers (zero CPU copy). Otherwise copies into ggml kv_cross tensors.
bool whisper_metal4_encode_with_cross(
    struct whisper_metal4_context * ctx,
    const float * mel_in,
    int n_ctx,
    struct ggml_tensor * kv_cross_k_out,
    struct ggml_tensor * kv_cross_v_out,
    struct whisper_metal_dec_context * dec_ctx);

#ifdef __cplusplus
}
#endif
