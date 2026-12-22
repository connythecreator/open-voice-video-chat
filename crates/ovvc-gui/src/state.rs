//! Pure, toolkit-independent GUI state.
//!
//! Everything here can run without a window, which is what the headless
//! rendering tests and the fuzzer exercise. The egui layer reads this state and
//! emits [`Action`]s; the async bridge turns those into daemon requests and
//! feeds [`Message`]s back in.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use ovvc_control::{ControlSnapshot, PresenceStatus, SessionId, VoiceMemberState, VoiceSnapshot};
use ovvc_core::{
    Attachment, AttachmentId, AuthorId, CategoryMeta, ChannelId, ChannelKind, ChannelView,
    DEFAULT_EVERYONE, Diagnostic, DirectConversation, ErrorClass, EventId, EventKind, EventPage,
    FriendState, GuildId, GuildMeta, MAX_PROFILE_ABOUT_BYTES, MAX_PROFILE_LINK_BYTES,
    MAX_PROFILE_LINKS, MAX_PROFILE_PRONOUNS_BYTES, MAX_ROLE_POSITION, MemberInfo, MemberProfile,
    NotificationSettings, Permission, QuietHours, Rank, Role, RoleId, RoleOverride, SignedEvent,
    SyncCursor, ThreadView, TimelineEntry, can_manage_definition, can_manage_role,
    effective_permissions, everyone_role_id, highest_rank, parse_mentions, timeline,
};
use ovvc_frontend::ErrorCode;
use ovvc_ipc::{
    AudioDeviceDto, CAP_ROLE_WRITE, CAP_THREADS, ConnectionState, ConnectionStateDto, DaemonEvent,
    DaemonStatusDto, FriendEntry, IpcError, NotificationReason, Op, PeerSnapshot, PolicyView,
    Reply, SearchHit, SocialSettings, VideoOptions, VideoSourceKind, VoiceAudioStats,
};
use ovvc_video::{DecoderPixelFormat, DecoderSettings, EncodedUnit, VideoDecoder};

/// The stable refusal prefix for a channel this account may not view.
///
/// The text is the `denied::VIEW_CHANNEL` contract (`ovvc_core::roles`), so a
/// frontend must not reword it. The store reports authorisation refusals as
/// `CoreError::InvalidInput`, which arrives as `ErrorKind::InvalidInput`, so
/// the class cannot be recovered from the error kind alone.
const VIEW_CHANNEL_DENIED: &str = "permission denied: view channel";

/// The stable refusal from the peer sync layer when a blob has no visible
/// channel. The classed error travels verbatim through the daemon.
const BLOB_NOT_VISIBLE: &str = "attachment is not visible in any channel";

/// Whether an error message is a channel-visibility refusal rather than a
/// missing or transient failure.
///
/// The daemon keeps these strings stable on purpose, so this is the one place
/// the GUI recognises a refusal class that the IPC error kind cannot express.
/// The check is a containment test because a store refusal arrives as
/// `invalid input: permission denied: view channel (...)`.
pub fn is_visibility_refusal(message: &str) -> bool {
    message.contains(VIEW_CHANNEL_DENIED) || message.contains(BLOB_NOT_VISIBLE)
}

/// The registry context a refused request belongs to, when the request tag
/// names one. It is only a hint: a class with no entry for the context falls
/// back to the class sentence in `ovvc-frontend`.
fn context_for_tag(tag: &RequestTag) -> Option<&'static str> {
    match tag {
        RequestTag::SetProfile | RequestTag::SetDisplayName => Some("profile"),
        RequestTag::CreateInvite(_) => Some("invite"),
        RequestTag::JoinGuild => Some("join"),
        RequestTag::Connect(_) | RequestTag::Disconnect(_) | RequestTag::Connection(_) => {
            Some("network")
        }
        RequestTag::AttachmentPreview { .. } => Some("attachment"),
        RequestTag::RoleWrite(_) => Some("roles"),
        RequestTag::VoiceJoin { .. }
        | RequestTag::VoiceLeave { .. }
        | RequestTag::SetVoiceState { .. }
        | RequestTag::Video { .. } => Some("voice control"),
        RequestTag::DmCall { .. }
        | RequestTag::DmControl { .. }
        | RequestTag::DmVoice { .. }
        | RequestTag::DmVoiceAudio { .. }
        | RequestTag::DmVoiceJoin { .. }
        | RequestTag::DmVoiceLeave { .. }
        | RequestTag::DmVoiceState { .. } => Some("dm call"),
        RequestTag::AudioDevices => Some("audio devices"),
        RequestTag::VideoOptions => Some("video"),
        RequestTag::VideoStatus => Some("video"),
        RequestTag::VoiceInput => Some("voice input"),
        _ => None,
    }
}

/// Why a downloaded attachment could not be fetched or written.
///
/// The bridge flattens an `IpcError` to its message on the download path; this
/// keeps the kind and the local write failures apart so the window can say
/// "not available to you" rather than "missing" for a visibility refusal.
#[derive(Debug)]
pub enum AttachmentSaveError {
    /// The daemon refused the fetch, or the fetch failed.
    Fetch(IpcError),
    /// The daemon answered with no bytes. The peer may have them later.
    Missing,
    /// The bytes arrived but could not be written to the local cache.
    Local(String),
}

/// The line the window shows when an attachment download fails.
pub fn attachment_save_message(name: &str, error: &AttachmentSaveError) -> String {
    match error {
        AttachmentSaveError::Fetch(error) if is_visibility_refusal(&error.message) => {
            format!("{name} is not available to you: {}", error.message)
        }
        AttachmentSaveError::Fetch(error) if error.kind == ovvc_ipc::ErrorKind::NotFound => {
            format!("{name} is missing: {}", error.message)
        }
        AttachmentSaveError::Fetch(error) => format!("could not fetch {name}: {}", error.message),
        AttachmentSaveError::Missing => {
            format!("{name} is missing: the daemon does not have these bytes yet")
        }
        AttachmentSaveError::Local(error) => format!("could not save {name}: {error}"),
    }
}

/// Which request a reply belongs to. The daemon allows several requests in
/// flight, so the tag is how a reply finds the piece of state it updates.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RequestTag {
    Identity,
    Guilds,
    Status,
    ChannelTree(GuildId),
    CreateCategory(GuildId),
    Members(GuildId),
    /// One page of the whole guild log, folded for roles and the audit view.
    GuildEvents(GuildId),
    /// One role or moderation write, answered with the signed event (or Unit
    /// for an override clear). The fold itself is driven by the live stream.
    RoleWrite(GuildId),
    HistoryBefore {
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
    },
    Unread(GuildId),
    Search(GuildId),
    JoinControl {
        guild_id: GuildId,
        session_id: SessionId,
    },
    CreateGuild,
    CreateChannel(GuildId),
    /// The daemon's answer to [`Op::CreateThread`]. The parent channel and
    /// message travel with the tag because `Reply::Channel` is a bare
    /// `ChannelMeta` and cannot name the message a thread was opened from.
    CreateThread {
        guild_id: GuildId,
        parent_channel: ChannelId,
        parent_message: EventId,
    },
    /// Threads under one parent channel, from [`Op::ListThreads`].
    ListThreads {
        guild_id: GuildId,
        parent_channel: ChannelId,
    },
    RenameChannel(GuildId),
    MoveChannel(GuildId),
    JoinGuild,
    CreateInvite(GuildId),
    Connection(GuildId),
    Connect(GuildId),
    Disconnect(GuildId),
    SendMessage,
    /// A post that carried staged files, tagged with the send id the composer
    /// allocated, so overlapping sends cannot clear each other's chips.
    SendRichMessage(u64),
    EditMessage,
    DeleteMessage,
    Reaction,
    MarkRead,
    SetDisplayName,
    /// One member's profile for the open profile dialog.
    MemberProfile {
        guild_id: GuildId,
        author: AuthorId,
    },
    SetProfile,
    /// Open or reopen a direct conversation with `peer`.
    OpenDirectMessage {
        peer: AuthorId,
    },
    /// Join, leave, or change the local flags of a voice call.
    VoiceJoin {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    VoiceLeave {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    SetVoiceState {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Start or stop the local camera or screen capture.
    Video {
        guild_id: GuildId,
        channel_id: ChannelId,
        source: VideoSourceKind,
        on: bool,
    },
    /// Every direct conversation in the local store.
    DirectMessages,
    /// Unread counts for one direct conversation, so its sidebar row can be
    /// badged without selecting the guild.
    DmUnread(GuildId),
    /// The direct-message window's own conversation list.
    DmConversations,
    /// Open or reopen a direct conversation for the DM window.
    DmOpen {
        peer: AuthorId,
    },
    /// One page of a direct conversation's history for the DM window.
    DmHistory {
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
    },
    /// A message posted from the DM window.
    DmSend,
    /// The DM page's own search, scoped to its conversation.
    DmSearch {
        guild_id: GuildId,
    },
    /// Start or rejoin the one-to-one call from the DM page.
    DmCall {
        guild_id: GuildId,
    },
    /// The DM call's control snapshot.
    DmControl {
        guild_id: GuildId,
        session_id: SessionId,
    },
    /// The DM call's voice snapshot.
    DmVoice {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// The DM call's audio counters.
    DmVoiceAudio {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// A join from the DM page.
    DmVoiceJoin {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// A leave from the DM page.
    DmVoiceLeave {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// A mute/deafen/PTT change from the DM page.
    DmVoiceState {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// One member's profile, fetched only to learn their avatar hash.
    AvatarProfile {
        guild_id: GuildId,
        author: AuthorId,
    },
    /// One avatar image blob, after a profile named its hash.
    AvatarBlob {
        hash: AttachmentId,
    },
    /// One image attachment preview blob.
    AttachmentPreview {
        hash: AttachmentId,
    },
    /// A blob upload for an avatar; the reply carries its hash so the app can
    /// publish the profile event.
    AvatarUpload {
        guild_id: GuildId,
        hash: AttachmentId,
        about: String,
        pronouns: String,
        links: Vec<String>,
    },
    SetPresence,
    NotificationSettings,
    SetNotificationSettings,
    /// The selected guild's policy read model.
    Policy(GuildId),
    /// The audio device list and the current capture and playback choice.
    AudioDevices,
    /// The camera and screen capture tuning.
    VideoOptions,
    /// What a running capture actually opened.
    VideoStatus,
    /// The local voice-input mode, sensitivity and processing toggles.
    VoiceInput,
    /// Leave a commune's roster.
    LeaveGuild {
        guild_id: GuildId,
    },
    /// Delete this device's local copy of a commune.
    DeleteGuild {
        guild_id: GuildId,
    },
    /// The local social settings, read.
    SocialSettings,
    /// Replace the local social settings.
    SetSocialSettings,
    /// The local relationship list.
    Friends,
    /// One friend request, answer or removal. The reply carries the event; the
    /// refreshed list arrives as `FriendsChanged`.
    FriendWrite,
    /// One local block or unblock. The reply carries the refreshed list.
    PeerBlock,
    Shutdown,
    Other,
}

/// A message from the async bridge into the UI thread.
#[derive(Debug)]
pub enum Message {
    Reply {
        tag: RequestTag,
        result: Result<Reply, IpcError>,
    },
    Event(DaemonEvent),
    DaemonState(ConnectionState),
    BridgeError(String),
    /// The event stream fell behind and dropped events, so the window asks the
    /// daemon for the selected guild's state again instead of waiting for the
    /// next reconnect.
    Resync,
    /// A file read off the disk, ready to be sent with the next message.
    AttachmentStaged {
        path: PathBuf,
        result: Result<StagedAttachment, String>,
    },
    /// A downloaded attachment written to the cache, or the reason it could
    /// not be fetched or written.
    AttachmentSaved {
        name: String,
        result: Result<PathBuf, AttachmentSaveError>,
    },
}

/// A file the composer will upload with its next message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagedAttachment {
    pub path: PathBuf,
    pub attachment: Attachment,
    pub bytes: Vec<u8>,
}

/// An intent produced by the UI layer and handled by the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Refresh,
    SelectGuild(GuildId),
    SelectChannel {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Re-ask for a channel whose last history load was refused. Used by the
    /// denied state, so a role change can be picked up without a restart.
    RetryChannelAccess {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    CreateGuild {
        name: String,
    },
    CreateChannelIn {
        guild_id: GuildId,
        name: String,
        kind: ChannelKind,
        parent: Option<ChannelId>,
    },
    CreateCategory {
        guild_id: GuildId,
        name: String,
    },
    RenameChannel {
        guild_id: GuildId,
        channel_id: ChannelId,
        name: String,
    },
    MoveChannel {
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
    },
    SendMessage {
        guild_id: GuildId,
        channel_id: ChannelId,
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
    },
    /// Send a message with files the composer has already read.
    SendRichMessage {
        guild_id: GuildId,
        channel_id: ChannelId,
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
        attachments: Vec<StagedAttachment>,
    },
    /// Read a file off the disk and stage it for the next send.
    StageAttachment {
        path: PathBuf,
    },
    ClearStagedAttachment {
        index: usize,
    },
    /// Fetch an attachment's bytes and open the local copy.
    OpenAttachment {
        guild_id: GuildId,
        attachment: Attachment,
    },
    EditMessage {
        guild_id: GuildId,
        target: EventId,
        body: String,
    },
    BeginEdit {
        event_id: EventId,
        body: String,
    },
    Reply {
        event_id: EventId,
    },
    /// Open one thread's channel. The thread itself is resolved from the
    /// daemon's thread list or its creation event, never guessed by the UI.
    OpenThread {
        guild_id: GuildId,
        thread_id: ChannelId,
    },
    /// Ask for a name before opening a thread under one message.
    BeginCreateThread {
        guild_id: GuildId,
        parent_channel: ChannelId,
        parent_message: EventId,
    },
    /// Create a thread once the reader has named it.
    CreateThread {
        guild_id: GuildId,
        parent_channel: ChannelId,
        parent_message: EventId,
        name: String,
    },
    DeleteMessage {
        guild_id: GuildId,
        target: EventId,
    },
    ToggleReaction {
        guild_id: GuildId,
        target: EventId,
        emoji: String,
        mine: bool,
    },
    LoadOlder {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    Search {
        guild_id: GuildId,
        query: String,
    },
    /// Open a search hit's channel and scroll the transcript to the message.
    OpenSearchHit {
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    },
    /// Join a voice channel's call.
    VoiceJoin {
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    },
    /// Hang up the local member's call.
    VoiceLeave {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Set push-to-talk, whether or not this window is in a call. The
    /// application owns the write and publishes it when there is a call.
    SetPushToTalk(bool),
    /// Set the master output volume for the local call, `0..=200` percent.
    SetOutputVolume(u16),
    /// Set one member's playback volume for the local call, `0..=200` percent.
    SetUserVolume {
        author: AuthorId,
        volume_percent: u16,
    },
    /// Start or stop the microphone loopback test in the local call.
    SetMicTest(bool),
    /// Publish the local member's three call flags. When this window is not in
    /// that call, the flags are only remembered for the next join.
    SetVoiceState {
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    },
    /// Start or stop the local camera or screen capture in a call.
    ToggleVideo {
        guild_id: GuildId,
        channel_id: ChannelId,
        source: VideoSourceKind,
        on: bool,
    },
    SetDisplayName {
        guild_id: GuildId,
        display_name: String,
    },
    /// Choose the daemon's capture and playback devices.
    SetAudioDevices {
        capture_device: String,
        playback_device: String,
    },
    /// Change camera/screen capture tuning.
    SetVideoOptions(VideoOptions),
    /// Replace the local voice-input mode, sensitivity and processing.
    SetVoiceInput(ovvc_ipc::VoiceInputSettings),
    /// Replace the daemon's local social settings.
    SetSocialSettings(SocialSettings),
    /// Ask for the current social settings and relationship list again.
    RefreshSocial,
    /// Leave a commune's roster.
    LeaveGuild {
        guild_id: GuildId,
    },
    /// Delete this device's local copy of a commune.
    DeleteGuild {
        guild_id: GuildId,
    },
    /// Append one friend request to a shared commune.
    SendFriendRequest {
        guild_id: GuildId,
        peer: AuthorId,
    },
    /// Accept, decline or remove a friendship from a shared commune.
    RespondFriendRequest {
        guild_id: GuildId,
        peer: AuthorId,
        accepted: bool,
    },
    /// Add or remove a local block.
    SetPeerBlocked {
        peer: AuthorId,
        blocked: bool,
    },
    /// Show one member's profile.
    OpenProfile {
        guild_id: GuildId,
        author: AuthorId,
    },
    /// Show one member's profile directly in edit mode.
    EditProfile {
        guild_id: GuildId,
        author: AuthorId,
    },
    /// Publish the trimmed profile drafts.
    SaveProfile {
        guild_id: GuildId,
        about: String,
        pronouns: String,
        links: Vec<String>,
        avatar: Option<AttachmentId>,
    },
    /// Open the native file picker for the avatar image.
    PickAvatar,
    /// Open the native file picker for an attachment.
    PickAttachment,
    /// Fetch the bytes for an image attachment preview.
    LoadAttachmentPreview {
        guild_id: GuildId,
        hash: AttachmentId,
    },
    /// Read and validate an avatar image from a path.
    SetAvatar {
        path: PathBuf,
    },
    /// Drop the avatar and go back to the identicon.
    ClearAvatar {
        guild_id: GuildId,
    },
    /// Open (or reopen) the direct conversation with a member of `context`.
    OpenDirectMessage {
        context: GuildId,
        peer: AuthorId,
    },
    /// Open the direct-message page in the main window.
    OpenDmWindow,
    /// Move the open direct-message page into its own viewport.
    DetachDmWindow,
    /// Return the detached direct-message window to the main page.
    ReattachDmWindow,
    /// Close the direct-message page or window.
    CloseDmWindow,
    /// Show one direct conversation in the DM page.
    SelectDm {
        guild_id: GuildId,
    },
    /// Show or hide the DM page's find field.
    ToggleDmSearch,
    /// Search the selected direct conversation.
    SearchDm {
        guild_id: GuildId,
        query: String,
    },
    /// Jump to one direct-conversation search hit in the DM transcript.
    OpenDmSearchHit {
        event_id: EventId,
    },
    /// Start or rejoin the one-to-one call from the DM page.
    StartDmCall {
        guild_id: GuildId,
    },
    /// Join the existing one-to-one call channel.
    DmVoiceJoin {
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    },
    /// Leave the one-to-one call.
    DmVoiceLeave {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Publish the local mute/deafen/PTT flags in the one-to-one call.
    DmSetVoiceState {
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    },
    /// Open or reopen a direct conversation from the DM window.
    OpenDmConversation {
        peer: AuthorId,
    },
    /// Send a message from the DM window's composer.
    SendDmMessage {
        guild_id: GuildId,
        channel_id: ChannelId,
        body: String,
    },
    CreateInvite {
        guild_id: GuildId,
    },
    SetPresence {
        guild_id: GuildId,
        status: PresenceStatus,
    },
    SetDesktopNotifications(bool),
    SetDoNotDisturb(bool),
    SetQuietHours(Option<QuietHours>),
    /// Re-read the settings the daemon holds, for a window that has been open
    /// while another frontend changed them.
    RefreshNotificationSettings,
    SetChannelMuted {
        channel_id: ChannelId,
        muted: bool,
    },
    /// Close the getting-started window and remember the chosen name.
    FinishWizard,
    /// Close the setup flow without applying anything, and remember that it
    /// was shown so it does not reopen on the next launch.
    CancelSetup,
    /// Change the global detail level and persist it for both frontends.
    SetDetailLevel(DetailLevel),
    SetStreamerMode(bool),
    SetReducedMotion(bool),
    SetMotionLevel(ovvc_frontend::MotionLevel),
    SetTextScale(ovvc_frontend::TextScale),
    SetIncreasedContrast(bool),
    SetDensity(ovvc_frontend::Density),
    JoinGuild {
        code: String,
    },
    /// Take the guild online with the addresses typed in the network tab.
    Connect {
        guild_id: GuildId,
    },
    Disconnect {
        guild_id: GuildId,
    },
    /// Create a role. The daemon allocates the role id and writes
    /// `hoist: false`; `hoist` is not part of `RoleWrite::Create`.
    CreateRole {
        guild_id: GuildId,
        name: String,
        colour: u32,
        position: u32,
        permissions: u64,
    },
    /// Replace a role definition, including a rename, recolour or move.
    ///
    /// `hoist` is not part of `RoleWrite::Update`: it is rendering-only and
    /// the daemon preserves the stored value on every update.
    UpdateRole {
        guild_id: GuildId,
        role_id: RoleId,
        name: String,
        colour: u32,
        position: u32,
        permissions: u64,
    },
    /// Tombstone a role. Overrides naming it stay and are inert.
    DeleteRole {
        guild_id: GuildId,
        role_id: RoleId,
    },
    AssignRole {
        guild_id: GuildId,
        role_id: RoleId,
        target: AuthorId,
    },
    RevokeRole {
        guild_id: GuildId,
        role_id: RoleId,
        target: AuthorId,
    },
    /// Set one role's allow/deny bits on one channel or category. A bit in
    /// both is normalised to deny by the daemon.
    SetRoleOverride {
        guild_id: GuildId,
        role_id: RoleId,
        target: ChannelId,
        allow: u64,
        deny: u64,
    },
    ClearRoleOverride {
        guild_id: GuildId,
        role_id: RoleId,
        target: ChannelId,
    },
    /// Re-read the selected commune's guild log, for a manual refresh after a
    /// refused or stale role view.
    RefreshRoles {
        guild_id: GuildId,
    },
    ShutdownDaemon,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReactionView {
    pub emoji: String,
    pub authors: Vec<AuthorId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyPreview {
    pub author: AuthorId,
    pub body: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageView {
    pub event_id: EventId,
    pub author: AuthorId,
    pub timestamp: u64,
    pub body: String,
    pub edited: bool,
    pub deleted: bool,
    pub reply_to: Option<ReplyPreview>,
    pub mentions: Vec<AuthorId>,
    /// Files announced by the message. The bytes are not here: they are
    /// content-addressed blobs that a frontend downloads on demand.
    pub attachments: Vec<Attachment>,
    pub reactions: Vec<ReactionView>,
}

impl MessageView {
    pub fn reacted_by(&self, emoji: &str, author: AuthorId) -> bool {
        self.reactions
            .iter()
            .any(|reaction| reaction.emoji == emoji && reaction.authors.contains(&author))
    }
}

/// Which overlay window is open. Only one at a time keeps the UI predictable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dialog {
    #[default]
    None,
    CreateGuild,
    CreateChannel,
    CreateCategory,
    /// Name a thread opened from one message.
    CreateThread,
    Join,
    Invite,
    ChannelSettings,
    /// A member's profile, with an edit mode when it is your own.
    Profile,
    /// Confirm leaving a commune; its history stays on this device.
    LeaveGuild,
    /// Confirm deleting this device's local copy of a commune.
    DeleteGuild,
    /// The in-memory error list. The only place an error is shown as an error;
    /// the status bar carries a count and the top strip carries notices only.
    Errors,
}

/// Which full-page view owns the window. The app chrome belongs to chat only;
/// settings, setup, the network map and diagnostics each replace the page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScreenView {
    #[default]
    Chat,
    /// Personal settings: profile, privacy, notifications, appearance,
    /// accessibility, voice, keybinds, language and advanced.
    Settings,
    /// Commune administration: overview, roles and plugins. A separate surface
    /// from personal settings; never mixed into the same window.
    CommuneSettings,
    NetworkMap,
    Diagnostics,
}

/// How much detail the whole client shows. The level is global, persisted in
/// the shared configuration directory and owned by `ovvc-frontend`.
pub use ovvc_frontend::DetailLevel;

/// Who owns a settings tab. Personal preferences follow the user; commune
/// preferences are shared with this commune.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsScope {
    #[default]
    User,
    Commune,
}

impl SettingsScope {
    pub const fn label(self) -> &'static str {
        match self {
            SettingsScope::User => "you",
            SettingsScope::Commune => "commune",
        }
    }
}

/// The tab open in the full-page settings view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    /// Identity and profile. Personal, follows the user.
    #[default]
    User,
    /// Direct-message, request and presence privacy. Personal.
    Privacy,
    /// Desktop alerts, do not disturb and quiet hours. Personal.
    Notifications,
    /// Appearance: palette, motion and layout. Personal.
    Preferences,
    /// Reading and motion accessibility. Personal.
    Accessibility,
    /// Input and output devices. Personal.
    VoiceVideo,
    /// Keys for voice and calls. Personal.
    Keybinds,
    /// Language, timezone and clock formats. Personal.
    Language,
    /// Diagnostics, the network map and developer tools. Personal.
    Advanced,
    /// Per-user network reachability and this device's transport addresses.
    Network,
    /// Commune lifecycle and administration. The commune surface's home.
    Overview,
    /// Role definitions, assignments and the audit view. Only offered when
    /// the commune has roles or this member can manage them.
    Roles,
    /// The design's plugin screens. There is no plugin host yet.
    #[cfg(feature = "unbacked-ui")]
    Plugins,
}

impl SettingsTab {
    /// The backed tabs every commune has, `you` scope first then `commune`
    /// scope. The gated plugin tab and the conditional roles tab are added by
    /// [`Self::tabs`].
    pub const ALL: [SettingsTab; 11] = [
        SettingsTab::User,
        SettingsTab::Privacy,
        SettingsTab::Notifications,
        SettingsTab::Preferences,
        SettingsTab::Accessibility,
        SettingsTab::VoiceVideo,
        SettingsTab::Keybinds,
        SettingsTab::Language,
        SettingsTab::Advanced,
        SettingsTab::Network,
        SettingsTab::Overview,
    ];

    /// Every tab this build and this commune show, in nav order: all `you`
    /// tabs, then all `commune` tabs.
    pub fn tabs(state: &AppState) -> Vec<SettingsTab> {
        #[allow(unused_mut)]
        let mut tabs = Self::ALL.to_vec();
        // The language tab is only a set of planned rows, so a release build
        // hides the section rather than showing an empty page.
        #[cfg(not(feature = "unbacked-ui"))]
        tabs.retain(|tab| *tab != SettingsTab::Language);
        if state.roles_visible() {
            tabs.push(SettingsTab::Roles);
        }
        #[cfg(feature = "unbacked-ui")]
        tabs.push(SettingsTab::Plugins);
        tabs
    }

    /// The tabs the given surface may show. Personal and commune settings are
    /// separate windows: neither can list the other's sections.
    pub fn tabs_for_scope(state: &AppState, scope: SettingsScope) -> Vec<SettingsTab> {
        Self::tabs(state)
            .into_iter()
            .filter(|tab| tab.scope() == scope)
            .collect()
    }

    pub const fn scope(self) -> SettingsScope {
        match self {
            SettingsTab::User
            | SettingsTab::Privacy
            | SettingsTab::Notifications
            | SettingsTab::Preferences
            | SettingsTab::Accessibility
            | SettingsTab::VoiceVideo
            | SettingsTab::Keybinds
            | SettingsTab::Language
            | SettingsTab::Advanced
            | SettingsTab::Network => SettingsScope::User,
            SettingsTab::Overview | SettingsTab::Roles => SettingsScope::Commune,
            #[cfg(feature = "unbacked-ui")]
            SettingsTab::Plugins => SettingsScope::Commune,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            SettingsTab::User => "profile",
            SettingsTab::Privacy => "privacy",
            SettingsTab::Notifications => "notifications",
            SettingsTab::Preferences => "appearance",
            SettingsTab::Accessibility => "accessibility",
            SettingsTab::VoiceVideo => "voice",
            SettingsTab::Keybinds => "keybinds",
            SettingsTab::Language => "language",
            SettingsTab::Advanced => "advanced",
            SettingsTab::Network => "network",
            SettingsTab::Overview => "overview",
            SettingsTab::Roles => "roles",
            #[cfg(feature = "unbacked-ui")]
            SettingsTab::Plugins => "plugins",
        }
    }
}

/// The settings row the contextual panel is describing. The tab is kept so a
/// tab switch starts again at that tab's first row instead of carrying a key
/// that is not on the new tab.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SettingsFocus {
    pub tab: SettingsTab,
    pub key: &'static str,
}

/// One page of the full-page setup flow. Nothing is assumed: every field is
/// empty or explicitly off until the user chooses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WizardStep {
    Identity,
    /// The first commune is created from the empty state now. The variant and
    /// its content are kept for the old setup tests and a direct entry.
    Commune,
    Profile,
    Theme,
    VoiceVideo,
    Network,
    Review,
    /// The design's plugins step. There is no plugin host yet.
    #[cfg(feature = "unbacked-ui")]
    Plugins,
}

impl WizardStep {
    /// The backed steps in design order. Commune is not part of the visible
    /// flow; the empty state creates or joins the first commune.
    pub const ALL: [WizardStep; 6] = [
        WizardStep::Identity,
        WizardStep::Profile,
        WizardStep::Theme,
        WizardStep::VoiceVideo,
        WizardStep::Network,
        WizardStep::Review,
    ];

    /// Every step this build shows, with the gated plugin step before review.
    pub fn steps() -> Vec<WizardStep> {
        #[allow(unused_mut)]
        let mut steps = Self::ALL.to_vec();
        #[cfg(feature = "unbacked-ui")]
        {
            steps.pop();
            steps.push(WizardStep::Plugins);
            steps.push(WizardStep::Review);
        }
        steps
    }

    pub const fn label(self) -> &'static str {
        match self {
            WizardStep::Identity => "identity",
            WizardStep::Commune => "commune",
            WizardStep::Profile => "avatar and bio",
            WizardStep::Theme => "theme",
            WizardStep::VoiceVideo => "voice and video",
            WizardStep::Network => "network and privacy",
            WizardStep::Review => "review",
            #[cfg(feature = "unbacked-ui")]
            WizardStep::Plugins => "plugins",
        }
    }

    /// One-based position in this build's step list.
    pub fn index(self) -> usize {
        Self::steps()
            .iter()
            .position(|step| *step == self)
            .map(|index| index + 1)
            .unwrap_or(1)
    }

    pub fn from_index(index: usize) -> Self {
        Self::steps()
            .get(index.saturating_sub(1))
            .copied()
            .unwrap_or(WizardStep::Review)
    }

    pub fn next(self) -> Self {
        Self::from_index((self.index() + 1).min(Self::steps().len()))
    }

    pub fn previous(self) -> Self {
        Self::from_index(self.index().saturating_sub(1).max(1))
    }
}

/// What the setup flow does about the first commune: start one here, or join
/// one a friend already runs. It is the only step that changes what the
/// daemon creates, so it is asked once and never guessed in the background.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WizardCommune {
    #[default]
    Create,
    Join,
}

impl WizardCommune {
    pub const fn label(self) -> &'static str {
        match self {
            WizardCommune::Create => "start a commune",
            WizardCommune::Join => "join a friend",
        }
    }
}

/// One decoded camera or screen stream for the call this window is in.
#[derive(Default)]
pub struct VideoPreview {
    /// Encoded units for the decoder thread. Dropping it stops that thread.
    units: Option<std::sync::mpsc::SyncSender<EncodedUnit>>,
    /// Decoded frames and errors from the decoder thread.
    decoded: Option<std::sync::mpsc::Receiver<DecodeMessage>>,
    pub width: u32,
    pub height: u32,
    /// The latest decoded RGBA frame, uploaded by the UI on the next draw.
    pub latest: Option<Vec<u8>>,
    /// Bumped for every decoded frame so the UI knows to re-upload.
    pub version: u64,
    /// The egui texture holding the latest frame, when a window is drawing.
    #[cfg(feature = "ui")]
    pub texture: Option<egui::TextureHandle>,
    #[cfg(feature = "ui")]
    pub texture_version: u64,
    pub error: Option<String>,
}

struct DecodedFrame {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

enum DecodeMessage {
    Frame(DecodedFrame),
    Error(String),
}

impl std::fmt::Debug for VideoPreview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VideoPreview")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("version", &self.version)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl VideoPreview {
    /// Start the decoder on its own thread so the UI never blocks on FFmpeg.
    fn start_worker(&mut self, width: u32, height: u32) {
        let (unit_tx, unit_rx) = std::sync::mpsc::sync_channel::<EncodedUnit>(8);
        let (message_tx, message_rx) = std::sync::mpsc::sync_channel::<DecodeMessage>(2);
        let settings = DecoderSettings {
            width,
            height,
            frame_rate_num: 30,
            frame_rate_den: 1,
            pixel_format: DecoderPixelFormat::Rgba,
            queue_depth: 4,
        };
        let spawned = std::thread::Builder::new()
            .name("ovvc-gui-video-decode".to_string())
            .spawn(move || {
                let mut decoder = match VideoDecoder::new(settings) {
                    Ok(decoder) => decoder,
                    Err(error) => {
                        let _ = message_tx.try_send(DecodeMessage::Error(error.to_string()));
                        return;
                    }
                };
                for unit in unit_rx {
                    match decoder.push(unit) {
                        Ok(frames) => {
                            let Some(frame) = frames.into_iter().last() else {
                                continue;
                            };
                            let message = DecodeMessage::Frame(DecodedFrame {
                                width: frame.width,
                                height: frame.height,
                                data: frame.data,
                            });
                            match message_tx.try_send(message) {
                                Ok(()) => {}
                                Err(std::sync::mpsc::TrySendError::Full(_)) => {}
                                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
                            }
                        }
                        Err(error) => {
                            let _ = message_tx.try_send(DecodeMessage::Error(error.to_string()));
                            return;
                        }
                    }
                }
            });
        match spawned {
            Ok(_) => {
                self.units = Some(unit_tx);
                self.decoded = Some(message_rx);
                self.width = width;
                self.height = height;
                self.error = None;
            }
            Err(error) => {
                self.error = Some(format!("could not start the video decoder thread: {error}"));
            }
        }
    }

    fn stop_worker(&mut self) {
        self.units = None;
        self.decoded = None;
        self.latest = None;
        #[cfg(feature = "ui")]
        {
            self.texture = None;
        }
    }

    fn apply_decoded(&mut self, frame: DecodedFrame) {
        self.width = frame.width;
        self.height = frame.height;
        self.latest = Some(frame.data);
        self.version = self.version.wrapping_add(1);
    }
}

/// The window's voice state: the call it is in, the snapshot per channel, the
/// audio counters for the local member, and the three flags it publishes.
///
/// The daemon owns the call. This only mirrors what the control snapshot and
/// the `Voice`/`VoiceAudio` events last reported, so a stale window can always
/// be corrected by the next event.
#[derive(Debug)]
pub struct VoiceUi {
    /// The guild and channel of the call the local member joined, if any.
    pub guild: Option<GuildId>,
    pub channel: Option<ChannelId>,
    /// The latest call snapshot per channel in the selected guild. Calls the
    /// local member is not in are kept too, so a selected voice channel can
    /// show its roster and a JOIN button.
    pub snapshots: HashMap<ChannelId, VoiceSnapshot>,
    /// The daemon's counters for the local member's audio device.
    pub audio: Option<VoiceAudioStats>,
    /// The decoded camera and screen streams for the local call, keyed by
    /// author and source.
    pub videos: HashMap<(AuthorId, VideoSourceKind), VideoPreview>,
    /// The last WebRTC failure the daemon reported for the local call. It is
    /// kept here so the VOICE panel can show the media path's own error even
    /// when the window has moved on to another channel.
    pub error: Option<String>,
    pub muted: bool,
    pub deafened: bool,
    pub push_to_talk: bool,
    /// The master output volume sent to the daemon, `0..=200` percent.
    pub output_volume_percent: u16,
    /// The local voice-input mode, sensitivity and capture processing, as the
    /// daemon stores them. A join reads this before it opens the microphone.
    pub input: ovvc_ipc::VoiceInputSettings,
    /// A voice-input read is outstanding, or the daemon has not answered yet.
    pub input_stale: bool,
    /// Per-author playback volume for the current call, `0..=200` percent.
    /// A missing author plays at 100. It is sent to the daemon and applied to
    /// that member's frames in the mix.
    pub user_volumes: HashMap<AuthorId, u16>,
    /// The microphone loopback test is running in the current call.
    pub mic_test: bool,
    /// The design-review source picker is open. Gated behind `unbacked-ui` in
    /// the UI because the daemon cannot enumerate displays or windows.
    pub source_picker_open: bool,
    /// The shared screen is shown over the whole window.
    pub screen_fullscreen: bool,
}

impl Default for VoiceUi {
    fn default() -> Self {
        Self {
            guild: None,
            channel: None,
            snapshots: HashMap::new(),
            audio: None,
            videos: HashMap::new(),
            error: None,
            muted: false,
            deafened: false,
            push_to_talk: false,
            output_volume_percent: 100,
            input: ovvc_ipc::VoiceInputSettings::default(),
            input_stale: true,
            user_volumes: HashMap::new(),
            mic_test: false,
            source_picker_open: false,
            screen_fullscreen: false,
        }
    }
}

impl VoiceUi {
    pub fn joined(&self) -> bool {
        self.channel.is_some()
    }

    /// Forget the local call. Cached snapshots stay so a channel still shows
    /// the people who remained after this member left.
    pub fn clear_call(&mut self) {
        self.guild = None;
        self.channel = None;
        self.audio = None;
        self.videos.clear();
        self.error = None;
        self.mic_test = false;
        self.source_picker_open = false;
        self.screen_fullscreen = false;
    }

    /// Forget the local call and every cached snapshot, for a guild switch.
    pub fn clear_all(&mut self) {
        self.clear_call();
        self.snapshots.clear();
    }

    /// Merge a control snapshot's voice entries into the cache.
    ///
    /// The daemon keeps a separate control session per voice channel, so a
    /// snapshot normally carries one call, and the guild session carries none.
    /// A snapshot therefore adds or refreshes calls but never clears the rest,
    /// and an ended call is removed by its `Voice` event instead.
    pub fn apply_control(&mut self, calls: &[VoiceSnapshot]) {
        for call in calls {
            self.snapshots.insert(call.channel_id, call.clone());
        }
    }

    /// The last state this window read for the local member, used to preserve
    /// speaking, video and screen share when only one flag changes.
    pub fn local_state(&self, author: AuthorId) -> VoiceMemberState {
        self.channel
            .and_then(|channel| self.snapshots.get(&channel))
            .and_then(|snapshot| {
                snapshot
                    .members
                    .iter()
                    .find(|member| member.author == author)
                    .map(|member| member.state)
            })
            .unwrap_or_default()
    }

    /// The full member state to publish, keeping flags the GUI does not own.
    pub fn member_state(&self, previous: VoiceMemberState) -> VoiceMemberState {
        VoiceMemberState {
            muted: self.muted,
            deafened: self.deafened,
            push_to_talk: self.push_to_talk,
            ..previous
        }
    }

    /// Drop previews for members who left or stopped sharing.
    pub fn prune_videos(&mut self, snapshot: &VoiceSnapshot) {
        self.videos.retain(|(author, source), _| {
            snapshot.members.iter().any(|member| {
                member.author == *author
                    && match source {
                        VideoSourceKind::Camera => member.state.video,
                        VideoSourceKind::Screen => member.state.screen_share,
                    }
            })
        });
    }

    /// Feed one complete encoded frame to its decoder.
    ///
    /// A decoder starts only on a keyframe, so joining a stream in the middle
    /// of a GOP waits for the next one. A resolution change retires the old
    /// decoder and waits for the next keyframe.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_video_frame(
        &mut self,
        author: AuthorId,
        source: VideoSourceKind,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        keyframe: bool,
        payload: Vec<u8>,
    ) {
        let preview = self.videos.entry((author, source)).or_default();
        if preview.units.is_none() {
            if !keyframe {
                return;
            }
            preview.start_worker(width, height);
        } else if preview.width != width || preview.height != height {
            // A new resolution needs a new decoder; wait for its next keyframe.
            preview.stop_worker();
            return;
        }
        if let Some(units) = &preview.units {
            let unit = EncodedUnit {
                timestamp_us: timestamp_ms.saturating_mul(1000),
                keyframe,
                payload,
            };
            match units.try_send(unit) {
                Ok(()) => {}
                Err(std::sync::mpsc::TrySendError::Full(_)) => {
                    // The decoder is behind. A display-only stream can drop a
                    // unit and let the next keyframe repair the picture.
                }
                Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
                    preview.error = Some("the video decoder stopped".to_string());
                    preview.units = None;
                }
            }
        }
        let mut messages = Vec::new();
        if let Some(decoded) = &preview.decoded {
            while let Ok(message) = decoded.try_recv() {
                messages.push(message);
            }
        }
        for message in messages {
            match message {
                DecodeMessage::Frame(frame) => preview.apply_decoded(frame),
                DecodeMessage::Error(error) => {
                    preview.error = Some(error);
                    preview.stop_worker();
                }
            }
        }
    }
}

/// The section of the Friends/DM rail that is selected.
///
/// The rail reads the one friend list the daemon already returns and keeps the
/// filter local. No row is fabricated: a missing relationship stays out of
/// every section, and a missing presence or last-seen field is shown as
/// unavailable rather than guessed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FriendsSection {
    /// Accepted friends, whatever their presence.
    #[default]
    All,
    /// Accepted friends whose presence is online.
    Online,
    /// Incoming and outgoing requests that have not settled.
    Pending,
    /// Locally blocked people.
    Blocked,
}

