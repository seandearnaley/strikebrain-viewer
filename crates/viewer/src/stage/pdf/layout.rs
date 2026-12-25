use std::ops::Range;
use std::rc::Rc;

use gpui_kit::{Bounds, Half as _, Pixels, Point, Size, point, px, size};

use crate::pdf::{PageSize, Tile};

pub(super) const GAP: Pixels = px(16.);
const PIXELS_PER_POINT: f32 = 96. / 72.;
const LARGEST_FIT: f32 = 1.25;
const SMALLEST_SCALE: f32 = 0.1;
const LARGEST_SCALE: f32 = 8.;
const TILE: u32 = 2048;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Frame {
    pub(super) viewport: Size<Pixels>,
    pub(super) density: f32,
    pub(super) scale: Option<f32>,
    pub(super) presenting: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Place {
    pub(super) page: usize,
    pub(super) down: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sheet {
    width: u32,
    height: u32,
    top: Pixels,
}

#[derive(Debug)]
pub(super) struct Layout {
    pub(super) frame: Frame,
    pub(super) scale: f32,
    pub(super) rows: Rc<Vec<Size<Pixels>>>,
    sheets: Vec<Sheet>,
    tops: Vec<Pixels>,
    pub(super) content: Size<Pixels>,
}

pub(super) fn clamped(scale: f32) -> f32 {
    scale.clamp(SMALLEST_SCALE, LARGEST_SCALE)
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a side in device pixels, at least one and far below the limit"
)]
fn device(side: Pixels, density: f32) -> u32 {
    (side.as_f32() * density).round().max(1.) as u32
}

#[expect(
    clippy::cast_precision_loss,
    reason = "a side in device pixels, which a float holds exactly"
)]
fn logical(side: u32, density: f32) -> Pixels {
    px(side as f32 / density)
}

fn chunks(side: u32) -> impl Iterator<Item = (u32, u32)> {
    (0..side.div_ceil(TILE)).map(move |ix| (ix * TILE, TILE.min(side - ix * TILE)))
}

impl Layout {
    pub(super) fn new(pages: &[PageSize], frame: Frame) -> Self {
        let Frame {
            viewport,
            density,
            scale,
            presenting,
        } = frame;
        let widest = pages.iter().map(|page| page.width).fold(1., f32::max) * PIXELS_PER_POINT;
        let room = (viewport.width - GAP - GAP).max(px(1.)).as_f32();
        let scale = scale.unwrap_or_else(|| clamped((room / widest).min(LARGEST_FIT)));
        let gap = logical(device(GAP, density), density);
        let screen = logical(device(viewport.height, density), density);
        let mut content = size(viewport.width, px(0.));
        let mut rows = Vec::with_capacity(pages.len());
        let mut tops = Vec::with_capacity(pages.len());
        let mut sheets = Vec::with_capacity(pages.len());
        for (ix, page) in pages.iter().enumerate() {
            let natural = size(
                px(page.width * PIXELS_PER_POINT),
                px(page.height * PIXELS_PER_POINT),
            );
            let scale = if presenting {
                (viewport.width / natural.width).min(viewport.height / natural.height)
            } else {
                scale
            };
            let width = device(natural.width * scale, density);
            let height = device(natural.height * scale, density);
            let tall = logical(height, density);
            let (top, row) = if presenting {
                let above = device((screen - tall).max(px(0.)).half(), density);
                (logical(above, density), screen)
            } else if ix + 1 == pages.len() {
                (gap, gap + tall + gap)
            } else {
                (gap, gap + tall)
            };
            tops.push(content.height);
            sheets.push(Sheet { width, height, top });
            rows.push(row);
            content.height += row;
            if !presenting {
                content.width = content.width.max(logical(width, density) + gap + gap);
            }
        }
        Self {
            frame,
            scale,
            rows: Rc::new(
                rows.into_iter()
                    .map(|row| size(content.width, row))
                    .collect(),
            ),
            sheets,
            tops,
            content,
        }
    }

    pub(super) fn is_fitted(&self) -> bool {
        self.frame.scale.is_none()
    }

    pub(super) fn sheet(&self, page: usize) -> Size<Pixels> {
        self.sheets.get(page).map_or_else(Size::default, |sheet| {
            size(
                logical(sheet.width, self.frame.density),
                logical(sheet.height, self.frame.density),
            )
        })
    }

    pub(super) fn above(&self, page: usize) -> Pixels {
        self.sheets.get(page).map_or(px(0.), |sheet| sheet.top)
    }

    pub(super) fn is_sharp(&self, tile: Tile) -> bool {
        self.sheets
            .get(tile.page as usize)
            .is_some_and(|sheet| (sheet.width, sheet.height) == (tile.page_width, tile.page_height))
    }

    fn page_at(&self, y: Pixels) -> usize {
        self.tops.partition_point(|&top| top <= y).saturating_sub(1)
    }

    pub(super) fn place_at(&self, y: Pixels) -> Place {
        let page = self.page_at(y);
        let top = self.tops.get(page).copied().unwrap_or_default() + self.above(page);
        let down = (y - top) / self.sheet(page).height.max(px(1.));
        Place { page, down }
    }

