#![cfg(windows)]
//! The Windows CLI path: `init` starts the daemon on a named pipe, `id`
//! attaches over it, and `doctor` probes the pipe instead of assuming it.
//!
//! Run it under Wine with the daemon built first:
//!
//! ```text
//! cargo xwin build -p ovvc-daemon -p ovvc-cli --target x86_64-pc-windows-msvc
//! CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER=wine \
//!   cargo xwin test -p ovvc-cli --target x86_64-pc-windows-msvc \
//!   --test windows_smoke -- --test-threads=1
//! ```

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use ovvc_ipc::{DaemonClient, Endpoint, Op};

const BIN: &str = env!("CARGO_BIN_EXE_ovvc-cli");

fn isolate(command: &mut Command, root: &Path) {
    command
        .env("OVVC_CONFIG_DIR", root.join("config"))
        .env(
            "OVVC_SYSTEM_CONFIG",
            root.join("config").join("system.toml"),
        )
        .env("HOME", root.join("home"))
        .env("USERPROFILE", root.join("home"))
        .env("APPDATA", root.join("home").join("AppData").join("Roaming"))
        .env(
            "LOCALAPPDATA",
            root.join("home").join("AppData").join("Local"),
        )
        .env("ProgramData", root.join("programdata"))
        .env_remove("OVVC_DATA_DIR")
        .env_remove("OVVC_SOCKET")
        .env_remove("OVVC_ENDPOINT")
        .env_remove("OVVC_PROFILE");
}

fn cli(root: &Path, data_dir: &Path, endpoint: &Endpoint, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command.args(args);
    command.arg("--data-dir").arg(data_dir);
    command.arg("--endpoint").arg(endpoint.to_string());
    isolate(&mut command, root);
    command
}

#[test]
fn init_attach_and_doctor_work_over_a_named_pipe() {
    let root = tempfile::tempdir().expect("temp dir");
    for dir in [
        "config",
        "data",
        "home",
        "home/AppData/Local",
        "home/AppData/Roaming",
        "programdata",
    ] {
        std::fs::create_dir_all(root.path().join(dir)).expect("create isolated directory");
    }
    let data_dir = root.path().join("data");
    let endpoint = Endpoint::named_pipe(format!("ovvc-cli-smoke-{}", std::process::id()));

    // `init` starts a daemon and waits for it. Use `status` rather than
    // `output`: the spawned daemon inherits stderr, so a captured pipe would
    // stay open until the daemon exits.
    let init = cli(root.path(), &data_dir, &endpoint, &["init"])
        .status()
        .expect("run ovvc init");
    assert!(init.success(), "ovvc init failed: {init}");

    let id = cli(root.path(), &data_dir, &endpoint, &["id"])
        .output()
        .expect("run ovvc id");
    assert!(
        id.status.success(),
        "ovvc id failed: {}",
        String::from_utf8_lossy(&id.stderr)
    );
    let identity = String::from_utf8_lossy(&id.stdout);
    let first = identity.lines().next().unwrap_or_default().trim();
    assert_eq!(first.len(), 64, "identity output: {identity}");
    assert!(
        first.chars().all(|c| c.is_ascii_hexdigit()),
        "identity output: {identity}"
    );

    let doctor = cli(root.path(), &data_dir, &endpoint, &["doctor", "--json"])
        .output()
        .expect("run ovvc doctor");
    assert!(
        doctor.status.success(),
        "ovvc doctor failed: {}",
        String::from_utf8_lossy(&doctor.stderr)
    );
    let report: serde_json::Value =
        serde_json::from_slice(&doctor.stdout).expect("doctor JSON output");
    let check = report["checks"]
        .as_array()
        .expect("doctor checks")
        .iter()
        .find(|check| check["name"] == "socket")
        .expect("a socket check");
    assert_eq!(check["level"], "ok", "{check}");
    let detail = check["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("bound"),
        "the named-pipe check must probe the pipe, not assume it: {detail}"
    );

    // Stop the daemon this test started.
    let runtime = tokio::runtime::Runtime::new().expect("tokio runtime");
    runtime.block_on(async {
        let client = DaemonClient::new(endpoint.clone());
        client
            .wait_connected(Duration::from_secs(5))
            .await
            .expect("attach to the daemon");
        let _ = client.call(Op::ShutdownDaemon).await;
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while data_dir.join("daemon.json").exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
}
