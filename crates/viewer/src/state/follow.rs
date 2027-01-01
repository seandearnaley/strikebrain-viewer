use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use explorer::{Explorer, HeldNode, Kind, NodeId};
use gpui_kit::{BackgroundExecutor, Context, Result, Task};

use super::history::Record;
use super::{AppState, StageView, StateEvent};

pub const FOLLOW_SETTLE_DELAY: Duration = Duration::from_millis(250);

const FOLLOW_MAX_STABILITY_CHECKS: usize = 240;
const FOLLOW_STRAGGLER_CHECKS: usize = 2;

pub(super) struct FollowState {
    folder: PathBuf,
    seen: HashSet<PathBuf>,
    pending_candidates: HashSet<PathBuf>,
    generation: u64,
    settle_task: Option<Task<Result<()>>>,
    listed: Listed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Listed {
    show_ignored: bool,
    whole: bool,
}

impl std::fmt::Debug for FollowState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FollowState")
            .field("folder", &self.folder)
            .field("seen", &self.seen.len())
            .field("pending", &self.pending_candidates.len())
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
    write_locked: bool,
}

#[cfg(windows)]
fn is_write_locked(path: &Path) -> bool {
    matches!(
        std::fs::File::open(path)
            .err()
            .and_then(|e| e.raw_os_error()),
        Some(32 | 33)
    )
}

#[cfg(not(windows))]
fn is_write_locked(_path: &Path) -> bool {
    false
}

fn probe_regular_file(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() {
        return None;
    }
    Some(FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        write_locked: is_write_locked(path),
    })
}

#[derive(Debug, PartialEq, Eq)]
enum SettleOutcome {
    Ready {
        newest: PathBuf,
        growing: Vec<PathBuf>,
    },
    Gone,
    TimedOut(Vec<PathBuf>),
}

async fn probe_candidates(
    candidates: Vec<PathBuf>,
    executor: &BackgroundExecutor,
) -> HashMap<PathBuf, FileStamp> {
    executor
        .spawn(async move {
            candidates
                .into_iter()
                .filter_map(|path| {
                    let stamp = probe_regular_file(&path)?;
                    Some((path, stamp))
                })
                .collect()
        })
        .await
}

fn pick_newest(candidates: &HashMap<PathBuf, FileStamp>) -> Option<PathBuf> {
    candidates
        .iter()
        .max_by(|(path_a, stamp_a), (path_b, stamp_b)| {
            stamp_a.modified.cmp(&stamp_b.modified).then_with(|| {
                explorer::compare_names(&path_a.to_string_lossy(), &path_b.to_string_lossy())
            })
        })
        .map(|(path, _)| path.clone())
}

async fn wait_for_stable_candidate(
    candidates: Vec<PathBuf>,
    max_checks: usize,
    executor: BackgroundExecutor,
) -> SettleOutcome {
    let mut prev = probe_candidates(candidates, &executor).await;
    if prev.is_empty() {
        return SettleOutcome::Gone;
    }
    let mut waited_for_growing = 0;
    for _ in 0..max_checks {
        executor.timer(FOLLOW_SETTLE_DELAY).await;
        let now = probe_candidates(prev.keys().cloned().collect(), &executor).await;
        if now.is_empty() {
            return SettleOutcome::Gone;
        }
        let (stable, growing): (HashMap<_, _>, HashMap<_, _>) = now
            .iter()
            .map(|(path, stamp)| (path.clone(), *stamp))
            .partition(|(path, stamp)| !stamp.write_locked && prev.get(path) == Some(stamp));
        if let Some(newest) = pick_newest(&stable) {
            if growing.is_empty() || waited_for_growing == FOLLOW_STRAGGLER_CHECKS {
                let growing = growing.into_keys().collect();
                return SettleOutcome::Ready { newest, growing };
            }
            waited_for_growing += 1;
        }
        prev = now;
    }
    SettleOutcome::TimedOut(prev.into_keys().collect())
}

