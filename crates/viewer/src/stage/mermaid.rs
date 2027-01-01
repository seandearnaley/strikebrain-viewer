mod file_view;

pub(super) use file_view::MermaidFileView;

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogEntrance, DialogFooter};
use gpui_kit::component::text::{MarkdownExtensions, MarkdownNode, MarkdownParseContext};
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _, ThemeMode, WindowExt as _, h_flex,
    v_flex,
};
use gpui_kit::{
    AnyElement, App, AppContext as _, Bounds, ClipboardItem, Context, CursorStyle, Entity,
    EntityId, FocusHandle, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent, ObjectFit,
    ParentElement as _, ParsedSvg, Pixels, Point, Render, RenderImage, Role, ScrollEvent,
    SharedString, Size, StatefulInteractiveElement as _, Styled as _, StyledImage as _,
    SvgRenderer, SvgSize, SvgTextFont, Task, TestSupportExt as _, Window, container_query, div,
    img, point, prelude::*, px,
};
use strikebrain_mermaid::{
    Appearance, CancelToken, DiagramTheme, MermaidRenderer, RenderOptions, TextFont, TextMetrics,
};

use super::cache::Lru;
use super::picture;
use crate::keys::{ZoomIn, ZoomOut, ZoomReset};
use crate::theme::{self, TABULAR_FIGURES};

const NODE_NAME: &str = "mermaid";
const CACHE_BUDGET_BYTES: usize = 128 * 1024 * 1024;
const CACHE_MAX_ENTRIES: usize = 64;
const MAX_IN_FLIGHT: usize = 2;
const METRICS_CACHE_CAP: usize = 4_096;
const INLINE_MAX_WIDTH: f32 = 620.0;
const INLINE_MAX_HEIGHT: f32 = 560.0;
const PLACEHOLDER_HEIGHT: f32 = 160.0;
const COPIED_RESET_DELAY: Duration = Duration::from_millis(1_500);
const INSPECTOR_ZOOM_STEP: f32 = 1.25;
const INSPECTOR_MIN_SCALE: f32 = 0.25;
const INSPECTOR_MAX_SCALE: f32 = 4.0;
const FITTED_EPSILON: f32 = 0.005;
const MAX_RASTER_LOGICAL_SIDE: f32 = 2_048.0;

pub(crate) fn is_mermaid_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mmd") || ext.eq_ignore_ascii_case("mermaid"))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WidthKey {
    text: String,
    family: String,
    size_bits: u32,
    weight: String,
    style: String,
}

pub(crate) struct GpuiTextMetrics {
    svg: SvgRenderer,
    cache: Mutex<HashMap<WidthKey, f32>>,
}

impl std::fmt::Debug for GpuiTextMetrics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuiTextMetrics").finish_non_exhaustive()
    }
}

impl GpuiTextMetrics {
    pub(crate) fn new(svg: SvgRenderer) -> Self {
        Self {
            svg,
            cache: Mutex::new(HashMap::new()),
        }
    }
}

impl TextMetrics for GpuiTextMetrics {
    fn measure_width(&self, text: &str, font: TextFont<'_>) -> Option<f32> {
        let key = WidthKey {
            text: text.to_owned(),
            family: font.family.to_owned(),
            size_bits: font.size.to_bits(),
            weight: font.weight.to_owned(),
            style: font.style.to_owned(),
        };
        if let Ok(cache) = self.cache.lock()
            && let Some(&width) = cache.get(&key)
        {
            return Some(width);
        }
        let width = self
            .svg
            .measure_text_width(
                text,
                &SvgTextFont {
                    family: font.family,
                    size: font.size,
                    weight: font.weight,
                    style: font.style,
                },
            )
            .ok()?;
        if width.is_finite()
            && width >= 0.0
            && let Ok(mut cache) = self.cache.lock()
        {
            if cache.len() >= METRICS_CACHE_CAP {
                cache.clear();
            }
            cache.insert(key, width);
        }
        Some(width)
    }
}

#[derive(Clone, Debug)]
struct MermaidBlock {
    instance_id: u64,
    source_hash: u64,
    source: SharedString,
}

#[derive(Clone)]
pub(crate) struct RenderedCard {
    pub(crate) image: Arc<RenderImage>,
    pub(crate) parsed: Arc<ParsedSvg>,
    pub(crate) width: f32,
    pub(crate) height: f32,
    pub(crate) family: SharedString,
    pub(crate) bytes: usize,
}

enum CardEntry {
    Ready(RenderedCard),
    Failed(SharedString),
    NoRoom { bytes: usize },
}

const NO_ROOM_MESSAGE: &str = "Diagram exceeds cache memory budget";

type RenderKey = (u64, bool);

#[derive(Default)]
struct DrawnBlocks {
    in_order: Vec<(RenderKey, SharedString)>,
    all: HashSet<RenderKey>,
}

pub(crate) struct MermaidDiagrams {
    document: Option<Arc<Path>>,
    entries: Lru<RenderKey, CardEntry>,
    max_entries: usize,
    drawing: DrawnBlocks,
    on_screen: DrawnBlocks,
    in_flight: HashMap<RenderKey, (CancelToken, Task<()>)>,
    show_source: HashSet<u64>,
    copied: Option<u64>,
    copied_task: Option<Task<()>>,
    view: Option<EntityId>,
    svg: SvgRenderer,
    metrics: Arc<GpuiTextMetrics>,
    light_renderer: Option<Arc<MermaidRenderer>>,
    dark_renderer: Option<Arc<MermaidRenderer>>,
}

impl std::fmt::Debug for MermaidDiagrams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MermaidDiagrams")
            .field("document", &self.document)
            .field("entries", &self.entries.len())
            .field("bytes", &self.entries.used())
            .field("in_flight", &self.in_flight.len())
            .finish_non_exhaustive()
    }
}

