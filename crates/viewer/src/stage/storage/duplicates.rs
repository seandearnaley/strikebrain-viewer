//! Perceptual Near-Duplicates tab and inline side-by-side Compare Loupe inside
//! [`super::StorageView`] (`STR-67`).
//!
//! Runs zero-inference perceptual clustering over the active Storage scope's
//! cached SQLite vectors, honoring active sidebar kind/query filters. Redundant
//! copies can go to the Trash: only text is compared byte for byte first.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use explorer::{SizeMetric, format_size};
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, FontWeight, IntoElement, ObjectFit, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _, SvgRenderer,
    TestSupportExt as _, UniformListScrollHandle, Window, div, img, prelude::*, px, uniform_list,
};

use super::charts::ClearFilterFn;
use super::{IndexedFiles, NoFiles, StorageTab, StorageView, file_name, render_no_files};
use crate::menus::{REVEAL, REVEAL_SHORT};
use crate::row::file_icon;
use crate::search::MediaKind;
use crate::search::diff::is_as_indexed;
use crate::search::graph::{
    DuplicateGroup, DuplicateMember, DuplicateSensitivity, detect_near_duplicates,
};
use crate::search::slab::{CentroidItem, similarity_pct};
use crate::stage::Load;
use crate::stage::gallery::disk_cache::DiskCache;
use crate::stage::gallery::read::{self as thumb_read, Read as ThumbRead};
use crate::stage::gallery::thumbs::{Look, Reading, Thumbs};
use crate::stage::load::open_regular;
use crate::theme::TABULAR_FIGURES;

const LOUPE_THUMB_BYTES: usize = 16 * 1024 * 1024;
const LOUPE_THUMB_LOADS: usize = 4;
const DUP_ROW_HEIGHT: f32 = 54.0;
const COMPARE_CHUNK_BYTES: usize = 64 * 1024;

fn files_bytes_identical(a: &Path, b: &Path, expected_size: u64) -> bool {
    if a == b {
        return true;
    }
    let Ok(Some((mut file_a, meta_a))) = open_regular(a) else {
        return false;
    };
    let Ok(Some((mut file_b, meta_b))) = open_regular(b) else {
        return false;
    };
    if meta_a.len() != expected_size || meta_b.len() != expected_size {
        return false;
    }
    let mut buf_a = vec![0_u8; COMPARE_CHUNK_BYTES];
    let mut buf_b = vec![0_u8; COMPARE_CHUNK_BYTES];
    let mut remaining = expected_size;
    while remaining > 0 {
        let want = usize::try_from(remaining.min(COMPARE_CHUNK_BYTES as u64)).unwrap_or(0);
        if file_a.read_exact(&mut buf_a[..want]).is_err()
            || file_b.read_exact(&mut buf_b[..want]).is_err()
            || buf_a[..want] != buf_b[..want]
        {
            return false;
        }
        remaining -= want as u64;
    }
    let mut extra = [0_u8; 1];
    matches!(file_a.read(&mut extra), Ok(0)) && matches!(file_b.read(&mut extra), Ok(0))
}

#[cfg(unix)]
fn inode_key(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    (meta.nlink() > 1).then_some((meta.dev(), meta.ino()))
}

