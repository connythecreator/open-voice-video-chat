//! The direct-message page and its optional window.
//!
//! The page is the primary surface: `ui::draw` hands the whole main window to
//! this module when the page is open. `[o] window` moves the same drawing into
//! a second viewport, and closing that viewport returns it to the page. Both
//! hosts read the one [`DmWindowState`], so they cannot drift and a DM reply
//! cannot land in the commune transcript.

use egui::Align;
use ovvc_control::PresenceStatus;

use crate::metrics as m;
use crate::state::{Action, AppState};
use crate::theme;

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

    ui.horizontal(|ui| {
        ui.label(
            egui::RichText::new("ovvc // dms")
                .size(m::TYPE_READ)
                .strong()
                .color(t.bright),
        );
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add(egui::Button::new(
                    egui::RichText::new("[x]")
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                ))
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
                && ui
                    .add(egui::Button::new(
                        egui::RichText::new("[o] window")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    ))
                    .on_hover_text("Open direct messages in their own window")
                    .clicked()
            {
                actions.push(Action::DetachDmWindow);
            }
            if selected.is_some()
                && state.dm.call_channel.is_none()
                && state.supports_capability(ovvc_ipc::CAP_DM_CALL)
                && ui
                    .add(egui::Button::new(
                        egui::RichText::new("[call]")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    ))
                    .on_hover_text("Start a call in this conversation")
                    .clicked()
                && let Some(guild_id) = state.dm.selected
            {
                actions.push(Action::StartDmCall { guild_id });
            }
            if selected.is_some()
                && ui
                    .add(egui::Button::new(
                        egui::RichText::new("[search]")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    ))
                    .on_hover_text("Search this conversation")
                    .clicked()
            {
                actions.push(Action::ToggleDmSearch);
            }
        });
    });

    egui::Panel::bottom("dm-status")
        .exact_size(20.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(egui::Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(8, 1)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.label(
                    egui::RichText::new(if state.connected {
                        "net:online"
                    } else {
                        "net:offline"
                    })
                    .size(m::TYPE_MICRO)
                    .color(if state.connected { t.green } else { t.red }),
                );
                ui.label(egui::RichText::new("|").size(m::TYPE_MICRO).color(t.faint));
                let peers = state.online_peers();
                ui.label(
                    egui::RichText::new(if peers == 1 {
                        "1 peer".to_string()
                    } else {
                        format!("{peers} peers")
                    })
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
                );
                ui.label(egui::RichText::new("|").size(m::TYPE_MICRO).color(t.faint));
                ui.label(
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
                    ui.label(egui::RichText::new("|").size(m::TYPE_MICRO).color(t.faint));
                    ui.label(
                        egui::RichText::new(format!("{} {}", code.id, code.title))
                            .size(m::TYPE_MICRO)
                            .color(t.red),
                    )
                    .on_hover_text("Diagnostics has the log");
                }
                if let Some(conversation) = &selected {
                    ui.label(egui::RichText::new("|").size(m::TYPE_MICRO).color(t.faint));
                    ui.label(
                        egui::RichText::new(&conversation.peer.display_name)
                            .size(m::TYPE_MICRO)
                            .color(t.muted),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if let Some(identity) = state.identity {
                        ui.label(
                            egui::RichText::new(format!("@{}", state.display_name(identity)))
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                });
            });
        });

    egui::Panel::bottom("dm-composer")
        .exact_size(66.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(egui::Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(8, 4)),
        )
        .show(ui, |ui| {
            let mut send = false;
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(">").size(m::TYPE_LABEL).color(t.accent));
                let response = ui.add_sized(
                    [(ui.available_width() - 96.0).max(120.0), 26.0],
                    egui::TextEdit::singleline(&mut state.dm.composer)
                        .hint_text("message")
                        .desired_width(f32::INFINITY),
                );
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    send = true;
                }
                if ui
                    .add(
                        egui::Button::new(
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
            ui.label(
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
        egui::Panel::bottom("dm-call")
            .exact_size(54.0)
            .frame(
                egui::Frame::new()
                    .fill(t.panel)
                    .stroke(egui::Stroke::new(1.0, t.border))
                    .inner_margin(egui::Margin::symmetric(8, 3)),
            )
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    if joined {
                        if ui
                            .add(egui::Button::new(
                                egui::RichText::new("[x] leave call")
                                    .size(m::TYPE_SMALL)
                                    .color(t.select_fg),
                            ))
                            .clicked()
                        {
                            actions.push(Action::DmVoiceLeave {
                                guild_id,
                                channel_id,
                            });
                        }
                    } else if ui
                        .add(egui::Button::new(
                            egui::RichText::new("[ join call ]")
                                .size(m::TYPE_SMALL)
                                .color(t.select_fg),
                        ))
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
                    if ui
                        .add(egui::Button::new(
                            egui::RichText::new(if muted { "[muted]" } else { "[mute]" })
                                .size(m::TYPE_MICRO)
                                .color(if muted { t.yellow } else { t.muted }),
                        ))
                        .clicked()
                    {
                        set_flag(actions, !muted, deafened, push_to_talk);
                    }
                    if ui
                        .add(egui::Button::new(
                            egui::RichText::new(if deafened { "[deafened]" } else { "[deafen]" })
                                .size(m::TYPE_MICRO)
                                .color(if deafened { t.yellow } else { t.muted }),
                        ))
                        .clicked()
                    {
                        set_flag(actions, muted, !deafened, push_to_talk);
                    }
                    if ui
                        .add(egui::Button::new(
                            egui::RichText::new(if push_to_talk { "[ptt on]" } else { "[ptt]" })
                                .size(m::TYPE_MICRO)
                                .color(if push_to_talk { t.green } else { t.muted }),
                        ))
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
                        ui.label(
                            egui::RichText::new(names.join(", "))
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                    if let Some(audio) = &state.dm.call_audio {
                        ui.label(
                            egui::RichText::new(crate::ui::audio_status(audio).0)
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                    if let Some(code) = dm_call_code(state) {
                        ui.label(
                            egui::RichText::new(format!("{} {}", code.id, code.title))
                                .size(m::TYPE_MICRO)
                                .color(t.red),
                        )
                        .on_hover_text("Diagnostics has the log");
                    }
                });
            });
    }

    egui::Panel::left("dm-conversations")
        .exact_size(220.0)
        .resizable(false)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("conversations")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for conversation in &state.dm.conversations {
                        let guild_id = conversation.guild.id;
                        let is_selected = state.dm.selected == Some(guild_id);
                        let unread = state.dm.unread.get(&guild_id).copied().unwrap_or(0);
                        let mut label = format!("* {}", conversation.peer.display_name);
                        if unread > 0 {
                            label.push_str(&format!(" [{unread}]"));
                        }
                        let mut button = egui::Button::new(
                            egui::RichText::new(label)
                                .size(m::TYPE_LABEL)
                                .color(if is_selected { t.select_fg } else { t.text }),
                        )
                        .frame(false);
                        if is_selected {
                            button = button.fill(t.select_bg);
                        }
                        if ui.add_sized([ui.available_width(), 22.0], button).clicked() {
                            actions.push(Action::SelectDm { guild_id });
                        }
                    }
                });
        });

    egui::Panel::right("dm-profile")
        .exact_size(180.0)
        .resizable(false)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("profile")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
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
                ui.label(
                    egui::RichText::new(&conversation.peer.display_name)
                        .size(m::TYPE_READ)
                        .strong()
                        .color(t.bright),
                );
                ui.label(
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
                    ui.label(
                        egui::RichText::new(format!("[media] {media} files"))
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    );
                }
            }
        });

    egui::CentralPanel::default().show(ui, |ui| {
        let Some(conversation) = &selected else {
            return;
        };
        let guild_id = conversation.guild.id;
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(&conversation.peer.display_name)
                    .size(m::TYPE_BODY_READ)
                    .strong()
                    .color(t.bright),
            );
            ui.label(
                egui::RichText::new(presence_line(state.presence_for(conversation.peer.author)))
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        });
        if state.dm.search_open {
            let mut run = false;
            ui.horizontal(|ui| {
                let response = ui.add_sized(
                    [(ui.available_width() - 86.0).max(120.0), 22.0],
                    egui::TextEdit::singleline(&mut state.dm.search_query)
                        .hint_text("search this conversation"),
                );
                if response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    run = true;
                }
                if ui
                    .add(egui::Button::new(
                        egui::RichText::new("[>] find")
                            .size(m::TYPE_SMALL)
                            .color(t.bright),
                    ))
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
        egui::ScrollArea::vertical()
            .id_salt("dm-transcript")
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for message in &state.dm.messages {
                    let response = ui.scope(|ui| {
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
                    ui.scroll_to_rect(rect, Some(Align::Center));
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

fn draw_dm_hits(
    ui: &mut egui::Ui,
    state: &AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(format!("{} results", state.dm.search_hits.len()))
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if state.dm.searching {
                ui.label(
                    egui::RichText::new("-- searching --")
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                );
                return;
            }
            for hit in &state.dm.search_hits {
                let name = state.display_name(hit.event.body.author);
                let preview = crate::markdown::plain(&hit.body).replace('\n', " ");
                if ui
                    .add(
                        egui::Button::new(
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
                ui.separator();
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
