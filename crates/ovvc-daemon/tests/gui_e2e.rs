//! End-to-end test for the GUI client path.
//!
//! This is the closest a CI machine gets to running the desktop app: the real
//! `ovvc-daemon` binary is started as its own process, the real [`Bridge`]
//! connects over the Unix socket, replies and live events flow into
//! [`AppState`], and the real egui layout renders a headless frame. A break in
//! the daemon, the IPC client, the bridge or the widget code fails here.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test gui_e2e -- --test-threads=1
//! ```

#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use egui::{Context, RawInput, Rect, pos2, vec2};
use ovvc_control::SessionId;
use ovvc_gui::bridge::Bridge;
use ovvc_gui::state::{AppState, RequestTag};
use ovvc_ipc::Op;
use tempfile::TempDir;

const BIN: &str = env!("CARGO_BIN_EXE_ovvc-daemon");
const BUDGET: Duration = Duration::from_secs(20);

/// One daemon test at a time keeps mDNS and the loopback ports quiet, and the
/// shared socket paths easier to reason about on failure.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct DaemonProcess {
    child: Child,
    dir: TempDir,
    socket: PathBuf,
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

    fn wait_ready(&self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if std::os::unix::net::UnixStream::connect(&self.socket).is_ok() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }

    fn socket(&self) -> &Path {
        &self.socket
    }

    fn wait_exit(&mut self, budget: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + budget;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                _ => return None,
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
        let _ = &self.dir;
    }
}

/// Pump bridge messages into the state until `done` is happy or the budget
/// runs out.
fn pump(
    bridge: &mut Bridge,
    state: &mut AppState,
    budget: Duration,
    mut done: impl FnMut(&AppState) -> bool,
) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        for message in bridge.poll() {
            state.apply_message(message);
        }
        if done(state) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn render_frame(ctx: &Context, state: &mut AppState) {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1180.0, 760.0))),
        ..Default::default()
    };
    for _ in 0..2 {
        let mut output = ctx.run_ui(input.clone(), |ui| {
            let mut actions = Vec::new();
            ovvc_gui::ui::draw(ui, state, &mut actions);
        });
        output.textures_delta.clear();
    }
}

#[test]
fn gui_drives_a_real_daemon_from_connect_to_shutdown() {
    let _serial = serial();
    let ctx = Context::default();
    ovvc_gui::theme::install(&ctx);

    let mut daemon = DaemonProcess::start();
    assert!(
        daemon.wait_ready(BUDGET),
        "ovvc-daemon did not create its socket"
    );
    let mut bridge = Bridge::start(daemon.socket().to_path_buf(), ctx.clone());
    let mut state = AppState::new();

    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| state.connected),
        "the bridge never reported a daemon connection"
    );

    bridge.send(Op::Identity, RequestTag::Identity);
    bridge.send(Op::Status, RequestTag::Status);
    bridge.send(Op::ListGuilds, RequestTag::Guilds);
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state.identity.is_some() && state.status.is_some()
        }),
        "identity and status replies never arrived"
    );
    let identity = state.identity.expect("identity");

    bridge.send(
        Op::CreateGuild {
            name: "gui e2e".to_string(),
        },
        RequestTag::CreateGuild,
    );
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state.guilds.len() == 1 && state.selected_guild.is_some()
        }),
        "the guild was not created, state: {:?}",
        state.guilds
    );
    let guild_id = state.selected_guild.expect("guild");

    bridge.send(
        Op::ListChannels { guild_id },
        RequestTag::Channels(guild_id),
    );
    bridge.send(Op::ListMembers { guild_id }, RequestTag::Members(guild_id));
    bridge.send(
        Op::ConnectionState { guild_id },
        RequestTag::Connection(guild_id),
    );
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            !state.channels.is_empty() && state.selected_channel.is_some()
        }),
        "the default channel never appeared"
    );
    let channel_id = state.selected_channel.expect("channel");

    bridge.send(
        Op::History {
            guild_id,
            channel_id,
            limit: 200,
        },
        RequestTag::History {
            guild_id,
            channel_id,
        },
    );
    bridge.send(
        Op::ControlJoin {
            guild_id,
            session_id: SessionId::for_guild(guild_id),
            display_name: "GUI Tester".to_string(),
        },
        RequestTag::JoinControl {
            guild_id,
            session_id: SessionId::for_guild(guild_id),
        },
    );

    bridge.send(
        Op::PostMessageFull {
            guild_id,
            channel_id,
            body: "hello from the gui e2e".to_string(),
            reply_to: None,
            mentions: vec![identity],
        },
        RequestTag::SendMessage,
    );
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state
                .messages
                .iter()
                .any(|message| message.body.contains("hello from the gui e2e"))
        }),
        "the posted message never reached the GUI state"
    );
    let message = state
        .messages
        .iter()
        .find(|message| message.body.contains("hello from the gui e2e"))
        .expect("message")
        .clone();

    bridge.send(
        Op::AddReaction {
            guild_id,
            target: message.event_id,
            emoji: "\u{1f44d}".to_string(),
        },
        RequestTag::Reaction,
    );
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state
                .messages
                .iter()
                .any(|message| !message.reactions.is_empty())
        }),
        "the reaction never reached the GUI state"
    );

    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state.control.is_some()
        }),
        "the control session never joined, state: {:?}",
        state.control
    );

    // The full layout runs headless against live daemon data.
    render_frame(&ctx, &mut state);

    // Every request above also left the daemon alive and responsive.
    bridge.send(Op::Status, RequestTag::Status);
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state
                .status
                .as_ref()
                .is_some_and(|status| status.uptime_secs < 600)
        }),
        "the daemon stopped answering status requests"
    );

    bridge.send(Op::ShutdownDaemon, RequestTag::Shutdown);
    let status = daemon
        .wait_exit(BUDGET)
        .expect("the daemon did not exit after ShutdownDaemon");
    assert!(status.success(), "daemon exited with {status}");
    assert!(
        !daemon.socket().exists(),
        "the shutdown left the socket behind"
    );
}

