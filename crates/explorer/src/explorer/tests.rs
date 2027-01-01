use std::sync::Arc;

use super::{Explorer, RowView};
use crate::{
    Check, Direction, Kind, KindFilter, NodeId, SavedFolder, SavedSelection, Sort, SortKey, Tree,
};

fn explorer(paths: &[&str]) -> Explorer {
    Explorer::new(Arc::new(Tree::from_paths(paths).unwrap()))
}

fn id(explorer: &Explorer, path: &str) -> NodeId<'static> {
    explorer
        .tree()
        .find(path)
        .unwrap_or_else(|| panic!("no node at {path:?}"))
        .detach()
}

fn rows(explorer: &Explorer) -> Vec<String> {
    let tree = explorer.tree();
    explorer.rows().iter().map(|&row| tree.path(row)).collect()
}

fn gallery(explorer: &Explorer) -> Vec<String> {
    let tree = explorer.tree();
    explorer.gallery().map(|file| tree.path(file)).collect()
}

const SAMPLE: [&str; 6] = [
    "docs/a.md",
    "docs/b.md",
    "docs/deep/c.png",
    "empty/",
    "src/main.rs",
    "top.txt",
];

#[test]
fn a_new_explorer_shows_the_top_level_closed() {
    let explorer = explorer(&SAMPLE);
    assert_eq!(rows(&explorer), ["docs", "empty", "src", "top.txt"]);
    assert_eq!(explorer.sort(), Sort::default());
    assert!(!explorer.visibility().is_active());
    assert_eq!(explorer.gallery_len(), 0);
    assert!(format!("{explorer:?}").contains("rows: 4"));
}

#[test]
fn the_selection_and_gallery_print_briefly() {
    let mut explorer = explorer(&SAMPLE);
    explorer.toggle_check(id(&explorer, "top.txt"));
    let top = id(&explorer, "top.txt").index();
    assert!(format!("{:?}", explorer.selection()).contains(&format!("files: [{top}]")));
    assert!(format!("{:?}", explorer.gallery()).starts_with("Gallery"));
}

#[test]
fn the_chevron_opens_and_closes_a_folder() {
    let mut explorer = explorer(&SAMPLE);
    let docs = id(&explorer, "docs");
    explorer.toggle_folder(docs);
    assert!(explorer.is_open(docs));
    assert_eq!(
        rows(&explorer),
        [
            "docs",
            "docs/deep",
            "docs/a.md",
            "docs/b.md",
            "empty",
            "src",
            "top.txt"
        ]
    );
    assert_eq!(explorer.row_of(id(&explorer, "docs/b.md")), Some(3));
    explorer.toggle_folder(docs);
    assert!(!explorer.is_open(docs));
    assert_eq!(rows(&explorer), ["docs", "empty", "src", "top.txt"]);
    assert_eq!(explorer.row_of(id(&explorer, "docs/b.md")), None);
}

#[test]
fn files_and_the_root_do_not_open() {
    let mut explorer = explorer(&SAMPLE);
    explorer.toggle_folder(id(&explorer, "top.txt"));
    explorer.toggle_folder(NodeId::ROOT);
    assert!(!explorer.is_open(id(&explorer, "top.txt")));
    assert_eq!(rows(&explorer), ["docs", "empty", "src", "top.txt"]);
}

#[test]
fn expand_all_and_collapse_all() {
    let mut explorer = explorer(&SAMPLE);
    explorer.expand_all();
    assert_eq!(explorer.rows().len(), explorer.tree().node_count() - 1);
    assert!(explorer.is_open(id(&explorer, "docs/deep")));
    explorer.collapse_all();
    assert_eq!(rows(&explorer), ["docs", "empty", "src", "top.txt"]);
}

#[test]
fn a_mixed_folder_completes_on_click() {
    let mut explorer = explorer(&SAMPLE);
    explorer.toggle_check(id(&explorer, "docs/a.md"));
    let docs = id(&explorer, "docs");
    assert_eq!(explorer.check(docs), Check::Mixed);
    explorer.toggle_check(docs);
    assert_eq!(explorer.check(docs), Check::On);
    assert_eq!(explorer.gallery_len(), 3);
}

#[test]
fn a_fully_checked_folder_clears_on_click() {
    let mut explorer = explorer(&SAMPLE);
    let docs = id(&explorer, "docs");
    explorer.toggle_check(docs);
    explorer.toggle_check(id(&explorer, "top.txt"));
    explorer.toggle_check(docs);
    assert_eq!(explorer.check(docs), Check::Off);
    assert_eq!(gallery(&explorer), ["top.txt"]);
    assert!(explorer.is_selected(id(&explorer, "top.txt")));
    assert_eq!(explorer.selection().count(), 1);
}

