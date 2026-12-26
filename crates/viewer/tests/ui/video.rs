//! UI integration tests for Video classification, Stage Video Preview Player,
//! cached hover-scrubbing contact-strip tiles, and Stage Search Video pill (`ENG-17`).

use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use explorer::KindFilter;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, ElementId, InputEvent as _, TestAppContext};
use image::{Rgb, RgbImage};
use viewer::keys::{ToggleAudioLoop, ToggleAudioMute};
use viewer::{AppState, Launch, Session};

use crate::{click, dispatch, node, open_app_with_session, press, read, refresh, row, walk_files};

/// Writes a valid pure-Rust Matroska (`.mkv`) fixture with JPEG-encoded video
/// frames and an optional 16 kHz mono PCM audio track so tests run cleanly on
/// every platform with zero external `ffmpeg` dependency.
fn write_sample_mkv(path: &Path, frames: &[(u64, [u8; 3])], with_audio: bool) {
    use image::codecs::jpeg::JpegEncoder;

    let (width, height) = (160u32, 90u32);
    let step_ms = if frames.len() > 1 {
        frames[1].0.saturating_sub(frames[0].0).max(500)
    } else {
        1_000
    };
    let duration_ms = frames.last().map_or(0, |(ts, _)| *ts) + step_ms;

    let jpegs: Vec<(u64, Vec<u8>)> = frames
        .iter()
        .map(|&(ts, rgb)| {
            let img = RgbImage::from_pixel(width, height, Rgb(rgb));
            let mut buf = Cursor::new(Vec::new());
            JpegEncoder::new_with_quality(&mut buf, 80)
                .encode_image(&img)
                .expect("encode test video frame");
            (ts, buf.into_inner())
        })
        .collect();

    let mut ebml_body = Vec::new();
    ebml_uint(&mut ebml_body, &[0x42, 0x86], 1);
    ebml_uint(&mut ebml_body, &[0x42, 0xF7], 1);
    ebml_uint(&mut ebml_body, &[0x42, 0xF2], 4);
    ebml_uint(&mut ebml_body, &[0x42, 0xF3], 8);
    ebml_bytes(&mut ebml_body, &[0x42, 0x82], b"matroska");
    ebml_uint(&mut ebml_body, &[0x42, 0x87], 4);
    ebml_uint(&mut ebml_body, &[0x42, 0x85], 2);

    let mut info_body = Vec::new();
    ebml_uint(&mut info_body, &[0x2A, 0xD7, 0xB1], 1_000_000);
    #[expect(clippy::cast_precision_loss, reason = "test fixture duration in ms")]
    ebml_f64(&mut info_body, &[0x44, 0x89], duration_ms as f64);
    ebml_bytes(&mut info_body, &[0x4D, 0x80], b"strikebrain");
    ebml_bytes(&mut info_body, &[0x57, 0x41], b"strikebrain");

    let mut video_settings = Vec::new();
    ebml_uint(&mut video_settings, &[0xB0], u64::from(width));
    ebml_uint(&mut video_settings, &[0xBA], u64::from(height));

    let mut video_track = Vec::new();
    ebml_uint(&mut video_track, &[0xD7], 1);
    ebml_uint(&mut video_track, &[0x73, 0xC5], 1);
    ebml_uint(&mut video_track, &[0x83], 1);
    ebml_bytes(&mut video_track, &[0x86], b"V_MJPEG");
    ebml_element(&mut video_track, &[0xE0], &video_settings);

    let mut tracks_body = Vec::new();
    ebml_element(&mut tracks_body, &[0xAE], &video_track);

    if with_audio {
        let mut audio_settings = Vec::new();
        ebml_f64(&mut audio_settings, &[0xB5], 16_000.0);
        ebml_uint(&mut audio_settings, &[0x9F], 1);
        ebml_uint(&mut audio_settings, &[0x62, 0x64], 16);

        let mut audio_track = Vec::new();
        ebml_uint(&mut audio_track, &[0xD7], 2);
        ebml_uint(&mut audio_track, &[0x73, 0xC5], 2);
        ebml_uint(&mut audio_track, &[0x83], 2);
        ebml_bytes(&mut audio_track, &[0x86], b"A_PCM/INT/LIT");
        ebml_element(&mut audio_track, &[0xE1], &audio_settings);
        ebml_element(&mut tracks_body, &[0xAE], &audio_track);
    }

    let mut cluster = Vec::new();
    ebml_uint(&mut cluster, &[0xE7], 0);
    for (ts, jpeg) in &jpegs {
        let rel = i16::try_from(*ts).unwrap_or(0);
        let mut block = Vec::with_capacity(4 + jpeg.len());
        block.push(0x81);
        block.extend_from_slice(&rel.to_be_bytes());
        block.push(0x80);
        block.extend_from_slice(jpeg);
        ebml_bytes(&mut cluster, &[0xA3], &block);
    }
    if with_audio {
        // 500 ms of 16 kHz mono 440 Hz tone in five 100 ms blocks.
        for block_idx in 0..5i16 {
            let rel = block_idx * 100;
            let mut block = Vec::with_capacity(4 + 3200);
            block.push(0x82);
            block.extend_from_slice(&rel.to_be_bytes());
            block.push(0x80);
            for i in 0..1600usize {
                #[expect(
                    clippy::cast_precision_loss,
                    clippy::cast_possible_truncation,
                    reason = "test audio tone"
                )]
                let s =
                    ((std::f32::consts::TAU * 440.0 * i as f32 / 16_000.0).sin() * 12_000.0) as i16;
                block.extend_from_slice(&s.to_le_bytes());
            }
            ebml_bytes(&mut cluster, &[0xA3], &block);
        }
    }

    let mut seg_body = Vec::new();
    ebml_element(&mut seg_body, &[0x15, 0x49, 0xA9, 0x66], &info_body);
    ebml_element(&mut seg_body, &[0x16, 0x54, 0xAE, 0x6B], &tracks_body);
    ebml_element(&mut seg_body, &[0x1F, 0x43, 0xB6, 0x75], &cluster);

    let mut out = Vec::new();
    ebml_element(&mut out, &[0x1A, 0x45, 0xDF, 0xA3], &ebml_body);
    ebml_element(&mut out, &[0x18, 0x53, 0x80, 0x67], &seg_body);
    std::fs::write(path, out).expect("write mkv fixture");
}

