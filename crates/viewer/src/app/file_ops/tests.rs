use std::fs;
use std::path::{Path, PathBuf};

use gpui_kit::component::WindowExt as _;
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, TestAppContext};
use serde_json::{Value, json};

use crate::commands::dispatch::{CommandCaller, execute};
use crate::commands::registry::SafetyTier;
use crate::testing::open_app;
use crate::{Session, TrashBackend};

struct Refused {
    dir: tempfile::TempDir,
    trash: tempfile::TempDir,
    failures: Vec<(String, String)>,
}

impl Refused {
    fn names_in(&self, folder: &str) -> Vec<String> {
        let entries = fs::read_dir(self.dir.path().join(folder)).unwrap();
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

fn queue_behind_a_rename_and_lose_b(
    cx: &mut TestAppContext,
    command: &str,
    params: impl Fn(&Path) -> Value,
) -> Refused {
    let dir = tempfile::tempdir().unwrap();
    let trash = tempfile::tempdir().unwrap();
    let root: PathBuf = explorer::canonical(dir.path()).unwrap();
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(root.join(name), name).unwrap();
    }
    fs::create_dir(root.join("dest")).unwrap();
    let session = Session {
        trash_backend: TrashBackend::Directory(trash.path().to_owned()),
        ..Session::default()
    };
    let (handle, view) = open_app(cx, root.clone(), session);
    let agent = CommandCaller::Mcp {
        max_tier: SafetyTier::ReversibleFilesystem,
        dry_run: false,
    };
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |app, cx| {
            let rename = json!({ "path": root.join("a.txt"), "new_name": "first.txt" });
            execute(app, "file.rename_path", rename, agent, window, cx).unwrap();
            execute(app, command, params(&root), agent, window, cx).unwrap();
        });
        fs::remove_file(root.join("b.txt")).unwrap();
    })
    .unwrap();
    cx.run_until_parked();

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.notifications(cx).len(), 1);
        assert!(
            window.try_find("file-op-undo").is_none(),
            "the notice on screen is still the rename's, not the failure"
        );
    })
    .unwrap();
    let failures = cx.read_entity(&view, |app, _| {
        let entries = app.mcp_host().audit_entries().iter();
        entries
            .filter(|entry| !entry.ok)
            .map(|entry| (entry.target.clone(), entry.detail.clone()))
            .collect()
    });
    Refused {
        dir,
        trash,
        failures,
    }
}

fn b_and_c(root: &Path) -> [PathBuf; 2] {
    [root.join("b.txt"), root.join("c.txt")]
}

#[gpui_kit::test]
fn an_agents_move_with_a_missing_file_moves_nothing_and_says_so(cx: &mut TestAppContext) {
    let refused = queue_behind_a_rename_and_lose_b(
        cx,
        "file.move_paths",
        |root| json!({ "sources": b_and_c(root), "destination": root.join("dest") }),
    );
    assert_eq!(refused.names_in(""), ["c.txt", "dest", "first.txt"]);
    assert_eq!(refused.names_in("dest"), [] as [String; 0]);
    assert_eq!(
        refused.failures,
        [(
            "file.move_paths".to_owned(),
            "Agent couldn't move 2 items: 'b.txt' no longer exists. Nothing changed".to_owned()
        )]
    );
}

#[gpui_kit::test]
fn an_agents_trash_with_a_missing_file_trashes_nothing_and_says_so(cx: &mut TestAppContext) {
    let refused = queue_behind_a_rename_and_lose_b(
        cx,
        "file.move_to_trash",
        |root| json!({ "paths": b_and_c(root) }),
    );
    assert_eq!(refused.names_in(""), ["c.txt", "dest", "first.txt"]);
    assert_eq!(fs::read_dir(refused.trash.path()).unwrap().count(), 0);
    assert_eq!(
        refused.failures,
        [(
            "file.move_to_trash".to_owned(),
            "Agent couldn't move 2 items to Trash: 'b.txt' no longer exists. Nothing changed"
                .to_owned()
        )]
    );
}
