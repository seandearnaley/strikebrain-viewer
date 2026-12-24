//! The saved state: which folders were open and how they were seen, the
//! explorer's width, whether it was hidden, the window's bounds, and the
//! update settings: whether to check automatically, and when a check last
//! found the app up to date. One JSON file in the platform's config folder (on macOS
//! `~/Library/Application Support/ai.brainstrike.viewer/state.json`), read
//! once at launch and written in the background as the view changes.
//!
//! Each folder is saved by its canonical path, with its open folders and
//! checks relative to it, with `/` separators, so they outlive a tree's
//! ids; the file on the stage and the top row are saved by their paths on
//! disk. Checks are stored compactly: a folder whose every file is checked
//! is one entry. The file carries a schema version: version 1, from before
//! several folders, still loads, as one folder; a file that is missing,
//! unreadable, malformed or of another version is ignored and the app
//! starts fresh, keeping that file beside the one that replaces it. Writes
//! go to a temporary file, synced to disk, that is renamed over the old
//! one, so a reader never sees half a file.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash as _, Hasher as _};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use explorer::{KindFilter, SavedFolder, Sort, ViewSnapshot};
use gpui_kit::{Bounds, Pixels, WindowBounds, point, size};

use crate::search::{
    ComputeMode, MediaIndexing, ModelProfile, SearchMode, SeedPolarity, Sensitivity, VisionDetail,
};
use crate::state::{Launch, StageView};
use crate::theme::Appearance;

/// The bundle identifier. It also names the config folder on macOS.
pub const APP_ID: &str = "ai.brainstrike.viewer";

/// Overrides where the state file lives: a path to the file itself. For
/// running a build without touching the saved state of the installed app.
pub const STATE_FILE_VAR: &str = "STRIKEBRAIN_VIEWER_STATE";

/// How the explorer was seen: everything that is restored, by path. Each
/// folder's part is restored only when that folder opens again.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedView {
    /// Each folder, in the order added: its canonical path, open folders
    /// and checks.
    pub folders: Vec<SavedFolder>,
    /// Whether the files the ignore rules hide were listed.
    pub show_ignored: bool,
    /// The file on the stage, by its path on disk.
    pub current: Option<PathBuf>,
    /// The filter text.
    pub query: String,
    /// The filter kind.
    pub kind: KindFilter,
    /// The tree's sort.
    pub sort: Sort,
    /// The row at the top of the tree's scroll, by its path on disk.
    pub top_row: Option<PathBuf>,
    /// Which of the stage's views showed: the gallery or the file.
    pub view: StageView,
    /// The last layout used to browse folders.
    pub folder_layout: crate::FolderLayout,
    /// Preferred minimum width of gallery and folder tiles, in pixels.
    pub tile_size: Option<f32>,
    /// Preferred thumbnail aspect handling inside gallery and folder tiles.
    pub tile_crop: crate::TileCrop,
}

/// One persisted file seed inside a [`SavedSmartView`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSeed {
    /// Absolute path to the example file on disk.
    pub path: PathBuf,
    /// Positive (`+`) or negative (`−`) vector-algebra steering polarity.
    pub polarity: SeedPolarity,
}

/// One user-pinned Semantic Smart View shown in the sidebar (`STR-69`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SavedSmartView {
    /// Stable identifier within the saved list.
    pub id: String,
    /// User-visible label in the sidebar.
    pub name: String,
    /// Query text restored into Stage Search.
    pub query: String,
    /// Positive/negative example file seeds restored into Stage Search.
    pub seeds: Vec<SavedSeed>,
    /// Modality filter restored into Stage Search.
    pub kind: KindFilter,
    /// Optional folder scope (`None` = All Folders).
    pub scope: Option<PathBuf>,
    /// Match mode (`Hybrid`, `Semantic`, or `Exact`).
    pub mode: SearchMode,
    /// Semantic similarity threshold preset.
    pub sensitivity: Sensitivity,
}