impl MermaidDiagrams {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        let svg = cx.svg_renderer();
        let metrics = Arc::new(GpuiTextMetrics::new(svg.clone()));
        cx.on_release(|this, cx| {
            for (_, (token, _)) in this.in_flight.drain() {
                token.cancel();
            }
            release_entries(this.entries.drain(), cx);
        })
        .detach();
        Self {
            document: None,
            entries: Lru::with_max_len(CACHE_BUDGET_BYTES, CACHE_MAX_ENTRIES),
            max_entries: CACHE_MAX_ENTRIES,
            drawing: DrawnBlocks::default(),
            on_screen: DrawnBlocks::default(),
            in_flight: HashMap::new(),
            show_source: HashSet::new(),
            copied: None,
            copied_task: None,
            view: None,
            svg,
            metrics,
            light_renderer: None,
            dark_renderer: None,
        }
    }

    pub(super) fn open(&mut self, document: &Arc<Path>, cx: &mut Context<Self>) {
        if self.document.as_ref() == Some(document) {
            return;
        }
        self.document = Some(Arc::clone(document));
        self.cancel_all();
        self.drawing = DrawnBlocks::default();
        self.on_screen = DrawnBlocks::default();
        self.show_source.clear();
        self.copied = None;
        self.copied_task = None;
        release_entries(self.entries.drain(), cx);
    }

    pub(super) fn leave_stage(&mut self, cx: &mut App) {
        self.cancel_all();
        self.on_screen = DrawnBlocks::default();
        release_entries(self.entries.make_room(|_| false), cx);
    }

    fn cancel_all(&mut self) {
        for (_, (token, _)) in self.in_flight.drain() {
            token.cancel();
        }
    }

    fn renderer(&mut self, is_dark: bool) -> Arc<MermaidRenderer> {
        let slot = if is_dark {
            &mut self.dark_renderer
        } else {
            &mut self.light_renderer
        };
        Arc::clone(slot.get_or_insert_with(|| build_renderer(is_dark, Arc::clone(&self.metrics))))
    }

    fn notify_host(&self, cx: &mut Context<Self>) {
        if let Some(view) = self.view {
            (**cx).notify(view);
        }
        cx.notify();
    }

    fn toggle_source(&mut self, instance_id: u64, cx: &mut Context<Self>) {
        if !self.show_source.remove(&instance_id) {
            self.show_source.insert(instance_id);
        }
        self.notify_host(cx);
    }

    fn copy_source(&mut self, instance_id: u64, source: &SharedString, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(source.to_string()));
        self.copied = Some(instance_id);
        self.copied_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_RESET_DELAY).await;
            let _alive = this.update(cx, |this, cx| {
                if this.copied == Some(instance_id) {
                    this.copied = None;
                    this.copied_task = None;
                    this.notify_host(cx);
                }
            });
        }));
        self.notify_host(cx);
    }

    fn kept_usage(&self, excluding: RenderKey) -> (usize, usize) {
        let mut count = 0;
        let mut bytes = 0usize;
        for (k, _) in self.entries.iter() {
            if *k != excluding && self.on_screen.all.contains(k) {
                count += 1;
                bytes = bytes.saturating_add(self.entries.cost(k).unwrap_or(0));
            }
        }
        (count, bytes)
    }

    fn has_room_for(&self, key: RenderKey, bytes: usize) -> bool {
        if bytes > self.entries.budget() {
            return false;
        }
        let (kept_count, kept_bytes) = self.kept_usage(key);
        kept_count < self.max_entries && kept_bytes.saturating_add(bytes) <= self.entries.budget()
    }

    fn needs_render(&self, key: RenderKey) -> bool {
        match self.entries.peek(&key) {
            None => self.has_room_for(key, 0),
            Some(CardEntry::NoRoom { bytes }) => self.has_room_for(key, *bytes),
            Some(CardEntry::Ready(_) | CardEntry::Failed(_)) => false,
        }
    }

    fn render_on_screen(&mut self, cx: &mut Context<Self>) {
        let pending: Vec<(RenderKey, SharedString)> = self
            .on_screen
            .in_order
            .iter()
            .filter(|(key, _)| !self.in_flight.contains_key(key) && self.needs_render(*key))
            .take(MAX_IN_FLIGHT.saturating_sub(self.in_flight.len()))
            .cloned()
            .collect();
        for (key, source) in pending {
            let is_dark = key.1;
            let renderer = self.renderer(is_dark);
            let svg = self.svg.clone();
            let cancel = CancelToken::new();
            let task_cancel = cancel.clone();
            let check_cancel = cancel.clone();
            let task = cx.spawn(async move |this, cx| {
                let result = cx
                    .background_spawn(async move {
                        render_card_blocking(
                            source.as_ref(),
                            INLINE_MAX_WIDTH,
                            &renderer,
                            &svg,
                            &task_cancel,
                        )
                    })
                    .await;
                let _alive = this.update(cx, |this, cx| {
                    let still_active = this.in_flight.remove(&key).is_some();
                    if still_active && !check_cancel.is_cancelled() {
                        this.landed(key, result, cx);
                    } else if let Ok(card) = result {
                        cx.drop_image(card.image, None);
                    }
                    this.render_on_screen(cx);
                });
            });
            self.in_flight.insert(key, (cancel, task));
        }
    }

    fn landed(
        &mut self,
        key: RenderKey,
        result: Result<RenderedCard, SharedString>,
        cx: &mut Context<Self>,
    ) {
        let (kept_count, kept_bytes) = self.kept_usage(key);
        if kept_count >= self.max_entries {
            if let Ok(card) = result {
                cx.drop_image(card.image, None);
            }
            self.notify_host(cx);
            return;
        }
        let (entry, cost) = match result {
            Ok(card) => {
                let bytes = card.bytes;
                if bytes <= self.entries.budget()
                    && kept_bytes.saturating_add(bytes) <= self.entries.budget()
                {
                    (CardEntry::Ready(card), bytes)
                } else {
                    cx.drop_image(card.image, None);
                    (CardEntry::NoRoom { bytes }, 0)
                }
            }
            Err(message) => (CardEntry::Failed(message), 0),
        };
        let on_screen = &self.on_screen.all;
        let evicted = self
            .entries
            .insert_keeping(key, entry, cost, |k| on_screen.contains(k));
        release_entries(evicted, cx);
        self.notify_host(cx);
    }

    fn render_block(
        &mut self,
        block: &MermaidBlock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.view = Some(window.current_view());
        let is_dark = cx.theme().is_dark();
        let key = (block.source_hash, is_dark);

        if self.drawing.in_order.is_empty() {
            let this = cx.weak_entity();
            window.defer(cx, move |_, cx| {
                let _alive = this.update(cx, |this, cx| {
                    this.on_screen = std::mem::take(&mut this.drawing);
                    this.render_on_screen(cx);
                });
            });
        }
        let over_entry_limit =
            !self.drawing.all.contains(&key) && self.drawing.all.len() >= self.max_entries;
        if !over_entry_limit && self.drawing.all.insert(key) {
            self.drawing.in_order.push((key, block.source.clone()));
        }

        let showing_source = self.show_source.contains(&block.instance_id);
        let is_copied = self.copied == Some(block.instance_id);
        let fallback_height = match self.entries.peek(&(block.source_hash, !is_dark)) {
            Some(CardEntry::Ready(prev)) => {
                let (_, h) = fit_inline(prev.width, prev.height);
                h
            }
            _ => PLACEHOLDER_HEIGHT,
        };
        let card_state = self
            .entries
            .get(&key)
            .map(|entry| match entry {
                CardEntry::Ready(card) => Ok(card.clone()),
                CardEntry::Failed(msg) => Err(msg.clone()),
                CardEntry::NoRoom { .. } => Err(SharedString::from(NO_ROOM_MESSAGE)),
            })
            .or_else(|| over_entry_limit.then(|| Err(SharedString::from(NO_ROOM_MESSAGE))));
        let (title_text, is_error) = match &card_state {
            Some(Ok(card)) => (card.family.clone(), false),
            Some(Err(_)) => (SharedString::from("Mermaid error"), true),
            None => (SharedString::from("Mermaid"), false),
        };
        let ready_card = card_state
            .as_ref()
            .and_then(|res| res.as_ref().ok())
            .cloned();
        let header = render_card_header(
            CardHeaderArgs {
                entity: cx.entity(),
                svg: self.svg.clone(),
                instance_id: block.instance_id,
                source: block.source.clone(),
                title_text: title_text.clone(),
                is_error,
                showing_source,
                is_copied,
                ready_card,
            },
            cx,
        );
        let body = render_card_body(
            block.instance_id,
            &block.source,
            &self.svg,
            card_state,
            showing_source,
            fallback_height,
            cx,
        );
        let theme = cx.theme();
        v_flex()
            .id(("mermaid-block", block.instance_id))
            .test_support()
            .role(Role::Group)
            .aria_label(title_text)
            .w_full()
            .rounded(theme.radius)
            .border_1()
            .border_color(if is_error {
                theme.danger.opacity(0.45)
            } else {
                theme.border
            })
            .bg(theme.sidebar)
            .overflow_hidden()
            .child(header)
            .child(body)
            .into_any_element()
    }
}

