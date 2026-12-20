//! `ovvc-daemon`: the local process that owns ovvc state and networking.
//!
//! Start it once per user/data directory. Frontends attach over a local
//! transport (a Unix socket or a Windows named pipe) and never open the store
//! themselves, which keeps redb single-writer and lets a CLI, TUI and GUI run
//! side by side.

mod audio_devices;
mod capacity;
mod control_hub;
mod daemon;
mod daemon_log;
mod fsutil;
mod network_state;
mod notifications;
mod plugins;
mod settings;
mod tray;
#[cfg(all(feature = "tray", unix))]
mod tray_icons;
mod udp_call;
mod video;
mod video_options;
mod voice_input;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;
use ovvc_client::Client;
use ovvc_config::{ConfigPaths, LoadedConfig, Overrides, load};
use ovvc_ipc::{
    CAP_SOCIAL, CAP_VIDEO, CAP_VOICE, CAP_VOICE_AUDIO, CLIENT_CAPABILITIES, DaemonEvent,
    DaemonInfo, Endpoint, Frame, IPC_PROTOCOL, Listener, MAX_HANDSHAKE_BYTES, Op, Stream, Welcome,
    capabilities_ok, default_data_dir, default_endpoint, protocol_major, read_frame,
    read_frame_limited, remove_daemon_info, remove_endpoint, require_supported,
    unknown_capabilities, write_daemon_info, write_frame, write_frame_limited,
};
use tokio::io::AsyncWrite;
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use tokio::time::timeout;

use crate::daemon::Daemon;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_QUEUE: usize = 256;
/// Most requests one connection may have in flight.
///
/// A local client is trusted enough to talk to the daemon, but it must not be
/// able to turn one socket into unbounded tasks and mutex waiters.
const REQUEST_CONCURRENCY: usize = 8;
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
    /// from the data directory. Use `--endpoint` on Windows.
    #[arg(long, env = "OVVC_SOCKET")]
    socket: Option<PathBuf>,

    /// Transport endpoint: `unix:/path` or `pipe:\\.\pipe\name`. Overrides
    /// `--socket`. Defaults to the per-user endpoint derived from the data
    /// directory (a runtime socket on Unix, a per-user named pipe on Windows).
    #[arg(long, env = "OVVC_ENDPOINT")]
    endpoint: Option<String>,

    /// Read configuration from this file instead of the user config file.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Apply this named profile from <config-dir>/profiles.
    #[arg(long, env = "OVVC_PROFILE", value_name = "NAME")]
    profile: Option<String>,

    /// Show a desktop notification when a message mentions or replies to you.
    /// Failures (no DBus, no notification service) are logged, never fatal.
    #[arg(long)]
    notify: bool,

    /// Show a StatusNotifierItem system tray icon. On by default through
    /// `daemon.tray = true`; this flag still forces it on for a run whose
    /// configuration turned it off. Without a tray host the daemon logs that
    /// the tray is unavailable and keeps running normally.
    #[arg(long)]
    tray: bool,

    /// Bring the peer network up on start. Guilds that were online when the
    /// daemon last stopped are always resumed; this flag additionally connects
    /// guilds with no saved record, on an ephemeral port. Interactive
    /// frontends (the GUI and TUI) pass it when they spawn the daemon, so
    /// opening the app puts you back online without another click.
    #[arg(long)]
    online: bool,

    /// How often a guild that should be online but is not is retried, in
    /// seconds. A test that holds a port uses a short interval; production
    /// leaves the default.
    #[arg(long, value_name = "SECS", default_value_t = NETWORK_REPAIR_INTERVAL.as_secs())]
    network_repair_secs: u64,

    /// Synthetic tone, in hertz, for the null audio backend. This is a
    /// diagnostic and test fixture, not a call setting; without it the null
    /// device is silent.
    #[arg(long, value_name = "HZ")]
    audio_test_tone_hz: Option<f32>,

    /// Binary the tray's "Open ovvc GUI" entry runs. Defaults to a sibling of
    /// this executable, then `ovvc-gui` on `PATH`.
    #[arg(long, value_name = "FILE")]
    gui_binary: Option<PathBuf>,
}

