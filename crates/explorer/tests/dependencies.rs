use std::collections::{BTreeMap, BTreeSet};

type Locked = BTreeMap<String, BTreeSet<String>>;

const WINDOW_SYSTEMS: [&str; 4] = ["objc2-app-kit", "wayland-client", "winit", "x11rb"];

fn locked() -> Locked {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    let text = std::fs::read_to_string(path).expect("the workspace commits its Cargo.lock");
    let mut locked = Locked::new();
    for package in text.split("[[package]]").skip(1) {
        let name = package
            .lines()
            .find_map(|line| line.strip_prefix("name = \"")?.strip_suffix('"'))
            .expect("Cargo names every package it locks");
        let dependencies = package
            .lines()
            .filter_map(|line| line.strip_prefix(" \"")?.split([' ', '"']).next())
            .map(str::to_owned);
        locked
            .entry(name.to_owned())
            .or_default()
            .extend(dependencies);
    }
    locked
}

fn is_gpui(name: &str) -> bool {
    name.starts_with("gpui")
}

fn brings_in_ui(locked: &Locked, dependency: &str) -> bool {
    let mut seen = BTreeSet::new();
    let mut next = vec![dependency];
    while let Some(name) = next.pop() {
        if is_gpui(name) || WINDOW_SYSTEMS.contains(&name) {
            return true;
        }
        if seen.insert(name) {
            next.extend(locked[name].iter().map(String::as_str));
        }
    }
    false
}

#[test]
fn the_engine_has_no_ui_dependency() {
    let locked = locked();
    assert!(brings_in_ui(&locked, "viewer"));

    for headless in ["explorer", "strikebrain-mermaid"] {
        let ui: Vec<_> = locked[headless]
            .iter()
            .filter(|dependency| brings_in_ui(&locked, dependency))
            .collect();
        assert!(
            ui.is_empty(),
            "{headless} lists {ui:?}, which bring in GPUI or a window system. \
             Keep headless crates UI-free and put GPUI adapters in crates/viewer."
        );
    }
}

#[test]
fn gpui_comes_only_through_the_kit() {
    let locked = locked();
    let direct: Vec<_> = locked
        .iter()
        .filter(|(package, _)| !is_gpui(package))
        .flat_map(|(package, dependencies)| {
            dependencies
                .iter()
                .filter(|dependency| is_gpui(dependency) && *dependency != "gpui-kit")
                .map(move |dependency| format!("{package} depends on {dependency}"))
        })
        .collect();
    assert!(
        direct.is_empty(),
        "{direct:?}. Depend on gpui-kit alone, which pins the GPUI it is built on: GPUI's items \
         are at `gpui_kit::`, and its other crates at `gpui_kit::{{base, component, platform, assets}}`."
    );
}