impl SavedSmartView {
    /// Whether this smart view has at least query text or one file seed.
    #[must_use]
    pub fn has_criteria(&self) -> bool {
        !self.query.trim().is_empty() || !self.seeds.is_empty()
    }

    /// Whether two smart views capture the exact same search recipe (ignoring id and name).
    #[must_use]
    pub fn same_recipe(&self, other: &Self) -> bool {
        self.query == other.query
            && self.seeds == other.seeds
            && self.kind == other.kind
            && self.scope == other.scope
            && self.mode == other.mode
            && self.sensitivity == other.sensitivity
    }
}

/// Persisted few-shot Personal Concept linear probe (`STR-106`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SavedConcept {
    /// Stable identifier within the saved concept list.
    pub id: String,
    /// User-visible concept label.
    pub name: String,
    /// Positive example file paths.
    pub positives: Vec<PathBuf>,
    /// Negative example file paths.
    pub negatives: Vec<PathBuf>,
    /// Trained 256-dim linear probe weights.
    pub weights: Vec<f32>,
    /// Trained linear probe bias term.
    pub bias: f32,
}

impl SavedConcept {
    /// Whether this concept has at least one positive example.
    #[must_use]
    pub fn has_examples(&self) -> bool {
        !self.positives.is_empty()
    }
}

/// Where the window was, relative to the display it was on, and that
/// display's persistent identifier. Its bounds are what a window opens
/// with: the top-left corner of the frame and the size of the content,
/// title bar excluded.
#[derive(Clone, Debug, PartialEq)]
pub struct SavedWindow {
    /// Windowed, maximized or fullscreen, with the bounds to restore to.
    pub bounds: WindowBounds,
    /// The display's UUID, when the platform gives one.
    pub display: Option<String>,
}

/// Everything the state file holds. The default, no saved state, checks
/// for updates automatically.
#[derive(Clone, Debug, PartialEq)]
pub struct Saved {
    /// How the explorer was seen.
    pub view: SavedView,
    /// The explorer's width, in pixels.
    pub explorer_width: Option<f32>,
    /// Whether the explorer was hidden.
    pub explorer_hidden: bool,
    /// Where the window was.
    pub window: Option<SavedWindow>,
    /// Whether to check for updates automatically.
    pub check_updates: bool,
    /// Whether automatic content indexing has been turned off.
    pub indexing_paused: bool,
    /// Explicitly chosen semantic model precision profile (`None` = auto-resolve).
    pub model_profile: Option<ModelProfile>,
    /// Preferred hardware compute mode for local embeddings (`Auto` GPU or `Cpu`).
    pub compute_mode: ComputeMode,
    /// Whether multimodal media indexing (images, audio, video) is enabled.
    pub media_indexing: MediaIndexing,
    /// Vision soft-token budget for still images.
    pub vision_detail: VisionDetail,
    /// When a check last found the app up to date, in seconds since the Unix
    /// epoch; none once one finds an update.
    pub last_update_check: Option<u64>,
    /// The window's colour appearance preference.
    pub appearance: Appearance,
    /// Pinned semantic Smart Views shown in the sidebar (`STR-69`).
    pub smart_views: Vec<SavedSmartView>,
    /// Saved Personal Concepts (`STR-106`).
    pub concepts: Vec<SavedConcept>,
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            view: SavedView::default(),
            explorer_width: None,
            explorer_hidden: false,
            window: None,
            check_updates: true,
            indexing_paused: false,
            model_profile: None,
            compute_mode: ComputeMode::Auto,
            media_indexing: MediaIndexing::Enabled,
            vision_detail: VisionDetail::Balanced,
            last_update_check: None,
            appearance: Appearance::System,
            smart_views: Vec::new(),
            concepts: Vec::new(),
        }
    }
}

