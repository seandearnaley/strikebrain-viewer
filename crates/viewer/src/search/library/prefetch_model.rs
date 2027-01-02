use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use shuttle::{sync, thread};

#[expect(
    clippy::duplicate_mod,
    reason = "the model runs the app's own source on shuttle's threads and channels"
)]
#[path = "prefetch.rs"]
mod prefetch;

const MAX_SLOTS: usize = 2;

fn in_every_order(count: usize, last: usize, stop: fn() -> Result<bool>) -> BTreeSet<usize> {
    let batches_prepared = Arc::new(Mutex::new(BTreeSet::new()));
    let seen = Arc::clone(&batches_prepared);
    shuttle::check_dfs(
        move || {
            let prepared = AtomicUsize::new(0);
            let mut used = Vec::new();
            let (left, outcome) = prefetch::prefetched_with_slots(
                MAX_SLOTS,
                (0..count).collect(),
                |batch| {
                    prepared.fetch_add(1, Ordering::Relaxed);
                    batch * 10
                },
                |batch, ready| {
                    assert_eq!(ready, batch * 10);
                    used.push(batch);
                    if batch == last { stop() } else { Ok(true) }
                },
            );
            let batches: Vec<_> = (0..count).collect();
            let (to_use, to_give_back) = batches.split_at(count.min(last + 1));
            assert_eq!((&*used, &*left), (to_use, to_give_back));
            let expected = if last < count { stop() } else { Ok(true) };
            assert_eq!(
                outcome.map_err(|error| error.to_string()),
                expected.map(drop).map_err(|error| error.to_string())
            );
            let mut seen = seen.lock().expect("one order runs at a time");
            seen.insert(prepared.into_inner());
        },
        None,
    );
    let mut seen = batches_prepared.lock().expect("every order passed");
    std::mem::take(&mut *seen)
}

fn at_every_batch_and_never(stop: fn() -> Result<bool>) {
    for count in 0..=3 {
        for last in 0..=count {
            in_every_order(count, last, stop);
        }
    }
}

#[test]
fn stopped_anywhere_every_batch_is_used_or_given_back_once_in_order() {
    at_every_batch_and_never(|| Ok(false));
}

#[test]
fn failed_anywhere_every_batch_is_used_or_given_back_once_in_order() {
    at_every_batch_and_never(|| bail!("Paused"));
}

#[test]
fn serial_and_single_slot_modes_preserve_order_and_return_unconsumed_batches() {
    for slots in [0, 1] {
        for stop in [|| Ok(false), || bail!("Paused")] {
            for count in 0..=3 {
                for last in 0..=count {
                    shuttle::check_dfs(
                        move || {
                            let mut used = Vec::new();
                            let (left, outcome) = prefetch::prefetched_with_slots(
                                slots,
                                (0..count).collect(),
                                |batch| batch * 10,
                                |batch, ready| {
                                    assert_eq!(ready, batch * 10);
                                    used.push(batch);
                                    if batch == last { stop() } else { Ok(true) }
                                },
                            );
                            let batches: Vec<_> = (0..count).collect();
                            let (to_use, to_give_back) = batches.split_at(count.min(last + 1));
                            assert_eq!((&*used, &*left), (to_use, to_give_back));
                            let expected = if last < count { stop() } else { Ok(true) };
                            assert_eq!(
                                outcome.map_err(|error| error.to_string()),
                                expected.map(drop).map_err(|error| error.to_string())
                            );
                        },
                        None,
                    );
                }
            }
        }
    }
}

#[test]
fn no_batch_is_lost_from_a_producer_waiting_for_room() {
    let taken_queued_and_waiting = 1 + MAX_SLOTS + 1;
    let however_far_ahead: BTreeSet<_> = (1..=taken_queued_and_waiting).collect();
    for stop in [|| Ok(false), || bail!("Paused")] {
        let prepared = in_every_order(taken_queued_and_waiting, 0, stop);
        assert_eq!(prepared, however_far_ahead, "the search was cut short");
    }
}
