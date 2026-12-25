use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use explorer::{DirectoryOutline, ScanError, ScanOptions, Tree};
use gpui_kit::{AppContext as _, Context, TestAppContext};

use crate::state::scan::SLOW_SCAN;
use crate::state::{AppState, Launch, StageView};

const PATHS: [&str; 6] = [
    "outer",
    "outer/inner.txt",
    "outer/ignored.txt",
    "outer/sub",
    "other.txt",
    "missing",
];

const ONE_OF_EACH_KIND: [&str; 4] = ["outer", "outer/inner.txt", "other.txt", "missing"];

const LOOSE_AND_A_FOLDER: [&str; 3] = ["first.txt", "second.txt", "outer"];

const DEEPER: [&str; 2] = ["outer/ignored", "outer/sub/deep.txt"];

const ROUNDABOUT: [&str; 4] = [
    "detour/../outer",
    "detour/../outer/inner.txt",
    "detour/../outer/sub",
    "detour/../outer/ignored",
];

type Trees = RefCell<HashMap<PathBuf, Arc<Tree>>>;

struct Disk {
    base: PathBuf,
    resolved: RefCell<HashMap<PathBuf, (PathBuf, bool)>>,
    trees: Trees,
    outlines: Trees,
    _dir: tempfile::TempDir,
}

impl Disk {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = explorer::canonical(dir.path()).unwrap();
        for folder in ["outer/sub", "outer/ignored", "detour"] {
            std::fs::create_dir_all(base.join(folder)).unwrap();
        }
        for (file, text) in [
            ("outer/.gitignore", "ignored*\n"),
            ("outer/ignored.txt", ""),
            ("outer/inner.txt", ""),
            ("outer/sub/deep.txt", ""),
            ("other.txt", ""),
            ("first.txt", ""),
            ("second.txt", ""),
        ] {
            std::fs::write(base.join(file), text).unwrap();
        }
        Self {
            base,
            resolved: RefCell::default(),
            trees: RefCell::default(),
            outlines: RefCell::default(),
            _dir: dir,
        }
    }

    fn paths(&self, call: &[&str]) -> Vec<PathBuf> {
        call.iter().map(|path| self.base.join(path)).collect()
    }

    fn resolve(&self, asked: &Path) -> (PathBuf, bool) {
        let mut resolved = self.resolved.borrow_mut();
        let known = resolved.entry(asked.to_owned()).or_insert_with(|| {
            let path = crate::persist::resolve(asked);
            let is_file = path.is_file();
            (path, is_file)
        });
        known.clone()
    }

    fn scan(&self, path: &Path) -> Result<Arc<Tree>, ScanError> {
        read_once(&self.trees, path, |running| {
            explorer::scan(path, ScanOptions::default(), running)
        })
    }

    fn outline(&self, path: &Path) -> Result<Arc<Tree>, ScanError> {
        read_once(&self.outlines, path, |running| {
            let options = ScanOptions::default();
            DirectoryOutline::open(path, options, None, running).map(|(_, top)| top)
        })
    }

    fn name(&self, path: &Path) -> String {
        let inside = path.strip_prefix(&self.base).unwrap_or(path);
        inside.display().to_string()
    }

    fn lists(&self, folder: &Path, path: &Path) -> bool {
        folder != path
            && self
                .scan(folder)
                .is_ok_and(|tree| tree.find_abs(path).is_some())
    }
}

fn read_once(
    trees: &Trees,
    path: &Path,
    read: impl FnOnce(&AtomicBool) -> Result<Tree, ScanError>,
) -> Result<Arc<Tree>, ScanError> {
    if let Some(tree) = trees.borrow().get(path) {
        return Ok(Arc::clone(tree));
    }
    let tree = Arc::new(read(&AtomicBool::new(false))?);
    let mut trees = trees.borrow_mut();
    trees.insert(path.to_owned(), Arc::clone(&tree));
    Ok(tree)
}

type Call = Vec<&'static str>;

#[derive(Clone, Debug)]
enum Act {
    Open(Call),
    Refresh,
    RemoveFirstRow,
}

#[derive(Debug, Default)]
struct Scenario {
    launch: Option<Call>,
    acts: Vec<Act>,
    slow: bool,
}

