use std::fmt;
use std::io::{BufReader, Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use explorer::{Tree, Viewer};
use gpui_kit::component::{WindowExt as _, v_flex};
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, ClipboardItem, Context, Entity, Focusable as _,
    InteractiveElement as _, IntoElement, ParentElement as _, Pixels, Render, SharedString, Size,
    Styled as _, Subscription, TestSupportExt as _, Window, div, px, size,
};
use image::metadata::Orientation;
use image::{ImageDecoder as _, ImageReader};

use crate::app::Session;
use crate::audio::AudioOutput;
use crate::keys::{
    AppearanceDark, AppearanceLight, AppearanceSystem, CloseQuickView, CloseWindow, CopyPath,
    DismissQuickView, FindInFile, Minimize, OpenInFullWindow, Refresh, Reveal, ToggleFullScreen,
    Zoom, ZoomIn, ZoomOut, ZoomReset,
};
use crate::stage::{PromotePath, Stage, StageProbe};
use crate::state::AppState;
use crate::theme::{self, Appearance};
use crate::title_bar;

pub(crate) const QUICK_MIN_WIDTH: f32 = 360.0;
pub(crate) const QUICK_MIN_HEIGHT: f32 = 240.0;
const TITLE_BAR_HEIGHT: f32 = 34.0;
const IMAGE_PADDING: f32 = 48.0;
const MAX_SCREEN_FRAC: f32 = 0.80;
const HEADER_BYTES: usize = 8192;

type OpenFullFn = dyn Fn(PathBuf, AnyWindowHandle, &mut App);

#[derive(Clone)]
pub struct OpenFullCallback(Rc<OpenFullFn>);

impl fmt::Debug for OpenFullCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OpenFullCallback(..)")
    }
}

impl OpenFullCallback {
    pub fn new(callback: impl Fn(PathBuf, AnyWindowHandle, &mut App) + 'static) -> Self {
        Self(Rc::new(callback))
    }

    pub(crate) fn call(&self, path: PathBuf, handle: AnyWindowHandle, cx: &mut App) {
        (self.0)(path, handle, cx);
    }
}

pub struct QuickView {
    path: PathBuf,
    name: SharedString,
    state: Entity<AppState>,
    stage: Entity<Stage>,
    appearance: Appearance,
    quit_when_last: bool,
    on_open_full: Option<OpenFullCallback>,
    _subscriptions: Vec<Subscription>,
}

impl fmt::Debug for QuickView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("QuickView")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl QuickView {
    #[expect(
        clippy::too_many_arguments,
        reason = "window launch passes resolved tree, appearance, audio target, quit policy, and promote handler"
    )]
    pub(crate) fn new(
        path: PathBuf,
        tree: &Tree,
        appearance: Appearance,
        audio_output: AudioOutput,
        quit_when_last: bool,
        on_open_full: Option<OpenFullCallback>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        theme::apply(appearance, Some(window), cx);
        let name: SharedString = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned()
            .into();
        window.set_window_title(&name);
        let app_state = cx.new(|cx| AppState::for_quick_file(tree, cx));
        let session = Session {
            appearance,
            audio_output,
            image_ocr: match audio_output {
                AudioOutput::System => crate::ImageOcr::System,
                AudioOutput::Silent => crate::ImageOcr::Disabled,
            },
            ..Session::default()
        };
        let stage = cx.new(|cx| Stage::new_quick(app_state.clone(), &session, window, cx));
        window.focus(&stage.focus_handle(cx), cx);
        let subscriptions = vec![
            cx.observe_in(&app_state, window, |this, _, window, cx| {
                this.sync_current(window, cx);
            }),
            cx.subscribe_in(
                &stage,
                window,
                |this, _, event: &PromotePath, window, cx| {
                    this.promote_path(event.0.clone(), window, cx);
                },
            ),
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.appearance == Appearance::System {
                    theme::follow_system(window, cx);
                }
            }),
            cx.on_focus_lost(window, Self::recover_focus),
        ];
        Self {
            path,
            name,
            state: app_state,
            stage,
            appearance,
            quit_when_last,
            on_open_full,
            _subscriptions: subscriptions,
        }
    }

    #[must_use]
    pub fn state(&self) -> &Entity<AppState> {
        &self.state
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn stage_probe(&self, cx: &App) -> StageProbe {
        self.stage.read(cx).probe(cx)
    }

    pub fn set_image_ocr(&mut self, ocr: crate::ImageOcr, cx: &mut Context<Self>) {
        self.stage
            .update(cx, |stage, cx| stage.set_image_ocr(ocr, cx));
    }

    fn recover_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if window.focused(cx).is_none() || window.has_active_dialog(cx) {
            return;
        }
        window.focus(&self.stage.focus_handle(cx), cx);
        window.defer(cx, |window, _| window.refresh());
    }

    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let quit_when_last = self.quit_when_last;
        window.remove_window();
        if quit_when_last {
            cx.defer(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            });
        }
    }

    fn sync_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((explorer, id)) = self.state.read(cx).current_node() else {
            return;
        };
        let tree = explorer.tree();
        if !tree.is_file(id) {
            return;
        }
        let path = tree.abs_path(id);
        if path == self.path {
            return;
        }
        self.name = tree.name(id).to_owned().into();
        self.path = path;
        window.set_window_title(&self.name);
        cx.notify();
    }

    fn open_in_full_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.promote_path(self.path.clone(), window, cx);
    }

    pub(crate) fn quits_when_last(&self) -> bool {
        self.quit_when_last
    }

    fn promote_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(callback) = self.on_open_full.clone() {
            self.quit_when_last = false;
            let handle = window.window_handle();
            cx.defer(move |cx| callback.call(path, handle, cx));
        }
    }

    fn set_appearance(
        &mut self,
        appearance: Appearance,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.appearance == appearance {
            return;
        }
        self.appearance = appearance;
        theme::apply(appearance, Some(window), cx);
        cx.notify();
    }
}

