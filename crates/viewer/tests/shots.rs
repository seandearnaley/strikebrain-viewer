//! `just shot`: renders key states of the real app with GPUI's offscreen
//! renderer (Metal on macOS) and writes them to `target/shots/*.png`, so a
//! person or an agent can look at the interface without a window.
//!
//! Not a test suite: `cargo test` and nextest skip it (`test = false`).

#[path = "support/pdf.rs"]
mod pdf;

use std::io::{BufRead as _, BufReader, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use explorer::{NodeId, Tree};
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, ElementId, Entity, ExternalPaths, FileDropEvent,
    HeadlessAppContext, InputEvent as _, MouseButton, Pixels, ScrollDelta, Size, WindowBounds,
    WindowOptions, point, px, size,
};
use viewer::keys::{
    CheckForUpdates, MoveToTrash, RenameItem, SelectAllFiles, ToggleShowIgnored, ToggleSidebar,
};
use viewer::{
    AppAssets, AppView, ImageOcr, Launch, Owner, ScanStatus, Session, TrashBackend, UpdateOptions,
    UpdateSettings,
};

/// A small project with nested folders, sizes and a long name.
const FIXTURE: &[(&str, u64)] = &[
    ("assets/", 0),
    ("assets/icons/", 0),
    ("assets/icons/check.svg", 512),
    ("assets/icons/folder.svg", 734),
    ("assets/logo.png", 48_211),
    (
        "assets/photo-of-the-team-at-the-offsite-in-the-mountains.jpg",
        3_482_112,
    ),
    ("docs/", 0),
    ("docs/design.md", 18_402),
    ("docs/notes.md", 2_210),
    ("src/", 0),
    ("src/lib.rs", 1_024),
    ("src/main.rs", 733),
    ("Cargo.toml", 412),
    ("README.md", 5_120),
    ("file2.txt", 10),
    ("file10.txt", 10),
];

fn context() -> HeadlessAppContext {
    viewer::draw_pdf_pages_with(env!("CARGO_BIN_EXE_strikebrain-viewer").into());
    let mut cx = HeadlessAppContext::with_platform(
        gpui_kit::platform::current_platform(true).text_system(),
        Arc::new(AppAssets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(|cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
    });
    cx
}

fn open(cx: &mut HeadlessAppContext, launch: Launch) -> (AnyWindowHandle, Entity<AppView>) {
    open_sized(cx, launch, size(px(900.), px(560.)))
}

fn open_sized(
    cx: &mut HeadlessAppContext,
    launch: Launch,
    window_size: Size<Pixels>,
) -> (AnyWindowHandle, Entity<AppView>) {
    open_with(cx, launch, window_size, Session::default())
}

fn ready<T: 'static>(task: gpui_kit::Task<T>) -> T {
    use futures::FutureExt as _;
    task.now_or_never()
        .expect("the window opened before the app settled")
}

fn open_with(
    cx: &mut HeadlessAppContext,
    launch: Launch,
    window_size: Size<Pixels>,
    session: Session,
) -> (AnyWindowHandle, Entity<AppView>) {
    let opening = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: point(px(0.), px(0.)),
                    size: window_size,
                })),
                focus: true,
                show: false,
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| AppView::with_session(launch, session, window, cx)),
        )
    });
    cx.run_until_parked();
    let opened = ready(opening).expect("open the window");
    cx.update_window(opened.0, |_, window, cx| window.render_frame(cx))
        .expect("draw the first frame");
    opened
}

/// An updater reading a feed on this machine that offers 9.9.9, which the
/// release page installs: a check finds it with nothing to download. The
/// feed answers one request.
fn update_offered() -> UpdateOptions {
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free local port");
    let address = listener.local_addr().expect("the listener's address");
    std::thread::spawn(move || {
        let Ok((mut stream, _)) = listener.accept() else {
            return;
        };
        // The request ends at a blank line; what it asks does not matter.
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
            line.clear();
        }
        let body = serde_json::json!({
            "tag_name": "v9.9.9",
            "html_url": "https://github.com/seandearnaley/strikebrain-viewer/releases/tag/v9.9.9",
            "published_at": "2026-12-26T06:07:29Z",
            "body": "## What's Changed\r\n* Play whole videos across Mac, Windows, and Linux by @seandearnaley in https://github.com/seandearnaley/strikebrain-viewer/pull/139\r\n* Open a single file in a small, bare window by @seandearnaley in https://github.com/seandearnaley/strikebrain-viewer/pull/138\r\n* Optimistic deletion and in-flight feedback for large and network folders by @seandearnaley in https://github.com/seandearnaley/strikebrain-viewer/pull/137\r\n\r\n**Full Changelog**: https://github.com/seandearnaley/strikebrain-viewer/compare/v0.12.0...v0.13.0",
            "assets": [],
        })
        .to_string();
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        // The shot shows whatever the app made of it.
        let _written = stream.write_all(reply.as_bytes());
    });
    UpdateOptions {
        feed: format!("http://{address}/latest"),
        running: semver::Version::parse(env!("CARGO_PKG_VERSION"))
            .expect("Cargo's package version is SemVer"),
        owner: Owner::ReleasePage,
        updates_dir: None,
    }
}

/// Draws a frame in `mode` and writes it to `dir/name.png`.
///
/// The app follows the window's appearance, and the headless window always
/// reports Light, so the mode is applied again just before drawing.
fn save(
    cx: &mut HeadlessAppContext,
    handle: AnyWindowHandle,
    mode: ThemeMode,
    dir: &Path,
    name: &str,
) -> PathBuf {
    cx.run_until_parked();
    cx.update(|cx| Theme::change(mode, None, cx));
    // Let measured layout and springs (the kind control's pill) settle on
    // the simulated clock.
    for _ in 0..3 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .expect("draw a frame");
        cx.advance_clock(Duration::from_millis(500));
        cx.run_until_parked();
    }
    capture(cx, handle, mode, dir, name)
}

/// Draws one frame in `mode` and writes it, running no task first: for a
/// state that the next task would end, such as a scan in progress.
fn capture(
    cx: &mut HeadlessAppContext,
    handle: AnyWindowHandle,
    mode: ThemeMode,
    dir: &Path,
    name: &str,
) -> PathBuf {
    cx.update(|cx| Theme::change(mode, None, cx));
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .expect("draw a frame");
    let image = cx
        .capture_screenshot(handle)
        .expect("the offscreen renderer must be available");
    let path = dir.join(format!("{name}.png"));
    image.save(&path).expect("write the PNG");
    path
}

/// The row of the node at `path` in the tree on screen: from the root of a
/// tree built in memory, or inside the first folder of a tree of folders.
fn node(cx: &mut HeadlessAppContext, view: &Entity<AppView>, path: &str) -> ElementId {
    let id = cx.update(|cx| {
        let state = view.read(cx).state().read(cx);
        let tree = state.explorer().expect("a tree is on screen").tree();
        let from = if tree.is_joined() {
            tree.folders().next().expect("a folder is open")
        } else {
            NodeId::ROOT
        };
        let found = tree.find_from(from, path);
        found.expect("the path is in the tree").index()
    });
    ("row", id).into()
}

/// The row of the top-level folder at `path`.
fn folder_row(cx: &mut HeadlessAppContext, view: &Entity<AppView>, path: &Path) -> ElementId {
    let id = cx.update(|cx| {
        let state = view.read(cx).state().read(cx);
        let explorer = state.explorer().expect("a tree is on screen");
        let path = explorer::canonical(path).expect("the folder exists");
        explorer
            .tree()
            .folder_at(&path)
            .expect("the folder is open")
            .index()
    });
    ("row", id).into()
}

/// A folder named `name` in a temporary folder, holding `files`, each with
/// its text. The folder goes when the returned handle drops.
fn folder(name: &str, files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("a temporary folder");
    let root = dir.path().join(name);
    for (path, text) in files {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("a file has a folder"))
            .expect("make the file's folder");
        std::fs::write(path, text).expect("write the file");
    }
    (dir, root)
}

type NameAxisCosine = (&'static str, usize, f32);

fn indexed_folder(
    store: &Path,
    name: &str,
    files: &[NameAxisCosine],
) -> (tempfile::TempDir, PathBuf) {
    let texts: Vec<_> = files.iter().map(|(name, ..)| (*name, *name)).collect();
    let (dir, root) = folder(name, &texts);
    let root = explorer::canonical(&root).expect("the folder exists");
    for (at, (name, ..)) in files.iter().enumerate() {
        let side = 720 - u32::try_from(at).expect("a few files") * 40;
        match name.rsplit_once('.').expect("a file has an extension").1 {
            "png" => std::fs::write(root.join(name), photo(side, side * 2 / 3)),
            "jpg" => std::fs::write(root.join(name), photo_jpeg(side, side * 2 / 3)),
            _ => std::fs::write(root.join(name), name.repeat(300)),
        }
        .expect("write the file");
    }
    index(store, &root, files).expect("index the files");
    (dir, root)
}

fn index(store: &Path, root: &Path, files: &[NameAxisCosine]) -> anyhow::Result<()> {
    use sha2::Digest as _;
    const WIDTH: usize = 256;
    let profile = viewer::ModelProfile::BalancedQ8;
    let revision: String = profile.revision().chars().take(8).collect();
    let indexes = store.join(format!(
        "indexes/gguf-{}-{revision}-{WIDTH}-v4",
        profile.id()
    ));
    std::fs::create_dir_all(&indexes)?;
    let key = hex::encode(sha2::Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let db = rusqlite::Connection::open(indexes.join(format!("{key}.sqlite")))?;
    db.execute_batch(
        "CREATE TABLE files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
             media_kind INTEGER NOT NULL, audio_vec INTEGER NOT NULL, vision_tokens INTEGER,
             vectors BLOB NOT NULL, spans_ms BLOB) WITHOUT ROWID;
         CREATE TABLE index_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID",
    )?;
    for (key, value) in [
        ("profile_id", profile.id().to_owned()),
        ("revision", profile.revision().to_owned()),
        ("dim", WIDTH.to_string()),
        ("schema_version", "3".to_owned()),
    ] {
        db.execute(
            "INSERT INTO index_meta VALUES(?, ?)",
            [key.to_owned(), value],
        )?;
    }
    for (name, axis, cos) in files {
        let meta = root.join(name).metadata()?;
        let modified = meta.modified()?.duration_since(std::time::UNIX_EPOCH)?;
        let mut vector = [half::f16::ZERO; WIDTH];
        vector[*axis] = half::f16::from_f32(*cos);
        vector[axis + 1] = half::f16::from_f32((1.0 - cos * cos).sqrt());
        let bytes: Vec<u8> = vector.iter().flat_map(|part| part.to_le_bytes()).collect();
        let extension = Path::new(name).extension();
        let is_picture = extension.is_some_and(|ext| ext == "png" || ext == "jpg");
        db.execute(
            "INSERT INTO files(path, size, mtime, media_kind, audio_vec, vectors)
             VALUES(?, ?, ?, ?, 0, ?)",
            rusqlite::params![
                name,
                i64::try_from(meta.len())?,
                i64::try_from(modified.as_nanos())?,
                i64::from(is_picture),
                bytes
            ],
        )?;
    }
    Ok(())
}

/// Sets a folder's permissions: 0o000 makes it unreadable.
fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .expect("set the folder's permissions");
}

