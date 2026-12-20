//! A low-profile sender across two real daemon processes.
//!
//! Daemon A is configured with `voice-low` as its ceiling, so its microphone
//! encoder starts on the narrowband 6 kbps Opus tier. Daemon B runs the
//! standard tier and must decode A's narrowband packets at 48 kHz and report
//! the downlink profile it actually heard, which it reads from the Opus TOC.
//!
//! This is the automated stand-in for a two-machine call on the custom UDP
//! transport. Both daemons run the null audio backend with the synthetic
//! 440 Hz tone, so a non-zero `played` counter proves the tone was encoded at
//! the low profile, carried as an RTP sample, received and decoded by the
//! peer.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test voice_low_e2e
//! ```
//!
//! The test holds [`support::serial`], so the default harness thread count is
//! safe even though this binary is part of the timing-sensitive voice set.

#![cfg(unix)]
#![allow(clippy::await_holding_lock)]

use std::time::{Duration, Instant};

use ovvc_core::{AuthorId, ChannelId, ChannelKind, GuildId};
use ovvc_ipc::{DaemonClient, DaemonEvent, NetworkOptionsDto, Op, Reply, VoiceAudioStats};
use ovvc_media::VoiceProfile;
use tokio::sync::broadcast;

const STARTUP: Duration = Duration::from_secs(15);
/// UDP candidate exchange and punch usually take a second; the budget leaves
/// room for ICE checks and the audio service's one-second stats cadence.
const BUDGET: Duration = Duration::from_secs(45);
const SHUTDOWN: Duration = Duration::from_secs(10);
/// The synthetic source's tone, in hertz, passed to the daemon explicitly.
const TEST_TONE_HZ: &str = "440";

/// Serialize this binary's daemons and fail the test if one is left running.
fn serial() -> support::SerialGuard {
    support::serial()
}

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