impl Scenario {
    fn launched(call: Call) -> Self {
        Self {
            launch: Some(call),
            ..Self::default()
        }
    }

    fn opened(call: Call) -> Self {
        Self {
            acts: vec![Act::Open(call)],
            ..Self::default()
        }
    }

    fn and(mut self, act: Act) -> Self {
        self.acts.push(act);
        self
    }

    fn slowly(self) -> Self {
        Self { slow: true, ..self }
    }

    fn start(&self, disk: &Disk) -> Launch {
        match &self.launch {
            Some(call) => Launch::Folders(disk.paths(call)),
            None => Launch::Empty,
        }
    }

    fn calls(&self) -> Vec<&Call> {
        let opened = self.acts.iter().filter_map(|act| match act {
            Act::Open(call) => Some(call),
            Act::Refresh | Act::RemoveFirstRow => None,
        });
        self.launch.iter().chain(opened).collect()
    }

    fn removes(&self) -> bool {
        let mut acts = self.acts.iter();
        acts.any(|act| matches!(act, Act::RemoveFirstRow))
    }
}

fn calls_of(paths: &[&'static str], len: usize) -> Vec<Call> {
    (0..len).fold(vec![Call::new()], |shorter, _| {
        let longer = shorter.iter().flat_map(|call| {
            paths.iter().map(|path| {
                let mut call = call.clone();
                call.push(path);
                call
            })
        });
        longer.collect()
    })
}

#[derive(Clone, Copy, Debug)]
enum Event {
    Acts,
    Resolves(u64),
    Lands(u64),
    TurnsSlow(u64),
    ListsItsTop(u64),
}

struct Walk<'a> {
    disk: &'a Disk,
    scenario: &'a Scenario,
    acted: usize,
    listed: Vec<(u64, u64)>,
    order: Vec<(Event, PathBuf)>,
}

impl<'a> Walk<'a> {
    fn new(disk: &'a Disk, scenario: &'a Scenario) -> Self {
        Self {
            disk,
            scenario,
            acted: 0,
            listed: Vec::new(),
            order: Vec::new(),
        }
    }

    fn can_happen(&self, state: &AppState) -> Vec<Event> {
        let mut events = Vec::new();
        match self.scenario.acts.get(self.acted) {
            Some(Act::RemoveFirstRow) if state.explorer().is_none() => {}
            Some(_) => events.push(Event::Acts),
            None => {}
        }
        for folder in state.folders.iter().filter(|f| f.scan_task.is_some()) {
            let key = folder.key;
            events.push(if folder.pending_resolve.is_some() {
                Event::Resolves(key)
            } else {
                Event::Lands(key)
            });
            if !self.scenario.slow {
                continue;
            }
            if folder.activity.as_ref().is_some_and(|scan| !scan.slow) {
                events.push(Event::TurnsSlow(key));
            }
            if folder.browse.is_some() && !self.listed.contains(&(key, folder.generation)) {
                events.push(Event::ListsItsTop(key));
            }
        }
        events
    }

    fn step(&mut self, state: &mut AppState, event: Event, cx: &mut Context<AppState>) {
        let (Event::Resolves(key)
        | Event::Lands(key)
        | Event::TurnsSlow(key)
        | Event::ListsItsTop(key)) = event
        else {
            self.order.push((event, PathBuf::new()));
            return self.act(state, cx);
        };
        let folder = state.folder(key).unwrap();
        let (generation, path) = (folder.generation, folder.path.clone());
        self.order.push((event, path.clone()));
        match event {
            Event::Acts => {}
            Event::Resolves(_) => self.resolve(state, key, &path, cx),
            Event::Lands(_) => {
                state.finish_scan(key, generation, self.disk.scan(&path), cx);
                if let Some(folder) = state.folder_mut(key)
                    && folder.generation == generation
                {
                    folder.scan_task = None;
                }
            }
            Event::TurnsSlow(_) => state.mark_slow(key, generation, cx),
            Event::ListsItsTop(_) => {
                self.listed.push((key, generation));
                match self.disk.outline(&path) {
                    Ok(tree) => state.show_outline(key, generation, &tree, cx),
                    Err(err) => state.outline_error(key, generation, &err.to_string(), cx),
                }
            }
        }
        self.holds_at_each_step(state);
    }

