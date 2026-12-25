//! The stage, against real files: which viewer each file gets, moving
//! through the gallery, the position, keys, loading and caches.

use std::fmt::Write as _;
use std::io::Cursor;
use std::path::Path;

use explorer::HeldNode;
use gpui_kit::test::ElementSnapshot;
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, InputEvent as _, Pixels, Role,
    ScrollDelta, ScrollEvent, TestAppContext, Window, point, px,
};
use viewer::keys::{Refresh, SelectAllFiles};
use viewer::{AppState, AppView, Launch, StageProbe, StageView};

use crate::{click, current, dispatch, focus, is_focused, node, open_app, press, read, row, write};

/// What the stage shows: the kind of view and the file's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Shown {
    Image(String),
    Markdown(String),
    Code(String),
    Table(String),
    Pdf(String),
    Unsupported(String),
}

/// What the stage shows once every task has run, or `None` when blank.
pub(crate) fn shown(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Option<Shown> {
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let label = |id: &'static str| {
            window
                .try_find(id)
                .map(|view| view.label().expect("each view names its file").to_owned())
        };
        // An image that cannot be decoded shows as unsupported inside the
        // image's place, so unsupported is asked first.
        label("stage-unsupported")
            .map(Shown::Unsupported)
            .or_else(|| label("stage-image").map(Shown::Image))
            .or_else(|| label("stage-markdown").map(Shown::Markdown))
            .or_else(|| label("table").map(Shown::Table))
            .or_else(|| label("stage-pdf").map(Shown::Pdf))
            .or_else(|| {
                window.try_find("stage-code")?;
                let editor = code_view(window);
                Some(Shown::Code(editor.label()?.to_owned()))
            })
    })
    .expect("read the stage")
}

/// The code view's editor: the only multi-line text input in the window.
pub(crate) fn code_view(window: &Window) -> ElementSnapshot {
    let mut editors = window.find_all_by_role(Role::MultilineTextInput);
    assert_eq!(editors.len(), 1, "one code view");
    editors.remove(0)
}

/// The position under the file, if it shows.
pub(crate) fn position(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Option<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find("stage-position")
            .map(|label| label.label().expect("the position is labelled").to_owned())
    })
    .expect("read the position")
}

pub(crate) fn probe(cx: &mut TestAppContext, view: &Entity<AppView>) -> StageProbe {
    cx.update(|cx| view.read(cx).stage_probe(cx))
}

/// A PNG of `width` x `height` pixels: a gradient.
pub(crate) fn png(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_fn(width, height, |x, y| {
        image::Rgba([shade(x, width), shade(y, height), 160, 255])
    });
    encode(
        &image::DynamicImage::ImageRgba8(image),
        image::ImageFormat::Png,
    )
}

/// A JPEG of `width` x `height` pixels: a gradient.
pub(crate) fn jpeg(width: u32, height: u32) -> Vec<u8> {
    let image = image::RgbImage::from_fn(width, height, |x, y| {
        image::Rgb([shade(x, width), shade(y, height), 90])
    });
    encode(
        &image::DynamicImage::ImageRgb8(image),
        image::ImageFormat::Jpeg,
    )
}

/// A JPEG of `width` x `height` whose EXIF orientation says to turn it a
/// quarter clockwise (6).
pub(crate) fn turned_jpeg(width: u32, height: u32) -> Vec<u8> {
    let plain = jpeg(width, height);
    // APP1: "Exif", a big-endian TIFF header, one entry: Orientation
    // (0x0112), a SHORT, one of it, 6; then no next IFD.
    let exif: &[u8] = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
    let len = u16::try_from(exif.len() + 2)
        .expect("a short segment")
        .to_be_bytes();
    let mut bytes = plain[..2].to_vec();
    bytes.extend([0xFF, 0xE1]);
    bytes.extend(len);
    bytes.extend(exif);
    bytes.extend(&plain[2..]);
    bytes
}

/// A channel from 0 to 255 across `of` pixels.
fn shade(at: u32, of: u32) -> u8 {
    u8::try_from(at * 255 / of.max(1)).expect("at < of, so at most 255")
}

/// A two-frame animated GIF, 16 x 16.
fn gif() -> Vec<u8> {
    let frames = [[200, 60, 60, 255], [60, 60, 200, 255]]
        .map(|pixel| image::Frame::new(image::RgbaImage::from_pixel(16, 16, image::Rgba(pixel))));
    let mut bytes = Vec::new();
    image::codecs::gif::GifEncoder::new(&mut bytes)
        .encode_frames(frames)
        .expect("encode the GIF");
    bytes
}

fn encode(image: &image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
    let mut bytes = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut bytes), format)
        .expect("encode the image");
    bytes
}

/// A folder of one file of each kind the stage tells apart. Display order:
/// big.txt, code.rs, data.bin, latin1.txt, long.md, moving.gif, notes.md,
/// photo.jpg, photo.png.
fn mixed(dir: &Path) {
    write(dir, "photo.png", png(64, 48));
    write(dir, "photo.jpg", jpeg(40, 30));
    write(dir, "moving.gif", gif());
    write(dir, "notes.md", "# Notes\n\n- one\n- two\n");
    write(dir, "code.rs", "fn main() {\n    println!(\"hi\");\n}\n");
    write(dir, "data.bin", b"\x00\x01\x02");
    write(dir, "latin1.txt", b"na\xefve\n");
    // Past the Markdown view's limit: its source, in the code view.
    write(dir, "long.md", "# Long\n\n".repeat(40_000));
    // Sparse: past the 10 MB limit without writing it.
    write(dir, "big.txt", "text head\n");
    std::fs::File::options()
        .write(true)
        .open(dir.join("big.txt"))
        .and_then(|file| file.set_len(10 * 1024 * 1024 + 1))
        .expect("grow big.txt");
}

