//! **2D Concept Compass** (`STR-72`): live custom semantic axis controls,
//! curated presets, file-seed pole pinning, and cached pole encoding inside
//! [`super::AtlasView`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::assets::IconName as Icons;
use gpui_kit::base::{Presence, Transition};
use gpui_kit::component::button::{Button, ButtonGroup, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::{
    ActiveTheme as _, Icon, Selectable as _, Sizable as _, ThemeStyled as _, h_flex, v_flex,
};
use gpui_kit::{
    Anchor, AnyElement, App, AppContext as _, Context, Entity, Focusable as _, FontWeight,
    InteractiveElement as _, IntoElement, ParentElement as _, Role, SharedString, Styled as _,
    Subscription, Task, TestSupportExt as _, Window, div, prelude::*, px,
};

use super::{
    AtlasTool, AtlasView, INSPECTOR_OCCUPIED_PX, OVERLAY_INSET_PX, OVERLAY_MOTION_MS, file_name,
    presence_opacity, scaled_popover_shadow,
};
use crate::search::atlas::{
    AtlasLayout, ConceptPole, Point2D, QuadTree, project_compass_centroids, resolve_concept_pole,
};
use crate::search::backend::WIDTH;

#[cfg(test)]
mod orders;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum AtlasMode {
    #[default]
    Atlas,
    Compass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CompassPole {
    XNeg = 0,
    XPos = 1,
    YNeg = 2,
    YPos = 3,
}

impl CompassPole {
    pub(super) const ALL: [Self; 4] = [Self::XNeg, Self::XPos, Self::YNeg, Self::YPos];

    pub(super) const fn short_label(self) -> &'static str {
        match self {
            Self::XNeg => "X−",
            Self::XPos => "X+",
            Self::YNeg => "Y−",
            Self::YPos => "Y+",
        }
    }

    pub(super) const fn pin_id(self) -> &'static str {
        match self {
            Self::XNeg => "atlas-pin-x-neg",
            Self::XPos => "atlas-pin-x-pos",
            Self::YNeg => "atlas-pin-y-neg",
            Self::YPos => "atlas-pin-y-pos",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct CompassPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub x_neg: &'static str,
    pub x_pos: &'static str,
    pub y_neg: &'static str,
    pub y_pos: &'static str,
}

pub(super) const COMPASS_PRESETS: [CompassPreset; 3] = [
    CompassPreset {
        id: "compass-preset-mood",
        label: "Mood",
        x_neg: "Calm",
        x_pos: "Energetic",
        y_neg: "Dark",
        y_pos: "Bright",
    },
    CompassPreset {
        id: "compass-preset-texture",
        label: "Texture",
        x_neg: "Organic",
        x_pos: "Technical",
        y_neg: "Minimal",
        y_pos: "Detailed",
    },
    CompassPreset {
        id: "compass-preset-atmosphere",
        label: "Atmosphere",
        x_neg: "Quiet",
        x_pos: "Intense",
        y_neg: "Cool",
        y_pos: "Warm",
    },
];

/// Owned 2D Concept Compass state inside [`AtlasView`].
pub(super) struct CompassState {
    pub(super) mode: AtlasMode,
    pub(super) active_preset: Option<&'static str>,
    pub(super) inputs: [Entity<InputState>; 4],
    pub(super) labels: [SharedString; 4],
    pub(super) pinned_vectors: [Option<(String, [f32; WIDTH])>; 4],
    pub(super) phrase_cache: HashMap<String, [f32; WIDTH]>,
    pub(super) atlas_positions: Vec<Point2D>,
    pub(super) projecting: bool,
    pub(super) error: Option<SharedString>,
    gen_id: u64,
    task: Option<Task<()>>,
    _subs: [Subscription; 4],
}

impl CompassState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<AtlasView>) -> Self {
        let default = COMPASS_PRESETS[0];
        let initial = [default.x_neg, default.x_pos, default.y_neg, default.y_pos];
        let placeholders = ["Left (X−)", "Right (X+)", "Bottom (Y−)", "Top (Y+)"];

        let inputs = [
            make_pole_input(initial[0], placeholders[0], window, cx),
            make_pole_input(initial[1], placeholders[1], window, cx),
            make_pole_input(initial[2], placeholders[2], window, cx),
            make_pole_input(initial[3], placeholders[3], window, cx),
        ];

        let subs = [
            subscribe_pole(&inputs[0], CompassPole::XNeg, window, cx),
            subscribe_pole(&inputs[1], CompassPole::XPos, window, cx),
            subscribe_pole(&inputs[2], CompassPole::YNeg, window, cx),
            subscribe_pole(&inputs[3], CompassPole::YPos, window, cx),
        ];

        Self {
            mode: AtlasMode::Atlas,
            active_preset: Some(default.id),
            inputs,
            labels: [
                default.x_neg.into(),
                default.x_pos.into(),
                default.y_neg.into(),
                default.y_pos.into(),
            ],
            pinned_vectors: [None, None, None, None],
            phrase_cache: HashMap::new(),
            atlas_positions: Vec::new(),
            projecting: false,
            error: None,
            gen_id: 0,
            task: None,
            _subs: subs,
        }
    }

    pub(super) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.inputs
            .iter()
            .any(|input| input.read(cx).focus_handle(cx).is_focused(window))
    }

    pub(super) fn clear_for_new_scope(&mut self) {
        self.gen_id = self.gen_id.wrapping_add(1);
        self.task = None;
        self.projecting = false;
        self.error = None;
        self.atlas_positions.clear();
    }

    pub(super) fn cancel_task(&mut self) {
        self.gen_id = self.gen_id.wrapping_add(1);
        self.task = None;
        self.projecting = false;
    }

    pub(super) fn invalidate_phrase_cache(&mut self) {
        self.phrase_cache.clear();
    }
}

