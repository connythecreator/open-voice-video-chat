//! The borderless load surface: the compact startup gate, its expanded
//! terminal log, the slow variant and the failure variant.
//!
//! The drawing code lives here rather than in `ui` because the loader is a
//! different window shape with a different lifecycle. Every shape and colour
//! comes from the shared palette and the `crate::widgets` primitives.

use std::time::Instant;

use crate::loading;
use crate::metrics as m;
use crate::widgets::{self, StageTone, Tone};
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
    ui.painter().rect_filled(full, 0.0, t.bg);
    ui.painter().rect_stroke(
        full.shrink(0.5),
        0.0,
        Stroke::new(1.0, t.border),
        StrokeKind::Inside,
    );

    let width = full.width();
    let height = full.height();
    let phase = startup.phase(now);

    draw_strip(ui, full, startup, &t);

    let body = Rect::from_min_max(pos2(full.min.x, full.min.y + 26.0), full.max);
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(body)
            .layout(Layout::top_down(Align::Min)),
        |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            ui.add_space(8.0);

            if phase == Phase::Failure {
                draw_failure_header(ui, startup, width, &t, actions);
            } else {
                draw_progress_header(ui, startup, state, phase, &t);
            }

            ui.add_space(4.0);
            ui.scope_builder(
                UiBuilder::new()
                    .max_rect(Rect::from_min_size(
                        pos2(full.min.x + 16.0, full.min.y + stage_top(phase)),
                        vec2(width - 32.0, 80.0),
                    ))
                    .layout(Layout::top_down(Align::Min)),
                |ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                    widgets::rule(ui, &t);
                    ui.add_space(4.0);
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
                ui.scope_builder(
                    UiBuilder::new()
                        .max_rect(Rect::from_min_size(
                            pos2(full.min.x + 16.0, top),
                            vec2(width - 32.0, pane_height),
                        ))
                        .layout(Layout::top_down(Align::Min)),
                    |ui| draw_log(ui, startup, pane_height, &t),
                );
            }

            let footer_rect = Rect::from_min_size(
                pos2(full.min.x, full.min.y + height - 40.0),
                vec2(width, 40.0),
            );
            ui.scope_builder(
                UiBuilder::new()
                    .max_rect(footer_rect)
                    .layout(Layout::top_down(Align::Min)),
                |ui| {
                    ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
                    widgets::rule(ui, &t);
                    ui.add_space(8.0);
                    draw_footer(ui, startup, phase, &t, actions);
                },
            );
        },
    );
}

/// The top of the stage list for the current phase. The failure header is
/// taller than the progress header, so it pushes the stages down.
pub fn stage_top(phase: Phase) -> f32 {
    if phase == Phase::Failure { 138.0 } else { 92.0 }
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
    (height - 40.0 - log_top(phase) - 24.0).max(0.0)
}

