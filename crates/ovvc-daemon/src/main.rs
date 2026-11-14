//! `ovvc-daemon`: the local process that owns ovvc state and networking.
//!
//! Start it once per user/data directory. Frontends attach over the Unix socket
//! and never open the store themselves, which keeps redb single-writer and
//! lets a CLI, TUI and GUI run side by side.

mod control_hub;
mod daemon;
mod network_state;
mod notifications;
mod settings;
mod tray;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use ovvc_client::Client;
use ovvc_ipc::server::{bind_socket, peer_uid_allowed, remove_socket};
use ovvc_ipc::{
    DaemonEvent, DaemonInfo, Frame, Hello, IPC_VERSION, Op, Welcome, default_data_dir,
    default_socket_path, read_frame, remove_daemon_info, write_daemon_info, write_frame,
};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::timeout;

use crate::daemon::Daemon;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_QUEUE: usize = 256;
const CONTROL_TICK: Duration = Duration::from_secs(1);
/// How often a guild that should be online but is not gets another try.
const NETWORK_REPAIR_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Debug, Parser)]
#[command(name = "ovvc-daemon", about = "Local ovvc storage and network daemon")]
struct Args {
    /// Directory that holds the identity, store and daemon discovery record.
    #[arg(long, env = "OVVC_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Unix socket to listen on. Defaults to a per-user runtime path derived
    /// from the data directory.
    #[arg(long, env = "OVVC_SOCKET")]
    socket: Option<PathBuf>,

    /// Show a desktop notification when a message mentions or replies to you.
    /// Failures (no DBus, no notification service) are logged, never fatal.
    #[arg(long)]
    notify: bool,

    /// Show a StatusNotifierItem system tray icon. Without a tray host the
    /// daemon logs and keeps running normally.
    #[arg(long)]
    tray: bool,

    /// Bring the peer network up on start. Guilds that were online when the
    /// daemon last stopped are always resumed; this flag additionally connects
    /// guilds with no saved record, on an ephemeral port. Interactive
    /// frontends (the GUI and TUI) pass it when they spawn the daemon, so
    /// opening the app puts you back online without another click.
    #[arg(long)]
    online: bool,
}

#[cfg(unix)]
fn main() -> Result<()> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?
        .block_on(run())
}

#[cfg(not(unix))]
fn main() -> Result<()> {
    anyhow::bail!("the ovvc daemon IPC transport is Unix-only")
}

#[cfg(unix)]
async fn run() -> Result<()> {
    let args = Args::parse();
    let data_dir = match args.data_dir {
        Some(dir) => dir,
        None => default_data_dir().context("could not determine a per-user data directory")?,
    };
    std::fs::create_dir_all(&data_dir).context("creating data directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700));
    }

    let socket = args
        .socket
        .unwrap_or_else(|| default_socket_path(&data_dir));

    // Bind first: if another daemon already owns this socket, it is still
    // holding the redb write lock and opening the store would only produce a
    // second, more confusing failure.
    let listener = bind_socket(&socket).await.with_context(|| {
        format!(
            "binding daemon socket {} (is another ovvc-daemon running?)",
            socket.display()
        )
    })?;

    let client = match Client::open_local(&data_dir) {
        Ok(client) => Arc::new(client),
        Err(error) => {
            remove_socket(&socket);
            return Err(error).context("opening local client");
        }
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = Arc::new(Daemon::new(
        Arc::clone(&client),
        data_dir.clone(),
        socket.clone(),
        shutdown_tx.clone(),
    ));

    let info = DaemonInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        data_dir: data_dir.display().to_string(),
        socket: socket.display().to_string(),
        started_at: daemon.started_at,
    };
    write_daemon_info(&data_dir, &info).context("writing daemon discovery record")?;

    eprintln!(
        "ovvc-daemon {} listening on {} (data: {})",
        env!("CARGO_PKG_VERSION"),
        socket.display(),
        data_dir.display()
    );

    let pump = tokio::spawn(pump_client_events(Arc::clone(&daemon)));
    let ticker = tokio::spawn(expiry_tick(Arc::clone(&daemon), shutdown_rx.clone()));
    let accept = tokio::spawn(accept_loop(
        listener,
        Arc::clone(&daemon),
        shutdown_rx.clone(),
    ));
    // The daemon starts serving first, then rejoins the guilds that were
    // online last time. Running it in a task keeps a slow network start from
    // delaying the socket a frontend is already waiting on.
    let resume = tokio::spawn({
        let daemon = Arc::clone(&daemon);
        async move { daemon.resume_network(args.online).await }
    });

    // Both integrations are opt-in. `start` returns immediately (the tray and
    // the notifier each run as their own task) and logs if this build lacks
    // the feature, so a headless daemon is unaffected.
    let notifier = if args.notify {
        notifications::start(daemon.subscribe(), daemon.settings_handle())
    } else {
        None
    };
    let tray = if args.tray {
        tray::start(
            data_dir.clone(),
            socket.clone(),
            shutdown_tx.clone(),
            Arc::clone(&daemon),
        )
    } else {
        None
    };

    wait_for_shutdown(shutdown_rx).await;

    accept.abort();
    ticker.abort();
    pump.abort();
    resume.abort();
    if let Some(notifier) = notifier {
        notifier.abort();
    }
    if let Some(tray) = tray {
        tray.abort();
    }

    // Give already-queued responses and the shutdown reply a moment to reach
    // the socket before the process tears the runtime down.
    tokio::time::sleep(Duration::from_millis(150)).await;

    for guild in client.list_guilds().unwrap_or_default() {
        client.disconnect(guild.id);
    }
    remove_daemon_info(&data_dir);
    remove_socket(&socket);
    eprintln!("ovvc-daemon stopped");
    Ok(())
}

