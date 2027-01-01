//! The stage's decoded images: at most 8 of them and 512 MB of pixels.
//!
//! The image on the stage and its gallery neighbours are here: the stage
//! readies each with [`StageImages::prepare`]. Each entry remembers the
//! stamp of the file it was decoded from, so a file that changed on disk
//! decodes again while an unchanged one keeps its pixels.
//!
//! An image's size is known once it is decoded, every frame of an
//! animation counted: the cache then makes room for it, evicting the
//! images used longest ago and their GPU textures, but never the one on the
//! stage, which stays whatever its size until it leaves.

use std::path::Path;
use std::sync::Arc;

use gpui_kit::{App, AppContext as _, Context, ImageCacheError, SvgRenderer, Task};

use super::cache::Lru;
use super::load::Stamp;
use super::picture::{self, Decoded, Picture};

const IMAGE_CACHE_SIZE: usize = 8;

/// How many bytes of decoded pixels the stage keeps: 512 MB, some five
/// 24-megapixel photos (96 MB each) or two 8000 x 6000 ones (183 MB).
const IMAGE_CACHE_BYTES: usize = 512 * 1024 * 1024;

pub(crate) struct StageImages {
    images: Lru<Arc<Path>, Entry>,
    on_stage: Option<Arc<Path>>,
    svg: SvgRenderer,
}

impl std::fmt::Debug for StageImages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StageImages")
            .field("images", &self.images.len())
            .field("bytes", &self.images.used())
            .finish_non_exhaustive()
    }
}

struct Entry {
    stamp: Stamp,
    picture: Option<Decoded>,
    _decoding: Task<()>,
}

impl StageImages {
    pub(crate) fn new(cx: &mut Context<Self>) -> Self {
        Self::with_budget(IMAGE_CACHE_BYTES, cx)
    }

    fn with_budget(bytes: usize, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| release(this.images.drain(), cx))
            .detach();
        Self {
            images: Lru::with_max_len(bytes, IMAGE_CACHE_SIZE),
            on_stage: None,
            svg: cx.svg_renderer(),
        }
    }

    /// How many images the cache holds, loading or loaded.
    pub(crate) fn len(&self) -> usize {
        self.images.len()
    }

    /// How many bytes of decoded pixels the cache holds.
    pub(crate) fn bytes(&self) -> usize {
        self.images.used()
    }

    /// The image at `path`, once it is decoded or has failed to.
    pub(super) fn picture(&self, path: &Arc<Path>) -> Option<&Decoded> {
        self.images.peek(path)?.picture.as_ref()
    }

    /// No image is on the stage: every image may go to make room.
    pub(crate) fn leave_stage(&mut self, cx: &mut App) {
        self.on_stage = None;
        self.make_room(cx);
    }

    /// Readies the image at `path` as the file is now (`stamp`) and marks it
    /// used: starts decoding it unless it is decoded or decoding already.
    /// With `on_stage`, it is the image the stage shows from now on.
    pub(crate) fn prepare(
        &mut self,
        path: &Arc<Path>,
        stamp: Stamp,
        on_stage: bool,
        cx: &mut Context<Self>,
    ) {
        if on_stage {
            self.on_stage = Some(Arc::clone(path));
        }
        let current = self.images.get(path).is_some_and(|entry| {
            let unread = matches!(entry.picture, Some(Err(ImageCacheError::Io(_))));
            entry.stamp == stamp && !unread
        });
        if !current {
            let entry = Entry {
                stamp,
                picture: None,
                _decoding: self.decode(Arc::clone(path), cx),
            };
            let on_stage = self.on_stage.as_ref();
            let evicted = self
                .images
                .insert_keeping(Arc::clone(path), entry, 0, |key| Some(key) == on_stage);
            release(evicted, cx);
        }
        self.make_room(cx);
    }

    fn decode(&self, path: Arc<Path>, cx: &Context<Self>) -> Task<()> {
        let (read_path, svg) = (Arc::clone(&path), self.svg.clone());
        cx.spawn(async move |this, cx| {
            let picture = cx
                .background_spawn(async move { picture::read(&read_path, &svg) })
                .await;
            let _alive = this.update(cx, |this, cx| this.decoded(&path, picture, cx));
        })
    }

    fn decoded(&mut self, path: &Arc<Path>, picture: Decoded, cx: &mut Context<Self>) {
        let Some(entry) = self.images.peek_mut(path) else {
            return;
        };
        let bytes = picture.as_ref().map_or(0, Picture::bytes);
        entry.picture = Some(picture);
        let on_stage = self.on_stage.as_ref();
        let evicted = self
            .images
            .set_cost(path, bytes, |key| Some(key) == on_stage);
        release(evicted, cx);
        if on_stage == Some(path) {
            cx.notify();
        }
    }

    fn make_room(&mut self, cx: &mut App) {
        let on_stage = self.on_stage.as_ref();
        let evicted = self.images.make_room(|key| Some(key) == on_stage);
        release(evicted, cx);
    }
}