/// Opens `dir`, checks every file and moves keyboard focus to the stage,
/// in the file view on the first file. With two or more files checked the
/// stage shows the gallery first (milestone 7): Enter opens its first tile.
pub(crate) fn open_checked(
    cx: &mut TestAppContext,
    dir: &Path,
) -> (AnyWindowHandle, Entity<AppView>) {
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.to_owned()]));
    dispatch(cx, handle, SelectAllFiles);
    press(cx, handle, "tab");
    assert!(is_focused(cx, handle, "stage"));
    if read(cx, &view, AppState::shows_gallery) {
        press(cx, handle, "enter");
    }
    (handle, view)
}

pub(crate) fn show(cx: &mut TestAppContext, handle: AnyWindowHandle, id: HeldNode) {
    cx.update_window(handle, |_, window, cx| window.click(row(id), cx))
        .expect("click the row");
}

/// `count` numbered lines: `before`, the number, `after`.
pub(crate) fn numbered(count: usize, before: &str, after: &str) -> String {
    let mut text = String::new();
    for line in 0..count {
        write!(text, "{before}{line}{after}").expect("a String takes any text");
    }
    text
}

#[gpui_kit::test]
fn each_file_gets_its_viewer(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    mixed(dir.path());
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));

    let expect = [
        ("photo.png", Shown::Image("photo.png".into())),
        ("photo.jpg", Shown::Image("photo.jpg".into())),
        ("moving.gif", Shown::Image("moving.gif".into())),
        ("notes.md", Shown::Markdown("notes.md".into())),
        ("long.md", Shown::Code("long.md".into())),
        ("code.rs", Shown::Code("code.rs".into())),
        ("latin1.txt", Shown::Code("latin1.txt".into())),
        ("data.bin", Shown::Unsupported("data.bin".into())),
        ("big.txt", Shown::Unsupported("big.txt".into())),
    ];
    for (path, kind) in expect {
        let id = node(cx, &view, path);
        show(cx, handle, id);
        assert_eq!(shown(cx, handle), Some(kind), "{path}");
    }
}

#[gpui_kit::test]
fn prose_wraps_with_no_line_numbers_and_code_does_not(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.rs", "fn main() {}\n");
    write(dir.path(), "b.txt", "Some prose.\n");
    write(dir.path(), "c.rs", "fn other() {}\n");
    let (handle, view) = open_checked(cx, dir.path());
    for (name, wraps) in [("a.rs", false), ("b.txt", true), ("c.rs", false)] {
        assert_eq!(shown(cx, handle), Some(Shown::Code(name.into())));
        assert_eq!(probe(cx, &view).wraps(), wraps, "{name}");
        press(cx, handle, "right");
    }
}

#[gpui_kit::test]
fn the_code_view_holds_the_text_and_decodes_invalid_utf8_lossily(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    mixed(dir.path());
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));

    for (path, text) in [
        ("code.rs", "fn main() {\n    println!(\"hi\");\n}\n"),
        ("latin1.txt", "na\u{fffd}ve\n"),
    ] {
        let id = node(cx, &view, path);
        show(cx, handle, id);
        assert_eq!(shown(cx, handle), Some(Shown::Code(path.into())));
        cx.update_window(handle, |_, window, _| {
            assert_eq!(code_view(window).value(), Some(text), "{path}");
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn an_unsupported_file_shows_its_name_and_size(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    mixed(dir.path());
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));

    for (path, size) in [("data.bin", "3 B"), ("big.txt", "10.0 MB")] {
        let id = node(cx, &view, path);
        show(cx, handle, id);
        assert_eq!(shown(cx, handle), Some(Shown::Unsupported(path.into())));
        cx.update_window(handle, |_, window, _| {
            assert_eq!(window.find("stage-file").label(), Some(path));
            assert_eq!(window.find("stage-size").label(), Some(size), "{path}");
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn an_image_that_cannot_be_decoded_is_unsupported(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "broken.png", "not a png at all");
    write(dir.path(), "fine.png", png(8, 8));
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));

    let broken = node(cx, &view, "broken.png");
    show(cx, handle, broken);
    assert_eq!(
        shown(cx, handle),
        Some(Shown::Unsupported("broken.png".into()))
    );
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find("stage-size").label(), Some("16 B"));
    })
    .unwrap();

    let fine = node(cx, &view, "fine.png");
    show(cx, handle, fine);
    assert_eq!(shown(cx, handle), Some(Shown::Image("fine.png".into())));
}

