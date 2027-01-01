# Design Principles

These principles govern the interface, interaction model, visual grammar, copy, and accessibility of Strikebrain Viewer. Read this before building or changing any view, toolbar, dialog, chart, shortcut, or user-facing string.

## Core Aesthetic

### 1. Content owns the stage
Chrome exists to frame the user's files and get out of the way.

- Use a single flat 34 px title bar spanning the window, a recessed sidebar on the left, and a brighter stage canvas on the right.
- Presentation mode removes every piece of chrome and frames images and PDF pages on pure black in both light and dark appearance.
- Prefer quiet restraint over decoration: no drop-shadow clutter, no glowing gradients, no ornamental badges, and no gratuitous animation. Sidebar toggles and view switches are instant; continuous motion is reserved for direct manipulation (zoom, pan, scrubbing, playback).

### 2. No taglines, no marketing copy, quiet onboarding
Never add marketing copy, feature lectures, modal tours, or explanatory tooltips inside working views. If a control or view is confusing without helper text, fix the layout, hierarchy, or label.

- **Empty workspace and first launch:** When no folders are open, the sidebar dropzone stays concise (**No Folders** / **Drop folders here** above the footer's persistent **Add Folder** button) while the stage offers a calm starting point with a direct **Add Folder** button, keyboard shortcut (`⌘O` / `Ctrl+O`), and drag-and-drop cue. For first-time users who have not yet opened a folder or dismissed them, the empty stage includes a brief one-sentence orientation and a quiet, dismissible **Quick tips** card (`welcome_tips` in saved state). Opening any folder or clicking **Hide** graduates to the minimal empty stage, with a quiet **Show quick tips** toggle to revisit them.
- **No selection with folders open:** When folders are open and nothing is selected on the stage, the stage shows only a quiet centered cue (**Select a file or folder to preview**) with three inline keyboard hints (`↑↓`, `Space`, `⌘K` / `Ctrl+K`, or the person's own keys for them; a command with no key has no hint), disappearing the instant an item is selected.
- **Other empty states** hold at most a concise title and, where no persistent control already sits on screen, the direct action (for example, **No matches** with **Clear filter**).
- Tooltips name the action (and shortcut when standard) or state factual identity/errors (a top-level row's full path, an OS error message, an update version). They never explain concepts.

### 3. One vocabulary, one formatter
Every concept in the app has exactly one user-facing name across menus, buttons, overlays, tooltips, and tests.

- Do not invent synonyms for existing surfaces (for example, pick one canonical name for the index management overlay and use it everywhere).
- Follow native OS phrasing where strong conventions exist (*Remove from Sidebar*, *Reveal in Finder* on macOS / *Show in File Manager* elsewhere).
- Format every quantity through one shared formatter: byte sizes must agree across the tree's Size column, Storage, and file details, and vertically aligned numbers always use tabular figures (`TABULAR_FIGURES` / `tnum`).

### 4. Progressive disclosure — zero chrome until earned
Unused capabilities take zero pixels in the default layout.

- Smart Views and Concepts render nothing in the sidebar until at least one item is pinned.
- The floating selection bar appears only while files are checked, padding the list bottom rather than shifting rows.
- The update button appears in the title bar only once an update is downloaded, verified, and ready — never while checking or downloading.
- The local MCP status pill appears in the title bar only while the user has enabled the MCP server; when Off (the default), it takes zero pixels.
- Folder toolbars and stage rails surface dense controls only inside the view that needs them (Storage, Atlas, Search, Audio/Video).

## Interaction, Focus, and Keyboard

### 5. Single-action commands everywhere
Every command available in the title bar, More menu, system menu bar, context menu, Command Palette (`⇧⌘P` / `F1`), Quick Open (`⌘P`), Keyboard Shortcuts Manager (`⌘/`), or local MCP server flows through one authoritative command catalog (`crates/viewer/src/commands/registry.rs`) and executes one shared GPUI action or dispatcher path. Buttons, menus, keys, agents, and UI tests all execute the exact same code path.

### 6. Calm, predictable focus
- **Keyboard-only focus rings:** Focus rings appear after a keyboard press and clear on pointer down. Clicking chrome or toolbar buttons must never flash focus rings or steal keyboard focus from the active pane.
- **Never yank focus on background arrival:** A late-settling launch scan, live refresh, progressive Storage snapshot, or background index commit must never pull focus or change the active file out from under someone already navigating.
- **Stable anchors across updates:** Rescans, folder additions/removals, filtering updates, and resizes preserve the user's reading anchor (top visible row and sub-row offset in the tree; focused tile or viewport share in the gallery; scroll position and selection in unchanged files).

### 7. Context-aware, consistent keyboard navigation
- **`Space`** follows focus: toggles a checkbox in the tree, plays or pauses audio/video on the stage, starts presentation on other files or focused gallery tiles, and closes a compact single-file window.
- **Compact single-file window:** Opening a single file from the system defaults to a bare window sized to fit it with only its title and an **Open in Full Window** control; `Space` or `Esc` closes it, and `Enter` opens the same file in the full workspace window.
- **`X`** selects or deselects the file on the stage, in the window and in a presentation, and stays on it.
- **`T`** shows a CSV or TSV file as a table or as its text, in the window and in a presentation. Find carries over from one to the other.
- **`Esc`** always steps cleanly outward: clears filter text → returns to the tree; leaves presentation → returns to the file or gallery it started from; returns from a file view → checked gallery or folder → explorer.
- **History vs. stepping:** Deliberate navigation (opening a file, folder, tile, gallery, search result, or a link in Markdown or a PDF) pushes onto Back/Forward history (`⌘[` / `⌘]` on macOS; `Alt+←` / `Alt+→` elsewhere). Stepping through siblings or checked files with `←` / `→` replaces the current history step instead of flooding history.
- **Cross-platform modifier parity:** Primary shortcuts use `⌘` on macOS and `Ctrl` on Windows and Linux via `secondary!` in `crates/viewer/src/keys.rs`.
- **Canonical file-operation idioms:** Support both `⌘X`/`⌘V` (with dimmed pending-cut items cleared on `Esc` or Paste) and native macOS Finder `⌘C` + `⌥⌘V` (*Move Item Here*), `Ctrl+X`/`Ctrl+C`/`Ctrl+V` elsewhere, `⌘⌫` (macOS) / `Delete` (Windows & Linux) for Move to Trash (while `⌘⌫` on a top-level sidebar root still removes it from the sidebar), `⌘Z` / `Ctrl+Z` for Undo, `F2` for Inline Rename (pre-selecting filename stem before extension), `⇧⌘N` / `Ctrl+Shift+N` for New Folder, and in-tree drag-onto-folder Move (`⌥` / `Ctrl` to Copy).
- **Non-shifting Undo feedback and rare confirmations:** Reversible operations (Move to Trash, Move, Copy, Rename, New Folder) execute immediately and surface a compact non-shifting Undo notification toast without interrupting flow. Modal confirmation dialogs appear only when an operation is irreversible (OS Trash unavailable on a network share) or requires resolving a destination name collision.

### 8. Calm, honest loading
- **No spinners on gallery tiles or transient switches:** A tile stays quiet until its thumbnail or text preview is ready; switching to another file clears the previous file rather than flashing stale content.
- **Delay progress indicators:** Wait roughly 200 ms before surfacing scan progress so fast local operations feel instantaneous.
- **Show progress truthfully when work is long:** Indeterminate progress belongs on the bar's edge or status strip; long Storage walks, model downloads, and index passes show real progress and honest completion or failure states.

## Visual Grammar and Dense Views

### 9. Warm-neutral tokens — zero raw color literals in views
All colors live in `crates/viewer/src/theme.rs` and derive light and dark themes cleanly from system appearance (with Light and Dark overrides).

- Surfaces use warm neutrals (`hsl(30 ...)`), with a distinctly recessed sidebar beside the brighter stage canvas.
- Primary interactive emphasis uses muted slate blue (`hsl(215 ...)`).
- Code highlighting uses quiet, mode-aware tokens on the stage background with no active-line band (nothing is being edited).
- Dense views — **Storage** (Treemap, Pie, Bar, hidden-space buckets), **Atlas** (modality glyphs, detail thumbnails, Compass HUD, Inspector), **Audio** (waveforms, loop markers), and **Search** — draw exclusively from centralized semantic theme palettes so every bucket and modality stays visually distinct and legible in both modes.

### 10. Accessibility and contrast are automated invariants
- Every icon button carries a tooltip that is also its accessible label.
- Trees, grids, toolbars, menus, tabs, and overlays expose accurate AccessKit roles, names, checked/selected states, and grid coordinates. UI tests query the same labels a screen reader sees.
- Contrast is enforced by unit tests in `crates/viewer/src/theme.rs` — never weaken them:
  - Sidebar foreground on sidebar and selected surfaces: `>= 7.0:1`.
  - Primary button text (rest, hover, press) and semantic Storage text tokens on both background and sidebar: `>= 4.5:1` WCAG AA in both light and dark modes.
  - Chart tile foreground over series fills: `>= 4.0:1`.

## Framework and Platform Craft

### 11. Framework-native first, custom GPUI only for scale
Prefer GPUI Kit primitives over custom widgets. Drop to direct GPUI primitives only when scale or specialized rendering requires it (such as `uniform_list` for million-row trees and 100,000-tile galleries, or direct GPU painting for the Semantic Atlas). Never invent an API from memory or web/CSS habits; verify against the vendored `gpui-kit` and `gpui` source.

### 12. Platform honesty
Respect each operating system's native expectations instead of forcing one OS's chrome onto another:
- **macOS:** System menu bar, transparent title bar with native traffic lights, `⌘` shortcuts, `Reveal in Finder`.
- **Windows:** Kit caption buttons on the title bar, `Ctrl` / `Alt+←` / `Alt+→` / `F11` shortcuts, no console window, native executable icon.
- **Linux:** Respect system window decorations where provided, `Ctrl` shortcuts, desktop entry integration, and system `.deb` package ownership.

## Verification

UI and styling changes are verified against rendered output, not source inspection alone:
- Run targeted headless UI tests (`cargo nextest run -p viewer --test ui <name>`).
- Render and inspect screenshots with `just shot` whenever layout, spacing, typography, theme tokens, or dense views change.
