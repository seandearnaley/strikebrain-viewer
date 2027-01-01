//! UI integration tests for Audio decoding, the Stage Waveform Player,
//! zero-friction sample library auditioning, and cached waveform tiles (`ENG-15`).

use std::f32::consts::PI;
use std::path::Path;
use std::time::Duration;

use explorer::KindFilter;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, InputEvent as _, TestAppContext};
use viewer::keys::{FocusNext, FocusPrevious, ToggleAudioLoop, ToggleAudioMute};
use viewer::{AppState, FolderLayout, Launch, Session};

use crate::{click, dispatch, node, open_app_with_session, press, read, refresh, row, walk_files};

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "synthetic test WAV generation"
)]
pub(crate) fn write_sample_wav(
    path: &Path,
    sample_rate: u32,
    duration_ms: u32,
    freq_hz: f32,
    acid_bpm: Option<f32>,
    smpl_loop: Option<(u32, u32)>,
) {
    let frames = (u64::from(sample_rate) * u64::from(duration_ms) / 1000) as usize;
    let samples: Vec<i16> = (0..frames)
        .map(|i| {
            let t = i as f32 / sample_rate as f32;
            let env = (-t * 4.5).exp();
            ((2.0 * PI * freq_hz * t).sin() * env * 28_000.0) as i16
        })
        .collect();
    let data_bytes = (samples.len() * 2) as u32;
    let byte_rate = sample_rate * 2;

    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    body.extend_from_slice(b"fmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&byte_rate.to_le_bytes());
    body.extend_from_slice(&2u16.to_le_bytes());
    body.extend_from_slice(&16u16.to_le_bytes());

    if let Some(bpm) = acid_bpm {
        body.extend_from_slice(b"acid");
        body.extend_from_slice(&24u32.to_le_bytes());
        body.extend_from_slice(&[0u8; 20]);
        body.extend_from_slice(&bpm.to_le_bytes());
    }
    if let Some((start, end)) = smpl_loop {
        body.extend_from_slice(b"smpl");
        body.extend_from_slice(&60u32.to_le_bytes());
        body.extend_from_slice(&[0u8; 28]);
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&start.to_le_bytes());
        body.extend_from_slice(&end.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
        body.extend_from_slice(&0u32.to_le_bytes());
    }

    body.extend_from_slice(b"data");
    body.extend_from_slice(&data_bytes.to_le_bytes());
    for s in samples {
        body.extend_from_slice(&s.to_le_bytes());
    }

    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    std::fs::write(path, out).expect("write wav fixture");
}

#[gpui_kit::test]
fn audio_file_opens_stage_waveform_player_with_specs_metadata_and_transport_controls(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let kick = dir.path().join("808_Kick_Fm.wav");
    let snare = dir.path().join("Snare_124bpm_Dm.wav");
    let notes = dir.path().join("z_notes.txt");
    write_sample_wav(&kick, 48_000, 800, 62.0, Some(128.0), Some((2000, 32_000)));
    write_sample_wav(&snare, 44_100, 400, 220.0, None, None);
    std::fs::write(&notes, "session notes\n").unwrap();

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );

    // Open the WAV file from the sidebar tree.
    let kick_id = node(cx, &view, "808_Kick_Fm.wav");
    click(cx, handle, row(kick_id));
    cx.run_until_parked();

    // Stage renders waveform player, specs, BPM, Key, and RIFF smpl Loop badge.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("stage-audio").is_some());
        assert!(window.try_find("audio-waveform").is_some());
        assert_eq!(window.find("audio-bpm").label(), Some("128 BPM"));
        assert_eq!(window.find("audio-key").label(), Some("Fm"));
        assert!(window.try_find("audio-smpl-loop").is_some());
        let specs_el = window.find("audio-specs");
        let specs = specs_el.label().unwrap_or_default();
        assert!(specs.contains("48 kHz"), "expected sample rate in {specs}");
        assert!(specs.contains("16-bit"), "expected bit depth in {specs}");
        assert!(specs.contains("Mono"), "expected channels in {specs}");
    })
    .unwrap();

    // Auto-audition starts playing immediately upon opening.
    let probe = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert!(probe.audio_auto_audition());
    assert!(probe.audio_playing());
    assert_eq!(probe.audio_duration_ms(), 800);

    // Space in Stage pauses, Space again resumes.
    click(cx, handle, "stage");
    press(cx, handle, "space");
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_playing()
    );
    press(cx, handle, "space");
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_playing()
    );

    // Loop (L) and Mute (M) toggle cleanly.
    dispatch(cx, handle, ToggleAudioLoop);
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_looping()
    );
    dispatch(cx, handle, ToggleAudioMute);
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_muted()
    );

    press(cx, handle, "space");
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_playing()
    );

    // Clicking the waveform seeks smoothly.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let bounds = window.find("audio-waveform").bounds();
        let mid = gpui_kit::point(bounds.size.width * 0.5, bounds.size.height * 0.5);
        window.click_at("audio-waveform", mid, cx);
    })
    .unwrap();
    let pos = cx
        .read_entity(&view, viewer::AppView::stage_probe)
        .audio_position_ms();
    assert_eq!(pos, 400, "the middle of 800 ms");

    // Resume, then click Stop to verify it pauses playback and resets playhead to 0.
    press(cx, handle, "space");
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_playing()
    );
    click(cx, handle, "audio-stop");
    let stopped = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert!(!stopped.audio_playing());
    assert_eq!(stopped.audio_position_ms(), 0);
}