#[gpui_kit::test]
fn a_photo_from_a_phone_shows_upright_with_its_size(cx: &mut TestAppContext) {
    let pictures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture-pictures");
    let (handle, view) = open_app(cx, Launch::Folders(vec![pictures]));
    for (name, details) in [
        ("turned.heic", "48 × 64 · HEIC · 846 B"),
        ("clear.avif", "64 × 48 · AVIF · 516 B"),
    ] {
        let photo = node(cx, &view, name);
        show(cx, handle, photo);
        assert_eq!(shown(cx, handle), Some(Shown::Image(name.into())));
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("image-meta").label(), Some(details));
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn a_camera_raw_file_shows_its_preview_or_its_name_and_size(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let jpeg = jpeg(40, 30);
    let mut raw = b"FUJIFILMCCD-RAW 0201".to_vec();
    raw.resize(84, 0);
    raw.extend(92_u32.to_be_bytes());
    raw.extend(u32::try_from(jpeg.len()).unwrap().to_be_bytes());
    write(dir.path(), "empty.raf", &raw);
    raw.extend(jpeg);
    write(dir.path(), "shot.raf", &raw);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));

    let shot = node(cx, &view, "shot.raf");
    show(cx, handle, shot);
    assert_eq!(shown(cx, handle), Some(Shown::Image("shot.raf".into())));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let details = window
            .find("image-meta")
            .label()
            .unwrap_or_default()
            .to_owned();
        assert!(details.starts_with("40 × 30 · RAF preview · "), "{details}");
    })
    .unwrap();

    let empty = node(cx, &view, "empty.raf");
    show(cx, handle, empty);
    assert_eq!(
        shown(cx, handle),
        Some(Shown::Unsupported("empty.raf".into()))
    );
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find("stage-size").label(), Some("92 B"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_picture_that_would_read_another_file_or_fill_memory_is_unsupported(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "red.png", png(8, 8));
    let target = dir.path().join("red.png");
    let svg = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><image href="{}"/></svg>"#,
        target.display()
    );
    write(dir.path(), "link.svg", svg);
    // Small frames on a canvas of 16,400 by 16,400.
    let mut moving = gif();
    moving[6..10].copy_from_slice(&[0x10, 0x40, 0x10, 0x40]);
    write(dir.path(), "moving.gif", moving);
    // One bit a pixel, 16,400 by 16,400.
    let mut still = b"BM\0\0\0\0\0\0\0\0\x3e\0\0\0\x28\0\0\0".to_vec();
    still.extend([0x10, 0x40, 0, 0, 0x10, 0x40, 0, 0, 1, 0, 1]);
    still.resize(62 + 2_052 * 16_400, 0);
    write(dir.path(), "still.bmp", still);

    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    for name in ["link.svg", "moving.gif", "still.bmp"] {
        let id = node(cx, &view, name);
        show(cx, handle, id);
        assert_eq!(shown(cx, handle), Some(Shown::Unsupported(name.into())));
    }
}

#[gpui_kit::test]
fn checking_a_file_shows_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    mixed(dir.path());
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    assert_eq!(shown(cx, handle), None);

    let notes = node(cx, &view, "notes.md");
    cx.update_window(handle, |_, window, cx| {
        window.within(row(notes)).click("check", cx);
    })
    .unwrap();
    assert_eq!(shown(cx, handle), Some(Shown::Markdown("notes.md".into())));
}

#[gpui_kit::test]
fn left_and_right_walk_the_gallery_in_display_order_and_stop_at_the_ends(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "b/inner.rs", "inner");
    write(dir.path(), "a.md", "# a");
    write(dir.path(), "c.png", png(4, 4));
    let (handle, _) = open_checked(cx, dir.path());

    // Folders first: b/inner.rs, a.md, c.png.
    let walk = [
        Shown::Code("inner.rs".into()),
        Shown::Markdown("a.md".into()),
        Shown::Image("c.png".into()),
    ];
    assert_eq!(shown(cx, handle).as_ref(), Some(&walk[0]));
    assert_eq!(position(cx, handle).as_deref(), Some("1 / 3"));
    for (ix, expected) in walk.iter().enumerate().skip(1) {
        press(cx, handle, "right");
        assert_eq!(shown(cx, handle).as_ref(), Some(expected));
        assert_eq!(position(cx, handle), Some(format!("{} / 3", ix + 1)));
    }
    // The last file: → stays.
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle).as_ref(), Some(&walk[2]));
    assert_eq!(position(cx, handle).as_deref(), Some("3 / 3"));

    for expected in walk.iter().rev().skip(1) {
        press(cx, handle, "left");
        assert_eq!(shown(cx, handle).as_ref(), Some(expected));
    }
    // The first file: ← stays.
    press(cx, handle, "left");
    assert_eq!(shown(cx, handle).as_ref(), Some(&walk[0]));
    assert_eq!(position(cx, handle).as_deref(), Some("1 / 3"));
}

#[gpui_kit::test]
fn a_file_outside_the_gallery_peeks_to_its_neighbours_without_a_position(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.rs", "b.rs", "c.rs", "d.rs"] {
        write(dir.path(), name, name);
    }
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let [a, b, c, d] = ["a.rs", "b.rs", "c.rs", "d.rs"].map(|path| node(cx, &view, path));
    cx.update_window(handle, |_, window, cx| {
        window.within(row(a)).click("check", cx);
        window.within(row(d)).click("check", cx);
    })
    .unwrap();

    // b is not checked: it shows, with no position.
    show(cx, handle, b);
    assert_eq!(shown(cx, handle), Some(Shown::Code("b.rs".into())));
    assert_eq!(position(cx, handle), None);

    // → goes to the first checked file after it, ← to the last before.
    press(cx, handle, "tab");
    press(cx, handle, "right");
    assert_eq!(current(cx, &view), Some(d));
    assert_eq!(position(cx, handle).as_deref(), Some("2 / 2"));
    show(cx, handle, c);
    press(cx, handle, "tab");
    press(cx, handle, "left");
    assert_eq!(current(cx, &view), Some(a));
    assert_eq!(position(cx, handle).as_deref(), Some("1 / 2"));
}

#[gpui_kit::test]
fn a_blank_stage_draws_nothing_and_the_keys_do_nothing(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.rs", "a");
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    press(cx, handle, "tab");
    for key in ["right", "left", "down", "end", "space", "enter"] {
        press(cx, handle, key);
    }
    assert_eq!(shown(cx, handle), None);
    assert_eq!(position(cx, handle), None);
    assert_eq!(current(cx, &view), None);
    assert!(!read(cx, &view, AppState::is_presenting));
    assert!(is_focused(cx, handle, "stage"));
}