/// Starts opening `root` and stops while the scan is still running but has
/// run for 200 ms: the simulated clock moves past 200 ms before any task
/// runs, the expired timer runs alone, then the foreground tasks in spawn
/// order until the slow mark, which comes before the task that starts the
/// scan job.
fn open_slowly(cx: &mut HeadlessAppContext, view: &Entity<AppView>, root: PathBuf) {
    let state = cx.update(|cx| view.read(cx).state().clone());
    cx.update(|cx| {
        state.update(cx, |state, cx| {
            state.open_paths(vec![root], Vec::new(), cx);
        });
    });
    let executor = cx.background_executor.clone();
    let dispatcher = executor
        .dispatcher()
        .as_test()
        .expect("the headless app runs on the test scheduler");
    dispatcher
        .scheduler()
        .clock()
        .advance(Duration::from_millis(200));
    while dispatcher.tick(true) {}
    let slow = |cx: &mut HeadlessAppContext| {
        cx.update(|cx| state.read(cx).status() == ScanStatus::Scanning { slow: true })
    };
    while !slow(cx) && dispatcher.tick(false) {}
    assert!(slow(cx), "the scan shows its progress bar");
}

fn fixture() -> Launch {
    Launch::Tree(Arc::new(
        Tree::from_paths_with_sizes(FIXTURE).expect("the fixture is a valid tree"),
    ))
}

/// 300 files with sizes from bytes to megabytes.
fn long_list() -> Launch {
    let owned: Vec<(String, u64)> = (0..300_u64)
        .map(|i| (format!("frame-{i:03}.png"), 1 + i * i * i * 97))
        .collect();
    let paths: Vec<(&str, u64)> = owned.iter().map(|(p, s)| (p.as_str(), *s)).collect();
    Launch::Tree(Arc::new(
        Tree::from_paths_with_sizes(&paths).expect("the names are distinct"),
    ))
}

/// One file of each kind the stage shows, in display order: a landscape
/// photo, a portrait photo, an icon smaller than the stage, Markdown, Rust,
/// a file of long lines and a binary file; in a folder named `gallery`.
fn stage_folder() -> (tempfile::TempDir, PathBuf) {
    let (dir, root) = folder("gallery", &[]);
    std::fs::create_dir_all(&root).expect("make the gallery folder");
    let write = |name: &str, bytes: &[u8]| {
        std::fs::write(root.join(name), bytes).expect("write a stage file");
    };
    write("a-landscape.png", &photo(1600, 1000));
    write("b-portrait.jpg", &photo_jpeg(900, 1400));
    write("c-icon.png", &icon(32));
    write("d-notes.md", MARKDOWN.as_bytes());
    write("e-lib.rs", RUST.as_bytes());
    let long: String = (0..60)
        .map(|line| {
            let mut text = format!("{line:03} ");
            text.push_str(&"a long line that runs past the edge of the stage ".repeat(4));
            text.push('\n');
            text
        })
        .collect();
    write("f-long-lines.txt", long.as_bytes());
    write("g-archive.bin", &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);
    (dir, root)
}

fn guide_pdf() -> Vec<u8> {
    pdf::pdf_with("", 12, |ix| {
        let font = |name: &str| format!("<</Type/Font/Subtype/Type1/BaseFont/{name}>>");
        let keys = format!(
            "/Resources<</Font<</F1 {}/F2 {}>>>>/Annots[<</Subtype/Link/Rect[72 96 220 114]\
             /A<</S/URI/URI(https://example.com/)>>>>]",
            font("Helvetica-Bold"),
            font("Times-Roman"),
        );
        let lines: String = std::iter::repeat_n(
            "(The path climbs beside the stream, crosses it twice and ends at the ridge.)Tj T* ",
            26,
        )
        .collect();
        let content = format!(
            "0.12 0.29 0.49 rg 72 706 468 3 re f BT /F1 26 Tf 72 720 Td(Stage {})Tj ET \
             0 g BT /F2 13 Tf 20 TL 72 670 Td {lines}ET \
             0.1 0.35 0.8 rg BT /F2 13 Tf 72 100 Td(Conditions on the route)Tj ET",
            ix + 1
        );
        (keys, content)
    })
}

/// A calm test picture: a dusk gradient with soft bands and a sun.
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "small picture sizes, and colours clamped to a byte"
)]
fn picture(width: u32, height: u32) -> image::RgbImage {
    image::RgbImage::from_fn(width, height, |x, y| {
        let (fx, fy) = (x as f32 / width as f32, y as f32 / height as f32);
        let sky = [
            (0.10 + 0.55 * fy, 0.18 + 0.35 * fy, 0.42 - 0.12 * fy),
            (0.98, 0.72, 0.45),
        ];
        let (cx, cy) = (0.68_f32, 0.58_f32);
        let sun = ((fx - cx).powi(2) + ((fy - cy) * height as f32 / width as f32).powi(2)).sqrt();
        let glow = (1. - (sun / 0.12)).clamp(0., 1.);
        let hill = fy > 0.72 + 0.06 * (fx * 7.).sin();
        let (r, g, b) = if hill {
            (0.08 + 0.05 * fx, 0.13 + 0.05 * fy, 0.16)
        } else {
            let t = glow.powf(0.6);
            (
                sky[0].0 * (1. - t) + sky[1].0 * t,
                sky[0].1 * (1. - t) + sky[1].1 * t,
                sky[0].2 * (1. - t) + sky[1].2 * t,
            )
        };
        let channel = |v: f32| (v.clamp(0., 1.) * 255.).round() as u8;
        image::Rgb([channel(r), channel(g), channel(b)])
    })
}

fn photo(width: u32, height: u32) -> Vec<u8> {
    encode(
        &image::DynamicImage::ImageRgb8(picture(width, height)),
        image::ImageFormat::Png,
    )
}

fn photo_jpeg(width: u32, height: u32) -> Vec<u8> {
    encode(
        &image::DynamicImage::ImageRgb8(picture(width, height)),
        image::ImageFormat::Jpeg,
    )
}

/// A small app icon: a rounded square with a mark in it.
#[expect(clippy::cast_precision_loss, reason = "a small icon's sides")]
fn icon(side: u32) -> Vec<u8> {
    let image = image::RgbaImage::from_fn(side, side, |x, y| {
        let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
        let half = side as f32 / 2.;
        let corner = side as f32 * 0.22;
        let (dx, dy) = (
            (fx - half).abs() - (half - corner),
            (fy - half).abs() - (half - corner),
        );
        let outside = dx.max(0.).hypot(dy.max(0.)) > corner;
        if outside {
            return image::Rgba([0, 0, 0, 0]);
        }
        let ring = ((fx - half).hypot(fy - half) - side as f32 * 0.24).abs() < side as f32 * 0.07;
        if ring {
            image::Rgba([255, 255, 255, 255])
        } else {
            image::Rgba([52, 110, 190, 255])
        }
    });
    encode(
        &image::DynamicImage::ImageRgba8(image),
        image::ImageFormat::Png,
    )
}

fn encode(image: &image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
    let mut bytes = Vec::new();
    image
        .write_to(&mut std::io::Cursor::new(&mut bytes), format)
        .expect("encode the picture");
    bytes
}

const MARKDOWN: &str = "# Field notes

A short document to check the reading view: headings, a list, code and a table.
Lines wrap inside a measure that stays readable on a wide stage.

## Packing list

- A notebook with *squared* paper
- Two pencils, one **soft**
- The `trail-map.pdf` printed at A4

### Steps

1. Check the forecast.
2. Leave a note with the route.
3. Start before sunrise.

```rust
fn main() {
    let distance = 12.5; // kilometres
    println!(\"{distance} km\");
}
```

| Day | Distance | Climb |
| --- | ---: | ---: |
| Monday | 12.5 km | 640 m |
| Tuesday | 8.0 km | 310 m |

> The map is not the territory.
";

const RUST: &str = "//! A small module, to check the code view.

use std::collections::HashMap;

/// Counts how often each word appears.
pub fn word_counts(text: &str) -> HashMap<&str, usize> {
    let mut counts = HashMap::new();
    for word in text.split_whitespace() {
        *counts.entry(word).or_insert(0) += 1;
    }
    counts
}

#[derive(Debug, Clone, PartialEq)]
pub struct Trail {
    pub name: String,
    pub length_km: f32,
    pub climb_m: u32,
}

impl Trail {
    pub fn new(name: impl Into<String>, length_km: f32, climb_m: u32) -> Self {
        Self { name: name.into(), length_km, climb_m }
    }

