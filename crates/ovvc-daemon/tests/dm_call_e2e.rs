//! One-to-one direct-message calls across two real daemon processes.
//!
//! The two daemons share a commune, open the deterministic direct-message
//! guild, and A starts a call. The daemon must find or create the `call` voice
//! channel there, join it through the same path as `VoiceJoin`, and carry the
//! signed control frames over the real peer connection. The null audio backend
//! keeps the test hardware-free while still counting encoded packets.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test dm_call_e2e -- --test-threads=1
//! ```

#![allow(clippy::await_holding_lock)]

use std::time::{Duration, Instant};

use ovvc_control::VoiceSnapshot;
use ovvc_core::{AuthorId, ChannelId, ChannelKind, GuildId};
use ovvc_ipc::{DaemonClient, NetworkOptionsDto, Op, Reply, VoiceAudioStats};

const STARTUP: Duration = Duration::from_secs(15);
// Two real daemons share a commune and a direct guild over libp2p. The
// propagation waits below are generous because a loaded CI runner can take
// well over the ten seconds a developer sees locally.
const BUDGET: Duration = Duration::from_secs(90);
/// Tearing down several libp2p swarms is slower under Wine.
#[cfg(windows)]
const SHUTDOWN: Duration = Duration::from_secs(30);
#[cfg(not(windows))]
const SHUTDOWN: Duration = Duration::from_secs(10);
const TEST_TONE_HZ: &str = "440";

/// Serialize this binary's daemons and fail the test if one is left running.
fn serial() -> support::SerialGuard {
    support::serial()
}

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

impl DaemonProcess {
    fn start() -> Self {
        DaemonProcess::start_with_config(
            |data_dir, endpoint| {
                format!(
                    "data_dir = {:?}\nendpoint = {:?}\n\
                     [audio]\n\
                     backend = \"null\"\n\
                     sample_rate = 48000\n\
                     frame_ms = 20\n\
                     profile = \"voice-standard\"\n\
                     [media]\n\
                     transport = \"libp2p\"\n",
                    data_dir.display().to_string(),
                    endpoint.to_string()
                )
            },
            &["--audio-test-tone-hz", TEST_TONE_HZ],
            false,
        )
    }
}

fn expect<T>(result: Result<Reply, ovvc_ipc::IpcError>, want: impl Fn(&Reply) -> Option<T>) -> T {
    match result {
        Ok(reply) => want(&reply).unwrap_or_else(|| panic!("unexpected reply: {reply:?}")),
        Err(error) => panic!("daemon returned an error: {error:?}"),
    }
}