#[gpui_kit::test]
fn the_vertical_keys_scroll_the_text(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let code = numbered(400, "let line_", " = 0;\n");
    let markdown = numbered(200, "Paragraph ", ", long enough to read.\n\n");
    write(dir.path(), "a.rs", &code);
    write(dir.path(), "b.md", &markdown);
    let (handle, view) = open_checked(cx, dir.path());

    for name in ["a.rs", "b.md"] {
        let scroll = |cx: &mut TestAppContext| probe(cx, &view).scroll();
        assert_eq!(scroll(cx), 0., "{name} starts at the top");
        press(cx, handle, "down");
        assert_eq!(scroll(cx), 40., "{name}: one step");
        press(cx, handle, "down");
        press(cx, handle, "up");
        assert_eq!(scroll(cx), 40., "{name}: back one step");
        press(cx, handle, "pagedown");
        let page = scroll(cx);
        assert!(page > 300., "{name}: a page from 40 px reaches {page}");
        press(cx, handle, "end");
        let end = scroll(cx);
        assert!(end > page, "{name}: the end, {end}, is past a page");
        press(cx, handle, "down");
        assert_eq!(scroll(cx), end, "{name}: nothing past the end");
        press(cx, handle, "pageup");
        assert!(scroll(cx) < end);
        press(cx, handle, "home");
        assert_eq!(scroll(cx), 0., "{name}: home");
        press(cx, handle, "right");
    }
}

#[gpui_kit::test]
fn the_stage_keys_work_while_the_code_view_holds_focus(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let code = numbered(200, "line ", "\n");
    write(dir.path(), "a.rs", &code);
    write(dir.path(), "b.rs", "b");
    let (handle, view) = open_checked(cx, dir.path());
    let (a, b) = (node(cx, &view, "a.rs"), node(cx, &view, "b.rs"));

    // A click in the code view gives it focus, for selecting and copying.
    let editor_focused = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            code_view(window).focused() == Some(true)
        })
        .unwrap()
    };
    assert!(!editor_focused(cx));
    click(cx, handle, "stage-code");
    assert!(editor_focused(cx));
    assert!(is_focused(cx, handle, "stage"));

    press(cx, handle, "down");
    assert_eq!(probe(cx, &view).scroll(), 40.);
    press(cx, handle, "right");
    assert_eq!(current(cx, &view), Some(b));
    assert_eq!(shown(cx, handle), Some(Shown::Code("b.rs".into())));
    // The view it had focus in went away with the file; the stage keeps
    // the keys.
    press(cx, handle, "left");
    assert_eq!(current(cx, &view), Some(a));

    // Esc from the code view: with two files checked, back to the gallery
    // with the stage holding focus (milestone 7); Esc there goes to the
    // explorer.
    click(cx, handle, "stage-code");
    press(cx, handle, "escape");
    assert!(read(cx, &view, AppState::shows_gallery));
    assert!(is_focused(cx, handle, "stage"));
    press(cx, handle, "escape");
    assert!(is_focused(cx, handle, "tree"));
}

#[gpui_kit::test]
fn escape_and_tab_leave_the_stage(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", png(4, 4));
    let (handle, _) = open_checked(cx, dir.path());
    press(cx, handle, "escape");
    assert!(is_focused(cx, handle, "tree"));
    press(cx, handle, "tab");
    assert!(is_focused(cx, handle, "stage"));
    press(cx, handle, "tab");
    assert!(is_focused(cx, handle, "filter"));
}

#[gpui_kit::test]
fn quick_presses_show_only_the_last_file(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let names: Vec<String> = (0..8).map(|ix| format!("f{ix}.rs")).collect();
    for name in &names {
        write(dir.path(), name, name);
    }
    let (handle, view) = open_checked(cx, dir.path());
    assert_eq!(shown(cx, handle), Some(Shown::Code("f0.rs".into())));
    let loads = probe(cx, &view).loads();

    // Five presses before any read can land: each replaces the read before.
    cx.update_window(handle, |_, window, cx| {
        for _ in 0..5 {
            window.press("right", cx);
        }
    })
    .unwrap();
    assert_eq!(shown(cx, handle), Some(Shown::Code("f5.rs".into())));
    assert_eq!(
        probe(cx, &view).loads(),
        loads + 1,
        "only the last read lands"
    );

    // A read that finished on the background executor but has not landed
    // yet is dropped when the next press replaces it.
    press(cx, handle, "right");
    cx.update_window(handle, |_, window, cx| window.press("right", cx))
        .unwrap();
    // Background work only: f7.rs is read, its result waits to land.
    while cx.dispatcher.tick(true) {}
    cx.update_window(handle, |_, window, cx| window.press("left", cx))
        .unwrap();
    assert_eq!(shown(cx, handle), Some(Shown::Code("f6.rs".into())));
    // f6.rs is still on the stage, unchanged: back on it, nothing is read.
    assert_eq!(probe(cx, &view).loads(), loads + 2);
}

#[gpui_kit::test]
fn the_image_cache_holds_at_most_eight_while_flicking(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for ix in 0..20 {
        write(dir.path(), &format!("{ix:02}.png"), png(16, 16));
    }
    let (handle, view) = open_checked(cx, dir.path());
    for _ in 0..19 {
        press(cx, handle, "right");
        assert!(matches!(shown(cx, handle), Some(Shown::Image(_))));
        assert!(probe(cx, &view).images() <= 8);
    }
    // The current image and its neighbour decoded ahead are both kept,
    // their decoded pixels counted: 16 x 16 x 4 bytes each.
    assert_eq!(probe(cx, &view).images(), 8);
    assert_eq!(probe(cx, &view).image_bytes(), 8 * 16 * 16 * 4);
}

