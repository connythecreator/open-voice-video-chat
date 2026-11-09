//! Discord-flavoured rendering for the TUI.
//!
//! The palette mirrors Discord's dark theme closely enough to feel familiar:
//! a dark rail, a slightly lighter channel sidebar, and a warm chat surface.

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Paragraph, Wrap};

use crate::app::{App, Focus, Screen, Step};

pub const BG_RAIL: Color = Color::Rgb(0x1E, 0x1F, 0x22);
pub const BG_SIDEBAR: Color = Color::Rgb(0x2B, 0x2D, 0x31);
pub const BG_CHAT: Color = Color::Rgb(0x31, 0x33, 0x38);
pub const BG_INPUT: Color = Color::Rgb(0x38, 0x3A, 0x40);
pub const BG_SELECTED: Color = Color::Rgb(0x40, 0x42, 0x49);
pub const TEXT: Color = Color::Rgb(0xF2, 0xF3, 0xF5);
pub const MUTED: Color = Color::Rgb(0x94, 0x9B, 0xA4);
pub const FAINT: Color = Color::Rgb(0x6D, 0x6F, 0x78);
pub const ACCENT: Color = Color::Rgb(0x58, 0x65, 0xF2);
pub const ONLINE: Color = Color::Rgb(0x23, 0xA5, 0x5A);
pub const DANGER: Color = Color::Rgb(0xED, 0x42, 0x45);

const NAME_COLORS: [Color; 8] = [
    Color::Rgb(0xF2, 0x8B, 0x82),
    Color::Rgb(0xF4, 0xC2, 0x5F),
    Color::Rgb(0x8F, 0xD1, 0x8B),
    Color::Rgb(0x6F, 0xD0, 0xC8),
    Color::Rgb(0x7A, 0xB8, 0xF5),
    Color::Rgb(0xB5, 0x9B, 0xF2),
    Color::Rgb(0xF0, 0x9B, 0xD0),
    Color::Rgb(0xE8, 0xA8, 0x6F),
];

const CLOCK: &[time::format_description::FormatItem<'static>] =
    time::macros::format_description!("[hour]:[minute]");

fn surface(color: Color) -> Style {
    Style::new().bg(color)
}

fn muted() -> Style {
    Style::new().fg(MUTED)
}

/// Draw a frame.
///
/// `app` is mutable because the draw pass is the only place that knows how the
/// transcript wrapped at the current width, so it is where a pending
/// jump-to-message request is turned into a scroll offset.
pub fn draw(frame: &mut Frame, app: &mut App) {
    match app.screen {
        Screen::Onboarding => draw_onboarding(frame, app),
        Screen::Chat => draw_chat(frame, app),
    }

    if let Some(overlay) = &app.overlay {
        draw_overlay(frame, overlay);
    }
}

// --- chat ---------------------------------------------------------------

fn draw_chat(frame: &mut Frame, app: &mut App) {
    let show_members = app.show_members;
    let mut constraints = vec![
        Constraint::Length(6),
        Constraint::Length(22),
        Constraint::Min(24),
    ];
    if show_members {
        constraints.push(Constraint::Length(24));
    }
    let columns = Layout::horizontal(constraints).split(frame.area());

    draw_guild_rail(frame, app, columns[0]);
    draw_channel_sidebar(frame, app, columns[1]);

    let [header, messages, status, composer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(3),
        Constraint::Length(1),
        Constraint::Length(3),
    ])
    .areas(columns[2]);

    draw_header(frame, app, header);
    draw_messages(frame, app, messages);
    draw_status(frame, app, status);
    draw_composer(frame, app, composer);

    if show_members {
        draw_members(frame, app, columns[3]);
    }
}

fn draw_guild_rail(frame: &mut Frame, app: &App, area: Rect) {
    let mut lines = vec![Line::raw("")];
    for (index, guild) in app.guilds.iter().enumerate() {
        let initial = guild
            .name
            .chars()
            .next()
            .map(|c| c.to_uppercase().to_string())
            .unwrap_or_else(|| "#".to_string());
        let style = if index == app.guild_index {
            Style::new().fg(Color::White).bg(ACCENT)
        } else {
            Style::new().fg(TEXT).bg(BG_SELECTED)
        };
        lines.push(Line::from(Span::styled(format!(" {initial} "), style)));
        lines.push(Line::raw(""));
    }

    if app.guilds.is_empty() {
        lines.push(Line::from(Span::styled(" + ", Style::new().fg(MUTED))));
    }

    frame.render_widget(
        Paragraph::new(lines)
            .alignment(Alignment::Center)
            .style(surface(BG_RAIL)),
        area,
    );
}

