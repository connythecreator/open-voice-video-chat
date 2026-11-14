use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::net::UnixStream;
use tokio::net::unix::OwnedReadHalf;
use tokio::sync::{broadcast, mpsc, oneshot, watch};

use crate::codec::{FrameError, read_frame, write_frame};
use crate::types::{
    CLIENT_NAME, ConnectionState, DaemonEvent, EVENT_CHANNEL_CAPACITY, Frame, Hello, IPC_VERSION,
    IpcError, Op, Reply,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const RECONNECT_MIN: Duration = Duration::from_millis(200);
const RECONNECT_MAX: Duration = Duration::from_secs(5);
const MAX_PENDING_REQUESTS: usize = 256;

enum Command {
    Call {
        op: Op,
        reply: oneshot::Sender<std::result::Result<Reply, IpcError>>,
    },
    Shutdown,
}

enum Inbound {
    Response {
        id: u64,
        result: std::result::Result<Reply, IpcError>,
    },
    Event(DaemonEvent),
    Ping(u64),
    Closed(String),
}

enum SessionEnd {
    Shutdown,
    Disconnected { reason: String, was_connected: bool },
}

/// A reconnecting client for the local daemon.
///
/// Dropping the handle stops the supervisor. Requests made while the daemon is
/// unreachable fail immediately with [`IpcError::not_connected`] rather than
/// hanging, which lets a frontend show "daemon offline" without a timeout.
pub struct DaemonClient {
    socket: PathBuf,
    commands: mpsc::UnboundedSender<Command>,
    events: broadcast::Sender<DaemonEvent>,
    state: watch::Receiver<ConnectionState>,
}

impl DaemonClient {
    /// Start a client for `socket` and connect in the background.
    pub fn new(socket: impl AsRef<Path>) -> Self {
        let socket = socket.as_ref().to_path_buf();
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        let (state_tx, state_rx) = watch::channel(ConnectionState::default());
        let supervisor_socket = socket.clone();
        tokio::spawn(supervisor(
            supervisor_socket,
            command_rx,
            events.clone(),
            state_tx,
        ));
        Self {
            socket,
            commands,
            events,
            state: state_rx,
        }
    }

    /// The socket this client was created for.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events.subscribe()
    }

    pub fn state(&self) -> ConnectionState {
        self.state.borrow().clone()
    }

    pub fn is_connected(&self) -> bool {
        self.state.borrow().connected
    }

    /// Wait until the first handshake completes.
    pub async fn wait_connected(&self, timeout: Duration) -> Result<ConnectionState, IpcError> {
        if self.state.borrow().connected {
            return Ok(self.state());
        }
        let mut state = self.state.clone();
        let wait = async {
            loop {
                if state.borrow().connected {
                    return;
                }
                if state.changed().await.is_err() {
                    return;
                }
            }
        };
        match tokio::time::timeout(timeout, wait).await {
            Ok(()) if self.state.borrow().connected => Ok(self.state()),
            Ok(()) => Err(IpcError::not_connected("daemon client stopped")),
            Err(_) => Err(IpcError::timeout(format!(
                "daemon did not become reachable within {timeout:?}"
            ))),
        }
    }

    /// Send one request and await its reply.
    pub async fn call(&self, op: Op) -> Result<Reply, IpcError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(Command::Call {
                op,
                reply: reply_tx,
            })
            .map_err(|_| IpcError::not_connected("daemon client stopped"))?;
        reply_rx
            .await
            .map_err(|_| IpcError::not_connected("daemon client stopped"))?
    }

    pub async fn call_timeout(&self, op: Op, timeout: Duration) -> Result<Reply, IpcError> {
        match tokio::time::timeout(timeout, self.call(op)).await {
            Ok(result) => result,
            Err(_) => Err(IpcError::timeout(format!(
                "daemon request timed out after {timeout:?}"
            ))),
        }
    }

    pub fn shutdown(&self) {
        let _ = self.commands.send(Command::Shutdown);
    }
}

