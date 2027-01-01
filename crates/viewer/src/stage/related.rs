//! Collapsible cross-modal "Related" rail shown beside the active Stage file
//! view (`STR-65`).
//!
//! Off by default so the Stage stays quiet and untouched until toggled via the
//! Title Bar rail button or `Cmd+Shift+L` / `Ctrl+Shift+L`. Loads top-12
//! nearest neighbors asynchronously from the resident vectors without invoking
//! any ML runtime, groups them cleanly by modality (`Images`, `Audio`, `Video`,
//! `Text`), and supports one-click navigation plus vector-algebra steering.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::empty::{Empty, EmptyHeader, EmptyMedia, EmptyMediaVariant, EmptyTitle};
use gpui_kit::component::menu::{ContextMenuExt as _, PopupMenuItem};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{ActiveTheme as _, Icon, IconName, Sizable as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, Context, Entity, FocusHandle, FontWeight, IntoElement, ObjectFit,
    ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _,
    StyledImage as _, SvgRenderer, Task, TestSupportExt as _, Window, div, img, prelude::*, px,
};

use super::Load;
use super::gallery::disk_cache::DiskCache;
use super::gallery::read::{self as thumb_read, Read as ThumbRead};
use super::gallery::thumbs::{Look, Reading, Thumbs};
use crate::keys::{Present, ScrollDown, ScrollToBottom, ScrollToTop, ScrollUp};
use crate::menus::REVEAL;
use crate::row::file_icon;
use crate::search::slab_cache::MomentQuery;
use crate::search::{self, Hit, MediaKind, ModelProfile, SeedPolarity, SeedTerm};
use crate::state::AppState;
use crate::theme::TABULAR_FIGURES;

/// Fixed width of the collapsible Related rail.
const RAIL_WIDTH: f32 = 256.0;

/// Maximum cross-modal neighbors shown in the Related rail.
const RELATED_LIMIT: usize = 12;

/// Small bounded thumbnail cache budget for the Related rail (8 MB).
const RAIL_THUMB_BYTES: usize = 8 * 1024 * 1024;

/// Maximum concurrent thumbnail reads for the Related rail.
const RAIL_THUMB_LOADS: usize = 3;

const GROUPS: [(MediaKind, &str); 4] = [
    (MediaKind::Image, "Images"),
    (MediaKind::Audio, "Audio"),
    (MediaKind::Video, "Video"),
    (MediaKind::Text, "Text"),
];

struct NeighborLoad {
    _task: Task<()>,
    stop: Arc<AtomicBool>,
}

impl Drop for NeighborLoad {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// The index the rail reads, and where in its file the stage is.
pub(super) struct RelatedQuery {
    pub store: Option<PathBuf>,
    pub profile: ModelProfile,
    pub roots: Vec<PathBuf>,
    pub moment: Option<MomentQuery>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum NeighborsOf {
    PartAtMoment,
    PartOrWholeFile,
}

/// Collapsible right-side Related rail entity owned by [`super::Stage`].
pub(crate) struct RelatedRail {
    state: Entity<AppState>,
    focus_handle: FocusHandle,
    focused_index: Option<usize>,
    target: Option<Arc<Path>>,
    active_moment: Option<SharedString>,
    shows_a_part: bool,
    asked_moment: Option<u64>,
    hits: Vec<Hit>,
    failed: bool,
    loading: bool,
    load: Option<NeighborLoad>,
    read_next: Option<(RelatedQuery, NeighborsOf)>,
    thumbs: Thumbs,
    disk_cache: Option<Arc<DiskCache>>,
    thumb_loads: HashMap<Arc<Path>, Load>,
    svg: SvgRenderer,
}

impl std::fmt::Debug for RelatedRail {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelatedRail")
            .field("target", &self.target)
            .field("hits", &self.hits.len())
            .field("loading", &self.loading)
            .finish_non_exhaustive()
    }
}

impl RelatedRail {
    pub(crate) fn new(
        state: Entity<AppState>,
        disk_cache: Option<Arc<DiskCache>>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this, cx| {
            for image in this.thumbs.drain() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            state,
            focus_handle: cx.focus_handle(),
            focused_index: None,
            target: None,
            active_moment: None,
            shows_a_part: false,
            asked_moment: None,
            hits: Vec::new(),
            failed: false,
            loading: false,
            load: None,
            read_next: None,
            thumbs: Thumbs::with_budget(RAIL_THUMB_BYTES),
            disk_cache,
            thumb_loads: HashMap::new(),
            svg: cx.svg_renderer(),
        }
    }

    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
    }

    fn ordered_hits(&self) -> Vec<Hit> {
        let mut out = Vec::with_capacity(self.hits.len());
        for (kind, _) in GROUPS {
            out.extend(self.hits.iter().filter(|h| h.kind == kind).cloned());
        }
        out
    }

    fn move_focus_down(&mut self, cx: &mut Context<Self>) {
        let count = self.ordered_hits().len();
        if count == 0 {
            return;
        }
        let last = count - 1;
        self.focused_index = Some(self.focused_index.map_or(0, |ix| (ix + 1).min(last)));
        cx.notify();
    }

