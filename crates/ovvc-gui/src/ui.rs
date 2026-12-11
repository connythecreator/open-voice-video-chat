//! egui rendering. Every interaction is expressed as an [`Action`]; this module
//! never talks to the daemon itself, which is what lets the headless tests run
//! the whole layout without a runtime.
//!
//! The layout follows a terminal rather than a chat app: numbered guild tabs,
//! a monospace transcript with `<author>` prefixes, an input line with a `>`
//! prompt, and a status bar along the bottom. All colours come from the
//! [`theme::Palette`] installed for the context.

use crate::widgets::{
    Tone, bordered_button, bracket_button, field_frame, focus_ring, icon_button, icon_text_button,
    primary_button, row_divider, separator, tooltip,
};
use egui::text::LayoutJob;
use egui::{Align, Align2, Color32, FontFamily, FontId, RichText, Sense, Stroke, TextFormat};
use ovvc_control::{PresenceStatus, VoiceMemberState, VoiceSnapshot, now_ms};
use ovvc_core::{
    AuthorId, ChannelId, ChannelKind, ChannelView, ErrorClass, EventId, GuildId, GuildMeta,
    MAX_PROFILE_ABOUT_BYTES, MAX_PROFILE_LINK_BYTES, MAX_PROFILE_LINKS, MAX_ROLE_NAME_BYTES,
    MAX_ROLE_POSITION, MAX_ROLES_PER_GUILD, Role, RoleId, ThreadView, everyone_role_id,
};
use ovvc_frontend::{Presence, VOICE_CAPACITY, format_date, reaction_label};
use ovvc_ipc::{AudioDeviceDto, PolicyView, SearchHit, VoiceAudioStats};

use crate::markdown;
use crate::metrics as m;
use crate::motion;
use crate::preferences;
use crate::state::{
    Action, AppState, DetailLevel, Dialog, MessageView, PERMISSION_ROWS, PermissionGroup,
    ROLE_WRITE_MISSING, ScreenView, SettingsTab, WizardCommune, WizardStep, permission_summary,
    short_id,
};
use crate::theme;

/// One thing a screen can reveal. The visibility table below is the only place
/// that decides which level shows which detail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DetailItem {
    Identity,
    Avatar,
    Bio,
    Presence,
    Pronouns,
    Connection,
    Theme,
    Notifications,
    QuietHours,
    MemberPanelDefault,
    NetworkAddresses,
    Trust,
    Transport,
    Roles,
    MediaKeys,
    Diagnostics,
    Policy,
}

struct DetailRow {
    item: DetailItem,
    min: DetailLevel,
    /// The word used in the settings tag and in the generated level prose.
    label: &'static str,
}

/// The whole visibility policy in one table. Rows are in prose order, so the
/// settings rail can describe each level without repeating a list.
const DETAIL_ROWS: &[DetailRow] = &[
    DetailRow {
        item: DetailItem::Identity,
        min: DetailLevel::Simple,
        label: "identity",
    },
    DetailRow {
        item: DetailItem::Avatar,
        min: DetailLevel::Simple,
        label: "avatar",
    },
    DetailRow {
        item: DetailItem::Bio,
        min: DetailLevel::Simple,
        label: "bio",
    },
    DetailRow {
        item: DetailItem::Presence,
        min: DetailLevel::Simple,
        label: "presence",
    },
    DetailRow {
        item: DetailItem::Pronouns,
        min: DetailLevel::Advanced,
        label: "pronouns",
    },
    DetailRow {
        item: DetailItem::Connection,
        min: DetailLevel::Advanced,
        label: "connection",
    },
    DetailRow {
        item: DetailItem::Theme,
        min: DetailLevel::Advanced,
        label: "theme",
    },
    DetailRow {
        item: DetailItem::Notifications,
        min: DetailLevel::Advanced,
        label: "notifications",
    },
    DetailRow {
        item: DetailItem::QuietHours,
        min: DetailLevel::Advanced,
        label: "quiet hours",
    },
    DetailRow {
        item: DetailItem::MemberPanelDefault,
        min: DetailLevel::Advanced,
        label: "member panel default",
    },
    DetailRow {
        item: DetailItem::NetworkAddresses,
        min: DetailLevel::Advanced,
        label: "connection",
    },
    DetailRow {
        item: DetailItem::Trust,
        min: DetailLevel::Expert,
        label: "trust",
    },
    DetailRow {
        item: DetailItem::Transport,
        min: DetailLevel::Expert,
        label: "transport",
    },
    DetailRow {
        item: DetailItem::Roles,
        min: DetailLevel::Expert,
        label: "roles",
    },
    DetailRow {
        item: DetailItem::MediaKeys,
        min: DetailLevel::Expert,
        label: "media keys",
    },
    DetailRow {
        item: DetailItem::Diagnostics,
        min: DetailLevel::Expert,
        label: "diagnostics",
    },
    DetailRow {
        item: DetailItem::Policy,
        min: DetailLevel::Expert,
        label: "policy",
    },
];

fn detail_row(item: DetailItem) -> &'static DetailRow {
    DETAIL_ROWS
        .iter()
        .find(|row| row.item == item)
        .expect("every detail item has a visibility row")
}

fn visible(item: DetailItem, level: DetailLevel) -> bool {
    level >= detail_row(item).min
}

fn detail_tag(item: DetailItem) -> &'static str {
    detail_row(item).min.label()
}

/// The list a level reveals, generated from the table. Simple has no prefix;
/// the higher levels show what they add.
fn detail_prose(level: DetailLevel) -> String {
    let mut labels: Vec<&'static str> = Vec::new();
    for row in DETAIL_ROWS.iter().filter(|row| row.min == level) {
        if !labels.contains(&row.label) {
            labels.push(row.label);
        }
    }
    let list = labels.join(", ");
    if level == DetailLevel::Simple {
        list
    } else {
        format!("+ {list}")
    }
}

pub fn draw(ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
    motion::install(ui.ctx(), state.reduced_motion, state.motion_level);
    preferences::install(
        ui.ctx(),
        state.text_scale,
        state.increased_contrast,
        state.density,
    );
    state.ensure_avatars(ui.ctx());
    state.ensure_attachment_previews(ui.ctx());
    let t = theme::palette(ui.ctx());
    // Setup and the full-page utility views own the window: the chat chrome is
    // not drawn underneath them, so no screen has two headers or two homes for
    // the same state.
    if state.wizard_step.is_some() {
        // A full-page view owns the window, so a dialog that was open behind it
        // would be invisible and impossible to close.
        close_underlying_dialogs(state);
        draw_setup_page(ui, state, actions, &t);
        return;
    }
    if state.screen != ScreenView::Chat {
        close_underlying_dialogs(state);
    }
    match state.screen {
        ScreenView::Chat => {}
        ScreenView::Settings => {
            draw_settings_page(ui, state, actions, &t);
            return;
        }
        ScreenView::NetworkMap => {
            draw_network_map_page(ui, state, actions, &t);
            return;
        }
        ScreenView::Diagnostics => {
            draw_diagnostics_page(ui, state, actions, &t);
            return;
        }
    }
    // The direct-message page owns the main window when it is open and not
    // detached. Drawing the commune chrome behind it would give the transcript
    // two homes and leave a second [dms] entry on screen.
    if state.dm.open && !state.dm.detached {
        close_underlying_dialogs(state);
        crate::dm_window::draw(ui, state, actions);
        return;
    }
    draw_top_bar(ui, state, actions, &t);
    draw_alerts(ui, state, &t);
    draw_guild_tabs(ui, state, actions, &t);
    draw_status_bar(ui, state, &t);
    if state.selected_channel.is_some() && state.selected_channel_denied().is_none() {
        draw_composer(ui, state, actions, &t);
    }
    if state.selected_guild.is_some() {
        draw_channel_sidebar(ui, state, actions, &t);
    }
    // The member rail is always present so `[M]` has a home even when the rail
    // is collapsed.
    if state.selected_guild.is_some() {
        draw_member_panel(ui, state, actions, &t);
    }
    draw_central(ui, state, actions, &t);
    let ctx = ui.ctx().clone();
    draw_dialogs(&ctx, state, actions, &t);
}

/// Drop any overlay dialog before a full-page view draws. The overlay is not
/// painted on these screens, so leaving it open would make it invisible and
/// leave a profile target that a late reply could still match.
fn close_underlying_dialogs(state: &mut AppState) {
    if state.dialog != Dialog::None
        || state.profile_author.is_some()
        || state.profile_guild.is_some()
    {
        state.close_profile();
        state.dialog = Dialog::None;
    }
}

// --- chrome ----------------------------------------------------------------

fn draw_top_bar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    egui::Panel::top("top")
        .exact_size(m::TOP_BAR_H)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(m::TOP_BAR_PAD_X, m::TOP_BAR_PAD_Y)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                // The brand keeps its `//` separator at every connection
                // state. It is identity, not daemon state, so it no longer
                // appears and disappears with the socket.
                ui.label(
                    RichText::new("ovvc")
                        .size(m::TYPE_HEADING)
                        .strong()
                        .color(t.accent),
                );
                ui.label(RichText::new("//").size(m::TYPE_SMALL).color(t.faint));
                ui.add_space(6.0);

                // `[members]` and `[config]` have moved into the member rail:
                // `[M]` in its header and `[T]` in the current-user card.
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    // The design order reads `[dms] find: field` left to right.
                    // A right-to-left layout adds the rightmost widget first, so
                    // the field, then the label, then `[dms]`.
                    let search_width = ui.available_width().min(m::SEARCH_W);
                    let response = ui.add_sized(
                        [search_width, m::SEARCH_H],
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
                    ui.label(RichText::new("find:").size(m::TYPE_LABEL).color(t.muted));
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("[dms]").size(m::TYPE_SMALL).color(t.muted),
                            )
                            .frame(false),
                        )
                        .on_hover_text("Open direct messages")
                        .clicked()
                    {
                        actions.push(Action::OpenDmWindow);
                    }
                });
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
                        .size(m::TYPE_SMALL)
                        .strong()
                        .color(colour),
                );
                ui.label(RichText::new(text).size(m::TYPE_SMALL).color(t.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_text_button(ui, "x", "dismiss", "Dismiss this notice", t).clicked() {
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
                if icon_button(ui, "+", "Create a commune", t).clicked() {
                    state.dialog_input.clear();
                    state.dialog = Dialog::CreateGuild;
                }
                if icon_text_button(ui, ">", "join", "Join a commune with an invite", t).clicked() {
                    state.dialog_input.clear();
                    state.dialog = Dialog::Join;
                }
                // Invite is no longer offered under the commune name, but the
                // action remains reachable from the guild tab.
                if state.selected_guild.is_some()
                    && icon_text_button(ui, "i", "invite", "Create an invite for this commune", t)
                        .clicked()
                {
                    state.invite_code.clear();
                    state.dialog_input.clear();
                    state.dialog = Dialog::Invite;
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
    let mut button = egui::Button::new(RichText::new(label).size(m::TYPE_READ).color(color));
    let amount = ui.ctx().animate_bool_with_time(
        egui::Id::unique(("guild_tab", guild.id)),
        selected,
        motion::select_time(ui.ctx()),
    );
    if amount > 0.0 {
        button = button.fill(motion::blend(Color32::TRANSPARENT, t.accent_dim, amount));
    }
    let response = ui.add(button);
    focus_ring(ui, &response, t);
    response
}

fn guild_unread(state: &AppState, guild_id: GuildId) -> usize {
    // The design badges the communes you are *not* reading; the selected tab
    // stays plain. The count comes from the guild total, because the channel
    // map only exists for the selected commune.
    if state.selected_guild == Some(guild_id) {
        return 0;
    }
    state.unread_by_guild.get(&guild_id).copied().unwrap_or(0)
}

fn draw_status_bar(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    egui::Panel::bottom("status")
        .exact_size(m::STATUS_H)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 2)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                // The status line is the single home for global online and peer
                // state. Self identity lives in the current-user card and the
                // daemon version and log path live in diagnostics.
                let facts = connection_facts(state);
                ui.label(
                    RichText::new(facts.net_label())
                        .size(m::TYPE_SMALL)
                        .color(if facts.online { t.green } else { t.red }),
                );
                // `connect_requested` stays set until a listen address arrives,
                // so this is the guild-startup busy state rather than an
                // offline one.
                if state.connect_requested.is_some() {
                    crate::loading::spinner(ui);
                }
                if !state.connected || state.daemon_error.is_some() {
                    separator(ui, t);
                    ui.label(RichText::new("! daemon").size(m::TYPE_SMALL).color(t.red));
                }
                if facts.online {
                    separator(ui, t);
                    ui.label(
                        RichText::new(facts.peer_label())
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    );
                }
                separator(ui, t);
                if let Some(dm) = state.selected_dm() {
                    ui.label(
                        RichText::new(format!("dm:{}", state.dm_name(dm)))
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    );
                } else if let Some(guild) = state.selected_guild_meta() {
                    ui.label(
                        RichText::new(format!("commune:{}", guild.name))
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    );
                } else {
                    ui.label(
                        RichText::new("commune:-")
                            .size(m::TYPE_SMALL)
                            .color(t.faint),
                    );
                }
                separator(ui, t);
                if let Some(channel) = state.selected_channel_meta() {
                    ui.label(
                        RichText::new(format!("{}{}", channel.kind.glyph(), channel.name))
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    );
                } else {
                    ui.label(
                        RichText::new("channel:-")
                            .size(m::TYPE_SMALL)
                            .color(t.faint),
                    );
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if let Some(identity) = state.identity {
                        ui.label(
                            RichText::new(format!("@{}", state.display_name(identity)))
                                .size(m::TYPE_SMALL)
                                .color(t.muted),
                        );
                    }
                });
            });
        });
}

// --- channel sidebar -------------------------------------------------------

fn draw_channel_sidebar(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    egui::Panel::left("channels")
        .exact_size(m::SIDEBAR_W)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(m::SIDEBAR_PAD_X, m::SIDEBAR_PAD_Y)),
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
            // Invite and join no longer sit under the commune name. The guild
            // tabs keep them, and a direct conversation has no membership row.
            ui.add_space(2.0);

            // A channel this account may not view stays out of the sidebar,
            // even when the tree still carries its row. Its unread count is
            // also suppressed in `unread_for`, so the row cannot leak that
            // content exists behind it.
            let channels: Vec<ChannelView> = state
                .channels
                .iter()
                .filter(|channel| state.can_view_channel(channel.id))
                .cloned()
                .collect();
            let categories = state.categories.clone();
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height((ui.available_height() - 96.0).max(80.0))
                .show(ui, |ui| {
                    if channels.is_empty() {
                        ui.label(
                            RichText::new("-- no channels --")
                                .size(m::TYPE_LABEL)
                                .color(t.faint),
                        );
                    }
                    // A thread is reached through its parent message or the
                    // thread list, never as a top-level sidebar channel.
                    for channel in channels
                        .iter()
                        .filter(|channel| channel.parent.is_none())
                        .filter(|channel| channel.kind != ChannelKind::Thread)
                    {
                        if channel_row(ui, state, channel, t).clicked() {
                            actions.push(Action::SelectChannel {
                                guild_id: channel.guild_id,
                                channel_id: channel.id,
                            });
                        }
                    }
                    for category in &categories {
                        // Half the density padding keeps the default 4px gap
                        // above a category header and opens it up when the
                        // density preference is spacious.
                        ui.add_space(preferences::padding(ui.ctx()) * 0.5);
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
                            ui.label(
                                RichText::new("-- empty --")
                                    .size(m::TYPE_SMALL)
                                    .color(t.faint),
                            );
                        }
                    }
                    if state.selected_guild.is_some() && !direct {
                        ui.add_space(4.0);
                        // Wrapped, because the two buttons do not fit on one
                        // line in a narrow sidebar and a clipped `[+ category]`
                        // hides a control that works.
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 4.0;
                            if icon_text_button(ui, "+", "channel", "Create a channel", t).clicked()
                            {
                                state.dialog_input.clear();
                                state.channel_kind = ChannelKind::Text;
                                state.channel_parent = None;
                                state.dialog = Dialog::CreateChannel;
                            }
                            if icon_text_button(ui, "+", "category", "Create a category", t)
                                .clicked()
                            {
                                state.dialog_input.clear();
                                state.dialog = Dialog::CreateCategory;
                            }
                        });
                    }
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
    let row_height = preferences::row_height(ui.ctx());
    let padding = preferences::padding(ui.ctx());
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), Sense::click());
    let amount = ui.ctx().animate_bool_with_time(
        egui::Id::unique(("channel_selected", channel.id)),
        selected,
        motion::select_time(ui.ctx()),
    );
    let hover = if motion::dense_hover(ui.ctx()) {
        ui.ctx().animate_bool_with_time(
            egui::Id::unique(("channel_hover", channel.id)),
            response.hovered(),
            motion::state_time(ui.ctx()),
        )
    } else if response.hovered() {
        1.0
    } else {
        0.0
    };
    let base = motion::blend(Color32::TRANSPARENT, t.hover, hover);
    let fill = motion::blend(base, t.select_bg, amount);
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
        rect.left_center() + egui::vec2(padding, 0.0),
        Align2::LEFT_CENTER,
        format!("{} {}{suffix}", channel.kind.glyph(), channel.name),
        FontId::monospace(m::TYPE_READ),
        color,
    );
    if unread > 0 {
        painter.text(
            rect.right_center() - egui::vec2(padding, 0.0),
            Align2::RIGHT_CENTER,
            format!("[{unread}]"),
            FontId::monospace(m::TYPE_SMALL),
            if selected { t.select_fg } else { t.yellow },
        );
    }
    focus_ring(ui, &response, t);
    response.context_menu(|ui| {
        if icon_text_button(ui, "=", "settings", "Rename, move or mute this channel", t).clicked() {
            state.begin_channel_settings(channel.id);
            ui.close();
        }
    });
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(format!(
            "{} {} ({})",
            channel.kind.glyph(),
            channel.name,
            channel.kind.label()
        ));
        node.set_description("Open this channel");
    });
    response.on_hover_text(format!(
        "{} {} ({})",
        channel.kind.glyph(),
        channel.name,
        channel.kind.label()
    ))
}

fn presence_menu(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let current = state.own_presence;
    let glyph = Presence::from(current).glyph();
    let label = format!("{glyph} {}", Presence::from(current).name());
    ui.menu_button(
        RichText::new(label)
            .size(m::TYPE_SMALL)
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
                    .button(format!(
                        "{marker} {glyph} {}",
                        Presence::from(status).name()
                    ))
                    .clicked()
                {
                    if let Some(guild_id) = state.selected_guild {
                        actions.push(Action::SetPresence { guild_id, status });
                    }
                    ui.close();
                }
            }
        },
    );
}

// --- member panel ----------------------------------------------------------

fn draw_member_panel(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let direct = state.selected_dm().is_some();
    // At a narrow logical viewport — a 760x480 window at 200% text scale is
    // 380 points wide — the fixed 200px rail plus the 216px sidebar would leave
    // no usable transcript. Reuse the rail's existing collapsed strip below a
    // width threshold rather than adding a second responsive layout.
    let narrow = ui.ctx().content_rect().width() < m::SIDEBAR_W + m::MEMBER_W + m::MIN_CENTRAL_W;
    // When the rail is collapsed it stays a narrow strip rather than vanishing,
    // so `[M]` still has a home and the panel can be reopened without another
    // top-bar control.
    let expanded = state.show_members && !narrow;
    let width = if expanded {
        m::MEMBER_W
    } else {
        m::MEMBER_COLLAPSED_W
    };
    egui::Panel::right("members")
        .exact_size(width)
        .resizable(false)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(m::MEMBER_PAD_X, m::MEMBER_PAD_Y)),
        )
        .show(ui, |ui| {
            if !expanded {
                // The expand control is inert at a narrow width because the
                // rail is being auto-collapsed, so do not offer a dead button.
                if !narrow
                    && ui
                        .add(
                            egui::Button::new(
                                RichText::new("[M]").size(m::TYPE_SMALL).color(t.muted),
                            )
                            .frame(false),
                        )
                        .on_hover_text("open the member panel")
                        .clicked()
                {
                    state.show_members = true;
                }
                ui.label(
                    RichText::new(format!("m\n{}", state.members.len()))
                        .size(m::TYPE_MICRO)
                        .color(t.faint),
                );
                return;
            }

            current_user_card(ui, state, actions, t);
            ui.add_space(8.0);

            // The members header owns the roster count and the `[M]` toggle.
            // The old channel-header `// N online` count is gone, so this is
            // the only participant count on the screen.
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                if ui
                    .add(
                        egui::Button::new(RichText::new("[M]").size(m::TYPE_SMALL).color(t.muted))
                            .frame(false),
                    )
                    .on_hover_text("collapse the member panel")
                    .clicked()
                {
                    state.show_members = false;
                }
                let label = if direct {
                    "direct message".to_string()
                } else {
                    format!("members {}", state.members.len())
                };
                section_header(ui, &label, t);
            });

            let row_height = preferences::row_height(ui.ctx());
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .max_height((ui.available_height() - 66.0).max(60.0))
                .show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = preferences::row_gap(ui.ctx());
                    if state.members.is_empty() {
                        ui.label(
                            RichText::new("-- no members --")
                                .size(m::TYPE_SMALL)
                                .color(t.faint),
                        );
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
                        let role_tint = guild_id
                            .and_then(|guild| state.member_role_colour(guild, member.author))
                            .map(|colour| role_colour(colour, t))
                            .unwrap_or(color);
                        let held = guild_id
                            .map(|guild| state.member_roles(guild, member.author))
                            .unwrap_or_default();
                        let name = if state.is_self(member.author) {
                            format!("{} (you)", member.display_name)
                        } else {
                            member.display_name.clone()
                        };
                        let response = ui
                            .horizontal(|ui| {
                                ui.set_min_height(row_height);
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.label(
                                    RichText::new(Presence::from(status).glyph())
                                        .size(m::TYPE_LABEL)
                                        .color(t.presence_color(status)),
                                );
                                let name = ui.add(
                                    egui::Button::new(
                                        RichText::new(name).size(m::TYPE_LABEL).color(role_tint),
                                    )
                                    .frame(false),
                                );
                                // Up to two role chips keep the row one line;
                                // the profile shows every chip and the assign
                                // controls.
                                for role in held.iter().take(2) {
                                    role_swatch(ui, role.colour, 6.0, t);
                                }
                                name
                            })
                            .inner;
                        let roles_note = if held.is_empty() {
                            "open profile".to_string()
                        } else {
                            format!(
                                "open profile · roles: {}",
                                held.iter()
                                    .map(|role| role.name.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            )
                        };
                        let response = tooltip(response, &roles_note, t);
                        focus_ring(ui, &response, t);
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

            // Expert adds exactly one connection block, at the bottom of the
            // rail. It is the single home for trust, key epoch and transport.
            if visible(DetailItem::Trust, state.detail_level) {
                expert_connection_block(ui, state, t);
            }
        });
}

