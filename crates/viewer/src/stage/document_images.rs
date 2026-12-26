//! The pictures of the Markdown document on the stage, by the address the
//! document gives each. An address is the document's own `data:` or a path
//! below, beside or above it, as on a code host; any other shows as a
//! broken image, and nothing is asked of the disk or the network for it.
//!
//! The pictures drawn in a frame are read once it is done, two at a time,
//! and stay while they are on screen. The others go, those used longest
//! ago first, to keep the pixels within the budget, and all go with their
//! document. A picture on screen for which there is no room beside the
//! others there shows as broken until one of them leaves.

use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use gpui_kit::{
    App, AppContext as _, Context, EntityId, ImageCacheError, RenderImage, SharedUri, SvgRenderer,
    Task, Window,
};
use percent_encoding::percent_decode_str;

use super::cache::Lru;
use super::load::{self, Stamp};
use super::picture::{self, Decoded, Picture};

/// Some seven 3840 x 2160 screenshots (33 MB each).
const BUDGET: usize = 256 * 1024 * 1024;

const READS: usize = 2;

pub(crate) struct DocumentImages {
    document: Option<Arc<Path>>,
    images: Lru<SharedUri, Entry>,
    drawing: Drawn,
    on_screen: Drawn,
    view: Option<EntityId>,
    reading: HashMap<SharedUri, Task<()>>,
    refreshes: usize,
    svg: SvgRenderer,
}

#[derive(Default)]
struct Drawn {
    in_order: Vec<SharedUri>,
    all: HashSet<SharedUri>,
}

struct Entry {
    held: Held,
    stamp: Option<Stamp>,
    checked_at: usize,
}

enum Held {
    Picture(Decoded),
    NoRoom { bytes: usize },
}

enum Read {
    Unchanged,
    Fresh(Option<Stamp>, Decoded),
}

impl std::fmt::Debug for DocumentImages {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocumentImages")
            .field("document", &self.document)
            .field("images", &self.images.len())
            .field("bytes", &self.images.used())
            .finish_non_exhaustive()
    }
}

impl DocumentImages {
    pub(super) fn new(cx: &mut Context<Self>) -> Self {
        Self::with_budget(BUDGET, cx)
    }

