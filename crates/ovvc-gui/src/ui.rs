//! egui rendering. Every interaction is expressed as an [`Action`]; this module
//! never talks to the daemon itself, which is what lets the headless tests run
//! the whole layout without a runtime.

use egui::text::LayoutJob;
use egui::{
    Align2, Color32, CornerRadius, FontFamily, FontId, RichText, Sense, Stroke, TextFormat,
};
use ovvc_control::now_ms;
use ovvc_core::{AuthorId, ChannelMeta, GuildId, GuildMeta};
use ovvc_ipc::SearchHit;

use crate::markdown;
use crate::state::{Action, AppState, Dialog, MessageView};
use crate::theme;

pub fn draw(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    draw_top_bar(ui, state, actions);
    draw_guild_rail(ui, state, actions);
    if state.selected_guild.is_some() {
        draw_channel_sidebar(ui, state, actions);
    }
    if state.show_members && state.selected_guild.is_some() {
        draw_member_panel(ui, state);
    }
    if state.selected_channel.is_some() {
        draw_composer(ui, state, actions);
    }
    draw_central(ui, state, actions);
    let ctx = ui.ctx().clone();
    draw_dialogs(&ctx, state, actions);
}

// --- top bar ---------------------------------------------------------------

fn draw_top_bar(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    egui::Panel::top("top")
        .exact_size(46.0)
        .frame(
            egui::Frame::new()
                .fill(theme::RAIL)
                .inner_margin(egui::Margin::symmetric(12, 7)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.label(
                    RichText::new("ovvc")
                        .size(18.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.add_space(6.0);
                connection_pill(ui, state);
                ui.add_space(8.0);

                let search_width = (ui.available_width() - 150.0).max(120.0);
                let response = ui.add_sized(
                    [search_width, 26.0],
                    egui::TextEdit::singleline(&mut state.search_query)
                        .hint_text("Search messages"),
                );
                if response.lost_focus()
                    && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    && let Some(guild_id) = state.selected_guild
                    && !state.search_query.trim().is_empty()
                {
                    actions.push(Action::Search {
                        guild_id,
                        query: state.search_query.trim().to_string(),
                    });
                }

                let members_label = if state.show_members {
                    "Hide members"
                } else {
                    "Show members"
                };
                if ui.button(members_label).clicked() {
                    state.show_members = !state.show_members;
                }
                if ui.button("Settings").clicked() {
                    state.dialog_input = state
                        .identity
                        .map(|author| state.display_name(author))
                        .unwrap_or_default();
                    state.dialog = Dialog::Settings;
                }
            });
        });
}

fn connection_pill(ui: &mut egui::Ui, state: &AppState) {
    let (label, color) = if state.connected {
        ("daemon connected", theme::GREEN)
    } else {
        ("daemon offline", theme::RED)
    };
    ui.add(
        egui::Button::new(RichText::new(label).size(12.0).color(color))
            .frame(false)
            .fill(Color32::TRANSPARENT),
    )
    .on_hover_text(match (&state.daemon_error, state.reconnect_attempts) {
        (Some(error), attempts) if attempts > 0 => {
            format!("{error} (reconnect attempts: {attempts})")
        }
        (Some(error), _) => error.clone(),
        _ => "The GUI is a thin client of ovvc-daemon".to_string(),
    });
}

// --- guild rail ------------------------------------------------------------

fn draw_guild_rail(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    egui::Panel::left("guild-rail")
        .exact_size(72.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(theme::RAIL)
                .inner_margin(egui::Margin::symmetric(10, 10)),
        )
        .show(ui, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(2.0);
                for guild in state.guilds.clone() {
                    if guild_button(ui, state, &guild).clicked() {
                        actions.push(Action::SelectGuild(guild.id));
                    }
                    ui.add_space(6.0);
                }
                ui.add_space(6.0);
                if rail_action(ui, "+", "Create a guild") {
                    state.dialog_input.clear();
                    state.dialog = Dialog::CreateGuild;
                }
                ui.add_space(4.0);
                if rail_action(ui, ">", "Join a guild with an invite") {
                    state.dialog_input.clear();
                    state.dialog = Dialog::Join;
                }
            });
        });
}