fn draw_channel_sidebar(frame: &mut Frame, app: &App, area: Rect) {
    let width = area.width.saturating_sub(1) as usize;
    let mut lines = Vec::new();

    let guild_name = app
        .current_guild()
        .map(|guild| guild.name.clone())
        .unwrap_or_else(|| "no guild".to_string());
    lines.push(Line::from(Span::styled(
        format!(" {guild_name}"),
        Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled("  TEXT CHANNELS", muted())));
    lines.push(Line::raw(""));

    if app.channels.is_empty() {
        lines.push(Line::from(Span::styled(
            "  none yet — /new <name>",
            muted(),
        )));
    }

    for (index, channel) in app.channels.iter().enumerate() {
        let label = format!(" # {}", channel.name);
        let padded = format!("{label:<width$}");
        let style = if index == app.channel_index {
            Style::new().fg(TEXT).bg(BG_SELECTED)
        } else {
            Style::new().fg(MUTED)
        };
        lines.push(Line::from(Span::styled(padded, style)));
    }

    lines.push(Line::raw(""));
    let online = app.online_guild.is_some();
    let (dot, label, color) = if online {
        ("●", "online · p2p", ONLINE)
    } else {
        ("○", "offline · F5", FAINT)
    };
    lines.push(Line::from(vec![
        Span::styled(format!("  {dot} "), Style::new().fg(color)),
        Span::styled(label, Style::new().fg(color)),
    ]));

    frame.render_widget(
        Paragraph::new(lines)
            .style(surface(BG_SIDEBAR))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn draw_header(frame: &mut Frame, app: &App, area: Rect) {
    let [left, right] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(22)]).areas(area);

    let title = app
        .current_channel()
        .map(|channel| format!(" # {} ", channel.name))
        .unwrap_or_else(|| " # welcome ".to_string());
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            title,
            Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
        )))
        .style(surface(BG_CHAT)),
        left,
    );

    let hint = if app.online_guild.is_some() {
        " p2p · encrypted  "
    } else {
        " local only  "
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(hint, muted())))
            .alignment(Alignment::Right)
            .style(surface(BG_CHAT)),
        right,
    );
}

fn draw_messages(frame: &mut Frame, app: &mut App, area: Rect) {
    frame.render_widget(Block::default().style(surface(BG_CHAT)), area);
    let inner = Rect {
        x: area.x + 1,
        y: area.y,
        width: area.width.saturating_sub(2),
        height: area.height,
    };

    let rendered = message_lines(app, inner.width as usize);
    let height = inner.height as usize;
    let total = rendered.lines.len();

    // A pending jump is resolved here, where the wrapped layout is known.
    if let Some(target) = app.jump_to.take() {
        match rendered
            .anchors
            .iter()
            .find(|(id, _)| *id == target)
            .map(|(_, line)| *line)
        {
            Some(anchor) => {
                // Put the message at the top of the window (or as close as the
                // end of the transcript allows).
                app.scroll_back = total.saturating_sub(anchor.saturating_add(height));
            }
            None => {
                app.status = "that message is no longer loaded; try /history".to_string();
            }
        }
    }

    let end = total.saturating_sub(app.scroll_back.min(total));
    let start = end.saturating_sub(height);

    let mut visible: Vec<Line> = rendered
        .lines
        .into_iter()
        .skip(start)
        .take(height)
        .collect();
    if visible.len() < height && start == 0 {
        let mut padded = vec![Line::raw(""); height - visible.len()];
        padded.append(&mut visible);
        visible = padded;
    }

    frame.render_widget(Paragraph::new(visible).style(surface(BG_CHAT)), inner);
}

struct Rendered {
    lines: Vec<Line<'static>>,
    /// First rendered line of each message, in transcript order. Used to turn
    /// a jump request into a scroll position.
    anchors: Vec<(ovvc_client::EventId, usize)>,
}

