//! ENG-8 UI integration tests:
//! - Image viewer keyboard zoom (`⌘+`/`⌘-`/`⌘0`), double-click `Fit ↔ 100%`,
//!   and consolidated floating HUD (`image-hud`, `image-meta`, presentation auto-hide).
//! - Gallery & folder density slider (persisted across sessions), `Fill / Fit`
//!   crop toggle (persisted), hover quick-select checkboxes, and folder item counts.
//! - Deep collapsing breadcrumbs (`root / … / parent / file`) with overflow menu.

use std::io::Cursor;
use std::path::Path;

use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, TestAppContext, point, px};
use viewer::keys::{SelectAllFiles, StartPresenting};
use viewer::{AppState, Launch, SAVE_DELAY, Session, StageView, StateStore, TileCrop, plan_launch};

use crate::{
    click, current, dispatch, double_click, folder, node, open_app, open_app_with_session, press,
    read, row, tree,
};

fn write_png(dir: &Path, name: &str, width: u32, height: u32) {
    let img = image::RgbaImage::from_pixel(width, height, image::Rgba([60, 120, 180, 255]));
    let mut bytes = Vec::new();
    image::DynamicImage::ImageRgba8(img)
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .expect("encode fixture PNG");
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture parent folder");
    }
    std::fs::write(path, bytes).expect("write fixture PNG");
}

#[gpui_kit::test]
fn a_picture_past_the_largest_texture_shows_and_zooms_at_its_own_size(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "tall.png", 400, 20_000);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let tall = node(cx, &view, "tall.png");
    click(cx, handle, row(tall));
    double_click(cx, handle, "zoom-picture");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let meta = w.find("image-meta").label().unwrap_or_default().to_owned();
        assert!(meta.starts_with("400 × 20000 · PNG · "), "{meta}");
        let (drawn, density) = (w.find("zoom-picture").bounds().size, w.scale_factor());
        assert_eq!(drawn.width, px(400. / density));
        assert_eq!(drawn.height, px(20_000. / density));
    })
    .unwrap();
}

#[gpui_kit::test]
fn image_keyboard_zoom_double_click_and_floating_hud(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    write_png(dir.path(), "wide.png", 1600, 1000);
    write_png(dir.path(), "second.png", 800, 600);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    dispatch(cx, handle, SelectAllFiles);
    let wide = node(cx, &view, "wide.png");
    click(cx, handle, row(wide));

    let fitted = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("image-hud").visible());
            assert!(w.find("gallery-button").visible());
            let meta = w.find("image-meta").label().unwrap_or_default().to_owned();
            assert!(
                meta.starts_with("1600 × 1000 · PNG · "),
                "unexpected image metadata: {meta}"
            );
            assert_eq!(w.find("stage-position").label(), Some("2 / 2"));
            w.find("zoom-picture").bounds()
        })
        .unwrap();

    // ⌘= zooms in, ⌘- zooms out, ⌘0 resets to Fit.
    press(cx, handle, "secondary-=");
    let zoomed_in = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.find("zoom-picture").bounds()
        })
        .unwrap();
    assert!(
        zoomed_in.size.width > fitted.size.width,
        "⌘= should enlarge the image"
    );

    press(cx, handle, "secondary--");
    let zoomed_back = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.find("zoom-picture").bounds()
        })
        .unwrap();
    assert!(
        (zoomed_back.size.width - fitted.size.width).abs() <= px(1.5),
        "⌘- should return toward fitted width"
    );

    press(cx, handle, "secondary-=");
    press(cx, handle, "secondary-0");
    let reset = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.find("zoom-picture").bounds()
        })
        .unwrap();
    assert_eq!(reset, fitted, "⌘0 should reset to fitted bounds");

    // Double-click canvas toggles Fit -> 100% -> Fit.
    double_click(cx, handle, "zoom-picture");
    let actual = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            (w.find("zoom-picture").bounds(), w.scale_factor())
        })
        .unwrap();
    assert!(
        (actual.0.size.width - px(1600. / actual.1)).abs() <= px(1.5),
        "double-click should toggle to 100% actual size"
    );

    double_click(cx, handle, "zoom-picture");
    let back_to_fit = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.find("zoom-picture").bounds()
        })
        .unwrap();
    assert_eq!(
        back_to_fit, fitted,
        "second double-click should return to Fit"
    );

    // Presentation hides the floating HUD cleanly.
    dispatch(cx, handle, StartPresenting);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("image-hud").is_none());
        assert!(w.try_find("image-meta").is_none());
        assert!(w.try_find("stage-position").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn gallery_density_slider_crop_toggle_and_persistence(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..8 {
        write_png(dir.path(), &format!("pic-{i}.png"), 320, 240);
    }
    let state_dir = tempfile::tempdir().unwrap();
    let store = StateStore::at(state_dir.path().join("state.json"));

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            store: Some(store.clone()),
            ..Session::default()
        },
    );
    dispatch(cx, handle, SelectAllFiles);

    // Checked Gallery shows the toolbar with density slider and Fit/Fill toggle.
    let initial_cols = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("stage-toolbar").visible());
            assert!(w.find("tile-density").visible());
            assert_eq!(w.find("tile-crop").label(), Some("Fit"));
            view.read(cx).gallery_probe(cx).columns()
        })
        .unwrap();

    // Clicking the right edge of the density slider enlarges tiles and reduces columns.
    cx.update_window(handle, |_, w, cx| {
        let slider = w.find("tile-density").bounds();
        let target = point(slider.right() - px(6.), slider.center().y);
        crate::click_without_frame(w, target, cx);
        w.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();

    let after_size = read(cx, &view, AppState::tile_size);
    assert!(
        after_size > 220.0,
        "clicking right side of density slider should increase tile size, got {after_size}"
    );
    let larger_cols = cx.update(|cx| view.read(cx).gallery_probe(cx).columns());
    assert!(
        larger_cols < initial_cols,
        "larger tiles leave room for fewer columns ({larger_cols} vs {initial_cols})"
    );

    // Toggle Fit -> Fill.
    click(cx, handle, "tile-crop");
    assert_eq!(read(cx, &view, AppState::tile_crop), TileCrop::Fill);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("tile-crop").label(), Some("Fill"));
    })
    .unwrap();

    // Advance clock to persist state and verify restore in a new window.
    cx.executor().advance_clock(SAVE_DELAY);
    cx.run_until_parked();

    let saved = store.load().expect("saved state written");
    let plan = plan_launch(Vec::new(), Some(saved));
    assert_eq!(plan.tile_crop, TileCrop::Fill);
    assert!(plan.tile_size.is_some_and(|s| (s - after_size).abs() < 1.0));

    let (_handle2, view2) = open_app_with_session(
        cx,
        plan.launch,
        Session {
            view: plan.view,
            folder_layout: plan.folder_layout,
            tile_size: plan.tile_size,
            tile_crop: plan.tile_crop,
            ..Session::default()
        },
    );
    assert_eq!(read(cx, &view2, AppState::tile_crop), TileCrop::Fill);
    assert!((read(cx, &view2, AppState::tile_size) - after_size).abs() < 1.0);
}