fn rail_action(ui: &mut egui::Ui, glyph: &str, tooltip: &str) -> bool {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), Sense::click());
    let fill = if response.hovered() {
        theme::GREEN
    } else {
        theme::SIDEBAR
    };
    ui.painter().rect_filled(rect, CornerRadius::same(14), fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(20.0),
        Color32::WHITE,
    );
    response.on_hover_text(tooltip).clicked()
}

fn guild_button(ui: &mut egui::Ui, state: &AppState, guild: &GuildMeta) -> egui::Response {
    let selected = state.selected_guild == Some(guild.id);
    let unread: usize = if selected {
        state
            .channels
            .iter()
            .map(|channel| state.unread_for(channel.id))
            .sum()
    } else {
        0
    };
    let (rect, response) = ui.allocate_exact_size(egui::vec2(46.0, 46.0), Sense::click());
    let fill = if selected {
        theme::ACCENT
    } else if response.hovered() {
        theme::HOVER
    } else {
        theme::SIDEBAR
    };
    ui.painter().rect_filled(rect, CornerRadius::same(14), fill);
    let initial = guild
        .name
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string());
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        initial,
        FontId::proportional(18.0),
        Color32::WHITE,
    );
    if unread > 0 {
        ui.painter().circle_filled(
            egui::pos2(rect.right() - 4.0, rect.top() + 4.0),
            5.0,
            theme::RED,
        );
    }
    response.on_hover_text(guild.name.clone())
}

// --- channel sidebar -------------------------------------------------------

fn draw_channel_sidebar(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    egui::Panel::left("channels")
        .exact_size(232.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(theme::SIDEBAR)
                .inner_margin(egui::Margin::symmetric(10, 10)),
        )
        .show(ui, |ui| {
            let guild_name = state
                .selected_guild_meta()
                .map(|guild| guild.name.clone())
                .unwrap_or_else(|| "Guild".to_string());
            ui.horizontal(|ui| {
                ui.label(RichText::new(guild_name).strong().color(Color32::WHITE));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.small_button("Join").clicked() {
                        state.dialog_input.clear();
                        state.dialog = Dialog::Join;
                    }
                    if ui.small_button("Invite").clicked() {
                        state.invite_code.clear();
                        state.dialog_input.clear();
                        state.dialog = Dialog::Invite;
                    }
                });
            });
            ui.add_space(8.0);
            ui.label(
                RichText::new("CHANNELS")
                    .size(11.0)
                    .color(theme::MUTED)
                    .strong(),
            );
            ui.separator();

            let channels = state.channels.clone();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height((ui.available_height() - 92.0).max(80.0))
                .show(ui, |ui| {
                    for channel in channels {
                        if channel_row(ui, state, &channel).clicked() {
                            actions.push(Action::SelectChannel {
                                guild_id: channel.guild_id,
                                channel_id: channel.id,
                            });
                        }
                    }
                    if state.selected_guild.is_some() {
                        ui.add_space(6.0);
                        if ui.button("+ New channel").clicked() {
                            state.dialog_input.clear();
                            state.dialog = Dialog::CreateChannel;
                        }
                    }
                });

            ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                let identity = state.identity;
                let name = identity
                    .map(|author| state.display_name(author))
                    .unwrap_or_else(|| "offline".to_string());
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(26.0, 26.0), Sense::hover());
                    let seed = identity.map(|author| *author.as_bytes());
                    avatar(
                        ui,
                        rect,
                        &name,
                        seed.as_ref().map_or(&[][..], |bytes| &bytes[..]),
                    );
                    ui.vertical(|ui| {
                        ui.label(RichText::new(name).size(13.0).color(Color32::WHITE));
                        ui.label(
                            RichText::new(if state.connected { "online" } else { "offline" })
                                .size(11.0)
                                .color(theme::MUTED),
                        );
                    });
                });
            });
        });
}