impl DaemonProcess {
    fn start(profile: &str) -> Self {
        DaemonProcess::start_with_config(
            |data_dir, socket| {
                format!(
                    "data_dir = {:?}\nsocket = {:?}\n\
                     [audio]\n\
                     backend = \"null\"\n\
                     sample_rate = 48000\n\
                     frame_ms = 20\n\
                     profile = \"{profile}\"\n\
                     [media]\n\
                     transport = \"udp\"\n\
                     ice_servers = []\n\
                     force_relay = false\n\
                     allow_loopback_candidates = true\n\
                     allow_lan_candidates = true\n",
                    data_dir.display().to_string(),
                    socket.display().to_string()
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

async fn wait_listening(client: &DaemonClient, guild_id: GuildId) -> ovvc_ipc::ConnectionStateDto {
    wait_for(BUDGET, "a listen address", || async {
        let state = connection(client, guild_id).await;
        (!state.listen_addresses.is_empty()).then_some(state)
    })
    .await
}

async fn wait_peers(
    client: &DaemonClient,
    guild_id: GuildId,
    want: usize,
) -> ovvc_ipc::ConnectionStateDto {
    wait_for(BUDGET, "peer connections", || async {
        let state = connection(client, guild_id).await;
        (state.peers.len() >= want).then_some(state)
    })
    .await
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

async fn members(client: &DaemonClient, guild_id: GuildId) -> Vec<AuthorId> {
    expect(
        client.call(Op::ListMembers { guild_id }).await,
        |reply| match reply {
            Reply::Members(members) => Some(members.iter().map(|member| member.author).collect()),
            _ => None,
        },
    )
}

async fn wait_members(client: &DaemonClient, guild_id: GuildId, want: usize) -> Vec<AuthorId> {
    wait_for(BUDGET, "the guild roster", || async {
        let members = members(client, guild_id).await;
        (members.len() >= want).then_some(members)
    })
    .await
}

async fn voice_snapshot(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> Option<ovvc_control::VoiceSnapshot> {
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

async fn voice_join(client: &DaemonClient, guild_id: GuildId, channel_id: ChannelId) {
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
            panic!("timed out after {budget:?} waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait for a `VoiceAudio` event that satisfies `accept`, dumping both
/// daemons' stderr on timeout so a startup failure is visible.
async fn wait_audio_event_dump<F>(
    events: &mut broadcast::Receiver<DaemonEvent>,
    guild_id: GuildId,
    channel_id: ChannelId,
    what: &str,
    daemon_a: &mut DaemonProcess,
    daemon_b: &mut DaemonProcess,
    mut accept: F,
) -> VoiceAudioStats
where
    F: FnMut(&VoiceAudioStats) -> bool,
{
    let deadline = Instant::now() + BUDGET;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            daemon_a.kill();
            daemon_b.kill();
            panic!(
                "timed out after {BUDGET:?} waiting for {what}\nA stderr:\n{}\nB stderr:\n{}",
                daemon_a.stderr(),
                daemon_b.stderr()
            );
        }
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(DaemonEvent::VoiceAudio {
                guild_id: event_guild,
                channel_id: event_channel,
                stats,
            })) if event_guild == guild_id && event_channel == channel_id => {
                if accept(&stats) {
                    return stats;
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => {}
            Ok(Err(error)) => panic!("event stream closed while waiting for {what}: {error}"),
            Err(_) => {
                daemon_a.kill();
                daemon_b.kill();
                panic!(
                    "timed out after {BUDGET:?} waiting for {what}\nA stderr:\n{}\nB stderr:\n{}",
                    daemon_a.stderr(),
                    daemon_b.stderr()
                );
            }
        }
    }
}

fn voice_member(
    snapshot: &ovvc_control::VoiceSnapshot,
    author: AuthorId,
) -> Option<&ovvc_control::VoiceMember> {
    snapshot
        .members
        .iter()
        .find(|member| member.author == author)
}

async fn shutdown(mut daemon: DaemonProcess, client: &DaemonClient) {
    expect(client.call(Op::ShutdownDaemon).await, |reply| {
        matches!(reply, Reply::Unit).then_some(())
    });
    assert!(
        daemon.wait_exit(SHUTDOWN).await.is_some(),
        "daemon did not exit after ShutdownDaemon"
    );
}

/// A `voice-low` sender crosses a real two-daemon call and the peer decodes
/// narrowband Opus at 48 kHz without errors.
#[tokio::test(flavor = "multi_thread")]
async fn a_low_profile_sender_crosses_two_real_daemons() {
    let _guard = serial();
    let mut daemon_a = DaemonProcess::start("voice-low");
    let mut daemon_b = DaemonProcess::start("voice-standard");
    let client_a = connect_client(&mut daemon_a).await;
    let client_b = connect_client(&mut daemon_b).await;

    // Subscribe before any call exists so the first stats event is seen.
    let mut events_a = client_a.subscribe();
    let mut events_b = client_b.subscribe();

    // (a) A owns the guild and the voice channel; B joins over an invite.
    let guild_id = create_guild(&client_a, "voice-low-lab").await;
    let voice_channel = create_channel(&client_a, guild_id, "standup", ChannelKind::Voice).await;

    connect(&client_a, guild_id, "/ip4/127.0.0.1/tcp/0", Vec::new()).await;
    let state_a = wait_listening(&client_a, guild_id).await;
    let peer_a = state_a.peer_id.clone().expect("A peer id");
    let addr_a = state_a.listen_addresses[0].clone();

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
    assert_eq!(joined, guild_id, "B joined a different guild");
    wait_listening(&client_b, guild_id).await;
    wait_peers(&client_a, guild_id, 1).await;
    wait_peers(&client_b, guild_id, 1).await;

    let author_a = author_id(&client_a).await;
    let author_b = author_id(&client_b).await;
    assert_ne!(author_a, author_b, "two daemons share an identity");
    wait_members(&client_a, guild_id, 2).await;
    wait_members(&client_b, guild_id, 2).await;

    // (b) Both join the call. The lower author offers and both managers dial
    // each other's loopback candidate through the control session.
    voice_join(&client_a, guild_id, voice_channel).await;
    voice_join(&client_b, guild_id, voice_channel).await;
    for (label, client, author) in [("A", &client_a, author_a), ("B", &client_b, author_b)] {
        wait_for(
            BUDGET,
            &format!("{label} to see both call members"),
            || async {
                voice_snapshot(client, guild_id, voice_channel)
                    .await
                    .filter(|snapshot| {
                        snapshot.members.len() == 2 && voice_member(snapshot, author).is_some()
                    })
            },
        )
        .await;
    }

    // (c) A's ceiling is voice-low, so its microphone encoder starts on the
    // narrowband tier and reports it in its own stats.
    let a_low = wait_audio_event_dump(
        &mut events_a,
        guild_id,
        voice_channel,
        "A to report the low profile",
        &mut daemon_a,
        &mut daemon_b,
        |stats| stats.profile == VoiceProfile::Low && stats.captured > 0 && stats.packets > 0,
    )
    .await;
    assert_eq!(
        a_low.profile,
        VoiceProfile::Low,
        "A did not start on the configured low ceiling: {a_low:?}"
    );

    // (d) B hears the narrowband packets, decodes them at 48 kHz without error
    // and names the profile it actually received from the Opus TOC.
    let b_hears = wait_audio_event_dump(
        &mut events_b,
        guild_id,
        voice_channel,
        "B to hear the low-profile downlink",
        &mut daemon_a,
        &mut daemon_b,
        |stats| {
            stats.downlink_profile == Some(VoiceProfile::Low)
                && stats.played > 0
                && stats.decode_errors == 0
        },
    )
    .await;
    assert_eq!(
        b_hears.downlink_profile,
        Some(VoiceProfile::Low),
        "B did not report the low downlink profile: {b_hears:?}"
    );
    assert_eq!(
        b_hears.decode_errors, 0,
        "B rejected narrowband payloads: {b_hears:?}"
    );
    assert!(
        b_hears.played > 0,
        "B never played the decoded tone: {b_hears:?}"
    );
    assert_eq!(
        b_hears.profile,
        VoiceProfile::Standard,
        "B's own uplink should stay at its ceiling: {b_hears:?}"
    );

    // (e) Stop both daemons cleanly.
    shutdown(daemon_b, &client_b).await;
    shutdown(daemon_a, &client_a).await;
}