/// Whether this daemon should start the tray task.
///
/// The CLI flag can only force the tray on. The configuration decides the
/// default, and `daemon.tray = false` is the opt-out. Keeping this in one
/// small function makes the rule in the config comment executable and lets a
/// unit test prove that a daemon spawned without `--tray` still starts it.
fn tray_requested(flag: bool, configured: bool) -> bool {
    flag || configured
}

/// Load the layered configuration, naming the file in a failure.
fn load_config(args: &Args) -> Result<LoadedConfig> {
    let paths = ConfigPaths::discover().context("locating configuration")?;
    let origin = args.config.clone().unwrap_or_else(|| paths.user.clone());
    let overrides = Overrides {
        config: args.config.clone(),
        profile: args.profile.clone(),
        data_dir: args.data_dir.clone(),
        socket: args.socket.clone(),
        endpoint: args.endpoint.clone(),
        theme: None,
    };
    load(&paths, overrides)
        .with_context(|| format!("loading configuration from {}", origin.display()))
}

/// Run the daemon with the process arguments.
pub fn run() -> Result<()> {
    run_from(std::env::args_os())
}

/// Name this process the way a task manager or resource pane should list it.
///
/// `/proc/<pid>/comm` is what those panes read. The executable name stays
/// `ovvc-daemon`, so a debug run is distinguishable from the window without
/// looking like a generic build artifact.
#[cfg(target_os = "linux")]
fn set_process_name(name: &str) {
    use std::ffi::CString;
    let Ok(name) = CString::new(name) else {
        return;
    };
    // Safety: `prctl(PR_SET_NAME, ...)` reads a NUL-terminated string and
    // copies it into the kernel task name; it has no other precondition.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, name.as_ptr() as libc::c_ulong, 0, 0, 0);
    }
}

#[cfg(not(target_os = "linux"))]
fn set_process_name(_name: &str) {}

/// Run the daemon with explicit arguments; the first item is `argv[0]`.
pub fn run_from<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    set_process_name("ovvc-daemon");
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?
        .block_on(run_async(args))
}

