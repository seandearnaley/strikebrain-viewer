use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use explorer::format_size;
use gpui_kit::assets::IconName as Icons;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, ThemeStyled as _, h_flex, v_flex};
use gpui_kit::{
    AnyElement, App, ClipboardItem, Context, Entity, FontWeight, InteractiveElement as _,
    IntoElement, ParentElement as _, Render, Role, SharedString, StatefulInteractiveElement as _,
    Styled as _, Task, TestSupportExt as _, Window, div, prelude::*, px,
};

use crate::audio::decode::AudioMetadata;
use crate::audio::format_duration_ms;
use crate::explorer_panel::{grouped, grouped_u64};
use crate::menus::{REVEAL, REVEAL_SHORT};
use crate::metadata::{
    ExifMeta, FileMetadata, GenerationMeta, ImageMeta, MediaDetail, TextMeta, inspect_file,
};
use crate::row::file_icon;
use crate::state::AppState;
use crate::theme::TABULAR_FIGURES;
use crate::video::decode::VideoMetadata;

const INSPECTOR_WIDTH_PX: f32 = 304.0;
const OVERLAY_INSET_PX: f32 = 12.0;
const COPY_FEEDBACK_MS: u64 = 1_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CopiedKind {
    Prompt,
    Path,
}

struct PendingLoad {
    _task: Task<()>,
    stop: Arc<AtomicBool>,
}

impl Drop for PendingLoad {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(crate) struct InspectorOverlay {
    state: Entity<AppState>,
    target: Option<PathBuf>,
    metadata: Option<FileMetadata>,
    loading: bool,
    generation: u64,
    load: Option<PendingLoad>,
    copied: Option<CopiedKind>,
    copied_task: Option<Task<()>>,
    top_offset_px: f32,
    bottom_offset_px: f32,
}

impl std::fmt::Debug for InspectorOverlay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InspectorOverlay")
            .field("target", &self.target)
            .field("loading", &self.loading)
            .finish_non_exhaustive()
    }
}

impl InspectorOverlay {
    pub(crate) fn new(state: Entity<AppState>) -> Self {
        Self {
            state,
            target: None,
            metadata: None,
            loading: false,
            generation: 0,
            load: None,
            copied: None,
            copied_task: None,
            top_offset_px: OVERLAY_INSET_PX,
            bottom_offset_px: OVERLAY_INSET_PX,
        }
    }

    pub(crate) fn set_insets(&mut self, top_px: f32, bottom_px: f32, cx: &mut Context<Self>) {
        if (self.top_offset_px - top_px).abs() > 0.5
            || (self.bottom_offset_px - bottom_px).abs() > 0.5
        {
            self.top_offset_px = top_px;
            self.bottom_offset_px = bottom_px;
            cx.notify();
        }
    }

    pub(crate) fn clear(&mut self, cx: &mut Context<Self>) {
        if self.target.is_none() && self.metadata.is_none() && !self.loading {
            return;
        }
        self.target = None;
        self.metadata = None;
        self.loading = false;
        self.load = None;
        self.copied = None;
        self.copied_task = None;
        cx.notify();
    }

    pub(crate) fn sync_target(
        &mut self,
        path: Option<PathBuf>,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if !force && self.target == path {
            return;
        }
        let Some(path) = path else {
            self.clear(cx);
            return;
        };
        if self.target.as_ref() != Some(&path) {
            self.metadata = None;
        }
        self.target = Some(path.clone());
        self.loading = true;
        self.copied = None;
        self.copied_task = None;
        self.generation = self.generation.wrapping_add(1);
        let version = self.generation;
        let stop = Arc::new(AtomicBool::new(false));
        let bg_stop = Arc::clone(&stop);
        let bg = cx.background_executor().clone();
        let task = cx.spawn(async move |this, cx| {
            let result = bg.spawn(async move { inspect_file(&path, &bg_stop) }).await;
            let _updated = this.update(cx, |this, cx| {
                if this.generation != version {
                    return;
                }
                this.loading = false;
                this.metadata = result;
                this.load = None;
                cx.notify();
            });
        });
        self.load = Some(PendingLoad { _task: task, stop });
        cx.notify();
    }

