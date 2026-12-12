//! `ovvc-gui` bin: the standalone desktop client.
//!
//! The multi-call `ovvc` front door calls [`ovvc_gui::desktop::run`] directly,
//! so this wrapper exists for `cargo run -p ovvc-gui`.

#[cfg(feature = "desktop")]
fn main() -> anyhow::Result<()> {
    ovvc_gui::desktop::run()
}

#[cfg(not(feature = "desktop"))]
fn main() {
    eprintln!("ovvc-gui was built without the `desktop` feature");
}
