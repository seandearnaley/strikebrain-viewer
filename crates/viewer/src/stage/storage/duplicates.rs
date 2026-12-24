//! Perceptual Near-Duplicates tab and inline side-by-side Compare Loupe inside
//! [`super::StorageView`] (`STR-67`).
//!
//! Runs zero-inference perceptual clustering over the active Storage scope's
//! cached SQLite vectors, honoring active sidebar kind/query filters, and
//! provides non-destructive review actions (`Open in Viewer`, `Check Redundant`,
//! `Reveal in Finder`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use explorer::format_storage_size;
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, Selectable as _, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, FontWeight, IntoElement, ObjectFit, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _, SvgRenderer,
    Task, TestSupportExt as _, UniformListScrollHandle, Window, div, img, prelude::*, px,
    uniform_list,
};

use super::{IndexedFiles, StorageTab, StorageView};
use crate::menus::REVEAL;
use crate::row::file_icon;
use crate::search::graph::{
    DuplicateGroup, DuplicateMember, DuplicateSensitivity, detect_near_duplicates,
};
use crate::stage::Load;
use crate::stage::gallery::disk_cache::DiskCache;
use crate::stage::gallery::read::{self as thumb_read, Read as ThumbRead};
use crate::stage::gallery::thumbs::{Look, Reading, Thumbs};
use crate::theme::TABULAR_FIGURES;

const LOUPE_THUMB_BYTES: usize = 16 * 1024 * 1024;
const DUP_ROW_HEIGHT: f32 = 54.0;

#[derive(Clone, Debug, PartialEq, Eq)]
struct DuplicatesKey {
    files: IndexedFiles,
    sensitivity: DuplicateSensitivity,
}

/// Owned state for the Perceptual Near-Duplicates tab inside [`StorageView`].
pub(super) struct DuplicatesState {
    pub(super) sensitivity: DuplicateSensitivity,
    pub(super) loading: bool,
    pub(super) groups: Vec<DuplicateGroup>,
    pub(super) selected_group: usize,
    pub(super) selected_candidate: usize,
    pub(super) scroll: UniformListScrollHandle,
    loaded_key: Option<DuplicatesKey>,
    index_rev: u64,
    gen_id: u64,
    task: Option<Task<()>>,
    thumbs: Thumbs,
    disk_cache: Option<Arc<DiskCache>>,
    thumb_loads: HashMap<Arc<Path>, Load>,
    svg: SvgRenderer,
}

impl DuplicatesState {
    pub(super) fn new(disk_cache: Option<Arc<DiskCache>>, svg: SvgRenderer) -> Self {
        Self {
            sensitivity: DuplicateSensitivity::default(),
            loading: false,
            groups: Vec::new(),
            selected_group: 0,
            selected_candidate: 1,
            scroll: UniformListScrollHandle::new(),
            loaded_key: None,
            index_rev: 0,
            gen_id: 0,
            task: None,
            thumbs: Thumbs::with_budget(LOUPE_THUMB_BYTES),
            disk_cache,
            thumb_loads: HashMap::new(),
            svg,
        }
    }

    pub(super) fn invalidate_index(&mut self) {
        self.index_rev = self.index_rev.wrapping_add(1);
    }

    pub(super) fn drain_thumbs(&mut self) -> Vec<Arc<gpui_kit::RenderImage>> {
        self.stop_thumbs();
        self.thumbs.drain()
    }

    pub(super) fn stop_thumbs(&mut self) {
        for load in self.thumb_loads.values() {
            load.stop.store(true, Ordering::Relaxed);
        }
        self.thumb_loads.clear();
    }

    pub(super) fn summary(&self) -> (usize, usize, u64) {
        let mut redundant = 0usize;
        let mut reclaimable = 0u64;
        for group in &self.groups {
            redundant = redundant.saturating_add(group.redundant().count());
            reclaimable = reclaimable.saturating_add(group.reclaimable_bytes);
        }
        (self.groups.len(), redundant, reclaimable)
    }

    pub(super) fn all_redundant_paths(&self) -> Vec<PathBuf> {
        let redundant = self.groups.iter().flat_map(DuplicateGroup::redundant);
        redundant.map(|member| member.path.clone()).collect()
    }
}

