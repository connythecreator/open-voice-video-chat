//! The separate direct-message window.
//!
//! The commune window keeps only a `[dms]` entry point. This window owns the
//! conversation list, the selected transcript and the peer profile, and it
//! reads its own [`DmWindowState`], so a DM reply cannot land in the commune
//! transcript.

use egui::Align;
use ovvc_control::PresenceStatus;

use crate::state::{Action, AppState};
use crate::theme;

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
                .size(13.0)
                .strong()
                .color(t.bright),
        );
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add(egui::Button::new(
                    egui::RichText::new("[x]").size(11.0).color(t.muted),
                ))
                .on_hover_text("Close the direct message window")
                .clicked()
            {
                actions.push(Action::CloseDmWindow);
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
                    .size(10.0)
                    .color(if state.connected { t.green } else { t.red }),
                );
                ui.label(egui::RichText::new("|").size(10.0).color(t.faint));
                let peers = state.online_peers();
                ui.label(
                    egui::RichText::new(if peers == 1 {
                        "1 peer".to_string()
                    } else {
                        format!("{peers} peers")
                    })
                    .size(10.0)
                    .color(t.muted),
                );
                ui.label(egui::RichText::new("|").size(10.0).color(t.faint));
                ui.label(egui::RichText::new("dms").size(10.0).color(t.muted));
                if let Some(conversation) = &selected {
                    ui.label(egui::RichText::new("|").size(10.0).color(t.faint));
                    ui.label(
                        egui::RichText::new(&conversation.peer.display_name)
                            .size(10.0)
                            .color(t.muted),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if let Some(identity) = state.identity {
                        ui.label(
                            egui::RichText::new(format!("@{}", state.display_name(identity)))
                                .size(10.0)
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
                ui.label(egui::RichText::new(">").size(12.0).color(t.accent));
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
                                .size(12.0)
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
                    .size(9.0)
                    .color(t.faint),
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

    egui::Panel::left("dm-conversations")
        .exact_size(220.0)
        .resizable(false)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new("conversations")
                    .size(11.0)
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
                            egui::RichText::new(label).size(12.0).color(if is_selected {
                                t.select_fg
                            } else {
                                t.text
                            }),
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
            ui.label(egui::RichText::new("profile").size(11.0).color(t.muted));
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
                        .size(13.0)
                        .strong()
                        .color(t.bright),
                );
                ui.label(
                    egui::RichText::new(presence_line(
                        state.presence_for(conversation.peer.author),
                    ))
                    .size(11.0)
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
                            .size(11.0)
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
                    .size(14.0)
                    .strong()
                    .color(t.bright),
            );
            ui.label(
                egui::RichText::new(presence_line(state.presence_for(conversation.peer.author)))
                    .size(11.0)
                    .color(t.muted),
            );
        });
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .stick_to_bottom(true)
            .show(ui, |ui| {
                for message in &state.dm.messages {
                    crate::ui::message_row(ui, state, guild_id, message, actions, &t);
                }
            });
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
