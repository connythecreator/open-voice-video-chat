//! `ovvc-tui` bin: the standalone terminal client.
//!
//! The multi-call `ovvc` front door calls [`ovvc_tui::run`] directly, so this
//! wrapper exists for `cargo run -p ovvc-tui` and the integration tests.

fn main() -> anyhow::Result<()> {
    ovvc_tui::run()
}