#[test]
fn select_all_under_a_filter_selects_only_matches() {
    let mut explorer = explorer(&SAMPLE);
    explorer.set_filter("md", KindFilter::All);
    explorer.select_all();
    assert_eq!(gallery(&explorer), ["docs/a.md", "docs/b.md"]);
    assert_eq!(explorer.check(NodeId::ROOT), Check::On);
    explorer.clear_selection();
    assert_eq!(explorer.gallery_len(), 0);
}

#[test]
fn unchecking_a_folder_under_a_filter_clears_hidden_files_too() {
    let mut explorer = explorer(&SAMPLE);
    let docs = id(&explorer, "docs");
    explorer.toggle_check(docs);
    explorer.set_filter("a.md", KindFilter::All);
    assert_eq!(explorer.check(docs), Check::On);
    explorer.toggle_check(docs);
    assert_eq!(explorer.gallery_len(), 0);
}

#[test]
fn folders_sort_before_files_in_both_directions() {
    let mut explorer = explorer(&["b.txt", "a/", "c/", "D.txt"]);
    explorer.set_sort(Sort {
        key: SortKey::Name,
        direction: Direction::Descending,
    });
    assert_eq!(rows(&explorer), ["c", "a", "D.txt", "b.txt"]);
    explorer.set_sort(Sort::default());
    assert_eq!(rows(&explorer), ["a", "c", "b.txt", "D.txt"]);
}

#[test]
fn file2_sorts_before_file10() {
    let explorer = explorer(&["file10.txt", "file2.txt", "file1.txt"]);
    assert_eq!(rows(&explorer), ["file1.txt", "file2.txt", "file10.txt"]);
}

#[test]
fn the_filter_finds_a_file_inside_a_closed_folder_and_shows_its_ancestors_open() {
    let mut explorer = explorer(&["deep/er/target.txt", "deep/er/other.txt", "side/x.txt"]);
    assert_eq!(rows(&explorer), ["deep", "side"]);
    explorer.set_filter("target", KindFilter::All);
    assert_eq!(rows(&explorer), ["deep", "deep/er", "deep/er/target.txt"]);
    assert!(explorer.is_open(id(&explorer, "deep")));
    // The stored open folders come back when the filter clears.
    explorer.set_filter("", KindFilter::All);
    assert_eq!(rows(&explorer), ["deep", "side"]);
}

#[test]
fn every_include_term_must_match() {
    let mut explorer = explorer(&["red apple.txt", "red.txt", "apple.txt"]);
    explorer.set_filter("apple red", KindFilter::All);
    assert_eq!(rows(&explorer), ["red apple.txt"]);
}

#[test]
fn closing_a_folder_under_a_filter_lasts_until_the_query_or_kind_changes() {
    let mut explorer = explorer(&["a/x.md", "a/y.md", "b/x.md"]);
    let (a, b) = (id(&explorer, "a"), id(&explorer, "b"));
    explorer.toggle_folder(b);
    explorer.set_filter("x", KindFilter::All);
    assert_eq!(rows(&explorer), ["a", "a/x.md", "b", "b/x.md"]);
    explorer.toggle_folder(a);
    assert!(!explorer.is_open(a));
    assert_eq!(rows(&explorer), ["a", "b", "b/x.md"]);
    // The same query again keeps the closed folder.
    explorer.set_filter("x", KindFilter::All);
    assert_eq!(rows(&explorer), ["a", "b", "b/x.md"]);
    // A different query, or kind, reopens it.
    explorer.set_filter("x.", KindFilter::All);
    assert_eq!(rows(&explorer), ["a", "a/x.md", "b", "b/x.md"]);
    explorer.toggle_folder(a);
    explorer.set_filter("x.", KindFilter::Text);
    assert_eq!(rows(&explorer), ["a", "a/x.md", "b", "b/x.md"]);
    // Filtering by a folder name opens it with its contents and lets it toggle.
    explorer.set_filter("a", KindFilter::All);
    assert_eq!(rows(&explorer), ["a", "a/x.md", "a/y.md"]);
    explorer.toggle_folder(a);
    assert_eq!(rows(&explorer), ["a"]);
    // The stored open folders were never touched.
    explorer.set_filter("", KindFilter::All);
    assert_eq!(rows(&explorer), ["a", "b", "b/x.md"]);
}

