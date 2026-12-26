use std::io::Cursor;
use std::path::Path;

use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use image::{ImageFormat, Rgb, RgbImage};
use viewer::keys::{CompareSelected, ExpandAll, OpenSearch, ToggleInspector, ToggleRelated};
use viewer::{Launch, Session};

use crate::{
    click, clipboard, dispatch, node_at, open_app_with_session, press, row, type_stage_search,
};

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFF_u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn png_chunk(kind: [u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&u32::try_from(data.len()).expect("len").to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(&kind);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    out
}

fn build_exif_le() -> Vec<u8> {
    let make = b"Leica\0";
    let model = b"Q3\0\0";
    let dt = b"2026:12:25 09:15:00\0";
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0x49, 0x49, 42, 0]);
    buf.extend_from_slice(&8_u32.to_le_bytes());

    let ifd0_count = 3_u16;
    buf.extend_from_slice(&ifd0_count.to_le_bytes());
    let exif_off = 8 + 2 + usize::from(ifd0_count) * 12 + 4;
    let exif_count = 4_u16;
    let data_start = exif_off + 2 + usize::from(exif_count) * 12 + 4;

    let make_off = u32::try_from(data_start).expect("off");
    let dt_off = make_off + u32::try_from(make.len()).expect("len");
    let exp_off = dt_off + u32::try_from(dt.len()).expect("len");
    let fnum_off = exp_off + 8;

    buf.extend_from_slice(&0x010F_u16.to_le_bytes());
    buf.extend_from_slice(&2_u16.to_le_bytes());
    buf.extend_from_slice(&u32::try_from(make.len()).expect("len").to_le_bytes());
    buf.extend_from_slice(&make_off.to_le_bytes());

    buf.extend_from_slice(&0x0110_u16.to_le_bytes());
    buf.extend_from_slice(&2_u16.to_le_bytes());
    buf.extend_from_slice(&3_u32.to_le_bytes());
    buf.extend_from_slice(model);

    buf.extend_from_slice(&0x8769_u16.to_le_bytes());
    buf.extend_from_slice(&4_u16.to_le_bytes());
    buf.extend_from_slice(&1_u32.to_le_bytes());
    buf.extend_from_slice(&u32::try_from(exif_off).expect("off").to_le_bytes());
    buf.extend_from_slice(&0_u32.to_le_bytes());

    buf.extend_from_slice(&exif_count.to_le_bytes());
    buf.extend_from_slice(&0x829A_u16.to_le_bytes());
    buf.extend_from_slice(&5_u16.to_le_bytes());
    buf.extend_from_slice(&1_u32.to_le_bytes());
    buf.extend_from_slice(&exp_off.to_le_bytes());

    buf.extend_from_slice(&0x829D_u16.to_le_bytes());
    buf.extend_from_slice(&5_u16.to_le_bytes());
    buf.extend_from_slice(&1_u32.to_le_bytes());
    buf.extend_from_slice(&fnum_off.to_le_bytes());

    buf.extend_from_slice(&0x8827_u16.to_le_bytes());
    buf.extend_from_slice(&3_u16.to_le_bytes());
    buf.extend_from_slice(&1_u32.to_le_bytes());
    buf.extend_from_slice(&200_u16.to_le_bytes());
    buf.extend_from_slice(&0_u16.to_le_bytes());

    buf.extend_from_slice(&0x9003_u16.to_le_bytes());
    buf.extend_from_slice(&2_u16.to_le_bytes());
    buf.extend_from_slice(&u32::try_from(dt.len()).expect("len").to_le_bytes());
    buf.extend_from_slice(&dt_off.to_le_bytes());
    buf.extend_from_slice(&0_u32.to_le_bytes());

    buf.extend_from_slice(make);
    buf.extend_from_slice(dt);
    buf.extend_from_slice(&1_u32.to_le_bytes());
    buf.extend_from_slice(&500_u32.to_le_bytes());
    buf.extend_from_slice(&17_u32.to_le_bytes());
    buf.extend_from_slice(&10_u32.to_le_bytes());
    buf
}

fn write_meta_png(path: &Path, keyword: &str, value: &str, with_exif: bool) {
    let mut base = Vec::new();
    let img = RgbImage::from_pixel(320, 200, Rgb([48, 92, 136]));
    img.write_to(&mut Cursor::new(&mut base), ImageFormat::Png)
        .expect("encode png");
    let iend = base.len() - 12;
    let mut payload = Vec::new();
    payload.extend_from_slice(keyword.as_bytes());
    payload.push(0);
    payload.extend_from_slice(value.as_bytes());
    let text_chunk = png_chunk(*b"tEXt", &payload);
    let mut out = Vec::with_capacity(base.len() + text_chunk.len() + 256);
    out.extend_from_slice(&base[..iend]);
    out.extend_from_slice(&text_chunk);
    if with_exif {
        let exif = build_exif_le();
        out.extend_from_slice(&png_chunk(*b"eXIf", &exif));
    }
    out.extend_from_slice(&base[iend..]);
    std::fs::write(path, out).expect("write png");
}

