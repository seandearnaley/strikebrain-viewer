# Strikebrain Viewer design

Status: design approved by Sean on 2026-11-22. Milestones 0 to 5 are built (2026-11-23), with the final review's fixes, milestone 6, several folders, and milestone 7, the gallery (2026-11-23), and milestone 8, the window, approved and built on 2026-11-26; where the build settled a question the design left open, the section below says so. Milestone 8's check by hand was done on 2026-11-26: after `tccutil reset`, the bundled app opened a picture from `~/Downloads` as a row of its own with no request for access; watching that file alone did ask, so file rows are not watched (see the M8 As built). Milestone 9, updates, was approved and built on 2026-11-26, with the final review's fixes. Milestone 9's check by hand was done on 2026-11-26: a build marked 0.1.1 and signed with the Developer ID updated itself from a local feed to the release dry run's signed and notarized 0.1.2 and relaunched as 0.1.2, and a staged copy changed before the click was refused (see the M9 As built).
Companion page: https://claude.ai/artifact/4PaAcuEDiMKYJKyEFCpkD3

## Purpose

A native desktop viewer for text, images, audio and video.

- Left pane: brainstrike's file explorer, ported to Rust, holding any number of folders, and files opened on their own. Filter the tree, check files. It hides, and the stage takes the window.
- Right pane: a stage. Two or more checked files show as a gallery, a grid of tiles; one file opened from it, or from the tree, fills the pane, and arrow keys move through the checked set.
- One title bar across the top holds both panes' commands, the stage's title, and Back and Forward through what the stage showed.
- Space on the stage plays or pauses audio and video. On other files it starts a fullscreen presentation.

Goals, in order: speed at million-file scale, a small codebase, and code Sean can learn Rust and GPUI from.

CI builds and tests macOS on Apple silicon and Windows and Linux on x86-64.

## Settled decisions

