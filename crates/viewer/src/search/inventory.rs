//! Each file is visited at most once per session. A narrow search leaves the
//! other queues untouched until the user asks for that kind.
use anyhow::Context as _;
use explorer::{Kind, KindFilter, NodeId, Tree, Viewer, is_binary_extension};
use std::collections::VecDeque;
use std::io::Read as _;
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

use super::Results;
use super::results::{MediaKind, Query};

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
    audio: Group,
    videos: Group,
    text: Group,
    priority_range: Option<Range<usize>>,
    pub(super) unreadable: bool,
}

impl Inventory {
    /// Classifies every file under `top` for background indexing.
    ///
    /// Files with an explicit extension are classified in memory with zero
    /// filesystem opens, avoiding thousands of sequential round-trips on SMB
    /// and network mounts. Only extensionless files (such as `untitled` or
    /// `README`) open 12 header bytes to detect magic signatures, reporting
    /// progress via `on_scan` at most every 100 ms.
    pub(super) fn for_source(
        tree: &Tree,
        top: NodeId,
        store: &Path,
        log: &super::Journal,
        cancel: &std::sync::atomic::AtomicBool,
        mut on_scan: impl FnMut(usize, usize),
    ) -> anyhow::Result<Self> {
        let excluded = explorer::canonical(store)?;
        if tree.abs_path(top).starts_with(&excluded) {
            return Ok(Self::default());
        }
        let skip = tree.find_abs(&excluded).map(|id| tree.subtree(id));
        let mut inventory = Self::default();
        let range = tree.subtree(top);
        let total_nodes = range.len();
        let mut visited = 0usize;
        let mut last_report = Instant::now();
        for id in tree.ids().skip(range.start).take(range.len()).filter(|id| {
            !skip
                .as_ref()
                .is_some_and(|range| range.contains(&id.index()))
        }) {
            visited += 1;
            if visited.is_multiple_of(256) {
                anyhow::ensure!(!cancel.load(std::sync::atomic::Ordering::Relaxed), "Paused");
                if last_report.elapsed() >= Duration::from_millis(100) {
                    on_scan(visited, total_nodes);
                    last_report = Instant::now();
                }
            }
            let kind = tree.kind(id);
            if kind != Kind::File {
                inventory.unreadable |= kind == Kind::Unreadable;
                continue;
            }
            let ext = tree.extension(id);
            if ext.eq_ignore_ascii_case("svg") || is_binary_extension(ext) {
                continue;
            }
            let media = if ext.is_empty() {
                anyhow::ensure!(!cancel.load(std::sync::atomic::Ordering::Relaxed), "Paused");
                if last_report.elapsed() >= Duration::from_millis(100) {
                    on_scan(visited, total_nodes);
                    last_report = Instant::now();
                }
                let path = tree.abs_path(id);
                if path.is_absolute() {
                    match log.processing(&path, || sniff(&path))? {
                        Ok(media) => media,
                        Err(error) => {
                            inventory.record_file::<()>(MediaKind::Text, Err(error), || {
                                tree.path_from(top, id)
                            })?;
                            continue;
                        }
                    }
                } else {
                    MediaKind::Text
                }
            } else {
                MediaKind::from_ext(ext)
            };
            inventory.group(media).pending.push_back(id);
        }
        Ok(inventory)
    }