    /// Minutes at 4 km/h plus 10 minutes per 100 m of climb.
    pub fn minutes(&self) -> u32 {
        let walking = self.length_km / 4.0 * 60.0;
        walking.round() as u32 + self.climb_m / 10
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_repeated_words() {
        let counts = word_counts(\"a b a\");
        assert_eq!(counts[\"a\"], 2);
    }
}
";

/// Drags the divider to `x`.
fn drag_divider(cx: &mut HeadlessAppContext, handle: AnyWindowHandle, x: f32) {
    cx.update_window(handle, |_, window, cx| {
        let pane = window.find("explorer-pane").bounds();
        let y = pane.center().y;
        window.drag(point(pane.right(), y), point(px(x), y), cx);
    })
    .expect("drag the divider");
}

/// Clicks into the filter and types `text`.
fn type_query(cx: &mut HeadlessAppContext, handle: AnyWindowHandle, text: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.click("filter", cx);
        window.input(text, cx);
    })
    .expect("type into the filter");
    cx.run_until_parked();
}

/// Clicks the element `id`.
fn click(cx: &mut HeadlessAppContext, handle: AnyWindowHandle, id: &'static str) {
    cx.update_window(handle, |_, window, cx| window.click(id, cx))
        .expect("click");
    cx.run_until_parked();
}

/// Dispatches `action` from the focused element, as a key, a menu item or
/// a button does.
fn dispatch(cx: &mut HeadlessAppContext, handle: AnyWindowHandle, action: impl gpui_kit::Action) {
    cx.update_window(handle, |_, window, cx| {
        // The action travels the dispatch path of the frame on screen.
        window.render_frame(cx);
        window.dispatch_action(Box::new(action), cx);
    })
    .expect("dispatch an action");
    cx.run_until_parked();
}

/// Drives the tree with keys so one frame shows every row state: open and
/// closed folders, mixed and full checks, the current row and the focus ring.
fn exercise(cx: &mut HeadlessAppContext, handle: AnyWindowHandle) {
    cx.update_window(handle, |_, window, cx| {
        // Open assets and assets/icons; focus ends on check.svg.
        for key in ["right", "down", "right", "down"] {
            window.press(key, cx);
        }
        // Check folder.svg and the photo: assets and icons turn mixed, and
        // the photo, checked last, is current.
        for key in ["down", "space", "down", "down", "space"] {
            window.press(key, cx);
        }
        // Check src as a folder and open it; the ring stays on src.
        for key in ["down", "down", "space", "right"] {
            window.press(key, cx);
        }
    })
    .expect("drive the tree");
}

#[expect(
    clippy::print_stdout,
    reason = "the harness reports where it wrote each shot"
)]
#[expect(
    clippy::too_many_lines,
    reason = "one picture after another, in the order they are written"
)]
fn main() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/shots");
    std::fs::create_dir_all(&dir).expect("create target/shots");
    let dir = explorer::canonical(&dir).expect("target/shots exists");
    let mut written = Vec::new();

    for mode in [ThemeMode::Light, ThemeMode::Dark] {
        let suffix = if mode.is_dark() { "dark" } else { "light" };

        let mut cx = context();
        let (handle, _) = open(&mut cx, Launch::Empty);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("empty-{suffix}"),
        ));

        let mut cx = context();
        let (handle, _) = open_with(
            &mut cx,
            Launch::Empty,
            size(px(900.), px(560.)),
            Session {
                welcome_tips: viewer::WelcomeTips::Hidden,
                ..Session::default()
            },
        );
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("empty-quiet-{suffix}"),
        ));

        let mut cx = context();
        let (handle, _) = open(&mut cx, fixture());
        written.push(save(&mut cx, handle, mode, &dir, &format!("tree-{suffix}")));
        exercise(&mut cx, handle);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("tree-states-{suffix}"),
        ));

        let mut folders = context();
        let (folder_window, folder_view) = open(&mut folders, fixture());
        let assets = node(&mut folders, &folder_view, "assets");
        folders
            .update_window(folder_window, |_, window, cx| window.click(assets, cx))
            .expect("open the assets folder");
        folders.run_until_parked();
        let icons = folders.update(|cx| {
            folder_view
                .read(cx)
                .state()
                .read(cx)
                .explorer()
                .expect("a tree is open")
                .tree()
                .find("assets/icons")
                .expect("fixture has icons")
                .index()
        });
        folders
            .update_window(folder_window, |_, window, cx| {
                window.double_click(("folder-entry", icons), cx);
            })
            .expect("browse into icons");
        written.push(save(
            &mut folders,
            folder_window,
            mode,
            &dir,
            &format!("folder-{suffix}"),
        ));

        // 480 px: the Type column joins Size.
        drag_divider(&mut cx, handle, 480.);
        written.push(save(&mut cx, handle, mode, &dir, &format!("wide-{suffix}")));

        // Sorted by size, largest first: two clicks on Size.
        click(&mut cx, handle, "header-size");
        click(&mut cx, handle, "header-size");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("sorted-size-{suffix}"),
        ));

        // Narrower than 300 px: no Size column, names truncate.
        drag_divider(&mut cx, handle, 230.);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("narrow-{suffix}"),
        ));

        // A query that finds files inside closed folders: they show open.
        let mut cx = context();
        let (handle, _) = open(&mut cx, fixture());
        type_query(&mut cx, handle, "svg");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("filter-{suffix}"),
        ));

        // A query with no match.
        type_query(&mut cx, handle, " zzz");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("filter-empty-{suffix}"),
        ));

        // Keyboard focus on a file row: the ring, on a row that is not
        // current.
        let mut cx = context();
        let (handle, _) = open(&mut cx, fixture());
        cx.update_window(handle, |_, window, cx| {
            for key in ["end", "up", "up"] {
                window.press(key, cx);
            }
        })
        .expect("drive the tree");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("focus-file-{suffix}"),
        ));

        // The pointer over a row that is not current.
        let mut cx = context();
        let (handle, view) = open(&mut cx, fixture());
        let docs = node(&mut cx, &view, "docs");
        cx.update_window(handle, |_, window, cx| window.hover(docs, cx))
            .expect("hover a row");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("hover-{suffix}"),
        ));

        // The explorer hidden, a file on the stage after another: the bar
        // holds the lights' room, the sidebar button, Back and Forward, the
        // title and Present, with no rule, and the stage has the window.
        let mut cx = context();
        let (handle, view) = open(&mut cx, fixture());
        let (first, second) = (
            node(&mut cx, &view, "file2.txt"),
            node(&mut cx, &view, "README.md"),
        );
        cx.update_window(handle, |_, window, cx| {
            window.click(first, cx);
            window.click(second, cx);
        })
        .expect("show two files in turn");
        dispatch(&mut cx, handle, ToggleSidebar);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("sidebar-hidden-{suffix}"),
        ));

        // An update found: the primary button left of Present, after the
        // title of a file on the stage.
        let mut cx = context();
        let session = Session {
            // No automatic check: the feed answers the one asked for.
            update_settings: UpdateSettings {
                automatic: false,
                last_check: None,
            },
            updates: Some(update_offered()),
            ..Session::default()
        };
        let (handle, view) = open_with(&mut cx, fixture(), size(px(900.), px(560.)), session);
        let readme = node(&mut cx, &view, "README.md");
        cx.update_window(handle, |_, window, cx| window.click(readme, cx))
            .expect("show a file");
        dispatch(&mut cx, handle, CheckForUpdates);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("update-notes-{suffix}"),
        ));
        cx.update_window(handle, |_, window, cx| window.click("update-later", cx))
            .expect("dismiss update dialog");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("update-ready-{suffix}"),
        ));

        // A long list scrolled to its middle, the pointer on the overlay
        // scrollbar so it shows: it must not cover the sizes.
        let mut cx = context();
        let (handle, _) = open(&mut cx, long_list());
        cx.update_window(handle, |_, window, cx| {
            window.scroll("tree", ScrollDelta::Pixels(point(px(0.), px(-2_900.))), cx);
            let tree = window.find("tree").bounds();
            window.pointer_move(point(tree.right() - px(8.), tree.center().y), None, cx);
        })
        .expect("scroll the tree");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("long-scrolled-{suffix}"),
        ));

        // A folder scanning for more than 200 ms: the progress bar along
        // the bottom of the bar's part over the explorer.
        let mut cx = context();
        let (handle, view) = open(&mut cx, Launch::Empty);
        open_slowly(
            &mut cx,
            &view,
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture"),
        );
        written.push(capture(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("scanning-{suffix}"),
        ));

        // Show ignored on: the ignored file listed.
        let (_ignoring, ignoring) = folder(
            "notes",
            &[
                (".gitignore", "build.log\n"),
                ("build.log", "x"),
                ("notes.md", "x"),
            ],
        );
        let mut cx = context();
        let (handle, _) = open(&mut cx, Launch::Folders(vec![ignoring]));
        dispatch(&mut cx, handle, ToggleShowIgnored);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("show-ignored-{suffix}"),
        ));

        // An unreadable folder and a symlink among ordinary rows.
        let (_special, special) = folder(
            "project",
            &[
                ("locked/secret.txt", "x"),
                ("real/inside.txt", "x"),
                ("a.txt", "x"),
            ],
        );
        std::os::unix::fs::symlink(special.join("real"), special.join("link"))
            .expect("make a symlink");
        chmod(&special.join("locked"), 0o000);
        let mut cx = context();
        let (handle, _) = open(&mut cx, Launch::Folders(vec![special.clone()]));
        chmod(&special.join("locked"), 0o755);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("special-rows-{suffix}"),
        ));

        // The gallery of seven files, one of each kind: pictures, text and
        // a file the stage cannot show.
        let (_stage, stage) = stage_folder();
        let mut cx = context();
        let (handle, view) = open_sized(
            &mut cx,
            Launch::Folders(vec![stage.clone()]),
            size(px(1200.), px(760.)),
        );
        let root = folder_row(&mut cx, &view, &stage);
        cx.update_window(handle, |_, window, cx| window.click(root, cx))
            .expect("browse the folder");
        cx.update_window(handle, |_, window, cx| window.hover("stage", cx))
            .expect("move off the toolbar");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("folder-gallery-{suffix}"),
        ));
        click(&mut cx, handle, "folder-list-view");
        cx.update_window(handle, |_, window, cx| window.hover("stage", cx))
            .expect("move off the toolbar");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("folder-list-{suffix}"),
        ));
        dispatch(&mut cx, handle, SelectAllFiles);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("gallery-{suffix}"),
        ));
        // Keyboard focus on a tile that is not current: its ring.
        cx.update_window(handle, |_, window, cx| {
            for key in ["tab", "right", "down"] {
                window.press(key, cx);
            }
        })
        .expect("move tile focus");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("gallery-focus-{suffix}"),
        ));
        // A narrow stage: one column of tiles.
        drag_divider(&mut cx, handle, 960.);
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("gallery-narrow-{suffix}"),
        ));

        // The stage, one file of each kind, opened from the first tile: the
        // position and the grid button show under each.
        let mut cx = context();
        let (handle, _) = open_sized(
            &mut cx,
            Launch::Folders(vec![stage.clone()]),
            size(px(1200.), px(760.)),
        );
        dispatch(&mut cx, handle, SelectAllFiles);
        cx.update_window(handle, |_, window, cx| {
            window.press("tab", cx);
            window.press("enter", cx);
        })
        .expect("open the first tile");
        for name in [
            "stage-landscape",
            "stage-portrait",
            "stage-icon",
            "stage-markdown",
            "stage-code",
            "stage-long-lines",
            "stage-unsupported",
        ] {
            written.push(save(
                &mut cx,
                handle,
                mode,
                &dir,
                &format!("{name}-{suffix}"),
            ));
            cx.update_window(handle, |_, window, cx| window.press("right", cx))
                .expect("next file");
        }

        let live_text_dir = tempfile::tempdir().expect("live text fixture dir");
        let live_text_root = live_text_dir.path().join("notes");
        std::fs::create_dir_all(&live_text_root).expect("create live text folder");
        write_live_text_poster(&live_text_root.join("poster.png"));
        let mut cx = context();
        let (handle, view) = open_with(
            &mut cx,
            Launch::Folders(vec![live_text_root]),
            size(px(1200.), px(760.)),
            Session {
                image_ocr: ImageOcr::System,
                ..Session::default()
            },
        );
        let poster_row = node(&mut cx, &view, "poster.png");
        cx.update_window(handle, |_, window, cx| window.click(poster_row, cx))
            .expect("open live text poster");
        cx.run_until_parked();
        click(&mut cx, handle, "stage-live-text");
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let pic = window.find("zoom-picture").bounds();
            window.drag(
                point(
                    pic.origin.x + pic.size.width * 0.13,
                    pic.origin.y + pic.size.height * 0.34,
                ),
                point(
                    pic.origin.x + pic.size.width * 0.45,
                    pic.origin.y + pic.size.height * 0.34,
                ),
                cx,
            );
        })
        .expect("select live text");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-live-text-{suffix}"),
        ));

        // The presentation: the stage alone, from the first file.
        let mut cx = context();
        let (handle, _) = open_sized(
            &mut cx,
            Launch::Folders(vec![stage.clone()]),
            size(px(1200.), px(760.)),
        );
        dispatch(&mut cx, handle, SelectAllFiles);
        cx.update_window(handle, |_, window, cx| {
            window.press("tab", cx);
            window.press("space", cx);
        })
        .expect("present");
        for name in [
            "present-landscape",
            "present-portrait",
            "present-icon",
            "present-markdown",
            "present-code",
        ] {
            written.push(save(
                &mut cx,
                handle,
                mode,
                &dir,
                &format!("{name}-{suffix}"),
            ));
            cx.update_window(handle, |_, window, cx| window.press("right", cx))
                .expect("next file");
        }

        // A file outside the gallery: no position.
        let mut cx = context();
        let (handle, view) = open_sized(
            &mut cx,
            Launch::Folders(vec![stage.clone()]),
            size(px(1200.), px(760.)),
        );
        let rust = node(&mut cx, &view, "e-lib.rs");
        cx.update_window(handle, |_, window, cx| window.click(rust, cx))
            .expect("show a file");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-peek-{suffix}"),
        ));

        // Two folders, each a top-level row in the order added, the second
        // closed.
        let (_folders, first) = folder(
            "web-app",
            &[
                ("src/app.rs", "fn app() {}"),
                ("src/lib.rs", "pub mod app;"),
                ("Cargo.toml", "[package]"),
                ("README.md", "# Web app"),
            ],
        );
        let second = first.with_file_name("design-notes");
        for (path, text) in [("brief.md", "# Brief"), ("sketch.png", "png")] {
            std::fs::create_dir_all(&second).expect("make the second folder");
            std::fs::write(second.join(path), text).expect("write the file");
        }
        let mut cx = context();
        let (handle, view) = open(
            &mut cx,
            Launch::Folders(vec![first.clone(), second.clone()]),
        );
        let src = node(&mut cx, &view, "src");
        let notes = folder_row(&mut cx, &view, &second);
        cx.update_window(handle, |_, window, cx| {
            window.within(src).click("chevron", cx);
            window.within(notes.clone()).click("chevron", cx);
            // The pointer leaves the tree.
            let stage = window.find("stage-pane").bounds().center();
            window.pointer_move(stage, None, cx);
        })
        .expect("open and close folders");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("folders-{suffix}"),
        ));

        // The pointer over a folder's row: its remove button, over the Size
        // cell.
        cx.update_window(handle, |_, window, cx| window.hover(notes, cx))
            .expect("hover a folder row");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("remove-folder-{suffix}"),
        ));

        // A picture opened on its own: a row of its own, its folder never
        // read, and the picture on the stage. Its long name truncates in the
        // row and in the bar's title.
        let (_alone, alone) = folder("Downloads", &[]);
        std::fs::create_dir_all(&alone).expect("make the picture's folder");
        let picture = alone
            .join("evening-walk-along-the-ridge-above-the-lake-once-the-storm-had-cleared.png");
        std::fs::write(&picture, photo(1600, 1000)).expect("write the picture");
        std::fs::write(alone.join("unrelated.txt"), "x").expect("write a file beside it");
        let mut cx = context();
        let (handle, _) = open(&mut cx, Launch::Folders(vec![picture]));
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("file-alone-{suffix}"),
        ));

        // A folder that cannot be read: one row, with a warning.
        let mut cx = context();
        let missing = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/no-such-folder");
        let (handle, _) = open(&mut cx, Launch::Folders(vec![missing]));
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("unreadable-{suffix}"),
        ));

        // The same folder followed on disk: its watcher cannot start, so
        // Refresh takes the warning colour.
        let mut cx = context();
        let missing = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/no-such-folder");
        let session = Session {
            watch: true,
            ..Session::default()
        };
        let opened = open_with(
            &mut cx,
            Launch::Folders(vec![missing]),
            size(px(900.), px(560.)),
            session,
        );
        written.push(save(
            &mut cx,
            opened.0,
            mode,
            &dir,
            &format!("unwatched-{suffix}"),
        ));

        // Index Settings opened as a native dialog over the file tree.
        let search_store = tempfile::tempdir().expect("temp search dir");
        let thumb_store = tempfile::tempdir().expect("temp thumb dir");
        let shard = thumb_store.path().join("ab");
        std::fs::create_dir_all(&shard).expect("thumb shard");
        std::fs::write(shard.join(format!("ab{:062x}.sbt", 1)), vec![0u8; 48_000])
            .expect("sample thumb");
        let mut cx = context();
        let (handle, _) = open_with(
            &mut cx,
            fixture(),
            size(px(900.), px(560.)),
            Session {
                search_dir: Some(search_store.path().to_owned()),
                thumbnail_cache_dir: Some(thumb_store.path().to_owned()),
                ..Session::default()
            },
        );
        cx.update_window(handle, |_, window, cx| window.click("index-settings", cx))
            .expect("open index settings dialog");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("index-settings-{suffix}"),
        ));

        // Right-click context menu on a real folder row.
        let (_menu_dir, menu_root) = folder(
            "project",
            &[
                ("src/main.rs", "fn main() {}\n"),
                ("docs/guide.md", "# Guide\n"),
                ("README.md", "# Project\n\nOverview.\n"),
            ],
        );
        let mut cx = context();
        let (handle, view) = open(&mut cx, Launch::Folders(vec![menu_root.clone()]));
        let readme = node(&mut cx, &view, "README.md");
        let root_row = folder_row(&mut cx, &view, &menu_root);
        cx.update_window(handle, |_, window, cx| {
            window.click(readme, cx);
            window.right_click(root_row, cx);
        })
        .expect("open context menu");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("context-menu-{suffix}"),
        ));

        // Full-width Stage Search view in Grid and List layouts (with real
        // thumbnails and text cards, plus non-blocking semantic model banner).
        let search_store = tempfile::tempdir().expect("temp search dir");
        let mut cx = context();
        let (handle, _) = open_with(
            &mut cx,
            Launch::Folders(vec![stage.clone()]),
            size(px(1200.), px(760.)),
            Session {
                search_dir: Some(search_store.path().to_owned()),
                ..Session::default()
            },
        );
        dispatch(&mut cx, handle, viewer::keys::OpenSearch);
        cx.update_window(handle, |_, window, cx| {
            window.click("stage-search-input", cx);
            window.input("-", cx);
        })
        .expect("type stage search query");
        cx.run_until_parked();
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-search-{suffix}"),
        ));
        click(&mut cx, handle, "search-layout-list");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-search-list-{suffix}"),
        ));

        // Floating in-file Find bar over Code and Markdown views.
        let mut cx = context();
        let (handle, view) = open_sized(
            &mut cx,
            Launch::Folders(vec![stage.clone()]),
            size(px(1200.), px(760.)),
        );
        cx.update_window(handle, |_, window, _| window.activate_window())
            .expect("activate window");
        cx.run_until_parked();
        let code_row = node(&mut cx, &view, "e-lib.rs");
        cx.update_window(handle, |_, window, cx| window.click(code_row, cx))
            .expect("open code file");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.click("stage", cx);
            window.press("secondary-f", cx);
            window.input("counts", cx);
        })
        .expect("find in code");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-find-code-{suffix}"),
        ));
        let md_row = node(&mut cx, &view, "d-notes.md");
        cx.update_window(handle, |_, window, cx| window.click(md_row, cx))
            .expect("open markdown file");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.click("stage", cx);
            window.press("secondary-f", cx);
            window.input("km", cx);
        })
        .expect("find in markdown");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-find-markdown-{suffix}"),
        ));

        let mermaid_md = "# Render Pipeline\n\n\
            Strikebrain renders Mermaid diagrams natively in Rust without a browser runtime.\n\n\
            ```mermaid\n\
            flowchart LR\n\
                Source[Markdown Block] --> Parser[Merman AST]\n\
                Parser --> Layout{Shoal Layout}\n\
                Layout --> Svg[Safe SVG]\n\
                Svg --> Gpu[GPUI Surface]\n\
            ```\n\n\
            ```mermaid\n\
            sequenceDiagram\n\
                participant Stage\n\
                participant Engine\n\
                Stage->>Engine: Render Request\n\
                Engine-->>Stage: Cached RenderImage\n\
            ```\n";
        let (_mmd_dir, mmd_root) = folder(
            "diagrams",
            &[
                ("architecture.md", mermaid_md),
                (
                    "pipeline.mmd",
                    "flowchart LR\n\
                        subgraph Ingest[Ingest]\n\
                            Files[Local Files] --> Scan[Parallel Scan]\n\
                        end\n\
                        subgraph Index[Semantic Index]\n\
                            Scan --> Embed[EmbeddingGemma 2]\n\
                            Embed --> Store[(SQLite Vectors)]\n\
                        end\n\
                        Store --> Atlas[2D Atlas]\n\
                        Store --> Search[Hybrid Search]\n",
                ),
            ],
        );
        let mut cx = context();
        let (handle, view) = open_sized(
            &mut cx,
            Launch::Folders(vec![mmd_root]),
            size(px(1200.), px(760.)),
        );
        let arch_row = node(&mut cx, &view, "architecture.md");
        cx.update_window(handle, |_, window, cx| window.click(arch_row, cx))
            .expect("open mermaid markdown");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-markdown-mermaid-{suffix}"),
        ));
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let expand = window.find_all_by_label("Expand diagram");
            let pos = expand[0].bounds().center();
            window.pointer_down(pos, MouseButton::Left, cx);
            window.pointer_up(pos, MouseButton::Left, cx);
        })
        .expect("open mermaid inspector");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-markdown-mermaid-inspector-{suffix}"),
        ));
        cx.update_window(handle, |_, window, cx| {
            window.click("mermaid-inspector-done", cx);
        })
        .expect("close mermaid inspector");
        cx.run_until_parked();
        let pipeline_row = node(&mut cx, &view, "pipeline.mmd");
        cx.update_window(handle, |_, window, cx| window.click(pipeline_row, cx))
            .expect("open standalone mmd");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-mermaid-file-{suffix}"),
        ));

        let (_orders, orders) = folder(
            "orders",
            &[(
                "orders.csv",
                "Order,Date,City,Customer,Total\n\
                 10000,2026-01-01,Oslo,Ada Lovelace,931.18\n\
                 10001,2026-02-02,São Paulo,Grace Hopper,\"1,999.69\"\n\
                 10002,2026-03-03,Tromsø,\"Hopper, Grace\",67.88\n",
            )],
        );
        let mut cx = context();
        let (handle, view) = open(&mut cx, Launch::Folders(vec![orders]));
        let table = node(&mut cx, &view, "orders.csv");
        cx.update_window(handle, |_, window, cx| window.click(table, cx))
            .expect("open the table");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.click("stage", cx);
            window.press("secondary-f", cx);
            window.input("hopper", cx);
        })
        .expect("find in the table");
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("stage-find-table-{suffix}"),
        ));

        for (name, bytes) in [("guide", guide_pdf()), ("locked", pdf::locked_pdf())] {
            let (_papers, papers) = folder("papers", &[]);
            std::fs::create_dir_all(&papers).expect("make the folder of PDFs");
            let file = format!("{name}.pdf");
            std::fs::write(papers.join(&file), bytes).expect("write the PDF");
            let mut cx = context();
            let (handle, view) = open(&mut cx, Launch::Folders(vec![papers]));
            let row = node(&mut cx, &view, &file);
            cx.update_window(handle, |_, window, cx| window.click(row, cx))
                .expect("open the PDF");
            cx.run_until_parked();
            written.push(save(
                &mut cx,
                handle,
                mode,
                &dir,
                &format!("stage-pdf-{name}-{suffix}"),
            ));
        }

        // Deeply nested breadcrumbs collapsed to `root > … > parent > file`
        let (_deep_dir, deep_root) = folder(
            "workspace",
            &[
                ("crates/viewer/src/stage/render.rs", "fn main() {}\n"),
                ("README.md", "# Workspace\n"),
            ],
        );
        let mut cx = context();
        let (handle, view) = open_sized(
            &mut cx,
            Launch::Folders(vec![deep_root]),
            size(px(960.), px(580.)),
        );
        for ancestor in [
            "crates",
            "crates/viewer",
            "crates/viewer/src",
            "crates/viewer/src/stage",
        ] {
            let dir_node = node(&mut cx, &view, ancestor);
            cx.update_window(handle, |_, window, cx| {
                window.click(dir_node, cx);
                window.press("right", cx);
            })
            .expect("expand deep folder");
            cx.run_until_parked();
        }
        let leaf = node(&mut cx, &view, "crates/viewer/src/stage/render.rs");
        cx.update_window(handle, |_, window, cx| window.click(leaf, cx))
            .expect("open deep leaf");
        cx.run_until_parked();
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("deep-breadcrumbs-{suffix}"),
        ));

        // Audio sample library folder grid + Stage Waveform Player (ENG-15).
        let audio_tmp = tempfile::tempdir().expect("audio shot dir");
        let samples_dir = audio_tmp.path().join("808-Sample-Pack");
        std::fs::create_dir(&samples_dir).expect("create audio folder");
        write_shot_wav(
            &samples_dir.join("01_Kick_Sub_128bpm_Fm.wav"),
            48_000,
            1_400,
            55.0,
            true,
            Some(128.0),
            Some((2_400, 48_000)),
        );
        write_shot_wav(
            &samples_dir.join("02_Snare_Crisp_128bpm.wav"),
            48_000,
            900,
            240.0,
            false,
            None,
            None,
        );
        write_shot_wav(
            &samples_dir.join("03_Analog_Pad_124bpm_Cmin.wav"),
            44_100,
            2_200,
            196.0,
            true,
            Some(124.0),
            None,
        );
        write_shot_wav(
            &samples_dir.join("04_HiHat_Closed.wav"),
            48_000,
            450,
            880.0,
            false,
            None,
            None,
        );
        let mut cx = context();
        let (handle, view) = open_sized(
            &mut cx,
            Launch::Folders(vec![samples_dir]),
            size(px(960.), px(580.)),
        );
        let root_node = cx.read_entity(&view, |v, cx| {
            v.state()
                .read(cx)
                .explorer()
                .expect("a folder is open")
                .rows()[0]
                .index()
        });
        cx.update_window(handle, |_, window, cx| {
            window.click(("row", root_node), cx);
        })
        .expect("open audio folder gallery");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .expect("pump audio thumbnails");
        cx.run_until_parked();
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("audio-folder-{suffix}"),
        ));

        let kick_node = node(&mut cx, &view, "01_Kick_Sub_128bpm_Fm.wav");
        cx.update_window(handle, |_, window, cx| window.click(kick_node, cx))
            .expect("open audio player");
        cx.run_until_parked();
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("audio-player-{suffix}"),
        ));

        // Cross-modal Find Similar invoked from Stage Audio Player (ENG-18).
        cx.update_window(handle, |_, window, cx| {
            window.click("stage-find-similar", cx);
        })
        .expect("invoke find similar from audio player");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.click("stage-search-input", cx);
            window.input("128bpm", cx);
        })
        .expect("refine find similar search");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .expect("pump find similar thumbnails");
        cx.run_until_parked();
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("find-similar-{suffix}"),
        ));
        cx.update_window(handle, |_, window, cx| {
            window.click("search-seed-clear", cx);
        })
        .expect("clear find similar seed before audio search shot");
        cx.run_until_parked();

        // Clearing the seed keeps the 128bpm query. Filter it to the two audio samples.
        cx.update_window(handle, |_, window, cx| {
            window
                .within("search-kind")
                .click(ElementId::from(2usize), cx);
        })
        .expect("search audio library");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert_eq!(window.find("search-status").label(), Some("2 matches"));
        })
        .expect("pump audio search thumbnails");
        cx.run_until_parked();
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("audio-search-{suffix}"),
        ));

        // Video folder gallery contact strips + Stage Video Preview Player (ENG-17).
        let video_tmp = tempfile::tempdir().expect("video shot dir");
        let clips_dir = video_tmp.path().join("Studio-B-Roll");
        std::fs::create_dir(&clips_dir).expect("create video folder");
        write_shot_mkv(
            &clips_dir.join("01_Sunset_Timelapse.mkv"),
            &[
                (0, [235, 110, 65], [55, 35, 90]),
                (1_500, [245, 165, 80], [45, 55, 120]),
                (3_000, [160, 75, 130], [20, 28, 64]),
                (4_500, [65, 50, 110], [14, 18, 42]),
            ],
            true,
        );
        write_shot_mkv(
            &clips_dir.join("02_Coastal_Drone.mkv"),
            &[
                (0, [45, 155, 200], [22, 70, 96]),
                (2_000, [60, 180, 210], [28, 86, 114]),
                (4_000, [80, 195, 220], [34, 98, 128]),
            ],
            false,
        );
        write_shot_mkv(
            &clips_dir.join("03_Neon_City_Night.mkv"),
            &[
                (0, [195, 50, 160], [18, 22, 48]),
                (1_500, [65, 210, 225], [22, 26, 56]),
                (3_000, [240, 140, 60], [24, 18, 44]),
            ],
            true,
        );
        let mut cx = context();
        let (handle, view) = open_sized(
            &mut cx,
            Launch::Folders(vec![clips_dir]),
            size(px(960.), px(580.)),
        );
        let root_node = cx.read_entity(&view, |v, cx| {
            v.state()
                .read(cx)
                .explorer()
                .expect("a folder is open")
                .rows()[0]
                .index()
        });
        cx.update_window(handle, |_, window, cx| {
            window.click(("row", root_node), cx);
            window.click("stage", cx);
        })
        .expect("open video folder gallery");
        cx.run_until_parked();
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .expect("pump video thumbnails");
        cx.run_until_parked();
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("video-folder-{suffix}"),
        ));

        let clip_node = node(&mut cx, &view, "01_Sunset_Timelapse.mkv");
        cx.update_window(handle, |_, window, cx| window.click(clip_node, cx))
            .expect("open video player");
        cx.run_until_parked();
        written.push(save(
            &mut cx,
            handle,
            mode,
            &dir,
            &format!("video-player-{suffix}"),
        ));

        // Storage analysis shots (Treemap, Pie, Bar, Extensions, Top Files).
        let storage_tmp = tempfile::tempdir().expect("storage shot fixture");
        let root = storage_tmp.path();
        std::fs::create_dir_all(root.join(".git/objects")).expect("git dir");
        std::fs::write(root.join(".git/objects/pack-a.pack"), vec![1_u8; 420_000]).expect("pack");
        std::fs::write(root.join(".gitignore"), "target/\nnode_modules/\n").expect("gitignore");
        std::fs::create_dir_all(root.join("target/debug/deps")).expect("target dir");
        std::fs::write(root.join("target/debug/app"), vec![2_u8; 920_000]).expect("bin");
        std::fs::write(
            root.join("target/debug/deps/libcore.rlib"),
            vec![2_u8; 480_000],
        )
        .expect("rlib");
        std::fs::write(
            root.join("target/debug/deps/libui.rlib"),
            vec![2_u8; 310_000],
        )
        .expect("rlib");
        std::fs::create_dir_all(root.join("node_modules/pkg")).expect("nm dir");
        std::fs::write(root.join("node_modules/pkg/bundle.js"), vec![3_u8; 290_000]).expect("js");
        std::fs::create_dir_all(root.join(".cache")).expect("cache dir");
        std::fs::write(root.join(".cache/thumbs.bin"), vec![4_u8; 180_000]).expect("cache");
        std::fs::create_dir_all(root.join("assets/media")).expect("assets dir");
        std::fs::write(root.join("assets/media/intro.mp4"), vec![5_u8; 640_000]).expect("mp4");
        std::fs::write(root.join("assets/media/cover.png"), vec![5_u8; 240_000]).expect("png");
        std::fs::create_dir_all(root.join("src")).expect("src dir");
        for i in 0..20 {
            std::fs::write(
                root.join(format!("src/mod_{i:02}.rs")),
                vec![6_u8; 12_000 + i * 2_500],
            )
            .expect("rs");
        }
        std::fs::write(root.join("README.md"), vec![7_u8; 18_000]).expect("md");

        let mut scx = context();
        let (shandle, sview) = open_sized(
            &mut scx,
            Launch::Folders(vec![root.to_owned()]),
            size(px(1100.), px(680.)),
        );
        let sroot = scx.read_entity(&sview, |v, cx| {
            v.state()
                .read(cx)
                .explorer()
                .expect("a folder is open")
                .rows()[0]
                .index()
        });
        scx.update_window(shandle, |_, window, cx| {
            window.click(("row", sroot), cx);
        })
        .expect("select storage root folder");
        scx.run_until_parked();
        scx.update_window(shandle, |_, window, cx| {
            window.render_frame(cx);
            window.click("folder-storage-view", cx);
        })
        .expect("open storage view");
        scx.run_until_parked();
        written.push(save(
            &mut scx,
            shandle,
            mode,
            &dir,
            &format!("storage-treemap-{suffix}"),
        ));

        scx.update_window(shandle, |_, window, cx| {
            window.click("chart-pie", cx);
        })
        .expect("switch to pie chart");
        scx.run_until_parked();
        written.push(save(
            &mut scx,
            shandle,
            mode,
            &dir,
            &format!("storage-pie-{suffix}"),
        ));

        scx.update_window(shandle, |_, window, cx| {
            window.click("chart-bar", cx);
        })
        .expect("switch to bar chart");
        scx.run_until_parked();
        written.push(save(
            &mut scx,
            shandle,
            mode,
            &dir,
            &format!("storage-bar-{suffix}"),
        ));

        if !mode.is_dark() {
            scx.update_window(shandle, |_, window, cx| {
                window
                    .within("storage-tabs-wrap")
                    .click(ElementId::from(1_usize), cx);
            })
            .expect("open extensions tab");
            scx.run_until_parked();
            written.push(save(
                &mut scx,
                shandle,
                mode,
                &dir,
                "storage-extensions-light",
            ));
            scx.update_window(shandle, |_, window, cx| {
                window
                    .within("storage-tabs-wrap")
                    .click(ElementId::from(2_usize), cx);
            })
            .expect("open top files tab");
            scx.run_until_parked();
            written.push(save(
                &mut scx,
                shandle,
                mode,
                &dir,
                "storage-top-files-light",
            ));
        }

        let index_store = tempfile::tempdir().expect("a folder for the index");
        let (_trip, trip) = indexed_folder(
            index_store.path(),
            "Trip",
            &[
                ("beach/dawn_beach.png", 0, 1.0),
                ("beach/dawn_beach_copy.jpg", 0, 0.995),
                ("beach/dawn_beach_edit.jpg", 0, 0.98),
                ("beach/noon_beach.jpg", 0, 0.8),
                ("forest/pine_forest.png", 10, 1.0),
                ("forest/pine_forest_small.jpg", 10, 0.99),
                ("forest/misty_forest.jpg", 10, 0.75),
                ("notes/packing_list.md", 20, 1.0),
                ("notes/packing_list_old.md", 20, 0.99),
                ("notes/route_plan.md", 20, 0.7),
            ],
        );
        std::fs::write(trip.join("notes/tickets.pdf"), pdf::plain_pdf(1)).expect("write the pdf");
        let (_backup, backup) = indexed_folder(
            index_store.path(),
            "Backup",
            &[
                ("dawn_beach.png", 0, 1.0),
                ("packing_list.md", 20, 1.0),
                ("city_night.jpg", 30, 1.0),
            ],
        );
        let mut icx = context();
        let (ihandle, iview) = open_with(
            &mut icx,
            Launch::Folders(vec![trip.clone(), backup]),
            size(px(1100.), px(680.)),
            Session {
                search_dir: Some(index_store.path().to_owned()),
                folder_layout: viewer::FolderLayout::Storage,
                ..Session::default()
            },
        );
        let trip_row = folder_row(&mut icx, &iview, &trip);
        icx.update_window(ihandle, |_, window, cx| window.click(trip_row, cx))
            .expect("select the indexed folder");
        icx.run_until_parked();
        for (tab, shot, shows) in [
            (0_usize, "storage-by-topic", "storage-topic-treemap"),
            (3, "storage-duplicates", "duplicates-summary"),
            (4, "storage-compare", "compare-gaps-b"),
        ] {
            icx.update_window(ihandle, |_, window, cx| {
                window.render_frame(cx);
                window
                    .within("storage-tabs-wrap")
                    .click(ElementId::from(tab), cx);
                window.render_frame(cx);
                if tab == 0 {
                    window.click("treemap-by-topic", cx);
                }
            })
            .expect("open a tab that reads the index");
            written.push(save(
                &mut icx,
                ihandle,
                mode,
                &dir,
                &format!("{shot}-{suffix}"),
            ));
            icx.update_window(ihandle, |_, window, _| {
                assert!(window.find(shows).visible(), "{shot} read the index");
            })
            .expect("look for what the tab shows");
        }

        // STR-59: active external file drag overlay highlight in light & dark mode.
        let mut dcx = context();
        let (dhandle, _) = open(&mut dcx, fixture());
        let drop_pos = point(px(120.), px(120.));
        dcx.update_window(dhandle, |_, window, cx| {
            let paths = ExternalPaths([PathBuf::from("/tmp/dropped")].into_iter().collect());
            window.dispatch_event(
                FileDropEvent::Entered {
                    position: drop_pos,
                    paths,
                }
                .to_platform_input(),
                cx,
            );
            window.render_frame(cx);
        })
        .expect("enter drag overlay shot");
        written.push(capture(
            &mut dcx,
            dhandle,
            mode,
            &dir,
            &format!("drop-overlay-{suffix}"),
        ));

        file_ops_shots(&dir, mode, suffix, &mut written);
        index_management_shots(&dir, mode, suffix, &mut written);
        move_to_shots(&dir, mode, suffix, &mut written);
        stage_compare_shots(&dir, mode, suffix, &mut written);
        stage_inspector_shots(&dir, mode, suffix, &mut written);
        command_center_shots(&dir, mode, suffix, &mut written);
    }

    for path in written {
        println!("wrote {}", path.display());
    }
}

