//! End-to-end coverage for the SDK against the real daemon binary.
//!
//! Starts `ovvc-daemon` in an isolated temporary root and drives the SDK over
//! the real local transport: attach, create a guild, send, page history,
//! subscribe to the live event, and upload then stream a blob back.
//!
//! This test is Unix-only, like the daemon's own facade test. Run it with:
//!
//! ```text
//! cargo test -p ovvc-sdk
//! ```

#![cfg(unix)]

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ovvc_ipc::Endpoint;
use ovvc_sdk::{AttachOptions, Capabilities, Delivery, Sdk};
use tempfile::TempDir;

const BUDGET: Duration = Duration::from_secs(30);

static DAEMON_BINARY: OnceLock<PathBuf> = OnceLock::new();

/// The daemon binary next to this test binary. `cargo test -p ovvc-sdk` does
/// not build sibling packages, so build it once when the workspace build has
/// not already produced it. `OVVC_DAEMON` wins, matching the facade.
fn daemon_binary() -> PathBuf {
    DAEMON_BINARY
        .get_or_init(|| {
            if let Some(path) = std::env::var_os("OVVC_DAEMON") {
                return PathBuf::from(path);
            }
            let current = std::env::current_exe().expect("test binary path");
            if let Some(path) = sibling_daemon(&current) {
                return path;
            }
            let status = Command::new(env!("CARGO"))
                .args(["build", "-p", "ovvc-daemon", "--bin", "ovvc-daemon"])
                .status()
                .expect("run cargo to build ovvc-daemon");
            assert!(
                status.success(),
                "could not build ovvc-daemon for the SDK test"
            );
            sibling_daemon(&current)
                .unwrap_or_else(|| panic!("ovvc-daemon was not produced for {}", current.display()))
        })
        .clone()
}

/// Find `ovvc-daemon` in a directory above the test binary, or under the
/// configured target directory. Cargo has put test executables under
/// `build/<package>/<hash>/out` as well as under `deps`, so walking the
/// ancestors is more robust than assuming one layout.
fn sibling_daemon(current: &Path) -> Option<PathBuf> {
    let file = format!("ovvc-daemon{}", std::env::consts::EXE_SUFFIX);
    if let Some(path) = current
        .ancestors()
        .map(|directory| directory.join(&file))
        .find(|candidate| candidate.is_file())
    {
        return Some(path);
    }
    std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map(|target| target.join("debug").join(&file))
        .filter(|candidate| candidate.is_file())
}

struct Daemon {
    child: Child,
    _root: TempDir,
    data_dir: PathBuf,
    endpoint: Endpoint,
}

impl Daemon {
    fn start() -> Self {
        let root = tempfile::tempdir().expect("temp dir");
        let config = root.path().join("config");
        let data_dir = root.path().join("data");
        let run = root.path().join("run");
        let home = root.path().join("home");
        for directory in [&config, &data_dir, &run, &home.join("runtime")] {
            std::fs::create_dir_all(directory).expect("isolated directory");
        }
        let socket = run.join("daemon.sock");
        let endpoint = Endpoint::Unix(socket.clone());
        let child = Command::new(daemon_binary())
            .arg("--data-dir")
            .arg(&data_dir)
            .arg("--socket")
            .arg(&socket)
            .env("OVVC_CONFIG_DIR", &config)
            .env("OVVC_SYSTEM_CONFIG", config.join("system.toml"))
            .env("OVVC_SYSTEM_CONFIG_DIR", config.join("system.d"))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local").join("share"))
            .env("XDG_RUNTIME_DIR", home.join("runtime"))
            .env_remove("OVVC_DATA_DIR")
            .env_remove("OVVC_SOCKET")
            .env_remove("OVVC_ENDPOINT")
            .env_remove("OVVC_PROFILE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn ovvc-daemon");
        Self {
            child,
            _root: root,
            data_dir,
            endpoint,
        }
    }