impl FriendsSection {
    pub const ALL: [Self; 4] = [Self::All, Self::Online, Self::Pending, Self::Blocked];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Online => "online",
            Self::Pending => "pending",
            Self::Blocked => "blocked",
        }
    }

    /// The accessible name for the tab. The visible text is only `[ label ]`,
    /// so a screen reader hears which rail section the button selects.
    pub fn accessible(self) -> String {
        format!("friends: {}", self.label())
    }
}

/// Online first, then away, do-not-disturb and offline. This is a rail sort
/// order, not a claim about a peer's real status.
fn presence_rank(status: PresenceStatus) -> u8 {
    match status {
        PresenceStatus::Online => 0,
        PresenceStatus::Away => 1,
        PresenceStatus::DoNotDisturb => 2,
        PresenceStatus::Offline => 3,
    }
}

/// The direct-message window's own selection and transcript.
///
/// The commune window keeps its own `selected_guild`, `selected_channel` and
/// message window. A DM reply must never land in the commune transcript, so
/// this state carries the conversation list, the open peer and the messages
/// separately.
#[derive(Debug, Default)]
pub struct DmWindowState {
    pub open: bool,
    /// Draw the same page in a second viewport instead of the main window.
    pub detached: bool,
    /// Raise and focus the viewport on the next frame after opening it.
    pub focus: bool,
    /// Ask the app for the selected conversation's channel tree.
    pub channel_requested: bool,
    pub conversations: Vec<DirectConversation>,
    /// The Friends/DM rail's filter. It survives a conversation change so the
    /// list does not jump back to `All` when someone opens a DM.
    pub friends_section: FriendsSection,
    pub selected: Option<GuildId>,
    pub channel: Option<ChannelId>,
    pub messages: Vec<MessageView>,
    pub loaded_channel: Option<ChannelId>,
    pub unread: HashMap<GuildId, usize>,
    pub stale: bool,
    /// A history request is in flight for the selected conversation.
    pub history_loading: bool,
    /// The message being composed in the DM window.
    pub composer: String,
    /// The page's own find, kept apart from the commune's search.
    pub search_open: bool,
    pub search_query: String,
    pub searching: bool,
    pub searched_query: Option<String>,
    pub search_hits: Vec<SearchHit>,
    /// The scan reached its bound before the oldest event, so older matches
    /// may exist. The results view says so rather than implying none.
    pub search_more: bool,
    /// A hit the page asked to open, scrolled to once the transcript draws.
    pub jump_to: Option<EventId>,
    /// The one-to-one call started from the page, kept apart from the
    /// commune's `voice` state so neither can overwrite the other.
    pub call_channel: Option<ChannelId>,
    pub call_voice: Option<VoiceSnapshot>,
    pub call_control: Option<ControlSnapshot>,
    pub call_audio: Option<VoiceAudioStats>,
    /// The registry id of the last refused direct call. The bar resolves it
    /// back through `error_code_by_id` and shows the code and title, never the
    /// raw daemon message.
    pub call_code: Option<&'static str>,
    /// Ask the app for the call's control, voice and audio after a start.
    pub call_refresh: bool,
    /// The selected conversation's event window, so edits and reactions fold
    /// the same way they do in a channel.
    pub events: Vec<SignedEvent>,
}

impl DmWindowState {
    /// Open the direct-message page in the main window.
    pub fn open_window(&mut self) {
        self.open = true;
        self.detached = false;
        self.focus = false;
        self.stale = true;
    }

    /// Move the open page into its own viewport.
    pub fn detach(&mut self) {
        self.open = true;
        self.detached = true;
        self.focus = true;
    }

    /// Return the detached window to the page in the main window.
    pub fn reattach(&mut self) {
        self.detached = false;
        self.focus = false;
    }

    /// Close the page or window without discarding the conversation list.
    pub fn close_window(&mut self) {
        self.open = false;
        self.detached = false;
        self.focus = false;
    }

    /// Select a conversation and clear the previous transcript.
    pub fn select(&mut self, guild_id: GuildId) {
        self.selected = Some(guild_id);
        self.channel = None;
        self.messages.clear();
        self.events.clear();
        self.composer.clear();
        self.loaded_channel = None;
        self.history_loading = false;
        self.search_open = false;
        self.search_query.clear();
        self.search_hits.clear();
        self.searching = false;
        self.searched_query = None;
        self.jump_to = None;
        self.call_channel = None;
        self.call_voice = None;
        self.call_control = None;
        self.call_audio = None;
        self.call_code = None;
        self.call_refresh = false;
    }
}

/// Why a role write cannot be offered when the daemon lacks
/// `CAP_ROLE_WRITE`. Shared by the editor and the action dispatcher so the
/// refusal and the disabled tooltip read the same.
pub const ROLE_WRITE_MISSING: &str = "this build cannot save roles; the view is read-only";

/// One role or moderation event, kept for the read-only audit view.
///
/// The name the event carried is stored at fold time: a role may be renamed or
/// deleted later, and the audit line must name what the actor did then, not
/// what the row says now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditEntry {
    pub at: u64,
    pub actor: AuthorId,
    pub kind: AuditKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuditKind {
    RoleCreated {
        role_id: RoleId,
        name: String,
        permissions: u64,
    },
    RoleUpdated {
        role_id: RoleId,
        name: String,
    },
    RoleDeleted {
        role_id: RoleId,
        name: String,
    },
    RoleAssigned {
        role_id: RoleId,
        role_name: String,
        target: AuthorId,
    },
    RoleRevoked {
        role_id: RoleId,
        role_name: String,
        target: AuthorId,
    },
    OverrideSet {
        role_id: RoleId,
        role_name: String,
        channel: ChannelId,
        allow: u64,
        deny: u64,
    },
    OverrideCleared {
        role_id: RoleId,
        role_name: String,
        channel: ChannelId,
    },
    MemberKicked {
        target: AuthorId,
        reason: String,
    },
    MemberBanned {
        target: AuthorId,
        until: Option<u64>,
        reason: String,
    },
    MemberTimedOut {
        target: AuthorId,
        until: u64,
        reason: String,
    },
    MessagesPurged {
        target: EventId,
        reason: String,
    },
    OwnershipTransferred {
        target: AuthorId,
    },
}

/// How many audit rows the view keeps. The log is append-only on the daemon;
/// the GUI only needs a readable recent window.
pub const ROLE_AUDIT_ROWS: usize = 200;

/// The selected guild's role definitions, assignments, channel overrides and
/// audit window, folded from the guild event log.
///
/// The GUI never invents role policy: [`Self::bits_for`] calls the same pure
/// `ovvc_core::roles` function the daemon enforces, and every write is an
/// [`Action`] the application turns into a daemon request. The store keeps the
/// authoritative rows; this is the read model behind the editor.
#[derive(Clone, Debug, Default)]
pub struct RoleState {
    /// Real roles from the log, in list order. `@everyone` is `everyone`.
    pub roles: Vec<Role>,
    /// The implicit role, materialised from `DEFAULT_EVERYONE` until a
    /// `RoleUpdated` names its derived id.
    pub everyone: Option<Role>,
    /// Held roles per author, including the derived `@everyone` id.
    pub assignments: HashMap<AuthorId, HashSet<RoleId>>,
    /// Overrides per channel or category, keyed by their role.
    pub overrides: HashMap<ChannelId, HashMap<RoleId, RoleOverride>>,
    /// Newest last, capped at [`ROLE_AUDIT_ROWS`].
    pub audit: Vec<AuditEntry>,
    /// Where the next `EventsAfter` page starts, and whether one is wanted.
    pub next_cursor: Option<SyncCursor>,
    pub loading: bool,
    pub loaded: bool,
    /// The daemon refused or does not support the guild log read, so the view
    /// is incomplete. The tab says so instead of pretending it is empty.
    pub failed: bool,
    /// Pages already folded, so a broken peer cannot make one guild walk an
    /// unbounded log every frame.
    pub pages: u32,
    /// Definition clocks, assignment clocks and override clocks. A peer may
    /// deliver an older event after a newer one, so the fold keeps
    /// `(lamport, event_id)` and ignores anything not strictly newer.
    role_clock: HashMap<RoleId, (u64, EventId)>,
    assign_clock: HashMap<(RoleId, AuthorId), (u64, EventId)>,
    override_clock: HashMap<(ChannelId, RoleId), (u64, EventId)>,
    /// Audit event ids already folded, so the initial page and the live
    /// stream cannot show one action twice.
    audit_seen: HashSet<EventId>,
    /// Editor selection and drafts. These are presentation-only and never
    /// leave the window until an action is emitted.
    pub selected_role: Option<RoleId>,
    pub override_channel: Option<ChannelId>,
    pub draft_name: String,
    pub draft_colour: u32,
    pub rename_to: String,
    /// A delete that is waiting for its second click.
    pub delete_confirm: Option<RoleId>,
    /// One line explaining why the tab is not editable, when a read failed.
    pub note: Option<String>,
}

impl RoleState {
    /// The `@everyone` definition for `guild_id`.
    pub fn everyone(&self, guild_id: GuildId) -> Role {
        self.everyone.clone().unwrap_or(Role {
            id: everyone_role_id(guild_id),
            name: "@everyone".to_string(),
            colour: 0,
            position: 0,
            permissions: DEFAULT_EVERYONE,
            hoist: false,
        })
    }

    /// Real roles, highest position first, with role-id ties broken the same
    /// way `Rank` breaks them so the list and the hierarchy agree.
    pub fn sorted(&self) -> Vec<Role> {
        let mut roles = self.roles.clone();
        roles.sort_by(|a, b| {
            b.position
                .cmp(&a.position)
                .then_with(|| b.id.to_string().cmp(&a.id.to_string()))
        });
        roles
    }

    pub fn role(&self, role_id: RoleId) -> Option<&Role> {
        self.roles.iter().find(|role| role.id == role_id)
    }

    pub fn role_name(&self, guild_id: GuildId, role_id: RoleId) -> String {
        if role_id == everyone_role_id(guild_id) {
            let everyone = self.everyone(guild_id);
            if everyone.name.trim().is_empty() {
                return "@everyone".to_string();
            }
            return everyone.name;
        }
        self.role(role_id)
            .map(|role| role.name.clone())
            .unwrap_or_else(|| short_id(&role_id.to_string()))
    }

    /// The roles `author` holds, including `@everyone` (§2.3).
    pub fn held(&self, guild_id: GuildId, author: AuthorId) -> Vec<Role> {
        let everyone = self.everyone(guild_id);
        let everyone_id = everyone.id;
        let mut roles = vec![everyone];
        if let Some(held) = self.assignments.get(&author) {
            for role_id in held {
                if *role_id == everyone_id {
                    continue;
                }
                if let Some(role) = self.role(*role_id)
                    && !roles.iter().any(|held| held.id == role.id)
                {
                    roles.push(role.clone());
                }
            }
        }
        roles
    }

    /// The overrides that apply to `channel` and its parent category.
    fn overrides_for(
        &self,
        channel: Option<ChannelId>,
        category: Option<ChannelId>,
    ) -> Vec<RoleOverride> {
        let mut overrides = Vec::new();
        if let Some(channel) = channel
            && let Some(rows) = self.overrides.get(&channel)
        {
            overrides.extend(rows.values().cloned());
        }
        if let Some(category) = category
            && let Some(rows) = self.overrides.get(&category)
        {
            overrides.extend(rows.values().cloned());
        }
        overrides
    }

    /// The bits `author` holds at guild level, or in one channel.
    pub fn bits_for(
        &self,
        guild_id: GuildId,
        founder: Option<AuthorId>,
        author: AuthorId,
        channel: Option<ChannelId>,
        category: Option<ChannelId>,
    ) -> u64 {
        let held = self.held(guild_id, author);
        let overrides = self.overrides_for(channel, category);
        effective_permissions(
            founder == Some(author),
            &held,
            &overrides,
            channel,
            category,
        )
    }

    /// The highest real role `author` holds, or `None` (§2.6).
    pub fn highest(&self, guild_id: GuildId, author: AuthorId) -> Option<Rank> {
        let held = self.held(guild_id, author);
        highest_rank(guild_id, &held)
    }

    /// The roles this author may assign or revoke.
    pub fn assignable(
        &self,
        guild_id: GuildId,
        founder: Option<AuthorId>,
        actor: AuthorId,
        bits: u64,
        highest: Option<Rank>,
    ) -> Vec<Role> {
        let is_founder = founder == Some(actor);
        self.sorted()
            .into_iter()
            .filter(|role| can_manage_role(is_founder, bits, highest, guild_id, role))
            .collect()
    }

    /// Whether this actor may create a role carrying `position` and `bits`.
    pub fn can_create(
        &self,
        guild_id: GuildId,
        founder: Option<AuthorId>,
        actor: AuthorId,
        bits: u64,
        position: u32,
        permissions: u64,
    ) -> bool {
        let is_founder = founder == Some(actor);
        let highest = self.highest(guild_id, actor);
        // A fresh id only has to be distinguishable from `@everyone`; the
        // daemon allocates the real one when it signs the event.
        let placeholder = RoleId([0; 16]);
        can_manage_definition(
            is_founder,
            guild_id,
            bits,
            highest,
            placeholder,
            position.min(MAX_ROLE_POSITION),
            permissions,
        )
    }

    /// The top role colour for an author, used as the member-name accent.
    pub fn top_role_colour(&self, guild_id: GuildId, author: AuthorId) -> Option<u32> {
        self.held(guild_id, author)
            .into_iter()
            .filter(|role| role.id != everyone_role_id(guild_id))
            .filter(|role| role.colour != 0)
            .max_by(|a, b| {
                a.position
                    .cmp(&b.position)
                    .then_with(|| a.id.to_string().cmp(&b.id.to_string()))
            })
            .map(|role| role.colour)
    }

    fn clock_accepts(
        clock: &HashMap<RoleId, (u64, EventId)>,
        key: RoleId,
        lamport: u64,
        event_id: EventId,
    ) -> bool {
        clock
            .get(&key)
            .is_none_or(|(seen, id)| (*seen, *id) < (lamport, event_id))
    }

    /// Fold one signed guild event. Returns `true` when it was a role or
    /// moderation event this view understands.
    pub fn apply_event(&mut self, guild_id: GuildId, event: &SignedEvent) -> bool {
        let Ok(event_id) = event.id() else {
            return false;
        };
        let lamport = event.body.lamport;
        let actor = event.body.author;
        let at = event.body.timestamp;
        let everyone_id = everyone_role_id(guild_id);
        let mut audit = None;

        match &event.body.kind {
            EventKind::RoleCreated {
                role_id,
                name,
                colour,
                position,
                permissions,
                hoist,
            }
            | EventKind::RoleUpdated {
                role_id,
                name,
                colour,
                position,
                permissions,
                hoist,
            } => {
                let created = matches!(event.body.kind, EventKind::RoleCreated { .. });
                let role = Role {
                    id: *role_id,
                    name: name.clone(),
                    colour: *colour,
                    position: (*position).min(MAX_ROLE_POSITION),
                    permissions: *permissions,
                    hoist: *hoist,
                };
                if Self::clock_accepts(&self.role_clock, *role_id, lamport, event_id) {
                    self.role_clock.insert(*role_id, (lamport, event_id));
                    if *role_id == everyone_id {
                        self.everyone = Some(role);
                    } else {
                        match self.roles.iter_mut().find(|held| held.id == *role_id) {
                            Some(held) => *held = role,
                            None => self.roles.push(role),
                        }
                    }
                    audit = Some(if created {
                        AuditKind::RoleCreated {
                            role_id: *role_id,
                            name: name.clone(),
                            permissions: *permissions,
                        }
                    } else {
                        AuditKind::RoleUpdated {
                            role_id: *role_id,
                            name: name.clone(),
                        }
                    });
                }
            }
            EventKind::RoleDeleted { role_id } => {
                if *role_id != everyone_id
                    && Self::clock_accepts(&self.role_clock, *role_id, lamport, event_id)
                {
                    self.role_clock.insert(*role_id, (lamport, event_id));
                    let name = self
                        .role(*role_id)
                        .map(|role| role.name.clone())
                        .unwrap_or_else(|| short_id(&role_id.to_string()));
                    self.roles.retain(|role| role.id != *role_id);
                    // Assignments and overrides stay: a deleted role is inert
                    // (§2.4 rule 3) and a re-created id inherits them.
                    audit = Some(AuditKind::RoleDeleted {
                        role_id: *role_id,
                        name,
                    });
                }
            }
            EventKind::RoleAssigned { role_id, target } => {
                let key = (*role_id, *target);
                let accepts = self
                    .assign_clock
                    .get(&key)
                    .is_none_or(|(seen, id)| (*seen, *id) < (lamport, event_id));
                if accepts && *role_id != everyone_id {
                    self.assign_clock.insert(key, (lamport, event_id));
                    self.assignments
                        .entry(*target)
                        .or_default()
                        .insert(*role_id);
                    audit = Some(AuditKind::RoleAssigned {
                        role_id: *role_id,
                        role_name: self.role_name(guild_id, *role_id),
                        target: *target,
                    });
                }
            }
            EventKind::RoleRevoked { role_id, target } => {
                let key = (*role_id, *target);
                let accepts = self
                    .assign_clock
                    .get(&key)
                    .is_none_or(|(seen, id)| (*seen, *id) < (lamport, event_id));
                if accepts {
                    self.assign_clock.insert(key, (lamport, event_id));
                    if let Some(held) = self.assignments.get_mut(target) {
                        held.remove(role_id);
                    }
                    audit = Some(AuditKind::RoleRevoked {
                        role_id: *role_id,
                        role_name: self.role_name(guild_id, *role_id),
                        target: *target,
                    });
                }
            }
            EventKind::ChannelOverrideSet {
                role_id,
                target,
                allow,
                deny,
            } => {
                let key = (*target, *role_id);
                let accepts = self
                    .override_clock
                    .get(&key)
                    .is_none_or(|(seen, id)| (*seen, *id) < (lamport, event_id));
                if accepts {
                    self.override_clock.insert(key, (lamport, event_id));
                    // Canonicalise the same way the write path does: a bit in
                    // both allow and deny is a deny.
                    let deny = *deny;
                    let allow = *allow & !deny;
                    self.overrides.entry(*target).or_default().insert(
                        *role_id,
                        RoleOverride {
                            role_id: *role_id,
                            target: *target,
                            allow,
                            deny,
                        },
                    );
                    audit = Some(AuditKind::OverrideSet {
                        role_id: *role_id,
                        role_name: self.role_name(guild_id, *role_id),
                        channel: *target,
                        allow,
                        deny,
                    });
                }
            }
            EventKind::ChannelOverrideCleared { role_id, target } => {
                let key = (*target, *role_id);
                let accepts = self
                    .override_clock
                    .get(&key)
                    .is_none_or(|(seen, id)| (*seen, *id) < (lamport, event_id));
                if accepts {
                    self.override_clock.insert(key, (lamport, event_id));
                    if let Some(rows) = self.overrides.get_mut(target) {
                        rows.remove(role_id);
                    }
                    audit = Some(AuditKind::OverrideCleared {
                        role_id: *role_id,
                        role_name: self.role_name(guild_id, *role_id),
                        channel: *target,
                    });
                }
            }
            EventKind::MemberKicked { target, reason } => {
                audit = Some(AuditKind::MemberKicked {
                    target: *target,
                    reason: reason.clone(),
                });
            }
            EventKind::MemberBanned {
                target,
                until,
                reason,
            } => {
                audit = Some(AuditKind::MemberBanned {
                    target: *target,
                    until: *until,
                    reason: reason.clone(),
                });
            }
            EventKind::MemberTimedOut {
                target,
                until,
                reason,
            } => {
                audit = Some(AuditKind::MemberTimedOut {
                    target: *target,
                    until: *until,
                    reason: reason.clone(),
                });
            }
            EventKind::MessagePurged { target, reason } => {
                audit = Some(AuditKind::MessagesPurged {
                    target: *target,
                    reason: reason.clone(),
                });
            }
            EventKind::OwnershipTransferred { target } => {
                audit = Some(AuditKind::OwnershipTransferred { target: *target });
            }
            _ => return false,
        }

        if let Some(kind) = audit
            && self.audit_seen.insert(event_id)
        {
            self.audit.push(AuditEntry { at, actor, kind });
            if self.audit.len() > ROLE_AUDIT_ROWS {
                let excess = self.audit.len() - ROLE_AUDIT_ROWS;
                self.audit.drain(0..excess);
            }
        }
        true
    }
}

/// Why an audit line has no useful reason text.
fn reason_line(reason: &str) -> String {
    let trimmed = reason.trim();
    if trimmed.is_empty() {
        "no reason given".to_string()
    } else if trimmed.chars().count() > 72 {
        let mut out: String = trimmed.chars().take(69).collect();
        out.push_str("...");
        out
    } else {
        trimmed.to_string()
    }
}

/// The permission groups the role editor draws, in reading order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionGroup {
    Access,
    Messages,
    Members,
    Commune,
    Voice,
    Administration,
}

impl PermissionGroup {
    pub const ALL: [PermissionGroup; 6] = [
        PermissionGroup::Access,
        PermissionGroup::Messages,
        PermissionGroup::Members,
        PermissionGroup::Commune,
        PermissionGroup::Voice,
        PermissionGroup::Administration,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            PermissionGroup::Access => "access",
            PermissionGroup::Messages => "messages",
            PermissionGroup::Members => "members",
            PermissionGroup::Commune => "commune",
            PermissionGroup::Voice => "voice",
            PermissionGroup::Administration => "administration",
        }
    }
}

/// One row of the frozen bit table (§4.1).
#[derive(Clone, Copy, Debug)]
pub struct PermissionRow {
    pub bit: u64,
    pub name: &'static str,
    pub label: &'static str,
    pub group: PermissionGroup,
    /// The bit exists and round-trips, but no enforcement point reads it yet.
    /// The editor disables it and says so in the tooltip (§4.1).
    pub reserved: bool,
}

/// Every defined bit, in bit order. Bit 18 is deliberately absent.
pub const PERMISSION_ROWS: [PermissionRow; 19] = [
    PermissionRow {
        bit: Permission::VIEW_CHANNEL,
        name: "VIEW_CHANNEL",
        label: "view channels",
        group: PermissionGroup::Access,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::SEND_MESSAGES,
        name: "SEND_MESSAGES",
        label: "send messages",
        group: PermissionGroup::Messages,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::MANAGE_MESSAGES,
        name: "MANAGE_MESSAGES",
        label: "manage messages",
        group: PermissionGroup::Messages,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::MANAGE_CHANNELS,
        name: "MANAGE_CHANNELS",
        label: "manage channels",
        group: PermissionGroup::Commune,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::KICK_MEMBERS,
        name: "KICK_MEMBERS",
        label: "kick members",
        group: PermissionGroup::Members,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::BAN_MEMBERS,
        name: "BAN_MEMBERS",
        label: "ban members",
        group: PermissionGroup::Members,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::MANAGE_ROLES,
        name: "MANAGE_ROLES",
        label: "manage roles",
        group: PermissionGroup::Members,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::VOICE_CONNECT,
        name: "VOICE_CONNECT",
        label: "connect to voice",
        group: PermissionGroup::Voice,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::VOICE_SPEAK,
        name: "VOICE_SPEAK",
        label: "speak in voice",
        group: PermissionGroup::Voice,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::MENTION_EVERYONE,
        name: "MENTION_EVERYONE",
        label: "mention everyone",
        group: PermissionGroup::Messages,
        reserved: true,
    },
    PermissionRow {
        bit: Permission::ADMINISTRATOR,
        name: "ADMINISTRATOR",
        label: "administrator",
        group: PermissionGroup::Administration,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::MANAGE_GUILD,
        name: "MANAGE_GUILD",
        label: "manage commune",
        group: PermissionGroup::Commune,
        reserved: true,
    },
    PermissionRow {
        bit: Permission::CREATE_INVITE,
        name: "CREATE_INVITE",
        label: "create invites",
        group: PermissionGroup::Commune,
        reserved: false,
    },
    PermissionRow {
        bit: Permission::CREATE_THREADS,
        name: "CREATE_THREADS",
        label: "create threads",
        group: PermissionGroup::Commune,
        reserved: true,
    },
    PermissionRow {
        bit: Permission::MANAGE_EMOJI,
        name: "MANAGE_EMOJI",
        label: "manage emoji",
        group: PermissionGroup::Commune,
        reserved: true,
    },
    PermissionRow {
        bit: Permission::MANAGE_PLUGINS,
        name: "MANAGE_PLUGINS",
        label: "manage plugins",
        group: PermissionGroup::Commune,
        reserved: true,
    },
    PermissionRow {
        bit: Permission::ATTACH_FILES,
        name: "ATTACH_FILES",
        label: "attach files",
        group: PermissionGroup::Messages,
        reserved: true,
    },
    PermissionRow {
        bit: Permission::ADD_REACTIONS,
        name: "ADD_REACTIONS",
        label: "add reactions",
        group: PermissionGroup::Messages,
        reserved: true,
    },
    PermissionRow {
        bit: Permission::MANAGE_PEERS,
        name: "MANAGE_PEERS",
        label: "manage peers",
        group: PermissionGroup::Administration,
        reserved: false,
    },
];

/// A short human summary of a bit set for a role row.
pub fn permission_summary(bits: u64) -> String {
    if bits & Permission::ADMINISTRATOR != 0 {
        return "administrator".to_string();
    }
    let names: Vec<&str> = PERMISSION_ROWS
        .iter()
        .filter(|row| bits & row.bit != 0)
        .map(|row| row.label)
        .collect();
    match names.len() {
        0 => "no permissions".to_string(),
        1..=3 => names.join(", "),
        count => format!("{}, +{} more", names[..3].join(", "), count - 3),
    }
}