    fn act(&mut self, state: &mut AppState, cx: &mut Context<AppState>) {
        match &self.scenario.acts[self.acted] {
            Act::Open(call) => state.open_paths(self.disk.paths(call), Vec::new(), cx),
            Act::Refresh => state.refresh(cx),
            Act::RemoveFirstRow => {
                let tree = state.explorer().unwrap().tree();
                let first = tree.hold(tree.folders().next().unwrap());
                state.remove_folder(first, cx);
            }
        }
        self.acted += 1;
        self.holds_at_each_step(state);
    }

    fn resolve(&self, state: &mut AppState, key: u64, asked: &Path, cx: &mut Context<AppState>) {
        let (resolved, is_file) = self.disk.resolve(asked);
        let holder = self.unread_folder_asked_for_before(state, key, &resolved);
        let holder = holder.filter(|folder| asked.starts_with(folder));
        let generation = state.folder(key).unwrap().generation;
        let kind = if is_file {
            super::ResolvedKind::File
        } else {
            super::ResolvedKind::Folder
        };
        let scans = state.reconcile_resolved_path(key, generation, resolved, kind, cx);
        if let (Some(path), Some(folder)) = (scans, holder) {
            self.jumped_the_queue(&path, &folder);
        }
    }

    fn no_file_goes_before_the_folder_that_holds_it(&self, state: &AppState) {
        let files = state.folders.iter().filter(|f| f.file && !f.shown);
        for file in files {
            let holder = self.unread_folder_asked_for_before(state, file.key, &file.path);
            if let Some(folder) = holder {
                self.jumped_the_queue(&file.path, &folder);
            }
        }
    }

    fn unread_folder_asked_for_before(
        &self,
        state: &AppState,
        key: u64,
        path: &Path,
    ) -> Option<PathBuf> {
        let mut unread = state.folders.iter().filter(|f| !f.shown && !f.file);
        let holder = unread
            .find(|folder| folder.key < key && path.starts_with(self.disk.resolve(&folder.path).0));
        holder.map(|folder| folder.path.clone())
    }

    fn jumped_the_queue(&self, path: &Path, folder: &Path) -> ! {
        self.broken(&format!(
            "{} is read on its own before {}, asked for first, has landed",
            self.disk.name(path),
            self.disk.name(folder)
        ))
    }

    fn holds_at_each_step(&self, state: &AppState) {
        self.each_batch_counts_the_paths_it_waits_for(state);
        self.no_file_goes_before_the_folder_that_holds_it(state);
    }

    fn each_batch_counts_the_paths_it_waits_for(&self, state: &AppState) {
        for (id, batch) in &state.pending_opens.batches {
            let pending = state
                .folders
                .iter()
                .filter_map(|f| f.pending_resolve.as_ref());
            let resolving = pending.filter(|path| path.batch.0 == *id).count();
            if batch.remaining != resolving {
                self.broken(&format!(
                    "batch {id} waits for {} to resolve, but {resolving} still can",
                    batch.remaining
                ));
            }
        }
    }

    fn holds_at_the_end(&self, state: &AppState) {
        self.nothing_waits(state);
        if !self.scenario.removes() {
            self.what_was_asked_for_shows(state);
        }
    }

    fn nothing_waits(&self, state: &AppState) {
        let opens = &state.pending_opens;
        if !opens.batches.is_empty() {
            self.broken("a batch never settled");
        }
        if !state.asked_files.is_empty() {
            self.broken(&format!("files never showed: {:?}", state.asked_files));
        }
        if state.restore.is_some() {
            self.broken("the launch never settled");
        }
        for folder in &state.folders {
            if !folder.shown || !folder.asked_inside.is_empty() {
                self.broken(&format!("{} never settled", self.disk.name(&folder.path)));
            }
        }
    }

    fn what_was_asked_for_shows(&self, state: &AppState) {
        let calls = self.scenario.calls();
        let wanted = End::asked_for(self.disk, &calls);
        let shown = End::shown(self.disk, state, calls.len());
        if shown != wanted {
            self.broken(&format!("shows {shown:#?}\nnot {wanted:#?}"));
        }
    }

