mod history;
mod platform;

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub(crate) use history::{TrashedEntry, UndoEntry, UndoFailure, UndoId, UndoOutcome, UndoStack};
pub(crate) use platform::{copy_path, move_path, write_os_clipboard_files};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum TrashBackend {
    #[default]
    Unavailable,
    Directory(PathBuf),
    System,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ClipboardBackend {
    #[default]
    InMemory,
    System,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FileClipboardOp {
    Copy,
    Cut,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileClipboard {
    pub(crate) op: FileClipboardOp,
    pub(crate) paths: Vec<PathBuf>,
    cut_set: HashSet<PathBuf>,
    os_snapshot: Option<Vec<PathBuf>>,
    generation: u64,
}

impl FileClipboard {
    #[must_use]
    pub(crate) fn new(
        op: FileClipboardOp,
        paths: &[PathBuf],
        os_snapshot: Option<Vec<PathBuf>>,
        generation: u64,
    ) -> Self {
        let deduped = dedup_paths_lexical(paths);
        let cut_set = if op == FileClipboardOp::Cut {
            deduped.iter().cloned().collect()
        } else {
            HashSet::new()
        };
        Self {
            op,
            paths: deduped,
            cut_set,
            os_snapshot,
            generation,
        }
    }

    #[must_use]
    pub(crate) const fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub(crate) fn os_snapshot(&self) -> Option<&[PathBuf]> {
        self.os_snapshot.as_deref()
    }

    #[must_use]
    pub(crate) fn is_cut(&self, path: &Path) -> bool {
        self.op == FileClipboardOp::Cut && self.cut_set.contains(path)
    }

    #[must_use]
    pub(crate) fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    #[must_use]
    pub(crate) fn with_only(self, left: &[PathBuf]) -> Option<Self> {
        let clip = Self::new(self.op, left, self.os_snapshot, self.generation);
        (!clip.is_empty()).then_some(clip)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConflictPolicy {
    Fail,
    KeepBoth,
    Replace,
    Skip,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FileOpError {
    InvalidName(String),
    SelfNesting(PathBuf),
    HoldsSource(PathBuf),
    AlreadyExists(PathBuf),
    NotFound(PathBuf),
    StillInTrash(PathBuf),
    OriginalLeft(PathBuf),
    EarlierInTrash { path: PathBuf, after: Box<Self> },
    TrashUnavailable { paths: Vec<PathBuf>, reason: String },
    Io { path: PathBuf, message: String },
}

impl fmt::Display for FileOpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName(reason) => write!(f, "Invalid name: {reason}"),
            Self::SelfNesting(path) => {
                write!(f, "Cannot place '{}' inside itself", display_name(path))
            }
            Self::HoldsSource(path) => {
                write!(
                    f,
                    "Cannot replace '{}' with an item inside it",
                    display_name(path)
                )
            }
            Self::AlreadyExists(path) => {
                write!(f, "'{}' already exists", display_name(path))
            }
            Self::NotFound(path) => write!(f, "'{}' no longer exists", display_name(path)),
            Self::OriginalLeft(path) => write!(
                f,
                "'{}' was copied, but the original could not be removed",
                display_name(path)
            ),
            Self::StillInTrash(path) => {
                write!(f, "'{}' is still in the Trash", display_name(path))
            }
            Self::EarlierInTrash { path, after } => {
                let name = display_name(path);
                write!(f, "{after}. The earlier '{name}' is still in the Trash")
            }
            Self::TrashUnavailable { reason, .. } => {
                write!(f, "Trash is unavailable: {reason}")
            }
            Self::Io { path, message } => {
                write!(f, "'{}': {message}", display_name(path))
            }
        }
    }
}

impl std::error::Error for FileOpError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CopyOutcome {
    pub(crate) created: Vec<PathBuf>,
    pub(crate) undo: Option<UndoEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MoveOutcome {
    pub(crate) moved: Vec<(PathBuf, PathBuf)>,
    pub(crate) undo: Option<UndoEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TransferError<T> {
    pub(crate) error: FileOpError,
    pub(crate) partial: T,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenameOutcome {
    pub(crate) from: PathBuf,
    pub(crate) to: PathBuf,
    pub(crate) undo: UndoEntry,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrashOutcome {
    pub(crate) entries: Vec<TrashedEntry>,
    pub(crate) undo: Option<UndoEntry>,
}

const MAX_ENTRY_NAME_BYTES: usize = 255;

const WINDOWS_RESERVED_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

pub(crate) fn validate_entry_name(name: &str) -> Result<&str, FileOpError> {
    if name.is_empty() || name.trim().is_empty() {
        return Err(FileOpError::InvalidName("Name cannot be empty".to_owned()));
    }
    if name == "." || name == ".." {
        return Err(FileOpError::InvalidName(
            "Name cannot be '.' or '..'".to_owned(),
        ));
    }
    if name.len() > MAX_ENTRY_NAME_BYTES {
        return Err(FileOpError::InvalidName(
            "Name is longer than 255 bytes".to_owned(),
        ));
    }
    if name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(FileOpError::InvalidName(
            "Name cannot contain path separators".to_owned(),
        ));
    }
    if name.chars().any(char::is_control) {
        return Err(FileOpError::InvalidName(
            "Name cannot contain control characters".to_owned(),
        ));
    }
    if name.ends_with(' ') || name.ends_with('.') {
        return Err(FileOpError::InvalidName(
            "Name cannot end with a space or period".to_owned(),
        ));
    }
    let stem = name.split('.').next().unwrap_or(name);
    if WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved| stem.eq_ignore_ascii_case(reserved))
    {
        return Err(FileOpError::InvalidName(format!(
            "'{name}' is a reserved system name"
        )));
    }
    Ok(name)
}

#[must_use]
pub(crate) fn stem_selection_end(name: &str, is_dir: bool) -> usize {
    if is_dir {
        return name.len();
    }
    match name.rsplit_once('.') {
        Some((stem, _)) if !stem.is_empty() => stem.len(),
        _ => name.len(),
    }
}

#[must_use]
pub(crate) fn split_stem_and_ext(name: &str, is_dir: bool) -> (&str, &str) {
    let end = stem_selection_end(name, is_dir);
    name.split_at(end)
}

#[must_use]
pub(crate) fn path_exists_no_follow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

#[must_use]
pub(crate) fn display_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into(),
    )
}

fn dedup_paths_lexical(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut unique = Vec::with_capacity(paths.len());
    let mut seen = HashSet::with_capacity(paths.len());
    for path in paths {
        if path.is_absolute() && seen.insert(path.clone()) {
            unique.push(path.clone());
        }
    }
    if unique.len() <= 1 {
        return unique;
    }
    let mut sorted = unique.clone();
    sorted.sort();
    let mut kept_set = HashSet::with_capacity(sorted.len());
    let mut last_kept: Option<&Path> = None;
    for path in &sorted {
        if last_kept.is_some_and(|ancestor| path.starts_with(ancestor)) {
            continue;
        }
        kept_set.insert(path.as_path());
        last_kept = Some(path.as_path());
    }
    unique
        .into_iter()
        .filter(|path| kept_set.contains(path.as_path()))
        .collect()
}

#[must_use]
pub(crate) fn dedup_top_level(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut unique = Vec::with_capacity(paths.len());
    let mut seen = HashSet::with_capacity(paths.len());
    for path in paths {
        if path.is_absolute() && seen.insert(path.clone()) {
            unique.push(path.clone());
        }
    }
    if unique.len() <= 1 {
        return unique;
    }
    let real_dirs: HashSet<&Path> = unique
        .iter()
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir()))
        .map(PathBuf::as_path)
        .collect();
    if real_dirs.is_empty() {
        return unique;
    }
    let kept: Vec<PathBuf> = unique
        .iter()
        .filter(|path| {
            !path
                .ancestors()
                .skip(1)
                .any(|ancestor| real_dirs.contains(ancestor))
        })
        .cloned()
        .collect();
    kept
}

#[must_use]
pub(crate) fn is_same_or_descendant(ancestor: &Path, candidate: &Path) -> bool {
    if candidate == ancestor || candidate.starts_with(ancestor) {
        return true;
    }
    let ancestor_is_dir =
        fs::symlink_metadata(ancestor).is_ok_and(|meta| meta.file_type().is_dir());
    if !ancestor_is_dir {
        return false;
    }
    let Ok(canon_ancestor) = explorer::canonical(ancestor) else {
        return false;
    };
    let Ok(canon_candidate) = explorer::canonical(candidate) else {
        return false;
    };
    canon_candidate == canon_ancestor || canon_candidate.starts_with(&canon_ancestor)
}

#[must_use]
pub(crate) fn unique_copy_path(dest_dir: &Path, file_name: &OsStr, is_dir: bool) -> PathBuf {
    let name = file_name.to_string_lossy();
    let (stem, ext) = split_stem_and_ext(&name, is_dir);
    let first = dest_dir.join(format!("{stem} copy{ext}"));
    if !path_exists_no_follow(&first) {
        return first;
    }
    for n in 2_u32.. {
        let candidate = dest_dir.join(format!("{stem} copy {n}{ext}"));
        if !path_exists_no_follow(&candidate) {
            return candidate;
        }
    }
    dest_dir.join(format!("{stem} copy{ext}"))
}

#[must_use]
pub(crate) fn unique_new_folder_name(dest_dir: &Path, base: &str) -> String {
    if !path_exists_no_follow(&dest_dir.join(base)) {
        return base.to_owned();
    }
    for n in 2_u32.. {
        let candidate = format!("{base} {n}");
        if !path_exists_no_follow(&dest_dir.join(&candidate)) {
            return candidate;
        }
    }
    base.to_owned()
}

fn name_collision_key(name: &OsStr) -> String {
    if cfg!(any(target_os = "macos", windows)) {
        name.to_string_lossy().to_lowercase()
    } else {
        name.to_string_lossy().into_owned()
    }
}

#[must_use]
pub(crate) fn detect_conflicts(
    sources: &[PathBuf],
    dest_dir: &Path,
    is_move: bool,
) -> Vec<PathBuf> {
    let sources = dedup_top_level(sources);
    let mut conflicts = Vec::new();
    let mut planned = HashSet::with_capacity(sources.len());
    let mut seen_conflict = HashSet::new();
    for src in sources {
        let Some(name) = src.file_name() else {
            continue;
        };
        let same_parent = same_directory(src.parent(), dest_dir);
        if same_parent {
            continue;
        }
        let target = dest_dir.join(name);
        let key = name_collision_key(name);
        let batch_dup = !planned.insert(key);
        let disk_dup = path_exists_no_follow(&target) && !(is_move && target == src);
        if (disk_dup || batch_dup) && seen_conflict.insert(target.clone()) {
            conflicts.push(target);
        }
    }
    conflicts
}

pub(crate) fn copy_entries(
    sources: &[PathBuf],
    dest_dir: &Path,
    policy: ConflictPolicy,
    trash_backend: &TrashBackend,
) -> Result<CopyOutcome, Box<TransferError<CopyOutcome>>> {
    let finish_copy = |created: Vec<PathBuf>, replaced: Vec<TrashedEntry>| {
        let undo = (!created.is_empty() || !replaced.is_empty()).then(|| UndoEntry::Copied {
            created: created.clone(),
            replaced,
        });
        CopyOutcome { created, undo }
    };
    if let Err(error) = ensure_directory(dest_dir) {
        return Err(Box::new(TransferError {
            error,
            partial: finish_copy(Vec::new(), Vec::new()),
        }));
    }
    let sources = dedup_top_level(sources);
    let mut created = Vec::new();
    let mut replaced = Vec::new();
    let mut written_keys = HashSet::with_capacity(sources.len());
    for (index, src) in sources.iter().enumerate() {
        let meta = match fs::symlink_metadata(src) {
            Ok(meta) => meta,
            Err(err) => {
                return Err(Box::new(TransferError {
                    error: map_io_error(src, &err),
                    partial: finish_copy(created, replaced),
                }));
            }
        };
        let is_dir = meta.file_type().is_dir();
        if is_dir && is_same_or_descendant(src, dest_dir) {
            return Err(Box::new(TransferError {
                error: FileOpError::SelfNesting(src.clone()),
                partial: finish_copy(created, replaced),
            }));
        }
        let Some(name) = src.file_name() else {
            return Err(Box::new(TransferError {
                error: FileOpError::InvalidName("Missing file name".to_owned()),
                partial: finish_copy(created, replaced),
            }));
        };
        let same_parent = same_directory(src.parent(), dest_dir);
        let key = name_collision_key(name);
        let mut put_aside = None;
        let target = if same_parent {
            unique_copy_path(dest_dir, name, is_dir)
        } else {
            let direct = dest_dir.join(name);
            let written_here = written_keys.contains(&key);
            if path_exists_no_follow(&direct) || written_here {
                match policy {
                    ConflictPolicy::Fail => {
                        return Err(Box::new(TransferError {
                            error: FileOpError::AlreadyExists(direct),
                            partial: finish_copy(created, replaced),
                        }));
                    }
                    ConflictPolicy::Skip => continue,
                    ConflictPolicy::Replace if !written_here => {
                        match put_aside_for(&sources[index..], &direct, trash_backend) {
                            Ok(trashed) => {
                                put_aside = Some(trashed);
                                direct
                            }
                            Err(error) => {
                                return Err(Box::new(TransferError {
                                    error,
                                    partial: finish_copy(created, replaced),
                                }));
                            }
                        }
                    }
                    ConflictPolicy::KeepBoth | ConflictPolicy::Replace => {
                        unique_copy_path(dest_dir, name, is_dir)
                    }
                }
            } else {
                direct
            }
        };
        if let Err(error) = copy_path(src, &target) {
            if !matches!(error, FileOpError::AlreadyExists(_))
                && path_exists_no_follow(&target)
                && remove_path_no_follow(&target).is_err()
            {
                created.push(target);
            }
            let error = undo_put_aside(put_aside, error, &mut replaced);
            return Err(Box::new(TransferError {
                error,
                partial: finish_copy(created, replaced),
            }));
        }
        if let Some(target_name) = target.file_name() {
            written_keys.insert(name_collision_key(target_name));
        }
        replaced.extend(put_aside);
        created.push(target);
    }
    Ok(finish_copy(created, replaced))
}

fn put_aside_for(
    sources: &[PathBuf],
    target: &Path,
    trash_backend: &TrashBackend,
) -> Result<TrashedEntry, FileOpError> {
    if sources.iter().any(|src| is_same_or_descendant(target, src)) {
        return Err(FileOpError::HoldsSource(target.to_path_buf()));
    }
    trash_one(target, trash_backend)
}

fn undo_put_aside(
    put_aside: Option<TrashedEntry>,
    error: FileOpError,
    replaced: &mut Vec<TrashedEntry>,
) -> FileOpError {
    let Some(entry) = put_aside.filter(|entry| history::put_back(entry).is_err()) else {
        return error;
    };
    let path = entry.original.clone();
    if !entry.is_lost() && !path_exists_no_follow(&path) {
        replaced.push(entry);
    }
    FileOpError::EarlierInTrash {
        path,
        after: Box::new(error),
    }
}

pub(crate) fn move_entries(
    sources: &[PathBuf],
    dest_dir: &Path,
    policy: ConflictPolicy,
    trash_backend: &TrashBackend,
) -> Result<MoveOutcome, Box<TransferError<MoveOutcome>>> {
    let finish_move = |moved: Vec<(PathBuf, PathBuf)>, replaced: Vec<TrashedEntry>| {
        let undo = (!moved.is_empty() || !replaced.is_empty()).then(|| UndoEntry::Moved {
            pairs: moved.clone(),
            replaced,
        });
        MoveOutcome { moved, undo }
    };
    if let Err(error) = ensure_directory(dest_dir) {
        return Err(Box::new(TransferError {
            error,
            partial: finish_move(Vec::new(), Vec::new()),
        }));
    }
    let sources = dedup_top_level(sources);
    let mut moved = Vec::new();
    let mut replaced = Vec::new();
    let mut written_keys = HashSet::with_capacity(sources.len());
    for (index, src) in sources.iter().enumerate() {
        let meta = match fs::symlink_metadata(src) {
            Ok(meta) => meta,
            Err(err) => {
                return Err(Box::new(TransferError {
                    error: map_io_error(src, &err),
                    partial: finish_move(moved, replaced),
                }));
            }
        };
        let is_dir = meta.file_type().is_dir();
        if is_dir && is_same_or_descendant(src, dest_dir) {
            return Err(Box::new(TransferError {
                error: FileOpError::SelfNesting(src.clone()),
                partial: finish_move(moved, replaced),
            }));
        }
        let Some(name) = src.file_name() else {
            return Err(Box::new(TransferError {
                error: FileOpError::InvalidName("Missing file name".to_owned()),
                partial: finish_move(moved, replaced),
            }));
        };
        if same_directory(src.parent(), dest_dir) {
            continue;
        }
        let direct = dest_dir.join(name);
        let key = name_collision_key(name);
        let written_here = written_keys.contains(&key);
        let mut put_aside = None;
        let target = if path_exists_no_follow(&direct) || written_here {
            match policy {
                ConflictPolicy::Fail => {
                    return Err(Box::new(TransferError {
                        error: FileOpError::AlreadyExists(direct),
                        partial: finish_move(moved, replaced),
                    }));
                }
                ConflictPolicy::Skip => continue,
                ConflictPolicy::Replace if !written_here => {
                    match put_aside_for(&sources[index..], &direct, trash_backend) {
                        Ok(trashed) => {
                            put_aside = Some(trashed);
                            direct
                        }
                        Err(error) => {
                            return Err(Box::new(TransferError {
                                error,
                                partial: finish_move(moved, replaced),
                            }));
                        }
                    }
                }
                ConflictPolicy::KeepBoth | ConflictPolicy::Replace => {
                    unique_copy_path(dest_dir, name, is_dir)
                }
            }
        } else {
            direct
        };
        if let Err(error) = move_path(src, &target) {
            let error = undo_put_aside(put_aside, error, &mut replaced);
            return Err(Box::new(TransferError {
                error,
                partial: finish_move(moved, replaced),
            }));
        }
        if let Some(target_name) = target.file_name() {
            written_keys.insert(name_collision_key(target_name));
        }
        replaced.extend(put_aside);
        moved.push((src.clone(), target));
    }
    Ok(finish_move(moved, replaced))
}

pub(crate) fn rename_entry(path: &Path, new_name: &str) -> Result<RenameOutcome, FileOpError> {
    let valid = validate_entry_name(new_name)?;
    fs::symlink_metadata(path).map_err(|err| map_io_error(path, &err))?;
    let Some(parent) = path.parent() else {
        return Err(FileOpError::InvalidName(
            "Cannot rename a filesystem root".to_owned(),
        ));
    };
    let target = parent.join(valid);
    if path.file_name() == Some(OsStr::new(valid)) {
        return Ok(RenameOutcome {
            from: path.to_path_buf(),
            to: target.clone(),
            undo: UndoEntry::Renamed {
                from: path.to_path_buf(),
                to: target,
            },
        });
    }
    if rename_collides(path, &target) {
        return Err(FileOpError::AlreadyExists(target));
    }
    fs::rename(path, &target).map_err(|err| map_io_error(path, &err))?;
    Ok(RenameOutcome {
        from: path.to_path_buf(),
        to: target.clone(),
        undo: UndoEntry::Renamed {
            from: path.to_path_buf(),
            to: target,
        },
    })
}

pub(crate) fn create_folder(
    parent: &Path,
    name: &str,
) -> Result<(PathBuf, UndoEntry), FileOpError> {
    ensure_directory(parent)?;
    let valid = validate_entry_name(name)?;
    let target = parent.join(valid);
    if path_exists_no_follow(&target) {
        return Err(FileOpError::AlreadyExists(target));
    }
    fs::create_dir(&target).map_err(|err| map_io_error(&target, &err))?;
    Ok((target.clone(), UndoEntry::CreatedFolder { path: target }))
}

pub(crate) fn trash_entries(
    paths: &[PathBuf],
    backend: &TrashBackend,
) -> Result<TrashOutcome, Box<TransferError<TrashOutcome>>> {
    let finish_trash = |entries: Vec<TrashedEntry>| {
        let undo = entries
            .iter()
            .any(|entry| entry.trashed.is_some())
            .then(|| UndoEntry::Trashed {
                items: entries.clone(),
            });
        TrashOutcome { entries, undo }
    };
    let paths = dedup_top_level(paths);
    if paths.is_empty() {
        return Ok(finish_trash(Vec::new()));
    }
    if matches!(backend, TrashBackend::Unavailable) {
        return Err(Box::new(TransferError {
            error: FileOpError::TrashUnavailable {
                paths,
                reason: "This volume does not support Trash".to_owned(),
            },
            partial: finish_trash(Vec::new()),
        }));
    }
    let mut entries = Vec::with_capacity(paths.len());
    for (idx, path) in paths.iter().enumerate() {
        if !path_exists_no_follow(path) {
            return Err(Box::new(TransferError {
                error: FileOpError::NotFound(path.clone()),
                partial: finish_trash(entries),
            }));
        }
        match trash_one(path, backend) {
            Ok(entry) => entries.push(entry),
            Err(FileOpError::TrashUnavailable { reason, .. }) => {
                return Err(Box::new(TransferError {
                    error: FileOpError::TrashUnavailable {
                        paths: paths[idx..].to_vec(),
                        reason,
                    },
                    partial: finish_trash(entries),
                }));
            }
            Err(error) => {
                return Err(Box::new(TransferError {
                    error,
                    partial: finish_trash(entries),
                }));
            }
        }
    }
    Ok(finish_trash(entries))
}

pub(crate) fn delete_permanently(
    paths: &[PathBuf],
) -> Result<Vec<PathBuf>, Box<TransferError<Vec<PathBuf>>>> {
    let paths = dedup_top_level(paths);
    let mut deleted = Vec::with_capacity(paths.len());
    for path in paths {
        if let Err(error) = remove_path_no_follow(&path) {
            return Err(Box::new(TransferError {
                error,
                partial: deleted,
            }));
        }
        deleted.push(path);
    }
    Ok(deleted)
}

pub(crate) fn undo_entry(
    entry: UndoEntry,
    trash_backend: &TrashBackend,
) -> Result<UndoOutcome, Box<UndoFailure>> {
    history::execute_undo(entry, trash_backend)
}

fn trash_one(path: &Path, backend: &TrashBackend) -> Result<TrashedEntry, FileOpError> {
    match backend {
        TrashBackend::Unavailable => Err(FileOpError::TrashUnavailable {
            paths: vec![path.to_path_buf()],
            reason: "This volume does not support Trash".to_owned(),
        }),
        TrashBackend::Directory(dir) => trash_into_directory(dir, path),
        TrashBackend::System => platform::system_trash(path),
    }
}

fn trash_into_directory(dir: &Path, src: &Path) -> Result<TrashedEntry, FileOpError> {
    fs::create_dir_all(dir).map_err(|err| map_io_error(dir, &err))?;
    let name = src
        .file_name()
        .ok_or_else(|| FileOpError::InvalidName("Missing file name".to_owned()))?;
    let meta = fs::symlink_metadata(src).map_err(|err| map_io_error(src, &err))?;
    let direct = dir.join(name);
    let target = if path_exists_no_follow(&direct) {
        unique_copy_path(dir, name, meta.file_type().is_dir())
    } else {
        direct
    };
    move_path(src, &target)?;
    Ok(TrashedEntry {
        original: src.to_path_buf(),
        trashed: Some(target),
        trashinfo: None,
    })
}

pub(crate) fn remove_path_no_follow(path: &Path) -> Result<(), FileOpError> {
    let meta = fs::symlink_metadata(path).map_err(|err| map_io_error(path, &err))?;
    let file_type = meta.file_type();
    if file_type.is_symlink() {
        remove_symlink(path).map_err(|err| map_io_error(path, &err))
    } else if file_type.is_dir() {
        remove_dir_recursive_no_follow(path)
    } else {
        fs::remove_file(path).map_err(|err| map_io_error(path, &err))
    }
}

fn remove_symlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(_) => fs::remove_dir(path),
        #[cfg(not(windows))]
        Err(err) => Err(err),
    }
}

