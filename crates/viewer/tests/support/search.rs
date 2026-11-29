//! Shared actions and measurements for the UI suite and the native indexing benchmark.
use std::time::Instant;

use explorer::NodeId;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, ElementId, Entity, Point, TestAppContext,
    WindowBounds, WindowOptions, px, size,
};
use viewer::{AppState, AppView, Launch, Session};

/// Opens the app as `open_app` does, with `session`.
pub(crate) fn open_app_with_session(
    cx: &mut TestAppContext,
    launch: Launch,
    session: Session,
) -> (AnyWindowHandle, Entity<AppView>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        viewer::init(cx);
    });
    let opened = cx.update(|cx| {
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                    Point::default(),
                    size(px(1000.), px(700.)),
                ))),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| AppView::with_session(launch, session, window, cx)),
        )
        .expect("open test window")
    });
    cx.run_until_parked();
    opened
}

/// Reads the application state.
pub(crate) fn read<R>(
    cx: &mut TestAppContext,
    view: &Entity<AppView>,
    f: impl FnOnce(&AppState) -> R,
) -> R {
    cx.update(|cx| f(view.read(cx).state().read(cx)))
}

pub(crate) fn row(id: NodeId) -> ElementId {
    ("row", id.index()).into()
}

pub(crate) fn current(cx: &mut TestAppContext, view: &Entity<AppView>) -> Option<NodeId> {
    read(cx, view, AppState::current)
}

/// Presses `key` in the window and lets every task finish.
pub(crate) fn press(cx: &mut TestAppContext, handle: AnyWindowHandle, key: &str) {
    cx.update_window(handle, |_, window, cx| window.press(key, cx))
        .expect("press a key");
    cx.run_until_parked();
}

/// Clicks the element `id` and lets every task finish.
pub(crate) fn click(cx: &mut TestAppContext, handle: AnyWindowHandle, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(handle, |_, window, cx| window.click(id, cx))
        .expect("click");
    cx.run_until_parked();
}

pub(crate) fn search_scope(cx: &mut TestAppContext, handle: AnyWindowHandle, label: &str) {
    click_label(cx, handle, "search-mode", label);
}

pub(crate) fn click_label(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    group: &'static str,
    label: &str,
) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let mut controls = window.within(group);
        let id = controls
            .find_by_label(label)
            .path()
            .last()
            .cloned()
            .expect("a labelled control has an ID");
        controls.click(id, cx);
    })
    .expect("choose the labelled control");
    cx.run_until_parked();
}

/// Dispatches `action` from the focused element, as a key, a menu item or
/// a button does, and lets every task finish.
pub(crate) fn dispatch(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    action: impl gpui_kit::Action,
) {
    cx.update_window(handle, |_, window, cx| {
        // The action travels the dispatch path of the frame on screen.
        window.render_frame(cx);
        window.dispatch_action(Box::new(action), cx);
    })
    .expect("dispatch an action");
    cx.run_until_parked();
}

/// Clicks into the filter input, types `text` there and lets the filter
/// job land.
pub(crate) fn type_query(cx: &mut TestAppContext, handle: AnyWindowHandle, text: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.click("filter", cx);
        window.input(text, cx);
    })
    .expect("type into the filter");
    cx.run_until_parked();
}

pub(crate) fn status(cx: &mut TestAppContext, window: AnyWindowHandle, id: &str) -> Option<String> {
    cx.run_until_parked();
    cx.update_window(window, |_, w, cx| {
        w.render_frame(cx);
        w.try_find(id.to_owned())
            .and_then(|node| node.label().map(str::to_owned))
    })
    .expect("read the window status")
}

pub(crate) fn samples(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    view: &Entity<AppView>,
) -> Vec<u128> {
    dispatch(cx, window, viewer::keys::FocusExplorer);
    let first = read(cx, view, |state| {
        let e = state.explorer().expect("benchmark folder has opened");
        e.rows()
            .iter()
            .copied()
            .find(|id| e.tree().is_file(*id))
            .expect("benchmark folder lists images")
    });
    click(cx, window, row(first));
    let mut samples = Vec::new();
    for i in 0..124 {
        let before = current(cx, view);
        let started = Instant::now();
        press(cx, window, if i % 8 < 4 { "down" } else { "up" });
        cx.update_window(window, |_, w, cx| w.render_frame(cx))
            .expect("render the preview");
        let elapsed = started.elapsed().as_micros();
        assert_ne!(before, current(cx, view), "preview must move");
        if i >= 4 {
            samples.push(elapsed);
        }
    }
    samples.sort_unstable();
    samples
}
