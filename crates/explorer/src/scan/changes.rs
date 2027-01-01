//! Which changes on disk a new scan would show: the filter a file watcher
//! puts in front of a rescan, so a busy folder the scan leaves out (a
//! build's `target/`, `node_modules/`, `.git/`) never causes one. The one
//! file in `.git` that can is `info/exclude`, which holds ignore rules.
//! [`changes_matter`] decides, and lists no folder to answer.

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::rules::IgnoreLayer;
use super::{ALWAYS_SKIPPED, ScanOptions, entry_kind};
use crate::{Kind, NodeId, Tree};

/// Whether a change at any of `changed` can alter what [`super::scan`] of
/// the folder at `folder` in `tree` lists with `options`: the root of a
/// scan, or a top-level folder of a joined tree. `changed` holds paths as a
/// file watcher on that folder's [`Tree::abs_path`] reports them: absolute,
/// under the folder.
///
/// - A path inside `.git`, or a `.DS_Store`, does not matter: the scan skips
///   both. `.git/info/exclude` does while its rules apply.
/// - A path the tree lists matters, whatever happened to it.
/// - So does an ignore file in a folder the tree lists, as one can hide itself.
/// - Otherwise only the first part of the path the tree lacks is asked
///   about: if it is gone, nothing the tree shows changed; if it exists, it
///   matters when the scan would list it, so a new file shows and a file
///   the ignore rules hide does not.
/// - The folder itself, and a path outside it, matter: something larger
///   happened than one entry.
///
/// Reads the disk: call it off the UI thread.
#[must_use]
pub fn changes_matter(
    tree: &Tree,
    folder: NodeId,
    options: ScanOptions,
    changed: &[PathBuf],
) -> bool {
    let root = tree.abs_path(folder);
    let root = root.as_path();
    let mut asked: HashSet<PathBuf> = HashSet::new();
    let mut rules = None;
    for path in changed {
        let Ok(relative) = path.strip_prefix(root) else {
            return true;
        };
        let Some(names) = names(relative) else {
            return true;
        };
        if names.is_empty() {
            return true;
        }
        if !options.show_ignored && is_git_exclude(&names) {
            return true;
        }
        if names
            .iter()
            .any(|name| ALWAYS_SKIPPED.iter().any(|&skip| *name == skip))
        {
            continue;
        }
        let (deepest, listed) = deepest_listed(tree, folder, &names);
        if listed == names.len() {
            return true;
        }
        // Inside a file, a link or a folder the scan could not read: the
        // tree lists nothing there to change.
        if tree.kind(deepest) != Kind::Dir {
            continue;
        }
        let holds_rules = |name: &OsStr| name == ".gitignore" || name == ".ignore";
        if !options.show_ignored && listed == names.len() - 1 && holds_rules(names[listed]) {
            return true;
        }
        let first_missing: PathBuf = names[..=listed].iter().collect();
        if asked.contains(&first_missing) {
            continue;
        }
        let rules = rules.get_or_insert_with(|| DiskRules {
            root,
            of: HashMap::new(),
        });
        if rules.would_list(&root.join(&first_missing), options) {
            return true;
        }
        asked.insert(first_missing);
    }
    false
}

fn is_git_exclude(names: &[&OsStr]) -> bool {
    let len = names.len();
    len >= 3
        && names[len - 3] == OsStr::new(".git")
        && names[len - 2] == OsStr::new("info")
        && names[len - 1] == OsStr::new("exclude")
}

/// The names of `relative`'s parts, or `None` if a part is not a plain
/// normal component (`..`, root, or prefix).
fn names(relative: &Path) -> Option<Vec<&OsStr>> {
    relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// The deepest node on the way down `names` from `folder` and how many
/// names it took to reach it: `names.len()` when the tree lists the whole
/// path.
fn deepest_listed<'t>(tree: &'t Tree, folder: NodeId<'t>, names: &[&OsStr]) -> (NodeId<'t>, usize) {
    let mut node = folder;
    for (depth, name) in names.iter().enumerate() {
        let child = tree
            .children(node)
            .iter()
            .copied()
            .find(|&child| tree.native_name(child) == *name);
        match child {
            Some(child) => node = child,
            None => return (node, depth),
        }
    }
    (node, names.len())
}

/// The ignore rules on disk now, read for the folders asked about.
struct DiskRules<'a> {
    root: &'a Path,
    /// Each folder's rules; none in a folder they hide.
    of: HashMap<PathBuf, Option<Arc<IgnoreLayer>>>,
}

