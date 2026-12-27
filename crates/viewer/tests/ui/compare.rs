use std::path::Path;

use gpui_kit::component::input::Undo;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use image::{ImageFormat, Rgb, RgbImage};
use viewer::keys::{CompareSelected, ExpandAll, MoveToTrash, OpenSearch};
use viewer::{Launch, Session, TrashBackend};

use crate::{click, dispatch, node_at, open_app_with_session, press, read, row};

fn write_png(path: &Path, color: [u8; 3]) {
    let img = RgbImage::from_fn(240, 160, |x, y| {
        let shift = u8::try_from((x + y) % 40).unwrap_or(0);
        Rgb([
            color[0].saturating_add(shift),
            color[1].saturating_add(shift / 2),
            color[2],
        ])
    });
    img.save_with_format(path, ImageFormat::Png)
        .expect("write png");
}

fn write_wav(path: &Path, freq_hz: f32) {
    let sample_rate = 16_000_u32;
    let frames = 8_000_usize;
    let mut data = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        #[expect(
            clippy::cast_precision_loss,
            clippy::cast_possible_truncation,
            reason = "synthetic sine wave for compare audio test"
        )]
        let sample =
            ((std::f32::consts::TAU * freq_hz * (i as f32) / 16_000.0).sin() * 20_000.0) as i16;
        data.extend_from_slice(&sample.to_le_bytes());
    }
    let data_len = u32::try_from(data.len()).expect("wav data fits u32");
    let mut body = Vec::new();
    body.extend_from_slice(b"WAVEfmt ");
    body.extend_from_slice(&16_u32.to_le_bytes());
    body.extend_from_slice(&1_u16.to_le_bytes());
    body.extend_from_slice(&1_u16.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&(sample_rate * 2).to_le_bytes());
    body.extend_from_slice(&2_u16.to_le_bytes());
    body.extend_from_slice(&16_u16.to_le_bytes());
    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_len.to_le_bytes());
    body.extend_from_slice(&data);
    let mut wav = Vec::with_capacity(8 + body.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(
        &u32::try_from(body.len())
            .expect("wav body fits u32")
            .to_le_bytes(),
    );
    wav.extend_from_slice(&body);
    std::fs::write(path, wav).expect("write wav");
}

#[gpui_kit::test]
fn selection_bar_compare_opens_synced_image_lightbox_zooms_trashes_and_opens_winner(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    let a = root.join("take_a.png");
    let b = root.join("take_b.png");
    let c = root.join("take_c.png");
    write_png(&a, [180, 70, 50]);
    write_png(&b, [50, 140, 180]);
    write_png(&c, [80, 160, 90]);

    let trash = tempfile::tempdir().unwrap();
    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root.clone()]),
        Session {
            indexing_paused: true,
            trash_backend: TrashBackend::Directory(trash.path().to_owned()),
            ..Session::default()
        },
    );

    dispatch(cx, window, ExpandAll);
    for path in [&a, &b, &c] {
        let id = node_at(cx, &view, path);
        cx.update_window(window, |_, w, cx| {
            w.within(row(id)).click("check", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();

    click(cx, window, "selection-compare");
    cx.run_until_parked();

    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-compare").visible());
        assert_eq!(w.find("compare-summary").label(), Some("Comparing 3 files"));
        assert_eq!(
            w.find(("compare-pane", 0usize)).label(),
            Some("Pane A · take_a.png")
        );
        assert_eq!(
            w.find(("compare-pane", 1usize)).label(),
            Some("Pane B · take_b.png")
        );
        assert_eq!(
            w.find(("compare-pane", 2usize)).label(),
            Some("Pane C · take_c.png")
        );
    })
    .unwrap();

    click(cx, window, ("compare-zoom", 2usize));
    press(cx, window, "2");
    dispatch(cx, window, MoveToTrash);
    cx.run_until_parked();

    assert!(!b.exists());
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("compare-summary").label(), Some("Comparing 2 files"));
        assert!(w.try_find(("compare-pane", 2usize)).is_none());
    })
    .unwrap();

    click(cx, window, ("compare-trash", 1usize));
    cx.run_until_parked();

    assert!(!c.exists());
    assert!(a.exists());
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-compare").is_none());
    })
    .unwrap();

    dispatch(cx, window, Undo);
    cx.run_until_parked();
    assert!(c.exists());
}