fn collect_regular_files(
    explorer: &Explorer,
    folder_id: NodeId<'_>,
) -> (HashSet<PathBuf>, Vec<PathBuf>) {
    let tree = explorer.tree();
    let mut all = HashSet::new();
    let mut visible = Vec::new();
    let mut stack = vec![folder_id];
    while let Some(dir_id) = stack.pop() {
        for &child in tree.children(dir_id) {
            match tree.kind(child) {
                Kind::Dir => stack.push(child),
                Kind::File => {
                    let child_path = tree.abs_path(child);
                    if explorer.visibility().is_visible(child) {
                        visible.push(child_path.clone());
                    }
                    all.insert(child_path);
                }
                Kind::Symlink | Kind::Unreadable => {}
            }
        }
    }
    (all, visible)
}

impl AppState {
    #[must_use]
    pub fn is_following_folder(&self) -> bool {
        self.follow.is_some()
    }

    #[must_use]
    pub fn followed_folder(&self) -> Option<&Path> {
        self.follow.as_ref().map(|follow| follow.folder.as_path())
    }

    #[must_use]
    pub fn can_follow_folder(&self) -> bool {
        self.follow.is_some() || self.follow_target().is_some()
    }

    pub fn toggle_follow_folder(&mut self, cx: &mut Context<Self>) {
        if self.follow.is_some() {
            self.follow = None;
            cx.notify();
            return;
        }
        let Some(target) = self.follow_target() else {
            return;
        };
        let Some(explorer) = self.explorer.as_ref() else {
            return;
        };
        let Some(folder_id) = explorer
            .tree()
            .find_abs(&target)
            .filter(|&id| explorer.tree().kind(id) == Kind::Dir)
        else {
            return;
        };
        let (seen, _) = collect_regular_files(explorer, folder_id);
        let listed = Listed {
            show_ignored: self.show_ignored,
            whole: !explorer.tree().is_partial(folder_id),
        };
        if let Some(root_key) = self
            .folders
            .iter()
            .find(|folder| !folder.file && folder.watch_error.is_some() && folder.holds(&target))
            .map(|folder| folder.key)
        {
            self.follow(root_key, cx);
        }
        self.follow = Some(FollowState {
            folder: target,
            seen,
            pending_candidates: HashSet::new(),
            generation: 0,
            settle_task: None,
            listed,
        });
        cx.notify();
    }

    pub(super) fn clear_follow(&mut self) {
        self.follow = None;
    }

    pub(super) fn stop_following_if_removed(&mut self, removed_root: &Path) {
        let should_stop = self.follow.as_ref().is_some_and(|follow| {
            follow.folder.starts_with(removed_root)
                && !self
                    .folders
                    .iter()
                    .any(|folder| !folder.file && folder.holds(&follow.folder))
        });
        if should_stop {
            self.follow = None;
        }
    }

    pub(super) fn on_follow_scan_settled(
        &mut self,
        scanned_root: &Path,
        readable: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self.follow.as_ref().map(|follow| follow.folder.clone()) else {
            return;
        };
        if !target.starts_with(scanned_root) || !readable {
            return;
        }
        let Some(explorer) = self.explorer.as_ref() else {
            self.follow = None;
            cx.notify();
            return;
        };
        let Some(folder_id) = explorer
            .tree()
            .find_abs(&target)
            .filter(|&id| explorer.tree().kind(id) == Kind::Dir)
        else {
            self.follow = None;
            cx.notify();
            return;
        };
        let (current_files, visible_files) = collect_regular_files(explorer, folder_id);
        let listed = Listed {
            show_ignored: self.show_ignored,
            whole: !explorer.tree().is_partial(folder_id),
        };
        let Some(follow) = self.follow.as_mut() else {
            return;
        };
        if std::mem::replace(&mut follow.listed, listed) != listed {
            follow.seen.extend(current_files);
            return;
        }
        let mut added = false;
        for path in visible_files {
            if !follow.seen.contains(&path) && follow.pending_candidates.insert(path) {
                added = true;
            }
        }
        follow.seen.retain(|path| {
            current_files.contains(path) || follow.pending_candidates.contains(path)
        });
        follow.seen.extend(current_files);
        if added {
            self.settle_followed_files(cx);
        }
    }