/// The reduced-motion value a real launch starts with: the environment
/// overrides the persisted file.
pub fn reduced_motion_startup() -> bool {
    std::env::var("OVVC_REDUCED_MOTION")
        .ok()
        .and_then(|value| ovvc_frontend::ReducedMotion::parse(&value))
        .map(ovvc_frontend::ReducedMotion::enabled)
        .unwrap_or_else(|| ovvc_frontend::ReducedMotion::load().enabled())
}

/// Where an open thread came from, so its header can name the parent channel
/// and the message it was opened from even after the parent transcript has
/// been replaced by the thread's own history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ThreadContext {
    /// The thread channel this context belongs to.
    pub thread: ChannelId,
    pub parent_channel: ChannelId,
    pub parent_message: EventId,
    /// The parent message's author and body, when the parent was on screen
    /// when the thread was opened.
    pub author: Option<AuthorId>,
    pub excerpt: Option<String>,
}

/// How many distinct errors the window keeps. A bounded list keeps a repeating
/// operational condition from growing the process without limit; the count on
/// each entry records how often it was seen.
pub const MAX_ERROR_ENTRIES: usize = 50;

/// One deduplicated entry in the in-memory error list.
///
/// Only the registry id is stored. The dialog resolves it back through
/// `error_code_by_id`, so the raw daemon message (which can carry an author,
/// a peer, a socket or a path) never enters the list or a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ErrorEntry {
    /// The stable `OVVC-E-NNNN` id, valid for the life of the process.
    pub code: &'static str,
    /// When the code was last seen, in Unix milliseconds.
    pub at_ms: u64,
    /// How many times the code has been seen since the list was cleared.
    pub count: u32,
}

#[derive(Default)]
pub struct AppState {
    pub connected: bool,
    pub daemon_version: Option<String>,
    pub daemon_error: Option<String>,
    pub reconnect_attempts: u32,
    pub status: Option<DaemonStatusDto>,
    pub identity: Option<AuthorId>,
    pub public_key_hex: Option<String>,

    pub guilds: Vec<GuildMeta>,
    pub selected_guild: Option<GuildId>,
    pub categories: Vec<CategoryMeta>,
    pub channels: Vec<ChannelView>,
    /// Threads resolved to their parent channel and message. Thread channels
    /// stay in `channels` for lookup, but only this list says where a thread
    /// belongs and which message it hangs from.
    pub threads: Vec<ThreadView>,
    /// The thread currently open, if any. Always one of `threads`.
    pub open_thread: Option<ChannelId>,
    /// The parent context of the open thread, captured when it was opened.
    pub open_thread_context: Option<ThreadContext>,
    /// Known message counts per thread, so a parent row can show `>>N`
    /// without loading every thread's history. A thread with no known count
    /// still contributes one to the marker because it exists.
    pub thread_message_counts: HashMap<ChannelId, usize>,
    /// A thread was created or announced, so the app should re-list the
    /// selected parent channel's threads on its next request pass.
    pub threads_stale: bool,
    pub selected_channel: Option<ChannelId>,
    pub members: Vec<MemberInfo>,
    pub members_stale: bool,
    /// The selected commune's role read model and the editor's local drafts.
    pub roles: RoleState,

    /// Raw events for the selected channel, newest last.
    events: Vec<SignedEvent>,
    pub messages: Vec<MessageView>,
    /// The channel the loaded events belong to.
    pub loaded_channel: Option<ChannelId>,
    pub unread: HashMap<ChannelId, usize>,
    /// Whether older events exist before the loaded window.
    pub history_more: bool,
    /// A `HistoryBefore` request is in flight, so the button is not pressed
    /// twice for the same page.
    pub history_loading: bool,
    /// Position of the oldest loaded event, used as the next page cursor.
    pub history_oldest: Option<SyncCursor>,
    /// The last history page was empty but the daemon said more events exist.
    /// The transcript shows a filtered-page state instead of an empty one.
    pub history_filtered: bool,
    /// A history load failed for a reason other than a visibility refusal.
    pub history_error: Option<String>,
    /// A role change lifted a refusal on the selected channel, so the next
    /// request pass must ask for its history again.
    pub history_reload: bool,
    /// Channels the daemon refused to show this account, with the classed
    /// refusal text. Their content is not visible, so the transcript says so
    /// instead of showing an empty channel.
    pub denied_channels: HashMap<ChannelId, String>,
    /// The message that was first on screen before an older page was
    /// prepended. The transcript scrolls back to it so loading history does
    /// not yank the reader somewhere else.
    pub anchor_to: Option<EventId>,
    /// A search hit the reader asked to open. The draw pass scrolls to it once
    /// the channel's history is loaded, then clears it.
    pub jump_to: Option<EventId>,
    /// How many messages were unread when the channel was opened. The
    /// transcript draws a `new messages` rule before that many messages.
    pub unread_marker: Option<usize>,

    pub search_query: String,
    pub searching: bool,
    /// The text a search was last run for. The empty-result view only shows
    /// when the field still holds that text, so typing a new query does not
    /// replace the transcript with "no matches" before Enter is pressed.
    pub searched_query: Option<String>,
    pub search_hits: Vec<SearchHit>,
    /// The scan reached its bound before the oldest event, so older matches
    /// may exist. The results view says so rather than implying none.
    pub search_more: bool,

    /// Files read from disk and attached to the next message this composer
    /// sends. The bytes stay here until the daemon has stored them.
    pub staged_attachments: Vec<StagedAttachment>,
    /// The files handed to the bridge for the message in flight. They leave
    /// `staged_attachments` only when the daemon confirms the post, so a
    /// refused upload or a failed post leaves the reader's files on screen.
    /// The files handed to the bridge for messages in flight, keyed by the
    /// send id the composer allocated. They leave `staged_attachments` only
    /// when the daemon confirms that particular post, so a refused upload or a
    /// failed post leaves the reader's files on screen, and two sends racing
    /// cannot clear each other's chips.
    pub(crate) pending_attachments: HashMap<u64, Vec<StagedAttachment>>,
    /// Next id for a send that carries files.
    pub next_send_id: u64,

    pub typing: HashMap<(ChannelId, AuthorId), u64>,
    pub presence: HashMap<AuthorId, PresenceStatus>,
    pub control: Option<ControlSnapshot>,
    /// The selected guild's voice calls and this window's local call state.
    pub voice: VoiceUi,
    /// The audio devices the daemon can open, for the settings pickers.
    pub audio_devices: Vec<AudioDeviceDto>,
    /// Camera and screen capture tuning from the daemon, when it advertises
    /// the `video-options` capability. `None` on an older daemon.
    pub video_options: Option<VideoOptions>,
    /// A video-options write was refused, so the next frame re-reads the
    /// daemon's values instead of keeping the optimistic copy.
    pub video_options_stale: bool,
    /// What a running capture actually opened, from `Op::GetVideoStatus`.
    pub video_status: Option<ovvc_ipc::VideoStatus>,
    /// A status read is outstanding, or the capture changed and it must be
    /// read again.
    pub video_status_stale: bool,
    /// The capture and playback devices currently selected. Empty until the
    /// daemon answers, and the UI treats an empty name as `default`.
    pub capture_device: String,
    pub playback_device: String,
    /// The capability names the daemon advertised in its `Welcome`.
    pub capabilities: Vec<String>,
    pub session_id: Option<SessionId>,
    pub connection: Option<ConnectionStateDto>,
    /// The selected guild's policy read model, once the daemon has answered.
    /// `None` while a guild is selected but its policy has not arrived.
    pub policy: Option<PolicyView>,
    /// The guild the daemon last reported as networked, kept across a guild
    /// switch. The snapshot itself is cleared when another guild is selected,
    /// and taking that guild offline on the way to the new one needs this.
    pub online_hint: Option<GuildId>,
    /// The guild this window last asked the daemon to take online, until the
    /// daemon confirms it. The status line never reads this; it only tells the
    /// GUI to keep asking for connection state while the node starts up.
    pub connect_requested: Option<GuildId>,
    /// Listen and dial addresses as typed in the network tab. Space separated,
    /// so several addresses can be entered without extra widgets.
    pub network_listen: String,
    pub network_dial: String,
    /// The relay a node reserves a circuit on, if the person runs one. The
    /// daemon supports a relay; ovvc itself ships no relay service, so this
    /// stays empty unless the address is real.
    pub network_relay: String,
    /// The address a friend outside this network dials. The daemon reports
    /// wildcard and LAN listeners, not the router's public address, so the
    /// person enters the forwarded address here and it is put into invites.
    pub network_public: String,
    /// Ask the router for a mapping on the next connect. This is a per-user
    /// transport choice, applied to every commune this device opens.
    pub network_upnp: bool,
    /// Ask the router through NAT-PMP on the next connect.
    pub network_natpmp: bool,
    /// Comma- or space-separated STUN endpoints for NAT classification.
    pub network_stun: String,

    pub composer: String,
    pub reply_to: Option<(EventId, AuthorId, String)>,
    pub editing: Option<(EventId, String)>,
    pub error: Option<String>,
    /// Why the alert strip has the label and colour it has. A daemon
    /// diagnostic sets this; a local frontend message may leave it `None`.
    pub error_class: Option<ErrorClass>,
    /// The daemon log a bug-class error names.
    pub error_log: Option<String>,
    /// The bounded, deduplicated error list the `errors` dialog reads. The raw
    /// daemon message never enters it; each entry is a registry id.
    pub error_entries: Vec<ErrorEntry>,
    /// The registry id selected in the errors dialog.
    pub error_selected: Option<String>,
    pub notice: Option<String>,

    pub show_members: bool,
    /// Hide personal detail while the window is being shared: invite
    /// addresses, invite codes and the local author id.
    pub streamer_mode: bool,
    /// Stop the loader and remove non-essential transitions. Loaded from
    /// `reduced-motion` or `OVVC_REDUCED_MOTION`; the Preferences row changes it.
    pub reduced_motion: bool,
    /// How much animation to run when reduced motion is off.
    pub motion_level: ovvc_frontend::MotionLevel,
    /// Scale the whole window so type and controls grow together.
    pub text_scale: ovvc_frontend::TextScale,
    /// Raise `faint` and `border` for lower-vision readers.
    pub increased_contrast: bool,
    /// How tightly list and settings rows are packed.
    pub density: ovvc_frontend::Density,
    pub dialog: Dialog,
    pub dialog_input: String,
    /// The commune a leave/delete confirmation is naming.
    pub commune_action: Option<GuildId>,
    pub invite_code: String,
    pub display_name: String,
    pub join_code: String,

    /// The member whose profile dialog is open, and the commune it came from.
    pub profile_guild: Option<GuildId>,
    pub profile_author: Option<AuthorId>,
    /// The last profile reply for that dialog.
    pub profile: Option<MemberProfile>,
    /// A `GetMember` request is in flight.
    pub profile_loading: bool,
    /// The open profile changed (or was just opened) and should be fetched.
    pub profile_stale: bool,
    /// Edit mode and the fields it owns. They are only sent after trimming and
    /// validation, so a half-typed link never leaves the window.
    pub profile_editing: bool,
    /// Set by an explicit edit request; the profile reply then enters edit
    /// mode instead of showing the read-only card.
    pub profile_edit_on_load: bool,
    pub profile_saving: bool,
    pub profile_about: String,
    pub profile_pronouns: String,
    pub profile_links: String,
    /// The avatar hash the newest profile names for each author.
    pub avatar_hashes: HashMap<AuthorId, AttachmentId>,
    /// Decoded or still encoded avatar bytes, keyed by blob hash.
    pub avatar_bytes: HashMap<AttachmentId, Vec<u8>>,
    /// Blobs still to fetch, with the guild they belong to.
    pub avatar_fetch_queue: Vec<(GuildId, AttachmentId)>,
    /// Hashes whose bytes are not a usable image.
    pub avatar_invalid: HashSet<AttachmentId>,
    /// The setup avatar chosen before there is a commune to publish it to.
    pub pending_avatar: Option<(AttachmentId, Vec<u8>)>,
    /// The local member's profile, kept for an avatar upload that must not
    /// overwrite the other profile fields.
    pub self_profile: Option<MemberProfile>,
    /// Decoded avatar images for the draw pass.
    #[cfg(feature = "ui")]
    pub avatar_textures: HashMap<AttachmentId, egui::TextureHandle>,
    /// Image attachment bytes and their decoded previews.
    pub attachment_preview_bytes: HashMap<AttachmentId, Vec<u8>>,
    pub attachment_preview_fetching: HashSet<AttachmentId>,
    pub attachment_preview_invalid: HashSet<AttachmentId>,
    #[cfg(feature = "ui")]
    pub attachment_previews: HashMap<AttachmentId, egui::TextureHandle>,
    /// A direct-message open is in flight for this peer.
    pub dm_opening: Option<AuthorId>,

    /// Direct conversations as the daemon last listed them. The daemon stores
    /// them as ordinary guilds, so they are merged into `guilds` for lookup but
    /// shown in their own sidebar section and kept out of the commune tabs.
    pub direct_messages: Vec<DirectConversation>,
    /// The direct-message window's own selection and transcript.
    pub dm: DmWindowState,
    /// Unread counts for direct conversations that are not selected, so their
    /// sidebar rows can be badged without loading each guild.
    pub dm_unread: HashMap<GuildId, usize>,
    /// Unread totals for commune guilds, so an unselected guild tab can carry
    /// its badge without loading that guild's channel tree.
    pub unread_by_guild: HashMap<GuildId, usize>,
    /// A profile or direct-message list change arrived; ask again next frame.
    pub direct_messages_stale: bool,

    /// The channel kind picked in the create-channel dialog.
    pub channel_kind: ChannelKind,
    /// The category picked in the create-channel dialog, `None` for the root.
    pub channel_parent: Option<ChannelId>,
    /// The channel being renamed or moved from its settings dialog.
    pub channel_target: Option<ChannelId>,
    /// Text fields for the channel settings dialog.
    pub rename_input: String,
    /// The message a create-thread dialog will open a thread under.
    pub thread_parent: Option<(ChannelId, EventId)>,

    pub notification_settings: NotificationSettings,
    /// A settings save was refused, so the daemon holds a different picture
    /// than this window. The next frame asks for the real settings again.
    pub settings_stale: bool,
    pub own_presence: PresenceStatus,
    /// When the GUI last re-announced its presence, in the daemon's clock.
    /// Zero means nothing has been sent since the session joined.
    pub presence_sent_at_ms: u64,
    pub settings_tab: SettingsTab,
    /// The left nav's search filter. Typing filters sections by label; Escape
    /// clears it before it closes the page.
    pub settings_search: String,
    /// The daemon's local social settings, replaced from every read and write
    /// reply so this window never claims a value the daemon does not hold.
    pub social: SocialSettings,
    /// Every relationship the daemon's graph holds, including blocked rows.
    pub friends: Vec<FriendEntry>,
    /// A settings or friend write was refused, so the next frame reads again.
    pub social_stale: bool,
    pub friends_stale: bool,
    /// The settings row the contextual rail is describing. It follows keyboard
    /// focus and mouse hover and keeps its last value so the rail does not
    /// flicker between rows.
    pub settings_focus: Option<SettingsFocus>,
    /// Quiet-hours fields as `HH:MM` text so a half-typed value does not jump.
    pub quiet_start: String,
    pub quiet_end: String,

    /// Which full-page view owns the window.
    pub screen: ScreenView,
    /// The global detail level. Simple and advanced keep the clean product
    /// detail; expert adds one connection block per screen.
    pub detail_level: DetailLevel,
    /// The diagnostics screen's two-step shutdown confirmation. A destructive
    /// action is never one click.
    pub diagnostics_confirm_shutdown: bool,

