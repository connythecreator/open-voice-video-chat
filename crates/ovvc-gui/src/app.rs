//! The eframe application shell: message pump, request orchestration, and the
//! mapping from UI intents to daemon operations.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ovvc_control::SessionId;
use ovvc_core::{ChannelId, EventId, GuildId};
use ovvc_ipc::{NetworkOptionsDto, Op};

use crate::bridge::Bridge;
use crate::state::{Action, AppState, RequestTag};
use crate::theme;
use crate::ui;

/// How often the composer may refresh its typing marker. The control frame
/// carries its own six-second deadline, so two seconds is comfortably inside
/// it without flooding the session.
const TYPING_REFRESH: Duration = Duration::from_secs(2);

pub struct App {
    pub state: AppState,
    bridge: Bridge,
    requested_identity: bool,
    requested_guilds: bool,
    requested_status: bool,
    loaded_guild: Option<GuildId>,
    requested_history: Option<(GuildId, ChannelId)>,
    requested_control: Option<(GuildId, SessionId)>,
    marked_read: HashMap<ChannelId, EventId>,
    last_typing: Option<Instant>,
    typing_sent: bool,
    was_connected: bool,
    screenshot: Option<Screenshot>,
}

/// A one-shot request for a real framebuffer capture.
///
/// A compositor does not let an unprivileged process read another client's
/// pixels, so the window asks egui for a screenshot of its own surface. This
/// exercises the same wgpu path as the visible window and works on Wayland.
struct Screenshot {
    path: PathBuf,
    requested: bool,
    started: Instant,
}

impl App {
    pub fn new(context: &eframe::CreationContext<'_>, socket: PathBuf) -> Self {
        theme::install(&context.egui_ctx);
        Self {
            state: AppState::new(),
            bridge: Bridge::start(socket, context.egui_ctx.clone()),
            requested_identity: false,
            requested_guilds: false,
            requested_status: false,
            loaded_guild: None,
            requested_history: None,
            requested_control: None,
            marked_read: HashMap::new(),
            last_typing: None,
            typing_sent: false,
            was_connected: false,
            screenshot: None,
        }
    }

    /// Save one frame of the real window to `path`, then close the app.
    pub fn screenshot_to(&mut self, path: PathBuf) {
        self.screenshot = Some(Screenshot {
            path,
            requested: false,
            started: Instant::now(),
        });
    }

    fn frame(&mut self, root: &mut egui::Ui) {
        for message in self.bridge.poll() {
            self.state.apply_message(message);
        }
        if self.state.connected && !self.was_connected {
            // A fresh daemon connection may have new guilds or a new identity.
            self.reset_requests();
            self.state.control = None;
            self.state.session_id = None;
            self.state.connection = None;
        }
        self.was_connected = self.state.connected;

        self.sync_requests();

        let mut actions = Vec::new();
        ui::draw(root, &mut self.state, &mut actions);
        for action in actions {
            self.handle_action(action);
        }
        self.sync_typing();
    }

