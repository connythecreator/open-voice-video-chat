//! egui rendering. Every interaction is expressed as an [`Action`]; this module
//! never talks to the daemon itself, which is what lets the headless tests run
//! the whole layout without a runtime.
//!
//! The layout follows a terminal rather than a chat app: numbered guild tabs,
//! a monospace transcript with `<author>` prefixes, an input line with a `>`
//! prompt, and a status bar along the bottom. All colours come from the
//! [`theme::Palette`] installed for the context.

use egui::text::LayoutJob;
use egui::{Align, Align2, Color32, FontFamily, FontId, RichText, Sense, Stroke, TextFormat};
use ovvc_control::{PresenceStatus, VoiceMemberState, now_ms};
use ovvc_core::{
    AuthorId, ChannelId, ChannelKind, ChannelView, DirectConversation, ErrorClass, GuildId,
    GuildMeta, MAX_PROFILE_ABOUT_BYTES, MAX_PROFILE_LINK_BYTES, MAX_PROFILE_LINKS,
};
use ovvc_ipc::{PolicyView, SearchHit, VoiceAudioStats};

use crate::markdown;
use crate::state::{Action, AppState, Dialog, MessageView, SettingsTab, WizardStep, short_id};
use crate::theme;

pub fn draw(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    let t = theme::palette(ui.ctx());
    draw_top_bar(ui, state, actions, &t);
    draw_alerts(ui, state, &t);
    draw_guild_tabs(ui, state, actions, &t);
    draw_status_bar(ui, state, &t);
    if state.selected_channel.is_some() {
        draw_composer(ui, state, actions, &t);
    }
    if state.selected_guild.is_some() {
        draw_channel_sidebar(ui, state, actions, &t);
    }
    if state.show_members && state.selected_guild.is_some() {
        draw_member_panel(ui, state, actions, &t);
    }
    draw_central(ui, state, actions, &t);
    let ctx = ui.ctx().clone();
    draw_dialogs(&ctx, state, actions, &t);
}

// --- chrome ----------------------------------------------------------------

fn draw_top_bar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    egui::Panel::top("top")
        .exact_size(34.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 5)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.label(RichText::new("ovvc").size(15.0).strong().color(t.accent));
                // The separator belongs to the daemon state, so a healthy
                // connection does not leave a dangling `//` in the bar.
                if !state.connected {
                    ui.label(RichText::new("//").size(11.0).color(t.faint));
                    connection_indicator(ui, state, t);
                }
                ui.add_space(6.0);

                // The two buttons on the right need about 170 points including
                // their spacing; reserving only 190 left `[config]` clipped at
                // the window edge, so the search field stops short of them.
                let search_width = (ui.available_width() - 235.0).clamp(90.0, 420.0);
                ui.label(RichText::new("find:").size(12.0).color(t.muted));
                let response = ui.add_sized(
                    [search_width, 22.0],
                    egui::TextEdit::singleline(&mut state.search_query)
                        .frame(field_frame(t))
                        .hint_text("..."),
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

                let mut members = egui::Button::new("[members]");
                if state.show_members {
                    members = members.fill(t.accent_dim);
                }
                if ui.add(members).clicked() {
                    state.show_members = !state.show_members;
                }
                if ui.button("[config]").clicked() {
                    state.dialog_input = state
                        .identity
                        .map(|author| state.display_name(author))
                        .unwrap_or_default();
                    state.dialog = Dialog::Settings;
                    // Another window or the TUI may have changed a setting
                    // since this one attached, so the panel opens on the
                    // daemon's copy instead of a stale snapshot.
                    actions.push(Action::RefreshNotificationSettings);
                }
            });
        });
}

/// A one-line strip for the last failure or the last piece of information.
///
/// `state.error` and `state.notice` are the only record the GUI keeps of a
/// refused request, a failed join or a connect error, so without this strip
/// every one of them happened silently. Errors stay until dismissed; notices
/// expire on their own in `App::expire_notice`.
/// The label and colour for one class. A bug is the only red alert; an
/// operational condition is a yellow warning rather than a failure banner.
fn alert_style(class: Option<ErrorClass>, t: &theme::Palette) -> (String, Color32) {
    match class {
        Some(ErrorClass::Bug) => ("! bug".to_string(), t.red),
        Some(ErrorClass::Operational) => ("! warning".to_string(), t.yellow),
        Some(ErrorClass::Security) => ("! security".to_string(), t.magenta),
        Some(ErrorClass::Policy) => ("! policy".to_string(), t.cyan),
        Some(ErrorClass::User) => ("! error".to_string(), t.bright),
        None => ("! error".to_string(), t.red),
    }
}

/// The message shown in the strip. A bug names the daemon log because that is
/// what a report needs; the other classes stay short.
fn alert_message(message: &str, class: Option<ErrorClass>, log: Option<&str>) -> String {
    match (class, log) {
        (Some(ErrorClass::Bug), Some(path)) => format!("{message} (log: {path})"),
        _ => message.to_string(),
    }
}

fn draw_alerts(ui: &mut egui::Ui, state: &mut AppState, t: &theme::Palette) {
    let alert = match (&state.error, &state.notice) {
        (Some(text), _) => {
            let (kind, colour) = alert_style(state.error_class, t);
            Some((
                kind,
                colour,
                alert_message(text, state.error_class, state.error_log.as_deref()),
            ))
        }
        (None, Some(text)) => Some(("notice".to_string(), t.accent, text.clone())),
        (None, None) => None,
    };
    let Some((kind, colour, text)) = alert else {
        return;
    };
    egui::Panel::top("alerts")
        .frame(
            egui::Frame::new()
                .fill(t.bg)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 3)),
        )
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(kind)
                        .size(11.0)
                        .strong()
                        .color(colour),
                );
                ui.label(RichText::new(text).size(11.0).color(t.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("[ dismiss ]").clicked() {
                        if state.error.is_some() {
                            state.error = None;
                        } else {
                            state.notice = None;
                        }
                    }
                });
            });
        });
}

fn connection_indicator(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    // A healthy connection needs no chrome. Only an unavailable daemon says
    // anything, and a daemon that is being retried shows the animated grid
    // beside the label.
    if state.connected {
        return;
    }
    if state.reconnect_attempts > 0 {
        crate::loading::spinner(ui);
    }
    let (label, color) = if state.reconnect_attempts > 0 {
        ("daemon:reconnecting", t.yellow)
    } else if state.daemon_error.is_some() {
        ("daemon:error", t.red)
    } else {
        ("daemon:offline", t.red)
    };
    let response = ui.label(RichText::new(label).size(12.0).color(color));
    if let Some(error) = &state.daemon_error {
        let text = if state.reconnect_attempts > 0 {
            format!("{error} (reconnect attempts: {})", state.reconnect_attempts)
        } else {
            error.clone()
        };
        response.on_hover_text(text);
    }
}

fn draw_guild_tabs(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    egui::Panel::top("guilds")
        .frame(
            egui::Frame::new()
                .fill(t.bg)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 4)),
        )
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                // Direct conversations are guilds in the store but belong in
                // the sidebar's DM section, not among the communes.
                for (index, guild) in state
                    .guilds
                    .iter()
                    .filter(|guild| !state.is_direct_guild(guild.id))
                    .enumerate()
                {
                    let unread = guild_unread(state, guild.id);
                    if guild_tab(
                        ui,
                        index,
                        guild,
                        state.selected_guild == Some(guild.id),
                        unread,
                        t,
                    )
                    .clicked()
                    {
                        actions.push(Action::SelectGuild(guild.id));
                    }
                }
                if ui.button("[+]").on_hover_text("Create a commune").clicked() {
                    state.dialog_input.clear();
                    state.dialog = Dialog::CreateGuild;
                }
                if ui
                    .button("[join]")
                    .on_hover_text("Join a commune with an invite")
                    .clicked()
                {
                    state.dialog_input.clear();
                    state.dialog = Dialog::Join;
                }
            });
        });
}

fn guild_tab(
    ui: &mut egui::Ui,
    index: usize,
    guild: &GuildMeta,
    selected: bool,
    unread: usize,
    t: &theme::Palette,
) -> egui::Response {
    let mut label = format!("[{}] {}", index + 1, guild.name);
    if unread > 0 {
        label.push_str(&format!(" ({unread})"));
    }
    let color = if selected || unread > 0 {
        t.bright
    } else {
        t.text
    };
    let mut button = egui::Button::new(RichText::new(label).size(13.0).color(color));
    if selected {
        button = button.fill(t.accent_dim);
    }
    ui.add(button)
}

fn guild_unread(state: &AppState, guild_id: GuildId) -> usize {
    if state.selected_guild != Some(guild_id) {
        return 0;
    }
    state
        .channels
        .iter()
        .map(|channel| state.unread_for(channel.id))
        .sum()
}

fn draw_status_bar(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    egui::Panel::bottom("status")
        .exact_size(22.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 2)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                let online = state.connected
                    && state
                        .selected_guild
                        .is_some_and(|guild| state.is_online(guild));
                let peers = state.online_peers();
                ui.label(
                    RichText::new(if online { "net:online" } else { "net:offline" })
                        .size(11.0)
                        .color(if online { t.green } else { t.red }),
                );
                // `connect_requested` stays set until a listen address arrives,
                // so this is the guild-startup busy state rather than an
                // offline one.
                if state.connect_requested.is_some() {
                    crate::loading::spinner(ui);
                }
                if online {
                    separator(ui, t);
                    ui.label(
                        RichText::new(match peers {
                            0 => "waiting for peers".to_string(),
                            1 => "1 peer".to_string(),
                            other => format!("{other} peers"),
                        })
                        .size(11.0)
                        .color(t.muted),
                    );
                }
                separator(ui, t);
                if let Some(dm) = state.selected_dm() {
                    ui.label(
                        RichText::new(format!("dm:{}", state.dm_name(dm)))
                            .size(11.0)
                            .color(t.muted),
                    );
                } else if let Some(guild) = state.selected_guild_meta() {
                    ui.label(
                        RichText::new(format!("commune:{}", guild.name))
                            .size(11.0)
                            .color(t.muted),
                    );
                } else {
                    ui.label(RichText::new("commune:-").size(11.0).color(t.faint));
                }
                separator(ui, t);
                if let Some(channel) = state.selected_channel_meta() {
                    ui.label(
                        RichText::new(format!("{}{}", channel.kind.glyph(), channel.name))
                            .size(11.0)
                            .color(t.muted),
                    );
                } else {
                    ui.label(RichText::new("channel:-").size(11.0).color(t.faint));
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    let identity = state
                        .identity
                        .map(|author| state.display_name(author))
                        .unwrap_or_else(|| "anonymous".to_string());
                    ui.label(
                        RichText::new(format!("@{identity}"))
                            .size(11.0)
                            .color(t.faint),
                    );
                    if let Some(version) = &state.daemon_version {
                        separator(ui, t);
                        ui.label(
                            RichText::new(format!("daemon {version}"))
                                .size(11.0)
                                .color(t.faint),
                        );
                    }
                });
            });
        });
}

fn separator(ui: &mut egui::Ui, t: &theme::Palette) {
    ui.label(RichText::new("|").size(11.0).color(t.border));
}

// --- channel sidebar -------------------------------------------------------