fn ebml_vint_size(out: &mut Vec<u8>, len: usize) {
    let val = len as u64;
    if val < 0x7F {
        out.push(0x80 | u8::try_from(val).expect("val < 127"));
    } else if val < 0x3FFF {
        let v = 0x4000 | u16::try_from(val).expect("val < 16383");
        out.extend_from_slice(&v.to_be_bytes());
    } else {
        let v = 0x0020_0000 | u32::try_from(val).expect("val fits 3-byte vint");
        let b = v.to_be_bytes();
        out.extend_from_slice(&b[1..4]);
    }
}

fn ebml_element(out: &mut Vec<u8>, id: &[u8], payload: &[u8]) {
    out.extend_from_slice(id);
    ebml_vint_size(out, payload.len());
    out.extend_from_slice(payload);
}

fn ebml_bytes(out: &mut Vec<u8>, id: &[u8], data: &[u8]) {
    ebml_element(out, id, data);
}

fn ebml_uint(out: &mut Vec<u8>, id: &[u8], val: u64) {
    let raw = val.to_be_bytes();
    let first_nz = raw.iter().position(|&b| b != 0).unwrap_or(7);
    ebml_element(out, id, &raw[first_nz..]);
}

fn ebml_f64(out: &mut Vec<u8>, id: &[u8], val: f64) {
    ebml_element(out, id, &val.to_be_bytes());
}

#[gpui_kit::test]
fn video_opens_stage_preview_player_with_specs_scrubbing_and_transport_controls(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let reel = dir.path().join("studio_reel.mkv");
    let note = dir.path().join("shotlist.md");
    write_sample_mkv(
        &reel,
        &[
            (0, [220, 45, 45]),
            (1_000, [45, 200, 75]),
            (2_000, [45, 80, 225]),
            (3_000, [230, 195, 45]),
        ],
        true,
    );
    std::fs::write(&note, "Studio shotlist notes.\n").unwrap();

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );

    let reel_id = node(cx, &view, "studio_reel.mkv");
    click(cx, handle, row(reel_id));
    cx.run_until_parked();

    // Stage renders video preview player with resolution, codec, and audio badge.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-video").is_some());
        assert!(window.try_find("video-frame").is_some());
        assert!(window.try_find("video-timeline").is_some());
        let specs_el = window.find("video-specs");
        let specs = specs_el.label().unwrap_or_default();
        assert!(specs.contains("160 × 90"), "expected resolution in {specs}");
        assert!(specs.contains("MJPEG"), "expected codec in {specs}");
    })
    .unwrap();

    let probe = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert_eq!(probe.video_frames(), 4);
    assert_eq!(probe.video_duration_ms(), 4_000);
    assert!(!probe.video_playing());

    // Space starts playback; Space again pauses.
    click(cx, handle, "stage");
    press(cx, handle, "space");
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .video_playing()
    );
    press(cx, handle, "space");
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .video_playing()
    );

    // Mute shortcut toggles cleanly when audio track is present.
    dispatch(cx, handle, ToggleAudioMute);
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_muted()
    );

    // Clicking midpoint on the timeline scrubs playhead near 2,000 ms.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let bounds = window.find("video-timeline").bounds();
        let mid = gpui_kit::point(bounds.size.width * 0.5, bounds.size.height * 0.5);
        window.click_at("video-timeline", mid, cx);
    })
    .unwrap();
    let pos = cx
        .read_entity(&view, viewer::AppView::stage_probe)
        .video_position_ms();
    assert!(
        (1_600..=2_400).contains(&pos),
        "expected timeline scrub near 2000 ms, got {pos} ms"
    );

    // Stop resets playhead to 0.
    click(cx, handle, "video-stop");
    let stopped = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert!(!stopped.video_playing());
    assert_eq!(stopped.video_position_ms(), 0);
}

