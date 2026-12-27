//! Each file is visited at most once per session, one kind of media at a time.
use anyhow::Context as _;
use explorer::{Kind, NodeId, Tree, Viewer, is_binary_extension};
use std::collections::VecDeque;
use std::io::Read as _;
use std::ops::Range;
use std::path::Path;
use std::time::{Duration, Instant};

use super::Results;
use super::issues::{IssueSeverity, classify_issue, is_bundle_dir_name, is_routine_skip_reason};
use super::policy::FolderIndexPolicy;
use super::results::{KindCounts, MediaKind};

const ISSUE_LIMIT: usize = 8;

#[derive(Default)]
struct Group<'t> {
    pending: VecDeque<NodeId<'t>>,
    /// Taken from `pending`, and not yet recorded.
    in_flight: usize,
    indexed: usize,
    ignored: usize,
    failed: usize,
    errors: usize,
    warnings: usize,
    details: Vec<String>,
}

impl<'t> Group<'t> {
    fn take(&mut self) -> Option<NodeId<'t>> {
        let next = self.pending.pop_front()?;
        self.in_flight += 1;
        Some(next)
    }

    fn total(&self) -> usize {
        self.pending.len() + self.in_flight + self.indexed + self.ignored + self.failed
    }
}

#[derive(Default)]
pub(super) struct Inventory<'t> {
    images: Group<'t>,
    audio: Group<'t>,
    videos: Group<'t>,
    text: Group<'t>,
    excluded_count: usize,
    priority_range: Option<Range<usize>>,
    pub(super) unreadable: Vec<String>,
}

