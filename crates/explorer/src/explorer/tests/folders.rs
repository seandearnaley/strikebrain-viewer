//! Several folders: adding, rescanning and removing one, and saving each.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::tree::tests::folder_at;
use crate::{
    Check, Direction, Explorer, HeldNode, KindFilter, NodeId, SavedFolder, SavedSelection, Sort,
    SortKey, Tree,
};

/// `path`, which starts at `/`, made absolute here: on drive `C:` on
/// Windows, where a path needs a drive to be absolute. A folder takes in
/// the folders its scan lists only when its own path is absolute, as a real
/// scan's always is.
fn abs(path: &str) -> String {
    if cfg!(windows) {
        format!("C:{path}")
    } else {
        path.to_owned()
    }
}

/// A scan of the folder at `root`, which starts at `/`, listing `paths`.
fn folder(root: &str, paths: &[&str]) -> Arc<Tree> {
    let sized: Vec<(&str, u64)> = paths.iter().map(|&path| (path, 1)).collect();
    Arc::new(folder_at(&abs(root), &sized))
}

fn rows(explorer: &Explorer) -> Vec<String> {
    let tree = explorer.tree();
    explorer.rows().iter().map(|&row| tree.path(row)).collect()
}

fn gallery(explorer: &Explorer) -> Vec<String> {
    let tree = explorer.tree();
    explorer.gallery().map(|file| tree.path(file)).collect()
}

fn at(explorer: &Explorer, path: &str) -> NodeId<'static> {
    explorer
        .tree()
        .find_abs(Path::new(&abs(path)))
        .unwrap_or_else(|| panic!("no node at {path:?}"))
        .detach()
}

fn held(explorer: &Explorer, path: &str) -> HeldNode {
    explorer.tree().hold(at(explorer, path))
}

/// An explorer of `/w/b` and then `/w/a`, both open.
fn two_folders() -> Explorer {
    let mut explorer = Explorer::empty();
    explorer
        .add_folder(&folder("/w/b", &["z.txt", "src/x.rs"]), 0, None)
        .unwrap();
    explorer
        .add_folder(&folder("/w/a", &["readme.md", "docs/guide.md"]), 9, None)
        .unwrap();
    explorer
}

#[test]
fn folders_keep_the_order_they_were_added_in_and_open_when_added() {
    let explorer = Explorer::empty();
    assert_eq!(explorer.rows(), &[] as &[NodeId]);
    assert_eq!(explorer.check(NodeId::ROOT), Check::Off);
    let mut explorer = two_folders();
    assert_eq!(
        rows(&explorer),
        ["b", "b/src", "b/z.txt", "a", "a/docs", "a/readme.md"]
    );
    let b = at(&explorer, "/w/b");
    assert_eq!(explorer.row(0).map(|row| row.depth), Some(1));
    assert!(explorer.is_open(b));
    assert!(explorer.can_open(b));
    assert_eq!(
        explorer.tree().folder_at(Path::new(&abs("/w/a"))),
        Some(at(&explorer, "/w/a"))
    );
    assert_eq!(
        explorer.tree().folder_at(Path::new(&abs("/w/a/docs"))),
        None
    );

    // A sort reorders inside each folder; the folders stay as added.
    explorer.set_sort(Sort {
        key: SortKey::Name,
        direction: Direction::Descending,
    });
    assert_eq!(
        rows(&explorer),
        ["b", "b/src", "b/z.txt", "a", "a/docs", "a/readme.md"]
    );
    explorer.set_sort(Sort {
        key: SortKey::Type,
        direction: Direction::Ascending,
    });
    assert_eq!(rows(&explorer)[0], "b");

    // One added before the first goes first.
    explorer
        .add_folder(&folder("/w/c", &["c.txt"]), 0, None)
        .unwrap();
    assert_eq!(rows(&explorer)[..3], ["c", "c/c.txt", "b"]);

    // Collapse all closes the folders too; reveal opens them again.
    explorer.collapse_all();
    assert_eq!(rows(&explorer), ["c", "b", "a"]);
    let guide = at(&explorer, "/w/a/docs/guide.md");
    assert_eq!(explorer.reveal(guide), Some(4));
}

