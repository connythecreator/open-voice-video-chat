//! egui rendering. Every interaction is expressed as an [`Action`]; this module
//! never talks to the daemon itself, which is what lets the headless tests run
//! the whole layout without a runtime.
//!
//! The layout follows a terminal rather than a chat app: numbered guild tabs,
//! a monospace transcript with `<author>` prefixes, an input line with a `>`
//! prompt, and a status bar along the bottom. All colours come from the
//! [`theme::Palette`] installed for the context.

use crate::widgets::{
    Icon, Tone, bordered_button, bracket_button, field_frame, focus_ring, icon_button,
    icon_button_colored, icon_button_enabled, icon_text_button, option_button, primary_button,
    row_divider, separator, tooltip,
};
use egui::text::LayoutJob;
use egui::{Align, Align2, Color32, FontFamily, FontId, RichText, Sense, Stroke, TextFormat};
use ovvc_control::{PresenceStatus, VoiceMemberState, VoiceSnapshot, now_ms};
use ovvc_core::{
    AuthorId, ChannelId, ChannelKind, ChannelView, ErrorClass, EventId, GuildId, GuildMeta,
    MAX_PROFILE_ABOUT_BYTES, MAX_PROFILE_LINK_BYTES, MAX_PROFILE_LINKS, MAX_ROLE_NAME_BYTES,
    MAX_ROLE_POSITION, MAX_ROLES_PER_GUILD, Role, RoleId, ThreadView, everyone_role_id,
};
use ovvc_frontend::{Presence, format_date, reaction_label};
use ovvc_ipc::{
    AudioDeviceDto, CAP_COMMUNE_DELETE, FriendState, PolicyView, PresencePolicy, RequestPolicy,
    SearchHit, VoiceAudioStats,
};

use crate::markdown;
use crate::metrics as m;
use crate::motion;
use crate::preferences;
use crate::state::{
    Action, AppState, DetailLevel, Dialog, MessageView, PERMISSION_ROWS, PermissionGroup,
    ROLE_WRITE_MISSING, ScreenView, SettingsFocus, SettingsScope, SettingsTab, WizardCommune,
    WizardStep, permission_summary, short_id,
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
    Connection,
    Theme,
    Notifications,
    QuietHours,
    MemberPanelDefault,
    NetworkAddresses,
    Roles,
    Diagnostics,
    Policy,
}

struct DetailRow {
    item: DetailItem,
    min: DetailLevel,
    /// The word used in the generated level prose. Only the settings tests
    /// read this now that the rail no longer restates the level table.
    #[allow(dead_code)]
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
        item: DetailItem::Roles,
        min: DetailLevel::Expert,
        label: "roles",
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

/// The list a level reveals, generated from the table. Kept for the settings
/// unit tests; the rail no longer draws it.
#[allow(dead_code)]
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
    if state.screen != ScreenView::Chat
        && !matches!(
            state.screen,
            ScreenView::Settings | ScreenView::CommuneSettings
        )
    {
        close_underlying_dialogs(state);
    }
    match state.screen {
        ScreenView::Chat => {}
        ScreenView::Settings | ScreenView::CommuneSettings => {
            draw_settings_page(ui, state, actions, &t);
            // Settings can open a leave/delete confirmation. The dialog layer
            // belongs to the whole window, not only to chat.
            draw_dialogs(ui.ctx(), state, actions, &t);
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
    draw_share_fullscreen(&ctx, state, actions, &t);
}

/// Show the local or first shared screen over the whole window.
///
/// This is an in-window surface rather than a second viewport: it keeps the
/// call's audio and controls in the same context, and Escape returns to the
/// call. It draws last so no panel paints over it.
fn draw_share_fullscreen(
    ctx: &egui::Context,
    state: &mut AppState,
    _actions: &mut [Action],
    t: &theme::Palette,
) {
    if !state.voice.screen_fullscreen {
        return;
    }
    let author = state
        .identity
        .filter(|author| state.voice.local_state(*author).screen_share)
        .or_else(|| {
            let channel = state.voice.channel?;
            let snapshot = state.voice.snapshots.get(&channel)?;
            snapshot
                .members
                .iter()
                .find(|member| member.state.screen_share)
                .map(|member| member.author)
        });
    let Some(author) = author else {
        // The share ended while the viewer was open.
        state.voice.screen_fullscreen = false;
        return;
    };

    let mut exit = false;
    egui::Area::new(egui::Id::unique("share-fullscreen"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(0.0, 0.0))
        .show(ctx, |ui| {
            let screen = ctx.content_rect();
            ui.set_min_size(screen.size());
            ui.painter()
                .rect_filled(screen, egui::CornerRadius::ZERO, t.bg);
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(screen.shrink(10.0))
                    .layout(egui::Layout::top_down(egui::Align::Min)),
                |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new("screen share")
                                .size(m::TYPE_HEADING)
                                .strong()
                                .color(t.bright),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if option_button(ui, "[x] exit", "exit fullscreen share", false, t)
                                .clicked()
                            {
                                exit = true;
                            }
                        });
                    });
                    ui.add_space(8.0);
                    if let Some(texture) =
                        preview_texture(ui, state, author, ovvc_ipc::VideoSourceKind::Screen)
                    {
                        let [width, height] = texture.resolution();
                        let aspect = width as f32 / height.max(1) as f32;
                        let size = fit_within_size(ui.available_size(), aspect);
                        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                        ui.painter().image(
                            texture.id(),
                            rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                RichText::new("waiting for the first screen frame")
                                    .size(m::TYPE_BODY_READ)
                                    .color(t.muted),
                            );
                        });
                    }
                },
            );
        });

    if exit || ctx.input(|input| input.key_pressed(egui::Key::Escape)) {
        state.voice.screen_fullscreen = false;
    }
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
                ui.label(RichText::new("//").size(m::TYPE_SMALL).color(t.muted));
                if state.streamer_mode {
                    ui.label(
                        RichText::new("[streamer]")
                            .size(m::TYPE_SMALL)
                            .strong()
                            .color(t.yellow),
                    )
                    .on_hover_text("streamer mode hides invite addresses, codes and your id");
                }
                ui.add_space(6.0);

                // `[members]` and `[config]` have moved into the member rail:
                // `[M]` in its header and the painted settings icon in the user card.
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

/// A one-line strip for the last piece of information.
///
/// The strip is for transient notices only. Errors live in the bounded error
/// list and the `errors` dialog, because a raw daemon message can name an
/// author, a peer, a socket or a path and must never be painted here. Notices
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

fn draw_alerts(ui: &mut egui::Ui, state: &mut AppState, t: &theme::Palette) {
    let Some(text) = state.notice.clone() else {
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
                    RichText::new("notice")
                        .size(m::TYPE_SMALL)
                        .strong()
                        .color(t.accent),
                );
                ui.label(RichText::new(text).size(m::TYPE_SMALL).color(t.text));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if icon_text_button(ui, "x", "dismiss", "Dismiss this notice", t).clicked() {
                        state.notice = None;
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
                if icon_button(ui, Icon::Add, "create commune", "Create a commune", t).clicked() {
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

fn draw_status_bar(ui: &mut egui::Ui, state: &mut AppState, t: &theme::Palette) {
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
                    ui.label(RichText::new("! offline").size(m::TYPE_SMALL).color(t.red));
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
                            .color(t.muted),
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
                            .color(t.muted),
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
                    // One control for the whole error list, present only while
                    // there is something to show. The count is the number of
                    // distinct open codes; the colour is the worst class.
                    if !state.error_entries.is_empty() {
                        let label = format!("Errors, {} open", state.error_entries.len());
                        let colour = worst_error_colour(state, t);
                        if icon_button_colored(
                            ui,
                            Icon::Errors,
                            &label,
                            "Open the error list",
                            colour,
                            t,
                        )
                        .clicked()
                        {
                            state.error_selected = state
                                .error_entries
                                .first()
                                .map(|entry| entry.code.to_string());
                            state.dialog = Dialog::Errors;
                        }
                    }
                });
            });
        });
}

/// The colour of the footer error control: red for a bug or security event,
/// yellow for policy or an operational condition, muted for user input.
fn worst_error_colour(state: &AppState, t: &theme::Palette) -> Color32 {
    let mut worst = 0u8;
    for entry in &state.error_entries {
        let Some(code) = ovvc_frontend::error_code_by_id(entry.code) else {
            continue;
        };
        let rank = match code.class {
            ErrorClass::Bug | ErrorClass::Security => 2,
            ErrorClass::Policy | ErrorClass::Operational => 1,
            ErrorClass::User => 0,
        };
        worst = worst.max(rank);
    }
    match worst {
        2 => t.red,
        1 => t.yellow,
        _ => t.muted,
    }
}

/// The last time an error was seen, as a UTC date and minute. The dialog has
/// no clock of its own, and a relative phrase would need a repaint per second.
fn error_time(at_ms: u64) -> String {
    let seconds = at_ms / 1000;
    let minute = ((seconds % 86_400) / 60) as u16;
    format!(
        "{} {}",
        ovvc_frontend::format_date(seconds),
        ovvc_frontend::format_minute(minute)
    )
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
            // Commune administration belongs with the commune, above the text
            // and voice channels. Personal settings are a separate window and
            // never appear in this nav.
            if !direct && state.selected_guild.is_some() && commune_settings_row(ui, t).clicked() {
                state.settings_tab = SettingsTab::Overview;
                state.settings_search.clear();
                state.screen = ScreenView::CommuneSettings;
            }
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
                                .color(t.muted),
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
                                    .color(t.muted),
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

/// The commune settings entry above the channel tree. It is a real icon and a
/// full-width row, not a bracketed pseudo-accelerator.
fn commune_settings_row(ui: &mut egui::Ui, t: &theme::Palette) -> egui::Response {
    let row_height = m::INTERACT_H.max(preferences::row_height(ui.ctx()));
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(ui.available_width(), row_height), Sense::click());
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label("commune settings");
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            response.hovered(),
            motion::select_time(ui.ctx()),
        );
        let fill = motion::blend(Color32::TRANSPARENT, t.hover, hover);
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, fill);
        let icon = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 12.0, rect.center().y),
            egui::vec2(14.0, 14.0),
        );
        crate::widgets::paint_icon(ui.painter(), icon, Icon::Settings, t.muted);
        ui.painter().text(
            egui::pos2(rect.left() + 26.0, rect.center().y),
            Align2::LEFT_CENTER,
            "commune settings",
            FontId::monospace(m::TYPE_SMALL),
            t.text,
        );
    }
    focus_ring(ui, &response, t);
    tooltip(response, "Commune settings: overview, roles and plugins", t)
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
                        .color(t.muted),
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
                                .color(t.muted),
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
                        // While this member is in the local call, a right-click
                        // sets only their playback volume in the mix.
                        let in_call = state
                            .voice
                            .channel
                            .and_then(|channel| state.voice.snapshots.get(&channel))
                            .map(|snapshot| {
                                snapshot
                                    .members
                                    .iter()
                                    .any(|peer| peer.author == member.author)
                            })
                            .unwrap_or(false);
                        if in_call && !state.is_self(member.author) {
                            response.context_menu(|ui| {
                                let current =
                                    *state.voice.user_volumes.get(&member.author).unwrap_or(&100);
                                ui.label(
                                    RichText::new(format!("{} volume", member.display_name))
                                        .size(m::TYPE_SMALL)
                                        .color(t.muted),
                                );
                                ui.horizontal(|ui| {
                                    if option_button(
                                        ui,
                                        "[ - ]",
                                        "decrease this member's volume",
                                        false,
                                        t,
                                    )
                                    .clicked()
                                        && current > 0
                                    {
                                        actions.push(Action::SetUserVolume {
                                            author: member.author,
                                            volume_percent: current.saturating_sub(10),
                                        });
                                        ui.close();
                                    }
                                    ui.label(
                                        RichText::new(format!("{current}%"))
                                            .size(m::TYPE_SMALL)
                                            .color(t.text),
                                    );
                                    if option_button(
                                        ui,
                                        "[ + ]",
                                        "increase this member's volume",
                                        false,
                                        t,
                                    )
                                    .clicked()
                                        && current < 200
                                    {
                                        actions.push(Action::SetUserVolume {
                                            author: member.author,
                                            volume_percent: (current + 10).min(200),
                                        });
                                        ui.close();
                                    }
                                });
                            });
                        }
                    }
                });

            // Advanced adds one connection block at the bottom of the rail. It
            // names only the plain connection state; cryptographic and
            // transport detail stays in the log and `ovvc doctor`.
            if visible(DetailItem::Connection, state.detail_level) {
                connection_block(ui, state, t);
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
                "{} {}  ! offline",
                Presence::from(PresenceStatus::Offline).glyph(),
                Presence::from(PresenceStatus::Offline).name()
            ))
            .size(m::TYPE_MICRO)
            .color(t.red),
        );
    }

    let settings_rect = egui::Rect::from_min_size(
        egui::pos2(rect.right() - 30.0, rect.top() + 5.0),
        egui::vec2(24.0, 24.0),
    );
    let mut settings_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(settings_rect)
            .layout(egui::Layout::left_to_right(Align::Center)),
    );
    if icon_button(
        &mut settings_ui,
        Icon::Appearance,
        "settings",
        "Open your settings",
        t,
    )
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

