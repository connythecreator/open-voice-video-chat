//! The elected media hub across three real daemon processes.
//!
//! Three `ovvc-daemon` binaries, three data directories, three Unix sockets,
//! three libp2p nodes on loopback and one star-scoped commune. Every step uses
//! the same IPC ops a frontend uses, and the control frames travel over the
//! real peer connections.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-daemon --test star_hub_e2e -- --nocapture
//! ```
//!
//! The default harness thread count is safe: every test holds
//! [`support::serial`], so only one three-daemon star is active at a time.
//! They still have to be serial because they share the loopback interface,
//! libp2p mDNS discovery and the host CPU, and their election budgets assume a
//! single star is running. The same guard fails the test if its daemons are
//! still alive when it returns.

#![cfg(unix)]
#![allow(clippy::await_holding_lock)]

use std::time::{Duration, Instant};

use ovvc_control::{CallTopology, ControlSnapshot, SessionId, VoiceSnapshot};
use ovvc_core::{AuthorId, CallScope, ChannelId, ChannelKind, GuildId, HubMode};
use ovvc_ipc::{ConnectionStateDto, DaemonClient, NetworkOptionsDto, Op, Reply};

const STARTUP: Duration = Duration::from_secs(15);
const BUDGET: Duration = Duration::from_secs(30);
const FAILOVER_BUDGET: Duration = Duration::from_secs(30);
/// Shorter than the 20 s member timeout, so the reverse failover test proves
/// the positive-liveness hold rather than the claim expiry.
const REVERSE_FAILOVER_BUDGET: Duration = Duration::from_secs(10);
/// The voice member timeout is 20 s, plus the election tick.
const MEMBER_TIMEOUT_BUDGET: Duration = Duration::from_secs(35);
const SHUTDOWN: Duration = Duration::from_secs(10);

/// A commune whose media policy elects a trusted hub and starts a star as soon
/// as the call has three members.
const STAR_CONFIG: &str = r#"version = 2

[policy.media]
call_scope = "star"

[policy.media.hub]
mode = "elected"
trust = "trusted"
allow_mixing = true
allow_video_forwarding = true
min_trust_tier = 0
"#;

/// Serialize this binary's daemons and fail the test if one is left running.
fn serial() -> support::SerialGuard {
    support::serial()
}

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

impl DaemonProcess {
    fn start_with_policy(config: Option<&str>) -> Self {
        let config = config.expect("the hub tests always pass a policy");
        DaemonProcess::start_with_config(|_, _| config.to_string(), &[], true)
    }
}

fn expect<T>(result: Result<Reply, ovvc_ipc::IpcError>, want: impl Fn(&Reply) -> Option<T>) -> T {
    match result {
        Ok(reply) => want(&reply).unwrap_or_else(|| panic!("unexpected reply: {reply:?}")),
        Err(error) => panic!("daemon returned an error: {error:?}"),
    }
}