#[gpui_kit::test]
fn a_slice_of_a_long_recording_is_kept_and_a_slip_of_the_hand_is_not(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let hours = dir.path().join("two_hours.wav");
    write_sample_wav(&hours, 200, 7_200_000, 50.0, None, None);
    let folders = Launch::Folders(vec![dir.path().to_path_buf()]);
    let (handle, view) = open_app_with_session(cx, folders, Session::default());
    let id = node(cx, &view, "two_hours.wav");
    click(cx, handle, row(id));
    cx.run_until_parked();
    for (seconds, kept) in [(20.0, true), (0.1, false)] {
        click(cx, handle, "audio-slice-toggle");
        cx.update_window(handle, |_, window, cx| {
            let waveform = window.find("audio-waveform").bounds();
            let from = waveform.center();
            let along = (waveform.size.width - gpui_kit::px(28.)) * (seconds / 7_200.0);
            window.drag(from, from + gpui_kit::point(along, gpui_kit::px(0.)), cx);
            window.render_frame(cx);
            let found = window.try_find("audio-slice-search").is_some();
            assert_eq!(found, kept, "{seconds} s");
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn stepping_on_and_straight_back_plays_the_sample_again(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a_kick.wav", "b_snare.wav"] {
        write_sample_wav(&dir.path().join(name), 48_000, 800, 62.0, None, None);
    }
    let folders = Launch::Folders(vec![dir.path().to_path_buf()]);
    let (handle, view) = open_app_with_session(cx, folders, Session::default());
    let kick = node(cx, &view, "a_kick.wav");
    click(cx, handle, row(kick));
    cx.run_until_parked();
    let playing = |cx: &mut TestAppContext| {
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_playing()
    };
    assert!(playing(cx));
    let on_and_back = |cx: &mut TestAppContext| {
        let keys: [Box<dyn gpui_kit::Action>; 2] = [Box::new(FocusNext), Box::new(FocusPrevious)];
        for key in keys {
            cx.update_window(handle, |_, window, cx| window.dispatch_action(key, cx))
                .unwrap();
        }
        cx.run_until_parked();
    };
    on_and_back(cx);
    assert!(playing(cx));

    click(cx, handle, "audio-auto-audition");
    on_and_back(cx);
    assert!(!playing(cx));
}

#[gpui_kit::test]
fn stepping_back_to_a_sample_that_changed_on_disk_plays_it(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kick = dir.path().join("a_kick.wav");
    for name in ["a_kick.wav", "b_snare.wav"] {
        write_sample_wav(&dir.path().join(name), 48_000, 800, 62.0, None, None);
    }
    let folders = Launch::Folders(vec![dir.path().to_path_buf()]);
    let (handle, view) = open_app_with_session(cx, folders, Session::default());
    let id = node(cx, &view, "a_kick.wav");
    click(cx, handle, row(id));
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(FocusNext), cx);
    })
    .unwrap();
    write_sample_wav(&kick, 48_000, 600, 62.0, None, None);
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(Box::new(FocusPrevious), cx);
    })
    .unwrap();
    cx.run_until_parked();
    let probe = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert_eq!(probe.audio_duration_ms(), 600, "it was read again");
    assert!(probe.audio_playing());
}

