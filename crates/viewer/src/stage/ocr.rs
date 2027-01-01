use std::fmt;
#[cfg(any(target_os = "macos", windows))]
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;

use gpui_kit::RenderImage;
#[cfg(any(target_os = "macos", windows))]
use image::ImageFormat;
#[cfg(any(target_os = "macos", windows, test))]
use image::{Rgb, RgbImage};

#[cfg(any(target_os = "macos", windows))]
const OCR_MIN_SIDE: u32 = 16;
#[cfg(any(target_os = "macos", windows))]
const OCR_MAX_SIDE: u32 = 2560;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormRect {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

impl NormRect {
    #[must_use]
    pub fn from_bounds(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        let left = left.clamp(0.0, 1.0);
        let top = top.clamp(0.0, 1.0);
        let right = right.clamp(left, 1.0);
        let bottom = bottom.clamp(top, 1.0);
        Self {
            left,
            top,
            width: right - left,
            height: bottom - top,
        }
    }

    #[cfg(any(target_os = "macos", test))]
    #[expect(
        clippy::cast_possible_truncation,
        reason = "normalized 0..=1 Vision coordinates fit cleanly in f32"
    )]
    pub(crate) fn from_vision(x: f64, y: f64, w: f64, h: f64) -> Self {
        let left = (x as f32).clamp(0.0, 1.0);
        let bottom = (1.0 - y as f32).clamp(0.0, 1.0);
        let top = (1.0 - (y + h) as f32).clamp(0.0, bottom);
        let right = (x as f32 + w as f32).clamp(left, 1.0);
        Self {
            left,
            top,
            width: right - left,
            height: bottom - top,
        }
    }

    #[must_use]
    pub fn right(self) -> f32 {
        (self.left + self.width).min(1.0)
    }

    #[must_use]
    pub fn bottom(self) -> f32 {
        (self.top + self.height).min(1.0)
    }

    #[must_use]
    pub fn center_y(self) -> f32 {
        self.top + self.height * 0.5
    }

    #[must_use]
    pub fn union(self, other: Self) -> Self {
        Self::from_bounds(
            self.left.min(other.left),
            self.top.min(other.top),
            self.right().max(other.right()),
            self.bottom().max(other.bottom()),
        )
    }

    #[must_use]
    pub fn contains_padded(self, x: f32, y: f32, pad_x: f32, pad_y: f32) -> bool {
        x >= self.left - pad_x
            && x <= self.right() + pad_x
            && y >= self.top - pad_y
            && y <= self.bottom() + pad_y
    }

    #[must_use]
    pub fn slice_horizontal(self, frac_start: f32, frac_end: f32) -> Self {
        let s = frac_start.clamp(0.0, 1.0);
        let e = frac_end.clamp(s, 1.0);
        Self {
            left: self.left + self.width * s,
            top: self.top,
            width: self.width * (e - s),
            height: self.height,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct OcrWord {
    pub text: String,
    pub rect: NormRect,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OcrLine {
    pub text: String,
    pub rect: NormRect,
    pub words: Vec<OcrWord>,
}

impl OcrLine {
    #[must_use]
    pub fn from_words(items: Vec<(String, NormRect)>) -> Option<Self> {
        let mut text = String::new();
        let mut words = Vec::with_capacity(items.len());
        let mut union: Option<NormRect> = None;
        let mut char_pos = 0_usize;
        for (word, rect) in items {
            let trimmed = word.trim();
            if trimmed.is_empty() {
                continue;
            }
            if !text.is_empty() {
                text.push(' ');
                char_pos += 1;
            }
            let len = trimmed.chars().count();
            let start = char_pos;
            let end = start + len;
            text.push_str(trimmed);
            char_pos = end;
            union = Some(union.map_or(rect, |acc| acc.union(rect)));
            words.push(OcrWord {
                text: trimmed.to_owned(),
                rect,
                start,
                end,
            });
        }
        let rect = union?;
        Some(Self { text, rect, words })
    }

    #[must_use]
    pub fn char_len(&self) -> usize {
        self.text.chars().count()
    }

    fn is_rtl(&self) -> bool {
        if let (Some(first), Some(last)) = (self.words.first(), self.words.last())
            && self.words.len() >= 2
        {
            let first_cx = first.rect.left + first.rect.width * 0.5;
            let last_cx = last.rect.left + last.rect.width * 0.5;
            if (first_cx - last_cx).abs() > 1e-4 {
                return first_cx > last_cx;
            }
        }
        has_rtl_chars(&self.text)
    }

    fn char_index_at_x(&self, x: f32) -> usize {
        let total = self.char_len();
        if total == 0 {
            return 0;
        }
        let line_rtl = self.is_rtl();
        if self.words.is_empty() {
            let raw = if self.rect.width > 0.0 {
                ((x - self.rect.left) / self.rect.width).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let frac = if line_rtl { 1.0 - raw } else { raw };
            return round_char_offset(frac, total);
        }
        if let Some(word) = self
            .words
            .iter()
            .filter(|w| x >= w.rect.left && x <= w.rect.right())
            .min_by(|a, b| {
                let da = (a.rect.left + a.rect.width * 0.5 - x).abs();
                let db = (b.rect.left + b.rect.width * 0.5 - x).abs();
                da.total_cmp(&db)
            })
        {
            let len = word.end.saturating_sub(word.start);
            let raw = if word.rect.width > 0.0 {
                ((x - word.rect.left) / word.rect.width).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let frac = if word_is_rtl(word, line_rtl) {
                1.0 - raw
            } else {
                raw
            };
            return word.start + round_char_offset(frac, len);
        }
        let mut visual: Vec<&OcrWord> = self.words.iter().collect();
        visual.sort_by(|a, b| {
            a.rect
                .left
                .total_cmp(&b.rect.left)
                .then_with(|| a.rect.right().total_cmp(&b.rect.right()))
        });
        if x < visual[0].rect.left {
            return if line_rtl { total } else { 0 };
        }
        for pair in visual.windows(2) {
            let (left_w, right_w) = (pair[0], pair[1]);
            if x < right_w.rect.left {
                let mid = f32::midpoint(left_w.rect.right(), right_w.rect.left);
                return if x < mid {
                    if word_is_rtl(left_w, line_rtl) {
                        left_w.start
                    } else {
                        left_w.end
                    }
                } else if word_is_rtl(right_w, line_rtl) {
                    right_w.end
                } else {
                    right_w.start
                };
            }
        }
        if line_rtl { 0 } else { total }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "line character counts are small UI metrics"
    )]
    fn highlight_rects(&self, start: usize, end: usize) -> Vec<NormRect> {
        let total = self.char_len();
        let start = start.min(total);
        let end = end.min(total);
        if start >= end {
            return Vec::new();
        }
        let line_rtl = self.is_rtl();
        let slice_for = |rect: NormRect, f0: f32, f1: f32, rtl: bool| {
            if rtl {
                rect.slice_horizontal(1.0 - f1, 1.0 - f0)
            } else {
                rect.slice_horizontal(f0, f1)
            }
        };
        if self.words.is_empty() {
            let denom = total as f32;
            return vec![slice_for(
                self.rect,
                start as f32 / denom,
                end as f32 / denom,
                line_rtl,
            )];
        }
        let mut selected = Vec::new();
        let mut unselected = Vec::new();
        for word in &self.words {
            let seg_start = start.max(word.start);
            let seg_end = end.min(word.end);
            if seg_start >= seg_end {
                unselected.push(word.rect);
                continue;
            }
            let rtl = word_is_rtl(word, line_rtl);
            let len = word.end.saturating_sub(word.start).max(1) as f32;
            let f0 = (seg_start - word.start) as f32 / len;
            let f1 = (seg_end - word.start) as f32 / len;
            selected.push(slice_for(word.rect, f0, f1, rtl));
            if seg_start > word.start {
                unselected.push(slice_for(word.rect, 0.0, f0, rtl));
            }
            if seg_end < word.end {
                unselected.push(slice_for(word.rect, f1, 1.0, rtl));
            }
        }
        if selected.is_empty() {
            let denom = total.max(1) as f32;
            return vec![slice_for(
                self.rect,
                start as f32 / denom,
                end as f32 / denom,
                line_rtl,
            )];
        }
        selected.sort_by(|a, b| a.left.total_cmp(&b.left));
        let mut merged: Vec<NormRect> = Vec::with_capacity(selected.len());
        for rect in selected {
            if let Some(prev) = merged.last_mut()
                && !unselected
                    .iter()
                    .any(|u| u.right() > prev.right() + 1e-4 && u.left < rect.left - 1e-4)
            {
                *prev = prev.union(rect);
            } else {
                merged.push(rect);
            }
        }
        merged
    }
}

fn has_rtl_chars(text: &str) -> bool {
    text.chars().any(|ch| {
        !ch.is_numeric()
            && matches!(
                ch as u32,
                0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF
            )
    })
}

fn word_is_rtl(word: &OcrWord, line_rtl: bool) -> bool {
    if has_rtl_chars(&word.text) {
        true
    } else if word.text.chars().any(char::is_alphanumeric) {
        false
    } else {
        line_rtl
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "line character counts are small non-negative offsets"
)]
fn round_char_offset(frac: f32, len: usize) -> usize {
    ((frac.clamp(0.0, 1.0) * len as f32).round() as usize).min(len)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPos {
    pub line: usize,
    pub char_ix: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TextSelection {
    pub anchor: TextPos,
    pub focus: TextPos,
}

impl TextSelection {
    #[must_use]
    pub fn ordered(self) -> (TextPos, TextPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.anchor == self.focus
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageText {
    pub lines: Vec<OcrLine>,
}

impl ImageText {
    #[must_use]
    pub fn new(mut lines: Vec<OcrLine>) -> Self {
        sort_reading_order(&mut lines);
        Self { lines }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    #[must_use]
    pub fn full_text(&self) -> String {
        self.lines
            .iter()
            .map(|line| line.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[must_use]
    pub fn all_selection(&self) -> Option<TextSelection> {
        let last_ix = self.lines.len().checked_sub(1)?;
        let last_len = self.lines[last_ix].char_len();
        Some(TextSelection {
            anchor: TextPos {
                line: 0,
                char_ix: 0,
            },
            focus: TextPos {
                line: last_ix,
                char_ix: last_len,
            },
        })
    }

    #[must_use]
    pub fn hit_test(&self, x: f32, y: f32, pad_x: f32, pad_y: f32) -> Option<TextPos> {
        let (line_ix, line) = self
            .lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.rect.contains_padded(x, y, pad_x, pad_y))
            .min_by(|(_, a), (_, b)| {
                let da = (a.rect.center_y() - y).abs();
                let db = (b.rect.center_y() - y).abs();
                da.total_cmp(&db)
            })?;
        Some(TextPos {
            line: line_ix,
            char_ix: line.char_index_at_x(x),
        })
    }

    #[must_use]
    pub fn nearest_pos(&self, x: f32, y: f32) -> Option<TextPos> {
        let beside = |rect: &NormRect| distance_to_span(x, rect.left, rect.right());
        let away = |rect: &NormRect| distance_to_span(y, rect.top, rect.bottom());
        let level = |rect: &NormRect| away(rect) <= rect.height;
        let rects = || self.lines.iter().map(|line| line.rect);
        let level_rects = rects().filter(level);
        let closest = level_rects
            .map(|rect| beside(&rect))
            .fold(f32::INFINITY, f32::min);
        let column: Vec<_> = rects()
            .filter(|r| level(r) && beside(r) <= closest)
            .collect();
        let in_column = |rect: &NormRect| {
            let shares = |of: &NormRect| rect.left <= of.right() && of.left <= rect.right();
            level(rect) && column.iter().all(shares)
        };
        // A line level with the point goes by height alone, in its own column.
        let rank = |rect: &NormRect| {
            if in_column(rect) {
                (0, away(rect), beside(rect))
            } else {
                (1, away(rect) * 4.0 + beside(rect), 0.0)
            }
        };
        let (line_ix, line) = self.lines.iter().enumerate().min_by(|(_, a), (_, b)| {
            let (a, b) = (rank(&a.rect), rank(&b.rect));
            (a.0.cmp(&b.0))
                .then(a.1.total_cmp(&b.1))
                .then(a.2.total_cmp(&b.2))
        })?;
        Some(TextPos {
            line: line_ix,
            char_ix: line.char_index_at_x(x),
        })
    }

    #[must_use]
    pub fn word_selection(&self, line_ix: usize, x: f32) -> Option<TextSelection> {
        let line = self.lines.get(line_ix)?;
        if line.words.is_empty() {
            return self.line_selection(line_ix);
        }
        let word = line.words.iter().min_by(|a, b| {
            let away = |word: &OcrWord| distance_to_span(x, word.rect.left, word.rect.right());
            away(a).total_cmp(&away(b))
        })?;
        Some(TextSelection {
            anchor: TextPos {
                line: line_ix,
                char_ix: word.start,
            },
            focus: TextPos {
                line: line_ix,
                char_ix: word.end,
            },
        })
    }

    #[must_use]
    pub fn line_selection(&self, line_ix: usize) -> Option<TextSelection> {
        let line = self.lines.get(line_ix)?;
        let len = line.char_len();
        (len > 0).then_some(TextSelection {
            anchor: TextPos {
                line: line_ix,
                char_ix: 0,
            },
            focus: TextPos {
                line: line_ix,
                char_ix: len,
            },
        })
    }

    #[must_use]
    pub fn extract_text(&self, selection: TextSelection) -> String {
        let (start, end) = selection.ordered();
        if start == end || self.lines.is_empty() {
            return String::new();
        }
        let last_line = end.line.min(self.lines.len().saturating_sub(1));
        let mut out = String::new();
        for (ix, line) in self
            .lines
            .iter()
            .enumerate()
            .take(last_line + 1)
            .skip(start.line)
        {
            let len = line.char_len();
            let from = if ix == start.line {
                start.char_ix.min(len)
            } else {
                0
            };
            let to = if ix == end.line {
                end.char_ix.min(len)
            } else {
                len
            };
            if ix > start.line {
                out.push('\n');
            }
            if from < to {
                out.extend(line.text.chars().skip(from).take(to - from));
            }
        }
        out
    }

    #[must_use]
    pub fn selection_rects(&self, selection: TextSelection) -> Vec<NormRect> {
        let (start, end) = selection.ordered();
        if start == end || self.lines.is_empty() {
            return Vec::new();
        }
        let last_line = end.line.min(self.lines.len().saturating_sub(1));
        let mut rects = Vec::new();
        for (ix, line) in self
            .lines
            .iter()
            .enumerate()
            .take(last_line + 1)
            .skip(start.line)
        {
            let len = line.char_len();
            let from = if ix == start.line {
                start.char_ix.min(len)
            } else {
                0
            };
            let to = if ix == end.line {
                end.char_ix.min(len)
            } else {
                len
            };
            rects.extend(line.highlight_rects(from, to));
        }
        rects
    }
}

fn distance_to_span(v: f32, start: f32, end: f32) -> f32 {
    if v < start {
        start - v
    } else if v > end {
        v - end
    } else {
        0.0
    }
}

fn sort_reading_order(lines: &mut Vec<OcrLine>) {
    lines.sort_by(|a, b| {
        a.rect
            .center_y()
            .total_cmp(&b.rect.center_y())
            .then_with(|| a.rect.left.total_cmp(&b.rect.left))
            .then_with(|| a.rect.top.total_cmp(&b.rect.top))
    });
    let mut ordered = Vec::with_capacity(lines.len());
    let mut row: Vec<OcrLine> = Vec::new();
    let mut row_y = 0.0_f32;
    let mut row_h = 0.0_f32;
    let sort_row = |row: &mut Vec<OcrLine>| {
        row.sort_by(|a, b| {
            a.rect
                .left
                .total_cmp(&b.rect.left)
                .then_with(|| a.rect.top.total_cmp(&b.rect.top))
        });
    };
    for line in lines.drain(..) {
        let same_row = !row.is_empty()
            && (line.rect.center_y() - row_y).abs() <= row_h.min(line.rect.height) * 0.5;
        if !same_row && !row.is_empty() {
            sort_row(&mut row);
            ordered.append(&mut row);
        }
        if row.is_empty() {
            row_y = line.rect.center_y();
            row_h = line.rect.height;
        }
        row.push(line);
    }
    if !row.is_empty() {
        sort_row(&mut row);
        ordered.append(&mut row);
    }
    *lines = ordered;
}

type CustomOcrFn = dyn Fn(&Path) -> ImageText + Send + Sync;

#[derive(Clone, Default)]
pub enum ImageOcr {
    #[default]
    Disabled,
    System,
    Custom(Arc<CustomOcrFn>),
}

impl fmt::Debug for ImageOcr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("ImageOcr::Disabled"),
            Self::System => f.write_str("ImageOcr::System"),
            Self::Custom(_) => f.write_str("ImageOcr::Custom(..)"),
        }
    }
}

impl ImageOcr {
    pub(crate) const fn is_enabled(&self) -> bool {
        match self {
            Self::Disabled => false,
            Self::System => cfg!(any(target_os = "macos", windows)),
            Self::Custom(_) => true,
        }
    }

    pub(crate) fn recognize(&self, path: &Path, image: Arc<RenderImage>) -> ImageText {
        match self {
            Self::Disabled => ImageText::default(),
            Self::Custom(provider) => {
                drop(image);
                provider(path)
            }
            #[cfg(any(target_os = "macos", windows))]
            Self::System => {
                let encoded = encode_render_image_bmp(&image);
                drop(image);
                encoded.map_or_else(ImageText::default, |(bmp, w, h)| recognize_bmp(&bmp, w, h))
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            Self::System => {
                drop(image);
                ImageText::default()
            }
        }
    }
}

#[cfg(any(target_os = "macos", windows))]
fn encode_render_image_bmp(image: &RenderImage) -> Option<(Vec<u8>, u32, u32)> {
    let size = image.size(0);
    let width = u32::try_from(size.width.0).ok()?;
    let height = u32::try_from(size.height.0).ok()?;
    if width < OCR_MIN_SIDE || height < OCR_MIN_SIDE {
        return None;
    }
    let bgra = image.as_bytes(0)?;
    let pixels = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?;
    if bgra.len() < pixels.checked_mul(4)? {
        return None;
    }
    let rgb = composite_bgra_to_rgb(width, height, bgra);
    let scaled = downscale_for_ocr(rgb);
    let (out_w, out_h) = scaled.dimensions();
    let mut bmp = Vec::new();
    scaled
        .write_to(&mut Cursor::new(&mut bmp), ImageFormat::Bmp)
        .ok()?;
    Some((bmp, out_w, out_h))
}

#[cfg(any(target_os = "macos", windows, test))]
fn composite_bgra_to_rgb(width: u32, height: u32, bgra: &[u8]) -> RgbImage {
    let (chunks, _) = bgra.as_chunks::<4>();
    let mut rgb = RgbImage::new(width, height);
    if !chunks.iter().any(|p| p[3] < 255) {
        for (dst, src) in rgb.pixels_mut().zip(chunks) {
            *dst = Rgb([src[2], src[1], src[0]]);
        }
        return rgb;
    }
    let (mut luma_sum, mut opaque_count) = (0_u64, 0_u64);
    for src in chunks {
        if src[3] >= 128 {
            let luma = 54 * u64::from(src[2]) + 183 * u64::from(src[1]) + 19 * u64::from(src[0]);
            luma_sum += luma >> 8;
            opaque_count += 1;
        }
    }
    let bg: u16 = if opaque_count > 0 && luma_sum / opaque_count > 165 {
        24
    } else {
        255
    };
    for (dst, src) in rgb.pixels_mut().zip(chunks) {
        let alpha = u16::from(src[3]);
        if alpha == 255 {
            *dst = Rgb([src[2], src[1], src[0]]);
        } else {
            let inv = 255 - alpha;
            let blend = |c: u8| -> u8 {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "alpha-blended channel stays within 0..=255"
                )]
                let out = ((u16::from(c) * alpha + bg * inv + 127) / 255) as u8;
                out
            };
            *dst = Rgb([blend(src[2]), blend(src[1]), blend(src[0])]);
        }
    }
    rgb
}

#[cfg(any(target_os = "macos", windows))]
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "downscaled image dimensions stay within 1..=OCR_MAX_SIDE"
)]
fn downscale_for_ocr(rgb: RgbImage) -> RgbImage {
    let (w, h) = rgb.dimensions();
    let long = w.max(h);
    if long <= OCR_MAX_SIDE {
        return rgb;
    }
    let ratio = OCR_MAX_SIDE as f32 / long as f32;
    let nw = ((w as f32 * ratio).round() as u32).max(1);
    let nh = ((h as f32 * ratio).round() as u32).max(1);
    image::imageops::resize(&rgb, nw, nh, image::imageops::FilterType::Triangle)
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, PartialEq, Eq)]
struct TokenSpan {
    start_char: usize,
    end_char: usize,
    utf16_loc: usize,
    utf16_len: usize,
    text: String,
}

#[cfg(any(target_os = "macos", test))]
fn is_cjk(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
    )
}

#[cfg(any(target_os = "macos", test))]
fn tokenize_line(text: &str) -> Vec<TokenSpan> {
    let mut spans = Vec::new();
    let mut char_ix = 0_usize;
    let mut utf16_ix = 0_usize;
    let mut cur_start_char: Option<usize> = None;
    let mut cur_start_u16 = 0_usize;
    let mut cur_text = String::new();

    let flush = |spans: &mut Vec<TokenSpan>,
                 start_char: &mut Option<usize>,
                 start_u16: usize,
                 end_char: usize,
                 end_u16: usize,
                 buf: &mut String| {
        if let Some(sc) = start_char.take()
            && !buf.is_empty()
        {
            spans.push(TokenSpan {
                start_char: sc,
                end_char,
                utf16_loc: start_u16,
                utf16_len: end_u16 - start_u16,
                text: std::mem::take(buf),
            });
        }
    };

    for ch in text.chars() {
        let u16_len = ch.len_utf16();
        if ch.is_whitespace() {
            flush(
                &mut spans,
                &mut cur_start_char,
                cur_start_u16,
                char_ix,
                utf16_ix,
                &mut cur_text,
            );
        } else if is_cjk(ch) {
            flush(
                &mut spans,
                &mut cur_start_char,
                cur_start_u16,
                char_ix,
                utf16_ix,
                &mut cur_text,
            );
            spans.push(TokenSpan {
                start_char: char_ix,
                end_char: char_ix + 1,
                utf16_loc: utf16_ix,
                utf16_len: u16_len,
                text: ch.to_string(),
            });
        } else {
            if cur_start_char.is_none() {
                cur_start_char = Some(char_ix);
                cur_start_u16 = utf16_ix;
            }
            cur_text.push(ch);
        }
        char_ix += 1;
        utf16_ix += u16_len;
    }
    flush(
        &mut spans,
        &mut cur_start_char,
        cur_start_u16,
        char_ix,
        utf16_ix,
        &mut cur_text,
    );
    spans
}

#[cfg(target_os = "macos")]
struct TempBmp(std::path::PathBuf);

#[cfg(target_os = "macos")]
impl TempBmp {
    fn write(bytes: &[u8]) -> std::io::Result<Self> {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..32 {
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("strikebrain-ocr-{pid}-{n}.bmp"));
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut file) => {
                    let guard = Self(path);
                    file.write_all(bytes)?;
                    file.flush()?;
                    return Ok(guard);
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not allocate temporary OCR image",
        ))
    }
}

