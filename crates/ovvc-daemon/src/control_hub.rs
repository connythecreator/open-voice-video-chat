//! Per-guild control-plane state for the daemon.
//!
//! Durable state stays in the signed event log. Everything here is ephemeral:
//! if the daemon exits, the sessions vanish and peers rebuild them from fresh
//! `Join` and `Claim` frames. The hub signs its own frames with the identity it
//! already owns, applies them locally first, and hands the caller the frames
//! that still need to go out over the network.

use std::collections::HashMap;

use ovvc_control::{
    Capabilities, ControlError, ControlFrame, ControlKind, ControlSession, ControlSnapshot,
    ElectionConfig, NonceSource, PresenceStatus, Priority, ProfileSet, SessionEffect, SessionId,
    VoiceMemberState,
};
use ovvc_core::{AuthorId, ChannelId, GuildId, Identity, MediaPolicy};
use ovvc_ipc::DaemonEvent;
use ovvc_media::PeerQuality;
use ovvc_media::{MediaLimits, VoiceProfile};

pub struct HubOutcome {
    pub events: Vec<DaemonEvent>,
    pub outgoing: Vec<ControlFrame>,
    pub snapshot: ControlSnapshot,
}

/// Hard ceiling on sessions one hub keeps, independent of the expire pass.
///
/// A guild needs one session plus one per live call, so this is far above any
/// real workspace and only bounds a peer that churns session ids faster than
/// `expire` runs.
const MAX_SESSIONS: usize = 4_096;

#[derive(Debug)]
struct SessionState {
    session: ControlSession,
    nonce: NonceSource,
    /// Monotonic use counter, used to evict the least recently touched
    /// session when the map is at its cap.
    touched: u64,
}

pub struct ControlHub {
    identity: Identity,
    /// The commune media policy that every session's voice calls use. Until
    /// signed policy events land, the daemon's configuration is the
    /// provisional per-commune policy, so every peer started with the same
    /// profile derives the same call scope and hub choice.
    media_policy: MediaPolicy,
    /// The local media caps a call may not exceed.
    media_limits: MediaLimits,
    election_config: ElectionConfig,
    /// The latest measured local capacity, before the per-call member count is
    /// stamped on it. The daemon replaces this every control tick from real
    /// CPU, memory, transport and failure samples.
    local_priority: Priority,
    sessions: HashMap<(GuildId, SessionId), SessionState>,
    /// Counter behind `SessionState::touched`.
    touch: u64,
}

impl ControlHub {
    /// The shipped policy, used by tests and by a caller with no policy to
    /// apply. Production construction goes through [`with_media_policy`] so
    /// the commune scope reaches every session.
    ///
    /// [`with_media_policy`]: ControlHub::with_media_policy
    #[cfg(test)]
    pub fn new(identity: Identity) -> Self {
        Self::with_media_policy(identity, MediaPolicy::standard())
    }

    /// A hub whose calls use `media_policy` for their scope and hub choice.
    #[cfg(test)]
    pub fn with_media_policy(identity: Identity, media_policy: MediaPolicy) -> Self {
        Self::with_media_policy_and_limits(identity, media_policy, MediaLimits::default())
    }

    /// A hub whose calls also apply local [`MediaLimits`].
    pub fn with_media_policy_and_limits(
        identity: Identity,
        media_policy: MediaPolicy,
        media_limits: MediaLimits,
    ) -> Self {
        let election_config = ElectionConfig::default().with_hub_policy(&media_policy.hub);
        Self {
            identity,
            media_policy,
            media_limits,
            election_config,
            local_priority: Priority::local(),
            sessions: HashMap::new(),
            touch: 0,
        }
    }

    /// Replace the media policy and caps for new and live sessions.
    pub fn set_media_policy(
        &mut self,
        media_policy: MediaPolicy,
        media_limits: MediaLimits,
        now_ms: u64,
    ) {
        self.election_config = ElectionConfig::default().with_hub_policy(&media_policy.hub);
        for state in self.sessions.values_mut() {
            state
                .session
                .set_media_policy(media_policy.clone(), media_limits, now_ms);
        }
        self.media_policy = media_policy;
        self.media_limits = media_limits;
    }

    /// Replace the measured local capacity advertised in `Claim` and
    /// `Heartbeat` frames.
    ///
    /// The daemon samples CPU, memory, transport throughput, RTT, loss, active
    /// calls and recent failures, then hands the result here. The per-call
    /// `member_count` is stamped on a copy when a frame is signed, so one
    /// sample serves every call.
    pub fn set_local_priority(&mut self, priority: Priority) {
        self.local_priority = priority;
    }

