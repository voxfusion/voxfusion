#include "whisper-metal-dec.h"
#include "whisper-metal4.h"

#if defined(__APPLE__) && defined(__aarch64__) && defined(GGML_USE_METAL)

#import <Foundation/Foundation.h>
#import <Metal/Metal.h>
#include <dispatch/dispatch.h>

#include "ggml.h"
#include "ggml-backend.h"

#include <algorithm>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <vector>

namespace {

// 16-byte aligned split Q6_0 weight layout (6.5 bits/weight: 4 low bits + 2 high bits + FP16 scale per 32 weights).
struct Q6Mat {
    id<MTLBuffer> q  = nil;  // [M, K/2] uint8 low nibbles
    id<MTLBuffer> hi = nil;  // [M, K/8] uint16 high 2-bits
    id<MTLBuffer> d  = nil;  // [M, K/32] half scales
};

struct DecLayerBufs {
    id<MTLBuffer> attn_ln_w, attn_ln_b;
    Q6Mat         qkv_w;
    id<MTLBuffer> qkv_b;
    Q6Mat         attn_out_w;
    id<MTLBuffer> attn_out_b;

    id<MTLBuffer> cross_ln_w, cross_ln_b;
    Q6Mat         cross_q_w;
    id<MTLBuffer> cross_q_b;
    Q6Mat         cross_out_w;
    id<MTLBuffer> cross_out_b;

