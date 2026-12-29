use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use crate::explorer_panel::grouped;

use super::{
    FileOpError, TrashBackend, display_name, is_case_only_same_entry, map_io_error, move_path,
    path_exists_no_follow, trash_entries,
};

const MAX_UNDO_DEPTH: usize = 24;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrashedEntry {
    pub(crate) original: PathBuf,
    pub(crate) trashed: Option<PathBuf>,
    pub(crate) trashinfo: Option<PathBuf>,
}

impl TrashedEntry {
    pub(super) fn is_lost(&self) -> bool {
        let trashed = self.trashed.as_deref();
        trashed.is_none_or(|at| !path_exists_no_follow(at))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UndoEntry {
    Moved {
        pairs: Vec<(PathBuf, PathBuf)>,
        replaced: Vec<TrashedEntry>,
    },
    Renamed {
        from: PathBuf,
        to: PathBuf,
    },
    Copied {
        created: Vec<PathBuf>,
        replaced: Vec<TrashedEntry>,
    },
    CreatedFolder {
        path: PathBuf,
    },
    Trashed {
        items: Vec<TrashedEntry>,
    },
}

impl UndoEntry {
    #[must_use]
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Moved { pairs, .. } => {
                if pairs.len() == 1 {
                    format!("Undo Move '{}'", display_name(&pairs[0].0))
                } else {
                    format!("Undo Move {} items", grouped(pairs.len()))
                }
            }
            Self::Renamed { to, .. } => format!("Undo Rename '{}'", display_name(to)),
            Self::Copied { created, .. } => {
                if created.len() == 1 {
                    format!("Undo Copy '{}'", display_name(&created[0]))
                } else {
                    format!("Undo Copy {} items", grouped(created.len()))
                }
            }
            Self::CreatedFolder { path } => format!("Undo New Folder '{}'", display_name(path)),
            Self::Trashed { items } => {
                if items.len() == 1 {
                    format!("Undo Trash '{}'", display_name(&items[0].original))
                } else {
                    format!("Undo Trash {} items", grouped(items.len()))
                }
            }
        }
    }

