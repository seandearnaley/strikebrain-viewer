use anyhow::Result;

use super::sync::atomic::{AtomicBool, Ordering};
use super::sync::mpsc;
use super::thread;

/// Bounded in-flight pre-decoded image batches between I/O workers and GPU.
pub(super) const SLOTS: usize = 2;

/// Prepares `batches` in order on another thread, a few ahead of `consume`,
/// which takes each with what was made of it and says whether to go on.
/// Gives back the batches it did not take.
pub(super) fn prefetched<T: Send, P: Send>(
    batches: Vec<T>,
    prepare: impl Fn(&T) -> P + Send,
    mut consume: impl FnMut(T, P) -> Result<bool>,
) -> (Vec<T>, Result<()>) {
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(SLOTS);
        let stop = &stop;
        let producer = scope.spawn(move || {
            let mut batches = batches.into_iter();
            while !stop.load(Ordering::Relaxed)
                && let Some(batch) = batches.next()
            {
                let prepared = prepare(&batch);
                if tx.send((batch, prepared)).is_err() {
                    break;
                }
            }
            batches.collect::<Vec<T>>()
        });
        let (mut left, mut outcome) = (Vec::new(), Ok(()));
        for (batch, prepared) in &rx {
            if stop.load(Ordering::Relaxed) {
                left.push(batch);
                continue;
            }
            match consume(batch, prepared) {
                Ok(true) => {}
                Ok(false) => stop.store(true, Ordering::Relaxed),
                Err(error) => {
                    stop.store(true, Ordering::Relaxed);
                    outcome = Err(error);
                }
            }
        }
        match producer.join() {
            Ok(rest) => left.extend(rest),
            Err(panic) => std::panic::resume_unwind(panic),
        }
        (left, outcome)
    })
}