    id<MTLBuffer> mlp_ln_w, mlp_ln_b;
    Q6Mat         mlp_0_w;
    id<MTLBuffer> mlp_0_b;
    Q6Mat         mlp_1_w;
    id<MTLBuffer> mlp_1_b;
};

// Standard Metal 2.2+ shaders (compatible with all Apple Silicon Macs, macOS 11.0+, M1-M6).
static NSString * const kMetalDecShaders = @R"(
#include <metal_stdlib>
using namespace metal;

constant float SQRT_2_OVER_PI = 0.7978845608028654f;
constant float GELU_COEF_A    = 0.044715f;

inline float fast_gelu(float x) {
    return 0.5f * x * (1.0f + precise::tanh(SQRT_2_OVER_PI * x * (1.0f + GELU_COEF_A * x * x)));
}

// ============================================================================
// 1. Token + Position Embedding (dequantizes directly from shared Q6_0 lm_w)
// ============================================================================
struct EmbArgs { int S, B; };

kernel void dec_embed_q6(
    constant EmbArgs     & args [[buffer(0)]],
    device const uchar4  * lm_q  [[buffer(1)]],
    device const ushort  * lm_hi [[buffer(2)]],
    device const half    * lm_d  [[buffer(3)]],
    device const float4  * d_pe  [[buffer(4)]],
    device const int     * toks  [[buffer(5)]],
    device const int     * poss  [[buffer(6)]],
    device float4        * X     [[buffer(7)]],
    uint2 gid [[thread_position_in_grid]])
{
    const int g8  = (int)gid.x;
    const int b   = (int)gid.y;
    const int K8  = args.S / 8;
    const int K32 = args.S / 32;
    const int S4  = args.S / 4;
    if (g8 >= K8 || b >= args.B) return;

    const int tok = toks[b];
    const int pos = poss[b];
    const int blk = g8 >> 2;
    const float sc = float(lm_d[(uint64_t)tok * K32 + blk]);
    const uchar4 lo = lm_q[(uint64_t)tok * K8 + g8];
    const ushort hi = lm_hi[(uint64_t)tok * K8 + g8];
    const uchar4 h0 = uchar4((hi >> 0) & 3, (hi >> 2) & 3, (hi >> 4) & 3, (hi >> 6) & 3);
    const uchar4 h1 = uchar4((hi >> 8) & 3, (hi >> 10) & 3, (hi >> 12) & 3, (hi >> 14) & 3);
    const float4 v0 = (float4((lo & 0x0Fu) | (h0 << 4)) - 32.0f) * sc;
    const float4 v1 = (float4((lo >> 4)    | (h1 << 4)) - 32.0f) * sc;

    const int c4 = g8 * 2;
    X[(uint64_t)b * S4 + c4 + 0] = v0 + d_pe[(uint64_t)pos * S4 + c4 + 0];
    X[(uint64_t)b * S4 + c4 + 1] = v1 + d_pe[(uint64_t)pos * S4 + c4 + 1];
}

// ============================================================================
// 2. LayerNorm F32 -> F16
// ============================================================================
struct LnDecArgs { int D, B, use_idx; float eps; };

kernel void dec_layernorm_f16(
    constant LnDecArgs & args [[buffer(0)]],
    device const float * X    [[buffer(1)]],
    device const float * W    [[buffer(2)]],
    device const float * Bias [[buffer(3)]],
    device const int   * Idx  [[buffer(4)]],
    device half        * Y    [[buffer(5)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 8, NT = 32 * NSG;
    const int out_b = (int)tgpig;
    if (out_b >= args.B) return;
    const int src_b = args.use_idx ? Idx[out_b] : out_b;
    const int D4 = args.D / 4;

    device const float4 * x4 = (device const float4 *)(X + (uint64_t)src_b * args.D);
    device const float4 * w4 = (device const float4 *)W;
    device const float4 * b4 = (device const float4 *)Bias;
    device half4        * y4 = (device half4 *)(Y + (uint64_t)out_b * args.D);

    threadgroup float smem[NSG];
    threadgroup float s_mean, s_inv;

    float sum = 0.0f;
    for (int i = tiitg; i < D4; i += NT) {
        float4 v = x4[i];
        sum += (v.x + v.y) + (v.z + v.w);
    }
    sum = simd_sum(sum);
    if (tiisg == 0) smem[sgitg] = sum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sgitg == 0) {
        float s = simd_sum(tiisg < NSG ? smem[tiisg] : 0.0f);
        if (tiisg == 0) s_mean = s / (float)args.D;
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = s_mean;

    float var = 0.0f;
    for (int i = tiitg; i < D4; i += NT) {
        float4 d = x4[i] - mean;
        var += dot(d, d);
    }
    var = simd_sum(var);
    if (tiisg == 0) smem[sgitg] = var;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sgitg == 0) {
        float s = simd_sum(tiisg < NSG ? smem[tiisg] : 0.0f);
        if (tiisg == 0) s_inv = rsqrt(s / (float)args.D + args.eps);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = s_inv;

    for (int i = tiitg; i < D4; i += NT) {
        y4[i] = half4((x4[i] - mean) * inv * w4[i] + b4[i]);
    }
}

// Fast 1-simdgroup register LayerNorm for D == 1280 (zero barriers, zero smem, single pass read)
kernel void dec_layernorm_f16_1280(
    constant LnDecArgs & args [[buffer(0)]],
    device const float * X    [[buffer(1)]],
    device const float * W    [[buffer(2)]],
    device const float * Bias [[buffer(3)]],
    device const int   * Idx  [[buffer(4)]],
    device half        * Y    [[buffer(5)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]])
{
    const int out_b = (int)tgpig;
    if (out_b >= args.B) return;
    const int src_b = args.use_idx ? Idx[out_b] : out_b;

    device const float4 * x4 = (device const float4 *)(X + (uint64_t)src_b * 1280);
    device const float4 * w4 = (device const float4 *)W;
    device const float4 * b4 = (device const float4 *)Bias;
    device half4        * y4 = (device half4 *)(Y + (uint64_t)out_b * 1280);

    float4 v[10];
    float sum = 0.0f;
    #pragma unroll
    for (int k = 0; k < 10; ++k) {
        float4 x = x4[k * 32 + tiisg];
        v[k] = x;
        sum += (x.x + x.y) + (x.z + x.w);
    }
    const float mean = simd_sum(sum) * (1.0f / 1280.0f);

    float var = 0.0f;
    #pragma unroll
    for (int k = 0; k < 10; ++k) {
        float4 d = v[k] - mean;
        v[k] = d;
        var += dot(d, d);
    }
    const float inv = rsqrt(simd_sum(var) * (1.0f / 1280.0f) + args.eps);

    #pragma unroll
    for (int k = 0; k < 10; ++k) {
        const int idx = k * 32 + tiisg;
        y4[idx] = half4(v[k] * inv * w4[idx] + b4[idx]);
    }
}

// ============================================================================
// 3. Transpose ggml kv_cross [n_layer, n_ctx_pad, n_state] -> head-contiguous
// ============================================================================
struct XposeCrossArgs { int n_layer, n_head, n_ctx, n_ctx_pad; };

kernel void dec_xpose_cross_f16(
    constant XposeCrossArgs & args [[buffer(0)]],
    device const half4 * Src [[buffer(1)]],
    device half4       * Dst [[buffer(2)]],
    uint3 gid [[thread_position_in_grid]])
{
    const int d4 = (int)gid.x;
    const int t  = (int)gid.y;
    const int lh = (int)gid.z;
    if (d4 >= 16 || t >= args.n_ctx || lh >= args.n_layer * args.n_head) return;
    const int il = lh / args.n_head;
    const int h  = lh % args.n_head;
    const int S4 = args.n_head * 16;
    const uint64_t src_idx = ((uint64_t)il * args.n_ctx_pad + t) * S4 + h * 16 + d4;
    const uint64_t dst_idx = (((uint64_t)il * args.n_head + h) * args.n_ctx_pad + t) * 16 + d4;
    Dst[dst_idx] = Src[src_idx];
}

// ============================================================================
// 4. High-Bandwidth half4 SIMD Batched Q6_0 MatVec (2x Apple Silicon FP16 ALU)
// ============================================================================
struct MvDecArgs {
    int M, K, B, has_bias;
    int S, kv_slot_base;
};

template<int B_MAX, int EPILOGUE>
kernel void dec_mv_q6(
    constant MvDecArgs & args [[buffer(0)]],
    device const uchar4 * Wq   [[buffer(1)]],
    device const ushort * Whi  [[buffer(2)]],
    device const half   * Wd   [[buffer(3)]],
    device const float  * Bias [[buffer(4)]],
    device const half4  * X    [[buffer(5)]],
    device char         * Dst0 [[buffer(6)]],
    device half         * DstK [[buffer(7)]],
    device half         * DstV [[buffer(8)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 4;
    constexpr int NR  = 2;
    const int row0 = (int)(tgpig * NSG + sgitg) * NR;
    const int K4  = args.K / 4;
    const int K8  = args.K / 8;
    const int K32 = args.K / 32;
    const int B   = args.B;

    float acc[NR][B_MAX];
    #pragma unroll
    for (int r = 0; r < NR; ++r)
        #pragma unroll
        for (int b = 0; b < B_MAX; ++b) acc[r][b] = 0.0f;

    const int lane4 = tiisg & 3;
    const int blk0  = tiisg >> 2;

    for (int blk = blk0; blk < K32; blk += 8) {
        const int k4 = blk * 8 + lane4 * 2;
        const int k8 = blk * 4 + lane4;
        half4 x0[B_MAX], x1[B_MAX];
        #pragma unroll
        for (int b = 0; b < B_MAX; ++b) {
            if (b < B) {
                x0[b] = X[(uint64_t)b * K4 + k4];
                x1[b] = X[(uint64_t)b * K4 + k4 + 1];
            }
        }

        #pragma unroll
        for (int r = 0; r < NR; ++r) {
            const int row = row0 + r;
            if (row < args.M) {
                const half   sc = Wd[(uint64_t)row * K32 + blk];
                const uchar4 lo = Wq[(uint64_t)row * K8 + k8];
                const ushort hi = Whi[(uint64_t)row * K8 + k8];
                const uchar4 h0 = uchar4((hi >> 0) & 3, (hi >> 2) & 3, (hi >> 4) & 3, (hi >> 6) & 3);
                const uchar4 h1 = uchar4((hi >> 8) & 3, (hi >> 10) & 3, (hi >> 12) & 3, (hi >> 14) & 3);
                const half4  w0 = (half4((lo & 0x0Fu) | (h0 << 4)) - half(32.0h)) * sc;
                const half4  w1 = (half4((lo >> 4)    | (h1 << 4)) - half(32.0h)) * sc;
                #pragma unroll
                for (int b = 0; b < B_MAX; ++b) {
                    if (b < B) acc[r][b] += float(dot(w0, x0[b]) + dot(w1, x1[b]));
                }
            }
        }
    }

    #pragma unroll
    for (int r = 0; r < NR; ++r) {
        const int row = row0 + r;
        if (row < args.M) {
            const float bias = args.has_bias ? Bias[row] : 0.0f;
            #pragma unroll
            for (int b = 0; b < B_MAX; ++b) {
                if (b < B) {
                    float s = simd_sum(acc[r][b]);
                    if (tiisg == 0) {
                        if (EPILOGUE == 0) {
                            ((device float *)Dst0)[(uint64_t)b * args.M + row] = s + bias;
                        } else if (EPILOGUE == 1) {
                            ((device half *)Dst0)[(uint64_t)b * args.M + row] = (half)fast_gelu(s + bias);
                        } else if (EPILOGUE == 2) {
                            ((device float *)Dst0)[(uint64_t)b * args.M + row] += s + bias;
                        } else {
                            const int S = args.S;
                            if (row < S) {
                                ((device float *)Dst0)[(uint64_t)b * S + row] = s + bias;
                            } else if (row < 2 * S) {
                                DstK[(uint64_t)(args.kv_slot_base + b) * S + (row - S)] = (half)s;
                            } else {
                                DstV[(uint64_t)(args.kv_slot_base + b) * S + (row - 2 * S)] = (half)(s + bias);
                            }
                        }
                    }
                }
            }
        }
    }
}

// ============================================================================
// 5. Causal Self-Attention (1-simdgroup fast path for n_kv <= 96 + 4-sg path)
// ============================================================================
struct SelfAttnArgs { int n_head, n_kv, B; };

kernel void dec_self_attn(
    constant SelfAttnArgs & args [[buffer(0)]],
    device const float2   * Q [[buffer(1)]],
    device const half2    * K [[buffer(2)]],
    device const half2    * V [[buffer(3)]],
    device const int      * q_pos_buf [[buffer(4)]],
    device const int      * q_seq_buf [[buffer(5)]],
    device const int      * cell_pos  [[buffer(6)]],
    device const uint     * cell_mask [[buffer(7)]],
    device half2          * Out [[buffer(8)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 4;
    constexpr float LOG2E = 1.4426950408889634f;
    const int h = (int)tgpig.x;
    const int b = (int)tgpig.y;
    if (h >= args.n_head || b >= args.B) return;

    const int qpos = q_pos_buf[b];
    const uint seq_bit = 1u << (uint)q_seq_buf[b];
    const int S2 = args.n_head * 32;

    const float2 q_reg = Q[((uint64_t)b * args.n_head + h) * 32 + tiisg] * LOG2E;
    float2 o_reg = float2(0.0f);
    float  m_reg = -1e30f;
    float  s_reg = 0.0f;

    for (int t = sgitg; t < args.n_kv; t += NSG) {
        if ((cell_mask[t] & seq_bit) != 0u && cell_pos[t] <= qpos) {
            const uint64_t off = (uint64_t)t * S2 + h * 32 + tiisg;
            const float2 kv = float2(K[off]);
            const float2 vv = float2(V[off]);
            const float sc = simd_sum(dot(q_reg, kv));
            const float mn = max(m_reg, sc);
            const float old_scale = fast::exp2(m_reg - mn);
            const float p = fast::exp2(sc - mn);
            o_reg = o_reg * old_scale + vv * p;
            s_reg = s_reg * old_scale + p;
            m_reg = mn;
        }
    }

    threadgroup float  sm_m[NSG];
    threadgroup float  sm_s[NSG];
    threadgroup float2 sm_o[NSG][32];
    if (tiisg == 0) { sm_m[sgitg] = m_reg; sm_s[sgitg] = s_reg; }
    sm_o[sgitg][tiisg] = o_reg;
    threadgroup_barrier(mem_flags::mem_threadgroup);

    if (sgitg == 0) {
        float mg = max(max(sm_m[0], sm_m[1]), max(sm_m[2], sm_m[3]));
        float sg = 0.0f;
        float2 og = float2(0.0f);
        #pragma unroll
        for (int g = 0; g < NSG; ++g) {
            if (sm_s[g] > 0.0f) {
                float w = fast::exp2(sm_m[g] - mg);
                sg += sm_s[g] * w;
                og += sm_o[g][tiisg] * w;
            }
        }
        float inv = (sg > 0.0f) ? (1.0f / sg) : 0.0f;
        Out[((uint64_t)b * args.n_head + h) * 32 + tiisg] = half2(og * inv);
    }
}

kernel void dec_self_attn_s1(
    constant SelfAttnArgs & args [[buffer(0)]],
    device const float2   * Q [[buffer(1)]],
    device const half2    * K [[buffer(2)]],
    device const half2    * V [[buffer(3)]],
    device const int      * q_pos_buf [[buffer(4)]],
    device const int      * q_seq_buf [[buffer(5)]],
    device const int      * cell_pos  [[buffer(6)]],
    device const uint     * cell_mask [[buffer(7)]],
    device half2          * Out [[buffer(8)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]])
{
    constexpr float LOG2E = 1.4426950408889634f;
    const int h = (int)tgpig.x;
    const int b = (int)tgpig.y;
    if (h >= args.n_head || b >= args.B) return;

    const int qpos = q_pos_buf[b];
    const uint seq_bit = 1u << (uint)q_seq_buf[b];
    const int S2 = args.n_head * 32;

    const float2 q_reg = Q[((uint64_t)b * args.n_head + h) * 32 + tiisg] * LOG2E;
    float2 o_reg = float2(0.0f);
    float  m_reg = -1e30f;
    float  s_reg = 0.0f;

    for (int t = 0; t < args.n_kv; ++t) {
        if ((cell_mask[t] & seq_bit) != 0u && cell_pos[t] <= qpos) {
            const uint64_t off = (uint64_t)t * S2 + h * 32 + tiisg;
            const float2 kv = float2(K[off]);
            const float2 vv = float2(V[off]);
            const float sc = simd_sum(dot(q_reg, kv));
            const float mn = max(m_reg, sc);
            const float old_scale = fast::exp2(m_reg - mn);
            const float p = fast::exp2(sc - mn);
            o_reg = o_reg * old_scale + vv * p;
            s_reg = s_reg * old_scale + p;
            m_reg = mn;
        }
    }
    const float inv = (s_reg > 0.0f) ? (1.0f / s_reg) : 0.0f;
    Out[((uint64_t)b * args.n_head + h) * 32 + tiisg] = half2(o_reg * inv);
}

// ============================================================================
// 6. Shared-KV Multi-Beam Cross-Attention (Part + Reduce)
// ============================================================================
struct CrossDecArgs { int n_head, n_ctx, n_ctx_pad, B, n_splits; };

template<int B_MAX>
kernel void dec_cross_attn_part(
    constant CrossDecArgs & args [[buffer(0)]],
    device const float2 * Q [[buffer(1)]],
    device const half2  * K [[buffer(2)]],
    device const half2  * V [[buffer(3)]],
    device float2 * PartO [[buffer(4)]],
    device float  * PartM [[buffer(5)]],
    device float  * PartS [[buffer(6)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 4;
    const int h  = (int)tgpig.x;
    const int sp = (int)tgpig.y;
    const int B  = args.B;
    const int chunk = (args.n_ctx + args.n_splits - 1) / args.n_splits;
    const int t0 = sp * chunk;
    const int t1 = min(args.n_ctx, t0 + chunk);

    constexpr float LOG2E = 1.4426950408889634f;
    float2 q_reg[B_MAX];
    float2 o_reg[B_MAX];
    float  m_reg[B_MAX];
    float  s_reg[B_MAX];
    #pragma unroll
    for (int b = 0; b < B_MAX; ++b) {
        q_reg[b] = (b < B) ? (Q[((uint64_t)b * args.n_head + h) * 32 + tiisg] * LOG2E) : float2(0.0f);
        o_reg[b] = float2(0.0f);
        m_reg[b] = -1e30f;
        s_reg[b] = 0.0f;
    }

    device const half2 * k_head = K + (uint64_t)h * args.n_ctx_pad * 32;
    device const half2 * v_head = V + (uint64_t)h * args.n_ctx_pad * 32;

    for (int t = t0 + sgitg; t < t1; t += NSG) {
        const float2 kv = float2(k_head[(uint64_t)t * 32 + tiisg]);
        const float2 vv = float2(v_head[(uint64_t)t * 32 + tiisg]);
        #pragma unroll
        for (int b = 0; b < B_MAX; ++b) {
            if (b < B) {
                float sc = simd_sum(dot(q_reg[b], kv));
                float mn = max(m_reg[b], sc);
                float old_scale = fast::exp2(m_reg[b] - mn);
                float p = fast::exp2(sc - mn);
                o_reg[b] = o_reg[b] * old_scale + vv * p;
                s_reg[b] = s_reg[b] * old_scale + p;
                m_reg[b] = mn;
            }
        }
    }

    threadgroup float  sm_m[NSG][B_MAX];
    threadgroup float  sm_s[NSG][B_MAX];
    threadgroup float2 sm_o[NSG][B_MAX][32];
    #pragma unroll
    for (int b = 0; b < B_MAX; ++b) {
        if (tiisg == 0) { sm_m[sgitg][b] = m_reg[b]; sm_s[sgitg][b] = s_reg[b]; }
        sm_o[sgitg][b][tiisg] = o_reg[b];
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    if (sgitg == 0) {
        #pragma unroll
        for (int b = 0; b < B_MAX; ++b) {
            if (b < B) {
                float mg = max(max(sm_m[0][b], sm_m[1][b]), max(sm_m[2][b], sm_m[3][b]));
                float sg = 0.0f;
                float2 og = float2(0.0f);
                #pragma unroll
                for (int g = 0; g < NSG; ++g) {
                    if (sm_s[g][b] > 0.0f) {
                        float w = fast::exp2(sm_m[g][b] - mg);
                        sg += sm_s[g][b] * w;
                        og += sm_o[g][b][tiisg] * w;
                    }
                }
                const uint64_t idx = ((uint64_t)h * args.n_splits + sp) * B + b;
                if (tiisg == 0) { PartM[idx] = mg; PartS[idx] = sg; }
                PartO[idx * 32 + tiisg] = og;
            }
        }
    }
}

kernel void dec_cross_attn_reduce(
    constant CrossDecArgs & args [[buffer(0)]],
    device const float2 * PartO [[buffer(1)]],
    device const float  * PartM [[buffer(2)]],
    device const float  * PartS [[buffer(3)]],
    device half2        * Out   [[buffer(4)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]])
{
    const int h = (int)tgpig.x;
    const int b = (int)tgpig.y;
    if (h >= args.n_head || b >= args.B) return;

    float mg = -1e30f;
    for (int sp = 0; sp < args.n_splits; ++sp) {
        const uint64_t idx = ((uint64_t)h * args.n_splits + sp) * args.B + b;
        mg = max(mg, PartM[idx]);
    }
    float sg = 0.0f;
    float2 og = float2(0.0f);
    for (int sp = 0; sp < args.n_splits; ++sp) {
        const uint64_t idx = ((uint64_t)h * args.n_splits + sp) * args.B + b;
        if (PartS[idx] > 0.0f) {
            float w = fast::exp2(PartM[idx] - mg);
            sg += PartS[idx] * w;
            og += PartO[idx * 32 + tiisg] * w;
        }
    }
    float inv = (sg > 0.0f) ? (1.0f / sg) : 0.0f;
    Out[((uint64_t)b * args.n_head + h) * 32 + tiisg] = half2(og * inv);
}

// ============================================================================
// 7. Single-Pass Split-V GPU Fused Suppress + Online LogSumExp + Exact Top-K
// ============================================================================
struct BeamFilterGpu {
    uchar suppress_blank;
    uchar no_timestamps;
    uchar force_eot;
    uchar suppress_ts;
    uchar suppress_text;
    uchar suppress_solm;
    uchar suppress_nst;
    uchar _pad;
    int   ts_min_id;
    int   ts_max_id;
};

struct TopKPartGpu {
    float m_all;
    float s_all;
    float m_text;
    float m_ts;
    float s_ts;
    int   best_ts_id;
    int   _pad0, _pad1;
    float all_v[8];
    int   all_i[8];
    float ts_v[8];
    int   ts_i[8];
};

struct TopKOutGpu {
    float logsumexp;
    float pt;
    float ptsum;
    int   best_ts_id;
    int   count;
    int   _pad0, _pad1, _pad2;
    int   top_id[8];
    float top_logit[8];
    float top_logprob[8];
    float top_prob[8];
};

struct TopKArgs {
    int n_vocab, n_rows, top_k, n_splits;
    int token_eot, token_solm, token_beg, token_space;
};

inline bool is_suppressed(int i, uchar smask, constant TopKArgs & a, BeamFilterGpu f) {
    if (smask & 1) return true;
    if (f.suppress_nst && (smask & 2)) return true;
    if (f.suppress_blank && (i == a.token_eot || i == a.token_space)) return true;
    if (f.suppress_solm && i == a.token_solm) return true;
    if ((f.no_timestamps || f.suppress_ts) && i >= a.token_beg) return true;
    if ((f.force_eot || f.suppress_text) && i < a.token_eot) return true;
    if (i >= a.token_beg && (i < f.ts_min_id || i > f.ts_max_id)) return true;
    return false;
}

inline void insert_topk(thread float * lv, thread int * li, int K, float v, int i) {
    if (v < lv[K - 1] || (v == lv[K - 1] && i >= li[K - 1])) return;
    int pos = K - 1;
    while (pos > 0 && (v > lv[pos - 1] || (v == lv[pos - 1] && i < li[pos - 1]))) {
        lv[pos] = lv[pos - 1];
        li[pos] = li[pos - 1];
        pos--;
    }
    lv[pos] = v;
    li[pos] = i;
}

kernel void dec_topk_part(
    constant TopKArgs          & args        [[buffer(0)]],
    device const float         * Logits      [[buffer(1)]],
    device const uchar         * StaticMask  [[buffer(2)]],
    device const BeamFilterGpu * Filters     [[buffer(3)]],
    device TopKPartGpu         * Parts       [[buffer(4)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 4, NT = 32 * NSG;
    const int sp  = (int)tgpig.x;
    const int row = (int)tgpig.y;
    if (sp >= args.n_splits || row >= args.n_rows) return;

    const int V = args.n_vocab;
    const int tbeg = args.token_beg;
    const int K = min(args.top_k, 8);
    const int chunk = (V + args.n_splits - 1) / args.n_splits;
    const int i0 = sp * chunk;
    const int i1 = min(V, i0 + chunk);

    device const float * L = Logits + (uint64_t)row * V;
    const BeamFilterGpu flt = Filters[row];

    float m_all = -INFINITY, s_all = 0.0f;
    float m_text = -INFINITY;
    float m_ts = -INFINITY, s_ts = 0.0f;
    int   best_ts = tbeg;

    float av[8], tv[8];
    int   ai[8], ti[8];
    #pragma unroll
    for (int k = 0; k < 8; ++k) {
        av[k] = -INFINITY; ai[k] = 0x7fffffff;
        tv[k] = -INFINITY; ti[k] = 0x7fffffff;
    }

    for (int i = i0 + tiitg; i < i1; i += NT) {
        float v = L[i];
        if (isnan(v) || is_suppressed(i, StaticMask[i], args, flt)) continue;
        if (v > -INFINITY) {
            if (v > m_all) {
                s_all = (m_all > -INFINITY) ? (s_all * exp(m_all - v) + 1.0f) : 1.0f;
                m_all = v;
            } else {
                s_all += exp(v - m_all);
            }
            insert_topk(av, ai, K, v, i);
            if (i < tbeg) {
                if (v > m_text) m_text = v;
            } else {
                if (v > m_ts) {
                    s_ts = (m_ts > -INFINITY) ? (s_ts * exp(m_ts - v) + 1.0f) : 1.0f;
                    m_ts = v;
                    best_ts = i;
                } else {
                    if (v == m_ts && i < best_ts) best_ts = i;
                    s_ts += exp(v - m_ts);
                }
                insert_topk(tv, ti, K, v, i);
            }
        }
    }

    threadgroup float sm_ma[NSG], sm_sa[NSG], sm_mx[NSG], sm_mt[NSG], sm_st[NSG];
    threadgroup int   sm_bt[NSG];
    threadgroup float sg_av[NSG][8], sg_tv[NSG][8];
    threadgroup int   sg_ai[NSG][8], sg_ti[NSG][8];

    float g_ma = simd_max(m_all);
    float g_sa = simd_sum((m_all > -INFINITY) ? (s_all * exp(m_all - g_ma)) : 0.0f);
    float g_mx = simd_max(m_text);
    float g_mt = simd_max(m_ts);
    float g_st = simd_sum((m_ts > -INFINITY) ? (s_ts * exp(m_ts - g_mt)) : 0.0f);
    int   g_bt = simd_min((m_ts == g_mt && g_mt > -INFINITY) ? best_ts : 0x7fffffff);

    if (tiisg == 0) {
        sm_ma[sgitg] = g_ma; sm_sa[sgitg] = g_sa;
        sm_mx[sgitg] = g_mx;
        sm_mt[sgitg] = g_mt; sm_st[sgitg] = g_st; sm_bt[sgitg] = g_bt;
    }

    int cur = 0;
    for (int r = 0; r < K; ++r) {
        float cv = (cur < K) ? av[cur] : -INFINITY;
        int   ci = (cur < K) ? ai[cur] : 0x7fffffff;
        float mx = simd_max(cv);
        int   wi = simd_min((cv == mx) ? ci : 0x7fffffff);
        if (tiisg == 0) { sg_av[sgitg][r] = mx; sg_ai[sgitg][r] = wi; }
        if (cv == mx && ci == wi) cur++;
    }
    if (i1 > tbeg && !flt.no_timestamps && !flt.suppress_ts) {
        int cur_t = 0;
        for (int r = 0; r < K; ++r) {
            float cv = (cur_t < K) ? tv[cur_t] : -INFINITY;
            int   ci = (cur_t < K) ? ti[cur_t] : 0x7fffffff;
            float mx = simd_max(cv);
            int   wi = simd_min((cv == mx) ? ci : 0x7fffffff);
            if (tiisg == 0) { sg_tv[sgitg][r] = mx; sg_ti[sgitg][r] = wi; }
            if (cv == mx && ci == wi) cur_t++;
        }
    } else if (tiisg == 0) {
        for (int r = 0; r < K; ++r) { sg_tv[sgitg][r] = -INFINITY; sg_ti[sgitg][r] = 0x7fffffff; }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    if (tiitg == 0) {
        device TopKPartGpu & P = Parts[row * args.n_splits + sp];
        float ma = max(max(sm_ma[0], sm_ma[1]), max(sm_ma[2], sm_ma[3]));
        float sa = 0.0f;
        float mx = max(max(sm_mx[0], sm_mx[1]), max(sm_mx[2], sm_mx[3]));
        float mt = max(max(sm_mt[0], sm_mt[1]), max(sm_mt[2], sm_mt[3]));
        float st = 0.0f;
        int   bt = 0x7fffffff;
        for (int g = 0; g < NSG; ++g) {
            if (sm_ma[g] > -INFINITY) sa += sm_sa[g] * exp(sm_ma[g] - ma);
            if (sm_mt[g] > -INFINITY) {
                st += sm_st[g] * exp(sm_mt[g] - mt);
                if (sm_mt[g] == mt && sm_bt[g] < bt) bt = sm_bt[g];
            }
        }
        P.m_all = ma; P.s_all = sa; P.m_text = mx;
        P.m_ts = mt;  P.s_ts = st;  P.best_ts_id = bt;

        int pa[NSG] = {0, 0, 0, 0};
        int pt[NSG] = {0, 0, 0, 0};
        for (int r = 0; r < K; ++r) {
            float bv = -INFINITY; int bi = 0x7fffffff; int bg = -1;
            for (int g = 0; g < NSG; ++g) {
                if (pa[g] < K) {
                    float v = sg_av[g][pa[g]]; int i = sg_ai[g][pa[g]];
                    if (bg < 0 || v > bv || (v == bv && i < bi)) { bv = v; bi = i; bg = g; }
                }
            }
            if (bg >= 0) pa[bg]++;
            P.all_v[r] = bv; P.all_i[r] = bi;

            float btv = -INFINITY; int bti = 0x7fffffff; int btg = -1;
            for (int g = 0; g < NSG; ++g) {
                if (pt[g] < K) {
                    float v = sg_tv[g][pt[g]]; int i = sg_ti[g][pt[g]];
                    if (btg < 0 || v > btv || (v == btv && i < bti)) { btv = v; bti = i; btg = g; }
                }
            }
            if (btg >= 0) pt[btg]++;
            P.ts_v[r] = btv; P.ts_i[r] = bti;
        }
    }
}

kernel void dec_topk_reduce(
    constant TopKArgs         & args  [[buffer(0)]],
    device const TopKPartGpu  * Parts [[buffer(1)]],
    device TopKOutGpu         * Out   [[buffer(2)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]])
{
    const int row = (int)tgpig;
    if (row >= args.n_rows || tiisg != 0) return;

    const int S = args.n_splits;
    const int K = min(args.top_k, 8);
    device const TopKPartGpu * P = Parts + row * S;

    float ma = -INFINITY, mx = -INFINITY, mt = -INFINITY;
    for (int s = 0; s < S; ++s) {
        if (P[s].m_all  > ma) ma = P[s].m_all;
        if (P[s].m_text > mx) mx = P[s].m_text;
        if (P[s].m_ts   > mt) mt = P[s].m_ts;
    }
    float sa = 0.0f, st = 0.0f;
    int   bt = 0x7fffffff;
    for (int s = 0; s < S; ++s) {
        if (P[s].m_all > -INFINITY) sa += P[s].s_all * exp(P[s].m_all - ma);
        if (P[s].m_ts  > -INFINITY) {
            st += P[s].s_ts * exp(P[s].m_ts - mt);
            if (P[s].m_ts == mt && P[s].best_ts_id < bt) bt = P[s].best_ts_id;
        }
    }
    const float lse = (ma > -INFINITY && sa > 0.0f) ? (log(sa) + ma) : 0.0f;
    const float ts_lp = (mt > -INFINITY && st > 0.0f) ? (log(st) + mt - lse) : -INFINITY;
    const float tx_lp = (mx > -INFINITY) ? (mx - lse) : -INFINITY;
    const bool mask_text = (ts_lp > tx_lp);

    const float max_ts_p = (mt > -INFINITY) ? exp(mt - lse) : 0.0f;
    const float sum_ts_p = (mt > -INFINITY) ? (st * max_ts_p) : 0.0f;
    Out[row].logsumexp  = lse;
    Out[row].pt         = max_ts_p / (sum_ts_p + 1e-10f);
    Out[row].ptsum      = sum_ts_p;
    Out[row].best_ts_id = (bt == 0x7fffffff) ? args.token_beg : bt;
    Out[row].count      = K;

    int ptr[16];
    for (int s = 0; s < S; ++s) ptr[s] = 0;
    for (int r = 0; r < K; ++r) {
        float bv = -INFINITY; int bi = 0x7fffffff; int bs = -1;
        for (int s = 0; s < S; ++s) {
            if (ptr[s] < K) {
                float v = mask_text ? P[s].ts_v[ptr[s]] : P[s].all_v[ptr[s]];
                int   i = mask_text ? P[s].ts_i[ptr[s]] : P[s].all_i[ptr[s]];
                if (bs < 0 || v > bv || (v == bv && i < bi)) { bv = v; bi = i; bs = s; }
            }
        }
        if (bs >= 0) ptr[bs]++;
        if (bi == 0x7fffffff) bi = 0;
        float lp = (bv > -INFINITY) ? (bv - lse) : -INFINITY;
        float pr = (bv > -INFINITY) ? exp(lp) : 0.0f;
        Out[row].top_id[r]      = bi;
        Out[row].top_logit[r]   = bv;
        Out[row].top_logprob[r] = lp;
        Out[row].top_prob[r]    = pr;
    }
}

struct NospArgs { int n_vocab, token_nosp; };

kernel void dec_nosp_prob(
    constant NospArgs   & args   [[buffer(0)]],
    device const float  * Logits [[buffer(1)]],
    device float        * Out    [[buffer(2)]],
    ushort tiitg [[thread_index_in_threadgroup]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 4, NT = 32 * NSG;
    const int V = args.n_vocab;
    float m = -INFINITY, s = 0.0f;
    for (int i = tiitg; i < V; i += NT) {
        float v = Logits[i];
        if (v > -INFINITY) {
            if (v > m) {
                s = (m > -INFINITY) ? (s * exp(m - v) + 1.0f) : 1.0f;
                m = v;
            } else {
                s += exp(v - m);
            }
        }
    }
    float gm = simd_max(m);
    float gs = simd_sum((m > -INFINITY) ? (s * exp(m - gm)) : 0.0f);
    threadgroup float sm_m[NSG], sm_s[NSG];
    if (tiisg == 0) { sm_m[sgitg] = gm; sm_s[sgitg] = gs; }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (tiitg == 0) {
        float ma = max(max(sm_m[0], sm_m[1]), max(sm_m[2], sm_m[3]));
        float sa = 0.0f;
        for (int g = 0; g < NSG; ++g) {
            if (sm_m[g] > -INFINITY) sa += sm_s[g] * exp(sm_m[g] - ma);
        }
        float lse = (ma > -INFINITY && sa > 0.0f) ? (log(sa) + ma) : 0.0f;
        float lv = (args.token_nosp >= 0 && args.token_nosp < V) ? Logits[args.token_nosp] : -INFINITY;
        Out[0] = (lv > -INFINITY && ma > -INFINITY && sa > 0.0f) ? exp(lv - lse) : 0.0f;
    }
}

#define INST_MV_Q6(BM, EP, NAME) \
    template [[host_name(NAME)]] kernel void dec_mv_q6<BM, EP>( \
        constant MvDecArgs &, device const uchar4 *, device const ushort *, device const half *, \
        device const float *, device const half4 *, device char *, device half *, device half *, \
        uint, ushort, ushort)

INST_MV_Q6(1, 0, "dec_mv_q6_b1_e0");
INST_MV_Q6(1, 1, "dec_mv_q6_b1_e1");
INST_MV_Q6(1, 2, "dec_mv_q6_b1_e2");
INST_MV_Q6(1, 3, "dec_mv_q6_b1_e3");
INST_MV_Q6(5, 0, "dec_mv_q6_b5_e0");
INST_MV_Q6(5, 1, "dec_mv_q6_b5_e1");
INST_MV_Q6(5, 2, "dec_mv_q6_b5_e2");
INST_MV_Q6(5, 3, "dec_mv_q6_b5_e3");
INST_MV_Q6(8, 0, "dec_mv_q6_b8_e0");
INST_MV_Q6(8, 1, "dec_mv_q6_b8_e1");
INST_MV_Q6(8, 2, "dec_mv_q6_b8_e2");
INST_MV_Q6(8, 3, "dec_mv_q6_b8_e3");

template [[host_name("dec_cross_part_b1")]] kernel void dec_cross_attn_part<1>(constant CrossDecArgs &, device const float2 *, device const half2 *, device const half2 *, device float2 *, device float *, device float *, uint2, ushort, ushort);
template [[host_name("dec_cross_part_b5")]] kernel void dec_cross_attn_part<5>(constant CrossDecArgs &, device const float2 *, device const half2 *, device const half2 *, device float2 *, device float *, device float *, uint2, ushort, ushort);
template [[host_name("dec_cross_part_b8")]] kernel void dec_cross_attn_part<8>(constant CrossDecArgs &, device const float2 *, device const half2 *, device const half2 *, device float2 *, device float *, device float *, uint2, ushort, ushort);
)";

static void read_tensor_f32_dec(const struct ggml_tensor * t, std::vector<float> & out) {
    const int64_t n = ggml_nelements(t);
    out.resize((size_t)n);
    if (t->type == GGML_TYPE_F32) {
        ggml_backend_tensor_get(t, out.data(), 0, (size_t)n * sizeof(float));
        return;
    }
    std::vector<uint8_t> raw(ggml_nbytes(t));
    ggml_backend_tensor_get(t, raw.data(), 0, raw.size());
    const auto * traits = ggml_get_type_traits(t->type);
    if (traits && traits->to_float) traits->to_float(raw.data(), out.data(), n);
    else std::fill(out.begin(), out.end(), 0.0f);
}

static bool q6_mat_valid(const Q6Mat & m) {
    return m.q != nil && m.hi != nil && m.d != nil;
}

static id<MTLBuffer> make_f32_buf_dec(id<MTLDevice> dev, const float * data, size_t n) {
    if (!data || n == 0) return nil;
    return [dev newBufferWithBytes:data length:n * sizeof(float) options:MTLResourceStorageModeShared];
}

static Q6Mat pack_q6_mat(id<MTLDevice> dev, const float * src, int M, int K, float scale_mul = 1.0f) {
    Q6Mat out;
    const int K32 = K / 32;
    const int K8  = K / 8;
    out.q  = [dev newBufferWithLength:(size_t)M * (size_t)(K / 2) options:MTLResourceStorageModeShared];
    out.hi = [dev newBufferWithLength:(size_t)M * (size_t)K8 * sizeof(uint16_t) options:MTLResourceStorageModeShared];
    out.d  = [dev newBufferWithLength:(size_t)M * (size_t)K32 * sizeof(__fp16) options:MTLResourceStorageModeShared];
    if (!out.q || !out.q.contents || !out.hi || !out.hi.contents || !out.d || !out.d.contents) {
        out.q = nil; out.hi = nil; out.d = nil;
        return out;
    }
    uint8_t  * qw  = (uint8_t  *)out.q.contents;
    uint16_t * qhi = (uint16_t *)out.hi.contents;
    __fp16   * wd  = (__fp16   *)out.d.contents;
    dispatch_apply((size_t)M, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^(size_t m) {
        const float * row = src + m * K;
        uint8_t  * qrow = qw  + m * (K / 2);
        uint16_t * hrow = qhi + m * K8;
        __fp16   * drow = wd  + m * K32;
        for (int b = 0; b < K32; ++b) {
            const float * blk = row + b * 32;
            float amax = 0.0f;
            for (int i = 0; i < 32; ++i) {
                float a = fabsf(blk[i] * scale_mul);
                if (a > amax) amax = a;
            }
            float d = amax / 31.0f;
            float inv = (d > 0.0f) ? (1.0f / d) : 0.0f;
            drow[b] = (__fp16)d;
            uint8_t  * qb = qrow + b * 16;
            uint16_t * hb = hrow + b * 4;
            for (int g = 0; g < 4; ++g) {
                uint16_t hbits = 0;
                for (int j = 0; j < 4; ++j) {
                    int q0 = (int)lrintf((blk[g * 8 + j]     * scale_mul) * inv) + 32;
                    int q1 = (int)lrintf((blk[g * 8 + 4 + j] * scale_mul) * inv) + 32;
                    q0 = q0 < 0 ? 0 : (q0 > 63 ? 63 : q0);
                    q1 = q1 < 0 ? 0 : (q1 > 63 ? 63 : q1);
                    qb[g * 4 + j] = (uint8_t)((q0 & 0xF) | ((q1 & 0xF) << 4));
                    hbits |= (uint16_t)(((q0 >> 4) & 3) << (2 * j));
                    hbits |= (uint16_t)(((q1 >> 4) & 3) << (8 + 2 * j));
                }
                hb[g] = hbits;
            }
        }
    });
    return out;
}

static Q6Mat pack_q6_mat_from_tensor(id<MTLDevice> dev, const struct ggml_tensor * t, int M, int K, float scale_mul = 1.0f) {
    if (!ggml_is_contiguous(t) || t->ne[0] != K || t->ne[1] != M) {
        std::vector<float> full;
        read_tensor_f32_dec(t, full);
        return pack_q6_mat(dev, full.data(), M, K, scale_mul);
    }
    Q6Mat out;
    const int K32 = K / 32;
    const int K8  = K / 8;
    out.q  = [dev newBufferWithLength:(size_t)M * (size_t)(K / 2) options:MTLResourceStorageModeShared];
    out.hi = [dev newBufferWithLength:(size_t)M * (size_t)K8 * sizeof(uint16_t) options:MTLResourceStorageModeShared];
    out.d  = [dev newBufferWithLength:(size_t)M * (size_t)K32 * sizeof(__fp16) options:MTLResourceStorageModeShared];
    if (!out.q || !out.q.contents || !out.hi || !out.hi.contents || !out.d || !out.d.contents) {
        out.q = nil; out.hi = nil; out.d = nil;
        return out;
    }
    uint8_t  * qw  = (uint8_t  *)out.q.contents;
    uint16_t * qhi = (uint16_t *)out.hi.contents;
    __fp16   * wd  = (__fp16   *)out.d.contents;

    const auto * traits = ggml_get_type_traits(t->type);
    const size_t row_bytes = t->nb[1];
    const int CHUNK = 2048;
    std::vector<uint8_t> raw;
    std::vector<float> f32((size_t)CHUNK * K);
    if (t->type != GGML_TYPE_F32) raw.resize((size_t)CHUNK * row_bytes);

    for (int m0 = 0; m0 < M; m0 += CHUNK) {
        const int rows = std::min(CHUNK, M - m0);
        if (t->type == GGML_TYPE_F32) {
            ggml_backend_tensor_get(t, f32.data(), (size_t)m0 * row_bytes, (size_t)rows * row_bytes);
        } else {
            ggml_backend_tensor_get(t, raw.data(), (size_t)m0 * row_bytes, (size_t)rows * row_bytes);
            if (traits && traits->to_float) traits->to_float(raw.data(), f32.data(), (int64_t)rows * K);
            else std::fill(f32.begin(), f32.begin() + (size_t)rows * K, 0.0f);
        }
        const float * f32_ptr = f32.data();
        dispatch_apply((size_t)rows, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^(size_t r) {
            const size_t m = (size_t)m0 + r;
            const float * row = f32_ptr + r * K;
            uint8_t  * qrow = qw  + m * (K / 2);
            uint16_t * hrow = qhi + m * K8;
            __fp16   * drow = wd  + m * K32;
            for (int b = 0; b < K32; ++b) {
                const float * blk = row + b * 32;
                float amax = 0.0f;
                for (int i = 0; i < 32; ++i) {
                    float a = fabsf(blk[i] * scale_mul);
                    if (a > amax) amax = a;
                }
                float d = amax / 31.0f;
                float inv = (d > 0.0f) ? (1.0f / d) : 0.0f;
                drow[b] = (__fp16)d;
                uint8_t  * qb = qrow + b * 16;
                uint16_t * hb = hrow + b * 4;
                for (int g = 0; g < 4; ++g) {
                    uint16_t hbits = 0;
                    for (int j = 0; j < 4; ++j) {
                        int q0 = (int)lrintf((blk[g * 8 + j]     * scale_mul) * inv) + 32;
                        int q1 = (int)lrintf((blk[g * 8 + 4 + j] * scale_mul) * inv) + 32;
                        q0 = q0 < 0 ? 0 : (q0 > 63 ? 63 : q0);
                        q1 = q1 < 0 ? 0 : (q1 > 63 ? 63 : q1);
                        qb[g * 4 + j] = (uint8_t)((q0 & 0xF) | ((q1 & 0xF) << 4));
                        hbits |= (uint16_t)(((q0 >> 4) & 3) << (2 * j));
                        hbits |= (uint16_t)(((q1 >> 4) & 3) << (8 + 2 * j));
                    }
                    hb[g] = hbits;
                }
            }
        });
    }
    return out;
}

static bool compile_pso_dec(id<MTLDevice> dev, id<MTLLibrary> lib, NSString * name, __strong id<MTLComputePipelineState> & out) {
    id<MTLFunction> fn = [lib newFunctionWithName:name];
    if (!fn) { fprintf(stderr, "whisper_metal_dec: missing shader %s\n", name.UTF8String); return false; }
    NSError * err = nil;
    out = [dev newComputePipelineStateWithFunction:fn error:&err];
    if (!out) { fprintf(stderr, "whisper_metal_dec: PSO failed for %s: %s\n", name.UTF8String, err.localizedDescription.UTF8String); return false; }
    return true;
}

} // namespace

struct whisper_metal_dec_weights {
    id<MTLDevice> dev = nil;
    id<MTLLibrary> lib = nil;

    id<MTLComputePipelineState> pso_embed = nil;
    id<MTLComputePipelineState> pso_ln = nil;
    id<MTLComputePipelineState> pso_ln_1280 = nil;
    id<MTLComputePipelineState> pso_xpose_cross = nil;
    id<MTLComputePipelineState> pso_self_attn = nil;
    id<MTLComputePipelineState> pso_self_attn_s1 = nil;
    id<MTLComputePipelineState> pso_cross_part[3] = {nil, nil, nil};
    id<MTLComputePipelineState> pso_cross_reduce = nil;
    id<MTLComputePipelineState> pso_topk_part = nil;
    id<MTLComputePipelineState> pso_topk_reduce = nil;
    id<MTLComputePipelineState> pso_nosp_prob = nil;
    id<MTLComputePipelineState> pso_mv[3][4];

    int n_vocab = 0, n_audio_ctx = 0, n_ctx_pad = 0, n_text_ctx = 0;
    int n_state = 0, n_head = 0, n_layer = 0;
    float eps = 1e-5f;
    int token_eot = 0, token_solm = 0, token_nosp = 0, token_beg = 0, token_space = 0;

    id<MTLBuffer> d_pe = nil;
    id<MTLBuffer> d_ln_w = nil, d_ln_b = nil;
    Q6Mat         lm_w;
    std::vector<DecLayerBufs> layers;
    id<MTLBuffer> buf_static_mask = nil;
};

struct whisper_metal_dec_context {
    const whisper_metal_dec_weights * w = nullptr;
    id<MTLCommandQueue> queue = nil;

    id<MTLBuffer> kv_cross_k = nil;
    id<MTLBuffer> kv_cross_v = nil;
    id<MTLBuffer> kv_cross_stage = nil;
    int cur_audio_ctx = 0;

    id<MTLBuffer> kv_self_k = nil;
    id<MTLBuffer> kv_self_v = nil;
    int kv_self_cap = 0;

    id<MTLBuffer> buf_toks = nil, buf_poss = nil, buf_seqs = nil, buf_lidx = nil;
    id<MTLBuffer> buf_cell_pos = nil, buf_cell_mask = nil;
    id<MTLBuffer> buf_x = nil, buf_xnorm = nil, buf_q = nil, buf_attn_out = nil, buf_ffn_mid = nil;
    id<MTLBuffer> buf_part_o = nil, buf_part_m = nil, buf_part_s = nil;
    id<MTLBuffer> buf_logits = nil;
    id<MTLBuffer> buf_filters = nil, buf_topk_parts = nil, buf_topk_out = nil, buf_nosp_out = nil;
    id<MTLBuffer> buf_dummy = nil;
};

static bool ensure_kv_self(whisper_metal_dec_context * ctx, int kv_cap) {
    if (ctx->kv_self_cap >= kv_cap && ctx->kv_self_k && ctx->kv_self_v) return true;
    const whisper_metal_dec_weights * w = ctx->w;
    const size_t bytes = (size_t)w->n_layer * (size_t)kv_cap * (size_t)w->n_state * sizeof(__fp16);
    id<MTLBuffer> nk    = [w->dev newBufferWithLength:bytes options:MTLResourceStorageModePrivate];
    id<MTLBuffer> nv    = [w->dev newBufferWithLength:bytes options:MTLResourceStorageModePrivate];
    id<MTLBuffer> npos  = [w->dev newBufferWithLength:(size_t)kv_cap * sizeof(int32_t)  options:MTLResourceStorageModeShared];
    id<MTLBuffer> nmask = [w->dev newBufferWithLength:(size_t)kv_cap * sizeof(uint32_t) options:MTLResourceStorageModeShared];
    if (!nk || !nv || !npos || !npos.contents || !nmask || !nmask.contents) return false;
    ctx->kv_self_k = nk;
    ctx->kv_self_v = nv;
    ctx->buf_cell_pos = npos;
    ctx->buf_cell_mask = nmask;
    ctx->kv_self_cap = kv_cap;
    return true;
}

extern "C" struct whisper_metal_dec_weights * whisper_metal_dec_weights_init(const struct whisper_metal_dec_model_desc * desc) {
    if (!desc) return nullptr;
    if (getenv("VOX_DEC_DISABLE") != nullptr) return nullptr;
    if (desc->n_text_state % 64 != 0 || (desc->n_text_state / desc->n_text_head) != 64) return nullptr;

    @autoreleasepool {
        id<MTLDevice> dev = desc->enc_weights
            ? (__bridge id<MTLDevice>)whisper_metal4_weights_get_device(desc->enc_weights)
            : MTLCreateSystemDefaultDevice();
        if (!dev) return nullptr;

        NSError * err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:kMetalDecShaders options:nil error:&err];
        if (!lib) {
            fprintf(stderr, "whisper_metal_dec: compile failed: %s\n", err.localizedDescription.UTF8String);
            return nullptr;
        }

        auto * w = new whisper_metal_dec_weights();
        w->dev         = dev;
        w->lib         = lib;
        w->n_vocab     = desc->n_vocab;
        w->n_audio_ctx = desc->n_audio_ctx;
        w->n_ctx_pad   = ((desc->n_audio_ctx + 255) / 256) * 256;
        w->n_text_ctx  = desc->n_text_ctx;
        w->n_state     = desc->n_text_state;
        w->n_head      = desc->n_text_head;
        w->n_layer     = desc->n_text_layer;
        w->eps         = desc->eps;
        w->token_eot   = desc->token_eot;
        w->token_solm  = desc->token_solm;
        w->token_nosp  = desc->token_nosp;
        w->token_beg   = desc->token_beg;
        w->token_space = desc->token_space;

        bool ok =
            compile_pso_dec(dev, lib, @"dec_embed_q6", w->pso_embed) &&
            compile_pso_dec(dev, lib, @"dec_layernorm_f16", w->pso_ln) &&
            compile_pso_dec(dev, lib, @"dec_layernorm_f16_1280", w->pso_ln_1280) &&
            compile_pso_dec(dev, lib, @"dec_xpose_cross_f16", w->pso_xpose_cross) &&
            compile_pso_dec(dev, lib, @"dec_self_attn", w->pso_self_attn) &&
            compile_pso_dec(dev, lib, @"dec_self_attn_s1", w->pso_self_attn_s1) &&
            compile_pso_dec(dev, lib, @"dec_cross_part_b1", w->pso_cross_part[0]) &&
            compile_pso_dec(dev, lib, @"dec_cross_part_b5", w->pso_cross_part[1]) &&
            compile_pso_dec(dev, lib, @"dec_cross_part_b8", w->pso_cross_part[2]) &&
            compile_pso_dec(dev, lib, @"dec_cross_attn_reduce", w->pso_cross_reduce) &&
            compile_pso_dec(dev, lib, @"dec_topk_part", w->pso_topk_part) &&
            compile_pso_dec(dev, lib, @"dec_topk_reduce", w->pso_topk_reduce) &&
            compile_pso_dec(dev, lib, @"dec_nosp_prob", w->pso_nosp_prob);

        const char * bnames[3] = {"b1", "b5", "b8"};
        for (int bi = 0; bi < 3 && ok; ++bi) {
            for (int ep = 0; ep < 4 && ok; ++ep) {
                NSString * nm = [NSString stringWithFormat:@"dec_mv_q6_%s_e%d", bnames[bi], ep];
                ok = compile_pso_dec(dev, lib, nm, w->pso_mv[bi][ep]);
            }
        }
        if (!ok) { whisper_metal_dec_weights_free(w); return nullptr; }

        const int S = w->n_state;
        const float KQscale = powf(64.0f, -0.25f);

        std::vector<float> tmp, tmp2, tmp3;
        w->lm_w = pack_q6_mat_from_tensor(dev, desc->d_te, w->n_vocab, S, 1.0f);

        read_tensor_f32_dec(desc->d_pe, tmp);   w->d_pe   = make_f32_buf_dec(dev, tmp.data(), tmp.size());
        read_tensor_f32_dec(desc->d_ln_w, tmp); w->d_ln_w = make_f32_buf_dec(dev, tmp.data(), tmp.size());
        read_tensor_f32_dec(desc->d_ln_b, tmp); w->d_ln_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());
        if (!q6_mat_valid(w->lm_w) || !w->d_pe || !w->d_ln_w || !w->d_ln_b) {
            whisper_metal_dec_weights_free(w);
            return nullptr;
        }

        w->layers.resize(w->n_layer);
        for (int il = 0; il < w->n_layer; ++il) {
            const auto & src = desc->layers[il];
            auto & dst = w->layers[il];

            read_tensor_f32_dec(src.attn_ln_0_w, tmp); dst.attn_ln_w = make_f32_buf_dec(dev, tmp.data(), tmp.size());
            read_tensor_f32_dec(src.attn_ln_0_b, tmp); dst.attn_ln_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());

            read_tensor_f32_dec(src.attn_q_w, tmp);
            read_tensor_f32_dec(src.attn_k_w, tmp2);
            read_tensor_f32_dec(src.attn_v_w, tmp3);
            for (float & v : tmp)  v *= KQscale;
            for (float & v : tmp2) v *= KQscale;
            std::vector<float> qkv_w;
            qkv_w.reserve((size_t)3 * S * S);
            qkv_w.insert(qkv_w.end(), tmp.begin(), tmp.end());
            qkv_w.insert(qkv_w.end(), tmp2.begin(), tmp2.end());
            qkv_w.insert(qkv_w.end(), tmp3.begin(), tmp3.end());
            dst.qkv_w = pack_q6_mat(dev, qkv_w.data(), 3 * S, S, 1.0f);

            read_tensor_f32_dec(src.attn_q_b, tmp);
            read_tensor_f32_dec(src.attn_v_b, tmp3);
            std::vector<float> qkv_b((size_t)3 * S, 0.0f);
            for (int i = 0; i < S; ++i) qkv_b[i] = tmp[i] * KQscale;
            memcpy(qkv_b.data() + 2 * S, tmp3.data(), (size_t)S * sizeof(float));
            dst.qkv_b = make_f32_buf_dec(dev, qkv_b.data(), qkv_b.size());

            read_tensor_f32_dec(src.attn_ln_1_w, tmp); dst.attn_out_w = pack_q6_mat(dev, tmp.data(), S, S, 1.0f);
            read_tensor_f32_dec(src.attn_ln_1_b, tmp); dst.attn_out_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());

            read_tensor_f32_dec(src.cross_attn_ln_0_w, tmp); dst.cross_ln_w = make_f32_buf_dec(dev, tmp.data(), tmp.size());
            read_tensor_f32_dec(src.cross_attn_ln_0_b, tmp); dst.cross_ln_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());

            read_tensor_f32_dec(src.cross_attn_q_w, tmp); dst.cross_q_w = pack_q6_mat(dev, tmp.data(), S, S, KQscale);
            read_tensor_f32_dec(src.cross_attn_q_b, tmp);
            for (float & v : tmp) v *= KQscale;
            dst.cross_q_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());

            read_tensor_f32_dec(src.cross_attn_ln_1_w, tmp); dst.cross_out_w = pack_q6_mat(dev, tmp.data(), S, S, 1.0f);
            read_tensor_f32_dec(src.cross_attn_ln_1_b, tmp); dst.cross_out_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());

            read_tensor_f32_dec(src.mlp_ln_w, tmp); dst.mlp_ln_w = make_f32_buf_dec(dev, tmp.data(), tmp.size());
            read_tensor_f32_dec(src.mlp_ln_b, tmp); dst.mlp_ln_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());

            read_tensor_f32_dec(src.mlp_0_w, tmp); dst.mlp_0_w = pack_q6_mat(dev, tmp.data(), 4 * S, S, 1.0f);
            read_tensor_f32_dec(src.mlp_0_b, tmp); dst.mlp_0_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());

            read_tensor_f32_dec(src.mlp_1_w, tmp); dst.mlp_1_w = pack_q6_mat(dev, tmp.data(), S, 4 * S, 1.0f);
            read_tensor_f32_dec(src.mlp_1_b, tmp); dst.mlp_1_b = make_f32_buf_dec(dev, tmp.data(), tmp.size());

            if (!dst.attn_ln_w || !dst.attn_ln_b || !q6_mat_valid(dst.qkv_w) || !dst.qkv_b ||
                !q6_mat_valid(dst.attn_out_w) || !dst.attn_out_b ||
                !dst.cross_ln_w || !dst.cross_ln_b || !q6_mat_valid(dst.cross_q_w) || !dst.cross_q_b ||
                !q6_mat_valid(dst.cross_out_w) || !dst.cross_out_b ||
                !dst.mlp_ln_w || !dst.mlp_ln_b || !q6_mat_valid(dst.mlp_0_w) || !dst.mlp_0_b ||
                !q6_mat_valid(dst.mlp_1_w) || !dst.mlp_1_b) {
                whisper_metal_dec_weights_free(w);
                return nullptr;
            }
        }

        w->buf_static_mask = [dev newBufferWithBytes:desc->static_suppress_mask
                                              length:(size_t)w->n_vocab
                                             options:MTLResourceStorageModeShared];
        if (!w->buf_static_mask) {
            whisper_metal_dec_weights_free(w);
            return nullptr;
        }
        return w;
    }
}

extern "C" void whisper_metal_dec_weights_free(struct whisper_metal_dec_weights * weights) {
    if (!weights) return;
    @autoreleasepool { delete weights; }
}

extern "C" struct whisper_metal_dec_context * whisper_metal_dec_state_init(
    const struct whisper_metal_dec_weights * weights,
    struct whisper_metal4_context * enc_ctx)
{
    if (!weights) return nullptr;
    @autoreleasepool {
        id<MTLDevice> dev = weights->dev;
        id<MTLCommandQueue> queue = enc_ctx
            ? (__bridge id<MTLCommandQueue>)whisper_metal4_state_get_queue(enc_ctx)
            : [dev newCommandQueue];
        if (!queue) return nullptr;

        auto * ctx = new whisper_metal_dec_context();
        ctx->w = weights;
        ctx->queue = queue;

        const int S = weights->n_state;
        const size_t cross_bytes = (size_t)weights->n_layer * (size_t)weights->n_head * (size_t)weights->n_ctx_pad * 64 * sizeof(__fp16);
        ctx->kv_cross_k = [dev newBufferWithLength:cross_bytes options:MTLResourceStorageModePrivate];
        ctx->kv_cross_v = [dev newBufferWithLength:cross_bytes options:MTLResourceStorageModePrivate];

        constexpr int MAX_B = 8;
        constexpr int N_SPLITS = 4;
        constexpr int TOPK_SPLITS = 8;
        const size_t max_toks = (size_t)std::max(weights->n_text_ctx, 512);
        ctx->buf_toks       = [dev newBufferWithLength:max_toks * sizeof(int32_t) options:MTLResourceStorageModeShared];
        ctx->buf_poss       = [dev newBufferWithLength:max_toks * sizeof(int32_t) options:MTLResourceStorageModeShared];
        ctx->buf_seqs       = [dev newBufferWithLength:max_toks * sizeof(int32_t) options:MTLResourceStorageModeShared];
        ctx->buf_lidx       = [dev newBufferWithLength:max_toks * sizeof(int32_t) options:MTLResourceStorageModeShared];
        ctx->buf_x          = [dev newBufferWithLength:MAX_B * (size_t)S * sizeof(float) options:MTLResourceStorageModePrivate];
        ctx->buf_xnorm      = [dev newBufferWithLength:MAX_B * (size_t)S * sizeof(__fp16) options:MTLResourceStorageModePrivate];
        ctx->buf_q          = [dev newBufferWithLength:MAX_B * (size_t)S * sizeof(float) options:MTLResourceStorageModePrivate];
        ctx->buf_attn_out   = [dev newBufferWithLength:MAX_B * (size_t)S * sizeof(__fp16) options:MTLResourceStorageModePrivate];
        ctx->buf_ffn_mid    = [dev newBufferWithLength:MAX_B * (size_t)(4 * S) * sizeof(__fp16) options:MTLResourceStorageModePrivate];
        ctx->buf_part_o     = [dev newBufferWithLength:(size_t)weights->n_head * N_SPLITS * MAX_B * 64 * sizeof(float) options:MTLResourceStorageModePrivate];
        ctx->buf_part_m     = [dev newBufferWithLength:(size_t)weights->n_head * N_SPLITS * MAX_B * sizeof(float) options:MTLResourceStorageModePrivate];
        ctx->buf_part_s     = [dev newBufferWithLength:(size_t)weights->n_head * N_SPLITS * MAX_B * sizeof(float) options:MTLResourceStorageModePrivate];
        ctx->buf_logits     = [dev newBufferWithLength:(MAX_B + 1) * (size_t)weights->n_vocab * sizeof(float) options:MTLResourceStorageModeShared];
        ctx->buf_filters    = [dev newBufferWithLength:MAX_B * sizeof(whisper_metal_dec_beam_filter) options:MTLResourceStorageModeShared];
        ctx->buf_topk_parts = [dev newBufferWithLength:MAX_B * TOPK_SPLITS * 192 options:MTLResourceStorageModePrivate];
        ctx->buf_topk_out   = [dev newBufferWithLength:MAX_B * sizeof(whisper_metal_dec_topk_out) options:MTLResourceStorageModeShared];
        ctx->buf_nosp_out   = [dev newBufferWithLength:sizeof(float) options:MTLResourceStorageModeShared];
        ctx->buf_dummy      = [dev newBufferWithLength:64 options:MTLResourceStorageModePrivate];

        if (!ctx->kv_cross_k || !ctx->kv_cross_v ||
            !ctx->buf_toks || !ctx->buf_toks.contents ||
            !ctx->buf_poss || !ctx->buf_poss.contents ||
            !ctx->buf_seqs || !ctx->buf_seqs.contents ||
            !ctx->buf_lidx || !ctx->buf_lidx.contents ||
            !ctx->buf_x || !ctx->buf_xnorm || !ctx->buf_q || !ctx->buf_attn_out || !ctx->buf_ffn_mid ||
            !ctx->buf_part_o || !ctx->buf_part_m || !ctx->buf_part_s ||
            !ctx->buf_logits || !ctx->buf_logits.contents ||
            !ctx->buf_filters || !ctx->buf_filters.contents ||
            !ctx->buf_topk_parts ||
            !ctx->buf_topk_out || !ctx->buf_topk_out.contents ||
            !ctx->buf_nosp_out || !ctx->buf_nosp_out.contents ||
            !ctx->buf_dummy ||
            !ensure_kv_self(ctx, ((weights->n_text_ctx + 255) / 256) * 256)) {
            whisper_metal_dec_state_free(ctx);
            return nullptr;
        }
        return ctx;
    }
}

extern "C" void whisper_metal_dec_state_free(struct whisper_metal_dec_context * ctx) {
    if (!ctx) return;
    @autoreleasepool { delete ctx; }
}

extern "C" void * whisper_metal_dec_get_cross_k_mtl(struct whisper_metal_dec_context * ctx) {
    return ctx ? (__bridge void *)ctx->kv_cross_k : nullptr;
}

extern "C" void * whisper_metal_dec_get_cross_v_mtl(struct whisper_metal_dec_context * ctx) {
    return ctx ? (__bridge void *)ctx->kv_cross_v : nullptr;
}

extern "C" void whisper_metal_dec_mark_cross_valid(struct whisper_metal_dec_context * ctx, int n_audio_ctx) {
    if (ctx) ctx->cur_audio_ctx = n_audio_ctx;
}

extern "C" bool whisper_metal_dec_set_cross_from_ggml(
    struct whisper_metal_dec_context * ctx,
    const struct ggml_tensor * kv_cross_k,
    const struct ggml_tensor * kv_cross_v,
    int n_audio_ctx)
{
    if (!ctx) return false;
    ctx->cur_audio_ctx = 0;
    if (!ctx->w || !kv_cross_k || !kv_cross_v || n_audio_ctx <= 0 || n_audio_ctx > ctx->w->n_audio_ctx) return false;
    const whisper_metal_dec_weights * w = ctx->w;
    @autoreleasepool {
        const int n_ctx_pad = ((n_audio_ctx + 255) / 256) * 256;
        const size_t bytes = (size_t)w->n_layer * (size_t)n_ctx_pad * (size_t)w->n_state * sizeof(__fp16);
        if (!ctx->kv_cross_stage || ctx->kv_cross_stage.length < bytes) {
            ctx->kv_cross_stage = [w->dev newBufferWithLength:bytes options:MTLResourceStorageModeShared];
        }
        if (!ctx->kv_cross_stage || !ctx->kv_cross_stage.contents) return false;

        auto xpose = [&](const struct ggml_tensor * src, id<MTLBuffer> dst) -> bool {
            ggml_backend_tensor_get(src, ctx->kv_cross_stage.contents, 0, bytes);
            id<MTLCommandBuffer> cb = [ctx->queue commandBufferWithUnretainedReferences];
            id<MTLComputeCommandEncoder> enc = cb ? [cb computeCommandEncoder] : nil;
            if (!cb || !enc) return false;
            struct { int n_layer, n_head, n_ctx, n_ctx_pad; } a{w->n_layer, w->n_head, n_audio_ctx, n_ctx_pad};
            [enc setComputePipelineState:w->pso_xpose_cross];
            [enc setBytes:&a length:sizeof(a) atIndex:0];
            [enc setBuffer:ctx->kv_cross_stage offset:0 atIndex:1];
            [enc setBuffer:dst offset:0 atIndex:2];
            [enc dispatchThreads:MTLSizeMake(16, (NSUInteger)n_audio_ctx, (NSUInteger)(w->n_layer * w->n_head))
           threadsPerThreadgroup:MTLSizeMake(16, 16, 1)];
            [enc endEncoding];
            [cb commit];
            [cb waitUntilCompleted];
            if (cb.status != MTLCommandBufferStatusCompleted) {
                fprintf(stderr, "whisper_metal_dec: cross-KV transpose failed (status=%ld, err=%s)\n",
                        (long)cb.status, cb.error ? cb.error.localizedDescription.UTF8String : "none");
                return false;
            }
            return true;
        };
        if (!xpose(kv_cross_k, ctx->kv_cross_k) || !xpose(kv_cross_v, ctx->kv_cross_v)) {
            ctx->cur_audio_ctx = 0;
            return false;
        }
        ctx->cur_audio_ctx = n_audio_ctx;
        return true;
    }
}

extern "C" bool whisper_metal_dec_decode(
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
    float * no_speech_prob_out)
{
    if (!ctx || !ctx->w || n_tokens <= 0 || ctx->cur_audio_ctx <= 0) return false;
    if (!ensure_kv_self(ctx, kv_cap)) return false;
    const whisper_metal_dec_weights * w = ctx->w;

    @autoreleasepool {
        const int S = w->n_state;
        const int H = w->n_head;
        const int n_audio_ctx = ctx->cur_audio_ctx;
        const int n_ctx_pad = ((n_audio_ctx + 255) / 256) * 256;
        constexpr int MAX_B = 8;
        constexpr int N_SPLITS = 4;
        constexpr int TOPK_SPLITS = 8;

        memcpy(ctx->buf_cell_pos.contents,  cell_pos,      (size_t)n_kv * sizeof(int32_t));
        memcpy(ctx->buf_cell_mask.contents, cell_seq_mask, (size_t)n_kv * sizeof(uint32_t));
        memcpy(ctx->buf_toks.contents,      tokens,        (size_t)n_tokens * sizeof(int32_t));
        memcpy(ctx->buf_poss.contents,      pos,           (size_t)n_tokens * sizeof(int32_t));
        memcpy(ctx->buf_seqs.contents,      seq_id,        (size_t)n_tokens * sizeof(int32_t));

        auto b_bucket = [](int B) -> int {
            if (B <= 1) return 0;
            if (B <= 5) return 1;
            return 2;
        };

        int total_logit_toks = 0;
        for (int i = 0; i < n_tokens; ++i) if (logits_flag[i] != 0) total_logit_toks++;
        const bool single_cb = (total_logit_toks <= MAX_B);
        const bool want_nosp = (sot_tok_idx >= 0 && sot_tok_idx < n_tokens &&
                                no_speech_prob_out != nullptr &&
                                w->token_nosp >= 0 && w->token_nosp < w->n_vocab);
        bool nosp_computed = false;

        int32_t * lidx_all = (int32_t *)ctx->buf_lidx.contents;
        int logit_dst_tok[MAX_B];
        int logit_row_global = 0;

        id<MTLCommandBuffer> cb = nil;
        id<MTLComputeCommandEncoder> enc = nil;
        if (single_cb) {
            if (filters && total_logit_toks > 0) {
                memcpy(ctx->buf_filters.contents, filters, (size_t)total_logit_toks * sizeof(whisper_metal_dec_beam_filter));
            }
            cb = [ctx->queue commandBufferWithUnretainedReferences];
            enc = cb ? [cb computeCommandEncoder] : nil;
            if (!cb || !enc) return false;
        }

        const size_t kv_self_layer_bytes  = (size_t)kv_cap * (size_t)S * sizeof(__fp16);
        const size_t kv_cross_layer_bytes = (size_t)H * (size_t)n_ctx_pad * 64 * sizeof(__fp16);

        for (int tok0 = 0; tok0 < n_tokens; tok0 += 8) {
            const int B = std::min(8, n_tokens - tok0);
            const int bi = b_bucket(B);
            const size_t tok_off = (size_t)tok0 * sizeof(int32_t);

            int n_logit_local = 0;
            int sot_local_slot = -1;
            const int lidx_base = single_cb ? logit_row_global : 0;
            for (int b = 0; b < B; ++b) {
                if (logits_flag[tok0 + b] != 0) {
                    lidx_all[lidx_base + n_logit_local] = b;
                    if (tok0 + b == sot_tok_idx) sot_local_slot = n_logit_local;
                    if (single_cb) logit_dst_tok[logit_row_global + n_logit_local] = tok0 + b;
                    else           logit_dst_tok[n_logit_local] = tok0 + b;
                    n_logit_local++;
                }
            }
            const bool sot_in_chunk = want_nosp && (sot_tok_idx >= tok0 && sot_tok_idx < tok0 + B);

            if (!single_cb) {
                if (filters && n_logit_local > 0) {
                    memcpy(ctx->buf_filters.contents,
                           filters + logit_row_global,
                           (size_t)n_logit_local * sizeof(whisper_metal_dec_beam_filter));
                }
                cb = [ctx->queue commandBufferWithUnretainedReferences];
                enc = cb ? [cb computeCommandEncoder] : nil;
                if (!cb || !enc) return false;
            }

            auto dispatch_mv = [&](const Q6Mat & W, id<MTLBuffer> bias, int M, int K, int curB, int epilogue,
                                   id<MTLBuffer> Xbuf, id<MTLBuffer> Dst0, size_t dst0_off,
                                   id<MTLBuffer> DstK, id<MTLBuffer> DstV, int kv_slot_base) {
                const int cbi = b_bucket(curB);
                struct { int M, K, B, has_bias, S, kv_slot_base; } a{
                    M, K, curB, bias ? 1 : 0, S, kv_slot_base
                };
                [enc setComputePipelineState:w->pso_mv[cbi][epilogue]];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:W.q offset:0 atIndex:1];
                [enc setBuffer:W.hi offset:0 atIndex:2];
                [enc setBuffer:W.d offset:0 atIndex:3];
                [enc setBuffer:(bias ? bias : ctx->buf_dummy) offset:0 atIndex:4];
                [enc setBuffer:Xbuf offset:0 atIndex:5];
                [enc setBuffer:Dst0 offset:dst0_off atIndex:6];
                [enc setBuffer:(DstK ? DstK : ctx->buf_dummy) offset:0 atIndex:7];
                [enc setBuffer:(DstV ? DstV : ctx->buf_dummy) offset:0 atIndex:8];
                [enc dispatchThreadgroups:MTLSizeMake((NSUInteger)((M + 7) / 8), 1, 1)
                    threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
            };

            auto dispatch_ln = [&](id<MTLBuffer> W, id<MTLBuffer> Bias, int curB, int use_idx, size_t lidx_off) {
                struct { int D, B, use_idx; float eps; } a{S, curB, use_idx, w->eps};
                const bool fast_1280 = (S == 1280);
                [enc setComputePipelineState:(fast_1280 ? w->pso_ln_1280 : w->pso_ln)];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:ctx->buf_x offset:0 atIndex:1];
                [enc setBuffer:W offset:0 atIndex:2];
                [enc setBuffer:Bias offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_lidx offset:lidx_off atIndex:4];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:5];
                [enc dispatchThreadgroups:MTLSizeMake((NSUInteger)curB, 1, 1)
                    threadsPerThreadgroup:MTLSizeMake(fast_1280 ? 32 : 256, 1, 1)];
            };

            // 1. Token + Position embedding (directly from Q6_0 lm_w)
            {
                struct { int S, B; } a{S, B};
                [enc setComputePipelineState:w->pso_embed];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:w->lm_w.q offset:0 atIndex:1];
                [enc setBuffer:w->lm_w.hi offset:0 atIndex:2];
                [enc setBuffer:w->lm_w.d offset:0 atIndex:3];
                [enc setBuffer:w->d_pe offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_toks offset:tok_off atIndex:5];
                [enc setBuffer:ctx->buf_poss offset:tok_off atIndex:6];
                [enc setBuffer:ctx->buf_x offset:0 atIndex:7];
                [enc dispatchThreads:MTLSizeMake((NSUInteger)(S / 8), (NSUInteger)B, 1)
               threadsPerThreadgroup:MTLSizeMake(64, 1, 1)];
            }

            // 2. Decoder layers
            for (int il = 0; il < w->n_layer; ++il) {
                const auto & L = w->layers[il];

                dispatch_ln(L.attn_ln_w, L.attn_ln_b, B, 0, 0);

                dispatch_mv(L.qkv_w, L.qkv_b, 3 * S, S, B, 3,
                            ctx->buf_xnorm, ctx->buf_q, 0, ctx->kv_self_k, ctx->kv_self_v,
                            il * kv_cap + kv_head + tok0);

                {
                    struct { int n_head, n_kv, B; } a{H, n_kv, B};
                    const bool small_kv = (n_kv <= 96);
                    [enc setComputePipelineState:(small_kv ? w->pso_self_attn_s1 : w->pso_self_attn)];
                    [enc setBytes:&a length:sizeof(a) atIndex:0];
                    [enc setBuffer:ctx->buf_q offset:0 atIndex:1];
                    [enc setBuffer:ctx->kv_self_k offset:(NSUInteger)(il * kv_self_layer_bytes) atIndex:2];
                    [enc setBuffer:ctx->kv_self_v offset:(NSUInteger)(il * kv_self_layer_bytes) atIndex:3];
                    [enc setBuffer:ctx->buf_poss offset:tok_off atIndex:4];
                    [enc setBuffer:ctx->buf_seqs offset:tok_off atIndex:5];
                    [enc setBuffer:ctx->buf_cell_pos offset:0 atIndex:6];
                    [enc setBuffer:ctx->buf_cell_mask offset:0 atIndex:7];
                    [enc setBuffer:ctx->buf_attn_out offset:0 atIndex:8];
                    [enc dispatchThreadgroups:MTLSizeMake((NSUInteger)H, (NSUInteger)B, 1)
                        threadsPerThreadgroup:MTLSizeMake(32, small_kv ? 1 : 4, 1)];
                }

                dispatch_mv(L.attn_out_w, L.attn_out_b, S, S, B, 2,
                            ctx->buf_attn_out, ctx->buf_x, 0, nil, nil, 0);

                dispatch_ln(L.cross_ln_w, L.cross_ln_b, B, 0, 0);

                dispatch_mv(L.cross_q_w, L.cross_q_b, S, S, B, 0,
                            ctx->buf_xnorm, ctx->buf_q, 0, nil, nil, 0);

                {
                    struct { int n_head, n_ctx, n_ctx_pad, B, n_splits; } a{H, n_audio_ctx, n_ctx_pad, B, N_SPLITS};
                    [enc setComputePipelineState:w->pso_cross_part[bi]];
                    [enc setBytes:&a length:sizeof(a) atIndex:0];
                    [enc setBuffer:ctx->buf_q offset:0 atIndex:1];
                    [enc setBuffer:ctx->kv_cross_k offset:(NSUInteger)(il * kv_cross_layer_bytes) atIndex:2];
                    [enc setBuffer:ctx->kv_cross_v offset:(NSUInteger)(il * kv_cross_layer_bytes) atIndex:3];
                    [enc setBuffer:ctx->buf_part_o offset:0 atIndex:4];
                    [enc setBuffer:ctx->buf_part_m offset:0 atIndex:5];
                    [enc setBuffer:ctx->buf_part_s offset:0 atIndex:6];
                    [enc dispatchThreadgroups:MTLSizeMake((NSUInteger)H, (NSUInteger)N_SPLITS, 1)
                        threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];

                    [enc setComputePipelineState:w->pso_cross_reduce];
                    [enc setBytes:&a length:sizeof(a) atIndex:0];
                    [enc setBuffer:ctx->buf_part_o offset:0 atIndex:1];
                    [enc setBuffer:ctx->buf_part_m offset:0 atIndex:2];
                    [enc setBuffer:ctx->buf_part_s offset:0 atIndex:3];
                    [enc setBuffer:ctx->buf_attn_out offset:0 atIndex:4];
                    [enc dispatchThreadgroups:MTLSizeMake((NSUInteger)H, (NSUInteger)B, 1)
                        threadsPerThreadgroup:MTLSizeMake(32, 1, 1)];
                }

                dispatch_mv(L.cross_out_w, L.cross_out_b, S, S, B, 2,
                            ctx->buf_attn_out, ctx->buf_x, 0, nil, nil, 0);

                dispatch_ln(L.mlp_ln_w, L.mlp_ln_b, B, 0, 0);

                dispatch_mv(L.mlp_0_w, L.mlp_0_b, 4 * S, S, B, 1,
                            ctx->buf_xnorm, ctx->buf_ffn_mid, 0, nil, nil, 0);

                dispatch_mv(L.mlp_1_w, L.mlp_1_b, S, 4 * S, B, 2,
                            ctx->buf_ffn_mid, ctx->buf_x, 0, nil, nil, 0);
            }

            // 3. Final LN + LM Head only for active logit tokens (+ optional SOT token for no_speech_prob)
            const size_t logit_row_bytes = (size_t)w->n_vocab * sizeof(float);
            const bool fuse_sot_lm =
                sot_in_chunk && sot_local_slot < 0 && single_cb &&
                n_logit_local > 0 && (logit_row_global + n_logit_local == total_logit_toks) &&
                (n_logit_local + 1 <= MAX_B);
            if (n_logit_local > 0) {
                const int cur_lm_b = fuse_sot_lm ? (n_logit_local + 1) : n_logit_local;
                if (fuse_sot_lm) {
                    lidx_all[lidx_base + n_logit_local] = sot_tok_idx - tok0;
                }
                const size_t logit_off = single_cb ? ((size_t)logit_row_global * logit_row_bytes) : 0;
                dispatch_ln(w->d_ln_w, w->d_ln_b, cur_lm_b, 1, (size_t)lidx_base * sizeof(int32_t));
                dispatch_mv(w->lm_w, nil, w->n_vocab, S, cur_lm_b, 0,
                            ctx->buf_xnorm, ctx->buf_logits, logit_off, nil, nil, 0);
            }
            if (sot_in_chunk) {
                size_t nosp_logit_off = 0;
                if (sot_local_slot >= 0) {
                    const int row_idx = single_cb ? (logit_row_global + sot_local_slot) : sot_local_slot;
                    nosp_logit_off = (size_t)row_idx * logit_row_bytes;
                } else if (fuse_sot_lm) {
                    nosp_logit_off = (size_t)(logit_row_global + n_logit_local) * logit_row_bytes;
                } else {
                    const int extra_lidx = single_cb ? total_logit_toks : MAX_B;
                    lidx_all[extra_lidx] = sot_tok_idx - tok0;
                    nosp_logit_off = (size_t)MAX_B * logit_row_bytes;
                    dispatch_ln(w->d_ln_w, w->d_ln_b, 1, 1, (size_t)extra_lidx * sizeof(int32_t));
                    dispatch_mv(w->lm_w, nil, w->n_vocab, S, 1, 0,
                                ctx->buf_xnorm, ctx->buf_logits, nosp_logit_off, nil, nil, 0);
                }
                struct { int n_vocab, token_nosp; } na{w->n_vocab, w->token_nosp};
                [enc setComputePipelineState:w->pso_nosp_prob];
                [enc setBytes:&na length:sizeof(na) atIndex:0];
                [enc setBuffer:ctx->buf_logits offset:nosp_logit_off atIndex:1];
                [enc setBuffer:ctx->buf_nosp_out offset:0 atIndex:2];
                [enc dispatchThreadgroups:MTLSizeMake(1, 1, 1)
                    threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
                nosp_computed = true;
            }

            if (!single_cb) {
                if (n_logit_local > 0 && filters && topk_out) {
                    struct {
                        int n_vocab, n_rows, top_k, n_splits;
                        int token_eot, token_solm, token_beg, token_space;
                    } ta{
                        w->n_vocab, n_logit_local, std::min(top_k, WHISPER_METAL_DEC_MAX_TOPK), TOPK_SPLITS,
                        w->token_eot, w->token_solm, w->token_beg, w->token_space
                    };
                    [enc setComputePipelineState:w->pso_topk_part];
                    [enc setBytes:&ta length:sizeof(ta) atIndex:0];
                    [enc setBuffer:ctx->buf_logits offset:0 atIndex:1];
                    [enc setBuffer:w->buf_static_mask offset:0 atIndex:2];
                    [enc setBuffer:ctx->buf_filters offset:0 atIndex:3];
                    [enc setBuffer:ctx->buf_topk_parts offset:0 atIndex:4];
                    [enc dispatchThreadgroups:MTLSizeMake(TOPK_SPLITS, (NSUInteger)n_logit_local, 1)
                        threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];

                    [enc setComputePipelineState:w->pso_topk_reduce];
                    [enc setBytes:&ta length:sizeof(ta) atIndex:0];
                    [enc setBuffer:ctx->buf_topk_parts offset:0 atIndex:1];
                    [enc setBuffer:ctx->buf_topk_out offset:0 atIndex:2];
                    [enc dispatchThreadgroups:MTLSizeMake((NSUInteger)n_logit_local, 1, 1)
                        threadsPerThreadgroup:MTLSizeMake(32, 1, 1)];
                }
                [enc endEncoding];
                [cb commit];
                [cb waitUntilCompleted];
                if (cb.status != MTLCommandBufferStatusCompleted) {
                    fprintf(stderr, "whisper_metal_dec: decode command buffer failed (status=%ld, err=%s)\n",
                            (long)cb.status, cb.error ? cb.error.localizedDescription.UTF8String : "none");
                    return false;
                }
                if (sot_in_chunk && nosp_computed) {
                    *no_speech_prob_out = *(const float *)ctx->buf_nosp_out.contents;
                }
                if (n_logit_local > 0) {
                    if (filters && topk_out) {
                        memcpy(topk_out + logit_row_global,
                               ctx->buf_topk_out.contents,
                               (size_t)n_logit_local * sizeof(whisper_metal_dec_topk_out));
                    } else if (logits_out) {
                        const float * src_l = (const float *)ctx->buf_logits.contents;
                        for (int k = 0; k < n_logit_local; ++k) {
                            memcpy(logits_out + (size_t)logit_dst_tok[k] * w->n_vocab,
                                   src_l + (size_t)k * w->n_vocab,
                                   (size_t)w->n_vocab * sizeof(float));
                        }
                    }
                }
            }
            logit_row_global += n_logit_local;
        }

        if (single_cb) {
            if (total_logit_toks > 0 && filters && topk_out) {
                struct {
                    int n_vocab, n_rows, top_k, n_splits;
                    int token_eot, token_solm, token_beg, token_space;
                } ta{
                    w->n_vocab, total_logit_toks, std::min(top_k, WHISPER_METAL_DEC_MAX_TOPK), TOPK_SPLITS,
                    w->token_eot, w->token_solm, w->token_beg, w->token_space
                };
                [enc setComputePipelineState:w->pso_topk_part];
                [enc setBytes:&ta length:sizeof(ta) atIndex:0];
                [enc setBuffer:ctx->buf_logits offset:0 atIndex:1];
                [enc setBuffer:w->buf_static_mask offset:0 atIndex:2];
                [enc setBuffer:ctx->buf_filters offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_topk_parts offset:0 atIndex:4];
                [enc dispatchThreadgroups:MTLSizeMake(TOPK_SPLITS, (NSUInteger)total_logit_toks, 1)
                    threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];

                [enc setComputePipelineState:w->pso_topk_reduce];
                [enc setBytes:&ta length:sizeof(ta) atIndex:0];
                [enc setBuffer:ctx->buf_topk_parts offset:0 atIndex:1];
                [enc setBuffer:ctx->buf_topk_out offset:0 atIndex:2];
                [enc dispatchThreadgroups:MTLSizeMake((NSUInteger)total_logit_toks, 1, 1)
                    threadsPerThreadgroup:MTLSizeMake(32, 1, 1)];
            }
            [enc endEncoding];
            [cb commit];
            [cb waitUntilCompleted];
            if (cb.status != MTLCommandBufferStatusCompleted) {
                fprintf(stderr, "whisper_metal_dec: decode command buffer failed (status=%ld, err=%s)\n",
                        (long)cb.status, cb.error ? cb.error.localizedDescription.UTF8String : "none");
                return false;
            }
            if (nosp_computed) {
                *no_speech_prob_out = *(const float *)ctx->buf_nosp_out.contents;
            }

            if (total_logit_toks > 0) {
                if (filters && topk_out) {
                    memcpy(topk_out,
                           ctx->buf_topk_out.contents,
                           (size_t)total_logit_toks * sizeof(whisper_metal_dec_topk_out));
                } else if (logits_out) {
                    const float * src_l = (const float *)ctx->buf_logits.contents;
                    for (int k = 0; k < total_logit_toks; ++k) {
                        memcpy(logits_out + (size_t)logit_dst_tok[k] * w->n_vocab,
                               src_l + (size_t)k * w->n_vocab,
                               (size_t)w->n_vocab * sizeof(float));
                    }
                }
            }
        }
        return true;
    }
}

#else

extern "C" struct whisper_metal_dec_weights * whisper_metal_dec_weights_init(const struct whisper_metal_dec_model_desc *) { return nullptr; }
extern "C" void whisper_metal_dec_weights_free(struct whisper_metal_dec_weights *) {}
extern "C" struct whisper_metal_dec_context * whisper_metal_dec_state_init(const struct whisper_metal_dec_weights *, struct whisper_metal4_context *) { return nullptr; }
extern "C" void whisper_metal_dec_state_free(struct whisper_metal_dec_context *) {}
extern "C" bool whisper_metal_dec_set_cross_from_ggml(struct whisper_metal_dec_context *, const struct ggml_tensor *, const struct ggml_tensor *, int) { return false; }
extern "C" void * whisper_metal_dec_get_cross_k_mtl(struct whisper_metal_dec_context *) { return nullptr; }
extern "C" void * whisper_metal_dec_get_cross_v_mtl(struct whisper_metal_dec_context *) { return nullptr; }
extern "C" void whisper_metal_dec_mark_cross_valid(struct whisper_metal_dec_context *, int) {}
extern "C" bool whisper_metal_dec_decode(
    struct whisper_metal_dec_context *, int, const int32_t *, const int32_t *, const int32_t *, const int8_t *,
    int, int, int, const int32_t *, const uint32_t *, float *, int,
    const struct whisper_metal_dec_beam_filter *, struct whisper_metal_dec_topk_out *, int, float *) { return false; }

#endif