impl Render for QuickView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .id("quick-view")
            .test_support()
            .size_full()
            .on_action(cx.listener(|this, _: &CloseQuickView, window, cx| {
                this.close(window, cx);
            }))
            .on_action(cx.listener(|this, _: &DismissQuickView, window, cx| {
                this.close(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseWindow, window, cx| {
                this.close(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenInFullWindow, window, cx| {
                this.open_in_full_window(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FindInFile, window, cx| {
                if this.stage.read(cx).can_find_in_file() {
                    this.stage
                        .update(cx, |stage, cx| stage.open_find(window, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ZoomIn, _, cx| {
                this.stage.update(cx, Stage::zoom_in);
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, _, cx| {
                this.stage.update(cx, Stage::zoom_out);
            }))
            .on_action(cx.listener(|this, _: &ZoomReset, _, cx| {
                this.stage.update(cx, Stage::zoom_reset);
            }))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                this.state.update(cx, AppState::refresh);
            }))
            .on_action(cx.listener(|this, _: &Reveal, _, cx| {
                cx.reveal_path(&this.path);
            }))
            .on_action(cx.listener(|this, _: &CopyPath, _, cx| {
                let text = this.path.to_string_lossy().into_owned();
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }))
            .on_action(cx.listener(|this, _: &AppearanceSystem, window, cx| {
                this.set_appearance(Appearance::System, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AppearanceLight, window, cx| {
                this.set_appearance(Appearance::Light, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AppearanceDark, window, cx| {
                this.set_appearance(Appearance::Dark, window, cx);
            }))
            .on_action(|_: &Minimize, window, _| window.minimize_window())
            .on_action(|_: &Zoom, window, _| window.zoom_window())
            .on_action(|_: &ToggleFullScreen, window, _| window.toggle_fullscreen())
            .child(title_bar::quick_bar(&self.name, window, cx))
            .child(
                div()
                    .id("stage-pane")
                    .test_support()
                    .flex_1()
                    .min_h_0()
                    .child(self.stage.clone()),
            )
    }
}

#[must_use]
pub fn quick_window_size(path: &Path, display: Size<Pixels>) -> Size<Pixels> {
    let max_w = (display.width.as_f32() * MAX_SCREEN_FRAC).max(QUICK_MIN_WIDTH);
    let max_h = (display.height.as_f32() * MAX_SCREEN_FRAC).max(QUICK_MIN_HEIGHT);
    let (mut file, head) = open_and_read_head(path);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let viewer = explorer::viewer_for(name, &head);
    let (width, height) = match viewer {
        Viewer::Image => match file
            .take()
            .and_then(|file| probe_image_dimensions(file, &head))
        {
            Some((w, h)) => fit_image_window(w, h, max_w, max_h),
            None => (720.0, 560.0),
        },
        Viewer::Audio => (620.0, 400.0),
        Viewer::Video => (840.0, 580.0),
        Viewer::Pdf => (740.0, 920.0),
        Viewer::Markdown => (800.0, 720.0),
        Viewer::Code => {
            if is_delimited(name) {
                (860.0, 620.0)
            } else if crate::stage::mermaid::is_mermaid_file(Path::new(name)) {
                (860.0, 640.0)
            } else {
                (780.0, 660.0)
            }
        }
        Viewer::Unsupported => (420.0, 260.0),
    };
    size(
        px(width.clamp(QUICK_MIN_WIDTH, max_w)),
        px(height.clamp(QUICK_MIN_HEIGHT, max_h)),
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "image dimensions are pixel sizes fitted into screen bounds"
)]
fn fit_image_window(width: u32, height: u32, max_w: f32, max_h: f32) -> (f32, f32) {
    if width == 0 || height == 0 {
        return (720.0, 560.0);
    }
    let avail_w = (max_w - IMAGE_PADDING).max(200.0);
    let avail_h = (max_h - TITLE_BAR_HEIGHT - IMAGE_PADDING).max(160.0);
    let (w, h) = (width as f32, height as f32);
    let scale = (avail_w / w).min(avail_h / h).min(1.0);
    let win_w = (w * scale + IMAGE_PADDING).clamp(QUICK_MIN_WIDTH, max_w);
    let win_h = (h * scale + IMAGE_PADDING + TITLE_BAR_HEIGHT).clamp(QUICK_MIN_HEIGHT, max_h);
    (win_w, win_h)
}

fn is_delimited(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("csv") || ext.eq_ignore_ascii_case("tsv"))
}

fn open_and_read_head(path: &Path) -> (Option<std::fs::File>, Vec<u8>) {
    let Ok(Some((mut file, _))) = crate::stage::load::open_regular(path) else {
        return (None, Vec::new());
    };
    let mut head = Vec::with_capacity(HEADER_BYTES);
    let _read = file
        .by_ref()
        .take(HEADER_BYTES as u64)
        .read_to_end(&mut head)
        .unwrap_or_default();
    (Some(file), head)
}

fn probe_image_dimensions(mut file: std::fs::File, head: &[u8]) -> Option<(u32, u32)> {
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut buffered = BufReader::new(file);
    if crate::stage::heif::is_heif(head) {
        let info = heifer::read_info_reader(&mut buffered).ok()?;
        return (info.width > 0 && info.height > 0).then_some((info.width, info.height));
    }
    let reader = ImageReader::new(buffered).with_guessed_format().ok()?;
    let mut decoder = reader.into_decoder().ok()?;
    let orientation = decoder.orientation().ok();
    let (raw_w, raw_h) = decoder.dimensions();
    let (w, h) = if matches!(
        orientation,
        Some(
            Orientation::Rotate90
                | Orientation::Rotate270
                | Orientation::Rotate90FlipH
                | Orientation::Rotate270FlipH
        )
    ) {
        (raw_h, raw_w)
    } else {
        (raw_w, raw_h)
    };
    (w > 0 && h > 0).then_some((w, h))
}

#[cfg(test)]
mod tests {
    use gpui_kit::{px, size};

    use super::{QUICK_MIN_HEIGHT, QUICK_MIN_WIDTH, fit_image_window, quick_window_size};

    #[test]
    fn fits_landscape_portrait_tiny_and_oversized_images() {
        let display = size(px(1500.), px(1000.));
        let dir = tempfile::tempdir().unwrap();

        let landscape = dir.path().join("wide.png");
        image::RgbaImage::from_pixel(800, 400, image::Rgba([0, 0, 0, 255]))
            .save(&landscape)
            .unwrap();
        let wide_size = quick_window_size(&landscape, display);
        assert!(wide_size.width > wide_size.height);
        assert_eq!(wide_size.width, px(848.));
        assert_eq!(wide_size.height, px(482.));

        let portrait = dir.path().join("tall.png");
        image::RgbaImage::from_pixel(400, 900, image::Rgba([0, 0, 0, 255]))
            .save(&portrait)
            .unwrap();
        let tall_size = quick_window_size(&portrait, display);
        assert!(tall_size.height > tall_size.width);
        assert_eq!(tall_size.height, px(800.));

        let tiny = dir.path().join("tiny.png");
        image::RgbaImage::from_pixel(32, 32, image::Rgba([0, 0, 0, 255]))
            .save(&tiny)
            .unwrap();
        let tiny_size = quick_window_size(&tiny, display);
        assert_eq!(tiny_size, size(px(QUICK_MIN_WIDTH), px(QUICK_MIN_HEIGHT)));

        let (huge_w, huge_h) = fit_image_window(8000, 4000, 1200.0, 800.0);
        assert!((huge_w - 1200.0).abs() < 1.0);
        assert!(huge_h < 700.0);
    }

    #[test]
    fn sizes_non_image_modalities_within_display_bounds() {
        let display = size(px(1440.), px(900.));
        let dir = tempfile::tempdir().unwrap();

        let code = dir.path().join("main.rs");
        std::fs::write(&code, "fn main() {}\n").unwrap();
        let code_size = quick_window_size(&code, display);
        assert_eq!(code_size, size(px(780.), px(660.)));

        let csv = dir.path().join("data.csv");
        std::fs::write(&csv, "a,b\n1,2\n").unwrap();
        let csv_size = quick_window_size(&csv, display);
        assert_eq!(csv_size, size(px(860.), px(620.)));

        let mmd = dir.path().join("flow.mmd");
        std::fs::write(&mmd, "flowchart LR\nA-->B\n").unwrap();
        let mmd_size = quick_window_size(&mmd, display);
        assert_eq!(mmd_size, size(px(860.), px(640.)));

        let audio = dir.path().join("clip.wav");
        std::fs::write(&audio, b"RIFF\x00\x00\x00\x00WAVE").unwrap();
        let audio_size = quick_window_size(&audio, display);
        assert_eq!(audio_size, size(px(620.), px(400.)));

        let pdf = dir.path().join("doc.pdf");
        std::fs::write(&pdf, b"%PDF-1.4\n").unwrap();
        let pdf_size = quick_window_size(&pdf, display);
        assert_eq!(pdf_size, size(px(740.), px(720.)));

        let bin = dir.path().join("blob.bin");
        std::fs::write(&bin, [0_u8, 1, 2, 3]).unwrap();
        let bin_size = quick_window_size(&bin, display);
        assert_eq!(bin_size, size(px(420.), px(260.)));
    }
}
