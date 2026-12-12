#include "whisper-metal4.h"
#include "whisper-metal-dec.h"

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

// Numeric SDK constants for Metal 4 (macOS 26.0+) so this file compiles cleanly
// on both Xcode 15/16 (macOS 15 SDK) and Xcode 26+ under MACOSX_DEPLOYMENT_TARGET=11.0,
// while still activating automatically at runtime on macOS 26+ Metal 4 GPUs.
constexpr NSInteger  kMTLGPUFamilyMetal4    = 5002;
constexpr NSUInteger kMTLLanguageVersion4_0 = (4u << 16) + 0u;

static NSString * const kMetal4WhisperShaders = @R"(
#include <metal_stdlib>
#include <metal_tensor>
#include <MetalPerformancePrimitives/MetalPerformancePrimitives.h>

using namespace metal;
using namespace mpp::tensor_ops;

constant float SQRT_2_OVER_PI = 0.7978845608028654f;
constant float GELU_COEF_A    = 0.044715f;

inline float fast_gelu(float x) {
    return 0.5f * x * (1.0f + precise::tanh(SQRT_2_OVER_PI * x * (1.0f + GELU_COEF_A * x * x)));
}

// ============================================================================
// 1. Conv1 im2col: mel [n_mels, 2*n_ctx] F32 -> col [2*n_ctx, n_mels*3] F16
// ============================================================================
struct Conv1Im2ColArgs { int n_mels, n_len; };

kernel void m4_conv1_im2col(
    constant Conv1Im2ColArgs & args [[buffer(0)]],
    device const float * mel [[buffer(1)]],
    device half * col [[buffer(2)]],
    uint2 gid [[thread_position_in_grid]])
{
    const int ic = (int)gid.x;
    const int t  = (int)gid.y;
    if (ic >= args.n_mels || t >= args.n_len) return;
    const int K = args.n_mels * 3;
    device const float * row = mel + (uint64_t)ic * args.n_len;
    device half * dst = col + (uint64_t)t * K + ic * 3;
    dst[0] = (t > 0) ? (half)row[t - 1] : (half)0;
    dst[1] = (half)row[t];
    dst[2] = (t + 1 < args.n_len) ? (half)row[t + 1] : (half)0;
}

// ============================================================================
// 2. Conv1 GEMM + bias + GELU -> H1_padded [n_len + 2, n_state] F16
// ============================================================================
struct Conv1GemmArgs { int M, N, K; };

kernel void m4_conv1_gemm_gelu(
    constant Conv1GemmArgs & args [[buffer(0)]],
    device half * W [[buffer(1)]],
    device half * Col [[buffer(2)]],
    device const float * bias [[buffer(3)]],
    device half * H1pad [[buffer(4)]],
    threadgroup float * s_bias [[threadgroup(0)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]])
{
    constexpr int NRA = 64, NRB = 128, NSG = 4;
    const int M = args.M, N = args.N, K = args.K;
    const int ra = tgpig.y * NRA;
    const int rb = tgpig.x * NRB;
    const int tileM = min(NRA, M - ra);
    const int tileN = min(NRB, N - rb);

    if (tiitg < NRA) s_bias[tiitg] = (ra + tiitg < M) ? bias[ra + tiitg] : 0.0f;

    auto tA = tensor(W   + (uint64_t)ra * K, dextents<int32_t, 2>(K, tileM), array<int, 2>({1, K}));
    auto tB = tensor(Col + (uint64_t)rb * K, dextents<int32_t, 2>(K, tileN), array<int, 2>({1, K}));
    matmul2d<matmul2d_descriptor(NRB, NRA, static_cast<int>(dynamic_extent), false, true, false, matmul2d_descriptor::mode::multiply), execution_simdgroups<NSG>> mm;
    auto cT = mm.get_destination_cooperative_tensor<decltype(tB), decltype(tA), float>();
    mm.run(tB, tA, cT);
    threadgroup_barrier(mem_flags::mem_threadgroup);

    #pragma unroll
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
        if (cT.is_valid_element(i)) {
            auto idx = cT.get_multidimensional_index(i);
            int m = ra + idx[0], n = rb + idx[1];
            if (m < M && n < N) {
                H1pad[(uint64_t)(n + 1) * M + m] = (half)fast_gelu(cT[i] + s_bias[idx[0]]);
            }
        }
    }
}

// ============================================================================
// 3. Conv2 Zero-im2col 3-tap GEMM + bias + GELU + e_pe -> X [n_ctx, n_state] F32
// ============================================================================
struct Conv2GemmArgs { int M, N, K; };

kernel void m4_conv2_gemm_gelu_pe(
    constant Conv2GemmArgs & args [[buffer(0)]],
    device half * W2 [[buffer(1)]],
    device half * H1pad [[buffer(2)]],
    device const float * bias [[buffer(3)]],
    device float * e_pe [[buffer(4)]],
    device float * X [[buffer(5)]],
    threadgroup float * s_bias [[threadgroup(0)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]])
{
    constexpr int NRA = 64, NRB = 128, NSG = 4;
    const int M = args.M, N = args.N, K = args.K;
    const int ra = tgpig.y * NRA;
    const int rb = tgpig.x * NRB;
    const int tileM = min(NRA, M - ra);
    const int tileN = min(NRB, N - rb);

    if (tiitg < NRA) s_bias[tiitg] = (ra + tiitg < M) ? bias[ra + tiitg] : 0.0f;

    const uint64_t tap_elems = (uint64_t)M * K;
    const int strideB = 2 * K;

    auto tA0 = tensor(W2 + (uint64_t)ra * K, dextents<int32_t, 2>(K, tileM), array<int, 2>({1, K}));
    auto tB0 = tensor(H1pad + (uint64_t)(2 * rb) * K, dextents<int32_t, 2>(K, tileN), array<int, 2>({1, strideB}));

    matmul2d<matmul2d_descriptor(NRB, NRA, static_cast<int>(dynamic_extent), false, true, false, matmul2d_descriptor::mode::multiply_accumulate), execution_simdgroups<NSG>> mm;
    auto cT = mm.get_destination_cooperative_tensor<decltype(tB0), decltype(tA0), float>();
    #pragma unroll
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) if (cT.is_valid_element(i)) cT[i] = 0.0f;

    mm.run(tB0, tA0, cT);
    auto tA1 = tensor(W2 + tap_elems + (uint64_t)ra * K, dextents<int32_t, 2>(K, tileM), array<int, 2>({1, K}));
    auto tB1 = tensor(H1pad + (uint64_t)(2 * rb + 1) * K, dextents<int32_t, 2>(K, tileN), array<int, 2>({1, strideB}));
    mm.run(tB1, tA1, cT);
    auto tA2 = tensor(W2 + 2 * tap_elems + (uint64_t)ra * K, dextents<int32_t, 2>(K, tileM), array<int, 2>({1, K}));
    auto tB2 = tensor(H1pad + (uint64_t)(2 * rb + 2) * K, dextents<int32_t, 2>(K, tileN), array<int, 2>({1, strideB}));
    mm.run(tB2, tA2, cT);

    auto peT = mm.get_destination_cooperative_tensor<decltype(tB0), decltype(tA0), float>();
    auto tPE = tensor(e_pe + (uint64_t)rb * M + ra, dextents<int32_t, 2>(tileM, tileN), array<int, 2>({1, M}));
    peT.load(tPE);
    threadgroup_barrier(mem_flags::mem_threadgroup);

    #pragma unroll
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
        if (cT.is_valid_element(i)) {
            auto idx = cT.get_multidimensional_index(i);
            cT[i] = fast_gelu(cT[i] + s_bias[idx[0]]) + peT[i];
        }
    }

    auto tD = tensor(X + (uint64_t)rb * M + ra, dextents<int32_t, 2>(tileM, tileN), array<int, 2>({1, M}));
    cT.store(tD);
}

// ============================================================================
// 4. LayerNorm (F32 -> F16 or INT8) and F16 -> INT8 Quantization
// ============================================================================
struct LnArgs { int D, N; float eps; };
struct QuantArgs { int D, N; };

