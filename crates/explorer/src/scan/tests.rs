use std::fs;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use proptest::prelude::*;
use tempfile::TempDir;

use super::{Batch, Folder, Queue, ROOT_KEY, ScanError, ScanOptions, Shared, read_sizes, scan};
use crate::{Kind, NodeId, Tree, TreeError};

/// A temporary folder holding `files` (path, contents); a path ending
/// in `/` is an empty folder.
fn folder(files: &[(&str, &str)]) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (path, contents) in files {
        let full = dir.path().join(path);
        if path.ends_with('/') {
            fs::create_dir_all(&full).unwrap();
        } else {
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(&full, contents).unwrap();
        }
    }
    dir
}

fn scan_default(dir: &Path) -> Tree {
    scan(dir, ScanOptions::default(), &AtomicBool::new(false)).unwrap()
}

fn scan_ignored_too(dir: &Path) -> Tree {
    scan(
        dir,
        ScanOptions { show_ignored: true },
        &AtomicBool::new(false),
    )
    .unwrap()
}

fn paths(tree: &Tree) -> Vec<String> {
    tree.ids().skip(1).map(|id| tree.path(id)).collect()
}

fn id<'t>(tree: &'t Tree, path: &str) -> NodeId<'t> {
    tree.find(path)
        .unwrap_or_else(|| panic!("no node at {path:?}"))
}

#[test]
fn a_scan_reads_names_kinds_and_sizes_in_canonical_order() {
    let dir = folder(&[
        ("b.txt", "12345"),
        ("A/one.md", "1"),
        ("A/two/file10.rs", "1234567890"),
        ("A/two/file2.rs", "12"),
        ("empty/", ""),
    ]);
    let tree = scan_default(dir.path());
    let real = crate::canonical(dir.path()).unwrap();
    assert_eq!(
        paths(&tree),
        [
            "A",
            "A/two",
            "A/two/file2.rs",
            "A/two/file10.rs",
            "A/one.md",
            "empty",
            "b.txt"
        ]
    );
    assert_eq!(tree.root_path(), real);
    assert_eq!(
        tree.name(NodeId::ROOT),
        real.file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(tree.kind(id(&tree, "A/two")), Kind::Dir);
    assert_eq!(tree.kind(id(&tree, "b.txt")), Kind::File);
    assert!(!tree.has_sizes());
    assert_eq!(tree.size(NodeId::ROOT), None);
    read_sizes(&tree, &AtomicBool::new(false)).unwrap();
    assert_eq!(tree.size(id(&tree, "A/two/file10.rs")), Some(10));
    assert_eq!(tree.size(id(&tree, "A")), Some(13));
    assert_eq!(tree.size(NodeId::ROOT), Some(18));
    assert_eq!(
        tree.abs_path(id(&tree, "A/one.md")),
        real.join("A").join("one.md")
    );
}

#[test]
fn a_scan_matches_the_same_listing_built_from_paths() {
    let mut files = Vec::new();
    for d in 0..20 {
        for f in 0..50 {
            files.push((format!("dir{d}/sub{}/f{f}.txt", f % 3), "x".repeat(f)));
        }
    }
    let listing: Vec<(&str, &str)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.as_str()))
        .collect();
    let dir = folder(&listing);
    let scanned = scan_default(dir.path());
    read_sizes(&scanned, &AtomicBool::new(false)).unwrap();
    let sized: Vec<(&str, u64)> = files
        .iter()
        .map(|(p, c)| (p.as_str(), c.len() as u64))
        .collect();
    let expected = Tree::from_paths_with_sizes(&sized).unwrap();
    assert_eq!(paths(&scanned), paths(&expected));
    for node in expected.ids() {
        assert_eq!(scanned.size(node), expected.size(node));
        assert_eq!(scanned.kind(node), expected.kind(node));
    }
}

#[test]
fn a_root_reached_through_dot_dot_is_named_after_the_real_folder() {
    let dir = folder(&[("a/b.txt", "x"), ("c.txt", "x")]);
    let real = crate::canonical(dir.path()).unwrap();
    let tree = scan_default(&dir.path().join("a").join(".."));
    assert_eq!(tree.root_path(), real);
    assert_eq!(
        tree.name(NodeId::ROOT),
        real.file_name().unwrap().to_str().unwrap()
    );
    assert_eq!(paths(&tree), ["a", "a/b.txt", "c.txt"]);
}