struct CardHeaderArgs {
    entity: Entity<MermaidDiagrams>,
    svg: SvgRenderer,
    instance_id: u64,
    source: SharedString,
    title_text: SharedString,
    is_error: bool,
    showing_source: bool,
    is_copied: bool,
    ready_card: Option<RenderedCard>,
}

fn render_card_header(args: CardHeaderArgs, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let instance_id = args.instance_id;
    let is_error = args.is_error;
    let title_text = args.title_text.clone();
    let actions = render_card_actions(args, cx);
    h_flex()
        .h_8()
        .w_full()
        .px_3()
        .justify_between()
        .items_center()
        .border_b_1()
        .border_color(theme.border)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            h_flex()
                .gap_1p5()
                .items_center()
                .when(is_error, |row| {
                    row.child(
                        Icon::new(Icons::TriangleAlert)
                            .xsmall()
                            .text_color(theme.danger),
                    )
                })
                .child(
                    div()
                        .id(("mermaid-title", instance_id))
                        .test_support()
                        .text_xs()
                        .text_color(if is_error {
                            theme.danger
                        } else {
                            theme.muted_foreground
                        })
                        .child(title_text),
                ),
        )
        .child(actions)
}

fn render_card_actions(args: CardHeaderArgs, cx: &App) -> impl IntoElement + use<> {
    let theme = cx.theme();
    let instance_id = args.instance_id;
    let toggle_button = args.ready_card.as_ref().map(|_| {
        let label = if args.showing_source {
            "Diagram"
        } else {
            "Source"
        };
        let tip = if args.showing_source {
            "Show rendered diagram"
        } else {
            "Show Mermaid source"
        };
        let entity = args.entity.clone();
        Button::new(("mermaid-toggle", instance_id))
            .label(label)
            .ghost()
            .xsmall()
            .compact()
            .tooltip(tip)
            .accessibility_label(tip)
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                entity.update(cx, |this, cx| this.toggle_source(instance_id, cx));
            })
    });
    let copy_button = {
        let entity = args.entity.clone();
        let source = args.source.clone();
        let icon = if args.is_copied {
            Icons::Check
        } else {
            Icons::Copy
        };
        let tip = if args.is_copied {
            "Copied Mermaid source"
        } else {
            "Copy Mermaid source"
        };
        Button::new(("mermaid-copy", instance_id))
            .icon(Icon::new(icon).text_color(if args.is_copied {
                theme.success
            } else {
                theme.muted_foreground
            }))
            .when(args.is_copied, |btn| btn.label("Copied"))
            .ghost()
            .xsmall()
            .compact()
            .tooltip(tip)
            .accessibility_label(tip)
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                entity.update(cx, |this, cx| this.copy_source(instance_id, &source, cx));
            })
    };
    let expand_button = args.ready_card.map(|card| {
        let source = args.source.clone();
        let svg = args.svg.clone();
        Button::new(("mermaid-expand", instance_id))
            .icon(Icon::new(Icons::Maximize2).text_color(theme.muted_foreground))
            .ghost()
            .xsmall()
            .compact()
            .tooltip("Expand diagram")
            .accessibility_label("Expand diagram")
            .on_click(move |_, window, cx| {
                cx.stop_propagation();
                open_inspector(card.clone(), source.clone(), svg.clone(), window, cx);
            })
    });
    h_flex()
        .gap_1()
        .items_center()
        .children(toggle_button)
        .child(copy_button)
        .children(expand_button)
}