fn redundant_text_verified(keeper: &DuplicateMember, member: &DuplicateMember) -> bool {
    if keeper.kind != MediaKind::Text && member.kind != MediaKind::Text {
        return true;
    }
    member.size == keeper.size && files_bytes_identical(&keeper.path, &member.path, member.size)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DuplicatesKey {
    files: IndexedFiles,
    disk_rev: u64,
    sensitivity: DuplicateSensitivity,
    excluded: Vec<PathBuf>,
}

struct GroupsOnDisk {
    groups: Vec<DuplicateGroup>,
    modified_when_compared: HashMap<PathBuf, i64>,
    allocated_bytes: HashMap<PathBuf, u64>,
    hardlink_redundant: HashSet<PathBuf>,
}

impl GroupsOnDisk {
    /// The near-duplicates among the files that are on disk as they were
    /// indexed. Only members of a group are looked up.
    fn find(items: &[CentroidItem], threshold: f32, stop: &AtomicBool) -> Self {
        let mut groups = detect_near_duplicates(items, threshold, stop);
        let members: HashSet<&Path> = groups
            .iter()
            .flat_map(|group| &group.members)
            .map(|member| member.path.as_path())
            .collect();
        let on_disk: Vec<CentroidItem> = items
            .iter()
            .filter(|item| members.contains(item.path.as_path()))
            .take_while(|_| !stop.load(Ordering::Relaxed))
            .filter(|item| is_as_indexed(&item.path, item.size, item.modified))
            .cloned()
            .collect();
        if on_disk.len() < members.len() {
            groups = detect_near_duplicates(&on_disk, threshold, stop);
        }
        let mut allocated_bytes = HashMap::new();
        #[cfg(unix)]
        let mut hardlink_redundant = HashSet::new();
        #[cfg(not(unix))]
        let hardlink_redundant = HashSet::new();
        for group in &mut groups {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            if group.keeper.kind == MediaKind::Text {
                let keeper = group.keeper.clone();
                let mut reclaimable = 0_u64;
                for member in &mut group.members {
                    if member.is_redundant {
                        member.is_redundant = redundant_text_verified(&keeper, member);
                        if member.is_redundant {
                            reclaimable = reclaimable.saturating_add(member.size);
                        }
                    }
                }
                group.reclaimable_bytes = reclaimable;
            }
            #[cfg(unix)]
            let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
            for member in &group.members {
                if let Ok(meta) = std::fs::symlink_metadata(&member.path) {
                    allocated_bytes.insert(member.path.clone(), explorer::allocated_bytes(&meta));
                    #[cfg(unix)]
                    if let Some(inode) = inode_key(&meta)
                        && !seen_inodes.insert(inode)
                        && member.is_redundant
                    {
                        hardlink_redundant.insert(member.path.clone());
                    }
                }
            }
        }
        let modified = on_disk.into_iter().map(|item| (item.path, item.modified));
        Self {
            groups,
            modified_when_compared: modified.collect(),
            allocated_bytes,
            hardlink_redundant,
        }
    }
}

/// Owned state for the Perceptual Near-Duplicates tab inside [`StorageView`].
pub(super) struct DuplicatesState {
    pub(super) sensitivity: DuplicateSensitivity,
    pub(super) groups: Vec<DuplicateGroup>,
    modified_when_compared: Arc<HashMap<PathBuf, i64>>,
    allocated_bytes: HashMap<PathBuf, u64>,
    hardlink_redundant: HashSet<PathBuf>,
    no_files: Option<NoFiles>,
    pub(super) selected_group: usize,
    pub(super) selected_candidate: usize,
    pub(super) scroll: UniformListScrollHandle,
    key: Option<DuplicatesKey>,
    search: Option<Load>,
    thumbs: Thumbs,
    disk_cache: Option<Arc<DiskCache>>,
    thumb_loads: HashMap<Arc<Path>, Load>,
    svg: SvgRenderer,
}

impl DuplicatesState {
    pub(super) fn new(disk_cache: Option<Arc<DiskCache>>, svg: SvgRenderer) -> Self {
        Self {
            sensitivity: DuplicateSensitivity::default(),
            groups: Vec::new(),
            modified_when_compared: Arc::default(),
            allocated_bytes: HashMap::new(),
            hardlink_redundant: HashSet::new(),
            no_files: None,
            selected_group: 0,
            selected_candidate: 1,
            scroll: UniformListScrollHandle::new(),
            key: None,
            search: None,
            thumbs: Thumbs::with_budget(LOUPE_THUMB_BYTES),
            disk_cache,
            thumb_loads: HashMap::new(),
            svg,
        }
    }

    fn member_size(&self, member: &DuplicateMember, metric: SizeMetric) -> u64 {
        match metric {
            SizeMetric::Logical => member.size,
            SizeMetric::Allocated => self
                .allocated_bytes
                .get(&member.path)
                .copied()
                .unwrap_or(member.size),
        }
    }

    fn group_reclaimable(&self, group: &DuplicateGroup, metric: SizeMetric) -> u64 {
        group
            .redundant()
            .filter(|m| metric == SizeMetric::Logical || !self.hardlink_redundant.contains(&m.path))
            .fold(0_u64, |acc, m| {
                acc.saturating_add(self.member_size(m, metric))
            })
    }

    pub(super) fn summary(&self, metric: SizeMetric) -> (usize, usize, u64) {
        let mut redundant = 0usize;
        let mut reclaimable = 0u64;
        for group in &self.groups {
            redundant = redundant.saturating_add(group.redundant().count());
            reclaimable = reclaimable.saturating_add(self.group_reclaimable(group, metric));
        }
        (self.groups.len(), redundant, reclaimable)
    }
    pub(super) fn stop_search(&mut self) {
        if self.search.take().is_some() {
            self.key = None;
        }
    }

    pub(super) fn invalidate(&mut self) {
        self.stop_search();
        self.key = None;
    }

    pub(super) fn prune_paths(&mut self, removed: &[PathBuf], focused: Option<&mut usize>) -> bool {
        if removed.is_empty() || self.groups.is_empty() {
            return false;
        }
        let is_removed =
            |member: &DuplicateMember| removed.iter().any(|path| member.path.starts_with(path));
        if let Some(group) = self.groups.get(self.selected_group) {
            let before = group.members.iter().take(self.selected_candidate);
            self.selected_candidate -= before.filter(|member| is_removed(member)).count();
        }
        let mut gone = Vec::new();
        let mut keeper_removed = false;
        let mut next = 0;
        self.groups.retain_mut(|group| {
            let ix = next;
            next += 1;
            let before = group.members.len();
            group.members.retain(|member| !is_removed(member));
            if group.members.len() == before {
                return true;
            }
            let compares = group.members.len() > 1;
            let has_keeper = group.members.iter().any(|member| member.is_keeper);
            keeper_removed |= compares && !has_keeper;
            if !compares || !has_keeper {
                gone.push(ix);
                return false;
            }
            group.reclaimable_bytes = group
                .redundant()
                .fold(0_u64, |acc, member| acc.saturating_add(member.size));
            true
        });
        let last = self.groups.len().saturating_sub(1);
        let now = |was: usize| (was - gone.iter().filter(|&&ix| ix < was).count()).min(last);
        self.selected_group = now(self.selected_group);
        if let Some(focused) = focused {
            *focused = now(*focused);
        }
        let reviewed = self.groups.get(self.selected_group);
        let copies = reviewed.map_or(1, |group| group.members.len() - 1);
        self.selected_candidate = self.selected_candidate.clamp(1, copies);
        keeper_removed
    }

    #[cfg(test)]
    pub(super) fn search_stop(&self) -> Option<Arc<AtomicBool>> {
        self.search.as_ref().map(|search| Arc::clone(&search.stop))
    }

    pub(super) fn drain_thumbs(&mut self) -> Vec<Arc<gpui_kit::RenderImage>> {
        self.thumb_loads.clear();
        self.thumbs.drain()
    }

    pub(super) fn stop_thumbs_except(&self, wanted: &[&Path]) {
        for (path, load) in &self.thumb_loads {
            if !wanted.contains(&path.as_ref()) {
                load.stop.store(true, Ordering::Relaxed);
            }
        }
    }
}

impl StorageView {
    pub(super) fn ensure_duplicates_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(files) = self.indexed_files(cx) else {
            return;
        };
        let sensitivity = self.duplicates.sensitivity;
        let key = DuplicatesKey {
            files,
            disk_rev: self.disk_rev,
            sensitivity,
            excluded: self.applied_deleted.clone(),
        };
        let was = self.duplicates.key.as_ref();
        if was == Some(&key) {
            return;
        }
        // Groups of other files, or by another measure, are not this tab's:
        // "Check All Redundant" acts on what it holds.
        if !was.is_some_and(|was| was.sensitivity == sensitivity && key.files.is_newer(&was.files))
        {
            self.duplicates.groups.clear();
            self.duplicates.no_files = None;
            self.duplicates.invalidate();
            self.focused_index = None;
        } else if self.duplicates.search.is_some() {
            return;
        }
        if self.waits_to_sort() {
            return;
        }
        let report = self.report().cloned();
        self.duplicates.key = Some(key.clone());
        self.duplicates.search = Some(self.search_index(
            move |store, stop| {
                let mut items = key.files.load(store, report.as_deref())?;
                if !key.excluded.is_empty() {
                    items.retain(|item| {
                        !key.excluded
                            .iter()
                            .any(|r| item.path == *r || item.path.starts_with(r))
                    });
                }
                Ok(GroupsOnDisk::find(&items, sensitivity.threshold(), stop))
            },
            |this, found, _| {
                this.duplicates.search = None;
                this.install_duplicates(found);
            },
            cx,
        ));
    }

    /// Shows the groups `found`, the one being reviewed still selected if it
    /// is among them.
    fn install_duplicates(&mut self, found: Result<GroupsOnDisk, NoFiles>) {
        let duplicates = &mut self.duplicates;
        duplicates.no_files = found.as_ref().err().copied();
        let (groups, modified, allocated, hardlinks) = found.map_or_else(
            |_| (Vec::new(), HashMap::new(), HashMap::new(), HashSet::new()),
            |found| {
                (
                    found.groups,
                    found.modified_when_compared,
                    found.allocated_bytes,
                    found.hardlink_redundant,
                )
            },
        );
        let was = duplicates.groups.get(duplicates.selected_group);
        let found = was.and_then(|was| {
            let keeper = &was.keeper.path;
            groups.iter().position(|group| group.keeper.path == *keeper)
        });
        let copy = was.zip(found).and_then(|(was, ix)| {
            let copy = &was.members.get(duplicates.selected_candidate)?.path;
            let mut members = groups[ix].members.iter();
            members.position(|member| member.path == *copy)
        });
        duplicates.groups = groups;
        duplicates.modified_when_compared = Arc::new(modified);
        duplicates.allocated_bytes = allocated;
        duplicates.hardlink_redundant = hardlinks;
        duplicates.selected_candidate = copy.unwrap_or(1);
        duplicates.selected_group = found.unwrap_or_default();
        if duplicates.prune_paths(&self.applied_deleted, None) {
            duplicates.key = None;
        }
        if self.tab == StorageTab::Duplicates {
            self.focused_index = self
                .focused_index
                .and(found)
                .filter(|&ix| ix < self.duplicates.groups.len());
        }
    }

    /// Ticks what the keepers of `groups` stand for, where the keeper and the
    /// file are both still on disk as they were compared and the sidebar
    /// lists the keeper.
    fn check_redundant(&self, groups: Vec<DuplicateGroup>, cx: &Context<Self>) {
        let modified = Arc::clone(&self.duplicates.modified_when_compared);
        cx.spawn(async move |this, cx| {
            let asked: usize = groups.iter().map(|group| group.redundant().count()).sum();
            let kept = cx
                .background_spawn(async move {
                    let holds = |member: &DuplicateMember| {
                        let modified = modified.get(&member.path);
                        modified.is_some_and(|at| is_as_indexed(&member.path, member.size, *at))
                    };
                    let kept = groups.into_iter().filter(|group| holds(&group.keeper));
                    kept.map(|group| {
                        let redundant = group.redundant().filter(|member| {
                            holds(member) && redundant_text_verified(&group.keeper, member)
                        });
                        let redundant = redundant.map(|member| member.path.clone());
                        (group.keeper.path.clone(), redundant.collect())
                    })
                    .collect::<Vec<(PathBuf, Vec<PathBuf>)>>()
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if kept.iter().map(|(_, files)| files.len()).sum::<usize>() < asked {
                    this.disk_rev += 1;
                    cx.notify();
                }
                this.state.update(cx, |state, cx| {
                    let Some(tree) = state.explorer().map(explorer::Explorer::tree) else {
                        return;
                    };
                    let listed = kept.into_iter().filter(|(keeper, _)| {
                        tree.find_abs(keeper).is_some() && !state.is_path_deleted(keeper)
                    });
                    let redundant: Vec<PathBuf> = listed.flat_map(|(_, files)| files).collect();
                    state.check_paths_in_folder(&redundant, cx);
                });
            });
        })
        .detach();
    }

    fn trash_redundant(&self, groups: Vec<DuplicateGroup>, cx: &Context<Self>) {
        let pairs: Vec<(DuplicateMember, Vec<DuplicateMember>)> = groups
            .into_iter()
            .map(|group| {
                let redundant = group.redundant().cloned().collect();
                (group.keeper, redundant)
            })
            .collect();
        self.trash_verified_candidates(pairs, cx);
    }

    fn trash_verified_candidates(
        &self,
        pairs: Vec<(DuplicateMember, Vec<DuplicateMember>)>,
        cx: &Context<Self>,
    ) {
        let modified = Arc::clone(&self.duplicates.modified_when_compared);
        cx.spawn(async move |this, cx| {
            let asked: usize = pairs.iter().map(|(_, files)| files.len()).sum();
            let kept = cx
                .background_spawn(async move {
                    let holds = |member: &DuplicateMember| {
                        let modified = modified.get(&member.path);
                        modified.is_some_and(|at| is_as_indexed(&member.path, member.size, *at))
                    };
                    pairs
                        .into_iter()
                        .filter(|(keeper, _)| holds(keeper))
                        .map(|(keeper, candidates)| {
                            let verified = candidates
                                .into_iter()
                                .filter(|member| {
                                    holds(member) && redundant_text_verified(&keeper, member)
                                })
                                .map(|member| member.path)
                                .collect();
                            (keeper.path, verified)
                        })
                        .collect::<Vec<(PathBuf, Vec<PathBuf>)>>()
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if kept.iter().map(|(_, files)| files.len()).sum::<usize>() < asked {
                    this.disk_rev += 1;
                    cx.notify();
                }
                this.state.update(cx, |state, cx| {
                    let Some(tree) = state.explorer().map(explorer::Explorer::tree) else {
                        return;
                    };
                    let listed = kept.into_iter().filter(|(keeper, _)| {
                        tree.find_abs(keeper).is_some() && !state.is_path_deleted(keeper)
                    });
                    let redundant: Vec<PathBuf> = listed.flat_map(|(_, files)| files).collect();
                    if !redundant.is_empty() {
                        crate::state::AppState::request_file_op(
                            crate::state::FileOpRequest::Trash(redundant),
                            cx,
                        );
                    }
                });
            });
        })
        .detach();
    }

    pub(super) fn set_duplicate_sensitivity(
        &mut self,
        sensitivity: DuplicateSensitivity,
        cx: &mut Context<Self>,
    ) {
        if self.duplicates.sensitivity != sensitivity {
            self.duplicates.sensitivity = sensitivity;
            cx.notify();
        }
    }

    pub(super) fn render_duplicates_controls(&self, cx: &Context<Self>) -> impl IntoElement {
        let current = self.duplicates.sensitivity;
        h_flex().gap_2().items_center().child(
            ButtonGroup::new("duplicates-sensitivity")
                .xsmall()
                .compact()
                .children(
                    [
                        ("dup-sens-strict", DuplicateSensitivity::Strict),
                        ("dup-sens-balanced", DuplicateSensitivity::Balanced),
                        ("dup-sens-broad", DuplicateSensitivity::Broad),
                    ]
                    .map(|(id, sens)| {
                        Button::new(id)
                            .label(sens.label())
                            .selected(current == sens)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_duplicate_sensitivity(sens, cx);
                            }))
                    }),
                ),
        )
    }

    pub(super) fn render_duplicates_tab(
        &mut self,
        on_clear_filter: ClearFilterFn,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(why) = self.duplicates.no_files {
            return render_no_files(why, "No indexed files in this folder", on_clear_filter, cx);
        }
        if self.duplicates.groups.is_empty() {
            let searches = self.duplicates.search.is_some() || self.waits_to_sort();
            return if searches {
                render_duplicates_loading(cx)
            } else {
                render_duplicates_empty(cx)
            };
        }

        let (group_count, redundant_count, reclaimable) = self.duplicates.summary(self.metric);
        let selected_ix = self
            .duplicates
            .selected_group
            .min(self.duplicates.groups.len() - 1);
        self.duplicates.selected_group = selected_ix;
        let active_group = self.duplicates.groups[selected_ix].clone();
        let candidate_ix = self
            .duplicates
            .selected_candidate
            .clamp(1, active_group.members.len().saturating_sub(1));
        self.duplicates.selected_candidate = candidate_ix;

        let candidate = active_group.members.get(candidate_ix);
        let compared: Vec<&Path> = std::iter::once(&active_group.keeper)
            .chain(candidate)
            .map(|member| member.path.as_path())
            .collect();
        self.duplicates.stop_thumbs_except(&compared);
        for path in compared {
            self.load_loupe_thumb(path, window, cx);
        }

        let summary_strip =
            Self::render_duplicates_summary(group_count, redundant_count, reclaimable, cx);
        let list = self.render_duplicate_group_list(cx);
        let loupe = self.render_compare_loupe(&active_group, candidate_ix, cx);
        let border = cx.theme().border.opacity(0.6);

        v_flex()
            .id("storage-duplicates")
            .test_support()
            .size_full()
            .child(summary_strip)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        div()
                            .id("duplicates-list")
                            .test_support()
                            .w(gpui_kit::relative(0.42))
                            .min_w(px(240.))
                            .h_full()
                            .border_r_1()
                            .border_color(border)
                            .child(list),
                    )
                    .child(
                        div()
                            .id("duplicates-loupe")
                            .test_support()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(loupe),
                    ),
            )
            .into_any_element()
    }

    fn render_duplicate_group_list(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let count = self.duplicates.groups.len();
        let scroll = self.duplicates.scroll.clone();
        let entity = cx.entity();
        div()
            .relative()
            .size_full()
            .child(
                uniform_list("duplicate-groups-rows", count, move |range, _, cx| {
                    entity.read(cx).render_duplicate_rows(range, &entity, cx)
                })
                .track_scroll(&scroll)
                .size_full(),
            )
            .vertical_scrollbar(&scroll)
    }

    fn render_duplicate_rows(
        &self,
        range: std::ops::Range<usize>,
        entity: &gpui_kit::Entity<Self>,
        cx: &App,
    ) -> Vec<AnyElement> {
        let theme = cx.theme();
        let selected_ix = self.duplicates.selected_group;
        range
            .filter_map(|ix| {
                let group = self.duplicates.groups.get(ix)?;
                let name = file_name(&group.keeper.path);
                let ext = file_ext(&group.keeper.path);
                let selected = ix == selected_ix;
                let row_entity = entity.clone();
                let pct = similarity_pct(group.avg_similarity);
                let count_badge: SharedString = format!("×{}", group.members.len()).into();
                let reclaimable = self.duplicates.group_reclaimable(group, self.metric);
                let meta: SharedString =
                    format!("{pct}% match · {} reclaimable", format_size(reclaimable)).into();
                let hover = theme
                    .accent
                    .opacity(if theme.is_dark() { 0.45 } else { 0.55 });
                Some(
                    h_flex()
                        .id(("duplicate-group", ix))
                        .test_support()
                        .role(Role::ListItem)
                        .aria_label(name.clone())
                        .aria_selected(selected)
                        .w_full()
                        .h(px(DUP_ROW_HEIGHT))
                        .px_3()
                        .gap_2p5()
                        .items_center()
                        .border_b_1()
                        .border_color(theme.border.opacity(0.5))
                        .cursor_pointer()
                        .when(selected, |row| row.bg(theme.accent))
                        .when(!selected, |row| row.hover(move |s| s.bg(hover)))
                        .on_click(move |_, _, cx| {
                            row_entity.update(cx, |this, cx| {
                                // The keys go on from here.
                                this.focused_index = Some(ix);
                                this.duplicates.selected_group = ix;
                                this.duplicates.selected_candidate = 1;
                                cx.notify();
                            });
                        })
                        .child(
                            Icon::new(file_icon(&ext))
                                .size_4()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .gap_0p5()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .truncate()
                                        .text_color(theme.foreground)
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.))
                                        .font_features(TABULAR_FIGURES.clone())
                                        .truncate()
                                        .text_color(theme.muted_foreground)
                                        .child(meta),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_1p5()
                                .py_0p5()
                                .rounded_full()
                                .bg(theme.warning.opacity(0.16))
                                .font_family(theme.mono_font_family.clone())
                                .font_features(TABULAR_FIGURES.clone())
                                .text_size(px(10.))
                                .text_color(theme.warning)
                                .child(count_badge),
                        )
                        .into_any_element(),
                )
            })
            .collect()
    }

    fn render_compare_loupe(
        &mut self,
        group: &DuplicateGroup,
        candidate_ix: usize,
        cx: &Context<Self>,
    ) -> AnyElement {
        let root = self.scan_root.as_deref();
        let keeper_look = self
            .duplicates
            .thumbs
            .get(&Arc::<Path>::from(group.keeper.path.as_path()));
        let candidate = group.members.get(candidate_ix).unwrap_or(&group.keeper);
        let cand_look = self
            .duplicates
            .thumbs
            .get(&Arc::<Path>::from(candidate.path.as_path()));

        let candidate_tabs = (group.members.len() > 2).then(|| {
            h_flex()
                .flex_shrink_0()
                .w_full()
                .flex_wrap()
                .gap_1()
                .children(group.members.iter().enumerate().skip(1).map(|(m_ix, m)| {
                    let label = file_name(&m.path);
                    Button::new(("dup-candidate", m_ix))
                        .xsmall()
                        .outline()
                        .selected(m_ix == candidate_ix)
                        .label(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.duplicates.selected_candidate = m_ix;
                            cx.notify();
                        }))
                }))
        });

        let keeper_size = self.duplicates.member_size(&group.keeper, self.metric);
        let cand_size = self.duplicates.member_size(candidate, self.metric);
        let cand_hardlink = self.metric == SizeMetric::Allocated
            && self.duplicates.hardlink_redundant.contains(&candidate.path);
        let keeper_card = Self::render_loupe_card(
            "loupe-keeper",
            &group.keeper,
            keeper_size,
            false,
            keeper_look,
            root,
            None,
            None,
            cx,
        );
        let candidate_card = Self::render_loupe_card(
            "loupe-candidate",
            candidate,
            cand_size,
            cand_hardlink,
            cand_look,
            root,
            Some(group),
            Some(keeper_size),
            cx,
        );

        v_flex()
            .size_full()
            .p_3()
            .gap_2p5()
            .children(candidate_tabs)
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap_3()
                    .child(keeper_card)
                    .child(candidate_card),
            )
            .into_any_element()
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "renders one side of the duplicate compare loupe with resolved metric size"
    )]
    fn render_loupe_card(
        id: &'static str,
        member: &DuplicateMember,
        display_size: u64,
        is_hardlink: bool,
        look: Option<Look>,
        root: Option<&Path>,
        candidate_of: Option<&DuplicateGroup>,
        keeper_size: Option<u64>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let name = file_name(&member.path);
        let ext = file_ext(&member.path);
        let rel = root
            .and_then(|r| member.path.strip_prefix(r).ok())
            .map_or_else(
                || member.path.display().to_string(),
                |p| p.display().to_string(),
            );
        let badge_text = loupe_badge_text(member);
        let badge_color = if member.is_keeper {
            theme.primary
        } else {
            theme.warning
        };
        let size_line = loupe_size_line(display_size, is_hardlink, &ext, keeper_size);
        let actions = render_loupe_actions(member, candidate_of, cx);

        v_flex()
            .id(id)
            .test_support()
            .role(Role::Group)
            .aria_label(name.clone())
            .flex_1()
            .min_w_0()
            .h_full()
            .p_2p5()
            .gap_2()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(if member.is_keeper {
                theme.primary.opacity(0.45)
            } else {
                theme.border
            })
            .bg(theme
                .sidebar
                .opacity(if theme.is_dark() { 0.35 } else { 0.45 }))
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .px_2()
                            .py_0p5()
                            .rounded_full()
                            .bg(badge_color.opacity(0.16))
                            .font_features(TABULAR_FIGURES.clone())
                            .text_size(px(10.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(badge_color)
                            .child(badge_text),
                    ),
            )
            .child(render_loupe_preview(look, &ext, cx))
            .child(
                v_flex()
                    .gap_0p5()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .truncate()
                            .text_color(theme.foreground)
                            .child(name),
                    )
                    .child(
                        div()
                            .text_size(px(10.))
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(rel),
                    )
                    .child(
                        div()
                            .font_family(theme.mono_font_family.clone())
                            .font_features(TABULAR_FIGURES.clone())
                            .text_size(px(10.))
                            .text_color(theme.muted_foreground)
                            .child(size_line),
                    ),
            )
            .child(actions)
            .into_any_element()
    }

    fn load_loupe_thumb(&mut self, path: &Path, window: &Window, cx: &mut Context<Self>) {
        if !path.is_absolute() || self.duplicates.thumb_loads.len() >= LOUPE_THUMB_LOADS {
            return;
        }
        let path_arc: Arc<Path> = path.into();
        if self.duplicates.thumb_loads.contains_key(&path_arc) {
            return;
        }
        let scale = window.scale_factor().max(1.0);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "loupe preview box is positive device pixels"
        )]
        let fit = ((320.0 * scale).ceil() as u32, (220.0 * scale).ceil() as u32);
        let tree_gen = self.state.read(cx).staged().0;
        let Some(Reading { held }) = self.duplicates.thumbs.wants(&path_arc, tree_gen, fit) else {
            return;
        };
        let name = file_name(path);
        let svg = self.duplicates.svg.clone();
        let disk_cache = self.duplicates.disk_cache.clone();
        let (key, read_path) = (Arc::clone(&path_arc), Arc::clone(&path_arc));
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::clone(&stop);
        let task = cx.spawn_in(window, async move |this, cx| {
            let read = cx
                .background_spawn(async move {
                    thumb_read::read(
                        &read_path,
                        &name,
                        held,
                        fit,
                        &svg,
                        disk_cache.as_deref(),
                        &read_stop,
                    )
                })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.loupe_thumb_landed(path_arc, read, fit, tree_gen, window, cx);
            })
        });
        self.duplicates
            .thumb_loads
            .insert(key, Load { _task: task, stop });
    }

    fn loupe_thumb_landed(
        &mut self,
        path: Arc<Path>,
        read: ThumbRead,
        fit: (u32, u32),
        tree: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.duplicates.thumb_loads.remove(&path);
        for image in self.duplicates.thumbs.insert(path, read, fit, tree) {
            cx.drop_image(image, Some(window));
        }
        cx.notify();
    }
    fn render_duplicates_summary(
        group_count: usize,
        redundant_count: usize,
        reclaimable: u64,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let summary_text: SharedString = format!(
            "{} · {} redundant · {} reclaimable",
            crate::explorer_panel::counted(group_count as u64, "group"),
            crate::explorer_panel::grouped(redundant_count),
            format_size(reclaimable),
        )
        .into();
        h_flex()
            .id("duplicates-summary")
            .test_support()
            .role(Role::Status)
            .aria_label(summary_text.clone())
            .flex_shrink_0()
            .w_full()
            .px_3()
            .py_1p5()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border.opacity(0.6))
            .bg(theme
                .sidebar
                .opacity(if theme.is_dark() { 0.3 } else { 0.4 }))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_features(TABULAR_FIGURES.clone())
                    .text_color(theme.muted_foreground)
                    .child(summary_text),
            )
            .when(redundant_count > 0, |bar| {
                bar.child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_1p5()
                        .items_center()
                        .child(
                            Button::new("duplicates-check-all")
                                .xsmall()
                                .outline()
                                .icon(Icons::Copy)
                                .label("Check All Redundant")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.check_redundant(this.duplicates.groups.clone(), cx);
                                })),
                        )
                        .child(
                            Button::new("duplicates-trash-all")
                                .xsmall()
                                .danger()
                                .icon(Icons::Trash)
                                .label("Trash Redundant")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.trash_redundant(this.duplicates.groups.clone(), cx);
                                })),
                        ),
                )
            })
    }
}