    fn copy_text(&mut self, kind: CopiedKind, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied = Some(kind);
        self.copied_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(COPY_FEEDBACK_MS))
                .await;
            let _updated = this.update(cx, |this, cx| {
                if this.copied == Some(kind) {
                    this.copied = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }

    fn render_header(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let name: SharedString = self
            .metadata
            .as_ref()
            .map(|m| m.name.clone())
            .or_else(|| {
                self.target
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .map(|n| n.to_string_lossy().into_owned())
            })
            .unwrap_or_else(|| "Inspector".to_owned())
            .into();
        let ext = self
            .metadata
            .as_ref()
            .map_or_default(|m| m.extension.as_str());
        let ext_lower = ext.to_ascii_lowercase();
        let icon = Icon::new(file_icon(&ext_lower))
            .size_4()
            .flex_shrink_0()
            .text_color(theme.muted_foreground);

        h_flex()
            .flex_shrink_0()
            .h_10()
            .w_full()
            .px_3()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(icon)
                    .child(
                        div()
                            .id("inspector-title")
                            .test_support()
                            .role(Role::Label)
                            .aria_label(name.clone())
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(name),
                    )
                    .when(!ext.is_empty(), |row| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .px_1p5()
                                .py(px(1.))
                                .rounded(theme.radius)
                                .bg(theme.secondary)
                                .text_xs()
                                .font_features(TABULAR_FIGURES.clone())
                                .text_color(theme.muted_foreground)
                                .child(ext.to_owned()),
                        )
                    }),
            )
            .child(
                Button::new("inspector-close")
                    .xsmall()
                    .ghost()
                    .icon(Icons::Close)
                    .accessibility_label("Hide Inspector")
                    .tooltip("Hide Inspector")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, AppState::close_inspector);
                    })),
            )
            .into_any_element()
    }

    fn render_generation(&self, gen_meta: &GenerationMeta, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let copied = self.copied == Some(CopiedKind::Prompt);
        let prompt_for_copy = gen_meta.prompt.clone();
        let prompt_aria: SharedString = gen_meta.prompt.clone().into();

        v_flex()
            .gap_2()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        h_flex()
                            .items_center()
                            .gap_1p5()
                            .child(section_label("Generation", cx))
                            .child(
                                div()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded(theme.radius)
                                    .bg(theme.secondary)
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(gen_meta.source),
                            ),
                    )
                    .when(!gen_meta.prompt.is_empty(), |row| {
                        row.child(
                            Button::new("inspector-copy-prompt")
                                .xsmall()
                                .ghost()
                                .icon(if copied { Icons::Check } else { Icons::Copy })
                                .label(if copied { "Copied" } else { "Copy Prompt" })
                                .accessibility_label("Copy Prompt")
                                .tooltip("Copy Prompt")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy_text(CopiedKind::Prompt, prompt_for_copy.clone(), cx);
                                })),
                        )
                    }),
            )
            .when(!gen_meta.prompt.is_empty(), |col| {
                col.child(
                    div()
                        .id("inspector-prompt")
                        .test_support()
                        .role(Role::Group)
                        .aria_label(prompt_aria)
                        .w_full()
                        .p_2()
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary)
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(gen_meta.prompt.clone()),
                )
            })
            .when_some(gen_meta.negative_prompt.as_ref(), |col, neg| {
                let neg_aria: SharedString = neg.clone().into();
                col.child(
                    v_flex()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Negative"),
                        )
                        .child(
                            div()
                                .id("inspector-negative-prompt")
                                .test_support()
                                .role(Role::Group)
                                .aria_label(neg_aria)
                                .w_full()
                                .p_2()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.secondary)
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(neg.clone()),
                        ),
                )
            })
            .when(!gen_meta.params.is_empty(), |col| {
                col.child(render_generation_params(&gen_meta.params, cx))
            })
            .into_any_element()
    }

    fn render_file_section(&self, meta: &FileMetadata, cx: &Context<Self>) -> AnyElement {
        let copied = self.copied == Some(CopiedKind::Path);
        let copy_path = meta.path.to_string_lossy().into_owned();
        let reveal_path = meta.path.clone();
        let folder = meta.path.parent().map_or_default(display_folder);

        v_flex()
            .gap_1p5()
            .child(section_label("File", cx))
            .child(meta_row("Kind", meta.kind_label, cx))
            .child(meta_row("Size", &format_size(meta.size), cx))
            .when_some(meta.modified.as_deref(), |col, modified| {
                col.child(meta_row("Modified", modified, cx))
            })
            .when(!folder.is_empty(), |col| {
                col.child(meta_row("Folder", &folder, cx))
            })
            .child(
                h_flex()
                    .pt_1()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Button::new("inspector-copy-path")
                            .xsmall()
                            .outline()
                            .icon(if copied { Icons::Check } else { Icons::Copy })
                            .label(if copied { "Copied" } else { "Copy Path" })
                            .accessibility_label("Copy Path")
                            .tooltip("Copy Path")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy_text(CopiedKind::Path, copy_path.clone(), cx);
                            })),
                    )
                    .child(
                        Button::new("inspector-reveal")
                            .xsmall()
                            .ghost()
                            .icon(Icons::FolderOpen)
                            .label(REVEAL_SHORT)
                            .tooltip(REVEAL)
                            .accessibility_label(REVEAL)
                            .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
                    ),
            )
            .into_any_element()
    }

    fn render_body(&self, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let Some(meta) = self.metadata.as_ref() else {
            let status = if self.loading {
                "Loading…"
            } else {
                "No metadata"
            };
            return div()
                .flex_1()
                .min_h_0()
                .w_full()
                .p_3()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(status)
                .into_any_element();
        };

        let mut body = v_flex().size_full().overflow_y_scrollbar().p_3().gap_3();

        match &meta.detail {
            MediaDetail::Image(img) => {
                if let Some(gen_meta) = &img.generation {
                    body = body.child(self.render_generation(gen_meta, cx));
                }
                if let Some(exif) = img.exif.as_ref().filter(|e| e.has_camera_info()) {
                    body = body.child(render_camera_section(exif, cx));
                }
                body = body.child(render_image_specs(img, cx));
            }
            MediaDetail::Audio(audio) => {
                body = body.child(render_audio_specs(audio, cx));
            }
            MediaDetail::Video(video) => {
                body = body.child(render_video_specs(video, cx));
            }
            MediaDetail::Text(text) => {
                body = body.child(render_text_specs(text, cx));
            }
            MediaDetail::Other => {}
        }

        body = body.child(self.render_file_section(meta, cx));

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .child(body)
            .into_any_element()
    }
}