/// The one connection block on a chat or DM screen. It says whether the
/// window is connected and how many peers are present; trust, key and
/// transport detail stay in the log and `ovvc doctor`.
fn connection_block(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    ui.add_space(6.0);
    section_header(ui, "connection", t);
    let facts = connection_facts(state);
    let status = if state.connect_requested.is_some() {
        "reconnecting…"
    } else {
        facts.status_word()
    };
    ui.label(
        RichText::new(status)
            .size(m::TYPE_MICRO)
            .color(if facts.online { t.green } else { t.muted }),
    );
    if facts.online {
        ui.label(
            RichText::new(facts.peer_label())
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
                .size(m::TYPE_MICRO)
                .strong()
                .color(t.accent),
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
            if let Some((channel_id, _channel_name, kind)) = selected {
                match kind {
                    ChannelKind::Voice => {
                        // The call owns the full central column above the
                        // composer: the stage fills the height and the member
                        // listing sits at the bottom, next to the composer.
                        draw_voice_panel(ui, state, channel_id, actions, t);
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
                                .color(t.muted),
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
                                    "there is more history here than this account can see",
                                )
                                .size(t.small)
                                .color(t.muted),
                            );
                        });
                    }
                    if state.history_filtered && !state.messages.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.label(
                                RichText::new("-- older history is not visible to this account --")
                                    .size(t.small)
                                    .color(t.muted),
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
                                    .color(t.muted),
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
                .color(t.muted),
        );
        ui.add_space(6.0);
        ui.add(egui::Label::new(RichText::new(refusal).size(t.small).color(t.muted)).wrap());
        ui.add_space(4.0);
        ui.label(
            RichText::new("ask a role holder for view channel in this channel")
                .size(t.small)
                .color(t.muted),
        );
        ui.add_space(8.0);
        if icon_text_button(ui, "r", "retry", "Reload this channel", t).clicked() {
            actions.push(Action::RetryChannelAccess {
                guild_id,
                channel_id,
            });
        }
        if retrying {
            ui.label(
                RichText::new("-- reloading this channel --")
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
        if icon_text_button(ui, "r", "retry", "Reload this channel", t).clicked() {
            actions.push(Action::RetryChannelAccess {
                guild_id,
                channel_id,
            });
        }
        if retrying {
            ui.label(
                RichText::new("-- reloading this channel --")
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
                .color(t.muted),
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
            if icon_text_button(ui, "r", "retry", "Retry", t).clicked() {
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
                    "it may still be starting; retry, or pick another commune",
                )
                .size(m::TYPE_LABEL)
                .color(t.muted),
            );
            ui.add_space(10.0);
            if icon_text_button(ui, "r", "retry", "Retry", t).clicked() {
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
    });

    #[cfg(feature = "unbacked-ui")]
    if joined_here && voice_flag_button(ui, "share", state.voice.source_picker_open, t).clicked() {
        state.voice.source_picker_open = !state.voice.source_picker_open;
    }

    if !joined_here {
        ui.label(
            RichText::new(
                "not in this call; the flags above are remembered and published when you join",
            )
            .size(m::TYPE_MICRO)
            .color(t.muted),
        );
    } else if push_to_talk {
        ui.label(
            RichText::new("push-to-talk is on: hold F8 to transmit")
                .size(m::TYPE_MICRO)
                .color(t.muted),
        );
    }

    let Some(snapshot) = snapshot else {
        ui.label(
            RichText::new("-- no call in progress --")
                .size(t.small)
                .color(t.muted),
        );
        return;
    };

    if joined_here {
        // One plain line about audio. Transport, key and topology detail stay
        // in the log and `ovvc doctor`; it is not repeated here at any level.
        if let Some(audio) = &audio {
            let (status, healthy) = audio_status(audio);
            ui.label(RichText::new(status).size(m::TYPE_MICRO).color(if healthy {
                t.green
            } else {
                t.red
            }));
        }
        if audio.is_none() && state.voice.error.is_some() {
            ui.label(
                RichText::new("audio is not reaching you")
                    .size(m::TYPE_MICRO)
                    .color(t.red),
            );
        }
        // The stage fills the column; the listing is the bottom strip next to
        // the composer, so a caption can never sit under the member rail.
        let listing = call_listing_height(snapshot.members.len());
        let stage = (ui.available_height() - listing - 6.0).max(160.0);
        draw_call_stage(ui, state, Some(&snapshot), t, stage);
        draw_call_listing(ui, state, &snapshot, t);
        return;
    }

    // Not joined: the roster is the only home for the call's members.
    ui.add_space(4.0);
    section_header(ui, "members", t);
    for member in &snapshot.members {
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

fn call_listing_height(members: usize) -> f32 {
    if members == 0 {
        0.0
    } else {
        22.0 + 17.0 * members.min(4) as f32
    }
}

fn draw_call_listing(
    ui: &mut egui::Ui,
    state: &AppState,
    snapshot: &VoiceSnapshot,
    t: &theme::Palette,
) {
    section_header(ui, "in this call", t);
    egui::ScrollArea::vertical()
        .id_salt("call-listing")
        .max_height(70.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for member in &snapshot.members {
                let markers = voice_markers(member.state);
                let mut line = state.display_name(member.author);
                if !markers.is_empty() {
                    line.push(' ');
                    line.push_str(&markers);
                }
                if state.identity == Some(member.author) {
                    line.push_str(" [you]");
                }
                ui.label(
                    RichText::new(line)
                        .size(m::TYPE_SMALL)
                        .color(if member.state.speaking {
                            t.bright
                        } else {
                            t.text
                        }),
                );
            }
        });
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

/// Fit an aspect inside an available rectangle, preserving the shape.
fn fit_within_size(available: egui::Vec2, aspect: f32) -> egui::Vec2 {
    if !aspect.is_finite() || aspect <= 0.0 {
        return egui::vec2(available.x.max(1.0), available.y.max(1.0));
    }
    let width = available.x.max(1.0);
    let height = width / aspect;
    if height <= available.y.max(1.0) {
        egui::vec2(width, height)
    } else {
        let height = available.y.max(1.0);
        egui::vec2((height * aspect).max(1.0), height)
    }
}

/// The aspect of the last frame for a source, 16:9 until the first frame.
fn video_aspect(
    state: &AppState,
    author: ovvc_core::AuthorId,
    source: ovvc_ipc::VideoSourceKind,
) -> f32 {
    state
        .voice
        .videos
        .get(&(author, source))
        .filter(|preview| preview.width > 0 && preview.height > 0)
        .map(|preview| preview.width as f32 / preview.height as f32)
        .unwrap_or(16.0 / 9.0)
}

pub(crate) fn draw_call_stage(
    ui: &mut egui::Ui,
    state: &mut AppState,
    snapshot: Option<&VoiceSnapshot>,
    t: &theme::Palette,
    height: f32,
) {
    let Some(snapshot) = snapshot else {
        return;
    };
    if snapshot.members.is_empty() {
        return;
    }
    let width = ui.available_width();
    let height = height.max(80.0);
    if width <= 0.0 {
        return;
    }

    if let Some(sharer) = snapshot
        .members
        .iter()
        .find(|member| member.state.screen_share)
    {
        let texture = preview_texture(ui, state, sharer.author, ovvc_ipc::VideoSourceKind::Screen);
        let aspect = texture
            .as_ref()
            .map(|texture| {
                let [width, height] = texture.resolution();
                width as f32 / height.max(1) as f32
            })
            .unwrap_or_else(|| {
                video_aspect(state, sharer.author, ovvc_ipc::VideoSourceKind::Screen)
            });
        let (stage, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
        let painter = ui.painter().clone();
        // The bars belong to the call surface; the image keeps its own shape.
        painter.rect_filled(stage, egui::CornerRadius::ZERO, t.bg);
        let rect = egui::Rect::from_center_size(
            stage.center(),
            fit_within_size(stage.size() - egui::vec2(2.0, 2.0), aspect),
        );
        painter.rect_filled(rect, egui::CornerRadius::ZERO, t.input);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0, t.border),
            egui::StrokeKind::Inside,
        );
        if let Some(texture) = texture {
            painter.image(
                texture.id(),
                rect.shrink(1.0),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                "waiting for the screen",
                FontId::monospace(m::TYPE_SMALL),
                t.muted,
            );
        }
        let caption = format!("[sharing] {}", state.display_name(sharer.author));
        painter.text(
            rect.left_top() + egui::vec2(6.0, 6.0),
            Align2::LEFT_TOP,
            elide(&caption, 40),
            FontId::monospace(m::TYPE_SMALL),
            t.cyan,
        );
        let response = ui.interact(stage, ui.scope_id().with("share-stage"), Sense::hover());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, false, &caption));
        return;
    }

    let members: Vec<_> = snapshot.members.iter().collect();
    let count = members.len();
    let cols = if count <= 1 {
        1
    } else if count <= 4 {
        2
    } else {
        3
    };
    let rows = count.div_ceil(cols);
    let gap = 6.0;
    let tile_w = ((width - gap * (cols.saturating_sub(1)) as f32) / cols as f32).max(80.0);
    let tile_h = ((height - gap * (rows.saturating_sub(1)) as f32) / rows as f32).max(70.0);
    let (grid, _) = ui.allocate_exact_size(egui::vec2(width, height), Sense::hover());
    let painter = ui.painter().clone();
    for (index, member) in members.iter().enumerate() {
        let col = index % cols;
        let row = index / cols;
        let rect = egui::Rect::from_min_size(
            grid.min + egui::vec2(col as f32 * (tile_w + gap), row as f32 * (tile_h + gap)),
            egui::vec2(tile_w, tile_h),
        );
        painter.rect_filled(rect, egui::CornerRadius::ZERO, t.input);
        painter.rect_stroke(
            rect,
            egui::CornerRadius::ZERO,
            Stroke::new(1.0, t.border),
            egui::StrokeKind::Inside,
        );
        let name = state.display_name(member.author);
        let caption_h = 18.0;
        let inner = egui::Rect::from_min_max(
            rect.min + egui::vec2(4.0, 4.0),
            egui::pos2(rect.right() - 4.0, rect.bottom() - caption_h),
        );
        let texture = if member.state.video {
            preview_texture(ui, state, member.author, ovvc_ipc::VideoSourceKind::Camera)
        } else {
            None
        };
        let aspect = texture
            .as_ref()
            .map(|texture| {
                let [width, height] = texture.resolution();
                width as f32 / height.max(1) as f32
            })
            .unwrap_or_else(|| {
                video_aspect(state, member.author, ovvc_ipc::VideoSourceKind::Camera)
            });
        let image_rect =
            egui::Rect::from_center_size(inner.center(), fit_within_size(inner.size(), aspect));
        if let Some(texture) = texture {
            painter.image(
                texture.id(),
                image_rect,
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
        } else {
            let initial = name.chars().next().unwrap_or('?').to_string();
            painter.text(
                image_rect.center(),
                Align2::CENTER_CENTER,
                initial,
                FontId::monospace(m::TYPE_DISPLAY),
                t.accent,
            );
        }
        let markers = voice_markers(member.state);
        let mut caption = name;
        if !markers.is_empty() {
            caption.push(' ');
            caption.push_str(&markers);
        }
        if state.identity == Some(member.author) {
            caption.push_str(" [you]");
        }
        // The speaking indicator is a vertical spectrum rising from the base of
        // the tile; the caption sits at the top so the bars have the base clear.
        if member.state.speaking {
            let time = ui.input(|input| input.time);
            let energy = if state.identity == Some(member.author) {
                state
                    .voice
                    .audio
                    .as_ref()
                    .map(|audio| (audio.rms / 4000.0).clamp(0.0, 1.0))
                    .unwrap_or(0.5)
            } else {
                0.5
            };
            draw_speaking_spectrum(&painter, rect, energy, time, t);
        }
        let caption = elide(&caption, (((tile_w - 12.0) / 7.0) as usize).max(8));
        painter.text(
            rect.left_top() + egui::vec2(6.0, 5.0),
            Align2::LEFT_TOP,
            &caption,
            FontId::monospace(m::TYPE_SMALL),
            if member.state.speaking {
                t.bright
            } else {
                t.text
            },
        );
        let response = ui.interact(
            rect,
            ui.scope_id().with(("voice-tile", index)),
            Sense::hover(),
        );
        let label = caption.clone();
        response.widget_info(move || egui::WidgetInfo::labeled(egui::Role::Label, false, &label));
    }
}

/// Draw the speaking indicator: a vertical spectrum of bars rising from the
/// base of a participant tile.
///
/// `energy` is the call's current level in `0.0..=1.0`; it scales the bars so a
/// louder speaker reads taller. A slow ripple and an envelope give the row the
/// shape of an FFT rather than a flat meter. The bars are clipped to the tile,
/// so they never spill over the caption or the neighbouring tile.
fn draw_speaking_spectrum(
    painter: &egui::Painter,
    rect: egui::Rect,
    energy: f32,
    time: f64,
    t: &theme::Palette,
) {
    const BARS: usize = 26;
    const GAP: f32 = 3.0;
    const INSET: f32 = 8.0;

    let span = (rect.width() - INSET * 2.0).max(0.0);
    let bar_w = ((span - GAP * (BARS as f32 - 1.0)) / BARS as f32).max(1.0);
    let base = rect.bottom() - 2.0;
    let max_h = (rect.height() * 0.46).max(8.0);
    let level = energy.clamp(0.0, 1.0);
    // Even a quiet speaker keeps a visible baseline so the card reads as
    // "this person is talking", not as a dead meter.
    let gain = 0.40 + 0.60 * level;
    let clipped = painter.with_clip_rect(rect.shrink(1.0));
    for index in 0..BARS {
        let x = rect.left() + INSET + index as f32 * (bar_w + GAP);
        let u = index as f32 / (BARS - 1) as f32;
        // A soft peak left of centre, falling toward the edges.
        let envelope = 0.30 + 0.70 * (1.0 - ((u - 0.32).abs() * 1.7)).clamp(0.0, 1.0);
        let phase = time as f32 * 6.0 + index as f32 * 0.9;
        let ripple = (0.30 + 0.45 * phase.sin().abs() + 0.25 * (phase * 1.7).sin().abs()).min(1.0);
        let height = (max_h * gain * envelope * ripple).max(2.0);
        let bar =
            egui::Rect::from_min_max(egui::pos2(x, base - height), egui::pos2(x + bar_w, base));
        clipped.rect_filled(bar, egui::CornerRadius::ZERO, t.green);
    }
}

#[cfg(test)]
fn voice_topology(topology: &ovvc_control::CallTopology) -> &'static str {
    match topology {
        ovvc_control::CallTopology::Mesh => "mesh",
        ovvc_control::CallTopology::Star { .. } => "star",
    }
}

/// The one sentence a call gets about its audio. It names only whether audio
/// arrives. Key state, epoch, transport and dropped-frame counts stay in the
/// daemon log and `ovvc doctor`.
pub(crate) fn audio_status(audio: &VoiceAudioStats) -> (String, bool) {
    if audio.e2ee_errors > 0 {
        (
            "audio is not reaching you; some audio was dropped".to_string(),
            false,
        )
    } else if audio.backend == "null" {
        // A silent backend can still seal and forward nothing; saying "audio
        // is flowing" would claim a microphone the call never opened.
        (
            "no live microphone or speaker; the call is silent".to_string(),
            false,
        )
    } else if audio.e2ee && audio.epoch > 0 {
        ("audio is flowing".to_string(), true)
    } else {
        ("audio is not reaching you".to_string(), false)
    }
}

fn voice_markers(state: VoiceMemberState) -> String {
    let mut markers = String::new();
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
                                ui.label(RichText::new("[edited]").size(t.small).color(t.muted));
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
                                    .color(t.muted),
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
#[allow(clippy::too_many_arguments)]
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
        && let Some(channel) = channel_id
        && (!state.dm.open || Some(channel) != state.dm.channel)
    {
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
        let source = image.resolution_vec2();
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
                    if icon_button(ui, Icon::Close, "cancel", "Cancel the reply", t).clicked() {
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
                    if icon_button(ui, Icon::Close, "cancel", "Cancel the edit", t).clicked() {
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
                        if icon_button(ui, Icon::Delete, "remove", "Remove this file", t).clicked() {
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
        Dialog::LeaveGuild => "leave commune",
        Dialog::DeleteGuild => "delete commune from this device",
        Dialog::Errors => "errors",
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
            Dialog::Errors => 560.0,
            _ => 420.0,
        })
        .max_width(match state.dialog {
            Dialog::Profile => 460.0,
            Dialog::Errors => 560.0,
            _ => 520.0,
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
                            .color(t.muted),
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
                        .color(t.muted),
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
                                    "no shareable address yet: wait a moment for a listener, or set the public invite address in settings > network.",
                                )
                                .size(m::TYPE_MICRO)
                                .color(t.yellow),
                            );
                        }
                        if !addresses.is_empty() {
                            if state.streamer_mode {
                                ui.label(
                                    RichText::new("[ addresses hidden while streaming ]")
                                        .size(m::TYPE_MICRO)
                                        .color(t.yellow),
                                );
                            } else {
                                for address in &addresses {
                                    ui.label(
                                        RichText::new(format!("  {address}"))
                                            .size(m::TYPE_MICRO)
                                            .color(t.muted),
                                    );
                                }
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
                            .color(t.muted),
                        );
                    } else if state.streamer_mode {
                        ui.label(
                            RichText::new("[ invite code hidden while streaming ]")
                                .size(m::TYPE_SMALL)
                                .color(t.yellow),
                        );
                        ui.label(
                            RichText::new("turn streamer mode off in settings > privacy to copy it")
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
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
                            .color(t.muted),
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
                Dialog::LeaveGuild => {
                    let name = state
                        .commune_action
                        .and_then(|guild_id| {
                            state
                                .guilds
                                .iter()
                                .find(|guild| guild.id == guild_id)
                        })
                        .map(|guild| guild.name.clone())
                        .unwrap_or_else(|| "this commune".to_string());
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Leave {name}? The history stays on this device; rejoin with an invite."
                            ))
                            .size(m::TYPE_SMALL)
                            .color(t.text),
                        )
                        .wrap(),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if primary_button(ui, "[ leave commune ]", t).clicked() {
                            if let Some(guild_id) = state.commune_action {
                                actions.push(Action::LeaveGuild { guild_id });
                            }
                            state.dialog = Dialog::None;
                        }
                        if option_button(ui, "cancel", "Keep the commune", false, t).clicked() {
                            state.dialog = Dialog::None;
                        }
                    });
                }
                Dialog::DeleteGuild => {
                    let name = state
                        .commune_action
                        .and_then(|guild_id| {
                            state
                                .guilds
                                .iter()
                                .find(|guild| guild.id == guild_id)
                        })
                        .map(|guild| guild.name.clone())
                        .unwrap_or_else(|| "this commune".to_string());
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!(
                                "Delete {name} from this device? This removes the local copy and its history. Other members keep their copy; this cannot be undone."
                            ))
                            .size(m::TYPE_SMALL)
                            .color(t.text),
                        )
                        .wrap(),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if primary_button(ui, "[ delete from this device ]", t).clicked() {
                            if let Some(guild_id) = state.commune_action {
                                actions.push(Action::DeleteGuild { guild_id });
                            }
                            state.dialog = Dialog::None;
                        }
                        if option_button(ui, "cancel", "Keep the local copy", false, t).clicked() {
                            state.dialog = Dialog::None;
                        }
                    });
                }
                Dialog::Errors => errors_panel(ui, state, t),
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

