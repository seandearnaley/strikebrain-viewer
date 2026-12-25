# Strikebrain Viewer project audit

December 24, 2026. Baseline `bfa3773`, release 0.7.0. The review read both crates, their tests and benchmarks, the documents, packaging, CI and developer tooling. What was certain is fixed on one branch, under STR-112 and the tickets below it. What needs a decision, or could not be proved, is listed after that. It follows the [audit of December 23](2026-12-23-project-audit.md).

The product has no users yet, so nothing here keeps old files or old versions working.

## Fixed

| Ticket | Area | What changed |
| --- | --- | --- |
| STR-113 | Crafted files | An SVG can no longer make the app read another file, a device or a network share. A small picture that decodes to gigabytes is refused from its header. A crafted MP4 no longer hangs a worker, and a preview's packets have a byte limit. |
| STR-114 | Duplicates and Compare | Check All Redundant looks at the disk before it ticks a file, so a stale index cannot offer the last copy. Compare no longer lists files as missing that are there, says when a folder is not indexed, and follows the index, the folder and the filter. |
| STR-115 | Playback | Long M4A, MP4, MKV and WebM tracks replay, loop and scrub back. MP3s with a guessed length play to their end. A lost output device, a read error, or a file changed on disk no longer ends or restarts playback. Auditions can be cancelled. |
| STR-116 | Model server | `llama-server` no longer outlives the app. A read that failed for a passing reason is tried again and not stored as permanent, also when a disk drops out midway through a sound. Auto falls back to the CPU when the GPU fails as it loads. Repair repairs, and waits for indexing. |
| STR-117 | Vectors and ranking | Files committed while vectors load are no longer missing from Related, the Atlas and Duplicates. Vector comparisons on Windows and Linux no longer make 256 library calls each. A file that holds every word ranks above one that holds some. |
| STR-118 | Related rail | It no longer spins without end on Markdown, audio and video, nor blanks each second while files are indexed, and it follows a long document to its end. |
| STR-119 | Search and concepts | Enter opens the row at the top. Back and Esc leave a concept. A deleted or untrainable concept no longer leaves Search dead. A search under way does not say "No matches". |
| STR-120 | Atlas | A storyboard keeps its own files when the index changes. The map shows while a large library is indexed. Copy Path and Reveal act on the selected file. |
| STR-121 | Saved state | Two running copies keep each other's folders, pins and concepts, on every save. A file that becomes unreadable is set aside, not replaced. |
| STR-122 | Launch and opening | A folder that arrives late no longer takes focus or clears the filter. Enter and double-click open a file as a click does. |
| STR-123 | Stage and gallery | A region crop searches the part that was drawn on a turned photo. A rescan leaves the gallery's scroll alone. Pictures in Markdown are freed, read off the UI thread, and read again when they change. An SVG shows at its own size. |
| STR-124 | Storage | A refresh keeps the full report until the new one is whole. Filtering and topics run off the UI thread. A folder whose listing breaks off shows as unread. |
| STR-125 | Updates | Quitting during the macOS check no longer leaves a disk image mounted. A good image is not deleted because a tool was slow. Two copies no longer write one partial download. |
| STR-126 | Index Settings and names | One name for the dialog, one unit for model sizes, one for each command. Progress counts only what downloads. Section headers say whether they are open. |
| STR-127 | No longer needed | The stored neighbour graph, readers for older index and state formats, the whole-tree save and restore, and code only tests reached are gone. |
| STR-128 | Engine | A removed share's list of names and sizes is deleted. Names that are not UTF-8 keep their identity in Storage and saved views. Reopening a share looks up ignore files side by side. |
| STR-129 | Documents, release, tests | The documents describe the code. The Linux release check for missing libraries can now fail. The slowest live-refresh test takes 3.5 s, from 20 s. |
| STR-130 | Duplicates | The largest copy is kept, and then the better format. A small PNG thumbnail no longer wins over its full-size JPEG, nor a `.mov` proxy over the full `.mp4`. Decided after the review, in a pull request of its own. |
| STR-131 | Streamed sound | A sound callback that met a held lock played a whole buffer of silence, a click. It now waits the moment the lock is held. Listed here as not proved, until its test failed on CI. |

## For review

Each was traced in the source and still holds on the branch, unless it says otherwise. Sizes and timings are estimates.

### Could mislead or lose something