1. **GPUI through GPUI Kit.** `gpui-kit = "=1.1.0"`. The explorer tree is built directly on GPUI's `uniform_list`, not the Kit's `Tree`.
2. **The stage shows folders, files and the gallery.** Opening a folder lists its immediate children in display order. Opening a file fills the pane. The gallery groups checked files, and ← and → in the file view move through that selection; see [Stage](#stage) and [Gallery](#gallery).
3. **Space depends on focus.** It toggles a checkbox in the tree, controls playback in the audio and video players and starts presentation on other files.
4. **Filter terms are ANDed.** Each include term must occur in the file name or in an ancestor folder name.
5. **The filter block is small.** One text input offers All, Images, Audio, Video and Text. No presets, chips, glob lists or regex mode.

## Stack

| Piece | Version | Notes |
| --- | --- | --- |
| Rust | 1.100.1, edition 2024 | Pinned in `rust-toolchain.toml` with `rustfmt` and `clippy`. |
| `gpui-kit` | `=1.1.0` | Feature `syntect`. Dev-dependency adds `test-support` at the same version. Re-exports GPUI (`gpui 0.3.0`). |
| `ignore` | 0.4 | Matches names against `.gitignore` rules. |
| `memchr` | latest | Substring search for the filter. |
| `fixedbitset` | 0.5 | Selection, expansion and visibility sets. |
| `icu_collator` | 2 | Natural, case-insensitive name order. Matches brainstrike's `Intl.Collator(undefined, { numeric: true, sensitivity: "base" })`. |
| `notify` 9, `directories` 6, `serde` 1, `serde_json` latest | | Milestone 5. No debouncer crate: the window, 150 ms at first, runs on GPUI's timer, which tests drive. |
| `futures` 0.3 | | Milestone 5: the channel from the file watcher's thread into a GPUI task. GPUI exposes none and already builds this crate. |
| `image` 0.25 | | Milestone 7: the gallery's thumbnails, decoded and scaled down to the tile; a GPUI image is made of its frames. GPUI already builds it with the same formats; it was a dev-dependency before. |
| `ureq` 3, `semver` 1, `sha2` 0.11 | | Milestone 9: the update check and download. `ureq` without its default features, with `rustls-no-provider`, `platform-verifier` (certificates checked against the system's store: the default `rustls-webpki-roots` vendors Mozilla's roots under a licence `deny.toml` does not allow) and `rustls` itself, already in the graph, for the `ring` provider each request is given (without one, the first https request panics); no `json` and no gzip: the feed is read as bytes and parsed with `serde_json`, and a release file is already compressed. `sha2` without default features. `deny.toml` checks only the three targets the release builds (`[graph] targets`), which leaves out a root bundle that only wasm32 builds pull in under `rustls-platform-verifier`. |
| `criterion` 0.8, `proptest` latest, `tempfile` latest | | Dev-dependencies of the engine. |

Rules for every dependency:

- "Latest" means the newest stable release on crates.io on the day the crate is added. `Cargo.lock` is committed.
- Check the current docs and source before using an API. GPUI is pre-1.0 and both release often. Never translate an API from memory, from React, or from an older GPUI example.
- Add a crate only when the standard library or an existing dependency does not cover the need.

## Repository layout

```
strikebrain-viewer/
├─ Cargo.toml             workspace: pinned versions, lints, dev and release profiles
├─ rust-toolchain.toml, rustfmt.toml, clippy.toml, deny.toml, _typos.toml, bacon.toml
├─ justfile, .config/nextest.toml, .githooks/
├─ AGENTS.md, README.md
├─ docs/superpowers/specs/
├─ brand/               build.sh and the production pack it writes: icons and identity
└─ crates/
   ├─ explorer/           library, no GPUI
   │  ├─ src/lib.rs, content.rs, bits.rs, parallel.rs, remap.rs, rows.rs
   │  ├─ src/tree.rs, tree/     the scanned tree; join.rs: several folders as one
   │  ├─ src/scan.rs, scan/     walking, sizes, SMB listings, and which changes on disk a rescan would show
   │  ├─ src/storage.rs, storage/   disk usage of a folder, ignored files and all, and its slices
   │  ├─ src/selection.rs, filter.rs, sort.rs   checks, the filter's query, display order
   │  ├─ src/explorer.rs, explorer/   the state of the tree on screen: rows, filtering, folders, gallery, saved views
   │  ├─ tests/dependencies.rs   which crates each of ours may depend on
   │  └─ benches/engine.rs
   └─ viewer/             binary `strikebrain-viewer`
      ├─ src/main.rs, lib.rs, app.rs, launch.rs, title_bar.rs, menus.rs, context_menu.rs, keys.rs, drag.rs, theme.rs, assets.rs
      ├─ src/explorer_panel.rs, explorer_panel/, row.rs, columns.rs, columns/   the explorer; content/: indexes and their settings
      ├─ src/stage.rs, stage/    the file view, folders, gallery, Storage, Atlas, Stage Search, Related
      ├─ src/search.rs, search/  the index, the model and its server, and what searches and maps them
      ├─ src/audio.rs, audio/, video.rs, video/   decoding, playback and metadata
      ├─ src/state.rs, state/    what is open, checked, filtered and shown; history.rs: Back and Forward
      ├─ src/persist.rs, persist/   the saved state
      ├─ src/update.rs, update/  the updater; macos, windows and linux: each platform's last step
      ├─ src/testing.rs          helpers of the unit tests
      ├─ bundle/          Info.plist, desktop entry, Windows resources and installer script
      └─ tests/ui/main.rs and one module per area (updates.rs: the updater against a local feed), tests/shots.rs, tests/support/, tests/fixture/
```

`explorer` never depends on `gpui-kit`. Its tests must compile and run without building the UI stack.

Workspace settings:

- `resolver = "3"`.
- Lints: `unsafe_code = "forbid"`; clippy `all` and `pedantic` at warn.
- Dev profile: `debug = "limited"`, `split-debuginfo = "unpacked"`, and `opt-level = 3` for all dependencies via `[profile.dev.package."*"]`, because the Kit guide's per-crate list omits `gpui-base` and GPUI's platform crates.

## Engine: crate `explorer`

### Tree

A scan produces one immutable `Tree`, shared as `Arc<Tree>`. Nodes are numbered in depth-first pre-order. `NodeId` wraps a `u32` and borrows its tree. The root folder is id 0.

The explorer shows a joined tree: the scanned folders as its top-level folders, and files opened on their own as top-level files, in the order they were added, under a root of its own that is no folder on disk and never a row. A file opened on its own is scanned as a tree of one node and joined as a folder is; its subtree is its own id. Each folder's nodes keep their order and come one folder after another, so ids stay pre-order and a subtree stays one id range; selection, filter, sort and rows work on it unchanged. Joining copies each column in bulk with its ids shifted and sorts nothing again. The tree keeps, for each scanned folder, its top node, its absolute path and its sizes; `abs_path`, `find_abs` and `folder_of` answer by folder. A `Tree::from_paths` fixture is a tree of one folder whose path is empty.

Parallel arrays, one entry per node:

- `names`: a `NameArena`, one `String` buffer plus one offset per node.
- `haystack`: the lowercased names in one buffer, separated by `\0`, for the filter.
- `parent: Vec<NodeId>`
- `end: Vec<u32>`: the subtree of `id` is the id range `id..end[id]`.
- `depth: Vec<u16>`
- `kind: Vec<Kind>`: `Dir`, `File`, `Symlink` or `Unreadable`.
- `size`: a file's byte size; a folder's is the sum of its files. Kept per scanned folder and set once, when that folder's sizes are read, so one folder's sizes can arrive after the others'. A joined folder shares its sizes with the scan it came from, so sizes read into either reach both.
- `ext: Vec<u16>`: index into a small table of interned lowercase extensions.
- `files: FixedBitSet`: 1 where the node is a file or a symlink.
- `children`: each folder's child ids as one slice of a shared `Vec<NodeId>`. This list holds the display order.

Invariants. Each is a property test.

1. `parent[id] < id` for every node except the root.
2. For a file, `end[id] == id + 1`. For a folder, `id..end[id]` contains exactly its descendants and itself.
3. Ids follow canonical order: within a folder, folders first, then natural name order ascending. The one exception is the root of a joined tree, whose children are its top-level entries in the order joined.
4. `size[folder]` equals the sum of `size` over the files in its range.

Ids are stable for the life of one `Tree`. Sorting never changes them. A rescan produces a new `Tree` with new ids; state is carried across by path. An id borrows its tree, so it cannot be kept in a callback, a drag or a view. What is kept is a `HeldNode` (`Tree::hold`): the id with its tree's stamp, which `Tree::node` gives back in that tree and in no other. `AppState` takes and gives `HeldNode`s, so a press or a drop on a tree since replaced does nothing.

### Scan

- Several threads list folders, off the UI thread. Each folder is listed once, and the ignore files in the listing are read once.
- Default rules: honour `.gitignore`, `.ignore` and global git excludes; show dotfiles; never follow symlinks; always skip `.git` and `.DS_Store`. An ignore file that is not a regular file, or is over 1 MiB, has no rules.
- "Show ignored" rescans with the ignore rules off. `.git` and `.DS_Store` stay skipped.
- File size comes from each file's metadata.
- A folder that cannot be read becomes a node of kind `Unreadable`. A symlink is a leaf, whatever it points to.
- A regular file scans as a tree of one node, the file with its size (`Tree::file`): a file opened on its own. A root that is a FIFO, a socket or a device is an error.
- Refresh rescans every folder, each on its own, with the current rules.
- Every scan carries a generation number. A result whose generation is not the latest for its folder is dropped.
- No caps on entries per folder, depth or total nodes.

`Tree::from_paths(&[&str])` builds a tree from path strings, so engine tests need no disk. `Tree::unreadable(path)` is a folder that could not be read: one node of kind `Unreadable`, so it keeps its place among the folders.

### Selection

One `FixedBitSet` over node ids. Only file bits are ever set.

The universe of a folder is the set of files in its range that pass the current filter. With no filter it is every file in the range.

- A file is `On` or `Off`.
- A folder is `Off` when no file in its universe is selected, `On` when its universe is non-empty and fully selected, `Mixed` otherwise. An empty universe is `Off`.
- Clicking an `On` folder clears every file in its range, including files the filter hides.
- Clicking an `Off` or `Mixed` folder selects every file in its universe.
- Select all selects every file that passes the filter. Clear empties the set.
- There is no selection cap.

A folder's state is a population count over its range. It is computed only for rows on screen.

### Filter

Input: the query string and a kind (`All`, `Images`, `Audio`, `Video`, `Text`).

Query grammar, as in brainstrike:

- Split on whitespace. A term starting with `-` and longer than one character is an exclude term. Every other term is an include term.
- Terms match individual names as lowercase substrings, with accents composed, so either form of `é` matches the other. A matching folder supplies that term to all descendants.

Rules:

- With an empty query and kind `All` the filter is inactive and every node is visible, empty folders included.
- A file passes when it and its ancestor folders together supply every include term and none contains an exclude term. The synthetic root contributes no terms.
- A folder whose name contains an exclude term is removed with its whole subtree.
- Kinds `Images`, `Audio` and `Video` use their extension lists in `content.rs`. Kind `Text` excludes those lists and the known binary extensions. Kind `All` passes every file.
- A file is visible when it passes both the query and the kind.
- A folder is visible when it is not removed and either has a visible descendant or, under `All`, satisfies every term of a non-empty include list through its own name and its ancestors.

Output: a `Visibility` bitset, built by matching terms against the name buffer and then walking backwards to mark ancestors.

While a query or a kind other than `All` is active:

- Every folder with a visible descendant is shown open. The stored expansion set is not modified and returns when the filter clears.
- Collapsing a folder is allowed. Those collapses live in a temporary set that resets whenever the query text or kind changes.

The filter is a pure function `(&Tree, &Query, KindFilter) -> Visibility`. The app runs it on a background task and applies the result with a generation check. Replacing the stored task cancels the previous run.

### Sort

- Keys: `Name`, `Type`, `Size`. Direction: ascending or descending. Default `Name` ascending.
- Folders always come before files, in both directions.
- `Name`: natural order, case-insensitive. `Type`: extension, then name. `Size`: bytes, then name. Direction applies to the primary key only; the name tiebreak is always ascending.
- A re-sort reorders each folder's slice of `children`. Nothing else changes. The top-level folders of a joined tree keep the order they were added in.

### Rows

`rows: Vec<NodeId>` is the flattened visible list. It is rebuilt in full after any change to expansion, visibility or sort, by a depth-first walk over `children` that skips closed folders. The root node itself is not a row; in a joined tree the top-level rows are the folders.

The gallery is every selected file in display order across the whole tree. The filter does not affect it.

### Facade

`Explorer` owns the `Arc<Tree>`, selection, expansion, visibility, sort and rows. It is a plain struct with no async and no UI types. Its methods cover: read rows, read a node's check state, toggle a check, select all, clear, toggle a folder, expand all, collapse all, set sort, apply a filter result, iterate the gallery, and add, rescan or remove one folder. Each of those carries selection and expansion across by path and returns the old-to-new id mapping and where `current` goes.

Several folders (milestone 6): `add_folder` joins a scan as a top-level folder, open, at a given place among the folders; the top-level entries its scan lists leave (folders, and since milestone 8 files opened on their own), their checks and open folders carried into it by path. `replace_folder` puts a new scan of one folder in its place and `remove_folder` takes one out with its checks. The folders that stay move whole: their ids shift and nothing is compared. A rescanned folder, or one taken in, merges with the new scan by name, as a refresh does. A folder whose every file was checked keeps every file checked across its rescan; a folder added after Select all comes in unchecked, since each folder counts on its own. `snapshot().folders()` names each folder's open folders and checks relative to it, and `restore_folder` brings one folder's back without touching the others.

### Content

`content.rs` holds pure functions with no I/O of their own:

- `viewer_for(name, head) -> Viewer` returns `Image`, `Audio`, `Video`, `Markdown`, `Code` or `Unsupported`. `head` is the first 8 KB of the file.
- Recognized image, audio and video signatures take precedence over filename extensions in previews and search. An M4A filename still identifies audio when the container shares a generic ISO media brand with video. Other files use their media extension when one is known. Otherwise a NUL byte or known binary extension means `Unsupported`.
- `md` and `markdown` are `Markdown`. Other text is `Code`.

## App: crate `viewer`

### State

One entity, `AppState`, owns:

- the folders asked for, and the files opened on their own, in the order added: each with its canonical path, its latest scan, its watcher (a folder's; a file opened on its own has none), why it could not be read, and its part of a saved view waiting for its scan
- `explorer: Explorer`, over the folders and files on screen
- `current: Option<HeldNode>`: the file on the stage
- `view`: which of the stage's views shows, the gallery or the file view
- `tile: Option<HeldNode>`: the tile with keyboard focus in the gallery
- `focus_row: usize`: the keyboard row in the tree
- `presenting: bool`
- `history`: the stage's history, the Kit's `History` of steps, for Back and Forward (see Milestone 8, Back and forward)
- the files asked for and not shown yet, grouped by the call that asked for them (`asked_files`), so the files of one call show together
- a generation per folder's scan, and the latest task of each scan and of the filter

Two views observe it: `ExplorerPanel` and `Stage`. The root view draws the window's title bar above them, from the state, and lays them out in the Kit's horizontal resizable split. The explorer starts 300 px wide with a 220 px minimum. Its panel is fixed: a window resize changes the stage's width and keeps the explorer's, until the stage would be narrower than its own 220 px minimum; then the explorer gives way. Whether the explorer is hidden is the root view's, beside the split's sizes, which it keeps while the split is not drawn.

The root view also owns an `Updater` entity (milestone 9), apart from `AppState`: the update's phase, its schedule, and its two settings, which the root view saves with the state. The bar reads its offer; the root view shows its alerts.

Rules for `current` and the view:

- Enter or a click on a file row sets it to that file, checked or not, and shows the file view.
- Checking a single file sets it to that file.
- When it is `None` and the gallery becomes non-empty, it becomes the first gallery file.
- Unchecking the current file moves it to the next gallery file, else the previous, else `None`.
- After any change the person makes to the checks (a checkbox, Select all, Clear): with two or more files checked the gallery shows; with one, the file view shows that file; with none, the stage is blank and `current` is `None`. The gallery's focus goes to the tile of `current` (or the checked file nearest it) when the gallery was not showing or the change moved `current`; otherwise it stays where it was.
- A click or Enter on a tile sets `current` to its file and shows the file view. Esc there, or the grid button, shows the gallery again while two or more files are checked, its focus on `current`'s tile (or the checked file nearest it).
- A rescan or a folder removed that leaves fewer than two checked files gives the gallery way to the file view. A focused tile whose file went, unchecked or gone from disk, gives its focus to the file now at its place in the gallery, as the tree's focus row does.
- Next and previous move within the gallery. When `current` is not in the gallery, next goes to the first gallery file after it in display order and previous to the last one before it. With an empty gallery they do nothing.
- Whenever something the person does brings the stage to show another file or the gallery, that is a step of the history; next and previous replace the step. See Milestone 8, Back and forward.

### Launch

- `strikebrain-viewer <folder or file>...` opens exactly the folders named, in that order, each taking its saved view if it was saved (compared after canonicalizing). The filter, the sort, Show ignored, the file on the stage, the stage's view and the top row come back with any saved folder that opens; folders never saved open fresh. A file named there stands for no folder: the folders open as they would without it, and the file then opens as one sent by "Open With" does (below).
- With no folder named it reopens the saved folders with their views; a saved folder that no longer exists is dropped. With none left, or no usable saved state, it shows the empty state.
- The window's bounds, the explorer's width and whether it was hidden are restored either way. A launch with nothing to open shows the explorer whatever was saved, since its Add Folder button is the empty state.
- Add Folder, one action, adds folders beside those open and never replaces them: ⌘O, the bar's folder button, File → Add Folder…, the empty state's button, a folder given by the system ("Open With", or dropped on the Dock icon; the bundle declares `public.folder` and `public.volume`, and it arrives as a `file://` URL), and every folder on the command line. The system picker allows several folders at once. Adding a folder shows the explorer if it is hidden, since the folder's row is what adding shows.
- A file opens too: one named on the command line, sent by "Open With", or dropped on the Dock icon or the window. A file an open folder's tree lists shows there, in the file view, unchecked, its row the focus row, with the folders above it open. A file no tree lists becomes a top-level row of its own, after the rows already there, and shows in the file view, its row the focus row; its folder is neither read nor watched. On macOS the system lets the app read a file it hands over, where reading the file's folder asks for access to Downloads, Desktop or Documents. A file inside a folder still being read waits for that scan: shown there if it lists the file, else a row of its own (the folder's ignore rules hide it). Files opened together (several on the command line, several sent by the system at once, several dropped) are each checked as well, so they show as the gallery beside any files checked before, with the last one asked for focused; they wait for one another and show at once, as one step of the history. Opening a file leaves the explorer hidden or shown as it was. The bundle declares, beside `public.folder` and always as an alternate viewer, so the app is offered and never made the default: text (`public.text`, and `public.data` for files with no extension, such as a `justfile`), the image formats the stage decodes, by their type identifiers, and by extension the source formats macOS has no text type for (`rs`, `ts`, `go` and the like). macOS does not offer an app for a file on a catch-all claim (`public.data`, or the `*` extension), so the list is explicit; a file of a type not listed still opens from the command line or dropped on the Dock icon. On Windows and Linux "Open With" passes the file as an argument, which the command line covers; on Linux the packages install a desktop entry that offers the app for folders, text, images, audio and video; the Windows installer adds a Start menu entry and registers no file types.
- A file is never in the tree twice, and that is the whole rule (see Milestone 6, Overlap). A folder holds what its tree on screen lists, nothing more: adding a folder already open, or one an open folder's tree lists, scans nothing; the tree opens to its row and makes it the focus row, scrolled into view, and keyboard focus stays in the pane that has it. A folder inside an open folder that its tree does not list (its ignore rules hide it, or it could not be read) is added as a folder of its own. One added inside a folder whose first scan runs waits for that scan, then is shown or added as above. Whenever a folder's scan lands, readable, it takes in every other open folder it lists, with its checks and open folders, and every file row it lists, the file keeping its check; it leaves the rest as they are. A first scan of a folder an open folder already lists is dropped.
- Each folder scans on its own and lands in its place among the folders, whichever scan lands first. A launch settles once every folder is on screen: at the saved top row, or at the first row, with focus there. A folder added while the app runs becomes the focus row, scrolled into view. A rescan, a folder taken in or a folder removed keeps the tree where it was: the row at the top stays there, to the pixel, and a focus row that was on screen stays on screen.
- The window's title is the stage's title (the file's name in the file view, "Gallery" while the gallery shows), or the application's name while the stage is blank. The bar does not show it; the system's window lists do (the Window menu, Mission Control, the Dock).
- A folder or a file dropped on the window opens as one dropped on the Dock icon does; nothing is dropped while presenting. Top-level folders can be reordered by dragging inside the explorer, and a folder dropped onto the explorer inserts at the highlighted drop line (drops elsewhere keep adding at the end); the order is saved with the folder list.
- `--version` and `--help` print and exit. A release build on Windows opens no console window, and carries the app's icon, which the window and the taskbar show, and its version details.
- The window opens with the Kit's `TitleBar::window_options()`: the system's title bar transparent with its title hidden, the traffic lights at the Kit's place, and the app handling the drag; the bounds, the display, the minimum size and the application id are set over those options. The window is never narrower than the two panes at their narrowest, nor shorter than 240 px. On Linux its application id is the bundle identifier, which a desktop entry is matched by.
- The menu bar: the app menu (About, Check for Updates…, Check Automatically with a check while on, Services, Hide, Hide Others, Show All, Quit; the two update items greyed in a window without an updater), File (Add Folder…, Reveal in Finder, Copy Path, Close Window), Edit (Undo, Redo, Cut, Copy, Paste, Select All, for the filter input and the code view; Select File, with a check while the file on the stage is selected, greyed where none is there to select), View (Hide Sidebar, or Show Sidebar while the explorer is hidden; Present; Show Ignored with a check; Refresh; macOS adds Enter Full Screen itself), Go (Back, Forward) and Window (Minimize, Zoom). Go's Back and Forward stay enabled where there is nowhere to go, and do nothing there: GPUI greys a menu item only when nothing on the focused path handles its action. Reveal in Finder and Copy Path act on the file on the stage while the stage holds focus, and on the focus row, file or folder, otherwise. Close Window quits, as the close button does. Present has its own unbound action, because a menu item shows its action's first key as a shortcut and `Present` is Space, which the menu would then take from the filter input. Add Folder is disabled while presenting, as ⌘O is ignored there.
- The updater starts with the saved settings, `check_updates` and `last_update_check`, and reads GitHub's latest release, or the feed `STRIKEBRAIN_VIEWER_UPDATE_FEED` names (see Milestone 9). Its first automatic check is 5 s after launch.

### Explorer panel

Top to bottom:

1. **The bar's part over the explorer**, 34 px, exactly as wide as the explorer (see Milestone 8, One bar): the traffic lights' room, the sidebar button, and at its right end Add Folder and More (…). More's menu holds Expand All, Collapse All, Show Ignored (checked while on), Refresh, Select All and Deselect All (disabled while nothing is selected); Show Ignored and Refresh show their keys, and the other four have none. It starts with Search… and Index Settings…, and an Appearance submenu follows the explorer's commands. Off macOS, where there is no menu bar, More ends with Check for Updates… and Check Automatically after a separator. With nothing open it leaves out the explorer's commands. While a folder's changes are not followed, a Refresh button in the warning colour stands left of Add Folder, labelled "Refresh", its tooltip giving the reason (see Copy). With nothing open the part holds only the sidebar button and More. Ghost icon buttons, 24 px, each with a tooltip that is also its accessible label, the warning Refresh's excepted.
2. **Filter input**, 32 px, with a search icon and a clear button, 8 px in from the pane's sides and from the bar's rule.
3. **Kind control** with All, Images, Audio, Video and Text. Below 244 px of inner width, the tabs use icons.
4. **Column header**, 28 px, sticky. `Name` always. `Size` when the tree is at least 300 px wide. `Type` when it is at least 420 px wide. Clicking a header sorts by it; clicking again flips direction.
5. **Tree**, one `uniform_list` over `rows`.
6. **Selection bar**, floating at the bottom of the tree when anything is selected: "N selected" and a clear button. It never moves rows; the list gains bottom padding while it shows.

Row, left to right. These started as brainstrike's measurements; the module comment of `row.rs` says where they differ.

- Height 28 px, with no rule between rows.
- 16 px checkbox first, in a rail at the left edge that does not indent.
- Indent 12 px per level. Brainstrike's 20 px left a name five levels down about 50 px of a 300 px tree.
- Chevron in a 20 px target, folders only. Files get a 20 px spacer.
- 4 px gap, 16 px icon, name at 14/16 px, truncated. A file's icon says its kind, quietly in the muted colour: a picture, Markdown, other text or code, or anything else (a known binary format), as the Images and Text kinds sort them.
- `Size` cell: monospace 12 px, tabular figures, one decimal, units B, KB, MB, GB.

Each folder is a top-level row, always, even when it is the only one: a folder row like any other (checkbox, chevron, icon, name, size), named by its last path component, open when added, at the left edge; its contents sit one 12 px step in. Its tooltip, also its accessible description, is its full path, which tells two folders of one name apart. While hovered, or focused with the focus ring showing, it shows a remove button in place of its size: a 24 px ghost icon button, muted like the chevrons, at the Size cell's right edge (at the row's right edge when the Size column is hidden), tooltip and accessible label "Remove from Sidebar", Finder's words. ⌘⌫ on a focused folder row does the same; keyboard focus moves to the row that takes its place.

A file opened on its own is a top-level row too, at the left edge like a folder's: its checkbox, a space where a chevron would be, then its kind's icon, its name and its size. Its tooltip, also its accessible description, is its full path. It shows the same remove button, and ⌘⌫ removes it too. A folder added later that lists its file takes it in: the row goes, and the file keeps its check in the folder.

Row behaviour:

- Clicking a checkbox toggles it.
- Clicking a chevron opens or closes the folder. Clicking the folder name, or pressing Enter on its row, lists its immediate contents on the stage.
- Clicking a file row shows it on the stage.
- The row for `current` has the accent background.
- Hover uses the sidebar's accent, faded.
- The keyboard focus ring appears only after a key press and clears on pointer down.
- An `Unreadable` folder shows a warning icon where its chevron would be.

States:

- Nothing open, no folder and no file row: one "Add Folder" button centred in the pane. The stage is blank. Removing the last top-level row, a folder's or a file's, comes back here.
- On macOS SMB shares, the viewer keeps directory listings in the local app cache. Reopening checks each directory's identity and change timestamps, rereads changed directories, and applies the current ignore rules. Refresh rebuilds every listing. On reopen, surviving paths show their last measured sizes. New files and folder totals with unknown children stay blank. A background pass reads current data-fork lengths in directory batches and corrects edits made while the viewer was closed, including edits that left directory timestamps unchanged. Refresh ignores the saved sizes.
- After 200 ms of scanning, the explorer names the folder, reports the number of entries found, then shows when it is reading file sizes. The title bar also shows indeterminate progress.
- During a slow first scan, the ordinary tree shows the root listing. Opening a directory reads its immediate children on demand. A file can be viewed or checked as soon as its row appears. Filtering and bulk commands operate on listed entries until the full index arrives. Whole-directory checkboxes become available with the full index. The handoff keeps open rows, individual file checks, the stage and focus by path.
- A restored view can use early listings for its open directories and individually checked files. A saved whole-folder selection, or adding a parent around an existing root, waits for the recursive scan so selection and overlap are resolved against the complete tree. Refresh keeps an existing tree available.
- No rows after filtering: "No matches" and a Clear filter button in the tree's place. A folder with no match hides like any other folder row.
- A folder that cannot be read: its row, with the warning icon where the chevron would be; its tooltip gives its path and, on a second line, the operating system's error message. It keeps the checks and open folders it had, saved as they were, and a scan that can read it again (Refresh, or the next launch) brings them back. A file row whose file is gone or cannot be read shows the same way, until Refresh finds it again.

Not built: column resizing, a column menu, type-ahead. Context menus and reordering folders, which version one left out, have been added since.

### Stage

Local Markdown links resolve relative to the document on screen. Files, folders, Markdown heading fragments and PDF pages share the stage’s Back and Forward history. Web and mail links use their system handlers.

The folder view shows immediate children in a gallery or virtualized list. The title bar shows the path from the open root, with each ancestor available for navigation. The gallery (next section) and the file view show checked files or an individually opened file. Which shows follows the rules for `current` above. While the gallery shows the file view rests: nothing is read for it, and a read in flight is dropped. Back in the file view, a file other than the one it last showed starts blank until its read lands, so the old file never shows meanwhile.

The stage's title is in the bar above it (see Milestone 8, One bar): the file's name in the file view, "Gallery" while the gallery shows, and nothing while the stage is blank, in the foreground colour, truncated. Left of Present, the bar shows an update ready to install (see Milestone 9).

- Images open fitted, with zoom and pan. The arrows that move between files keep a zoomed-in image's scale and the place in it, held inside the edges of an image of another shape; opening a file any other way starts it fitted.
- A PDF opens as a column of its pages, fitted to the stage's width (125% at most) and centred, 16 px apart. ⌘=, ⌘- and ⌘0 and the bar's buttons zoom from 10% to 800%, and the bar has the page's number ("Page 3 of 12"). Zooming keeps the middle of what was on screen; a resize or a refresh keeps its top, and so does opening another file and coming back, until the app quits.
- Audio opens a waveform player with seeking, looping and mute. The input limit is 256 MiB.
- Video opens a sampled preview with a timeline. The input limit is 4 GiB. The preview plays a supported soundtrack from containers up to 256 MiB, held in memory up to 32 × 1024 × 1024 interleaved samples and read from disk as it plays beyond that. The technical details distinguish silent clips from unavailable or oversized soundtracks. Video indexing keeps visual matches when soundtrack decoding fails. A soundtrack that could not be read is tried again on the next audio-enabled pass; one that cannot be decoded is not, until its file changes. Silent and oversized clips reuse their visual index until the file changes. The preview keeps frames across the timeline, dropping the picture that leaves the smallest gap when the frame or memory budget fills. If seeking misses large parts of an H.264 clip, the stage tries a fresh sequential read within the packet limit.
- Optional FFmpeg tools accept local file inputs. Metadata probes have a 2 s deadline and a 256 KiB output limit. A thumbnail request shares 4 s across its tools, larger requests up to 12 s. Short clips use one extraction process and longer clips use bounded seeks. Cancelling a request stops its active tool.
- Search opens across all folders with ⌘K or ⇧⌘F. Filename and full-text matches work without a model. File types are cached for the current tree and stored with indexed metadata. Full-text search uses SQLite unicode61 matching, including its treatment of case and diacritics. Excerpts and jumps use the matched token in the original UTF-8 text. In-file Find stays literal with optional case matching and preserves accents. An installed model adds semantic ranking. Find Similar accepts an example file and optional text refinement. See [Search file contents](../../../README.md#search-file-contents).
- `Markdown`: the Kit's `TextView`, scrollable, in a centred column 720 px wide at most.
- `Code`: the Kit's editor, read-only, with line numbers and `syntect` highlighting chosen by extension. Plain prose (`.txt`, `.text`, `.log`, and names with no extension such as `LICENSE`, but not `Makefile`, `Dockerfile` and the other build files highlighted by name, nor `CMakeLists.txt`) is soft-wrapped with no line numbers.
- `Unsupported`: the file's name and size, centred and muted.
- When `current` is in the gallery, a position such as "2 / 3" sits at the bottom centre, in a 32 px bar.
- While two or more files are checked, a grid button sits in that bar just left of the position (the position stays centred; it sits there alone when `current` is not checked): a 24 px ghost icon button, muted, tooltip and accessible label "Gallery". It shows the gallery, keyboard focus on the stage.
- A blank stage draws nothing.

The stage reads the first 8 KB on the background executor and asks `viewer_for`. Only regular files are opened: a symlink to a FIFO or a device is `Unsupported`. A picture GPUI cannot decode shows as `Unsupported`. Until a read lands the stage keeps what it showed.

Limits and caches:

- Text files over 10 MB are `Unsupported`. Milestone 3 measured the editor and kept 10 MB: see Risks.
- Markdown files over 256 KB open in the code view, as their source: the Markdown view's first frame grows with the square of the document's size (see Risks).
- Invalid UTF-8 is decoded lossily.
- A `.csv` or `.tsv` file shows as a read-only table (`stage/table.rs`, the Kit's `DataTable`), its first row the header, which stays in place; only the rows in view are drawn. `stage/table/cells.rs` picks tab, semicolon or comma, whichever the header and the first 200 rows agree on, and keeps the file's text with the offsets of its cells. Columns are as wide as the widest of their header and four longest cells, from 48 to 360 px, and a column that is at least nine tenths numbers aligns right. A line break inside a cell shows as a space, and ⌘C copies the selected cell whole. A file with an unclosed quote, one column, more than 1,000 columns, or rows that mostly disagree on their number of cells shows as text. The bar has the table's size and a Table | Text switch, which holds for every such file until the app quits.
- Decoded images live in a bounded least-recently-used cache holding 8 images and 512 MB of decoded pixels, every frame of an animation counted. An image's size is counted once it is decoded; making room evicts the images used longest ago, never the one on the stage, which stays whatever its size until it leaves. Evicted images release their GPU texture. The pictures of a Markdown document have a cache of their own, 256 MB, read as they come on screen.
- Pictures over 64 MB on disk, and GIFs or animated WebP pictures over 16 MB, are `Unsupported`: a picture is decoded whole, and every frame of an animation up front. One whose header gives more than 1 GiB of pixels is refused before they are read, and so is an animation whose frames pass that together; a thumbnail's limit is 512 MiB. An SVG that links to another file, or is compressed, is refused.
- HEIC and AVIF pictures decode with `heifer`, within the same limits, on the stage, in thumbnails and for search. It turns and mirrors a picture as its container says, so the EXIF orientation is left alone. A sequence shows its main picture, still.
- A camera RAW file shows the largest JPEG its camera stored in it, on the stage, in thumbnails and for search, and the bar says so (`NEF preview`). `stage/raw.rs` follows the file's own index to it (TIFF directories, Fujifilm's header, Canon's CR3 boxes), and searches the first 16 MB only where the index names none, as in Olympus files. It reads the index and the preview, never the whole file, so the 64 MB limit is on the preview. The camera's orientation is written into the JPEG handed on, unless the JPEG has its own. A file with no such preview is `Unsupported`.
- A PDF's pages are drawn by `hayro` in a second process, the app's own program started with `--draw-pdf-pages` (`pdf/helper.rs`), so a file that crashes the decoder, stalls it or fills its memory ends that process and not the app. `pdf/document.rs` starts it with a cleared environment and pipes for its input and output (`pdf/wire.rs`), hands it the file's bytes, and never a path, and asks for pages. It ends itself when a draw passes 10 s or its memory passes 1 GiB over the document's own size; the app waits 15 s at most, and ends it when the stage leaves the file. After such an end, the page that caused it says "Couldn't draw this page" over what is missing on screen, until the file is opened again, and the other pages are drawn by a new process.
- A PDF over 512 MB, or of more than 20,000 pages, is `Unsupported`; one that needs a password, or cannot be read, says "Password-protected" or "Damaged" under its name. A page is drawn in tiles of up to 2,048 px a side as they come on screen, at the display's scale, and the tiles drawn are kept within 256 MB and the links of the pages seen within 4 MB.
- A PDF's links to its own pages, to web and mail addresses and to local files work, up to 1,000 on a page, by the rules for Markdown links. Following one to a page joins the history as `#page=3`, which a Markdown link such as `[Terms](contract.pdf#page=3)` can name too, and Back returns to the place left. Scripts, forms, attachments and actions that start a program are ignored.
- The next and previous gallery images are preloaded through the same cache, when they are at most 8 MB on disk.
- Loaded text is kept in a least-recently-used cache capped at 32 MB.
- Every load carries the id it was started for. A result for a file that is no longer `current` or a neighbour is dropped.
- Both caches remember each file's size and modification time: after a refresh a changed file is read again and an unchanged one keeps its decoded pixels, its text and its scroll position.

### Gallery

The checked files, in gallery order, as a grid of tiles. Built in milestone 7.

- **Layout.** Columns fill the width: tiles at least 180 px wide, 4:3, 16 px apart and 16 px in from the pane's edges, in whole pixels (what is left stays at the right edge). Under each tile its name, 8 px below, on a 16 px line, truncated. A pane narrower than a tile still has one column.
- **Virtualized.** One GPUI `uniform_list` of rows of tiles, inside a `container_query` that hands it the pane's size before the rows are built: the columns, the tile size and the row height follow from the width, so the list builds only the rows on screen, whatever the number of files. Each frame asks the engine for the files from its first row's first tile on (`Explorer::gallery_from`).
- **A tile.** A picture is fitted inside the tile, 8 px in, scaled down and never up. A text, code or Markdown file shows its first lines as plain text, the monospace font at 9 px on 12 px lines, in the foreground colour, clipped to the tile at its last whole line, with no highlighting; tabs are four spaces. A file the file view cannot show (a binary file, one over the size limits, a picture that cannot be decoded) is its kind's icon, as in the tree, 32 px, muted. A tile shows nothing until its content is read: no spinner. The tile of `current` has the accent background and its name in the foreground colour; others are muted, a little darker on hover.
- **Loading.** Tiles are read on the background executor, nearest the viewport first: the rows drawn, then the row below, then the row above. At most four reads run at once: a read keeps its slot until it ends. A read for a tile that leaves those rows, or for any tile while the gallery is hidden, is told to stop, and stops before it reads a picture whole and before it decodes it; a decode already under way runs to its end, in its slot. A read follows the file view's checks (only regular files, opened without waiting, the engine's `viewer_for`, the size limits, checked again on the bytes read before any decode). JPEGs use scaled decoding when possible. Other raster images use the `image` crate. Pictures are scaled and oriented using EXIF. Animations keep their first frame. Audio uses waveform thumbnails and video uses a strip of sampled frames. An SVG is drawn by GPUI's renderer at its own size, or at the largest size inside the tile when its own is larger; a first drawing at a sixteenth of its size tells which. A text keeps its first 48 lines of at most 160 columns.
- **Cache.** A persistent 512 MiB disk cache shares media thumbnails across folders, checked files and search. The duration and frames of each video strip are published and evicted together. A damaged or incomplete strip is regenerated. Cleanup skips links and unknown files, matching only the cache's own keys and stale temporary files in the corresponding shard. The in-memory gallery cache has a budget of 128 MiB, apart from the file view's: each frame costs its pixels and text costs its bytes, plus the entry overhead. An evicted picture's GPU texture is released. Each entry keeps its file's stamp: after a rescan a tile shows what it has while its file is checked again, and is read again only if it changed. A thumbnail made for a smaller tile is read again; one made for a larger tile serves a smaller one.
- **Focus.** The stage holds keyboard focus and declares the `Gallery` key context while the gallery shows. The focused tile is kept by node, as the tree's focus row is, and is always a checked file; it shows the focus ring, 3 px outside the tile, after a key press (a tile key, Tab or shift-Tab into the stage, Esc back from the file view or out of a presentation), until a pointer press, as the tree's does. The gallery keeps the focused tile on screen whenever it moves, and when it comes back from the file view or a presentation.
- **Resizing.** The tiles fill the width, so a resize changes their height, and the list keeps its scroll in pixels. When the tiles' size or the columns change, the scroll moves so the focused tile, if it was on screen, stands where it stood; otherwise the first tile on screen keeps its place, the same share of its row above the top.
- **Opening.** A click on a tile, or Enter on the focused tile, opens its file in the file view, with keyboard focus on the stage.

### Presentation

- Starts from the file view with Space or Enter when the stage shows a file, and from the gallery with Space, at its focused tile (which becomes `current`).
- Sets `presenting`, hides the bar, the explorer and the position indicator, and makes the window fullscreen if it is not already.
- Leaving restores the bar and the explorer as they were, hidden or shown, and the view the presentation started from, and exits fullscreen only if presenting entered it. Back in the gallery, its focus is on the file presented last, scrolled into view.
- Movement stops at the first and last gallery file. It does not wrap.

Milestone 4 settled the rest:

- The presentation is the same stage entity, laid out alone: its file, caches, loaded text and scroll positions carry across both ways. The root view owns the split's sizes, so the explorer comes back at the width it had (narrowed only if the window has become too narrow for it and the stage's minimum beside it). `current` is unchanged by leaving, and by entering from the file view; entering from the gallery makes it the focused tile's file.
- An image is presented on black in both appearances, as a photo viewer does, using the whole window, scaled down to fit and never enlarged; a PDF is presented on black too, a whole page at a time, which ↑, ↓, Page Up and Page Down turn; Markdown and code keep the stage surface and look as on the stage. In the split the stage keeps its surface for images too. Nothing else is drawn: no bar, explorer, divider or position, except the file's checkbox once X has selected or deselected it, until another file shows. The pointer stays visible.
- A file outside the gallery is presented alone when the gallery is empty; with a gallery, → and ← go to the nearest gallery file as on the stage.
- Keys the Presentation column leaves blank (Enter, ⌘F, ⌘O, Tab, ⌘[, ⌘], ⌃⌘S) do nothing while presenting: they are bound to `NoAction` there. ⌘O is ignored rather than leaving first, so a stray key never ends a presentation. Go's Back and Forward and the mouse's back and forward buttons do nothing either. ⌘Q quits.
- Leaving fullscreen through the window (the green button or the system gesture) keeps presenting, windowed; Esc then leaves without touching fullscreen. A fullscreen the person makes again meanwhile is theirs: Esc leaves it as it is.
- A refresh that removes the presented file moves to the nearest gallery file, as on the stage. If nothing is left to show, the presentation ends as if Esc were pressed.
- The window may be resized while presenting; the stage follows it, and the explorer comes back at its width, as after any resize (see State).

### Keys

Bindings are GPUI actions bound per key context: `Explorer`, `Filter`, `Gallery`, `Stage` (the file view), `Presentation`.

| Key | Explorer | Gallery | Stage | Presentation |
| --- | --- | --- | --- | --- |
| ↑ ↓ | Preview the previous or next row | Focus the tile a row up or down, stopping at the last tile of a shorter row | Browse folder images or scroll text | Browse folder images or scroll text |
| → | Open folder, then first child | Next tile, onto the next row from a row's end | Next file | Next file |
| ← | Close folder, then parent | Previous tile, onto the row above from a row's start | Previous file | Previous file |
| Space | Toggle checkbox | Present from the focused tile | Play or pause audio or video, otherwise present | Next file |
| Enter | Open the focused file or folder | Open the focused tile | Play or pause audio or video, otherwise present | |
| X | | | Select or deselect the file | Select or deselect the file |
| T | | | Show a CSV or TSV file as a table or as text | The same |
| Esc | Clear the filter | Focus the explorer; nothing while it is hidden | Back to the gallery with two or more files checked; otherwise focus the explorer, or nothing while it is hidden | Leave |
| Home, End | Jump | First tile, last tile | Jump within text | Jump within text |
| Page Up, Page Down | Jump | Move focus by a screen of rows | Jump within text | Jump within text |
| ⌘F | Focus the filter | Focus the filter, showing the explorer | Find in text, a table or Markdown, otherwise focus the filter | |
| ⌘K or ⇧⌘F | Search | Search | Search | |
| ⌘O | Add folders | Add folders | Add folders | |
| ⌘⌫ | Remove the focused top-level row, a folder or a file | | | |
| ⌘[ ⌘] | Back, Forward | Back, Forward | Back, Forward | |
| ⌃⌘S | Hide the explorer | Hide or show the explorer | Hide or show the explorer | |
| ⌘R | Refresh | Refresh | Refresh | Refresh |
| ⇧⌘. | Show or hide ignored files | The same | The same | The same |
| ⇧⌘R | Reveal the focus row in Finder | Reveal the file | Reveal the file | Reveal the file |
| ⌥⌘C | Copy the focus row's path | Copy the file's path | Copy the file's path | Copy the file's path |
| ⌃⌘F | Fullscreen, or back | The same | The same | The same |
| ⌘W, ⌘Q | Quit | Quit | Quit | Quit |
| Tab | Next pane | Next pane | Next pane | |

In the filter input, Esc clears a non-empty query and otherwise moves focus to the tree. Tab order is filter, tree, stage; while the explorer is hidden, Tab and shift-Tab stay on the stage. Hiding the explorer while it holds keyboard focus moves focus to the stage. ⌘[, ⌘] and ⌃⌘S work in the filter input and the code view too: the Kit's text input binds ⌘[ and ⌘] to Outdent and Indent, but passes them on when it is one line or read-only, as both are. The mouse's back and forward buttons go back and forward anywhere over the window.

⌘ is the Mac's; on Windows and Linux the same keys take Ctrl, fullscreen is F11, Back and Forward are Alt+← and Alt+→, and the sidebar is Ctrl+B. ⌘M (Minimize), ⌘H (Hide) and ⌥⌘H (Hide Others) are bound on macOS only, where they are the convention.

Differences from brainstrike: Enter and file clicks show the file on the stage instead of opening a tab; checking a file also shows it; the first arrow press moves focus immediately; Page Up, Page Down, ⌘F, ⌘O, ⌘⌫, ⌘[, ⌘] and ⌃⌘S are new.

### Theme

Brainstrike's tokens, applied through the Kit's theme system, following the system appearance. Light / dark:

- background `hsl(30 25% 99%)` / `hsl(30 8% 9%)`
- primary `hsl(215 55% 45%)` / `hsl(215 50% 58%)`
- muted `hsl(30 15% 94%)` / `hsl(30 5% 18%)`
- accent `hsl(30 12% 90%)` / `hsl(30 5% 22%)`
- border `hsl(30 10% 90%)` / `hsl(30 5% 20%)`
- info, used for folder icons, `hsl(215 50% 38%)` / `hsl(215 45% 74%)`

Checked and mixed checkboxes use primary with a white check or dash. Unchecked boxes use the background with a primary border. A primary button ("Add Folder") carries white text at 4.5:1 or more: dark mode's primary is too light for that (3.7:1), so dark buttons take light mode's blue, `hsl(215 55% 45%)`, darker on hover and press.

### Accessibility

The tree and its rows carry AccessKit roles, labels and checked state. The gallery is a grid (accessible name "Gallery") of rows of grid cells, each labelled with its file's name, selected when it is `current`, with its row and column; the grid gives its row and column counts as last laid out; a picture tile holds an image of the same name, a text tile's text is the value of a label. The tree's accessible name is the folder's name with one folder open (the file's, with one file opened on its own and nothing else), the application's name otherwise. The bar's buttons are labelled with their tooltips; the stage's title is a label; More's items are menu items, Show Ignored marked checked while on. The update button's accessible name is its text, Restart to Update or Install Update; the version, its tooltip, is its accessible description. Tests and agents find rows, tiles and buttons by the same labels a screen reader uses. Every icon button has a label.

### Copy

Only these strings appear in the interface. No taglines, no helper text.

- **The explorer:** "Filter" as the input placeholder; "All", "Images", "Audio", "Video", "Text"; "Name", "Size", "Type"; "N selected", and "Clear" as its clear button's tooltip and label; "Add Folder" on the empty state's button; "Remove from Sidebar" as a top-level row's remove button's tooltip and label; a top-level row's full path as its tooltip, with the operating system's error message on a second line when it could not be read.
- **The bar:** "Hide Sidebar" or "Show Sidebar", "Add Folder", "More", "Back", "Forward" and "Present" as tooltips and labels; the warning Refresh, labelled "Refresh", with the tooltip "Refresh. Changes on disk are not followed: " and the error; More's items "Expand All", "Collapse All", "Show Ignored", "Refresh", "Select All" and "Deselect All", Show Ignored and Refresh with their keys, and off macOS "Check for Updates…" and "Check Automatically"; the stage's title: the file's name, or "Gallery"; the update button, "Restart to Update" or "Install Update", with the tooltip "Version <v>".
- **The stage:** a file's name and size where it cannot be shown; its place, such as "2 / 3"; "Gallery" as the grid button's tooltip and label and the grid's accessible name; file names under the gallery's tiles.
- **The window's title:** the stage's title, or the application's name while the stage is blank.
- **The menu bar:** the app menu ("About Strikebrain Viewer", "Check for Updates…", "Check Automatically", "Services", "Hide Strikebrain Viewer", "Hide Others", "Show All", "Quit Strikebrain Viewer"), File ("Add Folder…", "Reveal in Finder", which is "Show in File Manager" off macOS, "Copy Path", "Close Window"), Edit ("Undo", "Redo", "Cut", "Copy", "Paste", "Select All", "Select File"), View ("Hide Sidebar" or "Show Sidebar", "Present", "Show Ignored", "Refresh"), Go ("Back", "Forward") and Window ("Minimize", "Zoom"); the About alert ("Strikebrain Viewer", "Version N", "OK").
- **The updater's alerts:** "Strikebrain Viewer is up to date" with "Version <v>"; "Couldn't check for updates" and "Couldn't install the update", each with its reason; "OK". A reason is the updater's own error text, or what a tool or the system said.
- What `--help` prints, and operating system error messages.

## Milestones 6 and 7: several folders and the gallery

Asked for on 2026-11-23, after the first run of the finished app: the window had no way to add or change folders as brainstrike does, and several checked files should show together as a gallery until one is opened. Where this section and an earlier one disagree, this section wins; each milestone rewrites the earlier sections it changes, so the document describes one app.

### Milestone 6: several folders

The explorer holds any number of folders, as brainstrike's workspace does.

- **Tree.** Each folder is a top-level row, always, even when it is the only one. Folders keep the order they were added in; sorting applies inside each. A folder's row is a folder row like any other (checkbox, chevron, icon, name, size), named by the folder's last path component, open when added. Its tooltip, also its accessible description, is its full path, which tells two folders of one name apart.
- **Engine.** One `Tree` still: ids stay depth-first pre-order and a subtree stays one contiguous range, so selection, filter, sort and rows keep their shape. A scan still reads one folder; the facade joins the scanned folders into the one tree. Adding, removing or rescanning one folder scans only that folder and carries checks, open folders, `current` and the top row across by absolute path. Live refresh rescans only the folder a change is in.
- **Adding.** One action, Add Folder: a toolbar button left of Show ignored, ⌘O, File → Add Folder…, the button of the empty state, a folder dropped on the Dock icon or sent by "Open With", and every folder named on the command line. The system picker allows several folders at once. Adding never replaces what is open.
- **Overlap.** A file is never in the tree twice, and nothing more: a folder holds what its tree lists. Adding a folder that is already open, or one an open folder's tree lists, opens the tree to its row and focuses it. Adding a folder that lies inside an open folder but is hidden by that folder's ignore rules (Show ignored off) adds it as its own top-level folder, since it is not in the tree; if Show ignored is later turned on and the outer folder now shows it, the separate folder is taken in as any contained folder is. Adding a folder that contains open folders removes only those its own scan shows, carrying their checks and open folders; an open folder its ignore rules hide stays as its own top-level folder.
- **Removing.** A folder's row shows a remove button at its right edge while hovered or focused, over the Size cell, with the tooltip "Remove Folder"; ⌘⌫ on a focused folder row does the same. Removing takes the folder's checks with it. Removing the last folder shows the empty state.
- **Filter.** A folder with no match hides like any other folder row.
- **Launch.** With folder arguments, exactly those folders open, taking the saved view of each one that was saved; a file argument opens its folder and shows the file. With none, the saved folders reopen; one that no longer exists is dropped.
- **Saved state.** The state file holds a list of folders, each with its own checks and open folders.
- **Window title.** The folder's name with one folder open, the application's name otherwise.
- **Copy.** "Open Folder" becomes "Add Folder" everywhere; "Remove Folder" is the one new tooltip.
- **Budgets** hold for the joined tree. New: adding a folder of about 6,000 files to a tree of 1,000,000 entries shows its rows within 100 ms of the scan landing.

Milestone 6 is built (2026-11-23). As built, where the build settled what this section left open or had to differ:

- **One joined tree.** The engine keeps one `Tree` whose root is no folder: each scanned folder's columns are copied in after the last, ids shifted, so pre-order ids and contiguous subtrees hold and nothing outside the tree changed shape (see Engine). A folder change rebuilds the joined tree and carries the view across with an id map: folders that stay move whole by their offset, the rescanned or taken-in folder merges by name. Measured (release, M4 Max): adding 6,000 files to 1,000,000 entries takes 7.9 ms with the folders closed and 12.0 ms with 1,000,000 rows open and every file checked; rescanning or removing that folder beside them 7.8 ms (bench group `folders`, after the review's fixes; 7.7 ms before them). The other budgets hold as before: a filter keystroke on 1 M names 2.1 to 4.6 ms, checking or clearing 1 M files 17 µs, expanding or collapsing 1 M rows 1.6 ms, scanning and showing 6,000 files (now through the join) 8.4 ms, and the 1,650,231-entry reference corpus with ignored files shown 1.85 s.
- **The top row stays.** The tree view hands the state a probe of the row at the top of its scroll. After a folder is rescanned, taken in or removed, the tree moves its scroll by as many rows as that row moved, mapped by path, keeping the sub-row offset, so rows that appear or go above it do not move what is shown; a focus row that was on screen is brought back only if its place below the top row changed. A launch settles at the saved top row or the first row; a folder added while the app runs is the focus row, scrolled into view.
- **Sizes per folder.** A folder's sizes are its own and shared with its scan, so a folder added late shows its Size cells blank only until its own sizes are read; the other folders keep theirs, and a Size sort is redone as each folder's arrive. A rescan of a folder whose sizes are on screen reads them before it swaps, as before.
- **A folder that cannot be read** shows as one unreadable row (Explorer panel, States), where the one-folder app showed the message in the tree area; the message is its tooltip's second line and in its accessible description. It holds nothing, so a folder open inside it stays a folder of its own until a rescan can read it and takes it in. Its view is kept as it was and saved so; Refresh, or a later launch, brings it back once the folder can be read, and a folder named on the command line while it is away keeps its saved view (a missing path resolves as far as it exists, so it matches the canonical path it was saved under). One never read saves as open. A rescan that makes it readable shows its rows before its sizes are read. The file on the stage, if it was in that folder, moves to the nearest checked file as for any file that goes.
- **"Focused"** for the remove button means the focus row with its ring showing, after a key press; the focus row alone, which a click also sets, does not show it. A folder's row never shows it at launch.
- **Inside or around.** As Overlap says, decided by what a scan lists, never by path alone: the engine's `add_folder` and `replace_folder` take in exactly the top-level folders the new scan lists as folders, and the app removes those from its list. A folder asked for inside one whose first scan runs is remembered and settled when that scan lands. The sort is kept in the state too, so removing the last folder does not reset it.
- **Saved state** is a list of folders (version 2 then, version 3 since December 24, 2026), each with its canonical path, open folders (its own row as `""`) and checks relative to it; the file on the stage and the top row by their paths on disk. Folders named on the command line replace the saved list when the app next saves; a saved folder not named is not kept.
- **Live refresh** runs one watcher per folder; a change rescans only its folder, judged against that folder's part of the tree.
- **A `Tree::from_paths` fixture** shown with `Launch::Tree` keeps its own top-level entries as rows, with no folder rows: it is a test fixture, never what the app opens.

### Milestone 7: the gallery

The gallery is a grid of checked files. A folder listing and a file preview each occupy the same stage.

- **Which shows.** Any change to the checked files shows the gallery when two or more are checked, the one file when one is, and a blank stage when none is. A click on a file row or Enter on it opens that file in the file view, checked or not, as before.
- **Tiles**, in gallery order. An image tile is the image fitted inside the tile, and a PDF's is its first page. A text, code or Markdown tile is the top of the file as plain text in the monospace font at 9 px, clipped to the tile, with no highlighting. A file the stage cannot show is its kind's icon. Under each tile, the file's name on one line, truncated. The tile of `current` has the accent background; the focused tile has the focus ring.
- **Layout.** Columns fill the width: tiles at least 180 px wide, 4:3, 16 px apart and 16 px in from the pane's edges. The grid draws only the rows of tiles on screen.
- **Loading.** Thumbnails and text heads load on the background executor, nearest the viewport first; work for a tile scrolled away is dropped. A thumbnail is decoded no larger than the tile at the display's scale and held in a cache with a byte budget; the file view's full-size cache is separate. A tile shows nothing until its content is ready: no spinner.
- **Opening.** A click on a tile, or Enter on the focused tile, opens that file in the file view. ← and → then move through the gallery as before.
- **Going back.** In the file view, Esc returns to the gallery when two or more files are checked, focused on the tile of the file that was showing and scrolled so it is on screen; otherwise Esc focuses the explorer as before. A grid button left of the position counter does the same, with the tooltip "Gallery".
- **Presentation.** Space presents from either view: from the gallery it starts at the focused tile. Esc leaves to the view it started from.
- **Saved state.** Which view shows is saved and restored with `current`.

Keys in the gallery, a new `Gallery` key context:

| Key | Gallery |
| --- | --- |
| ← → ↑ ↓ | Move focus by one tile |
| Home, End | First tile, last tile |
| Page Up, Page Down | Move focus by a screen of rows |
| Enter | Open the focused tile |
| Space | Present from the focused tile |
| Esc | Focus the explorer |
| ⌘F, ⌘O, Tab | As on the stage |

Budgets: with 100,000 files checked the gallery draws its first frame within 16 ms of the stage being asked, and a scroll frame stays within the display's frame time; thumbnails never hold more than their byte budget.

Milestone 7 is built (2026-11-23); the sections above describe it (State, Stage, Gallery, Presentation, Keys, Accessibility, Copy, saved state, Budgets). As built, where the build settled what this section left open or had to differ:

- **The grid** is GPUI's `uniform_list` of rows of tiles inside GPUI's `container_query`, which hands it the pane's size during layout, so the columns are known before any row is built. The Kit's `GridLayout` is a dashboard grid that lays out every item, and its `VirtualList` needs the item sizes up front; neither fits. A frame asks the engine for one screen of files from the first row on: 2.5 µs from the middle of a million checked files under the name sort, 65 ns under another (bench `other`). Measured (release, M4 Max, a 1000 x 700 window, 100,000 checked files in memory): Select all to the gallery's first frame 5.6 ms, the tree's redraw included; back from the file view 3.6 ms; a scroll frame 0.28 to 0.33 ms median and 0.39 ms at most, at the top and the end, and 0.31 ms flinging 400 px a frame (`timing_the_gallery_over_a_hundred_thousand_checked_files`; measured again after the review's fixes, unchanged). Only the rows on screen are built (`a_hundred_thousand_checked_files_build_only_the_rows_on_screen`).
- **Where the view lives.** The view and the focused tile are the state's (`state/gallery.rs`), so the rules, rescans (the focused tile is carried by path like the focus row), the presentation and the saved state see them; the gallery's view (`stage/gallery.rs`) keeps only its layout, scroll, focus ring and cache, and redraws only when the gallery's content, `current`, the focused tile or its own state changes, not on every key in the tree.
- **Thumbnails** need the `image` crate as a runtime dependency (GPUI's loader decodes at full size and keeps the result; a GPUI image is built from `image::Frame`s). They are decoded for the tile at the display's scale exactly; one made for a larger tile serves a smaller one, so shrinking the pane reads nothing and growing it reads the tiles on screen again. Their cache holds 128 MB: a 6K display's stage covered in tiles holds some 80 MB at its scale. At 128 MB of text heads it holds some 30,000 entries, so the stage's least-recently-used map keeps its keys in order of use as well: making room is a lookup, not a pass over every entry.
- **Four reads at once, really.** The first build dropped a read's task when its tile left the rows around the screen, but a read already decoding ran on in the background with its slot freed, so a fling could run as many full-size decodes as the background executor has threads (the review's finding). A read now keeps its slot until it ends and is told to stop instead. Measured on real threads, outside the app (the same read: the whole file in one buffer, the `image` crate's decode, a thumbnail; forty-eight grainy 30 MB, 6000 x 4000 JPEGs; release, M4 Max): one at a time peaked at 137 MB of resident memory, about 250 ms a photo; four at a time at 537 MB; sixteen at a time, what the first build could reach, at 2.1 GB. The app itself could not be measured flinging: in the run tried, the screen was locked and the window drew no frames, so no tile was read.
- **The file view rests** while the gallery shows, so a gallery's first frame never waits on the file view's read of `current` and its neighbours.
- **Arrow keys** move in reading order: → from a row's last tile goes to the next row's first, ← back; ↓ from a tile with nothing under it in a shorter last row goes to the last tile. Page Up and Page Down move by the whole rows that fit.
- **After a check changes**, the gallery's focus follows `current` only when the change moved `current` or the gallery was not showing, so checking a file in the tree shows its tile, scrolled into view, while unchecking some other file leaves the focus where it was. (The first build always followed `current`, which threw the focus off screen when an unrelated file was unchecked; the review's finding.)
- **After the review** (2026-11-23), besides the above: a resize keeps the view (see Resizing); Tab into the gallery and leaving a presentation by key show the ring; a focused file that goes gives its focus to the file now at its place; a text tile's text is a label's value, so it reaches assistive technology; the grid gives its row and column counts; a picture is checked against its limit on the bytes read before it is decoded; an SVG is no longer drawn at twice its own size first to learn its proportions; presenting from the gallery brings the file's row into view in the tree. Not changed: an animated WebP's first frame is laid on the file's own background colour where GPUI's loader makes it transparent, and the list builds its first row three times a frame (it measures it twice), which also keeps that row's tiles from being evicted; both are small and left as they are.
- **No files checked** clears `current`, as the rule says, even when it was a file opened from the tree: unchecking the last checked file always leaves a blank stage.
- **Tests that changed with the rules:** where a test checked several files and went on in the file view, it now opens the first tile first (`stage::open_checked`, a presentation test, the flick probe); Esc from the code view with two files checked now returns to the gallery before a second Esc reaches the explorer; the test of unchecking the current file reads `current` while three files show as a gallery.

## Milestone 8: the window

Asked for on 2026-11-26, after running release 0.1.1: the window had two bars on top, the system's title bar and the explorer's toolbar, where current Mac apps have one; the explorer could not be hidden; nothing went back to what the stage showed before; and opening one picture added its whole folder, which on macOS asks for access to Downloads, Desktop or Documents before the picture shows. Sean chose on 2026-11-26: the bar laid out over the two panes, files opened on their own kept for the session only, a history of what the stage showed, and the Kit's bar on every platform. Where this section and an earlier one disagree, this section wins; the build rewrites the earlier sections it changes, as milestones 6 and 7 did.

### One bar

- **The window** opens with the Kit's `TitleBar::window_options()`: the system's title bar transparent with its title hidden, the traffic lights at the Kit's position, and the app handling the drag. The bounds, display, minimum size and application id are set over those options, as now.
- **The bar** is the Kit's `TitleBar`, 34 px, across the top of the window above both panes. It replaces the explorer's toolbar, which goes: the explorer starts at the filter. The bar has the panes' background, flat (its style replaces the Kit's gradient), and a 1 px rule in the border colour below.
- **Over the explorer**, the part of the bar as wide as the explorer: the traffic lights' space (the Kit's 80 px on macOS), the sidebar button, and at its right end Add Folder and More (…). More opens a menu: Expand All, Collapse All, Show Ignored (checked while on), Refresh, Select All, and Deselect All (disabled while nothing is selected), each showing its key. While a folder's changes are not followed, a Refresh button in the warning colour stands left of Add Folder, with the tooltip it has now. The scan's indeterminate bar runs along this part's bottom edge. A 1 px rule in the border colour ends this part, in line with the split's divider.
- **Over the stage**: Back and Forward, the stage's title, and Present at the right end. The title is the name of the file in the file view, "Gallery" while the gallery shows, and nothing while the stage is blank; it is in the foreground colour, truncated. Present starts a presentation as Space does, and is disabled while the stage is blank.
- **Buttons** are the Kit's ghost icon buttons, 24 px, each with a tooltip and an accessible label, as the toolbar's were.
- **Moving the window.** Dragging the bar where nothing is drawn moves the window; a double-click there does what the system setting says (zoom or minimize on macOS, maximize on Linux). The buttons never start a drag.
- **The window's title** is the stage's title, or the application's name while the stage is blank, in place of the folder's name. The bar does not show it; the system's window lists do (the Window menu, Mission Control, the Dock).
- **Full screen.** The traffic lights' space closes up, and the sidebar button moves to 12 px from the edge.
- **Presenting** draws no bar, as it draws no explorer.
- **Windows and Linux.** On Windows the Kit's bar draws minimize, maximize and close at its right end, in the theme's colours, marked as the system's caption buttons. Linux keeps the decorations the system gives the window: where the system draws a title bar, the bar sits under it with no buttons of its own; where the app decorates the window, the Kit's bar draws minimize, maximize and close, as on Windows.

### Hiding the explorer

- The explorer is the window's sidebar. The sidebar button (the Kit's `SidebarToggleButton`, tooltip "Hide Sidebar" or "Show Sidebar"), View → Hide Sidebar or Show Sidebar, ⌃⌘S on macOS, and Ctrl+B on Windows and Linux hide and show it.
- Hidden, its panel of the split is not drawn (`visible(false)`) and the stage takes the width. The split keeps the explorer's width, so it comes back as wide as it was.
- The explorer's panel is fixed (`fixed()`): resizing the window changes the stage's width and keeps the explorer's, as Finder and Notes do. This replaces the split keeping its proportions on a resize.
- Hidden, the bar holds the traffic lights' space, the sidebar button, Back, Forward, the title and Present. Add Folder, More, the warning Refresh and the scan's bar hide with the explorer; their keys still work.
- **Focus.** Hiding the explorer while it holds keyboard focus moves focus to the stage. While it is hidden, Tab and shift-Tab skip it, ⌘F shows it and focuses the filter, and Esc in the file view or the gallery, where it would focus the explorer, does nothing.
- **Adding a folder** shows the explorer, since the folder's row is what adding shows. Opening a file leaves the explorer as it is: the file shows on the stage.
- **Saved** as `explorer_hidden` in the state file, beside `explorer_width`. A launch with nothing to open shows the explorer whatever was saved, since its Add Folder button is the empty state.
- **Presenting** hides the explorer as before; leaving brings it back as it was, hidden or shown.
- Not animated.

### Back and forward

- The state keeps the stage's history in the Kit's `History` (`gpui_kit::component::history::History`, at its default limit of 1,000 steps). A step is a file, by its path on disk, or the gallery.
- **A new step** is added whenever something the person does brings the stage to show another file or the gallery: a file row clicked or Enter on it, a tile opened, the gallery shown again (Esc or the grid button), a change to the checks that changes the view, a file opened from outside the app. A new step drops the steps ahead of it, as in a browser.
- **The step is replaced, not added,** when the person moves with ← and → through the checked files, on the stage or presenting, as Photos does, and when a change the person did not make (a rescan, a folder removed) moves `current`.
- **A blank stage** is not a step. Back from it shows the step last shown, when that step can be shown.
- **Back and Forward** show the nearest step that way that can be shown, passing over a file no longer in the tree and the gallery while fewer than two files are checked. A file shows in the file view, checked or not; the gallery shows with `current`'s tile focused. Neither adds a step, and the tree's focus row stays where it is.
- **Controls.** Back and Forward in the bar, disabled when no step that can be shown lies that way. ⌘[ and ⌘] on macOS, and Alt+← and Alt+→ on Windows and Linux, in every key context but the presentation's. The mouse's back and forward buttons anywhere over the window. A Go menu, between View and Window, with Back and Forward. The Kit's text input binds ⌘[ and ⌘] to Outdent and Indent, but passes them on when it is one line or read-only, as the filter and the code view are, so they go back and forward there too.
- Kept for the session only; not saved.

### Opening a file on its own

- **A file that no open folder's tree lists**, opened from outside the app (Open With, the Dock icon, a drop on the window, the command line), becomes a top-level row of its own, after the rows already there, and shows in the file view; its row is the focus row. Its folder is neither read nor watched. On macOS the system lets the app read a file it hands over; reading its folder, or watching the file, is what asks for access.
- **Several such files opened together** are each a row, checked, and show as the gallery beside any files checked before, the last one focused, as files opened together do now.
- **A file an open folder's tree lists** shows there, as now: unchecked, its row the focus row, with the folders above it open.
- **A folder added later** that lists a file row's file takes it in, as it takes in an open folder it lists: the row goes, and the file keeps its check in the folder.
- **The row** sits at the left edge like a folder's: its checkbox, a space where a chevron would be, then its kind's icon, its name and its size. Its tooltip, also its accessible description, is its full path. Hovered, or focused with the ring showing, it shows the remove button over its size, as a folder's row does; ⌘⌫ removes it too. Both remove buttons, the folder's and the file's, are now labelled "Remove from Sidebar", Finder's words.
- **Not followed on disk.** The app does not watch the file: on macOS, watching even one file with FSEvents asks for access to its folder, found by hand on 2026-11-26 (see Risks). Refresh reads it again, as it reads a folder, and so does opening it again (Open With after editing it elsewhere): its size and the stage, and, once it is deleted or moved away, an unreadable row until it is found again. Opening a file a folder lists reads nothing again: the folder is followed. A file row never turns Refresh the warning colour.
- **Not saved.** File rows last until the app quits; the state file keeps folders alone. The file on the stage is saved as `current` like any other, and dropped at launch when no folder lists it.
- **The command line.** A file named there opens as one sent by Open With: the folders open as they would without it (those named, or else the saved ones), and the file shows where a folder lists it, or as its own row. This replaces a file on the command line standing for its folder.
- **Engine.** Scanning a file gives a tree of one node, the file, with its size; a joined tree's top-level entries may be files. A file's subtree is its own id, so selection, filter, sort and rows need no change: a top-level file is filtered like any file, and top-level entries keep their order. Rescans, removal and taking in work by top-level entry, as they do for folders. Engine coverage stays at or above 90%.

### For development

- **Commands are actions.** Every command in the bar, the More menu, the menu bar and the keys is one GPUI action, handled at the root view, so a button, a menu item and a key run the same code, and a test or an agent dispatches it by name. New: `ExpandAll`, `CollapseAll`, `SelectAllFiles`, `DeselectAll`, `ToggleSidebar`, `GoBack`, `GoForward`. Add Folder, Show Ignored, Refresh and Present keep the actions they have.
- **Tests** click the bar's buttons and never press and drag on the bar: the test platform does not implement moving a window.
- **Shots.** `just shot` draws the bar in every state it renders, and adds the explorer hidden and a file opened on its own. The system draws the traffic lights, so the shots show their space empty.
- **Files.** The bar is its own module, `crates/viewer/src/title_bar.rs`; the history is the state's, `state/history.rs`. `explorer_panel/toolbar.rs` goes; its commands and the scan's bar move to the bar.

Copy: "Back", "Forward", "Present", "Hide Sidebar", "Show Sidebar" and "More" as tooltips and labels; "Gallery" as the stage's title and the window's; the More menu's "Expand All", "Collapse All", "Show Ignored", "Refresh", "Select All" and "Deselect All"; the Go menu's "Go", "Back" and "Forward"; View's "Hide Sidebar" and "Show Sidebar". "Remove Folder" becomes "Remove from Sidebar". The toolbar's tooltips go with it.

Keys, to join the Keys table when built:

| Key | Explorer | Gallery | Stage | Presentation |
| --- | --- | --- | --- | --- |
| ⌘[ ⌘] | Back, Forward | Back, Forward | Back, Forward | |
| ⌃⌘S | Hide or show the sidebar | The same | The same | |

On Windows and Linux: Alt+←, Alt+→ and Ctrl+B.

Milestone 8 is built (2026-11-26); the sections above describe it (Purpose, Repository layout, Engine, State, Launch, Explorer panel, Stage, Presentation, Keys, Accessibility, Copy, Testing, Milestones, saved state, Risks). The check by hand in Downloads was done on 2026-11-26 (see "A file row is not watched" below). As built, where the build settled what this section left open or had to differ:

- **Hiding by leaving the layout.** A hidden explorer is left out of the layout below the bar, not drawn as a panel with `visible(false)`: the stage is laid out alone, as the presentation lays it out, because gpui-base 0.10.0 still draws the stage panel's resize handle beside a hidden first panel (`resizable/panel.rs:396`). The split's sizes live in the root view's own `ResizableState`, which keeps the explorer's width while the split is not drawn.
- **The sidebar button** is a Kit `Button` with the panel icons (`PanelLeftClose`, and `PanelLeftOpen` while hidden), since `SidebarToggleButton` takes no tooltip.
- **A fixed explorer gives way.** A window resize changes the stage's width and keeps the explorer's, until the stage would be narrower than its 220 px minimum; then the explorer gives way, and it does not grow back when the window widens again. It is fitted only while the split is drawn: hidden, or while presenting, it keeps its width until it shows again, and is fitted then.
- **Hidden with nothing open.** The explorer can be hidden while no folder is open, which hides the empty state's Add Folder button; ⌘O, File → Add Folder… and a folder dropped on the window still add a folder, and adding shows the explorer. Only a folder asked for shows it: a launch's folders, and a folder reopened once a folder around it lands, do not. A launch with nothing to open shows it whatever was saved.
- **The rule that continues the divider** is the stage part's left border: the split draws its divider as the stage panel's first pixel, so a right border on the explorer part sat a pixel to its left. No rule is drawn while the explorer is hidden. The bar draws flat in the panes' background, with the Kit's 1 px rule below it.
- **A press anywhere on the bar** clears the tree's focus ring, as a press in the explorer does ("clears on pointer down"): the bar holds the explorer's commands, as its toolbar did. The bar's buttons take no keyboard focus, so focus stays where it was.
- **The history holds only what the stage showed** this session. Files opened together, at launch or while running, settle together as one step, the last one asked for focused: the files of each call wait until a tree lists every one that is still to show (`asked_files`, grouped per call), so the stage never shows them one by one. A launch does not record a saved file or gallery that a file asked for replaces; a saved gallery that shows is the first step. ← and → replace the step; a rescan, a removal or a launch settling that moves `current` replaces it; a folder added while running that brings its saved checks to a blank stage records the file it shows in place of the step last shown, or as the first step.
- **More's keys.** Only Show Ignored (⇧⌘.) and Refresh (⌘R) show a key in More's menu: Expand All, Collapse All, Select All and Deselect All have no key, as before, so the menu shows none for them.
- **Go's Back and Forward stay enabled at the ends**, where they do nothing: GPUI greys a menu item only when nothing handles its action. The bar's Back and Forward are disabled there.
- **Files asked for** are grouped per call. Each shows where a tree lists it, or as a row of its own once read. A file asked for while the folder holding it is first scanned waits for that scan; one that folder's ignore rules hide becomes a row of its own. A file row is read again whenever the file is asked for again.
- **A file row is not watched.** The check by hand on 2026-11-26 opened a picture in Downloads in the bundled app (signed ad hoc, after `tccutil reset SystemPolicyDownloadsFolder ai.brainstrike.viewer`). Resolving it, scanning it and the stage's read of it all finished within 3 ms, and nothing was asked. Watching it, alone and not recursively (`notify` 9's FSEvents backend), blocked: macOS showed its request for Downloads 9 ms after the watch started. So `follow` starts no watcher for a file row, as Risks planned; Refresh reads it again, and so does opening it again, which a person tries after editing it elsewhere. A file row has no watcher to fail, so it never turns Refresh the warning colour. Checked by hand again with the bundle built from that change, after another reset, in two runs: the picture opened as a row of its own, and macOS's privacy log (`/usr/bin/log show --info --debug --predicate 'subsystem == "com.apple.TCC"'`) held no request for Downloads from the app and no prompt.
- **The filter** sits 8 px under the bar's rule, as far as from the pane's sides; under the toolbar it sat 2 px below.
- **Tests** run commands by dispatching their actions from the public `viewer::keys` (`dispatch` in `tests/ui/main.rs`) rather than clicking inside the More menu; the menu's own tests in `tests/ui/bar.rs` click its items. `tests/ui/main.rs` also gained `open_app_with_session`, a window over a `Session` (a saved view, a state store, the explorer hidden). `tests/ui/toolbar.rs` went; its selection bar tests are in `tests/ui/checks.rs`.

