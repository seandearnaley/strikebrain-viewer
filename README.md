<div align="center">

<img src="brand/Strikebrain-Production-Pack/vectors/Strikebrain-Tile.svg" width="128" alt="Strikebrain Viewer icon: a fuchsia circle cut by a lightning bolt, on ultramarine">

# Strikebrain Viewer

**Quick Look for whole folders, on macOS, Windows and Linux.**

[![Latest release](https://img.shields.io/github/v/release/seandearnaley/strikebrain-viewer?label=release&color=000CDE)](https://github.com/seandearnaley/strikebrain-viewer/releases/latest)
[![CI](https://github.com/seandearnaley/strikebrain-viewer/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/seandearnaley/strikebrain-viewer/actions/workflows/ci.yml)
[![License: MIT or Apache-2.0](https://img.shields.io/badge/license-MIT_or_Apache--2.0-FF2E93)](#license)

[Website](https://strikebrain.brainstrike.ai) · [Install](#install) · [What it does](#what-it-does) · [Performance](#performance) · [Limits](#what-it-does-not-do-yet) · [Guide](docs/GUIDE.md) · [Releases](#releases)

</div>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/demo-dark.webp">
  <img src="docs/images/demo-light.webp" alt="Ten-second tour of Strikebrain Viewer: a mixed folder gallery of photos, waveforms, video and notes; an audio waveform player with BPM and loop markers; offline semantic search for northern lights; native Rust Mermaid diagrams inside Markdown; and a multi-page PDF viewer">
</picture>

Most folders hold a mix: photos beside audio takes, PDFs beside CSVs, Markdown with Mermaid diagrams beside renders and video clips. File managers show you icons; photo and music apps show only their own kind.

Strikebrain Viewer opens the whole folder at once in a single GPU-drawn native Rust window—no browser engine, no cloud, no accounts, and no sidecar files dropped into your folders. Open a single file from the system and it opens in a compact QuickView window (`Space` or `Esc` to close, `Enter` to expand into the full workspace).

## Install

Get signed packages from the [**latest release**](https://github.com/seandearnaley/strikebrain-viewer/releases/latest):

- **macOS (Apple silicon):**
  ```sh
  brew install --cask seandearnaley/tap/strikebrain-viewer
  ```
  Or open `Strikebrain-Viewer-<version>-macos-arm64.dmg` (Developer ID signed and notarized by Apple) and drag the app to Applications.
- **Windows (x64):** run the signed `Strikebrain-Viewer-<version>-windows-x64-setup.exe` (user-scope, no administrator prompt) or unpack the portable `strikebrain-viewer-<version>-windows-x64.zip`. WinGet manifests (`SeanDearnaley.StrikebrainViewer`) are generated per release under [`packaging/winget`](packaging/winget/).
- **Debian and Ubuntu (x86-64):** `sudo apt install ./strikebrain-viewer_<version>_amd64.deb`
- **Other Linux (x86-64):** unpack `strikebrain-viewer-<version>-linux-x86_64.tar.gz` into `~/.local` ([requirements and details](docs/GUIDE.md#install)).

In-app update checks are opt-out, verify checksums and platform signatures before replacing an install, and stay out of Homebrew's way ([how updates work](docs/GUIDE.md#updates)). To verify any release download against GitHub's build attestation: `gh attestation verify <file> -R seandearnaley/strikebrain-viewer`.

## What it does

### Every kind of file, one gallery

Photos (including HEIC, AVIF and camera RAW previews), hover-audition audio waveforms, scrubbable video frame strips, PDFs, CSV/TSV tables, Markdown, Mermaid diagrams and code appear side by side in the same folder.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/gallery-dark.webp">
  <img src="docs/images/gallery-light.webp" alt="A folder open in Strikebrain Viewer: the file tree on the left, and a gallery of photos, waveforms, a video and a text note on the right">
</picture>

### Find a file by what is in it—offline

Filename, metadata, prompt and SQLite FTS5 full-text search work from the first launch with nothing to download. Press <kbd>⌘K</kbd> (<kbd>Ctrl</kbd>+<kbd>K</kbd> on Windows and Linux) and, with the optional local EmbeddingGemma 2 pack (825 MB, runs strictly on your machine), describe what you remember—below, *northern lights* finds six pictures and a video whose filenames never mention an aurora.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/search-dark.webp">
  <img src="docs/images/search-light.webp" alt="Search results for “northern lights”: a video and six pictures of an aurora come first, from files with names such as red-crown.jpg and over-the-lake.jpg">
</picture>

Search by picture or sound, use **Find Similar**, pin live **Smart Views**, save **Concepts**, or open **Atlas** (<kbd>⌘4</kbd>) to browse an indexed folder as a 2D map.

### Native Rust Mermaid diagrams

Fenced ```` ```mermaid ```` blocks inside Markdown and standalone `.mmd`/`.mermaid` files render natively in Rust with zero browser runtime, inline **Source** / **Diagram** switching, **Copy**, and a zoomable **Expand** view.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/mermaid-dark.webp">
  <img src="docs/images/mermaid-light.webp" alt="A Markdown document open in Strikebrain Viewer rendering inline Flowchart and Sequence Mermaid diagrams natively in Rust without a browser runtime">
</picture>

### Compare takes side by side and inspect metadata

Check two to four files and press <kbd>⇧⌘D</kbd>: images zoom and pan in sync, and audio switches cleanly between takes. The **Inspector** (<kbd>⌘I</kbd>) shows dimensions, camera/lens/exposure EXIF, audio/video codecs, and prompts saved in generated images.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/compare-dark.webp">
  <img src="docs/images/compare-light.webp" alt="Two seascapes compared side by side, with zoom levels and a Sync button above them">
</picture>

### See what fills the disk and organize safely

**Storage** (<kbd>⌘3</kbd>) measures the real folder on disk—including ignored files, `.git` and dotfiles—and, when indexed, finds near-duplicates you can review and trash. Cut, copy, paste, rename, drag, **Move to…** (<kbd>⇧⌘M</kbd> with semantic folder suggestions), Move to Trash and **Undo** (<kbd>⌘Z</kbd>) all work without leaving the window.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/storage-dark.webp">
  <img src="docs/images/storage-light.webp" alt="A treemap of a folder by size, beside a list of its subfolders with their share and size">
</picture>

See the [user guide](docs/GUIDE.md) for every format, view and keyboard shortcut.

## Performance

Written in Rust (`#![forbid(unsafe_code)]`) and drawn directly on the GPU through [GPUI](https://www.gpui.rs), with virtualized lists and grids and explicit memory caps.

| Workload | Measured | Notes |
| --- | --- | --- |
| **Gallery first frame** (100,000 checked files) | **5.6 ms** | From Select All, tree included (`3.6 ms` returning from a file); thumbnail cache capped at 128 MB |
| **Gallery scroll frame** (100,000 checked files) | **0.28–0.33 ms** | Median (`0.39 ms` max) at both the top and bottom of the grid |
| **File tree operations** (1,000,000 entries) | **2.1–4.6 ms** filter · **17 µs** check · **1.6 ms** expand | 1.65 M-entry tree scan with ignored files shown: **1.85 s** |
| **Offline search** | **<2 ms** lexical · **15.7 ms** semantic median | `17.4 ms` p95 vector query with Balanced (Q8) EmbeddingGemma 2 on Metal GPU |

*Methodology:* measured in release builds on an Apple M4 Max (16 cores, macOS arm64) using the repository's reproducible benchmarks (`just bench`, `timing_the_gallery_over_a_hundred_thousand_checked_files`, and `just bench-models`; details in the [design spec](docs/superpowers/specs/2026-11-22-strikebrain-viewer-design.md) and [model benchmark](docs/research/2026-12-08-bf16-vs-q8-benchmark.md)).

## What it does not do yet

- **Video codecs beyond H.264 and MJPEG:** H.264 and MJPEG decoding are built in. Other codecs (such as HEVC, VP9 and AV1) call `ffmpeg` and `ffprobe` from your `PATH` (and Homebrew on macOS); outside macOS, if `ffmpeg` is not installed, those clips cannot decode yet.
- **PDF text search and selection:** PDFs render multi-page columns and clickable links in an isolated helper subprocess, but selecting or searching text inside a PDF, filling forms, and opening password-protected PDFs are not implemented yet.
- **Platforms and real-world testing:** Releases target Apple silicon macOS and x86-64 Windows and Linux (no Intel Mac, Linux Arm, or Windows Arm builds yet). Development happens on a Mac, so Windows and Linux builds pass the same CI and release checks but have much less desktop mileage—[reports from Windows and Linux users](https://github.com/seandearnaley/strikebrain-viewer/issues/new) are especially valuable.
- **No editing inside files, no cloud:** By design, Strikebrain Viewer never modifies file contents, never writes sidecar metadata into your folders, and sends nothing about your files off the machine.

## Releases

| Version | Highlights |
| --- | --- |
| **0.20** | Command Palette, keyboard shortcuts you can change, and a local MCP server for agents |
| **0.19** | Live Text in pictures, faster explorer scrolling and faster indexing |
| **0.18** | State-machine audit (71 fault fixes), consolidated Add Folder footer, explorer context menu and website |
| **0.17** | Compare zoom/pan & media heatmap polish, View menu parity, platform Reveal/Show labels and locked PDF state |
| **0.16** | Multi-folder indexing progress, continuous elapsed time, modality-weighted ETA, Homebrew tap & WinGet manifests |
| **0.15** | Native Rust Mermaid rendering in Markdown and standalone `.mmd`/`.mermaid` files |
| **0.14** | In-app release notes in the Update Available sheet |
| **0.13** | Compact single-file QuickView windows and optimistic Trash/delete updates |
| **0.12** | Isolated PDF rendering, CSV/TSV tables, HEIC, AVIF and camera RAW previews |
| **0.11** | Move to… with semantic folder suggestions, side-by-side Compare and Inspector |
| **0.10** | Index Settings: per-folder media scopes, issue reporting and cleanup |
| **0.9** | Cut, copy, paste, rename, new folders, Trash and Undo |
| **0.6** | Concepts, image-crop and audio-slice search, and folder comparison |
| **0.5** | 2D Semantic Atlas, near-duplicates, Smart Views and Related rail |

[All releases and release notes](https://github.com/seandearnaley/strikebrain-viewer/releases)

## Contribute

You do not need to write Rust to help: running the app on Windows or Linux, pointing it at a slow network share or unusual media library, or testing keyboard-only and screen-reader flows all help directly. See [CONTRIBUTING.md](CONTRIBUTING.md) for what fits, how to [build from source](CONTRIBUTING.md#build-it), and how to run the verification suite.

- [User guide](docs/GUIDE.md) · [Product](docs/PRODUCT.md), [design](docs/DESIGN.md) and [security](docs/SECURITY.md) principles · [Design spec](docs/superpowers/specs/2026-11-22-strikebrain-viewer-design.md)

Built with [GPUI](https://www.gpui.rs), [GPUI Kit](https://gpui-kit.com), [llama.cpp](https://github.com/ggml-org/llama.cpp), [SQLite](https://sqlite.org) and Google's EmbeddingGemma.

## License

Dual-licensed under the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option. Contributions are accepted [on the same terms](CONTRIBUTING.md#license).