impl Render for InspectorOverlay {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let aria: SharedString = self
            .metadata
            .as_ref()
            .map_or_else(
                || "Inspector".to_owned(),
                |m| format!("Inspector · {}", m.name),
            )
            .into();

        v_flex()
            .id("stage-inspector")
            .test_support()
            .role(Role::Region)
            .aria_label(aria)
            .occlude()
            .absolute()
            .top(px(self.top_offset_px))
            .bottom(px(self.bottom_offset_px))
            .right(px(OVERLAY_INSET_PX))
            .w(px(INSPECTOR_WIDTH_PX))
            .max_w(gpui_kit::relative(0.92))
            .popover_style(cx)
            .rounded(theme.radius_lg)
            .overflow_hidden()
            .child(self.render_header(cx))
            .child(self.render_body(cx))
    }
}

fn render_generation_params(params: &[(String, String)], cx: &App) -> AnyElement {
    let theme = cx.theme();
    div()
        .flex()
        .flex_wrap()
        .gap_1()
        .children(params.iter().map(|(k, v)| {
            h_flex()
                .gap_1()
                .px_1p5()
                .py(px(2.))
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary)
                .text_xs()
                .font_features(TABULAR_FIGURES.clone())
                .child(div().text_color(theme.muted_foreground).child(k.clone()))
                .child(div().text_color(theme.foreground).child(v.clone()))
        }))
        .into_any_element()
}

fn section_label(label: &'static str, cx: &App) -> impl IntoElement + use<> {
    div()
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().muted_foreground)
        .child(label)
}

fn meta_row(label: &'static str, value: &str, cx: &App) -> AnyElement {
    let theme = cx.theme();
    h_flex()
        .w_full()
        .gap_2()
        .items_start()
        .justify_between()
        .text_xs()
        .child(
            div()
                .flex_shrink_0()
                .text_color(theme.muted_foreground)
                .child(label),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .font_features(TABULAR_FIGURES.clone())
                .text_color(theme.foreground)
                .child(value.to_owned()),
        )
        .into_any_element()
}

fn render_camera_section(exif: &ExifMeta, cx: &App) -> AnyElement {
    let exposure = exif.exposure_summary();
    v_flex()
        .id("inspector-camera")
        .test_support()
        .gap_1p5()
        .child(section_label("Camera", cx))
        .when_some(exif.camera.as_deref(), |col, camera| {
            col.child(meta_row("Body", camera, cx))
        })
        .when_some(exif.lens.as_deref(), |col, lens| {
            col.child(meta_row("Lens", lens, cx))
        })
        .when_some(exposure.as_deref(), |col, summary| {
            col.child(meta_row("Exposure", summary, cx))
        })
        .when_some(exif.taken_at.as_deref(), |col, taken| {
            col.child(meta_row("Taken", taken, cx))
        })
        .into_any_element()
}

