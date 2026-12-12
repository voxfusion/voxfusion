#include "whisper-metal4.h"
#include "whisper-metal-dec.h"

extern "C" {

struct whisper_metal4_weights * whisper_metal4_weights_init(const struct whisper_metal4_model_desc *) {
    return nullptr;
}

void whisper_metal4_weights_free(struct whisper_metal4_weights *) {}

void * whisper_metal4_weights_get_device(const struct whisper_metal4_weights *) {
    return nullptr;
}

struct whisper_metal4_context * whisper_metal4_state_init(const struct whisper_metal4_weights *) {
    return nullptr;
}

void whisper_metal4_state_free(struct whisper_metal4_context *) {}

void * whisper_metal4_state_get_queue(struct whisper_metal4_context *) {
    return nullptr;
}

bool whisper_metal4_encode_with_cross(
    struct whisper_metal4_context *,
    const float *,
    int,
    struct ggml_tensor *,
    struct ggml_tensor *,
    struct whisper_metal_dec_context *) {
    return false;
}

struct whisper_metal_dec_weights * whisper_metal_dec_weights_init(const struct whisper_metal_dec_model_desc *) {
    return nullptr;
}

void whisper_metal_dec_weights_free(struct whisper_metal_dec_weights *) {}

struct whisper_metal_dec_context * whisper_metal_dec_state_init(
    const struct whisper_metal_dec_weights *,
    struct whisper_metal4_context *) {
    return nullptr;
}

void whisper_metal_dec_state_free(struct whisper_metal_dec_context *) {}

bool whisper_metal_dec_set_cross_from_ggml(
    struct whisper_metal_dec_context *,
    const struct ggml_tensor *,
    const struct ggml_tensor *,
    int) {
    return false;
}

void * whisper_metal_dec_get_cross_k_mtl(struct whisper_metal_dec_context *) {
    return nullptr;
}

void * whisper_metal_dec_get_cross_v_mtl(struct whisper_metal_dec_context *) {
    return nullptr;
}

void whisper_metal_dec_mark_cross_valid(struct whisper_metal_dec_context *, int) {}

bool whisper_metal_dec_decode(
    struct whisper_metal_dec_context *,
    int,
    const int32_t *,
    const int32_t *,
    const int32_t *,
    const int8_t *,
    int,
    int,
    int,
    const int32_t *,
    const uint32_t *,
    float *,
    int,
    const struct whisper_metal_dec_beam_filter *,
    struct whisper_metal_dec_topk_out *,
    int,
    float *) {
    return false;
}

}