/// The compact identity card at the top of the member rail.
///
/// It owns self identity and self presence only. Connection, security and bio
/// detail live in Settings and in the expert connection block.
fn current_user_card(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let width = ui.available_width().min(m::MEMBER_CARD_W);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 50.0), Sense::hover());
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::ZERO, t.panel);
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        Stroke::new(1.0, t.border),
        egui::StrokeKind::Inside,
    );

    let author = state.identity.unwrap_or(ovvc_core::AuthorId([0; 32]));
    let status = if state.connected {
        state.own_presence
    } else {
        PresenceStatus::Offline
    };

    let avatar_rect = egui::Rect::from_min_size(
        rect.left_top() + egui::vec2(6.0, 5.0),
        egui::vec2(40.0, 40.0),
    );
    let mut avatar_ui = ui.new_child(egui::UiBuilder::new().max_rect(avatar_rect));
    avatar_tile(
        &mut avatar_ui,
        author,
        t.accent,
        status,
        state.avatar_image(author),
        t,
    );

    let text_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 54.0, rect.top() + 5.0),
        egui::pos2(rect.right() - 28.0, rect.bottom() - 4.0),
    );
    let mut text_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(text_rect)
            .layout(egui::Layout::top_down(Align::Min)),
    );
    text_ui.spacing_mut().item_spacing.y = 1.0;
    let name = state
        .identity
        .map(|author| state.display_name(author))
        .unwrap_or_else(|| "offline".to_string());
    text_ui.label(RichText::new(name).size(m::TYPE_LABEL).color(t.bright));
    if state.connect_requested.is_some() {
        text_ui.horizontal(|ui| {
            crate::loading::spinner(ui);
            ui.label(
                RichText::new("connecting")
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
            );
        });
    } else if state.connected {
        presence_menu(&mut text_ui, state, actions, t);
    } else {
        text_ui.label(
            RichText::new(format!(
                "{} {}  ! daemon",
                Presence::from(PresenceStatus::Offline).glyph(),
                Presence::from(PresenceStatus::Offline).name()
            ))
            .size(m::TYPE_MICRO)
            .color(t.red),
        );
    }

    let theme_rect = egui::Rect::from_min_size(
        egui::pos2(rect.right() - 28.0, rect.top() + 3.0),
        egui::vec2(24.0, 16.0),
    );
    let mut theme_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(theme_rect)
            .layout(egui::Layout::left_to_right(Align::Center)),
    );
    if theme_ui
        .add(
            egui::Button::new(RichText::new("[T]").size(m::TYPE_SMALL).color(t.accent))
                .frame(false),
        )
        .on_hover_text("open theme settings")
        .on_hover_text("open theme settings")
        .clicked()
    {
        state.settings_tab = SettingsTab::Preferences;
        state.screen = ScreenView::Settings;
        state.dialog = Dialog::None;
        // Another window or the TUI may have changed a setting since this one
        // attached, so settings opens on the daemon's copy.
        actions.push(Action::RefreshNotificationSettings);
    }
}

/// The one expert block on a chat or DM screen. Voice owns its own block in
/// the call panel instead.
fn expert_connection_block(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    ui.add_space(6.0);
    section_header(ui, "connection", t);
    let facts = connection_facts(state);
    ui.label(
        RichText::new(format!("trust signed · {}", facts.epoch_label()))
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    ui.label(
        RichText::new(format!("transport {}", facts.transport))
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    if let Some(connection) = &state.connection
        && let Some(nat) = &connection.nat
    {
        ui.label(
            RichText::new(format!(
                "nat {} · {} ({} samples)",
                nat.mapping, nat.allocation, nat.observations
            ))
            .size(m::TYPE_MICRO)
            .color(t.muted),
        );
    }
}

/// Draw a section label and a hairline rule that fills the rest of the row.
fn section_header(ui: &mut egui::Ui, title: &str, t: &theme::Palette) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 5.0;
        ui.label(
            RichText::new(title.to_lowercase())
                .size(m::TYPE_SMALL)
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
                .inner_margin(egui::Margin::symmetric(m::CENTRAL_PAD_X, m::CENTRAL_PAD_Y)),
        )
        .show(ui, |ui| {
            let Some(guild_id) = state.selected_guild else {
                onboarding(ui, state, actions, t);
                return;
            };
            if state.selected_channel.is_none() {
                onboarding(ui, state, actions, t);
                return;
            }
            draw_channel_header(ui, state, actions, t);
            section_header(ui, "", t);
            let Some(channel_id) = state.selected_channel else {
                return;
            };
            // A refusal is the state of any channel kind: a hidden voice
            // channel must not draw a call panel it cannot support.
            let retrying = state.history_loading;
            if let Some(refusal) = state.selected_channel_denied().map(str::to_string) {
                draw_channel_denied(ui, actions, guild_id, channel_id, &refusal, retrying, t);
                return;
            }
            if let Some(error) = state.history_error.clone() {
                draw_channel_history_failed(ui, actions, guild_id, channel_id, &error, retrying, t);
                return;
            }
            let selected = state
                .selected_channel_meta()
                .map(|channel| (channel.id, channel.name.clone(), channel.kind));
            if let Some((channel_id, channel_name, kind)) = selected {
                match kind {
                    ChannelKind::Voice => {
                        draw_voice_panel(ui, state, channel_id, &channel_name, actions, t);
                        return;
                    }
                    ChannelKind::Forum => {}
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
                    // Message rows and day rules inherit the density gap so the
                    // transcript breathes with the rest of the list rows.
                    ui.spacing_mut().item_spacing.y = preferences::row_gap(ui.ctx());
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
                            let older = ui.add(
                                egui::Button::new(
                                    RichText::new("[<] load older").size(t.small).color(t.muted),
                                )
                                .frame(false),
                            );
                            if tooltip(older, "Load older messages", t).clicked()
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
                    if state.history_filtered && state.messages.is_empty() && !state.history_loading
                    {
                        ui.add_space(24.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("-- no visible messages on this page --")
                                    .size(t.body)
                                    .color(t.muted),
                            );
                            ui.label(
                                RichText::new(
                                    "the daemon has more events here than this account can see",
                                )
                                .size(t.small)
                                .color(t.faint),
                            );
                        });
                    }
                    if state.history_filtered && !state.messages.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("-- older history is not visible to this account --")
                                    .size(t.small)
                                    .color(t.faint),
                            );
                        });
                    }
                    if state.messages.is_empty() && !state.history_filtered {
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
                        let response = message_row(
                            ui,
                            state,
                            guild_id,
                            state.selected_channel,
                            message,
                            actions,
                            t,
                        );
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

/// A channel the daemon refused to show this account.
///
/// This is not an empty channel: nothing was loaded, so the copy names the
/// refusal and offers the one safe action, asking again after a role change.
/// It never says "no messages" and never shows a spinner.
#[allow(clippy::too_many_arguments)]
fn draw_channel_denied(
    ui: &mut egui::Ui,
    actions: &mut Vec<Action>,
    guild_id: GuildId,
    channel_id: ChannelId,
    refusal: &str,
    retrying: bool,
    t: &theme::Palette,
) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new("-- channel not visible --")
                .size(t.body)
                .color(t.muted),
        );
        ui.label(
            RichText::new("this channel is not visible to this account")
                .size(t.small)
                .color(t.faint),
        );
        ui.add_space(6.0);
        ui.add(egui::Label::new(RichText::new(refusal).size(t.small).color(t.muted)).wrap());
        ui.add_space(4.0);
        ui.label(
            RichText::new("ask a role holder for view channel in this channel")
                .size(t.small)
                .color(t.faint),
        );
        ui.add_space(8.0);
        if icon_text_button(ui, "r", "retry", "Ask the daemon for this channel again", t).clicked()
        {
            actions.push(Action::RetryChannelAccess {
                guild_id,
                channel_id,
            });
        }
        if retrying {
            ui.label(
                RichText::new("-- asking the daemon again --")
                    .size(t.small)
                    .color(t.muted),
            );
        }
    });
}

/// A history load that failed for a reason other than a visibility refusal.
fn draw_channel_history_failed(
    ui: &mut egui::Ui,
    actions: &mut Vec<Action>,
    guild_id: GuildId,
    channel_id: ChannelId,
    error: &str,
    retrying: bool,
    t: &theme::Palette,
) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.label(
            RichText::new("-- could not load this channel --")
                .size(t.body)
                .color(t.muted),
        );
        ui.add_space(4.0);
        ui.add(egui::Label::new(RichText::new(error).size(t.small).color(t.muted)).wrap());
        ui.add_space(8.0);
        if icon_text_button(ui, "r", "retry", "Ask the daemon for this channel again", t).clicked()
        {
            actions.push(Action::RetryChannelAccess {
                guild_id,
                channel_id,
            });
        }
        if retrying {
            ui.label(
                RichText::new("-- asking the daemon again --")
                    .size(t.small)
                    .color(t.muted),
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
        ui.label(RichText::new("ovvc").size(m::TYPE_DISPLAY_LARGE).strong().color(t.accent));
        ui.label(
            RichText::new("a terminal for peers")
                .size(m::TYPE_LABEL)
                .color(t.faint),
        );
        ui.add_space(16.0);
        if !state.connected {
            ui.label(
                RichText::new("starting the local service...")
                    .size(m::TYPE_BODY_READ)
                    .color(t.bright),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "ovvc starts it for you. if this message stays, close the window and open ovvc again.",
                )
                .size(m::TYPE_LABEL)
                .color(t.muted),
            );
            if let Some(error) = &state.daemon_error {
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(error).color(t.red).size(m::TYPE_SMALL)).wrap());
            }
            ui.add_space(10.0);
            if icon_text_button(ui, "r", "retry", "Ask the daemon again", t).clicked() {
                actions.push(Action::Refresh);
            }
        } else if state.guilds.is_empty() {
            ui.label(RichText::new("welcome to ovvc").size(m::TYPE_BODY_READ).color(t.bright));
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "your identity is already on this machine. start a commune of your own, or join a friend who sent you an invite.",
                )
                .size(m::TYPE_LABEL)
                .color(t.muted),
            );
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                if icon_text_button(ui, "+", "start a commune", "Create your own commune", t).clicked() {
                    state.dialog_input.clear();
                    state.dialog = Dialog::CreateGuild;
                }
                if icon_text_button(ui, ">", "join a friend", "Join with an invite code", t).clicked() {
                    state.join_code.clear();
                    state.dialog = Dialog::Join;
                }
            });
        } else if state.selected_dm().is_some() {
            ui.label(
                RichText::new("direct message has no channel yet")
                    .size(m::TYPE_BODY_READ)
                    .color(t.yellow),
            );
            ui.add_space(4.0);
            ui.label(
                RichText::new(
                    "the daemon may still be creating it; retry, or pick another commune",
                )
                .size(m::TYPE_LABEL)
                .color(t.muted),
            );
            ui.add_space(10.0);
            if icon_text_button(ui, "r", "retry", "Ask the daemon again", t).clicked() {
                actions.push(Action::Refresh);
            }
        } else {
            ui.label(RichText::new("pick a commune").size(m::TYPE_BODY_READ).color(t.bright));
        }
    });
}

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
            if tooltip(
                bordered_button(ui, "[x] leave call", t, Tone::Primary),
                "Leave the voice call",
                t,
            )
            .clicked()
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
        let local_video = state
            .identity
            .map(|author| state.voice.local_state(author).video)
            .unwrap_or(false);
        let local_screen = state
            .identity
            .map(|author| state.voice.local_state(author).screen_share)
            .unwrap_or(false);
        if joined_here && let Some(guild_id) = guild_id {
            if voice_flag_button(ui, "camera", local_video, t).clicked() {
                actions.push(Action::ToggleVideo {
                    guild_id,
                    channel_id,
                    source: ovvc_ipc::VideoSourceKind::Camera,
                    on: !local_video,
                });
            }
            if voice_flag_button(ui, "screen", local_screen, t).clicked() {
                actions.push(Action::ToggleVideo {
                    guild_id,
                    channel_id,
                    source: ovvc_ipc::VideoSourceKind::Screen,
                    on: !local_screen,
                });
            }
        }
        ui.label(
            RichText::new(format!("#{channel_name}"))
                .size(m::TYPE_SMALL)
                .color(t.faint),
        );
    });

    #[cfg(feature = "unbacked-ui")]
    if joined_here && voice_flag_button(ui, "share", state.voice.source_picker_open, t).clicked() {
        state.voice.source_picker_open = !state.voice.source_picker_open;
    }

    if joined_here {
        draw_call_stage(ui, state, snapshot.as_ref(), t);
        #[cfg(feature = "unbacked-ui")]
        if state.voice.source_picker_open {
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(ui.available_width(), 120.0), Sense::hover());
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, t.panel);
            ui.painter().rect_stroke(
                rect,
                egui::CornerRadius::ZERO,
                Stroke::new(1.0, t.border),
                egui::StrokeKind::Inside,
            );
            // The design deleted the picker's visible text, so the panel has no
            // replacement copy; the accessible name is the only label.
            ui.ctx().accesskit_node_builder(response.id, |builder| {
                builder.set_label("source picker");
            });
        }
    }

    if !joined_here {
        ui.label(
            RichText::new(
                "not in this call; the flags above are remembered and published when you join",
            )
            .size(m::TYPE_MICRO)
            .color(t.faint),
        );
    } else if push_to_talk {
        ui.label(
            RichText::new("push-to-talk is on: hold F8 to transmit")
                .size(m::TYPE_MICRO)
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

    // The topology note explains the shape; it never restates live counters.
    ui.label(
        RichText::new("1:1 direct · 3+ star hub + backup · mesh above six")
            .size(m::TYPE_MICRO)
            .color(t.faint),
    );

    if joined_here {
        if let Some(audio) = &audio {
            if visible(DetailItem::Roles, state.detail_level) {
                // One expert connection block owns the roles, audio backend,
                // link counters, E2EE epoch and trust. Nothing repeats it in
                // the roster or the status line.
                ui.add_space(3.0);
                section_header(ui, "connection", t);
                ui.label(
                    RichText::new(format!(
                        "{capacity} {} [hub] {hub} [master] {master} [backup] {backup}",
                        voice_topology(&snapshot.topology)
                    ))
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
                );
                ui.label(
                    RichText::new(ovvc_frontend::media_label(
                        &snapshot.topology,
                        snapshot.hub_policy,
                    ))
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
                );
                ui.label(
                    RichText::new(format!(
                        "audio: backend={} peers={} latency={}ms xruns={} profile={} downlink={}",
                        audio.backend,
                        audio.peers,
                        audio.latency_ms,
                        audio.xruns,
                        audio.profile.name(),
                        audio
                            .downlink_profile
                            .map(|profile| profile.name())
                            .unwrap_or("none")
                    ))
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
                );
                let link = voice_link_line(audio);
                let color = transport_colour(audio, t);
                ui.label(RichText::new(link).size(m::TYPE_MICRO).color(color));
                let e2ee = voice_e2ee_line(audio);
                let e2ee_color = if audio.e2ee && audio.epoch > 0 {
                    t.green
                } else {
                    t.red
                };
                ui.label(
                    RichText::new(if audio.e2ee && audio.epoch > 0 {
                        format!("{e2ee} · trust signed")
                    } else {
                        e2ee
                    })
                    .size(m::TYPE_MICRO)
                    .color(e2ee_color),
                );
                let (keys, keys_colour) = if audio.key_confirmed {
                    (
                        format!("keys: {} confirmed", audio.media_key_schedule.name()),
                        t.green,
                    )
                } else {
                    (
                        format!("keys: {} pending", audio.media_key_schedule.name()),
                        t.yellow,
                    )
                };
                ui.label(RichText::new(keys).size(m::TYPE_MICRO).color(keys_colour));
            } else {
                // Simple and advanced keep the call readable without raw
                // transport internals: the link line is the one transport
                // datum they show, and the compact E2EE state stays visible.
                let link = voice_link_line(audio);
                let color = transport_colour(audio, t);
                ui.label(RichText::new(link).size(m::TYPE_MICRO).color(color));
                let active = audio.e2ee && audio.epoch > 0;
                ui.label(
                    RichText::new(if active {
                        "e2ee: active".to_string()
                    } else {
                        voice_e2ee_line(audio)
                    })
                    .size(m::TYPE_MICRO)
                    .color(if active { t.green } else { t.red }),
                );
            }
            // A missing media key or dropped frames is essential state at every
            // level, not an expert detail.
            if let Some(error) = voice_e2ee_error(audio) {
                ui.label(RichText::new(error).size(m::TYPE_MICRO).color(t.red));
            }
        } else if visible(DetailItem::Roles, state.detail_level) {
            ui.add_space(3.0);
            section_header(ui, "connection", t);
            ui.label(
                RichText::new("audio: waiting for the daemon's audio service")
                    .size(m::TYPE_MICRO)
                    .color(t.faint),
            );
        }
        // A failed WebRTC transport still lets the control session run, so the
        // panel has to say why there is no media rather than only that the
        // audio service is waiting.
        if let Some(error) = &state.voice.error {
            ui.label(
                RichText::new(format!("! media: {error}"))
                    .size(m::TYPE_MICRO)
                    .color(t.red),
            );
        }
    }

    ui.add_space(4.0);
    section_header(ui, "members", t);
    for member in &snapshot.members {
        // The roster owns speaking, mute, deaf and PTT only. Hub, master and
        // backup are role detail and live in the expert block.
        let note = voice_markers(member.state);
        let color = if member.state.speaking {
            t.bright
        } else {
            t.text
        };
        let name = state.display_name(member.author);
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("{note:<20}")).size(t.small).color(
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
    let (icon, help) = match label {
        "mute" => ("m", "Mute your microphone"),
        "deafen" => ("d", "Stop hearing the call"),
        "ptt" => ("p", "Push to talk with F8"),
        "camera" => ("v", "Toggle your camera"),
        "screen" => ("s", "Share your screen"),
        _ => ("?", "Toggle this call flag"),
    };
    let text = format!("[{icon}] {label}: {}", if on { "on" } else { "off" });
    let response = ui.add(
        egui::Button::new(RichText::new(text).size(m::TYPE_SMALL).color(if on {
            t.bright
        } else {
            t.muted
        }))
        .frame(false),
    );
    focus_ring(ui, &response, t);
    tooltip(response, help, t)
}

/// Draw the latest decoded camera and screen frames for the local call.
fn preview_texture(
    ui: &mut egui::Ui,
    state: &mut AppState,
    author: ovvc_core::AuthorId,
    source: ovvc_ipc::VideoSourceKind,
) -> Option<egui::TextureHandle> {
    let preview = state.voice.videos.get_mut(&(author, source))?;
    if (preview.texture.is_none() || preview.texture_version != preview.version)
        && let Some(latest) = &preview.latest
        && preview.width > 0
        && preview.height > 0
        && !latest.is_empty()
    {
        let image = egui::ColorImage::from_rgba_unmultiplied(
            [preview.width as usize, preview.height as usize],
            latest,
        );
        if let Some(texture) = &mut preview.texture {
            texture.set(image, egui::TextureOptions::LINEAR);
        } else {
            preview.texture = Some(ui.ctx().load_texture(
                format!("ovvc-video-{}-{:?}", author.short(), source),
                image,
                egui::TextureOptions::LINEAR,
            ));
        }
        preview.texture_version = preview.version;
    }
    preview.texture.clone()
}

pub(crate) fn draw_call_stage(
    ui: &mut egui::Ui,
    state: &mut AppState,
    snapshot: Option<&VoiceSnapshot>,
    t: &theme::Palette,
) {
    let Some(snapshot) = snapshot else {
        return;
    };
    if snapshot.members.is_empty() {
        return;
    }

    if let Some(sharer) = snapshot
        .members
        .iter()
        .find(|member| member.state.screen_share)
    {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("[sharing] {}", state.display_name(sharer.author)))
                    .size(m::TYPE_SMALL)
                    .color(t.cyan),
            );
        });
        let texture = preview_texture(ui, state, sharer.author, ovvc_ipc::VideoSourceKind::Screen);
        egui::Frame::new()
            .fill(t.input)
            .stroke(Stroke::new(1.0, t.border))
            .inner_margin(egui::Margin::symmetric(4, 4))
            .show(ui, |ui| {
                ui.set_min_size(egui::vec2(ui.available_width(), 170.0));
                if let Some(texture) = texture {
                    ui.add(
                        egui::Image::new(&texture)
                            .fit_to_exact_size(egui::vec2(ui.available_width(), 170.0)),
                    );
                }
            });
    }

    ui.add_space(6.0);
    for chunk in snapshot.members.chunks(2) {
        ui.horizontal(|ui| {
            let width = ((ui.available_width() - 8.0) / 2.0).max(80.0);
            for member in chunk {
                let name = state.display_name(member.author);
                let texture = if member.state.video {
                    preview_texture(ui, state, member.author, ovvc_ipc::VideoSourceKind::Camera)
                } else {
                    None
                };
                egui::Frame::new()
                    .fill(t.input)
                    .stroke(Stroke::new(1.0, t.border))
                    .inner_margin(egui::Margin::symmetric(4, 4))
                    .show(ui, |ui| {
                        ui.set_min_size(egui::vec2(width - 8.0, 90.0));
                        if let Some(texture) = texture {
                            ui.add(
                                egui::Image::new(&texture)
                                    .fit_to_exact_size(egui::vec2(width - 12.0, 90.0)),
                            );
                        } else {
                            ui.centered_and_justified(|ui| {
                                let initial = name.chars().next().unwrap_or('?');
                                ui.label(
                                    RichText::new(initial.to_string())
                                        .size(m::TYPE_DISPLAY)
                                        .strong()
                                        .color(t.accent),
                                );
                            });
                        }
                    });
                let mut marks = String::new();
                if member.state.speaking {
                    marks.push_str("[spk] ");
                }
                if state.identity == Some(member.author) {
                    marks.push_str("[you] ");
                }
                marks.push_str(if member.state.video {
                    "[camera on]"
                } else {
                    "[camera off]"
                });
                ui.label(
                    RichText::new(format!("{name} {marks}"))
                        .size(m::TYPE_MICRO)
                        .color(t.muted),
                );
            }
        });
    }

    let strip = snapshot
        .members
        .iter()
        .map(|member| {
            let mark = if member.state.speaking {
                "[spk]"
            } else if member.state.muted {
                "[mute]"
            } else {
                ""
            };
            format!("{mark} {}", state.display_name(member.author))
        })
        .collect::<Vec<_>>()
        .join("  ");
    ui.label(
        RichText::new(format!("participants  {strip}"))
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
}

fn voice_topology(topology: &ovvc_control::CallTopology) -> &'static str {
    match topology {
        ovvc_control::CallTopology::Mesh => "mesh",
        ovvc_control::CallTopology::Star { .. } => "star",
    }
}

/// The media path and connection quality for the VOICE panel. RTT and loss
/// belong to the WebRTC transport, so the libp2p fallback marks them as
/// unavailable rather than showing zeroes that were never measured.
fn voice_link_line(audio: &VoiceAudioStats) -> String {
    match audio.transport.as_str() {
        "webrtc" => {
            let link = if audio.relayed { "relayed" } else { "direct" };
            format!(
                "link: webrtc  rtt={}ms  lost={}  {link}",
                audio.rtt_ms, audio.packets_lost
            )
        }
        // The custom UDP path seals each packet but does not measure RTT,
        // loss or relay state, so it must not invent them.
        "udp" => "link: udp  sealed per packet  rtt=-  lost=-  relay=-".to_string(),
        _ => {
            // The libp2p fallback never measures relay state, so it must not
            // claim the link is direct.
            format!("link: {}  rtt=-  lost=-  relay=unknown", audio.transport)
        }
    }
}

