//! The borderless load surface: the compact startup gate, its expanded
//! terminal log, the slow variant and the failure variant.
//!
//! The drawing code lives here rather than in `ui` because the loader is a
//! different window shape with a different lifecycle. Every shape and colour
//! comes from the shared palette and the `crate::widgets` primitives.

use std::time::Instant;

use crate::components;
use crate::loading;
use crate::metrics as m;
use crate::widgets::{self, Icon, StageTone, Tone};
use egui::{Align, Layout, Rect, RichText, Sense, Stroke, StrokeKind, UiBuilder, pos2, vec2};

use crate::startup::{Failure, Phase, Stage, StageState, Startup, StartupAction};
use crate::state::AppState;
use crate::theme;

/// Draw one frame of the load surface into `ui`.
pub fn draw(
    ui: &mut egui::Ui,
    startup: &mut Startup,
    state: &AppState,
    actions: &mut Vec<StartupAction>,
    now: Instant,
) {
    crate::motion::install(ui.ctx(), state.reduced_motion, state.motion_level);
    let t = theme::palette(ui.ctx());
    let full = ui.max_rect();
    // The board draws the load surface on the panel tone, not the chat
    // background: the compact frame is one flat #0C110D window.
    components::painter(ui).rect_filled(full, 0.0, t.panel);
    components::painter(ui).rect_stroke(
        full.shrink(0.5),
        0.0,
        Stroke::new(1.0, t.border),
        StrokeKind::Inside,
    );

    let width = full.width();
    let height = full.height();
    let phase = startup.phase(now);

    draw_strip(ui, full, startup, &t);

    let body = Rect::from_min_max(pos2(full.min.x, full.min.y + STRIP), full.max);
    components::scope_builder(
        ui,
        UiBuilder::new()
            .max_rect(body)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            components::gap(ui, vec2(0.0, 0.0));
            components::space(ui, 12.0);

            if phase == Phase::Failure {
                draw_failure_header(ui, startup, width, &t, actions);
            } else {
                draw_progress_header(ui, startup, state, phase, &t);
            }

            components::space(ui, 4.0);
            components::scope_builder(
                ui,
                UiBuilder::new()
                    .max_rect(Rect::from_min_size(
                        pos2(full.min.x + 12.0, full.min.y + stage_top(phase)),
                        vec2(width - 24.0, STAGE_LIST),
                    ))
                    .layout(Layout::top_down(Align::Min)),
                |ui| {
                    components::gap(ui, vec2(0.0, 4.0));
                    widgets::rule(ui, &t);
                    components::space(ui, 3.0);
                    draw_stages(ui, startup, &t);
                },
            );

            if startup.details_open() {
                let pane_height = log_height(height, phase);
                let top = full.min.y + log_top(phase);
                if pane_height < 32.0 {
                    // No room above the footer; the details toggle grows the
                    // window, so this only happens if the user shrinks it.
                    return;
                }
                components::scope_builder(
                    ui,
                    UiBuilder::new()
                        .max_rect(Rect::from_min_size(
                            pos2(full.min.x + 16.0, top),
                            vec2(width - 32.0, pane_height),
                        ))
                        .layout(Layout::top_down(Align::Min)),
                    |ui| draw_log(ui, startup, pane_height, &t),
                );
            }

            // The board places the footer rule on a band and the actions row
            // 31px below it, so the two are positioned instead of stacked.
            components::scope_builder(
                ui,
                UiBuilder::new()
                    .max_rect(Rect::from_min_size(
                        pos2(full.min.x + 12.0, full.min.y + height - footer_band(phase)),
                        vec2(width - 24.0, 1.0),
                    ))
                    .layout(Layout::top_down(Align::Min)),
                |ui| {
                    components::gap(ui, vec2(0.0, 0.0));
                    widgets::rule(ui, &t);
                },
            );
            components::scope_builder(
                ui,
                UiBuilder::new()
                    .max_rect(Rect::from_min_size(
                        pos2(full.min.x + 12.0, full.min.y + height - 32.0),
                        vec2(width - 24.0, 20.0),
                    ))
                    .layout(Layout::left_to_right(Align::Center)),
                |ui| {
                    components::gap(ui, vec2(0.0, 0.0));
                    draw_footer(ui, startup, phase, &t, actions);
                },
            );
        },
    );
}