impl Drop for DaemonClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

async fn supervisor(
    socket: PathBuf,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: broadcast::Sender<DaemonEvent>,
    state_tx: watch::Sender<ConnectionState>,
) {
    let mut backoff = RECONNECT_MIN;
    let mut attempts = 0u32;
    loop {
        // While there is no connection, answer queued calls instead of leaving
        // the caller waiting for a reply that can never arrive.
        loop {
            match commands.try_recv() {
                Ok(Command::Call { reply, .. }) => {
                    let _ = reply.send(Err(IpcError::not_connected(
                        "daemon is not reachable; is `ovvc-daemon` running?",
                    )));
                }
                Ok(Command::Shutdown) => return,
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => return,
            }
        }

        match connect_once(&socket, &mut commands, &events, &state_tx, attempts).await {
            SessionEnd::Shutdown => return,
            SessionEnd::Disconnected {
                reason,
                was_connected,
            } => {
                if was_connected {
                    attempts = 0;
                    backoff = RECONNECT_MIN;
                } else {
                    attempts = attempts.saturating_add(1);
                }
                let _ = state_tx.send(ConnectionState {
                    connected: false,
                    daemon: None,
                    last_error: Some(reason.clone()),
                    reconnect_attempts: attempts,
                });
                let _ = events.send(DaemonEvent::Disconnected { reason });
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    }
}

fn is_unexpected_eof(error: &FrameError) -> bool {
    matches!(
        error,
        FrameError::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof
    )
}

async fn connect_once(
    socket: &Path,
    commands: &mut mpsc::UnboundedReceiver<Command>,
    events: &broadcast::Sender<DaemonEvent>,
    state_tx: &watch::Sender<ConnectionState>,
    attempts: u32,
) -> SessionEnd {
    let stream = match UnixStream::connect(socket).await {
        Ok(stream) => stream,
        Err(error) => {
            return SessionEnd::Disconnected {
                reason: error.to_string(),
                was_connected: false,
            };
        }
    };
    let (mut reader, mut writer) = stream.into_split();

    if let Err(error) = write_frame(&mut writer, &Frame::Hello(Hello::new(CLIENT_NAME))).await {
        return SessionEnd::Disconnected {
            reason: error.to_string(),
            was_connected: false,
        };
    }
    let welcome = match tokio::time::timeout(HANDSHAKE_TIMEOUT, read_frame(&mut reader)).await {
        Ok(Ok(Frame::Welcome(welcome))) => welcome,
        Ok(Ok(_)) => {
            return SessionEnd::Disconnected {
                reason: "daemon sent an unexpected handshake frame".to_string(),
                was_connected: false,
            };
        }
        Ok(Err(error)) => {
            // A daemon with a different IPC version closes the connection
            // instead of completing the handshake, which surfaces here as an
            // unexpected EOF. Say what that usually means instead of leaving
            // the user with "early eof".
            let reason = if is_unexpected_eof(&error) {
                format!(
                    "{} at {}; the daemon closed the handshake, likely an older build. Restart ovvc-daemon from the same build.",
                    error,
                    socket.display()
                )
            } else {
                error.to_string()
            };
            return SessionEnd::Disconnected {
                reason,
                was_connected: false,
            };
        }
        Err(_) => {
            return SessionEnd::Disconnected {
                reason: "daemon handshake timed out".to_string(),
                was_connected: false,
            };
        }
    };
    if welcome.version != IPC_VERSION {
        return SessionEnd::Disconnected {
            reason: format!(
                "daemon speaks IPC version {}, this client speaks {IPC_VERSION}",
                welcome.version
            ),
            was_connected: false,
        };
    }

    let _ = state_tx.send(ConnectionState {
        connected: true,
        daemon: Some(welcome.clone()),
        last_error: None,
        reconnect_attempts: attempts,
    });
    let _ = events.send(DaemonEvent::Connected {
        daemon_version: welcome.daemon_version.clone(),
        author_id: welcome.author_id,
    });

    let (inbound_tx, mut inbound_rx) = mpsc::channel(256);
    tokio::spawn(reader_loop(reader, inbound_tx));

    let mut pending: HashMap<u64, oneshot::Sender<std::result::Result<Reply, IpcError>>> =
        HashMap::new();
    let mut next_id = 1u64;

    loop {
        tokio::select! {
            command = commands.recv() => {
                match command {
                    None => return SessionEnd::Shutdown,
                    Some(Command::Shutdown) => {
                        let _ = write_frame(&mut writer, &Frame::Goodbye).await;
                        return SessionEnd::Shutdown;
                    }
                    Some(Command::Call { op, reply }) => {
                        if pending.len() >= MAX_PENDING_REQUESTS {
                            let _ = reply.send(Err(IpcError::internal(
                                "too many in-flight daemon requests",
                            )));
                            continue;
                        }
                        let id = next_id;
                        next_id = next_id.wrapping_add(1);
                        if let Err(error) = write_frame(&mut writer, &Frame::Request { id, op }).await {
                            let _ = reply.send(Err(IpcError::not_connected(error.to_string())));
                            fail_pending(&mut pending, "connection lost");
                            return SessionEnd::Disconnected {
                                reason: error.to_string(),
                                was_connected: true,
                            };
                        }
                        pending.insert(id, reply);
                    }
                }
            }
            inbound = inbound_rx.recv() => {
                match inbound {
                    None => {
                        fail_pending(&mut pending, "connection lost");
                        return SessionEnd::Disconnected {
                            reason: "daemon closed the connection".to_string(),
                            was_connected: true,
                        };
                    }
                    Some(Inbound::Response { id, result }) => {
                        if let Some(reply) = pending.remove(&id) {
                            let _ = reply.send(result);
                        }
                    }
                    Some(Inbound::Event(event)) => {
                        let _ = events.send(event);
                    }
                    Some(Inbound::Ping(nonce)) => {
                        if let Err(error) = write_frame(&mut writer, &Frame::Pong(nonce)).await {
                            fail_pending(&mut pending, "connection lost");
                            return SessionEnd::Disconnected {
                                reason: error.to_string(),
                                was_connected: true,
                            };
                        }
                    }
                    Some(Inbound::Closed(reason)) => {
                        fail_pending(&mut pending, &reason);
                        return SessionEnd::Disconnected {
                            reason,
                            was_connected: true,
                        };
                    }
                }
            }
        }
    }
}

fn fail_pending(
    pending: &mut HashMap<u64, oneshot::Sender<std::result::Result<Reply, IpcError>>>,
    reason: &str,
) {
    for (_, reply) in pending.drain() {
        let _ = reply.send(Err(IpcError::not_connected(reason.to_string())));
    }
}

async fn reader_loop(mut reader: OwnedReadHalf, inbound: mpsc::Sender<Inbound>) {
    loop {
        match read_frame(&mut reader).await {
            Ok(Frame::Response { id, result }) => {
                if inbound
                    .send(Inbound::Response { id, result })
                    .await
                    .is_err()
                {
                    return;
                }
            }
            Ok(Frame::Event(event)) => {
                if inbound.send(Inbound::Event(event)).await.is_err() {
                    return;
                }
            }
            Ok(Frame::Ping(nonce)) => {
                if inbound.send(Inbound::Ping(nonce)).await.is_err() {
                    return;
                }
            }
            Ok(Frame::Pong(_)) => {}
            Ok(Frame::Goodbye) => {
                let _ = inbound
                    .send(Inbound::Closed("daemon closed the connection".to_string()))
                    .await;
                return;
            }
            Ok(_) => {
                // Requests/welcome are not valid server-to-client frames.
                let _ = inbound
                    .send(Inbound::Closed(
                        "daemon sent an unexpected frame".to_string(),
                    ))
                    .await;
                return;
            }
            Err(error) => {
                let _ = inbound.send(Inbound::Closed(error.to_string())).await;
                return;
            }
        }
    }
}
