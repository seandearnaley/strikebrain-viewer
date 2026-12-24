use std::sync::Arc;

use shuttle::{sync, thread};

#[expect(
    clippy::duplicate_mod,
    dead_code,
    reason = "the model runs the app's own source on shuttle's threads, and only the decoder's side of it"
)]
#[path = "feed.rs"]
mod feed;

fn while_a_track_is_let_go(sought: &'static [u64], length: u64) {
    shuttle::check_dfs(
        move || {
            let feed = Arc::new(feed::Feed::new(0, 1, 2));
            let shared = Arc::clone(&feed);
            let decoder = thread::spawn(move || {
                while let Some(work) = shared.next_work() {
                    let end = work.frame + work.frames as u64;
                    shared.deliver(
                        &work,
                        (work.frame <= length).then(|| feed::Chunk {
                            samples: vec![0.0; work.frames].into(),
                            first_frame: work.frame,
                            ended: end >= length,
                        }),
                    );
                }
            });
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