#[gpui_kit::test]
fn video_kind_filter_folder_contact_strip_and_stage_search_video_pill(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("launch_trailer.mkv");
    let note = dir.path().join("launch_notes.md");
    write_sample_mkv(
        &clip,
        &[
            (0, [215, 55, 55]),
            (1_000, [55, 200, 85]),
            (2_000, [55, 85, 220]),
        ],
        false,
    );
    std::fs::write(&note, "Launch trailer storyboard.\n").unwrap();

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session {
            thumbnail_cache_dir: Some(cache_dir.path().to_path_buf()),
            ..Session::default()
        },
    );

    // Sidebar Video kind filter (index 3) shows only the video file.
    cx.update_window(handle, |_, window, cx| {
        window.within("kind").click(ElementId::from(3usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(read(cx, &view, AppState::kind), KindFilter::Video);
    let visible: Vec<String> = cx.read_entity(&view, |v, cx| {
        let state = v.state().read(cx);
        let explorer = state.explorer().unwrap();
        explorer
            .rows()
            .iter()
            .filter(|&&id| explorer.tree().is_file(id))
            .map(|&id| explorer.tree().name(id).to_owned())
            .collect()
    });
    assert_eq!(visible, ["launch_trailer.mkv"]);

    // Open root folder gallery: cached video contact-strip tile renders cleanly.
    let root_id = read(cx, &view, |s| s.explorer().unwrap().rows()[0].index());
    click(cx, handle, ("row", root_id));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("tile-video").is_some(),
            "expected video contact-strip tile in folder gallery"
        );
    })
    .unwrap();

    // Persistent disk cache stored multi-frame video strip entries.
    assert!(
        !walk_files(cache_dir.path()).is_empty(),
        "expected cached video strip entries in disk cache"
    );

    // Stage Search `launch` with Video pill (index 3) filters down to the clip
    // and opens the Stage Video Preview Player when clicked.
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.press("secondary-k", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.click("stage-search-input", cx);
        w.input("launch", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
        w.within("search-kind").click(ElementId::from(3usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("1 match"));
        assert_eq!(
            w.find(("search-hit", 0usize)).label(),
            Some("launch_trailer.mkv")
        );
        w.click(("search-hit", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-video").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn stage_video_player_find_similar_seeds_stage_search(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("launch_trailer.mkv");
    write_sample_mkv(&clip, &[(0, [215, 55, 55]), (1_000, [55, 200, 85])], false);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );
    let clip_id = node(cx, &view, "launch_trailer.mkv");
    click(cx, handle, row(clip_id));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-video").is_some());
        w.click("stage-find-similar", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(
            w.find("search-seed-chip").label(),
            Some("Similar to: launch_trailer.mkv")
        );
    })
    .unwrap();

    // Esc clears seed chip, second Esc returns to the unchanged video file:
    // Stage Video Preview Player must reload cleanly instead of showing blank.
    press(cx, handle, "escape");
    press(cx, handle, "escape");
    assert!(!read(cx, &view, AppState::shows_search));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find("video-frame").is_some(),
            "video player must reload after returning from Search"
        );
    })
    .unwrap();
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .video_frames()
            >= 2
    );
}