/// The colour for the link line: a measured WebRTC relay is a warning, the
/// two first-class transports are healthy, anything else is a muted fallback.
fn transport_colour(audio: &VoiceAudioStats, t: &theme::Palette) -> Color32 {
    if audio.transport == "webrtc" && audio.relayed {
        t.yellow
    } else if audio.transport == "webrtc" || audio.transport == "udp" {
        t.green
    } else {
        t.muted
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

fn draw_channel_header(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    if let Some(thread_id) = state.open_thread
        && let Some(thread) = state.thread_for(thread_id).cloned()
    {
        draw_thread_header(ui, state, &thread, actions, t);
        return;
    }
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
                    .size(m::TYPE_BODY_READ)
                    .strong()
                    .color(t.bright),
            );
        }
        if let Some(channel) = channel {
            ui.label(
                RichText::new(format!("{} {}", channel.kind.glyph(), channel.name))
                    .size(if direct.is_some() {
                        t.small
                    } else {
                        m::TYPE_BODY_READ
                    })
                    .strong()
                    .color(if direct.is_some() { t.muted } else { t.bright }),
            );
        }
        // The member list owns the participant count. Repeating an online
        // count here made the same datum live in two homes.
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if !state.unread.is_empty()
                && let Some(channel_id) = state.selected_channel
                && state.unread_for(channel_id) > 0
            {
                ui.label(
                    RichText::new(format!("[{} unread]", state.unread_for(channel_id)))
                        .size(m::TYPE_SMALL)
                        .color(t.yellow),
                );
            }
            if let Some(channel_id) = state.selected_channel
                && ui
                    .button(
                        RichText::new("[=] channel")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    )
                    .on_hover_text("rename, move or mute this channel")
                    .clicked()
            {
                state.begin_channel_settings(channel_id);
            }
        });
    });
}

/// The thread panel header: the thread's own name, the parent channel and the
/// message it was opened from, and the control that returns to the parent.
///
/// The transcript and composer below are the ordinary channel ones, so a
/// thread adds a header and a marker rather than a second chat surface.
fn draw_thread_header(
    ui: &mut egui::Ui,
    state: &AppState,
    thread: &ThreadView,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let parent = state
        .channel_view(thread.parent_channel)
        .map(|channel| channel.name.clone())
        .unwrap_or_else(|| short_id(&thread.parent_channel.to_string()));
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("> {}", thread.channel.name))
                    .size(m::TYPE_BODY_READ)
                    .strong()
                    .color(t.bright),
            );
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                let close = icon_text_button(
                    ui,
                    "x",
                    "close",
                    "Close the thread and return to the parent channel",
                    t,
                );
                if close.clicked() {
                    actions.push(Action::SelectChannel {
                        guild_id: thread.channel.guild_id,
                        channel_id: thread.parent_channel,
                    });
                }
            });
        });
        let context = state
            .open_thread_context
            .as_ref()
            .filter(|context| context.thread == thread.channel.id);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(
                RichText::new(format!("in #{parent}"))
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
            let origin = match context {
                Some(context) => match (context.author, context.excerpt.as_deref()) {
                    (Some(author), Some(body)) => format!(
                        "· re <{}>: {}",
                        state.display_name(author),
                        elide(&markdown::plain(body), 80)
                    ),
                    (Some(author), None) => {
                        format!("· re <{}>", state.display_name(author))
                    }
                    (None, _) => {
                        format!("· message {}", short_id(&thread.parent_message.to_string()))
                    }
                },
                None => format!("· message {}", short_id(&thread.parent_message.to_string())),
            };
            ui.label(RichText::new(origin).size(m::TYPE_SMALL).color(t.muted));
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
            ui.spacing_mut().item_spacing.y = preferences::row_gap(ui.ctx());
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
        .map(|channel| {
            if channel.kind == ChannelKind::Thread {
                // A hit inside a thread names the thread and, when known,
                // the parent channel it lives under. Opening it lands in the
                // thread rather than the parent channel.
                match state.thread_for(channel.id) {
                    Some(thread) => {
                        let parent = state
                            .channel_view(thread.parent_channel)
                            .map(|parent| parent.name.clone())
                            .unwrap_or_else(|| short_id(&thread.parent_channel.to_string()));
                        format!("thread {} in #{parent}", channel.name)
                    }
                    None => format!("thread {}", channel.name),
                }
            } else {
                format!("{}{}", channel.kind.glyph(), channel.name)
            }
        })
        .unwrap_or_else(|| "#channel".to_string());
    let preview = markdown::plain(&hit.body);
    let preview = preview.replace('\n', " ");
    let row_height = preferences::row_height(ui.ctx());
    let text = format!("{channel} <{name}>\n  {preview}");
    let response = ui
        .horizontal(|ui| {
            ui.set_min_height(row_height);
            ui.add(
                egui::Button::new(RichText::new(&text).size(m::TYPE_LABEL).color(t.text))
                    .frame(false)
                    .wrap(),
            )
        })
        .inner;
    focus_ring(ui, &response, t);
    if response.clicked()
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

pub(crate) fn message_row(
    ui: &mut egui::Ui,
    state: &AppState,
    guild_id: GuildId,
    channel_id: Option<ChannelId>,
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

    // The row is a focus target before any of its content or controls, so Tab
    // reaches it in visual order and its children keep click priority. Its
    // rect comes from the previous frame, which is stable because the band's
    // space is always reserved.
    let row_top = ui.cursor().top();
    let row_left = ui.cursor().left();
    let previous_row = ui.ctx().data(|data| {
        data.get_temp::<egui::Rect>(message_row_rect_id(message.event_id))
            .unwrap_or(egui::Rect::NOTHING)
    });
    // Never register an inverted rect: `Rect::NOTHING` turns the interaction
    // rect into an infinite one and poisons the scroll area's content size.
    // Before the first row rect exists, a zero-size target at the cursor is
    // enough to keep the id in the focus order for one frame.
    let interaction_rect = if previous_row.is_positive() {
        previous_row
    } else {
        egui::Rect::from_min_size(egui::pos2(row_left, row_top), egui::Vec2::ZERO)
    };
    let row_response = ui.interact(
        interaction_rect,
        message_row_focus_id(message.event_id),
        Sense::click(),
    );

    let response = ui
        .scope(|ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(6.0, 2.0);
                ui.add_space(2.0);
                avatar_tile(
                    ui,
                    message.author,
                    color,
                    presence,
                    state.avatar_image(message.author),
                    t,
                );
                let width = ui.available_width();
                ui.allocate_ui_with_layout(
                    egui::vec2(width, 0.0),
                    egui::Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(width);
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            ui.label(
                                RichText::new(name)
                                    .size(m::TYPE_BODY_READ)
                                    .extra_letter_spacing(0.3)
                                    .color(color),
                            )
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
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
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
                        if !state.dm.open || channel_id != state.dm.channel {
                            thread_marker(ui, state, guild_id, message, actions, t);
                        }
                        // The band's space is always in the layout, visible or
                        // not, so hover or focus can never change the row
                        // height or move the message body.
                        message_control_band(
                            ui,
                            state,
                            guild_id,
                            channel_id,
                            message,
                            actions,
                            t,
                            previous_row,
                            row_top,
                            row_left,
                        );
                        if !message.attachments.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = egui::vec2(4.0, 3.0);
                                for attachment in &message.attachments {
                                    let is_image = attachment.mime.starts_with("image/")
                                        || ["png", "jpg", "jpeg", "webp"].iter().any(|ext| {
                                            attachment
                                                .name
                                                .to_ascii_lowercase()
                                                .ends_with(&format!(".{ext}"))
                                        });
                                    if is_image {
                                        if let Some(texture) =
                                            state.attachment_previews.get(&attachment.hash)
                                        {
                                            let response = ui.add(
                                                egui::Image::new(texture)
                                                    .fit_to_exact_size(egui::vec2(220.0, 140.0))
                                                    .sense(Sense::click()),
                                            );
                                            if response.on_hover_text("open this image").clicked() {
                                                actions.push(Action::OpenAttachment {
                                                    guild_id,
                                                    attachment: attachment.clone(),
                                                });
                                            }
                                            continue;
                                        }
                                        if !state
                                            .attachment_preview_fetching
                                            .contains(&attachment.hash)
                                            && !state
                                                .attachment_preview_invalid
                                                .contains(&attachment.hash)
                                        {
                                            actions.push(Action::LoadAttachmentPreview {
                                                guild_id,
                                                hash: attachment.hash,
                                            });
                                        }
                                    }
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
                                            guild_id,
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
                                            guild_id,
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

    // Remember the full row, including attachments and reactions drawn after
    // the band, so the next frame's hover region is the whole message.
    ui.ctx().data_mut(|data| {
        data.insert_temp(message_row_rect_id(message.event_id), response.rect);
    });

    row_response.context_menu(|ui| {
        if ui.button("[<] reply").clicked() {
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
                        guild_id,
                        target: message.event_id,
                        emoji: emoji.to_string(),
                        mine,
                    });
                    ui.close();
                }
            }
            if is_self && ui.button("[e] edit").clicked() {
                actions.push(Action::BeginEdit {
                    event_id: message.event_id,
                    body: message.body.clone(),
                });
                ui.close();
            }
            if is_self && ui.button("[x] delete").clicked() {
                actions.push(Action::DeleteMessage {
                    guild_id,
                    target: message.event_id,
                });
                ui.close();
            }
        }
    });
    // The row response is the focus target; the band's own response only says
    // whether something inside it was clicked.
    row_response
}

/// The id that makes one transcript row a keyboard focus target.
///
/// Tab reaches it after the previous row, focus reveals its action band, and
/// Shift+F10 opens the same menu as a right click.
pub fn message_row_focus_id(event_id: EventId) -> egui::Id {
    egui::Id::unique(("message_row", event_id))
}

fn message_row_rect_id(event_id: EventId) -> egui::Id {
    egui::Id::unique(("message_row_rect", event_id))
}

fn message_band_ids_id(event_id: EventId) -> egui::Id {
    egui::Id::unique(("message_band_ids", event_id))
}

/// True while one of the band's controls still holds keyboard focus, so Tab
/// travel into the band does not hide the control that was just focused.
fn band_holds_focus(ctx: &egui::Context, event_id: EventId) -> bool {
    let ids = ctx.data(|data| data.get_temp::<Vec<egui::Id>>(message_band_ids_id(event_id)));
    ids.is_some_and(|ids| {
        ctx.memory(|memory| {
            memory
                .focused()
                .is_some_and(|focused| ids.contains(&focused))
        })
    })
}

/// A small square `>>N` marker on a message that already has a thread.
///
/// The marker is content, so it stays visible without hover. Its count is the
/// replies this window knows about, with every known thread counting at least
/// once, and it opens the oldest thread on the message.
fn thread_marker(
    ui: &mut egui::Ui,
    state: &AppState,
    guild_id: GuildId,
    message: &MessageView,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let Some(thread) = state
        .threads_for_message(message.event_id)
        .min_by_key(|thread| thread.channel.created_at)
        .cloned()
    else {
        return;
    };
    let count = state.thread_indicator_count(message.event_id);
    if count == 0 {
        return;
    }
    let text = format!(">>{count}");
    let font = FontId::monospace(m::TYPE_MICRO);
    let galley = ui
        .painter()
        .layout_no_wrap(text.clone(), font, Color32::PLACEHOLDER);
    let padding = egui::vec2(5.0, 2.0);
    let (rect, response) = ui.allocate_exact_size(galley.size() + 2.0 * padding, Sense::click());
    let description = format!("Open thread {} on this message", thread.channel.name);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(text.clone());
        node.set_description(description.clone());
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            response.hovered(),
            motion::state_time(ui.ctx()),
        );
        let fill = motion::blend(t.input, t.hover, hover);
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0, t.border),
            egui::StrokeKind::Inside,
        );
        painter.galley(rect.min + padding, galley, t.cyan);
    }
    focus_ring(ui, &response, t);
    let response = tooltip(response, &description, t);
    if response.clicked() {
        actions.push(Action::OpenThread {
            guild_id,
            thread_id: thread.channel.id,
        });
    }
}

/// The 18 px message control band, revealed by row hover or keyboard focus.
///
/// The strip is allocated on every frame so revealing it never reflows the
/// transcript, but at rest it paints nothing and creates no controls. It is a
/// `hover` fill only — no border — as the approved focused-row frame shows.
/// Reply, react and more share one micro-text row; the menu buttons use a flat
/// `Button` so no submenu arrow changes the band's geometry.
fn message_control_band(
    ui: &mut egui::Ui,
    state: &AppState,
    guild_id: GuildId,
    channel_id: Option<ChannelId>,
    message: &MessageView,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
    previous_row: egui::Rect,
    row_top: f32,
    row_left: f32,
) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, m::MESSAGE_BAND_H), Sense::hover());
    // The previous frame's rect covers the whole message, including the
    // attachments and reactions drawn after this band.
    let row_rect = if previous_row.is_positive() {
        previous_row
    } else {
        egui::Rect::from_min_max(
            egui::pos2(row_left, row_top),
            egui::pos2(rect.right(), rect.bottom()),
        )
    };
    let row_id = message_row_focus_id(message.event_id);
    let hovered = ui.ctx().rect_contains_pointer(ui.layer_id(), row_rect);
    let focused = ui.memory(|memory| memory.has_focus(row_id));
    if !(hovered || focused || band_holds_focus(ui.ctx(), message.event_id)) {
        return;
    }
    if focused && ui.input(|input| input.key_pressed(egui::Key::F10) && input.modifiers.shift) {
        // The gate's Shift+F10 path opens the row's menu without a pointer.
        egui::Popup::open_id(ui.ctx(), row_id.with("popup"));
    }

    ui.painter()
        .rect_filled(rect, egui::CornerRadius::ZERO, t.hover);

    let inner = rect.shrink2(egui::vec2(6.0, 0.0));
    let mut band = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(inner)
            .layout(egui::Layout::left_to_right(Align::Center)),
    );
    band.spacing_mut().item_spacing.x = 8.0;
    let mut control_ids = Vec::new();

    if !message.deleted {
        let reply = icon_text_button(&mut band, "<", "reply", "Reply to this message", t);
        control_ids.push(reply.id);
        if reply.clicked() {
            actions.push(Action::Reply {
                event_id: message.event_id,
            });
        }
    }

    if !message.deleted
        && channel_id.is_some()
        && (!state.dm.open || channel_id != state.dm.channel)
    {
        let channel = channel_id.expect("checked above");
        let unavailable = state.create_thread_unavailable(guild_id, channel);
        let reason = unavailable
            .clone()
            .unwrap_or_else(|| "Start a thread on this message".to_string());
        let response = role_action_named(
            &mut band,
            "[>] thread",
            "Create a thread on this message",
            unavailable.is_none(),
            &reason,
            t,
        );
        control_ids.push(response.id);
        if response.clicked() {
            actions.push(Action::BeginCreateThread {
                guild_id,
                parent_channel: channel,
                parent_message: message.event_id,
            });
        }
    }

    if !message.deleted {
        let react = egui::Button::new(
            RichText::new("[+] react")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        )
        .frame(false);
        let (response, _) =
            egui::containers::menu::MenuButton::from_button(react).ui(&mut band, |ui| {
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
                            guild_id,
                            target: message.event_id,
                            emoji: emoji.to_string(),
                            mine,
                        });
                        ui.close();
                    }
                }
            });
        control_ids.push(response.id);
        tooltip(response, "Add a reaction", t);
    }

    let more = egui::Button::new(RichText::new("[=] more").size(m::TYPE_SMALL).color(t.muted))
        .frame(false);
    let (response, _) = egui::containers::menu::MenuButton::from_button(more).ui(&mut band, |ui| {
        if !message.deleted && ui.button("[<] reply").clicked() {
            actions.push(Action::Reply {
                event_id: message.event_id,
            });
            ui.close();
        }
        if state.is_self(message.author) && !message.deleted {
            if ui.button("[e] edit").clicked() {
                actions.push(Action::BeginEdit {
                    event_id: message.event_id,
                    body: message.body.clone(),
                });
                ui.close();
            }
            if ui.button("[x] delete").clicked() {
                actions.push(Action::DeleteMessage {
                    guild_id,
                    target: message.event_id,
                });
                ui.close();
            }
        }
        if ui.button("[c] copy id").clicked() {
            ui.ctx().copy_text(message.event_id.to_string());
            ui.close();
        }
        if !message.deleted && ui.button("[c] copy text").clicked() {
            // Copy the message as it was written, before Markdown rendering.
            ui.ctx().copy_text(message.body.clone());
            ui.close();
        }
    });
    control_ids.push(response.id);
    tooltip(response, "More actions for this message", t);

    // Remember this frame's controls so a control that still holds keyboard
    // focus keeps the band visible after the row loses focus.
    ui.ctx().data_mut(|data| {
        data.insert_temp(message_band_ids_id(message.event_id), control_ids);
    });
}

