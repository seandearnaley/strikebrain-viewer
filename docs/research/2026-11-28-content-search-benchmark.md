# Browsing a network folder during local content indexing

> **2026-12-08 update (Milestone 4):** For paired BF16 vs. Compact (Q8) retrieval quality, latency, throughput, and isolated Peak RSS benchmarks across Text, Image, and Audio, see [Paired BF16 vs. Compact (Q8) Benchmark Gate](2026-12-08-bf16-vs-q8-benchmark.md) and the [Quantized Multimodal Runtime ADR](2026-12-08-quantized-multimodal-runtime-adr.md).

On an M4 Max, indexing 50 PNGs on an SMB share took 19.29–19.50 seconds. The first matching file appeared in 1.38–1.41 seconds. Opening a new viewer window and searching the unchanged folder took 0.66–0.68 seconds from Return to all 50 files being searchable. This includes opening the model and checking the files’ metadata against the local index.

## Preview latency

Each cell gives the median and 95th percentile in milliseconds for 120 keyboard previews. Paired p95 differences between indexing and idle-before ranged from −0.63 to +0.31 ms. The experiment cannot resolve a consistent indexing penalty on this workload. [Sorted samples in microseconds](2026-11-28-content-search-samples.csv)

| Run | Idle before | Indexing | Idle after | First result | All 50 | Reopen |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 7.76 / 8.93 | 7.14 / 8.30 | 6.98 / 7.90 | 1.384 s | 19.419 s | 0.663 s |
| 2 | 6.94 / 8.04 | 7.29 / 8.35 | 7.55 / 8.27 | 1.400 s | 19.291 s | 0.676 s |
| 3 | 7.39 / 8.20 | 7.52 / 8.41 | 7.76 / 8.59 | 1.405 s | 19.498 s | 0.683 s |

The read-only corpus was one folder of 50 PNGs totaling 141,540,813 bytes. Each run started with an installed model and an empty local index. The completed SQLite database occupied 241,664 bytes. The machine had an Apple M4 Max, 128 GiB of memory and macOS 27.0.1. The test used the workspace development profile with optimized dependencies. The OS, GPU and SMB caches were uncontrolled.

The harness opens a 1000 × 700 GPUI test window. It issues Up and Down through the explorer, waits for the UI executor, renders the frame and checks that the stage selection actually moved. It cycles over five images and discards four warm-up keystrokes per phase. All three active samples began at 1/50 files indexed and ended at 3/50. The 95th percentile is the 114th sorted sample. First-result and completion times start when the simulated consent click returns. The warm run closes the window, opens a new one with the same store and submits the same query.

These timings cover repeated keyboard previews on GPUI’s offscreen test platform. Display presentation, first visits to 120 distinct images, sustained memory pressure, indexing an entire share and CPU-only inference need separate measurements. The machine fetched and verified the initial 1.52 GB model in approximately 15 seconds in a separate run. Download time depends on the connection and host.

## Scoped indexing in 0.1.8

The media filter limits both ranking and encoding. A search also checks compatible indexes from overlapping folders for a matching path, size and modification time. These measurements used read-only SMB sources, isolated local indexes and the installed model on the same M4 Max.

| Search | Files indexed | Time to completion |
| --- | ---: | ---: |
| All in a fresh 16-image subfolder | 16 | 6.55 s |
| All in its parent, starting without image vectors | 58 | 26.47 s |
| All in the same 16-image subfolder after indexing its parent | 16 | 0.66 s |
| Text in the image-only parent, before indexing any images | 0 | 0.67 s |

Each row includes starting a fresh worker and loading the model. The child’s two runs used separate local stores. The reuse run read file metadata and retrieved all 16 embeddings from the parent index. The text-only run completed without invoking image inference.

On the original 50-PNG corpus, two 0.1.8 runs returned their first results in 1.36–1.39 s, finished in 18.94–19.14 s and reopened in 0.64–0.65 s. Across those runs the 95th percentile for keyboard preview during indexing was 7.77–8.98 ms. A new 0.1.7 baseline on the same day took 22.36 s cold and 0.78 s to reopen. The earlier 0.1.7 runs above were already close to 19.5 s cold. The repeatable work saved by this change is skipping other media and reusing embeddings across scopes. New images still require model inference.

## Automatic indexing on folder add

With automatic indexing enabled and the model installed, a fresh window enrolled the same 50-PNG CLASSIC folder without a search. Both runs used a fresh local index. The benchmark waited for one image to finish, issued 120 measured keyboard previews and then submitted a content query while the worker continued. The new window used the same local store and the same mounted share.

