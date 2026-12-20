//! The IPC operation dispatcher, split out of the daemon module.

use super::*;

impl Daemon {
    pub async fn dispatch(&self, op: Op) -> Result<Reply, IpcError> {
        match op {
            Op::Identity => Ok(self.identity_reply()),
            Op::Status => Ok(Reply::Status(self.status())),
            Op::ListGuilds => Ok(Reply::Guilds(self.client.list_guilds().map_err(to_ipc)?)),
            Op::GetGuild { guild_id } => Ok(Reply::Guild(
                self.client.get_guild(guild_id).map_err(to_ipc)?,
            )),
            Op::CreateGuild { name } => Ok(Reply::GuildCreated(
                self.client.create_guild(&name).map_err(to_ipc)?,
            )),
            Op::ListChannels { guild_id } => Ok(Reply::Channels(
                self.client.list_channels(guild_id).map_err(to_ipc)?,
            )),
            Op::CreateChannel { guild_id, name } => Ok(Reply::Channel(
                self.client
                    .create_channel(guild_id, &name)
                    .map_err(to_ipc)?,
            )),
            Op::CreateChannelIn {
                guild_id,
                name,
                kind,
                parent,
            } => Ok(Reply::Channel(
                self.client
                    .create_channel_in(guild_id, &name, kind, parent)
                    .map_err(to_ipc)?,
            )),
            Op::CreateCategory { guild_id, name } => Ok(Reply::Category(
                self.client
                    .create_category(guild_id, &name)
                    .map_err(to_ipc)?,
            )),
            Op::RenameChannel {
                guild_id,
                channel_id,
                name,
            } => {
                self.client
                    .rename_channel(guild_id, channel_id, &name)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::MoveChannel {
                guild_id,
                channel_id,
                parent,
            } => {
                self.client
                    .move_channel(guild_id, channel_id, parent)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::ChannelTree { guild_id } => Ok(Reply::ChannelTree(ChannelTreeDto {
                categories: self.client.list_categories(guild_id).map_err(to_ipc)?,
                channels: self.client.list_channel_views(guild_id).map_err(to_ipc)?,
            })),
            Op::NotificationSettings => {
                Ok(Reply::NotificationSettings(self.notification_settings()))
            }
            Op::SetDesktopNotifications { enabled } => {
                self.update_notification_settings(|settings| settings.desktop = enabled)?;
                Ok(Reply::Unit)
            }
            Op::SetDoNotDisturb { enabled } => {
                self.update_notification_settings(|settings| settings.dnd = enabled)?;
                Ok(Reply::Unit)
            }
            Op::SetQuietHours { quiet_hours } => {
                self.update_notification_settings(|settings| settings.quiet_hours = quiet_hours)?;
                Ok(Reply::Unit)
            }
            Op::SetChannelMuted { channel_id, muted } => {
                self.update_notification_settings(|settings| {
                    toggle_id(&mut settings.muted_channels, channel_id, muted);
                })?;
                Ok(Reply::Unit)
            }
            Op::SetGuildMuted { guild_id, muted } => {
                self.update_notification_settings(|settings| {
                    toggle_id(&mut settings.muted_guilds, guild_id, muted);
                })?;
                Ok(Reply::Unit)
            }
            Op::ListMembers { guild_id } => Ok(Reply::Members(
                self.client.list_members(guild_id).map_err(to_ipc)?,
            )),
            Op::SetDisplayName {
                guild_id,
                display_name,
            } => {
                self.client
                    .set_display_name(guild_id, &display_name)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::SetProfile {
                guild_id,
                about,
                pronouns,
                links,
                avatar,
            } => Ok(Reply::Event(
                self.client
                    .set_profile(guild_id, &about, &pronouns, &links, avatar)
                    .map_err(to_ipc)?,
            )),
            Op::GetMember { guild_id, author } => Ok(Reply::Member(
                self.client
                    .member_profile(guild_id, author)
                    .map_err(to_ipc)?,
            )),
            Op::OpenDirectMessage { context, peer } => {
                self.dm_privacy_check(Some(context), peer)?;
                let guild = self
                    .client
                    .open_direct_message(context, peer)
                    .await
                    .map_err(to_ipc)?;
                // The client started the DM node with the addresses it knew
                // in the context guild. Remember the guild as online so a
                // daemon restart resumes it on the default bind; mDNS and the
                // guild's DHT record are how it finds the peer again.
                let guild_id = guild.id;
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                self.mark_session_online(guild_id);
                self.remember_online(SavedNetwork::new(
                    guild_id,
                    true,
                    &NetworkOptionsDto::default(),
                ));
                Ok(Reply::GuildCreated(guild))
            }
            Op::ListDirectMessages => Ok(Reply::DirectMessages(
                self.client.list_direct_messages().map_err(to_ipc)?,
            )),
            Op::DeleteGuild { guild_id } => {
                self.stop_guild_calls(guild_id).await;
                let result = self.client.delete_guild(guild_id);
                // Cleanup is unconditional: a store failure after the log was
                // removed must not leave a live node or saved online intent.
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                self.forget_guild(guild_id);
                self.mark_session_offline(guild_id);
                result.map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::LeaveGuild { guild_id } => {
                self.stop_guild_calls(guild_id).await;
                self.client.leave_guild(guild_id).map_err(to_ipc)?;
                self.client.disconnect(guild_id);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                // A guild that was left must not be dialled again on the next
                // start just because it was online when the person left it,
                // nor by a resume that is still running right now.
                self.forget_guild(guild_id);
                self.mark_session_offline(guild_id);
                Ok(Reply::Unit)
            }
            Op::AdoptRoster { guild_id } => {
                // The store enforces founder-only and idempotency, so its
                // error is the useful one: "only the founder ... may adopt" or
                // "commune ... not found". Mapping it through `to_ipc` keeps
                // both the text and the taxonomy class.
                let event = self.client.adopt_roster(guild_id).map_err(to_ipc)?;
                Ok(Reply::OptionalEvent(event))
            }
            Op::EventsAfter {
                guild_id,
                cursor,
                limit,
            } => Ok(Reply::HistoryPage(
                self.client
                    .events_since(guild_id, cursor, limit.min(MAX_PAGE))
                    .map_err(to_ipc)?,
            )),
            Op::ChannelEventsAfter {
                guild_id,
                channel_id,
                cursor,
                limit,
            } => Ok(Reply::HistoryPage(
                self.client
                    .channel_events_after(guild_id, channel_id, cursor, limit.min(MAX_PAGE))
                    .map_err(to_ipc)?,
            )),
            Op::ReadCursor {
                guild_id,
                channel_id,
            } => {
                let author = self.client.author_id();
                Ok(Reply::ReadCursor {
                    cursor: self
                        .client
                        .read_cursor(guild_id, channel_id, author)
                        .map_err(to_ipc)?,
                })
            }
            Op::Permissions {
                guild_id,
                channel_id,
            } => Ok(Reply::Permissions {
                bits: self
                    .client
                    .permissions(guild_id, channel_id)
                    .map_err(to_ipc)?,
            }),
            Op::CreateThread {
                guild_id,
                name,
                parent_message,
            } => Ok(Reply::Channel(
                self.client
                    .create_thread(guild_id, &name, parent_message)
                    .map_err(to_ipc)?,
            )),
            Op::ListThreads {
                guild_id,
                parent_channel,
                parent_message,
            } => Ok(Reply::Threads(
                self.client
                    .list_threads(guild_id, parent_channel, parent_message)
                    .map_err(to_ipc)?,
            )),
            Op::RoleWrite { guild_id, write } => {
                // The client/store path signs as the local identity and runs
                // the ordinary local gate, so a refusal is the gate's classed
                // error and nothing is partially applied. A clear answers
                // `Unit`; every other variant returns the event it wrote.
                let clears = matches!(&write, ovvc_ipc::RoleWrite::OverrideClear { .. });
                let event = self.client.role_write(guild_id, write).map_err(to_ipc)?;
                match (clears, event) {
                    (false, Some(event)) => Ok(Reply::Event(event)),
                    _ => Ok(Reply::Unit),
                }
            }
            Op::Moderation { guild_id, action } => Ok(Reply::Event(
                self.client.moderation(guild_id, action).map_err(to_ipc)?,
            )),
            Op::ModerationState { guild_id } => Ok(Reply::ModerationState(
                self.client.moderation_state(guild_id).map_err(to_ipc)?,
            )),
            Op::EmojiWrite { guild_id, write } => Ok(Reply::Event(
                self.client.emoji_write(guild_id, write).map_err(to_ipc)?,
            )),
            Op::EmojiList { guild_id } => Ok(Reply::Emojis(
                self.client.list_emojis(guild_id).map_err(to_ipc)?,
            )),
            Op::GetVideoOptions => Ok(Reply::VideoOptions(self.video_options())),
            Op::SetVideoOptions { options } => self
                .set_video_options(options)
                .await
                .map(Reply::VideoOptions)
                .map_err(IpcError::invalid),
            Op::GetVideoStatus {
                guild_id,
                channel_id,
            } => Ok(Reply::VideoStatus(
                self.video_status
                    .lock()
                    .expect("video status mutex poisoned")
                    .get(&(guild_id, channel_id))
                    .cloned(),
            )),
            Op::ListFriends => Ok(Reply::Friends(self.friend_entries())),
            Op::GetSocialSettings => Ok(Reply::SocialSettings(self.social_settings())),
            Op::SetSocialSettings { settings } => {
                self.set_social_settings(settings)?;
                Ok(Reply::SocialSettings(self.social_settings()))
            }
            Op::SendFriendRequest { guild_id, peer } => {
                let event = self
                    .client
                    .send_friend_request(guild_id, peer)
                    .map_err(to_ipc)?;
                self.emit_friends_if_changed(self.apply_social_event(&event));
                Ok(Reply::Event(event))
            }
            Op::RespondFriendRequest {
                guild_id,
                peer,
                accepted,
            } => {
                let event = self
                    .client
                    .respond_friend_request(guild_id, peer, accepted)
                    .map_err(to_ipc)?;
                self.emit_friends_if_changed(self.apply_social_event(&event));
                Ok(Reply::Event(event))
            }
            Op::BlockPeer { peer } => {
                self.set_peer_blocked(peer, true)?;
                Ok(Reply::Friends(self.friend_entries()))
            }
            Op::UnblockPeer { peer } => {
                self.set_peer_blocked(peer, false)?;
                Ok(Reply::Friends(self.friend_entries()))
            }
            Op::History {
                guild_id,
                channel_id,
                limit,
            } => Ok(Reply::Events(
                self.client
                    .history(guild_id, channel_id, limit.min(MAX_PAGE))
                    .map_err(to_ipc)?,
            )),
            Op::HistoryBefore {
                guild_id,
                channel_id,
                cursor,
                limit,
            } => Ok(Reply::HistoryPage(
                self.client
                    .history_before(guild_id, channel_id, cursor, limit.min(MAX_PAGE))
                    .map_err(to_ipc)?,
            )),
            Op::GetEvent { guild_id, event_id } => Ok(Reply::OptionalEvent(
                self.client.get_event(guild_id, event_id).map_err(to_ipc)?,
            )),
            Op::PostMessage {
                guild_id,
                channel_id,
                body,
            } => {
                // A slash command is resolved by the plugin hook. A plugin can
                // only ask for a reaction, and a plain post has no message to
                // react to, so an active plugin command here is an error. It
                // never posts text on a plugin's behalf.
                match self
                    .resolve_plugin_command(guild_id, channel_id, &body)
                    .await?
                {
                    CommandAction::Pass(body) => Ok(Reply::Event(
                        self.client
                            .post_message(guild_id, channel_id, &body)
                            .map_err(to_ipc)?,
                    )),
                    CommandAction::React(_) => Err(IpcError::invalid(
                        "plugin commands can only react; reply to a message to let one react",
                    )),
                }
            }
            Op::PostMessageFull {
                guild_id,
                channel_id,
                body,
                reply_to,
                mentions,
            } => match self
                .resolve_plugin_command(guild_id, channel_id, &body)
                .await?
            {
                CommandAction::Pass(body) => Ok(Reply::Event(
                    self.client
                        .post_message_full(guild_id, channel_id, &body, reply_to, &mentions)
                        .map_err(to_ipc)?,
                )),
                CommandAction::React(emoji) => {
                    let target = reply_to.ok_or_else(|| {
                        IpcError::invalid(
                            "plugin commands can only react; reply to a message to let one react",
                        )
                    })?;
                    // The existing reaction path signs as the local identity,
                    // which is the invoking user, and applies its own checks.
                    Ok(Reply::Event(
                        self.client
                            .add_reaction(guild_id, target, &emoji)
                            .map_err(to_ipc)?,
                    ))
                }
            },
            Op::PostMessageRich {
                guild_id,
                channel_id,
                body,
                reply_to,
                mentions,
                attachments,
            } => match self
                .resolve_plugin_command(guild_id, channel_id, &body)
                .await?
            {
                CommandAction::Pass(body) => Ok(Reply::Event(
                    self.client
                        .post_message_rich(
                            guild_id,
                            channel_id,
                            &body,
                            reply_to,
                            &mentions,
                            &attachments,
                        )
                        .map_err(to_ipc)?,
                )),
                CommandAction::React(emoji) => {
                    let target = reply_to.ok_or_else(|| {
                        IpcError::invalid(
                            "plugin commands can only react; reply to a message to let one react",
                        )
                    })?;
                    Ok(Reply::Event(
                        self.client
                            .add_reaction(guild_id, target, &emoji)
                            .map_err(to_ipc)?,
                    ))
                }
            },
            Op::PutBlob { bytes } => {
                Ok(Reply::BlobId(self.client.put_blob(&bytes).map_err(to_ipc)?))
            }
            Op::GetBlob { hash } => Ok(Reply::Blob(self.client.get_blob(hash).map_err(to_ipc)?)),
            Op::HasBlob { hash } => Ok(Reply::Bool(self.client.has_blob(hash).map_err(to_ipc)?)),
            Op::FetchBlob { guild_id, hash } => Ok(Reply::Blob(Some(
                self.client
                    .fetch_blob(guild_id, hash)
                    .await
                    .map_err(to_ipc)?,
            ))),
            Op::EditMessage {
                guild_id,
                target,
                body,
            } => Ok(Reply::Event(
                self.client
                    .edit_message(guild_id, target, &body)
                    .map_err(to_ipc)?,
            )),
            Op::DeleteMessage { guild_id, target } => Ok(Reply::Event(
                self.client
                    .delete_message(guild_id, target)
                    .map_err(to_ipc)?,
            )),
            Op::AddReaction {
                guild_id,
                target,
                emoji,
            } => Ok(Reply::Event(
                self.client
                    .add_reaction(guild_id, target, &emoji)
                    .map_err(to_ipc)?,
            )),
            Op::RemoveReaction {
                guild_id,
                target,
                emoji,
            } => Ok(Reply::Event(
                self.client
                    .remove_reaction(guild_id, target, &emoji)
                    .map_err(to_ipc)?,
            )),
            Op::MarkRead {
                guild_id,
                channel_id,
                event_id,
            } => Ok(Reply::Event(
                self.client
                    .mark_read(guild_id, channel_id, event_id)
                    .map_err(to_ipc)?,
            )),
            Op::UnreadCounts { guild_id } => Ok(Reply::Unread(
                self.client.unread_counts(guild_id).map_err(to_ipc)?,
            )),
            Op::Search {
                guild_id,
                query,
                limit,
            } => {
                let page = self
                    .client
                    .search_page_with_scan(guild_id, &query, limit, SEARCH_INTERACTIVE_SCAN)
                    .map_err(to_ipc)?;
                Ok(Reply::SearchPage {
                    hits: page
                        .hits
                        .into_iter()
                        .filter_map(|hit| search_hit(guild_id, hit))
                        .collect(),
                    more: page.more,
                })
            }
            Op::CreateInvite {
                guild_id,
                peers,
                expires_in_secs,
            } => {
                // An invite with no address cannot be dialled by anyone, so
                // minting one only hands the user a dead code. Refuse here as
                // well as in the GUI, because the CLI talks to this op too.
                let dialable: Vec<String> = peers
                    .into_iter()
                    .filter(|address| {
                        !address.contains("/ip4/0.0.0.0/") && !address.contains("/ip6/::/")
                    })
                    .collect();
                if dialable.is_empty() {
                    return Err(IpcError::invalid(
                        "an invite needs at least one dialable address; go online first",
                    ));
                }
                Ok(Reply::Invite(
                    self.client
                        .create_invite(guild_id, dialable, expires_in_secs)
                        .map_err(to_ipc)?,
                ))
            }
            Op::JoinGuild { invite, options } => {
                let invite = Invite::decode(&invite).map_err(IpcError::from)?;
                // The invite's addresses are appended to `options` by the
                // client for this call only; save the union so a restart can
                // dial the inviter again without a fresh code.
                let mut intent = SavedNetwork::new(invite.body.guild_id, true, &options);
                for address in &invite.body.addresses {
                    if !intent.dial.contains(address) {
                        intent.dial.push(address.clone());
                    }
                }
                let listen = options.listen.clone();
                let options = network_options(options)?;
                let guild = self
                    .client
                    .join_guild(&invite, options)
                    .await
                    .map_err(to_ipc)?;
                let guild_id = guild.id;
                self.warn_if_firewall_blocks(Some(guild_id), &listen);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                self.mark_session_online(guild_id);
                self.remember_online(intent);
                Ok(Reply::Guild(Some(guild)))
            }
            Op::Connect { guild_id, options } => {
                let intent = SavedNetwork::new(guild_id, true, &options);
                let listen = options.listen.clone();
                let options = network_options(options)?;
                self.client
                    .connect(guild_id, options)
                    .await
                    .map_err(to_ipc)?;
                self.warn_if_firewall_blocks(Some(guild_id), &listen);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                self.mark_session_online(guild_id);
                self.remember_online(intent);
                Ok(Reply::Unit)
            }
            Op::Disconnect { guild_id } => {
                self.stop_guild_calls(guild_id).await;
                self.client.disconnect(guild_id);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                // The saved intent stays (the next start rejoins), but resume
                // must not put this guild back up during this session.
                self.mark_session_offline(guild_id);
                Ok(Reply::Unit)
            }
            Op::ConnectionState { guild_id } => {
                Ok(Reply::Connection(self.connection_state(guild_id)))
            }
            Op::Lookup { guild_id, author } => {
                self.client.lookup(guild_id, author).map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::SetTyping {
                guild_id,
                channel_id,
                typing,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.set_typing(
                        guild_id,
                        SessionId::for_guild(guild_id),
                        &members,
                        channel_id,
                        typing,
                        now_ms(),
                    )
                    .map_err(control_error)?
                };
                self.broadcast_outcome(outcome).await;
                Ok(Reply::Unit)
            }
            Op::SetPresence { guild_id, status } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.set_presence(
                        guild_id,
                        SessionId::for_guild(guild_id),
                        &members,
                        status,
                        now_ms(),
                    )
                    .map_err(control_error)?
                };
                self.broadcast_outcome(outcome).await;
                Ok(Reply::Unit)
            }
            Op::ControlSnapshot {
                guild_id,
                session_id,
            } => {
                let members = self.members(guild_id);
                let mut hub = self.control.lock().await;
                Ok(Reply::Control(hub.snapshot(
                    guild_id,
                    session_id,
                    &members,
                    now_ms(),
                )))
            }
            Op::ControlJoin {
                guild_id,
                session_id,
                display_name,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.join(guild_id, session_id, &members, &display_name, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = outcome.snapshot.clone();
                self.broadcast_outcome(outcome).await;
                Ok(Reply::Control(snapshot))
            }
            Op::ControlLeave {
                guild_id,
                session_id,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.leave(guild_id, session_id, &members, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = outcome.snapshot.clone();
                self.broadcast_outcome(outcome).await;
                Ok(Reply::Control(snapshot))
            }
            Op::VoiceJoin {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
            } => self
                .join_voice_call(guild_id, channel_id, muted, deafened, push_to_talk)
                .await
                .map(Reply::Voice),
            Op::StartDmCall { guild_id } => {
                if let Some(peer) = self.client.direct_peer(guild_id).map_err(to_ipc)? {
                    self.dm_privacy_check(None, peer)?;
                }
                let channel_id = self.ensure_dm_call_channel(guild_id)?;
                let snapshot = self
                    .join_voice_call(guild_id, channel_id, false, false, false)
                    .await?
                    .ok_or_else(|| {
                        IpcError::unsupported("the direct call produced no snapshot".to_string())
                    })?;
                Ok(Reply::DmCall {
                    channel_id,
                    snapshot,
                })
            }
            Op::VoiceLeave {
                guild_id,
                channel_id,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.voice_leave(guild_id, channel_id, &members, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = voice_call(&outcome.snapshot, channel_id);
                self.broadcast_outcome(outcome).await;
                self.stop_call(guild_id, channel_id).await;
                Ok(Reply::Voice(snapshot))
            }
            Op::SetVoiceState {
                guild_id,
                channel_id,
                muted,
                deafened,
                push_to_talk,
                speaking,
                video,
                screen_share,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                let members = self.members(guild_id);
                let state = ovvc_control::VoiceMemberState {
                    muted,
                    deafened,
                    push_to_talk,
                    speaking,
                    video,
                    screen_share,
                };
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.set_voice_state(guild_id, channel_id, &members, state, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = voice_call(&outcome.snapshot, channel_id);
                self.broadcast_outcome(outcome).await;
                self.set_audio_state(guild_id, channel_id, muted, deafened, push_to_talk)
                    .await;
                Ok(Reply::Voice(snapshot))
            }
            Op::SetPushToTalkHeld {
                guild_id,
                channel_id,
                held,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_push_to_talk_held(guild_id, channel_id, held).await;
                Ok(Reply::Unit)
            }
            Op::SetPushToMuteHeld {
                guild_id,
                channel_id,
                held,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_push_to_mute_held(guild_id, channel_id, held).await;
                Ok(Reply::Unit)
            }
            Op::SetOutputVolume {
                guild_id,
                channel_id,
                volume_percent,
            } => {
                if volume_percent > 200 {
                    return Err(IpcError::invalid("output volume must be 0-200%"));
                }
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_output_volume(guild_id, channel_id, volume_percent)
                    .await;
                Ok(Reply::Unit)
            }
            Op::SetUserVolume {
                guild_id,
                channel_id,
                author,
                volume_percent,
            } => {
                if volume_percent > 200 {
                    return Err(IpcError::invalid("user volume must be 0-200%"));
                }
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_user_volume(guild_id, channel_id, author, volume_percent)
                    .await;
                Ok(Reply::Unit)
            }
            Op::SetMicTest {
                guild_id,
                channel_id,
                enabled,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.set_mic_test(guild_id, channel_id, enabled).await;
                Ok(Reply::Unit)
            }
            Op::GetVoiceInput => Ok(Reply::VoiceInput(self.voice_input_settings())),
            Op::SetVoiceInput { settings } => {
                settings.validate().map_err(IpcError::invalid)?;
                self.set_voice_input(&settings).await?;
                Ok(Reply::VoiceInput(settings))
            }
            Op::VoiceSnapshot {
                guild_id,
                channel_id,
            } => {
                // A text channel never carries a call; report that rather than
                // creating a session for it.
                if !self.is_voice_channel(guild_id, channel_id).unwrap_or(false) {
                    return Ok(Reply::Voice(None));
                }
                let members = self.members(guild_id);
                let snapshot = {
                    let mut hub = self.control.lock().await;
                    hub.voice_snapshot(guild_id, channel_id, &members, now_ms())
                };
                Ok(Reply::Voice(voice_call(&snapshot, channel_id)))
            }
            Op::VoiceAudio {
                guild_id,
                channel_id,
            } => {
                let stats = self
                    .audio
                    .lock()
                    .await
                    .get(&(guild_id, channel_id))
                    .and_then(|call| call.last_stats.clone());
                Ok(Reply::VoiceAudio(stats))
            }
            Op::StartVideo {
                guild_id,
                channel_id,
                source,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.start_video(guild_id, channel_id, source)
                    .await
                    .map_err(IpcError::unsupported)?;
                Ok(Reply::Unit)
            }
            Op::StopVideo {
                guild_id,
                channel_id,
            } => {
                if !self.is_voice_channel(guild_id, channel_id)? {
                    return Err(IpcError::invalid("not a voice channel"));
                }
                self.stop_video(guild_id, channel_id).await;
                Ok(Reply::Unit)
            }
            Op::ShutdownDaemon => Ok(Reply::Unit),
            Op::SetLowBandwidth { enabled } => {
                self.set_low_bandwidth(enabled).await?;
                Ok(Reply::Unit)
            }
            Op::Capabilities => Ok(Reply::Capabilities(self.capabilities())),
            Op::ListAudioDevices => Ok(self.audio_devices_reply()),
            Op::SetAudioDevices {
                capture_device,
                playback_device,
            } => {
                if let Err(message) = audio_devices::validate(&capture_device, &playback_device) {
                    self.report(ErrorClass::User, None, "audio devices", message.clone());
                    return Err(IpcError::invalid(message));
                }
                let selected = AudioDevices {
                    capture: capture_device,
                    playback: playback_device,
                };
                // Persist first: a choice that cannot survive a restart must
                // not be applied to the running calls.
                if let Err(error) = audio_devices::save(&self.data_dir, &selected) {
                    let message = format!("could not save the audio devices: {error}");
                    self.report(ErrorClass::User, None, "audio devices", message.clone());
                    return Err(IpcError::invalid(message));
                }
                *self
                    .audio_devices
                    .lock()
                    .expect("audio devices mutex poisoned") = selected.clone();
                // Every live call gets the new devices. A service that has
                // already exited is ignored; its call is being torn down.
                let audio = self.audio.lock().await;
                for call in audio.values() {
                    let _ = call.handle.send(AudioCommand::SetDevices {
                        capture_device: selected.capture.clone(),
                        playback_device: selected.playback.clone(),
                    });
                }
                drop(audio);
                Ok(self.audio_devices_reply())
            }
            Op::Policy { guild_id } => {
                // A stale or invented guild id must be distinguishable from a
                // guild that is present and using the default policy.
                if self.client.get_guild(guild_id).map_err(to_ipc)?.is_none() {
                    return Err(IpcError::not_found(format!("commune {guild_id}")));
                }
                Ok(Reply::Policy(self.policy_view()))
            }
        }
    }
}