fn render_duplicates_loading(cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .id("storage-duplicates")
        .test_support()
        .size_full()
        .flex()
        .items_center()
        .justify_center()
        .child(Spinner::new().small().color(theme.primary))
        .into_any_element()
}

fn render_duplicates_empty(cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .id("storage-duplicates")
        .test_support()
        .size_full()
        .flex()
        .child(
            div()
                .id("duplicates-empty")
                .test_support()
                .size_full()
                .flex()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(
                                        Icon::new(Icons::Copy)
                                            .size_4()
                                            .text_color(theme.muted_foreground),
                                    ),
                            )
                            .title(EmptyTitle::new().child("No near-duplicates found")),
                    ),
                ),
        )
        .into_any_element()
}

fn loupe_badge_text(member: &DuplicateMember) -> SharedString {
    if member.is_keeper {
        "Keeper".into()
    } else {
        format!("{}% match", similarity_pct(member.similarity_to_keeper)).into()
    }
}

fn loupe_size_line(
    display_size: u64,
    is_hardlink: bool,
    ext: &str,
    keeper_size: Option<u64>,
) -> SharedString {
    let ext_upper = if ext.is_empty() {
        "FILE".to_owned()
    } else {
        ext.to_uppercase()
    };
    if is_hardlink {
        return format!("{ext_upper} · {} (Hard link)", format_size(display_size)).into();
    }
    if let Some(keeper_size) = keeper_size {
        let delta = match display_size.cmp(&keeper_size) {
            std::cmp::Ordering::Less => {
                format!("−{}", format_size(keeper_size - display_size))
            }
            std::cmp::Ordering::Greater => {
                format!("+{}", format_size(display_size - keeper_size))
            }
            std::cmp::Ordering::Equal => "Same size".to_owned(),
        };
        format!("{ext_upper} · {} ({delta})", format_size(display_size)).into()
    } else {
        format!("{ext_upper} · {}", format_size(display_size)).into()
    }
}