impl<'t> Inventory<'t> {
    /// Classifies every file under `top` for background indexing.
    ///
    /// Files with an explicit extension are classified in memory with zero
    /// filesystem opens, avoiding thousands of sequential round-trips on SMB
    /// and network mounts. Only extensionless files (such as `untitled` or
    /// `README`) open 12 header bytes to detect magic signatures, reporting
    /// progress via `on_scan` at most every 100 ms.
    pub(super) fn for_source(
        tree: &'t Tree,
        top: NodeId<'t>,
        store: &Path,
        policy: &FolderIndexPolicy,
        log: &super::Journal,
        cancel: &std::sync::atomic::AtomicBool,
        mut on_scan: impl FnMut(usize, usize),
    ) -> anyhow::Result<Self> {
        let excluded = explorer::canonical(store)?;
        if tree.abs_path(top).starts_with(&excluded) {
            return Ok(Self::default());
        }
        if !policy.any_kind_enabled() {
            return Ok(Self::default());
        }
        let skip = tree.find_abs(&excluded).map(|id| tree.subtree(id));
        let mut inventory = Self::default();
        let range = tree.subtree(top);
        let total_nodes = range.len();
        let mut visited = 0usize;
        let mut skip_until = 0usize;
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
            if id.index() < skip_until {
                if tree.kind(id) == Kind::File {
                    inventory.excluded_count += 1;
                }
                continue;
            }
            let kind = tree.kind(id);
            if kind != Kind::File && id != top {
                let rel = tree.path_from(top, id);
                if is_bundle_dir_name(tree.name(id)) || policy.is_excluded_rel(&rel) {
                    skip_until = skip_until.max(tree.subtree(id).end);
                    continue;
                }
            }
            if kind != Kind::File {
                if kind == Kind::Unreadable {
                    inventory.unreadable.push(tree.path_from(top, id));
                }
                continue;
            }
            let ext = tree.extension(id);
            if ext.eq_ignore_ascii_case("svg") || is_binary_extension(ext) {
                inventory.excluded_count += 1;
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
                    // Not readable now: tried again, and recorded, in turn.
                    log.processing(&path, || sniff(&path))?
                        .unwrap_or(MediaKind::Text)
                } else {
                    MediaKind::Text
                }
            } else {
                MediaKind::from_ext(ext)
            };
            if !policy.includes_kind(media) {
                inventory.excluded_count += 1;
                continue;
            }
            inventory.group(media).pending.push_back(id);
        }
        Ok(inventory)
    }

    fn group(&mut self, media: MediaKind) -> &mut Group<'t> {
        match media {
            MediaKind::Image => &mut self.images,
            MediaKind::Audio => &mut self.audio,
            MediaKind::Video => &mut self.videos,
            MediaKind::Text => &mut self.text,
        }
    }

    fn group_ref(&self, media: MediaKind) -> &Group<'t> {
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
        ids: impl DoubleEndedIterator<Item = NodeId<'t>>,
    ) {
        let group = self.group(media);
        for id in ids.rev() {
            group.pending.push_front(id);
            group.in_flight -= 1;
        }
    }

    /// Returns the highest-priority remaining media kind without removing any item.
    pub(super) fn peek_kind(&self) -> Option<MediaKind> {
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
        [
            MediaKind::Text,
            MediaKind::Audio,
            MediaKind::Image,
            MediaKind::Video,
        ]
        .into_iter()
        .find(|&media| !self.group_ref(media).pending.is_empty())
    }

    pub(super) fn record_file<T>(
        &mut self,
        media: MediaKind,
        outcome: anyhow::Result<T>,
        path: impl FnOnce() -> String,
    ) -> anyhow::Result<Option<T>> {
        let group = self.group(media);
        group.in_flight -= 1;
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
                let raw = format!("{error:#}");
                if is_routine_skip_reason(&raw) {
                    group.ignored += 1;
                    return Ok(None);
                }
                let (severity, _, summary) = classify_issue(media, &raw);
                group.failed += 1;
                match severity {
                    IssueSeverity::Error => group.errors += 1,
                    IssueSeverity::Warning => group.warnings += 1,
                }
                if group.details.len() < ISSUE_LIMIT {
                    group.details.push(format!("{} · {summary}", path()));
                }
                Ok(None)
            }
        }
    }

    fn next(&mut self) -> Option<(NodeId<'t>, MediaKind)> {
        let media = self.peek_kind()?;
        self.group(media).take().map(|id| (id, media))
    }

    /// Pops up to `limit` pending files of the highest-priority remaining kind
    /// so bulk indexing can batch homogeneous items across files.
    pub(super) fn next_batch(&mut self, limit: usize) -> Vec<(NodeId<'t>, MediaKind)> {
        let Some((first_id, media)) = self.next() else {
            return Vec::new();
        };
        let mut batch = Vec::with_capacity(limit.max(1));
        batch.push((first_id, media));
        let group = self.group(media);
        while batch.len() < limit {
            let Some(id) = group.take() else {
                break;
            };
            batch.push((id, media));
        }
        batch
    }

    pub(super) fn processing(&self, name: &str, bytes: usize, total: usize) -> Results {
        let mut counts = self.results();
        counts.complete = false;
        counts.active_file = Some(
            bytes
                .saturating_mul(100)
                .checked_div(total)
                .map_or_else(|| name.to_owned(), |percent| format!("{name} · {percent}%")),
        );
        counts
    }

    pub(super) fn results(&self) -> Results {
        let mut r = Results {
            excluded: self.excluded_count,
            ..Results::default()
        };
        for (kind, group) in [
            (MediaKind::Image, &self.images),
            (MediaKind::Audio, &self.audio),
            (MediaKind::Video, &self.videos),
            (MediaKind::Text, &self.text),
        ] {
            let group_total = group.total();
            let remaining = group.pending.len().saturating_add(group.in_flight);
            r.total += group_total;
            r.total_by_kind.add(kind, group_total);
            r.remaining_by_kind.add(kind, remaining);
            r.indexed += group.indexed;
            r.ignored += group.ignored;
            r.failed += group.failed;
            r.errors += group.errors;
            r.warnings += group.warnings;
            r.details.extend(
                group
                    .details
                    .iter()
                    .take(ISSUE_LIMIT - r.details.len())
                    .cloned(),
            );
        }
        r.complete = r.done() == r.total;
        r
    }
}