#[test]
fn a_folder_with_no_match_hides_like_any_other_folder_row() {
    let mut explorer = two_folders();
    explorer.set_filter("x.rs", KindFilter::All);
    assert_eq!(rows(&explorer), ["b", "b/src", "b/src/x.rs"]);
    // A folder whose own name matches shows, as any folder does.
    explorer.set_filter("a", KindFilter::All);
    assert!(rows(&explorer).contains(&"a".to_owned()));
    explorer.set_filter("-b", KindFilter::All);
    assert!(!rows(&explorer).contains(&"b".to_owned()));
}

#[test]
fn removing_a_folder_takes_its_checks_and_moves_the_stage_on() {
    let mut explorer = two_folders();
    let (x, z, guide) = (
        at(&explorer, "/w/b/src/x.rs"),
        at(&explorer, "/w/b/z.txt"),
        at(&explorer, "/w/a/docs/guide.md"),
    );
    for file in [x, z, guide] {
        explorer.toggle_check(file);
    }
    let b = at(&explorer, "/w/b");
    let (map, current) = explorer.remove_folder(b, Some(explorer.tree().hold(z)));
    assert_eq!(rows(&explorer), ["a", "a/docs", "a/readme.md"]);
    assert_eq!(gallery(&explorer), ["a/docs/guide.md"]);
    assert_eq!(map.new_id(x), None);
    assert_eq!(current, Some(held(&explorer, "/w/a/docs/guide.md")));

    let a = at(&explorer, "/w/a");
    let (_, current) = explorer.remove_folder(a, current);
    assert_eq!(current, None);
    assert_eq!(explorer.rows(), &[] as &[NodeId]);
    assert!(explorer.tree().is_joined());
    assert_eq!(explorer.selection().count(), 0);
}

#[test]
fn a_rescan_of_one_folder_carries_its_view_and_leaves_the_others_alone() {
    let mut explorer = two_folders();
    let src = at(&explorer, "/w/b/src");
    explorer.toggle_check(src);
    explorer.toggle_check(at(&explorer, "/w/a/readme.md"));
    explorer.toggle_folder(at(&explorer, "/w/a/docs"));
    let readme = at(&explorer, "/w/a/readme.md");

    let b = at(&explorer, "/w/b");
    let rescan = folder("/w/b", &["z.txt", "src/x.rs", "src/y.rs", "new/n.txt"]);
    let (map, current) = explorer
        .replace_folder(b, &rescan, Some(explorer.tree().hold(readme)))
        .unwrap();
    assert_eq!(map.new_id(b), Some(at(&explorer, "/w/b")));
    assert_eq!(current, Some(held(&explorer, "/w/a/readme.md")));
    // The fully checked folder takes the file added to it.
    assert_eq!(
        gallery(&explorer),
        ["b/src/x.rs", "b/src/y.rs", "a/readme.md"]
    );
    assert_eq!(
        rows(&explorer),
        [
            "b",
            "b/new",
            "b/src",
            "b/z.txt",
            "a",
            "a/docs",
            "a/docs/guide.md",
            "a/readme.md"
        ]
    );

    // A folder that cannot be read keeps its place, as one node.
    let a = at(&explorer, "/w/a");
    let locked = Arc::new(Tree::unreadable(Path::new(&abs("/w/a"))));
    let (_, current) = explorer.replace_folder(a, &locked, current).unwrap();
    assert_eq!(rows(&explorer)[4..], ["a"]);
    // The file on the stage went with it: the checked file before it.
    assert_eq!(current, Some(held(&explorer, "/w/b/src/y.rs")));
    assert!(!explorer.can_open(at(&explorer, "/w/a")));
}