fn draw_channel_sidebar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    egui::Panel::left("channels")
        .exact_size(216.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(8, 6)),
        )
        .show(ui, |ui| {
            let guild_name = state
                .selected_guild_meta()
                .map(|guild| guild.name.clone())
                .unwrap_or_else(|| "commune".to_string());
            let heading = match state.selected_dm() {
                Some(conversation) => format!("-- dm @{} --", state.dm_name(conversation)),
                None => format!("-- {} --", guild_name.to_lowercase()),
            };
            ui.label(RichText::new(heading).size(t.small).color(t.muted));
            let direct = state.selected_dm().is_some();
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                // A two-person conversation has nothing to invite a third
                // member into, so that button only belongs to communes.
                if !direct && ui.button("[invite]").clicked() {
                    state.invite_code.clear();
                    state.dialog_input.clear();
                    state.dialog = Dialog::Invite;
                }
                if ui.button("[join]").clicked() {
                    state.dialog_input.clear();
                    state.dialog = Dialog::Join;
                }
            });
            ui.add_space(2.0);

            let channels = state.channels.clone();
            let categories = state.categories.clone();
            let conversations = state.direct_messages.clone();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height((ui.available_height() - 96.0).max(80.0))
                .show(ui, |ui| {
                    if !conversations.is_empty() {
                        section_header(ui, "direct messages", t);
                        for conversation in &conversations {
                            if dm_row(ui, state, conversation, t).clicked() {
                                actions.push(Action::SelectGuild(conversation.guild.id));
                            }
                        }
                        ui.add_space(4.0);
                    }
                    if channels.is_empty() {
                        ui.label(RichText::new("-- no channels --").size(12.0).color(t.faint));
                    }
                    for channel in channels.iter().filter(|channel| channel.parent.is_none()) {
                        if channel_row(ui, state, channel, t).clicked() {
                            actions.push(Action::SelectChannel {
                                guild_id: channel.guild_id,
                                channel_id: channel.id,
                            });
                        }
                    }
                    for category in &categories {
                        ui.add_space(4.0);
                        section_header(ui, &category.name, t);
                        let mut any = false;
                        for channel in channels
                            .iter()
                            .filter(|channel| channel.parent == Some(category.id))
                        {
                            any = true;
                            if channel_row(ui, state, channel, t).clicked() {
                                actions.push(Action::SelectChannel {
                                    guild_id: channel.guild_id,
                                    channel_id: channel.id,
                                });
                            }
                        }
                        if !any {
                            ui.label(RichText::new("-- empty --").size(11.0).color(t.faint));
                        }
                    }
                    if state.selected_guild.is_some() && !direct {
                        ui.add_space(4.0);
                        // Wrapped, because the two buttons do not fit on one
                        // line in a narrow sidebar and a clipped `[+ category]`
                        // hides a control that works.
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if ui.button("[+ channel]").clicked() {
                                state.dialog_input.clear();
                                state.channel_kind = ChannelKind::Text;
                                state.channel_parent = None;
                                state.dialog = Dialog::CreateChannel;
                            }
                            if ui.button("[+ category]").clicked() {
                                state.dialog_input.clear();
                                state.dialog = Dialog::CreateCategory;
                            }
                        });
                    }
                });

            ui.with_layout(egui::Layout::bottom_up(Align::LEFT), |ui| {
                let identity = state.identity;
                let name = identity
                    .map(|author| state.display_name(author))
                    .unwrap_or_else(|| "offline".to_string());
                presence_menu(ui, state, actions, t);
                ui.label(RichText::new(format!("@{name}")).size(12.0).color(t.bright));
            });
        });
}

fn channel_row(
    ui: &mut egui::Ui,
    state: &mut AppState,
    channel: &ChannelView,
    t: &theme::Palette,
) -> egui::Response {
    let selected = state.selected_channel == Some(channel.id);
    let unread = state.unread_for(channel.id);
    let muted = state.is_muted_channel(channel.id);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), Sense::click());
    let fill = if selected {
        t.select_bg
    } else if response.hovered() {
        t.hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::ZERO, fill);
    let color = if selected {
        t.select_fg
    } else if unread > 0 {
        t.bright
    } else if muted {
        t.faint
    } else {
        t.muted
    };
    let painter = ui.painter().with_clip_rect(rect);
    let suffix = if muted { " [m]" } else { "" };
    painter.text(
        rect.left_center() + egui::vec2(6.0, 0.0),
        Align2::LEFT_CENTER,
        format!("{} {}{suffix}", channel.kind.glyph(), channel.name),
        FontId::monospace(13.0),
        color,
    );
    if unread > 0 {
        painter.text(
            rect.right_center() - egui::vec2(6.0, 0.0),
            Align2::RIGHT_CENTER,
            format!("[{unread}]"),
            FontId::monospace(11.0),
            if selected { t.select_fg } else { t.yellow },
        );
    }
    response.context_menu(|ui| {
        if ui.button("[channel settings]").clicked() {
            state.begin_channel_settings(channel.id);
            ui.close();
        }
    });
    response.on_hover_text(format!(
        "{} {} ({})",
        channel.kind.glyph(),
        channel.name,
        channel.kind.label()
    ))
}

/// One direct conversation in the sidebar, marked as a DM and separate from
/// the channel rows and commune tabs.
fn dm_row(
    ui: &mut egui::Ui,
    state: &AppState,
    conversation: &DirectConversation,
    t: &theme::Palette,
) -> egui::Response {
    let guild_id = conversation.guild.id;
    let selected = state.selected_guild == Some(guild_id);
    let unread = state.dm_unread_for(guild_id);
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), 22.0), Sense::click());
    let fill = if selected {
        t.select_bg
    } else if response.hovered() {
        t.hover
    } else {
        Color32::TRANSPARENT
    };
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::ZERO, fill);
    let color = if selected {
        t.select_fg
    } else if unread > 0 {
        t.bright
    } else {
        t.muted
    };
    let painter = ui.painter().with_clip_rect(rect);
    let name = state.dm_name(conversation);
    // Presence is only known for the guild being shown, so an unselected DM
    // gets a neutral dash instead of claiming the peer is offline.
    let marker = state
        .presence
        .get(&conversation.peer.author)
        .map(|status| theme::presence_glyph(*status))
        .unwrap_or("-");
    painter.text(
        rect.left_center() + egui::vec2(6.0, 0.0),
        Align2::LEFT_CENTER,
        format!("{marker} dm @{name}"),
        FontId::monospace(13.0),
        color,
    );
    if unread > 0 {
        painter.text(
            rect.right_center() - egui::vec2(6.0, 0.0),
            Align2::RIGHT_CENTER,
            format!("[{unread}]"),
            FontId::monospace(11.0),
            if selected { t.select_fg } else { t.yellow },
        );
    }
    response.on_hover_text(format!("direct message with {name}"))
}

fn presence_menu(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let current = state.own_presence;
    let glyph = theme::presence_glyph(current);
    let label = format!("{glyph} {}", presence_label(current));
    ui.menu_button(
        RichText::new(label)
            .size(11.0)
            .color(t.presence_color(current)),
        |ui| {
            for status in [
                PresenceStatus::Online,
                PresenceStatus::Away,
                PresenceStatus::DoNotDisturb,
                PresenceStatus::Offline,
            ] {
                let marker = if status == current { "*" } else { " " };
                if ui
                    .button(format!("{marker} {glyph} {}", presence_label(status)))
                    .clicked()
                {
                    state.own_presence = status;
                    if let Some(guild_id) = state.selected_guild {
                        actions.push(Action::SetPresence { guild_id, status });
                    }
                    ui.close();
                }
            }
        },
    );
}

fn presence_label(status: PresenceStatus) -> &'static str {
    match status {
        PresenceStatus::Online => "online",
        PresenceStatus::Away => "away",
        PresenceStatus::DoNotDisturb => "dnd",
        PresenceStatus::Offline => "offline",
    }
}

// --- member panel ----------------------------------------------------------

fn draw_member_panel(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let direct = state.selected_dm().is_some();
    egui::Panel::right("members")
        .exact_size(186.0)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(8, 6)),
        )
        .show(ui, |ui| {
            if direct {
                // A DM guild has exactly the two participants; calling that a
                // commune roster with an online count would misread it.
                section_header(ui, "direct message", t);
            } else {
                section_header(ui, &format!("members {}", state.members.len()), t);
            }
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if state.members.is_empty() {
                        ui.label(RichText::new("-- no members --").size(11.0).color(t.faint));
                    }
                    let members = state.members.clone();
                    let guild_id = state.selected_guild;
                    for member in &members {
                        let status = state.presence_for(member.author);
                        let color = if status == ovvc_control::PresenceStatus::Offline {
                            t.faint
                        } else {
                            t.text
                        };
                        let name = if state.is_self(member.author) {
                            format!("{} (you)", member.display_name)
                        } else {
                            member.display_name.clone()
                        };
                        let response = ui
                            .horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.label(
                                    RichText::new(theme::presence_glyph(status))
                                        .size(12.0)
                                        .color(t.presence_color(status)),
                                );
                                ui.add(
                                    egui::Button::new(RichText::new(name).size(12.0).color(color))
                                        .frame(false),
                                )
                                .on_hover_text("open profile")
                            })
                            .inner;
                        if response.clicked()
                            && let Some(guild_id) = guild_id
                        {
                            actions.push(Action::OpenProfile {
                                guild_id,
                                author: member.author,
                            });
                        }
                    }
                });
        });
}

/// Draw a section label and a hairline rule that fills the rest of the row.
fn section_header(ui: &mut egui::Ui, title: &str, t: &theme::Palette) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.label(
            RichText::new(title.to_lowercase())
                .size(11.0)
                .color(t.muted),
        );
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
        if rect.width() > 2.0 {
            ui.painter()
                .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, t.border));
        }
    });
}

// --- chat ------------------------------------------------------------------

fn draw_central(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(t.chat)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(12, 6)),
        )
        .show(ui, |ui| {
            if state.selected_channel.is_none() {
                onboarding(ui, state, actions, t);
                return;
            }
            draw_channel_header(ui, state, t);
            section_header(ui, "", t);
            let selected = state
                .selected_channel_meta()
                .map(|channel| (channel.id, channel.name.clone(), channel.kind));
            if let Some((channel_id, channel_name, kind)) = selected {
                match kind {
                    ChannelKind::Voice => {
                        draw_voice_panel(ui, state, channel_id, &channel_name, actions, t);
                        return;
                    }
                    ChannelKind::Forum => {
                        ui.label(
                            RichText::new(
                                "-- forum channel: no thread UI yet --",
                            )
                            .size(11.0)
                            .color(t.yellow),
                        );
                    }
                    _ => {}
                }
            }

            let query = state.search_query.trim().to_string();
            if !query.is_empty() && state.searched_query.as_deref() == Some(query.as_str()) {
                if !state.search_hits.is_empty() {
                    draw_search_results(ui, state, actions, t);
                } else if state.searching {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("-- searching --")
                                .size(t.small)
                                .color(t.muted),
                        );
                    });
                } else {
                    ui.vertical_centered(|ui| {
                        ui.label(
                            RichText::new("-- no matches --")
                                .size(t.body)
                                .color(t.muted),
                        );
                        ui.label(
                            RichText::new("change the find text, or clear it to read the channel")
                                .size(t.small)
                                .color(t.faint),
                        );
                    });
                }
                return;
            }

            let mut anchor_rect = None;
            let mut jump_rect = None;
            let jump = state.jump_to;
            egui::ScrollArea::vertical()
                .id_salt("transcript")
                .stick_to_bottom(true)
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if state.history_loading {
                        ui.vertical_centered(|ui| {
                            ui.horizontal(|ui| {
                                crate::loading::spinner(ui);
                                ui.label(
                                    RichText::new("-- loading older messages --")
                                        .size(t.small)
                                        .color(t.muted),
                                );
                            });
                        });
                    } else if state.history_more {
                        ui.vertical_centered(|ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("[ load older ]")
                                            .size(t.small)
                                            .color(t.muted),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                                && let (Some(guild_id), Some(channel_id)) =
                                    (state.selected_guild, state.selected_channel)
                            {
                                actions.push(Action::LoadOlder {
                                    guild_id,
                                    channel_id,
                                });
                            }
                        });
                    }
                    if state.messages.is_empty() {
                        ui.add_space(24.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("-- no messages --")
                                    .size(t.body)
                                    .color(t.muted),
                            );
                            ui.label(
                                RichText::new("say something to start the channel")
                                    .size(t.small)
                                    .color(t.faint),
                            );
                        });
                    }
                    let anchor = state.anchor_to;
                    let divider_before = state
                        .unread_marker
                        .map(|count| state.messages.len().saturating_sub(count));
                    let mut previous_day = None;
                    for (index, message) in state.messages.iter().enumerate() {
                        let day = format_date(message.timestamp);
                        if previous_day.as_deref() != Some(day.as_str()) {
                            day_rule(ui, &day, t);
                            previous_day = Some(day);
                        }
                        if divider_before == Some(index) {
                            new_messages_rule(ui, t);
                        }
                        let response = message_row(ui, state, message, actions, t);
                        if anchor == Some(message.event_id) {
                            anchor_rect = Some(response.rect);
                        }
                        if jump == Some(message.event_id) {
                            jump_rect = Some(response.rect);
                        }
                    }
                    if let Some(index) = divider_before
                        && index >= state.messages.len()
                    {
                        new_messages_rule(ui, t);
                    }
                    if let Some(rect) = anchor_rect {
                        // Keep the reader on the message they were looking at
                        // when an older page pushed everything down.
                        ui.scroll_to_rect(rect, Some(Align::TOP));
                    }
                    if let Some(rect) = jump_rect {
                        // A search hit opens its channel and lands on the
                        // message, instead of leaving the reader at the bottom
                        // of a transcript that may be hundreds of messages on.
                        ui.scroll_to_rect(rect, Some(Align::Center));
                    }
                });
            if anchor_rect.is_some() {
                state.anchor_to = None;
            }
            if jump_rect.is_some() {
                state.jump_to = None;
            } else if jump.is_some()
                && !state.history_loading
                && state.loaded_channel == state.selected_channel
            {
                // The hit is older than the page the window keeps in memory.
                // Say so once rather than pinning the next frames to a message
                // that is not there.
                state.jump_to = None;
                state.notice = Some(
                    "that message is older than the loaded history; scroll up to load it"
                        .to_string(),
                );
            }
        });
}