fn render_card_body(
    instance_id: u64,
    source: &SharedString,
    svg: &SvgRenderer,
    card_state: Option<Result<RenderedCard, SharedString>>,
    showing_source: bool,
    fallback_height: f32,
    cx: &App,
) -> AnyElement {
    match card_state {
        Some(Ok(card)) if !showing_source => {
            let (disp_w, disp_h) = fit_inline(card.width, card.height);
            let expand_card = card.clone();
            let expand_source = source.clone();
            let expand_svg = svg.clone();
            div()
                .id(("mermaid-diagram", instance_id))
                .test_support()
                .role(Role::Image)
                .aria_label(format!("{} diagram", card.family))
                .w_full()
                .p_4()
                .flex()
                .justify_center()
                .items_center()
                .on_mouse_down(MouseButton::Left, move |event, window, cx| {
                    if event.click_count == 2 {
                        cx.stop_propagation();
                        open_inspector(
                            expand_card.clone(),
                            expand_source.clone(),
                            expand_svg.clone(),
                            window,
                            cx,
                        );
                    }
                })
                .child(
                    img(card.image)
                        .id(("mermaid-img", instance_id))
                        .w(px(disp_w))
                        .h(px(disp_h))
                        .max_w_full()
                        .object_fit(ObjectFit::Contain),
                )
                .into_any_element()
        }
        Some(Ok(_)) => render_source_block(instance_id, source, None, Some(px(480.)), cx),
        Some(Err(error)) => {
            render_source_block(instance_id, source, Some(&error), Some(px(480.)), cx)
        }
        None => div()
            .id(("mermaid-pending", instance_id))
            .test_support()
            .w_full()
            .h(px(fallback_height + 32.0))
            .into_any_element(),
    }
}

fn render_source_block(
    instance_id: u64,
    source: &SharedString,
    error: Option<&SharedString>,
    max_height: Option<Pixels>,
    cx: &App,
) -> AnyElement {
    let theme = cx.theme();
    let lines: Vec<String> = source
        .lines()
        .map(|line| {
            if line.is_empty() {
                " ".to_owned()
            } else {
                line.to_owned()
            }
        })
        .collect();
    v_flex()
        .w_full()
        .when(max_height.is_none(), Styled::size_full)
        .when_some(error.cloned(), |col, msg| {
            col.child(
                div()
                    .id(("mermaid-error", instance_id))
                    .test_support()
                    .role(Role::Alert)
                    .aria_label(msg.clone())
                    .w_full()
                    .px_3()
                    .py_2()
                    .bg(theme.danger.opacity(0.10))
                    .border_b_1()
                    .border_color(theme.danger.opacity(0.25))
                    .text_xs()
                    .text_color(theme.danger)
                    .child(msg),
            )
        })
        .child(
            div()
                .id(("mermaid-source", instance_id))
                .test_support()
                .role(Role::Group)
                .aria_label("Mermaid source")
                .w_full()
                .when_some(max_height, Styled::max_h)
                .when(max_height.is_none(), |el| el.flex_1().min_h_0())
                .overflow_scroll()
                .bg(theme.background)
                .p_3()
                .font_family(theme.mono_font_family.clone())
                .text_xs()
                .text_color(theme.foreground)
                .child(
                    v_flex().gap_0().children(
                        lines
                            .into_iter()
                            .map(|line| div().whitespace_nowrap().child(line)),
                    ),
                ),
        )
        .into_any_element()
}

pub(super) fn markdown_extensions(diagrams: Entity<MermaidDiagrams>) -> MarkdownExtensions {
    MarkdownExtensions::default()
        .block_parser(parse_mermaid_block)
        .block_renderer(NODE_NAME, move |node, window, cx| {
            let Some(block) = node.data::<MermaidBlock>() else {
                return div().into_any_element();
            };
            diagrams.update(cx, |diagrams, cx| diagrams.render_block(block, window, cx))
        })
}

fn parse_mermaid_block(
    node: &markdown::mdast::Node,
    cx: &MarkdownParseContext<'_>,
) -> Option<MarkdownNode> {
    let markdown::mdast::Node::Code(code) = node else {
        return None;
    };
    let lang = code.lang.as_deref()?.trim();
    if !lang.eq_ignore_ascii_case("mermaid") {
        return None;
    }
    let source_hash = hash_source(&code.value);
    let offset = code
        .position
        .as_ref()
        .map_or(0, |pos| pos.start.offset)
        .saturating_add(cx.offset());
    let instance_id = hash_instance(source_hash, offset);
    let source: SharedString = code.value.clone().into();
    let markdown = cx.node_source(node).unwrap_or_default().to_owned();
    Some(
        MarkdownNode::new(
            NODE_NAME,
            MermaidBlock {
                instance_id,
                source_hash,
                source,
            },
        )
        .text(code.value.clone())
        .markdown(markdown)
        .accessibility_label("Mermaid diagram"),
    )
}

pub(crate) fn build_renderer(is_dark: bool, metrics: Arc<GpuiTextMetrics>) -> Arc<MermaidRenderer> {
    let (mode, appearance) = if is_dark {
        (ThemeMode::Dark, Appearance::Dark)
    } else {
        (ThemeMode::Light, Appearance::Light)
    };
    let palette = theme::mermaid_palette(mode);
    let diagram_theme = DiagramTheme::Palette {
        appearance,
        palette: Box::new(palette),
    };
    Arc::new(
        MermaidRenderer::new(diagram_theme)
            .expect("app mermaid palette compiles")
            .with_text_metrics(metrics),
    )
}