/// The errors dialog: newest first, one row per code. The row list is already
/// deduplicated by `AppState::push_error`; the selected row reads its detail,
/// action and expected cause from the registry, never from a daemon message.
fn errors_panel(ui: &mut egui::Ui, state: &mut AppState, t: &theme::Palette) {
    if state.error_entries.is_empty() {
        ui.label(
            RichText::new("no errors recorded")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
    } else {
        // Keep a valid selection across frames and across a clear.
        let selected_valid = state
            .error_selected
            .as_deref()
            .is_some_and(|id| state.error_entries.iter().any(|entry| entry.code == id));
        if !selected_valid {
            state.error_selected = state
                .error_entries
                .first()
                .map(|entry| entry.code.to_string());
        }

        egui::ScrollArea::vertical()
            .id_salt("errors-list")
            .max_height(260.0)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for entry in &state.error_entries {
                    let Some(code) = ovvc_frontend::error_code_by_id(entry.code) else {
                        continue;
                    };
                    let selected = state.error_selected.as_deref() == Some(entry.code);
                    // The dialog is bounded, so a long registry title or a
                    // large repeat count must not widen it. The full title and
                    // detail stay in the pane below.
                    let row = ovvc_frontend::elide(
                        &format!(
                            "{}  {}  [{}]  ×{}  {}",
                            code.id,
                            code.title,
                            code.class.label(),
                            entry.count,
                            error_time(entry.at_ms)
                        ),
                        72,
                    );
                    if ui
                        .selectable_label(
                            selected,
                            RichText::new(row).size(m::TYPE_SMALL).color(if selected {
                                t.select_fg
                            } else {
                                t.text
                            }),
                        )
                        .clicked()
                    {
                        state.error_selected = Some(entry.code.to_string());
                    }
                }
            });
    }

    ui.separator();
    let selected = state
        .error_selected
        .as_deref()
        .and_then(ovvc_frontend::error_code_by_id);
    if let Some(code) = selected {
        let (kind, colour) = alert_style(Some(code.class), t);
        ui.add(
            egui::Label::new(
                RichText::new(format!("{kind}  {}  {}", code.id, code.title))
                    .size(m::TYPE_LABEL)
                    .color(colour),
            )
            .wrap(),
        );
        ui.add(
            egui::Label::new(RichText::new(code.detail).size(m::TYPE_SMALL).color(t.text)).wrap(),
        );
        ui.add(
            egui::Label::new(
                RichText::new(format!("do: {}", code.action))
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            )
            .wrap(),
        );
        ui.add(
            egui::Label::new(
                RichText::new(format!("expected cause: {}", code.class.expected_cause()))
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
            )
            .wrap(),
        );
    }

    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if icon_button(ui, Icon::Close, "close", "Close the error list", t).clicked() {
            state.dialog = Dialog::None;
        }
        if icon_button(ui, Icon::Errors, "clear", "Clear the error list", t).clicked() {
            state.error_entries.clear();
            state.error_selected = None;
        }
    });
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

/// Apply a change to the daemon's video options and echo it locally before
/// the reply arrives. The UI only offers values the backend accepts.
fn update_video_options(
    state: &mut AppState,
    actions: &mut Vec<Action>,
    update: impl FnOnce(&mut ovvc_ipc::VideoOptions),
) {
    let mut options = state.video_options.clone().unwrap_or_default();
    update(&mut options);
    state.video_options = Some(options.clone());
    // A changed mode or encoder restarts the capture, so the effective
    // encoder row must be read again.
    state.video_status_stale = true;
    actions.push(Action::SetVideoOptions(options));
}

/// A live RMS meter for the local capture. The daemon reports it with the
/// call's audio stats; a settings page outside a call has no meter to show.
fn microphone_meter(ui: &mut egui::Ui, audio: &ovvc_ipc::VoiceAudioStats, t: &theme::Palette) {
    let level = (audio.rms / 8000.0).clamp(0.0, 1.0);
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().min(320.0), 8.0),
        Sense::hover(),
    );
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::ZERO, t.input);
    painter.rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        Stroke::new(1.0, t.border),
        egui::StrokeKind::Inside,
    );
    if level > 0.0 {
        painter.rect_filled(
            egui::Rect::from_min_size(rect.min, egui::vec2(rect.width() * level, rect.height())),
            egui::CornerRadius::ZERO,
            if level > 0.9 { t.red } else { t.green },
        );
    }
    ui.label(
        RichText::new(format!("{:.0}% · input meter", level * 100.0))
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
}

/// A 16:9 preview of the local camera or screen texture. Nothing is drawn when
/// the source is off; the caller shows the plain "preview appears while…"
/// note instead.
fn video_preview(ui: &mut egui::Ui, texture: &egui::TextureHandle, t: &theme::Palette) {
    let [width, height] = texture.resolution();
    let aspect = width as f32 / height.max(1) as f32;
    let size = fit_within_size(egui::vec2(ui.available_width().min(320.0), 240.0), aspect);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    painter.rect_filled(rect, egui::CornerRadius::ZERO, t.input);
    painter.rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        Stroke::new(1.0, t.border),
        egui::StrokeKind::Inside,
    );
    painter.image(
        texture.id(),
        rect.shrink(1.0),
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        Color32::WHITE,
    );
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
        "default (system)".to_string()
    } else {
        devices
            .iter()
            .find(|device| device.name == current)
            .map(|device| {
                if device.description.is_empty() {
                    device.name.clone()
                } else {
                    device.description.clone()
                }
            })
            .unwrap_or_else(|| current.to_string())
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
                let label = if device.description.is_empty() {
                    device.name.clone()
                } else {
                    device.description.clone()
                };
                let response = ui.selectable_label(selected, label);
                // The stable name is what the backend opens; the friendly
                // description is what the person reads. Keep the name available
                // as a tooltip instead of putting a device path in the row.
                let response = if device.description.is_empty() || device.name == device.description
                {
                    response
                } else {
                    response.on_hover_text(format!("device: {}", device.name))
                };
                if response.clicked() {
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
            let response = option_button(
                ui,
                preset.label(),
                &format!("theme: {}", preset.label().to_lowercase()),
                selected,
                t,
            );
            if tooltip(response, preset.description(), t).clicked() {
                theme::apply(ui.ctx(), *preset);
                if let Err(error) = theme::save_preset(*preset) {
                    state.report(
                        ErrorClass::Operational,
                        Some("storage"),
                        format!("could not save the theme: {error:#}"),
                    );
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
        RichText::new("applied live and remembered for the next launch")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
}

/// The member profile window, including its edit mode for your own profile.
///
/// The read-only section shows the server-resolved fields; editing only turns
/// about and links into drafts. Nothing is sent until `[ save ]`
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
                .color(t.muted),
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
            RichText::new(if state.streamer_mode {
                "id hidden while streaming".to_string()
            } else {
                format!("id {}", short_id(&author.to_string()))
            })
            .size(m::TYPE_MICRO)
            .color(t.muted),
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
                        .color(t.muted),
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
                        .color(t.muted),
                );
            }
        });
        if profile.updated_at == 0 {
            ui.label(
                RichText::new("this profile has never been published")
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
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
            .color(t.muted),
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
                    Err(problem) => {
                        state.report(ErrorClass::User, Some("profile"), problem);
                    }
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
                    .color(t.muted),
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
        section_header(ui, "links", t);
        if profile.links.is_empty() {
            ui.label(RichText::new("(none)").size(m::TYPE_SMALL).color(t.muted));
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
            let friend_state = state
                .friends
                .iter()
                .find(|entry| entry.author == author)
                .map(|entry| entry.state)
                .unwrap_or(FriendState::None);
            if friend_state == FriendState::None
                && let Some(guild_id) = state.profile_guild
                && ui
                    .add(egui::Button::new(
                        RichText::new("[+] add friend")
                            .size(m::TYPE_LABEL)
                            .color(t.bright),
                    ))
                    .on_hover_text("send a friend request through this commune")
                    .clicked()
            {
                actions.push(Action::SendFriendRequest {
                    guild_id,
                    peer: author,
                });
            }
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
fn page_header(ui: &mut egui::Ui, id: &str, title: &str, t: &theme::Palette) -> bool {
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
                    if icon_button(ui, Icon::Close, "close", "Close this page", t).clicked() {
                        close = true;
                    }
                });
            });
        });
    close
}

/// The ctx key that collects one `(label, top)` span per settings row while
/// `settings_list` draws. The contextual rail reads the finished spans to follow
/// mouse hover and keyboard focus without threading a collector through every
/// row helper.
fn settings_row_spans_id() -> egui::Id {
    egui::Id::unique("ovvc.settings.row_spans")
}

fn clear_settings_row_spans(ui: &egui::Ui) {
    ui.ctx().data_mut(|data| {
        data.insert_temp(settings_row_spans_id(), Vec::<SettingsRowSpan>::new());
    });
}

/// One settings row's label and the band it owns. The band keeps its column so
/// a multi-column changer can tell rows in different columns apart.
#[derive(Clone, Copy)]
struct SettingsRowSpan {
    label: &'static str,
    top: f32,
    left: f32,
    right: f32,
}

fn record_settings_row(ui: &egui::Ui, label: &'static str) {
    let top = ui.cursor().top();
    let x_range = ui.max_rect().x_range();
    ui.ctx().data_mut(|data| {
        let mut spans = data
            .get_temp::<Vec<SettingsRowSpan>>(settings_row_spans_id())
            .unwrap_or_default();
        spans.push(SettingsRowSpan {
            label,
            top,
            left: x_range.min,
            right: x_range.max,
        });
        data.insert_temp(settings_row_spans_id(), spans);
    });
}

fn settings_label(
    ui: &mut egui::Ui,
    label: &'static str,
    tag: Option<&str>,
    t: &theme::Palette,
) -> egui::Response {
    record_settings_row(ui, label);
    ui.add_space(preferences::padding(ui.ctx()));
    ui.horizontal(|ui| {
        ui.set_min_height(preferences::row_height(ui.ctx()));
        let response = ui.label(RichText::new(label).size(m::SETTINGS_NAME).color(t.text));
        if let Some(tag) = tag {
            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(tag).size(m::SETTINGS_METADATA).color(t.muted));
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

/// Resolve the row under the pointer or keyboard focus after `settings_list`
/// has drawn. The tab's first row is the fallback so the contextual rail is
/// never empty on the first frame or after a tab switch.
fn finish_settings_rows(ui: &egui::Ui, state: &mut AppState) {
    let spans = ui
        .ctx()
        .data(|data| data.get_temp::<Vec<SettingsRowSpan>>(settings_row_spans_id()))
        .unwrap_or_default();
    if spans.is_empty() {
        return;
    }
    let list = ui.max_rect();
    let bottom = list.bottom();
    let span_for = |pos: egui::Pos2| -> Option<&'static str> {
        for (index, span) in spans.iter().enumerate() {
            if pos.x < span.left || pos.x > span.right || pos.y < span.top {
                continue;
            }
            // The next row in the same column closes this band. Rows in other
            // columns share the y axis but not the x range, so they cannot
            // close it.
            let end = spans[index + 1..]
                .iter()
                .find(|next| (next.left - span.left).abs() < 1.0)
                .map(|next| next.top)
                .unwrap_or(bottom);
            if pos.y < end {
                return Some(span.label);
            }
        }
        None
    };

    let mut chosen = None;
    if let Some(id) = ui.ctx().memory(|memory| memory.focused())
        && let Some(response) = ui.ctx().read_response(id)
    {
        let center = response.rect.center();
        if list.x_range().contains(center.x) {
            chosen = span_for(center);
        }
    }
    if chosen.is_none()
        && let Some(pos) = ui.ctx().pointer_hover_pos()
        && list.x_range().contains(pos.x)
    {
        chosen = span_for(pos);
    }

    match chosen {
        Some(key) => {
            state.settings_focus = Some(SettingsFocus {
                tab: state.settings_tab,
                key,
            });
        }
        None => {
            // Keep the last row while the pointer is over the rail or a
            // widget outside the list, but never keep a key from another tab.
            let valid = state.settings_focus.is_some_and(|focus| {
                focus.tab == state.settings_tab && spans.iter().any(|span| span.label == focus.key)
            });
            if !valid {
                state.settings_focus = Some(SettingsFocus {
                    tab: state.settings_tab,
                    key: spans[0].label,
                });
            }
        }
    }
}

/// The painted mini icon for a settings tab. There are no bracket-letter
/// pseudo-accelerators: these are icons, and the accessible name is the tab.
fn settings_tab_icon(tab: SettingsTab) -> Icon {
    match tab {
        SettingsTab::User => Icon::Profile,
        SettingsTab::Privacy => Icon::Shield,
        SettingsTab::Notifications => Icon::Notifications,
        SettingsTab::Preferences => Icon::Appearance,
        SettingsTab::Accessibility => Icon::Members,
        SettingsTab::VoiceVideo => Icon::Voice,
        SettingsTab::Keybinds => Icon::Settings,
        SettingsTab::Language => Icon::Category,
        SettingsTab::Advanced => Icon::Diagnostics,
        SettingsTab::Network => Icon::Network,
        SettingsTab::Overview => Icon::Settings,
        SettingsTab::Roles => Icon::Roles,
        #[cfg(feature = "unbacked-ui")]
        SettingsTab::Plugins => Icon::Plugins,
    }
}

/// The setting the contextual rail describes when no row has been reached yet.
fn first_setting_key(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::User => "avatar",
        SettingsTab::Privacy => "allow non-friend dms",
        SettingsTab::Notifications => "desktop notifications",
        SettingsTab::Preferences => "theme",
        SettingsTab::Accessibility => "text scale",
        SettingsTab::VoiceVideo => "input device",
        SettingsTab::Keybinds => "push-to-talk key",
        SettingsTab::Language => "language",
        SettingsTab::Advanced => "diagnostics",
        SettingsTab::Network => "state",
        SettingsTab::Overview => "leave or delete",
        SettingsTab::Roles => "roles",
        #[cfg(feature = "unbacked-ui")]
        SettingsTab::Plugins => "installed",
    }
}

/// The tabs the left nav currently shows. The filter is a case-insensitive
/// label match; an empty filter shows every tab this build and commune offer.
fn settings_filtered_tabs(state: &AppState, scope: SettingsScope) -> Vec<SettingsTab> {
    let query = state.settings_search.trim().to_lowercase();
    let tabs = SettingsTab::tabs_for_scope(state, scope);
    if query.is_empty() {
        tabs
    } else {
        tabs.into_iter()
            .filter(|tab| tab.label().contains(&query))
            .collect()
    }
}

/// One full-width row in the left settings nav. It is a button, not a tab: the
/// accessible name is the section label so kittest and AT-SPI can find it even
/// when the narrow window clips the painted text.
fn settings_nav_row(
    ui: &mut egui::Ui,
    tab: SettingsTab,
    selected: bool,
    width: f32,
    t: &theme::Palette,
) -> egui::Response {
    let icon_size = 14.0;
    let padding = 8.0;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, m::INTERACT_H), Sense::click());
    ui.ctx().accesskit_node_builder(response.id, |node| {
        node.set_role(egui::accesskit::Role::Button);
        node.set_label(tab.label());
    });
    if ui.is_rect_visible(rect) {
        let hover = ui.ctx().animate_bool_with_time(
            response.id.with("hover"),
            response.hovered(),
            crate::motion::state_time(ui.ctx()),
        );
        let (fill, foreground) = if selected {
            (t.select_bg, t.select_fg)
        } else if response.is_pointer_button_down_on() {
            (t.accent_dim, t.bright)
        } else {
            (
                crate::motion::blend(Color32::TRANSPARENT, t.hover, hover),
                crate::motion::blend(t.muted, t.bright, hover),
            )
        };
        ui.painter()
            .rect_filled(rect, egui::CornerRadius::ZERO, fill);
        let icon_rect = egui::Rect::from_center_size(
            egui::pos2(rect.left() + padding + icon_size / 2.0, rect.center().y),
            egui::vec2(icon_size, icon_size),
        );
        crate::widgets::paint_icon(ui.painter(), icon_rect, settings_tab_icon(tab), foreground);
        if rect.width() > icon_size + padding * 2.0 + 8.0 {
            ui.painter().text(
                egui::pos2(rect.left() + padding + icon_size + 6.0, rect.center().y),
                Align2::LEFT_CENTER,
                tab.label(),
                FontId::monospace(m::TYPE_SMALL),
                foreground,
            );
        }
    }
    focus_ring(ui, &response, t);
    tooltip(
        response,
        &format!("Open the {} settings section", tab.label()),
        t,
    )
}

/// The left settings nav: a search field over the two scope groups. Rows are
/// full-width buttons, so the nav reads as a list rather than a tab bar.
fn settings_nav(
    ui: &mut egui::Ui,
    state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
    width: f32,
    scope: SettingsScope,
) {
    ui.vertical(|ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        let search = ui.add(
            egui::TextEdit::singleline(&mut state.settings_search)
                .frame(field_frame(t))
                // The frame adds horizontal padding; asking for the full nav
                // width would push the rail past the window and clip the
                // slider's right edge.
                .desired_width((width - 12.0).max(40.0))
                .hint_text("search settings"),
        );
        search.widget_info(|| {
            egui::WidgetInfo::labeled(egui::accesskit::Role::TextInput, true, "search settings")
        });
        ui.add_space(8.0);

        let tabs = settings_filtered_tabs(state, scope);
        egui::ScrollArea::vertical()
            .id_salt("settings-nav")
            .auto_shrink([true, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let mut previous_scope: Option<SettingsScope> = None;
                for tab in &tabs {
                    if previous_scope != Some(tab.scope()) {
                        if previous_scope.is_some() {
                            ui.add_space(8.0);
                        }
                        ui.label(
                            RichText::new(tab.scope().label())
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                        ui.add_space(2.0);
                        previous_scope = Some(tab.scope());
                    }
                    if settings_nav_row(ui, *tab, state.settings_tab == *tab, width, t).clicked() {
                        state.settings_tab = *tab;
                    }
                }
                if tabs.is_empty() {
                    ui.label(
                        RichText::new("no section matches")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
                    );
                }
            });
    });
}