/// What a launch opens and what of the saved state applies to it.
#[derive(Debug)]
pub struct Plan {
    /// The folders to open, or nothing.
    pub launch: Launch,
    /// The saved view, when a folder opened was saved: with only the
    /// folders that open.
    pub view: Option<SavedView>,
    /// The preferred folder layout, including for newly opened folders.
    pub folder_layout: crate::FolderLayout,
    /// The preferred minimum tile width for gallery and folder grids.
    pub tile_size: Option<f32>,
    /// The preferred thumbnail crop mode for gallery and folder grids.
    pub tile_crop: crate::TileCrop,
    /// The explorer's saved width.
    pub explorer_width: Option<f32>,
    /// Whether the explorer was hidden.
    pub explorer_hidden: bool,
    /// The window's saved place.
    pub window: Option<SavedWindow>,
    /// Whether to check for updates automatically.
    pub check_updates: bool,
    /// Whether automatic content indexing has been turned off.
    pub indexing_paused: bool,
    /// Explicitly chosen semantic model precision profile (`None` = auto-resolve).
    pub model_profile: Option<ModelProfile>,
    /// Preferred hardware compute mode for local embeddings (`Auto` GPU or `Cpu`).
    pub compute_mode: ComputeMode,
    /// Whether multimodal media indexing (images, audio, video) is enabled.
    pub media_indexing: MediaIndexing,
    /// Vision soft-token budget for still images.
    pub vision_detail: VisionDetail,
    /// When a check last found the app up to date, in seconds since the Unix
    /// epoch; none once one finds an update.
    pub last_update_check: Option<u64>,
    /// The window's colour appearance preference.
    pub appearance: Appearance,
    /// Pinned semantic Smart Views restored into the sidebar.
    pub smart_views: Vec<SavedSmartView>,
    /// Saved Personal Concepts restored into the sidebar.
    pub concepts: Vec<SavedConcept>,
}

/// Decides what a launch opens. Folders from the command line open, or
/// with none the saved folders that still exist; files named open after
/// them. Each folder opening takes its saved view; one saved but gone is
/// dropped when none is named. The filter, the sort, Show ignored, the file
/// on the stage and the top row come back with any saved folder that opens.
/// The window, the explorer's width, whether it was hidden and the update
/// settings are restored either way. A file opens no folder: it shows in an open folder that
/// lists it, or as a row of its own, so it is passed on as it is.
/// Touches the disk: canonicalizing paths and asking what they are.
#[must_use]
pub fn plan_launch(paths: Vec<PathBuf>, saved: Option<Saved>) -> Plan {
    plan_launch_resolved(paths, saved).0
}

/// Runs [`plan_launch`] while also returning the resolved `(path, is_file)`
/// pairs so background launch planning avoids duplicate filesystem metadata calls.
#[must_use]
pub(crate) fn plan_launch_resolved(
    paths: Vec<PathBuf>,
    saved: Option<Saved>,
) -> (Plan, Vec<(PathBuf, bool)>) {
    let saved = saved.unwrap_or_default();
    let mut view = saved.view;
    let mut files = Vec::new();
    let mut folders = Vec::new();
    let mut resolved_files = Vec::new();
    let mut resolved_folders = Vec::new();
    for path in paths {
        match resolve_open_path(&path) {
            ResolvedOpen::Path(resolved) => {
                if resolved.is_file() {
                    resolved_files.push((resolved, true));
                    files.push(path);
                } else {
                    resolved_folders.push((resolved, false));
                    folders.push(path);
                }
            }
            ResolvedOpen::BrokenAlias { path: alias, .. } => {
                resolved_folders.push((alias, false));
                folders.push(path);
            }
        }
    }
    let (mut open, mut resolved_open): (Vec<PathBuf>, Vec<(PathBuf, bool)>) = if folders.is_empty()
    {
        view.folders.retain(|folder| folder.path.is_dir());
        let open: Vec<PathBuf> = view
            .folders
            .iter()
            .map(|folder| folder.path.clone())
            .collect();
        let resolved: Vec<(PathBuf, bool)> = open.iter().map(|p| (p.clone(), false)).collect();
        (open, resolved)
    } else {
        view.folders.retain(|folder| {
            resolved_folders
                .iter()
                .any(|(asked, _)| asked == &folder.path)
        });
        (folders, resolved_folders)
    };
    open.extend(files);
    resolved_open.extend(resolved_files);
    let plan = Plan {
        launch: if open.is_empty() {
            Launch::Empty
        } else {
            Launch::Folders(open)
        },
        folder_layout: view.folder_layout,
        tile_size: view.tile_size,
        tile_crop: view.tile_crop,
        view: (!view.folders.is_empty()).then_some(view),
        explorer_width: saved.explorer_width,
        explorer_hidden: saved.explorer_hidden,
        window: saved.window,
        check_updates: saved.check_updates,
        indexing_paused: saved.indexing_paused,
        model_profile: saved.model_profile,
        compute_mode: saved.compute_mode,
        media_indexing: saved.media_indexing,
        vision_detail: saved.vision_detail,
        last_update_check: saved.last_update_check,
        appearance: saved.appearance,
        smart_views: saved.smart_views,
        concepts: saved.concepts,
    };
    (plan, resolved_open)
}