fn channel_row(ui: &mut egui::Ui, state: &AppState, channel: &ChannelMeta) -> egui::Response {
    let selected = state.selected_channel == Some(channel.id);
    let unread = state.unread_for(channel.id);
    let color = if selected {
        Color32::WHITE
    } else if unread > 0 {
        theme::TEXT
    } else {
        theme::MUTED
    };
    let label = if unread > 0 {
        format!("#  {}    {}", channel.name, unread)
    } else {
        format!("#  {}", channel.name)
    };
    let response = ui.add_sized(
        [ui.available_width(), 28.0],
        egui::Button::new(RichText::new(label).color(color))
            .frame(selected)
            .fill(if selected {
                theme::HOVER
            } else {
                Color32::TRANSPARENT
            })
            .corner_radius(CornerRadius::same(4)),
    );
    response.on_hover_text(format!("#{}", channel.name))
}

// --- member panel ----------------------------------------------------------

fn draw_member_panel(ui: &mut egui::Ui, state: &AppState) {
    egui::Panel::right("members")
        .exact_size(196.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(theme::SIDEBAR)
                .inner_margin(egui::Margin::symmetric(10, 12)),
        )
        .show(ui, |ui| {
            ui.label(
                RichText::new(format!("MEMBERS  {}", state.members.len()))
                    .size(11.0)
                    .strong()
                    .color(theme::MUTED),
            );
            ui.separator();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    for member in &state.members {
                        let status = state.presence_for(member.author);
                        ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(egui::vec2(22.0, 22.0), Sense::hover());
                            avatar(ui, rect, &member.display_name, member.author.as_bytes());
                            let color = if status == ovvc_control::PresenceStatus::Offline {
                                theme::FAINT
                            } else {
                                theme::TEXT
                            };
                            let name = if state.is_self(member.author) {
                                format!("{} (you)", member.display_name)
                            } else {
                                member.display_name.clone()
                            };
                            ui.label(RichText::new(name).size(13.0).color(color));
                            let dot = theme::presence_color(status);
                            let (rect, _) =
                                ui.allocate_exact_size(egui::vec2(8.0, 8.0), Sense::hover());
                            ui.painter().circle_filled(rect.center(), 3.5, dot);
                        });
                    }
                });
        });
}

fn avatar(ui: &mut egui::Ui, rect: egui::Rect, name: &str, seed: &[u8]) {
    let color = theme::avatar_color(seed);
    ui.painter().rect_filled(rect, CornerRadius::same(8), color);
    let initial = name
        .chars()
        .find(|c| !c.is_whitespace())
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_else(|| "?".to_string());
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        initial,
        FontId::proportional(rect.height() * 0.55),
        Color32::WHITE,
    );
}

// --- chat ------------------------------------------------------------------

fn draw_central(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(theme::CHAT)
                .inner_margin(egui::Margin::symmetric(16, 8)),
        )
        .show(ui, |ui| {
            if state.selected_channel.is_none() {
                onboarding(ui, state, actions);
                return;
            }
            draw_channel_header(ui, state);
            ui.separator();

            if !state.search_query.trim().is_empty() && !state.search_hits.is_empty() {
                draw_search_results(ui, state, actions);
                return;
            }

            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if state.messages.is_empty() {
                        ui.add_space(24.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("No messages yet")
                                    .size(16.0)
                                    .color(theme::MUTED),
                            );
                            ui.label(
                                RichText::new("Say something to start the channel.")
                                    .color(theme::FAINT),
                            );
                        });
                    }
                    for message in &state.messages {
                        message_row(ui, state, message, actions);
                    }
                });
        });
}

fn onboarding(ui: &mut egui::Ui, state: &AppState, actions: &mut Vec<Action>) {
    ui.add_space(48.0);
    ui.vertical_centered(|ui| {
        if !state.connected {
            ui.label(
                RichText::new("Waiting for ovvc-daemon")
                    .size(22.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "The GUI is a thin client. Start `ovvc-daemon` and it will connect automatically.",
                )
                .color(theme::MUTED),
            );
            if let Some(error) = &state.daemon_error {
                ui.add_space(6.0);
                ui.label(RichText::new(error).color(theme::RED).size(12.0));
            }
            ui.add_space(12.0);
            if ui.button(RichText::new("Retry").strong()).clicked() {
                actions.push(Action::Refresh);
            }
        } else if state.guilds.is_empty() {
            ui.label(
                RichText::new("No guilds yet")
                    .size(22.0)
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new("Create one, or join a peer with an invite code.").color(theme::MUTED),
            );
            ui.add_space(12.0);
            if ui
                .add(egui::Button::new(RichText::new("Create a guild").strong()).fill(theme::ACCENT))
                .clicked()
            {
                actions.push(Action::Refresh);
            }
        } else {
            ui.label(
                RichText::new("Pick a guild")
                    .size(22.0)
                    .strong()
                    .color(Color32::WHITE),
            );
        }
    });
}

