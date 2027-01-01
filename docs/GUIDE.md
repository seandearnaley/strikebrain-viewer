# User guide

How Strikebrain Viewer works, in detail. The [README](../README.md) says what it is and where to get it.

- [Install](#install)
- [Updates](#updates)
- [Folders and files](#folders-and-files)
- [Search](#search)
- [Discover](#discover)
- [Storage](#storage)
- [Organize](#organize)
- [Inspect and compare](#inspect-and-compare)
- [Command Palette, shortcuts and MCP](#command-palette-shortcuts-and-mcp)
- [File formats](#file-formats)
- [Keys](#keys)
- [Where the app keeps its data](#where-the-app-keeps-its-data)

## Install

Every file is on the [latest release](https://github.com/seandearnaley/strikebrain-viewer/releases/latest).

- **macOS, Apple silicon:** install with Homebrew (`brew install --cask seandearnaley/tap/strikebrain-viewer`), or open `Strikebrain-Viewer-<version>-macos-arm64.dmg` and drag the app to Applications. The cask sets `auto_updates true` so Homebrew and the app's own updater do not fight.
- **Windows, x64:** `Strikebrain-Viewer-<version>-windows-x64-setup.exe` installs it for you alone, with a Start menu entry and no administrator prompt (and registers `ai.brainstrike.viewer_is1` so `winget upgrade` and the in-app updater stay in sync). `strikebrain-viewer-<version>-windows-x64.zip` holds the same program to unpack and run anywhere.
- **Debian and Ubuntu, x86-64:** `strikebrain-viewer_<version>_amd64.deb`. Install it with `sudo apt install ./strikebrain-viewer_<version>_amd64.deb`.
- **Other Linux, x86-64:** `strikebrain-viewer-<version>-linux-x86_64.tar.gz`, laid out as `bin/`, `lib/` and `share/`. Unpack it into `~/.local` with `tar -xzf <file> -C ~/.local --strip-components=1`. It needs the xcb, xkbcommon, ALSA and Wayland client libraries and a Vulkan driver.

The macOS image is signed with a Developer ID and notarized by Apple. The Windows installer and program are signed through Azure Artifact Signing. `SHA256SUMS` lists each file's checksum, and this checks that GitHub built a file from this repository:

```sh
gh attestation verify <file> -R seandearnaley/strikebrain-viewer
```

## Updates

The app checks GitHub's latest release about 5 seconds after launch and then once a day. The request carries the app's name and version and nothing about you; GitHub sees the address it comes from, as it does for any request. **Check Automatically** turns that off, and **Check for Updates…** checks at once: both are in the app menu on macOS, and at the end of the bar's More menu (…) elsewhere.

A new version downloads by itself, is checked against GitHub's digest (and on macOS and Windows against the running app's signature), and shows as **Update Available** in the bar. Click it—or run **Check for Updates…**—to read the release notes and install:

- **The macOS app** in a folder you can write, such as Applications: Restart to Update replaces it and relaunches. Where it cannot be replaced (run from the disk image, or in a folder you cannot write), Install Update opens the new disk image.
- **The Windows installer's install:** Restart to Update runs the new installer, which replaces the app and opens it again.
- **The `.deb`:** Install Update opens the new `.deb` with the system (`xdg-open`), usually in your software installer.
- **The `.zip`, the `.tar.gz` and builds from source:** Install Update opens the release page.

## Folders and files

Add Folder (⌘O, **Add Folder** in the sidebar footer, right-clicking empty space in the sidebar, or File > Add Folder…) adds a folder, as does dropping one on the window. Each folder is a top-level row in the sidebar. Remove one with the button that shows on its row when you point at it, or with ⌘⌫ (Ctrl+Backspace on Windows and Linux); that takes it out of the sidebar and leaves it on disk.

A file opened on its own (named on the command line, dropped on the window, or sent by Open With) shows in an open folder that holds it, or else as a row of its own until the app quits. The app does not read the folder around it.

Click a folder in the sidebar to preview its contents; ↑ and ↓ preview each highlighted row. Double-click a folder or press Enter to move into it. In the folder pane, click once to select an item, and double-click or press Enter to open it.

A folder has four layouts, in its toolbar and on ⌘1 to ⌘4. The app remembers the last one.

| Layout | What it shows |
| --- | --- |
| **Gallery** | Thumbnails, first pages, waveforms, frame strips, and the tops of text files |
| **List** | Name, type and size; click a heading to sort, and again to reverse |
| **Storage** | What takes the space on disk: see [Storage](#storage) |
| **Atlas** | A map of the folder's indexed files, like beside like: see [Discover](#discover) |

Gallery and List share the sidebar's filter and sort order. The filter takes words that must all match, `-word` to leave files out, and the tabs All, Images, Audio, Video and Text.

Check two or more files in the sidebar and the stage shows them together as a gallery. Open one and it fills the stage, where ← and → move through the rest. Esc returns to the folder or the gallery it came from.

On an open image, scroll to zoom around the pointer and drag to pan. Click the percentage for actual size (100%), or **Fit** to see the whole image. An image you open starts fitted. While one is zoomed in, moving to the previous or next file keeps the zoom and the place.

On macOS and Windows, text inside an open image is recognized locally on your device. Point at text to get a text cursor, drag to select across words and lines (double-click a word, triple-click a line, or press ⌘A to select all), and copy it with ⌘C or the right-click menu. When text is found, a highlight button joins the image's bottom bar to outline every detected line. With nothing selected, ⌘C still copies the file.

The app follows each folder on disk and refreshes it when it changes. A file opened on its own is not followed; Refresh (⌘R), or opening it again, reads it again.

## Search

Press **⌘K**, or click **Search** in the title bar, to search every folder you have added.

- **With nothing to download:** search matches filenames, paths, the text inside files, audio tags, and the prompts saved in generated images.
- **With a local model:** search also understands what images, sounds, video and text hold, so *moon over water* finds the picture whatever the file is called. The two sets of results are merged into one ranking.

Narrow results by folder or by kind, sort them by relevance, name, modification time or size, and switch between a grid and a list. Paste an image or a file into Search to use it as the query.

Search and previews recognize supported media by file signature, even when a name has no extension or the wrong one. Full-text search follows SQLite's Unicode matching rules, so searching for **cafe** can open the line containing **café**. Find in an open file keeps accents distinct.

### The model

**Download Model** installs EmbeddingGemma 2, which runs on your computer in a `llama-server` the app starts. Files and queries stay on your device.

| Profile | Text | Images, audio and video |
| --- | --- | --- |
| **Balanced (Q8)**, the default | 295.5 MB | 529.1 MB |
| **Compact (Q4)** | 167.5 MB | |
| **Full (BF16)** | 532.1 MB | 936.6 MB |

You can turn the media encoder off in **Index Settings** before you download. [How Full and Balanced compare, and how to measure it](research/2026-12-08-bf16-vs-q8-benchmark.md).

### The index

With a model installed and automatic indexing on, adding a folder prepares its files in the background. Reopening the app checks only for changes, and a pass that is interrupted resumes without redoing finished work.

**Index Settings** in the sidebar (or More > Index Settings…) holds the model profiles, each folder's progress and scope, the files that could not be indexed and why, pause and resume, and index cleanup.

**Show Diagnostic Log** there reveals `content-search/diagnostics/search.jsonl` in the app's local data folder. It records worker starts and exits, file paths and errors, elapsed times, long-document progress, result-ranking timings, and why the GPU was not used when the CPU takes over. It keeps the current and previous log, up to 4 MiB each. Logging is local. If you share a log, it contains names and paths from your library.

### From a terminal

`strikebrain-viewer search [OPTIONS] <QUERY>...` searches the folders the app has already indexed and prints JSON. It never changes your files, the app's state or the index.

| Option | Does |
| --- | --- |
| `--folder <PATH>` | Searches this folder; repeat it for more. Without it, the folders open in the app |
| `--kind <KIND>` | `all` (the default), `image`, `audio`, `video` or `text` |
| `--mode <MODE>` | `hybrid` (the default), `semantic` or `exact` |
| `--sensitivity <LEVEL>` | `broad`, `balanced` (the default) or `strict` |
| `--limit <N>` | 1 to 200 results; 20 by default |

| Exit code | Means |
| --- | --- |
| 0 | The search ran, even if it found nothing |
| 1 | The search could not run, such as for an unknown option or no query; the error is on stderr, and there is no JSON |
| 2 | No folder searched has an index, or `--mode semantic` could not use the model; the JSON says why |

## Discover

These need the local model and an indexed folder.

- **Find Similar:** right-click any file, or use its button in the image, audio or video viewer. It works across kinds, so a photo can find a sound. Add words, or **More like this** and **Less like this**, to steer it.
- **Related** (⇧⌘L): a rail beside the open file with its nearest neighbours, grouped by kind.
- **Atlas** (⌘4): every indexed file in the folder on one map. Scroll to zoom and drag to pan. **Compass** lays the map out along axes you name, and **Lasso** opens an area as a gallery.
- **Smart Views:** pin a search to the sidebar and it stays current.
- **Concepts:** steer Find Similar with **More like this** and **Less like this**, then save the idea with **Concept**. It stays in the sidebar and finds more of the same.

## Storage

Storage (⌘3) measures the whole folder, including what `.gitignore` hides, `.git` and dotfiles, and fills in as it scans. It shows logical and allocated sizes and the volume's free space.

- **Charts:** a treemap, pie or bar chart, by folder or, with an index, by topic.
- **Extensions** and **Top Files:** tables you can sort.
- **Duplicates:** with an index, near-duplicate files side by side. Check the redundant ones, or move them to the Trash, where Undo brings them back.
- **Compare:** how what two folders hold differs, when both are indexed.

## Organize

Cut, copy, paste, rename (F2), New Folder (⇧⌘N), and dragging onto a folder all work in the sidebar. **Move to…** (⇧⌘M) lists recent folders, and with an index it suggests the folders whose files are most like the one you are moving.

Move to Trash (⌘⌫, or Delete on Windows and Linux) uses the system's Trash or Recycle Bin, and Undo (⌘Z) reverses it. Where a volume has no Trash, the app asks before it deletes anything for good.

The app never edits what is inside your files, and never writes its own files into your folders.

## Inspect and compare

**Inspector** (⌘I) shows what a file knows about itself: dimensions, camera, lens and exposure, codecs and sample rate, tags, and the prompt and settings saved in a generated image.

**Compare Selected** (⇧⌘D) puts two to four checked files side by side. Images zoom and pan together; audio switches between takes.

## Command Palette, shortcuts and MCP

- **Command Palette** (⇧⌘P or F1): fuzzy-search and run any command, with in-place sub-prompts for layout, appearance, sort, filter, Smart Views and Concepts. Type `?` to search by shortcut, or `>` to return to commands.
- **Quick Open** (⌘P): jump straight to any file in your open folders, or prefix `@` for Smart Views and `#` for Personal Concepts.
- **Keyboard Shortcuts** (⌘/, or View > Keyboard Shortcuts…): inspect, filter, record (including two-key chords), unbind or reset shortcuts with live conflict checks. Overrides save to `keymap.json` in your settings folder (`STRIKEBRAIN_VIEWER_KEYMAP=<file>` overrides it).
- **MCP Server** (View > MCP Server…, off by default): expose Strikebrain Viewer's indexes and controls to local AI agents over the Model Context Protocol. Choose **Read-Only**, **UI Control**, or **UI + Organize** (reversible file operations with dry-run and Undo), then copy the stdio client configuration (`strikebrain-viewer mcp`). When the window is closed, `strikebrain-viewer mcp` degrades to offline read-only index mode.

## File formats

**Audio** (WAV, AIFF, FLAC, MP3, Ogg Vorbis and Opus, M4A with AAC or ALAC) shows as waveforms you can audition by pointing at them, and opens in a player with scrubbing, looping, and any tempo, key and loop markers the file carries.

**Video** (MP4, MOV, MKV, WebM, M4V) shows a strip of frames you can scrub by pointing, and plays the full video at its native frame rate and resolution (up to 4K) with synchronized audio and looping (`L`). H.264 and MJPEG decoding are built in. For other codecs, such as HEVC, VP9 and AV1, the app can use `ffmpeg` and `ffprobe` from its `PATH` and, on a Mac, from Homebrew's folders.

Audio files can be up to 256 MiB and videos (including their soundtracks) up to 4 GiB. Short audio tracks are held in memory; longer tracks and large video soundtracks stream directly from disk as they play.

**Images** can be PNG, JPEG, HEIC, AVIF, WebP, GIF, TIFF, BMP, ICO or SVG. A camera RAW file (ARW, CR2, CR3, DNG, NEF, ORF, PEF, RAF, RW2) shows the largest JPEG preview the camera stored in it, at that preview's size.

**Tables** (CSV, TSV) open as a read-only table with the header row in place. **T** switches between the table and the plain text, and ⌘C copies the selected cell. A file that does not parse as a table opens as text.

**Mermaid diagrams** render natively in Rust without a browser runtime, both inline inside Markdown ```` ```mermaid ```` fences and as standalone `.mmd` or `.mermaid` files. Inline cards offer **Source** / **Diagram**, **Copy**, and **Expand** (scroll to zoom, drag to pan). Standalone files open as a zoomable diagram with Gallery thumbnails and QuickView support; **T** switches between the diagram and its source, and invalid syntax falls back to the source with the error.

**PDFs** show their pages in one column, with the page's number under them, and their first page as the thumbnail. In a presentation, ↑ and ↓ turn the pages. Links to pages, to the web and to local files work. The app does not search or select a PDF's text, fill in forms, or open a PDF that needs a password.

PDFs, tables, HEIC, AVIF and camera RAW need version 0.12 or later.

## Keys

On Windows and Linux, read Ctrl for ⌘ and Alt for ⌥, except where a row says otherwise.

### Anywhere

| Key | Does | Windows and Linux |
| --- | --- | --- |
| ⇧⌘P or F1 | Command Palette | Ctrl+Shift+P or F1 |
| ⌘P | Quick Open (files, Smart Views, Concepts) | Ctrl+P |
| ⌘/ | Keyboard Shortcuts | Ctrl+/ |
| ⌘K or ⇧⌘F | Search | |
| ⌘F | Find in the open text file or table, otherwise filter the sidebar | |
| ⌥⌘F | Filter the sidebar | |
| ⌘O | Add folders | |
| ⌘1 ⌘2 ⌘3 ⌘4 | Gallery, List, Storage, Atlas | |
| ⌘I | Show or hide the Inspector | |
| ⇧⌘L | Show or hide related files | |
| ⇧⌘D | Compare the checked files | |
| ⌘[ ⌘] | Back, Forward | Alt+← Alt+→ |
| ⌃⌘S | Hide or show the sidebar | Ctrl+B |
| ⌃⌘F | Fullscreen, or back | F11 |
| ⌘= ⌘- ⌘0 | Zoom an image, a Mermaid diagram, a PDF or the Atlas in, out, or to fit | |
| ⌘R | Refresh | |
| ⇧⌘. | Show or hide ignored files | |
| ⇧⌘R | Reveal in Finder, or the system's file manager | |
| ⌥⌘C | Copy the path | |
| Tab, ⇧Tab | Next or previous pane | |

### Files

| Key | Does | Windows and Linux |
| --- | --- | --- |
| ⌘X ⌘C ⌘V | Cut, copy, paste | |
| ⌥⌘V | Move the copied files here | Cut, then paste |
| ⇧⌘M | Move to… | |
| ⇧⌘N | New folder | |
| F2 | Rename | |
| ⌘⌫ | Move to Trash; on a top-level folder, take it out of the sidebar | Delete; Ctrl+Backspace for a top-level folder |
| ⌘Z | Undo | |

### By pane

| Key | Sidebar | Gallery | Open file | Presentation |
| --- | --- | --- | --- | --- |
| ↑ ↓ | Preview the previous or next row | Move up or down a row | Previous or next folder image, or scroll text or a PDF | The same, but turn a PDF's pages |
| → | Open the folder, then its first child | Next tile | Next file | Next file |
| ← | Close the folder, then go to its parent | Previous tile | Previous file | Previous file |
| Space | Check or uncheck | Present from this tile | Play or pause, otherwise present | Next file |
| Enter | Open | Open | Play or pause, otherwise present | |
| X | | | Select or deselect the file | The same |
| T | | | Show a CSV/TSV file as a table or text, or a Mermaid file as a diagram or source | The same |
| Esc | Clear the filter | Back to the sidebar | Back to the folder or gallery | Leave |
| Home, End | First or last row | First or last tile | Top or bottom of the text or PDF | The same |
| Page Up, Page Down | A screen of rows | A screen of rows | A screen of text or a PDF | The same, or turn a PDF's pages |

In the player, **L** loops and **M** mutes. In Storage, Backspace or ⌘↑ (Alt+↑ on Windows and Linux) goes to the parent folder.

## Where the app keeps its data

The app remembers your folders and what was open and checked in them, the filter, sort and scroll, the file or view on the stage, and the window. On macOS that is in `~/Library/Application Support/ai.brainstrike.viewer/state.json`; elsewhere it is in the system's folder for application settings. Set `STRIKEBRAIN_VIEWER_STATE=<file>` to keep a trial run's state apart from yours: its shortcuts, command history, MCP instance file, search index and thumbnails then sit beside that file.

The search index and the models stay in the app's local data folder. Index Settings shows them and can remove them. Custom keyboard shortcuts live beside `state.json` in `keymap.json` (`STRIKEBRAIN_VIEWER_KEYMAP=<file>`), command palette frecency lives in `command-frecency.json`, and an active local MCP server writes its ephemeral `0o600` loopback port and token to `mcp-instance.json` (`STRIKEBRAIN_VIEWER_MCP` and `STRIKEBRAIN_VIEWER_MCP_INSTANCE` override policy and path; a policy set that way lasts for that run and is not saved).
