//! Join an installation already in progress in another window. Only the
//! owner performs IO. Subscribers receive the same byte counts and result.
use std::collections::{BTreeMap, btree_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};

use anyhow::{Result, ensure};

use super::{InstallTarget, Progress};

type Notice = Result<Progress, String>;

#[derive(Default)]
struct Observers {
    last: Option<Progress>,
    listeners: Vec<mpsc::Sender<Notice>>,
}

type Key = (PathBuf, InstallTarget);

static ACTIVE: Mutex<BTreeMap<Key, Observers>> = Mutex::new(BTreeMap::new());

fn active() -> MutexGuard<'static, BTreeMap<Key, Observers>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Owner(Key);

impl Drop for Owner {
    fn drop(&mut self) {
        active().remove(&self.0);
    }
}

pub(in crate::search) fn install(
    base: &Path,
    target: InstallTarget,
    cancel: &AtomicBool,
    report: impl FnMut(Progress),
) -> Result<PathBuf> {
    install_with_force(base, target, false, cancel, report)
}

pub(in crate::search) fn install_with_force(
    base: &Path,
    target: InstallTarget,
    force: bool,
    cancel: &AtomicBool,
    mut report: impl FnMut(Progress),
) -> Result<PathBuf> {
    let key = (base.to_owned(), target);
    let joined = match active().entry(key.clone()) {
        Entry::Occupied(mut entry) => {
            let observers = entry.get_mut();
            let (tx, rx) = mpsc::channel();
            if let Some(p) = observers.last {
                report(p);
            }
            observers.listeners.push(tx);
            Some(rx)
        }
        Entry::Vacant(entry) => {
            entry.insert(Observers::default());
            None
        }
    };
    if let Some(updates) = joined {
        for update in updates {
            ensure!(!cancel.load(Ordering::Relaxed), "Paused");
            report(update.map_err(anyhow::Error::msg)?);
        }
        ensure!(
            super::target_installed(base, target),
            "Model installation did not finish"
        );
        return Ok(super::target_dir(base, target));
    }
    let _owner = Owner(key.clone());
    let result = super::install_target_files(base, target, force, cancel, |p| {
        if let Some(observers) = active().get_mut(&key) {
            observers.last = Some(p);
            observers
                .listeners
                .retain(|listener| listener.send(Ok(p)).is_ok());
        }
        report(p);
    });
    if let Err(e) = &result
        && let Some(observers) = active().get_mut(&key)
    {
        observers
            .listeners
            .retain(|listener| listener.send(Err(format!("{e:#}"))).is_ok());
    }
    result
}