pub(crate) fn estimate_source_counts(
    tree: &Tree,
    root: &Path,
    store: &Path,
    policy: &FolderIndexPolicy,
) -> KindCounts {
    if !policy.enabled || !policy.any_kind_enabled() {
        return KindCounts::default();
    }
    let Some(top) = tree.find_abs(root) else {
        return KindCounts::default();
    };
    let excluded = explorer::canonical(store).ok();
    if excluded
        .as_deref()
        .is_some_and(|dir| tree.abs_path(top).starts_with(dir))
    {
        return KindCounts::default();
    }
    let skip = excluded
        .as_deref()
        .and_then(|dir| tree.find_abs(dir))
        .map(|id| tree.subtree(id));
    let mut counts = KindCounts::default();
    let range = tree.subtree(top);
    let mut skip_until = 0usize;
    for id in tree.ids().skip(range.start).take(range.len()) {
        if skip.as_ref().is_some_and(|r| r.contains(&id.index())) || id.index() < skip_until {
            continue;
        }
        let kind = tree.kind(id);
        if kind == Kind::Dir && id != top {
            let rel = tree.path_from(top, id);
            if is_bundle_dir_name(tree.name(id)) || policy.is_excluded_rel(&rel) {
                skip_until = skip_until.max(tree.subtree(id).end);
            }
            continue;
        }
        if kind != Kind::File {
            continue;
        }
        let ext = tree.extension(id);
        if ext.eq_ignore_ascii_case("svg") || is_binary_extension(ext) {
            continue;
        }
        let media = if ext.is_empty() {
            MediaKind::Text
        } else {
            MediaKind::from_ext(ext)
        };
        if policy.includes_kind(media) {
            counts.add(media, 1);
        }
    }
    counts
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
        Viewer::Markdown | Viewer::Code | Viewer::Pdf | Viewer::Unsupported => MediaKind::Text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The files under the root of `tree`, sorted by kind.
    fn inventory(tree: &Tree) -> Inventory<'_> {
        inventory_with_policy(tree, &FolderIndexPolicy::default())
    }

    fn inventory_with_policy<'t>(tree: &'t Tree, policy: &FolderIndexPolicy) -> Inventory<'t> {
        let store = tempfile::tempdir().unwrap();
        let cancel = std::sync::atomic::AtomicBool::new(false);
        super::super::Journal::run(store.path(), "test", None, &cancel, |log| {
            Inventory::for_source(
                tree,
                NodeId::ROOT,
                store.path(),
                policy,
                log,
                &cancel,
                |_, _| {},
            )
        })
        .unwrap()
    }

    #[test]
    fn files_without_an_extension_are_sorted_by_what_is_in_them() {
        let tmp = tempfile::tempdir().unwrap();
        for (name, head) in [
            ("untitled", &b"\xff\xd8\xff\xe0"[..]),
            ("clip", b"RIFF\x24\x00\x00\x00WAVE"),
            ("scene", b"\x1aE\xdf\xa3"),
            ("README", b"words"),
        ] {
            std::fs::write(tmp.path().join(name), head).unwrap();
        }
        let gone = tmp.path().join("gone");
        std::fs::write(&gone, "words").unwrap();
        let tree =
            explorer::scan(tmp.path(), explorer::ScanOptions::default(), &false.into()).unwrap();
        std::fs::remove_file(&gone).unwrap();
        let mut inventory = inventory(&tree);
        let mut sorted = Vec::new();
        while let Some((id, kind)) = inventory.next() {
            sorted.push((kind, tree.name(id).to_owned()));
        }
        let names = |kind| {
            let mut names: Vec<&str> = sorted
                .iter()
                .filter(|(of, _)| *of == kind)
                .map(|(_, name)| name.as_str())
                .collect();
            names.sort_unstable();
            names
        };
        assert_eq!(names(MediaKind::Image), ["untitled"]);
        assert_eq!(names(MediaKind::Audio), ["clip"]);
        assert_eq!(names(MediaKind::Video), ["scene"]);
        // One that cannot be read now has its turn, where it is accounted for.
        assert_eq!(names(MediaKind::Text), ["README", "gone"]);
    }

    #[test]
    fn a_file_being_worked_on_still_counts_in_the_total() {
        let tree = Tree::from_paths(&["a.png", "b.png", "c.png"]).unwrap();
        let mut inventory = inventory(&tree);
        let totals = |inventory: &Inventory<'_>| {
            let counts = inventory.results();
            (counts.indexed, counts.total, counts.complete)
        };
        let batch = inventory.next_batch(3);
        assert_eq!(totals(&inventory), (0, 3, false));
        let named = inventory.processing("a.png", 1, 2);
        assert_eq!(
            (named.total, named.active_file),
            (3, Some("a.png · 50%".into()))
        );
        inventory
            .record_file(MediaKind::Image, Ok(()), String::new)
            .unwrap();
        // The rest wait for another folder's turn to end.
        let rest = batch[1..].iter().map(|&(id, _)| id);
        inventory.push_front_batch(MediaKind::Image, rest);
        assert_eq!(totals(&inventory), (1, 3, false));
        while inventory.next().is_some() {
            inventory
                .record_file(MediaKind::Image, Ok(()), String::new)
                .unwrap();
        }
        assert_eq!(totals(&inventory), (3, 3, true));
    }

    #[test]
    fn a_database_failure_interrupts_the_pass_instead_of_skipping_the_source_file() {
        let tree = Tree::from_paths(&["valid.md"]).unwrap();
        let mut inventory = inventory(&tree);
        inventory.next().unwrap();
        let error = rusqlite::Connection::open_in_memory()
            .unwrap()
            .execute("DELETE FROM missing", [])
            .unwrap_err();
        let result =
            inventory.record_file::<()>(MediaKind::Text, Err(error.into()), || "valid.md".into());
        assert!(result.unwrap_err().is::<rusqlite::Error>());
        assert_eq!(inventory.results().failed, 0);
    }

    #[test]
    fn failures_of_every_kind_are_counted_and_their_details_bounded() {
        let images: Vec<_> = (0..12).map(|i| format!("image{i}.png")).collect();
        let mut paths: Vec<&str> = images.iter().map(String::as_str).collect();
        paths.extend(["notes.md", "outline.svg", "kick.wav"]);
        let tree = Tree::from_paths(&paths).unwrap();
        let mut inventory = inventory(&tree);
        while let Some((id, media)) = inventory.next() {
            assert!(!inventory.results().complete);
            inventory
                .record_file::<()>(media, Err(anyhow::anyhow!("unreadable")), || tree.path(id))
                .unwrap();
        }
        let all = inventory.results();
        assert!(all.complete);
        assert_eq!(
            (all.total, all.failed, all.details.len()),
            (14, 14, ISSUE_LIMIT)
        );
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
        let default_policy = FolderIndexPolicy::default();
        let inventory = super::super::Journal::run(&store, "test", None, &cancel, |log| {
            Inventory::for_source(
                &tree,
                NodeId::ROOT,
                &store,
                &default_policy,
                log,
                &cancel,
                |_, _| {},
            )
        })
        .unwrap();
        let results = inventory.results();
        assert_eq!(results.failed, 0);
        assert_eq!(results.total, 3);
        assert_eq!(inventory.images.pending.len(), 3);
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
        let mut inventory = inventory(&tree);
        let active_dir = tree
            .ids()
            .find(|id| tree.name(*id) == "c_active")
            .expect("c_active folder");
        inventory.prioritize_subtree(Some(tree.subtree(active_dir)));

        // Even though `a_notes/readme.md` is in the text queue, the active
        // subfolder's images are drained first.
        let (first, kind1) = inventory.next().unwrap();
        let (second, kind2) = inventory.next().unwrap();
        assert_eq!((tree.name(first), kind1), ("hero1.png", MediaKind::Image));
        assert_eq!((tree.name(second), kind2), ("hero2.png", MediaKind::Image));

        // Returning an item to the front preserves order.
        inventory.push_front_batch(MediaKind::Image, [first, second].into_iter());
        assert_eq!(tree.name(inventory.next().unwrap().0), "hero1.png");
        assert_eq!(tree.name(inventory.next().unwrap().0), "hero2.png");

        // Once the active subtree is drained, normal text -> image order resumes.
        let (third, kind3) = inventory.next().unwrap();
        assert_eq!((tree.name(third), kind3), ("readme.md", MediaKind::Text));
        let (fourth, kind4) = inventory.next().unwrap();
        assert_eq!((tree.name(fourth), kind4), ("img1.png", MediaKind::Image));
    }

    #[test]
    fn policy_filters_modalities_subfolders_and_app_bundles() {
        let tree = Tree::from_paths(&[
            "art/img1.png",
            "art/img1_settings.txt",
            "art/song.wav",
            "art/clip.mp4",
            "SteamLibrary/assets/sprite.png",
            "Game.app/Contents/Resources/icon.png",
            "Game.app/Contents/Info.plist",
        ])
        .unwrap();
        let mut policy = FolderIndexPolicy {
            enabled: true,
            images: true,
            audio: false,
            video: false,
            text: false,
            excluded_subfolders: Vec::new(),
        };
        assert!(policy.exclude_subfolder("SteamLibrary"));
        let mut inv = inventory_with_policy(&tree, &policy);
        let mut names = Vec::new();
        while let Some((id, kind)) = inv.next() {
            names.push((tree.path(id), kind));
            inv.record_file(kind, Ok(()), || tree.path(id)).unwrap();
        }
        assert_eq!(names, [("art/img1.png".to_owned(), MediaKind::Image)]);
        let results = inv.results();
        assert!(results.complete);
        assert_eq!(results.indexed, 1);
        assert_eq!(results.failed, 0);
        assert_eq!(results.excluded, 6);
    }

    #[test]
    fn routine_skips_count_as_ignored_while_real_failures_split_errors_and_warnings() {
        let tree = Tree::from_paths(&["empty.txt", "bin.dat", "bad.png", "locked.md"]).unwrap();
        let mut inv = inventory(&tree);
        while let Some((id, media)) = inv.next() {
            let name = tree.name(id);
            let err = match name {
                "empty.txt" => anyhow::anyhow!("Empty text file"),
                "bin.dat" => anyhow::anyhow!("Unsupported binary file"),
                "bad.png" => anyhow::anyhow!("Identify image format: unknown"),
                _ => anyhow::anyhow!("Permission denied (os error 13)"),
            };
            inv.record_file::<()>(media, Err(err), || name.to_owned())
                .unwrap();
        }
        let results = inv.results();
        assert!(results.complete);
        assert_eq!(results.ignored, 2);
        assert_eq!(results.failed, 2);
        assert_eq!(results.errors, 1);
        assert_eq!(results.warnings, 1);
        assert_eq!(results.details.len(), 2);
    }

    #[test]
    fn estimate_source_counts_respects_policy_bundles_and_binary_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let store = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("art")).unwrap();
        std::fs::create_dir_all(root.join("SteamLibrary")).unwrap();
        std::fs::create_dir_all(root.join("Game.app/Contents")).unwrap();
        for rel in [
            "art/one.png",
            "art/two.jpg",
            "art/track.wav",
            "art/clip.mp4",
            "art/notes.md",
            "art/vector.svg",
            "art/archive.zip",
            "SteamLibrary/ignored.png",
            "Game.app/Contents/icon.png",
        ] {
            std::fs::write(root.join(rel), b"x").unwrap();
        }
        let tree = explorer::scan(&root, explorer::ScanOptions::default(), &false.into()).unwrap();
        let mut policy = FolderIndexPolicy::default();
        assert!(policy.exclude_subfolder("SteamLibrary"));
        let all = estimate_source_counts(&tree, &root, store.path(), &policy);
        assert_eq!(all.get(MediaKind::Image), 2);
        assert_eq!(all.get(MediaKind::Audio), 1);
        assert_eq!(all.get(MediaKind::Video), 1);
        assert_eq!(all.get(MediaKind::Text), 1);
        assert_eq!(all.total(), 5);

        policy.audio = false;
        policy.video = false;
        let filtered = estimate_source_counts(&tree, &root, store.path(), &policy);
        assert_eq!(filtered.get(MediaKind::Image), 2);
        assert_eq!(filtered.get(MediaKind::Audio), 0);
        assert_eq!(filtered.get(MediaKind::Video), 0);
        assert_eq!(filtered.get(MediaKind::Text), 1);

        policy.enabled = false;
        assert!(estimate_source_counts(&tree, &root, store.path(), &policy).is_empty());
    }
}