fn onboarding(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    ui.add_space(40.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new("ovvc").size(26.0).strong().color(t.accent));
        ui.label(
            RichText::new("a terminal for peers")
                .size(12.0)
                .color(t.faint),
        );
        ui.add_space(16.0);
        if !state.connected {
            ui.label(
                RichText::new("waiting for daemon...")
                    .size(14.0)
                    .color(t.bright),
            );
            ui.add_space(4.0);
            ui.label(RichText::new("$ ovvc-daemon").size(12.0).color(t.muted));
            if let Some(error) = &state.daemon_error {
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(error).color(t.red).size(11.0)).wrap());
            }
            ui.add_space(10.0);
            if ui.button("[ retry ]").clicked() {
                actions.push(Action::Refresh);
            }
        } else if state.guilds.is_empty() {
            ui.label(RichText::new("no communes").size(14.0).color(t.bright));
            ui.add_space(4.0);
            ui.label(
                RichText::new("create one, or join a peer with an invite code")
                    .size(12.0)
                    .color(t.muted),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if ui.button("[ create commune ]").clicked() {
                    state.dialog_input.clear();
                    state.dialog = Dialog::CreateGuild;
                }
                if ui.button("[ join ]").clicked() {
                    state.dialog_input.clear();
                    state.dialog = Dialog::Join;
                }
            });
        } else if state.selected_dm().is_some() {
            ui.label(
                RichText::new("direct message has no channel yet")
                    .size(14.0)
                    .color(t.yellow),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "the daemon may still be creating it; retry, or pick another commune",
                )
                .size(12.0)
                .color(t.muted),
            );
            ui.add_space(10.0);
            if ui.button("[ retry ]").clicked() {
                actions.push(Action::Refresh);
            }
        } else {
            ui.label(RichText::new("pick a commune").size(14.0).color(t.bright));
        }
    });
}

/// Calls at or below this size are fully connected under the automatic scope.
/// Above it the control plane may report a star, while the media path still
/// opens a connection to every peer until hub forwarding lands. The panel
/// shows the signalled topology and says the media path is mesh with
/// forwarding pending. Mirrors `ovvc_media::MESH_LIMIT` so the panel does not
/// grow a media dependency to render one number.
const VOICE_CAPACITY: usize = 6;

/// The voice-channel panel: join/leave, the three local flags, the roster and
/// the daemon's audio counters. It replaces the transcript, because a voice
/// channel has no message history of its own.
fn draw_voice_panel(
    ui: &mut egui::Ui,
    state: &mut AppState,
    channel_id: ChannelId,
    channel_name: &str,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let joined_here = state.voice_joined_here();
    let guild_id = state.selected_guild;
    let snapshot = state.voice.snapshots.get(&channel_id).cloned();
    let audio = state.voice.audio.clone();
    let muted = state.voice.muted;
    let deafened = state.voice.deafened;
    let push_to_talk = state.voice.push_to_talk;
    let can_join = guild_id.is_some();

    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        if joined_here {
            if primary_button(ui, "[ leave call ]", t).clicked()
                && let Some(guild_id) = guild_id
            {
                actions.push(Action::VoiceLeave {
                    guild_id,
                    channel_id,
                });
            }
        } else if can_join
            && primary_button(ui, "[ join call ]", t).clicked()
            && let Some(guild_id) = guild_id
        {
            actions.push(Action::VoiceJoin {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
            });
        }
        let set_flag = |actions: &mut Vec<Action>, muted, deafened, push_to_talk| {
            if let Some(guild_id) = guild_id {
                actions.push(Action::SetVoiceState {
                    guild_id,
                    channel_id,
                    muted,
                    deafened,
                    push_to_talk,
                });
            }
        };
        if voice_flag_button(ui, "mute", muted, t).clicked() {
            set_flag(actions, !muted, deafened, push_to_talk);
        }
        if voice_flag_button(ui, "deafen", deafened, t).clicked() {
            set_flag(actions, muted, !deafened, push_to_talk);
        }
        if voice_flag_button(ui, "ptt", push_to_talk, t).clicked() {
            set_flag(actions, muted, deafened, !push_to_talk);
        }
        ui.label(
            RichText::new(format!("#{channel_name}"))
                .size(11.0)
                .color(t.faint),
        );
    });

    if !joined_here {
        ui.label(
            RichText::new(
                "not in this call; the flags above are remembered and published when you join",
            )
            .size(10.0)
            .color(t.faint),
        );
    } else if push_to_talk {
        ui.label(
            RichText::new("push-to-talk is on: hold F8 to transmit")
                .size(10.0)
                .color(t.faint),
        );
    }

    ui.add_space(4.0);
    let Some(snapshot) = snapshot else {
        ui.label(
            RichText::new("-- no call in progress --")
                .size(t.small)
                .color(t.muted),
        );
        return;
    };

    let capacity = format!("{}/{}", snapshot.members.len(), VOICE_CAPACITY);
    let hub = snapshot
        .hub
        .map(|author| state.display_name(author))
        .unwrap_or_else(|| "none".to_string());
    let master = snapshot
        .master
        .map(|author| state.display_name(author))
        .unwrap_or_else(|| "none".to_string());
    let backup = snapshot
        .backup
        .map(|author| state.display_name(author))
        .unwrap_or_else(|| "none".to_string());
    ui.label(
        RichText::new(format!(
            "{capacity}  {}  hub {hub}  master {master}  backup {backup}  {}  keys e{}",
            voice_topology(&snapshot.topology),
            snapshot.hub_policy.trust.name(),
            snapshot.key_epoch
        ))
        .size(11.0)
        .color(t.muted),
    );
    ui.label(
        RichText::new(voice_media_line(&snapshot.topology))
            .size(10.0)
            .color(t.faint),
    );

    if joined_here {
        let line = match &audio {
            Some(audio) => format!(
                "audio: backend={}  peers={}  latency={}ms  xruns={}",
                audio.backend, audio.peers, audio.latency_ms, audio.xruns
            ),
            None => "audio: waiting for the daemon's audio service".to_string(),
        };
        ui.label(RichText::new(line).size(10.0).color(t.faint));

        if let Some(audio) = &audio {
            let link = voice_link_line(audio);
            let color = if audio.transport != "webrtc" {
                t.muted
            } else if audio.relayed {
                t.yellow
            } else {
                t.green
            };
            ui.label(RichText::new(link).size(10.0).color(color));

            // A call with no media key is not a quiet call: the daemon drops
            // every frame it cannot seal or authenticate, so say the media is
            // missing instead of leaving the panel looking healthy.
            let e2ee = voice_e2ee_line(audio);
            let e2ee_color = if audio.e2ee && audio.epoch > 0 {
                t.green
            } else {
                t.red
            };
            ui.label(RichText::new(e2ee).size(10.0).color(e2ee_color));
            if let Some(error) = voice_e2ee_error(audio) {
                ui.label(RichText::new(error).size(10.0).color(t.red));
            }
        }
        // A failed WebRTC transport still lets the control session run, so the
        // panel has to say why there is no media rather than only that the
        // audio service is waiting.
        if let Some(error) = &state.voice.error {
            ui.label(
                RichText::new(format!("! media: {error}"))
                    .size(10.0)
                    .color(t.red),
            );
        }
    }

    ui.add_space(4.0);
    section_header(ui, "members", t);
    for member in &snapshot.members {
        let markers = voice_markers(member.state);
        let is_hub = snapshot.hub == Some(member.author);
        let is_master = snapshot.master == Some(member.author);
        let is_backup = snapshot.backup == Some(member.author);
        let mut note = markers;
        if is_hub {
            push_voice_marker(&mut note, "[hub]");
        } else if is_master {
            push_voice_marker(&mut note, "[master]");
        }
        if is_backup {
            push_voice_marker(&mut note, "[backup]");
        }
        let color = if is_hub || is_master {
            t.yellow
        } else if member.state.speaking {
            t.bright
        } else {
            t.text
        };
        let name = state.display_name(member.author);
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{note:<28}")).size(t.small).color(
                if member.state.speaking {
                    t.bright
                } else {
                    t.faint
                },
            ));
            ui.label(RichText::new(name).size(t.body).color(color));
        });
    }
}

fn voice_flag_button(
    ui: &mut egui::Ui,
    label: &str,
    on: bool,
    t: &theme::Palette,
) -> egui::Response {
    let text = format!("[ {label}: {} ]", if on { "on" } else { "off" });
    ui.add(
        egui::Button::new(RichText::new(text).size(11.0).color(if on {
            t.bright
        } else {
            t.muted
        }))
        .frame(false),
    )
}

fn voice_topology(topology: &ovvc_control::CallTopology) -> &'static str {
    match topology {
        ovvc_control::CallTopology::Mesh => "mesh",
        ovvc_control::CallTopology::Forwarding { .. } => "star",
    }
}

/// The media path that is actually running, with the forwarding caveat.
fn voice_media_line(topology: &ovvc_control::CallTopology) -> &'static str {
    match topology {
        ovvc_control::CallTopology::Mesh => "media mesh  keys all-pairs",
        ovvc_control::CallTopology::Forwarding { .. } => {
            "media mesh (forwarding pending)  keys all-pairs (leaf->hub pending)"
        }
    }
}

/// The media path and connection quality for the VOICE panel. RTT and loss
/// belong to the WebRTC transport, so the libp2p fallback marks them as
/// unavailable rather than showing zeroes that were never measured.
fn voice_link_line(audio: &VoiceAudioStats) -> String {
    if audio.transport == "webrtc" {
        let link = if audio.relayed { "relayed" } else { "direct" };
        format!(
            "link: webrtc  rtt={}ms  lost={}  {link}",
            audio.rtt_ms, audio.packets_lost
        )
    } else {
        // The libp2p fallback never measures relay state, so it must not
        // claim the link is direct.
        format!("link: {}  rtt=-  lost=-  relay=unknown", audio.transport)
    }
}

/// The end-to-end encryption state for the VOICE panel.
///
/// A live call always has a keyring, so `e2ee = false` or `epoch = 0` means a
/// peer has no usable key and the daemon is dropping its media, which the
/// panel must not present as a working call.
fn voice_e2ee_line(audio: &VoiceAudioStats) -> String {
    if audio.e2ee && audio.epoch > 0 {
        format!("e2ee: active  epoch={}", audio.epoch)
    } else if audio.epoch == 0 {
        "! e2ee: no media key for this call; media is not flowing  epoch=0".to_string()
    } else {
        format!(
            "! e2ee: a peer has no usable media key; some media is dropped  epoch={}",
            audio.epoch
        )
    }
}

/// A clear error when frames were dropped for a missing key, the wrong epoch,
/// a replay or a failed authentication tag. `None` when the call is decrypting
/// cleanly.
fn voice_e2ee_error(audio: &VoiceAudioStats) -> Option<String> {
    (audio.e2ee_errors > 0).then(|| {
        format!(
            "! e2ee: {} media frame(s) dropped for a missing key, wrong epoch, replay or failed tag",
            audio.e2ee_errors
        )
    })
}

fn voice_markers(state: VoiceMemberState) -> String {
    let mut markers = String::new();
    if state.speaking {
        markers.push_str("[spk]");
    }
    if state.muted {
        push_voice_marker(&mut markers, "[mute]");
    }
    if state.deafened {
        push_voice_marker(&mut markers, "[deaf]");
    }
    if state.push_to_talk {
        push_voice_marker(&mut markers, "[ptt]");
    }
    markers
}

fn push_voice_marker(markers: &mut String, marker: &str) {
    if !markers.is_empty() {
        markers.push(' ');
    }
    markers.push_str(marker);
}

