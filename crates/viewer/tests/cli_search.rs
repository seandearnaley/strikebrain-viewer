use std::fs;
use std::process::Command;

#[test]
fn cli_search_help_errors_and_unindexed_json_contract() {
    let bin = env!("CARGO_BIN_EXE_strikebrain-viewer");

    let help = Command::new(bin)
        .args(["search", "--help"])
        .output()
        .expect("run search --help");
    assert!(help.status.success());
    let help_stdout = String::from_utf8(help.stdout).unwrap();
    assert!(help_stdout.contains("Usage: strikebrain-viewer search"));
    assert!(help_stdout.contains("Exit codes:"));

    let missing_query = Command::new(bin)
        .args(["search"])
        .output()
        .expect("run search without query");
    assert_eq!(missing_query.status.code(), Some(1));
    let stderr = String::from_utf8(missing_query.stderr).unwrap();
    assert!(stderr.contains("missing search query"));

    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("photos");
    let store = tmp.path().join("store");
    let state = tmp.path().join("state.json");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("sneakers.jpg"), b"img").unwrap();
    let system_temp = tmp.path().join("temp");
    let left_by_a_killed_search =
        system_temp.join("strikebrain-viewer-ro-999999991-0123456789abcdef0123456789abcdef");
    fs::create_dir_all(&left_by_a_killed_search).unwrap();

    let out = Command::new(bin)
        .args(["search", "--folder"])
        .arg(&folder)
        .args(["--mode", "exact", "red sneakers"])
        .env("STRIKEBRAIN_VIEWER_SEARCH_DIR", &store)
        .env("STRIKEBRAIN_VIEWER_STATE", &state)
        .env("TMPDIR", &system_temp)
        .env("TMP", &system_temp)
        .output()
        .expect("run search against unindexed folder");
    assert_eq!(out.status.code(), Some(2));
    let json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout must be valid JSON");
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["query"], "red sneakers");
    assert_eq!(json["up_to_date"], false);
    assert_eq!(json["folders"][0]["status"], "not_indexed");
    assert_eq!(json["results"].as_array().unwrap().len(), 0);
    assert!(!left_by_a_killed_search.exists());
    assert!(!store.exists(), "read-only CLI must never create store");
    assert!(
        !state.exists(),
        "read-only CLI must never create state.json"
    );
}