impl StorageView {
    pub(super) fn ensure_duplicates_loaded(&mut self, cx: &mut Context<Self>) {
        let Some(files) = self.indexed_files(self.duplicates.index_rev, cx) else {
            return;
        };
        let sensitivity = self.duplicates.sensitivity;
        let key = DuplicatesKey { files, sensitivity };
        if self.duplicates.loaded_key.as_ref() == Some(&key) {
            return;
        }
        // Groups of other files, or by another measure, are not this tab's:
        // "Check All Redundant" acts on what it holds.
        let stands =
            self.duplicates.loaded_key.as_ref().is_some_and(|was| {
                was.sensitivity == sensitivity && key.files.is_newer(&was.files)
            });
        if !stands {
            self.duplicates.groups.clear();
            self.focused_index = None;
        }
        self.duplicates.loaded_key = Some(key.clone());
        self.duplicates.gen_id += 1;
        let gen_id = self.duplicates.gen_id;
        let Some(store) = self.search_store.clone() else {
            self.duplicates.loading = false;
            self.duplicates.groups.clear();
            self.duplicates.task = None;
            return;
        };
        self.duplicates.loading = true;
        self.duplicates.task = Some(cx.spawn(async move |this, cx| {
            let groups = cx
                .background_spawn(async move {
                    detect_near_duplicates(&key.files.load(&store), sensitivity.threshold())
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this.duplicates.gen_id == gen_id {
                    this.duplicates.loading = false;
                    this.duplicates.task = None;
                    this.install_duplicates(groups);
                    cx.notify();
                }
            });
        }));
    }

    /// Shows `groups`, the group being reviewed still selected if it is
    /// among them.
    fn install_duplicates(&mut self, groups: Vec<DuplicateGroup>) {
        let duplicates = &mut self.duplicates;
        let was = duplicates.groups.get(duplicates.selected_group);
        let found = was.and_then(|was| {
            let keeper = &was.keeper.path;
            groups.iter().position(|group| group.keeper.path == *keeper)
        });
        duplicates.groups = groups;
        if found.is_none() {
            duplicates.selected_candidate = 1;
        }
        duplicates.selected_group = found.unwrap_or_default();
        if self.tab == StorageTab::Duplicates {
            self.focused_index = self.focused_index.and(found);
        }
    }

    pub(super) fn set_duplicate_sensitivity(
        &mut self,
        sensitivity: DuplicateSensitivity,
        cx: &mut Context<Self>,
    ) {
        if self.duplicates.sensitivity != sensitivity {
            self.duplicates.sensitivity = sensitivity;
            self.ensure_duplicates_loaded(cx);
            cx.notify();
        }
    }