    fn settle_followed_files(&mut self, cx: &mut Context<Self>) {
        let Some(follow) = self.follow.as_mut() else {
            return;
        };
        follow.generation = follow.generation.wrapping_add(1);
        let generation = follow.generation;
        let candidates: Vec<PathBuf> = follow.pending_candidates.iter().cloned().collect();
        let executor = cx.background_executor().clone();
        follow.settle_task = Some(cx.spawn(async move |this, cx| {
            let outcome =
                wait_for_stable_candidate(candidates, FOLLOW_MAX_STABILITY_CHECKS, executor).await;
            this.update(cx, |this, cx| {
                this.finish_follow_settle(generation, outcome, cx);
            })
        }));
    }

    fn finish_follow_settle(
        &mut self,
        generation: u64,
        outcome: SettleOutcome,
        cx: &mut Context<Self>,
    ) {
        let Some(follow) = self.follow.as_mut() else {
            return;
        };
        if follow.generation != generation {
            return;
        }
        follow.settle_task = None;
        follow.pending_candidates.clear();
        match outcome {
            SettleOutcome::Ready { newest, growing } => {
                follow.pending_candidates.extend(growing);
                let growing = !follow.pending_candidates.is_empty();
                self.show_followed_file(&newest, cx);
                if growing {
                    self.settle_followed_files(cx);
                }
            }
            SettleOutcome::Gone => {}
            SettleOutcome::TimedOut(paths) => {
                for path in &paths {
                    follow.seen.remove(path);
                }
            }
        }
    }

    fn show_followed_file(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(node) = self.listed(path) else {
            return;
        };
        let Some(target_view) = self.explorer.as_ref().and_then(|explorer| {
            let tree = explorer.tree();
            let id = tree.node(node)?;
            if tree.kind(id) != Kind::File || !explorer.visibility().is_visible(id) {
                return None;
            }
            let has_parent_folder = tree
                .parent(id)
                .is_some_and(|parent| !tree.is_joined() || parent != NodeId::ROOT);
            Some(if has_parent_folder {
                StageView::FolderFile
            } else {
                StageView::File
            })
        }) else {
            return;
        };
        let record = if self.view == StageView::FolderFile {
            Record::Replace
        } else {
            Record::Add
        };
        self.clear_compare_silently();
        self.fragment = None;
        self.forget_pending_jump();
        self.current = Some(node);
        self.view = target_view;
        self.record(record);
        cx.emit(StateEvent::CurrentMoved);
        cx.notify();
    }

    fn is_under_real_folder(&self, path: &Path) -> bool {
        self.folders
            .iter()
            .any(|folder| !folder.file && folder.error.is_none() && folder.holds(path))
    }

    fn folder_for_node(&self, held: HeldNode) -> Option<PathBuf> {
        let tree = self.explorer.as_ref()?.tree();
        let id = tree.node(held)?;
        let dir = match tree.kind(id) {
            Kind::Dir => id,
            Kind::File => {
                let parent = tree.parent(id).filter(|&p| p != NodeId::ROOT)?;
                (tree.kind(parent) == Kind::Dir).then_some(parent)?
            }
            Kind::Symlink | Kind::Unreadable => return None,
        };
        let path = tree.abs_path(dir);
        self.is_under_real_folder(&path).then_some(path)
    }