#[gpui_kit::test]
fn stepping_through_samples_auto_auditions_and_audio_kind_filter_narrows_tree(
    cx: &mut TestAppContext,
) {
    let dir = tempfile::tempdir().unwrap();
    let kick = dir.path().join("808_Kick_Fm.wav");
    let snare = dir.path().join("Snare_124bpm_Dm.wav");
    let notes = dir.path().join("z_notes.txt");
    write_sample_wav(&kick, 48_000, 800, 62.0, Some(128.0), None);
    write_sample_wav(&snare, 44_100, 400, 220.0, None, None);
    std::fs::write(&notes, "session notes\n").unwrap();

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );

    // Stepping to the next sample auditions immediately with Auto-Audition on.
    let kick_id = node(cx, &view, "808_Kick_Fm.wav");
    click(cx, handle, row(kick_id));
    dispatch(cx, handle, FocusNext);
    cx.run_until_parked();
    let next_probe = cx.read_entity(&view, viewer::AppView::stage_probe);
    assert!(next_probe.audio_playing());
    assert_eq!(next_probe.audio_duration_ms(), 400);

    // Turning Auto-Audition off stops auto-playing on subsequent navigation.
    click(cx, handle, "audio-auto-audition");
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_auto_audition()
    );
    click(cx, handle, row(kick_id));
    cx.run_until_parked();
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_playing()
    );

    // Sidebar KindFilter::Audio hides non-audio files.
    cx.update_window(handle, |_, _, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |s, cx| s.set_kind(KindFilter::Audio, cx));
    })
    .unwrap();
    cx.run_until_parked();
    assert_eq!(read(cx, &view, AppState::kind), KindFilter::Audio);
    let visible_names: Vec<String> = cx.read_entity(&view, |v, cx| {
        let state = v.state().read(cx);
        let explorer = state.explorer().unwrap();
        explorer
            .rows()
            .iter()
            .filter(|&&id| explorer.tree().is_file(id))
            .map(|&id| explorer.tree().name(id).to_owned())
            .collect()
    });
    assert_eq!(visible_names, ["808_Kick_Fm.wav", "Snare_124bpm_Dm.wav"]);
}

#[gpui_kit::test]
fn audio_folder_gallery_renders_cached_waveform_tiles_and_inline_audition(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let cache_dir = tempfile::tempdir().unwrap();
    let kick = dir.path().join("Kick_128bpm_Fm.wav");
    write_sample_wav(&kick, 48_000, 600, 58.0, None, None);

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session {
            thumbnail_cache_dir: Some(cache_dir.path().to_path_buf()),
            ..Session::default()
        },
    );

    // Select the root folder to open Folder Gallery view.
    let root_id = read(cx, &view, |s| s.explorer().unwrap().rows()[0].index());
    click(cx, handle, ("row", root_id));
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();

    let kick_id = node(cx, &view, "Kick_128bpm_Fm.wav");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("tile-audio").is_some(),
            "expected waveform tile in folder gallery"
        );
    })
    .unwrap();

    // Persistent disk cache stored the rendered waveform PNG.
    let cached_entries = walk_files(cache_dir.path());
    assert!(
        !cached_entries.is_empty(),
        "expected cached waveform entry in disk thumbnail cache"
    );

    // Focusing the tile via keyboard reveals the inline audition button; clicking
    // it starts playback without leaving Folder Gallery view.
    click(cx, handle, "stage");
    press(cx, handle, "right");
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let audition_id: gpui_kit::ElementId = ("tile-audition", kick_id.index()).into();
    cx.update_window(handle, |_, window, cx| {
        assert!(
            window.try_find(audition_id.clone()).is_some(),
            "expected inline audition button on focused audio tile"
        );
        window.click(audition_id, cx);
    })
    .unwrap();
    cx.run_until_parked();
    // Still in Folder Gallery view while auditioning inline.
    assert_eq!(
        read(cx, &view, AppState::stage_view),
        viewer::StageView::Folder
    );
    let plays = |cx: &mut TestAppContext| {
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_engine_playing()
    };
    assert!(plays(cx), "the button plays the file");

    // The list has no tile, nor a button to stop it with.
    press(cx, handle, "secondary-2");
    assert_eq!(read(cx, &view, AppState::folder_layout), FolderLayout::List);
    assert!(!plays(cx));
    let loaded_ms = cx
        .read_entity(&view, viewer::AppView::stage_probe)
        .audio_duration_ms();
    assert_eq!(loaded_ms, 0, "the file is let go");
}

