//! Each file is visited at most once per session. A narrow search leaves the
//! other queue untouched until the user asks for that kind.
use explorer::{Kind, KindFilter, NodeId, Tree, is_binary_extension, is_image_extension};
use std::collections::VecDeque;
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
    pub(super) fn for_source(tree: &Tree, top: NodeId, store: &Path) -> anyhow::Result<Self> {
        Ok(Self::within(tree, top, &explorer::canonical(store)?))
    }

    fn within(tree: &Tree, top: NodeId, excluded: &Path) -> Self {
        if tree.abs_path(top).starts_with(excluded) {
            return Self::default();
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
                inventory
                    .group(is_image_extension(ext))
                    .pending
                    .push_back(id);
            }
        }
        inventory
    }

    pub(super) fn from_cached(entries: &[Entry]) -> Self {
        let mut inventory = Self::default();
        for entry in entries {
            let ext = entry
                .hit
                .path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default();
            inventory.group(is_image_extension(ext)).indexed += 1;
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
            Err(error) if error.is::<rusqlite::Error>() => Err(error),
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
            KindFilter::All => match (self.images.pending.front(), self.text.pending.front()) {
                (Some(i), Some(t)) => i < t,
                (Some(_), None) => true,
                _ => false,
            },
        };
        self.group(image).pending.pop_front().map(|id| (id, image))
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

#[cfg(test)]
mod tests {
    use super::*;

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
        let mut inventory = Inventory::within(&tree, NodeId::ROOT, Path::new("search-store"));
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
