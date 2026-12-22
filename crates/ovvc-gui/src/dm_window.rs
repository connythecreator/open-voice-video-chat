//! The direct-message page and its optional window.
//!
//! The page is the primary surface: `ui::draw` hands the whole main window to
//! this module when the page is open. `[o] window` moves the same drawing into
//! a second viewport, and closing that viewport returns it to the page. Both
//! hosts read the one [`DmWindowState`], so they cannot drift and a DM reply
//! cannot land in the commune transcript.

use egui::Align;
use ovvc_control::PresenceStatus;
use ovvc_core::AuthorId;
use ovvc_ipc::{FriendEntry, FriendState};

use crate::components;
use crate::metrics as m;
use crate::state::{Action, AppState, FriendsSection};
use crate::theme;
use crate::widgets::option_button;

/// The registry entry for the last refused direct call. The bar shows the
/// stable code and title; the raw daemon message stays out of the frame.
fn dm_call_code(state: &AppState) -> Option<&'static ovvc_frontend::ErrorCode> {
    state.dm.call_code.and_then(ovvc_frontend::error_code_by_id)
}

/// Draw the whole direct-message window into the viewport's root UI.
pub fn draw(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    state.ensure_avatars(ui.ctx());
    let t = theme::palette(ui.ctx());
    let selected = state
        .dm
        .selected
        .and_then(|guild_id| {
            state
                .dm
                .conversations
                .iter()
                .find(|conversation| conversation.guild.id == guild_id)
        })
        .cloned();

    components::row(ui, |ui| {
        components::label(
            ui,
            egui::RichText::new("ovvc // dms")
                .size(m::TYPE_READ)
                .strong()
                .color(t.bright),
        );
        components::with_layout(ui, egui::Layout::right_to_left(Align::Center), |ui| {
            if components::add(
                ui,
                components::Button::new(
                    egui::RichText::new("[x]")
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                ),
            )
            .on_hover_text(if state.dm.detached {
                "Return this page to the main window"
            } else {
                "Close direct messages"
            })
            .clicked()
            {
                actions.push(if state.dm.detached {
                    Action::ReattachDmWindow
                } else {
                    Action::CloseDmWindow
                });
            }
            if !state.dm.detached
                && components::add(
                    ui,
                    components::Button::new(
                        egui::RichText::new("[o] window")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    ),
                )
                .on_hover_text("Open direct messages in their own window")
                .clicked()
            {
                actions.push(Action::DetachDmWindow);
            }
            if selected.is_some()
                && state.dm.call_channel.is_none()
                && state.supports_capability(ovvc_ipc::CAP_DM_CALL)
                && components::add(
                    ui,
                    components::Button::new(
                        egui::RichText::new("[call]")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    ),
                )
                .on_hover_text("Start a call in this conversation")
                .clicked()
                && let Some(guild_id) = state.dm.selected
            {
                actions.push(Action::StartDmCall { guild_id });
            }
            if selected.is_some()
                && components::add(
                    ui,
                    components::Button::new(
                        egui::RichText::new("[search]")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    ),
                )
                .on_hover_text("Search this conversation")
                .clicked()
            {
                actions.push(Action::ToggleDmSearch);
            }
        });
    });

    components::Panel::bottom("dm-status")
        .exact_size(20.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(egui::Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(8, 1)),
        )
        .show(ui, |ui| {
            components::centered_row(ui, |ui| {
                components::label(
                    ui,
                    egui::RichText::new(if state.connected {
                        "net:online"
                    } else {
                        "net:offline"
                    })
                    .size(m::TYPE_MICRO)
                    .color(if state.connected { t.green } else { t.red }),
                );
                components::label(
                    ui,
                    egui::RichText::new("|").size(m::TYPE_MICRO).color(t.muted),
                );
                let peers = state.online_peers();
                components::label(
                    ui,
                    egui::RichText::new(if peers == 1 {
                        "1 peer".to_string()
                    } else {
                        format!("{peers} peers")
                    })
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
                );
                components::label(
                    ui,
                    egui::RichText::new("|").size(m::TYPE_MICRO).color(t.muted),
                );
                components::label(
                    ui,
                    egui::RichText::new("dms")
                        .size(m::TYPE_MICRO)
                        .color(t.muted),
                );
                // The global error list is the only error home; this row is a
                // status row, not a place for a daemon message. A refused call
                // start shows its registry code instead.
                if state.dm.call_channel.is_none()
                    && let Some(code) = dm_call_code(state)
                {
                    components::label(
                        ui,
                        egui::RichText::new("|").size(m::TYPE_MICRO).color(t.muted),
                    );
                    components::label(
                        ui,
                        egui::RichText::new(format!("{} {}", code.id, code.title))
                            .size(m::TYPE_MICRO)
                            .color(t.red),
                    )
                    .on_hover_text("Diagnostics has the log");
                }
                if let Some(conversation) = &selected {
                    components::label(
                        ui,
                        egui::RichText::new("|").size(m::TYPE_MICRO).color(t.muted),
                    );
                    components::label(
                        ui,
                        egui::RichText::new(&conversation.peer.display_name)
                            .size(m::TYPE_MICRO)
                            .color(t.muted),
                    );
                }
                components::with_layout(ui, egui::Layout::right_to_left(Align::Center), |ui| {
                    if let Some(identity) = state.identity {
                        components::label(
                            ui,
                            egui::RichText::new(format!("@{}", state.display_name(identity)))
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                });
            });
        });

    components::Panel::bottom("dm-composer")
        .exact_size(66.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(egui::Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(8, 4)),
        )
        .show(ui, |ui| {
            let mut send = false;
            components::row(ui, |ui| {
                components::label(
                    ui,
                    egui::RichText::new(">").size(m::TYPE_LABEL).color(t.accent),
                );
                let response = components::add_sized(
                    ui,
                    [(ui.available_width() - 96.0).max(120.0), 26.0],
                    components::TextField::singleline(&mut state.dm.composer)
                        .hint_text("message")
                        .desired_width(f32::INFINITY),
                );
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    send = true;
                }
                if components::add(
                    ui,
                    components::Button::new(
                        egui::RichText::new("[>] send")
                            .size(m::TYPE_LABEL)
                            .color(t.select_fg),
                    )
                    .fill(t.accent),
                )
                .clicked()
                {
                    send = true;
                }
            });
            components::label(
                ui,
                egui::RichText::new("enter: send  shift+enter: newline")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
            if send
                && let (Some(guild_id), Some(channel_id)) = (state.dm.selected, state.dm.channel)
            {
                let body = state.dm.composer.trim().to_string();
                if !body.is_empty() {
                    actions.push(Action::SendDmMessage {
                        guild_id,
                        channel_id,
                        body,
                    });
                    state.dm.composer.clear();
                }
            }
        });

    if let Some(channel_id) = state.dm.call_channel
        && let Some(guild_id) = state.dm.selected
    {
        let joined = state.dm.call_voice.as_ref().is_some_and(|snapshot| {
            state.identity.is_some_and(|author| {
                snapshot
                    .members
                    .iter()
                    .any(|member| member.author == author)
            })
        });
        let muted = state.voice.muted;
        let deafened = state.voice.deafened;
        let push_to_talk = state.voice.push_to_talk;
        components::Panel::bottom("dm-call")
            .exact_size(54.0)
            .frame(
                egui::Frame::new()
                    .fill(t.panel)
                    .stroke(egui::Stroke::new(1.0, t.border))
                    .inner_margin(egui::Margin::symmetric(8, 3)),
            )
            .show(ui, |ui| {
                components::row(ui, |ui| {
                    if joined {
                        if components::add(
                            ui,
                            components::Button::new(
                                egui::RichText::new("[x] leave call")
                                    .size(m::TYPE_SMALL)
                                    .color(t.select_fg),
                            ),
                        )
                        .clicked()
                        {
                            actions.push(Action::DmVoiceLeave {
                                guild_id,
                                channel_id,
                            });
                        }
                    } else if components::add(
                        ui,
                        components::Button::new(
                            egui::RichText::new("[ join call ]")
                                .size(m::TYPE_SMALL)
                                .color(t.select_fg),
                        ),
                    )
                    .clicked()
                    {
                        actions.push(Action::DmVoiceJoin {
                            guild_id,
                            channel_id,
                            muted,
                            deafened,
                            push_to_talk,
                        });
                    }
                    let set_flag = |actions: &mut Vec<Action>, muted, deafened, push_to_talk| {
                        actions.push(Action::DmSetVoiceState {
                            guild_id,
                            channel_id,
                            muted,
                            deafened,
                            push_to_talk,
                        });
                    };
                    if components::add(
                        ui,
                        components::Button::new(
                            egui::RichText::new(if muted { "[muted]" } else { "[mute]" })
                                .size(m::TYPE_MICRO)
                                .color(if muted { t.yellow } else { t.muted }),
                        ),
                    )
                    .clicked()
                    {
                        set_flag(actions, !muted, deafened, push_to_talk);
                    }
                    if components::add(
                        ui,
                        components::Button::new(
                            egui::RichText::new(if deafened { "[deafened]" } else { "[deafen]" })
                                .size(m::TYPE_MICRO)
                                .color(if deafened { t.yellow } else { t.muted }),
                        ),
                    )
                    .clicked()
                    {
                        set_flag(actions, muted, !deafened, push_to_talk);
                    }
                    if components::add(
                        ui,
                        components::Button::new(
                            egui::RichText::new(if push_to_talk { "[ptt on]" } else { "[ptt]" })
                                .size(m::TYPE_MICRO)
                                .color(if push_to_talk { t.green } else { t.muted }),
                        ),
                    )
                    .clicked()
                    {
                        set_flag(actions, muted, deafened, !push_to_talk);
                    }
                    if let Some(snapshot) = &state.dm.call_voice {
                        let names: Vec<String> = snapshot
                            .members
                            .iter()
                            .map(|member| state.display_name(member.author))
                            .collect();
                        components::label(
                            ui,
                            egui::RichText::new(names.join(", "))
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                    if let Some(audio) = &state.dm.call_audio {
                        components::label(
                            ui,
                            egui::RichText::new(crate::ui::audio_status(audio).0)
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                    if let Some(code) = dm_call_code(state) {
                        components::label(
                            ui,
                            egui::RichText::new(format!("{} {}", code.id, code.title))
                                .size(m::TYPE_MICRO)
                                .color(t.red),
                        )
                        .on_hover_text("Diagnostics has the log");
                    }
                });
            });
    }

    let selected_peer = selected
        .as_ref()
        .map(|conversation| conversation.peer.author);
    components::Panel::left("dm-conversations")
        .exact_size(220.0)
        .resizable(false)
        .show(ui, |ui| {
            draw_friends_rail(ui, state, actions, selected_peer, &t);
        });

    components::Panel::right("dm-profile")
        .exact_size(180.0)
        .resizable(false)
        .show(ui, |ui| {
            components::label(
                ui,
                egui::RichText::new("profile")
                    .size(m::TYPE_MICRO)
                    .strong()
                    .color(t.accent),
            );
            if let Some(conversation) = &selected {
                crate::ui::avatar_tile(
                    ui,
                    conversation.peer.author,
                    t.cyan,
                    state.presence_for(conversation.peer.author),
                    state.avatar_image(conversation.peer.author),
                    &t,
                );
                components::label(
                    ui,
                    egui::RichText::new(&conversation.peer.display_name)
                        .size(m::TYPE_READ)
                        .strong()
                        .color(t.bright),
                );
                components::label(
                    ui,
                    egui::RichText::new(presence_line(
                        state.presence_for(conversation.peer.author),
                    ))
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
                );
                let media = state
                    .dm
                    .messages
                    .iter()
                    .map(|message| message.attachments.len())
                    .sum::<usize>();
                if media > 0 {
                    components::label(
                        ui,
                        egui::RichText::new(format!("[media] {media} files"))
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    );
                }
            }
        });

    components::CentralPanel::default().show(ui, |ui| {
        let Some(conversation) = &selected else {
            components::centered_column(ui, |ui| {
                components::space(ui, 24.0);
                components::label(
                    ui,
                    egui::RichText::new("select a friend or conversation")
                        .size(m::TYPE_BODY_READ)
                        .color(t.muted),
                );
                components::label(
                    ui,
                    egui::RichText::new("accepted friends open a direct message from the rail")
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                );
            });
            return;
        };
        let guild_id = conversation.guild.id;
        components::row(ui, |ui| {
            components::label(
                ui,
                egui::RichText::new(&conversation.peer.display_name)
                    .size(m::TYPE_BODY_READ)
                    .strong()
                    .color(t.bright),
            );
            components::label(
                ui,
                egui::RichText::new(presence_line(state.presence_for(conversation.peer.author)))
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        });
        if state.dm.search_open {
            let mut run = false;
            components::row(ui, |ui| {
                let response = components::add_sized(
                    ui,
                    [(ui.available_width() - 86.0).max(120.0), 22.0],
                    components::TextField::singleline(&mut state.dm.search_query)
                        .hint_text("search this conversation"),
                );
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    run = true;
                }
                if components::add(
                    ui,
                    components::Button::new(
                        egui::RichText::new("[>] find")
                            .size(m::TYPE_SMALL)
                            .color(t.bright),
                    ),
                )
                .clicked()
                {
                    run = true;
                }
            });
            if run {
                let query = state.dm.search_query.trim().to_string();
                if !query.is_empty() {
                    actions.push(Action::SearchDm { guild_id, query });
                }
            }
        }

        let query = state.dm.search_query.trim().to_string();
        let showing_hits = state.dm.search_open
            && !query.is_empty()
            && state.dm.searched_query.as_deref() == Some(query.as_str());
        if showing_hits {
            draw_dm_hits(ui, state, actions, &t);
            return;
        }

        let jump = state.dm.jump_to;
        let mut jump_rect = None;
        components::Scroll::vertical()
            .id_salt("dm-transcript")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for message in &state.dm.messages {
                    let response = components::scope(ui, |ui| {
                        crate::ui::message_row(
                            ui,
                            state,
                            guild_id,
                            state.dm.channel,
                            message,
                            actions,
                            &t,
                        );
                    });
                    if jump == Some(message.event_id) {
                        jump_rect = Some(response.response.rect);
                    }
                }
                if let Some(rect) = jump_rect {
                    // A search hit lands on its message instead of leaving the
                    // reader at the bottom of the conversation.
                    components::scroll_to_rect(ui, rect, Some(Align::Center));
                }
            });
        if jump_rect.is_some() {
            state.dm.jump_to = None;
        } else if jump.is_some()
            && !state.dm.history_loading
            && state.dm.loaded_channel == state.dm.channel
        {
            // The hit is older than the page the transcript keeps in memory.
            // Say so once rather than pinning every later frame to a message
            // that is not there.
            state.dm.jump_to = None;
            state.notice = Some(
                "that message is older than the loaded history; scroll up to load it".to_string(),
            );
        }
        let call_snapshot = state.dm.call_voice.clone();
        let stage_h = ui.available_height().clamp(120.0, 220.0);
        crate::ui::draw_call_stage(ui, state, call_snapshot.as_ref(), &t, stage_h);
    });
}

/// Draw the Friends/DM rail: the section tabs, the filtered friend rows, the
/// conversation list and the add-from-commune candidates.
///
/// The rail reads `state.friends` and `state.dm.conversations`; it never keeps
/// a second relationship list. Every action is one of the existing friend or
/// DM [`Action`]s, so a write still goes through the same daemon op.
fn draw_friends_rail(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    selected_peer: Option<AuthorId>,
    t: &theme::Palette,
) {
    components::label(
        ui,
        egui::RichText::new("friends")
            .size(m::TYPE_MICRO)
            .strong()
            .color(t.accent),
    );
    let current = state.dm.friends_section;
    let mut chosen = current;
    components::wrapped_row(ui, |ui| {
        components::row_gap(ui, 2.0);
        for section in FriendsSection::ALL {
            if option_button(
                ui,
                section.label(),
                &section.accessible(),
                section == current,
                t,
            )
            .clicked()
            {
                chosen = section;
            }
        }
    });
    if chosen != current {
        state.dm.friends_section = chosen;
    }
    components::separator(ui);

    let section = state.dm.friends_section;
    let rows = state.friends_in_section(section);
    components::Scroll::vertical()
        .id_salt("friends-rail")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if rows.is_empty() {
                components::label(
                    ui,
                    egui::RichText::new(empty_section_line(section))
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                );
            }
            for entry in &rows {
                draw_friend_row(ui, state, entry, selected_peer, actions, t);
            }
            if section == FriendsSection::All {
                draw_conversations(ui, state, actions, t);
                draw_add_from_commune(ui, state, actions, t);
            }
        });
}

/// The sentence under a tab that has no rows. It names what could appear
/// there instead of leaving a blank panel.
fn empty_section_line(section: FriendsSection) -> &'static str {
    match section {
        FriendsSection::All => "no friends yet. requests and accepted friendships appear here.",
        FriendsSection::Online => "no friends are online right now.",
        FriendsSection::Pending => "no pending requests.",
        FriendsSection::Blocked => "no blocked users.",
    }
}

/// One relationship row. Accepted friends are clickable and open their direct
/// conversation; the other states show the action that can settle them.
fn draw_friend_row(
    ui: &mut egui::Ui,
    state: &AppState,
    entry: &FriendEntry,
    selected_peer: Option<AuthorId>,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let name = state.display_name(entry.author);
    let context = state.selected_guild;
    let shared = context.is_some_and(|_| {
        state
            .members
            .iter()
            .any(|member| member.author == entry.author)
    });
    let context_reason = if shared {
        "send this relationship through the selected commune"
    } else {
        "select a commune you both belong to first"
    };

    if entry.state != FriendState::Friends {
        components::row(ui, |ui| {
            components::label(
                ui,
                egui::RichText::new(&name).size(m::TYPE_LABEL).color(t.text),
            );
            components::with_layout(ui, egui::Layout::right_to_left(Align::Center), |ui| {
                components::label(
                    ui,
                    egui::RichText::new(entry.state.label())
                        .size(m::TYPE_MICRO)
                        .color(match entry.state {
                            FriendState::Friends => t.accent,
                            FriendState::Incoming | FriendState::Outgoing => t.bright,
                            FriendState::Blocked => t.faint,
                            FriendState::None => t.faint,
                        }),
                );
            });
        });
    }

    match entry.state {
        FriendState::Friends => {
            let status = state.presence_for(entry.author);
            let presence = friend_presence_line(state, entry.author, status);
            let is_selected = selected_peer == Some(entry.author);
            let label = format!("{name}\n{presence}");
            let mut button = components::Button::new(
                egui::RichText::new(label)
                    .size(m::TYPE_SMALL)
                    .color(if is_selected { t.select_fg } else { t.text }),
            )
            .frame(false);
            if is_selected {
                button = button.fill(t.select_bg);
            }
            let enabled = is_selected || conversation_for(state, entry.author).is_some() || shared;
            let response = components::add_enabled(ui, enabled, button);
            ui.ctx().accesskit_node_builder(response.id, |node| {
                node.set_role(egui::accesskit::Role::Button);
                node.set_label(format!("{name}, {presence}"));
                node.set_description(if is_selected {
                    "current direct conversation".to_string()
                } else {
                    format!("open direct message with {name}")
                });
                if !enabled {
                    node.set_disabled();
                }
            });
            let response = response.on_hover_text(if enabled {
                format!("open the direct message with {name}")
            } else {
                "open a commune you both share first".to_string()
            });
            if response.clicked()
                && let Some(action) = open_friend_action(state, entry.author)
            {
                actions.push(action);
            }
            components::wrapped_row(ui, |ui| {
                components::row_gap(ui, 4.0);
                if rail_action(
                    ui,
                    "remove",
                    &format!("remove {name} from friends"),
                    shared,
                    context_reason,
                    t,
                ) && let Some(guild_id) = context
                {
                    actions.push(Action::RespondFriendRequest {
                        guild_id,
                        peer: entry.author,
                        accepted: false,
                    });
                }
                if rail_action(
                    ui,
                    "block",
                    &format!("block {name}"),
                    true,
                    "block this person locally",
                    t,
                ) {
                    actions.push(Action::SetPeerBlocked {
                        peer: entry.author,
                        blocked: true,
                    });
                }
            });
        }
        FriendState::Incoming => {
            components::label(
                ui,
                egui::RichText::new("incoming request")
                    .size(m::TYPE_MICRO)
                    .color(t.bright),
            );
            components::wrapped_row(ui, |ui| {
                components::row_gap(ui, 4.0);
                if rail_action(
                    ui,
                    "accept",
                    &format!("accept friend request from {name}"),
                    shared,
                    context_reason,
                    t,
                ) && let Some(guild_id) = context
                {
                    actions.push(Action::RespondFriendRequest {
                        guild_id,
                        peer: entry.author,
                        accepted: true,
                    });
                }
                if rail_action(
                    ui,
                    "decline",
                    &format!("decline friend request from {name}"),
                    shared,
                    context_reason,
                    t,
                ) && let Some(guild_id) = context
                {
                    actions.push(Action::RespondFriendRequest {
                        guild_id,
                        peer: entry.author,
                        accepted: false,
                    });
                }
            });
        }
        FriendState::Outgoing => {
            components::label(
                ui,
                egui::RichText::new("pending request")
                    .size(m::TYPE_MICRO)
                    .color(t.bright),
            );
            if rail_action(
                ui,
                "cancel",
                &format!("cancel friend request to {name}"),
                shared,
                context_reason,
                t,
            ) && let Some(guild_id) = context
            {
                actions.push(Action::RespondFriendRequest {
                    guild_id,
                    peer: entry.author,
                    accepted: false,
                });
            }
        }
        FriendState::Blocked => {
            components::label(
                ui,
                egui::RichText::new("blocked locally")
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
            );
            if rail_action(
                ui,
                "unblock",
                &format!("unblock {name}"),
                true,
                "remove the local block",
                t,
            ) {
                actions.push(Action::SetPeerBlocked {
                    peer: entry.author,
                    blocked: false,
                });
            }
        }
        FriendState::None => {}
    }
    components::space(ui, 2.0);
}

/// The direct conversation that already exists for `author`, if any.
fn conversation_for(state: &AppState, author: AuthorId) -> Option<ovvc_core::GuildId> {
    state
        .dm
        .conversations
        .iter()
        .find(|conversation| conversation.peer.author == author)
        .map(|conversation| conversation.guild.id)
}

/// Select an existing conversation, or ask the daemon to open one. The context
/// is the selected share; without one the row is disabled rather than sending a
/// write the backend cannot place.
fn open_friend_action(state: &AppState, author: AuthorId) -> Option<Action> {
    if let Some(guild_id) = conversation_for(state, author) {
        return Some(Action::SelectDm { guild_id });
    }
    state
        .selected_guild
        .map(|context| Action::OpenDirectMessage {
            context,
            peer: author,
        })
}

/// Presence and last-seen for a friend row.
///
/// Presence comes from the same map the member panel uses. Last-seen only
/// exists for a member of the selected guild's control roster; when the roster
/// has no entry the row says `unavailable` instead of showing a made-up time.
fn friend_presence_line(state: &AppState, author: AuthorId, status: PresenceStatus) -> String {
    if status == PresenceStatus::Online {
        return presence_line(status).to_string();
    }
    match state.last_seen_for(author) {
        Some(last_seen_ms) => {
            let seconds = last_seen_ms / 1_000;
            format!(
                "{}, last seen {} {}",
                presence_line(status),
                ovvc_frontend::format_date(seconds),
                crate::ui::format_time(seconds)
            )
        }
        None => format!("{}, last seen unavailable", presence_line(status)),
    }
}

/// The existing conversation list, badged and highlighted the same way the
/// page did before the friends rail was added.
fn draw_conversations(
    ui: &mut egui::Ui,
    state: &AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    components::space(ui, 6.0);
    components::label(
        ui,
        egui::RichText::new("conversations")
            .size(m::TYPE_MICRO)
            .strong()
            .color(t.accent),
    );
    if state.dm.conversations.is_empty() {
        components::label(
            ui,
            egui::RichText::new("no direct conversations yet.")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
        return;
    }
    for conversation in &state.dm.conversations {
        let guild_id = conversation.guild.id;
        let is_selected = state.dm.selected == Some(guild_id);
        let unread = state.dm.unread.get(&guild_id).copied().unwrap_or(0);
        let name = state.dm_name(conversation);
        let mut label = format!("* {name}");
        if unread > 0 {
            label.push_str(&format!(" [{unread}]"));
        }
        let mut button = components::Button::new(
            egui::RichText::new(label)
                .size(m::TYPE_LABEL)
                .color(if is_selected { t.select_fg } else { t.text }),
        )
        .frame(false);
        if is_selected {
            button = button.fill(t.select_bg);
        }
        let response = components::add_sized(ui, [ui.available_width(), 22.0], button);
        ui.ctx().accesskit_node_builder(response.id, |node| {
            node.set_role(egui::accesskit::Role::Button);
            node.set_label(format!("open conversation with {name}"));
            if is_selected {
                node.set_description("current conversation");
            }
        });
        if response.clicked() {
            actions.push(Action::SelectDm { guild_id });
        }
    }
}

/// Add-from-commune lives here because the profile surface never had a friend
/// action; a profile is still the place to open the DM, not to write a
/// relationship. The candidates are the selected commune's current members,
/// not a fabricated search index.
fn draw_add_from_commune(
    ui: &mut egui::Ui,
    state: &AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    components::space(ui, 6.0);
    components::separator(ui);
    components::label(
        ui,
        egui::RichText::new("add from this commune")
            .size(m::TYPE_MICRO)
            .strong()
            .color(t.accent),
    );
    let Some(guild_id) = state.selected_guild else {
        components::label(
            ui,
            egui::RichText::new(
                "select a commune first; a request must travel through one you share",
            )
            .size(m::TYPE_SMALL)
            .color(t.muted),
        );
        return;
    };
    if state.is_direct_guild(guild_id) {
        components::label(
            ui,
            egui::RichText::new("open a commune to add one of its members")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
        return;
    }
    let mut candidates = Vec::new();
    for member in &state.members {
        if state.is_self(member.author) {
            continue;
        }
        if state
            .friends
            .iter()
            .any(|entry| entry.author == member.author)
        {
            continue;
        }
        candidates.push(member.author);
        if candidates.len() == 4 {
            break;
        }
    }
    if candidates.is_empty() {
        components::label(
            ui,
            egui::RichText::new("every current member is already a friend, request or block")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
        return;
    }
    for author in candidates {
        let name = state.display_name(author);
        components::wrapped_row(ui, |ui| {
            components::row_gap(ui, 4.0);
            components::label(
                ui,
                egui::RichText::new(&name).size(m::TYPE_SMALL).color(t.text),
            );
            if rail_action(
                ui,
                "add friend",
                &format!("add friend {name}"),
                true,
                "send a friend request",
                t,
            ) {
                actions.push(Action::SendFriendRequest {
                    guild_id,
                    peer: author,
                });
            }
        });
    }
}

/// A compact `[ label ]` action in the rail with an explicit AccessKit name and
/// the reason when it is refused.
fn rail_action(
    ui: &mut egui::Ui,
    label: &str,
    accessible: &str,
    enabled: bool,
    reason: &str,
    t: &theme::Palette,
) -> bool {
    let text = format!("[ {label} ]");
    let response = components::add_enabled(
        ui,
        enabled,
        components::Button::new(
            egui::RichText::new(text)
                .size(m::TYPE_MICRO)
                .color(if enabled { t.bright } else { t.faint }),
        ),
    );
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(accessible);
        node.set_description(reason);
        if !enabled {
            node.set_disabled();
        }
    });
    response.on_hover_text(reason).clicked()
}

fn draw_dm_hits(
    ui: &mut egui::Ui,
    state: &AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    components::space(ui, 4.0);
    components::label(
        ui,
        egui::RichText::new(format!("{} results", state.dm.search_hits.len()))
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    if state.dm.search_more {
        components::label(
            ui,
            egui::RichText::new("older messages were not searched")
                .size(m::TYPE_MICRO)
                .color(t.muted),
        );
    }
    components::Scroll::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if state.dm.searching {
                components::label(
                    ui,
                    egui::RichText::new("-- searching --")
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                );
                return;
            }
            for hit in &state.dm.search_hits {
                let name = state.display_name(hit.event.body.author);
                let preview = crate::markdown::plain(&hit.body).replace('\n', " ");
                if components::add(
                    ui,
                    components::Button::new(
                        egui::RichText::new(format!("<{name}>\n  {preview}"))
                            .size(m::TYPE_LABEL)
                            .color(t.text),
                    )
                    .frame(false)
                    .wrap(),
                )
                .clicked()
                    && let Ok(event_id) = hit.event.id()
                {
                    actions.push(Action::OpenDmSearchHit { event_id });
                }
                components::separator(ui);
            }
        });
}

fn presence_line(status: PresenceStatus) -> &'static str {
    match status {
        PresenceStatus::Online => "* online",
        PresenceStatus::Away => "~ away",
        PresenceStatus::DoNotDisturb => "! dnd",
        PresenceStatus::Offline => "- offline",
    }
}
