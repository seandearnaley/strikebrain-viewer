# Paired BF16 vs. Compact (Q8) Retrieval Quality, Latency & Memory Gate (ENG-14)

- **Date:** 2026-12-08
- **Linear:** ENG-14 (Milestone 4 — Quantized Multimodal Runtime)
- **ADR:** [Quantized Multimodal Runtime ADR](2026-12-08-quantized-multimodal-runtime-adr.md)
- **Harness:** [`crates/viewer/src/search/parity_bench.rs`](../../crates/viewer/src/search/parity_bench.rs)
- **Hardware:** Apple M4 Max (16 cores, macOS arm64), Rust `1.100.0`, ONNX Runtime `v1.32.0`

## 2026-12-24 Update (`llama-server b13591` Metal, STR-44)

Re-run against the current bundled `llama-server` (`b13591`, Metal GPU, 4 parallel slots, 16,384 context) on Apple M4 Max (16 cores, macOS arm64, Rust `1.100.1`) with both pinned `ggml-org/embeddinggemma-2-GGUF` (`6ea3e3a3`) BF16 and Balanced (Q8) model + multimodal projector packs. Resident memory is now measured directly on the live `llama-server` worker PID inside `paired_bf16_vs_q8_benchmark_gate` across Unix (`ps -o rss=`) and Windows (`WorkingSet64`), failing the recipe if the probe fails or drops below `1.50x`:

| Gate / Metric | Full (BF16, Metal) | Balanced (Q8, Metal) | Target / Ratio | Status |
| --- | ---: | ---: | ---: | --- |
| Text embedding cosine parity (256d) | — | **mean `0.99994`** (min `0.99986`) | `>= 0.99` | PASS |
| Image embedding cosine parity (256d) | — | **mean `0.99992`** (min `0.99989`) | `>= 0.99` | PASS |
| Audio embedding cosine parity (256d, `n = 6`) | — | **mean `0.99980`** (min `0.99967`) | `>= 0.99` | PASS |
| Text Semantic / Hybrid RRF NDCG@10 | `1.0000` / `1.0000` | `1.0000` / `1.0000` | delta `< 0.01` | PASS |
| Image Semantic / Hybrid RRF NDCG@10 | `1.0000` / `1.0000` | `1.0000` / `1.0000` | delta `< 0.01` | PASS |
| Image ↔ Image / Audio ↔ Audio Top-1 | `4/4` / — | `4/4` / `4/4` | `>= 0.99` | PASS |
| Paired Top-1 flips (`n = 18`) | — | **`0 / 18`** (semantic & hybrid) | `0` | PASS |
| Live `llama-server` Worker RSS | `1,654.7 MiB` | **`1,014.7 MiB`** | **`1.63x`** (`>= 1.50x`) | PASS |
| Cold worker load | `2,010.8 ms` | **`1,424.1 ms`** | `1.41x` faster | — |
| Query latency (p50 / p95) | `16.9 ms` / `18.9 ms` | **`15.7 ms` / `17.4 ms`** | — | — |
| Text doc batch throughput | `104.7 docs/s` | **`112.2 docs/s`** | — | — |
| Image encode avg | `144.5 ms/img` | **`134.4 ms/img`** | — | — |
| Audio encode avg | `81.6 ms/clip` | **`60.1 ms/clip`** | — | — |

---

## Summary Verdict (Historical 2026-12-08 ONNX Baseline)

**Compact (Q8) passes every Milestone 4 shipping gate** and is validated as the default model profile for fresh installs:

