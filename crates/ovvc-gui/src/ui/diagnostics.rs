//! The diagnostics screen.

use super::*;

pub(super) fn draw_diagnostics_page(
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

    components::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(t.chat)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(12, 8)),
        )
        .show(ui, |ui| {
            components::Scroll::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    components::label(ui,
                        RichText::new("diagnostics stay out of the main chat")
                            .size(m::TYPE_MICRO)
                            .color(t.muted),
                    );
                    components::label(ui,
                        RichText::new(
                            "the error list keeps the codes and this screen keeps the log path. raw internal messages are never shown.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                    );
                    components::space(ui, 6.0);
                    section_header(ui, "error classes", t);
                    for (label, colour, text) in [
                        ("! bug", t.red, "a failure that names the log file"),
                        ("! warning", t.yellow, "an operational condition, not a failure banner"),
                        ("! security", t.magenta, "a security event"),
                        ("! policy", t.cyan, "a policy view or refusal"),
                        ("! error", t.bright, "a user-facing failure"),
                    ] {
                        components::row(ui, |ui| {
                            components::label(ui, RichText::new(label).size(m::TYPE_MICRO).strong().color(colour));
                            components::label(ui, RichText::new(text).size(m::TYPE_MICRO).color(t.muted));
                        });
                    }
                    components::space(ui, 6.0);
                    section_header(ui, "current alert", t);
                    let latest = state
                        .error_entries
                        .first()
                        .and_then(|entry| ovvc_frontend::error_code_by_id(entry.code));
                    match latest {
                        Some(code) => {
                            let (kind, colour) = alert_style(Some(code.class), t);
                            components::label(ui,
                                RichText::new(format!("{kind}  {}  {}", code.id, code.title))
                                    .size(m::TYPE_MICRO)
                                    .color(colour),
                            );
                            components::label(ui,
                                RichText::new(code.detail)
                                    .size(m::TYPE_MICRO)
                                    .color(t.text),
                            );
                            components::label(ui,
                                RichText::new(format!("do  {}", code.action))
                                    .size(m::TYPE_MICRO)
                                    .color(t.muted),
                            );
                            if let Some(log) = &state.error_log
                                && visible(DetailItem::Connection, state.detail_level)
                            {
                                components::label(ui,
                                    RichText::new(format!("log {log}"))
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                        }
                        None => match &state.notice {
                            Some(notice) => {
                                components::label(ui,
                                    RichText::new(format!("notice  {notice}"))
                                        .size(m::TYPE_MICRO)
                                        .color(t.accent),
                                );
                            }
                            None => {
                                components::label(ui,
                                    RichText::new("-- no current alert --")
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                        },
                    }
                    components::space(ui, 6.0);
                    section_header(ui, "service", t);
                    components::label(ui,
                        RichText::new(format!(
                            "version   {}",
                            state.daemon_version.as_deref().unwrap_or("unknown")
                        ))
                        .size(m::TYPE_MICRO)
                        .color(t.text),
                    );
                    if visible(DetailItem::Connection, state.detail_level) {
                        if let Some(status) = &state.status {
                            components::label(ui,
                                RichText::new(format!("data      {}", status.data_dir))
                                    .size(m::TYPE_MICRO)
                                    .color(t.muted),
                            );
                        }
                        if let Some(log) = &state.error_log {
                            components::label(ui,
                                RichText::new(format!("log       {log}"))
                                    .size(m::TYPE_MICRO)
                                    .color(t.muted),
                            );
                        } else {
                            components::label(ui,
                                RichText::new("log       (no bug has named a path this session)")
                                    .size(m::TYPE_MICRO)
                                    .color(t.muted),
                            );
                        }
                    }
                    components::space(ui, 6.0);
                    section_header(ui, "network", t);
                    let facts = connection_facts(state);
                    components::label(ui,
                        RichText::new(facts.net_label())
                            .size(m::TYPE_MICRO)
                            .color(if facts.online { t.green } else { t.red }),
                    );
                    if visible(DetailItem::Connection, state.detail_level) {
                        components::label(ui,
                            RichText::new(facts.peer_label())
                                .size(m::TYPE_MICRO)
                                .color(t.muted),
                        );
                    }
                    if visible(DetailItem::Policy, state.detail_level) {
                        components::space(ui, 6.0);
                        section_header(ui, "policy", t);
                        match &state.policy {
                            None => {
                                components::label(ui,
                                    RichText::new("not loaded yet")
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                            Some(view) => {
                                components::label(ui,
                                    RichText::new(format!(
                                        "commune {} / {}",
                                        view.guild.profile.name(),
                                        view.guild.topology.name()
                                    ))
                                    .size(m::TYPE_MICRO)
                                    .color(t.text),
                                );
                                for row in ovvc_frontend::policy_axis_rows(view) {
                                    components::label(ui,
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
                                components::label(ui,
                                    RichText::new("view only")
                                        .size(m::TYPE_MICRO)
                                        .color(t.muted),
                                );
                            }
                        }
                    }
                    components::space(ui, 6.0);
                    section_header(ui, "actions", t);
                    components::wrapped_row(ui, |ui| {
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
                    components::label(ui,
                        RichText::new(
                            "diagnostics is the only place for the log path and policy notes; the main chat stays clean.",
                        )
                        .size(m::TYPE_SMALL)
                        .color(t.muted),
                    );
                    components::space(ui, 4.0);
                    components::label(ui,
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
