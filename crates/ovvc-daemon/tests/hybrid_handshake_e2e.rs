//! The hybrid media handshake across real daemon processes.
//!
//! Two and three `ovvc-daemon` binaries run the null audio backend and the
//! libp2p transport, so no microphone or capture device is opened. The tests
//! assert the public IPC contract: the call reports the X-Wing schedule, every
//! media peer's confirmation has verified, and a rejoin requires a new
//! confirmation.
//!
//! The refusal path itself (media cannot be sealed or opened before the tag
//! verifies) is proven where it lives: the crypto keyring tests and the
//! two-peer loopback test in `ovvc-rtc`.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test hybrid_handshake_e2e -- --test-threads=1
//! ```

#![cfg(unix)]

use std::time::{Duration, Instant};

use ovvc_control::{MediaKeySchedule, VoiceAudioStats, VoiceSnapshot};
use ovvc_core::{AuthorId, ChannelId, ChannelKind, GuildId};
use ovvc_ipc::{DaemonClient, NetworkOptionsDto, Op, Reply};

const STARTUP: Duration = Duration::from_secs(15);
const BUDGET: Duration = Duration::from_secs(45);
const SHUTDOWN: Duration = Duration::from_secs(10);
const TEST_TONE_HZ: &str = "440";

const DIRECT_CONFIG: &str = r#"version = 2

[audio]
backend = "null"
sample_rate = 48000
frame_ms = 20
profile = "voice-standard"

[media]
transport = "libp2p"
"#;

const STAR_CONFIG: &str = r#"version = 2

[audio]
backend = "null"
sample_rate = 48000
frame_ms = 20
profile = "voice-standard"

[media]
transport = "libp2p"

[policy.media]
call_scope = "star"

[policy.media.hub]
mode = "elected"
trust = "trusted"
allow_mixing = true
allow_video_forwarding = true
min_trust_tier = 0
"#;

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