#[cfg(unix)]
async fn wait_for_shutdown(mut shutdown: watch::Receiver<bool>) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).ok();
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        return;
                    }
                }
                _ = tokio::signal::ctrl_c() => return,
                _ = async {
                    match terminate.as_mut() {
                        Some(terminate) => {
                            terminate.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => return,
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = shutdown.changed().await;
    }
}

async fn pump_client_events(daemon: Arc<Daemon>) {
    let mut events = daemon.client.subscribe();
    loop {
        match events.recv().await {
            Ok(event) => daemon.handle_client_event(event).await,
            Err(broadcast::error::RecvError::Lagged(dropped)) => daemon.emit(DaemonEvent::Error {
                guild_id: None,
                message: format!("dropped {dropped} network events"),
            }),
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// The retry cadence for a guild that should be online but is not. The
/// environment override exists so a test can prove the retry without waiting
/// half a minute; production leaves it unset.
fn repair_interval() -> Duration {
    std::env::var("OVVC_NETWORK_REPAIR_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(NETWORK_REPAIR_INTERVAL)
}

async fn expiry_tick(daemon: Arc<Daemon>, mut shutdown: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(CONTROL_TICK);
    let mut repair = tokio::time::interval(repair_interval());
    repair.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first interval tick is immediate. Hold it back briefly so the
    // startup resume is the only thing starting nodes during boot, then let
    // the first repair run soon after. A saved listen port can still be held
    // for a moment by a daemon that is shutting down, and without this early
    // pass a failed resume would stay dark until the next full interval.
    tokio::time::sleep(repair_interval().min(Duration::from_secs(5))).await;
    loop {
        tokio::select! {
            _ = interval.tick() => daemon.expire_control().await,
            _ = repair.tick() => daemon.repair_network().await,
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow_and_update() {
                    return;
                }
            }
        }
    }
}

#[cfg(unix)]
async fn accept_loop(
    listener: tokio::net::UnixListener,
    daemon: Arc<Daemon>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow_and_update() {
                    return;
                }
            }
            accepted = listener.accept() => {
                let (stream, _address) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        eprintln!("accept failed: {error}");
                        continue;
                    }
                };
                match peer_uid_allowed(&stream) {
                    Ok(true) => {
                        let daemon = Arc::clone(&daemon);
                        tokio::spawn(async move {
                            if let Err(error) = serve_connection(stream, daemon).await {
                                eprintln!("client connection ended: {error}");
                            }
                        });
                    }
                    Ok(false) => {
                        eprintln!("refused a client from another OS user");
                    }
                    Err(error) => eprintln!("could not read peer credentials: {error}"),
                }
            }
        }
    }
}

#[cfg(unix)]
async fn serve_connection(stream: UnixStream, daemon: Arc<Daemon>) -> anyhow::Result<()> {
    let (mut reader, mut writer) = stream.into_split();

    let hello = timeout(HANDSHAKE_TIMEOUT, read_frame(&mut reader))
        .await
        .context("waiting for Hello")??;
    let Frame::Hello(Hello { version, .. }) = hello else {
        anyhow::bail!("first frame was not Hello");
    };
    if version != IPC_VERSION {
        anyhow::bail!("client speaks IPC version {version}, daemon speaks {IPC_VERSION}");
    }

    let welcome = make_welcome(&daemon);
    write_frame(&mut writer, &Frame::Welcome(welcome))
        .await
        .context("sending Welcome")?;

    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Frame>(WRITE_QUEUE);
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = outbound_rx.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                return;
            }
        }
    });

    let mut events = daemon.subscribe();
    let event_tx = outbound_tx.clone();
    let forward_task = tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => {
                    if event_tx.send(Frame::Event(event)).await.is_err() {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });

    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(frame) => frame,
            Err(_) => break,
        };
        match frame {
            Frame::Request { id, op } => {
                let daemon = Arc::clone(&daemon);
                let outbound = outbound_tx.clone();
                tokio::spawn(async move {
                    let shutdown_after = matches!(op, Op::ShutdownDaemon);
                    let result = daemon.dispatch(op).await;
                    let _ = outbound.send(Frame::Response { id, result }).await;
                    if shutdown_after {
                        // Let the response drain before the runtime stops.
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        daemon.request_shutdown();
                    }
                });
            }
            Frame::Ping(nonce) => {
                let _ = outbound_tx.send(Frame::Pong(nonce)).await;
            }
            Frame::Goodbye => break,
            Frame::Hello(_)
            | Frame::Welcome(_)
            | Frame::Response { .. }
            | Frame::Event(_)
            | Frame::Pong(_) => {
                // Not valid client-to-daemon frames after the handshake.
                break;
            }
        }
    }

    // The reader is gone, so nothing else can arrive. Give in-flight requests a
    // brief window to post their replies, then stop the forwarding tasks.
    drop(outbound_tx);
    tokio::time::sleep(Duration::from_millis(50)).await;
    forward_task.abort();
    writer_task.abort();
    Ok(())
}

#[cfg(unix)]
fn make_welcome(daemon: &Daemon) -> Welcome {
    let peer_id = daemon
        .client
        .list_guilds()
        .unwrap_or_default()
        .into_iter()
        .find_map(|guild| daemon.client.peer_id(guild.id))
        .map(|peer| peer.to_string());
    Welcome {
        version: IPC_VERSION,
        daemon_version: env!("CARGO_PKG_VERSION").to_string(),
        author_id: daemon.client.author_id(),
        public_key_hex: daemon.client.identity().public_key_hex(),
        peer_id,
        data_dir: daemon.data_dir.display().to_string(),
        socket: daemon.socket.display().to_string(),
    }
}