#[gpui_kit::test]
fn a_large_neighbour_is_not_decoded_ahead_and_a_huge_picture_is_unsupported(
    cx: &mut TestAppContext,
) {
    const MB: u64 = 1024 * 1024;
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", png(4, 4));
    // Sparse: a picture's size on disk without writing it.
    let sized = |name: &str, len: u64| {
        write(dir.path(), name, png(4, 4));
        std::fs::File::options()
            .write(true)
            .open(dir.path().join(name))
            .and_then(|file| file.set_len(len))
            .unwrap();
    };
    sized("b.png", 9 * MB);
    sized("c.png", 64 * MB + 1);
    let (handle, view) = open_checked(cx, dir.path());
    // a.png on the stage; b.png, its neighbour, is over 8 MB.
    assert_eq!(shown(cx, handle), Some(Shown::Image("a.png".into())));
    assert_eq!(probe(cx, &view).images(), 1);
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Image("b.png".into())));
    // Over 64 MB: its name and size, never decoded.
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Unsupported("c.png".into())));
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find("stage-size").label(), Some("64.0 MB"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn the_neighbours_of_the_file_on_the_stage_are_decoded_ahead(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", png(4, 4));
    write(dir.path(), "b.rs", "b");
    write(dir.path(), "c.png", png(4, 4));
    write(dir.path(), "d.png", png(4, 4));
    let (handle, view) = open_checked(cx, dir.path());
    // a.png on the stage; b.rs is its only neighbour, and not an image.
    assert_eq!(shown(cx, handle), Some(Shown::Image("a.png".into())));
    assert_eq!(probe(cx, &view).images(), 1);
    // b.rs: a.png and c.png either side.
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Code("b.rs".into())));
    assert_eq!(probe(cx, &view).images(), 2);
    // c.png, and d.png ahead.
    press(cx, handle, "right");
    assert_eq!(probe(cx, &view).images(), 3);
}

#[gpui_kit::test]
fn text_stays_in_its_cache_within_32_megabytes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    // Four files of 9 MB, the fewest that overflow: three fit in 32 MB.
    // The code view wraps a file character by character, so three-byte
    // characters reach 9 MB with a third of the work.
    let text = "文".repeat(3 * 1024 * 1024);
    for ix in 0..4 {
        write(dir.path(), &format!("{ix}.txt"), &text);
    }
    let (handle, view) = open_checked(cx, dir.path());
    for step in 0..4 {
        if step > 0 {
            press(cx, handle, "right");
        }
        assert_eq!(shown(cx, handle), Some(Shown::Code(format!("{step}.txt"))));
        let probe = probe(cx, &view);
        assert!(probe.text_bytes() <= 32 * 1024 * 1024, "{probe:?}");
        assert_eq!(probe.texts(), (step + 1).min(3));
    }
}

#[gpui_kit::test]
fn deleting_the_file_on_the_stage_then_refreshing_shows_its_neighbour(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.rs", "b.rs", "c.rs"] {
        write(dir.path(), name, name);
    }
    let (handle, _) = open_checked(cx, dir.path());
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Code("b.rs".into())));

    std::fs::remove_file(dir.path().join("b.rs")).unwrap();
    dispatch(cx, handle, Refresh);
    assert_eq!(shown(cx, handle), Some(Shown::Code("c.rs".into())));
    assert_eq!(position(cx, handle).as_deref(), Some("2 / 2"));
}

#[gpui_kit::test]
fn a_file_changed_on_disk_is_read_again_on_refresh(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let code = numbered(200, "line ", "\n");
    write(dir.path(), "a.rs", &code);
    write(dir.path(), "b.rs", "one");
    let (handle, view) = open_checked(cx, dir.path());

    // An unchanged file keeps its place after a refresh.
    press(cx, handle, "pagedown");
    let scrolled = probe(cx, &view).scroll();
    assert!(scrolled > 0.);
    dispatch(cx, handle, Refresh);
    assert_eq!(shown(cx, handle), Some(Shown::Code("a.rs".into())));
    assert_eq!(probe(cx, &view).scroll(), scrolled);

    // A changed one is read again. Refresh leaves keyboard focus on the
    // stage.
    assert!(is_focused(cx, handle, "stage"));
    press(cx, handle, "right");
    write(dir.path(), "b.rs", "two, longer");
    dispatch(cx, handle, Refresh);
    assert_eq!(shown(cx, handle), Some(Shown::Code("b.rs".into())));
    cx.update_window(handle, |_, window, _| {
        assert_eq!(code_view(window).value(), Some("two, longer"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_rescan_leaves_focus_scroll_and_the_editor_alone(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.rs", numbered(200, "line ", "\n"));
    write(dir.path(), "other.txt", "x");
    let (handle, view) = open_checked(cx, dir.path());
    let editor_focused = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            code_view(window).focused() == Some(true)
        })
        .unwrap()
    };
    click(cx, handle, "stage-code");
    assert!(editor_focused(cx), "a click gives the code view focus");
    press(cx, handle, "pagedown");
    let scrolled = probe(cx, &view).scroll();
    assert!(scrolled > 0.);
    let loads = probe(cx, &view).loads();

    // Another file changes on disk, and live refresh rescans.
    write(dir.path(), "other.txt", "changed");
    let state = cx.update(|cx| view.read(cx).state().clone());
    state.update(cx, AppState::disk_changed);
    cx.run_until_parked();
    assert_eq!(read(cx, &view, AppState::scans), 2);
    assert!(
        editor_focused(cx),
        "a rescan took focus out of the code view"
    );
    assert_eq!(probe(cx, &view).scroll(), scrolled);
    // The file on the stage is unchanged: nothing is read or rebuilt.
    assert_eq!(probe(cx, &view).loads(), loads);

    // The file on the stage changes: it is read again, and the code view
    // keeps focus, as the file and its viewer are the same.
    write(dir.path(), "a.rs", numbered(201, "line ", "\n"));
    state.update(cx, AppState::disk_changed);
    cx.run_until_parked();
    assert_eq!(probe(cx, &view).loads(), loads + 1);
    assert!(editor_focused(cx));
}

#[gpui_kit::test]
fn only_web_and_mail_links_open_an_external_handler(cx: &mut TestAppContext) {
    let urls = [
        // Local links stay in the viewer. Custom schemes do not launch an app.
        ("1.md", "file:///tmp/evil.command", false),
        ("2.md", "vscode://file/tmp/evil", false),
        ("3.md", "other.md", false),
        ("4.md", "javascript:alert(1)", false),
        ("5.md", "ftp://example.com/x", false),
        // Opened in the browser or the mail app.
        ("6.md", "https://example.com/a", true),
        ("7.md", "HTTP://example.com/b", true),
        ("8.md", "mailto:someone@example.com", true),
    ];
    let dir = tempfile::tempdir().unwrap();
    for (name, url, _) in urls {
        write(
            dir.path(),
            name,
            format!("[a link long enough to click on]({url})\n"),
        );
    }
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    for (name, url, opens) in urls {
        let id = node(cx, &view, name);
        show(cx, handle, id);
        assert_eq!(shown(cx, handle), Some(Shown::Markdown(name.into())));
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let column = window.find("stage-markdown").bounds();
            // The link starts the text: the column's inset, then a word in.
            let at = point(column.left() + px(60.), column.top() + px(36.));
            crate::click_without_frame(window, at, cx);
        })
        .unwrap();
        cx.run_until_parked();
        let opened = cx.opened_url();
        if opens {
            assert_eq!(opened.as_deref(), Some(url), "{url} opens");
        } else {
            assert_eq!(opened, None, "{url} must not open");
        }
    }
}

