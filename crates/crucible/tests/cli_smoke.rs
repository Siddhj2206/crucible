use std::process::Command;

use serde_json::Value;

fn crucible_bin() -> &'static str {
    env!("CARGO_BIN_EXE_crucible")
}

#[test]
fn cli_end_to_end_lifecycle_and_exit_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let data_home = tmp.path().join("data");
    let state_home = tmp.path().join("state");

    let run = |args: &[&str]| {
        Command::new(crucible_bin())
            .args(args)
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_STATE_HOME", &state_home)
            .output()
            .unwrap()
    };

    // 1. doctor --json succeeds and reports structured capabilities.
    let out = run(&["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(doc["app"], "crucible");
    assert!(doc["capabilities"]["kvm"].is_object());

    // 2. list --json starts empty.
    let out = run(&["list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 0);

    // 3. status of a missing VM returns exit code 3 (NOT_FOUND) with JSON error.
    let out = run(&["status", "does-not-exist", "--json"]);
    assert_eq!(out.status.code(), Some(3));
    let err: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err["code"], 3);

    // 4. create a live-iso VM (no qemu-img needed) with port forward and share.
    let out = run(&[
        "create",
        "smoke-vm",
        "--live",
        "--vcpus",
        "2",
        "--memory-mib",
        "1024",
        "--port",
        "2222:22",
        "--share",
        "/tmp:work:ro",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let created: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(created["name"], "smoke-vm");
    assert_eq!(created["mode"], "live-iso");
    assert_eq!(created["vcpus"], 2);

    // 5. list --json shows the created VM as stopped.
    let out = run(&["list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["name"], "smoke-vm");
    assert_eq!(list[0]["state"], "stopped");

    // 6. status --json reports honest stopped state.
    let out = run(&["status", "smoke-vm", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["state"], "stopped");
    assert_eq!(st["guest_agent"], false);
    assert_eq!(st["serial_ready"], false);

    // 7. stop on a stopped VM returns exit code 4 (STATE).
    let out = run(&["stop", "smoke-vm", "--json"]);
    assert_eq!(out.status.code(), Some(4));

    // 8. rm --json removes the VM cleanly.
    let out = run(&["rm", "smoke-vm", "--json"]);
    assert_eq!(out.status.code(), Some(0));

    // 9. list --json is empty again.
    let out = run(&["list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(list.as_array().unwrap().is_empty());
}
