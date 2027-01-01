use std::path::Path;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, Entity, SharedString, TestAppContext};
use viewer::keys::{GoBack, GoForward, OpenSearch, Present, ZoomIn, ZoomOut, ZoomReset};
use viewer::{AppView, Launch, draw_pdf_pages_with};

use crate::pdf_support::{locked_pdf, pdf_with, plain_pdf};
use crate::stage::{Shown, click_first_link, probe, shown};
use crate::{
    click, current, dispatch, folder, node, node_at, open_app, press, refresh, row, write,
};

const DRAW_THE_ENORMOUS_IMAGE: (&str, &str) = (
    "/Resources<</XObject<</I 3 0 R>>>>",
    "q 612 0 0 792 0 0 cm /I Do Q",
);

fn open(cx: &mut TestAppContext, dir: &Path, name: &str) -> (AnyWindowHandle, Entity<AppView>) {
    draw_pdf_pages_with(env!("CARGO_BIN_EXE_strikebrain-viewer").into());
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.to_owned()]));
    let file = node(cx, &view, name);
    click(cx, handle, row(file));
    settle(cx, handle);
    if name != "locked.pdf" {
        click(cx, handle, "stage-pdf");
    }
    (handle, view)
}

fn settle(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    for _ in 0..12 {
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .expect("draw a frame");
    }
}

fn label(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    id: impl Into<ElementId>,
) -> Option<String> {
    let id = id.into();
    cx.update_window(handle, |_, window, _| {
        window
            .try_find(id)
            .and_then(|found| found.label().map(str::to_owned))
    })
    .expect("read a label")
}

fn page_width(cx: &mut TestAppContext, handle: AnyWindowHandle, page: usize) -> f32 {
    cx.update_window(handle, |_, window, _| {
        window.find(("pdf-page", page)).bounds().size.width.as_f32()
    })
    .expect("measure a page")
}

fn link(page: usize, ix: usize) -> SharedString {
    format!("pdf-link-{page}-{ix}").into()
}