| Measurement | Run 1 | Run 2 |
| --- | ---: | ---: |
| Open to all 50 indexed and visible to search | 20.05 s | 20.03 s |
| Keyboard preview p95 during indexing | 7.56 ms | 8.11 ms |
| Keyboard preview p95 after indexing | 7.36 ms | 6.95 ms |
| Return to first results during indexing | 692 ms | 698 ms |
| Reopen to confirmed current index | 15 ms | 15 ms |
| First query after that confirmation, all 50 available | 620 ms | 609 ms |

The reopened window confirmed the count in the Content Search panel. Unchanged files still incur a metadata check. That check skips loading the model and reading vector blobs. Query timing includes loading the encoder and embedding the query. These are offscreen measurements with warm operating-system and SMB caches. They establish the behavior of this subset, including one to three images processed during each active preview sample. They do not measure a cold NAS or the full CLASSIC tree.

GPUI dispatches indexing at low priority. The worker saves each completed file and shares the explorer’s accepted listing. The search reader runs independently and receives committed changes as they arrive. This follows Apple’s guidance to schedule indexing at utility QoS. [Apple performance guidance](https://developer.apple.com/documentation/apple-silicon/tuning-your-code-s-performance-for-apple-silicon/)

## Reproduce

> Since 0.4.0 the models are GGUF packs that run in `llama-server` (see `crates/viewer/src/search/pack.rs`), so the `model.safetensors` files below are gone, as is the `time_scoped_index` test. The ignored tests of `search_bench.rs` and the `library_index` benchmark still build, but wait for wording the interface no longer shows, so they do not pass as they stand.

Choose a folder with at least five directly listed images and enough files to keep indexing active for a full preview sample. Use a fresh local store per run. These commands fetch the model before the timers start and write the observations to JSON.

```sh
export EXPLORER_SCAN_ROOT="/path/to/network/folder"
export STRIKEBRAIN_VIEWER_SEARCH_DIR="$(mktemp -d)"
export STRIKEBRAIN_BENCH_RESULT="$STRIKEBRAIN_VIEWER_SEARCH_DIR/timings.json"
cargo test -p viewer --lib install_benchmark_model -- --ignored
cargo test -p viewer --test ui browsing_during_content_index -- --ignored --nocapture
```

For automatic indexing, use a fresh store with the model installed and a folder of supported files large enough to index throughout the keyboard sample. Run the native benchmark from the OS main thread. It renders the test window offscreen with GPUI’s platform worker pool and writes its measurements to the same JSON output variable.

```sh
cargo bench -p viewer --bench library_index --profile dev
```

To measure worker completion for a particular scope, use the same environment and model, select `all`, `images` or `text`, and run the scoped benchmark. To measure overlap, index the parent, then point `EXPLORER_SCAN_ROOT` at its child using the same store. Set a distinct JSON output path for each measurement.

```sh
STRIKEBRAIN_BENCH_KIND=images cargo test -p viewer --lib time_scoped_index -- --ignored
```

The opt-in semantic smoke test uses a temporary source and model store. It enters through the first-use UI, downloads the real files and checks retrieval through the preview. The regular test suite uses local fixtures and can run without model access. [UI and benchmark harness](../../crates/viewer/tests/ui/search_bench.rs)

```sh
cargo test -p viewer --test ui fresh_download_finds_semantic_matches_and_previews_them -- --ignored
cargo test -p viewer --test ui automatic_indexing_follows_folder_lifecycle_after_consent -- --ignored
```

For repeated background lifecycle runs, set `STRIKEBRAIN_TEST_MODEL_REVISION` to the installed viewer revision directory containing `model.safetensors`, `tokenizer.json` and `config.json`. The test copies those files into an isolated pending installation. Consent still triggers the normal size and digest checks. With the variable unset, the test fetches the files. The separate first-download smoke test always uses the network.

## What is indexed

The viewer uses the Rust Lattice encoder with Google's published weights. It selects the Metal backend on Apple silicon and CPU on the other release targets. Glypr 0.4.0 also supported the intended retrieval flow, but its mandatory Hub client introduced a CA bundle whose license the repository's dependency policy rejects. Lattice reads the three verified local files directly. The app owns network access and uses its existing HTTPS client for the download. The pinned manifest totals 1,521,090,253 bytes. [Google model revision](https://huggingface.co/google/embeddinggemma-2/tree/f9972ac22e696a105c482202646979e33e4b5a1e) · [Lattice encoder](https://docs.rs/lattice-model-embeddinggemma2/0.18.0/lattice_model_embeddinggemma2/) · [Manifest](../../crates/viewer/src/search/pack.rs)

A dedicated worker indexes raster images and UTF-8 text within the viewer's size limits. It uses Google's retrieval query and document prompts for text, divides documents into UTF-8-safe passages of up to 1,024 bytes and ranks each file by its best passage. An image contributes one embedding. The UI defaults to 20 files and can show up to 100 by exact dot product over normalized 256-dimensional vectors. Activating a match opens the file. This version indexes still images and text. Audio, video and jumping to the matched passage are further work. [Google model overview](https://blog.google/innovation-and-ai/technology/developers-tools/embeddinggemma-2/) · [Encoder](../../crates/viewer/src/search/encoder.rs)

A completed file is checkpointed with its size and modification time. An unchanged file reuses its stored vectors on the next search. Equal-length edits with a preserved modification time can evade that check. The worker holds vectors for the current scope in memory to rerank without reading the source again. Large text libraries and simultaneous searches in multiple windows can therefore have higher peak memory than this image sample.

## Investigating a stalled file count

A mounted folder had 6,171 completed rows in its top-level index and five older subfolder indexes. The original UI advanced after whole files. A 2.54 MB JavaScript file represented at least 2,485 independent inference calls before its counter could advance. An isolated test of that file and one image took 226.6 s. There was no crash report identifying the original stopping point.

The replay used a SQLite backup of the installed indexes, the installed model weights, and read-only access to the source. These were sequential measurements on Apple silicon. The background pass started with the image work from the preceding row already saved.

| Work | Outcome | Time |
| --- | --- | ---: |
| Images-only search from the copied installation | 3,253 indexed, including 25 extensionless images, zero skipped | 287.6 s |
| Background pass over all 6,804 candidates | 6,802 indexed, two non-UTF-8 text files skipped | 226.1 s |
| Repeat background pass over the same source | Same counts, all completed embeddings reused | 4.2 s |

The journal attributed 223.0 s of the background pass to one HTML file. The JavaScript file reused embeddings from a related index on this run. The file directly after the last cached row is therefore insufficient evidence to identify the cause of an earlier interruption. The two skips were legacy text files with `.diz` and `.nfo` extensions.

Three design changes address the symptoms. The index belongs to the added source even when a manual query narrows its scope. The worker classifies extensionless raster files from their headers and stores the resolved media kind with their vectors. Long documents report byte progress and journal their operations. The index checkpoints individual passage embeddings for documents over 64 KiB, then publishes the file as one result. In a forced process-exit test, the first 24 of 96 passages survived and all 24 were reused when the worker restarted.

To repeat the background measurement with an isolated store containing the model and copies of the indexes, set `EXPLORER_SCAN_ROOT`, `STRIKEBRAIN_VIEWER_SEARCH_DIR` and `STRIKEBRAIN_BENCH_RESULT` as above and run the benchmark.

```sh
cargo test -p viewer --lib benchmark_background_index -- --ignored
```

The JSON result times maintenance after the explorer has supplied its listing. The local journal includes the operations and individual file durations that produced the total.


## Reproducing the installed search experience

The running application on the test Mac was the development bundle reporting 0.1.6. The signed installation in Applications reported 0.1.7. The 0.1.11 feed check had established that the update was available. Verifying the executable path and version identified the copy the user actually opened.

Two problems also reproduced on the 0.1.11 source. With the model installed, automatic indexing off and a new source, submitting an image search entered the folder-consent screen. While a query was pending, Contents rendered the filename tree, so selecting Images could leave text filenames visible. Index management was reachable through a gear in Contents or a transient Details button. Search mode and index management now have persistent, labeled controls. Only model installation needs download consent. Submitting a query uses the existing automatic or on-demand indexing policy for its source.

A separate run of the signed application used a SQLite backup of the 6,171-row Pics index and its five legacy subfolder indexes. The 6,804-file pass finished. Copying the databases without their transient lock files exposed a defect in overlap reuse. Opening a sibling lock returned a missing-file error for 30 source files that still existed. A regression test reproduces this with one file and two overlapping indexes. The reader now creates the shared lock before opening a related database. Rechecking that same snapshot yielded 6,802 indexed and two unsupported legacy text encodings in 13.9 seconds after listing. That timing includes reuse of entries saved during the preceding pass.

The installed, signed 0.1.11 application also ran against the original Pics index in the normal user session. An image-only query returned results during the pass. The background worker finished in 459.6 seconds after listing with 6,802 of 6,804 files indexed. Its two file errors were a legacy .diz and .nfo. The running window showed 3,253 indexed images after completion. This run did not establish a cause for the previously reported exit.
