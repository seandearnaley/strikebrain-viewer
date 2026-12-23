# ADR: Quantized Multimodal Runtime for EmbeddingGemma 2 (ENG-12)

- **Date:** 2026-12-08
- **Status:** Superseded in 0.4.0 (2026-12-22): every profile now runs in llama.cpp's `llama-server`, a program of its own beside the app, from GGUF weights. See `crates/viewer/src/search/backend/llama.rs` and `search/pack.rs`.
- **Linear:** ENG-12 (Milestone 4 — Quantized Multimodal Runtime)
- **Hardware:** Apple M4 Max (16 cores, macOS arm64), Rust `1.100.0`

## Context

Strikebrain Viewer currently embeds text and images with `lattice-model-embeddinggemma2 0.20.2` loading the full BF16 checkpoint (`google/embeddinggemma-2`, revision `f9972ac22e696a105c482202646979e33e4b5a1e`, **1,521 MB** on disk, **1,968.6 MB** peak RSS for text alone).

Two product requirements outgrow the BF16-only Lattice path:

1. **Lower footprint for default installs:** Halving download size and memory footprint while preserving retrieval parity (mean cosine similarity `>= 0.99`, NDCG@10 delta `< 1%`, zero `f16` activation overflow).
2. **Full 4-modality EmbeddingGemma 2 support (text, images, audio, video):** Milestone 5 adds local audio sample libraries (`ENG-15`, `ENG-16`) and video preview/indexing (`ENG-17`). `lattice-model-embeddinggemma2 0.20.2` (still the latest release on crates.io as of 2026-12-08) has no quantized weight support and explicitly does not load or run the 300M Conformer audio tower.

## Candidates Evaluated

### 1. `ort = "=2.0.0-rc.15"` (`load-dynamic`) + `onnx-community/embeddinggemma-2-ONNX` (INT8) — **Selected**

- **Upstream checkpoint:** `onnx-community/embeddinggemma-2-ONNX`, pinned revision `daa72c51243991dfcaf9f9137d2c573d8f7790c0` (Apache-2.0).
- **Quantization:** Weight-only INT8 (`MatMulNBits` + `GatherBlockQuantized`) with **FLOAT32 activations** throughout all three towers — eliminates `f16` activation overflow by construction.
- **Modular architecture:** Three independent ONNX graphs sharing one `tokenizer.json` (bit-identical SHA-256 `4d777ef5bdc1aa36227abdfb77c3e49e7b9c892d16e1b6bda41c393504828be4` to `google/embeddinggemma-2`):
  - Text + multimodal backbone: `onnx/model_quantized.onnx` (495 KB) + `.onnx_data` (313.7 MB)
  - Vision encoder (images & video frames): `onnx/vision_encoder_quantized.onnx` (162 KB) + `.onnx_data` (195.2 MB)
  - Audio encoder (300M Conformer, lazy/optional): `onnx/audio_encoder_quantized.onnx` (249 KB) + `.onnx_data` (340.1 MB)
- **Download footprint:**
  - Core Text + Vision (+ `config.json` + `tokenizer.json`): **541.8 MB** (**2.81× smaller** than 1,521 MB BF16).
  - Full 4-modality (+ optional Audio encoder): **882.1 MB** (**1.72× smaller** than BF16 text+vision alone, while adding the 300M audio tower).
- **Runtime library:** Official Microsoft ONNX Runtime `v1.32.0` shared library loaded via safe `ort::init_from(path)` (`#![forbid(unsafe_code)]` preserved with zero `unsafe` in our workspace).
  - macOS arm64: `libonnxruntime.1.32.0.dylib` (45 MB raw, links Apple system frameworks only)
  - Linux x64: `libonnxruntime.so.1.32.0` (33.2 MB raw)
  - Windows x64: `onnxruntime.dll` (19.7 MB raw)
- **`deny.toml` compliance:**
  - `ort`'s default `download-binaries` / `tls-native` / `tls-rustls` features pull `webpki-root-certs` (`CDLA-Permissive-2.0`, rejected by `deny.toml`).
  - Disabling default features and enabling `features = ["std", "load-dynamic", "api-31"]` removes `ureq`/`webpki-root-certs` completely and passes `cargo deny check` with **zero** policy changes, zero build-time network calls, and zero C++ toolchain dependencies.

### 2. `llama-cpp-2 = "0.1.161"` + `ggml-org/embeddinggemma-2-GGUF` (Q8_0) — **Rejected**