    fn capture_screenshot(&mut self, ui: &mut egui::Ui) {
        let Some(pending) = self.screenshot.as_mut() else {
            return;
        };
        if pending.requested {
            // The screenshot callback closes the window once the pixels are
            // in hand. This is only a safety net for a compositor that never
            // delivers them, so the process cannot hang forever.
            if pending.started.elapsed() > Duration::from_secs(20) {
                eprintln!("ovvc-gui: screenshot timed out");
                self.screenshot = None;
                ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            }
            ui.ctx().request_repaint_after(Duration::from_millis(200));
            return;
        }

        // Give the daemon a moment to fill the guild list and transcript, but
        // never hold the screenshot hostage to an offline daemon.
        let ready = self.state.connected
            && !self.state.guilds.is_empty()
            && (!self.state.messages.is_empty()
                || pending.started.elapsed() > Duration::from_secs(2));
        if !ready && pending.started.elapsed() < Duration::from_secs(8) {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            return;
        }

        pending.requested = true;
        let path = pending.path.clone();
        let ctx = ui.ctx().clone();
        let repaint = ctx.clone();
        ctx.clone().request_screenshot(move |image| {
            match save_png(&image, &path) {
                Ok(()) => eprintln!("ovvc-gui: screenshot written to {}", path.display()),
                Err(error) => eprintln!("ovvc-gui: could not write {}: {error}", path.display()),
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        });
        repaint.request_repaint();
    }

    fn reset_requests(&mut self) {
        self.requested_identity = false;
        self.requested_guilds = false;
        self.requested_status = false;
        self.loaded_guild = None;
        self.requested_history = None;
        self.requested_control = None;
    }

    fn sync_requests(&mut self) {
        if !self.state.connected {
            return;
        }
        if !self.requested_identity {
            self.requested_identity = true;
            self.bridge.send(Op::Identity, RequestTag::Identity);
        }
        if !self.requested_guilds {
            self.requested_guilds = true;
            self.bridge.send(Op::ListGuilds, RequestTag::Guilds);
        }
        if !self.requested_status {
            self.requested_status = true;
            self.bridge.send(Op::Status, RequestTag::Status);
        }

        let Some(guild_id) = self.state.selected_guild else {
            return;
        };
        if self.loaded_guild != Some(guild_id) {
            self.loaded_guild = Some(guild_id);
            self.load_guild(guild_id);
        }
        if self.state.members_stale {
            self.state.members_stale = false;
            self.bridge
                .send(Op::ListMembers { guild_id }, RequestTag::Members(guild_id));
        }
        if self.state.connection.is_none() {
            self.bridge.send(
                Op::ConnectionState { guild_id },
                RequestTag::Connection(guild_id),
            );
        }

        let session_id = SessionId::for_guild(guild_id);
        if self.requested_control != Some((guild_id, session_id)) {
            self.requested_control = Some((guild_id, session_id));
            let display_name = self
                .state
                .identity
                .map(|author| self.state.display_name(author))
                .unwrap_or_else(|| "Member".to_string());
            self.bridge.send(
                Op::ControlJoin {
                    guild_id,
                    session_id,
                    display_name,
                },
                RequestTag::JoinControl {
                    guild_id,
                    session_id,
                },
            );
        }

        let Some(channel_id) = self.state.selected_channel else {
            return;
        };
        if self.requested_history != Some((guild_id, channel_id)) {
            self.requested_history = Some((guild_id, channel_id));
            self.request_history(guild_id, channel_id);
        }
        if self.state.loaded_channel == Some(channel_id)
            && let Some(event_id) = self.state.latest_event_id()
            && self.marked_read.get(&channel_id) != Some(&event_id)
        {
            self.marked_read.insert(channel_id, event_id);
            self.state.unread.insert(channel_id, 0);
            self.bridge.send(
                Op::MarkRead {
                    guild_id,
                    channel_id,
                    event_id,
                },
                RequestTag::MarkRead,
            );
        }
    }

    fn load_guild(&self, guild_id: GuildId) {
        self.bridge.send(
            Op::ListChannels { guild_id },
            RequestTag::Channels(guild_id),
        );
        self.bridge
            .send(Op::ListMembers { guild_id }, RequestTag::Members(guild_id));
        self.bridge
            .send(Op::UnreadCounts { guild_id }, RequestTag::Unread(guild_id));
        self.bridge.send(
            Op::ConnectionState { guild_id },
            RequestTag::Connection(guild_id),
        );
    }

    fn request_history(&mut self, guild_id: GuildId, channel_id: ChannelId) {
        self.bridge.send(
            Op::History {
                guild_id,
                channel_id,
                limit: 200,
            },
            RequestTag::History {
                guild_id,
                channel_id,
            },
        );
    }

    fn sync_typing(&mut self) {
        let Some(guild_id) = self.state.selected_guild else {
            return;
        };
        let Some(channel_id) = self.state.selected_channel else {
            return;
        };
        let active = !self.state.composer.trim().is_empty() && self.state.editing.is_none();
        let refresh = self
            .last_typing
            .map(|last| last.elapsed() >= TYPING_REFRESH)
            .unwrap_or(true);
        if active && (!self.typing_sent || refresh) {
            self.last_typing = Some(Instant::now());
            self.typing_sent = true;
            self.bridge.send(
                Op::SetTyping {
                    guild_id,
                    channel_id,
                    typing: true,
                },
                RequestTag::Other,
            );
        } else if !active && self.typing_sent {
            self.typing_sent = false;
            self.last_typing = None;
            self.bridge.send(
                Op::SetTyping {
                    guild_id,
                    channel_id,
                    typing: false,
                },
                RequestTag::Other,
            );
        }
    }

    fn handle_action(&mut self, action: Action) {
        match action {
            Action::Refresh => {
                self.requested_identity = false;
                self.requested_guilds = false;
                self.requested_status = false;
                self.state.control = None;
                self.state.connection = None;
                self.state.error = None;
            }
            Action::SelectGuild(guild_id) => {
                self.state.select_guild(guild_id);
                self.loaded_guild = Some(guild_id);
                self.requested_history = None;
                self.requested_control = None;
                self.load_guild(guild_id);
            }
            Action::SelectChannel {
                guild_id,
                channel_id,
            } => {
                self.state.select_channel(Some(channel_id));
                self.requested_history = None;
                self.request_history(guild_id, channel_id);
            }
            Action::CreateGuild { name } => {
                self.bridge
                    .send(Op::CreateGuild { name }, RequestTag::CreateGuild);
            }
            Action::CreateChannel { guild_id, name } => {
                self.bridge.send(
                    Op::CreateChannel { guild_id, name },
                    RequestTag::CreateChannel(guild_id),
                );
            }
            Action::SendMessage {
                guild_id,
                channel_id,
                body,
                reply_to,
                mentions,
            } => {
                self.bridge.send(
                    Op::PostMessageFull {
                        guild_id,
                        channel_id,
                        body,
                        reply_to,
                        mentions,
                    },
                    RequestTag::SendMessage,
                );
            }
            Action::BeginEdit { event_id, body } => {
                self.state.editing = Some((event_id, body.clone()));
                self.state.composer = body;
                self.state.reply_to = None;
            }
            Action::Reply { event_id } => {
                if let Some(message) = self
                    .state
                    .messages
                    .iter()
                    .find(|message| message.event_id == event_id)
                {
                    self.state.reply_to = Some((event_id, message.author, message.body.clone()));
                    self.state.editing = None;
                }
            }
            Action::EditMessage {
                guild_id,
                target,
                body,
            } => {
                self.bridge.send(
                    Op::EditMessage {
                        guild_id,
                        target,
                        body,
                    },
                    RequestTag::EditMessage,
                );
            }
            Action::DeleteMessage { guild_id, target } => {
                self.bridge.send(
                    Op::DeleteMessage { guild_id, target },
                    RequestTag::DeleteMessage,
                );
            }
            Action::ToggleReaction {
                guild_id,
                target,
                emoji,
                mine,
            } => {
                let op = if mine {
                    Op::RemoveReaction {
                        guild_id,
                        target,
                        emoji,
                    }
                } else {
                    Op::AddReaction {
                        guild_id,
                        target,
                        emoji,
                    }
                };
                self.bridge.send(op, RequestTag::Reaction);
            }
            Action::MarkRead {
                guild_id,
                channel_id,
                event_id,
            } => {
                self.marked_read.insert(channel_id, event_id);
                self.state.unread.insert(channel_id, 0);
                self.bridge.send(
                    Op::MarkRead {
                        guild_id,
                        channel_id,
                        event_id,
                    },
                    RequestTag::MarkRead,
                );
            }
            Action::Search { guild_id, query } => {
                self.state.searching = true;
                self.bridge.send(
                    Op::Search {
                        guild_id,
                        query,
                        limit: 50,
                    },
                    RequestTag::Search(guild_id),
                );
            }
            Action::JoinControl {
                guild_id,
                session_id,
                display_name,
            } => {
                self.bridge.send(
                    Op::ControlJoin {
                        guild_id,
                        session_id,
                        display_name,
                    },
                    RequestTag::JoinControl {
                        guild_id,
                        session_id,
                    },
                );
            }
            Action::SetDisplayName {
                guild_id,
                display_name,
            } => {
                if let Some(identity) = self.state.identity
                    && let Some(member) = self
                        .state
                        .members
                        .iter_mut()
                        .find(|member| member.author == identity)
                {
                    member.display_name = display_name.clone();
                }
                self.bridge.send(
                    Op::SetDisplayName {
                        guild_id,
                        display_name,
                    },
                    RequestTag::SetDisplayName,
                );
            }
            Action::CreateInvite { guild_id } => {
                let addresses = self.invite_addresses();
                self.bridge.send(
                    Op::CreateInvite {
                        guild_id,
                        peers: addresses,
                        expires_in_secs: None,
                    },
                    RequestTag::CreateInvite(guild_id),
                );
            }
            Action::JoinGuild { code } => {
                self.bridge.send(
                    Op::JoinGuild {
                        invite: code,
                        options: NetworkOptionsDto::default(),
                    },
                    RequestTag::JoinGuild,
                );
            }
            Action::RefreshMembers(guild_id) => {
                self.bridge
                    .send(Op::ListMembers { guild_id }, RequestTag::Members(guild_id));
            }
            Action::RequestConnection(guild_id) => {
                self.bridge.send(
                    Op::ConnectionState { guild_id },
                    RequestTag::Connection(guild_id),
                );
            }
            Action::ShutdownDaemon => {
                self.bridge.send(Op::ShutdownDaemon, RequestTag::Shutdown);
            }
        }
    }

    /// Dialable addresses for an invite, with the peer id attached when the
    /// daemon reported a plain listening address.
    fn invite_addresses(&self) -> Vec<String> {
        let Some(connection) = &self.state.connection else {
            return Vec::new();
        };
        let peer = connection.peer_id.clone().unwrap_or_default();
        let mut addresses = Vec::new();
        for address in connection
            .external_addresses
            .iter()
            .chain(connection.listen_addresses.iter())
        {
            if address.contains("/ip4/0.0.0.0/") || address.contains("/ip6/::/") {
                continue;
            }
            let dialable = if address.contains("/p2p/") || peer.is_empty() {
                address.clone()
            } else {
                format!("{address}/p2p/{peer}")
            };
            if !addresses.contains(&dialable) {
                addresses.push(dialable);
            }
        }
        addresses
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame(ui);
        self.capture_screenshot(ui);
        if self.state.connected {
            // Events wake the UI immediately; this keeps relative timestamps
            // and typing deadlines moving while the window is otherwise idle.
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
    }
}

fn save_png(image: &egui::ColorImage, path: &std::path::Path) -> Result<(), String> {
    let width = u32::try_from(image.width()).map_err(|_| "image is too wide".to_string())?;
    let height = u32::try_from(image.height()).map_err(|_| "image is too tall".to_string())?;
    let mut bytes = Vec::with_capacity(image.pixels.len() * 4);
    for pixel in &image.pixels {
        bytes.extend_from_slice(&pixel.to_array());
    }
    image::save_buffer(path, &bytes, width, height, image::ColorType::Rgba8)
        .map_err(|error| error.to_string())
}
