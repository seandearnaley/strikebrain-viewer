# Alternative Embedding Models for Strikebrain Viewer: Viability, Speed, Modalities, and Multi-Model Options

- **Date:** 2026-12-29
- **Context:** Evaluate whether open-weight embedding models released through December 2026 can replace or complement `google/embeddinggemma-2` in Strikebrain Viewer—specifically targeting equal or faster indexing speed, comparable modalities/features, commercial-safe licensing, and user-selectable model options.
- **Current Baseline:** `google/embeddinggemma-2` (`ggml-org/embeddinggemma-2-GGUF` Q8_0 / BF16 and `unsloth/embeddinggemma-2-GGUF` UD-Q4_K_XL) running in bundled `llama-server` (`ggml-org/llama.cpp` `b13591`) on macOS arm64 Metal, Windows x64 Vulkan, Linux x64 Vulkan, and CPU; 256d Matryoshka L2-normalized vectors (`crates/viewer/src/search/pack.rs`, `backend/llama.rs`, `slab.rs`).
- **Methodology:** Every parameter count, context limit, Matryoshka dimension, license, benchmark score, GGUF size, and runtime capability below was verified directly against primary sources (Hugging Face model cards, `config.json`, `1_Pooling/config.json`, `LICENSE` files, `.safetensors` headers, `ggml-org/llama.cpp` source code at `b13591` and `b13792`, arXiv papers, and crates.io manifests). Any unpublished metric is explicitly marked.

---

## Executive Summary

1. **No drop-in 4-modality replacement beats `google/embeddinggemma-2` on speed today.**
   As of December 29, 2026, `google/embeddinggemma-2` (744.4M total: 271M text/code + 168M vision + 306M audio; Apache-2.0; 825 MiB Q8_0 total GGUF) remains the **only** commercially permissible, sub-1B, unified single-space 4-modality (Text+Code, Image, Audio, Video) model with turnkey upstream `llama-server` support across Metal, Vulkan, and CPU. Its 271M text/code tower (`78.68` MTEB Code v1 at 768d / `76.18` at 256d) also beats every larger general-purpose sub-1B Apache-2.0/MIT text encoder on code retrieval.
2. **A major reason `embeddinggemma-2` feels slow in Strikebrain Viewer is a `llama-server` bottleneck—not solely model size.**
   Source inspection of `ggml-org/llama.cpp` (`tools/server/server-context.cpp` and `tools/mtmd/`) revealed that **even with `-np 4` parallel slots, `llama-server` serializes `mtmd` image/audio encoding at batch size 1** (`encode_mtmd_chunk` only batches chunks inside a single slot and acquires a global `compute_mutex`, leaving `mtmd_graph_gemma4v::support_batch() == true` unused). Additionally, the 306M Conformer audio tower (`gemma4a.cpp`) has **no batching and no Flash Attention**, and every photo/audio clip still traverses the full 24-layer Gemma 4 text backbone.
