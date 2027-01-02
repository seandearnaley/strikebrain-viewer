use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use explorer::KindFilter;

use super::super::{Found, Saved, SavedConcept, SavedSmartView, StateStore, Written, encode};
use super::{at, names_in, saved_folder};
use crate::state::StageView;

struct RunningCopy {
    store: StateStore,
    saved: Saved,
}

impl RunningCopy {
    fn launch(path: &Path) -> Self {
        let store = StateStore::at(path);
        let saved = store.load().unwrap_or_default();
        Self { store, saved }
    }

    fn save(&self) {
        self.store.write(self.store.ticket(), &self.saved).unwrap();
    }
}

fn pinned(query: &str) -> SavedSmartView {
    SavedSmartView {
        id: format!("sv-{query}"),
        name: query.into(),
        query: query.into(),
        ..SavedSmartView::default()
    }
}

fn trained(id: &str) -> SavedConcept {
    SavedConcept {
        id: id.into(),
        name: id.into(),
        positives: vec![at("/art/a.png")],
        ..SavedConcept::default()
    }
}

fn queries(saved: &Saved) -> Vec<&str> {
    saved.smart_views.iter().map(|v| v.query.as_str()).collect()
}

#[test]
fn every_later_save_keeps_what_another_copy_added() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let (mut a, mut b) = (RunningCopy::launch(&path), RunningCopy::launch(&path));
    b.saved.smart_views.push(pinned("clouds"));
    b.saved.concepts.push(trained("warm"));
    b.saved.view.folders.push(saved_folder(at("/from-b")));
    b.saved.appearance = crate::Appearance::Dark;
    b.saved.indexing_resources = crate::IndexingResources::Low;
    b.save();
    for query in ["one", "two", "three"] {
        a.saved.view.query = query.into();
        a.save();
        let file = RunningCopy::launch(&path).saved;
        assert_eq!(file.view.query, query);
        assert_eq!(queries(&file), ["clouds"], "{query}");
        assert_eq!(file.concepts, b.saved.concepts, "{query}");
        assert_eq!(file.view.folders, b.saved.view.folders, "{query}");
        assert_eq!(file.appearance, crate::Appearance::Dark, "{query}");
        assert_eq!(
            file.indexing_resources,
            crate::IndexingResources::Low,
            "{query}"
        );
    }
}

#[test]
fn a_save_does_not_bring_back_what_another_copy_took_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let mut first = RunningCopy::launch(&path);
    first.saved.smart_views.push(pinned("shared"));
    first.saved.concepts.push(trained("shared"));
    first.save();
    let (mut a, mut b) = (RunningCopy::launch(&path), RunningCopy::launch(&path));
    b.saved.smart_views.clear();
    b.saved.concepts.clear();
    b.save();
    a.saved.smart_views.push(pinned("mine"));
    a.saved.concepts.push(trained("mine"));
    a.save();
    let file = RunningCopy::launch(&path).saved;
    assert_eq!(queries(&file), ["mine"]);
    assert_eq!(file.concepts, [trained("mine")]);
}

#[test]
fn a_view_pinned_in_two_copies_is_saved_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let (mut a, mut b) = (RunningCopy::launch(&path), RunningCopy::launch(&path));
    for (copy, id) in [(&mut a, "from-a"), (&mut b, "from-b")] {
        copy.saved.smart_views.push(SavedSmartView {
            id: id.into(),
            ..pinned("sunset")
        });
        copy.save();
    }
    assert_eq!(queries(&RunningCopy::launch(&path).saved), ["sunset"]);
}

#[test]
fn what_the_stage_shows_and_how_come_from_one_copy_as_do_the_filters_two_parts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let (mut a, mut b) = (RunningCopy::launch(&path), RunningCopy::launch(&path));
    b.saved.view.current = Some(at("/p/docs"));
    b.saved.view.view = StageView::Folder;
    b.saved.view.kind = KindFilter::Images;
    b.save();
    a.saved.view.current = Some(at("/p/a.txt"));
    a.saved.view.query = "words".into();
    a.save();
    let file = RunningCopy::launch(&path).saved.view;
    assert_eq!(
        (file.current, file.view),
        (Some(at("/p/a.txt")), StageView::File)
    );
    assert_eq!((file.query.as_str(), file.kind), ("words", KindFilter::All));
}

#[test]
fn a_state_that_stops_being_usable_while_the_app_runs_is_kept_too() {
    let later_build = r#"{"version": 99}"#;
    for text in [later_build, "{"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        RunningCopy::launch(&path).save();
        let mut running = RunningCopy::launch(&path);
        fs::write(&path, text).unwrap();
        running.saved.view.query = "later".into();
        running.save();
        assert_eq!(names_in(dir.path()), ["state.json", "state.json.bak"]);
        assert_eq!(
            fs::read_to_string(dir.path().join("state.json.bak")).unwrap(),
            text
        );
        assert_eq!(RunningCopy::launch(&path).saved, running.saved);
    }
}

