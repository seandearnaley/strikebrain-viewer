//! Loading: following the state, reading the file asked for off the UI
//! thread, showing what lands, and decoding the gallery's neighbours
//! ahead. See the stage's module docs.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use explorer::{Viewer, is_image_extension};
use gpui_kit::{App, AppContext as _, Context, SharedString, Window};

use super::load::{self, Held, Loaded, Stamp};
use super::raw;
use super::related::{RelatedQuery, RelatedRail};
use super::{
    Asked, AtlasView, AudioView, CachedOcr, CachedText, Content, File, Load, Showing, Stage,
    StorageView,
};
use crate::search::slab_cache::MomentQuery;

impl Stage {
    /// Follows the state: starts reading a new file, and redraws when the
    /// gallery position changes, the presentation starts or ends, or the
    /// gallery shows or hides. While the gallery shows nothing is read for
    /// the file view; back from it, another file than the one the view last
    /// showed starts blank rather than showing the old one meanwhile. The
    /// gallery taking the file view's place takes keyboard focus from it,
    /// as Esc does: Back, from the code view, reaches here alone.
    pub(super) fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let asked = Asked::of(self.state.read(cx), self.quick_view);
        if asked == self.asked {
            self.reveal_fragment(window, cx);
            self.reveal_match(window, cx);
            self.reveal_seek(cx);
            self.reveal_heatmap(cx);
            return;
        }
        self.drop_link_if_its_document_was_left(asked, cx);
        let was = std::mem::replace(&mut self.asked, asked);
        self.presents_check &= asked.presenting && asked.staged == was.staged;
        let shows = |asked: Asked| (asked.presenting, asked.mode, asked.folder.is_some());
        if shows(was) != shows(asked) || !self.shows_asked_file(cx) {
            self.zoom.clear_crop();
        }
        if asked.presenting || asked.mode != super::StageMode::File || asked.folder.is_some() {
            self.close_find(false, window, cx);
        }
        if was.is_compare()
            && !asked.is_compare()
            && self.compare.read(cx).focus_handle().is_focused(window)
        {
            window.focus(&self.focus_handle, cx);
        }
        if was.is_search() && !asked.is_search() {
            self.search.update(cx, super::StageSearch::on_hidden);
            if self.search.read(cx).contains_focused(window, cx) {
                window.focus(&self.focus_handle, cx);
            }
        }
        self.sync_hidden_folder_views(was, asked, cx);
        let is_file_view = asked.mode == super::StageMode::File && asked.folder.is_none();
        self.sync_file_view_lifecycles(is_file_view, asked.presenting, cx);
        if asked.is_search() || asked.is_compare() {
            self.load = None;
            self.preload = None;
            self.clear_media_players(cx);
            self.sync_related(false, window, cx);
            self.sync_inspector(false, cx);
            cx.notify();
            return;
        }
        let left_folder = was.folder.is_some() || self.gallery.read(cx).holds_folder();
        if asked.folder.is_some() || left_folder {
            self.sync_active_folder_view(was, asked, cx);
        }
        if asked.folder.is_some() {
            self.load = None;
            self.preload = None;
            self.clear_media_players(cx);
            self.sync_related(false, window, cx);
            self.sync_inspector(false, cx);
            self.focus_from_view(window, cx);
            self.content = Content::Blank;
            self.showing = None;
            cx.notify();
            return;
        }
        if asked.is_gallery() {
            self.load = None;
            self.preload = None;
            self.clear_media_players(cx);
            if !was.is_gallery() {
                self.zoom = super::zoom::Zoom::default();
                self.focus_from_view(window, cx);
            }
        } else if asked.staged != was.staged || was.mode != super::StageMode::File {
            if was.mode != super::StageMode::File && !self.shows_asked_file(cx) {
                self.content = Content::Blank;
                self.showing = None;
            }
            self.start_load(window, cx);
        } else {
            self.reveal_fragment(window, cx);
        }
        let shape = |asked: Asked| {
            (
                asked.position,
                asked.presenting,
                asked.mode,
                asked.check,
                asked.following,
                asked.folder_layout,
                asked.related,
                asked.inspector,
                asked.back,
                asked.empty,
            )
        };
        self.sync_related(false, window, cx);
        self.sync_inspector(false, cx);
        if shape(asked) != shape(was) || was.folder.is_some() {
            cx.notify();
        }
    }

    fn sync_file_view_lifecycles(
        &mut self,
        is_file_view: bool,
        presenting: bool,
        cx: &mut Context<Self>,
    ) {
        if !is_file_view {
            self.images.update(cx, |images, cx| images.leave_stage(cx));
            self.zoom.clear_text_selection();
            self.text_views.leave_images(cx);
            self.mermaid_file.update(cx, super::MermaidFileView::rest);
            self.pdf.update(cx, |pdf, cx| pdf.rest(cx));
        }
        self.mermaid_file
            .update(cx, |view, cx| view.present(presenting, cx));
        self.pdf.update(cx, |pdf, cx| pdf.present(presenting, cx));
    }

    fn sync_hidden_folder_views(&mut self, was: Asked, asked: Asked, cx: &mut Context<Self>) {
        let active_folder =
            asked.mode == super::StageMode::File && !asked.presenting && asked.folder.is_some();
        let was_gallery_tiles = was.is_gallery()
            || (was.folder.is_some() && was.folder_layout == crate::FolderLayout::Gallery);
        let is_gallery_tiles = asked.is_gallery()
            || (active_folder && asked.folder_layout == crate::FolderLayout::Gallery);
        if was_gallery_tiles && !is_gallery_tiles {
            self.gallery
                .update(cx, |gallery, _| gallery.stop_audition());
        }
        let was_storage = was.folder.is_some() && was.folder_layout == crate::FolderLayout::Storage;
        let is_storage = active_folder && asked.folder_layout == crate::FolderLayout::Storage;
        if was_storage && !is_storage {
            self.storage.update(cx, StorageView::on_hidden);
        }
        let was_atlas = was.folder.is_some() && was.folder_layout == crate::FolderLayout::Atlas;
        let is_atlas = active_folder && asked.folder_layout == crate::FolderLayout::Atlas;
        if was_atlas && !is_atlas {
            self.atlas.update(cx, AtlasView::on_hidden);
        }
    }

    fn sync_active_folder_view(&mut self, was: Asked, asked: Asked, cx: &mut Context<Self>) {
        let active_folder =
            asked.mode == super::StageMode::File && !asked.presenting && asked.folder.is_some();
        if active_folder && asked.folder_layout == crate::FolderLayout::Storage {
            self.storage.update(cx, StorageView::sync);
        } else if active_folder && asked.folder_layout == crate::FolderLayout::Atlas {
            self.atlas.update(cx, AtlasView::sync);
        } else {
            self.gallery
                .update(cx, |gallery, cx| gallery.sync_folder(was.staged.1, cx));
        }
    }

    /// The file the state asks for, if any.
    pub(super) fn asked_file(&self, cx: &App) -> Option<File> {
        let state = self.state.read(cx);
        let tree = state.explorer()?.tree();
        let id = tree.node(self.asked.staged.1?)?;
        let name = tree.name(id);
        let extension = tree.extension(id);
        let language = if extension.is_empty() {
            name
        } else {
            extension
        };
        let path = tree.abs_path(id);
        Some(File {
            staged: self.asked.staged,
            // A tree built from paths alone lists relative paths, not files.
            in_memory: !path.is_absolute(),
            path: path.into(),
            name: name.to_owned().into(),
            size: tree.size(id),
            language: language.to_owned().into(),
            prose: super::text::is_prose(name, extension),
        })
    }

    fn shows_asked_file(&self, cx: &App) -> bool {
        self.asked_file(cx)
            .zip(self.showing.as_ref())
            .is_some_and(|(file, showing)| file.path == showing.path)
    }

    /// Reads the file asked for on the background executor, replacing any
    /// read still running.
    fn start_load(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load = None;
        self.preload = None;
        let Some(file) = self.asked_file(cx) else {
            return self.show(Content::Blank, None, window, cx);
        };
        if file.in_memory {
            // A tree from paths alone: its files are names, not files.
            let content = Content::Unsupported {
                name: file.name,
                size: file.size,
                why: None,
            };
            return self.show(content, None, window, cx);
        }
        if let Some(showing) = &mut self.showing
            && showing.path != file.path
        {
            self.audio_engine.stop();
            showing.sound_left = true;
        }
        let held = Held {
            shown: self
                .showing
                .as_ref()
                .filter(|showing| showing.path == file.path)
                .and_then(|showing| showing.stamp),
            text: self.texts.peek(&file.path).map(|text| text.stamp),
        };
        let (path, name) = (Arc::clone(&file.path), file.name.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let read_stop = Arc::clone(&stop);
        let task = cx.spawn_in(window, async move |this, cx| {
            let loaded = cx
                .background_spawn(async move { load::load(&path, &name, held, &read_stop) })
                .await;
            this.update_in(cx, |this, window, cx| {
                this.finish_load(file, loaded, window, cx);
            })
        });
        self.load = Some(Load { _task: task, stop });
    }

    /// The same file as on the stage, unchanged: its view stays as it is,
    /// scrolled, with its selection and focus.
    fn keep_showing(&mut self, file: &File, window: &mut Window, cx: &mut Context<Self>) {
        if let Content::Image(shown, _)
        | Content::Audio(shown)
        | Content::Video(shown)
        | Content::Markdown(shown)
        | Content::Table(shown)
        | Content::Mermaid(shown)
        | Content::Pdf(shown)
        | Content::Code(shown) = &mut self.content
        {
            shown.staged = file.staged;
        }
        if matches!(self.content, Content::Audio(_)) {
            self.hear_again(&file.path, cx);
        }
        self.pdf.update(cx, super::pdf::PdfView::retry_failed);
        self.refresh_pictures(cx);
        self.ensure_image_ocr(cx);
        self.reveal_fragment(window, cx);
        self.reveal_match(window, cx);
        self.reveal_seek(cx);
        self.reveal_heatmap(cx);
        self.preload_neighbours(cx);
    }

    /// Shows a read, if it is for the file still asked for.
    fn finish_load(
        &mut self,
        file: File,
        loaded: Loaded,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if file.staged != self.asked.staged {
            return;
        }
        self.load = None;
        let (content, showing) = match loaded {
            Loaded::Unchanged => return self.keep_showing(&file, window, cx),
            Loaded::Image(stamp) => {
                self.images.update(cx, |images, cx| {
                    images.prepare(&file.path, stamp, true, cx);
                });
                let showing = Showing::new(&file, Viewer::Image, Some(stamp));
                (Content::Image(file, stamp.len()), showing)
            }
            Loaded::Audio { stamp, decoded } => {
                self.finish_audio_load(&file, stamp, *decoded, cx);
                let showing = Showing::new(&file, Viewer::Audio, Some(stamp));
                (Content::Audio(file), showing)
            }
            Loaded::Video { stamp, playback } => {
                let seek = self.take_seek_for(&file.path, cx);
                self.video.update(cx, |video, cx| {
                    video.show(
                        Arc::clone(&file.path),
                        file.name.clone(),
                        stamp.len(),
                        *playback,
                        seek,
                        cx,
                    );
                });
                let showing = Showing::new(&file, Viewer::Video, Some(stamp));
                (Content::Video(file), showing)
            }
            Loaded::Text {
                viewer,
                stamp,
                text,
                table,
            } => {
                let read = text.map(|text| CachedText { stamp, text, table });
                let Some(pair) = self.apply_loaded_text(file, viewer, stamp, read, window, cx)
                else {
                    return self.start_load(window, cx);
                };
                pair
            }
            Loaded::Pdf { stamp, document } => {
                self.pdf.update(cx, |pdf, cx| {
                    pdf.show(document, file.name.clone(), cx);
                });
                let showing = Showing::new(&file, Viewer::Pdf, Some(stamp));
                (Content::Pdf(file), showing)
            }
            Loaded::Unreadable { len, why } => {
                let showing = Showing::new(&file, Viewer::Unsupported, None);
                let content = Content::Unsupported {
                    name: file.name,
                    size: Some(len),
                    why: Some(why),
                };
                (content, showing)
            }
            Loaded::Unsupported { len } => {
                let showing = Showing::new(&file, Viewer::Unsupported, None);
                let content = Content::Unsupported {
                    name: file.name,
                    size: len.or(file.size),
                    why: None,
                };
                (content, showing)
            }
        };
        self.loads += 1;
        self.show(content, Some(showing), window, cx);
        self.reveal_fragment(window, cx);
        self.reveal_match(window, cx);
        self.reveal_seek(cx);
        self.reveal_heatmap(cx);
        self.sync_related(false, window, cx);
        self.sync_inspector(true, cx);
        self.preload_neighbours(cx);
    }

    fn refresh_pictures(&mut self, cx: &mut Context<Self>) {
        if matches!(self.content, Content::Markdown(_)) {
            self.text_views.refresh_images(cx);
        }
        let stamp = self.showing.as_ref().and_then(|showing| showing.stamp);
        if let (Content::Image(shown, _), Some(stamp)) = (&self.content, stamp) {
            self.images.update(cx, |images, cx| {
                images.prepare(&shown.path, stamp, true, cx);
            });
        }
    }

    fn finish_audio_load(
        &mut self,
        file: &File,
        stamp: Stamp,
        decoded: crate::audio::DecodedAudio,
        cx: &mut Context<Self>,
    ) {
        let pending_seek = self.take_seek_for(&file.path, cx);
        self.audio.update(cx, |audio, cx| {
            audio.show(
                Arc::clone(&file.path),
                file.name.clone(),
                stamp.len(),
                decoded,
                pending_seek,
                cx,
            );
        });
        self.hear_again(&file.path, cx);
    }

    fn hear_again(&mut self, path: &Path, cx: &mut Context<Self>) {
        let showing = self.showing.as_mut().filter(|was| *was.path == *path);
        if showing.is_some_and(|was| std::mem::take(&mut was.sound_left)) {
            self.audio.update(cx, AudioView::audition_again);
        }
    }

    fn apply_loaded_text(
        &mut self,
        file: File,
        viewer: Viewer,
        stamp: Stamp,
        read: Option<CachedText>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<(Content, Showing)> {
        let CachedText { text, table, .. } = if let Some(read) = read {
            let table = read.table.as_ref().map_or(0, |table| table.bytes());
            let size = read.text.len() + table;
            self.texts
                .insert(Arc::clone(&file.path), read.clone(), size);
            read
        } else {
            self.texts.get(&file.path)?.clone()
        };
        let showing = Showing::new(&file, viewer, Some(stamp));
        self.cells = table;
        let content = if viewer == Viewer::Markdown {
            self.text_views.show_markdown(&file.path, stamp, &text, cx);
            Content::Markdown(file)
        } else {
            self.show_text(file, stamp, &text, window, cx)
        };
        Some((content, showing))
    }

    pub(super) fn show_text(
        &mut self,
        file: File,
        stamp: Stamp,
        text: &SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Content {
        if let Some(cells) = self.cells.as_ref().filter(|_| !self.tables_as_text) {
            self.table.show(&file.path, stamp, cells, window, cx);
            return Content::Table(file);
        }
        if super::mermaid::is_mermaid_file(&file.path)
            && self.mermaid_mode == super::MermaidMode::Diagram
            && text.len() <= strikebrain_mermaid::MAX_SOURCE_BYTES
        {
            self.mermaid_file.update(cx, |view, cx| {
                view.show(&file.path, stamp, file.name.clone(), text, cx);
            });
            return Content::Mermaid(file);
        }
        self.text_views.show_code(
            &file.path,
            stamp,
            text,
            &file.language,
            file.prose,
            window,
            cx,
        );
        Content::Code(file)
    }

    fn take_seek_for(&self, path: &Path, cx: &mut Context<Self>) -> Option<u64> {
        let matches = self
            .state
            .read(cx)
            .pending_seek()
            .is_some_and(|pending| pending.path.as_path() == path);
        if matches {
            self.state
                .update(cx, |s, _| s.take_pending_seek().map(|p| p.timestamp_ms))
        } else {
            None
        }
    }

    fn reveal_seek(&mut self, cx: &mut Context<Self>) {
        match &self.content {
            Content::Audio(file) => {
                if let Some(ms) = self.take_seek_for(&file.path, cx) {
                    self.audio.update(cx, |audio, cx| audio.seek_ms(ms, cx));
                }
            }
            Content::Video(file) => {
                if let Some(ms) = self.take_seek_for(&file.path, cx) {
                    self.video.update(cx, |video, cx| video.seek_ms(ms, cx));
                }
            }
            _ => {}
        }
    }

    pub(super) fn sync_related(&mut self, force: bool, window: &Window, cx: &mut Context<Self>) {
        if !self.asked.related.is_open() {
            self.related.update(cx, RelatedRail::clear);
            return;
        }
        let path: Option<Arc<Path>> = match &self.content {
            Content::Image(f, _)
            | Content::Audio(f)
            | Content::Video(f)
            | Content::Markdown(f)
            | Content::Table(f)
            | Content::Mermaid(f)
            | Content::Pdf(f)
            | Content::Code(f) => Some(Arc::clone(&f.path)),
            Content::Blank | Content::Unsupported { .. } => self.asked_file(cx).map(|f| f.path),
        };
        let query = RelatedQuery {
            store: self.search_store.clone(),
            profile: self.search_profile,
            roots: self.state.read(cx).root_folders(),
            moment: self.moment_on_stage(cx),
        };
        self.related.update(cx, |rail, cx| {
            rail.sync(path, query, force, window, cx);
        });
    }

    fn moment_on_stage(&self, cx: &App) -> Option<MomentQuery> {
        let played = |file: &File, at: Option<(Arc<Path>, u64)>| {
            at.filter(|(path, _)| *path == file.path)
                .map(|(_, ms)| MomentQuery::TimeMs(ms))
        };
        match &self.content {
            Content::Audio(file) => played(file, self.audio.read(cx).active_playback_ms()),
            Content::Video(file) => played(file, self.video.read(cx).active_playback_ms()),
            Content::Markdown(_) => {
                Some(MomentQuery::Fraction(self.text_views.markdown_fraction(cx)))
            }
            _ => None,
        }
    }

    fn clear_heatmap(&mut self, cx: &mut Context<Self>) {
        self.heatmap = None;
        self.heatmap_task = None;
        self.audio
            .update(cx, |audio, cx| audio.set_heatmap(None, cx));
        self.video
            .update(cx, |video, cx| video.set_heatmap(None, cx));
    }

    fn reveal_heatmap(&mut self, cx: &mut Context<Self>) {
        let shown_path: Option<Arc<Path>> = match &self.content {
            Content::Audio(f)
            | Content::Video(f)
            | Content::Code(f)
            | Content::Table(f)
            | Content::Mermaid(f)
            | Content::Markdown(f) => Some(Arc::clone(&f.path)),
            Content::Blank | Content::Image(..) | Content::Pdf(_) | Content::Unsupported { .. } => {
                None
            }
        };
        let Some(path) = shown_path else {
            return;
        };
        let matches = self
            .state
            .read(cx)
            .pending_heatmap()
            .is_some_and(|pending| pending.path.as_path() == path.as_ref());
        if !matches {
            return;
        }
        let Some(pending) = self.state.update(cx, |s, _| s.take_pending_heatmap()) else {
            return;
        };
        let Some(store) = self.search_store.clone() else {
            return;
        };
        let profile = self.search_profile;
        let roots = self.state.read(cx).root_folders();
        let text_contents = self.texts.peek(&path).map(|cached| cached.text.clone());
        let stamp = self.showing.as_ref().and_then(|showing| showing.stamp);
        let target_path = Arc::clone(&path);
        self.heatmap_task = Some(cx.spawn(async move |this, cx| {
            let heatmap = cx
                .background_spawn(async move {
                    crate::search::score_file_heatmap(
                        &store,
                        profile,
                        &roots,
                        &target_path,
                        &pending.query_vector,
                        text_contents.as_deref(),
                    )
                })
                .await;
            let _alive = this.update(cx, |this, cx| {
                if this
                    .showing
                    .as_ref()
                    .is_none_or(|now| now.path != path || now.stamp != stamp)
                {
                    return;
                }
                this.heatmap_task = None;
                this.heatmap.clone_from(&heatmap);
                match &this.content {
                    Content::Audio(_) => {
                        this.audio
                            .update(cx, |audio, cx| audio.set_heatmap(heatmap, cx));
                    }
                    Content::Video(_) => {
                        this.video
                            .update(cx, |video, cx| video.set_heatmap(heatmap, cx));
                    }
                    _ => {}
                }
                cx.notify();
            });
        }));
    }

    /// Stops and clears the Stage audio/video players and invalidates their
    /// held stamp so returning to the same unchanged file reloads its payload
    /// instead of hitting `Loaded::Unchanged` against an empty player.
    fn clear_media_players(&mut self, cx: &mut Context<Self>) {
        self.clear_heatmap(cx);
        self.audio.update(cx, AudioView::clear);
        self.video.update(cx, super::video::VideoView::clear);
        if matches!(self.content, Content::Audio(_) | Content::Video(_)) {
            self.content = Content::Blank;
            self.showing = None;
        }
    }

    /// Puts `content`, which shows `showing`, on the stage. Keyboard focus
    /// inside a view that is going away moves to the stage itself; it stays
    /// in a view that shows the same file in the same viewer, such as the
    /// code view after the file changed on disk.
    fn show(
        &mut self,
        content: Content,
        showing: Option<Showing>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(content, Content::Audio(_)) {
            self.audio.update(cx, AudioView::clear);
        }
        if !matches!(content, Content::Video(_)) {
            self.video.update(cx, super::video::VideoView::clear);
        }
        if !matches!(content, Content::Pdf(_)) {
            self.pdf.update(cx, super::pdf::PdfView::clear);
        }
        if !matches!(content, Content::Mermaid(_)) {
            self.mermaid_file.update(cx, super::MermaidFileView::clear);
        }
        if !matches!(content, Content::Image(..)) {
            self.images.update(cx, |images, cx| images.leave_stage(cx));
        }
        if !matches!(content, Content::Markdown(_)) {
            self.text_views.leave_images(cx);
        }
        let same_view = match (&self.showing, &showing) {
            (Some(was), Some(now)) => was.same_view(now),
            _ => false,
        };
        let stamp_of = |showing: &Option<Showing>| showing.as_ref().and_then(|now| now.stamp);
        if !same_view || stamp_of(&self.showing) != stamp_of(&showing) {
            self.clear_heatmap(cx);
            self.zoom.clear_text_selection();
        }
        if !same_view {
            self.zoom = self
                .zoom
                .arriving_at(showing.as_ref().map(|now| &*now.path));
            self.close_find(false, window, cx);
            self.focus_from_view(window, cx);
        }
        self.content = content;
        self.showing = showing;
        self.ensure_image_ocr(cx);
        if same_view && self.find.is_open() {
            self.apply_find(false, cx);
        }
        cx.notify();
    }

    pub(super) fn ensure_image_ocr(&mut self, cx: &mut Context<Self>) {
        if !self.image_ocr.is_enabled()
            || self.asked.mode != super::StageMode::File
            || self.asked.folder.is_some()
        {
            return;
        }
        let Content::Image(file, _) = &self.content else {
            return;
        };
        let Some(stamp) = self
            .showing
            .as_ref()
            .filter(|showing| showing.path == file.path)
            .and_then(|showing| showing.stamp)
        else {
            return;
        };
        if self
            .ocr_cache
            .peek(&file.path)
            .is_some_and(|entry| entry.stamp == stamp)
        {
            self.ocr_cache.get(&file.path);
            return;
        }
        if self.ocr_worker.in_flight.is_some() {
            return;
        }
        let Some(Ok(picture)) = self.images.read(cx).picture(&file.path) else {
            return;
        };
        let path = Arc::clone(&file.path);
        let image = Arc::clone(&picture.image);
        let ocr = self.image_ocr.clone();
        let task_path = Arc::clone(&path);
        let provider_gen = self.ocr_worker.provider_generation;
        let task = cx.spawn(async move |this, cx| {
            let text = cx
                .background_spawn(async move { Arc::new(ocr.recognize(&task_path, image)) })
                .await;
            let _alive = this.update(cx, |this, cx| {
                this.ocr_worker.in_flight = None;
                if provider_gen == this.ocr_worker.provider_generation {
                    this.ocr_cache
                        .insert(Arc::clone(&path), CachedOcr { stamp, text }, 1);
                    let still_showing = this
                        .showing
                        .as_ref()
                        .is_some_and(|now| now.path == path && now.stamp == Some(stamp))
                        && matches!(this.content, Content::Image(..));
                    if still_showing {
                        cx.notify();
                    }
                }
                this.ensure_image_ocr(cx);
            });
        });
        self.ocr_worker.in_flight = Some(task);
    }

    /// Keyboard focus inside the view on the stage, which is going away,
    /// moves to the stage itself.
    pub(super) fn focus_from_view(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_handle.contains_focused(window, cx) && !self.focus_handle.is_focused(window) {
            window.focus(&self.focus_handle, cx);
        }
    }

    /// Starts decoding the gallery images either side of the file on the
    /// stage, so ← and → find them ready.
    fn preload_neighbours(&mut self, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let Some(explorer) = state.explorer() else {
            return;
        };
        let tree = explorer.tree();
        let paths: Vec<Arc<Path>> = [state.neighbour(true), state.neighbour(false)]
            .into_iter()
            .flatten()
            .filter_map(|node| tree.node(node))
            .filter(|&id| is_image_extension(tree.extension(id)))
            .map(|id| tree.abs_path(id).into())
            .collect();
        if paths.is_empty() {
            return;
        }
        let staged = self.asked.staged;
        self.preload = Some(cx.spawn(async move |this, cx| {
            let stamped: Vec<(Arc<Path>, Stamp)> = cx
                .background_spawn(async move {
                    // A large picture is decoded only when asked for.
                    paths
                        .into_iter()
                        .filter_map(|path| load::stamp(&path).map(|stamp| (path, stamp)))
                        .filter(|(path, stamp)| {
                            stamp.len() <= load::PRELOAD_LIMIT || raw::is_raw(path)
                        })
                        .collect()
                })
                .await;
            this.update(cx, |this, cx| {
                if this.asked.staged != staged {
                    return;
                }
                this.images.update(cx, |images, cx| {
                    for (path, stamp) in stamped {
                        images.prepare(&path, stamp, false, cx);
                    }
                });
            })
        }));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::TestAppContext;

    use crate::testing::{Indexed, along};
    use crate::{AppState, FolderLayout};

    #[gpui_kit::test]
    fn the_strip_marks_the_text_it_was_scored_on(cx: &mut TestAppContext) {
        let passages = [along(0, 1, 0.95), along(0, 1, 0.2)].concat();
        let files = Indexed::new(&[("a.txt", passages)]);
        let (_, view) = files.open(cx, FolderLayout::default());
        let model = view.read_with(cx, |view, _| view.state().clone());
        let stage = view.read_with(cx, |view, _| view.stage_entity().clone());
        let a = files.root.join("a.txt");
        let query: Arc<[f32]> = along(0, 1, 1.0).into();
        let open_hit = |state: &mut AppState, cx: &mut gpui_kit::Context<AppState>| {
            state.open_search_hit(&a, None, None, Some(Arc::clone(&query)), false, cx);
        };
        let has_strip =
            |cx: &mut TestAppContext| stage.read_with(cx, |stage, _| stage.heatmap.is_some());

        model.update(cx, |state, cx| {
            let node = state.node_on_disk(&a).unwrap();
            state.show(node, cx);
        });
        cx.run_until_parked();
        assert!(!has_strip(cx));

        model.update(cx, open_hit);
        model.update(cx, AppState::refresh_and_land);
        cx.run_until_parked();
        assert!(has_strip(cx), "a rescan landed while it was scored");

        std::fs::write(&a, "other words, and more of them than before").unwrap();
        model.update(cx, AppState::refresh);
        cx.run_until_parked();
        assert!(!has_strip(cx), "the text changed");
    }

    #[gpui_kit::test]
    fn a_file_still_loading_is_let_go(cx: &mut TestAppContext) {
        let files = Indexed::new(&[("a.txt", along(0, 1, 1.0)), ("b.txt", along(0, 1, 1.0))]);
        let (_, view) = files.open(cx, FolderLayout::default());
        let model = view.read_with(cx, |view, _| view.state().clone());
        let stage = view.read_with(cx, |view, _| view.stage_entity().clone());
        let (a, b) = (files.root.join("a.txt"), files.root.join("b.txt"));
        let open = |cx: &mut TestAppContext, path: &std::path::Path| {
            model.update(cx, |state, cx| {
                let node = state.node_on_disk(path).unwrap();
                state.show(node, cx);
            });
        };
        open(cx, &a);
        cx.run_until_parked();
        open(cx, &b);
        stage.update(cx, |stage, cx| {
            assert!(stage.load.is_some());
            stage.release_handles_for(std::slice::from_ref(&a), cx);
            assert!(stage.load.is_some(), "another file's");
            stage.release_handles_for(&[b], cx);
            assert!(stage.load.is_none());
        });
    }
}
