//! The eframe application shell: message pump, request orchestration, and the
//! mapping from UI intents to daemon operations.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use ovvc_control::SessionId;
#[cfg(test)]
use ovvc_core::Attachment;
use ovvc_core::{AttachmentId, AuthorId, ErrorClass};
use ovvc_core::{ChannelId, ChannelKind, EventId, GuildId};
use ovvc_ipc::{
    CAP_AUDIO_DEVICES, CAP_SOCIAL, CAP_THREADS, CAP_VIDEO_OPTIONS, NetworkOptionsDto, Op, Reply,
    RoleWrite,
};

use crate::bridge::Bridge;
use crate::startup::{Progress, Startup, StartupAction};
#[cfg(test)]
use crate::state::StagedAttachment;
use crate::state::{
    Action, AppState, Message, ROLE_WRITE_MISSING, RequestTag, ScreenView, SettingsTab,
    WizardCommune, WizardStep, address_problem, parse_addresses,
};
use crate::theme;
use crate::ui;

/// How often the composer may refresh its typing marker. The control frame
/// carries its own six-second deadline, so two seconds is comfortably inside
/// it without flooding the session.
const TYPING_REFRESH: Duration = Duration::from_secs(2);

/// Messages requested per history page, both for the initial load and for
/// "load older" at the top of the transcript.
const HISTORY_PAGE: usize = 200;

/// Events per guild-log page while the role and audit view catches up.
const ROLE_LOG_PAGE: usize = 500;
/// The most pages one selection walks. A long-lived commune with more events
/// than this keeps what it read and says the oldest role events are missing,
/// rather than holding the request pass open forever.
const ROLE_LOG_PAGE_LIMIT: u32 = 200;

/// How long an informational strip stays on screen. Errors are sticky and are
/// dismissed by hand, notices announce something that already happened.
const NOTICE_LIFETIME: Duration = Duration::from_secs(8);

/// How often the GUI re-asks the daemon for connection state while the two
/// disagree. The daemon answers from memory, so this is cheap.
const CONNECTION_POLL: Duration = Duration::from_millis(500);

/// How long a connect may stay unanswered before the window stops waiting for
/// a listen address. The daemon normally reports one in well under a second.
const CONNECT_DEADLINE: Duration = Duration::from_secs(10);

pub struct App {
    pub state: AppState,
    #[cfg(not(test))]
    bridge: Bridge,
    #[cfg(test)]
    bridge: Box<dyn Backend>,
    requested_identity: bool,
    requested_guilds: bool,
    requested_status: bool,
    loaded_guild: Option<GuildId>,
    requested_history: Option<(GuildId, ChannelId)>,
    /// The parent channel whose threads this connection last listed.
    requested_threads: Option<(GuildId, ChannelId)>,
    requested_control: Option<(GuildId, SessionId)>,
    /// The guild whose policy this connection last asked for.
    requested_policy: Option<GuildId>,
    /// A guild-log page request is in flight, so the role fold does not ask
    /// for the same cursor twice in one frame.
    roles_in_flight: bool,
    /// The guild the in-flight role page belongs to.
    roles_guild: Option<GuildId>,
    marked_read: HashMap<ChannelId, EventId>,
    last_typing: Option<Instant>,
    typing_sent: bool,
    was_connected: bool,
    requested_settings: bool,
    /// Whether this connection has asked for the audio device picker list.
    requested_audio_devices: bool,
    requested_video_options: bool,
    /// Whether this connection has asked what the capture actually opened.
    requested_video_status: bool,
    /// Whether this connection has asked for the voice-input settings.
    requested_voice_input: bool,
    /// Whether this connection has asked for the social settings and list.
    requested_social: bool,
    /// Whether this connection has asked for the relationship list.
    requested_friends: bool,
    /// Whether this connection has asked for the direct conversation list.
    requested_direct_messages: bool,
    /// Members whose avatar profile has been asked for on this guild.
    avatar_profiles_requested: HashSet<AuthorId>,
    /// Avatar blobs whose fetch is in flight.
    avatar_requested: HashSet<AttachmentId>,
    /// A PutBlob for an avatar is waiting for its hash.
    avatar_uploading: bool,
    /// Direct conversations whose unread counts have been asked for once.
    dm_unread_polled: HashSet<GuildId>,
    /// Commune guilds whose unread counts have been asked for once, so the
    /// unselected guild tabs can carry their badge.
    guild_unread_polled: HashSet<GuildId>,
    /// A setup profile draft waiting until a guild and its self profile exist.
    pending_profile: Option<(String, String)>,
    /// Last time a `ConnectionState` request was sent while the snapshot and
    /// the daemon disagreed, so the poll cannot run every frame.
    connection_polled_at: Option<Instant>,
    /// When the window first saw a pending connect, so it can give up after
    /// `CONNECT_DEADLINE` rather than suppress every later offline snapshot.
    connect_started_at: Option<Instant>,
    /// The notice currently on screen and when it was first shown, so an
    /// informational strip clears itself instead of hanging around.
    notice_seen: Option<String>,
    notice_since: Option<Instant>,
    /// A display name chosen in the getting-started window before a guild was
    /// selected. It is applied as soon as a guild is available.
    pending_display_name: Option<String>,
    /// Set when setup created the first commune: once it is online, create an
    /// invite and open the invite window, so the person can hand a friend the
    /// one thing the friend needs without hunting for a button.
    first_run_invite: bool,
    first_run_connect_sent: bool,
    first_run_invite_sent: bool,
    /// Whether the local push-to-talk key is held, so a transition can be
    /// sent once instead of every frame.
    ptt_held: bool,
    /// Whether the local push-to-mute key is held.
    ptm_held: bool,
    /// The startup gate that owns the small load surface before the main
    /// window is allowed to draw.
    startup: Startup,
    /// Whether the viewport has already been resized from the load surface to
    /// the main window.
    startup_transitioned: bool,
    /// The phase size last requested from the compositor.
    ///
    /// Starts unset (`[0.0, 0.0]`), not at the 380x244 design size: the first
    /// frame must request the size again after the text-scale zoom factor is
    /// installed. Otherwise a 125% scale opens at 304x195 points and the
    /// startup stage rows overlap the footer.
    startup_size: [f32; 2],
    /// A phase resize is being repeated until the compositor holds it, then
    /// stops so a normal user resize is not fought.
    startup_resize_pending: bool,
    startup_resize_started: Option<Instant>,
    screenshot: Option<Screenshot>,
    startup_screenshot: Option<Screenshot>,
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

/// The subset of [`Bridge`] the frame loop uses.
///
/// This exists only for the in-crate interaction fuzzer, which swaps the real
/// socket for a deterministic fake. Keeping it behind `cfg(test)` means the
/// production build still holds a concrete `Bridge` and no fake can be wired
/// in from another crate.
#[cfg(test)]
pub(crate) trait Backend {
    fn send(&self, op: Op, tag: RequestTag);
    fn stage_attachment(&self, path: PathBuf);
    #[allow(clippy::too_many_arguments)]
    fn send_rich(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
        attachments: Vec<StagedAttachment>,
        send_id: u64,
    );
    fn save_attachment(&self, guild_id: GuildId, attachment: Attachment);
    fn poll(&mut self) -> Vec<Message>;
}

#[cfg(test)]
impl Backend for Bridge {
    fn send(&self, op: Op, tag: RequestTag) {
        Bridge::send(self, op, tag);
    }

    fn stage_attachment(&self, path: PathBuf) {
        Bridge::stage_attachment(self, path);
    }

    fn send_rich(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
        attachments: Vec<StagedAttachment>,
        send_id: u64,
    ) {
        Bridge::send_rich(
            self,
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
            attachments,
            send_id,
        );
    }

    fn save_attachment(&self, guild_id: GuildId, attachment: Attachment) {
        Bridge::save_attachment(self, guild_id, attachment);
    }

    fn poll(&mut self) -> Vec<Message> {
        Bridge::poll(self)
    }
}

/// A backend that never answers. Only reachable through `App::new` when the
/// crate is compiled for tests; the fuzz harness always supplies its own
/// backend through `App::with_backend`.
#[cfg(test)]
struct SilentBackend;

#[cfg(test)]
impl Backend for SilentBackend {
    fn send(&self, _op: Op, _tag: RequestTag) {}
    fn stage_attachment(&self, _path: PathBuf) {}
    fn send_rich(
        &self,
        _guild_id: GuildId,
        _channel_id: ChannelId,
        _body: String,
        _reply_to: Option<EventId>,
        _mentions: Vec<AuthorId>,
        _attachments: Vec<StagedAttachment>,
        _send_id: u64,
    ) {
    }
    fn save_attachment(&self, _guild_id: GuildId, _attachment: Attachment) {}
    fn poll(&mut self) -> Vec<Message> {
        Vec::new()
    }
}

impl App {
    pub fn new(
        context: &eframe::CreationContext<'_>,
        endpoint: ovvc_ipc::Endpoint,
        client_config: Option<ovvc_config::ClientConfig>,
        startup: Startup,
    ) -> Self {
        // The palette is shared with the terminal frontend. The layered
        // `client.theme_file` and `client.theme` win, and otherwise
        // `theme.toml` or `OVVC_THEME` restyles both windows.
        theme::install_with(
            &context.egui_ctx,
            theme::load_configured(client_config.as_ref()),
        );
        theme::remember_active(&context.egui_ctx);
        if std::env::var_os("OVVC_THEME_DEBUG").is_some() {
            eprintln!(
                "ovvc-gui: theme {} from {:?}",
                theme::active(&context.egui_ctx).name(),
                theme::theme_path()
            );
        }
        let mut state = AppState::new();
        // The level is shared with the terminal frontend, so both start in the
        // same one after a restart.
        state.detail_level = crate::state::DetailLevel::load();
        // Motion is a client preference too, shared with the terminal
        // frontend, so a restart keeps the chosen animation level.
        state.motion_level = ovvc_frontend::MotionLevel::load();
        state.reduced_motion = crate::state::reduced_motion_startup();
        // Text scale, contrast and density are the rest of the persisted
        // presentation preferences. Apply them before the first frame so the
        // window opens at the chosen scale.
        state.text_scale = ovvc_frontend::TextScale::load();
        state.increased_contrast = ovvc_frontend::IncreasedContrast::load().enabled();
        state.density = ovvc_frontend::Density::load();
        state.streamer_mode = ovvc_frontend::load_streamer_mode();
        crate::preferences::install(
            &context.egui_ctx,
            state.text_scale,
            state.increased_contrast,
            state.density,
        );
        if !wizard_seen() {
            state.wizard_step = Some(WizardStep::Identity);
        } else {
            state.wizard_done = true;
        }
        #[cfg(not(test))]
        let bridge = Bridge::start(endpoint, context.egui_ctx.clone());
        #[cfg(test)]
        let bridge = {
            let _ = endpoint;
            Box::new(SilentBackend) as Box<dyn Backend>
        };
        let startup_transitioned = startup.can_open(Instant::now());
        Self {
            state,
            bridge,
            requested_identity: false,
            requested_guilds: false,
            requested_status: false,
            loaded_guild: None,
            requested_history: None,
            requested_threads: None,
            requested_control: None,
            requested_policy: None,
            roles_in_flight: false,
            roles_guild: None,
            marked_read: HashMap::new(),
            last_typing: None,
            typing_sent: false,
            was_connected: false,
            requested_settings: false,
            requested_audio_devices: false,
            requested_video_options: false,
            requested_video_status: false,
            requested_voice_input: false,
            requested_social: false,
            requested_friends: false,
            requested_direct_messages: false,
            avatar_profiles_requested: HashSet::new(),
            avatar_requested: HashSet::new(),
            avatar_uploading: false,
            dm_unread_polled: HashSet::new(),
            guild_unread_polled: HashSet::new(),
            pending_profile: None,
            connection_polled_at: None,
            connect_started_at: None,
            notice_seen: None,
            notice_since: None,
            pending_display_name: None,
            first_run_invite: false,
            first_run_connect_sent: false,
            first_run_invite_sent: false,
            ptt_held: false,
            ptm_held: false,
            startup,
            startup_transitioned,
            startup_size: [0.0, 0.0],
            startup_resize_pending: false,
            startup_resize_started: None,
            screenshot: None,
            startup_screenshot: None,
        }
    }