## Milestone 9: updates

Asked for on 2026-11-26, before release 0.1.2: a way to learn of and install a new version with the least friction, in the canonical way. Sean chose on 2026-11-26: the update ships in 0.1.2, so every later version reaches people on it; the app downloads an update by itself and installs it on one click; automatic checks can be turned off. It follows GPUI Kit's guide, Auto Update (https://gpui-kit.com/docs/auto-update.md, read on 2026-11-26): the app checks, downloads, verifies and offers; whatever owns the installation installs. GPUI Kit has no updater of its own. Research, with sources, chose this over Sparkle, Velopack and `cargo-packager-updater`: each would add a framework or replace the installers, and none updates all three platforms' current packages. Where this section and an earlier one disagree, this section wins; the build rewrites the earlier sections it changes.

### Checking

- **The feed** is GitHub's latest release of `seandearnaley/strikebrain-viewer`: one unauthenticated request to `https://api.github.com/repos/seandearnaley/strikebrain-viewer/releases/latest`, with GitHub's JSON media type and API version, and the user agent `strikebrain-viewer/<version>`. Nothing about the person or their files is sent. The reply names each file of the release with its size and a `sha256` digest GitHub computed. Pre-releases and drafts are never the latest, so they are never offered.
- **Newer** means the release's tag (`v<version>`) parses as a version (`semver`) greater than the running one. Anything else, a lower or equal version, a tag that does not parse, is not an update.
- **When.** About 5 seconds after launch, so it does not compete with the first scans, then once a day by the calendar while the app runs; a launch within a day of the last check that found the app up to date, saved with the app's state, does not check (see As built). **Check for Updates…** checks at once, whatever the time.
- **Errors.** An automatic check that fails (offline, refused, rate-limited, a reply that does not parse) says nothing and tries again a day after it. A check never blocks the interface: the request and everything after it run on the background executor.
- **Check Automatically**, on by default, turns the automatic checks off and on; saved with the app's state as `check_updates`. **Check for Updates…** works either way.

