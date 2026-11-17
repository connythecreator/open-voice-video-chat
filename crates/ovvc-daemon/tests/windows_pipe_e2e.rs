#![cfg(windows)]
//! The Windows process path: a real `ovvc-daemon.exe` binds a named pipe, a
//! real `DaemonClient` attaches over it, and the discovery record names the
//! same pipe.
//!
//! This is the Windows counterpart to `e2e.rs`. It is deliberately small: it
//! proves the transport and handshake on a Windows binary, not the whole
//! frontend surface. Run it under Wine with:
//!
//! ```text
//! CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUNNER=wine \
//!   cargo xwin test -p ovvc-daemon --target x86_64-pc-windows-msvc \
//!   --test windows_pipe_e2e -- --test-threads=1
//! ```

use std::process::Command;
use std::time::Duration;

use ovvc_ipc::{DaemonClient, Endpoint, Op, Reply, default_pipe_name, read_daemon_info};

#[path = "support/mod.rs"]
mod support;

use support::{BIN, DaemonProcess, isolate, root, spawn_captured};

#[tokio::test]
async fn daemon_serves_a_status_request_over_a_named_pipe() {
    let root = root();
    // The same fixed SID shape the harness uses, so the pipe name is stable.
    let endpoint = Endpoint::named_pipe(default_pipe_name(&root.run, "S-1-5-21-0-0-0-1001"));

    let mut command = Command::new(BIN);
    command
        .arg("--data-dir")
        .arg(&root.data)
        .arg("--endpoint")
        .arg(endpoint.to_string());
    isolate(&mut command, root.temp.path());
    let child = spawn_captured(&mut command);
    let mut daemon =
        DaemonProcess::new_with_endpoint(child, root.temp, endpoint.clone(), root.data);

    assert!(
        daemon.wait_for_socket(Duration::from_secs(20)).await,
        "daemon did not bind {endpoint}: {}",
        daemon.stderr()
    );

    let client = DaemonClient::new(endpoint.clone());
    client
        .wait_connected(Duration::from_secs(10))
        .await
        .expect("handshake over the named pipe");

    let status = match client.call(Op::Status).await.expect("status request") {
        Reply::Status(status) => status,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert!(
        status.socket.starts_with(r"pipe:\\.\pipe\"),
        "the status record must name the named pipe: {}",
        status.socket
    );

    let record = read_daemon_info(daemon.data_dir())
        .expect("reading the discovery record")
        .expect("the daemon writes a discovery record");
    assert_eq!(
        record.endpoint, endpoint,
        "the discovery record must carry the typed endpoint"
    );

    client.shutdown();
    daemon.kill();
}