#[gpui_kit::test]
fn video_player_continues_silently_after_shorter_audio_track_ends(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("loop_sample.wav");
    let clip = dir.path().join("short_audio_long_video.mkv");
    // Write a short WAV so we can enable the shared audio Loop toggle first.
    let pcm_bytes: Vec<u8> = vec![0u8; 3200];
    let mut wav_bytes = Vec::new();
    wav_bytes.extend_from_slice(b"RIFF");
    wav_bytes.extend_from_slice(&(36u32 + 3200u32).to_le_bytes());
    wav_bytes.extend_from_slice(b"WAVEfmt ");
    wav_bytes.extend_from_slice(&16u32.to_le_bytes());
    wav_bytes.extend_from_slice(&1u16.to_le_bytes());
    wav_bytes.extend_from_slice(&1u16.to_le_bytes());
    wav_bytes.extend_from_slice(&16_000u32.to_le_bytes());
    wav_bytes.extend_from_slice(&32_000u32.to_le_bytes());
    wav_bytes.extend_from_slice(&2u16.to_le_bytes());
    wav_bytes.extend_from_slice(&16u16.to_le_bytes());
    wav_bytes.extend_from_slice(b"data");
    wav_bytes.extend_from_slice(&3200u32.to_le_bytes());
    wav_bytes.extend_from_slice(&pcm_bytes);
    std::fs::write(&wav, wav_bytes).unwrap();

    // 4-second video with a 500 ms embedded audio track.
    write_sample_mkv(
        &clip,
        &[
            (0, [220, 60, 60]),
            (1_000, [60, 200, 80]),
            (2_000, [60, 90, 220]),
            (3_000, [220, 200, 60]),
        ],
        true,
    );
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );

    // Enable Loop in the audio player first; video playback must NOT inherit it,
    // while the audio player's Loop preference remains preserved.
    let wav_id = node(cx, &view, "loop_sample.wav");
    click(cx, handle, row(wav_id));
    click(cx, handle, "audio-loop-toggle");
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_looping()
    );

    let clip_id = node(cx, &view, "short_audio_long_video.mkv");
    click(cx, handle, row(clip_id));

    // Start playing from 0 ms (audio track ends at 500 ms; video runs to 4,000 ms).
    click(cx, handle, "video-play-toggle");
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .video_playing()
    );

    // Past the end of the audio, at 500 ms: the video neither loops it nor stops.
    // The playhead looks at the audio on a tick, so on the way there.
    for _ in 0..6 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }
    let probe = cx.read_entity(&view, viewer::AppView::stage_probe);
    let position = probe.video_position_ms();
    assert!((501..=600).contains(&position), "at {position} ms");
    assert!(probe.video_playing(), "the video plays on in silence");
    assert!(probe.audio_looping(), "the audio player's Loop stays on");

    // Explicit pause still pauses cleanly after the handoff.
    click(cx, handle, "video-play-toggle");
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .video_playing()
    );
}

#[gpui_kit::test]
fn a_video_that_changes_on_disk_goes_on_from_where_it_was(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("clip.mkv");
    let seconds = [0, 1_000, 2_000, 3_000].map(|ms| (ms, [60, 90, 220]));
    write_sample_mkv(&clip, &seconds, true);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );
    let id = node(cx, &view, "clip.mkv");
    click(cx, handle, row(id));
    click(cx, handle, "video-play-toggle");
    let after = |cx: &mut TestAppContext, frames: usize| {
        write_sample_mkv(&clip, &seconds[..frames], true);
        refresh(cx, &view);
        let probe = cx.read_entity(&view, viewer::AppView::stage_probe);
        assert_eq!(probe.video_frames(), frames, "it was read again");
        (probe.video_playing(), probe.video_position_ms())
    };
    cx.executor().advance_clock(Duration::from_millis(300));
    assert_eq!(after(cx, 3), (true, 300));
    click(cx, handle, "video-play-toggle");
    assert_eq!(after(cx, 2), (false, 300));
}

#[gpui_kit::test]
fn switching_from_playing_audio_video_to_silent_video_stops_previous_soundtrack(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let with_sound = dir.path().join("a_with_sound.mkv");
    let silent = dir.path().join("b_silent.mkv");
    write_sample_mkv(
        &with_sound,
        &[(0, [220, 60, 60]), (1_000, [60, 200, 80])],
        true,
    );
    write_sample_mkv(
        &silent,
        &[(0, [60, 90, 220]), (1_000, [220, 200, 60])],
        false,
    );

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );
    let sound_id = node(cx, &view, "a_with_sound.mkv");
    let silent_id = node(cx, &view, "b_silent.mkv");

    click(cx, handle, row(sound_id));
    click(cx, handle, "video-play-toggle");
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_engine_playing(),
        "first video soundtrack should be playing"
    );

    // Switching directly to a silent video must stop the previous video's soundtrack.
    click(cx, handle, row(silent_id));
    let probe = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert!(
        !probe.audio_engine_playing(),
        "previous video soundtrack must stop when switching to a silent video"
    );
    assert!(!probe.video_playing());
}