fn file_ops_shots(dir: &Path, mode: ThemeMode, suffix: &str, written: &mut Vec<PathBuf>) {
    let (_project, root) = folder(
        "workspace",
        &[
            ("assets/hero.png", "png"),
            ("draft.md", "# Draft"),
            ("notes.md", "# Notes"),
            ("old.log", "stale"),
            ("README.md", "# Workspace"),
        ],
    );
    let trash = tempfile::tempdir().expect("temp trash");
    let mut cx = context();
    let (handle, view) = open_with(
        &mut cx,
        Launch::Folders(vec![root]),
        size(px(960.), px(560.)),
        Session {
            trash_backend: TrashBackend::Directory(trash.path().to_owned()),
            ..Session::default()
        },
    );
    let old = node(&mut cx, &view, "old.log");
    cx.update_window(handle, |_, window, cx| window.click(old, cx))
        .expect("select old.log");
    dispatch(&mut cx, handle, MoveToTrash);
    for name in ["notes.md", "README.md"] {
        let item = node(&mut cx, &view, name);
        cx.update_window(handle, |_, window, cx| {
            window.within(item).click("check", cx);
        })
        .expect("check row");
    }
    let draft = node(&mut cx, &view, "draft.md");
    cx.update_window(handle, |_, window, cx| {
        window.click(draft, cx);
        window.press("secondary-x", cx);
    })
    .expect("cut draft.md");
    cx.run_until_parked();
    cx.advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    written.push(capture(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("file-ops-{suffix}"),
    ));

    let notes = node(&mut cx, &view, "notes.md");
    cx.update_window(handle, |_, window, cx| window.click(notes, cx))
        .expect("focus notes.md");
    dispatch(&mut cx, handle, RenameItem);
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("inline-rename-{suffix}"),
    ));
}