#[gpui_kit::test]
fn audio_compare_switches_ab_playback_with_number_keys_and_exits_on_escape(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    let kick_a = root.join("kick_a.wav");
    let kick_b = root.join("kick_b.wav");
    write_wav(&kick_a, 110.0);
    write_wav(&kick_b, 220.0);

    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root]),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );

    dispatch(cx, window, ExpandAll);
    for path in [&kick_a, &kick_b] {
        let id = node_at(cx, &view, path);
        cx.update_window(window, |_, w, cx| {
            w.within(row(id)).click("check", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();

    dispatch(cx, window, CompareSelected);
    cx.run_until_parked();

    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-compare").visible());
        assert_eq!(w.find("stage-title").label(), Some("Compare"));
        assert_eq!(w.find(("compare-play", 0usize)).label(), Some("Play A"));
        assert_eq!(w.find(("compare-play", 1usize)).label(), Some("Play B"));
    })
    .unwrap();
    assert!(!read(cx, &view, viewer::AppState::can_present));
    assert!(!read(cx, &view, viewer::AppState::can_toggle_related));

    click(cx, window, ("compare-play", 0usize));
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find(("compare-play", 0usize)).label(), Some("Playing A"));
    })
    .unwrap();

    press(cx, window, "1");
    cx.run_until_parked();
    press(cx, window, "2");
    cx.run_until_parked();
    press(cx, window, "escape");
    cx.run_until_parked();

    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-compare").is_none());
    })
    .unwrap();
    assert!(read(cx, &view, viewer::AppState::shows_gallery));

    dispatch(cx, window, CompareSelected);
    cx.run_until_parked();
    let kick_id = node_at(cx, &view, &kick_a);
    click(cx, window, row(kick_id));
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-compare").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_sound_stops_when_its_pane_goes(cx: &mut TestAppContext) {
    let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let roots = [&dir, &other].map(|dir| explorer::canonical(dir.path()).unwrap());
    let paths = [
        roots[0].join("kick_a.wav"),
        roots[0].join("kick_b.wav"),
        roots[1].join("kick_c.wav"),
    ];
    for path in &paths {
        write_wav(path, 110.0);
    }
    let folders = Launch::Folders(roots.to_vec());
    let (window, view) = open_app_with_session(cx, folders, Session::default());
    dispatch(cx, window, ExpandAll);
    for path in &paths {
        let id = node_at(cx, &view, path);
        cx.update_window(window, |_, w, cx| {
            w.within(row(id)).click("check", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();
    dispatch(cx, window, CompareSelected);
    cx.run_until_parked();
    let playing = |cx: &mut TestAppContext| {
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_engine_playing()
    };
    click(cx, window, ("compare-play", 2usize));
    cx.run_until_parked();
    assert!(playing(cx));
    let gone = node_at(cx, &view, &roots[1]);
    cx.update_window(window, |_, _, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |state, cx| state.remove_folder(gone, cx));
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find(("compare-play", 1usize)).is_some());
        assert!(w.try_find(("compare-play", 2usize)).is_none());
    })
    .unwrap();
    assert!(!playing(cx));
}

#[gpui_kit::test]
fn compare_selected_leaves_search_view_and_displays_compare(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    let one = root.join("one.png");
    let two = root.join("two.png");
    write_png(&one, [200, 40, 40]);
    write_png(&two, [40, 120, 200]);

    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root]),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );

    dispatch(cx, window, ExpandAll);
    for path in [&one, &two] {
        let id = node_at(cx, &view, path);
        cx.update_window(window, |_, w, cx| {
            w.within(row(id)).click("check", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();

    dispatch(cx, window, OpenSearch);
    cx.run_until_parked();
    assert!(read(cx, &view, viewer::AppState::shows_search));

    dispatch(cx, window, CompareSelected);
    cx.run_until_parked();

    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("stage-compare").visible());
        assert_eq!(w.find("stage-title").label(), Some("Compare"));
    })
    .unwrap();
    assert!(!read(cx, &view, viewer::AppState::shows_search));
}

#[gpui_kit::test]
fn compare_sync_toggle_preserves_synced_zoom_across_panes(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    let one = root.join("one.png");
    let two = root.join("two.png");
    write_png(&one, [200, 40, 40]);
    write_png(&two, [40, 120, 200]);

    let (window, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root]),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );

    dispatch(cx, window, ExpandAll);
    for path in [&one, &two] {
        let id = node_at(cx, &view, path);
        cx.update_window(window, |_, w, cx| {
            w.within(row(id)).click("check", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();

    dispatch(cx, window, CompareSelected);
    cx.run_until_parked();

    click(cx, window, "compare-sync-toggle");
    click(cx, window, ("compare-zoom", 2usize));
    click(cx, window, "compare-sync-toggle");
    click(cx, window, "compare-sync-toggle");
    press(cx, window, "2");
    cx.run_until_parked();

    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find(("compare-zoom", 2usize)).checked(), Some(true));
        assert_eq!(w.find("compare-sync-toggle").checked(), Some(false));
    })
    .unwrap();
}