3. **Every competing 4-modality model is currently disqualified by license, runtime, architecture, or footprint:**
   - **Hard license blockers (non-commercial):** `jina-embeddings-v5/v5.1-omni-{nano,small}` (`CC-BY-NC-4.0` + private `llama.cpp` fork), `nvidia/omni-embed-nemotron-3b` (`NVIDIA OneWay Noncommercial License` + `Qwen Research License`), `MBZUAI/Omni-Embed-Mini-0.9B` (`CC-BY-NC-SA-4.0`), `LCO-Embedding-Omni-3B/3B-2605` (no `LICENSE` file on non-commercial `Qwen2.5-Omni-3B` base + third-party `ht-llama.cpp` fork + 5.8 GiB), `Omni2Vec-3B` / `e5-omni-3B`, `encord-team/ebind-full`, `ImageBind`.
   - **Architectural blocker:** Meta `PE-AV` (`facebook/pe-av-{small,base,large}`, Apache-2.0) uses **three separate text projection heads** (`text_audio`, `text_video`, `text_audio_video`) on a 512-token caption-only ModernBERT (cannot index prose, Markdown, or code), lacks MRL (1024d), and has no GGUF/ONNX runtime.
   - **Single 4-modality challenger to watch:** **`tencent/WeMM-Embedding-Omni-0.9B`** (Dec 2026, 961M, Apache-2.0, MRL 64–1024d, 262K ctx) beats `EmbeddingGemma 2` sharply on MMEB-v3 (`58.1` vs `43.1`), MAEB audio (`59.7` vs `49.3`), and MVEB audio-visual video (`63.2` vs `54.6`). However, it is **2× larger** on disk (`1.50–1.61 GiB` GGUF), has a **2.8× larger** LM backbone (`752M` vs `271M`), lacks published MTEB Code and 256d MRL numbers, and **cannot run audio/video in upstream `llama-server`** (Tencent's `wemm-native-embed` is a POSIX-only C++ CLI invoking external `ffmpeg`).
4. **Fast dual-encoder vision models (`SigLIP 2`, `PE-Core`) are 5–15× faster on photos, but break Strikebrain's unified space and single-runtime principle.**
   `apple/MobileCLIP2-*` is non-commercial (`apple-amlr`); commercially clean `SigLIP 2` (64-token text cap) and `PE-Core` (32-token text cap) cannot index code or documents, are explicitly unsupported in `llama-server` (`llama.cpp#17635`), and pairing them with separate text and audio (`LAION-CLAP`) encoders creates three incompatible vector spaces—breaking unified 2D Semantic Atlas, Compass axes, mixed-modality Concepts, and cross-modal Find Similar.
5. **Best concrete path to offer users faster options without violating product/security principles:**
   Keep `google/embeddinggemma-2` as the **Unified 4-Modality default** (while capturing immediate `llama-server` & vision-only `mmproj` optimizations), and offer **explicit modality-scoped fast options** that require **zero additional native sidecars**:
   - **Instant / Battery-Saver Text+Code (pure Rust, zero sidecar, >200K docs/s on CPU):** `minishlab/blink-multilingual-64M` or `blink-8M` + `blink-code-16M` (MIT, native **256d**, ~50 lines of safe Rust on `safetensors 0.8` + `tokenizers 1.0.1`).
   - **Fast Neural Text+Code (3–4× faster on bundled `llama-server`):** `ibm-granite/granite-embedding-97m-multilingual-r2` (97M, 32K ctx, `115 MB` Q8, Apache-2.0) or `granite-embedding-small-english-r2` (47M, 8K ctx, `52 MB` Q8)—requires removing hardcoded `--pooling mean` and generalizing `slab.rs` beyond 256d (`384d`).
   - **Long-Document / Markdown Specialist (32K ctx, 256d MRL, bundled `llama-server`):** `MongoDB/voyage-4-nano` (346M, Apache-2.0, `374 MB` official Q8 GGUF, beats EG2 on ViDoRe-V3 Markdown `53.34` vs `47.63`).
   - **Optional Photo-Only Compact Pack (no audio):** A stripped vision-only `embeddinggemma-2` `mmproj` (`~227 MB` Q8 or `124 MB` Q5_0, supported natively by `libmtmd`) or `WorldSeek-AI/WorldSeek-Embedding-Mini` (`283 MB` GGUF, Apache-2.0, drops audio/video).

---

## 1. Current Baseline & Why `EmbeddingGemma 2` Is Slow in Strikebrain Viewer

### 1.1 Baseline Model Specifications & Measured Speed

`google/embeddinggemma-2` (released Oct 2026, `arXiv:2610.37364`, **Apache-2.0**) is built on a 24-layer bidirectional Gemma 4 backbone (512 model dim, 2048 FFN dim, 5:1 local-1024 to global GQA, 8,192-token context) with a 768d mean-pooled L2-normalized output trained with Matryoshka Representation Learning (`128`, `256`, `512`, `768`). Exact parameter counts verified from `.safetensors` headers: **744.4M total** = **271.0M** text/code (130.1M layers + 134.2M vocab + 6.3M PLE) + **167.8M** vision tower + **305.6M** Conformer audio tower.

In Strikebrain Viewer (`crates/viewer/src/search/pack.rs`, `docs/research/2026-12-08-bf16-vs-q8-benchmark.md`), three precision profiles run on bundled `llama-server` (`b13591`, 256d MRL):

| Profile | Text GGUF | Media `mmproj` (Vision + Audio) | Total Disk | Worker RSS (M4 Max Metal) | Cold Load | Query p50/p95 | Text Batch | Image Avg | Audio Avg |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `Compact (Q4)` | `175.7 MB` (`UD-Q4_K_XL`) | `554.8 MB` (`Q8_0`) | `730.5 MB` | — | — | — | — | — | — |
| `Balanced (Q8)` *(default)* | `309.9 MB` (`Q8_0`) | `554.8 MB` (`Q8_0`) | `864.7 MB` | `1,015 MiB` | `1,424 ms` | `15.7 / 17.4 ms` | `112.2 docs/s` | `134.4 ms/img` | `60.1 ms/clip` |
| `Full (BF16)` | `558.0 MB` (`BF16`) | `982.1 MB` (`BF16`) | `1,540.0 MB` | `1,655 MiB` | `2,011 ms` | `16.9 / 18.9 ms` | `104.7 docs/s` | `144.5 ms/img` | `81.6 ms/clip` |

*Context on why users feel slowness:* On Apple M4 Max Metal, `134.4 ms/img` is ~7.4 images/sec (10,000 photos ≈ 22 minutes; videos sample up to 12 frames + soundtrack ≈ 1.6–2.0 s/video). On CPU fallback (`Compact` / older laptops / non-Vulkan Linux), `embeddinggemma-2` vision encoding slows to `~280–2,600 ms/img` depending on core count and runtime (`arXiv:2612.28382` Table 6; `2026-12-08-bf16-vs-q8-benchmark.md`).

### 1.2 Source-Verified Bottlenecks in `llama-server` (`b13591` & `b13792`)

Direct inspection of `ggml-org/llama.cpp` (`b13591` commit `7ccfbb8c` and `b13792` `master` as of 2026-12-29) identifies **four structural causes** behind `embeddinggemma-2`'s slow media indexing:

1. **Cross-slot `mtmd` serialization (`n_chunks = 1` per image!):**
   Although `mtmd_graph_gemma4v::support_batch()` returns `true` (`tools/mtmd/models/models.h:25`), `llama-server`'s `handle_embeddings_impl` (`tools/server/server-context.cpp:7319-7331`) splits `"input": [img1, img2, ...]` into **separate `server_task`s** dispatched to separate `server_slot`s. Inside `update_slots()` → `add_prompt_mixed(slot)` (`L4939-4990`) → `encode_mtmd_chunk()` (`L960-994`), lookahead batching only checks consecutive media chunks *inside one slot's token stream*—it never batches across active slots `0..3`—and `mtmd_batch_encode()` (`tools/mtmd/mtmd.cpp:5035-5036`) acquires a single `std::mutex compute_mutex`. Thus every single image in Strikebrain's 4-slot concurrent wave runs through the vision tower **serially at batch size 1**.
2. **Audio tower (`gemma4a`) has no batching and no Flash Attention:**
   `mtmd_graph_gemma4a` (`tools/mtmd/models/models.h:357-365`) leaves `support_batch()` as `false`, and `mtmd_input_chunk::can_batch_with()` (`tools/mtmd/mtmd.cpp:474-476`) contains `// TODO: allow batching audio chunks of the same size; return false;`. Furthermore, `tools/mtmd/models/gemma4a.cpp` computes chunked local Conformer attention (`C=12, P=12, S=24`) with explicit `ggml_mul_mat`/`tanh`/`soft_max`/`ggml_cont(ggml_permute(...))` ops instead of `ggml_flash_attn_ext`, plus `Gemma4ClippableLinear` (two `ggml_clamp` ops wrapping every linear layer).
3. **Two-stage media execution vs. dual-encoder models:**
   Unlike CLIP/SigLIP dual encoders (which run only a standalone vision tower), `embeddinggemma-2` encodes every photo (70/140/280 soft tokens) or audio window (25 tokens/sec = 750 tokens per 30 s clip) through its `mmproj` tower **and then** runs those soft tokens through all 24 bidirectional Gemma 4 backbone layers.
4. **Monolithic `mmproj` + host readback in `b13591`:**
   - `ggml-org/embeddinggemma-2-GGUF` bundles both vision (168M) and audio (306M) into one `554.8 MB` Q8 `mmproj` (so `CompactQ4` still loads 555 MB of Q8 media weights even if a user only indexes photos). However, `libmtmd` gates both towers independently (`clip.has_vision_encoder` / `clip.has_audio_encoder`) and `llama-quantize` supports `LLM_ARCH_CLIP` quantization (`src/llama-quant.cpp:459-471`), as field-proven by `lufficcv/embeddinggemma-2-vision-GGUF` (`227 MB` Q8 vision-only or `124.4 MB` Q5_0 vision-only).
   - At `b13591`, `add_mtmd_chunk` copies `mtmd` embeddings GPU → CPU → GPU. **PR `#35273`** (merged 2026-12-23, + fix **`#36083`** on 2026-12-28) introduces zero-copy `mtmd_batch_transfer_output()` (+2–3% on discrete GPUs, flat on Apple unified memory), and `b13591..b13792` adds Vulkan/Metal matmul & FA speedups (PRs `#35040`, `#35102`, `#35074`, `#35560`, `#35659`). Upgrading `llama-server` to `b13792`+ is worthwhile for Vulkan stability/speed, but does **not** solve cross-slot `mtmd` serialization.

---

## 2. True 4-Modality ("Omni") Open-Weight Alternatives

We audited every open-weight 4-modality (Text, Image, Audio, Video) embedding model released through December 2026.

### 2.1 Comparison Matrix

| Model (Canonical HF ID) | Release / Paper | Total Params (Breakdown) | Unified 1 Space? | Ctx | Native Dim & MRL | License (Verified) | Full GGUF Size | Upstream `llama-server`? | Verdict |
| :--- | :--- | :--- | :---: | :---: | :--- | :--- | ---: | :--- | :--- |
| **`google/embeddinggemma-2`** *(Baseline)* | Oct 2026 (`arXiv:2610.37364`) | **744.4M** (271T + 168V + 306A) | **Yes** | 8K | 768d / **MRL 128–768** | **Apache-2.0** | **825 MiB** (Q8) / **697 MiB** (Q4+Q8) | **Yes** (official `ggml-org`) | **Keep as default** |
| **`tencent/WeMM-Embedding-Omni-0.9B`** | Dec 2026 (`arXiv:2612.15097`) | **960.6M** (752LM + 101V + 108A) | **Yes** | 262K | 1024d / **MRL 64–1024** | **Apache-2.0** | `1,496–1,611 MiB` (Q4/Q8 + F16 mmproj) | **Text+Image only** (PR `#35288` open); **Audio/Video needs POSIX CLI + FFmpeg** | **Top watchlist** (not ready today) |
| **`jinaai/jina-embeddings-v5.1-omni-nano`** (`small`) | Nov–Dec 2026 (`arXiv:2612.31221`) | **947.6M** (`1,559M` small; 635M audio!) | Yes *(per task LoRA)* | 8K (`32K`) | 768d (`1024d`) / **MRL 32–1024** | **CC-BY-NC-4.0** ⚠️ | `1,638 MiB` (`2,461 MiB`) | **No** (private fork `jina-ai/llama.cpp` `feat-v5-omni`; `#24955` closed stale) | **Reject** (NC license + fork + 2× size) |
| **`facebook/pe-av-small`** (`base`, `large`) | Dec 2025 (`arXiv:2512.19687`) | **847.0M** (`1.03B`, `2.23B`) | **No** *(3 separate text heads)* | 512 | 1024d / **No MRL** | **Apache-2.0** | None (PyTorch only) | **No** (dual/multi-tower) | **Reject** (no unified space, no code/docs) |
| **`nvidia/omni-embed-nemotron-3b`** | Oct 2025 (`arXiv:2510.03458`) | **4.70B** (Qwen2.5-Omni-3B Thinker) | Yes | 32K | 2048d / **No MRL** | **Non-commercial** ⚠️ (`NVIDIA OneWay NC` + `Qwen Research`) | None | **No** | **Reject** (NC license + 6.3× size + weaker scores) |
| **`LCO-Embedding/LCO-Embedding-Omni-3B-2605`** (`7B`) | Oct 2025 / May 2026 (`arXiv:2510.11693`) | **4.70B** (`8.93B`) | Yes | 32K | 2048d (`3584d`) / **No MRL** | **3B: Ambiguous** *(no `LICENSE` file; NC Qwen2.5-Omni-3B base)*; 7B: Apache-2.0 | `5,950 MiB` (3B Q8 via fork) | **No** (3rd-party fork `ht-llama.cpp`) | **Reject** (7× size, fork, legal ambiguity) |
| **`ATH-MaaS/Ovis-Omni-Embedding-3B`** | Sep 2026 (`arXiv:2609.25165`) | **4.70B** | Yes | 32K | 2048d / post-hoc PCA | **Apache-2.0** *(Alibaba ATH-MaaS)* | None | **No** | **Reject** (4.7B PyTorch/vLLM only) |
| **`BidirLM/BidirLM-Omni-2.5B-Embedding`** | Apr 2026 (`arXiv:2604.02045`) | **2.45B** | Yes | 32K | 2048d / unverified | **Apache-2.0** | Community (`CrispEmbed`) | **No** (custom `CrispEmbed` runtime) | **Reject** (3.3× size, custom runtime, trails EG2 mean) |
| **`MBZUAI/Omni-Embed-Mini-0.9B`** (`2.3B`) | Sep–Oct 2026 (`arXiv:2610.02148`) | **935M** (`2.3B`) | Yes | Unverified *(gated)* | 1024d / MRL | **CC-BY-NC-SA-4.0** ⚠️ *(gated base + NC datasets)* | None (`1.39 GB` 6-graph ONNX) | **No** | **Reject** (NC license + weak 0.9B audio) |
| **`Omni2Vec` / `e5-omni` / `AuroLA-Omni` / `OmniEmbed-v0.1`** | 2025–2026 | **4.70B–8.93B** | Yes | 32K | 2048–3584d / **No MRL** | 3B: NC conflict; 7B: MIT/Apache-2.0 | None | **No** | **Reject** (datacenter 4.7–8.9B only) |
| **`kunal0011/omni-embed-v1`** | Dec 2026 (GitHub only) | **~420M** (SigLIP2-B + CLAP) | Yes | **64** | 1024d / MRL 128–1024 | **Apache-2.0** | None (4-file ONNX) | **No** | **Reject** (64-tok text, 10s audio cap, weak quality) |
| **Legacy (`ImageBind`, `LanguageBind`, `ONE-PEACE`, `ebind-full`)** | 2023–2025 | **1.14B–4.0B** | Yes | **77** | 512–1536d / **No MRL** | ImageBind & ebind: **CC-BY-NC** ⚠️; LanguageBind: MIT | None | **No** | **Reject** (CLIP 77-tok text, poor text/code/audio) |

### 2.2 Cross-Modal Quality Benchmarks (Primary Sources)

| Model | Params | MTEB Multi v2 | MTEB Code v1 | MIEB-lite (Type) / MIEB(130) | MMEB-v2 (Img / Vid / VisDoc) | MMEB-v3 (All / Audio-11) | MVEB (AV Video) | MAEB (Audio) | MSEB Ret (MRR@10) |
| :--- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| **`google/embeddinggemma-2` (768d)** | **0.74B** | **61.36** *(60.5¹)* | **78.68** | **65.67** / **60.0** | **59.01** (57.3 / 50.7 / 67.8) | 42.3–43.1 / 22.9 | 54.6 | 49.87 *(49.3¹)* | **69.54** |
| **`google/embeddinggemma-2` (256d MRL)** | **0.74B** | **60.41** | **76.18** | **64.16** / — | **56.24** (55.5 / 49.3 / 62.6) | — | — | **49.13** | **66.76** |
| **`tencent/WeMM-Embedding-Omni-0.9B`** | **0.96B** | 57.9 *(Ret: 61.0 vs EG2 60.6)* | *Not published* | 62.2 / — | *(73.0 / 66.5 / 78.5)²* | **58.1** / **49.9** | **63.2** | **59.7** | *Not published* |
| **`jina-v5.1-omni-nano`** *(CC-BY-NC)* | 0.95B | **65.5** | *Not published* | — / 55.4 | *(v5: 31.6 / 30.7 / 71.3)* | 42.2 / 36.0 | 49.5 | 53.9 | *Not published* |
| **`jina-v5.1-omni-small`** *(CC-BY-NC)* | 1.56B | **67.1** | *Not published* | — / 60.2 | — | 43.5 / 36.2 | 55.2 | 55.1 | *Not published* |
| **`facebook/pe-av-small`** (`large`) | 0.85B (`2.23B`) | N/A | N/A | N/A | N/A | N/A | 52.2 (`54.3`) | N/A | N/A |
| **`nvidia/omni-embed-nemotron-3b`** *(NC)* | 4.70B | 47.6 | *Not published* | — / 44.5 | 52.04 (43.4 / 41.4 / 72.3) | 43.6 / 36.5 | 42.8 | 48.3 | *Not published* |
| **`LCO-Embedding-Omni-3B-2605`** | 4.70B | *(Eng v2: 63.9 vs EG2 63.86)* | 76.09 | **66.7** / — | — | *Not published* | *(VidRet-2: 70.47)* | *(Type: 58.2)* | *Not published* |
| **`ATH-MaaS/Ovis-Omni-Embedding-3B`** | 4.70B | 60.2 | *Not published* | — / 60.9 | **75.58** (77.6 / 65.0 / 78.3) | **58.5** / **50.1** | **66.3** | **61.1** | *Not published* |
| **`BidirLM/BidirLM-Omni-2.5B`** | 2.45B | 63.5 | *Not published* | 56.0 / 54.4 | — | 40.8 / — | 52.5 | 52.4 | *Not published* |

*Notes:* ¹ Re-evaluated scores in `arXiv:2612.31221` Table 9 / `arXiv:2612.15097` Tables 3–8 under slightly different prompt templates; ² MMEB-v3 image (37), video (18), visdoc (24) sub-scores.

### 2.3 Deep-Dive on the Only Real 4-Modality Watchlist Model: `tencent/WeMM-Embedding-Omni-0.9B`

Released December 7–10, 2026 (`arXiv:2612.15097`, Apache-2.0), `WeMM-Embedding-Omni-0.9B` pairs a Qwen3.5 Gated DeltaNet backbone (`752.2M`, 3:1 linear/full attention, 262K ctx) with a Qwen3.5 ViT (`100.6M`) and a Whisper-12L + 2L Q-Former audio encoder (`107.9M`, compressing audio to **5 tokens/sec** vs. EG2's 25 tokens/sec). It supports native joint audio+video track encoding and MRL (`64..1024`), crushing EG2 on environmental audio (`MAEB 59.7 vs 49.3`, where EG2 struggles on non-speech datasets like Clotho `10.7`), MMEB-v3 (`+15.0 pts`), and MVEB (`+8.6 pts`).

**Why it is NOT viable for Strikebrain Viewer today:**
- **Runtime mismatch:** Upstream `llama-server` (via open PR `#35288`) only handles **Text + Image** (`--pooling last`, trailing `<embedding>` token ID `248077`). Audio and video require Tencent's custom C++ batch CLI (`wemm-native-embed`), which uses POSIX-only `<spawn.h>` / `posix_spawn` to shell out to external `ffmpeg`/`ffprobe` (does not compile on Windows, exposes no HTTP server, and violates `docs/PRODUCT.md` Principle 6 & `docs/SECURITY.md`).
- **2× heavier footprint & slower text/code indexing:** Protecting the 248K vocabulary table in BF16 makes the Q4_K_M / Q8_0 GGUFs `1,095–1,210 MiB` plus `196 MiB` vision + `206 MiB` audio `mmproj` = **`1,496–1,611 MiB`** (vs. EG2's `697–825 MiB`), and the 752M LM backbone is **2.8× larger** than EG2's 271M text tower.
- **Unverified gaps:** Neither MTEB Code v1, 256d MRL degradation, nor inference latency is published in `arXiv:2612.15097`.

*Watch trigger:* Re-evaluate only if/when Whisper+Q-Former audio `mtmd` lands in upstream `ggml-org/llama.cpp` and local benchmarking confirms competitive MTEB Code and 256d MRL quality.

---

## 3. Fast Vision-Language, Dual-Encoder, and Split-Stack Alternatives (No Audio or Modular Audio)

### 3.1 Fast Dual-Encoder Vision-Language & Modular Audio Encoders

| Model (Canonical HF ID) | Exact Params (V + T) | Text Ctx | Dim / MRL | Languages | License | Speed / Latency (Primary Source) | Quality Notes vs. EG2 | `llama-server` Support |
| :--- | :--- | :---: | :--- | :--- | :--- | :--- | :--- | :--- |
| **`google/siglip2-base-patch32-256`** / **`patch16-224`** / **`naflex`** | **375–377M** *(93–95M V + 282M T; **197M** is 256K vocab!)* | **64 tok** | 768d / **No** | Multilingual | **Apache-2.0** | **6.3–9.9 ms img + 6.3 ms txt** (iPhone 12 Pro Max CoreML, `arXiv:2508.20691` Tab. 8) | Strong zero-shot photo/XM3600 (`B/16` COCO T→I `52.1`, XM3600 `40.3`); **unusable for code/docs**; `So400m` is **1.14B** (>EG2!) | **No** (`#17635` declined); needs `ort` or `candle`/`burn` |
| **`apple/MobileCLIP2-S0 / S2 / S3 / S4 / B`** | **75M–445M** (`S2`: 36V+63T; `S3`: 125V+124T) | **77 tok** | 512–768d / **No** | English-only | **BLOCKED: `apple-amlr`** ⚠️ (Research only) | **1.5–19.6 ms img + 3.3–6.6 ms txt** (CoreML) | Fastest photo encoder on Apple Silicon (`S3` IN-1k `80.7`, `14.6 ms` total), but **strictly non-commercial** | **No** |
| **`facebook/PE-Core-T16 / S16 / B16 / L14`** | **50M / 60M / 400M / 630M** | **32 tok** (72 on G14) | 512–1024d / **No** | English-only | **Apache-2.0** | Not published (ViT-B/16 / ViT-S/16 class) | Best CLIP-class zero-shot video (`B16` VTT T→V `47.6` vs SigLIP2 `38.5`); **32-tok cap** unusable for text/code | **No** |
| **`nomic-ai/nomic-embed-vision-v1.5` + `text-v1.5`** | **229.7M** (93M V + 137M T) | **8,192 tok** | **768d / MRL 64–768** | English-only *(not aligned to `v2-moe`)* | **Apache-2.0** | Fast dual encoder (official ONNX for both) | Shared 256d MRL space, **but** terrible on visual docs (`12.9` ViDoRe vs EG2 `67.8`), English-only, no video/audio, outdated 2024 text/code | Text only (`vision-v1.5` unsupported upstream) |
| **`jinaai/jina-clip-v2`** | **865.3M** (304V + 561T) | 8,192 tok | 1024d / MRL 64–1024 | 89 langs | **BLOCKED: `cc-by-nc-4.0`** ⚠️ | Official ONNX | Good multilingual photo+text, weaker ViDoRe (`53.6`), non-commercial | **No** (PR `#16574` unmerged) |
| **`BAAI/BGE-VL-base`** (`large`) / **`qihoo360/fg-clip2-base`** | **149.6M** (`427.6M`) / **383.8M** | 77 / 64–196 tok | 512–768d / **No** | EN / EN+ZH | **MIT** / **Apache-2.0** | Standard CLIP B/16 speed | Niche composed/caption retrieval; unsuitable for code/long docs | **No** |
| **`facebook/metaclip-2-*`** / **`OpenEmbed-0.8B`** | 390–588M / 853M | 77 tok / 262K | 384–1024d | Multi / EN | **BLOCKED: `cc-by-nc-4.0`** ⚠️ | — | Non-commercial weights | **No** |
| **Audio Pairing: `laion/clap-htsat-unfused`** (`larger_clap_general`) | **153M** (`194M`) | 514 tok | 512d / **No** | English-only | **Apache-2.0** / CC0 | Fast (~30M HTSAT audio tower; community ONNX) | **Scores 15–17 pts BELOW EG2 on MAEB** (`33.0–35.0` vs `49.9`); strong ESC-50 (`93.3`), weak speech; **disjoint vector space** | **No** |
| **Audio Pairing: `microsoft/msclap`** / **`MuQ-MuLan`** / **`AudioMAE`** | 160M / 630M / 86M | Short / N/A | 512–1024d | EN / EN+ZH | `msclap`: Ms-PL; `MuQ`/`AudioMAE`: **CC-BY-NC** ⚠️ | — | `msclap` MAEB `34.0` (−16 vs EG2); `AudioMAE` has **no text encoder** | **No** |

### 3.2 Compact VLM-Backbone Vision-Language Embedders (0.44B–3.8B, No Audio)

| Model (Canonical HF ID) | Exact Params | Modalities | Ctx | Dim / MRL | License | MMEB-v2 (Img / Vid / VisDoc / All) | `llama-server` GGUF Status & Speed Reality |
| :--- | ---: | :--- | :---: | :--- | :--- | :--- | :--- |
| **`WorldSeek-AI/WorldSeek-Embedding-Mini`** | **438.8M** *(distilled EG2, audio stripped)* | T, I, I+T *(no A/V)* | 8K | 768d *(256d MRL unverified)* | **Apache-2.0** | Img **60.8** (vs EG2 57.3); MTEB Multi `57.8` | **Official `283 MB` GGUF + `mmproj`** tested on `llama.cpp >= b12774` (`196 MB` packed 3/4-bit; `225 MB` ONNX). Same layer geometry as EG2—saves RAM/bandwidth, **not** a major compute speedup, drops Audio & Video. |
| **`Qwen/Qwen3-VL-Embedding-2B`** *(no `<2B` exists)* | **2.13B** | T, I, Vid, VisDoc *(no A)* | 32K | 2048d / **MRL 64–2048** | **Apache-2.0** | **75.0 / 61.9 / 79.2 / 73.2** *(256d Img: 73.5)* | **~3× slower/larger than EG2** (`1.1–1.8 GB` + `819 MB` F16 mmproj). Upstream `llama-server` still has open PR `#19694` + V-L embedding bugs (`#20863`, `#25088`, `#26201`), manual chat template required, `support_batch() == false`. |
| **`tencent/WeMM-Embedding-2B`** / **`ATH-MaaS/Ovis-VL-Embedding-2B`** | **2.72B** / **~2.2B** | T, I, Vid, VisDoc *(no A)* | Long | 2048d / MRL (`WeMM`: 98.7% @256d) | **Apache-2.0** | **77.9** (`WeMM`) / **77.5** (`Ovis`) | Late-2026 2B VL SOTA (+18–19 pts over EG2), but **3–4× heavier**, no Audio, early Qwen3.5 GGUF maturity. |
| **`nvidia/Nemotron-3.5-Embed-1B`** / **`llama-nemotron-embed-vl-1b-v2`** | **1.55B** / **1.68B** | T, Doc Img *(no Vid/A)* | 32K / 10K | 2048d / MRL 512–2048 (`3.5`) | OpenMDW-1.1 / NVIDIA Open | Weak natural images (`MIEB 37.7`, `DOCCI 46.5`); strong PDFs | 2× heavier than EG2; `llama-server` image embeddings **not wired** (`W4D` GGUF is text-only). |
| **`jinaai/jina-embeddings-v4`** / **`nomic-embed-multimodal-3b`** | **3.75B** | T, I, VisDoc | 32K | 2048d MRL / 128d ColPali | **BLOCKED: Qwen Research License** ⚠️ | High VisDoc (`ViDoRe 84.1–90.2`) | Non-commercial (inherited from `Qwen2.5-VL-3B`); 5× heavier; ColPali multi-vectors break single-vector Atlas. |
| **`GME-Qwen2-VL-2B` / `Ops-MM-2B` / `VLM2Vec-V2`** | **2.21B** | T, I, Vid, VisDoc | 32K | 1536d / **No MRL** | **Apache-2.0** | 55.3–64.6 | Superseded by `Qwen3-VL-Embedding-2B` (`73.2`) and `WeMM-Embedding-2B` (`77.9`). |

### 3.3 Architectural Warning: Why "Split-Encoder" Stacks Break Core Strikebrain Features

A tempting idea for speed is combining **three fast specialists**—e.g., `SigLIP 2 B/32` (photos/video at `6 ms/img`) + a fast text/code encoder + `LAION-CLAP` (audio). This fails Strikebrain Viewer's core architecture for three mathematical and systems reasons:

1. **Incommensurable cosine geometries:** CLIP/SigLIP image-text cosines cluster around `0.15–0.35`, whereas dense text encoders cluster around `0.60–0.85`. Merging hits across disjoint spaces requires 3× query encodings per keystroke plus brittle per-modality calibration or RRF-only merging.
2. **Core cross-modal UX breaks:** Strikebrain Viewer's **2D Semantic Atlas**, **Compass axes**, **few-shot Rocchio Concepts**, **Live Companion Rail**, and cross-modal **Find Similar** rely on text, code, images, audio, and video inhabiting **one shared $\mathbb{R}^{256}$ metric space**. Disjoint encoders fracture the Atlas into isolated modality islands and eliminate Image↔Code, Audio↔Video-frame, and mixed-seed Concept learning.
3. **Runtime & memory overhead:** None of `SigLIP 2`, `PE-Core`, `Nomic Vision`, or `CLAP` run in `llama-server` (`llama.cpp#17635`). Loading a second native runtime (`ort` or `burn-wgpu`) plus 3 separate models (`377M SigLIP2` + `153M CLAP` + `97M–271M text` = **627–801M total**) matches or exceeds `EmbeddingGemma 2`'s 744M footprint while losing unified geometry and dropping audio quality by 15+ MAEB points.

*Conclusion:* Dual-encoder vision models only make sense as an explicit, honest **"Fast Photo & Video Search (No Text/Code/Audio)"** mode—and only if/when Strikebrain adopts a pure-Rust cross-platform GPU runtime (`burn-wgpu`, or `candle` once Vulkan lands).

---

## 4. Fast Text & Code Embedding Alternatives (for Text+Code Mode & Instant Indexing)

Strikebrain Viewer already supports `MediaIndexing::Disabled` (`media_enabled: false`), which loads only `EmbeddingGemma 2`'s 271M text backbone (`176 MB Q4` / `310 MB Q8`). For large codebases, Markdown vaults, and log directories, we evaluated sub-600M text/code encoders and 2026 static token-lookup models.

### 4.1 Master Text & Code Comparison (Verified Against `llama.cpp b13591`)

| Model (Canonical HF ID) | Params (Active) | Disk Size (Q4 / Q8) | Max Ctx | Dim / MRL 256d? | Pooling *(critical!)* | Multi-lingual | MTEB Multi v2 / Eng v2 / Retrieval | Code Score (MTEB Code v1 or CoIR) | Rel. Speed vs EG2-270M | License | `b13591` GGUF? |
| :--- | :--- | :--- | :---: | :--- | :---: | :---: | :--- | :--- | :--- | :--- | :--- |
| **`google/embeddinggemma-2`** *(text-only baseline)* | **271M** (130M trf) | `176 / 310 MB` | 8K | 768d / **Yes** | `mean` | 100+ | ML `61.36` (`60.41`@256d); Eng `68.46` | **Code v1: `78.68` (`76.18` @256d)** | **1.0×** | **Apache-2.0** | **Yes** (native) |
| **`MongoDB/voyage-4-nano`** *(Jan 2026)* | **346.5M** (180M trf, 12L) | `— / 374 MB` | **32K** | 2048d / **Yes** | `mean` | Multi | **RTEB `70.36`**; **ViDoRe-V3 MD `53.34`** (vs EG2 `47.63`); Long `74.93`; BEIR `49.93` | Voyage Code `80.66%` *(Code v1 N/R)* | ~0.8–0.9× | **Apache-2.0** | **Yes** (official GGUF) |
| **`Qwen/Qwen3-Embedding-0.6B`** | **596M** (28L) | `397 / 639 MB` | **32K** | 1024d / **Yes** | **`last`** | 100+ | ML **`64.33`**; Eng **`70.70`**; BEIR `55.52` | Code v1: `75.41` *(−3.3 vs EG2)* | ~0.4–0.5× | **Apache-2.0** | **Yes** (official GGUF) |
| **`microsoft/harrier-oss-v1-270m`** (`0.6b`) | **268M** (`596M`) | `253 / 292 MB` (`639`) | **32K** | 640d (`1024d`) / **No** | **`last`** | 94 | **MMTEB `66.5`** (`69.0`) | *Not published* | ~1.0× (`0.45×`) | **MIT** | **Yes** (community GGUF) |
| **`ibm-granite/granite-embedding-97m-multilingual-r2`** *(Apr 2026)* | **97.4M** (12L ModernBERT) | `106 / 115 MB` | **32K** | 384d / **No** | **`cls`** | Multi | ML Ret **`59.6–60.3`**; LongEmbed `65.5` | Code v1: `60.5` *(−18 vs EG2)* | **~2.5–3.5×** | **Apache-2.0** | **Yes** (explicit in `b13591`) |
| **`ibm-granite/granite-embedding-small-english-r2`** | **47.7M** (12L ModernBERT) | `43 / 52 MB` | 8K | 384d / **No** | **`cls`** | EN only | BEIR `50.9`; MTEB v2 `61.1`; LongEmbed `61.9` | CoIR: `53.8` | **~3–4×** | **Apache-2.0** | **Yes** (explicit in `b13591`) |
| **`Alibaba-NLP/gte-modernbert-base`** | **149M** (22L ModernBERT) | `105 / 160 MB` | 8K | 768d / **No** | **`cls`** | EN only | BEIR **`55.33`**; MTEB v1 `64.38`; LoCo `88.88` | **CoIR: `71.5–79.3`** | **~1.3–1.6×** | **Apache-2.0** | **Yes** (community GGUF) |
| **`MongoDB/mdbr-leaf-ir`** / **`mdbr-leaf-mt`** | **22.6M** (6L BERT) | `~25 MB` Q8 | **512** | 768/1024d / **Yes** | `mean` | EN only | **#1 BEIR ≤100M: `53.55`** (`ir`); Eng v2 `63.97` (`mt`) | Weak–Mod *(N/R)* | **~6.5–7×** | **Apache-2.0** | `mt`: **Yes**; `ir`: **Blocked** (`2_Dense` `bias: true` fails `bert.py`) |
| **`minishlab/blink-8M`** *(Nov 2026, STATIC)* | **7.7M** (**0 active**) | **`30.7 MB`** FP32 (`~15 MB` FP16) | ∞ | **256d native** | mean LUT | EN only | Eng v2 **`55.35`** (Ret `38.86`); Decon-BEIR `45.0` | Use `blink-code-16M` | **~5,000× CPU** (`218K docs/s`) | **MIT** | **Pure Rust** (no sidecar!) |
| **`minishlab/blink-code-16M`** *(Nov 2026, STATIC)* | **16.0M** (**0 active**) | **`64.0 MB`** FP32 (`~32 MB` FP16) | ∞ | **256d native** | mean LUT | Code+EN | Code-specialized | **CoIR `46.82` / `49.36` hybrid w/ BM25** (vs BM25 `42.31`) | **~5,000× CPU** | **MIT** | **Pure Rust** (no sidecar!) |
| **`minishlab/blink-multilingual-64M`** *(Nov 2026, STATIC)* | **64.0M** (**0 active**) | **`256 MB`** FP32 (`~128 MB` FP16) | ∞ | **256d native** | mean LUT | **100+** | **MMTEB `51.60`** (Ret **`47.52`**, 99.1% of Language-agnostic BERT Sentence Embedding) | Weak | **~5,000× CPU** | **MIT** | **Pure Rust** (no sidecar!) |
| **Rejected Text Models** *(verified blockers)* | — | — | — | — | — | — | — | — | — | — | — |
| `google/embeddinggemma-300m` (v1) | 308M | `334 MB` | **2K** | 768d / Yes | `mean` | 100+ | ML `61.15` | Code v1 `68.76` *(−10 vs v2)* | ~1.0× | **Gemma Terms of Use** (gated) | Obsolete vs EG2 |
| `jina-embeddings-v5-text-nano` (`small`) / `jina-code-0.5b` | 239M / 677M / 494M | `233 / 639 / 531 MB` | 8K–32K | 768–1024d / Yes | `last` | 119+ | Strong (`65.5–67.7` MMTEB; `78.72` code) | `78.72` (`code-0.5b`) | 0.5–1.4× | **CC-BY-NC-4.0** ⚠️ | **Disqualified (NC)** |
| `nomic-embed-text-v2-moe` / `v1.5` | 475M (305M) / 137M | `512 / 146 MB` | **512** / 8K | 768d / Yes | `mean` | 100 / EN | `v2` crippled by **512 ctx** + 512 MB disk; `v1.5` outdated EN-only | Weak–Mod | 0.8× / 1.5× | Apache-2.0 | Outclassed |
| `Snowflake/snowflake-arctic-embed-m-v2.0` | 305M | None | 8K | 768d / Yes | `cls` | Multi | BEIR `55.4` | CoIR `52.2` | ~1.1× | Apache-2.0 | **Broken in `b13591`** (`GteModel` unreg, PR `#34146`) |
| `perplexity-ai/pplx-embed-v1-0.6b` / `microsoft/bitnet-embedding-*` | 596M / 270–600M | `639` / `368–428 MB` | 32K | 1024 / 640d | `mean` / `last` | Multi | `pplx` Code `75.85` (<EG2, 2× slower); `bitnet` needs **`bitnet.cpp` fork** + no MRL | — | 0.45× / 1.6× CPU | MIT | Reject |
| `BAAI/bge-m3` / `bge-small` / `e5-small` / `MiniLM-L6` | 22–568M | `25–635 MB` | 256–8K | 384–1024d / **No** | `cls`/`mean` | Varies | `bge-m3` GGUF drops sparse+ColBERT; 22–118M BERTs superseded by Granite R2 / Leaf / Blink | Weak | 0.5–7× | MIT / Apache-2.0 | Superseded |

### 4.2 Why Nov 2026 Static Embeddings (`minishlab/blink-*`) Are a Unique Opportunity

MinishLab's November 2026 `blink-*` family (`MIT`, native **256d**, completely superseding `potion-*` and `static-retrieval-mrl-en-v1`) runs **zero transformer layers**: tokenize text → lookup rows in a `[vocab × 256]` matrix → mean-pool → L2 normalize.

- **Speed:** `minishlab/blink-8M` benchmarks at **`218,289 docs/sec` on CPU** (`2,174×` faster than `all-MiniLM-L6-v2` and `>20,000×` faster than `bge-base-en-v1.5`, per `MinishLab/model2vec/results/make_speed_vs_mteb_plot.py`). Indexing 100,000 text/code files takes **under 1 second on CPU** with zero GPU contention and zero `llama-server` process.
- **Quality trade-off:** Static embeddings cannot perform syntactic or compositional reasoning. Even `blink-code-16M` fused with BM25 scores `49.36` on CoIR (beating BM25's `42.31` by `+7.05 pts`), vs. `EmbeddingGemma 2`'s `76.18` on MTEB Code v1.
- **Best role in Strikebrain Viewer:** Either (a) an optional **"Instant / Battery-Saver (Text & Code)"** model profile for CPU-only/low-RAM laptops, or (b) a future **zero-wait Phase-1 semantic layer** while `EmbeddingGemma 2` indexes in the background.
- **Zero-sidecar, `deny.toml`-clean Rust implementation:** Do **not** add `model2vec-rs 0.6.1` directly (its `Cargo.toml` uses `license-file = "LICENSE"` instead of SPDX `license = "MIT"`, which triggers a `cargo deny` non-standard license failure, and pulls `hf-hub`/`ureq`). Instead, implement the lookup in ~50 lines of `#![forbid(unsafe_code)]` Rust using **`safetensors = "0.8.0"`** (`Apache-2.0`) and **`tokenizers = { version = "1.0.1", default-features = false, features = ["wordpiece", "bpe", "unigram", "normalizers", "serialize"] }`** (`Apache-2.0`, released 2026-12-24—dropped C `onig` for pure-Rust `fancy-regex`, with every transitive dependency verified inside Strikebrain Viewer's existing `deny.toml` license allowlist).

---

## 5. Runtime Evaluation: Staying on `llama-server` vs. Adding Another Runtime

Evaluated against `docs/PRODUCT.md` Principle 6 (minimize external binaries), `docs/SECURITY.md` (`#![forbid(unsafe_code)]`, `deny.toml` allowlist, code-signing/notarization on macOS/Windows/Linux), and cross-platform GPU reality:

| Runtime | Version (Dec 2026) | `deny.toml` / `unsafe` | macOS GPU | Windows GPU | Linux GPU | Viability for Strikebrain Viewer |
| :--- | :--- | :--- | :--- | :--- | :--- | :--- |
| **`llama-server` sidecar** *(current)* | `b13591` → `b13792` | MIT; 0 Rust `unsafe` | **Metal** | **Vulkan** | **Vulkan** | **Keep.** Zero new binaries; supports `embeddinggemma-2`, `voyage-4-nano`, `granite-r2`, `gte-modernbert`, `Qwen3-Embedding`, `bge-*`, `nomic-bert`. Cannot run dual-encoder CLIP/SigLIP/PE-AV (`#17635`). |
| **Pure-Rust Static LUT** (`safetensors` + `tokenizers 1.0.1`) | `0.8.0` / `1.0.1` | **Pass** (Apache-2.0/MIT/Unicode-3.0); 0 `unsafe` | CPU (sub-ms) | CPU (sub-ms) | CPU (sub-ms) | **Ship-ready today.** Adds **zero external binaries** and ~50 lines of Rust; powers `minishlab/blink-*` native 256d text/code embeddings. |
| **ONNX Runtime (`ort` `load-dynamic`)** | `2.0.0-rc.15` + ORT `v1.32.0` | **Pass** (with `default-features = false, features = ["std", "load-dynamic", "api-31"]`) | CoreML (static shapes only; slow/broken on dynamic `MatMulNBits`) | DirectML / WebGPU (separate plugin EPs) | WebGPU / CPU (separate plugin EP) | **Avoid as a 2nd sidecar.** Adds `20–97 MB` of C++ dylibs + extra plugin EPs + signing complexity alongside `llama-server`. Only justifiable if replacing `llama-server` outright. |
| **`burn` + `burn-wgpu`** | `0.22.1` (`0.23-pre`) | **Pass** (MIT/Apache-2.0); 0 `unsafe` | **Metal** (`wgpu`) | **Vulkan / DX12** (`wgpu`) | **Vulkan** (`wgpu`) | **Best long-term zero-sidecar GPU path**, but high engineering cost today: lacks ready-made SigLIP 2 / PE-AV / EG2 ports, and `burn-onnx` lacks `MatMulNBits` (FP16/FP32 only). |
| **`candle`** (`huggingface/candle`) | `0.11.1` | **Pass** (MIT/Apache-2.0) | **Metal** | CUDA only (**no Vulkan/DX12**) | CUDA only (**no Vulkan**) | **Blocked for Windows/Linux non-NVIDIA users:** Vulkan 10-PR stack (`#4289–#4299`, Dec 2026) and `wgpu` (`#3379`) remain unmerged, despite having the best Rust model zoo (`siglip`, `mobileclip`, `modernbert`, `gemma4`). |
| **`tract`** (`sonos/tract`) | `0.22.7` (`0.23.13-pre`) | **Pass** (MIT/Apache-2.0) | Metal (`0.23`) | `tract-wgpu` unreleased (`0.23-pre`) | `tract-wgpu` unreleased | **Watch closely:** `tract-onnx` already implements `MatMulNBits` (2/4/8-bit), but `tract-wgpu` is not yet published to crates.io. |

---

## 6. Recommended User-Selectable Model Roadmap & Codebase Prerequisites

### 6.1 Concrete Model Options to Offer Users (Phased)

Rather than replacing `EmbeddingGemma 2`, offer clear, honest tiers that match real library shapes while adding **zero new external binaries**:

1. **Phase 0 — Speed Up Existing `EmbeddingGemma 2` First (Highest ROI, Zero UX Disruption):**
   - Upgrade pinned `llama-server` from `b13591` → `b13792`+ (PRs `#35273`, `#36083`, Vulkan `MUL_MAT`/FA fixes).
   - **Investigate a split Vision-Only `mmproj` (`~227 MB` Q8 or `~124 MB` Q5_0)** for users who disable audio indexing or want lighter RAM/download on photo libraries (`libmtmd` already supports `clip.has_audio_encoder = false`; requires hosting a pinned, SHA-256-verified build or upstreaming `--mmproj-vision-only` to `llama.cpp`).
   - **Track / contribute upstream `llama-server` cross-slot `mtmd` batching** so `mtmd_graph_gemma4v::support_batch()` actually batches 4 images in parallel across `-np 4` slots instead of serializing at batch size 1.
2. **Phase 1 — Add Zero-Sidecar & Drop-In 256d Text+Code Options (Zero `slab.rs` Changes):**
   - **Option A — `Instant (Text & Code)`:** Pure-Rust **`minishlab/blink-multilingual-64M`** (or `blink-8M` 31 MB + `blink-code-16M` 64 MB, MIT, native **256d**, >200K docs/s on CPU). Ideal for huge codebases, battery/CPU-only machines, and zero-download-friction onboarding.
   - **Option B — `Long-Doc / Markdown (32K, Text & Code)`:** **`MongoDB/voyage-4-nano`** (346M, Apache-2.0, `374 MB` official Q8 GGUF, native `b13591`, **256d MRL**, 32K ctx). Run head-to-head on `just bench-models` (and a Markdown/Code corpus) against EG2-270M before shipping.
3. **Phase 2 — Add Fast Neural Small-Transformer Text+Code Option (Requires Variable-Width `slab.rs`):**
   - **Option C — `Fast Neural (Text & Code)`:** **`ibm-granite/granite-embedding-97m-multilingual-r2`** (97M, 32K ctx, `115 MB` Q8, Apache-2.0, ~3× faster than EG2, native `b13591`) or **`granite-embedding-small-english-r2`** (47M, 8K ctx, `52 MB` Q8, ~3–4× faster). Requires widening `slab.rs` from fixed `256` to `384`.
4. **Phase 3 — Re-Evaluate Multimodal Upgrades When Upstream Conditions Clear:**
   - **4-Modality upgrade:** Re-evaluate **`tencent/WeMM-Embedding-Omni-0.9B`** once upstream `llama-server` supports Whisper+Q-Former audio/video `mtmd` and MTEB Code + 256d MRL are verified.
   - **Heavy Pro Vision+Video+Doc tier (no audio):** Re-evaluate **`Qwen/Qwen3-VL-Embedding-2B`** (or `WeMM-Embedding-2B`) once `llama.cpp` PR `#19694` and V-L embedding bugs settle.
   - **Ultra-fast Photo+Video-only tier (5–15× faster on images):** Re-evaluate **`google/siglip2-base-patch32-256`** / **`patch16-naflex`** or **`facebook/PE-Core-B16-224`** once pure-Rust cross-platform GPU (`candle` Vulkan PRs `#4289–#4299`, `tract-wgpu 0.23`, or `burn-wgpu`) matures enough to avoid shipping a second C++ sidecar.

### 6.2 Required Codebase Changes in Strikebrain Viewer Before Adding Any Non-EG2 Model

Six concrete coupling points in the current codebase must be generalized before shipping multiple model families:

1. **Stop hardcoding `--pooling mean` (`crates/viewer/src/search/backend/llama.rs:571-572`):**
   `llama-server` overrides a GGUF's embedded `general.pooling_type` whenever `--pooling` is explicitly passed (`src/llama-context.cpp:332-338`). Parameterize `--pooling` per model descriptor (or omit it when the GGUF carries verified metadata); otherwise `cls`-pooled (`granite-r2`, `gte-modernbert`) and `last`-pooled (`Qwen3-Embedding`, `WeMM`) models will silently return degraded vectors.
2. **Move prompt templates, normalization, and token estimation onto a `ModelSpec` (`backend.rs:132`, `encoder.rs:425`, `llama.rs:64`):**
   `format_query` (`"task: search result | query: ..."`), `format_passage` (`"title: ... | text: ..."`), and `estimate_text_tokens` (Gemma digit-splitting heuristic) are `EmbeddingGemma 2`-specific. `voyage-4-nano` requires `"Represent the query for retrieving supporting documents: "` / `"Represent the document for retrieval: "` + Unicode NFC; `granite-r2` and `blink-*` expect raw text without prefixes.
3. **Separate Model Family from Precision Profile & Namespace Saved Concepts (`pack.rs:47`, `persist/format.rs:101-114`):**
   Today `ModelProfile` only varies precision (`CompactQ4` / `BalancedQ8` / `FullBf16`) within one vector space (`>0.9999` cosine parity), so `ConceptFile` stores `weights` and `example_vectors` directly in `state.json` without a model identifier. Switching between **different model families** creates an incompatible vector space:
   - SQLite indexes are already safely isolated by `index_namespace` (`pack.rs:114`).
   - `ConceptFile` must record the `model_family` (or recompute classifier weights from `positives`/`negatives` under the active model's index) so saved Concepts never score vectors from a mismatched space.
4. **Vector width (`slab.rs:38`):**
   `const _: () = assert!(WIDTH == 256, "BinaryCode assumes 256-dim embeddings");` works unmodified for all **256d / 256d MRL** candidates (`EmbeddingGemma 2`, `blink-*`, `voyage-4-nano`, `Qwen3-Embedding-0.6B`, `WeMM-Embedding-Omni-0.9B`). Supporting fixed-384d models (`granite-r2`) requires generalizing `BinaryCode` and `dot` over supported widths (e.g., `256` and `384`).
5. **Modality-aware UI honesty (`docs/PRODUCT.md` Principle 4, `explorer_panel/content/storage.rs`):**
   When a user selects a Text+Code-only model (`blink-*`, `voyage-4-nano`, `granite-r2`), hide/disable `VisionDetail` and media-pack controls and surface clearly in Index Settings and Search that Images, Audio, and Video are not semantically indexed under that model (filename/metadata search still works).
6. **Pinned verification (`docs/SECURITY.md` Principle 7):**
   Every added model pack (GGUF or `safetensors` + `tokenizer.json`) must pin an immutable Hugging Face commit SHA, exact byte length, and SHA-256 digest in `pack.rs`, verifying before atomic rename.

---

## 7. Primary Sources

### Models & Papers
- **EmbeddingGemma 2:** `https://huggingface.co/google/embeddinggemma-2`, `https://huggingface.co/ggml-org/embeddinggemma-2-GGUF`, `https://huggingface.co/unsloth/embeddinggemma-2-GGUF`, `https://huggingface.co/lufficcv/embeddinggemma-2-vision-GGUF`, `https://arxiv.org/abs/2610.37364`, `https://blog.google/innovation-and-ai/technology/developers-tools/embeddinggemma-2/`
- **EmbeddingGemma 1:** `https://huggingface.co/google/embeddinggemma-300m`, `https://arxiv.org/abs/2509.20354`
- **WeMM-Embedding-Omni & WeMM-Embedding-2B:** `https://huggingface.co/tencent/WeMM-Embedding-Omni-0.9B`, `https://huggingface.co/tencent/WeMM-Embedding-Omni-0.9B-GGUF`, `https://github.com/Tencent/WeMM-Embedding`, `https://arxiv.org/abs/2612.15097`, `https://huggingface.co/tencent/WeMM-Embedding-2B`, `https://arxiv.org/abs/2608.24053`
- **WorldSeek-Embedding-Mini:** `https://huggingface.co/WorldSeek-AI/WorldSeek-Embedding-Mini`, `https://arxiv.org/abs/2612.28382`
- **Jina Embeddings v4 / v5 / v5.1 / CLIP v2:** `https://huggingface.co/jinaai/jina-embeddings-v5.1-omni-nano`, `https://huggingface.co/jinaai/jina-embeddings-v5.1-omni-small`, `https://arxiv.org/abs/2612.31221`, `https://arxiv.org/abs/2605.08384`, `https://huggingface.co/jinaai/jina-embeddings-v5-text-nano`, `https://arxiv.org/abs/2602.15547`, `https://huggingface.co/jinaai/jina-embeddings-v4`, `https://arxiv.org/abs/2506.18902`, `https://huggingface.co/jinaai/jina-clip-v2`, `https://arxiv.org/abs/2412.08802`, `https://github.com/jina-ai/llama.cpp/blob/feat-v5-omni/JINA-V5-OMNI.md`
- **Meta PE-Core & PE-AV:** `https://huggingface.co/facebook/pe-av-small`, `https://huggingface.co/facebook/PE-Core-B16-224`, `https://github.com/facebookresearch/perception_models`, `https://arxiv.org/abs/2504.13181`, `https://arxiv.org/abs/2512.19687`
- **SigLIP 2 & MobileCLIP 2:** `https://huggingface.co/google/siglip2-base-patch16-224`, `https://huggingface.co/google/siglip2-base-patch16-naflex`, `https://arxiv.org/abs/2502.14786`, `https://huggingface.co/apple/MobileCLIP2-S3`, `https://arxiv.org/abs/2508.20691`
- **Qwen3-VL-Embedding & Qwen3-Embedding:** `https://huggingface.co/Qwen/Qwen3-VL-Embedding-2B`, `https://arxiv.org/abs/2601.04720`, `https://huggingface.co/Qwen/Qwen3-Embedding-0.6B`, `https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF`, `https://arxiv.org/abs/2506.05176`
- **NVIDIA Omni-Embed & Nemotron:** `https://huggingface.co/nvidia/omni-embed-nemotron-3b` (`LICENSE`), `https://arxiv.org/abs/2510.03458`, `https://huggingface.co/nvidia/Nemotron-3.5-Embed-1B-BF16`, `https://arxiv.org/abs/2612.02850`, `https://huggingface.co/nvidia/llama-nemotron-embed-vl-1b-v2`
- **LCO-Embedding, Ovis-Omni, BidirLM-Omni, Omni-Embed-Mini, Omni2Vec, e5-omni:** `https://huggingface.co/LCO-Embedding/LCO-Embedding-Omni-3B-2605`, `https://arxiv.org/abs/2510.11693`, `https://huggingface.co/ATH-MaaS/Ovis-Omni-Embedding-3B`, `https://arxiv.org/abs/2609.25165`, `https://huggingface.co/BidirLM/BidirLM-Omni-2.5B-Embedding`, `https://arxiv.org/abs/2604.02045`, `https://huggingface.co/MBZUAI/Omni-Embed-Mini-0.9B-onnx`, `https://arxiv.org/abs/2610.02148`, `https://arxiv.org/abs/2612.09747`, `https://arxiv.org/abs/2601.03666`
- **Voyage 4 Nano & MongoDB Leaf:** `https://huggingface.co/MongoDB/voyage-4-nano`, `https://huggingface.co/MongoDB/voyage-4-nano-GGUF`, `https://blog.voyageai.com/2026/01/15/voyage-4/`, `https://huggingface.co/MongoDB/mdbr-leaf-ir`, `https://arxiv.org/abs/2509.12539`
- **IBM Granite R2, Alibaba GTE-ModernBERT, Nomic, Microsoft Harrier / BitNet, Perplexity, UltraBERT:** `https://huggingface.co/ibm-granite/granite-embedding-97m-multilingual-r2`, `https://huggingface.co/ibm-granite/granite-embedding-small-english-r2`, `https://huggingface.co/Alibaba-NLP/gte-modernbert-base`, `https://huggingface.co/nomic-ai/nomic-embed-vision-v1.5`, `https://huggingface.co/nomic-ai/nomic-embed-text-v1.5`, `https://huggingface.co/nomic-ai/nomic-embed-text-v2-moe`, `https://huggingface.co/microsoft/harrier-oss-v1-270m`, `https://huggingface.co/microsoft/bitnet-embedding-270m`, `https://arxiv.org/abs/2606.25674`, `https://huggingface.co/perplexity-ai/pplx-embed-v1-0.6b`, `https://arxiv.org/abs/2602.11151`, `https://arxiv.org/abs/2610.38854`, `https://huggingface.co/dmis-lab/UltraBERT-Embed-150M`, `https://arxiv.org/abs/2610.15028`
- **Static Embeddings (`MinishLab` Blink / Potion, Sentence-Transformers Static):** `https://huggingface.co/minishlab/blink-8M`, `https://huggingface.co/minishlab/blink-code-16M`, `https://huggingface.co/minishlab/blink-multilingual-64M`, `https://github.com/MinishLab/model2vec`, `https://github.com/MinishLab/model2vec-rs`, `https://huggingface.co/sentence-transformers/static-retrieval-mrl-en-v1`, `https://huggingface.co/blog/static-embeddings`
- **Audio Encoders:** `https://huggingface.co/laion/clap-htsat-unfused`, `https://arxiv.org/abs/2211.06687`, `https://huggingface.co/microsoft/msclap`, `https://arxiv.org/abs/2309.05767`

### Runtimes & Codebase
- **`ggml-org/llama.cpp` (`b13591` & `b13792`):** `tools/server/server-context.cpp`, `tools/mtmd/mtmd.cpp`, `tools/mtmd/models/{models.h,gemma4v.cpp,gemma4a.cpp,siglip.cpp}`, `src/llama-context.cpp`, `src/llama-quant.cpp`, `conversion/{base,bert,gemma,qwen,qwen3vl}.py`; PRs/Issues `#16574`, `#17635`, `#19694`, `#19826`, `#24955`, `#29556`, `#30054`, `#34146`, `#35273`, `#35288`, `#36083`.
- **Rust/ONNX Runtimes:** `https://github.com/microsoft/onnxruntime` (`v1.32.0`), `https://github.com/pykeio/ort` (`2.0.0-rc.15`), `https://github.com/huggingface/candle` (`0.11.1`, PRs `#4289`–`#4299`, `#3379`), `https://github.com/tracel-ai/burn` (`0.22.1`), `https://github.com/sonos/tract` (`0.22.7` / `0.23.13-pre`), `https://github.com/huggingface/tokenizers` (`1.0.1`), `https://crates.io/crates/safetensors` (`0.8.0`).
- **Strikebrain Viewer Codebase:** `crates/viewer/src/search/pack.rs`, `crates/viewer/src/search/backend.rs`, `crates/viewer/src/search/backend/llama.rs`, `crates/viewer/src/search/encoder.rs`, `crates/viewer/src/search/slab.rs`, `crates/viewer/src/persist/format.rs`, `docs/PRODUCT.md`, `docs/SECURITY.md`, `docs/research/2026-12-08-quantized-multimodal-runtime-adr.md`, `docs/research/2026-12-08-bf16-vs-q8-benchmark.md`.
