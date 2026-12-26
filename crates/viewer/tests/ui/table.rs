use std::fmt::Write as _;

use gpui_kit::component::input::Copy;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, ElementId, TestAppContext};
use viewer::Launch;

use crate::stage::{Shown, probe, shown};
use crate::{click, clipboard, current, dispatch, folder, node, open_app, press, row};

fn cell(row: u64, column: u64) -> ElementId {
    ("table-cell", (row << 32) | column).into()
}

fn label(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    id: impl Into<ElementId>,
) -> Option<String> {
    let id = id.into();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find(id)
            .and_then(|found| found.label().map(str::to_owned))
    })
    .expect("read a label")
}

fn long_table() -> String {
    let mut text = String::from("name,amount\n");
    for i in 0..500 {
        let name = if i % 200 == 150 { "beacon" } else { "row" };
        writeln!(text, "{name} {i},{i}.5").expect("write to a string");
    }
    text
}

#[gpui_kit::test]
fn a_csv_file_shows_as_a_table_and_t_or_the_switch_shows_its_text(cx: &mut TestAppContext) {
    let dir = folder(&[
        (
            "a.csv",
            "city,rent\nOslo,\"1,200\"\n\"Bonn\nam Rhein\",900\n",
        ),
        ("b.tsv", "x\ty\n1\t2\n"),
        ("c.csv", "just one column\nof words\n"),
        ("d.txt", "a,b\n1,2\n"),
    ]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "a.csv");
    click(cx, handle, row(file));

    assert_eq!(shown(cx, handle), Some(Shown::Table("a.csv".into())));
    assert_eq!(
        label(cx, handle, ("col-header", 1_usize)).as_deref(),
        Some("rent")
    );
    assert_eq!(label(cx, handle, cell(0, 1)).as_deref(), Some("1,200"));
    assert_eq!(
        label(cx, handle, cell(1, 0)).as_deref(),
        Some("Bonn am Rhein")
    );
    assert_eq!(
        label(cx, handle, "stage-table-size").as_deref(),
        Some("2 rows × 2 columns")
    );

    click(cx, handle, "stage-as-text");
    assert_eq!(shown(cx, handle), Some(Shown::Code("a.csv".into())));
    assert_eq!(label(cx, handle, "stage-table-size"), None);
    click(cx, handle, "stage");
    press(cx, handle, "t");
    assert_eq!(shown(cx, handle), Some(Shown::Table("a.csv".into())));
    press(cx, handle, "t");

    press(cx, handle, "right");
    assert_eq!(shown(cx, handle), Some(Shown::Code("b.tsv".into())));
    click(cx, handle, "stage-as-table");
    assert_eq!(shown(cx, handle), Some(Shown::Table("b.tsv".into())));

    for (path, name) in [("c.csv", "c.csv"), ("d.txt", "d.txt")] {
        let file = node(cx, &view, path);
        click(cx, handle, row(file));
        assert_eq!(shown(cx, handle), Some(Shown::Code(name.into())));
        assert_eq!(label(cx, handle, "stage-as-table"), None);
    }
}

#[gpui_kit::test]
fn a_clicked_cell_copies_and_the_stage_keys_still_work_over_the_table(cx: &mut TestAppContext) {
    let dir = folder(&[
        ("a.csv", &long_table()),
        ("b.csv", "x,y\n\"two\nlines\",2\n"),
    ]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let first = node(cx, &view, "a.csv");
    let second = node(cx, &view, "b.csv");
    click(cx, handle, row(first));
    click(cx, handle, cell(1, 1));
    dispatch(cx, handle, Copy);
    assert_eq!(clipboard(cx).as_deref(), Some("1.5"));

    press(cx, handle, "end");
    assert!(probe(cx, &view).scroll() > 1_000.);
    press(cx, handle, "home");
    assert!(probe(cx, &view).scroll().abs() < f32::EPSILON);
    press(cx, handle, "pagedown");
    assert!(probe(cx, &view).scroll() > 0.);

    press(cx, handle, "right");
    assert_eq!(current(cx, &view), Some(second));
    assert!(probe(cx, &view).scroll().abs() < f32::EPSILON);
    click(cx, handle, cell(0, 0));
    dispatch(cx, handle, Copy);
    assert_eq!(clipboard(cx).as_deref(), Some("two\nlines"));
    press(cx, handle, "t");
    assert_eq!(shown(cx, handle), Some(Shown::Code("b.csv".into())));
}

#[gpui_kit::test]
fn find_steps_through_the_cells_and_carries_over_to_the_text(cx: &mut TestAppContext) {
    let dir = folder(&[("a.csv", &long_table())]);
    let (handle, view) = open_app(cx, Launch::Folders(vec![dir.path().to_owned()]));
    let file = node(cx, &view, "a.csv");
    click(cx, handle, row(file));
    click(cx, handle, "stage");
    press(cx, handle, "secondary-f");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let find_bar = window.find("stage-find-bar").bounds();
        let header = window.find(("col-header", 0_usize)).bounds();
        assert!(
            header.top() >= find_bar.bottom(),
            "Table header ({header:?}) should sit below Find bar ({find_bar:?})"
        );
        window.input("BEACON", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let count = |cx: &mut TestAppContext| label(cx, handle, "stage-find-count");
    assert_eq!(count(cx).as_deref(), Some("1 of 2"));
    let first = probe(cx, &view).scroll();
    assert!(first > 0.);
    press(cx, handle, "enter");
    assert_eq!(count(cx).as_deref(), Some("2 of 2"));
    assert!(probe(cx, &view).scroll() > first);
    assert_eq!(
        label(cx, handle, cell(350, 0)).as_deref(),
        Some("beacon 350")
    );

    press(cx, handle, "backspace");
    assert_eq!(count(cx).as_deref(), Some("2 of 2"));
    press(cx, handle, "enter");
    assert_eq!(count(cx).as_deref(), Some("1 of 2"));

    click(cx, handle, "stage-as-text");
    assert_eq!(shown(cx, handle), Some(Shown::Code("a.csv".into())));
    assert!(count(cx).is_some_and(|count| count.ends_with("of 2")));
    click(cx, handle, "stage-as-table");
    assert!(count(cx).is_some_and(|count| count.ends_with("of 2")));

    click(cx, handle, "stage-find-case");
    assert!(!count(cx).is_some_and(|count| count.ends_with("of 2")));
}