    fn move_focus_up(&mut self, cx: &mut Context<Self>) {
        let count = self.ordered_hits().len();
        if count == 0 {
            return;
        }
        let last = count - 1;
        self.focused_index = Some(self.focused_index.map_or(last, |ix| ix.saturating_sub(1)));
        cx.notify();
    }

    fn move_focus_first(&mut self, cx: &mut Context<Self>) {
        if !self.ordered_hits().is_empty() {
            self.focused_index = Some(0);
            cx.notify();
        }
    }

    fn move_focus_last(&mut self, cx: &mut Context<Self>) {
        let count = self.ordered_hits().len();
        if count > 0 {
            self.focused_index = Some(count - 1);
            cx.notify();
        }
    }

    fn open_focused(&mut self, cx: &mut Context<Self>) {
        let ordered = self.ordered_hits();
        if let Some(hit) = self.focused_index.and_then(|ix| ordered.get(ix)) {
            let path = hit.path.clone();
            let start_ms = hit.span.map(|s| s.start_ms);
            self.open_neighbor(&path, start_ms, cx);
        }
    }

    /// Clears active results and cancels any in-flight neighbor or thumbnail loads.
    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        if self.target.is_none() && self.hits.is_empty() && !self.failed && !self.loading {
            return;
        }
        self.focused_index = None;
        self.target = None;
        self.active_moment = None;
        self.shows_a_part = false;
        self.asked_moment = None;
        self.hits.clear();
        self.failed = false;
        self.loading = false;
        self.load = None;
        self.read_next = None;
        self.stop_thumbs();
        cx.notify();
    }

    /// Shows the neighbors of the file at `path`, at the moment the stage is
    /// at in it. `force` reads them again; the rows stay until the new land.
    pub(crate) fn sync(
        &mut self,
        path: Option<Arc<Path>>,
        query: RelatedQuery,
        force: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = path.filter(|p| p.is_absolute()) else {
            self.clear(cx);
            return;
        };
        if self.target.as_deref() != Some(path.as_ref()) {
            self.clear(cx);
            self.target = Some(path);
            self.loading = query.store.is_some();
            self.read_after_this_one(query, NeighborsOf::PartOrWholeFile, window, cx);
            cx.notify();
        } else if force {
            self.read_after_this_one(query, NeighborsOf::PartOrWholeFile, window, cx);
        } else if query.moment.is_some()
            && query.moment.map(two_seconds_or_twentieth) != self.asked_moment
        {
            self.read_after_this_one(query, NeighborsOf::PartAtMoment, window, cx);
        }
    }

    fn read_after_this_one(
        &mut self,
        query: RelatedQuery,
        of: NeighborsOf,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.asked_moment = query.moment.map(two_seconds_or_twentieth);
        if self.load.is_some() {
            let already = self.read_next.take().map(|(_, of)| of);
            self.read_next = Some((query, already.map_or(of, |already| already.max(of))));
            return;
        }
        let (Some(path), Some(store)) = (self.target.clone(), query.store) else {
            return;
        };
        let (profile, roots, moment) = (query.profile, query.roots, query.moment);
        let needs_whole = of == NeighborsOf::PartOrWholeFile || self.shows_a_part;
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let task = cx.spawn_in(window, async move |this, cx| {
            let (part, whole) = cx
                .background_spawn(async move {
                    let part = moment.and_then(|moment| {
                        search::slab_cache::related_hits_for_moment(
                            &store,
                            profile,
                            &roots,
                            &path,
                            moment,
                            0.15,
                            RELATED_LIMIT,
                        )
                        .ok()
                        .flatten()
                    });
                    let found = part.as_ref().is_some_and(|(hits, _)| !hits.is_empty());
                    let whole = (needs_whole && !found).then(|| {
                        search::hybrid::find_related_cached(
                            &store,
                            profile,
                            &roots,
                            &path,
                            RELATED_LIMIT,
                            &cancel,
                        )
                    });
                    (part, whole)
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                this.load = None;
                this.loading = false;
                let focused = this
                    .focused_index
                    .and_then(|ix| this.ordered_hits().into_iter().nth(ix));
                if let Some(whole) = whole {
                    this.active_moment = None;
                    this.shows_a_part = false;
                    this.failed = whole.is_err();
                    this.hits = whole.unwrap_or_default();
                }
                if let Some((hits, label)) = part.filter(|(hits, _)| !hits.is_empty()) {
                    this.active_moment = label.map(SharedString::from);
                    this.shows_a_part = true;
                    this.failed = false;
                    this.hits = hits;
                }
                this.focused_index = focused.and_then(|focused| {
                    let mut rows = this.ordered_hits().into_iter();
                    rows.position(|hit| hit.path == focused.path)
                });
                this.pump_thumbs(window, cx);
                cx.notify();
                if let Some((query, of)) = this.read_next.take() {
                    this.read_after_this_one(query, of, window, cx);
                }
            });
        });
        self.load = Some(NeighborLoad { _task: task, stop });
    }

    fn stop_thumbs(&mut self) {
        for load in self.thumb_loads.values() {
            load.stop.store(true, Ordering::Relaxed);
        }
        self.thumb_loads.clear();
    }

    fn pump_thumbs(&mut self, window: &Window, cx: &mut Context<Self>) {
        let scale = window.scale_factor().max(1.0);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "compact rail thumbnail box is small positive device pixels"
        )]
        let fit = ((36.0 * scale).ceil() as u32, (28.0 * scale).ceil() as u32);
        let tree_gen = self.state.read(cx).staged().0;
        let candidates: Vec<(Arc<Path>, SharedString, Option<super::load::Stamp>)> = self
            .hits
            .iter()
            .filter(|h| (h.is_image() || h.is_audio() || h.is_video()) && h.path.is_absolute())
            .filter_map(|h| {
                let p: Arc<Path> = h.path.as_path().into();
                if self.thumb_loads.contains_key(&p) {
                    return None;
                }
                let Reading { held } = self.thumbs.wants(&p, tree_gen, fit)?;
                let name: SharedString = h
                    .path
                    .file_name()
                    .unwrap_or(h.path.as_os_str())
                    .to_string_lossy()
                    .into_owned()
                    .into();
                Some((p, name, held))
            })
            .collect();
        for (path, name, held) in candidates {
            if self.thumb_loads.len() >= RAIL_THUMB_LOADS {
                break;
            }
            self.start_thumb(path, name, held, fit, tree_gen, window, cx);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "thumbnail worker forwards path, stamp, target fit box, and generation"
    )]
    fn start_thumb(
        &mut self,
        path: Arc<Path>,
        name: SharedString,
        held: Option<super::load::Stamp>,
        fit: (u32, u32),
        tree: u64,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let svg = self.svg.clone();
        let disk_cache = self.disk_cache.clone();
        let (key, read_path) = (Arc::clone(&path), Arc::clone(&path));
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
                this.thumb_landed(path, read, fit, tree, window, cx);
            })
        });
        self.thumb_loads.insert(key, Load { _task: task, stop });
    }

    fn thumb_landed(
        &mut self,
        path: Arc<Path>,
        read: ThumbRead,
        fit: (u32, u32),
        tree: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.thumb_loads.remove(&path);
        for image in self.thumbs.insert(path, read, fit, tree) {
            cx.drop_image(image, Some(window));
        }
        self.pump_thumbs(window, cx);
        cx.notify();
    }

    fn open_neighbor(&mut self, path: &Path, start_ms: Option<u64>, cx: &mut Context<Self>) {
        self.state.update(cx, |state, cx| {
            state.open_search_hit(path, None, start_ms, None, false, cx);
        });
    }

    fn render_header(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let target = self.target.clone();
        h_flex()
            .flex_shrink_0()
            .h(px(36.))
            .w_full()
            .px_3()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .items_center()
                    .gap_1p5()
                    .child(
                        Icon::new(Icons::Sparkles)
                            .size_3p5()
                            .text_color(theme.primary),
                    )
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child("Related"),
                    )
                    .when_some(self.active_moment.clone(), |row, moment| {
                        row.child(
                            div()
                                .id("related-moment-badge")
                                .test_support()
                                .role(Role::Status)
                                .aria_label(moment.clone())
                                .px_1p5()
                                .py_0p5()
                                .rounded_full()
                                .bg(theme.primary.opacity(0.14))
                                .font_features(TABULAR_FIGURES.clone())
                                .text_size(px(10.))
                                .text_color(theme.primary)
                                .child(moment),
                        )
                    }),
            )
            .child(
                h_flex()
                    .items_center()
                    .gap_0p5()
                    .when_some(target, |row, path| {
                        row.child(
                            Button::new("related-open-search")
                                .xsmall()
                                .compact()
                                .ghost()
                                .icon(IconName::Search)
                                .tooltip("Find Similar")
                                .accessibility_label("Find Similar")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.update(cx, |s, cx| {
                                        s.find_similar(path.to_path_buf(), cx);
                                    });
                                })),
                        )
                    })
                    .child(
                        Button::new("related-close")
                            .xsmall()
                            .compact()
                            .ghost()
                            .icon(IconName::Close)
                            .tooltip("Hide Related")
                            .accessibility_label("Hide Related")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, AppState::toggle_related);
                            })),
                    ),
            )
    }

    fn render_row(
        &mut self,
        flat_ix: usize,
        hit: &Hit,
        roots: &[PathBuf],
        rail_focused: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let name: SharedString = hit
            .path
            .file_name()
            .unwrap_or(hit.path.as_os_str())
            .to_string_lossy()
            .into_owned()
            .into();
        let ext = hit
            .path
            .extension()
            .and_then(|s| s.to_str())
            .map_or_default(str::to_lowercase);
        let parent = relative_parent(&hit.path, roots);
        let score = hit
            .provenance
            .score_pct
            .map(|pct| SharedString::from(format!("{pct}%")));
        let path_arc: Arc<Path> = hit.path.as_path().into();
        let look = (hit.is_image() || hit.is_audio() || hit.is_video())
            .then(|| self.thumbs.get(&path_arc))
            .flatten();
        let open_path = hit.path.clone();
        let start_ms = hit.span.map(|s| s.start_ms);
        let menu_state = self.state.clone();
        let menu_target = self.target.clone();
        let menu_path = hit.path.clone();
        let is_focused = self.focused_index == Some(flat_ix);
        let hover = theme
            .accent
            .opacity(if theme.is_dark() { 0.55 } else { 0.65 });

        h_flex()
            .id(("related-hit", flat_ix))
            .test_support()
            .role(Role::ListItem)
            .aria_label(name.clone())
            .aria_selected(is_focused)
            .tab_index(0)
            .w_full()
            .px_2()
            .py_1p5()
            .gap_2()
            .items_center()
            .rounded(theme.radius)
            .border_1()
            .border_color(if is_focused && rail_focused {
                theme.ring
            } else {
                gpui_kit::transparent_black()
            })
            .when(is_focused, |row| row.bg(theme.accent))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.focused_index = Some(flat_ix);
                this.open_neighbor(&open_path, start_ms, cx);
            }))
            .context_menu(move |menu, _, _| {
                build_related_menu(menu, &menu_state, menu_target.as_deref(), &menu_path)
            })
            .child(render_rail_thumb(look, &ext, cx))
            .child(render_row_meta(name, parent, cx))
            .when_some(score, |row, pct| row.child(render_row_score(pct, cx)))
            .into_any_element()
    }
    fn render_groups(
        &mut self,
        roots: &[PathBuf],
        rail_focused: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let mut flat_ix = 0usize;
        let mut sections: Vec<AnyElement> = Vec::new();
        let hits = self.hits.clone();
        for (kind, heading) in GROUPS {
            let items: Vec<&Hit> = hits.iter().filter(|h| h.kind == kind).collect();
            if items.is_empty() {
                continue;
            }
            let count_text: SharedString = items.len().to_string().into();
            let mut rows = Vec::with_capacity(items.len());
            for hit in items {
                rows.push(self.render_row(flat_ix, hit, roots, rail_focused, cx));
                flat_ix += 1;
            }
            sections.push(
                v_flex()
                    .id(("related-group", kind.as_index()))
                    .test_support()
                    .role(Role::Group)
                    .aria_label(heading)
                    .w_full()
                    .gap_0p5()
                    .child(
                        h_flex()
                            .w_full()
                            .px_2()
                            .pt_2()
                            .pb_0p5()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.muted_foreground)
                                    .child(heading),
                            )
                            .child(
                                div()
                                    .font_features(TABULAR_FIGURES.clone())
                                    .text_size(px(10.))
                                    .text_color(theme.muted_foreground)
                                    .child(count_text),
                            ),
                    )
                    .children(rows)
                    .into_any_element(),
            );
        }
        v_flex()
            .id("related-list")
            .test_support()
            .flex_1()
            .min_h_0()
            .w_full()
            .px_1p5()
            .pb_3()
            .gap_1()
            .children(sections)
            .overflow_y_scrollbar()
            .into_any_element()
    }
}

