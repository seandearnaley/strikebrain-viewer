use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, TestAppContext};
use viewer::keys::{
    OpenCommandPalette, OpenKeyboardShortcuts, OpenMcpControlCenter, OpenQuickOpen, StartPresenting,
};
use viewer::{AppState, Appearance, Launch};

use crate::{click, current, dispatch, folder, node, open_app, press, read, row};

fn has_element(cx: &mut TestAppContext, handle: AnyWindowHandle, id: &'static str) -> bool {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.try_find(id).is_some()
    })
    .expect("check element")
}

fn type_in_window(cx: &mut TestAppContext, handle: AnyWindowHandle, text: &str) {
    cx.update_window(handle, |_, window, cx| {
        window.input(text, cx);
    })
    .expect("type text");
    cx.run_until_parked();
}

#[gpui_kit::test]
fn command_palette_opens_filters_and_runs_commands(cx: &mut TestAppContext) {
    let dir = folder(&[("alpha.txt", "hello"), ("beta.rs", "fn main() {}")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));

    assert!(!has_element(cx, handle, "command-palette"));
    assert!(!cx.update(|cx| view.read(cx).explorer_hidden()));

    dispatch(cx, handle, OpenCommandPalette);
    assert!(has_element(cx, handle, "command-palette"));

    type_in_window(cx, handle, "Toggle Sidebar");
    press(cx, handle, "enter");
    assert!(!has_element(cx, handle, "command-palette"));
    assert!(cx.update(|cx| view.read(cx).explorer_hidden()));

    press(cx, handle, "f1");
    assert!(has_element(cx, handle, "command-palette"));
    press(cx, handle, "escape");
    assert!(!has_element(cx, handle, "command-palette"));
}

#[gpui_kit::test]
fn quick_open_navigates_to_workspace_files_and_switches_modes(cx: &mut TestAppContext) {
    let dir = folder(&[("notes.md", "# Notes"), ("diagram.txt", "box")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));

    dispatch(cx, handle, OpenQuickOpen);
    assert!(has_element(cx, handle, "command-palette"));

    click(cx, handle, "palette-mode-commands");
    click(cx, handle, "palette-mode-shortcuts");
    click(cx, handle, "palette-mode-files");

    type_in_window(cx, handle, "notes.md");
    press(cx, handle, "enter");
    assert!(!has_element(cx, handle, "command-palette"));

    assert_eq!(current(cx, &view), Some(node(cx, &view, "notes.md")));
}

#[gpui_kit::test]
fn sub_prompt_changes_appearance_and_escape_unwinds_cleanly(cx: &mut TestAppContext) {
    let dir = folder(&[("a.txt", "a")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    assert_eq!(
        cx.update(|cx| view.read(cx).appearance()),
        Appearance::System
    );

    dispatch(cx, handle, OpenCommandPalette);
    assert!(has_element(cx, handle, "command-palette"));

    type_in_window(cx, handle, "Set Appearance");
    press(cx, handle, "enter");
    assert!(has_element(cx, handle, "palette-sub-prompt"));

    press(cx, handle, "escape");
    assert!(!has_element(cx, handle, "palette-sub-prompt"));
    assert!(has_element(cx, handle, "command-palette"));

    press(cx, handle, "escape");
    assert!(!has_element(cx, handle, "command-palette"));

    dispatch(cx, handle, OpenCommandPalette);
    type_in_window(cx, handle, "Set Appearance");
    press(cx, handle, "enter");
    assert!(has_element(cx, handle, "palette-sub-prompt"));
    type_in_window(cx, handle, "Dark");
    press(cx, handle, "enter");
    assert!(!has_element(cx, handle, "command-palette"));
    assert_eq!(cx.update(|cx| view.read(cx).appearance()), Appearance::Dark);
}

#[gpui_kit::test]
fn palette_shortcuts_and_mcp_dialogs_are_blocked_while_presenting(cx: &mut TestAppContext) {
    let dir = folder(&[("slide.txt", "content")]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let slide = node(cx, &view, "slide.txt");
    click(cx, handle, row(slide));
    dispatch(cx, handle, StartPresenting);
    assert!(read(cx, &view, AppState::is_presenting));

    dispatch(cx, handle, OpenCommandPalette);
    assert!(!has_element(cx, handle, "command-palette"));
    dispatch(cx, handle, OpenQuickOpen);
    assert!(!has_element(cx, handle, "command-palette"));
    dispatch(cx, handle, OpenKeyboardShortcuts);
    assert!(!has_element(cx, handle, "shortcuts-dialog"));
    dispatch(cx, handle, OpenMcpControlCenter);
    assert!(!has_element(cx, handle, "mcp-dialog"));
}
