use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

use super::{AtlasMode, COMPASS_PRESETS, CompassPole, CompassState};
use crate::search::atlas::{AtlasLayout, Point2D};
use crate::stage::atlas::{AtlasView, file_name};
use crate::testing::{Indexed, along, click_row};
use crate::{AppView, FolderLayout};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    PickMood,
    PickTexture,
    PickAtmosphere,
    PinHarbor,
    IndexChanges,
    SwitchMode,
    Hide,
    ProjectionLands,
}

const EVENTS: [Step; 7] = [
    Step::PickMood,
    Step::PickTexture,
    Step::PickAtmosphere,
    Step::PinHarbor,
    Step::IndexChanges,
    Step::SwitchMode,
    Step::Hide,
];

const EVENTS_IN_AN_ORDER: u32 = 3;

const FRESH: &[Step] = &[];

const MOOD_HAS_LANDED: &[Step] = &[Step::PickMood, Step::ProjectionLands];

const NAMED_BY_MOOD_OR_TEXTURE: [&str; 8] = [
    "calm",
    "energetic",
    "dark",
    "bright",
    "organic",
    "technical",
    "minimal",
    "detailed",
];

#[gpui_kit::test]
fn the_map_is_on_the_axes_last_asked_for_in_every_order(cx: &mut TestAppContext) {
    let walk = Walk::open(cx);
    let orders = [FRESH, MOOD_HAS_LANDED].map(|start| walk.every_order_after(start, cx));
    let landing_or_not_between_events = 2_usize.pow(EVENTS_IN_AN_ORDER - 1);
    let expected = EVENTS.len().pow(EVENTS_IN_AN_ORDER) * landing_or_not_between_events;
    assert_eq!(orders, [expected; 2]);
}

fn leave_while_texture_is_resolving(
    cx: &mut TestAppContext,
    leave_and_return: impl FnOnce(&mut TestAppContext, &Entity<AppView>, AnyWindowHandle),
) {
    let files: Vec<_> = NAMED_BY_MOOD_OR_TEXTURE
        .into_iter()
        .enumerate()
        .map(|(axis, name)| (format!("{name}.txt"), along(axis, 30, 1.)))
        .collect();
    let files: Vec<_> = files
        .iter()
        .map(|(name, vector)| (name.as_str(), vector.clone()))
        .collect();
    let files = Indexed::new(&files);
    let (handle, view) = files.open(cx, FolderLayout::Atlas);
    click(cx, handle, "atlas-mode-compass");
    cx.run_until_parked();
    let at_the_poles = |cx: &mut TestAppContext| {
        cx.read_entity(&view, |view, cx| {
            files_at_the_poles(&view.stage_entity().read(cx).atlas().read(cx).layout)
        })
    };
    assert_eq!(at_the_poles(cx), ["calm", "energetic", "dark", "bright"]);
    click(cx, handle, "compass-preset-texture");
    leave_and_return(cx, &view, handle);
    cx.run_until_parked();
    assert_eq!(
        at_the_poles(cx),
        ["organic", "technical", "minimal", "detailed"]
    );
}

fn click(cx: &mut TestAppContext, handle: AnyWindowHandle, button: &'static str) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(button, cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn a_preset_still_resolving_shows_after_a_look_at_the_atlas(cx: &mut TestAppContext) {
    leave_while_texture_is_resolving(cx, |cx, _, handle| {
        click(cx, handle, "atlas-mode-atlas");
        click(cx, handle, "atlas-mode-compass");
    });
}

#[gpui_kit::test]
fn a_preset_still_resolving_shows_after_another_view(cx: &mut TestAppContext) {
    leave_while_texture_is_resolving(cx, |cx, view, _| {
        let state = cx.read_entity(view, |view, _| view.state().clone());
        for layout in [FolderLayout::Gallery, FolderLayout::Atlas] {
            state.update(cx, |state, cx| state.set_folder_layout(layout, cx));
        }
    });
}