fn message_lines(app: &App, width: usize) -> Rendered {
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut anchors: Vec<(ovvc_client::EventId, usize)> = Vec::new();
    let me = app.client.author_id();

    // Edits and deletes are separate events; fold them so the transcript shows
    // the same final state on every peer.
    let entries = ovvc_client::timeline(&app.messages).unwrap_or_default();
    for entry in entries {
        match entry {
            ovvc_client::TimelineEntry::Message {
                event,
                body,
                edited,
                reply_to,
                mentions,
                reactions,
            } => {
                let entry_start = lines.len();
                if let Ok(id) = event.id() {
                    anchors.push((id, entry_start));
                }
                if let Some(reply) = reply_to {
                    let target_name = display_name(app, reply.event.body.author);
                    let snippet = match &reply.body {
                        Some(target_body) => {
                            let available =
                                width.saturating_sub(8 + target_name.chars().count()).max(8);
                            wrap(target_body, available)
                                .into_iter()
                                .next()
                                .unwrap_or_default()
                        }
                        None => "<message deleted>".to_string(),
                    };
                    lines.push(Line::from(Span::styled(
                        format!("    ↳ {target_name}: {snippet}"),
                        muted(),
                    )));
                }
                let name = display_name(app, event.body.author);
                let color = author_color(event.body.author);
                let stamp = clock(event.body.timestamp);
                let suffix = if edited { " (edited)" } else { "" };
                let mentioned_me = mentions.contains(&me);
                let prefix_width = 2 + 6 + 1 + name.chars().count() + 2;
                let available = width.saturating_sub(prefix_width).max(8);
                for (index, chunk) in wrap(&body, available).into_iter().enumerate() {
                    if index == 0 {
                        let mut spans = vec![
                            Span::styled(format!("  {stamp} "), muted()),
                            Span::styled(format!("{name}  "), Style::new().fg(color)),
                            Span::styled(chunk, Style::new().fg(TEXT)),
                            Span::styled(suffix, muted()),
                        ];
                        if mentioned_me {
                            spans.push(Span::styled(
                                " @you",
                                Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
                            ));
                        }
                        lines.push(Line::from(spans));
                    } else {
                        lines.push(Line::from(vec![
                            Span::raw(" ".repeat(prefix_width)),
                            Span::styled(chunk, Style::new().fg(TEXT)),
                        ]));
                    }
                }
                if !reactions.is_empty() {
                    let summary: Vec<String> = reactions
                        .iter()
                        .map(|reaction| format!("{} {}", reaction.emoji, reaction.authors.len()))
                        .collect();
                    lines.push(Line::from(Span::styled(
                        format!("    {}", summary.join("  ")),
                        muted(),
                    )));
                }
                lines.push(Line::raw(""));
            }
            ovvc_client::TimelineEntry::Deleted { event } => {
                if let Ok(id) = event.id() {
                    anchors.push((id, lines.len()));
                }
                let name = display_name(app, event.body.author);
                let stamp = clock(event.body.timestamp);
                lines.push(Line::from(vec![
                    Span::styled(format!("  {stamp} "), muted()),
                    Span::styled(
                        format!("{name}  "),
                        Style::new().fg(author_color(event.body.author)),
                    ),
                    Span::styled("<message deleted>", muted()),
                ]));
                lines.push(Line::raw(""));
            }
            ovvc_client::TimelineEntry::Other(event) => match &event.body.kind {
                ovvc_client::EventKind::GuildCreated { name } => {
                    lines.push(system_line(format!("guild “{name}” was created")));
                }
                ovvc_client::EventKind::ChannelCreated { name } => {
                    lines.push(system_line(format!("channel #{name} was created")));
                }
                ovvc_client::EventKind::MemberJoined { display_name } => {
                    lines.push(system_line(format!("{display_name} joined")));
                }
                ovvc_client::EventKind::MemberRenamed { display_name } => {
                    lines.push(system_line(format!("{display_name} changed their name")));
                }
                ovvc_client::EventKind::MemberLeft => {
                    lines.push(system_line(format!("{} left", event.body.author.short())));
                }
                // Message and modification kinds are handled above.
                _ => {}
            },
        }
    }

    if lines.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            "  no messages yet — say hello",
            muted(),
        )));
    }

    Rendered { lines, anchors }
}