/// A small deterministic identicon. The pattern is mirrored left to right so
/// it reads as a tag rather than noise, and the author colour keeps the same
/// person recognisable across channels.
pub(crate) fn avatar_tile(
    ui: &mut egui::Ui,
    author: AuthorId,
    color: Color32,
    presence: PresenceStatus,
    image: Option<&egui::TextureHandle>,
    t: &theme::Palette,
) -> egui::Response {
    let size = t.avatar;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    ui.ctx().accesskit_node_builder(response.id, |builder| {
        builder.set_label(format!("avatar {}", author.short()));
        builder.set_bounds(egui::accesskit::Rect {
            x0: rect.min.x as f64,
            y0: rect.min.y as f64,
            x1: rect.max.x as f64,
            y1: rect.max.y as f64,
        });
    });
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

    if let Some(image) = image {
        let source = image.size_vec2();
        let side = source.x.min(source.y).max(1.0);
        let u = ((source.x - side) / 2.0) / source.x.max(1.0);
        let v = ((source.y - side) / 2.0) / source.y.max(1.0);
        let uv = egui::Rect::from_min_max(egui::pos2(u, v), egui::pos2(1.0 - u, 1.0 - v));
        painter.image(image.id(), rect.shrink(1.0), uv, egui::Color32::WHITE);
    } else {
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
    response.on_hover_text(format!("{} [{}]", author, Presence::from(presence).glyph()))
}

/// Fifteen bits of stable noise from an author id, one per identicon cell in
/// the left three columns of a five-cell-wide tile.
fn identicon(seed: &[u8]) -> [bool; 15] {
    let mut hash = ovvc_theme::author_hash(seed);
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
                .inner_margin(egui::Margin::symmetric(m::COMPOSER_PAD_X, m::COMPOSER_PAD_Y)),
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
                let pulse = motion::pulse(ui.ctx());
                ui.label(
                    RichText::new(text)
                        .size(m::TYPE_SMALL)
                        .color(motion::blend(t.faint, t.muted, pulse)),
                );
            }

            if let Some((_, author, body)) = state.reply_to.clone() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "| re <{}>: {}",
                            state.display_name(author),
                            elide(&markdown::plain(&body), 70)
                        ))
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                    );
                    if icon_button(ui, "x", "Cancel the reply", t).clicked() {
                        state.reply_to = None;
                    }
                });
            }
            if let Some((_, body)) = state.editing.clone() {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("| edit: {}", elide(&body, 70)))
                            .size(m::TYPE_SMALL)
                            .color(t.yellow),
                    );
                    if icon_button(ui, "x", "Cancel the edit", t).clicked() {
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
                        .size(m::TYPE_SMALL)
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
                                .size(m::TYPE_SMALL)
                                .color(t.cyan),
                        );
                        if icon_button(ui, "x", "Remove this file", t).clicked() {
                            actions.push(Action::ClearStagedAttachment { index });
                        }
                    }
                });
            }

            ui.horizontal(|ui| {
                if icon_text_button(
                    ui,
                    "a",
                    "attach",
                    "Choose a file to send with the next message",
                    t,
                )
                .clicked()
                {
                    actions.push(Action::PickAttachment);
                }
            });

            ui.horizontal(|ui| {
                ui.label(RichText::new(">").size(m::TYPE_HEADING).strong().color(t.accent));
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
                let clicked = tooltip(
                    bordered_button(ui, "[>] send", t, Tone::Primary),
                    "Send the message",
                    t,
                )
                .clicked();
                if send || clicked {
                    submit_composer(state, actions);
                }
            });
            ui.label(
                RichText::new("enter: send   shift+enter: newline")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        });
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
        // The chips stay until the daemon confirms the post. The application
        // allocates the send id and records the in-flight files, so the
        // composer only states the intent.
        actions.push(Action::SendRichMessage {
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
        Dialog::CreateThread => "create thread",
        Dialog::ChannelSettings => "channel settings",
        Dialog::Join => "join commune",
        Dialog::Invite => "invite",
        Dialog::Profile => "profile",
        Dialog::None => return,
    };
    let mut open = true;
    egui::Window::new(format!("-- {title} --"))
        .fade_in(true)
        .open(&mut open)
        .collapsible(false)
        .resizable(false)
        // The dialog is centred in the window rather than pinned to the
        // top-left of the viewport.
        .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
        .default_width(match state.dialog {
            Dialog::Profile => 460.0,
            _ => 420.0,
        })
        .show(ctx, |ui| {
            match state.dialog {
                Dialog::CreateGuild => {
                    ui.label(RichText::new("commune name").size(m::TYPE_LABEL).color(t.muted));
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
                    ui.label(RichText::new("channel name").size(m::TYPE_LABEL).color(t.muted));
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
                }
                Dialog::CreateCategory => {
                    ui.label(RichText::new("category name").size(m::TYPE_LABEL).color(t.muted));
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
                Dialog::CreateThread => {
                    let Some((parent_channel, parent_message)) = state.thread_parent else {
                        ui.label(
                            RichText::new("no message is selected for a thread")
                                .size(m::TYPE_SMALL)
                                .color(t.muted),
                        );
                        return;
                    };
                    let parent = state
                        .channel_view(parent_channel)
                        .map(|channel| channel.name.clone())
                        .unwrap_or_else(|| short_id(&parent_channel.to_string()));
                    ui.label(
                        RichText::new(format!("thread under #{parent}"))
                            .size(m::TYPE_LABEL)
                            .color(t.muted),
                    );
                    let name_label =
                        ui.label(RichText::new("thread name").size(m::TYPE_LABEL).color(t.muted));
                    let response = ui
                        .add(
                            egui::TextEdit::singleline(&mut state.dialog_input)
                                .frame(field_frame(t))
                                .hint_text("thread name"),
                        )
                        .labelled_by(name_label.id);
                    ui.add_space(4.0);
                    if primary_button(ui, "[ create ]", t).clicked()
                        || (response.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                    {
                        let name = state.dialog_input.trim().to_string();
                        if !name.is_empty()
                            && let Some(guild_id) = state.selected_guild
                        {
                            actions.push(Action::CreateThread {
                                guild_id,
                                parent_channel,
                                parent_message,
                                name,
                            });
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
                        .size(m::TYPE_LABEL)
                        .color(t.bright),
                    );
                    ui.label(
                        RichText::new(format!("identity {}", channel.id))
                            .size(m::TYPE_MICRO)
                            .color(t.faint),
                    );
                    ui.separator();
                    ui.label(RichText::new("name").size(m::TYPE_LABEL).color(t.muted));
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
                        if icon_text_button(ui, "x", "close", "Close this window", t).clicked() {
                            state.dialog = Dialog::None;
                        }
                    });
                }
                Dialog::Join => {
                    ui.label(
                        RichText::new(
                            "paste the invite your friend sent, then press [ join ]. the code is the whole invitation.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.text),
                    );
                    ui.add(
                        egui::TextEdit::multiline(&mut state.join_code)
                            .frame(field_frame(t))
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text("paste an invite code"),
                    );
                    if primary_button(ui, "[ join ]", t).clicked() {
                        let code = state.join_code.trim().to_string();
                        if !code.is_empty() {
                            actions.push(Action::JoinGuild { code });
                        }
                    }
                    ui.label(
                        RichText::new(
                            "your friend's commune must be online while you join. after that, this machine remembers the commune and brings it back online next launch.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                }
                Dialog::Invite => {
                    let can_invite = state
                        .selected_guild
                        .is_some_and(|guild| state.can_invite(guild));
                    let addresses = state.invite_addresses();
                    ui.label(
                        RichText::new(
                            "this code is the whole invitation. send it to your friend, then have them open ovvc, choose [ join a friend ] in setup, paste it, and press [ join ].",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.text),
                    );
                    ui.add_space(4.0);
                    if state.invite_code.is_empty() {
                        ui.label(
                            RichText::new(
                                "ovvc puts one of these addresses into the code. your friend's app dials the first one it can reach.",
                            )
                            .size(m::TYPE_MICRO)
                            .color(t.muted),
                        );
                        if !can_invite {
                            ui.label(
                                RichText::new(
                                    "take the commune online from settings > network first, then come back. a wildcard or loopback address is not put into an invite.",
                                )
                                .size(m::TYPE_MICRO)
                                .color(t.yellow),
                            );
                        } else if addresses.is_empty() {
                            ui.label(
                                RichText::new(
                                    "no shareable address yet: wait a moment for the daemon to report a listener, or set the public invite address in settings > network.",
                                )
                                .size(m::TYPE_MICRO)
                                .color(t.yellow),
                            );
                        }
                        if !addresses.is_empty() {
                            for address in &addresses {
                                ui.label(
                                    RichText::new(format!("  {address}"))
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                        }
                        ui.add_space(4.0);
                        let create = ui.add_enabled(
                            can_invite,
                            egui::Button::new(
                                RichText::new("[i] create invite").size(m::TYPE_LABEL).color(
                                    if can_invite { t.select_fg } else { t.faint },
                                ),
                            )
                            .fill(if can_invite { t.select_bg } else { t.panel }),
                        );
                        if create.clicked()
                            && let Some(guild_id) = state.selected_guild
                        {
                            actions.push(Action::CreateInvite { guild_id });
                        }
                        ui.label(
                            RichText::new(
                                "same network: a local address is enough. different networks: forward the listen port on the router and set the public invite address in settings > network.",
                            )
                            .size(m::TYPE_SMALL)
                            .color(t.faint),
                        );
                    } else {
                        let response = ui.add(
                            egui::TextEdit::multiline(&mut state.invite_code)
                                .frame(field_frame(t))
                                .desired_rows(3)
                                .desired_width(f32::INFINITY),
                        );
                        ui.ctx().accesskit_node_builder(response.id, |builder| {
                            builder.set_label("invite code");
                        });
                        ui.horizontal(|ui| {
                            if icon_text_button(ui, "c", "copy", "Copy the invite code", t).clicked() {
                                ui.ctx().copy_text(state.invite_code.clone());
                            }
                            if icon_text_button(ui, "+", "create another", "Create a fresh invite", t).clicked()
                                && can_invite
                                && let Some(guild_id) = state.selected_guild
                            {
                                actions.push(Action::CreateInvite { guild_id });
                            }
                        });
                        ui.label(
                            RichText::new(
                                "the commune must stay online while your friend joins. the code is a bearer code: anyone holding it can join.",
                            )
                            .size(m::TYPE_SMALL)
                            .color(t.faint),
                        );
                    }
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        if bracket_button(ui, "close", t).clicked() {
                            state.dialog = Dialog::None;
                        }
                        if icon_text_button(
                            ui,
                            ">",
                            "join a friend instead",
                            "Close this and paste an invite",
                            t,
                        )
                        .clicked()
                        {
                            state.join_code.clear();
                            state.dialog = Dialog::Join;
                        }
                    });
                }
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
        ui.label(RichText::new("kind").size(m::TYPE_SMALL).color(t.muted));
        #[allow(unused_mut)]
        let mut kinds = vec![
            ChannelKind::Text,
            ChannelKind::Announcement,
            ChannelKind::Voice,
        ];
        #[cfg(feature = "unbacked-ui")]
        kinds.push(ChannelKind::Forum);
        for kind in kinds {
            let mut button = egui::Button::new(
                RichText::new(format!("[{} {}]", kind.glyph(), kind.label()))
                    .size(m::TYPE_SMALL)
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
        ui.label(RichText::new("category").size(m::TYPE_SMALL).color(t.muted));
        egui::ComboBox::from_id_salt("category-picker")
            .selected_text(RichText::new(format!("-- {current} --")).size(m::TYPE_SMALL))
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

/// The name a picker shows before the daemon has answered.
///
/// The daemon's own default is `default`, so an empty unset name must not make
/// the picker look like it has no device at all.
fn current_audio_device(name: &str) -> &str {
    if name.is_empty() { "default" } else { name }
}

/// One capture or playback picker, returning the device the person clicked.
///
/// `default` is always offered because it follows the desktop sound server and
/// is valid even when enumeration returns nothing.
fn audio_device_picker(
    ui: &mut egui::Ui,
    id_salt: &str,
    accessible_name: &str,
    current: &str,
    devices: &[AudioDeviceDto],
    input: bool,
) -> Option<String> {
    let mut chosen = None;
    let selected_text = if current == "default" {
        "default (system)"
    } else {
        current
    };
    let response = egui::ComboBox::from_id_salt(id_salt)
        .selected_text(RichText::new(selected_text).size(m::TYPE_SMALL))
        .width(240.0)
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(current == "default", "default (system)")
                .clicked()
            {
                chosen = Some("default".to_string());
            }
            for device in devices
                .iter()
                .filter(|device| if input { device.input } else { device.output })
            {
                let selected = current == device.name;
                let text = if device.description.is_empty() {
                    device.name.clone()
                } else {
                    format!("{}  {}", device.name, device.description)
                };
                if ui.selectable_label(selected, text).clicked() {
                    chosen = Some(device.name.clone());
                }
            }
        });
    // The row label above the picker is a separate text node, so name the
    // combo box itself for screen readers and the accessibility check.
    response.response.accessible_name(accessible_name);
    chosen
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
                    .size(m::TYPE_SMALL)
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
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    ui.label(
        RichText::new(format!(
            "saved to {}",
            theme::theme_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "the built-in palette".to_string())
        ))
        .size(m::TYPE_MICRO)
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
                .size(m::TYPE_LABEL)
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
    let name_tint = state
        .profile_guild
        .and_then(|guild| state.member_role_colour(guild, author))
        .map(|colour| role_colour(colour, t))
        .unwrap_or(if is_self { t.accent } else { t.bright });
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(if is_self {
                format!("{name} (you)")
            } else {
                name
            })
            .size(m::TYPE_BODY_READ)
            .strong()
            .color(name_tint),
        );
        ui.label(
            RichText::new(format!("id {}", short_id(&author.to_string())))
                .size(m::TYPE_MICRO)
                .color(t.faint),
        );
    });

    // Role chips. The top role's colour is the name accent above; each chip is
    // the role's own colour with a revoke control only when this actor may
    // manage that role. Assigning is the matching list below.
    if let Some(guild_id) = state.profile_guild {
        // Assignment controls follow the same capability gate as the roles
        // tab: an older daemon has no write op, so the chips are display-only.
        let writable = state.can_write_roles();
        let held = state.member_roles(guild_id, author);
        let held_ids: Vec<RoleId> = held.iter().map(|role| role.id).collect();
        let revocable: Vec<(Role, bool)> = held
            .iter()
            .map(|role| (role.clone(), state.can_manage_role_id(guild_id, role)))
            .collect();
        let assignable: Vec<Role> = state
            .assignable_roles(guild_id)
            .into_iter()
            .filter(|role| !held_ids.contains(&role.id))
            .collect();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new("roles")
                    .size(m::SETTINGS_METADATA)
                    .color(t.muted),
            );
            if revocable.is_empty() {
                ui.label(
                    RichText::new("-- none beyond @everyone --")
                        .size(m::SETTINGS_RAIL_LABEL)
                        .color(t.faint),
                );
            }
            for (role, manageable) in &revocable {
                role_swatch(ui, role.colour, 8.0, t);
                ui.label(
                    RichText::new(&role.name)
                        .size(m::SETTINGS_RAIL_LABEL)
                        .color(role_colour(role.colour, t)),
                );
                if *manageable && writable {
                    let revoke = role_action_named(
                        ui,
                        "[-]",
                        &format!("revoke {}", role.name),
                        true,
                        &format!("Revoke {} from this member", role.name),
                        t,
                    );
                    if revoke.clicked() {
                        actions.push(Action::RevokeRole {
                            guild_id,
                            role_id: role.id,
                            target: author,
                        });
                    }
                }
            }
        });
        if writable && !assignable.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.label(
                    RichText::new("assign")
                        .size(m::SETTINGS_METADATA)
                        .color(t.muted),
                );
                for role in &assignable {
                    let assign = role_action(
                        ui,
                        &format!("[+] {}", role.name),
                        true,
                        &format!("Assign {} to this member", role.name),
                        t,
                    );
                    if assign.clicked() {
                        actions.push(Action::AssignRole {
                            guild_id,
                            role_id: role.id,
                            target: author,
                        });
                    }
                }
            });
        }
    }

    if let Some(profile) = &profile {
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new(format!("joined {}", format_date(profile.joined_at)))
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
            );
            ui.label(
                RichText::new(format!("messages {}", profile.message_count))
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
            );
            if profile.last_activity > 0 {
                ui.label(
                    RichText::new(format!(
                        "last activity {} {}",
                        format_date(profile.last_activity),
                        format_time(profile.last_activity)
                    ))
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
                );
            } else {
                ui.label(
                    RichText::new("last activity never")
                        .size(m::TYPE_MICRO)
                        .color(t.faint),
                );
            }
        });
        if profile.updated_at == 0 {
            ui.label(
                RichText::new("this profile has never been published")
                    .size(m::TYPE_MICRO)
                    .color(t.faint),
            );
        }
    } else if state.profile_loading || state.profile_stale {
        ui.horizontal(|ui| {
            crate::loading::spinner(ui);
            ui.label(
                RichText::new("-- loading profile --")
                    .size(m::TYPE_LABEL)
                    .color(t.muted),
            );
        });
    } else {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("-- profile unavailable --")
                    .size(m::TYPE_LABEL)
                    .color(t.yellow),
            );
            if icon_text_button(ui, "r", "retry", "Try again", t).clicked() {
                state.profile_stale = true;
            }
        });
    }

    ui.separator();

    if state.profile_editing {
        ui.label(RichText::new("about").size(m::TYPE_LABEL).color(t.muted));
        ui.add(
            egui::TextEdit::multiline(&mut state.profile_about)
                .frame(field_frame(t))
                .desired_rows(4)
                .desired_width(f32::INFINITY)
                .hint_text("a short introduction"),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("pronouns").size(m::TYPE_LABEL).color(t.muted));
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
                .size(m::TYPE_LABEL)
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
            .size(m::TYPE_MICRO)
            .color(t.faint),
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let saving = state.profile_saving;
            let save = if saving {
                ui.add_enabled(
                    false,
                    egui::Button::new(
                        RichText::new("[~] saving...")
                            .size(m::TYPE_LABEL)
                            .color(t.muted),
                    ),
                )
            } else {
                primary_button(ui, "[ save ]", t)
            };
            if save.clicked() {
                match state.profile_save_request() {
                    Ok(action) => actions.push(action),
                    // The daemon validates again; this first pass keeps a
                    // half-typed field from ever leaving the window.
                    Err(problem) => state.error = Some(problem),
                }
            }
            if icon_text_button(ui, "x", "cancel", "Cancel and close", t).clicked() {
                state.cancel_profile_edit();
            }
        });
        return;
    }

    if let Some(profile) = &profile {
        section_header(ui, "about", t);
        if profile.about.trim().is_empty() {
            ui.label(
                RichText::new("(no about)")
                    .size(m::TYPE_LABEL)
                    .color(t.faint),
            );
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
            ui.label(RichText::new("pronouns").size(m::TYPE_SMALL).color(t.muted));
            ui.label(
                RichText::new(if profile.pronouns.trim().is_empty() {
                    "(none)".to_string()
                } else {
                    profile.pronouns.clone()
                })
                .size(m::TYPE_SMALL)
                .color(t.bright),
            );
        });
        section_header(ui, "links", t);
        if profile.links.is_empty() {
            ui.label(RichText::new("(none)").size(m::TYPE_SMALL).color(t.faint));
        } else {
            // This frontend has no link-opening helper, so links are shown as
            // text instead of shelling out to a browser.
            for link in &profile.links {
                ui.add(
                    egui::Label::new(
                        RichText::new(link.clone())
                            .size(m::TYPE_SMALL)
                            .color(t.cyan),
                    )
                    .wrap(),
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
                        RichText::new("[e] edit profile")
                            .size(m::TYPE_LABEL)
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
                        egui::Button::new(
                            RichText::new(label).size(m::TYPE_LABEL).color(if opening {
                                t.muted
                            } else {
                                t.bright
                            }),
                        ),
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
        if icon_text_button(ui, "x", "close", "Close this window", t).clicked() {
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

// --- full-page views -------------------------------------------------------

/// A 34 px page header with a close control. The app top bar is not drawn
/// underneath a full-page view, so each page owns its own header.
fn page_header(
    ui: &mut egui::Ui,
    id: &str,
    title: &str,
    close_label: &str,
    t: &theme::Palette,
) -> bool {
    let mut close = false;
    egui::Panel::top(egui::Id::unique(id))
        .exact_size(m::TOP_BAR_H)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(m::TOP_BAR_PAD_X, m::TOP_BAR_PAD_Y)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.label(
                    RichText::new(title)
                        .size(m::TYPE_HEADING)
                        .strong()
                        .color(t.bright),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(close_label)
                                    .size(m::TYPE_SMALL)
                                    .color(t.muted),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        });
    close
}

fn settings_label(
    ui: &mut egui::Ui,
    label: &str,
    tag: Option<&str>,
    t: &theme::Palette,
) -> egui::Response {
    ui.add_space(preferences::padding(ui.ctx()));
    ui.horizontal(|ui| {
        ui.set_min_height(preferences::row_height(ui.ctx()));
        let response = ui.label(RichText::new(label).size(m::SETTINGS_NAME).color(t.text));
        if let Some(tag) = tag {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(tag).size(m::SETTINGS_METADATA).color(t.faint));
            });
        }
        response
    })
    .inner
}

fn settings_value(ui: &mut egui::Ui, value: &str, t: &theme::Palette) {
    ui.label(RichText::new(value).size(m::SETTINGS_DESC).color(t.text));
}

/// Change the global level and persist it. Only a real change pushes an
/// action, so a click that lands on the current level does not write a file.
fn set_detail_level(state: &AppState, actions: &mut Vec<Action>, level: DetailLevel) {
    if state.detail_level == level {
        return;
    }
    actions.push(Action::SetDetailLevel(level));
}

/// The horizontal detail slider. It is a global control, not a per-tab
/// setting, and it keeps its three labels and square thumb at every width.
fn detail_slider(
    ui: &mut egui::Ui,
    state: &AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let width = ui.available_width().min(300.0);
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 30.0), Sense::click_and_drag());
    let track_y = rect.top() + 8.0;
    let half = m::SLIDER_TRACK / 2.0;
    let left = rect.left() + 4.0;
    let right = rect.right() - 4.0;
    let current = state.detail_level.index();
    let fraction = ui.ctx().animate_value_with_time(
        ui.scope_id().with("detail_slider_thumb"),
        current as f32 / 2.0,
        motion::select_time(ui.ctx()),
    );
    let thumb_x = left + (right - left) * fraction;

    let painter = ui.painter();
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(left, track_y - half),
            egui::pos2(right, track_y + half),
        ),
        egui::CornerRadius::ZERO,
        t.border,
    );
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(left, track_y - half),
            egui::pos2(thumb_x, track_y + half),
        ),
        egui::CornerRadius::ZERO,
        t.accent,
    );
    for index in 0..3 {
        let x = left + (right - left) * (index as f32 / 2.0);
        painter.rect_filled(
            egui::Rect::from_center_size(egui::pos2(x, track_y), egui::vec2(2.0, 8.0)),
            egui::CornerRadius::ZERO,
            if index as usize <= current {
                t.accent
            } else {
                t.border
            },
        );
    }
    painter.rect_filled(
        egui::Rect::from_center_size(
            egui::pos2(thumb_x, track_y),
            egui::vec2(m::SLIDER_ACTIVE, 12.0),
        ),
        egui::CornerRadius::ZERO,
        t.accent,
    );
    for (index, level) in DetailLevel::ALL.iter().enumerate() {
        let x = left + (right - left) * (index as f32 / 2.0);
        painter.text(
            egui::pos2(x, rect.bottom()),
            if index == 0 {
                Align2::LEFT_BOTTOM
            } else if index == 2 {
                Align2::RIGHT_BOTTOM
            } else {
                Align2::CENTER_BOTTOM
            },
            level.label(),
            FontId::monospace(m::SLIDER_LABEL),
            if *level == state.detail_level {
                t.bright
            } else {
                t.faint
            },
        );
    }
    let focus = ui.ctx().animate_bool_with_time(
        response.id.with("focus"),
        response.has_focus(),
        motion::state_time(ui.ctx()),
    );
    if focus > 0.01 {
        painter.rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(m::SLIDER_FOCUS, motion::alpha(t.accent, focus)),
            egui::StrokeKind::Inside,
        );
    }

    response.widget_info(|| {
        egui::WidgetInfo::slider(
            true,
            state.detail_level.index() as f64,
            "detail level slider",
        )
    });
    if response.clicked() {
        response.request_focus();
    }
    if (response.clicked() || response.dragged())
        && let Some(pos) = response.interact_pointer_pos()
    {
        let fraction = ((pos.x - left) / (right - left)).clamp(0.0, 1.0);
        let index = (fraction * 2.0).round() as usize;
        set_detail_level(state, actions, DetailLevel::from_index(index));
    }
    if response.has_focus() {
        let (left_key, right_key) = ui.input(|input| {
            (
                input.key_pressed(egui::Key::ArrowLeft),
                input.key_pressed(egui::Key::ArrowRight),
            )
        });
        if left_key {
            set_detail_level(
                state,
                actions,
                DetailLevel::from_index(current.saturating_sub(1)),
            );
        }
        if right_key {
            set_detail_level(
                state,
                actions,
                DetailLevel::from_index((current + 1).min(2)),
            );
        }
    }
    response.on_hover_text("detail level (global): simple, advanced, expert");
}

fn level_rail(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
    width: f32,
) {
    ui.vertical(|ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        ui.label(
            RichText::new("detail level (global)")
                .size(m::SETTINGS_RAIL_HEADING)
                .strong()
                .color(t.bright),
        );
        detail_slider(ui, state, actions, t);
        ui.add_space(10.0);
        for level in DetailLevel::ALL {
            ui.label(
                RichText::new(format!("{:<10} {}", level.label(), detail_prose(level)))
                    .size(m::SETTINGS_RAIL_LABEL)
                    .color(if state.detail_level == level {
                        t.bright
                    } else {
                        t.faint
                    }),
            );
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "the level changes which detail is visible globally, as opposed to changing its values.",
            )
            .size(m::SETTINGS_RAIL_LABEL)
            .color(t.muted),
        );
        ui.label(
            RichText::new(
                "simple and advanced keep the clean detail; expert adds one connection block per screen. the level persists.",
            )
            .size(m::TYPE_MICRO)
            .color(t.muted),
        );
        ui.add_space(8.0);
        section_header(ui, "keyboard", t);
        ui.label(
            RichText::new(
                "tab / shift+tab move focus\nleft / right change tab\nenter opens the focused tab, esc closes",
            )
            .size(m::SETTINGS_KEYBOARD)
            .color(t.muted),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!(
                "at {} tab / {} level",
                state.settings_tab.label(),
                state.detail_level.label()
            ))
            .size(m::SETTINGS_METADATA)
            .color(t.faint),
        );
    });
}

fn presence_buttons(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for status in [
            PresenceStatus::Online,
            PresenceStatus::Away,
            PresenceStatus::DoNotDisturb,
            PresenceStatus::Offline,
        ] {
            let selected = status == state.own_presence;
            let label = format!(
                "{} {}",
                Presence::from(status).glyph(),
                Presence::from(status).name()
            );
            let mut button =
                egui::Button::new(RichText::new(label).size(m::TYPE_SMALL).color(if selected {
                    t.select_fg
                } else {
                    t.muted
                }));
            if selected {
                button = button.fill(t.select_bg);
            }
            let response = tooltip(
                ui.add(button),
                &format!("Set presence to {}", Presence::from(status).name()),
                t,
            );
            focus_ring(ui, &response, t);
            if response.clicked()
                && let Some(guild_id) = state.selected_guild
            {
                actions.push(Action::SetPresence { guild_id, status });
            }
        }
    });
}

fn e2ee_epoch(state: &AppState) -> Option<u32> {
    state
        .voice
        .snapshots
        .values()
        .map(|snapshot| snapshot.key_epoch)
        .chain(state.voice.audio.as_ref().map(|audio| audio.epoch))
        .max()
        .filter(|epoch| *epoch > 0)
}

/// The connection facts every screen draws. One source keeps the status bar,
/// the settings summary, the map and diagnostics using the same words.
struct ConnectionFacts {
    online: bool,
    peers: usize,
    transport: &'static str,
    epoch: Option<u32>,
}

impl ConnectionFacts {
    fn net_label(&self) -> &'static str {
        if self.online {
            "net:online"
        } else {
            "net:offline"
        }
    }

    fn peer_label(&self) -> String {
        match self.peers {
            0 => "waiting for peers".to_string(),
            1 => "1 peer".to_string(),
            peers => format!("{peers} peers"),
        }
    }

    fn epoch_label(&self) -> String {
        match self.epoch {
            Some(epoch) => format!("e2ee epoch {epoch}"),
            None => "e2ee epoch -".to_string(),
        }
    }

    fn summary(&self) -> String {
        format!(
            "{} · {} · {} · {}",
            self.net_label(),
            self.peer_label(),
            self.transport,
            self.epoch_label()
        )
    }
}

fn connection_facts(state: &AppState) -> ConnectionFacts {
    let online = state.connected
        && state
            .selected_guild
            .is_some_and(|guild| state.is_online(guild));
    let transport = match &state.connection {
        Some(connection) if connection.connected && !connection.peers.is_empty() => "direct",
        Some(connection) if connection.connected => "connected",
        _ => "-",
    };
    ConnectionFacts {
        online,
        peers: state.online_peers(),
        transport,
        epoch: e2ee_epoch(state),
    }
}

fn connection_summary(state: &AppState) -> String {
    connection_facts(state).summary()
}

fn notifications_rows(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let mut desktop = state.notification_settings.desktop;
    if ui.checkbox(&mut desktop, "desktop notifications").changed() {
        actions.push(Action::SetDesktopNotifications(desktop));
    }
    let mut dnd = state.notification_settings.dnd;
    if ui.checkbox(&mut dnd, "do not disturb").changed() {
        actions.push(Action::SetDoNotDisturb(dnd));
    }
    ui.label(
        RichText::new("dnd and quiet hours suppress in-app alerts as well as desktop popups")
            .size(m::TYPE_SMALL)
            .color(t.faint),
    );
    ui.horizontal(|ui| {
        let start = ui.add(
            egui::TextEdit::singleline(&mut state.quiet_start)
                .frame(field_frame(t))
                .desired_width(64.0)
                .hint_text("22:00"),
        );
        ui.label(RichText::new("to").size(m::TYPE_SMALL).color(t.muted));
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
        RichText::new("quiet hours are UTC; the daemon has no timezone database")
            .size(m::TYPE_SMALL)
            .color(t.faint),
    );
}

// --- roles settings tab ----------------------------------------------------

/// A role colour as the theme would draw it. `0` means "no colour", which is
/// the default for `@everyone` and a fresh role.
fn role_colour(colour: u32, t: &theme::Palette) -> Color32 {
    if colour == 0 {
        t.border
    } else {
        Color32::from_rgb(
            ((colour >> 16) & 0xff) as u8,
            ((colour >> 8) & 0xff) as u8,
            (colour & 0xff) as u8,
        )
    }
}

/// The colours the role editor offers, all from theme tokens. A role colour is
/// data, so a stored value is drawn as itself; the picker never invents a hue.
fn role_colour_choices(t: &theme::Palette) -> [(&'static str, u32); 8] {
    let rgb = |colour: Color32| {
        let [r, g, b, _] = colour.to_array();
        ((r as u32) << 16) | ((g as u32) << 8) | b as u32
    };
    [
        ("none", 0),
        ("accent", rgb(t.accent)),
        ("red", rgb(t.red)),
        ("yellow", rgb(t.yellow)),
        ("green", rgb(t.green)),
        ("cyan", rgb(t.cyan)),
        ("magenta", rgb(t.magenta)),
        ("blue", rgb(t.blue)),
    ]
}

/// A small square colour swatch, 8 by 8 at the list and 14 by 14 when pickable.
fn role_swatch(ui: &mut egui::Ui, colour: u32, size: f32, t: &theme::Palette) -> egui::Rect {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(size, size), Sense::hover());
    ui.painter()
        .rect_filled(rect, egui::CornerRadius::ZERO, role_colour(colour, t));
    if colour == 0 {
        ui.painter().rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0, t.border),
            egui::StrokeKind::Inside,
        );
    }
    rect
}