- **Artifacts:** `embeddinggemma-2-Q8_0.gguf` (309.9 MB) + monolithic `mmproj-embeddinggemma-2-Q8_0.gguf` (554.8 MB).
- **License check:** Passes `deny.toml` (`MIT OR Apache-2.0`).
- **Disqualifying trade-offs:**
  - `llama-cpp-sys-2` requires `cmake`, a C++ toolchain, and `bindgen 0.72.1` (`libclang-dev` missing from Linux CI runners) to compile `llama.cpp` from source, violating the repository's build-time budgets.
  - The `mtmd` multimodal wrapper is marked experimental (`"subject to breaking changes"`) and combines vision + audio into a single 555 MB `mmproj` file that cannot be split or downloaded lazily.

### 3. `lattice-model-embeddinggemma2 = "0.20.2"` (BF16) — **Retained as Optional "Full (BF16)" Profile**

- Remains the latest crates.io release (`0.20.2`); lacks quantized weights and audio support.
- Retained behind the `SearchBackend` trait as the optional **Full (BF16)** profile for users who want reference BF16 Metal execution or already have the 1.52 GB BF16 pack installed (non-disruptive upgrade path).

## Empirical Measurements

Measured on Apple M4 Max (16 cores, macOS arm64, release build) against pinned `google/embeddinggemma-2` (BF16 Metal) and `onnx-community/embeddinggemma-2-ONNX` (INT8, ONNX Runtime `v1.32.0`, 256d Matryoshka embeddings).

### Parity & Cross-Modal Retrieval Quality

| Modality | Metric | BF16 Lattice (Metal) | ONNX INT8 (CPU EP) | Target Gate |
| --- | --- | --- | --- | --- |
| Text (20 queries + docs, 256d) | Mean cosine vs. BF16 | 1.00000 (ref) | **0.99996** | `>= 0.99` |
| Text (20 queries + docs, 256d) | Min cosine vs. BF16 | 1.00000 (ref) | **0.99993** | — |
| Text batch (8) vs. single | Min cosine parity | — | **1.000000** | — |
| Vision (4 scenes incl. `cats.jpg`, 256d) | Mean cosine vs. BF16 | 1.00000 (ref) | **0.99886** | `>= 0.99` |
| Vision (`cats.jpg`, unpadded vs. padded-2520) | Cosine vs. BF16 | 1.00000 (ref) | **0.99932** (both) | `>= 0.99` |
| Audio (`jfk.wav` 11.0s + 3 synth clips) | Finite & unit-norm | Unsupported | **100% finite, norm 1.0000** | No NaN/Inf |

Cross-modal Text → Image cosine scores match BF16 within `<= 0.004`:

| Query | Target Image | BF16 Score | ONNX INT8 Score | Next-Highest Distractor (ONNX) |
| --- | --- | --- | --- | --- |
| `cats sleeping on a couch` | `cats.jpg` | `0.772` | `0.770` | `0.586` |
| `sunset over the ocean` | `sunset` | `0.738` | `0.739` | `0.639` |
| `red and white geometric checkerboard pattern` | `checker_red` | `0.812` | `0.808` | `0.629` |
| `green forest trees and blue sky` | `forest` | `0.681` | `0.683` | `0.560` |

Cross-modal Text → Audio cosine scores using pure-Rust `Gemma4AudioFeatureExtractor` (128-bin HTK log-mel spectrogram, 20 ms periodic Hann window, 10 ms hop, 512-pt FFT, `ln(mel + 0.001)`):

| Query | Target Audio | Score | Next-Highest Distractor |
| --- | --- | --- | --- |
| `a president's speech about serving your country` | `jfk.wav` (11.0s) | **`0.802`** | `0.582` |
| `deep bass kick drum beat` | `808_kick` (2.0s) | **`0.738`** | `0.690` |

### Cold Load, Latency, Memory & Thread Scaling

Isolated single-process measurements via `/usr/bin/time -l`:

| Configuration | Cold Load | Query Latency (16 tok) | Batch(8) Doc Latency | Peak RSS | Peak Footprint |
| --- | --- | --- | --- | --- | --- |
| BF16 Lattice (Metal, text only) | 977.3 ms | 21.1 ms | 26.7 ms/doc (single) | **1,968.6 MB** | 1,843.8 MB |
| ONNX INT8 CPU (text, 2 threads) | 64.0 ms | 125.3 ms | — | 272.2 MB | 81.1 MB |
| ONNX INT8 CPU (text, 4 threads) | 64.0 ms | 74.7 ms | — | 272.2 MB | 81.2 MB |
| **ONNX INT8 CPU (text, 6 threads)** | **64.0 ms** | **53.6 ms** | **41.1 ms/doc** | **272.6 MB** | **81.6 MB** |
| ONNX INT8 CPU (text, 8 threads) | 64.0 ms | 58.5 ms | 41.1 ms/doc | 273.2 MB | 82.2 MB |
| ONNX INT8 CPU (text, 12 threads) | 64.0 ms | 131.0 ms | — | 273.9 MB | 82.9 MB |
| ONNX INT8 CPU (text + vision, 8 threads) | 99.2 ms | 60.1 ms | — | 279.4 MB | 88.1 MB |
| ONNX INT8 CPU (text + vision + audio, 8 threads) | 146.7 ms | 59.5 ms | — | **287.1 MB** | **95.8 MB** |