fn system_line(text: String) -> Line<'static> {
    Line::from(Span::styled(
        format!("  {text}"),
        Style::new().fg(FAINT).add_modifier(Modifier::ITALIC),
    ))
}

fn draw_status(frame: &mut Frame, app: &App, area: Rect) {
    let text = if app.status.is_empty() {
        "Enter send · /help · F5 net".to_string()
    } else {
        app.status.clone()
    };
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(format!("  {text}"), muted())))
            .style(surface(BG_CHAT)),
        area,
    );
}

fn draw_composer(frame: &mut Frame, app: &App, area: Rect) {
    let focused = app.focus == Focus::Composer;
    let border = if focused { ACCENT } else { BG_SELECTED };

    let block = Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .style(surface(BG_INPUT));

    let inner = block.inner(area);
    frame.render_widget(block, area);

    if app.current_channel().is_none() {
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " join or create a guild to start chatting",
                muted(),
            )))
            .style(surface(BG_INPUT)),
            inner,
        );
        return;
    }

    let line = if app.input.is_empty() {
        let mut spans = vec![Span::styled(" ▏", Style::new().fg(ACCENT))];
        spans.push(Span::styled("message #", Style::new().fg(FAINT)));
        if let Some(channel) = app.current_channel() {
            spans.push(Span::styled(channel.name.clone(), Style::new().fg(FAINT)));
        }
        Line::from(spans)
    } else {
        app.input.line()
    };

    frame.render_widget(Paragraph::new(line).style(surface(BG_INPUT)), inner);
}

fn draw_members(frame: &mut Frame, app: &App, area: Rect) {
    let mut lines = vec![
        Line::from(Span::styled(
            " MEMBERS",
            Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
        )),
        Line::raw(""),
    ];

    let local = app.client.author_id();
    let mut online: Vec<_> = app
        .members
        .iter()
        .filter(|member| member.author == local || app.is_author_online(member.author))
        .collect();
    let mut offline: Vec<_> = app
        .members
        .iter()
        .filter(|member| member.author != local && !app.is_author_online(member.author))
        .collect();
    online.sort_by(|a, b| a.display_name.cmp(&b.display_name));
    offline.sort_by(|a, b| a.display_name.cmp(&b.display_name));

    let count = online.len();
    lines.push(Line::from(Span::styled(
        format!(" ONLINE — {}", count),
        Style::new().fg(FAINT),
    )));
    for member in &online {
        let name = member_name(app, member);
        lines.push(Line::from(vec![
            Span::styled("  ● ", Style::new().fg(ONLINE)),
            Span::styled(name, Style::new().fg(TEXT)),
        ]));
    }

    if !offline.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(" OFFLINE", Style::new().fg(FAINT))));
        for member in &offline {
            lines.push(Line::from(vec![
                Span::styled("  ○ ", Style::new().fg(FAINT)),
                Span::styled(member_name(app, member), muted()),
            ]));
        }
    }

    frame.render_widget(
        Paragraph::new(lines)
            .style(surface(BG_SIDEBAR))
            .wrap(Wrap { trim: false }),
        area,
    );
}

fn member_name(app: &App, member: &ovvc_client::MemberInfo) -> String {
    let mut name = if member.author == app.client.author_id() && !app.profile.is_empty() {
        app.profile.clone()
    } else {
        member.display_name.clone()
    };
    if member.author == app.client.author_id() {
        name.push_str(" (you)");
    }
    name
}

fn display_name(app: &App, author: ovvc_client::AuthorId) -> String {
    if author == app.client.author_id() && !app.profile.is_empty() {
        return app.profile.clone();
    }
    app.members
        .iter()
        .find(|member| member.author == author)
        .map(|member| member.display_name.clone())
        .unwrap_or_else(|| author.short())
}

fn author_color(author: ovvc_client::AuthorId) -> Color {
    NAME_COLORS[author.0[0] as usize % NAME_COLORS.len()]
}

