use anyhow::Result;

use super::sync::atomic::{AtomicBool, Ordering};
use super::sync::mpsc;
use super::thread;

pub(super) fn prefetched_with_slots<T: Send, P: Send>(
    slots: usize,
    batches: Vec<T>,
    prepare: impl Fn(&T) -> P + Send,
    mut consume: impl FnMut(T, P) -> Result<bool>,
) -> (Vec<T>, Result<()>) {
    if slots == 0 {
        let mut iter = batches.into_iter();
        let mut outcome = Ok(());
        for batch in &mut iter {
            let prepared = prepare(&batch);
            match consume(batch, prepared) {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    outcome = Err(error);
                    break;
                }
            }
        }
        return (iter.collect(), outcome);
    }
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        let (tx, rx) = mpsc::sync_channel(slots);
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
