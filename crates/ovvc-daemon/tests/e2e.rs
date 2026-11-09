//! End-to-end tests that drive the real `ovvc-daemon` binary as an independent
//! OS process over its Unix socket.
//!
//! The daemon is the only process allowed to touch the store, so these tests
//! exercise the same path a GUI or CLI uses: spawn the binary, shake hands with
//! [`DaemonClient`], issue every important request, and shut the daemon down
//! again. The second scenario restarts the daemon and checks that durable state
//! survives while the socket and discovery record are rebuilt.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test e2e -- --test-threads=1
//! ```

#![cfg(unix)]
// The serial guard deliberately spans the whole (async) test so one daemon
// scenario runs at a time; the test runtime is single-threaded, so the guard
// cannot block the executor it is running on.
#![allow(clippy::await_holding_lock)]

use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ovvc_control::{PresenceStatus, SessionId};
use ovvc_ipc::{DaemonClient, Op, Reply};
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ovvc-daemon");
const STARTUP: Duration = Duration::from_secs(15);
const SHUTDOWN: Duration = Duration::from_secs(10);

/// Two daemons in one test binary share the loopback interface and mDNS is not
/// involved here, but a fixed test name still makes failures easier to read if
/// they are ever run in parallel with a real two-daemon scenario.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct DaemonProcess {
    child: Child,
    dir: TempDir,
    socket: std::path::PathBuf,
}

impl DaemonProcess {
    fn start() -> Self {
        let dir = tempfile::tempdir().expect("temp dir");
        let socket = dir.path().join("daemon.sock");
        let child = Command::new(BIN)
            .arg("--data-dir")
            .arg(dir.path())
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ovvc-daemon");
        Self { child, dir, socket }
    }

    fn socket(&self) -> &Path {
        &self.socket
    }

    fn data_dir(&self) -> &Path {
        self.dir.path()
    }