/// Height of the drag strip that carries the brand, the stage count and the
/// loading grid. The board has no rule under it.
const STRIP: f32 = 28.0;

/// Height of the stage list, its rule and the gap above the first row.
const STAGE_LIST: f32 = 91.0;

/// The top of the stage list for the current phase. The failure header is
/// taller than the progress header, so it pushes the stages down.
pub fn stage_top(phase: Phase) -> f32 {
    if phase == Phase::Failure { 138.0 } else { 84.0 }
}

/// The height of the footer band, measured from its rule to the window edge.
/// The board's compact frame carries a 63px band; a failure keeps the older
/// 40px strip so its retry row stays on the same baseline.
pub fn footer_band(phase: Phase) -> f32 {
    if phase == Phase::Failure { 40.0 } else { 63.0 }
}

/// The top of the expanded log pane.
pub fn log_top(phase: Phase) -> f32 {
    if phase == Phase::Failure {
        230.0
    } else {
        184.0
    }
}

/// The scroll-area height that leaves the log pane's 12px frame margins and
/// the footer band free. This is the inner height `log_pane` is given.
pub fn log_height(height: f32, phase: Phase) -> f32 {
    (height - footer_band(phase) - log_top(phase) - 24.0).max(0.0)
}

fn draw_strip(ui: &mut egui::Ui, full: Rect, startup: &Startup, t: &theme::Palette) {
    let strip = Rect::from_min_size(full.min, vec2(full.width(), STRIP));
    components::painter(ui).rect_filled(strip, 0.0, t.panel);
    components::scope_builder(
        ui,
        UiBuilder::new()
            .max_rect(strip)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            components::gap(ui, vec2(0.0, 0.0));
            components::space(ui, 10.0);
            components::label(
                ui,
                RichText::new("ovvc")
                    .size(m::TYPE_LABEL)
                    .strong()
                    .color(t.accent),
            );
            components::space(ui, 8.0);
            components::label(ui, RichText::new("//").size(m::TYPE_LABEL).color(t.muted));
            components::space(ui, 8.0);
            let count = format!("{} / {}", startup.done_count(), Stage::ALL.len());
            components::label(ui, RichText::new(count).size(m::TYPE_LABEL).color(t.muted));
            components::with_layout(ui, Layout::right_to_left(Align::Center), |ui| {
                components::space(ui, 10.0);
                // The board's 19px grid: 5px cells with 2px gaps.
                let _ = loading::spinner_sized(ui, 5.4);
            });
        },
    );
    let drag = components::interact(ui, strip, egui::Id::unique("startup-drag"), Sense::drag());
    if drag.drag_started() {
        ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}

fn draw_progress_header(
    ui: &mut egui::Ui,
    startup: &Startup,
    state: &AppState,
    phase: Phase,
    t: &theme::Palette,
) {
    let (title, action) = if phase == Phase::Slow {
        let slow = if matches!(startup.stage(Stage::Dms), StageState::Active) {
            "direct message sync is taking longer than usual"
        } else {
            "commune sync is taking longer than usual"
        };
        ("still syncing", slow.to_string())
    } else {
        ("starting up", current_action(startup, state))
    };
    components::row(ui, |ui| {
        components::space(ui, 12.0);
        // The board carries the loading grid in the strip, not beside the
        // title, so this header is text only.
        components::allocate_ui_with_layout(
            ui,
            vec2(ui.available_width() - 12.0, 45.0),
            Layout::top_down(Align::Min),
            |ui| {
                components::gap(ui, vec2(0.0, 0.0));
                components::label(
                    ui,
                    RichText::new(title)
                        .size(m::TYPE_BODY_READ)
                        .strong()
                        .color(t.bright),
                );
                let action_color = if phase == Phase::Slow {
                    t.yellow
                } else {
                    t.text
                };
                components::space(ui, 10.0);
                components::label(
                    ui,
                    RichText::new(action)
                        .size(m::TYPE_MICRO)
                        .color(action_color),
                );
            },
        );
    });
    components::space(ui, 6.0);
}