fn make_pole_input(
    initial: &'static str,
    placeholder: &'static str,
    window: &mut Window,
    cx: &mut Context<AtlasView>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(initial)
            .placeholder(placeholder)
    })
}

fn subscribe_pole(
    input: &Entity<InputState>,
    pole: CompassPole,
    window: &mut Window,
    cx: &mut Context<AtlasView>,
) -> Subscription {
    cx.subscribe_in(
        input,
        window,
        move |this, _, event: &InputEvent, _, cx| match event {
            InputEvent::Change => {
                if let Some((expected, _)) = &this.compass.pinned_vectors[pole as usize] {
                    let typed = this.compass.inputs[pole as usize].read(cx).value();
                    if typed.as_ref() != expected.as_str() {
                        this.compass.pinned_vectors[pole as usize] = None;
                        this.compass.active_preset = None;
                    }
                }
            }
            InputEvent::PressEnter { .. } => {
                this.compass.active_preset = None;
                this.project_from_fit(cx);
            }
            _ => {}
        },
    )
}

impl AtlasView {
    /// Switches between unsupervised `PaCMAP` Atlas and supervised 2D Concept Compass.
    pub(super) fn set_atlas_mode(&mut self, mode: AtlasMode, cx: &mut Context<Self>) {
        if self.compass.mode == mode {
            return;
        }
        self.compass.mode = mode;
        self.compass.error = None;
        self.camera.reset();
        match mode {
            AtlasMode::Atlas => {
                self.compass.cancel_task();
                if self.compass.atlas_positions.len() == self.layout.nodes.len() {
                    let restored = self.compass.atlas_positions.clone();
                    self.install_positions(&restored);
                }
                cx.notify();
            }
            AtlasMode::Compass => self.apply_compass_projection(cx),
        }
    }

    /// Loads one curated preset into all 4 axis inputs and projects immediately.
    pub(super) fn apply_compass_preset(
        &mut self,
        preset: CompassPreset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compass.active_preset = Some(preset.id);
        self.compass.pinned_vectors = [None, None, None, None];
        let values = [preset.x_neg, preset.x_pos, preset.y_neg, preset.y_pos];
        for (ix, val) in values.into_iter().enumerate() {
            self.compass.labels[ix] = val.into();
            self.compass.inputs[ix].update(cx, |input, cx| {
                input.set_value(val, window, cx);
            });
        }
        self.compass.mode = AtlasMode::Compass;
        self.project_from_fit(cx);
    }

    pub(crate) fn set_compass_axes(
        &mut self,
        x_neg: &str,
        x_pos: &str,
        y_neg: Option<&str>,
        y_pos: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.compass.active_preset = None;
        self.compass.pinned_vectors = [None, None, None, None];
        let values = [
            x_neg,
            x_pos,
            y_neg.unwrap_or("minimal"),
            y_pos.unwrap_or("detailed"),
        ];
        for (ix, val) in values.into_iter().enumerate() {
            self.compass.labels[ix] = val.to_owned().into();
            self.compass.inputs[ix].update(cx, |input, cx| {
                input.set_value(val.to_owned(), window, cx);
            });
        }
        self.compass.mode = AtlasMode::Compass;
        self.project_from_fit(cx);
    }

