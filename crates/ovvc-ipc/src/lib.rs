//! Local daemon/client protocol.
//!
//! One daemon per user/data directory owns the redb store, the identity and
//! every libp2p node. Frontends (CLI, TUI, GUI, web shell) attach over a local
//! transport: a Unix domain socket on Unix and a per-user named pipe on
//! Windows. The daemon checks that the peer belongs to the same OS user, so
//! another user on the same host cannot attach, and it is the only process
//! that opens the store.
//!
//! Frames are length-prefixed postcard with an explicit protocol version. The
//! transport is a local trust boundary, but every frame is still parsed with a
//! maximum size and the handshake refuses a version it does not understand.

pub mod client;
pub mod codec;
pub mod paths;
#[cfg(unix)]
pub mod server;
pub mod transport;
pub mod types;

pub use client::DaemonClient;
pub use codec::{
    FrameError, encode_frame, encode_frame_limited, read_frame, read_frame_limited, write_frame,
    write_frame_limited,
};
#[cfg(unix)]
pub use paths::default_socket_path;
pub use paths::{
    DAEMON_INFO_FILE, DAEMON_LOG_FILE, DAEMON_LOG_PREVIOUS, DaemonInfo, daemon_log_path,
    default_data_dir, default_endpoint, read_daemon_info, remove_daemon_info, require_supported,
    resolve_endpoint, write_daemon_info,
};
pub use transport::{
    Endpoint, Listener, PeerIdentity, Stream, connect, default_pipe_name, endpoint_ready,
    pipe_sddl, remove_endpoint,
};
pub use types::*;