    #[must_use]
    pub(crate) fn workspace_paths(&self) -> Vec<&Path> {
        let mut paths = Vec::new();
        match self {
            Self::Moved { pairs, replaced } => {
                for (from, to) in pairs {
                    paths.push(from.as_path());
                    paths.push(to.as_path());
                }
                for entry in replaced {
                    paths.push(entry.original.as_path());
                }
            }
            Self::Renamed { from, to } => {
                paths.push(from.as_path());
                paths.push(to.as_path());
            }
            Self::Copied { created, replaced } => {
                for path in created {
                    paths.push(path.as_path());
                }
                for entry in replaced {
                    paths.push(entry.original.as_path());
                }
            }
            Self::CreatedFolder { path } => {
                paths.push(path.as_path());
            }
            Self::Trashed { items } => {
                for entry in items {
                    paths.push(entry.original.as_path());
                }
            }
        }
        paths
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UndoOutcome {
    pub(crate) summary: String,
    pub(crate) affected_paths: Vec<PathBuf>,
    pub(crate) focus_path: Option<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct UndoFailure {
    pub(crate) error: FileOpError,
    pub(crate) affected_paths: Vec<PathBuf>,
    pub(crate) focus_path: Option<PathBuf>,
    pub(crate) remaining: Option<UndoEntry>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct UndoId(u64);

impl UndoId {
    #[must_use]
    pub(crate) const fn raw(self) -> u64 {
        self.0
    }

    #[must_use]
    pub(crate) const fn from_raw(raw: u64) -> Self {
        Self(raw)
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct UndoStack {
    entries: VecDeque<(UndoId, UndoEntry)>,
    pushed: u64,
}

impl UndoStack {
    pub(crate) fn push(&mut self, entry: UndoEntry) -> UndoId {
        self.pushed += 1;
        let id = UndoId(self.pushed);
        self.put_back(id, entry);
        id
    }

    pub(crate) fn peek(&self, id: Option<UndoId>) -> Option<&UndoEntry> {
        let Some(id) = id else {
            return self.entries.back().map(|(_, entry)| entry);
        };
        self.entries
            .iter()
            .find(|(held, _)| *held == id)
            .map(|(_, entry)| entry)
    }

    pub(crate) fn take(&mut self, id: Option<UndoId>) -> Option<(UndoId, UndoEntry)> {
        let Some(id) = id else {
            return self.entries.pop_back();
        };
        let at = self.entries.iter().position(|(held, _)| *held == id)?;
        self.entries.remove(at)
    }

    pub(crate) fn put_back(&mut self, id: UndoId, entry: UndoEntry) {
        let at = self.entries.partition_point(|(held, _)| *held < id);
        self.entries.insert(at, (id, entry));
        if self.entries.len() > MAX_UNDO_DEPTH {
            self.entries.pop_front();
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn can_undo(&self) -> bool {
        !self.entries.is_empty()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn peek_label(&self) -> Option<String> {
        self.entries.back().map(|(_, entry)| entry.label())
    }
}

pub(crate) fn execute_undo(
    entry: UndoEntry,
    trash_backend: &TrashBackend,
) -> Result<UndoOutcome, Box<UndoFailure>> {
    match entry {
        UndoEntry::Moved { pairs, replaced } => undo_moved(pairs, replaced),
        UndoEntry::Renamed { from, to } => undo_renamed(from, to),
        UndoEntry::Copied { created, replaced } => undo_copied(created, replaced, trash_backend),
        UndoEntry::CreatedFolder { path } => undo_created_folder(path, trash_backend),
        UndoEntry::Trashed { items } => undo_trashed(items),
    }
}

fn undo_moved(
    mut pairs: Vec<(PathBuf, PathBuf)>,
    mut replaced: Vec<TrashedEntry>,
) -> Result<UndoOutcome, Box<UndoFailure>> {
    let mut taken: HashSet<PathBuf> = pairs.iter().map(|(_, current)| current.clone()).collect();
    let mut affected = Vec::with_capacity(pairs.len() * 2 + replaced.len());
    let mut focus = None;
    let mut lost = None;
    let stuck = loop {
        if let Some(entry) = replaced.pop_if(|entry| !taken.contains(&entry.original)) {
            match put_back(&entry) {
                Ok(()) => affected.push(entry.original),
                Err(error) if entry.is_lost() => {
                    lost.get_or_insert(error);
                }
                Err(error) => {
                    replaced.push(entry);
                    break Some(error);
                }
            }
            continue;
        }
        let Some((original, current)) = pairs.pop() else {
            break None;
        };
        if !path_exists_no_follow(&current) {
            taken.remove(&current);
            lost.get_or_insert(FileOpError::NotFound(current));
            continue;
        }
        if let Err(error) = move_home(&current, &original) {
            pairs.push((original, current));
            break Some(error);
        }
        taken.remove(&current);
        focus.get_or_insert_with(|| original.clone());
        affected.push(current);
        affected.push(original);
    };
    let remaining = stuck
        .is_some()
        .then_some(UndoEntry::Moved { pairs, replaced });
    match stuck.or(lost) {
        None => Ok(UndoOutcome {
            summary: "Moved back".to_owned(),
            affected_paths: affected,
            focus_path: focus,
        }),
        Some(error) => Err(Box::new(UndoFailure {
            error,
            affected_paths: affected,
            focus_path: focus,
            remaining,
        })),
    }
}

fn move_home(current: &Path, original: &Path) -> Result<(), FileOpError> {
    if path_exists_no_follow(original) {
        return Err(FileOpError::AlreadyExists(original.to_path_buf()));
    }
    if let Some(parent) = original.parent()
        && !path_exists_no_follow(parent)
    {
        fs::create_dir_all(parent).map_err(|err| map_io_error(parent, &err))?;
    }
    move_path(current, original)
}

pub(super) fn put_back(entry: &TrashedEntry) -> Result<(), FileOpError> {
    let Some(trashed) = &entry.trashed else {
        return Err(FileOpError::StillInTrash(entry.original.clone()));
    };
    if !path_exists_no_follow(trashed) {
        return Err(FileOpError::NotFound(entry.original.clone()));
    }
    move_home(trashed, &entry.original)?;
    if let Some(info) = &entry.trashinfo {
        let _removed = fs::remove_file(info);
    }
    Ok(())
}

fn undo_renamed(from: PathBuf, to: PathBuf) -> Result<UndoOutcome, Box<UndoFailure>> {
    let Ok(to_meta) = fs::symlink_metadata(&to) else {
        return Err(Box::new(UndoFailure {
            error: FileOpError::NotFound(to),
            affected_paths: Vec::new(),
            focus_path: None,
            remaining: None,
        }));
    };
    if path_exists_no_follow(&from) && !is_case_only_same_entry(&to, &to_meta, &from) {
        return Err(Box::new(UndoFailure {
            error: FileOpError::AlreadyExists(from.clone()),
            affected_paths: Vec::new(),
            focus_path: None,
            remaining: Some(UndoEntry::Renamed { from, to }),
        }));
    }
    if let Err(err) = fs::rename(&to, &from) {
        return Err(Box::new(UndoFailure {
            error: map_io_error(&to, &err),
            affected_paths: Vec::new(),
            focus_path: None,
            remaining: Some(UndoEntry::Renamed { from, to }),
        }));
    }
    Ok(UndoOutcome {
        summary: format!("Restored name '{}'", display_name(&from)),
        affected_paths: vec![to, from.clone()],
        focus_path: Some(from),
    })
}

fn undo_copied(
    created: Vec<PathBuf>,
    replaced: Vec<TrashedEntry>,
    trash_backend: &TrashBackend,
) -> Result<UndoOutcome, Box<UndoFailure>> {
    let existing: Vec<PathBuf> = created
        .iter()
        .filter(|path| path_exists_no_follow(path))
        .cloned()
        .collect();
    if !existing.is_empty()
        && let Err(failure) = trash_entries(&existing, trash_backend)
    {
        let trashed_originals: HashSet<PathBuf> = failure
            .partial
            .entries
            .into_iter()
            .map(|entry| entry.original)
            .collect();
        let affected_paths: Vec<PathBuf> = trashed_originals.iter().cloned().collect();
        let remaining_created: Vec<PathBuf> = created
            .into_iter()
            .filter(|path| !trashed_originals.contains(path))
            .collect();
        let is_over = replaced.is_empty()
            && (remaining_created.is_empty()
                || matches!(failure.error, FileOpError::TrashUnavailable { .. }));
        return Err(Box::new(UndoFailure {
            error: failure.error,
            affected_paths,
            focus_path: None,
            remaining: (!is_over).then_some(UndoEntry::Copied {
                created: remaining_created,
                replaced,
            }),
        }));
    }
    let mut affected_paths = existing;
    match restore_trashed_entries(replaced) {
        Ok((restored, focus_path)) => {
            affected_paths.extend(restored);
            Ok(UndoOutcome {
                summary: "Undid copy".to_owned(),
                affected_paths,
                focus_path,
            })
        }
        Err(mut failure) => {
            affected_paths.append(&mut failure.affected_paths);
            failure.affected_paths = affected_paths;
            Err(failure)
        }
    }
}

fn undo_created_folder(
    path: PathBuf,
    trash_backend: &TrashBackend,
) -> Result<UndoOutcome, Box<UndoFailure>> {
    if path_exists_no_follow(&path)
        && fs::remove_dir(&path).is_err()
        && let Err(failure) = trash_entries(std::slice::from_ref(&path), trash_backend)
    {
        let is_over = matches!(failure.error, FileOpError::TrashUnavailable { .. });
        return Err(Box::new(UndoFailure {
            error: failure.error,
            affected_paths: Vec::new(),
            focus_path: None,
            remaining: (!is_over).then_some(UndoEntry::CreatedFolder { path }),
        }));
    }
    Ok(UndoOutcome {
        summary: format!("Removed '{}'", display_name(&path)),
        affected_paths: vec![path],
        focus_path: None,
    })
}

fn restore_trashed_entries(
    mut items: Vec<TrashedEntry>,
) -> Result<(Vec<PathBuf>, Option<PathBuf>), Box<UndoFailure>> {
    let mut affected = Vec::with_capacity(items.len());
    let mut focus = None;
    let mut lost = None;
    while let Some(item) = items.pop() {
        match put_back(&item) {
            Ok(()) => {
                focus.get_or_insert_with(|| item.original.clone());
                affected.push(item.original);
            }
            Err(error) if item.is_lost() => {
                lost.get_or_insert(error);
            }
            Err(error) => {
                items.push(item);
                return Err(Box::new(UndoFailure {
                    error,
                    affected_paths: affected,
                    focus_path: focus,
                    remaining: Some(UndoEntry::Trashed { items }),
                }));
            }
        }
    }
    match lost {
        None => Ok((affected, focus)),
        Some(error) => Err(Box::new(UndoFailure {
            error,
            affected_paths: affected,
            focus_path: focus,
            remaining: None,
        })),
    }
}

fn undo_trashed(items: Vec<TrashedEntry>) -> Result<UndoOutcome, Box<UndoFailure>> {
    let (affected, focus) = restore_trashed_entries(items)?;
    let restored_count = affected.len();
    let summary = if restored_count == 1
        && let Some(path) = affected.first()
    {
        format!("Restored '{}'", display_name(path))
    } else {
        format!("Restored {} items", grouped(restored_count))
    };
    Ok(UndoOutcome {
        summary,
        affected_paths: affected,
        focus_path: focus,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undo_stack_bounds_depth_and_pops_lifo() {
        let mut stack = UndoStack::default();
        assert!(!stack.can_undo());
        for i in 0..30_usize {
            stack.push(UndoEntry::CreatedFolder {
                path: PathBuf::from(format!("/tmp/f{i}")),
            });
        }
        assert!(stack.can_undo());
        assert_eq!(stack.entries.len(), MAX_UNDO_DEPTH);
        assert_eq!(stack.peek_label().as_deref(), Some("Undo New Folder 'f29'"));
        let (_, top) = stack.take(None).unwrap();
        assert_eq!(
            top,
            UndoEntry::CreatedFolder {
                path: PathBuf::from("/tmp/f29")
            }
        );
    }

    #[test]
    fn undo_goes_on_past_what_is_gone_and_reports_it() {
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        fs::create_dir(at("dest")).unwrap();
        for name in ["dest/first.txt", "dest/last.txt"] {
            fs::write(at(name), name).unwrap();
        }
        let failure = execute_undo(
            UndoEntry::Moved {
                pairs: ["first.txt", "gone.txt", "last.txt"]
                    .map(|name| (at(name), at("dest").join(name)))
                    .to_vec(),
                replaced: Vec::new(),
            },
            &TrashBackend::Unavailable,
        )
        .unwrap_err();
        assert_eq!(failure.error, FileOpError::NotFound(at("dest/gone.txt")));
        assert_eq!(failure.remaining, None);
        assert!(at("first.txt").exists() && at("last.txt").exists());
    }

    #[test]
    fn undoing_a_replace_says_when_the_replaced_file_stays_in_the_trash() {
        let dir = tempfile::tempdir().unwrap();
        let (from, to) = (dir.path().join("a.txt"), dir.path().join("dest/a.txt"));
        fs::create_dir(dir.path().join("dest")).unwrap();
        fs::write(&to, "new").unwrap();
        let failure = execute_undo(
            UndoEntry::Moved {
                pairs: vec![(from.clone(), to.clone())],
                replaced: vec![TrashedEntry {
                    original: to.clone(),
                    trashed: None,
                    trashinfo: None,
                }],
            },
            &TrashBackend::Unavailable,
        )
        .unwrap_err();
        assert_eq!(failure.error, FileOpError::StillInTrash(to));
        assert_eq!(failure.remaining, None);
        assert_eq!(fs::read_to_string(from).unwrap(), "new");
    }
}
