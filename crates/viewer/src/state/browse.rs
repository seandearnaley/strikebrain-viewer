//! Listing only the directories the person opens during a slow initial scan.
//! The full scan owns search, saved views and overlap resolution. Both use
//! the ordinary explorer tree and its path-based handoff.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use explorer::{DirectoryOutline, HeldNode, ScanOptions, Tree};
use futures::StreamExt as _;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui_kit::{AppContext as _, Context, Result, Task};

use super::AppState;
use super::folders::Reveal;
use super::scan::os_message;

/// One serial reader per slow initial scan. Dropping it also cancels a
/// listing that is already executing on a worker thread.
pub(super) struct Browse {
    requests: UnboundedSender<PathBuf>,
    cancel: Arc<AtomicBool>,
    _task: Task<Result<()>>,
}

impl Drop for Browse {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl AppState {
    pub(super) fn start_browsing(&mut self, key: u64, generation: u64, cx: &mut Context<Self>) {
        let Some(folder) = self.folder(key) else {
            return;
        };
        let root = folder.path.clone();
        // A full tree already on screen stays intact on Refresh. A saved
        // whole-folder check needs all its descendants to restore.
        // The path is not known to be the folder's own until it resolves.
        if folder.file
            || folder.shown
            || folder.pending_resolve.is_some()
            || folder
                .waiting
                .as_ref()
                .is_some_and(|saved| !saved.selection.folders.is_empty())
            || self
                .folders
                .iter()
                .any(|other| other.key != key && other.path.starts_with(&root))
        {
            return;
        }
        let options = ScanOptions {
            show_ignored: self.show_ignored,
        };
        let (requests, mut paths) = unbounded::<PathBuf>();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let saved = folder.waiting.clone().or_else(|| {
            let explorer = self.explorer.as_ref()?;
            let tree = explorer.tree();
            let top = tree.node(self.folder_node(&root)?)?;
            Some(explorer.snapshot().folder(top))
        });
        let task = cx.spawn(async move |this, cx| {
            let initial_cancel = Arc::clone(&stop);
            let (mut outline, first) = match cx
                .background_spawn(async move {
                    DirectoryOutline::open(&root, options, saved.as_ref(), &initial_cancel)
                })
                .await
            {
                Ok(outline) => outline,
                Err(err) => {
                    return this.update(cx, |this, cx| {
                        this.outline_error(key, generation, &err.to_string(), cx);
                    });
                }
            };
            this.update(cx, |this, cx| {
                this.show_outline(key, generation, &first, cx);
            })?;
            drop(first);
            while let Some(path) = paths.next().await {
                let stop = stop.clone();
                let (updated, tree) = cx
                    .background_spawn(async move {
                        let tree = outline.read(&path, &stop);
                        (outline, tree)
                    })
                    .await;
                outline = updated;
                match tree {
                    Ok(None) => {}
                    Ok(Some(tree)) => {
                        this.update(cx, |this, cx| this.show_outline(key, generation, &tree, cx))?;
                    }
                    Err(err) => {
                        return this.update(cx, |this, cx| {
                            this.outline_error(key, generation, &err.to_string(), cx);
                        });
                    }
                }
            }
            Ok(())
        });
        if let Some(folder) = self.folder_mut(key) {
            folder.browse = Some(Browse {
                requests,
                cancel,
                _task: task,
            });
        }
    }

    pub(super) fn outline_error(
        &mut self,
        key: u64,
        generation: u64,
        message: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(folder) = self
            .folder_mut(key)
            .filter(|folder| folder.generation == generation && folder.browse.is_some())
        {
            folder.error = Some(os_message(message).to_owned().into());
            folder.browse = None;
            cx.notify();
        }
    }

    pub(super) fn show_outline(
        &mut self,
        key: u64,
        generation: u64,
        tree: &Tree,
        cx: &mut Context<Self>,
    ) {
        let Some(folder) = self.folder(key) else {
            return;
        };
        let root = tree.root_path();
        if folder.generation != generation
            || folder.browse.is_none()
            || self
                .folders
                .iter()
                .any(|other| other.key != key && tree.find_abs(&other.path).is_some())
        {
            return;
        }
        let first = self.folder_node(root).is_none();
        let due = folder.reveal == Reveal::Due;
        let before = self.before();
        match self.install_folder(key, root, tree, false) {
            Ok(map) => {
                if first
                    && let Some(saved) = self
                        .folder_mut(key)
                        .and_then(|folder| folder.waiting.take())
                {
                    self.restore_folder(&saved);
                }
                if first && due {
                    // The listing so far cannot say that a filter hides the
                    // folder, so it never clears one: the full scan can.
                    if let Some(node) = self.folder_node(root)
                        && let Some(row) = self.explorer.as_mut().and_then(|e| {
                            let tree = Arc::clone(e.tree());
                            e.reveal(tree.node(node)?)
                        })
                    {
                        self.set_focus(node, row);
                        if let Some(folder) = self.folder_mut(key) {
                            folder.reveal = Reveal::Done;
                        }
                    }
                    self.rows_replaced(cx);
                } else {
                    self.landed_keeping(before, &map, cx);
                }
                cx.notify();
            }
            Err(err) => self.outline_error(key, generation, &err.to_string(), cx),
        }
    }