    fn follow_target(&self) -> Option<PathBuf> {
        if self.shows_search() || self.shows_compare() {
            return None;
        }
        let from_current = matches!(
            self.view,
            StageView::Folder | StageView::File | StageView::FolderFile
        )
        .then_some(self.current)
        .flatten()
        .and_then(|node| self.folder_for_node(node));
        if from_current.is_some() {
            return from_current;
        }
        if let Some(from_focus) = self.focus.and_then(|node| self.folder_for_node(node)) {
            return Some(from_focus);
        }
        let mut real_dirs = self
            .folders
            .iter()
            .filter(|folder| !folder.file && folder.error.is_none());
        let sole = real_dirs.next()?;
        if real_dirs.next().is_some() {
            return None;
        }
        let tree = self.explorer.as_ref()?.tree();
        tree.find_abs(&sole.path)
            .filter(|&id| tree.kind(id) == Kind::Dir)
            .map(|_| sole.path.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::Write as _;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use explorer::{KindFilter, Tree};
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::{
        FOLLOW_SETTLE_DELAY, FileStamp, SettleOutcome, pick_newest, wait_for_stable_candidate,
    };
    use crate::state::{AppState, Launch, StageView};

    fn current_name(state: &AppState) -> Option<String> {
        let tree = state.explorer()?.tree();
        let id = tree.node(state.current()?)?;
        Some(tree.name(id).to_owned())
    }

    #[gpui_kit::test]
    fn follow_shows_new_file_after_write_settles_and_waits_for_growing_files(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::write(root.join("existing.txt"), "old").unwrap();

        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();

        state.update(cx, |s, cx| {
            let top = s.explorer().unwrap().tree().folders().next().unwrap();
            let top = s.explorer().unwrap().tree().hold(top);
            s.navigate(top, cx);
            assert!(s.can_follow_folder());
            s.toggle_follow_folder(cx);
            assert!(s.is_following_folder());
            assert_eq!(s.followed_folder(), Some(root.as_path()));
        });

        let mut writer = std::fs::File::create(root.join("render.txt")).unwrap();
        writer.write_all(b"part 1").unwrap();
        writer.flush().unwrap();
        state.update(cx, AppState::refresh_and_land);
        cx.run_until_parked();
        assert_eq!(
            state.read_with(cx, |s, _| s.stage_view()),
            StageView::Folder
        );

        writer.write_all(b" + part 2").unwrap();
        writer.flush().unwrap();
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        assert_eq!(
            state.read_with(cx, |s, _| s.stage_view()),
            StageView::Folder,
            "file still growing must not open yet"
        );

        drop(writer);
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert!(s.is_following_folder());
            assert_eq!(s.stage_view(), StageView::FolderFile);
            assert_eq!(current_name(s).as_deref(), Some("render.txt"));
        });
    }

    #[cfg(target_os = "linux")]
    #[gpui_kit::test]
    fn a_new_file_whose_name_is_not_utf_8_is_followed(cx: &mut TestAppContext) {
        use std::os::unix::ffi::OsStrExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::write(root.join("seed.txt"), "seed").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, |s, cx| s.toggle_follow_folder(cx));

