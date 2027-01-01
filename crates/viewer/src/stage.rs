//! The stage: the right pane. It shows a folder, as a gallery or a list
//! (`stage/gallery.rs`, `stage/folder.rs`), as Storage (`stage/storage.rs`)
//! or as the Atlas (`stage/atlas.rs`); the gallery of checked files; Stage
//! Search (`stage/search.rs`); and the file view, which shows one file at a
//! time and is described here. The state says which shows.
//!
//! The file is the state's `current`. The stage reads its first 8 KB off
//! the UI thread and shows it in the viewer the engine picks: an image
//! (`stage/images.rs`), audio (`stage/audio.rs`), video (`stage/video.rs`),
//! a PDF (`stage/pdf.rs`), a table (`stage/table.rs`), a Mermaid diagram
//! (`stage/mermaid.rs`), Markdown or code (`stage/text.rs`), or, for anything
//! else, its name and size. Below the file, its place in the gallery
//! ("2 / 3") while it is there, and with two or more files checked a grid
//! button left of it that goes back to the gallery. With nothing to show, the
//! stage welcomes or gives hints (`stage/empty.rs`). While the gallery shows,
//! the file view rests: nothing is read for it.
//!
//! Loading: every read carries the tree and the file it was started for,
//! and its result is dropped unless that is still the file asked for.
//! Starting a read replaces the task of the one before, which cancels it,
//! so flicking through files never queues work. Until a read lands the
//! stage keeps showing what it showed. Images decode into a cache of 8
//! images and 512 MB (`stage/images.rs`); the gallery files either side of
//! the current one are decoded ahead, up to 8 MB on disk. Text is kept in a
//! 32 MB cache. Both remember each file's size and modification time, so
//! after a refresh only a changed file is read again.
//!
//! The root view embeds the stage cached: it redraws only when it
//! notifies, which it does when the file, its place in the gallery or
//! what it shows changes, not on every change to the state.
//!
//! The stage takes keyboard focus in the [`STAGE`] key context: ← and →
//! move through the gallery, the vertical keys scroll text, Space and
//! Enter present, Esc returns to the gallery, or to the explorer with
//! fewer than two files checked. While the gallery shows it declares
//! [`GALLERY`](crate::keys::GALLERY) and hands the gallery its keys.
//!
//! Loading lives in `stage/loading.rs` and drawing in `stage/render.rs`.
//!
//! The presentation is this same stage, which the root view then lays out
//! alone: it keeps its file, caches and scroll positions. While presenting
//! it declares the [`PRESENTATION`] key context, where Space moves on and
//! Esc leaves, shows no position, and gives an image the whole window.

mod atlas;
pub(crate) use atlas::AtlasView;
mod audio;
mod cache;
pub(crate) mod color;
pub(crate) mod compare;
mod document_images;
mod empty;
mod find;
mod folder;
pub(crate) mod gallery;
mod grouping;
pub(crate) mod heif;
mod images;
mod inspector;
mod links;
pub(crate) mod load;
mod loading;
pub(crate) mod mermaid;
pub(crate) mod ocr;
mod pdf;
pub(crate) mod picture;
pub(crate) mod raw;
mod related;
mod render;
pub(crate) mod search;
mod storage;
mod table;
mod text;
mod video;
mod zoom;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use explorer::{HeldNode, Viewer};
use gpui_kit::component::slider::SliderState;
use gpui_kit::{
    App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable, Result,
    SharedString, Subscription, Task, Window, px,
};

use crate::audio::AudioEngine;
use crate::keys::{
    AtlasDismiss, LeavePresentation, NextFile, Present, PreviousFile, ToggleAudioLoop,
    ToggleAudioMute, ToggleTable,
};
use crate::state::{AppState, StateEvent};

use audio::AudioView;
use cache::Lru;
use compare::CompareView;
use find::StageFind;
use gallery::Gallery;
pub use gallery::GalleryProbe;
use images::StageImages;
use inspector::InspectorOverlay;
use load::Stamp;
use mermaid::MermaidFileView;
use pdf::PdfView;
use related::RelatedRail;
use search::StageSearch;
use storage::StorageView;
use table::{Cells, TableView};
use text::{Scroll, TextViews};
use video::{VideoProbe, VideoView};

/// Dropping a GPUI task alone cannot interrupt a blocking media tool.
struct Load {
    _task: Task<Result<()>>,
    stop: Arc<AtomicBool>,
}

impl Drop for Load {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// How much loaded text the stage keeps: 32 MB.
const TEXT_CACHE_BYTES: usize = 32 * 1024 * 1024;

const IMAGE_OCR_CACHE_SIZE: usize = 16;

/// Whether the Stage collapsible Related neighbor rail is open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum RelatedVisibility {
    #[default]
    Hidden,
    Open,
}