pub(crate) fn render_card_blocking(
    source: &str,
    container_width: f32,
    renderer: &MermaidRenderer,
    svg: &SvgRenderer,
    cancel: &CancelToken,
) -> Result<RenderedCard, SharedString> {
    let options = RenderOptions {
        container_width,
        ..RenderOptions::default()
    };
    let diagram = renderer
        .render(source, &options, cancel)
        .map_err(|err| SharedString::from(err.to_string()))?;
    picture::check_svg(diagram.svg.as_bytes())
        .map_err(|err| SharedString::from(err.to_string()))?;
    let parsed = svg
        .parse_svg(diagram.svg.as_bytes())
        .map_err(|err| SharedString::from(err.to_string()))?;
    let image = svg
        .render_parsed(&parsed, 1.0_f32)
        .map_err(|err| SharedString::from(err.to_string()))?;
    let bytes = render_image_bytes(&image);
    Ok(RenderedCard {
        image,
        parsed: Arc::new(parsed),
        width: diagram.width,
        height: diagram.height,
        family: family_label(&diagram.family),
        bytes,
    })
}

fn render_image_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .filter_map(|frame| image.as_bytes(frame))
        .map(<[u8]>::len)
        .sum()
}

fn release_entries(entries: impl IntoIterator<Item = CardEntry>, cx: &mut App) {
    for entry in entries {
        if let CardEntry::Ready(card) = entry {
            cx.drop_image(card.image, None);
        }
    }
}

