use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui_kit::{AppContext as _, Context, Task};

use super::{AudioEngine, decode_without_waveform};

const END_CHECK: Duration = Duration::from_millis(80);

pub(crate) struct Audition {
    engine: AudioEngine,
    current: Option<Current>,
}

struct Current {
    path: Arc<Path>,
    cancel: Arc<AtomicBool>,
    _task: Task<()>,
}

impl Audition {
    pub(crate) fn new(engine: AudioEngine) -> Self {
        Self {
            engine,
            current: None,
        }
    }

    pub(crate) fn path(&self) -> Option<Arc<Path>> {
        self.current
            .as_ref()
            .map(|current| Arc::clone(&current.path))
    }

    pub(crate) fn stop(&mut self) {
        if let Some(current) = self.current.take() {
            current.cancel.store(true, Ordering::Relaxed);
            self.engine.unload(&current.path);
        }
    }

    pub(crate) fn stop_unless(&mut self, kept: impl FnOnce(&Path) -> bool) {
        if self
            .current
            .as_ref()
            .is_some_and(|playing| !kept(&playing.path))
        {
            self.stop();
        }
    }

    pub(crate) fn release(&mut self, paths: &[PathBuf]) {
        self.stop_unless(|playing| !paths.iter().any(|path| playing.starts_with(path)));
    }

    pub(crate) fn toggle<V: 'static>(
        &mut self,
        path: Arc<Path>,
        start_ms: u64,
        held_by: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        if self.engine.is_playing_path(&path) {
            self.stop();
            cx.notify();
        } else {
            self.play(path, start_ms, Duration::ZERO, held_by, cx);
        }
    }

    pub(crate) fn play<V: 'static>(
        &mut self,
        path: Arc<Path>,
        start_ms: u64,
        delay: Duration,
        held_by: fn(&mut V) -> &mut Self,
        cx: &mut Context<V>,
    ) {
        self.stop();
        let engine = self.engine.clone();
        let sound = Arc::clone(&path);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&cancel);
        let task = cx.spawn(async move |view, cx| {
            cx.background_executor().timer(delay).await;
            let file = Arc::clone(&sound);
            let decoded = cx
                .background_spawn(async move { decode_without_waveform(&file, &cancelled) })
                .await;
            if let Ok(decoded) = decoded {
                engine.load(Arc::clone(&sound), &decoded, start_ms, true);
                drop(view.update(cx, |_, cx| cx.notify()));
                while engine.is_playing_path(&sound) {
                    cx.background_executor().timer(END_CHECK).await;
                }
            }
            drop(view.update(cx, |view, cx| {
                held_by(view).stop();
                cx.notify();
            }));
        });
        self.current = Some(Current {
            path,
            cancel,
            _task: task,
        });
    }
}

impl Drop for Audition {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Entity, TestAppContext};

    use super::*;
    use crate::audio::AudioOutput;
    use crate::audio::decode::write_test_wav;

    struct Shelf {
        audition: Audition,
        notified: usize,
    }

    fn shelf(cx: &mut TestAppContext) -> (Entity<Shelf>, AudioEngine) {
        let engine = AudioEngine::new(AudioOutput::Silent, cx.executor());
        let shelf = cx.new(|cx| {
            cx.observe_self(|shelf: &mut Shelf, _| shelf.notified += 1)
                .detach();
            Shelf {
                audition: Audition::new(engine.clone()),
                notified: 0,
            }
        });
        (shelf, engine)
    }

    fn play(cx: &mut TestAppContext, shelf: &Entity<Shelf>, path: &Arc<Path>, delay_ms: u64) {
        let delay = Duration::from_millis(delay_ms);
        shelf.update(cx, |shelf, cx| {
            let path = Arc::clone(path);
            shelf.audition.play(path, 0, delay, |s| &mut s.audition, cx);
        });
    }

    fn sound(dir: &Path, name: &str) -> Arc<Path> {
        let path = dir.join(name);
        write_test_wav(&path, 16_000, 1, &[900; 3_200], None, None).unwrap();
        path.into()
    }

    #[gpui_kit::test]
    fn an_audition_lets_go_of_its_sound_when_it_ends(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let kick = sound(dir.path(), "kick.wav");
        let (shelf, engine) = shelf(cx);
        play(cx, &shelf, &kick, 0);
        cx.run_until_parked();
        assert!(engine.is_playing_path(&kick));
        let before = shelf.read_with(cx, |shelf, _| shelf.notified);
        cx.executor().advance_clock(Duration::from_millis(300));
        cx.run_until_parked();
        assert_eq!(engine.snapshot().path, None);
        shelf.read_with(cx, |shelf, _| {
            assert!(shelf.audition.current.is_none());
            assert!(shelf.notified > before, "the button is drawn again");
        });
    }

    #[gpui_kit::test]
    fn moving_on_or_leaving_stops_the_sound_and_its_decoding(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (kick, snare) = (
            sound(dir.path(), "kick.wav"),
            sound(dir.path(), "snare.wav"),
        );
        let (shelf, engine) = shelf(cx);
        let cancel = |cx: &mut TestAppContext| {
            shelf.read_with(cx, |shelf, _| {
                Arc::clone(&shelf.audition.current.as_ref().unwrap().cancel)
            })
        };
        play(cx, &shelf, &kick, 0);
        let first = cancel(cx);
        play(cx, &shelf, &snare, 0);
        let second = cancel(cx);
        assert!(first.load(Ordering::Relaxed) && !second.load(Ordering::Relaxed));
        cx.run_until_parked();
        assert!(engine.is_playing_path(&snare));
        shelf.update(cx, |shelf, _| shelf.audition.stop());
        assert!(second.load(Ordering::Relaxed));
        assert_eq!(engine.snapshot().path, None);
    }

    #[gpui_kit::test]
    fn a_file_let_go_while_it_decodes_never_plays(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let kick = sound(dir.path(), "kick.wav");
        let (shelf, engine) = shelf(cx);
        play(cx, &shelf, &kick, 0);
        shelf.update(cx, |shelf, _| {
            shelf.audition.release(&[dir.path().join("snare.wav")]);
            assert!(shelf.audition.current.is_some());
            shelf.audition.release(&[dir.path().to_owned()]);
        });
        cx.run_until_parked();
        assert!(!engine.is_playing());
    }

    #[gpui_kit::test]
    fn a_delayed_audition_passed_over_never_plays(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let kick = sound(dir.path(), "kick.wav");
        let (shelf, engine) = shelf(cx);
        play(cx, &shelf, &kick, 100);
        cx.executor().advance_clock(Duration::from_millis(99));
        cx.run_until_parked();
        assert!(!engine.is_playing());
        cx.executor().advance_clock(Duration::from_millis(1));
        cx.run_until_parked();
        assert!(engine.is_playing_path(&kick));
    }

    #[gpui_kit::test]
    fn a_file_that_does_not_play_leaves_nothing_behind(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let (shelf, _) = shelf(cx);
        play(cx, &shelf, &dir.path().join("gone.wav").into(), 0);
        cx.run_until_parked();
        shelf.read_with(cx, |shelf, _| assert!(shelf.audition.current.is_none()));
    }
}