/// Result of resolving an externally opened or dropped path (including macOS
/// Finder aliases).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ResolvedOpen {
    /// Canonical (or best-effort absolute) target path ready to open.
    Path(PathBuf),
    /// A macOS Finder alias whose target could not be resolved without UI or
    /// mounting volumes; keeps the alias's path and the OS error message.
    #[cfg_attr(
        not(target_os = "macos"),
        expect(dead_code, reason = "Finder aliases exist on macOS only")
    )]
    BrokenAlias { path: PathBuf, error: String },
}

/// Resolves an externally opened or dropped path (drop, Dock icon, Open With,
/// or command line), following macOS Finder aliases without showing UI or
/// mounting remote volumes (`STR-60`).
pub(crate) fn resolve_open_path(path: &Path) -> ResolvedOpen {
    #[cfg(target_os = "macos")]
    {
        if let Some(alias_result) = resolve_macos_alias(path) {
            return match alias_result {
                Ok(target) => ResolvedOpen::Path(resolve(&target)),
                Err(error) => ResolvedOpen::BrokenAlias {
                    path: resolve(path),
                    error,
                },
            };
        }
    }
    ResolvedOpen::Path(resolve(path))
}

#[cfg(target_os = "macos")]
fn resolve_macos_alias(path: &Path) -> Option<Result<PathBuf, String>> {
    use objc2_foundation::{NSString, NSURL, NSURLBookmarkResolutionOptions};

    // Only regular files can be Finder aliases; directories and symlinks are
    // handled directly by `resolve` / `explorer::canonical`.
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let path_str = path.to_str()?;
    let url = NSURL::fileURLWithPath(&NSString::from_str(path_str));
    let options =
        NSURLBookmarkResolutionOptions::WithoutUI | NSURLBookmarkResolutionOptions::WithoutMounting;
    match NSURL::URLByResolvingAliasFileAtURL_options_error(&url, options) {
        Ok(resolved_url) => {
            let resolved_str = resolved_url.path()?.to_string();
            let resolved_path = PathBuf::from(resolved_str);
            (resolved_path != path).then_some(Ok(resolved_path))
        }
        Err(err) => Some(Err(err.localizedDescription().to_string())),
    }
}

/// `path` made absolute and canonical as far as it exists: a folder that is
/// gone, or on a volume not mounted, keeps the place its nearest existing
/// parent resolves to, so it still matches the path it was saved under.
pub(crate) fn resolve(path: &Path) -> PathBuf {
    if let Ok(found) = explorer::canonical(path) {
        return found;
    }
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut rest = Vec::new();
    let mut at = absolute.as_path();
    while let (Some(parent), Some(name)) = (at.parent(), at.file_name()) {
        rest.push(name);
        if let Ok(found) = explorer::canonical(parent) {
            return rest.iter().rev().fold(found, |path, name| path.join(name));
        }
        at = parent;
    }
    absolute
}