/// A read-only row for a setting this build does not back yet. It never paints
/// a toggle, so it cannot imply a write that does not exist. The row is a
/// design-review aid: a release build hides it together with the rest of the
/// unbacked surface.
#[cfg(feature = "unbacked-ui")]
fn planned_row(ui: &mut egui::Ui, label: &'static str, reason: &str, t: &theme::Palette) {
    settings_label(ui, label, Some("planned"), t);
    ui.label(RichText::new(reason).size(m::TYPE_SMALL).color(t.muted));
    row_divider(ui, t);
}

#[cfg(not(feature = "unbacked-ui"))]
fn planned_row(_ui: &mut egui::Ui, _label: &'static str, _reason: &str, _t: &theme::Palette) {}

/// How many setting columns the changer uses at this workspace width. This is
/// the whole central width, not the post-nav content box, so a 1180px window
/// still gives appearance and voice two balanced columns.
fn settings_column_count(width: f32) -> usize {
    if width >= m::SETTINGS_COLUMNS_3 {
        3
    } else if width >= m::SETTINGS_COLUMNS_2 {
        2
    } else {
        1
    }
}

/// A whole section group: one or more rows that must stay in one column.
#[derive(Clone, Copy)]
struct SettingsGroup {
    weight: usize,
    draw: fn(&mut egui::Ui, &mut AppState, &mut Vec<Action>, &theme::Palette),
}

fn group(
    weight: usize,
    draw: fn(&mut egui::Ui, &mut AppState, &mut Vec<Action>, &theme::Palette),
) -> SettingsGroup {
    SettingsGroup { weight, draw }
}

/// Split whole groups into contiguous balanced columns. Labels and their
/// controls never cross a column boundary because the unit is the group.
fn partition_groups(groups: &[SettingsGroup], columns: usize) -> Vec<Vec<usize>> {
    let n = groups.len();
    if n == 0 {
        return vec![Vec::new()];
    }
    let k = columns.clamp(1, n);
    if k == 1 {
        return vec![(0..n).collect()];
    }

    // Prefix sums make each candidate bucket weight O(1).
    let mut prefix = vec![0usize; n + 1];
    for (index, group) in groups.iter().enumerate() {
        prefix[index + 1] = prefix[index] + group.weight.max(1);
    }
    let weight = |start: usize, end: usize| prefix[end] - prefix[start];

    // dp[c][i] is the smallest possible largest bucket for the first i groups
    // in c columns; cut[c][i] remembers the start of the last bucket.
    let mut dp = vec![vec![usize::MAX; n + 1]; k + 1];
    let mut cut = vec![vec![0usize; n + 1]; k + 1];
    for (i, cell) in dp[1].iter_mut().enumerate().skip(1) {
        *cell = weight(0, i);
    }
    for c in 2..=k {
        for i in c..=n {
            for j in (c - 1)..i {
                let candidate = dp[c - 1][j].max(weight(j, i));
                if candidate < dp[c][i] {
                    dp[c][i] = candidate;
                    cut[c][i] = j;
                }
            }
        }
    }

    let mut bounds = vec![n];
    let mut end = n;
    for c in (2..=k).rev() {
        let start = cut[c][end];
        bounds.push(start);
        end = start;
    }
    bounds.push(0);
    bounds.reverse();

    bounds
        .windows(2)
        .map(|pair| (pair[0]..pair[1]).collect())
        .collect()
}

/// The detail-aware copy for one setting. Simple is a plain user benefit,
/// Advanced says what the control adjusts, Expert gives the exact values. No
/// implementation identifier reaches the Simple level.
fn setting_description(key: &str, level: DetailLevel) -> &'static str {
    let (simple, advanced, expert) = match key {
        "allow non-friend dms" => (
            "Let people who are not friends start a direct message.",
            "Controls whether a message from a stranger can open a direct-message chat.",
            "off by default; this window holds the choice until it is saved.",
        ),
        "friend requests" => (
            "Choose who may send you a friend request.",
            "Sets the request audience for this account.",
            "everyone / friends of friends / nobody; held in this window for now.",
        ),
        "presence visibility" => (
            "Choose who can see whether you are around.",
            "Sets the audience for your online, away and do-not-disturb state.",
            "everyone / friends / nobody; held in this window for now.",
        ),
        "blocked users" => (
            "People you have blocked.",
            "Shows who is blocked; unblock them in the list below.",
            "a blocked member cannot open a direct message or send a friend request.",
        ),
        "push-to-talk key" => (
            "The key that opens the microphone while held.",
            "F8 is fixed in this build; the control lives in voice.",
            "push-to-talk is toggled in voice; F8 cannot be rebound yet.",
        ),
        "language" => (
            "Choose the language for the window.",
            "The interface is English-only in this build.",
            "language, timezone and clock formats are planned.",
        ),
        "message display" => (
            "Choose how messages are laid out.",
            "Cozy and compact message layouts are planned.",
            "not applied yet; this row records the planned setting.",
        ),
        "proxy" => (
            "Route the commune through a proxy.",
            "A proxy address would be used for outbound connections.",
            "planned; no proxy setting yet.",
        ),
        "screen-reader hints" => (
            "Add extra spoken hints around controls.",
            "Hints for assistive technology are planned.",
            "planned; existing controls already carry names.",
        ),
        "theme" => (
            "Choose the colours for the whole window.",
            "Switches every colour token between the built-in palettes.",
            "phosphor / amber / ice / paper, applied live and remembered for the next launch.",
        ),
        "reduced motion" => (
            "Stop decorative movement so the window stays still.",
            "Turns off the loader and state transitions, whatever the animation level.",
            "reduced-motion on: loader static, transitions 0ms, level ignored.",
        ),
        "animations" => (
            "Choose how much movement the window uses.",
            "Sets the global motion level for transitions and the loader.",
            "minimal is static; default is purposeful; ridiculous uses longer transitions and a faster pulse.",
        ),
        "text scale" => (
            "Make text larger or smaller across the window.",
            "Scales the whole window, including type, rows and scroll areas.",
            "100% / 125% / 150% / 200% zoom; the layout keeps its proportions.",
        ),
        "increased contrast" => (
            "Make faint text and lines easier to see.",
            "Lifts faint text toward muted and strengthens the hairline border.",
            "faint becomes muted; the border is lifted 60% toward the text colour.",
        ),
        "density" => (
            "Comfortable spacing for everyday use.",
            "Adjusts row heights and internal padding.",
            "24/28/32px rows, 6/8/12px padding, 24px minimum.",
        ),
        "setup" => (
            "Run the first-run wizard again.",
            "Reopens identity, theme and voice steps without deleting anything.",
            "sets wizard step to identity; no commune or message is removed.",
        ),
        "member panel default" => (
            "Show the member list when a commune opens.",
            "Sets whether the right member panel starts open.",
            "show_members true/false; the member-panel toggle still overrides it for the session.",
        ),
        "avatar" => (
            "Choose the picture next to your name.",
            "Uploads an image or falls back to your key's identicon.",
            "image avatar stored by content hash; clear restores the identicon.",
        ),
        "display name" => (
            "The name other members see.",
            "Publishes a display name for this commune.",
            "stored as a profile event; a blank name is refused before it is sent.",
        ),
        "bio" => (
            "A short description of you.",
            "Shows the about text from your commune profile.",
            "up to 2000 bytes and five links of 512 bytes each; empty means not set.",
        ),
        "presence" => (
            "Tell the commune whether you are around.",
            "Sets online, away, do not disturb or offline.",
            "online / away / dnd / offline; the lease is re-announced every 2s.",
        ),
        "input device" => (
            "Pick the microphone this window uses.",
            "Selects the capture device reported by the app.",
            "device name from the audio list; default follows the system.",
        ),
        "output device" => (
            "Pick the speakers this window uses.",
            "Selects the playback device reported by the app.",
            "device name from the audio list; default follows the system.",
        ),
        "push-to-talk" => (
            "Hold a key to speak instead of an open microphone.",
            "Turns push-to-talk on or off; the key is F8.",
            "push_to_talk true/false; F8 opens the microphone while held.",
        ),
        "state" => (
            "Whether this commune is reachable right now.",
            "Shows this commune's online state and the action to change it.",
            "net:online / net:offline from the connection snapshot.",
        ),
        "invite a friend" => (
            "Create a code a friend can use to join.",
            "Builds an invite from this machine's dialable address.",
            "public DNS/ip4 address first, then external and listen addresses.",
        ),
        "listen address" => (
            "The address this machine listens on.",
            "Sets the local bind address and port for the commune.",
            "multiaddr, e.g. /ip4/0.0.0.0/tcp/41000; keep the port fixed.",
        ),
        "public invite address" => (
            "The address friends on other networks dial.",
            "Overrides the address placed first in an invite.",
            "/ip4/<ip>/tcp/<port> or /dns4/<name>/tcp/<port>; UPnP/NAT-PMP can fill it when ticked.",
        ),
        "dial address" => (
            "A peer address to connect to directly.",
            "Adds a fallback peer when discovery cannot find it.",
            "optional multiaddr; used when mDNS and the invite cannot reach.",
        ),
        "relay address" => (
            "A relay that can carry the connection.",
            "Optional relay circuit for peers that cannot connect directly.",
            "/ip4/<relay>/tcp/4001/p2p/<peer id>; ovvc runs no relay service.",
        ),
        "peers" => (
            "How many other machines are connected.",
            "Shows the connected peer count.",
            "0 means waiting; the count comes from the connection snapshot.",
        ),
        "policy" => (
            "The commune's rules, shown but not editable here.",
            "Displays guild axes, floors and the effective policy.",
            "view-only rows; raised values are marked with *.",
        ),
        "desktop notifications" => (
            "Show desktop popups for new messages.",
            "Toggles desktop notifications.",
            "notification_settings.desktop true/false.",
        ),
        "do not disturb" => (
            "Silence alerts while you focus.",
            "Suppresses in-app and desktop alerts.",
            "silences alerts; quiet hours add a daily window.",
        ),
        "quiet hours" => (
            "A daily window when alerts stay quiet.",
            "Sets the start and end time.",
            "HH:MM start to HH:MM end, repeated daily.",
        ),
        "microphone level" => (
            "See how loud your microphone is while a call is open.",
            "A live level meter from the call's capture.",
            "input level, updated during a call; no meter outside a call.",
        ),
        "camera device" => (
            "Pick which camera this window opens.",
            "The camera is chosen by index; it reports its own size and rate.",
            "camera 0-3; native resolution and frame rate.",
        ),
        "screen resolution" => (
            "Choose how large your shared screen is.",
            "Scales the captured desktop before encoding; lower is smoother.",
            "1280x720 / 1920x1080 / 2560x1440, even dimensions.",
        ),
        "screen frame rate" => (
            "Choose how smooth the share is.",
            "Caps captured frames per second; lower uses less CPU and bandwidth.",
            "5 / 10 / 15 / 30 fps.",
        ),
        "share cursor" => (
            "Include the mouse pointer in the share.",
            "Draws the pointer into captured frames.",
            "cursor on/off in the screen source.",
        ),
        "video quality" => (
            "Trade sharpness for a lighter share.",
            "Sets the encoder's constant-quality level for camera and screen.",
            "CRF 28 sharp / 35 balanced / 42 light; lower is sharper.",
        ),
        "diagnostics" => (
            "Open the health screen when something is wrong.",
            "Shows error classes and the current alert.",
            "full diagnostics page; shutdown needs a second confirmation.",
        ),
        "roles" | "create role" | "new role" | "role name" | "colour" | "position" => (
            "Give members a role with its own permissions.",
            "Defines roles and assigns permission bits per channel.",
            "role events are signed and audited; only managers may write.",
        ),
        _ => (
            "A preference on this tab.",
            "Changes the value shown in this row.",
            "No extra detail is available for this row.",
        ),
    };
    match level {
        DetailLevel::Simple => simple,
        DetailLevel::Advanced => advanced,
        DetailLevel::Expert => expert,
    }
}

fn setting_has_preview(key: &str) -> bool {
    matches!(
        key,
        "theme" | "reduced motion" | "animations" | "text scale" | "increased contrast" | "density"
    )
}

fn preview_caption(ui: &mut egui::Ui, caption: &str, t: &theme::Palette) {
    ui.add_space(m::SETTINGS_NAME_DESC_GAP);
    ui.label(
        RichText::new(caption)
            .size(m::SETTINGS_METADATA)
            .color(t.muted),
    );
}

fn preview_theme(ui: &mut egui::Ui, t: &theme::Palette) {
    preview_caption(ui, "preview: theme palette", t);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        for color in [
            t.bg, t.panel, t.chat, t.hover, t.border, t.accent, t.text, t.muted, t.faint,
        ] {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), Sense::hover());
            ui.painter()
                .rect_filled(rect, egui::CornerRadius::ZERO, color);
            ui.painter().rect_stroke(
                rect,
                egui::CornerRadius::ZERO,
                Stroke::new(1.0, t.border),
                egui::StrokeKind::Inside,
            );
        }
    });
    ui.horizontal(|ui| {
        ui.label(RichText::new("ada").size(m::TYPE_SMALL).color(t.accent));
        ui.label(
            RichText::new("the build is green")
                .size(m::TYPE_SMALL)
                .color(t.text),
        );
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new("12:04").size(m::TYPE_MICRO).color(t.muted));
        });
    });
}

fn preview_reduced_motion(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    let animated =
        !state.reduced_motion && state.motion_level != ovvc_frontend::MotionLevel::Minimal;
    preview_caption(
        ui,
        if animated {
            "preview: reduced motion off (moving)"
        } else {
            "preview: reduced motion on (static)"
        },
        t,
    );
    let width = ui.available_width().clamp(60.0, 220.0);
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 18.0), Sense::hover());
    ui.painter().rect_stroke(
        rect,
        egui::CornerRadius::ZERO,
        Stroke::new(1.0, t.border),
        egui::StrokeKind::Inside,
    );
    let phase = if animated {
        ui.ctx().request_repaint();
        ui.input(|input| input.time) as f32 * 1.6
    } else {
        0.0
    };
    let travel = (rect.width() - 8.0).max(1.0);
    let x = rect.left() + 2.0 + (phase.sin() * 0.5 + 0.5) * travel;
    ui.painter().rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(x, rect.top() + 3.0),
            egui::vec2(6.0, rect.height() - 6.0),
        ),
        egui::CornerRadius::ZERO,
        t.accent,
    );
}

fn preview_animations(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    preview_caption(
        ui,
        &format!("preview: animations {}", state.motion_level.label()),
        t,
    );
    ui.horizontal(|ui| {
        crate::loading::spinner_sized(ui, 3.0);
        ui.label(
            RichText::new(if motion::enabled(ui.ctx()) {
                "moving"
            } else {
                "static"
            })
            .size(m::TYPE_MICRO)
            .color(t.muted),
        );
    });
}

fn preview_text_scale(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    preview_caption(
        ui,
        &format!("preview: text scale {}", state.text_scale.label()),
        t,
    );
    ui.label(
        RichText::new("the quick brown fox")
            .size(m::TYPE_READ)
            .color(t.text),
    );
    ui.label(
        RichText::new(format!("sample message at {}", state.text_scale.label()))
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
}

fn preview_contrast(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    preview_caption(
        ui,
        if state.increased_contrast {
            "preview: increased contrast on"
        } else {
            "preview: increased contrast off"
        },
        t,
    );
    ui.horizontal(|ui| {
        ui.label(RichText::new("faint").size(m::TYPE_SMALL).color(t.muted));
        ui.label(RichText::new("muted").size(m::TYPE_SMALL).color(t.muted));
        ui.label(RichText::new("text").size(m::TYPE_SMALL).color(t.text));
    });
    let (rect, _) = ui.allocate_exact_size(
        egui::vec2(ui.available_width().min(220.0), 1.0),
        Sense::hover(),
    );
    ui.painter()
        .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, t.border));
}

fn preview_density(ui: &mut egui::Ui, state: &AppState, t: &theme::Palette) {
    let row_h = state.density.row_height();
    let padding = state.density.padding();
    preview_caption(
        ui,
        &format!(
            "preview: density {} ({}px rows, {}px padding)",
            state.density.label(),
            row_h,
            padding
        ),
        t,
    );
    for (author, body) in [
        ("ada", "the build is green"),
        ("grace", "packets are flowing"),
    ] {
        ui.horizontal(|ui| {
            ui.set_min_height(row_h);
            ui.label(RichText::new(author).size(m::TYPE_SMALL).color(t.accent));
            ui.label(RichText::new(body).size(m::TYPE_SMALL).color(t.text));
        });
        let (rect, _) =
            ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), Sense::hover());
        ui.painter()
            .hline(rect.x_range(), rect.center().y, Stroke::new(1.0, t.border));
        ui.add_space(padding.min(4.0));
    }
}