fn draw_channel_header(ui: &mut egui::Ui, state: &mut AppState, t: &theme::Palette) {
    let channel = state.selected_channel_meta().cloned();
    let direct = state
        .selected_dm()
        .map(|conversation| state.dm_name(conversation));
    ui.horizontal(|ui| {
        if let Some(name) = &direct {
            // A DM is a two-person guild, not a commune with a channel tree;
            // name the peer instead of framing it as a normal commune.
            ui.label(
                RichText::new(format!("dm:{name}"))
                    .size(14.0)
                    .strong()
                    .color(t.bright),
            );
        }
        if let Some(channel) = channel {
            ui.label(
                RichText::new(format!("{} {}", channel.kind.glyph(), channel.name))
                    .size(if direct.is_some() { t.small } else { 14.0 })
                    .strong()
                    .color(if direct.is_some() { t.muted } else { t.bright }),
            );
        }
        // The roster keeps members who disconnected; only their presence turns
        // Offline, so counting roster entries called every past member online.
        let online = state
            .control
            .as_ref()
            .map(|control| {
                control
                    .roster
                    .iter()
                    .filter(|member| member.presence != PresenceStatus::Offline)
                    .count()
            })
            .unwrap_or(0);
        if online > 1 {
            ui.label(
                RichText::new(format!("// {online} online"))
                    .size(11.0)
                    .color(t.muted),
            );
        }
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if !state.unread.is_empty()
                && let Some(channel_id) = state.selected_channel
                && state.unread_for(channel_id) > 0
            {
                ui.label(
                    RichText::new(format!("[{} unread]", state.unread_for(channel_id)))
                        .size(11.0)
                        .color(t.yellow),
                );
            }
            if let Some(channel_id) = state.selected_channel
                && ui
                    .button(RichText::new("[channel]").size(11.0).color(t.muted))
                    .on_hover_text("rename, move or mute this channel")
                    .clicked()
            {
                state.begin_channel_settings(channel_id);
            }
        });
    });
}

fn draw_search_results(
    ui: &mut egui::Ui,
    state: &AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    ui.add_space(4.0);
    section_header(ui, &format!("{} results", state.search_hits.len()), t);
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for hit in &state.search_hits {
                search_hit_row(ui, state, hit, actions, t);
            }
        });
}

fn search_hit_row(
    ui: &mut egui::Ui,
    state: &AppState,
    hit: &SearchHit,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let author = hit.event.body.author;
    let name = state.display_name(author);
    let channel = state
        .channels
        .iter()
        .find(|channel| channel.id == hit.channel_id)
        .map(|channel| format!("{}{}", channel.kind.glyph(), channel.name))
        .unwrap_or_else(|| "#channel".to_string());
    let preview = markdown::plain(&hit.body);
    let preview = preview.replace('\n', " ");
    if ui
        .add(
            egui::Button::new(
                RichText::new(format!("{channel} <{name}>\n  {preview}"))
                    .size(12.0)
                    .color(t.text),
            )
            .frame(false)
            .wrap(),
        )
        .clicked()
        && let Ok(event_id) = hit.event.id()
    {
        actions.push(Action::OpenSearchHit {
            guild_id: hit.guild_id,
            channel_id: hit.channel_id,
            event_id,
        });
    }
    ui.separator();
}

fn message_row(
    ui: &mut egui::Ui,
    state: &AppState,
    message: &MessageView,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) -> egui::Response {
    let name = state.display_name(message.author);
    let is_self = state.is_self(message.author);
    let color = if is_self {
        t.accent
    } else {
        t.author_color(message.author.as_bytes())
    };
    let presence = state.presence_for(message.author);
    let mentions_me = state
        .identity
        .is_some_and(|me| message.mentions.contains(&me));
    // Actions follow the pointer with one frame of lag so the header can
    // reserve their space without the row changing height under the cursor.
    let hovered = ui.ctx().data(|data| {
        data.get_temp::<bool>(message_hover_id(message.event_id))
            .unwrap_or(false)
    });

    let response = ui
        .scope(|ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                ui.add_space(2.0);
                avatar_tile(ui, message.author, color, presence, t);
                let width = ui.available_width();
                ui.allocate_ui_with_layout(
                    egui::vec2(width, 0.0),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(width);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            ui.label(RichText::new(name).size(t.body).strong().color(color))
                                .on_hover_text(format!("identity {}", message.author));
                            if message.edited {
                                ui.label(RichText::new("[edited]").size(t.small).color(t.faint));
                            }
                            if mentions_me {
                                ui.label(RichText::new("[mention]").size(t.small).color(t.yellow));
                            }
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format_time(message.timestamp))
                                        .size(t.small)
                                        .color(t.muted),
                                );
                                // The reply control is laid out on every frame and
                                // only its visibility changes, so the timestamp keeps
                                // its place and the pointer target never moves when
                                // the control appears or disappears.
                                let reply_visible = hovered && !message.deleted;
                                let response = ui.add_visible(
                                    reply_visible,
                                    egui::Button::new(
                                        RichText::new("[reply]").size(t.small).color(t.muted),
                                    )
                                    .frame(false),
                                );
                                if reply_visible && response.clicked() {
                                    actions.push(Action::Reply {
                                        event_id: message.event_id,
                                    });
                                }
                            });
                        });
                        if let Some(reply) = &message.reply_to {
                            let preview = reply
                                .body
                                .as_deref()
                                .map(|body| elide(&markdown::plain(body), 90))
                                .unwrap_or_else(|| "deleted message".to_string());
                            ui.label(
                                RichText::new(format!(
                                    "| re <{}>: {preview}",
                                    state.display_name(reply.author)
                                ))
                                .size(t.small)
                                .color(t.muted),
                            );
                        }
                        if message.deleted {
                            ui.label(
                                RichText::new("[message deleted]")
                                    .size(t.body)
                                    .italics()
                                    .color(t.faint),
                            );
                        } else {
                            render_body(ui, &message.body, t);
                        }
                        if !message.attachments.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                                for attachment in &message.attachments {
                                    let label = format!(
                                        "[file: {}  {}]",
                                        attachment.name,
                                        file_size(attachment.size)
                                    );
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(label).size(t.small).color(t.cyan),
                                            )
                                            .frame(false),
                                        )
                                        .on_hover_text("fetch and open this file")
                                        .clicked()
                                    {
                                        actions.push(Action::OpenAttachment {
                                            guild_id: guild_of(state, message),
                                            attachment: attachment.clone(),
                                        });
                                    }
                                }
                            });
                        }
                        if !message.reactions.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                                for reaction in &message.reactions {
                                    let mine = state
                                        .identity
                                        .map(|author| reaction.authors.contains(&author))
                                        .unwrap_or(false);
                                    let label = format!(
                                        "[{} {}]",
                                        reaction_label(&reaction.emoji),
                                        reaction.authors.len()
                                    );
                                    let mut button = egui::Button::new(
                                        RichText::new(label).size(t.small).color(if mine {
                                            t.bright
                                        } else {
                                            t.muted
                                        }),
                                    );
                                    if mine {
                                        button = button.fill(t.accent_dim);
                                    }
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
                        ui.add_space(4.0);
                    },
                );
            });
        })
        .response;

    // `hovered()` is false while the pointer is over a child widget, so using
    // it here made the row drop the reply button as soon as the pointer reached
    // it. `container_hovered()` includes the row's children and keeps the
    // control alive while the pointer rests on it. It must be read before the
    // temp store is locked, because it takes the same lock.
    let row_hovered = response.container_hovered();
    ui.ctx()
        .data_mut(|data| data.insert_temp(message_hover_id(message.event_id), row_hovered));

    response.context_menu(|ui| {
        if ui.button("[reply]").clicked() {
            actions.push(Action::Reply {
                event_id: message.event_id,
            });
            ui.close();
        }
        if !message.deleted {
            for (emoji, label) in [
                ("\u{1f44d}", "+1"),
                ("\u{1f602}", ":joy:"),
                ("\u{1f389}", ":tada:"),
            ] {
                let mine = state
                    .identity
                    .map(|author| message.reacted_by(emoji, author))
                    .unwrap_or(false);
                if ui.button(label).clicked() {
                    actions.push(Action::ToggleReaction {
                        guild_id: guild_of(state, message),
                        target: message.event_id,
                        emoji: emoji.to_string(),
                        mine,
                    });
                    ui.close();
                }
            }
            if is_self && ui.button("[edit]").clicked() {
                actions.push(Action::BeginEdit {
                    event_id: message.event_id,
                    body: message.body.clone(),
                });
                ui.close();
            }
            if is_self && ui.button("[delete]").clicked() {
                actions.push(Action::DeleteMessage {
                    guild_id: guild_of(state, message),
                    target: message.event_id,
                });
                ui.close();
            }
        }
    });
    response
}

fn message_hover_id(event_id: ovvc_core::EventId) -> egui::Id {
    egui::Id::unique(("ovvc.message.hover", event_id))
}

/// A small deterministic identicon. The pattern is mirrored left to right so
/// it reads as a tag rather than noise, and the author colour keeps the same
/// person recognisable across channels.
fn avatar_tile(
    ui: &mut egui::Ui,
    author: AuthorId,
    color: Color32,
    presence: PresenceStatus,
    t: &theme::Palette,
) -> egui::Response {
    let size = t.avatar;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    if !ui.is_rect_visible(rect) {
        return response;
    }
    let painter = ui.painter().with_clip_rect(rect);
    painter.rect_filled(rect, egui::CornerRadius::ZERO, t.input);
    painter.rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        Stroke::new(1.0, color.gamma_multiply(0.5)),
        egui::StrokeKind::Inside,
    );

    let bits = identicon(author.as_bytes());
    let pad = (size * 0.12).round().max(2.0);
    let cell = (size - pad * 2.0) / 5.0;
    for row in 0..5 {
        for column in 0..3 {
            if !bits[row * 3 + column] {
                continue;
            }
            for x in [column, 4 - column] {
                let cell_rect = egui::Rect::from_min_size(
                    egui::pos2(
                        rect.left() + pad + x as f32 * cell,
                        rect.top() + pad + row as f32 * cell,
                    ),
                    egui::vec2((cell - 1.0).max(1.0), (cell - 1.0).max(1.0)),
                );
                painter.rect_filled(cell_rect, egui::CornerRadius::ZERO, color);
            }
        }
    }

    // A presence pip in the corner, with a backing square so it stays legible
    // over an identicon cell.
    let pip = (size * 0.22).clamp(6.0, 11.0);
    let pip_rect = egui::Rect::from_min_size(
        egui::pos2(rect.right() - pip - 2.0, rect.bottom() - pip - 2.0),
        egui::vec2(pip, pip),
    );
    painter.rect_filled(pip_rect.expand(1.0), egui::CornerRadius::ZERO, t.input);
    painter.rect_filled(
        pip_rect,
        egui::CornerRadius::ZERO,
        t.presence_color(presence),
    );
    response.on_hover_text(format!("{} [{}]", author, theme::presence_glyph(presence)))
}

