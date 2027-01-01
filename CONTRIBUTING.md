# Contributing

Bug reports, tests on real machines, and pull requests are all welcome. You do not need to write Rust to help: the most useful thing right now is someone running the app on hardware and libraries unlike the maintainer's.

## What would help most

### Try it and report

- **Windows and Linux desktops.** The app is developed on a Mac. Automation builds, tests and installs the Windows and Linux packages, but they have had little use on real desktops. Reports on the installer, the title bar, the icon, high-DPI screens and Open With are all useful.
- **Updating in place on Windows and Linux.** The updater has been checked by hand only on macOS. Tell us what happens when a new version arrives.
- **Large and slow libraries.** Network shares, folders with hundreds of thousands of files, hour-long recordings, 100-megapixel images.
- **Accessibility.** Screen readers, keyboard-only use, contrast and text size, on any platform.
- **Files that open wrongly.** Attach the smallest file that shows the problem, if you may share it.

### Write code

- Issues labelled [`good first issue`](https://github.com/seandearnaley/strikebrain-viewer/labels/good%20first%20issue) and [`help wanted`](https://github.com/seandearnaley/strikebrain-viewer/labels/help%20wanted).
- **Native decoding.** Every codec the app can read by itself is one fewer reason to need `ffmpeg`.
- **More platforms.** Intel Macs, Linux on Arm and Windows on Arm have no builds yet. If you have the hardware and will keep testing on it, open an issue.
- **Linux and Windows integration.** File associations, desktop portals, and packages for more distributions.

[AGENTS.md](AGENTS.md#known-gaps) lists every known gap in detail.

### What will not be merged

These are decisions, not a backlog. [docs/PRODUCT.md](docs/PRODUCT.md) has the reasons.

- Editing the contents of files, or writing sidecar files into people's folders
- Accounts, sync, hosted search, remote inference, analytics or telemetry
- Tabs, floating palettes, or a plugin marketplace
- Regex or glob modes in the sidebar filter
- Beta channels, or another update framework

## Report a bug

[Open an issue](https://github.com/seandearnaley/strikebrain-viewer/issues/new) with the app's version (About, or the release you installed), your operating system, what you did, and what you expected.

For search or indexing problems, **Show Diagnostic Log** in Index Settings helps. It contains file names and paths from your library, so read it before you attach it.

**Security problems:** please do not put the details in a public issue. Open one that says only that you have found something, and the maintainer will arrange somewhere private to talk. [docs/SECURITY.md](docs/SECURITY.md) has the threat model.

## Propose a change

For anything larger than a fix, open an issue first, so you do not spend a weekend on something that does not fit.

Three short documents govern what gets merged. Read the ones your change touches:

- [docs/PRODUCT.md](docs/PRODUCT.md): what the app is, and what it refuses to become
- [docs/DESIGN.md](docs/DESIGN.md): layout, wording, keyboard, focus and accessibility
- [docs/SECURITY.md](docs/SECURITY.md): files, decoders, subprocesses, networking, updates and dependencies

## Build it

You need [rustup](https://rustup.rs), which installs the toolchain in `rust-toolchain.toml`. On Linux, also install the libraries [`ci.yml`](.github/workflows/ci.yml) lists.

```sh
git clone https://github.com/seandearnaley/strikebrain-viewer
cd strikebrain-viewer
cargo run -p viewer -- ~/some/folder ~/another   # open these folders
cargo run -p viewer -- ~/Downloads/photo.jpg     # show this file in a compact window of its own
cargo run -p viewer                              # reopen the last folders as you left them
```

A build from source shares its saved state with the installed app. Keep a trial run apart by naming another file:

```sh
STRIKEBRAIN_VIEWER_STATE=/tmp/trial.json cargo run -p viewer
```

Semantic search in a source build needs `llama-server`. `just fetch-llama` downloads the pinned build for Apple silicon macOS, or x64 Linux or Windows; `LLAMA_SERVER_PATH` points at one you already have. Packaged builds include it, and filename and full-text search work without it.

## Check it

```sh
cargo install cargo-binstall && cargo binstall just@1.60.0
just setup    # the other pinned tools, and the git hook
just check    # every gate, in the order CI runs them
```

`just check` must pass before each commit. It runs formatting, spelling, Clippy, the tests, engine coverage, documentation links and the dependency audit. While you work, `cargo nextest run -p explorer` (the engine) or one UI test is faster.

- Fix the code rather than weakening a lint, a timeout or the coverage threshold.
- Add a test that fails without your change.
- For anything visible, attach a before and after picture. `just shot` renders the app's main states to `target/shots/` without opening a window.
- GPUI is young and changes often. Check a call against the vendored source rather than memory. [AGENTS.md](AGENTS.md) says where that is, and has every command, test convention and rule in full. It is written for people and coding agents alike.

## Find your way around

```
crates/explorer   the engine: scan, tree, filter, sort, checks, rows; no UI
crates/mermaid    headless pure-Rust Mermaid diagram renderer built on Merman; no UI
crates/viewer     the app: GPUI views, state, saved state, live refresh, menus, updates
  bundle/         Info.plist, Linux desktop entry, and Windows installer script and resources
  tests/ui/       headless UI tests on the real views
docs/             the principles above, the user guide, state machines, research, and the design spec
packaging/        Homebrew cask renderer and WinGet manifest generator
website/          the Next.js site and Remotion interactive tour
```

The [design spec](docs/superpowers/specs/2026-11-22-strikebrain-viewer-design.md) records how each part was designed and measured. Read the section on whatever you are changing.

## Package it

```sh
just bundle           # macOS: target/release/bundle/osx/Strikebrain Viewer.app
just dmg              # macOS: the app in a disk image
just linux-packages   # Linux: a .tar.gz and a .deb
just windows-packages # Windows: a .zip and an installer (needs Inno Setup 6)
```

On a Mac, a local build is signed for that Mac alone. Releases are built, signed and published by [`release.yml`](.github/workflows/release.yml); [AGENTS.md](AGENTS.md#releasing) describes how.

`STRIKEBRAIN_VIEWER_UPDATE_FEED=<url>` points the update check at another feed, such as one served on your machine.

## License

Unless you state otherwise, any contribution you submit for inclusion in this work, as defined in the Apache-2.0 license, is dual licensed under [Apache-2.0](LICENSE-APACHE) and [MIT](LICENSE-MIT), without any additional terms or conditions.