fn setting_preview(ui: &mut egui::Ui, state: &AppState, key: &str, t: &theme::Palette) {
    match key {
        "theme" => preview_theme(ui, t),
        "reduced motion" => preview_reduced_motion(ui, state, t),
        "animations" => preview_animations(ui, state, t),
        "text scale" => preview_text_scale(ui, state, t),
        "increased contrast" => preview_contrast(ui, state, t),
        "density" => preview_density(ui, state, t),
        _ => {}
    }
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

        ui.add_space(8.0);
        section_header(ui, "now editing", t);
        let focus = state
            .settings_focus
            .filter(|focus| focus.tab == state.settings_tab)
            .unwrap_or(SettingsFocus {
                tab: state.settings_tab,
                key: first_setting_key(state.settings_tab),
            });
        let title = ui.label(
            RichText::new(focus.key)
                .size(m::SETTINGS_RAIL_HEADING)
                .color(t.bright),
        );
        title.widget_info(|| {
            egui::WidgetInfo::labeled(
                egui::Role::Label,
                true,
                format!("now editing: {}", focus.key),
            )
        });
        ui.label(
            RichText::new(setting_description(focus.key, state.detail_level))
                .size(m::SETTINGS_DESC)
                .color(t.muted),
        );
        if setting_has_preview(focus.key) {
            setting_preview(ui, state, focus.key, t);
        }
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
            let presence = Presence::from(status);
            let label = presence.name();
            let response = tooltip(
                option_button(
                    ui,
                    label,
                    &format!("presence: {}", presence.name().to_lowercase()),
                    selected,
                    t,
                ),
                &format!("Set presence to {}", presence.name()),
                t,
            );
            if response.clicked()
                && let Some(guild_id) = state.selected_guild
            {
                actions.push(Action::SetPresence { guild_id, status });
            }
        }
    });
}

/// The connection facts every screen draws. One source keeps the status bar,
/// the settings summary and the map using the same words.
struct ConnectionFacts {
    online: bool,
    peers: usize,
}

impl ConnectionFacts {
    fn net_label(&self) -> &'static str {
        if self.online {
            "net:online"
        } else {
            "net:offline"
        }
    }

    fn status_word(&self) -> &'static str {
        if self.online { "connected" } else { "offline" }
    }

    fn peer_label(&self) -> String {
        match self.peers {
            0 => "waiting for peers".to_string(),
            1 => "1 peer".to_string(),
            peers => format!("{peers} peers"),
        }
    }
}

fn connection_facts(state: &AppState) -> ConnectionFacts {
    let online = state.connected
        && state
            .selected_guild
            .is_some_and(|guild| state.is_online(guild));
    ConnectionFacts {
        online,
        peers: state.online_peers(),
    }
}

fn notifications_rows(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    settings_label(ui, "desktop notifications", Some("simple"), t);
    let mut desktop = state.notification_settings.desktop;
    if ui.checkbox(&mut desktop, "desktop notifications").changed() {
        actions.push(Action::SetDesktopNotifications(desktop));
    }
    ui.label(
        RichText::new("show desktop popups for new messages")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "do not disturb", Some("simple"), t);
    let mut dnd = state.notification_settings.dnd;
    if ui.checkbox(&mut dnd, "do not disturb").changed() {
        actions.push(Action::SetDoNotDisturb(dnd));
    }
    ui.label(
        RichText::new("dnd and quiet hours suppress in-app alerts as well as desktop popups")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(
        ui,
        "quiet hours",
        Some(detail_tag(DetailItem::QuietHours)),
        t,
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
        RichText::new("the window repeats daily")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);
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
    role_action_paint(ui, label, label, None, enabled, reason, t)
}

/// A role action with a painted mini icon instead of a bracketed pseudo-letter.
fn role_action_icon(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    enabled: bool,
    reason: &str,
    t: &theme::Palette,
) -> egui::Response {
    role_action_paint(ui, label, label, Some(icon), enabled, reason, t)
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
    role_action_paint(ui, label, name, None, enabled, reason, t)
}

fn role_action_paint(
    ui: &mut egui::Ui,
    label: &str,
    name: &str,
    icon: Option<Icon>,
    enabled: bool,
    reason: &str,
    t: &theme::Palette,
) -> egui::Response {
    let font = FontId::monospace(m::TYPE_SMALL);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, Color32::PLACEHOLDER);
    let padding = egui::vec2(5.0, 2.0);
    let icon_space = if icon.is_some() { 14.0 + 5.0 } else { 0.0 };
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(
        galley.size() + 2.0 * padding + egui::vec2(icon_space, 0.0),
        sense,
    );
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
        if let Some(icon) = icon {
            let icon_rect = egui::Rect::from_center_size(
                egui::pos2(rect.left() + padding.x + 7.0, rect.center().y),
                egui::vec2(14.0, 14.0),
            );
            crate::widgets::paint_icon(painter, icon_rect, icon, colour);
        }
        painter.galley(
            rect.min + padding + egui::vec2(icon_space, 0.0),
            galley,
            colour,
        );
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
            RichText::new("read-only: this build cannot save role changes here")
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
                .color(t.muted),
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
                            .color(t.muted),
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
                        .color(t.muted),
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
    settings_label(ui, "new role", Some("manage roles"), t);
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
        let create = role_action_icon(
            ui,
            Icon::Add,
            "create role",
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
        // One click for the common admin role. The draft name is not needed;
        // the role editor can still rename it or adjust the bits afterwards.
        let preset_ok = writable && can_create && state.roles.roles.len() < MAX_ROLES_PER_GUILD;
        let preset_reason = if !writable {
            ROLE_WRITE_MISSING
        } else if !manage_roles {
            "creating roles requires MANAGE_ROLES"
        } else if state.roles.roles.len() >= MAX_ROLES_PER_GUILD {
            "the commune already has the maximum of 250 roles"
        } else if !can_create {
            "you cannot create a role at or above your own rank"
        } else {
            "Create the swarm admin role: manage peers, commune and roles"
        };
        let preset = role_action_icon(ui, Icon::Roles, "swarm admin", preset_ok, preset_reason, t);
        if preset.clicked() {
            actions.push(Action::CreateRole {
                guild_id,
                name: "swarm admin".to_string(),
                colour: 0x5cff8a,
                position: next_position,
                permissions: ovvc_core::roles::Permission::MANAGE_PEERS
                    | ovvc_core::roles::Permission::MANAGE_GUILD
                    | ovvc_core::roles::Permission::MANAGE_ROLES,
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
        .color(t.muted),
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
        let rename = role_action_icon(ui, Icon::Save, "save name", editable, reason, t);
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
                state.report(
                    ErrorClass::User,
                    Some("roles"),
                    "a role name cannot be empty",
                );
            } else {
                state.report(
                    ErrorClass::User,
                    Some("roles"),
                    "role names are at most 64 bytes",
                );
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
        let up = role_action_icon(
            ui,
            Icon::Up,
            "up",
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
        let down = role_action_icon(
            ui,
            Icon::Down,
            "down",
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
            let delete = role_action_icon(
                ui,
                Icon::Delete,
                if confirming {
                    "confirm delete"
                } else {
                    "delete"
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
        .color(t.muted),
    );

    // 4. channel overrides ------------------------------------------------
    ui.add_space(m::SETTINGS_HEADING_GAP);
    section_header(ui, "channel overrides", t);
    if state.channels.is_empty() {
        ui.label(
            RichText::new("-- no channels to override --")
                .size(m::TYPE_SMALL)
                .color(t.muted),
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
                        &format!("{}{}", if selected { "> " } else { "  " }, channel.name),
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
                .color(t.muted),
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
                .color(t.muted),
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
                .color(t.muted),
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
    columns: usize,
) {
    ui.vertical(|ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        ui.spacing_mut().item_spacing.y = m::SETTINGS_NAME_DESC_GAP;
        clear_settings_row_spans(ui);
        ui.label(
            RichText::new(state.settings_tab.label())
                .size(m::SETTINGS_PAGE_HEADING)
                .strong()
                .color(t.bright),
        );
        let description = settings_description(state.settings_tab);
        ui.label(
            RichText::new(description)
                .size(m::SETTINGS_DESC)
                .color(t.muted),
        );
        ui.add_space(m::SETTINGS_HEADING_GAP);

        let groups = settings_groups(state.settings_tab);
        let buckets = partition_groups(&groups, columns);
        if buckets.len() <= 1 {
            for &index in buckets.first().into_iter().flatten() {
                (groups[index].draw)(ui, state, actions, t);
            }
        } else {
            ui.spacing_mut().item_spacing.x = m::SETTINGS_COLUMN_GAP;
            ui.columns(buckets.len(), |cols| {
                for (col, bucket) in cols.iter_mut().zip(buckets.iter()) {
                    for &index in bucket {
                        (groups[index].draw)(col, state, actions, t);
                    }
                }
            });
        }
        finish_settings_rows(ui, state);
    });
}

/// The one-line scope under each section heading. Privacy is explicit that
/// this window holds its choices until the daemon grows a social backend.
fn settings_description(tab: SettingsTab) -> &'static str {
    match tab {
        SettingsTab::User => "identity and profile: who you are in this commune",
        SettingsTab::Privacy => "who can reach you, and what a friend sees; saved locally",
        SettingsTab::Notifications => "desktop alerts, do not disturb and quiet hours",
        SettingsTab::Preferences => "appearance: how this window looks and moves",
        SettingsTab::Accessibility => "accessibility: make the window easier to read and operate",
        SettingsTab::VoiceVideo => {
            "voice and video; every value starts as a deliberate choice or an explicit off"
        }
        SettingsTab::Keybinds => "keys for voice and calls; push-to-talk is fixed to F8 here",
        SettingsTab::Language => "language, time and date formats; these are planned",
        SettingsTab::Advanced => "diagnostics, the network map and developer tools",
        SettingsTab::Network => "this device's addresses, peers and online state",
        SettingsTab::Overview => "this commune's lifecycle and administration",
        SettingsTab::Roles => "roles, permission bits, channel overrides and the role audit trail",
        #[cfg(feature = "unbacked-ui")]
        SettingsTab::Plugins => {
            "installed plugins, permissions, enable and disable, directory and sandbox state"
        }
    }
}

/// Whole section groups per tab. A group is the unit that moves between
/// columns, so a label and its control always stay together.
fn settings_groups(tab: SettingsTab) -> Vec<SettingsGroup> {
    match tab {
        SettingsTab::User => vec![
            group(4, profile_identity_group),
            group(2, profile_presence_group),
        ],
        SettingsTab::Privacy => vec![
            group(5, privacy_messages_group),
            group(4, privacy_data_group),
            group(4, privacy_reach_group),
            group(9, privacy_friends_group),
        ],
        SettingsTab::Notifications => vec![
            group(3, notifications_rows),
            #[cfg(feature = "unbacked-ui")]
            group(5, notifications_planned_group),
        ],
        SettingsTab::Preferences => vec![
            group(2, appearance_look_group),
            group(2, appearance_layout_group),
            #[cfg(feature = "unbacked-ui")]
            group(3, appearance_messages_group),
            #[cfg(feature = "unbacked-ui")]
            group(3, appearance_content_group),
        ],
        SettingsTab::Accessibility => vec![
            group(4, accessibility_live_group),
            #[cfg(feature = "unbacked-ui")]
            group(3, accessibility_planned_group),
        ],
        SettingsTab::VoiceVideo => vec![
            group(9, voice_audio_group),
            group(7, voice_camera_group),
            group(7, voice_screen_group),
            group(6, voice_encoding_group),
        ],
        SettingsTab::Keybinds => vec![
            group(2, keybinds_live_group),
            #[cfg(feature = "unbacked-ui")]
            group(7, keybinds_planned_group),
        ],
        SettingsTab::Language => {
            #[cfg(feature = "unbacked-ui")]
            {
                vec![group(4, language_group)]
            }
            #[cfg(not(feature = "unbacked-ui"))]
            {
                Vec::new()
            }
        }
        SettingsTab::Advanced => vec![
            group(2, advanced_links_group),
            #[cfg(feature = "unbacked-ui")]
            group(2, advanced_network_group),
            #[cfg(feature = "unbacked-ui")]
            group(3, advanced_developer_group),
        ],
        SettingsTab::Network => vec![
            group(5, network_state_group),
            group(8, network_address_group),
            group(3, network_transport_group),
        ],
        SettingsTab::Overview => vec![group(4, commune_lifecycle_group)],
        SettingsTab::Roles => vec![group(20, roles_tab)],
        #[cfg(feature = "unbacked-ui")]
        SettingsTab::Plugins => vec![group(6, plugins_group)],
    }
}

// --- profile ---------------------------------------------------------------

fn profile_identity_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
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
        if icon_button(ui, Icon::Add, "pick image", "Choose an avatar image", t).clicked() {
            actions.push(Action::PickAvatar);
        }
        if state.avatar_image(author).is_some()
            && let Some(guild_id) = state.selected_guild
            && icon_button(
                ui,
                Icon::Delete,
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

    settings_label(
        ui,
        "display name",
        Some(detail_tag(DetailItem::Identity)),
        t,
    );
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
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "bio", Some(detail_tag(DetailItem::Bio)), t);
    let bio = state
        .profile
        .as_ref()
        .map(|profile| profile.about.clone())
        .unwrap_or_default();
    ui.add(
        egui::Label::new(
            RichText::new(if bio.trim().is_empty() {
                "(no about set)".to_string()
            } else {
                bio
            })
            .size(m::TYPE_SMALL)
            .color(t.text),
        )
        .wrap(),
    );
    if let (Some(guild_id), Some(me)) = (state.selected_guild, state.identity)
        && option_button(ui, "edit profile", "Edit your bio and links", false, t).clicked()
    {
        actions.push(Action::EditProfile {
            guild_id,
            author: me,
        });
    }
    ui.label(
        RichText::new(format!(
            "{MAX_PROFILE_ABOUT_BYTES} bytes, up to {MAX_PROFILE_LINKS} links of {MAX_PROFILE_LINK_BYTES} bytes"
        ))
        .size(m::TYPE_MICRO)
        .color(t.muted),
    );
    row_divider(ui, t);
}

fn profile_presence_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    settings_label(ui, "presence", Some(detail_tag(DetailItem::Presence)), t);
    presence_buttons(ui, state, actions, t);
    row_divider(ui, t);

    #[cfg(feature = "unbacked-ui")]
    {
        settings_label(ui, "plugin permissions", Some("expert"), t);
        settings_value(ui, "none installed", t);
        row_divider(ui, t);
    }

    ui.add_space(4.0);
    ui.label(
        RichText::new("display name and bio are shown instead of your key.")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
}

// --- privacy ---------------------------------------------------------------

fn privacy_messages_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    section_header(ui, "direct messages", t);
    settings_label(ui, "allow non-friend dms", Some("simple"), t);
    let on = state.social.allow_non_friend_dms;
    if option_button(
        ui,
        if on { "[ on ]" } else { "[ off ]" },
        "allow non-friend dms",
        on,
        t,
    )
    .clicked()
    {
        let mut settings = state.social.clone();
        settings.allow_non_friend_dms = !on;
        actions.push(Action::SetSocialSettings(settings));
    }
    ui.label(
        RichText::new(if on {
            "on: anyone who shares a commune may open a direct message with you"
        } else {
            "off: a direct message from someone who is not a friend is hidden"
        })
        .size(m::TYPE_SMALL)
        .color(t.muted),
    );
    row_divider(ui, t);

    planned_row(
        ui,
        "read receipts",
        "not shown yet; read state is not reported",
        t,
    );

    let blocked = state
        .friends
        .iter()
        .filter(|entry| entry.state == FriendState::Blocked)
        .count();
    settings_label(ui, "blocked users", Some("simple"), t);
    settings_value(
        ui,
        &format!("{blocked} blocked; manage them in the friends list"),
        t,
    );
    row_divider(ui, t);
}

fn privacy_reach_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    section_header(ui, "requests and presence", t);
    settings_label(ui, "friend requests", Some("simple"), t);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for choice in RequestPolicy::ALL {
            if option_button(
                ui,
                choice.label(),
                &format!("friend requests: {}", choice.label()),
                state.social.requests == choice,
                t,
            )
            .clicked()
            {
                let mut settings = state.social.clone();
                settings.requests = choice;
                actions.push(Action::SetSocialSettings(settings));
            }
        }
    });
    ui.label(
        RichText::new("who may send you a request")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "presence visibility", Some("simple"), t);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for choice in PresencePolicy::ALL {
            if option_button(
                ui,
                choice.label(),
                &format!("presence visibility: {}", choice.label()),
                state.social.presence == choice,
                t,
            )
            .clicked()
            {
                let mut settings = state.social.clone();
                settings.presence = choice;
                actions.push(Action::SetSocialSettings(settings));
            }
        }
    });
    ui.label(
        RichText::new("who can see whether you are around")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);
}

/// Local data controls: streamer mode and the not-yet-available export/delete.
fn privacy_data_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    section_header(ui, "your data", t);
    settings_label(ui, "streamer mode", Some("simple"), t);
    let streamer = state.streamer_mode;
    if option_button(
        ui,
        if streamer {
            "[ streamer: on ]"
        } else {
            "[ streamer: off ]"
        },
        "streamer mode",
        streamer,
        t,
    )
    .clicked()
    {
        actions.push(Action::SetStreamerMode(!streamer));
    }
    ui.label(
        RichText::new("hides invite addresses, codes and your id while sharing")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);

    planned_row(
        ui,
        "export or delete local data",
        "export and whole-device delete are not available yet; a single commune can be deleted from its Overview",
        t,
    );
}

