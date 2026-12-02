//! Audio over the custom UDP transport across two real daemon processes.
//!
//! This is the automated stand-in for a two-machine call: two
//! `ovvc-daemon` binaries, each with its own data directory, Unix socket and
//! libp2p node. Call media is configured for the custom UDP transport, so the
//! control session carries signed NAT candidates while the sealed Opus payload
//! crosses RTP over loopback.
//!
//! The daemons run the null audio backend with a synthetic 440 Hz tone, so a
//! playback counter with real energy proves the tone was encoded, written as
//! an RTP sample, received by the peer and decoded by its audio service.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test rtc_audio_e2e -- --test-threads=1
//! ```

#![cfg(unix)]
#![allow(clippy::await_holding_lock)]

use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ovvc_core::{AuthorId, ChannelId, ChannelKind, GuildId};
use ovvc_ipc::{DaemonClient, DaemonEvent, NetworkOptionsDto, Op, Reply, VoiceAudioStats};
use tokio::sync::broadcast;

const STARTUP: Duration = Duration::from_secs(15);
/// UDP candidate exchange and punch usually take a second; the budget leaves room for
/// ICE checks and the audio service's one-second stats cadence.
const BUDGET: Duration = Duration::from_secs(45);
const SHUTDOWN: Duration = Duration::from_secs(10);
/// The synthetic source's tone, in hertz, passed to the daemon explicitly.
const TEST_TONE_HZ: &str = "440";

static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

impl DaemonProcess {
    fn start() -> Self {
        DaemonProcess::start_with_config(
            |data_dir, socket| {
                format!(
                    "data_dir = {:?}\nsocket = {:?}\n\
                     [audio]\n\
                     backend = \"null\"\n\
                     sample_rate = 48000\n\
                     frame_ms = 20\n\
                     profile = \"voice-standard\"\n\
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
        if Instant::now() >= deadline {
            panic!("timed out after {budget:?} waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Wait for a `VoiceAudio` event that satisfies `accept`.
async fn wait_audio_event<F>(
    events: &mut broadcast::Receiver<DaemonEvent>,
    guild_id: GuildId,
    channel_id: ChannelId,
    what: &str,
    mut accept: F,
) -> VoiceAudioStats
where
    F: FnMut(&VoiceAudioStats) -> bool,
{
    let deadline = Instant::now() + BUDGET;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            panic!("timed out after {BUDGET:?} waiting for {what}");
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
            Err(_) => panic!("timed out after {BUDGET:?} waiting for {what}"),
        }
    }
}

/// Like [`wait_audio_event`], but dumps both daemons' stderr on timeout.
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

/// Two daemons negotiate WebRTC over the real control session, then carry the
/// synthetic 440 Hz tone as Opus on an RTP track in both directions.
#[tokio::test(flavor = "multi_thread")]
async fn udp_audio_crosses_two_real_daemons() {
    let _guard = serial();
    let mut daemon_a = DaemonProcess::start();
    let mut daemon_b = DaemonProcess::start();
    let client_a = connect_client(&mut daemon_a).await;
    let client_b = connect_client(&mut daemon_b).await;

    // Subscribe before any call exists so the first stats event is seen.
    let mut events_a = client_a.subscribe();
    let mut events_b = client_b.subscribe();

    // (a) A owns the guild and the voice channel; B joins over an invite.
    let guild_id = create_guild(&client_a, "rtc-audio-lab").await;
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

    // (c) Real Opus crossed an RTP track. `played`, `peak` and `rms` can only
    // be non-zero once the remote tone was decoded, and the stats must name
    // the WebRTC transport.
    for (label, events) in [("A", &mut events_a), ("B", &mut events_b)] {
        let captured = wait_audio_event(
            events,
            guild_id,
            voice_channel,
            &format!("{label}'s engine to capture and encode sealed audio"),
            |stats| {
                stats.backend == "null"
                    && stats.captured > 0
                    && stats.packets > 0
                    && stats.e2ee
                    && stats.epoch >= 1
            },
        )
        .await;
        assert_eq!(captured.backend, "null", "{label} opened the wrong backend");
        assert_eq!(
            captured.transport, "udp",
            "{label} reported the wrong media transport"
        );
        assert!(
            captured.e2ee,
            "{label} reported plaintext media: {captured:?}"
        );
        assert!(
            captured.epoch >= 1,
            "{label} reported no media key epoch: {captured:?}"
        );

        let played = wait_audio_event_dump(
            events,
            guild_id,
            voice_channel,
            &format!("{label} to play decoded RTP audio"),
            &mut daemon_a,
            &mut daemon_b,
            |stats| {
                stats.transport == "udp"
                    && stats.e2ee
                    && stats.epoch >= 1
                    && stats.played > 0
                    && stats.peak > 0
                    && stats.rms > 100.0
            },
        )
        .await;
        assert!(
            played.played > 0 && played.peak > 0 && played.rms > 100.0,
            "{label} never decoded the peer tone over RTP with real energy: {played:?}"
        );
        assert!(
            played.e2ee && played.epoch >= 1,
            "{label} played media without reporting E2EE: {played:?}"
        );
    }

    // Mute, deafen and undeafen behaviour is transport-independent and is
    // covered by the dedicated voice and RTC audio tests; this test proves the
    // custom UDP path itself carries Opus both ways with real energy.

    // (f) B leaves; A's media peer is closed and its snapshot loses B.
    voice_leave(&client_b, guild_id, voice_channel).await;
    wait_for(BUDGET, "B to leave A's call snapshot", || async {
        let snapshot = voice_snapshot(&client_a, guild_id, voice_channel).await?;
        (voice_member(&snapshot, author_a).is_some() && voice_member(&snapshot, author_b).is_none())
            .then_some(())
    })
    .await;
    wait_for(BUDGET, "A's call peer count to drop", || async {
        let stats = audio_stats(&client_a, guild_id, voice_channel).await?;
        (stats.peers == 0).then_some(stats.peers)
    })
    .await;

    // (g) A leaves; the call, its audio service and its media transport are gone.
    voice_leave(&client_a, guild_id, voice_channel).await;
    wait_for(BUDGET, "A's call to disappear", || async {
        voice_snapshot(&client_a, guild_id, voice_channel)
            .await
            .is_none()
            .then_some(())
    })
    .await;
    wait_for(BUDGET, "A's audio service to stop", || async {
        audio_stats(&client_a, guild_id, voice_channel)
            .await
            .is_none()
            .then_some(())
    })
    .await;

    shutdown(daemon_b, &client_b).await;
    shutdown(daemon_a, &client_a).await;
}