    fn with_budget(budget: usize, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| release(this.images.drain(), cx))
            .detach();
        Self {
            document: None,
            images: Lru::new(budget),
            drawing: Drawn::default(),
            on_screen: Drawn::default(),
            view: None,
            reading: HashMap::new(),
            refreshes: 0,
            svg: cx.svg_renderer(),
        }
    }

    pub(super) fn len(&self) -> usize {
        self.images.len()
    }

    pub(super) fn bytes(&self) -> usize {
        self.images.used()
    }

    /// The pictures are those of `document` from now on. The same document
    /// again keeps them, each checked against its file.
    pub(super) fn open(&mut self, document: &Arc<Path>, cx: &mut Context<Self>) {
        if self.document.as_ref() == Some(document) {
            return self.refresh(cx);
        }
        self.document = Some(Arc::clone(document));
        self.reading.clear();
        self.drawing = Drawn::default();
        self.on_screen = Drawn::default();
        release(self.images.drain(), cx);
    }

    /// Checks each picture against its file, those on screen now and the
    /// others once they are drawn. What it showed stays until then.
    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.refreshes += 1;
        self.read_on_screen(cx);
    }

    /// The document is off the stage.
    pub(super) fn leave_stage(&mut self, cx: &mut App) {
        self.on_screen = Drawn::default();
        release(self.images.make_room(|_| false), cx);
    }

    /// What to draw of the picture at `url` in the frame being laid out:
    /// `None` until it is read.
    pub(super) fn draw(
        &mut self,
        url: &SharedUri,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
        self.view = Some(window.current_view());
        if self.drawing.in_order.is_empty() {
            let this = cx.weak_entity();
            window.defer(cx, move |_, cx| {
                let _alive = this.update(cx, |this, cx| {
                    this.on_screen = std::mem::take(&mut this.drawing);
                    this.read_on_screen(cx);
                });
            });
        }
        if self.drawing.all.insert(url.clone()) {
            self.drawing.in_order.push(url.clone());
        }
        match &self.images.get(url)?.held {
            Held::Picture(picture) => Some(picture.clone().map(|picture| picture.image)),
            Held::NoRoom { .. } => Some(Err(ImageCacheError::Asset("no room for it".into()))),
        }
    }

    fn read_on_screen(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<SharedUri> = self
            .on_screen
            .in_order
            .iter()
            .filter(|url| !self.reading.contains_key(*url) && self.is_to_read(url))
            .take(READS.saturating_sub(self.reading.len()))
            .cloned()
            .collect();
        for url in wanted {
            let task = self.read(url.clone(), cx);
            self.reading.insert(url, task);
        }
    }

    fn is_to_read(&self, url: &SharedUri) -> bool {
        let Some(entry) = self.images.peek(url) else {
            return true;
        };
        let may_have_changed = entry.checked_at != self.refreshes && !url.starts_with("data:");
        may_have_changed
            || matches!(entry.held, Held::NoRoom { bytes } if self.has_room_for(url, bytes))
    }

    /// Whether `bytes` of pixels fit beside the other pictures on screen. One
    /// on its own always does: the decoder bounds it.
    fn has_room_for(&self, url: &SharedUri, bytes: usize) -> bool {
        let others: usize = self
            .on_screen
            .in_order
            .iter()
            .filter(|other| *other != url)
            .filter_map(|other| self.images.cost(other))
            .sum();
        others == 0 || others.saturating_add(bytes) <= self.images.budget()
    }

    fn read(&self, url: SharedUri, cx: &Context<Self>) -> Task<()> {
        let folder = self.document.as_deref().and_then(Path::parent);
        let folder = folder.map(Path::to_path_buf);
        let held = self.images.peek(&url).and_then(|entry| match entry.held {
            Held::Picture(_) => entry.stamp,
            Held::NoRoom { .. } => None,
        });
        let (address, svg, asked_at) = (url.clone(), self.svg.clone(), self.refreshes);
        cx.spawn(async move |this, cx| {
            let read = cx
                .background_spawn(async move { read(folder.as_deref(), &address, held, &svg) })
                .await;
            let _alive = this.update(cx, |this, cx| {
                this.reading.remove(&url);
                this.landed(&url, read, asked_at, cx);
                this.read_on_screen(cx);
            });
        })
    }

    fn landed(&mut self, url: &SharedUri, read: Read, asked_at: usize, cx: &mut Context<Self>) {
        let (stamp, picture) = match read {
            Read::Unchanged => {
                if let Some(entry) = self.images.peek_mut(url) {
                    entry.checked_at = asked_at;
                }
                return;
            }
            Read::Fresh(stamp, picture) => (stamp, picture),
        };
        let bytes = picture.as_ref().map_or(0, Picture::bytes);
        let (held, cost) = if self.has_room_for(url, bytes) {
            (Held::Picture(picture), bytes)
        } else {
            (Held::NoRoom { bytes }, 0)
        };
        let entry = Entry {
            held,
            stamp,
            checked_at: asked_at,
        };
        let on_screen = &self.on_screen.all;
        let is_on_screen = |url: &SharedUri| on_screen.contains(url);
        let mut evicted = self
            .images
            .insert_keeping(url.clone(), entry, 0, is_on_screen);
        evicted.extend(self.images.set_cost(url, cost, is_on_screen));
        release(evicted, cx);
        if let Some(view) = self.view {
            (**cx).notify(view);
        }
    }
}

fn release(entries: impl IntoIterator<Item = Entry>, cx: &mut App) {
    for entry in entries {
        if let Held::Picture(Ok(picture)) = entry.held {
            cx.drop_image(picture.image, None);
        }
    }
}

