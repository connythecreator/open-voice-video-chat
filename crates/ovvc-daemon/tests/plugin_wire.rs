//! The plugin host wired into the daemon: a locally configured, signed plugin
//! may react to a slash command as the invoking user but can never post a
//! message, and a notification rule only changes the local notification
//! decision.
//!
//! Run with:
//!
//! ```text
//! OVVC_NET_ALLOW_LOCAL=1 cargo test -p ovvc-daemon --test plugin_wire -- --test-threads=1
//! ```

#![cfg(unix)]
#![allow(clippy::await_holding_lock)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use ovvc_core::{AuthorId, ChannelId, EventId, EventKind, GuildId};
use ovvc_ipc::{DaemonClient, DaemonEvent, Endpoint, IpcError, NetworkOptionsDto, Op, Reply};
use ovvc_plugin::{Capability, PluginManifest, SignedManifest};
use tokio::sync::broadcast;
use tokio::time::timeout;

const STARTUP: Duration = Duration::from_secs(20);
const SYNC_BUDGET: Duration = Duration::from_secs(45);
const SHUTDOWN: Duration = Duration::from_secs(10);

const REPLY_FAST: &str = r#"while IFS= read -r line; do
  printf '%s\n' '{"kind":"command","payload":{"type":"command","reaction":"👍"}}'
done
"#;

const SLEEP_FOREVER: &str = r#"while IFS= read -r line; do
  while :; do :; done
done
"#;

const NOTIFY_FALSE: &str = r#"while IFS= read -r line; do
  printf '%s\n' '{"kind":"notify","payload":{"type":"notify","notify":false}}'
done
"#;

fn serial() -> support::SerialGuard {
    support::serial()
}

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn hex_key(key: &SigningKey) -> String {
    key.verifying_key()
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Write a plugin directory with a `manifest.json` the daemon can load.
fn write_plugin(
    root: &Path,
    name: &str,
    caps: &[Capability],
    body: &str,
    signer: &SigningKey,
    signature: bool,
) -> PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(&dir).expect("create plugin dir");
    let entry = dir.join("plugin.sh");
    fs::write(&entry, format!("#!/bin/sh\n{body}")).expect("write plugin");
    let mut perms = fs::metadata(&entry).expect("stat plugin").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&entry, perms).expect("chmod plugin");

    let capabilities = caps.iter().copied().collect();
    let mut manifest = PluginManifest::new(
        name,
        "0.1.0",
        &signer.verifying_key(),
        "plugin.sh",
        capabilities,
    );
    manifest.record_files(&dir).expect("record files");
    let mut signed = SignedManifest::new(manifest, signer).expect("sign manifest");
    if !signature {
        signed.signature.clear();
    }
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_vec_pretty(&signed).expect("encode manifest"),
    )
    .expect("write manifest");
    dir
}