async fn run_async<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args = Args::parse_from(args);
    // Load before choosing the data directory and endpoint: an explicit
    // --config can point both of them somewhere else, and a broken file must
    // stop the daemon rather than silently falling back to defaults.
    let loaded = load_config(&args)?;

    // Refuse a configured backend this binary cannot open before binding the
    // socket. Otherwise the daemon starts, accepts a call and leaves the
    // joiner with no audio service, with the reason only on the event stream.
    let configured_backend =
        ovvc_audio::BackendKind::parse(&loaded.config.audio.backend).unwrap_or_default();
    ovvc_audio::validate_backend(configured_backend).map_err(|error| {
        anyhow::anyhow!(
            "configuration selects audio.backend = {:?}, but {error}",
            loaded.config.audio.backend
        )
    })?;

    // CLI/env (the clap bindings above) > configuration > built-in default.
    let data_dir = match args.data_dir.clone() {
        Some(dir) => dir,
        None => match loaded.config.data_dir.clone() {
            Some(dir) => dir,
            None => default_data_dir().context("could not determine a per-user data directory")?,
        },
    };
    std::fs::create_dir_all(&data_dir).context("creating data directory")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700));
    }

    let endpoint = match args.endpoint.as_deref() {
        Some(raw) => raw
            .parse::<Endpoint>()
            .with_context(|| format!("parsing --endpoint {raw:?}"))?,
        None => {
            let configured = match loaded.config.endpoint.as_deref() {
                Some(raw) => Some(
                    raw.parse::<Endpoint>()
                        .with_context(|| format!("parsing the configured endpoint {raw:?}"))?,
                ),
                None => None,
            };
            match configured
                .or_else(|| args.socket.clone().map(Endpoint::Unix))
                .or_else(|| loaded.config.socket.clone().map(Endpoint::Unix))
            {
                Some(endpoint) => endpoint,
                None => default_endpoint(&data_dir),
            }
        }
    };

    // Notifications are opt-in. The tray is on by default through the
    // configuration, which is the path a daemon spawned by the GUI or TUI
    // takes: neither frontend passes `--tray`, so the default has to start it.
    let notify = args.notify || loaded.config.daemon.notify;
    let tray_enabled = tray_requested(args.tray, loaded.config.daemon.tray);
    let online = args.online || loaded.config.daemon.online;

    // Refuse a transport this build cannot open before trying to bind it.
    require_supported(&endpoint).context("checking the daemon endpoint")?;

    // Bind first: if another daemon already owns this endpoint, it is still
    // holding the redb write lock and opening the store would only produce a
    // second, more confusing failure.
    let listener = Listener::bind(&endpoint).await.with_context(|| {
        format!("binding daemon endpoint {endpoint} (is another ovvc-daemon running?)")
    })?;

    for warning in loaded.config.low_bandwidth_warnings() {
        eprintln!("ovvc-daemon: warning: {warning}");
    }
    let client = match Client::open_local_with_event_signatures(
        &data_dir,
        loaded.config.low_bandwidth.signatures,
    ) {
        Ok(client) => Arc::new(client),
        Err(error) => {
            remove_endpoint(&endpoint);
            return Err(error).context("opening local client");
        }
    };

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let daemon = Arc::new(Daemon::new(
        Arc::clone(&client),
        Arc::new(loaded.config.clone()),
        data_dir.clone(),
        endpoint.clone(),
        shutdown_tx.clone(),
        args.audio_test_tone_hz,
    ));

    let info = DaemonInfo {
        version: env!("CARGO_PKG_VERSION").to_string(),
        pid: std::process::id(),
        data_dir: data_dir.display().to_string(),
        endpoint: endpoint.clone(),
        socket: endpoint.socket_label(),
        started_at: daemon.started_at,
    };
    write_daemon_info(&data_dir, &info).context("writing daemon discovery record")?;

    eprintln!(
        "ovvc-daemon {} listening on {} (data: {})",
        env!("CARGO_PKG_VERSION"),
        endpoint,
        data_dir.display()
    );
    let present: Vec<String> = loaded
        .sources
        .iter()
        .filter(|source| source.present)
        .map(|source| source.path.display().to_string())
        .collect();
    let sources = if present.is_empty() {
        "built-in defaults".to_string()
    } else {
        present.join(", ")
    };
    eprintln!("profile: {} (config: {sources})", loaded.config.profile);

    let pump = tokio::spawn(pump_client_events(Arc::clone(&daemon)));
    let audio = tokio::spawn(audio_pump(Arc::clone(&daemon)));
    let rtc = tokio::spawn(rtc_pump(Arc::clone(&daemon)));
    let video = tokio::spawn(video_pump(Arc::clone(&daemon)));
    let udp = tokio::spawn(udp_pump(Arc::clone(&daemon)));
    let media = tokio::spawn(media_tick(Arc::clone(&daemon), shutdown_rx.clone()));
    let quality = tokio::spawn(quality_tick(Arc::clone(&daemon), shutdown_rx.clone()));
    let heartbeat = tokio::spawn(heartbeat_tick(Arc::clone(&daemon), shutdown_rx.clone()));
    let ticker = tokio::spawn(expiry_tick(
        Arc::clone(&daemon),
        repair_interval(args.network_repair_secs),
        shutdown_rx.clone(),
    ));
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
        async move { daemon.resume_network(online).await }
    });

    // Notifications are opt-in, the tray is on unless the configuration turns
    // it off. `start` returns immediately (each integration runs as its own
    // task) and logs if this build lacks the feature or has no tray host, so a
    // headless daemon is unaffected.
    let notifier = if notify {
        notifications::start(daemon.subscribe(), daemon.settings_handle())
    } else {
        None
    };
    let tray = if tray_enabled {
        tray::start(
            data_dir.clone(),
            endpoint.clone(),
            shutdown_tx.clone(),
            Arc::clone(&daemon),
            args.gui_binary.clone(),
        )
    } else {
        None
    };

    wait_for_shutdown(shutdown_rx).await;

    accept.abort();
    ticker.abort();
    heartbeat.abort();
    media.abort();
    quality.abort();
    pump.abort();
    audio.abort();
    rtc.abort();
    video.abort();
    udp.abort();
    resume.abort();
    // Close every audio device and peer connection before the process exits.
    // `stop_all_calls` joins each audio service thread with a bounded wait, so
    // a slow device closes cleanly rather than being abandoned mid-teardown.
    daemon.stop_all_calls().await;
    if let Some(notifier) = notifier {
        notifier.abort();
    }
    if let Some(tray) = tray {
        tray.abort();
    }

    for guild in client.list_guilds().unwrap_or_default() {
        client.disconnect(guild.id);
    }
    remove_daemon_info(&data_dir);
    remove_endpoint(&endpoint);
    eprintln!("ovvc-daemon stopped");
    Ok(())
}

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
        // Windows has no SIGTERM by default. Ctrl+C is the console path; a
        // console-less daemon is stopped through `Op::ShutdownDaemon`, which
        // sends the watch value. A named shutdown event is a follow-up.
        loop {
            tokio::select! {
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow_and_update() {
                        return;
                    }
                }
                _ = tokio::signal::ctrl_c() => return,
            }
        }
    }
}