fn seed_shot_index_db(indexes: &Path, root: &Path, count: usize, fails: &[(&str, i64, &str)]) {
    use sha2::Digest as _;
    let key = hex::encode(sha2::Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let db = rusqlite::Connection::open(indexes.join(format!("{key}.sqlite"))).expect("db");
    db.execute_batch(
        "CREATE TABLE files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
             media_kind INTEGER NOT NULL, audio_vec INTEGER NOT NULL, vision_tokens INTEGER,
             vectors BLOB NOT NULL, spans_ms BLOB) WITHOUT ROWID;
         CREATE TABLE failed_files(path TEXT PRIMARY KEY, size INTEGER NOT NULL, mtime INTEGER NOT NULL,
             media_kind INTEGER NOT NULL, reason TEXT NOT NULL, app_version TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE index_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE source(id INTEGER PRIMARY KEY, name TEXT NOT NULL);",
    )
    .expect("schema");
    db.execute(
        "INSERT INTO source VALUES(1, ?)",
        [root.to_string_lossy().as_ref()],
    )
    .expect("source");
    let zeros = vec![0_u8; 512];
    for i in 0..count {
        db.execute(
            "INSERT INTO files VALUES(?, 1024, 1, 1, 0, NULL, ?, NULL)",
            rusqlite::params![format!("item_{i}.png"), &zeros],
        )
        .expect("file");
    }
    for &(rel, kind, reason) in fails {
        db.execute(
            "INSERT INTO failed_files VALUES(?, 1024, 1, ?, ?, ?)",
            rusqlite::params![rel, kind, reason, env!("CARGO_PKG_VERSION")],
        )
        .expect("fail");
    }
}

fn install_shot_model_pack(store: &Path) -> PathBuf {
    let model_dir = store.join("gguf-q8-6ea3e3a3");
    std::fs::create_dir_all(&model_dir).expect("model dir");
    std::fs::File::create(model_dir.join("embeddinggemma-2-Q8_0.gguf"))
        .expect("sparse model")
        .set_len(309_855_456)
        .expect("size");
    let media_dir = store.join("gguf-mmproj-q8-6ea3e3a3");
    std::fs::create_dir_all(&media_dir).expect("media dir");
    std::fs::File::create(media_dir.join("mmproj-embeddinggemma-2-Q8_0.gguf"))
        .expect("sparse media")
        .set_len(554_821_056)
        .expect("size");
    let profile = viewer::ModelProfile::BalancedQ8;
    let revision: String = profile.revision().chars().take(8).collect();
    let indexes = store.join(format!("indexes/gguf-{}-{revision}-256-v4", profile.id()));
    std::fs::create_dir_all(&indexes).expect("indexes dir");
    indexes
}

const DOWNLOADS_SHOT_FAILURES: &[(&str, i64, &str)] = &[
    ("locked_notes.md", 0, "Permission denied (os error 13)"),
    (
        "Diagrams/diagram (1).png",
        1,
        "Identify image format: The image format could not be determined",
    ),
    (
        "Diagrams/diagram (2).png",
        1,
        "Identify image format: The image format could not be determined",
    ),
    (
        "Audio/Virus Classic.tiff",
        1,
        "The encoder or decoder for Tiff does not support the color type `Unknown(0)`",
    ),
    (
        "Videos/clip_5.mp4",
        3,
        "probe video container: no suitable format reader found",
    ),
    (
        "Videos/clip_6.mp4",
        3,
        "probe video container: no suitable format reader found",
    ),
];

fn index_management_shots(dir: &Path, mode: ThemeMode, suffix: &str, written: &mut Vec<PathBuf>) {
    let store = tempfile::tempdir().expect("temp index store");
    let indexes = install_shot_model_pack(store.path());

    let (_art_dir, art) = folder(
        "art",
        &[
            ("CLASSIC/SteamLibrary/sprite.png", "png"),
            ("CLASSIC/STABLE_WORK/render_001.png", "png"),
            ("CLASSIC/STABLE_WORK/render_001_settings.txt", "prompt"),
        ],
    );
    let art = explorer::canonical(&art).expect("art exists");
    let (_dl_dir, downloads) = folder(
        "Downloads",
        &[
            ("Diagrams/diagram (1).png", "bad"),
            ("Diagrams/diagram (2).png", "bad"),
            ("Audio/Virus Classic.tiff", "bad"),
            ("Videos/clip_5.mp4", "bad"),
            ("Videos/clip_6.mp4", "bad"),
            ("locked_notes.md", "secret"),
        ],
    );
    let downloads = explorer::canonical(&downloads).expect("downloads exists");
    let (_desk_dir, desktop) = folder("Desktop", &[("notes.md", "# Notes")]);
    let desktop = explorer::canonical(&desktop).expect("desktop exists");

    seed_shot_index_db(&indexes, &art, 420, &[]);
    seed_shot_index_db(&indexes, &downloads, 180, DOWNLOADS_SHOT_FAILURES);
    seed_shot_index_db(&indexes, &desktop, 33, &[]);

    let mut policies = std::collections::BTreeMap::new();
    policies.insert(
        art.clone(),
        viewer::FolderIndexPolicy {
            enabled: true,
            images: true,
            audio: false,
            video: true,
            text: false,
            excluded_subfolders: vec!["CLASSIC/SteamLibrary".into()],
        },
    );
    policies.insert(
        downloads.clone(),
        viewer::FolderIndexPolicy {
            enabled: false,
            ..viewer::FolderIndexPolicy::default()
        },
    );

    let mut cx = context();
    let (handle, _) = open_with(
        &mut cx,
        Launch::Folders(vec![art, downloads, desktop]),
        size(px(1000.), px(640.)),
        Session {
            search_dir: Some(store.path().to_owned()),
            indexing_paused: true,
            folder_index_policies: policies,
            ..Session::default()
        },
    );
    cx.update_window(handle, |_, window, cx| window.click("index-settings", cx))
        .expect("open index settings on Folders tab");
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("index-settings-folders-{suffix}"),
    ));

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .within("index-settings-tabs")
            .click(ElementId::from(1usize), cx);
    })
    .expect("open Issues tab");
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("index-settings-issues-{suffix}"),
    ));
}