#[test]
fn a_relative_root_is_made_absolute() {
    let cwd = crate::canonical(&std::env::current_dir().unwrap()).unwrap();
    let tree = scan(
        Path::new("."),
        ScanOptions::default(),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(tree.root_path(), cwd);
    assert_eq!(
        tree.name(NodeId::ROOT),
        cwd.file_name().unwrap().to_str().unwrap()
    );
}

#[test]
fn a_root_with_a_trailing_separator_scans_the_same() {
    let dir = folder(&[("a/b.txt", "x"), ("c.txt", "x")]);
    let mut with_slash = dir.path().as_os_str().to_owned();
    with_slash.push("/");
    assert_eq!(
        paths(&scan_default(Path::new(&with_slash))),
        ["a", "a/b.txt", "c.txt"]
    );
}

#[test]
fn dotfiles_are_shown() {
    let dir = folder(&[(".hidden-notes", "x"), (".config/settings.toml", "y")]);
    let tree = scan_default(dir.path());
    assert_eq!(
        paths(&tree),
        [".config", ".config/settings.toml", ".hidden-notes"]
    );
}

#[test]
fn git_and_ds_store_are_always_skipped() {
    let dir = folder(&[
        (".git/HEAD", "ref"),
        (".DS_Store", "x"),
        ("sub/.DS_Store", "x"),
        ("sub/keep.txt", "k"),
    ]);
    assert_eq!(paths(&scan_default(dir.path())), ["sub", "sub/keep.txt"]);
    assert_eq!(
        paths(&scan_ignored_too(dir.path())),
        ["sub", "sub/keep.txt"]
    );
}

#[test]
fn gitignore_rules_hide_entries_unless_ignored_entries_are_shown() {
    let dir = folder(&[
        (".gitignore", "*.log\nbuild/\n"),
        ("app.log", "x"),
        ("build/out.bin", "x"),
        ("keep.txt", "x"),
        ("nested/.gitignore", "local.tmp\n"),
        ("nested/local.tmp", "x"),
        ("local.tmp", "x"),
    ]);
    assert_eq!(
        paths(&scan_default(dir.path())),
        [
            "nested",
            "nested/.gitignore",
            ".gitignore",
            "keep.txt",
            "local.tmp"
        ]
    );
    assert_eq!(
        paths(&scan_ignored_too(dir.path())),
        [
            "build",
            "build/out.bin",
            "nested",
            "nested/.gitignore",
            "nested/local.tmp",
            ".gitignore",
            "app.log",
            "keep.txt",
            "local.tmp"
        ]
    );
}

#[test]
fn ignore_files_above_a_folder_outside_git_do_not_apply() {
    let dir = folder(&[
        ("outer/.gitignore", "*\n"),
        ("outer/.ignore", "*.md\n"),
        ("outer/inner/notes.md", "x"),
        ("outer/inner/src/main.rs", "x"),
    ]);
    let inner = dir.path().join("outer/inner");
    assert_eq!(
        paths(&scan_default(&inner)),
        ["src", "src/main.rs", "notes.md"]
    );
}

#[test]
fn ignore_files_above_a_repository_do_not_apply() {
    let dir = folder(&[
        ("outer/.gitignore", "*\n"),
        ("outer/inner/.git/HEAD", "ref"),
        ("outer/inner/.gitignore", "*.log\n"),
        ("outer/inner/notes.md", "x"),
        ("outer/inner/debug.log", "x"),
        ("outer/inner/src/main.rs", "x"),
    ]);
    let inner = dir.path().join("outer/inner");
    assert_eq!(
        paths(&scan_default(&inner)),
        ["src", "src/main.rs", ".gitignore", "notes.md"]
    );
}

#[test]
fn ignore_files_above_a_folder_inside_the_same_repository_apply() {
    let dir = folder(&[
        ("repo/.git/HEAD", "ref"),
        ("repo/.gitignore", "*.log\n/sub/build/\n"),
        ("repo/sub/a.log", "x"),
        ("repo/sub/b.txt", "x"),
        ("repo/sub/build/out.txt", "x"),
        ("repo/sub/deeper/c.log", "x"),
    ]);
    let sub = dir.path().join("repo/sub");
    assert_eq!(paths(&scan_default(&sub)), ["deeper", "b.txt"]);
    assert_eq!(
        paths(&scan_ignored_too(&sub)),
        [
            "build",
            "build/out.txt",
            "deeper",
            "deeper/c.log",
            "a.log",
            "b.txt"
        ]
    );
}

#[test]
fn rules_above_a_nested_repository_stop_at_it() {
    let dir = folder(&[
        (".git/modules/module/info/exclude", "own.txt"),
        (".gitignore", "*.log"),
        ("plain/a.log", ""),
        ("git/.git/", ""),
        ("git/a.log", ""),
        ("jj/.jj/", ""),
        ("jj/a.log", ""),
        ("module/.git", "gitdir: ../.git/modules/module"),
        ("module/a.log", ""),
        ("module/own.txt", ""),
    ]);
    let tree = scan_default(dir.path());
    for (path, listed) in [
        ("plain/a.log", false),
        ("git/a.log", true),
        ("jj/a.log", true),
        ("module/a.log", true),
        ("module/own.txt", false),
    ] {
        assert_eq!(tree.find(path).is_some(), listed, "{path}");
    }
}

#[test]
fn dot_ignore_rules_hide_entries() {
    let dir = folder(&[
        (".ignore", "secret.txt\n"),
        ("secret.txt", "x"),
        ("public.txt", "x"),
    ]);
    assert_eq!(paths(&scan_default(dir.path())), [".ignore", "public.txt"]);
    assert_eq!(
        paths(&scan_ignored_too(dir.path())),
        [".ignore", "public.txt", "secret.txt"]
    );
}

#[test]
fn a_missing_root_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = scan(
        &dir.path().join("absent"),
        ScanOptions::default(),
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(
        matches!(&err, ScanError::Root(e) if e.kind() == io::ErrorKind::NotFound),
        "{err:?}"
    );
}

#[test]
fn a_file_scans_as_one_node_with_its_size() {
    let dir = folder(&[("photo.png", "12345")]);
    let path = dir.path().join("photo.png");

    let tree = scan(&path, ScanOptions::default(), &AtomicBool::new(false)).unwrap();
    assert_eq!(tree.node_count(), 1);
    assert!(tree.is_file(NodeId::ROOT));
    assert_eq!(tree.name(NodeId::ROOT), "photo.png");
    assert_eq!(tree.size(NodeId::ROOT), Some(5));
    assert!(tree.has_sizes());
    assert_eq!(tree.root_path(), crate::canonical(&path).unwrap());
}

#[test]
fn a_cancelled_scan_returns_no_tree() {
    let dir = folder(&[("a/b.txt", "x")]);
    let err = scan(dir.path(), ScanOptions::default(), &AtomicBool::new(true)).unwrap_err();
    assert!(matches!(err, ScanError::Cancelled), "{err:?}");
}

#[test]
fn a_scan_thread_stops_once_cancelled() {
    let dir = folder(&[("a/b.txt", ""), ("c.txt", "")]);
    let cancel = AtomicBool::new(false);
    let shared = Shared {
        cancel: &cancel,
        progress: None,
        next_key: AtomicUsize::new(1),
        queue: Mutex::new(Queue {
            folders: Vec::new(),
            active: 1,
        }),
        wake: Condvar::new(),
    };
    let top = || Folder {
        key: ROOT_KEY,
        path: dir.path().to_path_buf(),
        rules: None,
    };
    let (mut batch, mut found) = (Batch::default(), Vec::new());
    shared.list(top(), &mut batch, &mut found).unwrap();
    assert_eq!((batch.len(), found.len()), (2, 1));
    cancel.store(true, Ordering::Relaxed);
    shared.list(top(), &mut batch, &mut found).unwrap();
    assert_eq!((batch.len(), found.len()), (2, 1));
    assert!(shared.next_folder(&mut found).is_none());
}

#[test]
fn errors_explain_themselves() {
    let root = ScanError::Root(io::Error::new(io::ErrorKind::PermissionDenied, "denied"));
    assert_eq!(root.to_string(), "denied");
    assert!(std::error::Error::source(&root).is_some());
    assert_eq!(ScanError::Cancelled.to_string(), "the scan was cancelled");
    assert!(std::error::Error::source(&ScanError::Cancelled).is_none());
    let tree = ScanError::from(TreeError::TooDeep);
    assert_eq!(tree.to_string(), TreeError::TooDeep.to_string());
    assert!(std::error::Error::source(&tree).is_some());
}

#[cfg(unix)]
mod unix {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::os::unix::net::UnixListener;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::AtomicBool;

    use super::{folder, id, paths, scan_default};
    use crate::scan::{DirectoryOutline, ScanError, ScanOptions, changes_matter, read_sizes, scan};
    use crate::{Kind, NodeId, Tree};

    /// Removes all permissions from a folder and restores them on drop,
    /// so the temporary folder can be deleted even if the test fails.
    struct Locked(PathBuf);

    impl Locked {
        /// `None` when the lock does not stop reads, as for root.
        fn new(path: &Path) -> Option<Self> {
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            let locked = Self(path.to_path_buf());
            fs::read_dir(path).is_err().then_some(locked)
        }
    }

    impl Drop for Locked {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn a_symlink_is_a_leaf_and_counts_as_a_file() {
        let dir = folder(&[("real/inside.txt", "x"), ("target.txt", "hello")]);
        symlink(dir.path().join("real"), dir.path().join("link-dir")).unwrap();
        symlink(dir.path().join("target.txt"), dir.path().join("link-file")).unwrap();
        symlink(dir.path().join("nowhere"), dir.path().join("dangling")).unwrap();
        let tree = scan_default(dir.path());
        assert_eq!(
            paths(&tree),
            [
                "real",
                "real/inside.txt",
                "dangling",
                "link-dir",
                "link-file",
                "target.txt"
            ]
        );
        for link in ["link-dir", "link-file", "dangling"] {
            let node = id(&tree, link);
            assert_eq!(tree.kind(node), Kind::Symlink, "{link}");
            assert!(tree.is_file(node), "{link}");
            assert_eq!(tree.subtree(node), node.index()..node.index() + 1);
        }
    }

    #[test]
    fn an_unreadable_folder_becomes_an_unreadable_leaf() {
        let dir = folder(&[("locked/secret.txt", "x"), ("open.txt", "x")]);
        let Some(_lock) = Locked::new(&dir.path().join("locked")) else {
            return;
        };
        let tree = scan_default(dir.path());
        assert_eq!(paths(&tree), ["locked", "open.txt"]);
        let locked = id(&tree, "locked");
        assert_eq!(tree.kind(locked), Kind::Unreadable);
        assert!(tree.kind(locked).is_folder());
        read_sizes(&tree, &AtomicBool::new(false)).unwrap();
        assert_eq!(tree.size(locked), Some(0));
    }

    #[test]
    fn an_unreadable_root_is_an_error() {
        let dir = folder(&[("inner/x.txt", "x")]);
        let root = dir.path().join("inner");
        let Some(_lock) = Locked::new(&root) else {
            return;
        };
        let err = scan(&root, ScanOptions::default(), &AtomicBool::new(false)).unwrap_err();
        assert!(
            matches!(&err, ScanError::Root(e) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "{err:?}"
        );
        let cancel = AtomicBool::new(false);
        let err = crate::scan_storage(&root, &cancel, None).unwrap_err();
        assert!(matches!(err, ScanError::Root(_)), "{err:?}");
        assert!(!cancel.into_inner(), "the flag is the caller's to set");
    }

    #[test]
    fn a_symlinked_root_is_scanned_as_its_target() {
        let dir = folder(&[("real/a.txt", "x")]);
        let link = dir.path().join("link");
        symlink(dir.path().join("real"), &link).unwrap();
        let tree = scan_default(&link);
        assert_eq!(paths(&tree), ["a.txt"]);
        assert_eq!(tree.name(NodeId::ROOT), "real");
    }

    #[test]
    fn a_fifo_root_is_an_error() {
        let dir = folder(&[]);
        let pipe = dir.path().join("pipe");
        let made = Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .is_ok_and(|status| status.success());
        if !made {
            return;
        }
        let err = scan(&pipe, ScanOptions::default(), &AtomicBool::new(false)).unwrap_err();
        assert!(
            matches!(&err, ScanError::Root(e) if e.kind() == std::io::ErrorKind::NotADirectory),
            "{err:?}"
        );
    }

    #[test]
    fn fifos_and_sockets_are_left_out() {
        let dir = folder(&[("keep.txt", "x"), ("sub/also.txt", "x")]);
        let _socket = UnixListener::bind(dir.path().join("socket")).unwrap();
        // `mkfifo` may be missing; the socket still tests the rule.
        let fifo = Command::new("mkfifo")
            .arg(dir.path().join("sub/pipe"))
            .status()
            .is_ok_and(|status| status.success());
        assert_eq!(
            fs::symlink_metadata(dir.path().join("sub/pipe")).is_ok(),
            fifo
        );
        let tree = scan_default(dir.path());
        assert_eq!(paths(&tree), ["sub", "sub/also.txt", "keep.txt"]);
        read_sizes(&tree, &AtomicBool::new(false)).unwrap();
        assert_eq!(tree.size(NodeId::ROOT), Some(2));
    }

    /// Runs `check` on a repository where one rule file, at the root and in
    /// `sub`, is a pipe, then a link to a device that never ends.
    fn with_endless_rules(check: impl Fn(&Path)) {
        let pipe = |path: &Path| {
            let made = Command::new("mkfifo").arg(path).status().unwrap();
            assert!(made.success());
        };
        let device = |path: &Path| symlink("/dev/zero", path).unwrap();
        for trap in [&pipe as &dyn Fn(&Path), &device] {
            for rules in [".gitignore", ".ignore", ".git/info/exclude"] {
                let dir = folder(&[
                    ("a.txt", ""),
                    ("sub/b.txt", ""),
                    (".git/info/", ""),
                    ("sub/.git/info/", ""),
                ]);
                let root = crate::canonical(dir.path()).unwrap();
                trap(&root.join(rules));
                trap(&root.join("sub").join(rules));
                check(&root);
            }
        }
    }

    fn lists_both(tree: &Tree) {
        assert!(tree.find("a.txt").is_some());
        assert!(tree.find("sub/b.txt").is_some());
    }

    #[test]
    fn a_scan_never_reads_endless_ignore_files() {
        with_endless_rules(|root| {
            lists_both(&scan_default(root));
            lists_both(&scan_default(&root.join("sub/..")));
            assert!(scan_default(&root.join("sub")).find("b.txt").is_some());
        });
    }

    #[test]
    fn an_outline_never_reads_endless_ignore_files() {
        with_endless_rules(|root| {
            let (options, cancel) = (ScanOptions::default(), AtomicBool::new(false));
            let (mut outline, _) = DirectoryOutline::open(root, options, None, &cancel).unwrap();
            lists_both(&outline.read(&root.join("sub"), &cancel).unwrap().unwrap());
        });
    }

    #[test]
    fn a_change_check_never_reads_endless_ignore_files() {
        with_endless_rules(|root| {
            let options = ScanOptions::default();
            let everything = ScanOptions { show_ignored: true };
            let tree = scan(root, everything, &AtomicBool::new(false)).unwrap();
            let new = root.join("sub/new.txt");
            fs::write(&new, "").unwrap();
            assert!(changes_matter(&tree, NodeId::ROOT, options, &[new]));
        });
    }

    #[test]
    fn a_storage_scan_never_reads_endless_ignore_files() {
        with_endless_rules(|root| {
            let report = crate::scan_storage(root, &AtomicBool::new(false), None).unwrap();
            let node = report.node(report.node_for_abs(&root.join("sub/b.txt")).unwrap());
            assert_eq!(node.flags.bucket(), crate::HiddenBucket::Visible);
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn an_smb_listing_never_reads_endless_ignore_files() {
        use crate::scan::{CacheMode, smb};
        with_endless_rules(|root| {
            let cache = tempfile::tempdir().unwrap();
            let (options, cancel) = (ScanOptions::default(), AtomicBool::new(false));
            let manifest = cache.path().join("index");
            let indexed = smb::indexed(root, options, &cancel, None, &manifest, CacheMode::Rebuild);
            lists_both(&indexed.unwrap().0);
        });
    }

    #[test]
    fn an_ignore_file_over_a_mebibyte_has_no_rules() {
        let (limit, rule) = (1024 * 1024, "hide.txt\n");
        let padded = |len: usize| format!("{rule}{}", "#".repeat(len - rule.len()));
        for (rules, hidden) in [(padded(limit), true), (padded(limit + 1), false)] {
            let dir = folder(&[("hide.txt", ""), (".gitignore", &rules)]);
            assert_eq!(scan_default(dir.path()).find("hide.txt").is_none(), hidden);
        }
    }

    #[test]
    fn a_link_to_a_regular_ignore_file_applies() {
        let rules = folder(&[("rules", "hide.txt\n"), ("git/info/exclude", "gone.txt\n")]);
        for name in [".gitignore", ".ignore"] {
            let dir = folder(&[("hide.txt", ""), ("gone.txt", ""), ("sub/hide.txt", "")]);
            symlink(rules.path().join("rules"), dir.path().join(name)).unwrap();
            symlink(rules.path().join("git"), dir.path().join(".git")).unwrap();
            assert_eq!(paths(&scan_default(dir.path())), ["sub", name]);
        }
    }
}

#[test]
fn an_outline_reads_only_requested_directories_with_the_full_scans_rules() {
    let dir = folder(&[
        (".gitignore", "*.tmp"),
        ("a/hidden.tmp", ""),
        ("a/b/x.txt", ""),
        ("root.txt", ""),
    ]);
    let root = crate::canonical(dir.path()).unwrap();
    let cancel = AtomicBool::new(false);
    let (mut outline, first) =
        super::DirectoryOutline::open(&root, ScanOptions::default(), None, &cancel).unwrap();
    assert_eq!(paths(&first), ["a", ".gitignore", "root.txt"]);
    // Changing an unvisited directory before expanding it proves the read is on demand.
    fs::write(root.join("a/new.txt"), "").unwrap();
    let expanded = outline.read(&root.join("a"), &cancel).unwrap().unwrap();
    assert_eq!(
        paths(&expanded),
        ["a", "a/b", "a/new.txt", ".gitignore", "root.txt"]
    );
    assert!(outline.read(&root.join("a"), &cancel).unwrap().is_none());
    let last = outline.read(&root.join("a/b"), &cancel).unwrap().unwrap();
    assert_eq!(paths(&last), paths(&scan_default(&root)));
}

#[test]
fn restoring_an_outline_reads_the_saved_branches_and_retains_explicit_file_checks() {
    let dir = folder(&[
        ("a/b/read.txt", ""),
        ("c/chosen.txt", ""),
        ("other/skipped.txt", ""),
    ]);
    let root = crate::canonical(dir.path()).unwrap();
    let saved = crate::SavedFolder {
        path: root.clone(),
        open: vec![String::new(), "a/b".into()],
        selection: crate::SavedSelection {
            folders: vec![],
            files: vec!["c/chosen.txt".into()],
        },
    };
    let (_, tree) = super::DirectoryOutline::open(
        &root,
        ScanOptions::default(),
        Some(&saved),
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(tree.find("a/b/read.txt").is_some());
    assert!(tree.find("c/chosen.txt").is_some());
    assert!(tree.find("other/skipped.txt").is_none());
}

#[test]
fn outline_cancellation_and_missing_directories_do_not_publish_a_complete_tree() {
    let dir = folder(&[("gone/", "")]);
    let root = crate::canonical(dir.path()).unwrap();
    let cancel = AtomicBool::new(false);
    let (mut outline, _) =
        super::DirectoryOutline::open(&root, ScanOptions::default(), None, &cancel).unwrap();
    let gone = root.join("gone");
    fs::remove_dir(&gone).unwrap();
    let tree = outline.read(&gone, &cancel).unwrap().unwrap();
    assert_eq!(tree.kind(id(&tree, "gone")), Kind::Unreadable);
    assert!(matches!(
        super::DirectoryOutline::open(&gone, ScanOptions::default(), None, &cancel),
        Err(ScanError::Root(_))
    ));
    cancel.store(true, Ordering::Relaxed);
    assert!(matches!(
        super::DirectoryOutline::open(&root, ScanOptions::default(), None, &cancel),
        Err(ScanError::Cancelled)
    ));
}

#[test]
fn walker_progress_counts_each_listed_entry_once() {
    let dir = folder(&[("nested/", ""), (".gitignore", "*.tmp"), ("skip.tmp", "")]);
    for n in 0..1100 {
        fs::write(dir.path().join("nested").join(n.to_string()), "").unwrap();
    }
    let count = AtomicUsize::new(0);
    let tree = super::scan_observed(
        dir.path(),
        ScanOptions::default(),
        &AtomicBool::new(false),
        Some(&count),
    )
    .unwrap();
    assert_eq!(count.load(Ordering::Relaxed), tree.node_count() - 1);
}

#[cfg(target_os = "macos")]
#[test]
fn reopening_reuses_only_unchanged_directory_listings_and_reads_rules_and_sizes_live() {
    let dir = folder(&[
        ("a/deep/old", "x"),
        ("b/keep", "a"),
        ("b/hide", "h"),
        (".ignore", "hide\n"),
    ]);
    let cache = tempfile::tempdir().unwrap();
    let manifest = cache.path().join("index");
    let root = crate::canonical(dir.path()).unwrap();
    let cancel = AtomicBool::new(false);
    let reopen = || {
        super::smb::indexed(
            &root,
            ScanOptions::default(),
            &cancel,
            None,
            &manifest,
            super::CacheMode::Validate,
        )
        .unwrap()
    };
    let (first, read) = reopen();
    assert_eq!(read, 4);
    assert_eq!(paths(&first), paths(&scan_default(&root)));
    assert_eq!(reopen().1, 0);
    fs::rename(root.join("a/deep/old"), root.join("a/deep/new")).unwrap();
    fs::write(root.join(".ignore"), "keep\n").unwrap();
    fs::write(root.join("b/hide"), "updated").unwrap();
    let (next, read) = reopen();
    assert_eq!(read, 1);
    assert_eq!(paths(&next), paths(&scan_default(&root)));
    read_sizes(&next, &cancel).unwrap();
    assert_eq!(next.size(id(&next, "b/hide")), Some(7));
}

#[cfg(target_os = "macos")]
#[test]
fn damaged_cache_is_rebuilt_and_cancelled_scans_do_not_replace_it() {
    use super::{CacheMode, smb::indexed};
    let dir = folder(&[("a/b", "b")]);
    let root = crate::canonical(dir.path()).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let file = cache.path().join("cache");
    fs::write(&file, b"incomplete").unwrap();
    let scan = |mode, stop| {
        indexed(
            &root,
            ScanOptions::default(),
            &AtomicBool::new(stop),
            None,
            &file,
            mode,
        )
    };
    assert_eq!(scan(CacheMode::Validate, false).unwrap().1, 2);
    let before = fs::read(&file).unwrap();
    assert!(matches!(
        scan(CacheMode::Rebuild, true),
        Err(ScanError::Cancelled)
    ));
    assert_eq!(fs::read(&file).unwrap(), before);
    assert_eq!(scan(CacheMode::Validate, false).unwrap().1, 0);
    assert_eq!(scan(CacheMode::Rebuild, false).unwrap().1, 2);
}

#[cfg(target_os = "macos")]
#[test]
fn reopening_after_directory_replacement_treats_links_as_leaves_and_prunes_deleted_folders() {
    use super::{CacheMode, smb::indexed};
    use std::os::unix::fs::symlink;
    let dir = folder(&[("a/b/old", "x"), ("delete/gone", "y")]);
    let outside = folder(&[("external", "z")]);
    let root = crate::canonical(dir.path()).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let file = cache.path().join("cache");
    let reopen = || {
        indexed(
            &root,
            ScanOptions::default(),
            &AtomicBool::new(false),
            None,
            &file,
            CacheMode::Validate,
        )
        .unwrap()
    };
    assert_eq!(reopen().1, 4);
    fs::remove_dir_all(root.join("a/b")).unwrap();
    symlink(outside.path(), root.join("a/b")).unwrap();
    fs::remove_dir_all(root.join("delete")).unwrap();
    fs::create_dir(root.join("new")).unwrap();
    fs::write(root.join("new/file"), "z").unwrap();
    let (tree, reads) = reopen();
    assert_eq!(reads, 3);
    assert_eq!(tree.kind(id(&tree, "a/b")), Kind::Symlink);
    assert_eq!(paths(&tree), paths(&scan_default(&root)));
    assert_eq!(reopen().1, 0);
}

#[cfg(target_os = "macos")]
#[test]
fn reopen_displays_previous_sizes_until_offline_edits_are_verified() {
    use std::os::unix::fs::MetadataExt as _;

    let dir = folder(&[("images/a", "abc"), ("images/b", "12345")]);
    let root = crate::canonical(dir.path()).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let reopen = || {
        super::smb::indexed(
            &root,
            ScanOptions::default(),
            &cancel,
            None,
            &cache.path().join("index"),
            super::CacheMode::Validate,
        )
        .unwrap()
        .0
    };
    let first = reopen();
    read_sizes(&first, &cancel).unwrap();
    fs::write(root.join("images/a"), "abcdef").unwrap();
    drop(first);
    let next = reopen();
    assert!(!next.has_sizes());
    assert_eq!(next.display_size(id(&next, "images/a")), Some(3));
    let joined = Tree::join(&[(&next, NodeId::ROOT)]).unwrap();
    assert_eq!(joined.display_size(NodeId::ROOT), Some(8));
    read_sizes(&next, &cancel).unwrap();
    assert_eq!(joined.display_size(NodeId::ROOT), Some(11));
    assert_eq!(next.size(id(&next, "images/a")), Some(6));
    let snapshot = cache.path().join("index.sizes-v1");
    let written = fs::metadata(&snapshot).unwrap();
    let unchanged = reopen();
    read_sizes(&unchanged, &cancel).unwrap();
    assert_eq!(written.ino(), fs::metadata(&snapshot).unwrap().ino());
    fs::rename(root.join("images/b"), root.join("images/c")).unwrap();
    let changed = reopen();
    assert_eq!(changed.display_size(id(&changed, "images/a")), Some(6));
    assert_eq!(changed.display_size(id(&changed, "images/c")), None);
    assert_eq!(changed.display_size(NodeId::ROOT), None);
}

#[cfg(target_os = "macos")]
#[test]
fn removing_a_folders_smb_cache_leaves_neither_its_listing_nor_its_sizes() {
    let dir = folder(&[("private/name.txt", "abc")]);
    let root = crate::canonical(dir.path()).unwrap();
    let cache = tempfile::tempdir().unwrap();
    let cancel = AtomicBool::new(false);
    let (tree, _) = super::smb::indexed(
        &root,
        ScanOptions::default(),
        &cancel,
        None,
        &cache.path().join(super::smb::manifest_name(&root)),
        super::CacheMode::Validate,
    )
    .unwrap();
    read_sizes(&tree, &cancel).unwrap();
    let cached = || fs::read_dir(cache.path()).unwrap().count();
    assert_eq!(cached(), 2);
    super::remove_smb_cache(cache.path(), &root);
    assert_eq!(cached(), 0);
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn unix_non_utf8_and_replacement_char_files_scan_size_and_watch_without_collision() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let dir = tempfile::tempdir().unwrap();
    let root = crate::canonical(dir.path()).unwrap();
    let bad = root.join(OsStr::from_bytes(b"note-\xff.txt"));
    let literal = root.join("note-\u{FFFD}.txt");
    fs::write(&bad, b"raw-byte").unwrap();
    fs::write(&literal, b"literal-replacement").unwrap();

    let cancel = AtomicBool::new(false);
    let tree = scan(&root, ScanOptions::default(), &cancel).unwrap();
    read_sizes(&tree, &cancel).unwrap();

    let bad_id = tree.find_abs(&bad).unwrap();
    let lit_id = tree.find_abs(&literal).unwrap();
    assert_ne!(bad_id, lit_id);
    assert_eq!(tree.name(bad_id), tree.name(lit_id));
    assert_eq!(tree.abs_path(bad_id), bad);
    assert_eq!(tree.abs_path(lit_id), literal);
    assert_eq!(tree.size(bad_id), Some(8));
    assert_eq!(tree.size(lit_id), Some(19));
    assert_eq!(fs::read(tree.abs_path(bad_id)).unwrap(), b"raw-byte");
    assert_eq!(
        fs::read(tree.abs_path(lit_id)).unwrap(),
        b"literal-replacement"
    );

    let (_, outline_tree) =
        super::DirectoryOutline::open(&root, ScanOptions::default(), None, &cancel).unwrap();
    assert_ne!(
        outline_tree.find_abs(&bad).unwrap(),
        outline_tree.find_abs(&literal).unwrap()
    );

    assert!(super::changes_matter(
        &tree,
        NodeId::ROOT,
        ScanOptions::default(),
        &[bad],
    ));
}

const RULE_FOLDERS: [&str; 6] = ["", "x", "x/y", "x/y/z", "w", "w/x"];
const RULE_LINES: [&str; 14] = [
    "*.log",
    "!a.log",
    "/b.txt",
    "x/",
    "x/b.txt",
    "**/c.tmp",
    "!x/",
    "*",
    "!*.txt",
    "y",
    "/x/y/",
    "y/z/a.log",
    "# b.txt",
    "\\#c.tmp",
];

#[derive(Clone, Copy, Debug)]
enum Repository {
    None,
    Git,
    Jj,
    Worktree,
}

/// A folder's repository mark, then the rules of its `.gitignore`, its
/// `.ignore` and its repository's `info/exclude`, as places in `RULE_LINES`.
type FolderRules = (Repository, [Vec<usize>; 3]);

fn folder_rules() -> impl Strategy<Value = FolderRules> {
    let repository = prop_oneof![
        6 => Just(Repository::None),
        2 => Just(Repository::Git),
        1 => Just(Repository::Jj),
        1 => Just(Repository::Worktree),
    ];
    let lines = || prop::collection::vec(0..RULE_LINES.len(), 0..3);
    (repository, [lines(), lines(), lines()])
}

fn write_rules(top: &Path, git_dirs: &Path, rules: &[FolderRules]) {
    for (ix, (repository, [gitignore, dot_ignore, exclude])) in rules.iter().enumerate() {
        let dir = top.join(RULE_FOLDERS[ix]);
        fs::create_dir_all(&dir).unwrap();
        for file in ["a.log", "b.txt", "c.tmp"] {
            fs::write(dir.join(file), "").unwrap();
        }
        let write = |path: &Path, lines: &[usize]| {
            if !lines.is_empty() {
                let lines: Vec<&str> = lines.iter().map(|&line| RULE_LINES[line]).collect();
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, lines.join("\n")).unwrap();
            }
        };
        write(&dir.join(".gitignore"), gitignore);
        write(&dir.join(".ignore"), dot_ignore);
        match repository {
            Repository::None => {}
            Repository::Git => {
                fs::create_dir_all(dir.join(".git")).unwrap();
                write(&dir.join(".git/info/exclude"), exclude);
            }
            Repository::Jj => fs::create_dir_all(dir.join(".jj")).unwrap(),
            Repository::Worktree => {
                let common = git_dirs.join(ix.to_string());
                let own = common.join("worktrees/linked");
                fs::create_dir_all(&own).unwrap();
                fs::write(own.join("commondir"), "../..\n").unwrap();
                fs::write(dir.join(".git"), format!("gitdir: {}\n", own.display())).unwrap();
                write(&common.join("info/exclude"), exclude);
            }
        }
    }
}

/// What the `ignore` crate's own walker lists: the reference for the rules.
fn listed_by_ignore(root: &Path) -> Vec<String> {
    let mut walk = ignore::WalkBuilder::new(root);
    walk.hidden(false)
        .filter_entry(|entry| entry.file_name() != ".git");
    if !super::rules::inside_git_work_tree(root) {
        walk.parents(false).require_git(false);
    }
    let mut listed: Vec<String> = walk
        .build()
        .map(|entry| entry.unwrap().into_path())
        .filter(|path| path != root)
        .map(|path| slashed(path.strip_prefix(root).unwrap()))
        .collect();
    listed.sort();
    listed
}

fn slashed(path: &Path) -> String {
    let parts: Vec<_> = path.iter().map(|part| part.to_string_lossy()).collect();
    parts.join("/")
}

fn sorted(tree: &Tree) -> Vec<String> {
    let mut listed = paths(tree);
    listed.sort();
    listed
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn every_listing_follows_the_rules_the_ignore_crate_does(
        rules in prop::collection::vec(folder_rules(), RULE_FOLDERS.len()),
        root in prop::sample::select(RULE_FOLDERS.to_vec()),
    ) {
        let (top, git_dirs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        write_rules(top.path(), git_dirs.path(), &rules);
        let root = crate::canonical(&top.path().join(root)).unwrap();
        let expected = listed_by_ignore(&root);
        prop_assert_eq!(sorted(&scan_default(&root)), expected.clone());

        let everything = paths(&scan_ignored_too(&root));
        let (options, cancel) = (ScanOptions::default(), AtomicBool::new(false));
        let saved = crate::SavedFolder {
            path: root.clone(),
            open: everything.clone(),
            selection: crate::SavedSelection::default(),
        };
        let (_, outline) =
            super::DirectoryOutline::open(&root, options, Some(&saved), &cancel).unwrap();
        prop_assert_eq!(sorted(&outline), expected.clone());

        #[cfg(target_os = "macos")]
        {
            let manifest = git_dirs.path().join("index");
            let mode = super::CacheMode::Rebuild;
            let indexed = super::smb::indexed(&root, options, &cancel, None, &manifest, mode);
            prop_assert_eq!(sorted(&indexed.unwrap().0), expected.clone());
        }

        let report = crate::scan_storage(&root, &cancel, None).unwrap();
        for path in everything {
            let node = report.node_for_abs(&root.join(&path)).unwrap();
            let shown = !report.node(node).flags.is_ignored();
            prop_assert_eq!(shown, expected.contains(&path), "{}", path);
        }
    }
}