/// `bounds` moved and, if need be, shrunk to lie inside `area`.
#[must_use]
pub fn fit(bounds: Bounds<Pixels>, area: Bounds<Pixels>) -> Bounds<Pixels> {
    let width = bounds.size.width.min(area.size.width);
    let height = bounds.size.height.min(area.size.height);
    let x = bounds
        .origin
        .x
        .clamp(area.origin.x, area.origin.x + area.size.width - width);
    let y = bounds
        .origin
        .y
        .clamp(area.origin.y, area.origin.y + area.size.height - height);
    Bounds::new(point(x, y), size(width, height))
}

/// The state of the view, copied out on the UI thread; [`Snapshot::saved`]
/// names its paths, which can take a while, anywhere.
#[derive(Debug)]
pub(crate) struct Snapshot {
    pub(crate) view: SnapshotView,
    pub(crate) explorer_width: Option<f32>,
    pub(crate) explorer_hidden: bool,
    pub(crate) window: Option<SavedWindow>,
    pub(crate) check_updates: bool,
    pub(crate) indexing_paused: bool,
    pub(crate) model_profile: Option<ModelProfile>,
    pub(crate) compute_mode: ComputeMode,
    pub(crate) media_indexing: MediaIndexing,
    pub(crate) vision_detail: VisionDetail,
    pub(crate) last_update_check: Option<u64>,
    pub(crate) appearance: Appearance,
    pub(crate) smart_views: Vec<SavedSmartView>,
    pub(crate) concepts: Vec<SavedConcept>,
}

/// The view in a [`Snapshot`].
#[derive(Clone, Debug)]
pub(crate) struct SnapshotView {
    /// The tree on screen, its folders' open folders and checks still to
    /// be named.
    pub(crate) live: Option<ViewSnapshot>,
    /// Every folder, in order.
    pub(crate) folders: Vec<FolderSnapshot>,
    /// The rest of the view, its `folders` left empty.
    pub(crate) rest: SavedView,
}

/// One folder of a [`SnapshotView`].
#[derive(Clone, Debug)]
pub(crate) enum FolderSnapshot {
    /// On screen: its part of the tree, named from the live snapshot.
    Live(PathBuf),
    /// Not on screen as it was seen: the saved view waiting for its scan,
    /// or the view it had when it could last be read.
    Waiting(SavedFolder),
}

impl SnapshotView {
    /// The view with every folder named. Costs a path per entry, so the UI
    /// thread calls it only where that is rare.
    pub(crate) fn named(self) -> SavedView {
        let mut live = self.live.map_or_else(Vec::new, |live| live.folders());
        let folders = self
            .folders
            .into_iter()
            .map(|folder| match folder {
                FolderSnapshot::Live(path) => {
                    match live.iter().position(|named| named.path == path) {
                        Some(at) => live.swap_remove(at),
                        None => SavedFolder {
                            path,
                            ..SavedFolder::default()
                        },
                    }
                }
                FolderSnapshot::Waiting(saved) => saved,
            })
            .collect();
        SavedView {
            folders,
            ..self.rest
        }
    }
}

impl Snapshot {
    /// The state to write, with every folder named.
    pub(crate) fn saved(self) -> Saved {
        Saved {
            view: self.view.named(),
            explorer_width: self.explorer_width,
            explorer_hidden: self.explorer_hidden,
            window: self.window,
            check_updates: self.check_updates,
            indexing_paused: self.indexing_paused,
            model_profile: self.model_profile,
            compute_mode: self.compute_mode,
            media_indexing: self.media_indexing,
            vision_detail: self.vision_detail,
            last_update_check: self.last_update_check,
            appearance: self.appearance,
            smart_views: self.smart_views,
            concepts: self.concepts,
        }
    }
}

