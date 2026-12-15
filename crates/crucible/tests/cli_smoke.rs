use std::fs;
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
    let iso_file = tmp.path().join("live.iso");
    fs::write(&iso_file, b"fake-iso").unwrap();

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

    // 3. Unknown VM returns exit code 3 (NOT_FOUND) consistently across all commands.
    for cmd_args in [
        &["status", "does-not-exist", "--json"][..],
        &["console", "does-not-exist", "--json"][..],
        &["stop", "does-not-exist", "--json"][..],
        &["screenshot", "does-not-exist", "--json"][..],
        &["rm", "does-not-exist", "--json"][..],
        &["exec", "does-not-exist", "--json", "--", "true"][..],
    ] {
        let out = run(cmd_args);
        assert_eq!(
            out.status.code(),
            Some(3),
            "expected exit 3 for {cmd_args:?}, got {:?}",
            out.status.code()
        );
        let err: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(err["code"], 3);
    }

    // 4. Invalid creation flags (live without --iso, or --live with --disk) return exit 2.
    let out = run(&["create", "bad-live", "--live", "--json"]);
    assert_eq!(out.status.code(), Some(2));
    let out = run(&[
        "create",
        "bad-combo",
        "--live",
        "--disk",
        iso_file.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(2));

    // 5. Clap parse errors with --json return exit 2 and valid JSON.
    for bad_args in [
        &["--json", "unknown-subcmd"][..],
        &["create", "bad-flag", "--mode", "live-iso", "--json"][..],
    ] {
        let out = run(bad_args);
        assert_eq!(out.status.code(), Some(2), "args={bad_args:?}");
        let err: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(err["code"], 2);
    }

    // 5b. Detached run on unknown VM propagates exit code 3 and valid JSON.
    let out = run(&["run", "does-not-exist", "--headless", "--detach", "--json"]);
    assert_eq!(out.status.code(), Some(3));
    let err: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(err["code"], 3);

    // 6. Create a valid live-iso VM with port forward and shared folder.
    let out = run(&[
        "create",
        "smoke-vm",
        "--live",
        "--iso",
        iso_file.to_str().unwrap(),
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

    // 7. list --json shows the created VM as stopped.
    let out = run(&["list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["name"], "smoke-vm");
    assert_eq!(list[0]["state"], "stopped");

    // 8. status --json reports honest stopped state.
    let out = run(&["status", "smoke-vm", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["state"], "stopped");
    assert_eq!(st["guest_agent"], false);
    assert_eq!(st["serial_ready"], false);

    // 9. stop on a known stopped VM returns exit code 4 (STATE).
    let out = run(&["stop", "smoke-vm", "--json"]);
    assert_eq!(out.status.code(), Some(4));

    // 10. rm --json removes the VM cleanly.
    let out = run(&["rm", "smoke-vm", "--json"]);
    assert_eq!(out.status.code(), Some(0));

    // 11. list --json is empty again.
    let out = run(&["list", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(list.as_array().unwrap().is_empty());
}

#[test]
fn cli_detached_run_status_and_stop() {
    let tmp = tempfile::tempdir().unwrap();
    let data_home = tmp.path().join("data");
    let state_home = tmp.path().join("state");
    let iso_file = tmp.path().join("dummy.iso");
    fs::write(&iso_file, vec![0u8; 64 * 1024]).unwrap();

    let run = |args: &[&str]| {
        Command::new(crucible_bin())
            .args(args)
            .env("XDG_DATA_HOME", &data_home)
            .env("XDG_STATE_HOME", &state_home)
            .output()
            .unwrap()
    };

    // Only run the real QEMU detached launch if the host is KVM+QEMU+OVMF ready.
    let doc_out = run(&["doctor", "--json"]);
    assert_eq!(doc_out.status.code(), Some(0));
    let doc: Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    if doc["ready"] != Value::Bool(true) {
        return;
    }

    let out = run(&[
        "create",
        "detach-vm",
        "--live",
        "--iso",
        iso_file.to_str().unwrap(),
        "--vcpus",
        "1",
        "--memory-mib",
        "256",
        "--offline",
        "--json",
    ]);
    assert_eq!(out.status.code(), Some(0), "create failed: {out:?}");

    // Launch detached: must return promptly after QMP readiness with RuntimeState JSON.
    let out = run(&["run", "detach-vm", "--headless", "--detach", "--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "detached run failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let rt: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(rt["vm_name"], "detach-vm");
    assert_eq!(rt["headless"], true);
    assert!(rt["qemu"]["pid"].as_u64().unwrap() > 0);

    // Immediately query status (no sleep needed — --detach waits for QMP readiness).
    let out = run(&["status", "detach-vm", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["state"], "running");

    // Launching a second time while running must fail with exit code 4 (STATE).
    let out = run(&["run", "detach-vm", "--headless", "--detach", "--json"]);
    assert_eq!(out.status.code(), Some(4));

    // Stop the detached VM and verify clean teardown.
    let out = run(&["stop", "detach-vm", "--force", "--json"]);
    assert_eq!(out.status.code(), Some(0));

    let out = run(&["status", "detach-vm", "--json"]);
    assert_eq!(out.status.code(), Some(0));
    let st: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(st["state"], "stopped");

    let out = run(&["rm", "detach-vm", "--json"]);
    assert_eq!(out.status.code(), Some(0));
}