#[test]
fn a_folder_added_around_open_folders_takes_them_in_with_their_view() {
    let mut explorer = Explorer::empty();
    explorer
        .add_folder(&folder("/w/p/inner", &["deep/a.txt", "b.txt"]), 0, None)
        .unwrap();
    explorer
        .add_folder(&folder("/w/q", &["q.txt"]), 1, None)
        .unwrap();
    explorer
        .add_folder(&folder("/w/p/full", &["f.txt"]), 2, None)
        .unwrap();
    explorer.toggle_folder(at(&explorer, "/w/p/inner/deep"));
    explorer.toggle_check(at(&explorer, "/w/p/inner/b.txt"));
    explorer.toggle_check(at(&explorer, "/w/p/full"));
    let b = at(&explorer, "/w/p/inner/b.txt");

    let outer = folder(
        "/w/p",
        &[
            "inner/deep/a.txt",
            "inner/b.txt",
            "full/f.txt",
            "full/g.txt",
            "top.txt",
        ],
    );
    let (map, current) = explorer
        .add_folder(&outer, 3, Some(explorer.tree().hold(b)))
        .unwrap();
    let tree = explorer.tree();
    assert_eq!(
        tree.folders()
            .map(|top| tree.abs_path(top))
            .collect::<Vec<_>>(),
        [PathBuf::from(abs("/w/q")), PathBuf::from(abs("/w/p"))]
    );
    assert_eq!(current, Some(held(&explorer, "/w/p/inner/b.txt")));
    assert_eq!(map.new_id(b), Some(at(&explorer, "/w/p/inner/b.txt")));
    // Checks and open folders came along; a folder that was fully checked
    // takes the file the outer scan found in it.
    assert_eq!(
        gallery(&explorer),
        ["p/full/f.txt", "p/full/g.txt", "p/inner/b.txt"]
    );
    assert!(explorer.is_open(at(&explorer, "/w/p/inner/deep")));
    assert!(explorer.is_open(at(&explorer, "/w/p")));
}

#[test]
fn a_folder_added_around_open_folders_leaves_those_its_scan_does_not_list() {
    let mut explorer = Explorer::empty();
    explorer
        .add_folder(&folder("/w/p/src", &["main.rs"]), 0, None)
        .unwrap();
    // A folder the outer folder's ignore rules hide: its scan lists none of it.
    explorer
        .add_folder(&folder("/w/p/target", &["out.o"]), 1, None)
        .unwrap();
    explorer.toggle_check(at(&explorer, "/w/p/target/out.o"));
    let outer = folder("/w/p", &["src/main.rs", "README.md"]);
    explorer.add_folder(&outer, 2, None).unwrap();
    let tree = explorer.tree();
    assert_eq!(
        tree.folders()
            .map(|top| tree.abs_path(top))
            .collect::<Vec<_>>(),
        [
            PathBuf::from(abs("/w/p/target")),
            PathBuf::from(abs("/w/p"))
        ]
    );
    assert_eq!(gallery(&explorer), ["target/out.o"]);
}

#[test]
fn a_rescan_that_now_lists_an_open_folder_takes_it_in() {
    let mut explorer = Explorer::empty();
    explorer
        .add_folder(&folder("/w/d/sub", &["x.txt"]), 0, None)
        .unwrap();
    explorer.toggle_check(at(&explorer, "/w/d/sub/x.txt"));
    // The outer folder could not be read at first: it takes nothing in.
    explorer
        .add_folder(&Tree::unreadable(Path::new(&abs("/w/d"))), 1, None)
        .unwrap();
    assert_eq!(explorer.tree().folders().len(), 2);
    // Readable now, its rescan lists the other folder: one copy of x.txt.
    let d = at(&explorer, "/w/d");
    let x = held(&explorer, "/w/d/sub/x.txt");
    let readable = folder("/w/d", &["sub/x.txt", "top.txt"]);
    let (map, current) = explorer.replace_folder(d, &readable, Some(x)).unwrap();
    let tree = explorer.tree();
    assert_eq!(
        tree.folders()
            .map(|top| tree.abs_path(top))
            .collect::<Vec<_>>(),
        [PathBuf::from(abs("/w/d"))]
    );
    assert_eq!(rows(&explorer), ["d", "d/sub", "d/sub/x.txt", "d/top.txt"]);
    assert_eq!(gallery(&explorer), ["d/sub/x.txt"]);
    assert_eq!(current, map.get(x));
    assert_eq!(current, Some(held(&explorer, "/w/d/sub/x.txt")));
}