    fn broken(&self, rule: &str) -> ! {
        let mut acts = self.scenario.acts.iter();
        let order: Vec<String> = self
            .order
            .iter()
            .map(|(event, path)| match event {
                Event::Acts => format!("  {:?}", acts.next().unwrap()),
                _ => format!("  {event:?} {}", self.disk.name(path)),
            })
            .collect();
        panic!(
            "{rule}\n{:?}, in this order:\n{}",
            self.scenario,
            order.join("\n")
        );
    }
}

#[derive(Debug, PartialEq)]
struct End {
    rows: Vec<String>,
    checked: BTreeSet<String>,
    stage: Option<Stage>,
}

#[derive(Debug, PartialEq)]
struct Stage {
    file: Option<String>,
    view: StageView,
    history: usize,
}

impl End {
    fn asked_for(disk: &Disk, calls: &[&Call]) -> Self {
        let mut named = BTreeSet::new();
        let mut asked = Vec::new();
        let mut folders = Vec::new();
        let mut files = Vec::new();
        for (call, path) in calls.iter().enumerate().flat_map(|(at, call)| {
            let paths = disk.paths(call);
            paths.into_iter().map(move |path| (at, path))
        }) {
            let (resolved, is_file) = disk.resolve(&path);
            if !named.insert((call, path)) {
                continue;
            }
            asked.push(resolved.clone());
            if is_file {
                files.push((call, resolved));
            } else {
                folders.push(resolved);
            }
        }
        let mut rows = Vec::new();
        for path in &asked {
            let name = disk.name(path);
            if !rows.contains(&name) && !folders.iter().any(|folder| disk.lists(folder, path)) {
                rows.push(name);
            }
        }
        let together = |call: usize| files.iter().filter(|(of, _)| *of == call).count() > 1;
        let checked: BTreeSet<String> = files
            .iter()
            .filter(|(call, _)| together(*call))
            .map(|(_, path)| disk.name(path))
            .collect();
        Self {
            rows,
            stage: (calls.len() == 1).then(|| Stage {
                file: files.last().map(|(_, path)| disk.name(path)),
                view: if checked.len() > 1 {
                    StageView::Gallery
                } else {
                    StageView::File
                },
                history: usize::from(!files.is_empty()),
            }),
            checked,
        }
    }

    fn shown(disk: &Disk, state: &AppState, calls: usize) -> Self {
        let tree = state.explorer().unwrap().tree();
        let checked = state.selected_paths();
        Self {
            rows: tree
                .folders()
                .map(|top| disk.name(&tree.abs_path(top)))
                .collect(),
            checked: checked.iter().map(|path| disk.name(path)).collect(),
            stage: (calls == 1).then(|| Stage {
                file: state
                    .current()
                    .and_then(|node| Some(disk.name(&tree.abs_path(tree.node(node)?)))),
                view: state.view,
                history: state.history.entries().count(),
            }),
        }
    }
}

struct Choice {
    taken: usize,
    of: usize,
}

fn walk_every_order(cx: &mut TestAppContext, disk: &Disk, scenario: &Scenario) -> usize {
    let mut choices: Vec<Choice> = Vec::new();
    let mut orders = 0;
    loop {
        let state = cx.new(|cx| AppState::new(scenario.start(disk), cx));
        state.update(cx, |state, cx| {
            let mut walk = Walk::new(disk, scenario);
            loop {
                let events = walk.can_happen(state);
                if events.is_empty() {
                    break;
                }
                let depth = walk.order.len();
                if depth == choices.len() {
                    let of = events.len();
                    choices.push(Choice { taken: 0, of });
                }
                assert_eq!(
                    choices[depth].of,
                    events.len(),
                    "a replay took another path"
                );
                walk.step(state, events[choices[depth].taken], cx);
            }
            walk.holds_at_the_end(state);
        });
        orders += 1;
        drop(state);
        cx.update(|_| {});
        cx.executor().advance_clock(SLOW_SCAN);
        while choices.pop_if(|last| last.taken + 1 == last.of).is_some() {}
        let Some(last) = choices.last_mut() else {
            return orders;
        };
        last.taken += 1;
    }
}