#[test]
fn expand_and_collapse_all_under_a_filter_are_temporary() {
    let mut explorer = explorer(&["a/x.txt", "b/x.txt"]);
    explorer.set_filter("x", KindFilter::All);
    explorer.collapse_all();
    assert_eq!(rows(&explorer), ["a", "b"]);
    explorer.expand_all();
    assert_eq!(rows(&explorer), ["a", "a/x.txt", "b", "b/x.txt"]);
    explorer.collapse_all();
    explorer.set_filter("", KindFilter::All);
    assert_eq!(rows(&explorer), ["a", "b"]);
    explorer.expand_all();
    explorer.set_filter("x", KindFilter::All);
    explorer.set_filter("", KindFilter::All);
    assert_eq!(rows(&explorer), ["a", "a/x.txt", "b", "b/x.txt"]);
}

#[test]
fn reveal_opens_the_folders_above_a_node() {
    let mut explorer = explorer(&SAMPLE);
    let deep = id(&explorer, "docs/deep/c.png");
    assert_eq!(explorer.reveal(deep), Some(2));
    assert_eq!(
        rows(&explorer)[..3],
        ["docs", "docs/deep", "docs/deep/c.png"]
    );
    // Already on screen: nothing changes.
    assert_eq!(explorer.reveal(deep), Some(2));
    assert_eq!(explorer.reveal(id(&explorer, "top.txt")), Some(7));
    assert_eq!(explorer.reveal(NodeId::ROOT), None);
}

#[test]
fn reveal_under_a_filter_reopens_closed_folders_and_skips_hidden_nodes() {
    let mut explorer = explorer(&SAMPLE);
    explorer.set_filter("c.png", KindFilter::All);
    explorer.collapse_all();
    assert_eq!(rows(&explorer), ["docs"]);
    assert_eq!(explorer.reveal(id(&explorer, "docs/deep/c.png")), Some(2));
    assert_eq!(rows(&explorer), ["docs", "docs/deep", "docs/deep/c.png"]);
    assert_eq!(explorer.reveal(id(&explorer, "top.txt")), None);
}

#[test]
fn a_filter_is_active_once_its_result_is_applied() {
    let mut explorer = explorer(&SAMPLE);
    assert!(!explorer.is_filter_active());
    let job = explorer.filter_job("md ", KindFilter::Text);
    // Asked for, not shown yet.
    assert!(!explorer.is_filter_active());
    assert!(explorer.apply_filter(job.run().unwrap()));
    assert!(explorer.is_filter_active());
    explorer.set_filter("", KindFilter::All);
    assert!(!explorer.is_filter_active());
}

#[test]
fn which_folders_can_open() {
    use std::path::PathBuf;

    use crate::tree::RawTree;

    let mut explorer = explorer(&SAMPLE);
    let (docs, deep, empty) = (
        id(&explorer, "docs"),
        id(&explorer, "docs/deep"),
        id(&explorer, "empty"),
    );
    assert!(explorer.can_open(docs));
    assert!(explorer.can_open(empty));
    assert!(!explorer.can_open(id(&explorer, "top.txt")));
    assert!(!explorer.can_open(NodeId::ROOT));
    // "deep" matches `docs/deep` and reveals its descendant `c.png`.
    explorer.set_filter("deep", KindFilter::All);
    assert!(explorer.can_open(docs));
    assert!(explorer.can_open(deep));
    assert!(!explorer.can_open(empty));
    // An empty folder matched by name has nothing below it to open.
    explorer.set_filter("empty", KindFilter::All);
    assert!(!explorer.can_open(empty));

    let mut raw = RawTree::new("root", true).unwrap();
    let locked = raw.push(0, "locked", Kind::Dir).unwrap();
    raw.set_kind(locked, Kind::Unreadable);
    let tree = Arc::new(raw.build(PathBuf::from("/root")).unwrap());
    let explorer = Explorer::new(tree);
    assert!(!explorer.can_open(NodeId::new(1)));
}

