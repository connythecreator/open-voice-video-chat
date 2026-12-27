//! The startup gate behind the borderless load surface.
//!
//! The window does not show the chat until settings, plugin policy, the active
//! commune and the direct conversations have settled. This module owns that
//! state machine and its log; `startup_ui` draws it and `app` wires the daemon
//! replies in. It is deliberately free of egui types so the transitions can be
//! tested without a window.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use ovvc_core::GuildId;
use ovvc_core::diagnostic::ErrorClass;
use ovvc_ipc::{ErrorKind, Reply};

use crate::state::{Message, RequestTag};

/// How long an active stage may take before the surface says it is slow and
/// offers cancel, open offline and details.
pub const SLOW_AFTER: Duration = Duration::from_secs(6);

/// How long an active stage may take before it fails as an operational
/// condition. Twelve seconds matches the sample copy and leaves the daemon's
/// own ten-second connect deadline room to answer first.
pub const TIMEOUT: Duration = Duration::from_secs(12);

/// How long the completed load surface stays on screen before the main window
/// opens. The hold lets the last stage settle visually instead of flashing a
/// four-out-of-four frame for a single paint.
pub const HOLD: Duration = Duration::from_secs(1);

/// The four startup stages, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stage {
    Settings,
    Plugins,
    Commune,
    Dms,
}

impl Stage {
    /// The four rows the shipped loader frame names. A data-layout upgrade is
    /// not a row of its own: the board shows four stages, so the upgrade is
    /// reported in the subtitle and the log while the commune row is active.
    pub const ALL: [Stage; 4] = [Stage::Settings, Stage::Plugins, Stage::Commune, Stage::Dms];

    pub fn label(self) -> &'static str {
        match self {
            Stage::Settings => "settings",
            Stage::Plugins => "plugins",
            Stage::Commune => "commune",
            Stage::Dms => "dms",
        }
    }

    pub fn index(self) -> usize {
        match self {
            Stage::Settings => 0,
            Stage::Plugins => 1,
            Stage::Commune => 2,
            Stage::Dms => 3,
        }
    }
}

/// Where one stage is in the gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StageState {
    Pending,
    Active,
    Done(String),
    Failed(String),
}

/// An intent the load surface hands back to the application.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupAction {
    ToggleDetails,
    CopyLog,
    Retry,
    OpenOffline,
    Cancel,
    Quit,
}

/// The surface changes shape with the phase: the compact loader, the slow
/// variant with cancel and open offline, or the failure variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Loading,
    Slow,
    Failure,
}

/// How a startup log line is painted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Good,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub at: String,
    pub stage: &'static str,
    pub message: String,
    pub tone: Tone,
    /// How many identical consecutive attempts this row represents. A daemon
    /// that is refusing every retry updates one row instead of flooding the
    /// pane.
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub class: ErrorClass,
    pub message: String,
    pub stage: Stage,
    pub log_path: Option<String>,
}

/// What the daemon configuration says about plugins before the scan runs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Plugins {
    /// Names the policy allows the host to load.
    pub allowed: usize,
}

/// The parts of the window state the gate watches while it waits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub connected: bool,
    pub selected_guild: Option<GuildId>,
    pub channel_count: usize,
}

pub struct Startup {
    stages: [StageState; 4],
    log: Vec<LogEntry>,
    started: Instant,
    active_since: Instant,
    details: bool,
    failure: Option<Failure>,
    /// The person explicitly chose to open without the commune.
    offline: bool,
    /// The gate has opened; the main window may be drawn.
    opened: bool,
    /// When the gate first became ready, so the completed surface can be held
    /// for [`HOLD`] before the transition.
    opened_at: Option<Instant>,
    plugins: Plugins,
    identity: bool,
    guild_count: Option<usize>,
    channel_tree: bool,
    members: bool,
    connection: bool,
    dm_list: bool,
    dm_guilds: Vec<GuildId>,
    dm_unread: HashSet<GuildId>,
    /// Every guild whose unread counts have arrived, even before the direct
    /// conversation list names it. The selected guild's ordinary `Unread`
    /// reply can land before `DirectMessages`.
    unread_seen: HashSet<GuildId>,
    dm_unread_logged: bool,
    /// Set by the settings stage; kept so a retry can re-evaluate plugins.
    /// The last channel count the window reported, used by the details header.
    channel_count: usize,
    settings_ready: bool,
    /// The data layout this start upgraded from, when the startup window
    /// detected an older directory before the daemon opened it.
    data_from: Option<u32>,
    /// A store upgrade is in progress. The board has no data row, so this
    /// drives the subtitle and the log instead of a fifth stage.
    migrating: bool,
}

