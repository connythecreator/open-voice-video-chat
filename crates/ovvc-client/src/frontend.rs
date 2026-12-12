//! The local client's implementation of the shared [`Frontend`] trait.

use std::collections::HashMap;

use anyhow::anyhow;
use ovvc_client_api::{
    AudioDeviceState, BoxFuture, ClientError, ClientEvent, ClientResult, Frontend, NetworkOptions,
};
use ovvc_control::{PresenceStatus, SessionId, VoiceMemberState, VoiceSnapshot};
use ovvc_core::{
    Attachment, AttachmentId, AuthorId, CategoryMeta, ChannelId, ChannelKind, ChannelMeta,
    ChannelView, DirectConversation, EventId, EventPage, GuildId, GuildMeta, Invite, MemberInfo,
    MemberProfile, NotificationSettings, QuietHours, SignedEvent, SyncCursor,
};
use ovvc_ipc::{DaemonStatusDto, PolicyView};
use ovvc_media::VoiceAudioStats;
use tokio::sync::broadcast;

use crate::{Client, PeerId};

impl Frontend for Client {
    fn author_id(&self) -> AuthorId {
        Client::author_id(self)
    }

    fn daemon_status(&self) -> ClientResult<DaemonStatusDto> {
        // The in-process client has no daemon, but frontends still want a
        // version to show. Report this process's facade version.
        Ok(DaemonStatusDto {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data_dir: String::new(),
            socket: String::new(),
            started_at: 0,
            uptime_secs: 0,
            author_id: Client::author_id(self),
            connected_guilds: Vec::new(),
            // An in-process client has no daemon log; the daemon-backed
            // `Status` reply carries the real path.
            log_path: String::new(),
        })
    }

    fn list_guilds(&self) -> ClientResult<Vec<GuildMeta>> {
        Client::list_guilds(self)
    }

    fn find_guild(&self, needle: &str) -> ClientResult<GuildMeta> {
        Client::find_guild(self, needle)
    }

    fn create_guild(&self, name: &str) -> ClientResult<GuildMeta> {
        Client::create_guild(self, name)
    }

    fn create_channel(&self, guild_id: GuildId, name: &str) -> ClientResult<ChannelMeta> {
        Client::create_channel(self, guild_id, name)
    }

    fn create_channel_in(
        &self,
        guild_id: GuildId,
        name: &str,
        kind: ChannelKind,
        parent: Option<ChannelId>,
    ) -> ClientResult<ChannelMeta> {
        Client::create_channel_in(self, guild_id, name, kind, parent)
    }

    fn create_category(&self, guild_id: GuildId, name: &str) -> ClientResult<CategoryMeta> {
        Client::create_category(self, guild_id, name)
    }