#[test]
fn set_open_opens_and_closes_and_ignores_what_cannot_open() {
    let mut explorer = explorer(&SAMPLE);
    let docs = id(&explorer, "docs");
    explorer.set_open(docs, true);
    explorer.set_open(docs, true);
    assert!(explorer.is_open(docs));
    assert_eq!(rows(&explorer)[..3], ["docs", "docs/deep", "docs/a.md"]);
    explorer.set_open(id(&explorer, "top.txt"), true);
    explorer.set_open(NodeId::ROOT, false);
    assert_eq!(rows(&explorer).len(), 7);
    explorer.set_open(docs, false);
    assert_eq!(rows(&explorer), ["docs", "empty", "src", "top.txt"]);
    // Under a filter it closes and reopens what the filter opened.
    explorer.set_filter("deep", KindFilter::All);
    assert_eq!(rows(&explorer), ["docs", "docs/deep", "docs/deep/c.png"]);
    explorer.set_open(docs, false);
    assert_eq!(rows(&explorer), ["docs"]);
    explorer.set_open(docs, true);
    explorer.set_open(id(&explorer, "docs/deep"), false);
    assert_eq!(rows(&explorer), ["docs", "docs/deep"]);
    explorer.set_open(id(&explorer, "docs/deep"), true);
    assert_eq!(rows(&explorer), ["docs", "docs/deep", "docs/deep/c.png"]);
    // An empty folder matched by name cannot open.
    explorer.set_filter("empty", KindFilter::All);
    explorer.set_open(id(&explorer, "empty"), true);
    assert_eq!(rows(&explorer), ["empty"]);
    // The stored open folders were not touched.
    explorer.set_filter("", KindFilter::All);
    assert_eq!(rows(&explorer), ["docs", "empty", "src", "top.txt"]);
}

#[test]
fn a_row_view_holds_what_a_row_draws() {
    let tree =
        Tree::from_paths_with_sizes(&[("docs/a.md", 10), ("docs/b.MD", 5), ("top", 1)]).unwrap();
    let mut explorer = Explorer::new(Arc::new(tree));
    let docs = id(&explorer, "docs");
    explorer.toggle_folder(docs);
    explorer.toggle_check(id(&explorer, "docs/a.md"));
    let folder = explorer.row(0).unwrap();
    assert_eq!(
        folder,
        RowView {
            checkable: true,
            id: docs,
            depth: 1,
            kind: Kind::Dir,
            name: "docs",
            check: Check::Mixed,
            open: true,
            can_open: true,
            size: Some(15),
            size_bps: Some(9_375),
            ext: "",
        }
    );
    let file = explorer.row(2).unwrap();
    assert_eq!(
        (
            file.name,
            file.depth,
            file.check,
            file.open,
            file.can_open,
            file.size,
            file.size_bps,
            file.ext
        ),
        (
            "b.MD",
            2,
            Check::Off,
            false,
            false,
            Some(5),
            Some(3_333),
            "md"
        )
    );
    assert_eq!(explorer.row(3).unwrap().ext, "");
    assert_eq!(explorer.row(4), None);
}

#[test]
fn a_stale_filter_result_is_rejected() {
    let mut explorer = explorer(&SAMPLE);
    let first = explorer.filter_job("md", KindFilter::All).run().unwrap();
    let second = explorer.filter_job("rs", KindFilter::All);
    // The first job was made before the second, so its result is stale.
    assert!(!explorer.apply_filter(first));
    assert_eq!(rows(&explorer), ["docs", "empty", "src", "top.txt"]);
    let second = second.run().unwrap();
    assert!(explorer.apply_filter(second.clone()));
    assert_eq!(rows(&explorer), ["src", "src/main.rs"]);
    // A synchronous filter supersedes it too.
    explorer.set_filter("top", KindFilter::All);
    assert!(!explorer.apply_filter(second));
    assert_eq!(rows(&explorer), ["top.txt"]);
}

#[test]
fn a_job_runs_on_another_thread() {
    let mut explorer = explorer(&SAMPLE);
    let job = explorer.filter_job("md", KindFilter::All);
    let result = std::thread::spawn(move || job.run())
        .join()
        .unwrap()
        .unwrap();
    assert!(explorer.apply_filter(result));
    assert_eq!(rows(&explorer), ["docs", "docs/a.md", "docs/b.md"]);
}

#[test]
fn a_superseded_job_stops_without_a_result() {
    let mut explorer = explorer(&SAMPLE);
    let old = explorer.filter_job("md", KindFilter::All);
    let new = explorer.filter_job("md", KindFilter::Images);
    assert!(old.run().is_none());
    assert!(new.run().is_some());
}