/// The state file: reads it, and writes it so that saves started in order
/// land in order and an unchanged state is not written again. Clones share
/// that bookkeeping.
#[derive(Clone, Debug)]
pub struct StateStore {
    path: PathBuf,
    written: Arc<Mutex<Written>>,
    pub(crate) scan_cache: PathBuf,
    pub(crate) search_dir: PathBuf,
    pub(crate) thumbnail_cache: PathBuf,
}

/// What the store last wrote.
#[derive(Debug, Default)]
struct Written {
    /// The ticket of the last save written or skipped as unchanged.
    ticket: u64,
    /// The next ticket to hand out.
    next: u64,
    /// A hash of the bytes last written or read.
    hash: Option<u64>,
    baseline: Option<Saved>,
    /// The file there holds something the last load could not use: a newer
    /// build's state, or a damaged one. It is kept, not written over.
    unusable: bool,
}

impl StateStore {
    /// The state file at `path`. Tests point this at a temporary folder.
    #[must_use]
    pub fn at(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        Self {
            search_dir: path.with_added_extension("content-search"),
            scan_cache: path.with_added_extension("smb-listings-v1"),
            thumbnail_cache: path.with_added_extension("thumbnails"),
            path,
            written: Arc::default(),
        }
    }

    /// The state file in the platform's config folder, or where
    /// [`STATE_FILE_VAR`] says. `None` when the platform has no home folder.
    #[must_use]
    pub fn in_config_dir() -> Option<Self> {
        if let Some(path) = std::env::var_os(STATE_FILE_VAR).filter(|path| !path.is_empty()) {
            return Some(Self::at(path));
        }
        project_dirs().map(|dirs| Self {
            search_dir: dirs.data_local_dir().join("content-search"),
            scan_cache: dirs.cache_dir().join("smb-listings-v1"),
            thumbnail_cache: dirs.cache_dir().join("thumbnails"),
            ..Self::at(dirs.config_dir().join("state.json"))
        })
    }

    /// Where the file is.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The temporary file a write goes to before it is renamed over the
    /// state file: beside it, named for this process.
    fn temporary(&self) -> PathBuf {
        let folder = self.path.parent().unwrap_or(Path::new("."));
        folder.join(format!(".state.json.{}.tmp", std::process::id()))
    }

    fn lock_file(&self) -> PathBuf {
        let folder = self.path.parent().unwrap_or(Path::new("."));
        folder.join(".state.json.lock")
    }

    /// Where a state file that could not be used goes: beside it, in place
    /// of one kept earlier.
    fn backup(&self) -> PathBuf {
        self.path.with_added_extension("bak")
    }

    /// The files this store writes: the state file, its temporary name and
    /// its backup.
    pub(crate) fn own_files(&self) -> Vec<PathBuf> {
        vec![
            self.path.clone(),
            self.temporary(),
            self.backup(),
            self.lock_file(),
        ]
    }

    /// The saved state, or `None` if there is none usable: missing,
    /// unreadable, malformed, or of another version. The next write keeps
    /// a file that is there and could not be used.
    #[must_use]
    pub fn load(&self) -> Option<Saved> {
        let bytes = fs::read(&self.path).ok();
        let saved = bytes.as_deref().and_then(decode);
        let mut written = self.lock();
        if let Some(decoded) = &saved {
            written.hash = bytes.as_deref().map(hash);
            written.baseline = Some(decoded.clone());
        }
        // A folder named by mistake is not moved, and an empty file has
        // nothing to keep.
        written.unusable = saved.is_none()
            && fs::metadata(&self.path).is_ok_and(|file| file.is_file() && file.len() > 0);
        saved
    }

    /// A ticket for a save about to be taken: saves are written only in
    /// the order their tickets were handed out. Take it on the UI thread
    /// when the snapshot is taken.
    pub(crate) fn ticket(&self) -> u64 {
        let mut written = self.lock();
        written.next += 1;
        written.next
    }