#[test]
fn gui_survives_a_daemon_that_is_not_running_and_reconnects() {
    let _serial = serial();
    let ctx = Context::default();
    ovvc_gui::theme::install(&ctx);

    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("daemon.sock");

    // No daemon yet: the GUI must render its offline screen instead of
    // blocking or panicking.
    let mut bridge = Bridge::start(socket.clone(), ctx.clone());
    let mut state = AppState::new();
    std::thread::sleep(Duration::from_millis(300));
    let _ = pump(&mut bridge, &mut state, Duration::from_millis(200), |_| {
        false
    });
    assert!(!state.connected);
    render_frame(&ctx, &mut state);

    // Start the daemon against the same socket and the bridge reconnects.
    let mut daemon = DaemonProcess::start_at(&dir, &socket);
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| state.connected),
        "the bridge did not reconnect to a daemon started later"
    );
    render_frame(&ctx, &mut state);

    bridge.send(Op::ShutdownDaemon, RequestTag::Shutdown);
    let status = daemon
        .wait_exit(BUDGET)
        .expect("the daemon did not exit after ShutdownDaemon");
    assert!(status.success(), "daemon exited with {status}");
}

#[test]
fn gui_reconnects_after_the_daemon_is_killed_and_restarted() {
    let _serial = serial();
    let ctx = Context::default();
    ovvc_gui::theme::install(&ctx);
    let dir = tempfile::tempdir().expect("temp dir");
    let socket = dir.path().join("daemon.sock");

    let mut daemon = DaemonProcess::start_at(&dir, &socket);
    let mut bridge = Bridge::start(socket.clone(), ctx.clone());
    let mut state = AppState::new();
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| state.connected),
        "the bridge never connected to the first daemon"
    );
    bridge.send(
        Op::CreateGuild {
            name: "survivor".to_string(),
        },
        RequestTag::CreateGuild,
    );
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state.guilds.len() == 1 && state.selected_guild.is_some()
        }),
        "the guild was not created"
    );
    let guild_id = state.selected_guild.expect("guild");
    bridge.send(
        Op::ListChannels { guild_id },
        RequestTag::Channels(guild_id),
    );
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state.selected_channel.is_some()
        }),
        "the default channel never appeared"
    );
    let channel_id = state.selected_channel.expect("channel");
    bridge.send(
        Op::PostMessageFull {
            guild_id,
            channel_id,
            body: "survived a crash".to_string(),
            reply_to: None,
            mentions: Vec::new(),
        },
        RequestTag::SendMessage,
    );
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state
                .messages
                .iter()
                .any(|message| message.body == "survived a crash")
        }),
        "the message was not stored before the crash"
    );

    // Kill the daemon with no clean shutdown, the way a crash looks.
    daemon.child.kill().expect("kill ovvc-daemon");
    let status = daemon.wait_exit(BUDGET).expect("the daemon did not die");
    assert!(!status.success(), "a killed daemon should not exit cleanly");
    assert!(
        pump(&mut bridge, &mut state, Duration::from_secs(10), |state| {
            !state.connected
        }),
        "the GUI never noticed the daemon going away"
    );

    // A restarted daemon owns the same data dir and socket. The bridge must
    // reconnect on its own, without the GUI process restarting.
    let mut daemon = DaemonProcess::start_at(&dir, &socket);
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| state.connected),
        "the bridge did not reconnect after the daemon restart"
    );

    // Reload history so the assertion reads from the restarted daemon's store,
    // not the state left over from before the crash.
    state.messages.clear();
    state.loaded_channel = None;
    bridge.send(
        Op::History {
            guild_id,
            channel_id,
            limit: 200,
        },
        RequestTag::History {
            guild_id,
            channel_id,
        },
    );
    assert!(
        pump(&mut bridge, &mut state, BUDGET, |state| {
            state.loaded_channel == Some(channel_id)
        }),
        "history did not reload from the restarted daemon"
    );
    assert!(
        state
            .messages
            .iter()
            .any(|message| message.body == "survived a crash"),
        "the message did not survive the daemon restart: {:?}",
        state.messages
    );
    render_frame(&ctx, &mut state);

    bridge.send(Op::ShutdownDaemon, RequestTag::Shutdown);
    let status = daemon
        .wait_exit(BUDGET)
        .expect("the restarted daemon did not exit");
    assert!(status.success(), "daemon exited with {status}");
}

impl DaemonProcess {
    fn start_at(dir: &TempDir, socket: &Path) -> Self {
        let child = Command::new(BIN)
            .arg("--data-dir")
            .arg(dir.path())
            .arg("--socket")
            .arg(socket)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ovvc-daemon");
        Self {
            child,
            // The caller owns the real directory; this empty one only satisfies
            // the field so `Drop` stays uniform.
            dir: tempfile::tempdir().expect("temp dir"),
            socket: socket.to_path_buf(),
        }
    }
}