fn clock(timestamp: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp(timestamp as i64)
        .ok()
        .and_then(|time| time.format(CLOCK).ok())
        .unwrap_or_else(|| "--:--".to_string())
}

// --- onboarding ---------------------------------------------------------

fn draw_onboarding(frame: &mut Frame, app: &App) {
    let area = frame.area();
    frame.render_widget(Block::default().style(surface(BG_CHAT)), area);

    let mut lines: Vec<Line<'static>> = vec![
        Line::raw(""),
        Line::from(Span::styled(
            "  ovvc",
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            "  open voice & video chat — peer to peer, no servers",
            muted(),
        )),
        Line::raw(""),
    ];

    match app.onboarding.step {
        Step::Name => {
            lines.push(Line::from(Span::styled(
                "  What should people call you?",
                Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::raw(""));
            lines.push(prompt_line(&app.onboarding.name, ""));
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "  Enter to continue · saved locally, change it any time",
                muted(),
            )));
        }
        Step::Choice => {
            lines.push(Line::from(Span::styled(
                format!("  Hi {}. How do you want to start?", app.profile),
                Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::raw(""));

            let options = [
                ("Create a guild", "start fresh, invite friends"),
                ("Join a guild", "paste an invite code"),
                ("Skip for now", "set up later with /new"),
            ];
            for (index, (title, subtitle)) in options.iter().enumerate() {
                let selected = index == app.onboarding.choice;
                let cursor = if selected { "❯" } else { " " };
                let style = if selected {
                    Style::new().fg(Color::White).bg(ACCENT)
                } else {
                    Style::new().fg(TEXT)
                };
                let sub_style = if selected {
                    Style::new().fg(Color::White)
                } else {
                    muted()
                };
                lines.push(Line::from(vec![
                    Span::styled(format!("  {cursor} {}  ", index + 1), style),
                    Span::styled(format!("{title:<16}"), style),
                    Span::styled((*subtitle).to_string(), sub_style),
                ]));
                lines.push(Line::raw(""));
            }
            lines.push(Line::from(Span::styled(
                "  ↑/↓ then Enter · or press 1, 2, 3",
                muted(),
            )));
        }
        Step::CreateGuild => {
            lines.push(Line::from(Span::styled(
                "  Name your guild",
                Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::raw(""));
            lines.push(prompt_line(&app.onboarding.text, "e.g. late night devs"));
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "  Enter to create · Esc to go back",
                muted(),
            )));
        }
        Step::JoinGuild => {
            lines.push(Line::from(Span::styled(
                "  Paste an invite code",
                Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::raw(""));
            lines.push(prompt_line(
                &app.onboarding.text,
                "the long code from a friend",
            ));
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "  Enter to verify and join · Esc to go back",
                muted(),
            )));
        }
        Step::Joining => {
            lines.push(Line::from(Span::styled(
                "  Verifying the invite…",
                Style::new().fg(TEXT).add_modifier(Modifier::BOLD),
            )));
            lines.push(Line::raw(""));
            lines.push(Line::from(Span::styled(
                "  connecting to the guild host and syncing history.",
                muted(),
            )));
            lines.push(Line::from(Span::styled(
                "  this can take a few seconds on the first join.",
                muted(),
            )));
        }
    }

    if let Some(error) = &app.onboarding.error {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            format!("  {error}"),
            Style::new().fg(DANGER),
        )));
    }

    let height = (lines.len() as u16 + 2)
        .min(area.height.saturating_sub(2))
        .max(6);
    let width = area.width.saturating_sub(4).min(64);
    let box_area = centered(area, width, height);

    let block = Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Span::styled(
            " welcome ",
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        ))
        .style(surface(BG_SIDEBAR));
    let inner = block.inner(box_area);
    frame.render_widget(block, box_area);

    frame.render_widget(
        Paragraph::new(lines)
            .style(surface(BG_SIDEBAR))
            .wrap(Wrap { trim: false }),
        inner,
    );
}

fn prompt_line(input: &crate::input::Input, placeholder: &str) -> Line<'static> {
    let mut spans = vec![Span::styled("  > ", Style::new().fg(ACCENT))];
    if input.is_empty() {
        spans.push(Span::styled("▏", Style::new().fg(ACCENT)));
        if !placeholder.is_empty() {
            spans.push(Span::styled(
                format!(" {placeholder}"),
                Style::new().fg(FAINT),
            ));
        }
    } else {
        spans.extend(input.line().spans);
    }
    Line::from(spans)
}