    /// Writes `saved` unless a later save already landed or the file
    /// already holds the same bytes. Returns whether it wrote. Call it off
    /// the UI thread.
    ///
    /// # Errors
    ///
    /// If the folder cannot be made, the file cannot be written, or one that
    /// could not be used cannot be kept: it then stays where it is.
    pub(crate) fn write(&self, ticket: u64, saved: &Saved) -> io::Result<bool> {
        // Held while writing, so two saves never interleave on disk.
        let mut written = self.lock();
        if ticket <= written.ticket {
            return Ok(false);
        }
        written.ticket = ticket;
        let local_bytes = encode(saved)?;
        let local_hash = hash(&local_bytes);
        if written.hash == Some(local_hash) {
            return Ok(false);
        }
        let folder = self.path.parent().unwrap_or(Path::new("."));
        fs::create_dir_all(folder)?;
        let _file_lock = lock_state_file(&self.lock_file())?;

        let disk_bytes = fs::read(&self.path).ok();
        let disk_hash = disk_bytes.as_deref().map(hash);
        let (final_saved, bytes, final_hash) = if disk_hash != written.hash
            && let Some(disk_saved) = disk_bytes.as_deref().and_then(decode)
        {
            written.unusable = false;
            let merged = merge_concurrent(written.baseline.as_ref(), &disk_saved, saved);
            let merged_bytes = encode(&merged)?;
            let merged_hash = hash(&merged_bytes);
            if Some(merged_hash) == disk_hash {
                written.hash = Some(merged_hash);
                written.baseline = Some(merged);
                return Ok(false);
            }
            (merged, merged_bytes, merged_hash)
        } else {
            (saved.clone(), local_bytes, local_hash)
        };

        let temporary = self.temporary();
        // On disk before the rename, so a crash leaves the old file or the
        // new one, never an empty one; on failure, no stray temporary file.
        let replaced = write_synced(&temporary, &bytes)
            .and_then(|()| self.keep_unusable(&mut written))
            .and_then(|()| fs::rename(&temporary, &self.path));
        if let Err(err) = replaced {
            let _removed = fs::remove_file(&temporary);
            return Err(err);
        }
        written.hash = Some(final_hash);
        written.baseline = Some(final_saved);
        Ok(true)
    }

