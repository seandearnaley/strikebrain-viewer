//! The ignore rules every listing follows. A folder's rule files come with
//! it, so they are not trusted: one is read only when it is a regular file of
//! at most [`MAX_RULES_BYTES`], since a pipe would block the scan for good and
//! a link to `/dev/zero` never ends. The `ignore` crate matches the patterns,
//! and itself reads only the person's own global git excludes.

use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead as _, Read as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ignore::Match;
use ignore::gitignore::{Gitignore, GitignoreBuilder};

const RULE_NAMES: [&str; 4] = [".ignore", ".gitignore", ".git", ".jj"];

const MAX_RULES_BYTES: u64 = 1024 * 1024;
const MAX_GIT_POINTER_BYTES: u64 = 8 * 1024;

/// The rules one folder adds to those of the folders above it.
#[derive(Debug)]
pub(crate) struct IgnoreLayer {
    parent: Option<Arc<Self>>,
    ignore: Gitignore,
    gitignore: Gitignore,
    git_exclude: Gitignore,
    /// Whether git's rules from the folders above stop here.
    has_git: bool,
    global: Arc<Gitignore>,
    /// Whether the scan starts in a repository. Outside one, git's rules need none.
    require_git: bool,
    follow_links: bool,
}

impl IgnoreLayer {
    /// The rules in force above `root`, the global git excludes among them.
    pub(crate) fn for_root(root: &Path, follow_links: bool) -> Arc<Self> {
        let layer = Arc::new(Self {
            parent: None,
            ignore: Gitignore::empty(),
            gitignore: Gitignore::empty(),
            git_exclude: Gitignore::empty(),
            has_git: false,
            global: Arc::new(GitignoreBuilder::new(root).build_global().0),
            require_git: inside_git_work_tree(root),
            follow_links,
        });
        if !layer.require_git {
            return layer;
        }
        let above: Vec<&Path> = root.ancestors().skip(1).collect();
        let outermost_first = above.into_iter().rev();
        outermost_first.fold(layer, |layer, dir| layer.for_unlisted_dir(dir))
    }