fn draw_failure_header(
    ui: &mut egui::Ui,
    startup: &Startup,
    width: f32,
    t: &theme::Palette,
    actions: &mut Vec<StartupAction>,
) {
    let Some(failure) = startup.failure() else {
        return;
    };
    let title = failure_title(failure);
    let class = format!("! {}", failure.class.label());
    components::row(ui, |ui| {
        components::space(ui, 16.0);
        components::label(
            ui,
            RichText::new("!")
                .size(m::TYPE_HEADING)
                .strong()
                .color(t.yellow),
        );
        components::space(ui, 8.0);
        components::allocate_ui_with_layout(
            ui,
            vec2(width - 60.0, 24.0),
            Layout::top_down(Align::Min),
            |ui| {
                components::label(
                    ui,
                    RichText::new(title)
                        .size(m::TYPE_READ)
                        .strong()
                        .color(t.bright),
                );
            },
        );
    });
    components::space(ui, 4.0);
    components::row(ui, |ui| {
        components::space(ui, 16.0);
        components::label(
            ui,
            RichText::new(class)
                .size(m::TYPE_MICRO)
                .strong()
                .color(t.yellow),
        );
        components::with_layout(ui, Layout::right_to_left(Align::Center), |ui| {
            components::space(ui, 16.0);
            let (icon, label, help) = if startup.details_open() {
                (Icon::Up, "hide details", "Hide the startup log")
            } else {
                (Icon::Info, "details", "Show the startup log")
            };
            if widgets::icon_text_button(ui, icon, label, help, t).clicked() {
                actions.push(StartupAction::ToggleDetails);
            }
        });
    });
    components::space(ui, 2.0);
    components::row(ui, |ui| {
        components::space(ui, 16.0);
        components::allocate_ui_with_layout(
            ui,
            vec2(width - 32.0, 28.0),
            Layout::top_down(Align::Min),
            |ui| {
                components::add(
                    ui,
                    components::Label::new(
                        RichText::new(&failure.message)
                            .size(m::TYPE_MICRO)
                            .color(t.text),
                    )
                    .wrap(),
                );
            },
        );
    });
}

fn draw_stages(ui: &mut egui::Ui, startup: &Startup, t: &theme::Palette) {
    for stage in Stage::ALL {
        let (status, tone) = stage_row(stage, startup);
        let response = widgets::stage_row(ui, stage.label(), &status, tone, t);
        let _ = response;
    }
}

/// The status text and tone for one stage. The state itself is drawn as the
/// row's marker, so no bracket glyph is returned.
fn stage_row(stage: Stage, startup: &Startup) -> (String, StageTone) {
    match startup.stage(stage) {
        StageState::Done(status) => (status.clone(), StageTone::Done),
        StageState::Active => ("syncing".to_string(), StageTone::Active),
        StageState::Pending => {
            // A stage that never ran because an earlier one failed is not
            // "waiting"; the design names it "not started".
            let status = if startup.failure().is_some() {
                "not started"
            } else {
                "waiting"
            };
            (status.to_string(), StageTone::Pending)
        }
        StageState::Failed(reason) => (reason.clone(), StageTone::Failed),
    }
}

fn draw_log(ui: &mut egui::Ui, startup: &Startup, height: f32, t: &theme::Palette) {
    widgets::log_pane(ui, "startup-log", height, t, |ui| {
        components::row(ui, |ui| {
            components::label(
                ui,
                RichText::new("log")
                    .size(m::TYPE_SMALL)
                    .strong()
                    .color(t.bright),
            );
            components::with_layout(ui, Layout::right_to_left(Align::Center), |ui| {
                let count = format!("{} events", startup.log().len());
                components::label(ui, RichText::new(count).size(m::TYPE_MICRO).color(t.muted));
            });
        });
        components::space(ui, 2.0);
        widgets::rule(ui, t);
        components::space(ui, 4.0);
        for entry in startup.log() {
            let (tag_color, message_color) = match entry.tone {
                crate::startup::Tone::Good => (t.accent, t.text),
                crate::startup::Tone::Warning => (t.yellow, t.text),
                crate::startup::Tone::Error => (t.red, t.red),
                crate::startup::Tone::Info => (t.muted, t.text),
            };
            let message = if entry.count > 1 {
                format!("{}  ×{}", entry.message, entry.count)
            } else {
                entry.message.clone()
            };
            widgets::log_row(
                ui,
                &entry.at,
                entry.stage,
                &message,
                tag_color,
                message_color,
                t,
            );
        }
    });
}