impl RelatedVisibility {
    const fn is_open(self) -> bool {
        matches!(self, Self::Open)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum StageMode {
    #[default]
    File,
    /// The gallery shows, not the file view.
    Gallery,
    /// Full-width hybrid search shows on the stage.
    Search,
    Compare,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum EmptyStage {
    #[default]
    None,
    Welcome,
    QuietEmpty,
    NoSelection,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum InspectorVisibility {
    #[default]
    Hidden,
    Open,
}

impl InspectorVisibility {
    fn is_open(self) -> bool {
        self == Self::Open
    }
}

/// What the state asks the stage to show. The stage redraws when it
/// changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Asked {
    staged: (u64, Option<HeldNode>),
    /// "2 / 3": `current`'s place in the gallery, and the gallery's size.
    /// Shown in the file view only.
    position: Option<(usize, usize)>,
    presenting: bool,
    mode: StageMode,
    check: Option<bool>,
    following: bool,
    /// Collapsible Related neighbor rail visibility.
    related: RelatedVisibility,
    inspector: InspectorVisibility,
    folder: Option<folder::Options>,
    folder_layout: crate::FolderLayout,
    /// The file view offers the way back to the gallery: two or more
    /// files are checked.
    back: Option<crate::StageView>,
    empty: EmptyStage,
}

impl Asked {
    fn is_gallery(self) -> bool {
        self.mode == StageMode::Gallery
    }

    fn is_search(self) -> bool {
        self.mode == StageMode::Search
    }

    fn is_compare(self) -> bool {
        self.mode == StageMode::Compare
    }

    fn has_bar(self) -> bool {
        self.position.is_some()
            || self.back.is_some()
            || ((self.check.is_some() || self.following) && !self.presenting)
    }

    fn of(state: &AppState, quick_view: bool) -> Self {
        if quick_view {
            return Self {
                staged: state.staged(),
                ..Self::default()
            };
        }
        let presenting = state.is_presenting();
        let mode = if state.shows_search() {
            StageMode::Search
        } else if state.shows_compare() {
            StageMode::Compare
        } else if state.shows_gallery() {
            StageMode::Gallery
        } else {
            StageMode::File
        };
        let folder = state
            .current_node()
            .filter(|_| mode == StageMode::File && state.stage_view() == crate::StageView::Folder)
            .map(|(e, id)| folder::Options::new(e, id));
        let file_view = !presenting && mode == StageMode::File && folder.is_none();
        let empty = if !file_view || state.current().is_some() {
            EmptyStage::None
        } else if state.is_empty() {
            if state.welcome_tips().is_hidden() {
                EmptyStage::QuietEmpty
            } else {
                EmptyStage::Welcome
            }
        } else if state.explorer().is_some() {
            EmptyStage::NoSelection
        } else {
            EmptyStage::None
        };
        Self {
            staged: state.staged(),
            position: state.position().filter(|_| file_view),
            presenting,
            mode,
            check: state.staged_check(),
            following: state.is_following_folder(),
            related: if state.shows_related() && file_view {
                RelatedVisibility::Open
            } else {
                RelatedVisibility::Hidden
            },
            inspector: if state.shows_inspector()
                && !presenting
                && (file_view || mode == StageMode::Compare)
            {
                InspectorVisibility::Open
            } else {
                InspectorVisibility::Hidden
            },
            folder,
            folder_layout: state.folder_layout(),
            back: match state.stage_view() {
                crate::StageView::FolderFile if file_view => Some(crate::StageView::Folder),
                crate::StageView::File if file_view && state.selected_count() >= 2 => {
                    Some(crate::StageView::Gallery)
                }
                _ => None,
            },
            empty,
        }
    }
}

/// The file asked for, as the stage reads it.
#[derive(Clone, Debug)]
struct File {
    staged: (u64, Option<HeldNode>),
    path: Arc<Path>,
    name: SharedString,
    /// The size the scan read, if it has.
    size: Option<u64>,
    /// The extension, or the name for a file without one: the code view's
    /// language.
    language: SharedString,
    /// Plain prose rather than code: the code view wraps it and numbers no
    /// lines.
    prose: bool,
    /// A tree built in memory, with no folder behind it: nothing is read.
    in_memory: bool,
}

/// What the stage shows.
#[derive(Clone, Debug)]
enum Content {
    Blank,
    /// An image file and its size in bytes.
    Image(File, u64),
    /// An audio file played in the Stage Waveform Player.
    Audio(File),
    /// A video file played in the Stage Video Preview Player.
    Video(File),
    Markdown(File),
    Code(File),
    Table(File),
    Mermaid(File),
    Pdf(File),
    Unsupported {
        name: SharedString,
        size: Option<u64>,
        why: Option<&'static str>,
    },
}

/// Which file the stage shows, in which viewer, as of which version. While
/// the file and the viewer stay, keyboard focus inside the view stays; while
/// the version stays too, nothing is read or rebuilt.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Showing {
    path: Arc<Path>,
    viewer: Viewer,
    /// `None` when the file could not be read.
    stamp: Option<Stamp>,
    sound_left: bool,
}

impl Showing {
    fn new(file: &File, viewer: Viewer, stamp: Option<Stamp>) -> Self {
        Self {
            path: Arc::clone(&file.path),
            viewer,
            stamp,
            sound_left: false,
        }
    }

    /// Whether `other` is the same file in the same viewer.
    fn same_view(&self, other: &Self) -> bool {
        self.path == other.path && self.viewer == other.viewer
    }
}

/// A text the stage has read, and the file version it came from.
#[derive(Clone, Debug)]
struct CachedText {
    stamp: Stamp,
    text: SharedString,
    table: Option<Arc<Cells>>,
}

#[derive(Clone, Debug)]
struct CachedOcr {
    stamp: Stamp,
    text: Arc<ocr::ImageText>,
}

#[derive(Default)]
struct OcrWorker {
    in_flight: Option<Task<()>>,
    provider_generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioPlayback {
    Idle,
    EngineOnly,
    Stage,
}

/// Audio playback telemetry exposed through [`StageProbe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct AudioProbe {
    playback: AudioPlayback,
    looping: bool,
    muted: bool,
    audition: crate::audio::player::AuditionMode,
    position_ms: u64,
    duration_ms: u64,
}

/// What the stage holds, for tests and probes: its caches, how often it
/// has rendered and how many reads it has shown.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StageProbe {
    renders: usize,
    loads: usize,
    images: usize,
    image_bytes: usize,
    document_images: usize,
    document_image_bytes: usize,
    texts: usize,
    text_bytes: usize,
    pdf_tiles: usize,
    pdf_link_bytes: usize,
    scroll: f32,
    wraps: bool,
    audio: AudioProbe,
    video: VideoProbe,
}

impl StageProbe {
    /// How many times the stage has rendered.
    #[must_use]
    pub fn renders(&self) -> usize {
        self.renders
    }

    /// How many reads have landed and been shown.
    #[must_use]
    pub fn loads(&self) -> usize {
        self.loads
    }

    /// How many images the image cache holds, decoded or decoding.
    #[must_use]
    pub fn images(&self) -> usize {
        self.images
    }

    /// How many bytes of decoded pixels the image cache holds.
    #[must_use]
    pub fn image_bytes(&self) -> usize {
        self.image_bytes
    }

    /// How many pictures of the Markdown document the stage holds.
    #[must_use]
    pub fn document_images(&self) -> usize {
        self.document_images
    }

    /// How many bytes of decoded pixels those pictures hold.
    #[must_use]
    pub fn document_image_bytes(&self) -> usize {
        self.document_image_bytes
    }

    /// How many texts the text cache holds.
    #[must_use]
    pub fn texts(&self) -> usize {
        self.texts
    }

    /// How many bytes of text the text cache holds.
    #[must_use]
    pub fn text_bytes(&self) -> usize {
        self.text_bytes
    }

    #[must_use]
    pub fn pdf_tiles(&self) -> usize {
        self.pdf_tiles
    }

    #[must_use]
    pub fn pdf_link_bytes(&self) -> usize {
        self.pdf_link_bytes
    }

    /// Whether the code view shows prose: lines wrapped, none numbered.
    #[must_use]
    pub fn wraps(&self) -> bool {
        self.wraps
    }