| Finding | Decision |
| --- | --- |
| **Long texts are compared by their first 64 KB.** Two documents with one opening and different endings can match, and the shorter is ticked. [Encoder](../../crates/viewer/src/search/encoder.rs) | Tick texts only when their bytes are equal, or leave texts out of the check buttons. |
| **Refining a concept can make it worse.** Training uses only the examples in open folders. With the others closed, the weights of one example replace those of five. [Concepts](../../crates/viewer/src/search/concepts.rs) | Keep each example's vector in the saved concept, or refuse while an example is missing. |
| **One click deletes a trained concept for good.** The same × only unpins in the section above it. [Smart Views](../../crates/viewer/src/explorer_panel/smart_views.rs) | Confirm, or offer undo. |
| **A search that failed says "No matches"** in large letters, with the error in small ones beside it. A search cut at its limit says "100 matches". [Search](../../crates/viewer/src/stage/search/render.rs) | The wording of both. |
| **A sound slice over 30 s is searched by its first 30 s**, while the chip names the whole slice. [Audio](../../crates/viewer/src/stage/audio.rs) | Hold the selection to 30 s, name the part used, or average windows. |
| **Being offline counts as a failed update.** Four offline launches stop automatic checks for a week. [Updates](../../crates/viewer/src/update.rs) | Which failures back off. |
| **A copy started on another folder drops the first copy's folders** from the saved state. | Whether starting on a folder replaces the saved list. |

### Works, but not as expected

| Finding | Decision |
| --- | --- |
| Storage: Extensions and Top Files always show the whole top folder. Duplicates and Compare ignore the visibility chip. By Topic calls small files kept in a `[N Files]` group "Unindexed", and a name filter loses them. | Scope them, or say on screen what they cover. |
| Storage: Duplicates and Compare show logical sizes under "Allocated", and count hard links as reclaimable. A hard link's bytes can move between folders from one scan to the next. A volume mounted inside the folder counts towards it. On Windows, Allocated is the length rounded up. | Which size each view shows, and whether a scan stops at another volume. |
| Storage: "Hidden" means all hidden space in the summary and dotfiles alone in the chip. A pair at 99.5% reads "100% match". Compare trusts the index without looking at the disk. | "Dotfiles" for the chip; the others are wording. |
| Open Storyboard shows its files in the sidebar's order, not from first to last. | A gallery with an order of its own, or another name. |
| The Atlas: faded files still answer the pointer, the Timeline's date is in UTC, a first map appears only when it is done, and Compass labels can run ahead of the points. "Bridge", "Slerp" and "Manifold" are the maths' names. | What a faded file does, and the names. |
| Video tiles stay blank on a large screen: at 5K, about 70 of 88 strips fit the memory limit. Worked out from the numbers, not seen. [Thumbnails](../../crates/viewer/src/stage/gallery/thumbs.rs) | One frame for each tile and the strip under the pointer, or a larger limit. |
| A grouped gallery falls back to ungrouped for a moment at each rescan. | None: a medium-sized fix. |
| The rail's rows, card buttons, stack badges and topic headers cannot be reached from the keyboard, nor can a file in the Atlas be picked. The arrow keys act differently in the tree and in a gallery opened from it. | Keys for them. |
| Dragging a checked folder out of the window gives its files loose. The Related key works where its button is disabled. Search with nothing open opens Index Settings. | What each should do. |
| A saved view is lost if one of its folders is opened by hand while the app is still launching, and a launch that settles late can still move the selection. | Whether a click cancels the rest of a launch. |
| A stack badge covers a sound's or video's length. | Where the badge goes. |
| Camera formats such as `cr3` and `orf`, and `gguf`, `safetensors`, `msi` and `pkg`, count as Text. [Content](../../crates/explorer/src/content.rs) | Which extensions to add. |
| An animation that decodes to more than 1 GiB is refused: a 1280 × 720 screen capture of about 15 s at 20 frames a second. | Show its first frame, raise the limit, or decode it as it plays. |
| When playback fails, nothing says so, and an output device that never answers leaves the track waiting at its start. | The wording. |
| Auto changes to the CPU as the model loads, not in the middle of a pass. | Whether it may. |
| A Markdown link may open a file on another Windows drive, where a picture may not. It takes a click. | Whether a link may leave the drive. |

### Slow at size

| Finding | Where it shows |
| --- | --- |
| Each search session copies the folder's vectors out of the shared cache. Ranking on the shared copy is a change of its own, with results to compare. | 100,000 files, about 110 MB each time. |
| A large folder that keeps changing is scanned back to back once a scan takes longer than the 2 s wait. | Build folders, slow disks. |
| Storage looks for ignore files a listing already showed to be absent. | Network shares. |
| A video that cannot be decoded is tried again on every pass, since `ffmpeg` may have been installed meanwhile. | A folder of broken or unsupported videos that keeps changing. |
| Opening hundreds of loose files at once. | Open With on a few hundred photos. |
| Seeking in a long MP3 reads the file from its start. The waveform of an hour-long track is 240 short samples. | Long recordings on a share. |
| The updater's swap holds the window for up to 2 s when another copy has the lock. | Two running copies. |
| Each sound in the Atlas is two drawn paths, where a picture is one rectangle. | A large sample library. |