fn render_image_specs(img: &ImageMeta, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let dims = img.dimensions_label();
    v_flex()
        .gap_1p5()
        .child(section_label("Image", cx))
        .when_some(dims.as_deref(), |col, label| {
            col.child(meta_row("Dimensions", label, cx))
        })
        .when_some(img.format.as_deref(), |col, fmt| {
            col.child(meta_row("Format", fmt, cx))
        })
        .when_some(img.color.as_deref(), |col, color| {
            col.child(meta_row("Color", color, cx))
        })
        .when(img.has_icc_profile, |col| {
            col.child(meta_row("Profile", "Embedded ICC", cx))
        })
        .when_some(img.software.as_deref(), |col, sw| {
            col.child(meta_row("Software", sw, cx))
        })
        .when_some(img.description.as_deref(), |col, desc| {
            col.child(
                div()
                    .w_full()
                    .p_2()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary)
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(desc.to_owned()),
            )
        })
        .into_any_element()
}

fn render_audio_specs(audio: &AudioMetadata, cx: &App) -> AnyElement {
    let sample_rate = audio.sample_rate_label();
    let channels = audio.channel_label();
    let bit_depth = audio.bits_per_sample.map(|b| format!("{b}-bit"));
    let bpm = audio.bpm.map(|b| format!("{b} BPM"));
    let loop_range = audio
        .loop_frames
        .map(|(start, end)| format!("{}–{} frames", grouped_u64(start), grouped_u64(end)));

    v_flex()
        .gap_1p5()
        .child(section_label("Audio", cx))
        .when(audio.duration_ms > 0, |col| {
            col.child(meta_row(
                "Duration",
                &format_duration_ms(audio.duration_ms, false),
                cx,
            ))
        })
        .when(!sample_rate.is_empty(), |col| {
            col.child(meta_row("Sample Rate", &sample_rate, cx))
        })
        .when(audio.channels > 0, |col| {
            col.child(meta_row("Channels", &channels, cx))
        })
        .when_some(bit_depth.as_deref(), |col, bd| {
            col.child(meta_row("Bit Depth", bd, cx))
        })
        .when(!audio.codec.is_empty(), |col| {
            col.child(meta_row("Codec", &audio.codec, cx))
        })
        .when_some(bpm.as_deref(), |col, b| col.child(meta_row("Tempo", b, cx)))
        .when_some(audio.musical_key.as_deref(), |col, k| {
            col.child(meta_row("Key", k, cx))
        })
        .when_some(loop_range.as_deref(), |col, lr| {
            col.child(meta_row("Loop", lr, cx))
        })
        .when_some(audio.title.as_deref(), |col, t| {
            col.child(meta_row("Title", t, cx))
        })
        .when_some(audio.artist.as_deref(), |col, a| {
            col.child(meta_row("Artist", a, cx))
        })
        .when_some(audio.album.as_deref(), |col, a| {
            col.child(meta_row("Album", a, cx))
        })
        .into_any_element()
}

fn render_video_specs(video: &VideoMetadata, cx: &App) -> AnyElement {
    let resolution = video.resolution_label();
    let fps = video.fps_label();
    v_flex()
        .gap_1p5()
        .child(section_label("Video", cx))
        .when(!resolution.is_empty(), |col| {
            col.child(meta_row("Resolution", &resolution, cx))
        })
        .when_some(fps.as_deref(), |col, f| {
            col.child(meta_row("Frame Rate", f, cx))
        })
        .when(video.duration_ms > 0, |col| {
            col.child(meta_row(
                "Duration",
                &format_duration_ms(video.duration_ms, false),
                cx,
            ))
        })
        .when(!video.codec.is_empty(), |col| {
            col.child(meta_row("Codec", &video.codec, cx))
        })
        .child(meta_row(
            "Audio",
            if video.has_audio {
                "Included"
            } else {
                "Silent"
            },
            cx,
        ))
        .when_some(video.title.as_deref(), |col, t| {
            col.child(meta_row("Title", t, cx))
        })
        .into_any_element()
}

fn render_text_specs(text: &TextMeta, cx: &App) -> AnyElement {
    let lines = if text.truncated {
        format!("{}+", grouped(text.lines))
    } else {
        grouped(text.lines)
    };
    let chars = if text.truncated {
        format!("{}+", grouped(text.chars))
    } else {
        grouped(text.chars)
    };
    v_flex()
        .gap_1p5()
        .child(section_label("Document", cx))
        .child(meta_row("Language", &text.language, cx))
        .child(meta_row("Lines", &lines, cx))
        .child(meta_row("Characters", &chars, cx))
        .into_any_element()
}

fn display_folder(path: &Path) -> String {
    let mut parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.len() > 3 {
        let tail = parts.split_off(parts.len() - 3);
        format!("…/{}", tail.join("/"))
    } else if !parts.is_empty() {
        parts.join("/")
    } else {
        path.to_string_lossy().into_owned()
    }
}