    /// A person navigating the provisional tree has chosen their place.
    /// Finishing a launch must not take them back to its saved row or file.
    pub(super) fn use_browsed_row(&mut self, node: HeldNode) {
        if self.restore.is_some()
            && self.explorer.as_ref().is_some_and(|e| {
                let tree = e.tree();
                tree.node(node).is_some_and(|id| tree.is_partial(id))
            })
        {
            self.restore = None;
            self.restore_top = None;
        }
    }

    /// The normal disclosure opens now; its children arrive from this reader
    /// or the full index, whichever gets there first.
    pub(super) fn read_open_directory(&self, node: HeldNode) {
        let Some(explorer) = &self.explorer else {
            return;
        };
        let tree = explorer.tree();
        let Some(id) = tree.node(node) else {
            return;
        };
        if !tree.is_partial(id)
            || (!explorer.is_open(id) && self.current != Some(node))
            || !tree.children(id).is_empty()
        {
            return;
        }
        let Some(top) = tree.folder_of(id) else {
            return;
        };
        let root = tree.abs_path(top);
        if let Some(browse) = self
            .folders
            .iter()
            .find(|folder| folder.path == root)
            .and_then(|folder| folder.browse.as_ref())
        {
            browse
                .requests
                .unbounded_send(tree.abs_path(id))
                .expect("a live directory reader owns its receiver");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use explorer::{ScanOptions, scan};
    use gpui_kit::TestAppContext;

    use super::*;
    use crate::state::{Launch, Motion};

    /// Hold back the recursive result, then drive the ordinary slow-scan
    /// signal. The directory reader runs against the real fixture.
    fn browsing(cx: &mut TestAppContext, root: &Path) -> (gpui_kit::Entity<AppState>, u64) {
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.to_owned()]), cx));
        let generation = state.update(cx, |state, _| {
            state.folders[0].scan_task = None;
            state.folders[0].pending_resolve = None;
            state.folders[0].generation
        });
        cx.executor().advance_clock(super::super::scan::SLOW_SCAN);
        cx.run_until_parked();
        (state, generation)
    }

    #[gpui_kit::test]
    fn a_slow_folder_can_be_browsed_and_checked_before_its_full_index_lands(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("art/more")).unwrap();
        fs::write(dir.path().join("art/demo.txt"), "demo").unwrap();
        fs::write(dir.path().join("art/more/later.txt"), "").unwrap();
        let path = explorer::canonical(dir.path()).unwrap();
        let (state, generation) = browsing(cx, &path);
        state.update(cx, |state, cx| {
            let explorer = state.explorer().unwrap();
            assert_eq!(explorer.rows().len(), 2);
            assert!(
                explorer
                    .tree()
                    .find_abs(&path.join("art/demo.txt"))
                    .is_none()
            );
            state.move_focus(Motion::Down(1), cx);
            let explorer = state.explorer().unwrap();
            let directory = explorer.tree().node(state.focus().unwrap()).unwrap();
            assert!(!explorer.can_check(directory));
            state.toggle_focus_check(cx);
            assert_eq!(state.selected_count(), 0);
            state.expand(cx);
        });
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            state.move_focus(Motion::Last, cx);
            state.toggle_focus_check(cx);
            let file = path.join("art/demo.txt");
            let current = |state: &AppState| {
                let (explorer, current) = state.current_node().unwrap();
                explorer.tree().abs_path(current)
            };
            assert_eq!(current(state), file);
            let saved = state.take_snapshot().named();
            assert_eq!(saved.folders[0].selection.files, ["art/demo.txt"]);
            let complete = scan(&path, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
            state.finish_scan(0, generation, Ok(Arc::new(complete)), cx);
            assert_eq!(current(state), file);
            assert_eq!(state.selected_count(), 1);
            assert_eq!(state.focus(), state.current());
            assert!(
                state
                    .explorer()
                    .unwrap()
                    .tree()
                    .find_abs(&path.join("art/more/later.txt"))
                    .is_some()
            );
        });
    }

    #[gpui_kit::test]
    fn removing_a_browsable_folder_rejects_both_its_late_results(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("nested")).unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let (state, generation) = browsing(cx, &root);
        state.update(cx, |state, cx| {
            let top = state.folder_node(&root).unwrap();
            state.remove_folder(top, cx);
            let tree = scan(&root, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
            state.show_outline(0, generation, &tree, cx);
            state.finish_scan(0, generation, Ok(Arc::new(tree)), cx);
            assert!(state.is_empty());
        });
    }

    #[gpui_kit::test]
    fn a_slow_folder_keeps_a_filter_that_only_a_deep_file_matches(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("art/more")).unwrap();
        fs::write(dir.path().join("art/more/later.txt"), "").unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        let generation = state.update(cx, |state, cx| {
            state.folders[0].scan_task = None;
            state.folders[0].pending_resolve = None;
            state.set_query("later", cx);
            state.folders[0].generation
        });
        cx.executor().advance_clock(super::super::scan::SLOW_SCAN);
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            // The listing so far holds `art` alone, which does not match.
            assert!(
                state.folder_node(&root).is_some(),
                "the outline is on screen"
            );
            assert_eq!(state.query(), "later");
            let tree = scan(&root, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
            state.finish_scan(0, generation, Ok(Arc::new(tree)), cx);
            assert_eq!(state.query(), "later");
            let later = state.listed(&root.join("art/more/later.txt")).unwrap();
            let explorer = state.explorer().unwrap();
            let later = explorer.tree().node(later).unwrap();
            assert!(explorer.row_of(later).is_some());
        });
    }

    /// Two slow folders, read as far as their outlines under a filter that
    /// `art` alone passes: `first`, from the launch, and `second`. Clicks
    /// the row of `art`, then lets `second`'s scan land.
    fn land_second(cx: &mut TestAppContext, added: bool, deep: &str) -> (Landed, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let base = explorer::canonical(dir.path()).unwrap();
        fs::create_dir_all(base.join("first/art")).unwrap();
        fs::create_dir_all(base.join("second/more/deep")).unwrap();
        fs::write(base.join("first/art.txt"), "").unwrap();
        fs::write(base.join("second/more/deep").join(deep), "").unwrap();
        let (first, second) = (base.join("first"), base.join("second"));
        let at_launch = if added {
            vec![first.clone()]
        } else {
            vec![first.clone(), second.clone()]
        };
        let state = cx.new(|cx| AppState::new(Launch::Folders(at_launch), cx));
        state.update(cx, |state, cx| {
            state.set_query("art", cx);
            if added {
                state.open_paths(vec![second.clone()], Vec::new(), cx);
            }
            for folder in &mut state.folders {
                folder.scan_task = None;
                folder.pending_resolve = None;
            }
        });
        cx.executor().advance_clock(super::super::scan::SLOW_SCAN);
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            state.move_focus(Motion::Last, cx);
            assert_eq!(state.focus(), state.listed(&first.join("art.txt")));
            let folder = state.folders.iter().find(|f| f.path == second).unwrap();
            let (key, generation) = (folder.key, folder.generation);
            let tree = scan(&second, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
            state.finish_scan(key, generation, Ok(Arc::new(tree)), cx);
            let tree = state.explorer().unwrap().tree();
            let focus = tree.abs_path(tree.node(state.focus().unwrap()).unwrap());
            let now = Landed {
                focus: focus.strip_prefix(&base).unwrap().to_owned(),
                query: state.query().to_owned(),
            };
            (now, base.clone())
        })
    }

    struct Landed {
        focus: PathBuf,
        query: String,
    }

    #[gpui_kit::test]
    fn a_launch_folder_that_lands_late_takes_nothing_from_a_person_at_work(
        cx: &mut TestAppContext,
    ) {
        let (now, _) = land_second(cx, false, "none.txt");
        assert_eq!(now.focus, Path::new("first/art.txt"));
        assert_eq!(now.query, "art");
    }

    /// A launch on `first`, listed as far as its top, and on `late`, which has
    /// shown nothing yet when the row of `art.txt` in `first` is clicked.
    fn at_work_before(
        cx: &mut TestAppContext,
        base: &Path,
        late: &Path,
    ) -> gpui_kit::Entity<AppState> {
        let first = base.join("first");
        fs::create_dir_all(&first).unwrap();
        fs::write(first.join("art.txt"), "").unwrap();
        let launch = Launch::Folders(vec![first.clone(), late.to_owned()]);
        let state = cx.new(|cx| AppState::new(launch, cx));
        state.update(cx, |state, cx| {
            state.set_query("art", cx);
            for (key, path) in [(0, first.as_path()), (1, late)] {
                let folder = state.folder_mut(key).unwrap();
                folder.scan_task = None;
                if key == 1 {
                    folder.slow_task = None;
                }
                let generation = folder.generation;
                state.reconcile_resolved_path(
                    key,
                    generation,
                    path.to_owned(),
                    super::super::folders::ResolvedKind::Folder,
                    cx,
                );
            }
        });
        cx.executor().advance_clock(super::super::scan::SLOW_SCAN);
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            assert!(state.folder_node(late).is_none(), "it is no row yet");
            state.move_focus(Motion::Last, cx);
            assert_eq!(state.focus(), state.listed(&first.join("art.txt")));
        });
        state
    }

    fn land(state: &mut AppState, key: u64, cx: &mut Context<AppState>) {
        let folder = state.folder(key).unwrap();
        let (generation, path) = (folder.generation, folder.path.clone());
        let tree = scan(&path, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
        state.finish_scan(key, generation, Ok(Arc::new(tree)), cx);
    }

    #[gpui_kit::test]
    fn a_launch_folder_takes_nothing_from_a_person_at_work_however_it_first_shows(
        cx: &mut TestAppContext,
    ) {
        for (late, slow, file) in [
            ("second", true, "art-too.txt"),
            ("second", false, "art-too.txt"),
            ("second", false, "hidden-by-the-filter.txt"),
            ("first/deep", false, "hidden-by-the-filter.txt"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let base = explorer::canonical(dir.path()).unwrap();
            let late = base.join(late);
            fs::create_dir_all(&late).unwrap();
            fs::write(late.join(file), "").unwrap();
            let state = at_work_before(cx, &base, &late);
            state.update(cx, |state, cx| {
                if slow {
                    let generation = state.folder(1).unwrap().generation;
                    state.mark_slow(1, generation, cx);
                } else if state.folder(1).is_some() {
                    land(state, 1, cx);
                } else {
                    land(state, 0, cx);
                }
            });
            cx.run_until_parked();
            state.read_with(cx, |state, _| {
                assert!(state.listed(&late).is_some(), "it shows now");
                let art = state.listed(&base.join("first/art.txt"));
                assert_eq!(state.focus(), art, "{late:?} slow: {slow}, {file}");
                assert_eq!(state.query(), "art");
            });
        }
    }

    #[gpui_kit::test]
    fn a_folder_asked_for_inside_a_slow_one_that_ignores_it_gets_the_focus(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let outer = explorer::canonical(dir.path()).unwrap();
        let ignored = outer.join("ignored");
        fs::create_dir(&ignored).unwrap();
        fs::write(outer.join(".gitignore"), "ignored\n").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Empty, cx));
        state.update(cx, |state, cx| {
            state.open_paths(vec![outer.clone(), ignored.clone()], Vec::new(), cx);
            for (key, path) in [(0, &outer), (1, &ignored)] {
                let folder = state.folder_mut(key).unwrap();
                folder.scan_task = None;
                let generation = folder.generation;
                state.reconcile_resolved_path(
                    key,
                    generation,
                    path.clone(),
                    super::super::folders::ResolvedKind::Folder,
                    cx,
                );
            }
            assert_eq!(state.folders.len(), 1, "it waits for the outer one");
            land(state, 0, cx);
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            assert_eq!(state.focus(), state.folder_node(&ignored));
            assert!(state.focus().is_some());
        });
    }

    #[gpui_kit::test]
    fn a_slow_folder_added_under_a_filter_gets_the_focus_when_it_shows(cx: &mut TestAppContext) {
        let (now, _) = land_second(cx, true, "art.txt");
        assert_eq!(now.focus, Path::new("second"));
        assert_eq!(now.query, "art", "it has a match: the filter stays");
        let (now, _) = land_second(cx, true, "none.txt");
        assert_eq!(now.focus, Path::new("second"));
        assert_eq!(now.query, "", "the filter hid it");
    }

    #[gpui_kit::test]
    fn a_folder_the_launch_still_reads_gets_the_focus_once_it_is_added(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let base = explorer::canonical(dir.path()).unwrap();
        let (first, second) = (base.join("first"), base.join("second"));
        fs::create_dir_all(first.join("art")).unwrap();
        fs::create_dir(&second).unwrap();
        let other_name = second.join("../second");
        for added in [&second, &other_name] {
            let at_launch = vec![first.clone(), second.clone()];
            let state = cx.new(|cx| AppState::new(Launch::Folders(at_launch), cx));
            state.update(cx, |state, _| {
                for folder in &mut state.folders {
                    folder.scan_task = None;
                }
                state.folders[0].pending_resolve = None;
            });
            cx.executor().advance_clock(super::super::scan::SLOW_SCAN);
            cx.run_until_parked();
            state.update(cx, |state, cx| {
                state.move_focus(Motion::Last, cx);
                assert!(state.restore.is_none(), "the person is at work");
                state.folders[1].pending_resolve = None;
                state.open_paths(vec![added.clone()], Vec::new(), cx);
                let asked = state.folders.iter().find(|folder| folder.path != first);
                assert!(asked.is_some());
            });
            cx.run_until_parked();
            state.update(cx, |state, cx| {
                let folder = state.folders.iter().find(|f| f.path == second).unwrap();
                let (key, generation) = (folder.key, folder.generation);
                let tree = scan(&second, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
                state.finish_scan(key, generation, Ok(Arc::new(tree)), cx);
                assert!(state.focus().is_some());
                assert_eq!(state.focus(), state.folder_node(&second), "{added:?}");
            });
        }
    }

    #[gpui_kit::test]
    fn a_folder_slow_to_resolve_is_browsed_once_its_path_is_known(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("art")).unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        let generation = state.update(cx, |state, _| {
            state.folders[0].scan_task = None;
            state.folders[0].generation
        });
        cx.executor().advance_clock(super::super::scan::SLOW_SCAN);
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            assert!(state.folder_node(&root).is_none(), "nothing to browse yet");
            let resolved = state.reconcile_resolved_path(
                0,
                generation,
                root.clone(),
                super::super::folders::ResolvedKind::Folder,
                cx,
            );
            assert_eq!(resolved.as_ref(), Some(&root));
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            assert_eq!(state.folders.len(), 1);
            assert!(state.folder_node(&root).is_some());
        });
    }

    #[gpui_kit::test]
    fn right_arrow_keeps_the_chosen_directory_when_a_launch_finishes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("art")).unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let (state, generation) = browsing(cx, &root);
        state.update(cx, |state, cx| {
            state.expand(cx); // Right from the open root focuses its first child.
            let tree = scan(&root, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
            state.finish_scan(0, generation, Ok(Arc::new(tree)), cx);
            assert_eq!(state.focus(), state.listed(&root.join("art")));
            assert!(state.focus().is_some());
        });
    }

    #[gpui_kit::test]
    fn removing_a_slow_folder_keeps_a_folder_that_waits_inside_it(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("inner")).unwrap();
        fs::write(dir.path().join("inner/kept.txt"), "kept").unwrap();
        fs::write(dir.path().join(".gitignore"), "inner/\n").unwrap();
        let outer = explorer::canonical(dir.path()).unwrap();
        let inner = outer.join("inner");
        let (state, _) = browsing(cx, &outer);
        state.update(cx, |state, cx| {
            state.open_paths(vec![inner.clone()], Vec::new(), cx);
        });
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            let top = state.folder_node(&outer).unwrap();
            state.remove_folder(top, cx);
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            let open: Vec<_> = state.folders.iter().map(|f| f.path.clone()).collect();
            assert_eq!(open, [inner]);
        });
    }

    #[gpui_kit::test]
    fn a_slow_folder_can_still_be_browsed_after_a_refresh(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("art")).unwrap();
        fs::write(dir.path().join("art/demo.txt"), "demo").unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let (state, _) = browsing(cx, &root);
        state.update(cx, |state, cx| {
            state.refresh(cx);
            state.folders[0].scan_task = None;
        });
        cx.executor().advance_clock(super::super::scan::SLOW_SCAN);
        cx.run_until_parked();
        state.update(cx, |state, cx| {
            state.move_focus(Motion::Down(1), cx);
            state.expand(cx);
        });
        cx.run_until_parked();
        state.read_with(cx, |state, _| {
            let tree = state.explorer().unwrap().tree();
            assert!(tree.find_abs(&root.join("art/demo.txt")).is_some());
        });
    }
}
