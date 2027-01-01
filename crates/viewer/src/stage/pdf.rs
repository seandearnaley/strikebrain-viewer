mod layout;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use gpui_kit::component::scroll::{ScrollableElement as _, ScrollbarAxis};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, VirtualListScrollHandle, v_virtual_list};
use gpui_kit::{
    AnyElement, AppContext as _, Bounds, Context, EventEmitter, Half as _, IntoElement, ObjectFit,
    ParentElement as _, Pixels, Point, Render, RenderImage, Role, SharedString, Size,
    StatefulInteractiveElement as _, Styled as _, StyledImage as _, TestSupportExt as _, Window,
    container_query, div, img, point, prelude::*, px, relative,
};

use super::Load;
use super::cache::Lru;
use super::gallery::disk_cache::fit_bgra_to_image;
use super::text::Scroll;
use crate::pdf::{Document, Drawn, Link, Refused, Target, Tile};
use crate::theme::{page_ink, page_paper};
use layout::{Frame, Layout, Place, clamped};

const TILE_BYTES: usize = 256 * 1024 * 1024;
const LINK_BYTES: usize = 4 * 1024 * 1024;
const LONGEST_TIP: usize = 200;
const TOP: Place = Place { page: 0, down: -1. };

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct FollowAddress(pub(super) String);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Status {
    pub(super) page: usize,
    pub(super) pages: usize,
    pub(super) scale: f32,
    pub(super) fitted: bool,
}

pub(super) struct PdfView {
    document: Option<Arc<Document>>,
    name: SharedString,
    presenting: bool,
    scale: Option<f32>,
    layout: Option<Layout>,
    kept: Option<Place>,
    section: Option<String>,
    left: HashMap<Option<String>, Place>,
    places: HashMap<PathBuf, Place>,
    scroll: VirtualListScrollHandle,
    tiles: Lru<Tile, Arc<RenderImage>>,
    links: Lru<u32, Rc<[Link]>>,
    failed: HashSet<u32>,
    drawing: Option<Load>,
    told: Option<Status>,
}

impl EventEmitter<FollowAddress> for PdfView {}

