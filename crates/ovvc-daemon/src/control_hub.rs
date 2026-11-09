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
    ElectionConfig, NonceSource, PresenceStatus, SessionEffect, SessionId,
};
use ovvc_core::{AuthorId, GuildId, Identity};
use ovvc_ipc::DaemonEvent;

pub struct HubOutcome {
    pub events: Vec<DaemonEvent>,
    pub outgoing: Vec<ControlFrame>,
    pub snapshot: ControlSnapshot,
}

#[derive(Debug)]
struct SessionState {
    session: ControlSession,
    nonce: NonceSource,
}

pub struct ControlHub {
    identity: Identity,
    sessions: HashMap<(GuildId, SessionId), SessionState>,
}

impl ControlHub {
    pub fn new(identity: Identity) -> Self {
        Self {
            identity,
            sessions: HashMap::new(),
        }
    }

    fn ensure_session(
        &mut self,
        guild_id: GuildId,
        session_id: SessionId,
        members: &[AuthorId],
    ) -> &mut SessionState {
        let key = (guild_id, session_id);
        let entry = self.sessions.entry(key).or_insert_with(|| SessionState {
            session: ControlSession::new(
                guild_id,
                session_id,
                ElectionConfig::default(),
                members.iter().copied(),
            ),
            nonce: NonceSource::new(),
        });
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
        self.apply_local(frame, members, now)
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

    /// Expire typing markers, leases and stale presence in every session.
    pub fn expire(&mut self, now: u64) -> Vec<DaemonEvent> {
        let identity = self.identity.clone();
        let mut events = Vec::new();
        for ((guild_id, session_id), state) in &mut self.sessions {
            let effects = state.session.expire(now);
            let (mut produced, _) =
                effects_for(&identity, state, *guild_id, *session_id, effects, now);
            events.append(&mut produced);
        }
        events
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