#[gpui_kit::test]
fn the_tree_follows_the_stage_into_view(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for ix in 0..60 {
        write(dir.path(), &format!("{ix:02}.rs"), "x");
    }
    let (handle, view) = open_checked(cx, dir.path());
    let last = node(cx, &view, "59.rs");
    let focus_before = focus(cx, &view);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(row(last)).is_none_or(|row| !row.visible()));
    })
    .unwrap();

    for _ in 0..59 {
        press(cx, handle, "right");
    }
    assert_eq!(current(cx, &view), Some(last));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let row = window.find(row(last));
        assert!(row.visible());
        assert_eq!(row.selected(), Some(true), "the current row's tint follows");
    })
    .unwrap();
    // Keyboard focus in the tree stays where it was.
    assert_eq!(focus(cx, &view), focus_before);
}

#[gpui_kit::test]
fn the_wheel_scrolls_markdown_over_its_margins_too(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "long.md",
        numbered(200, "Paragraph ", ", long enough to read.\n\n"),
    );
    let (handle, view) = open_checked(cx, dir.path());
    // A stage wider than the reading column: margins either side.
    crate::drag_divider(cx, handle, 220.);
    let scroll = |cx: &mut TestAppContext| probe(cx, &view).scroll();
    let wheel = |cx: &mut TestAppContext, x: f32| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let bounds = window.find("stage-markdown").bounds();
            let at = point(bounds.left() + px(x), bounds.center().y);
            window.pointer_move(at, None, cx);
            window.dispatch_event(
                ScrollEvent {
                    position: at,
                    delta: ScrollDelta::Pixels(point(px(0.), px(-100.))),
                    ..Default::default()
                }
                .to_platform_input(),
                cx,
            );
        })
        .unwrap();
        cx.run_until_parked();
    };
    assert_eq!(scroll(cx), 0.);
    // In the left margin, outside the column (and the divider's grip).
    wheel(cx, 16.);
    assert_eq!(scroll(cx), 100.);
    // Over the text.
    wheel(cx, 300.);
    assert!(scroll(cx) > 100., "the column scrolls itself");
}

#[gpui_kit::test]
fn a_documents_pictures_follow_their_files_and_go_with_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "a.md",
        "![shot](shot.png)\n\n![late](late.png)\n",
    );
    write(dir.path(), "b.md", "No pictures here.\n");
    write(dir.path(), "shot.png", png(40, 30));
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let pixels = |cx: &mut TestAppContext| {
        for _ in 0..3 {
            assert!(matches!(shown(cx, handle), Some(Shown::Markdown(_))));
        }
        probe(cx, &view).document_image_bytes() / 4
    };
    let first = node(cx, &view, "a.md");
    show(cx, handle, first);
    assert_eq!(pixels(cx), 40 * 30);
    let renders = probe(cx, &view).renders();
    assert_eq!(pixels(cx), 40 * 30);
    assert!(probe(cx, &view).renders() <= renders + 3, "it settles");

    write(dir.path(), "shot.png", png(50, 50));
    write(dir.path(), "late.png", png(10, 10));
    dispatch(cx, handle, Refresh);
    assert_eq!(pixels(cx), 50 * 50 + 10 * 10);

    let second = node(cx, &view, "b.md");
    show(cx, handle, second);
    assert_eq!(pixels(cx), 0);
    assert_eq!(probe(cx, &view).document_images(), 0);
}

#[gpui_kit::test]
fn a_relative_markdown_link_opens_in_the_same_stage_and_goes_back(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(
        dir.path(),
        "start.md",
        "[Follow the local file](page%202.md)",
    );
    write(dir.path(), "page 2.md", "# Destination");
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let start = node(cx, &view, "start.md");
    show(cx, handle, start);
    assert_eq!(shown(cx, handle), Some(Shown::Markdown("start.md".into())));
    click_first_link(cx, handle);
    assert_eq!(shown(cx, handle), Some(Shown::Markdown("page 2.md".into())));
    dispatch(cx, handle, viewer::keys::GoBack);
    assert_eq!(shown(cx, handle), Some(Shown::Markdown("start.md".into())));
}

