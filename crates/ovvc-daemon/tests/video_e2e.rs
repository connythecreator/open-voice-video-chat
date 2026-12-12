//! A local camera capture through the real daemon video service.
//!
//! This is the hardware counterpart to the standalone video probe: one real
//! daemon process, a null audio backend, a camera source opened by the daemon,
//! the encoded frame delivered on the IPC event stream, and a decoder proving
//! the payload is a valid VP9 access unit. It needs `/dev/video0` and a daemon
//! built with `--features v4l2`; without the feature the file compiles to no
//! tests.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test video_e2e --features v4l2 -- --test-threads=1
//! ```

#![cfg(all(unix, feature = "v4l2"))]
#![allow(clippy::await_holding_lock)]

use std::time::{Duration, Instant};

use ovvc_core::{AuthorId, ChannelId, ChannelKind, GuildId};
use ovvc_ipc::{DaemonClient, DaemonEvent, NetworkOptionsDto, Op, Reply, VideoSourceKind};
use ovvc_video::{DecoderPixelFormat, DecoderSettings, EncodedUnit, VideoDecoder};

const STARTUP: Duration = Duration::from_secs(15);
const BUDGET: Duration = Duration::from_secs(30);
const SHUTDOWN: Duration = Duration::from_secs(10);
const FRAME_BUDGET: Duration = Duration::from_secs(30);

/// Serialize this binary's daemons and fail the test if one is left running.
fn serial() -> support::SerialGuard {
    support::serial()
}

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

impl DaemonProcess {
    fn start_video() -> Self {
        Self::start_video_on("libp2p")
    }

    fn start_video_rtc() -> Self {
        Self::start_video_on("webrtc")
    }

    fn start_video_udp() -> Self {
        Self::start_video_on("udp")
    }

    fn start_video_on(transport: &str) -> Self {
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
                     transport = {:?}\n",
                    data_dir.display().to_string(),
                    socket.display().to_string(),
                    transport
                )
            },
            &[],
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