/// Fifteen bits of stable noise from an author id, one per identicon cell in
/// the left three columns of a five-cell-wide tile.
fn identicon(seed: &[u8]) -> [bool; 15] {
    let mut hash = 0x811c_9dc5u32;
    for byte in seed {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    let mut bits = [false; 15];
    for bit in &mut bits {
        hash ^= hash << 13;
        hash ^= hash >> 17;
        hash ^= hash << 5;
        *bit = hash & 1 == 1;
    }
    if !bits.iter().any(|set| *set) {
        bits[7] = true;
    }
    bits
}

/// The guild is implied by the selected channel for ordinary messages; a
/// caller that has a guild id can use it directly.
/// Size of an attachment as a short label, matching the terminal frontend's
/// units so the two do not disagree about the same file.
fn file_size(bytes: u64) -> String {
    ovvc_core::human_size(bytes)
}

fn guild_of(state: &AppState, _message: &MessageView) -> GuildId {
    state.selected_guild.unwrap_or(GuildId([0; 32]))
}

fn render_body(ui: &mut egui::Ui, body: &str, t: &theme::Palette) {
    let width = ui.available_width().max(80.0);
    for line in markdown::parse(body) {
        let mut job = LayoutJob::default();
        job.wrap.max_width = width;
        for span in line.spans {
            let style = span.style;
            let mut format = TextFormat {
                font_id: FontId::new(t.body, FontFamily::Monospace),
                color: if style.link {
                    t.cyan
                } else if style.mention {
                    t.accent
                } else {
                    t.text
                },
                background: if style.code {
                    t.code_bg
                } else {
                    Color32::TRANSPARENT
                },
                italics: style.italic,
                underline: if style.link {
                    Stroke::new(1.0, t.cyan)
                } else {
                    Stroke::NONE
                },
                strikethrough: if style.strike {
                    Stroke::new(1.0, t.muted)
                } else {
                    Stroke::NONE
                },
                ..Default::default()
            };
            if style.bold {
                // The bundled monospace face has no bold weight, so brightness
                // and a little tracking stand in for it.
                format.extra_letter_spacing = 0.3;
                format.color = t.bright;
            }
            if style.spoiler {
                // egui cannot reveal a span on hover inside one LayoutJob, so
                // the text stays dimmed rather than pretending to hide it.
                format.color = t.faint;
                format.background = t.code_bg;
            }
            if style.channel {
                format.color = t.cyan;
                format.underline = Stroke::new(1.0, t.cyan);
            }
            job.append(&span.text, 0.0, format);
        }
        if job.text.is_empty() {
            ui.add_space(3.0);
        } else {
            ui.add(egui::Label::new(job).wrap());
        }
    }
}

// --- composer --------------------------------------------------------------

fn draw_composer(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    egui::Panel::bottom("composer")
        .frame(
            egui::Frame::new()
                .fill(t.bg)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(12, 6)),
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
                    1 => format!("-- {} is typing", names[0]),
                    2 => format!("-- {} and {} are typing", names[0], names[1]),
                    _ => format!("-- {} others are typing", names.len()),
                };
                ui.label(RichText::new(text).size(11.0).color(t.muted));
            }

            if let Some((_, author, body)) = state.reply_to.clone() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "| re <{}>: {}",
                            state.display_name(author),
                            elide(&markdown::plain(&body), 70)
                        ))
                        .size(11.0)
                        .color(t.muted),
                    );
                    if ui.button("[x]").clicked() {
                        state.reply_to = None;
                    }
                });
            }
            if let Some((_, body)) = state.editing.clone() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("| edit: {}", elide(&body, 70)))
                            .size(11.0)
                            .color(t.yellow),
                    );
                    if ui.button("[x]").clicked() {
                        state.editing = None;
                        state.composer.clear();
                    }
                });
            }

            // Files leave the composer only when the daemon confirms the
            // post, so a pending send is a real busy state, not a hint.
            if !state.pending_attachments.is_empty() {
                let files: usize = state.pending_attachments.values().map(Vec::len).sum();
                ui.horizontal(|ui| {
                    crate::loading::spinner(ui);
                    ui.label(
                        RichText::new(format!(
                            "-- sending {files} attachment{} --",
                            if files == 1 { "" } else { "s" }
                        ))
                        .size(11.0)
                        .color(t.muted),
                    );
                });
            }

            if !state.staged_attachments.is_empty() {
                let staged: Vec<(String, u64)> = state
                    .staged_attachments
                    .iter()
                    .map(|staged| (staged.attachment.name.clone(), staged.attachment.size))
                    .collect();
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                    for (index, (name, size)) in staged.into_iter().enumerate() {
                        ui.label(
                            RichText::new(format!("[file: {name}  {}]", file_size(size)))
                                .size(11.0)
                                .color(t.cyan),
                        );
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("[x]").size(11.0).color(t.muted),
                                )
                                .frame(false),
                            )
                            .clicked()
                        {
                            actions.push(Action::ClearStagedAttachment { index });
                        }
                    }
                });
            }

            ui.horizontal(|ui| {
                let open = state.attach_open;
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new("[ attach ]")
                                .size(11.0)
                                .color(if open { t.bright } else { t.muted }),
                        )
                        .frame(false),
                    )
                    .on_hover_text("read a file and send it with the next message")
                    .clicked()
                {
                    state.attach_open = !state.attach_open;
                }
                if state.attach_open {
                    let width = (ui.available_width() - 64.0).max(120.0);
                    let response = ui.add_sized(
                        [width, 20.0],
                        egui::TextEdit::singleline(&mut state.attach_path)
                            .frame(field_frame(t))
                            .hint_text("/path/to/file"),
                    );
                    let add = ui
                        .add(
                            egui::Button::new(
                                RichText::new("[ add ]").size(11.0).color(t.bright),
                            )
                            .frame(false),
                        )
                        .clicked();
                    let entered = response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    let path = state.attach_path.trim().to_string();
                    if (add || entered) && !path.is_empty() {
                        actions.push(Action::StageAttachment {
                            path: std::path::PathBuf::from(path),
                        });
                    }
                }
            });

            ui.horizontal(|ui| {
                ui.label(RichText::new(">").size(15.0).strong().color(t.accent));
                let width = (ui.available_width() - 76.0).max(120.0);
                let response = ui.add_sized(
                    [width, 42.0],
                    egui::TextEdit::multiline(&mut state.composer)
                        .frame(field_frame(t))
                        .hint_text("message")
                        .desired_rows(1)
                        .desired_width(width),
                );
                let has_focus = response.has_focus();
                if has_focus {
                    let pasted = ui.input(|input| {
                        input
                            .events
                            .iter()
                            .filter_map(|event| match event {
                                egui::Event::Paste(text) => Some(text.lines().count()),
                                _ => None,
                            })
                            .max()
                    });
                    if let Some(lines) = pasted
                        && lines > 3
                    {
                        state.notice = Some(format!(
                            "pasted {lines} lines; enter sends the whole block, shift+enter adds a line"
                        ));
                    }
                }
                let send = ui.input(|input| {
                    has_focus && input.key_pressed(egui::Key::Enter) && !input.modifiers.shift
                });
                let clicked = primary_button(ui, "[ send ]", t).clicked();
                if send || clicked {
                    submit_composer(state, actions);
                }
            });
            ui.label(
                RichText::new("enter: send   shift+enter: newline")
                    .size(10.0)
                    .color(t.faint),
            );
        });
}

fn field_frame(t: &theme::Palette) -> egui::Frame {
    egui::Frame::new()
        .fill(t.input)
        .stroke(Stroke::new(1.0, t.border))
        .inner_margin(egui::Margin::symmetric(6, 3))
}

fn primary_button(ui: &mut egui::Ui, label: &str, t: &theme::Palette) -> egui::Response {
    ui.add(egui::Button::new(RichText::new(label).size(12.0).color(t.select_fg)).fill(t.select_bg))
}

fn submit_composer(state: &mut AppState, actions: &mut Vec<Action>) {
    let body = state.composer.trim().to_string();
    let Some(guild_id) = state.selected_guild else {
        return;
    };
    let Some(channel_id) = state.selected_channel else {
        return;
    };
    // An edit replaces the text of an existing message, and attachments are
    // fixed when a message is signed, so a staged file waits for the next new
    // message instead of being silently dropped here.
    if let Some((target, _)) = state.editing.clone() {
        if body.is_empty() {
            return;
        }
        actions.push(Action::EditMessage {
            guild_id,
            target,
            body,
        });
        state.editing = None;
        state.composer.clear();
        return;
    }
    let attachments = state.staged_attachments.clone();
    if body.is_empty() && attachments.is_empty() {
        return;
    }
    let mentions = state.mentions_in(&body);
    let reply_to = state.reply_to.as_ref().map(|(event_id, _, _)| *event_id);
    if attachments.is_empty() {
        actions.push(Action::SendMessage {
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
        });
    } else {
        // The chips stay until the daemon confirms the post, and the pending
        // copy keyed by this send's id is what tells the reply handler which
        // ones it may clear. A second send gets its own entry, so two posts in
        // flight cannot clear each other's files.
        let send_id = state.next_send_id;
        state.next_send_id = state.next_send_id.wrapping_add(1);
        state
            .pending_attachments
            .insert(send_id, attachments.clone());
        actions.push(Action::SendRichMessage {
            send_id,
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
            attachments,
        });
    }
    state.reply_to = None;
    state.composer.clear();
}

// --- dialogs ---------------------------------------------------------------

fn draw_dialogs(
    ctx: &egui::Context,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    // A profile target belongs to the profile dialog. Opening any other
    // overlay from the top bar or a sidebar button replaces that dialog, so
    // drop the target and its drafts before the new window draws.
    if state.dialog != Dialog::Profile
        && (state.profile_guild.is_some() || state.profile_author.is_some())
    {
        state.close_profile();
    }
    draw_wizard(ctx, state, actions, t);
    if state.dialog == Dialog::None {
        return;
    }
    // Escape closes the overlay, checked before the window runs so a focused
    // text field inside it cannot consume the key first. The profile dialog
    // goes through `close_profile` so a reply still in flight is dropped.
    if ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        if state.dialog == Dialog::Profile {
            state.close_profile();
        } else {
            state.dialog = Dialog::None;
        }
        return;
    }
    let title = match state.dialog {
        Dialog::CreateGuild => "create commune",
        Dialog::CreateChannel => "create channel",
        Dialog::CreateCategory => "create category",
        Dialog::ChannelSettings => "channel settings",
        Dialog::Join => "join commune",
        Dialog::Invite => "invite",
        Dialog::Settings => "config",
        Dialog::Profile => "profile",
        Dialog::None => return,
    };
    let mut open = true;
    egui::Window::new(format!("-- {title} --"))
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_width(match state.dialog {
            Dialog::Settings => 540.0,
            Dialog::Profile => 460.0,
            _ => 420.0,
        })
        .show(ctx, |ui| {
            match state.dialog {
                Dialog::CreateGuild => {
                    ui.label(RichText::new("commune name").size(12.0).color(t.muted));
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut state.dialog_input).frame(field_frame(t)),
                    );
                    if primary_button(ui, "[ create ]", t).clicked()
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
                    ui.label(RichText::new("channel name").size(12.0).color(t.muted));
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut state.dialog_input).frame(field_frame(t)),
                    );
                    ui.add_space(4.0);
                    kind_picker(ui, state, t);
                    ui.add_space(4.0);
                    category_picker(ui, state, t);
                    ui.add_space(6.0);
                    if primary_button(ui, "[ create ]", t).clicked()
                        || (response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                    {
                        let name = state.dialog_input.trim().to_string();
                        if !name.is_empty()
                            && let Some(guild_id) = state.selected_guild
                        {
                            actions.push(Action::CreateChannelIn {
                                guild_id,
                                name,
                                kind: state.channel_kind,
                                parent: state.channel_parent,
                            });
                        }
                    }
                    if state.channel_kind == ChannelKind::Forum {
                        ui.label(
                            RichText::new(
                                "forum channels exist in the tree but have no thread UI yet",
                            )
                            .size(10.0)
                            .color(t.faint),
                        );
                    }
                }
                Dialog::CreateCategory => {
                    ui.label(RichText::new("category name").size(12.0).color(t.muted));
                    let response = ui.add(
                        egui::TextEdit::singleline(&mut state.dialog_input).frame(field_frame(t)),
                    );
                    if primary_button(ui, "[ create ]", t).clicked()
                        || (response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                    {
                        let name = state.dialog_input.trim().to_string();
                        if !name.is_empty()
                            && let Some(guild_id) = state.selected_guild
                        {
                            actions.push(Action::CreateCategory { guild_id, name });
                        }
                    }
                }
                Dialog::ChannelSettings => {
                    let Some(channel_id) = state.channel_target else {
                        ui.label(RichText::new("no channel selected").color(t.faint));
                        return;
                    };
                    let Some(channel) = state.channel_view(channel_id).cloned() else {
                        ui.label(RichText::new("that channel no longer exists").color(t.faint));
                        return;
                    };
                    ui.label(
                        RichText::new(format!(
                            "{} {}  ({})",
                            channel.kind.glyph(),
                            channel.name,
                            channel.kind.label()
                        ))
                        .size(12.0)
                        .color(t.bright),
                    );
                    ui.label(
                        RichText::new(format!("identity {}", channel.id))
                            .size(10.0)
                            .color(t.faint),
                    );
                    ui.separator();
                    ui.label(RichText::new("name").size(12.0).color(t.muted));
                    ui.add(
                        egui::TextEdit::singleline(&mut state.rename_input).frame(field_frame(t)),
                    );
                    ui.add_space(4.0);
                    category_picker(ui, state, t);
                    ui.add_space(4.0);
                    let muted = state.is_muted_channel(channel_id);
                    if ui
                        .button(if muted {
                            "[ unmute channel ]"
                        } else {
                            "[ mute channel ]"
                        })
                        .clicked()
                    {
                        let muted = !muted;
                        state.set_channel_muted(channel_id, muted);
                        actions.push(Action::SetChannelMuted {
                            channel_id,
                            muted,
                        });
                    }
                    ui.separator();
                    ui.horizontal(|ui| {
                        if primary_button(ui, "[ apply ]", t).clicked()
                            && let Some(guild_id) = state.selected_guild
                        {
                            let name = state.rename_input.trim().to_string();
                            if !name.is_empty() && name != channel.name {
                                actions.push(Action::RenameChannel {
                                    guild_id,
                                    channel_id,
                                    name,
                                });
                            }
                            if state.channel_parent != channel.parent {
                                actions.push(Action::MoveChannel {
                                    guild_id,
                                    channel_id,
                                    parent: state.channel_parent,
                                });
                            }
                            state.dialog = Dialog::None;
                        }
                        if ui.button("[ close ]").clicked() {
                            state.dialog = Dialog::None;
                        }
                    });
                    ui.label(
                        RichText::new("deleting a channel is not implemented")
                            .size(10.0)
                            .color(t.faint),
                    );
                }
                Dialog::Join => {
                    ui.label(RichText::new("paste an invite code").size(12.0).color(t.muted));
                    ui.add(
                        egui::TextEdit::multiline(&mut state.join_code)
                            .frame(field_frame(t))
                            .desired_rows(3)
                            .desired_width(f32::INFINITY),
                    );
                    if primary_button(ui, "[ join ]", t).clicked() {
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
                                "an invite contains your current peer addresses, create one, then send it out of band",
                            )
                            .size(11.0)
                            .color(t.muted),
                        );
                        let can_invite = state
                            .selected_guild
                            .is_some_and(|guild| state.can_invite(guild));
                        if !can_invite {
                            ui.label(
                                RichText::new(
                                    "no dialable address yet, so an invite would be dead on arrival: go online from settings > network first",
                                )
                                .size(10.0)
                                .color(t.yellow),
                            );
                        }
                        if primary_button(ui, "[ create invite ]", t).clicked()
                            && can_invite
                            && let Some(guild_id) = state.selected_guild
                        {
                            actions.push(Action::CreateInvite { guild_id });
                        }
                    } else {
                        ui.add(
                            egui::TextEdit::multiline(&mut state.invite_code)
                                .frame(field_frame(t))
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        );
                        ui.horizontal(|ui| {
                            if ui.button("[ copy ]").clicked() {
                                ui.ctx().copy_text(state.invite_code.clone());
                            }
                            if ui.button("[ create another ]").clicked()
                                && state
                                    .selected_guild
                                    .is_some_and(|guild| state.can_invite(guild))
                                && let Some(guild_id) = state.selected_guild
                            {
                                actions.push(Action::CreateInvite { guild_id });
                            }
                        });
                    }
                }
                Dialog::Settings => settings_panel(ui, state, actions, t),
                Dialog::Profile => profile_panel(ui, state, actions, t),
                Dialog::None => {}
            }
        });
    if !open {
        // The X follows the same path as Escape, so a profile reply still in
        // flight is dropped rather than landing on a closed dialog.
        if state.dialog == Dialog::Profile {
            state.close_profile();
        } else {
            state.dialog = Dialog::None;
        }
    }
}