fn draw_channel_header(ui: &mut egui::Ui, state: &AppState) {
    let channel = state.selected_channel_meta().cloned();
    ui.horizontal(|ui| {
        if let Some(channel) = channel {
            ui.label(
                RichText::new(format!("#  {}", channel.name))
                    .size(16.0)
                    .strong()
                    .color(Color32::WHITE),
            );
        }
        if let Some(control) = &state.control
            && control.roster.len() > 1
        {
            ui.label(
                RichText::new(format!("{} online", control.roster.len()))
                    .size(12.0)
                    .color(theme::MUTED),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !state.unread.is_empty()
                && let Some(channel_id) = state.selected_channel
                && state.unread_for(channel_id) > 0
            {
                ui.label(
                    RichText::new(format!("{} unread", state.unread_for(channel_id)))
                        .size(12.0)
                        .color(theme::YELLOW),
                );
            }
        });
    });
}

fn draw_search_results(ui: &mut egui::Ui, state: &AppState, actions: &mut Vec<Action>) {
    ui.add_space(8.0);
    ui.label(
        RichText::new(format!("{} results", state.search_hits.len()))
            .size(12.0)
            .color(theme::MUTED),
    );
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for hit in &state.search_hits {
                search_hit_row(ui, state, hit, actions);
            }
        });
}

fn search_hit_row(ui: &mut egui::Ui, state: &AppState, hit: &SearchHit, actions: &mut Vec<Action>) {
    let author = hit.event.body.author;
    let name = state.display_name(author);
    let channel = state
        .channels
        .iter()
        .find(|channel| channel.id == hit.channel_id)
        .map(|channel| format!("# {}", channel.name))
        .unwrap_or_else(|| "# channel".to_string());
    let preview = markdown::plain(&hit.body);
    let preview = preview.replace('\n', " ");
    if ui
        .add(
            egui::Button::new(
                RichText::new(format!("{name} in {channel}\n{preview}"))
                    .size(13.0)
                    .color(theme::TEXT),
            )
            .frame(false)
            .fill(Color32::TRANSPARENT)
            .wrap(),
        )
        .clicked()
    {
        actions.push(Action::SelectChannel {
            guild_id: hit.guild_id,
            channel_id: hit.channel_id,
        });
    }
    ui.separator();
}