async fn pump_client_events(daemon: Arc<Daemon>) {
    let mut events = daemon.client.subscribe();
    loop {
        match events.recv().await {
            Ok(event) => daemon.handle_client_event(event).await,
            Err(broadcast::error::RecvError::Lagged(dropped)) => daemon.report(
                ovvc_core::ErrorClass::Operational,
                None,
                "event stream",
                format!("dropped {dropped} network events"),
            ),
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Turn audio service events into network traffic and frontend events.
async fn audio_pump(daemon: Arc<Daemon>) {
    let mut events = daemon.subscribe_audio();
    loop {
        match events.recv().await {
            Ok(envelope) => daemon.handle_audio_event(envelope).await,
            Err(broadcast::error::RecvError::Lagged(dropped)) => daemon.report(
                ovvc_core::ErrorClass::Operational,
                None,
                "event stream",
                format!("dropped {dropped} audio events"),
            ),
            Err(broadcast::error::RecvError::Closed) => return,
        }
    }
}

/// Turn WebRTC transport events into daemon actions.
///
/// Signals go back over the control session, incoming RTP payloads go to the
/// call's audio service, and a one-second tick samples each peer for the
/// transport fields in `VoiceAudioStats`. The channel is bounded so a burst of
/// RTP cannot grow memory: full RTP is dropped by the manager, while
/// signalling and stats wait for capacity and stay lossless.
async fn rtc_pump(daemon: Arc<Daemon>) {
    let Some(mut events) = daemon.take_rtc_events().await else {
        return;
    };
    let mut stats = tokio::time::interval(Duration::from_secs(1));
    stats.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    stats.tick().await;
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Some(envelope) => daemon.handle_rtc_event(envelope).await,
                None => return,
            },
            _ = stats.tick() => daemon.sample_rtc_stats().await,
        }
    }
}

/// Turn video capture events into daemon actions.
async fn video_pump(daemon: Arc<Daemon>) {
    let Some(mut events) = daemon.take_video_events().await else {
        return;
    };
    while let Some(envelope) = events.recv().await {
        daemon.handle_video_event(envelope).await;
    }
}

/// Turn completed custom-UDP frames into daemon actions.
async fn udp_pump(daemon: Arc<Daemon>) {
    let Some(mut frames) = daemon.take_udp_frames().await else {
        return;
    };
    while let Some(event) = frames.recv().await {
        daemon.handle_udp_frame(event).await;
    }
}

/// The retry cadence for a guild that should be online but is not.
///
/// The `--network-repair-secs` flag carries this. Production defaults to half
/// a minute, while a test that holds a port shortens it explicitly.
fn repair_interval(seconds: u64) -> Duration {
    Duration::from_secs(seconds.max(1))
}

/// Renew the media-plane leases and the election coordinator's heartbeat.
///
/// This is deliberately separate from the one-second expiry tick: the lease
/// is short, and a tick that spends its time sampling capacity, expiring
/// sessions and reconciling audio must not delay the very heartbeat that
/// keeps a call alive.
async fn heartbeat_tick(daemon: Arc<Daemon>, mut shutdown: watch::Receiver<bool>) {
    let interval = daemon.heartbeat_interval().await;
    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = tick.tick() => daemon.heartbeat_control().await,
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow_and_update() {
                    return;
                }
            }
        }
    }
}