/// A terminal action that can be refused before it is sent.
///
/// The disabled form keeps its label at `muted`, is not focusable, carries the
/// reason in its AccessKit description and shows it in the tooltip. It never
/// pretends the action is available.
fn role_action(
    ui: &mut egui::Ui,
    label: &str,
    enabled: bool,
    reason: &str,
    t: &theme::Palette,
) -> egui::Response {
    role_action_named(ui, label, label, enabled, reason, t)
}

/// [`role_action`] with a different accessible name from the visible glyph.
/// A chip's `[-]` is readable in context, but a screen reader needs the word.
fn role_action_named(
    ui: &mut egui::Ui,
    label: &str,
    name: &str,
    enabled: bool,
    reason: &str,
    t: &theme::Palette,
) -> egui::Response {
    let font = FontId::monospace(m::TYPE_SMALL);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let padding = egui::vec2(5.0, 2.0);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(galley.size() + 2.0 * padding, sense);
    let response = response.on_hover_ui(|ui| {
        egui::Frame::new()
            .fill(t.panel)
            .stroke(Stroke::new(1.0, t.border))
            .inner_margin(egui::Margin::symmetric(6, 3))
            .show(ui, |ui| {
                ui.label(RichText::new(reason).size(m::TYPE_MICRO).color(t.text));
            });
    });
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(name.to_string());
        node.set_description(reason.to_string());
        if !enabled {
            node.set_disabled();
        }
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            enabled && response.hovered(),
            motion::state_time(ui.ctx()),
        );
        let (fill, colour) = if !enabled {
            (Color32::TRANSPARENT, t.muted)
        } else if response.is_pointer_button_down_on() {
            (t.select_bg, t.select_fg)
        } else {
            (
                motion::blend(Color32::TRANSPARENT, t.hover, hover),
                t.bright,
            )
        };
        let painter = ui.painter();
        painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
        painter.galley(rect.min + padding, galley, colour);
    }
    if enabled {
        focus_ring(ui, &response, t);
    }
    response
}

/// One permission check row. The label names the bit, the tooltip explains a
/// disabled state, and the AccessKit node is a checkbox so assistive
/// technology reads on/off rather than a painted square.
fn permission_toggle(
    ui: &mut egui::Ui,
    row: &crate::state::PermissionRow,
    on: bool,
    enabled: bool,
    reason: &str,
    t: &theme::Palette,
) -> egui::Response {
    let height = preferences::row_height(ui.ctx()).max(m::INTERACT_H);
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let response = tooltip(response, reason, t);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::CheckBox);
        node.set_label(format!("toggle {}", row.name));
        node.set_description(reason.to_string());
        if on {
            node.set_toggled(egui::accesskit::Toggled::True);
        } else {
            node.set_toggled(egui::accesskit::Toggled::False);
        }
        if !enabled {
            node.set_disabled();
        }
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            enabled && response.hovered(),
            motion::state_time(ui.ctx()),
        );
        let fill = motion::blend(Color32::TRANSPARENT, t.hover, hover);
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, fill);
        let mark = if on { "[x]" } else { "[ ]" };
        let colour = if !enabled {
            t.muted
        } else if on {
            t.accent
        } else {
            t.text
        };
        ui.painter().text(
            rect.left_center() + egui::vec2(0.0, 0.0),
            Align2::LEFT_CENTER,
            format!("{mark} {}", row.label),
            FontId::monospace(m::TYPE_SMALL),
            colour,
        );
        if !enabled {
            ui.painter().text(
                rect.right_center(),
                Align2::RIGHT_CENTER,
                "unavailable",
                FontId::monospace(m::TYPE_MICRO),
                t.muted,
            );
        }
    }
    if enabled {
        focus_ring(ui, &response, t);
    }
    response
}

/// One of the three override states for a bit: allow, deny or neutral.
fn override_tri(
    ui: &mut egui::Ui,
    glyph: &str,
    label: &str,
    selected: bool,
    enabled: bool,
    reason: &str,
    t: &theme::Palette,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(m::INTERACT_W, m::INTERACT_H),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let response = tooltip(response, reason, t);
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(label.to_string());
        node.set_description(reason.to_string());
        if selected {
            node.set_toggled(egui::accesskit::Toggled::True);
        }
        if !enabled {
            node.set_disabled();
        }
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            enabled && response.hovered(),
            motion::state_time(ui.ctx()),
        );
        let fill = if selected {
            t.select_bg
        } else {
            motion::blend(Color32::TRANSPARENT, t.hover, hover)
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, fill);
        ui.painter().rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0, if selected { t.accent } else { t.border }),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            glyph,
            FontId::monospace(m::TYPE_SMALL),
            if !enabled {
                t.muted
            } else if selected {
                t.select_fg
            } else {
                t.bright
            },
        );
    }
    if enabled {
        focus_ring(ui, &response, t);
    }
    response
}

/// Why a permission cannot be edited, phrased for the tooltip. `None` means it
/// can be edited.
fn permission_unavailable(
    role: &Role,
    row: &crate::state::PermissionRow,
    manageable: bool,
    actor_bits: u64,
    guild_id: GuildId,
) -> Option<String> {
    if row.reserved {
        return Some(format!(
            "{} is reserved: no write path reads it yet, so granting it changes nothing",
            row.name
        ));
    }
    if !manageable {
        let everyone = everyone_role_id(guild_id);
        if role.id == everyone {
            return Some(
                "only the founder can change @everyone; it is not a manageable row".to_string(),
            );
        }
        return Some(
            "requires MANAGE_ROLES and a role ranked strictly below yours whose bits you already hold"
                .to_string(),
        );
    }
    if actor_bits & row.bit == 0 && role.permissions & row.bit == 0 {
        return Some(format!(
            "you cannot grant {} because you do not hold it yourself",
            row.name
        ));
    }
    None
}

/// The role list, the selected-role editor, the channel override matrix and the
/// read-only audit list. Every write is an [`Action`]; this function never
/// mutates role rows.
fn roles_tab(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let Some(guild_id) = state.selected_guild else {
        ui.label(
            RichText::new("select a commune before editing roles")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
        return;
    };
    if let Some(note) = state.roles.note.clone() {
        ui.label(RichText::new(note).size(m::TYPE_SMALL).color(t.yellow));
        ui.add_space(4.0);
    }
    if state.roles.loading {
        ui.horizontal(|ui| {
            crate::loading::spinner(ui);
            ui.label(
                RichText::new("reading the commune log for roles and the audit trail")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        });
        ui.add_space(8.0);
    }

    let actor = state.identity;
    let founder = state.founder(guild_id);
    let actor_bits = state.role_bits(guild_id);
    let manage_roles = state.can_manage_roles(guild_id);
    // `CAP_ROLE_WRITE` is the daemon's own statement that `Op::RoleWrite`
    // exists. Without it the tab stays a read-only view: no control may offer
    // a write an older daemon would refuse as an unknown op.
    let writable = state.can_write_roles();
    if !writable {
        ui.label(
            RichText::new(
                "read-only: this daemon does not advertise role-write, so role changes cannot be saved from here",
            )
            .size(m::TYPE_SMALL)
            .color(t.yellow),
        );
        ui.add_space(4.0);
    }
    let everyone_id = everyone_role_id(guild_id);

    // 1. role list --------------------------------------------------------
    section_header(ui, "roles", t);
    let roles = state.roles.sorted();
    // Open on a real row instead of an unexplained empty editor. The selection
    // is presentation state; it sends nothing.
    let valid_selection = state
        .roles
        .selected_role
        .filter(|role_id| *role_id == everyone_id || state.roles.role(*role_id).is_some());
    let default_role = roles
        .iter()
        .find(|role| state.can_manage_role_id(guild_id, role))
        .map(|role| role.id)
        .or_else(|| roles.first().map(|role| role.id))
        .unwrap_or(everyone_id);
    let selection = valid_selection.or(Some(default_role));
    if state.roles.selected_role != selection {
        state.roles.selected_role = selection;
        state.roles.delete_confirm = None;
        state.roles.rename_to = selection
            .map(|role_id| state.roles.role_name(guild_id, role_id))
            .unwrap_or_default();
    }
    if roles.is_empty() {
        ui.label(
            RichText::new("-- no roles beyond @everyone --")
                .size(m::TYPE_SMALL)
                .color(t.faint),
        );
    }
    for role in &roles {
        let selected = state.roles.selected_role == Some(role.id);
        let manageable = state.can_manage_role_id(guild_id, role);
        let summary = permission_summary(role.permissions);
        let response = ui
            .horizontal(|ui| {
                ui.set_min_height(preferences::row_height(ui.ctx()));
                ui.spacing_mut().item_spacing.x = 6.0;
                role_swatch(ui, role.colour, 8.0, t);
                let button = egui::Button::new(
                    RichText::new(elide(&role.name, 22))
                        .size(m::SETTINGS_NAME)
                        .color(if selected { t.bright } else { t.text }),
                )
                .frame(false);
                let response = ui.add(button);
                // The visible label may be elided for a long name;
                // assistive technology still gets the whole name.
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, role.name.clone())
                });
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(elide(&summary, 26))
                            .size(m::SETTINGS_DESC)
                            .color(t.muted),
                    );
                    ui.label(
                        RichText::new(format!("p{:03}", role.position))
                            .size(m::SETTINGS_METADATA)
                            .color(t.faint),
                    );
                });
                response
            })
            .inner;
        let response = tooltip(
            response,
            &format!(
                "{} · {} · {}",
                role.name,
                summary,
                if !writable {
                    "read-only"
                } else if manageable {
                    "editable"
                } else {
                    "above your rank or not yours to edit"
                }
            ),
            t,
        );
        focus_ring(ui, &response, t);
        if response.clicked() {
            state.roles.selected_role = Some(role.id);
            state.roles.rename_to = role.name.clone();
            state.roles.delete_confirm = None;
        }
        row_divider(ui, t);
    }
    // `@everyone` is shown, is never deletable, and is editable only by the
    // founder. Its position is zero by definition.
    let everyone = state.roles.everyone(guild_id);
    let everyone_selected = state.roles.selected_role == Some(everyone_id);
    let everyone_response = ui
        .horizontal(|ui| {
            ui.set_min_height(preferences::row_height(ui.ctx()));
            ui.spacing_mut().item_spacing.x = 6.0;
            role_swatch(ui, everyone.colour, 8.0, t);
            let response = ui.add(
                egui::Button::new(
                    RichText::new("@everyone")
                        .size(m::SETTINGS_NAME)
                        .color(if everyone_selected { t.bright } else { t.text }),
                )
                .frame(false),
            );
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(permission_summary(everyone.permissions))
                        .size(m::SETTINGS_DESC)
                        .color(t.muted),
                );
                ui.label(
                    RichText::new("p000")
                        .size(m::SETTINGS_METADATA)
                        .color(t.faint),
                );
            });
            response
        })
        .inner;
    let everyone_response = tooltip(
        everyone_response,
        "@everyone: the implicit base role every member holds; it cannot be deleted or assigned",
        t,
    );
    focus_ring(ui, &everyone_response, t);
    if everyone_response.clicked() {
        state.roles.selected_role = Some(everyone_id);
        state.roles.rename_to = everyone.name.clone();
        state.roles.delete_confirm = None;
    }
    row_divider(ui, t);

    // 2. create ----------------------------------------------------------
    ui.add_space(m::SETTINGS_HEADING_GAP);
    settings_label(ui, "create role", Some("manage roles"), t);
    let next_position = roles
        .iter()
        .map(|role| role.position)
        .max()
        .unwrap_or(0)
        .saturating_add(1)
        .min(MAX_ROLE_POSITION);
    let can_create = actor.is_some()
        && state.roles.roles.len() < MAX_ROLES_PER_GUILD
        && state.roles.can_create(
            guild_id,
            founder,
            actor.unwrap_or(AuthorId([0; 32])),
            actor_bits,
            next_position,
            0,
        );
    let name_empty = state.roles.draft_name.trim().is_empty();
    let name_too_long = state.roles.draft_name.trim().len() > MAX_ROLE_NAME_BYTES;
    let create_problem = if !writable {
        Some(ROLE_WRITE_MISSING)
    } else if state.roles.roles.len() >= MAX_ROLES_PER_GUILD {
        Some("the commune already has the maximum of 250 roles")
    } else if !can_create {
        Some(if manage_roles {
            "you cannot create a role at or above your own rank"
        } else {
            "creating roles requires MANAGE_ROLES"
        })
    } else if name_empty {
        Some("enter a role name first")
    } else if name_too_long {
        Some("role names are at most 64 bytes")
    } else {
        None
    };
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add_enabled(
            can_create,
            egui::TextEdit::singleline(&mut state.roles.draft_name)
                .frame(field_frame(t))
                .desired_width(180.0)
                .hint_text("role name"),
        );
        for (label, colour) in role_colour_choices(t) {
            let selected = state.roles.draft_colour == colour;
            let response = role_picker_swatch(ui, label, colour, selected, can_create, t);
            if response.clicked() {
                state.roles.draft_colour = colour;
            }
        }
        let create = role_action(
            ui,
            "[+] create role",
            create_problem.is_none(),
            create_problem.unwrap_or("Create this role at the bottom of the hierarchy"),
            t,
        );
        if create.clicked() {
            actions.push(Action::CreateRole {
                guild_id,
                name: state.roles.draft_name.trim().to_string(),
                colour: state.roles.draft_colour,
                position: next_position,
                permissions: 0,
            });
        }
    });

    // 3. selected role editor --------------------------------------------
    ui.add_space(m::SETTINGS_HEADING_GAP);
    let selected = state.roles.selected_role.and_then(|role_id| {
        if role_id == everyone_id {
            Some(everyone.clone())
        } else {
            state.roles.role(role_id).cloned()
        }
    });
    let Some(role) = selected else {
        ui.label(
            RichText::new("select a role above to edit its name, colour and permissions")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
        roles_audit(ui, state, guild_id, t);
        return;
    };
    let manageable = state.can_manage_role_id(guild_id, &role);
    let editable = writable && manageable;
    section_header(ui, &format!("selected role · {}", role.name), t);
    ui.label(
        RichText::new(format!(
            "position {:03} · {} · id {}{}",
            role.position,
            permission_summary(role.permissions),
            short_id(&role.id.to_string()),
            if role.hoist {
                " · hoisted (read-only)"
            } else {
                ""
            }
        ))
        .size(m::SETTINGS_METADATA)
        .color(t.faint),
    );
    ui.add_space(m::SETTINGS_NAME_DESC_GAP);

    // Rename.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let reason = if !writable {
            ROLE_WRITE_MISSING
        } else if manageable {
            "Save a new name for this role"
        } else {
            "requires MANAGE_ROLES and a role ranked strictly below yours"
        };
        ui.add_enabled(
            editable,
            egui::TextEdit::singleline(&mut state.roles.rename_to)
                .frame(field_frame(t))
                .desired_width(180.0)
                .hint_text("role name"),
        );
        let rename = role_action(ui, "[ok] save name", editable, reason, t);
        if rename.clicked() {
            let name = state.roles.rename_to.trim().to_string();
            if !name.is_empty() && name.len() <= MAX_ROLE_NAME_BYTES {
                actions.push(Action::UpdateRole {
                    guild_id,
                    role_id: role.id,
                    name,
                    colour: role.colour,
                    position: role.position,
                    permissions: role.permissions,
                });
            } else if name.is_empty() {
                state.error = Some("a role name cannot be empty".to_string());
            } else {
                state.error = Some("role names are at most 64 bytes".to_string());
            }
        }
    });

    // Recolour.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(
            RichText::new("colour")
                .size(m::SETTINGS_DESC)
                .color(t.muted),
        );
        for (label, colour) in role_colour_choices(t) {
            let selected = role.colour == colour;
            let reason = if !writable {
                ROLE_WRITE_MISSING.to_string()
            } else if manageable {
                format!("Set the role colour to {label}")
            } else {
                "requires MANAGE_ROLES and a role ranked strictly below yours".to_string()
            };
            let response = role_picker_swatch(ui, label, colour, selected, editable, t);
            let response = tooltip(response, &reason, t);
            if response.clicked() {
                actions.push(Action::UpdateRole {
                    guild_id,
                    role_id: role.id,
                    name: role.name.clone(),
                    colour,
                    position: role.position,
                    permissions: role.permissions,
                });
            }
        }
    });

    // Reorder, delete. `@everyone` has no delete and no move: its position is
    // the hierarchy floor.
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let is_everyone = role.id == everyone_id;
        let can_move = editable && !is_everyone;
        let up = role_action(
            ui,
            "[^] up",
            can_move && role.position < MAX_ROLE_POSITION,
            if can_move {
                "Move this role one position higher"
            } else if !writable {
                ROLE_WRITE_MISSING
            } else if is_everyone {
                "@everyone is the hierarchy floor and cannot move"
            } else {
                "requires MANAGE_ROLES and a role ranked strictly below yours"
            },
            t,
        );
        if up.clicked() {
            actions.push(Action::UpdateRole {
                guild_id,
                role_id: role.id,
                name: role.name.clone(),
                colour: role.colour,
                position: role.position.saturating_add(1).min(MAX_ROLE_POSITION),
                permissions: role.permissions,
            });
        }
        let down = role_action(
            ui,
            "[v] down",
            can_move && role.position > 0,
            if can_move {
                "Move this role one position lower"
            } else if !writable {
                ROLE_WRITE_MISSING
            } else if is_everyone {
                "@everyone is the hierarchy floor and cannot move"
            } else {
                "requires MANAGE_ROLES and a role ranked strictly below yours"
            },
            t,
        );
        if down.clicked() {
            actions.push(Action::UpdateRole {
                guild_id,
                role_id: role.id,
                name: role.name.clone(),
                colour: role.colour,
                position: role.position.saturating_sub(1),
                permissions: role.permissions,
            });
        }
        if !is_everyone {
            let confirming = state.roles.delete_confirm == Some(role.id);
            let delete = role_action(
                ui,
                if confirming {
                    "[!] confirm delete"
                } else {
                    "[x] delete"
                },
                editable,
                if !writable {
                    ROLE_WRITE_MISSING
                } else if manageable {
                    "Delete this role; its assignments and overrides stay and become inert"
                } else {
                    "requires MANAGE_ROLES and a role ranked strictly below yours"
                },
                t,
            );
            if delete.clicked() {
                if confirming {
                    actions.push(Action::DeleteRole {
                        guild_id,
                        role_id: role.id,
                    });
                    state.roles.delete_confirm = None;
                } else {
                    state.roles.delete_confirm = Some(role.id);
                }
            }
        }
    });

    // Permission bits, grouped, with reserved and unmanageable rows disabled.
    ui.add_space(m::SETTINGS_HEADING_GAP);
    for group in PermissionGroup::ALL {
        let rows: Vec<&crate::state::PermissionRow> = PERMISSION_ROWS
            .iter()
            .filter(|row| row.group == group)
            .collect();
        if rows.is_empty() {
            continue;
        }
        settings_label(ui, group.label(), Some("permissions"), t);
        for row in rows {
            let on = role.permissions & row.bit != 0;
            let unavailable = if !writable {
                Some(ROLE_WRITE_MISSING.to_string())
            } else {
                permission_unavailable(&role, row, manageable, actor_bits, guild_id)
            };
            let reason = unavailable
                .clone()
                .unwrap_or_else(|| format!("{} · {}", row.name, row.label));
            let response = permission_toggle(ui, row, on, unavailable.is_none(), &reason, t);
            if response.clicked() {
                actions.push(Action::UpdateRole {
                    guild_id,
                    role_id: role.id,
                    name: role.name.clone(),
                    colour: role.colour,
                    position: role.position,
                    permissions: role.permissions ^ row.bit,
                });
            }
        }
        row_divider(ui, t);
    }
    ui.label(
        RichText::new(
            "reserved bits exist and are written correctly, but no write path checks them yet; the editor says so instead of offering a switch that does nothing.",
        )
        .size(m::SETTINGS_METADATA)
        .color(t.faint),
    );

    // 4. channel overrides ------------------------------------------------
    ui.add_space(m::SETTINGS_HEADING_GAP);
    section_header(ui, "channel overrides", t);
    if state.channels.is_empty() {
        ui.label(
            RichText::new("-- no channels to override --")
                .size(m::TYPE_SMALL)
                .color(t.faint),
        );
    } else {
        let channel_id = state
            .roles
            .override_channel
            .filter(|channel| state.channels.iter().any(|known| known.id == *channel))
            .or_else(|| {
                state
                    .selected_channel
                    .filter(|channel| state.channel_kind(*channel) != ChannelKind::Thread)
            })
            .or_else(|| {
                state
                    .channels
                    .iter()
                    .find(|channel| channel.kind != ChannelKind::Thread)
                    .map(|channel| channel.id)
            });
        if let Some(channel_id) = channel_id {
            state.roles.override_channel = Some(channel_id);
            let channel_name = state
                .channels
                .iter()
                .find(|known| known.id == channel_id)
                .map(|known| known.name.clone())
                .unwrap_or_else(|| short_id(&channel_id.to_string()));
            ui.label(
                RichText::new(format!(
                    "target · #{} · choose a channel, then the role selected above",
                    channel_name
                ))
                .size(m::SETTINGS_DESC)
                .color(t.muted),
            );
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for channel in state
                    .channels
                    .iter()
                    .filter(|channel| channel.kind != ChannelKind::Thread)
                    .cloned()
                {
                    let selected = channel.id == channel_id;
                    let response = role_action(
                        ui,
                        &format!("[{}] {}", if selected { "x" } else { " " }, channel.name),
                        true,
                        &format!("Show overrides for #{}", channel.name),
                        t,
                    );
                    if response.clicked() {
                        state.roles.override_channel = Some(channel.id);
                    }
                }
            });
            ui.add_space(4.0);
            // The role named above is the one the matrix edits.
            ui.label(
                RichText::new(format!("role · {}", role.name))
                    .size(m::SETTINGS_DESC)
                    .color(role_colour(role.colour, t)),
            );
            let existing = state
                .roles
                .overrides
                .get(&channel_id)
                .and_then(|rows| rows.get(&role.id))
                .map(|row| (row.allow, row.deny))
                .unwrap_or((0, 0));
            for row in PERMISSION_ROWS.iter() {
                let allow = existing.0 & row.bit != 0;
                let deny = existing.1 & row.bit != 0;
                let enabled = writable && manage_roles && !row.reserved;
                let reason = if !writable {
                    ROLE_WRITE_MISSING.to_string()
                } else if row.reserved {
                    format!(
                        "{} is reserved: an override on it changes nothing",
                        row.name
                    )
                } else if !manage_roles {
                    "overrides require MANAGE_ROLES".to_string()
                } else {
                    format!("{} · allow, deny or clear", row.name)
                };
                ui.horizontal(|ui| {
                    ui.set_min_height(preferences::row_height(ui.ctx()));
                    ui.spacing_mut().item_spacing.x = 4.0;
                    ui.label(
                        RichText::new(elide(row.label, 24))
                            .size(m::SETTINGS_DESC)
                            .color(if enabled { t.text } else { t.muted }),
                    );
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        let neutral = override_tri(
                            ui,
                            "-",
                            &format!("clear {} override", row.name),
                            !allow && !deny,
                            enabled,
                            &reason,
                            t,
                        );
                        let deny_button = override_tri(
                            ui,
                            "d",
                            &format!("deny {}", row.name),
                            deny,
                            enabled,
                            &reason,
                            t,
                        );
                        let allow_button = override_tri(
                            ui,
                            "a",
                            &format!("allow {}", row.name),
                            allow,
                            enabled,
                            &reason,
                            t,
                        );
                        let mut next_allow = existing.0;
                        let mut next_deny = existing.1;
                        let mut changed = false;
                        if allow_button.clicked() {
                            next_allow ^= row.bit;
                            next_deny &= !row.bit;
                            changed = true;
                        } else if deny_button.clicked() {
                            next_deny ^= row.bit;
                            next_allow &= !row.bit;
                            changed = true;
                        } else if neutral.clicked() {
                            next_allow &= !row.bit;
                            next_deny &= !row.bit;
                            changed = true;
                        }
                        if changed {
                            if next_allow == 0 && next_deny == 0 {
                                actions.push(Action::ClearRoleOverride {
                                    guild_id,
                                    role_id: role.id,
                                    target: channel_id,
                                });
                            } else {
                                actions.push(Action::SetRoleOverride {
                                    guild_id,
                                    role_id: role.id,
                                    target: channel_id,
                                    allow: next_allow,
                                    deny: next_deny,
                                });
                            }
                        }
                    });
                });
            }
            ui.label(
                RichText::new(
                    "deny wins within a level; the channel level runs after the category level, so a channel allow can re-allow a category deny.",
                )
                .size(m::SETTINGS_METADATA)
                .color(t.faint),
            );
        }
    }

    // 5. audit ------------------------------------------------------------
    roles_audit(ui, state, guild_id, t);
}

