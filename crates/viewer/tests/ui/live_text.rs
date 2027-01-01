use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, InputEvent as _, Modifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, Role, TestAppContext, point, px,
};
use viewer::keys::StartPresenting;
use viewer::{
    AudioOutput, ImageOcr, ImageText, Launch, NormRect, OcrLine, OcrWord, Session,
    open_quick_window,
};

use crate::{
    choose_popup_item, click, clipboard, dispatch, finish_open, node, open_app_with_session, press,
    read, refresh, row,
};

fn write_png(dir: &Path, name: &str, width: u32, height: u32, shade: u8) {
    let img = image::RgbaImage::from_pixel(width, height, image::Rgba([shade, 120, 180, 255]));
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .expect("encode fixture PNG");
    std::fs::write(dir.join(name), bytes).expect("write fixture PNG");
}

fn sample_poster_text() -> ImageText {
    let line0 = OcrLine::from_words(vec![
        (
            "Hello".into(),
            NormRect::from_bounds(0.10, 0.15, 0.30, 0.25),
        ),
        (
            "world".into(),
            NormRect::from_bounds(0.35, 0.15, 0.55, 0.25),
        ),
    ])
    .expect("line 0 has words");
    let line1 = OcrLine::from_words(vec![
        (
            "Invoice".into(),
            NormRect::from_bounds(0.10, 0.35, 0.38, 0.45),
        ),
        ("4821".into(), NormRect::from_bounds(0.42, 0.35, 0.60, 0.45)),
    ])
    .expect("line 1 has words");
    ImageText::new(vec![line0, line1])
}

fn ocr_provider() -> ImageOcr {
    ImageOcr::Custom(Arc::new(|path| {
        if path.file_name().is_some_and(|n| n == "poster.png") {
            sample_poster_text()
        } else if path.file_name().is_some_and(|n| n == "second.png") {
            ImageText::new(vec![
                OcrLine::from_words(vec![(
                    "Alpha".into(),
                    NormRect::from_bounds(0.20, 0.20, 0.50, 0.30),
                )])
                .expect("second line has words"),
            ])
        } else {
            ImageText::default()
        }
    }))
}

fn picture_bounds(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Bounds<Pixels> {
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.find("zoom-picture").bounds()
    })
    .expect("read zoom-picture bounds")
}

fn point_in(bounds: Bounds<Pixels>, nx: f32, ny: f32) -> Point<Pixels> {
    point(
        bounds.origin.x + bounds.size.width * nx,
        bounds.origin.y + bounds.size.height * ny,
    )
}

fn click_at(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    position: Point<Pixels>,
    click_count: usize,
) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let modifiers = Modifiers::default();
        for n in 1..=click_count {
            for event in [
                MouseMoveEvent {
                    position,
                    pressed_button: None,
                    modifiers,
                }
                .to_platform_input(),
                MouseDownEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers,
                    click_count: n,
                    first_mouse: false,
                }
                .to_platform_input(),
                MouseUpEvent {
                    button: MouseButton::Left,
                    position,
                    modifiers,
                    click_count: n,
                }
                .to_platform_input(),
            ] {
                window.dispatch_event(event, cx);
            }
        }
    })
    .expect("dispatch click sequence");
    cx.run_until_parked();
}

fn right_click_at(cx: &mut TestAppContext, handle: AnyWindowHandle, position: Point<Pixels>) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let modifiers = Modifiers::default();
        for event in [
            MouseMoveEvent {
                position,
                pressed_button: None,
                modifiers,
            }
            .to_platform_input(),
            MouseDownEvent {
                button: MouseButton::Right,
                position,
                modifiers,
                click_count: 1,
                first_mouse: false,
            }
            .to_platform_input(),
            MouseUpEvent {
                button: MouseButton::Right,
                position,
                modifiers,
                click_count: 1,
            }
            .to_platform_input(),
        ] {
            window.dispatch_event(event, cx);
        }
    })
    .expect("dispatch right-click");
    cx.run_until_parked();
}