impl Render for RelatedRail {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let roots = self.state.read(cx).root_folders();
        let rail_focused = self.focus_handle.contains_focused(window, cx);
        let body: AnyElement = if self.loading {
            div()
                .id("related-loading")
                .test_support()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .child(Spinner::new().small().color(theme.primary))
                .into_any_element()
        } else if self.failed {
            div()
                .id("related-error")
                .test_support()
                .flex_1()
                .flex()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(
                                        Icon::new(Icons::TriangleAlert)
                                            .size_4()
                                            .text_color(theme.warning),
                                    ),
                            )
                            .title(EmptyTitle::new().child("Couldn't read search index")),
                    ),
                )
                .into_any_element()
        } else if self.hits.is_empty() {
            div()
                .id("related-empty")
                .test_support()
                .flex_1()
                .flex()
                .child(
                    Empty::new().header(
                        EmptyHeader::new()
                            .media(
                                EmptyMedia::new()
                                    .with_variant(EmptyMediaVariant::Icon)
                                    .child(
                                        Icon::new(Icons::Sparkles)
                                            .size_4()
                                            .text_color(theme.muted_foreground),
                                    ),
                            )
                            .title(EmptyTitle::new().child("No related files")),
                    ),
                )
                .into_any_element()
        } else {
            self.render_groups(&roots, rail_focused, cx)
        };

        v_flex()
            .id("stage-related-rail")
            .test_support()
            .role(Role::Region)
            .aria_label("Related")
            .track_focus(&self.focus_handle)
            .key_context(crate::keys::STAGE)
            .tab_index(0)
            .on_action(cx.listener(|this, _: &ScrollDown, _, cx| this.move_focus_down(cx)))
            .on_action(cx.listener(|this, _: &ScrollUp, _, cx| this.move_focus_up(cx)))
            .on_action(cx.listener(|this, _: &ScrollToTop, _, cx| this.move_focus_first(cx)))
            .on_action(cx.listener(|this, _: &ScrollToBottom, _, cx| this.move_focus_last(cx)))
            .on_action(cx.listener(|this, _: &Present, _, cx| this.open_focused(cx)))
            .flex_shrink_0()
            .w(px(RAIL_WIDTH))
            .h_full()
            .bg(theme.sidebar)
            .border_l_1()
            .border_color(theme.border)
            .child(self.render_header(cx))
            .child(body)
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "coarse bucket key for 2-second / 5%-scroll live companion debounce"
)]
fn two_seconds_or_twentieth(moment: MomentQuery) -> u64 {
    match moment {
        MomentQuery::TimeMs(ms) => ms / 2_000,
        MomentQuery::Fraction(f) => 1_000_000 + (f.clamp(0.0, 1.0) * 20.0).round() as u64,
    }
}

