//! Headless rendering tests.
//!
//! `egui::Context::run_ui` lays out and paints a frame without a window, so the
//! real widget code runs here. Every test drives [`ovvc_gui::ui::draw`] against
//! a state built through the same reply and event path the bridge uses, which
//! catches panics in layout, markdown rendering, scrolling and dialogs that a
//! pure state test cannot see.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-gui --test render
//! ```

#![cfg(feature = "ui")]

#[path = "support/headless.rs"]
mod headless;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Instant;

use egui::{Context, RawInput, Rect, pos2, vec2};
use egui_kittest::kittest::Queryable;
use ovvc_control::{CallTopology, PresenceStatus, VoiceMemberState, VoiceSnapshot, now_ms};
use ovvc_core::{
    Attachment, AttachmentId, ChannelId, ChannelKind, ChannelMeta, Diagnostic, DirectConversation,
    EventBody, EventId, EventKind, GuildId, GuildMeta, Identity, MemberInfo, MemberProfile,
    SignedEvent,
};
use ovvc_gui::startup::{Plugins, Startup};
use ovvc_gui::state::{
    Action, AppState, DetailLevel, Dialog, FriendsSection, RequestTag, ScreenView, SettingsScope,
    SettingsTab, WizardStep,
};
use ovvc_ipc::{
    CAP_ROLE_WRITE, ConnectionStateDto, DaemonEvent, FriendEntry, FriendState, IpcError,
    PeerSnapshot, Reply, SearchHit, VOICE_SPECTRUM_BANDS, VideoOptions, VideoSourceKind,
    VoiceAudioStats,
};
use ovvc_media::{CallId, ProfileSet, VoiceMember, VoiceProfile};

const GUILD: GuildId = GuildId([1; 32]);
const GENERAL: ChannelId = ChannelId([2; 16]);
const OFFTOPIC: ChannelId = ChannelId([3; 16]);

const SIZES: [[f32; 2]; 5] = [
    [1920.0, 1080.0],
    [1180.0, 760.0],
    [900.0, 600.0],
    [760.0, 480.0],
    [320.0, 240.0],
];

fn me() -> Identity {
    Identity::from_seed([7u8; 32])
}

fn other() -> Identity {
    Identity::from_seed([9u8; 32])
}

fn third() -> Identity {
    Identity::from_seed([11u8; 32])
}

fn fifth() -> Identity {
    Identity::from_seed([15u8; 32])
}

fn sixth() -> Identity {
    Identity::from_seed([17u8; 32])
}

fn event(author: &Identity, seq: u64, kind: EventKind) -> SignedEvent {
    event_in(author, seq, GENERAL, kind)
}

fn event_in(author: &Identity, seq: u64, channel: ChannelId, kind: EventKind) -> SignedEvent {
    author
        .sign_body(EventBody {
            version: 2,
            guild_id: GUILD,
            channel_id: Some(channel),
            author: author.author_id(),
            seq,
            lamport: seq,
            timestamp: 1_700_000_000 + seq * 60,
            prev: None,
            kind,
        })
        .expect("sign test event")
}

fn guild() -> GuildMeta {
    GuildMeta {
        id: GUILD,
        name: "The Guild".to_string(),
        founder: me().author_id(),
        created_at: 1_700_000_000,
    }
}

fn channel(id: ChannelId, name: &str) -> ChannelMeta {
    ChannelMeta {
        id,
        guild_id: GUILD,
        name: name.to_string(),
        created_by: me().author_id(),
        created_at: 1_700_000_000,
    }
}

fn channel_view(id: ChannelId, name: &str) -> ovvc_core::ChannelView {
    let meta = channel(id, name);
    ovvc_core::ChannelView {
        id: meta.id,
        guild_id: meta.guild_id,
        name: meta.name,
        created_by: meta.created_by,
        created_at: meta.created_at,
        kind: ovvc_core::ChannelKind::Text,
        parent: None,
    }
}

fn member(identity: &Identity, name: &str) -> MemberInfo {
    MemberInfo {
        guild_id: GUILD,
        author: identity.author_id(),
        display_name: name.to_string(),
        joined_at: 1_700_000_000,
    }
}

fn profile(identity: &Identity, name: &str) -> MemberProfile {
    MemberProfile {
        guild_id: GUILD,
        author: identity.author_id(),
        display_name: name.to_string(),
        about: "builds small tools and reads logs".to_string(),
        pronouns: "they/them".to_string(),
        links: vec![
            "https://example.com/~ada".to_string(),
            "https://example.com/notes".to_string(),
        ],
        avatar: None,
        joined_at: 1_700_000_000,
        updated_at: 1_700_000_100,
        message_count: 42,
        last_activity: 1_700_000_200,
    }
}

fn connected_state() -> AppState {
    let mut state = AppState::new();
    state.apply_event(DaemonEvent::Connected {
        daemon_version: "0.1.0".to_string(),
        author_id: me().author_id(),
    });
    state
}

fn with_guilds() -> AppState {
    let mut state = connected_state();
    state.apply_reply(RequestTag::Guilds, Ok(Reply::Guilds(vec![guild()])));
    state
}

/// A state that exercises every part of the main window: two channels, three
/// members, plain and marked-up messages, a reply, a mention, a reaction, a
/// code block, unread badges, typing and a live connection.
fn populated_state() -> AppState {
    let mut state = with_guilds();
    state.apply_reply(
        RequestTag::ChannelTree(GUILD),
        Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
            categories: Vec::new(),
            channels: vec![
                channel_view(GENERAL, "general"),
                channel_view(OFFTOPIC, "off-topic"),
            ],
        })),
    );
    state.apply_reply(
        RequestTag::Members(GUILD),
        Ok(Reply::Members(vec![
            member(&me(), "Conleth"),
            member(&other(), "Ada"),
            member(&third(), "Grace"),
        ])),
    );
    state.apply_event(DaemonEvent::Presence {
        guild_id: GUILD,
        author: other().author_id(),
        status: PresenceStatus::Online,
    });
    state.apply_event(DaemonEvent::Presence {
        guild_id: GUILD,
        author: third().author_id(),
        status: PresenceStatus::Away,
    });

    let first = event(
        &other(),
        1,
        EventKind::Message {
            body: "Morning all, the daemon build is green again.".to_string(),
        },
    );
    let second = event(
        &other(),
        2,
        EventKind::MessageV2 {
            body: "**Bold**, *italic*, ~~struck~~, `inline` and [a link](https://example.com), \
                   plus @Conleth and a mention of nobody."
                .to_string(),
            reply_to: Some(first.id().expect("event id")),
            mentions: vec![me().author_id()],
        },
    );
    let third_message = event(
        &me(),
        3,
        EventKind::Message {
            body: "Here is the snippet:\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```"
                .to_string(),
        },
    );
    let reaction = event(
        &third(),
        4,
        EventKind::ReactionAdded {
            target: second.id().expect("event id"),
            emoji: "\u{1f44d}".to_string(),
        },
    );
    state.apply_reply(
        RequestTag::HistoryBefore {
            guild_id: GUILD,
            channel_id: GENERAL,
            cursor: None,
        },
        Ok(Reply::HistoryPage(ovvc_core::EventPage {
            events: vec![first, second, third_message, reaction],
            more: false,
        })),
    );

    state.apply_event(DaemonEvent::Event {
        guild_id: GUILD,
        event: event_in(
            &other(),
            5,
            OFFTOPIC,
            EventKind::Message {
                body: "unread elsewhere".to_string(),
            },
        ),
        local: false,
    });
    let mut unread = HashMap::new();
    unread.insert(OFFTOPIC, 1usize);
    state.apply_reply(RequestTag::Unread(GUILD), Ok(Reply::Unread(unread)));

    state.apply_event(DaemonEvent::Typing {
        guild_id: GUILD,
        channel_id: GENERAL,
        author: other().author_id(),
        until_ms: now_ms() + 6_000,
    });
    state.apply_reply(
        RequestTag::Connection(GUILD),
        Ok(Reply::Connection(ConnectionStateDto {
            guild_id: GUILD,
            connected: true,
            peer_id: Some("12D3KooWtest".to_string()),
            listen_addresses: vec!["/ip4/0.0.0.0/udp/4001/quic-v1".to_string()],
            external_addresses: vec!["/ip4/203.0.113.7/udp/4001/quic-v1".to_string()],
            peers: vec![PeerSnapshot {
                peer: "12D3KooWpeer".to_string(),
                author: Some(other().author_id()),
                connected: true,
                addresses: vec!["/ip4/198.51.100.2/udp/4001/quic-v1".to_string()],
            }],
            nat: None,
        })),
    );
    state.composer = "a draft message".to_string();
    state.dialog_input = "settings value".to_string();
    state
}

// --- The design board's own fixture -----------------------------------------
//
// `Screen / Main chat — shipped 1920x1080` draws specific copy: the commune
// "late night devs", five channels in two groups, three members and three
// messages carrying a reply, an edit, a mention and two reactions. A pixel
// diff only measures chrome when the app draws the same content, so this state
// mirrors the frame instead of `populated_state`.

/// 2026-11-16 21:04 UTC: the board's date rule and its first message time.
const DESIGN_TS: u64 = 1_794_863_040;

const ANNOUNCEMENTS: ChannelId = ChannelId([21; 16]);
const STANDUP: ChannelId = ChannelId([22; 16]);
const FORUM: ChannelId = ChannelId([23; 16]);
const BUILD: ChannelId = ChannelId([24; 16]);
const PROJECTS: ChannelId = ChannelId([25; 16]);
const STUDIO: GuildId = GuildId([26; 32]);
const FIELD_NOTES: GuildId = GuildId([27; 32]);

fn design_event(author: &Identity, seq: u64, at: u64, kind: EventKind) -> SignedEvent {
    author
        .sign_body(EventBody {
            version: 2,
            guild_id: GUILD,
            channel_id: Some(GENERAL),
            author: author.author_id(),
            seq,
            lamport: seq,
            timestamp: at,
            prev: None,
            kind,
        })
        .expect("sign the design fixture event")
}

fn design_channel(
    id: ChannelId,
    name: &str,
    kind: ChannelKind,
    parent: Option<ChannelId>,
) -> ovvc_core::ChannelView {
    ovvc_core::ChannelView {
        id,
        guild_id: GUILD,
        name: name.to_string(),
        created_by: me().author_id(),
        created_at: 1_700_000_000,
        kind,
        parent,
    }
}

fn design_peer(identity: &Identity, name: &str) -> PeerSnapshot {
    PeerSnapshot {
        peer: format!("12D3KooW{name}"),
        author: Some(identity.author_id()),
        connected: true,
        addresses: vec!["/ip4/198.51.100.2/udp/4001/quic-v1".to_string()],
    }
}

fn design_parity_state() -> AppState {
    let mut state = connected_state();
    state.apply_reply(
        RequestTag::Guilds,
        Ok(Reply::Guilds(vec![
            GuildMeta {
                id: GUILD,
                name: "late night devs".to_string(),
                founder: me().author_id(),
                created_at: 1_700_000_000,
            },
            GuildMeta {
                id: STUDIO,
                name: "studio".to_string(),
                founder: me().author_id(),
                created_at: 1_700_000_000,
            },
            GuildMeta {
                id: FIELD_NOTES,
                name: "field notes".to_string(),
                founder: me().author_id(),
                created_at: 1_700_000_000,
            },
        ])),
    );
    // The board badges the second commune with three unread messages.
    state.unread_by_guild.insert(STUDIO, 3);
    state.apply_reply(
        RequestTag::ChannelTree(GUILD),
        Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
            categories: vec![ovvc_core::CategoryMeta {
                id: PROJECTS,
                guild_id: GUILD,
                name: "projects".to_string(),
                created_by: me().author_id(),
                created_at: 1_700_000_000,
            }],
            channels: vec![
                design_channel(GENERAL, "general", ChannelKind::Text, None),
                design_channel(
                    ANNOUNCEMENTS,
                    "announcements",
                    ChannelKind::Announcement,
                    None,
                ),
                design_channel(STANDUP, "standup", ChannelKind::Voice, None),
                design_channel(FORUM, "forum", ChannelKind::Forum, None),
                design_channel(BUILD, "build", ChannelKind::Text, Some(PROJECTS)),
            ],
        })),
    );
    state.apply_reply(
        RequestTag::Members(GUILD),
        Ok(Reply::Members(vec![
            member(&me(), "Conleth"),
            member(&other(), "Ada"),
            member(&third(), "Grace"),
        ])),
    );
    state.apply_event(DaemonEvent::Presence {
        guild_id: GUILD,
        author: other().author_id(),
        status: PresenceStatus::Online,
    });
    state.apply_event(DaemonEvent::Presence {
        guild_id: GUILD,
        author: third().author_id(),
        status: PresenceStatus::Away,
    });

    let ada = design_event(
        &other(),
        1,
        DESIGN_TS,
        EventKind::Message {
            body: "the new loading screen looks much smoother now.".to_string(),
        },
    );
    let reply = design_event(
        &me(),
        2,
        DESIGN_TS + 120,
        EventKind::MessageV2 {
            body: "it also feels faster on my machine.".to_string(),
            reply_to: Some(ada.id().expect("ada's event id")),
            mentions: Vec::new(),
        },
    );
    let edit = design_event(
        &me(),
        3,
        DESIGN_TS + 120,
        EventKind::MessageEdited {
            target: reply.id().expect("own event id"),
            body: "it also feels faster on my machine.".to_string(),
        },
    );
    let grace = design_event(
        &third(),
        4,
        DESIGN_TS + 240,
        EventKind::MessageV2 {
            body: "voice sounds clear on my end now.".to_string(),
            reply_to: None,
            mentions: vec![me().author_id()],
        },
    );
    let grace_id = grace.id().expect("grace's event id");
    let mut events = vec![ada, reply, edit, grace];
    // `[+1 3] [:joy: 1]` on Grace's message: three authors on the thumbs up,
    // one on the joy reaction.
    for (seq, author, emoji) in [
        (5, me(), "\u{1f44d}"),
        (6, other(), "\u{1f44d}"),
        (7, third(), "\u{1f44d}"),
        (8, other(), "\u{1f602}"),
    ] {
        events.push(design_event(
            &author,
            seq,
            DESIGN_TS + 300,
            EventKind::ReactionAdded {
                target: grace_id,
                emoji: emoji.to_string(),
            },
        ));
    }
    state.apply_reply(
        RequestTag::HistoryBefore {
            guild_id: GUILD,
            channel_id: GENERAL,
            cursor: None,
        },
        Ok(Reply::HistoryPage(ovvc_core::EventPage {
            events,
            more: false,
        })),
    );

    let mut unread = HashMap::new();
    unread.insert(GENERAL, 2usize);
    unread.insert(ANNOUNCEMENTS, 2usize);
    state.apply_reply(RequestTag::Unread(GUILD), Ok(Reply::Unread(unread)));
    // The board's forum row carries the `[m]` marker.
    state.notification_settings.muted_channels = vec![FORUM];

    state.apply_event(DaemonEvent::Typing {
        guild_id: GUILD,
        channel_id: GENERAL,
        author: other().author_id(),
        until_ms: now_ms() + 6_000,
    });
    state.apply_reply(
        RequestTag::Connection(GUILD),
        Ok(Reply::Connection(ConnectionStateDto {
            guild_id: GUILD,
            connected: true,
            peer_id: Some("12D3KooWdesign".to_string()),
            listen_addresses: vec!["/ip4/0.0.0.0/udp/4001/quic-v1".to_string()],
            external_addresses: Vec::new(),
            peers: vec![
                design_peer(&other(), "ada"),
                design_peer(&third(), "grace"),
                design_peer(&fifth(), "noah"),
                design_peer(&sixth(), "wren"),
            ],
            nat: None,
        })),
    );
    state
}

fn render(ctx: &Context, state: &mut AppState, size: [f32; 2]) -> Vec<Action> {
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(size[0], size[1]))),
        ..Default::default()
    };
    let mut actions = Vec::new();
    // Two frames: panels remember their size from the previous frame, and a
    // window needs a frame to be created before it can be laid out.
    for _ in 0..2 {
        let mut output = ctx.run_ui(input.clone(), |ui| {
            ovvc_gui::ui::draw(ui, state, &mut actions);
        });
        // There is no painter in a headless test, so acknowledge the font
        // texture upload instead of letting it trip the debug assertion in
        // `TexturesDelta::drop`.
        output.textures_delta.clear();
    }
    actions
}

fn context() -> Context {
    let ctx = Context::default();
    ovvc_gui::theme::install(&ctx);
    ctx
}

#[test]
fn offline_and_onboarding_states_render_at_every_size() {
    let ctx = context();

    let mut offline = AppState::new();
    offline.daemon_error = Some("connection refused".to_string());

    let mut connected = connected_state();
    connected.public_key_hex = Some("ab".repeat(32));

    let mut guilds = with_guilds();
    guilds.show_members = false;

    for size in SIZES {
        render(&ctx, &mut offline, size);
        render(&ctx, &mut connected, size);
        render(&ctx, &mut guilds, size);
    }
}

#[test]
fn populated_chat_renders_at_every_size() {
    let ctx = context();
    for size in SIZES {
        let mut state = populated_state();
        render(&ctx, &mut state, size);
    }
}

#[test]
fn paging_controls_and_transcript_dividers_render() {
    let ctx = context();
    for size in SIZES {
        let mut state = populated_state();
        state.history_more = true;
        state.unread_marker = Some(2);
        state.anchor_to = state.messages.first().map(|message| message.event_id);
        render(&ctx, &mut state, size);
    }

    let mut loading = populated_state();
    loading.history_more = true;
    loading.history_loading = true;
    render(&ctx, &mut loading, [1180.0, 760.0]);

    let mut stale_marker = populated_state();
    stale_marker.unread_marker = Some(50);
    render(&ctx, &mut stale_marker, [1180.0, 760.0]);
}

#[test]
fn the_voice_panel_renders_the_call_roster_and_audio() {
    let ctx = context();
    let mut state = populated_state();
    let voice_id = ChannelId([5; 16]);
    let mut voice_channel = state.channels[0].clone();
    voice_channel.id = voice_id;
    voice_channel.name = "standup".to_string();
    voice_channel.kind = ChannelKind::Voice;
    state.channels.push(voice_channel);
    state.selected_channel = Some(voice_id);
    state.voice.guild = state.selected_guild;
    state.voice.channel = Some(voice_id);
    state.voice.muted = true;
    state.voice.push_to_talk = true;
    state.voice.audio = Some(VoiceAudioStats {
        backend: "pipewire".to_string(),
        captured: 480,
        packets: 24,
        played: 480,
        concealed: 0,
        lost: 0,
        decode_errors: 0,
        peers: 2,
        xruns: 0,
        latency_ms: 20,
        peak: 300,
        rms: 0.125,
        transport: "webrtc".to_string(),
        rtt_ms: 35,
        packets_lost: 12,
        relayed: true,
        e2ee: true,
        epoch: 1,
        e2ee_errors: 0,
        profile: VoiceProfile::Standard,
        allowed_profiles: ProfileSet::STANDARD,
        downlink_profile: Some(VoiceProfile::Standard),
        media_key_schedule: ovvc_media::MediaKeySchedule::XWingV2,
        key_confirmed: true,
        bands: [0.0; VOICE_SPECTRUM_BANDS],
    });
    state.voice.error = Some("could not connect WebRTC peer 3f2a: timed out".to_string());
    let local = me().author_id();
    let peer = other().author_id();
    state.voice.snapshots.insert(
        voice_id,
        VoiceSnapshot {
            channel_id: voice_id,
            call_id: CallId::for_channel(voice_id),
            members: vec![
                VoiceMember {
                    author: local,
                    joined_at_ms: 10,
                    last_seen_ms: 20,
                    state: VoiceMemberState {
                        speaking: true,
                        muted: true,
                        push_to_talk: true,
                        ..VoiceMemberState::default()
                    },
                    profiles: ProfileSet::STANDARD,
                },
                VoiceMember {
                    author: peer,
                    joined_at_ms: 11,
                    last_seen_ms: 21,
                    state: VoiceMemberState {
                        deafened: true,
                        ..VoiceMemberState::default()
                    },
                    profiles: ProfileSet::STANDARD,
                },
            ],
            topology: CallTopology::Star {
                hub: local,
                leaves: vec![peer],
            },
            hub: Some(local),
            scope: ovvc_core::CallScope::Star,
            hub_policy: ovvc_core::HubPolicy::elected(),
            key_epoch: 1,
            codec: None,
            started_at_ms: 10,
            updated_at_ms: 20,
            master: Some(local),
            backup: Some(peer),
            term: 1,
        },
    );

    for size in SIZES {
        render(&ctx, &mut state, size);
    }

    // A call whose audio is not arriving must still lay out at every window
    // size.
    if let Some(audio) = state.voice.audio.as_mut() {
        audio.e2ee = false;
        audio.epoch = 0;
        audio.e2ee_errors = 2;
    }
    for size in SIZES {
        render(&ctx, &mut state, size);
    }

    // The old expert connection block is gone. The call panel still names the
    // call shape and the plain audio state, never the crypto or transport path.
    state.detail_level = DetailLevel::Expert;
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("audio is not reaching you; some audio was dropped")),
        "a dropped-media call should show the plain warning: {texts:?}"
    );
    assert_no_clutter(&texts);
    for gone in ["media star", "leaf->hub", "x-wing", "profile=", "downlink="] {
        assert!(
            !texts.iter().any(|text| text.contains(gone)),
            "the panel must not show {gone:?}: {texts:?}"
        );
    }
    assert!(
        !texts.iter().any(|text| text.contains("forwarding pending")),
        "the panel must not repeat the stale forwarding caveat: {texts:?}"
    );
}