fn drag_between(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    from: Point<Pixels>,
    to: Point<Pixels>,
) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.drag(from, to, cx);
    })
    .expect("dispatch drag");
    cx.run_until_parked();
}

fn menu_items(cx: &mut TestAppContext, handle: AnyWindowHandle) -> Vec<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .within("popup-menu")
            .find_all_by_role(Role::MenuItem)
            .iter()
            .filter_map(|item| item.label().map(ToOwned::to_owned))
            .collect()
    })
    .expect("read popup menu items")
}

#[gpui_kit::test]
fn drag_select_copy_hud_toggle_and_file_copy_fallback(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "poster.png", 800, 600, 60);
    write_png(dir.path(), "blank.png", 800, 600, 90);
    std::fs::create_dir_all(dir.path().join("dest")).unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            image_ocr: ocr_provider(),
            ..Session::default()
        },
    );
    let poster = node(cx, &view, "poster.png");
    let dest = node(cx, &view, "dest");
    click(cx, handle, row(poster));
    cx.run_until_parked();

    let bounds = picture_bounds(cx, handle);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-live-text").visible());
        assert!(w.try_find(("ocr-line", 0_usize)).is_none());
    })
    .unwrap();

    click(cx, handle, "stage-live-text");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("ocr-line", 0_usize)).visible());
        assert!(w.find(("ocr-line", 1_usize)).visible());
    })
    .unwrap();

    click(cx, handle, "stage-live-text");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("ocr-line", 0_usize)).is_none());
    })
    .unwrap();

    drag_between(
        cx,
        handle,
        point_in(bounds, 0.35, 0.20),
        point_in(bounds, 0.38, 0.40),
    );
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("ocr-selection", 0_usize)).visible());
        assert!(w.find(("ocr-selection", 1_usize)).visible());
    })
    .unwrap();

    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("world\nInvoice"));

    press(cx, handle, "escape");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("ocr-selection", 0_usize)).is_none());
        assert!(w.find("stage-image").visible());
    })
    .unwrap();

    press(cx, handle, "secondary-c");
    click(cx, handle, row(dest));
    press(cx, handle, "secondary-v");
    assert!(dir.path().join("dest/poster.png").exists());

    let blank = node(cx, &view, "blank.png");
    click(cx, handle, row(blank));
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-live-text").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn double_click_word_triple_click_line_and_non_text_zoom_toggle(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "poster.png", 1600, 1000, 60);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            image_ocr: ocr_provider(),
            ..Session::default()
        },
    );
    let poster = node(cx, &view, "poster.png");
    click(cx, handle, row(poster));
    cx.run_until_parked();

    let fitted = picture_bounds(cx, handle);
    click_at(cx, handle, point_in(fitted, 0.20, 0.20), 2);
    assert_eq!(picture_bounds(cx, handle), fitted);
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Hello"));

    click_at(cx, handle, point_in(fitted, 0.25, 0.40), 3);
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Invoice 4821"));

    click_at(cx, handle, point_in(fitted, 0.85, 0.85), 1);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("ocr-selection", 0_usize)).is_none());
    })
    .unwrap();

    click_at(cx, handle, point_in(fitted, 0.85, 0.85), 2);
    let zoomed = picture_bounds(cx, handle);
    assert!(zoomed.size.width > fitted.size.width + px(10.));
}

