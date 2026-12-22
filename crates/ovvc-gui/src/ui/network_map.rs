//! The network map screen.

use super::*;

pub(super) fn draw_network_map_page(
    ui: &mut egui::Ui,
    state: &mut AppState,
    actions: &mut Vec<Action>,
    t: &theme::Palette,
) {
    if ui.ctx().input(|input| input.key_pressed(egui::Key::Escape)) {
        state.screen = ScreenView::Settings;
        return;
    }
    if page_header(ui, "network-map-header", "network map", t) {
        state.screen = ScreenView::Settings;
        return;
    }

    components::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(t.bg)
                .stroke(Stroke::new(1.0, t.border))
                .inner_margin(egui::Margin::symmetric(12, 8)),
        )
        .show(ui, |ui| {
            let (canvas_area, panel_area) = {
                let width = ui.available_width();
                let panel_width = 260.0_f32.min(width * 0.36);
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

            let (canvas, _) =
                components::allocate_exact_size(ui, canvas_area.size(), Sense::hover());
            let painter = components::painter(ui).with_clip_rect(canvas);
            let facts = connection_facts(state);
            let name = state
                .identity
                .map(|author| state.display_name(author))
                .unwrap_or_else(|| "anonymous".to_string());

            let center_size = egui::vec2(160.0, 64.0);
            let center_rect =
                egui::Rect::from_center_size(canvas.center() - egui::vec2(0.0, 10.0), center_size);
            map_node(
                &painter,
                center_rect,
                &format!("you / {name}"),
                "this device",
                MapNodeColors {
                    title: t.accent,
                    subtitle: t.muted,
                    fill: t.panel,
                    border: t.accent,
                },
            );
            // The map is painted, so the device node needs its own accessible
            // label; otherwise a screen reader (and the render test) sees only
            // the canvas and the legend.
            let device_label = format!("you / {name}, this device");
            let device = components::interact(
                ui,
                center_rect,
                components::scope_id(ui).with("network-map-device"),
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
                egui::pos2(
                    canvas.left() + canvas.width() * 0.17,
                    canvas.top() + canvas.height() * 0.16,
                ),
                egui::pos2(
                    canvas.left() + canvas.width() * 0.80,
                    canvas.top() + canvas.height() * 0.16,
                ),
                egui::pos2(
                    canvas.left() + canvas.width() * 0.17,
                    canvas.top() + canvas.height() * 0.72,
                ),
                egui::pos2(
                    canvas.left() + canvas.width() * 0.80,
                    canvas.top() + canvas.height() * 0.72,
                ),
            ];
            for (index, guild) in swarms.iter().enumerate() {
                let rect = egui::Rect::from_center_size(positions[index], egui::vec2(180.0, 64.0));
                let selected = state.selected_guild == Some(guild.id);
                let count = if selected { state.members.len() } else { 0 };
                let subtitle = if selected {
                    format!(
                        "{count} people · {}",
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
                    MapNodeColors {
                        title: if selected { t.accent } else { t.bright },
                        subtitle: t.muted,
                        fill: t.panel,
                        border: if selected { t.accent } else { t.border },
                    },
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
                    MapNodeColors {
                        title: t.cyan,
                        subtitle: t.muted,
                        fill: t.panel,
                        border: t.border,
                    },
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
                    // Keep the devices in a grid below the right edge of the
                    // community. Centring them on the community stacked the
                    // labels on top of each other at every window width.
                    let base_x = (swarm_rect.right() + 16.0)
                        .min(canvas.right() - 220.0)
                        .max(canvas.left() + 16.0);
                    let base_y = swarm_rect.bottom() + 12.0;
                    let rect = egui::Rect::from_min_size(
                        egui::pos2(
                            base_x + (index % 2) as f32 * 104.0,
                            base_y + (index / 2) as f32 * 48.0,
                        ),
                        egui::vec2(96.0, 40.0),
                    );
                    map_node(
                        &painter,
                        rect,
                        &member.display_name,
                        "device",
                        MapNodeColors {
                            title: t.bright,
                            subtitle: t.muted,
                            fill: t.panel,
                            border: t.border,
                        },
                    );
                    painter.line_segment(
                        [swarm_rect.center(), rect.center()],
                        Stroke::new(1.0, t.border),
                    );
                }
            }

            let legend = [
                ("ring: community", t.muted),
                ("dot: device", t.muted),
                ("solid: direct", t.green),
                ("dashed: relayed", t.yellow),
                ("you: this device", t.accent),
            ];
            let mut y = canvas.bottom() - 40.0 - legend.len() as f32 * 14.0;
            for (text, color) in legend {
                painter.text(
                    egui::pos2(canvas.left() + 4.0, y),
                    Align2::LEFT_TOP,
                    text,
                    FontId::monospace(m::TYPE_MICRO),
                    color,
                );
                y += 14.0;
            }

            let mut panel_ui = components::new_child(
                ui,
                egui::UiBuilder::new()
                    .max_rect(panel_area)
                    .layout(egui::Layout::top_down(Align::Min)),
            );
            components::set_width(&mut panel_ui, panel_area.width());
            components::label(
                &mut panel_ui,
                RichText::new("connection")
                    .size(m::TYPE_LABEL)
                    .strong()
                    .color(t.bright),
            );
            components::label(
                &mut panel_ui,
                RichText::new(facts.net_label())
                    .size(m::TYPE_SMALL)
                    .color(if facts.online { t.green } else { t.red }),
            );
            components::label(
                &mut panel_ui,
                RichText::new(facts.device_label())
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
            if icon_text_button(ui, Icon::Retry, "refresh", "Refresh this screen", t).clicked() {
                actions.push(Action::Refresh);
            }
            components::space(&mut panel_ui, 6.0);
            let swarms_heading = format!("communities {}", swarm_nodes.len());
            section_header(&mut panel_ui, &swarms_heading, t);
            for (title, subtitle, _) in &swarm_nodes {
                components::label(
                    &mut panel_ui,
                    RichText::new(title).size(m::TYPE_SMALL).color(t.text),
                );
                components::label(
                    &mut panel_ui,
                    RichText::new(subtitle).size(m::TYPE_MICRO).color(t.muted),
                );
            }
            components::space(&mut panel_ui, 6.0);
            for text in [
                "solid: direct link",
                "dashed: relayed link",
                "ring: community",
                "dot: device",
            ] {
                components::label(
                    &mut panel_ui,
                    RichText::new(text).size(m::TYPE_SMALL).color(t.muted),
                );
            }
            components::space(&mut panel_ui, 6.0);
            components::label(
                &mut panel_ui,
                RichText::new("connections update as devices join and leave.")
                    .size(m::TYPE_SMALL)
                    .color(t.muted),
            );
        });
}
