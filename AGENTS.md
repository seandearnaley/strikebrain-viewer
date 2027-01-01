# Strikebrain Viewer

A native viewer for text, images, audio and video, built on GPUI through GPUI Kit.

## Principles

Read the relevant principle doc(s) before making product, UX, or security decisions — they govern how Strikebrain Viewer works and override generic assumptions:

- `docs/PRODUCT.md` — current product scope, future direction, behavioral invariants, external-binary policy, and non-goals. Read before proposing features, changing behavior, or adding dependencies/tools.
- `docs/DESIGN.md` — visual grammar, interaction/focus/keyboard rules, copy/naming rules, and accessibility invariants. Read before changing any view, control, wording, theme token, or layout.
- `docs/SECURITY.md` — threat model, untrusted-file/Markdown containment, TCC privacy, subprocess/loopback isolation, updater/model verification, and supply chain. Read before touching file I/O, paths, decoders, caches, subprocesses, networking, updates, CI, or packaging.

`docs/STATE_MACHINES.md` holds the app's state machines: their states, transitions and invariants, and the faults found in them. Read a machine's section before changing it, and change the section in the same commit as the code.

Historical and milestone-level feature design lives in `docs/superpowers/specs/2026-11-22-strikebrain-viewer-design.md`. Where it conflicts with the principle docs above, the principle docs win.

## Rules

- Never invent an API. GPUI is pre-1.0 and evolves rapidly. Before using a call, read its current docs or source. Do not translate from memory, React, CSS or older GPUI examples.
- Sources, in order: the vendored source under `~/.cargo/registry/src/*/` (`gpui-kit-1.1.0`, which holds `open_window`, `init`, `driver` and the `test` module; `gpui-0.3.0`; `gpui-base-1.1.0`; `gpui-component-1.1.0`), then `https://gpui-kit.com/llms.txt` (append `.md` to any page).
- Where the installed skills under `.claude/skills` or gpui-kit.com disagree with these Rules or with the vendored 1.1.0 source, the Rules and the source win. The website describes the Kit's main branch, not 1.1.0.
- The toolchain and gpui-kit are pinned exactly; upgrading either is its own change. Other crates use caret requirements, with Cargo.lock committed.
- No taglines, marketing copy, or helper text in working views. If a control or view needs them, fix the layout; only the dismissible first-launch and empty-stage onboarding surfaces carry brief orientation copy (see `docs/DESIGN.md`).
- Prefer the framework's primitive over a custom one. Add a crate only when the standard library and current dependencies do not cover the need.
- `just check` must pass before every commit. The pre-commit hook runs `just lint`; never bypass it with `--no-verify`.
- Never weaken a lint, a `deny.toml` policy, a test timeout or the coverage threshold, or raise `comment_budget`, to make a check pass. Fix the code.
- Silence a lint only with `#[expect(lint, reason = "...")]` on the narrowest item. Clippy rejects `#[allow]` and a missing reason, and an `expect` that no longer fires is an error.

## Commands

| Task | Command |
| --- | --- |
| Every gate; run before each commit | `just check` |
| Format, spelling, workflows and Clippy (the pre-commit hook) | `just lint` |
| Apply rustfmt and Clippy fixes | `just fix` |
| Engine coverage; fails under 90% of lines | `just cov` |
| Line coverage report for viewer's non-UI logic (`audio`, `commands`, `file_ops`, `mcp`, `metadata`, `pdf`, `persist`, `search`, `secret`, `update`, `video`); not part of `check` | `just cov-viewer` |
| Mutation testing over engine and non-UI viewer logic (`.cargo/mutants.toml`); not part of `check` | `just mutants [args]` |
| Engine benchmarks against the budgets; not part of `check` (`EXPLORER_SCAN_ROOT=<large folder>` adds real scans) | `just bench [group]` |
| Balanced (Q8) against Full (BF16) in retrieval quality and speed, on a store holding both; not part of `check` | `just bench-models <store>` |
| Fetch the pinned `llama-server`, which semantic search runs, into `target/llama`; the bundle and package recipes run it | `just fetch-llama` |
| Run the app | `just run` |
| See the app without a window: key states as PNG images in `target/shots/` | `just shot` |
| Release build wrapped as `target/release/bundle/osx/Strikebrain Viewer.app`, signed ad hoc | `just bundle` |
| That app in a disk image, `target/release/bundle/*.dmg` | `just dmg` |
| On Linux, a `.tar.gz` and a `.deb` in `target/release/bundle` | `just linux-packages` |
| On Windows, a `.zip` and an Inno Setup installer in `target\release\bundle` (needs Inno Setup 6) | `just windows-packages` |
| Rebuild the icons and identity in `brand/Strikebrain-Production-Pack` from `brand/build.sh` (macOS 26+, Xcode 26+, resvg, ImageMagick, Geist) | `just brand` |
| Engine tests | `cargo nextest run -p explorer` |
| All tests | `cargo nextest run --workspace` |
| One UI test | `cargo nextest run -p viewer --test ui <name>` |
| Watch: Clippy on save; `n` nextest, ctrl-j other jobs | `bacon` |
| Tools and git hook in a fresh clone | `just setup` |