#[gpui_kit::test]
fn file_drag_across_timeline_does_not_seek_while_press_and_drag_scrubs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("clip.mkv");
    write_sample_mkv(
        &clip,
        &[
            (0, [200, 60, 60]),
            (1_000, [60, 200, 80]),
            (2_000, [60, 90, 220]),
            (3_000, [220, 200, 60]),
        ],
        false,
    );

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );
    let clip_id = node(cx, &view, "clip.mkv");
    click(cx, handle, row(clip_id));

    // Seek to midpoint (~2,000 ms).
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let bounds = w.find("video-timeline").bounds();
        let mid = gpui_kit::point(bounds.size.width * 0.5, bounds.size.height * 0.5);
        w.click_at("video-timeline", mid, cx);
    })
    .unwrap();
    let before = cx
        .read_entity(&view, viewer::AppView::stage_probe)
        .video_position_ms();
    assert!((1_600..=2_400).contains(&before));

    // Drag a file across 25% and 75% of the video timeline: position must stay untouched (STR-58).
    let dragged = crate::folder(&[("other.txt", "hi")]);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let bounds = w.find("video-timeline").bounds();
        let p25 = gpui_kit::point(
            bounds.origin.x + bounds.size.width * 0.25,
            bounds.origin.y + bounds.size.height * 0.5,
        );
        let p75 = gpui_kit::point(
            bounds.origin.x + bounds.size.width * 0.75,
            bounds.origin.y + bounds.size.height * 0.5,
        );
        let paths = gpui_kit::ExternalPaths([dragged.path().to_owned()].into_iter().collect());
        w.dispatch_event(
            gpui_kit::FileDropEvent::Entered {
                position: p25,
                paths,
            }
            .to_platform_input(),
            cx,
        );
        w.render_frame(cx);
        w.dispatch_event(
            gpui_kit::FileDropEvent::Pending { position: p75 }.to_platform_input(),
            cx,
        );
        w.render_frame(cx);
        w.dispatch_event(gpui_kit::FileDropEvent::Exited.to_platform_input(), cx);
        w.render_frame(cx);
    })
    .unwrap();
    assert_eq!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .video_position_ms(),
        before,
        "dragging a file across the video timeline must not seek playback"
    );

    // Direct press-and-drag on the timeline still scrubs to ~75% (~3,000 ms).
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let bounds = w.find("video-timeline").bounds();
        let p25 = gpui_kit::point(
            bounds.origin.x + bounds.size.width * 0.25,
            bounds.origin.y + bounds.size.height * 0.5,
        );
        let p75 = gpui_kit::point(
            bounds.origin.x + bounds.size.width * 0.75,
            bounds.origin.y + bounds.size.height * 0.5,
        );
        w.drag(p25, p75, cx);
    })
    .unwrap();
    let scrubbed = cx
        .read_entity(&view, viewer::AppView::stage_probe)
        .video_position_ms();
    assert!(
        (2_600..=3_400).contains(&scrubbed),
        "press and drag on timeline should scrub near 3000 ms, got {scrubbed} ms"
    );
}

#[gpui_kit::test]
fn video_loop_button_and_shortcut_wrap_playback_independently_of_audio_loop(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let clip = dir.path().join("loop_clip.mkv");
    write_sample_mkv(&clip, &[(0, [220, 60, 60]), (500, [60, 200, 80])], false);

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );
    let clip_id = node(cx, &view, "loop_clip.mkv");
    click(cx, handle, row(clip_id));

    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .video_looping()
    );
    click(cx, handle, "video-loop-toggle");
    let probe = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert!(probe.video_looping());
    assert!(!probe.audio_looping());

    click(cx, handle, "video-play-toggle");
    for _ in 0..12 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }
    let looping = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert!(
        looping.video_playing(),
        "video loop should restart playback past the end"
    );
    assert!(
        looping.video_position_ms() < looping.video_duration_ms(),
        "wrapped playhead should be inside duration, got {} / {}",
        looping.video_position_ms(),
        looping.video_duration_ms()
    );

    click(cx, handle, "stage");
    dispatch(cx, handle, ToggleAudioLoop);
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .video_looping()
    );
    for _ in 0..15 {
        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
    }
    let stopped = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert!(
        !stopped.video_playing(),
        "video should stop at duration once Loop is toggled off"
    );
}