/// The friend list, its request actions, and adding someone from the selected
/// commune. Every control is daemon-backed; a row that cannot act says why.
fn privacy_friends_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    section_header(ui, "friends", t);
    ui.add_space(4.0);
    if state.friends.is_empty() {
        ui.label(
            RichText::new("no friends yet. requests and accepted friendships appear here.")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
    }
    let selected = state.selected_guild;
    let shared_member = |author| {
        selected.is_some_and(|guild_id| {
            state.selected_guild == Some(guild_id)
                && state.members.iter().any(|member| member.author == author)
        })
    };
    for entry in state.friends.clone() {
        let name = state.display_name(entry.author);
        ui.horizontal(|ui| {
            ui.label(RichText::new(name).size(m::TYPE_LABEL).color(t.text));
            ui.label(
                RichText::new(entry.state.label())
                    .size(m::TYPE_MICRO)
                    .color(match entry.state {
                        FriendState::Friends => t.accent,
                        FriendState::Incoming | FriendState::Outgoing => t.bright,
                        FriendState::Blocked => t.faint,
                        FriendState::None => t.faint,
                    }),
            );
        });
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let can_event = selected.is_some() && shared_member(entry.author);
            let reason = if can_event {
                "write this relationship to the selected commune"
            } else {
                "select a commune you both belong to first"
            };
            match entry.state {
                FriendState::Incoming => {
                    if option_button(ui, "accept", "accept the friend request", can_event, t)
                        .on_hover_text(reason)
                        .clicked()
                        && let Some(guild_id) = selected
                    {
                        actions.push(Action::RespondFriendRequest {
                            guild_id,
                            peer: entry.author,
                            accepted: true,
                        });
                    }
                    if option_button(ui, "decline", "decline the friend request", can_event, t)
                        .on_hover_text(reason)
                        .clicked()
                        && let Some(guild_id) = selected
                    {
                        actions.push(Action::RespondFriendRequest {
                            guild_id,
                            peer: entry.author,
                            accepted: false,
                        });
                    }
                }
                FriendState::Outgoing => {
                    if option_button(ui, "cancel", "cancel the pending request", can_event, t)
                        .on_hover_text(reason)
                        .clicked()
                        && let Some(guild_id) = selected
                    {
                        actions.push(Action::RespondFriendRequest {
                            guild_id,
                            peer: entry.author,
                            accepted: false,
                        });
                    }
                }
                FriendState::Friends => {
                    let can_message = state
                        .direct_messages
                        .iter()
                        .any(|conversation| conversation.peer.author == entry.author)
                        || can_event;
                    if option_button(ui, "message", "open the direct message", can_message, t)
                        .on_hover_text(if can_message {
                            "open the direct conversation"
                        } else {
                            "select a commune you both belong to first"
                        })
                        .clicked()
                        && let Some(context) = selected
                    {
                        actions.push(Action::OpenDirectMessage {
                            context,
                            peer: entry.author,
                        });
                    }
                    if option_button(ui, "remove", "remove this friend", can_event, t)
                        .on_hover_text(reason)
                        .clicked()
                        && let Some(guild_id) = selected
                    {
                        actions.push(Action::RespondFriendRequest {
                            guild_id,
                            peer: entry.author,
                            accepted: false,
                        });
                    }
                    if option_button(ui, "block", "block this person", true, t).clicked() {
                        actions.push(Action::SetPeerBlocked {
                            peer: entry.author,
                            blocked: true,
                        });
                    }
                }
                FriendState::Blocked => {
                    if option_button(ui, "unblock", "remove the local block", true, t).clicked() {
                        actions.push(Action::SetPeerBlocked {
                            peer: entry.author,
                            blocked: false,
                        });
                    }
                }
                FriendState::None => {}
            }
        });
        row_divider(ui, t);
    }

    settings_label(ui, "add from this commune", Some("simple"), t);
    let mut candidates = Vec::new();
    for member in &state.members {
        if member.author == state.identity.unwrap_or(ovvc_core::AuthorId([0; 32])) {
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
    if selected.is_none() {
        ui.label(
            RichText::new("select a commune first; a request must travel through one you share")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
    } else if candidates.is_empty() {
        ui.label(
            RichText::new("every current member is already a friend, request or block")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
    } else {
        for author in candidates {
            let name = state.display_name(author);
            ui.horizontal(|ui| {
                ui.label(RichText::new(name).size(m::TYPE_LABEL).color(t.text));
                if option_button(ui, "add friend", "send a friend request", true, t).clicked()
                    && let Some(guild_id) = selected
                {
                    actions.push(Action::SendFriendRequest {
                        guild_id,
                        peer: author,
                    });
                }
            });
        }
    }
    row_divider(ui, t);
}

/// Destructive commune lifecycle controls. "Delete" is local-only and hidden
/// when the daemon does not advertise the capability.
fn commune_lifecycle_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    let Some(guild_id) = state.selected_guild else {
        return;
    };
    if state.selected_dm().is_some() {
        return;
    }
    let name = state
        .selected_guild_meta()
        .map(|guild| guild.name.clone())
        .unwrap_or_else(|| "this commune".to_string());
    settings_label(ui, "leave or delete", Some("simple"), t);
    if option_button(ui, "leave commune", "Leave this commune", false, t).clicked() {
        state.commune_action = Some(guild_id);
        state.dialog = Dialog::LeaveGuild;
    }
    ui.label(
        RichText::new("leaving keeps the local history; rejoin with an invite")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);

    if state.supports_capability(CAP_COMMUNE_DELETE) {
        if option_button(
            ui,
            "delete from this device",
            "Delete the local copy of this commune",
            false,
            t,
        )
        .clicked()
        {
            state.commune_action = Some(guild_id);
            state.dialog = Dialog::DeleteGuild;
        }
        ui.label(
            RichText::new(format!(
                "removes this device's copy of {name} and its history; other members keep theirs"
            ))
            .size(m::TYPE_SMALL)
            .color(t.muted),
        );
    }
}

// --- notifications ---------------------------------------------------------

#[cfg(feature = "unbacked-ui")]
fn notifications_planned_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    planned_row(
        ui,
        "mention only",
        "limit alerts to messages that mention you; not stored yet",
        t,
    );
    planned_row(ui, "notification sounds", "per-event sounds are planned", t);
    planned_row(
        ui,
        "badge counts",
        "unread badges on the taskbar are planned",
        t,
    );
    planned_row(ui, "per-commune rules", "a rule per commune is planned", t);
    planned_row(ui, "keywords", "keyword alerts are planned", t);
}

// --- appearance ------------------------------------------------------------

fn appearance_look_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    settings_label(ui, "theme", Some("simple"), t);
    theme_picker(ui, state, t);
    row_divider(ui, t);

    settings_label(ui, "animations", Some("simple"), t);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for level in ovvc_frontend::MotionLevel::ALL {
            if option_button(
                ui,
                level.label(),
                &format!("animations: {}", level.label()),
                state.motion_level == level,
                t,
            )
            .clicked()
            {
                actions.push(Action::SetMotionLevel(level));
            }
        }
    });
    ui.label(
        RichText::new("minimal stops transitions and the loader; ridiculous exaggerates them")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);
}

fn appearance_layout_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    settings_label(ui, "setup", Some("simple"), t);
    if icon_button(ui, Icon::Settings, "setup", "Run the setup wizard again", t).clicked() {
        state.wizard_step = Some(WizardStep::Identity);
        state.screen = ScreenView::Chat;
    }
    ui.label(
        RichText::new("runs the first-run steps again without deleting any commune or message.")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);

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
        settings_label(ui, "copy level", Some("expert"), t);
        settings_value(ui, "clean", t);
        row_divider(ui, t);
    }
}

#[cfg(feature = "unbacked-ui")]
fn appearance_messages_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    planned_row(
        ui,
        "message display",
        "cozy and compact message layouts are planned",
        t,
    );
    planned_row(
        ui,
        "avatars",
        "hiding avatars in the transcript is planned",
        t,
    );
    planned_row(ui, "role colours", "tinting names by role is planned", t);
}

#[cfg(feature = "unbacked-ui")]
fn appearance_content_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    planned_row(ui, "timestamps", "clock and date styles are planned", t);
    planned_row(ui, "link previews", "inline link previews are planned", t);
    planned_row(ui, "emoji size", "emoji scaling is planned", t);
}

// --- accessibility ---------------------------------------------------------

fn accessibility_live_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    settings_label(ui, "text scale", Some("simple"), t);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for scale in ovvc_frontend::TextScale::ALL {
            if option_button(
                ui,
                scale.label(),
                &format!("text scale: {}", scale.label()),
                state.text_scale == scale,
                t,
            )
            .clicked()
            {
                actions.push(Action::SetTextScale(scale));
            }
        }
    });
    ui.label(
        RichText::new("scales the whole window; type, rows and scroll areas grow together")
            .size(m::TYPE_SMALL)
            .color(t.muted),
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
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "density", Some("simple"), t);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for choice in ovvc_frontend::Density::ALL {
            if option_button(
                ui,
                choice.label(),
                &format!("density: {}", choice.label()),
                state.density == choice,
                t,
            )
            .clicked()
            {
                actions.push(Action::SetDensity(choice));
            }
        }
    });
    ui.label(
        RichText::new(
            "row heights 24 / 28 / 32 and padding 6 / 8 / 12; never below the 24px floor",
        )
        .size(m::TYPE_SMALL)
        .color(t.muted),
    );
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
            .color(t.muted),
    );
    row_divider(ui, t);
}

#[cfg(feature = "unbacked-ui")]
fn accessibility_planned_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    planned_row(
        ui,
        "screen-reader hints",
        "extra spoken hints around controls are planned",
        t,
    );
    planned_row(
        ui,
        "captions and text-to-speech",
        "captions and spoken messages are planned",
        t,
    );
    planned_row(
        ui,
        "colour-blind palette",
        "a dedicated palette is planned",
        t,
    );
}

// --- voice -----------------------------------------------------------------