CI (`.github/workflows/ci.yml`) runs `just check` on macOS for every pull request and push to `main`, and runs Clippy, builds and tests on Linux and Windows. `.github/dependabot.yml` opens grouped weekly dependency PRs (respecting the 7-day publish-age cooldown in `.cargo/config.toml` and leaving pinned `gpui-kit` alone).

## Releasing

`.github/workflows/release.yml` builds the macOS disk image, the Linux packages and the Windows packages with the recipes above, signs them, checks them as a person would install them, and publishes them. To release:

1. Set `version` in the root `Cargo.toml`, run `cargo check` so `Cargo.lock` follows, and merge that.
2. Run `gh workflow run release.yml --ref main` (or Actions > Release > Run workflow). Add `-f dry_run=true` to do everything but publish, for any version, released or not. Follow it with `gh run watch`.
3. When every package passes, the workflow tags the commit `v<version>`, publishes the release with `SHA256SUMS` and a build attestation, downloads and verifies the published files, and (when `HOMEBREW_TAP_TOKEN` is set in the `release` environment) updates `Casks/strikebrain-viewer.rb` in `seandearnaley/homebrew-tap`. A failure anywhere before publish publishes nothing; a version already tagged or released stops the run before it builds.
4. For Windows `winget` (`SeanDearnaley.StrikebrainViewer`), download the `winget-manifests` artifact from the release run (or regenerate locally with `python3 packaging/winget/generate.py --version <v> --sha256 <setup-sha256> --out <dir>`) and submit the 3 YAML files under `manifests/s/SeanDearnaley/StrikebrainViewer/<v>/` to `microsoft/winget-pkgs` (or run `wingetcreate update SeanDearnaley.StrikebrainViewer --version <v> --urls https://github.com/seandearnaley/strikebrain-viewer/releases/download/v<v>/Strikebrain-Viewer-<v>-windows-x64-setup.exe --submit`). Both `winget upgrade` and the in-app updater read and update `HKCU\Software\Microsoft\Windows\CurrentVersion\Uninstall\ai.brainstrike.viewer_is1` (`DisplayVersion`), so neither fights the other.

Publishing makes the release live for every installed app at its next check, and installed apps hold a release to what they were built with:

- The file names (`update::feed::file_for`: `Strikebrain-Viewer-<v>-macos-arm64.dmg`, `Strikebrain-Viewer-<v>-windows-x64-setup.exe`, `strikebrain-viewer_<v>_amd64.deb`) are a contract with every installed version: renamed, those versions never find their update.
- Tags stay `v<semver>`, with no pre-release part and no build metadata, which installed apps refuse.
- The macOS Team ID and bundle identifier, and the subject of the Windows signing certificate, stay as they are, or installed apps refuse the update.
- `deny.toml`'s `[graph] targets` lists every release target: `cargo deny check` covers those alone, the three today.

A pull request that touches the workflow, the `justfile`, `crates/viewer/bundle`, `crates/viewer/build.rs`, `brand` or `packaging` runs it as a rehearsal: unsigned, unpublished, its files kept as artifacts.