    pub(super) fn y_of(&self, place: Place) -> Pixels {
        let page = place.page.min(self.tops.len().saturating_sub(1));
        let top = self.tops.get(page).copied().unwrap_or_default();
        top + self.above(page) + self.sheet(page).height * place.down
    }

    pub(super) fn row_top(&self, page: usize) -> Pixels {
        let page = page.min(self.tops.len().saturating_sub(1));
        self.tops.get(page).copied().unwrap_or_default()
    }

    pub(super) fn farthest(&self) -> Size<Pixels> {
        let viewport = self.frame.viewport;
        size(
            (self.content.width - viewport.width).max(px(0.)),
            (self.content.height - viewport.height).max(px(0.)),
        )
    }

    pub(super) fn page_on_screen(&self, y: Pixels) -> usize {
        if y <= px(0.) {
            0
        } else if y >= self.farthest().height {
            self.tops.len().saturating_sub(1)
        } else {
            self.page_at(y + self.frame.viewport.height.half())
        }
    }

    fn tiles(&self, page: usize, x: Range<Pixels>, y: Range<Pixels>) -> Vec<Tile> {
        let (Some(sheet), Ok(number)) = (self.sheets.get(page), u32::try_from(page)) else {
            return Vec::new();
        };
        let density = self.frame.density;
        let shows = |start: u32, len: u32, seen: &Range<Pixels>| {
            logical(start, density) < seen.end && logical(start + len, density) > seen.start
        };
        chunks(sheet.height)
            .filter(|&(top, height)| shows(top, height, &y))
            .flat_map(|(top, height)| {
                chunks(sheet.width).map(move |(left, width)| (left, width, top, height))
            })
            .filter(|&(left, width, _, _)| shows(left, width, &x))
            .map(|(left, width, top, height)| Tile {
                page: number,
                page_width: sheet.width,
                page_height: sheet.height,
                left,
                top,
                width,
                height,
            })
            .collect()
    }

    fn corner(&self, page: usize) -> Point<Pixels> {
        point(
            (self.content.width - self.sheet(page).width).half(),
            self.row_top(page) + self.above(page),
        )
    }

    pub(super) fn on_screen(&self, page: usize, at: Point<Pixels>) -> Bounds<Pixels> {
        let corner = self.corner(page);
        let sheet = Bounds::new(corner, self.sheet(page));
        let seen = sheet.intersect(&Bounds::new(at, self.frame.viewport));
        Bounds::new(seen.origin - corner, seen.size)
    }

