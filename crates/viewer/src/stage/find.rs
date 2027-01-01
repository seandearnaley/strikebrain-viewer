//! Floating in-file Find bar (`⌘F` / `Ctrl+F`) for Stage Code, Prose, and
//! Markdown views, plus jump-to-match plumbing from Stage Search results.

use std::ops::Range;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::text::RangeHighlight;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, h_flex,
};
use gpui_kit::{
    App, AppContext as _, Context, Entity, Focusable as _, IntoElement, ParentElement as _, Role,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, TestSupportExt as _,
    Window, div, prelude::*, px,
};

use super::{Content, Stage};
use crate::keys::{CloseFind, FindInFile, FindNext, FindPrevious, STAGE_FIND};
use crate::search::Snippet;
use crate::theme::TABULAR_FIGURES;

/// State of the floating in-file Find bar owned by [`Stage`].
pub(super) struct StageFind {
    open: bool,
    input: Entity<InputState>,
    case_sensitive: bool,
    /// Matched UTF-8 byte ranges in the active Markdown document's rendered text.
    markdown_matches: Vec<Range<usize>>,
    /// 0-based active match index in `markdown_matches`.
    markdown_current: usize,
    /// Temporary match highlight placed by a Search jump in Markdown (cleared
    /// when starting a new find or switching files).
    jump_highlight: bool,
    /// The Markdown source already scanned by the active Find query, preventing
    /// the `TextViewState` observer from re-notifying in a feedback loop.
    markdown_synced: Option<SharedString>,
    _subscription: Subscription,
}

impl std::fmt::Debug for StageFind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StageFind")
            .field("open", &self.open)
            .field("case_sensitive", &self.case_sensitive)
            .field("markdown_matches", &self.markdown_matches.len())
            .finish_non_exhaustive()
    }
}

impl StageFind {
    pub(super) fn new(window: &mut Window, cx: &mut Context<Stage>) -> Self {
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("Find"));
        let subscription = cx.subscribe(&input, |stage: &mut Stage, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) && stage.find.open {
                stage.apply_find(true, cx);
            }
        });
        Self {
            open: false,
            input,
            case_sensitive: false,
            markdown_matches: Vec::new(),
            markdown_current: 0,
            jump_highlight: false,
            markdown_synced: None,
            _subscription: subscription,
        }
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    pub(super) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.open && self.input.focus_handle(cx).contains_focused(window, cx)
    }
}

impl Stage {
    /// Whether the Stage currently shows a searchable text, code, or Markdown document.
    pub(crate) fn can_find_in_file(&self) -> bool {
        !self.asked.presenting
            && self.asked.mode == super::StageMode::File
            && self.asked.folder.is_none()
            && matches!(
                self.content,
                Content::Code(_) | Content::Table(_) | Content::Mermaid(_) | Content::Markdown(_)
            )
    }