fn message_row(
    ui: &mut egui::Ui,
    state: &AppState,
    message: &MessageView,
    actions: &mut Vec<Action>,
) {
    let name = state.display_name(message.author);
    let is_self = state.is_self(message.author);
    let color = theme::avatar_color(message.author.as_bytes());
    let response = ui
        .scope(|ui| {
            ui.horizontal_top(|ui| {
                let (rect, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), Sense::hover());
                avatar(ui, rect, &name, message.author.as_bytes());
                ui.add_space(2.0);
                ui.vertical(|ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).strong().color(color));
                        ui.label(
                            RichText::new(format_time(message.timestamp))
                                .size(11.0)
                                .color(theme::FAINT),
                        );
                        if message.edited {
                            ui.label(RichText::new("(edited)").size(11.0).color(theme::FAINT));
                        }
                        if is_self {
                            ui.label(RichText::new("you").size(10.0).color(theme::MUTED));
                        }
                    });
                    if let Some(reply) = &message.reply_to {
                        let preview = reply
                            .body
                            .as_deref()
                            .map(|body| elide(&markdown::plain(body), 90))
                            .unwrap_or_else(|| "deleted message".to_string());
                        ui.label(
                            RichText::new(format!(
                                "replying to {}: {preview}",
                                state.display_name(reply.author)
                            ))
                            .size(11.0)
                            .color(theme::MUTED),
                        );
                    }
                    if message.deleted {
                        ui.label(
                            RichText::new("message deleted")
                                .italics()
                                .color(theme::FAINT),
                        );
                    } else {
                        render_body(ui, &message.body);
                    }
                    if !message.reactions.is_empty() {
                        ui.horizontal_wrapped(|ui| {
                            for reaction in &message.reactions {
                                let mine = state
                                    .identity
                                    .map(|author| reaction.authors.contains(&author))
                                    .unwrap_or(false);
                                let label =
                                    format!("{}  {}", reaction.emoji, reaction.authors.len());
                                let button = egui::Button::new(
                                    RichText::new(label).size(12.0).color(if mine {
                                        Color32::WHITE
                                    } else {
                                        theme::TEXT
                                    }),
                                )
                                .corner_radius(CornerRadius::same(8))
                                .fill(if mine {
                                    theme::ACCENT_DIM
                                } else {
                                    theme::INPUT
                                });
                                if ui.add(button).clicked() {
                                    actions.push(Action::ToggleReaction {
                                        guild_id: guild_of(state, message),
                                        target: message.event_id,
                                        emoji: reaction.emoji.clone(),
                                        mine,
                                    });
                                }
                            }
                        });
                    }
                });
            });
        })
        .response;

    response.context_menu(|ui| {
        if ui.button("Reply").clicked() {
            // The composer owns the reply banner; the click handler in the app
            // receives this through the action list.
            actions.push(Action::Reply {
                event_id: message.event_id,
            });
            ui.close();
        }
        if !message.deleted {
            for emoji in ["\u{1f44d}", "\u{1f602}", "\u{1f389}"] {
                let mine = state
                    .identity
                    .map(|author| message.reacted_by(emoji, author))
                    .unwrap_or(false);
                if ui.button(emoji).clicked() {
                    actions.push(Action::ToggleReaction {
                        guild_id: guild_of(state, message),
                        target: message.event_id,
                        emoji: emoji.to_string(),
                        mine,
                    });
                    ui.close();
                }
            }
            if is_self && ui.button("Edit").clicked() {
                actions.push(Action::BeginEdit {
                    event_id: message.event_id,
                    body: message.body.clone(),
                });
                ui.close();
            }
            if is_self && ui.button("Delete").clicked() {
                actions.push(Action::DeleteMessage {
                    guild_id: guild_of(state, message),
                    target: message.event_id,
                });
                ui.close();
            }
        }
    });
}

/// The guild is implied by the selected channel for ordinary messages; a
/// caller that has a guild id can use it directly.
fn guild_of(state: &AppState, _message: &MessageView) -> GuildId {
    state.selected_guild.unwrap_or(GuildId([0; 32]))
}

fn render_body(ui: &mut egui::Ui, body: &str) {
    let width = ui.available_width().max(80.0);
    for line in markdown::parse(body) {
        let mut job = LayoutJob::default();
        job.wrap.max_width = width;
        for span in line.spans {
            let style = span.style;
            let mut format = TextFormat {
                font_id: if style.code {
                    FontId::new(14.0, FontFamily::Monospace)
                } else {
                    FontId::new(15.0, FontFamily::Proportional)
                },
                color: if style.link {
                    Color32::from_rgb(0x00, 0xa8, 0xfc)
                } else if style.mention {
                    theme::ACCENT
                } else {
                    theme::TEXT
                },
                background: if style.code {
                    theme::CODE_BG
                } else {
                    Color32::TRANSPARENT
                },
                italics: style.italic,
                underline: if style.link {
                    Stroke::new(1.0, Color32::from_rgb(0x00, 0xa8, 0xfc))
                } else {
                    Stroke::NONE
                },
                strikethrough: if style.strike {
                    Stroke::new(1.0, theme::MUTED)
                } else {
                    Stroke::NONE
                },
                ..Default::default()
            };
            if style.bold {
                // egui's default font family has no bold face. Wider tracking
                // plus full brightness is the closest approximation that does
                // not require shipping a second font.
                format.extra_letter_spacing = 0.4;
                format.color = Color32::WHITE;
            }
            job.append(&span.text, 0.0, format);
        }
        if job.text.is_empty() {
            ui.add_space(4.0);
        } else {
            ui.add(egui::Label::new(job).wrap());
        }
    }
}

// --- composer --------------------------------------------------------------