impl DiskRules<'_> {
    fn in_folder(&mut self, dir: &Path) -> Option<Arc<IgnoreLayer>> {
        if let Some(known) = self.of.get(dir) {
            return known.clone();
        }
        let above = if dir == self.root {
            Some(IgnoreLayer::for_root(dir, true))
        } else {
            let above = dir.parent().and_then(|parent| self.in_folder(parent));
            above.filter(|above| !above.is_ignored(dir, true))
        };
        let rules = above.map(|above| above.for_unlisted_dir(dir));
        self.of.insert(dir.to_path_buf(), rules.clone());
        rules
    }

    /// Whether a scan would list `entry`, in a folder the scan listed.
    fn would_list(&mut self, entry: &Path, options: ScanOptions) -> bool {
        let found = fs::symlink_metadata(entry).ok();
        let Some(kind) = found.and_then(|found| entry_kind(found.file_type())) else {
            return false;
        };
        if options.show_ignored {
            return true;
        }
        let rules = entry.parent().and_then(|dir| self.in_folder(dir));
        rules.is_some_and(|rules| !rules.is_ignored(entry, kind == Kind::Dir))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicBool;

    use tempfile::TempDir;

    use crate::{NodeId, ScanOptions, Tree, scan};

    #[test]
    fn a_change_to_a_file_opened_on_its_own_matters() {
        let path = Path::new("/work/notes/b.txt");
        let mut explorer = crate::Explorer::empty();
        explorer.add_folder(&Tree::file(path, 3), 0, None).unwrap();
        let top = explorer.tree().folders().next().unwrap();
        assert!(super::changes_matter(
            explorer.tree(),
            top,
            ScanOptions::default(),
            &[path.to_path_buf()]
        ));
    }

    /// Whether the changes matter to the scan `tree`, whose root is the folder.
    fn changes_matter(tree: &Tree, options: ScanOptions, changed: &[PathBuf]) -> bool {
        super::changes_matter(tree, NodeId::ROOT, options, changed)
    }

    const RULES: ScanOptions = ScanOptions {
        show_ignored: false,
    };
    const EVERYTHING: ScanOptions = ScanOptions { show_ignored: true };

    /// A folder with a `.gitignore` hiding `target/` and `*.log`, scanned.
    fn project() -> (TempDir, Tree) {
        let dir = tempfile::tempdir().unwrap();
        for (path, text) in [
            (".gitignore", "target/\n*.log\n"),
            ("src/main.rs", "fn main() {}"),
            ("target/debug/app", "binary"),
            ("README.md", "hi"),
        ] {
            let full = dir.path().join(path);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, text).unwrap();
        }
        let tree = scan(dir.path(), RULES, &AtomicBool::new(false)).unwrap();
        (dir, tree)
    }

    fn at(tree: &Tree, path: &str) -> Vec<PathBuf> {
        vec![tree.root_path().join(path)]
    }

    fn touch(root: &Path, path: &str) {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, "x").unwrap();
    }

    #[test]
    fn a_change_to_a_listed_path_matters_even_once_it_is_gone() {
        let (dir, tree) = project();
        assert!(changes_matter(&tree, RULES, &at(&tree, "src/main.rs")));
        assert!(changes_matter(&tree, RULES, &at(&tree, "src")));
        fs::remove_file(dir.path().join("README.md")).unwrap();
        assert!(changes_matter(&tree, RULES, &at(&tree, "README.md")));
        // So does the root, and anything outside it.
        assert!(changes_matter(&tree, RULES, &at(&tree, "")));
        assert!(changes_matter(
            &tree,
            RULES,
            &[PathBuf::from("/elsewhere/x")]
        ));
        assert!(changes_matter(&tree, RULES, &at(&tree, "src/../x")));
    }

    #[test]
    fn a_new_entry_matters_when_the_scan_would_list_it() {
        let (dir, tree) = project();
        touch(dir.path(), "src/new.rs");
        touch(dir.path(), "docs/deep/guide.md");
        assert!(changes_matter(&tree, RULES, &at(&tree, "src/new.rs")));
        assert!(changes_matter(
            &tree,
            RULES,
            &at(&tree, "docs/deep/guide.md")
        ));
        // Gone again before the batch was looked at: nothing to show.
        assert!(!changes_matter(&tree, RULES, &at(&tree, "src/brief.rs")));
    }

    #[test]
    fn changes_the_ignore_rules_hide_do_not_matter() {
        let (dir, tree) = project();
        touch(dir.path(), "target/debug/deps/lib.rlib");
        touch(dir.path(), "server.log");
        touch(dir.path(), "src/trace.log");
        let changed: Vec<PathBuf> = [
            "target/debug/deps/lib.rlib",
            "target/debug/app",
            "server.log",
        ]
        .iter()
        .chain(&["src/trace.log", ".git/index", "src/.DS_Store"])
        .flat_map(|path| at(&tree, path))
        .collect();
        assert!(!changes_matter(&tree, RULES, &changed));
        // With ignored files shown they are listed, so they matter; `.git`
        // and `.DS_Store` still do not.
        assert!(changes_matter(
            &tree,
            EVERYTHING,
            &at(&tree, "target/debug/app")
        ));
        assert!(!changes_matter(&tree, EVERYTHING, &at(&tree, ".git/index")));
        assert!(changes_matter(
            &tree,
            RULES,
            &at(&tree, ".git/info/exclude")
        ));
        assert!(changes_matter(
            &tree,
            RULES,
            &at(&tree, "sub/.git/info/exclude")
        ));
        assert!(!changes_matter(
            &tree,
            EVERYTHING,
            &at(&tree, ".git/info/exclude")
        ));
    }

    #[test]
    fn a_new_entry_follows_the_ignore_files_of_the_folder_it_is_in() {
        let (dir, _) = project();
        touch(dir.path(), "docs/index.md");
        fs::write(dir.path().join("docs/.gitignore"), "*.tmp\n!keep.log\n").unwrap();
        fs::write(dir.path().join("src/.ignore"), "*.gen\n").unwrap();
        let tree = scan(dir.path(), RULES, &AtomicBool::new(false)).unwrap();
        for (path, listed) in [
            ("docs/a.tmp", false),
            ("docs/b.tmp", false),
            ("docs/drop.log", false),
            ("docs/keep.log", true),
            ("src/a.gen", false),
            ("src/keep.log", false),
            ("a.tmp", true),
            ("docs/tmp/a.tmp", true),
        ] {
            touch(dir.path(), path);
            let changed = at(&tree, path);
            assert_eq!(changes_matter(&tree, RULES, &changed), listed, "{path}");
            assert!(changes_matter(&tree, EVERYTHING, &changed), "{path}");
        }
    }

    #[test]
    fn a_change_to_an_ignore_file_that_hides_itself_matters() {
        let (dir, _) = project();
        touch(dir.path(), "build/out.o");
        touch(dir.path(), "plain/a.txt");
        let hides_all = dir.path().join("build/.gitignore");
        fs::write(&hides_all, "*\n").unwrap();
        let tree = scan(dir.path(), RULES, &AtomicBool::new(false)).unwrap();
        assert!(tree.find("build").is_some() && tree.find("build/out.o").is_none());
        let changed = at(&tree, "build/.gitignore");
        fs::write(&hides_all, "*\n!out.o\n").unwrap();
        assert!(changes_matter(&tree, RULES, &changed), "edited");
        fs::remove_file(&hides_all).unwrap();
        assert!(changes_matter(&tree, RULES, &changed), "deleted");
        fs::write(dir.path().join("plain/.ignore"), "*\n").unwrap();
        let created = at(&tree, "plain/.ignore");
        assert!(changes_matter(&tree, RULES, &created), "created");
        touch(dir.path(), "target/.gitignore");
        let hidden = at(&tree, "target/.gitignore");
        assert!(!changes_matter(&tree, RULES, &hidden), "in a hidden folder");
    }

    #[test]
    fn nothing_inside_a_file_matters() {
        let (_dir, tree) = project();
        assert!(!changes_matter(&tree, RULES, &at(&tree, "README.md/inner")));
    }

    #[cfg(unix)]
    #[test]
    fn nothing_inside_a_link_matters() {
        let (dir, _) = project();
        std::os::unix::fs::symlink(dir.path().join("src"), dir.path().join("link")).unwrap();
        let tree = scan(dir.path(), RULES, &AtomicBool::new(false)).unwrap();
        assert!(!changes_matter(&tree, RULES, &at(&tree, "link/main.rs")));
    }

    #[test]
    fn a_change_matters_to_the_joined_folder_it_is_in() {
        let (dir, tree) = project();
        let other = Tree::from_paths_at(Path::new("/elsewhere"), &[("x.txt", 1)]).unwrap();
        let joined = Tree::join(&[(&other, NodeId::ROOT), (&tree, NodeId::ROOT)]).unwrap();
        let folder = joined.find_abs(tree.root_path()).unwrap();
        touch(dir.path(), "src/new.rs");
        let changed = at(&tree, "src/new.rs");
        assert!(super::changes_matter(&joined, folder, RULES, &changed));
        assert!(!super::changes_matter(
            &joined,
            folder,
            RULES,
            &at(&tree, "target/debug/app")
        ));
        // To the other folder it is a path outside: something larger.
        let first = joined.find_abs(Path::new("/elsewhere")).unwrap();
        assert!(super::changes_matter(&joined, first, RULES, &changed));
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_the_scan_leaves_out_does_not_matter() {
        let (dir, tree) = project();
        let fifo = dir.path().join("pipe");
        let made = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(made.success());
        assert!(!changes_matter(&tree, RULES, &at(&tree, "pipe")));
    }
}