pub(crate) fn click_first_link(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let bounds = window.find("stage-markdown").bounds();
        crate::click_without_frame(
            window,
            point(bounds.left() + px(60.), bounds.top() + px(36.)),
            cx,
        );
    })
    .expect("click the first Markdown link");
    cx.run_until_parked();
}

#[gpui_kit::test]
fn a_markdown_heading_is_revealed_and_back_returns_to_the_document_top(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let source = format!(
        "[Jump to the **next section**](#next-section-1)\n\n# Next section\n\n{}\n\n# Next section\n",
        "Paragraph.\n\n".repeat(120)
    );
    write(dir.path(), "guide.md", source);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().join("guide.md")]));
    assert_eq!(shown(cx, handle), Some(Shown::Markdown("guide.md".into())));
    click_first_link(cx, handle);
    assert!(
        probe(cx, &view).scroll() > 100.,
        "the second heading is offscreen"
    );
    dispatch(cx, handle, viewer::keys::GoBack);
    assert_eq!(probe(cx, &view).scroll(), 0.);
    dispatch(cx, handle, viewer::keys::GoForward);
    assert!(probe(cx, &view).scroll() > 100.);
}

#[gpui_kit::test]
fn a_heading_is_revealed_in_a_document_opened_from_its_folder(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let filler = "Paragraph.\n\n".repeat(120);
    let source = format!("[Jump to the end](#the-end)\n\n{filler}# The end\n\n{filler}");
    write(dir.path(), "guide.md", source);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let guide = node(cx, &view, "guide.md");
    click(cx, handle, row(guide));
    assert_eq!(shown(cx, handle), Some(Shown::Markdown("guide.md".into())));
    click_first_link(cx, handle);
    assert!(probe(cx, &view).scroll() > 100.);
    dispatch(cx, handle, viewer::keys::GoBack);
    assert_eq!(probe(cx, &view).scroll(), 0.);
}

#[gpui_kit::test]
fn a_document_opened_on_its_own_can_link_to_a_sibling_folder(cx: &mut TestAppContext) {
    let dir = crate::folder(&[
        ("guide.md", "[Open the examples](examples/)"),
        ("examples/one.txt", "one"),
    ]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().join("guide.md")]));
    assert_eq!(shown(cx, handle), Some(Shown::Markdown("guide.md".into())));
    click_first_link(cx, handle);
    let target = crate::node_at(cx, &view, &dir.path().join("examples"));
    assert_eq!(current(cx, &view), Some(target));
    let child = crate::node_at(cx, &view, &dir.path().join("examples/one.txt"));
    crate::double_click(cx, handle, ("folder-entry", child.index()));
    assert_eq!(shown(cx, handle), Some(Shown::Code("one.txt".into())));
    dispatch(cx, handle, viewer::keys::GoBack);
    assert_eq!(current(cx, &view), Some(target));
    dispatch(cx, handle, viewer::keys::GoBack);
    assert_eq!(shown(cx, handle), Some(Shown::Markdown("guide.md".into())));
}

#[gpui_kit::test]
fn wheel_zooms_an_open_image_and_fit_resets_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", png(640, 480));
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let photo = node(cx, &view, "a.png");
    show(cx, handle, photo);
    assert_eq!(shown(cx, handle), Some(Shown::Image("a.png".into())));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let fitted = window.find("zoom-picture").bounds();
        let anchor = fitted.center() + point(px(25.), px(15.));
        window.pointer_move(anchor, None, cx);
        window.dispatch_event(
            ScrollEvent {
                position: anchor,
                delta: ScrollDelta::Lines(point(0., 8.)),
                ..Default::default()
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
        let enlarged = window.find("zoom-picture").bounds();
        let ratio = enlarged.size.width / fitted.size.width;
        assert!(ratio > 1.);
        let anchored = enlarged.origin + (anchor - fitted.origin) * ratio;
        assert!((anchored.x - anchor.x).abs() <= px(1.) && (anchored.y - anchor.y).abs() <= px(1.));
        let pan = point(px(12.), px(9.));
        window.drag(anchor, anchor + pan, cx);
        assert_eq!(
            window.find("zoom-picture").bounds().origin,
            enlarged.origin + pan
        );
        window.scroll(
            "stage-image",
            ScrollDelta::Pixels(point(px(0.), px(-64.))),
            cx,
        );
        assert!(window.find("zoom-picture").bounds().size.width < enlarged.size.width);
        window.click("zoom-actual", cx);
        assert_eq!(
            window.find("zoom-picture").bounds().size.width,
            px(640. / window.scale_factor())
        );
        window.click("zoom-fit", cx);
        assert_eq!(window.find("zoom-picture").bounds(), fitted);
    })
    .unwrap();
}

fn picture(cx: &mut TestAppContext, handle: AnyWindowHandle, name: &str) -> Bounds<Pixels> {
    assert_eq!(shown(cx, handle), Some(Shown::Image(name.to_owned())));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.find("zoom-picture").bounds()
    })
    .expect("read the picture")
}

fn zoom_in_and_pan(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    for _ in 0..8 {
        press(cx, handle, "secondary-=");
    }
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let middle = window.find("stage-image").bounds().center();
        window.drag(middle, middle + point(px(-60.), px(45.)), cx);
    })
    .expect("drag the picture");
}