kernel void m4_layernorm_f16(
    constant LnArgs & args [[buffer(0)]],
    device const float * X [[buffer(1)]],
    device const float * W [[buffer(2)]],
    device const float * B [[buffer(3)]],
    device half * Y [[buffer(4)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 8, NT = 32 * NSG;
    const int n = (int)tgpig;
    if (n >= args.N) return;
    const int D4 = args.D / 4;

    device const float4 * x4 = (device const float4 *)(X + (uint64_t)n * args.D);
    device const float4 * w4 = (device const float4 *)W;
    device const float4 * b4 = (device const float4 *)B;
    device half4        * y4 = (device half4 *)(Y + (uint64_t)n * args.D);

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

kernel void m4_layernorm_i8(
    constant LnArgs & args [[buffer(0)]],
    device const float * X [[buffer(1)]],
    device const float * W [[buffer(2)]],
    device const float * B [[buffer(3)]],
    device int8_t * Y [[buffer(4)]],
    device float * Scales [[buffer(5)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 8, NT = 32 * NSG;
    const int n = (int)tgpig;
    if (n >= args.N) return;
    const int D4 = args.D / 4;

    device const float4 * x4 = (device const float4 *)(X + (uint64_t)n * args.D);
    device const float4 * w4 = (device const float4 *)W;
    device const float4 * b4 = (device const float4 *)B;
    device char4        * y4 = (device char4 *)(Y + (uint64_t)n * args.D);

    threadgroup float smem[NSG];
    threadgroup float s_mean, s_inv, s_inv_sc;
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

    float4 vals[4];
    float amax = 0.0f;
    int cnt = 0;
    for (int i = tiitg; i < D4; i += NT) {
        float4 v = (x4[i] - mean) * inv * w4[i] + b4[i];
        vals[cnt++] = v;
        float4 av = abs(v);
        amax = max(amax, max(max(av.x, av.y), max(av.z, av.w)));
    }
    amax = simd_max(amax);
    if (tiisg == 0) smem[sgitg] = amax;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sgitg == 0) {
        float m = simd_max(tiisg < NSG ? smem[tiisg] : 0.0f);
        if (tiisg == 0) {
            float sc = (m > 1e-8f) ? (m / 127.0f) : 1.0f;
            s_inv_sc = 1.0f / sc;
            Scales[n] = sc;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv_sc = s_inv_sc;
    cnt = 0;
    for (int i = tiitg; i < D4; i += NT) {
        float4 q = clamp(rint(vals[cnt++] * inv_sc), -127.0f, 127.0f);
        y4[i] = char4((int8_t)q.x, (int8_t)q.y, (int8_t)q.z, (int8_t)q.w);
    }
}

kernel void m4_quant_f16_to_i8(
    constant QuantArgs & args [[buffer(0)]],
    device const half * X [[buffer(1)]],
    device int8_t * Y [[buffer(2)]],
    device float * Scales [[buffer(3)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr int NSG = 8, NT = 32 * NSG;
    const int n = (int)tgpig;
    if (n >= args.N) return;
    const int D4 = args.D / 4;

    device const half4 * x4 = (device const half4 *)(X + (uint64_t)n * args.D);
    device char4       * y4 = (device char4 *)(Y + (uint64_t)n * args.D);
    threadgroup float smem[NSG];
    threadgroup float s_inv_sc;
    float amax = 0.0f;
    for (int i = tiitg; i < D4; i += NT) {
        float4 v = abs(float4(x4[i]));
        amax = max(amax, max(max(v.x, v.y), max(v.z, v.w)));
    }
    amax = simd_max(amax);
    if (tiisg == 0) smem[sgitg] = amax;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sgitg == 0) {
        float m = simd_max(tiisg < NSG ? smem[tiisg] : 0.0f);
        if (tiisg == 0) {
            float sc = (m > 1e-8f) ? (m / 127.0f) : 1.0f;
            s_inv_sc = 1.0f / sc;
            Scales[n] = sc;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv_sc = s_inv_sc;
    for (int i = tiitg; i < D4; i += NT) {
        float4 q = clamp(rint(float4(x4[i]) * inv_sc), -127.0f, 127.0f);
        y4[i] = char4((int8_t)q.x, (int8_t)q.y, (int8_t)q.z, (int8_t)q.w);
    }
}

// Fast 1-simdgroup register LayerNorm & Quant for D == 1280 (zero barriers, zero smem, single pass read)
kernel void m4_layernorm_f16_1280(
    constant LnArgs & args [[buffer(0)]],
    device const float * X [[buffer(1)]],
    device const float * W [[buffer(2)]],
    device const float * B [[buffer(3)]],
    device half * Y [[buffer(4)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]])
{
    const int n = (int)tgpig;
    if (n >= args.N) return;
    device const float4 * x4 = (device const float4 *)(X + (uint64_t)n * 1280);
    device const float4 * w4 = (device const float4 *)W;
    device const float4 * b4 = (device const float4 *)B;
    device half4        * y4 = (device half4 *)(Y + (uint64_t)n * 1280);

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

kernel void m4_layernorm_i8_1280(
    constant LnArgs & args [[buffer(0)]],
    device const float * X [[buffer(1)]],
    device const float * W [[buffer(2)]],
    device const float * B [[buffer(3)]],
    device int8_t * Y [[buffer(4)]],
    device float * Scales [[buffer(5)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]])
{
    const int n = (int)tgpig;
    if (n >= args.N) return;
    device const float4 * x4 = (device const float4 *)(X + (uint64_t)n * 1280);
    device const float4 * w4 = (device const float4 *)W;
    device const float4 * b4 = (device const float4 *)B;
    device char4        * y4 = (device char4 *)(Y + (uint64_t)n * 1280);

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
    float amax = 0.0f;
    #pragma unroll
    for (int k = 0; k < 10; ++k) {
        const int idx = k * 32 + tiisg;
        float4 y = v[k] * inv * w4[idx] + b4[idx];
        v[k] = y;
        float4 av = abs(y);
        amax = max(amax, max(max(av.x, av.y), max(av.z, av.w)));
    }
    const float m = simd_max(amax);
    const float sc = (m > 1e-8f) ? (m / 127.0f) : 1.0f;
    const float inv_sc = 1.0f / sc;
    if (tiisg == 0) Scales[n] = sc;
    #pragma unroll
    for (int k = 0; k < 10; ++k) {
        float4 q = clamp(rint(v[k] * inv_sc), -127.0f, 127.0f);
        y4[k * 32 + tiisg] = char4((int8_t)q.x, (int8_t)q.y, (int8_t)q.z, (int8_t)q.w);
    }
}

kernel void m4_quant_f16_to_i8_1280(
    constant QuantArgs & args [[buffer(0)]],
    device const half * X [[buffer(1)]],
    device int8_t * Y [[buffer(2)]],
    device float * Scales [[buffer(3)]],
    uint tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]])
{
    const int n = (int)tgpig;
    if (n >= args.N) return;
    device const half4 * x4 = (device const half4 *)(X + (uint64_t)n * 1280);
    device char4       * y4 = (device char4 *)(Y + (uint64_t)n * 1280);
    float4 v[10];
    float amax = 0.0f;
    #pragma unroll
    for (int k = 0; k < 10; ++k) {
        float4 x = float4(x4[k * 32 + tiisg]);
        v[k] = x;
        float4 av = abs(x);
        amax = max(amax, max(max(av.x, av.y), max(av.z, av.w)));
    }
    const float m = simd_max(amax);
    const float sc = (m > 1e-8f) ? (m / 127.0f) : 1.0f;
    const float inv_sc = 1.0f / sc;
    if (tiisg == 0) Scales[n] = sc;
    #pragma unroll
    for (int k = 0; k < 10; ++k) {
        float4 q = clamp(rint(v[k] * inv_sc), -127.0f, 127.0f);
        y4[k * 32 + tiisg] = char4((int8_t)q.x, (int8_t)q.y, (int8_t)q.z, (int8_t)q.w);
    }
}

// ============================================================================
// 5. Fused INT8 QKV GEMM -> Head-Contiguous Q, K, V [n_head, n_ctx_pad, 64] F16
// ============================================================================
struct QkvArgs { int n_state, n_head, n_ctx, n_ctx_pad; float q_scale_log2; };

kernel void m4_gemm_qkv_heads_i8(
    constant QkvArgs & args [[buffer(0)]],
    device int8_t * Wqkv [[buffer(1)]],
    device const float * Wsc [[buffer(2)]],
    device const float * Bqkv [[buffer(3)]],
    device int8_t * X [[buffer(4)]],
    device const float * Xsc [[buffer(5)]],
    device half * Qout [[buffer(6)]],
    device half * Kout [[buffer(7)]],
    device half * Vout [[buffer(8)]],
    threadgroup float * shmem [[threadgroup(0)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]])
{
    constexpr int NRA = 64, NRB = 128, NSG = 4;
    const int K = args.n_state;
    const int M = 3 * K;
    const int N = args.n_ctx;
    const int ra = tgpig.y * NRA;
    const int rb = tgpig.x * NRB;
    const int tileM = min(NRA, M - ra);
    const int tileN = min(NRB, N - rb);

    threadgroup float * s_bias = shmem;
    threadgroup float * s_wsc  = s_bias + NRA;
    threadgroup float * s_xsc  = s_wsc + NRA;

    const int head_global = tgpig.y;
    const int which = head_global / args.n_head;
    const int head  = head_global % args.n_head;
    device half * dst_head = (which == 0 ? Qout : (which == 1 ? Kout : Vout))
                           + (uint64_t)head * args.n_ctx_pad * 64;
    const float qmul = (which == 0) ? args.q_scale_log2 : 1.0f;

    if (tiitg < NRA) {
        s_bias[tiitg] = Bqkv[ra + tiitg] * qmul;
        s_wsc[tiitg]  = Wsc[ra + tiitg] * qmul;
    }
    if (tiitg < NRB) s_xsc[tiitg] = (rb + tiitg < N) ? Xsc[rb + tiitg] : 0.0f;

    auto tA = tensor(Wqkv + (uint64_t)ra * K, dextents<int32_t, 2>(K, tileM), array<int, 2>({1, K}));
    auto tB = tensor(X    + (uint64_t)rb * K, dextents<int32_t, 2>(K, tileN), array<int, 2>({1, K}));
    matmul2d<matmul2d_descriptor(NRB, NRA, static_cast<int>(dynamic_extent), false, true, false, matmul2d_descriptor::mode::multiply), execution_simdgroups<NSG>> mm;
    auto cT = mm.get_destination_cooperative_tensor<decltype(tB), decltype(tA), int32_t>();
    mm.run(tB, tA, cT);
    threadgroup_barrier(mem_flags::mem_threadgroup);

    #pragma unroll
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
        if (cT.is_valid_element(i)) {
            auto idx = cT.get_multidimensional_index(i);
            int m_loc = idx[0], n_loc = idx[1];
            int n = rb + n_loc;
            if (m_loc < tileM && n < N) {
                float v = (float)cT[i] * (s_wsc[m_loc] * s_xsc[n_loc]) + s_bias[m_loc];
                dst_head[(uint64_t)n * 64 + m_loc] = (half)v;
            }
        }
    }
}

// ============================================================================
// 6. Metal 4 Head-Contiguous Flash Attention (BQ=64, BC=192, NSG=8)
// ============================================================================
struct FaM4Args { int n_q, n_kv, n_ctx_pad, n_head; };

kernel void m4_flash_attn_heads_f16(
    constant FaM4Args & args [[buffer(0)]],
    device half * Q [[buffer(1)]],
    device half * K [[buffer(2)]],
    device half * V [[buffer(3)]],
    device half * Out [[buffer(4)]],
    threadgroup char * shmem [[threadgroup(0)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiisg [[thread_index_in_simdgroup]],
    ushort sgitg [[simdgroup_index_in_threadgroup]])
{
    constexpr short BQ = 64, BC = 192, NSG = 8, D = 64, NW = 32;
    constexpr short NQ = BQ / NSG;
    constexpr short NC = BC / NW;

    const int head = tgpig.y;
    const int q0 = tgpig.x * BQ;
    const int out_stride = args.n_head * D;
    const uint64_t h_off = (uint64_t)head * args.n_ctx_pad * D;

    threadgroup half  * sp = (threadgroup half *) shmem;
    threadgroup float * sr = (threadgroup float *)(sp + BQ * BC);
    threadgroup int   * sf = (threadgroup int *)(sr + BQ);

    float M[NQ], S[NQ];
    #pragma unroll
    for (short jj = 0; jj < NQ; ++jj) { M[jj] = -1e30f; S[jj] = 0.0f; }

    auto tp = tensor(sp, dextents<int32_t, 2>(BC, BQ));
    matmul2d<matmul2d_descriptor(BQ, BC, D, false, true, false, matmul2d_descriptor::mode::multiply), execution_simdgroups<NSG>> mm_qk;
    matmul2d<matmul2d_descriptor(BQ, D, BC, false, false, false, matmul2d_descriptor::mode::multiply_accumulate), execution_simdgroups<NSG>> mm_pv;

    device half * q_base = Q + h_off;
    device half * k_base = K + h_off;
    device half * v_base = V + h_off;

    const int tileQ = min((int)BQ, args.n_q - q0);
    auto tq = tensor(q_base + (uint64_t)q0 * D, dextents<int32_t, 2>(D, tileQ), array<int, 2>({1, D}));
    auto tv0 = tensor(v_base, dextents<int32_t, 2>(D, BC), array<int, 2>({1, D}));
    auto co = mm_pv.get_destination_cooperative_tensor<decltype(tp), decltype(tv0), float>();
    #pragma unroll
    for (short i = 0; i < co.get_capacity(); ++i) if (co.is_valid_element(i)) co[i] = 0.0f;

    for (int ic = 0; ic < args.n_kv; ic += BC) {
        const bool is_tail = (ic + BC > args.n_kv);
        const int tileK = min((int)BC, args.n_kv - ic);
        auto tk = tensor(k_base + (uint64_t)ic * D, dextents<int32_t, 2>(D, tileK), array<int, 2>({1, D}));
        mm_qk.run(tq, tk, tp);
        threadgroup_barrier(mem_flags::mem_threadgroup);

        int rescaled = 0;
        #pragma unroll
        for (short jj = 0; jj < NQ; ++jj) {
            const short j = jj * NSG + sgitg;
            float s[NC];
            float m = M[jj];
            #pragma unroll
            for (short ii = 0; ii < NC; ++ii) {
                const int col = ic + ii * NW + tiisg;
                float val = (is_tail && col >= args.n_kv) ? -1e30f : (float)sp[j * BC + ii * NW + tiisg];
                s[ii] = val;
                m = max(m, val);
            }
            m = simd_max(m);
            float ms = 1.0f;
            if (m > M[jj] + 11.5f) {
                ms = fast::exp2(M[jj] - m);
                M[jj] = m;
                rescaled = 1;
            }
            float sum = 0.0f;
            #pragma unroll
            for (short ii = 0; ii < NC; ++ii) {
                const int col = ic + ii * NW + tiisg;
                half p = (is_tail && col >= args.n_kv) ? (half)0 : (half)fast::exp2(s[ii] - M[jj]);
                sp[j * BC + ii * NW + tiisg] = p;
                sum += (float)p;
            }
            S[jj] = S[jj] * ms + simd_sum(sum);
            if (tiisg == 0) sr[j] = ms;
        }
        if (tiisg == 0) sf[sgitg] = rescaled;
        threadgroup_barrier(mem_flags::mem_threadgroup);

        if (sf[0] | sf[1] | sf[2] | sf[3] | sf[4] | sf[5] | sf[6] | sf[7]) {
            #pragma unroll
            for (short i = 0; i < co.get_capacity(); ++i) {
                if (co.is_valid_element(i)) co[i] *= sr[co.get_multidimensional_index(i)[1]];
            }
        }
        auto tv = tensor(v_base + (uint64_t)ic * D, dextents<int32_t, 2>(D, tileK), array<int, 2>({1, D}));
        mm_pv.run(tp, tv, co);
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    #pragma unroll
    for (short jj = 0; jj < NQ; ++jj) {
        const short j = jj * NSG + sgitg;
        if (tiisg == 0) sr[j] = S[jj] == 0.0f ? 0.0f : 1.0f / S[jj];
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    #pragma unroll
    for (short i = 0; i < co.get_capacity(); ++i) {
        if (co.is_valid_element(i)) {
            auto idx = co.get_multidimensional_index(i);
            if (idx[1] < tileQ) {
                Out[(uint64_t)(q0 + idx[1]) * out_stride + head * D + idx[0]] = (half)(co[i] * sr[idx[1]]);
            }
        }
    }
}

// ============================================================================
// 7. Fused Linear GEMMs (OutProj INT8, FFN0 INT8+GELU, FFN1 F16+Res, CrossKV F16)
// ============================================================================
struct GemmArgs { int M, N, K, has_bias; };

template<bool USE_I8, int EPILOGUE>
kernel void m4_gemm_fused(
    constant GemmArgs & args [[buffer(0)]],
    device char * W [[buffer(1)]],
    device const float * Wsc [[buffer(2)]],
    device const float * Bias [[buffer(3)]],
    device char * X [[buffer(4)]],
    device const float * Xsc [[buffer(5)]],
    device char * Dst [[buffer(6)]],
    threadgroup float * shmem [[threadgroup(0)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]])
{
    constexpr int NRA = 64, NRB = 128, NSG = 4;
    const int M = args.M, N = args.N, K = args.K;
    const int ra = tgpig.y * NRA;
    const int rb = tgpig.x * NRB;
    const int tileM = min(NRA, M - ra);
    const int tileN = min(NRB, N - rb);

    threadgroup float * s_bias = shmem;
    threadgroup float * s_wsc  = s_bias + NRA;
    threadgroup float * s_xsc  = s_wsc + NRA;
    if (tiitg < NRA) {
        s_bias[tiitg] = (args.has_bias && ra + tiitg < M) ? Bias[ra + tiitg] : 0.0f;
        if constexpr (USE_I8) s_wsc[tiitg] = (ra + tiitg < M) ? Wsc[ra + tiitg] : 0.0f;
    }
    if constexpr (USE_I8) {
        if (tiitg < NRB) s_xsc[tiitg] = (rb + tiitg < N) ? Xsc[rb + tiitg] : 0.0f;
    }

    if constexpr (USE_I8) {
        auto tA = tensor((device int8_t *)W + (uint64_t)ra * K, dextents<int32_t, 2>(K, tileM), array<int, 2>({1, K}));
        auto tB = tensor((device int8_t *)X + (uint64_t)rb * K, dextents<int32_t, 2>(K, tileN), array<int, 2>({1, K}));
        matmul2d<matmul2d_descriptor(NRB, NRA, static_cast<int>(dynamic_extent), false, true, false, matmul2d_descriptor::mode::multiply), execution_simdgroups<NSG>> mm;
        auto cT = mm.template get_destination_cooperative_tensor<decltype(tB), decltype(tA), int32_t>();
        mm.run(tB, tA, cT);
        threadgroup_barrier(mem_flags::mem_threadgroup);
        #pragma unroll
        for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
            if (cT.is_valid_element(i)) {
                auto idx = cT.get_multidimensional_index(i);
                int m = ra + idx[0], n = rb + idx[1];
                if (m < M && n < N) {
                    float v = (float)cT[i] * (s_wsc[idx[0]] * s_xsc[idx[1]]) + s_bias[idx[0]];
                    if constexpr (EPILOGUE == 0) {
                        ((device float *)Dst)[(uint64_t)n * M + m] += v;
                    } else {
                        ((device half *)Dst)[(uint64_t)n * M + m] = (half)fast_gelu(v);
                    }
                }
            }
        }
    } else {
        auto tA = tensor((device half *)W + (uint64_t)ra * K, dextents<int32_t, 2>(K, tileM), array<int, 2>({1, K}));
        auto tB = tensor((device half *)X + (uint64_t)rb * K, dextents<int32_t, 2>(K, tileN), array<int, 2>({1, K}));
        matmul2d<matmul2d_descriptor(NRB, NRA, static_cast<int>(dynamic_extent), false, true, false, matmul2d_descriptor::mode::multiply), execution_simdgroups<NSG>> mm;
        auto cT = mm.template get_destination_cooperative_tensor<decltype(tB), decltype(tA), float>();
        mm.run(tB, tA, cT);
        threadgroup_barrier(mem_flags::mem_threadgroup);
        if constexpr (EPILOGUE == 0) {
            auto resT = mm.template get_destination_cooperative_tensor<decltype(tB), decltype(tA), float>();
            auto tD = tensor((device float *)Dst + (uint64_t)rb * M + ra, dextents<int32_t, 2>(tileM, tileN), array<int, 2>({1, M}));
            resT.load(tD);
            #pragma unroll
            for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
                if (cT.is_valid_element(i)) {
                    auto idx = cT.get_multidimensional_index(i);
                    resT[i] += cT[i] + s_bias[idx[0]];
                }
            }
            resT.store(tD);
        } else {
            #pragma unroll
            for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
                if (cT.is_valid_element(i)) {
                    auto idx = cT.get_multidimensional_index(i);
                    int m = ra + idx[0], n = rb + idx[1];
                    if (m < M && n < N) {
                        ((device half *)Dst)[(uint64_t)n * M + m] = (half)(cT[i] + s_bias[idx[0]]);
                    }
                }
            }
        }
    }
}

struct CrossHeadArgs { int n_state, n_head, n_ctx, n_ctx_pad, has_bias; };

kernel void m4_gemm_cross_heads_f16(
    constant CrossHeadArgs & args [[buffer(0)]],
    device half        * W    [[buffer(1)]],
    device const float * Bias [[buffer(2)]],
    device half        * X    [[buffer(3)]],
    device half        * Out  [[buffer(4)]],
    threadgroup float  * s_bias [[threadgroup(0)]],
    uint2 tgpig [[threadgroup_position_in_grid]],
    ushort tiitg [[thread_index_in_threadgroup]])
{
    constexpr int NRA = 64, NRB = 128, NSG = 4;
    const int K = args.n_state;
    const int N = args.n_ctx;
    const int head = (int)tgpig.y;
    const int ra = head * NRA;
    const int rb = (int)tgpig.x * NRB;
    const int tileM = min(NRA, K - ra);
    const int tileN = min(NRB, N - rb);

    if (tiitg < NRA) s_bias[tiitg] = (args.has_bias && ra + tiitg < K) ? Bias[ra + tiitg] : 0.0f;

    auto tA = tensor(W + (uint64_t)ra * K, dextents<int32_t, 2>(K, tileM), array<int, 2>({1, K}));
    auto tB = tensor(X + (uint64_t)rb * K, dextents<int32_t, 2>(K, tileN), array<int, 2>({1, K}));
    matmul2d<matmul2d_descriptor(NRB, NRA, static_cast<int>(dynamic_extent), false, true, false, matmul2d_descriptor::mode::multiply), execution_simdgroups<NSG>> mm;
    auto cT = mm.get_destination_cooperative_tensor<decltype(tB), decltype(tA), float>();
    mm.run(tB, tA, cT);
    threadgroup_barrier(mem_flags::mem_threadgroup);

    device half * dst_head = Out + (uint64_t)head * args.n_ctx_pad * 64;
    #pragma unroll
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
        if (cT.is_valid_element(i)) {
            auto idx = cT.get_multidimensional_index(i);
            int m_loc = idx[0], n_loc = idx[1];
            int n = rb + n_loc;
            if (m_loc < tileM && n < N) {
                dst_head[(uint64_t)n * 64 + m_loc] = (half)(cT[i] + s_bias[m_loc]);
            }
        }
    }
}

template [[host_name("m4_gemm_res_i8")]]    kernel void m4_gemm_fused<true,  0>(constant GemmArgs &, device char *, device const float *, device const float *, device char *, device const float *, device char *, threadgroup float *, uint2, ushort);
template [[host_name("m4_gemm_gelu_i8")]]   kernel void m4_gemm_fused<true,  1>(constant GemmArgs &, device char *, device const float *, device const float *, device char *, device const float *, device char *, threadgroup float *, uint2, ushort);
template [[host_name("m4_gemm_res_f16")]]   kernel void m4_gemm_fused<false, 0>(constant GemmArgs &, device char *, device const float *, device const float *, device char *, device const float *, device char *, threadgroup float *, uint2, ushort);
template [[host_name("m4_gemm_out16_f16")]] kernel void m4_gemm_fused<false, 2>(constant GemmArgs &, device char *, device const float *, device const float *, device char *, device const float *, device char *, threadgroup float *, uint2, ushort);
)";

struct EncLayerBufs {
    id<MTLBuffer> attn_ln_w, attn_ln_b;
    id<MTLBuffer> qkv_w, qkv_wsc, qkv_b;
    id<MTLBuffer> out_w, out_wsc, out_b;
    id<MTLBuffer> mlp_ln_w, mlp_ln_b;
    id<MTLBuffer> ffn0_w, ffn0_wsc, ffn0_b;
    id<MTLBuffer> ffn1_w, ffn1_b;
};

struct CrossLayerBufs {
    id<MTLBuffer> k_w, v_w, v_b;
};

static void read_tensor_f32(const struct ggml_tensor * t, std::vector<float> & out) {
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

static id<MTLBuffer> make_f32_buf(id<MTLDevice> dev, const std::vector<float> & v) {
    if (v.empty()) return nil;
    return [dev newBufferWithBytes:v.data() length:v.size() * sizeof(float) options:MTLResourceStorageModeShared];
}

static id<MTLBuffer> make_f16_buf(id<MTLDevice> dev, const std::vector<float> & v) {
    if (v.empty()) return nil;
    id<MTLBuffer> buf = [dev newBufferWithLength:v.size() * sizeof(__fp16) options:MTLResourceStorageModeShared];
    if (!buf || !buf.contents) return nil;
    __fp16 * dst = (__fp16 *)buf.contents;
    const float * src = v.data();
    const size_t n = v.size();
    const size_t chunks = 16;
    const size_t per = (n + chunks - 1) / chunks;
    dispatch_apply(chunks, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^(size_t c) {
        size_t i0 = c * per;
        size_t i1 = std::min(n, i0 + per);
        for (size_t i = i0; i < i1; ++i) dst[i] = (__fp16)src[i];
    });
    return buf;
}

static id<MTLBuffer> make_f16_buf_from_tensor(id<MTLDevice> dev, const struct ggml_tensor * t, std::vector<float> & scratch) {
    if (t->type == GGML_TYPE_F16 && ggml_is_contiguous(t)) {
        const size_t bytes = ggml_nbytes(t);
        id<MTLBuffer> buf = [dev newBufferWithLength:bytes options:MTLResourceStorageModeShared];
        if (!buf || !buf.contents) return nil;
        ggml_backend_tensor_get(t, buf.contents, 0, bytes);
        return buf;
    }
    read_tensor_f32(t, scratch);
    return make_f16_buf(dev, scratch);
}

static bool make_i8_row_bufs(id<MTLDevice> dev, const float * src, int M, int K,
                             __strong id<MTLBuffer> & w_buf, __strong id<MTLBuffer> & sc_buf) {
    w_buf = [dev newBufferWithLength:(size_t)M * (size_t)K options:MTLResourceStorageModeShared];
    sc_buf = [dev newBufferWithLength:(size_t)M * sizeof(float) options:MTLResourceStorageModeShared];
    if (!w_buf || !w_buf.contents || !sc_buf || !sc_buf.contents) {
        w_buf = nil;
        sc_buf = nil;
        return false;
    }
    int8_t * qw = (int8_t *)w_buf.contents;
    float * sc = (float *)sc_buf.contents;
    dispatch_apply((size_t)M, dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^(size_t m) {
        const float * row = src + m * K;
        float amax = 0.0f;
        for (int k = 0; k < K; ++k) { float a = fabsf(row[k]); if (a > amax) amax = a; }
        float s = amax > 1e-8f ? amax / 127.0f : 1.0f;
        float inv = 1.0f / s;
        sc[m] = s;
        int8_t * dst = qw + m * K;
        for (int k = 0; k < K; ++k) {
            int q = (int)lrintf(row[k] * inv);
            dst[k] = (int8_t)(q > 127 ? 127 : (q < -127 ? -127 : q));
        }
    });
    return true;
}

// Match ggml-metal-device.m: hardware Metal 4 tensor accelerators start on Apple M5 / A19.
// Pre-M5 Apple Silicon Macs on macOS 26 report MTLGPUFamilyMetal4 but fall back to slower
// software/simdgroup emulation inside mpp::tensor_ops, so keep them on the ggml encoder.
static bool device_has_metal4_tensor_accel(id<MTLDevice> dev) {
    if (getenv("GGML_METAL_TENSOR_ENABLE") != nullptr) return true;
    NSString * name = [dev name];
    const char * s = name ? name.UTF8String : nullptr;
    if (!s) return false;
    for (const char * p = s; *p; ++p) {
        if ((p == s || p[-1] == ' ') && (*p == 'M' || *p == 'A') && p[1] >= '0' && p[1] <= '9') {
            int gen = atoi(p + 1);
            if (*p == 'M' && gen >= 5) return true;
            if (*p == 'A' && gen >= 19) return true;
        }
    }
    return false;
}

static bool compile_pso(id<MTLDevice> dev, id<MTLLibrary> lib, NSString * name, __strong id<MTLComputePipelineState> & out) {
    id<MTLFunction> fn = [lib newFunctionWithName:name];
    if (!fn) { fprintf(stderr, "whisper_metal4: missing shader %s\n", name.UTF8String); return false; }
    NSError * err = nil;
    out = [dev newComputePipelineStateWithFunction:fn error:&err];
    if (!out) { fprintf(stderr, "whisper_metal4: PSO failed for %s: %s\n", name.UTF8String, err.localizedDescription.UTF8String); return false; }
    return true;
}

} // namespace

struct whisper_metal4_weights {
    id<MTLDevice> dev = nil;
    id<MTLLibrary> lib = nil;

    id<MTLComputePipelineState> pso_conv1_im2col = nil;
    id<MTLComputePipelineState> pso_conv1_gemm = nil;
    id<MTLComputePipelineState> pso_conv2_gemm = nil;
    id<MTLComputePipelineState> pso_ln_f16 = nil;
    id<MTLComputePipelineState> pso_ln_f16_1280 = nil;
    id<MTLComputePipelineState> pso_ln_i8 = nil;
    id<MTLComputePipelineState> pso_ln_i8_1280 = nil;
    id<MTLComputePipelineState> pso_quant_i8 = nil;
    id<MTLComputePipelineState> pso_quant_i8_1280 = nil;
    id<MTLComputePipelineState> pso_qkv_i8 = nil;
    id<MTLComputePipelineState> pso_fa_f16 = nil;
    id<MTLComputePipelineState> pso_res_i8 = nil;
    id<MTLComputePipelineState> pso_res_f16 = nil;
    id<MTLComputePipelineState> pso_gelu_i8 = nil;
    id<MTLComputePipelineState> pso_out16_f16 = nil;
    id<MTLComputePipelineState> pso_cross_heads_f16 = nil;

    int n_mels = 0, n_audio_ctx = 0, n_ctx_pad = 0, n_state = 0, n_head = 0, n_audio_layer = 0, n_text_layer = 0;
    float eps = 1e-5f;

    id<MTLBuffer> e_conv_1_w = nil, e_conv_1_b = nil;
    id<MTLBuffer> e_conv_2_w = nil, e_conv_2_b = nil;
    id<MTLBuffer> e_pe = nil, e_ln_w = nil, e_ln_b = nil;

    std::vector<EncLayerBufs> layers;
    std::vector<CrossLayerBufs> cross;
};

struct whisper_metal4_context {
    const whisper_metal4_weights * w = nullptr;
    id<MTLCommandQueue> queue = nil;

    id<MTLBuffer> buf_mel = nil;
    id<MTLBuffer> buf_h1pad = nil;
    id<MTLBuffer> buf_x = nil;
    id<MTLBuffer> buf_xnorm = nil;
    id<MTLBuffer> buf_xsc = nil;
    id<MTLBuffer> buf_q = nil, buf_k = nil, buf_v = nil;
    // Shared scratch buffer (aliased across non-overlapping phases: Conv1 col1, Self-Attn out, FFN mid)
    id<MTLBuffer> buf_ffn_mid = nil;
    // Lazily allocated only if ggml cross-KV fallback path is ever called without Metal decoder
    id<MTLBuffer> buf_kv_k_tmp = nil, buf_kv_v_tmp = nil;
    id<MTLBuffer> buf_dummy = nil;
    int last_h1pad_ctx = -1;
};

extern "C" struct whisper_metal4_weights * whisper_metal4_weights_init(const struct whisper_metal4_model_desc * desc) {
    if (!desc) return nullptr;
    if (getenv("VOX_M4_DISABLE") != nullptr) return nullptr;
    if (desc->n_audio_state % 64 != 0 || (desc->n_audio_state / desc->n_audio_head) != 64) return nullptr;
    if (desc->n_audio_state > 4096) return nullptr;

    @autoreleasepool {
        // Metal 4 (MTLGPUFamilyMetal4 / MTLLanguageVersion4_0 / mpp::tensor_ops) requires macOS 26+.
        if ([[NSProcessInfo processInfo] operatingSystemVersion].majorVersion < 26) return nullptr;

        id<MTLDevice> dev = MTLCreateSystemDefaultDevice();
        if (!dev || ![dev supportsFamily:(MTLGPUFamily)kMTLGPUFamilyMetal4]) return nullptr;
        if (!device_has_metal4_tensor_accel(dev)) return nullptr;

        MTLCompileOptions * opts = [MTLCompileOptions new];
        opts.languageVersion = (MTLLanguageVersion)kMTLLanguageVersion4_0;
        NSError * err = nil;
        id<MTLLibrary> lib = [dev newLibraryWithSource:kMetal4WhisperShaders options:opts error:&err];
        if (!lib) {
            fprintf(stderr, "whisper_metal4: compile failed: %s\n", err.localizedDescription.UTF8String);
            return nullptr;
        }

        auto * w = new whisper_metal4_weights();
        w->dev = dev;
        w->lib = lib;
        w->n_mels = desc->n_mels;
        w->n_audio_ctx = desc->n_audio_ctx;
        w->n_ctx_pad = ((desc->n_audio_ctx + 255) / 256) * 256;
        w->n_state = desc->n_audio_state;
        w->n_head = desc->n_audio_head;
        w->n_audio_layer = desc->n_audio_layer;
        w->n_text_layer = desc->n_text_layer;
        w->eps = desc->eps;

        bool ok =
            compile_pso(dev, lib, @"m4_conv1_im2col", w->pso_conv1_im2col) &&
            compile_pso(dev, lib, @"m4_conv1_gemm_gelu", w->pso_conv1_gemm) &&
            compile_pso(dev, lib, @"m4_conv2_gemm_gelu_pe", w->pso_conv2_gemm) &&
            compile_pso(dev, lib, @"m4_layernorm_f16", w->pso_ln_f16) &&
            compile_pso(dev, lib, @"m4_layernorm_f16_1280", w->pso_ln_f16_1280) &&
            compile_pso(dev, lib, @"m4_layernorm_i8", w->pso_ln_i8) &&
            compile_pso(dev, lib, @"m4_layernorm_i8_1280", w->pso_ln_i8_1280) &&
            compile_pso(dev, lib, @"m4_quant_f16_to_i8", w->pso_quant_i8) &&
            compile_pso(dev, lib, @"m4_quant_f16_to_i8_1280", w->pso_quant_i8_1280) &&
            compile_pso(dev, lib, @"m4_gemm_qkv_heads_i8", w->pso_qkv_i8) &&
            compile_pso(dev, lib, @"m4_flash_attn_heads_f16", w->pso_fa_f16) &&
            compile_pso(dev, lib, @"m4_gemm_res_i8", w->pso_res_i8) &&
            compile_pso(dev, lib, @"m4_gemm_res_f16", w->pso_res_f16) &&
            compile_pso(dev, lib, @"m4_gemm_gelu_i8", w->pso_gelu_i8) &&
            compile_pso(dev, lib, @"m4_gemm_out16_f16", w->pso_out16_f16) &&
            compile_pso(dev, lib, @"m4_gemm_cross_heads_f16", w->pso_cross_heads_f16);
        if (!ok) { whisper_metal4_weights_free(w); return nullptr; }

        const int S = w->n_state;
        std::vector<float> tmp, tmp2, tmp3;

        w->e_conv_1_w = make_f16_buf_from_tensor(dev, desc->e_conv_1_w, tmp);
        read_tensor_f32(desc->e_conv_1_b, tmp); w->e_conv_1_b = make_f32_buf(dev, tmp);

        read_tensor_f32(desc->e_conv_2_w, tmp);
        tmp2.resize((size_t)3 * S * S);
        for (int oc = 0; oc < S; ++oc)
            for (int ic = 0; ic < S; ++ic)
                for (int k = 0; k < 3; ++k)
                    tmp2[(size_t)k * S * S + (size_t)oc * S + ic] = tmp[((size_t)oc * S + ic) * 3 + k];
        w->e_conv_2_w = make_f16_buf(dev, tmp2);
        read_tensor_f32(desc->e_conv_2_b, tmp); w->e_conv_2_b = make_f32_buf(dev, tmp);
        read_tensor_f32(desc->e_pe, tmp);       w->e_pe = make_f32_buf(dev, tmp);
        read_tensor_f32(desc->e_ln_w, tmp);     w->e_ln_w = make_f32_buf(dev, tmp);
        read_tensor_f32(desc->e_ln_b, tmp);     w->e_ln_b = make_f32_buf(dev, tmp);
        if (!w->e_conv_1_w || !w->e_conv_1_b || !w->e_conv_2_w || !w->e_conv_2_b ||
            !w->e_pe || !w->e_ln_w || !w->e_ln_b) {
            whisper_metal4_weights_free(w);
            return nullptr;
        }

        // Hybrid precision: QKV, OutProj, and FFN0 in per-row INT8 (2x Metal 4 tensor throughput);
        // FFN1 stays F16 to preserve GELU outlier channels (notably layer 20 in Whisper v3 Turbo).
        w->layers.resize(w->n_audio_layer);
        std::vector<float> qkv_w;
        for (int il = 0; il < w->n_audio_layer; ++il) {
            const auto & src = desc->enc_layers[il];
            auto & dst = w->layers[il];

            read_tensor_f32(src.attn_ln_0_w, tmp); dst.attn_ln_w = make_f32_buf(dev, tmp);
            read_tensor_f32(src.attn_ln_0_b, tmp); dst.attn_ln_b = make_f32_buf(dev, tmp);

            read_tensor_f32(src.attn_q_w, tmp);
            read_tensor_f32(src.attn_k_w, tmp2);
            read_tensor_f32(src.attn_v_w, tmp3);
            qkv_w.clear();
            qkv_w.reserve(tmp.size() * 3);
            qkv_w.insert(qkv_w.end(), tmp.begin(), tmp.end());
            qkv_w.insert(qkv_w.end(), tmp2.begin(), tmp2.end());
            qkv_w.insert(qkv_w.end(), tmp3.begin(), tmp3.end());
            if (!make_i8_row_bufs(dev, qkv_w.data(), 3 * S, S, dst.qkv_w, dst.qkv_wsc)) {
                whisper_metal4_weights_free(w);
                return nullptr;
            }

            read_tensor_f32(src.attn_q_b, tmp);
            read_tensor_f32(src.attn_v_b, tmp3);
            std::vector<float> qkv_b((size_t)3 * S, 0.0f);
            memcpy(qkv_b.data(), tmp.data(), (size_t)S * sizeof(float));
            memcpy(qkv_b.data() + 2 * S, tmp3.data(), (size_t)S * sizeof(float));
            dst.qkv_b = make_f32_buf(dev, qkv_b);

            read_tensor_f32(src.attn_ln_1_w, tmp);
            if (!make_i8_row_bufs(dev, tmp.data(), S, S, dst.out_w, dst.out_wsc)) {
                whisper_metal4_weights_free(w);
                return nullptr;
            }
            read_tensor_f32(src.attn_ln_1_b, tmp); dst.out_b = make_f32_buf(dev, tmp);

            read_tensor_f32(src.mlp_ln_w, tmp); dst.mlp_ln_w = make_f32_buf(dev, tmp);
            read_tensor_f32(src.mlp_ln_b, tmp); dst.mlp_ln_b = make_f32_buf(dev, tmp);

            read_tensor_f32(src.mlp_0_w, tmp);
            if (!make_i8_row_bufs(dev, tmp.data(), 4 * S, S, dst.ffn0_w, dst.ffn0_wsc)) {
                whisper_metal4_weights_free(w);
                return nullptr;
            }
            read_tensor_f32(src.mlp_0_b, tmp); dst.ffn0_b = make_f32_buf(dev, tmp);

            dst.ffn1_w = make_f16_buf_from_tensor(dev, src.mlp_1_w, tmp);
            read_tensor_f32(src.mlp_1_b, tmp); dst.ffn1_b = make_f32_buf(dev, tmp);

            if (!dst.attn_ln_w || !dst.attn_ln_b || !dst.qkv_b || !dst.out_b ||
                !dst.mlp_ln_w || !dst.mlp_ln_b || !dst.ffn0_b || !dst.ffn1_w || !dst.ffn1_b) {
                whisper_metal4_weights_free(w);
                return nullptr;
            }
        }

        const float Kscale = powf(float(S / w->n_head), -0.25f);
        w->cross.resize(w->n_text_layer);
        for (int il = 0; il < w->n_text_layer; ++il) {
            const auto & src = desc->cross_layers[il];
            auto & dst = w->cross[il];
            read_tensor_f32(src.cross_attn_k_w, tmp);
            for (float & v : tmp) v *= Kscale;
            dst.k_w = make_f16_buf(dev, tmp);
            dst.v_w = make_f16_buf_from_tensor(dev, src.cross_attn_v_w, tmp);
            read_tensor_f32(src.cross_attn_v_b, tmp); dst.v_b = make_f32_buf(dev, tmp);
            if (!dst.k_w || !dst.v_w || !dst.v_b) {
                whisper_metal4_weights_free(w);
                return nullptr;
            }
        }

        return w;
    }
}

extern "C" void whisper_metal4_weights_free(struct whisper_metal4_weights * weights) {
    if (!weights) return;
    @autoreleasepool { delete weights; }
}

extern "C" void * whisper_metal4_weights_get_device(const struct whisper_metal4_weights * weights) {
    return weights ? (__bridge void *)weights->dev : nullptr;
}

extern "C" struct whisper_metal4_context * whisper_metal4_state_init(const struct whisper_metal4_weights * weights) {
    if (!weights) return nullptr;
    @autoreleasepool {
        auto * ctx = new whisper_metal4_context();
        ctx->w = weights;
        ctx->queue = [weights->dev newCommandQueue];
        if (!ctx->queue) { delete ctx; return nullptr; }

        id<MTLDevice> dev = weights->dev;
        const size_t S = (size_t)weights->n_state;
        const size_t N = (size_t)weights->n_audio_ctx;
        const size_t Npad = (size_t)weights->n_ctx_pad;

        const size_t col1_bytes = (2 * N) * (size_t)weights->n_mels * 3 * sizeof(__fp16);
        const size_t ffn_bytes  = N * (4 * S) * sizeof(__fp16);

        ctx->buf_mel     = [dev newBufferWithLength:(size_t)weights->n_mels * (2 * N) * sizeof(float) options:MTLResourceStorageModeShared];
        ctx->buf_h1pad   = [dev newBufferWithLength:(2 * N + 2) * S * sizeof(__fp16) options:MTLResourceStorageModeShared];
        ctx->buf_x       = [dev newBufferWithLength:N * S * sizeof(float) options:MTLResourceStorageModePrivate];
        ctx->buf_xnorm   = [dev newBufferWithLength:N * S * sizeof(__fp16) options:MTLResourceStorageModePrivate];
        ctx->buf_xsc     = [dev newBufferWithLength:N * sizeof(float) options:MTLResourceStorageModePrivate];
        ctx->buf_q       = [dev newBufferWithLength:(size_t)weights->n_head * Npad * 64 * sizeof(__fp16) options:MTLResourceStorageModePrivate];
        ctx->buf_k       = [dev newBufferWithLength:(size_t)weights->n_head * Npad * 64 * sizeof(__fp16) options:MTLResourceStorageModePrivate];
        ctx->buf_v       = [dev newBufferWithLength:(size_t)weights->n_head * Npad * 64 * sizeof(__fp16) options:MTLResourceStorageModePrivate];
        ctx->buf_ffn_mid = [dev newBufferWithLength:std::max(ffn_bytes, col1_bytes) options:MTLResourceStorageModePrivate];
        ctx->buf_dummy   = [dev newBufferWithLength:64 options:MTLResourceStorageModePrivate];
        if (!ctx->buf_mel || !ctx->buf_mel.contents || !ctx->buf_h1pad || !ctx->buf_h1pad.contents ||
            !ctx->buf_x || !ctx->buf_xnorm || !ctx->buf_xsc || !ctx->buf_q || !ctx->buf_k ||
            !ctx->buf_v || !ctx->buf_ffn_mid || !ctx->buf_dummy) {
            whisper_metal4_state_free(ctx);
            return nullptr;
        }
        memset(ctx->buf_h1pad.contents, 0, ctx->buf_h1pad.length);
        ctx->last_h1pad_ctx = weights->n_audio_ctx;
        return ctx;
    }
}

extern "C" void whisper_metal4_state_free(struct whisper_metal4_context * ctx) {
    if (!ctx) return;
    @autoreleasepool { delete ctx; }
}

extern "C" void * whisper_metal4_state_get_queue(struct whisper_metal4_context * ctx) {
    return ctx ? (__bridge void *)ctx->queue : nullptr;
}

extern "C" bool whisper_metal4_encode_with_cross(
    struct whisper_metal4_context * ctx,
    const float * mel_in,
    int n_ctx,
    struct ggml_tensor * kv_cross_k_out,
    struct ggml_tensor * kv_cross_v_out,
    struct whisper_metal_dec_context * dec_ctx)
{
    if (dec_ctx != nullptr) {
        whisper_metal_dec_mark_cross_valid(dec_ctx, 0);
    }
    if (!ctx || !ctx->w || !mel_in) return false;
    if (!dec_ctx && (!kv_cross_k_out || !kv_cross_v_out)) return false;
    const whisper_metal4_weights * w = ctx->w;
    if (n_ctx <= 0 || n_ctx > w->n_audio_ctx) return false;

    @autoreleasepool {
        const int S = w->n_state;
        const int N = n_ctx;
        const int n_len = 2 * N;
        const bool fast_1280 = (S == 1280);

        memcpy(ctx->buf_mel.contents, mel_in, (size_t)w->n_mels * n_len * sizeof(float));
        if (ctx->last_h1pad_ctx != N) {
            __fp16 * h1 = (__fp16 *)ctx->buf_h1pad.contents;
            memset(h1, 0, (size_t)S * sizeof(__fp16));
            memset(h1 + (size_t)(n_len + 1) * S, 0, (size_t)S * sizeof(__fp16));
            ctx->last_h1pad_ctx = N;
        }

        id<MTLCommandBuffer> cb = [ctx->queue commandBufferWithUnretainedReferences];
        id<MTLComputeCommandEncoder> enc = cb ? [cb computeCommandEncoder] : nil;
        if (!cb || !enc) return false;

        constexpr size_t smem_sc   = (64 + 64 + 128) * 4;
        constexpr size_t smem_fa16 = (size_t)64 * 192 * 2 + 64 * 4 + 64;

        // 1. Conv1 im2col (reuses buf_ffn_mid as col1)
        {
            struct { int n_mels, n_len; } a{w->n_mels, n_len};
            [enc setComputePipelineState:w->pso_conv1_im2col];
            [enc setBytes:&a length:sizeof(a) atIndex:0];
            [enc setBuffer:ctx->buf_mel offset:0 atIndex:1];
            [enc setBuffer:ctx->buf_ffn_mid offset:0 atIndex:2];
            [enc dispatchThreads:MTLSizeMake(w->n_mels, n_len, 1) threadsPerThreadgroup:MTLSizeMake(16, 16, 1)];
        }
        // 2. Conv1 GEMM + GELU
        {
            struct { int M, N, K; } a{S, n_len, w->n_mels * 3};
            [enc setComputePipelineState:w->pso_conv1_gemm];
            [enc setBytes:&a length:sizeof(a) atIndex:0];
            [enc setBuffer:w->e_conv_1_w offset:0 atIndex:1];
            [enc setBuffer:ctx->buf_ffn_mid offset:0 atIndex:2];
            [enc setBuffer:w->e_conv_1_b offset:0 atIndex:3];
            [enc setBuffer:ctx->buf_h1pad offset:0 atIndex:4];
            [enc setThreadgroupMemoryLength:64 * 4 atIndex:0];
            [enc dispatchThreadgroups:MTLSizeMake((n_len + 127) / 128, (S + 63) / 64, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
        }
        // 3. Conv2 3-tap GEMM + GELU + PE
        {
            struct { int M, N, K; } a{S, N, S};
            [enc setComputePipelineState:w->pso_conv2_gemm];
            [enc setBytes:&a length:sizeof(a) atIndex:0];
            [enc setBuffer:w->e_conv_2_w offset:0 atIndex:1];
            [enc setBuffer:ctx->buf_h1pad offset:0 atIndex:2];
            [enc setBuffer:w->e_conv_2_b offset:0 atIndex:3];
            [enc setBuffer:w->e_pe offset:0 atIndex:4];
            [enc setBuffer:ctx->buf_x offset:0 atIndex:5];
            [enc setThreadgroupMemoryLength:64 * 4 atIndex:0];
            [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, (S + 63) / 64, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
        }

        const float q_scale_log2 = (1.0f / sqrtf(64.0f)) * 1.4426950408889634f;

        for (int il = 0; il < w->n_audio_layer; ++il) {
            const auto & L = w->layers[il];

            // 4a. Attn LN -> INT8
            {
                struct { int D, N; float eps; } a{S, N, w->eps};
                [enc setComputePipelineState:(fast_1280 ? w->pso_ln_i8_1280 : w->pso_ln_i8)];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:ctx->buf_x offset:0 atIndex:1];
                [enc setBuffer:L.attn_ln_w offset:0 atIndex:2];
                [enc setBuffer:L.attn_ln_b offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_xsc offset:0 atIndex:5];
                [enc dispatchThreadgroups:MTLSizeMake(N, 1, 1) threadsPerThreadgroup:MTLSizeMake(fast_1280 ? 32 : 256, 1, 1)];
            }
            // 4b. Fused QKV INT8 -> Head-contiguous F16 Q, K, V
            {
                struct { int n_state, n_head, n_ctx, n_ctx_pad; float q_scale_log2; } a{S, w->n_head, N, w->n_ctx_pad, q_scale_log2};
                [enc setComputePipelineState:w->pso_qkv_i8];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:L.qkv_w offset:0 atIndex:1];
                [enc setBuffer:L.qkv_wsc offset:0 atIndex:2];
                [enc setBuffer:L.qkv_b offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_xsc offset:0 atIndex:5];
                [enc setBuffer:ctx->buf_q offset:0 atIndex:6];
                [enc setBuffer:ctx->buf_k offset:0 atIndex:7];
                [enc setBuffer:ctx->buf_v offset:0 atIndex:8];
                [enc setThreadgroupMemoryLength:smem_sc atIndex:0];
                [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, 3 * w->n_head, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
            }
            // 4c. Flash Attention (writes attn_out into buf_ffn_mid)
            {
                struct { int n_q, n_kv, n_ctx_pad, n_head; } a{N, N, w->n_ctx_pad, w->n_head};
                [enc setComputePipelineState:w->pso_fa_f16];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:ctx->buf_q offset:0 atIndex:1];
                [enc setBuffer:ctx->buf_k offset:0 atIndex:2];
                [enc setBuffer:ctx->buf_v offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_ffn_mid offset:0 atIndex:4];
                [enc setThreadgroupMemoryLength:smem_fa16 atIndex:0];
                [enc dispatchThreadgroups:MTLSizeMake((N + 63) / 64, w->n_head, 1) threadsPerThreadgroup:MTLSizeMake(32, 8, 1)];
            }
            // 4d. Quantize attn_out -> INT8 + OutProj residual
            {
                struct { int D, N; } qa{S, N};
                [enc setComputePipelineState:(fast_1280 ? w->pso_quant_i8_1280 : w->pso_quant_i8)];
                [enc setBytes:&qa length:sizeof(qa) atIndex:0];
                [enc setBuffer:ctx->buf_ffn_mid offset:0 atIndex:1];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:2];
                [enc setBuffer:ctx->buf_xsc offset:0 atIndex:3];
                [enc dispatchThreadgroups:MTLSizeMake(N, 1, 1) threadsPerThreadgroup:MTLSizeMake(fast_1280 ? 32 : 256, 1, 1)];

                struct { int M, N, K, has_bias; } a{S, N, S, 1};
                [enc setComputePipelineState:w->pso_res_i8];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:L.out_w offset:0 atIndex:1];
                [enc setBuffer:L.out_wsc offset:0 atIndex:2];
                [enc setBuffer:L.out_b offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_xsc offset:0 atIndex:5];
                [enc setBuffer:ctx->buf_x offset:0 atIndex:6];
                [enc setThreadgroupMemoryLength:smem_sc atIndex:0];
                [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, (S + 63) / 64, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
            }
            // 4e. MLP LN -> INT8
            {
                struct { int D, N; float eps; } a{S, N, w->eps};
                [enc setComputePipelineState:(fast_1280 ? w->pso_ln_i8_1280 : w->pso_ln_i8)];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:ctx->buf_x offset:0 atIndex:1];
                [enc setBuffer:L.mlp_ln_w offset:0 atIndex:2];
                [enc setBuffer:L.mlp_ln_b offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_xsc offset:0 atIndex:5];
                [enc dispatchThreadgroups:MTLSizeMake(N, 1, 1) threadsPerThreadgroup:MTLSizeMake(fast_1280 ? 32 : 256, 1, 1)];
            }
            // 4f. FFN0 INT8 + bias + GELU -> buf_ffn_mid F16
            {
                struct { int M, N, K, has_bias; } a{4 * S, N, S, 1};
                [enc setComputePipelineState:w->pso_gelu_i8];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:L.ffn0_w offset:0 atIndex:1];
                [enc setBuffer:L.ffn0_wsc offset:0 atIndex:2];
                [enc setBuffer:L.ffn0_b offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_xsc offset:0 atIndex:5];
                [enc setBuffer:ctx->buf_ffn_mid offset:0 atIndex:6];
                [enc setThreadgroupMemoryLength:smem_sc atIndex:0];
                [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, (4 * S + 63) / 64, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
            }
            // 4g. FFN1 F16 + bias + residual -> buf_x F32
            {
                struct { int M, N, K, has_bias; } a{S, N, 4 * S, 1};
                [enc setComputePipelineState:w->pso_res_f16];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:L.ffn1_w offset:0 atIndex:1];
                [enc setBuffer:ctx->buf_dummy offset:0 atIndex:2];
                [enc setBuffer:L.ffn1_b offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_ffn_mid offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_dummy offset:0 atIndex:5];
                [enc setBuffer:ctx->buf_x offset:0 atIndex:6];
                [enc setThreadgroupMemoryLength:smem_sc atIndex:0];
                [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, (S + 63) / 64, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
            }
        }

        // 5. Final LN -> F16
        {
            struct { int D, N; float eps; } a{S, N, w->eps};
            [enc setComputePipelineState:(fast_1280 ? w->pso_ln_f16_1280 : w->pso_ln_f16)];
            [enc setBytes:&a length:sizeof(a) atIndex:0];
            [enc setBuffer:ctx->buf_x offset:0 atIndex:1];
            [enc setBuffer:w->e_ln_w offset:0 atIndex:2];
            [enc setBuffer:w->e_ln_b offset:0 atIndex:3];
            [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:4];
            [enc dispatchThreadgroups:MTLSizeMake(N, 1, 1) threadsPerThreadgroup:MTLSizeMake(fast_1280 ? 32 : 256, 1, 1)];
        }

        // 6. Cross-KV projection
        const size_t n_ctx_pad_256 = (size_t)(((N + 255) / 256) * 256);
        if (dec_ctx != nullptr) {
            id<MTLBuffer> dstK = (__bridge id<MTLBuffer>)whisper_metal_dec_get_cross_k_mtl(dec_ctx);
            id<MTLBuffer> dstV = (__bridge id<MTLBuffer>)whisper_metal_dec_get_cross_v_mtl(dec_ctx);
            if (!dstK || !dstV) {
                [enc endEncoding];
                return false;
            }
            for (int il = 0; il < w->n_text_layer; ++il) {
                const auto & C = w->cross[il];
                const size_t layer_offs = (size_t)il * (size_t)w->n_head * n_ctx_pad_256 * 64 * sizeof(__fp16);
                {
                    struct { int n_state, n_head, n_ctx, n_ctx_pad, has_bias; } a{S, w->n_head, N, (int)n_ctx_pad_256, 0};
                    [enc setComputePipelineState:w->pso_cross_heads_f16];
                    [enc setBytes:&a length:sizeof(a) atIndex:0];
                    [enc setBuffer:C.k_w offset:0 atIndex:1];
                    [enc setBuffer:ctx->buf_dummy offset:0 atIndex:2];
                    [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:3];
                    [enc setBuffer:dstK offset:layer_offs atIndex:4];
                    [enc setThreadgroupMemoryLength:64 * 4 atIndex:0];
                    [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, w->n_head, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
                }
                {
                    struct { int n_state, n_head, n_ctx, n_ctx_pad, has_bias; } a{S, w->n_head, N, (int)n_ctx_pad_256, 1};
                    [enc setComputePipelineState:w->pso_cross_heads_f16];
                    [enc setBytes:&a length:sizeof(a) atIndex:0];
                    [enc setBuffer:C.v_w offset:0 atIndex:1];
                    [enc setBuffer:C.v_b offset:0 atIndex:2];
                    [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:3];
                    [enc setBuffer:dstV offset:layer_offs atIndex:4];
                    [enc setThreadgroupMemoryLength:64 * 4 atIndex:0];
                    [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, w->n_head, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
                }
            }
            [enc endEncoding];
            [cb commit];
            [cb waitUntilCompleted];
            if (cb.status != MTLCommandBufferStatusCompleted) {
                fprintf(stderr, "whisper_metal4: encode command buffer failed (status=%ld, err=%s)\n",
                        (long)cb.status, cb.error ? cb.error.localizedDescription.UTF8String : "none");
                return false;
            }
            whisper_metal_dec_mark_cross_valid(dec_ctx, N);
            return true;
        }

        // Fallback when ggml decoder is used (e.g. DTW token timestamps): lazily allocate staging buffers
        const size_t tmp_bytes = (size_t)w->n_text_layer * (size_t)w->n_ctx_pad * (size_t)S * sizeof(__fp16);
        if (!ctx->buf_kv_k_tmp || ctx->buf_kv_k_tmp.length < tmp_bytes ||
            !ctx->buf_kv_v_tmp || ctx->buf_kv_v_tmp.length < tmp_bytes) {
            id<MTLBuffer> tk = [w->dev newBufferWithLength:tmp_bytes options:MTLResourceStorageModeShared];
            id<MTLBuffer> tv = [w->dev newBufferWithLength:tmp_bytes options:MTLResourceStorageModeShared];
            if (!tk || !tk.contents || !tv || !tv.contents) {
                [enc endEncoding];
                return false;
            }
            ctx->buf_kv_k_tmp = tk;
            ctx->buf_kv_v_tmp = tv;
        }
        for (int il = 0; il < w->n_text_layer; ++il) {
            const auto & C = w->cross[il];
            const size_t layer_offs = (size_t)il * n_ctx_pad_256 * (size_t)S * sizeof(__fp16);
            {
                struct { int M, N, K, has_bias; } a{S, N, S, 0};
                [enc setComputePipelineState:w->pso_out16_f16];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:C.k_w offset:0 atIndex:1];
                [enc setBuffer:ctx->buf_dummy offset:0 atIndex:2];
                [enc setBuffer:ctx->buf_dummy offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_dummy offset:0 atIndex:5];
                [enc setBuffer:ctx->buf_kv_k_tmp offset:layer_offs atIndex:6];
                [enc setThreadgroupMemoryLength:smem_sc atIndex:0];
                [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, (S + 63) / 64, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
            }
            {
                struct { int M, N, K, has_bias; } a{S, N, S, 1};
                [enc setComputePipelineState:w->pso_out16_f16];
                [enc setBytes:&a length:sizeof(a) atIndex:0];
                [enc setBuffer:C.v_w offset:0 atIndex:1];
                [enc setBuffer:ctx->buf_dummy offset:0 atIndex:2];
                [enc setBuffer:C.v_b offset:0 atIndex:3];
                [enc setBuffer:ctx->buf_xnorm offset:0 atIndex:4];
                [enc setBuffer:ctx->buf_dummy offset:0 atIndex:5];
                [enc setBuffer:ctx->buf_kv_v_tmp offset:layer_offs atIndex:6];
                [enc setThreadgroupMemoryLength:smem_sc atIndex:0];
                [enc dispatchThreadgroups:MTLSizeMake((N + 127) / 128, (S + 63) / 64, 1) threadsPerThreadgroup:MTLSizeMake(32, 4, 1)];
            }
        }
        [enc endEncoding];
        [cb commit];
        [cb waitUntilCompleted];
        if (cb.status != MTLCommandBufferStatusCompleted) {
            fprintf(stderr, "whisper_metal4: encode fallback command buffer failed (status=%ld, err=%s)\n",
                    (long)cb.status, cb.error ? cb.error.localizedDescription.UTF8String : "none");
            return false;
        }

        const size_t copy_bytes = (size_t)w->n_text_layer * n_ctx_pad_256 * (size_t)S * sizeof(__fp16);
        ggml_backend_tensor_set(kv_cross_k_out, ctx->buf_kv_k_tmp.contents, 0, copy_bytes);
        ggml_backend_tensor_set(kv_cross_v_out, ctx->buf_kv_v_tmp.contents, 0, copy_bytes);
        return true;
    }
}

#else

extern "C" struct whisper_metal4_weights * whisper_metal4_weights_init(const struct whisper_metal4_model_desc *) { return nullptr; }
extern "C" void whisper_metal4_weights_free(struct whisper_metal4_weights *) {}
extern "C" void * whisper_metal4_weights_get_device(const struct whisper_metal4_weights *) { return nullptr; }
extern "C" struct whisper_metal4_context * whisper_metal4_state_init(const struct whisper_metal4_weights *) { return nullptr; }
extern "C" void whisper_metal4_state_free(struct whisper_metal4_context *) {}
extern "C" void * whisper_metal4_state_get_queue(struct whisper_metal4_context *) { return nullptr; }
extern "C" bool whisper_metal4_encode_with_cross(
    struct whisper_metal4_context *, const float *, int, struct ggml_tensor *, struct ggml_tensor *, struct whisper_metal_dec_context *) {
    return false;
}

#endif