#[gpui_kit::test]
fn a_tile_heard_is_stopped_when_it_leaves_the_gallery(cx: &mut TestAppContext) {
    type View = gpui_kit::Entity<viewer::AppView>;
    type Leave = fn(&mut TestAppContext, AnyWindowHandle, &View, &Path);

    let names = ["a_kick.wav", "b_snare.wav", "c_hat.wav"];
    let filtered: Leave = |cx, _, view, _| {
        let state = cx.read_entity(view, |view, _| view.state().clone());
        state.update(cx, |state, cx| state.set_query("snare", cx));
    };
    let deleted: Leave = |cx, _, view, kick| {
        std::fs::remove_file(kick).unwrap();
        refresh(cx, view);
    };
    let unchecked: Leave = |cx, handle, view, _| {
        let id = node(cx, view, "a_kick.wav");
        cx.update_window(handle, |_, w, cx| w.within(row(id)).click("check", cx))
            .unwrap();
    };
    for (way, checks, leave) in [
        ("filtered out of its folder", false, filtered),
        ("deleted from its folder", false, deleted),
        ("unchecked", true, unchecked),
        ("deleted while checked", true, deleted),
    ] {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            write_sample_wav(&dir.path().join(name), 48_000, 5_000, 58.0, None, None);
        }
        let folders = Launch::Folders(vec![dir.path().to_path_buf()]);
        let (handle, view) = open_app_with_session(cx, folders, Session::default());
        let kick = node(cx, &view, "a_kick.wav");
        if checks {
            for name in names {
                let id = node(cx, &view, name);
                cx.update_window(handle, |_, w, cx| w.within(row(id)).click("check", cx))
                    .unwrap();
            }
            cx.run_until_parked();
        } else {
            let root = read(cx, &view, |s| s.explorer().unwrap().rows()[0].index());
            click(cx, handle, ("row", root));
        }
        click(cx, handle, "stage");
        press(cx, handle, "right");
        press(cx, handle, "home");
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click(("tile-audition", kick.index()), cx);
        })
        .unwrap();
        cx.run_until_parked();
        let plays = |cx: &mut TestAppContext| {
            cx.read_entity(&view, viewer::AppView::stage_probe)
                .audio_engine_playing()
        };
        assert!(plays(cx), "{way}: the button plays the file");
        leave(cx, handle, &view, &dir.path().join("a_kick.wav"));
        cx.run_until_parked();
        assert!(!plays(cx), "{way}");
    }
}

fn a_finished_audition_can_be_heard_again(cx: &mut TestAppContext, handle: AnyWindowHandle) {
    let shown = |cx: &mut TestAppContext| {
        cx.run_until_parked();
        cx.update_window(handle, |_, w, _| {
            let button = w.find(("search-audition", 0usize));
            button.label().map(str::to_owned)
        })
        .expect("the window is open")
    };
    assert_eq!(shown(cx).as_deref(), Some("Stop audition"));
    cx.executor().advance_clock(Duration::from_millis(700));
    assert_eq!(shown(cx).as_deref(), Some("Audition clip"));
    cx.update_window(handle, |_, w, cx| w.click(("search-audition", 0usize), cx))
        .expect("the window is open");
    assert_eq!(shown(cx).as_deref(), Some("Stop audition"));
}