#[test]
fn a_filter_result_from_another_explorer_is_rejected() {
    let mut a = explorer(&["x/1.txt", "x/2.txt", "y.txt"]);
    let job = a.filter_job("1", KindFilter::All);
    let owned: Vec<String> = (0..200).map(|i| format!("big/f{i}.txt")).collect();
    let paths: Vec<&str> = owned.iter().map(String::as_str).collect();
    let mut b = explorer(&paths);
    let _pending = b.filter_job("f1", KindFilter::All);
    // Both explorers are at their first generation.
    assert!(!b.apply_filter(job.run().unwrap()));
    assert!(!b.visibility().is_active());
    assert_eq!(rows(&b), ["big"]);
    assert_eq!(b.check(NodeId::ROOT), Check::Off);
}

/// The open folders and checks of a tree of one scan.
fn saved(explorer: &Explorer) -> SavedFolder {
    explorer.snapshot().folder(NodeId::ROOT)
}

fn checks(folders: &[&str], files: &[&str]) -> SavedSelection {
    let owned = |paths: &[&str]| paths.iter().map(|&path| path.to_owned()).collect();
    SavedSelection {
        folders: owned(folders),
        files: owned(files),
    }
}

#[test]
fn a_saved_folder_restores_what_is_still_there() {
    let mut view = explorer(&SAMPLE);
    view.toggle_folder(id(&view, "docs"));
    view.toggle_folder(id(&view, "docs/deep"));
    view.toggle_check(id(&view, "docs/a.md"));
    view.toggle_check(id(&view, "top.txt"));
    let mut saved = saved(&view);
    assert_eq!(saved.open, ["docs", "docs/deep"]);
    assert_eq!(saved.selection, checks(&[], &["docs/a.md", "top.txt"]));

    // The folder changed meanwhile: `top.txt` is gone, `src` became a file.
    let mut restored = explorer(&[
        "docs/a.md",
        "docs/deep/c.png",
        "open/x.txt",
        "src",
        "new.txt",
    ]);
    restored.toggle_check(id(&restored, "new.txt"));
    restored.toggle_folder(id(&restored, "open"));
    saved
        .open
        .extend(["src", "missing", "../x"].map(str::to_owned));
    saved
        .selection
        .files
        .extend(["docs", ""].map(str::to_owned));
    assert!(restored.restore_folder(&saved));
    assert_eq!(gallery(&restored), ["docs/a.md"]);
    assert_eq!(
        rows(&restored),
        [
            "docs",
            "docs/deep",
            "docs/deep/c.png",
            "docs/a.md",
            "open",
            "new.txt",
            "src"
        ]
    );
    assert_eq!(self::saved(&restored).open, ["docs", "docs/deep"]);
}

#[test]
fn a_snapshot_saves_fully_checked_folders_as_one_entry() {
    let mut view = explorer(&[
        "a/x.txt",
        "a/y.txt",
        "b/deep/1.txt",
        "b/deep/2.txt",
        "b/z.txt",
        "c/empty/",
        "top.txt",
    ]);
    let none = view.snapshot();
    assert_eq!(none.folder(NodeId::ROOT), SavedFolder::default());
    assert!(format!("{none:?}").contains("selected: 0"));

    view.toggle_check(id(&view, "a"));
    view.toggle_check(id(&view, "b/deep"));
    view.toggle_check(id(&view, "top.txt"));
    view.toggle_folder(id(&view, "b"));
    let snapshot = view.snapshot();
    let before = SavedFolder {
        path: "".into(),
        open: vec!["b".into()],
        selection: checks(&["a", "b/deep"], &["top.txt"]),
    };
    assert_eq!(snapshot.folder(NodeId::ROOT), before);

    // A change after the snapshot does not reach it.
    view.select_all();
    assert_eq!(snapshot.folder(NodeId::ROOT), before);
    // Everything checked is the root alone.
    assert_eq!(saved(&view).selection, checks(&[""], &[]));
}

#[test]
fn a_compact_selection_restores_the_same_checks() {
    let paths = [
        "a/x.txt",
        "a/y.txt",
        "b/deep/1.txt",
        "b/deep/2.txt",
        "b/z.txt",
        "top.txt",
    ];
    for pick in [
        &["a"][..],
        &["b/deep/1.txt", "top.txt"],
        &["a", "b"],
        &["b/deep", "b/z.txt", "a/x.txt"],
        &[""],
    ] {
        let mut view = explorer(&paths);
        for path in pick {
            view.toggle_check(id(&view, path));
        }
        let mut restored = explorer(&paths);
        restored.toggle_check(id(&restored, "a/y.txt"));
        assert!(restored.restore_folder(&saved(&view)));
        assert_eq!(gallery(&restored), gallery(&view), "{pick:?}");
    }
}

