//! Each file is visited at most once per session. A narrow search leaves the
//! other queue untouched until the user asks for that kind.
use anyhow::Context as _;
use explorer::{Kind, KindFilter, NodeId, Tree, is_binary_extension, is_image_extension};
use std::collections::VecDeque;
use std::io::Read as _;
use std::path::Path;

use super::{Entry, Results, results::Query};

const ISSUE_LIMIT: usize = 8;

#[derive(Default)]
struct Group {
    pending: VecDeque<NodeId>,
    indexed: usize,
    failed: usize,
    details: Vec<String>,
}

impl Group {
    fn total(&self) -> usize {
        self.pending.len() + self.indexed + self.failed
    }
}

#[derive(Default)]
pub(super) struct Inventory {
    images: Group,
    text: Group,
    pub(super) unreadable: bool,
}

impl Inventory {
    pub(super) fn for_source(
        tree: &Tree,
        top: NodeId,
        store: &Path,
        log: &super::Journal,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> anyhow::Result<Self> {
        Self::within(tree, top, &explorer::canonical(store)?, |path| {
            anyhow::ensure!(!cancel.load(std::sync::atomic::Ordering::Relaxed), "Paused");
            log.processing(path, || sniff(path))
        })
    }

    fn within(
        tree: &Tree,
        top: NodeId,
        excluded: &Path,
        mut inspect: impl FnMut(&Path) -> anyhow::Result<anyhow::Result<bool>>,
    ) -> anyhow::Result<Self> {
        if tree.abs_path(top).starts_with(excluded) {
            return Ok(Self::default());
        }
        let skip = tree.find_abs(excluded).map(|id| tree.subtree(id));
        let mut inventory = Self::default();
        let range = tree.subtree(top);
        for id in tree.ids().skip(range.start).take(range.len()).filter(|id| {
            !skip
                .as_ref()
                .is_some_and(|range| range.contains(&id.index()))
        }) {
            let kind = tree.kind(id);
            if kind != Kind::File {
                inventory.unreadable |= kind == Kind::Unreadable;
                continue;
            }
            let ext = Path::new(tree.name(id))
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            if !is_binary_extension(ext) && !ext.eq_ignore_ascii_case("svg") {
                let picture = if ext.is_empty() {
                    let path = tree.abs_path(id);
                    match inspect(&path)? {
                        Ok(picture) => picture,
                        Err(error) => {
                            inventory
                                .record_file::<()>(false, Err(error), || tree.path_from(top, id))?;
                            continue;
                        }
                    }
                } else {
                    is_image_extension(ext)
                };
                inventory.group(picture).pending.push_back(id);
            }
        }
        Ok(inventory)
    }

    pub(super) fn from_cached(entries: &[Entry]) -> Self {
        let mut inventory = Self::default();
        for entry in entries {
            inventory.group(entry.hit.image).indexed += 1;
        }
        inventory
    }

    fn group(&mut self, image: bool) -> &mut Group {
        if image {
            &mut self.images
        } else {
            &mut self.text
        }
    }
    pub(super) fn record_file<T>(
        &mut self,
        image: bool,
        outcome: anyhow::Result<T>,
        path: impl FnOnce() -> String,
    ) -> anyhow::Result<Option<T>> {
        let group = self.group(image);
        match outcome {
            Ok(entry) => {
                group.indexed += 1;
                Ok(Some(entry))
            }
            Err(error)
                if error.is::<rusqlite::Error>()
                    || error.is::<super::diagnostics::JournalError>() =>
            {
                Err(error)
            }
            Err(error) => {
                group.failed += 1;
                if group.details.len() < ISSUE_LIMIT {
                    group.details.push(format!("{} · {error}", path()));
                }
                Ok(None)
            }
        }
    }

    pub(super) fn next(&mut self, kind: KindFilter) -> Option<(NodeId, bool)> {
        let image = match kind {
            KindFilter::Text => false,
            KindFilter::Images => true,
            KindFilter::All => !self.images.pending.is_empty(),
        };
        self.group(image).pending.pop_front().map(|id| (id, image))
    }
    pub(super) fn processing(
        &self,
        query: &Query,
        name: &str,
        bytes: usize,
        total: usize,
    ) -> Results {
        let mut counts = self.results(query);
        counts.total += 1;
        counts.complete = false;
        counts.active_file = Some(
            bytes
                .saturating_mul(100)
                .checked_div(total)
                .map_or_else(|| name.to_owned(), |percent| format!("{name} · {percent}%")),
        );
        counts
    }

    pub(super) fn finished(&self) -> bool {
        self.images.pending.is_empty() && self.text.pending.is_empty()
    }
    pub(super) fn results(&self, query: &Query) -> Results {
        let mut r = Results {
            query: query.clone(),
            ..Results::default()
        };
        for (kind, group) in [
            (KindFilter::Images, &self.images),
            (KindFilter::Text, &self.text),
        ] {
            if query.kind == kind || query.kind == KindFilter::All {
                r.total += group.total();
                r.indexed += group.indexed;
                r.failed += group.failed;
                r.details.extend(
                    group
                        .details
                        .iter()
                        .take(ISSUE_LIMIT - r.details.len())
                        .cloned(),
                );
            }
        }
        r.complete = r.indexed + r.failed == r.total;
        r
    }
}

fn sniff(path: &Path) -> anyhow::Result<bool> {
    let (file, _) =
        crate::stage::load::open_regular(path)?.context("File is no longer readable")?;
    let mut head = Vec::with_capacity(12);
    file.take(12).read_to_end(&mut head)?;
    Ok(explorer::viewer_for("", &head) == explorer::Viewer::Image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_search_includes_extensionless_photos_and_excludes_extensionless_text() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        std::fs::create_dir(&store).unwrap();
        std::fs::write(tmp.path().join("untitled"), b"\xff\xd8\xff\xe0").unwrap();
        std::fs::write(tmp.path().join("README"), b"words").unwrap();
        let tree =
            explorer::scan(tmp.path(), explorer::ScanOptions::default(), &false.into()).unwrap();
        let mut inventory =
            Inventory::within(&tree, NodeId::ROOT, &store, |p| Ok(sniff(p))).unwrap();
        let (id, _) = inventory
            .next(KindFilter::Images)
            .expect("image by signature");
        assert_eq!(tree.name(id), "untitled");
        assert!(inventory.next(KindFilter::Images).is_none());
        assert_eq!(
            tree.name(inventory.next(KindFilter::Text).unwrap().0),
            "README"
        );
    }

    #[test]
    fn a_database_failure_interrupts_the_pass_instead_of_skipping_the_source_file() {
        let mut inventory = Inventory::default();
        let error = rusqlite::Connection::open_in_memory()
            .unwrap()
            .execute("DELETE FROM missing", [])
            .unwrap_err();
        let result = inventory.record_file::<()>(false, Err(error.into()), || "valid.md".into());
        assert!(result.unwrap_err().is::<rusqlite::Error>());
        assert_eq!(inventory.results(&Query::default()).failed, 0);
    }

    #[test]
    fn changing_kind_keeps_the_remaining_work_and_bounds_skip_details() {
        let images: Vec<_> = (0..12).map(|i| format!("image{i}.png")).collect();
        let mut paths: Vec<&str> = images.iter().map(String::as_str).collect();
        paths.extend(["notes.md", "outline.svg"]);
        let tree = Tree::from_paths(&paths).unwrap();
        let mut inventory =
            Inventory::within(&tree, NodeId::ROOT, Path::new("search-store"), |p| {
                Ok(sniff(p))
            })
            .unwrap();
        let (id, image) = inventory.next(KindFilter::Text).unwrap();
        assert_eq!(tree.name(id), "notes.md");
        assert!(!image);
        inventory
            .record_file::<()>(image, Err(anyhow::anyhow!("unreadable text")), || {
                tree.path(id)
            })
            .unwrap();
        assert!(inventory.next(KindFilter::Text).is_none());
        assert!(!inventory.finished());
        while let Some((id, image)) = inventory.next(KindFilter::All) {
            assert!(image);
            inventory
                .record_file::<()>(image, Err(anyhow::anyhow!("unreadable image")), || {
                    tree.path(id)
                })
                .unwrap();
        }
        let all = inventory.results(&Query::default());
        assert!(all.complete && inventory.finished());
        assert_eq!(
            (all.total, all.failed, all.details.len()),
            (13, 13, ISSUE_LIMIT)
        );
        let text = inventory.results(&Query {
            text: String::new(),
            kind: KindFilter::Text,
        });
        assert_eq!((text.total, text.failed), (1, 1));
        assert_eq!(text.details, ["notes.md · unreadable text"]);
    }
}