fn hash_source(source: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in source.as_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn hash_instance(source_hash: u64, offset: usize) -> u64 {
    let mut hash = source_hash ^ 0x9e37_79b9_7f4a_7c15;
    for byte in (offset as u64).to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

fn fit_inline(width: f32, height: f32) -> (f32, f32) {
    let w = if width.is_finite() && width > 1.0 {
        width
    } else {
        INLINE_MAX_WIDTH
    };
    let h = if height.is_finite() && height > 1.0 {
        height
    } else {
        PLACEHOLDER_HEIGHT
    };
    let scale = (INLINE_MAX_WIDTH / w).min(INLINE_MAX_HEIGHT / h).min(1.0);
    ((w * scale).max(1.0), (h * scale).max(1.0))
}

pub(crate) fn family_label(family: &str) -> SharedString {
    match family.trim().to_ascii_lowercase().as_str() {
        "flowchart" | "flowchart-v2" | "flowchart-elk" | "graph" => "Flowchart",
        "sequence" | "sequencediagram" => "Sequence",
        "state" | "statediagram" | "statediagram-v2" => "State",
        "class" | "classdiagram" | "classdiagram-v2" => "Class",
        "er" | "erdiagram" => "ER Diagram",
        "gantt" => "Gantt",
        "pie" => "Pie Chart",
        "mindmap" => "Mindmap",
        "timeline" => "Timeline",
        "gitgraph" | "git-graph" => "Git Graph",
        "journey" => "User Journey",
        "quadrant" | "quadrantchart" => "Quadrant",
        "requirement" | "requirementdiagram" => "Requirement",
        "c4" | "c4context" | "c4container" | "c4component" | "c4dynamic" | "c4deployment" => "C4",
        "sankey" | "sankey-beta" => "Sankey",
        "xychart" | "xychart-beta" => "XY Chart",
        "block" | "block-beta" => "Block",
        "packet" | "packet-beta" => "Packet",
        "kanban" => "Kanban",
        "architecture" | "architecture-beta" => "Architecture",
        "radar" | "radar-beta" => "Radar",
        "treemap" | "treemap-beta" => "Treemap",
        "zenuml" => "ZenUML",
        "usecase" => "Use Case",
        "eventmodeling" => "Event Modeling",
        "treeview" => "Tree View",
        "agentflow" => "Agent Flow",
        "json" => "JSON",
        "" => "Diagram",
        other => {
            let mut chars = other.chars();
            let title = match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Diagram".to_owned(),
            };
            return title.into();
        }
    }
    .into()
}

fn raster_bucket(scale: f32, width: f32, height: f32) -> f32 {
    let max_side = width.max(height).max(1.0);
    let max_safe = (MAX_RASTER_LOGICAL_SIDE / max_side).clamp(1.0, 4.0);
    let wanted: f32 = if scale > 2.5 {
        4.0
    } else if scale > 1.25 {
        2.0
    } else {
        1.0
    };
    wanted.min(max_safe)
}

#[derive(Clone, Copy, Debug)]
struct InspectorFrame {
    viewport: Size<Pixels>,
    native: Size<Pixels>,
    fit: f32,
}

impl InspectorFrame {
    fn offset(self, pan: Point<f32>, scale: f32) -> Point<Pixels> {
        let drawn = self.native.map(|axis| axis * scale);
        self.constrain(point(drawn.width * pan.x, drawn.height * pan.y), scale)
    }

    fn pan(self, offset: Point<Pixels>, scale: f32) -> Point<f32> {
        let offset = self.constrain(offset, scale);
        let drawn = self.native.map(|axis| axis * scale);
        point(offset.x / drawn.width, offset.y / drawn.height)
    }

    fn constrain(self, offset: Point<Pixels>, scale: f32) -> Point<Pixels> {
        let excess = self.native.map(|axis| axis * scale).center() - self.viewport.center();
        let bound = |delta: Pixels, limit: Pixels| {
            let limit = limit.max(px(0.));
            delta.clamp(-limit, limit)
        };
        point(bound(offset.x, excess.x), bound(offset.y, excess.y))
    }
}

struct MermaidInspectorView {
    card: RenderedCard,
    svg: SvgRenderer,
    focus_handle: FocusHandle,
    display_image: Arc<RenderImage>,
    extra_image: Option<Arc<RenderImage>>,
    raster_scale: f32,
    pending_scale: Option<f32>,
    raster_task: Option<Task<()>>,
    scale: Option<f32>,
    pan: Point<f32>,
    drag: Option<Point<Pixels>>,
    frame: Rc<Cell<Option<InspectorFrame>>>,
}

impl MermaidInspectorView {
    fn new(card: RenderedCard, svg: SvgRenderer, cx: &mut Context<Self>) -> Self {
        let display_image = Arc::clone(&card.image);
        let focus_handle = cx.focus_handle();
        cx.on_release(|this, cx| {
            this.raster_task = None;
            if let Some(extra) = this.extra_image.take() {
                cx.drop_image(extra, None);
            }
        })
        .detach();
        Self {
            card,
            svg,
            focus_handle,
            display_image,
            extra_image: None,
            raster_scale: 1.0,
            pending_scale: None,
            raster_task: None,
            scale: None,
            pan: Point::default(),
            drag: None,
            frame: Rc::new(Cell::new(None)),
        }
    }

    fn zoom_in(&mut self, cx: &mut Context<Self>) {
        if let Some(frame) = self.frame.get()
            && frame.fit > 0.0
        {
            let target = self.scale.unwrap_or(frame.fit) * INSPECTOR_ZOOM_STEP;
            self.set_scale(frame, target, Point::default(), cx);
        }
    }

    fn zoom_out(&mut self, cx: &mut Context<Self>) {
        if let Some(frame) = self.frame.get()
            && frame.fit > 0.0
        {
            let target = self.scale.unwrap_or(frame.fit) / INSPECTOR_ZOOM_STEP;
            self.set_scale(frame, target, Point::default(), cx);
        }
    }

    fn set_scale(
        &mut self,
        frame: InspectorFrame,
        scale: f32,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let old = self.scale.unwrap_or(frame.fit);
        let min_scale = frame.fit.min(INSPECTOR_MIN_SCALE);
        let max_scale = frame.fit.max(INSPECTOR_MAX_SCALE);
        let new = scale.clamp(min_scale, max_scale);
        let offset = frame.offset(self.pan, old);
        self.pan = frame.pan(anchor - (anchor - offset) * (new / old), new);
        self.scale = Some(new);
        self.ensure_sharp_raster(new, cx);
        cx.notify();
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.scale = None;
        self.pan = Point::default();
        self.drag = None;
        cx.notify();
    }

    fn toggle_fit_actual(
        &mut self,
        frame: InspectorFrame,
        anchor: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.drag = None;
        if self.is_fitted(frame) {
            let target = if (frame.fit - 1.0).abs() > 0.01 {
                1.0
            } else {
                2.0
            };
            self.set_scale(frame, target, anchor, cx);
        } else {
            self.reset(cx);
        }
    }

    fn is_fitted(&self, frame: InspectorFrame) -> bool {
        self.scale
            .is_none_or(|s| (s - frame.fit).abs() < FITTED_EPSILON)
    }

    fn ensure_sharp_raster(&mut self, scale: f32, cx: &mut Context<Self>) {
        let bucket = raster_bucket(scale, self.card.width, self.card.height);
        if bucket <= self.raster_scale + 0.01
            || self
                .pending_scale
                .is_some_and(|pending| (pending - bucket).abs() < 0.01)
        {
            return;
        }
        self.pending_scale = Some(bucket);
        let parsed = Arc::clone(&self.card.parsed);
        let svg = self.svg.clone();
        self.raster_task = Some(cx.spawn(async move |this, cx| {
            let rendered = cx
                .background_spawn(async move {
                    svg.render_parsed(&parsed, SvgSize::ScaleFactor(bucket))
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                this.raster_task = None;
                this.pending_scale = None;
                if let Ok(image) = rendered {
                    if let Some(prev) = this.extra_image.replace(Arc::clone(&image)) {
                        cx.drop_image(prev, None);
                    }
                    this.display_image = image;
                    this.raster_scale = bucket;
                    cx.notify();
                }
            });
        }));
    }
}

impl Render for MermaidInspectorView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let canvas_height = (window.viewport_size().height - px(220.)).clamp(px(340.), px(720.));
        let native = Size {
            width: px(self.card.width.max(1.0)),
            height: px(self.card.height.max(1.0)),
        };
        let entity = cx.entity();
        let display_image = Arc::clone(&self.display_image);
        let label = format!("{} diagram", self.card.family);
        let zoom_scale = self.scale;
        let zoom_pan = self.pan;
        let is_dragging = self.drag.is_some();
        let frame_slot = Rc::clone(&self.frame);
        let viewport_bounds = Rc::new(Cell::new(Bounds::default()));
        let measured = Rc::clone(&viewport_bounds);

        div()
            .on_children_prepainted(move |bounds, _, _| {
                if let Some(child) = bounds.first() {
                    measured.set(*child);
                }
            })
            .id("mermaid-inspector")
            .test_support()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.zoom_in(cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.zoom_out(cx);
                cx.stop_propagation();
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.reset(cx);
                cx.stop_propagation();
            }))
            .role(Role::Group)
            .aria_label(label.clone())
            .w_full()
            .h(canvas_height)
            .rounded(theme.radius)
            .border_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .overflow_hidden()
            .child(container_query(move |size, window, cx| {
                let inset = px(24.);
                let inner = Size {
                    width: (size.width - inset * 2.).max(px(1.)),
                    height: (size.height - inset * 2.).max(px(1.)),
                };
                let fit = (inner.width / native.width)
                    .min(inner.height / native.height)
                    .min(1.0);
                let frame = InspectorFrame {
                    viewport: size,
                    native,
                    fit,
                };
                frame_slot.set(Some(frame));
                let scale = zoom_scale.unwrap_or(fit);
                let is_fitted = zoom_scale.is_none_or(|s| (s - fit).abs() < FITTED_EPSILON);
                let is_actual = !is_fitted && (scale - 1.0).abs() < FITTED_EPSILON;
                let drawn = native.map(|axis| axis * scale);
                let origin = size.center() - drawn.center() + frame.offset(zoom_pan, scale);
                let can_pan = drawn.width > size.width || drawn.height > size.height;

                let hud =
                    render_inspector_hud(&entity, frame, scale, is_fitted, is_actual, window, cx);
                render_inspector_surface(
                    &entity,
                    InspectorSurfaceArgs {
                        frame,
                        origin,
                        drawn,
                        can_pan,
                        is_dragging,
                        viewport_bounds,
                        display_image,
                    },
                    hud,
                    window,
                )
            }))
    }
}