#[test]
fn a_saved_folder_checks_what_it_holds_when_restored() {
    let mut restored = explorer(&["a/old.txt", "a/new.txt", "a/sub/more.txt", "b.txt", "c/"]);
    assert!(restored.restore_folder(&SavedFolder {
        // A file named as a folder, a folder named as a file, an empty
        // folder and paths that are gone are skipped.
        selection: checks(&["a", "b.txt", "c", "gone"], &["c", "gone.txt"]),
        ..SavedFolder::default()
    }));
    assert_eq!(
        gallery(&restored),
        ["a/sub/more.txt", "a/new.txt", "a/old.txt"]
    );
    assert!(!restored.is_selected(id(&restored, "b.txt")));
}

#[test]
fn a_snapshot_holds_the_stored_open_folders_only() {
    use std::path::PathBuf;

    use crate::tree::RawTree;

    let mut raw = RawTree::new("root", true).unwrap();
    let dir = raw.push(0, "dir", Kind::Dir).unwrap();
    raw.push(dir, "f.txt", Kind::File).unwrap();
    let locked = raw.push(0, "locked", Kind::Dir).unwrap();
    raw.set_kind(locked, Kind::Unreadable);
    let mut explorer = Explorer::new(Arc::new(raw.build(PathBuf::from("/root")).unwrap()));
    explorer.expand_all();
    assert_eq!(saved(&explorer).open, ["dir"]);
    // Closing under a filter is temporary and not saved.
    explorer.set_filter("f", KindFilter::All);
    explorer.collapse_all();
    assert_eq!(saved(&explorer).open, ["dir"]);
}

#[test]
fn a_size_sort_is_redone_when_sizes_arrive() {
    use std::path::PathBuf;

    use crate::tree::RawTree;

    let mut raw = RawTree::new("root", false).unwrap();
    raw.push(0, "a", Kind::File).unwrap();
    raw.push(0, "b", Kind::File).unwrap();
    let tree = Arc::new(raw.build(PathBuf::from("/root")).unwrap());
    let mut explorer = Explorer::new(Arc::clone(&tree));
    explorer.set_sort(Sort {
        key: SortKey::Size,
        direction: Direction::Descending,
    });
    assert_eq!(rows(&explorer), ["a", "b"]);
    tree.set_sizes(&[0, 1, 2]);
    explorer.sizes_loaded();
    assert_eq!(rows(&explorer), ["b", "a"]);
    explorer.set_sort(Sort::default());
    explorer.sizes_loaded();
    assert_eq!(rows(&explorer), ["a", "b"]);
}

#[test]
fn a_size_sort_catches_up_on_the_next_change_without_being_told() {
    use std::path::PathBuf;

    use crate::tree::RawTree;

    let mut raw = RawTree::new("root", false).unwrap();
    let dir = raw.push(0, "dir", Kind::Dir).unwrap();
    raw.push(dir, "inner", Kind::File).unwrap();
    raw.push(0, "a", Kind::File).unwrap();
    raw.push(0, "b", Kind::File).unwrap();
    let tree = Arc::new(raw.build(PathBuf::from("/root")).unwrap());
    let mut explorer = Explorer::new(Arc::clone(&tree));
    explorer.set_sort(Sort {
        key: SortKey::Size,
        direction: Direction::Descending,
    });
    assert_eq!(rows(&explorer), ["dir", "a", "b"]);
    // Ids: root 0, dir 1, inner 2, a 3, b 4.
    tree.set_sizes(&[0, 0, 1, 2, 3]);
    // The app forgot `sizes_loaded`; any change to the view catches up.
    explorer.toggle_folder(id(&explorer, "dir"));
    assert_eq!(rows(&explorer), ["dir", "dir/inner", "b", "a"]);
}

#[test]
fn the_gallery_follows_display_order_and_ignores_the_filter() {
    let mut explorer = explorer(&SAMPLE);
    explorer.select_all();
    explorer.set_filter("rs", KindFilter::All);
    assert_eq!(
        gallery(&explorer),
        [
            "docs/deep/c.png",
            "docs/a.md",
            "docs/b.md",
            "src/main.rs",
            "top.txt"
        ]
    );
    explorer.set_sort(Sort {
        key: SortKey::Name,
        direction: Direction::Descending,
    });
    assert_eq!(
        gallery(&explorer),
        [
            "src/main.rs",
            "docs/deep/c.png",
            "docs/b.md",
            "docs/a.md",
            "top.txt"
        ]
    );
    assert_eq!(explorer.gallery_len(), 5);
    assert_eq!(
        explorer.gallery_position(id(&explorer, "docs/b.md")),
        Some(2)
    );
}

