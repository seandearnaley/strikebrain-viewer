use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;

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

#[derive(Clone, Debug, Default)]
pub(crate) struct UndoStack {
    entries: VecDeque<UndoEntry>,
}

impl UndoStack {
    pub(crate) fn push(&mut self, entry: UndoEntry) {
        if self.entries.len() >= MAX_UNDO_DEPTH {
            self.entries.pop_front();
        }
        self.entries.push_back(entry);
    }

    pub(crate) fn pop(&mut self) -> Option<UndoEntry> {
        self.entries.pop_back()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn can_undo(&self) -> bool {
        !self.entries.is_empty()
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn peek_label(&self) -> Option<String> {
        self.entries.back().map(UndoEntry::label)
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
    replaced: Vec<TrashedEntry>,
) -> Result<UndoOutcome, Box<UndoFailure>> {
    let mut affected = Vec::with_capacity(pairs.len() * 2 + replaced.len());
    let mut focus = None;
    while let Some((original, current)) = pairs.pop() {
        let step_err = if !path_exists_no_follow(&current) {
            Some(FileOpError::NotFound(current.clone()))
        } else if path_exists_no_follow(&original) {
            Some(FileOpError::AlreadyExists(original.clone()))
        } else {
            move_path(&current, &original).err()
        };
        if let Some(error) = step_err {
            pairs.push((original, current));
            return Err(Box::new(UndoFailure {
                error,
                affected_paths: affected,
                focus_path: focus,
                remaining: Some(UndoEntry::Moved { pairs, replaced }),
            }));
        }
        if focus.is_none() {
            focus = Some(original.clone());
        }
        affected.push(current);
        affected.push(original);
    }
    if !replaced.is_empty() {
        match restore_trashed_entries(replaced) {
            Ok((restored_paths, restored_focus)) => {
                if focus.is_none() {
                    focus = restored_focus;
                }
                affected.extend(restored_paths);
            }
            Err(mut failure) => {
                affected.extend(failure.affected_paths);
                failure.affected_paths = affected;
                if failure.focus_path.is_none() {
                    failure.focus_path = focus;
                }
                return Err(failure);
            }
        }
    }
    Ok(UndoOutcome {
        summary: "Moved back".to_owned(),
        affected_paths: affected,
        focus_path: focus,
    })
}

fn undo_renamed(from: PathBuf, to: PathBuf) -> Result<UndoOutcome, Box<UndoFailure>> {
    let Ok(to_meta) = fs::symlink_metadata(&to) else {
        return Err(Box::new(UndoFailure {
            error: FileOpError::NotFound(to.clone()),
            affected_paths: Vec::new(),
            focus_path: None,
            remaining: Some(UndoEntry::Renamed { from, to }),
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
        let trashed_originals: std::collections::HashSet<PathBuf> = failure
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
        return Err(Box::new(UndoFailure {
            error: failure.error,
            affected_paths,
            focus_path: None,
            remaining: (!remaining_created.is_empty() || !replaced.is_empty()).then_some(
                UndoEntry::Copied {
                    created: remaining_created,
                    replaced,
                },
            ),
        }));
    }
    let mut affected = existing;
    let mut focus = None;
    if !replaced.is_empty() {
        match restore_trashed_entries(replaced) {
            Ok((restored_paths, restored_focus)) => {
                focus = restored_focus;
                affected.extend(restored_paths);
            }
            Err(mut failure) => {
                affected.extend(failure.affected_paths);
                failure.affected_paths = affected;
                return Err(failure);
            }
        }
    }
    Ok(UndoOutcome {
        summary: "Undid copy".to_owned(),
        affected_paths: affected,
        focus_path: focus,
    })
}

fn undo_created_folder(
    path: PathBuf,
    trash_backend: &TrashBackend,
) -> Result<UndoOutcome, Box<UndoFailure>> {
    if path_exists_no_follow(&path)
        && fs::remove_dir(&path).is_err()
        && let Err(failure) = trash_entries(std::slice::from_ref(&path), trash_backend)
    {
        return Err(Box::new(UndoFailure {
            error: failure.error,
            affected_paths: Vec::new(),
            focus_path: None,
            remaining: Some(UndoEntry::CreatedFolder { path }),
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
    while let Some(item) = items.pop() {
        let Some(trashed) = item.trashed.as_ref() else {
            continue;
        };
        let step_err = if !path_exists_no_follow(trashed) {
            Some(FileOpError::NotFound(trashed.clone()))
        } else if path_exists_no_follow(&item.original) {
            Some(FileOpError::AlreadyExists(item.original.clone()))
        } else {
            let parent_err = item
                .original
                .parent()
                .filter(|parent| !path_exists_no_follow(parent))
                .and_then(|parent| {
                    fs::create_dir_all(parent)
                        .err()
                        .map(|err| map_io_error(parent, &err))
                });
            parent_err.or_else(|| move_path(trashed, &item.original).err())
        };
        if let Some(error) = step_err {
            items.push(item);
            return Err(Box::new(UndoFailure {
                error,
                affected_paths: affected,
                focus_path: focus,
                remaining: Some(UndoEntry::Trashed { items }),
            }));
        }
        if let Some(info) = item.trashinfo {
            let _removed = fs::remove_file(info);
        }
        if focus.is_none() {
            focus = Some(item.original.clone());
        }
        affected.push(item.original);
    }
    Ok((affected, focus))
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
        let top = stack.pop().unwrap();
        assert_eq!(
            top,
            UndoEntry::CreatedFolder {
                path: PathBuf::from("/tmp/f29")
            }
        );
    }
}