    /// How far the text on the stage is scrolled down, in pixels; 0 at
    /// the top and for anything but text.
    #[must_use]
    pub fn scroll(&self) -> f32 {
        self.scroll
    }

    /// Whether the Stage audio waveform player is currently playing.
    #[must_use]
    pub fn audio_playing(&self) -> bool {
        self.audio.playback == AudioPlayback::Stage
    }

    /// Whether the shared audio engine is actively playing any track (Stage
    /// player, video soundtrack, or inline gallery/search audition).
    #[must_use]
    pub fn audio_engine_playing(&self) -> bool {
        self.audio.playback != AudioPlayback::Idle
    }

    /// Whether loop playback is enabled on the audio engine.
    #[must_use]
    pub fn audio_looping(&self) -> bool {
        self.audio.looping
    }

    /// Whether the audio engine is muted.
    #[must_use]
    pub fn audio_muted(&self) -> bool {
        self.audio.muted
    }

    /// Whether Auto-Audition is enabled on the audio engine.
    #[must_use]
    pub fn audio_auto_audition(&self) -> bool {
        self.audio.audition.is_auto()
    }

    /// Active audio playhead position in milliseconds.
    #[must_use]
    pub fn audio_position_ms(&self) -> u64 {
        self.audio.position_ms
    }

    /// Active audio duration in milliseconds.
    #[must_use]
    pub fn audio_duration_ms(&self) -> u64 {
        self.audio.duration_ms
    }

    /// Whether the Stage video preview player is currently playing.
    #[must_use]
    pub fn video_playing(&self) -> bool {
        self.video.playing
    }

    /// Active video playhead position in milliseconds.
    #[must_use]
    pub fn video_position_ms(&self) -> u64 {
        self.video.position_ms
    }

    /// Active video duration in milliseconds.
    #[must_use]
    pub fn video_duration_ms(&self) -> u64 {
        self.video.duration_ms
    }

    /// Number of decoded frames currently buffered in the Stage video player.
    #[must_use]
    pub fn video_frames(&self) -> usize {
        self.video.frames
    }