impl PdfView {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            for image in this.tiles.drain() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            document: None,
            name: SharedString::default(),
            presenting: false,
            scale: None,
            layout: None,
            kept: None,
            section: None,
            left: HashMap::new(),
            places: HashMap::new(),
            scroll: VirtualListScrollHandle::new(),
            tiles: Lru::new(TILE_BYTES),
            links: Lru::new(LINK_BYTES),
            failed: HashSet::new(),
            drawing: None,
            told: None,
        }
    }

    pub(super) fn show(
        &mut self,
        document: Arc<Document>,
        name: SharedString,
        cx: &mut Context<Self>,
    ) {
        let same_file = self
            .document
            .as_ref()
            .is_some_and(|shown| shown.path() == document.path());
        if !same_file {
            self.scale = None;
            self.section = None;
            self.left.clear();
        }
        self.clear(cx);
        self.kept = Some(self.places.get(document.path()).copied().unwrap_or(TOP));
        self.document = Some(document);
        self.name = name;
        cx.notify();
    }

    pub(super) fn clear(&mut self, cx: &mut Context<Self>) {
        if let (Some(document), Some(place)) = (&self.document, self.place_on_top()) {
            self.places.insert(document.path().to_owned(), place);
        }
        self.drawing = None;
        self.document = None;
        self.kept = None;
        self.layout = None;
        self.told = None;
        self.links = Lru::new(LINK_BYTES);
        self.failed.clear();
        for image in self.tiles.drain() {
            cx.drop_image(image, None);
        }
    }

    pub(super) fn retry_failed(&mut self, cx: &mut Context<Self>) {
        if !self.failed.is_empty() {
            self.failed.clear();
            cx.notify();
        }
    }

    pub(super) fn rest(&mut self, cx: &Context<Self>) {
        self.drawing = None;
        self.failed.clear();
        if let Some(document) = self.document.clone() {
            cx.background_spawn(async move { document.rest() }).detach();
        }
    }

    pub(super) fn present(&mut self, presenting: bool, cx: &mut Context<Self>) {
        if self.presenting != presenting {
            self.kept = self.status().map(|status| Place {
                page: status.page - 1,
                down: -1.,
            });
            self.presenting = presenting;
            self.failed.clear();
            cx.notify();
        }
    }

    fn offset(&self) -> Point<Pixels> {
        let offset = self.scroll.offset();
        point(-offset.x, -offset.y)
    }

    fn move_to(&self, x: Pixels, y: Pixels) {
        let farthest = self.layout.as_ref().map_or_default(Layout::farthest);
        self.scroll.set_offset(point(
            -x.clamp(px(0.), farthest.width),
            -y.clamp(px(0.), farthest.height),
        ));
    }

    fn place_on_top(&self) -> Option<Place> {
        let shown = self.layout.as_ref();
        shown.map_or(self.kept, |layout| Some(layout.place_at(self.offset().y)))
    }

    pub(super) fn scrolled(&self) -> Pixels {
        self.offset().y
    }

    pub(super) fn tiles(&self) -> usize {
        self.tiles.len()
    }

    pub(super) fn link_bytes(&self) -> usize {
        self.links.used()
    }

    pub(super) fn status(&self) -> Option<Status> {
        let layout = self.layout.as_ref()?;
        Some(Status {
            page: layout.page_on_screen(self.offset().y) + 1,
            pages: layout.rows.len(),
            scale: layout.scale,
            fitted: layout.is_fitted(),
        })
    }

    pub(super) fn step_scale(&mut self, by: f32, cx: &mut Context<Self>) {
        if let Some(layout) = &self.layout {
            self.set_scale(Some(layout.scale * by), cx);
        }
    }

    pub(super) fn set_scale(&mut self, scale: Option<f32>, cx: &mut Context<Self>) {
        if !self.presenting {
            self.scale = scale.map(clamped);
            self.failed.clear();
            cx.notify();
        }
    }

    pub(super) fn scroll(&self, scroll: Scroll, cx: &mut Context<Self>) {
        let Some(layout) = &self.layout else {
            return;
        };
        let at = self.offset();
        let page = layout.page_on_screen(at.y);
        let y = match scroll {
            Scroll::Up | Scroll::PageUp if self.presenting => {
                layout.row_top(page.saturating_sub(1))
            }
            Scroll::Down | Scroll::PageDown if self.presenting => layout.row_top(page + 1),
            Scroll::Bottom => layout.farthest().height,
            _ => -scroll.from(-at.y, layout.frame.viewport.height),
        };
        self.move_to(at.x, y);
        cx.notify();
    }

    fn go_to(&mut self, place: Place, cx: &mut Context<Self>) {
        if let Some(layout) = &self.layout {
            let y = if self.presenting || place.down < 0. {
                layout.row_top(place.page)
            } else {
                layout.y_of(place)
            };
            self.move_to(self.offset().x, y);
        } else {
            self.kept = Some(place);
        }
        cx.notify();
    }

    fn leave_for(&mut self, section: Option<String>) {
        if let Some(place) = self.place_on_top() {
            self.left.insert(self.section.take(), place);
        }
        self.section = section;
    }

    fn follow(&mut self, target: &Target, cx: &mut Context<Self>) {
        let address = match *target {
            Target::Address(ref address) => address.clone(),
            Target::Page { page, down } => {
                let section = format!("page={}&down={down}", page + 1);
                let address = format!("#{section}");
                self.leave_for(Some(section));
                self.go_to(place_of(page, down), cx);
                address
            }
        };
        cx.emit(FollowAddress(address));
    }

    pub(super) fn reveal(&mut self, section: Option<String>, cx: &mut Context<Self>) {
        if self.section == section {
            return;
        }
        self.leave_for(section);
        let place = match (self.left.get(&self.section), &self.section) {
            (Some(place), _) => Some(*place),
            (None, Some(section)) => place_named(section),
            (None, None) => Some(TOP),
        };
        if let Some(place) = place {
            self.go_to(place, cx);
        }
    }

    fn lay_out(&mut self, viewport: Size<Pixels>, density: f32) {
        let Some(document) = &self.document else {
            return;
        };
        let frame = Frame {
            viewport,
            density,
            scale: self.scale,
            presenting: self.presenting,
        };
        let was = self.layout.take_if(|layout| layout.frame != frame);
        if self.layout.is_some() {
            return;
        }
        let layout = Layout::new(document.pages(), frame);
        let at = self.offset();
        let (x, y) = match (self.kept.take(), &was) {
            (Some(place), _) if place.down < 0. => (None, layout.row_top(place.page)),
            (Some(place), _) => (None, layout.y_of(place)),
            (None, Some(was)) => {
                let zoomed = was.frame.scale != frame.scale;
                let anchor = |viewport: Pixels| if zoomed { viewport.half() } else { px(0.) };
                let place = was.place_at(at.y + anchor(was.frame.viewport.height));
                let across = (at.x + was.frame.viewport.width.half()) / was.content.width;
                (
                    Some(layout.content.width * across - viewport.width.half()),
                    layout.y_of(place) - anchor(viewport.height),
                )
            }
            (None, None) => (None, px(0.)),
        };
        let x = x.unwrap_or_else(|| layout.farthest().width.half());
        self.layout = Some(layout);
        self.move_to(x, y);
    }

    fn draw_wanted(&mut self, cx: &mut Context<Self>) {
        let (Some(document), Some(layout)) = (&self.document, &self.layout) else {
            return;
        };
        if self.drawing.is_some() {
            return;
        }
        let at = self.offset();
        let (wanted, _) = layout.wanted(at.x, at.y);
        let is_held =
            |tile: &Tile| self.tiles.peek(tile).is_some() && self.links.peek(&tile.page).is_some();
        let next = wanted
            .into_iter()
            .find(|tile| !is_held(tile) && !self.failed.contains(&tile.page));
        let Some(tile) = next else {
            return;
        };
        let stop = Arc::new(AtomicBool::new(false));
        let (document, stopped) = (Arc::clone(document), Arc::clone(&stop));
        let task = cx.spawn(async move |this, cx| {
            let drawn = cx
                .background_spawn(async move { document.draw(tile, &stopped) })
                .await;
            this.update(cx, |this, cx| this.finish_drawing(tile, drawn, cx))
        });
        self.drawing = Some(Load { _task: task, stop });
    }

    fn finish_drawing(
        &mut self,
        tile: Tile,
        drawn: Result<Drawn, Refused>,
        cx: &mut Context<Self>,
    ) {
        self.drawing = None;
        cx.notify();
        let drawn = drawn.ok().and_then(|drawn| {
            let fit = (tile.width, tile.height);
            let (image, _) = fit_bgra_to_image(tile.width, tile.height, true, drawn.bgra, fit)?;
            Some((image, drawn.links))
        });
        let (Some((image, links)), Some(layout)) = (drawn, &self.layout) else {
            self.failed.insert(tile.page);
            return;
        };
        let at = self.offset();
        let (wanted, seen) = layout.wanted(at.x, at.y);
        let is_near = |page: &u32| wanted.iter().any(|tile| tile.page == *page);
        let cost = links.iter().map(Link::bytes).sum();
        self.links
            .insert_keeping(tile.page, links.into(), cost, is_near);
        let keep = |held: &Tile| wanted.contains(held);
        let bytes = tile.width as usize * tile.height as usize * 4;
        let mut gone = self.tiles.insert_keeping(tile, image, bytes, keep);
        let on_page = |held: &&Tile| held.page == tile.page;
        let is_whole = wanted[..seen]
            .iter()
            .filter(on_page)
            .all(|needed| self.tiles.peek(needed).is_some());
        if is_whole {
            let blurred: Vec<Tile> = self
                .tiles
                .iter()
                .map(|(held, _)| held)
                .filter(on_page)
                .filter(|&&held| !layout.is_sharp(held))
                .copied()
                .collect();
            gone.extend(blurred.iter().filter_map(|held| self.tiles.remove(held)));
        }
        for image in gone {
            cx.drop_image(image, None);
        }
    }

    fn unfinished(&self, page: u32) -> Option<Bounds<Pixels>> {
        let layout = self.layout.as_ref()?;
        let at = self.offset();
        let (wanted, seen) = layout.wanted(at.x, at.y);
        let is_missing = |tile: &Tile| tile.page == page && self.tiles.peek(tile).is_none();
        let is_unfinished = self.failed.contains(&page) && wanted[..seen].iter().any(is_missing);
        is_unfinished.then(|| layout.on_screen(page as usize, at))
    }

    fn tell(&mut self, cx: &mut Context<Self>) {
        let status = self.status();
        if self.told != status {
            self.told = status;
            let view = cx.weak_entity();
            cx.defer(move |cx| {
                let _alive = view.update(cx, |_, cx| cx.notify());
            });
        }
    }

    fn render_pages(
        &mut self,
        viewport: Size<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.lay_out(viewport, window.scale_factor());
        self.draw_wanted(cx);
        self.tell(cx);
        let Some(layout) = &self.layout else {
            return div().into_any_element();
        };
        let list = v_virtual_list(
            cx.entity(),
            "pdf-pages",
            Rc::clone(&layout.rows),
            |this, pages, _, cx| pages.map(|page| this.render_row(page, cx)).collect(),
        )
        .track_scroll(&self.scroll);
        div()
            .relative()
            .size_full()
            .child(list)
            .when(!self.presenting, |pages| {
                pages.scrollbar(&self.scroll, ScrollbarAxis::Both)
            })
            .into_any_element()
    }

    fn render_row(&mut self, page: usize, cx: &Context<Self>) -> AnyElement {
        let Some(layout) = &self.layout else {
            return div().into_any_element();
        };
        let row = layout.rows.get(page).copied().unwrap_or_default();
        div()
            .w(row.width)
            .h(row.height)
            .pt(layout.above(page))
            .flex()
            .justify_center()
            .items_start()
            .child(self.render_page(page, cx))
            .into_any_element()
    }

    fn render_page(&mut self, page: usize, cx: &Context<Self>) -> impl IntoElement + use<> {
        let number = u32::try_from(page).unwrap_or(u32::MAX);
        let (sheet, mut held) = self
            .layout
            .as_ref()
            .map_or_else(Default::default, |layout| {
                let mut held: Vec<Tile> = self
                    .tiles
                    .iter()
                    .map(|(tile, _)| *tile)
                    .filter(|tile| tile.page == number)
                    .collect();
                held.sort_by_key(|&tile| (layout.is_sharp(tile), tile.page_width));
                (layout.sheet(page), held)
            });
        let tiles: Vec<_> = held
            .drain(..)
            .filter_map(|tile| Some((tile, Arc::clone(self.tiles.get(&tile)?))))
            .map(|(tile, image)| placed_tile(tile, image, sheet))
            .collect();
        let unfinished = self.unfinished(number);
        let links = self.links.get(&number).cloned();
        let label: SharedString = format!("Page {}", page + 1).into();
        div()
            .id(("pdf-page", page))
            .test_support()
            .role(Role::Image)
            .aria_label(label)
            .relative()
            .flex_none()
            .w(sheet.width)
            .h(sheet.height)
            .bg(page_paper())
            .children(tiles)
            .children(unfinished.map(|area| unreadable(page, area)))
            .when(!self.presenting, |paper| {
                paper.child(
                    div()
                        .absolute()
                        .inset_0()
                        .border_1()
                        .border_color(cx.theme().border),
                )
            })
            .children(
                links
                    .iter()
                    .flat_map(|links| links.iter())
                    .enumerate()
                    .map(|(ix, link)| render_link((page, ix), link, cx)),
            )
    }
}