#[gpui_kit::test]
fn a_double_click_selects_the_word_under_the_pointer(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "poster.png", 1600, 1000, 60);
    let image_ocr = ImageOcr::Custom(Arc::new(|_| {
        let word = |text: &str, start, left, right| OcrWord {
            text: text.into(),
            rect: NormRect::from_bounds(left, 0.2, right, 0.3),
            start,
            end: start + 1,
        };
        ImageText::new(vec![OcrLine {
            text: "世界".into(),
            rect: NormRect::from_bounds(0.2, 0.2, 0.6, 0.3),
            words: vec![word("世", 0, 0.2, 0.4), word("界", 1, 0.4, 0.6)],
        }])
    }));
    let session = Session {
        image_ocr,
        ..Session::default()
    };
    let folders = Launch::Folders(vec![dir.path().to_owned()]);
    let (handle, view) = open_app_with_session(cx, folders, session);
    let poster = node(cx, &view, "poster.png");
    click(cx, handle, row(poster));
    cx.run_until_parked();
    let bounds = picture_bounds(cx, handle);
    for (x, word) in [(0.25, "世"), (0.35, "世"), (0.45, "界"), (0.55, "界")] {
        click_at(cx, handle, point_in(bounds, x, 0.25), 2);
        press(cx, handle, "secondary-c");
        assert_eq!(clipboard(cx).as_deref(), Some(word), "at {x}");
    }
}

#[gpui_kit::test]
fn select_all_and_image_context_menu_actions(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "poster.png", 800, 600, 60);
    write_png(dir.path(), "blank.png", 800, 600, 90);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            image_ocr: ocr_provider(),
            ..Session::default()
        },
    );
    let poster = node(cx, &view, "poster.png");
    let blank = node(cx, &view, "blank.png");
    click(cx, handle, row(poster));
    cx.run_until_parked();

    let bounds = picture_bounds(cx, handle);
    right_click_at(cx, handle, point_in(bounds, 0.50, 0.50));
    assert_eq!(
        menu_items(cx, handle),
        vec!["Select All Text", "Copy All Text"]
    );
    choose_popup_item(cx, handle, "Copy All Text");
    assert_eq!(clipboard(cx).as_deref(), Some("Hello world\nInvoice 4821"));

    right_click_at(cx, handle, point_in(bounds, 0.50, 0.50));
    choose_popup_item(cx, handle, "Select All Text");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("ocr-selection", 0_usize)).visible());
        assert!(w.find(("ocr-selection", 1_usize)).visible());
    })
    .unwrap();

    right_click_at(cx, handle, point_in(bounds, 0.50, 0.50));
    assert_eq!(
        menu_items(cx, handle),
        vec!["Copy Text", "Select All Text", "Copy All Text"]
    );
    choose_popup_item(cx, handle, "Copy Text");
    assert_eq!(clipboard(cx).as_deref(), Some("Hello world\nInvoice 4821"));

    press(cx, handle, "escape");
    press(cx, handle, "secondary-a");
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Hello world\nInvoice 4821"));

    click(cx, handle, row(blank));
    cx.run_until_parked();
    let blank_bounds = picture_bounds(cx, handle);
    right_click_at(cx, handle, point_in(blank_bounds, 0.50, 0.50));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("popup-menu").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn zoomed_panned_selection_and_presentation_escape_ordering(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "poster.png", 1600, 1000, 60);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            image_ocr: ocr_provider(),
            ..Session::default()
        },
    );
    let poster = node(cx, &view, "poster.png");
    click(cx, handle, row(poster));
    cx.run_until_parked();

    let fitted = picture_bounds(cx, handle);
    for _ in 0..3 {
        press(cx, handle, "secondary-=");
    }
    let stage_bounds = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.find("stage-image").bounds()
        })
        .unwrap();
    let stage_center = stage_bounds.center();
    drag_between(
        cx,
        handle,
        point(stage_center.x + px(80.), stage_center.y + px(80.)),
        point(stage_center.x + px(240.), stage_center.y + px(140.)),
    );
    let panned = picture_bounds(cx, handle);
    assert!(panned.size.width > fitted.size.width * 1.5);
    let target = point_in(panned, 0.24, 0.40);
    assert!(
        stage_bounds.contains(&target),
        "panned target {target:?} must lie inside visible stage {stage_bounds:?}"
    );
    click_at(cx, handle, target, 2);
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Invoice"));

    dispatch(cx, handle, StartPresenting);
    press(cx, handle, "secondary-a");
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Hello world\nInvoice 4821"));

    press(cx, handle, "escape");
    assert!(read(cx, &view, viewer::AppState::is_presenting));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("ocr-selection", 0_usize)).is_none());
    })
    .unwrap();

    press(cx, handle, "escape");
    assert!(!read(cx, &view, viewer::AppState::is_presenting));
}

