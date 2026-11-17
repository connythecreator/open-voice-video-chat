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

use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use ovvc_ipc::{DaemonClient, Op, Reply};

const STARTUP: Duration = Duration::from_secs(15);
const SHUTDOWN: Duration = Duration::from_secs(10);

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