impl Startup {
    pub fn new(plugins: Plugins, now: Instant) -> Self {
        let mut startup = Self {
            stages: [
                StageState::Pending,
                StageState::Pending,
                StageState::Pending,
                StageState::Pending,
            ],
            log: Vec::new(),
            started: now,
            active_since: now,
            details: false,
            failure: None,
            offline: false,
            opened: false,
            opened_at: None,
            plugins,
            identity: false,
            guild_count: None,
            channel_tree: false,
            members: false,
            connection: false,
            dm_list: false,
            dm_guilds: Vec::new(),
            dm_unread: HashSet::new(),
            unread_seen: HashSet::new(),
            dm_unread_logged: false,
            channel_count: 0,
            settings_ready: true,
            data_from: None,
            migrating: false,
        };
        startup.log_ok("settings", "loaded profile, theme, audio and network");
        startup.log_ok("settings", "settings applied without errors");
        startup.stages[Stage::Settings.index()] = StageState::Done("ready".to_string());
        startup.scan_plugins();
        if startup.failure.is_none() {
            startup.stages[Stage::Commune.index()] = StageState::Active;
            startup.active_since = now;
            startup.log_info("commune", "starting the local service");
        }
        startup
    }

    /// Start with a data layout that this build will upgrade.
    ///
    /// The window reads the version file before the daemon opens the store, so
    /// it can say that an update is in progress. The daemon performs the
    /// migration; the stage completes when the connection is accepted.
    pub fn with_data(plugins: Plugins, now: Instant, migrating: bool, from: Option<u32>) -> Self {
        let mut startup = Self::new(plugins, now);
        if migrating {
            startup.data_from = from;
            startup.migrating = true;
            startup.log_info("data", "updating your data");
        }
        startup
    }

    /// A gate that is already open. Used by the interaction fuzzer and by the
    /// screenshot mode, which both need the main window without a daemon.
    pub fn disabled() -> Self {
        let now = Instant::now();
        let mut startup = Self::new(Plugins { allowed: 0 }, now);
        startup.stages[Stage::Commune.index()] = StageState::Done("ready".to_string());
        startup.stages[Stage::Dms.index()] = StageState::Done("ready".to_string());
        // The screenshot and fuzz paths are not a real load, so they bypass
        // the one-second hold.
        startup.offline = true;
        startup.opened = true;
        startup.opened_at = Some(now);
        startup.details = false;
        startup
    }

    /// A store upgrade is running under the commune row.
    pub fn migrating(&self) -> bool {
        self.migrating
    }

    pub fn stage(&self, stage: Stage) -> &StageState {
        &self.stages[stage.index()]
    }

    pub fn done_count(&self) -> usize {
        self.stages
            .iter()
            .filter(|state| matches!(state, StageState::Done(_)))
            .count()
    }

    pub fn plugins(&self) -> Plugins {
        self.plugins
    }

    pub fn details_open(&self) -> bool {
        self.details
    }

    /// The last channel count the window reported.
    pub fn channel_count(&self) -> usize {
        self.channel_count
    }

    pub fn set_details(&mut self, open: bool) {
        self.details = open;
    }

    pub fn toggle_details(&mut self) {
        self.details = !self.details;
    }

    pub fn failure(&self) -> Option<&Failure> {
        self.failure.as_ref()
    }

    pub fn offline(&self) -> bool {
        self.offline
    }

    pub fn is_open(&self) -> bool {
        self.opened || self.offline
    }

    /// Whether the main window may be drawn now. A completed load keeps the
    /// surface on screen for [`HOLD`] first; an explicit offline start opens
    /// immediately.
    pub fn can_open(&self, now: Instant) -> bool {
        if self.offline {
            return true;
        }
        self.opened
            && self
                .opened_at
                .is_some_and(|at| now.saturating_duration_since(at) >= HOLD)
    }

    pub fn gate_ready(&self) -> bool {
        self.stages
            .iter()
            .all(|state| matches!(state, StageState::Done(_)))
    }

    pub fn log(&self) -> &[LogEntry] {
        &self.log
    }