#[test]
fn replacing_a_view_of_one_scan_with_a_joined_tree_maps_its_root_to_its_folder() {
    let one = folder("/w/a", &["x.txt", "y.txt"]);
    let mut explorer = Explorer::new(Arc::clone(&one));
    explorer.select_all();
    let joined = Tree::join(&[
        (&*folder("/w/a", &["x.txt", "y.txt"]), NodeId::ROOT),
        (&*folder("/w/b", &["z.txt", "w.txt", "v.txt"]), NodeId::ROOT),
    ])
    .unwrap();
    let map = explorer.replace_tree(Arc::new(joined));
    assert_eq!(map.new_id(NodeId::ROOT), Some(at(&explorer, "/w/a")));
    assert_eq!(gallery(&explorer), ["a/x.txt", "a/y.txt"]);
}

#[test]
fn a_join_reserves_name_bytes_for_its_parts_only() {
    let mut explorer = Explorer::empty();
    for ix in 0..10 {
        let names: Vec<String> = (0..2000)
            .map(|file| format!("file-{file:05}.txt"))
            .collect();
        let paths: Vec<&str> = names.iter().map(String::as_str).collect();
        explorer
            .add_folder(&folder(&format!("/w/f{ix}"), &paths), ix, None)
            .unwrap();
    }
    let (held, reserved) = explorer.tree().name_bytes();
    assert!(reserved <= held * 2, "{reserved} bytes reserved for {held}");
}

#[test]
fn a_removed_folders_extensions_leave_the_table() {
    let mut explorer = two_folders();
    explorer
        .add_folder(&folder("/w/odd", &["a.zzq"]), 2, None)
        .unwrap();
    assert!(
        explorer
            .tree()
            .extensions()
            .iter()
            .any(|ext| &**ext == "zzq")
    );
    explorer.remove_folder(at(&explorer, "/w/odd"), None);
    assert!(
        !explorer
            .tree()
            .extensions()
            .iter()
            .any(|ext| &**ext == "zzq")
    );
    assert_eq!(
        explorer.tree().extension(at(&explorer, "/w/a/readme.md")),
        "md"
    );
}

#[test]
fn a_folder_that_cannot_be_read_takes_nothing_in() {
    let mut explorer = Explorer::empty();
    explorer
        .add_folder(&folder("/w/p/inner", &["a.txt"]), 0, None)
        .unwrap();
    explorer
        .add_folder(&Tree::unreadable(Path::new(&abs("/w/p"))), 1, None)
        .unwrap();
    assert_eq!(rows(&explorer), ["inner", "inner/a.txt", "p"]);
    // A snapshot names one folder at a time too.
    let p = at(&explorer, "/w/p");
    assert_eq!(
        explorer.snapshot().folder(p),
        SavedFolder {
            path: abs("/w/p").into(),
            ..SavedFolder::default()
        }
    );
}

#[test]
fn a_folder_added_after_select_all_comes_in_unchecked() {
    let mut explorer = two_folders();
    explorer.select_all();
    explorer
        .add_folder(&folder("/w/c", &["c.txt"]), 2, None)
        .unwrap();
    assert_eq!(explorer.check(at(&explorer, "/w/c")), Check::Off);
    assert_eq!(explorer.check(at(&explorer, "/w/a")), Check::On);
    assert_eq!(explorer.check(NodeId::ROOT), Check::Mixed);
}

#[test]
fn the_gallery_runs_through_the_folders_in_the_order_added() {
    let mut explorer = two_folders();
    explorer.select_all();
    assert_eq!(
        gallery(&explorer),
        ["b/src/x.rs", "b/z.txt", "a/docs/guide.md", "a/readme.md"]
    );
    explorer.set_sort(Sort {
        key: SortKey::Name,
        direction: Direction::Descending,
    });
    assert_eq!(
        gallery(&explorer),
        ["b/src/x.rs", "b/z.txt", "a/docs/guide.md", "a/readme.md"]
    );
    let z = at(&explorer, "/w/b/z.txt");
    assert_eq!(
        explorer.gallery_next(z),
        Some(at(&explorer, "/w/a/docs/guide.md"))
    );
}