### Which file, and who installs it

Each installation keeps its owner, as the guide's table says:

| Installed as | The update |
| --- | --- |
| macOS, the signed `.app` | `Strikebrain-Viewer-<v>-macos-arm64.dmg`. The new app replaces the whole bundle; on **Restart to Update** the app relaunches as the new version. |
| macOS, where the bundle cannot be replaced (running from the disk image or translocated, or its folder not writable) | The same DMG, verified, opened in Finder: **Install Update**. |
| Windows, through the installer (the uninstaller, `unins000.exe`, sits beside the app) | `Strikebrain-Viewer-<v>-windows-x64-setup.exe`, run silently on **Restart to Update**; the app quits and the installer, which owns the files, the shortcuts and the uninstall record, relaunches it. A per-user install asks for no administrator. |
| Windows, from the `.zip` | The release page opens: **Install Update**. |
| Linux, from the `.deb` (the app is `/usr/bin/strikebrain-viewer`) | `strikebrain-viewer_<v>_amd64.deb`, verified, opened with the desktop's software installer: **Install Update**. The package manager stays the owner. |
| Linux, from the `.tar.gz` | The release page opens: **Install Update**. |
| A build not signed by the release (a development build, a bundle made by `just bundle` without `CODESIGN_IDENTITY`) | Never installs over itself: the release page opens. |

