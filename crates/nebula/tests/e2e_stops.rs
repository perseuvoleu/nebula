use std::process::{Command, Output};

nebula_core::isolate_test_git_env!();

fn nebula(data: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_nebula"))
        .args(args)
        .env("NEBULA_DATA_DIR", data)
        .env("NEBULA_SESSION_ID", "01CLISESSION")
        .env_remove("NEBULA_AGENT_ID")
        .output()
        .unwrap()
}

fn listed(data: &std::path::Path) -> Vec<serde_json::Value> {
    let out = nebula(data, &["stops", "list", "--json"]);
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn stops_registered_from_the_cli_are_listed_and_dropped_for_the_calling_session() {
    let data = tempfile::tempdir().unwrap();
    let add = nebula(
        data.path(),
        &[
            "stops", "add", "--label", "vite", "--", "pkill", "-f", "vite dev",
        ],
    );
    assert!(add.status.success(), "{add:?}");
    let keep = nebula(
        data.path(),
        &[
            "stops",
            "keep",
            "--label",
            "backup",
            "--check",
            "launchctl list b",
            "--",
            "launchctl remove b",
        ],
    );
    assert!(keep.status.success(), "{keep:?}");

    let entries = listed(data.path());
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0]["kind"], "stop");
    assert_eq!(entries[0]["command"], "pkill -f 'vite dev'");
    assert_eq!(entries[1]["kind"], "keep");
    assert_eq!(entries[1]["check_cmd"], "launchctl list b");

    assert!(nebula(data.path(), &["stops", "drop", "1"])
        .status
        .success());
    assert!(!nebula(data.path(), &["stops", "drop", "1"])
        .status
        .success());
    let left = listed(data.path());
    assert_eq!(left.len(), 1);
    assert_eq!(left[0]["label"], "backup");
}
