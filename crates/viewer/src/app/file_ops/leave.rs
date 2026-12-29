use gpui_kit::base::Root;
use gpui_kit::component::WindowExt as _;
use gpui_kit::component::button::Button;
use gpui_kit::component::notification::Notification;
use gpui_kit::{Anchor, App, Context, Styled as _, Window, px};

use crate::app::AppView;
use crate::keys::CloseWindow;
use crate::update::Updater;

struct LeaveToast;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exit {
    Quit,
    Update,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::app) enum Leaving {
    #[default]
    No,
    OnceIdle(Exit),
    Quitting,
}

pub(crate) fn quit(cx: &mut App) {
    cx.defer(|cx| {
        let asked = cx.windows().into_iter().any(|window| {
            window
                .downcast::<Root>()
                .and_then(|root| {
                    root.update(cx, |root, window, cx| {
                        let app = root.view().clone().downcast::<AppView>().ok()?;
                        app.update(cx, |app, cx| app.leave(Exit::Quit, window, cx));
                        Some(())
                    })
                    .ok()
                    .flatten()
                })
                .is_some()
        });
        if !asked {
            cx.quit();
        }
    });
}

impl AppView {
    pub(in crate::app) fn close_window(
        &mut self,
        _: &CloseWindow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.leave(Exit::Quit, window, cx);
    }

    pub(crate) fn leave(&mut self, exit: Exit, window: &mut Window, cx: &mut Context<Self>) {
        self.leaving = Leaving::OnceIdle(exit);
        self.leave_if_idle(window, cx);
        if self.leaving != Leaving::OnceIdle(exit) {
            return;
        }
        let (message, now) = match exit {
            Exit::Quit => ("Quitting when file operations finish", "Quit Now"),
            Exit::Update => ("Restarting when file operations finish", "Restart Now"),
        };
        let view = cx.weak_entity();
        let note = Notification::new()
            .id::<LeaveToast>()
            .placement(Anchor::BottomRight)
            .ml_auto()
            .w(px(280.))
            .py_2()
            .px_3()
            .message(message)
            .autohide(false)
            .action(move |_, _, cx| {
                let view = view.clone();
                Button::new("leave-now")
                    .outline()
                    .label(now)
                    .on_click(cx.listener(move |toast, _, window, cx| {
                        toast.dismiss(window, cx);
                        let _alive = view.update(cx, |this, cx| this.leave_now(exit, cx));
                    }))
            });
        window.push_notification(note, cx);
    }

