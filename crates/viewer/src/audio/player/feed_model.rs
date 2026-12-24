use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use shuttle::{sync, thread};

#[expect(
    clippy::duplicate_mod,
    dead_code,
    reason = "the model runs the app's own source on shuttle's threads, and only the decoder's side of it"
)]
#[path = "feed.rs"]
mod feed;

fn decode(feed: &feed::Feed, length: u64) {
    while let Some(work) = feed.next_work() {
        let end = work.frame + work.frames as u64;
        feed.deliver(
            &work,
            (work.frame <= length).then(|| feed::Chunk {
                samples: vec![0.0; work.frames].into(),
                first_frame: work.frame,
                ended: end >= length,
            }),
        );
    }
}

fn while_a_track_is_let_go(sought: &'static [u64], length: u64) {
    shuttle::check_dfs(
        move || {
            let feed = Arc::new(feed::Feed::new(0, 1, 2));
            let shared = Arc::clone(&feed);
            let decoder = thread::spawn(move || decode(&shared, length));
            for &target in sought {
                feed.seek(&mut feed.lock(), target);
                assert_eq!(feed.lock().start_frame, target, "a late chunk moved it");
            }
            feed.close();
            decoder.join().expect("the decoder ends");
        },
        None,
    );
}

#[test]
fn a_decoder_ends_with_its_track_whatever_it_was_doing() {
    while_a_track_is_let_go(&[], 100);
    while_a_track_is_let_go(&[], 2);
    while_a_track_is_let_go(&[50], 100);
    while_a_track_is_let_go(&[50], 10);
}

#[test]
fn sound_that_is_there_is_heard_whatever_the_decoder_is_doing() {
    let orders = Arc::new(AtomicUsize::new(0));
    let tried = Arc::clone(&orders);
    shuttle::check_dfs(
        move || {
            tried.fetch_add(1, Ordering::Relaxed);
            let feed = Arc::new(feed::Feed::new(0, 1, 2));
            let shared = Arc::clone(&feed);
            let decoder = thread::spawn(move || decode(&shared, 100));
            let mut ring = feed.lock();
            while ring.buffered_frames() == 0 {
                ring = feed.wait(ring);
            }
            drop(ring);
            let mut ring = feed.to_play().expect("the sound is there");
            assert!(ring.buffered_frames() > 0);
            ring.consume_to(1);
            feed.refill(&ring);
            drop(ring);
            feed.close();
            decoder.join().expect("the decoder ends");
        },
        None,
    );
    let orders = orders.load(Ordering::Relaxed);
    assert!(orders > 100, "{orders} orders");
}