fn voice_audio_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    section_header(ui, "audio", t);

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
                playback_device: current_audio_device(&state.playback_device).to_string(),
            });
        }
    });
    ui.label(
        RichText::new("the microphone this window opens")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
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
                capture_device: current_audio_device(&state.capture_device).to_string(),
                playback_device: chosen,
            });
        }
    });
    ui.label(
        RichText::new("the speaker this window opens")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "output volume", Some("simple"), t);
    ui.horizontal(|ui| {
        let current = state.voice.output_volume_percent.min(200);
        if option_button(ui, "[ - ]", "decrease output volume", false, t).clicked() && current > 0 {
            let next = current.saturating_sub(10);
            state.voice.output_volume_percent = next;
            actions.push(Action::SetOutputVolume(next));
        }
        ui.label(
            RichText::new(format!("{current}%"))
                .size(m::TYPE_SMALL)
                .color(t.text),
        );
        if option_button(ui, "[ + ]", "increase output volume", false, t).clicked() && current < 200
        {
            let next = (current + 10).min(200);
            state.voice.output_volume_percent = next;
            actions.push(Action::SetOutputVolume(next));
        }
    });
    ui.label(
        RichText::new("speaker volume for the whole call")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "per-user volume", Some("simple"), t);
    settings_value(ui, "right-click a member in the call", t);
    ui.label(
        RichText::new("sets one member's gain without changing the rest")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "input mode", Some("simple"), t);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (mode, label) in [
            (ovvc_ipc::VoiceInputMode::OpenMicrophone, "open"),
            (ovvc_ipc::VoiceInputMode::PushToTalk, "ptt F8"),
            (ovvc_ipc::VoiceInputMode::VoiceActivity, "voice"),
        ] {
            let selected = state.voice.input.mode == mode;
            let response = option_button(ui, label, &format!("input mode: {label}"), selected, t);
            if response.clicked() && !selected {
                let settings = ovvc_ipc::VoiceInputSettings {
                    mode,
                    ..state.voice.input.clone()
                };
                actions.push(Action::SetVoiceInput(settings));
            }
        }
    });
    ui.label(
        RichText::new("open; F8 ptt; voice activity")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "input sensitivity", Some("simple"), t);
    ui.horizontal(|ui| {
        let current = state.voice.input.sensitivity_percent.min(100);
        if option_button(ui, "[ - ]", "lower input sensitivity", false, t).clicked() && current > 0
        {
            let settings = ovvc_ipc::VoiceInputSettings {
                sensitivity_percent: current.saturating_sub(10),
                ..state.voice.input.clone()
            };
            actions.push(Action::SetVoiceInput(settings));
        }
        ui.label(
            RichText::new(format!("{:.0} dB", -20.0 - 0.4 * f32::from(current)))
                .size(m::TYPE_SMALL)
                .color(t.text),
        );
        if option_button(ui, "[ + ]", "raise input sensitivity", false, t).clicked()
            && current < 100
        {
            let settings = ovvc_ipc::VoiceInputSettings {
                sensitivity_percent: (current + 10).min(100),
                ..state.voice.input.clone()
            };
            actions.push(Action::SetVoiceInput(settings));
        }
    });
    ui.label(
        RichText::new("threshold for the voice-activity gate")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "audio processing", Some("simple"), t);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        let gate = state.voice.input.noise_gate;
        if option_button(
            ui,
            if gate {
                "[ noise gate: on ]"
            } else {
                "[ noise gate: off ]"
            },
            "noise gate",
            gate,
            t,
        )
        .clicked()
        {
            let settings = ovvc_ipc::VoiceInputSettings {
                noise_gate: !gate,
                ..state.voice.input.clone()
            };
            actions.push(Action::SetVoiceInput(settings));
        }
        let agc = state.voice.input.agc;
        if option_button(
            ui,
            if agc {
                "[ auto gain: on ]"
            } else {
                "[ auto gain: off ]"
            },
            "automatic gain",
            agc,
            t,
        )
        .clicked()
        {
            let settings = ovvc_ipc::VoiceInputSettings {
                agc: !agc,
                ..state.voice.input.clone()
            };
            actions.push(Action::SetVoiceInput(settings));
        }
        let aec = state.voice.input.echo_cancellation;
        if option_button(
            ui,
            if aec {
                "[ echo cancel: on ]"
            } else {
                "[ echo cancel: off ]"
            },
            "echo cancellation",
            aec,
            t,
        )
        .clicked()
        {
            let settings = ovvc_ipc::VoiceInputSettings {
                echo_cancellation: !aec,
                ..state.voice.input.clone()
            };
            actions.push(Action::SetVoiceInput(settings));
        }
        let push_to_mute = state.voice.input.push_to_mute;
        if option_button(
            ui,
            if push_to_mute {
                "[ push-to-mute: on ]"
            } else {
                "[ push-to-mute: off ]"
            },
            "push-to-mute",
            push_to_mute,
            t,
        )
        .clicked()
        {
            let settings = ovvc_ipc::VoiceInputSettings {
                push_to_mute: !push_to_mute,
                ..state.voice.input.clone()
            };
            actions.push(Action::SetVoiceInput(settings));
        }
        let priority = state.voice.input.priority_speaker;
        if option_button(
            ui,
            if priority {
                "[ priority: on ]"
            } else {
                "[ priority: off ]"
            },
            "priority speaker",
            priority,
            t,
        )
        .clicked()
        {
            let settings = ovvc_ipc::VoiceInputSettings {
                priority_speaker: !priority,
                ..state.voice.input.clone()
            };
            actions.push(Action::SetVoiceInput(settings));
        }
    });
    ui.label(
        RichText::new("hold F9 to mute; priority lowers others while you speak")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "microphone level", Some("simple"), t);
    if let Some(audio) = &state.voice.audio {
        microphone_meter(ui, audio, t);
    } else {
        ui.label(
            RichText::new("join a call to see the live input level")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
    }
    row_divider(ui, t);

    settings_label(ui, "mic test", Some("simple"), t);
    if state.voice.joined() {
        let on = state.voice.mic_test;
        if option_button(
            ui,
            if on {
                "[ mic test: on ]"
            } else {
                "[ mic test: off ]"
            },
            "microphone loopback test",
            on,
            t,
        )
        .clicked()
        {
            actions.push(Action::SetMicTest(!on));
        }
        ui.label(
            RichText::new(if on {
                "playing your microphone back; nothing is sent while it runs"
            } else {
                "hear your microphone through the output device"
            })
            .size(m::TYPE_MICRO)
            .color(t.muted),
        );
    } else {
        ui.label(
            RichText::new("join a call to run a microphone test")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
    }
    row_divider(ui, t);
}

fn voice_camera_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    section_header(ui, "camera", t);
    if let Some(options) = state.video_options.clone() {
        settings_label(ui, "camera device", Some("simple"), t);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for index in 0..4u32 {
                let selected = options.camera_index == index;
                let response = option_button(
                    ui,
                    &format!("camera {index}"),
                    &format!("camera {index}"),
                    selected,
                    t,
                );
                if response.clicked() {
                    update_video_options(state, actions, |options| {
                        options.camera_index = index;
                    });
                }
            }
        });
        ui.label(
            RichText::new("asks the camera for this mode; the driver may clamp it")
                .size(m::TYPE_MICRO)
                .color(t.muted),
        );
        row_divider(ui, t);

        settings_label(ui, "camera resolution", Some("simple"), t);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (width, height, label) in [
                (640u32, 480u32, "480p"),
                (1280, 720, "720p"),
                (1920, 1080, "1080p"),
            ] {
                let selected = options.camera_width == width && options.camera_height == height;
                let response = option_button(
                    ui,
                    label,
                    &format!("camera resolution: {label}"),
                    selected,
                    t,
                );
                if response.clicked() {
                    update_video_options(state, actions, |options| {
                        options.camera_width = width;
                        options.camera_height = height;
                    });
                }
            }
        });
        ui.label(
            RichText::new("even sizes; the camera reports what it chose")
                .size(m::TYPE_MICRO)
                .color(t.muted),
        );
        row_divider(ui, t);

        settings_label(ui, "camera frame rate", Some("simple"), t);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for fps in [15u32, 30, 60] {
                let selected = options.camera_fps == fps;
                let response = option_button(
                    ui,
                    &format!("{fps} fps"),
                    &format!("camera frame rate: {fps} fps"),
                    selected,
                    t,
                );
                if response.clicked() {
                    update_video_options(state, actions, |options| {
                        options.camera_fps = fps;
                    });
                }
            }
        });
        ui.label(
            RichText::new("a live camera restarts when its mode changes")
                .size(m::TYPE_MICRO)
                .color(t.muted),
        );
        row_divider(ui, t);

        if let Some(author) = state.identity
            && state.voice.local_state(author).video
        {
            if let Some(texture) =
                preview_texture(ui, state, author, ovvc_ipc::VideoSourceKind::Camera)
            {
                video_preview(ui, &texture, t);
            }
        } else {
            ui.label(
                RichText::new("preview appears while your camera is on")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        }
        row_divider(ui, t);
    } else if state.supports_capability(ovvc_ipc::CAP_VIDEO_OPTIONS) {
        ui.label(
            RichText::new("loading camera settings…")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
        row_divider(ui, t);
    } else {
        ui.label(
            RichText::new("this build does not expose camera settings")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
        row_divider(ui, t);
    }
}

fn voice_screen_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    section_header(ui, "screen share", t);
    if let Some(options) = state.video_options.clone() {
        settings_label(ui, "screen resolution", Some("simple"), t);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (width, height, label) in [
                (1280u32, 720u32, "720p"),
                (1920, 1080, "1080p"),
                (2560, 1440, "1440p"),
            ] {
                let selected = options.screen_width == width && options.screen_height == height;
                let response = option_button(
                    ui,
                    label,
                    &format!("screen resolution: {label}"),
                    selected,
                    t,
                );
                if response.clicked() {
                    update_video_options(state, actions, |options| {
                        options.screen_width = width;
                        options.screen_height = height;
                    });
                }
            }
        });
        ui.label(
            RichText::new("fits the source and keeps its shape")
                .size(m::TYPE_MICRO)
                .color(t.muted),
        );
        row_divider(ui, t);

        settings_label(ui, "screen frame rate", Some("simple"), t);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for fps in [5u32, 10, 15, 30] {
                let selected = options.screen_fps == fps;
                let response = option_button(
                    ui,
                    &format!("{fps} fps"),
                    &format!("screen frame rate: {fps} fps"),
                    selected,
                    t,
                );
                if response.clicked() {
                    update_video_options(state, actions, |options| {
                        options.screen_fps = fps;
                    });
                }
            }
        });
        ui.label(
            RichText::new("lower rates use less CPU and bandwidth")
                .size(m::TYPE_MICRO)
                .color(t.muted),
        );
        row_divider(ui, t);

        settings_label(ui, "share cursor", Some("simple"), t);
        let response = option_button(
            ui,
            if options.screen_cursor {
                "[ cursor: on ]"
            } else {
                "[ cursor: off ]"
            },
            "share the mouse pointer",
            options.screen_cursor,
            t,
        );
        if response.clicked() {
            update_video_options(state, actions, |options| {
                options.screen_cursor = !options.screen_cursor;
            });
        }
        row_divider(ui, t);

        settings_label(ui, "video quality", Some("simple"), t);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            for (label, crf) in [("sharp", 28u8), ("balanced", 35), ("light", 42)] {
                let selected = options.screen_quality == crf;
                let response =
                    option_button(ui, label, &format!("video quality: {label}"), selected, t);
                if response.clicked() {
                    update_video_options(state, actions, |options| {
                        options.screen_quality = crf;
                    });
                }
            }
        });
        ui.label(
            RichText::new("shared by both encoders")
                .size(m::TYPE_MICRO)
                .color(t.muted),
        );
        row_divider(ui, t);

        if state.supports_capability(ovvc_ipc::CAP_SCREEN_AUDIO) {
            settings_label(ui, "share audio", Some("simple"), t);
            let audio_on = options.screen_audio;
            if option_button(
                ui,
                if audio_on {
                    "[ audio: on ]"
                } else {
                    "[ audio: off ]"
                },
                "share audio",
                audio_on,
                t,
            )
            .clicked()
            {
                update_video_options(state, actions, |options| {
                    options.screen_audio = !audio_on;
                });
            }
            ui.label(
                RichText::new("mixes the desktop monitor into your microphone")
                    .size(m::TYPE_MICRO)
                    .color(t.muted),
            );
            row_divider(ui, t);
        }

        if let Some(author) = state.identity
            && state.voice.local_state(author).screen_share
        {
            if let Some(texture) =
                preview_texture(ui, state, author, ovvc_ipc::VideoSourceKind::Screen)
            {
                video_preview(ui, &texture, t);
                if option_button(
                    ui,
                    "[ fullscreen ]",
                    "show the shared screen fullscreen",
                    false,
                    t,
                )
                .clicked()
                {
                    state.voice.screen_fullscreen = true;
                }
            }
        } else {
            ui.label(
                RichText::new("preview appears while you share")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        }
    } else if state.supports_capability(ovvc_ipc::CAP_VIDEO_OPTIONS) {
        ui.label(
            RichText::new("loading screen-share settings…")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
    } else {
        ui.label(
            RichText::new("this build does not expose screen-share settings")
                .size(m::TYPE_SMALL)
                .color(t.muted),
        );
    }
    row_divider(ui, t);

    ui.add_space(4.0);
    ui.label(
        RichText::new("applies to the next capture")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
}

fn voice_encoding_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    section_header(ui, "encoding", t);
    settings_label(ui, "codec", Some("live"), t);
    settings_value(ui, "vp9 · the wire codec", t);
    ui.label(
        RichText::new("the transport packetises VP9; a hardware encoder must emit VP9")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "hardware acceleration", Some("simple"), t);
    let on = state
        .video_options
        .as_ref()
        .map(|options| options.hardware_accel)
        .unwrap_or(false);
    if option_button(
        ui,
        if on {
            "[ hardware: on ]"
        } else {
            "[ hardware: off ]"
        },
        "hardware acceleration",
        on,
        t,
    )
    .clicked()
    {
        update_video_options(state, actions, |options| {
            options.hardware_accel = !on;
        });
    }
    ui.label(
        RichText::new("tries VAAPI or QSV vp9 first, then software libvpx-vp9")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "bitrate ceiling", Some("simple"), t);
    let bitrate = state
        .video_options
        .as_ref()
        .map(|options| options.bitrate_kbps)
        .unwrap_or(0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (kbps, label) in [
            (0u32, "auto"),
            (1000, "1 Mbps"),
            (2000, "2 Mbps"),
            (4000, "4 Mbps"),
        ] {
            let selected = bitrate == kbps;
            let response =
                option_button(ui, label, &format!("bitrate ceiling: {label}"), selected, t);
            if response.clicked() && !selected {
                update_video_options(state, actions, |options| {
                    options.bitrate_kbps = kbps;
                });
            }
        }
    });
    ui.label(
        RichText::new("auto keeps constant quality; a cap helps a weak link")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "effective encoder", Some("live"), t);
    let encoder = state
        .video_status
        .as_ref()
        .map(|status| status.encoder.clone())
        .unwrap_or_else(|| {
            if state.voice.joined() {
                "no capture running".to_string()
            } else {
                "join a call to start a capture".to_string()
            }
        });
    settings_value(ui, &encoder, t);
    ui.label(
        RichText::new("the encoder that actually ran, including a software fallback")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);
}

// --- keybinds --------------------------------------------------------------

fn keybinds_live_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    settings_label(ui, "push-to-talk key", Some("live"), t);
    ui.horizontal(|ui| {
        settings_value(ui, "F8", t);
        if option_button(ui, "[ open voice ]", "open the voice settings", false, t).clicked() {
            state.settings_tab = SettingsTab::VoiceVideo;
        }
    });
    ui.label(
        RichText::new("push-to-talk is toggled in voice; the key is read-only in this build")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "push-to-mute key", Some("live"), t);
    settings_value(ui, "F9", t);
    ui.label(
        RichText::new("hold it to silence the microphone without changing the mute flag")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);
}

#[cfg(feature = "unbacked-ui")]
fn keybinds_planned_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    for (label, reason) in [
        ("mute", "a rebindable mute key is planned"),
        ("deafen", "a rebindable deafen key is planned"),
        ("camera", "a camera key is planned"),
        ("screen share", "a screen-share key is planned"),
        ("answer or decline", "call answer keys are planned"),
        ("configurable bindings", "rebinding every action is planned"),
    ] {
        planned_row(ui, label, reason, t);
    }
}

// --- language --------------------------------------------------------------

#[cfg(feature = "unbacked-ui")]
fn language_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    planned_row(
        ui,
        "language",
        "the interface is English-only in this build",
        t,
    );
    planned_row(ui, "timezone", "quiet hours use a fixed daily window", t);
    planned_row(
        ui,
        "24-hour clock",
        "clock format follows the locale today; a choice is planned",
        t,
    );
    planned_row(
        ui,
        "date format",
        "date format follows the locale today; a choice is planned",
        t,
    );
}

// --- advanced --------------------------------------------------------------

fn advanced_links_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    settings_label(ui, "diagnostics", Some("simple"), t);
    if icon_button(
        ui,
        Icon::Diagnostics,
        "diagnostics",
        "Open the diagnostics screen",
        t,
    )
    .clicked()
    {
        state.diagnostics_confirm_shutdown = false;
        state.screen = ScreenView::Diagnostics;
    }
    ui.label(
        RichText::new("error classes and the current alert")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "network map", Some("simple"), t);
    if icon_button(ui, Icon::Network, "network map", "Show the peer map", t).clicked() {
        state.screen = ScreenView::NetworkMap;
    }
    ui.label(
        RichText::new("swarms and peers across this commune")
            .size(m::TYPE_SMALL)
            .color(t.muted),
    );
    row_divider(ui, t);
}

#[cfg(feature = "unbacked-ui")]
fn advanced_network_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    planned_row(ui, "proxy", "outbound proxy settings are planned", t);
    planned_row(ui, "QoS", "packet priority markings are planned", t);
}

#[cfg(feature = "unbacked-ui")]
fn advanced_developer_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    planned_row(
        ui,
        "experimental flags",
        "unstable features are not exposed yet",
        t,
    );
    planned_row(
        ui,
        "developer mode",
        "extra diagnostics and logs are planned",
        t,
    );
    planned_row(
        ui,
        "reset settings",
        "a full reset is planned; nothing is deleted today",
        t,
    );
}

// --- network ---------------------------------------------------------------

fn network_state_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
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
                if icon_button(
                    ui,
                    Icon::Offline,
                    "go offline",
                    "Take this commune offline",
                    t,
                )
                .clicked()
                {
                    actions.push(Action::Disconnect { guild_id });
                }
            } else if icon_button(
                ui,
                Icon::Online,
                "go online",
                "Bring this commune online",
                t,
            )
            .clicked()
            {
                actions.push(Action::Connect { guild_id });
            }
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
        let reason = if ready {
            "create and copy the invite code"
        } else {
            "take the commune online first"
        };
        if icon_button_enabled(ui, Icon::Invite, "open invite", reason, ready, t).clicked() {
            state.invite_code.clear();
            state.dialog = Dialog::Invite;
        }
    }
    ui.label(
        RichText::new(
            "same network: the local address in the invite is enough. different networks: forward the listen port on the router and set the public invite address below.",
        )
        .size(m::TYPE_SMALL)
        .color(t.muted),
    );
    row_divider(ui, t);

    ui.add_space(4.0);
    ui.label(
        RichText::new(
            "a configured relay is used for a circuit; ovvc itself runs no relay service.",
        )
        .size(m::TYPE_SMALL)
        .color(t.muted),
    );
}

/// Per-user transport choices. They are applied to the next connect; a live
/// call is never silently restarted to change a mapping.
fn network_transport_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    settings_label(ui, "router mapping", Some("simple"), t);
    ui.checkbox(&mut state.network_upnp, "UPnP");
    ui.checkbox(&mut state.network_natpmp, "NAT-PMP");
    ui.label(
        RichText::new(
            "asks this router for an inbound mapping on the next connect; a router refusal is reported, not hidden",
        )
        .size(m::TYPE_SMALL)
        .color(t.muted),
    );
    row_divider(ui, t);

    settings_label(ui, "STUN servers", Some("advanced"), t);
    ui.add(
        egui::TextEdit::singleline(&mut state.network_stun)
            .desired_width(ui.available_width().min(320.0))
            .frame(field_frame(t))
            .hint_text("stun.example.org:3478, ..."),
    );
    ui.label(
        RichText::new(
            "host:port endpoints used only to classify this NAT; empty sends no classification traffic",
        )
        .size(m::TYPE_SMALL)
        .color(t.muted),
    );
    ui.label(
        RichText::new("these transport choices apply on the next connect or reconnect")
            .size(m::TYPE_MICRO)
            .color(t.muted),
    );
    row_divider(ui, t);
}