    fn wait_ready(&mut self, budget: Duration) -> bool {
        let socket = self.endpoint.as_path().expect("unix socket path");
        let deadline = Instant::now() + budget;
        while Instant::now() < deadline {
            if UnixStream::connect(socket).is_ok() {
                return true;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!("daemon exited before binding its socket: {status}");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        false
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[test]
fn an_sdk_client_attaches_sends_pages_subscribes_and_streams_a_blob() {
    let mut daemon = Daemon::start();
    assert!(daemon.wait_ready(BUDGET), "daemon did not become ready");

    let sdk = Sdk::attach(
        &daemon.data_dir,
        AttachOptions {
            spawn_daemon: false,
            endpoint: Some(daemon.endpoint.clone()),
            timeout: BUDGET,
            ..AttachOptions::default()
        },
    )
    .expect("attach through the SDK");

    assert!(sdk.capabilities().contains(Capabilities::ATTACH));
    assert!(sdk.capabilities().contains(Capabilities::STREAM));
    assert!(sdk.capabilities().contains(Capabilities::HISTORY_FORWARD));
    assert!(sdk.capabilities().contains(Capabilities::READ_CURSOR));
    assert!(sdk.capabilities().contains(Capabilities::PERMISSIONS));
    assert_eq!(sdk.daemon_info().protocol, ovvc_ipc::IPC_PROTOCOL);
    assert_eq!(sdk.daemon_info().author_id, sdk.author_id());

    let guild = sdk.create_guild("sdk-e2e").expect("create guild");
    assert_eq!(
        sdk.guild(guild.id).expect("get guild").unwrap().id,
        guild.id
    );
    let tree = sdk.channels(guild.id).expect("channels");
    let channel = tree
        .channels
        .iter()
        .find(|channel| channel.kind.is_textual())
        .expect("a textual channel")
        .id;
    assert!(
        !sdk.members(guild.id).expect("members").is_empty(),
        "the local author is a member"
    );

    // Subscribe before sending so the live leg is exercised, not only the
    // backlog.
    let mut subscription = sdk.subscribe(guild.id, 8).expect("subscribe");
    let sent = sdk.send(guild.id, channel, "first").expect("send");
    let mut live = None;
    while live.is_none() {
        match subscription
            .recv_timeout(BUDGET)
            .expect("subscription event")
        {
            Some(Delivery::Event(event)) if event.id().unwrap() == sent.id().unwrap() => {
                live = Some(event);
            }
            Some(_) => continue,
            None => panic!("daemon event stream closed before the send arrived"),
        }
    }

    // The facade gap: one event by id.
    let fetched = sdk
        .event(guild.id, sent.id().unwrap())
        .expect("get_event")
        .expect("the sent event");
    assert_eq!(fetched.id().unwrap(), sent.id().unwrap());

    // Newest-first page plus a backwards continuation.
    let second = sdk.send(guild.id, channel, "second").expect("send");
    let third = sdk.send(guild.id, channel, "third").expect("send");
    let page = sdk.history(guild.id, channel, 2).expect("history");
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.items[0].id().unwrap(), third.id().unwrap());
    assert_eq!(page.items[1].id().unwrap(), second.id().unwrap());
    assert!(page.more, "an older event remains");
    let older = sdk
        .history_back(guild.id, channel, page.cursor.as_ref(), 2)
        .expect("history back");
    assert_eq!(older.items[0].id().unwrap(), sent.id().unwrap());
    assert!(!older.more);

    // Forward paging returns the same events as backwards paging, reversed.
    let backwards = sdk.history(guild.id, channel, 10).expect("history");
    let forwards = sdk
        .history_forward(guild.id, channel, None, 10)
        .expect("history_forward");
    let mut backward_ids: Vec<_> = backwards
        .items
        .iter()
        .map(|event| event.id().unwrap())
        .collect();
    backward_ids.reverse();
    let forward_ids: Vec<_> = forwards
        .items
        .iter()
        .map(|event| event.id().unwrap())
        .collect();
    assert_eq!(forward_ids, backward_ids);
    assert!(!forwards.more);
    assert_eq!(
        forwards.cursor.as_ref().map(|cursor| cursor.event_id()),
        Some(Some(third.id().unwrap())),
        "a forward page's cursor names its newest event"
    );

    // The guild-wide forward page is a superset of the channel page.
    let guild_forward = sdk
        .events_forward(guild.id, None, 50)
        .expect("events_forward");
    assert!(guild_forward.items.len() >= forwards.items.len());
    assert!(!guild_forward.more);

    // Read state: mark the newest event, then read the stored watermark back.
    let unmarked = sdk.read_cursor(guild.id, channel).expect("read cursor");
    assert_eq!(unmarked.lamport(), 0);
    assert_eq!(unmarked.event_id(), None);
    sdk.mark_read(guild.id, channel, third.id().unwrap())
        .expect("mark read");
    let watermark = sdk.read_cursor(guild.id, channel).expect("read cursor");
    assert_eq!(
        watermark.event_id(),
        Some(third.id().unwrap()),
        "the SDK returns the stored watermark"
    );
    assert!(watermark.lamport() > 0);

    // The founder holds every permission bit in every channel.
    let permissions = sdk.permissions(guild.id, channel).expect("permissions");
    assert_eq!(permissions.bits(), u64::MAX);
    assert!(permissions.contains(ovvc_sdk::Permission::SEND_MESSAGES));
    assert!(permissions.is_administrator());

    // A subscription with a backlog delivers the recent window oldest first,
    // then continues live. The channel's `ChannelCreated` event is the oldest
    // item, followed by the three messages in send order.
    let mut backlog = sdk.subscribe(guild.id, 8).expect("backlog subscribe");
    let mut backlog_ids = Vec::new();
    while backlog_ids.len() < 4 {
        match backlog.recv_timeout(BUDGET).expect("backlog event") {
            Some(Delivery::Event(event)) => backlog_ids.push(event.id().unwrap()),
            Some(_) => continue,
            None => panic!("daemon event stream closed before the backlog drained"),
        }
    }
    assert_eq!(
        &backlog_ids[1..],
        &[
            sent.id().unwrap(),
            second.id().unwrap(),
            third.id().unwrap()
        ]
    );

    // The facade gaps that need no new wire op.
    sdk.join(guild.id, "sdk-e2e").expect("control join");
    sdk.control_snapshot(guild.id).expect("control snapshot");
    sdk.set_typing(guild.id, channel, true)
        .expect("set typing true");
    sdk.set_typing(guild.id, channel, false)
        .expect("set typing false");
    sdk.leave(guild.id).expect("control leave");

    // Upload and stream the blob back in bounded chunks.
    let blob = b"hello from the sdk e2e".to_vec();
    let id = sdk.put_blob(&blob).expect("put blob");
    let mut reader = sdk.get_blob(id).expect("get blob").expect("blob is live");
    let mut read_back = Vec::new();
    while let Some(chunk) = reader.read_chunk() {
        read_back.write_all(chunk).expect("collect chunk");
    }
    assert_eq!(read_back, blob);
}