#[test]
fn next_and_previous_work_from_any_node() {
    let mut explorer = explorer(&SAMPLE);
    let (a, c, main, top) = (
        id(&explorer, "docs/a.md"),
        id(&explorer, "docs/deep/c.png"),
        id(&explorer, "src/main.rs"),
        id(&explorer, "top.txt"),
    );
    explorer.toggle_check(c);
    explorer.toggle_check(top);
    assert_eq!(explorer.gallery_next(c), Some(top));
    assert_eq!(explorer.gallery_previous(top), Some(c));
    assert_eq!(explorer.gallery_next(top), None);
    assert_eq!(explorer.gallery_previous(c), None);
    // `a.md` and `main.rs` are not in the gallery: neighbours by display order.
    assert_eq!(explorer.gallery_position(a), None);
    assert_eq!(explorer.gallery_next(a), Some(top));
    assert_eq!(explorer.gallery_previous(a), Some(c));
    assert_eq!(explorer.gallery_previous(main), Some(c));
    assert_eq!(explorer.gallery_next(NodeId::ROOT), Some(c));
}

mod folders;
mod props;

#[test]
fn folder_navigation_follows_sorted_visible_siblings_and_skips_directories() {
    let mut e = explorer(&[
        "pics/album/nested.png",
        "pics/a.png",
        "pics/b.txt",
        "pics/c.png",
        "other.png",
    ]);
    let (a, c) = (id(&e, "pics/a.png"), id(&e, "pics/c.png"));
    e.set_sort(Sort {
        key: SortKey::Name,
        direction: Direction::Descending,
    });
    let filtered = e.filter_job("", KindFilter::Images).run().unwrap();
    assert!(e.apply_filter(filtered));
    assert_eq!(e.sibling_file(c, true), Some(a));
    assert_eq!(e.sibling_file(a, false), Some(c));
    assert_eq!(e.sibling_file(c, false), None);
    assert_eq!(e.sibling_file(a, true), None);
}

#[test]
fn expand_and_collapse_subtree_affect_only_that_branch_and_respect_filters() {
    let mut e = explorer(&[
        "docs/a.md",
        "src/app/ui/view.rs",
        "src/main.rs",
        "README.md",
    ]);
    let docs = id(&e, "docs");
    let src = id(&e, "src");
    let readme = id(&e, "README.md");

    // Non-directories and root are ignored safely.
    e.expand_subtree(NodeId::ROOT);
    e.expand_subtree(readme);
    assert_eq!(rows(&e), ["docs", "src", "README.md"]);

    // Expanding `src` opens every nested folder under it while leaving `docs` closed.
    e.expand_subtree(src);
    assert_eq!(
        rows(&e),
        [
            "docs",
            "src",
            "src/app",
            "src/app/ui",
            "src/app/ui/view.rs",
            "src/main.rs",
            "README.md"
        ]
    );

    // Open `docs`, then collapse `src`: `docs` stays open and `src`'s nested folders close.
    e.toggle_folder(docs);
    e.collapse_subtree(src);
    assert_eq!(rows(&e), ["docs", "docs/a.md", "src", "README.md"]);
    e.toggle_folder(src);
    assert_eq!(
        rows(&e),
        [
            "docs",
            "docs/a.md",
            "src",
            "src/app",
            "src/main.rs",
            "README.md"
        ]
    );

    // Under an active filter, subtree collapse/expand stays temporary until the filter clears.
    e.set_filter("view", KindFilter::All);
    assert_eq!(
        rows(&e),
        ["src", "src/app", "src/app/ui", "src/app/ui/view.rs"]
    );
    e.collapse_subtree(src);
    assert_eq!(rows(&e), ["src"]);
    e.expand_subtree(src);
    assert_eq!(
        rows(&e),
        ["src", "src/app", "src/app/ui", "src/app/ui/view.rs"]
    );

    e.set_filter("", KindFilter::All);
    assert_eq!(
        rows(&e),
        [
            "docs",
            "docs/a.md",
            "src",
            "src/app",
            "src/main.rs",
            "README.md"
        ]
    );
}