Signing runs in the repository's `release` environment, which only `main` can use; its secrets and variables are named in the workflow's header. macOS imports the Developer ID Application certificate into a keychain made for the job, signs with the hardened runtime, and `just dmg` notarizes the app with an App Store Connect API key (`strikebrain-viewer-notarize`) and staples its ticket to it, then builds, notarizes and staples the disk image. The app needs its own stapled ticket: the image's ticket stays with the image, so without it Gatekeeper fetches the app's ticket online on its first launch, and refuses an offline one. The workflow checks both tickets and Gatekeeper. Locally, `just bundle` and `just dmg` sign ad hoc, or with `CODESIGN_IDENTITY` when it is set, and notarize when `NOTARY_KEY`, `NOTARY_KEY_ID` and `NOTARY_ISSUER_ID` are set.

Windows signs with Azure Artifact Signing (account `seandsigning`, profile `public-trust`). The Entra app `strikebrain-viewer-release` trusts only this repository's `release` environment through GitHub's OIDC token, so no Azure password is stored. The workflow signs the executable with Microsoft's action, then sets `SIGNTOOL` to run `crates/viewer/bundle/windows-sign.ps1`, which `just windows-packages` hands to Inno Setup to sign the uninstaller and the installer. The check requires every file to carry a valid, timestamped signature from one publisher. `crates/viewer/build.rs` compiles `bundle/windows.rc` into the executable: icon 1, which GPUI loads for the window, and the version details.

The icons come from `brand/Strikebrain-Production-Pack` (its README describes each file): macOS's `Assets.car` and `AppIcon.icns`, compiled by `actool` from the Icon Composer icon `AppIcon.icon`, which the bundle names with `CFBundleIconName`; Windows's `Strikebrain.ico`; Linux's `hicolor` tree. `actool` needs macOS 26 and Xcode 26, which the runners lack, so `just brand` runs on a Mac and its output is committed; the builds only copy it.

To renew: a new Developer ID certificate means a new `MACOS_APPLICATION_P12`, `MACOS_P12_PASSWORD` and `MACOS_APPLICATION_IDENTITY` (`gh secret set <name> --env release`); a revoked notary key means new `NOTARY_API_*` secrets. Azure rotates its short-lived certificates itself; keep the identity validation current.

Iterate on the narrowest check. Engine work needs only the engine tests.

`just check` stops at the first failure. In order: the comment budget (`just comments`), `cargo fmt --check`, `typos`, `zizmor --offline .github`, Clippy on all targets (and, on a Mac, on `tests/shots.rs`, which `--all-targets` leaves out), Clippy on the production feature set (`-p viewer --lib --bins`, without test-support), nextest with the `ci` profile, doc-tests (nextest skips them), `cargo doc` (broken doc links), engine coverage, `cargo shear` (unused dependencies and source files no module includes), `cargo deny check` (advisories, licenses, bans, sources; fetches the RustSec database). It sets `CARGO_BUILD_WARNINGS=deny`, so any warning fails it; plain `cargo` commands only warn, so you can iterate. Release recipes build through `cargo auditable build` so shipped binaries embed their dependency tree.

Lints live in the root `Cargo.toml` (`[workspace.lints]`, one comment per non-obvious choice) and `clippy.toml`. Tests may `unwrap` and `panic`; elsewhere return errors or use `expect("why it cannot fail")`. `std::thread::sleep` is banned: in tests, drive time with the GPUI executor's timer and clock.

nextest reports a test as slow after 10 s and kills it after 30 s (`.config/nextest.toml`). A test that needs longer is a defect.

## Saved state and live refresh