    pub(super) fn wanted(&self, x: Pixels, y: Pixels) -> (Vec<Tile>, usize) {
        let viewport = self.frame.viewport;
        let across = |page: usize| {
            let left = self.corner(page).x;
            x - left..x - left + viewport.width
        };
        let (first, last) = (self.page_at(y), self.page_at(y + viewport.height));
        let mut tiles: Vec<Tile> = (first..=last)
            .flat_map(|page| {
                let top = self.corner(page).y;
                self.tiles(page, across(page), y - top..y - top + viewport.height)
            })
            .collect();
        let seen = tiles.len();
        tiles.extend(self.tiles(last + 1, across(last + 1), px(0.)..viewport.height));
        if let Some(before) = first.checked_sub(1) {
            let end = self.sheet(before).height;
            tiles.extend(self.tiles(before, across(before), end - viewport.height..end));
        }
        (tiles, seen)
    }
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Bounds, Pixels, point, px, size};

    use super::{Frame, GAP, Layout, Place, TILE};
    use crate::pdf::PageSize;

    const LETTER: PageSize = PageSize {
        width: 612.,
        height: 792.,
    };

    fn frame(width: f32, height: f32) -> Frame {
        Frame {
            viewport: size(px(width), px(height)),
            density: 2.,
            scale: None,
            presenting: false,
        }
    }

    fn close(a: Pixels, b: Pixels) -> bool {
        (a - b).abs() < px(0.51)
    }

    #[test]
    fn pages_fit_the_width_and_stop_growing_at_a_quarter_over_their_size() {
        let narrow = Layout::new(&[LETTER; 3], frame(440., 600.));
        assert!((narrow.scale - 0.5).abs() < 0.001);
        assert!(narrow.is_fitted());
        assert_eq!(narrow.sheet(0), size(px(408.), px(528.)));
        assert_eq!(narrow.content.width, px(440.));
        assert_eq!(narrow.content.height, (GAP + px(528.)) * 3. + GAP);

        let wide = Layout::new(&[LETTER; 3], frame(4000., 600.));
        assert!((wide.scale - 1.25).abs() < 0.001);
        assert_eq!(wide.sheet(1), size(px(1020.), px(1320.)));

        let zoomed = Frame {
            scale: Some(2.),
            ..frame(440., 600.)
        };
        let zoomed = Layout::new(&[LETTER; 3], zoomed);
        assert!(!zoomed.is_fitted());
        assert_eq!(zoomed.content.width, px(1632.) + GAP + GAP);
        assert_eq!(zoomed.farthest().width, px(1632.) + GAP + GAP - px(440.));
    }

    #[test]
    fn a_presented_page_has_the_whole_screen_to_itself() {
        let landscape = PageSize {
            width: 960.,
            height: 540.,
        };
        let presented = Frame {
            presenting: true,
            scale: Some(8.),
            ..frame(1280., 800.)
        };
        let layout = Layout::new(&[landscape, LETTER], presented);
        assert_eq!(layout.sheet(0), size(px(1280.), px(720.)));
        assert_eq!(layout.above(0), px(40.));
        assert_eq!(layout.sheet(1).height, px(800.));
        assert_eq!(layout.row_top(1), px(800.));
        assert_eq!(layout.content, size(px(1280.), px(1600.)));
    }

    #[test]
    fn a_place_on_a_page_survives_a_change_of_size() {
        let before = Layout::new(&[LETTER; 9], frame(440., 600.));
        let after = Layout::new(&[LETTER; 9], frame(800., 500.));
        for y in [0., 17., 700., 1999., 4300.] {
            let place = before.place_at(px(y));
            assert!(close(before.y_of(place), px(y)), "{y}: {place:?}");
            let moved = after.place_at(after.y_of(place));
            assert_eq!(moved.page, place.page);
            assert!(
                (moved.down - place.down).abs() < 0.01,
                "{moved:?} {place:?}"
            );
        }
        let past_the_end = Place { page: 40, down: 0. };
        assert_eq!(after.place_at(after.y_of(past_the_end)).page, 8);
    }

    #[test]
    fn the_page_number_is_of_the_page_in_the_middle_and_the_ends_count() {
        let layout = Layout::new(&[LETTER; 4], frame(440., 600.));
        assert_eq!(layout.page_on_screen(px(0.)), 0);
        assert_eq!(layout.page_on_screen(px(100.)), 0);
        assert_eq!(layout.page_on_screen(px(300.)), 1);
        assert_eq!(layout.page_on_screen(layout.farthest().height), 3);
        let tiny = PageSize {
            width: 612.,
            height: 20.,
        };
        let layout = Layout::new(&[LETTER, LETTER, tiny], frame(440., 600.));
        assert_eq!(layout.page_on_screen(layout.farthest().height), 2);
    }

    #[test]
    fn tiles_cover_what_is_on_screen_then_the_pages_either_side() {
        let layout = Layout::new(&[LETTER; 9], frame(440., 600.));
        let (tiles, seen) = layout.wanted(px(0.), px(0.));
        let pages: Vec<u32> = tiles.iter().map(|tile| tile.page).collect();
        assert_eq!((pages.as_slice(), seen), ([0, 1, 2].as_slice(), 2));
        assert!(tiles.iter().all(|&tile| layout.is_sharp(tile)));
        assert_eq!((tiles[0].width, tiles[0].height), (816, 1056));

        let (tiles, seen) = layout.wanted(px(0.), layout.row_top(4) + px(1.));
        let pages: Vec<u32> = tiles.iter().map(|tile| tile.page).collect();
        assert_eq!((pages.as_slice(), seen), ([4, 5, 6, 3].as_slice(), 2));

        let end = layout.farthest().height;
        let (tiles, _) = layout.wanted(px(0.), end);
        assert!(tiles.iter().all(|tile| tile.page < 9));
    }

    #[test]
    fn the_part_of_a_page_on_screen_is_measured_from_its_corner() {
        let layout = Layout::new(&[LETTER; 3], frame(440., 600.));
        let whole = layout.on_screen(0, point(px(0.), px(0.)));
        assert_eq!(whole, Bounds::new(point(px(0.), px(0.)), layout.sheet(0)));
        let cut = layout.on_screen(1, point(px(0.), layout.row_top(1) + GAP + px(100.)));
        assert_eq!(cut.origin, point(px(0.), px(100.)));
        assert_eq!(cut.size, size(px(408.), px(428.)));

        let zoomed = Frame {
            scale: Some(8.),
            ..frame(1000., 800.)
        };
        let layout = Layout::new(&[LETTER], zoomed);
        let middle = layout.on_screen(0, point(px(2000.), px(3000.)));
        assert_eq!(middle.origin, point(px(2000.) - GAP, px(3000.) - GAP));
        assert_eq!(middle.size, zoomed.viewport);
    }

    #[test]
    fn a_page_far_larger_than_the_screen_draws_only_the_tiles_on_it() {
        let zoomed = Frame {
            scale: Some(8.),
            ..frame(1000., 800.)
        };
        let layout = Layout::new(&[LETTER], zoomed);
        assert_eq!(layout.sheet(0), size(px(6528.), px(8448.)));
        let (tiles, seen) = layout.wanted(px(1000.), px(3000.));
        assert_eq!(tiles.len(), seen);
        assert!((1..=4).contains(&seen), "{seen} tiles");
        assert!(
            tiles
                .iter()
                .all(|tile| tile.width <= TILE && tile.height <= TILE)
        );
        let (corner, _) = layout.wanted(layout.farthest().width, layout.farthest().height);
        let last = corner.last().expect("the corner has a tile");
        assert_eq!(last.left + last.width, last.page_width);
        assert_eq!(last.top + last.height, last.page_height);
    }
}