#[gpui_kit::test]
fn folder_tiles_show_item_counts_and_hover_quick_select_checkboxes(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("sub/one.txt", "a"),
        ("sub/two.txt", "b"),
        ("readme.txt", "hello"),
    ]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let root_dir = node(cx, &view, "");
    let sub = node(cx, &view, "sub");
    let readme = node(cx, &view, "readme.txt");
    click(cx, handle, row(root_dir));
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Folder);

    // Folder tile displays its item count badge ("2 items") and checkbox is hidden at rest.
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find(("folder-count", sub.index())).label(),
            Some("2 items")
        );
        assert!(w.try_find(("tile-check", readme.index())).is_none());
    })
    .unwrap();

    // Hovering a tile reveals its quiet checkbox; clicking it checks the file
    // while keeping the user inside Folder view.
    cx.update_window(handle, |_, w, cx| {
        w.hover(("folder-entry", readme.index()), cx);
        w.render_frame(cx);
        assert!(w.find(("tile-check", readme.index())).visible());
        w.click(("tile-check", readme.index()), cx);
    })
    .unwrap();
    cx.run_until_parked();

    assert_eq!(read(cx, &view, AppState::selected_count), 1);
    assert_eq!(read(cx, &view, AppState::stage_view), StageView::Folder);
}

#[gpui_kit::test]
fn deep_breadcrumbs_collapse_middle_segments_into_navigable_overflow_menu(cx: &mut TestAppContext) {
    let (handle, view) = open_app(
        cx,
        tree(&[
            "workspace/crates/viewer/src/stage/deep-document.md",
            "workspace/README.md",
        ]),
    );
    let leaf = node(
        cx,
        &view,
        "workspace/crates/viewer/src/stage/deep-document.md",
    );
    let crates_dir = node(cx, &view, "workspace/crates");
    let stage_dir = node(cx, &view, "workspace/crates/viewer/src/stage");
    let root_dir = node(cx, &view, "workspace");

    // Expand down to the deep leaf and open it.
    for ancestor in [
        root_dir,
        crates_dir,
        node(cx, &view, "workspace/crates/viewer"),
        node(cx, &view, "workspace/crates/viewer/src"),
        stage_dir,
    ] {
        click(cx, handle, row(ancestor));
        press(cx, handle, "right");
    }
    click(cx, handle, row(leaf));

    // Root, `…` overflow button, and parent are visible without overlapping title-search/present.
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("breadcrumb-root").label(), Some("workspace"));
        assert!(w.find("breadcrumb-overflow").visible());
        assert_eq!(
            w.find("breadcrumb-overflow").label(),
            Some("Parent folders")
        );
        assert_eq!(w.find("breadcrumb-parent").label(), Some("stage"));
        let title = w.find("stage-title").bounds();
        let search = w.find("title-search").bounds();
        assert!(
            title.right() <= search.left(),
            "collapsed breadcrumbs must not overlap title-search ({:?} vs {:?})",
            title.right(),
            search.left()
        );
    })
    .unwrap();

    // Clicking `…` lists collapsed intermediate folders (`crates`, `viewer`, `src`) and navigates.
    click(cx, handle, "breadcrumb-overflow");
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let target = w
            .find_all_by_role(gpui_kit::Role::MenuItem)
            .into_iter()
            .find(|item| item.label() == Some("crates"))
            .expect("collapsed folder 'crates' in overflow menu")
            .bounds()
            .center();
        crate::click_without_frame(w, target, cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(current(cx, &view), Some(crates_dir));
}