#[test]
fn the_connection_block_never_shows_crypto_or_transport_internals() {
    for level in DetailLevel::ALL {
        for size in [[1180.0, 760.0], [760.0, 480.0]] {
            let mut state = voice_state(true, level);
            state.connection = Some(ConnectionStateDto {
                guild_id: GUILD,
                connected: true,
                peer_id: Some("12D3KooWexample".to_string()),
                listen_addresses: vec!["/ip4/0.0.0.0/tcp/41000".to_string()],
                external_addresses: Vec::new(),
                peers: vec![PeerSnapshot {
                    peer: "12D3KooWpeer".to_string(),
                    author: Some(other().author_id()),
                    connected: true,
                    addresses: vec!["/ip4/198.51.100.2/tcp/41000".to_string()],
                }],
                nat: Some(ovvc_ipc::NatProfileDto {
                    mapping: "endpoint-independent".to_string(),
                    allocation: "incremental".to_string(),
                    observations: 3,
                }),
            });
            let mut harness = harness_with(state, size);
            harness.run();
            let texts = visible_texts(&harness);
            assert_no_clutter(&texts);
            assert!(
                texts.iter().any(|text| text.contains("online")),
                "the plain status line must still render at {level:?} {size:?}: {texts:?}"
            );
            assert!(
                texts.iter().any(|text| text.contains("audio is flowing")),
                "the plain call status must still render at {level:?} {size:?}: {texts:?}"
            );
            for gone in ["12D3KooW", "/ip4/", "endpoint-independent", "nat "] {
                assert!(
                    !texts.iter().any(|text| text.contains(gone)),
                    "the changed window still shows {gone:?} at {level:?} {size:?}: {texts:?}"
                );
            }
            if level >= DetailLevel::Advanced {
                assert!(
                    texts.iter().any(|text| text == "connected"),
                    "the connection block should say connected at {level:?}: {texts:?}"
                );
            }
        }
    }
}

#[test]
fn a_dropped_media_condition_is_a_plain_warning_at_both_sizes() {
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = voice_state(true, DetailLevel::Simple);
        if let Some(audio) = state.voice.audio.as_mut() {
            audio.e2ee = false;
            audio.epoch = 0;
            audio.e2ee_errors = 2;
        }
        let mut harness = harness_with(state, size);
        harness.run();
        let texts = visible_texts(&harness);
        assert_no_clutter(&texts);
        let warning = texts
            .iter()
            .find(|text| text.contains("some audio was dropped"))
            .unwrap_or_else(|| panic!("the plain dropped-media warning is missing: {texts:?}"));
        assert!(
            !warning.chars().any(|c| c.is_ascii_digit()),
            "the warning must not show a frame count: {warning}"
        );
    }
}

#[test]
fn member_panel_can_be_hidden_and_shown() {
    let ctx = context();
    for show in [true, false] {
        let mut state = populated_state();
        state.show_members = show;
        render(&ctx, &mut state, [1180.0, 760.0]);
    }
}

#[test]
fn dialogs_render() {
    let ctx = context();
    for dialog in [
        Dialog::CreateGuild,
        Dialog::CreateChannel,
        Dialog::CreateCategory,
        Dialog::ChannelSettings,
        Dialog::Join,
        Dialog::Invite,
        Dialog::Errors,
    ] {
        for size in SIZES {
            let mut state = populated_state();
            state.dialog = dialog;
            if dialog == Dialog::ChannelSettings {
                state.begin_channel_settings(GENERAL);
            }
            if dialog == Dialog::Errors {
                state.push_diagnostic(
                    &Diagnostic::operational("peer 3f2a connection failed").with_context("network"),
                );
            }
            render(&ctx, &mut state, size);
        }
    }
}

#[test]
fn every_settings_tab_renders() {
    let ctx = context();
    for tab in SettingsTab::ALL {
        for level in DetailLevel::ALL {
            let mut state = populated_state();
            state.screen = if tab.scope() == SettingsScope::Commune {
                ScreenView::CommuneSettings
            } else {
                ScreenView::Settings
            };
            state.settings_tab = tab;
            state.detail_level = level;
            render(&ctx, &mut state, [1180.0, 760.0]);
            render(&ctx, &mut state, [760.0, 480.0]);
            render(&ctx, &mut state, [320.0, 240.0]);
        }
    }
}

#[test]
fn roles_tab_is_hidden_without_roles_or_a_manage_right() {
    use egui_kittest::kittest::Queryable;

    // A guild with no role events and a member who is not the founder and
    // holds no MANAGE_ROLES keeps the tab out of the bar entirely.
    let ctx = context();
    let mut plain = populated_state();
    plain.identity = Some(third().author_id());
    plain.screen = ScreenView::CommuneSettings;
    assert!(!SettingsTab::tabs(&plain).contains(&SettingsTab::Roles));
    render(&ctx, &mut plain, [1180.0, 760.0]);
    render(&ctx, &mut plain, [760.0, 480.0]);
    let mut harness = harness_with(plain, [1180.0, 760.0]);
    harness.run();
    assert!(
        harness.query_by_label("roles").is_none(),
        "the roles tab must be absent for a guild with no roles"
    );

    // The founder can always bootstrap the first role, so the tab exists even
    // with no role events: it is the create form, not a dead page.
    let mut founder = populated_state();
    founder.screen = ScreenView::CommuneSettings;
    assert!(SettingsTab::tabs(&founder).contains(&SettingsTab::Roles));
    render(&ctx, &mut founder, [1180.0, 760.0]);
    render(&ctx, &mut founder, [760.0, 480.0]);
    let mut harness = harness_with(founder, [1180.0, 760.0]);
    harness.run();
    assert!(
        harness.query_by_label("roles").is_some(),
        "the founder must be able to create the first role"
    );
}

#[test]
fn roles_tab_is_read_only_without_the_write_capability() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let ctx = context();
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = roles_state();
        state.capabilities.clear();
        render(&ctx, &mut state, size);
    }

    let mut state = roles_state();
    state.capabilities.clear();
    let mut harness = harness_with(state, [1180.0, 1600.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("read-only")),
        "the tab must say it is read-only: {texts:?}"
    );
    let create = harness
        .query_by_label("create role")
        .expect("the create control stays visible");
    assert!(
        create.accesskit_node().is_disabled(),
        "no create may be offered without role-write"
    );
    let toggle = harness
        .query_by_label("toggle SEND_MESSAGES")
        .expect("the permission editor stays visible");
    assert!(
        toggle.accesskit_node().is_disabled(),
        "no permission may be toggled without role-write"
    );
    assert!(
        toggle
            .accesskit_node()
            .description()
            .is_some_and(|text| text.contains("cannot save roles")),
        "the disabled row must name the missing capability"
    );
}

#[test]
fn roles_tab_renders_three_roles_and_the_audit_list() {
    use egui_kittest::kittest::Queryable;

    let ctx = context();
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = roles_state();
        render(&ctx, &mut state, size);
    }

    let mut harness = harness_with(roles_state(), [1180.0, 1600.0]);
    harness.run();
    for name in ["moderator", "member", "admin"] {
        assert!(
            harness.query_all_by_label(name).next().is_some(),
            "the role list must show {name}"
        );
    }
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("created role")),
        "the audit list must show role creation rows: {texts:?}"
    );
}

#[test]
fn a_reserved_permission_is_disabled_with_its_reason() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let ctx = context();
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = roles_state();
        render(&ctx, &mut state, size);
    }
    let mut harness = harness_with(roles_state(), [1180.0, 1600.0]);
    harness.run();
    let node = harness
        .query_by_label("toggle MENTION_EVERYONE")
        .expect("the reserved bit should have a row");
    assert_eq!(
        node.accesskit_node().role(),
        egui::accesskit::Role::CheckBox
    );
    assert!(
        node.accesskit_node().is_disabled(),
        "a reserved bit must not offer a switch that does nothing"
    );
    assert!(
        node.accesskit_node()
            .description()
            .is_some_and(|text| text.contains("reserved")),
        "the disabled row must say why in its description"
    );

    // A bit the manager does not hold cannot be granted either.
    let admin = harness
        .query_by_label("toggle ADMINISTRATOR")
        .expect("administrator should have a row");
    assert!(
        admin.accesskit_node().is_disabled(),
        "a manager cannot grant a bit they do not hold"
    );
}

#[test]
fn lower_rank_actor_sees_reorder_and_delete_disabled() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let mut state = roles_state();
    // The admin role sits above Ada's highest role, so nothing about it may be
    // presented as actionable.
    state.roles.selected_role = Some(ovvc_core::RoleId([3; 16]));
    let mut harness = harness_with(state, [1180.0, 1600.0]);
    harness.run();
    for label in ["up", "down", "delete", "save name"] {
        let node = harness
            .query_by_label(label)
            .unwrap_or_else(|| panic!("missing {label}"));
        assert!(
            node.accesskit_node().is_disabled(),
            "{label} must be disabled for a role at or above the actor's rank"
        );
    }
}

#[test]
fn the_override_editor_renders_the_three_states() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let ctx = context();
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = roles_state();
        render(&ctx, &mut state, size);
    }
    let mut harness = harness_with(roles_state(), [1180.0, 1600.0]);
    harness.run();
    for label in [
        "allow SEND_MESSAGES",
        "deny SEND_MESSAGES",
        "clear SEND_MESSAGES override",
    ] {
        let node = harness
            .query_by_label(label)
            .unwrap_or_else(|| panic!("missing {label}"));
        assert_eq!(node.accesskit_node().role(), egui::accesskit::Role::Button);
        assert!(!node.accesskit_node().is_disabled(), "{label}");
    }
}

#[test]
fn assigning_a_role_emits_the_action() {
    use egui_kittest::kittest::Queryable;

    let mut state = roles_state();
    state.screen = ScreenView::Chat;
    state.open_profile(GUILD, other().author_id());
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("member")
        .expect("Ada can assign the member role")
        .click();
    harness.run();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::AssignRole { role_id, target, .. }
                if *role_id == ovvc_core::RoleId([2; 16]) && *target == other().author_id()
        )),
        "the assign control must emit an Action, not mutate the role list: {:?}",
        actions.borrow()
    );
}

#[test]
fn every_wizard_step_renders() {
    let ctx = context();
    for step in WizardStep::ALL {
        for size in SIZES {
            let mut state = populated_state();
            state.wizard_step = Some(step);
            state.wizard_name = "Conleth".to_string();
            state.wizard_theme_index = Some(0);
            render(&ctx, &mut state, size);
        }
    }
}

fn harness_with(state: AppState, size: [f32; 2]) -> egui_kittest::Harness<'static, AppState> {
    egui_kittest::Harness::builder()
        .with_size(egui::vec2(size[0], size[1]))
        .with_context_setup(ovvc_gui::theme::install)
        .with_max_steps(8)
        .build_ui_state(
            |ui, state| {
                let mut actions = Vec::new();
                ovvc_gui::ui::draw(ui, state, &mut actions);
            },
            state,
        )
}

/// Rest the pointer on the only parent-channel message so its hover action
/// band exists. The band is absent at rest by design, so a test that wants the
/// reply/thread controls must reveal them first.
fn reveal_message_actions(harness: &mut egui_kittest::Harness<'_, AppState>) {
    let body = harness
        .query_all_by_label("Morning all, the daemon build is green again.")
        .next()
        .expect("the parent message")
        .rect();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(body.center()));
    harness.step();
    harness.step();
}

/// A harness that keeps the intents the UI emits, for tests that check the
/// action rather than a state write the application now owns.
fn harness_collecting(
    state: AppState,
    size: [f32; 2],
) -> (
    egui_kittest::Harness<'static, AppState>,
    Rc<RefCell<Vec<Action>>>,
) {
    let actions = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&actions);
    let harness = egui_kittest::Harness::builder()
        .with_size(egui::vec2(size[0], size[1]))
        .with_context_setup(ovvc_gui::theme::install)
        .with_max_steps(8)
        .build_ui_state(
            move |ui, state| {
                let mut emitted = Vec::new();
                ovvc_gui::ui::draw(ui, state, &mut emitted);
                sink.borrow_mut().append(&mut emitted);
            },
            state,
        );
    (harness, actions)
}

/// Send one Escape press and step the harness once, the same key path a person
/// uses to close a dialog.
fn press_escape(harness: &mut egui_kittest::Harness<'_, AppState>) {
    harness.input_mut().events.push(egui::Event::Key {
        key: egui::Key::Escape,
        pressed: true,
        modifiers: egui::Modifiers::default(),
        repeat: false,
        physical_key: None,
    });
    harness.step();
}

/// Click the first control whose AccessKit label contains `needle` and settle
/// the frame. Used for rows whose label carries live presence text.
fn click_label_containing(harness: &mut egui_kittest::Harness<'_, AppState>, needle: &str) {
    use egui_kittest::kittest::Queryable;
    let node = harness
        .query_all_by(|node| node.label().is_some_and(|label| label.contains(needle)))
        .next()
        .unwrap_or_else(|| panic!("no control containing {needle:?}"));
    node.click();
    harness.run();
}

/// Every AccessKit label and value in the frame, the same text an assistive
/// technology reads and the fuzz harness asserts on.
fn visible_texts(harness: &egui_kittest::Harness<'_, AppState>) -> Vec<String> {
    use egui_kittest::kittest::{NodeT, Queryable};

    let mut texts = Vec::new();
    for node in harness.query_all_by(|_node| true) {
        let access = node.accesskit_node();
        if let Some(label) = access.label()
            && !label.is_empty()
        {
            texts.push(label);
        }
        if let Some(value) = access.value()
            && !value.is_empty()
        {
            texts.push(value);
        }
    }
    texts
}

/// The vocabulary the window must never show, even at Expert. The detailed
/// facts belong to the daemon log.
const CLUTTER_STRINGS: [&str; 18] = [
    "e2ee",
    "epoch",
    "net:online",
    "net:offline",
    "identity key",
    "peer-to-peer",
    "signed logs",
    "tui",
    "trust signed",
    "rtt=",
    "lost=",
    "relay=",
    "sealed per packet",
    "fingerprint",
    "key schedule",
    "x25519",
    "ml-kem",
    "hybrid",
];

fn assert_no_clutter(texts: &[String]) {
    let joined = texts.join("\n").to_lowercase();
    for term in CLUTTER_STRINGS {
        assert!(
            !joined.contains(term),
            "the window shows {term:?}: {texts:?}"
        );
    }
}

/// A populated window whose selected channel load was refused for visibility.
fn denied_channel_state() -> AppState {
    let mut state = populated_state();
    state.apply_reply(
        RequestTag::HistoryBefore {
            guild_id: GUILD,
            channel_id: GENERAL,
            cursor: None,
        },
        Err(IpcError::invalid(
            "permission denied: view channel (commune 1, channel 2)",
        )),
    );
    state
}

#[test]
fn a_channel_view_refusal_renders_denied_at_both_sizes() {
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut harness = harness_with(denied_channel_state(), size);
        harness.run();
        let texts = visible_texts(&harness);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("this channel is not visible to this account")),
            "the denied state must name the condition at {size:?}: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("permission denied: view channel")),
            "the classed refusal must be shown at {size:?}: {texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("no messages")),
            "a refused channel must not read as empty at {size:?}: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("loading older messages")),
            "a refused channel must not read as loading at {size:?}: {texts:?}"
        );
    }
}

#[test]
fn custom_painted_buttons_expose_the_button_role() {
    use egui_kittest::kittest::{NodeT, Queryable};

    // The terminal look paints these controls by hand. They must still declare
    // the Button role, otherwise AT-SPI sees an unnamed generic node and
    // screen readers and OS-level drivers cannot activate them.
    let mut harness = harness_with(populated_state(), [1180.0, 760.0]);
    harness.run();
    for label in ["join", "invite"] {
        let node = harness
            .query_by_label(label)
            .unwrap_or_else(|| panic!("missing {label}"));
        assert_eq!(
            node.accesskit_node().role(),
            egui::accesskit::Role::Button,
            "{label}"
        );
    }
}

#[test]
fn motion_preferences_emit_persisted_actions() {
    use egui_kittest::kittest::Queryable;

    let mut state = populated_state();
    state.screen = ScreenView::Settings;
    state.settings_tab = SettingsTab::Accessibility;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 1400.0]);
    harness.run();

    harness
        .query_by_label("toggle reduced motion")
        .expect("reduced motion off")
        .click();
    // The reduced-motion preview animates only while it is off; use step so
    // the preview's repaint request does not look like an unsettled frame.
    harness.step();
    harness.step();
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::SetReducedMotion(true)))
    );

    let mut state = populated_state();
    state.screen = ScreenView::Settings;
    state.settings_tab = SettingsTab::Preferences;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 1400.0]);
    harness.run();
    harness
        .query_by_label("animations: ridiculous")
        .expect("ridiculous animation level")
        .click();
    harness.step();
    harness.step();
    assert!(actions.borrow().iter().any(|action| matches!(
        action,
        Action::SetMotionLevel(level) if level.label() == "ridiculous"
    )));
}

#[test]
fn the_current_user_card_owns_identity_and_the_members_toggle() {
    use egui_kittest::kittest::Queryable;

    let mut harness = harness_with(populated_state(), [1180.0, 760.0]);
    harness.run();

    // The card is at the top of the member rail, and `[M]` collapses it.
    assert!(
        harness.query_by_label("settings").is_some(),
        "no settings control"
    );
    assert!(
        harness.query_by_label("members").is_some(),
        "no members toggle"
    );
    harness.query_by_label("members").expect("members").click();
    harness.run();
    assert!(!harness.state().show_members);
    // The collapsed rail keeps `[M]`, so the panel can be reopened without a
    // second top-bar control.
    assert!(harness.query_by_label("members").is_some());
    harness.query_by_label("members").expect("members").click();
    harness.run();
    assert!(harness.state().show_members);

    // The painted settings icon replaces the old `[T]` text and opens the
    // personal settings window on Preferences > theme.
    harness
        .query_by_label("settings")
        .expect("settings icon")
        .click();
    harness.run();
    assert_eq!(harness.state().screen, ScreenView::Settings);
    assert_eq!(harness.state().settings_tab, SettingsTab::Preferences);
}

#[test]
fn the_global_detail_slider_changes_the_level() {
    use egui_kittest::kittest::Queryable;

    let mut state = populated_state();
    state.screen = ScreenView::Settings;
    state.settings_tab = SettingsTab::User;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();

    let rect = harness
        .query_by_label("detail level slider")
        .expect("the detail slider should be in the accessibility tree")
        .rect();
    // The slider is global. Clicking the right end asks for expert.
    let pos = egui::pos2(rect.right() - 3.0, rect.center().y);
    let events = harness.input_mut();
    events.events.push(egui::Event::PointerMoved(pos));
    events.events.push(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: true,
        modifiers: egui::Modifiers::default(),
    });
    events.events.push(egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers: egui::Modifiers::default(),
    });
    harness.run();
    assert!(
        actions
            .borrow()
            .contains(&Action::SetDetailLevel(DetailLevel::Expert)),
        "the slider must emit the level change: {:?}",
        actions.borrow()
    );
    // The application owns the write; the render pass must not change it.
    assert_eq!(harness.state().detail_level, DetailLevel::Simple);
}

#[test]
fn every_detail_level_renders_the_card_roster_and_expert_block() {
    let ctx = context();
    for level in DetailLevel::ALL {
        for size in SIZES {
            let mut state = populated_state();
            state.detail_level = level;
            render(&ctx, &mut state, size);

            // The expert level adds one connection block to the member rail.
            if level == DetailLevel::Expert {
                let mut expert = populated_state();
                expert.detail_level = DetailLevel::Expert;
                render(&ctx, &mut expert, [1180.0, 760.0]);
            }
        }
    }
}

#[test]
fn the_network_map_and_diagnostics_render_at_every_size() {
    let ctx = context();
    for size in SIZES {
        let mut map = populated_state();
        map.screen = ScreenView::NetworkMap;
        render(&ctx, &mut map, size);

        let mut diagnostics = populated_state();
        diagnostics.screen = ScreenView::Diagnostics;
        diagnostics.apply_event(DaemonEvent::Diagnostic(
            Diagnostic::operational("attachment fetch failed")
                .with_context("storage")
                .with_log_path("/tmp/ovvc/daemon.log"),
        ));
        render(&ctx, &mut diagnostics, size);

        let mut confirming = populated_state();
        confirming.screen = ScreenView::Diagnostics;
        confirming.diagnostics_confirm_shutdown = true;
        render(&ctx, &mut confirming, size);
    }
}

#[test]
fn setup_requires_an_identity_and_preselects_no_theme() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let mut state = populated_state();
    state.wizard_step = Some(WizardStep::Identity);
    state.wizard_name.clear();
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();

    assert!(
        harness
            .query_by_label("next")
            .expect("the next action should be present")
            .accesskit_node()
            .is_disabled(),
        "next must be disabled until a display name is entered"
    );

    harness.state_mut().wizard_name = "Conleth".to_string();
    harness.run();
    assert!(
        !harness
            .query_by_label("next")
            .expect("the next action should be present")
            .accesskit_node()
            .is_disabled(),
        "next should be enabled once a display name is entered"
    );

    harness.state_mut().wizard_step = Some(WizardStep::Theme);
    harness.run();
    assert_eq!(harness.state().wizard_theme_index, None);
    for preset in ovvc_gui::theme::Preset::all() {
        assert!(
            harness.query_by_label(preset.label()).is_some(),
            "the setup theme step should offer {}",
            preset.label()
        );
    }
}