    #[cfg(test)]
    fn within(
        tree: &Tree,
        top: NodeId,
        excluded: &Path,
        mut inspect: impl FnMut(&Path) -> anyhow::Result<anyhow::Result<MediaKind>>,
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
            let ext = tree.extension(id);
            if ext.eq_ignore_ascii_case("svg") {
                continue;
            }
            let path = tree.abs_path(id);
            let media = if path.is_absolute() {
                match inspect(&path)? {
                    Ok(media) => media,
                    Err(error) => {
                        inventory.record_file::<()>(
                            MediaKind::from_ext(ext),
                            Err(error),
                            || tree.path_from(top, id),
                        )?;
                        continue;
                    }
                }
            } else {
                MediaKind::from_ext(ext)
            };
            if media != MediaKind::Text || !is_binary_extension(ext) {
                inventory.group(media).pending.push_back(id);
            }
        }
        Ok(inventory)
    }

    fn group(&mut self, media: MediaKind) -> &mut Group {
        match media {
            MediaKind::Image => &mut self.images,
            MediaKind::Audio => &mut self.audio,
            MediaKind::Video => &mut self.videos,
            MediaKind::Text => &mut self.text,
        }
    }

    fn group_ref(&self, media: MediaKind) -> &Group {
        match media {
            MediaKind::Image => &self.images,
            MediaKind::Audio => &self.audio,
            MediaKind::Video => &self.videos,
            MediaKind::Text => &self.text,
        }
    }

    /// Promotes pending files inside `range` (e.g., the folder currently open
    /// in the viewer) to the front of each media queue while preserving
    /// relative order, so browsing a subfolder makes it searchable first.
    pub(super) fn prioritize_subtree(&mut self, range: Option<Range<usize>>) {
        self.priority_range.clone_from(&range);
        let Some(range) = range else {
            return;
        };
        for group in [
            &mut self.text,
            &mut self.images,
            &mut self.audio,
            &mut self.videos,
        ] {
            if group.pending.is_empty() {
                continue;
            }
            let mut front = Vec::new();
            let mut rest = Vec::with_capacity(group.pending.len());
            for id in group.pending.drain(..) {
                if range.contains(&id.index()) {
                    front.push(id);
                } else {
                    rest.push(id);
                }
            }
            group.pending.extend(front);
            group.pending.extend(rest);
        }
    }

    /// Returns un-consumed `ids` to the front of `media`'s queue in original
    /// order (used when an in-flight prefetch window yields to a new folder).
    pub(super) fn push_front_batch(
        &mut self,
        media: MediaKind,
        ids: impl DoubleEndedIterator<Item = NodeId>,
    ) {
        let queue = &mut self.group(media).pending;
        for id in ids.rev() {
            queue.push_front(id);
        }
    }

    fn next_media_kind(&self, kind: KindFilter) -> Option<MediaKind> {
        let chosen = match kind {
            KindFilter::Text => MediaKind::Text,
            KindFilter::Images => MediaKind::Image,
            KindFilter::Audio => MediaKind::Audio,
            KindFilter::Video => MediaKind::Video,
            KindFilter::All => {
                if let Some(range) = &self.priority_range {
                    for media in [
                        MediaKind::Text,
                        MediaKind::Image,
                        MediaKind::Audio,
                        MediaKind::Video,
                    ] {
                        if self
                            .group_ref(media)
                            .pending
                            .front()
                            .is_some_and(|id| range.contains(&id.index()))
                        {
                            return Some(media);
                        }
                    }
                }
                if !self.text.pending.is_empty() {
                    MediaKind::Text
                } else if !self.audio.pending.is_empty() {
                    MediaKind::Audio
                } else if !self.images.pending.is_empty() {
                    MediaKind::Image
                } else if !self.videos.pending.is_empty() {
                    MediaKind::Video
                } else {
                    return None;
                }
            }
        };
        (!self.group_ref(chosen).pending.is_empty()).then_some(chosen)
    }

    pub(super) fn record_file<T>(
        &mut self,
        media: MediaKind,
        outcome: anyhow::Result<T>,
        path: impl FnOnce() -> String,
    ) -> anyhow::Result<Option<T>> {
        let group = self.group(media);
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

    pub(super) fn next(&mut self, kind: KindFilter) -> Option<(NodeId, MediaKind)> {
        let media = self.next_media_kind(kind)?;
        self.group(media).pending.pop_front().map(|id| (id, media))
    }

    /// Returns the highest-priority remaining media kind without removing any item.
    pub(super) fn peek_kind(&self, kind: KindFilter) -> Option<MediaKind> {
        self.next_media_kind(kind)
    }

    /// Pops up to `limit` pending files of the highest-priority remaining kind
    /// so bulk indexing can batch homogeneous items across files.
    pub(super) fn next_batch(
        &mut self,
        kind: KindFilter,
        limit: usize,
    ) -> Vec<(NodeId, MediaKind)> {
        let Some((first_id, media)) = self.next(kind) else {
            return Vec::new();
        };
        let mut batch = Vec::with_capacity(limit.max(1));
        batch.push((first_id, media));
        let group = self.group(media);
        while batch.len() < limit {
            let Some(id) = group.pending.pop_front() else {
                break;
            };
            batch.push((id, media));
        }
        batch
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

    #[cfg(test)]
    pub(super) fn finished(&self) -> bool {
        self.images.pending.is_empty()
            && self.audio.pending.is_empty()
            && self.videos.pending.is_empty()
            && self.text.pending.is_empty()
    }

    pub(super) fn results(&self, query: &Query) -> Results {
        let mut r = Results {
            query: query.clone(),
            ..Results::default()
        };
        for (kind, group) in [
            (KindFilter::Images, &self.images),
            (KindFilter::Audio, &self.audio),
            (KindFilter::Video, &self.videos),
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

pub(super) fn sniff(path: &Path) -> anyhow::Result<MediaKind> {
    let (file, _) =
        crate::stage::load::open_regular(path)?.context("File is no longer readable")?;
    let mut head = Vec::with_capacity(12);
    file.take(12).read_to_end(&mut head)?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    Ok(match explorer::viewer_for(name, &head) {
        Viewer::Image => MediaKind::Image,
        Viewer::Audio => MediaKind::Audio,
        Viewer::Video => MediaKind::Video,
        Viewer::Markdown | Viewer::Code | Viewer::Unsupported => MediaKind::Text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inventory_sniffs_extensionless_images_and_audio_and_tracks_audio_files() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        std::fs::create_dir(&store).unwrap();
        std::fs::write(tmp.path().join("untitled"), b"\xff\xd8\xff\xe0").unwrap();
        std::fs::write(tmp.path().join("clip"), b"RIFF\x24\x00\x00\x00WAVE").unwrap();
        std::fs::write(tmp.path().join("kick.wav"), b"RIFF\x24\x00\x00\x00WAVE").unwrap();
        std::fs::write(tmp.path().join("README"), b"words").unwrap();
        std::fs::write(tmp.path().join("clip.jpg"), b"RIFF\x24\x00\x00\x00WAVE").unwrap();
        std::fs::write(tmp.path().join("scene.wav"), b"\x1aE\xdf\xa3").unwrap();
        let tree =
            explorer::scan(tmp.path(), explorer::ScanOptions::default(), &false.into()).unwrap();
        let mut inventory =
            Inventory::within(&tree, NodeId::ROOT, &store, |p| Ok(sniff(p))).unwrap();
        let (id, kind) = inventory
            .next(KindFilter::Images)
            .expect("image by signature");
        assert_eq!(tree.name(id), "untitled");
        assert_eq!(kind, MediaKind::Image);
        assert!(inventory.next(KindFilter::Images).is_none());

        let mut audio_names = Vec::new();
        while let Some((aid, akind)) = inventory.next(KindFilter::Audio) {
            assert_eq!(akind, MediaKind::Audio);
            audio_names.push(tree.name(aid).to_owned());
        }
        audio_names.sort();
        assert_eq!(audio_names, ["clip", "clip.jpg", "kick.wav"]);
        let (id, video) = inventory.next(KindFilter::Video).unwrap();
        assert_eq!(tree.name(id), "scene.wav");
        assert_eq!(video, MediaKind::Video);

        let (tid, tkind) = inventory.next(KindFilter::Text).unwrap();
        assert_eq!(tree.name(tid), "README");
        assert_eq!(tkind, MediaKind::Text);
    }

    #[test]
    fn a_database_failure_interrupts_the_pass_instead_of_skipping_the_source_file() {
        let mut inventory = Inventory::default();
        let error = rusqlite::Connection::open_in_memory()
            .unwrap()
            .execute("DELETE FROM missing", [])
            .unwrap_err();
        let result =
            inventory.record_file::<()>(MediaKind::Text, Err(error.into()), || "valid.md".into());
        assert!(result.unwrap_err().is::<rusqlite::Error>());
        assert_eq!(inventory.results(&Query::default()).failed, 0);
    }

    #[test]
    fn changing_kind_keeps_the_remaining_work_and_bounds_skip_details() {
        let images: Vec<_> = (0..12).map(|i| format!("image{i}.png")).collect();
        let mut paths: Vec<&str> = images.iter().map(String::as_str).collect();
        paths.extend(["notes.md", "outline.svg", "kick.wav"]);
        let tree = Tree::from_paths(&paths).unwrap();
        let mut inventory =
            Inventory::within(&tree, NodeId::ROOT, Path::new("search-store"), |p| {
                Ok(sniff(p))
            })
            .unwrap();
        let (id, media) = inventory.next(KindFilter::Text).unwrap();
        assert_eq!(tree.name(id), "notes.md");
        assert_eq!(media, MediaKind::Text);
        inventory
            .record_file::<()>(media, Err(anyhow::anyhow!("unreadable text")), || {
                tree.path(id)
            })
            .unwrap();
        assert!(inventory.next(KindFilter::Text).is_none());
        assert!(!inventory.finished());
        while let Some((id, media)) = inventory.next(KindFilter::All) {
            assert!(matches!(media, MediaKind::Image | MediaKind::Audio));
            inventory
                .record_file::<()>(media, Err(anyhow::anyhow!("unreadable media")), || {
                    tree.path(id)
                })
                .unwrap();
        }
        let all = inventory.results(&Query::default());
        assert!(all.complete && inventory.finished());
        assert_eq!(
            (all.total, all.failed, all.details.len()),
            (14, 14, ISSUE_LIMIT)
        );
        let text = inventory.results(&Query {
            text: String::new(),
            kind: KindFilter::Text,
            ..Query::default()
        });
        assert_eq!((text.total, text.failed), (1, 1));
        assert_eq!(text.details, ["notes.md · unreadable text"]);
    }

    #[test]
    fn for_source_classifies_extensioned_files_without_disk_opens_and_sniffs_extensionless() {
        let tmp = tempfile::tempdir().unwrap();
        let store = tmp.path().join("store");
        std::fs::create_dir(&store).unwrap();
        let photo = tmp.path().join("photo.jpg");
        let missing_after_scan = tmp.path().join("gone_after_scan.png");
        let extensionless = tmp.path().join("untitled");
        let binary = tmp.path().join("archive.zip");
        std::fs::write(&photo, b"not-even-opened").unwrap();
        std::fs::write(&missing_after_scan, b"will-be-removed").unwrap();
        std::fs::write(&extensionless, b"\xff\xd8\xff\xe0").unwrap();
        std::fs::write(&binary, b"PK\x03\x04").unwrap();

        let tree =
            explorer::scan(tmp.path(), explorer::ScanOptions::default(), &false.into()).unwrap();
        // Remove the extensioned PNG before Inventory::for_source runs; if it
        // touched disk during inventory it would record a failure instead of
        // queueing the image.
        std::fs::remove_file(&missing_after_scan).unwrap();

        let cancel = std::sync::atomic::AtomicBool::new(false);
        let inventory = super::super::Journal::run(&store, "test", None, &cancel, |log| {
            Inventory::for_source(&tree, NodeId::ROOT, &store, log, &cancel, |_, _| {})
        })
        .unwrap();
        let results = inventory.results(&Query::default());
        assert_eq!(results.failed, 0);
        assert_eq!(results.total, 3);
        let images = inventory.results(&Query {
            text: String::new(),
            kind: KindFilter::Images,
            ..Query::default()
        });
        assert_eq!(images.total, 3);
    }

    #[test]
    fn prioritize_subtree_promotes_active_folder_ahead_of_other_queues_and_restores_normal_order() {
        let tree = Tree::from_paths(&[
            "a_notes/readme.md",
            "b_bulk/img1.png",
            "b_bulk/img2.png",
            "c_active/hero1.png",
            "c_active/hero2.png",
        ])
        .unwrap();
        let mut inventory =
            Inventory::within(&tree, NodeId::ROOT, Path::new("search-store"), |_| {
                Ok(Ok(MediaKind::Text))
            })
            .unwrap();
        let active_dir = tree
            .ids()
            .find(|id| tree.name(*id) == "c_active")
            .expect("c_active folder");
        inventory.prioritize_subtree(Some(tree.subtree(active_dir)));

        // Even though `a_notes/readme.md` is in the text queue, the active
        // subfolder's images are drained first.
        let (first, kind1) = inventory.next(KindFilter::All).unwrap();
        let (second, kind2) = inventory.next(KindFilter::All).unwrap();
        assert_eq!((tree.name(first), kind1), ("hero1.png", MediaKind::Image));
        assert_eq!((tree.name(second), kind2), ("hero2.png", MediaKind::Image));

        // Returning an item to the front preserves order.
        inventory.push_front_batch(MediaKind::Image, [first, second].into_iter());
        assert_eq!(
            tree.name(inventory.next(KindFilter::All).unwrap().0),
            "hero1.png"
        );
        assert_eq!(
            tree.name(inventory.next(KindFilter::All).unwrap().0),
            "hero2.png"
        );

        // Once the active subtree is drained, normal text -> image order resumes.
        let (third, kind3) = inventory.next(KindFilter::All).unwrap();
        assert_eq!((tree.name(third), kind3), ("readme.md", MediaKind::Text));
        let (fourth, kind4) = inventory.next(KindFilter::All).unwrap();
        assert_eq!((tree.name(fourth), kind4), ("img1.png", MediaKind::Image));
    }
}
