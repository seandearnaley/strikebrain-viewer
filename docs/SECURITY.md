# Security Principles

These principles define the threat model, trust boundaries, privacy rules, and verification invariants of Strikebrain Viewer. Read this before changing file I/O, path handling, Markdown/media decoding, caches, subprocesses, networking, the updater, model downloads, CI workflows, or packaging.

## Threat Model

- **Primary attack surface — untrusted local and network files:** Users open arbitrary folders, downloads, repositories, archives, Markdown documents, PDFs, images, audio, and video, including on SMB shares. Any file name, symlink, header, media stream, or document link may be malformed or adversarial.
- **Secondary surfaces:** Network endpoints contacted by the app (GitHub Releases API, release asset downloads, pinned HuggingFace model packs), local subprocesses and sidecars (`llama-server`, optional `ffmpeg` / `ffprobe`, OS update/signing tools, and the app's own PDF helper), and the dependency/build/release supply chain.
- **Out of scope, with defense in depth:** A compromised OS account can already read the user's files, but the app still isolates local services to authenticated loopback, enforces owner-only permissions on ephemeral secrets, and re-verifies downloaded artifacts immediately before executing or swapping them.

## Invariants

### 1. Untrusted files and paths
- **Regular files only:** Opening a file for preview, thumbnailing, or indexing, or for the ignore rules in it, must verify it is a regular file. Reject FIFOs, sockets, and device nodes so opening a path can never block indefinitely or trigger device side effects.
- **Never follow symlinks in walks or cleanup:** Directory scans, Storage walks, and cache eviction must treat symlinks as leaves and skip them during cleanup so a link inside a library or cache can never loop, escape bounds, or cause unrelated files to be deleted.
- **Classify by content, validate actual bytes:** Recognize supported media by magic-byte signatures rather than trusting filename extensions, and check byte-size limits again on the actual bytes read before handing input to a decoder.
- **Canonical paths through one helper:** Always normalize paths with `explorer::canonical` (never `std::fs::canonicalize` directly, which Clippy rejects and which leaks `\\?\` prefixes on Windows).
- **Safe library mutations (symlink-safe, validated, non-escalating):**
  - Copy, Move, Rename, Move to Trash, and permanent deletion must treat symlinks as leaf entries via `symlink_metadata` — never dereferencing a symlink to copy, overwrite, or delete its target.
  - Reject moving or copying a directory into itself or any of its descendants.
  - Validate user-supplied names on Rename and New Folder against path separators (`/` and `\`), `.` / `..`, NUL and control characters, trailing dots/spaces, and Windows reserved device names.
  - Route deletions through native OS Trash APIs (`NSFileManager` on macOS, FreeDesktop Trash on Linux with atomic `create_new` `.trashinfo`, hardened PowerShell VB `FileSystem` on Windows with `CREATE_NO_WINDOW`, `PSModulePath` stripped, and paths passed via environment variables — never shell interpolation). Never silently fall back to permanent deletion without explicit user confirmation.
  - Release active in-app audio/media handles targeting affected paths before moving, renaming, or deleting.
- **Zero `unsafe` in our crates:** `#![forbid(unsafe_code)]` holds across the workspace. Never relax it.

### 2. Containment for Markdown, PDFs and rich links
- **Local links stay local:** Markdown links and embedded images resolve relative to the document on screen. Reject scheme escapes, foreign hosts, UNC network paths, and Windows drive-escaped paths that would trigger unintended disk or SMB reads.
- **An SVG reads no other file:** Refuse an SVG, on the stage, in a thumbnail or in a document, that takes a picture from a file, and check the ones embedded in it the same way. A diagram's SVG may hold no picture and no reference outside itself; the link on an `<a>` may stay, since nothing loads it.
- **External links only via validated schemes:** Hand off only safe web/mail schemes to OS handlers; never execute local binaries, scripts, or arbitrary URI schemes from document content.
- **A PDF is pages and links, nothing more:** Its links go through the same function as Markdown's. Never run its scripts, submit its forms, open its attachments, start what a launch action names, or fetch anything it refers to.

### 3. Hard resource bounds against exhaustion
Every untrusted read, decode, cache, and HTTP response carries explicit upper bounds enforced before unbounded allocation:

- **File and buffer caps:** Bound ignore files (1 MiB), text, Markdown, image, animation, audio (file size and decoded sample buffer), and video inputs, and check a picture's decoded size from its header before its pixels are read, stopping an animation whose frames pass the limit together; drop oversized or unrenderable items gracefully as unsupported or bounded previews rather than allocating without limit.
- **PDF caps:** Bound the file (512 MB), the number of its pages (20,000), the size of each drawn tile (4,096 px a side), the links on a page (1,000) and the length of each address, and check every number the PDF helper sends before allocating for it.
- **Bounded concurrency and memory:** Cap concurrent thumbnail/decode slots, in-memory image/text/thumbnail/Atlas caches, and HTTP feed replies.
- **Safe, atomic cache writes:** Write state files, thumbnails, model packs, and update downloads to temporary paths, verify/sync, and rename atomically. Cache cleanup touches only known cache keys and stale temporary files inside its own directory.

### 4. OS privacy and TCC hygiene
- **Minimum required filesystem access:** Never trigger unnecessary OS folder-permission prompts (such as macOS TCC requests for Downloads, Desktop, or Documents). A single file handed to the app (Open With, Dock drop, drag-and-drop, CLI) is read directly — its parent folder is neither scanned nor watched.
- **Safe storage locations:** Saved state, caches, indexes, and staging directories live in platform-designated app config/cache directories (or beside an already-writable `.app` bundle during macOS update staging), never probing TCC-guarded user folders unprompted.
- **Local-only diagnostics:** Diagnostic logs (`search.jsonl`) stay local, rotate under strict size caps, and document that they contain library file paths so users know before sharing them.

### 5. External binaries and subprocess isolation
Minimize external binaries (see [PRODUCT.md](PRODUCT.md)). Every subprocess the app spawns — its own program as the PDF helper, bundled (`llama-server`), optional (`ffmpeg` / `ffprobe`), or platform-owned (`hdiutil`, `codesign`, `spctl`, `ditto`, `plutil`, Windows PowerShell) — must obey these rules:

- **No shell interpolation:** Always invoke binaries with `Command::new` and explicit argument arrays. Pass untrusted paths safely (using `--` or environment variables where a tool could misinterpret leading flags or quoting).
- **Clean, controlled environments:** Strip or isolate hostile inherited environment variables where relevant (for example, clearing `PSModulePath` before invoking Windows PowerShell so PowerShell 7 modules cannot break or shadow Windows PowerShell security cmdlets). Suppress console windows on Windows (`CREATE_NO_WINDOW`).
- **Bounded execution and deterministic teardown:** Enforce explicit deadlines/timeouts, stdout/stderr byte limits, and cancellation. Track spawned children and terminate them cleanly on idle, reset, or app quit so no orphan processes linger. What a killed search leaves is cleared by the next model load or terminal search: only folders with a name the app makes, owned by this user, whose maker is gone, and never through a link; and only a process that is that maker's `llama-server`.
- **Local secrets come from the system:** `secret::generate` makes the `llama-server` key and the MCP token, 32 bytes from the operating system's secure random source. When that source fails, the server does not start. Never fall back to a weaker one, such as `RandomState`, a process id or the time.
- **Authenticated loopback for `llama-server`:**
  - Bind strictly to `127.0.0.1` on an ephemeral port — never `0.0.0.0` or a LAN interface.
  - Authenticate every request with a 256-bit key, made for that one server process and written via `create_new(true)` with `0o600` permissions on Unix (never passed as a CLI argument visible to `ps`).
  - Disable HTTP proxies (`proxy(None)`) on loopback clients so environment proxies can never divert local embeddings traffic.
- **Authenticated loopback for the local MCP server:**
  - Off by default; opt-in via the MCP Server dialog or `STRIKEBRAIN_VIEWER_MCP` with four explicit tiers (`Off`, `Read-Only`, `UI Control`, `UI + Organize`).
  - Bind strictly to `127.0.0.1` on an ephemeral port and write the 256-bit bearer token to `mcp-instance.json` using `create_new(true)` with `0o600` permissions on Unix; remove the file on shutdown or app quit, unless it holds a newer server's token.
  - Reject any request carrying a browser `Origin` header (`403`) or a non-loopback `Host` header (`403`) to prevent DNS rebinding and cross-site request forgery from web pages; verify Bearer tokens in constant time (`401` on mismatch) and cap request bodies at 1 MiB (`413`).
  - Disable HTTP proxies (`proxy(None)`) in the `strikebrain-viewer mcp` stdio bridge so local proxy variables cannot intercept loopback traffic.
  - Enforce workspace containment on every read and mutation (`validate_workspace_path` confined to currently open/indexed roots), reject `InteractiveOnly` commands (such as opening arbitrary host folders or installing updates) via MCP, refuse trashing or moving top-level workspace roots, and surface visible notifications for agent file operations.

- **PDF pages are drawn in a separate process:** The app starts its own program (`--draw-pdf-pages`) and never decodes a PDF in its own process.
  - Run the program that is already running, never one found by name or through `PATH`.
  - Clear its environment, except for the few variables a program needs to start, and give it no path: the document's bytes go in through its standard input and pixels come back through its standard output.
  - Treat its answers as untrusted input, with the caps above.
  - It ends itself when a draw takes over 10 s or its memory passes 1 GiB over the document's size. The app stops waiting after 15 s, and kills it when the file leaves the stage, a gallery tile is dropped or the app quits. The gallery runs at most one for each thumbnail read at once.
  - This contains crashes, stalls and memory use. It is not an operating-system sandbox: the helper still runs with the user's own permissions.

### 6. Hardened, minimal networking
- **HTTPS-only remotely, no downgrades:** Every remote request uses `https://` and stays HTTPS across every redirect. Plain `http://` is allowed exclusively for loopback (`localhost`, `127.0.0.1`, `[::1]`) in tests and explicit local update feed overrides.
- **System trust store:** Verify TLS certificates through the operating system's certificate verifier (`platform-verifier`); never disable TLS verification or vendor unapproved root bundles.
- **Timeouts and zero telemetry:** Set explicit connect, read, and write timeouts on every request. Send no user, machine, or file identifiers; the update check sends only `strikebrain-viewer/<version>`.

### 7. Cryptographic verification of updates and models
- **Pinned model packs:** Every model URL, immutable HuggingFace commit revision, exact byte length, and SHA-256 digest is compiled into the signed app binary. Packs publish via atomic rename only after every asset passes full verification.
- **Update integrity (download + click-time TOCTOU defense):**
  - Reject drafts, pre-releases, tags with pre-release/build metadata, and release assets lacking a valid 64-hex-digit `sha256:` digest.
  - Stream-hash downloads against both expected byte length and SHA-256 digest, discarding anything partial or mismatched.
  - Re-hash downloaded/staged artifacts immediately before installing or opening them, closing TOCTOU tampering windows while files sit on disk.
- **Platform authenticity and anti-downgrade:**
  - **macOS:** Mount DMGs `-readonly -nobrowse -noautoopen` and always detach. Verify `codesign --verify --deep --strict` with a requirement matching Apple's anchor, the running app's bundle identifier, and its Team ID; verify Gatekeeper (`spctl --assess --type execute`); verify `CFBundleShortVersionString` equals the offered release (preventing rollback attacks). Re-verify immediately before swapping bundles.
  - **Windows:** Verify a `Valid` Authenticode signature whose certificate subject matches the running app's publisher (subject, not thumbprint, because Azure Artifact Signing rotates short-lived certificates).
  - **Linux:** Verify SHA-256 digest before handing the `.deb` to the system installer.
  - **Development / unsigned builds:** Never auto-install over themselves; open the release page only.
- **Sign every shipped binary:** Every packaged executable and runtime library — including bundled sidecars (`llama-server` and its shared libraries/DLLs) — must be signed with the release identity and verified by the release workflow before publication.

### 8. Supply chain and CI integrity
- **Dependency gates:** Commit `Cargo.lock`, enforce `cargo deny check` (RustSec advisories, strict reviewed license allowlist, unknown registries/git denied), enforce the 7-day publish-age cooldown in `.cargo/config.toml`, and fail on unused dependencies (`cargo shear`).
- **Workflow and release hardening:** Scan `.github/` with `zizmor --offline .github`; pin third-party Actions by commit SHA; restrict release signing to the protected `release` environment (macOS Developer ID + notarization stapled to both app and DMG; Windows Azure Artifact Signing via GitHub OIDC with no stored cloud password).
- **Auditable releases:** Build shipped binaries via `cargo auditable`, publish `SHA256SUMS`, and verify GitHub build attestations after publication.
- **Never delete security tests:** Keep every test that guards updater verification, link/path containment, symlink safety, TCC hygiene, or dependency/license policies — even if a refactor makes a check appear redundant.