async fn connect_client(daemon: &DaemonProcess) -> DaemonClient {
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

async fn connection(client: &DaemonClient, guild_id: GuildId) -> ConnectionStateDto {
    expect(
        client.call(Op::ConnectionState { guild_id }).await,
        |reply| match reply {
            Reply::Connection(state) => Some(state.clone()),
            _ => None,
        },
    )
}

async fn wait_listening(client: &DaemonClient, guild_id: GuildId) -> ConnectionStateDto {
    wait_for(BUDGET, "a listen address", || async {
        let state = connection(client, guild_id).await;
        (!state.listen_addresses.is_empty()).then_some(state)
    })
    .await
}

async fn wait_peers(client: &DaemonClient, guild_id: GuildId, want: usize) {
    wait_for(BUDGET, "peer connections", || async {
        let state = connection(client, guild_id).await;
        (state.peers.len() >= want).then_some(())
    })
    .await;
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

async fn control_snapshot(
    client: &DaemonClient,
    guild_id: GuildId,
    channel_id: ChannelId,
) -> ControlSnapshot {
    expect(
        client
            .call(Op::ControlSnapshot {
                guild_id,
                session_id: SessionId::for_voice_channel(guild_id, channel_id),
            })
            .await,
        |reply| match reply {
            Reply::Control(snapshot) => Some(snapshot.clone()),
            _ => None,
        },
    )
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

/// Wait until all three daemons report the same 3-member star, hub, backup and
/// a published key epoch.
async fn converged_star(
    client_a: &DaemonClient,
    client_b: &DaemonClient,
    client_c: &DaemonClient,
    guild_id: GuildId,
    voice_channel: ChannelId,
) -> Option<(VoiceSnapshot, VoiceSnapshot, VoiceSnapshot)> {
    let snapshots = [
        voice_snapshot(client_a, guild_id, voice_channel).await,
        voice_snapshot(client_b, guild_id, voice_channel).await,
        voice_snapshot(client_c, guild_id, voice_channel).await,
    ];
    let [Some(a), Some(b), Some(c)] = snapshots else {
        return None;
    };
    let hubs = [a.hub, b.hub, c.hub];
    let backups = [a.backup, b.backup, c.backup];
    // Any of the three may win the election: a daemon that sampled itself as
    // not yet reachable at claim time is skipped, and the ranking only becomes
    // a pure author-id tie-break once every candidate is eligible. What must
    // be true is that every daemon agrees on the same eligible member as hub
    // and a different member as backup.
    let agreed = |candidate: Option<AuthorId>, others: [Option<AuthorId>; 3]| {
        candidate.is_some_and(|author| {
            a.members.iter().any(|member| member.author == author)
                && others.iter().all(|other| *other == candidate)
        })
    };
    let ready = a.members.len() == 3
        && b.members.len() == 3
        && c.members.len() == 3
        && a.key_epoch >= 1
        && b.key_epoch >= 1
        && c.key_epoch >= 1
        && agreed(hubs[0], hubs)
        && agreed(backups[0], backups)
        && backups[0] != hubs[0];
    ready.then_some((a, b, c))
}

/// Wait for an agreed star, then require the same hub and backup to hold for
/// `hold`. One agreement can be a transient mid-election, and the failover
/// tests need the roles that are actually settled.
async fn stable_star(
    client_a: &DaemonClient,
    client_b: &DaemonClient,
    client_c: &DaemonClient,
    guild_id: GuildId,
    voice_channel: ChannelId,
    hold: Duration,
) -> (VoiceSnapshot, VoiceSnapshot, VoiceSnapshot) {
    let deadline = Instant::now() + BUDGET;
    loop {
        if let Some(first) =
            converged_star(client_a, client_b, client_c, guild_id, voice_channel).await
        {
            tokio::time::sleep(hold).await;
            if let Some(second) =
                converged_star(client_a, client_b, client_c, guild_id, voice_channel).await
                && second.0.hub == first.0.hub
                && second.0.backup == first.0.backup
            {
                return second;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for a stable star hub and backup"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The star snapshot every daemon must agree on.
fn assert_star(snapshot: &VoiceSnapshot, members: &[AuthorId], label: &str) -> AuthorId {
    assert_eq!(
        snapshot.members.len(),
        3,
        "{label} did not see three call members"
    );
    assert_eq!(snapshot.scope, CallScope::Star, "{label} scope");
    assert_eq!(
        snapshot.hub_policy.mode,
        HubMode::Elected,
        "{label} hub mode"
    );
    assert!(
        snapshot.key_epoch >= 1,
        "{label} has not announced a media key epoch"
    );
    let hub = snapshot
        .hub
        .unwrap_or_else(|| panic!("{label} has no elected media hub"));
    let master = snapshot
        .master
        .unwrap_or_else(|| panic!("{label} has no elected master"));
    assert_eq!(hub, master, "{label} hub and master diverged");
    let backup = snapshot
        .backup
        .unwrap_or_else(|| panic!("{label} has no backup"));
    assert_ne!(hub, backup, "{label} chose the same master and backup");
    assert!(members.contains(&hub), "{label} hub is not a call member");
    assert!(
        members.contains(&backup),
        "{label} backup is not a call member"
    );
    let CallTopology::Star {
        hub: topology_hub,
        leaves,
    } = &snapshot.topology
    else {
        panic!("{label} did not report a flat star");
    };
    assert_eq!(*topology_hub, hub, "{label} topology hub is not the hub");
    assert_eq!(leaves.len(), 2, "{label} star does not have two leaves");
    for leaf in leaves {
        assert_ne!(
            *leaf, *topology_hub,
            "{label} hub is listed as its own leaf"
        );
        assert!(members.contains(leaf), "{label} leaf is not a member");
    }
    hub
}

#[tokio::test(flavor = "multi_thread")]
async fn three_daemons_elect_a_star_hub_and_backup() {
    let _guard = serial();
    let daemon_a = DaemonProcess::start_with_policy(Some(STAR_CONFIG));
    let daemon_b = DaemonProcess::start_with_policy(Some(STAR_CONFIG));
    let daemon_c = DaemonProcess::start_with_policy(Some(STAR_CONFIG));
    let client_a = connect_client(&daemon_a).await;
    let client_b = connect_client(&daemon_b).await;
    let client_c = connect_client(&daemon_c).await;

    // (a) A owns the commune and its voice channel.
    let guild_id = create_guild(&client_a, "star-lab").await;
    let voice_channel = create_voice_channel(&client_a, guild_id, "standup").await;

    connect(&client_a, guild_id, "/ip4/127.0.0.1/tcp/0", Vec::new()).await;
    let state_a = wait_listening(&client_a, guild_id).await;
    let peer_a = state_a.peer_id.clone().expect("A peer id");
    let addr_a = state_a.listen_addresses[0].clone();

    let invite_a = expect(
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

    // (b) B joins A over the first invite.
    expect(
        client_b
            .call(Op::JoinGuild {
                invite: invite_a,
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
    let state_b = wait_listening(&client_b, guild_id).await;
    let peer_b = state_b.peer_id.clone().expect("B peer id");
    let addr_b = state_b.listen_addresses[0].clone();
    wait_peers(&client_a, guild_id, 1).await;
    wait_peers(&client_b, guild_id, 1).await;
    wait_members(&client_a, guild_id, 2).await;

    // (c) A shares a second invite naming both existing peers; C dials both.
    let invite_ab = expect(
        client_a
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
        client_c
            .call(Op::JoinGuild {
                invite: invite_ab,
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
    wait_peers(&client_a, guild_id, 2).await;
    wait_peers(&client_b, guild_id, 2).await;
    wait_peers(&client_c, guild_id, 2).await;
    let roster = wait_members(&client_a, guild_id, 3).await;
    wait_members(&client_b, guild_id, 3).await;
    wait_members(&client_c, guild_id, 3).await;
    let author_a = author_id(&client_a).await;
    let author_b = author_id(&client_b).await;
    let author_c = author_id(&client_c).await;
    assert!(
        [author_a, author_b, author_c]
            .iter()
            .all(|author| roster.contains(author)),
        "the roster does not carry all three identities"
    );

    // (d) All three join the same channel. The VoiceJoin and Claim frames
    // cross the real peer connections.
    join_voice(&client_a, guild_id, voice_channel).await;
    join_voice(&client_b, guild_id, voice_channel).await;
    join_voice(&client_c, guild_id, voice_channel).await;

    // (e) Wait for every daemon to converge on the same 3-member star, a hub,
    // a distinct backup and a published key epoch.
    let call_members = [author_a, author_b, author_c];
    let converged = stable_star(
        &client_a,
        &client_b,
        &client_c,
        guild_id,
        voice_channel,
        Duration::from_secs(2),
    )
    .await;

    let hub_a = assert_star(&converged.0, &call_members, "A");
    let hub_b = assert_star(&converged.1, &call_members, "B");
    let hub_c = assert_star(&converged.2, &call_members, "C");
    assert_eq!(hub_a, hub_b, "A and B elected different hubs");
    assert_eq!(hub_b, hub_c, "B and C elected different hubs");

    // Every daemon must agree on the same distinct backup as well. Which
    // member wins is not fixed: the ranking falls back to the author id only
    // when every candidate is eligible, and a daemon that sampled itself as
    // not yet reachable when it claimed is skipped for that round.
    let backup_a = converged.0.backup.expect("a backup");
    assert_ne!(backup_a, hub_a, "the hub was elected as its own backup");
    assert_eq!(
        converged.1.backup,
        Some(backup_a),
        "B disagrees on the backup"
    );
    assert_eq!(
        converged.2.backup,
        Some(backup_a),
        "C disagrees on the backup"
    );

    // Each daemon's election view must carry the elected hub as a candidate.
    // The hub need not be the top-ranked claim at every instant: a healthy
    // master keeps the role by design until it is unhealthy or replaced.
    for (label, client) in [("A", &client_a), ("B", &client_b), ("C", &client_c)] {
        let control = control_snapshot(client, guild_id, voice_channel).await;
        assert!(
            control
                .election
                .candidates
                .iter()
                .any(|candidate| candidate.author == hub_a),
            "{label} does not list the elected hub as a candidate"
        );
    }

    shutdown(daemon_c, &client_c).await;
    shutdown(daemon_b, &client_b).await;
    shutdown(daemon_a, &client_a).await;
}

struct StarLab {
    daemons: [DaemonProcess; 3],
    clients: [DaemonClient; 3],
    guild_id: GuildId,
    channel_id: ChannelId,
    authors: [AuthorId; 3],
}

/// Start three daemons, join one commune and one voice channel, and return
/// the three identities in process order A, B, C.
async fn start_star_lab() -> StarLab {
    let daemon_a = DaemonProcess::start_with_policy(Some(STAR_CONFIG));
    let daemon_b = DaemonProcess::start_with_policy(Some(STAR_CONFIG));
    let daemon_c = DaemonProcess::start_with_policy(Some(STAR_CONFIG));
    let client_a = connect_client(&daemon_a).await;
    let client_b = connect_client(&daemon_b).await;
    let client_c = connect_client(&daemon_c).await;

    let guild_id = create_guild(&client_a, "star-failover").await;
    let channel_id = create_voice_channel(&client_a, guild_id, "standup").await;

    connect(&client_a, guild_id, "/ip4/127.0.0.1/tcp/0", Vec::new()).await;
    let state_a = wait_listening(&client_a, guild_id).await;
    let peer_a = state_a.peer_id.clone().expect("A peer id");
    let addr_a = state_a.listen_addresses[0].clone();
    let invite_a = expect(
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
                invite: invite_a,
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
    let state_b = wait_listening(&client_b, guild_id).await;
    let peer_b = state_b.peer_id.clone().expect("B peer id");
    let addr_b = state_b.listen_addresses[0].clone();
    wait_peers(&client_a, guild_id, 1).await;
    wait_peers(&client_b, guild_id, 1).await;
    wait_members(&client_a, guild_id, 2).await;

    let invite_ab = expect(
        client_a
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
        client_c
            .call(Op::JoinGuild {
                invite: invite_ab,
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
    wait_peers(&client_a, guild_id, 2).await;
    wait_peers(&client_b, guild_id, 2).await;
    wait_peers(&client_c, guild_id, 2).await;
    wait_members(&client_a, guild_id, 3).await;
    wait_members(&client_b, guild_id, 3).await;
    wait_members(&client_c, guild_id, 3).await;

    let authors = [
        author_id(&client_a).await,
        author_id(&client_b).await,
        author_id(&client_c).await,
    ];
    join_voice(&client_a, guild_id, channel_id).await;
    join_voice(&client_b, guild_id, channel_id).await;
    join_voice(&client_c, guild_id, channel_id).await;

    StarLab {
        daemons: [daemon_a, daemon_b, daemon_c],
        clients: [client_a, client_b, client_c],
        guild_id,
        channel_id,
        authors,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn killing_the_master_then_the_backup_never_elects_a_dead_peer() {
    let _guard = serial();
    let mut lab = start_star_lab().await;
    let guild_id = lab.guild_id;
    let channel_id = lab.channel_id;

    let converged = stable_star(
        &lab.clients[0],
        &lab.clients[1],
        &lab.clients[2],
        guild_id,
        channel_id,
        Duration::from_secs(2),
    )
    .await;
    let hub = converged.0.hub.expect("a hub");
    let backup = converged.0.backup.expect("a backup");
    let third = lab
        .authors
        .iter()
        .copied()
        .find(|author| *author != hub && *author != backup)
        .expect("the third member");
    let hub_index = lab
        .authors
        .iter()
        .position(|author| *author == hub)
        .unwrap();
    let backup_index = lab
        .authors
        .iter()
        .position(|author| *author == backup)
        .unwrap();
    let third_index = lab
        .authors
        .iter()
        .position(|author| *author == third)
        .unwrap();

    // (a) Kill A. B must take over, A must not become the backup, and A must
    // disappear from the live candidate list at takeover.
    lab.daemons[hub_index].kill();
    let live = [backup_index, third_index];
    let client_b = &lab.clients[live[0]];
    let client_c = &lab.clients[live[1]];
    let deadline = Instant::now() + FAILOVER_BUDGET;
    let (snapshot_b, snapshot_c) = loop {
        let snapshot_b = voice_snapshot(client_b, guild_id, channel_id)
            .await
            .expect("B voice");
        let snapshot_c = voice_snapshot(client_c, guild_id, channel_id)
            .await
            .expect("C voice");
        let control_b = control_snapshot(client_b, guild_id, channel_id).await;
        let control_c = control_snapshot(client_c, guild_id, channel_id).await;
        let candidates = |control: &ControlSnapshot| -> Vec<AuthorId> {
            control
                .election
                .candidates
                .iter()
                .map(|candidate| candidate.author)
                .collect()
        };
        let candidates_b = candidates(&control_b);
        let candidates_c = candidates(&control_c);
        let ready = snapshot_b.master == Some(backup)
            && snapshot_c.master == Some(backup)
            && snapshot_b.backup == Some(third)
            && snapshot_c.backup == Some(third)
            && snapshot_b.hub == (snapshot_b.members.len() > 2).then_some(backup)
            && snapshot_c.hub == (snapshot_c.members.len() > 2).then_some(backup)
            && !candidates_b.contains(&hub)
            && !candidates_c.contains(&hub);
        if ready {
            break (snapshot_b, snapshot_c);
        }
        assert!(
            Instant::now() < deadline,
            "the backup did not take over: hub={hub:?} backup={backup:?} third={third:?}\n\
             B: master={:?} backup={:?} hub={:?} candidates={candidates_b:?}\n\
             C: master={:?} backup={:?} hub={:?} candidates={candidates_c:?}",
            snapshot_b.master,
            snapshot_b.backup,
            snapshot_b.hub,
            snapshot_c.master,
            snapshot_c.backup,
            snapshot_c.hub,
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    };
    assert_eq!(
        snapshot_b.master,
        Some(backup),
        "the old backup did not take over"
    );
    assert_eq!(
        snapshot_b.backup,
        Some(third),
        "the third member did not become the backup"
    );
    assert_ne!(
        snapshot_b.backup,
        Some(hub),
        "the dead master became the backup"
    );
    assert_ne!(snapshot_c.backup, Some(hub));
    // `hub` is the media topology, not the election. The dead member stays in
    // the call until its 20 s timeout, so the survivors may have a three-member
    // star or a two-member direct pair here. The master above is the truth in
    // both cases.

    // (b) Kill B, now the master. C must become master and must not elect the
    // dead A as master or backup.
    lab.daemons[backup_index].kill();
    let survivor = &lab.clients[third_index];
    let snapshot = wait_for(
        FAILOVER_BUDGET,
        "the last member to take over",
        || async move {
            let snapshot = voice_snapshot(survivor, guild_id, channel_id).await?;
            let control = control_snapshot(survivor, guild_id, channel_id).await;
            let candidates: Vec<AuthorId> = control
                .election
                .candidates
                .iter()
                .map(|candidate| candidate.author)
                .collect();
            (snapshot.master == Some(third)
                && snapshot.hub == (snapshot.members.len() > 2).then_some(third)
                && snapshot.backup.is_none()
                && candidates == vec![third])
            .then_some(snapshot)
        },
    )
    .await;
    assert_eq!(snapshot.master, Some(third));
    assert_eq!(snapshot.hub, (snapshot.members.len() > 2).then_some(third));
    assert!(snapshot.backup.is_none());

    // (c) The two dead members are still in the voice roster until the 20 s
    // member timeout. Wait for that timeout and prove the survivor is alone.
    let remaining = wait_for(
        MEMBER_TIMEOUT_BUDGET,
        "the dead members to time out of the call",
        || async move {
            let snapshot = voice_snapshot(survivor, guild_id, channel_id).await?;
            (snapshot.members.len() == 1 && snapshot.members[0].author == third).then_some(snapshot)
        },
    )
    .await;
    assert_eq!(remaining.members.len(), 1);
    assert_eq!(remaining.members[0].author, third);
    assert_eq!(remaining.master, Some(third));
    assert!(remaining.backup.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn killing_the_backup_then_the_master_does_not_promote_the_dead_backup() {
    let _guard = serial();
    let mut lab = start_star_lab().await;
    let guild_id = lab.guild_id;
    let channel_id = lab.channel_id;

    let converged = stable_star(
        &lab.clients[0],
        &lab.clients[1],
        &lab.clients[2],
        guild_id,
        channel_id,
        Duration::from_secs(2),
    )
    .await;
    let hub = converged.0.hub.expect("a hub");
    let backup = converged.0.backup.expect("a backup");
    let third = lab
        .authors
        .iter()
        .copied()
        .find(|author| *author != hub && *author != backup)
        .expect("the third member");
    let hub_index = lab
        .authors
        .iter()
        .position(|author| *author == hub)
        .unwrap();
    let backup_index = lab
        .authors
        .iter()
        .position(|author| *author == backup)
        .unwrap();
    let third_index = lab
        .authors
        .iter()
        .position(|author| *author == third)
        .unwrap();

    // Kill the backup first, then the master inside the 20 s claim window.
    // The backup's claim stays live for the roster but must be too stale to
    // promote, so the survivor becomes master and the dead backup is never
    // elected.
    lab.daemons[backup_index].kill();
    lab.daemons[hub_index].kill();

    let survivor = &lab.clients[third_index];
    let deadline = Instant::now() + REVERSE_FAILOVER_BUDGET;
    let mut saw_backup_as_master = false;
    let snapshot = loop {
        let snapshot = voice_snapshot(survivor, guild_id, channel_id)
            .await
            .expect("the survivor still answers VoiceSnapshot");
        if snapshot.master == Some(backup) {
            saw_backup_as_master = true;
        }
        if snapshot.master == Some(third)
            && snapshot.hub == (snapshot.members.len() > 2).then_some(third)
            && snapshot.backup != Some(backup)
            && snapshot.backup != Some(hub)
        {
            break snapshot;
        }
        if Instant::now() >= deadline {
            panic!(
                "the survivor did not take over inside {REVERSE_FAILOVER_BUDGET:?}: \
                 master={:?} hub={:?} backup={:?}",
                snapshot.master, snapshot.hub, snapshot.backup
            );
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };

    assert!(
        !saw_backup_as_master,
        "the dead backup was master at some point during the takeover"
    );
    assert_eq!(
        snapshot.master,
        Some(third),
        "the survivor did not become master"
    );
    assert_ne!(
        snapshot.master,
        Some(backup),
        "the dead backup was promoted to master"
    );
    assert_eq!(snapshot.hub, (snapshot.members.len() > 2).then_some(third));
    assert_ne!(snapshot.backup, Some(backup));
    assert_ne!(snapshot.backup, Some(hub));
}
