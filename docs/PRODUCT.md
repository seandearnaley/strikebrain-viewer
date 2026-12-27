# Product Principles

These principles define what Strikebrain Viewer is, how it behaves when trade-offs arise, and what it refuses to become. Read this before proposing features, changing user-facing behavior, or deciding between speed, fidelity, and scope.

## What the product is now

Strikebrain Viewer is a fast, local-first native desktop instrument for exploring, inspecting, understanding, and curating large libraries of text, code, images, PDFs, audio, and video across macOS, Windows, and Linux.

What began as a million-file tree beside a quick stage has matured into a unified multimodal workspace over the same folders:

- **Tree and Stage:** Instant browsing across arbitrary numbers of folders (and standalone files), fast filtering, checking, gallery grids, full-stage viewing, audio/video playback, and distraction-free presentation.
- **Hybrid and Semantic Discovery:** Instant filename, metadata, and SQLite FTS5 search with zero setup, layered with optional local multimodal embeddings (text, code, images, audio, and video), Find Similar, region-crop and audio-loop slice search, Smart Views, few-shot Concepts, and the Live Companion Rail.
- **Spatial and Temporal Sensemaking:** A GPU-native 2D Semantic Atlas with Compass axes, geodesic storyboarding, and semantic folder comparison / temporal drift.
- **Disk-True Storage Analysis:** Progressive storage scanning (including ignored directories, dotfiles, and `.git`), logical vs. allocated sizing, charts, breakdowns, and visual/semantic duplicate inspection.

## Where it is headed

Strikebrain Viewer is growing toward deeper understanding of large personal, creative, and engineering corpora — local drives and network shares alike — without turning into a cloud service, a bloated Digital Asset Manager (DAM), or a heavy IDE.

- **Collection-scale comprehension, single-file speed:** Make it effortless to move between understanding a whole library (concepts, drift, duplicates, storage, semantic maps) and opening one photo or log file from Finder in 200 ms. Opening a single file from the system defaults to a compact, bare window sized to fit it — closed by `Space` or `Esc`, with `Enter` to open the same file in the full workspace window.
- **Fewer moving parts over time:** Move toward native, self-contained decoding and inference wherever quality and portability allow, shrinking reliance on sidecar and host binaries.
- **Rock-solid cross-platform reality:** Close the gap between macOS, Windows, and Linux — especially on real network shares, multi-gigabyte media libraries, and long-running background work.

## Principles

### 1. Safe, reversible library triage — never silent mutation
Strikebrain Viewer never edits file contents or writes sidecar metadata into user folders. Within the workspace, users can organize and triage their library using canonical, reversible filesystem operations: Cut, Copy, Paste, Move Here, Rename, New Folder, Drag-to-Folder Move, and Move to Trash with instant Undo (`⌘Z` / `Ctrl+Z`).

- Destructive removal always routes through the operating system's native Trash / Recycle Bin first so it stays reversible. Only when a volume or network share does not support OS Trash does the app offer permanent deletion — and only after an explicit confirmation dialog.
- An operation the app has taken on is finished, or its failure is shown. Quitting waits for the ones still running and says so; Quit Now is the person's own choice.
- Top-level mounted sidebar folders stay protected from accidental deletion: `⌘⌫` on a top-level sidebar row removes it from the sidebar rather than trashing the root folder on disk.
- Features like Duplicate detection support both safe non-destructive checking and one-click Move to Trash with Undo.

### 2. Local-first, private by default, zero telemetry
Files, indexes, embeddings, concepts, and queries stay on the machine. Offline is a first-class mode: browsing, filtering, full-text search, media viewing, galleries, presentation, and Storage all work with no network and no model downloaded.

The app makes network requests only for explicit, documented reasons:
- Opt-out daily update checks (carrying only app name and version, nothing about the user or their files).
- User-initiated model downloads.

### 3. Partial results immediately, smooth convergence to truth
Never stall the UI or leave the user staring at a blank screen waiting for a million-file scan, a slow SMB share, a deep Storage walk, or a semantic index pass.

- Show useful partial results early: immediate directory listings during slow scans, progressive Storage snapshots, Phase 1 filename/FTS results before Phase 2 neural fusion, and warm-started or progressive Atlas layouts.
- Converge cleanly to the complete state as background work finishes — without jarring layout jumps, lost selections, dropped filters, or stolen focus.