- The app saves its state to `~/Library/Application Support/ai.brainstrike.viewer/state.json` (the platform config folder, through `directories`; `crates/viewer/src/persist.rs`). `STRIKEBRAIN_VIEWER_STATE=<file>` points a run elsewhere, for example `STRIKEBRAIN_VIEWER_STATE=/tmp/s.json just run`, so trying a build never touches your own state: its shortcuts, command history and MCP instance file sit beside that file too (`s.json.keymap.json`, `s.json.command-frecency.json`, `s.json.mcp-instance.json`), unless their own variables (`STRIKEBRAIN_VIEWER_KEYMAP`, `STRIKEBRAIN_VIEWER_MCP_INSTANCE`) name another. A file the app cannot read, such as a newer build's, moves to `state.json.bak` at the first save.
- Tests never touch it: `AppView::new` saves nothing and follows nothing. Tests that save pass `Session { store: Some(StateStore::at(<temp>/state.json)), .. }` to `AppView::with_session`, or a store to `open_main_window`. The bundle identifier lives in `persist::APP_ID` and in `crates/viewer/bundle/Info.plist`; a unit test keeps them equal.
- Saves are timed on GPUI's clock: in a test, `cx.executor().advance_clock(SAVE_DELAY)` then `run_until_parked` writes a pending save; `cx.quit()` runs the quit save.
- The file holds a list of folders (`"version": 3`, `persist/format.rs`) and `explorer_hidden` beside `explorer_width`. A file of any other version is set aside as `state.json.bak` and the app starts fresh. Copies of the app that run together merge what each changed as they save. Files opened on their own are never saved. Read it back in a test with `StateStore::at(path).load()` rather than matching its text.
- The file also keeps the update settings: `check_updates`, and `last_update_check`, the last check that found the app up to date (none once a check finds an update). `Session::update_settings` starts the updater with them, and `Session::updates` (`UpdateOptions`) turns it on; `open_main_window(folders, store, watch, updates, cx)` turns it on with `updates`, against GitHub or `STRIKEBRAIN_VIEWER_UPDATE_FEED`. UI tests build an updater only with `UpdateOptions` naming a feed that a `TcpListener` in the test serves and a temporary `updates_dir`, and move the calendar on the scheduler's clock (`advance_clock`; `set_utc_now` for a sleep), as `tests/ui/updates.rs` does. The `update` module's unit tests build one with an empty feed and automatic checks off, and set its offer themselves.
- Every folder is a top-level row, even alone, and so is a file opened on its own that no folder lists. UI tests open real folders and files with `Launch::Folders(vec![...])`; `tests/ui/main.rs` has `node` (a path inside the first folder), `node_at` (a path on disk), `under(dir, rows)` (the rows of one folder, its own row first), `checked` (checks by path inside their folder), `open_app_with_session` (a window over a `Session`: a saved view, a state store, the explorer hidden), `refresh`, `clipboard`, `until` (waits in real time) and `dispatch` (an action, as a key, a menu item or a button sends it). `Launch::Tree` shows a `Tree::from_paths` fixture as it is, with no folder rows.
- Unit tests of a view that need the window use `crates/viewer/src/testing.rs`: `open_app` opens the app on a folder, and `Indexed` is a folder of files indexed with vectors the test makes up, so what search, the Atlas and the groups find is known without a model.
- Tests are silent: `Session::audio_output` is `AudioOutput::Silent` unless set, and silent playback runs on GPUI's clock, so `advance_clock` moves it. `open_main_window` sets `AudioOutput::System`.
- Tests run the bar's and the More menu's commands by dispatching their actions from `viewer::keys` (public for this), not by clicking inside the More menu; only the menu's own tests in `tests/ui/bar.rs` click its items. Tests click the bar's buttons but never press and drag on the bar: the test platform does not implement moving a window.
- Live refresh (`state/watch.rs`) is off unless `Session::watch` is set. Tests with a real watcher (`tests/ui/watch.rs`) call `cx.executor().allow_parking()`, since its thread wakes the app, and wait in real time with `until`. In such a test every executor timer costs up to 100 ms of real time (the test scheduler parks in 100 ms slices), so wait in few, long steps.

## Updates