    #[must_use]
    pub fn video_looping(&self) -> bool {
        self.video.looping
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum MermaidMode {
    #[default]
    Diagram,
    Source,
}

/// The stage pane. See the module docs.
pub(crate) struct Stage {
    state: Entity<AppState>,
    quick_view: bool,
    focus_handle: FocusHandle,
    asked: Asked,
    content: Content,
    /// What `content` shows, when it shows a file read from disk.
    showing: Option<Showing>,
    /// The read of the file asked for. Replacing it cancels the one before.
    load: Option<Load>,
    /// Stamps the gallery neighbours to decode ahead. Replaced likewise.
    preload: Option<Task<Result<()>>>,
    images: Entity<StageImages>,
    image_ocr: ocr::ImageOcr,
    ocr_cache: Lru<Arc<Path>, CachedOcr>,
    ocr_worker: OcrWorker,
    audio_engine: AudioEngine,
    audio: Entity<AudioView>,
    video: Entity<VideoView>,
    pdf: Entity<PdfView>,
    pdf_status: Option<pdf::Status>,
    zoom: zoom::Zoom,
    presents_check: bool,
    texts: Lru<Arc<Path>, CachedText>,
    text_views: TextViews,
    table: TableView,
    cells: Option<Arc<Cells>>,
    tables_as_text: bool,
    mermaid_file: Entity<MermaidFileView>,
    mermaid_mode: MermaidMode,
    find: StageFind,
    gallery: Entity<Gallery>,
    storage: Entity<StorageView>,
    atlas: Entity<AtlasView>,
    search: Entity<StageSearch>,
    compare: Entity<CompareView>,
    inspector: Entity<InspectorOverlay>,
    related: Entity<RelatedRail>,
    search_store: Option<std::path::PathBuf>,
    search_profile: crate::ModelProfile,
    heatmap: Option<crate::search::SemanticHeatmap>,
    heatmap_task: Option<Task<()>>,
    renders: usize,
    loads: usize,
    link: Option<links::FollowedLink>,
    heading_task: Option<Task<Result<()>>>,
    section: Option<(Arc<Path>, String)>,
    _markdown_observer: Subscription,
    _mermaid_observer: Subscription,
    _media_observers: [Subscription; 2],
    _compare_observer: Subscription,
    _state_events: Subscription,
    _observe: Subscription,
}

impl std::fmt::Debug for Stage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Stage")
            .field("asked", &self.asked)
            .field("content", &self.content)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PromotePath(pub(crate) std::path::PathBuf);

impl EventEmitter<PromotePath> for Stage {}

impl Focusable for Stage {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// The volume of the engine, whichever player shows it.
fn volume_slider(engine: &AudioEngine, cx: &mut App) -> Entity<SliderState> {
    cx.new(|_| {
        SliderState::new()
            .min(0.0)
            .max(1.0)
            .step(0.05)
            .default_value(engine.snapshot().volume)
    })
}

struct StageSubViews {
    audio: Entity<AudioView>,
    video: Entity<VideoView>,
    gallery: Entity<Gallery>,
    storage: Entity<StorageView>,
    atlas: Entity<AtlasView>,
    search: Entity<StageSearch>,
    compare: Entity<CompareView>,
    inspector: Entity<InspectorOverlay>,
    related: Entity<RelatedRail>,
}

impl Stage {
    fn build_sub_views(
        state: &Entity<AppState>,
        focus_handle: &FocusHandle,
        session: &crate::Session,
        audio_engine: &AudioEngine,
        quick_view: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (StageSubViews, crate::ModelProfile) {
        let disk_cache = session
            .thumbnail_cache_dir
            .clone()
            .map(|dir| Arc::new(gallery::disk_cache::DiskCache::new(dir)));
        let search_store = session.search_dir.clone();
        let search_profile =
            crate::search::resolve_profile(search_store.as_deref(), session.model_profile);
        let volume = volume_slider(audio_engine, cx);
        let audio = {
            let (state, eng, volume) = (state.clone(), audio_engine.clone(), volume.clone());
            cx.new(|cx| AudioView::new(state, eng, volume, quick_view, cx))
        };
        let video = {
            let (state, eng) = (state.clone(), audio_engine.clone());
            cx.new(|cx| VideoView::new(state, eng, volume, quick_view, cx))
        };
        let gallery = {
            let (state, focus, store, cache, eng) = (
                state.clone(),
                focus_handle.clone(),
                search_store.clone(),
                disk_cache.clone(),
                audio_engine.clone(),
            );
            cx.new(|cx| Gallery::new(state, focus, store, search_profile, cache, eng, cx))
        };
        let storage = {
            let (state, focus, store, cache) = (
                state.clone(),
                focus_handle.clone(),
                search_store,
                disk_cache.clone(),
            );
            cx.new(|cx| StorageView::new(state, focus, store, search_profile, cache, cx))
        };
        let atlas = {
            let (state, cache, eng) = (state.clone(), disk_cache.clone(), audio_engine.clone());
            cx.new(|cx| AtlasView::new(state, session, cache, eng, window, cx))
        };
        let search = {
            let (state, eng, cache) = (state.clone(), audio_engine.clone(), disk_cache.clone());
            cx.new(|cx| StageSearch::new(state, session, cache, eng, window, cx))
        };
        let compare = {
            let (state, eng, cache) = (state.clone(), audio_engine.clone(), disk_cache.clone());
            cx.new(|cx| CompareView::new(state, eng, cache, cx))
        };
        let inspector = {
            let state = state.clone();
            cx.new(|_| InspectorOverlay::new(state))
        };
        let related = {
            let state = state.clone();
            cx.new(|cx| RelatedRail::new(state, disk_cache, cx))
        };
        (
            StageSubViews {
                audio,
                video,
                gallery,
                storage,
                atlas,
                search,
                compare,
                inspector,
                related,
            },
            search_profile,
        )
    }

    pub(crate) fn new(
        state: Entity<AppState>,
        session: &crate::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_chrome(state, session, false, window, cx)
    }

    pub(crate) fn new_quick(
        state: Entity<AppState>,
        session: &crate::Session,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_chrome(state, session, true, window, cx)
    }

    fn with_chrome(
        state: Entity<AppState>,
        session: &crate::Session,
        quick_view: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        // The state changes on every key in the tree; the stage acts only
        // when what it is asked to show does.
        let observe = cx.observe_in(&state, window, |this, _, window, cx| this.sync(window, cx));
        let state_events = Self::wire_state_events(&state, window, cx);
        let focus_handle = cx.focus_handle();
        let audio_engine = AudioEngine::new(session.audio_output, cx.background_executor().clone());
        let search_store = session.search_dir.clone();
        let (views, search_profile) = Self::build_sub_views(
            &state,
            &focus_handle,
            session,
            &audio_engine,
            quick_view,
            window,
            cx,
        );
        let text_views = TextViews::new(window, cx);
        let images = cx.new(StageImages::new);
        cx.observe(&images, |this, _, cx| {
            this.ensure_image_ocr(cx);
            cx.notify();
        })
        .detach();
        let find = StageFind::new(window, cx);
        let markdown_observer =
            cx.observe_in(&text_views.markdown, window, |this, _, window, cx| {
                this.reveal_fragment(window, cx);
                this.reveal_match(window, cx);
                this.sync_markdown_find(cx);
                this.sync_related(false, window, cx);
            });
        let media_observers = Self::wire_media_observers(&views.audio, &views.video, window, cx);
        let pdf = Self::wire_pdf(window, cx);
        let mermaid_file = cx.new(MermaidFileView::new);
        let mermaid_observer = cx.observe(&mermaid_file, |_, _, cx| cx.notify());
        let compare_observer = cx.observe(&views.compare, |this, _, cx| {
            this.sync_inspector(false, cx);
        });
        let mut this = Self {
            state,
            quick_view,
            focus_handle,
            asked: Asked::default(),
            content: Content::Blank,
            showing: None,
            load: None,
            preload: None,
            images,
            image_ocr: session.image_ocr.clone(),
            ocr_cache: Lru::new(IMAGE_OCR_CACHE_SIZE),
            ocr_worker: OcrWorker::default(),
            audio_engine,
            audio: views.audio,
            video: views.video,
            pdf,
            pdf_status: None,
            zoom: zoom::Zoom::default(),
            presents_check: false,
            texts: Lru::new(TEXT_CACHE_BYTES),
            text_views,
            table: TableView::new(window, cx),
            cells: None,
            tables_as_text: false,
            mermaid_file,
            mermaid_mode: MermaidMode::Diagram,
            find,
            link: None,
            heading_task: None,
            section: None,
            _markdown_observer: markdown_observer,
            _mermaid_observer: mermaid_observer,
            _media_observers: media_observers,
            _compare_observer: compare_observer,
            _state_events: state_events,
            gallery: views.gallery,
            storage: views.storage,
            atlas: views.atlas,
            search: views.search,
            compare: views.compare,
            inspector: views.inspector,
            related: views.related,
            search_store,
            search_profile,
            heatmap: None,
            heatmap_task: None,
            renders: 0,
            loads: 0,
            _observe: observe,
        };
        this.sync(window, cx);
        this
    }

    fn wire_pdf(window: &mut Window, cx: &mut Context<Self>) -> Entity<PdfView> {
        let pdf = cx.new(PdfView::new);
        cx.observe(&pdf, |this, pdf, cx| {
            let status = pdf.read(cx).status();
            if this.pdf_status != status {
                this.pdf_status = status;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe_in(
            &pdf,
            window,
            |this, _, follow: &pdf::FollowAddress, window, cx| {
                if let Content::Pdf(file) = &this.content {
                    let source = Arc::clone(&file.path);
                    this.follow_address(&source, &follow.0, window, cx);
                }
            },
        )
        .detach();
        pdf
    }

    fn wire_media_observers(
        audio: &Entity<AudioView>,
        video: &Entity<VideoView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> [Subscription; 2] {
        [
            cx.observe_in(audio, window, |this, _, window, cx| {
                this.sync_related(false, window, cx);
            }),
            cx.observe_in(video, window, |this, _, window, cx| {
                this.sync_related(false, window, cx);
            }),
        ]
    }

    fn wire_state_events(
        state: &Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            state,
            window,
            |this, state, event: &StateEvent, window, cx| match *event {
                StateEvent::SearchOpened => {
                    this.search
                        .update(cx, |search, cx| search.focus_input(window, cx));
                }
                StateEvent::FindSimilarRequested => {
                    if let Some(seeds) = state.update(cx, |s, _| s.take_pending_similar()) {
                        this.search.update(cx, |search, cx| {
                            search.start_find_similar_seeds(seeds, window, cx);
                        });
                    }
                }
                StateEvent::SearchRestored => {
                    if let Some(recipe) = state.update(cx, |s, _| s.take_pending_recipe()) {
                        this.search
                            .update(cx, |search, cx| search.restore(recipe, window, cx));
                    }
                }
                StateEvent::SmartViewRequested => {
                    if let Some(view) = state.update(cx, |s, _| s.take_pending_smart_view()) {
                        this.search.update(cx, |search, cx| {
                            search.apply_smart_view(&view, window, cx);
                        });
                    }
                }
                StateEvent::ConceptRequested => {
                    if let Some(id) = state.update(cx, |s, _| s.take_pending_concept()) {
                        this.search.update(cx, |search, cx| {
                            search.apply_concept(&id, window, cx);
                        });
                    }
                }
                _ => {}
            },
        )
    }

    pub(crate) fn set_image_ocr(&mut self, ocr: ocr::ImageOcr, cx: &mut Context<Self>) {
        self.image_ocr = ocr;
        self.ocr_cache.drain().for_each(drop);
        self.ocr_worker.provider_generation = self.ocr_worker.provider_generation.wrapping_add(1);
        self.zoom.clear_text_selection();
        self.ensure_image_ocr(cx);
        cx.notify();
    }

    pub(super) fn current_image_text(&self) -> Option<Arc<ocr::ImageText>> {
        if self.asked.mode != StageMode::File || self.asked.folder.is_some() {
            return None;
        }
        let Content::Image(file, _) = &self.content else {
            return None;
        };
        let stamp = self
            .showing
            .as_ref()
            .filter(|showing| showing.path == file.path)
            .and_then(|showing| showing.stamp)?;
        self.ocr_cache
            .peek(&file.path)
            .filter(|entry| entry.stamp == stamp && !entry.text.is_empty())
            .map(|entry| Arc::clone(&entry.text))
    }

    pub(super) fn selected_image_text(&self) -> Option<String> {
        let sel = self.zoom.text.selection?;
        if sel.is_empty() {
            return None;
        }
        let text = self.current_image_text()?;
        let extracted = text.extract_text(sel);
        (!extracted.is_empty()).then_some(extracted)
    }

    pub(super) fn copy_image_text(
        &mut self,
        _: &gpui_kit::component::input::Copy,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(selected) = self.selected_image_text() {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(selected));
        } else {
            cx.propagate();
        }
    }

    pub(super) fn select_all_image_text(
        &mut self,
        _: &gpui_kit::component::input::SelectAll,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(sel) = self
            .current_image_text()
            .and_then(|text| text.all_selection())
        {
            self.zoom.text.selection = Some(sel);
            self.zoom.text.dragging = false;
            window.focus(&self.focus_handle, cx);
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    pub(crate) fn search(&self) -> &Entity<StageSearch> {
        &self.search
    }

    #[cfg(test)]
    pub(crate) fn gallery(&self) -> &Entity<Gallery> {
        &self.gallery
    }

    pub(crate) fn atlas(&self) -> &Entity<AtlasView> {
        &self.atlas
    }

    pub(crate) fn storage(&self) -> &Entity<StorageView> {
        &self.storage
    }

    pub(crate) fn forward_index_event(
        &mut self,
        event: &crate::explorer_panel::IndexEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let mut refresh_related = matches!(
            event,
            crate::explorer_panel::IndexEvent::IndexMoved
                | crate::explorer_panel::IndexEvent::Reconciled(
                    crate::search::library::ReconcileDelta::ReloadAll
                )
        );
        if let crate::explorer_panel::IndexEvent::ModelState { settings, .. } = event
            && self.search_profile != settings.profile
        {
            self.search_profile = settings.profile;
            refresh_related = true;
        }
        self.gallery
            .update(cx, |gallery, cx| gallery.handle_index_event(event, cx));
        self.storage
            .update(cx, |storage, cx| storage.handle_index_event(event, cx));
        self.atlas
            .update(cx, |atlas, cx| atlas.handle_index_event(event, cx));
        self.search
            .update(cx, |search, cx| search.handle_index_event(event, cx));
        if refresh_related {
            self.sync_related(true, window, cx);
        }
    }

    pub(crate) fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
            || self.search.read(cx).contains_focused(window, cx)
            || self.atlas.read(cx).contains_focused(window, cx)
            || self.related.read(cx).contains_focused(window, cx)
            || self.find.contains_focused(window, cx)
    }

    /// What the gallery holds, for tests and probes.
    pub(crate) fn gallery_probe(&self, cx: &App) -> GalleryProbe {
        self.gallery.read(cx).probe()
    }

    /// What the stage holds, for tests and probes.
    pub(crate) fn probe(&self, cx: &App) -> StageProbe {
        let scroll = match self.content {
            Content::Code(_) => self.text_views.code_scroll(cx),
            Content::Table(_) => self.table.scrolled(cx),
            Content::Markdown(_) => self.text_views.markdown_scroll(cx),
            Content::Pdf(_) => self.pdf.read(cx).scrolled(),
            Content::Blank
            | Content::Image(..)
            | Content::Audio(_)
            | Content::Video(_)
            | Content::Mermaid(_)
            | Content::Unsupported { .. } => px(0.),
        };
        let audio_snap = self.audio_engine.snapshot();
        StageProbe {
            scroll: scroll.as_f32(),
            wraps: self.text_views.code_wraps(),
            renders: self.renders,
            loads: self.loads,
            images: self.images.read(cx).len(),
            image_bytes: self.images.read(cx).bytes(),
            document_images: self.text_views.images.read(cx).len(),
            document_image_bytes: self.text_views.images.read(cx).bytes(),
            texts: self.texts.len(),
            text_bytes: self.texts.used(),
            pdf_tiles: self.pdf.read(cx).tiles(),
            pdf_link_bytes: self.pdf.read(cx).link_bytes(),
            audio: AudioProbe {
                playback: if self.audio.read(cx).is_playing() {
                    AudioPlayback::Stage
                } else if audio_snap.playing {
                    AudioPlayback::EngineOnly
                } else {
                    AudioPlayback::Idle
                },
                looping: audio_snap.looping,
                muted: audio_snap.muted,
                audition: audio_snap.audition,
                position_ms: audio_snap.position_ms,
                duration_ms: audio_snap.duration_ms,
            },
            video: self.video.read(cx).probe(),
        }
    }

    // Keys

    fn next_file(&mut self, _: &NextFile, _: &mut Window, cx: &mut Context<Self>) {
        if self.asked.is_compare() {
            self.compare.update(cx, CompareView::focus_next);
            return;
        }
        self.step(AppState::show_next, cx);
    }

    fn previous_file(&mut self, _: &PreviousFile, _: &mut Window, cx: &mut Context<Self>) {
        if self.asked.is_compare() {
            self.compare.update(cx, CompareView::focus_previous);
            return;
        }
        self.step(AppState::show_previous, cx);
    }

    fn step(
        &mut self,
        step: impl FnOnce(&mut AppState, &mut Context<AppState>),
        cx: &mut Context<Self>,
    ) {
        let from = self.state.read(cx).pointed(true);
        self.state.update(cx, step);
        if let Some((from, to)) = from.zip(self.state.read(cx).pointed(true)) {
            let showing = self.showing.as_ref().map(|showing| &*showing.path);
            self.zoom.step(showing, &from, to);
        }
    }

    fn present(&mut self, _: &Present, _: &mut Window, cx: &mut Context<Self>) {
        if self.asked.is_compare() {
            self.compare.update(cx, CompareView::toggle_active_audio);
            return;
        }
        if !self.asked.presenting && !self.asked.is_gallery() && self.asked.folder.is_none() {
            if matches!(self.content, Content::Audio(_)) {
                self.audio.update(cx, AudioView::toggle_play);
                return;
            }
            if matches!(self.content, Content::Video(_)) {
                self.video.update(cx, VideoView::toggle_play);
                return;
            }
        }
        self.state.update(cx, AppState::start_presenting);
    }

    pub(crate) fn toggle_check(&mut self, cx: &mut Context<Self>) {
        self.presents_check = self.asked.presenting;
        self.state.update(cx, AppState::toggle_staged_check);
    }

    fn shows_table(&self) -> Option<bool> {
        match &self.content {
            Content::Table(_) => Some(true),
            Content::Code(_) => self.cells.is_some().then_some(false),
            _ => None,
        }
    }

    fn shows_mermaid(&self) -> Option<bool> {
        match &self.content {
            Content::Mermaid(_) => Some(true),
            Content::Code(file) if mermaid::is_mermaid_file(&file.path) => {
                let within_limit =
                    self.showing
                        .as_ref()
                        .and_then(|s| s.stamp)
                        .is_none_or(|stamp| {
                            stamp.len() <= strikebrain_mermaid::MAX_SOURCE_BYTES as u64
                        });
                within_limit.then_some(false)
            }
            _ => None,
        }
    }

    fn has_bar(&self) -> bool {
        let has_controls = self.shows_table().is_some()
            || self.shows_mermaid().is_some()
            || matches!(self.content, Content::Pdf(_));
        self.asked.has_bar() || (!self.asked.presenting && has_controls)
    }

    pub(super) fn switch_mermaid_to_source(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let (Content::Mermaid(file), Some(stamp)) = (
            self.content.clone(),
            self.showing.as_ref().and_then(|showing| showing.stamp),
        ) else {
            return false;
        };
        let text = self.texts.get(&file.path).map_or_else(
            || self.mermaid_file.read(cx).source(),
            |cached| cached.text.clone(),
        );
        self.mermaid_mode = MermaidMode::Source;
        self.content = self.show_text(file, stamp, &text, window, cx);
        cx.notify();
        true
    }

    fn toggle_table(&mut self, _: &ToggleTable, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(as_mermaid) = self.shows_mermaid() {
            let (Content::Mermaid(file) | Content::Code(file), Some(stamp)) = (
                self.content.clone(),
                self.showing.as_ref().and_then(|showing| showing.stamp),
            ) else {
                return;
            };
            let text = self.texts.get(&file.path).map_or_else(
                || self.mermaid_file.read(cx).source(),
                |cached| cached.text.clone(),
            );
            self.mermaid_mode = if as_mermaid {
                MermaidMode::Source
            } else {
                MermaidMode::Diagram
            };
            self.focus_from_view(window, cx);
            if !as_mermaid {
                self.close_find(false, window, cx);
            }
            self.content = self.show_text(file, stamp, &text, window, cx);
            self.apply_find(true, cx);
            cx.notify();
            return;
        }
        let Some(as_table) = self.shows_table() else {
            return cx.propagate();
        };
        let (Content::Table(file) | Content::Code(file), Some(stamp), Some(cells)) = (
            self.content.clone(),
            self.showing.as_ref().and_then(|showing| showing.stamp),
            self.cells.clone(),
        ) else {
            return;
        };
        self.tables_as_text = as_table;
        self.focus_from_view(window, cx);
        self.content = self.show_text(file, stamp, cells.text(), window, cx);
        self.apply_find(true, cx);
        cx.notify();
    }

    fn toggle_audio_loop(&mut self, _: &ToggleAudioLoop, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.content, Content::Audio(_)) {
            self.audio.update(cx, AudioView::toggle_loop);
        } else if matches!(self.content, Content::Video(_)) {
            self.video.update(cx, VideoView::toggle_loop);
        }
    }

    fn toggle_audio_mute(&mut self, _: &ToggleAudioMute, _: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.content, Content::Audio(_)) {
            self.audio.update(cx, AudioView::toggle_mute);
        } else if matches!(self.content, Content::Video(_)) {
            self.video.update(cx, VideoView::toggle_mute);
        }
    }

    /// Esc in the file view, and its grid button: back to the gallery with
    /// keyboard focus on the stage, its ring showing after a key; with
    /// fewer than two files checked, Esc goes to the explorer.
    fn show_gallery(&mut self, key: bool, window: &mut Window, cx: &mut Context<Self>) {
        if key && self.zoom.clear_text_selection() {
            cx.notify();
            return;
        }
        if self.asked.is_compare() {
            self.state.update(cx, AppState::close_compare);
            window.focus(&self.focus_handle, cx);
            return;
        }
        if self.state.update(cx, AppState::show_gallery) {
            window.focus(&self.focus_handle, cx);
            if key {
                self.gallery.update(cx, Gallery::key_pressed);
            }
        } else if key {
            window.dispatch_action(Box::new(crate::keys::FocusExplorer), cx);
        }
    }

    fn leave_presentation(
        &mut self,
        _: &LeavePresentation,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.zoom.clear_text_selection() {
            cx.notify();
            return;
        }
        self.state.update(cx, AppState::stop_presenting);
        // Back in the gallery by a key: its focus ring shows.
        if self.state.read(cx).shows_gallery() {
            self.gallery.update(cx, Gallery::key_pressed);
        }
    }

    fn atlas_dismiss(&mut self, _: &AtlasDismiss, window: &mut Window, cx: &mut Context<Self>) {
        let handled = self.atlas.update(cx, AtlasView::dismiss);
        if !handled {
            window.dispatch_action(Box::new(crate::keys::FocusExplorer), cx);
        }
    }

    pub(crate) fn refresh_storage_for(
        &mut self,
        affected: &[std::path::PathBuf],
        mutation_rev: u64,
        deleted: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) {
        self.storage.update(cx, |storage, cx| {
            storage.rescan_for_mutation(affected, mutation_rev, deleted, cx);
        });
    }

    pub(crate) fn clear_storage_deleted(
        &mut self,
        restored: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) {
        self.storage.update(cx, |storage, cx| {
            storage.clear_verified_deletes(restored, cx);
        });
    }

    pub(crate) fn refresh_storage_all(&mut self, mutation_rev: u64, cx: &mut Context<Self>) {
        self.storage.update(cx, |storage, cx| {
            storage.rescan_all_for_mutation(mutation_rev, cx);
        });
    }

    pub(crate) fn compare_focus_handle(&self, cx: &App) -> FocusHandle {
        self.compare.read(cx).focus_handle()
    }

    pub(crate) fn active_compare_path(&self, cx: &App) -> Option<std::path::PathBuf> {
        self.asked
            .is_compare()
            .then(|| self.compare.read(cx).active_path())
            .flatten()
    }

    pub(super) fn sync_inspector(&mut self, force: bool, cx: &mut Context<Self>) {
        if !self.asked.inspector.is_open() || self.asked.presenting {
            self.inspector.update(cx, InspectorOverlay::clear);
            return;
        }
        let target = if self.asked.is_compare() {
            self.active_compare_path(cx)
        } else if self.asked.mode == StageMode::File && self.asked.folder.is_none() {
            self.asked_file(cx)
                .map(|f| f.path.to_path_buf())
                .or_else(|| self.showing.as_ref().map(|s| s.path.to_path_buf()))
        } else {
            None
        };
        let top_offset =
            if self.asked.is_compare() || (self.find.is_open() && self.can_find_in_file()) {
                52.0
            } else {
                12.0
            };
        let bottom_offset = if !self.asked.is_compare()
            && (matches!(self.content, Content::Image(..)) || self.has_bar())
        {
            56.0
        } else {
            12.0
        };
        self.inspector.update(cx, |inspector, cx| {
            inspector.set_insets(top_offset, bottom_offset, cx);
            inspector.sync_target(target, force, cx);
        });
    }

    pub(crate) fn release_handles_for(
        &mut self,
        paths: &[std::path::PathBuf],
        cx: &mut Context<Self>,
    ) -> Option<Arc<crate::video::VideoStream>> {
        self.compare
            .update(cx, |compare, _| compare.release_audition(paths));
        self.gallery
            .update(cx, |gallery, _| gallery.release_audition(paths));
        self.search
            .update(cx, |search, _| search.release_audition(paths));
        self.atlas
            .update(cx, |atlas, _| atlas.release_audition(paths));
        let touches = |target: &Path| paths.iter().any(|p| target.starts_with(p));
        if self.asked_file(cx).is_some_and(|file| touches(&file.path)) {
            self.load = None;
        }
        if let Some(playing) = self.audio_engine.snapshot().path
            && touches(&playing)
        {
            self.audio_engine.unload(&playing);
        }
        let mut cleared_content = false;
        let mut released_video = None;
        if let Content::Audio(file) = &self.content
            && touches(&file.path)
        {
            self.audio.update(cx, AudioView::clear);
            cleared_content = true;
        }
        if let Content::Video(file) = &self.content
            && touches(&file.path)
        {
            released_video = self.video.update(cx, VideoView::release_handles);
            cleared_content = true;
        }
        if cleared_content {
            self.content = Content::Blank;
            self.showing = None;
            self.load = None;
            cx.notify();
        }
        released_video
    }

    pub(crate) fn gallery_pointed(&self, cx: &App) -> Option<HeldNode> {
        let gallery_active = self.asked.is_gallery()
            || (self.asked.folder.is_some()
                && !matches!(
                    self.asked.folder_layout,
                    crate::FolderLayout::Storage | crate::FolderLayout::Atlas
                ));
        if gallery_active {
            self.gallery.read(cx).pointed_node(cx)
        } else {
            None
        }
    }

    pub(crate) fn storage_current_dir(&self, cx: &App) -> Option<std::path::PathBuf> {
        if self.asked.folder.is_some() && self.asked.folder_layout == crate::FolderLayout::Storage {
            self.storage.read(cx).current_dir()
        } else {
            None
        }
    }

    /// The path pointed to in Storage view (focused row or drilled-in folder),
    /// when Storage layout is showing.
    pub(crate) fn storage_pointed(&self, cx: &App) -> Option<std::path::PathBuf> {
        if self.asked.folder.is_some() && self.asked.folder_layout == crate::FolderLayout::Storage {
            self.storage.read(cx).pointed_path()
        } else {
            None
        }
    }

    pub(crate) fn atlas_pointed(&self, cx: &App) -> Option<std::path::PathBuf> {
        if self.asked.folder.is_some() && self.asked.folder_layout == crate::FolderLayout::Atlas {
            self.atlas.read(cx).pointed_path()
        } else {
            None
        }
    }

    pub(crate) const fn has_active_media(&self) -> bool {
        matches!(self.content, Content::Audio(_) | Content::Video(_))
    }

    pub(crate) fn seek_active_media_ms(&mut self, ms: u64, cx: &mut Context<Self>) -> bool {
        match self.content {
            Content::Audio(_) => {
                self.audio.update(cx, |audio, cx| audio.seek_ms(ms, cx));
                true
            }
            Content::Video(_) => {
                self.video.update(cx, |video, cx| video.seek_ms(ms, cx));
                true
            }
            _ => false,
        }
    }

    pub(crate) fn stop_active_media(&mut self, cx: &mut Context<Self>) -> bool {
        match self.content {
            Content::Audio(_) => {
                self.audio.update(cx, AudioView::stop);
                true
            }
            Content::Video(_) => {
                self.video.update(cx, VideoView::stop);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn toggle_auto_audition(&mut self, cx: &mut Context<Self>) -> bool {
        self.audio.update(cx, AudioView::toggle_auto_audition);
        true
    }

    /// Tab or shift-Tab brought keyboard focus to the stage: the gallery's
    /// focus ring shows, Storage focuses its list, or Stage Search focuses its query input.
    pub(crate) fn focused_by_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.asked.is_search() {
            self.search
                .update(cx, |search, cx| search.focus_input(window, cx));
        } else if self.asked.is_compare() {
            let handle = self.compare.read(cx).focus_handle();
            window.focus(&handle, cx);
        } else if self.asked.folder.is_some()
            && self.asked.folder_layout == crate::FolderLayout::Storage
        {
            self.storage.update(cx, StorageView::key_pressed);
        } else if self.asked.folder.is_some()
            && self.asked.folder_layout == crate::FolderLayout::Atlas
        {
            self.atlas
                .update(cx, |atlas, cx| atlas.focus_canvas(window, cx));
        } else if self.asked.is_gallery() || self.asked.folder.is_some() {
            self.gallery.update(cx, Gallery::key_pressed);
        }
    }

    fn scroll(&mut self, scroll: Scroll, cx: &mut Context<Self>) {
        if self.asked.is_compare() {
            return;
        }
        let state = self.state.read(cx);
        if state.stage_view() == crate::StageView::FolderFile
            && let Some((e, id)) = state.current_node()
        {
            let ext = e.tree().extension(id);
            let step_kind = if explorer::is_image_extension(ext) {
                Some(explorer::KindFilter::Images)
            } else if explorer::is_audio_extension(ext) {
                Some(explorer::KindFilter::Audio)
            } else if explorer::is_video_extension(ext) {
                Some(explorer::KindFilter::Video)
            } else {
                None
            };
            if let Some(kind) = step_kind {
                if matches!(scroll, Scroll::Up | Scroll::Down) {
                    let forward = matches!(scroll, Scroll::Down);
                    self.step(|state, cx| state.step_folder_of_kind(kind, forward, cx), cx);
                }
                return;
            }
        }
        match self.content {
            Content::Code(_) => self.text_views.scroll_code(scroll, cx),
            Content::Table(_) => self.table.scroll(scroll, cx),
            Content::Markdown(_) => self.text_views.scroll_markdown(scroll, cx),
            Content::Pdf(_) => self.pdf.update(cx, |pdf, cx| pdf.scroll(scroll, cx)),
            Content::Blank
            | Content::Image(..)
            | Content::Audio(_)
            | Content::Video(_)
            | Content::Mermaid(_)
            | Content::Unsupported { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, TestAppContext};

    use super::ocr::{ImageOcr, ImageText, NormRect, OcrLine};
    use super::{Content, File, Showing, Stage};
    use crate::Session;
    use crate::testing::{click_row, open_app};

    fn write_png(dir: &Path, name: &str, tone: u8) {
        let img = image::RgbImage::from_pixel(64, 64, image::Rgb([tone, tone, tone]));
        img.save(dir.join(name)).expect("write test png");
    }

    #[gpui_kit::test]
    fn a_diagram_left_for_another_file_is_released_and_draws_again(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        std::fs::write(root.join("flow.mmd"), "flowchart LR\nA --> B\n").unwrap();
        std::fs::write(root.join("notes.txt"), "notes").unwrap();
        let (handle, view) = open_app(cx, root.clone(), Session::default());
        let stage = view.read_with(cx, |v, _| v.stage_entity().clone());
        for (name, drawn) in [
            ("flow.mmd", Some("Flowchart")),
            ("notes.txt", None),
            ("flow.mmd", Some("Flowchart")),
        ] {
            click_row(cx, handle, &view, &root.join(name));
            for _ in 0..3 {
                cx.run_until_parked();
                cx.update_window(handle, |_, window, cx| window.render_frame(cx))
                    .unwrap();
            }
            let held = stage.read_with(cx, |s, cx| s.mermaid_file.read(cx).family_label());
            assert_eq!(held.as_deref(), drawn, "{name}");
        }
    }

    #[gpui_kit::test]
    fn rapid_image_switches_serialize_ocr_and_skip_intermediate_images(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = explorer::canonical(dir.path()).unwrap();
        write_png(&root, "a.png", 40);
        write_png(&root, "b.png", 80);
        write_png(&root, "c.png", 120);

        let (handle, view) = open_app(cx, root.clone(), Session::default());
        let stage = view.read_with(cx, |v, _| v.stage_entity().clone());
        let show_file = |cx: &mut TestAppContext, name: &str| {
            click_row(cx, handle, &view, &root.join(name));
            cx.run_until_parked();
        };

        show_file(cx, "b.png");
        let (showing_b, content_b) = stage.read_with(cx, |s, _| {
            let Content::Image(file, size) = &s.content else {
                panic!("expected image b");
            };
            (s.showing.clone(), (file.clone(), *size))
        });
        show_file(cx, "c.png");
        let (showing_c, content_c) = stage.read_with(cx, |s, _| {
            let Content::Image(file, size) = &s.content else {
                panic!("expected image c");
            };
            (s.showing.clone(), (file.clone(), *size))
        });
        show_file(cx, "a.png");

        let visited: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let visited_cb = Arc::clone(&visited);
        let active_cb = Arc::clone(&active);
        let max_cb = Arc::clone(&max_active);
        let provider = ImageOcr::Custom(Arc::new(move |path| {
            let now = active_cb.fetch_add(1, Ordering::SeqCst) + 1;
            max_cb.fetch_max(now, Ordering::SeqCst);
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_owned();
            visited_cb.lock().expect("lock visited").push(name.clone());
            active_cb.fetch_sub(1, Ordering::SeqCst);
            ImageText::new(vec![
                OcrLine::from_words(vec![(name, NormRect::from_bounds(0.1, 0.2, 0.5, 0.3))])
                    .unwrap(),
            ])
        }));

        let set_stage_image = |stage: &mut Stage,
                               showing: Option<Showing>,
                               pair: (File, u64),
                               cx: &mut gpui_kit::Context<Stage>| {
            stage.showing = showing;
            stage.content = Content::Image(pair.0, pair.1);
            stage.ensure_image_ocr(cx);
        };

        stage.update(cx, |s, cx| {
            s.set_image_ocr(provider, cx);
            assert!(s.ocr_worker.in_flight.is_some());
            set_stage_image(s, showing_b, content_b, cx);
            set_stage_image(s, showing_c, content_c, cx);
            assert!(s.ocr_worker.in_flight.is_some());
        });
        cx.run_until_parked();

        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert_eq!(
            *visited.lock().expect("lock visited"),
            vec!["a.png".to_owned(), "c.png".to_owned()]
        );
        stage.read_with(cx, |s, _| {
            assert!(s.ocr_worker.in_flight.is_none());
            assert_eq!(
                s.current_image_text().map(|t| t.full_text()),
                Some("c.png".to_owned())
            );
        });
    }
}
