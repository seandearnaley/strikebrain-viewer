//! Join an installation already in progress in another window. Only the
//! owner performs IO. Subscribers receive the same byte counts and result,
//! and one of them takes over from an owner that was paused.
use std::collections::{BTreeMap, btree_map::Entry};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};

use anyhow::{Result, bail, ensure};

use super::{InstallTarget, Progress};

#[derive(Clone)]
enum Notice {
    Progress(Progress),
    Installed,
    Failed(String),
}

#[derive(Default)]
struct Observers {
    force: bool,
    last: Option<Progress>,
    listeners: Vec<mpsc::Sender<Notice>>,
}

type Key = (PathBuf, InstallTarget);

static ACTIVE: Mutex<BTreeMap<Key, Observers>> = Mutex::new(BTreeMap::new());

fn active() -> MutexGuard<'static, BTreeMap<Key, Observers>> {
    ACTIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Owner<'a>(&'a Key);

impl Owner<'_> {
    fn tell(&self, notice: &Notice) {
        if let Some(observers) = active().get_mut(self.0) {
            if let Notice::Progress(progress) = notice {
                observers.last = Some(*progress);
            }
            observers
                .listeners
                .retain(|listener| listener.send(notice.clone()).is_ok());
        }
    }
}

impl Drop for Owner<'_> {
    fn drop(&mut self) {
        active().remove(self.0);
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
    share(&key, force, cancel, &mut report, |report| {
        super::install_target_files(base, target, force, cancel, report).map(drop)
    })?;
    Ok(super::target_dir(base, target))
}

fn share(
    key: &Key,
    force: bool,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(Progress),
    install: impl FnOnce(&mut dyn FnMut(Progress)) -> Result<()>,
) -> Result<()> {
    while let Some((updates, owner_force)) = join(key, force, report) {
        if follows_to_the_end(&updates, cancel, report)? && (!force || owner_force) {
            return Ok(());
        }
    }
    let owner = Owner(key);
    let result = install(&mut |progress| {
        owner.tell(&Notice::Progress(progress));
        report(progress);
    });
    match &result {
        Ok(()) => owner.tell(&Notice::Installed),
        Err(e) if !cancel.load(Ordering::Relaxed) => {
            owner.tell(&Notice::Failed(format!("{e:#}")));
        }
        Err(_) => {}
    }
    result
}

fn join(
    key: &Key,
    force: bool,
    report: &mut dyn FnMut(Progress),
) -> Option<(mpsc::Receiver<Notice>, bool)> {
    match active().entry(key.clone()) {
        Entry::Occupied(mut entry) => {
            let observers = entry.get_mut();
            let (tx, rx) = mpsc::channel();
            if (!force || observers.force)
                && let Some(progress) = observers.last
            {
                report(progress);
            }
            observers.listeners.push(tx);
            Some((rx, observers.force))
        }
        Entry::Vacant(entry) => {
            entry.insert(Observers {
                force,
                ..Observers::default()
            });
            None
        }
    }
}

fn follows_to_the_end(
    updates: &mpsc::Receiver<Notice>,
    cancel: &AtomicBool,
    report: &mut dyn FnMut(Progress),
) -> Result<bool> {
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "Paused");
        match updates.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(Notice::Progress(progress)) => report(progress),
            Ok(Notice::Installed) => return Ok(true),
            Ok(Notice::Failed(error)) => bail!(error),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    ensure!(!cancel.load(Ordering::Relaxed), "Paused");
    Ok(false)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    use super::*;
    use crate::search::ModelProfile;

    struct Job {
        cancel: Arc<AtomicBool>,
        finish: mpsc::Sender<Result<()>>,
        thread: JoinHandle<Result<()>>,
    }

    fn start(key: &Key) -> Job {
        let cancel = Arc::new(AtomicBool::new(false));
        let (finish, finished) = mpsc::channel::<Result<()>>();
        let thread = thread::spawn({
            let (key, cancel) = (key.clone(), Arc::clone(&cancel));
            move || {
                share(&key, false, &cancel, &mut |_| {}, |_| {
                    finished.recv().unwrap()
                })
            }
        });
        Job {
            cancel,
            finish,
            thread,
        }
    }

    fn wait_until(ready: impl Fn() -> bool) {
        while !ready() {
            thread::yield_now();
        }
    }

    fn owner_and_joiner(name: &str) -> (Job, Job) {
        let key = (
            PathBuf::from(name),
            InstallTarget::Core(ModelProfile::default()),
        );
        let owner = start(&key);
        wait_until(|| active().contains_key(&key));
        let joiner = start(&key);
        wait_until(|| active()[&key].listeners.len() == 1);
        (owner, joiner)
    }

    #[test]
    fn a_job_resumed_before_the_paused_one_stopped_takes_over() {
        let (paused, resumed) = owner_and_joiner("paused");
        paused.cancel.store(true, Ordering::Relaxed);
        resumed.finish.send(Ok(())).unwrap();
        let stopped = Err(anyhow::anyhow!("Paused"));
        paused.finish.send(stopped).unwrap();
        assert!(paused.thread.join().unwrap().is_err());
        resumed.thread.join().unwrap().unwrap();
    }

    #[test]
    fn a_joined_job_ends_as_its_owner_does() {
        let (owner, joiner) = owner_and_joiner("finished");
        owner.finish.send(Ok(())).unwrap();
        joiner.thread.join().unwrap().unwrap();
        assert!(joiner.finish.send(Ok(())).is_err(), "it installed nothing");

        let (owner, joiner) = owner_and_joiner("failed");
        let offline = Err(anyhow::anyhow!("offline"));
        owner.finish.send(offline).unwrap();
        let error = joiner.thread.join().unwrap().unwrap_err();
        assert_eq!(error.to_string(), "offline");
    }
}
