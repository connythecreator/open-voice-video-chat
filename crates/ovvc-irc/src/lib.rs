//! An opt-in IRCv3 gateway in front of an attached [`ovvc_remote::RemoteClient`].
//!
//! The gateway is a frontend, not a transport. It does not own identity, does
//! not open the store, and never writes a new event kind: every accepted IRC
//! line becomes an ordinary ovvc event signed by the daemon's author, and every
//! line it emits is derived from events that are already in the log.
//!
//! ```text
//! IRC client  <-- TCP -->  ovvc-irc  <-- IPC -->  ovvc-daemon <--> store/peers
//! ```
//!
//! The three useful layers are exposed separately so they can be exercised on
//! their own:
//!
//! * [`codec`] parses and serialises one IRC line, including IRCv3 tags.
//! * [`gateway`] resolves the configured guilds and channels into the exposed
//!   IRC surface and holds the token file.
//! * [`session`] is the per-connection state machine and the only place that
//!   turns IRC commands into `RemoteClient` calls.

pub mod codec;
pub mod config;
pub mod gateway;
pub mod rate;
pub mod run;
pub mod server;
pub mod session;

pub use codec::{Message, ParseError};
pub use config::Config;
pub use gateway::Gateway;
pub use server::serve;
