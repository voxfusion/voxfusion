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
struct whisper_metal_dec_weights;
struct whisper_metal_dec_context;

struct whisper_metal_dec_layer_weights {
    const struct ggml_tensor * attn_ln_0_w;
    const struct ggml_tensor * attn_ln_0_b;
    const struct ggml_tensor * attn_q_w;
    const struct ggml_tensor * attn_q_b;
    const struct ggml_tensor * attn_k_w;
    const struct ggml_tensor * attn_v_w;
    const struct ggml_tensor * attn_v_b;
    const struct ggml_tensor * attn_ln_1_w;
    const struct ggml_tensor * attn_ln_1_b;

    const struct ggml_tensor * cross_attn_ln_0_w;
    const struct ggml_tensor * cross_attn_ln_0_b;
    const struct ggml_tensor * cross_attn_q_w;
    const struct ggml_tensor * cross_attn_q_b;
    const struct ggml_tensor * cross_attn_ln_1_w;
    const struct ggml_tensor * cross_attn_ln_1_b;

    const struct ggml_tensor * mlp_ln_w;
    const struct ggml_tensor * mlp_ln_b;
    const struct ggml_tensor * mlp_0_w;
    const struct ggml_tensor * mlp_0_b;
    const struct ggml_tensor * mlp_1_w;
    const struct ggml_tensor * mlp_1_b;
};

struct whisper_metal_dec_model_desc {
    int n_vocab;
    int n_audio_ctx;
    int n_text_ctx;
    int n_text_state;
    int n_text_head;
    int n_text_layer;
    float eps;

    int token_eot;
    int token_solm;
    int token_nosp;
    int token_beg;
    int token_space;

    // Static suppression bitmasks (length n_vocab):
    // bit 0: always suppressed special tokens (not, sot, nosp, translate, transcribe, prev, all lang tokens)
    // bit 1: non-speech tokens (suppress_nst)
    const uint8_t * static_suppress_mask;

    const struct ggml_tensor * d_te;
    const struct ggml_tensor * d_pe;
    const struct ggml_tensor * d_ln_w;
    const struct ggml_tensor * d_ln_b;
    const struct whisper_metal_dec_layer_weights * layers;

    // Optional: share MTLDevice with Metal 4 encoder weights.
    const struct whisper_metal4_weights * enc_weights;
};

#define WHISPER_METAL_DEC_MAX_TOPK 8

struct whisper_metal_dec_beam_filter {
    uint8_t suppress_blank;   // is_initial && params.suppress_blank
    uint8_t no_timestamps;    // params.no_timestamps
    uint8_t force_eot;        // max_tokens reached -> mask [0..token_eot)
    uint8_t suppress_ts;      // mask [token_beg..n_vocab)
    uint8_t suppress_text;    // mask [0..token_eot)
    uint8_t suppress_solm;    // !params.tdrz_enable
    uint8_t suppress_nst;     // params.suppress_nst
    uint8_t _pad;
    int32_t ts_min_id;        // mask [token_beg..ts_min_id)
    int32_t ts_max_id;        // mask (ts_max_id..n_vocab)
};

struct whisper_metal_dec_topk_out {
    float   logsumexp;
    float   pt;
    float   ptsum;
    int32_t best_ts_id;
    int32_t count;
    int32_t _pad[3];
    int32_t top_id[WHISPER_METAL_DEC_MAX_TOPK];
    float   top_logit[WHISPER_METAL_DEC_MAX_TOPK];
    float   top_logprob[WHISPER_METAL_DEC_MAX_TOPK];
    float   top_prob[WHISPER_METAL_DEC_MAX_TOPK];
};

// Immutable read-only weights & compiled pipelines owned by whisper_context (standard Metal 2.1+, M1-M6).
struct whisper_metal_dec_weights * whisper_metal_dec_weights_init(const struct whisper_metal_dec_model_desc * desc);
void whisper_metal_dec_weights_free(struct whisper_metal_dec_weights * weights);

// Per-state mutable KV caches & scratch buffers owned by whisper_state.
// If enc_ctx != NULL, shares its MTLCommandQueue for zero-copy cross-KV handoff.
struct whisper_metal_dec_context * whisper_metal_dec_state_init(
    const struct whisper_metal_dec_weights * weights,
    struct whisper_metal4_context * enc_ctx);
void whisper_metal_dec_state_free(struct whisper_metal_dec_context * ctx);

// Upload / transpose ggml kv_cross tensors into head-contiguous GPU buffers (used when ggml encoder ran, e.g. M1-M4 macOS < 26).
bool whisper_metal_dec_set_cross_from_ggml(
    struct whisper_metal_dec_context * ctx,
    const struct ggml_tensor * kv_cross_k,
    const struct ggml_tensor * kv_cross_v,
    int n_audio_ctx);

// Internal GPU cross-KV buffers for zero-copy write from Metal 4 encoder (id<MTLBuffer> cast to void*).
void * whisper_metal_dec_get_cross_k_mtl(struct whisper_metal_dec_context * ctx);
void * whisper_metal_dec_get_cross_v_mtl(struct whisper_metal_dec_context * ctx);
void   whisper_metal_dec_mark_cross_valid(struct whisper_metal_dec_context * ctx, int n_audio_ctx);

// Run decoder forward pass for a batch of tokens.
// If sot_tok_idx >= 0 and no_speech_prob_out != NULL, computes the exact unfiltered
// softmax(logits[sot_tok_idx])[token_nosp] on GPU and writes it to *no_speech_prob_out.
bool whisper_metal_dec_decode(
    struct whisper_metal_dec_context * ctx,
    int n_tokens,
    const int32_t * tokens,
    const int32_t * pos,
    const int32_t * seq_id,
    const int8_t  * logits_flag,
    int kv_cap,
    int kv_head,
    int n_kv,
    const int32_t  * cell_pos,
    const uint32_t * cell_seq_mask,
    float * logits_out,
    int top_k,
    const struct whisper_metal_dec_beam_filter * filters,
    struct whisper_metal_dec_topk_out * topk_out,
    int sot_tok_idx,
    float * no_speech_prob_out);

#ifdef __cplusplus
}
#endif