    /// `Some` while the full-page setup flow is open.
    pub wizard_step: Option<WizardStep>,
    pub wizard_name: String,
    /// Step 02's editable bio, published once a commune exists.
    pub wizard_bio: String,
    /// Start a commune here or join the one a friend already invited us to.
    pub wizard_commune: WizardCommune,
    pub wizard_commune_name: String,
    pub wizard_join_code: String,
    /// `None` until the user chooses a theme; the flow does not preselect one.
    pub wizard_theme_index: Option<usize>,
    /// Set once the wizard has been finished or skipped, so it does not reopen.
    pub wizard_done: bool,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            show_members: true,
            streamer_mode: false,
            reduced_motion: false,
            motion_level: ovvc_frontend::MotionLevel::default(),
            text_scale: ovvc_frontend::TextScale::default(),
            increased_contrast: false,
            density: ovvc_frontend::Density::default(),
            // A fixed port makes the address in an invite reach the daemon
            // through a firewall rule, and both peers can also find each other
            // over mDNS. `/ip4/0.0.0.0/tcp/0` lets the OS pick a port instead.
            network_listen: "/ip4/0.0.0.0/tcp/41000".to_string(),
            ..Self::default()
        }
    }

    /// Record a registry code in the error list and show it in the errors
    /// dialog. The raw message is deliberately not a parameter: the caller
    /// keeps any safe local copy in [`Self::error`] for compatibility, and the
    /// dialog only ever reads the database text.
    pub fn push_error(&mut self, code: &'static ErrorCode) {
        let at_ms = ovvc_control::now_ms();
        if let Some(index) = self
            .error_entries
            .iter()
            .position(|entry| entry.code == code.id)
        {
            let mut entry = self.error_entries.remove(index);
            entry.count = entry.count.saturating_add(1);
            entry.at_ms = at_ms;
            self.error_entries.insert(0, entry);
        } else {
            self.error_entries.insert(
                0,
                ErrorEntry {
                    code: code.id,
                    at_ms,
                    count: 1,
                },
            );
            self.error_entries.truncate(MAX_ERROR_ENTRIES);
        }
    }

    /// Record the registry code for a classified diagnostic.
    pub fn push_diagnostic(&mut self, diagnostic: &Diagnostic) {
        let code = ovvc_frontend::error_code_for(diagnostic.class, diagnostic.context.as_deref());
        self.push_error(code);
    }

    /// Record a local frontend failure. `context` is the daemon's stable label
    /// when the site has one; otherwise the class fallback code is used.
    pub fn report(&mut self, class: ErrorClass, context: Option<&str>, message: impl Into<String>) {
        let message = message.into();
        // A daemon refusal that carries a stable token names a more specific
        // code than the request tag can. This is what makes `PEER_BLOCKED` and
        // an older daemon's `DM_FRIENDS_ONLY` reachable in the dialog.
        let context = ["PEER_BLOCKED", "DM_FRIENDS_ONLY"]
            .into_iter()
            .find(|token| message.starts_with(token))
            .or(context);
        self.push_error(ovvc_frontend::error_code_for(class, context));
        self.error_class = Some(class);
        self.error = Some(message);
    }

    /// Whether the daemon reports `guild_id` as networked.
    ///
    /// This reads the daemon's connection snapshot, not what this window asked
    /// for, so a GUI restarted against an already-online daemon and a guild
    /// disconnected by another client both show the truth.
    pub fn is_online(&self, guild_id: GuildId) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|connection| connection.guild_id == guild_id && connection.connected)
    }

    /// How often the chosen status is re-announced.
    ///
    /// Presence in a control session is a lease, not a stored flag: a member
    /// that sends nothing for two lease windows is shown offline, and the
    /// window is 3 s wide. Six seconds into an idle window the local member,
    /// and every peer's view of it, would flip to offline while the app is
    /// still running, so the GUI re-sends its status well inside that margin.
    pub const PRESENCE_KEEPALIVE_MS: u64 = 2_000;

    /// The presence op that keeps the local lease alive, when one is due and
    /// there is a lease to keep.
    ///
    /// Only a joined control session with a networked guild has a lease, and
    /// re-announcing is a no-op for a guild that is offline.
    pub fn presence_keepalive(&mut self, now_ms: u64, guild_id: GuildId) -> Option<Op> {
        if self.control.is_none() || !self.is_online(guild_id) {
            return None;
        }
        if self.presence_sent_at_ms > 0
            && now_ms.saturating_sub(self.presence_sent_at_ms) < Self::PRESENCE_KEEPALIVE_MS
        {
            return None;
        }
        self.presence_sent_at_ms = now_ms;
        Some(Op::SetPresence {
            guild_id,
            status: self.own_presence,
        })
    }

    /// The guild the daemon is currently networking, if any, so the GUI can
    /// take it offline when another one goes online on the same port.
    pub fn online_guild(&self) -> Option<GuildId> {
        self.online_hint
    }

    /// Whether an invite for `guild_id` would carry an address a peer can dial.
    ///
    /// A wildcard bind is not dialable and a guild that is offline has no
    /// addresses at all, and the daemon will happily mint an invite from an
    /// empty list, which nobody can join. The invite button reads this.
    pub fn can_invite(&self, guild_id: GuildId) -> bool {
        let Some(connection) = self
            .connection
            .as_ref()
            .filter(|connection| connection.guild_id == guild_id && connection.connected)
        else {
            return false;
        };
        let public = self.network_public.trim();
        let public_ok =
            !public.is_empty() && public.starts_with('/') && !is_private_listener(public);
        public_ok
            || connection
                .external_addresses
                .iter()
                .chain(connection.listen_addresses.iter())
                .any(|address| !is_private_listener(address))
    }

    /// Dialable addresses to put in an invite, best first.
    ///
    /// The explicit public or DNS address comes first, because the daemon only
    /// knows this machine's listeners and never the router's forwarded
    /// address. With it empty, the daemon's external and non-wildcard listen
    /// addresses are used, which covers a friend on the same network.
    pub fn invite_addresses(&self) -> Vec<String> {
        let mut addresses = Vec::new();
        let peer = self
            .connection
            .as_ref()
            .and_then(|connection| connection.peer_id.clone())
            .unwrap_or_default();
        let public = self.network_public.trim();
        if !public.is_empty() && public.starts_with('/') && !is_private_listener(public) {
            push_unique(&mut addresses, with_peer(public, &peer));
        }
        let Some(connection) = &self.connection else {
            return addresses;
        };
        for address in connection
            .external_addresses
            .iter()
            .chain(connection.listen_addresses.iter())
        {
            // A wildcard or loopback listener is not reachable from another
            // machine, and putting it in the invite only makes the joiner dial
            // its own loopback before the real address.
            if is_private_listener(address) {
                continue;
            }
            push_unique(&mut addresses, with_peer(address, &peer));
        }
        addresses
    }

    /// Whether a setup step has everything it needs before the flow moves on.
    pub fn wizard_step_valid(&self, step: WizardStep) -> bool {
        match step {
            WizardStep::Identity => !self.wizard_name.trim().is_empty(),
            WizardStep::Commune => match self.wizard_commune {
                WizardCommune::Create => !self.wizard_commune_name.trim().is_empty(),
                WizardCommune::Join => !self.wizard_join_code.trim().is_empty(),
            },
            WizardStep::Theme => self.wizard_theme_index.is_some(),
            _ => true,
        }
    }

    /// Connected peers as reported by the daemon for the selected guild.
    pub fn online_peers(&self) -> usize {
        self.connection
            .as_ref()
            .map(|connection| {
                connection
                    .peers
                    .iter()
                    .filter(|peer| peer.connected)
                    .count()
            })
            .unwrap_or(0)
    }

    // --- selection helpers ------------------------------------------------

    pub fn selected_guild_meta(&self) -> Option<&GuildMeta> {
        let id = self.selected_guild?;
        self.guilds.iter().find(|guild| guild.id == id)
    }

    pub fn selected_channel_meta(&self) -> Option<&ChannelView> {
        let id = self.selected_channel?;
        self.channels.iter().find(|channel| channel.id == id)
    }

    pub fn channel_view(&self, channel_id: ChannelId) -> Option<&ChannelView> {
        self.channels
            .iter()
            .find(|channel| channel.id == channel_id)
    }

    /// Why this account may not see `channel_id`, when the daemon said so.
    pub fn channel_denied(&self, channel_id: ChannelId) -> Option<&str> {
        self.denied_channels.get(&channel_id).map(String::as_str)
    }

    /// The classed refusal for the channel on screen, if its load was refused.
    pub fn selected_channel_denied(&self) -> Option<&str> {
        self.selected_channel
            .and_then(|channel_id| self.channel_denied(channel_id))
    }

    /// Whether this window can show `channel_id`.
    ///
    /// A refusal from the daemon is authoritative. Before the role fold has
    /// finished the local bits are incomplete, so only the refusal hides a
    /// channel; once the fold is loaded, a missing `VIEW_CHANNEL` keeps a
    /// channel out of the sidebar even if the tree still carries its row.
    pub fn can_view_channel(&self, channel_id: ChannelId) -> bool {
        if self.denied_channels.contains_key(&channel_id) {
            return false;
        }
        if !self.roles.loaded || self.identity.is_none() {
            return true;
        }
        let Some(guild_id) = self.selected_guild else {
            return true;
        };
        self.channel_role_bits(guild_id, channel_id) & Permission::VIEW_CHANNEL != 0
    }

    /// The live call snapshot for the selected channel, from either a `Voice`
    /// event or the control snapshot's voice entries.
    pub fn selected_voice_call(&self) -> Option<&VoiceSnapshot> {
        self.selected_channel
            .and_then(|channel| self.voice.snapshots.get(&channel))
    }

    /// Whether this window's joined call is the channel currently on screen.
    pub fn voice_joined_here(&self) -> bool {
        self.selected_channel.is_some() && self.voice.channel == self.selected_channel
    }

    /// Channels at the root of the sidebar, in display order.
    pub fn root_channels(&self) -> impl Iterator<Item = &ChannelView> {
        self.channels
            .iter()
            .filter(|channel| channel.parent.is_none())
    }

    /// Channels inside one category, in display order.
    pub fn channels_in(&self, category: ChannelId) -> impl Iterator<Item = &ChannelView> {
        self.channels
            .iter()
            .filter(move |channel| channel.parent == Some(category))
    }

    pub fn channel_kind(&self, channel_id: ChannelId) -> ChannelKind {
        self.channel_view(channel_id)
            .map(|channel| channel.kind)
            .unwrap_or_default()
    }

    // --- threads ----------------------------------------------------------

    /// The thread a channel id names, when it is one this window knows about.
    pub fn thread_for(&self, channel_id: ChannelId) -> Option<&ThreadView> {
        self.threads
            .iter()
            .find(|thread| thread.channel.id == channel_id)
    }

    /// Threads opened from one parent message.
    pub fn threads_for_message(
        &self,
        parent_message: EventId,
    ) -> impl Iterator<Item = &ThreadView> {
        self.threads
            .iter()
            .filter(move |thread| thread.parent_message == parent_message)
    }

    /// The number a parent row's `>>N` marker shows.
    ///
    /// A thread with no known message count still counts as one, because the
    /// reader can open it; a loaded count adds the replies already seen.
    pub fn thread_indicator_count(&self, parent_message: EventId) -> usize {
        self.threads_for_message(parent_message)
            .filter(|thread| self.can_view_channel(thread.channel.id))
            .map(|thread| {
                self.thread_message_counts
                    .get(&thread.channel.id)
                    .copied()
                    .unwrap_or(0)
                    .max(1)
            })
            .sum()
    }

    /// Why the local author cannot open a thread on `channel_id`, if they
    /// cannot. `None` means the create control is enabled.
    pub fn create_thread_unavailable(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Option<String> {
        if self.channel_kind(channel_id) == ChannelKind::Thread {
            return Some("threads do not nest: this message is already in a thread".to_string());
        }
        if self.identity.is_none() {
            return Some("you are not signed in to this commune".to_string());
        }
        if self.channel_role_bits(guild_id, channel_id) & Permission::CREATE_THREADS == 0 {
            return Some("creating threads needs CREATE_THREADS".to_string());
        }
        if !self.supports_capability(CAP_THREADS) {
            return Some("threads are not available in this build".to_string());
        }
        None
    }

    /// Open a known thread and remember the parent message for its header.
    ///
    /// The parent preview is captured before `select_channel` clears the
    /// parent transcript; a thread opened from search has no preview and the
    /// header falls back to the message id.
    pub fn open_thread(&mut self, thread_id: ChannelId) {
        let Some(thread) = self.thread_for(thread_id).cloned() else {
            return;
        };
        let preview = self
            .messages
            .iter()
            .find(|message| message.event_id == thread.parent_message)
            .map(|message| (message.author, message.body.clone()));
        self.select_channel(Some(thread_id));
        self.open_thread = Some(thread_id);
        self.open_thread_context = Some(ThreadContext {
            thread: thread_id,
            parent_channel: thread.parent_channel,
            parent_message: thread.parent_message,
            author: preview.as_ref().map(|(author, _)| *author),
            excerpt: preview.map(|(_, body)| body),
        });
    }

    /// Insert or update one thread and its channel row.
    fn insert_thread(&mut self, thread: ThreadView) {
        let channel = thread.channel.clone();
        match self
            .threads
            .iter_mut()
            .find(|existing| existing.channel.id == channel.id)
        {
            Some(existing) => *existing = thread,
            None => self.threads.push(thread),
        }
        self.upsert_channel(channel);
    }

    /// Insert or update one channel row without changing its kind.
    fn upsert_channel(&mut self, channel: ChannelView) {
        match self
            .channels
            .iter_mut()
            .find(|existing| existing.id == channel.id)
        {
            Some(existing) => *existing = channel,
            None => self.channels.push(channel),
        }
        self.sort_sidebar();
    }

    /// The channel a loaded message belongs to, when it is in memory.
    fn parent_channel_for_message(&self, message: EventId) -> Option<ChannelId> {
        self.events
            .iter()
            .find(|event| event.id().ok() == Some(message))
            .and_then(|event| event.body.channel_id)
    }

    /// Open the settings dialog for one channel, pre-filling its fields.
    pub fn begin_channel_settings(&mut self, channel_id: ChannelId) {
        let Some((name, parent, kind)) = self
            .channel_view(channel_id)
            .map(|channel| (channel.name.clone(), channel.parent, channel.kind))
        else {
            return;
        };
        self.channel_target = Some(channel_id);
        self.rename_input = name;
        self.channel_parent = parent;
        self.channel_kind = kind;
        self.dialog = Dialog::ChannelSettings;
    }

    pub fn is_muted_channel(&self, channel_id: ChannelId) -> bool {
        self.notification_settings
            .muted_channels
            .contains(&channel_id)
    }

    /// Set a channel's muted flag to an explicit value, so the same intent can
    /// be sent to the daemon without racing another window's copy.
    pub fn set_channel_muted(&mut self, channel_id: ChannelId, muted: bool) {
        let list = &mut self.notification_settings.muted_channels;
        if muted {
            if !list.contains(&channel_id) {
                list.push(channel_id);
            }
        } else if let Some(index) = list.iter().position(|id| *id == channel_id) {
            list.remove(index);
        }
    }

    pub fn member(&self, author: AuthorId) -> Option<&MemberInfo> {
        self.members.iter().find(|member| member.author == author)
    }

    /// A display name for an author, falling back to a short id.
    pub fn display_name(&self, author: AuthorId) -> String {
        self.member(author)
            .map(|member| member.display_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| short_id(&author.to_string()))
    }

    pub fn unread_for(&self, channel: ChannelId) -> usize {
        // A channel this account cannot view has no readable content, so it
        // must not advertise a count that would leak its existence.
        if !self.can_view_channel(channel) {
            return 0;
        }
        self.unread.get(&channel).copied().unwrap_or(0)
    }

    pub fn is_self(&self, author: AuthorId) -> bool {
        self.identity == Some(author)
    }

    // --- roles -------------------------------------------------------------

    /// The founder of `guild_id`, when the guild metadata has arrived.
    pub fn founder(&self, guild_id: GuildId) -> Option<AuthorId> {
        self.guilds
            .iter()
            .find(|guild| guild.id == guild_id)
            .map(|guild| guild.founder)
    }

    /// The local author's effective bits at guild level.
    pub fn role_bits(&self, guild_id: GuildId) -> u64 {
        let Some(author) = self.identity else {
            return 0;
        };
        self.roles
            .bits_for(guild_id, self.founder(guild_id), author, None, None)
    }

    /// The local author's effective bits in one channel, including its parent
    /// category's overrides.
    pub fn channel_role_bits(&self, guild_id: GuildId, channel_id: ChannelId) -> u64 {
        let Some(author) = self.identity else {
            return 0;
        };
        let category = self
            .channels
            .iter()
            .find(|channel| channel.id == channel_id)
            .and_then(|channel| channel.parent);
        self.roles.bits_for(
            guild_id,
            self.founder(guild_id),
            author,
            Some(channel_id),
            category,
        )
    }

    /// Whether the local author can create, update or delete a role.
    pub fn can_manage_role_id(&self, guild_id: GuildId, role: &Role) -> bool {
        let Some(author) = self.identity else {
            return false;
        };
        let bits = self.role_bits(guild_id);
        let highest = self.roles.highest(guild_id, author);
        can_manage_role(
            self.founder(guild_id) == Some(author),
            bits,
            highest,
            guild_id,
            role,
        )
    }

    /// Whether the local author holds `MANAGE_ROLES` at guild level.
    pub fn can_manage_roles(&self, guild_id: GuildId) -> bool {
        let Some(author) = self.identity else {
            return false;
        };
        self.founder(guild_id) == Some(author)
            || self.role_bits(guild_id) & Permission::MANAGE_ROLES != 0
    }

    /// Whether the daemon advertises the role-write capability.
    ///
    /// An older daemon has neither the op nor the capability, and sending it
    /// would be an unknown-discriminant refusal. The editor is read-only
    /// unless this is true, so no control can imply a write it cannot make.
    pub fn can_write_roles(&self) -> bool {
        self.capabilities.iter().any(|name| name == CAP_ROLE_WRITE)
    }

    /// Whether the settings page should offer the roles tab.
    ///
    /// A guild with no role events and a member who cannot manage roles would
    /// otherwise grow a tab with nothing in it. The founder always can manage,
    /// so the bootstrap case keeps the tab.
    pub fn roles_visible(&self) -> bool {
        let Some(guild_id) = self.selected_guild else {
            return false;
        };
        !self.roles.roles.is_empty() || self.can_manage_roles(guild_id)
    }

    /// Roles the local author may assign or revoke.
    pub fn assignable_roles(&self, guild_id: GuildId) -> Vec<Role> {
        let Some(author) = self.identity else {
            return Vec::new();
        };
        self.roles.assignable(
            guild_id,
            self.founder(guild_id),
            author,
            self.role_bits(guild_id),
            self.roles.highest(guild_id, author),
        )
    }

    /// The roles one member holds, highest first, without `@everyone`.
    pub fn member_roles(&self, guild_id: GuildId, author: AuthorId) -> Vec<Role> {
        let everyone_id = everyone_role_id(guild_id);
        let mut roles: Vec<Role> = self
            .roles
            .held(guild_id, author)
            .into_iter()
            .filter(|role| role.id != everyone_id)
            .collect();
        roles.sort_by(|a, b| {
            b.position
                .cmp(&a.position)
                .then_with(|| b.id.to_string().cmp(&a.id.to_string()))
        });
        roles
    }

    /// The top role colour as the member-name accent, when one is set.
    pub fn member_role_colour(&self, guild_id: GuildId, author: AuthorId) -> Option<u32> {
        self.roles.top_role_colour(guild_id, author)
    }

    /// The audit view's target and one-line summary, resolved against current
    /// member, channel and role names.
    pub fn audit_line(&self, guild_id: GuildId, entry: &AuditEntry) -> (String, String) {
        let channel_name = |channel: ChannelId| {
            self.channels
                .iter()
                .find(|known| known.id == channel)
                .map(|known| format!("#{}", known.name))
                .or_else(|| {
                    self.categories
                        .iter()
                        .find(|known| known.id == channel)
                        .map(|known| known.name.clone())
                })
                .unwrap_or_else(|| short_id(&channel.to_string()))
        };
        let resolved_role = |role_id: RoleId, fallback: &str| {
            if fallback.is_empty() {
                self.roles.role_name(guild_id, role_id)
            } else {
                fallback.to_string()
            }
        };
        match &entry.kind {
            AuditKind::RoleCreated {
                role_id,
                name,
                permissions,
            } => (
                name.clone(),
                format!(
                    "created role · {} · {}",
                    short_id(&role_id.to_string()),
                    permission_summary(*permissions)
                ),
            ),
            AuditKind::RoleUpdated { role_id, name } => (
                name.clone(),
                format!("updated role · {}", short_id(&role_id.to_string())),
            ),
            AuditKind::RoleDeleted { role_id, name } => (
                name.clone(),
                format!("deleted role · {}", short_id(&role_id.to_string())),
            ),
            AuditKind::RoleAssigned {
                role_id,
                role_name,
                target,
            } => (
                self.display_name(*target),
                format!(
                    "assigned {} to {}",
                    resolved_role(*role_id, role_name),
                    self.display_name(*target)
                ),
            ),
            AuditKind::RoleRevoked {
                role_id,
                role_name,
                target,
            } => (
                self.display_name(*target),
                format!(
                    "revoked {} from {}",
                    resolved_role(*role_id, role_name),
                    self.display_name(*target)
                ),
            ),
            AuditKind::OverrideSet {
                role_id,
                role_name,
                channel,
                allow,
                deny,
            } => (
                channel_name(*channel),
                format!(
                    "override set for {} · {} allow, {} deny",
                    resolved_role(*role_id, role_name),
                    allow.count_ones(),
                    deny.count_ones()
                ),
            ),
            AuditKind::OverrideCleared {
                role_id,
                role_name,
                channel,
            } => (
                channel_name(*channel),
                format!(
                    "override cleared for {}",
                    resolved_role(*role_id, role_name)
                ),
            ),
            AuditKind::MemberKicked { target, reason } => (
                self.display_name(*target),
                format!(
                    "kicked {} · {}",
                    self.display_name(*target),
                    reason_line(reason)
                ),
            ),
            AuditKind::MemberBanned {
                target,
                until,
                reason,
            } => (
                self.display_name(*target),
                format!(
                    "banned {} · {}",
                    self.display_name(*target),
                    match until {
                        Some(until) => format!("until {until} · {}", reason_line(reason)),
                        None => format!("indefinitely · {}", reason_line(reason)),
                    }
                ),
            ),
            AuditKind::MemberTimedOut {
                target,
                until,
                reason,
            } => (
                self.display_name(*target),
                format!(
                    "timed out {} until {until} · {}",
                    self.display_name(*target),
                    reason_line(reason)
                ),
            ),
            AuditKind::MessagesPurged { target, reason } => (
                short_id(&target.to_string()),
                format!(
                    "purged message {} · {}",
                    short_id(&target.to_string()),
                    reason_line(reason)
                ),
            ),
            AuditKind::OwnershipTransferred { target } => (
                self.display_name(*target),
                format!("transferred ownership to {}", self.display_name(*target)),
            ),
        }
    }

    // --- profiles ----------------------------------------------------------

    /// Open the profile dialog for one member of `guild_id`.
    ///
    /// No request is sent here; `profile_stale` tells the application to ask
    /// `GetMember` on the next frame.
    pub fn open_profile(&mut self, guild_id: GuildId, author: AuthorId) {
        self.profile_guild = Some(guild_id);
        self.profile_author = Some(author);
        self.profile = None;
        self.profile_loading = false;
        self.profile_stale = true;
        self.profile_editing = false;
        self.profile_edit_on_load = false;
        self.profile_saving = false;
        self.profile_about.clear();
        self.profile_pronouns.clear();
        self.profile_links.clear();
        self.dialog = Dialog::Profile;
    }

    /// Drop the profile dialog and any draft.
    ///
    /// Clearing `profile_author` and `profile_guild` is what makes a late
    /// `GetMember` reply harmless: it no longer matches the open dialog.
    pub fn close_profile(&mut self) {
        if self.dialog == Dialog::Profile {
            self.dialog = Dialog::None;
        }
        self.profile_guild = None;
        self.profile_author = None;
        self.profile = None;
        self.profile_loading = false;
        self.profile_stale = false;
        self.profile_editing = false;
        self.profile_edit_on_load = false;
        self.profile_saving = false;
        self.dm_opening = None;
        self.profile_about.clear();
        self.profile_pronouns.clear();
        self.profile_links.clear();
    }

    /// Turn the fetched profile into editable drafts.
    pub fn begin_profile_edit(&mut self) {
        let Some(profile) = &self.profile else {
            return;
        };
        self.profile_about = profile.about.clone();
        self.profile_pronouns = profile.pronouns.clone();
        self.profile_links = profile.links.join("\n");
        self.profile_editing = true;
    }

    /// Discard the drafts and go back to the read-only profile.
    pub fn cancel_profile_edit(&mut self) {
        self.profile_editing = false;
        if let Some(profile) = &self.profile {
            self.profile_about = profile.about.clone();
            self.profile_pronouns = profile.pronouns.clone();
            self.profile_links = profile.links.join("\n");
        }
    }

    /// Validate and trim the draft into a save request.
    ///
    /// Blank link lines are dropped, each remaining link must be http(s), and
    /// the byte caps the daemon enforces are checked first. A refused draft
    /// leaves the dialog in edit mode so the reader can fix it.
    pub fn profile_save_request(&self) -> Result<Action, String> {
        let Some(guild_id) = self.profile_guild else {
            return Err("no profile is open".to_string());
        };
        let about = self.profile_about.trim().to_string();
        let pronouns = self.profile_pronouns.trim().to_string();
        if about.len() > MAX_PROFILE_ABOUT_BYTES {
            return Err(format!(
                "about is {} bytes, over the {MAX_PROFILE_ABOUT_BYTES} limit",
                about.len()
            ));
        }
        if pronouns.len() > MAX_PROFILE_PRONOUNS_BYTES {
            return Err(format!(
                "pronouns are {} bytes, over the {MAX_PROFILE_PRONOUNS_BYTES} limit",
                pronouns.len()
            ));
        }
        let mut links = Vec::new();
        for link in self.profile_links.split_whitespace() {
            let link = link.trim();
            if !link.starts_with("http://") && !link.starts_with("https://") {
                return Err(format!("{link} is not an http(s) link"));
            }
            if link.len() > MAX_PROFILE_LINK_BYTES {
                return Err(format!(
                    "one link is {} bytes, over the {MAX_PROFILE_LINK_BYTES} limit",
                    link.len()
                ));
            }
            links.push(link.to_string());
        }
        if links.len() > MAX_PROFILE_LINKS {
            return Err(format!(
                "{} links, the limit is {MAX_PROFILE_LINKS}",
                links.len()
            ));
        }
        Ok(Action::SaveProfile {
            guild_id,
            about,
            pronouns,
            links,
            avatar: self
                .identity
                .and_then(|author| self.avatar_hashes.get(&author).copied()),
        })
    }

    /// The decoded avatar for `author`, when one is cached.
    #[cfg(feature = "ui")]
    pub fn avatar_image(&self, author: AuthorId) -> Option<&egui::TextureHandle> {
        let hash = self.avatar_hashes.get(&author)?;
        self.avatar_textures.get(hash)
    }

    /// Decode every avatar blob that has no texture yet.
    ///
    /// The decode is bounded and runs once per hash. A bad image is marked
    /// invalid so a hostile or broken blob cannot be retried every frame.
    #[cfg(feature = "ui")]
    pub fn ensure_avatars(&mut self, ctx: &egui::Context) {
        let pending: Vec<(AttachmentId, Vec<u8>)> = self
            .avatar_bytes
            .iter()
            .map(|(hash, bytes)| (*hash, bytes.clone()))
            .collect();
        for (hash, bytes) in pending {
            if self.avatar_textures.contains_key(&hash) || self.avatar_invalid.contains(&hash) {
                continue;
            }
            match decode_avatar(&bytes) {
                Some((width, height, rgba)) => {
                    let image = egui::ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                    let texture = ctx.load_texture(
                        format!("ovvc-avatar-{hash:?}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.avatar_textures.insert(hash, texture);
                }
                None => {
                    self.avatar_invalid.insert(hash);
                    self.notice = Some("the avatar image could not be decoded".to_string());
                }
            }
        }
    }

    /// Decode every image attachment preview that has no texture yet.
    #[cfg(feature = "ui")]
    pub fn ensure_attachment_previews(&mut self, ctx: &egui::Context) {
        let pending: Vec<(AttachmentId, Vec<u8>)> = self
            .attachment_preview_bytes
            .iter()
            .map(|(hash, bytes)| (*hash, bytes.clone()))
            .collect();
        for (hash, bytes) in pending {
            if self.attachment_previews.contains_key(&hash)
                || self.attachment_preview_invalid.contains(&hash)
            {
                continue;
            }
            match decode_image(&bytes, 8 * 1024 * 1024, 2048) {
                Some((width, height, rgba)) => {
                    let image = egui::ColorImage::from_rgba_unmultiplied([width, height], &rgba);
                    let texture = ctx.load_texture(
                        format!("ovvc-preview-{hash:?}"),
                        image,
                        egui::TextureOptions::LINEAR,
                    );
                    self.attachment_previews.insert(hash, texture);
                }
                None => {
                    self.attachment_preview_invalid.insert(hash);
                }
            }
        }
    }

    // --- direct messages ---------------------------------------------------

    /// Whether `guild_id` is one of the direct conversations already listed.
    pub fn is_direct_guild(&self, guild_id: GuildId) -> bool {
        self.direct_messages
            .iter()
            .any(|conversation| conversation.guild.id == guild_id)
    }

    /// Whether the connected daemon advertised `capability` at the handshake.
    pub fn supports_capability(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|item| item == capability)
    }

    /// The direct conversation currently selected, if it is one.
    pub fn selected_dm(&self) -> Option<&DirectConversation> {
        let guild_id = self.selected_guild?;
        self.direct_messages
            .iter()
            .find(|conversation| conversation.guild.id == guild_id)
    }

    /// A direct conversation's peer name, falling back to a short author id.
    pub fn dm_name(&self, conversation: &DirectConversation) -> String {
        let name = conversation.peer.display_name.trim();
        if name.is_empty() {
            short_id(&conversation.peer.author.to_string())
        } else {
            name.to_string()
        }
    }

    pub fn dm_unread_for(&self, guild_id: GuildId) -> usize {
        self.dm_unread.get(&guild_id).copied().unwrap_or(0)
    }

    /// Clear the badge once the conversation is being read.
    pub fn mark_dm_read(&mut self, guild_id: GuildId) {
        self.dm_unread.insert(guild_id, 0);
    }

    pub fn presence_for(&self, author: AuthorId) -> PresenceStatus {
        if self.identity == Some(author) {
            return self.own_presence;
        }
        if let Some(status) = self.presence.get(&author) {
            return *status;
        }
        // The control snapshot carries the status a peer announced on join, so
        // the panel does not have to wait for that peer's next presence frame,
        // which may never come. The live map still wins when it has an entry,
        // because it is updated by frames that arrive after the snapshot.
        self.control
            .as_ref()
            .and_then(|control| {
                control
                    .roster
                    .iter()
                    .find(|member| member.author == author)
                    .map(|member| member.presence)
            })
            .unwrap_or(PresenceStatus::Offline)
    }

    /// The last frame time the control roster holds for `author`, if any.
    ///
    /// The friend list itself carries no presence or last-seen field, so this
    /// is only populated for someone in the selected guild's control session.
    /// A friend outside that roster has no value and the rail says so instead
    /// of inventing one.
    pub fn last_seen_for(&self, author: AuthorId) -> Option<u64> {
        self.control.as_ref().and_then(|control| {
            control
                .roster
                .iter()
                .find(|member| member.author == author)
                .map(|member| member.last_seen_ms)
                .filter(|last_seen| *last_seen > 0)
        })
    }

    /// The friend rows the Friends/DM rail shows for `section`.
    ///
    /// The daemon has one list; the filter is local. Accepted friends sort by
    /// presence then display name so an online friend is never buried under an
    /// offline row. Pending and blocked rows keep the daemon's author order.
    pub fn friends_in_section(&self, section: FriendsSection) -> Vec<FriendEntry> {
        let mut rows: Vec<FriendEntry> = self
            .friends
            .iter()
            .filter(|entry| match section {
                FriendsSection::All => entry.state == FriendState::Friends,
                FriendsSection::Online => {
                    entry.state == FriendState::Friends
                        && self.presence_for(entry.author) == PresenceStatus::Online
                }
                FriendsSection::Pending => entry.state.is_pending(),
                FriendsSection::Blocked => entry.state == FriendState::Blocked,
            })
            .cloned()
            .collect();
        if matches!(section, FriendsSection::All | FriendsSection::Online) {
            rows.sort_by(|left, right| {
                presence_rank(self.presence_for(left.author))
                    .cmp(&presence_rank(self.presence_for(right.author)))
                    .then_with(|| {
                        self.display_name(left.author)
                            .to_lowercase()
                            .cmp(&self.display_name(right.author).to_lowercase())
                    })
            });
        }
        rows
    }

    pub fn typing_in(&self, channel: ChannelId, now_ms: u64) -> Vec<AuthorId> {
        let mut authors: Vec<AuthorId> = self
            .typing
            .iter()
            .filter(|((id, author), until)| {
                *id == channel && **until > now_ms && !self.is_self(*author)
            })
            .map(|((_, author), _)| *author)
            .collect();
        authors.sort();
        authors
    }

    /// The newest message in the selected channel, if any.
    pub fn latest_event_id(&self) -> Option<EventId> {
        self.messages.last().map(|message| message.event_id)
    }

    // --- daemon replies ---------------------------------------------------

    pub fn apply_message(&mut self, message: Message) {
        match message {
            Message::Reply { tag, result } => self.apply_reply(tag, result),
            Message::Event(event) => self.apply_event(event),
            Message::DaemonState(state) => {
                self.connected = state.connected;
                self.reconnect_attempts = state.reconnect_attempts;
                if let Some(welcome) = state.daemon {
                    self.daemon_version = Some(welcome.daemon_version);
                    self.identity = Some(welcome.author_id);
                    self.public_key_hex = Some(welcome.public_key_hex);
                }
                if let Some(error) = state.last_error {
                    self.daemon_error = Some(error);
                } else if state.connected {
                    self.daemon_error = None;
                }
                self.capabilities = state.capabilities;
            }
            Message::BridgeError(error) => self.report(ErrorClass::Operational, None, error),
            // The application answers a resync by clearing its request flags,
            // not by folding it into the view state.
            Message::Resync => {}
            Message::AttachmentStaged { path, result } => match result {
                Ok(staged) => {
                    self.staged_attachments.push(staged);
                    self.notice = Some(format!(
                        "attached {} ({})",
                        self.staged_attachments
                            .last()
                            .map(|staged| staged.attachment.name.clone())
                            .unwrap_or_default(),
                        ovvc_core::human_size(
                            self.staged_attachments
                                .last()
                                .map(|staged| staged.attachment.size)
                                .unwrap_or_default(),
                        )
                    ));
                }
                Err(error) => {
                    self.report(
                        ErrorClass::User,
                        Some("attachment"),
                        format!("could not attach {}: {error}", path.display()),
                    );
                }
            },
            Message::AttachmentSaved { name, result } => match result {
                Ok(path) => {
                    self.notice = Some(format!("saved {name} to {}", path.display()));
                    if let Err(error) = open_path(&path) {
                        self.report(
                            ErrorClass::Operational,
                            Some("files"),
                            format!("saved {}, but could not open it: {error}", path.display()),
                        );
                    }
                }
                Err(error) => self.report(
                    ErrorClass::User,
                    Some("attachment"),
                    attachment_save_message(&name, &error),
                ),
            },
        }
    }

    /// Return to chat after leaving a commune. Its history stays local, so the
    /// guild row is not removed; the selection and the call state are.
    fn finish_leave(&mut self, guild_id: GuildId) {
        if self.selected_guild == Some(guild_id) {
            self.selected_guild = None;
            self.channels.clear();
            self.members.clear();
            self.selected_channel = None;
            self.connection = None;
            self.voice.clear_all();
        }
        self.screen = ScreenView::Chat;
        self.dialog = Dialog::None;
        self.commune_action = None;
    }

    /// Return to chat after deleting the local copy. Unlike leaving, the
    /// commune row and any direct row for it must disappear.
    fn finish_delete(&mut self, guild_id: GuildId) {
        self.guilds.retain(|guild| guild.id != guild_id);
        self.direct_messages
            .retain(|conversation| conversation.guild.id != guild_id);
        if self.dm.selected == Some(guild_id) {
            self.dm.close_window();
        }
        self.finish_leave(guild_id);
    }

    pub fn apply_reply(&mut self, tag: RequestTag, result: Result<Reply, IpcError>) {
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                self.searching = false;
                self.history_loading = false;
                // A refused connect must stop the connection poll, otherwise
                // the GUI keeps asking a daemon that already said no.
                if matches!(tag, RequestTag::Connect(_)) {
                    self.connect_requested = None;
                }
                // The checkboxes were changed before the daemon answered, so a
                // refused save leaves this window showing a state the daemon
                // does not hold. Ask for the real settings on the next frame.
                if matches!(tag, RequestTag::SetNotificationSettings) {
                    self.settings_stale = true;
                }
                if matches!(tag, RequestTag::VideoOptions) {
                    self.video_options_stale = true;
                }
                if matches!(tag, RequestTag::SetSocialSettings) {
                    self.social_stale = true;
                }
                if matches!(
                    tag,
                    RequestTag::SocialSettings | RequestTag::Friends | RequestTag::PeerBlock
                ) {
                    self.social_stale = true;
                    self.friends_stale = true;
                }
                // A failed profile read must stop the loading marker without
                // clearing `profile_stale`, so it does not become a retry loop;
                // the dialog offers an explicit retry instead.
                if matches!(&tag, RequestTag::MemberProfile { .. }) {
                    self.profile_loading = false;
                }
                if matches!(&tag, RequestTag::SetProfile) {
                    self.profile_saving = false;
                }
                if matches!(&tag, RequestTag::OpenDirectMessage { .. }) {
                    self.dm_opening = None;
                }
                if matches!(&tag, RequestTag::DmSearch { .. }) {
                    self.dm.searching = false;
                }
                if matches!(
                    &tag,
                    RequestTag::DmCall { .. }
                        | RequestTag::DmControl { .. }
                        | RequestTag::DmVoice { .. }
                        | RequestTag::DmVoiceAudio { .. }
                        | RequestTag::DmVoiceJoin { .. }
                        | RequestTag::DmVoiceLeave { .. }
                        | RequestTag::DmVoiceState { .. }
                ) {
                    let code = ovvc_frontend::error_code_for(error.class(), Some("dm call"));
                    self.dm.call_code = Some(code.id);
                    self.dm.call_refresh = false;
                }
                // A refused capture (no camera backend, a cancelled portal, a
                // missing ffmpeg) belongs on the voice panel, not only in the
                // window's general error line.
                if matches!(&tag, RequestTag::Video { .. }) {
                    self.voice.error = Some(error.message.clone());
                }
                // A failed post keeps its files staged; the pending list only
                // exists to clear them after a post the daemon accepted.
                if let RequestTag::SendRichMessage(send_id) = tag {
                    self.pending_attachments.remove(&send_id);
                }
                if let RequestTag::AvatarBlob { hash } = tag {
                    self.avatar_invalid.insert(hash);
                }
                if let RequestTag::AttachmentPreview { hash } = tag {
                    self.attachment_preview_fetching.remove(&hash);
                    self.attachment_preview_invalid.insert(hash);
                }
                // An older daemon has no forward-log op. Do not retry every
                // frame; record that the role view is incomplete and let the
                // tab say so.
                if matches!(tag, RequestTag::GuildEvents(_)) {
                    self.roles.loading = false;
                    self.roles.failed = true;
                    self.roles.note = Some(
                        "this daemon did not return the commune log, so roles and the audit view are incomplete"
                            .to_string(),
                    );
                }
                // A refused history load is a state of its channel, not a
                // banner. A visibility refusal clears the transcript and draws
                // the denied state; any other failure draws "could not load"
                // instead of letting the window look empty.
                if let RequestTag::HistoryBefore {
                    guild_id,
                    channel_id,
                    ..
                } = &tag
                {
                    self.handle_history_error(*guild_id, *channel_id, &error);
                    return;
                }
                // A failed DM history must stop its own spinner; the commune's
                // `history_loading` was already cleared above.
                if matches!(&tag, RequestTag::DmHistory { .. }) {
                    self.dm.history_loading = false;
                }
                // A visibility refusal on a blob reads as "not available to
                // you", never as a missing file or a retry prompt.
                let class = error.class();
                let message = if is_visibility_refusal(&error.message) {
                    format!("not available to you: {}", error.message)
                } else {
                    error.message
                };
                // A stable refusal token names a more specific code than the
                // request tag can. This is what makes `PEER_BLOCKED` (and an
                // older daemon's `DM_FRIENDS_ONLY`) reachable in the dialog.
                let context = ["PEER_BLOCKED", "DM_FRIENDS_ONLY"]
                    .into_iter()
                    .find(|token| message.starts_with(token))
                    .or_else(|| context_for_tag(&tag));
                self.report(class, context, message);
                return;
            }
        };
        match (tag, reply) {
            (
                RequestTag::Identity,
                Reply::Identity {
                    author_id,
                    public_key_hex,
                    ..
                },
            ) => {
                self.identity = Some(author_id);
                self.public_key_hex = Some(public_key_hex);
            }
            (RequestTag::Status, Reply::Status(status)) => {
                self.status = Some(status);
            }
            (RequestTag::Guilds, Reply::Guilds(guilds)) => {
                // A direct conversation is an ordinary guild in the store, but
                // it must survive a guild list that was taken before it synced.
                let keep = self.selected_guild.filter(|id| {
                    guilds.iter().any(|guild| guild.id == *id)
                        || self
                            .direct_messages
                            .iter()
                            .any(|conversation| conversation.guild.id == *id)
                });
                if keep.is_none() {
                    self.selected_guild = guilds.first().map(|guild| guild.id);
                    self.policy = None;
                    self.voice.clear_all();
                    self.channels.clear();
                    self.threads.clear();
                    self.thread_message_counts.clear();
                    self.open_thread = None;
                    self.open_thread_context = None;
                    self.members.clear();
                    self.selected_channel = None;
                    self.events.clear();
                    self.messages.clear();
                    self.loaded_channel = None;
                    self.reset_history_window();
                }
                self.guilds = guilds;
                let conversations = self.direct_messages.clone();
                for conversation in conversations {
                    if !self
                        .guilds
                        .iter()
                        .any(|guild| guild.id == conversation.guild.id)
                    {
                        self.guilds.push(conversation.guild);
                    }
                }
            }
            (RequestTag::ChannelTree(guild_id), Reply::ChannelTree(tree)) => {
                if self.dm.selected == Some(guild_id) {
                    self.dm.channel = tree
                        .channels
                        .iter()
                        .find(|channel| channel.kind == ChannelKind::Text)
                        .map(|channel| channel.id);
                    self.dm.loaded_channel = None;
                    self.dm.history_loading = false;
                }
                if self.selected_guild == Some(guild_id) {
                    self.apply_channel_tree(guild_id, tree.categories, tree.channels);
                }
            }
            (RequestTag::CreateCategory(guild_id), Reply::Category(category)) => {
                if self.selected_guild == Some(guild_id)
                    && !self
                        .categories
                        .iter()
                        .any(|existing| existing.id == category.id)
                {
                    self.categories.push(category);
                    self.sort_sidebar();
                }
                self.dialog = Dialog::None;
                self.dialog_input.clear();
            }
            (RequestTag::NotificationSettings, Reply::NotificationSettings(settings)) => {
                self.notification_settings = settings;
                self.sync_quiet_fields();
            }
            (RequestTag::Policy(guild_id), Reply::Policy(view)) => {
                if self.selected_guild == Some(guild_id) {
                    self.policy = Some(view);
                }
            }
            (
                RequestTag::AudioDevices,
                Reply::AudioDevices {
                    devices,
                    capture_device,
                    playback_device,
                },
            ) => {
                self.audio_devices = devices;
                self.capture_device = capture_device;
                self.playback_device = playback_device;
            }
            (RequestTag::VideoOptions, Reply::VideoOptions(options)) => {
                self.video_options = Some(options);
                self.video_options_stale = false;
            }
            (RequestTag::VideoStatus, Reply::VideoStatus(status)) => {
                self.video_status = status;
                self.video_status_stale = false;
            }
            (RequestTag::VoiceInput, Reply::VoiceInput(settings)) => {
                // The roster's older two-state flag follows the stored mode, so
                // a restart in push-to-talk still marks the member as PTT.
                self.voice.push_to_talk = settings.mode == ovvc_ipc::VoiceInputMode::PushToTalk;
                self.voice.input = settings;
                self.voice.input_stale = false;
            }
            (RequestTag::LeaveGuild { guild_id }, Reply::Unit) => {
                self.finish_leave(guild_id);
            }
            (RequestTag::DeleteGuild { guild_id }, Reply::Unit) => {
                self.finish_delete(guild_id);
            }
            (RequestTag::SocialSettings, Reply::SocialSettings(settings)) => {
                self.social = settings;
                self.social_stale = false;
            }
            (RequestTag::Friends, Reply::Friends(friends)) => {
                self.friends = friends;
                self.friends_stale = false;
            }
            (RequestTag::PeerBlock, Reply::Friends(friends)) => {
                self.friends = friends;
                self.friends_stale = false;
            }
            (RequestTag::FriendWrite, Reply::Event(_)) => {
                // The signed event is applied to the graph and comes back as
                // `FriendsChanged`; do not claim a row before then.
                self.friends_stale = true;
            }
            (RequestTag::Members(guild_id), Reply::Members(members)) => {
                if self.selected_guild == Some(guild_id) {
                    self.members = members;
                    self.members_stale = false;
                }
            }
            (RequestTag::GuildEvents(guild_id), Reply::HistoryPage(page)) => {
                // The guild may have changed while the page was in flight; the
                // new selection owns its own role state and its own request.
                if self.selected_guild == Some(guild_id) {
                    for event in &page.events {
                        self.roles.apply_event(guild_id, event);
                    }
                    self.roles.pages = self.roles.pages.saturating_add(1);
                    if page.more {
                        // The page carries its own resume position (the last
                        // event the daemon examined). An empty page with more
                        // still advances; it never marks the fold loaded.
                        let next = Self::next_page_cursor(&page.events, false, None);
                        self.roles.next_cursor = next;
                        self.roles.loading = next.is_some();
                        if next.is_none() {
                            self.roles.note = Some(
                                "the commune log returned a page with no events; the rest of the log cannot be paged"
                                    .to_string(),
                            );
                        }
                    } else {
                        self.roles.loading = false;
                        self.roles.loaded = true;
                        self.roles.next_cursor = None;
                        self.reconcile_denied_channels();
                    }
                }
            }
            (RequestTag::GuildEvents(_), _) => {
                // A daemon or fake that answers the forward-log op with
                // something other than a page cannot supply the fold. Stop
                // asking and say the view is incomplete.
                self.roles.loading = false;
                self.roles.failed = true;
            }
            (
                RequestTag::HistoryBefore {
                    guild_id,
                    channel_id,
                    cursor,
                },
                Reply::HistoryPage(page),
            ) => {
                // The bridge has no `Events::next` to pass, so a page that
                // filtered every event stops at a filtered-page state instead
                // of being folded as an empty channel.
                self.apply_history_page(guild_id, channel_id, cursor, page, None);
            }
            (RequestTag::Unread(guild_id), Reply::Unread(counts)) => {
                // Keep a per-guild total so the guild tabs can badge the
                // communes that are not selected. The channel map itself only
                // ever describes the selected guild.
                let total = counts.values().sum();
                self.unread_by_guild.insert(guild_id, total);
                if self.selected_guild == Some(guild_id) {
                    self.unread = counts;
                    if self.is_direct_guild(guild_id) {
                        self.dm_unread.insert(guild_id, total);
                    }
                }
            }
            (RequestTag::DmSend, Reply::Event(event)) => self.push_dm_event(event),
            (RequestTag::SendRichMessage(send_id), Reply::Event(_)) => {
                // The daemon accepted that message, so the files it carried can
                // leave the composer. Only this send's entries go, and only if
                // they are still staged, so a file attached while the post was
                // in flight survives.
                if let Some(sent) = self.pending_attachments.remove(&send_id) {
                    self.staged_attachments
                        .retain(|staged| !sent.contains(staged));
                }
            }
            (RequestTag::Search(_), Reply::Search(hits)) => {
                self.searching = false;
                self.search_hits = hits;
                self.search_more = false;
            }
            (RequestTag::Search(_), Reply::SearchPage { hits, more }) => {
                self.searching = false;
                self.search_hits = hits;
                self.search_more = more;
            }
            (RequestTag::DmSearch { guild_id }, Reply::Search(hits)) => {
                if self.dm.selected == Some(guild_id) {
                    self.dm.searching = false;
                    self.dm.search_hits = hits;
                    self.dm.search_more = false;
                }
            }
            (RequestTag::DmSearch { guild_id }, Reply::SearchPage { hits, more }) => {
                if self.dm.selected == Some(guild_id) {
                    self.dm.searching = false;
                    self.dm.search_hits = hits;
                    self.dm.search_more = more;
                }
            }
            (
                RequestTag::DmCall { guild_id },
                Reply::DmCall {
                    channel_id,
                    snapshot,
                },
            ) => {
                if self.dm.selected == Some(guild_id) {
                    self.dm.call_channel = Some(channel_id);
                    self.dm.call_voice = Some(snapshot);
                    self.dm.call_code = None;
                    self.dm.call_refresh = true;
                }
            }
            (
                RequestTag::DmVoice {
                    guild_id,
                    channel_id,
                },
                Reply::Voice(snapshot),
            )
            | (
                RequestTag::DmVoiceJoin {
                    guild_id,
                    channel_id,
                },
                Reply::Voice(snapshot),
            )
            | (
                RequestTag::DmVoiceLeave {
                    guild_id,
                    channel_id,
                },
                Reply::Voice(snapshot),
            )
            | (
                RequestTag::DmVoiceState {
                    guild_id,
                    channel_id,
                },
                Reply::Voice(snapshot),
            ) => {
                if self.dm.selected == Some(guild_id) {
                    self.dm.call_channel = Some(channel_id);
                    self.dm.call_voice = snapshot;
                    self.dm.call_code = None;
                }
            }
            (
                RequestTag::DmVoiceAudio {
                    guild_id,
                    channel_id,
                },
                Reply::VoiceAudio(stats),
            ) => {
                if self.dm.selected == Some(guild_id) && self.dm.call_channel == Some(channel_id) {
                    self.dm.call_audio = stats;
                }
            }
            (RequestTag::DmControl { guild_id, .. }, Reply::Control(snapshot)) => {
                if self.dm.selected == Some(guild_id) {
                    self.dm.call_control = Some(snapshot);
                }
            }
            (
                RequestTag::JoinControl {
                    guild_id,
                    session_id,
                },
                Reply::Control(snapshot),
            ) => {
                if self.selected_guild == Some(guild_id) && snapshot.session_id == session_id {
                    self.control = Some(snapshot);
                    self.session_id = Some(session_id);
                }
            }
            (RequestTag::CreateGuild, Reply::GuildCreated(guild)) => {
                if !self.guilds.iter().any(|existing| existing.id == guild.id) {
                    self.guilds.push(guild.clone());
                }
                self.selected_guild = Some(guild.id);
                self.policy = None;
                self.channels.clear();
                self.selected_channel = None;
                self.events.clear();
                self.messages.clear();
                self.loaded_channel = None;
                self.reset_history_window();
                self.dialog = Dialog::None;
            }
            (RequestTag::CreateChannel(guild_id), Reply::Channel(channel)) => {
                if self.selected_guild == Some(guild_id)
                    && !self
                        .channels
                        .iter()
                        .any(|existing| existing.id == channel.id)
                {
                    self.channels.push(ChannelView {
                        id: channel.id,
                        guild_id: channel.guild_id,
                        name: channel.name,
                        created_by: channel.created_by,
                        created_at: channel.created_at,
                        kind: self.channel_kind,
                        parent: self.channel_parent,
                    });
                    self.sort_sidebar();
                }
                self.dialog = Dialog::None;
                self.dialog_input.clear();
            }
            (
                RequestTag::CreateThread {
                    guild_id,
                    parent_channel,
                    parent_message,
                },
                Reply::Channel(channel),
            ) => {
                if self.selected_guild == Some(guild_id) {
                    let thread = ThreadView {
                        channel: ChannelView {
                            id: channel.id,
                            guild_id: channel.guild_id,
                            name: channel.name,
                            created_by: channel.created_by,
                            created_at: channel.created_at,
                            kind: ChannelKind::Thread,
                            parent: None,
                        },
                        parent_channel,
                        parent_message,
                    };
                    self.insert_thread(thread);
                    self.thread_message_counts.entry(channel.id).or_insert(0);
                    self.dialog = Dialog::None;
                    self.dialog_input.clear();
                    self.thread_parent = None;
                    // Open the thread from the reply, not before the write:
                    // a refused create leaves the reader where they were.
                    self.open_thread(channel.id);
                }
            }
            (
                RequestTag::ListThreads {
                    guild_id,
                    parent_channel,
                },
                Reply::Threads(threads),
            ) => {
                if self.selected_guild == Some(guild_id) {
                    self.threads
                        .retain(|thread| thread.parent_channel != parent_channel);
                    let known: HashSet<ChannelId> = threads
                        .iter()
                        .map(|thread| thread.channel.id)
                        .chain(self.threads.iter().map(|thread| thread.channel.id))
                        .collect();
                    self.thread_message_counts
                        .retain(|channel, _| known.contains(channel));
                    for thread in threads {
                        self.insert_thread(thread);
                    }
                    self.threads_stale = false;
                }
            }
            (RequestTag::RenameChannel(_), _) | (RequestTag::MoveChannel(_), _) => {
                self.dialog = Dialog::None;
                self.channel_target = None;
                self.rename_input.clear();
            }
            (RequestTag::JoinGuild, Reply::Guild(Some(guild))) => {
                if !self.guilds.iter().any(|existing| existing.id == guild.id) {
                    self.guilds.push(guild.clone());
                }
                self.selected_guild = Some(guild.id);
                self.policy = None;
                self.channels.clear();
                self.selected_channel = None;
                self.reset_history_window();
                self.dialog = Dialog::None;
                self.join_code.clear();
            }
            (RequestTag::JoinGuild, Reply::Guild(None)) => {
                self.report(
                    ErrorClass::User,
                    Some("join"),
                    "the invite named a commune the daemon could not load",
                );
            }
            (RequestTag::Connection(guild_id), Reply::Connection(connection)) => {
                if self.selected_guild == Some(guild_id) {
                    if connection.connected && connection.guild_id == guild_id {
                        // The daemon has answered for the guild that was asked.
                        self.connect_requested = None;
                    }
                    // A snapshot taken before the node finished starting can
                    // arrive after its Listening event, because the daemon
                    // handles each frame on its own task. While a connect is
                    // still pending, a "not connected" answer must not undo a
                    // connection the daemon already announced; the next poll
                    // settles it.
                    let stale_offline = !connection.connected
                        && self.connect_requested.is_some()
                        && self.connection.as_ref().is_some_and(|current| {
                            current.guild_id == guild_id && current.connected
                        });
                    if !stale_offline {
                        if connection.connected {
                            self.online_hint = Some(connection.guild_id);
                        } else if self.online_hint == Some(connection.guild_id) {
                            self.online_hint = None;
                        }
                        self.connection = Some(connection);
                    }
                }
            }
            (RequestTag::Connect(guild_id), Reply::Unit) => {
                // The daemon accepted the request. The guild only counts as
                // online once a connection snapshot or a Listening event says
                // so, so the strip says what is actually being waited on.
                self.connect_requested = Some(guild_id);
                self.notice = Some("connecting: waiting for a listen address".to_string());
            }
            (RequestTag::Disconnect(guild_id), Reply::Unit) => {
                self.connect_requested = None;
                self.mark_offline(guild_id);
                self.notice = Some("offline".to_string());
            }
            (RequestTag::CreateInvite(_), Reply::Invite(invite)) => match invite.encode() {
                Ok(code) => self.invite_code = code,
                Err(error) => {
                    self.report(ErrorClass::User, Some("invite"), error.to_string());
                }
            },
            (RequestTag::MemberProfile { guild_id, author }, Reply::Member(profile)) => {
                // A reply for a closed or replaced dialog is dropped: the tag
                // no longer matches what the profile panel is showing.
                if self.profile_guild == Some(guild_id) && self.profile_author == Some(author) {
                    if !self.profile_editing {
                        self.profile_about = profile.about.clone();
                        self.profile_pronouns = profile.pronouns.clone();
                        self.profile_links = profile.links.join("\n");
                    }
                    self.profile = Some(profile);
                    self.profile_loading = false;
                    self.profile_stale = false;
                    if std::mem::take(&mut self.profile_edit_on_load) {
                        self.begin_profile_edit();
                    }
                }
            }
            (RequestTag::AvatarProfile { guild_id, author }, Reply::Member(profile)) => {
                if let Some(hash) = profile.avatar {
                    self.avatar_hashes.insert(author, hash);
                    self.avatar_fetch_queue.push((guild_id, hash));
                } else {
                    self.avatar_hashes.remove(&author);
                }
                if self.identity == Some(author) {
                    self.self_profile = Some(profile);
                }
            }
            (RequestTag::AvatarBlob { hash }, Reply::Blob(Some(bytes))) => {
                self.avatar_bytes.insert(hash, bytes);
            }
            (RequestTag::AvatarBlob { hash }, Reply::Blob(None)) => {
                self.avatar_invalid.insert(hash);
                self.notice = Some("the avatar image is not available".to_string());
            }
            (RequestTag::AttachmentPreview { hash }, Reply::Blob(Some(bytes))) => {
                self.attachment_preview_fetching.remove(&hash);
                self.attachment_preview_bytes.insert(hash, bytes);
            }
            (RequestTag::AttachmentPreview { hash }, Reply::Blob(None)) => {
                self.attachment_preview_fetching.remove(&hash);
                self.attachment_preview_invalid.insert(hash);
            }
            (RequestTag::SetProfile, Reply::Event(event)) => {
                if let EventKind::MemberProfileUpdatedV2 { avatar, .. } = &event.body.kind
                    && self.identity == Some(event.body.author)
                {
                    self.avatar_hashes.insert(event.body.author, *avatar);
                }
                self.profile_saving = false;
                self.profile_editing = false;
                // The daemon also emits the profile event, but asking now keeps
                // the derived counts and updated_at current without waiting for
                // it to reach this frontend.
                self.profile_stale = true;
                self.notice = Some("profile saved".to_string());
            }
            (RequestTag::OpenDirectMessage { peer }, Reply::GuildCreated(guild)) => {
                let opened_here = self.dm_opening == Some(peer);
                self.dm_opening = None;
                self.direct_messages_stale = true;
                let peer_member = self
                    .members
                    .iter()
                    .find(|member| member.author == peer)
                    .cloned();
                if !self.guilds.iter().any(|existing| existing.id == guild.id) {
                    self.guilds.push(guild.clone());
                }
                if let Some(member) = peer_member
                    && !self
                        .direct_messages
                        .iter()
                        .any(|conversation| conversation.guild.id == guild.id)
                {
                    self.direct_messages.push(DirectConversation {
                        guild: guild.clone(),
                        peer: member,
                    });
                }
                if opened_here {
                    let name = self.display_name(peer);
                    self.close_profile();
                    let peer_member = self
                        .members
                        .iter()
                        .find(|member| member.author == peer)
                        .cloned()
                        .unwrap_or(MemberInfo {
                            guild_id: guild.id,
                            author: peer,
                            display_name: name.clone(),
                            joined_at: 0,
                        });
                    self.dm
                        .conversations
                        .retain(|conversation| conversation.guild.id != guild.id);
                    self.dm.conversations.push(DirectConversation {
                        guild: guild.clone(),
                        peer: peer_member,
                    });
                    // The profile's message action opens the dm page, not a
                    // separate window, and leaves the commune selection alone.
                    self.dm.open_window();
                    self.dm.stale = false;
                    self.dm.select(guild.id);
                    self.dm.channel_requested = true;
                    self.notice = Some(format!("dm with {name}"));
                }
            }
            (RequestTag::DirectMessages, Reply::DirectMessages(conversations)) => {
                self.direct_messages_stale = false;
                let guilds = conversations;
                for conversation in &guilds {
                    if !self
                        .guilds
                        .iter()
                        .any(|guild| guild.id == conversation.guild.id)
                    {
                        self.guilds.push(conversation.guild.clone());
                    }
                }
                let listed: HashSet<GuildId> = guilds
                    .iter()
                    .map(|conversation| conversation.guild.id)
                    .collect();
                self.dm_unread
                    .retain(|guild_id, _| listed.contains(guild_id));
                self.direct_messages = guilds;
            }
            (RequestTag::DmConversations, Reply::DirectMessages(conversations)) => {
                for conversation in &conversations {
                    if !self
                        .guilds
                        .iter()
                        .any(|guild| guild.id == conversation.guild.id)
                    {
                        self.guilds.push(conversation.guild.clone());
                    }
                }
                self.dm.conversations = conversations;
                self.dm.stale = false;
                if self.dm.selected.is_some_and(|guild_id| {
                    !self
                        .dm
                        .conversations
                        .iter()
                        .any(|conversation| conversation.guild.id == guild_id)
                }) {
                    self.dm.selected = None;
                    self.dm.channel = None;
                    self.dm.messages.clear();
                    self.dm.loaded_channel = None;
                    self.dm.history_loading = false;
                }
            }
            (RequestTag::DmOpen { peer }, Reply::GuildCreated(guild)) => {
                if !self.guilds.iter().any(|existing| existing.id == guild.id) {
                    self.guilds.push(guild.clone());
                }
                let member = self
                    .members
                    .iter()
                    .find(|member| member.author == peer)
                    .cloned()
                    .unwrap_or(MemberInfo {
                        guild_id: guild.id,
                        author: peer,
                        display_name: self.display_name(peer),
                        joined_at: 0,
                    });
                self.dm
                    .conversations
                    .retain(|conversation| conversation.guild.id != guild.id);
                self.dm.conversations.push(DirectConversation {
                    guild: guild.clone(),
                    peer: member,
                });
                self.dm.select(guild.id);
                self.dm.channel_requested = true;
            }
            (
                RequestTag::DmHistory {
                    guild_id,
                    channel_id,
                    ..
                },
                Reply::HistoryPage(page),
            ) => {
                if self.dm.open
                    && self.dm.selected == Some(guild_id)
                    && self.dm.channel == Some(channel_id)
                {
                    self.dm.events = page.events;
                    self.dm.messages = fold_messages(&self.dm.events);
                    self.dm.loaded_channel = Some(channel_id);
                    self.dm.history_loading = false;
                }
            }
            (RequestTag::DmUnread(guild_id), Reply::Unread(counts)) => {
                // The selected guild's ordinary unread reply is authoritative;
                // this one only badges a row in another conversation, so a
                // stale answer cannot clear the open channel's marker.
                let total = counts.values().sum();
                self.dm.unread.insert(guild_id, total);
                if self.selected_guild != Some(guild_id) {
                    self.dm_unread.insert(guild_id, total);
                }
            }
            (
                RequestTag::VoiceJoin {
                    guild_id,
                    channel_id,
                },
                Reply::Voice(snapshot),
            ) => {
                if self.selected_guild == Some(guild_id) {
                    match snapshot {
                        Some(snapshot) => {
                            self.voice.guild = Some(guild_id);
                            self.voice.channel = Some(channel_id);
                            // Fresh call, so the previous service's counters
                            // and any media error would describe a transport
                            // that is already gone.
                            self.voice.audio = None;
                            self.voice.error = None;
                            self.voice.snapshots.insert(channel_id, snapshot);
                        }
                        None => {
                            self.voice.snapshots.remove(&channel_id);
                        }
                    }
                }
            }
            (
                RequestTag::VoiceLeave {
                    guild_id,
                    channel_id,
                },
                Reply::Voice(snapshot),
            ) => {
                // A leave sent on the way out of a guild can answer after the
                // new guild's snapshot has replaced the cache, so ignore it
                // when that guild is no longer on screen.
                if self.selected_guild == Some(guild_id) {
                    if self.voice.guild == Some(guild_id) && self.voice.channel == Some(channel_id)
                    {
                        self.voice.clear_call();
                    }
                    match snapshot {
                        Some(snapshot) => {
                            self.voice.snapshots.insert(channel_id, snapshot);
                        }
                        None => {
                            self.voice.snapshots.remove(&channel_id);
                        }
                    }
                }
            }
            (
                RequestTag::SetVoiceState {
                    guild_id,
                    channel_id,
                },
                Reply::Voice(snapshot),
            ) => {
                // The window may have moved on before the daemon answered; the
                // snapshot belongs to a guild that is no longer on screen.
                if self.selected_guild == Some(guild_id) {
                    match snapshot {
                        Some(snapshot) if snapshot.members.is_empty() => {
                            self.voice.snapshots.remove(&channel_id);
                            if self.voice.channel == Some(channel_id) {
                                self.voice.clear_call();
                            }
                        }
                        Some(snapshot) => {
                            self.voice.snapshots.insert(channel_id, snapshot);
                        }
                        None => {
                            self.voice.snapshots.remove(&channel_id);
                            if self.voice.channel == Some(channel_id) {
                                self.voice.clear_call();
                            }
                        }
                    }
                }
            }
            (RequestTag::Video { on: true, .. }, Reply::Unit) => {
                self.voice.error = None;
            }
            (RequestTag::RoleWrite(_), _) => {
                // A role write is folded from the live event stream. The reply
                // only acknowledges it (an override clear answers `Unit`), so
                // nothing is mutated here and a clear needs no event payload.
            }
            _ => {}
        }
    }

    // --- channel tree -----------------------------------------------------

    fn apply_channel_tree(
        &mut self,
        guild_id: GuildId,
        categories: Vec<CategoryMeta>,
        channels: Vec<ChannelView>,
    ) {
        if self.selected_guild != Some(guild_id) {
            return;
        }
        let keep = self
            .selected_channel
            .filter(|id| channels.iter().any(|channel| channel.id == *id));
        // Install the tree first so a category override can be resolved while
        // choosing the default channel below.
        self.categories = categories;
        self.channels = channels;
        // A thread's channel row is authoritative in the tree; keep the
        // resolved thread pointed at the same name and kind.
        for thread in &mut self.threads {
            if let Some(channel) = self
                .channels
                .iter()
                .find(|channel| channel.id == thread.channel.id)
            {
                thread.channel = channel.clone();
            }
        }
        // A hidden channel is a reachable id only if something else names it,
        // so the default selection must come from a channel this account can
        // view. An already selected hidden channel is kept: its denied state
        // is the honest answer for a reachable id.
        let chosen = keep
            .or_else(|| {
                self.channels
                    .iter()
                    .find(|channel| {
                        channel.name == "general"
                            && channel.kind != ChannelKind::Thread
                            && self.can_view_channel(channel.id)
                    })
                    .map(|channel| channel.id)
            })
            .or_else(|| {
                self.channels
                    .iter()
                    .find(|channel| {
                        channel.kind == ChannelKind::Text && self.can_view_channel(channel.id)
                    })
                    .map(|channel| channel.id)
            })
            .or_else(|| {
                self.channels
                    .iter()
                    .find(|channel| {
                        channel.kind != ChannelKind::Thread && self.can_view_channel(channel.id)
                    })
                    .map(|channel| channel.id)
            });
        self.sort_sidebar();
        if chosen != self.selected_channel {
            self.select_channel(chosen);
        }
        // A guild with no channels is legal only while the creation events are
        // still arriving; keep the composer hidden.
        self.members_stale = true;
    }

    /// Keep root channels first, then categories by age with their channels.
    ///
    /// This mirrors the daemon's `view_sort_key`, so a sidebar built from live
    /// events and one loaded from the store come out in the same order.
    pub fn sort_sidebar(&mut self) {
        let ranks: HashMap<ChannelId, (u64, String)> = self
            .categories
            .iter()
            .map(|category| (category.id, (category.created_at, category.name.clone())))
            .collect();
        self.channels.sort_by(|a, b| {
            let key = |channel: &ChannelView| match channel.parent {
                None => (0u8, 0u64, String::new(), channel.name.clone()),
                Some(parent) => {
                    let (created_at, name) = ranks
                        .get(&parent)
                        .cloned()
                        .unwrap_or((u64::MAX, String::new()));
                    (1, created_at, name, channel.name.clone())
                }
            };
            key(a).cmp(&key(b))
        });
        self.categories
            .sort_by(|a, b| (a.created_at, &a.name).cmp(&(b.created_at, &b.name)));
    }

    fn sync_quiet_fields(&mut self) {
        self.quiet_start = self
            .notification_settings
            .quiet_hours
            .map(|quiet| format_minute(quiet.start_minute))
            .unwrap_or_default();
        self.quiet_end = self
            .notification_settings
            .quiet_hours
            .map(|quiet| format_minute(quiet.end_minute))
            .unwrap_or_default();
    }

    /// Commit the `HH:MM` text fields into quiet hours, or clear them.
    ///
    /// The fields are not rewritten from the settings here. A half-typed value
    /// parses to `None`, and normalising at that point used to wipe the field
    /// on the first keystroke, which made the control impossible to type into.
    ///
    /// Returns whether the settings changed. A half-typed time leaves the
    /// daemon's quiet hours alone, so typing `22:0` on the way to `22:00` does
    /// not switch quiet hours off behind the reader. Clearing both fields is
    /// still an explicit way to disable them.
    pub fn commit_quiet_hours(&mut self) -> bool {
        if self.quiet_start.trim().is_empty() && self.quiet_end.trim().is_empty() {
            let changed = self.notification_settings.quiet_hours.is_some();
            self.notification_settings.quiet_hours = None;
            return changed;
        }
        let start = parse_minute(&self.quiet_start);
        let end = parse_minute(&self.quiet_end);
        match (start, end) {
            (Some(start), Some(end)) if start != end => {
                self.notification_settings.quiet_hours = Some(QuietHours {
                    start_minute: start,
                    end_minute: end,
                });
                true
            }
            // A window that starts and ends at the same minute is no window at
            // all, which is how the fields used to clear themselves.
            (Some(start), Some(end)) if start == end => {
                let changed = self.notification_settings.quiet_hours.is_some();
                self.notification_settings.quiet_hours = None;
                changed
            }
            _ => false,
        }
    }

    // --- live events ------------------------------------------------------

    /// Record a classified diagnostic for the errors dialog and diagnostics.
    ///
    /// The daemon names media failures with several prefixes: the start-up
    /// path says WebRTC, while the manager reports `peer <id> connection
    /// failed` and rejects candidates and invalid RTP. Keep one for the VOICE
    /// panel, because the errors dialog is not where a call's media path is
    /// explained. The registry code, not the message, is what the error
    /// surface shows.
    fn apply_diagnostic(&mut self, diagnostic: Diagnostic) {
        if is_voice_media_error(&diagnostic.message) && self.voice.channel.is_some() {
            self.voice.error = Some(diagnostic.message.clone());
        }
        self.push_diagnostic(&diagnostic);
        self.error_class = Some(diagnostic.class);
        self.error_log = diagnostic.log_path;
        self.error = Some(diagnostic.message);
    }

    pub fn apply_event(&mut self, event: DaemonEvent) {
        match event {
            DaemonEvent::Connected {
                daemon_version,
                author_id,
            } => {
                self.connected = true;
                self.daemon_error = None;
                self.daemon_version = Some(daemon_version);
                self.identity = Some(author_id);
            }
            DaemonEvent::Disconnected { reason } => {
                self.connected = false;
                // The snapshot came from a daemon that is no longer answering,
                // so keeping its addresses on screen would claim a connection
                // the GUI cannot see. It is refetched on reconnect.
                self.connection = None;
                self.connect_requested = None;
                self.online_hint = None;
                self.presence_sent_at_ms = 0;
                // A request in flight when the daemon went away is not coming
                // back on this connection, so clear its marker rather than
                // leaving a dialog waiting forever.
                self.profile_loading = false;
                self.profile_saving = false;
                self.dm_opening = None;
                // The call lived in the daemon that just went away.
                self.voice.clear_all();
                self.daemon_error = Some(reason);
            }
            DaemonEvent::Event {
                guild_id,
                event,
                local,
            } => {
                if self.dm.open && self.dm.selected == Some(guild_id) {
                    self.push_dm_event(event.clone());
                }
                self.apply_signed_event(guild_id, event, local);
            }
            DaemonEvent::Presence {
                guild_id,
                author,
                status,
            } => {
                if self.selected_guild == Some(guild_id) {
                    self.presence.insert(author, status);
                }
            }
            DaemonEvent::Typing {
                guild_id,
                channel_id,
                author,
                until_ms,
            } => {
                if self.selected_guild == Some(guild_id) {
                    self.typing.insert((channel_id, author), until_ms);
                }
            }
            DaemonEvent::TypingEnded {
                guild_id,
                channel_id,
                author,
            } => {
                if self.selected_guild == Some(guild_id) {
                    self.typing.remove(&(channel_id, author));
                }
            }
            DaemonEvent::ControlState { guild_id, snapshot } => {
                let voices = snapshot.voice.clone();
                if self.selected_guild == Some(guild_id) {
                    // Voice calls live in their own per-channel sessions, and
                    // the daemon emits a `ControlState` for those too. Only the
                    // guild session's snapshot may replace the roster and
                    // session id this window tracks.
                    if snapshot.session_id == SessionId::for_guild(guild_id) {
                        self.session_id = Some(snapshot.session_id);
                        self.control = Some(snapshot);
                    }
                    // The voice session's snapshot is the call state for its
                    // channel, so it can fill the panel before the first
                    // per-channel `Voice` event.
                    self.voice.apply_control(&voices);
                }
            }
            DaemonEvent::Listening { guild_id, address } => {
                // `connect_requested` stays set until a connection snapshot
                // confirms the guild is networked, because that snapshot is
                // also what carries the peer id an invite needs.
                if self.selected_guild == Some(guild_id) {
                    // The "connecting" strip has served its purpose.
                    self.notice = None;
                }
                self.update_connection(guild_id, |connection| {
                    connection.connected = true;
                    push_unique(&mut connection.listen_addresses, address);
                });
            }
            DaemonEvent::ExternalAddr { guild_id, address } => {
                self.update_connection(guild_id, |connection| {
                    push_unique(&mut connection.external_addresses, address);
                });
            }
            DaemonEvent::ExternalAddrRemoved { guild_id, address } => {
                self.update_connection(guild_id, |connection| {
                    connection
                        .external_addresses
                        .retain(|item| item != &address);
                });
            }
            DaemonEvent::PeerConnected {
                guild_id,
                peer,
                author,
            } => {
                self.update_connection(guild_id, |connection| {
                    if let Some(existing) =
                        connection.peers.iter_mut().find(|item| item.peer == peer)
                    {
                        existing.connected = true;
                        existing.author = author;
                    } else {
                        connection.peers.push(PeerSnapshot {
                            peer,
                            author,
                            connected: true,
                            addresses: Vec::new(),
                        });
                    }
                });
            }
            DaemonEvent::PeerDisconnected { guild_id, peer, .. } => {
                self.update_connection(guild_id, |connection| {
                    connection.peers.retain(|item| item.peer != peer);
                });
            }
            DaemonEvent::Voice {
                guild_id,
                channel_id,
                snapshot,
                ..
            } => {
                // An incoming direct call should reach the page even when the
                // conversation is not the one on screen. The first snapshot
                // for a new channel is the prompt; later updates are silent.
                let is_direct = self.is_direct_guild(guild_id)
                    || self
                        .dm
                        .conversations
                        .iter()
                        .any(|conversation| conversation.guild.id == guild_id);
                if let Some(snapshot) = &snapshot
                    && is_direct
                    && self.dm.call_channel != Some(channel_id)
                    && snapshot
                        .members
                        .iter()
                        .any(|member| Some(member.author) != self.identity)
                {
                    self.dm.call_channel = Some(channel_id);
                    self.dm.call_voice = Some(snapshot.clone());
                    if !(self.dm.open && self.dm.selected == Some(guild_id)) {
                        let who = snapshot
                            .members
                            .iter()
                            .find(|member| Some(member.author) != self.identity)
                            .map(|member| self.display_name(member.author));
                        if let Some(who) = who {
                            self.notice = Some(format!("{who} started a call"));
                        }
                    }
                }
                // A direct call has its own state; the commune panel must not
                // claim it and the direct page must see its own updates.
                if self.dm.open
                    && self.dm.selected == Some(guild_id)
                    && self.dm.call_channel == Some(channel_id)
                {
                    self.dm.call_voice = snapshot.clone();
                }
                // Another guild's call cannot belong to this window; the
                // selected guild's snapshot fills in when it is selected.
                if self.selected_guild == Some(guild_id) {
                    match snapshot {
                        Some(snapshot) if snapshot.members.is_empty() => {
                            self.voice.snapshots.remove(&channel_id);
                            if self.voice.channel == Some(channel_id) {
                                self.voice.clear_call();
                            }
                        }
                        Some(snapshot) => {
                            let contains_local = self.identity.is_some_and(|author| {
                                snapshot
                                    .members
                                    .iter()
                                    .any(|member| member.author == author)
                            });
                            self.voice.prune_videos(&snapshot);
                            self.voice.snapshots.insert(channel_id, snapshot);
                            // The daemon timed this member out or another
                            // frontend left the call for us. Either way this
                            // window must stop claiming it is still in it.
                            if self.voice.channel == Some(channel_id) && !contains_local {
                                self.voice.clear_call();
                            }
                        }
                        None => {
                            self.voice.snapshots.remove(&channel_id);
                            if self.voice.channel == Some(channel_id) {
                                self.voice.clear_call();
                            }
                        }
                    }
                }
            }
            DaemonEvent::VoiceAudio {
                guild_id,
                channel_id,
                stats,
            } => {
                if self.dm.open
                    && self.dm.selected == Some(guild_id)
                    && self.dm.call_channel == Some(channel_id)
                {
                    self.dm.call_audio = Some(stats.clone());
                }
                // The counters describe the daemon's device for the local
                // member, so they only apply to the call this window joined.
                if self.selected_guild == Some(guild_id) && self.voice.channel == Some(channel_id) {
                    self.voice.audio = Some(stats);
                }
            }
            DaemonEvent::VideoFrame {
                guild_id,
                channel_id,
                author,
                source,
                timestamp_ms,
                width,
                height,
                keyframe,
                payload,
            } => {
                if self.selected_guild == Some(guild_id) && self.voice.channel == Some(channel_id) {
                    self.voice.apply_video_frame(
                        author,
                        source,
                        timestamp_ms,
                        width,
                        height,
                        keyframe,
                        payload,
                    );
                }
            }
            DaemonEvent::FriendsChanged { friends } => {
                self.friends = friends;
                self.friends_stale = false;
            }
            DaemonEvent::Synced { .. }
            | DaemonEvent::HolePunch { .. }
            | DaemonEvent::Control { .. } => {}
            DaemonEvent::Notification {
                guild_id,
                channel_id,
                author,
                body,
                reason,
                ..
            } => {
                if self.selected_guild == Some(guild_id) {
                    // The matching `Event` already bumped the unread count, so
                    // this only supplies the status-line hint.
                    let who = self.display_name(author);
                    let what = match reason {
                        NotificationReason::Mention => "mentioned you",
                        NotificationReason::Reply => "replied to you",
                    };
                    let channel = self
                        .channels
                        .iter()
                        .find(|channel| channel.id == channel_id)
                        .map(|channel| channel.name.clone())
                        .unwrap_or_else(|| short_id(&channel_id.to_string()));
                    self.notice = Some(format!(
                        "{who} {what} in #{channel}: {}",
                        notice_excerpt(&body)
                    ));
                }
            }
            DaemonEvent::Error { guild_id, .. }
                if guild_id.is_none() || guild_id == self.selected_guild =>
            {
                // A legacy daemon has no class. Push the operational fallback
                // and never keep the wire message: it can name a peer id or a
                // socket, and only the registry sentence may be rendered.
                let code = ovvc_frontend::error_code_for(ErrorClass::Operational, None);
                self.push_error(code);
                self.error_class = Some(ErrorClass::Operational);
            }
            DaemonEvent::Diagnostic(diagnostic)
                if diagnostic.guild_id.is_none() || diagnostic.guild_id == self.selected_guild =>
            {
                self.apply_diagnostic(diagnostic);
            }
            // `DaemonEvent` is non-exhaustive; a newer daemon may send a
            // variant this build does not understand.
            _ => {}
        }
    }

    /// Fold one DM event into the DM window's own transcript.
    fn push_dm_event(&mut self, event: SignedEvent) {
        // A reply or a live event can arrive after the reader switched
        // conversations or closed the window. It belongs to the event's own
        // guild and channel, never to whatever is open now.
        if !self.dm.open
            || self.dm.selected != Some(event.body.guild_id)
            || event.body.channel_id != self.dm.channel
        {
            return;
        }
        let Ok(id) = event.id() else {
            return;
        };
        if self
            .dm
            .events
            .iter()
            .any(|existing| existing.id().ok() == Some(id))
        {
            return;
        }
        if self.dm.events.len() >= 2_000 {
            self.dm.events.remove(0);
        }
        self.dm.events.push(event);
        self.dm.messages = fold_messages(&self.dm.events);
    }

    fn apply_signed_event(&mut self, guild_id: GuildId, event: SignedEvent, local: bool) {
        if event.body.guild_id != guild_id {
            return;
        }
        let in_guild = self.selected_guild == Some(guild_id);
        // Role and moderation events are guild-level, not channel messages, so
        // they are folded before the message path and never enter a
        // transcript. The audit view reads the same fold. Only the selected
        // guild owns this state; a DM or another commune's event must not leak
        // into it.
        if in_guild {
            self.roles.apply_event(guild_id, &event);
            // A live role or override change may grant VIEW_CHANNEL to a
            // channel that was refused a moment ago.
            self.reconcile_denied_channels();
        }
        // A profile event is an ordinary signed event, so the profile panel
        // refetches when one lands for the member it is showing.
        if matches!(&event.body.kind, EventKind::MemberProfileUpdated { .. })
            && self.profile_guild == Some(guild_id)
            && self.profile_author == Some(event.body.author)
        {
            self.profile_stale = true;
        }
        // A direct-message announcement, a newly imported DM guild, or a
        // rename in a DM must refresh the separate DM list.
        if matches!(
            &event.body.kind,
            EventKind::DirectMessageOpened { .. } | EventKind::GuildCreated { .. }
        ) || (self.is_direct_guild(guild_id)
            && matches!(
                &event.body.kind,
                EventKind::MemberJoined { .. } | EventKind::MemberRenamed { .. }
            ))
        {
            self.direct_messages_stale = true;
        }
        match &event.body.kind {
            EventKind::GuildCreated { name } => {
                if !self.guilds.iter().any(|guild| guild.id == guild_id) {
                    self.guilds.push(GuildMeta {
                        id: guild_id,
                        name: name.clone(),
                        founder: event.body.author,
                        created_at: event.body.timestamp,
                    });
                }
            }
            EventKind::ChannelCreated { name } => {
                if in_guild
                    && let Some(channel_id) = event.body.channel_id
                    && !self.channels.iter().any(|channel| channel.id == channel_id)
                {
                    self.channels.push(ChannelView {
                        id: channel_id,
                        guild_id,
                        name: name.clone(),
                        created_by: event.body.author,
                        created_at: event.body.timestamp,
                        kind: ChannelKind::Text,
                        parent: None,
                    });
                    self.sort_sidebar();
                }
            }
            EventKind::ChannelCreatedV2 { name, kind, parent } => {
                if in_guild && let Some(channel_id) = event.body.channel_id {
                    self.upsert_channel(ChannelView {
                        id: channel_id,
                        guild_id,
                        name: name.clone(),
                        created_by: event.body.author,
                        created_at: event.body.timestamp,
                        kind: *kind,
                        parent: *parent,
                    });
                }
            }
            EventKind::ChannelCreatedV3 {
                name,
                kind,
                parent,
                parent_message,
            } => {
                if in_guild && let Some(channel_id) = event.body.channel_id {
                    let view = ChannelView {
                        id: channel_id,
                        guild_id,
                        name: name.clone(),
                        created_by: event.body.author,
                        created_at: event.body.timestamp,
                        kind: *kind,
                        parent: *parent,
                    };
                    self.upsert_channel(view.clone());
                    // The parent channel is resolved from the loaded parent
                    // transcript. When it is not in memory yet, the app asks
                    // `ListThreads` for the selected channel on its next pass.
                    if *kind == ChannelKind::Thread
                        && let Some(parent_message) = *parent_message
                        && let Some(parent_channel) =
                            self.parent_channel_for_message(parent_message)
                    {
                        self.insert_thread(ThreadView {
                            channel: view,
                            parent_channel,
                            parent_message,
                        });
                    }
                    self.threads_stale = true;
                }
            }
            EventKind::CategoryCreated { name } => {
                if in_guild
                    && let Some(category_id) = event.body.channel_id
                    && !self.categories.iter().any(|c| c.id == category_id)
                {
                    self.categories.push(CategoryMeta {
                        id: category_id,
                        guild_id,
                        name: name.clone(),
                        created_by: event.body.author,
                        created_at: event.body.timestamp,
                    });
                    self.sort_sidebar();
                }
            }
            EventKind::ChannelRenamed { target, name } if in_guild => {
                if let Some(channel) = self.channels.iter_mut().find(|c| c.id == *target) {
                    channel.name = name.clone();
                }
                if let Some(thread) = self
                    .threads
                    .iter_mut()
                    .find(|thread| thread.channel.id == *target)
                {
                    thread.channel.name = name.clone();
                }
                self.sort_sidebar();
            }
            EventKind::ChannelMoved { target, parent } if in_guild => {
                if let Some(channel) = self.channels.iter_mut().find(|c| c.id == *target) {
                    channel.parent = *parent;
                    self.sort_sidebar();
                }
            }
            EventKind::MemberJoined { display_name } if in_guild => {
                if !self
                    .members
                    .iter()
                    .any(|member| member.author == event.body.author)
                {
                    self.members.push(MemberInfo {
                        guild_id,
                        author: event.body.author,
                        display_name: display_name.clone(),
                        joined_at: event.body.timestamp,
                    });
                }
                self.members_stale = true;
            }
            EventKind::MemberRenamed { display_name } if in_guild => {
                if let Some(member) = self
                    .members
                    .iter_mut()
                    .find(|member| member.author == event.body.author)
                {
                    member.display_name = display_name.clone();
                }
            }
            _ => {}
        }

        let kind = &event.body.kind;
        let in_timeline = kind.is_message()
            || matches!(
                kind,
                EventKind::MessageEdited { .. } | EventKind::MessageDeleted { .. }
            )
            || kind.reaction().is_some();
        if !in_timeline {
            return;
        }
        let Some(channel_id) = event.body.channel_id else {
            return;
        };
        let thread_channel = self
            .threads
            .iter()
            .find(|thread| thread.channel.id == channel_id)
            .map(|thread| thread.channel.id);
        let is_thread_message = thread_channel.is_some() && kind.is_message();
        let same_channel = in_guild && self.selected_channel == Some(channel_id);
        if same_channel {
            self.push_event(event);
        } else if !local && kind.is_message() {
            *self.unread.entry(channel_id).or_insert(0) += 1;
            // The channel map only belongs to the selected guild, so a DM in
            // another guild keeps its own badge count here.
            if self.is_direct_guild(guild_id) {
                *self.dm_unread.entry(guild_id).or_insert(0) += 1;
            }
            // A commune that is not on screen keeps its guild-tab badge in the
            // per-guild total until the next poll replaces it.
            if self.selected_guild != Some(guild_id) {
                *self.unread_by_guild.entry(guild_id).or_insert(0) += 1;
            }
        }
        if let Some(thread) = thread_channel
            && is_thread_message
        {
            if same_channel {
                let count = self.messages.len();
                self.thread_message_counts.insert(thread, count);
            } else {
                *self.thread_message_counts.entry(thread).or_insert(0) += 1;
            }
        }
    }

    fn mark_offline(&mut self, guild_id: GuildId) {
        self.presence_sent_at_ms = 0;
        if self.online_hint == Some(guild_id) {
            self.online_hint = None;
        }
        if self.connect_requested == Some(guild_id) {
            self.connect_requested = None;
        }
        if let Some(connection) = self.connection.as_mut()
            && connection.guild_id == guild_id
        {
            connection.connected = false;
            connection.listen_addresses.clear();
            connection.external_addresses.clear();
            connection.peers.clear();
        }
    }

    fn update_connection(
        &mut self,
        guild_id: GuildId,
        update: impl FnOnce(&mut ConnectionStateDto),
    ) {
        if self.selected_guild != Some(guild_id) {
            return;
        }
        if self.connection.is_none() {
            self.connection = Some(ConnectionStateDto {
                guild_id,
                connected: false,
                peer_id: None,
                listen_addresses: Vec::new(),
                external_addresses: Vec::new(),
                peers: Vec::new(),
                nat: None,
            });
        }
        if let Some(connection) = self.connection.as_mut()
            && connection.guild_id == guild_id
        {
            update(connection);
        }
    }

    // --- channel state ----------------------------------------------------

    pub fn select_channel(&mut self, channel: Option<ChannelId>) {
        if channel == self.selected_channel {
            return;
        }
        let marker = channel
            .map(|id| self.unread.get(&id).copied().unwrap_or(0))
            .filter(|count| *count > 0);
        let is_thread = channel.is_some_and(|id| self.thread_for(id).is_some());
        self.selected_channel = channel;
        self.open_thread = if is_thread { channel } else { None };
        if !is_thread {
            self.open_thread_context = None;
        }
        self.events.clear();
        self.messages.clear();
        self.loaded_channel = None;
        self.history_more = false;
        self.history_loading = false;
        self.history_oldest = None;
        self.history_filtered = false;
        self.history_error = None;
        self.history_reload = false;
        self.anchor_to = None;
        self.jump_to = None;
        self.unread_marker = marker;
        self.reply_to = None;
        self.editing = None;
        self.search_query.clear();
        self.search_hits.clear();
        self.search_more = false;
        self.staged_attachments.clear();
        self.pending_attachments.clear();
        if let Some(channel) = channel {
            self.unread.insert(channel, 0);
        }
    }

    /// Drop the find text and its results, returning the transcript to view.
    ///
    /// `select_channel` does this only when the channel changes, so a hit in
    /// the channel already open would otherwise leave the results list up and
    /// the jump unread.
    pub fn clear_search(&mut self) {
        self.search_query.clear();
        self.searched_query = None;
        self.search_hits.clear();
        self.search_more = false;
        self.searching = false;
    }

    /// Point the transcript at a search hit, closing the results list first.
    ///
    /// The caller loads the channel; this only sets the target the draw pass
    /// scrolls to and clears it after it has landed.
    pub fn open_search_hit(&mut self, channel_id: ChannelId, event_id: EventId) {
        self.select_channel(Some(channel_id));
        self.clear_search();
        self.jump_to = Some(event_id);
    }

    pub fn select_guild(&mut self, guild_id: GuildId) {
        if self.selected_guild == Some(guild_id) {
            return;
        }
        self.close_profile();
        self.selected_guild = Some(guild_id);
        self.channels.clear();
        self.threads.clear();
        self.thread_message_counts.clear();
        self.open_thread = None;
        self.open_thread_context = None;
        self.threads_stale = false;
        self.members.clear();
        self.members_stale = false;
        self.roles = RoleState::default();
        self.roles.loading = true;
        self.control = None;
        self.session_id = None;
        self.connection = None;
        self.policy = None;
        self.connect_requested = None;
        self.presence_sent_at_ms = 0;
        self.presence.clear();
        self.typing.clear();
        // The call belongs to the guild that just left the screen. The daemon
        // keeps it running until a leave frame arrives, which the caller sends
        // before switching; this window stops claiming it immediately.
        self.voice.clear_all();
        self.select_channel(None);
    }

    /// The cursor a page hands back for the next request.
    ///
    /// A wire `Events` page carries `next` even when it filtered every event,
    /// because the responder advances past content the requester may not see.
    /// The IPC `EventPage` has no such field, so `next` is taken when a caller
    /// can supply one and the page's own boundary event is the fallback: the
    /// first event of a backwards page, the last of a forward one.
    fn next_page_cursor(
        events: &[SignedEvent],
        backward: bool,
        next: Option<SyncCursor>,
    ) -> Option<SyncCursor> {
        next.or_else(|| {
            let boundary = if backward {
                events.first()
            } else {
                events.last()
            };
            boundary.and_then(|event| SyncCursor::after(event).ok())
        })
    }

    /// Fold a history reply without confusing a filtered page for an empty
    /// channel.
    ///
    /// An empty page with `more` means the page boundary fell on content this
    /// account may not see. It is neither loaded nor empty: the window keeps
    /// the page's resume cursor (when it named one) and shows a filtered-page
    /// state. `next` is explicit because the IPC reply does not carry
    /// `Events::next`; the ordinary call passes `None`.
    fn apply_history_page(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        page: EventPage,
        next: Option<SyncCursor>,
    ) {
        if self.selected_guild != Some(guild_id) || self.selected_channel != Some(channel_id) {
            return;
        }
        // A successful page is the proof the refusal was lifted.
        self.denied_channels.remove(&channel_id);
        self.history_error = None;
        self.history_reload = false;
        let prepend = cursor.is_some();
        let next = Self::next_page_cursor(&page.events, prepend, next);
        self.history_loading = false;
        if page.events.is_empty() && page.more {
            // Do not fold an empty window and do not mark the channel loaded.
            self.history_filtered = true;
            // A backwards page resumes from its `next`; a fresh forward page
            // has no usable backwards position here.
            self.history_oldest = if prepend { next } else { None };
            self.history_more = next.is_some();
            return;
        }
        let anchor = if prepend {
            self.messages.first().map(|message| message.event_id)
        } else {
            None
        };
        self.load_page(page.events, prepend, page.more);
        self.loaded_channel = Some(channel_id);
        self.history_filtered = false;
        if prepend {
            if let Some(next) = next {
                self.history_oldest = Some(next);
            }
            if anchor.is_some() {
                self.anchor_to = anchor;
            }
        }
        if self.thread_for(channel_id).is_some() {
            let count = self.messages.len();
            self.thread_message_counts.insert(channel_id, count);
        }
    }

    /// Record a visibility refusal and clear the window if it is on screen.
    fn deny_channel(&mut self, guild_id: GuildId, channel_id: ChannelId, message: &str) {
        self.denied_channels.insert(channel_id, message.to_string());
        self.unread.remove(&channel_id);
        self.thread_message_counts.remove(&channel_id);
        if self.selected_guild == Some(guild_id) && self.selected_channel == Some(channel_id) {
            self.events.clear();
            self.messages.clear();
            self.loaded_channel = None;
            self.history_more = false;
            self.history_loading = false;
            self.history_oldest = None;
            self.history_filtered = false;
            self.history_error = None;
            self.anchor_to = None;
            self.jump_to = None;
            self.unread_marker = None;
        }
    }

    /// Turn a failed history reply into either a denial or a load-failed state.
    fn handle_history_error(&mut self, guild_id: GuildId, channel_id: ChannelId, error: &IpcError) {
        if is_visibility_refusal(&error.message) {
            self.deny_channel(guild_id, channel_id, &error.message);
            return;
        }
        if self.selected_guild == Some(guild_id) && self.selected_channel == Some(channel_id) {
            self.history_loading = false;
            self.loaded_channel = None;
            self.history_filtered = false;
            self.history_error = Some(error.message.clone());
        }
    }

    /// Mark a refused channel as being asked for again.
    ///
    /// The previous refusal stays on screen until a reply arrives: clearing it
    /// here would show the channel as empty while the request is in flight.
    pub fn retry_channel_access(&mut self, channel_id: ChannelId) {
        if self.selected_channel == Some(channel_id) {
            self.history_loading = true;
        }
    }

    /// Drop refusals that the freshly folded role state now allows.
    fn reconcile_denied_channels(&mut self) {
        if !self.roles.loaded || self.identity.is_none() {
            return;
        }
        let Some(guild_id) = self.selected_guild else {
            return;
        };
        let denied: Vec<ChannelId> = self.denied_channels.keys().copied().collect();
        for channel_id in denied {
            if self.channel_role_bits(guild_id, channel_id) & Permission::VIEW_CHANNEL != 0 {
                self.denied_channels.remove(&channel_id);
                if self.selected_channel == Some(channel_id) {
                    self.loaded_channel = None;
                    self.history_filtered = false;
                    self.history_error = None;
                    self.history_reload = true;
                }
            }
        }
    }

    /// Install a page of history. An older page is prepended and de-duplicated
    /// against the window already in memory; a fresh load replaces it.
    fn load_page(&mut self, events: Vec<SignedEvent>, prepend: bool, more: bool) {
        if prepend {
            let mut older = events;
            older.retain(|event| {
                let Ok(id) = event.id() else {
                    return false;
                };
                !self
                    .events
                    .iter()
                    .any(|existing| existing.id().ok() == Some(id))
            });
            older.append(&mut self.events);
            self.events = older;
        } else {
            self.events = events;
        }
        self.history_more = more;
        self.update_oldest();
        self.refold();
    }

    fn update_oldest(&mut self) {
        self.history_oldest = self
            .events
            .first()
            .and_then(|event| SyncCursor::after(event).ok());
    }

    fn reset_history_window(&mut self) {
        self.history_more = false;
        self.history_loading = false;
        self.history_oldest = None;
        self.history_filtered = false;
        self.history_error = None;
        self.history_reload = false;
        self.anchor_to = None;
        self.unread_marker = None;
    }

    fn push_event(&mut self, event: SignedEvent) {
        let Ok(id) = event.id() else {
            return;
        };
        if self
            .events
            .iter()
            .any(|existing| existing.id().ok() == Some(id))
        {
            return;
        }
        // Bound the in-memory window; the full history stays on disk and is
        // reloaded with `HistoryBefore` when the reader asks for it.
        if self.events.len() >= 2_000 {
            self.events.remove(0);
        }
        self.events.push(event);
        self.update_oldest();
        self.refold();
    }

    fn refold(&mut self) {
        self.messages = fold_messages(&self.events);
    }

    /// The members mentioned by a composer body, resolved against the roster.
    pub fn mentions_in(&self, body: &str) -> Vec<AuthorId> {
        parse_mentions(body, &self.members)
    }
}