/// A colour choice in the role editor. It is a real button, so it has an
/// accessible name and a focus ring even though it is a painted square.
fn role_picker_swatch(
    ui: &mut egui::Ui,
    label: &str,
    colour: u32,
    selected: bool,
    enabled: bool,
    t: &theme::Palette,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(m::INTERACT_W, m::INTERACT_H),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(format!("role colour {label}"));
        if selected {
            node.set_toggled(egui::accesskit::Toggled::True);
        }
        if !enabled {
            node.set_disabled();
        }
    });
    if ui.is_rect_visible(rect) {
        let inner = rect.shrink(2.0);
        ui.painter()
            .rect_filled(inner, egui::CornerRadius::ZERO, role_colour(colour, t));
        ui.painter().rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(
                1.0,
                if selected {
                    t.accent
                } else if enabled {
                    t.border
                } else {
                    t.muted
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    if enabled {
        focus_ring(ui, &response, t);
    }
    response
}

/// The read-only audit list. No row has an action, by design.
fn roles_audit(ui: &mut egui::Ui, state: &AppState, guild_id: GuildId, t: &theme::Palette) {
    ui.add_space(m::SETTINGS_HEADING_GAP);
    section_header(ui, "audit", t);
    ui.label(
        RichText::new("role and moderation events from the commune log, newest first. read-only.")
            .size(m::SETTINGS_DESC)
            .color(t.muted),
    );
    if state.roles.audit.is_empty() {
        ui.label(
            RichText::new("-- no role or moderation events --")
                .size(m::TYPE_SMALL)
                .color(t.faint),
        );
        return;
    }
    for entry in state.roles.audit.iter().rev().take(40) {
        let (target, summary) = state.audit_line(guild_id, entry);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new(format!(
                    "{} {}",
                    format_date(entry.at),
                    format_time(entry.at)
                ))
                .size(m::SETTINGS_METADATA)
                .color(t.faint),
            );
            ui.label(
                RichText::new(elide(&state.display_name(entry.actor), 18))
                    .size(m::SETTINGS_RAIL_LABEL)
                    .color(t.muted),
            );
            ui.label(
                RichText::new("->")
                    .size(m::SETTINGS_METADATA)
                    .color(t.border),
            );
            ui.label(
                RichText::new(elide(&target, 22))
                    .size(m::SETTINGS_RAIL_LABEL)
                    .color(t.text),
            );
        });
        ui.label(
            RichText::new(elide(&summary, 72))
                .size(m::SETTINGS_DESC)
                .color(t.muted),
        );
        row_divider(ui, t);
    }
}

fn settings_list(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
    width: f32,
) {
    ui.vertical(|ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        ui.spacing_mut().item_spacing.y = m::SETTINGS_NAME_DESC_GAP;
        ui.label(
            RichText::new(state.settings_tab.label())
                .size(m::SETTINGS_PAGE_HEADING)
                .strong()
                .color(t.bright),
        );
        let description = match state.settings_tab {
            SettingsTab::User => "identity and profile; the level rail decides which rows are visible",
            SettingsTab::VoiceVideo => {
                "voice and video; every value starts as a deliberate choice or an explicit off"
            }
            SettingsTab::Network => "listen and dial addresses, peers, mDNS and the online state",
            SettingsTab::Roles => {
                "roles, permission bits, channel overrides and the role audit trail"
            }
            SettingsTab::Preferences => "notifications and appearance; theme is written to theme.toml",
            #[cfg(feature = "unbacked-ui")]
            SettingsTab::Plugins => {
                "installed plugins, permissions, enable and disable, directory and sandbox state"
            }
        };
        ui.label(RichText::new(description).size(m::SETTINGS_DESC).color(t.muted));
        ui.add_space(m::SETTINGS_HEADING_GAP);

        match state.settings_tab {
            SettingsTab::User => {
                settings_label(ui, "avatar", Some(detail_tag(DetailItem::Avatar)), t);
                ui.horizontal(|ui| {
                    let author = state.identity.unwrap_or(ovvc_core::AuthorId([0; 32]));
                    avatar_tile(
                        ui,
                        author,
                        t.accent,
                        state.own_presence,
                        state.avatar_image(author),
                        t,
                    );
                    ui.add_space(6.0);
                    if icon_text_button(ui, "+", "pick image", "Choose an avatar image", t)
                        .clicked()
                    {
                        actions.push(Action::PickAvatar);
                    }
                    if state.avatar_image(author).is_some()
                        && let Some(guild_id) = state.selected_guild
                        && icon_text_button(
                            ui,
                            "x",
                            "use identicon",
                            "Clear the avatar image",
                            t,
                        )
                        .clicked()
                    {
                        actions.push(Action::ClearAvatar { guild_id });
                    }
                    ui.label(
                        RichText::new(if state.avatar_image(author).is_some() {
                            "image avatar"
                        } else {
                            "identicon by default"
                        })
                        .size(m::TYPE_MICRO)
                        .color(t.muted),
                    );
                });
                row_divider(ui, t);

                settings_label(ui, "display name", Some(detail_tag(DetailItem::Identity)), t);
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut state.dialog_input)
                            .frame(field_frame(t))
                            .desired_width(260.0)
                            .hint_text("enter a display name"),
                    );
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
                });
                ui.label(
                    RichText::new("shown instead of your key")
                        .size(m::TYPE_MICRO)
                        .color(t.faint),
                );
                row_divider(ui, t);

                if visible(DetailItem::Pronouns, state.detail_level) {
                    settings_label(ui, "pronouns", Some(detail_tag(DetailItem::Pronouns)), t);
                    let pronouns = state
                        .profile
                        .as_ref()
                        .map(|profile| profile.pronouns.clone())
                        .unwrap_or_default();
                    settings_value(
                        ui,
                        if pronouns.trim().is_empty() {
                            "(not set; edit your profile)"
                        } else {
                            &pronouns
                        },
                        t,
                    );
                    row_divider(ui, t);
                }

                settings_label(ui, "bio", Some(detail_tag(DetailItem::Bio)), t);
                let bio = state
                    .profile
                    .as_ref()
                    .map(|profile| profile.about.clone())
                    .unwrap_or_default();
                ui.add(
                    egui::Label::new(
                        RichText::new(if bio.trim().is_empty() {
                            "(no about set; edit your profile)".to_string()
                        } else {
                            bio
                        })
                        .size(m::TYPE_SMALL)
                        .color(t.text),
                    )
                    .wrap(),
                );
                ui.label(
                    RichText::new(format!(
                        "{MAX_PROFILE_ABOUT_BYTES} bytes, up to {MAX_PROFILE_LINKS} links of {MAX_PROFILE_LINK_BYTES} bytes"
                    ))
                    .size(m::TYPE_MICRO)
                    .color(t.faint),
                );
                row_divider(ui, t);

                settings_label(ui, "presence", Some(detail_tag(DetailItem::Presence)), t);
                presence_buttons(ui, state, actions, t);
                row_divider(ui, t);

                if visible(DetailItem::Connection, state.detail_level) {
                    settings_label(ui, "connection", Some(detail_tag(DetailItem::Connection)), t);
                    settings_value(ui, &connection_summary(state), t);
                    row_divider(ui, t);
                }

                if visible(DetailItem::Theme, state.detail_level) {
                    settings_label(ui, "theme", Some(detail_tag(DetailItem::Theme)), t);
                    theme_picker(ui, state, t);
                    row_divider(ui, t);
                }

                if visible(DetailItem::Notifications, state.detail_level) {
                    settings_label(ui, "notifications", Some(detail_tag(DetailItem::Notifications)), t);
                    notifications_rows(ui, state, actions, t);
                    row_divider(ui, t);
                }

                if visible(DetailItem::MediaKeys, state.detail_level) {
                    settings_label(ui, "media key epoch", Some(detail_tag(DetailItem::MediaKeys)), t);
                    let epoch = connection_facts(state).epoch;
                    settings_value(
                        ui,
                        &epoch
                            .map(|epoch| format!("epoch {epoch}"))
                            .unwrap_or_else(|| "no active call key".to_string()),
                        t,
                    );
                    row_divider(ui, t);

                    settings_label(ui, "relay policy", Some("expert"), t);
                    settings_value(ui, "direct only", t);
                    row_divider(ui, t);

                    #[cfg(feature = "unbacked-ui")]
                    {
                        settings_label(ui, "plugin permissions", Some("expert"), t);
                        settings_value(ui, "none installed", t);
                        row_divider(ui, t);
                    }
                }

                if visible(DetailItem::Diagnostics, state.detail_level) {
                    settings_label(ui, "diagnostics", Some(detail_tag(DetailItem::Diagnostics)), t);
                    if icon_text_button(ui, "!", "diagnostics", "Open the diagnostics screen", t).clicked() {
                        state.diagnostics_confirm_shutdown = false;
                        state.screen = ScreenView::Diagnostics;
                    }
                    row_divider(ui, t);
                }

                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "display name and bio are shown instead of your key. the level changes visibility, not values.",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
            }
            SettingsTab::VoiceVideo => {
                settings_label(ui, "input device", Some("simple"), t);
                ui.horizontal(|ui| {
                    let current = current_audio_device(&state.capture_device);
                    if let Some(chosen) = audio_device_picker(
                        ui,
                        "capture-device-picker",
                        "input device",
                        current,
                        &state.audio_devices,
                        true,
                    ) && chosen != current
                    {
                        actions.push(Action::SetAudioDevices {
                            capture_device: chosen,
                            playback_device: current_audio_device(&state.playback_device)
                                .to_string(),
                        });
                    }
                });
                row_divider(ui, t);

                settings_label(ui, "output device", Some("simple"), t);
                ui.horizontal(|ui| {
                    let current = current_audio_device(&state.playback_device);
                    if let Some(chosen) = audio_device_picker(
                        ui,
                        "playback-device-picker",
                        "output device",
                        current,
                        &state.audio_devices,
                        false,
                    ) && chosen != current
                    {
                        actions.push(Action::SetAudioDevices {
                            capture_device: current_audio_device(&state.capture_device)
                                .to_string(),
                            playback_device: chosen,
                        });
                    }
                });
                row_divider(ui, t);

                settings_label(ui, "push-to-talk", Some("simple"), t);
                ui.horizontal(|ui| {
                    let on = state.voice.push_to_talk;
                    if ui
                        .button(if on { "[ ptt: on ]" } else { "[ ptt: off ]" })
                        .clicked()
                    {
                        actions.push(Action::SetPushToTalk(!on));
                    }
                    ui.label(RichText::new("key: F8").size(m::TYPE_MICRO).color(t.faint));
                });
                row_divider(ui, t);

                #[cfg(feature = "unbacked-ui")]
                {
                    settings_label(ui, "camera", Some("advanced"), t);
                    settings_value(ui, "[ no camera ]  [ choose ]", t);
                    row_divider(ui, t);

                    settings_label(ui, "noise suppression", Some("advanced"), t);
                    settings_value(ui, "[ off ]", t);
                    row_divider(ui, t);

                    settings_label(ui, "video quality", Some("advanced"), t);
                    settings_value(ui, "balanced", t);
                    row_divider(ui, t);
                }

                if visible(DetailItem::MediaKeys, state.detail_level) {
                    settings_label(ui, "e2ee epoch", Some(detail_tag(DetailItem::MediaKeys)), t);
                    let epoch = connection_facts(state).epoch;
                    settings_value(
                        ui,
                        &epoch
                            .map(|epoch| format!("epoch {epoch} active"))
                            .unwrap_or_else(|| "no active call".to_string()),
                        t,
                    );
                    row_divider(ui, t);

                    if let Some(audio) = &state.voice.audio {
                        settings_label(ui, "media backend", Some(detail_tag(DetailItem::MediaKeys)), t);
                        settings_value(
                            ui,
                            &format!(
                                "backend={} peers={} latency={}ms xruns={}",
                                audio.backend, audio.peers, audio.latency_ms, audio.xruns
                            ),
                            t,
                        );
                        row_divider(ui, t);
                    }
                }

                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "these choices are stored by the daemon and apply to the next call; a live call switches without dropping it.",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
            }
            SettingsTab::Network => {
                let selected = state.selected_guild;
                let facts = connection_facts(state);
                settings_label(ui, "state", Some("simple"), t);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(facts.net_label())
                            .size(m::TYPE_SMALL)
                            .color(if facts.online { t.green } else { t.red }),
                    );
                    if let Some(guild_id) = selected {
                        if facts.online {
                            if icon_text_button(ui, "~", "go offline", "Take this commune offline", t).clicked() {
                                actions.push(Action::Disconnect { guild_id });
                            }
                        } else if icon_text_button(ui, "*", "go online", "Bring this commune online", t).clicked() {
                            actions.push(Action::Connect { guild_id });
                        }
                    }
                });
                ui.horizontal(|ui| {
                    if icon_text_button(ui, "N", "network map", "Show the peer map", t).clicked() {
                        state.screen = ScreenView::NetworkMap;
                    }
                    if visible(DetailItem::Diagnostics, state.detail_level)
                        && icon_text_button(ui, "!", "diagnostics", "Open the diagnostics screen", t).clicked()
                    {
                        state.diagnostics_confirm_shutdown = false;
                        state.screen = ScreenView::Diagnostics;
                    }
                });
                row_divider(ui, t);

                settings_label(ui, "invite a friend", Some("simple"), t);
                ui.label(
                    RichText::new(
                        "this machine listens on the address above when the commune is online. the invite contains the address your friend dials.",
                    )
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
                );
                if let Some(guild_id) = selected {
                    let ready = state.can_invite(guild_id);
                    if ui
                        .add_enabled(
                            ready,
                            egui::Button::new(RichText::new("[i] open invite").size(m::TYPE_SMALL).color(
                                if ready { t.accent } else { t.faint },
                            )),
                        )
                        .on_hover_text(if ready {
                            "create and copy the invite code"
                        } else {
                            "take the commune online first"
                        })
                        .clicked()
                    {
                        state.invite_code.clear();
                        state.dialog = Dialog::Invite;
                    }
                }
                ui.label(
                    RichText::new(
                        "same network: the local address in the invite is enough. different networks: forward the listen port on the router and set the public invite address below.",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
                row_divider(ui, t);

                if visible(DetailItem::NetworkAddresses, state.detail_level) {
                    let label = settings_label(
                        ui,
                        "listen address",
                        Some(detail_tag(DetailItem::NetworkAddresses)),
                        t,
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut state.network_listen)
                            .desired_width(320.0)
                            .frame(field_frame(t)),
                    )
                    .labelled_by(label.id);
                    ui.label(
                        RichText::new(
                            "keep the listen port fixed so the router forward and the invite keep pointing at the same place.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                    row_divider(ui, t);

                    let label = settings_label(
                        ui,
                        "public invite address",
                        Some(detail_tag(DetailItem::NetworkAddresses)),
                        t,
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut state.network_public)
                            .hint_text("/ip4/<public ip>/tcp/41000 or /dns4/<name>/tcp/41000")
                            .desired_width(320.0)
                            .frame(field_frame(t)),
                    )
                    .labelled_by(label.id);
                    ui.label(
                        RichText::new(
                            "used first in the invite. the daemon cannot discover the router's public address, and this window does not enable UPnP or NAT-PMP, so enter it yourself.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                    row_divider(ui, t);

                    let label = settings_label(
                        ui,
                        "dial address",
                        Some(detail_tag(DetailItem::NetworkAddresses)),
                        t,
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut state.network_dial)
                            .hint_text("optional, for a peer that cannot be discovered")
                            .desired_width(320.0)
                            .frame(field_frame(t)),
                    )
                    .labelled_by(label.id);
                    row_divider(ui, t);

                    let label = settings_label(
                        ui,
                        "relay address",
                        Some(detail_tag(DetailItem::NetworkAddresses)),
                        t,
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut state.network_relay)
                            .hint_text("optional, /ip4/<relay>/tcp/4001/p2p/<peer id>")
                            .desired_width(320.0)
                            .frame(field_frame(t)),
                    )
                    .labelled_by(label.id);
                    ui.label(
                        RichText::new(
                            "the daemon supports a relay circuit. ovvc runs no relay service, so leave this empty unless you have a relay to point at.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                    row_divider(ui, t);

                    #[cfg(feature = "unbacked-ui")]
                    {
                        settings_label(ui, "mDNS", Some("advanced"), t);
                        settings_value(ui, "[ off ]", t);
                        row_divider(ui, t);

                        settings_label(ui, "relay only", Some("expert"), t);
                        settings_value(ui, "[ not implemented ]", t);
                        row_divider(ui, t);

                        settings_label(ui, "hide my IP", Some("expert"), t);
                        settings_value(ui, "[ not implemented ]", t);
                        row_divider(ui, t);
                    }

                    settings_label(
                        ui,
                        "peers",
                        Some(detail_tag(DetailItem::NetworkAddresses)),
                        t,
                    );
                    if state.connection.is_some() {
                        settings_value(ui, &connection_facts(state).peer_label(), t);
                    } else {
                        settings_value(ui, "(not reported yet)", t);
                    }
                    row_divider(ui, t);
                }

                if visible(DetailItem::Transport, state.detail_level) {
                    settings_label(ui, "listen addresses", Some(detail_tag(DetailItem::Transport)), t);
                    if let Some(connection) = &state.connection {
                        if connection.listen_addresses.is_empty() {
                            ui.label(RichText::new("(none yet)").size(m::TYPE_MICRO).color(t.faint));
                        }
                        for address in &connection.listen_addresses {
                            ui.label(RichText::new(address).size(m::TYPE_MICRO).color(t.muted));
                        }
                    } else {
                        ui.label(RichText::new("(not reported yet)").size(m::TYPE_MICRO).color(t.faint));
                    }
                    row_divider(ui, t);

                    settings_label(ui, "peer identities", Some(detail_tag(DetailItem::Transport)), t);
                    if let Some(connection) = &state.connection {
                        for peer in &connection.peers {
                            ui.label(
                                RichText::new(format!(
                                    "{} {}",
                                    if peer.connected { "*" } else { "-" },
                                    peer.peer
                                ))
                                .size(m::TYPE_MICRO)
                                .color(if peer.connected { t.text } else { t.faint }),
                            );
                        }
                    } else {
                        ui.label(RichText::new("(none yet)").size(m::TYPE_MICRO).color(t.faint));
                    }
                    row_divider(ui, t);
                }

                if visible(DetailItem::MediaKeys, state.detail_level) {
                    settings_label(ui, "e2ee epoch", Some(detail_tag(DetailItem::MediaKeys)), t);
                    let epoch = connection_facts(state).epoch;
                    settings_value(
                        ui,
                        &epoch
                            .map(|epoch| format!("epoch {epoch}"))
                            .unwrap_or_else(|| "-".to_string()),
                        t,
                    );
                    row_divider(ui, t);
                }

                if visible(DetailItem::Policy, state.detail_level) {
                    settings_label(ui, "policy (read-only)", Some(detail_tag(DetailItem::Policy)), t);
                    match &state.policy {
                        None => settings_value(ui, "not loaded yet", t),
                        Some(view) => {
                            ui.label(
                                RichText::new(format!(
                                    "guild {} / {}",
                                    view.guild.profile.name(),
                                    view.guild.topology.name()
                                ))
                                .size(m::TYPE_MICRO)
                                .color(t.text),
                            );
                            for row in ovvc_frontend::policy_axis_rows(view) {
                                ui.label(
                                    RichText::new(format!(
                                        "{:<16} guild {:<14} floor {:<14} effective {}{}",
                                        row.axis,
                                        row.guild,
                                        row.client_floor,
                                        row.effective,
                                        if row.raised { " *" } else { "" }
                                    ))
                                    .size(m::TYPE_MICRO)
                                    .color(if row.raised { t.yellow } else { t.muted }),
                                );
                            }
                            let floor = if floor_is_empty(view) {
                                "none".to_string()
                            } else {
                                "set".to_string()
                            };
                            ui.label(
                                RichText::new(format!("client floor: {floor}"))
                                    .size(m::TYPE_MICRO)
                                    .color(t.faint),
                            );
                            ui.label(
                                RichText::new("this is a read-only view")
                                    .size(m::TYPE_MICRO)
                                    .color(t.faint),
                            );
                        }
                    }
                    row_divider(ui, t);
                }

                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "a configured relay is used for a circuit; ovvc itself runs no relay service.",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
            }
            SettingsTab::Roles => {
                roles_tab(ui, state, actions, t);
            }
            SettingsTab::Preferences => {
                settings_label(ui, "theme", Some("simple"), t);
                theme_picker(ui, state, t);
                row_divider(ui, t);

                settings_label(ui, "reduced motion", Some("simple"), t);
                let on = state.reduced_motion;
                let reduced_toggle = ui
                    .add(egui::Button::new(
                        RichText::new(if on { "[ on ]" } else { "[ off ]" })
                            .size(m::TYPE_SMALL)
                            .color(if on { t.accent } else { t.muted }),
                    ))
                    .on_hover_text("Stop the loader and remove non-essential transitions");
                // The visible text is only `[ on ]`/`[ off ]`, identical to the
                // contrast toggle. Name the control for what it changes so a
                // screen reader and the tests can tell them apart.
                reduced_toggle.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, "toggle reduced motion")
                });
                focus_ring(ui, &reduced_toggle, t);
                if reduced_toggle.clicked() {
                    actions.push(Action::SetReducedMotion(!on));
                    ui.ctx().request_repaint();
                }
                ui.label(
                    RichText::new("stops the loader and disables state transitions")
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                );
                row_divider(ui, t);

                settings_label(ui, "animations", Some("simple"), t);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for level in ovvc_frontend::MotionLevel::ALL {
                        let selected = state.motion_level == level;
                        let mut button = egui::Button::new(
                            RichText::new(format!("[ {} ]", level.label()))
                                .size(m::TYPE_SMALL)
                                .color(if selected { t.select_fg } else { t.muted }),
                        );
                        if selected {
                            button = button.fill(t.select_bg);
                        }
                        if ui.add(button).clicked() {
                            actions.push(Action::SetMotionLevel(level));
                        }
                    }
                });
                ui.label(
                    RichText::new(
                        "minimal stops transitions and the loader; ridiculous exaggerates them",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
                row_divider(ui, t);

                settings_label(ui, "text scale", Some("simple"), t);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for scale in ovvc_frontend::TextScale::ALL {
                        let selected = state.text_scale == scale;
                        let mut button = egui::Button::new(
                            RichText::new(format!("[ {} ]", scale.label()))
                                .size(m::TYPE_SMALL)
                                .color(if selected { t.select_fg } else { t.muted }),
                        );
                        if selected {
                            button = button.fill(t.select_bg);
                        }
                        if ui.add(button).clicked() {
                            actions.push(Action::SetTextScale(scale));
                        }
                    }
                });
                ui.label(
                    RichText::new(
                        "scales the whole window; type, rows and scroll areas grow together",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
                row_divider(ui, t);

                settings_label(ui, "increased contrast", Some("simple"), t);
                let contrast = state.increased_contrast;
                let contrast_toggle = ui
                    .add(egui::Button::new(
                        RichText::new(if contrast { "[ on ]" } else { "[ off ]" })
                            .size(m::TYPE_SMALL)
                            .color(if contrast { t.accent } else { t.muted }),
                    ))
                    .on_hover_text("Raise faint text and borders for lower-vision readers");
                contrast_toggle.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::Role::Button, true, "toggle increased contrast")
                });
                focus_ring(ui, &contrast_toggle, t);
                if contrast_toggle.clicked() {
                    actions.push(Action::SetIncreasedContrast(!contrast));
                    ui.ctx().request_repaint();
                }
                ui.label(
                    RichText::new("lifts faint text toward muted and strengthens the hairline border")
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                );
                row_divider(ui, t);

                settings_label(ui, "density", Some("simple"), t);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    for choice in ovvc_frontend::Density::ALL {
                        let selected = state.density == choice;
                        let mut button = egui::Button::new(
                            RichText::new(format!("[ {} ]", choice.label()))
                                .size(m::TYPE_SMALL)
                                .color(if selected { t.select_fg } else { t.muted }),
                        );
                        if selected {
                            button = button.fill(t.select_bg);
                        }
                        let response = ui.add(button);
                        focus_ring(ui, &response, t);
                        if response.clicked() {
                            actions.push(Action::SetDensity(choice));
                        }
                    }
                });
                ui.label(
                    RichText::new(
                        "row heights 24 / 28 / 32 and padding 6 / 8 / 12; never below the 24px floor",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
                row_divider(ui, t);

                settings_label(ui, "setup", Some("simple"), t);
                if icon_text_button(ui, "S", "setup", "Run the setup wizard again", t).clicked() {
                    state.wizard_step = Some(WizardStep::Identity);
                    state.screen = ScreenView::Chat;
                }
                ui.label(
                    RichText::new(
                        "runs the first-run steps again without deleting any commune or message.",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
                row_divider(ui, t);

                if visible(DetailItem::Notifications, state.detail_level) {
                    settings_label(ui, "notifications", Some(detail_tag(DetailItem::Notifications)), t);
                    notifications_rows(ui, state, actions, t);
                    row_divider(ui, t);
                }

                if visible(DetailItem::MemberPanelDefault, state.detail_level) {
                    settings_label(
                        ui,
                        "member panel default",
                        Some(detail_tag(DetailItem::MemberPanelDefault)),
                        t,
                    );
                    let mut members = state.show_members;
                    if ui.checkbox(&mut members, "open").changed() {
                        state.show_members = members;
                    }
                    row_divider(ui, t);
                }

                #[cfg(feature = "unbacked-ui")]
                {
                    settings_label(ui, "density", Some("expert"), t);
                    settings_value(ui, "comfortable", t);
                    row_divider(ui, t);

                    settings_label(ui, "copy level", Some("expert"), t);
                    settings_value(ui, "clean", t);
                    row_divider(ui, t);
                }

                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "desktop notifications and quiet hours are stored by the daemon; the GUI reads the daemon copy when settings opens.",
                    )
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
                ui.label(
                    RichText::new(format!(
                        "theme is saved to {}; the next launch starts in the same preset.",
                        theme::theme_path()
                            .map(|path| path.display().to_string())
                            .unwrap_or_else(|| "the built-in palette".to_string())
                    ))
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
                );
            }
            #[cfg(feature = "unbacked-ui")]
            SettingsTab::Plugins => {
                settings_label(ui, "installed", Some("simple"), t);
                settings_value(ui, "(none)", t);
                row_divider(ui, t);

                settings_label(ui, "available", Some("simple"), t);
                settings_value(ui, "[ browse plugin directory ]", t);
                row_divider(ui, t);

                settings_label(ui, "permissions", Some("advanced"), t);
                settings_value(ui, "no plugin is enabled by default", t);
                row_divider(ui, t);

                settings_label(ui, "plugin directory", Some("expert"), t);
                settings_value(ui, "~/.local/share/ovvc/plugins", t);
                row_divider(ui, t);

                settings_label(ui, "sandbox", Some("expert"), t);
                settings_value(ui, "[ not implemented ]", t);
                row_divider(ui, t);

            }
        }
    });
}