    /// Opens or re-focuses the floating in-file Find bar for the open document.
    pub(crate) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_find_in_file() {
            return;
        }
        if matches!(self.content, Content::Mermaid(_)) {
            let _ = self.switch_mermaid_to_source(window, cx);
        }
        self.find.open = true;
        self.find.jump_highlight = false;
        self.find.input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        self.apply_find(true, cx);
        self.sync_inspector(false, cx);
        cx.notify();
    }

    pub(crate) fn open_find_with_query(
        &mut self,
        query: &str,
        case_sensitive: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.can_find_in_file() {
            return false;
        }
        self.find.case_sensitive = case_sensitive;
        self.open_find(window, cx);
        self.find.input.update(cx, |input, cx| {
            input.set_value(query.to_owned(), window, cx);
        });
        self.apply_find(true, cx);
        cx.notify();
        true
    }

    /// Closes the floating in-file Find bar and clears all in-document highlights.
    pub(super) fn close_find(
        &mut self,
        focus_stage: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_open = self.find.open;
        let had_jump = std::mem::take(&mut self.find.jump_highlight);
        self.find.open = false;
        self.find.markdown_matches.clear();
        self.find.markdown_current = 0;
        self.find.markdown_synced = None;
        if was_open || had_jump {
            self.text_views.close_code_search(cx);
            self.table.close_find(cx);
            self.text_views.clear_markdown_highlights(cx);
            if focus_stage {
                window.focus(&self.focus_handle, cx);
            }
            self.sync_inspector(false, cx);
            cx.notify();
        }
    }

    /// Recomputes in-file matches and highlights against the active viewer.
    pub(super) fn apply_find(&mut self, scroll: bool, cx: &mut Context<Self>) {
        if !self.find.open {
            return;
        }
        let query = self.find.input.read(cx).value();
        let case_insensitive = !self.find.case_sensitive;
        match &self.content {
            Content::Code(_) => {
                self.find.markdown_matches.clear();
                self.find.markdown_current = 0;
                self.find.markdown_synced = None;
                self.text_views
                    .set_code_search(&query, case_insensitive, scroll, cx);
            }
            Content::Table(_) => self.table.find(&query, case_insensitive, scroll, cx),
            Content::Markdown(_) => {
                self.find.markdown_synced = None;
                self.apply_markdown_find(&query, case_insensitive, scroll, cx);
            }
            Content::Blank
            | Content::Image(..)
            | Content::Audio(_)
            | Content::Video(_)
            | Content::Mermaid(_)
            | Content::Pdf(_)
            | Content::Unsupported { .. } => {}
        }
        cx.notify();
    }

    /// Refreshes Markdown Find highlights once asynchronous parsing finishes.
    pub(super) fn sync_markdown_find(&mut self, cx: &mut Context<Self>) {
        if !self.find.open || !matches!(self.content, Content::Markdown(_)) {
            return;
        }
        let rendered = self.text_views.markdown.read(cx).rendered_text();
        if rendered.source() != self.text_views.markdown_source.as_ref()
            || self.find.markdown_synced.as_deref() == Some(rendered.source())
        {
            return;
        }
        let query = self.find.input.read(cx).value();
        let case_insensitive = !self.find.case_sensitive;
        self.apply_markdown_find(&query, case_insensitive, false, cx);
    }

    fn apply_markdown_find(
        &mut self,
        query: &str,
        case_insensitive: bool,
        scroll: bool,
        cx: &mut Context<Self>,
    ) {
        let rendered = self.text_views.markdown.read(cx).rendered_text();
        if rendered.source() != self.text_views.markdown_source.as_ref() {
            return;
        }
        self.find.markdown_synced = Some(self.text_views.markdown_source.clone());
        if query.is_empty() {
            self.find.markdown_matches.clear();
            self.find.markdown_current = 0;
            self.text_views.clear_markdown_highlights(cx);
            return;
        }
        let matches = find_ranges(rendered.as_str(), query, case_insensitive);
        let was = self.find.markdown_matches.get(self.find.markdown_current);
        let was = was.map_or(0, |range| range.start);
        let next = matches.partition_point(|range| range.start < was);
        let current = if next < matches.len() { next } else { 0 };
        self.find.markdown_matches = matches;
        self.find.markdown_current = current;
        self.paint_markdown_matches(scroll, cx);
    }

    fn paint_markdown_matches(&self, scroll: bool, cx: &mut Context<Self>) {
        let theme = cx.theme();
        let active_bg = theme
            .warning
            .opacity(if theme.is_dark() { 0.45 } else { 0.5 });
        let passive_bg = theme
            .warning
            .opacity(if theme.is_dark() { 0.2 } else { 0.24 });
        let current = self.find.markdown_current;
        let highlights: Vec<RangeHighlight> = self
            .find
            .markdown_matches
            .iter()
            .enumerate()
            .map(|(ix, range)| {
                RangeHighlight::new(
                    range.clone(),
                    if ix == current { active_bg } else { passive_bg },
                )
            })
            .collect();
        let active_range = self.find.markdown_matches.get(current).cloned();
        self.text_views.markdown.update(cx, |view, cx| {
            if highlights.is_empty() {
                view.clear_range_highlights(cx);
            } else {
                let _applied = view.set_range_highlights(highlights, cx);
            }
            if scroll && let Some(range) = active_range {
                let _revealed = view.reveal_range(range, cx);
            }
        });
    }

    pub(super) fn step_find(&mut self, forward: bool, cx: &mut Context<Self>) {
        if !self.find.open {
            return;
        }
        match &self.content {
            Content::Code(_) => {
                self.text_views.step_code_search(forward, cx);
            }
            Content::Table(_) => self.table.step_find(forward, cx),
            Content::Markdown(_) => {
                let len = self.find.markdown_matches.len();
                if len == 0 {
                    return;
                }
                self.find.markdown_current = if forward {
                    (self.find.markdown_current + 1) % len
                } else if self.find.markdown_current == 0 {
                    len - 1
                } else {
                    self.find.markdown_current - 1
                };
                self.paint_markdown_matches(true, cx);
            }
            Content::Blank
            | Content::Image(..)
            | Content::Audio(_)
            | Content::Video(_)
            | Content::Mermaid(_)
            | Content::Pdf(_)
            | Content::Unsupported { .. } => {}
        }
        cx.notify();
    }

    fn toggle_find_case(&mut self, cx: &mut Context<Self>) {
        self.find.case_sensitive = !self.find.case_sensitive;
        self.apply_find(true, cx);
    }

    fn find_counts(&self, cx: &App) -> (usize, usize) {
        match &self.content {
            Content::Code(_) => self.text_views.code_search_counts(cx),
            Content::Table(_) => self.table.find_counts(cx),
            Content::Markdown(_) => {
                let total = self.find.markdown_matches.len();
                let current = if total == 0 {
                    0
                } else {
                    self.find.markdown_current + 1
                };
                (current, total)
            }
            Content::Blank
            | Content::Image(..)
            | Content::Audio(_)
            | Content::Video(_)
            | Content::Mermaid(_)
            | Content::Pdf(_)
            | Content::Unsupported { .. } => (0, 0),
        }
    }

    /// Jumps to a matched Search snippet once the target document is shown on
    /// the Stage (including after asynchronous Markdown parsing finishes).
    pub(super) fn reveal_match(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pending) = self.state.read(cx).pending_match().cloned() else {
            return;
        };
        match &self.content {
            Content::Code(file) if file.path.as_ref() == pending.path.as_path() => {
                self.state.update(cx, |s, _| {
                    let _ = s.take_pending_match();
                });
                let path = Arc::clone(&file.path);
                let range = self.text_views.jump_to_code_match(&pending.snippet, cx);
                if let Some(range) = range
                    && self.text_views.code_needs_layout(cx)
                {
                    cx.on_next_frame(window, move |this, _, cx| {
                        if let Content::Code(current) = &this.content
                            && current.path == path
                        {
                            this.text_views.select_code_range(range, cx);
                        }
                    });
                }
            }
            Content::Mermaid(file) if file.path.as_ref() == pending.path.as_path() => {
                if self.switch_mermaid_to_source(window, cx) {
                    self.reveal_match(window, cx);
                }
            }
            Content::Table(file) if file.path.as_ref() == pending.path.as_path() => {
                self.state.update(cx, |s, _| {
                    let _ = s.take_pending_match();
                });
                self.table.jump_to_byte(pending.snippet.byte_offset, cx);
            }
            Content::Markdown(file) if file.path.as_ref() == pending.path.as_path() => {
                let rendered = self.text_views.markdown.read(cx).rendered_text();
                if rendered.source() != self.text_views.markdown_source.as_ref() {
                    return;
                }
                self.state.update(cx, |s, _| {
                    let _ = s.take_pending_match();
                });
                let range = markdown_match_range(&rendered, &pending.snippet);
                if let Some(range) = range {
                    let bg =
                        cx.theme()
                            .warning
                            .opacity(if cx.theme().is_dark() { 0.42 } else { 0.48 });
                    self.find.jump_highlight = true;
                    self.text_views.markdown.update(cx, |view, cx| {
                        let _applied =
                            view.set_range_highlights([RangeHighlight::new(range.clone(), bg)], cx);
                        let _revealed = view.reveal_range(range, cx);
                    });
                }
            }
            _ => {}
        }
    }

    pub(super) fn render_find_bar(&self, cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let query_empty = self.find.input.read(cx).value().is_empty();
        let (current, total) = self.find_counts(cx);
        let count_text: SharedString = format!("{current} of {total}").into();
        let no_matches = total == 0;

        h_flex()
            .id("stage-find-bar")
            .test_support()
            .key_context(STAGE_FIND)
            .on_action(cx.listener(|this, _: &FindNext, _, cx| this.step_find(true, cx)))
            .on_action(cx.listener(|this, _: &FindPrevious, _, cx| this.step_find(false, cx)))
            .on_action(cx.listener(|this, _: &CloseFind, window, cx| {
                this.close_find(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindInFile, window, cx| {
                this.open_find(window, cx);
            }))
            .absolute()
            .top_3()
            .right_4()
            .max_w(gpui_kit::relative(0.92))
            .w(px(344.))
            .px_2()
            .py_1p5()
            .gap_1()
            .items_center()
            .rounded(theme.radius_lg)
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover.opacity(0.96))
            .shadow_md()
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.find.input)
                        .id("stage-find-input")
                        .small()
                        .cleanable(true),
                ),
            )
            .when(!query_empty, |bar| {
                bar.child(
                    div()
                        .id("stage-find-count")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(count_text.clone())
                        .flex_shrink_0()
                        .px_1()
                        .font_features(TABULAR_FIGURES.clone())
                        .text_xs()
                        .text_color(if no_matches {
                            theme.danger
                        } else {
                            theme.muted_foreground
                        })
                        .child(count_text),
                )
            })
            .child(
                Button::new("stage-find-case")
                    .xsmall()
                    .ghost()
                    .label("Aa")
                    .selected(self.find.case_sensitive)
                    .tooltip("Match case")
                    .accessibility_label("Match case")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_find_case(cx))),
            )
            .child(
                Button::new("stage-find-prev")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ChevronUp)
                    .disabled(no_matches)
                    .tooltip("Previous match")
                    .accessibility_label("Previous match")
                    .on_click(cx.listener(|this, _, _, cx| this.step_find(false, cx))),
            )
            .child(
                Button::new("stage-find-next")
                    .xsmall()
                    .ghost()
                    .icon(IconName::ChevronDown)
                    .disabled(no_matches)
                    .tooltip("Next match")
                    .accessibility_label("Next match")
                    .on_click(cx.listener(|this, _, _, cx| this.step_find(true, cx))),
            )
            .child(
                Button::new("stage-find-close")
                    .xsmall()
                    .ghost()
                    .icon(IconName::Close)
                    .tooltip("Close")
                    .accessibility_label("Close")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_find(true, window, cx);
                    })),
            )
    }
}