// --- overlay ------------------------------------------------------------

fn draw_overlay(frame: &mut Frame, overlay: &crate::app::Overlay) {
    let area = frame.area();
    let width = area.width.saturating_sub(6).min(76);
    let height = (overlay.body.len() as u16 + 4)
        .min(area.height.saturating_sub(2))
        .max(5);
    let rect = centered(area, width, height);

    frame.render_widget(Clear, rect);
    let block = Block::default()
        .borders(ratatui::widgets::Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(ACCENT))
        .title(Span::styled(
            format!(" {} ", overlay.title),
            Style::new().fg(ACCENT).add_modifier(Modifier::BOLD),
        ))
        .style(surface(BG_SIDEBAR));
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let lines: Vec<Line> = overlay
        .body
        .iter()
        .map(|line| Line::from(Span::styled(format!(" {line}"), Style::new().fg(TEXT))))
        .collect();

    frame.render_widget(
        Paragraph::new(lines)
            .style(surface(BG_SIDEBAR))
            .wrap(Wrap { trim: false }),
        inner,
    );
}

// --- helpers ------------------------------------------------------------

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);
    Rect {
        x: area.x + (area.width.saturating_sub(width)) / 2,
        y: area.y + (area.height.saturating_sub(height)) / 2,
        width,
        height,
    }
}

/// Wrap `text` to `width` columns, splitting words that are too long.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut line = String::new();

    for word in text.split_whitespace() {
        let mut rest = word;
        loop {
            let line_len = line.chars().count();
            let rest_len = rest.chars().count();
            let separator = usize::from(!line.is_empty());

            if line_len + separator + rest_len <= width {
                if separator == 1 {
                    line.push(' ');
                }
                line.push_str(rest);
                break;
            }

            if line.is_empty() {
                let split = char_offset(rest, width);
                lines.push(rest[..split].to_string());
                rest = &rest[split..];
                if rest.is_empty() {
                    break;
                }
            } else {
                lines.push(std::mem::take(&mut line));
            }
        }
    }

    if !line.is_empty() || lines.is_empty() {
        lines.push(line);
    }

    lines
}