/// Start the camera, or return `false` when this daemon build has no camera
/// backend. A workspace build can enable `v4l2` through feature unification
/// while the spawned daemon is a lean binary; the test skips rather than
/// failing for a missing optional backend.
async fn start_camera(client: &DaemonClient, guild_id: GuildId, channel_id: ChannelId) -> bool {
    match client
        .call(Op::StartVideo {
            guild_id,
            channel_id,
            source: VideoSourceKind::Camera,
        })
        .await
    {
        Ok(Reply::Unit) => true,
        Err(error)
            if error.kind == ovvc_ipc::ErrorKind::Unsupported
                && error.message.contains("no camera backend") =>
        {
            eprintln!("skipping: the daemon has no camera backend");
            false
        }
        Ok(reply) => panic!("unexpected reply: {reply:?}"),
        Err(error) => panic!("start camera: {error:?}"),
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
                muted: true,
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

async fn shutdown(mut daemon: DaemonProcess, client: &DaemonClient) {
    expect(client.call(Op::ShutdownDaemon).await, |reply| {
        matches!(reply, Reply::Unit).then_some(())
    });
    assert!(
        daemon.wait_exit(SHUTDOWN).await.is_some(),
        "daemon did not exit after ShutdownDaemon"
    );
}

#[tokio::test]
async fn a_camera_frame_reaches_ipc_and_decodes() {
    if !cfg!(all(target_os = "linux", feature = "v4l2")) {
        eprintln!("skipping: the daemon was built without the v4l2 feature");
        return;
    }
    if !std::path::Path::new("/dev/video0").exists() {
        eprintln!("skipping: no /dev/video0");
        return;
    }
    if std::env::var_os("OVVC_TEST_CAMERA").is_none() {
        eprintln!("skipping: set OVVC_TEST_CAMERA=1 to open a real camera");
        return;
    }
    let _serial = serial();
    let mut daemon = DaemonProcess::start_video();
    let client = connect_client(&mut daemon).await;
    let mut events = client.subscribe();
    let guild = create_guild(&client, "video").await;
    let channel = create_voice_channel(&client, guild, "standup").await;
    expect(
        client
            .call(Op::VoiceJoin {
                guild_id: guild,
                channel_id: channel,
                muted: true,
                deafened: false,
                push_to_talk: false,
            })
            .await,
        |reply| matches!(reply, Reply::Voice(_)).then_some(()),
    );
    if !start_camera(&client, guild, channel).await {
        return;
    }

    let deadline = Instant::now() + FRAME_BUDGET;
    let (width, height, payload) = loop {
        match tokio::time::timeout_at(deadline.into(), events.recv()).await {
            Ok(Ok(DaemonEvent::VideoFrame {
                guild_id,
                channel_id,
                width,
                height,
                keyframe: true,
                payload,
                ..
            })) if guild_id == guild && channel_id == channel => break (width, height, payload),
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("event stream closed: {error}"),
            Err(_) => panic!("no camera video frame arrived within {FRAME_BUDGET:?}"),
        }
    };

    let mut decoder = VideoDecoder::new(DecoderSettings {
        width,
        height,
        pixel_format: DecoderPixelFormat::Rgba,
        ..DecoderSettings::default()
    })
    .expect("decoder");
    let mut decoded = decoder
        .push(EncodedUnit {
            timestamp_us: 0,
            keyframe: true,
            payload,
        })
        .expect("decode")
        .len();
    decoded += decoder.flush().expect("flush").len();
    assert!(decoded > 0, "the daemon's frame did not decode");

    expect(
        client
            .call(Op::StopVideo {
                guild_id: guild,
                channel_id: channel,
            })
            .await,
        |reply| matches!(reply, Reply::Unit).then_some(()),
    );
    expect(
        client
            .call(Op::VoiceLeave {
                guild_id: guild,
                channel_id: channel,
            })
            .await,
        |reply| matches!(reply, Reply::Voice(_)).then_some(()),
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_camera_frame_crosses_two_daemons() {
    camera_frame_crosses_two_daemons(DaemonProcess::start_video).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_camera_frame_crosses_two_daemons_over_rtc() {
    camera_frame_crosses_two_daemons(DaemonProcess::start_video_rtc).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_camera_frame_crosses_two_daemons_over_udp() {
    camera_frame_crosses_two_daemons(DaemonProcess::start_video_udp).await;
}

async fn camera_frame_crosses_two_daemons(start: fn() -> DaemonProcess) {
    if !cfg!(all(target_os = "linux", feature = "v4l2")) {
        eprintln!("skipping: the daemon was built without the v4l2 feature");
        return;
    }
    if !std::path::Path::new("/dev/video0").exists() {
        eprintln!("skipping: no /dev/video0");
        return;
    }
    if std::env::var_os("OVVC_TEST_CAMERA").is_none() {
        eprintln!("skipping: set OVVC_TEST_CAMERA=1 to open a real camera");
        return;
    }
    let _serial = serial();
    let mut daemon_a = start();
    let mut daemon_b = start();
    let client_a = connect_client(&mut daemon_a).await;
    let client_b = connect_client(&mut daemon_b).await;
    let mut events_b = client_b.subscribe();

    let guild = create_guild(&client_a, "video-lab").await;
    let channel = create_voice_channel(&client_a, guild, "standup").await;
    connect(&client_a, guild, "/ip4/127.0.0.1/tcp/0", Vec::new()).await;
    let state = wait_listening(&client_a, guild).await;
    let peer = state.peer_id.clone().expect("A peer id");
    let address = state.listen_addresses[0].clone();
    let invite = expect(
        client_a
            .call(Op::CreateInvite {
                guild_id: guild,
                peers: vec![format!("{address}/p2p/{peer}")],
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
    assert_eq!(joined, guild, "B joined a different guild");
    wait_listening(&client_b, guild).await;
    wait_peers(&client_a, guild, 1).await;
    wait_peers(&client_b, guild, 1).await;
    wait_members(&client_a, guild, 2).await;
    wait_members(&client_b, guild, 2).await;

    voice_join(&client_a, guild, channel).await;
    voice_join(&client_b, guild, channel).await;
    wait_for(BUDGET, "both members in the call", || async {
        voice_snapshot(&client_b, guild, channel)
            .await
            .filter(|snapshot| snapshot.members.len() == 2)
    })
    .await;
    let author_a = author_id(&client_a).await;
    if !start_camera(&client_a, guild, channel).await {
        return;
    }

    let deadline = Instant::now() + FRAME_BUDGET;
    let (width, height, payload) = loop {
        match tokio::time::timeout_at(deadline.into(), events_b.recv()).await {
            Ok(Ok(DaemonEvent::VideoFrame {
                guild_id,
                channel_id,
                author,
                width,
                height,
                keyframe: true,
                payload,
                ..
            })) if guild_id == guild && channel_id == channel && author == author_a => {
                break (width, height, payload);
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => panic!("B's event stream closed: {error}"),
            Err(_) => {
                daemon_a.kill();
                daemon_b.kill();
                let a = daemon_a.stderr();
                let b = daemon_b.stderr();
                panic!(
                    "no peer camera frame arrived within {FRAME_BUDGET:?}\nA stderr:\n{a}\nB stderr:\n{b}"
                );
            }
        }
    };
    let mut decoder = VideoDecoder::new(DecoderSettings {
        width,
        height,
        pixel_format: DecoderPixelFormat::Rgba,
        ..DecoderSettings::default()
    })
    .expect("decoder");
    let mut decoded = decoder
        .push(EncodedUnit {
            timestamp_us: 0,
            keyframe: true,
            payload,
        })
        .expect("decode")
        .len();
    decoded += decoder.flush().expect("flush").len();
    assert!(decoded > 0, "the peer's camera frame did not decode");

    expect(
        client_a
            .call(Op::StopVideo {
                guild_id: guild,
                channel_id: channel,
            })
            .await,
        |reply| matches!(reply, Reply::Unit).then_some(()),
    );
    voice_leave(&client_a, guild, channel).await;
    voice_leave(&client_b, guild, channel).await;
    shutdown(daemon_b, &client_b).await;
    shutdown(daemon_a, &client_a).await;
}
