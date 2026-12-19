//! `ovvc-daemon` bin: the standalone daemon.
//!
//! The multi-call `ovvc` front door calls [`ovvc_daemon::run`] directly, so this
//! wrapper exists for `cargo run -p ovvc-daemon`, the systemd unit and the
//! integration tests.

fn main() -> anyhow::Result<()> {
    ovvc_daemon::run()
}