fn dir_sbt_bytes(root: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(root) else {
        return 0;
    };
    let mut total = 0;
    for shard in entries.flatten() {
        let path = shard.path();
        if path.is_dir()
            && let Ok(files) = std::fs::read_dir(path)
        {
            for file in files.flatten() {
                if file.path().extension().and_then(|e| e.to_str()) == Some("sbt")
                    && let Ok(meta) = file.metadata()
                {
                    total += meta.len();
                }
            }
        }
    }
    total
}

#[gpui_kit::test]
fn thumbnail_disk_cache_persists_across_reopen_and_clears_from_index_settings(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..8 {
        write_png(dir.path(), &format!("pic-{i:02}.png"), 320, 240);
    }
    let search_dir = tempfile::tempdir().unwrap();
    let thumb_dir = tempfile::tempdir().unwrap();

    // First session: browse folder gallery and wait for thumbnails to populate disk cache.
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(search_dir.path().to_owned()),
            thumbnail_cache_dir: Some(thumb_dir.path().to_owned()),
            indexing_paused: true,
            ..Session::default()
        },
    );
    let root_dir = node(cx, &view, "");
    click(cx, handle, row(root_dir));
    for _ in 0..10 {
        cx.update_window(handle, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
        if cx.update(|cx| view.read(cx).gallery_probe(cx).thumbnails()) >= 8 {
            break;
        }
    }
    assert!(
        cx.update(|cx| view.read(cx).gallery_probe(cx).thumbnails()) >= 8,
        "first window should load all gallery thumbnails"
    );
    let pictures = cx.update(|cx| view.read(cx).gallery_probe(cx).bytes());
    assert!(
        dir_sbt_bytes(thumb_dir.path()) > 0,
        "disk thumbnail cache must hold .sbt files after browsing gallery"
    );

    // Second window (simulated restart with empty RAM cache) populates from the
    // same disk cache: nothing else can, with the pictures themselves damaged.
    for i in 0..8 {
        let path = dir.path().join(format!("pic-{i:02}.png"));
        let was = std::fs::metadata(&path).unwrap();
        std::fs::write(&path, vec![0; usize::try_from(was.len()).unwrap()]).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(was.modified().unwrap()).unwrap();
    }
    let (handle2, view2) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_owned()]),
        Session {
            search_dir: Some(search_dir.path().to_owned()),
            thumbnail_cache_dir: Some(thumb_dir.path().to_owned()),
            indexing_paused: true,
            ..Session::default()
        },
    );
    let root_dir2 = node(cx, &view2, "");
    click(cx, handle2, row(root_dir2));
    for _ in 0..10 {
        cx.update_window(handle2, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
        if cx.update(|cx| view2.read(cx).gallery_probe(cx).thumbnails()) >= 8 {
            break;
        }
    }
    assert!(
        cx.update(|cx| view2.read(cx).gallery_probe(cx).thumbnails()) >= 8,
        "reopened window should load all thumbnails cleanly from persistent cache"
    );
    // A damaged picture counts as a thumbnail too: its icon, of a few bytes.
    assert_eq!(
        cx.update(|cx| view2.read(cx).gallery_probe(cx).bytes()),
        pictures
    );

    // Open Index Settings and clear the thumbnail cache via AlertDialog confirmation.
    click(cx, handle2, "index-settings");
    for _ in 0..5 {
        cx.update_window(handle2, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    click(cx, handle2, "clear-thumbnails");
    click(cx, handle2, "ok");
    for _ in 0..10 {
        cx.update_window(handle2, |_, w, cx| w.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
        if dir_sbt_bytes(thumb_dir.path()) == 0 {
            break;
        }
    }
    assert_eq!(
        dir_sbt_bytes(thumb_dir.path()),
        0,
        "Clear Thumbnail Cache must empty the thumbnail cache directory"
    );
}