The updater (`crates/viewer/src/update.rs`; the spec's Milestone 9) checks GitHub's latest release and installs through whatever owns the installation.

- `STRIKEBRAIN_VIEWER_UPDATE_FEED=<url>` points a run at another feed: `https`, or `http` to `localhost`, `127.0.0.1` or `[::1]`. Release builds honour it too.
- A plain `just run` checks GitHub 5 s after launch, unless its saved state holds a check under a day old that found the app up to date. A development build only opens the release page; it never installs.
- Each version downloads into `updates/<version>` in the platform's cache folder: `~/Library/Caches/ai.brainstrike.viewer` on macOS, `~/.cache/viewer` on Linux, `%LOCALAPPDATA%\brainstrike\viewer\cache` on Windows. On macOS the new app stages in `.Strikebrain Viewer.update/offer-<version>-<digest>`, beside the installed one, where the next launch finds it again.

### The check by hand

On a Mac, before releasing a change to the updater. The staged app's own version must be the release's, so the installed app is a build marked older than the update:

1. The update: a release dry run's disk image (`gh workflow run release.yml --ref main -f dry_run=true`, then `gh run download <run> -n macos`), version V. Attach it (`hdiutil attach`), assess the app inside with `spctl --assess --type execute`, and detach it. Done when spctl accepts the app and the image is detached.
2. The app it updates: first move any `/Applications/Strikebrain Viewer.app` out of `/Applications`, to a folder you keep, such as your home folder, and with it the cache's `updates` folder, `~/Library/Caches/ai.brainstrike.viewer/updates`: the trial app deletes every other version's download there. Set the root `Cargo.toml`'s version below V and run `cargo check`, so `Cargo.lock` follows (as Releasing's step 1 does: `just bundle` builds `--locked`), then run `just bundle` with `CODESIGN_IDENTITY` set to the Developer ID Application identity, copy the bundle into `/Applications`, and `git restore Cargo.toml Cargo.lock`. Done when `codesign -dv` on the copy shows the Team ID and `git status` is clean.
3. The feed: a folder holding the disk image and a file `latest`, GitHub's reply with `tag_name` `vV`, an `https` `html_url`, and one asset named `Strikebrain-Viewer-V-macos-arm64.dmg` with the file's `size`, `"digest": "sha256:<shasum -a 256>"` and `browser_download_url` `http://127.0.0.1:<port>/<name>`; served by `python3 -m http.server <port> --bind 127.0.0.1` in it.
4. The environment: GPUI's restart relaunches through `open`, which passes on nothing of the caller's, so set both variables for the session: `launchctl setenv STRIKEBRAIN_VIEWER_STATE "$TMPDIR/strikebrain-trial.json"` and `launchctl setenv STRIKEBRAIN_VIEWER_UPDATE_FEED http://127.0.0.1:<port>/latest`. (Or back up the real state file and restore it after.) The state file stays under `$TMPDIR`, never in Desktop, Documents or Downloads, which macOS guards.
5. A click-time check that fails: `open` the app and keep some of its window uncovered, here and in the next step: GPUI stops drawing a window that others cover. It checks the feed 5 s in. Once the bar shows Update Available, append a byte to a file in `/Applications/.Strikebrain Viewer.update/offer-*/Strikebrain Viewer.app/Contents/Resources`, then click Update Available and, in its dialog, Restart to Update. Done when the alert "Couldn't install the update" names codesign, the disk image opens in Finder, and the installed app is unchanged. Eject that image before the next step.
6. The update: Check for Updates…, then Restart to Update in the dialog it opens. Done when the app relaunches as V (About says so) and `/Applications` holds no `.Strikebrain Viewer.update`.
7. The privacy log: `/usr/bin/log show --info --debug --last 15m --predicate 'subsystem == "com.apple.TCC"'`. A request is the lines that share a `msgID`: `AUTHREQ_SUBJECT` and `AUTHREQ_ATTRIBUTION` name the app, `AUTHREQ_CTX` the service. Done when every request that names `ai.brainstrike.viewer` says `preflight=yes`, which is macOS looking up a status: each launch makes some for ListenEvent, DeveloperTool and ScreenCapture, and a tool that drives the app adds Accessibility. `preflight=no` is a real access, such as `kTCCServiceSystemPolicyDocumentsFolder`, and fails the check.
8. Restore everything: quit the app, `launchctl unsetenv` both variables and stop the server. Remove the trial app from `/Applications`, and `/Applications/.Strikebrain Viewer.update` if a step left it, then move the original app back (or install the published release, once it is out). Remove the trial's `updates` folder from the cache (and the cache folder itself if the trial made it), then move the original one back. Remove the temporary state file. Done when `launchctl getenv` prints nothing for either variable, and `/Applications` and the cache's `updates` hold what they held before.

## Tools