fn draw_composer(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    egui::Panel::bottom("composer")
        .frame(
            egui::Frame::new()
                .fill(theme::CHAT)
                .inner_margin(egui::Margin::symmetric(16, 10)),
        )
        .show(ui, |ui| {
            let now = now_ms();
            let typing = state
                .selected_channel
                .map(|channel| state.typing_in(channel, now))
                .unwrap_or_default();
            if !typing.is_empty() {
                let names: Vec<String> = typing
                    .iter()
                    .map(|author| state.display_name(*author))
                    .collect();
                let text = match names.len() {
                    1 => format!("{} is typing...", names[0]),
                    2 => format!("{} and {} are typing...", names[0], names[1]),
                    _ => format!("{} others are typing...", names.len()),
                };
                ui.label(RichText::new(text).size(11.0).color(theme::MUTED));
            }

            if let Some((_, author, body)) = state.reply_to.clone() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "Replying to {}: {}",
                            state.display_name(author),
                            elide(&markdown::plain(&body), 70)
                        ))
                        .size(11.0)
                        .color(theme::MUTED),
                    );
                    if ui.small_button("Cancel").clicked() {
                        state.reply_to = None;
                    }
                });
            }
            if let Some((_, body)) = state.editing.clone() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Editing: {}", elide(&body, 70)))
                            .size(11.0)
                            .color(theme::YELLOW),
                    );
                    if ui.small_button("Cancel").clicked() {
                        state.editing = None;
                        state.composer.clear();
                    }
                });
            }

            ui.horizontal(|ui| {
                let width = (ui.available_width() - 90.0).max(120.0);
                let response = ui.add_sized(
                    [width, 52.0],
                    egui::TextEdit::multiline(&mut state.composer)
                        .hint_text("Message the channel")
                        .desired_rows(2)
                        .desired_width(width),
                );
                let has_focus = response.has_focus();
                let send = ui.input(|input| {
                    has_focus && input.key_pressed(egui::Key::Enter) && !input.modifiers.shift
                });
                let clicked = ui
                    .add(egui::Button::new(RichText::new("Send").strong()).fill(theme::ACCENT))
                    .clicked();
                if send || clicked {
                    submit_composer(state, actions);
                }
            });
            ui.label(
                RichText::new("Enter sends, Shift+Enter makes a new line")
                    .size(10.0)
                    .color(theme::FAINT),
            );
        });
}

fn submit_composer(state: &mut AppState, actions: &mut Vec<Action>) {
    let body = state.composer.trim().to_string();
    if body.is_empty() {
        return;
    }
    let Some(guild_id) = state.selected_guild else {
        return;
    };
    let Some(channel_id) = state.selected_channel else {
        return;
    };
    let mentions = state.mentions_in(&body);
    if let Some((target, _)) = state.editing.clone() {
        actions.push(Action::EditMessage {
            guild_id,
            target,
            body,
        });
        state.editing = None;
    } else {
        let reply_to = state.reply_to.as_ref().map(|(event_id, _, _)| *event_id);
        actions.push(Action::SendMessage {
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
        });
        state.reply_to = None;
    }
    state.composer.clear();
}

// --- dialogs ---------------------------------------------------------------