fn render_loupe_actions(
    member: &DuplicateMember,
    candidate_of: Option<&DuplicateGroup>,
    cx: &Context<StorageView>,
) -> impl IntoElement + use<> {
    let open_path = member.path.clone();
    let reveal_path = member.path.clone();
    let open_id: &'static str = if member.is_keeper {
        "loupe-keeper-open"
    } else {
        "loupe-candidate-open"
    };
    let reveal_id: &'static str = if member.is_keeper {
        "loupe-keeper-reveal"
    } else {
        "loupe-candidate-reveal"
    };
    let is_candidate = !member.is_keeper && candidate_of.is_some();
    h_flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(
            Button::new(open_id)
                .xsmall()
                .compact()
                .outline()
                .label("Open")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_file(&open_path, cx);
                })),
        )
        .when_some(
            candidate_of
                .filter(|group| group.redundant().next().is_some())
                .cloned(),
            |row, group| {
                let trash_keeper = group.keeper.clone();
                let trash_member = member.clone();
                row.child(
                    Button::new("loupe-check-redundant")
                        .xsmall()
                        .compact()
                        .primary()
                        .label("Check")
                        .tooltip("Check Redundant")
                        .accessibility_label("Check Redundant")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.check_redundant(vec![group.clone()], cx);
                        })),
                )
                .when(!member.is_keeper && member.is_redundant, |row| {
                    row.child(
                        Button::new("loupe-trash-candidate")
                            .xsmall()
                            .compact()
                            .danger()
                            .icon(Icons::Trash)
                            .label("Trash")
                            .tooltip("Move to Trash")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.trash_verified_candidates(
                                    vec![(trash_keeper.clone(), vec![trash_member.clone()])],
                                    cx,
                                );
                            })),
                    )
                })
            },
        )
        .child(
            Button::new(reveal_id)
                .xsmall()
                .compact()
                .ghost()
                .icon(Icons::FolderOpen)
                .when(!is_candidate, |btn| btn.label(REVEAL_SHORT))
                .tooltip(REVEAL)
                .accessibility_label(REVEAL)
                .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
        )
}

