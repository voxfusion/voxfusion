# Vendored whisper.cpp (v1.9.6 / ggml v1.0.0)

Upstream: `ggml-org/whisper.cpp` tag `v1.9.6` (pruned to `CMakeLists.txt`, `cmake/`,
`include/`, `src/`, and `ggml/` with CPU, Metal, and Apple BLAS backends).

## Patches applied to `whisper.cpp/src/whisper.cpp`

1. **Single-encode state cache (`mel_generation`, `encoded_mel_gen`,
   `encoded_mel_offset`, `encoded_audio_ctx`)**:
   `whisper_full_with_state` previously encoded the first 30 s chunk twice on
   every transcription (once inside `whisper_lang_auto_detect_internal`, then
   again at `seek == 0`). Caching the last encoded `(mel_generation, mel_offset,
   audio_ctx)` in `whisper_state` (and setting `exp_n_audio_ctx` before
   auto-detection) eliminates the redundant 32-layer encoder pass for both
   auto-detected default runs and pre-detected styled runs (`reuse_mel = true`).

2. **64-aligned masked Flash Attention (`enc_pad_mask`)**:
   Apple Metal 4's `fa_tensor.metal` requires `ne11 % 64 == 0`, while Whisper's
   `n_audio_ctx = 1500` (`1500 % 64 = 28`), forcing fallback to `fa_f16.metal`.
   Padding encoder Flash Attention K/V views to `GGML_PAD(n_ctx, 64) = 1536`
   within the already-allocated `kv_pad` buffer (zeroed on init) with a
   precomputed F16 `[1536, 1500]` mask (`0` for valid keys, `-INF` for padded
   keys) engages `fa_tensor.metal` at full 1500-frame context with zero
   unmasked padding leakage.

3. **Single-pass `logprobs`/`probs` + deterministic zero-alloc top-k beam search**:
   Computes `logprobs` and `probs` in a single `expf` pass per step, removes
   the unused `std::partial_sort` over all 51,866 vocabulary entries in
   `whisper_sample_token_topk`, and uses an exact O(N·k) deterministic top-k
   selection at `temperature == 0` instead of allocating a 51,866-entry
   `std::discrete_distribution` per beam per token.

4. **Eliminate per-token `std::thread` spawning in beam search**:
   Runs the fast top-k selector inline and uses GCD `dispatch_apply_f` on Apple
   platforms for parallel per-beam logit processing (falling back to
   `std::thread` on non-Apple platforms).

5. **Thread-safe one-time logger init (`whisper_backend_init_gpu`)**:
   Removed the repeated unsynchronized `ggml_log_set` write inside
   `whisper_backend_init_gpu`; `bridge/whisper_bridge.cpp` configures both
   `ggml_log_set` and `whisper_log_set` once via `std::call_once` before any
   model or state creation.

6. **Caller-owned state preservation on beam KV-cache OOM (`whisper_full_with_state`)**:
   Removed `whisper_free_state(state)` on the `-7` KV-cache reallocation error
   path (resetting `state->kv_self_n_dec = 0`, nulling `kv_cache.{buffer,k,v}`
   in `whisper_kv_cache_free`, and freeing `ctx` on OOM) so Rust's
   `WhisperState` destructor cannot double-free `state` or `kv_self.buffer`,
   and skipped `NaN` logits in `whisper_sample_token_topk`.

## Patches applied to `ggml/src/{ggml-blas,ggml-cpu}/CMakeLists.txt` & `ggml/src/ggml-metal/ggml-metal-device.m`

7. **macOS 11.0 Accelerate ABI compatibility**:
   Dropped `ACCELERATE_NEW_LAPACK` and `ACCELERATE_LAPACK_ILP64` so the Apple
   Accelerate BLAS backend links against legacy `cblas_sgemm` instead of
   macOS 13.3+ `cblas_sgemm$NEWLAPACK$ILP64`.

8. **macOS 11.0 Metal event sync & discrete-GPU `fillBuffer` range fix**:
   Guarded `[MTLSharedEvent waitUntilSignaledValue:timeoutMS:]` (macOS 12.0+)
   with `@available(macOS 12.0, iOS 15.0, *)` and a macOS 11 `signaledValue`
   polling fallback in `ggml_metal_device_event_synchronize`, and fixed the
   upstream `fillBuffer` length bug (`NSMakeRange(bid_dst.offs, size)`) on
   non-shared discrete-GPU buffers.