#[test]
fn setup_requires_an_identity_and_a_theme_and_leaves_the_commune_to_the_empty_state() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let mut state = populated_state();
    state.wizard_step = Some(WizardStep::Identity);
    state.wizard_name.clear();
    state.wizard_theme_index = None;
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    assert!(
        harness
            .query_by_label("next")
            .expect("next")
            .accesskit_node()
            .is_disabled(),
        "next must wait for a display name"
    );

    harness.state_mut().wizard_name = "Conleth".to_string();
    harness.state_mut().wizard_step = Some(WizardStep::Theme);
    harness.run();
    assert!(
        harness
            .query_by_label("next")
            .expect("next")
            .accesskit_node()
            .is_disabled(),
        "next must wait for a theme choice"
    );

    harness.state_mut().wizard_theme_index = Some(0);
    harness.run();
    assert!(
        !harness
            .query_by_label("next")
            .expect("next")
            .accesskit_node()
            .is_disabled(),
        "a chosen theme should enable next"
    );

    harness.state_mut().wizard_step = Some(WizardStep::Review);
    harness.run();
    assert!(
        !harness
            .query_by_label("finish")
            .expect("finish")
            .accesskit_node()
            .is_disabled(),
        "a complete identity and theme should enable finish"
    );
    let texts = visible_texts(&harness);
    assert!(
        !texts.iter().any(|text| text.trim() == "commune"),
        "the review still lists a commune step that is not in the design: {texts:?}"
    );
    assert!(
        !WizardStep::steps()
            .iter()
            .any(|step| step.label() == "commune"),
        "the visible setup flow still has a commune step"
    );

    // The empty state owns the first commune now.
    let mut harness = harness_with(connected_state(), [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    for expected in ["start a commune", "join a friend"] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the empty state is missing {expected:?}: {texts:?}"
        );
    }
}

#[test]
fn network_settings_expose_the_listen_port_public_address_and_relay() {
    use egui_kittest::kittest::Queryable;

    let mut state = populated_state();
    state.screen = ScreenView::Settings;
    state.settings_tab = SettingsTab::Network;
    state.detail_level = DetailLevel::Advanced;
    let mut harness = harness_with(state, [1180.0, 1600.0]);
    harness.run();

    for label in [
        "listen address",
        "public invite address",
        "relay address",
        "invite a friend",
    ] {
        assert!(
            harness.query_by_label(label).is_some(),
            "network settings should show {label}"
        );
    }
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("listen port")),
        "the listen port should be explained: {texts:?}"
    );
    assert!(
        texts.iter().any(|text| text.contains("UPnP")),
        "the router limitation should be explained: {texts:?}"
    );
    assert!(
        harness.query_by_label("UPnP").is_some(),
        "UPnP must be a tickable control"
    );
    assert!(
        harness.query_by_label("NAT-PMP").is_some(),
        "NAT-PMP must be a tickable control"
    );
    harness
        .query_by_label("UPnP")
        .expect("UPnP checkbox")
        .click();
    harness.run();
    assert!(harness.state().network_upnp);
    harness
        .query_by_label("NAT-PMP")
        .expect("NAT-PMP checkbox")
        .click();
    harness.run();
    assert!(harness.state().network_natpmp);
    #[cfg(not(feature = "unbacked-ui"))]
    {
        for hidden in ["relay only", "hide my IP", "sandbox"] {
            assert!(
                !texts.iter().any(|text| text.contains(hidden)),
                "v0.1 must not surface the unimplemented {hidden} control: {texts:?}"
            );
        }
        // The design's network subtitle names mDNS. It is copy, not a control;
        // the unimplemented control would be its own label.
        assert!(
            !texts.iter().any(|text| text.trim() == "mDNS"),
            "v0.1 must not surface the unimplemented mDNS control: {texts:?}"
        );
    }
}

#[test]
fn the_invite_dialog_names_the_address_and_the_join_path() {
    use egui_kittest::kittest::Queryable;

    let mut state = populated_state();
    state.dialog = Dialog::Invite;
    state.invite_code.clear();
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();

    let texts = visible_texts(&harness);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("this code is the whole invitation")),
        "invite copy should say what the code is: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text.contains("/ip4/203.0.113.7/udp/4001/quic-v1")),
        "invite should list the address it will carry: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text.contains("forward the listen port")),
        "invite should explain the remote path: {texts:?}"
    );
    assert!(
        harness.query_by_label("join a friend instead").is_some(),
        "invite should offer the join path"
    );
}

#[test]
fn streamer_mode_hides_the_invite_address_and_code() {
    let mut addresses = populated_state();
    addresses.dialog = Dialog::Invite;
    addresses.invite_code.clear();
    addresses.streamer_mode = true;
    let texts = parity_visible_texts(addresses);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("addresses hidden while streaming")),
        "streamer mode should say the addresses are hidden: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("203.0.113.7")),
        "streamer mode leaked the invite address: {texts:?}"
    );

    let mut code = populated_state();
    code.dialog = Dialog::Invite;
    code.invite_code = "ovvc://invite/example".to_string();
    code.streamer_mode = true;
    let texts = parity_visible_texts(code);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("invite code hidden while streaming")),
        "streamer mode should hide the code: {texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("ovvc://invite/example")),
        "streamer mode leaked the invite code: {texts:?}"
    );

    let privacy = parity_visible_texts(settings_state(SettingsTab::Privacy, DetailLevel::Simple));
    assert!(
        privacy.iter().any(|text| text.contains("streamer mode")),
        "the privacy tab is missing the streamer toggle: {privacy:?}"
    );
}

#[test]
fn categories_and_kinds_render_in_the_sidebar() {
    let ctx = context();
    let mut state = with_guilds();
    let category = ovvc_core::CategoryMeta {
        id: ChannelId([8; 16]),
        guild_id: GUILD,
        name: "projects".to_string(),
        created_by: me().author_id(),
        created_at: 1_700_000_000,
    };
    let view = |id: ChannelId, name: &str, kind, parent| ovvc_core::ChannelView {
        id,
        guild_id: GUILD,
        name: name.to_string(),
        created_by: me().author_id(),
        created_at: 1_700_000_000,
        kind,
        parent,
    };
    state.apply_reply(
        RequestTag::ChannelTree(GUILD),
        Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
            categories: vec![category.clone()],
            channels: vec![
                view(GENERAL, "general", ovvc_core::ChannelKind::Text, None),
                view(
                    ChannelId([9; 16]),
                    "announcements",
                    ovvc_core::ChannelKind::Announcement,
                    None,
                ),
                view(
                    ChannelId([10; 16]),
                    "standup",
                    ovvc_core::ChannelKind::Voice,
                    Some(category.id),
                ),
                view(
                    ChannelId([11; 16]),
                    "help",
                    ovvc_core::ChannelKind::Forum,
                    Some(category.id),
                ),
            ],
        })),
    );
    state.apply_reply(
        RequestTag::NotificationSettings,
        Ok(Reply::NotificationSettings(
            ovvc_core::NotificationSettings {
                muted_channels: vec![ChannelId([10; 16])],
                ..Default::default()
            },
        )),
    );
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
}

#[test]
fn invite_dialog_renders_a_ready_invite() {
    let ctx = context();
    let mut state = populated_state();
    state.dialog = Dialog::Invite;
    state.invite_code = "ovvc1-invite-code-that-is-long-enough-to-wrap".to_string();
    render(&ctx, &mut state, [1180.0, 760.0]);
}

#[test]
fn search_results_render() {
    let ctx = context();
    let mut state = populated_state();
    state.search_query = "daemon".to_string();
    let hit = event(
        &other(),
        9,
        EventKind::Message {
            body: "the daemon build is green".to_string(),
        },
    );
    state.apply_reply(
        RequestTag::Search(GUILD),
        Ok(Reply::Search(vec![SearchHit {
            guild_id: GUILD,
            channel_id: GENERAL,
            event: hit,
            body: "the daemon build is green".to_string(),
        }])),
    );
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
}

#[test]
fn reply_and_edit_banners_render() {
    let ctx = context();
    let mut state = populated_state();
    let target = state.messages[0].event_id;
    state.reply_to = Some((target, other().author_id(), "quoted body".to_string()));
    render(&ctx, &mut state, [1180.0, 760.0]);

    state.reply_to = None;
    state.editing = Some((target, "editing this body".to_string()));
    render(&ctx, &mut state, [1180.0, 760.0]);
}

#[test]
fn a_deleted_message_renders_its_tombstone() {
    let ctx = context();
    let mut state = populated_state();
    let target = state.messages[0].event_id;
    state.apply_event(DaemonEvent::Event {
        guild_id: GUILD,
        event: event(&other(), 20, EventKind::MessageDeleted { target }),
        local: false,
    });
    render(&ctx, &mut state, [1180.0, 760.0]);
}

#[test]
fn unknown_authors_render_with_short_ids() {
    let ctx = context();
    let mut state = populated_state();
    state.members.clear();
    state.apply_event(DaemonEvent::Event {
        guild_id: GUILD,
        event: event(
            &Identity::from_seed([200u8; 32]),
            30,
            EventKind::Message {
                body: "no roster entry".to_string(),
            },
        ),
        local: false,
    });
    render(&ctx, &mut state, [1180.0, 760.0]);
}

#[test]
fn pathological_bodies_do_not_panic_the_renderer() {
    let ctx = context();
    let mut state = populated_state();
    let bodies = [
        "**".to_string(),
        "```".to_string(),
        "```\nunterminated".to_string(),
        "[link](".to_string(),
        "@".to_string(),
        "\u{0}\u{1}\u{2}".to_string(),
        "a".repeat(20_000),
        "\u{1f44d}".repeat(500),
    ];
    for (index, body) in bodies.into_iter().enumerate() {
        state.apply_event(DaemonEvent::Event {
            guild_id: GUILD,
            event: event(&other(), 100 + index as u64, EventKind::Message { body }),
            local: false,
        });
    }
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
}

#[test]
fn unicode_names_and_channels_render() {
    let ctx = context();
    let mut state = with_guilds();
    state.apply_reply(
        RequestTag::ChannelTree(GUILD),
        Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
            categories: Vec::new(),
            channels: vec![channel_view(GENERAL, "\u{1f680}-launch")],
        })),
    );
    state.apply_reply(
        RequestTag::Members(GUILD),
        Ok(Reply::Members(vec![member(&other(), "\u{5f20}\u{4e09}")])),
    );
    state.apply_event(DaemonEvent::Event {
        guild_id: GUILD,
        event: event(
            &other(),
            1,
            EventKind::Message {
                body: "shipping today \u{1f389}".to_string(),
            },
        ),
        local: false,
    });
    render(&ctx, &mut state, [1180.0, 760.0]);
}

#[test]
fn a_guild_without_an_author_id_renders() {
    // This is the path that used to return a reference to a temporary for the
    // avatar seed.
    let ctx = context();
    let mut state = with_guilds();
    state.identity = None;
    render(&ctx, &mut state, [1180.0, 760.0]);
}

#[test]
fn rendering_is_stable_across_many_frames() {
    let ctx = context();
    let mut state = populated_state();
    for _ in 0..30 {
        render(&ctx, &mut state, [1180.0, 760.0]);
    }
}

#[test]
fn every_preset_renders_and_the_switch_takes_effect() {
    use ovvc_gui::theme::{Palette, Preset};

    for preset in Preset::all() {
        let ctx = Context::default();
        ovvc_gui::theme::install(&ctx);
        // The same call the settings tab and the wizard make on a click.
        ovvc_gui::theme::apply(&ctx, *preset);
        assert_eq!(ovvc_gui::theme::active(&ctx), *preset);

        let mut state = populated_state();
        state.screen = ScreenView::Settings;
        state.settings_tab = SettingsTab::Preferences;
        render(&ctx, &mut state, [1180.0, 760.0]);
        render(&ctx, &mut state, [320.0, 240.0]);

        // The drawing code reads the palette from the context, so the frame
        // above painted with the preset that was just installed.
        assert_eq!(
            ovvc_gui::theme::palette(&ctx),
            Palette::from(&preset.theme())
        );
    }
}

#[test]
fn switching_back_to_phosphor_restores_the_default_palette() {
    let ctx = Context::default();
    ovvc_gui::theme::install(&ctx);
    let phosphor = ovvc_gui::theme::palette(&ctx);

    ovvc_gui::theme::apply(&ctx, ovvc_gui::theme::Preset::Paper);
    assert_ne!(ovvc_gui::theme::palette(&ctx), phosphor);

    ovvc_gui::theme::apply(&ctx, ovvc_gui::theme::Preset::Phosphor);
    assert_eq!(ovvc_gui::theme::palette(&ctx), phosphor);
}

#[test]
fn a_search_jump_lands_on_the_hit_or_points_to_older_history() {
    let ctx = context();
    let mut state = populated_state();
    let target = state.messages[1].event_id;
    state.jump_to = Some(target);
    state.notice = None;
    render(&ctx, &mut state, SIZES[0]);
    assert_eq!(state.jump_to, None, "the jump was not consumed");
    assert!(
        state.notice.is_none(),
        "a hit that is loaded should not warn: {:?}",
        state.notice
    );

    // A hit older than the page kept in memory must clear itself and tell the
    // reader how to reach it, instead of pinning every later frame to a
    // message that is not there.
    state.jump_to = Some(EventId([0xEE; 32]));
    state.notice = None;
    render(&ctx, &mut state, SIZES[0]);
    assert_eq!(state.jump_to, None, "an unfound jump was not cleared");
    assert!(
        state
            .notice
            .as_deref()
            .unwrap_or_default()
            .contains("older than the loaded history"),
        "the missing hit was not explained: {:?}",
        state.notice
    );
}

// --- profiles and direct messages -----------------------------------------

#[test]
fn profile_dialogs_render_for_another_member_and_self_editing() {
    let ctx = context();
    let mut state = populated_state();

    // Another member's read-only profile, with the daemon-resolved counts.
    state.open_profile(GUILD, other().author_id());
    state.apply_reply(
        RequestTag::MemberProfile {
            guild_id: GUILD,
            author: other().author_id(),
        },
        Ok(Reply::Member(profile(&other(), "Ada"))),
    );
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
    assert!(!state.profile_editing);
    assert_eq!(
        state
            .profile
            .as_ref()
            .map(|profile| profile.display_name.as_str()),
        Some("Ada")
    );

    // Your own profile can be switched into edit mode and saved.
    state.open_profile(GUILD, me().author_id());
    state.apply_reply(
        RequestTag::MemberProfile {
            guild_id: GUILD,
            author: me().author_id(),
        },
        Ok(Reply::Member(profile(&me(), "Conleth"))),
    );
    state.begin_profile_edit();
    state.profile_about = "  a draft about  ".to_string();
    state.profile_pronouns = " they/them ".to_string();
    state.profile_links = " https://example.com/new \n".to_string();
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
    let save = state.profile_save_request().expect("a valid draft");
    assert_eq!(
        save,
        Action::SaveProfile {
            guild_id: GUILD,
            about: "a draft about".to_string(),
            pronouns: "they/them".to_string(),
            links: vec!["https://example.com/new".to_string()],
            avatar: None,
        }
    );
}

#[test]
fn settings_edit_profile_opens_the_editor() {
    use egui_kittest::kittest::Queryable;

    let mut state = populated_state();
    state.screen = ScreenView::Settings;
    state.settings_tab = SettingsTab::User;
    state.identity = Some(me().author_id());
    state.selected_guild = Some(GUILD);
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("Edit your bio and links")
        .expect("the bio row needs an edit control")
        .click();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::EditProfile { guild_id, author }
                if *guild_id == GUILD && *author == me().author_id()
        )),
        "the edit control did not ask for the profile editor: {:?}",
        actions.borrow()
    );
}

#[test]
fn the_direct_message_state_and_window_render() {
    let ctx = context();
    let dm = GuildMeta {
        id: GuildId([6; 32]),
        name: "ada, grace".to_string(),
        founder: me().author_id(),
        created_at: 1_700_000_100,
    };
    let dm_channel = ChannelId([7; 16]);
    let peer = MemberInfo {
        guild_id: dm.id,
        author: other().author_id(),
        display_name: "Ada".to_string(),
        joined_at: 1_700_000_000,
    };
    let mut state = populated_state();
    state.apply_reply(
        RequestTag::DirectMessages,
        Ok(Reply::DirectMessages(vec![DirectConversation {
            guild: dm.clone(),
            peer: peer.clone(),
        }])),
    );
    state.dm_unread.insert(dm.id, 2);

    // A listed conversation is state even while the window is closed.
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
    assert_eq!(state.direct_messages.len(), 1);
    assert_eq!(state.dm_unread_for(dm.id), 2);

    // Selecting it switches the header and status bar to `dm:Ada` and loads
    // its one channel and two-person roster.
    state.select_guild(dm.id);
    state.apply_reply(
        RequestTag::ChannelTree(dm.id),
        Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
            categories: Vec::new(),
            channels: vec![ovvc_core::ChannelView {
                id: dm_channel,
                guild_id: dm.id,
                name: "direct".to_string(),
                created_by: me().author_id(),
                created_at: 1_700_000_100,
                kind: ovvc_core::ChannelKind::Text,
                parent: None,
            }],
        })),
    );
    state.apply_reply(
        RequestTag::Members(dm.id),
        Ok(Reply::Members(vec![
            member(&me(), "Conleth"),
            MemberInfo {
                guild_id: dm.id,
                ..peer
            },
        ])),
    );
    state.apply_event(DaemonEvent::Presence {
        guild_id: dm.id,
        author: other().author_id(),
        status: PresenceStatus::Online,
    });
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
    assert_eq!(
        state
            .selected_dm()
            .map(|conversation| conversation.guild.id),
        Some(dm.id)
    );
    assert!(!state.members.is_empty());

    // The DM itself now renders in its own window, not in the commune.
    let mut harness = dm_harness(dm_window_state(), [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("Ada")),
        "the DM window did not list the conversation: {texts:?}"
    );
}

#[test]
fn a_late_profile_reply_for_a_closed_dialog_renders() {
    let ctx = context();
    let mut state = populated_state();
    state.open_profile(GUILD, other().author_id());
    state.close_profile();
    state.apply_reply(
        RequestTag::MemberProfile {
            guild_id: GUILD,
            author: other().author_id(),
        },
        Ok(Reply::Member(profile(&other(), "Ada"))),
    );
    assert!(
        state.profile.is_none(),
        "the closed dialog kept a late reply"
    );
    assert_eq!(state.dialog, Dialog::None);
    render(&ctx, &mut state, SIZES[0]);
}

#[test]
fn a_failed_profile_read_renders_the_unavailable_state() {
    let ctx = context();
    let mut state = populated_state();
    let unknown = Identity::from_seed([200u8; 32]);
    state.open_profile(GUILD, unknown.author_id());
    state.profile_loading = true;
    state.profile_stale = false;
    state.apply_reply(
        RequestTag::MemberProfile {
            guild_id: GUILD,
            author: unknown.author_id(),
        },
        Err(ovvc_ipc::IpcError::not_found("member not found")),
    );
    assert!(!state.profile_loading);
    assert!(
        !state.profile_stale,
        "a failed read must not retry by itself"
    );
    assert_eq!(state.error.as_deref(), Some("member not found"));
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
}

// --- hover stability -------------------------------------------------------
//
// The reply control used to be inserted into the header only while the row was
// hovered, which let its own appearance move the timestamp and, with the
// one-frame hover lag, made the button flicker. This test drives a real
// pointer through the AccessKit tree across several frames and requires the
// control's rectangle to stay put.

#[test]
fn the_message_actions_are_hidden_at_rest_and_revealed_on_hover_and_focus() {
    use egui_kittest::kittest::{NodeT, Queryable};

    // The newest row is the one that is certainly on screen at 760x480, where
    // the transcript starts scrolled to the bottom.
    let last_event = event(
        &me(),
        3,
        EventKind::Message {
            body: "Here is the snippet:\n```rust\nfn main() {\n    println!(\"hi\");\n}\n```"
                .to_string(),
        },
    )
    .id()
    .expect("event id");
    let row_id = ovvc_gui::ui::message_row_focus_id(last_event);

    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut harness = harness_with(populated_state(), size);
        harness.run();

        // At rest the band is absent: no fill, no border and, most importantly,
        // no controls in the accessibility tree.
        assert!(
            harness
                .query_all_by_label("Reply to this message")
                .next()
                .is_none(),
            "the action band must be absent at rest at {size:?}"
        );

        // The last `Conleth` label is the newest message's username; the
        // current-user card has the same name earlier in the tree.
        let anchor_rect = harness
            .query_all_by_label("Conleth")
            .last()
            .unwrap_or_else(|| panic!("the newest message is missing at {size:?}"))
            .rect();

        // Hover shows the band on the row that the pointer is over.
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(anchor_rect.center()));
        harness.step();
        harness.step();
        let first = harness
            .query_all_by_label("Reply to this message")
            .next()
            .unwrap_or_else(|| panic!("the band did not appear on hover at {size:?}"))
            .rect();
        assert!(
            !harness
                .query_all_by_label("Reply to this message")
                .next()
                .expect("reply control")
                .accesskit_node()
                .is_disabled(),
            "the reply control should be live on hover at {size:?}"
        );

        // Hover must not oscillate: the row height and the control stay put.
        for frame in 0..6 {
            harness.step();
            let reply = harness
                .query_all_by_label("Reply to this message")
                .next()
                .unwrap_or_else(|| panic!("the band vanished on frame {frame} at {size:?}"));
            assert_eq!(reply.rect(), first, "the band moved on frame {frame}");
            assert_eq!(
                harness
                    .query_all_by_label("Conleth")
                    .last()
                    .expect("newest message")
                    .rect(),
                anchor_rect,
                "the message row moved on frame {frame}"
            );
        }

        // Leaving the row hides it again.
        harness
            .input_mut()
            .events
            .push(egui::Event::PointerMoved(egui::pos2(1.0, 1.0)));
        harness.step();
        harness.step();
        assert!(
            harness
                .query_all_by_label("Reply to this message")
                .next()
                .is_none(),
            "the band must hide when the pointer leaves the row at {size:?}"
        );

        // Keyboard focus on the row reveals the same controls.
        harness
            .ctx
            .memory_mut(|memory| memory.request_focus(row_id));
        harness.step();
        harness.step();
        assert!(
            harness
                .query_all_by_label("Reply to this message")
                .next()
                .is_some(),
            "keyboard focus must reveal the band at {size:?}"
        );
        harness
            .ctx
            .memory_mut(|memory| memory.surrender_focus(row_id));
    }
}

