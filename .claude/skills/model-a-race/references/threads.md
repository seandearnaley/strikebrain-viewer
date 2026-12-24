# Threads, channels, locks and atomics

Move the concurrent part into a file of its own, small and generic over its data, that takes its primitives from its parent:

```rust
// handoff.rs
use super::sync::atomic::{AtomicBool, Ordering};
use super::sync::mpsc;
use super::thread;
```

The app's parent module has `use std::{sync, thread};`. The model includes the same file again, under shuttle's:

```rust
// handoff_model.rs, declared with #[cfg(test)]
use shuttle::{sync, thread};

#[expect(clippy::duplicate_mod, reason = "the model runs the app's own source on shuttle's threads and channels")]
#[path = "handoff.rs"]
mod handoff;

#[test]
fn every_job_is_done_or_given_back() {
    shuttle::check_dfs(
        || {
            let (done, given_back) = handoff::run(vec![0, 1, 2, 3], |job| job != 1);
            assert_eq!([done, given_back].concat(), [0, 1, 2, 3]);
        },
        None,
    );
}
```

`check_dfs` with `None` tries every order, so passing is a proof for that size and failing is the same every time.

Size the input by what can be in flight at once. A channel of two holds up at most four items: one taken, two queued, one waiting for room. Three items need up to 10,000 orders for each way out, four up to 100,000, so cover the ways out with three and use four only for the producer that is blocked. If it still does not finish in a few seconds, use `check_random_with_seed` with a fixed seed, and say that it samples.

For the number of orders, `Runner::new(DfsScheduler::new(None, false), Config::default()).run(...)` returns it.

shuttle is a dev-dependency (`shuttle = "0.9.12"`; the cooldown in `.cargo/config.toml` picks a version at least a week old). It treats every atomic as `SeqCst`, so it cannot find a bug that needs `Relaxed` to misbehave. loom can, but has no `sync_channel` and no scoped threads. Read the vendored source before using a call that is not shown here.
