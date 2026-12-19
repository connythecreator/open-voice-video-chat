//! `ovvc-irc` bin: the standalone IRC gateway.
//!
//! The multi-call `ovvc` front door calls [`ovvc_irc::run::run`] directly, so
//! this wrapper exists for `cargo run -p ovvc-irc`.

fn main() -> anyhow::Result<()> {
    ovvc_irc::run::run()
}