#[gpui_kit::test]
fn poles_named_by_files_are_the_files_of_the_folder_shown(cx: &mut TestAppContext) {
    let mood = ["calm", "energetic", "dark", "bright"];
    let on_the_poles_of_a = ["w", "x", "y", "z"];
    let folders = [("a", mood, 0), ("b", mood, 4), ("b", on_the_poles_of_a, 0)];
    let files: Vec<_> = folders
        .into_iter()
        .flat_map(|(folder, names, first_axis)| {
            let files = names.into_iter().zip(first_axis..);
            files.map(move |(name, axis)| (format!("{folder}/{name}.txt"), along(axis, 30, 1.)))
        })
        .collect();
    let files: Vec<_> = files
        .iter()
        .map(|(name, vector)| (name.as_str(), vector.clone()))
        .collect();
    let files = Indexed::new(&files);
    let (handle, view) = files.open(cx, FolderLayout::Atlas);
    let shown = |cx: &mut TestAppContext, folder: &str| {
        click_row(cx, handle, &view, &files.root.join(folder));
        cx.run_until_parked();
        cx.read_entity(&view, |view, cx| {
            let layout = view.stage_entity().read(cx).atlas().read(cx).layout.clone();
            (layout.nodes.len(), files_at_the_poles(&layout))
        })
    };
    shown(cx, "a");
    click(cx, handle, "atlas-mode-compass");
    cx.run_until_parked();
    assert_eq!(shown(cx, "b"), (8, mood.map(str::to_owned)));
}

fn what_can_come_next(order: &[Step]) -> Vec<Step> {
    let events = order.iter().filter(|step| EVENTS.contains(step)).count();
    let mut next = Vec::new();
    if events < EVENTS_IN_AN_ORDER as usize {
        next.extend(EVENTS);
    }
    if order.last().is_some_and(|step| EVENTS.contains(step)) {
        next.push(Step::ProjectionLands);
    }
    next
}

struct Walk {
    _files: Indexed,
    atlas: Entity<AtlasView>,
    handle: AnyWindowHandle,
    layouts: [AtlasLayout; 2],
}

impl Walk {
    fn open(cx: &mut TestAppContext) -> Self {
        let named: Vec<(String, Vec<f32>)> = [("before", "zenith"), ("after", "aurora")]
            .into_iter()
            .flat_map(|(folder, only_here)| {
                let names = NAMED_BY_MOOD_OR_TEXTURE.into_iter();
                let names = names.chain(["harbor", only_here]).enumerate();
                names.map(move |(axis, name)| (format!("{folder}/{name}.txt"), along(axis, 30, 1.)))
            })
            .collect();
        let files: Vec<_> = named
            .iter()
            .map(|(name, vector)| (name.as_str(), vector.clone()))
            .collect();
        let files = Indexed::new(&files);
        let (handle, view) = files.open(cx, FolderLayout::Atlas);
        let atlas = cx.read_entity(&view, |view, cx| {
            view.stage_entity().read(cx).atlas().clone()
        });
        let layouts = ["before", "after"].map(|folder| {
            click_row(cx, handle, &view, &files.root.join(folder));
            cx.run_until_parked();
            let layout = cx.read_entity(&atlas, |atlas, _| AtlasLayout::clone(&atlas.layout));
            assert_eq!(layout.nodes.len(), 10);
            layout
        });
        stop_drawing_the_atlas(cx, handle, &view);
        Self {
            _files: files,
            atlas,
            handle,
            layouts,
        }
    }

    fn every_order_after(&self, start: &[Step], cx: &mut TestAppContext) -> usize {
        let mut choices: Vec<(usize, usize)> = Vec::new();
        let mut orders = 0;
        loop {
            self.start(cx);
            let mut order = Vec::new();
            for step in start {
                order.push(*step);
                self.take_last(&order, cx);
            }
            loop {
                let next = what_can_come_next(&order[start.len()..]);
                if next.is_empty() {
                    break;
                }
                let depth = order.len() - start.len();
                if depth == choices.len() {
                    choices.push((0, next.len()));
                }
                order.push(next[choices[depth].0]);
                self.take_last(&order, cx);
                self.check(&order, cx);
            }
            orders += 1;
            while choices.pop_if(|(at, of)| *at + 1 == *of).is_some() {}
            let Some((at, _)) = choices.last_mut() else {
                return orders;
            };
            *at += 1;
        }
    }

    fn start(&self, cx: &mut TestAppContext) {
        cx.update_window(self.handle, |_, window, cx| {
            self.atlas.update(cx, |atlas, cx| {
                atlas.compass = CompassState::new(window, cx);
                atlas.finish_load(self.layouts[0].clone(), cx);
            });
        })
        .unwrap();
    }

    fn layout_after(&self, order: &[Step]) -> &AtlasLayout {
        let changes = order.iter().filter(|step| **step == Step::IndexChanges);
        &self.layouts[changes.count() % 2]
    }