fn remove_dir_recursive_no_follow(dir: &Path) -> Result<(), FileOpError> {
    const PARALLEL_UNLINK_MIN: usize = 16;
    const PARALLEL_UNLINK_WORKERS: usize = 4;

    let mut stack = vec![(dir.to_path_buf(), false)];
    while let Some((current, visited)) = stack.pop() {
        if visited {
            fs::remove_dir(&current).map_err(|err| map_io_error(&current, &err))?;
            continue;
        }
        stack.push((current.clone(), true));
        let entries = fs::read_dir(&current).map_err(|err| map_io_error(&current, &err))?;
        let mut leaves: Vec<(PathBuf, bool)> = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|err| map_io_error(&current, &err))?;
            let child = entry.path();
            let file_type = entry
                .file_type()
                .map_err(|err| map_io_error(&child, &err))?;
            if file_type.is_symlink() {
                leaves.push((child, true));
            } else if file_type.is_dir() {
                stack.push((child, false));
            } else {
                leaves.push((child, false));
            }
        }
        if leaves.len() < PARALLEL_UNLINK_MIN {
            for (child, is_symlink) in leaves {
                remove_leaf_entry(&child, is_symlink)?;
            }
        } else {
            remove_leaves_parallel(&leaves, PARALLEL_UNLINK_WORKERS)?;
        }
    }
    Ok(())
}