/// Decode an avatar image with a hard bound on the bytes and the pixels.
#[cfg(feature = "ui")]
fn decode_image(
    bytes: &[u8],
    max_bytes: usize,
    max_pixels: u32,
) -> Option<(usize, usize, Vec<u8>)> {
    if bytes.len() > max_bytes {
        return None;
    }
    let image = image::load_from_memory(bytes).ok()?;
    if image.width() > max_pixels || image.height() > max_pixels {
        return None;
    }
    let rgba = image.to_rgba8();
    Some((
        rgba.width() as usize,
        rgba.height() as usize,
        rgba.into_raw(),
    ))
}

#[cfg(feature = "ui")]
fn decode_avatar(bytes: &[u8]) -> Option<(usize, usize, Vec<u8>)> {
    decode_image(bytes, 2 * 1024 * 1024, 2048)
}

/// Turn raw channel events into renderable messages.
pub fn fold_messages(events: &[SignedEvent]) -> Vec<MessageView> {
    let Ok(entries) = timeline(events) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for entry in entries {
        match entry {
            TimelineEntry::Message {
                event,
                body,
                edited,
                reply_to,
                mentions,
                reactions,
            } => {
                let Ok(event_id) = event.id() else {
                    continue;
                };
                messages.push(MessageView {
                    event_id,
                    author: event.body.author,
                    timestamp: event.body.timestamp,
                    body,
                    edited,
                    deleted: false,
                    reply_to: reply_to.map(|reference| ReplyPreview {
                        author: reference.event.body.author,
                        body: reference.body.clone(),
                    }),
                    mentions: mentions.to_vec(),
                    attachments: event.body.kind.attachments().to_vec(),
                    reactions: reactions
                        .into_iter()
                        .map(|reaction| ReactionView {
                            emoji: reaction.emoji,
                            authors: reaction.authors,
                        })
                        .collect(),
                });
            }
            TimelineEntry::Deleted { event } => {
                let Ok(event_id) = event.id() else {
                    continue;
                };
                messages.push(MessageView {
                    event_id,
                    author: event.body.author,
                    timestamp: event.body.timestamp,
                    body: String::new(),
                    edited: false,
                    deleted: true,
                    reply_to: None,
                    mentions: Vec::new(),
                    attachments: Vec::new(),
                    reactions: Vec::new(),
                });
            }
            TimelineEntry::Other(_) => {}
        }
    }
    messages
}