#[gpui_kit::test]
fn cmd_i_toggles_floating_inspector_with_zero_layout_shift_and_copies_ai_prompt(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    let a1111_path = root.join("cathedral.png");
    let comfy_path = root.join("samurai.png");

    write_meta_png(
        &a1111_path,
        "parameters",
        "sunlit obsidian cathedral, volumetric haze\nNegative prompt: blurry, lowres\nSteps: 28, Sampler: Euler a, CFG scale: 7, Seed: 424242, Model: flux1-dev",
        true,
    );
    write_meta_png(
        &comfy_path,
        "prompt",
        r#"{"3":{"class_type":"KSampler","inputs":{"steps":20,"cfg":6.5,"sampler_name":"euler","seed":999,"positive":["6",0]}},"6":{"class_type":"CLIPTextEncode","inputs":{"text":"crimson temple in winter fog"}}}"#,
        false,
    );

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root]),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );
    dispatch(cx, handle, ExpandAll);

    let first = node_at(cx, &view, &a1111_path);
    click(cx, handle, row(first));
    cx.run_until_parked();

    let stage_bounds_before = cx
        .update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("stage-inspector").is_none());
            assert_eq!(w.find("inspector-toggle").label(), Some("Show Inspector"));
            w.find("stage").bounds()
        })
        .unwrap();

    dispatch(cx, handle, ToggleInspector);
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("stage").bounds(), stage_bounds_before);
        assert_eq!(w.find("inspector-toggle").label(), Some("Hide Inspector"));
        assert_eq!(w.find("inspector-close").label(), Some("Hide Inspector"));
        assert!(w.find("stage-inspector").visible());
        assert_eq!(w.find("inspector-title").label(), Some("cathedral.png"));
        assert_eq!(
            w.find("inspector-prompt").label(),
            Some("sunlit obsidian cathedral, volumetric haze")
        );
        assert_eq!(
            w.find("inspector-negative-prompt").label(),
            Some("blurry, lowres")
        );
        assert!(w.find("inspector-camera").visible());
    })
    .unwrap();

    click(cx, handle, "inspector-copy-prompt");
    assert_eq!(
        clipboard(cx).as_deref(),
        Some("sunlit obsidian cathedral, volumetric haze")
    );

    dispatch(cx, handle, ToggleRelated);
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let insp = w.find("stage-inspector").bounds();
        let rail = w.find("stage-related-rail").bounds();
        assert!(insp.right() <= rail.left());
    })
    .unwrap();
    dispatch(cx, handle, ToggleRelated);
    cx.run_until_parked();

    let second = node_at(cx, &view, &comfy_path);
    click(cx, handle, row(second));
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("inspector-title").label(), Some("samurai.png"));
        assert_eq!(
            w.find("inspector-prompt").label(),
            Some("crimson temple in winter fog")
        );
    })
    .unwrap();

    click(cx, handle, "inspector-close");
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-inspector").is_none());
        assert_eq!(w.find("inspector-toggle").label(), Some("Show Inspector"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn inspector_tracks_active_compare_pane_and_fts_finds_embedded_png_prompt(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let root = explorer::canonical(dir.path()).unwrap();
    let first_path = root.join("img_0001.png");
    let second_path = root.join("img_0002.png");

    write_meta_png(
        &first_path,
        "parameters",
        "bioluminescent jellyfish lantern, deep abyss\nSteps: 24, Sampler: DPM++ 2M, Seed: 10101, Model: sdxl-turbo",
        false,
    );
    write_meta_png(
        &second_path,
        "parameters",
        "alpine observatory under aurora borealis\nSteps: 32, Sampler: Euler, Seed: 20202, Model: flux1-dev",
        false,
    );

    let store = tempfile::tempdir().unwrap();
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![root]),
        Session {
            search_dir: Some(store.path().to_owned()),
            indexing_paused: true,
            ..Session::default()
        },
    );
    dispatch(cx, handle, ExpandAll);

    for path in [&first_path, &second_path] {
        let id = node_at(cx, &view, path);
        cx.update_window(handle, |_, w, cx| {
            w.render_frame(cx);
            w.within(row(id)).click("check", cx);
        })
        .unwrap();
    }
    cx.run_until_parked();

    dispatch(cx, handle, CompareSelected);
    dispatch(cx, handle, ToggleInspector);
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("inspector-title").label(), Some("img_0001.png"));
        assert_eq!(
            w.find("inspector-prompt").label(),
            Some("bioluminescent jellyfish lantern, deep abyss")
        );
    })
    .unwrap();

    press(cx, handle, "right");
    cx.run_until_parked();

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("inspector-title").label(), Some("img_0002.png"));
        assert_eq!(
            w.find("inspector-prompt").label(),
            Some("alpine observatory under aurora borealis")
        );
    })
    .unwrap();

    dispatch(cx, handle, OpenSearch);
    type_stage_search(cx, handle, "bioluminescent jellyfish");

    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("1 match"));
        assert_eq!(w.find(("search-hit", 0usize)).label(), Some("img_0001.png"));
    })
    .unwrap();
}