    /// The rules in `dir`, whose listing holds `names`: this layer if they add none.
    pub(crate) fn for_dir<'n>(
        self: &Arc<Self>,
        dir: &Path,
        names: impl IntoIterator<Item = &'n OsStr>,
    ) -> Arc<Self> {
        let (mut ignore, mut gitignore) = (None, None);
        let (mut git, mut jj) = (None, None);
        for name in names {
            match name.as_encoded_bytes() {
                b".ignore" => ignore = Some(name),
                b".gitignore" => gitignore = Some(name),
                b".git" => git = self.stat(&dir.join(name)),
                b".jj" => jj = self.stat(&dir.join(name)),
                _ => {}
            }
        }
        let rules = |name: Option<&OsStr>| {
            name.map_or_else(Gitignore::empty, |name| self.load(dir, &dir.join(name)))
        };
        let (ignore, gitignore) = (rules(ignore), rules(gitignore));
        let has_git = self.require_git && (git.is_some() || jj.is_some());
        let git_exclude = git
            .and_then(|git| self.git_common_dir(dir, &git))
            .map_or_else(Gitignore::empty, |git| {
                self.load(dir, &git.join("info").join("exclude"))
            });
        if !has_git && ignore.is_empty() && gitignore.is_empty() && git_exclude.is_empty() {
            return Arc::clone(self);
        }
        Arc::new(Self {
            parent: Some(Arc::clone(self)),
            ignore,
            gitignore,
            git_exclude,
            has_git,
            global: Arc::clone(&self.global),
            require_git: self.require_git,
            follow_links: self.follow_links,
        })
    }

    /// [`Self::for_dir`] without a listing: asks the disk for each name.
    pub(crate) fn for_unlisted_dir(self: &Arc<Self>, dir: &Path) -> Arc<Self> {
        self.for_dir(dir, RULE_NAMES.map(OsStr::new))
    }

    /// A folder's own answer covers everything inside it.
    pub(crate) fn is_ignored(&self, abs_path: &Path, is_dir: bool) -> bool {
        let mut m_ignore = Match::None;
        let mut m_gi = Match::None;
        let mut m_gi_exclude = Match::None;
        let mut saw_git = false;
        let mut any_git = !self.require_git;
        let mut cur = Some(self);
        while let Some(node) = cur {
            any_git |= node.has_git;
            if m_ignore.is_none() {
                m_ignore = node.ignore.matched(abs_path, is_dir);
            }
            if !saw_git && m_gi.is_none() {
                m_gi = node.gitignore.matched(abs_path, is_dir);
            }
            if !saw_git && m_gi_exclude.is_none() {
                m_gi_exclude = node.git_exclude.matched(abs_path, is_dir);
            }
            saw_git |= node.has_git;
            cur = node.parent.as_deref();
        }
        if !any_git {
            return m_ignore.is_ignore();
        }
        let m_global = self.global.matched(abs_path, is_dir);
        m_ignore.or(m_gi).or(m_gi_exclude).or(m_global).is_ignore()
    }

    fn stat(&self, path: &Path) -> Option<fs::Metadata> {
        if self.follow_links {
            return fs::metadata(path).ok();
        }
        let found = fs::symlink_metadata(path).ok()?;
        (!found.is_symlink()).then_some(found)
    }

    fn read(&self, path: &Path, max: u64) -> Option<Vec<u8>> {
        let found = self.stat(path)?;
        if !found.is_file() || found.len() > max {
            return None;
        }
        let file = fs::File::open(path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(max).read_to_end(&mut bytes).ok()?;
        Some(bytes)
    }

    /// The patterns in the file at `path`, which apply from `root` down.
    fn load(&self, root: &Path, path: &Path) -> Gitignore {
        let Some(bytes) = self.read(path, MAX_RULES_BYTES) else {
            return Gitignore::empty();
        };
        let mut builder = GitignoreBuilder::new(root);
        for (ix, line) in bytes.lines().enumerate() {
            // A line that is not UTF-8 is skipped, as `ignore` skips it.
            let Ok(line) = line else { continue };
            let line = match ix {
                0 => line.trim_start_matches('\u{feff}'),
                _ => &line,
            };
            drop(builder.add_line(None, line));
        }
        builder.build().unwrap_or_else(|_| Gitignore::empty())
    }

    /// Where `info/exclude` is for the work tree at `dir`: in its `.git`, or
    /// for a linked worktree or a submodule in the folder that points to.
    fn git_common_dir(&self, dir: &Path, git: &fs::Metadata) -> Option<PathBuf> {
        let git_path = dir.join(".git");
        if git.is_dir() {
            return Some(git_path);
        }
        let pointer = |path: &Path| -> Option<String> {
            let text = String::from_utf8(self.read(path, MAX_GIT_POINTER_BYTES)?).ok()?;
            Some(text.lines().next()?.trim().to_owned())
        };
        let line = pointer(&git_path)?;
        let git_dir = line.strip_prefix("gitdir:")?.trim();
        if git_dir.is_empty() {
            return None;
        }
        let git_dir = dir.join(git_dir);
        let common = pointer(&git_dir.join("commondir")).unwrap_or_default();
        Some(git_dir.join(common))
    }
}

/// `.git` is a file in a linked worktree or a submodule.
pub(super) fn inside_git_work_tree(root: &Path) -> bool {
    root.ancestors()
        .any(|dir| fs::metadata(dir.join(".git")).is_ok())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::sync::Arc;

    use super::IgnoreLayer;

    #[test]
    fn ignore_layer_reuses_parent_without_disk_probes_when_listing_has_no_ignore_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::canonical(dir.path()).unwrap();
        let parent = IgnoreLayer::for_root(&root, false);
        let plain = [OsStr::new("notes.txt")];
        let child = parent.for_dir(&root.join("missing_subdir"), plain);
        assert!(Arc::ptr_eq(&parent, &child));
    }
}