#[gpui_kit::test]
fn a_key_on_a_found_sounds_button_stops_it(cx: &mut TestAppContext) {
    const AUDITION_AFTER_STEERING: usize = 4;
    let dir = tempfile::tempdir().unwrap();
    write_sample_wav(
        &dir.path().join("kick.wav"),
        48_000,
        5_000,
        58.0,
        None,
        None,
    );
    let folders = Launch::Folders(vec![dir.path().to_path_buf()]);
    let (handle, view) = open_app_with_session(cx, folders, Session::default());
    let plays = |cx: &mut TestAppContext| {
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_engine_playing()
    };
    press(cx, handle, "secondary-k");
    cx.update_window(handle, |_, w, cx| {
        w.click("stage-search-input", cx);
        w.input("kick", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.hover(("search-hit", 0usize), cx);
        w.render_frame(cx);
        w.click(("search-audition", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(plays(cx));
    press(cx, handle, "down");
    cx.update(gpui_kit::App::clear_key_bindings);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        for _ in 0..AUDITION_AFTER_STEERING {
            w.focus_next(cx);
        }
    })
    .unwrap();
    press(cx, handle, "enter");
    assert!(!plays(cx));
}

#[gpui_kit::test]
fn stage_search_audio_pill_metadata_fts_and_inline_audition(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let generic_wav = dir.path().join("SAMPLE_042.wav");
    let named_wav = dir.path().join("Kick_128bpm_Fm.wav");
    let note = dir.path().join("tempo_128bpm.md");
    write_sample_wav(&generic_wav, 48_000, 600, 72.0, Some(128.0), None);
    write_sample_wav(&named_wav, 48_000, 500, 55.0, Some(128.0), None);
    std::fs::write(&note, "Notes about 128bpm drum programming.\n").unwrap();

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );

    // Open Stage Search and query `128bpm`.
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.press("secondary-k", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.click("stage-search-input", cx);
        w.input("128bpm", cx);
    })
    .unwrap();
    cx.run_until_parked();

    // All modality matches both WAVs (including generic `SAMPLE_042.wav` via RIFF acid BPM) + note.
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("3 matches"));
    })
    .unwrap();

    // Switch Stage Search modality pill to `Audio` (index 2): filters out `tempo_128bpm.md`.
    cx.update_window(handle, |_, w, cx| {
        w.within("search-kind")
            .click(gpui_kit::ElementId::from(2usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert_eq!(w.find("search-status").label(), Some("2 matches"));
        let labels = [
            w.find(("search-hit", 0usize)).label().unwrap().to_owned(),
            w.find(("search-hit", 1usize)).label().unwrap().to_owned(),
        ];
        assert!(labels.contains(&"Kick_128bpm_Fm.wav".to_owned()));
        assert!(labels.contains(&"SAMPLE_042.wav".to_owned()));
    })
    .unwrap();

    // Hover card 0 to reveal inline audition button, click it without leaving Stage Search.
    cx.update_window(handle, |_, w, cx| {
        w.hover(("search-hit", 0usize), cx);
        w.render_frame(cx);
        assert!(
            w.try_find(("search-audition", 0usize)).is_some(),
            "expected inline hover audition button on audio search card"
        );
        w.click(("search-audition", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(read(cx, &view, AppState::shows_search));
    assert!(
        cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_engine_playing(),
        "inline search audition must start playback"
    );
    a_finished_audition_can_be_heard_again(cx, handle);

    // Leaving Stage Search for a non-audio file must stop the inline audition.
    let note_id = node(cx, &view, "tempo_128bpm.md");
    click(cx, handle, row(note_id));
    assert!(!read(cx, &view, AppState::shows_search));
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_engine_playing(),
        "hiding Stage Search must stop active inline audition"
    );

    // Reopen Stage Search and click the audio search card to open Stage Waveform Player.
    cx.update_window(handle, |_, w, cx| {
        w.press("secondary-k", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        w.click(("search-hit", 0usize), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!read(cx, &view, AppState::shows_search));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("stage-audio").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn returning_from_search_and_gallery_reloads_unchanged_audio_player(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let kick = dir.path().join("kick.wav");
    let snare = dir.path().join("snare.wav");
    write_sample_wav(&kick, 48_000, 600, 58.0, Some(128.0), None);
    write_sample_wav(&snare, 48_000, 400, 220.0, None, None);

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );
    let kick_id = node(cx, &view, "kick.wav");
    let snare_id = node(cx, &view, "snare.wav");

    // 1. Open audio file -> enter Search (⌘K) -> Esc back: waveform player reloads cleanly.
    click(cx, handle, row(kick_id));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.find("audio-waveform").visible());
        w.press("secondary-k", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(read(cx, &view, AppState::shows_search));
    press(cx, handle, "escape");
    assert!(!read(cx, &view, AppState::shows_search));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find("audio-waveform").is_some(),
            "audio player must reload after returning from Search"
        );
    })
    .unwrap();

    // 2. Check two files (enters Gallery) -> open kick.wav tile: waveform player reloads cleanly.
    cx.update_window(handle, |_, w, cx| {
        w.within(row(kick_id)).click("check", cx);
        w.within(row(snare_id)).click("check", cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(read(cx, &view, AppState::shows_gallery));
    click(cx, handle, ("tile", kick_id.index()));
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        assert!(
            w.try_find("audio-waveform").is_some(),
            "audio player must reload after returning from Gallery"
        );
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_sound_that_changes_on_disk_goes_on_from_where_it_was(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("take.wav");
    let write = |ms| write_sample_wav(&wav, 48_000, ms, 110.0, None, None);
    write(2_000);
    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );
    let take = node(cx, &view, "take.wav");
    click(cx, handle, row(take));
    let after = |cx: &mut TestAppContext, ms| {
        write(ms);
        refresh(cx, &view);
        let probe = cx.read_entity(&view, viewer::AppView::stage_probe);
        assert_eq!(
            probe.audio_duration_ms(),
            u64::from(ms),
            "it was read again"
        );
        (probe.audio_playing(), probe.audio_position_ms())
    };
    cx.executor().advance_clock(Duration::from_millis(500));
    assert_eq!(after(cx, 3_000), (true, 500));
    click(cx, handle, "audio-play-toggle");
    assert_eq!(after(cx, 1_000), (false, 500));
    assert_eq!(after(cx, 400), (false, 400), "no further than its end");
}

#[gpui_kit::test]
fn file_drag_across_waveform_does_not_seek_while_press_and_drag_scrubs(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let wav = dir.path().join("808_Kick.wav");
    write_sample_wav(&wav, 44_100, 800, 110.0, None, None);

    let (handle, view) = open_app_with_session(
        cx,
        Launch::Folders(vec![dir.path().to_path_buf()]),
        Session::default(),
    );
    let wav_id = node(cx, &view, "808_Kick.wav");
    click(cx, handle, row(wav_id));
    // Pause at midpoint (~400 ms) so playback drift never shifts the playhead.
    click(cx, handle, "stage");
    press(cx, handle, "space");
    assert!(
        !cx.read_entity(&view, viewer::AppView::stage_probe)
            .audio_playing()
    );
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let bounds = w.find("audio-waveform").bounds();
        let mid = gpui_kit::point(bounds.size.width * 0.5, bounds.size.height * 0.5);
        w.click_at("audio-waveform", mid, cx);
    })
    .unwrap();
    let before = cx
        .read_entity(&view, viewer::AppView::stage_probe)
        .audio_position_ms();
    assert!((340..=460).contains(&before));

    // Drag a file from Finder across 25% and 75% of the waveform without dropping:
    // position must stay untouched (STR-58).
    let dragged = crate::folder(&[("other.txt", "hi")]);
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let bounds = w.find("audio-waveform").bounds();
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
            .audio_position_ms(),
        before,
        "dragging a file across the audio waveform must not seek playback"
    );

    // A direct press-and-drag on the waveform still scrubs cleanly to ~75% (~600 ms).
    cx.update_window(handle, |_, w, cx| {
        w.render_frame(cx);
        let bounds = w.find("audio-waveform").bounds();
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
        .audio_position_ms();
    assert!(
        (530..=670).contains(&scrubbed),
        "press and drag on waveform should scrub near 600 ms, got {scrubbed} ms"
    );
}