fn remove_leaf_entry(child: &Path, is_symlink: bool) -> Result<(), FileOpError> {
    if is_symlink {
        remove_symlink(child).map_err(|err| map_io_error(child, &err))
    } else {
        fs::remove_file(child).map_err(|err| map_io_error(child, &err))
    }
}

fn remove_leaves_parallel(
    leaves: &[(PathBuf, bool)],
    max_workers: usize,
) -> Result<(), FileOpError> {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .min(max_workers)
        .min(leaves.len());
    if workers <= 1 {
        for (child, is_symlink) in leaves {
            remove_leaf_entry(child, *is_symlink)?;
        }
        return Ok(());
    }
    let next_ix = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    let first_err: Mutex<Option<FileOpError>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while !failed.load(Ordering::Relaxed) {
                    let ix = next_ix.fetch_add(1, Ordering::Relaxed);
                    let Some((child, is_symlink)) = leaves.get(ix) else {
                        break;
                    };
                    if let Err(err) = remove_leaf_entry(child, *is_symlink) {
                        failed.store(true, Ordering::Relaxed);
                        if let Ok(mut slot) = first_err.lock()
                            && slot.is_none()
                        {
                            *slot = Some(err);
                        }
                        break;
                    }
                }
            });
        }
    });
    if let Ok(mut slot) = first_err.lock()
        && let Some(err) = slot.take()
    {
        return Err(err);
    }
    Ok(())
}