fn kind_picker(ui: &mut egui::Ui, state: &mut AppState, t: &theme::Palette) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new("kind").size(11.0).color(t.muted));
        for kind in [
            ChannelKind::Text,
            ChannelKind::Announcement,
            ChannelKind::Voice,
            ChannelKind::Forum,
        ] {
            let mut button = egui::Button::new(
                RichText::new(format!("[{} {}]", kind.glyph(), kind.label()))
                    .size(11.0)
                    .color(if state.channel_kind == kind {
                        t.select_fg
                    } else {
                        t.muted
                    }),
            );
            if state.channel_kind == kind {
                button = button.fill(t.select_bg);
            }
            if ui.add(button).clicked() {
                state.channel_kind = kind;
            }
        }
    });
}

fn category_picker(ui: &mut egui::Ui, state: &mut AppState, t: &theme::Palette) {
    let categories = state.categories.clone();
    let current = categories
        .iter()
        .find(|category| Some(category.id) == state.channel_parent)
        .map(|category| category.name.clone())
        .unwrap_or_else(|| "root".to_string());
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new("category").size(11.0).color(t.muted));
        egui::ComboBox::from_id_salt("category-picker")
            .selected_text(RichText::new(format!("-- {current} --")).size(11.0))
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(state.channel_parent.is_none(), "root")
                    .clicked()
                {
                    state.channel_parent = None;
                }
                for category in &categories {
                    if ui
                        .selectable_label(state.channel_parent == Some(category.id), &category.name)
                        .clicked()
                    {
                        state.channel_parent = Some(category.id);
                    }
                }
            });
    });
}

/// The built-in palettes as bracket buttons, used by the settings tab and the
/// getting-started window so both offer the same list.
///
/// Switching repaints the whole window immediately: the palette lives in the
/// egui context, and `theme::apply` reinstalls the style. The choice is written
/// to `theme.toml`, so the next launch starts in the same one.
fn theme_picker(ui: &mut egui::Ui, state: &mut AppState, t: &theme::Palette) {
    let current = theme::active(ui.ctx());
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for preset in theme::Preset::all() {
            let selected = current == *preset;
            let mut button = egui::Button::new(
                RichText::new(format!("[ {} ]", preset.label()))
                    .size(11.0)
                    .color(if selected { t.select_fg } else { t.text }),
            );
            if selected {
                button = button.fill(t.select_bg);
            }
            if ui.add(button).on_hover_text(preset.description()).clicked() {
                theme::apply(ui.ctx(), *preset);
                if let Err(error) = theme::save_preset(*preset) {
                    state.error = Some(format!("could not save the theme: {error:#}"));
                }
            }
        }
    });
    ui.label(
        RichText::new(current.description())
            .size(10.0)
            .color(t.muted),
    );
    ui.label(
        RichText::new(format!(
            "saved to {}",
            theme::theme_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "the built-in palette".to_string())
        ))
        .size(10.0)
        .color(t.faint),
    );
}

/// The member profile window, including its edit mode for your own profile.
///
/// The read-only section shows the server-resolved fields; editing only turns
/// about, pronouns and links into drafts. Nothing is sent until `[ save ]`
/// validates and trims them, so a half-typed link stays local.
fn profile_panel(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let Some(author) = state.profile_author else {
        ui.label(
            RichText::new("no profile selected")
                .size(12.0)
                .color(t.faint),
        );
        return;
    };
    let is_self = state.is_self(author);
    let fallback_name = state.display_name(author);
    let profile = state.profile.clone();
    let name = profile
        .as_ref()
        .map(|profile| profile.display_name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or(fallback_name);
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(if is_self {
                format!("{name} (you)")
            } else {
                name
            })
            .size(14.0)
            .strong()
            .color(if is_self { t.accent } else { t.bright }),
        );
        ui.label(
            RichText::new(format!("id {}", short_id(&author.to_string())))
                .size(10.0)
                .color(t.faint),
        );
    });

    if let Some(profile) = &profile {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new(format!("joined {}", format_date(profile.joined_at)))
                    .size(10.0)
                    .color(t.muted),
            );
            ui.label(
                RichText::new(format!("messages {}", profile.message_count))
                    .size(10.0)
                    .color(t.muted),
            );
            if profile.last_activity > 0 {
                ui.label(
                    RichText::new(format!(
                        "last activity {} {}",
                        format_date(profile.last_activity),
                        format_time(profile.last_activity)
                    ))
                    .size(10.0)
                    .color(t.muted),
                );
            } else {
                ui.label(
                    RichText::new("last activity never")
                        .size(10.0)
                        .color(t.faint),
                );
            }
        });
        if profile.updated_at == 0 {
            ui.label(
                RichText::new("this profile has never been published")
                    .size(10.0)
                    .color(t.faint),
            );
        }
    } else if state.profile_loading || state.profile_stale {
        ui.horizontal(|ui| {
            crate::loading::spinner(ui);
            ui.label(
                RichText::new("-- loading profile --")
                    .size(12.0)
                    .color(t.muted),
            );
        });
    } else {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("-- profile unavailable --")
                    .size(12.0)
                    .color(t.yellow),
            );
            if ui.button("[ retry ]").clicked() {
                state.profile_stale = true;
            }
        });
    }

    ui.separator();

    if state.profile_editing {
        ui.label(RichText::new("about").size(12.0).color(t.muted));
        ui.add(
            egui::TextEdit::multiline(&mut state.profile_about)
                .frame(field_frame(t))
                .desired_rows(4)
                .desired_width(f32::INFINITY)
                .hint_text("a short introduction"),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("pronouns").size(12.0).color(t.muted));
            ui.add(
                egui::TextEdit::singleline(&mut state.profile_pronouns)
                    .frame(field_frame(t))
                    .desired_width(180.0)
                    .hint_text("they/them"),
            );
        });
        ui.add_space(4.0);
        ui.label(
            RichText::new("links (one http(s) link per line)")
                .size(12.0)
                .color(t.muted),
        );
        ui.add(
            egui::TextEdit::multiline(&mut state.profile_links)
                .frame(field_frame(t))
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text("https://example.com"),
        );
        ui.label(
            RichText::new(format!(
                "about {} / {MAX_PROFILE_ABOUT_BYTES} bytes, up to {MAX_PROFILE_LINKS} links of {MAX_PROFILE_LINK_BYTES} bytes",
                state.profile_about.len()
            ))
            .size(10.0)
            .color(t.faint),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let saving = state.profile_saving;
            let save = if saving {
                ui.add_enabled(
                    false,
                    egui::Button::new(RichText::new("[ saving... ]").size(12.0).color(t.muted)),
                )
            } else {
                primary_button(ui, "[ save ]", t)
            };
            if save.clicked() {
                match state.profile_save_request() {
                    Ok(action) => {
                        state.profile_saving = true;
                        actions.push(action);
                    }
                    // The daemon validates again; this first pass keeps a
                    // half-typed field from ever leaving the window.
                    Err(problem) => state.error = Some(problem),
                }
            }
            if ui.button("[ cancel ]").clicked() {
                state.cancel_profile_edit();
            }
        });
        return;
    }

    if let Some(profile) = &profile {
        section_header(ui, "about", t);
        if profile.about.trim().is_empty() {
            ui.label(RichText::new("(no about)").size(12.0).color(t.faint));
        } else {
            ui.add(
                egui::Label::new(
                    RichText::new(profile.about.clone())
                        .size(t.body)
                        .color(t.text),
                )
                .wrap(),
            );
        }
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("pronouns").size(11.0).color(t.muted));
            ui.label(
                RichText::new(if profile.pronouns.trim().is_empty() {
                    "(none)".to_string()
                } else {
                    profile.pronouns.clone()
                })
                .size(11.0)
                .color(t.bright),
            );
        });
        section_header(ui, "links", t);
        if profile.links.is_empty() {
            ui.label(RichText::new("(none)").size(11.0).color(t.faint));
        } else {
            // This frontend has no link-opening helper, so links are shown as
            // text instead of shelling out to a browser.
            for link in &profile.links {
                ui.add(
                    egui::Label::new(RichText::new(link.clone()).size(11.0).color(t.cyan)).wrap(),
                );
            }
        }
    }

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if is_self {
            let can_edit = profile.is_some();
            if ui
                .add_enabled(
                    can_edit,
                    egui::Button::new(
                        RichText::new("[ edit profile ]")
                            .size(12.0)
                            .color(if can_edit { t.bright } else { t.faint }),
                    ),
                )
                .clicked()
            {
                state.begin_profile_edit();
            }
        } else {
            let context = state.profile_guild.or(state.selected_guild);
            if let Some(context) = context {
                let opening = state.dm_opening == Some(author);
                let label = if opening {
                    "[ opening... ]"
                } else {
                    "[ message ]"
                };
                if ui
                    .add_enabled(
                        !opening,
                        egui::Button::new(RichText::new(label).size(12.0).color(if opening {
                            t.muted
                        } else {
                            t.bright
                        })),
                    )
                    .clicked()
                {
                    state.dm_opening = Some(author);
                    actions.push(Action::OpenDirectMessage {
                        context,
                        peer: author,
                    });
                }
            }
        }
        if ui.button("[ close ]").clicked() {
            state.close_profile();
        }
    });
}

