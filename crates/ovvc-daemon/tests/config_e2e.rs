//! Proves that the daemon takes its data directory and socket from a config
//! file passed with `--config`, using a real process and the real IPC client.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test config_e2e -- --test-threads=1
//! ```

#![cfg(unix)]
// The serial guard deliberately spans the whole (async) test so one daemon
// scenario runs at a time; the test runtime is single-threaded, so the guard
// cannot block the executor it is running on.
#![allow(clippy::await_holding_lock)]

use std::process::Command;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use ovvc_ipc::{DaemonClient, Op, Reply};

const STARTUP: Duration = Duration::from_secs(15);
const SHUTDOWN: Duration = Duration::from_secs(10);
/// A startup that is going to fail must do so promptly; a hang is a failure.
const FAILURE_BUDGET: Duration = Duration::from_secs(10);

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

impl DaemonProcess {
    fn start() -> Self {
        // The explicit file lives outside the auto-discovered config directory,
        // and no user config file exists, so only `--config` can supply these
        // paths.
        DaemonProcess::start_with_config(
            |data_dir, socket| {
                format!(
                    "data_dir = {:?}\nsocket = {:?}\n",
                    data_dir.display().to_string(),
                    socket.display().to_string()
                )
            },
            &[],
            false,
        )
    }
}

#[tokio::test]
async fn daemon_reads_data_dir_and_socket_from_config() {
    let _guard = serial();
    let mut daemon = DaemonProcess::start();
    assert!(
        daemon.wait_for_socket(STARTUP).await,
        "daemon did not bind the configured socket {}",
        daemon.socket.display()
    );

    let client = DaemonClient::new(&daemon.socket);
    client
        .wait_connected(STARTUP)
        .await
        .expect("daemon handshake");

    let status = match client.call(Op::Status).await {
        Ok(Reply::Status(status)) => status,
        Ok(other) => panic!("unexpected reply: {other:?}"),
        Err(error) => panic!("daemon returned an error: {error:?}"),
    };
    assert_eq!(status.data_dir, daemon.data_dir.display().to_string());
    assert_eq!(status.socket, daemon.socket.display().to_string());

    match client.call(Op::ShutdownDaemon).await {
        Ok(Reply::Unit) => {}
        other => panic!("unexpected shutdown reply: {other:?}"),
    }
    assert!(
        daemon.wait_exit(SHUTDOWN).await.is_some(),
        "daemon did not stop after ShutdownDaemon"
    );
}

impl DaemonProcess {
    /// Start a daemon from a literally supplied config file. The file is
    /// written into the isolated root, so a malformed one fails exactly the
    /// way a user's broken file would.
    fn start_with_text(text: &str) -> Self {
        DaemonProcess::start_with_config(|_, _| text.to_string(), &[], false)
    }

    /// Start from a config text and extra command-line flags.
    fn start_with_text_and_args(text: &str, args: &[&str]) -> Self {
        DaemonProcess::start_with_config(|_, _| text.to_string(), args, false)
    }
}

/// Assert that a daemon refused to start, naming the problem and without a
/// panic. A daemon that starts and keeps running fails the test instead of
/// hanging the suite.
fn expect_startup_refusal(mut daemon: DaemonProcess, needles: &[&str]) {
    let status = daemon
        .wait_exit_blocking(FAILURE_BUDGET)
        .unwrap_or_else(|| panic!("the daemon kept running instead of refusing to start"));
    let stderr = daemon.stderr();
    assert!(
        !status.success(),
        "the daemon exited successfully despite an invalid setup: {stderr}"
    );
    for needle in needles {
        assert!(
            stderr.contains(needle),
            "the refusal did not mention {needle:?}:\n{stderr}"
        );
    }
    assert!(
        !stderr.contains("panicked at"),
        "the daemon panicked instead of reporting the configuration problem:\n{stderr}"
    );
}

#[test]
fn a_misspelt_key_is_refused_with_the_file_named() {
    let _guard = serial();
    expect_startup_refusal(
        DaemonProcess::start_with_text("[daemon]\ntrayy = true\n"),
        &["unknown field", "loading configuration"],
    );
}

#[test]
fn an_unsupported_config_version_is_refused() {
    let _guard = serial();
    expect_startup_refusal(
        DaemonProcess::start_with_text("version = 99\n"),
        &["version: 99 is newer than the supported version 2"],
    );
}

#[test]
fn malformed_toml_names_the_file_and_line() {
    let _guard = serial();
    expect_startup_refusal(
        DaemonProcess::start_with_text("[daemon\n"),
        &["could not parse", "daemon.toml"],
    );
}

#[test]
fn a_relative_data_dir_is_refused() {
    let _guard = serial();
    expect_startup_refusal(
        DaemonProcess::start_with_text("data_dir = \"relative/data\"\n"),
        &["data_dir", "absolute"],
    );
}

#[test]
fn an_unsupported_audio_frame_size_is_refused_before_binding() {
    let _guard = serial();
    expect_startup_refusal(
        DaemonProcess::start_with_text("[audio]\nframe_ms = 7\n"),
        &["audio.frame_ms", "not one of"],
    );
}

#[test]
fn a_data_dir_that_is_a_file_is_refused() {
    let _guard = serial();
    expect_startup_refusal(
        DaemonProcess::start_with_config(
            |data, _| {
                let file = data.parent().expect("temp root").join("not-a-directory");
                std::fs::write(&file, b"occupied").expect("write the blocker file");
                format!("data_dir = {:?}\n", file.display().to_string())
            },
            &[],
            false,
        ),
        &["creating data directory"],
    );
}

#[test]
fn an_invalid_endpoint_flag_is_refused_with_the_value_named() {
    let _guard = serial();
    expect_startup_refusal(
        DaemonProcess::start_with_text_and_args("", &["--endpoint", "unix:"]),
        &["parsing --endpoint", "needs a path"],
    );
    expect_startup_refusal(
        DaemonProcess::start_with_text_and_args("", &["--endpoint", "pipe:"]),
        &["parsing --endpoint", "needs a name"],
    );
}

#[test]
fn a_missing_config_file_is_refused_rather_than_ignored() {
    let _guard = serial();
    let root = support::root();
    let socket = root.run.join("daemon.sock");
    let missing = root.temp.path().join("does-not-exist.toml");
    let mut command = Command::new(support::BIN);
    command
        .arg("--config")
        .arg(&missing)
        .arg("--data-dir")
        .arg(&root.data)
        .arg("--socket")
        .arg(&socket);
    support::isolate(&mut command, root.temp.path());
    let child = support::spawn_captured(&mut command);
    let daemon = DaemonProcess::new(child, root.temp, socket, root.data);
    expect_startup_refusal(daemon, &["could not read", "does-not-exist.toml"]);
}