    pub fn log_text(&self) -> String {
        self.log
            .iter()
            .map(|entry| format!("{}  {:<8}  {}", entry.at, entry.stage, entry.message))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// The compact surface, the expanded log, the slow variant or failure.
    pub fn phase(&self, now: Instant) -> Phase {
        if self.failure.is_some() {
            Phase::Failure
        } else if self.is_slow(now) {
            Phase::Slow
        } else {
            Phase::Loading
        }
    }

    pub fn is_slow(&self, now: Instant) -> bool {
        self.failure.is_none()
            && !self.gate_ready()
            && now.saturating_duration_since(self.active_since) >= SLOW_AFTER
    }

    /// The window size the surface wants for its current phase and detail
    /// state. The app resizes the viewport when this changes.
    pub fn desired_size(&self, now: Instant) -> [f32; 2] {
        let expanded = self.details;
        match (self.phase(now), expanded) {
            (Phase::Failure, false) => [420.0, 310.0],
            (Phase::Failure, true) => [560.0, 500.0],
            (Phase::Slow, false) => [380.0, 270.0],
            (Phase::Slow, true) => [560.0, 474.0],
            (Phase::Loading, false) => [380.0, 244.0],
            (Phase::Loading, true) => [560.0, 448.0],
        }
    }

    /// Fold one bridge message into the gate before the view state sees it.
    pub fn observe(&mut self, message: &Message, now: Instant) {
        // Once the gate has opened, the window owns its own error surface. A
        // later bridge error must not shut the main window behind the loader.
        if self.is_open() {
            return;
        }
        match message {
            Message::Reply { tag, result } => self.observe_reply(tag, result, now),
            Message::DaemonState(state) => {
                if state.connected {
                    if self.migrating {
                        let detail = match self.data_from {
                            Some(version) => format!("updated from layout {version}"),
                            None => "updated".to_string(),
                        };
                        self.migrating = false;
                        self.log_ok("data", &detail);
                    }
                    self.log_ok("commune", "connected");
                } else if state.terminal && self.failure.is_none() {
                    // A rejected handshake or protocol mismatch will not fix
                    // itself. Do not spend the whole timeout pretending to
                    // sync, and do not offer open offline for a refusal.
                    if let Some(error) = &state.last_error {
                        self.log_error("commune", error);
                    }
                    self.fail(
                        Failure {
                            class: ErrorClass::Operational,
                            message: "this client was refused; restart the app".to_string(),
                            stage: Stage::Commune,
                            log_path: None,
                        },
                        now,
                    );
                } else if let Some(error) = &state.last_error {
                    self.log_warn("commune", error);
                }
            }
            Message::BridgeError(error) => {
                self.log_error("commune", error);
                if self.failure.is_none() {
                    self.fail(
                        Failure {
                            class: ErrorClass::Operational,
                            message: "could not start the app".to_string(),
                            stage: Stage::Commune,
                            log_path: None,
                        },
                        now,
                    );
                }
            }
            _ => {}
        }
    }

    fn observe_reply(
        &mut self,
        tag: &RequestTag,
        result: &Result<Reply, ovvc_ipc::IpcError>,
        now: Instant,
    ) {
        match (tag, result) {
            (RequestTag::Identity, Ok(Reply::Identity { .. })) => {
                self.identity = true;
                self.log_ok("commune", "identity ready");
            }
            (RequestTag::Identity, Err(error)) => self.reply_error(Stage::Commune, error, now),
            (RequestTag::Guilds, Ok(Reply::Guilds(guilds))) => {
                self.guild_count = Some(guilds.len());
                if guilds.is_empty() {
                    self.log_info("commune", "no commune yet");
                } else {
                    self.log_ok("commune", &format!("commune list: {}", guilds.len()));
                }
            }
            (RequestTag::Guilds, Err(error)) => self.reply_error(Stage::Commune, error, now),
            (RequestTag::ChannelTree(_), Ok(Reply::ChannelTree(tree))) => {
                self.channel_tree = true;
                self.log_ok(
                    "commune",
                    &format!("channel list: {} channels", tree.channels.len()),
                );
            }
            (RequestTag::ChannelTree(_), Err(error)) => {
                self.reply_error(Stage::Commune, error, now);
            }
            (RequestTag::Members(_), Ok(Reply::Members(members))) => {
                self.members = true;
                self.log_ok("commune", &format!("membership: {} members", members.len()));
            }
            (RequestTag::Members(_), Err(error)) => self.reply_error(Stage::Commune, error, now),
            (RequestTag::Connection(_), Ok(Reply::Connection(state))) => {
                self.connection = true;
                if state.connected {
                    self.log_ok("commune", "connection: online");
                } else {
                    self.log_warn("commune", "connection: offline");
                }
            }
            (RequestTag::Connection(_), Err(error)) => {
                self.reply_error(Stage::Commune, error, now);
            }
            (RequestTag::DirectMessages, Ok(Reply::DirectMessages(conversations))) => {
                self.dm_list = true;
                self.dm_guilds = conversations
                    .iter()
                    .map(|conversation| conversation.guild.id)
                    .collect();
                // A selected DM's ordinary unread reply may have arrived
                // before this list, when its guild id was not yet known.
                let already_seen: Vec<GuildId> = self
                    .dm_guilds
                    .iter()
                    .copied()
                    .filter(|id| self.unread_seen.contains(id))
                    .collect();
                for id in already_seen {
                    self.dm_unread.insert(id);
                }
                self.log_ok(
                    "dms",
                    &format!("direct conversations: {}", conversations.len()),
                );
            }
            (RequestTag::DirectMessages, Err(error)) => self.reply_error(Stage::Dms, error, now),
            (RequestTag::DmUnread(guild_id), Ok(Reply::Unread(_)))
            | (RequestTag::Unread(guild_id), Ok(Reply::Unread(_))) => {
                self.unread_seen.insert(*guild_id);
                if self.dm_guilds.iter().any(|id| id == guild_id) {
                    self.dm_unread.insert(*guild_id);
                }
            }
            (RequestTag::DmUnread(_), Err(error)) => self.reply_error(Stage::Dms, error, now),
            (RequestTag::Unread(guild_id), Err(error)) => {
                // The selected commune's unread counts are not part of the
                // commune gate. Only a DM unread failure belongs to DMs.
                if self.dm_guilds.iter().any(|id| id == guild_id) {
                    self.reply_error(Stage::Dms, error, now);
                } else {
                    self.log_warn("commune", &error.message);
                }
            }
            _ => {}
        }
    }

    /// Advance the gate from the window snapshot. This runs after the bridge
    /// messages have been applied, so the reply flags and the view agree.
    pub fn tick(&mut self, progress: Progress, now: Instant) {
        self.channel_count = progress.channel_count;
        if self.failure.is_some() || self.offline || self.gate_ready() {
            return;
        }

        if matches!(self.stage(Stage::Commune), StageState::Active) {
            if self.guild_count == Some(0) {
                self.finish(Stage::Commune, "none yet", now);
            } else if progress.connected
                && progress.selected_guild.is_some()
                && self.identity
                && self.channel_tree
                && self.members
                && self.connection
            {
                let status = format!("{} channels", progress.channel_count);
                self.finish(Stage::Commune, &status, now);
            }
        }

        if matches!(self.stage(Stage::Commune), StageState::Done(_))
            && matches!(self.stage(Stage::Dms), StageState::Pending)
        {
            self.stages[Stage::Dms.index()] = StageState::Active;
            self.active_since = now;
            self.log_info("dms", "syncing unread counts");
        }

        if matches!(self.stage(Stage::Dms), StageState::Active) && self.dm_list {
            let ready = self.dm_guilds.is_empty()
                || self
                    .dm_guilds
                    .iter()
                    .all(|guild| self.dm_unread.contains(guild));
            if ready {
                if !self.dm_unread_logged && !self.dm_guilds.is_empty() {
                    self.dm_unread_logged = true;
                    self.log_ok("dms", "unread counts ready");
                }
                let status = if self.dm_guilds.is_empty() {
                    "none"
                } else {
                    "ready"
                };
                self.finish(Stage::Dms, status, now);
            }
        }

        if self.gate_ready() && !self.opened {
            self.opened = true;
            self.opened_at = Some(now);
            self.log_good("startup", "opening the main window");
        }

        // A slow stage is still live; only the timeout fails it.
        if !self.gate_ready()
            && now.saturating_duration_since(self.active_since) >= TIMEOUT
            && let Some(stage) = self.active_stage()
        {
            self.log_error(stage.label(), "sync timed out");
            let message = format!(
                "{} sync timed out after {} seconds",
                stage.label(),
                TIMEOUT.as_secs()
            );
            self.fail(
                Failure {
                    class: ErrorClass::Operational,
                    message,
                    stage,
                    log_path: None,
                },
                now,
            );
        }
    }

    /// Retry the failed stage. The caller resets its request flags so the
    /// daemon is asked again; this method only resets the gate.
    pub fn retry(&mut self, plugins: Plugins, now: Instant) {
        let Some(failure) = self.failure.take() else {
            return;
        };
        self.plugins = plugins;
        self.offline = false;
        self.opened = false;
        self.opened_at = None;
        self.active_since = now;
        match failure.stage {
            Stage::Settings => {
                if self.settings_ready {
                    self.stages[Stage::Settings.index()] = StageState::Done("ready".to_string());
                }
                self.stages[Stage::Commune.index()] = StageState::Active;
                self.log_info("commune", "retrying the commune sync");
            }
            Stage::Plugins => {
                self.stages[Stage::Plugins.index()] = StageState::Pending;
                self.scan_plugins();
                if self.failure.is_none() {
                    self.stages[Stage::Commune.index()] = StageState::Active;
                    self.log_info("commune", "retrying the commune sync");
                }
            }
            Stage::Commune => {
                self.identity = false;
                self.guild_count = None;
                self.channel_tree = false;
                self.members = false;
                self.connection = false;
                self.stages[Stage::Commune.index()] = StageState::Active;
                self.stages[Stage::Dms.index()] = StageState::Pending;
                self.log_info("commune", "retrying the commune sync");
            }
            Stage::Dms => {
                self.dm_list = false;
                self.dm_guilds.clear();
                self.dm_unread.clear();
                self.unread_seen.clear();
                self.dm_unread_logged = false;
                self.stages[Stage::Dms.index()] = StageState::Active;
                self.log_info("dms", "retrying the direct message sync");
            }
        }
        self.push_log("startup", "retrying", Tone::Info);
    }

    /// Open without the commune. Security and policy failures are not
    /// bypassable: the person has to fix them or quit.
    pub fn open_offline(&mut self, now: Instant) -> bool {
        if let Some(failure) = &self.failure
            && matches!(failure.class, ErrorClass::Security | ErrorClass::Policy)
        {
            return false;
        }
        self.offline = true;
        self.opened = true;
        self.active_since = now;
        self.log_warn("startup", "opening offline, the commune is not synced");
        true
    }

    /// Stop waiting without choosing offline. The failure surface then offers
    /// retry, open offline and quit.
    pub fn cancel(&mut self, now: Instant) {
        if self.gate_ready() || self.failure.is_some() {
            return;
        }
        let stage = self.active_stage().unwrap_or(Stage::Commune);
        self.log_warn(stage.label(), "startup cancelled");
        self.fail(
            Failure {
                class: ErrorClass::Operational,
                message: "startup cancelled".to_string(),
                stage,
                log_path: None,
            },
            now,
        );
    }

    /// Name the daemon log on a bug-class failure. The status reply may arrive
    /// after the failure, so the app feeds this in when it becomes available.
    pub fn attach_log_path(&mut self, path: &str) {
        let Some(failure) = self.failure.as_mut() else {
            return;
        };
        if !failure.class.is_bug() || failure.log_path.is_some() {
            return;
        }
        failure.log_path = Some(path.to_string());
        self.push_log("startup", &format!("bug, see {path}"), Tone::Error);
    }

    pub fn elapsed(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.started)
    }