fn draw_settings_page(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    if ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
        state.screen = ScreenView::Chat;
        return;
    }
    let tabs = SettingsTab::tabs(state);
    if !tabs.contains(&state.settings_tab) {
        // The roles tab is conditional. A guild switch or a lost role must not
        // leave the page pointing at a tab the bar no longer offers.
        state.settings_tab = SettingsTab::User;
    }
    let tabs = SettingsTab::tabs(state);
    // Arrow keys change tabs only when no text field has focus, so editing a
    // name with the caret does not jump to another tab.
    let focus = ui.ctx().memory(|memory| memory.focused());
    if focus.is_none() {
        let (left, right) = ui.input(|input| {
            (
                input.key_pressed(egui::Key::ArrowLeft),
                input.key_pressed(egui::Key::ArrowRight),
            )
        });
        if left || right {
            let current = tabs
                .iter()
                .position(|tab| *tab == state.settings_tab)
                .unwrap_or(0);
            let next = if left {
                current.saturating_sub(1)
            } else {
                (current + 1).min(tabs.len() - 1)
            };
            state.settings_tab = tabs[next];
        }
    }

    if page_header(ui, "settings-header", "settings", "[x]", t) {
        state.screen = ScreenView::Chat;
        return;
    }

    egui::Panel::top("settings-tabs")
        .exact_size(44.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 6)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                let available = ui.available_width();
                let compact = available < 640.0;
                // The keyboard hint is a wide right-aligned line. At the
                // 760x480 minimum viewport it no longer fits beside four
                // labelled tabs and used to draw underneath them. Keep it only
                // when there is room for both.
                let show_hint = available >= 1000.0;
                let tab_width = if compact {
                    ((ui.available_width() - 16.0) / tabs.len() as f32).max(38.0)
                } else {
                    104.0
                };
                for tab in tabs.iter().copied() {
                    let selected = state.settings_tab == tab;
                    let text = if compact {
                        tab.icon().to_string()
                    } else {
                        format!("{} {}", tab.icon(), tab.label())
                    };
                    let mut button = egui::Button::new(
                        RichText::new(text).size(m::TYPE_SMALL).color(if selected {
                            t.select_fg
                        } else {
                            t.muted
                        }),
                    );
                    let amount = ui.ctx().animate_bool_with_time(
                        egui::Id::unique(("settings_tab", tab.label())),
                        selected,
                        motion::select_time(ui.ctx()),
                    );
                    if amount > 0.0 {
                        button =
                            button.fill(motion::blend(Color32::TRANSPARENT, t.select_bg, amount));
                    }
                    let response = tooltip(
                        ui.add_sized([tab_width, 28.0], button),
                        &format!("Open the {} settings tab", tab.label()),
                        t,
                    );
                    focus_ring(ui, &response, t);
                    if response.clicked() {
                        state.settings_tab = tab;
                    }
                    ui.add_space(4.0);
                }
                if show_hint {
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("tab / shift+tab: focus  left / right: tab  esc: close")
                                .size(m::SETTINGS_KEYBOARD)
                                .color(t.faint),
                        );
                    });
                }
            });
        });

    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(t.chat)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin {
                    left: m::SETTINGS_PAD_X,
                    right: m::SETTINGS_PAD_X,
                    top: m::SETTINGS_PAD_TOP,
                    bottom: m::SETTINGS_PAD_BOTTOM,
                }),
        )
        .show(ui, |ui| {
            let wide = ui.available_width() >= 900.0;
            if wide {
                let rail = m::SETTINGS_RAIL_MAX.min(ui.available_width() * 0.4);
                let list = (ui.available_width() - rail - 16.0)
                    .min(m::SETTINGS_CONTENT_MAX)
                    .max(240.0);
                ui.horizontal_top(|ui| {
                    egui::ScrollArea::vertical()
                        .auto_shrink([false, false])
                        .max_width(list)
                        .show(ui, |ui| {
                            settings_list(ui, state, actions, t, list);
                        });
                    ui.add_space(16.0);
                    level_rail(ui, state, actions, t, rail);
                });
            } else {
                let width = ui.available_width();
                settings_list(ui, state, actions, t, width);
                ui.add_space(12.0);
                level_rail(ui, state, actions, t, width);
            }
        });
}

fn setup_step_content(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let Some(step) = state.wizard_step else {
        return;
    };
    ui.label(
        RichText::new(format!(
            "step {} / {}  {}",
            step.index(),
            WizardStep::steps().len(),
            step.label()
        ))
        .size(m::TYPE_BODY_READ)
        .strong()
        .color(t.bright),
    );
    ui.add_space(8.0);

    match step {
        WizardStep::Identity => {
            settings_label(ui, "display name", Some("required"), t);
            ui.add(
                egui::TextEdit::singleline(&mut state.wizard_name)
                    .frame(field_frame(t))
                    .desired_width(320.0)
                    .hint_text("enter a display name"),
            );
            row_divider(ui, t);

            let pronouns_label = settings_label(ui, "pronouns", Some("optional"), t);
            ui.add(
                egui::TextEdit::singleline(&mut state.wizard_pronouns)
                    .frame(field_frame(t))
                    .desired_width(320.0)
                    .hint_text("for example: they/them"),
            )
            .labelled_by(pronouns_label.id);
            row_divider(ui, t);

            settings_label(ui, "identity key", Some("read only"), t);
            settings_value(
                ui,
                &state
                    .identity
                    .map(|author| short_id(&author.to_string()))
                    .unwrap_or_else(|| "not generated yet".to_string()),
                t,
            );
            ui.label(
                RichText::new(
                    "your key is generated locally. nothing is sent anywhere during setup.",
                )
                .size(m::TYPE_SMALL)
                .color(t.muted),
            );
            row_divider(ui, t);
            ui.label(
                RichText::new("next is disabled until a display name is entered. no name or presence is prefilled.")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        }
        WizardStep::Commune => {
            ui.label(
                RichText::new(
                    "this is your first commune. start one here, or join the one a friend invited you to.",
                )
                .size(m::TYPE_MICRO)
                .color(t.muted),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for choice in [WizardCommune::Create, WizardCommune::Join] {
                    let selected = state.wizard_commune == choice;
                    let mut button = egui::Button::new(
                        RichText::new(format!("[ {} ]", choice.label()))
                            .size(m::TYPE_LABEL)
                            .color(if selected { t.select_fg } else { t.text }),
                    );
                    if selected {
                        button = button.fill(t.select_bg);
                    }
                    if ui.add(button).clicked() {
                        state.wizard_commune = choice;
                    }
                }
            });
            ui.add_space(8.0);
            match state.wizard_commune {
                WizardCommune::Create => {
                    settings_label(ui, "commune name", Some("required"), t);
                    ui.add(
                        egui::TextEdit::singleline(&mut state.wizard_commune_name)
                            .frame(field_frame(t))
                            .desired_width(320.0)
                            .hint_text("for example: late night devs"),
                    );
                    row_divider(ui, t);
                    ui.label(
                        RichText::new(
                            "the commune is created on this machine and starts with a #general channel. it is not sent to a server.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                    ui.label(
                        RichText::new(
                            "after you finish, ovvc brings it online and shows the invite to send a friend.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                }
                WizardCommune::Join => {
                    settings_label(ui, "invite code", Some("required"), t);
                    ui.add(
                        egui::TextEdit::multiline(&mut state.wizard_join_code)
                            .frame(field_frame(t))
                            .desired_rows(3)
                            .desired_width(f32::INFINITY)
                            .hint_text("paste the invite your friend sent"),
                    );
                    row_divider(ui, t);
                    ui.label(
                        RichText::new(
                            "the friend's app must be running and their commune online while you join. the code is the whole invitation.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                }
            }
        }
        WizardStep::Profile => {
            settings_label(ui, "avatar", Some("optional"), t);
            ui.horizontal(|ui| {
                let author = state.identity.unwrap_or(ovvc_core::AuthorId([0; 32]));
                avatar_tile(
                    ui,
                    author,
                    t.accent,
                    PresenceStatus::Offline,
                    state.avatar_image(author),
                    t,
                );
                ui.add_space(6.0);
                if icon_text_button(ui, "+", "pick image", "Choose an avatar image", t).clicked() {
                    actions.push(Action::PickAvatar);
                }
                if state.avatar_image(author).is_some()
                    && icon_text_button(ui, "x", "use identicon", "Clear the avatar", t).clicked()
                {
                    state.avatar_hashes.remove(&author);
                    state.pending_avatar = None;
                }
                ui.label(
                    RichText::new(if state.avatar_image(author).is_some() {
                        "image avatar"
                    } else {
                        "identicon by default"
                    })
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
                );
            });
            row_divider(ui, t);

            settings_label(ui, "bio", Some("optional"), t);
            let bio = ui.add(
                egui::TextEdit::multiline(&mut state.wizard_bio)
                    .frame(field_frame(t))
                    .desired_rows(3)
                    .desired_width(f32::INFINITY)
                    .hint_text("a sentence about you"),
            );
            ui.ctx().accesskit_node_builder(bio.id, |builder| {
                builder.set_label("bio");
            });
            ui.label(
                RichText::new(format!(
                    "{} bytes  ·  up to {MAX_PROFILE_LINKS} links of {MAX_PROFILE_LINK_BYTES} bytes in the profile editor",
                    MAX_PROFILE_ABOUT_BYTES
                ))
                .size(m::SETTINGS_METADATA)
                .color(t.faint),
            );
            ui.label(
                RichText::new("published to the commune profile when setup finishes.")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
            row_divider(ui, t);
        }
        WizardStep::Theme => {
            ui.label(
                RichText::new("no theme is selected until you choose one")
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
            );
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                for (index, preset) in theme::Preset::all().iter().enumerate() {
                    let selected = state.wizard_theme_index == Some(index);
                    let mut button = egui::Button::new(
                        RichText::new(format!("[ {} ]", preset.label()))
                            .size(m::TYPE_LABEL)
                            .color(if selected { t.select_fg } else { t.text }),
                    );
                    if selected {
                        button = button.fill(t.select_bg);
                    }
                    if ui.add(button).on_hover_text(preset.description()).clicked() {
                        state.wizard_theme_index = Some(index);
                        // The preview follows the current selection only after
                        // a choice is made.
                        theme::apply(ui.ctx(), *preset);
                    }
                }
            });
            ui.add_space(6.0);
            match state
                .wizard_theme_index
                .and_then(|index| theme::Preset::all().get(index))
            {
                Some(preset) => {
                    ui.label(
                        RichText::new(preset.description())
                            .size(m::TYPE_MICRO)
                            .color(t.muted),
                    );
                }
                None => {
                    ui.label(
                        RichText::new("no theme selected")
                            .size(m::TYPE_MICRO)
                            .color(t.faint),
                    );
                }
            }
            row_divider(ui, t);
        }
        WizardStep::VoiceVideo => {
            settings_label(ui, "input device", Some("daemon default"), t);
            settings_value(ui, "default microphone", t);
            row_divider(ui, t);

            settings_label(ui, "output device", Some("daemon default"), t);
            settings_value(ui, "default speakers", t);
            row_divider(ui, t);

            settings_label(ui, "push-to-talk", Some("off by default"), t);
            settings_value(ui, "off, key: F8, change it in the call panel", t);
            row_divider(ui, t);

            #[cfg(feature = "unbacked-ui")]
            {
                settings_label(ui, "camera", Some("advanced"), t);
                settings_value(ui, "[ no camera ]  [ choose ]", t);
                row_divider(ui, t);

                settings_label(ui, "noise suppression", Some("advanced"), t);
                settings_value(ui, "[ off ]", t);
                row_divider(ui, t);

                settings_label(ui, "video quality", Some("advanced"), t);
                settings_value(ui, "balanced", t);
                row_divider(ui, t);
            }
            ui.label(
                RichText::new("the daemon opens the default audio device; the call panel owns the live voice controls.")
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
            );
        }
        WizardStep::Network => {
            settings_label(ui, "listen address", Some("one address"), t);
            ui.add(
                egui::TextEdit::singleline(&mut state.network_listen)
                    .frame(field_frame(t))
                    .desired_width(320.0)
                    .hint_text("/ip4/0.0.0.0/tcp/41000"),
            );
            ui.label(
                RichText::new(
                    "ovvc listens on the address above. a friend on the same network can reach it directly.",
                )
                .size(m::TYPE_SMALL)
                .color(t.faint),
            );
            row_divider(ui, t);

            settings_label(ui, "public invite address", Some("optional"), t);
            ui.add(
                egui::TextEdit::singleline(&mut state.network_public)
                    .frame(field_frame(t))
                    .desired_width(320.0)
                    .hint_text("/ip4/203.0.113.5/tcp/41000 or /dns4/example.net/tcp/41000"),
            );
            ui.label(
                RichText::new(
                    "a friend outside your network dials this. forward the listen port on the router and put the public IP or DNS name here. this window does not enable UPnP or NAT-PMP, so the forward is manual.",
                )
                .size(m::TYPE_SMALL)
                .color(t.faint),
            );
            row_divider(ui, t);

            settings_label(ui, "dial address", Some("optional"), t);
            ui.add(
                egui::TextEdit::singleline(&mut state.network_dial)
                    .frame(field_frame(t))
                    .desired_width(320.0)
                    .hint_text("optional, for a peer that cannot be discovered"),
            );
            row_divider(ui, t);

            settings_label(ui, "relay address", Some("optional"), t);
            ui.add(
                egui::TextEdit::singleline(&mut state.network_relay)
                    .frame(field_frame(t))
                    .desired_width(320.0)
                    .hint_text("/ip4/<relay>/tcp/4001/p2p/<peer id>"),
            );
            ui.label(
                RichText::new(
                    "the daemon can reserve a circuit on a relay. ovvc does not run a relay service, so leave this empty unless you have one.",
                )
                .size(m::TYPE_SMALL)
                .color(t.faint),
            );
            row_divider(ui, t);

            #[cfg(feature = "unbacked-ui")]
            {
                settings_label(ui, "mDNS", Some("advanced"), t);
                settings_value(ui, "[ off ]", t);
                row_divider(ui, t);

                settings_label(ui, "relay only", Some("expert"), t);
                settings_value(ui, "[ not implemented ]", t);
                row_divider(ui, t);

                settings_label(ui, "hide my IP", Some("expert"), t);
                settings_value(ui, "[ not implemented ]", t);
                row_divider(ui, t);
            }

            settings_label(ui, "invite policy", None, t);
            settings_value(ui, "bearer code, anyone holding it can join", t);
            row_divider(ui, t);
        }
        #[cfg(feature = "unbacked-ui")]
        WizardStep::Plugins => {
            settings_label(ui, "installed", Some("simple"), t);
            settings_value(ui, "(none)", t);
            row_divider(ui, t);

            settings_label(ui, "available", Some("simple"), t);
            settings_value(ui, "[ browse the plugin directory ]", t);
            row_divider(ui, t);

            settings_label(ui, "permissions", Some("advanced"), t);
            settings_value(ui, "no plugin is enabled by default", t);
            row_divider(ui, t);

            settings_label(ui, "sandbox", Some("expert"), t);
            settings_value(ui, "[ not implemented ]", t);
            row_divider(ui, t);
        }
        WizardStep::Review => {
            let theme_name = state
                .wizard_theme_index
                .and_then(|index| theme::Preset::all().get(index))
                .map(|preset| preset.label().to_string())
                .unwrap_or_else(|| "(not selected)".to_string());
            let name = if state.wizard_name.trim().is_empty() {
                "(not set)".to_string()
            } else {
                state.wizard_name.trim().to_string()
            };
            #[allow(unused_mut)]
            let mut rows = vec![
                ("identity", name),
                ("avatar", "initials".to_string()),
                ("theme", theme_name),
                (
                    "voice",
                    "default microphone, default speakers, ptt off".to_string(),
                ),
                (
                    "network",
                    format!(
                        "listen {}, relay {}",
                        state.network_listen,
                        if state.network_relay.trim().is_empty() {
                            "none"
                        } else {
                            "set"
                        }
                    ),
                ),
            ];
            #[cfg(feature = "unbacked-ui")]
            rows.push(("plugins", "none".to_string()));
            for (label, value) in rows {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("{label:<10}"))
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    );
                    ui.label(RichText::new(value).size(m::TYPE_SMALL).color(t.text));
                });
            }
            row_divider(ui, t);
            ui.label(
                RichText::new(
                    "the review lists every choice, including the ones left off, so nothing is hidden.",
                )
                .size(m::TYPE_SMALL)
                .color(t.faint),
            );
            ui.label(
                RichText::new("finish is enabled when the identity and theme steps are complete.")
                    .size(m::TYPE_SMALL)
                    .color(t.faint),
            );
        }
    }
}

fn draw_setup_page(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let Some(step) = state.wizard_step else {
        return;
    };
    if ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
        actions.push(Action::CancelSetup);
        return;
    }

    let mut close = false;
    egui::Panel::top("setup-header")
        .exact_size(34.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 5)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                ui.label(
                    RichText::new("setup")
                        .size(m::TYPE_BODY_READ)
                        .strong()
                        .color(t.bright),
                );
                ui.label(
                    RichText::new(format!("{} / {}", step.index(), WizardStep::steps().len()))
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("[x] cancel")
                                    .size(m::TYPE_SMALL)
                                    .color(t.muted),
                            )
                            .frame(false),
                        )
                        .clicked()
                    {
                        close = true;
                    }
                });
            });
        });
    if close {
        actions.push(Action::CancelSetup);
        return;
    }

    egui::Panel::bottom("setup-footer")
        .exact_size(44.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 6)),
        )
        .show(ui, |ui| {
            ui.horizontal_centered(|ui| {
                let back_enabled = step.index() > 1;
                let back = ui.add_enabled(back_enabled, egui::Button::new("[<] back"));
                if tooltip(back, "Go to the previous step", t).clicked() {
                    state.wizard_step = Some(step.previous());
                }
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if step == WizardStep::Review {
                        let can_finish = state.wizard_step_valid(WizardStep::Identity)
                            && state.wizard_step_valid(WizardStep::Theme);
                        let finish = ui.add_enabled(can_finish, egui::Button::new("[>] finish"));
                        if tooltip(finish, "Finish setup and open the app", t).clicked() {
                            if let Some(index) = state.wizard_theme_index
                                && let Some(preset) = theme::Preset::all().get(index).copied()
                            {
                                theme::apply(ui.ctx(), preset);
                                if let Err(error) = theme::save_preset(preset) {
                                    state.error =
                                        Some(format!("could not save the theme: {error:#}"));
                                }
                            }
                            actions.push(Action::FinishWizard);
                        }
                    } else {
                        let can_next = state.wizard_step_valid(step);
                        let next = ui.add_enabled(can_next, egui::Button::new("[>] next"));
                        if tooltip(next, "Go to the next step", t).clicked() {
                            state.wizard_step = Some(step.next());
                        }
                    }
                });
            });
        });

    egui::Panel::left("setup-steps")
        .exact_size(260.0)
        .frame(
            egui::Frame::new()
                .fill(t.panel)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(10, 8)),
        )
        .show(ui, |ui| {
            ui.label(
                RichText::new("nothing is assumed")
                    .size(m::TYPE_MICRO)
                    .color(t.faint),
            );
            ui.add_space(6.0);
            for candidate in WizardStep::steps() {
                let marker = if candidate == step {
                    "[>]"
                } else if candidate.index() < step.index() {
                    "[x]"
                } else {
                    "[ ]"
                };
                let color = if candidate == step {
                    t.bright
                } else if candidate.index() < step.index() {
                    t.accent
                } else {
                    t.faint
                };
                if ui
                    .add(
                        egui::Button::new(
                            RichText::new(format!(
                                "{marker} {}  {}",
                                candidate.index(),
                                candidate.label()
                            ))
                            .size(m::TYPE_LABEL)
                            .color(color),
                        )
                        .frame(false),
                    )
                    .clicked()
                {
                    state.wizard_step = Some(candidate);
                }
            }
            ui.add_space(6.0);
            ui.label(
                RichText::new("steps select by keyboard or mouse\nnext validates the current step")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        });

    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(t.chat)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(16, 10)),
        )
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    setup_step_content(ui, state, actions, t);
                });
        });
}