fn render_loupe_preview(look: Option<Look>, ext: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let inner = match look {
        Some(Look::Picture(image) | Look::Audio { image, .. }) => div()
            .size_full()
            .p_2()
            .flex()
            .items_center()
            .justify_center()
            .child(img(image).size_full().object_fit(ObjectFit::ScaleDown))
            .into_any_element(),
        Some(Look::Video { frames, .. }) if !frames.is_empty() => div()
            .size_full()
            .bg(crate::theme::video_backdrop())
            .flex()
            .items_center()
            .justify_center()
            .child(
                img(Arc::clone(&frames[0]))
                    .size_full()
                    .object_fit(ObjectFit::Contain),
            )
            .into_any_element(),
        Some(Look::Text(head)) => div()
            .size_full()
            .p_2()
            .overflow_hidden()
            .font_family(theme.mono_font_family.clone())
            .text_size(px(10.))
            .line_height(px(14.))
            .text_color(theme.foreground)
            .child(head)
            .into_any_element(),
        _ => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(file_icon(ext))
                    .size_8()
                    .text_color(theme.muted_foreground),
            )
            .into_any_element(),
    };
    div()
        .flex_1()
        .min_h(px(120.))
        .w_full()
        .overflow_hidden()
        .rounded(theme.radius)
        .bg(theme.muted)
        .child(inner)
        .into_any_element()
}