    /// Assemble an application around a test backend.
    ///
    /// `cfg(test)` only: the fuzzer lives in this crate and needs the same
    /// frame loop as the window without a daemon socket.
    #[cfg(test)]
    pub(crate) fn with_backend(state: AppState, bridge: Box<dyn Backend>) -> Self {
        Self {
            state,
            bridge,
            requested_identity: false,
            requested_guilds: false,
            requested_status: false,
            loaded_guild: None,
            requested_history: None,
            requested_threads: None,
            requested_control: None,
            requested_policy: None,
            roles_in_flight: false,
            roles_guild: None,
            marked_read: HashMap::new(),
            last_typing: None,
            typing_sent: false,
            was_connected: false,
            requested_settings: false,
            requested_audio_devices: false,
            requested_video_options: false,
            requested_video_status: false,
            requested_voice_input: false,
            requested_social: false,
            requested_friends: false,
            requested_direct_messages: false,
            avatar_profiles_requested: HashSet::new(),
            avatar_requested: HashSet::new(),
            avatar_uploading: false,
            dm_unread_polled: HashSet::new(),
            guild_unread_polled: HashSet::new(),
            pending_profile: None,
            connection_polled_at: None,
            connect_started_at: None,
            notice_seen: None,
            notice_since: None,
            pending_display_name: None,
            first_run_invite: false,
            first_run_connect_sent: false,
            first_run_invite_sent: false,
            ptt_held: false,
            ptm_held: false,
            startup: Startup::disabled(),
            startup_transitioned: true,
            startup_size: [0.0, 0.0],
            startup_resize_pending: false,
            startup_resize_started: None,
            screenshot: None,
            startup_screenshot: None,
        }
    }

    /// One frame of the application loop for the in-crate test harness.
    #[cfg(test)]
    pub(crate) fn frame_for_test(&mut self, root: &mut egui::Ui) {
        self.frame(root);
    }

    /// Save one frame of the real window to `path`, then close the app.
    pub fn screenshot_to(&mut self, path: PathBuf) {
        self.screenshot = Some(Screenshot {
            path,
            requested: false,
            started: Instant::now(),
        });
    }

    /// Save one frame of the startup load surface to `path`, then close.
    /// This keeps the gate, so a run with no listening daemon shows the
    /// loading or failure surface instead of the main window.
    pub fn startup_screenshot_to(&mut self, path: PathBuf) {
        self.startup_screenshot = Some(Screenshot {
            path,
            requested: false,
            started: Instant::now(),
        });
    }

    /// Choose one file from the desktop's native picker.
    ///
    /// Unit tests build this crate with `cfg(test)`, and the fuzz harness runs
    /// in-process: a real dialog would block the whole suite on a window no
    /// one can answer. Tests exercise the action, not the OS picker.
    #[cfg(not(test))]
    fn pick_file(&self, images_only: bool) -> Option<PathBuf> {
        let mut dialog = rfd::FileDialog::new();
        if images_only {
            dialog = dialog.add_filter("images", &["png", "jpg", "jpeg", "webp"]);
        }
        dialog.pick_file()
    }

    #[cfg(test)]
    fn pick_file(&self, _images_only: bool) -> Option<PathBuf> {
        None
    }

    /// Draw the separate direct-message window, if it is detached.
    fn draw_dm_window(&mut self, ui: &mut egui::Ui) {
        if !self.state.dm.open || !self.state.dm.detached || !self.startup_transitioned {
            return;
        }
        let viewport_id = egui::ViewportId::from_hash_of("ovvc-dm");
        let builder = egui::ViewportBuilder::default()
            .with_title(format!("{} // dms", crate::desktop::APP_NAME))
            .with_app_id(crate::desktop::APP_ID)
            .with_icon(crate::desktop::window_icon())
            .with_inner_size([900.0, 600.0])
            .with_min_inner_size([320.0, 240.0]);
        let mut actions = Vec::new();
        {
            let state = &mut self.state;
            ui.ctx()
                .show_viewport_immediate(viewport_id, builder, |ui, _class| {
                    crate::dm_window::draw(ui, state, &mut actions);
                    if ui.ctx().input(|input| input.viewport().close_requested()) {
                        actions.push(Action::ReattachDmWindow);
                    }
                });
        }
        if self.state.dm.focus {
            self.state.dm.focus = false;
            ui.ctx()
                .send_viewport_cmd_to(viewport_id, egui::ViewportCommand::Focus);
        }
        for action in actions {
            self.handle_action(action);
        }
    }