### Downloading and verifying

- **Staging.** The file downloads on the background executor into the platform's cache folder for the app (`directories`), `updates/<version>/`, away from the installation; older versions' files there are removed. The download stops at the size the release gives and is hashed as it streams; a size or digest that differs from the release's discards it. Nothing partly downloaded is ever opened or run.
- **macOS.** The DMG is attached read-only and hidden (`hdiutil attach -readonly -nobrowse`). Its app must pass `codesign --verify --deep --strict`, be accepted by Gatekeeper (`spctl --assess --type execute`) and carry the same Team ID and bundle identifier as the running app; it is copied (`ditto`) into a staging folder on the installed app's volume and the image detached. **Restart to Update** moves the installed app aside, moves the new one into its place, removes the old one, and relaunches through GPUI's `App::restart`; if a move fails, the old app is moved back and the DMG opens instead, with an alert that says why.
- **Windows.** The installer must carry a valid Authenticode signature from the same publisher as the running app (read with PowerShell's `Get-AuthenticodeSignature`, as GPUI's own restart uses PowerShell). **Restart to Update** starts it with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART` and quits, so none of its files is in use; the installer installs and relaunches the app (a `[Run]` entry for silent installs, added to `bundle/windows.iss`).
- **Linux.** The `.deb` is checked against the digest only: GitHub's HTTPS and digest are its authenticity.
- **Authenticity** rests on what the release already has: HTTPS to GitHub, GitHub's own digest of each file, and on macOS and Windows the Developer ID and Authenticode signatures, checked against the running app's. No second signing key. Verifying the release's build attestation in the app is left out: `sigstore-rs` does not verify attestations yet.

### What shows

- **The phases** are the guide's, kept by an updater entity apart from the app's state: idle, checking, downloading, verifying, ready (with the version and how it installs) and failed (with the reason, shown only to a manual check).
- **The title bar** shows nothing while an automatic check runs. It names a check asked for, a download and its verification while they run. When an update is ready (downloaded and verified, or, where the release page opens, found), one button appears at the right end of the bar's part over the stage, left of Present: **Restart to Update**, or **Install Update** where another program installs; the Kit's primary button, small; its tooltip gives the version, "Version <v>", and its accessible name is its text. No bar shows while presenting, so neither does the button; it stays until used or the app quits.
- **Check for Updates…** and **Check Automatically** are in the app menu on macOS, after About. Windows and Linux have no menu bar, so there they are the last items of the bar's More menu, after a separator.
- **A manual check** answers in the system's alert when there is nothing to install: "Strikebrain Viewer is up to date" with "Version <v>", or "Couldn't check for updates" with the system's message; OK. When an update is found, the button appears once it is ready.

### For development

- The feed's address is the updater's to hold: tests serve a feed and files from a local HTTP server, and `STRIKEBRAIN_VIEWER_UPDATE_FEED=<url>` points a run at another feed, for the check by hand. Tests never reach GitHub.
- New crates, each because nothing in the graph covers it for the app: `ureq` 3 (HTTP, with its `platform-verifier` feature so certificates come from the system's store and no root bundle is vendored), `semver` 1, `sha2`. GPUI's `HttpClient` trait has only a null client on desktop.
- Copy: "Check for Updates…", "Check Automatically", "Restart to Update", "Install Update", "Version <v>", "Strikebrain Viewer is up to date", "Couldn't check for updates", "OK".
- **Checked by hand before 0.1.2 ships.** Install the signed 0.1.2 from the release workflow's dry run, point it at a local feed that offers the same DMG as a newer version, and watch it download, verify, swap and relaunch.

Milestone 9 is built (2026-11-26), with the final review's fixes; the sections above describe it (Stack, Repository layout, State, Launch, Explorer panel, Stage, Accessibility, Copy, Testing, Milestones, Risks). It was checked by hand on 2026-11-26 (see "The check by hand" below). As built, where the build settled what this section left open or had to differ:

- **Checking.** The updater looks every hour on GPUI's timer, the first look 5 s after launch: a day-long timer would stretch over the nights a laptop sleeps. A look checks when both the saved last check that found the app up to date and the last attempt, kept in memory, are a day old or more by the calendar, which GPUI's scheduler clock keeps across sleep; a time after now, as a clock set back leaves it, counts as old. A check that finds the app up to date is saved as the last check. One that finds an update clears it: the app is no longer known to be up to date, so an update not used is offered again 5 s into the next launch. One that fails leaves it. A failed check, download or install waits a day from its attempt, then two, four and seven while it keeps failing; `updates/retry.json` keeps the count across launches, and a check that succeeds clears it. A check asked for runs whatever the count. While an update is ready no check runs, until it is used or the app quits. A manual check asked for while a check runs is answered by that run, once however often it was asked; while an update is ready it says nothing, as the button stands. These replace "every 24 hours" and "tries again at the next check".
- **The feed.** A draft, a release GitHub flags as a pre-release, a tag with a pre-release part (`v1.0.0-rc.1`) and a tag with build metadata (`+…`) are refused: the check fails. An asset without a `sha256:` digest of 64 hex digits is dropped, never offered. The tag may omit its `v`.
- **The network.** `ureq`, blocking, on the background executor. Every request starts at an address `download::allowed` passes: `https`, or plain `http` to this machine alone (`localhost`, `127.0.0.1`, `[::1]`), for tests and the check by hand. One that starts at `https` stays on it through every redirect, up to ureq's ten (its request-level `https_only`). A request to this machine skips the proxy; any other takes one from the environment variables (`HTTPS_PROXY` and the like) only, never the system's proxy settings. Each step (resolving, connecting with the TLS handshake, each read, each write) has 30 s, and so does the feed's whole request, whose reply ureq caps at 10 MB; a file's download has no limit on the whole. A 4xx or 5xx reply is an error.
- **The cache.** `updates/<version>/` under the platform's cache folder: `~/Library/Caches/ai.brainstrike.viewer` on macOS, `$XDG_CACHE_HOME/viewer` (or `~/.cache/viewer`) on Linux, `%LOCALAPPDATA%\brainstrike\viewer\cache` on Windows. A file downloads as `<name>.part`, renamed once its size and digest are the release's. Staging a version removes the other entries named as a version, older versions' files, and leaves the rest: the Linux folder's name is generic. Every file is hashed again as the update's button is pressed: it may have sat there for days.
- **macOS.** `Owner::detect` finds only a bundle, as the app opens; each check that finds an update asks the system again (`macos::owner`, on the background executor). The bundle is the release's only when `codesign --display` reports a Team ID, and can be replaced only when it is not translocated and a folder can be made beside it (a probe, removed at once). The disk image is attached read-only, hidden and not opened (`hdiutil attach -readonly -nobrowse -noautoopen`) at a mount point of its own, and always detached. Its one app must pass `codesign --verify --deep --strict --test-requirement` with the requirement `anchor apple generic and identifier "<the running app's>" and certificate leaf[subject.OU] = "<its Team ID>"`, which codesign evaluates itself (its exit 3 is properly signed, not this app), and `spctl --assess --type execute`. Its own version, `CFBundleShortVersionString` read by `plutil -extract … xml1` (the `raw` format came with macOS 12), must be the release's: a re-uploaded older build cannot downgrade the app. `ditto` copies it into `.Strikebrain Viewer.update/` beside the installed app, made afresh, and the copy passes codesign, spctl and the version check again. Restart to Update checks the copy's signature and version once more, then swaps with two renames: the installed app into the staging folder as `old.app`, the copy into its place; the staging folder goes, the old app with it. If the copy cannot move in, the old app moves back; if that fails too (`Stranded`), nothing is at the installed path, and the reason names where the old app is. GPUI's `set_restart_path` and `restart` relaunch the bundle, through `open`. A failed install says why in an alert, and the disk image, hashed again, opens in Finder in its place; an image no longer the release's is removed and the release page opens. Where the bundle cannot be replaced, Install Update opens the image, hashed again, or the release page with an alert.
- **Windows.** The publisher is the signing certificate's subject, compared exactly, not its thumbprint: Azure Artifact Signing issues a new certificate every day, valid for 72 hours, each with the subject of the identity it validated. Windows PowerShell, by its full path, with no profile, no window and no `PSModulePath`, reads it with `Get-AuthenticodeSignature`, whose status must be `Valid`; the file reaches the script in an environment variable, and the subject comes back as UTF-8 bytes. A `PSModulePath` inherited from PowerShell 7, the shell of GitHub's runner and of a `pwsh` terminal, lists its own modules first, and Windows PowerShell then finds a `Microsoft.PowerShell.Security` it cannot load; without the variable, Windows PowerShell builds its own default (`about_PSModulePath`). The milestone's first Windows CI run found it. An unsigned running app, a development build, is updated from the release page. Restart to Update hashes the installer again and starts it off the UI thread, where starting a process can run the window's messages, with `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART`, then quits. The `[Run]` entry for a silent install is `Flags: nowait runasoriginaluser skipifnotsilent`, beside the interactive entry's `skipifsilent`, rather than the plan's `Check: WizardSilent`: the same behaviour, by the documented flag. A failed install says why in an alert, and the release page opens.
- **Linux.** An installation from the `.deb` is found by its path, `/usr/bin/strikebrain-viewer`. Its `.deb` is offered as soon as it downloads, the digest its only check, and is hashed again at the click, then opened with GPUI's `open_with_system`, which runs `xdg-open`: what opens is the desktop's default for a `.deb`, a software installer, an archive manager or nothing, and GPUI only logs a failure to start `xdg-open` and never reads its exit status. A `.deb` no longer the release's is removed; an alert says why, and the release page opens.
- **An install that fails** after the update's button is pressed is never silent: the alert "Couldn't install the update" gives the reason, and the release page opens, or the file to install from. It answers a manual check asked for meanwhile too. The next attempt waits as after any failure. The string is the one this milestone added beyond its Copy, approved by Sean on 2026-11-26.
- **The release page** opens only at an address `download::allowed` passes, `https` or plain `http` to this machine: a feed's page anywhere else never opens, and Install Update says so in that alert.
- **The bar and More.** The update button's accessible name is its text; the version is its tooltip and accessible description. With nothing open, More leaves out the explorer's commands, which would act on nothing; it hides with the explorer, and the Command Palette still reaches the update commands then.
- **Development builds** are installed by the release page: on macOS a bare executable, or a bundle without a Team ID; on Windows an unsigned executable; on Linux anything but `/usr/bin/strikebrain-viewer`. They never install over themselves.
- **Saved state.** `check_updates` and `last_update_check` (seconds since the Unix epoch of the last check that found the app up to date). A window without an updater saves them as they were.
- **The check by hand** cannot offer the dry run's own disk image as a newer version, as this section planned: the staged app's version must be the release's. The app it updates is a build of this source marked older, signed with the Developer ID; AGENTS.md has the steps. Done on 2026-11-26 with the dry run of `4b92998`. The trial app, marked 0.1.1, checked the local feed 5 s after launch, then downloaded 0.1.2 and staged it beside itself. With one byte added to the staged copy's `AppIcon.icns`, Restart to Update showed "Couldn't install the update" with codesign's reason ("a sealed resource is missing or invalid"), opened the disk image and left the installed app as it was. Check for Updates… then staged a fresh copy, and Restart to Update swapped it in and relaunched the app: About said 0.1.2, and `/Applications` held no `.Strikebrain Viewer.update`. macOS's privacy log held no request for a folder and no prompt. Its only entries for the app were the input-monitoring checks every launch makes, which the M8 check's trace shows too, before the updater, and the screen captures of the tool that drove the check.
- **The release workflow** checks the Windows packages as an update installs them: Setup runs silently and only Setup is waited for (`Start-Process -Wait` would wait for the app it relaunches too), then every running `strikebrain-viewer` must be the installed one, `%LOCALAPPDATA%\Programs\Strikebrain Viewer\strikebrain-viewer.exe`.

## Left out on purpose

From update frameworks (milestone 9): Sparkle and WinSparkle, Velopack, delta updates, release channels, verifying build attestations in the app; Homebrew, winget and an apt repository are later channels that need no code in the app.

From current Mac apps: an animated sidebar, a toolbar the person arranges, a history kept across launches, and files opened on their own kept across launches. On Linux, the app drawing its own frame where the system draws one.

From brainstrike: the tokens column and token indexing; the "This thread" column, thread presets and checkout header; attach to thread, export and split into parts; workspace tabs and the editor; the selection settings popover and selection cap; view filter presets, chips, glob lists and regex mode; lazy folder loading and its spinners; the 10,000-entry listing cap; the expand-all confirmation.

From a typical image viewer: editing of any kind, and developing a camera RAW file.

From a PDF reader: searching, selecting or copying a PDF's text, its outline, filling forms, notes, signatures, and asking for a password.

## Testing

Three tiers.

1. **Engine.** Plain `#[test]` and `proptest` in `explorer`. Property tests compare each fast path with a brute-force version: check state against a recursive count, rows against a naive recursive walk, filter visibility against a per-node check, sort against a full comparison sort. Scan tests use `tempfile`.
2. **UI integration.** `#[gpui_kit::test]` in `crates/viewer/tests/ui/`: `main.rs` holds the shared helpers and one module per area (rows, checks, filter, header, keyboard, bar, commands, sidebar, history, files, folders, launch, stage, gallery, presentation, refresh, watch, persist, menus, updates, races, timing probes and others). Each opens a headless window on the real root view over a `Tree::from_paths` fixture or a temporary folder, drives it with clicks, key presses and actions dispatched by name from `viewer::keys` (the helper `dispatch`; only the More menu's own tests click its items), and asserts on labels, values, focus and model state. Tests click the bar's buttons and never press and drag on the bar: the test platform does not implement moving a window. `crates/viewer/tests/shots.rs` (`just shot`) renders key states to PNG, among them the bar in each state it shows, the explorer hidden, a file opened on its own and an update ready (`update-ready-*`); the system draws the traffic lights, so the shots show their room empty. The updater's tests serve the feed and the files from a server on `127.0.0.1` in the test, download into a temporary folder and move the calendar on GPUI's clock: nothing reaches GitHub or the network.
3. **Benchmarks.** `criterion` in `explorer/benches`, over a synthetic million-node tree and a real scan.

Behaviour tests ported from brainstrike's suite, by name:

- a mixed folder completes on click
- a fully checked folder clears on click
- clicking a folder row shows its contents; its chevron controls only sidebar expansion
- Space toggles the checkbox
- select all under a filter selects only matches
- unchecking a folder under a filter clears hidden files too
- folders sort before files in both directions
- `file2` sorts before `file10`

New behaviour tests:

- checking a file shows it on the stage
- unchecking the current file moves the stage to its neighbour
- the filter finds a file inside a closed folder and shows its ancestors open
- every include term must match
- Space on the stage enters the presentation and Esc restores the split

Commands: `cargo nextest run` for tests, `bacon` for watch mode, `cargo clippy --workspace --all-targets`, `cargo deny check`.

## Budgets

Targets, not measurements. Milestone 1 ends when the benchmarks meet them or explain why not. Reference corpus: the brainstrike checkout, 5,962 tracked files and 1,650,231 entries on disk.

| Operation | Scale | Budget |
| --- | --- | --- |
| Open a folder, tree on screen | 6,000 files | 100 ms |
| Add a folder beside others, its rows on screen once its scan lands | 6,000 files added to 1 M entries | 100 ms (measured 7.9 ms; milestone 6) |
| Open a folder with ignored files shown | 1.65 M entries | 3 s, window responsive throughout |
| Filter keystroke to updated rows | 1 M names | 16 ms |
| Check or clear a folder | 1 M files | 1 ms |
| Expand or collapse, rows rebuilt | 1 M visible rows | 16 ms |
| Scroll | any | every frame at display rate |
| Show the gallery, first frame | 100,000 checked files | 16 ms (measured 5.6 ms from Select all, tree included; 3.6 ms back from the file view; milestone 7) |
| Scroll the gallery | 100,000 checked files | the display's frame time (measured 0.28 to 0.33 ms median, 0.39 ms at most, at the top and the end; milestone 7) |
| Thumbnails held | any | 128 MB, never more (milestone 7) |

## Milestones

Each ends with something that runs and tests that hold it. Each gets its own implementation plan, written when the one before it is done.

| | Scope | Done when |
| --- | --- | --- |
| M0 Skeleton | Toolchain pin, workspace, lints, dev profile, `AGENTS.md`, Kit agent skills, a window with two resizable panes, a one-hour trial of GPUI's `hot-reload` feature. | The window opens, one headless UI test passes, and cold and warm build times are recorded in `AGENTS.md`. |
| M1 Engine | Tree, scan, selection, filter, sort, rows, facade, `content`. | Property tests pass and benchmarks meet the budgets. |
| M2 Explorer panel | Rows, checkboxes, chevrons, keyboard, filter input, kind control, toolbar, sortable header, selection bar, theme, accessibility roles. | The ported behaviour tests pass and 1.65 M rows scroll at display rate. |
| M3 Stage | Image, Markdown and code viewers, left and right, caches, preloading. | Flicking through 1,000 mixed files stays under a fixed memory ceiling recorded in the test. Done: the ceiling is 64 MB of growth over 989 steps; measured 5 to 6 MB (`tests/ui/flick.rs`). |
| M4 Presentation | Fullscreen, keys, leave. | Entering and leaving keeps the current file and the window's prior fullscreen state. Done: `tests/ui/presentation.rs`. |
| M5 Finish | Saved state, live refresh, a packaged `.app`. | Quitting and reopening returns the same view. Done: `tests/ui/persist.rs` saves a real folder's view as the app runs and quits, launches a second app over the same state file, and compares every piece. |
| M6 Several folders | Folders as top-level rows of one joined tree; Add Folder and Remove Folder; per-folder scans, sizes, live refresh and saved views. | Several folders come back in order, each with its own view, and adding 6,000 files to a 1 M-entry tree meets its budget. Done: `tests/ui/persist.rs` (`several_folders_come_back_in_order_each_with_its_own_view`), `tests/ui/folders.rs`, `tests/ui/launch.rs`; bench group `folders`, 7.9 ms. |
| M7 Gallery | A grid of the checked files in front of the stage. | Which view shows follows the checks; tiles open, Esc and the grid button go back; the grid builds only the rows on screen at 100,000 files within budget. Done: `tests/ui/gallery.rs`, `tests/ui/persist.rs` (`the_stage_comes_back_in_the_view_it_showed`), the probe `timing_the_gallery_over_a_hundred_thousand_checked_files`. |
| M8 Window | One title bar holding the panes' commands, a sidebar that hides, back and forward, a file opened on its own. | The bar, the sidebar, the history and file rows pass their tests on all three platforms' CI; a picture opened from Downloads in the bundled app shows with no request for access, tried by hand on a Mac. Done: `tests/ui/bar.rs`, `tests/ui/commands.rs`, `tests/ui/sidebar.rs`, `tests/ui/history.rs`, `tests/ui/files.rs` (`a_file_row_opened_again_is_read_again`), `tests/ui/watch.rs` (`a_file_opened_on_its_own_is_not_followed_and_refresh_reads_it_again`), `tests/ui/persist.rs` (`a_file_alone_reopens_the_saved_folders_and_shows_the_file`); Linux and Windows build and test in CI; checked by hand on 2026-11-26 (above). |
| M9 Updates | Checking GitHub's latest release, downloading and verifying the platform's file, installing through its owner, one button in the bar, Check for Updates… and Check Automatically. | The feed, the file choice, the download and verification, and the macOS swap pass their tests on all three platforms' CI; a build signed with the Developer ID and marked older updates itself through a local feed to the release workflow's dry-run disk image and relaunches, tried by hand on a Mac. Done: `tests/ui/updates.rs`; the unit tests of `update` and its modules `feed`, `install`, `download`, `macos`, `windows` and `linux`; the release workflow's check that a silent Windows install relaunches the installed app; checked by hand on 2026-11-26 (above). |

Milestone 0 detail:

- The Kit's agent skills install with `npx skills add longbridge/gpui-kit`. That downloads third-party agent instructions into the repo, so Sean runs it or approves it at the time.

Milestone 5 detail:

- State is a JSON file in the platform config directory: root path, expanded paths, selected paths, query, kind, sort, first visible row, split width, window bounds. Paths are stored relative to the root. (Milestone 6 made it a list of folders: see As built.)
- Live refresh uses a recursive `notify` watcher with a 150 ms debounce. Any batch of events triggers a full background rescan and a tree swap that carries state across by path.

As built:

- **File.** `~/Library/Application Support/ai.brainstrike.viewer/state.json` on macOS (`directories`' config folder for the bundle identifier). `STRIKEBRAIN_VIEWER_STATE=<file>` points a run elsewhere. The main fields (version 3; `persist/format.rs` has them all): `version` (3), `folders` (in the order added, each `root`, absolute and canonical, `expanded` and `selected` (`folders` and `files`), paths relative to the folder, `""` the folder itself), `show_ignored`, `current` and `first_visible_row` (paths on disk), `view` (`file`, `gallery`, `folder` or `folder_file`), `query`, `kind`, `sort` (`key`, `direction`), `explorer_width`, `explorer_hidden`, `window` (`state` windowed, maximized or fullscreen; `x`, `y` the frame's top-left corner relative to its display and `width`, `height` the content's size, title bar excluded, which is what a window opens with; the display's UUID). Files opened on their own are never saved: they last until the app quits. The file on the stage is saved as `current` like any other, and dropped at launch when no folder lists it. Two copies of the app that run together share the file: a save keeps what another copy changed since, taking each part from the copy that changed it. A missing, unreadable, malformed or other-version file is ignored and the app starts fresh; the next save keeps it as `state.json.bak`, in place of one kept earlier, and writes a new one. Unusable values (a relative root or path, a non-positive size) are dropped.
- **Checks, compactly.** A folder whose every file is checked is one entry under its top-level folder's `folders` (the top-level folder itself is `""`); other checked files are listed under `files`. Select all saves as one entry per top-level folder. Restoring a folder entry checks every file in it at that time, including files added since. A rescan does the same, so a session and a relaunch agree: a folder whose every file is checked (each top-level folder, after Select all) keeps every file checked when files appear in it, by Refresh or live refresh; a file added to a partly checked folder comes in unchecked. Measured (release, M4 Max): 100,000 checked files with no folder fully checked save as 3.96 MB in 22 ms on the background executor (names 12 ms, encoding 5 ms, writing 5 ms) and read back in 4 ms; all 100,000 checked save as 402 bytes. The UI thread copies two bit sets, under a microsecond at this size.
- **First visible row** is stored by its path on disk, not index, so it survives files added above it. Restoring puts that row at the top of the tree and gives it keyboard focus. Under a Size sort it waits for sizes, which reorder the rows.
- **When it saves.** Half a second after a change, at most once per half second (a change while a save waits rides along), and when the app quits. Closing the window quits, so that save runs with the window still there. A save copies the state on the UI thread and names, encodes and writes it on the background executor; saves land in the order they were taken, an unchanged state is not written again, and the file is written to a temporary name, synced to disk and renamed over the old one; a write that fails removes the temporary file. Scrolling alone does not schedule a save; the next save or the quit records it.
- **Nothing on screen to save.** Refresh or Show ignored before a folder's first scan lands scan it again with its saved view still waiting, and that view is what is saved meanwhile; a folder added and still scanning saves as open, as it will show. Since milestone 6, a saved folder that no longer exists at launch is dropped, and folders named on the command line are exactly the folders saved next. A folder that vanishes while open (moved, deleted, unmounted) shows as an unreadable row and keeps its open folders and checks as the ones saved; Refresh once it is back restores them.
- **Restoring** happens in steps: the filter and Show ignored apply before any scan, so the first trees are already right; the sort applies to the first tree; each folder's open folders and checks apply when that folder's first scan lands; `current`, the stage's view and the top row once every folder is on screen. The gallery comes back only while two or more files are checked, focused on `current`'s tile. Window bounds go to the window when it opens, moved and shrunk onto the saved display's visible area, or the primary display's when that display is gone. A fullscreen the presentation made is saved as the window it came from. The explorer's width is fitted to the window: at least 220 px, leaving the stage at least 220 px. A hidden explorer comes back hidden, with the stage focused, unless the launch has nothing to open. A disk change during a first scan does not lose the saved top row: the rescan that follows puts it at the top.
- **Live refresh.** Each folder has its own watcher (`notify`'s FSEvents backend; creations, removals and modifications, no reads), on its own thread, feeding a channel; a change rescans only its folder (milestone 6). A file opened on its own has no watcher (milestone 8): watching it asks macOS for access to its folder. Refresh reads it again. A GPUI task waits for a change, gathers more for 150 ms on GPUI's timer (up to 2 s in a folder that keeps changing, and 150 ms again after 4 s of quiet), then asks `explorer::changes_matter`, off the UI thread, whether a new scan would show any of them: a path the tree lists matters; otherwise the first part of the path the tree lacks matters only if it still exists and the scan's own walker, with the same ignore rules, would list it. Changes inside `.git`, to `.DS_Store`, under ignored folders such as `target/` and `node_modules/`, and to the app's own state file and its temporary name never rescan. Measured: 400 files written under an ignored `target/` and a log ignored at the top, over a second, caused no rescan; one new file in `src/` caused exactly one. Changes that arrive during a folder's first scan wait for its tree and are judged against it. A change while a folder's scan runs asks for one more scan of it when it lands, never more. A watcher error, or a watcher that lost track with no path to name, rescans its folder once. A watcher is dropped with its folder or the state. One that cannot start (the folder is missing, a watch limit) leaves the folder unfollowed and turns Refresh the warning colour, its tooltip giving the reason; Refresh starts it again. A rescan that finds the file on the stage unchanged (size and modification time) neither reads nor rebuilds its view, so its scroll, selection and keyboard focus stay; a changed file is read again, and focus leaves the view only when the file or its viewer changes. Local Markdown links open in the viewer. Web and mail links open through their system handlers.
- **Bundle.** `just bundle` builds the release profile (thin LTO, one codegen unit, debug info stripped, symbol names kept, panics unwind) and assembles `target/release/bundle/osx/Strikebrain Viewer.app` by hand, as the Kit's packaging guide does: the Info.plist template in `crates/viewer/bundle` with the version from Cargo, the icon from the brand pack (`brand/Strikebrain-Production-Pack`: an `Assets.car` compiled from an Icon Composer icon, named by `CFBundleIconName`, and an `.icns`), and an ad-hoc signature. Measured on 2026-11-23: binary 26.1 MB (21.4 MB with symbol names stripped as well), bundle 25 MB; launching the bundled binary to its first on-screen window, 0.67 s the first time after a build and 0.20 s after.

## Functions Sean writes

Each is set up with its signature, doc comment and failing tests. Sean writes the body.

| Function | File | Milestone |
| --- | --- | --- |
| `Selection::check` | `crates/explorer/src/selection.rs` | M1 |
| `sibling_order` | `crates/explorer/src/sort.rs` | M1 |
| `Query::parse` | `crates/explorer/src/filter.rs` | M1 |
| `viewer_for` | `crates/explorer/src/content.rs` | M1 |
| `bindings` | `crates/viewer/src/keys.rs` | M2 |

## Risks

- **Dependencies that move.** The Kit went from 0.7 to 0.10 in six weeks and to 1.0 by December 2026; GPUI is pre-1.0. The Kit is pinned exactly and upgraded on purpose, and `Cargo.lock` and `cargo deny` guard against drift.
- **Large photos.** GPUI decodes at full resolution. Measured in milestone 3 (release, M4 Max), an 8000 x 6000 picture decodes in 50 ms as a smooth PNG and 0.59 s as a grainy 44 MB JPEG, on the background executor, and holds 183 MB of pixels, plus as much again as a GPU texture while it is drawn; from the cache it draws in 3 to 5 ms. A cache bounded by count alone held some 1.5 GB of such photos, or about 740 MB of 24-megapixel ones. The cache now also has a byte budget, 512 MB, and pictures have size limits (64 MB on disk, 16 MB for an animation, 8 MB to be decoded ahead). Measured after (release, M4 Max): flicking through eight 6000 x 4000 JPEGs of 22 MB (92 MB of pixels each) at 0.2 s a step, the cache holds five, 458 MB, and the process's memory stops growing at the sixth (801 MB, from 343 MB with one). A single picture under the limit can still be larger than the budget; it stays alone. The real fix is still a loader that decodes at display size. Since the audit of 24 December 2026 the app decodes GIF and animated WebP pictures itself (`stage/picture.rs`), checks every picture's decoded size first, and hands still pictures and SVG to GPUI. Probes: `timing_a_large_photo`, `timing_flicking_through_large_photos`.
- **Editor on large files.** The Kit's source documents the editor as handling about 50,000 lines. Measured in milestone 3 (release, M4 Max, 27-byte lines, test build): 0.5 MB reaches the screen 13 ms after the click and scrolls at 0.45 ms a frame; 5.5 MB (200,000 lines) 50 ms and 1.1 ms; 10 MB (360,000 lines) 0.1 s and 2.6 ms; one 4.8 MB line 85 ms and 0.5 ms. Highlighting arrives later from the background executor: 0.85 s, 7 s and 13 s. So the text limit stays at 10 MB. Two costs remain. The Kit's syntect backend parses a document of up to 64 KB at once on the UI thread: the limit is a private constant (`SYNC_PARSE_MAX_BYTES`), the highlighter is not `Send`, and nothing public runs it elsewhere. Until milestone 4 every such file was parsed twice, because setting the editor's text with a language set parses it and the next frame parses it again; the stage now sets the text as plain text and then the language, so it is parsed once, in the first frame, at about 1.2 ms a KB. Measured in milestone 4 (release, M4 Max, syntax set loaded), click to first frame before and after: 8 KB 24 → 15 ms, 27 KB 71 → 37 ms, 62 KB 155 → 80 ms; a 68 KB file still shows in 5 ms and is highlighted 82 ms later in the background. The first file highlighted also loads syntect's syntax set, about 20 ms. So → through files of 30 to 64 KB still hitches by 40 to 80 ms a file. Removing that means a highlighter of our own, given to the editor through its public `set_highlighter_factory` and parsing on the background executor, with `syntect` (already built, through the Kit) as a direct dependency. And the editor copies its whole text into an accessibility value on every frame while an assistive technology is connected (always, in test builds): at 10 MB a test build grows by about 10 MB a frame until the allocator settles near 870 MB, which a release build without a screen reader does not do. Probe: `timing_the_code_view_on_large_files`.
- **Markdown on large files.** The text view lays out only the blocks on screen: 0.25 ms a frame at 4 KB to 345 KB. It measures every block once when a document opens: 28 ms at 4 KB, 41 ms at 86 KB, 0.21 s at 345 KB. Opening a document whose text shares no prefix with the one before costs more, growing with the square of the size (release, M4 Max, click to first frame, two kinds of generated document): 0.07 to 0.12 s at 128 KB, 0.18 to 0.21 s at 256 KB, 0.32 to 0.34 s at 384 KB, 0.47 to 0.53 s at 512 KB, 0.93 to 0.97 s at 768 KB, 1.5 to 1.6 s at 1 MB, 5.1 to 5.3 s at 2 MB. So Markdown over 256 KB, the largest size measured under 0.3 s, opens in the code view: 10 ms at 256 to 512 KB, 17 ms at 1 MB, 29 ms at 2 MB. Probes: `timing_the_markdown_view_on_large_documents`, `timing_markdown_around_its_size_limit`.
- **Full-resolution fallback.** The gallery uses scaled JPEG decoding when available. Other formats and fallback paths can still require a full decode. The following measurements predate the scaled JPEG path. Measured (release, M4 Max, the test executor reading one tile after another): a grainy 22 MB, 6000 x 4000 JPEG takes about 200 ms a tile; forty of them took the process from 136 MB to 187 MB, then 193 MB after scrolling to the end, holding 13 MB of thumbnails. Before the picture was read into one buffer of its size, a buffer grown by doubling left macOS's allocator holding some 30 MB a photo (116 MB to 488 MB, then 782 MB). On real threads, outside the app, the same read over grainy 30 MB, 6000 x 4000 JPEGs peaked at 137 MB one at a time, 537 MB four at a time and 2.1 GB sixteen at a time: four at once is about half a gigabyte of such photos for a moment, and four 100-megapixel pictures would be well over a gigabyte; the `image` crate's 512 MB allocation limit refuses larger ones, which show their kind's icon. A fling through such photos in the running app has not been measured. The file view reads text the old way, growing its buffer up to 10 MB; the flick probe sees no growth from it, but it has not been measured on large texts. Probe: `timing_the_gallery_over_large_photos`.
- **Small scroll steps far down a very long list.** GPUI keeps a list's scroll offset in an `f32`: `uniform_list`, the Kit's `VirtualList`, and `list()`, whose `ListState` anchors on a row but adds each wheel delta to an absolute `f32` top. The figures here were measured with rows of 29 px; they are 28 px now, so the row numbers are about 4% higher. At 29 px a row, a delta under half the `f32` step is lost: from row 289,262 (2^23 px, step 1 px) sub-pixel deltas go; from row 578,525 (2^24 px, step 2 px) a 1 px delta goes and 3 px moves 4; from row 1,157,049 (2^25 px, step 4 px) everything under 2 px goes. Measured on the 1,650,231-row reference corpus as one flat list (M2, release, M4 Max): at the middle, 0.5 and 1 px moved nothing and 3 px moved 4; at the end, 0.5 and 1 px moved nothing, 3 px moved 4 and 10 px moved 8. Frame cost is not the problem: a scrolling frame took 0.66 to 0.69 ms median and at most 1.1 ms at the top, the middle and the end (frame build without GPU raster). So past about row 578,000 a slow trackpad scroll sticks while flicks, the wheel, the scrollbar and the keys still move. The fix is scroll state of our own (a row plus an offset inside it, or `f64`) with our own wheel handling and a scrollbar adapter, not a framework list; it is left out of M2. Probe: `cargo test --release -p viewer --test ui -- --ignored --nocapture timing_scrolling`.
- **Window bounds on a real screen.** GPUI reports a window's frame but opens a window at a content size, so the window used to grow by its title bar at each launch (measured on the bundle: 1128, 1160, 1192, 1224 px over four launches); it now saves the content size and stayed at 1096 px over four launches. Those launches ran while the Mac's screen was locked, with no active display, so GPUI placed the window without one; a launch with a display attached, and a window on a second display, have not been seen.
- **Esc inside the fullscreen animation.** GPUI makes a window fullscreen asynchronously and keeps AppKit's will-enter and did-enter callbacks to itself; nothing public says a transition is under way. Space then Esc within the half second of the animation can leave the window fullscreen with the presentation ended (the toggle that should undo it may land mid-animation, or before the window reports fullscreen). The green button puts it right. Not handled.
- **Live refresh on very large folders.** Each change a scan would show rescans the whole folder it is in, as decided; the other folders are left alone. In a folder that keeps changing the wait before each rescan grows to 2 s, but a scan that takes longer than the wait is followed at once by the next. On Linux, `notify` uses inotify, which watches every folder separately; a 1.65 M-entry tree would exceed default watch limits. Watch limits are not handled. A change to the global excludes does not rescan, nor does one to the exclude file of a repository whose root is above the open folder.
- **A file watched on its own** (milestone 8). Opening a file no folder lists reads only that file, and macOS asks nothing. Watching it asks: tried by hand on 2026-11-26 with a picture in Downloads, a watch on the file alone (`notify`'s FSEvents backend, not recursive) made macOS ask for access to Downloads within 9 ms. So file rows are not followed on disk, on any platform. A change to a file opened on its own shows after Refresh, after opening it again, or once a folder that lists it is added.
- **Updates not yet seen** (milestone 9). The Windows and Linux paths have never run end to end in the app: CI checks only that a silent install relaunches the installed app. Whether macOS shows its "Verifying…" pause on the first launch of a replaced, notarized app; whether a standard user may replace an app they dragged into `/Applications`; whether macOS asks for access to Desktop, Documents or Downloads for an app kept there, as each check that finds an update makes a probe folder beside it and the update stages there; whether SmartScreen stops an installer the app downloaded itself: none has been tried. Unauthenticated requests to GitHub's API are limited to 60 an hour per address, and a conditional request answered "not modified" was measured to count against it (2026-11-26), whatever GitHub's documentation says; a daily check stays far below it, and an automatic check that is refused says nothing.
- **Updates: known gaps** (milestone 9, left by the final review).
  - macOS: the requirement names Apple's anchor, the identifier and the Team ID in the signing certificate's subject, not the Developer ID certificates' own fields; Gatekeeper's assessment, which a notarized Developer ID app passes, stands in for them. A bundle the person cannot write, such as one another user installed, is updated through the disk image. `hdiutil attach -mountpoint` and `hdiutil detach` print a deprecation warning on macOS 27, naming `diskutil image`; they still work, and stay while the app supports macOS 11. GPUI's restart only logs a failure to start its relaunch script: the new bundle is then in place, and the old app keeps running with nothing said.
  - Windows: the publisher is the certificate's subject alone, so an Artifact Signing identity validated again under a changed subject makes every installed copy refuse every later update, silently for automatic checks, until it is reinstalled by hand. Every silent install relaunches the app, an administrator's deployment too. A PowerShell that fails, or one in Constrained Language Mode, sends the update to the release page. An install made with Run as administrator is updated per user, by an installer started without elevation. A launcher whose job object kills its processes on close could end the installer as the app quits, as it could GPUI's own restart.
  - Everywhere: every tool the updater runs has a time limit, 15 s to 2 min, and is ended when it passes. Proxies come from environment variables only. An offer not used leaves its staged copy (macOS) and its cache files until the next update's staging removes them, and is offered again from them at the next launch, once their digest, and on macOS the staged copy's signature, have been checked again. While an update is ready no check runs, so a newer release is found only once the offer is used or the app quits. Only macOS checks the version inside the update; the Windows installer and the `.deb` are trusted to hold the release's.
- **The bar on Windows and Linux** (milestone 8). The Kit's caption buttons on Windows are checked only on GitHub's runner. Where a Linux desktop draws its own title bar, the window has two bars, the system's and the app's, where macOS and Windows have one.

## References

- GPUI: https://gpui.rs/ and https://github.com/zed-industries/zed/tree/main/crates/gpui
- GPUI Kit docs index: https://gpui-kit.com/llms.txt. Any page is Markdown with `.md` appended.
- GPUI Kit repository and agent skills: https://github.com/longbridge/gpui-kit
- Brainstrike explorer: `packages/file-explorer`, `file-explorer-ui`, `file-explorer-hooks`, `file-tree-worker`, `file-system`, and `packages/ui/src/tree-table` in `/Users/seandearnaley/Documents/GitHub/brainstrike`