| Gate | Target | Measured (Compact Q8 vs. Full BF16) | Status |
| --- | --- | --- | --- |
| Text embedding cosine parity (256d) | `>= 0.99` | **mean `0.99995`** (min `0.99988`, `n = 42`) | PASS |
| Image embedding cosine parity (256d) | `>= 0.99` | **mean `0.99857`** (min `0.99742`, `n = 6`) | PASS |
| Text Hybrid RRF NDCG@10 delta | `< 0.01` | **`0.0000`** (`1.0000` vs. `1.0000`) | PASS |
| Image Hybrid RRF NDCG@10 delta | `< 0.01` | **`0.0000`** (`1.0000` vs. `1.0000`) | PASS |
| Paired Top-1 flip rate (`n = 18`) | minimal | **`0 / 18` (0.0%)** semantic & hybrid | PASS |
| Isolated Peak RSS reduction (full multimodal) | `>= 1.5x` | **`2.39x`** (`3,211.0 MB` → `1,346.2 MB`, all 3 towers) | PASS |
| Isolated Peak RSS reduction (text-only, ADR) | `>= 1.5x` | **`7.22x`** (`1,968.6 MB` → `272.6 MB`) | PASS |
| On-disk model footprint (Text + Vision) | `>= 1.5x` | **`2.81x`** (`1,521.1 MB` → `541.8 MB`) | PASS |

## Pinned Model Artifacts

- **Full (BF16) baseline:** `google/embeddinggemma-2` revision `f9972ac22e696a105c482202646979e33e4b5a1e` (`1,521.1 MB`, Text + Vision, `lattice-model-embeddinggemma2 0.20.2` on Metal).
- **Compact (Q8) default:** `onnx-community/embeddinggemma-2-ONNX` revision `daa72c51243991dfcaf9f9137d2c573d8f7790c0` (`541.8 MB` core Text + Vision + `340.3 MB` optional Audio = `882.1 MB` total, weight-only INT8 with FLOAT32 activations, `ort 2.0.0-rc.15` + ONNX Runtime `v1.32.0`, `AutoDevicePolicy::PreferCPU`, `intra_threads = 6`).

## Corpus & Evaluation Methodology

The reproducible benchmark harness (`search::parity_bench::paired_bf16_vs_q8_benchmark_gate`) constructs an isolated workspace containing:

- **20 text documents:** Source modules (`src/search/rrf.rs`, `src/stage/disk_cache.rs`, `src/db/wal_writer.rs`, `src/audio/decoder.rs`, `src/ui/sidebar_tree.rs`, `src/net/updater.rs`), confusable design notes covering overlapping concepts (`docs/search_notes.md`, `docs/cache_overview.md`, `docs/sqlite_notes.md`), topical prose (`astronomy`, `cooking`, `music_production`, `gardening`, `architecture`, `oceanography`), and peer log/preset files differing only by opaque codes (`ERR_WAL_4821`/`9317`/`2104`, `SB_KIT_042A`/`097Z`/`551M`).
- **6 synthetic images + 4 cropped/re-toned image probes:** Covers distinct scenes (`sunset_ocean`, `red_checkerboard`, `green_forest`, `starry_night`, `blue_wave_stripes`, `yellow_sunflower`) for both Text → Image and Image ↔ Image nearest-neighbor evaluation.
- **6 synthetic 16 kHz audio clips + 4 gain/phase-perturbed audio probes:** Drum hits, percussion, synth pad, vinyl crackle, emergency siren, and bass arpeggio for Text → Audio and Audio ↔ Audio evaluation on Compact (Q8)'s 300M Conformer tower.

Both profiles run over the exact same files, real `explorer::Tree` filename ranker, real SQLite FTS5 BM25 index (`Index::open`), and real `hybrid::fuse_rrf` pipeline (`k = 60`). Peak RSS is measured in two separate single-profile OS processes (`rss_probe_bf16` and `rss_probe_q8`) via `/usr/bin/time -l` (macOS) or `/usr/bin/time -v` (Linux) so neither process contaminates the other's high-water mark.

## Retrieval Quality Results

### Paired BF16 vs. Compact (Q8)