    pub(super) fn leave_if_idle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Leaving::OnceIdle(exit) = self.leaving
            && !self.file_op_running
            && self.pending_file_ops.is_empty()
        {
            window.remove_notification::<LeaveToast>(cx);
            self.leave_now(exit, cx);
        }
    }

    pub(super) fn stay(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.leaving, Leaving::OnceIdle(_)) {
            self.leaving = Leaving::No;
            window.remove_notification::<LeaveToast>(cx);
        }
    }

    fn leave_now(&mut self, exit: Exit, cx: &mut Context<Self>) {
        self.leaving = match exit {
            Exit::Quit => {
                self.stop_mcp();
                cx.quit();
                Leaving::Quitting
            }
            Exit::Update => {
                if let Some(updater) = &self.updater {
                    updater.update(cx, Updater::install);
                }
                Leaving::No
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::Duration;

    use gpui_kit::component::WindowExt as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, VisualTestContext};

    use super::{Exit, Leaving};
    use crate::app::AppView;
    use crate::app::file_ops::QueuedFileOp;
    use crate::keys::{CloseWindow, InstallUpdate, Quit};
    use crate::testing::open_app;
    use crate::update::{How, Updater};
    use crate::{Session, TrashBackend, open_main_window};

    struct Opened {
        root: PathBuf,
        window: AnyWindowHandle,
        app: Entity<AppView>,
        _dir: tempfile::TempDir,
        _trash: tempfile::TempDir,
    }

    fn open(cx: &mut TestAppContext, trash_works: bool) -> Opened {
        let dir = tempfile::tempdir().unwrap();
        let trash = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        for name in ["a.txt", "b.txt", "c.txt"] {
            fs::write(root.join(name), name).unwrap();
        }
        let session = Session {
            trash_backend: if trash_works {
                TrashBackend::Directory(trash.path().to_path_buf())
            } else {
                TrashBackend::Unavailable
            },
            ..Session::default()
        };
        let (window, app) = open_app(cx, root.clone(), session);
        Opened {
            root,
            window,
            app,
            _dir: dir,
            _trash: trash,
        }
    }

    #[gpui_kit::test]
    fn quitting_waits_for_every_file_operation_asked_for(cx: &mut TestAppContext) {
        let opened = open(cx, true);
        let (first, second) = (opened.root.join("a.txt"), opened.root.join("b.txt"));
        let leaving = cx
            .update_window(opened.window, |_, window, cx| {
                opened.app.update(cx, |app, cx| {
                    app.start_trash(vec![first.clone()], window, cx);
                    app.start_trash(vec![second.clone()], window, cx);
                    app.leave(Exit::Quit, window, cx);
                    app.leaving
                })
            })
            .unwrap();
        assert_eq!(leaving, Leaving::OnceIdle(Exit::Quit), "it left the files");
        cx.run_until_parked();
        assert!(!first.exists() && !second.exists());
        assert_eq!(
            opened.app.read_with(cx, |app, _| app.leaving),
            Leaving::Quitting
        );
    }

    #[gpui_kit::test]
    fn an_operation_that_fails_or_asks_keeps_the_app_open(cx: &mut TestAppContext) {
        let opened = open(cx, false);
        let path = opened.root.join("a.txt");
        for (asks, op) in [
            (
                false,
                QueuedFileOp::Rename {
                    path: path.clone(),
                    new_name: "b.txt".to_owned(),
                    enforce_workspace: false,
                },
            ),
            (
                true,
                QueuedFileOp::Trash {
                    op_id: 0,
                    paths: vec![path.clone()],
                    enforce_workspace: false,
                },
            ),
        ] {
            cx.update_window(opened.window, |_, window, cx| {
                opened.app.update(cx, |app, cx| {
                    app.enqueue_file_op(op, window, cx);
                    app.leave(Exit::Quit, window, cx);
                });
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(opened.window, |_, window, cx| {
                assert_eq!(window.has_active_dialog(cx), asks);
                assert_eq!(opened.app.read(cx).leaving, Leaving::No, "asks: {asks}");
            })
            .unwrap();
        }
    }

    #[gpui_kit::test]
    fn quit_now_leaves_an_operation_that_never_ends(cx: &mut TestAppContext) {
        let opened = open(cx, true);
        cx.update_window(opened.window, |_, window, cx| {
            opened.app.update(cx, |app, cx| {
                app.file_op_running = true;
                app.leave(Exit::Quit, window, cx);
                assert_eq!(app.leaving, Leaving::OnceIdle(Exit::Quit));
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        cx.update_window(opened.window, |_, window, cx| {
            window.render_frame(cx);
            window.click("leave-now", cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            opened.app.read_with(cx, |app, _| app.leaving),
            Leaving::Quitting
        );
    }

    #[gpui_kit::test]
    fn an_update_that_restarts_the_app_waits_and_no_other_does(cx: &mut TestAppContext) {
        let opened = open(cx, true);
        for (how, waits) in [(How::Restart, true), (How::Install, false)] {
            let updater = cx.new(|cx| Updater::offering_its_page(how, cx));
            cx.update_window(opened.window, |_, window, cx| {
                opened.app.update(cx, |app, cx| {
                    app.updater = Some(updater.clone());
                    app.file_op_running = true;
                    app.install_update(&InstallUpdate, window, cx);
                });
                assert_eq!(updater.read(cx).offer().is_some(), waits, "{how:?}");
                opened
                    .app
                    .update(cx, |app, cx| app.finish_file_op(window, cx));
                assert!(updater.read(cx).offer().is_none(), "{how:?}");
            })
            .unwrap();
        }
    }

    #[gpui_kit::test]
    fn a_restart_that_fails_no_longer_says_it_is_coming(cx: &mut TestAppContext) {
        let opened = open(cx, true);
        let updater = cx.new(|cx| Updater::offering_its_page(How::Restart, cx));
        let says_so = |cx: &mut TestAppContext| {
            cx.run_until_parked();
            cx.executor().advance_clock(Duration::from_secs(1));
            cx.run_until_parked();
            cx.update_window(opened.window, |_, window, cx| {
                window.render_frame(cx);
                window.try_find("leave-now").is_some()
            })
            .unwrap()
        };
        cx.update_window(opened.window, |_, window, cx| {
            opened.app.update(cx, |app, cx| {
                app.updater = Some(updater);
                app.file_op_running = true;
                app.install_update(&InstallUpdate, window, cx);
            });
        })
        .unwrap();
        assert!(says_so(cx));
        cx.update_window(opened.window, |_, window, cx| {
            let app = &opened.app;
            app.update(cx, |app, cx| app.finish_file_op(window, cx));
        })
        .unwrap();
        assert!(!says_so(cx));
    }

    #[gpui_kit::test]
    fn every_way_to_quit_waits(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "a").unwrap();
        let opening = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
            open_main_window(vec![dir.path().to_path_buf()], None, false, false, cx)
        });
        cx.run_until_parked();
        let (window, app) = futures::FutureExt::now_or_never(opening).unwrap().unwrap();
        for way in [
            "the menu",
            "Close Window",
            "the close button",
            "the menu over a dialog",
        ] {
            app.update(cx, |app, _| {
                app.leaving = Leaving::No;
                app.file_op_running = true;
            });
            let mut visual = VisualTestContext::from_window(window, cx);
            match way {
                "the menu" => visual.dispatch_action(Quit),
                "Close Window" => visual.dispatch_action(CloseWindow),
                "the close button" => assert!(!visual.simulate_close()),
                _ => {
                    visual.update(|window, cx| {
                        window.open_alert_dialog(cx, |alert, _, _| alert.title("Open"));
                    });
                    visual.run_until_parked();
                    visual.dispatch_action(Quit);
                }
            }
            visual.run_until_parked();
            assert_eq!(
                app.read_with(cx, |app, _| app.leaving),
                Leaving::OnceIdle(Exit::Quit),
                "{way}"
            );
        }
    }
}