fn build_related_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    state: &Entity<AppState>,
    current: Option<&Path>,
    neighbor: &Path,
) -> gpui_kit::component::menu::PopupMenu {
    let on_disk = neighbor.is_absolute();
    let similar_state = state.clone();
    let similar_path = neighbor.to_path_buf();
    let more_state = state.clone();
    let less_state = state.clone();
    let more_seeds = pair_seeds(current, neighbor, SeedPolarity::Positive);
    let less_seeds = pair_seeds(current, neighbor, SeedPolarity::Negative);
    let reveal_path = neighbor.to_path_buf();
    let copy_path = neighbor.to_path_buf();
    let open_path = neighbor.to_path_buf();
    menu.item(
        PopupMenuItem::new("Find Similar")
            .disabled(!on_disk)
            .on_click(move |_, _, cx| {
                similar_state.update(cx, |s, cx| s.find_similar(similar_path.clone(), cx));
            }),
    )
    .item(
        PopupMenuItem::new("More like this")
            .disabled(!on_disk)
            .on_click(move |_, _, cx| {
                more_state.update(cx, |s, cx| {
                    s.find_similar_with_seeds(more_seeds.clone(), cx);
                });
            }),
    )
    .item(
        PopupMenuItem::new("Less like this")
            .disabled(!on_disk)
            .on_click(move |_, _, cx| {
                less_state.update(cx, |s, cx| {
                    s.find_similar_with_seeds(less_seeds.clone(), cx);
                });
            }),
    )
    .separator()
    .item(
        PopupMenuItem::new("Open in Default App")
            .disabled(!on_disk)
            .on_click(move |_, _, cx| cx.open_with_system(&open_path)),
    )
    .item(
        PopupMenuItem::new(REVEAL)
            .disabled(!on_disk)
            .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
    )
    .item(PopupMenuItem::new("Copy Path").on_click(move |_, _, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            copy_path.to_string_lossy().into_owned(),
        ));
    }))
}