#[cfg(unix)]
#[test]
fn a_state_that_cannot_be_read_is_kept_too() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    fs::write(&path, "{}").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let root_reads_it_anyway = fs::read(&path).is_ok();
    RunningCopy::launch(&path).save();
    assert_eq!(names_in(dir.path()), ["state.json", "state.json.bak"]);
    assert!(root_reads_it_anyway || fs::read(path.with_added_extension("bak")).is_err());
}

#[test]
fn a_ticket_does_not_wait_for_a_save_being_written() {
    let dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(dir.path().join("state.json"));
    let writing = store.lock();
    let (sender, receiver) = std::sync::mpsc::channel();
    let asking = store.clone();
    let ui_thread = std::thread::spawn(move || sender.send(asking.ticket()));
    let ticket = receiver.recv_timeout(std::time::Duration::from_secs(5));
    drop(writing);
    ui_thread.join().unwrap().unwrap();
    assert_eq!(ticket, Ok(1));
}

#[derive(Clone, Copy, Debug)]
enum Edit {
    OnlyTheStage,
    Add,
    AddWhatBothAdd,
    ChangeShared,
    RemoveShared,
    ChangeAdded,
    RemoveAdded,
}

const FIRST_EDITS: [Edit; 5] = [
    Edit::OnlyTheStage,
    Edit::Add,
    Edit::AddWhatBothAdd,
    Edit::ChangeShared,
    Edit::RemoveShared,
];

const SECOND_EDITS: [Edit; 7] = [
    Edit::OnlyTheStage,
    Edit::Add,
    Edit::AddWhatBothAdd,
    Edit::ChangeShared,
    Edit::RemoveShared,
    Edit::ChangeAdded,
    Edit::RemoveAdded,
];

const ORDERS_OF_TWO_SAVES_EACH: [[usize; 4]; 6] = [
    [0, 0, 1, 1],
    [0, 1, 0, 1],
    [0, 1, 1, 0],
    [1, 0, 0, 1],
    [1, 0, 1, 0],
    [1, 1, 0, 0],
];

const SHARED: &str = "shared";
const BOTH: &str = "both";

type Named = BTreeMap<String, String>;

/// What each copy last did to each entry: gave it a name, or took it out.
type LastWords = BTreeMap<String, [Option<Option<String>>; 2]>;

struct Editor {
    copy: usize,
    saved: Saved,
    written: Written,
    added: Vec<String>,
}

impl Editor {
    fn launch(copy: usize, file: &[u8]) -> Self {
        Self {
            copy,
            saved: super::decode(file).unwrap(),
            written: Written {
                asked: Some(file.to_owned()),
                ..Written::default()
            },
            added: Vec::new(),
        }
    }

    fn edit(&mut self, edit: Edit, turn: usize, words: &mut LastWords) {
        let label = format!("copy {} turn {turn}", self.copy);
        let (view, path) = if self.copy == 0 {
            (StageView::File, format!("/p/{turn}.txt"))
        } else {
            (StageView::Folder, format!("/p/{turn}"))
        };
        self.saved.view.view = view;
        self.saved.view.current = Some(at(&path));
        let entry = match edit {
            Edit::OnlyTheStage => return,
            Edit::Add => label.clone(),
            Edit::AddWhatBothAdd => BOTH.to_owned(),
            Edit::ChangeShared | Edit::RemoveShared => SHARED.to_owned(),
            Edit::ChangeAdded | Edit::RemoveAdded => match self.added.last() {
                Some(added) => added.clone(),
                None => return,
            },
        };
        let (views, concepts) = (&mut self.saved.smart_views, &mut self.saved.concepts);
        let word = match edit {
            Edit::Add | Edit::AddWhatBothAdd => {
                if views.iter().any(|view| view.query == entry) {
                    return;
                }
                views.push(SavedSmartView {
                    id: format!("{label} {entry}"),
                    ..pinned(&entry)
                });
                concepts.push(trained(&entry));
                self.added.push(entry.clone());
                Some(entry.clone())
            }
            Edit::RemoveShared | Edit::RemoveAdded => {
                views.retain(|view| view.query != entry);
                concepts.retain(|concept| concept.id != entry);
                None
            }
            Edit::OnlyTheStage | Edit::ChangeShared | Edit::ChangeAdded => {
                for view in views.iter_mut().filter(|view| view.query == entry) {
                    view.name.clone_from(&label);
                }
                for concept in concepts.iter_mut().filter(|c| c.id == entry) {
                    concept.name.clone_from(&label);
                }
                let there = views.iter().any(|view| view.query == entry);
                there.then_some(label)
            }
        };
        words.entry(entry).or_default()[self.copy] = Some(word);
    }

    fn save(&mut self, file: &mut Vec<u8>) {
        let local = encode(&self.saved).unwrap();
        let disk = io::Result::Ok(file.clone());
        let put = |bytes: &[u8], found| {
            assert_eq!(found, Found::Replaced);
            *file = bytes.to_owned();
            Ok(())
        };
        assert!(self.written.save(local, disk, put).unwrap());
    }
}