/// Config text with one plugin directory and a local policy floor.
fn plugin_config(
    data_dir: &Path,
    endpoint: &Endpoint,
    dirs: &[PathBuf],
    signer: Option<&SigningKey>,
    capabilities: &[Capability],
    timeout_ms: u64,
) -> String {
    let dirs = dirs
        .iter()
        .map(|dir| format!("{:?}", dir.display().to_string()))
        .collect::<Vec<_>>()
        .join(", ");
    let authors = signer
        .map(|key| format!("{:?}", hex_key(key)))
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    let capabilities = capabilities
        .iter()
        .map(|capability| format!("{:?}", capability.as_str()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "data_dir = {:?}\nendpoint = {:?}\n\
         [plugins]\n\
         policy = \"signed-allowlist\"\n\
         dirs = [{dirs}]\n\
         trusted_authors = [{authors}]\n\
         allowed_capabilities = [{capabilities}]\n\
         hook_timeout_ms = {timeout_ms}\n",
        data_dir.display().to_string(),
        endpoint.to_string(),
    )
}

async fn connect(daemon: &mut DaemonProcess) -> (DaemonClient, AuthorId) {
    assert!(
        daemon.wait_for_socket(STARTUP).await,
        "daemon did not bind {}",
        daemon.socket().display()
    );
    let client = DaemonClient::new(daemon.socket());
    let connected = client
        .wait_connected(STARTUP)
        .await
        .expect("daemon handshake");
    let welcome = connected.daemon.expect("daemon info in the handshake");
    (client, welcome.author_id)
}

fn expect<T>(result: Result<Reply, IpcError>, want: impl Fn(&Reply) -> Option<T>) -> T {
    match result {
        Ok(reply) => want(&reply).unwrap_or_else(|| panic!("unexpected reply: {reply:?}")),
        Err(error) => panic!("daemon returned an error: {:?}", error),
    }
}

async fn create_guild(client: &DaemonClient, name: &str) -> GuildId {
    expect(
        client
            .call(Op::CreateGuild {
                name: name.to_string(),
            })
            .await,
        |reply| match reply {
            Reply::GuildCreated(guild) => Some(guild.id),
            _ => None,
        },
    )
}

async fn general_channel(client: &DaemonClient, guild_id: GuildId) -> ChannelId {
    expect(
        client.call(Op::ListChannels { guild_id }).await,
        |reply| match reply {
            Reply::Channels(channels) => channels
                .iter()
                .find(|channel| channel.name == "general")
                .map(|channel| channel.id),
            _ => None,
        },
    )
}

async fn post(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
    body: &str,
) -> Reply {
    client
        .call(Op::PostMessage {
            guild_id,
            channel_id,
            body: body.to_string(),
        })
        .await
        .expect("post message")
}

async fn post_target(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
    body: &str,
) -> EventId {
    match post(client, guild_id, channel_id, body).await {
        Reply::Event(event) => event.id().expect("target event id"),
        other => panic!("unexpected reply: {other:?}"),
    }
}

async fn channel_history(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Vec<ovvc_core::SignedEvent> {
    expect(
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
    )
}

async fn shutdown(daemon: &mut DaemonProcess, client: &DaemonClient) {
    let _ = client.call(Op::ShutdownDaemon).await;
    assert!(
        daemon.wait_exit(SHUTDOWN).await.is_some(),
        "daemon did not stop after ShutdownDaemon"
    );
}

/// A stock configuration loads no plugin and `/ping` stays an ordinary
/// message, exactly as before.
#[tokio::test(flavor = "multi_thread")]
async fn a_stock_daemon_posts_slash_text_as_before() {
    let _guard = serial();
    let mut daemon = DaemonProcess::start_with_config(
        |data_dir, endpoint| {
            format!(
                "data_dir = {:?}\nendpoint = {:?}\n",
                data_dir.display().to_string(),
                endpoint.to_string()
            )
        },
        &[],
        false,
    );
    let (client, _author) = connect(&mut daemon).await;
    let guild = create_guild(&client, "stock").await;
    let channel = general_channel(&client, guild).await;

    let event = match post(&client, guild, channel, "/ping").await {
        Reply::Event(event) => event,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(
        event.body.kind.message_body(),
        Some("/ping"),
        "no plugin is configured, so the text must be posted unchanged"
    );
    shutdown(&mut daemon, &client).await;
}

/// A signed plugin with `read-messages` answers `/ping` by asking the daemon to
/// add the invoking user's reaction. No message event may be written.
#[tokio::test(flavor = "multi_thread")]
async fn a_signed_plugin_reacts_as_the_invoking_author_and_writes_no_message() {
    let _guard = serial();
    let plugins = tempfile::tempdir().expect("plugin root");
    let signer = key(7);
    let dir = write_plugin(
        plugins.path(),
        "ping",
        &[Capability::ReadMessages],
        REPLY_FAST,
        &signer,
        true,
    );

    let mut daemon = DaemonProcess::start_with_config(
        |data_dir, endpoint| {
            plugin_config(
                data_dir,
                endpoint,
                std::slice::from_ref(&dir),
                Some(&signer),
                &[Capability::ReadMessages],
                2_000,
            )
        },
        &[],
        false,
    );
    let (client, author) = connect(&mut daemon).await;
    let guild = create_guild(&client, "plugin").await;
    let channel = general_channel(&client, guild).await;

    let target = post_target(&client, guild, channel, "target message").await;

    let reaction = expect(
        client
            .call(Op::PostMessageFull {
                guild_id: guild,
                channel_id: channel,
                body: "/ping".to_string(),
                reply_to: Some(target),
                mentions: Vec::new(),
            })
            .await,
        |reply| match reply {
            Reply::Event(event) => Some(event.clone()),
            _ => None,
        },
    );
    assert_eq!(
        reaction.body.author, author,
        "the reaction must be the invoking user's, never another author"
    );
    match &reaction.body.kind {
        EventKind::ReactionAdded {
            target: reacted_to,
            emoji,
        } => {
            assert_eq!(*reacted_to, target);
            assert_eq!(emoji, "👍");
        }
        other => panic!("expected ReactionAdded, got {other:?}"),
    }
    assert_eq!(
        reaction.body.kind.message_body(),
        None,
        "a plugin command must not produce a message body"
    );

    // The slash text never became a message, and the target is untouched.
    let history = channel_history(&client, guild, channel).await;
    assert!(
        history
            .iter()
            .all(|event| event.body.kind.message_body() != Some("/ping")),
        "a command hook must not write a message: {:?}",
        history
            .iter()
            .map(|event| event.body.kind.message_body())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        history
            .iter()
            .filter(|event| event.body.kind.message_body() == Some("target message"))
            .count(),
        1
    );

    // The stored reaction is the same event the reply carried.
    let stored = expect(
        client
            .call(Op::GetEvent {
                guild_id: guild,
                event_id: reaction.id().expect("event id"),
            })
            .await,
        |reply| match reply {
            Reply::OptionalEvent(Some(stored)) => Some(stored.clone()),
            _ => None,
        },
    );
    assert_eq!(stored.body.author, author);
    assert_eq!(stored.body.kind, reaction.body.kind);

    shutdown(&mut daemon, &client).await;
}

/// A plugin that does not declare `read-messages` cannot cause a reaction, even
/// when the daemon's floor would grant it. The slash command stays unknown.
#[tokio::test(flavor = "multi_thread")]
async fn a_plugin_without_the_capability_cannot_react() {
    let _guard = serial();
    let plugins = tempfile::tempdir().expect("plugin root");
    let signer = key(7);
    let dir = write_plugin(plugins.path(), "bare", &[], REPLY_FAST, &signer, true);

    let mut daemon = DaemonProcess::start_with_config(
        |data_dir, endpoint| {
            plugin_config(
                data_dir,
                endpoint,
                std::slice::from_ref(&dir),
                Some(&signer),
                &[Capability::ReadMessages],
                2_000,
            )
        },
        &[],
        false,
    );
    let (client, _author) = connect(&mut daemon).await;
    let guild = create_guild(&client, "gate").await;
    let channel = general_channel(&client, guild).await;
    let target = post_target(&client, guild, channel, "target message").await;

    let error = client
        .call(Op::PostMessageFull {
            guild_id: guild,
            channel_id: channel,
            body: "/ping".to_string(),
            reply_to: Some(target),
            mentions: Vec::new(),
        })
        .await
        .expect_err("a plugin without read-messages must not answer");
    assert!(
        error.message.contains("unknown command: /ping"),
        "unexpected error: {error:?}"
    );

    let history = channel_history(&client, guild, channel).await;
    assert!(
        history
            .iter()
            .all(|event| !matches!(event.body.kind, EventKind::ReactionAdded { .. })),
        "no reaction may be written without the capability: {history:?}"
    );

    shutdown(&mut daemon, &client).await;
}

/// A refused (unsigned) plugin leaves `/ping` unknown, and the daemon still
/// accepts an ordinary post.
#[tokio::test(flavor = "multi_thread")]
async fn unsigned_refusal_is_unknown_and_the_daemon_stays_responsive() {
    let _guard = serial();
    let plugins = tempfile::tempdir().expect("plugin root");
    let signer = key(7);
    let dir = write_plugin(
        plugins.path(),
        "unsigned",
        &[Capability::ReadMessages],
        REPLY_FAST,
        &signer,
        false,
    );
    let mut daemon = DaemonProcess::start_with_config(
        |data_dir, endpoint| {
            plugin_config(
                data_dir,
                endpoint,
                std::slice::from_ref(&dir),
                Some(&signer),
                &[Capability::ReadMessages],
                2_000,
            )
        },
        &[],
        false,
    );
    let (client, _author) = connect(&mut daemon).await;
    let guild = create_guild(&client, "refused").await;
    let channel = general_channel(&client, guild).await;

    let error = client
        .call(Op::PostMessage {
            guild_id: guild,
            channel_id: channel,
            body: "/ping".to_string(),
        })
        .await
        .expect_err("an unsigned plugin must leave /ping unknown");
    assert!(
        error.message.contains("unknown command: /ping"),
        "unexpected error: {error:?}"
    );

    let event = match post(&client, guild, channel, "ordinary text").await {
        Reply::Event(event) => event,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(event.body.kind.message_body(), Some("ordinary text"));
    shutdown(&mut daemon, &client).await;
}

/// A sleeping plugin times out, the command is unknown, and a normal post
/// still succeeds.
#[tokio::test(flavor = "multi_thread")]
async fn a_sleeping_plugin_times_out_without_blocking_the_post_path() {
    let _guard = serial();
    let plugins = tempfile::tempdir().expect("plugin root");
    let signer = key(7);
    let dir = write_plugin(
        plugins.path(),
        "slow",
        &[Capability::ReadMessages],
        SLEEP_FOREVER,
        &signer,
        true,
    );
    let mut daemon = DaemonProcess::start_with_config(
        |data_dir, endpoint| {
            plugin_config(
                data_dir,
                endpoint,
                std::slice::from_ref(&dir),
                Some(&signer),
                &[Capability::ReadMessages],
                400,
            )
        },
        &[],
        false,
    );
    let (client, _author) = connect(&mut daemon).await;
    let guild = create_guild(&client, "timeout").await;
    let channel = general_channel(&client, guild).await;

    let started = Instant::now();
    let error = client
        .call(Op::PostMessage {
            guild_id: guild,
            channel_id: channel,
            body: "/ping".to_string(),
        })
        .await
        .expect_err("a sleeping plugin must not answer");
    assert!(
        error.message.contains("unknown command: /ping"),
        "unexpected error: {error:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the timeout must be bounded, took {:?}",
        started.elapsed()
    );

    let event = match post(&client, guild, channel, "still here").await {
        Reply::Event(event) => event,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(event.body.kind.message_body(), Some("still here"));
    shutdown(&mut daemon, &client).await;
}

async fn connect_guild(client: &DaemonClient, guild_id: GuildId, listen: &str, dial: Vec<String>) {
    expect(
        client
            .call(Op::Connect {
                guild_id,
                options: NetworkOptionsDto {
                    listen: vec![listen.to_string()],
                    dial,
                    ..NetworkOptionsDto::default()
                },
            })
            .await,
        |reply| matches!(reply, Reply::Unit).then_some(()),
    );
}

async fn wait_for<T, F, Fut>(budget: Duration, what: &str, mut probe: F) -> T
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Option<T>>,
{
    let deadline = Instant::now() + budget;
    loop {
        if let Some(value) = probe().await {
            return value;
        }
        if Instant::now() >= deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A notification rule suppresses the local notification and leaves the stored
/// event untouched.
#[tokio::test(flavor = "multi_thread")]
async fn a_notification_rule_only_changes_the_local_decision() {
    let _guard = serial();
    let plugins = tempfile::tempdir().expect("plugin root");
    let signer = key(7);
    let dir = write_plugin(
        plugins.path(),
        "quiet",
        &[Capability::ReadMessages],
        NOTIFY_FALSE,
        &signer,
        true,
    );

    let mut daemon_a = DaemonProcess::start_with_config(
        |data_dir, endpoint| {
            plugin_config(
                data_dir,
                endpoint,
                std::slice::from_ref(&dir),
                Some(&signer),
                &[Capability::ReadMessages],
                2_000,
            )
        },
        &[],
        false,
    );
    let mut daemon_b = DaemonProcess::start_with_config(
        |data_dir, endpoint| {
            format!(
                "data_dir = {:?}\nendpoint = {:?}\n",
                data_dir.display().to_string(),
                endpoint.to_string()
            )
        },
        &[],
        false,
    );
    let (client_a, author_a) = connect(&mut daemon_a).await;
    let (client_b, author_b) = connect(&mut daemon_b).await;

    let guild = create_guild(&client_a, "notification").await;
    let channel = general_channel(&client_a, guild).await;

    connect_guild(&client_a, guild, "/ip4/127.0.0.1/tcp/0", Vec::new()).await;
    let state_a = wait_for(SYNC_BUDGET, "A listening", || async {
        let state = expect(
            client_a.call(Op::ConnectionState { guild_id: guild }).await,
            |reply| match reply {
                Reply::Connection(state) => Some(state.clone()),
                _ => None,
            },
        );
        (!state.listen_addresses.is_empty()).then_some(state)
    })
    .await;
    let peer_a = state_a.peer_id.clone().expect("A peer id");
    let addr_a = state_a.listen_addresses[0].clone();

    let invite = expect(
        client_a
            .call(Op::CreateInvite {
                guild_id: guild,
                peers: vec![format!("{addr_a}/p2p/{peer_a}")],
                expires_in_secs: Some(3600),
            })
            .await,
        |reply| match reply {
            Reply::Invite(invite) => Some(invite.encode().expect("invite encoding")),
            _ => None,
        },
    );
    expect(
        client_b
            .call(Op::JoinGuild {
                invite,
                options: NetworkOptionsDto {
                    listen: vec!["/ip4/127.0.0.1/tcp/0".to_string()],
                    ..NetworkOptionsDto::default()
                },
            })
            .await,
        |reply| match reply {
            Reply::Guild(Some(guild)) => Some(guild.id),
            _ => None,
        },
    );
    let channel_b = general_channel(&client_b, guild).await;
    assert_eq!(channel, channel_b);
    wait_for(SYNC_BUDGET, "B listening", || async {
        let state = expect(
            client_b.call(Op::ConnectionState { guild_id: guild }).await,
            |reply| match reply {
                Reply::Connection(state) => Some(state.clone()),
                _ => None,
            },
        );
        (!state.listen_addresses.is_empty()).then_some(())
    })
    .await;
    wait_for(SYNC_BUDGET, "peers", || async {
        let state = expect(
            client_a.call(Op::ConnectionState { guild_id: guild }).await,
            |reply| match reply {
                Reply::Connection(state) => Some(state.clone()),
                _ => None,
            },
        );
        (!state.peers.is_empty()).then_some(())
    })
    .await;

    let mut events_a: broadcast::Receiver<DaemonEvent> = client_a.subscribe();

    let posted = expect(
        client_b
            .call(Op::PostMessageFull {
                guild_id: guild,
                channel_id: channel_b,
                body: "hello".to_string(),
                reply_to: None,
                mentions: vec![author_a],
            })
            .await,
        |reply| match reply {
            Reply::Event(event) => Some(event.id().expect("event id")),
            _ => None,
        },
    );

    // Wait until the event is stored on A, then give the notification rule
    // time to run. The rule answers immediately, so this is a small margin.
    let stored = wait_for(SYNC_BUDGET, "the event on A", || async {
        match client_a
            .call(Op::GetEvent {
                guild_id: guild,
                event_id: posted,
            })
            .await
        {
            Ok(Reply::OptionalEvent(Some(event))) => Some(event),
            _ => None,
        }
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;

    // No notification may have been emitted for this event.
    while let Ok(Ok(event)) = timeout(Duration::from_millis(100), events_a.recv()).await {
        if let DaemonEvent::Notification { event_id, .. } = event {
            assert_ne!(
                event_id, posted,
                "the notification rule must suppress this notification"
            );
        }
    }

    // The stored event is unchanged: the rule never edits or replaces it.
    assert_eq!(stored.body.author, author_b);
    assert_eq!(stored.body.kind.message_body(), Some("hello"));
    assert_eq!(stored.id().expect("event id"), posted);

    shutdown(&mut daemon_b, &client_b).await;
    shutdown(&mut daemon_a, &client_a).await;
}