fn ensure_directory(dir: &Path) -> Result<(), FileOpError> {
    let meta = fs::metadata(dir).map_err(|err| map_io_error(dir, &err))?;
    if !meta.is_dir() {
        return Err(FileOpError::Io {
            path: dir.to_path_buf(),
            message: "Destination is not a folder".to_owned(),
        });
    }
    Ok(())
}

fn same_directory(parent: Option<&Path>, dest_dir: &Path) -> bool {
    let Some(parent) = parent else {
        return false;
    };
    if parent == dest_dir {
        return true;
    }
    match (explorer::canonical(parent), explorer::canonical(dest_dir)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

pub(crate) fn rename_collides(path: &Path, target: &Path) -> bool {
    path_exists_no_follow(target) && !is_case_only_same_entry(path, target)
}

fn is_case_only_same_entry(src: &Path, dst: &Path) -> bool {
    let (Some(src_name), Some(dst_name)) = (src.file_name(), dst.file_name()) else {
        return false;
    };
    let (src_str, dst_str) = (src_name.to_string_lossy(), dst_name.to_string_lossy());
    if src_str == dst_str || src_str.to_lowercase() != dst_str.to_lowercase() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        match (fs::symlink_metadata(src), fs::symlink_metadata(dst)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        match (explorer::canonical(src), explorer::canonical(dst)) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

pub(crate) fn map_io_error(path: &Path, err: &io::Error) -> FileOpError {
    if err.kind() == io::ErrorKind::NotFound {
        return FileOpError::NotFound(path.to_path_buf());
    }
    if err.kind() == io::ErrorKind::AlreadyExists {
        return FileOpError::AlreadyExists(path.to_path_buf());
    }
    FileOpError::Io {
        path: path.to_path_buf(),
        message: strip_os_code(&err.to_string()),
    }
}

pub(crate) fn strip_os_code(text: &str) -> String {
    text.rsplit_once(" (os error ")
        .filter(|(_, code)| {
            code.strip_suffix(')')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .map_or_else(|| text.to_owned(), |(message, _)| message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_entry_names_across_platforms() {
        assert_eq!(validate_entry_name("notes.md").unwrap(), "notes.md");
        assert_eq!(validate_entry_name(".gitignore").unwrap(), ".gitignore");
        assert_eq!(validate_entry_name("My Folder 2").unwrap(), "My Folder 2");

        for bad in [
            "",
            "   ",
            ".",
            "..",
            "a/b",
            "a\\b",
            "bad\0name",
            "bad\nname",
            "trailing ",
            "trailing.",
            "CON",
            "con.txt",
            "nul",
            "COM1",
            "lpt9.log",
        ] {
            assert!(
                matches!(validate_entry_name(bad), Err(FileOpError::InvalidName(_))),
                "expected invalid name for {bad:?}"
            );
        }
        let long = "a".repeat(256);
        assert!(matches!(
            validate_entry_name(&long),
            Err(FileOpError::InvalidName(_))
        ));
    }

    #[test]
    fn stem_selection_preserves_extensions_and_selects_full_folder_or_dotfile() {
        assert_eq!(stem_selection_end("photo.jpg", false), 5);
        assert_eq!(stem_selection_end("archive.tar.gz", false), 11);
        assert_eq!(stem_selection_end(".gitignore", false), 10);
        assert_eq!(stem_selection_end("README", false), 6);
        assert_eq!(stem_selection_end("v1.2.3", true), 6);
    }

    #[test]
    fn unique_copy_and_new_folder_names_increment_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("photo.jpg"), "1").unwrap();
        let first = unique_copy_path(dir.path(), OsStr::new("photo.jpg"), false);
        assert_eq!(first.file_name().unwrap(), "photo copy.jpg");
        fs::write(&first, "2").unwrap();
        let second = unique_copy_path(dir.path(), OsStr::new("photo.jpg"), false);
        assert_eq!(second.file_name().unwrap(), "photo copy 2.jpg");

        assert_eq!(
            unique_new_folder_name(dir.path(), "Untitled Folder"),
            "Untitled Folder"
        );
        fs::create_dir(dir.path().join("Untitled Folder")).unwrap();
        assert_eq!(
            unique_new_folder_name(dir.path(), "Untitled Folder"),
            "Untitled Folder 2"
        );
    }

    #[test]
    fn copy_same_folder_duplicates_and_undo_removes_copy() {
        let dir = tempfile::tempdir().unwrap();
        let trash = tempfile::tempdir().unwrap();
        let src = dir.path().join("note.txt");
        fs::write(&src, "hello").unwrap();

        let backend = TrashBackend::Directory(trash.path().to_owned());
        let outcome = copy_entries(
            std::slice::from_ref(&src),
            dir.path(),
            ConflictPolicy::Fail,
            &backend,
        )
        .unwrap();
        assert_eq!(outcome.created.len(), 1);
        let dup = &outcome.created[0];
        assert_eq!(dup.file_name().unwrap(), "note copy.txt");
        assert_eq!(fs::read_to_string(dup).unwrap(), "hello");

        let undone = undo_entry(outcome.undo.unwrap(), &backend).unwrap();
        assert!(!path_exists_no_follow(dup));
        assert!(path_exists_no_follow(&src));
        assert_eq!(undone.affected_paths, vec![dup.clone()]);
    }

    #[test]
    fn move_and_undo_round_trip_files_and_folders() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        let dest = dir.path().join("dest");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&dest).unwrap();
        let file = sub.join("a.txt");
        fs::write(&file, "payload").unwrap();

        let moved = move_entries(
            std::slice::from_ref(&sub),
            &dest,
            ConflictPolicy::Fail,
            &TrashBackend::Unavailable,
        )
        .unwrap();
        let new_sub = dest.join("sub");
        assert!(!path_exists_no_follow(&sub));
        assert_eq!(
            fs::read_to_string(new_sub.join("a.txt")).unwrap(),
            "payload"
        );

        let undone = undo_entry(moved.undo.unwrap(), &TrashBackend::Unavailable).unwrap();
        assert!(path_exists_no_follow(&sub));
        assert!(!path_exists_no_follow(&new_sub));
        assert_eq!(fs::read_to_string(&file).unwrap(), "payload");
        assert_eq!(undone.affected_paths.len(), 2);
    }

    #[test]
    fn rejects_moving_or_copying_folder_into_itself_or_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("parent");
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();

        assert!(matches!(
            move_entries(
                std::slice::from_ref(&parent),
                &parent,
                ConflictPolicy::Fail,
                &TrashBackend::Unavailable,
            )
            .unwrap_err()
            .error,
            FileOpError::SelfNesting(_)
        ));
        assert!(matches!(
            move_entries(
                std::slice::from_ref(&parent),
                &child,
                ConflictPolicy::Fail,
                &TrashBackend::Unavailable,
            )
            .unwrap_err()
            .error,
            FileOpError::SelfNesting(_)
        ));
        assert!(matches!(
            copy_entries(
                std::slice::from_ref(&parent),
                &child,
                ConflictPolicy::Fail,
                &TrashBackend::Unavailable,
            )
            .unwrap_err()
            .error,
            FileOpError::SelfNesting(_)
        ));
    }

    #[test]
    fn rename_and_case_only_rename_round_trip_with_undo() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("readme.md");
        fs::write(&file, "# hi").unwrap();

        let renamed = rename_entry(&file, "notes.md").unwrap();
        assert_eq!(renamed.to, dir.path().join("notes.md"));
        assert!(path_exists_no_follow(&renamed.to));
        assert!(!path_exists_no_follow(&file));

        let case_renamed = rename_entry(&renamed.to, "NOTES.md").unwrap();
        assert_eq!(case_renamed.to, dir.path().join("NOTES.md"));

        undo_entry(case_renamed.undo, &TrashBackend::Unavailable).unwrap();
        undo_entry(renamed.undo, &TrashBackend::Unavailable).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "# hi");
    }

    #[test]
    fn trash_directory_and_undo_restore_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let trash = tempfile::tempdir().unwrap();
        let file = dir.path().join("delete_me.txt");
        fs::write(&file, "precious").unwrap();

        let backend = TrashBackend::Directory(trash.path().to_owned());
        let outcome = trash_entries(std::slice::from_ref(&file), &backend).unwrap();
        assert!(!path_exists_no_follow(&file));
        assert!(outcome.entries[0].trashed.as_ref().unwrap().exists());

        undo_entry(outcome.undo.unwrap(), &backend).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "precious");
    }

    #[test]
    fn trash_unavailable_returns_structured_paths_for_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("smb.txt");
        fs::write(&file, "remote").unwrap();

        let err =
            trash_entries(std::slice::from_ref(&file), &TrashBackend::Unavailable).unwrap_err();
        assert!(matches!(
            err.error,
            FileOpError::TrashUnavailable { ref paths, .. } if paths == std::slice::from_ref(&file)
        ));
        assert_eq!(err.partial.entries.len(), 0);
        assert!(path_exists_no_follow(&file));

        delete_permanently(std::slice::from_ref(&file)).unwrap();
        assert!(!path_exists_no_follow(&file));
    }

    #[test]
    fn trash_entries_preserves_partial_outcome_and_undo_on_mid_batch_error() {
        let dir = tempfile::tempdir().unwrap();
        let trash = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.txt");
        let missing = dir.path().join("does_not_exist.txt");
        fs::write(&first, "saved").unwrap();

        let backend = TrashBackend::Directory(trash.path().to_owned());
        let failure = trash_entries(&[first.clone(), missing.clone()], &backend).unwrap_err();
        assert!(matches!(failure.error, FileOpError::NotFound(ref p) if p == &missing));
        assert_eq!(failure.partial.entries.len(), 1);
        assert_eq!(failure.partial.entries[0].original, first);
        assert!(!path_exists_no_follow(&first));

        undo_entry(failure.partial.undo.unwrap(), &backend).unwrap();
        assert_eq!(fs::read_to_string(&first).unwrap(), "saved");
    }

    #[test]
    fn delete_permanently_handles_large_directory_with_parallel_leaf_unlink() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("many");
        fs::create_dir(&big).unwrap();
        for ix in 0..32 {
            fs::write(big.join(format!("item_{ix:02}.txt")), "x").unwrap();
        }
        delete_permanently(std::slice::from_ref(&big)).unwrap();
        assert!(!path_exists_no_follow(&big));
    }

    #[test]
    fn conflict_policies_skip_keep_both_and_replace() {
        let dir = tempfile::tempdir().unwrap();
        let src_dir = dir.path().join("src");
        let dst_dir = dir.path().join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        let src = src_dir.join("a.txt");
        let dst = dst_dir.join("a.txt");
        fs::write(&src, "new").unwrap();
        fs::write(&dst, "old").unwrap();

        assert_eq!(
            detect_conflicts(std::slice::from_ref(&src), &dst_dir, false),
            vec![dst.clone()]
        );

        let trash = tempfile::tempdir().unwrap();
        let backend = TrashBackend::Directory(trash.path().to_owned());

        let skipped = copy_entries(
            std::slice::from_ref(&src),
            &dst_dir,
            ConflictPolicy::Skip,
            &backend,
        )
        .unwrap();
        assert_eq!(skipped.created, Vec::<PathBuf>::new());
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");

        let both = copy_entries(
            std::slice::from_ref(&src),
            &dst_dir,
            ConflictPolicy::KeepBoth,
            &backend,
        )
        .unwrap();
        assert_eq!(both.created[0].file_name().unwrap(), "a copy.txt");
        assert_eq!(fs::read_to_string(&both.created[0]).unwrap(), "new");

        let replaced = copy_entries(
            std::slice::from_ref(&src),
            &dst_dir,
            ConflictPolicy::Replace,
            &backend,
        )
        .unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "new");
        undo_entry(replaced.undo.unwrap(), &backend).unwrap();
        assert_eq!(fs::read_to_string(&dst).unwrap(), "old");
    }

    #[test]
    fn undoing_a_move_takes_its_steps_back_one_by_one() {
        let dir = tempfile::tempdir().unwrap();
        let trash = tempfile::tempdir().unwrap();
        let backend = TrashBackend::Directory(trash.path().to_owned());
        let at = |name: &str| dir.path().join(name);
        fs::create_dir_all(at("e/box")).unwrap();
        fs::create_dir(at("box")).unwrap();
        for name in ["box/a.txt", "box/precious.txt", "e/box/new.txt"] {
            fs::write(at(name), name).unwrap();
        }
        let sources = [at("box/a.txt"), at("e/box")];
        let moved = move_entries(&sources, dir.path(), ConflictPolicy::Replace, &backend).unwrap();
        assert!(at("a.txt").exists() && at("box/new.txt").exists());
        undo_entry(moved.undo.unwrap(), &backend).unwrap();
        for name in ["box/a.txt", "box/precious.txt", "e/box/new.txt"] {
            assert_eq!(fs::read_to_string(at(name)).unwrap(), name);
        }
        assert!(!at("a.txt").exists() && !at("box/new.txt").exists());
    }

    #[test]
    fn a_replace_that_fails_undoes_what_it_can_and_says_where_the_rest_is() {
        let dir = tempfile::tempdir().unwrap();
        let (place, trashed) = (dir.path().join("a.txt"), dir.path().join("trashed"));
        let failed = || FileOpError::OriginalLeft(place.clone());
        let entry = |trashed: Option<&Path>| {
            Some(TrashedEntry {
                original: place.clone(),
                trashed: trashed.map(Path::to_path_buf),
                trashinfo: None,
            })
        };
        let mut replaced = Vec::new();

        fs::write(&trashed, "old").unwrap();
        let said = undo_put_aside(entry(Some(&trashed)), failed(), &mut replaced);
        assert_eq!(said, failed());
        assert_eq!(fs::read_to_string(&place).unwrap(), "old");

        fs::write(&trashed, "old").unwrap();
        for put_aside in [entry(Some(&trashed)), entry(None)] {
            let said = undo_put_aside(put_aside, failed(), &mut replaced);
            assert_eq!(
                said.to_string(),
                "'a.txt' was copied, but the original could not be removed. \
                 The earlier 'a.txt' is still in the Trash"
            );
            assert_eq!(replaced, [], "Undo could never bring it back");
        }
        assert_eq!(undo_put_aside(None, failed(), &mut replaced), failed());
    }

    #[test]
    fn same_name_multi_source_transfer_detects_conflict_and_preserves_first_under_replace() {
        let dir = tempfile::tempdir().unwrap();
        let trash = tempfile::tempdir().unwrap();
        let backend = TrashBackend::Directory(trash.path().to_owned());
        let dir_a = dir.path().join("a");
        let dir_b = dir.path().join("b");
        let dest = dir.path().join("dest");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        fs::create_dir_all(&dest).unwrap();
        let file_a = dir_a.join("notes.txt");
        let file_b = dir_b.join("notes.txt");
        fs::write(&file_a, "from-a").unwrap();
        fs::write(&file_b, "from-b").unwrap();

        let sources = vec![file_a.clone(), file_b.clone()];
        assert_eq!(
            detect_conflicts(&sources, &dest, true),
            vec![dest.join("notes.txt")]
        );

        let moved = move_entries(&sources, &dest, ConflictPolicy::Replace, &backend).unwrap();
        assert_eq!(moved.moved.len(), 2);
        assert_eq!(
            fs::read_to_string(dest.join("notes.txt")).unwrap(),
            "from-a"
        );
        assert_eq!(
            fs::read_to_string(dest.join("notes copy.txt")).unwrap(),
            "from-b"
        );
        undo_entry(moved.undo.unwrap(), &backend).unwrap();
        assert_eq!(fs::read_to_string(&file_a).unwrap(), "from-a");
        assert_eq!(fs::read_to_string(&file_b).unwrap(), "from-b");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_copied_and_deleted_without_following_targets() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        fs::write(&secret, "keep me").unwrap();

        let folder = dir.path().join("folder");
        fs::create_dir_all(&folder).unwrap();
        let link = folder.join("link_to_outside");
        symlink(outside.path(), &link).unwrap();

        let dest = dir.path().join("dest");
        fs::create_dir_all(&dest).unwrap();
        copy_entries(
            std::slice::from_ref(&folder),
            &dest,
            ConflictPolicy::Fail,
            &TrashBackend::Unavailable,
        )
        .unwrap();
        let copied_link = dest.join("folder").join("link_to_outside");
        assert!(
            fs::symlink_metadata(&copied_link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_link(&copied_link).unwrap(), outside.path());

        delete_permanently(std::slice::from_ref(&folder)).unwrap();
        assert!(!path_exists_no_follow(&folder));
        assert_eq!(fs::read_to_string(&secret).unwrap(), "keep me");
    }

    #[test]
    fn replace_never_trashes_the_folder_that_holds_the_source() {
        let folds_case = cfg!(any(target_os = "macos", windows));
        let outer_names = ["photos", if folds_case { "Photos" } else { "photos" }];
        for (source_is_folder, outer_name) in [true, false]
            .into_iter()
            .flat_map(|folder| outer_names.map(|name| (folder, name)))
        {
            let dir = tempfile::tempdir().unwrap();
            let trash = tempfile::tempdir().unwrap();
            let backend = TrashBackend::Directory(trash.path().to_owned());
            let outer = dir.path().join(outer_name);
            let inner = outer.join("photos");
            fs::create_dir(&outer).unwrap();
            fs::write(outer.join("beside.txt"), "beside").unwrap();
            if source_is_folder {
                fs::create_dir(&inner).unwrap();
            } else {
                fs::write(&inner, "inner").unwrap();
            }
            let sources = std::slice::from_ref(&inner);
            let replace = ConflictPolicy::Replace;
            let moved = move_entries(sources, dir.path(), replace, &backend);
            assert!(moved.is_err_and(|failed| failed.partial.undo.is_none()));
            let copied = copy_entries(sources, dir.path(), replace, &backend);
            assert!(copied.is_err_and(|failed| failed.partial.undo.is_none()));
            assert!(inner.exists());
            assert!(outer.join("beside.txt").exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_replace_puts_back_what_it_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let trash = tempfile::tempdir().unwrap();
        let backend = TrashBackend::Directory(trash.path().to_owned());

        let src_parent = dir.path().join("src");
        let src_box = src_parent.join("box");
        let dest_parent = dir.path().join("dest");
        let dest_box = dest_parent.join("box");
        fs::create_dir_all(&src_box).unwrap();
        fs::create_dir_all(&dest_box).unwrap();
        fs::write(dest_box.join("keep.txt"), "original").unwrap();
        fs::write(src_box.join("new.txt"), "replacement").unwrap();

        let fifo = src_box.join("pipe");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());

        let err = copy_entries(
            std::slice::from_ref(&src_box),
            &dest_parent,
            ConflictPolicy::Replace,
            &backend,
        )
        .unwrap_err();
        assert_eq!(err.partial.undo, None);
        assert_eq!(
            fs::read_to_string(dest_box.join("keep.txt")).unwrap(),
            "original"
        );
    }
}