#[test]
fn the_type_scale_has_no_literal_sizes_in_the_gui_source() {
    for (name, source) in [
        ("ui.rs", include_str!("../src/ui.rs")),
        ("widgets.rs", include_str!("../src/widgets.rs")),
        ("startup_ui.rs", include_str!("../src/startup_ui.rs")),
        ("dm_window.rs", include_str!("../src/dm_window.rs")),
    ] {
        for (line_no, line) in source.lines().enumerate() {
            let compact: String = line.chars().filter(|c| !c.is_whitespace()).collect();
            for needle in [".size(", "FontId::monospace(", "FontId::new("] {
                if let Some(position) = compact.find(needle) {
                    let rest = &compact[position + needle.len()..];
                    assert!(
                        !rest
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_digit() || c == '.'),
                        "{name}:{} still has a literal text size: {}",
                        line_no + 1,
                        line.trim()
                    );
                }
            }
        }
        // The gate's own acceptance grep: no off-scale size survives.
        for banned in [".size(9.0)", ".size(15.0)", ".size(18.0)", ".size(24.0)"] {
            assert!(
                !source.replace(' ', "").contains(banned),
                "{name} still contains {banned}"
            );
        }
    }
}

#[test]
fn the_top_bar_reads_dms_find_then_the_field_at_280() {
    use egui_kittest::kittest::Queryable;

    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut harness = harness_with(populated_state(), size);
        harness.run();
        let dms = harness
            .query_by_label("direct messages")
            .expect("the direct-message entry")
            .rect();
        let find = harness
            .query_by_label("find:")
            .expect("the find label")
            .rect();
        let field = harness
            .query_by_role(egui::accesskit::Role::TextInput)
            .expect("the search field")
            .rect();
        assert!(
            dms.min.x < find.min.x && find.min.x < field.min.x,
            "the top bar order should be `[dms] find: field`, got dms {dms:?}, find {find:?}, field {field:?} at {size:?}"
        );
        assert_eq!(
            field.width(),
            ovvc_gui::metrics::SEARCH_W,
            "the search field should be 280 wide at {size:?}"
        );
    }
}

#[test]
fn the_guild_rail_badges_the_unread_communes_and_not_the_selected_one() {
    let studio = GuildId([2; 32]);
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = populated_state();
        state.apply_reply(
            RequestTag::Guilds,
            Ok(Reply::Guilds(vec![
                guild(),
                GuildMeta {
                    id: studio,
                    name: "studio".to_string(),
                    founder: me().author_id(),
                    created_at: 1_700_000_000,
                },
            ])),
        );
        state.apply_reply(
            RequestTag::Unread(studio),
            Ok(Reply::Unread(HashMap::from([(ChannelId([9; 16]), 2)]))),
        );
        let mut harness = harness_with(state, size);
        harness.run();
        let texts = visible_texts(&harness);
        assert!(
            texts.iter().any(|text| text == "[2] studio (2)"),
            "the unselected commune should carry its unread count at {size:?}: {texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("[1] The Guild (")),
            "the selected commune tab must stay plain at {size:?}: {texts:?}"
        );
    }
}

#[test]
fn the_invite_dialog_is_centred_and_has_a_close_control() {
    use egui_kittest::kittest::Queryable;

    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = populated_state();
        state.dialog = Dialog::Invite;
        state.invite_code = "ovvc1-invite-code-that-is-long-enough-to-wrap".to_string();
        let mut harness = harness_with(state, size);
        harness.run();
        let close = harness
            .query_by_label("close")
            .unwrap_or_else(|| panic!("the invite dialog has no close control at {size:?}"))
            .rect();
        assert!(
            close.min.x > size[0] * 0.2,
            "the invite dialog is still pinned to the left at {size:?}: {close:?}"
        );
        harness
            .query_by_label("close")
            .expect("close control")
            .click();
        harness.run();
        assert_eq!(
            harness.state().dialog,
            Dialog::None,
            "closing the invite should dismiss the dialog at {size:?}"
        );
    }
}

#[test]
fn setup_collects_a_bio_without_a_pronouns_option() {
    use egui_kittest::kittest::Queryable;

    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut identity = harness_with(wizard_state(WizardStep::Identity), size);
        identity.run();
        assert!(
            identity.query_all_by_label("pronouns").next().is_none(),
            "step 01 still offers pronouns at {size:?}"
        );

        let mut profile = harness_with(wizard_state(WizardStep::Profile), size);
        profile.run();
        assert!(
            profile.query_all_by_label("bio").next().is_some(),
            "step 02 is missing the bio field at {size:?}"
        );
    }
}

// --- real rasterization ----------------------------------------------------
//
// `render` above runs the layout and paint code but throws the shapes away.
// These tests hand the same frames to egui's wgpu test renderer, so the whole
// pipeline runs: fonts, shaping, colours, clipping and the final pixel buffer.
// They need no window: the renderer is headless and prefers the Vulkan
// software rasterizer.

mod raster {
    use std::collections::HashSet;

    use egui_kittest::Harness;
    use ovvc_gui::theme::Palette;

    use super::*;

    struct Image {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    }

    impl Image {
        fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
            let offset = ((y * self.width + x) * 4) as usize;
            self.pixels[offset..offset + 4]
                .try_into()
                .expect("four channels")
        }

        fn unique_colors(&self) -> usize {
            self.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .copied()
                .collect::<HashSet<_>>()
                .len()
        }

        fn count_near(&self, color: [u8; 4], tolerance: u8) -> usize {
            self.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| {
                    pixel
                        .iter()
                        .zip(color.iter())
                        .all(|(a, b)| a.abs_diff(*b) <= tolerance)
                })
                .count()
        }

        fn dark_pixels(&self) -> usize {
            self.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| pixel[0] < 32 && pixel[1] < 32 && pixel[2] < 32)
                .count()
        }

        fn bright_pixels(&self) -> usize {
            self.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| pixel[0] > 160 && pixel[1] > 160 && pixel[2] > 160)
                .count()
        }

        fn differing(&self, other: &Self) -> usize {
            assert_eq!((self.width, self.height), (other.width, other.height));
            self.pixels
                .as_chunks::<4>()
                .0
                .iter()
                .zip(other.pixels.as_chunks::<4>().0.iter())
                .filter(|(a, b)| a != b)
                .count()
        }
    }

    /// Run the real `ui::draw` through the real egui painter and read the
    /// resulting RGBA frame back out of the software GPU.
    fn rasterize(mut state: AppState, size: [f32; 2]) -> Image {
        let mut harness = Harness::builder()
            .with_size(egui::vec2(size[0], size[1]))
            .with_context_setup(ovvc_gui::theme::install)
            .with_max_steps(8)
            .renderer(headless::renderer())
            .build_ui(move |ui| {
                let mut actions = Vec::new();
                ovvc_gui::ui::draw(ui, &mut state, &mut actions);
            });
        harness.run();
        let image = harness.render().expect("headless wgpu render");
        Image {
            width: image.width(),
            height: image.height(),
            pixels: image.as_raw().clone(),
        }
    }

    fn color(color: egui::Color32) -> [u8; 4] {
        color.to_array()
    }

    #[test]
    fn a_populated_window_rasterizes_palette_text_and_code() {
        let image = rasterize(populated_state(), [1180.0, 760.0]);
        assert_eq!((image.width, image.height), (1180, 760));

        let palette = Palette::default();
        let unique = image.unique_colors();
        assert!(unique > 48, "only {unique} distinct colours were rendered");

        // The terminal theme is dark; the screenshot must be too.
        assert!(
            image.dark_pixels() > image.pixels.len() / 4 / 4,
            "less than a quarter of the frame is the dark terminal background"
        );
        // Glyphs, borders and the accent all need bright pixels.
        assert!(
            image.bright_pixels() > 1_000,
            "only {} bright text/border pixels",
            image.bright_pixels()
        );

        // Chrome, body text and the accent are all painted with palette
        // colours. Allow a little tolerance for the sRGB conversion.
        assert!(
            image.count_near(color(palette.panel), 10) > 500,
            "panel colour missing"
        );
        assert!(
            image.count_near(color(palette.chat), 10) > 5_000,
            "chat colour missing"
        );
        assert!(
            image.count_near(color(palette.text), 12) > 500,
            "text colour missing"
        );
        assert!(
            image.count_near(color(palette.accent), 16) > 50,
            "accent colour missing"
        );
        // `populated_state` contains a fenced Rust block, so its background
        // has to be visible in the raster output.
        assert!(
            image.count_near(color(palette.code_bg), 10) > 100,
            "code-block background missing"
        );

        // The top chrome must differ from the transcript body.
        let top = image.pixel(4, 4);
        let middle = image.pixel(image.width / 2, image.height / 2);
        assert_ne!(
            top, middle,
            "top bar and transcript painted the same colour"
        );
    }

    #[test]
    fn different_states_and_sizes_produce_different_pixels() {
        let offline = rasterize(
            {
                let mut state = AppState::new();
                state.daemon_error = Some("connection refused".to_string());
                state
            },
            [900.0, 600.0],
        );
        let guilds = rasterize(with_guilds(), [900.0, 600.0]);
        let populated = rasterize(populated_state(), [900.0, 600.0]);

        assert_eq!((offline.width, offline.height), (900, 600));
        assert_eq!((guilds.width, guilds.height), (900, 600));
        assert_eq!((populated.width, populated.height), (900, 600));
        assert!(
            offline.differing(&guilds) > 5_000,
            "onboarding and guild list rendered almost identically"
        );
        assert!(
            guilds.differing(&populated) > 5_000,
            "empty and populated transcripts rendered almost identically"
        );
    }

    #[test]
    fn a_full_page_view_replaces_the_chat() {
        let base = rasterize(populated_state(), [1180.0, 760.0]);
        let settings = rasterize(
            {
                let mut state = populated_state();
                state.screen = ScreenView::Settings;
                state.settings_tab = SettingsTab::Preferences;
                state
            },
            [1180.0, 760.0],
        );
        assert!(
            base.differing(&settings) > 20_000,
            "opening settings changed only {} pixels",
            base.differing(&settings)
        );
    }

    #[test]
    fn a_synthetic_busy_state_rasterizes_the_loading_grid() {
        // An empty transcript keeps the history marker at the top of the
        // scroll area, where this busy-state screenshot can be read back.
        let idle = rasterize(
            {
                let mut state = populated_state();
                state.messages.clear();
                state
            },
            [900.0, 600.0],
        );
        let busy = rasterize(
            {
                let mut state = populated_state();
                state.messages.clear();
                state.history_loading = true;
                state
            },
            [900.0, 600.0],
        );

        let changed = idle.differing(&busy);
        assert!(
            changed > 100,
            "the loading grid changed only {changed} pixels"
        );

        let palette = Palette::default();
        assert!(
            busy.count_near(color(palette.accent), 16) > 0,
            "the busy state painted no accent cell"
        );
        assert!(
            busy.count_near(color(palette.accent_dim), 16) > 0
                || busy.count_near(color(palette.faint), 16) > 0,
            "the busy state painted no theme-mapped cell"
        );

        // The harness can hand back the real raster, so a screenshot can be
        // kept as evidence without a window: set OVVC_GUI_SCREENSHOT=/path.png.
        if let Some(path) = std::env::var_os("OVVC_GUI_SCREENSHOT") {
            image::save_buffer(
                &path,
                &busy.pixels,
                busy.width,
                busy.height,
                image::ColorType::Rgba8,
            )
            .expect("write the busy-state screenshot");
        }
    }
}

/// Design-review screenshots of every state the parity checklist covers.
#[test]
fn parity_screenshots_are_written() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/design-preview/current");
    std::fs::create_dir_all(&dir).expect("create the parity screenshot directory");
    for (name, state) in parity_states() {
        let path = dir.join(format!("{name}.png"));
        write_parity_screenshot(&path, state);
        let len = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        assert!(len > 0, "{name} produced an empty screenshot");
    }

    // The DM window is a second viewport, so it has its own draw entry and is
    // not reached through `ui::draw`.
    let mut dm = dm_harness(dm_window_state(), [1180.0, 760.0]);
    dm.run();
    let image = dm.render().expect("render the DM window");
    image
        .save(dir.join("dm-window.png"))
        .expect("write the DM window screenshot");
    std::fs::write(dir.join("dm-window.txt"), visible_texts(&dm).join("\n"))
        .expect("write the DM window text dump");
}

/// The fixture is only a parity reference if it still draws the board's copy.
/// This fails when a change renames, reorders or drops one of those strings, so
/// a diff number can never drift away from the frame it is measured against.
#[test]
fn the_design_fixture_draws_the_board_copy() {
    let texts = parity_visible_texts(design_parity_state());
    let all = texts.join("\n");
    for expected in [
        "-- late night devs --",
        "[1] late night devs",
        "[2] studio (3)",
        "[3] field notes",
        "4 people online",
        "#general",
        "[2 unread]",
        "2026-11-16",
        "21:04",
        "21:06",
        "21:08",
        "the new loading screen looks much smoother now.",
        "| re <Ada>: the new loading screen looks much smoother now.",
        "it also feels faster on my machine.",
        "voice sounds clear on my end now.",
        "[edited]",
        "[mention]",
        "[+1 3]",
        "[:joy: 1]",
        "-- Ada is typing",
        "members 3",
    ] {
        assert!(
            all.contains(expected),
            "the design fixture lost {expected:?}"
        );
    }
}

fn write_parity_screenshot(path: &std::path::Path, state: AppState) {
    let mut harness = parity_harness(state);
    harness.run();
    let image = harness.render().expect("render a parity screenshot");
    image.save(path).expect("write a parity screenshot");
    let texts = visible_texts(&harness);
    std::fs::write(path.with_extension("txt"), texts.join("\n"))
        .expect("write the parity text dump");
}

/// Render every shipped screen at the OpenPencil frame size.
///
/// The kittest harness wraps the app in an 8 px outer margin, so the native
/// size is the design size plus 16 px on each axis; the comparison crops the
/// margin back off. These files are the app side of the per-screen diff.
#[test]
fn design_size_screenshots_are_written() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/design-preview/design-size");
    std::fs::create_dir_all(&dir).expect("create the design-size directory");
    let screens: Vec<(&str, AppState, [f32; 2])> = vec![
        ("main-chat", design_parity_state(), [1920.0, 1080.0]),
        ("dm", dm_state(), [1920.0, 1080.0]),
        (
            "voice",
            voice_state(true, DetailLevel::Simple),
            [1920.0, 1080.0],
        ),
        ("video", voice_grid_state(false), [1920.0, 1080.0]),
        (
            "settings",
            settings_state(SettingsTab::User, DetailLevel::Simple),
            [1920.0, 1080.0],
        ),
        (
            "setup",
            wizard_state(WizardStep::Identity),
            [1920.0, 1080.0],
        ),
        ("diagnostics", diagnostics_state(), [1920.0, 1080.0]),
        ("network-map", network_map_state(), [1180.0, 760.0]),
    ];
    for (name, state, size) in screens {
        let image = render_design_size(state, size);
        image
            .save(dir.join(format!("{name}.png")))
            .expect("write a design-size screenshot");
    }

    let now = Instant::now();
    let startup = Startup::new(Plugins { allowed: 0 }, now);
    // A guild is selected so the subtitle shows the join line the board draws
    // instead of repeating the title.
    let loader_state = populated_state();
    let mut harness = egui_kittest::Harness::builder()
        .with_size(vec2(380.0 + 16.0, 244.0 + 16.0))
        .with_context_setup(ovvc_gui::theme::install)
        .with_max_steps(8)
        .with_accessibility_check(false)
        .renderer(headless::renderer())
        .build_ui_state(
            move |ui, startup| {
                let mut actions = Vec::new();
                ovvc_gui::startup_ui::draw(ui, startup, &loader_state, &mut actions, now);
            },
            startup,
        );
    harness.run();
    let image = harness.render().expect("render the startup loader");
    crop_design_margin(&image, [380, 244])
        .save(dir.join("startup-loader.png"))
        .expect("write the startup loader screenshot");
}

fn render_design_size(state: AppState, size: [f32; 2]) -> image::RgbaImage {
    let mut harness = egui_kittest::Harness::builder()
        .with_size(vec2(size[0] + 16.0, size[1] + 16.0))
        .with_context_setup(ovvc_gui::theme::install)
        .with_max_steps(8)
        .with_accessibility_check(false)
        .renderer(headless::renderer())
        .build_ui_state(
            |ui, state| {
                let mut actions = Vec::new();
                ovvc_gui::ui::draw(ui, state, &mut actions);
            },
            state,
        );
    harness.run();
    let image = harness.render().expect("render a design-size screenshot");
    crop_design_margin(&image, [size[0] as u32, size[1] as u32])
}

fn crop_design_margin(image: &image::RgbaImage, size: [u32; 2]) -> image::RgbaImage {
    image::imageops::crop_imm(image, 8, 8, size[0], size[1]).to_image()
}

/// The screenshot harness is for raster comparison, not accessibility
/// assertions. The invite code field currently has no accessible name; the
/// utility-screen task fixes that with its own test.
fn parity_harness(state: AppState) -> egui_kittest::Harness<'static, AppState> {
    egui_kittest::Harness::builder()
        .with_size(egui::vec2(1180.0, 760.0))
        .with_context_setup(ovvc_gui::theme::install)
        .with_max_steps(8)
        .with_accessibility_check(false)
        .renderer(headless::renderer())
        .build_ui_state(
            |ui, state| {
                let mut actions = Vec::new();
                ovvc_gui::ui::draw(ui, state, &mut actions);
            },
            state,
        )
}

fn parity_visible_texts(state: AppState) -> Vec<String> {
    let mut harness = parity_harness(state);
    harness.run();
    visible_texts(&harness)
}

#[cfg(not(feature = "unbacked-ui"))]
#[test]
fn the_forum_channel_kind_is_absent_by_default() {
    let mut state = populated_state();
    state.dialog = Dialog::CreateChannel;
    let texts = parity_visible_texts(state);
    assert!(
        !texts
            .iter()
            .any(|text| text.to_lowercase().contains("forum")),
        "a default build must not offer a forum channel without a thread view: {texts:?}"
    );
}

#[cfg(feature = "unbacked-ui")]
#[test]
fn the_forum_channel_kind_is_present_with_the_feature() {
    let mut state = populated_state();
    state.dialog = Dialog::CreateChannel;
    let texts = parity_visible_texts(state);
    assert!(
        texts
            .iter()
            .any(|text| text.to_lowercase().contains("forum")),
        "the design-review build should show the forum channel kind: {texts:?}"
    );
}

#[cfg(not(feature = "unbacked-ui"))]
#[test]
fn a_default_build_has_no_placeholder_copy() {
    let banned = [
        "not implemented",
        "coming soon",
        "tbd",
        "no thread ui yet",
        "initials in v0.1",
    ];
    let mut states = parity_states();
    let mut forum = populated_state();
    forum.channels[1].kind = ChannelKind::Forum;
    forum.selected_channel = Some(OFFTOPIC);
    states.push(("forum", forum));
    let mut create_forum = populated_state();
    create_forum.dialog = Dialog::CreateChannel;
    create_forum.channel_kind = ChannelKind::Forum;
    states.push(("create-forum", create_forum));

    for (name, state) in states {
        let texts = parity_visible_texts(state);
        for phrase in banned {
            assert!(
                !texts
                    .iter()
                    .any(|text| text.to_lowercase().contains(phrase)),
                "{name} contains {phrase:?}: {texts:?}"
            );
        }
    }
}

fn parity_states() -> Vec<(&'static str, AppState)> {
    vec![
        ("main-chat", populated_state()),
        ("main-chat-expert", expert_state()),
        (
            "settings-user",
            settings_state(SettingsTab::User, DetailLevel::Simple),
        ),
        ("settings-voice-video", voice_settings_state()),
        (
            "settings-privacy",
            settings_state(SettingsTab::Privacy, DetailLevel::Simple),
        ),
        (
            "settings-notifications",
            settings_state(SettingsTab::Notifications, DetailLevel::Simple),
        ),
        (
            "settings-accessibility",
            settings_state(SettingsTab::Accessibility, DetailLevel::Simple),
        ),
        (
            "settings-keybinds",
            settings_state(SettingsTab::Keybinds, DetailLevel::Simple),
        ),
        (
            "settings-advanced",
            settings_state(SettingsTab::Advanced, DetailLevel::Simple),
        ),
        (
            "settings-network",
            settings_state(SettingsTab::Overview, DetailLevel::Simple),
        ),
        (
            "settings-preferences",
            settings_state(SettingsTab::Preferences, DetailLevel::Simple),
        ),
        ("setup-identity", wizard_state(WizardStep::Identity)),
        ("setup-profile", wizard_state(WizardStep::Profile)),
        ("setup-theme", wizard_state(WizardStep::Theme)),
        ("setup-voice-video", wizard_state(WizardStep::VoiceVideo)),
        ("setup-network", wizard_state(WizardStep::Network)),
        ("setup-review", wizard_state(WizardStep::Review)),
        ("voice-joined", voice_state(true, DetailLevel::Simple)),
        ("voice-not-joined", voice_state(false, DetailLevel::Simple)),
        ("voice-expert", voice_state(true, DetailLevel::Expert)),
        ("network-map", network_map_state()),
        ("diagnostics", diagnostics_state()),
        ("empty", connected_state()),
        (
            "theme-picker",
            settings_state(SettingsTab::Preferences, DetailLevel::Simple),
        ),
        ("invite", invite_state()),
        ("search", search_state()),
        ("errors", errors_state()),
    ]
}