    /// How often this hub's election expects a heartbeat.
    ///
    /// The daemon runs its heartbeat timer at this cadence rather than at the
    /// one-second control tick, so the lease margin is not eaten by unrelated
    /// tick work. It is one second by default because each beat is a request
    /// to every guild peer; the three-second lease still has three beats of
    /// margin.
    pub fn heartbeat_interval(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.election_config.heartbeat_ms.max(50))
    }

    /// The capacity sample currently advertised, without a call-size stamp.
    #[cfg(test)]
    pub fn local_priority(&self) -> Priority {
        self.local_priority
    }

    /// Evict one session when the map is at its cap.
    ///
    /// An idle session goes first, oldest first, because it rebuilds from one
    /// frame. Only when every session is busy does the least recently touched
    /// one go, which still bounds memory without ever crossing the cap.
    fn evict_to_cap(&mut self) {
        if self.sessions.len() < MAX_SESSIONS {
            return;
        }
        let now = ovvc_control::now_ms();
        let victim = self
            .sessions
            .iter()
            .filter(|(_, state)| state.session.is_idle(now))
            .min_by_key(|(_, state)| state.touched)
            .or_else(|| self.sessions.iter().min_by_key(|(_, state)| state.touched))
            .map(|(key, _)| *key);
        if let Some(key) = victim {
            self.sessions.remove(&key);
        }
    }

    fn ensure_session(
        &mut self,
        guild_id: GuildId,
        session_id: SessionId,
        members: &[AuthorId],
    ) -> &mut SessionState {
        let key = (guild_id, session_id);
        if !self.sessions.contains_key(&key) {
            self.evict_to_cap();
        }
        self.touch = self.touch.wrapping_add(1);
        let touched = self.touch;
        let media_policy = self.media_policy.clone();
        let media_limits = self.media_limits;
        let election_config = self.election_config;
        let entry = self.sessions.entry(key).or_insert_with(|| SessionState {
            session: ControlSession::with_policy_and_limits(
                guild_id,
                session_id,
                election_config,
                members.iter().copied(),
                media_policy,
                media_limits,
            ),
            nonce: NonceSource::new(),
            touched,
        });
        entry.touched = touched;
        entry.session.replace_members(members.iter().copied());
        entry
    }

    pub fn snapshot(
        &mut self,
        guild_id: GuildId,
        session_id: SessionId,
        members: &[AuthorId],
        now: u64,
    ) -> ControlSnapshot {
        self.ensure_session(guild_id, session_id, members)
            .session
            .snapshot(now)
    }

    pub fn join(
        &mut self,
        guild_id: GuildId,
        session_id: SessionId,
        members: &[AuthorId],
        display_name: &str,
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::Join {
                display_name: display_name.to_string(),
                capabilities: Capabilities::all(),
            },
        )?;
        self.apply_local(frame, members, now)
    }

    pub fn leave(
        &mut self,
        guild_id: GuildId,
        session_id: SessionId,
        members: &[AuthorId],
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let frame = self.sign(guild_id, session_id, members, ControlKind::Leave)?;
        let mut outcome = self.apply_local(frame, members, now)?;
        // A guild-level Leave also drops the author from every call in this
        // guild. The voice plane lives in per-channel sessions, so without
        // this pass a person who left the guild would linger in a call until
        // the 20 s member lease expired.
        let author = self.identity.author_id();
        let mut voice_events = self.remove_voice_author(guild_id, author, now);
        outcome.events.append(&mut voice_events);
        Ok(outcome)
    }

    /// Join the call on `channel_id`. The first member to arrive also claims
    /// the voice session, which gives the media master/backup election its
    /// candidates; later joins merge their own claim into the same outcome.
    // The call's own flags are deliberately separate arguments: the IPC op and
    // this method mirror the frame fields one for one.
    #[allow(clippy::too_many_arguments)]
    pub fn voice_join(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::VoiceJoin {
                channel_id,
                profiles: ProfileSet::OPUS,
                muted,
                deafened,
                push_to_talk,
                video: false,
                screen_share: false,
            },
        )?;
        let joined = self.apply_local(frame, members, now)?;
        // The claim is only useful if the join actually landed this identity
        // in the call; a snapshot check proves that, where a roster check
        // proved nothing.
        let local = self.identity.author_id();
        let in_call = joined.snapshot.voice.iter().any(|call| {
            call.channel_id == channel_id
                && call.members.iter().any(|member| member.author == local)
        });
        if !in_call {
            return Ok(joined);
        }
        let call_size = joined
            .snapshot
            .voice
            .first()
            .map_or(1, |call| call.members.len());
        let priority = priority_for_call(self.local_priority, call_size);
        let claim = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::Claim { priority },
        )?;
        let claimed = self.apply_local(claim, members, now)?;
        Ok(merge_outcomes(joined, claimed))
    }

    pub fn voice_leave(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::VoiceLeave { channel_id },
        )?;
        self.apply_local(frame, members, now)
    }

    /// Re-announce the local member's `VoiceJoin` for a call it is already in.
    ///
    /// A member that joined before a late guild joiner cannot know the joiner
    /// is missing its announcement, so it resends its own join when the
    /// joiner's `VoiceJoin` arrives, or when a sync request asks. The media
    /// plane treats a repeat join as a refresh of the existing member, so this
    /// is idempotent. Returns `None` when the local author is not in the call:
    /// a bystander never announces itself into a call it never joined.
    pub fn reannounce_voice_join(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        now: u64,
    ) -> Result<Option<HubOutcome>, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let local = self.identity.author_id();
        let local_member = {
            let state = self.ensure_session(guild_id, session_id, members);
            state
                .session
                .snapshot(now)
                .voice
                .into_iter()
                .find(|call| call.channel_id == channel_id)
                .and_then(|call| {
                    call.members
                        .into_iter()
                        .find(|member| member.author == local)
                })
        };
        let Some(member) = local_member else {
            return Ok(None);
        };
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::VoiceJoin {
                channel_id,
                profiles: member.profiles,
                muted: member.state.muted,
                deafened: member.state.deafened,
                push_to_talk: member.state.push_to_talk,
                video: member.state.video,
                screen_share: member.state.screen_share,
            },
        )?;
        self.apply_local(frame, members, now).map(Some)
    }

    /// Ask the members of a live call to re-announce their membership and
    /// current epoch key. The session records no state for this frame.
    pub fn voice_sync_request(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::VoiceSyncRequest { channel_id },
        )?;
        self.apply_local(frame, members, now)
    }

    /// Sign one RTC signalling frame on the channel's voice session and apply
    /// it locally, so the hub's own replay guard and membership checks see it
    /// before it goes on the wire.
    ///
    /// The caller has already built an `Rtc*` kind addressed to one peer; the
    /// session layer rejects a target that is not another guild member.
    pub fn rtc_signal(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        kind: ControlKind,
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let frame = self.sign(guild_id, session_id, members, kind)?;
        self.apply_local(frame, members, now)
    }

    /// Sign one media-key frame for the channel's voice session and apply it
    /// locally, so the hub's own replay guard and membership checks see it
    /// before it goes on the wire.
    ///
    /// The frame is broadcast to the call: every member installs the key for
    /// its author. A non-member's session accepts it without effect, and the
    /// daemon ignores a key for a call it is not in.
    pub fn publish_voice_key(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        epoch: u32,
        encapsulation_key: Vec<u8>,
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::VoiceKey {
                channel_id,
                epoch,
                encapsulation_key,
            },
        )?;
        self.apply_local(frame, members, now)
    }

    /// Sign one hybrid KEM ciphertext frame addressed to a single peer.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_voice_key_ciphertext(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        epoch: u32,
        to: AuthorId,
        ciphertext: Vec<u8>,
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::VoiceKeyCiphertext {
                channel_id,
                epoch,
                to,
                ciphertext,
            },
        )?;
        self.apply_local(frame, members, now)
    }

    /// Sign one key-confirmation frame addressed to a single peer.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_voice_key_confirm(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        epoch: u32,
        to: AuthorId,
        tag: [u8; 32],
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::VoiceKeyConfirm {
                channel_id,
                epoch,
                to,
                tag,
            },
        )?;
        self.apply_local(frame, members, now)
    }

    pub fn set_voice_state(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        state: VoiceMemberState,
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::VoiceState {
                channel_id,
                muted: state.muted,
                deafened: state.deafened,
                push_to_talk: state.push_to_talk,
                speaking: state.speaking,
                video: state.video,
                screen_share: state.screen_share,
            },
        )?;
        self.apply_local(frame, members, now)
    }

    /// The control snapshot for the channel's voice session. Its `voice` list
    /// is empty once the call is removed, which the daemon reports as `None`.
    pub fn voice_snapshot(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        now: u64,
    ) -> ControlSnapshot {
        self.snapshot(
            guild_id,
            SessionId::for_voice_channel(guild_id, channel_id),
            members,
            now,
        )
    }

    /// Remove `author` from every voice call in `guild_id` and turn the
    /// resulting media changes into frontend events.
    fn remove_voice_author(
        &mut self,
        guild_id: GuildId,
        author: AuthorId,
        now: u64,
    ) -> Vec<DaemonEvent> {
        let identity = self.identity.clone();
        let keys: Vec<(GuildId, SessionId)> = self
            .sessions
            .keys()
            .copied()
            .filter(|(session_guild, _)| *session_guild == guild_id)
            .collect();
        let mut events = Vec::new();
        for key in keys {
            let state = self
                .sessions
                .get_mut(&key)
                .expect("session key came from this map");
            let effects = state.session.remove_voice_author(author, now);
            if effects.is_empty() {
                continue;
            }
            let (mut produced, _) = effects_for(&identity, state, key.0, key.1, effects, now);
            events.append(&mut produced);
        }
        events
    }

    pub fn set_presence(
        &mut self,
        guild_id: GuildId,
        session_id: SessionId,
        members: &[AuthorId],
        status: PresenceStatus,
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        // Presence is refreshed by every later frame; a deadline keeps a
        // crashed frontend from looking online forever.
        let until_ms = if status == PresenceStatus::Offline {
            0
        } else {
            now.saturating_add(60_000)
        };
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::Presence { status, until_ms },
        )?;
        self.apply_local(frame, members, now)
    }

    pub fn set_typing(
        &mut self,
        guild_id: GuildId,
        session_id: SessionId,
        members: &[AuthorId],
        channel_id: ovvc_core::ChannelId,
        typing: bool,
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        // The frame carries an absolute expiry so a lost `false` cannot leave
        // the indicator stuck on another peer.
        let until_ms = if typing { now.saturating_add(6_000) } else { 0 };
        let frame = self.sign(
            guild_id,
            session_id,
            members,
            ControlKind::Typing {
                channel_id,
                until_ms,
            },
        )?;
        self.apply_local(frame, members, now)
    }

    /// Apply a frame received from a peer.
    pub fn on_remote(
        &mut self,
        frame: &ControlFrame,
        members: &[AuthorId],
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let identity = self.identity.clone();
        let state = self.ensure_session(frame.guild_id, frame.session_id, members);
        let effects = state.session.apply(frame, now)?;
        let snapshot = state.session.snapshot(now);
        let (events, outgoing) = effects_for(
            &identity,
            state,
            frame.guild_id,
            frame.session_id,
            effects,
            now,
        );
        Ok(HubOutcome {
            events,
            outgoing,
            snapshot,
        })
    }

    /// Expire typing markers, leases and stale presence in every session, and
    /// drop the sessions that are left with nothing in them.
    ///
    /// Dropping an idle session is safe: its state is ephemeral and a peer
    /// rebuilds it from the next `Join` or `VoiceJoin`. Without this, a peer
    /// that knows the guild id could pin one empty session per random session
    /// id for the lifetime of the daemon.
    ///
    /// The canonical guild session is exempt. There is exactly one per guild,
    /// so it cannot be used to pin unbounded state, and a frontend that is
    /// only watching the roster needs it to keep showing members as offline
    /// after their presence lease expires. Dropping it turned an expired
    /// presence into a vanished member.
    pub fn expire(&mut self, now: u64) -> Vec<DaemonEvent> {
        let identity = self.identity.clone();
        let mut events = Vec::new();
        let keys: Vec<(GuildId, SessionId)> = self.sessions.keys().copied().collect();
        let mut drop_keys = Vec::new();
        for key in keys {
            let state = self
                .sessions
                .get_mut(&key)
                .expect("session key came from this map");
            let effects = state.session.expire(now);
            let (mut produced, _) = effects_for(&identity, state, key.0, key.1, effects, now);
            events.append(&mut produced);
            if state.session.is_idle(now) && key.1 != SessionId::for_guild(key.0) {
                drop_keys.push(key);
            }
        }
        for key in drop_keys {
            self.sessions.remove(&key);
        }
        events
    }

    /// Sign and apply the periodic heartbeats this daemon owes, returning the
    /// frames the caller must put on the wire.
    ///
    /// A `VoiceHeartbeat` keeps every call the local identity is in from being
    /// timed out by the media plane. A coordinator `Heartbeat` renews the
    /// election lease, so a live master is not replaced by its backup every
    /// `lease_ms + takeover_grace_ms`.
    pub fn heartbeat(
        &mut self,
        now: u64,
        profiles: &HashMap<(GuildId, ChannelId), VoiceProfile>,
    ) -> Result<Vec<ControlFrame>, ControlError> {
        let identity = self.identity.clone();
        let author = identity.author_id();
        let keys: Vec<(GuildId, SessionId)> = self.sessions.keys().copied().collect();
        let mut outgoing = Vec::new();
        for key in keys {
            let state = self
                .sessions
                .get_mut(&key)
                .expect("session key came from this map");
            for channel_id in state.session.voice_channels_with(author) {
                let profile = profiles
                    .get(&(key.0, channel_id))
                    .copied()
                    .unwrap_or(VoiceProfile::Standard);
                let frame = ControlFrame::sign(
                    &identity,
                    key.0,
                    key.1,
                    state.session.election.term(),
                    ControlKind::VoiceHeartbeat {
                        channel_id,
                        profile,
                    },
                    state.nonce.next(),
                )?;
                // Applying it locally refreshes this daemon's own member
                // lease as well.
                state.session.apply(&frame, now)?;
                outgoing.push(frame);

                // Republish the local state with the heartbeat. Speaking is
                // edge-triggered and `VoiceJoin` carries no speaking flag, so
                // a peer that joins late or restarts misses a transition that
                // happened while it was away. A periodic state frame makes the
                // roster and the speaker converge within one interval, and it
                // also repairs a state frame lost or reordered next to a join.
                let local_state = state
                    .session
                    .snapshot(now)
                    .voice
                    .into_iter()
                    .find(|call| call.channel_id == channel_id)
                    .and_then(|call| {
                        call.members
                            .into_iter()
                            .find(|member| member.author == author)
                    })
                    .map(|member| member.state);
                if let Some(local_state) = local_state {
                    let frame = ControlFrame::sign(
                        &identity,
                        key.0,
                        key.1,
                        state.session.election.term(),
                        ControlKind::VoiceState {
                            channel_id,
                            muted: local_state.muted,
                            deafened: local_state.deafened,
                            push_to_talk: local_state.push_to_talk,
                            speaking: local_state.speaking,
                            video: local_state.video,
                            screen_share: local_state.screen_share,
                        },
                        state.nonce.next(),
                    )?;
                    state.session.apply(&frame, now)?;
                    outgoing.push(frame);
                }
            }
            // Every call member refreshes its priority, not only the master
            // and backup. A plain member's one-shot `Claim` at join can be
            // lost or arrive before a later peer is connected, and then the
            // election would compute the backup from a partial roster. The
            // lease is still renewed only by the master's heartbeat.
            let role = state.session.role_for(author);
            if state.session.voice_call_size() > 0 && state.session.may_coordinate(author) {
                // A free function rather than a `&self` helper: `state`
                // borrows the session map, so a helper taking all of `self`
                // would conflict. The priority field is copied first.
                let priority =
                    priority_for_call(self.local_priority, state.session.voice_call_size());
                let frame = ControlFrame::sign(
                    &identity,
                    key.0,
                    key.1,
                    state.session.election.term(),
                    ControlKind::Heartbeat { role, priority },
                    state.nonce.next(),
                )?;
                state.session.apply(&frame, now)?;
                outgoing.push(frame);
            }
        }
        Ok(outgoing)
    }

    fn sign(
        &mut self,
        guild_id: GuildId,
        session_id: SessionId,
        members: &[AuthorId],
        kind: ControlKind,
    ) -> Result<ControlFrame, ControlError> {
        let identity = self.identity.clone();
        let state = self.ensure_session(guild_id, session_id, members);
        ControlFrame::sign(
            &identity,
            guild_id,
            session_id,
            state.session.election.term(),
            kind,
            state.nonce.next(),
        )
    }

    /// Sign a receiver quality report for one call without applying it.
    ///
    /// A quality report changes no session state, so there is nothing to
    /// apply locally. The daemon broadcasts the frame to the other members.
    pub fn voice_quality(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        members: &[AuthorId],
        reports: Vec<PeerQuality>,
    ) -> Result<Option<ControlFrame>, ControlError> {
        let session_id = SessionId::for_voice_channel(guild_id, channel_id);
        let kind = ControlKind::VoiceQuality {
            channel_id,
            window_ms: 2_000,
            reports,
        };
        self.sign(guild_id, session_id, members, kind).map(Some)
    }

    fn apply_local(
        &mut self,
        frame: ControlFrame,
        members: &[AuthorId],
        now: u64,
    ) -> Result<HubOutcome, ControlError> {
        let identity = self.identity.clone();
        let guild_id = frame.guild_id;
        let session_id = frame.session_id;
        let state = self.ensure_session(guild_id, session_id, members);
        let effects = state.session.apply(&frame, now)?;
        let snapshot = state.session.snapshot(now);
        let (mut events, mut outgoing) =
            effects_for(&identity, state, guild_id, session_id, effects, now);
        // The frame itself goes to every other frontend attached to this
        // daemon, then over the network by the caller.
        events.push(DaemonEvent::Control {
            guild_id,
            session_id,
            frame: frame.clone(),
        });
        outgoing.push(frame);
        Ok(HubOutcome {
            events,
            outgoing,
            snapshot,
        })
    }
}