#[test]
fn each_folder_saves_and_restores_its_own_view() {
    let mut explorer = two_folders();
    explorer.toggle_check(at(&explorer, "/w/b/src"));
    explorer.toggle_check(at(&explorer, "/w/a/readme.md"));
    explorer.toggle_folder(at(&explorer, "/w/a/docs"));
    explorer.toggle_folder(at(&explorer, "/w/b"));
    let saved = explorer.snapshot().folders();
    assert_eq!(
        saved,
        [
            SavedFolder {
                path: abs("/w/b").into(),
                open: vec![],
                selection: SavedSelection {
                    folders: vec!["src".into()],
                    files: vec![],
                },
            },
            SavedFolder {
                path: abs("/w/a").into(),
                open: vec![String::new(), "docs".into()],
                selection: SavedSelection {
                    folders: vec![],
                    files: vec!["readme.md".into()],
                },
            },
        ]
    );

    // Restored folder by folder, as each scan lands.
    let mut restored = two_folders();
    restored.toggle_check(at(&restored, "/w/b/z.txt"));
    assert!(restored.restore_folder(&saved[1]));
    assert_eq!(gallery(&restored), ["b/z.txt", "a/readme.md"]);
    assert!(restored.restore_folder(&saved[0]));
    assert_eq!(gallery(&restored), ["b/src/x.rs", "a/readme.md"]);
    assert_eq!(rows(&restored), rows(&explorer));
    assert!(!restored.restore_folder(&SavedFolder {
        path: abs("/w/gone").into(),
        ..SavedFolder::default()
    }));

    // A whole folder checked saves as its own "".
    restored.toggle_check(at(&restored, "/w/b"));
    let saved = restored.snapshot().folders();
    assert_eq!(saved[0].selection.folders, [""]);
}

#[test]
fn replacing_a_joined_tree_pairs_its_folders_by_place() {
    let mut explorer = two_folders();
    let x = at(&explorer, "/w/b/src/x.rs");
    explorer.toggle_check(x);
    let other = Explorer::new(Arc::new(
        Tree::join(&[
            (&folder("/w/a", &["readme.md"]), NodeId::ROOT),
            (&folder("/w/b", &["src/x.rs"]), NodeId::ROOT),
        ])
        .unwrap(),
    ));
    let map = explorer.replace_tree(Arc::clone(other.tree()));
    assert_eq!(map.new_id(x), Some(at(&explorer, "/w/b/src/x.rs")));
    assert_eq!(gallery(&explorer), ["b/src/x.rs"]);
}

#[test]
fn a_tree_that_is_not_joined_becomes_one_folder_when_another_is_added() {
    let mut explorer = Explorer::new(Arc::new(
        Tree::from_paths(&["docs/a.md", "top.txt"]).unwrap(),
    ));
    let a = explorer.tree().find("docs/a.md").unwrap().detach();
    explorer.toggle_check(a);
    let (map, _) = explorer
        .add_folder(&folder("/w/new", &["n.txt"]), 1, None)
        .unwrap();
    let tree = explorer.tree();
    assert!(tree.is_joined());
    assert_eq!(tree.path(map.new_id(a).unwrap()), "/docs/a.md");
    assert_eq!(rows(&explorer), ["", "new", "new/n.txt"]);
}

#[test]
fn a_size_sort_is_redone_as_each_folder_gets_its_sizes() {
    let mut raw = crate::tree::RawTree::new("late", false).unwrap();
    raw.push(0, "big.txt", crate::Kind::File).unwrap();
    raw.push(0, "small.txt", crate::Kind::File).unwrap();
    let late = Arc::new(raw.build(PathBuf::from(abs("/w/late"))).unwrap());
    let mut explorer = two_folders();
    explorer.add_folder(&late, 2, None).unwrap();
    explorer.set_sort(Sort {
        key: SortKey::Size,
        direction: Direction::Descending,
    });
    assert_eq!(
        rows(&explorer)[6..],
        ["late", "late/big.txt", "late/small.txt"]
    );
    assert!(late.set_sizes(&[0, 10, 1000]));
    explorer.sizes_loaded();
    assert_eq!(
        rows(&explorer)[6..],
        ["late", "late/small.txt", "late/big.txt"]
    );
}