Modality encode latency (ONNX INT8 CPU):
- Vision (unpadded aspect-preserving patches): `2.47–3.31 s` per image (unpadded matches padded-2520 cosine identically to 5 decimal places while saving ~10–15% compute on smaller aspect ratios).
- Audio: `260–275 ms` for 2–3 s clips (`7–11×` faster than real time), `1.65 s` for 11.0 s `jfk.wav` (`6.7×` faster than real time).

### Critical Empirical Finding: Explicit `AutoDevicePolicy::PreferCPU` (Do Not Enable CoreML EP)

Testing `ort 2.0.0-rc.15` revealed two critical runtime behaviors on macOS arm64:

1. `ort::session::SessionBuilder::new()` defaults to `AutoDevicePolicy::MaxEfficiency`, which automatically registers `CoreMLExecutionProvider` on macOS even when no EP is explicitly passed.
2. CoreML EP both **rejects zero-length dynamic inputs** (`video_features` shaped `[0, 512]` fails with `coreml_execution_provider.cc:226`) and is **severely slower** on `MatMulNBits` dynamic graphs:
   - CoreML text cold load: `12,375.3 ms` (**193× slower** than CPU's `64.0 ms`)
   - CoreML text query (with `[1, 512]` zero placeholders): `1,206.2 ms` (**22.5× slower** than CPU-6's `53.6 ms`)
   - CoreML vision cold load: `4,906.7 ms` (**139× slower** than CPU's `35.2 ms`)
   - CoreML vision `cats.jpg`: `8,307.0 ms` (**2.5× slower** than CPU's `3,309.5 ms`)

**Decision:** Always configure ONNX sessions with `.with_auto_device(AutoDevicePolicy::PreferCPU)` and `intra_threads = available_parallelism().clamp(1, 6)`. This avoids CoreML's dynamic-shape crash and overhead, keeps GPUI's Metal command queue completely uncontended, and gives 6.9–7.2× lower RSS than BF16.

## Packaging, Signing & Runtime Resolution Plan

Using `ort` with `load-dynamic` keeps `cargo check`, `cargo clippy`, and `cargo nextest` 100% offline with zero link-time binary downloads. Official Microsoft ONNX Runtime `v1.32.0` shared libraries (verified against pinned SHA-256 digests) are distributed as follows:

| Target | Bundled Path | Signing & Verification |
| --- | --- | --- |
| macOS arm64 (`.app` / `.dmg`) | `Contents/Frameworks/libonnxruntime.dylib` | Re-signed with `--force --options runtime --timestamp -s "$identity"` before signing `.app`; satisfies Hardened Runtime Library Validation, `codesign --verify --deep --strict`, and Apple notarization. |
| Linux x64 (`.deb` / `.tar.gz`) | `lib/strikebrain-viewer/libonnxruntime.so` | Resolved relative to `current_exe()` (`../lib/strikebrain-viewer/libonnxruntime.so`), identical for both `/usr/bin` and portable prefix installs. |
| Windows x64 (Inno Setup / `.zip`) | `{app}\onnxruntime.dll` (next to `.exe`) | Carries Microsoft's valid Authenticode signature; packaged beside `strikebrain-viewer.exe`. |
| Local dev (`just run`) | `<search_dir>/runtime/onnxruntime-1.32.0/<lib>` | Overridable via `ORT_DYLIB_PATH`; auto-fetched & SHA-256-verified on demand by the Model Manager when running unbundled. |

## Decisions Summary

1. **Adopt `ort = "=2.0.0-rc.15"` (`load-dynamic`, `api-31`) + `onnx-community/embeddinggemma-2-ONNX` INT8** as the new default **Compact (Q8)** profile (`541.8 MB` core text+vision, `+340.1 MB` optional lazy audio).
2. **Retain `lattice-model-embeddinggemma2 0.20.2`** behind the `SearchBackend` trait as the optional **Full (BF16)** profile, with non-disruptive auto-selection when a BF16 pack is already installed on disk.
3. **Namespace SQLite indexes by `(profile_id, revision, dim, schema_version)`** so BF16 and Compact Q8 vectors never mix while preserving existing BF16 indexes on upgrade.
4. **Enforce `AutoDevicePolicy::PreferCPU` and `intra_threads = available_parallelism().clamp(1, 6)`** across all ONNX sessions.