| Task | Full (BF16) NDCG@10 | Full (BF16) Rec@10 | Compact (Q8) NDCG@10 | Compact (Q8) Rec@10 | Delta |
| --- | ---: | ---: | ---: | ---: | ---: |
| Text Semantic (`n = 14`) | `1.0000` | `1.0000` | `1.0000` | `1.0000` | `0.0000` |
| Text Hybrid RRF (`n = 14`) | `1.0000` | `1.0000` | `1.0000` | `1.0000` | `0.0000` |
| Identifier subset (`n = 8`, symbols + opaque codes) | `1.0000` (sem) / `1.0000` (hyb) | `1.0000` | `1.0000` (sem) / `1.0000` (hyb) | `1.0000` | `0.0000` |
| Text → Image Semantic (`n = 4`) | `1.0000` | `1.0000` | `1.0000` | `1.0000` | `0.0000` |
| Text → Image Hybrid RRF (`n = 4`) | `1.0000` | `1.0000` | `1.0000` | `1.0000` | `0.0000` |
| Image ↔ Image similarity (`n = 4` probes) | `1.0000` (`4/4` Top-1) | `1.0000` | `1.0000` (`4/4` Top-1) | `1.0000` | `0.0000` |

Note on Hybrid RRF vs. semantic-only: On this short-document corpus, EmbeddingGemma 2's 256d vectors already separated every symbol and short log line, and Hybrid RRF preserved `1.0000` NDCG@10 with `0` regressions while also delivering instant `<2 ms` Phase 1 lexical hits (before vector inference completes) and deterministic exact-token dominance verified in unit tests (`crates/viewer/src/search/hybrid.rs`) when identifiers sit inside long prose documents or unindexed folders.

### Compact (Q8) Audio Modality (300M Conformer)

`Full (BF16)` via `lattice-model-embeddinggemma2 0.20.2` does not support the audio encoder; Compact (Q8) enables it natively:

| Task | NDCG@10 | Recall@10 | Top-1 | Encode Speed |
| --- | ---: | ---: | ---: | ---: |
| Text → Audio (`n = 4` synthetic clips) | `0.7654` | `1.0000` | — | `312.8 ms/clip` (~`6–10x` real time) |
| Audio ↔ Audio similarity (`n = 4` perturbed probes) | **`1.0000`** | **`1.0000`** | **`4 / 4`** | `312.8 ms/clip` |

(Real-world speech/music clips such as 11 s `jfk.wav` scored `0.802` vs. `0.582` distractor in the [M4 runtime ADR](2026-12-08-quantized-multimodal-runtime-adr.md).)

## Latency, Throughput & Peak Memory

| Metric | Full (BF16, Metal) | Compact (Q8, CPU 6 threads) | Notes |
| --- | ---: | ---: | --- |
| Cold model load | `1,521.9 ms` | **`586.2 ms`** | **2.60x faster** cold start |
| Query latency (p50 / p95) | `22.1 ms` / `23.7 ms` | `48.8 ms` / `52.5 ms` | Well under 100 ms interactive budget; GPU remains idle for GPUI |
| Text doc batch throughput | `20.3 docs/s` | **`20.7 docs/s`** | Matches Metal BF16 on batched CPU inference |
| Image encode avg (`480x360` / `384x384`) | `1,217.8 ms/img` | `2,616.1 ms/img` | Runs off-GPU in background worker; unpadded patches |
| Audio encode avg (`2–3 s` clips) | Unsupported | **`312.8 ms/clip`** | Pure-Rust HTK 128-bin log-mel + Conformer ONNX |
| Isolated Peak RSS (multimodal probe) | `3,211.0 MB` | **`1,346.2 MB`** | **2.39x lower** even with all 3 Q8 towers loaded (text+vision+audio) |
| Isolated Peak RSS (text-only, ADR) | `1,968.6 MB` | **`272.6 MB`** | **7.22x lower** when vision/audio stay lazily unloaded |
| Disk footprint (Text + Vision) | `1,521.1 MB` | **`541.8 MB`** | **2.81x smaller** core download (`882.1 MB` w/ optional audio) |

## Reproduce

Standard `just check` stays 100% offline and runs the deterministic metric unit tests in `parity_bench.rs` only. To run the full real-model gate locally with both pinned packs installed in `<store>`:

```sh
just bench-models <store>
```

Optionally export structured JSON metrics:

```sh
STRIKEBRAIN_PARITY_REPORT=/tmp/strikebrain-parity-report.json just bench-models <store>
```