    pub(super) fn render_duplicates_controls(&self, cx: &Context<Self>) -> impl IntoElement {
        let current = self.duplicates.sensitivity;
        let has_groups = !self.duplicates.groups.is_empty();
        h_flex()
            .gap_2()
            .items_center()
            .child(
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
            .when(has_groups, |row| {
                row.child(
                    Button::new("duplicates-check-all")
                        .xsmall()
                        .outline()
                        .icon(Icons::Copy)
                        .label("Check All Redundant")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let paths = this.duplicates.all_redundant_paths();
                            this.state
                                .update(cx, |s, cx| s.check_paths_in_folder(&paths, cx));
                        })),
                )
            })
    }

    pub(super) fn render_duplicates_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.ensure_duplicates_loaded(cx);
        if self.duplicates.loading && self.duplicates.groups.is_empty() {
            return render_duplicates_loading(cx);
        }
        if self.duplicates.groups.is_empty() {
            return render_duplicates_empty(cx);
        }

        let (group_count, redundant_count, reclaimable) = self.duplicates.summary();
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

        self.pump_loupe_thumb(&active_group.keeper.path, window, cx);
        if let Some(cand) = active_group.members.get(candidate_ix) {
            self.pump_loupe_thumb(&cand.path, window, cx);
        }

        let summary_strip =
            render_duplicates_summary(group_count, redundant_count, reclaimable, cx);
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
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "clamped cosine average maps cleanly to 0..=100"
                )]
                let pct = (group.avg_similarity.clamp(0.0, 1.0) * 100.0).round() as u8;
                let count_badge: SharedString = format!("×{}", group.members.len()).into();
                let meta: SharedString = format!(
                    "{pct}% match · {} reclaimable",
                    format_storage_size(group.reclaimable_bytes)
                )
                .into();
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

        let redundant_paths: Vec<PathBuf> = group.redundant().map(|m| m.path.clone()).collect();

        let keeper_card =
            Self::render_loupe_card("loupe-keeper", &group.keeper, keeper_look, root, None, cx);
        let candidate_card = Self::render_loupe_card(
            "loupe-candidate",
            candidate,
            cand_look,
            root,
            Some((group.keeper.size, redundant_paths)),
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

    fn render_loupe_card(
        id: &'static str,
        member: &DuplicateMember,
        look: Option<Look>,
        root: Option<&Path>,
        candidate_extra: Option<(u64, Vec<PathBuf>)>,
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
        let size_line = loupe_size_line(member, &ext, candidate_extra.as_ref().map(|(s, _)| *s));
        let actions = render_loupe_actions(member, candidate_extra.map(|(_, paths)| paths), cx);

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

    fn pump_loupe_thumb(&mut self, path: &Path, window: &Window, cx: &mut Context<Self>) {
        if !path.is_absolute() {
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

fn render_duplicates_summary(
    group_count: usize,
    redundant_count: usize,
    reclaimable: u64,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let summary_text: SharedString = format!(
        "{group_count} {} · {redundant_count} redundant · {} reclaimable",
        if group_count == 1 { "group" } else { "groups" },
        format_storage_size(reclaimable),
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
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(theme.border.opacity(0.6))
        .bg(theme
            .sidebar
            .opacity(if theme.is_dark() { 0.3 } else { 0.4 }))
        .child(
            div()
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.muted_foreground)
                .child(summary_text),
        )
}

fn loupe_badge_text(member: &DuplicateMember) -> SharedString {
    if member.is_keeper {
        "Keeper".into()
    } else {
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped cosine similarity maps to integer percentage"
        )]
        let pct = (member.similarity_to_keeper.clamp(0.0, 1.0) * 100.0).round() as u8;
        format!("{pct}% match").into()
    }
}

fn loupe_size_line(member: &DuplicateMember, ext: &str, keeper_size: Option<u64>) -> SharedString {
    let ext_upper = if ext.is_empty() {
        "FILE".to_owned()
    } else {
        ext.to_uppercase()
    };
    if let Some(keeper_size) = keeper_size {
        let delta = match member.size.cmp(&keeper_size) {
            std::cmp::Ordering::Less => {
                format!("−{}", format_storage_size(keeper_size - member.size))
            }
            std::cmp::Ordering::Greater => {
                format!("+{}", format_storage_size(member.size - keeper_size))
            }
            std::cmp::Ordering::Equal => "Same size".to_owned(),
        };
        format!(
            "{ext_upper} · {} ({delta})",
            format_storage_size(member.size)
        )
        .into()
    } else {
        format!("{ext_upper} · {}", format_storage_size(member.size)).into()
    }
}

fn render_loupe_actions(
    member: &DuplicateMember,
    redundant: Option<Vec<PathBuf>>,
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
    h_flex()
        .flex_wrap()
        .gap_1p5()
        .child(
            Button::new(open_id)
                .xsmall()
                .outline()
                .label("Open")
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_file(&open_path, cx);
                })),
        )
        .when_some(redundant, |row, redundant| {
            row.child(
                Button::new("loupe-check-redundant")
                    .xsmall()
                    .primary()
                    .label("Check Redundant")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.update(cx, |s, cx| {
                            s.check_paths_in_folder(&redundant, cx);
                        });
                    })),
            )
        })
        .child(
            Button::new(reveal_id)
                .xsmall()
                .ghost()
                .label("Reveal")
                .tooltip(REVEAL)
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
            .bg(gpui_kit::black().opacity(0.85))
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

fn file_name(path: &Path) -> SharedString {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
        .into()
}

fn file_ext(path: &Path) -> String {
    path.extension()
        .and_then(|s| s.to_str())
        .map_or_default(str::to_lowercase)
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, ElementId, TestAppContext};

    use crate::testing::{Indexed, along, node_at};
    use crate::{FolderLayout, Session, StageView};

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

        image::RgbImage::from_pixel(32, 32, image::Rgb([220, 120, 40]))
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
            let storage = v.stage().read(cx).storage().read(cx);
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
}
