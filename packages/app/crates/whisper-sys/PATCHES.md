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