fn draw_footer(
    ui: &mut egui::Ui,
    startup: &Startup,
    phase: Phase,
    t: &theme::Palette,
    actions: &mut Vec<StartupAction>,
) {
    components::row(ui, |ui| {
        match phase {
            Phase::Failure => {
                // A plugin policy failure cannot be retried from here: the
                // configuration is read once at launch. Do not offer a control
                // that cannot succeed.
                let policy_block = startup.failure().is_some_and(|failure| {
                    failure.stage == Stage::Plugins
                        && matches!(failure.class, ovvc_core::diagnostic::ErrorClass::Policy)
                });
                if !policy_block {
                    let retry = widgets::tooltip(
                        widgets::bordered_button(ui, "retry", t, Tone::Primary),
                        "Try the failed stage again",
                        t,
                    );
                    if retry.clicked() {
                        actions.push(StartupAction::Retry);
                    }
                    components::space(ui, 8.0);
                }
                // Security and policy failures are not bypassable by opening
                // offline, so the button is absent rather than dead.
                let offline_ok = startup.failure().is_some_and(|failure| {
                    !matches!(
                        failure.class,
                        ovvc_core::diagnostic::ErrorClass::Security
                            | ovvc_core::diagnostic::ErrorClass::Policy
                    )
                });
                if offline_ok {
                    let offline = widgets::tooltip(
                        widgets::bordered_button(ui, "open offline", t, Tone::Normal),
                        "Open without the commune. Direct messages stay unsynced.",
                        t,
                    );
                    if offline.clicked() {
                        actions.push(StartupAction::OpenOffline);
                    }
                    components::space(ui, 8.0);
                }
                let quit = widgets::tooltip(
                    widgets::bordered_button(ui, "quit", t, Tone::Quiet),
                    "Quit before the main window opens",
                    t,
                );
                if quit.clicked() {
                    actions.push(StartupAction::Quit);
                }
            }
            Phase::Slow => {
                let (icon, label, help) = if startup.details_open() {
                    (Icon::Up, "hide details", "Hide the startup log")
                } else {
                    (Icon::Info, "details", "Show the startup log")
                };
                if widgets::icon_text_button(ui, icon, label, help, t).clicked() {
                    actions.push(StartupAction::ToggleDetails);
                }
                components::with_layout(ui, Layout::right_to_left(Align::Center), |ui| {
                    components::space(ui, 16.0);
                    if widgets::icon_text_button(
                        ui,
                        Icon::Close,
                        "cancel",
                        "Stop waiting and choose retry or open offline",
                        t,
                    )
                    .clicked()
                    {
                        actions.push(StartupAction::Cancel);
                    }
                    components::space(ui, 12.0);
                    if widgets::icon_text_button(
                        ui,
                        Icon::Next,
                        "open offline",
                        "Open without the commune. Direct messages stay unsynced.",
                        t,
                    )
                    .clicked()
                    {
                        actions.push(StartupAction::OpenOffline);
                    }
                });
            }
            Phase::Loading => {
                let (icon, label, help) = if startup.details_open() {
                    (Icon::Up, "hide details", "Hide the startup log")
                } else {
                    (Icon::Info, "details", "Show the startup log")
                };
                if widgets::icon_text_button(ui, icon, label, help, t).clicked() {
                    actions.push(StartupAction::ToggleDetails);
                }
                if startup.details_open() {
                    components::space(ui, 12.0);
                    if widgets::icon_text_button(
                        ui,
                        Icon::Copy,
                        "copy log",
                        "Copy the startup log to the clipboard",
                        t,
                    )
                    .clicked()
                    {
                        actions.push(StartupAction::CopyLog);
                    }
                }
                // The board keeps both footer controls on the left, 12px
                // apart, rather than pushing quit to the far edge.
                components::space(ui, 12.0);
                if widgets::icon_text_button(
                    ui,
                    Icon::Close,
                    "quit",
                    "Quit before the main window opens",
                    t,
                )
                .clicked()
                {
                    actions.push(StartupAction::Quit);
                }
            }
        }
    });
}