#[gpui_kit::test]
fn the_walk_takes_every_order_there_is(cx: &mut TestAppContext) {
    let disk = Disk::new();
    let three_apart = Scenario::opened(vec!["gone", "lost", "missing"]);
    let six_events_with_three_pairs_in_order = 720 / (2 * 2 * 2);
    assert_eq!(
        walk_every_order(cx, &disk, &three_apart),
        six_events_with_three_pairs_in_order
    );
}

#[gpui_kit::test]
fn a_call_shows_what_it_asked_for_in_every_order(cx: &mut TestAppContext) {
    let disk = Disk::new();
    let all = [&PATHS[..], &DEEPER, &ROUNDABOUT].concat();
    let calls = [calls_of(&all, 1), calls_of(&all, 2), calls_of(&PATHS, 3)];
    for call in calls.concat() {
        walk_every_order(cx, &disk, &Scenario::opened(call.clone()));
        walk_every_order(cx, &disk, &Scenario::launched(call));
    }
}

#[gpui_kit::test]
fn a_refresh_in_between_changes_nothing_in_any_order(cx: &mut TestAppContext) {
    let disk = Disk::new();
    for call in calls_of(&PATHS, 2) {
        let scenario = Scenario::opened(call.clone()).and(Act::Refresh);
        walk_every_order(cx, &disk, &scenario);
        walk_every_order(cx, &disk, &Scenario::launched(call).and(Act::Refresh));
    }
}

#[gpui_kit::test]
fn a_second_call_in_between_shows_too_in_any_order(cx: &mut TestAppContext) {
    let disk = Disk::new();
    let all = [&PATHS[..], &DEEPER, &ROUNDABOUT].concat();
    for (firsts, seconds) in [
        (calls_of(&ONE_OF_EACH_KIND, 2), calls_of(&PATHS, 1)),
        (calls_of(&all, 1), calls_of(&all, 1)),
        (calls_of(&["outer"], 1), calls_of(&ROUNDABOUT, 2)),
        (
            calls_of(&["other.txt"], 1),
            calls_of(&LOOSE_AND_A_FOLDER, 3),
        ),
    ] {
        for first in firsts {
            for second in &seconds {
                let scenario = Scenario::opened(first.clone()).and(Act::Open(second.clone()));
                walk_every_order(cx, &disk, &scenario);
            }
        }
    }
}

#[gpui_kit::test]
fn removing_a_row_in_between_strands_nothing_in_any_order(cx: &mut TestAppContext) {
    let disk = Disk::new();
    for removable in ["outer", "missing", "other.txt"] {
        for call in calls_of(&ONE_OF_EACH_KIND, 2) {
            let scenario = Scenario::opened(vec![removable])
                .and(Act::Open(call))
                .and(Act::RemoveFirstRow);
            walk_every_order(cx, &disk, &scenario);
        }
    }
}

#[gpui_kit::test]
fn a_slow_folder_listed_early_strands_nothing_in_any_order(cx: &mut TestAppContext) {
    let disk = Disk::new();
    for call in calls_of(&PATHS, 2) {
        walk_every_order(cx, &disk, &Scenario::opened(call).slowly());
    }
    for call in calls_of(&ONE_OF_EACH_KIND, 2) {
        walk_every_order(cx, &disk, &Scenario::launched(call).slowly());
    }
}

#[gpui_kit::test(iterations = 50)]
fn the_apps_own_tasks_keep_the_same_rules(cx: &mut TestAppContext) {
    let disk = Disk::new();
    for folder in ["outer", "detour/../outer"] {
        let scenario = Scenario::launched(vec![folder, "outer/inner.txt", "other.txt"]);
        let walk = Walk::new(&disk, &scenario);
        let state = cx.new(|cx| AppState::new(scenario.start(&disk), cx));
        while cx.executor().tick() {
            state.read_with(cx, |state, _| walk.holds_at_each_step(state));
        }
        state.read_with(cx, |state, _| walk.holds_at_the_end(state));
    }
}