    fn rename_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        name: &str,
    ) -> ClientResult<()> {
        Client::rename_channel(self, guild_id, channel_id, name)
    }

    fn move_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
    ) -> ClientResult<()> {
        Client::move_channel(self, guild_id, channel_id, parent)
    }

    fn list_categories(&self, guild_id: GuildId) -> ClientResult<Vec<CategoryMeta>> {
        Client::list_categories(self, guild_id)
    }

    fn list_channel_views(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelView>> {
        Client::list_channel_views(self, guild_id)
    }

    fn search(
        &self,
        guild_id: GuildId,
        query: &str,
        limit: usize,
    ) -> ClientResult<Vec<ovvc_ipc::SearchHit>> {
        Ok(Client::search(self, guild_id, query, limit)?
            .into_iter()
            .filter_map(|hit| {
                let channel_id = hit.event.body.channel_id?;
                Some(ovvc_ipc::SearchHit {
                    guild_id,
                    channel_id,
                    event: hit.event,
                    body: hit.body,
                })
            })
            .collect())
    }

    fn control_join(
        &self,
        guild_id: GuildId,
        session_id: SessionId,
        display_name: &str,
    ) -> ClientResult<()> {
        // The in-process client has no control session: presence is owned by
        // the daemon's `ControlHub`, and pretending to publish it here would
        // report a state no peer ever receives.
        let _ = (guild_id, session_id, display_name);
        Err(ClientError::Network(anyhow!(
            "control sessions need a daemon; attach through ovvc-remote"
        )))
    }

    fn set_presence(&self, guild_id: GuildId, status: PresenceStatus) -> ClientResult<()> {
        // The in-process client has no control session: presence is owned by
        // the daemon's `ControlHub`, and pretending to publish it here would
        // report a state no peer ever receives.
        let _ = (guild_id, status);
        Err(ClientError::Network(anyhow!(
            "presence needs a daemon control session; attach through ovvc-remote"
        )))
    }

    fn voice_join(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) -> ClientResult<VoiceSnapshot> {
        let _ = (guild_id, channel_id, muted, deafened, push_to_talk);
        Err(ClientError::Network(anyhow!(
            "voice calls need a daemon control session; attach through ovvc-remote"
        )))
    }

    fn voice_leave(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceSnapshot>> {
        let _ = (guild_id, channel_id);
        Err(ClientError::Network(anyhow!(
            "voice calls need a daemon control session; attach through ovvc-remote"
        )))
    }

    fn set_voice_state(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        state: VoiceMemberState,
    ) -> ClientResult<VoiceSnapshot> {
        let _ = (guild_id, channel_id, state);
        Err(ClientError::Network(anyhow!(
            "voice calls need a daemon control session; attach through ovvc-remote"
        )))
    }

    fn set_push_to_talk_held(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        held: bool,
    ) -> ClientResult<()> {
        let _ = (guild_id, channel_id, held);
        Err(ClientError::Network(anyhow!(
            "voice calls need a daemon control session; attach through ovvc-remote"
        )))
    }

    fn voice_snapshot(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceSnapshot>> {
        let _ = (guild_id, channel_id);
        Err(ClientError::Network(anyhow!(
            "voice calls need a daemon control session; attach through ovvc-remote"
        )))
    }

    fn voice_audio(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceAudioStats>> {
        let _ = (guild_id, channel_id);
        Err(ClientError::Network(anyhow!(
            "call audio needs the daemon's audio service; attach through ovvc-remote"
        )))
    }

    fn start_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        source: ovvc_ipc::VideoSourceKind,
    ) -> ClientResult<()> {
        let _ = (guild_id, channel_id, source);
        Err(ClientError::Network(anyhow!(
            "video capture needs the daemon's video service; attach through ovvc-remote"
        )))
    }

    fn stop_video(&self, guild_id: GuildId, channel_id: ChannelId) -> ClientResult<()> {
        let _ = (guild_id, channel_id);
        Err(ClientError::Network(anyhow!(
            "video capture needs the daemon's video service; attach through ovvc-remote"
        )))
    }

    fn policy(&self, guild_id: GuildId) -> ClientResult<PolicyView> {
        let _ = guild_id;
        Err(ClientError::Network(anyhow!(
            "the guild policy read model needs the daemon's configuration; attach through ovvc-remote"
        )))
    }

    fn notification_settings(&self) -> ClientResult<NotificationSettings> {
        Ok(Client::notification_settings(self))
    }

    fn set_desktop_notifications(&self, enabled: bool) -> ClientResult<()> {
        Client::set_desktop_notifications(self, enabled);
        Ok(())
    }

    fn set_do_not_disturb(&self, enabled: bool) -> ClientResult<()> {
        Client::set_do_not_disturb(self, enabled);
        Ok(())
    }

    fn set_quiet_hours(&self, quiet_hours: Option<QuietHours>) -> ClientResult<()> {
        Client::set_quiet_hours(self, quiet_hours);
        Ok(())
    }

    fn set_channel_muted(&self, channel_id: ChannelId, muted: bool) -> ClientResult<()> {
        Client::set_channel_muted(self, channel_id, muted);
        Ok(())
    }

    fn set_guild_muted(&self, guild_id: GuildId, muted: bool) -> ClientResult<()> {
        Client::set_guild_muted(self, guild_id, muted);
        Ok(())
    }

    fn list_channels(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelMeta>> {
        Client::list_channels(self, guild_id)
    }

    fn find_channel(&self, guild_id: GuildId, needle: &str) -> ClientResult<ChannelMeta> {
        Client::find_channel(self, guild_id, needle)
    }

    fn default_channel(&self, guild_id: GuildId) -> ClientResult<ChannelMeta> {
        Client::default_channel(self, guild_id)
    }

    fn list_members(&self, guild_id: GuildId) -> ClientResult<Vec<MemberInfo>> {
        Client::list_members(self, guild_id)
    }

    fn get_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<ChannelMeta>> {
        Client::get_channel(self, guild_id, channel_id)
    }

    fn get_member(&self, guild_id: GuildId, author: AuthorId) -> ClientResult<Option<MemberInfo>> {
        Client::get_member(self, guild_id, author)
    }

    fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> ClientResult<()> {
        Client::set_display_name(self, guild_id, display_name)
    }

    fn set_profile(
        &self,
        guild_id: GuildId,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
    ) -> ClientResult<SignedEvent> {
        Client::set_profile(self, guild_id, about, pronouns, links, avatar)
    }

    fn member_profile(&self, guild_id: GuildId, author: AuthorId) -> ClientResult<MemberProfile> {
        Client::member_profile(self, guild_id, author)
    }

    fn direct_peer(&self, guild_id: GuildId) -> ClientResult<Option<AuthorId>> {
        Client::direct_peer(self, guild_id)
    }

    fn list_direct_messages(&self) -> ClientResult<Vec<DirectConversation>> {
        Client::list_direct_messages(self)
    }

    fn open_direct_message(&self, context: GuildId, peer: AuthorId) -> ClientResult<GuildMeta> {
        // The direct client only has an async open (it dials the peer). As with
        // blob fetches, a synchronous frontend has to supply the runtime.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => tokio::task::block_in_place(|| {
                handle.block_on(Client::open_direct_message(self, context, peer))
            }),
            Err(_) => Err(ClientError::Network(anyhow!(
                "opening a direct message needs an async runtime to drive the local node"
            ))),
        }
    }

    fn send_friend_request(&self, guild_id: GuildId, peer: AuthorId) -> ClientResult<SignedEvent> {
        Client::send_friend_request(self, guild_id, peer)
    }

    fn respond_friend_request(
        &self,
        guild_id: GuildId,
        peer: AuthorId,
        accepted: bool,
    ) -> ClientResult<SignedEvent> {
        Client::respond_friend_request(self, guild_id, peer, accepted)
    }

    fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> ClientResult<Vec<SignedEvent>> {
        Client::history(self, guild_id, channel_id, limit)
    }

    fn history_before(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> ClientResult<EventPage> {
        Client::history_before(self, guild_id, channel_id, cursor, limit)
    }

    fn mark_read(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    ) -> ClientResult<()> {
        Client::mark_read(self, guild_id, channel_id, event_id).map(|_| ())
    }

    fn unread_counts(&self, guild_id: GuildId) -> ClientResult<HashMap<ChannelId, usize>> {
        Client::unread_counts(self, guild_id)
    }

    fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> ClientResult<SignedEvent> {
        Client::post_message_full(self, guild_id, channel_id, body, reply_to, mentions)
    }

    fn post_message_rich(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
    ) -> ClientResult<SignedEvent> {
        Client::post_message_rich(
            self,
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
            attachments,
        )
    }

    fn edit_message(
        &self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
    ) -> ClientResult<SignedEvent> {
        Client::edit_message(self, guild_id, target, body)
    }

    fn delete_message(&self, guild_id: GuildId, target: EventId) -> ClientResult<SignedEvent> {
        Client::delete_message(self, guild_id, target)
    }

    fn add_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> ClientResult<SignedEvent> {
        Client::add_reaction(self, guild_id, target, emoji)
    }

    fn remove_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> ClientResult<SignedEvent> {
        Client::remove_reaction(self, guild_id, target, emoji)
    }

    fn put_blob(&self, bytes: &[u8]) -> ClientResult<AttachmentId> {
        Client::put_blob(self, bytes)
    }

    fn get_blob(&self, id: AttachmentId) -> ClientResult<Option<Vec<u8>>> {
        Client::get_blob(self, id)
    }

    fn has_blob(&self, id: AttachmentId) -> ClientResult<bool> {
        Client::has_blob(self, id)
    }

    fn fetch_blob(&self, guild_id: GuildId, id: AttachmentId) -> ClientResult<Vec<u8>> {
        // The direct client only has an async fetch. A frontend using it from
        // synchronous code has to provide the runtime to drive it, so the
        // blocking wrapper is best effort rather than pretending to be free.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => tokio::task::block_in_place(|| {
                handle.block_on(Client::fetch_blob(self, guild_id, id))
            }),
            Err(_) => Err(ClientError::Network(anyhow!(
                "a blob fetch needs an async runtime to drive the local node"
            ))),
        }
    }

    fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> ClientResult<Invite> {
        Client::create_invite(self, guild_id, peers, expires_in_secs)
    }

    fn peer_id(&self, guild_id: GuildId) -> Option<PeerId> {
        Client::peer_id(self, guild_id)
    }

    fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        Client::subscribe(self)
    }

    fn connect<'a>(
        &'a self,
        guild_id: GuildId,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<()>> {
        Box::pin(Client::connect(self, guild_id, options))
    }

    fn join_guild<'a>(
        &'a self,
        invite: &'a Invite,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<GuildMeta>> {
        Box::pin(Client::join_guild(self, invite, options))
    }

    fn disconnect(&self, guild_id: GuildId) {
        Client::disconnect(self, guild_id);
    }

    /// An in-process client has no daemon audio service, so there is no
    /// device backend to enumerate. The system default is the honest answer,
    /// and the terminal widget tests only need a well-formed reply.
    fn audio_devices(&self) -> ClientResult<AudioDeviceState> {
        Ok(AudioDeviceState {
            devices: Vec::new(),
            capture_device: "default".to_string(),
            playback_device: "default".to_string(),
        })
    }

    fn set_audio_devices(
        &self,
        capture_device: &str,
        playback_device: &str,
    ) -> ClientResult<AudioDeviceState> {
        Ok(AudioDeviceState {
            devices: Vec::new(),
            capture_device: capture_device.to_string(),
            playback_device: playback_device.to_string(),
        })
    }
}