fn floor_is_empty(view: &PolicyView) -> bool {
    let floor = &view.client_floor;
    floor.discovery.is_none()
        && floor.transport.is_none()
        && floor.padding.is_none()
        && floor.author_identity.is_none()
        && floor.timestamps.is_none()
        && floor.hardware_keys.is_none()
        && floor.plugins.is_none()
}

/// One row per policy axis: guild value, client floor, effective value and
/// whether the client floor raised it.
fn policy_rows(view: &PolicyView) -> Vec<(&'static str, String, String, String, bool)> {
    let guild = &view.guild;
    let floor = &view.client_floor;
    let effective = &view.effective;
    let raised = |axis: &str| view.raised_by_client.iter().any(|name| name == axis);
    vec![
        (
            "discovery",
            format!("{:?}", guild.discovery),
            floor
                .discovery
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "-".to_string()),
            format!("{:?}", effective.discovery),
            raised("discovery"),
        ),
        (
            "transport",
            format!("{:?}", guild.transport),
            floor
                .transport
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "-".to_string()),
            format!("{:?}", effective.transport),
            raised("transport"),
        ),
        (
            "padding",
            format!("{:?}", guild.padding),
            floor
                .padding
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "-".to_string()),
            format!("{:?}", effective.padding),
            raised("padding"),
        ),
        (
            "author_identity",
            format!("{:?}", guild.author_identity),
            floor
                .author_identity
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "-".to_string()),
            format!("{:?}", effective.author_identity),
            raised("author_identity"),
        ),
        (
            "timestamps",
            format!("{:?}", guild.timestamps),
            floor
                .timestamps
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "-".to_string()),
            format!("{:?}", effective.timestamps),
            raised("timestamps"),
        ),
        (
            "hardware_keys",
            format!("{:?}", guild.hardware_keys),
            floor
                .hardware_keys
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "-".to_string()),
            format!("{:?}", effective.hardware_keys),
            raised("hardware_keys"),
        ),
        (
            "plugins",
            format!("{:?}", guild.plugins),
            floor
                .plugins
                .map(|value| format!("{value:?}"))
                .unwrap_or_else(|| "-".to_string()),
            format!("{:?}", effective.plugins),
            raised("plugins"),
        ),
    ]
}

fn settings_panel(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 3.0;
        for tab in SettingsTab::ALL {
            let mut button = egui::Button::new(
                RichText::new(format!("[{}]", tab.label()))
                    .size(11.0)
                    .color(if state.settings_tab == tab {
                        t.select_fg
                    } else {
                        t.muted
                    }),
            );
            if state.settings_tab == tab {
                button = button.fill(t.select_bg);
            }
            if ui.add(button).clicked() {
                state.settings_tab = tab;
            }
        }
    });
    ui.separator();
    match state.settings_tab {
        SettingsTab::Profile => {
            ui.label(RichText::new("display name").size(12.0).color(t.muted));
            ui.add(egui::TextEdit::singleline(&mut state.dialog_input).frame(field_frame(t)));
            if primary_button(ui, "[ save name ]", t).clicked()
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
            ui.label(
                RichText::new("the display name is per commune")
                    .size(10.0)
                    .color(t.faint),
            );
            ui.add_space(6.0);
            ui.label(RichText::new("presence").size(12.0).color(t.muted));
            ui.horizontal_wrapped(|ui| {
                for status in [
                    PresenceStatus::Online,
                    PresenceStatus::Away,
                    PresenceStatus::DoNotDisturb,
                    PresenceStatus::Offline,
                ] {
                    let marker = if status == state.own_presence {
                        "*"
                    } else {
                        " "
                    };
                    if ui
                        .button(format!("{marker} {}", presence_label(status)))
                        .clicked()
                        && let Some(guild_id) = state.selected_guild
                    {
                        state.own_presence = status;
                        actions.push(Action::SetPresence { guild_id, status });
                    }
                }
            });
            ui.add_space(6.0);
            if let Some(identity) = state.identity {
                ui.label(
                    RichText::new(format!("identity {identity}"))
                        .size(10.0)
                        .color(t.faint),
                );
            }
            if let Some(key) = &state.public_key_hex {
                ui.label(
                    RichText::new(format!("public key {}", elide(key, 40)))
                        .size(10.0)
                        .color(t.faint),
                );
            }
        }
        SettingsTab::Notifications => {
            if ui
                .checkbox(
                    &mut state.notification_settings.desktop,
                    "desktop notifications",
                )
                .changed()
            {
                actions.push(Action::SetDesktopNotifications(
                    state.notification_settings.desktop,
                ));
            }
            if ui
                .checkbox(&mut state.notification_settings.dnd, "do not disturb")
                .changed()
            {
                actions.push(Action::SetDoNotDisturb(state.notification_settings.dnd));
            }
            ui.label(
                RichText::new(
                    "dnd and quiet hours suppress in-app alerts as well as desktop popups",
                )
                .size(10.0)
                .color(t.faint),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new("quiet hours (UTC, HH:MM)")
                    .size(12.0)
                    .color(t.muted),
            );
            ui.horizontal(|ui| {
                let start = ui.add(
                    egui::TextEdit::singleline(&mut state.quiet_start)
                        .frame(field_frame(t))
                        .desired_width(64.0)
                        .hint_text("22:00"),
                );
                ui.label(RichText::new("to").size(11.0).color(t.muted));
                let end = ui.add(
                    egui::TextEdit::singleline(&mut state.quiet_end)
                        .frame(field_frame(t))
                        .desired_width(64.0)
                        .hint_text("07:00"),
                );
                if (start.changed() || end.changed()) && state.commit_quiet_hours() {
                    actions.push(Action::SetQuietHours(
                        state.notification_settings.quiet_hours,
                    ));
                }
            });
            ui.label(
                RichText::new("the daemon has no timezone database, so this window is UTC")
                    .size(10.0)
                    .color(t.faint),
            );
            ui.add_space(6.0);
            if let Some(guild_id) = state.selected_guild {
                let muted = state.is_muted_guild(guild_id);
                if ui
                    .button(if muted {
                        "[ unmute this commune ]"
                    } else {
                        "[ mute this commune ]"
                    })
                    .clicked()
                {
                    let muted = !muted;
                    state.set_guild_muted(guild_id, muted);
                    actions.push(Action::SetGuildMuted { guild_id, muted });
                }
            }
            if !state.notification_settings.muted_channels.is_empty() {
                ui.add_space(4.0);
                section_header(ui, "muted channels", t);
                let muted = state.notification_settings.muted_channels.clone();
                for channel_id in muted {
                    let name = state
                        .channel_view(channel_id)
                        .map(|channel| format!("{} {}", channel.kind.glyph(), channel.name))
                        .unwrap_or_else(|| channel_id.short().to_string());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).size(11.0).color(t.muted));
                        if ui.button("[ unmute ]").clicked() {
                            state.set_channel_muted(channel_id, false);
                            actions.push(Action::SetChannelMuted {
                                channel_id,
                                muted: false,
                            });
                        }
                    });
                }
            }
        }
        SettingsTab::Appearance => {
            let mut members = state.show_members;
            if ui.checkbox(&mut members, "member panel").changed() {
                state.show_members = members;
            }
            section_header(ui, "theme", t);
            theme_picker(ui, state, t);
            ui.add_space(4.0);
            ui.label(
                RichText::new("one monospace face, reverse-video selection, brackets over glyphs")
                    .size(10.0)
                    .color(t.faint),
            );
        }
        SettingsTab::Policy => {
            section_header(ui, "policy", t);
            match &state.policy {
                None => {
                    ui.label(
                        RichText::new("not loaded yet; select a commune and reopen this panel")
                            .size(10.0)
                            .color(t.faint),
                    );
                }
                Some(view) => {
                    ui.label(
                        RichText::new(format!(
                            "guild    {} / {}",
                            view.guild.profile.name(),
                            view.guild.topology.name()
                        ))
                        .size(10.0)
                        .color(t.text),
                    );
                    let floor = if floor_is_empty(view) {
                        "none".to_string()
                    } else {
                        "set (see axes)".to_string()
                    };
                    ui.label(
                        RichText::new(format!("client   floor {floor}"))
                            .size(10.0)
                            .color(t.muted),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "{:<16} {:<21} {:<21} {:<21} {}",
                            "axis", "guild", "client floor", "effective", "raised"
                        ))
                        .size(10.0)
                        .color(t.muted),
                    );
                    for (axis, guild, client, effective, raised) in policy_rows(view) {
                        let color = if raised { t.yellow } else { t.text };
                        ui.label(
                            RichText::new(format!(
                                "{:<16} {:<21} {:<21} {:<21} {}",
                                axis,
                                guild,
                                client,
                                effective,
                                if raised { "*" } else { "" }
                            ))
                            .size(10.0)
                            .color(color),
                        );
                    }
                    ui.add_space(4.0);
                    let raised = if view.raised_by_client.is_empty() {
                        "none".to_string()
                    } else {
                        view.raised_by_client.join(", ")
                    };
                    ui.label(
                        RichText::new(format!("raised by client: {raised}"))
                            .size(10.0)
                            .color(t.muted),
                    );
                    ui.label(
                        RichText::new(
                            "view only: policy is not enforced yet",
                        )
                        .size(10.0)
                        .color(t.yellow),
                    );
                }
            }
        }
        SettingsTab::Network => {
            ui.label(
                RichText::new(format!(
                    "daemon {}",
                    state.daemon_version.as_deref().unwrap_or("unknown")
                ))
                .size(11.0)
                .color(t.muted),
            );
            if let Some(status) = &state.status {
                ui.label(
                    RichText::new(format!("data {}", status.data_dir))
                        .size(10.0)
                        .color(t.faint),
                );
            }
            let selected = state.selected_guild;
            let online = selected.is_some_and(|guild| state.is_online(guild));
            section_header(ui, "listen", t);
            ui.add(
                egui::TextEdit::singleline(&mut state.network_listen)
                    .desired_width(300.0)
                    .frame(field_frame(t)),
            );
            section_header(ui, "dial", t);
            ui.add(
                egui::TextEdit::singleline(&mut state.network_dial)
                    .hint_text("optional, for a peer that cannot be discovered")
                    .desired_width(300.0)
                    .frame(field_frame(t)),
            );
            ui.label(
                RichText::new(
                    "space separated addresses; /ip4/0.0.0.0/tcp/0 lets the OS pick a port, and peers on the same LAN also find each other over mDNS",
                )
                .size(10.0)
                .color(t.faint),
            );
            ui.horizontal(|ui| match selected {
                None => {
                    ui.label(
                        RichText::new("create or join a commune before going online")
                            .size(10.0)
                            .color(t.yellow),
                    );
                }
                Some(guild_id) if online => {
                    ui.label(RichText::new("net:online").size(11.0).color(t.green));
                    if ui.button("[ go offline ]").clicked() {
                        actions.push(Action::Disconnect { guild_id });
                    }
                }
                Some(guild_id) => {
                    ui.label(RichText::new("net:offline").size(11.0).color(t.red));
                    if ui.button("[ go online ]").clicked() {
                        actions.push(Action::Connect { guild_id });
                    }
                }
            });
            if let Some(connection) = &state.connection {
                section_header(ui, "listen addresses", t);
                if connection.listen_addresses.is_empty() {
                    ui.label(RichText::new("(none yet)").size(10.0).color(t.faint));
                }
                for address in &connection.listen_addresses {
                    ui.label(RichText::new(address).size(10.0).color(t.muted));
                }
                section_header(ui, "peers", t);
                if connection.peers.is_empty() {
                    ui.label(RichText::new("(none yet)").size(10.0).color(t.faint));
                }
                for peer in &connection.peers {
                    ui.label(
                        RichText::new(format!(
                            "{} {}",
                            if peer.connected { "*" } else { "-" },
                            peer.peer
                        ))
                        .size(10.0)
                        .color(if peer.connected {
                            t.text
                        } else {
                            t.faint
                        }),
                    );
                }
            }
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "relay-only mode and hiding your IP are not implemented; peers dial the addresses above",
                )
                .size(10.0)
                .color(t.yellow),
            );
            ui.horizontal(|ui| {
                if ui.button("[ refresh ]").clicked() {
                    actions.push(Action::Refresh);
                }
                if ui.button("[ shutdown daemon ]").clicked() {
                    actions.push(Action::ShutdownDaemon);
                }
            });
        }
        SettingsTab::About => {
            ui.label(
                RichText::new("ovvc // a terminal for peers")
                    .size(13.0)
                    .color(t.bright),
            );
            ui.label(
                RichText::new(format!(
                    "daemon {}",
                    state.daemon_version.as_deref().unwrap_or("unknown")
                ))
                .size(11.0)
                .color(t.muted),
            );
            ui.add_space(6.0);
            ui.label(
                RichText::new(
                    "forums, media playback and moderation have no backing yet; the UI shows them as placeholders",
                )
                .size(10.0)
                .color(t.faint),
            );
        }
    }
}