### Not proved

- On a disk without file locks, every save of the state may fail without a word. Try `STRIKEBRAIN_VIEWER_STATE` on an SMB and an NFS share.
- An MP3 that changes from stereo to mono midway may play at the wrong speed.
- A soundtrack in a format this version cannot decode is not tried again until its file changes, even by a version that can.
- A decoder that panics on a video or a long sound may end the whole pass. Changing a search setting twice in quick succession may leave the last one without a server.
- Two running copies that index one folder may each mark the other's vectors as current.

### Tests and packaging

- **CI has no `ffmpeg`,** so five video tests pass there without checking anything. Install it on the runners, or make those tests fail where it is missing.
- **`phase1_filename_rank_stays_fast_on_fifty_thousand_files` measures wall time** (250 ms) and failed once here on a busy machine. Move it to the benchmarks, or count work and not time.
- **Windows and Linux have never run an in-app update** end to end (STR-22).
- **`content-search/indexes` folders ending in `-v3` stay on disk.** The app now reads `-v4`. Delete the old ones by hand.
- The [content search benchmark](2026-11-28-content-search-benchmark.md) names tests that no longer exist in its steps to reproduce.

## Validation

On an M4 Max, macOS: formatting, spelling, zizmor, the Clippy runs, 1,300 tests, doc tests, rustdoc, `cargo shear` and `cargo deny check` pass, with 95.4% of the engine's lines covered (94.7% before). 14 opt-in tests were skipped. Most fixes have a test that was seen to fail on the old code or with the fix taken out; the rest are changes the compiler checks, or wording.

The work was done in nine parts, and the merged result was read again by four reviewers who had not written it. They found 16 faults that the parts had introduced, or had missed, where they met. Those are fixed too, each with a failing test first.

`just shot` drew every key screen before and after, and each was compared pixel by pixel. They differ in the names, units and the video's backdrop that were meant to change.

Not checked:

- Windows and Linux were not built here. CI will be the first to compile the parts of the updater that are theirs.
- No real model ran, nothing was measured on a network share or a library of real size, and nobody used the app by hand.
- The sound of a real device was heard by no one: the output opened, and played silence.

## Follow-up resolved for 0.8.0

| Ticket | Area | What changed |
| --- | --- | --- |
| STR-132 | Trust and data safety | Long text duplicate checks verify full byte equality. Saved concepts persist `example_vectors` across refinements and require inline confirmation before deletion. Search errors replace "No matches" and capped counts show `"{N}+ matches"`. Audio slice search clamps to 30 s. Offline launches do not back off automatic update checks, and multi-launch folder openings merge with saved folders. |
| STR-133 | Search slabs and engine scale | Semantic ranking borrows shared `VectorSlab` memory directly with an overlay fallback. Storage ignore resolution builds layers from directory listings without redundant disk probes. Video decode failures cache against `APP_VERSION` + `ffmpeg` stamp. Camera RAW (`cr3`, `orf`, `pef`, `raf`, `rw2`) and binary (`gguf`, `safetensors`, `msi`, `pkg`, etc.) extensions no longer count as Text. |
| STR-134 | Storage, Atlas, gallery, and accessibility | Storage visibility chip reads "Dotfiles", scopes Duplicates/Compare/By Topic, honors `Allocated` vs `Logical` (with Unix hardlinks counted as 0 reclaimable under `Allocated`), keeps non-exact matches below `100%`, and preserves indexed `[N Files]` clusters. Atlas uses plain labels ("Direct", "Neighbors", "Path", "Cross-modal"), local Timeline dates, non-interactive faded nodes, keyboard node picking, and ordered geodesic storyboards. Grouped galleries stay mounted across rescans, stack badges move top-left, video tiles cache 1 poster frame with lazy hover strips, audio surfaces playback/device errors, Windows Markdown links stay on-drive, and keyboard focus covers Related rail rows, card buttons, stack badges, and topic headers. |
| STR-135 | CI and housekeeping | CI installs `ffmpeg` on macOS, Linux, and Windows and fails rather than skipping when missing in `CI`. The 50k filename ranking test checks deterministic ranking instead of wall time. Opening a `-v4` index prunes obsolete `-v1`/`-v2`/`-v3` namespace directories safely without following symlinks. Retired commands were removed from the content-search benchmark doc. |