        let odd = root.join(std::ffi::OsStr::from_bytes(b"odd-\xff.txt"));
        std::fs::write(&odd, "odd").unwrap();
        state.update(cx, AppState::refresh_and_land);
        cx.run_until_parked();
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert!(s.current().is_some());
            assert_eq!(s.current(), s.listed(&odd));
        });
    }

    #[gpui_kit::test]
    fn burst_of_files_settles_on_last_without_flashing_earlier_ones(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::write(root.join("seed.txt"), "seed").unwrap();

        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();

        state.update(cx, |s, cx| {
            s.toggle_follow_folder(cx);
            assert!(s.is_following_folder());
        });

        let shown_names = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let seen = std::rc::Rc::clone(&shown_names);
        let _obs = cx.update(|cx| {
            cx.observe(&state, move |state, cx| {
                if let Some(name) = current_name(state.read(cx)) {
                    let mut log = seen.borrow_mut();
                    if log.last() != Some(&name) {
                        log.push(name);
                    }
                }
            })
        });

        for ix in 1..=10 {
            std::fs::write(root.join(format!("shot_{ix}.txt")), format!("frame {ix}")).unwrap();
        }
        state.update(cx, AppState::refresh_and_land);
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert!(shown_names.borrow().is_empty());

        for ix in 11..=20 {
            std::fs::write(root.join(format!("shot_{ix}.txt")), format!("frame {ix}")).unwrap();
        }
        state.update(cx, AppState::refresh_and_land);
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();

        assert_eq!(shown_names.borrow().as_slice(), ["shot_20.txt"]);
        state.read_with(cx, |s, _| {
            assert_eq!(current_name(s).as_deref(), Some("shot_20.txt"));
        });
    }

    #[gpui_kit::test]
    fn manual_navigation_disables_follow_but_presenting_and_checking_keep_it(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();

        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();

        state.update(cx, |s, cx| {
            let node_a = s.node_on_disk(&root.join("a.txt")).unwrap();
            s.navigate(node_a, cx);
            s.toggle_follow_folder(cx);
            assert!(s.is_following_folder());
            s.toggle_staged_check(cx);
            assert!(s.is_following_folder());
            s.start_presenting(cx);
            assert!(s.is_presenting());
            assert!(s.is_following_folder());
        });

        std::fs::write(root.join("c.txt"), "c").unwrap();
        state.update(cx, AppState::refresh_and_land);
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert!(s.is_presenting());
            assert!(s.is_following_folder());
            assert_eq!(current_name(s).as_deref(), Some("c.txt"));
        });

        state.update(cx, |s, cx| {
            s.stop_presenting(cx);
            assert!(s.is_following_folder());
            s.show_previous(cx);
            assert!(!s.is_following_folder());
            assert_eq!(current_name(s).as_deref(), Some("b.txt"));
        });

        std::fs::write(root.join("d.txt"), "d").unwrap();
        state.update(cx, AppState::refresh_and_land);
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert!(!s.is_following_folder());
            assert_eq!(current_name(s).as_deref(), Some("b.txt"));
        });
    }

    #[gpui_kit::test]
    fn follow_respects_active_kind_filter_and_ignores_other_subfolders(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let watched = root.join("renders");
        let other = root.join("other");
        std::fs::create_dir(&watched).unwrap();
        std::fs::create_dir(&other).unwrap();
        std::fs::write(watched.join("001.png"), "png").unwrap();

        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();

        state.update(cx, |s, cx| {
            s.set_kind(KindFilter::Images, cx);
            let node = s.node_on_disk(&watched).unwrap();
            s.navigate(node, cx);
            s.toggle_follow_folder(cx);
            assert_eq!(s.followed_folder(), Some(watched.as_path()));
        });
        cx.run_until_parked();

        std::fs::write(other.join("ignored_elsewhere.png"), "png").unwrap();
        std::fs::write(watched.join("002.json"), "{}").unwrap();
        state.update(cx, AppState::refresh_and_land);
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(s.stage_view(), StageView::Folder);
        });

        std::fs::write(watched.join("002.png"), "png").unwrap();
        state.update(cx, AppState::refresh_and_land);
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(s.stage_view(), StageView::FolderFile);
            assert_eq!(current_name(s).as_deref(), Some("002.png"));
        });
    }

    #[gpui_kit::test]
    fn standalone_files_and_in_memory_trees_cannot_follow_and_removing_folder_stops_follow(
        cx: &mut TestAppContext,
    ) {
        let tree = Arc::new(Tree::from_paths(&["a.txt", "sub/b.txt"]).unwrap());
        let mem = cx.new(|cx| AppState::new(Launch::Tree(tree), cx));
        mem.read_with(cx, |s, _| assert!(!s.can_follow_folder()));

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("solo.txt");
        std::fs::write(&file, "solo").unwrap();
        let solo = cx.new(|cx| AppState::new(Launch::Folders(vec![file]), cx));
        cx.run_until_parked();
        solo.read_with(cx, |s, _| assert!(!s.can_follow_folder()));

        let root = explorer::canonical(dir.path()).unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            s.toggle_follow_folder(cx);
            assert!(s.is_following_folder());
            let top = s.folder_node(&root).unwrap();
            s.remove_folder(top, cx);
            assert!(!s.is_following_folder());
        });
    }

    #[test]
    fn pick_newest_breaks_equal_timestamps_naturally() {
        let now = Some(SystemTime::UNIX_EPOCH + Duration::from_secs(100));
        let stamp = FileStamp {
            len: 10,
            modified: now,
            write_locked: false,
        };
        let winner = pick_newest(&HashMap::from([
            (PathBuf::from("shot_2.png"), stamp),
            (PathBuf::from("shot_10.png"), stamp),
            (PathBuf::from("shot_1.png"), stamp),
        ]));
        assert_eq!(winner, Some(PathBuf::from("shot_10.png")));
    }

    #[gpui_kit::test]
    async fn timed_out_file_remains_eligible_for_subsequent_scan_once_write_finishes(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let slow = root.join("long_render.txt");
        let mut writer = std::fs::File::create(&slow).unwrap();
        writer.write_all(b"chunk 1").unwrap();
        writer.flush().unwrap();

        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            s.toggle_follow_folder(cx);
            assert!(s.is_following_folder());
        });

        let exec = cx.background_executor.clone();
        let task = exec.spawn(wait_for_stable_candidate(
            vec![slow.clone()],
            1,
            exec.clone(),
        ));
        cx.run_until_parked();
        writer.write_all(b"chunk 2").unwrap();
        writer.flush().unwrap();
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        let outcome = task.await;
        assert_eq!(outcome, SettleOutcome::TimedOut(vec![slow.clone()]));

        state.update(cx, |s, cx| {
            let generation = s.follow.as_ref().unwrap().generation;
            s.finish_follow_settle(generation, outcome, cx);
            assert!(!s.follow.as_ref().unwrap().seen.contains(&slow));
        });

        drop(writer);
        state.update(cx, AppState::refresh_and_land);
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(current_name(s).as_deref(), Some("long_render.txt"));
        });
    }

    #[gpui_kit::test]
    fn files_that_only_became_listed_are_not_followed(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        std::fs::write(root.join("old.log"), "old").unwrap();
        std::fs::write(root.join("a.txt"), "a").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            s.toggle_follow_folder(cx);
            s.toggle_show_ignored(cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(current_name(s), None));

        std::fs::write(root.join("new.log"), "new").unwrap();
        state.update(cx, AppState::refresh);
        cx.run_until_parked();
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(current_name(s).as_deref(), Some("new.log"));
        });
    }

    #[gpui_kit::test]
    fn follow_turned_on_during_a_slow_scan_waits_for_what_is_new(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::create_dir(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/old.txt"), "old").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        state.update(cx, |s, _| {
            s.folders[0].scan_task = None;
            s.folders[0].pending_resolve = None;
        });
        cx.executor().advance_clock(crate::state::scan::SLOW_SCAN);
        cx.run_until_parked();
        state.update(cx, |s, cx| {
            s.toggle_follow_folder(cx);
            assert!(s.is_following_folder());
            let tree = explorer::scan(
                &root,
                explorer::ScanOptions::default(),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
            let generation = s.folders[0].generation;
            s.finish_scan(0, generation, Ok(Arc::new(tree)), cx);
        });
        cx.run_until_parked();
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| assert_eq!(current_name(s), None));
    }

    #[gpui_kit::test]
    fn a_file_that_never_stops_growing_does_not_hide_the_finished_ones(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::write(root.join("seed.txt"), "seed").unwrap();
        let state = cx.new(|cx| AppState::new(Launch::Folders(vec![root.clone()]), cx));
        cx.run_until_parked();
        state.update(cx, AppState::toggle_follow_folder);
        let mut log = std::fs::File::create(root.join("render.log")).unwrap();
        std::fs::write(root.join("frame.txt"), "frame").unwrap();
        state.update(cx, AppState::refresh_and_land);
        cx.run_until_parked();
        for _ in 0..20 {
            log.write_all(b"line\n").unwrap();
            log.flush().unwrap();
            cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
            cx.run_until_parked();
        }
        state.read_with(cx, |s, _| {
            assert_eq!(current_name(s).as_deref(), Some("frame.txt"));
        });
        drop(log);
        cx.executor().advance_clock(FOLLOW_SETTLE_DELAY);
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            assert_eq!(current_name(s).as_deref(), Some("render.log"));
        });
    }
}