/// Quiet-hours labels and parsing, shared with the other frontends.
pub use ovvc_frontend::{format_minute, parse_minute};

/// Split a text field into multiaddrs. Whitespace separates several addresses
/// so the network tab needs one line per list rather than a row of fields.
///
/// Callers must run [`address_problem`] first: silently dropping a token such
/// as `192.0.2.5:41000` would turn a listen request into an empty list, and
/// the daemon reads an empty list as "bind an ephemeral wildcard port".
pub fn parse_addresses(text: &str) -> Vec<String> {
    text.split_whitespace()
        .filter(|address| address.starts_with('/'))
        .map(ToString::to_string)
        .collect()
}

/// The first token that is not a multiaddress, phrased for the error strip.
pub fn address_problem(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|token| !token.starts_with('/'))
        .map(|token| {
            format!(
                "{token} is not a multiaddress, write it like /ip4/0.0.0.0/tcp/41000 or leave the field empty"
            )
        })
}

pub fn short_id(id: &str) -> String {
    let visible: String = id.chars().take(8).collect();
    visible
}

/// Bound a notification body so it fits on the status line.
fn notice_excerpt(body: &str) -> String {
    const MAX_CHARS: usize = 80;
    let mut chars = body.chars();
    let excerpt: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        format!("{excerpt}...")
    } else {
        excerpt
    }
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// Whether an address is a wildcard or loopback listener: fine to bind, but
/// meaningless to a peer on another machine, so it is left out of an invite.
fn is_private_listener(address: &str) -> bool {
    address.contains("/ip4/0.0.0.0/")
        || address.contains("/ip6/::/")
        || address.contains("/ip4/127.")
        || address.contains("/ip6/::1/")
}

/// Attach the local peer id to a plain address so a joiner knows who to dial.
/// An address that already names a peer is left alone.
fn with_peer(address: &str, peer: &str) -> String {
    if address.contains("/p2p/") || peer.is_empty() {
        address.to_string()
    } else {
        format!("{address}/p2p/{peer}")
    }
}

/// Authors the state has seen anywhere, for tests and small summaries.
pub fn known_authors(messages: &[MessageView]) -> HashSet<AuthorId> {
    messages.iter().map(|message| message.author).collect()
}