    /// Moves the state file aside if it could not be used.
    fn keep_unusable(&self, written: &mut Written) -> io::Result<()> {
        if written.unusable {
            match fs::rename(&self.path, self.backup()) {
                // Removed since: nothing to keep.
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                moved => moved?,
            }
            written.unusable = false;
        }
        Ok(())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Written> {
        self.written.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn lock_state_file(path: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

fn pick_field<T: PartialEq + Clone>(base: &T, disk: &T, local: &T) -> T {
    if local == base {
        disk.clone()
    } else {
        local.clone()
    }
}

fn merge_keyed<T, K>(base: &[T], disk: &[T], local: &[T], key: impl Fn(&T) -> &K) -> Vec<T>
where
    T: PartialEq + Clone,
    K: Eq + ?Sized,
{
    if local == base {
        return disk.to_vec();
    }
    if disk == base {
        return local.to_vec();
    }
    let mut merged = Vec::with_capacity(disk.len() + local.len());
    for d in disk {
        let dk = key(d);
        if let Some(l) = local.iter().find(|l| key(l) == dk) {
            let chosen = match base.iter().find(|b| key(b) == dk) {
                Some(b) if b == l => d,
                _ => l,
            };
            merged.push(chosen.clone());
        } else if !base.iter().any(|b| key(b) == dk) {
            merged.push(d.clone());
        }
    }
    for l in local {
        let lk = key(l);
        if !merged.iter().any(|m| key(m) == lk) {
            merged.push(l.clone());
        }
    }
    merged
}

fn merge_concurrent(baseline: Option<&Saved>, disk: &Saved, local: &Saved) -> Saved {
    let default_base = Saved::default();
    let base = baseline.unwrap_or(&default_base);
    let view = SavedView {
        folders: merge_keyed(
            &base.view.folders,
            &disk.view.folders,
            &local.view.folders,
            |f| f.path.as_path(),
        ),
        show_ignored: pick_field(
            &base.view.show_ignored,
            &disk.view.show_ignored,
            &local.view.show_ignored,
        ),
        current: pick_field(&base.view.current, &disk.view.current, &local.view.current),
        query: pick_field(&base.view.query, &disk.view.query, &local.view.query),
        kind: pick_field(&base.view.kind, &disk.view.kind, &local.view.kind),
        sort: pick_field(&base.view.sort, &disk.view.sort, &local.view.sort),
        top_row: pick_field(&base.view.top_row, &disk.view.top_row, &local.view.top_row),
        view: pick_field(&base.view.view, &disk.view.view, &local.view.view),
        folder_layout: pick_field(
            &base.view.folder_layout,
            &disk.view.folder_layout,
            &local.view.folder_layout,
        ),
        tile_size: pick_field(
            &base.view.tile_size,
            &disk.view.tile_size,
            &local.view.tile_size,
        ),
        tile_crop: pick_field(
            &base.view.tile_crop,
            &disk.view.tile_crop,
            &local.view.tile_crop,
        ),
    };
    Saved {
        view,
        explorer_width: pick_field(
            &base.explorer_width,
            &disk.explorer_width,
            &local.explorer_width,
        ),
        explorer_hidden: pick_field(
            &base.explorer_hidden,
            &disk.explorer_hidden,
            &local.explorer_hidden,
        ),
        window: pick_field(&base.window, &disk.window, &local.window),
        check_updates: pick_field(
            &base.check_updates,
            &disk.check_updates,
            &local.check_updates,
        ),
        indexing_paused: pick_field(
            &base.indexing_paused,
            &disk.indexing_paused,
            &local.indexing_paused,
        ),
        model_profile: pick_field(
            &base.model_profile,
            &disk.model_profile,
            &local.model_profile,
        ),
        compute_mode: pick_field(&base.compute_mode, &disk.compute_mode, &local.compute_mode),
        media_indexing: pick_field(
            &base.media_indexing,
            &disk.media_indexing,
            &local.media_indexing,
        ),
        vision_detail: pick_field(
            &base.vision_detail,
            &disk.vision_detail,
            &local.vision_detail,
        ),
        last_update_check: pick_field(
            &base.last_update_check,
            &disk.last_update_check,
            &local.last_update_check,
        ),
        appearance: pick_field(&base.appearance, &disk.appearance, &local.appearance),
        smart_views: merge_keyed(
            &base.smart_views,
            &disk.smart_views,
            &local.smart_views,
            |sv| sv.id.as_str(),
        ),
        concepts: merge_keyed(&base.concepts, &disk.concepts, &local.concepts, |c| {
            c.id.as_str()
        }),
    }
}

/// Writes `bytes` to a new file at `path` and waits until they are on disk.
fn write_synced(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// The platform's folders for the app, named for [`APP_ID`]. `None` when
/// the platform has no home folder.
pub(crate) fn project_dirs() -> Option<directories::ProjectDirs> {
    let (qualifier, organization, application) = split_app_id();
    directories::ProjectDirs::from(qualifier, organization, application)
}

/// [`APP_ID`] split into the parts `directories` joins again on macOS.
fn split_app_id() -> (&'static str, &'static str, &'static str) {
    let mut parts = APP_ID.splitn(3, '.');
    let mut next = || parts.next().expect("the app id has three parts");
    (next(), next(), next())
}

fn hash(bytes: &[u8]) -> u64 {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

mod format;

use format::{decode, encode};

#[cfg(test)]
mod tests;