    fn scan_plugins(&mut self) {
        if self.plugins.allowed == 0 {
            self.stages[Stage::Plugins.index()] = StageState::Done("none".to_string());
            self.log_ok("plugins", "policy allows no plugins");
            return;
        }
        self.log_error(
            "plugins",
            &format!(
                "policy allows {} plugins, the host cannot load them",
                self.plugins.allowed
            ),
        );
        self.fail(
            Failure {
                class: ErrorClass::Policy,
                message: format!(
                    "the plugin policy names {} plugins this build cannot load",
                    self.plugins.allowed
                ),
                stage: Stage::Plugins,
                log_path: None,
            },
            self.active_since,
        );
    }

    fn reply_error(&mut self, stage: Stage, error: &ovvc_ipc::IpcError, now: Instant) {
        self.log_error(stage.label(), &error.message);
        if self.failure.is_some() {
            return;
        }
        let class = class_for(error.kind);
        let message = match class {
            ErrorClass::Bug => "an internal error stopped the sync".to_string(),
            ErrorClass::Operational => "the local service did not answer".to_string(),
            ErrorClass::Security => "the session was refused".to_string(),
            ErrorClass::Policy => "a policy stopped the sync".to_string(),
            ErrorClass::User => error.message.clone(),
        };
        self.fail(
            Failure {
                class,
                message,
                stage,
                log_path: None,
            },
            now,
        );
    }