Pinned like the toolchain; upgrading one is its own change. `just setup` installs these with `cargo-binstall` (1.31.0; `brew install cargo-binstall`, then `cargo binstall just@1.60.0`) and points `core.hooksPath` at `.githooks`.

| Tool | Version | Config |
| --- | --- | --- |
| Rust with rustfmt, Clippy, llvm-tools | 1.100.1 | `rust-toolchain.toml`, `rustfmt.toml`, `clippy.toml`, `[workspace.lints]` |
| just | 1.60.0 | `justfile` |
| typos-cli | 1.53.0 | `_typos.toml` |
| cargo-nextest | 0.9.154 | `.config/nextest.toml` |
| cargo-llvm-cov | 0.9.4 | `justfile` (`cov`) |
| cargo-shear | 1.14.1 | none |
| cargo-deny | 0.22.3 | `deny.toml` |
| cargo-auditable | 0.7.8 | `justfile` (release builds) |
| zizmor | 1.33.1 | `justfile` (`lint`) |
| cargo-mutants | 27.1.0 | `.cargo/mutants.toml`, `justfile` (`mutants`) |
| bacon | 3.27.0 | `bacon.toml` |

## Build times

Measured on 2026-11-23, Apple M4 Max (16 cores), Rust 1.100.0.

| Build | Time |
| --- | --- |
| Cold `cargo build -p viewer` | 64 s |
| Warm rebuild after touching `crates/viewer/src/app.rs` | 0.7 s |
| Engine test cycle after touching `crates/explorer/src/lib.rs` | 0.5 s |
| `just check`, warm, nothing changed (after the final fixes; the live-refresh tests wait on real events) | 14 s |
| `just lint` (the pre-commit hook), warm | 0.5 s |
| `just bundle` after a debug build (thin LTO, one codegen unit) | 73 s |
| `just bundle` again after a small change | 25 s |

On this machine, a step that takes several times longer than these is a defect. Stop and report it.

## Hot reload

Not available. `gpui` 0.3.0 has a `hot-reload` feature (forwarded by `gpui-kit` 1.1.0), but it only applies patches when the app is launched by the Dioxus CLI with `dx serve --hot-patch`; without `dx` it logs a warning and does nothing. Rebuild and restart instead.

## Known gaps

