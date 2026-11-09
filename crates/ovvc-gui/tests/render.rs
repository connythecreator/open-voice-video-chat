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

use std::collections::HashMap;

use egui::{Context, RawInput, Rect, pos2, vec2};
use ovvc_control::{PresenceStatus, now_ms};
use ovvc_core::{
    AuthorId, ChannelId, ChannelMeta, EventBody, EventKind, GuildId, GuildMeta, Identity,
    MemberInfo, SignedEvent,
};
use ovvc_gui::state::{Action, AppState, Dialog, RequestTag};
use ovvc_ipc::{ConnectionStateDto, DaemonEvent, PeerSnapshot, Reply, SearchHit};

const GUILD: GuildId = GuildId([1; 32]);
const GENERAL: ChannelId = ChannelId([2; 16]);
const OFFTOPIC: ChannelId = ChannelId([3; 16]);

const SIZES: [[f32; 2]; 4] = [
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

fn member(identity: &Identity, name: &str) -> MemberInfo {
    MemberInfo {
        guild_id: GUILD,
        author: identity.author_id(),
        display_name: name.to_string(),
        joined_at: 1_700_000_000,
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
        RequestTag::Channels(GUILD),
        Ok(Reply::Channels(vec![
            channel(GENERAL, "general"),
            channel(OFFTOPIC, "off-topic"),
        ])),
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
        RequestTag::History {
            guild_id: GUILD,
            channel_id: GENERAL,
        },
        Ok(Reply::Events(vec![first, second, third_message, reaction])),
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
        })),
    );
    state.composer = "a draft message".to_string();
    state.dialog_input = "settings value".to_string();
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
        Dialog::Join,
        Dialog::Invite,
        Dialog::Settings,
    ] {
        for size in SIZES {
            let mut state = populated_state();
            state.dialog = dialog;
            render(&ctx, &mut state, size);
        }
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
        RequestTag::Channels(GUILD),
        Ok(Reply::Channels(vec![channel(GENERAL, "\u{1f680}-launch")])),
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
fn author_colours_are_deterministic() {
    let author: AuthorId = other().author_id();
    let first = ovvc_gui::ui::author_color(author);
    let second = ovvc_gui::ui::author_color(author);
    assert_eq!(first, second);

    let distinct = (0u8..32)
        .map(|seed| ovvc_gui::ui::author_color(Identity::from_seed([seed; 32]).author_id()))
        .collect::<std::collections::HashSet<_>>();
    assert!(distinct.len() > 1, "every author got the same colour");
}