    fn fail(&mut self, failure: Failure, now: Instant) {
        if self.is_open() {
            return;
        }
        let reason = if failure.message.contains("timed out") {
            "timed out"
        } else if failure.message == "startup cancelled" {
            "cancelled"
        } else if matches!(failure.class, ErrorClass::Policy) {
            "policy"
        } else {
            "failed"
        };
        if let Some(slot) = self.stages.get_mut(failure.stage.index()) {
            *slot = StageState::Failed(reason.to_string());
        }
        self.failure = Some(failure);
        self.active_since = now;
        self.opened = false;
        self.opened_at = None;
    }

    fn finish(&mut self, stage: Stage, status: &str, now: Instant) {
        self.stages[stage.index()] = StageState::Done(status.to_string());
        self.active_since = now;
        if self.gate_ready() && !self.opened {
            self.opened = true;
            self.opened_at = Some(now);
            self.log_good("startup", "opening the main window");
        }
    }

    fn active_stage(&self) -> Option<Stage> {
        Stage::ALL
            .into_iter()
            .find(|stage| matches!(self.stage(*stage), StageState::Active))
    }

    fn log_info(&mut self, stage: &'static str, message: &str) {
        self.push_log(stage, message, Tone::Info);
    }

    fn log_ok(&mut self, stage: &'static str, message: &str) {
        self.push_log(stage, message, Tone::Good);
    }

    fn log_warn(&mut self, stage: &'static str, message: &str) {
        self.push_log(stage, message, Tone::Warning);
    }

    fn log_error(&mut self, stage: &'static str, message: &str) {
        self.push_log(stage, message, Tone::Error);
    }

    fn log_good(&mut self, stage: &'static str, message: &str) {
        self.push_log(stage, message, Tone::Good);
    }

    fn push_log(&mut self, stage: &'static str, message: &str, tone: Tone) {
        if let Some(last) = self.log.last_mut()
            && last.stage == stage
            && last.message == message
            && last.tone == tone
        {
            last.at = clock();
            last.count = last.count.saturating_add(1);
            return;
        }
        self.log.push(LogEntry {
            at: clock(),
            stage,
            message: message.to_string(),
            tone,
            count: 1,
        });
    }
}

fn class_for(kind: ErrorKind) -> ErrorClass {
    match kind {
        ErrorKind::NotFound | ErrorKind::InvalidInput | ErrorKind::Unsupported => ErrorClass::User,
        ErrorKind::InvalidSignature => ErrorClass::Security,
        ErrorKind::Network | ErrorKind::Timeout | ErrorKind::NotConnected => {
            ErrorClass::Operational
        }
        ErrorKind::Internal => ErrorClass::Bug,
    }
}

