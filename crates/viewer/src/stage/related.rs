//! Collapsible cross-modal "Related" rail shown beside the active Stage file
//! view (`STR-65`).
//!
//! Off by default so the Stage stays quiet and untouched until toggled via the
//! Title Bar rail button or `Cmd+Shift+L` / `Ctrl+Shift+L`. Loads top-12
//! nearest neighbors asynchronously from cached SQLite vectors without invoking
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
    AnyElement, App, Context, Entity, FontWeight, IntoElement, ObjectFit, ParentElement as _,
    Render, Role, SharedString, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    SvgRenderer, Task, TestSupportExt as _, Window, div, img, prelude::*, px,
};

use super::Load;
use super::gallery::disk_cache::DiskCache;
use super::gallery::read::{self as thumb_read, Read as ThumbRead};
use super::gallery::thumbs::{Look, Reading, Thumbs};
use crate::menus::REVEAL;
use crate::row::file_icon;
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

/// Parameters describing the workspace index scope for [`RelatedRail::sync`].
pub(super) struct RelatedQuery {
    pub store: Option<PathBuf>,
    pub profile: ModelProfile,
    pub roots: Vec<PathBuf>,
}

/// Collapsible right-side Related rail entity owned by [`super::Stage`].
pub(crate) struct RelatedRail {
    state: Entity<AppState>,
    target: Option<Arc<Path>>,
    active_moment: Option<SharedString>,
    last_moment_bucket: Option<(Arc<Path>, u64)>,
    hits: Vec<Hit>,
    error: Option<SharedString>,
    loading: bool,
    generation: u64,
    load: Option<NeighborLoad>,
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
            target: None,
            active_moment: None,
            last_moment_bucket: None,
            hits: Vec::new(),
            error: None,
            loading: false,
            generation: 0,
            load: None,
            thumbs: Thumbs::with_budget(RAIL_THUMB_BYTES),
            disk_cache,
            thumb_loads: HashMap::new(),
            svg: cx.svg_renderer(),
        }
    }

    /// Clears active results and cancels any in-flight neighbor or thumbnail loads.
    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        if self.target.is_none() && self.hits.is_empty() && self.error.is_none() && !self.loading {
            return;
        }
        self.generation += 1;
        self.target = None;
        self.active_moment = None;
        self.last_moment_bucket = None;
        self.hits.clear();
        self.error = None;
        self.loading = false;
        self.load = None;
        self.stop_thumbs();
        cx.notify();
    }

    /// Synchronizes the rail against the currently shown file `path`. No-ops
    /// when `path` matches the already-loaded target unless `force` is true.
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
        if !force && self.target.as_deref() == Some(path.as_ref()) {
            return;
        }
        self.generation += 1;
        let gen_id = self.generation;
        self.target = Some(Arc::clone(&path));
        self.active_moment = None;
        self.last_moment_bucket = None;
        self.hits.clear();
        self.error = None;
        self.stop_thumbs();
        let Some(store) = query.store else {
            self.loading = false;
            self.load = None;
            cx.notify();
            return;
        };
        let profile = query.profile;
        let roots = query.roots;
        self.loading = true;
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let query_path = Arc::clone(&path);
        let task = cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    search::hybrid::find_related_cached(
                        &store,
                        profile,
                        &roots,
                        &query_path,
                        RELATED_LIMIT,
                        &cancel,
                    )
                    .map_err(|err| format!("{err:#}"))
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                if this.generation != gen_id {
                    return;
                }
                this.loading = false;
                this.load = None;
                match result {
                    Ok(hits) => {
                        this.error = None;
                        this.hits = hits;
                        this.pump_thumbs(window, cx);
                    }
                    Err(err) => {
                        this.hits.clear();
                        this.error = Some(err.into());
                    }
                }
                cx.notify();
            });
        });
        self.load = Some(NeighborLoad { _task: task, stop });
        cx.notify();
    }

    /// Re-ranks related neighbors live for the active playback timestamp or scroll fraction.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "coarse bucket key for 2-second / 5%-scroll live companion debounce"
    )]
    pub(crate) fn sync_moment(
        &mut self,
        path: &Arc<Path>,
        moment: search::slab_cache::MomentQuery,
        query: RelatedQuery,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if self.target.as_deref() != Some(path.as_ref()) {
            return;
        }
        let bucket = match moment {
            search::slab_cache::MomentQuery::TimeMs(ms) => ms / 2_000,
            search::slab_cache::MomentQuery::Fraction(f) => {
                1_000_000 + (f.clamp(0.0, 1.0) * 20.0).round() as u64
            }
        };
        if self
            .last_moment_bucket
            .as_ref()
            .is_some_and(|(p, b)| p.as_ref() == path.as_ref() && *b == bucket)
        {
            return;
        }
        self.last_moment_bucket = Some((Arc::clone(path), bucket));
        let Some(store) = query.store else {
            return;
        };
        let profile = query.profile;
        let roots = query.roots;
        self.generation += 1;
        let gen_id = self.generation;
        let stop = Arc::new(AtomicBool::new(false));
        let query_path = Arc::clone(path);
        let task = cx.spawn_in(window, async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    search::slab_cache::related_hits_for_moment(
                        &store,
                        profile,
                        &roots,
                        &query_path,
                        moment,
                        0.15,
                        RELATED_LIMIT,
                    )
                    .ok()
                    .flatten()
                })
                .await;
            let _alive = this.update_in(cx, |this, window, cx| {
                if this.generation != gen_id {
                    return;
                }
                this.load = None;
                if let Some((hits, label)) = outcome {
                    this.active_moment = label.map(SharedString::from);
                    if !hits.is_empty() {
                        this.hits = hits;
                        this.pump_thumbs(window, cx);
                    }
                    cx.notify();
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
                                .tooltip("Open in Stage Search")
                                .accessibility_label("Open in Stage Search")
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
        let hover = theme
            .accent
            .opacity(if theme.is_dark() { 0.55 } else { 0.65 });

        h_flex()
            .id(("related-hit", flat_ix))
            .test_support()
            .role(Role::ListItem)
            .aria_label(name.clone())
            .w_full()
            .px_2()
            .py_1p5()
            .gap_2()
            .items_center()
            .rounded(theme.radius)
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_neighbor(&open_path, start_ms, cx);
            }))
            .context_menu(move |menu, _, _| {
                build_related_menu(menu, &menu_state, menu_target.as_deref(), &menu_path)
            })
            .child(render_rail_thumb(look, &ext, cx))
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
                            .truncate()
                            .text_color(theme.muted_foreground)
                            .child(parent),
                    ),
            )
            .when_some(score, |row, pct| {
                row.child(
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
                        .child(pct),
                )
            })
            .into_any_element()
    }
    fn render_groups(&mut self, roots: &[PathBuf], cx: &Context<Self>) -> AnyElement {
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
                rows.push(self.render_row(flat_ix, hit, roots, cx));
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let roots = self.state.read(cx).root_folders();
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
        } else if self.error.is_some() {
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
            self.render_groups(&roots, cx)
        };

        v_flex()
            .id("stage-related-rail")
            .test_support()
            .role(Role::Region)
            .aria_label("Related")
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
            .bg(gpui_kit::black().opacity(0.8))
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

fn relative_parent(path: &Path, roots: &[PathBuf]) -> SharedString {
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
    use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

    use crate::{AppView, Session, StageView};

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
        let unindexed = root.join("unindexed.txt");

        crate::audio::decode::write_test_wav(&anchor, 16_000, 1, &[900i16; 1600], None, None)
            .unwrap();
        image::RgbImage::from_pixel(24, 24, image::Rgb([190, 90, 50]))
            .save(&neighbor_img)
            .unwrap();
        std::fs::write(&neighbor_txt, "warm analog synth patch\n").unwrap();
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
}