fn draw_wizard(
    ctx: &egui::Context,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let Some(step) = state.wizard_step else {
        return;
    };
    let mut open = true;
    egui::Window::new("-- getting started --")
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        .default_width(520.0)
        .show(ctx, |ui| {
            match step {
                WizardStep::Welcome => {
                    ui.label(RichText::new("ovvc").size(22.0).strong().color(t.accent));
                    ui.label(
                        RichText::new("a terminal for peers")
                            .size(12.0)
                            .color(t.faint),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("you hold your own identity")
                            .size(11.0)
                            .color(t.text),
                    );
                    ui.label(
                        RichText::new(
                            "this window sets up a display name and walks through the privacy options before you create or join a commune; the options that have no backing say so",
                        )
                        .size(11.0)
                        .color(t.muted),
                    );
                    ui.add_space(10.0);
                    section_header(ui, "theme", t);
                    theme_picker(ui, state, t);
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if primary_button(ui, "[ begin ]", t).clicked() {
                            state.wizard_step = Some(WizardStep::Profile);
                        }
                        if ui.button("[ skip ]").clicked() {
                            actions.push(Action::FinishWizard);
                        }
                    });
                }
                WizardStep::Profile => {
                    section_header(ui, "profile", t);
                    ui.label(RichText::new("display name").size(12.0).color(t.muted));
                    ui.add(
                        egui::TextEdit::singleline(&mut state.wizard_name).frame(field_frame(t)),
                    );
                    ui.label(
                        RichText::new("the name is stored per commune and shown instead of your key")
                            .size(10.0)
                            .color(t.faint),
                    );
                    if let Some(identity) = state.identity {
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!(
                                "your identity: {}",
                                elide(&identity.to_string(), 24)
                            ))
                            .size(10.0)
                            .color(t.faint),
                        );
                    }
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("[ back ]").clicked() {
                            state.wizard_step = Some(WizardStep::Welcome);
                        }
                        if primary_button(ui, "[ next ]", t).clicked() {
                            state.wizard_step = Some(WizardStep::Privacy);
                        }
                    });
                }
                WizardStep::Privacy => {
                    section_header(ui, "privacy and security", t);
                    ui.checkbox(&mut state.privacy.hide_ip, "hide my IP from peers");
                    ui.label(
                        RichText::new(
                            "no backing yet: the daemon advertises and dials direct addresses",
                        )
                        .size(10.0)
                        .color(t.yellow),
                    );
                    ui.checkbox(&mut state.privacy.relay_only, "relay only");
                    ui.label(
                        RichText::new(
                            "no relay service exists yet and this choice is not saved past this window; the daemon always dials direct",
                        )
                        .size(10.0)
                        .color(t.yellow),
                    );
                    ui.checkbox(
                        &mut state.privacy.discoverable,
                        "let commune members see my presence",
                    );
                    ui.label(
                        RichText::new(
                            "not saved yet: presence is shown to commune members regardless of this box",
                        )
                        .size(10.0)
                        .color(t.faint),
                    );
                    ui.checkbox(
                        &mut state.privacy.telemetry,
                        "send anonymous usage data",
                    );
                    ui.label(
                        RichText::new("ovvc collects no telemetry; this toggle is a placeholder")
                            .size(10.0)
                            .color(t.faint),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("block list: not implemented yet, no one can be blocked from here")
                            .size(10.0)
                            .color(t.faint),
                    );
                    ui.label(
                        RichText::new(
                            "invite policy: invites are bearer codes, so anyone holding one can join",
                        )
                        .size(10.0)
                        .color(t.faint),
                    );
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("[ back ]").clicked() {
                            state.wizard_step = Some(WizardStep::Profile);
                        }
                        if primary_button(ui, "[ next ]", t).clicked() {
                            state.wizard_step = Some(WizardStep::Done);
                        }
                    });
                }
                WizardStep::Done => {
                    section_header(ui, "ready", t);
                    let name = state.wizard_name.trim();
                    ui.label(
                        RichText::new(if name.is_empty() {
                            "no display name set".to_string()
                        } else {
                            format!("display name: {name}")
                        })
                        .size(11.0)
                        .color(t.text),
                    );
                    ui.label(
                        RichText::new(
                            "the name is applied to the first commune you open; you can change it per commune later",
                        )
                        .size(10.0)
                        .color(t.faint),
                    );
                    ui.add_space(10.0);
                    ui.horizontal_wrapped(|ui| {
                        if primary_button(ui, "[ create commune ]", t).clicked() {
                            actions.push(Action::FinishWizard);
                            state.dialog_input.clear();
                            state.dialog = Dialog::CreateGuild;
                        }
                        if ui.button("[ join with an invite ]").clicked() {
                            actions.push(Action::FinishWizard);
                            state.dialog_input.clear();
                            state.dialog = Dialog::Join;
                        }
                        if ui.button("[ finish ]").clicked() {
                            actions.push(Action::FinishWizard);
                        }
                    });
                }
            }
        });
    if !open {
        actions.push(Action::FinishWizard);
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

/// The bundled monospace faces have no emoji glyphs, so the common reactions
/// fall back to their IRC shortcode. Exotic emoji still render as tofu, which
/// is no worse than any other terminal.
fn reaction_label(emoji: &str) -> String {
    match emoji {
        "\u{1f44d}" => "+1".to_string(),
        "\u{1f44e}" => "-1".to_string(),
        "\u{1f602}" => ":joy:".to_string(),
        "\u{1f389}" => ":tada:".to_string(),
        "\u{2764}\u{fe0f}" | "\u{2764}" => "<3".to_string(),
        other => other.to_string(),
    }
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

/// The date part of the transcript's day rules. UTC on purpose: every peer
/// sees the same rule for the same signed timestamp.
fn format_date(timestamp: u64) -> String {
    match time::OffsetDateTime::from_unix_timestamp(timestamp as i64) {
        Ok(time) => format!(
            "{:04}-{:02}-{:02}",
            time.year(),
            u8::from(time.month()),
            time.day()
        ),
        Err(_) => "---- -- --".to_string(),
    }
}

fn day_rule(ui: &mut egui::Ui, day: &str, t: &theme::Palette) {
    ui.add_space(5.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let side = ((ui.available_width() - 96.0) / 2.0).max(6.0);
        let (left, _) = ui.allocate_exact_size(egui::vec2(side, 1.0), Sense::hover());
        ui.painter()
            .hline(left.x_range(), left.center().y, Stroke::new(1.0, t.border));
        ui.label(RichText::new(day).size(t.small).color(t.faint));
        let (right, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
        if right.width() > 2.0 {
            ui.painter().hline(
                right.x_range(),
                right.center().y,
                Stroke::new(1.0, t.border),
            );
        }
    });
    ui.add_space(4.0);
}

fn new_messages_rule(ui: &mut egui::Ui, t: &theme::Palette) {
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.label(RichText::new("new messages").size(t.small).color(t.yellow));
        let (line, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
        if line.width() > 2.0 {
            ui.painter()
                .hline(line.x_range(), line.center().y, Stroke::new(1.0, t.yellow));
        }
    });
    ui.add_space(4.0);
}

/// Present so tests can build a minimal state and a caller can see the full
/// palette in one place. The UI itself uses the installed palette.
pub fn author_color(author: AuthorId) -> Color32 {
    theme::Palette::default().author_color(author.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(transport: &str, rtt_ms: u32, packets_lost: i64, relayed: bool) -> VoiceAudioStats {
        VoiceAudioStats {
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
            transport: transport.to_string(),
            rtt_ms,
            packets_lost,
            relayed,
            e2ee: true,
            epoch: 1,
            e2ee_errors: 0,
        }
    }

    #[test]
    fn alert_styles_separate_a_bug_from_an_operational_warning() {
        let palette = theme::Palette::default();
        let (bug_label, bug_colour) = alert_style(Some(ErrorClass::Bug), &palette);
        assert_eq!(bug_label, "! bug");
        assert_eq!(bug_colour, palette.red);

        let (warning_label, warning_colour) =
            alert_style(Some(ErrorClass::Operational), &palette);
        assert_eq!(warning_label, "! warning");
        assert_eq!(warning_colour, palette.yellow);
        assert_ne!(bug_label, warning_label);

        // Security and user conditions are distinct from both.
        assert_eq!(
            alert_style(Some(ErrorClass::Security), &palette).0,
            "! security"
        );
        assert_eq!(alert_style(Some(ErrorClass::User), &palette).0, "! error");

        assert_eq!(
            alert_message(
                "an impossible state",
                Some(ErrorClass::Bug),
                Some("/tmp/ovvc/daemon.log")
            ),
            "an impossible state (log: /tmp/ovvc/daemon.log)"
        );
        assert_eq!(
            alert_message(
                "peer 3f2a went offline",
                Some(ErrorClass::Operational),
                Some("/tmp/ovvc/daemon.log")
            ),
            "peer 3f2a went offline",
            "only a bug names the log"
        );
    }

    #[test]
    fn the_voice_link_line_shows_transport_quality_and_relay_state() {
        assert_eq!(
            voice_link_line(&stats("webrtc", 35, 12, false)),
            "link: webrtc  rtt=35ms  lost=12  direct"
        );
        assert_eq!(
            voice_link_line(&stats("webrtc", 80, 3, true)),
            "link: webrtc  rtt=80ms  lost=3  relayed"
        );
    }

    #[test]
    fn the_libp2p_fallback_marks_rtp_counters_and_relay_state_unavailable() {
        assert_eq!(
            voice_link_line(&stats("libp2p", 0, 0, false)),
            "link: libp2p  rtt=-  lost=-  relay=unknown"
        );
    }

    #[test]
    fn the_voice_e2ee_line_shows_the_epoch_and_names_a_missing_key() {
        let audio = stats("webrtc", 35, 0, false);
        assert_eq!(voice_e2ee_line(&audio), "e2ee: active  epoch=1");
        assert_eq!(voice_e2ee_error(&audio), None);

        // No keyring, or a peer key that is missing, means no media at all.
        let missing = VoiceAudioStats {
            e2ee: false,
            epoch: 0,
            ..stats("webrtc", 35, 0, false)
        };
        let line = voice_e2ee_line(&missing);
        assert!(line.contains("no media key"), "{line}");
        assert!(line.contains("epoch=0"), "{line}");

        // A keyring exists but one peer has not published a key for this
        // epoch, so the panel names the peer instead of the whole call.
        let peer_missing = VoiceAudioStats {
            e2ee: false,
            epoch: 2,
            ..stats("webrtc", 35, 0, false)
        };
        let line = voice_e2ee_line(&peer_missing);
        assert!(line.contains("a peer has no usable media key"), "{line}");
        assert!(line.contains("epoch=2"), "{line}");

        let failing = VoiceAudioStats {
            e2ee_errors: 3,
            ..audio
        };
        assert_eq!(
            voice_e2ee_error(&failing).as_deref(),
            Some(
                "! e2ee: 3 media frame(s) dropped for a missing key, wrong epoch, replay or failed tag"
            )
        );
    }

    #[test]
    fn a_forwarding_topology_is_labelled_star_with_a_media_caveat() {
        let root = AuthorId([1; 32]);
        let peer = AuthorId([2; 32]);
        let forwarding = ovvc_control::CallTopology::Forwarding {
            root,
            parents: vec![(peer, root)],
        };
        assert_eq!(voice_topology(&ovvc_control::CallTopology::Mesh), "mesh");
        assert_eq!(voice_topology(&forwarding), "star");
        assert!(
            voice_media_line(&forwarding).contains("forwarding pending"),
            "the panel must keep the forwarding caveat"
        );
        assert!(
            voice_media_line(&forwarding).contains("keys all-pairs"),
            "the panel must state the actual keyring"
        );
        assert_eq!(
            voice_media_line(&ovvc_control::CallTopology::Mesh),
            "media mesh  keys all-pairs"
        );
    }
}