fn pair_seeds(current: Option<&Path>, neighbor: &Path, polarity: SeedPolarity) -> Vec<SeedTerm> {
    let mut seeds = Vec::with_capacity(2);
    if let Some(cur) = current.filter(|p| p.is_absolute() && *p != neighbor) {
        seeds.push(SeedTerm::positive_file(cur.to_path_buf()));
    }
    seeds.push(SeedTerm::file(neighbor.to_path_buf(), polarity));
    seeds
}

fn render_row_meta(name: SharedString, parent: SharedString, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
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
                .truncate()
                .text_color(theme.muted_foreground)
                .child(parent),
        )
}

fn render_row_score(pct: SharedString, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    div()
        .flex_shrink_0()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .bg(theme.muted.opacity(0.75))
        .font_family(theme.mono_font_family.clone())
        .font_features(TABULAR_FIGURES.clone())
        .text_size(px(10.))
        .line_height(px(12.))
        .text_color(theme.muted_foreground)
        .child(pct)
}

fn render_rail_thumb(look: Option<Look>, ext: &str, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let inner = match look {
        Some(Look::Picture(image) | Look::Audio { image, .. }) => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(img(image).size_full().object_fit(ObjectFit::Cover))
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
                    .object_fit(ObjectFit::Cover),
            )
            .into_any_element(),
        _ => div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .child(
                Icon::new(file_icon(ext))
                    .size_3p5()
                    .text_color(theme.muted_foreground),
            )
            .into_any_element(),
    };
    div()
        .w(px(36.))
        .h(px(28.))
        .flex_shrink_0()
        .overflow_hidden()
        .rounded_sm()
        .bg(theme.muted)
        .child(inner)
}

pub(super) fn relative_parent(path: &Path, roots: &[PathBuf]) -> SharedString {
    let parent = path.parent().unwrap_or(path);
    for root in roots {
        if let Ok(rel) = parent.strip_prefix(root) {
            let root_name = root
                .file_name()
                .unwrap_or(root.as_os_str())
                .to_string_lossy();
            return if rel.as_os_str().is_empty() {
                root_name.into_owned().into()
            } else if roots.len() > 1 {
                format!("{root_name}/{}", rel.display()).into()
            } else {
                rel.display().to_string().into()
            };
        }
    }
    parent.display().to_string().into()
}