#[gpui_kit::test]
fn stepping_between_pictures_keeps_the_zoom_and_the_place(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", png(640, 480));
    write(dir.path(), "b.png", png(640, 480));
    write(dir.path(), "c.txt", "between");
    write(dir.path(), "d.png", png(800, 600));
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let first = node(cx, &view, "a.png");
    show(cx, handle, first);
    let fitted = picture(cx, handle, "a.png");
    click(cx, handle, "stage-image");
    press(cx, handle, "right");
    assert_eq!(picture(cx, handle, "b.png"), fitted);
    press(cx, handle, "left");
    assert_eq!(picture(cx, handle, "a.png"), fitted);

    zoom_in_and_pan(cx, handle);
    let near = picture(cx, handle, "a.png");
    assert!(near.size.width > fitted.size.width * 4.);
    assert_ne!(near.center(), fitted.center());
    press(cx, handle, "right");
    assert_eq!(picture(cx, handle, "b.png"), near);
    press(cx, handle, "up");
    assert_eq!(picture(cx, handle, "a.png"), near);
    press(cx, handle, "down");
    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Code("c.txt".into())));
    press(cx, handle, "right");
    let larger = picture(cx, handle, "d.png");
    let close = |a: Pixels, b: Pixels| (a - b).abs() <= px(1.);
    assert!(close(larger.size.width, near.size.width * 1.25));
    let (panned, before) = (
        larger.center() - fitted.center(),
        near.center() - fitted.center(),
    );
    assert!(close(panned.x, before.x * 1.25) && close(panned.y, before.y * 1.25));

    press(cx, handle, "space");
    let presented = picture(cx, handle, "d.png");
    assert!(close(presented.size.width, larger.size.width));
    press(cx, handle, "left");
    press(cx, handle, "left");
    let presented = picture(cx, handle, "b.png");
    assert!(close(presented.size.width, near.size.width));
}

#[gpui_kit::test]
fn a_picture_opened_any_other_way_starts_fitted(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a.png", "b.png", "c.png"] {
        write(dir.path(), name, png(640, 480));
    }
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let [a, b, c] = ["a.png", "b.png", "c.png"].map(|name| node(cx, &view, name));
    show(cx, handle, a);
    let fitted = picture(cx, handle, "a.png");

    zoom_in_and_pan(cx, handle);
    show(cx, handle, b);
    assert_eq!(picture(cx, handle, "b.png"), fitted);

    zoom_in_and_pan(cx, handle);
    press(cx, handle, "right");
    assert!(picture(cx, handle, "c.png").size.width > fitted.size.width);
    show(cx, handle, b);
    assert_eq!(picture(cx, handle, "b.png"), fitted);

    zoom_in_and_pan(cx, handle);
    click(cx, handle, "gallery-button");
    crate::double_click(cx, handle, ("folder-entry", b.index()));
    assert_eq!(picture(cx, handle, "b.png"), fitted);

    zoom_in_and_pan(cx, handle);
    press(cx, handle, "secondary-0");
    press(cx, handle, "right");
    assert_eq!(picture(cx, handle, "c.png"), fitted);
    show(cx, handle, c);
}

#[gpui_kit::test]
fn an_svg_is_shown_at_its_own_size_and_is_not_cropped(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let svg = |side: u32| {
        format!(r#"<svg xmlns="http://www.w3.org/2000/svg" width="{side}" height="{side}"/>"#)
    };
    write(dir.path(), "a.svg", svg(100));
    write(dir.path(), "b.svg", svg(6000));
    write(dir.path(), "c.png", png(100, 100));
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    for (name, meta, crops) in [
        ("a.svg", "100 × 100 · SVG · ", false),
        ("b.svg", "SVG · ", false),
        ("c.png", "100 × 100 · PNG · ", true),
    ] {
        let id = node(cx, &view, name);
        show(cx, handle, id);
        assert_eq!(shown(cx, handle), Some(Shown::Image(name.into())));
        cx.update_window(handle, |_, window, cx| {
            let label = window.find("image-meta").label().unwrap().to_owned();
            assert!(label.starts_with(meta), "{label}");
            let crop = window.try_find("stage-crop-search");
            assert_eq!(crop.is_some(), crops, "{name}");
            window.click("zoom-actual", cx);
            if name != "b.svg" {
                let drawn = window.find("zoom-picture").bounds().size.width;
                assert_eq!(drawn, px(100. / window.scale_factor()), "{name}");
            }
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn a_crop_ends_when_its_picture_leaves_the_stage(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write(dir.path(), "a.png", png(640, 480));
    write(dir.path(), "b.png", png(640, 480));
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let folder = node(cx, &view, "");
    let photo = node(cx, &view, "a.png");
    let crop_then = |cx: &mut TestAppContext, leave: &dyn Fn(&mut Window, &mut App)| {
        click(cx, handle, row(folder));
        crate::double_click(cx, handle, ("folder-entry", photo.index()));
        assert_eq!(shown(cx, handle), Some(Shown::Image("a.png".into())));
        cx.update_window(handle, |_, window, cx| {
            window.click("stage-crop-search", cx);
            window.render_frame(cx);
            let middle = window.find("zoom-picture").bounds().center();
            window.drag(middle, middle + point(px(80.), px(60.)), cx);
            leave(window, cx);
        })
        .unwrap();
        cx.run_until_parked();
        read(cx, &view, AppState::stage_view)
    };
    assert_eq!(crop_then(cx, &|_, _| ()), StageView::Search);
    let back = |window: &mut Window, cx: &mut App| window.click("gallery-button", cx);
    assert_eq!(crop_then(cx, &back), StageView::Folder);
    let next = |window: &mut Window, cx: &mut App| {
        window.press("right", cx);
    };
    assert_eq!(crop_then(cx, &next), StageView::FolderFile);
    assert!(!cx.has_pending_prompt());
    let lose = |_: &mut Window, _: &mut App| {
        std::fs::remove_file(dir.path().join("a.png")).expect("remove the picture");
    };
    assert_eq!(crop_then(cx, &lose), StageView::FolderFile);
    assert!(cx.has_pending_prompt(), "a crop that fails says so");
}