struct InspectorSurfaceArgs {
    frame: InspectorFrame,
    origin: Point<Pixels>,
    drawn: Size<Pixels>,
    can_pan: bool,
    is_dragging: bool,
    viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
    display_image: Arc<RenderImage>,
}

fn render_inspector_hud(
    entity: &Entity<MermaidInspectorView>,
    frame: InspectorFrame,
    scale: f32,
    is_fitted: bool,
    is_actual: bool,
    window: &Window,
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    h_flex()
        .id("mermaid-inspector-hud")
        .test_support()
        .items_center()
        .gap_0p5()
        .px_2()
        .py_1()
        .rounded_full()
        .bg(theme
            .popover
            .opacity(if theme.is_dark() { 0.88 } else { 0.92 }))
        .border_1()
        .border_color(theme.border)
        .shadow_md()
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .child(
            Button::new("mermaid-zoom-out")
                .label("−")
                .small()
                .compact()
                .ghost()
                .tooltip("Zoom out")
                .accessibility_label("Zoom out")
                .on_click(window.listener_for(entity, move |view, _, _, cx| {
                    view.set_scale(frame, scale / INSPECTOR_ZOOM_STEP, Point::default(), cx);
                })),
        )
        .child(
            Button::new("mermaid-zoom-actual")
                .label(format!("{:.0}%", scale * 100.0))
                .font_features(TABULAR_FIGURES.clone())
                .small()
                .compact()
                .ghost()
                .selected(is_actual)
                .tooltip("Actual size (100%)")
                .accessibility_label("Actual size (100%)")
                .on_click(window.listener_for(entity, move |view, _, _, cx| {
                    view.set_scale(frame, 1.0, Point::default(), cx);
                })),
        )
        .child(
            Button::new("mermaid-zoom-in")
                .label("+")
                .small()
                .compact()
                .ghost()
                .tooltip("Zoom in")
                .accessibility_label("Zoom in")
                .on_click(window.listener_for(entity, move |view, _, _, cx| {
                    view.set_scale(frame, scale * INSPECTOR_ZOOM_STEP, Point::default(), cx);
                })),
        )
        .child(
            Button::new("mermaid-zoom-fit")
                .label("Fit")
                .small()
                .compact()
                .ghost()
                .selected(is_fitted)
                .tooltip("Fit to window")
                .accessibility_label("Fit to window")
                .on_click(window.listener_for(entity, move |view, _, _, cx| {
                    view.reset(cx);
                })),
        )
}

fn render_inspector_surface<E: IntoElement + 'static>(
    entity: &Entity<MermaidInspectorView>,
    args: InspectorSurfaceArgs,
    hud: E,
    window: &Window,
) -> impl IntoElement + use<E> {
    let frame = args.frame;
    let fit = frame.fit;
    let can_pan = args.can_pan;
    let down_bounds = Rc::clone(&args.viewport_bounds);
    let scroll_bounds = Rc::clone(&args.viewport_bounds);
    div()
        .relative()
        .size_full()
        .overflow_hidden()
        .when(args.is_dragging, |el| el.cursor(CursorStyle::ClosedHand))
        .when(!args.is_dragging && can_pan, |el| {
            el.cursor(CursorStyle::OpenHand)
        })
        .on_mouse_down(
            MouseButton::Left,
            window.listener_for(entity, move |view, event: &MouseDownEvent, _, cx| {
                if event.click_count == 2 && fit > 0.0 {
                    view.toggle_fit_actual(frame, event.position - down_bounds.get().center(), cx);
                    return;
                }
                view.drag = can_pan.then_some(event.position);
                cx.notify();
            }),
        )
        .on_scroll(
            window.listener_for(entity, move |view, event: &ScrollEvent, _, cx| {
                let delta = event.delta.pixel_delta(px(32.)).y;
                if delta == px(0.) || fit <= 0.0 {
                    return;
                }
                let factor = 2_f32.powf(delta / px(128.));
                view.set_scale(
                    frame,
                    view.scale.unwrap_or(fit) * factor,
                    event.position - scroll_bounds.get().center(),
                    cx,
                );
                cx.stop_propagation();
            }),
        )
        .on_mouse_move(
            window.listener_for(entity, move |view, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    if view.drag.take().is_some() {
                        cx.notify();
                    }
                    return;
                }
                if let Some(last) = view.drag {
                    let current = view.scale.unwrap_or(fit);
                    let offset = frame.offset(view.pan, current);
                    view.pan = frame.pan(offset + (event.position - last), current);
                    view.drag = Some(event.position);
                    cx.notify();
                }
            }),
        )
        .on_mouse_up(
            MouseButton::Left,
            window.listener_for(entity, |view, _, _, cx| {
                if view.drag.take().is_some() {
                    cx.notify();
                }
            }),
        )
        .on_mouse_up_out(
            MouseButton::Left,
            window.listener_for(entity, |view, _, _, cx| {
                if view.drag.take().is_some() {
                    cx.notify();
                }
            }),
        )
        .child(
            div()
                .id("mermaid-inspector-diagram")
                .test_support()
                .absolute()
                .left(args.origin.x)
                .top(args.origin.y)
                .w(args.drawn.width)
                .h(args.drawn.height)
                .child(
                    img(args.display_image)
                        .id("mermaid-inspector-image")
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                ),
        )
        .child(
            div()
                .absolute()
                .bottom_2()
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(hud),
        )
}

struct InspectorCopyButton {
    source: SharedString,
    copied: bool,
    reset_task: Option<Task<()>>,
}

impl InspectorCopyButton {
    const fn new(source: SharedString) -> Self {
        Self {
            source,
            copied: false,
            reset_task: None,
        }
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(self.source.to_string()));
        self.copied = true;
        cx.notify();
        self.reset_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(COPIED_RESET_DELAY).await;
            let _alive = this.update(cx, |this, cx| {
                this.copied = false;
                this.reset_task = None;
                cx.notify();
            });
        }));
    }
}