#[cfg(target_os = "macos")]
impl Drop for TempBmp {
    fn drop(&mut self) {
        let _removed = std::fs::remove_file(&self.0);
    }
}

#[cfg(target_os = "macos")]
fn recognize_bmp(bmp: &[u8], _width: u32, _height: u32) -> ImageText {
    recognize_bmp_macos(bmp, cidre::vn::RequestTextRecognitionLevel::Accurate)
}

#[cfg(target_os = "macos")]
fn recognize_bmp_macos(bmp: &[u8], level: cidre::vn::RequestTextRecognitionLevel) -> ImageText {
    use cidre::{ns, objc, vn};

    let Ok(temp) = TempBmp::write(bmp) else {
        return ImageText::default();
    };
    let Some(path_str) = temp.0.to_str() else {
        return ImageText::default();
    };
    objc::ar_pool(|| {
        let url = ns::Url::with_fs_path_str(path_str, false);
        let handler = vn::ImageRequestHandler::with_url(&url, None);
        let run = |cpu_only: bool| {
            let mut request = vn::RecognizeTextRequest::new();
            request.set_recognition_level(level);
            request.set_uses_lang_correction(true);
            request.set_uses_cpu_only(cpu_only);
            if ns::ProcessInfo::current().os_version().major >= 13 {
                request.set_automatically_detects_lang(true);
            }
            let requests = ns::Array::<vn::Request>::from_slice(&[&request]);
            handler.perform(&requests).ok()?;
            request.results()
        };
        let Some(results) = run(false).or_else(|| run(true)) else {
            return ImageText::default();
        };
        let mut lines = Vec::new();
        for observation in results.iter() {
            let candidates = observation.top_candidates(1);
            let Some(top) = candidates.first() else {
                continue;
            };
            let text = top.string().to_string();
            if text.trim().is_empty() {
                continue;
            }
            let obs_box = observation.bounding_box();
            let line_rect = NormRect::from_vision(
                obs_box.origin.x,
                obs_box.origin.y,
                obs_box.size.width,
                obs_box.size.height,
            );
            let total_chars = text.chars().count().max(1);
            let words = tokenize_line(&text)
                .into_iter()
                .map(|tok| {
                    let rect = top
                        .bounding_box_for_range(ns::Range::new(tok.utf16_loc, tok.utf16_len))
                        .ok()
                        .map_or_else(
                            || {
                                #[expect(
                                    clippy::cast_precision_loss,
                                    reason = "line character counts are small UI metrics"
                                )]
                                let denom = total_chars as f32;
                                #[expect(
                                    clippy::cast_precision_loss,
                                    reason = "line character counts are small UI metrics"
                                )]
                                let (f0, f1) =
                                    (tok.start_char as f32 / denom, tok.end_char as f32 / denom);
                                line_rect.slice_horizontal(f0, f1)
                            },
                            |rect_obs| {
                                let b = rect_obs.bounding_box();
                                NormRect::from_vision(
                                    b.origin.x,
                                    b.origin.y,
                                    b.size.width,
                                    b.size.height,
                                )
                            },
                        );
                    OcrWord {
                        text: tok.text,
                        rect,
                        start: tok.start_char,
                        end: tok.end_char,
                    }
                })
                .collect();
            lines.push(OcrLine {
                text,
                rect: line_rect,
                words,
            });
        }
        ImageText::new(lines)
    })
}