#[cfg(test)]
mod tests {
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AnyWindowHandle, App, AppContext as _, ElementId, Entity, TestAppContext};

    use crate::explorer_panel::IndexEvent;
    use crate::search::SegmentSpan;
    use crate::stage::Stage;
    use crate::testing::{Indexed, along, press_and_release};
    use crate::{AppView, FolderLayout, Session, StageView};

    fn open_related_workspace(
        cx: &mut TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        AnyWindowHandle,
        Entity<AppView>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let anchor = root.join("anchor.wav");
        let neighbor_img = root.join("synth_photo.png");
        let neighbor_txt = root.join("patch_notes.txt");
        let readme = root.join("readme.md");
        let unindexed = root.join("unindexed.txt");

        crate::audio::decode::write_test_wav(&anchor, 16_000, 1, &[900i16; 1600], None, None)
            .unwrap();
        image::RgbImage::from_pixel(24, 24, image::Rgb([190, 90, 50]))
            .save(&neighbor_img)
            .unwrap();
        std::fs::write(&neighbor_txt, "warm analog synth patch\n").unwrap();
        std::fs::write(&readme, "# Patches\n").unwrap();
        std::fs::write(&unindexed, "never indexed file\n").unwrap();

        let vec2 = |cos: f32| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            v[0] = cos;
            v[1] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&anchor, vec2(1.0), Vec::new()),
                (&neighbor_img, vec2(0.95), Vec::new()),
                (&neighbor_txt, vec2(0.88), Vec::new()),
                (&readme, vec2(0.5), Vec::new()),
            ],
        )
        .unwrap();

        let session = Session {
            search_dir: Some(store.path().to_owned()),
            ..Session::default()
        };
        let (handle, view) = crate::testing::open_app(cx, root, session);
        (dir, store, handle, view)
    }

    fn row_id(cx: &TestAppContext, view: &Entity<AppView>, name: &str) -> usize {
        cx.read_entity(view, |v, cx| {
            let state = v.state().read(cx);
            let e = state.explorer().unwrap();
            e.rows()
                .iter()
                .copied()
                .find(|&id| e.tree().name(id) == name)
                .unwrap()
                .index()
        })
    }

    #[gpui_kit::test]
    fn related_rail_toggles_groups_navigates_steers_and_handles_empty(cx: &mut TestAppContext) {
        let (_dir, _store, handle, view) = open_related_workspace(cx);

        // Open `anchor.wav`; Related rail is off by default.
        let anchor_row = row_id(cx, &view, "anchor.wav");
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", anchor_row), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("stage-related-rail").is_none());
            w.click("related-toggle", cx);
        })
        .unwrap();
        cx.run_until_parked();

        // Rail renders cross-modal groups (`Images`, `Text`) with ranked neighbors.
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("stage-related-rail").visible());
            assert_eq!(
                w.find(("related-hit", 0usize)).label(),
                Some("synth_photo.png")
            );
            assert_eq!(
                w.find(("related-hit", 1usize)).label(),
                Some("patch_notes.txt")
            );
            // Clicking neighbor navigates to it on the Stage.
            w.click(("related-hit", 1usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("stage-code").visible());
            assert_eq!(
                w.find(("related-hit", 0usize)).label(),
                Some("synth_photo.png")
            );
            // Right-click a neighbor -> "Less like this" opens Stage Search with `[+current, -neighbor]`.
            w.right_click(("related-hit", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            let mut controls = w.within("popup-menu");
            let id = controls
                .find_by_label("Less like this")
                .path()
                .last()
                .cloned()
                .expect("Less like this item");
            controls.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(
            cx.read_entity(&view, |v, cx| v.state().read(cx).stage_view()),
            StageView::Search
        );
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert_eq!(
                w.find("search-seed-chip").label(),
                Some("More like: patch_notes.txt")
            );
            assert_eq!(
                w.find(("search-seed-chip", 1usize)).label(),
                Some("Less like: synth_photo.png")
            );
        })
        .unwrap();

        // Unindexed file shows empty state, and close button collapses the rail.
        let unindexed_row = row_id(cx, &view, "unindexed.txt");
        cx.update_window(handle, |_, w, cx| {
            w.click(("row", unindexed_row), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("related-empty").visible());
            w.click("related-close", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("stage-related-rail").is_none());
        })
        .unwrap();
    }

    fn open_file(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
        view: &Entity<AppView>,
        name: &str,
    ) {
        let row = row_id(cx, view, name);
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click(("row", row), cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn toggle_rail(cx: &mut TestAppContext, handle: AnyWindowHandle) {
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.click("related-toggle", cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    fn first_hit_and_badge(
        cx: &mut TestAppContext,
        handle: AnyWindowHandle,
    ) -> (String, Option<String>) {
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("related-loading").is_none());
            let first = w.find(("related-hit", 0usize)).label().unwrap().to_owned();
            let badge = w.try_find("related-moment-badge");
            (first, badge.and_then(|b| b.label().map(str::to_owned)))
        })
        .unwrap()
    }

    #[gpui_kit::test]
    fn a_file_opened_with_the_rail_open_lists_its_neighbours(cx: &mut TestAppContext) {
        let (_dir, _store, handle, view) = open_related_workspace(cx);
        open_file(cx, handle, &view, "patch_notes.txt");
        toggle_rail(cx, handle);
        for name in ["anchor.wav", "readme.md"] {
            open_file(cx, handle, &view, name);
            assert_eq!(
                first_hit_and_badge(cx, handle).0,
                "synth_photo.png",
                "for {name}"
            );
        }
    }

    #[gpui_kit::test]
    fn a_key_on_a_row_opens_its_file(cx: &mut TestAppContext) {
        const FIRST_ROW_AFTER_THE_HEADER: usize = 3;
        let (_dir, _store, handle, view) = open_related_workspace(cx);
        open_file(cx, handle, &view, "anchor.wav");
        toggle_rail(cx, handle);
        cx.update(App::clear_key_bindings);
        let rail = cx.read_entity(&view, |v, cx| v.stage_entity().read(cx).related.clone());
        for key in ["enter", "space"] {
            let (named, _) = first_hit_and_badge(cx, handle);
            cx.update_window(handle, |_, w, cx| {
                w.focus(&rail.read(cx).focus_handle.clone(), cx);
                for _ in 0..FIRST_ROW_AFTER_THE_HEADER {
                    w.focus_next(cx);
                }
            })
            .unwrap();
            press_and_release(cx, handle, key);
            let shown = cx.read_entity(&view, |v, cx| {
                let (explorer, shown) = v.state().read(cx).current_node().unwrap();
                explorer.tree().name(shown).to_owned()
            });
            assert_eq!(shown, named, "{key}");
        }
    }

    #[gpui_kit::test]
    fn an_index_change_keeps_the_rows_until_the_new_ones_land(cx: &mut TestAppContext) {
        let (_dir, _store, handle, view) = open_related_workspace(cx);
        open_file(cx, handle, &view, "synth_photo.png");
        toggle_rail(cx, handle);
        for (name, drawn) in [
            ("patch_notes.txt", ("related-hit", 0usize).into()),
            ("unindexed.txt", ElementId::from("related-empty")),
        ] {
            open_file(cx, handle, &view, name);
            cx.update_window(handle, |_, w, cx| {
                let stage = view.read(cx).stage_entity().clone();
                stage.update(cx, |stage, cx| {
                    stage.forward_index_event(&IndexEvent::IndexMoved, w, cx);
                });
                w.render_frame(cx);
                assert!(w.try_find("related-loading").is_none());
                assert!(w.find(drawn).visible());
            })
            .unwrap();
            cx.run_until_parked();
        }
    }

    fn open_in_two_parts(
        cx: &mut TestAppContext,
        name: &str,
        spans: Vec<SegmentSpan>,
        write: impl FnOnce(&std::path::Path),
    ) -> (Indexed, AnyWindowHandle, Entity<AppView>, Entity<Stage>) {
        let (start, end) = (along(0, 2, 1.0), along(1, 2, 1.0));
        let files = Indexed::new(&[
            ("near_start.txt", start.clone()),
            ("near_end.txt", end.clone()),
        ]);
        let path = files.root.join(name);
        write(&path);
        let parts = [(path.as_path(), [start, end].concat(), spans)];
        crate::search::seed_vectors_for_test(files.store.path(), &files.root, &parts).unwrap();
        let (handle, view) = files.open(cx, FolderLayout::Gallery);
        let stage = cx.read_entity(&view, |view, _| view.stage_entity().clone());
        (files, handle, view, stage)
    }

    fn at(name: &str, badge: &str) -> (String, Option<String>) {
        (name.to_owned(), Some(badge.to_owned()))
    }

    #[gpui_kit::test]
    fn the_rail_follows_the_playhead(cx: &mut TestAppContext) {
        let half = |start_ms| SegmentSpan {
            start_ms,
            end_ms: start_ms + 2_000,
        };
        let (_files, handle, view, stage) =
            open_in_two_parts(cx, "album.wav", vec![half(0), half(2_000)], |path| {
                let four_seconds = vec![700; 32_000];
                crate::audio::decode::write_test_wav(path, 8_000, 1, &four_seconds, None, None)
                    .unwrap();
            });
        open_file(cx, handle, &view, "near_start.txt");
        toggle_rail(cx, handle);
        open_file(cx, handle, &view, "album.wav");
        assert_eq!(
            first_hit_and_badge(cx, handle),
            at("near_start.txt", "0:00")
        );
        let audio = cx.read_entity(&stage, |stage, _| stage.audio.clone());
        audio.update(cx, |audio, cx| audio.seek_ms(3_000, cx));
        cx.run_until_parked();
        assert_eq!(first_hit_and_badge(cx, handle), at("near_end.txt", "0:02"));

        cx.update_window(handle, |_, w, cx| {
            stage.update(cx, |stage, cx| {
                stage.forward_index_event(&IndexEvent::IndexMoved, w, cx);
            });
        })
        .unwrap();
        assert_eq!(first_hit_and_badge(cx, handle), at("near_end.txt", "0:02"));
        cx.run_until_parked();
        assert_eq!(first_hit_and_badge(cx, handle), at("near_end.txt", "0:02"));
    }

    fn album(
        cx: &mut TestAppContext,
        second: Vec<f32>,
    ) -> (Indexed, AnyWindowHandle, Entity<Stage>) {
        let files = Indexed::new(&[
            ("near_start.txt", along(0, 2, 1.0)),
            ("also_start.txt", along(0, 2, 0.9)),
            ("near_end.txt", along(1, 2, 1.0)),
        ]);
        let path = files.root.join("album.wav");
        let four_seconds = vec![700; 32_000];
        crate::audio::decode::write_test_wav(&path, 8_000, 1, &four_seconds, None, None).unwrap();
        let spans = [0, 2_000].map(|start_ms| SegmentSpan {
            start_ms,
            end_ms: start_ms + 2_000,
        });
        let vectors = [along(0, 2, 1.0), second].concat();
        let parts = [(path.as_path(), vectors, spans.to_vec())];
        crate::search::seed_vectors_for_test(files.store.path(), &files.root, &parts).unwrap();
        let (handle, view) = files.open(cx, FolderLayout::Gallery);
        let stage = cx.read_entity(&view, |view, _| view.stage_entity().clone());
        open_file(cx, handle, &view, "album.wav");
        toggle_rail(cx, handle);
        (files, handle, stage)
    }

    fn rows(cx: &mut TestAppContext, stage: &Entity<Stage>) -> Vec<String> {
        cx.read_entity(stage, |stage, cx| {
            let hits = stage.related.read(cx).ordered_hits();
            let names = hits.iter().map(|hit| hit.path.file_name().unwrap());
            names.map(|name| name.to_string_lossy().into()).collect()
        })
    }

    #[gpui_kit::test]
    fn a_moment_like_nothing_lists_what_opening_the_file_there_does(cx: &mut TestAppContext) {
        let (_files, handle, stage) = album(cx, along(7, 8, 1.0));
        let audio = cx.read_entity(&stage, |stage, _| stage.audio.clone());
        audio.update(cx, |audio, cx| audio.seek_ms(3_000, cx));
        cx.run_until_parked();
        let followed = rows(cx, &stage);
        cx.update_window(handle, |_, w, cx| {
            stage.update(cx, |stage, cx| {
                stage.forward_index_event(&IndexEvent::IndexMoved, w, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        assert_eq!(followed, rows(cx, &stage));
        assert_ne!(followed, [""; 0]);
    }

    #[gpui_kit::test]
    fn the_focused_neighbour_is_the_one_that_opens(cx: &mut TestAppContext) {
        let (_files, _handle, stage) = album(cx, along(1, 0, 0.8));
        let related = cx.read_entity(&stage, |stage, _| stage.related.clone());
        let focused = |cx: &mut TestAppContext| {
            cx.read_entity(&related, |rail, _| {
                let hit = rail.ordered_hits().into_iter().nth(rail.focused_index?)?;
                hit.path.file_name().map(std::ffi::OsStr::to_os_string)
            })
        };
        related.update(cx, super::RelatedRail::move_focus_first);
        let first = focused(cx);
        let before = rows(cx, &stage);
        let audio = cx.read_entity(&stage, |stage, _| stage.audio.clone());
        audio.update(cx, |audio, cx| audio.seek_ms(3_000, cx));
        cx.run_until_parked();
        assert_ne!(before[0], rows(cx, &stage)[0], "the rows moved");
        assert!(first.is_some());
        assert_eq!(focused(cx), first);
    }

    #[gpui_kit::test]
    fn the_rail_goes_by_the_share_of_a_document_scrolled(cx: &mut TestAppContext) {
        let (_files, handle, view, stage) = open_in_two_parts(cx, "guide.md", Vec::new(), |path| {
            std::fs::write(path, "A paragraph of the guide.\n\n".repeat(400)).unwrap();
        });
        open_file(cx, handle, &view, "guide.md");
        let scroll_to = |cx: &mut TestAppContext, share: f32| {
            cx.update_window(handle, |_, w, cx| w.render_frame(cx))
                .unwrap();
            stage.update(cx, |stage, cx| {
                stage.text_views.scroll_markdown_fraction(share, cx);
            });
            cx.run_until_parked();
        };
        scroll_to(cx, 0.6);
        toggle_rail(cx, handle);
        assert_eq!(first_hit_and_badge(cx, handle), at("near_end.txt", "§ 2/2"));
        scroll_to(cx, 0.4);
        assert_eq!(
            first_hit_and_badge(cx, handle),
            at("near_start.txt", "§ 1/2")
        );

        open_file(cx, handle, &view, "near_end.txt");
        open_file(cx, handle, &view, "guide.md");
        assert_eq!(
            first_hit_and_badge(cx, handle),
            at("near_start.txt", "§ 1/2")
        );
    }
}