fn seed_move_to_shot_folders(
    store: &Path,
) -> (tempfile::TempDir, PathBuf, tempfile::TempDir, PathBuf) {
    let (dl_dir, downloads) = folder(
        "Downloads",
        &[
            ("portrait_study_09.png", "portrait"),
            ("old_draft.png", "draft"),
        ],
    );
    let downloads = explorer::canonical(&downloads).expect("downloads exists");
    let (art_dir, art) = folder(
        "art",
        &[
            ("Portraits/portrait_01.png", "p1"),
            ("Portraits/portrait_02.png", "p2"),
            ("Portraits/portrait_03.png", "p3"),
            ("Character_Studies/study_01.png", "s1"),
            ("Character_Studies/study_02.png", "s2"),
            ("Landscapes/mountain_01.png", "l1"),
            ("Landscapes/sunset_02.png", "l2"),
            ("Archive_2026/old_01.png", "a1"),
        ],
    );
    let art = explorer::canonical(&art).expect("art exists");

    index(store, &downloads, &[("portrait_study_09.png", 0, 0.99)]).expect("seed downloads");
    index(
        store,
        &art,
        &[
            ("Portraits/portrait_01.png", 0, 0.98),
            ("Portraits/portrait_02.png", 0, 0.96),
            ("Portraits/portrait_03.png", 0, 0.97),
            ("Character_Studies/study_01.png", 0, 0.84),
            ("Character_Studies/study_02.png", 0, 0.80),
            ("Landscapes/mountain_01.png", 10, 0.99),
            ("Landscapes/sunset_02.png", 10, 0.98),
            ("Archive_2026/old_01.png", 20, 0.99),
        ],
    )
    .expect("seed art");
    (dl_dir, downloads, art_dir, art)
}

