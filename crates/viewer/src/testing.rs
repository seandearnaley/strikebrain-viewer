//! What the crate's own tests share: the app in a headless window, opened as
//! the binary opens it, with the Kit's root around the view.

use std::path::{Path, PathBuf};

use explorer::HeldNode;
use futures::FutureExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, InputEvent as _, KeyDownEvent, KeyUpEvent,
    Keystroke, TestAppContext, WindowBounds, WindowOptions, point, px, size,
};

use crate::search::backend::WIDTH;
use crate::{AppView, FolderLayout, Launch, Session};

/// Opens the app on the folder `root`, 1100 by 720, and lets it settle.
pub(crate) fn open_app(
    cx: &mut TestAppContext,
    root: PathBuf,
    session: Session,
) -> (AnyWindowHandle, Entity<AppView>) {
    let opening = cx.update(|cx| {
        gpui_kit::init(cx);
        crate::init(cx);
        let bounds = Bounds::new(point(px(0.), px(0.)), size(px(1100.), px(720.)));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            ..WindowOptions::default()
        };
        gpui_kit::open_window(options, cx, |window, cx| {
            cx.new(|cx| AppView::with_session(Launch::Folders(vec![root]), session, window, cx))
        })
    });
    cx.run_until_parked();
    opening
        .now_or_never()
        .expect("the window opened before the app settled")
        .expect("a headless window opens")
}

/// A folder of files on disk, indexed with vectors a test makes up.
pub(crate) struct Indexed {
    pub(crate) root: PathBuf,
    pub(crate) store: tempfile::TempDir,
    _files: tempfile::TempDir,
}

impl Indexed {
    /// Files by their names in the folder, each with its vector: pictures
    /// where the extension says so, and texts of their own names.
    pub(crate) fn new(files: &[(&str, Vec<f32>)]) -> Self {
        let dir = tempfile::tempdir().expect("a folder for the files");
        let indexed = Self {
            root: explorer::canonical(dir.path()).expect("the folder is there"),
            store: tempfile::tempdir().expect("a folder for the index"),
            _files: dir,
        };
        indexed.add(files);
        indexed
    }

    /// Writes and indexes these files too, or again.
    pub(crate) fn add(&self, files: &[(&str, Vec<f32>)]) {
        let paths: Vec<PathBuf> = files.iter().map(|(name, _)| self.root.join(name)).collect();
        for path in &paths {
            write_sample(path).expect("the file is written");
        }
        let vectors: Vec<_> = paths
            .iter()
            .zip(files)
            .map(|(path, (_, vector))| (path.as_path(), vector.clone(), Vec::new()))
            .collect();
        crate::search::seed_vectors_for_test(self.store.path(), &self.root, &vectors)
            .expect("the vectors are stored");
    }

    /// Opens the app on the folder, selected, in this layout.
    pub(crate) fn open(
        &self,
        cx: &mut TestAppContext,
        layout: FolderLayout,
    ) -> (AnyWindowHandle, Entity<AppView>) {
        let session = Session {
            search_dir: Some(self.store.path().to_owned()),
            folder_layout: layout,
            ..Session::default()
        };
        let (handle, view) = open_app(cx, self.root.clone(), session);
        click_row(cx, handle, &view, &self.root);
        cx.run_until_parked();
        (handle, view)
    }
}

pub(crate) fn picture_larger_as_png_than_as_jpeg(side: u32) -> image::RgbImage {
    image::RgbImage::from_fn(side, side, |x, y| {
        let grain = (x.wrapping_mul(7_919) ^ y.wrapping_mul(104_729)).wrapping_mul(x + 31 * y) >> 5;
        let [grain, ..] = (grain % 32).to_le_bytes();
        image::Rgb([220 - grain, 120 + grain, 40 + grain])
    })
}

fn write_sample(path: &Path) -> anyhow::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    if explorer::is_image_extension(&path.extension().unwrap_or_default().to_string_lossy()) {
        picture_larger_as_png_than_as_jpeg(200).save(path)?;
    } else {
        std::fs::write(
            path,
            path.file_name().unwrap_or_default().as_encoded_bytes(),
        )?;
    }
    Ok(())
}

/// Clicks the sidebar's row of what is at `path`, and lets nothing settle.
pub(crate) fn click_row(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    view: &Entity<AppView>,
    path: &Path,
) {
    let row = node_at(cx, view, path).index();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("row", row), cx);
    })
    .expect("the window is open");
}

pub(crate) fn press_and_release(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    key: &'static str,
) {
    let keystroke = Keystroke::parse(key).expect("a key's name");
    let down = KeyDownEvent {
        keystroke: keystroke.clone(),
        is_held: false,
        prefer_character_input: false,
    };
    let up = KeyUpEvent { keystroke };
    for event in [down.to_platform_input(), up.to_platform_input()] {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.dispatch_event(event, cx);
        })
        .expect("the window is open");
        cx.run_until_parked();
    }
}

pub(crate) fn node_at(cx: &mut TestAppContext, view: &Entity<AppView>, path: &Path) -> HeldNode {
    cx.read_entity(view, |view, cx| {
        let explorer = view.state().read(cx).explorer();
        let tree = explorer.expect("a tree is on screen").tree();
        tree.hold(tree.find_abs(path).expect("the tree lists the file"))
    })
}

/// A vector along dimension `a`, turned towards `b` until its cosine with
/// `a` is `cos`.
pub(crate) fn along(a: usize, b: usize, cos: f32) -> Vec<f32> {
    let mut vector = vec![0.0; WIDTH];
    vector[a] = cos;
    vector[b] = (1.0 - cos * cos).max(0.0).sqrt();
    vector
}