fn file_ext(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .map_or_default(str::to_lowercase)
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, Context, ElementId, TestAppContext};
    use std::sync::atomic::Ordering;

    use crate::commands::params::StorageTabArg;
    use crate::stage::storage::StorageView;
    use crate::stage::storage::tests::Dashboard;
    use crate::state::{DeleteVerb, FileOpRequest};
    use crate::testing::{Indexed, along, node_at, picture_larger_as_png_than_as_jpeg};
    use crate::{FolderLayout, Session, StageView};

    fn two_pairs(cx: &mut TestAppContext) -> Dashboard {
        let dashboard = Dashboard::open(
            cx,
            &[
                ("shot_0.png", along(0, 1, 1.0)),
                ("shot_1.jpg", along(0, 1, 0.99)),
                ("wave_0.png", along(2, 3, 1.0)),
                ("wave_1.jpg", along(2, 3, 0.99)),
            ],
        );
        dashboard.click_tab(cx, 3);
        dashboard
    }

    fn four_pairs(cx: &mut TestAppContext) -> Dashboard {
        let names: Vec<[String; 2]> = (0..4)
            .map(|pair| [format!("pair_{pair}_a.png"), format!("pair_{pair}_b.jpg")])
            .collect();
        let files: Vec<_> = names
            .iter()
            .enumerate()
            .flat_map(|(pair, [keeper, copy])| {
                [(keeper, 1.0), (copy, 0.99)]
                    .map(|(name, share)| (name.as_str(), along(2 * pair, 2 * pair + 1, share)))
            })
            .collect();
        let dashboard = Dashboard::open(cx, &files);
        dashboard.click_tab(cx, 3);
        dashboard
    }

    fn check_all(dashboard: &Dashboard, cx: &mut TestAppContext) -> [bool; 2] {
        dashboard.click(cx, "duplicates-check-all");
        ["shot_1.jpg", "wave_1.jpg"].map(|name| dashboard.is_ticked(cx, name))
    }

    #[gpui_kit::test]
    fn the_last_copy_is_not_redundant_once_its_keeper_is_gone(cx: &mut TestAppContext) {
        let dashboard = two_pairs(cx);
        std::fs::remove_file(dashboard.files.root.join("shot_0.png")).unwrap();
        dashboard.state(cx, crate::AppState::refresh);
        cx.run_until_parked();
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 1, "one pair is left");
        });
        assert_eq!(check_all(&dashboard, cx), [false, true]);
    }

    #[gpui_kit::test]
    fn no_copy_is_trashed_once_its_keeper_is_on_its_way_out(cx: &mut TestAppContext) {
        let dashboard = two_pairs(cx);
        let asked = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let state = cx.read_entity(&dashboard.view, |view, _| view.state().clone());
        let seen = std::rc::Rc::clone(&asked);
        cx.update(|cx| {
            cx.subscribe(&state, move |_, request: &FileOpRequest, _| {
                if let FileOpRequest::Trash(paths) = request {
                    seen.borrow_mut().extend(paths.iter().cloned());
                }
            })
            .detach();
        });
        dashboard.update(cx, |storage, cx| {
            storage.trash_redundant(storage.duplicates.groups.clone(), cx);
        });
        let keeper = dashboard.files.root.join("shot_0.png");
        dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![keeper], DeleteVerb::Trash, cx);
        });
        cx.run_until_parked();
        assert_eq!(
            asked.borrow().as_slice(),
            [dashboard.files.root.join("wave_1.jpg")]
        );
    }

    #[gpui_kit::test]
    fn trashing_copies_one_by_one_keeps_the_place_in_the_review(cx: &mut TestAppContext) {
        let dashboard = four_pairs(cx);
        let reviewed = |cx: &mut TestAppContext| {
            dashboard.update(cx, |storage, _| {
                let duplicates = &storage.duplicates;
                let group = duplicates.groups.get(duplicates.selected_group)?;
                Some(group.keeper.path.clone())
            })
        };
        let (copy, next) = dashboard.update(cx, |storage, _| {
            storage.duplicates.selected_group = 1;
            let groups = &storage.duplicates.groups;
            assert_eq!(groups.len(), 4);
            let copy = groups[1].redundant().next().unwrap().path.clone();
            (copy, groups[2].keeper.path.clone())
        });
        let op = dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![copy.clone()], DeleteVerb::Trash, cx)
        });
        dashboard.draw(cx);
        assert_eq!(reviewed(cx).as_ref(), Some(&next), "as the delete begins");
        dashboard.settle(cx);
        assert_eq!(reviewed(cx).as_ref(), Some(&next), "searched again");

        std::fs::remove_file(&copy).unwrap();
        dashboard.state(cx, |state, cx| {
            state.commit_optimistic_delete(op, &[], &[], cx);
            state.refresh(cx);
        });
        for _ in 0..3 {
            dashboard.settle(cx);
            assert_eq!(reviewed(cx).as_ref(), Some(&next), "once it is gone");
        }
    }

    fn previews_reading_and_stopped(dashboard: &Dashboard, cx: &mut TestAppContext) -> [usize; 2] {
        dashboard.update(cx, |storage, _| {
            let loads = storage.duplicates.thumb_loads.values();
            let stopped = loads.filter(|load| load.stop.load(Ordering::Relaxed));
            [storage.duplicates.thumb_loads.len(), stopped.count()]
        })
    }

    fn review(dashboard: &Dashboard, cx: &mut TestAppContext, group: usize) {
        dashboard.update(cx, |storage, cx| {
            storage.duplicates.selected_group = group;
            cx.notify();
        });
        dashboard.draw(cx);
    }

    #[gpui_kit::test]
    fn four_previews_read_at_once_and_those_of_other_groups_stop(cx: &mut TestAppContext) {
        let dashboard = four_pairs(cx);
        for (group, expected) in [(1, [2, 0]), (2, [4, 2]), (3, [4, 4])] {
            review(&dashboard, cx, group);
            let previews = previews_reading_and_stopped(&dashboard, cx);
            assert_eq!(previews, expected, "group {group}");
        }
        dashboard.settle(cx);
        cx.run_until_parked();
        assert_eq!(previews_reading_and_stopped(&dashboard, cx), [0, 0]);
        dashboard.update(cx, |storage, _| {
            let duplicates = &mut storage.duplicates;
            for member in &duplicates.groups[3].members {
                let path = member.path.as_path().into();
                assert!(duplicates.thumbs.get(&path).is_some(), "the group in view");
            }
        });
    }

    #[gpui_kit::test]
    fn previews_stop_once_the_tab_is_left(cx: &mut TestAppContext) {
        type Leave = fn(&mut StorageView, &mut Context<StorageView>);
        let ways: [(&str, Leave); 2] = [
            ("another view", |storage, cx| storage.on_hidden(cx)),
            ("another tab", |storage, cx| {
                storage.set_tab_from_arg(StorageTabArg::TopFiles, cx);
            }),
        ];
        let dashboard = four_pairs(cx);
        for (group, (way, leave)) in (1..).zip(ways) {
            review(&dashboard, cx, group);
            assert_eq!(
                previews_reading_and_stopped(&dashboard, cx),
                [2, 0],
                "{way}"
            );
            dashboard.update(cx, leave);
            assert_eq!(
                previews_reading_and_stopped(&dashboard, cx),
                [2, 2],
                "{way}"
            );
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn a_group_that_goes_leaves_the_one_under_review(cx: &mut TestAppContext) {
        let files: Vec<_> = (0..4)
            .flat_map(|pair| {
                [("a.png", 1.0), ("b.jpg", 0.99)].map(|(name, share)| {
                    let vector = along(2 * pair, 2 * pair + 1, share);
                    (format!("pair_{pair}_{name}"), vector)
                })
            })
            .collect();
        let files: Vec<_> = files.iter().map(|(n, v)| (n.as_str(), v.clone())).collect();
        let dashboard = Dashboard::open(cx, &files);
        dashboard.click_tab(cx, 3);
        let (copy, reviewed) = dashboard.update(cx, |storage, _| {
            storage.duplicates.selected_group = 2;
            storage.focused_index = Some(2);
            let groups = &storage.duplicates.groups;
            let copy = groups[0].redundant().next().unwrap().path.clone();
            (copy, groups[2].keeper.path.clone())
        });
        dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![copy], DeleteVerb::Trash, cx)
        });
        for when in ["as the delete begins", "searched again"] {
            dashboard.update(cx, |storage, _| {
                let duplicates = &storage.duplicates;
                assert_eq!(duplicates.groups.len(), 3);
                let group = &duplicates.groups[duplicates.selected_group];
                assert_eq!(group.keeper.path, reviewed, "{when}");
                assert_eq!(storage.focused_index, Some(1), "{when}");
            });
            dashboard.settle(cx);
        }
    }

    #[gpui_kit::test]
    fn a_copy_that_goes_leaves_the_one_under_review(cx: &mut TestAppContext) {
        let files = ["a.png", "b.jpg", "c.jpg", "d.jpg", "e.jpg"];
        let files = files.map(|name| (name, along(0, 1, if name == "a.png" { 1.0 } else { 0.99 })));
        let dashboard = Dashboard::open(cx, &files);
        dashboard.click_tab(cx, 3);
        let (first, reviewed) = dashboard.update(cx, |storage, _| {
            storage.duplicates.selected_candidate = 2;
            let members = &storage.duplicates.groups[0].members;
            assert_eq!(members.len(), 5);
            (members[1].path.clone(), members[2].path.clone())
        });
        dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![first], DeleteVerb::Trash, cx)
        });
        for when in ["as the delete begins", "searched again"] {
            dashboard.update(cx, |storage, _| {
                let duplicates = &storage.duplicates;
                let copy = &duplicates.groups[0].members[duplicates.selected_candidate];
                assert_eq!(copy.path, reviewed, "{when}");
            });
            dashboard.settle(cx);
        }
    }

    #[gpui_kit::test]
    fn nothing_is_sorted_into_buckets_by_a_partial_report(cx: &mut TestAppContext) {
        let files = Indexed::new(&[
            ("out/shot_0.png", along(0, 1, 1.0)),
            ("out/shot_1.jpg", along(0, 1, 0.99)),
        ]);
        std::fs::create_dir(files.root.join(".git")).unwrap();
        std::fs::write(files.root.join(".gitignore"), "out/\n").unwrap();
        let scan = || {
            let running = std::sync::atomic::AtomicBool::new(false);
            let report = explorer::scan_storage(&files.root, &running, None).unwrap();
            std::sync::Arc::new(report)
        };
        let whole = scan();
        let (out, aside) = (files.root.join("out"), files.store.path().join("aside"));
        std::fs::rename(&out, &aside).unwrap();
        let partial = scan();
        std::fs::rename(&aside, &out).unwrap();
        let dashboard = Dashboard::open_on(cx, files);
        dashboard.update(cx, |storage, cx| {
            storage.toggle_bucket_filter(explorer::HiddenBucket::Visible, cx);
            storage.report_arrived(partial, false, cx);
        });
        dashboard.click_tab(cx, 3);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 0);
            assert_eq!(storage.duplicates.no_files, None, "it waits");
        });
        assert!(!dashboard.shows(cx, "duplicates-empty"));
        dashboard.update(cx, |storage, cx| storage.report_arrived(whole, true, cx));
        dashboard.settle(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.no_files, Some(super::NoFiles::NoneMatch));
        });
    }

    #[gpui_kit::test]
    fn copies_are_sorted_into_buckets_by_the_whole_report(cx: &mut TestAppContext) {
        let files = Indexed::new(&[
            ("out/shot_0.png", along(0, 1, 1.0)),
            ("out/shot_1.jpg", along(0, 1, 0.99)),
        ]);
        std::fs::create_dir(files.root.join(".git")).unwrap();
        std::fs::write(files.root.join(".gitignore"), "out/\n").unwrap();
        let scan = || {
            let running = std::sync::atomic::AtomicBool::new(false);
            let report = explorer::scan_storage(&files.root, &running, None).unwrap();
            std::sync::Arc::new(report)
        };
        let whole = scan();
        let (out, aside) = (files.root.join("out"), files.store.path().join("aside"));
        std::fs::rename(&out, &aside).unwrap();
        let partial = scan();
        std::fs::rename(&aside, &out).unwrap();
        let dashboard = Dashboard::open_on(cx, files);
        dashboard.update(cx, |storage, cx| {
            storage.toggle_bucket_filter(explorer::HiddenBucket::Ignored, cx);
            storage.report_arrived(partial, false, cx);
        });
        dashboard.click_tab(cx, 3);
        dashboard.update(cx, |storage, cx| storage.report_arrived(whole, true, cx));
        dashboard.settle(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 1);
        });
    }

    #[gpui_kit::test]
    fn a_click_looks_at_the_disk_before_it_ticks(cx: &mut TestAppContext) {
        let dashboard = two_pairs(cx);
        std::fs::remove_file(dashboard.files.root.join("shot_0.png")).unwrap();
        assert_eq!(check_all(&dashboard, cx), [false, true]);
    }

    #[gpui_kit::test]
    fn a_file_with_other_content_than_was_compared_is_not_redundant(cx: &mut TestAppContext) {
        let dashboard = two_pairs(cx);
        for changed in ["shot_1.jpg", "wave_0.png"] {
            std::fs::write(dashboard.files.root.join(changed), "something else").unwrap();
        }
        assert_eq!(check_all(&dashboard, cx), [false, false]);
    }

    #[gpui_kit::test]
    fn nothing_is_ticked_for_a_keeper_the_sidebar_does_not_list(cx: &mut TestAppContext) {
        let dashboard = two_pairs(cx);
        let rules = dashboard.files.root.join(".gitignore");
        std::fs::create_dir(dashboard.files.root.join(".git")).unwrap();
        std::fs::write(rules, "shot_0.png\n").unwrap();
        dashboard.state(cx, crate::AppState::refresh);
        cx.run_until_parked();
        assert_eq!(check_all(&dashboard, cx), [false, true]);
    }

    #[gpui_kit::test]
    fn only_files_that_match_the_keeper_are_ticked_as_redundant(cx: &mut TestAppContext) {
        // Each shot is 94% like the one before; the last is 77% like the first.
        let shots = [
            ("shot_0.png", along(0, 1, 1.0)),
            ("shot_1.jpg", along(0, 1, 19.9_f32.to_radians().cos())),
            ("shot_2.jpg", along(0, 1, 39.8_f32.to_radians().cos())),
        ];
        for button in ["duplicates-check-all", "loupe-check-redundant"] {
            let files = Indexed::new(&shots);
            let (handle, view) = files.open(cx, FolderLayout::Storage);
            cx.update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                w.within("storage-tabs-wrap")
                    .click(ElementId::from(3_usize), cx);
            })
            .unwrap();
            cx.run_until_parked();
            cx.update_window(handle, |_, w, cx| {
                w.render_frame(cx);
                assert_eq!(w.find("loupe-keeper").label(), Some("shot_0.png"));
                // The last shot is still there to compare.
                assert!(w.find(("dup-candidate", 2usize)).visible());
                let summary = w.find("duplicates-summary");
                let summary = summary.label().unwrap();
                assert!(summary.starts_with("1 group · 1 redundant"), "{summary}");
                w.click(button, cx);
            })
            .unwrap();
            cx.run_until_parked();
            let ticked = ["shot_0.png", "shot_1.jpg", "shot_2.jpg"].map(|name| {
                let node = node_at(cx, &view, &files.root.join(name));
                cx.read_entity(&view, |v, cx| {
                    let explorer = v.state().read(cx).explorer().unwrap();
                    explorer.is_selected(explorer.tree().node(node).unwrap())
                })
            });
            assert_eq!(ticked, [false, true, false], "{button}");
        }
    }

    #[gpui_kit::test]
    fn storage_duplicates_tab_loupe_sensitivity_and_check_redundant(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let keeper_png = root.join("sunset_master.png");
        let dup_jpg = root.join("sunset_copy.jpg");
        let broad_jpg = root.join("sunset_crop.jpg");
        let unique_wav = root.join("unique_kick.wav");

        picture_larger_as_png_than_as_jpeg(32)
            .save(&keeper_png)
            .unwrap();
        image::RgbImage::from_pixel(16, 16, image::Rgb([218, 118, 42]))
            .save(&dup_jpg)
            .unwrap();
        image::RgbImage::from_pixel(16, 16, image::Rgb([210, 115, 45]))
            .save(&broad_jpg)
            .unwrap();
        crate::audio::decode::write_test_wav(&unique_wav, 16_000, 1, &[700i16; 800], None, None)
            .unwrap();

        let vec_in_plane = |cos: f32, axis: usize| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            v[0] = cos;
            v[axis] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&keeper_png, vec_in_plane(1.0, 1), Vec::new()),
                (&dup_jpg, vec_in_plane(0.96, 1), Vec::new()),
                (&broad_jpg, vec_in_plane(0.915, 2), Vec::new()),
                (&unique_wav, vec_in_plane(1.0, 1), Vec::new()),
            ],
        )
        .unwrap();

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: FolderLayout::Storage,
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);

        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Switch to Duplicates tab (index 3): Balanced (94%) groups keeper_png + dup_jpg.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.within("storage-tabs-wrap")
                .click(ElementId::from(3_usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("storage-duplicates").visible());
            assert!(w.find("duplicates-summary").visible());
            assert_eq!(w.find("loupe-keeper").label(), Some("sunset_master.png"));
            assert_eq!(w.find("loupe-candidate").label(), Some("sunset_copy.jpg"));
            // Switching to Strict (97%) clears the 96% pair -> empty state.
            w.click("dup-sens-strict", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("duplicates-empty").visible());
            // Switching to Broad (90%) includes all 3 sunset images.
            w.click("dup-sens-broad", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find(("dup-candidate", 2usize)).visible());
            // Non-destructive Check Redundant checks both redundant copies in sidebar.
            w.click("loupe-check-redundant", cx);
            // The group clicked is the one the keys go on from.
            w.click(("duplicate-group", 0usize), cx);
        })
        .unwrap();
        cx.read_entity(&view, |v, cx| {
            let storage = v.stage_entity().read(cx).storage().read(cx);
            assert_eq!(storage.focused_index, Some(0));
        });
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).selected_count()),
            2
        );
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).stage_view()),
            StageView::Folder
        );
    }

    #[gpui_kit::test]
    fn long_text_files_with_different_endings_are_not_marked_redundant(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let prefix = "A".repeat(70 * 1024);
        let doc_a = root.join("report_a.txt");
        let doc_b = root.join("report_b.txt");
        let same_a = root.join("notes_a.txt");
        let same_b = root.join("notes_b.txt");
        std::fs::write(&doc_a, format!("{prefix}\nending alpha extra")).unwrap();
        std::fs::write(&doc_b, format!("{prefix}\nending beta!")).unwrap();
        std::fs::write(&same_a, format!("{prefix}\nsame ending")).unwrap();
        std::fs::write(&same_b, format!("{prefix}\nsame ending")).unwrap();

        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&doc_a, along(0, 1, 1.0), Vec::new()),
                (&doc_b, along(0, 1, 1.0), Vec::new()),
                (&same_a, along(2, 3, 1.0), Vec::new()),
                (&same_b, along(2, 3, 1.0), Vec::new()),
            ],
        )
        .unwrap();

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            folder_layout: FolderLayout::Storage,
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root.clone(), session);
        let root_row = cx.read_entity(&view, |v, cx| {
            v.state().read(cx).explorer().unwrap().rows()[0].index()
        });
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", root_row), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.within("storage-tabs-wrap")
                .click(ElementId::from(3_usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("duplicates-check-all", cx);
        })
        .unwrap();
        cx.run_until_parked();

        let mut is_ticked = |name: &str| {
            let node = node_at(cx, &view, &root.join(name));
            cx.read_entity(&view, |v, cx| {
                let explorer = v.state().read(cx).explorer().unwrap();
                explorer.is_selected(explorer.tree().node(node).unwrap())
            })
        };
        assert!(!is_ticked("report_a.txt"));
        assert!(!is_ticked("report_b.txt"));
        assert!(is_ticked("notes_a.txt") ^ is_ticked("notes_b.txt"));
    }

    #[test]
    fn similarity_pct_never_rounds_non_exact_matches_up_to_100() {
        assert_eq!(super::similarity_pct(0.995), 99);
        assert_eq!(super::similarity_pct(0.9998), 99);
        assert_eq!(super::similarity_pct(0.9999), 100);
        assert_eq!(super::similarity_pct(1.0), 100);
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn hardlinked_duplicates_have_zero_allocated_reclaimable_bytes(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let first = root.join("copy_a.png");
        let second = root.join("copy_b.png");
        std::fs::write(&first, vec![42_u8; 8192]).unwrap();
        std::fs::hard_link(&first, &second).unwrap();
        let modified = i64::try_from(
            std::fs::metadata(&first)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        )
        .unwrap();
        let items: Vec<_> = [&first, &second]
            .into_iter()
            .map(|path| crate::search::slab::CentroidItem {
                path: path.clone(),
                kind: crate::search::MediaKind::Image,
                size: 8192,
                modified,
                centroid: along(0, 1, 1.0).try_into().unwrap(),
            })
            .collect();
        let found =
            super::GroupsOnDisk::find(&items, 0.9, &std::sync::atomic::AtomicBool::new(false));
        assert_eq!(found.groups.len(), 1);
        assert_eq!(found.hardlink_redundant.len(), 1);
        let svg = cx.update(|cx| cx.svg_renderer());
        let mut state = super::DuplicatesState::new(None, svg);
        state.groups = found.groups;
        state.allocated_bytes = found.allocated_bytes;
        state.hardlink_redundant = found.hardlink_redundant;
        assert_eq!(state.summary(explorer::SizeMetric::Allocated).2, 0);
        assert_eq!(state.summary(explorer::SizeMetric::Logical).2, 8192);
    }

    #[gpui_kit::test]
    fn arriving_duplicate_results_exclude_optimistically_deleted_paths(cx: &mut TestAppContext) {
        let dashboard = Dashboard::open(
            cx,
            &[
                ("shot_0.png", along(0, 1, 1.0)),
                ("shot_1.jpg", along(0, 1, 0.99)),
                ("wave_0.png", along(2, 3, 1.0)),
                ("wave_1.jpg", along(2, 3, 0.99)),
            ],
        );
        let shot_1 = dashboard.files.root.join("shot_1.jpg");
        let _op_id = dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![shot_1.clone()], DeleteVerb::Trash, cx)
        });
        dashboard.click_tab(cx, 3);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 1);
            assert!(
                storage
                    .duplicates
                    .groups
                    .iter()
                    .flat_map(|g| &g.members)
                    .all(|m| m.path != shot_1)
            );
        });
    }

    #[gpui_kit::test]
    fn deleting_group_keeper_recomputes_remaining_members_instead_of_reusing_stale_scores(
        cx: &mut TestAppContext,
    ) {
        let dashboard = Dashboard::open(
            cx,
            &[
                ("keeper.png", along(0, 1, 1.0)),
                ("left.jpg", along(0, 1, 19.0_f32.to_radians().cos())),
                ("right.jpg", along(0, 2, 19.0_f32.to_radians().cos())),
            ],
        );
        let keeper = dashboard.files.root.join("keeper.png");
        dashboard.click_tab(cx, 3);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 1);
            assert_eq!(storage.duplicates.groups[0].keeper.path, keeper);
            assert_eq!(storage.duplicates.groups[0].members.len(), 3);
        });

        let _op = dashboard.state(cx, |state, cx| {
            state.begin_optimistic_delete(vec![keeper.clone()], DeleteVerb::Trash, cx)
        });
        dashboard.settle(cx);
        dashboard.update(cx, |storage, _| {
            assert_eq!(storage.duplicates.groups.len(), 0);
        });
    }
}