fn broken_rule(file: &Saved, words: &LastWords, last_saver: &Saved) -> Option<String> {
    let views = file.smart_views.iter();
    let views: Named = views.map(|v| (v.query.clone(), v.name.clone())).collect();
    let concepts = file.concepts.iter();
    let concepts: Named = concepts.map(|c| (c.id.clone(), c.name.clone())).collect();
    if (views.len(), concepts.len()) != (file.smart_views.len(), file.concepts.len()) {
        return Some("an entry is there twice".to_owned());
    }
    let mut words = words.clone();
    words.entry(SHARED.to_owned()).or_default();
    for list in [&views, &concepts] {
        for (entry, words) in &words {
            let mut may_be: Vec<Option<String>> = words.iter().flatten().cloned().collect();
            if may_be.is_empty() {
                may_be.push(Some(entry.clone()));
            }
            let is = list.get(entry).cloned();
            if !may_be.contains(&is) {
                return Some(format!("{entry} is {is:?}, not {may_be:?}"));
            }
        }
        if let Some(stray) = list.keys().find(|entry| !words.contains_key(*entry)) {
            return Some(format!("nobody added {stray}"));
        }
    }
    let stage = |saved: &Saved| (saved.view.current.clone(), saved.view.view);
    let (shows, showed) = (stage(file), stage(last_saver));
    (shows != showed).then(|| format!("the stage is {shows:?}, not {showed:?}"))
}

#[test]
fn what_one_copy_did_and_the_other_did_not_touch_is_in_the_file_in_any_order() {
    let mut first = Saved::default();
    first.smart_views.push(pinned(SHARED));
    first.concepts.push(trained(SHARED));
    let first = encode(&first).unwrap();
    let mut walked = 0;
    for a in FIRST_EDITS
        .iter()
        .flat_map(|e| SECOND_EDITS.map(|f| [*e, f]))
    {
        for b in FIRST_EDITS
            .iter()
            .flat_map(|e| SECOND_EDITS.map(|f| [*e, f]))
        {
            for order in ORDERS_OF_TWO_SAVES_EACH {
                let mut file = first.clone();
                let mut copies = [0, 1].map(|copy| Editor::launch(copy, &file));
                let mut turns = [a.iter(), b.iter()];
                let mut words = LastWords::new();
                for copy in order {
                    let turn = 3 - turns[copy].len();
                    let edit = *turns[copy].next().unwrap();
                    copies[copy].edit(edit, turn, &mut words);
                    copies[copy].save(&mut file);
                }
                let file = super::decode(&file).unwrap();
                if let Some(rule) = broken_rule(&file, &words, &copies[order[3]].saved) {
                    panic!("{rule}\ncopy 0 does {a:?}, copy 1 {b:?}, saved in order {order:?}");
                }
                walked += 1;
            }
        }
    }
    assert_eq!(walked, (5 * 7) * (5 * 7) * 6);
}

#[test]
fn a_copy_started_on_another_folder_keeps_existing_folders() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let mut first = RunningCopy::launch(&path);
    first.saved.view.folders.push(saved_folder(at("/first")));
    first.save();

    let mut second = RunningCopy::launch(&path);
    let opened = [at("/second")];
    second.store.scope_baseline_folders(&opened);
    second.saved.view.folders = vec![saved_folder(at("/second"))];
    second.save();

    let after_first_save = RunningCopy::launch(&path).saved.view.folders;
    let paths: Vec<_> = after_first_save.iter().map(|f| f.path.clone()).collect();
    assert_eq!(paths, [at("/first"), at("/second")]);

    second.saved.view.query = "notes".into();
    second.save();
    let after_second_save = RunningCopy::launch(&path).saved.view.folders;
    let paths: Vec<_> = after_second_save.iter().map(|f| f.path.clone()).collect();
    assert_eq!(paths, [at("/first"), at("/second")]);
}

#[test]
fn welcome_tips_preference_merges_between_two_copies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("state.json");
    let (mut a, mut b) = (RunningCopy::launch(&path), RunningCopy::launch(&path));
    b.saved.welcome_tips = crate::WelcomeTips::Hidden;
    b.save();
    a.saved.appearance = crate::Appearance::Dark;
    a.save();
    let merged = RunningCopy::launch(&path).saved;
    assert_eq!(merged.welcome_tips, crate::WelcomeTips::Hidden);
    assert_eq!(merged.appearance, crate::Appearance::Dark);

    let (mut c, mut d) = (RunningCopy::launch(&path), RunningCopy::launch(&path));
    c.saved.welcome_tips = crate::WelcomeTips::Show;
    c.save();
    d.saved.view.query = "logs".into();
    d.save();
    let merged = RunningCopy::launch(&path).saved;
    assert_eq!(merged.welcome_tips, crate::WelcomeTips::Show);
    assert_eq!(merged.view.query, "logs");
}
