//! A file can also belong to an index built for an ancestor of its parent.
//! Probe local paths once per directory and hold at most one extra database.
use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::File;
use std::path::{Path, PathBuf};

use crate::search::pack::ModelProfile;

pub(super) struct Related {
    base: PathBuf,
    profile: ModelProfile,
    scope: PathBuf,
    known: HashMap<PathBuf, Option<PathBuf>>,
    open: Option<(PathBuf, Connection, File)>,
}

impl Related {
    pub(super) fn new(base: &Path, profile: ModelProfile, scope: &Path) -> Self {
        Self {
            base: base.to_owned(),
            profile,
            scope: scope.to_owned(),
            known: HashMap::new(),
            open: None,
        }
    }

    /// The vectors another index holds of this very file. One that cannot be
    /// read is as good as none: its damage is not this folder's.
    pub(super) fn find(
        &mut self,
        path: &Path,
        size: i64,
        stamp: i64,
    ) -> Option<super::StoredVectors> {
        for parent in path.ancestors().skip(1) {
            if parent == self.scope {
                continue;
            }
            match self.find_in(parent, path, size, stamp) {
                Ok(None) => {}
                Ok(found) => return found,
                Err(_) => {
                    self.known.insert(parent.to_owned(), None);
                }
            }
        }
        None
    }

    fn find_in(
        &mut self,
        parent: &Path,
        path: &Path,
        size: i64,
        stamp: i64,
    ) -> Result<Option<super::StoredVectors>> {
        let known = match self.known.entry(parent.to_owned()) {
            Entry::Occupied(known) => known.into_mut(),
            Entry::Vacant(unknown) => {
                let candidate = super::index_path(&self.base, self.profile, parent);
                let exists = candidate.try_exists()?;
                unknown.insert(exists.then_some(candidate))
            }
        };
        let Some(db_path) = known else {
            return Ok(None);
        };
        if self.open.as_ref().is_none_or(|(p, _, _)| p != db_path) {
            let lock = super::index_lock(db_path)?;
            lock.lock_shared()?;
            if !db_path.try_exists()? {
                *known = None;
                return Ok(None);
            }
            let db = Connection::open_with_flags(&*db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            let _timeout = db.busy_timeout(std::time::Duration::from_secs(5));
            if !db.table_exists(None, "files")? || !super::meta_matches(&db, self.profile)? {
                *known = None;
                return Ok(None);
            }
            self.open = Some((db_path.clone(), db, lock));
        }
        let (_, db, _) = self.open.as_ref().expect("opened the related index");
        match path.strip_prefix(parent)?.to_str() {
            Some(key) => {
                let Some(mut stored) = super::lookup(db, key, size, stamp)? else {
                    return Ok(None);
                };
                if db.table_exists(None, "text_docs")? {
                    stored.text = super::lookup_text(db, key, size, stamp)?;
                }
                Ok(Some(stored))
            }
            None => Ok(None),
        }
    }
}