impl Render for InspectorCopyButton {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (icon, label, color) = if self.copied {
            (Icons::Check, "Copied", theme.success)
        } else {
            (Icons::Copy, "Copy Source", theme.muted_foreground)
        };
        Button::new("mermaid-inspector-copy")
            .ghost()
            .small()
            .icon(Icon::new(icon).text_color(color))
            .label(label)
            .on_click(cx.listener(|this, _, _, cx| this.copy(cx)))
    }
}

pub(crate) fn open_inspector(
    card: RenderedCard,
    source: SharedString,
    svg: SvgRenderer,
    window: &mut Window,
    cx: &mut App,
) {
    let title = card.family.clone();
    let dialog_width = (window.viewport_size().width - px(96.)).clamp(px(560.), px(1080.));
    let body = cx.new(|cx| MermaidInspectorView::new(card, svg, cx));
    let focus = body.read(cx).focus_handle.clone();
    let copy_button = cx.new(|_| InspectorCopyButton::new(source));

    window.open_dialog(cx, move |dialog, _, _| {
        let body = body.clone();
        let copy_button = copy_button.clone();
        let done = Button::new("mermaid-inspector-done")
            .small()
            .label("Done")
            .on_click(|_, window, cx| window.close_dialog(cx));
        let footer = DialogFooter::new()
            .w_full()
            .justify_between()
            .items_center()
            .child(copy_button)
            .child(done);

        dialog
            .title(title.clone())
            .width(dialog_width)
            .centered()
            .entrance(DialogEntrance::None)
            .content(move |content, _, _| {
                content
                    .min_h_0()
                    .overflow_hidden()
                    .gap_0()
                    .child(body.clone())
            })
            .footer(footer)
    });
    window.focus(&focus, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_differ_by_source_and_offset() {
        let a = hash_source("flowchart LR\nA-->B");
        let b = hash_source("flowchart LR\nA-->C");
        assert_ne!(a, b);
        assert_ne!(hash_instance(a, 0), hash_instance(a, 42));
    }

    #[test]
    fn family_labels_are_human_friendly() {
        assert_eq!(family_label("flowchart"), "Flowchart");
        assert_eq!(family_label("sequence"), "Sequence");
        assert_eq!(family_label("er"), "ER Diagram");
        assert_eq!(family_label("pie"), "Pie Chart");
        assert_eq!(family_label("gitGraph"), "Git Graph");
        assert_eq!(family_label("usecase"), "Use Case");
        assert_eq!(family_label("eventmodeling"), "Event Modeling");
        assert_eq!(family_label("treeView"), "Tree View");
        assert_eq!(family_label("agentflow"), "Agent Flow");
        assert_eq!(family_label("json"), "JSON");
        assert_eq!(family_label("custom"), "Custom");
        assert_eq!(family_label(""), "Diagram");
    }

    #[test]
    fn inline_fit_never_upscales_and_respects_bounds() {
        assert_eq!(fit_inline(320.0, 180.0), (320.0, 180.0));
        let (w, h) = fit_inline(1240.0, 400.0);
        assert!((w - INLINE_MAX_WIDTH).abs() < 0.01);
        assert!((h - 200.0).abs() < 0.01);
        let (w, h) = fit_inline(300.0, 1120.0);
        assert!((h - INLINE_MAX_HEIGHT).abs() < 0.01);
        assert!((w - 150.0).abs() < 0.01);
    }

    #[test]
    fn raster_bucket_stays_within_safe_bounds() {
        assert!((raster_bucket(1.0, 600.0, 400.0) - 1.0).abs() < 0.01);
        assert!((raster_bucket(1.8, 600.0, 400.0) - 2.0).abs() < 0.01);
        assert!((raster_bucket(3.5, 400.0, 300.0) - 4.0).abs() < 0.01);
        assert!(raster_bucket(4.0, 2000.0, 400.0) <= 1.05);
    }

    #[gpui_kit::test]
    fn cache_admission_enforces_byte_and_entry_limits_for_visible_diagrams(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let make_card = |svg: &SvgRenderer, bytes: usize| {
            let parsed = svg
                .parse_svg(
                    b"<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"10\" height=\"10\"/>",
                )
                .unwrap();
            let image = svg.render_parsed(&parsed, 1.0_f32).unwrap();
            RenderedCard {
                image,
                parsed: Arc::new(parsed),
                width: 10.0,
                height: 10.0,
                family: SharedString::from("Flowchart"),
                bytes,
            }
        };

        let diagrams = cx.new(|cx| {
            let mut d = MermaidDiagrams::new(cx);
            d.entries = Lru::with_max_len(100, 2);
            d.max_entries = 2;
            d
        });

        diagrams.update(cx, |d, cx| {
            let svg = d.svg.clone();
            let k1 = (1, false);
            let k2 = (2, false);
            let k3 = (3, false);
            d.on_screen.all.insert(k1);
            d.on_screen.all.insert(k2);

            d.landed(k1, Ok(make_card(&svg, 60)), cx);
            assert_eq!(d.entries.used(), 60);
            assert_eq!(d.entries.len(), 1);
            assert!(matches!(d.entries.peek(&k1), Some(CardEntry::Ready(_))));

            d.landed(k2, Ok(make_card(&svg, 60)), cx);
            assert_eq!(d.entries.used(), 60);
            assert_eq!(d.entries.len(), 2);
            assert!(matches!(
                d.entries.peek(&k2),
                Some(CardEntry::NoRoom { bytes: 60 })
            ));
            assert!(!d.needs_render(k2));

            d.landed(k3, Ok(make_card(&svg, 10)), cx);
            assert_eq!(d.entries.used(), 60);
            assert_eq!(d.entries.len(), 2);
            assert!(d.entries.peek(&k3).is_none());

            d.on_screen.all.remove(&k1);
            assert!(d.needs_render(k2));
            d.landed(k2, Ok(make_card(&svg, 60)), cx);
            assert_eq!(d.entries.used(), 60);
            assert!(matches!(d.entries.peek(&k2), Some(CardEntry::Ready(_))));
            assert!(d.entries.peek(&k1).is_none());
        });
    }
}
