//! `ovvc-cli` bin: the standalone command-line client.
//!
//! The multi-call `ovvc` front door calls [`ovvc_cli::main_entry`] directly, so
//! this wrapper exists for `cargo run -p ovvc-cli` and the integration tests.

fn main() {
    ovvc_cli::main_entry();
}
