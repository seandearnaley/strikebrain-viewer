//! A file can also belong to an index built for an ancestor of its parent.
//! Probe local paths once per directory and hold at most one extra database.
use anyhow::Result;
use rusqlite::{Connection, OpenFlags};
use std::collections::HashMap;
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
    pub(super) fn find(
        &mut self,
        path: &Path,
        size: i64,
        stamp: i64,
    ) -> Result<Option<super::StoredVectors>> {
        for parent in path.ancestors().skip(1).filter(|p| *p != self.scope) {
            let known = match self.known.entry(parent.to_owned()) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    let candidate = super::index_path(&self.base, self.profile, parent);
                    let exists = candidate.try_exists()?;
                    e.insert(exists.then_some(candidate))
                }
            };
            let Some(db_path) = known else { continue };
            if self.open.as_ref().is_none_or(|(p, _, _)| p != db_path) {
                let lock = super::index_lock(db_path)?;
                lock.lock_shared()?;
                if !db_path.try_exists()? {
                    *known = None;
                    continue;
                }
                let db = Connection::open_with_flags(&*db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                let _timeout = db.busy_timeout(std::time::Duration::from_secs(5));
                self.open = Some((db_path.clone(), db, lock));
            }
            let (_, db, _) = self.open.as_ref().expect("opened the related index");
            if let Some(key) = path.strip_prefix(parent)?.to_str()
                && let Some(found) = super::lookup(db, key, size, stamp)?
            {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}