fn move_to_shots(dir: &Path, mode: ThemeMode, suffix: &str, written: &mut Vec<PathBuf>) {
    use gpui_kit::Action as _;
    let store = tempfile::tempdir().expect("temp move store");
    let (_dl_dir, downloads, _art_dir, art) = seed_move_to_shot_folders(store.path());

    let mut cx = context();
    let (handle, view) = open_with(
        &mut cx,
        Launch::Folders(vec![downloads.clone(), art.clone()]),
        size(px(1000.), px(640.)),
        Session {
            search_dir: Some(store.path().to_owned()),
            indexing_paused: true,
            ..Session::default()
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::ExpandAll.boxed_clone(), cx);
    })
    .expect("expand all");
    cx.run_until_parked();

    let draft_path = downloads.join("old_draft.png");
    let draft_ix = cx.update(|cx| {
        let state = view.read(cx).state().read(cx);
        let tree = state.explorer().expect("explorer").tree();
        tree.find_abs(&draft_path).expect("draft file").index()
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("row", draft_ix), cx);
        window.dispatch_action(viewer::keys::MoveTo.boxed_clone(), cx);
    })
    .expect("open move dialog for recent seed");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.input("archive", cx);
    })
    .expect("filter archive");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.press("enter", cx);
    })
    .expect("move draft to archive");
    cx.run_until_parked();

    let src_path = downloads.join("portrait_study_09.png");
    let src_ix = cx.update(|cx| {
        let state = view.read(cx).state().read(cx);
        let tree = state.explorer().expect("explorer").tree();
        tree.find_abs(&src_path).expect("src file").index()
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("row", src_ix), cx);
    })
    .expect("select source file");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::MoveTo.boxed_clone(), cx);
    })
    .expect("open move dialog");
    cx.run_until_parked();
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("move-to-{suffix}"),
    ));
}

fn stage_compare_shots(dir: &Path, mode: ThemeMode, suffix: &str, written: &mut Vec<PathBuf>) {
    use gpui_kit::Action as _;
    let (_tmp, root) = folder("renders", &[]);
    std::fs::create_dir_all(&root).expect("mkdir");
    let root = explorer::canonical(&root).expect("renders exists");
    std::fs::write(root.join("render_v1.png"), photo(1200, 800)).expect("write v1");
    std::fs::write(root.join("render_v2.png"), photo_jpeg(1600, 1000)).expect("write v2");

    let mut cx = context();
    let (handle, view) = open_with(
        &mut cx,
        Launch::Folders(vec![root.clone()]),
        size(px(1100.), px(680.)),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::ExpandAll.boxed_clone(), cx);
    })
    .expect("expand");
    cx.run_until_parked();

    for name in ["render_v1.png", "render_v2.png"] {
        let p = root.join(name);
        let ix = cx.update(|cx| {
            let state = view.read(cx).state().read(cx);
            state
                .explorer()
                .expect("explorer")
                .tree()
                .find_abs(&p)
                .expect("file")
                .index()
        });
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.within(("row", ix)).click("check", cx);
        })
        .expect("check file");
    }
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::CompareSelected.boxed_clone(), cx);
    })
    .expect("open compare");
    cx.run_until_parked();
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("stage-compare-{suffix}"),
    ));
}

fn png_with_metadata_for_shot(base: &[u8], keyword: &str, value: &str) -> Vec<u8> {
    let crc32 = |bytes: &[u8]| -> u32 {
        let mut crc = 0xFFFF_FFFF_u32;
        for &b in bytes {
            crc ^= u32::from(b);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    };
    let iend = base.len() - 12;
    let mut payload = Vec::new();
    payload.extend_from_slice(keyword.as_bytes());
    payload.push(0);
    payload.extend_from_slice(value.as_bytes());
    let mut chunk = Vec::with_capacity(12 + payload.len());
    chunk.extend_from_slice(&u32::try_from(payload.len()).expect("len").to_be_bytes());
    chunk.extend_from_slice(b"tEXt");
    chunk.extend_from_slice(&payload);
    let mut crc_in = Vec::with_capacity(4 + payload.len());
    crc_in.extend_from_slice(b"tEXt");
    crc_in.extend_from_slice(&payload);
    chunk.extend_from_slice(&crc32(&crc_in).to_be_bytes());

    let mut out = Vec::with_capacity(base.len() + chunk.len());
    out.extend_from_slice(&base[..iend]);
    out.extend_from_slice(&chunk);
    out.extend_from_slice(&base[iend..]);
    out
}

fn stage_inspector_shots(dir: &Path, mode: ThemeMode, suffix: &str, written: &mut Vec<PathBuf>) {
    use gpui_kit::Action as _;
    let (_tmp, root) = folder("studio", &[]);
    std::fs::create_dir_all(&root).expect("mkdir");
    let root = explorer::canonical(&root).expect("studio exists");
    let prompt = "bioluminescent obsidian lantern on wet basalt cliff, volumetric coastal fog, anamorphic rim light\nNegative prompt: blurry, watermark, oversaturated\nSteps: 28, Sampler: DPM++ 2M, Schedule type: Karras, CFG scale: 6.5, Seed: 42428819, Size: 1440x960, Model: flux1-dev";
    let png = png_with_metadata_for_shot(&photo(1440, 960), "parameters", prompt);
    let target = root.join("lantern_render.png");
    std::fs::write(&target, png).expect("write lantern");

    let mut cx = context();
    let (handle, view) = open_with(
        &mut cx,
        Launch::Folders(vec![root]),
        size(px(1200.), px(760.)),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::ExpandAll.boxed_clone(), cx);
    })
    .expect("expand");
    cx.run_until_parked();

    let ix = cx.update(|cx| {
        view.read(cx)
            .state()
            .read(cx)
            .explorer()
            .expect("explorer")
            .tree()
            .find_abs(&target)
            .expect("lantern")
            .index()
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("row", ix), cx);
    })
    .expect("open lantern");
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::ToggleInspector.boxed_clone(), cx);
    })
    .expect("open inspector");
    cx.run_until_parked();
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("stage-inspector-{suffix}"),
    ));
}