fn number(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Option<String> {
    settle(cx, handle);
    label(cx, handle, "stage-pdf-page")
}

#[gpui_kit::test]
fn a_pdf_shows_its_pages_and_the_number_of_the_one_on_screen(cx: &mut TestAppContext) {
    let dir = folder(&[]);
    write(dir.path(), "paper.pdf", plain_pdf(9));
    let (handle, view) = open(cx, dir.path(), "paper.pdf");

    assert_eq!(shown(cx, handle), Some(Shown::Pdf("paper.pdf".into())));
    assert_eq!(number(cx, handle).as_deref(), Some("Page 1 of 9"));
    assert_eq!(
        label(cx, handle, ("pdf-page", 0_usize)).as_deref(),
        Some("Page 1")
    );
    let held = probe(cx, &view).pdf_tiles();
    assert!((2..=6).contains(&held), "{held} pieces of 9 pages");

    press(cx, handle, "pagedown");
    press(cx, handle, "pagedown");
    assert_eq!(number(cx, handle).as_deref(), Some("Page 2 of 9"));
    press(cx, handle, "end");
    assert_eq!(number(cx, handle).as_deref(), Some("Page 9 of 9"));
    assert!(probe(cx, &view).scroll() > 5_000.);
    press(cx, handle, "home");
    assert_eq!(number(cx, handle).as_deref(), Some("Page 1 of 9"));
    assert!(probe(cx, &view).scroll().abs() < 0.5);
}

#[gpui_kit::test]
fn pages_zoom_by_key_and_button_and_fit_again(cx: &mut TestAppContext) {
    let dir = folder(&[]);
    write(dir.path(), "paper.pdf", plain_pdf(3));
    let (handle, view) = open(cx, dir.path(), "paper.pdf");
    let fitted = page_width(cx, handle, 0);

    dispatch(cx, handle, ZoomIn);
    settle(cx, handle);
    let larger = page_width(cx, handle, 0);
    assert!(
        (larger / fitted - 1.25).abs() < 0.01,
        "{fitted} to {larger}"
    );
    dispatch(cx, handle, ZoomOut);
    settle(cx, handle);
    assert!((page_width(cx, handle, 0) - fitted).abs() < 1.);

    click(cx, handle, "zoom-actual");
    settle(cx, handle);
    assert!((page_width(cx, handle, 0) - 816.).abs() < 0.6);
    dispatch(cx, handle, ZoomReset);
    settle(cx, handle);
    assert!((page_width(cx, handle, 0) - fitted).abs() < 0.6);

    press(cx, handle, "end");
    click(cx, handle, "zoom-actual");
    click(cx, handle, "zoom-in");
    settle(cx, handle);
    assert!((page_width(cx, handle, 2) - 1020.).abs() < 1.);
    assert_eq!(number(cx, handle).as_deref(), Some("Page 3 of 3"));
    assert!(probe(cx, &view).pdf_tiles() > 0);
}

#[gpui_kit::test]
fn a_pdf_left_for_its_folder_still_draws_on_return(cx: &mut TestAppContext) {
    let dir = folder(&[]);
    write(dir.path(), "paper.pdf", plain_pdf(9));
    let (handle, view) = open(cx, dir.path(), "paper.pdf");
    let (root, paper) = (node_at(cx, &view, dir.path()), node(cx, &view, "paper.pdf"));
    click(cx, handle, row(root));
    settle(cx, handle);
    assert_eq!(label(cx, handle, "stage-pdf"), None);

    click(cx, handle, row(paper));
    click(cx, handle, "stage-pdf");
    press(cx, handle, "end");
    assert_eq!(number(cx, handle).as_deref(), Some("Page 9 of 9"));
    let last = ("pdf-page-unreadable", 8_usize);
    assert_eq!(label(cx, handle, last), None);
}

#[gpui_kit::test]
fn links_go_to_a_page_or_a_web_address_and_nothing_else(cx: &mut TestAppContext) {
    let annotation = |top: u32, action: &str| {
        format!(
            "<</Type/Annot/Subtype/Link/Rect[72 {} 300 {top}]{action}>>",
            top - 20
        )
    };
    let links = [
        annotation(700, "/Dest[8 0 R/XYZ 0 792 0]"),
        annotation(660, "/A<</S/URI/URI(https://example.com/a)>>"),
        annotation(620, "/A<</S/Launch/F(calc.exe)>>"),
        annotation(580, "/A<</S/JavaScript/JS(app.alert\\(1\\))>>"),
        annotation(540, "/A<</S/URI/URI(javascript:alert)>>"),
        annotation(500, "/A<</S/GoToR/F(other.pdf)/D[0/Fit]>>"),
    ]
    .concat();
    let dir = folder(&[]);
    let paper = pdf_with("", 4, |ix| {
        let keys = if ix == 0 {
            format!("/Annots[{links}]")
        } else {
            String::new()
        };
        (keys, String::new())
    });
    write(dir.path(), "paper.pdf", paper);
    let (handle, view) = open(cx, dir.path(), "paper.pdf");

    assert_eq!(label(cx, handle, link(0, 0)).as_deref(), Some("Page 3"));
    assert_eq!(
        label(cx, handle, link(0, 1)).as_deref(),
        Some("https://example.com/a")
    );
    assert_eq!(
        label(cx, handle, link(0, 2)).as_deref(),
        Some("javascript:alert")
    );
    assert_eq!(label(cx, handle, link(0, 3)), None);

    click(cx, handle, link(0, 2));
    settle(cx, handle);
    assert_eq!(cx.opened_url(), None);
    let paper = node(cx, &view, "paper.pdf");
    assert_eq!(current(cx, &view), Some(paper));
    click(cx, handle, link(0, 1));
    assert_eq!(cx.opened_url().as_deref(), Some("https://example.com/a"));
}

#[gpui_kit::test]
fn a_link_to_a_page_joins_the_history_and_back_returns_to_the_place_left(cx: &mut TestAppContext) {
    let dir = folder(&[("notes.md", "[The last page](paper.pdf#page=8)")]);
    let paper = pdf_with("", 9, |ix| {
        let strip = if ix == 8 {
            "0 0 612 92"
        } else {
            "0 700 612 792"
        };
        let link = format!("/Annots[<</Subtype/Link/Rect[{strip}]/Dest[14 0 R/FitH 396]>>]");
        (link, String::new())
    });
    write(dir.path(), "paper.pdf", paper);
    let (handle, view) = open(cx, dir.path(), "paper.pdf");
    let start = number(cx, handle);
    let scroll = |cx: &mut TestAppContext| probe(cx, &view).scroll();
    press(cx, handle, "down");
    settle(cx, handle);
    let before = scroll(cx);
    assert!(before > 0.);

    click(cx, handle, link(0, 0));
    let after_link = number(cx, handle);
    assert_ne!(after_link, start);
    let linked = scroll(cx);
    dispatch(cx, handle, GoBack);
    settle(cx, handle);
    let now = scroll(cx);
    assert!((now - before).abs() < 1., "{before} {linked} {now}");
    dispatch(cx, handle, GoForward);
    settle(cx, handle);
    assert!((scroll(cx) - linked).abs() < 1.);

    press(cx, handle, "end");
    settle(cx, handle);
    click(cx, handle, link(8, 0));
    settle(cx, handle);
    assert!((scroll(cx) - linked).abs() < 1.);

    let notes = node(cx, &view, "notes.md");
    click(cx, handle, row(notes));
    click_first_link(cx, handle);
    assert_eq!(number(cx, handle).as_deref(), Some("Page 8 of 9"));
}

#[gpui_kit::test]
fn a_locked_or_damaged_pdf_says_so(cx: &mut TestAppContext) {
    let dir = folder(&[("damaged.pdf", "%PDF-1.7\nnothing else"), ("empty.pdf", "")]);
    write(dir.path(), "locked.pdf", locked_pdf());
    let (handle, view) = open(cx, dir.path(), "locked.pdf");
    for (name, why) in [
        ("locked.pdf", "Password-protected"),
        ("damaged.pdf", "Damaged"),
        ("empty.pdf", "Damaged"),
    ] {
        let file = node(cx, &view, name);
        click(cx, handle, row(file));
        assert_eq!(shown(cx, handle), Some(Shown::Unsupported(name.into())));
        assert_eq!(label(cx, handle, "stage-why").as_deref(), Some(why));
        assert_eq!(label(cx, handle, "stage-pdf-page"), None);
    }
}

#[gpui_kit::test]
fn a_page_past_the_limits_stops_alone_and_the_others_still_draw(cx: &mut TestAppContext) {
    let dir = folder(&[]);
    let paper = pdf_with("", 3, |ix| {
        if ix == 1 {
            let (keys, content) = DRAW_THE_ENORMOUS_IMAGE;
            (keys.to_owned(), content.to_owned())
        } else {
            (String::new(), "0 0 612 792 re f".to_owned())
        }
    });
    write(dir.path(), "paper.pdf", paper);
    let (handle, view) = open(cx, dir.path(), "paper.pdf");
    assert_eq!(label(cx, handle, ("pdf-page-unreadable", 0_usize)), None);
    press(cx, handle, "pagedown");
    settle(cx, handle);
    assert_eq!(
        label(cx, handle, ("pdf-page-unreadable", 1_usize)).as_deref(),
        Some("Couldn't draw this page")
    );
    press(cx, handle, "end");
    assert_eq!(number(cx, handle).as_deref(), Some("Page 3 of 3"));
    assert_eq!(label(cx, handle, ("pdf-page-unreadable", 2_usize)), None);
    assert!(probe(cx, &view).pdf_tiles() >= 2);
}

#[gpui_kit::test]
fn a_page_that_stops_drawing_says_so_over_what_was_drawn_before(cx: &mut TestAppContext) {
    let dir = folder(&[]);
    write(dir.path(), "paper.pdf", plain_pdf(1));
    let (handle, view) = open(cx, dir.path(), "paper.pdf");
    let notice = ("pdf-page-unreadable", 0_usize);
    let drawn = probe(cx, &view).pdf_tiles();
    assert!(drawn > 0);

    dispatch(cx, handle, OpenSearch);
    press(cx, handle, "escape");
    settle(cx, handle);
    assert_eq!(probe(cx, &view).pdf_tiles(), drawn);
    write(dir.path(), "paper.pdf", plain_pdf(2));
    dispatch(cx, handle, ZoomIn);
    settle(cx, handle);
    assert_eq!(probe(cx, &view).pdf_tiles(), drawn);
    assert_eq!(
        label(cx, handle, notice).as_deref(),
        Some("Couldn't draw this page")
    );

    dispatch(cx, handle, ZoomReset);
    settle(cx, handle);
    assert_eq!(label(cx, handle, notice), None);
}

#[gpui_kit::test]
fn a_page_that_failed_is_tried_again_when_asked_and_not_on_every_layout(cx: &mut TestAppContext) {
    let dir = folder(&[("notes.md", "# Notes")]);
    let paper = dir.path().join("paper.pdf");
    let aside = dir.path().join("aside.pdf");
    write(dir.path(), "paper.pdf", plain_pdf(1));
    let (handle, view) = open(cx, dir.path(), "paper.pdf");
    let failed = |cx: &mut TestAppContext| {
        settle(cx, handle);
        label(cx, handle, ("pdf-page-unreadable", 0_usize)).is_some()
    };
    let fail = |cx: &mut TestAppContext| {
        dispatch(cx, handle, OpenSearch);
        press(cx, handle, "escape");
        settle(cx, handle);
        std::fs::rename(&paper, &aside).unwrap();
        dispatch(cx, handle, ZoomIn);
        assert!(failed(cx));
        std::fs::rename(&aside, &paper).unwrap();
    };
    fail(cx);
    crate::drag_divider(cx, handle, 380.);
    assert!(failed(cx), "a layout alone asks for nothing");
    dispatch(cx, handle, ZoomIn);
    assert!(!failed(cx), "zooming");
    fail(cx);
    dispatch(cx, handle, Present);
    assert!(!failed(cx), "presenting");
    press(cx, handle, "escape");
    fail(cx);
    refresh(cx, &view);
    assert!(!failed(cx), "refreshing");
}

#[gpui_kit::test]
fn links_past_the_memory_kept_for_them_come_back_with_their_page(cx: &mut TestAppContext) {
    let address = format!("https://example.com/{}", "a".repeat(2_000));
    let target = format!("/Subtype/Link/A<</S/URI/URI({address})>>");
    let links = format!("<<{target}/Rect[0 700 612 792]>>").repeat(250);
    let paper = pdf_with("", 12, |_| (format!("/Annots[{links}]"), String::new()));
    let dir = folder(&[]);
    write(dir.path(), "paper.pdf", paper);
    let (handle, view) = open(cx, dir.path(), "paper.pdf");
    let kept = |cx: &mut TestAppContext| probe(cx, &view).pdf_link_bytes();
    assert!(kept(cx) > 0);
    for _ in 0..12 {
        press(cx, handle, "pagedown");
    }
    settle(cx, handle);
    assert!(kept(cx) <= 4 * 1024 * 1024, "{}", kept(cx));
    press(cx, handle, "home");
    settle(cx, handle);
    assert_eq!(
        label(cx, handle, link(0, 0)).map(|label| label.len()),
        Some(200)
    );
}

#[gpui_kit::test]
fn a_presented_page_fills_the_window_and_arrows_turn_it(cx: &mut TestAppContext) {
    let dir = folder(&[]);
    write(dir.path(), "slides.pdf", plain_pdf(4));
    let (handle, _view) = open(cx, dir.path(), "slides.pdf");
    press(cx, handle, "pagedown");
    press(cx, handle, "pagedown");
    assert_eq!(number(cx, handle).as_deref(), Some("Page 2 of 4"));

    dispatch(cx, handle, Present);
    settle(cx, handle);
    assert_eq!(label(cx, handle, "stage-pdf-page"), None);
    let page = |cx: &mut TestAppContext, ix: usize| {
        cx.update_window(handle, |_, window, _| {
            let page = window.try_find(("pdf-page", ix))?.bounds();
            Some((page, window.viewport_size()))
        })
        .expect("find a page")
    };
    let (bounds, window) = page(cx, 1).expect("the second page is presented");
    assert!((bounds.size.height - window.height).abs().as_f32() < 1.);
    assert!(bounds.origin.y.abs().as_f32() < 1.);

    press(cx, handle, "down");
    settle(cx, handle);
    let (bounds, _) = page(cx, 2).expect("the third page is presented");
    assert!(bounds.origin.y.abs().as_f32() < 1.);

    press(cx, handle, "escape");
    assert_eq!(number(cx, handle).as_deref(), Some("Page 3 of 4"));
}

#[gpui_kit::test]
fn a_pdf_keeps_its_place_when_it_changes_and_after_another_file(cx: &mut TestAppContext) {
    let dir = folder(&[]);
    write(dir.path(), "a.pdf", plain_pdf(9));
    write(dir.path(), "b.pdf", plain_pdf(2));
    let (handle, view) = open(cx, dir.path(), "a.pdf");
    for _ in 0..5 {
        press(cx, handle, "pagedown");
    }
    let before = number(cx, handle).expect("a page number");
    let scrolled = probe(cx, &view).scroll();
    assert_ne!(before, "Page 1 of 9");

    write(dir.path(), "a.pdf", plain_pdf(12));
    refresh(cx, &view);
    let after = number(cx, handle).expect("a page number");
    assert_eq!(after, before.replace("of 9", "of 12"));
    assert!((probe(cx, &view).scroll() - scrolled).abs() < 1.);

    let other = node(cx, &view, "b.pdf");
    click(cx, handle, row(other));
    assert_eq!(number(cx, handle).as_deref(), Some("Page 1 of 2"));
    assert!(probe(cx, &view).scroll().abs() < 0.5);

    let first = node(cx, &view, "a.pdf");
    click(cx, handle, row(first));
    assert_eq!(number(cx, handle), Some(after));
    assert!((probe(cx, &view).scroll() - scrolled).abs() < 1.);
}

#[gpui_kit::test]
fn a_tile_shows_the_first_page(cx: &mut TestAppContext) {
    let dir = folder(&[("damaged.pdf", "%PDF-1.7\n")]);
    write(dir.path(), "paper.pdf", plain_pdf(2));
    draw_pdf_pages_with(env!("CARGO_BIN_EXE_strikebrain-viewer").into());
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let root = node_at(cx, &view, dir.path());
    click(cx, handle, row(root));
    settle(cx, handle);
    let gallery = cx.update(|cx| view.read(cx).gallery_probe(cx));
    assert!(gallery.largest().is_some(), "{gallery:?}");
}