impl DaemonProcess {
    fn start(config: &'static str) -> Self {
        DaemonProcess::start_with_config(
            move |_, _| config.to_string(),
            &["--audio-test-tone-hz", TEST_TONE_HZ],
            true,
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
        daemon.socket().display()
    );
    let client = DaemonClient::new(daemon.socket());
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

async fn create_voice_channel(client: &DaemonClient, guild_id: GuildId, name: &str) -> ChannelId {
    expect(
        client
            .call(Op::CreateChannelIn {
                guild_id,
                name: name.to_string(),
                kind: ChannelKind::Voice,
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

async fn connect(client: &DaemonClient, guild_id: GuildId, listen: &str) {
    expect(
        client
            .call(Op::Connect {
                guild_id,
                options: NetworkOptionsDto {
                    listen: vec![listen.to_string()],
                    ..NetworkOptionsDto::default()
                },
            })
            .await,
        |reply| matches!(reply, Reply::Unit).then_some(()),
    );
}

async fn wait_listening(client: &DaemonClient, guild_id: GuildId) -> (String, String) {
    wait_for(BUDGET, "a listen address", || async {
        let state = expect(
            client.call(Op::ConnectionState { guild_id }).await,
            |reply| match reply {
                Reply::Connection(state) => Some(state.clone()),
                _ => None,
            },
        );
        match (
            state.peer_id.clone(),
            state.listen_addresses.first().cloned(),
        ) {
            (Some(peer), Some(addr)) => Some((peer, addr)),
            _ => None,
        }
    })
    .await
}

async fn wait_peers(client: &DaemonClient, guild_id: GuildId, want: usize) {
    wait_for(BUDGET, "peer connections", || async {
        let state = expect(
            client.call(Op::ConnectionState { guild_id }).await,
            |reply| match reply {
                Reply::Connection(state) => Some(state.clone()),
                _ => None,
            },
        );
        (state.peers.len() >= want).then_some(())
    })
    .await;
}

async fn wait_members(client: &DaemonClient, guild_id: GuildId, want: usize) -> Vec<AuthorId> {
    wait_for(BUDGET, "the guild roster", || async {
        let members = expect(
            client.call(Op::ListMembers { guild_id }).await,
            |reply| match reply {
                Reply::Members(members) => Some(members.clone()),
                _ => None,
            },
        );
        (members.len() >= want).then_some(members.iter().map(|member| member.author).collect())
    })
    .await
}

async fn join_voice(client: &DaemonClient, guild_id: GuildId, channel_id: ChannelId) {
    expect(
        client
            .call(Op::VoiceJoin {
                guild_id,
                channel_id,
                muted: false,
                deafened: false,
                push_to_talk: false,
            })
            .await,
        |reply| matches!(reply, Reply::Voice(Some(_))).then_some(()),
    );
}

async fn voice_leave(client: &DaemonClient, guild_id: GuildId, channel_id: ChannelId) {
    expect(
        client
            .call(Op::VoiceLeave {
                guild_id,
                channel_id,
            })
            .await,
        |reply| matches!(reply, Reply::Voice(_)).then_some(()),
    );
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

async fn audio_stats(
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
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Wait until the local engine reports the X-Wing schedule and every media
/// peer has confirmed, with captured media actually flowing.
///
/// A lone member has no media peer, so `key_confirmed` is vacuously true.
/// Requiring a non-empty topology keeps that empty-call case from passing as
/// a completed handshake.
async fn wait_confirmed(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
    label: &str,
) -> VoiceAudioStats {
    let local = author_id(client).await;
    wait_for(
        BUDGET,
        &format!("{label} to confirm the hybrid media key"),
        || async move {
            let snapshot = voice_snapshot(client, guild_id, channel_id).await?;
            if !snapshot.members.iter().any(|member| member.author != local) {
                return None;
            }
            let stats = audio_stats(client, guild_id, channel_id).await?;
            (stats.backend == "null"
                && stats.media_key_schedule == MediaKeySchedule::XWingV2
                && stats.key_confirmed
                && stats.captured > 0
                && stats.packets > 0)
                .then_some(stats)
        },
    )
    .await
}

/// A commune and channel shared by two daemons, joined to voice.
struct Pair {
    daemons: [Option<DaemonProcess>; 2],
    clients: [DaemonClient; 2],
    guild_id: GuildId,
    channel_id: ChannelId,
    authors: [AuthorId; 2],
}

impl Pair {
    async fn shutdown(mut self) {
        for index in 0..2 {
            if let Some(mut daemon) = self.daemons[index].take() {
                expect(
                    self.clients[index].call(Op::ShutdownDaemon).await,
                    |reply| matches!(reply, Reply::Unit).then_some(()),
                );
                assert!(
                    daemon.wait_exit(SHUTDOWN).await.is_some(),
                    "daemon {index} did not exit after ShutdownDaemon"
                );
            }
        }
    }
}

async fn start_pair() -> Pair {
    let mut daemon_a = DaemonProcess::start(DIRECT_CONFIG);
    let mut daemon_b = DaemonProcess::start(DIRECT_CONFIG);
    let client_a = connect_client(&mut daemon_a).await;
    let client_b = connect_client(&mut daemon_b).await;

    let guild_id = create_guild(&client_a, "hybrid-direct").await;
    let channel_id = create_voice_channel(&client_a, guild_id, "standup").await;

    connect(&client_a, guild_id, "/ip4/127.0.0.1/tcp/0").await;
    let (peer_a, addr_a) = wait_listening(&client_a, guild_id).await;
    let invite = expect(
        client_a
            .call(Op::CreateInvite {
                guild_id,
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
        |reply| matches!(reply, Reply::Guild(Some(_))).then_some(()),
    );
    wait_listening(&client_b, guild_id).await;
    wait_peers(&client_a, guild_id, 1).await;
    wait_peers(&client_b, guild_id, 1).await;
    let authors = [author_id(&client_a).await, author_id(&client_b).await];
    let members = wait_members(&client_a, guild_id, 2).await;
    for author in authors {
        assert!(
            members.contains(&author),
            "the roster is missing {author:?}: {members:?}"
        );
    }

    join_voice(&client_a, guild_id, channel_id).await;
    join_voice(&client_b, guild_id, channel_id).await;

    Pair {
        daemons: [Some(daemon_a), Some(daemon_b)],
        clients: [client_a, client_b],
        guild_id,
        channel_id,
        authors,
    }
}

#[tokio::test]
async fn a_direct_pair_confirms_the_hybrid_key_before_carries_media() {
    let pair = start_pair().await;
    let [client_a, client_b] = &pair.clients;
    let a = wait_confirmed(client_a, pair.guild_id, pair.channel_id, "A").await;
    let b = wait_confirmed(client_b, pair.guild_id, pair.channel_id, "B").await;

    for (stats, label) in [(&a, "A"), (&b, "B")] {
        assert_eq!(
            stats.media_key_schedule.name(),
            "x-wing",
            "{label} did not name the hybrid schedule: {stats:?}"
        );
        assert!(stats.key_confirmed, "{label} reported an unconfirmed key");
        assert!(stats.e2ee, "{label} lost E2EE");
        assert!(stats.epoch >= 1, "{label} has no key epoch");
    }

    // Two members take the direct-pair rule, so each is the other's only
    // media peer and each confirmation covers the whole call.
    let snapshot = voice_snapshot(client_a, pair.guild_id, pair.channel_id)
        .await
        .expect("voice snapshot");
    assert_eq!(
        snapshot.members.len(),
        2,
        "the call should hold two members"
    );
    let others: Vec<AuthorId> = snapshot
        .members
        .iter()
        .map(|member| member.author)
        .filter(|author| *author != pair.authors[0])
        .collect();
    assert_eq!(
        others,
        vec![pair.authors[1]],
        "the direct pair should name exactly one media peer"
    );

    pair.shutdown().await;
}

#[tokio::test]
async fn a_star_confirms_the_hub_and_every_leaf() {
    let mut daemon_a = DaemonProcess::start(STAR_CONFIG);
    let mut daemon_b = DaemonProcess::start(STAR_CONFIG);
    let mut daemon_c = DaemonProcess::start(STAR_CONFIG);
    let client_a = connect_client(&mut daemon_a).await;
    let client_b = connect_client(&mut daemon_b).await;
    let client_c = connect_client(&mut daemon_c).await;
    let clients = [client_a, client_b, client_c];

    let guild_id = create_guild(&clients[0], "hybrid-star").await;
    let channel_id = create_voice_channel(&clients[0], guild_id, "standup").await;

    connect(&clients[0], guild_id, "/ip4/127.0.0.1/tcp/0").await;
    let (peer_a, addr_a) = wait_listening(&clients[0], guild_id).await;
    let invite_a = expect(
        clients[0]
            .call(Op::CreateInvite {
                guild_id,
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
        clients[1]
            .call(Op::JoinGuild {
                invite: invite_a,
                options: NetworkOptionsDto {
                    listen: vec!["/ip4/127.0.0.1/tcp/0".to_string()],
                    ..NetworkOptionsDto::default()
                },
            })
            .await,
        |reply| matches!(reply, Reply::Guild(Some(_))).then_some(()),
    );
    let (peer_b, addr_b) = wait_listening(&clients[1], guild_id).await;
    wait_peers(&clients[0], guild_id, 1).await;
    wait_peers(&clients[1], guild_id, 1).await;
    wait_members(&clients[0], guild_id, 2).await;

    let invite_ab = expect(
        clients[0]
            .call(Op::CreateInvite {
                guild_id,
                peers: vec![
                    format!("{addr_a}/p2p/{peer_a}"),
                    format!("{addr_b}/p2p/{peer_b}"),
                ],
                expires_in_secs: Some(3600),
            })
            .await,
        |reply| match reply {
            Reply::Invite(invite) => Some(invite.encode().expect("invite encoding")),
            _ => None,
        },
    );
    expect(
        clients[2]
            .call(Op::JoinGuild {
                invite: invite_ab,
                options: NetworkOptionsDto {
                    listen: vec!["/ip4/127.0.0.1/tcp/0".to_string()],
                    ..NetworkOptionsDto::default()
                },
            })
            .await,
        |reply| matches!(reply, Reply::Guild(Some(_))).then_some(()),
    );
    for client in &clients {
        wait_members(client, guild_id, 3).await;
    }

    for client in &clients {
        join_voice(client, guild_id, channel_id).await;
    }

    let stats = [
        wait_confirmed(&clients[0], guild_id, channel_id, "A").await,
        wait_confirmed(&clients[1], guild_id, channel_id, "B").await,
        wait_confirmed(&clients[2], guild_id, channel_id, "C").await,
    ];
    for (index, stats) in stats.iter().enumerate() {
        assert_eq!(
            stats.media_key_schedule,
            MediaKeySchedule::XWingV2,
            "daemon {index} did not report the hybrid schedule: {stats:?}"
        );
        assert!(
            stats.key_confirmed,
            "daemon {index} has an unconfirmed peer key: {stats:?}"
        );
    }

    let snapshot = voice_snapshot(&clients[0], guild_id, channel_id)
        .await
        .expect("voice snapshot");
    let hub = snapshot.hub.expect("the star should elect a hub");
    let leaves: Vec<AuthorId> = snapshot
        .members
        .iter()
        .map(|member| member.author)
        .filter(|author| *author != hub)
        .collect();
    for leaf in &leaves {
        assert_eq!(
            snapshot.topology.neighbours(*leaf),
            vec![hub],
            "leaf {leaf:?} should confirm against the hub only"
        );
    }
    let mut hub_peers = snapshot.topology.neighbours(hub);
    hub_peers.sort();
    let mut sorted_leaves = leaves.clone();
    sorted_leaves.sort();
    assert_eq!(
        hub_peers, sorted_leaves,
        "the hub should confirm against every leaf"
    );

    for client in &clients {
        expect(client.call(Op::ShutdownDaemon).await, |reply| {
            matches!(reply, Reply::Unit).then_some(())
        });
    }
    for (index, mut daemon) in [daemon_a, daemon_b, daemon_c].into_iter().enumerate() {
        assert!(
            daemon.wait_exit(SHUTDOWN).await.is_some(),
            "daemon {index} did not exit after ShutdownDaemon"
        );
    }
}

#[tokio::test]
async fn a_rejoin_requires_a_new_confirmation() {
    let pair = start_pair().await;
    let [client_a, client_b] = &pair.clients;
    let before = wait_confirmed(client_a, pair.guild_id, pair.channel_id, "A").await;

    voice_leave(client_b, pair.guild_id, pair.channel_id).await;
    // Wait for A to see the roster shrink, so the rejoin cannot race the
    // leave and appear as one continuous handshake.
    wait_for(BUDGET, "B to leave the call", || async {
        let snapshot = voice_snapshot(client_a, pair.guild_id, pair.channel_id).await?;
        (snapshot.members.len() == 1).then_some(())
    })
    .await;

    join_voice(client_b, pair.guild_id, pair.channel_id).await;
    let after = wait_for(BUDGET, "A to reconfirm the rejoined peer", || async {
        let snapshot = voice_snapshot(client_a, pair.guild_id, pair.channel_id).await?;
        let stats = audio_stats(client_a, pair.guild_id, pair.channel_id).await?;
        (snapshot.members.len() == 2
            && stats.key_confirmed
            && stats.media_key_schedule == MediaKeySchedule::XWingV2
            && stats.epoch > before.epoch)
            .then_some(stats)
    })
    .await;

    assert!(
        after.epoch > before.epoch,
        "the rejoin should rotate the key epoch: before={} after={}",
        before.epoch,
        after.epoch
    );
    assert!(
        after.key_confirmed,
        "the rejoined peer should be confirmed again: {after:?}"
    );

    pair.shutdown().await;
}