fn map_node(
    painter: &egui::Painter,
    rect: egui::Rect,
    title: &str,
    subtitle: &str,
    accent: Color32,
    fill: Color32,
    border: Color32,
) {
    painter.rect_filled(rect, egui::CornerRadius::ZERO, fill);
    painter.rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        Stroke::new(1.0, border),
        egui::StrokeKind::Inside,
    );
    painter.text(
        rect.center_top() + egui::vec2(0.0, 7.0),
        Align2::CENTER_TOP,
        title,
        FontId::monospace(m::TYPE_SMALL),
        accent,
    );
    if !subtitle.is_empty() {
        painter.text(
            rect.center_bottom() - egui::vec2(0.0, 7.0),
            Align2::CENTER_BOTTOM,
            subtitle,
            FontId::monospace(m::TYPE_MICRO),
            border,
        );
    }
}

fn draw_network_map_page(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    if ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
        state.screen = ScreenView::Settings;
        return;
    }
    if page_header(
        ui,
        "network-map-header",
        "network map: swarms and peers",
        "[x]",
        t,
    ) {
        state.screen = ScreenView::Settings;
        return;
    }

    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(t.bg)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(12, 8)),
        )
        .show(ui, |ui| {
            let (canvas_area, panel_area) = {
                let width = ui.available_width();
                let panel_width = 230.0_f32.min(width * 0.36);
                let canvas = egui::Rect::from_min_size(
                    ui.cursor().min,
                    egui::vec2(width - panel_width - 12.0, ui.available_height()),
                );
                let panel = egui::Rect::from_min_size(
                    egui::pos2(canvas.right() + 12.0, canvas.top()),
                    egui::vec2(panel_width, canvas.height()),
                );
                (canvas, panel)
            };

            let (canvas, _) = ui.allocate_exact_size(canvas_area.size(), Sense::hover());
            let painter = ui.painter().with_clip_rect(canvas);
            let facts = connection_facts(state);
            let name = state
                .identity
                .map(|author| state.display_name(author))
                .unwrap_or_else(|| "anonymous".to_string());

            let center_size = egui::vec2(160.0, 64.0);
            let center_rect = egui::Rect::from_center_size(
                canvas.center() - egui::vec2(0.0, 10.0),
                center_size,
            );
            map_node(
                &painter,
                center_rect,
                &format!("you / {name}"),
                &format!(
                    "this device · {} · {}",
                    facts.transport,
                    facts.epoch_label()
                ),
                t.accent,
                t.panel,
                t.accent,
            );

            let mut swarm_nodes: Vec<(String, String, egui::Rect)> = Vec::new();
            let swarms: Vec<_> = state
                .guilds
                .iter()
                .filter(|guild| !state.is_direct_guild(guild.id))
                .take(4)
                .collect();
            let positions = [
                egui::pos2(canvas.left() + canvas.width() * 0.17, canvas.top() + canvas.height() * 0.16),
                egui::pos2(canvas.left() + canvas.width() * 0.80, canvas.top() + canvas.height() * 0.16),
                egui::pos2(canvas.left() + canvas.width() * 0.17, canvas.top() + canvas.height() * 0.72),
                egui::pos2(canvas.left() + canvas.width() * 0.80, canvas.top() + canvas.height() * 0.72),
            ];
            for (index, guild) in swarms.iter().enumerate() {
                let rect = egui::Rect::from_center_size(positions[index], egui::vec2(180.0, 64.0));
                let selected = state.selected_guild == Some(guild.id);
                let peers = if selected { state.members.len() } else { 0 };
                let subtitle = if selected {
                    format!(
                        "{peers} peers · {}",
                        if state.is_online(guild.id) {
                            "direct"
                        } else {
                            "offline"
                        }
                    )
                } else {
                    "direct".to_string()
                };
                map_node(
                    &painter,
                    rect,
                    &guild.name,
                    &subtitle,
                    if selected { t.accent } else { t.text },
                    t.panel,
                    if selected { t.accent } else { t.border },
                );
                painter.line_segment(
                    [center_rect.center(), rect.center()],
                    Stroke::new(1.0, t.accent_dim),
                );
                swarm_nodes.push((guild.name.clone(), subtitle, rect));
            }

            for (index, conversation) in state.direct_messages.iter().take(1).enumerate() {
                let rect = egui::Rect::from_center_size(
                    positions[(index + 2).min(3)],
                    egui::vec2(180.0, 64.0),
                );
                let label = format!("dm: {}", state.dm_name(conversation));
                map_node(
                    &painter,
                    rect,
                    &label,
                    "direct · e2ee",
                    t.cyan,
                    t.panel,
                    t.border,
                );
                painter.line_segment(
                    [center_rect.center(), rect.center()],
                    Stroke::new(1.0, t.accent_dim),
                );
                swarm_nodes.push((label, "direct · e2ee".to_string(), rect));
            }

            if let Some((_, _, swarm_rect)) = swarm_nodes.first() {
                let members: Vec<_> = state
                    .members
                    .iter()
                    .filter(|member| Some(member.author) != state.identity)
                    .take(3)
                    .collect();
                for (index, member) in members.iter().enumerate() {
                    let offset = egui::vec2(
                        -40.0 + index as f32 * 52.0,
                        -52.0 - index as f32 * 8.0,
                    );
                    let rect = egui::Rect::from_center_size(
                        swarm_rect.center() + offset,
                        egui::vec2(96.0, 40.0),
                    );
                    map_node(
                        &painter,
                        rect,
                        &member.display_name,
                        "peer",
                        t.text,
                        t.panel,
                        t.border,
                    );
                    painter.line_segment(
                        [swarm_rect.center(), rect.center()],
                        Stroke::new(1.0, t.border),
                    );
                }
            }

            let legend = [
                ("ring: swarm", t.muted),
                ("dot: peer", t.muted),
                ("solid: direct", t.green),
                ("dashed: relayed", t.yellow),
                ("you: this device", t.accent),
            ];
            let mut y = canvas.bottom() - 12.0 - legend.len() as f32 * 13.0;
            for (text, color) in legend {
                painter.text(
                    egui::pos2(canvas.left() + 4.0, y),
                    Align2::LEFT_TOP,
                    text,
                    FontId::monospace(m::TYPE_MICRO),
                    color,
                );
                y += 13.0;
            }

            let mut panel_ui = ui.new_child(
                egui::UiBuilder::new()
                    .max_rect(panel_area)
                    .layout(egui::Layout::top_down(Align::Min)),
            );
            panel_ui.set_width(panel_area.width());
            panel_ui.label(
                RichText::new("connection")
                    .size(m::TYPE_LABEL)
                    .strong()
                    .color(t.bright),
            );
            panel_ui.label(
                RichText::new(facts.net_label())
                    .size(m::TYPE_SMALL)
                    .color(if facts.online { t.green } else { t.red }),
            );
            panel_ui.label(
                RichText::new(facts.peer_label())
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
            panel_ui.label(
                RichText::new(facts.transport)
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
            panel_ui.label(
                RichText::new(facts.epoch_label())
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
            if icon_text_button(ui, "r", "refresh", "Refresh this screen", t).clicked() {
                actions.push(Action::Refresh);
            }
            panel_ui.add_space(6.0);
            let swarms_heading = format!("swarms {}", swarm_nodes.len());
            section_header(&mut panel_ui, &swarms_heading, t);
            for (title, subtitle, _) in &swarm_nodes {
                panel_ui.label(RichText::new(title).size(m::TYPE_SMALL).color(t.text));
                panel_ui.label(RichText::new(subtitle).size(m::TYPE_MICRO).color(t.faint));
            }
            if visible(DetailItem::Transport, state.detail_level) {
                panel_ui.add_space(6.0);
                section_header(&mut panel_ui, "this device", t);
                if let Some(connection) = &state.connection {
                    if let Some(peer) = &connection.peer_id {
                        panel_ui.label(
                            RichText::new(format!("id {peer}"))
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                    for address in &connection.listen_addresses {
                        panel_ui.label(RichText::new(address).size(m::TYPE_MICRO).color(t.muted));
                    }
                } else {
                    panel_ui.label(
                        RichText::new("no connection snapshot")
                            .size(m::TYPE_MICRO)
                            .color(t.faint),
                    );
                }
            }
            panel_ui.add_space(6.0);
            for text in [
                "solid: direct link",
                "dashed: relayed link",
                "ring: swarm boundary",
                "dot: peer device",
            ] {
                panel_ui.label(RichText::new(text).size(m::TYPE_SMALL).color(t.muted));
            }
            panel_ui.add_space(6.0);
            panel_ui.label(
                RichText::new(
                    "the circle is the readable form of the same data as the TUI tree. solid links are direct.",
                )
                .size(m::TYPE_SMALL)
                .color(t.faint),
            );
        });
}

fn draw_diagnostics_page(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    if ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
        state.diagnostics_confirm_shutdown = false;
        state.screen = ScreenView::Settings;
        return;
    }
    if page_header(ui, "diagnostics-header", "diagnostics", "[x] close", t) {
        state.diagnostics_confirm_shutdown = false;
        state.screen = ScreenView::Settings;
        return;
    }

    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(t.chat)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(12, 8)),
        )
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.label(
                        RichText::new("diagnostics stay out of the main chat")
                            .size(m::TYPE_MICRO)
                            .color(t.muted),
                    );
                    ui.label(
                        RichText::new(
                            "the alert strip keeps one line; the log path, classes and detail live here. expert settings link to this screen.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                    ui.add_space(6.0);
                    section_header(ui, "error classes", t);
                    for (label, colour, text) in [
                        ("! bug", t.red, "a failure that names the daemon log"),
                        ("! warning", t.yellow, "an operational condition, not a failure banner"),
                        ("! security", t.magenta, "a security event"),
                        ("! policy", t.cyan, "a policy view or refusal"),
                        ("! error", t.bright, "a user-facing failure"),
                    ] {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(label).size(m::TYPE_MICRO).strong().color(colour));
                            ui.label(RichText::new(text).size(m::TYPE_MICRO).color(t.muted));
                        });
                    }
                    ui.add_space(6.0);
                    section_header(ui, "current alert", t);
                    match (&state.error, &state.notice) {
                        (Some(error), _) => {
                            let (kind, colour) =
                                alert_style(state.error_class, t);
                            ui.label(
                                RichText::new(format!("{kind}  {error}"))
                                    .size(m::TYPE_MICRO)
                                    .color(colour),
                            );
                            if let Some(log) = &state.error_log
                                && visible(DetailItem::Connection, state.detail_level)
                            {
                                ui.label(
                                    RichText::new(format!("log {log}"))
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                        }
                        (None, Some(notice)) => {
                            ui.label(
                                RichText::new(format!("notice  {notice}"))
                                    .size(m::TYPE_MICRO)
                                    .color(t.accent),
                            );
                        }
                        (None, None) => {
                            ui.label(
                                RichText::new("-- no current alert --")
                                    .size(m::TYPE_MICRO)
                                    .color(t.faint),
                            );
                        }
                    }
                    ui.add_space(6.0);
                    section_header(ui, "daemon", t);
                    ui.label(
                        RichText::new(format!(
                            "version   {}",
                            state.daemon_version.as_deref().unwrap_or("unknown")
                        ))
                        .size(m::TYPE_MICRO)
                        .color(t.text),
                    );
                    if visible(DetailItem::Connection, state.detail_level) {
                        if let Some(status) = &state.status {
                            ui.label(
                                RichText::new(format!("data      {}", status.data_dir))
                                    .size(m::TYPE_MICRO)
                                    .color(t.muted),
                            );
                            ui.label(
                                RichText::new(format!("socket    {}", status.socket))
                                    .size(m::TYPE_MICRO)
                                    .color(t.muted),
                            );
                        }
                        if let Some(log) = &state.error_log {
                            ui.label(
                                RichText::new(format!("log       {log}"))
                                    .size(m::TYPE_MICRO)
                                    .color(t.muted),
                            );
                        } else {
                            ui.label(
                                RichText::new("log       (no bug has named a path this session)")
                                    .size(m::TYPE_MICRO)
                                    .color(t.faint),
                            );
                        }
                    }
                    ui.add_space(6.0);
                    section_header(ui, "network", t);
                    let facts = connection_facts(state);
                    ui.label(
                        RichText::new(facts.net_label())
                            .size(m::TYPE_MICRO)
                            .color(if facts.online { t.green } else { t.red }),
                    );
                    if visible(DetailItem::Connection, state.detail_level) {
                        ui.label(
                            RichText::new(facts.peer_label())
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                    if visible(DetailItem::Transport, state.detail_level)
                        && let Some(connection) = &state.connection
                    {
                        for address in &connection.listen_addresses {
                            ui.label(RichText::new(address).size(m::TYPE_MICRO).color(t.muted));
                        }
                        for peer in &connection.peers {
                            ui.label(
                                RichText::new(format!(
                                    "{} {}",
                                    if peer.connected { "*" } else { "-" },
                                    peer.peer
                                ))
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                            );
                        }
                    }
                    if visible(DetailItem::MediaKeys, state.detail_level) {
                        ui.label(
                            RichText::new(facts.epoch_label())
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                    if visible(DetailItem::Policy, state.detail_level) {
                        ui.add_space(6.0);
                        section_header(ui, "policy (read-only)", t);
                        match &state.policy {
                            None => {
                                ui.label(
                                    RichText::new("not loaded yet")
                                        .size(m::TYPE_MICRO)
                                        .color(t.faint),
                                );
                            }
                            Some(view) => {
                                ui.label(
                                    RichText::new(format!(
                                        "guild {} / {}",
                                        view.guild.profile.name(),
                                        view.guild.topology.name()
                                    ))
                                    .size(m::TYPE_MICRO)
                                    .color(t.text),
                                );
                                for row in ovvc_frontend::policy_axis_rows(view) {
                                    ui.label(
                                        RichText::new(format!(
                                            "{:<16} guild {:<14} floor {:<14} effective {}{}",
                                            row.axis,
                                            row.guild,
                                            row.client_floor,
                                            row.effective,
                                            if row.raised { " *" } else { "" }
                                        ))
                                        .size(m::TYPE_MICRO)
                                        .color(if row.raised { t.yellow } else { t.muted }),
                                    );
                                }
                                ui.label(
                                    RichText::new("this is a read-only view")
                                        .size(m::TYPE_MICRO)
                                        .color(t.faint),
                                );
                            }
                        }
                    }
                    ui.add_space(6.0);
                    section_header(ui, "actions", t);
                    ui.horizontal_wrapped(|ui| {
                        if let Some(log) = &state.error_log
                            && icon_text_button(ui, "c", "copy log path", "Copy the daemon log path", t).clicked()
                        {
                            ui.ctx().copy_text(log.clone());
                            state.notice = Some("log path copied".to_string());
                        }
                        if icon_text_button(ui, "r", "refresh", "Refresh this screen", t).clicked() {
                            actions.push(Action::Refresh);
                        }
                        if state.diagnostics_confirm_shutdown {
                            if icon_text_button(ui, "!", "confirm shutdown", "Confirm stopping the daemon", t).clicked() {
                                state.diagnostics_confirm_shutdown = false;
                                actions.push(Action::ShutdownDaemon);
                            }
                            if icon_text_button(ui, "x", "cancel", "Cancel and close", t).clicked() {
                                state.diagnostics_confirm_shutdown = false;
                            }
                        } else if icon_text_button(ui, "!", "shutdown daemon", "Stop the daemon after confirming", t).clicked() {
                            state.diagnostics_confirm_shutdown = true;
                        }
                    });
                    ui.label(
                        RichText::new(
                            "diagnostics is the only place for the log path and the policy read-model note. the main chat stays clean.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.faint),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("TUI / diagnostics: /status /config /policy, same data, text only")
                            .size(m::TYPE_SMALL)
                            .color(t.faint),
                    );
                });
        });
}

// --- helpers ---------------------------------------------------------------

// The GUI's historical preview width lets the ellipsis extend past `max`; the
// terminal's bounded `ovvc_frontend::elide` keeps it inside the column budget,
// so the two are deliberately not the same function.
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

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_control::{ProfileSet, VoiceProfile};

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
            profile: VoiceProfile::Standard,
            allowed_profiles: ProfileSet::STANDARD,
            downlink_profile: None,
            media_key_schedule: ovvc_media::MediaKeySchedule::XWingV2,
            key_confirmed: true,
        }
    }

    #[test]
    fn the_visibility_table_pins_the_level_boundaries() {
        assert!(!visible(DetailItem::Pronouns, DetailLevel::Simple));
        assert!(visible(DetailItem::Pronouns, DetailLevel::Advanced));
        assert!(!visible(DetailItem::Diagnostics, DetailLevel::Advanced));
        assert!(visible(DetailItem::Diagnostics, DetailLevel::Expert));
        assert!(!visible(DetailItem::Policy, DetailLevel::Advanced));
        assert!(visible(DetailItem::Policy, DetailLevel::Expert));

        // The rail prose is generated from the same rows.
        assert_eq!(
            detail_prose(DetailLevel::Simple),
            "identity, avatar, bio, presence"
        );
        assert!(detail_prose(DetailLevel::Advanced).contains("pronouns"));
        assert!(detail_prose(DetailLevel::Advanced).contains("quiet hours"));
        assert!(detail_prose(DetailLevel::Expert).contains("media keys"));
        assert!(detail_prose(DetailLevel::Expert).contains("policy"));
    }

    #[test]
    fn alert_styles_separate_a_bug_from_an_operational_warning() {
        let palette = theme::Palette::default();
        let (bug_label, bug_colour) = alert_style(Some(ErrorClass::Bug), &palette);
        let (warning_label, warning_colour) = alert_style(Some(ErrorClass::Operational), &palette);
        let security_label = alert_style(Some(ErrorClass::Security), &palette).0;
        let user_label = alert_style(Some(ErrorClass::User), &palette).0;

        assert_eq!(bug_colour, palette.red);
        assert_eq!(warning_colour, palette.yellow);
        let labels = [bug_label, warning_label, security_label, user_label];
        for (index, label) in labels.iter().enumerate() {
            assert!(!label.is_empty());
            assert!(
                labels.iter().skip(index + 1).all(|other| other != label),
                "two conditions share the label {label:?}"
            );
        }

        let bug = alert_message(
            "an impossible state",
            Some(ErrorClass::Bug),
            Some("/tmp/ovvc/daemon.log"),
        );
        assert!(bug.contains("an impossible state"));
        assert!(bug.contains("/tmp/ovvc/daemon.log"));
        let warning = alert_message(
            "peer 3f2a went offline",
            Some(ErrorClass::Operational),
            Some("/tmp/ovvc/daemon.log"),
        );
        assert_eq!(
            warning, "peer 3f2a went offline",
            "only a bug names the log"
        );
    }

    #[test]
    fn the_voice_link_line_shows_transport_quality_and_relay_state() {
        let direct = voice_link_line(&stats("webrtc", 35, 12, false));
        assert!(direct.contains("webrtc"), "{direct}");
        assert!(direct.contains("rtt=35"), "{direct}");
        assert!(direct.contains("lost=12"), "{direct}");
        assert!(direct.contains("direct"), "{direct}");

        let relayed = voice_link_line(&stats("webrtc", 80, 3, true));
        assert!(relayed.contains("rtt=80"), "{relayed}");
        assert!(relayed.contains("lost=3"), "{relayed}");
        assert!(relayed.contains("relayed"), "{relayed}");
    }

    #[test]
    fn the_libp2p_fallback_marks_rtp_counters_and_relay_state_unavailable() {
        let line = voice_link_line(&stats("libp2p", 0, 0, false));
        assert!(line.contains("libp2p"), "{line}");
        assert!(line.contains("rtt=-"), "{line}");
        assert!(line.contains("lost=-"), "{line}");
        assert!(line.contains("relay=unknown"), "{line}");
    }

    #[test]
    fn the_voice_e2ee_line_shows_the_epoch_and_names_a_missing_key() {
        let audio = stats("webrtc", 35, 0, false);
        let active = voice_e2ee_line(&audio);
        assert!(active.contains("epoch=1"), "{active}");
        assert!(!active.contains("media key"), "{active}");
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
        let error = voice_e2ee_error(&failing).expect("dropped frames must be reported");
        assert!(error.contains("3"), "{error}");
        assert!(error.contains("key"), "{error}");
        assert!(error.contains("epoch"), "{error}");
    }

    #[test]
    fn a_star_topology_names_the_media_path_and_key_rule() {
        let root = AuthorId([1; 32]);
        let peer = AuthorId([2; 32]);
        let star = ovvc_control::CallTopology::Star {
            hub: root,
            leaves: vec![peer],
        };
        assert_eq!(voice_topology(&ovvc_control::CallTopology::Mesh), "mesh");
        assert_eq!(voice_topology(&star), "star");
        // The media path and key rule come from the shared frontend label.
        let star_line = ovvc_frontend::media_label(&star, ovvc_core::HubPolicy::elected());
        assert!(star_line.contains("star"), "{star_line}");
        assert!(star_line.contains("1 leaf"), "{star_line}");
        assert!(star_line.contains("leaf->hub"), "{star_line}");
        assert!(!star_line.contains("forwarding pending"), "{star_line}");
        assert!(!star_line.contains("all-pairs"), "{star_line}");
        let mesh_line = ovvc_frontend::media_label(
            &ovvc_control::CallTopology::Mesh,
            ovvc_core::HubPolicy::elected(),
        );
        assert!(mesh_line.contains("mesh"), "{mesh_line}");
        assert!(mesh_line.contains("all-pairs"), "{mesh_line}");
    }
}