9. **No Metal on Intel GPUs without Metal 3 (`ggml_metal_device_usable`)**:
   On macOS 11 with an Intel Mac, every Whisper worker died before replying;
   where in Metal is not known. ggml rejects the matrix multiplications on
   these GPUs anyway, so `ggml_backend_metal_reg` registers no device there,
   without calling Metal before macOS 13, and Whisper runs on the CPU and
   Accelerate. The check is in the registration because creating the device
   compiles every shader, even with `use_gpu = false`: 42 s for Whisper Base
   on an Intel runner without Metal 3.

## Custom Apple Silicon Metal 4 Encoder & Metal Decoder (`whisper.cpp/src/metal4/`)

10. **Metal 4 hybrid INT8/F16 Whisper encoder (`metal4/whisper-metal4.{h,mm}`)**:
   Scoped to Whisper Large v3 Turbo (`128` mels, `32` enc / `4` dec layers,
   `1280×20`), activating at runtime on macOS 26+ Apple Silicon GPUs that
   support `MTLGPUFamilyMetal4` (`5002`) **and** pass the M5+/A19+ hardware
   tensor-accelerator gate (matching `ggml-metal-device.m`, overridable via
   `GGML_METAL_TENSOR_ENABLE`), using `MTLLanguageVersion4_0` numeric constants
   so binaries built on Xcode 15/16 (`MACOSX_DEPLOYMENT_TARGET=11.0`) compile
   without macOS 26 SDK dependencies and still engage Metal 4 at runtime.
   Replaces the 32-layer ggml encoder graph with a single command buffer:
   zero-im2col 3-tap Conv2, barrier-free 1-simdgroup register LayerNorm/quant
   for `D == 1280`, fused INT8 QKV -> head-contiguous `[n_head, n_ctx_pad, 64]`
   F16 tensors, custom `BQ=64, BC=192, NSG=8` `mpp::tensor_ops::matmul2d` Flash
   Attention, INT8 OutProj & FFN0, F16 FFN1 (preserving GELU outlier channels,
   notably Whisper v3 Turbo layer 20 where activation crest factor spikes to
   ~150×), and zero-copy head-contiguous Cross-KV projection straight into the
   Metal decoder's GPU buffers. Cuts 32-layer Turbo encode from ~295 ms to
   ~118 ms (~2.5× faster).

11. **Standard Metal 2.2+ Q6_0 `half4`-SIMD decoder + GPU Top-K (`metal4/whisper-metal-dec.{h,mm}`)**:
    Scoped to Whisper Large v3 Turbo on all Apple Silicon Macs (M1–M6,
    macOS 11.0+, MSL 2.3 clean) with a `dec_xpose_cross_f16` handoff from ggml
    `kv_cross` whenever the Metal 4 encoder is inactive (e.g. M1–M4 or macOS < 26).
    Uses 16B-aligned split `Q6_0` weights (sharing the `Q6_0` LM head table for
    token embeddings to save 133 MB), `half4` SIMD matvec (2× Apple Silicon FP16
    ALU throughput), 1-simdgroup register LayerNorm (`D == 1280`), fused QKV +
    KV-cache writes, 1-simdgroup causal self-attention for `n_kv <= 96`, shared-KV
    multi-beam cross-attention (reading `kv_cross` once across all 5 beams),
    single-command-buffer prompt evaluation, GPU-computed per-chunk SOT
    `no_speech_prob` (`dec_nosp_prob`), and a single-pass split-V GPU fused
    suppress + online logsumexp + exact timestamp rule + deterministic Top-K
    kernel returning ~200 B/beam instead of copying 1 MB of logits/step. Also
    precomputes `static_suppress_mask` / `nst_suppress_ids` once per
    `whisper_context`.

12. **Zero-duplicate-weight offload (`whisper_context::metal_full_offload`)**:
    Immutable Metal 4 encoder weights and Metal decoder weights live on
    `whisper_context` (per-state scratch and KV caches live on `whisper_state`).
    When both engines are active (and DTW token timestamps are off), `whisper.cpp`
    frees `ctx->model.buffers` right after packing and skips `ggml_backend_metal_init()`,
    ggml KV caches (keeping CPU `kv_self.cells` metadata only), and all ggml
    compute schedulers, cutting F16 warm worker footprint by ~460 MB (1,930 MB
    → 1,470 MB) and avoiding duplicate model copies in RAM. Set `VOX_M4_DISABLE=1`
    or `VOX_DEC_DISABLE=1` for fallback diagnostics.