fn draw_dialogs(ctx: &egui::Context, state: &mut AppState, actions: &mut Vec<Action>) {
    if state.dialog == Dialog::None {
        return;
    }
    let title = match state.dialog {
        Dialog::CreateGuild => "Create a guild",
        Dialog::CreateChannel => "Create a channel",
        Dialog::Join => "Join a guild",
        Dialog::Invite => "Invite people",
        Dialog::Settings => "Settings",
        Dialog::None => return,
    };
    let mut open = true;
    egui::Window::new(title)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_width(420.0)
        .show(ctx, |ui| {
            match state.dialog {
                Dialog::CreateGuild => {
                    ui.label("Guild name");
                    let response = ui.text_edit_singleline(&mut state.dialog_input);
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Create").strong())
                                .fill(theme::ACCENT),
                        )
                        .clicked()
                        || (response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                    {
                        let name = state.dialog_input.trim().to_string();
                        if !name.is_empty() {
                            actions.push(Action::CreateGuild { name });
                        }
                    }
                }
                Dialog::CreateChannel => {
                    ui.label("Channel name");
                    let response = ui.text_edit_singleline(&mut state.dialog_input);
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Create").strong())
                                .fill(theme::ACCENT),
                        )
                        .clicked()
                        || (response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                    {
                        let name = state.dialog_input.trim().to_string();
                        if !name.is_empty()
                            && let Some(guild_id) = state.selected_guild
                        {
                            actions.push(Action::CreateChannel { guild_id, name });
                        }
                    }
                }
                Dialog::Join => {
                    ui.label("Paste an invite code");
                    ui.add(
                        egui::TextEdit::multiline(&mut state.join_code)
                            .desired_rows(3)
                            .desired_width(f32::INFINITY),
                    );
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Join").strong())
                                .fill(theme::ACCENT),
                        )
                        .clicked()
                    {
                        let code = state.join_code.trim().to_string();
                        if !code.is_empty() {
                            actions.push(Action::JoinGuild { code });
                        }
                    }
                }
                Dialog::Invite => {
                    if state.invite_code.is_empty() {
                        ui.label(
                            RichText::new(
                                "An invite contains your current peer addresses. Create one, then send it out of band.",
                            )
                            .size(12.0)
                            .color(theme::MUTED),
                        );
                        if ui
                            .add(
                                egui::Button::new(RichText::new("Create invite").strong())
                                    .fill(theme::ACCENT),
                            )
                            .clicked()
                            && let Some(guild_id) = state.selected_guild
                        {
                            actions.push(Action::CreateInvite { guild_id });
                        }
                    } else {
                        ui.add(
                            egui::TextEdit::multiline(&mut state.invite_code)
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        );
                        ui.horizontal(|ui| {
                            if ui.button("Copy").clicked() {
                                ui.ctx().copy_text(state.invite_code.clone());
                            }
                            if ui.button("Create another").clicked()
                                && let Some(guild_id) = state.selected_guild
                            {
                                actions.push(Action::CreateInvite { guild_id });
                            }
                        });
                    }
                }
                Dialog::Settings => {
                    ui.label(
                        RichText::new(format!(
                            "Daemon {}",
                            state.daemon_version.as_deref().unwrap_or("unknown")
                        ))
                        .size(12.0)
                        .color(theme::MUTED),
                    );
                    if let Some(identity) = state.identity {
                        ui.label(
                            RichText::new(format!("Identity {identity}"))
                                .size(11.0)
                                .color(theme::FAINT),
                        );
                    }
                    if let Some(status) = &state.status {
                        ui.label(
                            RichText::new(format!(
                                "Data {}",
                                status.data_dir
                            ))
                            .size(11.0)
                            .color(theme::FAINT),
                        );
                    }
                    ui.separator();
                    ui.label("Display name");
                    ui.text_edit_singleline(&mut state.dialog_input);
                    if ui
                        .add(
                            egui::Button::new(RichText::new("Save name").strong())
                                .fill(theme::ACCENT),
                        )
                        .clicked()
                        && let Some(guild_id) = state.selected_guild
                    {
                        let name = state.dialog_input.trim().to_string();
                        if !name.is_empty() {
                            actions.push(Action::SetDisplayName {
                                guild_id,
                                display_name: name,
                            });
                        }
                    }
                    ui.separator();
                    if ui.button("Refresh connection").clicked() {
                        actions.push(Action::Refresh);
                    }
                    if ui.button("Shut down daemon").clicked() {
                        actions.push(Action::ShutdownDaemon);
                    }
                }
                Dialog::None => {}
            }
        });
    if !open {
        state.dialog = Dialog::None;
    }
}

// --- helpers ---------------------------------------------------------------

fn elide(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max).collect();
    out.push_str("...");
    out
}

fn format_time(timestamp: u64) -> String {
    match time::OffsetDateTime::from_unix_timestamp(timestamp as i64) {
        Ok(time) => {
            let clock = time.time();
            format!("{:02}:{:02}", clock.hour(), clock.minute())
        }
        Err(_) => "--:--".to_string(),
    }
}

/// Present so tests can build a minimal state and a caller can see the full
/// palette in one place.
pub fn author_color(author: AuthorId) -> Color32 {
    theme::avatar_color(author.as_bytes())
}