/// The errors dialog with a mixed list. The messages carry a peer id and a
/// path so the screenshot proves those never reach the dialog text.
fn errors_state() -> AppState {
    let mut state = populated_state();
    state.apply_event(DaemonEvent::Diagnostic(
        Diagnostic::operational("peer 3f2a connection failed at /tmp/ovvc/daemon.log")
            .with_context("network")
            .with_log_path("/tmp/ovvc/daemon.log"),
    ));
    state.push_diagnostic(&Diagnostic::user("a role name cannot be empty").with_context("roles"));
    state.dialog = Dialog::Errors;
    state.error_selected = Some("OVVC-E-0101".to_string());
    state
}

fn expert_state() -> AppState {
    let mut state = populated_state();
    state.detail_level = DetailLevel::Expert;
    state
}

fn settings_state(tab: SettingsTab, level: DetailLevel) -> AppState {
    let mut state = populated_state();
    state.screen = if tab.scope() == SettingsScope::Commune {
        ScreenView::CommuneSettings
    } else {
        ScreenView::Settings
    };
    state.settings_tab = tab;
    state.detail_level = level;
    state
}

/// A guild-level signed event: role and moderation kinds have no channel.
fn guild_event(author: &Identity, seq: u64, kind: EventKind) -> SignedEvent {
    author
        .sign_body(EventBody {
            version: 2,
            guild_id: GUILD,
            channel_id: None,
            author: author.author_id(),
            seq,
            lamport: seq,
            timestamp: 1_700_000_000 + seq * 60,
            prev: None,
            kind,
        })
        .expect("sign guild event")
}

fn role_created(
    state: &mut AppState,
    seq: u64,
    id: u8,
    name: &str,
    colour: u32,
    position: u32,
    permissions: u64,
) -> ovvc_core::RoleId {
    let role_id = ovvc_core::RoleId([id; 16]);
    state.apply_event(DaemonEvent::Event {
        guild_id: GUILD,
        event: guild_event(
            &me(),
            seq,
            EventKind::RoleCreated {
                role_id,
                name: name.to_string(),
                colour,
                position,
                permissions,
                hoist: false,
            },
        ),
        local: false,
    });
    role_id
}

/// The selected commune with three real roles and Ada holding the moderator
/// role, so she (not the founder) is the manager in most role tests.
fn roles_state() -> AppState {
    let mut state = populated_state();
    state.capabilities.push(CAP_ROLE_WRITE.to_string());
    role_created(
        &mut state,
        100,
        1,
        "moderator",
        0x00_ff_00,
        10,
        ovvc_core::Permission::VIEW_CHANNEL
            | ovvc_core::Permission::SEND_MESSAGES
            | ovvc_core::Permission::MANAGE_MESSAGES
            | ovvc_core::Permission::MANAGE_ROLES,
    );
    let member_role = role_created(
        &mut state,
        101,
        2,
        "member",
        0x00_00_ff,
        5,
        ovvc_core::Permission::VIEW_CHANNEL | ovvc_core::Permission::SEND_MESSAGES,
    );
    role_created(
        &mut state,
        102,
        3,
        "admin",
        0x00_ff_ff,
        50,
        ovvc_core::Permission::VIEW_CHANNEL | ovvc_core::Permission::ADMINISTRATOR,
    );
    state.apply_event(DaemonEvent::Event {
        guild_id: GUILD,
        event: guild_event(
            &me(),
            103,
            EventKind::RoleAssigned {
                role_id: ovvc_core::RoleId([1; 16]),
                target: other().author_id(),
            },
        ),
        local: false,
    });
    state.identity = Some(other().author_id());
    state.screen = ScreenView::CommuneSettings;
    state.settings_tab = SettingsTab::Roles;
    state.roles.override_channel = Some(GENERAL);
    state.roles.selected_role = Some(member_role);
    state.roles.rename_to = "member".to_string();
    state
}

fn wizard_state(step: WizardStep) -> AppState {
    let mut state = populated_state();
    state.wizard_step = Some(step);
    state.wizard_name = "Conleth".to_string();
    state.wizard_theme_index = Some(0);
    state
}

fn voice_state(joined: bool, level: DetailLevel) -> AppState {
    let mut state = populated_state();
    state.detail_level = level;
    let voice_id = ChannelId([5; 16]);
    let mut voice_channel = state.channels[0].clone();
    voice_channel.id = voice_id;
    voice_channel.name = "standup".to_string();
    voice_channel.kind = ChannelKind::Voice;
    state.channels.push(voice_channel);
    state.selected_channel = Some(voice_id);
    if !joined {
        return state;
    }

    state.voice.guild = state.selected_guild;
    state.voice.channel = Some(voice_id);
    state.voice.audio = Some(VoiceAudioStats {
        backend: "pipewire".to_string(),
        captured: 480,
        packets: 24,
        played: 480,
        concealed: 0,
        lost: 0,
        decode_errors: 0,
        peers: 2,
        xruns: 0,
        latency_ms: 20,
        peak: 300,
        rms: 0.125,
        transport: "webrtc".to_string(),
        rtt_ms: 35,
        packets_lost: 12,
        relayed: true,
        e2ee: true,
        epoch: 1,
        e2ee_errors: 0,
        profile: VoiceProfile::Standard,
        allowed_profiles: ProfileSet::STANDARD,
        downlink_profile: None,
        media_key_schedule: ovvc_media::MediaKeySchedule::XWingV2,
        key_confirmed: true,
        bands: [0.0; VOICE_SPECTRUM_BANDS],
    });
    let local = me().author_id();
    let peer = other().author_id();
    state.voice.snapshots.insert(
        voice_id,
        VoiceSnapshot {
            channel_id: voice_id,
            call_id: CallId::for_channel(voice_id),
            members: vec![
                VoiceMember {
                    author: local,
                    joined_at_ms: 10,
                    last_seen_ms: 20,
                    state: VoiceMemberState {
                        speaking: true,
                        ..VoiceMemberState::default()
                    },
                    profiles: ProfileSet::STANDARD,
                },
                VoiceMember {
                    author: peer,
                    joined_at_ms: 11,
                    last_seen_ms: 21,
                    state: VoiceMemberState {
                        deafened: true,
                        ..VoiceMemberState::default()
                    },
                    profiles: ProfileSet::STANDARD,
                },
            ],
            topology: CallTopology::Star {
                hub: local,
                leaves: vec![peer],
            },
            hub: Some(local),
            scope: ovvc_core::CallScope::Star,
            hub_policy: ovvc_core::HubPolicy::elected(),
            key_epoch: 1,
            codec: None,
            started_at_ms: 10,
            updated_at_ms: 20,
            master: Some(local),
            backup: Some(peer),
            term: 1,
        },
    );
    state
}

fn fourth() -> Identity {
    Identity::from_seed([13u8; 32])
}

fn voice_grid_state(share: bool) -> AppState {
    let mut state = voice_state(true, DetailLevel::Simple);
    let voice_id = ChannelId([5; 16]);
    let local = me().author_id();
    let ada = other().author_id();
    let grace = third().author_id();
    let noah = fourth().author_id();
    let member_state = |speaking, video, screen_share| VoiceMemberState {
        speaking,
        video,
        screen_share,
        ..VoiceMemberState::default()
    };
    if let Some(snapshot) = state.voice.snapshots.get_mut(&voice_id) {
        snapshot.members = vec![
            VoiceMember {
                author: local,
                joined_at_ms: 10,
                last_seen_ms: 20,
                state: member_state(true, true, false),
                profiles: ProfileSet::STANDARD,
            },
            VoiceMember {
                author: ada,
                joined_at_ms: 11,
                last_seen_ms: 21,
                state: member_state(false, true, share),
                profiles: ProfileSet::STANDARD,
            },
            VoiceMember {
                author: grace,
                joined_at_ms: 12,
                last_seen_ms: 22,
                state: member_state(false, false, false),
                profiles: ProfileSet::STANDARD,
            },
            VoiceMember {
                author: noah,
                joined_at_ms: 13,
                last_seen_ms: 23,
                state: member_state(false, true, false),
                profiles: ProfileSet::STANDARD,
            },
        ];
    }
    state
}

fn voice_settings_state() -> AppState {
    let mut state = settings_state(SettingsTab::VoiceVideo, DetailLevel::Simple);
    state.capabilities = vec![
        ovvc_ipc::CAP_VIDEO_OPTIONS.to_string(),
        ovvc_ipc::CAP_VOICE_INPUT.to_string(),
        ovvc_ipc::CAP_SCREEN_AUDIO.to_string(),
    ];
    state.video_options = Some(VideoOptions::default());
    state.voice.audio = Some(VoiceAudioStats {
        backend: "null".to_string(),
        captured: 0,
        packets: 0,
        played: 0,
        concealed: 0,
        lost: 0,
        decode_errors: 0,
        peers: 0,
        xruns: 0,
        latency_ms: 0,
        peak: 14000,
        rms: 2600.0,
        transport: "webrtc".to_string(),
        rtt_ms: 0,
        packets_lost: 0,
        relayed: false,
        e2ee: true,
        epoch: 1,
        e2ee_errors: 0,
        profile: VoiceProfile::Standard,
        allowed_profiles: ProfileSet::STANDARD,
        downlink_profile: None,
        media_key_schedule: ovvc_media::MediaKeySchedule::XWingV2,
        key_confirmed: true,
        bands: [0.0; VOICE_SPECTRUM_BANDS],
    });
    state
}

fn network_map_state() -> AppState {
    let mut state = populated_state();
    state.screen = ScreenView::NetworkMap;
    state
}

fn diagnostics_state() -> AppState {
    let mut state = populated_state();
    state.screen = ScreenView::Diagnostics;
    state.apply_event(DaemonEvent::Diagnostic(
        Diagnostic::operational("attachment fetch failed")
            .with_context("storage")
            .with_log_path("/tmp/ovvc/daemon.log"),
    ));
    state
}

fn dm_state() -> AppState {
    let dm = GuildMeta {
        id: GuildId([6; 32]),
        name: "ada, grace".to_string(),
        founder: me().author_id(),
        created_at: 1_700_000_100,
    };
    let dm_channel = ChannelId([7; 16]);
    let peer = MemberInfo {
        guild_id: dm.id,
        author: other().author_id(),
        display_name: "Ada".to_string(),
        joined_at: 1_700_000_000,
    };
    let mut state = populated_state();
    state.apply_reply(
        RequestTag::DirectMessages,
        Ok(Reply::DirectMessages(vec![DirectConversation {
            guild: dm.clone(),
            peer: peer.clone(),
        }])),
    );
    state.dm_unread.insert(dm.id, 2);
    state.select_guild(dm.id);
    state.apply_reply(
        RequestTag::ChannelTree(dm.id),
        Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
            categories: Vec::new(),
            channels: vec![ovvc_core::ChannelView {
                id: dm_channel,
                guild_id: dm.id,
                name: "direct".to_string(),
                created_by: me().author_id(),
                created_at: 1_700_000_100,
                kind: ChannelKind::Text,
                parent: None,
            }],
        })),
    );
    state.apply_reply(
        RequestTag::Members(dm.id),
        Ok(Reply::Members(vec![
            member(&me(), "Conleth"),
            MemberInfo {
                guild_id: dm.id,
                ..peer
            },
        ])),
    );
    state.apply_event(DaemonEvent::Presence {
        guild_id: dm.id,
        author: other().author_id(),
        status: PresenceStatus::Online,
    });
    let message = other()
        .sign_body(EventBody {
            version: 2,
            guild_id: dm.id,
            channel_id: Some(dm_channel),
            author: other().author_id(),
            seq: 20,
            lamport: 20,
            timestamp: 1_700_000_300,
            prev: None,
            kind: EventKind::Message {
                body: "the invite is in your inbox.".to_string(),
            },
        })
        .expect("sign a direct message");
    state.apply_reply(
        RequestTag::HistoryBefore {
            guild_id: dm.id,
            channel_id: dm_channel,
            cursor: None,
        },
        Ok(Reply::HistoryPage(ovvc_core::EventPage {
            events: vec![message],
            more: false,
        })),
    );
    state
}

fn invite_state() -> AppState {
    let mut state = populated_state();
    state.dialog = Dialog::Invite;
    state.invite_code = "ovvc1-invite-code-that-is-long-enough-to-wrap".to_string();
    state
}

fn search_state() -> AppState {
    let mut state = populated_state();
    state.search_query = "daemon".to_string();
    let hit = event(
        &other(),
        9,
        EventKind::Message {
            body: "the daemon build is green".to_string(),
        },
    );
    state.apply_reply(
        RequestTag::Search(GUILD),
        Ok(Reply::Search(vec![SearchHit {
            guild_id: GUILD,
            channel_id: GENERAL,
            event: hit,
            body: "the daemon build is green".to_string(),
        }])),
    );
    state
}

#[cfg(not(feature = "unbacked-ui"))]
#[test]
fn every_setup_step_matches_the_design() {
    let labels: Vec<&str> = WizardStep::steps()
        .iter()
        .map(|step| step.label())
        .collect();
    assert_eq!(
        labels,
        vec![
            "identity",
            "avatar and bio",
            "theme",
            "voice and video",
            "network and privacy",
            "review"
        ],
        "the setup step order does not match the design"
    );
    for step in WizardStep::steps() {
        let texts = parity_visible_texts(wizard_state(step));
        let header = format!("step {} / {}", step.index(), WizardStep::steps().len());
        assert!(
            texts.iter().any(|text| text.contains(&header)),
            "the {step:?} step is missing its {header:?} header: {texts:?}"
        );
    }
}

#[cfg(not(feature = "unbacked-ui"))]
#[test]
fn setup_hides_the_plugin_step_by_default() {
    let texts = parity_visible_texts(wizard_state(WizardStep::Identity));
    assert!(
        !texts.iter().any(|text| text.contains("plugins")),
        "a default build shows the plugins setup step: {texts:?}"
    );
}

#[cfg(feature = "unbacked-ui")]
#[test]
fn setup_shows_the_plugin_step_with_the_feature() {
    let labels: Vec<&str> = WizardStep::steps()
        .iter()
        .map(|step| step.label())
        .collect();
    assert_eq!(
        labels,
        vec![
            "identity",
            "avatar and bio",
            "theme",
            "voice and video",
            "network and privacy",
            "plugins",
            "review"
        ],
        "the design-review build is missing the plugins step"
    );

    let state = wizard_state(WizardStep::Plugins);
    let mut harness = parity_harness(state);
    harness.run();
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/design-preview/current");
    std::fs::create_dir_all(&dir).expect("create the parity screenshot directory");
    harness
        .render()
        .expect("render the plugins setup step")
        .save(dir.join("setup-plugins.png"))
        .expect("write the plugins setup screenshot");
}

#[test]
fn the_settings_tabs_match_the_design() {
    let user = parity_visible_texts(settings_state(SettingsTab::User, DetailLevel::Simple));
    for expected in [
        "profile",
        "identity and profile: who you are in this commune",
    ] {
        assert!(
            user.iter().any(|text| text.contains(expected)),
            "the profile tab is missing {expected:?}: {user:?}"
        );
    }

    // Personal and commune settings are separate windows with separate
    // section lists. The personal nav must not offer a commune section, and
    // the commune nav must not offer a personal one.
    let bar = settings_state(SettingsTab::User, DetailLevel::Simple);
    let texts = parity_visible_texts(bar);
    let position = |needle: &str| {
        texts
            .iter()
            .position(|text| text == needle)
            .unwrap_or_else(|| panic!("the settings nav is missing {needle:?}: {texts:?}"))
    };
    let you = position("you");
    let profile = position("profile");
    let privacy = position("privacy");
    let notifications = position("notifications");
    let appearance = position("appearance");
    let accessibility = position("accessibility");
    let voice = position("voice");
    let keybinds = position("keybinds");
    let advanced = position("advanced");
    // `language` is a planned-only section, so a release build does not list
    // it. Keep the order check for the tabs this build actually shows.
    #[cfg(feature = "unbacked-ui")]
    let language = position("language");
    assert!(
        you < profile
            && profile < privacy
            && privacy < notifications
            && notifications < appearance
            && appearance < accessibility
            && accessibility < voice
            && voice < keybinds
            && {
                #[cfg(feature = "unbacked-ui")]
                {
                    keybinds < language && language < advanced
                }
                #[cfg(not(feature = "unbacked-ui"))]
                {
                    keybinds < advanced
                }
            }
            && advanced < position("network"),
        "the personal nav is out of order: {texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text == "overview" || text == "roles"),
        "the personal settings window still lists commune sections: {texts:?}"
    );

    let commune_texts =
        parity_visible_texts(settings_state(SettingsTab::Overview, DetailLevel::Simple));
    let commune_pos = |needle: &str| {
        commune_texts
            .iter()
            .position(|text| text == needle)
            .unwrap_or_else(|| panic!("the commune nav is missing {needle:?}: {commune_texts:?}"))
    };
    let commune = commune_pos("commune");
    let overview = commune_pos("overview");
    let roles = commune_pos("roles");
    assert!(
        commune < overview && overview < roles,
        "the commune nav is out of order: {commune_texts:?}"
    );
    assert!(
        !commune_texts
            .iter()
            .any(|text| text == "profile" || text == "privacy" || text == "appearance"),
        "the commune settings window still lists personal sections: {commune_texts:?}"
    );

    let voice_texts =
        parity_visible_texts(settings_state(SettingsTab::VoiceVideo, DetailLevel::Simple));
    for expected in [
        "voice and video; every value starts as a deliberate choice or an explicit off",
        "input device",
        "output device",
        "input mode",
        "input sensitivity",
        "audio processing",
        "noise gate",
        "automatic gain",
    ] {
        assert!(
            voice_texts.iter().any(|text| text.contains(expected)),
            "the voice tab is missing {expected:?}: {voice_texts:?}"
        );
    }

    let network = parity_visible_texts(settings_state(SettingsTab::Network, DetailLevel::Simple));
    for expected in ["this device's connection", "state", "online"] {
        assert!(
            network.iter().any(|text| text.contains(expected)),
            "the network tab is missing {expected:?}: {network:?}"
        );
    }

    let appearance = parity_visible_texts(settings_state(
        SettingsTab::Preferences,
        DetailLevel::Simple,
    ));
    for expected in [
        "appearance: how this window looks and moves",
        "theme",
        "animations",
    ] {
        assert!(
            appearance.iter().any(|text| text.contains(expected)),
            "the appearance tab is missing {expected:?}: {appearance:?}"
        );
    }

    let accessibility = parity_visible_texts(settings_state(
        SettingsTab::Accessibility,
        DetailLevel::Simple,
    ));
    for expected in [
        "accessibility: make the window easier to read and operate",
        "reduced motion",
        "text scale",
        "increased contrast",
        "density",
    ] {
        assert!(
            accessibility.iter().any(|text| text.contains(expected)),
            "the accessibility tab is missing {expected:?}: {accessibility:?}"
        );
    }

    let privacy = parity_visible_texts(settings_state(SettingsTab::Privacy, DetailLevel::Simple));
    for expected in [
        "who can reach you, and what a friend sees; saved locally",
        "allow non-friend dms",
        "friend requests",
        "presence visibility",
        "blocked users",
    ] {
        assert!(
            privacy.iter().any(|text| text.contains(expected)),
            "the privacy tab is missing {expected:?}: {privacy:?}"
        );
    }

    let notifications = parity_visible_texts(settings_state(
        SettingsTab::Notifications,
        DetailLevel::Simple,
    ));
    for expected in ["desktop notifications", "do not disturb", "quiet hours"] {
        assert!(
            notifications.iter().any(|text| text.contains(expected)),
            "the notifications tab is missing {expected:?}: {notifications:?}"
        );
    }

    let keybinds = parity_visible_texts(settings_state(SettingsTab::Keybinds, DetailLevel::Simple));
    #[allow(unused_mut)]
    let mut keybind_rows = vec![
        "keys for voice and calls; push-to-talk is fixed to F8 here",
        "push-to-talk key",
        "push-to-mute key",
    ];
    #[cfg(feature = "unbacked-ui")]
    keybind_rows.push("configurable bindings");
    for expected in keybind_rows {
        assert!(
            keybinds.iter().any(|text| text.contains(expected)),
            "the keybinds tab is missing {expected:?}: {keybinds:?}"
        );
    }

    #[cfg(feature = "unbacked-ui")]
    {
        let language =
            parity_visible_texts(settings_state(SettingsTab::Language, DetailLevel::Simple));
        for expected in [
            "language, time and date formats; these are planned",
            "timezone",
            "24-hour clock",
            "date format",
        ] {
            assert!(
                language.iter().any(|text| text.contains(expected)),
                "the language tab is missing {expected:?}: {language:?}"
            );
        }
    }

    let advanced = parity_visible_texts(settings_state(SettingsTab::Advanced, DetailLevel::Simple));
    #[allow(unused_mut)]
    let mut advanced_rows = vec!["diagnostics, the network map and developer tools"];
    #[cfg(feature = "unbacked-ui")]
    advanced_rows.extend(["proxy", "reset settings"]);
    for expected in advanced_rows {
        assert!(
            advanced.iter().any(|text| text.contains(expected)),
            "the advanced tab is missing {expected:?}: {advanced:?}"
        );
    }
}