    async fn wait_exit(&mut self, budget: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + budget;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok(None) => return None,
                Err(error) => panic!("waiting for daemon: {error}"),
            }
        }
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn expect<T>(result: Result<Reply, ovvc_ipc::IpcError>, want: impl Fn(&Reply) -> Option<T>) -> T {
    match result {
        Ok(reply) => want(&reply).unwrap_or_else(|| panic!("unexpected reply: {reply:?}")),
        Err(error) => panic!("daemon returned an error: {error:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn daemon_serves_a_full_frontend_session() {
    let _guard = serial();
    let mut daemon = DaemonProcess::start();
    let client = DaemonClient::new(daemon.socket());
    let connected = client
        .wait_connected(STARTUP)
        .await
        .expect("daemon handshake");
    let welcome = connected.daemon.expect("daemon info in the handshake");
    assert_eq!(welcome.version, ovvc_ipc::IPC_VERSION);
    assert_eq!(welcome.data_dir, daemon.data_dir().display().to_string());

    let identity = expect(client.call(Op::Identity).await, |reply| match reply {
        Reply::Identity {
            author_id,
            public_key_hex,
            ..
        } => Some((*author_id, public_key_hex.clone())),
        _ => None,
    });
    assert_eq!(identity.0, welcome.author_id);
    assert_eq!(identity.1, welcome.public_key_hex);

    let guild = expect(
        client
            .call(Op::CreateGuild {
                name: "daemon test guild".to_string(),
            })
            .await,
        |reply| match reply {
            Reply::GuildCreated(guild) => Some(guild.clone()),
            _ => None,
        },
    );
    let guild_id = guild.id;

    let channels = expect(
        client.call(Op::ListChannels { guild_id }).await,
        |reply| match reply {
            Reply::Channels(channels) => Some(channels.clone()),
            _ => None,
        },
    );
    let general = channels
        .iter()
        .find(|channel| channel.name == "general")
        .cloned()
        .expect("default channel");
    let channel_id = general.id;

    let message = expect(
        client
            .call(Op::PostMessage {
                guild_id,
                channel_id,
                body: "hello from the daemon e2e test".to_string(),
            })
            .await,
        |reply| match reply {
            Reply::Event(event) => Some(event.clone()),
            _ => None,
        },
    );

    let history = expect(
        client
            .call(Op::History {
                guild_id,
                channel_id,
                limit: 50,
            })
            .await,
        |reply| match reply {
            Reply::Events(events) => Some(events.clone()),
            _ => None,
        },
    );
    assert!(
        history
            .iter()
            .any(|event| event.id().unwrap() == message.id().unwrap())
    );

    let reaction = expect(
        client
            .call(Op::AddReaction {
                guild_id,
                target: message.id().unwrap(),
                emoji: "\u{1f44d}".to_string(),
            })
            .await,
        |reply| match reply {
            Reply::Event(event) => Some(event.clone()),
            _ => None,
        },
    );
    assert!(reaction.body.kind.reaction().is_some());

    expect(
        client
            .call(Op::MarkRead {
                guild_id,
                channel_id,
                event_id: message.id().unwrap(),
            })
            .await,
        |reply| matches!(reply, Reply::Event(_)).then_some(()),
    );

    let unread = expect(
        client.call(Op::UnreadCounts { guild_id }).await,
        |reply| match reply {
            Reply::Unread(counts) => Some(counts.clone()),
            _ => None,
        },
    );
    assert_eq!(unread.get(&channel_id).copied().unwrap_or(0), 0);

    let hits = expect(
        client
            .call(Op::Search {
                guild_id,
                query: "daemon e2e".to_string(),
                limit: 10,
            })
            .await,
        |reply| match reply {
            Reply::Search(hits) => Some(hits.clone()),
            _ => None,
        },
    );
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].guild_id, guild_id);
    assert_eq!(hits[0].channel_id, channel_id);
    assert!(hits[0].body.contains("daemon e2e"));

    let session_id = SessionId::for_guild(guild_id);
    let snapshot = expect(
        client
            .call(Op::ControlJoin {
                guild_id,
                session_id,
                display_name: "Tester".to_string(),
            })
            .await,
        |reply| match reply {
            Reply::Control(snapshot) => Some(snapshot.clone()),
            _ => None,
        },
    );
    assert!(
        snapshot
            .roster
            .iter()
            .any(|member| member.author == welcome.author_id)
    );

    expect(
        client
            .call(Op::SetPresence {
                guild_id,
                status: PresenceStatus::Away,
            })
            .await,
        |reply| matches!(reply, Reply::Unit).then_some(()),
    );
    expect(
        client
            .call(Op::SetTyping {
                guild_id,
                channel_id,
                typing: true,
            })
            .await,
        |reply| matches!(reply, Reply::Unit).then_some(()),
    );

    let snapshot = expect(
        client
            .call(Op::ControlSnapshot {
                guild_id,
                session_id,
            })
            .await,
        |reply| match reply {
            Reply::Control(snapshot) => Some(snapshot.clone()),
            _ => None,
        },
    );
    assert!(
        snapshot
            .typing
            .iter()
            .any(|typing| typing.channel_id == channel_id)
    );
    assert!(
        snapshot
            .roster
            .iter()
            .any(|member| member.author == welcome.author_id)
    );

    let status = expect(client.call(Op::Status).await, |reply| match reply {
        Reply::Status(status) => Some(status.clone()),
        _ => None,
    });
    assert_eq!(status.pid, daemon.child.id());
    assert_eq!(status.author_id, welcome.author_id);
    assert!(status.connected_guilds.is_empty());

    let connection = expect(
        client.call(Op::ConnectionState { guild_id }).await,
        |reply| match reply {
            Reply::Connection(state) => Some(state.clone()),
            _ => None,
        },
    );
    assert!(!connection.connected);
    assert!(connection.peer_id.is_none());
    assert!(connection.peers.is_empty());

    expect(client.call(Op::ShutdownDaemon).await, |reply| {
        matches!(reply, Reply::Unit).then_some(())
    });
    let status = daemon
        .wait_exit(SHUTDOWN)
        .await
        .expect("daemon exits after ShutdownDaemon");
    assert!(status.success(), "daemon exit status: {status}");
    assert!(!daemon.socket().exists(), "socket should be removed");
    assert!(
        !daemon.data_dir().join(ovvc_ipc::DAEMON_INFO_FILE).exists(),
        "discovery record should be removed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn durable_state_survives_a_daemon_restart() {
    let _guard = serial();
    let mut daemon = DaemonProcess::start();
    let socket = daemon.socket().to_path_buf();
    let data_dir = daemon.data_dir().to_path_buf();

    let first = DaemonClient::new(&socket);
    first
        .wait_connected(STARTUP)
        .await
        .expect("first handshake");
    let guild = expect(
        first
            .call(Op::CreateGuild {
                name: "persistent guild".to_string(),
            })
            .await,
        |reply| match reply {
            Reply::GuildCreated(guild) => Some(guild.clone()),
            _ => None,
        },
    );
    let message = expect(
        first
            .call(Op::PostMessage {
                guild_id: guild.id,
                channel_id: expect(
                    first.call(Op::ListChannels { guild_id: guild.id }).await,
                    |reply| match reply {
                        Reply::Channels(channels) => Some(channels[0].id),
                        _ => None,
                    },
                ),
                body: "persisted across restart".to_string(),
            })
            .await,
        |reply| match reply {
            Reply::Event(event) => Some(event.clone()),
            _ => None,
        },
    );
    expect(first.call(Op::ShutdownDaemon).await, |reply| {
        matches!(reply, Reply::Unit).then_some(())
    });
    drop(first);
    // The first process must be gone before the store can be opened again.
    // Keep its `TempDir` alive: the second process reuses that data directory.
    let status = daemon
        .wait_exit(SHUTDOWN)
        .await
        .expect("first daemon exits");
    assert!(status.success());

    // A second process against the same data directory: the store reopens and
    // the identity, guild and message are all still there.
    let mut second = DaemonProcess::start_at(&data_dir);
    let client = DaemonClient::new(second.socket());
    let connected = client
        .wait_connected(STARTUP)
        .await
        .expect("second handshake");
    let welcome = connected
        .daemon
        .expect("daemon info in the second handshake");

    let guilds = expect(client.call(Op::ListGuilds).await, |reply| match reply {
        Reply::Guilds(guilds) => Some(guilds.clone()),
        _ => None,
    });
    assert!(
        guilds.iter().any(|candidate| candidate.id == guild.id),
        "guilds after restart: {guilds:?}; data dir {}; welcome dir {}",
        data_dir.display(),
        welcome.data_dir
    );
    let event = expect(
        client
            .call(Op::GetEvent {
                guild_id: guild.id,
                event_id: message.id().unwrap(),
            })
            .await,
        |reply| match reply {
            Reply::OptionalEvent(event) => Some(event.clone()),
            _ => None,
        },
    )
    .expect("message survives restart");
    assert_eq!(event.id().unwrap(), message.id().unwrap());
    assert_eq!(welcome.author_id, message.body.author);

    expect(client.call(Op::ShutdownDaemon).await, |reply| {
        matches!(reply, Reply::Unit).then_some(())
    });
    let status = second
        .wait_exit(SHUTDOWN)
        .await
        .expect("second daemon exits");
    assert!(status.success());
}

impl DaemonProcess {
    fn start_at(data_dir: &Path) -> Self {
        let dir = TempDir::new().expect("temp dir");
        let socket = dir.path().join("daemon.sock");
        let child = Command::new(BIN)
            .arg("--data-dir")
            .arg(data_dir)
            .arg("--socket")
            .arg(&socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ovvc-daemon");
        Self { child, dir, socket }
    }
}