fn network_address_group(
    ui: &mut egui::Ui,
    state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    if visible(DetailItem::NetworkAddresses, state.detail_level) {
        let field_width = ui.available_width().min(320.0);
        let label = settings_label(
            ui,
            "listen address",
            Some(detail_tag(DetailItem::NetworkAddresses)),
            t,
        );
        ui.add(
            egui::TextEdit::singleline(&mut state.network_listen)
                .desired_width(field_width)
                .frame(field_frame(t)),
        )
        .labelled_by(label.id);
        ui.label(
            RichText::new(
                "keep the listen port fixed so the router forward and the invite keep pointing at the same place.",
            )
            .size(m::TYPE_SMALL)
            .color(t.muted),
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
                .desired_width(field_width)
                .frame(field_frame(t)),
        )
        .labelled_by(label.id);
        ui.label(
            RichText::new(
                "used first in the invite. tick UPnP or NAT-PMP below to request a mapping, or enter the address yourself.",
            )
            .size(m::TYPE_SMALL)
            .color(t.muted),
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
                .desired_width(field_width)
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
                .desired_width(field_width)
                .frame(field_frame(t)),
        )
        .labelled_by(label.id);
        ui.label(
            RichText::new(
                "a relay can carry the connection when peers cannot connect directly; ovvc runs no relay service, so leave this empty unless you have one.",
            )
            .size(m::TYPE_SMALL)
            .color(t.muted),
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

    if visible(DetailItem::Policy, state.detail_level) {
        settings_label(ui, "policy", Some(detail_tag(DetailItem::Policy)), t);
        match &state.policy {
            None => settings_value(ui, "not loaded yet", t),
            Some(view) => {
                ui.label(
                    RichText::new(format!(
                        "commune {} / {}",
                        view.guild.profile.name(),
                        view.guild.topology.name()
                    ))
                    .size(m::TYPE_MICRO)
                    .color(t.text),
                );
                for row in ovvc_frontend::policy_axis_rows(view) {
                    ui.label(
                        RichText::new(format!(
                            "{:<16} commune {:<14} floor {:<14} effective {}{}",
                            row.axis,
                            row.guild,
                            row.client_floor,
                            row.effective,
                            if row.raised { " *" } else { "" }
                        ))
                        .size(m::TYPE_MICRO)
                        .color(if row.raised {
                            t.yellow
                        } else {
                            t.muted
                        }),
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
                        .color(t.muted),
                );
                ui.label(
                    RichText::new("view only")
                        .size(m::TYPE_MICRO)
                        .color(t.muted),
                );
            }
        }
        row_divider(ui, t);
    }
}

#[cfg(feature = "unbacked-ui")]
fn plugins_group(
    ui: &mut egui::Ui,
    _state: &mut AppState,
    _actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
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
    settings_value(ui, "configured by the app", t);
    row_divider(ui, t);

    settings_label(ui, "sandbox", Some("expert"), t);
    settings_value(ui, "[ not implemented ]", t);
    row_divider(ui, t);
}

fn draw_settings_page(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    // Escape clears the nav filter first; a second press closes settings.
    if ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
        if !state.settings_search.is_empty() {
            state.settings_search.clear();
        } else {
            state.screen = ScreenView::Chat;
            return;
        }
    }
    let scope = if state.screen == ScreenView::CommuneSettings {
        SettingsScope::Commune
    } else {
        SettingsScope::User
    };
    let all_tabs = SettingsTab::tabs_for_scope(state, scope);
    if !all_tabs.contains(&state.settings_tab) {
        // The roles tab is conditional, and a user page must never fall back
        // to a commune section. Choose the first section that belongs to this
        // surface.
        if let Some(first) = all_tabs.first() {
            state.settings_tab = *first;
        }
    }
    // Up/Down and Left/Right change sections only when no text field has
    // focus, so editing the search field or a name does not jump sections.
    if !ui.ctx().text_edit_focused() {
        let filtered = settings_filtered_tabs(state, scope);
        let nav_tabs: &[SettingsTab] = if filtered.is_empty() {
            &all_tabs
        } else {
            &filtered
        };
        let (up, down, left, right) = ui.input(|input| {
            (
                input.key_pressed(egui::Key::ArrowUp),
                input.key_pressed(egui::Key::ArrowDown),
                input.key_pressed(egui::Key::ArrowLeft),
                input.key_pressed(egui::Key::ArrowRight),
            )
        });
        if (up || down || left || right) && !nav_tabs.is_empty() {
            let current = nav_tabs
                .iter()
                .position(|tab| *tab == state.settings_tab)
                .unwrap_or(0);
            let next = if up || left {
                current.saturating_sub(1)
            } else {
                (current + 1).min(nav_tabs.len() - 1)
            };
            state.settings_tab = nav_tabs[next];
        }
    }

    let title = match scope {
        SettingsScope::User => "settings",
        SettingsScope::Commune => "commune settings",
    };
    if page_header(ui, "settings-header", title, t) {
        state.screen = ScreenView::Chat;
        return;
    }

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
            let width = ui.available_width();
            let columns = settings_column_count(width);
            let nav = (width * 0.20).clamp(m::SETTINGS_NAV_MIN, m::SETTINGS_NAV_MAX);
            if width >= 900.0 {
                let rail = (width * 0.215).clamp(m::SETTINGS_RAIL_MIN, m::SETTINGS_RAIL_MAX);
                let content = (width - nav - rail - 20.0 - 12.0 - 1.0 - 12.0)
                    .clamp(220.0, m::SETTINGS_CONTENT_MAX);
                let full = ui.available_rect_before_wrap();
                let nav_rect = egui::Rect::from_min_size(full.min, egui::vec2(nav, full.height()));
                let content_rect = egui::Rect::from_min_size(
                    egui::pos2(full.left() + nav + 20.0, full.top()),
                    egui::vec2(content, full.height()),
                );
                let divider_x = content_rect.right() + 12.0;
                let rail_rect = egui::Rect::from_min_size(
                    egui::pos2(divider_x + 12.0, full.top()),
                    egui::vec2(rail, full.height()),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(nav_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| settings_nav(ui, state, actions, t, nav, scope),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(content_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| {
                        // A bright default scrollbar reads as a second divider.
                        ui.spacing_mut().scroll.bar_width = 1.0;
                        ui.spacing_mut().scroll.bar_inner_margin = 0.0;
                        ui.spacing_mut().scroll.foreground_color = false;
                        ui.visuals_mut().widgets.inactive.bg_fill = t.border;
                        egui::ScrollArea::vertical()
                            .id_salt("settings-content")
                            .auto_shrink([false, false])
                            .max_width(content)
                            .show(ui, |ui| {
                                settings_list(ui, state, actions, t, content, columns);
                            });
                    },
                );
                // The separator spans the content region, from the first row
                // to the bottom of the panel. It is dimmer than the structural
                // border so it separates without competing.
                ui.painter().vline(
                    divider_x,
                    full.y_range(),
                    Stroke::new(1.0, t.border.gamma_multiply(m::SETTINGS_DIVIDER_DIM)),
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(rail_rect)
                        .layout(egui::Layout::top_down(egui::Align::Min)),
                    |ui| level_rail(ui, state, actions, t, rail),
                );
                // The children were placed absolutely; advance the parent past
                // the region so the panel's cursor is correct.
                ui.advance_cursor_after_rect(full);
            } else {
                let nav = nav
                    .min(width * 0.35)
                    .max(m::SETTINGS_NAV_MIN.min(width * 0.35));
                let content = (width - nav - 16.0).max(120.0);
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 0.0;
                    settings_nav(ui, state, actions, t, nav, scope);
                    ui.add_space(16.0);
                    ui.scope(|ui| {
                        ui.spacing_mut().scroll.bar_width = 1.0;
                        ui.spacing_mut().scroll.bar_inner_margin = 0.0;
                        ui.spacing_mut().scroll.foreground_color = false;
                        ui.visuals_mut().widgets.inactive.bg_fill = t.border;
                        egui::ScrollArea::vertical()
                            .id_salt("settings-content-narrow")
                            .auto_shrink([false, false])
                            .max_width(content)
                            .show(ui, |ui| {
                                // The scroll area sits inside the horizontal
                                // nav row, so its first child must state the
                                // vertical flow explicitly; otherwise the rail
                                // is placed beside the list and clips off the
                                // right edge at 760.
                                ui.vertical(|ui| {
                                    settings_list(ui, state, actions, t, content, columns);
                                    ui.add_space(12.0);
                                    let rail = content.min(m::SETTINGS_RAIL_MAX);
                                    level_rail(ui, state, actions, t, rail);
                                });
                            });
                    });
                });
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
                        .color(t.muted),
                    );
                    ui.label(
                        RichText::new(
                            "after you finish, ovvc brings it online and shows the invite to send a friend.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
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
                        .color(t.muted),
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
                if icon_button(ui, Icon::Add, "pick image", "Choose an avatar image", t).clicked() {
                    actions.push(Action::PickAvatar);
                }
                if state.avatar_image(author).is_some()
                    && icon_button(ui, Icon::Delete, "use identicon", "Clear the avatar", t)
                        .clicked()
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
                .color(t.muted),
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
                            .color(t.muted),
                    );
                }
            }
            row_divider(ui, t);
        }
        WizardStep::VoiceVideo => {
            settings_label(ui, "input device", Some("system default"), t);
            settings_value(ui, "default microphone", t);
            row_divider(ui, t);

            settings_label(ui, "output device", Some("system default"), t);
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
                RichText::new("the app opens the default audio device; the call panel owns the live voice controls.")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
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
                .color(t.muted),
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
                    "a friend outside your network dials this. tick UPnP or NAT-PMP below to request a mapping, or forward the listen port manually and put the public IP or DNS name here.",
                )
                .size(m::TYPE_SMALL)
                .color(t.muted),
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
                    "a relay can reserve a circuit for this connection; ovvc does not run a relay service, so leave this empty unless you have one.",
                )
                .size(m::TYPE_SMALL)
                .color(t.muted),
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
                .color(t.muted),
            );
            ui.label(
                RichText::new("finish is enabled when the identity and theme steps are complete.")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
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
                                    state.report(
                                        ErrorClass::Operational,
                                        Some("storage"),
                                        format!("could not save the theme: {error:#}"),
                                    );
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
                    .color(t.muted),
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
    if page_header(ui, "network-map-header", "network map: swarms and peers", t) {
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
                "this device",
                t.accent,
                t.panel,
                t.accent,
            );
            // The map is painted, so the device node needs its own accessible
            // label; otherwise a screen reader (and the render test) sees only
            // the canvas and the legend.
            let device_label = format!("you / {name}, this device");
            let device = ui.interact(
                center_rect,
                ui.scope_id().with("network-map-device"),
                Sense::hover(),
            );
            device.widget_info(|| {
                egui::WidgetInfo::labeled(egui::Role::Label, true, device_label.clone())
            });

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
                    "direct",
                    t.cyan,
                    t.panel,
                    t.border,
                );
                painter.line_segment(
                    [center_rect.center(), rect.center()],
                    Stroke::new(1.0, t.accent_dim),
                );
                swarm_nodes.push((label, "direct".to_string(), rect));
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
                RichText::new(facts.status_word())
                    .size(m::TYPE_SMALL)
                    .color(if facts.online { t.green } else { t.muted }),
            );
            panel_ui.label(
                RichText::new(facts.peer_label())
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
                panel_ui.label(RichText::new(subtitle).size(m::TYPE_MICRO).color(t.muted));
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
                .color(t.muted),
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
    if page_header(ui, "diagnostics-header", "diagnostics", t) {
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
                            "the error list keeps the codes and this screen keeps the log path. raw internal messages are never shown.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                    );
                    ui.add_space(6.0);
                    section_header(ui, "error classes", t);
                    for (label, colour, text) in [
                        ("! bug", t.red, "a failure that names the log file"),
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
                    let latest = state
                        .error_entries
                        .first()
                        .and_then(|entry| ovvc_frontend::error_code_by_id(entry.code));
                    match latest {
                        Some(code) => {
                            let (kind, colour) = alert_style(Some(code.class), t);
                            ui.label(
                                RichText::new(format!("{kind}  {}  {}", code.id, code.title))
                                    .size(m::TYPE_MICRO)
                                    .color(colour),
                            );
                            ui.label(
                                RichText::new(code.detail)
                                    .size(m::TYPE_MICRO)
                                    .color(t.text),
                            );
                            ui.label(
                                RichText::new(format!("do  {}", code.action))
                                    .size(m::TYPE_MICRO)
                                    .color(t.muted),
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
                        None => match &state.notice {
                            Some(notice) => {
                                ui.label(
                                    RichText::new(format!("notice  {notice}"))
                                        .size(m::TYPE_MICRO)
                                        .color(t.accent),
                                );
                            }
                            None => {
                                ui.label(
                                    RichText::new("-- no current alert --")
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                        },
                    }
                    ui.add_space(6.0);
                    section_header(ui, "service", t);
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
                                    .color(t.muted),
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
                    if visible(DetailItem::Policy, state.detail_level) {
                        ui.add_space(6.0);
                        section_header(ui, "policy", t);
                        match &state.policy {
                            None => {
                                ui.label(
                                    RichText::new("not loaded yet")
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                            Some(view) => {
                                ui.label(
                                    RichText::new(format!(
                                        "commune {} / {}",
                                        view.guild.profile.name(),
                                        view.guild.topology.name()
                                    ))
                                    .size(m::TYPE_MICRO)
                                    .color(t.text),
                                );
                                for row in ovvc_frontend::policy_axis_rows(view) {
                                    ui.label(
                                        RichText::new(format!(
                                            "{:<16} commune {:<14} floor {:<14} effective {}{}",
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
                                    RichText::new("view only")
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                        }
                    }
                    ui.add_space(6.0);
                    section_header(ui, "actions", t);
                    ui.horizontal_wrapped(|ui| {
                        if let Some(log) = &state.error_log
                            && icon_text_button(ui, "c", "copy log path", "Copy the log path", t).clicked()
                        {
                            ui.ctx().copy_text(log.clone());
                            state.notice = Some("log path copied".to_string());
                        }
                        if icon_text_button(ui, "r", "refresh", "Refresh this screen", t).clicked() {
                            actions.push(Action::Refresh);
                        }
                        if state.diagnostics_confirm_shutdown {
                            if icon_text_button(ui, "!", "confirm shutdown", "Confirm stopping the service", t).clicked() {
                                state.diagnostics_confirm_shutdown = false;
                                actions.push(Action::ShutdownDaemon);
                            }
                            if icon_text_button(ui, "x", "cancel", "Cancel and close", t).clicked() {
                                state.diagnostics_confirm_shutdown = false;
                            }
                        } else if icon_text_button(ui, "!", "stop service", "Stop the service after confirming", t).clicked() {
                            state.diagnostics_confirm_shutdown = true;
                        }
                    });
                    ui.label(
                        RichText::new(
                            "diagnostics is the only place for the log path and policy notes; the main chat stays clean.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("TUI / diagnostics: /status /config /policy, same data, text only")
                            .size(m::TYPE_SMALL)
                            .color(t.muted),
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

pub(crate) fn format_time(timestamp: u64) -> String {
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
        ui.label(RichText::new(day).size(t.small).color(t.muted));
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
        assert!(!visible(DetailItem::Diagnostics, DetailLevel::Advanced));
        assert!(visible(DetailItem::Diagnostics, DetailLevel::Expert));
        assert!(!visible(DetailItem::Policy, DetailLevel::Advanced));
        assert!(visible(DetailItem::Policy, DetailLevel::Expert));

        // The rail prose is generated from the same rows.
        assert_eq!(
            detail_prose(DetailLevel::Simple),
            "identity, avatar, bio, presence"
        );
        assert!(!detail_prose(DetailLevel::Advanced).contains("pronouns"));
        assert!(detail_prose(DetailLevel::Advanced).contains("quiet hours"));
        assert!(!detail_prose(DetailLevel::Expert).contains("media keys"));
        assert!(!detail_prose(DetailLevel::Expert).contains("trust"));
        assert!(!detail_prose(DetailLevel::Expert).contains("transport"));
        assert!(detail_prose(DetailLevel::Expert).contains("roles"));
        assert!(detail_prose(DetailLevel::Expert).contains("diagnostics"));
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

        // The dialog and diagnostics read the registry sentence, not a daemon
        // message, so no user-facing text can grow a log path of its own.
        for entry in ovvc_frontend::ERROR_CODES {
            for text in [entry.title, entry.detail, entry.action] {
                assert!(!text.contains("/tmp/ovvc"), "{} leaks a path", entry.id);
            }
        }
    }

    #[test]
    fn the_error_control_uses_the_worst_open_class() {
        let t = theme::Palette::default();
        let mut state = AppState::new();
        assert_eq!(worst_error_colour(&state, &t), t.muted);

        state.push_error(ovvc_frontend::error_code_for(ErrorClass::User, None));
        assert_eq!(worst_error_colour(&state, &t), t.muted);

        state.push_error(ovvc_frontend::error_code_for(ErrorClass::Operational, None));
        assert_eq!(worst_error_colour(&state, &t), t.yellow);

        state.push_error(ovvc_frontend::error_code_for(ErrorClass::Security, None));
        assert_eq!(worst_error_colour(&state, &t), t.red);
    }

    #[test]
    fn the_audio_status_speaks_plainly_at_every_detail_level() {
        let flowing = stats("webrtc", 35, 0, false);
        assert_eq!(
            audio_status(&flowing),
            ("audio is flowing".to_string(), true)
        );

        // No keyring, or a peer key that is missing, still reads as plain
        // "not reaching you" rather than naming the key state.
        let missing = VoiceAudioStats {
            e2ee: false,
            epoch: 0,
            ..stats("webrtc", 35, 0, false)
        };
        assert_eq!(
            audio_status(&missing),
            ("audio is not reaching you".to_string(), false)
        );

        // Dropped frames remain visible, but as a plain warning with no counts,
        // key name or transport vocabulary.
        let dropped = VoiceAudioStats {
            e2ee_errors: 3,
            ..flowing
        };
        let (status, healthy) = audio_status(&dropped);
        assert!(!healthy);
        assert_eq!(status, "audio is not reaching you; some audio was dropped");
        assert!(
            !status.chars().any(|c| c.is_ascii_digit()),
            "the warning must not show a frame count: {status}"
        );
    }

    #[test]
    fn the_call_stage_fits_without_stretching() {
        let wide = fit_within_size(egui::vec2(100.0, 100.0), 16.0 / 9.0);
        assert!((wide.x - 100.0).abs() < 0.01);
        assert!((wide.y - 56.25).abs() < 0.01);
        let tall = fit_within_size(egui::vec2(100.0, 100.0), 9.0 / 16.0);
        assert!((tall.x - 56.25).abs() < 0.01);
        assert!((tall.y - 100.0).abs() < 0.01);
        let ultrawide = fit_within_size(egui::vec2(100.0, 100.0), 21.0 / 9.0);
        assert!((ultrawide.x - 100.0).abs() < 0.01);
        assert!((ultrawide.y - 42.857).abs() < 0.05);
        let square = fit_within_size(egui::vec2(100.0, 40.0), 1.0);
        assert!((square.x - 40.0).abs() < 0.01);
        assert!((square.y - 40.0).abs() < 0.01);
    }

    #[test]
    fn a_star_topology_is_named_in_the_panel() {
        let root = AuthorId([1; 32]);
        let peer = AuthorId([2; 32]);
        let star = ovvc_control::CallTopology::Star {
            hub: root,
            leaves: vec![peer],
        };
        assert_eq!(voice_topology(&ovvc_control::CallTopology::Mesh), "mesh");
        assert_eq!(voice_topology(&star), "star");
    }
}