#[test]
fn hidden_paths_hide_subtrees_from_rows_siblings_and_counts_and_restore_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::canonical(dir.path()).unwrap();
    std::fs::create_dir_all(root.join("sub")).unwrap();
    std::fs::write(root.join("a.txt"), "a").unwrap();
    std::fs::write(root.join("b.txt"), "b").unwrap();
    std::fs::write(root.join("c.txt"), "c").unwrap();
    std::fs::write(root.join("sub/nested.txt"), "n").unwrap();

    let tree = Arc::new(crate::scan(&root, crate::ScanOptions::default(), &false.into()).unwrap());
    let mut e = Explorer::new(tree);
    e.expand_all();
    assert_eq!(e.visible_file_count(), 4);
    assert_eq!(e.visible_child_count(NodeId::ROOT), 4);
    assert!(!e.has_hidden());

    let b_path = root.join("b.txt");
    let sub_path = root.join("sub");
    let stamp0 = e.hidden_stamp();
    assert!(e.set_hidden_paths(&[b_path.clone(), sub_path.clone()]));
    assert!(!e.set_hidden_paths(&[b_path.clone(), sub_path.clone()]));
    assert!(e.hidden_stamp() > stamp0);
    assert!(e.has_hidden());
    assert_eq!(rows(&e), ["a.txt", "c.txt"]);
    assert_eq!(e.visible_file_count(), 2);
    assert_eq!(e.visible_child_count(NodeId::ROOT), 2);

    let tree = Arc::clone(e.tree());
    let a_id = tree.find_abs(&root.join("a.txt")).unwrap();
    let c_id = tree.find_abs(&root.join("c.txt")).unwrap();
    let b_id = tree.find_abs(&b_path).unwrap();
    assert!(e.is_hidden(b_id));
    assert!(!e.is_hidden(a_id));
    assert_eq!(e.sibling_file(a_id, true), Some(c_id));
    assert_eq!(e.reveal(b_id), None);

    e.select_all();
    assert_eq!(e.selection().count(), 2);
    assert!(!e.is_selected(b_id));
    assert_eq!(e.check(NodeId::ROOT), Check::On);
    e.clear_selection();

    e.set_filter("txt", KindFilter::All);
    assert_eq!(rows(&e), ["a.txt", "c.txt"]);
    assert_eq!(e.visible_file_count(), 2);

    assert!(e.set_hidden_paths(&[]));
    assert!(!e.has_hidden());
    assert_eq!(e.visible_file_count(), 4);
    assert_eq!(
        rows(&e),
        ["sub", "sub/nested.txt", "a.txt", "b.txt", "c.txt"]
    );
}

#[test]
fn hiding_every_file_of_a_large_folder_looks_through_it_once() {
    let names: Vec<(String, u64)> = (0..60_000).map(|n| (format!("{n}.jpg"), 0)).collect();
    let files: Vec<(&str, u64)> = names.iter().map(|(name, size)| (&**name, *size)).collect();
    let root = std::path::Path::new("/photos");
    let mut e = Explorer::new(Arc::new(Tree::from_paths_at(root, &files).unwrap()));
    let paths: Vec<_> = names.iter().map(|(name, _)| root.join(name)).collect();
    assert!(e.set_hidden_paths(&paths));
    assert_eq!(e.visible_file_count(), 0);
}

#[test]
fn hidden_paths_survive_adding_and_removing_other_top_level_folders() {
    let dir_a = tempfile::tempdir().unwrap();
    let dir_b = tempfile::tempdir().unwrap();
    let root_a = crate::canonical(dir_a.path()).unwrap();
    let root_b = crate::canonical(dir_b.path()).unwrap();
    std::fs::write(root_a.join("keep.txt"), "k").unwrap();
    std::fs::write(root_a.join("deleting.txt"), "d").unwrap();
    std::fs::write(root_b.join("other.txt"), "o").unwrap();

    let tree_a = crate::scan(&root_a, crate::ScanOptions::default(), &false.into()).unwrap();
    let tree_b = crate::scan(&root_b, crate::ScanOptions::default(), &false.into()).unwrap();
    let mut e = Explorer::empty();
    let _ = e.add_folder(&tree_a, 0, None).unwrap();
    let _ = e.add_folder(&tree_b, 1, None).unwrap();
    e.expand_all();

    let deleting = root_a.join("deleting.txt");
    assert!(e.set_hidden_paths(std::slice::from_ref(&deleting)));
    assert_eq!(e.visible_file_count(), 2);

    let tree = Arc::clone(e.tree());
    let top_b = tree.folder_at(&root_b).unwrap();
    let _ = e.remove_folder(top_b, None);
    assert!(e.has_hidden());
    let del_id = e.tree().find_abs(&deleting).unwrap();
    assert!(e.is_hidden(del_id));
    assert_eq!(e.visible_file_count(), 1);
    assert!(e.row_of(del_id).is_none());
}