    fn frame(&mut self, root: &mut egui::Ui) {
        let now = Instant::now();
        for message in self.bridge.poll() {
            // The gate sees the reply before the view does, so a failed
            // startup request can stop the surface even when the view would
            // simply show an empty state.
            self.startup.observe(&message, now);
            match message {
                // A dropped event means the view may have missed a message or
                // a control change, so ask for both again rather than leaving
                // the window stale until the next reconnect.
                Message::Resync => self.resync(),
                Message::Reply {
                    tag:
                        RequestTag::AvatarUpload {
                            guild_id,
                            about,
                            pronouns,
                            links,
                            ..
                        },
                    result,
                } => {
                    self.avatar_uploading = false;
                    match result {
                        Ok(Reply::BlobId(hash)) => {
                            self.state.pending_avatar = None;
                            self.bridge.send(
                                Op::SetProfile {
                                    guild_id,
                                    about,
                                    pronouns,
                                    links,
                                    avatar: Some(hash),
                                },
                                RequestTag::SetProfile,
                            );
                        }
                        Ok(_) => {
                            self.state.report(
                                ErrorClass::Bug,
                                Some("reply"),
                                "unexpected reply to the avatar upload",
                            );
                        }
                        Err(error) => {
                            self.state
                                .report(ErrorClass::User, Some("profile"), error.message);
                        }
                    }
                }
                Message::Reply {
                    tag: RequestTag::GuildEvents(guild_id),
                    result,
                } => {
                    if self.roles_guild == Some(guild_id) {
                        self.roles_in_flight = false;
                        self.roles_guild = None;
                    }
                    self.state
                        .apply_reply(RequestTag::GuildEvents(guild_id), result);
                }
                other => self.state.apply_message(other),
            }
        }
        if self.state.connected && !self.was_connected {
            // A fresh daemon connection may have new guilds or a new identity.
            self.reset_requests();
            self.state.control = None;
            self.state.voice.clear_all();
            self.state.session_id = None;
            self.state.connection = None;
        }
        self.was_connected = self.state.connected;

        self.startup.tick(
            Progress {
                connected: self.state.connected,
                selected_guild: self.state.selected_guild,
                channel_count: self.state.channels.len(),
            },
            now,
        );
        if let Some(path) = self
            .state
            .status
            .as_ref()
            .map(|status| status.log_path.clone())
        {
            self.startup.attach_log_path(&path);
        }

        // Keep the surface up while a verification capture is pending, so the
        // capture cannot race the one-second hold and pick up the main window.
        let screenshot_pending = self.startup_screenshot.is_some();
        if !self.startup.can_open(now) || screenshot_pending {
            self.draw_startup(root, now);
            // The daemon still has to be asked for the data the gate is
            // waiting on, so the request pass runs while the load surface is
            // up and the main UI is not drawn.
            self.sync_requests();
            self.capture_startup_screenshot(root, now);
            return;
        }

        if !self.startup_transitioned {
            self.startup_transitioned = true;
            // The loader is a one-way door: once the main UI has been shown,
            // a later resize must never bring it back.
            let ctx = root.ctx();
            // Grow the small borderless load surface to a usable default, but
            // only while it is still at the load size. Never override a size a
            // user or the compositor chose: forcing 1180x760 here is what made
            // tiling snap back.
            let size = ctx
                .input(|input| input.raw.screen_rect)
                .map(|rect| rect.size());
            let still_loader = size.is_none_or(|size| size.x < 480.0 || size.y < 320.0);
            if still_loader {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(1024.0, 640.0)));
            }
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                360.0, 240.0,
            )));
            ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
        }

        self.expire_notice();
        self.sync_push_to_talk(root.ctx());

        let mut actions = Vec::new();
        ui::draw(root, &mut self.state, &mut actions);
        for action in actions {
            self.handle_action(action);
        }
        // The request pass runs after the actions so a click that changes the
        // selection is serviced from that state, not from a flag written at the
        // call site. Order between drawing and requesting no longer matters.
        self.sync_requests();
        self.sync_typing();
    }

    /// Draw the borderless load surface and apply its actions. The surface
    /// owns its own viewport size, so opening the details log or changing to
    /// the failure phase resizes the window without a second window.
    fn draw_startup(&mut self, root: &mut egui::Ui, now: Instant) {
        // After the transition has started, the loader is only drawn to cover
        // the compositor's resize; it must not ask for its own size again.
        let size = self.startup.desired_size(now);
        if !self.startup_transitioned && size != self.startup_size {
            self.startup_size = size;
            self.startup_resize_pending = true;
            self.startup_resize_started = Some(now);
            root.ctx().request_repaint();
        }
        if !self.startup_transitioned && self.startup_resize_pending {
            let current = root
                .ctx()
                .input(|input| input.raw.screen_rect)
                .map(|rect| [rect.width(), rect.height()]);
            let matched = current.is_some_and(|current| {
                (current[0] - size[0]).abs() <= 0.5 && (current[1] - size[1]).abs() <= 0.5
            });
            let expired = self
                .startup_resize_started
                .is_some_and(|at| now.saturating_duration_since(at) > Duration::from_secs(1));
            if matched || expired {
                self.startup_resize_pending = false;
            } else {
                let ctx = root.ctx();
                // Repeat until the compositor holds the phase size. Keep the
                // window resizable and move the minimum with the size, or a
                // Wayland compositor may configure it back to the launch size.
                ctx.send_viewport_cmd(egui::ViewportCommand::Resizable(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::MaxInnerSize(egui::vec2(
                    10_000.0, 10_000.0,
                )));
                ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(egui::vec2(
                    size[0], size[1],
                )));
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                    size[0], size[1],
                )));
                ctx.request_repaint_after(Duration::from_millis(16));
            }
        }
        let mut actions = Vec::new();
        crate::startup_ui::draw(root, &mut self.startup, &self.state, &mut actions, now);
        for action in actions {
            self.handle_startup_action(action, root.ctx(), now);
        }
    }

    fn handle_startup_action(&mut self, action: StartupAction, ctx: &egui::Context, now: Instant) {
        match action {
            StartupAction::ToggleDetails => {
                self.startup.toggle_details();
                // The compact gate is 380x244: the stage list and the log
                // cannot both fit, and forcing the log into the footer is what
                // produced the overlapped buttons. Open a taller surface while
                // the details are showing, then return to the compact gate.
                let height = if self.startup.details_open() {
                    420.0
                } else {
                    244.0
                };
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(380.0, height)));
            }
            StartupAction::CopyLog => ctx.copy_text(self.startup.log_text()),
            StartupAction::Retry => {
                self.startup.retry(self.startup.plugins(), now);
                self.reset_requests();
                self.state.members_stale = true;
                self.state.direct_messages_stale = true;
            }
            StartupAction::OpenOffline => {
                let _ = self.startup.open_offline(now);
            }
            StartupAction::Cancel => self.startup.cancel(now),
            StartupAction::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
        }
    }

    /// Forget what has been requested so the next request pass reloads the
    /// selected guild's history and control state.
    fn resync(&mut self) {
        self.loaded_guild = None;
        self.requested_history = None;
        self.requested_control = None;
        self.requested_policy = None;
        self.state.members_stale = true;
        // A dropped event may have been a role or moderation event, so the
        // fold is no longer trustworthy. Walk the guild log again.
        self.state.roles = crate::state::RoleState::default();
        self.state.roles.loading = true;
        self.roles_in_flight = false;
        self.roles_guild = None;
    }

    /// Send a push-to-talk hold transition when the key or the call state
    /// changes. The key is local device input, so it never becomes a roster
    /// flag.
    fn sync_push_to_talk(&mut self, ctx: &egui::Context) {
        let (talk_key, mute_key) =
            ctx.input(|input| (input.key_down(egui::Key::F8), input.key_down(egui::Key::F9)));
        let joined = self.state.voice.joined();
        let wanted = talk_key && self.state.voice.push_to_talk && joined;
        let mute_wanted = mute_key
            && self.state.voice.input.push_to_mute
            && joined
            && self.state.supports_capability(ovvc_ipc::CAP_VOICE_INPUT);
        let (Some(guild_id), Some(channel_id)) = (self.state.voice.guild, self.state.voice.channel)
        else {
            return;
        };
        if wanted != self.ptt_held {
            self.bridge.send(
                Op::SetPushToTalkHeld {
                    guild_id,
                    channel_id,
                    held: wanted,
                },
                RequestTag::Other,
            );
            self.ptt_held = wanted;
        }
        if mute_wanted != self.ptm_held {
            self.bridge.send(
                Op::SetPushToMuteHeld {
                    guild_id,
                    channel_id,
                    held: mute_wanted,
                },
                RequestTag::Other,
            );
            self.ptm_held = mute_wanted;
        }
    }

    /// Save the load surface once it has painted a settled frame. The short
    /// delay lets the spinner and the first log rows appear, so the capture is
    /// the real surface rather than an empty first pass.
    fn capture_startup_screenshot(&mut self, ui: &mut egui::Ui, now: Instant) {
        let Some(pending) = self.startup_screenshot.as_mut() else {
            return;
        };
        // The surface changes size with the phase. A capture requested in the
        // same frame as a resize would save the previous size, so wait until
        // the compositor has applied the size the phase asks for.
        if pending.started.elapsed() > Duration::from_secs(10) {
            eprintln!("ovvc-gui: startup screenshot timed out");
            self.startup_screenshot = None;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if pending.requested {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
            return;
        }
        if pending.started.elapsed() < Duration::from_secs(1) {
            ui.ctx().request_repaint_after(Duration::from_millis(40));
            return;
        }
        let wanted = self.startup.desired_size(now);
        let sized = ui.ctx().input(|input| {
            input.raw.screen_rect.is_some_and(|rect| {
                (rect.width() - wanted[0]).abs() < 0.5 && (rect.height() - wanted[1]).abs() < 0.5
            })
        });
        if !sized {
            ui.ctx().request_repaint_after(Duration::from_millis(40));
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
        self.requested_settings = false;
        self.requested_audio_devices = false;
        self.requested_video_options = false;
        self.requested_video_status = false;
        self.requested_voice_input = false;
        self.requested_social = false;
        self.requested_friends = false;
        self.requested_social = false;
        self.requested_friends = false;
        self.requested_direct_messages = false;
        self.avatar_profiles_requested.clear();
        self.avatar_requested.clear();
        self.avatar_uploading = false;
        self.dm_unread_polled.clear();
        self.guild_unread_polled.clear();
        self.loaded_guild = None;
        self.requested_history = None;
        self.requested_control = None;
        self.requested_policy = None;
        self.roles_in_flight = false;
        self.roles_guild = None;
        self.connection_polled_at = None;
    }

    /// Clear an informational strip once it has been on screen long enough.
    /// Errors stay until the user dismisses them.
    fn expire_notice(&mut self) {
        if self.state.notice != self.notice_seen {
            self.notice_seen = self.state.notice.clone();
            self.notice_since = Some(Instant::now());
        }
        if let Some(since) = self.notice_since
            && since.elapsed() >= NOTICE_LIFETIME
            && self.state.notice.is_some()
        {
            self.state.notice = None;
            self.notice_seen = None;
            self.notice_since = None;
        }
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
        // One read covers both the first request and a save the daemon
        // refused, so a reconnect cannot put two identical settings requests
        // in the same frame.
        if !self.requested_settings || self.state.settings_stale {
            self.requested_settings = true;
            self.state.settings_stale = false;
            self.bridge
                .send(Op::NotificationSettings, RequestTag::NotificationSettings);
        }
        // The device list is only needed by the VoiceVideo tab. Asking when
        // the tab opens keeps a daemon that never shows it undisturbed, and
        // the capability check keeps an older daemon from seeing the op.
        if !self.requested_audio_devices
            && self.state.screen == ScreenView::Settings
            && self.state.settings_tab == SettingsTab::VoiceVideo
            && self
                .state
                .capabilities
                .iter()
                .any(|name| name == CAP_AUDIO_DEVICES)
        {
            self.requested_audio_devices = true;
            self.bridge
                .send(Op::ListAudioDevices, RequestTag::AudioDevices);
        }
        // The daemon holds the social settings and friend graph. Read both
        // once a capable daemon is connected; a refused write marks them stale
        // so the next frame asks again instead of keeping an optimistic value.
        if self.state.supports_capability(ovvc_ipc::CAP_SOCIAL)
            && (!self.requested_social || self.state.social_stale)
        {
            self.requested_social = true;
            self.state.social_stale = false;
            self.bridge
                .send(Op::GetSocialSettings, RequestTag::SocialSettings);
        }
        if self.state.supports_capability(ovvc_ipc::CAP_SOCIAL)
            && (!self.requested_friends || self.state.friends_stale)
        {
            self.requested_friends = true;
            self.state.friends_stale = false;
            self.bridge.send(Op::ListFriends, RequestTag::Friends);
        }
        // The video tunables share the same tab and the same capability gate.
        if (!self.requested_video_options || self.state.video_options_stale)
            && self.state.screen == ScreenView::Settings
            && self.state.settings_tab == SettingsTab::VoiceVideo
            && self.state.supports_capability(CAP_VIDEO_OPTIONS)
        {
            self.requested_video_options = true;
            self.state.video_options_stale = false;
            self.bridge
                .send(Op::GetVideoOptions, RequestTag::VideoOptions);
        }
        // The effective encoder and the clamped camera mode are only known
        // after a capture starts, so read them while the tab is open.
        if (!self.requested_video_status || self.state.video_status_stale)
            && self.state.screen == ScreenView::Settings
            && self.state.settings_tab == SettingsTab::VoiceVideo
            && self.state.supports_capability(CAP_VIDEO_OPTIONS)
            && let (Some(guild_id), Some(channel_id)) =
                (self.state.voice.guild, self.state.voice.channel)
        {
            self.requested_video_status = true;
            self.state.video_status_stale = false;
            self.bridge.send(
                Op::GetVideoStatus {
                    guild_id,
                    channel_id,
                },
                RequestTag::VideoStatus,
            );
        }
        // The voice-input mode and processing toggles are local, persisted by
        // the daemon. The tab reads them once; a refused write marks them
        // stale so the next frame asks again.
        if (!self.requested_voice_input || self.state.voice.input_stale)
            && self.state.supports_capability(ovvc_ipc::CAP_VOICE_INPUT)
        {
            self.requested_voice_input = true;
            self.state.voice.input_stale = false;
            self.bridge.send(Op::GetVoiceInput, RequestTag::VoiceInput);
        }
        // The social graph is small and drives the privacy tab and every
        // friend row, so it is read once per connection and after any refused
        // write. The capability keeps an older daemon out of the request.
        if self.state.supports_capability(CAP_SOCIAL) {
            if !self.requested_social || self.state.social_stale {
                self.requested_social = true;
                self.state.social_stale = false;
                self.bridge
                    .send(Op::GetSocialSettings, RequestTag::SocialSettings);
            }
            if !self.requested_friends || self.state.friends_stale {
                self.requested_friends = true;
                self.state.friends_stale = false;
                self.bridge.send(Op::ListFriends, RequestTag::Friends);
            }
        }

        // Direct conversations are ordinary guilds in the store, but they get
        // their own sidebar section, so the window keeps a separate list. It is
        // fetched once per connection and again when an announcement or a DM
        // membership change arrives.
        if !self.requested_direct_messages || self.state.direct_messages_stale {
            self.requested_direct_messages = true;
            self.state.direct_messages_stale = false;
            self.bridge
                .send(Op::ListDirectMessages, RequestTag::DirectMessages);
        }

        // Roles and the audit view are folded from the guild log, not a
        // separate read model: `EventsAfter` already exists and every role and
        // moderation event travels through it. Pages are requested one at a
        // time until the log ends.
        if let Some(guild_id) = self.state.selected_guild
            && self.state.roles.loading
            && !self.roles_in_flight
        {
            if self.state.roles.pages >= ROLE_LOG_PAGE_LIMIT {
                self.state.roles.loading = false;
                self.state.roles.note = Some(format!(
                    "the role log is longer than {ROLE_LOG_PAGE_LIMIT} pages, so the most recent role and audit events are not shown"
                ));
            } else {
                self.roles_in_flight = true;
                self.roles_guild = Some(guild_id);
                self.bridge.send(
                    Op::EventsAfter {
                        guild_id,
                        cursor: self.state.roles.next_cursor,
                        limit: ROLE_LOG_PAGE,
                    },
                    RequestTag::GuildEvents(guild_id),
                );
            }
        }
        // Badge the commune tabs that are not selected. Like the DM poll below,
        // each guild is asked once per connection; the selected guild already
        // gets its counts from `enter_guild`.
        let commune_guilds: Vec<GuildId> = self
            .state
            .guilds
            .iter()
            .map(|guild| guild.id)
            .filter(|guild_id| !self.state.is_direct_guild(*guild_id))
            .filter(|guild_id| Some(*guild_id) != self.state.selected_guild)
            .collect();
        for guild_id in commune_guilds {
            if self.guild_unread_polled.insert(guild_id) {
                self.bridge
                    .send(Op::UnreadCounts { guild_id }, RequestTag::Unread(guild_id));
            }
        }

        let dm_guilds: Vec<GuildId> = self
            .state
            .direct_messages
            .iter()
            .map(|conversation| conversation.guild.id)
            .collect();
        for guild_id in dm_guilds {
            // The selected DM already gets its counts through `enter_guild`'s
            // ordinary UnreadCounts request.
            if Some(guild_id) == self.state.selected_guild {
                continue;
            }
            if self.dm_unread_polled.insert(guild_id) {
                self.bridge.send(
                    Op::UnreadCounts { guild_id },
                    RequestTag::DmUnread(guild_id),
                );
            }
        }

        // A profile message or a reopened conversation selects the page but
        // cannot send a request from the reply path, so the frame does it.
        if self.state.dm.open
            && self.state.dm.channel_requested
            && let Some(guild_id) = self.state.dm.selected
        {
            self.state.dm.channel_requested = false;
            self.bridge.send(
                Op::ChannelTree { guild_id },
                RequestTag::ChannelTree(guild_id),
            );
        }

        // A direct call starts or rejoins from the page; the reply cannot send
        // its follow-up reads, so the frame asks for control, voice and audio.
        if self.state.dm.call_refresh
            && let (Some(guild_id), Some(channel_id)) =
                (self.state.dm.selected, self.state.dm.call_channel)
        {
            self.state.dm.call_refresh = false;
            let session_id = SessionId::for_guild(guild_id);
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
                RequestTag::DmControl {
                    guild_id,
                    session_id,
                },
            );
            self.bridge.send(
                Op::VoiceSnapshot {
                    guild_id,
                    channel_id,
                },
                RequestTag::DmVoice {
                    guild_id,
                    channel_id,
                },
            );
            self.bridge.send(
                Op::VoiceAudio {
                    guild_id,
                    channel_id,
                },
                RequestTag::DmVoiceAudio {
                    guild_id,
                    channel_id,
                },
            );
            // `StartDmCall` joins with the daemon's default flags. Re-publish
            // the local mute, deafen and PTT choices so a muted member does
            // not appear (or record) as unmuted in the direct call.
            self.bridge.send(
                Op::SetVoiceState {
                    guild_id,
                    channel_id,
                    muted: self.state.voice.muted,
                    deafened: self.state.voice.deafened,
                    push_to_talk: self.state.voice.push_to_talk,
                    speaking: false,
                    video: false,
                    screen_share: false,
                },
                RequestTag::DmVoiceState {
                    guild_id,
                    channel_id,
                },
            );
        }

        // The DM window has its own transcript. Once its channel tree names a
        // channel, load that channel without touching the commune window.
        if self.state.dm.open
            && let (Some(guild_id), Some(channel_id)) =
                (self.state.dm.selected, self.state.dm.channel)
            && self.state.dm.loaded_channel != Some(channel_id)
            && !self.state.dm.history_loading
        {
            self.state.dm.history_loading = true;
            self.bridge.send(
                Op::HistoryBefore {
                    guild_id,
                    channel_id,
                    cursor: None,
                    limit: HISTORY_PAGE,
                },
                RequestTag::DmHistory {
                    guild_id,
                    channel_id,
                    cursor: None,
                },
            );
        }

        // The profile panel refetches only when it was opened or a profile
        // event landed, so a refused GetMember does not become a request loop.
        if self.state.dialog == crate::state::Dialog::Profile
            && self.state.profile_stale
            && !self.state.profile_loading
            && let (Some(guild_id), Some(author)) =
                (self.state.profile_guild, self.state.profile_author)
        {
            self.state.profile_loading = true;
            self.state.profile_stale = false;
            self.bridge.send(
                Op::GetMember { guild_id, author },
                RequestTag::MemberProfile { guild_id, author },
            );
        }

        let Some(guild_id) = self.state.selected_guild else {
            return;
        };
        if let Some(name) = self.pending_display_name.take() {
            self.state.display_name = name.clone();
            self.bridge.send(
                Op::SetDisplayName {
                    guild_id,
                    display_name: name,
                },
                RequestTag::SetDisplayName,
            );
        }
        // A setup bio or pronouns draft waits for the guild and the self
        // profile, so the write preserves the links and avatar already stored.
        if self.state.self_profile.is_some()
            && let Some((about, pronouns)) = self.pending_profile.take()
        {
            let profile = self.state.self_profile.clone();
            self.bridge.send(
                Op::SetProfile {
                    guild_id,
                    about,
                    pronouns,
                    links: profile
                        .as_ref()
                        .map(|profile| profile.links.clone())
                        .unwrap_or_default(),
                    avatar: profile.and_then(|profile| profile.avatar),
                },
                RequestTag::SetProfile,
            );
        }
        if self.loaded_guild != Some(guild_id) {
            self.enter_guild(guild_id);
        }
        if self.state.members_stale {
            self.state.members_stale = false;
            self.bridge
                .send(Op::ListMembers { guild_id }, RequestTag::Members(guild_id));
        }
        // Avatars live on the profile, so ask once per member, then fetch each
        // image blob once and let the draw pass decode it.
        let members = self.state.members.clone();
        for member in members {
            // Opening a profile already requests this member's record. Do not
            // send the avatar request for the same author in the same frame;
            // the next frame retries it once the profile request has settled.
            let profile_in_flight =
                self.state.profile_author == Some(member.author) && self.state.profile_loading;
            if !profile_in_flight && self.avatar_profiles_requested.insert(member.author) {
                self.bridge.send(
                    Op::GetMember {
                        guild_id,
                        author: member.author,
                    },
                    RequestTag::AvatarProfile {
                        guild_id,
                        author: member.author,
                    },
                );
            }
        }
        for (guild_id, hash) in std::mem::take(&mut self.state.avatar_fetch_queue) {
            if self.avatar_requested.insert(hash)
                && !self.state.avatar_bytes.contains_key(&hash)
                && !self.state.avatar_invalid.contains(&hash)
            {
                self.bridge.send(
                    Op::FetchBlob { guild_id, hash },
                    RequestTag::AvatarBlob { hash },
                );
            }
        }
        if let Some((hash, bytes)) = self.state.pending_avatar.clone()
            && let Some(guild_id) = self.state.selected_guild
            && self.state.self_profile.is_some()
            && !self.avatar_uploading
        {
            self.avatar_uploading = true;
            let profile = self.state.self_profile.clone();
            self.bridge.send(
                Op::PutBlob { bytes },
                RequestTag::AvatarUpload {
                    guild_id,
                    hash,
                    about: profile
                        .as_ref()
                        .map(|p| p.about.clone())
                        .unwrap_or_default(),
                    pronouns: profile
                        .as_ref()
                        .map(|p| p.pronouns.clone())
                        .unwrap_or_default(),
                    links: profile
                        .as_ref()
                        .map(|p| p.links.clone())
                        .unwrap_or_default(),
                },
            );
        }
        // Setup created the first commune. Bring it online on the configured
        // listen address and open the invite once the daemon reports a dialable
        // one, so the next thing the person sees is the code to send a friend.
        if self.first_run_invite {
            if !self.state.invite_code.is_empty() {
                self.first_run_invite = false;
                self.state.dialog = crate::state::Dialog::Invite;
            } else if self.state.is_online(guild_id) {
                if !self.first_run_invite_sent && self.state.can_invite(guild_id) {
                    self.first_run_invite_sent = true;
                    let peers = self.state.invite_addresses();
                    if peers.is_empty() {
                        self.first_run_invite = false;
                    } else {
                        self.bridge.send(
                            Op::CreateInvite {
                                guild_id,
                                peers,
                                expires_in_secs: None,
                            },
                            RequestTag::CreateInvite(guild_id),
                        );
                    }
                }
            } else if !self.first_run_connect_sent
                && self.state.connect_requested.is_none()
                && self.state.error.is_none()
            {
                self.first_run_connect_sent = true;
                self.take_the_other_guild_offline(Some(guild_id));
                self.state.connect_requested = Some(guild_id);
                self.bridge.send(
                    Op::Connect {
                        guild_id,
                        options: self.network_options(),
                    },
                    RequestTag::Connect(guild_id),
                );
            }
        }
        // Nothing tells an attached frontend that another client took the guild
        // offline: `Op::Disconnect` returns a bare Unit and emits no event. So
        // the snapshot is re-asked on a fixed pace, one small IPC frame every
        // half second, and an external disconnect shows up within that window.
        // It also covers a guild that is still starting its listener.
        if self
            .connection_polled_at
            .is_none_or(|at| at.elapsed() >= CONNECTION_POLL)
        {
            self.connection_polled_at = Some(Instant::now());
            self.bridge.send(
                Op::ConnectionState { guild_id },
                RequestTag::Connection(guild_id),
            );
        }

        // A connect that never reports a listen address must not leave the
        // window waiting forever: clear the pending flag after a deadline so a
        // later offline snapshot is allowed to win.
        match self.state.connect_requested {
            Some(pending) if pending == guild_id => {
                let started = *self.connect_started_at.get_or_insert_with(Instant::now);
                if started.elapsed() >= CONNECT_DEADLINE {
                    self.state.connect_requested = None;
                    self.connect_started_at = None;
                    self.state.report(
                        ErrorClass::Operational,
                        Some("network"),
                        "the daemon did not report a listen address within ten seconds",
                    );
                }
            }
            _ => self.connect_started_at = None,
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

        // Presence is a lease in the control session, so an idle window has to
        // re-announce the chosen status or the local member, and every peer's
        // view of it, turns offline six seconds after the last frame.
        if let Some(op) = self
            .state
            .presence_keepalive(ovvc_control::now_ms(), guild_id)
        {
            self.bridge.send(op, RequestTag::SetPresence);
        }

        let Some(channel_id) = self.state.selected_channel else {
            return;
        };
        if self.state.threads_stale
            && self.state.supports_capability(CAP_THREADS)
            && self.state.channel_kind(channel_id) != ChannelKind::Thread
        {
            self.requested_threads = None;
            self.state.threads_stale = false;
        }
        if self.state.channel_kind(channel_id) != ChannelKind::Thread
            && self.state.supports_capability(CAP_THREADS)
            && self.requested_threads != Some((guild_id, channel_id))
        {
            self.requested_threads = Some((guild_id, channel_id));
            self.bridge.send(
                Op::ListThreads {
                    guild_id,
                    parent_channel: channel_id,
                    parent_message: None,
                },
                RequestTag::ListThreads {
                    guild_id,
                    parent_channel: channel_id,
                },
            );
        }
        // A role change can lift a channel refusal. The state marks the
        // selected channel for a reload; forget what was requested so the
        // ordinary request below asks again.
        if self.state.history_reload {
            self.state.history_reload = false;
            if self.requested_history == Some((guild_id, channel_id)) {
                self.requested_history = None;
            }
        }
        if self.requested_history != Some((guild_id, channel_id)) {
            self.request_history(guild_id, channel_id);
        }
        if self.state.loaded_channel == Some(channel_id)
            && let Some(event_id) = self.state.latest_event_id()
            && self.marked_read.get(&channel_id) != Some(&event_id)
        {
            self.marked_read.insert(channel_id, event_id);
            self.state.unread.insert(channel_id, 0);
            self.state.mark_dm_read(guild_id);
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

    /// Enter a guild: reset the per-guild view, load the guild and request the
    /// whole set the selected guild needs. Every entry path goes through here,
    /// so a new path cannot forget one of the requests.
    fn enter_guild(&mut self, guild_id: GuildId) {
        // The daemon keeps a call running until it receives a leave frame, so
        // hang up when the guild actually changes. A resync of the same guild
        // must not drop a live call.
        if self
            .state
            .voice
            .guild
            .is_some_and(|current| current != guild_id)
        {
            self.leave_voice_call();
        }
        // A selection can change twice before this runs (a guild joined and
        // then switched back), so this also drops stale per-guild state.
        self.state.select_guild(guild_id);
        // Re-poll this commune once it is unselected again, so its badge is
        // fresh rather than the total from before it was opened.
        self.guild_unread_polled.remove(&guild_id);
        self.loaded_guild = Some(guild_id);
        self.requested_history = None;
        self.requested_threads = None;
        self.requested_control = None;
        self.requested_policy = None;
        self.state.members_stale = false;
        self.roles_in_flight = false;
        self.roles_guild = None;

        // Asking for the connection snapshot here counts as this frame's poll,
        // otherwise the poll block below asks for the same snapshot again in
        // the same frame the guild was first loaded.
        self.connection_polled_at = Some(Instant::now());
        self.bridge.send(
            Op::ChannelTree { guild_id },
            RequestTag::ChannelTree(guild_id),
        );
        self.bridge
            .send(Op::ListMembers { guild_id }, RequestTag::Members(guild_id));
        self.bridge
            .send(Op::UnreadCounts { guild_id }, RequestTag::Unread(guild_id));
        self.bridge.send(
            Op::ConnectionState { guild_id },
            RequestTag::Connection(guild_id),
        );
        self.requested_policy = Some(guild_id);
        self.bridge
            .send(Op::Policy { guild_id }, RequestTag::Policy(guild_id));
    }

    fn request_history(&mut self, guild_id: GuildId, channel_id: ChannelId) {
        // Record that this pair has been asked for, so the next request pass
        // does not send the same page again.
        self.requested_history = Some((guild_id, channel_id));
        self.bridge.send(
            Op::HistoryBefore {
                guild_id,
                channel_id,
                cursor: None,
                limit: HISTORY_PAGE,
            },
            RequestTag::HistoryBefore {
                guild_id,
                channel_id,
                cursor: None,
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
        // A channel this account cannot see has no composer and must not
        // announce typing into it.
        if self.state.selected_channel_denied().is_some() {
            return;
        }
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

    /// Network options as typed in the network tab, shared by [ go online ]
    /// and the join dialog so both use the same listen addresses.
    fn network_options(&self) -> NetworkOptionsDto {
        NetworkOptionsDto {
            listen: parse_addresses(&self.state.network_listen),
            dial: parse_addresses(&self.state.network_dial),
            relay: {
                let relay = self.state.network_relay.trim();
                (!relay.is_empty()).then(|| relay.to_string())
            },
            upnp: self.state.network_upnp,
            natpmp: self.state.network_natpmp,
            stun_servers: self
                .state
                .network_stun
                .split([',', ' ', '\n'])
                .map(str::trim)
                .filter(|server| !server.is_empty())
                .take(8)
                .map(str::to_string)
                .collect(),
        }
    }

    /// Refuse the action when a field holds something that is not a
    /// multiaddress. `parse_addresses` drops such a token, and an empty listen
    /// list makes the daemon bind an ephemeral wildcard port, so a typo would
    /// silently listen somewhere the user cannot invite anyone to.
    fn network_address_problem(&self) -> Option<String> {
        address_problem(&self.state.network_listen)
            .or_else(|| address_problem(&self.state.network_dial))
            .or_else(|| single_address_problem(&self.state.network_relay, "relay address"))
            .or_else(|| single_address_problem(&self.state.network_public, "public invite address"))
    }

    /// Take any guild other than `keep` offline, so only one guild node binds
    /// the configured listen port at a time. The window itself shows one guild,
    /// so the daemon never needs two of them networking together here.
    fn take_the_other_guild_offline(&mut self, keep: Option<GuildId>) {
        let Some(online) = self.state.online_guild() else {
            return;
        };
        if Some(online) == keep {
            return;
        }
        self.bridge.send(
            Op::Disconnect { guild_id: online },
            RequestTag::Disconnect(online),
        );
    }

    /// Publish the three call flags after the application has written them.
    /// Before a join there is nothing to publish: the flags are remembered and
    /// sent with `VoiceJoin`.
    fn publish_voice_state(&self, guild_id: GuildId, channel_id: ChannelId) {
        if self.state.voice.channel != Some(channel_id) {
            return;
        }
        let author = self.state.identity.unwrap_or(ovvc_core::AuthorId([0; 32]));
        let previous = self.state.voice.local_state(author);
        let state = self.state.voice.member_state(previous);
        self.bridge.send(
            Op::SetVoiceState {
                guild_id,
                channel_id,
                muted: state.muted,
                deafened: state.deafened,
                push_to_talk: state.push_to_talk,
                speaking: state.speaking,
                video: state.video,
                screen_share: state.screen_share,
            },
            RequestTag::SetVoiceState {
                guild_id,
                channel_id,
            },
        );
    }

    /// Tell the daemon to hang up the local call, then forget it here.
    ///
    /// A guild switch or a reconnect would otherwise leave the daemon holding
    /// a call and an audio service for a guild the window no longer shows.
    fn leave_voice_call(&mut self) {
        let (Some(guild_id), Some(channel_id)) = (self.state.voice.guild, self.state.voice.channel)
        else {
            self.state.voice.clear_call();
            return;
        };
        self.bridge.send(
            Op::VoiceLeave {
                guild_id,
                channel_id,
            },
            RequestTag::VoiceLeave {
                guild_id,
                channel_id,
            },
        );
        self.state.voice.clear_call();
    }

    /// Send one confirmed role write. The capability is checked here as well
    /// as in the editor, so a stale frame or a future caller cannot send an op
    /// an older daemon would refuse as an unknown discriminant.
    fn send_role_write(&mut self, guild_id: GuildId, write: RoleWrite) {
        if !self.state.can_write_roles() {
            self.state.report(
                ErrorClass::User,
                Some("permission"),
                format!("could not write the role: {ROLE_WRITE_MISSING}. nothing was changed."),
            );
            return;
        }
        self.bridge.send(
            Op::RoleWrite { guild_id, write },
            RequestTag::RoleWrite(guild_id),
        );
    }

    fn handle_action(&mut self, action: Action) {
        match action {
            Action::Refresh => {
                self.requested_identity = false;
                self.requested_guilds = false;
                self.requested_status = false;
                self.requested_direct_messages = false;
                self.dm_unread_polled.clear();
                self.guild_unread_polled.clear();
                self.state.control = None;
                self.state.voice.clear_all();
                self.state.connection = None;
                self.state.connect_requested = None;
                self.state.error = None;
                self.state.notice = None;
                self.state.roles = crate::state::RoleState::default();
                self.state.roles.loading = true;
                self.state.threads.clear();
                self.state.thread_message_counts.clear();
                self.state.open_thread = None;
                self.state.open_thread_context = None;
                self.roles_in_flight = false;
                self.roles_guild = None;
                self.requested_threads = None;
                self.connection_polled_at = None;
            }
            Action::SelectGuild(guild_id) => {
                // Clicking the commune already on screen is not a reload; the
                // state layer already treats it as a no-op, and reloading here
                // would reset the history bookkeeping mid-frame.
                if self.state.selected_guild == Some(guild_id)
                    && self.loaded_guild == Some(guild_id)
                {
                    return;
                }
                self.enter_guild(guild_id);
            }
            Action::SelectChannel {
                guild_id,
                channel_id,
            } => {
                // The same channel is already open and its page is on the way
                // or on screen, so the click asks for nothing new.
                if self.state.selected_guild == Some(guild_id)
                    && self.state.selected_channel == Some(channel_id)
                    && self.requested_history == Some((guild_id, channel_id))
                {
                    return;
                }
                self.state.select_channel(Some(channel_id));
            }
            Action::RetryChannelAccess {
                guild_id,
                channel_id,
            } => {
                // Ask again without clearing the refusal. It stays on screen
                // until the reply says it was lifted, so the channel never
                // flashes as empty while the request is in flight.
                self.state.retry_channel_access(channel_id);
                if self.state.selected_guild == Some(guild_id)
                    && self.state.selected_channel == Some(channel_id)
                    && self.requested_history == Some((guild_id, channel_id))
                {
                    self.requested_history = None;
                }
            }
            Action::OpenThread {
                guild_id,
                thread_id,
            } => {
                if self.state.selected_guild != Some(guild_id) {
                    self.enter_guild(guild_id);
                }
                self.state.open_thread(thread_id);
            }
            Action::BeginCreateThread {
                guild_id,
                parent_channel,
                parent_message,
            } => {
                if self.state.selected_guild == Some(guild_id) {
                    self.state.thread_parent = Some((parent_channel, parent_message));
                    self.state.dialog_input.clear();
                    self.state.dialog = crate::state::Dialog::CreateThread;
                }
            }
            Action::CreateThread {
                guild_id,
                parent_channel,
                parent_message,
                name,
            } => {
                let name = name.trim().to_string();
                if name.is_empty() {
                    return;
                }
                self.bridge.send(
                    Op::CreateThread {
                        guild_id,
                        name,
                        parent_message,
                    },
                    RequestTag::CreateThread {
                        guild_id,
                        parent_channel,
                        parent_message,
                    },
                );
            }
            Action::OpenSearchHit {
                guild_id,
                channel_id,
                event_id,
            } => {
                // Search is guild scoped, so this normally cannot differ, but
                // going through the same switch as a guild click keeps the
                // loaded-guild bookkeeping in one shape if it ever can.
                if self.state.selected_guild != Some(guild_id) {
                    self.enter_guild(guild_id);
                }
                self.state.open_search_hit(channel_id, event_id);
            }
            Action::CreateGuild { name } => {
                // The reply selects the new guild, so hang up the old call now
                // rather than leaving its audio service running in the daemon.
                self.leave_voice_call();
                self.bridge
                    .send(Op::CreateGuild { name }, RequestTag::CreateGuild);
            }
            Action::CreateChannelIn {
                guild_id,
                name,
                kind,
                parent,
            } => {
                self.bridge.send(
                    Op::CreateChannelIn {
                        guild_id,
                        name,
                        kind,
                        parent,
                    },
                    RequestTag::CreateChannel(guild_id),
                );
            }
            Action::CreateCategory { guild_id, name } => {
                self.bridge.send(
                    Op::CreateCategory { guild_id, name },
                    RequestTag::CreateCategory(guild_id),
                );
            }
            Action::RenameChannel {
                guild_id,
                channel_id,
                name,
            } => {
                if let Some(channel) = self
                    .state
                    .channels
                    .iter_mut()
                    .find(|channel| channel.id == channel_id)
                {
                    channel.name = name.clone();
                }
                self.state.sort_sidebar();
                self.bridge.send(
                    Op::RenameChannel {
                        guild_id,
                        channel_id,
                        name,
                    },
                    RequestTag::RenameChannel(guild_id),
                );
            }
            Action::MoveChannel {
                guild_id,
                channel_id,
                parent,
            } => {
                if let Some(channel) = self
                    .state
                    .channels
                    .iter_mut()
                    .find(|channel| channel.id == channel_id)
                {
                    channel.parent = parent;
                }
                self.state.sort_sidebar();
                self.bridge.send(
                    Op::MoveChannel {
                        guild_id,
                        channel_id,
                        parent,
                    },
                    RequestTag::MoveChannel(guild_id),
                );
            }
            Action::SetPresence { guild_id, status } => {
                self.state.own_presence = status;
                self.bridge.send(
                    Op::SetPresence { guild_id, status },
                    RequestTag::SetPresence,
                );
            }
            Action::SetDesktopNotifications(enabled) => {
                self.state.notification_settings.desktop = enabled;
                self.bridge.send(
                    Op::SetDesktopNotifications { enabled },
                    RequestTag::SetNotificationSettings,
                );
            }
            Action::SetDoNotDisturb(enabled) => {
                self.state.notification_settings.dnd = enabled;
                self.bridge.send(
                    Op::SetDoNotDisturb { enabled },
                    RequestTag::SetNotificationSettings,
                );
            }
            Action::SetQuietHours(quiet_hours) => {
                self.state.notification_settings.quiet_hours = quiet_hours;
                self.bridge.send(
                    Op::SetQuietHours { quiet_hours },
                    RequestTag::SetNotificationSettings,
                );
            }
            Action::RefreshNotificationSettings => {
                self.bridge
                    .send(Op::NotificationSettings, RequestTag::NotificationSettings);
            }
            Action::SetChannelMuted { channel_id, muted } => {
                self.state.set_channel_muted(channel_id, muted);
                self.bridge.send(
                    Op::SetChannelMuted { channel_id, muted },
                    RequestTag::SetNotificationSettings,
                );
            }
            Action::FinishWizard => {
                self.state.wizard_done = true;
                self.state.wizard_step = None;
                self.state.screen = crate::state::ScreenView::Chat;
                let name = self.state.wizard_name.trim().to_string();
                if !name.is_empty() {
                    self.state.display_name = name.clone();
                    self.pending_display_name = Some(name);
                }
                // Step 02 collects a bio and pronouns; publish them once the
                // first commune and the self profile exist.
                let about = self.state.wizard_bio.trim().to_string();
                if !about.is_empty() {
                    // Pronouns are not offered in this window. A first-run
                    // profile has none to preserve.
                    self.pending_profile = Some((about, String::new()));
                }
                match self.state.wizard_commune {
                    WizardCommune::Create => {
                        let commune = self.state.wizard_commune_name.trim().to_string();
                        if !commune.is_empty() {
                            // The first commune is created here rather than
                            // left for the person to find. Once the reply
                            // selects it, sync_requests brings it online on the
                            // configured listen address and opens the invite.
                            self.first_run_invite = true;
                            self.first_run_connect_sent = false;
                            self.first_run_invite_sent = false;
                            self.bridge
                                .send(Op::CreateGuild { name: commune }, RequestTag::CreateGuild);
                        }
                    }
                    WizardCommune::Join => {
                        let code = self.state.wizard_join_code.trim().to_string();
                        if !code.is_empty() {
                            if let Some(problem) = self.network_address_problem() {
                                self.state
                                    .report(ErrorClass::User, Some("connect"), problem);
                            } else {
                                self.leave_voice_call();
                                self.take_the_other_guild_offline(None);
                                self.bridge.send(
                                    Op::JoinGuild {
                                        invite: code,
                                        options: self.network_options(),
                                    },
                                    RequestTag::JoinGuild,
                                );
                            }
                        }
                    }
                }
                mark_wizard_seen();
            }
            Action::CancelSetup => {
                // Cancel leaves every draft untouched. It only records that the
                // flow was shown, so a launch does not reopen it.
                self.state.wizard_done = true;
                self.state.wizard_step = None;
                self.state.screen = crate::state::ScreenView::Chat;
                mark_wizard_seen();
            }
            Action::SetDetailLevel(level) => {
                self.state.detail_level = level;
                // A read-only config directory must not stop the level from
                // changing for this session.
                if let Err(error) = level.save() {
                    eprintln!("ovvc-gui: could not save the detail level: {error}");
                }
            }
            Action::SetStreamerMode(on) => {
                self.state.streamer_mode = on;
                if let Err(error) = ovvc_frontend::save_streamer_mode(on) {
                    eprintln!("ovvc-gui: could not save streamer mode: {error}");
                }
            }
            Action::SetReducedMotion(on) => {
                self.state.reduced_motion = on;
                if let Err(error) = ovvc_frontend::ReducedMotion::from_bool(on).save() {
                    eprintln!("ovvc-gui: could not save reduced motion: {error}");
                }
            }
            Action::SetMotionLevel(level) => {
                self.state.motion_level = level;
                if let Err(error) = level.save() {
                    eprintln!("ovvc-gui: could not save the animation level: {error}");
                }
            }
            Action::SetTextScale(scale) => {
                self.state.text_scale = scale;
                if let Err(error) = scale.save() {
                    eprintln!("ovvc-gui: could not save the text scale: {error}");
                }
            }
            Action::SetIncreasedContrast(on) => {
                self.state.increased_contrast = on;
                if let Err(error) = ovvc_frontend::IncreasedContrast::from_bool(on).save() {
                    eprintln!("ovvc-gui: could not save increased contrast: {error}");
                }
            }
            Action::SetDensity(density) => {
                self.state.density = density;
                if let Err(error) = density.save() {
                    eprintln!("ovvc-gui: could not save the row density: {error}");
                }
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
            Action::SendRichMessage {
                guild_id,
                channel_id,
                body,
                reply_to,
                mentions,
                attachments,
            } => {
                // The send id and the in-flight copy belong to the application,
                // not the composer, so every constructor of this action gets
                // the same bookkeeping and two sends cannot clear each other's
                // chips.
                let send_id = self.state.next_send_id;
                self.state.next_send_id = self.state.next_send_id.wrapping_add(1);
                self.state
                    .pending_attachments
                    .insert(send_id, attachments.clone());
                self.bridge.send_rich(
                    guild_id,
                    channel_id,
                    body,
                    reply_to,
                    mentions,
                    attachments,
                    send_id,
                );
            }
            Action::StageAttachment { path } => {
                self.bridge.stage_attachment(path);
            }
            Action::ClearStagedAttachment { index } => {
                if index < self.state.staged_attachments.len() {
                    self.state.staged_attachments.remove(index);
                }
            }
            Action::OpenAttachment {
                guild_id,
                attachment,
            } => {
                self.state.notice = Some(format!("fetching {}...", attachment.name));
                self.bridge.save_attachment(guild_id, attachment);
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
            Action::Search { guild_id, query } => {
                self.state.searching = true;
                self.state.searched_query = Some(query.clone());
                self.bridge.send(
                    Op::Search {
                        guild_id,
                        query,
                        limit: 50,
                    },
                    RequestTag::Search(guild_id),
                );
            }
            Action::LoadOlder {
                guild_id,
                channel_id,
            } => {
                if self.state.history_loading || !self.state.history_more {
                    return;
                }
                let Some(cursor) = self.state.history_oldest else {
                    return;
                };
                self.state.history_loading = true;
                self.bridge.send(
                    Op::HistoryBefore {
                        guild_id,
                        channel_id,
                        cursor: Some(cursor),
                        limit: HISTORY_PAGE,
                    },
                    RequestTag::HistoryBefore {
                        guild_id,
                        channel_id,
                        cursor: Some(cursor),
                    },
                );
            }
            Action::VoiceJoin {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
            } => {
                // The daemon's voice sessions are per channel, so joining a
                // second channel would leave the first call running with its
                // own audio service. Hang up first when the selection moved.
                if let Some(previous) = self.state.voice.channel
                    && previous != channel_id
                {
                    let previous_guild = self.state.voice.guild.unwrap_or(guild_id);
                    self.bridge.send(
                        Op::VoiceLeave {
                            guild_id: previous_guild,
                            channel_id: previous,
                        },
                        RequestTag::VoiceLeave {
                            guild_id: previous_guild,
                            channel_id: previous,
                        },
                    );
                    self.state.voice.clear_call();
                }
                // A direct call is a call too; only one audio service runs.
                if let (Some(dm_guild), Some(dm_channel)) =
                    (self.state.dm.selected, self.state.dm.call_channel)
                {
                    self.bridge.send(
                        Op::VoiceLeave {
                            guild_id: dm_guild,
                            channel_id: dm_channel,
                        },
                        RequestTag::DmVoiceLeave {
                            guild_id: dm_guild,
                            channel_id: dm_channel,
                        },
                    );
                    self.state.dm.call_voice = None;
                    self.state.dm.call_channel = None;
                }
                self.state.voice.muted = muted;
                self.state.voice.deafened = deafened;
                self.state.voice.push_to_talk = push_to_talk;
                self.bridge.send(
                    Op::VoiceJoin {
                        guild_id,
                        channel_id,
                        muted,
                        deafened,
                        push_to_talk,
                    },
                    RequestTag::VoiceJoin {
                        guild_id,
                        channel_id,
                    },
                );
            }
            Action::VoiceLeave {
                guild_id,
                channel_id,
            } => {
                self.bridge.send(
                    Op::VoiceLeave {
                        guild_id,
                        channel_id,
                    },
                    RequestTag::VoiceLeave {
                        guild_id,
                        channel_id,
                    },
                );
            }
            Action::SetVoiceState {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
            } => {
                self.state.voice.muted = muted;
                self.state.voice.deafened = deafened;
                self.state.voice.push_to_talk = push_to_talk;
                self.publish_voice_state(guild_id, channel_id);
            }
            Action::ToggleVideo {
                guild_id,
                channel_id,
                source,
                on,
            } => {
                let tag = RequestTag::Video {
                    guild_id,
                    channel_id,
                    source,
                    on,
                };
                // The encoder and the clamped mode are only known once the
                // capture starts; read them again on the next voice frame.
                self.state.video_status_stale = true;
                if on {
                    self.bridge.send(
                        Op::StartVideo {
                            guild_id,
                            channel_id,
                            source,
                        },
                        tag,
                    );
                } else {
                    self.bridge.send(
                        Op::StopVideo {
                            guild_id,
                            channel_id,
                        },
                        tag,
                    );
                }
            }
            Action::SetPushToTalk(push_to_talk) => {
                self.state.voice.push_to_talk = push_to_talk;
                if let (Some(guild_id), Some(channel_id)) =
                    (self.state.voice.guild, self.state.voice.channel)
                {
                    self.publish_voice_state(guild_id, channel_id);
                }
            }
            Action::SetOutputVolume(volume) => {
                let volume = volume.min(200);
                self.state.voice.output_volume_percent = volume;
                if let (Some(guild_id), Some(channel_id)) =
                    (self.state.voice.guild, self.state.voice.channel)
                {
                    self.bridge.send(
                        Op::SetOutputVolume {
                            guild_id,
                            channel_id,
                            volume_percent: volume,
                        },
                        RequestTag::Other,
                    );
                }
            }
            Action::SetUserVolume {
                author,
                volume_percent,
            } => {
                let volume_percent = volume_percent.min(200);
                self.state.voice.user_volumes.insert(author, volume_percent);
                if let (Some(guild_id), Some(channel_id)) =
                    (self.state.voice.guild, self.state.voice.channel)
                {
                    self.bridge.send(
                        Op::SetUserVolume {
                            guild_id,
                            channel_id,
                            author,
                            volume_percent,
                        },
                        RequestTag::Other,
                    );
                }
            }
            Action::SetVoiceInput(settings) => {
                self.state.voice.input = settings.clone();
                // The roster keeps the older two-state flag in step with the
                // mode, so a 0.4 peer still knows when this member is on PTT.
                self.state.voice.push_to_talk =
                    settings.mode == ovvc_ipc::VoiceInputMode::PushToTalk;
                self.bridge
                    .send(Op::SetVoiceInput { settings }, RequestTag::VoiceInput);
                if let (Some(guild_id), Some(channel_id)) =
                    (self.state.voice.guild, self.state.voice.channel)
                {
                    self.publish_voice_state(guild_id, channel_id);
                }
            }
            Action::SetMicTest(enabled) => {
                self.state.voice.mic_test = enabled;
                if let (Some(guild_id), Some(channel_id)) =
                    (self.state.voice.guild, self.state.voice.channel)
                {
                    self.bridge.send(
                        Op::SetMicTest {
                            guild_id,
                            channel_id,
                            enabled,
                        },
                        RequestTag::Other,
                    );
                }
            }
            Action::SetAudioDevices {
                capture_device,
                playback_device,
            } => {
                self.bridge.send(
                    Op::SetAudioDevices {
                        capture_device,
                        playback_device,
                    },
                    RequestTag::AudioDevices,
                );
            }
            Action::SetSocialSettings(settings) => {
                self.state.social = settings.clone();
                self.bridge.send(
                    Op::SetSocialSettings { settings },
                    RequestTag::SetSocialSettings,
                );
            }
            Action::RefreshSocial => {
                self.state.social_stale = true;
                self.state.friends_stale = true;
            }
            Action::SendFriendRequest { guild_id, peer } => {
                self.bridge.send(
                    Op::SendFriendRequest { guild_id, peer },
                    RequestTag::FriendWrite,
                );
            }
            Action::RespondFriendRequest {
                guild_id,
                peer,
                accepted,
            } => {
                self.bridge.send(
                    Op::RespondFriendRequest {
                        guild_id,
                        peer,
                        accepted,
                    },
                    RequestTag::FriendWrite,
                );
            }
            Action::LeaveGuild { guild_id } => {
                self.bridge.send(
                    Op::LeaveGuild { guild_id },
                    RequestTag::LeaveGuild { guild_id },
                );
            }
            Action::DeleteGuild { guild_id } => {
                self.bridge.send(
                    Op::DeleteGuild { guild_id },
                    RequestTag::DeleteGuild { guild_id },
                );
            }
            Action::SetPeerBlocked { peer, blocked } => {
                let op = if blocked {
                    Op::BlockPeer { peer }
                } else {
                    Op::UnblockPeer { peer }
                };
                self.bridge.send(op, RequestTag::PeerBlock);
            }
            Action::SetVideoOptions(options) => {
                self.state.video_options = Some(options.clone());
                self.bridge
                    .send(Op::SetVideoOptions { options }, RequestTag::VideoOptions);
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
            Action::OpenProfile { guild_id, author } => {
                self.state.open_profile(guild_id, author);
            }
            Action::EditProfile { guild_id, author } => {
                self.state.open_profile(guild_id, author);
                // The request is sent from the next frame because the profile
                // is stale; the reply then enters edit mode with the about
                // field already focused by the dialog.
                self.state.profile_edit_on_load = true;
            }
            Action::SaveProfile {
                guild_id,
                about,
                pronouns,
                links,
                avatar,
            } => {
                self.state.profile_saving = true;
                self.bridge.send(
                    Op::SetProfile {
                        guild_id,
                        about,
                        pronouns,
                        links,
                        avatar,
                    },
                    RequestTag::SetProfile,
                );
            }
            Action::LoadAttachmentPreview { guild_id, hash } => {
                if self.state.attachment_preview_fetching.insert(hash) {
                    self.bridge.send(
                        Op::FetchBlob { guild_id, hash },
                        RequestTag::AttachmentPreview { hash },
                    );
                }
            }
            Action::PickAttachment => {
                if let Some(path) = self.pick_file(false) {
                    self.handle_action(Action::StageAttachment { path });
                }
            }
            Action::PickAvatar => {
                if let Some(path) = self.pick_file(true) {
                    self.handle_action(Action::SetAvatar { path });
                }
            }
            Action::SetAvatar { path } => {
                let bytes = match std::fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(error) => {
                        self.state.report(
                            ErrorClass::Operational,
                            Some("attachment"),
                            format!("could not read the avatar: {error}"),
                        );
                        return;
                    }
                };
                if bytes.len() > 2 * 1024 * 1024 {
                    self.state.report(
                        ErrorClass::User,
                        Some("profile"),
                        "the avatar image must be at most 2 MiB",
                    );
                    return;
                }
                let image = match image::load_from_memory(&bytes) {
                    Ok(image) => image,
                    Err(_) => {
                        self.state.report(
                            ErrorClass::User,
                            Some("profile"),
                            "the avatar must be a PNG, JPEG or WebP image",
                        );
                        return;
                    }
                };
                if image.width() > 2048 || image.height() > 2048 {
                    self.state.report(
                        ErrorClass::User,
                        Some("profile"),
                        "the avatar must be at most 2048 pixels",
                    );
                    return;
                }
                let hash = ovvc_core::hash_bytes(&bytes);
                self.state.avatar_bytes.insert(hash, bytes.clone());
                if let Some(identity) = self.state.identity {
                    self.state.avatar_hashes.insert(identity, hash);
                }
                let profile = self.state.self_profile.clone();
                let about = profile
                    .as_ref()
                    .map(|p| p.about.clone())
                    .unwrap_or_default();
                let pronouns = profile
                    .as_ref()
                    .map(|p| p.pronouns.clone())
                    .unwrap_or_default();
                let links = profile
                    .as_ref()
                    .map(|p| p.links.clone())
                    .unwrap_or_default();
                if let Some(guild_id) = self.state.selected_guild
                    && self.state.self_profile.is_some()
                {
                    self.avatar_uploading = true;
                    self.bridge.send(
                        Op::PutBlob { bytes },
                        RequestTag::AvatarUpload {
                            guild_id,
                            hash,
                            about,
                            pronouns,
                            links,
                        },
                    );
                } else {
                    // The profile read that preserves the other fields has not
                    // answered yet. Keep the image and publish it from the
                    // request pass once the profile is known.
                    self.state.pending_avatar = Some((hash, bytes));
                }
            }
            Action::ClearAvatar { guild_id } => {
                let profile = self.state.self_profile.clone();
                self.bridge.send(
                    Op::SetProfile {
                        guild_id,
                        about: profile
                            .as_ref()
                            .map(|p| p.about.clone())
                            .unwrap_or_default(),
                        pronouns: profile
                            .as_ref()
                            .map(|p| p.pronouns.clone())
                            .unwrap_or_default(),
                        links: profile
                            .as_ref()
                            .map(|p| p.links.clone())
                            .unwrap_or_default(),
                        avatar: None,
                    },
                    RequestTag::SetProfile,
                );
                if let Some(identity) = self.state.identity {
                    self.state.avatar_hashes.remove(&identity);
                }
            }
            Action::OpenDirectMessage { context, peer } => {
                self.state.dm_opening = Some(peer);
                self.bridge.send(
                    Op::OpenDirectMessage { context, peer },
                    RequestTag::OpenDirectMessage { peer },
                );
            }
            Action::OpenDmWindow => {
                self.state.dm.open_window();
                self.bridge
                    .send(Op::ListDirectMessages, RequestTag::DmConversations);
            }
            Action::DetachDmWindow => self.state.dm.detach(),
            Action::ReattachDmWindow => self.state.dm.reattach(),
            Action::CloseDmWindow => self.state.dm.close_window(),
            Action::SelectDm { guild_id } => {
                // Switching conversation while in a direct call would hide the
                // leave control while the daemon kept the call running.
                if let (Some(previous), Some(channel_id)) =
                    (self.state.dm.selected, self.state.dm.call_channel)
                    && previous != guild_id
                {
                    self.bridge.send(
                        Op::VoiceLeave {
                            guild_id: previous,
                            channel_id,
                        },
                        RequestTag::DmVoiceLeave {
                            guild_id: previous,
                            channel_id,
                        },
                    );
                }
                self.state.dm.select(guild_id);
                self.bridge.send(
                    Op::ChannelTree { guild_id },
                    RequestTag::ChannelTree(guild_id),
                );
            }
            Action::ToggleDmSearch => self.state.dm.search_open = !self.state.dm.search_open,
            Action::SearchDm { guild_id, query } => {
                self.state.dm.searching = true;
                self.state.dm.searched_query = Some(query.clone());
                self.bridge.send(
                    Op::Search {
                        guild_id,
                        query,
                        limit: 50,
                    },
                    RequestTag::DmSearch { guild_id },
                );
            }
            Action::OpenDmSearchHit { event_id } => {
                let Some(channel_id) = self
                    .state
                    .dm
                    .search_hits
                    .iter()
                    .find(|hit| hit.event.id().ok() == Some(event_id))
                    .map(|hit| hit.channel_id)
                else {
                    return;
                };
                self.state.dm.search_open = false;
                self.state.dm.jump_to = Some(event_id);
                if self.state.dm.channel != Some(channel_id) {
                    self.state.dm.channel = Some(channel_id);
                    self.state.dm.loaded_channel = None;
                    self.state.dm.history_loading = false;
                }
            }
            Action::StartDmCall { guild_id } => {
                // Only one call at a time: hang up a commune call first.
                if let (Some(previous_guild), Some(previous_channel)) =
                    (self.state.voice.guild, self.state.voice.channel)
                {
                    self.bridge.send(
                        Op::VoiceLeave {
                            guild_id: previous_guild,
                            channel_id: previous_channel,
                        },
                        RequestTag::VoiceLeave {
                            guild_id: previous_guild,
                            channel_id: previous_channel,
                        },
                    );
                    self.state.voice.clear_call();
                }
                self.state.dm.call_code = None;
                self.bridge.send(
                    Op::StartDmCall { guild_id },
                    RequestTag::DmCall { guild_id },
                );
            }
            Action::DmVoiceJoin {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
            } => {
                // Only one call at a time: hang up a commune call first.
                if let (Some(previous_guild), Some(previous_channel)) =
                    (self.state.voice.guild, self.state.voice.channel)
                {
                    self.bridge.send(
                        Op::VoiceLeave {
                            guild_id: previous_guild,
                            channel_id: previous_channel,
                        },
                        RequestTag::VoiceLeave {
                            guild_id: previous_guild,
                            channel_id: previous_channel,
                        },
                    );
                    self.state.voice.clear_call();
                }
                self.state.voice.muted = muted;
                self.state.voice.deafened = deafened;
                self.state.voice.push_to_talk = push_to_talk;
                self.bridge.send(
                    Op::VoiceJoin {
                        guild_id,
                        channel_id,
                        muted,
                        deafened,
                        push_to_talk,
                    },
                    RequestTag::DmVoiceJoin {
                        guild_id,
                        channel_id,
                    },
                );
            }
            Action::DmVoiceLeave {
                guild_id,
                channel_id,
            } => {
                self.bridge.send(
                    Op::VoiceLeave {
                        guild_id,
                        channel_id,
                    },
                    RequestTag::DmVoiceLeave {
                        guild_id,
                        channel_id,
                    },
                );
            }
            Action::DmSetVoiceState {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
            } => {
                self.state.voice.muted = muted;
                self.state.voice.deafened = deafened;
                self.state.voice.push_to_talk = push_to_talk;
                self.bridge.send(
                    Op::SetVoiceState {
                        guild_id,
                        channel_id,
                        muted,
                        deafened,
                        push_to_talk,
                        speaking: false,
                        video: false,
                        screen_share: false,
                    },
                    RequestTag::DmVoiceState {
                        guild_id,
                        channel_id,
                    },
                );
            }
            Action::OpenDmConversation { peer } => {
                let context = self.state.dm.selected.or(self.state.selected_guild);
                match context {
                    Some(context) => self.bridge.send(
                        Op::OpenDirectMessage { context, peer },
                        RequestTag::DmOpen { peer },
                    ),
                    None => {
                        self.state.report(
                            ErrorClass::User,
                            Some("dm"),
                            "open a commune before starting a direct message",
                        );
                    }
                }
            }
            Action::SendDmMessage {
                guild_id,
                channel_id,
                body,
            } => {
                let body = body.trim().to_string();
                if !body.is_empty() {
                    self.bridge.send(
                        Op::PostMessage {
                            guild_id,
                            channel_id,
                            body,
                        },
                        RequestTag::DmSend,
                    );
                }
            }
            Action::CreateInvite { guild_id } => {
                let addresses = self.state.invite_addresses();
                if addresses.is_empty() {
                    // An invite with no peers decodes on the other machine and
                    // then fails to join, so it is better to say so here.
                    self.state.report(
                        ErrorClass::Operational,
                        Some("invite"),
                        "no dialable address yet: take the commune online before creating an invite",
                    );
                    return;
                }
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
                // Joining dials the invite and listens on the network tab's
                // addresses so the new member is reachable for the first sync.
                // The daemon does not reconnect guilds at startup, so this is
                // about the join itself, not about a later restart.
                if let Some(problem) = self.network_address_problem() {
                    self.state
                        .report(ErrorClass::User, Some("connect"), problem);
                    return;
                }
                self.leave_voice_call();
                self.take_the_other_guild_offline(None);
                self.bridge.send(
                    Op::JoinGuild {
                        invite: code,
                        options: self.network_options(),
                    },
                    RequestTag::JoinGuild,
                );
            }
            Action::Connect { guild_id } => {
                if let Some(problem) = self.network_address_problem() {
                    self.state
                        .report(ErrorClass::User, Some("connect"), problem);
                    return;
                }
                // One guild at a time: two nodes on the same listen port use
                // SO_REUSEPORT and steal each other's connections, so the
                // guild that is online goes offline before the new one binds.
                self.take_the_other_guild_offline(Some(guild_id));
                self.state.connect_requested = Some(guild_id);
                self.bridge.send(
                    Op::Connect {
                        guild_id,
                        options: self.network_options(),
                    },
                    RequestTag::Connect(guild_id),
                );
            }
            Action::Disconnect { guild_id } => {
                self.bridge.send(
                    Op::Disconnect { guild_id },
                    RequestTag::Disconnect(guild_id),
                );
            }
            Action::RefreshRoles { guild_id } => {
                if self.state.selected_guild == Some(guild_id) {
                    self.state.roles = crate::state::RoleState::default();
                    self.state.roles.loading = true;
                    self.roles_in_flight = false;
                    self.roles_guild = None;
                }
            }
            Action::CreateRole {
                guild_id,
                name,
                colour,
                position,
                permissions,
            } => {
                // `hoist` is not in `RoleWrite::Create`; the daemon writes
                // `hoist: false` and `Update` preserves the stored value.
                self.send_role_write(
                    guild_id,
                    RoleWrite::Create {
                        name,
                        colour,
                        position,
                        permissions,
                    },
                );
            }
            Action::UpdateRole {
                guild_id,
                role_id,
                name,
                colour,
                position,
                permissions,
            } => {
                self.send_role_write(
                    guild_id,
                    RoleWrite::Update {
                        role_id,
                        name,
                        colour,
                        position,
                        permissions,
                    },
                );
            }
            Action::DeleteRole { guild_id, role_id } => {
                self.send_role_write(guild_id, RoleWrite::Delete { role_id });
            }
            Action::AssignRole {
                guild_id,
                role_id,
                target,
            } => {
                self.send_role_write(guild_id, RoleWrite::Assign { role_id, target });
            }
            Action::RevokeRole {
                guild_id,
                role_id,
                target,
            } => {
                self.send_role_write(guild_id, RoleWrite::Revoke { role_id, target });
            }
            Action::SetRoleOverride {
                guild_id,
                role_id,
                target,
                allow,
                deny,
            } => {
                self.send_role_write(
                    guild_id,
                    RoleWrite::OverrideSet {
                        role_id,
                        target_channel: target,
                        allow,
                        deny,
                    },
                );
            }
            Action::ClearRoleOverride {
                guild_id,
                role_id,
                target,
            } => {
                self.send_role_write(
                    guild_id,
                    RoleWrite::OverrideClear {
                        role_id,
                        target_channel: target,
                    },
                );
            }
            Action::ShutdownDaemon => {
                self.bridge.send(Op::ShutdownDaemon, RequestTag::Shutdown);
            }
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.frame(ui);
        self.draw_dm_window(ui);
        self.capture_screenshot(ui);
        if self.state.connected {
            // Events wake the UI immediately; this keeps relative timestamps
            // and typing deadlines moving while the window is otherwise idle.
            ui.ctx().request_repaint_after(Duration::from_millis(500));
        }
    }
}

/// Where the GUI remembers that the getting-started window has been shown.
fn wizard_marker_path() -> Option<PathBuf> {
    directories::ProjectDirs::from("org", "ovvc", "ovvc")
        .map(|dirs| dirs.config_dir().join("onboarding-seen"))
}

fn wizard_seen() -> bool {
    wizard_marker_path().is_some_and(|path| path.exists())
}

/// Write the marker, failing soft: a read-only config directory should not
/// stop the user from finishing onboarding.
fn mark_wizard_seen() {
    let Some(path) = wizard_marker_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(error) = std::fs::write(&path, b"1\n") {
        eprintln!("ovvc-gui: could not record onboarding state: {error}");
    }
}

/// A relay or public address is one address, unlike the listen and dial lists.
/// An accidental second token would otherwise be dropped and the daemon would
/// run with a different address than the field shows.
fn single_address_problem(text: &str, label: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.split_whitespace().count() > 1 {
        return Some(format!("{label}: enter one multiaddress, not a list"));
    }
    address_problem(trimmed).map(|problem| format!("{label}: {problem}"))
}

fn save_png(image: &egui::ColorImage, path: &std::path::Path) -> Result<(), String> {
    let width = u32::try_from(image.width()).map_err(|_| "image is too wide".to_string())?;
    let height = u32::try_from(image.height()).map_err(|_| "image is too tall".to_string())?;
    let pixels = image.pixels();
    let mut bytes = Vec::with_capacity(pixels.len() * 4);
    for pixel in pixels {
        bytes.extend_from_slice(&pixel.to_array());
    }
    image::save_buffer(path, &bytes, width, height, image::ColorType::Rgba8)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod role_write_tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    use ovvc_core::{
        ChannelId, EventBody, EventKind, GuildMeta, Identity, Permission, RoleId, SignedEvent,
    };
    use ovvc_ipc::{CAP_ROLE_WRITE, DaemonEvent, IpcError};

    /// A backend that records the ops the app sends and answers a role write
    /// with one prepared reply. The live event is queued separately, the way
    /// the daemon's broadcast reaches the window.
    #[derive(Clone, Default)]
    struct RecordingBackend {
        ops: Rc<RefCell<Vec<Op>>>,
        outbox: Rc<RefCell<VecDeque<Message>>>,
        reply: Rc<RefCell<Option<Result<Reply, IpcError>>>>,
    }

    impl RecordingBackend {
        fn replying(result: Result<Reply, IpcError>) -> Self {
            let backend = Self::default();
            *backend.reply.borrow_mut() = Some(result);
            backend
        }

        fn queue_event(&self, guild_id: GuildId, event: SignedEvent) {
            self.outbox
                .borrow_mut()
                .push_back(Message::Event(DaemonEvent::Event {
                    guild_id,
                    event,
                    local: true,
                }));
        }

        fn ops(&self) -> Vec<Op> {
            self.ops.borrow().clone()
        }

        fn take_messages(&self) -> Vec<Message> {
            self.outbox.borrow_mut().drain(..).collect()
        }
    }

    impl Backend for RecordingBackend {
        fn send(&self, op: Op, tag: RequestTag) {
            self.ops.borrow_mut().push(op);
            if matches!(tag, RequestTag::RoleWrite(_))
                && let Some(result) = self.reply.borrow_mut().take()
            {
                self.outbox
                    .borrow_mut()
                    .push_back(Message::Reply { tag, result });
            }
        }

        fn stage_attachment(&self, _path: PathBuf) {}
        fn send_rich(
            &self,
            _guild_id: GuildId,
            _channel_id: ChannelId,
            _body: String,
            _reply_to: Option<EventId>,
            _mentions: Vec<AuthorId>,
            _attachments: Vec<StagedAttachment>,
            _send_id: u64,
        ) {
        }
        fn save_attachment(&self, _guild_id: GuildId, _attachment: Attachment) {}
        fn poll(&mut self) -> Vec<Message> {
            self.take_messages()
        }
    }

    fn identity() -> Identity {
        Identity::from_seed([7u8; 32])
    }

    fn guild() -> GuildId {
        GuildId([1; 32])
    }

    fn role_state() -> AppState {
        let mut state = AppState::new();
        let me = identity();
        state.identity = Some(me.author_id());
        state.selected_guild = Some(guild());
        state.guilds.push(GuildMeta {
            id: guild(),
            name: "Test".to_string(),
            founder: me.author_id(),
            created_at: 1,
        });
        state.capabilities.push(CAP_ROLE_WRITE.to_string());
        state
    }

    fn created_event(role_id: RoleId, name: &str) -> SignedEvent {
        let me = identity();
        me.sign_body(EventBody {
            version: 2,
            guild_id: guild(),
            channel_id: None,
            author: me.author_id(),
            seq: 1,
            lamport: 1,
            timestamp: 1_700_000_000,
            prev: None,
            kind: EventKind::RoleCreated {
                role_id,
                name: name.to_string(),
                colour: 0x00_11_22,
                position: 3,
                permissions: Permission::MANAGE_ROLES,
                hoist: false,
            },
        })
        .expect("sign role event")
    }

    /// The capability gate is enforced in the dispatcher too, not only in the
    /// painted controls: no op is sent and the refusal is classed.
    #[test]
    fn the_dispatcher_refuses_a_role_write_without_the_capability() {
        let backend = RecordingBackend::default();
        let mut state = role_state();
        state.capabilities.clear();
        let mut app = App::with_backend(state, Box::new(backend.clone()));

        app.handle_action(Action::CreateRole {
            guild_id: guild(),
            name: "moderator".to_string(),
            colour: 0,
            position: 1,
            permissions: 0,
        });
        assert!(backend.ops().is_empty(), "no op may be sent");
        assert!(
            app.state
                .error
                .as_deref()
                .is_some_and(|error| error.contains("cannot save roles")
                    && error.contains("nothing was changed")),
            "{:?}",
            app.state.error
        );
        assert_eq!(app.state.error_class, Some(ErrorClass::User));
    }

    /// A successful write must reach `Op::RoleWrite`, leave the read model
    /// untouched until the daemon answers, and fold the confirmed event from
    /// the live stream (not optimistically at the action site).
    #[test]
    fn a_successful_role_write_folds_the_confirmed_event() {
        let role_id = RoleId([9; 16]);
        let event = created_event(role_id, "moderator");
        let backend = RecordingBackend::replying(Ok(Reply::Event(event.clone())));
        backend.queue_event(guild(), event);
        let mut app = App::with_backend(role_state(), Box::new(backend.clone()));

        app.handle_action(Action::CreateRole {
            guild_id: guild(),
            name: "moderator".to_string(),
            colour: 0x00_11_22,
            position: 3,
            permissions: Permission::MANAGE_ROLES,
        });

        let ops = backend.ops();
        assert!(
            matches!(
                ops.first(),
                Some(Op::RoleWrite {
                    write: RoleWrite::Create { name, .. },
                    ..
                }) if name == "moderator"
            ),
            "the create must use the real op: {ops:?}"
        );
        assert!(
            app.state.roles.roles.is_empty(),
            "the action must not mutate the role list before the daemon confirms"
        );

        for message in backend.take_messages() {
            app.state.apply_message(message);
        }
        assert!(
            app.state
                .roles
                .roles
                .iter()
                .any(|role| role.name == "moderator"),
            "the confirmed event on the live stream must fold into the role list"
        );
        assert!(app.state.error.is_none(), "{:?}", app.state.error);
    }

    /// A daemon refusal keeps the existing alert strip and the old rows. It
    /// must never look like a silent toggle.
    #[test]
    fn a_refused_role_write_surfaces_the_error_and_changes_nothing() {
        let backend =
            RecordingBackend::replying(Err(IpcError::invalid("permission denied: manage roles")));
        let mut app = App::with_backend(role_state(), Box::new(backend.clone()));

        app.handle_action(Action::UpdateRole {
            guild_id: guild(),
            role_id: RoleId([2; 16]),
            name: "renamed".to_string(),
            colour: 0,
            position: 1,
            permissions: 0,
        });
        for message in backend.take_messages() {
            app.state.apply_message(message);
        }
        assert!(
            app.state
                .error
                .as_deref()
                .is_some_and(|error| error.contains("permission denied: manage roles")),
            "the refusal must keep its classed text: {:?}",
            app.state.error
        );
        assert!(
            app.state.roles.roles.is_empty(),
            "a refused write must not mutate the folded role state"
        );
    }

    /// Clearing an override answers `Reply::Unit`; the app must consume it
    /// without expecting an event in the reply and without inventing rows.
    #[test]
    fn an_override_clear_sends_the_clear_and_accepts_a_unit_reply() {
        let backend = RecordingBackend::replying(Ok(Reply::Unit));
        let mut app = App::with_backend(role_state(), Box::new(backend.clone()));

        app.handle_action(Action::ClearRoleOverride {
            guild_id: guild(),
            role_id: RoleId([3; 16]),
            target: ChannelId([4; 16]),
        });
        let ops = backend.ops();
        assert!(
            matches!(
                ops.first(),
                Some(Op::RoleWrite {
                    write: RoleWrite::OverrideClear { role_id, target_channel },
                    ..
                }) if *role_id == RoleId([3; 16]) && *target_channel == ChannelId([4; 16])
            ),
            "the clear must use OverrideClear: {ops:?}"
        );

        for message in backend.take_messages() {
            app.state.apply_message(message);
        }
        assert!(
            app.state.error.is_none(),
            "a Unit reply is the accepted acknowledgement: {:?}",
            app.state.error
        );
        assert!(
            app.state.roles.overrides.is_empty(),
            "the reply must not fabricate an override row"
        );
    }
}