fn current_action(startup: &Startup, state: &AppState) -> String {
    if startup.gate_ready() {
        return "opening the main window".to_string();
    }
    if startup.migrating() {
        return "updating your data".to_string();
    }
    match startup.stage(Stage::Commune) {
        StageState::Active => {
            let channel = state
                .selected_channel
                .and_then(|id| state.channels.iter().find(|channel| channel.id == id));
            let base = if let Some(channel) = channel {
                format!("joining #{}", channel.name)
            } else if let Some(guild) = state
                .selected_guild
                .and_then(|id| state.guilds.iter().find(|guild| guild.id == id))
            {
                format!("joining {}", guild.name)
            } else {
                "starting up".to_string()
            };
            // The expanded frame names the channel count; the compact frame
            // leaves it out, matching the design.
            if startup.details_open() && startup.channel_count() > 0 {
                format!("{base}, {} channels", startup.channel_count())
            } else {
                base
            }
        }
        StageState::Done(_) => "syncing direct messages".to_string(),
        StageState::Failed(_) => "startup stopped".to_string(),
        StageState::Pending => "starting up".to_string(),
    }
}

fn failure_title(failure: &Failure) -> &'static str {
    match failure.stage {
        Stage::Settings => "could not load settings",
        Stage::Plugins => "could not load plugins",
        Stage::Commune => "could not reach the commune",
        Stage::Dms => "could not sync direct messages",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::startup::{Plugins, Progress, TIMEOUT};

    #[test]
    fn the_log_pane_fits_between_the_stage_rule_and_the_footer() {
        for (height, phase) in [
            (448.0, Phase::Loading),
            (474.0, Phase::Slow),
            (500.0, Phase::Failure),
        ] {
            let top = log_top(phase);
            let pane = log_height(height, phase);
            assert!(
                top + pane + 24.0 <= height - 40.0,
                "{phase:?} at {height}: pane ends at {} past the footer at {}",
                top + pane + 24.0,
                height - 40.0
            );
        }
    }

    #[test]
    fn the_failure_stages_sit_below_the_failure_header() {
        assert!(stage_top(Phase::Failure) > 102.0);
        assert!(stage_top(Phase::Failure) > stage_top(Phase::Loading));
    }

    #[test]
    fn the_current_action_names_the_channel_and_count_when_details_are_open() {
        use ovvc_core::{ChannelId, ChannelKind, ChannelView, GuildId, Identity};

        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        let guild_id = GuildId([1; 32]);
        let channel_id = ChannelId([2; 16]);
        let mut state = AppState::new();
        state.channels = vec![ChannelView {
            id: channel_id,
            guild_id,
            name: "general".to_string(),
            created_by: Identity::from_seed([7; 32]).author_id(),
            created_at: 0,
            kind: ChannelKind::Text,
            parent: None,
        }];
        state.selected_channel = Some(channel_id);
        startup.tick(
            Progress {
                channel_count: 3,
                ..Progress::default()
            },
            now,
        );

        assert_eq!(current_action(&startup, &state), "joining #general");
        startup.set_details(true);
        assert_eq!(
            current_action(&startup, &state),
            "joining #general, 3 channels"
        );
    }

    #[test]
    fn a_failure_marks_later_stages_not_started() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.tick(Progress::default(), now + TIMEOUT);
        assert!(startup.failure().is_some());
        let (status, tone) = stage_row(Stage::Dms, &startup);
        assert_eq!(tone, StageTone::Pending);
        assert_eq!(status, "not started");

        let fresh = Startup::new(Plugins { allowed: 0 }, now);
        let (status, _) = stage_row(Stage::Dms, &fresh);
        assert_eq!(status, "waiting");
    }
}
