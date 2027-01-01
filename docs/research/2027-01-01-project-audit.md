# Strikebrain Viewer project audit

January 1, 2027. Baseline `257c226`, release `0.20.0`. The review read every crate, test, principle doc, workflow, packaging file and the website. Each finding was checked in the source before it was fixed or listed. The certain ones are fixed on `claude/project-audit-2027-01` under `STR-206` through `STR-216`, each bug with a test that failed first. The rest are under [For review](#for-review). Follows the [audit of December 25](2026-12-25-project-audit.md); what that one left for review and still stands is not repeated here.

## Fixed

| Ticket | Area | What changed |
| --- | --- | --- |
| STR-206 | Explorer panel | On Linux and Windows the mouse wheel moves the sidebar as far per notch as on macOS, a third of what it did. Issue badges no longer use a folder's live counts while they are incomplete. A folder's card can show "Scanning", and a paused index shows its error. A quiet refresh of the storage sizes no longer cancels Clear Thumbnails or the first read. Smart Views and the issues list stop copying all their data on each redraw. |
| STR-207 | Search and index | Model servers and private folders that a killed CLI or MCP search left behind are removed at the next start. "Newest" and "Largest" order is right for more than 32 matches by name. Images without text are not opened again on every pass. Deletes from the Atlas cache use an index. Unreachable batching code and duplicated helpers are gone. `strikebrain-viewer search` and its exit codes are documented. |
| STR-208 | Gallery and pictures | A picture with a side over the GPU's limit (16,384 px) is shown scaled; it was blank, in the Stage, Compare and Markdown. Dragging over recognised text takes the line under the pointer and stays in its column. Double-clicking a CJK character selects that one. RAW previews and animated WebP keep the camera's orientation. Refresh tries a picture that failed to read again. A pane added to a synced Compare takes the shared zoom. |
| STR-209 | Stage | PDF pages that failed are drawn again. Shortcut hints follow rebinding, and the command palette shows a command's first key, as the menus do. Markdown Find keeps its place when the text changes. A Mermaid file's view is released when another file opens, and all diagram families have names. |
| STR-210 | Website, CI and docs | When GitHub cannot be reached, the download page keeps its last good version; it went back to 0.18.0. The release workflow warns when it skips the Homebrew tap. Coverage and mutation lists cover the 0.20 modules. README, CONTRIBUTING, AGENTS and the guide match the app. |
| STR-211 | Scan and Storage | An ignore file that is a pipe or a device no longer hangs a scan, a change check or Storage. Only regular files up to 1 MiB are read. One set of rules now serves the folder scan, the outline, SMB listings, change checks and Storage, which disagreed about nested repositories and linked worktrees. The scan lists folders with its own threads in place of the `ignore` crate's walker. |
| STR-212 | Engine and diagrams | A Mermaid diagram with links is drawn; it was refused as unsafe. One that takes too long says so, where it was treated as cancelled. Names match whichever way their accents are stored, in the filter, search and Move To…. Deleting or hiding tens of thousands of files no longer takes quadratic time. A change to an ignore file that hides itself causes a rescan. A Storage scan that cannot read its folder leaves the caller's stop flag alone. Unused items are gone. |
| STR-213 | File operations and menus | Paste, Move Here and New Folder in Search act beside the selected result; they used the folder of a file not on screen. An agent's file operation that fails its last check says so and is logged as failed. An agent can change only the case of a name. Appearance is one setting for all windows. Context menus list commands in one order. |
| STR-214 | Commands, MCP and state | `STRIKEBRAIN_VIEWER_MCP` set for one run is no longer saved. `STRIKEBRAIN_VIEWER_STATE` also moves the shortcuts, command history and MCP instance file. Copies of the app merge their shortcuts and history. The MCP server survives a failed accept, times out slow requests, and reports offline states truthfully; index commands that do nothing say so. The shortcut recorder takes Esc and chords. Replacing a shortcut cannot unbind a fixed one. |
| STR-215 | Storage, Atlas and search page | Deleted files leave By Topic and Compare at once. "Unindexed" counts files folded into a group. Duplicate previews read four at a time and stop when the view is left. Tabs and charts opened by a command behave as when clicked. Deleting a result while another is open keeps the groups and selection right. Counts of one are singular. |
| STR-216 | Audio, video and metadata | MP4 frame rates come from the frames, not one sample. HE-AAC in MP4 plays at the right speed. Slices of very long sounds work, and large videos with no stated length have sound. Large RAW files show their details. Nikon's name is not doubled, and exposures of 0.3 s to 1 s read correctly. Cached waveform thumbnails keep their length. |

## For review

Nothing here was changed. Each needs a decision, another platform, or a change of its own.

### Security and data

| Finding | Location | Decision / next step |
| --- | --- | --- |
| **The MCP token and the model server's key are not made by a cryptographic generator.** They come from `RandomState`, the process id and the time; [SECURITY.md](../SECURITY.md) says 256 random bits. | [http.rs](../../crates/viewer/src/mcp/http.rs), [llama.rs](../../crates/viewer/src/search/backend/llama.rs) | Take 32 bytes from the system, for example with `getrandom`. |
| **Near-duplicate photos, sounds and videos go to the Trash on similarity alone**, with size and date unchanged since indexing. Only text is compared byte for byte. | [duplicates.rs](../../crates/viewer/src/stage/storage/duplicates.rs) | Decide whether media need a stronger check, or wording that says "similar". They can be restored from the Trash. |
| **An agent with the UI-Control tier can delete a concept or a Smart View and turn off update checks.** | [dispatch.rs](../../crates/viewer/src/commands/dispatch.rs) | Decide whether these belong to a higher tier. |
| **The tree follows a linked ignore file and Storage does not**, so they can disagree about what is ignored. [SECURITY.md](../SECURITY.md) and a security test hold Storage to it. | [rules.rs](../../crates/explorer/src/scan/rules.rs) | Choose one. Git follows no linked `.gitignore`. |
| **A crash during text recognition leaves a full copy of the picture** in the temporary folder, readable by its owner only. | [ocr.rs](../../crates/viewer/src/stage/ocr.rs) | Remove `strikebrain-ocr-<pid>-*.bmp` of dead processes at the next start. |
| **A folder with one checked file**: keys and drags take the file, the context menu takes the folder. | [context_menu.rs](../../crates/viewer/src/context_menu.rs) | Choose one rule. The smallest change is the menu's. |
| **New Folder and Paste by key on a file opened on its own write into its folder, which is not listed.** | [app/file_ops.rs](../../crates/viewer/src/app/file_ops.rs) | Decide whether they should be disabled there. |
| **Index folders from before 0.4 are never removed**; the cleanup looks for names no release wrote. | [index.rs](../../crates/viewer/src/search/index.rs) | Removing them deletes data in the person's cache, so it needs a yes. |

### Product and behaviour

| Finding | Location | Decision / next step |
| --- | --- | --- |
| **macOS 11 is the stated minimum, but the bundled `llama-server` needs 13.3.** Semantic search cannot start on 11 to 13.2. | [Info.plist](../../crates/viewer/bundle/Info.plist) | Raise the minimum, or build the server for 11. |
| **Some controls cannot be used from the keyboard**: search steering and Audition have no focus stop, and Enter on a focused header, badge or button opens the selected tile. | [render.rs](../../crates/viewer/src/stage/search/render.rs), [gallery.rs](../../crates/viewer/src/stage/gallery.rs) | Decide the focus order and what Enter does. |
| **Rebinding a command removes all its keys, in every context.** A test expects it. | [keymap.rs](../../crates/viewer/src/commands/keymap.rs) | Decide whether only the chosen key should change. |
| **After an index is deleted its card says "Auto-indexing enabled" and "On demand"**, with no Index button. | [controls.rs](../../crates/viewer/src/explorer_panel/content/library/controls.rs) | Decide what the card offers. |
| **Filtering Storage by an extension leaves out files folded into a group**, so Charts and By Folder show less than the Extensions tab. | [slice.rs](../../crates/explorer/src/storage/slice.rs) | Answer from the group's own extension totals, or mark the total as partial. |
| **`search.find_similar` ignores its text when the model cannot load**, and says nothing. | [hybrid.rs](../../crates/viewer/src/search/hybrid.rs) | Return an error, or a warning as `search.query` does. |
| **The MCP server accepts protocol 2025-03-26 but refuses batches.** Not checked against the specification. | [protocol.rs](../../crates/viewer/src/mcp/protocol.rs) | Stop offering that version, or accept arrays. |
| **With two copies open, the one that started its MCP server last can quit and leave the other's hidden** until it restarts. | [http.rs](../../crates/viewer/src/mcp/http.rs) | Write the instance file again when it goes missing. |
| **A short sound reads "0:00" in the Inspector and Compare**, and "0:00.4" on its tile. | [decode.rs](../../crates/viewer/src/audio/decode.rs) | Choose one threshold for tenths. |
| **Fill crop enlarges tall and wide thumbnails**, up to 2.4 times. | [read.rs](../../crates/viewer/src/stage/gallery/read.rs) | Decode to cover the tile, with a cap on the long side. |
| **The welcome screen says it searches PDFs**; only their names are searched. | [empty.rs](../../crates/viewer/src/stage/empty.rs) | Change the words, or index the text. |
| **On Windows a release build prints nothing to a plain console** for its command-line searches. | [main.rs](../../crates/viewer/src/main.rs) | Attach to the parent console. Needs a Windows desktop. |
| **Recognised CJK text on Windows may hold spaces between characters.** Not seen. | [ocr.rs](../../crates/viewer/src/stage/ocr.rs) | Try it on Windows. |
| **The first frames of Atlas progress can move the wrong points.** | [atlas.rs](../../crates/viewer/src/stage/atlas.rs) | Visual and brief; match points by file. |

### Speed

| Finding | Location | Where it shows |
| --- | --- | --- |
| **Each agent search in the running app starts its own model server.** | [dispatch.rs](../../crates/viewer/src/commands/dispatch.rs) | Every semantic MCP search. Use the app's shared one. |
| **A port taken at the wrong moment moves the session to the CPU.** | [llama.rs](../../crates/viewer/src/search/backend/llama.rs) | Rare; try another port first. |
| **Follow Folder collects every path on the UI thread after each scan.** | [follow.rs](../../crates/viewer/src/state/follow.rs) | Large folders. Not measured. |
| **Checking many files from the Atlas looks each one up on its own.** Deletes did the same and are fixed. | [checks.rs](../../crates/viewer/src/state/checks.rs) | A lasso over a folder of tens of thousands. Use `find_all_abs`. |
| **Move To… builds its folder list on the UI thread.** | [move_dialog.rs](../../crates/viewer/src/app/move_dialog.rs) | Many folders. Not measured. |
| **One saved folder on a slow volume holds back the others at launch.** | [restore.rs](../../crates/viewer/src/state/restore.rs) | By design today. |
| **On Windows each trashed file starts its own PowerShell.** | [platform.rs](../../crates/viewer/src/file_ops/platform.rs) | Many files. |
| **The "Stage preview" way of sampling frames is unused**, but holds the only check for clips with few keyframes. | [decode.rs](../../crates/viewer/src/video/decode.rs) | Drop the check, or apply it to thumbnails and the index, then delete the mode. |

### Releases and dependencies

- **Homebrew installs 0.18.0**; the release is 0.20.0. The release job skips the tap while `HOMEBREW_TAP_TOKEN` is unset.
- **The WinGet manifests are for 0.18.0** and are not in `winget-pkgs`.
- **Two new exceptions in `deny.toml` end on January 7**: RUSTSEC-2026-0751 (`zgvariant`) and RUSTSEC-2026-0752 (`zbus`), Linux only. Without them `cargo deny check` fails on `257c226` too; the 7-day cooldown holds their fixes until then.
- **Three older exceptions in `deny.toml` end on January 2, 4 and 5**, when their fixes leave the cooldown: RUSTSEC-2026-0724, 0740 and 0741.
- **Two dependency pull requests fail**: #175 (`windows` 0.101.0, on Windows) and #174 (TypeScript 6.0.3, in type-checking).
- **Website screenshots and copy** date from 0.17.0.

## Validation

On macOS, on the merged changes:

- `just check` passes: formatting, spelling, workflow checks, Clippy for every target and for the production build, 1,889 tests (14 skipped), documentation, engine coverage of 95.9% of lines, unused dependencies, and `cargo deny check` with the two exceptions above.
- The old and new scans list the same entries in four real folders, with ignored files shown and hidden: 5.7 million in the largest. A property test compares the rules with the `ignore` crate's walker on random nested repositories.
- The engine benchmarks show no slowdown beyond noise. Scanning and showing the generated 6,000-file folder went from 9.1 ms to 6.4 ms, and this checkout from 4.2 ms to 1.2 ms. With ignored files shown the times are about the same.
- `just shot` drew 160 pictures before and after. Only temporary paths, ports, times and free space differ.
- The website's types, lint and unit tests pass. Its browser tests were not run.

Not run: anything on Linux or Windows, where the changes include the mouse wheel, leftover model servers and private folders, and one Linux-only test; the app on a real display; a real iPhone clip at a mixed frame rate.