/// Pump the star hub's per-listener mixer at the Opus frame period.
///
/// This is separate from the one-second control tick because the output
/// cadence is the frame length. A daemon that is not a hub has no mixers and
/// this loop does nothing.
async fn media_tick(daemon: Arc<Daemon>, mut shutdown: watch::Receiver<bool>) {
    let frame_ms = u64::from(daemon.config.audio.frame_ms.max(10));
    let mut interval = tokio::time::interval(Duration::from_millis(frame_ms));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = interval.tick() => daemon.media_tick().await,
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow_and_update() {
                    return;
                }
            }
        }
    }
}

/// Broadcast each live call's receive-quality sample every two seconds.
async fn quality_tick(daemon: Arc<Daemon>, mut shutdown: watch::Receiver<bool>) {
    let mut interval = tokio::time::interval(Duration::from_secs(2));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = interval.tick() => daemon.voice_quality_control().await,
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow_and_update() {
                    return;
                }
            }
        }
    }
}

async fn expiry_tick(
    daemon: Arc<Daemon>,
    repair_interval: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut interval = tokio::time::interval(CONTROL_TICK);
    // A slow tick must not be followed by a burst of catch-up ticks. Besides
    // doubling the heartbeat and media work, a burst samples CPU and transport
    // counters over a few milliseconds and turns ordinary load into a spurious
    // health breach.
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut repair = tokio::time::interval(repair_interval);
    repair.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The first interval tick is immediate. Hold it back briefly so the
    // startup resume is the only thing starting nodes during boot, then let
    // the first repair run soon after. A saved listen port can still be held
    // for a moment by a daemon that is shutting down, and without this early
    // pass a failed resume would stay dark until the next full interval.
    tokio::time::sleep(repair_interval.min(Duration::from_secs(5))).await;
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

async fn accept_loop(
    mut listener: Listener,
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
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        daemon.report(
                            ovvc_core::ErrorClass::Operational,
                            None,
                            "accept",
                            format!("accept failed: {error}"),
                        );
                        continue;
                    }
                };
                if peer.allowed() {
                    let daemon = Arc::clone(&daemon);
                    let log_daemon = Arc::clone(&daemon);
                    tokio::spawn(async move {
                        if let Err(error) = serve_connection(stream, daemon).await {
                            log_daemon.log_only(
                                ovvc_core::ErrorClass::Operational,
                                None,
                                "client session",
                                format!("client connection ended: {error}"),
                            );
                        }
                    });
                } else {
                    daemon.report(
                        ovvc_core::ErrorClass::Security,
                        None,
                        "client auth",
                        format!("refused a client from another OS user: {}", peer.detail()),
                    );
                }
            }
        }
    }
}