/// A scan of the folder `/r/{name}`, made absolute here, holding a
/// generated path set.
fn generated(name: &str, set: &std::collections::BTreeMap<String, u64>) -> Arc<Tree> {
    let list: Vec<(&str, u64)> = set
        .iter()
        .map(|(path, &size)| (path.as_str(), size))
        .collect();
    Arc::new(folder_at(&abs(&format!("/r/{name}")), &list))
}

proptest::proptest! {
    #[test]
    fn a_folder_change_maps_ids_as_a_lookup_by_place_does(
        sets in proptest::collection::vec(crate::tree::tests::path_sets(), 1..4),
        ops in proptest::collection::vec(
            (0_usize..4, 0_usize..4, crate::tree::tests::path_sets()),
            0..6,
        ),
    ) {
        let mut explorer = Explorer::empty();
        for (ix, set) in sets.iter().enumerate() {
            explorer.add_folder(&generated(&format!("f{ix}"), set), ix, None).unwrap();
        }
        for (step, (op, pick, set)) in ops.iter().enumerate() {
            let old = Arc::clone(explorer.tree());
            let tops: Vec<NodeId> = old.folders().collect();
            let (map, _) = match (op, tops.is_empty()) {
                (0, _) => explorer
                    .add_folder(&generated(&format!("n{step}"), set), pick % (tops.len() + 1), None)
                    .unwrap(),
                (1, false) => explorer.remove_folder(tops[pick % tops.len()], None),
                (2, false) => {
                    // A rescan: the same folder, other contents.
                    let top = tops[pick % tops.len()];
                    let list: Vec<(&str, u64)> =
                        set.iter().map(|(path, &size)| (path.as_str(), size)).collect();
                    let path = old.abs_path(top);
                    let rescan = folder_at(path.to_str().expect("test paths are UTF-8"), &list);
                    explorer.replace_folder(top, &rescan, None).unwrap()
                }
                // A folder around some of the open ones: its scan lists
                // every other one, which it takes in.
                (3, false) => {
                    let mut paths: Vec<(String, u64)> = Vec::new();
                    for (ix, &top) in tops.iter().enumerate() {
                        if ix % 2 == pick % 2 {
                            let name = old.name(top);
                            paths.push((format!("{name}/"), 0));
                            paths.extend(old.subtree(top).skip(1).map(|id| {
                                let id = NodeId::from_index(id);
                                let slash = if old.kind(id).is_folder() { "/" } else { "" };
                                (format!("{name}/{}{slash}", old.path_from(top, id)), 1)
                            }));
                        }
                    }
                    let list: Vec<(&str, u64)> =
                        paths.iter().map(|(path, size)| (path.as_str(), *size)).collect();
                    let outer = Arc::new(folder_at(&abs("/r"), &list));
                    let at = pick % (tops.len() + 1);
                    let (map, current) = explorer.add_folder(&outer, at, None).unwrap();
                    // No folder below /r is left beside it if /r lists it.
                    let tree = explorer.tree();
                    for top in tree.folders() {
                        let path = tree.abs_path(top);
                        proptest::prop_assert!(
                            path == Path::new(&abs("/r")) || outer.find_abs(&path).is_none(),
                            "{}", path.display()
                        );
                    }
                    (map, current)
                }
                _ => continue,
            };
            let expected = crate::remap::IdMap::new(&old, explorer.tree());
            for node in old.ids() {
                proptest::prop_assert_eq!(map.new_id(node), expected.new_id(node), "{}", old.path(node));
            }
        }
    }
}

#[test]
fn a_folder_added_takes_in_a_file_opened_on_its_own_with_its_check() {
    let root = PathBuf::from(abs("/work"));
    let file = Tree::file(&root.join("notes/b.txt"), 3);
    let mut explorer = Explorer::empty();
    explorer.add_folder(&file, 0, None).unwrap();
    let top = explorer.tree().folders().next().unwrap().detach();
    assert!(explorer.tree().is_file(top));
    explorer.toggle_check(top);

    let folder = Tree::from_paths_at(&root, &[("notes/a.txt", 1), ("notes/b.txt", 3)]).unwrap();
    let (map, _) = explorer.add_folder(&folder, 1, None).unwrap();

    // The folder alone is left at the top, holding the file, still checked.
    assert_eq!(explorer.tree().folders().count(), 1);
    let b = explorer.tree().find_abs(&root.join("notes/b.txt")).unwrap();
    assert!(explorer.is_selected(b));
    assert_eq!(map.new_id(top), Some(b));
}