fn place_of(page: u32, down: f32) -> Place {
    Place {
        page: page as usize,
        down: if down > 0. { down.min(1.) } else { -1. },
    }
}

fn place_named(section: &str) -> Option<Place> {
    let value = |name: &str| {
        section
            .split('&')
            .find_map(|part| part.strip_prefix(name)?.strip_prefix('='))
    };
    let page: u32 = value("page")?.parse().ok()?;
    let down = value("down").and_then(|down| down.parse().ok());
    Some(place_of(page.checked_sub(1)?, down.unwrap_or(0.)))
}

fn placed_tile(tile: Tile, image: Arc<RenderImage>, sheet: Size<Pixels>) -> impl IntoElement {
    #[expect(
        clippy::cast_precision_loss,
        reason = "sides in device pixels, which a float holds exactly"
    )]
    let share = |part: u32, whole: u32| part as f32 / whole as f32;
    img(image)
        .absolute()
        .left(sheet.width * share(tile.left, tile.page_width))
        .top(sheet.height * share(tile.top, tile.page_height))
        .w(sheet.width * share(tile.width, tile.page_width))
        .h(sheet.height * share(tile.height, tile.page_height))
        .object_fit(ObjectFit::Fill)
}

fn unreadable(page: usize, area: Bounds<Pixels>) -> impl IntoElement {
    let label = "Couldn't draw this page";
    div()
        .id(("pdf-page-unreadable", page))
        .test_support()
        .role(Role::Label)
        .aria_label(label)
        .absolute()
        .left(area.origin.x)
        .top(area.origin.y)
        .w(area.size.width)
        .h(area.size.height)
        .flex()
        .items_center()
        .justify_center()
        .text_sm()
        .text_color(page_ink())
        .child(
            div()
                .px_2()
                .py_1()
                .rounded_sm()
                .border_1()
                .border_color(page_ink())
                .bg(page_paper())
                .child(label),
        )
}

