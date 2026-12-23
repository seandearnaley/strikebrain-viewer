# Strikebrain Viewer project audit

December 23, 2026. Baseline `48c764f`, the published 0.5.2 release. The review read both crates, their tests and benchmarks, the documentation, packaging, CI and developer tooling. What was certain is fixed, in [#75](https://github.com/seandearnaley/strikebrain-viewer/pull/75) and the pull request that adds this report. What needs a decision, or is larger than a fix, is listed below. It follows the [audit of November 28](2026-11-28-project-audit.md).

## Fixed

| Ticket | Area | What changed |
| --- | --- | --- |
| STR-86 | Launch and folders | Quitting during a slow launch no longer forgets folders. A slow scan no longer clears the saved filter. Dropped folders land where the line showed. |
| STR-87 | Focus and commands | Commands work after the focused view goes away. Reveal, Copy Path and Present act on the file in view. Show Ignored's key works on Windows and Linux. |
| STR-88 | Icons and index status | Four icons that drew blank now show. Smart Views scroll. A second index removal no longer replaces the first. |
| STR-89 | Grouped galleries | Clicks, thumbnails and keys follow the groups on screen, which are found off the UI thread and only when the files change. |
| STR-90 | Atlas | It no longer decodes and redraws without end past its thumbnail budget, and its selection stays on its files when the index changes. |
| STR-91 | Storage | A kind and a visibility chip together give right totals. A partial scan no longer shows as complete. The filter agrees with the sidebar's. |
| STR-92 | Stage Search | A repeated search keeps its results, and one started on an empty index gains semantic results as files are indexed. |
| STR-93 | Indexing | A brief read error no longer deletes stored vectors, one damaged index no longer blocks the others, and a decoder that panics no longer shifts vectors onto other files. |
| STR-94 | Media and Find | Short clips with many frames play to their end. Codecs the built-in reader does not know go to `ffmpeg`, with 10-bit clips in the right format. Find folds a final sigma, and forgets its matches when cleared. |
| STR-95 | Markdown on Windows | A path that starts with `\` or a drive in a document is no longer read from the network or the disk. |
| STR-96 | Tests | Tests that could not fail now can, playback no longer races real time, and `just lint` covers `shots.rs`. The suite runs slow tests first: 14.5 s to 11.2 s here. |
| STR-97 | Dead code | Unused engine functions, fields nothing read, and branches nothing reached are gone. |
| STR-98 | Documentation | The README, `AGENTS.md`, the design and module comments describe `llama-server`, GPUI Kit 1.0.0 and the interface as they are. |
| STR-99 | Windows installer | An update removes the `onnxruntime.dll` that 0.2.0 to 0.3.0 installed. |

## For review

Each was traced in the source and checked again on the final tree. Sizes and timings are estimates unless they say measured.

### Could mislead or lose something

| Finding | Decision |
| --- | --- |
| **"Check All Redundant" can tick files unlike the one it keeps.** Near-duplicate groups chain: A matches B and B matches C, so C is ticked though it falls short of the threshold against A. At 94% two steps can leave about 77%. [Groups](../../crates/viewer/src/search/graph.rs) · [Duplicates](../../crates/viewer/src/stage/storage/duplicates.rs) | Tick only the files that match the keeper, a figure each already carries, or split the group. The first of these to settle: people delete what it ticks. |
| **An unreadable state file is replaced at the next save.** An older build does not know newer layouts or model names, so running one drops folders and Smart Views. [State](../../crates/viewer/src/persist.rs) | Keep the old file as `state.json.bak`, and read unknown values as their defaults. |
| **Two running copies overwrite each other's state.** Open With starts a second process on Windows and Linux. [Launch](../../crates/viewer/src/main.rs) | Hand the paths to the running copy, or merge on write. |
| **Size and date filters run after each signal is cut to its best 200.** With more matches than that, "Past day" can show nothing though a file from today matches. [Search](../../crates/viewer/src/search/hybrid.rs) | Filter inside the ranking. For names on a network share that costs one stat a file. |
| **Storage loses files behind `[N Files]`.** Each folder keeps the names of its 16 largest files, and Top Files its 100 largest. A name query, an extension click, By Topic or the Visible chip can then show a small part, or nothing. [Storage](../../crates/explorer/src/storage.rs) · [Slices](../../crates/explorer/src/storage/slice.rs) | Keep totals per extension and a pool per chip, or mark the figure as partial. |
| **The Atlas lays unrelated maps over each other.** A subfolder's map is saved under its root with no note of its scope. Open two subfolders, then their parent. [Atlas](../../crates/viewer/src/search/atlas.rs) | Decide whether a subfolder is a crop of the root's map or a map of its own. |
| **Audio past about 6 minutes breaks in the audio player.** The buffer ends there, but the waveform and seeking use the whole length. The video player handles this. [Player](../../crates/viewer/src/audio/player.rs) | Stream long files, or show where the buffer ends as video does. |
| **Quitting can wait on the model, and can leave `llama-server` running.** The wait has no limit of its own, so a model that is loading can hold it for about a minute, and nothing looks for a server left by a crash. [Actor](../../crates/viewer/src/search/actor.rs) | Fail queued work and kill the child at quit. |

### Works, but not as expected

| Finding | Decision |
| --- | --- |
| The installed Mac app does not find Homebrew's `ffmpeg`: apps started from Finder have a short `PATH`. HEVC, VP9 and AV1 then show as unsupported. [Decoder](../../crates/viewer/src/video/decode/external.rs) | Whether to look in `/opt/homebrew/bin` and `/usr/local/bin` too. |
| `ffmpeg` older than 5.1, such as Ubuntu 22.04's, refuses `-fps_mode`. Not run there. | Retry with `-vsync passthrough`. |
| Phone videos stored with a rotation tag show sideways when decoded in the app. [Decoder](../../crates/viewer/src/video/decode.rs) | Read the track's matrix and rotate the frames. |
| A paused audio file that changes on disk starts playing from 0:00, and the last track plays on while a slow video loads. [Loading](../../crates/viewer/src/stage/loading.rs) | What each should do. |
| `![](my%20photo.png)` does not find `my photo.png`, though links do. Find ignores case for ASCII alone in the code view. | Decode after trying the path as written. The second needs a change in the Kit. |
| Camera RAW files go to the image decoder, though the engine lists them as not decoded. [Content](../../crates/explorer/src/content.rs) | Let the extension win for them. |
| Full-text search puts a file edited a moment ago last, because scores from separate databases are merged. [Full text](../../crates/viewer/src/search/fts.rs) | Interleave by rank. |
| The Related rail does not refresh for the open file once it is indexed. The Atlas, galleries and Storage do not follow a long first index while they show. | One "index moved" event, at most about once a second, for all of them. |
| A failed index read looks like an empty folder in the Atlas and like "No related files". A model download that fails in Index Settings says nothing. | The wording. |
| Auto mode falls back to the CPU without a word, and the status still says GPU. If the server cannot restart, every file left in the pass fails. [Server](../../crates/viewer/src/search/backend/llama.rs) | Show the device in use, and stop the pass. |
| A Smart View keeps whatever size, date and count filters were on. | Reset them, or save them with the view. |
| The Pie chart with Free Space sets logical sizes against the disk's bytes, so a sparse file can exceed 100%. The Extensions tab ignores the chip in its file counts and matches a query against the extension alone. | Use allocated sizes there, and count files per chip. |
| Storage reads ignore rules differently from the tree in nested repositories, submodules and linked worktrees. | None: a medium-sized fix. |
| A launch that settles late can take the file and focus from someone already at work in another folder. [Browse](../../crates/viewer/src/state/browse.rs) | The design says a launch ends at the saved row; decide whether a click cancels that. |
| Adding one file moves the whole Atlas a little, and the moves add up. A first map is computed step by step but only drawn at the end. | Hold known points still, and draw the steps or drop them. |
| Compass labels can name a pole the points do not use yet. | None: small. |
| "Resume Download" shows while a download runs. One dialog has three names: Manage Indexes, Indexes and Index Settings. Two tooltips are helper text, which `AGENTS.md` rules out, and one of them is wrong. | The wording. |

### Slow at size

| Finding | Where it shows |
| --- | --- |
| Opening hundreds of loose files at once takes time that grows with the cube of their number. [Folders](../../crates/viewer/src/state/folders.rs) | Open With on a few hundred photos. |
| Content search opens every file in scope to classify it, whatever its extension. | The first search over photos on a network share. |
| Each index commit makes the view on screen load its vectors again, and Duplicates compare all of them again. One saved file builds an open Atlas twice and writes the neighbour table again. | About 10,000 indexed files. |
| With several folders open, the Related rail loads every vector for each file shown. | Tens of thousands of files. |
| Audio decoding cannot be cancelled, and a thumbnail decodes the whole file. Files that always fail are read again on every pass. | Folders of long recordings. |
| Storage may spend half of one worker on snapshots, where its comment says 12%. | About 40,000 folders. |

### No longer needed, or never cleaned up

- **`search_bench.rs` and the `library_index` benchmark cannot pass.** Their four ignored tests wait for wording and an order of tabs the interface no longer has. Delete them, or repair them with a media pack.
- **Paths only tests reach:** `Explorer::replace_tree` and the whole-tree save and restore; index reconciliation by kind or subfolder; `plan_launch`, and `Launch::Folders` beside the launch the app runs. Removing them means porting property tests. The last means the UI tests do not exercise the real launch.
- **`ToggleAudioPlay` and `ToggleAutoAudition`** are handled but bound to nothing. Bind them or drop them.
- **SMB listings are never removed.** A folder taken out of the sidebar leaves a file of its paths and sizes in the cache.
- **Two byte formatters** differ at 1 TB: the Size column says 2048.0 GB, Storage 2.0 TB.
- **`llama-server` is looked for in three places** nothing installs it to.

### Packaging and tools

- `llama-server.exe` and its DLLs ship unsigned in the Windows packages. The release check requires signatures of the app and the installers alone.
- An update writes over `{app}\llama` but removes nothing there. If a llama.cpp upgrade renames a DLL, the old one stays.
- Locally, nextest is 0.9.152 and `just` 1.59.0 on the Mac this ran on, below the pins. nextest refuses to run below its pin, so `just check` as a whole runs in CI alone until `just setup` has run.

## Validation

On an M4 Max, macOS: formatting, spelling, zizmor, both Clippy runs, 1054 tests, doc tests, rustdoc, `cargo shear` and `cargo deny check` pass, with 94.6% line coverage of the engine. 23 opt-in tests were skipped. The fixes' tests were run with the fixes taken out, and failed. One fix has no test, since it needs a real `llama-server`: unloading the encoder after a model download. Two tests, for dates past 2262 and for links on Windows shares, run on Linux and Windows alone. The decoder tests that need `ffmpeg` pass without checking anything where it is missing; they ran here. The workflows do not install it, and whether the runners have it was not checked.

`just shot` drew every key screen, and those that changed were looked at. #75 passed CI on macOS, Linux and Windows and an unsigned rehearsal of the release. Nobody ran the app by hand on Windows or Linux, and nothing was measured on a network share or on a library of real size.