fn command_center_shots(dir: &Path, mode: ThemeMode, suffix: &str, written: &mut Vec<PathBuf>) {
    use gpui_kit::Action as _;
    let (_tmp, root) = folder(
        "studio",
        &[("notes.md", "# Notes"), ("main.rs", "fn main() {}")],
    );
    let root = explorer::canonical(&root).expect("studio exists");
    let inst_dir = tempfile::tempdir().expect("temp dir");

    let mut cx = context();
    let (handle, _) = open_with(
        &mut cx,
        Launch::Folders(vec![root.clone()]),
        size(px(1100.), px(720.)),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::OpenCommandPalette.boxed_clone(), cx);
    })
    .expect("open command palette");
    cx.run_until_parked();
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("command-palette-{suffix}"),
    ));

    let mut cx = context();
    let (handle, _) = open_with(
        &mut cx,
        Launch::Folders(vec![root.clone()]),
        size(px(1100.), px(720.)),
        Session {
            indexing_paused: true,
            ..Session::default()
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::OpenKeyboardShortcuts.boxed_clone(), cx);
    })
    .expect("open keyboard shortcuts");
    cx.run_until_parked();
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("keyboard-shortcuts-{suffix}"),
    ));

    let mut cx = context();
    let (handle, _) = open_with(
        &mut cx,
        Launch::Folders(vec![root]),
        size(px(1100.), px(720.)),
        Session {
            indexing_paused: true,
            mcp_mode: viewer::McpAccessMode::UiControl,
            mcp_instance_path: Some(inst_dir.path().join("mcp-instance.json")),
            ..Session::default()
        },
    );
    cx.update_window(handle, |_, window, cx| {
        window.dispatch_action(viewer::keys::OpenMcpControlCenter.boxed_clone(), cx);
    })
    .expect("open mcp server");
    cx.run_until_parked();
    written.push(save(
        &mut cx,
        handle,
        mode,
        dir,
        &format!("mcp-server-{suffix}"),
    ));
}

fn write_live_text_poster(path: &Path) {
    let (w, h) = (960_u32, 600_u32);
    let mut img = image::RgbImage::from_pixel(w, h, image::Rgb([248, 247, 244]));
    let ink = image::Rgb([24, 24, 27]);
    let mut fill = |x: u32, y: u32, rw: u32, rh: u32| {
        for dy in 0..rh {
            for dx in 0..rw {
                img.put_pixel(x + dx, y + dy, ink);
            }
        }
    };
    let draw_line = |text: &str, top: u32, fill: &mut dyn FnMut(u32, u32, u32, u32)| {
        let (gh, gw, s) = (84_u32, 50_u32, 10_u32);
        let mut x = 120_u32;
        for ch in text.chars() {
            match ch {
                ' ' => {
                    x += 38;
                    continue;
                }
                'H' => {
                    fill(x, top, s, gh);
                    fill(x + gw - s, top, s, gh);
                    fill(x, top + (gh - s) / 2, gw, s);
                }
                'E' => {
                    fill(x, top, s, gh);
                    fill(x, top, gw, s);
                    fill(x, top + (gh - s) / 2, gw - 8, s);
                    fill(x, top + gh - s, gw, s);
                }
                'L' => {
                    fill(x, top, s, gh);
                    fill(x, top + gh - s, gw, s);
                }
                'O' => {
                    fill(x, top, s, gh);
                    fill(x + gw - s, top, s, gh);
                    fill(x, top, gw, s);
                    fill(x, top + gh - s, gw, s);
                }
                'T' => {
                    fill(x, top, gw, s);
                    fill(x + (gw - s) / 2, top, s, gh);
                }
                'S' => {
                    fill(x, top, gw, s);
                    fill(x, top, s, gh / 2);
                    fill(x, top + (gh - s) / 2, gw, s);
                    fill(x + gw - s, top + gh / 2, s, gh / 2);
                    fill(x, top + gh - s, gw, s);
                }
                _ => {}
            }
            x += gw + 16;
        }
    };
    draw_line("HELLO TEST", 160, &mut fill);
    draw_line("TEST HELLO", 320, &mut fill);
    img.save(path).expect("write live text poster");
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    reason = "synthetic WAV fixture for offscreen audio screenshots"
)]
fn write_shot_wav(
    path: &Path,
    sample_rate: u32,
    duration_ms: u32,
    freq_hz: f32,
    sustained: bool,
    acid_bpm: Option<f32>,
    smpl_loop: Option<(u32, u32)>,
) {
    let frames = (u64::from(sample_rate) * u64::from(duration_ms) / 1000) as usize;
    let mut seed = 0x51A7_1234_u32;
    let samples: Vec<i16> = (0..frames)
        .map(|i| {
            let t = i as f32 / sample_rate as f32;
            let norm = i as f32 / frames.max(1) as f32;
            let env = if sustained {
                (norm * 6.0).min(1.0)
                    * ((1.0 - norm) * 4.0).min(1.0)
                    * (0.55 + 0.45 * (norm * 14.0).sin().abs())
            } else {
                (-t * 6.5).exp()
            };
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let noise = ((seed >> 8) as f32 / (1_u32 << 24) as f32) * 2.0 - 1.0;
            let tone = (std::f32::consts::TAU * freq_hz * t).sin() * 0.78 + noise * 0.22;
            (tone * env * 29_000.0) as i16
        })
        .collect();
    let data_bytes = (samples.len() * 2) as u32;
    let mut body = Vec::new();
    body.extend_from_slice(b"WAVEfmt ");
    body.extend_from_slice(&16u32.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&1u16.to_le_bytes());
    body.extend_from_slice(&sample_rate.to_le_bytes());
    body.extend_from_slice(&(sample_rate * 2).to_le_bytes());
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
        body.extend_from_slice(&[0u8; 12]);
        body.extend_from_slice(&start.to_le_bytes());
        body.extend_from_slice(&end.to_le_bytes());
        body.extend_from_slice(&[0u8; 8]);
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
    std::fs::write(path, out).expect("write shot wav");
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::too_many_lines,
    reason = "synthetic gradient Matroska fixture for offscreen video screenshots"
)]
fn write_shot_mkv(path: &Path, frames: &[(u64, [u8; 3], [u8; 3])], with_audio: bool) {
    use image::codecs::jpeg::JpegEncoder;
    use image::{Rgb, RgbImage};
    use std::io::Cursor;

    let (w, h) = (320u32, 180u32);
    let step_ms = if frames.len() > 1 {
        frames[1].0.saturating_sub(frames[0].0).max(500)
    } else {
        1_000
    };
    let duration_ms = frames.last().map_or(0, |(ts, ..)| *ts) + step_ms;

    let jpegs: Vec<(u64, Vec<u8>)> = frames
        .iter()
        .map(|&(ts, top, bot)| {
            let img = RgbImage::from_fn(w, h, |x, y| {
                let fy = y as f32 / (h - 1) as f32;
                let fx = x as f32 / (w - 1) as f32;
                // Subtle sunlit horizon band so the video frame looks rich and photographic.
                let glow = (1.0 - ((fy - 0.42).abs() * 4.5).min(1.0)) * (1.0 - (fx - 0.5).abs());
                let lerp = |a: u8, b: u8| -> u8 {
                    let base = f32::from(a) * (1.0 - fy) + f32::from(b) * fy;
                    (base + glow * 45.0).clamp(0.0, 255.0) as u8
                };
                Rgb([
                    lerp(top[0], bot[0]),
                    lerp(top[1], bot[1]),
                    lerp(top[2], bot[2]),
                ])
            });
            let mut buf = Cursor::new(Vec::new());
            JpegEncoder::new_with_quality(&mut buf, 85)
                .encode_image(&img)
                .expect("encode shot frame");
            (ts, buf.into_inner())
        })
        .collect();

    let vint = |out: &mut Vec<u8>, len: usize| {
        let val = len as u64;
        if val < 0x7F {
            out.push(0x80 | val as u8);
        } else if val < 0x3FFF {
            out.extend_from_slice(&(0x4000 | val as u16).to_be_bytes());
        } else {
            let b = (0x0020_0000 | val as u32).to_be_bytes();
            out.extend_from_slice(&b[1..4]);
        }
    };
    let elem = |out: &mut Vec<u8>, id: &[u8], payload: &[u8]| {
        out.extend_from_slice(id);
        vint(out, payload.len());
        out.extend_from_slice(payload);
    };
    let number = |out: &mut Vec<u8>, id: &[u8], val: u64| {
        let raw = val.to_be_bytes();
        let nz = raw.iter().position(|&b| b != 0).unwrap_or(7);
        elem(out, id, &raw[nz..]);
    };

    let mut ebml = Vec::new();
    number(&mut ebml, &[0x42, 0x86], 1);
    number(&mut ebml, &[0x42, 0xF7], 1);
    number(&mut ebml, &[0x42, 0xF2], 4);
    number(&mut ebml, &[0x42, 0xF3], 8);
    elem(&mut ebml, &[0x42, 0x82], b"matroska");
    number(&mut ebml, &[0x42, 0x87], 4);
    number(&mut ebml, &[0x42, 0x85], 2);

    let mut info = Vec::new();
    number(&mut info, &[0x2A, 0xD7, 0xB1], 1_000_000);
    elem(
        &mut info,
        &[0x44, 0x89],
        &(duration_ms as f64).to_be_bytes(),
    );
    elem(&mut info, &[0x4D, 0x80], b"strikebrain");
    elem(&mut info, &[0x57, 0x41], b"strikebrain");

    let mut vs = Vec::new();
    number(&mut vs, &[0xB0], u64::from(w));
    number(&mut vs, &[0xBA], u64::from(h));
    let mut vt = Vec::new();
    number(&mut vt, &[0xD7], 1);
    number(&mut vt, &[0x73, 0xC5], 1);
    number(&mut vt, &[0x83], 1);
    elem(&mut vt, &[0x86], b"V_MJPEG");
    elem(&mut vt, &[0xE0], &vs);
    let mut tracks = Vec::new();
    elem(&mut tracks, &[0xAE], &vt);

    if with_audio {
        let mut as_ = Vec::new();
        elem(&mut as_, &[0xB5], &16_000.0_f64.to_be_bytes());
        number(&mut as_, &[0x9F], 1);
        number(&mut as_, &[0x62, 0x64], 16);
        let mut at = Vec::new();
        number(&mut at, &[0xD7], 2);
        number(&mut at, &[0x73, 0xC5], 2);
        number(&mut at, &[0x83], 2);
        elem(&mut at, &[0x86], b"A_PCM/INT/LIT");
        elem(&mut at, &[0xE1], &as_);
        elem(&mut tracks, &[0xAE], &at);
    }

    let mut cluster = Vec::new();
    number(&mut cluster, &[0xE7], 0);
    for (ts, jpeg) in &jpegs {
        let mut block = Vec::with_capacity(4 + jpeg.len());
        block.push(0x81);
        block.extend_from_slice(&(*ts as i16).to_be_bytes());
        block.push(0x80);
        block.extend_from_slice(jpeg);
        elem(&mut cluster, &[0xA3], &block);
    }
    let mut seg = Vec::new();
    elem(&mut seg, &[0x15, 0x49, 0xA9, 0x66], &info);
    elem(&mut seg, &[0x16, 0x54, 0xAE, 0x6B], &tracks);
    elem(&mut seg, &[0x1F, 0x43, 0xB6, 0x75], &cluster);

    let mut out = Vec::new();
    elem(&mut out, &[0x1A, 0x45, 0xDF, 0xA3], &ebml);
    elem(&mut out, &[0x18, 0x53, 0x80, 0x67], &seg);
    std::fs::write(path, out).expect("write shot mkv");
}