async fn serve_connection(stream: Stream, daemon: Arc<Daemon>) -> anyhow::Result<()> {
    let (mut reader, mut writer) = tokio::io::split(stream);

    // The handshake is read under the small pre-auth cap: an unauthenticated
    // peer must not be able to make the daemon allocate a post-handshake frame
    // before it has proved which protocol it speaks.
    let first = match timeout(
        HANDSHAKE_TIMEOUT,
        read_frame_limited(&mut reader, MAX_HANDSHAKE_BYTES),
    )
    .await
    {
        Ok(result) => result.context("reading Hello")?,
        Err(_) => anyhow::bail!("timed out waiting for Hello"),
    };
    let hello = match first {
        Frame::Hello(hello) => hello,
        _ => {
            daemon.log_only(
                ovvc_core::ErrorClass::Security,
                None,
                "handshake",
                "rejected a client whose first frame was not Hello",
            );
            reject_handshake(&mut writer, "first frame was not Hello").await?;
            return Ok(());
        }
    };
    if protocol_major(&hello.protocol) != protocol_major(IPC_PROTOCOL) {
        let reason = match protocol_major(&hello.protocol) {
            Some(major) => {
                format!("client speaks IPC protocol major {major}, daemon speaks {IPC_PROTOCOL}")
            }
            None => format!(
                "client sent a protocol string that is not major.minor, daemon speaks {IPC_PROTOCOL}"
            ),
        };
        daemon.log_only(
            ovvc_core::ErrorClass::Operational,
            None,
            "handshake",
            format!("rejected an incompatible client: {reason}"),
        );
        reject_handshake(&mut writer, reason).await?;
        return Ok(());
    }
    // The registry is closed: an unknown name is almost always a typo, and
    // silently ignoring it would suppress the events the client asked for.
    let unknown = unknown_capabilities(&hello.capabilities, CLIENT_CAPABILITIES);
    if !unknown.is_empty() {
        daemon.log_only(
            ovvc_core::ErrorClass::Operational,
            None,
            "handshake",
            format!(
                "rejected unknown client capabilities: {}",
                unknown.join(", ")
            ),
        );
        reject_handshake(
            &mut writer,
            format!("unknown client capabilities: {}", unknown.join(", ")),
        )
        .await?;
        return Ok(());
    }
    let client_capabilities = hello.capabilities;

    let welcome = make_welcome(&daemon);
    write_frame_limited(&mut writer, &Frame::Welcome(welcome), MAX_HANDSHAKE_BYTES)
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
    let mut video_frames = daemon.subscribe_video();
    let event_tx = outbound_tx.clone();
    let forward_daemon = Arc::clone(&daemon);
    let forward_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                result = events.recv() => match forward_event_result(
                    &event_tx,
                    &client_capabilities,
                    result,
                )
                .await
                {
                    ForwardStep::Continue => {}
                    ForwardStep::Resync(skipped) => {
                        // The event ring overwrote `skipped` events before this
                        // connection's writer could take them, and the frontend
                        // only sees its own receiver, so it cannot detect the
                        // gap. The helper has already written the resync; log
                        // it so an operator can see which connection was slow.
                        forward_daemon.log_only(
                            ovvc_core::ErrorClass::Operational,
                            None,
                            "event stream",
                            format!(
                                "frontend fell behind by {skipped} events; requested a resync"
                            ),
                        );
                    }
                    ForwardStep::Stop => return,
                },
                result = video_frames.recv() => match result {
                    Ok(event) => {
                        if event_allowed(&event, &client_capabilities)
                            && event_tx.send(Frame::Event(event)).await.is_err()
                        {
                            return;
                        }
                    }
                    // Video frames are best-effort media, not history: a lost
                    // frame is repaired by the next keyframe, so a history
                    // resync here would reload storage for no benefit.
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    });

    let request_slots = Arc::new(Semaphore::new(REQUEST_CONCURRENCY));
    loop {
        let frame = match read_frame(&mut reader).await {
            Ok(frame) => frame,
            Err(_) => break,
        };
        match frame {
            Frame::Request { id, op } => {
                // Acquire before spawning, so a saturated connection stops
                // reading instead of stacking tasks and mutex waiters.
                let Ok(permit) = Arc::clone(&request_slots).acquire_owned().await else {
                    break;
                };
                let daemon = Arc::clone(&daemon);
                let outbound = outbound_tx.clone();
                tokio::spawn(async move {
                    let _permit = permit;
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
            | Frame::Rejected { .. }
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

async fn reject_handshake<W>(writer: &mut W, reason: impl Into<String>) -> anyhow::Result<()>
where
    W: AsyncWrite + Unpin,
{
    write_frame_limited(
        writer,
        &Frame::Rejected {
            protocol: IPC_PROTOCOL.to_string(),
            reason: reason.into(),
        },
        MAX_HANDSHAKE_BYTES,
    )
    .await
    .context("sending Rejected")?;
    Ok(())
}

/// What a connection's event forwarder should do after one broadcast result.
enum ForwardStep {
    /// The event was forwarded (or filtered out for lacking a capability).
    Continue,
    /// A [`DaemonEvent::Resync`] was written; the caller logs the count.
    Resync(u64),
    /// The broadcast closed or the writer is gone, so the task must stop.
    Stop,
}

/// Apply one event-broadcast result to a connection's forwarder.
///
/// `Ok` forwards an allowed event. `Lagged` writes a [`DaemonEvent::Resync`]
/// carrying the skipped count instead of silently continuing from a gap: the
/// loss happens inside the daemon and the frontend cannot see it on its own
/// receiver. `Closed`, or a dead outbound writer, stops the task.
async fn forward_event_result(
    event_tx: &mpsc::Sender<Frame>,
    capabilities: &[String],
    result: Result<DaemonEvent, broadcast::error::RecvError>,
) -> ForwardStep {
    match result {
        Ok(event) => {
            // A peer that did not advertise a capability cannot use those
            // events, and old frontends should not receive a frame shape they
            // never negotiated. Everything else is still best-effort fanout.
            if event_allowed(&event, capabilities)
                && event_tx.send(Frame::Event(event)).await.is_err()
            {
                return ForwardStep::Stop;
            }
            ForwardStep::Continue
        }
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
            if event_tx
                .send(Frame::Event(DaemonEvent::Resync { skipped }))
                .await
                .is_err()
            {
                return ForwardStep::Stop;
            }
            ForwardStep::Resync(skipped)
        }
        Err(broadcast::error::RecvError::Closed) => ForwardStep::Stop,
    }
}

/// Whether a peer that advertised `capabilities` should see `event`.
///
/// The voice and video event classes are gated; the older event kinds predate
/// the capability registry, so they keep flowing to every frontend rather than
/// making an older client silently lose messages.
fn event_allowed(event: &DaemonEvent, capabilities: &[String]) -> bool {
    match event {
        DaemonEvent::Voice { .. } => capabilities_ok(capabilities, &[CAP_VOICE]),
        DaemonEvent::VoiceAudio { .. } => capabilities_ok(capabilities, &[CAP_VOICE_AUDIO]),
        DaemonEvent::VideoFrame { .. } => capabilities_ok(capabilities, &[CAP_VIDEO]),
        DaemonEvent::FriendsChanged { .. } => capabilities_ok(capabilities, &[CAP_SOCIAL]),
        _ => true,
    }
}

fn make_welcome(daemon: &Daemon) -> Welcome {
    let peer_id = daemon
        .client
        .list_guilds()
        .unwrap_or_default()
        .into_iter()
        .find_map(|guild| daemon.client.peer_id(guild.id))
        .map(|peer| peer.to_string());
    let mut welcome = Welcome::for_daemon(
        env!("CARGO_PKG_VERSION"),
        daemon.client.author_id(),
        daemon.client.identity().public_key_hex(),
        peer_id,
        daemon.data_dir.display().to_string(),
        daemon.endpoint.clone(),
    );
    // Build the advertised names from the running daemon rather than the
    // compile-time constant, so a capability the build does not serve is not
    // promised in the handshake.
    welcome.capabilities = daemon.capability_names();
    welcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn friends_changed_requires_the_social_capability() {
        let event = DaemonEvent::FriendsChanged {
            friends: Vec::new(),
        };
        assert!(
            !event_allowed(&event, &[]),
            "an older frontend must not receive a frame shape it cannot decode"
        );
        assert!(event_allowed(&event, &[CAP_SOCIAL.to_string()]));
    }

    #[test]
    fn the_config_default_starts_the_tray_without_a_flag() {
        let config = ovvc_config::Config::default();
        assert!(
            config.daemon.tray,
            "DaemonConfig::default must leave the tray on"
        );
        assert!(
            tray_requested(false, config.daemon.tray),
            "the GUI and TUI spawn the daemon without --tray, so the config \
             default has to be enough"
        );
    }

    #[test]
    fn the_tray_flag_and_the_config_opt_out_combine() {
        assert!(
            tray_requested(true, false),
            "an explicit --tray still overrides a config opt-out"
        );
        assert!(tray_requested(true, true));
        assert!(
            !tray_requested(false, false),
            "daemon.tray = false must be honoured when no flag is passed"
        );
    }

    #[tokio::test]
    async fn a_lagged_event_stream_sends_a_resync_with_the_skipped_count() {
        let (event_tx, mut event_rx) = mpsc::channel(4);
        let step =
            forward_event_result(&event_tx, &[], Err(broadcast::error::RecvError::Lagged(7))).await;

        assert!(
            matches!(step, ForwardStep::Resync(7)),
            "a lagged receiver must not continue silently"
        );
        match event_rx.recv().await {
            Some(Frame::Event(DaemonEvent::Resync { skipped })) => assert_eq!(skipped, 7),
            other => panic!("expected a resync event, got {other:?}"),
        }
    }
}