fn render_link(
    (page, ix): (usize, usize),
    link: &Link,
    cx: &Context<PdfView>,
) -> impl IntoElement + use<> {
    let label: SharedString = match &link.target {
        Target::Address(address) => address
            .chars()
            .filter(|c| !c.is_control())
            .take(LONGEST_TIP)
            .collect::<String>()
            .into(),
        Target::Page { page, .. } => format!("Page {}", page + 1).into(),
    };
    let (tip, target) = (label.clone(), link.target.clone());
    div()
        .id(SharedString::from(format!("pdf-link-{page}-{ix}")))
        .test_support()
        .role(Role::Link)
        .aria_label(label)
        .absolute()
        .left(relative(link.left))
        .top(relative(link.top))
        .w(relative(link.right - link.left))
        .h(relative(link.bottom - link.top))
        .cursor_pointer()
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .on_click(cx.listener(move |this, _, _, cx| this.follow(&target, cx)))
}

impl Render for PdfView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        div()
            .id("stage-pdf")
            .test_support()
            .role(Role::Document)
            .aria_label(self.name.clone())
            .size_full()
            .child(container_query(move |viewport, window, cx| {
                view.update(cx, |this, cx| this.render_pages(viewport, window, cx))
            }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_place_is_named_by_its_page_and_how_far_down() {
        let named = |section: &str| place_named(section).map(|place| (place.page, place.down));
        assert_eq!(named("page=3"), Some((2, -1.)));
        assert_eq!(named("page=3&down=0.25"), Some((2, 0.25)));
        assert_eq!(named("zoom=100&page=1&down=9"), Some((0, 1.)));
        assert_eq!(named("page=1&down=NaN"), Some((0, -1.)));
        for section in [
            "", "page", "page=", "page=0", "page=-1", "pages=3", "heading",
        ] {
            assert_eq!(named(section), None, "{section}");
        }
    }
}
