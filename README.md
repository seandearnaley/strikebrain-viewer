<div align="center">

<img src="brand/Strikebrain-Production-Pack/vectors/Strikebrain-Tile.svg" width="128" alt="Strikebrain Viewer icon: a fuchsia circle cut by a lightning bolt, on ultramarine">

# Strikebrain Viewer

**See, search and sort everything in your folders: images, audio, video, text and code.**<br>
A fast native app for macOS, Windows and Linux. Your files stay on your computer.

[![Latest release](https://img.shields.io/github/v/release/seandearnaley/strikebrain-viewer?label=release&color=000CDE)](https://github.com/seandearnaley/strikebrain-viewer/releases/latest)
[![CI](https://github.com/seandearnaley/strikebrain-viewer/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/seandearnaley/strikebrain-viewer/actions/workflows/ci.yml)
[![License: MIT or Apache-2.0](https://img.shields.io/badge/license-MIT_or_Apache--2.0-FF2E93)](#license)

[Download](#download) · [What it does](#what-it-does) · [Guide](docs/GUIDE.md) · [Releases](#releases) · [Contribute](#contribute)

</div>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/gallery-dark.webp">
  <img src="docs/images/gallery-light.webp" alt="A folder open in Strikebrain Viewer: the file tree on the left, and a gallery of photos, waveforms, a video and a text note on the right">
</picture>

Most folders hold a mix: photos beside recordings, notes beside renders, a video nobody has named. File managers show you icons, and photo or music apps show you only their own kind.

Strikebrain Viewer shows all of it. Open a folder and you see the files themselves. Describe what you remember and it finds the file, whatever the file is called. Then compare, rename, move or trash what you found without leaving the window.

## Why try it

- **Every kind of file, one window.** Thumbnails, waveforms you can hear by pointing at them, video you can scrub, and text you can read, side by side.
- **Search by meaning, offline.** An optional model runs on your own machine and understands images, sound, video and text. Search of names and contents works from the first launch, with nothing to download.
- **Private by design.** No account, no telemetry, no cloud. The app goes online for two things: updates, which it checks for daily and downloads unless you turn that off, and a search model, if you ask for one.
- **Careful with your files.** It never edits what is inside them or leaves its own files in your folders. Deleting means the system Trash, and Undo brings things back.
- **Native and quick.** Written in Rust and drawn on the GPU, with no browser inside. On an Apple M4 Max, a gallery of 100,000 checked files draws its first frame in under 6 ms.
- **Free and open source**, under MIT or Apache-2.0.

## Download

Get the file for your system from the [**latest release**](https://github.com/seandearnaley/strikebrain-viewer/releases/latest).

| System | File | To install |
| --- | --- | --- |
| **macOS 11 or later**, Apple silicon | `…-macos-arm64.dmg` | Open it and drag the app to Applications |
| **Windows**, x64 | `…-windows-x64-setup.exe` | Run it; no administrator prompt |
| **Windows**, portable | `…-windows-x64.zip` | Unpack it and run |
| **Debian and Ubuntu**, x86-64 | `…_amd64.deb` | `sudo apt install ./<file>` |
| **Other Linux**, x86-64 | `…-linux-x86_64.tar.gz` | [Unpack into `~/.local`](docs/GUIDE.md#install) |

The macOS app is notarized by Apple, and the Windows app is signed.

> [!NOTE]
> This is young software, not yet at 1.0, and it is developed on a Mac. The Windows and Linux builds pass the same tests but have had much less real use. If you run one, [your report](https://github.com/seandearnaley/strikebrain-viewer/issues/new) is worth a lot.

## What it does

### Find a file by what is in it

Press <kbd>⌘K</kbd> (<kbd>Ctrl</kbd>+<kbd>K</kbd> on Windows and Linux) and describe it. Below, *northern lights* finds six pictures and a video, and none of their names say so. Searching by meaning needs the optional model, an 825 MB download that then runs on your machine.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/search-dark.webp">
  <img src="docs/images/search-light.webp" alt="Search results for “northern lights”: a video and six pictures of an aurora come first, from files with names such as red-crown.jpg and over-the-lake.jpg">
</picture>

You can also search with a picture or a sound, or use **Find Similar** on any file. Pin a search to the sidebar and it stays current. **Atlas** lays a whole folder out as a map, with like beside like.

### Compare takes side by side

Check two to four files and press <kbd>⇧⌘D</kbd>. Images zoom and pan together, and audio switches between takes. The **Inspector** (<kbd>⌘I</kbd>) shows camera, lens and codec details, and the prompt saved in a generated image.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/compare-dark.webp">
  <img src="docs/images/compare-light.webp" alt="Two seascapes compared side by side, with zoom levels and a Sync button above them">
</picture>

### See what fills the disk

**Storage** measures everything in a folder, including ignored files, `.git` and dotfiles. With the search model installed, it finds near-duplicates too, and lets you trash the extras.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/storage-dark.webp">
  <img src="docs/images/storage-light.webp" alt="A treemap of a folder by size, beside a list of its subfolders with their share and size">
</picture>

### Put things where they belong

Cut, paste, rename and drag work as you expect. **Move to…** (<kbd>⇧⌘M</kbd>) suggests the folders whose files are most like the one in your hand.

The [user guide](docs/GUIDE.md) covers all of this, with every format and shortcut.

## Releases

Releases are small and frequent. When there is a new one, a button appears in the title bar; [what it does](docs/GUIDE.md#updates) depends on how you installed the app. Every release is built in the open by [GitHub Actions](.github/workflows/release.yml), signed for macOS and Windows, and checked on each system before anything is published. It comes with checksums and a build attestation you can verify:

```sh
gh attestation verify <file> -R seandearnaley/strikebrain-viewer
```

| Version | What it brought |
| --- | --- |
| **0.11** | Move to… with suggested folders, side-by-side compare, the Inspector |
| **0.10** | Index Settings: choose what each folder indexes, and see what failed and why |
| **0.9** | Cut, copy, paste, rename, new folders, Trash and Undo |
| **0.6** | Concepts, search by part of an image or sound, and comparing two folders |
| **0.5** | Atlas, duplicates, Smart Views and related files |

[All releases and their notes](https://github.com/seandearnaley/strikebrain-viewer/releases)

## Contribute

You do not need to write Rust to help. What would make the most difference now:

- **Use it on Windows or Linux** and say what is wrong, however small.
- **Point it at something hard:** a network share, a huge library, a strange file.
- **Try it with a screen reader**, or with the keyboard alone.
- **Bring hardware the project lacks.** Intel Macs, and Linux and Windows on Arm, have no builds yet. They need someone who can test them.
- **Write code.** Native decoding for more video codecs, better Linux and Windows integration, and anything marked [`help wanted`](https://github.com/seandearnaley/strikebrain-viewer/labels/help%20wanted).

The app will stay a viewer: no editing inside files, no accounts or cloud, no plugins. [CONTRIBUTING.md](CONTRIBUTING.md) has the rest, including how to propose a larger change.

To run it from source, install [rustup](https://rustup.rs), then:

```sh
git clone https://github.com/seandearnaley/strikebrain-viewer
cd strikebrain-viewer
cargo run -p viewer -- ~/Pictures
```

## More to read

- [User guide](docs/GUIDE.md): every feature, format and shortcut
- [Product](docs/PRODUCT.md), [design](docs/DESIGN.md) and [security](docs/SECURITY.md) principles: how decisions get made
- [Design spec](docs/superpowers/specs/2026-11-22-strikebrain-viewer-design.md): how it is built, with measurements

It stands on [GPUI](https://www.gpui.rs), [GPUI Kit](https://gpui-kit.com), [llama.cpp](https://github.com/ggml-org/llama.cpp), [SQLite](https://sqlite.org) and Google's EmbeddingGemma.

## License

Licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE) or the [MIT license](LICENSE-MIT), at your option. Contributions are accepted [on the same terms](CONTRIBUTING.md#license).