/// The changer grows columns with the workspace: two at 1180, three at 1920.
/// The labels used sit in different section groups, so their x positions prove
/// whole groups moved rather than a row being split.
#[test]
fn the_settings_changer_uses_two_and_three_columns_without_overflow() {
    use egui_kittest::kittest::Queryable;

    let mut two = harness_with(
        settings_state(SettingsTab::Privacy, DetailLevel::Expert),
        [1180.0, 760.0],
    );
    two.run();
    let left = |harness: &egui_kittest::Harness<'_, AppState>, label: &str| {
        harness
            .query_all_by_label(label)
            .next()
            .unwrap_or_else(|| panic!("missing {label:?}"))
            .rect()
    };
    let first = left(&two, "allow non-friend dms");
    let last = left(&two, "add from this commune");
    assert!(
        last.left() > first.left() + 60.0,
        "1180x760 must show two columns: first {first:?}, last {last:?}"
    );
    for rect in [first, last, left(&two, "friend requests")] {
        assert!(
            rect.right() <= 1180.0,
            "a settings row overflowed the 1180 window: {rect:?}"
        );
    }

    let mut three = harness_with(
        settings_state(SettingsTab::Privacy, DetailLevel::Expert),
        [1920.0, 1080.0],
    );
    three.run();
    let first = left(&three, "allow non-friend dms");
    let middle = left(&three, "streamer mode");
    let last = left(&three, "add from this commune");
    assert!(
        first.left() < middle.left() && middle.left() < last.left(),
        "1920x1080 must show three columns: {first:?}, {middle:?}, {last:?}"
    );
    for rect in [first, middle, last] {
        assert!(
            rect.right() <= 1920.0,
            "a settings row overflowed the 1920 window: {rect:?}"
        );
    }
}

/// The narrow layout puts the level rail below the list inside the scroll
/// area. It must not be placed beside the list, where it clips off the right
/// edge of a 760-wide window.
#[test]
fn the_settings_rail_stays_inside_a_760_window() {
    use egui_kittest::kittest::Queryable;

    let mut harness = harness_with(
        settings_state(SettingsTab::Privacy, DetailLevel::Simple),
        [760.0, 480.0],
    );
    harness.run();
    let rect = harness
        .query_all_by_label("detail level (global)")
        .next()
        .expect("the level rail is missing")
        .rect();
    assert!(
        rect.right() <= 760.0,
        "the level rail clipped the 760 window: {rect:?}"
    );
}

/// One datum, one home. A setting row must not be drawn on two tabs, and the
/// old profile duplicates (theme, notifications, connection) must stay gone.
#[test]
fn every_settings_row_has_one_home() {
    let tabs = SettingsTab::ALL;
    #[allow(unused_mut)]
    let mut unique = vec![
        "theme",
        "animations",
        "connection",
        "density",
        "reduced motion",
        "text scale",
        "diagnostics",
        "desktop notifications",
        "quiet hours",
        "allow non-friend dms",
        "friend requests",
        "presence visibility",
        "input device",
        "push-to-talk key",
        "push-to-mute key",
        "echo cancellation",
        "priority speaker",
        "bitrate ceiling",
    ];
    // Planned rows only exist in a design-review build.
    #[cfg(feature = "unbacked-ui")]
    unique.extend(["message display", "proxy"]);
    for tab in tabs {
        let texts = parity_visible_texts(settings_state(tab, DetailLevel::Expert));
        for label in &unique {
            let present = texts.iter().any(|text| text == label);
            let expected = match *label {
                "theme" | "animations" => tab == SettingsTab::Preferences,
                #[cfg(feature = "unbacked-ui")]
                "message display" => tab == SettingsTab::Preferences,
                "density" | "reduced motion" | "text scale" => tab == SettingsTab::Accessibility,
                "desktop notifications" | "quiet hours" => tab == SettingsTab::Notifications,
                "allow non-friend dms" | "friend requests" | "presence visibility" => {
                    tab == SettingsTab::Privacy
                }
                "diagnostics" => tab == SettingsTab::Advanced,
                #[cfg(feature = "unbacked-ui")]
                "proxy" => tab == SettingsTab::Advanced,
                "input device" | "echo cancellation" | "priority speaker" | "bitrate ceiling" => {
                    tab == SettingsTab::VoiceVideo
                }
                "push-to-talk key" | "push-to-mute key" => tab == SettingsTab::Keybinds,
                "connection" => false,
                _ => false,
            };
            assert_eq!(
                present, expected,
                "{label:?} on {tab:?}: expected {expected}, texts {texts:?}"
            );
        }
    }
}

#[test]
fn commune_leave_and_delete_controls_confirm_and_emit_actions() {
    use egui_kittest::kittest::Queryable;

    // The controls exist at both supported sizes; the Network content scrolls,
    // so the action path uses a tall viewport that reaches them without a
    // synthetic scroll.
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = settings_state(SettingsTab::Overview, DetailLevel::Simple);
        state
            .capabilities
            .push(ovvc_ipc::CAP_COMMUNE_DELETE.to_string());
        let mut harness = harness_with(state, size);
        harness.run();
        assert!(
            harness.query_by_label("Leave this commune").is_some(),
            "leave control missing at {size:?}"
        );
        assert!(
            harness
                .query_by_label("Delete the local copy of this commune")
                .is_some(),
            "delete control missing at {size:?}"
        );
    }

    // An older daemon does not advertise the delete op, so the control is
    // absent rather than disabled.
    let mut old = settings_state(SettingsTab::Overview, DetailLevel::Simple);
    old.capabilities
        .retain(|name| name != ovvc_ipc::CAP_COMMUNE_DELETE);
    let mut old_harness = harness_with(old, [1180.0, 1600.0]);
    old_harness.run();
    assert!(
        old_harness
            .query_by_label("Delete the local copy of this commune")
            .is_none(),
        "delete must be hidden without the capability"
    );

    let size = [1180.0, 1600.0];
    let mut state = settings_state(SettingsTab::Overview, DetailLevel::Simple);
    state
        .capabilities
        .push(ovvc_ipc::CAP_COMMUNE_DELETE.to_string());
    let guild = state.selected_guild.expect("a selected commune");
    let (mut harness, actions) = harness_collecting(state, size);
    harness.run();
    harness
        .query_by_label("Leave this commune")
        .expect("leave control")
        .click();
    harness.run();
    assert_eq!(harness.state().dialog, Dialog::LeaveGuild);
    harness
        .query_by_label("leave commune")
        .expect("leave confirmation")
        .click();
    harness.run();
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::LeaveGuild { guild_id } if *guild_id == guild)),
        "leave did not emit its action: {:?}",
        actions.borrow()
    );

    let mut state = settings_state(SettingsTab::Overview, DetailLevel::Simple);
    state
        .capabilities
        .push(ovvc_ipc::CAP_COMMUNE_DELETE.to_string());
    let (mut harness, actions) = harness_collecting(state, size);
    harness.run();
    harness
        .query_by_label("Delete the local copy of this commune")
        .expect("delete control")
        .click();
    harness.run();
    assert_eq!(harness.state().dialog, Dialog::DeleteGuild);
    harness
        .query_by_label("delete from this device")
        .expect("delete confirmation")
        .click();
    harness.run();
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::DeleteGuild { guild_id } if *guild_id == guild)),
        "delete did not emit its action: {:?}",
        actions.borrow()
    );
}

#[test]
fn commune_settings_live_behind_the_sidebar_header_menu() {
    use egui_kittest::kittest::Queryable;

    let mut harness = harness_with(populated_state(), [1180.0, 760.0]);
    harness.run();
    // The board's sidebar carries channels and nothing else: commune
    // administration is one step away, behind the header's menu.
    assert!(
        harness.query_by_label("commune settings").is_none(),
        "the sidebar must not carry a settings row"
    );
    assert!(
        harness.query_by_label("channels").is_some(),
        "the channel list keeps its heading"
    );

    harness
        .query_by_label("commune")
        .expect("the commune header menu trigger")
        .click();
    harness.run();
    harness
        .query_by_label("commune settings")
        .expect("commune settings in the header menu")
        .click();
    harness.run();
    assert_eq!(harness.state().screen, ScreenView::CommuneSettings);
    assert_eq!(harness.state().settings_tab, SettingsTab::Overview);
    assert!(
        harness.query_by_label("appearance").is_none(),
        "personal settings must not be listed in the commune window"
    );
}

/// The tab bar names every tab for AT-SPI, including when the bar is compact
/// and only the painted icons are visible.
#[test]
fn the_settings_tabs_keep_their_accessible_names_in_compact_mode() {
    use egui_kittest::kittest::Queryable;

    #[allow(unused_mut)]
    let mut user_tabs = vec![
        "profile",
        "privacy",
        "notifications",
        "appearance",
        "accessibility",
        "voice",
        "keybinds",
    ];
    #[cfg(feature = "unbacked-ui")]
    user_tabs.push("language");
    user_tabs.extend(["advanced", "network"]);
    for size in [[1180.0, 760.0], [760.0, 480.0], [320.0, 240.0]] {
        for (tab, tabs) in [
            (SettingsTab::User, user_tabs.clone()),
            (SettingsTab::Overview, vec!["overview", "roles"]),
        ] {
            let state = settings_state(tab, DetailLevel::Simple);
            let mut harness = harness_with(state, size);
            harness.run();
            for name in tabs {
                assert!(
                    harness.query_all_by_label(name).next().is_some(),
                    "the {name:?} nav row has no accessible name at {size:?}"
                );
            }
        }
    }
}

fn looks_like_a_pseudo_icon(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 3
        && bytes[0] == b'['
        && bytes[2] == b']'
        && (bytes[1].is_ascii_alphanumeric()
            || matches!(
                bytes[1],
                b'!' | b'~' | b'*' | b'+' | b'?' | b'>' | b'^' | b'-'
            ))
}

/// No user-facing settings copy may imply a keyboard accelerator with a
/// bracketed letter, and no setting may print a filesystem path.
#[test]
fn settings_copy_has_no_pseudo_icons_or_filesystem_paths() {
    #[allow(unused_mut)]
    let mut tabs = SettingsTab::ALL.to_vec();
    tabs.push(SettingsTab::Roles);
    #[cfg(feature = "unbacked-ui")]
    tabs.push(SettingsTab::Plugins);
    for tab in tabs {
        let texts = parity_visible_texts(settings_state(tab, DetailLevel::Expert));
        for text in &texts {
            assert!(
                !looks_like_a_pseudo_icon(text),
                "{tab:?} shows the pseudo-accelerator {text:?}: {texts:?}"
            );
            for path in ["theme.toml", "/home/", "/.config/", "~/.local"] {
                assert!(
                    !text.contains(path),
                    "{tab:?} shows the filesystem path {path:?} in {text:?}"
                );
            }
        }
    }
}

/// The contextual rail follows the row under the pointer, and the description
/// changes with the global detail level.
#[test]
fn the_contextual_panel_follows_hover_and_detail_level() {
    use egui_kittest::kittest::Queryable;

    let mut harness = harness_with(
        settings_state(SettingsTab::Accessibility, DetailLevel::Simple),
        [1180.0, 1200.0],
    );
    harness.run();
    let density = harness
        .query_by_label("density")
        .expect("the density row label")
        .rect();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(density.center()));
    harness.step();
    harness.step();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text == "now editing: density"),
        "the contextual panel did not follow hover: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text == "Comfortable spacing for everyday use."),
        "Simple density copy is missing: {texts:?}"
    );

    let mut state = settings_state(SettingsTab::Accessibility, DetailLevel::Expert);
    state.settings_focus = Some(ovvc_gui::state::SettingsFocus {
        tab: SettingsTab::Accessibility,
        key: "density",
    });
    let mut harness = harness_with(state, [1180.0, 1200.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts
            .iter()
            .any(|text| text == "24/28/32px rows, 6/8/12px padding, 24px minimum."),
        "Expert density copy is missing: {texts:?}"
    );
}

/// The rail must not restate the level table, the keyboard block, or the
/// `at <tab> / <level>` footer. Those facts live in the slider, the tab bar and
/// the selected tab itself.
#[test]
fn the_settings_rail_does_not_repeat_the_level_table_or_keyboard_block() {
    let texts = parity_visible_texts(settings_state(
        SettingsTab::Preferences,
        DetailLevel::Simple,
    ));
    for banned in [
        "the level changes which detail is visible globally",
        "simple and advanced keep the clean detail",
        "at preferences tab",
        "at appearance tab",
        "tab / shift+tab: focus  left / right: tab  esc: close",
        "left / right change tab",
        "enter opens the focused tab",
    ] {
        assert!(
            !texts.iter().any(|text| text.contains(banned)),
            "the settings rail still repeats {banned:?}: {texts:?}"
        );
    }
    assert!(
        texts
            .iter()
            .any(|text| text.contains("detail level (global)")),
        "the one global detail control is missing"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("+ pronouns") || text.contains("+ roles")),
        "the generated level list survived: {texts:?}"
    );
}

#[cfg(not(feature = "unbacked-ui"))]
#[test]
fn the_plugins_tab_and_unbacked_rows_are_absent_by_default() {
    let state = settings_state(SettingsTab::User, DetailLevel::Simple);
    assert!(
        !SettingsTab::tabs(&state).contains(&SettingsTab::Language),
        "a planned-only section must not appear in the release nav"
    );
    for tab in SettingsTab::ALL {
        if tab == SettingsTab::Language {
            continue;
        }
        for level in [DetailLevel::Advanced, DetailLevel::Expert] {
            let texts = parity_visible_texts(settings_state(tab, level));
            for banned in [
                "plugins",
                "video quality",
                "relay only",
                "hide my IP",
                "copy level",
                "plugin permissions",
                "planned",
                "read receipts",
                "message display",
                "timestamps",
                "configurable bindings",
                "timezone",
                "24-hour clock",
                "screen-reader hints",
                "experimental flags",
                "developer mode",
                "reset settings",
            ] {
                assert!(
                    !texts.iter().any(|text| text.contains(banned)),
                    "a default build shows {banned:?} under {tab:?} at {level:?}: {texts:?}"
                );
            }
        }
    }
}

#[cfg(feature = "unbacked-ui")]
#[test]
fn the_plugins_tab_is_present_with_the_feature() {
    let state = settings_state(SettingsTab::Plugins, DetailLevel::Simple);
    let texts = parity_visible_texts(state);
    for expected in [
        "plugins",
        "installed",
        "available",
        "permissions",
        "sandbox",
    ] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the plugins tab is missing {expected:?}: {texts:?}"
        );
    }

    let state = settings_state(SettingsTab::Plugins, DetailLevel::Simple);
    let mut harness = parity_harness(state);
    harness.run();
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/design-preview/current");
    std::fs::create_dir_all(&dir).expect("create the parity screenshot directory");
    harness
        .render()
        .expect("render the plugins tab")
        .save(dir.join("settings-plugins.png"))
        .expect("write the plugins screenshot");
}

#[test]
fn the_main_chat_matches_the_design() {
    let texts = parity_visible_texts(populated_state());
    for expected in ["find:", "1 person online", "@Conleth", "send"] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the main chat is missing {expected:?}: {texts:?}"
        );
    }
    assert!(
        texts.iter().filter(|text| *text == "*").count() >= 2,
        "the online members do not carry the design's presence mark: {texts:?}"
    );

    let expert = parity_visible_texts(expert_state());
    assert!(
        expert.iter().any(|text| text.contains("connection")),
        "the expert main chat is missing the connection block: {expert:?}"
    );
    assert_no_clutter(&expert);
    for gone in ["trust signed", "transport", "nat "] {
        assert!(
            !expert.iter().any(|text| text.contains(gone)),
            "the expert main chat still shows {gone:?}: {expert:?}"
        );
    }
}

#[test]
fn the_main_chat_renders_at_every_size() {
    let ctx = context();
    let mut state = populated_state();
    for size in SIZES {
        render(&ctx, &mut state, size);
    }
}

#[test]
fn the_dm_window_has_its_composer_and_status_bar() {
    let mut harness = dm_harness(dm_window_state(), [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    for expected in ["send", "online", "@Conleth"] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the DM window is missing {expected:?}: {texts:?}"
        );
    }
}

#[test]
fn the_setup_and_settings_avatar_rows_do_not_overflow() {
    use egui_kittest::kittest::Queryable;

    let avatar = format!("avatar {}", me().author_id().short());
    for (state, next_label) in [
        (
            settings_state(SettingsTab::User, DetailLevel::Simple),
            "display name",
        ),
        (wizard_state(WizardStep::Profile), "bio"),
    ] {
        let mut harness = harness_with(state, [1180.0, 760.0]);
        harness.run();
        let avatar_rect = harness
            .query_by_label(&avatar)
            .expect("the avatar tile")
            .rect();
        let next_rect = harness
            .query_all_by_label(next_label)
            .next()
            .expect("the row after the avatar")
            .rect();
        assert!(
            avatar_rect.bottom() <= next_rect.top(),
            "the avatar overlapped {next_label}: avatar {:?}, next {:?}",
            avatar_rect,
            next_rect
        );
    }
}

#[test]
fn the_attach_control_emits_the_picker_action() {
    use egui_kittest::kittest::Queryable;

    let (mut harness, actions) = harness_collecting(populated_state(), [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("attach")
        .expect("the attach control")
        .click();
    harness.run();
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::PickAttachment)),
        "the attach control did not emit PickAttachment: {:?}",
        actions.borrow()
    );
}

#[test]
fn an_image_attachment_asks_for_its_preview() {
    let hash = AttachmentId([9u8; 32]);
    let attachment = Attachment {
        hash,
        size: 4,
        mime: "image/png".to_string(),
        name: "pic.png".to_string(),
    };
    let mut state = populated_state();
    state.apply_event(DaemonEvent::Event {
        guild_id: GUILD,
        event: event_in(
            &other(),
            9,
            GENERAL,
            EventKind::MessageV3 {
                body: "a picture".to_string(),
                reply_to: None,
                mentions: Vec::new(),
                attachments: vec![attachment],
            },
        ),
        local: false,
    });
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::LoadAttachmentPreview { hash: requested, .. } if *requested == hash
        )),
        "an image attachment did not ask for its preview: {:?}",
        actions.borrow()
    );
}

#[test]
fn the_avatar_picker_emits_an_action() {
    use egui_kittest::kittest::Queryable;

    let (mut harness, actions) = harness_collecting(
        settings_state(SettingsTab::User, DetailLevel::Simple),
        [1180.0, 760.0],
    );
    harness.run();
    harness
        .query_by_label("pick image")
        .expect("the avatar picker")
        .click();
    harness.run();
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::PickAvatar)),
        "the avatar picker did not emit PickAvatar: {:?}",
        actions.borrow()
    );
}

#[test]
fn the_utility_screens_match_the_design() {
    let invite = parity_visible_texts(invite_state());
    for expected in [
        "this code is the whole invitation",
        "copy",
        "create another",
    ] {
        assert!(
            invite.iter().any(|text| text.contains(expected)),
            "the invite dialog is missing {expected:?}: {invite:?}"
        );
    }

    let search = parity_visible_texts(search_state());
    assert!(
        search
            .iter()
            .any(|text| text.contains("the daemon build is green")),
        "the search results lost the hit body: {search:?}"
    );

    let diagnostics = parity_visible_texts(diagnostics_state());
    for expected in ["diagnostics", "error classes", "current alert"] {
        assert!(
            diagnostics.iter().any(|text| text.contains(expected)),
            "the diagnostics screen is missing {expected:?}: {diagnostics:?}"
        );
    }

    let empty = parity_visible_texts(connected_state());
    for expected in ["welcome to ovvc", "start a commune", "join a friend"] {
        assert!(
            empty.iter().any(|text| text.contains(expected)),
            "the empty state is missing {expected:?}: {empty:?}"
        );
    }

    let theme = parity_visible_texts(settings_state(
        SettingsTab::Preferences,
        DetailLevel::Simple,
    ));
    for preset in [
        "theme: phosphor",
        "theme: amber",
        "theme: ice",
        "theme: paper",
    ] {
        assert!(
            theme.iter().any(|text| text.contains(preset)),
            "the theme picker is missing {preset:?}: {theme:?}"
        );
    }
}

#[test]
fn the_status_bar_shows_an_errors_control_only_when_needed() {
    let mut harness = harness_with(populated_state(), [1180.0, 760.0]);
    harness.run();
    assert!(
        harness.query_by_label("Errors, 1 open").is_none(),
        "an empty error list must not have a footer control"
    );

    harness.state_mut().push_diagnostic(
        &Diagnostic::operational("peer 3f2a connection failed").with_context("network"),
    );
    harness.run();
    assert!(
        harness.query_by_label("Errors, 1 open").is_some(),
        "one error must show a count in the footer"
    );
}