    pub(crate) fn open_compass_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_atlas_mode(AtlasMode::Compass, cx);
        self.compass.inputs[0].update(cx, |input, cx| input.focus(window, cx));
    }

    pub(crate) fn clear_compass(&mut self, cx: &mut Context<Self>) {
        self.set_atlas_mode(AtlasMode::Atlas, cx);
    }

    /// Projects on new axes, with the whole map in view: where the camera
    /// was looking means nothing on them.
    fn project_from_fit(&mut self, cx: &mut Context<Self>) {
        self.camera.reset();
        self.apply_compass_projection(cx);
    }

    /// Pins the indexed file at `node_idx` as one of the 4 Concept Compass poles
    /// using its exact cached 256d centroid vector (zero ML inference required).
    pub(super) fn pin_node_as_compass_pole(
        &mut self,
        node_idx: usize,
        pole: CompassPole,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(node) = self.layout.nodes.get(node_idx) else {
            return;
        };
        let Some(&centroid) = self.layout.centroids.get(node_idx) else {
            return;
        };
        let label = file_name(&node.path);
        let slot = pole as usize;
        self.compass.pinned_vectors[slot] = Some((label.clone(), centroid));
        self.compass.labels[slot] = label.clone().into();
        self.compass.active_preset = None;
        self.compass.inputs[slot].update(cx, |input, cx| {
            input.set_value(label, window, cx);
        });
        self.compass.mode = AtlasMode::Compass;
        self.project_from_fit(cx);
    }

    pub(super) fn apply_concept_axis(
        &mut self,
        concept: &crate::persist::SavedConcept,
        vertical: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(pos_dir) = crate::search::concepts::unit_direction(&concept.weights) else {
            return;
        };
        let mut neg_dir = [0.0_f32; WIDTH];
        for (dst, &src) in neg_dir.iter_mut().zip(&pos_dir) {
            *dst = -src;
        }
        let neg_label = format!("Not {}", concept.name);
        let pos_label = concept.name.clone();
        let (neg_slot, pos_slot) = if vertical { (2, 3) } else { (0, 1) };
        self.compass.pinned_vectors[neg_slot] = Some((neg_label.clone(), neg_dir));
        self.compass.pinned_vectors[pos_slot] = Some((pos_label.clone(), pos_dir));
        self.compass.labels[neg_slot] = neg_label.clone().into();
        self.compass.labels[pos_slot] = pos_label.clone().into();
        self.compass.active_preset = None;
        self.compass.inputs[neg_slot].update(cx, |input, cx| {
            input.set_value(neg_label, window, cx);
        });
        self.compass.inputs[pos_slot].update(cx, |input, cx| {
            input.set_value(pos_label, window, cx);
        });
        self.compass.mode = AtlasMode::Compass;
        self.project_from_fit(cx);
    }

    fn read_pole_phrases_and_cache(
        &mut self,
        cx: &App,
    ) -> ([String; 4], [Option<[f32; WIDTH]>; 4]) {
        let phrases: [String; 4] = [
            self.compass.inputs[0].read(cx).value().trim().to_owned(),
            self.compass.inputs[1].read(cx).value().trim().to_owned(),
            self.compass.inputs[2].read(cx).value().trim().to_owned(),
            self.compass.inputs[3].read(cx).value().trim().to_owned(),
        ];
        let mut resolved: [Option<[f32; WIDTH]>; 4] = [None, None, None, None];
        for ix in 0..4 {
            if !phrases[ix].is_empty() {
                self.compass.labels[ix] = phrases[ix].clone().into();
            }
            if let Some((_, vec)) = &self.compass.pinned_vectors[ix] {
                resolved[ix] = Some(*vec);
            } else if let Some(&cached) = self.compass.phrase_cache.get(&phrases[ix]) {
                resolved[ix] = Some(cached);
            }
        }
        (phrases, resolved)
    }

    /// Resolves all 4 axis poles (using pinned files, phrase cache, live model,
    /// or lexical centroid fallback) and projects the active Atlas in `< 2 ms`.
    pub(super) fn apply_compass_projection(&mut self, cx: &mut Context<Self>) {
        if self.layout.nodes.is_empty() || self.layout.centroids.len() != self.layout.nodes.len() {
            return;
        }
        let Some(store) = self.search_store.clone() else {
            self.compass.error = Some("No search index configured".into());
            cx.notify();
            return;
        };

        // Whatever was projecting is for axes given before.
        self.compass.cancel_task();
        let (phrases, resolved) = self.read_pole_phrases_and_cache(cx);
        if let [Some(xn), Some(xp), Some(yn), Some(yp)] = resolved {
            let projected = project_compass_centroids(&self.layout.centroids, &xn, &xp, &yn, &yp);
            self.compass.error = None;
            self.install_positions(&projected);
            cx.notify();
            return;
        }

        let gen_id = self.compass.gen_id;
        self.compass.projecting = true;
        self.compass.error = None;
        let settings = self.search_settings;
        let layout = Arc::clone(&self.layout);

        self.compass.task = Some(cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    let mut vectors = [[0.0_f32; WIDTH]; 4];
                    let mut fresh: Vec<(String, [f32; WIDTH])> = Vec::new();
                    let AtlasLayout {
                        nodes, centroids, ..
                    } = &*layout;
                    for ix in 0..4 {
                        if let Some(vec) = resolved[ix] {
                            vectors[ix] = vec;
                            continue;
                        }
                        let pole =
                            resolve_concept_pole(&store, settings, &phrases[ix], nodes, centroids)?;
                        vectors[ix] = match pole {
                            ConceptPole::Encoded(vec) => {
                                fresh.push((phrases[ix].clone(), vec));
                                vec
                            }
                            ConceptPole::FromFileNames(vec) => vec,
                        };
                    }
                    let projected = project_compass_centroids(
                        centroids,
                        &vectors[0],
                        &vectors[1],
                        &vectors[2],
                        &vectors[3],
                    );
                    anyhow::Ok((fresh, projected))
                })
                .await;

            drop(this.update(cx, |view, cx| {
                if view.compass.gen_id != gen_id {
                    return;
                }
                view.compass.projecting = false;
                match outcome {
                    Ok((fresh, projected)) => {
                        for (phrase, vec) in fresh {
                            view.compass.phrase_cache.insert(phrase, vec);
                        }
                        view.compass.error = None;
                        if view.compass.mode == AtlasMode::Compass
                            && projected.len() == view.layout.nodes.len()
                        {
                            view.install_positions(&projected);
                        }
                    }
                    Err(err) => {
                        view.compass.error = Some(err.to_string().into());
                    }
                }
                cx.notify();
            }));
        }));
        cx.notify();
    }

    pub(super) fn install_positions(&mut self, positions: &[Point2D]) {
        if positions.len() != self.layout.nodes.len() {
            return;
        }
        let layout = Arc::make_mut(&mut self.layout);
        for (node, &pos) in layout.nodes.iter_mut().zip(positions) {
            node.pos = pos;
        }
        layout.quadtree = QuadTree::build(positions);
    }

    /// Floating top-left Command Island (`Atlas ↔ Compass`, `Pan / Lasso`, `Bridges`)
    /// plus an overlaid Concept Compass dock beneath it — zero vertical shift to the canvas.
    pub(super) fn render_top_overlay(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let mode = self.compass.mode;
        let tool = self.tool;
        let bridge_count = self.layout.bridges.len();
        let bridges_label: SharedString = if bridge_count > 0 {
            format!("Cross-modal ({bridge_count})").into()
        } else {
            "Cross-modal".into()
        };

        let mode_switch = ButtonGroup::new("atlas-mode-switch")
            .xsmall()
            .compact()
            .child(
                Button::new("atlas-mode-atlas")
                    .icon(Icons::Orbit)
                    .label("Atlas")
                    .selected(mode == AtlasMode::Atlas)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_atlas_mode(AtlasMode::Atlas, cx);
                    })),
            )
            .child(
                Button::new("atlas-mode-compass")
                    .icon(Icons::Compass)
                    .label("Compass")
                    .selected(mode == AtlasMode::Compass)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_atlas_mode(AtlasMode::Compass, cx);
                    })),
            );

        let tool_switch = ButtonGroup::new("atlas-tool-switch")
            .xsmall()
            .compact()
            .child(
                Button::new("atlas-tool-pan")
                    .icon(Icons::Hand)
                    .label("Pan")
                    .selected(tool == AtlasTool::Pan)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_tool(AtlasTool::Pan, cx);
                    })),
            )
            .child(
                Button::new("atlas-tool-lasso")
                    .icon(Icons::Lasso)
                    .label("Lasso")
                    .selected(tool == AtlasTool::Lasso)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.set_tool(AtlasTool::Lasso, cx);
                    })),
            );

        let bridges_btn = Button::new("atlas-bridges-toggle")
            .xsmall()
            .outline()
            .compact()
            .selected(self.show_bridges)
            .icon(
                Icon::new(Icons::Waypoints)
                    .size_3p5()
                    .text_color(if self.show_bridges {
                        theme.primary
                    } else {
                        theme.muted_foreground
                    }),
            )
            .label(bridges_label)
            .on_click(cx.listener(|this, _, _, cx| {
                this.toggle_bridges(cx);
            }));

        let drift_btn = self.render_drift_toggle(cx);

        let divider = div().w(px(1.)).h_3p5().bg(theme.border);
        let radius_lg = theme.radius_lg;
        let command_island = h_flex()
            .id("atlas-subbar")
            .test_support()
            .occlude()
            .items_center()
            .gap_1p5()
            .px_2()
            .py_1()
            .popover_style(cx)
            .rounded(radius_lg)
            .child(mode_switch)
            .child(divider)
            .child(tool_switch)
            .child(bridges_btn)
            .children(drift_btn);

        let compass_panel = self.render_compass_controls(window, cx);

        v_flex()
            .absolute()
            .top(px(OVERLAY_INSET_PX))
            .left(px(OVERLAY_INSET_PX))
            .items_start()
            .gap_2()
            .child(command_island)
            .children(compass_panel)
            .into_any_element()
    }

    fn render_drift_toggle(&self, cx: &Context<Self>) -> Option<Button> {
        let theme = cx.theme();
        let active = self.drift.enabled;
        self.drift_bounds_ns().is_some().then(|| {
            Button::new("atlas-drift-toggle")
                .xsmall()
                .outline()
                .compact()
                .selected(active)
                .icon(Icon::new(Icons::Clock).size_3p5().text_color(if active {
                    theme.primary
                } else {
                    theme.muted_foreground
                }))
                .label("Timeline")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_drift(cx);
                }))
        })
    }

    fn render_compass_controls(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let is_compass = self.compass.mode == AtlasMode::Compass;
        let sample = Presence::new("atlas-compass-presence", is_compass)
            .transition(Transition::new(Duration::from_millis(OVERLAY_MOTION_MS)))
            .sample(window, cx);
        if !sample.should_render() {
            return None;
        }
        let theme = cx.theme();
        let mut presets = ButtonGroup::new("compass-presets").xsmall().compact();
        for preset in COMPASS_PRESETS {
            presets = presets.child(
                Button::new(preset.id)
                    .label(preset.label)
                    .selected(self.compass.active_preset == Some(preset.id))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.apply_compass_preset(preset, window, cx);
                    })),
            );
        }

        let concepts: Vec<crate::persist::SavedConcept> = self
            .state
            .read(cx)
            .concepts()
            .iter()
            .filter(|c| crate::search::concepts::unit_direction(&c.weights).is_some())
            .cloned()
            .collect();
        let concept_menu_entity = cx.entity();

        let slide_y = px(-6.0 * (1.0 - sample.progress));
        Some(
            v_flex()
                .id("compass-controls")
                .test_support()
                .when(is_compass, InteractiveElement::occlude)
                .relative()
                .top(slide_y)
                .w(px(260.))
                .p_2()
                .gap_1p5()
                .popover_style(cx)
                .rounded(theme.radius_lg)
                .when(sample.progress < 0.999, |el| {
                    el.opacity(presence_opacity(sample))
                        .shadow(scaled_popover_shadow(sample.progress.powi(3), cx))
                })
                .child(presets)
                .child(axis_pair_inputs(
                    "X",
                    ("compass-x-neg", &self.compass.inputs[0]),
                    ("compass-x-pos", &self.compass.inputs[1]),
                    cx,
                ))
                .child(axis_pair_inputs(
                    "Y",
                    ("compass-y-neg", &self.compass.inputs[2]),
                    ("compass-y-pos", &self.compass.inputs[3]),
                    cx,
                ))
                .child(
                    h_flex()
                        .items_center()
                        .gap_2()
                        .child(
                            Button::new("compass-apply")
                                .xsmall()
                                .primary()
                                .label("Project")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.compass.active_preset = None;
                                    this.project_from_fit(cx);
                                })),
                        )
                        .when(!concepts.is_empty(), |row| {
                            row.child(render_concept_axis_menu(
                                concepts.clone(),
                                concept_menu_entity.clone(),
                            ))
                        })
                        .when(self.compass.projecting, |row| {
                            row.child(Spinner::new().xsmall())
                        })
                        .when_some(self.compass.error.clone(), |row, err| {
                            row.child(
                                div()
                                    .id("compass-error")
                                    .test_support()
                                    .role(Role::Status)
                                    .aria_label(err.clone())
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(theme.warning)
                                    .truncate()
                                    .child(err),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    /// Four floating semantic pole pills pinned to West, East, South, and North edges.
    ///
    /// The East pole glides left in lockstep with the floating right Inspector, and
    /// the South pole lifts above the Lasso or storyboard pill when active.
    pub(super) fn render_compass_pole_labels(
        &self,
        inspector_progress: f32,
        cx: &App,
    ) -> Vec<AnyElement> {
        if self.compass.mode != AtlasMode::Compass {
            return Vec::new();
        }
        let pill = |id: &'static str, text: SharedString| {
            div()
                .id(id)
                .test_support()
                .role(Role::Label)
                .aria_label(text.clone())
                .px_2p5()
                .py_1()
                .popover_style(cx)
                .rounded_full_style(cx)
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .whitespace_nowrap()
                .child(text)
        };

        let x_neg: SharedString = format!("← {}", self.compass.labels[0]).into();
        let x_pos: SharedString = format!("{} →", self.compass.labels[1]).into();
        let y_neg: SharedString = format!("↓ {}", self.compass.labels[2]).into();
        let y_pos: SharedString = format!("↑ {}", self.compass.labels[3]).into();
        let east_right = px(OVERLAY_INSET_PX + INSPECTOR_OCCUPIED_PX * inspector_progress);
        let south_bottom = if self.lasso_selected.is_empty() && !self.tells_storyboard() {
            px(OVERLAY_INSET_PX)
        } else {
            px(56.0)
        };

        vec![
            div()
                .absolute()
                .top(px(OVERLAY_INSET_PX))
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(pill("compass-pole-y-pos", y_pos))
                .into_any_element(),
            div()
                .absolute()
                .bottom(south_bottom)
                .left_0()
                .right_0()
                .flex()
                .justify_center()
                .child(pill("compass-pole-y-neg", y_neg))
                .into_any_element(),
            div()
                .absolute()
                .left(px(OVERLAY_INSET_PX))
                .top_0()
                .bottom_0()
                .flex()
                .items_center()
                .child(pill("compass-pole-x-neg", x_neg))
                .into_any_element(),
            div()
                .absolute()
                .right(east_right)
                .top_0()
                .bottom_0()
                .flex()
                .items_center()
                .child(pill("compass-pole-x-pos", x_pos))
                .into_any_element(),
        ]
    }
}

fn render_concept_axis_menu(
    list: Vec<crate::persist::SavedConcept>,
    target: Entity<AtlasView>,
) -> impl IntoElement + use<> {
    Button::new("compass-concept-axis")
        .xsmall()
        .outline()
        .icon(Icons::BrainCircuit)
        .label("Concept")
        .dropdown_menu_with_anchor(Anchor::BottomLeft, move |mut menu, _, _| {
            menu = menu.label("X Axis");
            for concept in &list {
                let target = target.clone();
                let item = concept.clone();
                menu = menu.item(PopupMenuItem::new(item.name.clone()).on_click(
                    move |_, window, cx| {
                        target.update(cx, |this, cx| {
                            this.apply_concept_axis(&item, false, window, cx);
                        });
                    },
                ));
            }
            menu = menu.separator().label("Y Axis");
            for concept in &list {
                let target = target.clone();
                let item = concept.clone();
                menu = menu.item(PopupMenuItem::new(item.name.clone()).on_click(
                    move |_, window, cx| {
                        target.update(cx, |this, cx| {
                            this.apply_concept_axis(&item, true, window, cx);
                        });
                    },
                ));
            }
            menu
        })
}

fn axis_pair_inputs(
    axis: &'static str,
    neg: (&'static str, &Entity<InputState>),
    pos: (&'static str, &Entity<InputState>),
    cx: &App,
) -> impl IntoElement + use<> {
    let theme = cx.theme();
    h_flex()
        .w_full()
        .items_center()
        .gap_1()
        .child(
            div()
                .w(px(12.))
                .flex_shrink_0()
                .text_size(px(10.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.muted_foreground)
                .child(axis),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(neg.1).id(neg.0).xsmall().cleanable(false)),
        )
        .child(
            Icon::new(Icons::ArrowRight)
                .size_3()
                .flex_shrink_0()
                .text_color(theme.muted_foreground),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(pos.1).id(pos.0).xsmall().cleanable(false)),
        )
}