fn release(entries: impl IntoIterator<Item = Entry>, cx: &mut App) {
    for entry in entries {
        if let Some(Ok(picture)) = entry.picture {
            cx.drop_image(picture.image, None);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use gpui_kit::{AppContext as _, Entity, TestAppContext};

    use super::StageImages;
    use crate::stage::load;

    fn png(dir: &Path, name: &str, side: u32) -> PathBuf {
        let path = dir.join(name);
        image::RgbaImage::from_pixel(side, side, image::Rgba([10, 20, 30, 255]))
            .save(&path)
            .unwrap();
        path
    }

    #[gpui_kit::test]
    fn decoded_pixels_stay_within_the_budget_but_the_stage_keeps_its_image(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        // 64 x 64 is 16 KB of pixels: three fit in 50 KB, a fourth does not.
        let small: Vec<PathBuf> = (0..4)
            .map(|ix| png(dir.path(), &format!("{ix}.png"), 64))
            .collect();
        let large = png(dir.path(), "large.png", 128);
        let images: Entity<StageImages> = cx.new(|cx| StageImages::with_budget(50 * 1024, cx));
        let prepare = |cx: &mut TestAppContext, path: &Path, on_stage: bool| {
            let stamp = load::stamp(path).unwrap();
            images.update(cx, |images, cx| {
                images.prepare(&Arc::from(path), stamp, on_stage, cx);
            });
            cx.run_until_parked();
        };
        let held = |cx: &mut TestAppContext| {
            images.update(cx, |images, _| (images.len(), images.bytes() / 1024))
        };
        for path in &small[..3] {
            prepare(cx, path, false);
        }
        assert_eq!(held(cx), (3, 48));
        prepare(cx, &small[3], true);
        assert_eq!(held(cx), (3, 48), "the oldest went");

        // A picture on the stage larger than the whole budget stays alone.
        prepare(cx, &large, true);
        assert_eq!(held(cx), (1, 64));
        // A neighbour decoded beside it makes no room for itself.
        prepare(cx, &small[0], false);
        assert_eq!(held(cx), (1, 64));
        // Off the stage, it goes.
        images.update(cx, |images, cx| images.leave_stage(cx));
        assert_eq!(held(cx), (0, 0));
    }

    #[gpui_kit::test]
    fn a_failed_read_is_tried_again_and_a_broken_file_is_not(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path: Arc<Path> = png(dir.path(), "a.png", 64).into();
        let broken: Arc<Path> = dir.path().join("broken.png").into();
        std::fs::write(&broken, b"\x89PNG\r\n\x1a\nand no more").unwrap();
        let (stamp, of_broken) = (load::stamp(&path).unwrap(), load::stamp(&broken).unwrap());
        let away = dir.path().join("away.png");
        std::fs::rename(&path, &away).unwrap();

        let images: Entity<StageImages> = cx.new(StageImages::new);
        let prepare = |cx: &mut TestAppContext| {
            images.update(cx, |images, cx| {
                images.prepare(&path, stamp, true, cx);
                images.prepare(&broken, of_broken, false, cx);
                [&path, &broken].map(|path| images.picture(path).map(Result::is_ok))
            })
        };
        assert_eq!(prepare(cx), [None, None]);
        cx.run_until_parked();
        assert_eq!(prepare(cx), [None, Some(false)]);
        cx.run_until_parked();
        std::fs::rename(&away, &path).unwrap();
        prepare(cx);
        cx.run_until_parked();
        assert_eq!(prepare(cx), [Some(true), Some(false)]);
    }
}