fn clock() -> String {
    time::OffsetDateTime::now_utc()
        .format(&time::macros::format_description!(
            "[hour]:[minute]:[second]"
        ))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_core::{DirectConversation, GuildMeta, Identity, MemberInfo};
    use ovvc_ipc::{ChannelTreeDto, ConnectionStateDto, IpcError};

    const GUILD: GuildId = GuildId([1; 32]);

    fn guild() -> GuildMeta {
        let me = Identity::from_seed([7u8; 32]);
        GuildMeta {
            id: GUILD,
            name: "The Guild".to_string(),
            founder: me.author_id(),
            created_at: 1_700_000_000,
        }
    }

    fn member() -> MemberInfo {
        let me = Identity::from_seed([7u8; 32]);
        MemberInfo {
            guild_id: GUILD,
            author: me.author_id(),
            display_name: "Ada".to_string(),
            joined_at: 1_700_000_000,
        }
    }

    fn reply(tag: RequestTag, reply: Reply) -> Message {
        Message::Reply {
            tag,
            result: Ok(reply),
        }
    }

    fn failed_reply(tag: RequestTag, kind: ErrorKind) -> Message {
        Message::Reply {
            tag,
            result: Err(IpcError::new(kind, "daemon said no")),
        }
    }

    fn connected() -> Progress {
        Progress {
            connected: true,
            selected_guild: Some(GUILD),
            channel_count: 3,
        }
    }

    fn sync_commune(startup: &mut Startup, now: Instant) {
        startup.observe(
            &reply(
                RequestTag::Identity,
                Reply::Identity {
                    author_id: Identity::from_seed([7u8; 32]).author_id(),
                    public_key_hex: "abc".to_string(),
                    peer_id: None,
                },
            ),
            now,
        );
        startup.observe(
            &reply(RequestTag::Guilds, Reply::Guilds(vec![guild()])),
            now,
        );
        startup.observe(
            &reply(
                RequestTag::ChannelTree(GUILD),
                Reply::ChannelTree(ChannelTreeDto {
                    categories: Vec::new(),
                    channels: Vec::<ovvc_core::ChannelView>::new(),
                }),
            ),
            now,
        );
        startup.observe(
            &reply(RequestTag::Members(GUILD), Reply::Members(vec![member()])),
            now,
        );
        startup.observe(
            &reply(
                RequestTag::Connection(GUILD),
                Reply::Connection(ConnectionStateDto {
                    guild_id: GUILD,
                    connected: true,
                    peer_id: None,
                    listen_addresses: Vec::new(),
                    external_addresses: Vec::new(),
                    peers: Vec::new(),
                    nat: None,
                }),
            ),
            now,
        );
    }

    #[test]
    fn settings_and_plugins_settle_before_the_commune() {
        let now = Instant::now();
        let startup = Startup::new(Plugins { allowed: 0 }, now);
        assert_eq!(
            startup.stage(Stage::Settings),
            &StageState::Done("ready".into())
        );
        assert_eq!(
            startup.stage(Stage::Plugins),
            &StageState::Done("none".into())
        );
        assert_eq!(startup.stage(Stage::Commune), &StageState::Active);
        assert_eq!(startup.stage(Stage::Dms), &StageState::Pending);
        assert!(!startup.gate_ready());
    }

    #[test]
    fn the_commune_waits_for_the_channel_tree_members_and_connection() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.observe(
            &reply(
                RequestTag::Identity,
                Reply::Identity {
                    author_id: Identity::from_seed([7u8; 32]).author_id(),
                    public_key_hex: "abc".to_string(),
                    peer_id: None,
                },
            ),
            now,
        );
        startup.observe(
            &reply(RequestTag::Guilds, Reply::Guilds(vec![guild()])),
            now,
        );
        startup.observe(
            &reply(
                RequestTag::ChannelTree(GUILD),
                Reply::ChannelTree(ChannelTreeDto {
                    categories: Vec::new(),
                    channels: Vec::new(),
                }),
            ),
            now,
        );
        startup.tick(connected(), now);
        assert_eq!(startup.stage(Stage::Commune), &StageState::Active);
        startup.observe(
            &reply(RequestTag::Members(GUILD), Reply::Members(vec![member()])),
            now,
        );
        startup.tick(connected(), now);
        assert_eq!(startup.stage(Stage::Commune), &StageState::Active);
        startup.observe(
            &reply(
                RequestTag::Connection(GUILD),
                Reply::Connection(ConnectionStateDto {
                    guild_id: GUILD,
                    connected: true,
                    peer_id: None,
                    listen_addresses: Vec::new(),
                    external_addresses: Vec::new(),
                    peers: Vec::new(),
                    nat: None,
                }),
            ),
            now,
        );
        startup.tick(connected(), now);
        assert_eq!(
            startup.stage(Stage::Commune),
            &StageState::Done("3 channels".into())
        );
    }

    #[test]
    fn no_commune_still_waits_for_the_dm_list() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.observe(&reply(RequestTag::Guilds, Reply::Guilds(Vec::new())), now);
        startup.tick(Progress::default(), now);
        assert_eq!(
            startup.stage(Stage::Commune),
            &StageState::Done("none yet".into())
        );
        assert_eq!(startup.stage(Stage::Dms), &StageState::Active);
        assert!(!startup.is_open());
        startup.observe(
            &reply(
                RequestTag::DirectMessages,
                Reply::DirectMessages(Vec::new()),
            ),
            now,
        );
        startup.tick(Progress::default(), now);
        assert_eq!(startup.stage(Stage::Dms), &StageState::Done("none".into()));
        assert!(startup.gate_ready());
        assert!(startup.is_open());
    }

    #[test]
    fn direct_messages_wait_for_their_unread_counts() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        sync_commune(&mut startup, now);
        startup.tick(connected(), now);
        let dm_guild = GuildId([2; 32]);
        startup.observe(
            &reply(
                RequestTag::DirectMessages,
                Reply::DirectMessages(vec![DirectConversation {
                    guild: GuildMeta {
                        id: dm_guild,
                        ..guild()
                    },
                    peer: member(),
                }]),
            ),
            now,
        );
        startup.observe(
            &reply(
                RequestTag::DmUnread(dm_guild),
                Reply::Unread(Default::default()),
            ),
            now,
        );
        startup.tick(connected(), now);
        assert_eq!(startup.stage(Stage::Dms), &StageState::Done("ready".into()));
        assert!(startup.gate_ready());
    }

    #[test]
    fn an_empty_dm_list_finishes_the_last_stage() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        sync_commune(&mut startup, now);
        startup.tick(connected(), now);
        startup.observe(
            &reply(
                RequestTag::DirectMessages,
                Reply::DirectMessages(Vec::new()),
            ),
            now,
        );
        startup.tick(connected(), now);
        assert_eq!(startup.stage(Stage::Dms), &StageState::Done("none".into()));
        assert!(startup.gate_ready());
    }

    #[test]
    fn a_stage_becomes_slow_before_it_times_out() {
        let now = Instant::now();
        let startup = Startup::new(Plugins { allowed: 0 }, now);
        assert_eq!(startup.phase(now + SLOW_AFTER), Phase::Slow);
        assert!(!startup.is_open());
        assert_eq!(startup.desired_size(now + SLOW_AFTER), [380.0, 270.0]);
    }

    #[test]
    fn a_stage_times_out_as_an_operational_failure() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.tick(Progress::default(), now + TIMEOUT);
        let failure = startup.failure().expect("failure");
        assert_eq!(failure.class, ErrorClass::Operational);
        assert_eq!(failure.stage, Stage::Commune);
        assert!(failure.message.contains("timed out"));
        assert_eq!(startup.phase(now + TIMEOUT), Phase::Failure);
        assert!(matches!(
            startup.stage(Stage::Commune),
            StageState::Failed(_)
        ));
    }

    #[test]
    fn network_errors_are_operational_and_signature_errors_are_security() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.observe(&failed_reply(RequestTag::Guilds, ErrorKind::Network), now);
        assert_eq!(
            startup.failure().expect("failure").class,
            ErrorClass::Operational
        );

        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.observe(
            &failed_reply(RequestTag::Guilds, ErrorKind::InvalidSignature),
            now,
        );
        assert_eq!(
            startup.failure().expect("failure").class,
            ErrorClass::Security
        );
    }

    #[test]
    fn identical_consecutive_log_lines_coalesce() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.log.clear();
        startup.log_error("commune", "daemon rejected the handshake");
        startup.log_error("commune", "daemon rejected the handshake");
        startup.log_error("commune", "a different refusal");

        assert_eq!(startup.log().len(), 2);
        assert_eq!(startup.log()[0].count, 2);
        assert_eq!(startup.log()[1].count, 1);
    }

    #[test]
    fn a_policy_plugin_failure_cannot_be_opened_offline() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 2 }, now);
        let failure = startup.failure().expect("failure");
        assert_eq!(failure.class, ErrorClass::Policy);
        assert!(!startup.open_offline(now));
        assert!(!startup.is_open());
    }

    #[test]
    fn opening_offline_is_explicit_and_opens_the_gate() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.tick(Progress::default(), now + TIMEOUT);
        assert!(startup.open_offline(now + TIMEOUT));
        assert!(startup.offline());
        assert!(startup.is_open());
        assert!(startup.log_text().contains("not synced"));
    }

    #[test]
    fn retry_resets_the_failed_stage_and_keeps_the_earlier_ones() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.tick(Progress::default(), now + TIMEOUT);
        startup.retry(Plugins { allowed: 0 }, now + TIMEOUT);
        assert!(startup.failure().is_none());
        assert_eq!(
            startup.stage(Stage::Settings),
            &StageState::Done("ready".into())
        );
        assert_eq!(startup.stage(Stage::Commune), &StageState::Active);
        assert!(!startup.gate_ready());
    }

    #[test]
    fn cancel_turns_a_slow_sync_into_a_retryable_failure() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.cancel(now + SLOW_AFTER);
        assert_eq!(startup.phase(now + SLOW_AFTER), Phase::Failure);
        assert_eq!(
            startup.failure().expect("failure").message,
            "startup cancelled"
        );
        assert!(startup.open_offline(now + SLOW_AFTER));
    }

    #[test]
    fn the_surface_grows_with_the_details_log() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        assert_eq!(startup.desired_size(now), [380.0, 244.0]);
        startup.toggle_details();
        assert_eq!(startup.desired_size(now), [560.0, 448.0]);
        startup.tick(Progress::default(), now + TIMEOUT);
        assert_eq!(startup.desired_size(now + TIMEOUT), [560.0, 500.0]);
    }

    #[test]
    fn a_selected_dm_unread_reply_can_arrive_before_the_dm_list() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        sync_commune(&mut startup, now);
        startup.tick(connected(), now);
        let dm_guild = GuildId([3; 32]);
        // The selected DM's ordinary Unread reply lands before the list.
        startup.observe(
            &reply(
                RequestTag::Unread(dm_guild),
                Reply::Unread(Default::default()),
            ),
            now,
        );
        startup.tick(connected(), now);
        assert_eq!(startup.stage(Stage::Dms), &StageState::Active);
        startup.observe(
            &reply(
                RequestTag::DirectMessages,
                Reply::DirectMessages(vec![DirectConversation {
                    guild: GuildMeta {
                        id: dm_guild,
                        ..guild()
                    },
                    peer: member(),
                }]),
            ),
            now,
        );
        startup.tick(connected(), now);
        assert_eq!(startup.stage(Stage::Dms), &StageState::Done("ready".into()));
        assert!(startup.gate_ready());
    }

    #[test]
    fn a_commune_unread_error_does_not_fail_the_dm_stage() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        sync_commune(&mut startup, now);
        startup.tick(connected(), now);
        startup.observe(
            &failed_reply(RequestTag::Unread(GUILD), ErrorKind::Network),
            now,
        );
        assert!(startup.failure().is_none());
        assert!(matches!(startup.stage(Stage::Dms), StageState::Active));
    }

    #[test]
    fn a_terminal_daemon_refusal_fails_immediately() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.observe(
            &Message::DaemonState(ovvc_ipc::ConnectionState {
                terminal: true,
                connected: false,
                last_error: Some("protocol mismatch".to_string()),
                ..Default::default()
            }),
            now,
        );
        let failure = startup.failure().expect("failure");
        assert_eq!(failure.class, ErrorClass::Operational);
        assert!(failure.message.contains("refused"));
        assert_eq!(startup.phase(now), Phase::Failure);
        assert!(!startup.can_open(now + TIMEOUT));
    }

    #[test]
    fn a_data_update_is_visible_and_completes_on_connect() {
        let now = Instant::now();
        let mut startup = Startup::with_data(Plugins { allowed: 0 }, now, true, Some(0));
        assert!(startup.migrating());
        assert!(
            startup
                .log()
                .iter()
                .any(|entry| entry.message.contains("updating your data")),
            "the upgrade is announced in the log"
        );
        startup.observe(
            &Message::DaemonState(ovvc_ipc::ConnectionState {
                connected: true,
                ..Default::default()
            }),
            now,
        );
        assert!(!startup.migrating());
        assert!(
            startup
                .log()
                .iter()
                .any(|entry| entry.message.contains("layout 0")),
            "{:?}",
            startup.log()
        );
    }

    #[test]
    fn a_data_update_is_absent_when_the_layout_is_current() {
        let now = Instant::now();
        let startup = Startup::new(Plugins { allowed: 0 }, now);
        assert!(!startup.migrating());
        // settings and plugins are done; commune is still syncing.
        assert_eq!(startup.done_count(), 2);
    }

    #[test]
    fn a_security_failure_cannot_open_offline() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.observe(
            &failed_reply(RequestTag::Guilds, ErrorKind::InvalidSignature),
            now,
        );
        assert!(!startup.open_offline(now));
    }

    #[test]
    fn a_bug_failure_names_the_daemon_log() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.observe(&failed_reply(RequestTag::Guilds, ErrorKind::Internal), now);
        startup.attach_log_path("/tmp/daemon.log");
        assert_eq!(
            startup.failure().expect("failure").log_path.as_deref(),
            Some("/tmp/daemon.log")
        );
        assert!(startup.log_text().contains("/tmp/daemon.log"));
    }

    #[test]
    fn a_completed_load_holds_the_surface_for_one_second() {
        let now = Instant::now();
        let mut startup = Startup::new(Plugins { allowed: 0 }, now);
        startup.observe(&reply(RequestTag::Guilds, Reply::Guilds(Vec::new())), now);
        startup.observe(
            &reply(
                RequestTag::DirectMessages,
                Reply::DirectMessages(Vec::new()),
            ),
            now,
        );
        startup.tick(Progress::default(), now);
        assert!(startup.gate_ready());
        assert!(!startup.can_open(now));
        assert!(!startup.can_open(now + HOLD - Duration::from_millis(1)));
        assert!(startup.can_open(now + HOLD));
    }

    #[test]
    fn the_disabled_gate_is_already_open() {
        let startup = Startup::disabled();
        assert!(startup.is_open());
        assert!(startup.gate_ready());
        assert!(startup.can_open(Instant::now()));
        assert_eq!(startup.done_count(), Stage::ALL.len());
    }

    #[test]
    fn the_log_can_be_copied_as_text() {
        let now = Instant::now();
        let startup = Startup::new(Plugins { allowed: 0 }, now);
        let text = startup.log_text();
        assert!(text.contains("settings"));
        assert!(text.contains("policy allows no plugins"));
        assert!(text.lines().count() >= 3);
    }
}