fn priority_for_call(mut priority: Priority, call_size: usize) -> Priority {
    priority.member_count = if call_size > u8::MAX as usize {
        u8::MAX
    } else {
        call_size as u8
    };
    priority
}

fn merge_outcomes(mut first: HubOutcome, second: HubOutcome) -> HubOutcome {
    first.events.extend(second.events);
    first.outgoing.extend(second.outgoing);
    first.snapshot = second.snapshot;
    first
}

fn effects_for(
    identity: &Identity,
    state: &SessionState,
    guild_id: GuildId,
    session_id: SessionId,
    effects: Vec<SessionEffect>,
    now: u64,
) -> (Vec<DaemonEvent>, Vec<ControlFrame>) {
    let mut events = Vec::new();
    let mut outgoing = Vec::new();
    let mut snapshot_needed = false;
    for effect in effects {
        match effect {
            SessionEffect::ElectionChanged(_) | SessionEffect::StateChanged { .. } => {
                snapshot_needed = true;
            }
            SessionEffect::Presence { author, status, .. } => {
                events.push(DaemonEvent::Presence {
                    guild_id,
                    author,
                    status,
                });
            }
            SessionEffect::Typing {
                author,
                channel_id,
                until_ms,
            } => {
                events.push(DaemonEvent::Typing {
                    guild_id,
                    channel_id,
                    author,
                    until_ms,
                });
            }
            SessionEffect::TypingEnded { author, channel_id } => {
                events.push(DaemonEvent::TypingEnded {
                    guild_id,
                    channel_id,
                    author,
                });
            }
            SessionEffect::Voice(update) => {
                events.push(DaemonEvent::Voice {
                    guild_id,
                    channel_id: update.channel_id,
                    change: update.change,
                    snapshot: Some(update.snapshot),
                });
            }
            SessionEffect::SendPong { nonce } => {
                if let Ok(frame) = ControlFrame::sign(
                    identity,
                    guild_id,
                    session_id,
                    state.session.election.term(),
                    ControlKind::Pong { nonce },
                    state.nonce.next(),
                ) {
                    outgoing.push(frame);
                }
            }
        }
    }
    if snapshot_needed {
        events.push(DaemonEvent::ControlState {
            guild_id,
            snapshot: state.session.snapshot(now),
        });
    }
    (events, outgoing)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_control::now_ms;
    use ovvc_control::{ControlFrame, ControlKind, Priority};
    use ovvc_core::{CallScope, HubMode, HubPolicy, Identity};

    fn media_policy(scope: CallScope) -> MediaPolicy {
        let mut policy = MediaPolicy::standard();
        policy.call_scope = scope;
        if scope == CallScope::Mesh {
            policy.hub = HubPolicy::none();
        }
        policy
    }

    fn voice_frame(
        identity: &Identity,
        guild: GuildId,
        session_id: SessionId,
        kind: ControlKind,
        nonce: u64,
        now: u64,
    ) -> ControlFrame {
        ControlFrame::sign_at(identity, guild, session_id, 0, kind, nonce, now).unwrap()
    }

    #[test]
    fn a_measured_local_priority_reaches_the_heartbeat() {
        let local = Identity::generate();
        let guild = GuildId([8; 32]);
        let channel = ChannelId([4; 16]);
        let members = vec![local.author_id()];
        let mut hub = ControlHub::with_media_policy(local.clone(), media_policy(CallScope::Star));
        let start = now_ms();
        hub.voice_join(guild, channel, &members, false, false, false, start)
            .expect("local join");

        let mut measured = Priority::local();
        measured.cpu_load_pct = 77;
        measured.mem_used_pct = 66;
        measured.recent_failures = 2;
        measured.rtt_ms = 123;
        hub.set_local_priority(measured);
        assert_eq!(hub.local_priority().cpu_load_pct, 77);

        let frames = hub
            .heartbeat(start + 1_000, &HashMap::new())
            .expect("heartbeats sign");
        let heartbeat = frames
            .iter()
            .find_map(|frame| match &frame.kind {
                ControlKind::Heartbeat { priority, .. } => Some(*priority),
                _ => None,
            })
            .expect("a voice heartbeat");
        assert_eq!(heartbeat.cpu_load_pct, 77, "the sample reached the frame");
        assert_eq!(heartbeat.mem_used_pct, 66);
        assert_eq!(heartbeat.recent_failures, 2);
        assert_eq!(heartbeat.rtt_ms, 123);
        assert_eq!(heartbeat.member_count, 1, "the call size is stamped on");
    }

    #[test]
    fn a_star_policy_elects_a_hub_and_a_backup_for_three_members() {
        let local = Identity::generate();
        let bob = Identity::generate();
        let carol = Identity::generate();
        let guild = GuildId([7; 32]);
        let channel = ChannelId([3; 16]);
        let session_id = SessionId::for_voice_channel(guild, channel);
        let members = vec![local.author_id(), bob.author_id(), carol.author_id()];
        let mut hub = ControlHub::with_media_policy(local.clone(), media_policy(CallScope::Star));
        let start = now_ms();

        // The local identity joins and claims through the same path a real
        // frontend uses.
        hub.voice_join(guild, channel, &members, false, false, false, start)
            .expect("local join");

        // Two remote members join and claim, each over a signed frame.
        for (index, remote) in [&bob, &carol].into_iter().enumerate() {
            let join = voice_frame(
                remote,
                guild,
                session_id,
                ControlKind::VoiceJoin {
                    channel_id: channel,
                    profiles: ovvc_control::ProfileSet::OPUS,
                    muted: false,
                    deafened: false,
                    push_to_talk: false,
                    video: false,
                    screen_share: false,
                },
                index as u64 * 10 + 1,
                start,
            );
            hub.on_remote(&join, &members, start).expect("remote join");
            let claim = voice_frame(
                remote,
                guild,
                session_id,
                ControlKind::Claim {
                    priority: Priority::local_for_call(3),
                },
                index as u64 * 10 + 2,
                start,
            );
            hub.on_remote(&claim, &members, start)
                .expect("remote claim");
        }

        let snapshot = hub.voice_snapshot(guild, channel, &members, start);
        let call = &snapshot.voice[0];
        let master = snapshot.election.master.as_ref().expect("a master").author;
        let backup = snapshot.election.backup.as_ref().expect("a backup").author;
        assert_eq!(call.members.len(), 3);
        assert_eq!(call.scope, CallScope::Star);
        assert!(call.topology.is_star());
        assert_eq!(call.hub, Some(master));
        assert_eq!(call.hub_policy.mode, HubMode::Elected);
        assert_ne!(master, backup);
        for member in &call.members {
            if member.author != master {
                assert_eq!(call.topology.parent_of(member.author), Some(master));
            }
        }
    }

    #[test]
    fn a_mesh_policy_keeps_the_direct_path_and_reports_no_hub() {
        let local = Identity::generate();
        let guild = GuildId([7; 32]);
        let channel = ChannelId([3; 16]);
        let members = vec![local.author_id()];
        let mut hub = ControlHub::with_media_policy(local, media_policy(CallScope::Mesh));
        let snapshot = hub
            .voice_join(guild, channel, &members, false, false, false, now_ms())
            .expect("join")
            .snapshot;
        let call = &snapshot.voice[0];
        assert_eq!(call.scope, CallScope::Mesh);
        assert!(!call.topology.is_star());
        assert_eq!(call.hub, None);
        assert_eq!(call.hub_policy, HubPolicy::none());
    }

    #[test]
    fn heartbeats_keep_a_call_and_its_coordinator_alive() {
        let identity = Identity::generate();
        let guild = GuildId([7; 32]);
        let channel = ChannelId([3; 16]);
        let session_id = SessionId::for_voice_channel(guild, channel);
        let members = vec![identity.author_id()];
        let mut hub = ControlHub::new(identity.clone());
        let start = now_ms();

        let joined = hub
            .voice_join(guild, channel, &members, false, false, false, start)
            .expect("the local identity joins its own call");
        assert_eq!(joined.snapshot.voice.len(), 1);
        let term = joined.snapshot.election.term;
        assert_eq!(
            joined.snapshot.election.master.as_ref().map(|c| c.author),
            Some(identity.author_id())
        );

        // Advance well past both the 3 s lease and the 20 s member timeout,
        // running the same heartbeat-then-expire pair the daemon tick uses.
        for step in 1..=25u64 {
            let now = start + step * 1_000;
            let frames = hub
                .heartbeat(now, &HashMap::new())
                .expect("heartbeats sign");
            assert!(
                frames
                    .iter()
                    .any(|frame| matches!(frame.kind, ControlKind::VoiceHeartbeat { .. })),
                "no voice heartbeat at step {step}"
            );
            assert!(
                frames
                    .iter()
                    .any(|frame| matches!(frame.kind, ControlKind::Heartbeat { .. })),
                "the coordinator stopped heartbeating at step {step}"
            );
            let events = hub.expire(now);
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, DaemonEvent::Voice { .. })),
                "the call changed at step {step}"
            );
            let snapshot = hub.snapshot(guild, session_id, &members, now);
            assert_eq!(
                snapshot.voice.len(),
                1,
                "the call was dropped at step {step}"
            );
            assert_eq!(
                snapshot.voice[0].members.len(),
                1,
                "the member expired at step {step}"
            );
            assert_eq!(
                snapshot.election.master.as_ref().map(|c| c.author),
                Some(identity.author_id()),
                "the master rotated at step {step}"
            );
            assert_eq!(
                snapshot.election.term, term,
                "the election term churned at step {step}"
            );
        }
    }

    #[test]
    fn an_idle_random_session_is_dropped() {
        let local = Identity::generate();
        let guild = GuildId([12; 32]);
        let session = SessionId([0x42; 16]);
        let members = vec![local.author_id()];
        let mut hub = ControlHub::new(local.clone());
        let start = now_ms();
        hub.join(guild, session, &members, "watcher", start)
            .expect("join");
        let later = start + ElectionConfig::default().presence_ttl_ms() + 1;
        let _ = hub.expire(later);
        let snapshot = hub.snapshot(guild, session, &members, later);
        assert!(
            snapshot
                .roster
                .iter()
                .all(|member| member.author != local.author_id()),
            "an idle non-canonical session must be evicted"
        );
    }

    #[test]
    fn an_idle_guild_session_keeps_its_offline_roster() {
        let local = Identity::generate();
        let guild = GuildId([11; 32]);
        let session = SessionId::for_guild(guild);
        let members = vec![local.author_id()];
        let mut hub = ControlHub::new(local.clone());
        let start = now_ms();
        hub.join(guild, session, &members, "watcher", start)
            .expect("join");
        let later = start + ElectionConfig::default().presence_ttl_ms() + 1;
        let _ = hub.expire(later);
        let snapshot = hub.snapshot(guild, session, &members, later);
        let member = snapshot
            .roster
            .iter()
            .find(|member| member.author == local.author_id())
            .expect("the canonical guild session must keep the member");
        assert_eq!(
            member.presence,
            PresenceStatus::Offline,
            "an expired presence lease must show the member offline, not remove it"
        );
    }

    #[test]
    fn a_quality_frame_is_signed_for_the_call_session() {
        let local = Identity::generate();
        let guild = GuildId([8; 32]);
        let channel = ChannelId([4; 16]);
        let members = vec![local.author_id()];
        let mut hub = ControlHub::with_media_policy(local.clone(), media_policy(CallScope::Star));
        let reports = vec![PeerQuality {
            sender: local.author_id(),
            loss_permille: 40,
            received: 48,
            expected: 50,
        }];
        let frame = hub
            .voice_quality(guild, channel, &members, reports)
            .expect("sign")
            .expect("frame");
        assert_eq!(
            frame.session_id,
            SessionId::for_voice_channel(guild, channel)
        );
        assert!(matches!(frame.kind, ControlKind::VoiceQuality { .. }));
    }
}