#[cfg(windows)]
fn recognize_bmp(bmp: &[u8], width: u32, height: u32) -> ImageText {
    recognize_bmp_windows(bmp, width, height).unwrap_or_default()
}

#[cfg(windows)]
#[expect(
    clippy::cast_precision_loss,
    reason = "bounded OCR bitmap dimensions fit accurately in f32"
)]
fn recognize_bmp_windows(bmp: &[u8], width: u32, height: u32) -> windows::core::Result<ImageText> {
    use windows::{
        Graphics::Imaging::BitmapDecoder,
        Media::Ocr::OcrEngine,
        Storage::Streams::{DataWriter, InMemoryRandomAccessStream},
    };

    if width == 0 || height == 0 {
        return Ok(ImageText::default());
    }
    let stream = InMemoryRandomAccessStream::new()?;
    let writer = DataWriter::CreateDataWriter(&stream)?;
    writer.WriteBytes(bmp)?;
    let _stored = writer.StoreAsync()?.join()?;
    let _flushed = writer.FlushAsync()?.join()?;
    let _detached = writer.DetachStream()?;
    stream.Seek(0)?;

    let decoder =
        BitmapDecoder::CreateWithIdAsync(BitmapDecoder::BmpDecoderId()?, &stream)?.join()?;
    let bitmap = decoder.GetSoftwareBitmapAsync()?.join()?;
    let engine = OcrEngine::TryCreateFromUserProfileLanguages()?;
    let result = engine.RecognizeAsync(&bitmap)?.join()?;

    let (fw, fh) = (width as f32, height as f32);
    let mut lines = Vec::new();
    for line in result.Lines()? {
        let mut words = Vec::new();
        for word in line.Words()? {
            let text = word.Text()?.to_string_lossy();
            let r = word.BoundingRect()?;
            let rect = NormRect::from_bounds(
                r.X / fw,
                r.Y / fh,
                (r.X + r.Width) / fw,
                (r.Y + r.Height) / fh,
            );
            words.push((text, rect));
        }
        if let Some(ocr_line) = OcrLine::from_words(words) {
            lines.push(ocr_line);
        }
    }
    Ok(ImageText::new(lines))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_text() -> ImageText {
        let line0 = OcrLine::from_words(vec![
            (
                "Hello".into(),
                NormRect::from_bounds(0.10, 0.10, 0.30, 0.18),
            ),
            (
                "world".into(),
                NormRect::from_bounds(0.34, 0.10, 0.54, 0.18),
            ),
        ])
        .unwrap();
        let line1 = OcrLine::from_words(vec![
            (
                "Second".into(),
                NormRect::from_bounds(0.10, 0.25, 0.34, 0.33),
            ),
            (
                "line!".into(),
                NormRect::from_bounds(0.38, 0.25, 0.54, 0.33),
            ),
        ])
        .unwrap();
        ImageText::new(vec![line1, line0])
    }

    #[test]
    fn reading_order_sorts_top_to_bottom_then_left_to_right() {
        let text = sample_text();
        assert_eq!(text.full_text(), "Hello world\nSecond line!");
    }

    #[test]
    fn vision_bottom_left_coordinates_convert_to_top_left_normalized_rects() {
        let r = NormRect::from_vision(0.2, 0.7, 0.3, 0.1);
        assert!((r.left - 0.2).abs() < 1e-5);
        assert!((r.top - 0.2).abs() < 1e-5);
        assert!((r.width - 0.3).abs() < 1e-5);
        assert!((r.height - 0.1).abs() < 1e-5);
    }

    #[test]
    fn tokenize_tracks_utf16_and_char_offsets_for_ascii_emoji_and_cjk() {
        let spans = tokenize_line("café 😀 世界 ok");
        assert_eq!(spans.len(), 5);
        assert_eq!(
            (
                spans[0].text.as_str(),
                spans[0].start_char,
                spans[0].end_char,
                spans[0].utf16_loc,
                spans[0].utf16_len
            ),
            ("café", 0, 4, 0, 4)
        );
        assert_eq!(
            (
                spans[1].text.as_str(),
                spans[1].start_char,
                spans[1].end_char,
                spans[1].utf16_loc,
                spans[1].utf16_len
            ),
            ("😀", 5, 6, 5, 2)
        );
        assert_eq!(
            (
                spans[2].text.as_str(),
                spans[2].start_char,
                spans[2].end_char,
                spans[2].utf16_loc,
                spans[2].utf16_len
            ),
            ("世", 7, 8, 8, 1)
        );
        assert_eq!(
            (
                spans[3].text.as_str(),
                spans[3].start_char,
                spans[3].end_char,
                spans[3].utf16_loc,
                spans[3].utf16_len
            ),
            ("界", 8, 9, 9, 1)
        );
        assert_eq!(
            (
                spans[4].text.as_str(),
                spans[4].start_char,
                spans[4].end_char,
                spans[4].utf16_loc,
                spans[4].utf16_len
            ),
            ("ok", 10, 12, 11, 2)
        );
    }

    #[test]
    fn hit_test_word_line_and_multiline_selection_extract_expected_text() {
        let text = sample_text();
        let hit = text.hit_test(0.18, 0.14, 0.01, 0.01).unwrap();
        assert_eq!(hit.line, 0);
        let word = text.word_selection(hit.line, 0.18).unwrap();
        assert_eq!(text.extract_text(word), "Hello");

        let full_line = text.line_selection(1).unwrap();
        assert_eq!(text.extract_text(full_line), "Second line!");

        let multi = TextSelection {
            anchor: TextPos {
                line: 0,
                char_ix: 6,
            },
            focus: TextPos {
                line: 1,
                char_ix: 6,
            },
        };
        assert_eq!(text.extract_text(multi), "world\nSecond");
        let rects = text.selection_rects(multi);
        assert_eq!(rects.len(), 2);
        assert!((rects[0].left - 0.34).abs() < 1e-4);
        assert!((rects[1].right() - 0.34).abs() < 1e-4);

        let all = text.all_selection().unwrap();
        assert_eq!(text.extract_text(all), "Hello world\nSecond line!");
    }

    #[test]
    fn a_point_past_the_end_of_a_line_is_on_that_line() {
        let line = |word: &str, top: f32, right: f32| {
            let rect = NormRect::from_bounds(0.10, top, right, top + 0.05);
            OcrLine::from_words(vec![(word.into(), rect)]).unwrap()
        };
        let text = ImageText::new(vec![line("Short", 0.10, 0.30), line("Across", 0.17, 0.95)]);
        let end_of = |line, char_ix| Some(TextPos { line, char_ix });
        assert_eq!(text.nearest_pos(0.95, 0.12), end_of(0, 5));
        assert_eq!(text.nearest_pos(0.95, 0.15), end_of(0, 5));
        assert_eq!(text.nearest_pos(0.95, 0.169), end_of(1, 6));
    }

    #[test]
    fn a_point_beside_or_between_lines_stays_in_their_column() {
        let line = |text: &str, left: f32, right: f32, top: f32| {
            let rect = NormRect::from_bounds(left, top, right, top + 0.05);
            OcrLine::from_words(vec![(text.into(), rect)]).unwrap()
        };
        let apart = || vec![line("Hello", 0.1, 0.3, 0.1), line("Send", 0.8, 0.95, 0.9)];
        let columns = || {
            vec![
                line("left 1", 0.1, 0.45, 0.1),
                line("left 2", 0.1, 0.45, 0.2),
                line("right 1", 0.55, 0.9, 0.13),
                line("right 2", 0.55, 0.9, 0.23),
            ]
        };
        let headed = || {
            let mut lines = vec![line("Heading", 0.1, 0.9, 0.04)];
            lines.extend(columns());
            lines
        };
        for (lines, x, y, nearest) in [
            (apart(), 0.9, 0.12, "Hello"),
            (apart(), 0.9, 0.16, "Hello"),
            (columns(), 0.3, 0.16, "left 1"),
            (columns(), 0.3, 0.19, "left 2"),
            (columns(), 0.7, 0.19, "right 1"),
            (columns(), 0.7, 0.22, "right 2"),
            (columns(), 0.05, 0.122, "left 1"),
            (columns(), 0.05, 0.16, "left 1"),
            (columns(), 0.95, 0.22, "right 2"),
            (columns(), 0.3, 0.5, "left 2"),
            (headed(), 0.7, 0.105, "Heading"),
            (headed(), 0.7, 0.125, "right 1"),
        ] {
            let text = ImageText::new(lines);
            let line = text.nearest_pos(x, y).unwrap().line;
            assert_eq!(text.lines[line].text, nearest, "at {x}, {y}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_vision_recognizes_rendered_text_and_bounding_boxes() {
        let (w, h) = (860_u32, 240_u32);
        let mut img = RgbImage::from_pixel(w, h, Rgb([255, 255, 255]));
        let ink = Rgb([15, 15, 15]);
        let mut rect = |x: u32, y: u32, rw: u32, rh: u32| {
            for dy in 0..rh {
                for dx in 0..rw {
                    img.put_pixel(x + dx, y + dy, ink);
                }
            }
        };
        let (top, gh, gw, s) = (84_u32, 72_u32, 42_u32, 8_u32);
        let draw_char = |ch: char, x: u32, rect: &mut dyn FnMut(u32, u32, u32, u32)| match ch {
            'H' => {
                rect(x, top, s, gh);
                rect(x + gw - s, top, s, gh);
                rect(x, top + (gh - s) / 2, gw, s);
            }
            'E' => {
                rect(x, top, s, gh);
                rect(x, top, gw, s);
                rect(x, top + (gh - s) / 2, gw - 6, s);
                rect(x, top + gh - s, gw, s);
            }
            'F' => {
                rect(x, top, s, gh);
                rect(x, top, gw, s);
                rect(x, top + (gh - s) / 2, gw - 6, s);
            }
            'I' => {
                rect(x + 6, top, gw - 12, s);
                rect(x + (gw - s) / 2, top, s, gh);
                rect(x + 6, top + gh - s, gw - 12, s);
            }
            'L' => {
                rect(x, top, s, gh);
                rect(x, top + gh - s, gw, s);
            }
            'T' => {
                rect(x, top, gw, s);
                rect(x + (gw - s) / 2, top, s, gh);
            }
            'S' => {
                rect(x, top, gw, s);
                rect(x, top, s, gh / 2);
                rect(x, top + (gh - s) / 2, gw, s);
                rect(x + gw - s, top + gh / 2, s, gh / 2);
                rect(x, top + gh - s, gw, s);
            }
            _ => {}
        };
        let mut cursor = 48_u32;
        for ch in "THE TEST FILE".chars() {
            if ch == ' ' {
                cursor += 32;
            } else {
                draw_char(ch, cursor, &mut rect);
                cursor += gw + 12;
            }
        }
        let mut bmp = Vec::new();
        img.write_to(&mut Cursor::new(&mut bmp), ImageFormat::Bmp)
            .unwrap();
        let recognized = recognize_bmp_macos(&bmp, cidre::vn::RequestTextRecognitionLevel::Fast);
        let full = recognized.full_text().to_ascii_uppercase();
        assert!(full.contains("THE"), "got: {full:?}");
        assert!(full.contains("TEST"), "got: {full:?}");
        assert!(full.contains("FILE"), "got: {full:?}");
        let line = &recognized.lines[0];
        assert!(
            line.rect.top > 0.2 && line.rect.bottom() < 0.85,
            "{:?}",
            line.rect
        );
        assert!(line.words.len() >= 3, "{:?}", line.words);
    }

    #[test]
    fn transparent_bgra_composites_dark_and_light_ink_with_high_contrast() {
        let mut dark_on_clear = vec![0_u8; 4 * 4 * 4];
        dark_on_clear[0..4].copy_from_slice(&[10, 10, 10, 255]);
        let rgb = composite_bgra_to_rgb(4, 4, &dark_on_clear);
        assert_eq!(*rgb.get_pixel(0, 0), Rgb([10, 10, 10]));
        assert_eq!(*rgb.get_pixel(1, 0), Rgb([255, 255, 255]));

        let mut light_on_clear = vec![0_u8; 4 * 4 * 4];
        light_on_clear[0..4].copy_from_slice(&[245, 245, 245, 255]);
        let rgb = composite_bgra_to_rgb(4, 4, &light_on_clear);
        assert_eq!(*rgb.get_pixel(0, 0), Rgb([245, 245, 245]));
        assert_eq!(*rgb.get_pixel(1, 0), Rgb([24, 24, 24]));
    }

    #[test]
    fn reading_order_handles_staggered_and_overlapping_boxes_without_panicking() {
        let make = |label: &str, left: f32, top: f32, height: f32| {
            OcrLine::from_words(vec![(
                label.into(),
                NormRect::from_bounds(left, top, left + 0.15, top + height),
            )])
            .unwrap()
        };
        let triple = ImageText::new(vec![
            make("A", 0.70, 0.10, 0.10),
            make("B", 0.40, 0.14, 0.10),
            make("C", 0.10, 0.18, 0.10),
        ]);
        assert_eq!(triple.full_text(), "B\nA\nC");

        let mut staggered = Vec::new();
        for i in 0..100_u32 {
            #[expect(
                clippy::cast_precision_loss,
                reason = "small test loop indices convert accurately to f32"
            )]
            let top = (i as f32 * 0.008) % 0.85;
            #[expect(
                clippy::cast_precision_loss,
                reason = "small test loop indices convert accurately to f32"
            )]
            let left = ((99 - i) % 10) as f32 * 0.08;
            staggered.push(make(&format!("L{i}"), left, top, 0.10));
        }
        let sorted = ImageText::new(staggered);
        assert_eq!(sorted.lines.len(), 100);
    }

    #[test]
    fn system_ocr_enabled_matches_platform_support() {
        assert!(!ImageOcr::Disabled.is_enabled());
        assert_eq!(
            ImageOcr::System.is_enabled(),
            cfg!(any(target_os = "macos", windows))
        );
        assert!(ImageOcr::Custom(Arc::new(|_| ImageText::default())).is_enabled());
    }

    #[test]
    fn rtl_lines_hit_test_select_and_highlight_in_reading_order() {
        let line = OcrLine::from_words(vec![
            ("שלום".into(), NormRect::from_bounds(0.60, 0.20, 0.90, 0.30)),
            ("עולם".into(), NormRect::from_bounds(0.10, 0.20, 0.40, 0.30)),
        ])
        .unwrap();
        let text = ImageText::new(vec![line]);

        let second_hit = text.hit_test(0.25, 0.25, 0.01, 0.01).unwrap();
        let second_word = text.word_selection(second_hit.line, 0.25).unwrap();
        assert_eq!(text.extract_text(second_word), "עולם");

        let first_hit = text.hit_test(0.75, 0.25, 0.01, 0.01).unwrap();
        let first_word = text.word_selection(first_hit.line, 0.75).unwrap();
        assert_eq!(text.extract_text(first_word), "שלום");

        let start = text.hit_test(0.89, 0.25, 0.01, 0.01).unwrap();
        let mid_second = text.hit_test(0.25, 0.25, 0.01, 0.01).unwrap();
        let partial = TextSelection {
            anchor: start,
            focus: mid_second,
        };
        assert_eq!(text.extract_text(partial), "שלום עו");
        let rects = text.selection_rects(partial);
        assert_eq!(rects.len(), 1);
        assert!((rects[0].left - 0.25).abs() < 1e-4, "{:?}", rects[0]);
        assert!((rects[0].right() - 0.90).abs() < 1e-4, "{:?}", rects[0]);

        assert_eq!(text.lines[0].char_index_at_x(0.95), 0);
        assert_eq!(text.lines[0].char_index_at_x(0.05), 9);
    }

    #[test]
    fn mixed_rtl_and_numeric_runs_hit_test_and_highlight_digits_left_to_right() {
        let line = OcrLine::from_words(vec![
            ("שנה".into(), NormRect::from_bounds(0.60, 0.20, 0.90, 0.30)),
            ("2026".into(), NormRect::from_bounds(0.10, 0.20, 0.40, 0.30)),
        ])
        .unwrap();
        let text = ImageText::new(vec![line]);

        assert_eq!(text.lines[0].char_index_at_x(0.11), 4);
        assert_eq!(text.lines[0].char_index_at_x(0.39), 8);

        let first_digit = TextSelection {
            anchor: TextPos {
                line: 0,
                char_ix: 4,
            },
            focus: TextPos {
                line: 0,
                char_ix: 5,
            },
        };
        assert_eq!(text.extract_text(first_digit), "2");
        let digit_rects = text.selection_rects(first_digit);
        assert_eq!(digit_rects.len(), 1);
        assert!(
            (digit_rects[0].left - 0.10).abs() < 1e-4,
            "{:?}",
            digit_rects[0]
        );
        assert!(
            (digit_rects[0].right() - 0.175).abs() < 1e-4,
            "{:?}",
            digit_rects[0]
        );

        let mixed = TextSelection {
            anchor: TextPos {
                line: 0,
                char_ix: 0,
            },
            focus: TextPos {
                line: 0,
                char_ix: 6,
            },
        };
        assert_eq!(text.extract_text(mixed), "שנה 20");
        let mixed_rects = text.selection_rects(mixed);
        assert_eq!(mixed_rects.len(), 2);
        assert!((mixed_rects[0].left - 0.10).abs() < 1e-4);
        assert!((mixed_rects[0].right() - 0.25).abs() < 1e-4);
        assert!((mixed_rects[1].left - 0.60).abs() < 1e-4);
        assert!((mixed_rects[1].right() - 0.90).abs() < 1e-4);
    }
}