/// Open a saved file with the desktop's own handler, without a shell.
///
/// `spawn` returns as soon as the handler is started, so a viewer that takes a
/// second to appear cannot stall the frame. The path is passed as one argument,
/// never interpolated into a command line.
pub fn open_path(path: &std::path::Path) -> std::io::Result<()> {
    std::process::Command::new("xdg-open")
        .arg(path)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// Whether a daemon error describes a failure of the call's media path.
///
/// The manager's runtime failures do not all say "WebRTC": a peer that dies
/// mid-call reports `peer <id> connection failed`, rejected candidates and
/// invalid RTP use their own prefixes, and a media-key or decryption failure
/// explains why a connected call carries no audio. Those belong in the VOICE
/// panel too.
fn is_voice_media_error(message: &str) -> bool {
    message.contains("WebRTC")
        || message.contains("media key")
        || message.contains("decrypt")
        || message.starts_with("peer ")
        || message.starts_with("candidate from ")
        || message.starts_with("Camera stopped:")
        || message.starts_with("Screen stopped:")
        || (message.starts_with("dropped ") && message.contains("RTP packets"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_control::{PresenceStatus, ProfileSet, VoiceProfile};
    use ovvc_core::EventBody;
    use ovvc_core::EventKind;
    use ovvc_core::Identity;
    use ovvc_ipc::VOICE_SPECTRUM_BANDS;

    fn identity() -> Identity {
        Identity::from_seed([7u8; 32])
    }

    fn message_event(guild: GuildId, channel: ChannelId, body: &str, seq: u64) -> SignedEvent {
        let id = identity();
        identity()
            .sign_body(EventBody {
                version: 2,
                guild_id: guild,
                channel_id: Some(channel),
                author: id.author_id(),
                seq,
                lamport: seq,
                timestamp: 1_700_000_000 + seq,
                prev: None,
                kind: EventKind::Message {
                    body: body.to_string(),
                },
            })
            .unwrap()
    }

    fn guild() -> GuildMeta {
        GuildMeta {
            id: GuildId([1; 32]),
            name: "guild".to_string(),
            founder: Identity::from_seed([7u8; 32]).author_id(),
            created_at: 1,
        }
    }

    fn channel() -> ChannelView {
        ChannelView {
            id: ChannelId([2; 16]),
            guild_id: GuildId([1; 32]),
            name: "general".to_string(),
            created_by: Identity::from_seed([7u8; 32]).author_id(),
            created_at: 1,
            kind: ChannelKind::Text,
            parent: None,
        }
    }

    #[test]
    fn changing_guild_outside_select_guild_drops_the_policy_cache() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        fn standard_view() -> PolicyView {
            let standard = ovvc_core::GuildPolicy::standard();
            PolicyView {
                guild: standard.clone(),
                client_floor: ovvc_core::ClientPolicyFloor::default(),
                effective: standard,
                raised_by_client: Vec::new(),
            }
        }

        state.policy = Some(standard_view());
        let mut created = guild();
        created.id = GuildId([2; 32]);
        state.apply_reply(
            RequestTag::CreateGuild,
            Ok(Reply::GuildCreated(created.clone())),
        );
        assert_eq!(state.selected_guild, Some(created.id));
        assert!(
            state.policy.is_none(),
            "creating a guild must drop the previous guild's policy"
        );

        state.policy = Some(standard_view());
        let mut joined = guild();
        joined.id = GuildId([3; 32]);
        state.apply_reply(
            RequestTag::JoinGuild,
            Ok(Reply::Guild(Some(joined.clone()))),
        );
        assert_eq!(state.selected_guild, Some(joined.id));
        assert!(
            state.policy.is_none(),
            "joining a guild must drop the previous guild's policy"
        );

        state.policy = Some(standard_view());
        state.apply_reply(RequestTag::Guilds, Ok(Reply::Guilds(Vec::new())));
        assert_eq!(state.selected_guild, None);
        assert!(
            state.policy.is_none(),
            "the guild-list fallback must drop the policy too"
        );
    }

    #[test]
    fn guilds_reply_selects_the_first_guild_and_default_channel() {
        let mut state = AppState::new();
        state.apply_reply(RequestTag::Guilds, Ok(Reply::Guilds(vec![guild()])));
        assert_eq!(state.selected_guild, Some(GuildId([1; 32])));
        state.apply_reply(
            RequestTag::ChannelTree(GuildId([1; 32])),
            Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
                categories: Vec::new(),
                channels: vec![channel()],
            })),
        );
        assert_eq!(state.selected_channel, Some(ChannelId([2; 16])));
    }

    #[test]
    fn history_folds_into_messages_and_keeps_order() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let events = vec![
            message_event(GuildId([1; 32]), ChannelId([2; 16]), "one", 1),
            message_event(GuildId([1; 32]), ChannelId([2; 16]), "two", 2),
        ];
        state.apply_reply(
            RequestTag::HistoryBefore {
                guild_id: GuildId([1; 32]),
                channel_id: ChannelId([2; 16]),
                cursor: None,
            },
            Ok(Reply::HistoryPage(ovvc_core::EventPage {
                events,
                more: false,
            })),
        );
        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[0].body, "one");
        assert_eq!(state.messages[1].body, "two");
    }

    #[test]
    fn an_older_page_is_prepended_after_the_anchor() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        let channel_id = ChannelId([2; 16]);
        state.selected_guild = Some(guild_id);
        state.selected_channel = Some(channel_id);

        let older = message_event(guild_id, channel_id, "older", 1);
        let middle = message_event(guild_id, channel_id, "middle", 2);
        let newest = message_event(guild_id, channel_id, "newest", 3);
        state.apply_reply(
            RequestTag::HistoryBefore {
                guild_id,
                channel_id,
                cursor: None,
            },
            Ok(Reply::HistoryPage(ovvc_core::EventPage {
                events: vec![middle.clone(), newest.clone()],
                more: true,
            })),
        );
        assert_eq!(state.messages.len(), 2);
        assert!(state.history_more);
        let anchor = state.messages[0].event_id;
        let cursor = state.history_oldest.expect("the oldest event is a cursor");
        assert_eq!(cursor, SyncCursor::at(&middle).unwrap());

        state.history_loading = true;
        state.apply_reply(
            RequestTag::HistoryBefore {
                guild_id,
                channel_id,
                cursor: Some(cursor),
            },
            Ok(Reply::HistoryPage(ovvc_core::EventPage {
                // The duplicate must not appear twice in the transcript.
                events: vec![older.clone(), middle.clone()],
                more: false,
            })),
        );
        let bodies: Vec<&str> = state
            .messages
            .iter()
            .map(|message| message.body.as_str())
            .collect();
        assert_eq!(bodies, ["older", "middle", "newest"]);
        assert_eq!(state.anchor_to, Some(anchor));
        assert!(!state.history_more);
        assert!(!state.history_loading);
        assert_eq!(state.history_oldest, Some(SyncCursor::at(&older).unwrap()));
    }

    #[test]
    fn an_empty_filtered_history_page_advances_and_is_not_loaded() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        let channel_id = ChannelId([2; 16]);
        state.selected_guild = Some(guild_id);
        state.selected_channel = Some(channel_id);
        let requested = SyncCursor {
            lamport: 7,
            event_id: Some(EventId([3; 32])),
        };
        let next = SyncCursor {
            lamport: 4,
            event_id: Some(EventId([4; 32])),
        };
        state.apply_history_page(
            guild_id,
            channel_id,
            Some(requested),
            EventPage {
                events: Vec::new(),
                more: true,
            },
            Some(next),
        );
        assert_eq!(
            state.history_oldest,
            Some(next),
            "the named next position becomes the resume cursor"
        );
        assert!(state.history_more, "the page can continue from next");
        assert!(state.history_filtered);
        assert!(
            state.messages.is_empty(),
            "nothing was folded from the filtered page"
        );
        assert_eq!(
            state.loaded_channel, None,
            "a filtered page must not mark the channel loaded"
        );
    }

    #[test]
    fn a_blob_refusal_reads_as_denied_and_not_found_reads_as_missing() {
        let refused = AttachmentSaveError::Fetch(IpcError::invalid(
            "attachment is not visible in any channel this author can view",
        ));
        let message = attachment_save_message("notes.pdf", &refused);
        assert!(message.contains("not available to you"), "{message}");
        assert!(!message.contains("missing"), "{message}");

        let missing =
            AttachmentSaveError::Fetch(IpcError::not_found("attachment is not in the store"));
        let message = attachment_save_message("notes.pdf", &missing);
        assert!(message.contains("missing"), "{message}");
        assert!(!message.contains("not available to you"), "{message}");

        let absent = AttachmentSaveError::Missing;
        let message = attachment_save_message("notes.pdf", &absent);
        assert!(message.contains("missing"), "{message}");

        // The store wraps its refusals in `invalid input: ...`, so the class
        // test must survive that prefix as well.
        let wrapped = AttachmentSaveError::Fetch(IpcError::invalid(
            "invalid input: permission denied: view channel (commune 1, channel 2)",
        ));
        let message = attachment_save_message("notes.pdf", &wrapped);
        assert!(message.contains("not available to you"), "{message}");
    }

    #[test]
    fn a_denied_history_reply_clears_the_transcript_and_keeps_the_channel_id() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        let channel_id = ChannelId([2; 16]);
        state.selected_guild = Some(guild_id);
        state.selected_channel = Some(channel_id);
        state.history_loading = true;
        state.apply_reply(
            RequestTag::HistoryBefore {
                guild_id,
                channel_id,
                cursor: None,
            },
            Err(IpcError::invalid(
                "invalid input: permission denied: view channel (commune 1, channel 2)",
            )),
        );
        assert_eq!(
            state.selected_channel_denied(),
            Some("invalid input: permission denied: view channel (commune 1, channel 2)")
        );
        assert!(!state.history_loading);
        assert!(state.messages.is_empty());
        assert_eq!(state.loaded_channel, None);
        assert!(!state.can_view_channel(channel_id));
        assert_eq!(state.unread_for(channel_id), 0);
    }

    #[test]
    fn opening_a_channel_remembers_the_unread_marker() {
        let mut state = AppState::new();
        let channel_id = ChannelId([2; 16]);
        state.unread.insert(channel_id, 3);
        state.select_channel(Some(channel_id));
        assert_eq!(state.unread_marker, Some(3));
        assert_eq!(state.unread_for(channel_id), 0);
        state.select_channel(None);
        assert_eq!(state.unread_marker, None);
    }

    #[test]
    fn stale_channel_replies_are_ignored() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([3; 16]));
        state.apply_reply(
            RequestTag::HistoryBefore {
                guild_id: GuildId([1; 32]),
                channel_id: ChannelId([2; 16]),
                cursor: None,
            },
            Ok(Reply::HistoryPage(ovvc_core::EventPage {
                events: vec![message_event(
                    GuildId([1; 32]),
                    ChannelId([2; 16]),
                    "old",
                    1,
                )],
                more: false,
            })),
        );
        assert!(state.messages.is_empty());
    }

    #[test]
    fn remote_messages_in_other_channels_bump_unread_only() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let event = message_event(GuildId([1; 32]), ChannelId([3; 16]), "elsewhere", 1);
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: event.clone(),
            local: false,
        });
        assert_eq!(state.unread_for(ChannelId([3; 16])), 1);
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event,
            local: true,
        });
        assert_eq!(state.unread_for(ChannelId([3; 16])), 1);
    }

    #[test]
    fn local_messages_in_the_open_channel_are_appended_once() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let event = message_event(GuildId([1; 32]), ChannelId([2; 16]), "hi", 1);
        for _ in 0..3 {
            state.apply_event(DaemonEvent::Event {
                guild_id: GuildId([1; 32]),
                event: event.clone(),
                local: true,
            });
        }
        assert_eq!(state.messages.len(), 1);
    }

    fn kind_event(kind: EventKind, seq: u64) -> SignedEvent {
        let id = identity();
        identity()
            .sign_body(EventBody {
                version: 2,
                guild_id: GuildId([1; 32]),
                channel_id: Some(ChannelId([2; 16])),
                author: id.author_id(),
                seq,
                lamport: seq,
                timestamp: 1_700_000_000 + seq,
                prev: None,
                kind,
            })
            .unwrap()
    }

    #[test]
    fn live_reactions_edits_and_deletions_fold_into_the_open_channel() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let message = kind_event(
            EventKind::Message {
                body: "original".to_string(),
            },
            1,
        );
        let target = message.id().unwrap();
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: message,
            local: true,
        });

        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: kind_event(
                EventKind::ReactionAdded {
                    target,
                    emoji: "x".to_string(),
                },
                2,
            ),
            local: true,
        });
        assert_eq!(state.messages[0].reactions.len(), 1);

        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: kind_event(
                EventKind::MessageEdited {
                    target,
                    body: "edited".to_string(),
                },
                3,
            ),
            local: true,
        });
        assert!(state.messages[0].edited);
        assert_eq!(state.messages[0].body, "edited");

        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: kind_event(EventKind::MessageDeleted { target }, 4),
            local: true,
        });
        assert!(state.messages[0].deleted);
    }

    #[test]
    fn reactions_to_unknown_targets_are_ignored() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: kind_event(
                EventKind::ReactionAdded {
                    target: EventId([0; 32]),
                    emoji: "x".to_string(),
                },
                1,
            ),
            local: false,
        });
        assert!(state.messages.is_empty());
        assert_eq!(state.unread_for(ChannelId([2; 16])), 0);
    }

    #[test]
    fn presence_typing_and_control_update_the_selected_guild_only() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let author = Identity::from_seed([9u8; 32]).author_id();
        state.apply_event(DaemonEvent::Presence {
            guild_id: GuildId([1; 32]),
            author,
            status: PresenceStatus::Away,
        });
        state.apply_event(DaemonEvent::Typing {
            guild_id: GuildId([1; 32]),
            channel_id: ChannelId([2; 16]),
            author,
            until_ms: 10_000,
        });
        assert_eq!(state.presence_for(author), PresenceStatus::Away);
        assert_eq!(state.typing_in(ChannelId([2; 16]), 5_000), vec![author]);
        assert!(state.typing_in(ChannelId([2; 16]), 11_000).is_empty());

        state.apply_event(DaemonEvent::Presence {
            guild_id: GuildId([9; 32]),
            author,
            status: PresenceStatus::Online,
        });
        assert_eq!(state.presence_for(author), PresenceStatus::Away);
    }

    #[test]
    fn the_member_panel_falls_back_to_the_control_roster() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        let author = Identity::from_seed([9u8; 32]).author_id();
        let base = ovvc_control::ControlSession::new(
            guild_id,
            SessionId::for_guild(guild_id),
            ovvc_control::ElectionConfig::default(),
            [author],
        )
        .snapshot(0);
        state.control = Some(ovvc_control::ControlSnapshot {
            roster: vec![ovvc_control::RosterMember {
                author,
                display_name: "ada".to_string(),
                capabilities: ovvc_control::Capabilities::default(),
                joined_at_ms: 0,
                last_seen_ms: 1,
                presence: PresenceStatus::Away,
            }],
            voice: Vec::new(),
            ..base
        });

        // No live frame has arrived for this author, so the snapshot answers.
        assert_eq!(state.presence_for(author), PresenceStatus::Away);

        // A live frame is newer than the snapshot and wins over it.
        state.selected_guild = Some(guild_id);
        state.apply_event(DaemonEvent::Presence {
            guild_id,
            author,
            status: PresenceStatus::DoNotDisturb,
        });
        assert_eq!(state.presence_for(author), PresenceStatus::DoNotDisturb);

        // A guild switch empties the live map, so the panel falls back to the
        // roster instead of claiming every member is offline.
        state.presence.clear();
        assert_eq!(state.presence_for(author), PresenceStatus::Away);
    }

    #[test]
    fn presence_is_re_announced_while_the_window_is_idle() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        state.selected_guild = Some(guild_id);
        state.connection = Some(ConnectionStateDto {
            guild_id,
            connected: true,
            peer_id: None,
            listen_addresses: Vec::new(),
            external_addresses: Vec::new(),
            peers: Vec::new(),
            nat: None,
        });
        state.control = Some(
            ovvc_control::ControlSession::new(
                guild_id,
                SessionId::for_guild(guild_id),
                ovvc_control::ElectionConfig::default(),
                [],
            )
            .snapshot(0),
        );
        state.own_presence = PresenceStatus::Away;

        let sent = |state: &mut AppState, now_ms: u64| {
            matches!(
                state.presence_keepalive(now_ms, guild_id),
                Some(Op::SetPresence {
                    status: PresenceStatus::Away,
                    ..
                })
            )
        };
        assert!(sent(&mut state, 10_000), "the first keepalive is due");
        assert!(
            state.presence_keepalive(11_500, guild_id).is_none(),
            "a keepalive went out before the lease needed one"
        );
        assert!(sent(&mut state, 12_000), "the next keepalive is due");

        // A guild that is not networked has no lease to keep, and neither has
        // a window that has not joined the control session.
        state.connection.as_mut().unwrap().connected = false;
        assert!(state.presence_keepalive(20_000, guild_id).is_none());
        state.connection.as_mut().unwrap().connected = true;
        state.control = None;
        assert!(state.presence_keepalive(20_000, guild_id).is_none());
    }

    #[test]
    fn a_guild_switch_restarts_the_presence_clock() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        state.selected_guild = Some(guild_id);
        state.connection = Some(ConnectionStateDto {
            guild_id,
            connected: true,
            peer_id: None,
            listen_addresses: Vec::new(),
            external_addresses: Vec::new(),
            peers: Vec::new(),
            nat: None,
        });
        state.control = Some(
            ovvc_control::ControlSession::new(
                guild_id,
                SessionId::for_guild(guild_id),
                ovvc_control::ElectionConfig::default(),
                [],
            )
            .snapshot(0),
        );
        assert!(state.presence_keepalive(10_000, guild_id).is_some());
        state.select_guild(GuildId([2; 32]));
        assert_eq!(state.presence_sent_at_ms, 0);
    }

    #[test]
    fn a_channel_created_event_appears_in_the_sidebar() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        state.selected_guild = Some(guild_id);
        let event = identity()
            .sign_body(EventBody {
                version: 2,
                guild_id,
                channel_id: Some(ChannelId([4; 16])),
                author: identity().author_id(),
                seq: 1,
                lamport: 1,
                timestamp: 10,
                prev: None,
                kind: EventKind::ChannelCreated {
                    name: "random".to_string(),
                },
            })
            .unwrap();
        state.apply_event(DaemonEvent::Event {
            guild_id,
            event,
            local: false,
        });
        assert_eq!(state.channels.len(), 1);
        assert_eq!(state.channels[0].name, "random");
    }

    #[test]
    fn switching_channels_clears_the_loaded_window() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: message_event(GuildId([1; 32]), ChannelId([2; 16]), "hi", 1),
            local: true,
        });
        assert_eq!(state.messages.len(), 1);
        state.select_channel(Some(ChannelId([3; 16])));
        assert!(state.messages.is_empty());
        assert_eq!(state.selected_channel, Some(ChannelId([3; 16])));
    }

    #[test]
    fn the_channel_tree_puts_roots_first_and_categories_in_age_order() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        state.selected_guild = Some(guild_id);
        let later = ovvc_core::CategoryMeta {
            id: ChannelId([8; 16]),
            guild_id,
            name: "later".to_string(),
            created_by: Identity::from_seed([7u8; 32]).author_id(),
            created_at: 20,
        };
        let earlier = ovvc_core::CategoryMeta {
            id: ChannelId([9; 16]),
            guild_id,
            name: "projects".to_string(),
            created_by: Identity::from_seed([7u8; 32]).author_id(),
            created_at: 10,
        };
        let view = |id: u8, name: &str, parent: Option<ChannelId>| ChannelView {
            id: ChannelId([id; 16]),
            guild_id,
            name: name.to_string(),
            created_by: Identity::from_seed([7u8; 32]).author_id(),
            created_at: 1,
            kind: ChannelKind::Text,
            parent,
        };
        state.apply_reply(
            RequestTag::ChannelTree(guild_id),
            Ok(Reply::ChannelTree(ovvc_ipc::ChannelTreeDto {
                categories: vec![later.clone(), earlier.clone()],
                channels: vec![
                    view(3, "zulu", Some(earlier.id)),
                    view(2, "general", None),
                    view(4, "alpha", Some(earlier.id)),
                    view(5, "chat", Some(later.id)),
                ],
            })),
        );
        assert_eq!(state.categories[0].name, "projects");
        assert_eq!(state.categories[1].name, "later");
        let names: Vec<&str> = state.channels.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["general", "alpha", "zulu", "chat"]);
        assert_eq!(state.selected_channel, Some(ChannelId([2; 16])));
    }

    #[test]
    fn live_organisation_events_update_the_sidebar() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        state.selected_guild = Some(guild_id);
        let author = identity().author_id();
        let sign = |seq: u64, kind: EventKind| {
            identity()
                .sign_body(EventBody {
                    version: 2,
                    guild_id,
                    channel_id: Some(ChannelId([4; 16])),
                    author,
                    seq,
                    lamport: seq,
                    timestamp: 10 + seq,
                    prev: None,
                    kind,
                })
                .unwrap()
        };
        for event in [
            sign(
                1,
                EventKind::ChannelCreatedV2 {
                    name: "general".to_string(),
                    kind: ChannelKind::Text,
                    parent: None,
                },
            ),
            sign(
                2,
                EventKind::CategoryCreated {
                    name: "projects".to_string(),
                },
            ),
            sign(
                3,
                EventKind::ChannelCreatedV2 {
                    name: "standup".to_string(),
                    kind: ChannelKind::Voice,
                    parent: Some(ChannelId([4; 16])),
                },
            ),
            sign(
                4,
                EventKind::ChannelRenamed {
                    target: ChannelId([4; 16]),
                    name: "daily-standup".to_string(),
                },
            ),
            sign(
                5,
                EventKind::ChannelMoved {
                    target: ChannelId([4; 16]),
                    parent: None,
                },
            ),
        ] {
            state.apply_event(DaemonEvent::Event {
                guild_id,
                event,
                local: true,
            });
        }
        assert_eq!(state.categories.len(), 1);
        assert_eq!(state.channels.len(), 1);
        assert_eq!(state.channels[0].name, "daily-standup");
        assert_eq!(state.channels[0].kind, ChannelKind::Voice);
        assert_eq!(state.channels[0].parent, None);
    }

    #[test]
    fn notification_settings_replies_and_quiet_fields_round_trip() {
        let mut state = AppState::new();
        let settings = NotificationSettings {
            desktop: false,
            dnd: true,
            quiet_hours: Some(QuietHours {
                start_minute: 22 * 60,
                end_minute: 7 * 60,
            }),
            muted_guilds: vec![GuildId([1; 32])],
            muted_channels: vec![ChannelId([2; 16])],
        };
        state.apply_reply(
            RequestTag::NotificationSettings,
            Ok(Reply::NotificationSettings(settings.clone())),
        );
        assert_eq!(state.notification_settings, settings);
        assert_eq!(state.quiet_start, "22:00");
        assert_eq!(state.quiet_end, "07:00");
        assert!(state.is_muted_channel(ChannelId([2; 16])));
        assert!(
            state
                .notification_settings
                .muted_guilds
                .contains(&GuildId([1; 32]))
        );

        state.quiet_start = "06:30".to_string();
        state.quiet_end.clear();
        assert!(
            !state.commit_quiet_hours(),
            "a half-typed window must not be committed"
        );
        assert_eq!(
            state.notification_settings.quiet_hours,
            Some(QuietHours {
                start_minute: 22 * 60,
                end_minute: 7 * 60,
            }),
            "typing over one field must leave the daemon's quiet hours alone"
        );
        // Clearing both fields is the explicit way to switch quiet hours off.
        state.quiet_start.clear();
        assert!(state.commit_quiet_hours());
        assert_eq!(state.notification_settings.quiet_hours, None);
    }

    #[test]
    fn a_search_hit_in_the_open_channel_closes_the_results_and_keeps_the_jump() {
        let mut state = AppState::new();
        let guild = GuildId([9; 32]);
        let channel = ChannelId([7; 16]);
        let event = EventId([8; 32]);
        state.selected_guild = Some(guild);
        state.select_channel(Some(channel));
        state.search_query = "needle".to_string();
        state.searched_query = Some("needle".to_string());
        state.searching = true;

        state.open_search_hit(channel, event);

        assert!(
            state.search_query.is_empty(),
            "the results view would otherwise keep drawing and no scroll would happen"
        );
        assert_eq!(state.searched_query, None);
        assert!(!state.searching);
        assert_eq!(state.jump_to, Some(event));
    }

    #[test]
    fn overlapping_rich_sends_only_clear_their_own_files() {
        let staged = |byte: u8| StagedAttachment {
            path: PathBuf::from(format!("/tmp/file-{byte}.txt")),
            attachment: Attachment {
                hash: ovvc_core::hash_bytes(&[byte]),
                size: 1,
                mime: "text/plain".to_string(),
                name: format!("file-{byte}.txt"),
            },
            bytes: vec![byte],
        };
        let first = staged(1);
        let second = staged(2);
        let mut state = AppState::new();
        state.staged_attachments = vec![first.clone(), second.clone()];
        state.pending_attachments.insert(7, vec![first.clone()]);
        state.pending_attachments.insert(8, vec![second.clone()]);
        let reply = || {
            Reply::Event(message_event(
                GuildId([1; 32]),
                ChannelId([2; 16]),
                "sent with a file",
                1,
            ))
        };

        // The second post is confirmed first. The first send is still in
        // flight, so its chips must not be cleared by the other reply.
        state.apply_reply(RequestTag::SendRichMessage(8), Ok(reply()));
        assert_eq!(state.staged_attachments, vec![first.clone()]);
        assert!(state.pending_attachments.contains_key(&7));

        state.apply_reply(RequestTag::SendRichMessage(7), Ok(reply()));
        assert!(state.staged_attachments.is_empty());
        assert!(state.pending_attachments.is_empty());
    }

    #[test]
    fn short_ids_are_bounded() {
        assert_eq!(short_id("0123456789abcdef"), "01234567");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn connect_replies_and_listening_events_track_the_network_state() {
        let mut state = AppState::new();
        let guild = GuildId([3; 32]);
        state.selected_guild = Some(guild);
        assert!(!state.is_online(guild));

        // The reply only says the daemon accepted the request. Until the daemon
        // reports a connection, the guild is not online.
        state.apply_reply(RequestTag::Connect(guild), Ok(Reply::Unit));
        assert!(!state.is_online(guild));
        assert!(state.notice.is_some());
        assert_eq!(state.online_peers(), 0);

        state.apply_event(DaemonEvent::Listening {
            guild_id: guild,
            address: "/ip4/192.0.2.5/tcp/41000".to_string(),
        });
        assert!(state.is_online(guild));
        assert_eq!(state.notice, None);
        let connection = state
            .connection
            .as_ref()
            .expect("connection follows a listen");
        assert!(connection.connected);
        assert_eq!(
            connection.listen_addresses,
            vec!["/ip4/192.0.2.5/tcp/41000"]
        );

        state.apply_reply(RequestTag::Disconnect(guild), Ok(Reply::Unit));
        assert!(!state.is_online(guild));
        let connection = state.connection.as_ref().expect("connection remains");
        assert!(!connection.connected);
        assert!(connection.listen_addresses.is_empty());
    }

    #[test]
    fn a_stale_offline_snapshot_does_not_undo_a_connecting_guild() {
        let mut state = AppState::new();
        let guild = GuildId([5; 32]);
        state.selected_guild = Some(guild);
        state.apply_reply(RequestTag::Connect(guild), Ok(Reply::Unit));
        state.apply_event(DaemonEvent::Listening {
            guild_id: guild,
            address: "/ip4/127.0.0.1/tcp/41000".to_string(),
        });
        assert!(state.is_online(guild));

        // The daemon answers each frame on its own task, so a snapshot taken
        // before the node started can land after the Listening event.
        state.apply_reply(
            RequestTag::Connection(guild),
            Ok(Reply::Connection(ovvc_ipc::ConnectionStateDto {
                guild_id: guild,
                connected: false,
                peer_id: None,
                listen_addresses: Vec::new(),
                external_addresses: Vec::new(),
                peers: Vec::new(),
                nat: None,
            })),
        );
        assert!(state.is_online(guild));

        state.apply_reply(
            RequestTag::Connection(guild),
            Ok(Reply::Connection(ovvc_ipc::ConnectionStateDto {
                guild_id: guild,
                connected: true,
                peer_id: Some("12D3KooExample".to_string()),
                listen_addresses: vec!["/ip4/127.0.0.1/tcp/41000".to_string()],
                external_addresses: Vec::new(),
                peers: Vec::new(),
                nat: None,
            })),
        );
        assert!(state.is_online(guild));
        assert_eq!(state.connect_requested, None);
    }

    #[test]
    fn a_disconnect_reply_for_another_guild_keeps_the_shown_guild_online() {
        let mut state = AppState::new();
        let shown = GuildId([1; 32]);
        let other = GuildId([2; 32]);
        state.selected_guild = Some(shown);
        state.connection = Some(ovvc_ipc::ConnectionStateDto {
            guild_id: shown,
            connected: true,
            peer_id: None,
            listen_addresses: vec!["/ip4/127.0.0.1/tcp/41000".to_string()],
            external_addresses: Vec::new(),
            peers: Vec::new(),
            nat: None,
        });

        state.apply_reply(RequestTag::Disconnect(other), Ok(Reply::Unit));
        assert!(state.is_online(shown));
    }

    #[test]
    fn a_gui_restart_reads_online_guilds_from_the_daemon_snapshot() {
        let mut state = AppState::new();
        let guild = GuildId([4; 32]);
        state.selected_guild = Some(guild);
        // No connect request was made by this process; the daemon says it is
        // already networking the guild.
        state.apply_reply(
            RequestTag::Connection(guild),
            Ok(Reply::Connection(ovvc_ipc::ConnectionStateDto {
                guild_id: guild,
                connected: true,
                peer_id: Some("12D3KooExample".to_string()),
                listen_addresses: vec!["/ip4/192.0.2.5/tcp/41000".to_string()],
                external_addresses: Vec::new(),
                peers: Vec::new(),
                nat: None,
            })),
        );
        assert!(state.is_online(guild));
        assert_eq!(state.online_guild(), Some(guild));
    }

    #[test]
    fn address_fields_keep_only_multiaddrs() {
        assert_eq!(
            parse_addresses("  /ip4/0.0.0.0/tcp/41000   /ip4/192.0.2.5/tcp/41000 "),
            vec!["/ip4/0.0.0.0/tcp/41000", "/ip4/192.0.2.5/tcp/41000"]
        );
        assert!(parse_addresses("192.0.2.5:41000").is_empty());
        assert!(parse_addresses("").is_empty());
    }

    #[test]
    fn address_problems_name_the_bad_token() {
        assert_eq!(address_problem("/ip4/0.0.0.0/tcp/41000"), None);
        assert_eq!(address_problem(""), None);
        let problem = address_problem("192.0.2.5:41000").expect("a problem");
        assert!(problem.contains("192.0.2.5:41000"));
        assert!(address_problem("/ip4/0.0.0.0/tcp/41000 nonsense").is_some());
    }

    #[test]
    fn the_public_address_leads_the_invite_and_wildcards_are_dropped() {
        let mut state = AppState::new();
        let guild = GuildId([3; 32]);
        state.selected_guild = Some(guild);
        state.connection = Some(ovvc_ipc::ConnectionStateDto {
            guild_id: guild,
            connected: true,
            peer_id: Some("12D3KooExample".to_string()),
            listen_addresses: vec![
                "/ip4/0.0.0.0/tcp/41000".to_string(),
                "/ip4/127.0.0.1/tcp/41000".to_string(),
                "/ip4/192.0.2.5/tcp/41000".to_string(),
            ],
            external_addresses: vec!["/ip4/198.51.100.2/tcp/41000".to_string()],
            peers: Vec::new(),
            nat: None,
        });
        assert!(state.can_invite(guild));
        assert_eq!(
            state.invite_addresses(),
            vec![
                "/ip4/198.51.100.2/tcp/41000/p2p/12D3KooExample",
                "/ip4/192.0.2.5/tcp/41000/p2p/12D3KooExample",
            ]
        );

        // A router with no UPnP/NAT-PMP cannot be discovered, so the person
        // supplies the forwarded address. It goes first, because it is the one
        // a friend outside the network can dial.
        state.network_public = "/dns4/example.net/tcp/41000".to_string();
        assert_eq!(
            state.invite_addresses().first().map(String::as_str),
            Some("/dns4/example.net/tcp/41000/p2p/12D3KooExample")
        );
    }

    #[test]
    fn the_setup_flow_requires_a_display_name_and_a_commune_choice() {
        let mut state = AppState::new();
        assert!(!state.wizard_step_valid(WizardStep::Identity));
        state.wizard_name = "Conleth".to_string();
        assert!(state.wizard_step_valid(WizardStep::Identity));
        assert!(!state.wizard_step_valid(WizardStep::Commune));

        state.wizard_commune = WizardCommune::Create;
        assert!(!state.wizard_step_valid(WizardStep::Commune));
        state.wizard_commune_name = "late night devs".to_string();
        assert!(state.wizard_step_valid(WizardStep::Commune));

        state.wizard_commune = WizardCommune::Join;
        assert!(!state.wizard_step_valid(WizardStep::Commune));
        state.wizard_join_code = "ovvc://invite".to_string();
        assert!(state.wizard_step_valid(WizardStep::Commune));
    }

    // --- profiles and direct messages -------------------------------------

    fn other_identity() -> Identity {
        Identity::from_seed([9u8; 32])
    }

    fn member_info(identity: &Identity, name: &str) -> MemberInfo {
        MemberInfo {
            guild_id: guild().id,
            author: identity.author_id(),
            display_name: name.to_string(),
            joined_at: 1_700_000_000,
        }
    }

    fn profile_for(author: AuthorId, name: &str) -> MemberProfile {
        MemberProfile {
            guild_id: guild().id,
            author,
            display_name: name.to_string(),
            about: "about text".to_string(),
            pronouns: "they/them".to_string(),
            links: vec!["https://example.com".to_string()],
            avatar: None,
            joined_at: 1_700_000_000,
            updated_at: 1_700_000_100,
            message_count: 12,
            last_activity: 1_700_000_200,
        }
    }

    fn dm_guild() -> GuildMeta {
        GuildMeta {
            id: GuildId([6; 32]),
            name: "ada, grace".to_string(),
            founder: identity().author_id(),
            created_at: 2,
        }
    }

    fn profile_updated_event(identity: &Identity, seq: u64) -> SignedEvent {
        identity
            .sign_body(EventBody {
                version: 2,
                guild_id: guild().id,
                channel_id: Some(channel().id),
                author: identity.author_id(),
                seq,
                lamport: seq,
                timestamp: 1_700_000_500,
                prev: None,
                kind: EventKind::MemberProfileUpdated {
                    about: "new about".to_string(),
                    pronouns: String::new(),
                    links: Vec::new(),
                },
            })
            .unwrap()
    }

    #[test]
    fn a_profile_reply_fills_the_dialog_and_a_late_reply_is_dropped() {
        let mut state = AppState::new();
        let me = identity();
        let other = other_identity();
        state.identity = Some(me.author_id());
        state.open_profile(guild().id, other.author_id());
        assert_eq!(state.dialog, Dialog::Profile);
        assert!(state.profile_stale);
        assert_eq!(state.profile_author, Some(other.author_id()));

        state.apply_reply(
            RequestTag::MemberProfile {
                guild_id: guild().id,
                author: other.author_id(),
            },
            Ok(Reply::Member(profile_for(other.author_id(), "Ada"))),
        );
        assert_eq!(
            state
                .profile
                .as_ref()
                .map(|profile| profile.display_name.as_str()),
            Some("Ada")
        );
        assert_eq!(state.profile_about, "about text");
        assert_eq!(state.profile_links, "https://example.com");
        assert!(!state.profile_editing);
        assert!(!state.profile_stale);

        // A profile event for the member on screen asks for a fresh copy.
        state.apply_event(DaemonEvent::Event {
            guild_id: guild().id,
            event: profile_updated_event(&other, 5),
            local: false,
        });
        assert!(state.profile_stale);

        // A reply for somebody else must not replace the open profile.
        state.apply_reply(
            RequestTag::MemberProfile {
                guild_id: guild().id,
                author: me.author_id(),
            },
            Ok(Reply::Member(profile_for(me.author_id(), "Conleth"))),
        );
        assert_eq!(
            state
                .profile
                .as_ref()
                .map(|profile| profile.display_name.as_str()),
            Some("Ada")
        );

        state.close_profile();
        assert_eq!(state.dialog, Dialog::None);
        assert!(state.profile.is_none());
        state.apply_reply(
            RequestTag::MemberProfile {
                guild_id: guild().id,
                author: other.author_id(),
            },
            Ok(Reply::Member(profile_for(other.author_id(), "Ada"))),
        );
        assert!(
            state.profile.is_none(),
            "a reply after the dialog closed must be dropped"
        );
    }

    #[test]
    fn an_edit_profile_request_starts_in_edit_mode_when_the_reply_lands() {
        let mut state = AppState::new();
        let me = identity();
        state.identity = Some(me.author_id());
        state.open_profile(guild().id, me.author_id());
        state.profile_edit_on_load = true;
        state.apply_reply(
            RequestTag::MemberProfile {
                guild_id: guild().id,
                author: me.author_id(),
            },
            Ok(Reply::Member(profile_for(me.author_id(), "Conleth"))),
        );
        assert!(
            state.profile_editing,
            "the explicit edit request did not open the editor"
        );
        assert_eq!(state.profile_about, "about text");
    }

    #[test]
    fn own_profile_edits_are_trimmed_before_saving() {
        let mut state = AppState::new();
        let me = identity();
        state.identity = Some(me.author_id());
        state.open_profile(guild().id, me.author_id());
        state.apply_reply(
            RequestTag::MemberProfile {
                guild_id: guild().id,
                author: me.author_id(),
            },
            Ok(Reply::Member(profile_for(me.author_id(), "Conleth"))),
        );
        state.begin_profile_edit();
        assert!(state.profile_editing);

        state.profile_about = "  hello there  \n".to_string();
        state.profile_pronouns = "  they/them ".to_string();
        state.profile_links = " https://a.example \n\nhttp://b.example  ".to_string();
        let action = state.profile_save_request().expect("valid draft");
        assert_eq!(
            action,
            Action::SaveProfile {
                guild_id: guild().id,
                about: "hello there".to_string(),
                pronouns: "they/them".to_string(),
                links: vec![
                    "https://a.example".to_string(),
                    "http://b.example".to_string()
                ],
                avatar: None,
            }
        );

        state.profile_saving = true;
        state.apply_reply(
            RequestTag::SetProfile,
            Ok(Reply::Event(message_event(
                guild().id,
                channel().id,
                "profile",
                7,
            ))),
        );
        assert!(!state.profile_editing);
        assert!(!state.profile_saving);
        assert!(state.profile_stale);
        assert_eq!(state.notice.as_deref(), Some("profile saved"));
    }

    #[test]
    fn profile_drafts_reject_bad_links_and_oversized_fields() {
        let mut state = AppState::new();
        let me = identity();
        state.identity = Some(me.author_id());
        state.open_profile(guild().id, me.author_id());

        state.profile_links = "ftp://example.com".to_string();
        let problem = state.profile_save_request().expect_err("ftp is not http");
        assert!(problem.contains("http(s)"), "{problem}");

        state.profile_links = (0..6)
            .map(|index| format!("https://example.com/{index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let problem = state.profile_save_request().expect_err("too many links");
        assert!(problem.contains("6 links"), "{problem}");

        state.profile_links.clear();
        state.profile_about = "a".repeat(MAX_PROFILE_ABOUT_BYTES + 1);
        let problem = state.profile_save_request().expect_err("about too long");
        assert!(problem.contains("about"), "{problem}");

        state.profile_about = "ok".to_string();
        state.profile_pronouns = "p".repeat(MAX_PROFILE_PRONOUNS_BYTES + 1);
        let problem = state.profile_save_request().expect_err("pronouns too long");
        assert!(problem.contains("pronouns"), "{problem}");

        state.profile_pronouns = "ok".to_string();
        state.profile_links = format!("https://example.com/{}", "x".repeat(MAX_PROFILE_LINK_BYTES));
        let problem = state.profile_save_request().expect_err("link too long");
        assert!(problem.contains("one link"), "{problem}");
    }

    #[test]
    fn direct_conversations_are_listed_separately_and_badge_unread() {
        let mut state = AppState::new();
        let me = identity();
        let other = other_identity();
        state.identity = Some(me.author_id());
        state.apply_reply(RequestTag::Guilds, Ok(Reply::Guilds(vec![guild()])));
        let dm = dm_guild();
        let peer = MemberInfo {
            guild_id: dm.id,
            author: other.author_id(),
            display_name: "Ada".to_string(),
            joined_at: 1_700_000_000,
        };
        state.apply_reply(
            RequestTag::DirectMessages,
            Ok(Reply::DirectMessages(vec![DirectConversation {
                guild: dm.clone(),
                peer,
            }])),
        );
        assert_eq!(state.direct_messages.len(), 1);
        assert!(state.is_direct_guild(dm.id));
        assert!(
            state.guilds.iter().any(|guild| guild.id == dm.id),
            "the DM guild must still resolve for its header"
        );
        assert_eq!(state.dm_name(&state.direct_messages[0]), "Ada");

        let dm_channel = ChannelId([7; 16]);
        state.apply_reply(
            RequestTag::DmUnread(dm.id),
            Ok(Reply::Unread(HashMap::from([(dm_channel, 3)]))),
        );
        assert_eq!(state.dm_unread_for(dm.id), 3);

        // A live message in an unselected DM bumps its badge.
        state.apply_event(DaemonEvent::Event {
            guild_id: dm.id,
            event: message_event(dm.id, dm_channel, "hello", 1),
            local: false,
        });
        assert_eq!(state.dm_unread_for(dm.id), 4);

        state.select_guild(dm.id);
        assert_eq!(
            state
                .selected_dm()
                .map(|conversation| conversation.guild.id),
            Some(dm.id)
        );
        state.mark_dm_read(dm.id);
        assert_eq!(state.dm_unread_for(dm.id), 0);
    }

    #[test]
    fn opening_a_direct_message_opens_the_page_without_switching_the_commune() {
        let mut state = AppState::new();
        let me = identity();
        let other = other_identity();
        state.identity = Some(me.author_id());
        state.selected_guild = Some(guild().id);
        state.members = vec![member_info(&me, "Conleth"), member_info(&other, "Ada")];
        state.dm_opening = Some(other.author_id());
        let dm = dm_guild();
        state.apply_reply(
            RequestTag::OpenDirectMessage {
                peer: other.author_id(),
            },
            Ok(Reply::GuildCreated(dm.clone())),
        );
        assert_eq!(state.selected_guild, Some(guild().id));
        assert!(state.dm.open, "the profile message opens the dm page");
        assert_eq!(state.dm.selected, Some(dm.id));
        assert_eq!(state.dialog, Dialog::None);
        assert_eq!(state.dm_opening, None);
        assert!(state.is_direct_guild(dm.id));
        assert_eq!(state.direct_messages[0].peer.display_name, "Ada");
        assert!(state.direct_messages_stale);

        // If the profile closed before the reply, the conversation is still
        // recorded but the window is not yanked away from what it shows.
        let mut late = AppState::new();
        late.identity = Some(me.author_id());
        late.selected_guild = Some(guild().id);
        late.members = vec![member_info(&other, "Ada")];
        let dm_late = GuildMeta {
            id: GuildId([8; 32]),
            ..dm
        };
        late.apply_reply(
            RequestTag::OpenDirectMessage {
                peer: other.author_id(),
            },
            Ok(Reply::GuildCreated(dm_late.clone())),
        );
        assert_eq!(late.selected_guild, Some(guild().id));
        assert!(late.is_direct_guild(dm_late.id));
    }

    #[test]
    fn a_failed_profile_read_does_not_retry_by_itself() {
        let mut state = AppState::new();
        let other = other_identity();
        state.open_profile(guild().id, other.author_id());
        state.profile_loading = true;
        state.profile_stale = false;
        state.apply_reply(
            RequestTag::MemberProfile {
                guild_id: guild().id,
                author: other.author_id(),
            },
            Err(IpcError::not_found("member not found")),
        );
        assert!(!state.profile_loading);
        assert!(
            !state.profile_stale,
            "a failed read must wait for an explicit retry"
        );
        assert_eq!(state.error.as_deref(), Some("member not found"));
        assert!(state.profile.is_none());
    }

    fn voice_call(
        channel_id: ChannelId,
        author: AuthorId,
        state: VoiceMemberState,
    ) -> VoiceSnapshot {
        VoiceSnapshot {
            channel_id,
            call_id: ovvc_media::CallId::for_channel(channel_id),
            members: vec![ovvc_media::VoiceMember {
                author,
                joined_at_ms: 10,
                last_seen_ms: 20,
                state,
                profiles: ovvc_media::ProfileSet::STANDARD,
            }],
            topology: ovvc_media::CallTopology::Mesh,
            hub: None,
            scope: ovvc_core::CallScope::Auto,
            hub_policy: ovvc_core::HubPolicy::default(),
            key_epoch: 0,
            codec: None,
            started_at_ms: 10,
            updated_at_ms: 20,
            master: Some(author),
            backup: None,
            term: 1,
        }
    }

    fn audio_stats(latency_ms: u64) -> VoiceAudioStats {
        VoiceAudioStats {
            bands: [0.0; 12],
            backend: "pipewire".to_string(),
            captured: 480,
            packets: 24,
            played: 480,
            concealed: 0,
            lost: 0,
            decode_errors: 0,
            peers: 1,
            xruns: 0,
            latency_ms,
            peak: 300,
            rms: 0.125,
            transport: "webrtc".to_string(),
            rtt_ms: 35,
            packets_lost: 12,
            relayed: true,
            e2ee: true,
            epoch: 1,
            e2ee_errors: 0,
            profile: VoiceProfile::Standard,
            allowed_profiles: ProfileSet::STANDARD,
            downlink_profile: None,
            media_key_schedule: ovvc_media::MediaKeySchedule::XWingV2,
            key_confirmed: true,
            bands: [0.0; VOICE_SPECTRUM_BANDS],
        }
    }

    #[test]
    fn voice_join_and_leave_replies_drive_the_local_call() {
        let mut state = AppState::new();
        let guild_id = guild().id;
        let channel_id = ChannelId([3; 16]);
        let author = identity().author_id();
        state.selected_guild = Some(guild_id);
        state.selected_channel = Some(channel_id);
        state.identity = Some(author);

        let call = voice_call(channel_id, author, VoiceMemberState::default());
        state.apply_reply(
            RequestTag::VoiceJoin {
                guild_id,
                channel_id,
            },
            Ok(Reply::Voice(Some(call))),
        );
        assert!(state.voice.joined());
        assert_eq!(state.voice.channel, Some(channel_id));
        assert!(state.voice_joined_here());
        assert_eq!(
            state.selected_voice_call().map(|call| call.members.len()),
            Some(1)
        );

        state.apply_reply(
            RequestTag::VoiceLeave {
                guild_id,
                channel_id,
            },
            Ok(Reply::Voice(None)),
        );
        assert!(!state.voice.joined());
        assert!(state.voice.channel.is_none());
        assert!(state.selected_voice_call().is_none());
    }

    #[test]
    fn voice_flags_publish_without_clearing_speaking() {
        let mut state = AppState::new();
        let guild_id = guild().id;
        let channel_id = ChannelId([3; 16]);
        let author = identity().author_id();
        state.selected_guild = Some(guild_id);
        state.selected_channel = Some(channel_id);
        state.identity = Some(author);
        state.voice.channel = Some(channel_id);
        state.voice.guild = Some(guild_id);
        state.voice.snapshots.insert(
            channel_id,
            voice_call(
                channel_id,
                author,
                VoiceMemberState {
                    speaking: true,
                    ..VoiceMemberState::default()
                },
            ),
        );

        let previous = state.voice.local_state(author);
        assert!(previous.speaking, "the fixture should be speaking");
        state.voice.muted = true;
        state.voice.push_to_talk = true;
        let published = state.voice.member_state(previous);
        assert!(published.muted);
        assert!(published.push_to_talk);
        assert!(!published.deafened);
        assert!(published.speaking, "muting cleared the speaking flag");

        // The daemon's reply is the authority, so the muted state from the
        // reply replaces the local snapshot.
        let muted = voice_call(
            channel_id,
            author,
            VoiceMemberState {
                speaking: true,
                muted: true,
                push_to_talk: true,
                ..VoiceMemberState::default()
            },
        );
        state.apply_reply(
            RequestTag::SetVoiceState {
                guild_id,
                channel_id,
            },
            Ok(Reply::Voice(Some(muted))),
        );
        let cached = state.voice.snapshots.get(&channel_id).expect("snapshot");
        assert!(cached.members[0].state.muted);
        assert!(cached.members[0].state.push_to_talk);
        assert!(cached.members[0].state.speaking);
    }

    #[test]
    fn a_voice_control_state_fills_the_call_without_replacing_the_guild_snapshot() {
        let mut state = AppState::new();
        let guild_id = guild().id;
        let channel_id = ChannelId([3; 16]);
        let author = identity().author_id();
        state.selected_guild = Some(guild_id);
        state.selected_channel = Some(channel_id);
        state.identity = Some(author);

        let guild_session = SessionId::for_guild(guild_id);
        let base = ovvc_control::ControlSession::new(
            guild_id,
            guild_session,
            ovvc_control::ElectionConfig::default(),
            [author],
        )
        .snapshot(0);
        state.apply_event(DaemonEvent::ControlState {
            guild_id,
            snapshot: base.clone(),
        });
        assert_eq!(state.session_id, Some(guild_session));

        // A voice channel has its own control session. Its snapshot carries
        // the call, but it must not replace the guild roster the window keeps.
        let mut voice_snapshot = base;
        voice_snapshot.session_id = SessionId::for_voice_channel(guild_id, channel_id);
        voice_snapshot.voice = vec![voice_call(channel_id, author, VoiceMemberState::default())];
        state.apply_event(DaemonEvent::ControlState {
            guild_id,
            snapshot: voice_snapshot,
        });
        assert_eq!(state.session_id, Some(guild_session));
        assert!(state.control.is_some());
        assert!(state.voice.snapshots.contains_key(&channel_id));
    }

    #[test]
    fn voice_audio_events_apply_to_the_joined_call_and_clear_with_it() {
        let mut state = AppState::new();
        let guild_id = guild().id;
        let channel_id = ChannelId([3; 16]);
        let other_channel = ChannelId([4; 16]);
        let author = identity().author_id();
        state.selected_guild = Some(guild_id);
        state.selected_channel = Some(channel_id);
        state.identity = Some(author);
        state.voice.guild = Some(guild_id);
        state.voice.channel = Some(channel_id);

        state.apply_event(DaemonEvent::VoiceAudio {
            guild_id,
            channel_id,
            stats: audio_stats(20),
        });
        assert_eq!(
            state.voice.audio.as_ref().map(|stats| stats.latency_ms),
            Some(20)
        );
        assert_eq!(
            state.voice.audio.as_ref().map(|stats| (
                stats.transport.as_str(),
                stats.rtt_ms,
                stats.packets_lost
            )),
            Some(("webrtc", 35, 12))
        );
        assert!(
            state
                .voice
                .audio
                .as_ref()
                .is_some_and(|stats| stats.relayed),
            "the relayed marker was dropped"
        );

        // A sample for another call must not paint this window's device.
        state.apply_event(DaemonEvent::VoiceAudio {
            guild_id,
            channel_id: other_channel,
            stats: audio_stats(80),
        });
        assert_eq!(
            state.voice.audio.as_ref().map(|stats| stats.latency_ms),
            Some(20)
        );

        // The daemon reporting an empty call ends it, and the counters go with
        // the service.
        state.apply_event(DaemonEvent::Voice {
            guild_id,
            channel_id,
            change: ovvc_control::VoiceChange::Expired(author),
            snapshot: Some(VoiceSnapshot {
                members: Vec::new(),
                ..voice_call(channel_id, author, VoiceMemberState::default())
            }),
        });
        assert!(!state.voice.joined());
        assert!(state.voice.audio.is_none());
    }

    #[test]
    fn a_classified_diagnostic_keeps_its_class_and_log_path() {
        let mut state = AppState::new();
        let guild_id = guild().id;
        state.selected_guild = Some(guild_id);

        state.apply_event(DaemonEvent::Diagnostic(
            Diagnostic::bug("an impossible state")
                .with_guild(Some(guild_id))
                .with_log_path("/tmp/ovvc/daemon.log"),
        ));
        assert_eq!(state.error.as_deref(), Some("an impossible state"));
        assert_eq!(state.error_class, Some(ErrorClass::Bug));
        assert_eq!(state.error_log.as_deref(), Some("/tmp/ovvc/daemon.log"));
        assert_eq!(state.error_entries[0].code, "OVVC-E-0001");

        // A peer going offline is operational: the errors dialog shows a
        // warning-class code, never the raw message.
        state.apply_event(DaemonEvent::Diagnostic(
            Diagnostic::operational("peer 3f2a went offline").with_guild(Some(guild_id)),
        ));
        assert_eq!(state.error_class, Some(ErrorClass::Operational));
        assert_eq!(state.error_log, None);
        assert_eq!(state.error.as_deref(), Some("peer 3f2a went offline"));
        assert_eq!(state.error_entries[0].code, "OVVC-E-0100");
    }

    #[test]
    fn a_legacy_daemon_error_is_an_operational_warning_not_a_bug() {
        let mut state = AppState::new();
        let guild_id = guild().id;
        state.selected_guild = Some(guild_id);
        state.apply_event(DaemonEvent::Error {
            guild_id: Some(guild_id),
            message: "peer 3f2a connection failed".to_string(),
        });
        assert_eq!(state.error_class, Some(ErrorClass::Operational));
        assert_eq!(
            state.error, None,
            "the wire message must not be stored or rendered"
        );
        assert_eq!(state.error_entries[0].code, "OVVC-E-0100");
    }

    #[test]
    fn push_error_dedupes_increments_and_caps_the_list() {
        let mut state = AppState::new();
        let network = ovvc_frontend::error_code_for(ErrorClass::Operational, Some("network"));
        let profile = ovvc_frontend::error_code_for(ErrorClass::User, Some("profile"));

        state.push_error(network);
        state.push_error(profile);
        state.push_error(network);

        assert_eq!(state.error_entries.len(), 2, "codes must be deduplicated");
        assert_eq!(state.error_entries[0].code, network.id);
        assert_eq!(state.error_entries[0].count, 2, "the repeat increments");
        assert_eq!(state.error_entries[1].code, profile.id);
        assert_eq!(state.error_entries[1].count, 1);

        // Fill the list to the cap with entries the new code does not match.
        state.error_entries.clear();
        for _ in 0..MAX_ERROR_ENTRIES {
            state.error_entries.push(ErrorEntry {
                code: "OVVC-E-9999",
                at_ms: 0,
                count: 1,
            });
        }
        state.push_error(profile);
        assert_eq!(
            state.error_entries.len(),
            MAX_ERROR_ENTRIES,
            "the list must stay bounded"
        );
        assert_eq!(state.error_entries[0].code, profile.id);
    }

    #[test]
    fn webrtc_errors_stay_with_the_voice_panel_until_the_call_ends() {
        let mut state = AppState::new();
        let guild_id = guild().id;
        let channel_id = ChannelId([3; 16]);
        state.selected_guild = Some(guild_id);
        state.selected_channel = Some(channel_id);
        // The classified path is the one that carries the message for the
        // voice panel. A legacy `Error` event is unclassified and only earns
        // the operational code.
        let media = |message: &str| {
            DaemonEvent::Diagnostic(Diagnostic::operational(message).with_guild(Some(guild_id)))
        };

        // Not in a call: there is no panel to annotate, so the error list is
        // the only home for the failure.
        state.apply_event(media("could not connect WebRTC peer 3f2a: timed out"));
        assert!(state.voice.error.is_none());
        assert!(!state.error_entries.is_empty());

        state.voice.guild = Some(guild_id);
        state.voice.channel = Some(channel_id);
        state.apply_event(media("could not connect WebRTC peer 3f2a: timed out"));
        assert_eq!(
            state.voice.error.as_deref(),
            Some("could not connect WebRTC peer 3f2a: timed out")
        );

        // Runtime manager failures do not carry the word WebRTC.
        state.apply_event(media("peer 3f2a connection failed"));
        assert_eq!(
            state.voice.error.as_deref(),
            Some("peer 3f2a connection failed")
        );

        state.apply_event(media(
            "candidate from 3f2a rejected: address is not permitted",
        ));
        assert_eq!(
            state.voice.error.as_deref(),
            Some("candidate from 3f2a rejected: address is not permitted")
        );

        // A peer with no usable media key, and a frame that fails to decrypt,
        // both mean the call has no media even though the control session is up.
        state.apply_event(media(
            "peer 3f2a has no usable media key at epoch 2; media not sent",
        ));
        assert_eq!(
            state.voice.error.as_deref(),
            Some("peer 3f2a has no usable media key at epoch 2; media not sent")
        );
        state.apply_event(media("could not publish the media key: channel not found"));
        assert_eq!(
            state.voice.error.as_deref(),
            Some("could not publish the media key: channel not found")
        );
        state.apply_event(media("media frame from 3f2a failed to decrypt"));
        assert_eq!(
            state.voice.error.as_deref(),
            Some("media frame from 3f2a failed to decrypt")
        );

        // An error from another subsystem is not a media-path failure.
        state.voice.error = None;
        state.apply_event(media("member not found"));
        assert!(state.voice.error.is_none());

        state.voice.error = Some("could not start WebRTC media".to_string());
        state.voice.clear_call();
        assert!(state.voice.error.is_none());
    }

    #[test]
    fn dm_window_opens_selects_and_clears_the_previous_transcript() {
        let mut state = AppState::new();
        state.dm.open_window();
        assert!(state.dm.open);
        // The entry opens the page, so there is no viewport to focus yet.
        assert!(!state.dm.focus);
        assert!(state.dm.stale);

        state.dm.select(GuildId([2; 32]));
        state.dm.messages = fold_messages(&[message_event(
            GuildId([2; 32]),
            ChannelId([3; 16]),
            "old",
            1,
        )]);
        assert!(!state.dm.messages.is_empty());

        state.dm.select(GuildId([4; 32]));
        assert_eq!(state.dm.selected, Some(GuildId([4; 32])));
        assert!(state.dm.messages.is_empty());
        assert!(state.dm.channel.is_none());

        state.dm.close_window();
        assert!(!state.dm.open);
        assert!(!state.dm.focus);
    }

    #[test]
    fn the_dms_entry_opens_the_page_not_the_window() {
        let mut state = AppState::new();
        state.dm.open_window();
        assert!(state.dm.open);
        assert!(
            !state.dm.detached,
            "the dm page is the primary surface, not the window"
        );
    }

    #[test]
    fn detach_and_close_returns_to_the_page() {
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.detach();
        assert!(state.dm.open && state.dm.detached);

        state.dm.reattach();
        assert!(state.dm.open && !state.dm.detached);

        state.dm.detach();
        state.dm.close_window();
        assert!(!state.dm.open);
        assert!(!state.dm.detached);
    }

    #[test]
    fn a_profile_message_opens_the_dm_page_without_switching_the_commune() {
        let commune = GuildId([1; 32]);
        let peer = identity().author_id();
        let mut state = AppState::new();
        state.selected_guild = Some(commune);
        state.members = vec![MemberInfo {
            guild_id: commune,
            author: peer,
            display_name: "Ada".to_string(),
            joined_at: 1,
        }];
        state.dm_opening = Some(peer);
        let dm_guild = GuildMeta {
            id: GuildId([2; 32]),
            name: "ada, grace".to_string(),
            founder: peer,
            created_at: 1,
        };

        state.apply_reply(
            RequestTag::OpenDirectMessage { peer },
            Ok(Reply::GuildCreated(dm_guild.clone())),
        );

        assert!(state.dm.open, "the profile message must open the dm page");
        assert!(!state.dm.detached);
        assert_eq!(state.dm.selected, Some(dm_guild.id));
        assert_eq!(state.selected_guild, Some(commune));
        assert!(state.messages.is_empty());
    }

    #[test]
    fn a_dm_search_reply_fills_only_the_dm_hits() {
        let dm_guild = GuildId([2; 32]);
        let dm_channel = ChannelId([3; 16]);
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(dm_guild);
        state.dm.searching = true;
        state.dm.searched_query = Some("needle".to_string());
        let event = message_event(dm_guild, dm_channel, "needle in the dm", 1);
        let hit = SearchHit {
            guild_id: dm_guild,
            channel_id: dm_channel,
            event,
            body: "needle in the dm".to_string(),
        };

        state.apply_reply(
            RequestTag::DmSearch { guild_id: dm_guild },
            Ok(Reply::Search(vec![hit])),
        );

        assert_eq!(state.dm.search_hits.len(), 1);
        assert!(!state.dm.searching);
        assert!(
            state.search_hits.is_empty(),
            "a dm search must not fill the commune results"
        );
    }

    #[test]
    fn the_dm_search_does_not_touch_the_commune_search() {
        let commune = GuildId([1; 32]);
        let dm_guild = GuildId([2; 32]);
        let mut state = AppState::new();
        state.selected_guild = Some(commune);
        state.dm.open_window();
        state.dm.select(dm_guild);
        state.search_hits = vec![SearchHit {
            guild_id: commune,
            channel_id: ChannelId([2; 16]),
            event: message_event(commune, ChannelId([2; 16]), "commune needle", 1),
            body: "commune needle".to_string(),
        }];
        state.searched_query = Some("commune".to_string());

        state.apply_reply(
            RequestTag::DmSearch { guild_id: dm_guild },
            Ok(Reply::Search(Vec::new())),
        );

        assert_eq!(state.search_hits.len(), 1);
        assert_eq!(state.searched_query.as_deref(), Some("commune"));
        assert!(state.dm.search_hits.is_empty());
    }

    #[test]
    fn a_dm_call_reply_records_the_channel_and_snapshot() {
        let dm_guild = GuildId([2; 32]);
        let channel = ChannelId([4; 16]);
        let author = identity().author_id();
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(dm_guild);
        let snapshot = voice_call(channel, author, VoiceMemberState::default());

        state.apply_reply(
            RequestTag::DmCall { guild_id: dm_guild },
            Ok(Reply::DmCall {
                channel_id: channel,
                snapshot: snapshot.clone(),
            }),
        );

        assert_eq!(state.dm.call_channel, Some(channel));
        assert_eq!(
            state.dm.call_voice.as_ref().map(|voice| voice.channel_id),
            Some(channel)
        );
        assert!(state.dm.call_code.is_none());
    }

    #[test]
    fn a_refused_dm_call_records_the_registry_code_not_the_message() {
        let dm_guild = GuildId([2; 32]);
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(dm_guild);

        state.apply_reply(
            RequestTag::DmCall { guild_id: dm_guild },
            Err(IpcError::not_found("peer 3f2a has no usable media key")),
        );

        let expected = ovvc_frontend::error_code_for(ErrorClass::User, Some("dm call"));
        assert_eq!(state.dm.call_code, Some(expected.id));
        assert_eq!(state.error_entries[0].code, expected.id);
        assert!(
            state
                .error
                .as_deref()
                .is_some_and(|message| message.contains("3f2a")),
            "the diagnostics copy still keeps the message"
        );
    }

    #[test]
    fn a_dm_voice_reply_does_not_touch_the_commune_call() {
        let dm_guild = GuildId([2; 32]);
        let channel = ChannelId([4; 16]);
        let author = identity().author_id();
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(dm_guild);
        let snapshot = voice_call(channel, author, VoiceMemberState::default());

        state.apply_reply(
            RequestTag::DmVoice {
                guild_id: dm_guild,
                channel_id: channel,
            },
            Ok(Reply::Voice(Some(snapshot))),
        );

        assert!(state.dm.call_voice.is_some());
        assert!(state.voice.snapshots.is_empty());
        assert_ne!(state.voice.channel, Some(channel));
    }

    #[test]
    fn a_dm_voice_audio_reply_fills_only_the_dm_counters() {
        let dm_guild = GuildId([2; 32]);
        let channel = ChannelId([4; 16]);
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(dm_guild);
        state.dm.call_channel = Some(channel);

        state.apply_reply(
            RequestTag::DmVoiceAudio {
                guild_id: dm_guild,
                channel_id: channel,
            },
            Ok(Reply::VoiceAudio(Some(audio_stats(20)))),
        );

        assert_eq!(
            state.dm.call_audio.as_ref().map(|stats| stats.latency_ms),
            Some(20)
        );
        assert!(state.voice.audio.is_none());
    }

    #[test]
    fn an_incoming_direct_call_sets_the_bar_and_notifies_once() {
        let dm_guild = GuildId([2; 32]);
        let channel = ChannelId([4; 16]);
        let peer = Identity::from_seed([9u8; 32]).author_id();
        let mut state = AppState::new();
        state.dm.conversations.push(DirectConversation {
            guild: GuildMeta {
                id: dm_guild,
                name: "ada, grace".to_string(),
                founder: peer,
                created_at: 0,
            },
            peer: MemberInfo {
                guild_id: dm_guild,
                author: peer,
                display_name: "Ada".to_string(),
                joined_at: 0,
            },
        });
        let snapshot = voice_call(channel, peer, VoiceMemberState::default());

        state.apply_event(DaemonEvent::Voice {
            guild_id: dm_guild,
            channel_id: channel,
            change: ovvc_control::VoiceChange::Joined(peer),
            snapshot: Some(snapshot.clone()),
        });

        assert_eq!(state.dm.call_channel, Some(channel));
        assert!(state.dm.call_voice.is_some());
        assert!(
            state
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("started a call")),
            "the incoming call was not announced: {:?}",
            state.notice
        );

        state.notice = None;
        state.apply_event(DaemonEvent::Voice {
            guild_id: dm_guild,
            channel_id: channel,
            change: ovvc_control::VoiceChange::Updated(peer),
            snapshot: Some(snapshot),
        });
        assert!(
            state.notice.is_none(),
            "a repeated snapshot must not announce the same call again"
        );
    }

    #[test]
    fn a_dm_history_reply_stays_in_the_dm_window() {
        let dm_guild = GuildId([2; 32]);
        let dm_channel = ChannelId([3; 16]);
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(dm_guild);
        state.dm.channel = Some(dm_channel);
        state.messages = fold_messages(&[message_event(
            GuildId([1; 32]),
            ChannelId([2; 16]),
            "commune",
            1,
        )]);

        state.apply_reply(
            RequestTag::DmHistory {
                guild_id: dm_guild,
                channel_id: dm_channel,
                cursor: None,
            },
            Ok(Reply::HistoryPage(ovvc_core::EventPage {
                events: vec![message_event(dm_guild, dm_channel, "dm", 1)],
                more: false,
            })),
        );

        assert_eq!(state.dm.messages.len(), 1);
        assert_eq!(state.dm.messages[0].body, "dm");
        assert_eq!(state.dm.loaded_channel, Some(dm_channel));
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].body, "commune");
    }

    #[test]
    fn a_voice_input_reply_tracks_the_roster_ptt_flag() {
        let mut state = AppState::new();
        state.apply_reply(
            RequestTag::VoiceInput,
            Ok(Reply::VoiceInput(ovvc_ipc::VoiceInputSettings {
                mode: ovvc_ipc::VoiceInputMode::PushToTalk,
                ..ovvc_ipc::VoiceInputSettings::default()
            })),
        );
        assert!(state.voice.push_to_talk);
        assert!(!state.voice.input_stale);

        state.apply_reply(
            RequestTag::VoiceInput,
            Ok(Reply::VoiceInput(ovvc_ipc::VoiceInputSettings {
                mode: ovvc_ipc::VoiceInputMode::VoiceActivity,
                ..ovvc_ipc::VoiceInputSettings::default()
            })),
        );
        assert!(!state.voice.push_to_talk);
    }

    #[test]
    fn a_dm_open_reply_selects_the_dm_window_without_switching_the_commune() {
        let commune = GuildId([1; 32]);
        let peer = identity().author_id();
        let mut state = AppState::new();
        state.selected_guild = Some(commune);
        state.dm.open_window();
        state.members = vec![MemberInfo {
            guild_id: commune,
            author: peer,
            display_name: "Ada".to_string(),
            joined_at: 1,
        }];
        let dm_guild = GuildMeta {
            id: GuildId([2; 32]),
            name: "ada, grace".to_string(),
            founder: peer,
            created_at: 1,
        };

        state.apply_reply(
            RequestTag::DmOpen { peer },
            Ok(Reply::GuildCreated(dm_guild.clone())),
        );

        assert_eq!(state.dm.selected, Some(dm_guild.id));
        assert_eq!(state.dm.conversations.len(), 1);
        assert_eq!(state.dm.conversations[0].peer.display_name, "Ada");
        assert_eq!(state.selected_guild, Some(commune));
        assert!(state.messages.is_empty());
    }

    #[test]
    fn a_dm_conversation_list_fills_the_window_without_touching_the_commune_list() {
        let peer = identity().author_id();
        let dm_guild = GuildMeta {
            id: GuildId([2; 32]),
            name: "ada, grace".to_string(),
            founder: peer,
            created_at: 1,
        };
        let conversation = DirectConversation {
            guild: dm_guild.clone(),
            peer: MemberInfo {
                guild_id: dm_guild.id,
                author: peer,
                display_name: "Ada".to_string(),
                joined_at: 1,
            },
        };
        let mut state = AppState::new();
        state.dm.open_window();

        state.apply_reply(
            RequestTag::DmConversations,
            Ok(Reply::DirectMessages(vec![conversation])),
        );

        assert_eq!(state.dm.conversations.len(), 1);
        assert!(!state.dm.stale);
        assert!(state.direct_messages.is_empty());
        assert!(state.guilds.iter().any(|guild| guild.id == dm_guild.id));
    }

    #[test]
    fn closing_the_dm_window_with_a_reply_in_flight_is_safe() {
        let dm_guild = GuildId([2; 32]);
        let dm_channel = ChannelId([3; 16]);
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(dm_guild);
        state.dm.channel = Some(dm_channel);
        state.messages = fold_messages(&[message_event(
            GuildId([1; 32]),
            ChannelId([2; 16]),
            "commune",
            1,
        )]);

        state.dm.close_window();
        state.apply_reply(
            RequestTag::DmHistory {
                guild_id: dm_guild,
                channel_id: dm_channel,
                cursor: None,
            },
            Ok(Reply::HistoryPage(ovvc_core::EventPage {
                events: vec![message_event(dm_guild, dm_channel, "dm", 1)],
                more: false,
            })),
        );

        assert!(!state.dm.open);
        assert!(state.dm.messages.is_empty());
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].body, "commune");
    }

    #[cfg(feature = "ui")]
    const ONE_PIXEL_PNG: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[cfg(feature = "ui")]
    #[test]
    fn a_profile_avatar_hash_is_cached_and_decodes_into_a_texture() {
        let author = identity().author_id();
        let guild = crate::state::tests::guild();
        let hash = AttachmentId([9u8; 32]);
        let mut profile = profile_for(author, "Ada");
        profile.avatar = Some(hash);
        let mut state = AppState::new();

        state.apply_reply(
            RequestTag::AvatarProfile {
                guild_id: guild.id,
                author,
            },
            Ok(Reply::Member(profile)),
        );
        assert_eq!(state.avatar_hashes.get(&author), Some(&hash));
        state.apply_reply(
            RequestTag::AvatarBlob { hash },
            Ok(Reply::Blob(Some(ONE_PIXEL_PNG.to_vec()))),
        );
        state.ensure_avatars(&egui::Context::default());

        assert!(
            state.avatar_image(author).is_some(),
            "the avatar blob did not decode into a texture"
        );
    }

    #[cfg(feature = "ui")]
    #[test]
    fn an_invalid_avatar_falls_back_to_the_identicon() {
        let author = identity().author_id();
        let guild = crate::state::tests::guild();
        let hash = AttachmentId([9u8; 32]);
        let mut profile = profile_for(author, "Ada");
        profile.avatar = Some(hash);
        let mut state = AppState::new();
        state.apply_reply(
            RequestTag::AvatarProfile {
                guild_id: guild.id,
                author,
            },
            Ok(Reply::Member(profile)),
        );
        state.apply_reply(
            RequestTag::AvatarBlob { hash },
            Ok(Reply::Blob(Some(vec![1, 2, 3]))),
        );
        state.ensure_avatars(&egui::Context::default());

        assert!(state.avatar_image(author).is_none());
        assert!(state.avatar_invalid.contains(&hash));
        assert!(
            state
                .notice
                .as_deref()
                .is_some_and(|notice| notice.contains("avatar")),
            "a bad avatar did not produce a notice: {:?}",
            state.notice
        );
    }

    #[cfg(feature = "ui")]
    #[test]
    fn an_image_attachment_preview_decodes_into_a_texture() {
        let hash = AttachmentId([9u8; 32]);
        let mut state = AppState::new();
        state.apply_reply(
            RequestTag::AttachmentPreview { hash },
            Ok(Reply::Blob(Some(ONE_PIXEL_PNG.to_vec()))),
        );
        state.ensure_attachment_previews(&egui::Context::default());
        assert!(
            state.attachment_previews.contains_key(&hash),
            "the image attachment preview did not decode"
        );
    }

    #[test]
    fn a_dm_reply_for_another_conversation_does_not_enter_the_open_one() {
        let open_guild = GuildId([2; 32]);
        let open_channel = ChannelId([3; 16]);
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(open_guild);
        state.dm.channel = Some(open_channel);

        state.apply_reply(
            RequestTag::DmSend,
            Ok(Reply::Event(message_event(
                GuildId([4; 32]),
                ChannelId([5; 16]),
                "not this conversation",
                1,
            ))),
        );

        assert!(
            state.dm.messages.is_empty(),
            "a late DM reply for another conversation entered the open one"
        );
    }

    #[test]
    fn a_dm_send_reply_lands_in_the_dm_transcript() {
        let dm_guild = GuildId([2; 32]);
        let dm_channel = ChannelId([3; 16]);
        let mut state = AppState::new();
        state.dm.open_window();
        state.dm.select(dm_guild);
        state.dm.channel = Some(dm_channel);
        state.messages = fold_messages(&[message_event(
            GuildId([1; 32]),
            ChannelId([2; 16]),
            "commune",
            1,
        )]);

        state.apply_reply(
            RequestTag::DmSend,
            Ok(Reply::Event(message_event(
                dm_guild,
                dm_channel,
                "hello from the dm window",
                1,
            ))),
        );

        assert_eq!(state.dm.messages.len(), 1);
        assert_eq!(state.dm.messages[0].body, "hello from the dm window");
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].body, "commune");
    }

    #[test]
    fn social_replies_and_friends_changed_replace_the_daemon_view() {
        use ovvc_ipc::{FriendEntry, FriendState, PresencePolicy, RequestPolicy};

        let mut state = AppState::new();
        let settings = SocialSettings {
            allow_non_friend_dms: false,
            requests: RequestPolicy::Nobody,
            presence: PresencePolicy::Everyone,
        };
        state.apply_reply(
            RequestTag::SocialSettings,
            Ok(Reply::SocialSettings(settings.clone())),
        );
        assert_eq!(state.social, settings);

        let friend = FriendEntry {
            author: AuthorId([7; 32]),
            state: FriendState::Incoming,
            last_event: None,
            last_lamport: 0,
        };
        state.apply_reply(
            RequestTag::Friends,
            Ok(Reply::Friends(vec![friend.clone()])),
        );
        assert_eq!(state.friends, vec![friend]);
        state.apply_event(DaemonEvent::FriendsChanged {
            friends: Vec::new(),
        });
        assert!(state.friends.is_empty());
    }

    #[test]
    fn the_friends_rail_filters_all_online_pending_and_blocked() {
        use ovvc_ipc::{FriendEntry, FriendState};

        fn entry(author: &Identity, state: FriendState) -> FriendEntry {
            FriendEntry {
                author: author.author_id(),
                state,
                last_event: None,
                last_lamport: 0,
            }
        }

        let online = Identity::from_seed([9u8; 32]);
        let away = Identity::from_seed([10u8; 32]);
        let incoming = Identity::from_seed([11u8; 32]);
        let outgoing = Identity::from_seed([12u8; 32]);
        let blocked = Identity::from_seed([13u8; 32]);
        let guild_id = GuildId([1; 32]);
        let mut state = AppState::new();
        state.identity = Some(identity().author_id());
        state.selected_guild = Some(guild_id);
        state.members = [&online, &away, &incoming, &outgoing, &blocked]
            .into_iter()
            .map(|author| MemberInfo {
                guild_id,
                author: author.author_id(),
                display_name: author.author_id().short().to_string(),
                joined_at: 1,
            })
            .collect();
        state.friends = vec![
            entry(&outgoing, FriendState::Outgoing),
            entry(&online, FriendState::Friends),
            entry(&blocked, FriendState::Blocked),
            entry(&away, FriendState::Friends),
            entry(&incoming, FriendState::Incoming),
        ];
        state
            .presence
            .insert(online.author_id(), PresenceStatus::Online);
        state
            .presence
            .insert(away.author_id(), PresenceStatus::Away);

        let all: Vec<_> = state
            .friends_in_section(FriendsSection::All)
            .into_iter()
            .map(|entry| entry.author)
            .collect();
        assert_eq!(
            all,
            vec![online.author_id(), away.author_id()],
            "All keeps accepted friends and sorts online first"
        );

        let online_rows = state.friends_in_section(FriendsSection::Online);
        assert_eq!(online_rows.len(), 1);
        assert_eq!(online_rows[0].author, online.author_id());

        let pending: Vec<_> = state
            .friends_in_section(FriendsSection::Pending)
            .into_iter()
            .map(|entry| entry.author)
            .collect();
        assert_eq!(
            pending,
            vec![outgoing.author_id(), incoming.author_id()],
            "Pending holds both directions and no accepted or blocked row"
        );

        let blocked_rows = state.friends_in_section(FriendsSection::Blocked);
        assert_eq!(blocked_rows.len(), 1);
        assert_eq!(blocked_rows[0].author, blocked.author_id());

        // Last-seen is only present when the control roster has the member.
        assert_eq!(state.last_seen_for(online.author_id()), None);
        let base = ovvc_control::ControlSession::new(
            guild_id,
            SessionId::for_guild(guild_id),
            ovvc_control::ElectionConfig::default(),
            [online.author_id()],
        )
        .snapshot(0);
        state.control = Some(ovvc_control::ControlSnapshot {
            roster: vec![ovvc_control::RosterMember {
                author: online.author_id(),
                display_name: "ada".to_string(),
                capabilities: ovvc_control::Capabilities::default(),
                joined_at_ms: 1_700_000_000_000,
                last_seen_ms: 1_700_000_060_000,
                presence: PresenceStatus::Online,
            }],
            voice: Vec::new(),
            ..base
        });
        assert_eq!(
            state.last_seen_for(online.author_id()),
            Some(1_700_000_060_000)
        );
    }

    #[test]
    fn a_refused_video_write_marks_the_options_stale() {
        let mut state = AppState::new();
        state.video_options_stale = false;
        state.apply_reply(
            RequestTag::VideoOptions,
            Err(IpcError::invalid("the encoder refused the change")),
        );
        assert!(state.video_options_stale);
    }

    #[test]
    fn leave_keeps_the_commune_and_delete_removes_it() {
        let mut state = AppState::new();
        let guild = ovvc_core::GuildId([42; 32]);
        state.guilds.push(ovvc_core::GuildMeta {
            id: guild,
            name: "keep me".to_string(),
            founder: AuthorId([1; 32]),
            created_at: 1,
        });
        state.selected_guild = Some(guild);

        state.apply_reply(RequestTag::LeaveGuild { guild_id: guild }, Ok(Reply::Unit));
        assert_eq!(state.screen, ScreenView::Chat);
        assert_eq!(state.selected_guild, None);
        assert!(
            state.guilds.iter().any(|item| item.id == guild),
            "leaving keeps the local row"
        );

        state.selected_guild = Some(guild);
        state.apply_reply(RequestTag::DeleteGuild { guild_id: guild }, Ok(Reply::Unit));
        assert!(!state.guilds.iter().any(|item| item.id == guild));
        assert_eq!(state.selected_guild, None);
    }

    #[test]
    fn social_defaults_match_the_daemon_and_round_trip() {
        use ovvc_ipc::{PresencePolicy, RequestPolicy};

        let mut state = AppState::new();
        assert!(state.social.allow_non_friend_dms);
        assert_eq!(state.social.requests, RequestPolicy::Everyone);
        assert_eq!(state.social.presence, PresencePolicy::Friends);
        assert_eq!(state.social.requests.label(), "everyone");
        assert_eq!(state.social.presence.label(), "friends");

        state.social.allow_non_friend_dms = false;
        state.social.requests = RequestPolicy::Nobody;
        state.social.presence = PresencePolicy::Everyone;
        assert!(!state.social.allow_non_friend_dms);
        assert_eq!(state.social.requests, RequestPolicy::Nobody);
        assert_eq!(state.social.presence, PresencePolicy::Everyone);
        assert_eq!(state.social.requests.label(), "nobody");
        assert_eq!(state.social.presence.label(), "everyone");
    }
}