#[test]
fn the_errors_dialog_shows_the_registry_sentence_and_hides_the_wire_message() {
    let mut state = AppState::new();
    state.push_diagnostic(
        &Diagnostic::operational(
            "peer 3f2a connection failed at /tmp/ovvc/daemon.log for @alice during epoch 7",
        )
        .with_context("network")
        .with_log_path("/tmp/ovvc/daemon.log"),
    );
    state.dialog = Dialog::Errors;
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    // The brand separator in the top bar is the window's own "//", not part of
    // the dialog. Everything else must be free of paths and identities.
    let dialog_texts: Vec<&String> = texts.iter().filter(|text| text.as_str() != "//").collect();
    let joined = dialog_texts
        .iter()
        .map(|text| text.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(joined.contains("OVVC-E-0101"), "missing code: {texts:?}");
    assert!(
        joined.contains("network interrupted"),
        "missing registry title: {texts:?}"
    );
    assert!(joined.contains("operational"), "missing class: {texts:?}");
    for forbidden in [
        "/",
        "@",
        "epoch",
        "theme.toml",
        "3f2a",
        "connection failed",
        "daemon.log",
    ] {
        assert!(
            !joined.contains(forbidden),
            "the errors dialog leaks {forbidden:?}: {texts:?}"
        );
    }
    assert!(
        !joined
            .split(|c: char| !c.is_ascii_hexdigit())
            .any(|token| token.len() >= 16),
        "a long identifier leaked into the errors dialog: {texts:?}"
    );
}

#[test]
fn the_errors_dialog_closes_and_clears_the_list() {
    let mut state = AppState::new();
    state.push_diagnostic(&Diagnostic::operational("one failure").with_context("network"));
    state.dialog = Dialog::Errors;
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    assert_eq!(harness.state().dialog, Dialog::Errors);
    press_escape(&mut harness);
    harness.run();
    assert_eq!(harness.state().dialog, Dialog::None);

    let mut state = AppState::new();
    state.push_diagnostic(&Diagnostic::operational("one failure").with_context("network"));
    state.dialog = Dialog::Errors;
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("close")
        .expect("the errors dialog close control")
        .click();
    harness.run();
    assert_eq!(harness.state().dialog, Dialog::None);

    let mut state = AppState::new();
    state.push_diagnostic(&Diagnostic::operational("one failure").with_context("network"));
    state.dialog = Dialog::Errors;
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    assert!(harness.query_by_label("Errors, 1 open").is_some());
    harness
        .query_by_label("clear")
        .expect("the errors dialog clear control")
        .click();
    harness.run();
    assert!(harness.state().error_entries.is_empty());
    assert!(
        harness.query_by_label("Errors, 1 open").is_none(),
        "clearing the list must hide the footer control"
    );
}

#[test]
fn the_top_strip_shows_notices_but_never_errors() {
    let mut errored = populated_state();
    errored.error = Some("peer 3f2a failed at /tmp/ovvc/daemon.log".to_string());
    errored.error_class = Some(ovvc_core::ErrorClass::Bug);
    let mut harness = harness_with(errored, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        !texts.iter().any(|text| text.contains("peer 3f2a")),
        "the top strip rendered an error: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("! bug")),
        "the top strip rendered an error style: {texts:?}"
    );

    let mut noticed = populated_state();
    noticed.notice = Some("saved the theme".to_string());
    let mut harness = harness_with(noticed, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text == "saved the theme"),
        "the notice is missing: {texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "notice"),
        "the notice style is missing: {texts:?}"
    );
}

#[test]
fn the_invite_code_field_has_an_accessible_name() {
    let mut harness = harness_with(invite_state(), [1180.0, 760.0]);
    // The strict harness panics if an input widget has no accessible name.
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("invite code")),
        "the invite code field has no accessible name: {texts:?}"
    );
}

#[test]
fn the_network_map_matches_the_design() {
    let mut state = network_map_state();
    state.detail_level = DetailLevel::Expert;
    let texts = parity_visible_texts(state);
    for expected in [
        "network map",
        "connection",
        "online",
        "1 device",
        "communities",
        "this device",
        "solid: direct link",
        "dashed: relayed link",
        "ring: community",
        "dot: device",
    ] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the network map is missing {expected:?}: {texts:?}"
        );
    }
    assert_no_clutter(&texts);
}

#[test]
fn the_camera_grid_and_share_stage_match_the_sketch() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/design-preview/current");
    std::fs::create_dir_all(&dir).expect("create the parity screenshot directory");

    let mut harness = parity_harness(voice_grid_state(false));
    harness.run();
    let texts = visible_texts(&harness);
    // The tile grid is the single home for the participant captions; the old
    // duplicate "participants" strip is gone.
    for expected in ["Conleth [you]", "Ada", "Grace", "camera on"] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the camera grid is missing {expected:?}: {texts:?}"
        );
    }
    assert!(
        !texts
            .iter()
            .any(|text| text.eq_ignore_ascii_case("participants")),
        "the removed participants strip came back: {texts:?}"
    );
    harness
        .render()
        .expect("render the camera grid")
        .save(dir.join("voice-camera-grid.png"))
        .expect("write the camera grid screenshot");

    let mut harness = parity_harness(voice_grid_state(true));
    harness.run();
    let texts = visible_texts(&harness);
    for expected in ["[sharing] Ada", "Conleth [you]", "Ada", "camera on"] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the share stage is missing {expected:?}: {texts:?}"
        );
    }
    assert!(
        !texts
            .iter()
            .any(|text| text.eq_ignore_ascii_case("participants")),
        "the removed participants strip came back: {texts:?}"
    );
    harness
        .render()
        .expect("render the share stage")
        .save(dir.join("voice-share-stage.png"))
        .expect("write the share stage screenshot");

    // The camera control still reads its state in the grid; turning the local
    // camera off switches the same single control to the off label.
    let mut no_camera = voice_grid_state(false);
    for snapshot in no_camera.voice.snapshots.values_mut() {
        for member in &mut snapshot.members {
            if member.author == me().author_id() {
                member.state.video = false;
            }
        }
    }
    let mut harness = parity_harness(no_camera);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("camera off")),
        "the camera-off control is missing: {texts:?}"
    );
}

#[test]
fn the_voice_panel_camera_and_screen_buttons_emit_toggles() {
    let (mut harness, actions) = harness_collecting(voice_grid_state(false), [1180.0, 760.0]);
    harness.run();

    harness
        .query_by_label("camera on")
        .expect("the camera control should be in the accessibility tree")
        .click();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::ToggleVideo {
                source: VideoSourceKind::Camera,
                on: false,
                ..
            }
        )),
        "the camera control did not ask to stop capture: {:?}",
        actions.borrow()
    );

    actions.borrow_mut().clear();
    harness
        .query_by_label("screen off")
        .expect("the screen control should be in the accessibility tree")
        .click();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::ToggleVideo {
                source: VideoSourceKind::Screen,
                on: true,
                ..
            }
        )),
        "the screen control did not ask to share: {:?}",
        actions.borrow()
    );
}

#[cfg(not(feature = "unbacked-ui"))]
#[test]
fn the_source_picker_is_absent_by_default() {
    let texts = parity_visible_texts(voice_grid_state(false));
    assert!(
        !texts.iter().any(|text| text.contains("source picker")),
        "a default build shows the unbacked source picker: {texts:?}"
    );
}

#[cfg(feature = "unbacked-ui")]
#[test]
fn the_source_picker_shows_with_the_feature() {
    let mut state = voice_grid_state(true);
    state.voice.source_picker_open = true;
    let mut harness = parity_harness(state);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("source picker")),
        "the design-review build did not show the source picker: {texts:?}"
    );
    for deleted in ["share source title", "[display]"] {
        assert!(
            !texts.iter().any(|text| text.contains(deleted)),
            "deleted design text was restored as {deleted:?}: {texts:?}"
        );
    }
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/design-preview/current");
    std::fs::create_dir_all(&dir).expect("create the parity screenshot directory");
    harness
        .render()
        .expect("render the source picker")
        .save(dir.join("video-source-picker.png"))
        .expect("write the source picker screenshot");
}

#[test]
fn the_commune_has_a_dms_entry_and_no_dm_rows() {
    let peer = other().author_id();
    let dm_guild = GuildMeta {
        id: GuildId([6; 32]),
        name: "ada, grace".to_string(),
        founder: peer,
        created_at: 1_700_000_100,
    };
    let mut state = populated_state();
    state.apply_reply(
        RequestTag::DirectMessages,
        Ok(Reply::DirectMessages(vec![DirectConversation {
            guild: dm_guild,
            peer: MemberInfo {
                guild_id: GuildId([6; 32]),
                author: peer,
                display_name: "Ada".to_string(),
                joined_at: 1_700_000_000,
            },
        }])),
    );

    let mut harness = parity_harness(state);
    harness.run();
    let texts = visible_texts(&harness);
    {
        use egui_kittest::kittest::Queryable;
        let entry = harness
            .query_by_label("direct messages")
            .expect("the commune top bar has no direct-messages action")
            .rect();
        assert!(
            entry.left() > 216.0,
            "the direct-messages entry is in the sidebar, not the top bar: {entry:?}"
        );
    }
    assert!(
        !texts.iter().any(|text| text.contains("dm @")),
        "the commune sidebar still has a DM row: {texts:?}"
    );
}

fn dm_window_state() -> AppState {
    let mut state = dm_state();
    let grace_guild = GuildMeta {
        id: GuildId([8; 32]),
        name: "grace, ada".to_string(),
        founder: third().author_id(),
        created_at: 1_700_000_100,
    };
    state.dm.open_window();
    state.dm.conversations = state.direct_messages.clone();
    state.dm.conversations.push(DirectConversation {
        guild: grace_guild.clone(),
        peer: MemberInfo {
            guild_id: grace_guild.id,
            author: third().author_id(),
            display_name: "Grace".to_string(),
            joined_at: 1_700_000_000,
        },
    });
    state.dm.select(GuildId([6; 32]));
    state.dm.channel = Some(ChannelId([7; 16]));
    state.dm.messages = state.messages.clone();
    state
}

/// A Friends/DM page with one accepted friend who already has a
/// conversation, one accepted friend with no conversation, and one row in
/// each of the pending and blocked sections.
fn friends_rail_state() -> AppState {
    let mut state = populated_state();
    state.members.push(member(&fourth(), "Dana"));
    state.members.push(member(&fifth(), "Eve"));
    state.members.push(member(&sixth(), "Mallory"));
    state.apply_event(DaemonEvent::Presence {
        guild_id: GUILD,
        author: fourth().author_id(),
        status: PresenceStatus::Away,
    });

    let entry = |author: &Identity, state: FriendState| FriendEntry {
        author: author.author_id(),
        state,
        last_event: None,
        last_lamport: 0,
    };
    state.apply_reply(
        RequestTag::Friends,
        Ok(Reply::Friends(vec![
            entry(&other(), FriendState::Friends),
            entry(&fourth(), FriendState::Friends),
            entry(&third(), FriendState::Incoming),
            entry(&fifth(), FriendState::Outgoing),
            entry(&sixth(), FriendState::Blocked),
        ])),
    );

    // Only the selected guild's control roster carries last-seen. Dana is
    // Away, so her row is the one that can show it.
    let base = ovvc_control::ControlSession::new(
        GUILD,
        ovvc_control::SessionId::for_guild(GUILD),
        ovvc_control::ElectionConfig::default(),
        [fourth().author_id()],
    )
    .snapshot(0);
    state.control = Some(ovvc_control::ControlSnapshot {
        roster: vec![ovvc_control::RosterMember {
            author: fourth().author_id(),
            display_name: "Dana".to_string(),
            capabilities: ovvc_control::Capabilities::default(),
            joined_at_ms: 1_700_000_000_000,
            last_seen_ms: 1_700_000_300_000,
            presence: PresenceStatus::Away,
        }],
        voice: Vec::new(),
        ..base
    });

    let dm = GuildMeta {
        id: GuildId([6; 32]),
        name: "ada, grace".to_string(),
        founder: me().author_id(),
        created_at: 1_700_000_100,
    };
    state.dm.open_window();
    state.dm.conversations = vec![DirectConversation {
        guild: dm.clone(),
        peer: MemberInfo {
            guild_id: dm.id,
            author: other().author_id(),
            display_name: "Ada".to_string(),
            joined_at: 1_700_000_000,
        },
    }];
    state.dm_unread.insert(dm.id, 2);
    state
}

fn dm_harness(state: AppState, size: [f32; 2]) -> egui_kittest::Harness<'static, AppState> {
    egui_kittest::Harness::builder()
        .with_size(egui::vec2(size[0], size[1]))
        .with_context_setup(ovvc_gui::theme::install)
        .with_max_steps(8)
        .with_accessibility_check(false)
        .renderer(headless::renderer())
        .build_ui_state(
            |ui, state| {
                let mut actions = Vec::new();
                ovvc_gui::dm_window::draw(ui, state, &mut actions);
            },
            state,
        )
}

#[test]
fn the_connection_block_says_only_connected_or_offline() {
    let mut state = populated_state();
    state.detail_level = DetailLevel::Expert;
    state.connection = Some(ConnectionStateDto {
        guild_id: GUILD,
        connected: true,
        peer_id: Some("12D3KooWexample".to_string()),
        listen_addresses: vec!["/ip4/0.0.0.0/tcp/41000".to_string()],
        external_addresses: Vec::new(),
        peers: Vec::new(),
        nat: Some(ovvc_ipc::NatProfileDto {
            mapping: "endpoint-independent".to_string(),
            allocation: "incremental".to_string(),
            observations: 3,
        }),
    });

    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text == "connected"),
        "the connection block did not show the plain state: {texts:?}"
    );
    assert_no_clutter(&texts);
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("nat ") || text.contains("endpoint-independent")),
        "the connection block still names the measured NAT: {texts:?}"
    );
}

#[test]
fn the_dm_page_replaces_the_commune_in_the_main_window() {
    let mut harness = harness_with(dm_window_state(), [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("conversations")),
        "the dm page did not replace the commune: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("direct messages")),
        "the commune chrome is still drawn behind the dm page: {texts:?}"
    );
}

#[test]
fn the_dm_page_renders_at_every_size() {
    let ctx = context();
    for size in SIZES {
        let mut state = dm_window_state();
        render(&ctx, &mut state, size);
    }
}

#[test]
fn the_dm_page_renders_its_own_search_hits() {
    let mut state = dm_window_state();
    let dm_guild = state.dm.selected.expect("a selected conversation");
    state.dm.search_open = true;
    state.dm.searched_query = Some("inbox".to_string());
    state.dm.search_hits = vec![SearchHit {
        guild_id: dm_guild,
        channel_id: ChannelId([7; 16]),
        event: event_in(
            &other(),
            9,
            ChannelId([7; 16]),
            EventKind::Message {
                body: "the invite is in your inbox.".to_string(),
            },
        ),
        body: "the invite is in your inbox.".to_string(),
    }];
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("the invite is in your inbox.")),
        "the dm page did not render its own search hits: {texts:?}"
    );
}

#[test]
fn detaching_the_page_requests_the_window() {
    let (mut harness, actions) = harness_collecting(dm_window_state(), [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("window")
        .expect("the dm page has no detach control")
        .click();
    harness.run();
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::DetachDmWindow)),
        "the detach control did not emit a detach action: {:?}",
        actions.borrow()
    );
}

fn dm_voice_snapshot(channel: ChannelId, author: Identity) -> VoiceSnapshot {
    VoiceSnapshot {
        channel_id: channel,
        call_id: CallId::for_channel(channel),
        members: vec![VoiceMember {
            author: author.author_id(),
            joined_at_ms: 10,
            last_seen_ms: 20,
            state: VoiceMemberState::default(),
            profiles: ovvc_media::ProfileSet::STANDARD,
        }],
        topology: CallTopology::Mesh,
        hub: None,
        scope: ovvc_core::CallScope::Auto,
        hub_policy: ovvc_core::HubPolicy::default(),
        key_epoch: 0,
        codec: None,
        started_at_ms: 10,
        updated_at_ms: 20,
        master: Some(author.author_id()),
        backup: None,
        term: 1,
    }
}

#[test]
fn the_dm_page_hides_the_call_control_without_the_capability() {
    let mut harness = harness_with(dm_window_state(), [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        !texts.iter().any(|text| text.contains("[call]")),
        "a daemon without dm-call must not show the control: {texts:?}"
    );
}

#[test]
fn the_dm_page_offers_a_call_and_shows_the_bar_only_with_a_call() {
    // No call at all: the page offers to start one, but only when the daemon
    // advertised the capability.
    let mut state = dm_window_state();
    state.capabilities = vec![ovvc_ipc::CAP_DM_CALL.to_string()];
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("call")),
        "the dm page has no call control: {texts:?}"
    );

    // A call exists but the local member is not in it: idle join.
    let dm_channel = ChannelId([7; 16]);
    let mut state = dm_window_state();
    state.dm.call_channel = Some(dm_channel);
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("join call")),
        "the dm call bar did not offer a join: {texts:?}"
    );

    // Joined: leave and the roster are shown, and no call state is invented
    // without the snapshot.
    let mut state = dm_window_state();
    state.dm.call_channel = Some(dm_channel);
    state.dm.call_voice = Some(dm_voice_snapshot(dm_channel, me()));
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("leave call")),
        "the joined dm call bar has no leave control: {texts:?}"
    );
}

#[test]
fn a_refused_dm_call_is_visible_without_a_call_channel() {
    let mut state = dm_window_state();
    state.dm.call_channel = None;
    state.dm.call_code = Some("OVVC-E-0213");
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("OVVC-E-0213") && text.contains("direct call not started")),
        "a refused dm call did not reach the page as a registry code and title: {texts:?}"
    );
    assert!(
        !texts
            .iter()
            .any(|text| text.contains("the call would have no audio")),
        "the dm call bar rendered a raw message: {texts:?}"
    );
}

#[test]
fn the_dm_window_renders_its_list_transcript_and_profile() {
    let mut harness = dm_harness(dm_window_state(), [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    for expected in ["Ada", "Grace", "the invite is in your inbox.", "profile"] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the DM window is missing {expected:?}: {texts:?}"
        );
    }

    // The same content must lay out in a narrow window without panicking.
    let mut narrow = dm_harness(dm_window_state(), [320.0, 240.0]);
    narrow.run();
}

// --- friends and the DM rail ----------------------------------------------

#[test]
fn the_friends_rail_filters_all_online_pending_and_blocked() {
    for (section, present, absent) in [
        (
            FriendsSection::All,
            vec!["Ada, * online", "Dana, ~ away"],
            vec!["Grace", "Eve", "Mallory"],
        ),
        (
            FriendsSection::Online,
            vec!["Ada, * online"],
            vec!["Dana", "Grace", "Eve", "Mallory"],
        ),
        (
            FriendsSection::Pending,
            vec!["Grace", "Eve"],
            vec!["Ada", "Dana", "Mallory"],
        ),
        (
            FriendsSection::Blocked,
            vec!["Mallory"],
            vec!["Ada", "Dana", "Grace", "Eve"],
        ),
    ] {
        let mut state = friends_rail_state();
        state.dm.friends_section = section;
        let mut harness = harness_with(state, [1180.0, 760.0]);
        harness.run();
        let texts = visible_texts(&harness);
        for label in [
            "friends: all",
            "friends: online",
            "friends: pending",
            "friends: blocked",
        ] {
            assert!(
                texts.iter().any(|text| text == label),
                "the rail is missing the {label:?} tab: {texts:?}"
            );
        }
        for needle in present {
            assert!(
                texts.iter().any(|text| text.contains(needle)),
                "{section:?} is missing {needle:?}: {texts:?}"
            );
        }
        for needle in absent {
            assert!(
                !texts.iter().any(|text| text.contains(needle)),
                "{section:?} leaked {needle:?}: {texts:?}"
            );
        }
    }
}

#[test]
fn the_friends_rail_shows_the_empty_state_for_each_section() {
    for (section, line) in [
        (
            FriendsSection::All,
            "no friends yet. requests and accepted friendships appear here.",
        ),
        (FriendsSection::Online, "no friends are online right now."),
        (FriendsSection::Pending, "no pending requests."),
        (FriendsSection::Blocked, "no blocked users."),
    ] {
        let mut state = populated_state();
        state.members.clear();
        state.friends.clear();
        state.dm.open_window();
        state.dm.friends_section = section;
        let mut harness = harness_with(state, [760.0, 480.0]);
        harness.run();
        let texts = visible_texts(&harness);
        assert!(
            texts.iter().any(|text| text == line),
            "{section:?} does not name its empty state: {texts:?}"
        );
    }
}

#[test]
fn the_dms_entry_opens_the_friends_home_in_one_action() {
    use egui_kittest::kittest::Queryable;

    let (mut harness, actions) = harness_collecting(populated_state(), [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("direct messages")
        .expect("the main window has no DM entry")
        .click();
    harness.run();
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::OpenDmWindow)),
        "the [dms] entry did not open the friends page: {:?}",
        actions.borrow()
    );
}

#[test]
fn friend_rows_dispatch_accept_decline_block_unblock_and_remove() {
    // Incoming accept and decline.
    let mut state = friends_rail_state();
    state.dm.friends_section = FriendsSection::Pending;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("accept friend request from Grace")
        .expect("the pending rail has no accept control")
        .click();
    harness.run();
    harness
        .query_by_label("decline friend request from Grace")
        .expect("the pending rail has no decline control")
        .click();
    harness.run();
    let dispatched = actions.borrow();
    assert!(
        dispatched.iter().any(|action| matches!(
            action,
            Action::RespondFriendRequest {
                guild_id: GUILD,
                peer,
                accepted: true,
            } if *peer == third().author_id()
        )),
        "accept did not route to the existing friend write: {dispatched:?}"
    );
    assert!(
        dispatched.iter().any(|action| matches!(
            action,
            Action::RespondFriendRequest {
                guild_id: GUILD,
                peer,
                accepted: false,
            } if *peer == third().author_id()
        )),
        "decline did not route to the existing friend write: {dispatched:?}"
    );

    // Accepted friend: remove and block.
    let mut state = friends_rail_state();
    state.dm.friends_section = FriendsSection::All;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("remove Ada from friends")
        .expect("the friend row has no remove control")
        .click();
    harness.run();
    harness
        .query_by_label("block Ada")
        .expect("the friend row has no block control")
        .click();
    harness.run();
    let dispatched = actions.borrow();
    assert!(
        dispatched.iter().any(|action| matches!(
            action,
            Action::RespondFriendRequest {
                guild_id: GUILD,
                peer,
                accepted: false,
            } if *peer == other().author_id()
        )),
        "remove did not route to the existing friend write: {dispatched:?}"
    );
    assert!(
        dispatched.iter().any(|action| matches!(
            action,
            Action::SetPeerBlocked {
                peer,
                blocked: true,
            } if *peer == other().author_id()
        )),
        "block did not route to the existing local block: {dispatched:?}"
    );

    // Blocked: unblock.
    let mut state = friends_rail_state();
    state.dm.friends_section = FriendsSection::Blocked;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("unblock Mallory")
        .expect("the blocked rail has no unblock control")
        .click();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::SetPeerBlocked {
                peer,
                blocked: false,
            } if *peer == sixth().author_id()
        )),
        "unblock did not route to the existing local block: {:?}",
        actions.borrow()
    );
}