    fn take_last(&self, order: &[Step], cx: &mut TestAppContext) {
        let step = *order.last().unwrap();
        if step == Step::ProjectionLands {
            cx.run_until_parked();
        }
        cx.update_window(self.handle, |_, window, cx| {
            self.atlas.update(cx, |atlas, cx| match step {
                Step::PickMood => atlas.apply_compass_preset(COMPASS_PRESETS[0], window, cx),
                Step::PickTexture => atlas.apply_compass_preset(COMPASS_PRESETS[1], window, cx),
                Step::PickAtmosphere => atlas.apply_compass_preset(COMPASS_PRESETS[2], window, cx),
                Step::PinHarbor => {
                    let mut names = atlas.layout.nodes.iter().map(|node| file_name(&node.path));
                    let harbor = names.position(|name| name == "harbor.txt").unwrap();
                    atlas.pin_node_as_compass_pole(harbor, CompassPole::XNeg, window, cx);
                }
                Step::IndexChanges => atlas.finish_load(self.layout_after(order).clone(), cx),
                Step::SwitchMode => atlas.set_atlas_mode(other_than(atlas.compass.mode), cx),
                Step::Hide => atlas.on_hidden(cx),
                Step::ProjectionLands => {}
            });
        })
        .unwrap();
    }

    fn check(&self, order: &[Step], cx: &mut TestAppContext) {
        let (mode, axes) = last_asked_for(order);
        cx.read_entity(&self.atlas, |atlas, _| {
            assert_eq!(atlas.compass.mode, mode, "the wrong mode after {order:?}");
            let labels = atlas.compass.labels.each_ref().map(|label| stem(label));
            assert_eq!(labels, axes, "the wrong labels after {order:?}");
            if atlas.compass.projecting {
                assert_ne!(
                    order.last(),
                    Some(&Step::ProjectionLands),
                    "still projecting after {order:?}"
                );
                return;
            }
            if mode == AtlasMode::Atlas {
                assert_eq!(
                    positions(&atlas.layout),
                    positions(self.layout_after(order)),
                    "not the Atlas after {order:?}"
                );
                return;
            }
            let files: Vec<String> = atlas.layout.nodes.iter().map(|n| name(&n.path)).collect();
            let resolvable = axes.iter().all(|axis| files.contains(axis));
            assert_eq!(
                atlas.compass.error.is_none(),
                resolvable,
                "the wrong error for {axes:?} after {order:?}"
            );
            if resolvable {
                assert_eq!(
                    files_at_the_poles(&atlas.layout),
                    axes,
                    "the map is not on the axes last asked for after {order:?}"
                );
            }
        });
    }
}

fn last_asked_for(order: &[Step]) -> (AtlasMode, [String; 4]) {
    let preset = |index: usize| {
        let preset = COMPASS_PRESETS[index];
        [preset.x_neg, preset.x_pos, preset.y_neg, preset.y_pos].map(stem)
    };
    let mut mode = AtlasMode::Atlas;
    let mut axes = preset(0);
    for step in order {
        match step {
            Step::PickMood => (mode, axes) = (AtlasMode::Compass, preset(0)),
            Step::PickTexture => (mode, axes) = (AtlasMode::Compass, preset(1)),
            Step::PickAtmosphere => (mode, axes) = (AtlasMode::Compass, preset(2)),
            Step::PinHarbor => {
                mode = AtlasMode::Compass;
                axes[0] = stem("harbor.txt");
            }
            Step::SwitchMode => mode = other_than(mode),
            Step::IndexChanges | Step::Hide | Step::ProjectionLands => {}
        }
    }
    (mode, axes)
}

fn other_than(mode: AtlasMode) -> AtlasMode {
    match mode {
        AtlasMode::Atlas => AtlasMode::Compass,
        AtlasMode::Compass => AtlasMode::Atlas,
    }
}

fn stop_drawing_the_atlas(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    view: &Entity<AppView>,
) {
    cx.update_window(handle, |_, _, cx| {
        let state = view.read(cx).state().clone();
        state.update(cx, |state, cx| {
            state.set_folder_layout(FolderLayout::Gallery, cx);
        });
    })
    .unwrap();
    cx.run_until_parked();
}

fn stem(label: &str) -> String {
    label.trim_end_matches(".txt").to_lowercase()
}

fn name(path: &std::path::Path) -> String {
    stem(&file_name(path))
}

fn positions(layout: &AtlasLayout) -> Vec<Point2D> {
    layout.nodes.iter().map(|node| node.pos).collect()
}

fn files_at_the_poles(layout: &AtlasLayout) -> [String; 4] {
    let farthest = |along: fn(Point2D) -> f32| {
        let nodes = layout.nodes.iter();
        let node = nodes.max_by(|a, b| along(a.pos).total_cmp(&along(b.pos)));
        name(&node.unwrap().path)
    };
    [
        farthest(|pos| -pos.x),
        farthest(|pos| pos.x),
        farthest(|pos| -pos.y),
        farthest(|pos| pos.y),
    ]
}