#[test]
fn move_folder_reorders_top_level_folders_and_preserves_checks_and_current() {
    let a_root = PathBuf::from(abs("/alpha"));
    let b_root = PathBuf::from(abs("/beta"));
    let c_root = PathBuf::from(abs("/gamma"));
    let mut explorer = Explorer::empty();
    explorer
        .add_folder(
            &Tree::from_paths_at(&a_root, &[("a.txt", 1)]).unwrap(),
            0,
            None,
        )
        .unwrap();
    explorer
        .add_folder(
            &Tree::from_paths_at(&b_root, &[("b.txt", 1)]).unwrap(),
            1,
            None,
        )
        .unwrap();
    explorer
        .add_folder(
            &Tree::from_paths_at(&c_root, &[("c.txt", 1)]).unwrap(),
            2,
            None,
        )
        .unwrap();

    let tree = Arc::clone(explorer.tree());
    let a_file = tree.find_abs(&a_root.join("a.txt")).unwrap();
    let c_file = tree.find_abs(&c_root.join("c.txt")).unwrap();
    explorer.toggle_check(a_file);
    explorer.toggle_check(c_file);
    let top_c = tree.find_abs(&c_root).unwrap();
    // Moving a non-top-level node or moving to the same index is a no-op.
    assert!(
        explorer
            .move_folder(a_file, 0, Some(explorer.tree().hold(a_file)))
            .is_none()
    );
    assert!(
        explorer
            .move_folder(top_c, 2, Some(explorer.tree().hold(a_file)))
            .is_none()
    );
    assert!(
        explorer
            .move_folder(top_c, 99, Some(explorer.tree().hold(a_file)))
            .is_none()
    );

    // Move gamma to the front (index 0): order becomes gamma, alpha, beta.
    let (map, current) = explorer
        .move_folder(top_c, 0, Some(explorer.tree().hold(a_file)))
        .unwrap();
    let order: Vec<&str> = explorer
        .tree()
        .folders()
        .map(|id| explorer.tree().name(id))
        .collect();
    assert_eq!(order, vec!["gamma", "alpha", "beta"]);
    let new_a = explorer.tree().find_abs(&a_root.join("a.txt")).unwrap();
    let new_c = explorer.tree().find_abs(&c_root.join("c.txt")).unwrap();
    assert_eq!(current, Some(explorer.tree().hold(new_a)));
    assert_eq!(map.new_id(a_file), Some(new_a));
    assert!(explorer.is_selected(new_a));
    assert!(explorer.is_selected(new_c));

    // Moving gamma to slot 0 or slot 1 is a no-op (both keep it at the front).
    let top_c_moved = explorer.tree().find_abs(&c_root).unwrap().detach();
    assert!(explorer.move_folder(top_c_moved, 0, current).is_none());
    assert!(explorer.move_folder(top_c_moved, 1, current).is_none());

    // Move gamma before beta (slot 2): order becomes alpha, gamma, beta.
    let (_, current) = explorer.move_folder(top_c_moved, 2, current).unwrap();
    let order: Vec<&str> = explorer
        .tree()
        .folders()
        .map(|id| explorer.tree().name(id))
        .collect();
    assert_eq!(order, vec!["alpha", "gamma", "beta"]);

    // Move gamma to the end (slot 3): order becomes alpha, beta, gamma.
    let top_c_middle = explorer.tree().find_abs(&c_root).unwrap().detach();
    let (_, current) = explorer.move_folder(top_c_middle, 3, current).unwrap();
    let order: Vec<&str> = explorer
        .tree()
        .folders()
        .map(|id| explorer.tree().name(id))
        .collect();
    assert_eq!(order, vec!["alpha", "beta", "gamma"]);
    let final_a = explorer.tree().find_abs(&a_root.join("a.txt")).unwrap();
    assert_eq!(current, Some(explorer.tree().hold(final_a)));
}
