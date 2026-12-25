use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;

use super::{
    FileOpError, TrashBackend, display_name, map_io_error, move_path, path_exists_no_follow,
    trash_entries,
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
    Moved { pairs: Vec<(PathBuf, PathBuf)> },
    Renamed { from: PathBuf, to: PathBuf },
    Copied { created: Vec<PathBuf> },
    CreatedFolder { path: PathBuf },
    Trashed { items: Vec<TrashedEntry> },
}

impl UndoEntry {
    #[must_use]
    pub(crate) fn label(&self) -> String {
        match self {
            Self::Moved { pairs } => {
                if pairs.len() == 1 {
                    format!("Undo Move '{}'", display_name(&pairs[0].0))
                } else {
                    format!("Undo Move {} items", pairs.len())
                }
            }
            Self::Renamed { to, .. } => format!("Undo Rename '{}'", display_name(to)),
            Self::Copied { created } => {
                if created.len() == 1 {
                    format!("Undo Copy '{}'", display_name(&created[0]))
                } else {
                    format!("Undo Copy {} items", created.len())
                }
            }
            Self::CreatedFolder { path } => format!("Undo New Folder '{}'", display_name(path)),
            Self::Trashed { items } => {
                if items.len() == 1 {
                    format!("Undo Trash '{}'", display_name(&items[0].original))
                } else {
                    format!("Undo Trash {} items", items.len())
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

    #[must_use]
    pub(crate) fn peek_label(&self) -> Option<String> {
        self.entries.back().map(UndoEntry::label)
    }
}

pub(crate) fn execute_undo(
    entry: UndoEntry,
    trash_backend: &TrashBackend,
) -> Result<UndoOutcome, FileOpError> {
    match entry {
        UndoEntry::Moved { pairs } => undo_moved(pairs),
        UndoEntry::Renamed { from, to } => undo_renamed(from, to),
        UndoEntry::Copied { created } => undo_copied(created, trash_backend),
        UndoEntry::CreatedFolder { path } => undo_created_folder(path, trash_backend),
        UndoEntry::Trashed { items } => undo_trashed(items),
    }
}

fn undo_moved(pairs: Vec<(PathBuf, PathBuf)>) -> Result<UndoOutcome, FileOpError> {
    let mut affected = Vec::with_capacity(pairs.len() * 2);
    let mut focus = None;
    for (original, current) in pairs.into_iter().rev() {
        if !path_exists_no_follow(&current) {
            return Err(FileOpError::NotFound(current));
        }
        if path_exists_no_follow(&original) {
            return Err(FileOpError::AlreadyExists(original));
        }
        move_path(&current, &original)?;
        if focus.is_none() {
            focus = Some(original.clone());
        }
        affected.push(current);
        affected.push(original);
    }
    Ok(UndoOutcome {
        summary: "Moved back".to_owned(),
        affected_paths: affected,
        focus_path: focus,
    })
}

fn undo_renamed(from: PathBuf, to: PathBuf) -> Result<UndoOutcome, FileOpError> {
    if !path_exists_no_follow(&to) {
        return Err(FileOpError::NotFound(to));
    }
    let same_case_only = from.file_name().zip(to.file_name()).is_some_and(|(a, b)| {
        a.to_string_lossy().to_lowercase() == b.to_string_lossy().to_lowercase()
    });
    if path_exists_no_follow(&from) && !same_case_only {
        return Err(FileOpError::AlreadyExists(from));
    }
    fs::rename(&to, &from).map_err(|err| map_io_error(&to, &err))?;
    Ok(UndoOutcome {
        summary: format!("Restored name '{}'", display_name(&from)),
        affected_paths: vec![to, from.clone()],
        focus_path: Some(from),
    })
}

fn undo_copied(
    created: Vec<PathBuf>,
    trash_backend: &TrashBackend,
) -> Result<UndoOutcome, FileOpError> {
    let existing: Vec<PathBuf> = created
        .into_iter()
        .filter(|path| path_exists_no_follow(path))
        .collect();
    if !existing.is_empty() {
        let _ = trash_entries(&existing, trash_backend)?;
    }
    Ok(UndoOutcome {
        summary: "Undid copy".to_owned(),
        affected_paths: existing,
        focus_path: None,
    })
}

fn undo_created_folder(
    path: PathBuf,
    trash_backend: &TrashBackend,
) -> Result<UndoOutcome, FileOpError> {
    if path_exists_no_follow(&path) && fs::remove_dir(&path).is_err() {
        let _ = trash_entries(std::slice::from_ref(&path), trash_backend)?;
    }
    Ok(UndoOutcome {
        summary: format!("Removed '{}'", display_name(&path)),
        affected_paths: vec![path],
        focus_path: None,
    })
}

fn undo_trashed(items: Vec<TrashedEntry>) -> Result<UndoOutcome, FileOpError> {
    let mut affected = Vec::with_capacity(items.len());
    let mut focus = None;
    let mut restored_count = 0_usize;
    for item in items.into_iter().rev() {
        let Some(trashed) = item.trashed else {
            continue;
        };
        if !path_exists_no_follow(&trashed) {
            return Err(FileOpError::NotFound(trashed));
        }
        if path_exists_no_follow(&item.original) {
            return Err(FileOpError::AlreadyExists(item.original));
        }
        if let Some(parent) = item.original.parent()
            && !path_exists_no_follow(parent)
        {
            fs::create_dir_all(parent).map_err(|err| map_io_error(parent, &err))?;
        }
        move_path(&trashed, &item.original)?;
        if let Some(info) = item.trashinfo {
            let _removed = fs::remove_file(info);
        }
        restored_count += 1;
        if focus.is_none() {
            focus = Some(item.original.clone());
        }
        affected.push(item.original);
    }
    let summary = if restored_count == 1
        && let Some(path) = affected.first()
    {
        format!("Restored '{}'", display_name(path))
    } else {
        format!("Restored {restored_count} items")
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