#[test]
fn the_friends_rail_adds_a_commune_member() {
    let peer = Identity::from_seed([19u8; 32]);
    let mut state = friends_rail_state();
    state.members.push(member(&peer, "Noor"));
    state.dm.friends_section = FriendsSection::All;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("add friend Noor")
        .expect("the friends rail does not offer the current member")
        .click();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::SendFriendRequest { guild_id, peer: target }
                if *guild_id == GUILD && *target == peer.author_id()
        )),
        "add did not route to the existing friend request: {:?}",
        actions.borrow()
    );
}

#[test]
fn the_profile_add_friend_uses_the_same_friend_request() {
    use egui_kittest::kittest::Queryable;

    let mut state = populated_state();
    state.dialog = Dialog::Profile;
    state.profile_guild = Some(GUILD);
    state.profile_author = Some(fourth().author_id());
    state.profile = Some(profile(&fourth(), "Dana"));
    state.profile_stale = false;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label("add friend")
        .expect("the profile has no friend action")
        .click();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::SendFriendRequest { guild_id, peer }
                if *guild_id == GUILD && *peer == fourth().author_id()
        )),
        "the profile's add action did not use the friends state path: {:?}",
        actions.borrow()
    );
}

#[test]
fn the_dm_rail_opens_the_right_conversation_and_marks_the_active_one() {
    // An existing conversation is selected, not reopened.
    let dm_guild = GuildId([6; 32]);
    let mut state = friends_rail_state();
    state.dm.friends_section = FriendsSection::All;
    state.dm.selected = Some(dm_guild);
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    click_label_containing(&mut harness, "Ada,");
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::SelectDm { guild_id } if *guild_id == dm_guild)),
        "clicking an existing friend did not select its conversation: {:?}",
        actions.borrow()
    );

    // A friend with no conversation asks the daemon to open one in the shared
    // commune context.
    let mut state = friends_rail_state();
    state.dm.friends_section = FriendsSection::All;
    state.dm.selected = None;
    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    click_label_containing(&mut harness, "Dana,");
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::OpenDirectMessage { context, peer }
                if *context == GUILD && *peer == fourth().author_id()
        )),
        "clicking a friend without a conversation did not open one: {:?}",
        actions.borrow()
    );

    // The active conversation is highlighted on both the friend row and the
    // conversation list, so the rail says which thread is open.
    let mut state = friends_rail_state();
    state.dm.friends_section = FriendsSection::All;
    state.dm.selected = Some(dm_guild);
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    use egui_kittest::kittest::{NodeT, Queryable};
    let friend = harness
        .query_all_by(|node| node.label().is_some_and(|label| label.contains("Ada,")))
        .next()
        .expect("the active friend row");
    assert_eq!(
        friend.accesskit_node().description().unwrap_or_default(),
        "current direct conversation"
    );
    let conversation = harness
        .query_by_label("open conversation with Ada")
        .expect("the active conversation row");
    assert_eq!(
        conversation
            .accesskit_node()
            .description()
            .unwrap_or_default(),
        "current conversation"
    );
}

#[test]
fn the_dm_rail_renders_at_the_two_review_widths() {
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut state = friends_rail_state();
        state.dm.friends_section = FriendsSection::All;
        let mut harness = harness_with(state, size);
        harness.run();
    }
}

const THREAD: ChannelId = ChannelId([12; 16]);

fn thread_channel_view(name: &str) -> ovvc_core::ChannelView {
    ovvc_core::ChannelView {
        id: THREAD,
        guild_id: GUILD,
        name: name.to_string(),
        created_by: me().author_id(),
        created_at: 1_700_000_100,
        kind: ChannelKind::Thread,
        parent: None,
    }
}

fn thread_view(name: &str, parent_message: EventId) -> ovvc_core::ThreadView {
    ovvc_core::ThreadView {
        channel: thread_channel_view(name),
        parent_channel: GENERAL,
        parent_message,
    }
}

fn parent_message() -> SignedEvent {
    event(
        &other(),
        1,
        EventKind::Message {
            body: "Morning all, the daemon build is green again.".to_string(),
        },
    )
}

/// The parent channel with one message and a thread under it, but with the
/// parent channel open so the marker is on screen.
fn thread_parent_state() -> AppState {
    let mut state = populated_state();
    state.capabilities.push(ovvc_ipc::CAP_THREADS.to_string());
    let parent = parent_message();
    state.apply_reply(
        RequestTag::ListThreads {
            guild_id: GUILD,
            parent_channel: GENERAL,
        },
        Ok(Reply::Threads(vec![thread_view(
            "follow-up",
            parent.id().expect("parent id"),
        )])),
    );
    // Loading the thread gives the marker its reply count, then the parent
    // channel is opened again so the row is visible.
    state.open_thread(THREAD);
    let first = event_in(
        &other(),
        20,
        THREAD,
        EventKind::Message {
            body: "first reply".to_string(),
        },
    );
    let second = event_in(
        &me(),
        21,
        THREAD,
        EventKind::Message {
            body: "second reply".to_string(),
        },
    );
    state.apply_reply(
        RequestTag::HistoryBefore {
            guild_id: GUILD,
            channel_id: THREAD,
            cursor: None,
        },
        Ok(Reply::HistoryPage(ovvc_core::EventPage {
            events: vec![first, second],
            more: false,
        })),
    );
    state.select_channel(Some(GENERAL));
    state.apply_reply(
        RequestTag::HistoryBefore {
            guild_id: GUILD,
            channel_id: GENERAL,
            cursor: None,
        },
        Ok(Reply::HistoryPage(ovvc_core::EventPage {
            events: vec![parent],
            more: false,
        })),
    );
    state
}

/// The same thread open in the transcript, with its parent context captured.
fn thread_open_state() -> AppState {
    let mut state = thread_parent_state();
    state.open_thread(THREAD);
    let first = event_in(
        &other(),
        20,
        THREAD,
        EventKind::Message {
            body: "first reply".to_string(),
        },
    );
    let second = event_in(
        &me(),
        21,
        THREAD,
        EventKind::Message {
            body: "second reply".to_string(),
        },
    );
    state.apply_reply(
        RequestTag::HistoryBefore {
            guild_id: GUILD,
            channel_id: THREAD,
            cursor: None,
        },
        Ok(Reply::HistoryPage(ovvc_core::EventPage {
            events: vec![first, second],
            more: false,
        })),
    );
    state
}

#[test]
fn a_thread_is_absent_from_the_ordinary_sidebar() {
    let mut state = with_guilds();
    let mut thread = thread_channel_view("follow-up");
    thread.id = THREAD;
    state.apply_reply(
        RequestTag::ChannelTree(GUILD),
        Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
            categories: Vec::new(),
            channels: vec![channel_view(GENERAL, "general"), thread],
        })),
    );
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text.contains("general")),
        "the text channel is missing from the sidebar: {texts:?}"
    );
    assert!(
        !texts.iter().any(|text| text.contains("follow-up")),
        "a thread must not appear as a top-level channel: {texts:?}"
    );
}

#[test]
fn a_parent_message_shows_the_thread_marker_and_opens_the_thread() {
    use egui_kittest::kittest::Queryable;

    let mut harness = harness_with(thread_parent_state(), [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts.iter().any(|text| text == ">>2"),
        "the parent row must show the thread reply count: {texts:?}"
    );

    let (mut harness, actions) = harness_collecting(thread_parent_state(), [1180.0, 760.0]);
    harness.run();
    harness
        .query_by_label(">>2")
        .expect("the thread marker is a control")
        .click();
    harness.run();
    harness.run();
    assert!(
        actions.borrow().iter().any(
            |action| matches!(action, Action::OpenThread { thread_id, .. } if *thread_id == THREAD)
        ),
        "clicking the marker must emit the open action: {:?}",
        actions.borrow()
    );
}

#[test]
fn the_thread_panel_renders_at_both_minimum_sizes() {
    for size in [[1180.0, 760.0], [760.0, 480.0]] {
        let mut harness = harness_with(thread_open_state(), size);
        harness.run();
        let texts = visible_texts(&harness);
        for expected in ["follow-up", "in #general", "re <Ada>", "close", "send"] {
            assert!(
                texts.iter().any(|text| text.contains(expected)),
                "the thread panel is missing {expected:?} at {size:?}: {texts:?}"
            );
        }
    }
}

#[test]
fn create_thread_is_disabled_with_the_permission_reason() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let mut state = thread_parent_state();
    let deny = event(
        &other(),
        30,
        EventKind::ChannelOverrideSet {
            role_id: ovvc_core::everyone_role_id(GUILD),
            target: GENERAL,
            allow: 0,
            deny: ovvc_core::Permission::CREATE_THREADS,
        },
    );
    state.apply_event(DaemonEvent::Event {
        guild_id: GUILD,
        event: deny,
        local: false,
    });
    // The founder is exempt from permission checks, so read the row as an
    // ordinary member whose @everyone override denies thread creation.
    state.identity = Some(other().author_id());
    let mut harness = harness_with(state, [1180.0, 760.0]);
    harness.run();
    reveal_message_actions(&mut harness);
    let node = harness
        .query_by_label("Create a thread on this message")
        .expect("the create-thread control is present");
    assert_eq!(node.accesskit_node().role(), egui::accesskit::Role::Button);
    assert!(
        node.accesskit_node().is_disabled(),
        "a member without CREATE_THREADS must not be able to create a thread"
    );
    assert!(
        node.accesskit_node()
            .description()
            .unwrap_or_default()
            .contains("CREATE_THREADS"),
        "the disabled control must name the missing permission"
    );
    assert!(
        !node
            .accesskit_node()
            .description()
            .unwrap_or_default()
            .is_empty(),
        "the disabled control must carry the reason"
    );
}

#[test]
fn a_search_hit_inside_a_thread_names_and_opens_the_thread() {
    use egui_kittest::kittest::Queryable;

    let parent = parent_message();
    let mut state = populated_state();
    state.capabilities.push(ovvc_ipc::CAP_THREADS.to_string());
    state.apply_reply(
        RequestTag::ListThreads {
            guild_id: GUILD,
            parent_channel: GENERAL,
        },
        Ok(Reply::Threads(vec![thread_view(
            "follow-up",
            parent.id().expect("parent id"),
        )])),
    );
    let reply = event_in(
        &other(),
        20,
        THREAD,
        EventKind::Message {
            body: "first reply".to_string(),
        },
    );
    state.search_query = "reply".to_string();
    state.apply_reply(
        RequestTag::Search(GUILD),
        Ok(Reply::Search(vec![SearchHit {
            guild_id: GUILD,
            channel_id: THREAD,
            event: reply.clone(),
            body: "first reply".to_string(),
        }])),
    );
    state.searched_query = Some("reply".to_string());
    state.searching = false;

    let (mut harness, actions) = harness_collecting(state, [1180.0, 760.0]);
    harness.run();
    let texts = visible_texts(&harness);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("thread follow-up in #general")),
        "the hit must say which thread it belongs to: {texts:?}"
    );

    let hit = harness
        .query_all_by(|node| {
            node.label()
                .is_some_and(|label| label.contains("first reply"))
        })
        .next()
        .expect("the hit row is on screen");
    hit.click();
    harness.run();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::OpenSearchHit { channel_id, .. } if *channel_id == THREAD
        )),
        "a thread hit must open the thread channel, not the parent: {:?}",
        actions.borrow()
    );

    let mut state = populated_state();
    state.apply_reply(
        RequestTag::ListThreads {
            guild_id: GUILD,
            parent_channel: GENERAL,
        },
        Ok(Reply::Threads(vec![thread_view(
            "follow-up",
            parent.id().expect("parent id"),
        )])),
    );
    state.open_search_hit(THREAD, reply.id().expect("reply id"));
    assert_eq!(state.selected_channel, Some(THREAD));
    assert_eq!(state.open_thread, Some(THREAD));
}

#[test]
fn the_thread_controls_expose_button_roles_and_names() {
    use egui_kittest::kittest::{NodeT, Queryable};

    let mut parent = harness_with(thread_parent_state(), [1180.0, 760.0]);
    parent.run();
    reveal_message_actions(&mut parent);
    for label in [">>2", "Create a thread on this message"] {
        let node = parent
            .query_by_label(label)
            .unwrap_or_else(|| panic!("missing {label}"));
        assert_eq!(node.accesskit_node().role(), egui::accesskit::Role::Button);
        assert!(
            !node
                .accesskit_node()
                .description()
                .unwrap_or_default()
                .is_empty(),
            "{label} needs a description"
        );
    }

    let mut open = harness_with(thread_open_state(), [1180.0, 760.0]);
    open.run();
    let close = open.query_by_label("close").expect("the close control");
    assert_eq!(close.accesskit_node().role(), egui::accesskit::Role::Button);
    assert!(
        close
            .accesskit_node()
            .description()
            .unwrap_or_default()
            .contains("return to the parent channel")
    );
}

#[test]
fn create_thread_emits_the_prompt_and_a_reply_opens_the_thread() {
    use egui_kittest::kittest::Queryable;

    let (mut harness, actions) = harness_collecting(thread_parent_state(), [1180.0, 760.0]);
    harness.run();
    reveal_message_actions(&mut harness);
    harness
        .query_by_label("Create a thread on this message")
        .expect("the create-thread control is enabled for a member with CREATE_THREADS")
        .click();
    harness.run();
    harness.run();
    assert!(
        actions.borrow().iter().any(|action| matches!(
            action,
            Action::BeginCreateThread { parent_message, .. }
                if *parent_message == state_parent_id()
        )),
        "the control must ask for a name first: {:?}",
        actions.borrow()
    );

    let mut state = thread_parent_state();
    let created = ChannelMeta {
        id: THREAD,
        guild_id: GUILD,
        name: "created".to_string(),
        created_by: me().author_id(),
        created_at: 1_700_000_300,
    };
    state.apply_reply(
        RequestTag::CreateThread {
            guild_id: GUILD,
            parent_channel: GENERAL,
            parent_message: state_parent_id(),
        },
        Ok(Reply::Channel(created)),
    );
    assert_eq!(state.selected_channel, Some(THREAD));
    assert_eq!(state.open_thread, Some(THREAD));
    assert!(state.thread_for(THREAD).is_some());
}

fn state_parent_id() -> EventId {
    parent_message().id().expect("parent id")
}

#[test]
fn the_voice_settings_screen_groups_audio_camera_and_screen() {
    let texts = parity_visible_texts(voice_settings_state());
    for expected in [
        "audio",
        "input device",
        "output device",
        "input mode",
        "input sensitivity",
        "noise gate",
        "automatic gain",
        "echo cancellation",
        "push-to-mute",
        "priority speaker",
        "microphone level",
        "camera",
        "camera device",
        "camera quality",
        "automatic",
        "screen share",
        "screen resolution",
        "720p",
        "1080p",
        "1440p",
        "screen frame rate",
        "15 fps",
        "share cursor",
        "share audio",
        "video quality",
        "sharp",
        "balanced",
        "light",
        "encoding",
        "hardware acceleration",
        "bitrate ceiling",
        "effective encoder",
        "vp9",
    ] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the voice settings screen is missing {expected:?}: {texts:?}"
        );
    }
}

#[test]
fn the_voice_settings_controls_emit_video_options() {
    // Tall enough that every group is on-screen and clickable; the real
    // window scrolls instead.
    let (mut harness, actions) = harness_collecting(voice_settings_state(), [1920.0, 2200.0]);
    harness.run();
    harness
        .query_by_label("screen resolution: 720p")
        .expect("the 720p control should be in the accessibility tree")
        .click();
    harness.run();
    let changed = actions.borrow().iter().find_map(|action| match action {
        Action::SetVideoOptions(options) => Some(options.clone()),
        _ => None,
    });
    let changed = changed.expect("720p must emit SetVideoOptions");
    assert_eq!(
        (changed.screen_width, changed.screen_height),
        (1280, 720),
        "720p did not set 1280x720"
    );

    actions.borrow_mut().clear();
    harness
        .query_by_label("screen frame rate: 10 fps")
        .expect("the 10 fps control should be in the accessibility tree")
        .click();
    harness.run();
    let changed = actions.borrow().iter().find_map(|action| match action {
        Action::SetVideoOptions(options) => Some(options.clone()),
        _ => None,
    });
    assert_eq!(
        changed
            .expect("10 fps must emit SetVideoOptions")
            .screen_fps,
        10,
        "10 fps did not set the frame rate"
    );

    actions.borrow_mut().clear();
    harness
        .query_all_by_label("hardware acceleration")
        .last()
        .expect("the hardware acceleration control should be in the accessibility tree")
        .click();
    harness.run();
    let changed = actions.borrow().iter().find_map(|action| match action {
        Action::SetVideoOptions(options) => Some(options.clone()),
        _ => None,
    });
    assert!(
        !changed
            .expect("hardware acceleration must emit SetVideoOptions")
            .hardware_accel,
        "the hardware toggle did not flip"
    );

    actions.borrow_mut().clear();
    harness
        .query_all_by_label("share audio")
        .last()
        .expect("the share-audio control should be in the accessibility tree")
        .click();
    harness.run();
    let changed = actions.borrow().iter().find_map(|action| match action {
        Action::SetVideoOptions(options) => Some(options.clone()),
        _ => None,
    });
    assert!(
        changed
            .expect("share audio must emit SetVideoOptions")
            .screen_audio,
        "the share-audio toggle did not flip"
    );

    actions.borrow_mut().clear();
    harness
        .query_by_label("bitrate ceiling: 2 Mbps")
        .expect("the 2 Mbps control should be in the accessibility tree")
        .click();
    harness.run();
    let changed = actions.borrow().iter().find_map(|action| match action {
        Action::SetVideoOptions(options) => Some(options.clone()),
        _ => None,
    });
    assert_eq!(
        changed
            .expect("2 Mbps must emit SetVideoOptions")
            .bitrate_kbps,
        2000,
        "the bitrate ceiling did not apply"
    );
}

#[test]
fn the_voice_input_toggles_emit_settings() {
    use egui_kittest::kittest::Queryable;

    let (mut harness, actions) = harness_collecting(voice_settings_state(), [1920.0, 1080.0]);
    harness.run();

    for (label, check) in [
        (
            "push-to-mute",
            (|settings: &ovvc_ipc::VoiceInputSettings| !settings.push_to_mute)
                as fn(&ovvc_ipc::VoiceInputSettings) -> bool,
        ),
        (
            "priority speaker",
            |settings: &ovvc_ipc::VoiceInputSettings| settings.priority_speaker,
        ),
        (
            "echo cancellation",
            |settings: &ovvc_ipc::VoiceInputSettings| settings.echo_cancellation,
        ),
    ] {
        actions.borrow_mut().clear();
        harness
            .query_all_by_label(label)
            .last()
            .unwrap_or_else(|| panic!("missing {label:?}"))
            .click();
        harness.run();
        let changed = actions.borrow().iter().find_map(|action| match action {
            Action::SetVoiceInput(settings) => Some(settings.clone()),
            _ => None,
        });
        let changed = changed.unwrap_or_else(|| panic!("{label:?} did not emit SetVoiceInput"));
        assert!(check(&changed), "{label:?} did not flip its setting");
    }
}

#[test]
fn the_fullscreen_share_draws_over_the_call() {
    let mut state = voice_grid_state(true);
    state.voice.screen_fullscreen = true;
    let texts = parity_visible_texts(state);
    assert!(
        texts
            .iter()
            .any(|text| text.contains("waiting for the first screen frame")),
        "the fullscreen share did not draw: {texts:?}"
    );
    assert!(
        texts
            .iter()
            .any(|text| text.contains("exit fullscreen share") || text.contains("[x] exit")),
        "the fullscreen share has no exit control: {texts:?}"
    );
}

#[test]
fn the_call_panel_has_no_topology_or_role_copy() {
    let texts = parity_visible_texts(voice_grid_state(false));
    for forbidden in [
        "1:1 direct",
        "star hub",
        "mesh above six",
        "[hub]",
        "[master]",
        "[backup]",
        "star",
        "backup",
    ] {
        assert!(
            !texts.iter().any(|text| text.contains(forbidden)),
            "the call panel still shows {forbidden:?}: {texts:?}"
        );
    }
}

/// The reaction menu is the band-pattern menu: its trigger only exists while
/// the row is hovered, unless the popup is open. This is the regression that
/// dropped the menu when the pointer left the trigger on its way to an item.
#[test]
fn the_reaction_menu_survives_the_pointer_crossing_into_its_items() {
    use egui_kittest::kittest::Queryable;

    let (mut harness, actions) = harness_collecting(populated_state(), [1180.0, 760.0]);
    harness.run();
    reveal_message_actions(&mut harness);

    let trigger = harness.get_by_label("Add a reaction");
    let trigger_rect = trigger.rect();
    trigger.click();
    harness.run();
    assert!(
        harness.query_by_label("+1").is_some(),
        "the reaction menu did not open"
    );

    // Leave the trigger through the gap between it and the popup.
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(egui::pos2(
            trigger_rect.center().x,
            trigger_rect.bottom() + 2.0,
        )));
    harness.step();
    assert!(
        harness.query_by_label("+1").is_some(),
        "the reaction menu closed while the pointer crossed to it"
    );

    // Enter the popup and settle a frame there.
    let item = harness.get_by_label("+1").rect();
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(item.center()));
    harness.step();
    harness.step();
    assert!(
        harness.query_by_label("+1").is_some(),
        "the reaction menu closed after the pointer entered it"
    );

    // The item is still live inside the popup.
    harness.get_by_label("+1").click();
    harness.run();
    assert!(
        actions
            .borrow()
            .iter()
            .any(|action| matches!(action, Action::ToggleReaction { .. })),
        "clicking a reaction item did not emit its action"
    );
}