- A command's key takes ⌘ on macOS and Ctrl elsewhere: `secondary!` in `crates/viewer/src/keys.rs` writes it for the platform the app is built for, and a test presses it as `secondary-f`. Back, Forward and the sidebar are `cmd-[`, `cmd-]` and `ctrl-cmd-s` on macOS, `alt-left`, `alt-right` and `ctrl-b` elsewhere. GPUI draws no menu bar on Windows and Linux, so the commands there are their keys and the bar's buttons. Tests that make symlinks or FIFOs are `#[cfg(unix)]`.
- The window's bar is the Kit's `TitleBar` on every platform. On Linux, where the desktop draws its own title bar, the window has two bars, the system's and the app's. The Windows bar, with the Kit's caption buttons, is checked only on GitHub's runner; nobody has looked at it on a Windows desktop.
- The Go menu's Back and Forward stay enabled where there is nowhere to go, and do nothing there: GPUI greys a menu item only when nothing handles its action. The bar's Back and Forward are disabled there.
- Copy puts files on the system's clipboard only on macOS (`write_os_clipboard_files`). On Windows and Linux, files copied in the app can be pasted only in the app.
- Paths compared with a tree's go through `explorer::canonical`, which on Windows drops the `\\?\` prefix of the system's canonical form where the path means the same without it (`dunce`); Clippy rejects `std::fs::canonicalize`. A path that needs the prefix (a reserved name such as `con`, more than 260 characters) keeps it, and shows with it.
- A local bundle is signed ad hoc (`codesign -s -`), for this Mac and for tools that find the app by bundle identifier. Only the release workflow signs with the Developer ID certificate and notarizes.
- Releases cover macOS on Apple silicon, and Linux and Windows on x86-64. There is no Intel Mac build (none can be run here to test), no Linux Arm build and no Windows Arm build.
- The Windows packages are checked only on GitHub's runner: the installer runs silently there and relaunches the installed app, the installed app starts, and the uninstaller removes it. Nobody has watched the installer's pages or the app's icon on a real Windows desktop from them.
- Live refresh rescans the whole folder a change is in, on any change a scan would show, as the design says; the other folders are left alone. In a folder that keeps changing, the wait before a rescan grows from 150 ms to 2 s, and starts again after 4 s of quiet. A scan that takes longer than the wait is followed at once by the next.
- Paths opened together can finish loading in any order, and keyboard focus can end on a different one of their rows each time. The model in `state/folders/orders.rs` does not check focus.
- Folders are told apart by their canonical paths, and `realpath` does not join macOS firmlinks: `/System/Volumes/Data/Users/x` and `/Users/x` stay different, so the same folder added under both is listed twice. The picker and Finder give `/Users/...`.
- A saved folder that no longer exists at launch is dropped from the saved state, as the design asks, even when it is only on a volume not mounted that day.
- A change to the global git excludes does not trigger a rescan, nor does one to the `.git/info/exclude` of a repository whose root is above the open folder. A change to a `.gitignore`, or to the exclude file of a repository inside the folder, does.
- A file opened on its own is not followed on disk; Refresh, or opening it again, reads it again. On macOS, watching even one file with FSEvents asks for access to its folder, which opening the file does not.
- To see what macOS's privacy system asked or decided while the app ran: `/usr/bin/log show --info --debug --last 5m --predicate 'subsystem == "com.apple.TCC"'` (zsh's `log` is a builtin, so give the path). `tccutil reset SystemPolicyDownloadsFolder ai.brainstrike.viewer` forgets the app's answer for Downloads, so the request shows again.
- "Open With" lists the app only for the types `crates/viewer/bundle/Info.plist` names: macOS ignores a catch-all claim there. A source format macOS has no text type for needs its extension in the Source Code entry. To see what macOS offers after a change, `just bundle`, then ask `NSWorkspace.shared.urlsForApplications(toOpen:)` for a sample file. Windows and Linux hand the file over as an argument, which works; the Linux desktop entry registers the app, and the Windows installer registers nothing, so there it is Open With > Choose another app.
- `just shot` draws offscreen. To see the real window, `just bundle`, launch the app, find its window id with `CGWindowListCopyWindowInfo` and run `screencapture -x -o -l <id> out.png`. While the screen is locked `screencapture` captures nothing.
- Run the bundled binary with `STRIKEBRAIN_VIEWER_STATE=<temp file>` when trying it; without it the run writes your own saved state.
- Space then Esc within the fullscreen animation can leave the window fullscreen: GPUI exposes no transition state.
- The live-refresh tests wait on real file-system events, about 2 to 5 s each; they are the slowest in the suite.
- Updates (the spec's Risks has the detail):
  - Windows and Linux have never run the in-app update end to end; CI checks only that a silent install relaunches the installed app.
  - macOS: the code requirement names the Team ID in the certificate's subject, not the Developer ID certificates' own fields (Gatekeeper's assessment stands in). A bundle the person cannot write, such as another user's, updates through the disk image. `hdiutil attach -mountpoint` and `detach` warn that they are deprecated on macOS 27, and stay while macOS 11 is supported. GPUI's restart only logs a relaunch script that fails to start. An app kept in Desktop, Documents or Downloads may make macOS ask for that folder.
  - Windows: the publisher is the certificate's subject alone, so an identity validated again under another subject breaks every installed copy's updates. Every silent install relaunches the app. A PowerShell that fails sends the update to the release page. An install made with Run as administrator is updated per user.
  - Everywhere: proxies come from environment variables only; an unused offer's staged copy and cache files stay until the next update; GitHub allows 60 unauthenticated requests an hour per address; after a non-offline failed check, download or install the automatic checks wait 1, 2, 4, then 7 days across launches, whereas offline failures (`HostNotFound`, `ConnectionFailed`, `Timeout`, `Io`) only defer checks for 24 h within the current session without writing `retry.json`; while an update is ready no check runs; only macOS checks the version inside the update.
- The gallery uses scaled JPEG decoding and a disk cache. Other raster formats and fallback decodes may still load the whole image. Up to four reads run at once. The full-resolution measurements in the spec's Risks predate the scaled JPEG path.