fn read(folder: Option<&Path>, url: &str, held: Option<Stamp>, svg: &SvgRenderer) -> Read {
    if let Ok(data) = data_url::DataUrl::process(url) {
        let picture = data
            .decode_to_vec()
            .map_err(|_| ImageCacheError::Asset("not base64".into()))
            .and_then(|(bytes, _fragment)| picture::decode(&bytes, svg));
        return Read::Fresh(None, picture);
    }
    let Some(path) = folder.and_then(|folder| file_at(folder, url)) else {
        let elsewhere = ImageCacheError::Asset("not a path from the document".into());
        return Read::Fresh(None, Err(elsewhere));
    };
    if held.is_some() && load::stamp(&path) == held {
        return Read::Unchanged;
    }
    match load::read_whole_picture(&path) {
        Ok((stamp, bytes)) => Read::Fresh(Some(stamp), picture::decode(&bytes, svg)),
        Err(err) => Read::Fresh(None, Err(err.into())),
    }
}

/// The file a relative address names: as it is written, or else with its
/// `%20` and the like decoded, when that is the file there is.
fn file_at(folder: &Path, url: &str) -> Option<PathBuf> {
    let path = relative_path(url)?;
    let written = folder.join(path);
    let decoded = percent_decode_str(path).decode_utf8().ok();
    let meant = decoded.filter(|path| stays_with_the_document(path));
    let meant = meant.map(|path| folder.join(&*path));
    Some(
        meant
            .filter(|meant| !written.exists() && meant.exists())
            .unwrap_or(written),
    )
}

/// The path in `url` when it is a relative one, without any `?query` or
/// `#fragment`.
fn relative_path(url: &str) -> Option<&str> {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    stays_with_the_document(path).then_some(path)
}

/// Whether a path has no scheme, no leading `/` (a code host reads that from
/// the repository's root, which a file does not know), and something in it.
///
/// Nor a leading `\`: on Windows `\\host\share` names another computer, and
/// opening a file there signs in to it.
fn stays_with_the_document(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or(path);
    let is_relative = Path::new(path).components().all(|part| {
        matches!(
            part,
            Component::Normal(_) | Component::CurDir | Component::ParentDir
        )
    });
    !path.is_empty() && !path.starts_with(['/', '\\']) && !first.contains(':') && is_relative
}

#[cfg(test)]
mod tests {
    use gpui_kit::{Entity, TestAppContext};

    use super::*;
    use crate::stage::picture::fixtures;

    #[test]
    fn only_a_relative_path_is_read_from_the_files_folder() {
        for (url, path) in [
            ("banner.webp", "banner.webp"),
            ("assets/readme/banner.webp", "assets/readme/banner.webp"),
            ("./a.png", "./a.png"),
            ("../shared/a.png", "../shared/a.png"),
            ("a.png?raw=true", "a.png"),
            ("a.svg#dark", "a.svg"),
            ("notes/12:30.png", "notes/12:30.png"),
        ] {
            assert_eq!(relative_path(url), Some(path), "{url}");
        }
        for url in [
            "https://example.com/a.png",
            "file:///etc/a.png",
            "data:image/png;base64,iVBORw0KGgo=",
            "/assets/a.png",
            r"\\host\share\a.png",
            r"\a.png",
            "//host/share/a.png",
            "#heading",
            "?raw=true",
            "",
        ] {
            assert_eq!(relative_path(url), None, "{url}");
        }
    }

    #[test]
    fn a_markdown_image_comes_from_the_folder_its_own_data_or_nowhere() {
        let docs = Path::new("/repo/docs");
        assert_eq!(
            file_at(docs, "img/a.png?raw=true").as_deref(),
            Some(Path::new("/repo/docs/img/a.png"))
        );
        for url in [
            "https://example.com/a.png",
            "/etc/a.png",
            "%2Fetc/a.png",
            "%5C%5Chost/share/a.png",
        ] {
            let file = file_at(docs, url);
            assert!(file.is_none_or(|file| file.starts_with(docs)), "{url}");
        }

        let tmp = tempfile::tempdir().unwrap();
        for (url, name) in [
            ("my%20photo.png", "my photo.png"),
            ("a%23b.png", "a#b.png"),
            ("100%25.png", "100%.png"),
        ] {
            let path = tmp.path().join(name);
            std::fs::write(&path, b"x").unwrap();
            assert_eq!(file_at(tmp.path(), url), Some(path), "{url}");
        }
        let written = tmp.path().join("my%20photo.png");
        std::fs::write(&written, b"x").unwrap();
        assert_eq!(file_at(tmp.path(), "my%20photo.png"), Some(written));
    }