#[gpui_kit::test]
fn quick_view_live_text_hud_copy_and_escape(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "poster.png", 800, 600, 60);
    let path = dir.path().join("poster.png");
    cx.update(|cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
    });
    let opening =
        cx.update(|cx| open_quick_window(path.clone(), None, AudioOutput::Silent, false, None, cx));
    let (handle, quick) = finish_open(cx, opening).expect("open quick window");
    cx.run_until_parked();
    quick.update(cx, |q, cx| q.set_image_ocr(ocr_provider(), cx));
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-live-text").visible());
    })
    .unwrap();

    click(cx, handle, "stage-live-text");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("ocr-line", 0_usize)).visible());
    })
    .unwrap();

    press(cx, handle, "secondary-a");
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Hello world\nInvoice 4821"));

    press(cx, handle, "escape");
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("ocr-selection", 0_usize)).is_none());
    })
    .unwrap();

    press(cx, handle, "escape");
    assert_eq!(cx.update(|cx| cx.windows().len()), 0);

    let reopen =
        cx.update(|cx| open_quick_window(path, None, AudioOutput::Silent, false, None, cx));
    let (handle, quick) = finish_open(cx, reopen).expect("reopen quick window");
    cx.run_until_parked();
    quick.update(cx, |q, cx| q.set_image_ocr(ocr_provider(), cx));
    cx.run_until_parked();

    press(cx, handle, "secondary-a");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find(("ocr-selection", 0_usize)).visible());
    })
    .unwrap();

    press(cx, handle, "space");
    assert_eq!(cx.update(|cx| cx.windows().len()), 0);
}

#[gpui_kit::test]
fn switching_images_and_disk_updates_refresh_ocr_and_clear_selection(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "poster.png", 800, 600, 60);
    write_png(dir.path(), "second.png", 800, 600, 110);
    let generation = Arc::new(AtomicUsize::new(0));
    let ocr_gen = Arc::clone(&generation);
    let ocr = ImageOcr::Custom(Arc::new(move |path| {
        if path.file_name().is_some_and(|n| n == "poster.png") {
            let label = if ocr_gen.fetch_add(1, Ordering::Relaxed) == 0 {
                "Original"
            } else {
                "Updated"
            };
            ImageText::new(vec![
                OcrLine::from_words(vec![(
                    label.into(),
                    NormRect::from_bounds(0.15, 0.20, 0.55, 0.35),
                )])
                .unwrap(),
            ])
        } else {
            ImageText::new(vec![
                OcrLine::from_words(vec![(
                    "Alpha".into(),
                    NormRect::from_bounds(0.20, 0.20, 0.50, 0.30),
                )])
                .unwrap(),
            ])
        }
    }));

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            image_ocr: ocr,
            ..Session::default()
        },
    );
    let poster = node(cx, &view, "poster.png");
    let second = node(cx, &view, "second.png");
    click(cx, handle, row(poster));
    cx.run_until_parked();

    click(cx, handle, "stage-image");
    press(cx, handle, "secondary-a");
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Original"));

    click(cx, handle, row(second));
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("ocr-selection", 0_usize)).is_none());
    })
    .unwrap();
    click(cx, handle, "stage-image");
    press(cx, handle, "secondary-a");
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Alpha"));

    click(cx, handle, row(poster));
    cx.run_until_parked();
    assert_eq!(generation.load(Ordering::Relaxed), 1);

    write_png(dir.path(), "poster.png", 900, 600, 140);
    refresh(cx, &view);
    cx.run_until_parked();
    assert_eq!(generation.load(Ordering::Relaxed), 2);
    click(cx, handle, "stage-image");
    press(cx, handle, "secondary-a");
    press(cx, handle, "secondary-c");
    assert_eq!(clipboard(cx).as_deref(), Some("Updated"));
}