fn draw_strip(ui: &mut egui::Ui, full: Rect, startup: &Startup, t: &theme::Palette) {
    let strip = Rect::from_min_size(full.min, vec2(full.width(), 26.0));
    ui.painter().rect_filled(strip, 0.0, t.panel);
    ui.painter().hline(
        strip.x_range(),
        strip.max.y - 0.5,
        Stroke::new(1.0, t.border),
    );
    ui.scope_builder(
        UiBuilder::new()
            .max_rect(strip)
            .layout(Layout::left_to_right(Align::Center)),
        |ui| {
            ui.spacing_mut().item_spacing = vec2(0.0, 0.0);
            ui.add_space(12.0);
            ui.label(
                RichText::new("ovvc")
                    .size(m::TYPE_LABEL)
                    .strong()
                    .color(t.bright),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.add_space(12.0);
                let count = format!("{} / {}", startup.done_count(), Stage::ALL.len());
                ui.label(RichText::new(count).size(m::TYPE_MICRO).color(t.muted));
            });
        },
    );
    let drag = ui.interact(strip, egui::Id::unique("startup-drag"), Sense::drag());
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
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        // The spinner is the real theme-mapped widget, not a drawn stand-in.
        let _spinner = loading::spinner_sized(ui, 5.0);
        ui.add_space(11.0);
        ui.allocate_ui_with_layout(
            vec2(ui.available_width() - 16.0, 52.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.spacing_mut().item_spacing = vec2(0.0, 2.0);
                ui.label(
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
                ui.label(
                    RichText::new(action)
                        .size(m::TYPE_MICRO)
                        .color(action_color),
                );
            },
        );
    });
    ui.add_space(6.0);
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
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        ui.label(
            RichText::new("!")
                .size(m::TYPE_HEADING)
                .strong()
                .color(t.yellow),
        );
        ui.add_space(8.0);
        ui.allocate_ui_with_layout(
            vec2(width - 60.0, 24.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.label(
                    RichText::new(title)
                        .size(m::TYPE_READ)
                        .strong()
                        .color(t.bright),
                );
            },
        );
    });
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        ui.label(
            RichText::new(class)
                .size(m::TYPE_MICRO)
                .strong()
                .color(t.yellow),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.add_space(16.0);
            let (icon, label, help) = if startup.details_open() {
                ("^", "hide details", "Hide the startup log")
            } else {
                ("i", "details", "Show the startup log")
            };
            if widgets::icon_text_button(ui, icon, label, help, t).clicked() {
                actions.push(StartupAction::ToggleDetails);
            }
        });
    });
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.add_space(16.0);
        ui.allocate_ui_with_layout(
            vec2(width - 32.0, 28.0),
            Layout::top_down(Align::Min),
            |ui| {
                ui.add(
                    egui::Label::new(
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
        let (marker, status, tone) = stage_row(stage, startup);
        let response = widgets::stage_row(ui, marker, stage.label(), &status, tone, t);
        let _ = response;
    }
}

fn stage_row(stage: Stage, startup: &Startup) -> (&'static str, String, StageTone) {
    match startup.stage(stage) {
        StageState::Done(status) => ("[x]", status.clone(), StageTone::Done),
        StageState::Active => ("[>]", "syncing".to_string(), StageTone::Active),
        StageState::Pending => {
            // A stage that never ran because an earlier one failed is not
            // "waiting"; the design names it "not started".
            let status = if startup.failure().is_some() {
                "not started"
            } else {
                "waiting"
            };
            ("[ ]", status.to_string(), StageTone::Pending)
        }
        StageState::Failed(reason) => ("[!]", reason.clone(), StageTone::Failed),
    }
}

fn draw_log(ui: &mut egui::Ui, startup: &Startup, height: f32, t: &theme::Palette) {
    widgets::log_pane(ui, "startup-log", height, t, |ui| {
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("log")
                    .size(m::TYPE_SMALL)
                    .strong()
                    .color(t.bright),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let count = format!("{} events", startup.log().len());
                ui.label(RichText::new(count).size(m::TYPE_MICRO).color(t.muted));
            });
        });
        ui.add_space(2.0);
        widgets::rule(ui, t);
        ui.add_space(4.0);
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
    ui.horizontal(|ui| {
        ui.add_space(16.0);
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
                        widgets::bordered_button(ui, "[r] retry", t, Tone::Primary),
                        "Try the failed stage again",
                        t,
                    );
                    if retry.clicked() {
                        actions.push(StartupAction::Retry);
                    }
                    ui.add_space(8.0);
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
                        widgets::bordered_button(ui, "[>] open offline", t, Tone::Normal),
                        "Open without the commune. Direct messages stay unsynced.",
                        t,
                    );
                    if offline.clicked() {
                        actions.push(StartupAction::OpenOffline);
                    }
                    ui.add_space(8.0);
                }
                let quit = widgets::tooltip(
                    widgets::bordered_button(ui, "[x] quit", t, Tone::Quiet),
                    "Quit before the main window opens",
                    t,
                );
                if quit.clicked() {
                    actions.push(StartupAction::Quit);
                }
            }
            Phase::Slow => {
                let (icon, label, help) = if startup.details_open() {
                    ("^", "hide details", "Hide the startup log")
                } else {
                    ("i", "details", "Show the startup log")
                };
                if widgets::icon_text_button(ui, icon, label, help, t).clicked() {
                    actions.push(StartupAction::ToggleDetails);
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(16.0);
                    if widgets::icon_text_button(
                        ui,
                        "x",
                        "cancel",
                        "Stop waiting and choose retry or open offline",
                        t,
                    )
                    .clicked()
                    {
                        actions.push(StartupAction::Cancel);
                    }
                    ui.add_space(12.0);
                    if widgets::icon_text_button(
                        ui,
                        ">",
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
                    ("^", "hide details", "Hide the startup log")
                } else {
                    ("i", "details", "Show the startup log")
                };
                if widgets::icon_text_button(ui, icon, label, help, t).clicked() {
                    actions.push(StartupAction::ToggleDetails);
                }
                if startup.details_open() {
                    ui.add_space(12.0);
                    if widgets::icon_text_button(
                        ui,
                        "c",
                        "copy log",
                        "Copy the startup log to the clipboard",
                        t,
                    )
                    .clicked()
                    {
                        actions.push(StartupAction::CopyLog);
                    }
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.add_space(16.0);
                    if widgets::icon_text_button(
                        ui,
                        "x",
                        "quit",
                        "Quit before the main window opens",
                        t,
                    )
                    .clicked()
                    {
                        actions.push(StartupAction::Quit);
                    }
                });
            }
        }
    });
}

fn current_action(startup: &Startup, state: &AppState) -> String {
    if startup.gate_ready() {
        return "opening the main window".to_string();
    }
    if matches!(startup.stage(Stage::Data), StageState::Active) {
        return "updating your data".to_string();
    }
    match startup.stage(Stage::Commune) {
        StageState::Active => {
            let channel = state
                .selected_channel
                .and_then(|id| state.channels.iter().find(|channel| channel.id == id));
            let base = if let Some(channel) = channel {
                format!("syncing commune #{}", channel.name)
            } else if let Some(guild) = state
                .selected_guild
                .and_then(|id| state.guilds.iter().find(|guild| guild.id == id))
            {
                format!("syncing commune {}", guild.name)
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
        Stage::Data => "could not update your data",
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

        assert_eq!(current_action(&startup, &state), "syncing commune #general");
        startup.set_details(true);
        assert_eq!(
            current_action(&startup, &state),
            "syncing commune #general, 3 channels"
        );
    }

    #[test]
    fn a_failure_marks_later_stages_not_started() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.tick(Progress::default(), now + TIMEOUT);
        assert!(startup.failure().is_some());
        let (marker, status, _) = stage_row(Stage::Dms, &startup);
        assert_eq!(marker, "[ ]");
        assert_eq!(status, "not started");

        let fresh = Startup::new(Plugins { allowed: 0 }, now);
        let (_, status, _) = stage_row(Stage::Dms, &fresh);
        assert_eq!(status, "waiting");
    }
}