fn char_offset(text: &str, count: usize) -> usize {
    text.char_indices()
        .nth(count)
        .map(|(offset, _)| offset)
        .unwrap_or(text.len())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;

    use super::{centered, draw, message_lines, wrap};
    use crate::app::{App, AppOptions};

    fn render(app: &mut App) -> String {
        let backend = TestBackend::new(90, 28);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| draw(frame, app))
            .expect("drawing the test frame");
        let cells: Vec<&str> = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        cells
            .chunks(90)
            .map(|row| row.concat())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_the_onboarding_prompt() {
        let dir = tempfile::tempdir().expect("temp dir");
        let client = Arc::new(ovvc_client::Client::open_local(dir.path()).expect("client"));
        let mut app =
            App::new(client, dir.path().to_path_buf(), AppOptions::default()).expect("app");

        let screen = render(&mut app);
        assert!(screen.contains("ovvc"), "title missing from {screen:?}");
        assert!(
            screen.contains("What should people call you?"),
            "prompt missing from {screen:?}"
        );
    }

    #[test]
    fn renders_the_chat_layout() {
        let dir = tempfile::tempdir().expect("temp dir");
        let client = Arc::new(ovvc_client::Client::open_local(dir.path()).expect("client"));
        client.create_guild("Lan Party").expect("guild");
        std::fs::write(dir.path().join(crate::profile::FILE_NAME), "ada").expect("profile");

        let mut app =
            App::new(client, dir.path().to_path_buf(), AppOptions::default()).expect("app");
        let screen = render(&mut app);

        assert!(
            screen.contains("Lan Party"),
            "guild missing from {screen:?}"
        );
        assert!(
            screen.contains("# general"),
            "channel missing from {screen:?}"
        );
        assert!(
            screen.contains("MEMBERS"),
            "members panel missing from {screen:?}"
        );
    }

    #[test]
    #[ignore = "prints a rendered frame for manual inspection"]
    fn print_frames() {
        let dir = tempfile::tempdir().expect("temp dir");
        let client = Arc::new(ovvc_client::Client::open_local(dir.path()).expect("client"));
        let mut app = App::new(
            client.clone(),
            dir.path().to_path_buf(),
            AppOptions::default(),
        )
        .expect("app");
        println!("--- onboarding ---\n{}", render(&mut app));

        client.create_guild("Lan Party").expect("guild");
        std::fs::write(dir.path().join(crate::profile::FILE_NAME), "ada").expect("profile");
        let mut app =
            App::new(client, dir.path().to_path_buf(), AppOptions::default()).expect("app");
        println!("--- chat ---\n{}", render(&mut app));

        app.screen = crate::app::Screen::Onboarding;
        app.onboarding.name = crate::input::Input::default();
        app.profile = "ada".to_string();
        app.onboarding.step = crate::app::Step::Choice;
        println!("--- choice step ---\n{}", render(&mut app));
    }

    #[test]
    fn existing_profile_without_guilds_opens_the_choice_screen() {
        let dir = tempfile::tempdir().expect("temp dir");
        let client = Arc::new(ovvc_client::Client::open_local(dir.path()).expect("client"));
        std::fs::write(dir.path().join(crate::profile::FILE_NAME), "ada").expect("profile");

        let mut app =
            App::new(client, dir.path().to_path_buf(), AppOptions::default()).expect("app");
        assert_eq!(app.screen, crate::app::Screen::Onboarding);
        assert_eq!(app.onboarding.step, crate::app::Step::Choice);

        let screen = render(&mut app);
        assert!(
            screen.contains("Hi ada"),
            "greeting missing from {screen:?}"
        );
    }

    #[test]
    fn renders_reply_context_and_marks_mentions() {
        let dir = tempfile::tempdir().expect("temp dir");
        let client = Arc::new(ovvc_client::Client::open_local(dir.path()).expect("client"));
        let guild = client.create_guild("threads").expect("guild");
        let channel = client.default_channel(guild.id).expect("channel");
        let original = client
            .post_message(guild.id, channel.id, "the question")
            .expect("message");
        let me = client.author_id();
        let reply = client
            .post_message_full(
                guild.id,
                channel.id,
                "the answer",
                Some(original.id().unwrap()),
                &[me],
            )
            .expect("reply");
        std::fs::write(dir.path().join(crate::profile::FILE_NAME), "ada").expect("profile");

        let mut app =
            App::new(client, dir.path().to_path_buf(), AppOptions::default()).expect("app");
        let screen = render(&mut app);
        assert!(
            screen.contains("↳"),
            "reply context missing from {screen:?}"
        );
        assert!(
            screen.contains("the question"),
            "reply target missing from {screen:?}"
        );
        assert!(
            screen.contains("@you"),
            "mention marker missing from {screen:?}"
        );

        // The jump anchor points at the reply-context line, so a jump shows
        // what is being answered, not just the answer.
        let rendered = message_lines(&app, 80);
        let (_, anchor) = rendered
            .anchors
            .iter()
            .find(|(id, _)| *id == reply.id().unwrap())
            .expect("the reply has an anchor");
        let anchor_text: String = rendered.lines[*anchor]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(
            anchor_text.contains("the question"),
            "anchor text was {anchor_text:?}"
        );
    }

    #[test]
    fn wraps_words_and_splits_long_tokens() {
        assert_eq!(wrap("hello world", 20), vec!["hello world"]);
        assert_eq!(wrap("hello world", 5), vec!["hello", "world"]);
        assert_eq!(wrap("abcdefgh", 3), vec!["abc", "def", "gh"]);
        assert_eq!(wrap("", 10), vec![""]);
    }

    #[test]
    fn centres_within_bounds() {
        let area = Rect::new(0, 0, 80, 24);
        let rect = centered(area, 20, 10);
        assert_eq!(rect.x, 30);
        assert_eq!(rect.y, 7);
        let clamped = centered(Rect::new(0, 0, 10, 5), 20, 10);
        assert_eq!(clamped.width, 10);
        assert_eq!(clamped.height, 5);
    }
}