/// Maps a Search [`Snippet`] source byte range into a rendered Markdown range,
/// falling back to locating the matched snippet text if source punctuation
/// shifted the exact byte span.
fn markdown_match_range(
    rendered: &gpui_kit::component::text::RenderedText,
    snippet: &Snippet,
) -> Option<Range<usize>> {
    let source = rendered.source();
    let start = snippet.byte_offset.min(source.len());
    let end = snippet
        .byte_offset
        .saturating_add(snippet.match_len.max(1))
        .min(source.len());
    if start < end
        && source.is_char_boundary(start)
        && source.is_char_boundary(end)
        && let Some(range) = rendered.range_for_source(start..end)
    {
        return Some(range);
    }
    let trimmed = snippet.text.trim();
    if !trimmed.is_empty() {
        let hits = find_ranges(rendered.as_str(), trimmed, true);
        if let Some(first) = hits.into_iter().next() {
            return Some(first);
        }
    }
    None
}

/// `ch` in lowercase, one letter at a time whatever is around it: a sigma
/// that ends a word is written `ς`, and is the same letter as `σ`.
fn folded(ch: char) -> impl Iterator<Item = char> {
    ch.to_lowercase().map(|c| if c == 'ς' { 'σ' } else { c })
}

/// Finds all non-overlapping UTF-8 byte ranges matching `needle` inside
/// `haystack`, safely preserving UTF-8 character boundaries under Unicode
/// case-folding.
pub(super) fn find_ranges(
    haystack: &str,
    needle: &str,
    case_insensitive: bool,
) -> Vec<Range<usize>> {
    if needle.is_empty() || haystack.is_empty() {
        return Vec::new();
    }
    if !case_insensitive {
        return haystack
            .match_indices(needle)
            .map(|(start, slice)| start..start + slice.len())
            .collect();
    }
    if needle.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle.as_bytes();
        let mut ranges = Vec::new();
        let mut i = 0;
        while i + n.len() <= h.len() {
            if h[i..i + n.len()].eq_ignore_ascii_case(n)
                && haystack.is_char_boundary(i)
                && haystack.is_char_boundary(i + n.len())
            {
                ranges.push(i..i + n.len());
                i += n.len();
            } else {
                i += 1;
            }
        }
        return ranges;
    }
    let lower_needle: String = needle.chars().flat_map(folded).collect();
    if lower_needle.is_empty() {
        return Vec::new();
    }
    let mut lower = String::with_capacity(haystack.len());
    let mut starts = Vec::with_capacity(haystack.len());
    let mut ends = Vec::with_capacity(haystack.len());
    for (orig_start, ch) in haystack.char_indices() {
        let orig_end = orig_start + ch.len_utf8();
        for lc in folded(ch) {
            let len = lc.len_utf8();
            lower.push(lc);
            starts.extend(std::iter::repeat_n(orig_start, len));
            ends.extend(std::iter::repeat_n(orig_end, len));
        }
    }
    lower
        .match_indices(&lower_needle)
        .filter_map(|(s, m)| {
            let e = s + m.len();
            let orig_s = *starts.get(s)?;
            let orig_e = *ends.get(e.checked_sub(1)?)?;
            (orig_s < orig_e
                && haystack.is_char_boundary(orig_s)
                && haystack.is_char_boundary(orig_e))
            .then_some(orig_s..orig_e)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::find_ranges;

    #[test]
    fn find_ranges_handles_case_sensitivity_and_unicode_boundaries() {
        assert_eq!(
            find_ranges("Foo foo FOO", "foo", true),
            vec![0..3, 4..7, 8..11]
        );
        assert_eq!(find_ranges("Foo foo FOO", "foo", false), vec![4..7]);
        // In-file Find is literal even when case-insensitive. FTS uses unicode61.
        assert_eq!(
            find_ranges("Café", "cafe", true),
            Vec::<std::ops::Range<usize>>::new()
        );
        let expanded = find_ranges("İçecek", "i\u{307}çecek", true);
        assert_eq!(expanded.len(), 1);
        assert_eq!(expanded[0], 0.."İçecek".len());
        let unicode = "Café café CAFÉ";
        let ranges = find_ranges(unicode, "café", true);
        assert_eq!(ranges.len(), 3);
        for range in ranges {
            assert!(unicode.get(range).is_some());
        }
        let word = 0.."ΟΔΟΣ".len();
        for (text, needle) in [("ΟΔΟΣ", "ΟΔΟΣ"), ("οδός ΟΔΟΣ", "οδος"), ("οδος", "ΟΔΟΣ")]
        {
            let found = find_ranges(text, needle, true);
            assert_eq!(
                found.last().unwrap().len(),
                word.len(),
                "{needle} in {text}"
            );
        }
        assert_eq!(
            find_ranges("abc", "", true),
            Vec::<std::ops::Range<usize>>::new()
        );
    }

    fn open_seeded_fts_window(
        cx: &mut gpui_kit::TestAppContext,
        files: &[(&str, &str)],
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        gpui_kit::AnyWindowHandle,
        gpui_kit::Entity<crate::AppView>,
    ) {
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};

        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();
        for (name, body) in files {
            std::fs::write(root.join(name), body).unwrap();
        }
        crate::search::seed_fts_for_test(store.path(), &root, files).unwrap();
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let root_clone = root.clone();
        let search_dir = store.path().to_owned();
        let opening = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(1000.), px(600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        crate::AppView::with_session(
                            crate::Launch::Folders(vec![root_clone]),
                            crate::Session {
                                search_dir: Some(search_dir),
                                ..Default::default()
                            },
                            window,
                            cx,
                        )
                    })
                },
            )
        });
        let (window, view) = finish_open(cx, opening).unwrap();
        cx.run_until_parked();
        (dir, store, window, view)
    }

    fn finish_open<T: 'static>(cx: &gpui_kit::TestAppContext, task: gpui_kit::Task<T>) -> T {
        use std::future::Future as _;
        use std::task::{Context, Poll, Waker};
        let mut task = std::pin::pin!(task);
        let mut waker_cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(value) = task.as_mut().poll(&mut waker_cx) {
                return value;
            }
            assert!(
                cx.executor().tick(),
                "open_window task did not finish before scheduler parked"
            );
        }
    }

    fn search_and_open_first_hit(
        cx: &mut gpui_kit::TestAppContext,
        window: gpui_kit::AnyWindowHandle,
        query: &str,
    ) {
        use gpui_kit::AppContext as _;
        use gpui_kit::test::TestWindowExt as _;

        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.press("secondary-k", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| {
            w.click("stage-search-input", cx);
            w.input(query, cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.click(("search-hit", 0usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        for _ in 0..4 {
            cx.update_window(window, |_, w, cx| w.render_frame(cx))
                .unwrap();
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn opening_fts_search_hit_scrolls_directly_to_matched_line_in_code(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::fmt::Write as _;

        let mut code_body = String::new();
        for i in 1..=120 {
            if i == 105 {
                code_body.push_str("fn phosphorus_marker() {}\n");
            } else {
                writeln!(code_body, "let line_{i} = {i};").unwrap();
            }
        }
        let (_dir, _store, window, view) = open_seeded_fts_window(cx, &[("engine.rs", &code_body)]);
        search_and_open_first_hit(cx, window, "phosphorus_marker");
        let scroll = cx.update(|cx| view.read(cx).stage_probe(cx).scroll());
        assert!(
            scroll > 200.0,
            "code jump-to-match should scroll past line 1, got {scroll}"
        );
    }

    #[gpui_kit::test]
    fn opening_fts_search_hit_scrolls_directly_to_matched_line_in_markdown(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::fmt::Write as _;

        let mut md_body = String::from("# Guide\n\n");
        for i in 1..=100 {
            if i == 90 {
                md_body.push_str("The rare albatross glides silently over the waves.\n\n");
            } else {
                writeln!(md_body, "Paragraph number {i} with filler prose.\n").unwrap();
            }
        }
        let (_dir, _store, window, view) = open_seeded_fts_window(cx, &[("manual.md", &md_body)]);
        search_and_open_first_hit(cx, window, "albatross");
        let scroll = cx.update(|cx| view.read(cx).stage_probe(cx).scroll());
        assert!(
            scroll > 200.0,
            "markdown jump-to-match should scroll past paragraph 1, got {scroll}"
        );
    }

    #[gpui_kit::test]
    fn folded_search_opens_the_actual_unicode_line(cx: &mut gpui_kit::TestAppContext) {
        let body = format!(
            "scafeteria\n\n{}İstanbul café\n\n",
            "ordinary paragraph\n\n".repeat(100)
        );
        let (_dir, _store, window, view) = open_seeded_fts_window(cx, &[("coffee.md", &body)]);
        search_and_open_first_hit(cx, window, "istanbul cafe");
        let scroll = cx.update(|cx| view.read(cx).stage_probe(cx).scroll());
        assert!(
            scroll > 200.0,
            "expected the matched paragraph, got {scroll}"
        );
    }

    #[gpui_kit::test]
    fn opening_timestamped_audio_search_hit_seeks_waveform_player_to_matched_moment(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};

        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let wav = root.join("long_ambient_stem.wav");
        // 5-second mono WAV at 16 kHz.
        let samples = vec![4_000i16; 5 * 16_000];
        crate::audio::decode::write_test_wav(&wav, 16_000, 1, &samples, Some(110.0), None).unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let root_clone = root.clone();
        let opening = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(1000.), px(600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        crate::AppView::with_session(
                            crate::Launch::Folders(vec![root_clone]),
                            crate::Session::default(),
                            window,
                            cx,
                        )
                    })
                },
            )
        });
        let (window, view) = finish_open(cx, opening).unwrap();
        cx.run_until_parked();

        // Simulate clicking a timestamped audio search hit matching @ 0:02.5 (2,500 ms).
        cx.update_window(window, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |s, cx| {
                s.open_search(cx);
                s.open_search_hit(&wav, None, Some(2_500), None, false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();

        let probe = cx.update(|cx| view.read(cx).stage_probe(cx));
        assert_eq!(probe.audio_duration_ms(), 5_000);
        assert!(
            probe.audio_position_ms() >= 2_500,
            "expected audio player positioned at >= 2500 ms, got {} ms",
            probe.audio_position_ms()
        );

        // Jumping to a later matched timestamp on the already-open audio file seeks immediately.
        cx.update_window(window, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |s, cx| {
                s.open_search_hit(&wav, None, Some(4_000), None, false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        let probe2 = cx.update(|cx| view.read(cx).stage_probe(cx));
        assert!(
            probe2.audio_position_ms() >= 4_000,
            "expected second timestamp jump to seek >= 4000 ms, got {} ms",
            probe2.audio_position_ms()
        );
    }

    #[gpui_kit::test]
    fn opening_timestamped_video_search_hit_seeks_video_player_to_matched_moment(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::test::TestWindowExt as _;
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use image::{Rgb, RgbImage};

        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let mkv = root.join("scene_reel.mkv");
        let frames = vec![
            (0_u64, RgbImage::from_pixel(160, 90, Rgb([220, 40, 40]))),
            (2_000_u64, RgbImage::from_pixel(160, 90, Rgb([40, 210, 50]))),
            (4_000_u64, RgbImage::from_pixel(160, 90, Rgb([40, 60, 230]))),
        ];
        crate::video::decode::write_test_mkv(&mkv, &frames, None).unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let root_clone = root.clone();
        let opening = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(1000.), px(600.)),
                    ))),
                    ..Default::default()
                },
                cx,
                move |window, cx| {
                    cx.new(|cx| {
                        crate::AppView::with_session(
                            crate::Launch::Folders(vec![root_clone]),
                            crate::Session::default(),
                            window,
                            cx,
                        )
                    })
                },
            )
        });
        let (window, view) = finish_open(cx, opening).unwrap();
        cx.run_until_parked();

        // Simulate opening a timestamped video search hit matched @ 0:02 (2,000 ms).
        cx.update_window(window, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |s, cx| {
                s.open_search(cx);
                s.open_search_hit(&mkv, None, Some(2_000), None, false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();

        let probe = cx.update(|cx| view.read(cx).stage_probe(cx));
        assert_eq!(probe.video_frames(), 3);
        assert_eq!(probe.video_duration_ms(), 6_000);
        assert_eq!(probe.video_position_ms(), 2_000);

        // Jumping to a later matched frame on the already-open video seeks immediately.
        cx.update_window(window, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |s, cx| {
                s.open_search_hit(&mkv, None, Some(4_000), None, false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        let probe2 = cx.update(|cx| view.read(cx).stage_probe(cx));
        assert_eq!(probe2.video_position_ms(), 4_000);
    }

    fn seed_heatmap_workspace(
        cx: &mut gpui_kit::TestAppContext,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        [std::path::PathBuf; 4],
        gpui_kit::AnyWindowHandle,
        gpui_kit::Entity<crate::AppView>,
    ) {
        use gpui_kit::{AppContext as _, Bounds, Point, WindowBounds, WindowOptions, px, size};
        use image::{Rgb, RgbImage};

        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        let store = tempfile::tempdir().unwrap();

        let wav = root.join("session_mix.wav");
        let mkv = root.join("demo_reel.mkv");
        let txt = root.join("architecture.rs");
        let plain = root.join("other.txt");

        let samples: Vec<i16> = (0..(16_000 * 6)).map(|i| ((i % 64) as i16) * 20).collect();
        crate::audio::decode::write_test_wav(&wav, 16_000, 1, &samples, None, None).unwrap();
        let frames = vec![
            (0_u64, RgbImage::from_pixel(160, 90, Rgb([220, 40, 40]))),
            (2_000_u64, RgbImage::from_pixel(160, 90, Rgb([40, 210, 50]))),
            (4_000_u64, RgbImage::from_pixel(160, 90, Rgb([40, 60, 230]))),
        ];
        crate::video::decode::write_test_mkv(&mkv, &frames, None).unwrap();
        let mut code_body = String::new();
        for i in 0..120 {
            use std::fmt::Write as _;
            writeln!(code_body, "fn step_{i}() {{ let value = {i}; }}").unwrap();
        }
        std::fs::write(&txt, code_body).unwrap();
        std::fs::write(&plain, "plain file\n").unwrap();

        let seg = |cos: f32| -> Vec<f32> {
            let mut v = vec![0.0_f32; crate::search::backend::WIDTH];
            v[0] = cos;
            v[1] = (1.0 - cos * cos).max(0.0).sqrt();
            v
        };
        let mut packed = Vec::new();
        packed.extend(seg(0.20));
        packed.extend(seg(0.95));
        packed.extend(seg(0.65));
        let media_spans = vec![
            crate::search::SegmentSpan {
                start_ms: 0,
                end_ms: 2_000,
            },
            crate::search::SegmentSpan {
                start_ms: 2_000,
                end_ms: 4_000,
            },
            crate::search::SegmentSpan {
                start_ms: 4_000,
                end_ms: 6_000,
            },
        ];
        crate::search::seed_vectors_for_test(
            store.path(),
            &root,
            &[
                (&wav, packed.clone(), media_spans.clone()),
                (&mkv, packed.clone(), media_spans),
                (&txt, packed, Vec::new()),
            ],
        )
        .unwrap();

        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::init(cx);
        });
        let session = crate::Session {
            search_dir: Some(store.path().to_owned()),
            ..crate::Session::default()
        };
        let opening = cx.update(|cx| {
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(1000.), px(640.)),
                    ))),
                    ..Default::default()
                },
                cx,
                |window, cx| {
                    cx.new(|cx| {
                        crate::AppView::with_session(
                            crate::Launch::Folders(vec![root]),
                            session,
                            window,
                            cx,
                        )
                    })
                },
            )
        });
        let (window, view) = finish_open(cx, opening).unwrap();
        cx.run_until_parked();
        (dir, store, [wav, mkv, txt, plain], window, view)
    }

    #[gpui_kit::test]
    fn semantic_sparklines_render_seek_and_clear_across_audio_video_and_text(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::AppContext as _;
        use gpui_kit::test::TestWindowExt as _;

        let (_dir, _store, [wav, mkv, txt, plain], window, view) = seed_heatmap_workspace(cx);
        let mut q = vec![0.0_f32; crate::search::backend::WIDTH];
        q[0] = 1.0;
        let qvec: std::sync::Arc<[f32]> = std::sync::Arc::from(q);

        // 1. Audio semantic sparkline renders and clicking span 2 seeks to 4,000 ms.
        cx.update_window(window, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |s, cx| {
                s.open_search_hit(&wav, None, Some(2_000), Some(qvec.clone()), false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            let strip = w.find("audio-semantic-heatmap");
            assert!(strip.visible());
            let span0 = w.find(("audio-heatmap-span", 0usize));
            assert!(
                (f32::from(span0.bounds().origin.x - strip.bounds().origin.x) - 14.0).abs() < 1.0,
                "audio heatmap strip must inset by WAVEFORM_PAD_X (14 px)"
            );
            w.click(("audio-heatmap-span", 2usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        let probe = cx.update(|cx| view.read(cx).stage_probe(cx));
        assert!(probe.audio_position_ms() >= 4_000);

        // 2. Video semantic sparkline renders and clicking span 2 seeks to 4,000 ms.
        cx.update_window(window, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |s, cx| {
                s.open_search_hit(&mkv, None, Some(2_000), Some(qvec.clone()), false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            let strip = w.find("video-semantic-heatmap");
            assert!(strip.visible());
            let span0 = w.find(("video-heatmap-span", 0usize));
            assert!(
                (f32::from(span0.bounds().origin.x - strip.bounds().origin.x) - 10.0).abs() < 1.0,
                "video heatmap strip must inset by TIMELINE_PAD_X (10 px)"
            );
            w.click(("video-heatmap-span", 2usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        let vprobe = cx.update(|cx| view.read(cx).stage_probe(cx));
        assert_eq!(vprobe.video_position_ms(), 4_000);

        // 3. Text semantic strip renders and clicking span 2 jumps into the document,
        // then unrelated navigation clears the heatmap.
        cx.update_window(window, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |s, cx| {
                s.open_search_hit(&txt, None, None, Some(qvec), false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("text-semantic-heatmap").visible());
            w.click(("text-heatmap-span", 2usize), cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, _, cx| {
            let state = view.read(cx).state().clone();
            state.update(cx, |s, cx| {
                s.open_search_hit(&plain, None, None, None, false, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("text-semantic-heatmap").is_none());
        })
        .unwrap();
    }
}