    fn decoded(read: Read) -> Decoded {
        match read {
            Read::Fresh(_, picture) => picture,
            Read::Unchanged => panic!("nothing was held"),
        }
    }

    #[gpui_kit::test]
    fn a_document_shows_no_svg_that_links_to_another_file(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let target = fixtures::red_png(dir.path());
        let svg = cx.update(|cx| cx.svg_renderer());
        let shows = |folder, url: &str| decoded(read(folder, url, None, &svg)).is_ok();
        assert!(shows(Some(dir.path()), "red.png"));
        for (how, bytes) in fixtures::svgs_linked_to(&target) {
            std::fs::write(dir.path().join("link.svg"), &bytes).unwrap();
            assert!(!shows(Some(dir.path()), "link.svg"), "{how}, from a file");
            let data = fixtures::data_url("image/svg+xml", &bytes);
            assert!(!shows(None, &data), "{how}, from the document");
        }
        let own = fixtures::data_url("image/svg+xml", fixtures::svg_of("").as_bytes());
        assert!(shows(None, &own));
        assert!(!shows(None, "red.png"));
        assert!(!shows(Some(dir.path()), target.to_str().unwrap()));
        assert!(!shows(Some(dir.path()), "https://example.com/red.png"));

        fixtures::sparse_bitmap(&dir.path().join("large.bmp"), 16_400);
        assert!(!shows(Some(dir.path()), "large.bmp"));
    }

    fn draw(cx: &mut TestAppContext, images: &Entity<DocumentImages>, urls: &[&str]) {
        images.update(cx, |images, cx| {
            let urls = urls.iter().map(|url| SharedUri::from((*url).to_owned()));
            images.on_screen = Drawn {
                in_order: urls.clone().collect(),
                all: urls.collect(),
            };
            images.read_on_screen(cx);
        });
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn pictures_on_screen_stay_and_the_others_make_room(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        for (name, side) in [("a", 64), ("b", 64), ("c", 64), ("large", 128)] {
            image::RgbaImage::new(side, side)
                .save(dir.path().join(format!("{name}.png")))
                .unwrap();
        }
        // 64 x 64 is 16 KB of pixels: two fit in 40 KB, a third does not.
        let images = cx.new(|cx| DocumentImages::with_budget(40 * 1024, cx));
        let document: Arc<Path> = dir.path().join("a.md").into();
        images.update(cx, |images, cx| images.open(&document, cx));
        let shown = |cx: &mut TestAppContext| {
            images.update(cx, |images, _| {
                let is_shown = |entry: &Entry| matches!(entry.held, Held::Picture(Ok(_)));
                let shown = images.images.iter().filter(|(_, entry)| is_shown(entry));
                let mut names: Vec<String> = shown.map(|(url, _)| url.to_string()).collect();
                names.sort_unstable();
                names.concat()
            })
        };
        draw(cx, &images, &["a.png", "b.png", "c.png"]);
        assert_eq!(shown(cx), "a.pngb.png", "no room for a third beside them");
        draw(cx, &images, &["b.png", "c.png"]);
        assert_eq!(shown(cx), "b.pngc.png", "there is, once one leaves");
        draw(cx, &images, &["large.png"]);
        assert_eq!(shown(cx), "large.png");
        images.update(cx, |images, cx| images.leave_stage(cx));
        assert_eq!(shown(cx), "");
    }
}