### 4. Honesty over silent approximation
Partial, degraded, or failed states are acceptable while work is in flight or when hard limits apply. Disguising them as complete, empty, or healthy is not.

- A partial Storage scan, a capped result pool, a CPU fallback when GPU was requested, an unreadable folder, an unavailable video soundtrack, or a failed index read must show its real state clearly rather than looking like "zero matches", "100% scanned", or "GPU active".
- Silent fallback is a bug whenever it changes what the user thinks they are seeing.

### 5. Design for million-file scale and slow disks from day one
Assume every folder might hold a million entries, sit on a high-latency SMB share, or contain 100-megapixel images and multi-hour recordings.

- Virtualize every large view; never impose arbitrary entry or selection caps.
- Run I/O, decoding, scanning, filtering, and indexing off the UI thread with generation checks and deterministic cancellation so stale work drops cleanly.
- Bound memory, disk caches, concurrency, and per-request time explicitly so pathological files cannot exhaust RAM or freeze the window.

### 6. Minimize external binaries
The ideal Strikebrain Viewer is a single self-contained native binary. Every external executable adds packaging friction, signing obligations, failure modes, and attack surface.

- Prefer pure Rust crates (already in the dependency graph when possible) and native OS capabilities over spawning external tools.
- Ship a bundled sidecar (today: `llama-server` for cross-platform GPU multimodal embeddings) or call an optional host tool (today: `ffmpeg` / `ffprobe` for codecs beyond built-in H.264 and MJPEG) only when native alternatives cannot yet meet quality, performance, or build-time requirements — and revisit that trade-off as native options mature.
- Starting the app's own program again, as it does to draw PDF pages apart from the window, adds no binary to ship or sign. Use it to contain a decoder for untrusted files, by the rules in [SECURITY.md](SECURITY.md).
- Core workflows must never depend on a user installing third-party host binaries.

### 7. Keep the default surface quiet; earn every control
Power must not tax the common case. Advanced capabilities (semantic models, Smart Views, Concepts, Compass, Storage, Companion Rail) stay invisible until invoked or pinned. Launching the app on a folder opens the calm workspace; opening a single file from the system defaults to a compact, bare window sized to fit that file, with zero sidebar or search chrome until you promote it to the full workspace window (`Enter`).

### 8. Respect OS ownership and user state
- Never silently destroy unreadable or newer-version saved state; preserve a backup (`state.json.bak`) before writing fresh state.
- Register as an alternate viewer, never hijacking the user's default apps.
- Respect whoever owns the installation for updates: in-place bundle swap for writable macOS `.app` installs, Inno Setup for installed Windows copies, the system software installer for `.deb` packages, and the release page for portable archives or source builds.
- Opening a file on its own must never read or watch its parent folder, and its compact window never alters saved workspace folders or window geometry.

### 9. Encode invariants in code once they are settled
This document governs product judgment and trade-offs. Whenever a rule can be enforced mechanically — through architecture (one owner, one code path), the type system (borrowing or scoped handles that prevent stale state), lints, or automated tests — move the enforcement into code so neither humans nor agents have to remember it.

## Non-goals

- **No file-content editing or sidecar metadata:** Not a text/code/image/audio editor, batch tag writer, or sidecar database polluting user folders. Reversible filesystem organization (Cut, Copy, Paste, Move, Rename, New Folder, Move to Trash) is in scope; mutating file contents is not.
- **No cloud dependency:** No user accounts, sync services, hosted search, remote inference, or analytics.
- **No filter-bar sprawl:** The sidebar tree filter remains one compact input (ANDed terms, `-exclude`, and five kind tabs) — no regex mode, glob lists, or chip builders there.
- **No workspace/IDE bloat:** One calm workspace window with top-level folders, a unified title bar, and a single stage with Back/Forward history (plus compact bare preview windows when opening a single file from the system) — not tabbed documents, floating tool palettes, or a plugin marketplace.
- **No bespoke update frameworks or channels:** No Sparkle, Velopack, delta patchers, or beta release channels; standard OS packages and signed releases only.