async fn connect_client(daemon: &mut DaemonProcess) -> DaemonClient {
    assert!(
        daemon.wait_for_socket(STARTUP).await,
        "daemon did not bind {}",
        daemon.endpoint()
    );
    let client = DaemonClient::new(daemon.endpoint().clone());
    client
        .wait_connected(STARTUP)
        .await
        .expect("daemon handshake");
    client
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

async fn create_channel(
    client: &DaemonClient,
    guild_id: GuildId,
    name: &str,
    kind: ChannelKind,
) -> ChannelId {
    expect(
        client
            .call(Op::CreateChannelIn {
                guild_id,
                name: name.to_string(),
                kind,
                parent: None,
            })
            .await,
        |reply| match reply {
            Reply::Channel(channel) => Some(channel.id),
            _ => None,
        },
    )
}

async fn author_id(client: &DaemonClient) -> AuthorId {
    expect(client.call(Op::Identity).await, |reply| match reply {
        Reply::Identity { author_id, .. } => Some(*author_id),
        _ => None,
    })
}

async fn connect(client: &DaemonClient, guild_id: GuildId, listen: &str, dial: Vec<String>) {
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

async fn connection(client: &DaemonClient, guild_id: GuildId) -> ovvc_ipc::ConnectionStateDto {
    expect(
        client.call(Op::ConnectionState { guild_id }).await,
        |reply| match reply {
            Reply::Connection(state) => Some(state.clone()),
            _ => None,
        },
    )
}

async fn wait_listening(client: &DaemonClient, guild_id: GuildId) {
    wait_for(BUDGET, "a listen address", || async {
        (!connection(client, guild_id)
            .await
            .listen_addresses
            .is_empty())
        .then_some(())
    })
    .await;
}

async fn wait_peers(client: &DaemonClient, guild_id: GuildId, want: usize) {
    wait_for(BUDGET, "peer connections", || async {
        (connection(client, guild_id).await.peers.len() >= want).then_some(())
    })
    .await;
}

async fn wait_members(client: &DaemonClient, guild_id: GuildId, want: usize) {
    wait_for(BUDGET, "the guild roster", || async {
        // The roster read can arrive before this node has imported its own
        // membership, which is a transient error rather than a failure.
        let count = match client.call(Op::ListMembers { guild_id }).await {
            Ok(Reply::Members(members)) => members.len(),
            _ => 0,
        };
        (count >= want).then_some(())
    })
    .await;
}

async fn voice_snapshot(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Option<VoiceSnapshot> {
    expect(
        client
            .call(Op::VoiceSnapshot {
                guild_id,
                channel_id,
            })
            .await,
        |reply| match reply {
            Reply::Voice(snapshot) => Some(snapshot.clone()),
            _ => None,
        },
    )
}

async fn voice_audio(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Option<VoiceAudioStats> {
    expect(
        client
            .call(Op::VoiceAudio {
                guild_id,
                channel_id,
            })
            .await,
        |reply| match reply {
            Reply::VoiceAudio(stats) => Some(stats.clone()),
            _ => None,
        },
    )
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

async fn shutdown(mut daemon: DaemonProcess, client: &DaemonClient) {
    expect(client.call(Op::ShutdownDaemon).await, |reply| {
        matches!(reply, Reply::Unit).then_some(())
    });
    assert!(
        daemon
            .wait_exit(SHUTDOWN)
            .await
            .expect("daemon exits after ShutdownDaemon")
            .success(),
        "daemon did not exit cleanly"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_direct_message_call_joins_both_sides_on_one_channel() {
    let _guard = serial();
    let mut daemon_a = DaemonProcess::start();
    let mut daemon_b = DaemonProcess::start();
    let client_a = connect_client(&mut daemon_a).await;
    let client_b = connect_client(&mut daemon_b).await;

    // Two daemons share one commune so a direct message has a context.
    let commune = create_guild(&client_a, "dm-call-lab").await;
    let _text = create_channel(&client_a, commune, "general", ChannelKind::Text).await;
    connect(&client_a, commune, "/ip4/127.0.0.1/tcp/0", Vec::new()).await;
    wait_listening(&client_a, commune).await;
    let state_a = connection(&client_a, commune).await;
    let peer_a = state_a.peer_id.clone().expect("A peer id");
    let addr_a = state_a.listen_addresses[0].clone();

    let invite = expect(
        client_a
            .call(Op::CreateInvite {
                guild_id: commune,
                peers: vec![format!("{addr_a}/p2p/{peer_a}")],
                expires_in_secs: Some(3600),
            })
            .await,
        |reply| match reply {
            Reply::Invite(invite) => Some(invite.encode().expect("invite encoding")),
            _ => None,
        },
    );
    let joined = expect(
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
    assert_eq!(joined, commune, "B joined a different commune");
    wait_listening(&client_b, commune).await;
    wait_peers(&client_a, commune, 1).await;
    wait_peers(&client_b, commune, 1).await;
    wait_members(&client_a, commune, 2).await;
    wait_members(&client_b, commune, 2).await;

    let author_a = author_id(&client_a).await;
    let author_b = author_id(&client_b).await;

    // A opens the direct conversation; the peer learns it from the commune
    // announcement before it can open its side.
    let dm = expect(
        client_a
            .call(Op::OpenDirectMessage {
                context: commune,
                peer: author_b,
            })
            .await,
        |reply| match reply {
            Reply::GuildCreated(guild) => Some(guild.clone()),
            _ => None,
        },
    );
    let dm_id = dm.id;
    wait_for(BUDGET, "B to learn the direct conversation", || async {
        let conversations = expect(
            client_b.call(Op::ListDirectMessages).await,
            |reply| match reply {
                Reply::DirectMessages(conversations) => Some(conversations.clone()),
                _ => None,
            },
        );
        conversations
            .iter()
            .any(|conversation| conversation.guild.id == dm_id)
            .then_some(())
    })
    .await;
    expect(
        client_b
            .call(Op::OpenDirectMessage {
                context: commune,
                peer: author_a,
            })
            .await,
        |reply| match reply {
            Reply::GuildCreated(guild) => Some(guild.id),
            _ => None,
        },
    );

    // A starts the call. The daemon must create the `call` voice channel in
    // the direct guild and join it.
    let (channel, started) = expect(
        client_a.call(Op::StartDmCall { guild_id: dm_id }).await,
        |reply| match reply {
            Reply::DmCall {
                channel_id,
                snapshot,
            } => Some((*channel_id, snapshot.clone())),
            _ => None,
        },
    );
    assert_eq!(started.channel_id, channel);
    assert!(
        started
            .members
            .iter()
            .any(|member| member.author == author_a),
        "A is not in its own direct call"
    );

    // The channel event has to reach B before it can join. Until B has
    // imported its membership the read is refused, so retry rather than fail.
    wait_for(BUDGET, "the direct call channel on B", || async {
        let channels = match client_b.call(Op::ChannelTree { guild_id: dm_id }).await {
            Ok(Reply::ChannelTree(tree)) => tree.channels.clone(),
            _ => Vec::new(),
        };
        channels
            .iter()
            .any(|candidate| candidate.id == channel && candidate.kind == ChannelKind::Voice)
            .then_some(())
    })
    .await;

    // A voice join checks the roster, so both sides must know the direct
    // guild's membership before B joins.
    wait_members(&client_a, dm_id, 2).await;
    wait_members(&client_b, dm_id, 2).await;
    expect(
        client_b
            .call(Op::VoiceJoin {
                guild_id: dm_id,
                channel_id: channel,
                muted: false,
                deafened: false,
                push_to_talk: false,
            })
            .await,
        |reply| matches!(reply, Reply::Voice(Some(_))).then_some(()),
    );

    let both = wait_for(BUDGET, "both members in the direct call", || async {
        let snapshot = voice_snapshot(&client_a, dm_id, channel).await;
        snapshot.filter(|snapshot| snapshot.members.len() == 2)
    })
    .await;
    assert_eq!(both.channel_id, channel);
    assert!(both.members.iter().any(|member| member.author == author_a));
    assert!(both.members.iter().any(|member| member.author == author_b));
    // B's own hub can lag A's by a control frame under load, so wait for it
    // rather than reading it once.
    wait_for(BUDGET, "B to see the two-member call", || async {
        voice_snapshot(&client_b, dm_id, channel)
            .await
            .filter(|snapshot| snapshot.members.len() == 2)
    })
    .await;

    // The call has a real audio service on both sides and the counters move.
    wait_for(BUDGET, "A's direct-call audio counters", || async {
        voice_audio(&client_a, dm_id, channel)
            .await
            .filter(|stats| stats.packets > 0)
    })
    .await;
    wait_for(BUDGET, "B's direct-call audio counters", || async {
        voice_audio(&client_b, dm_id, channel)
            .await
            .filter(|stats| stats.packets > 0)
    })
    .await;

    shutdown(daemon_a, &client_a).await;
    shutdown(daemon_b, &client_b).await;
}
