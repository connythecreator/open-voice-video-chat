use std::collections::{BTreeMap, BTreeSet, HashMap};

use ovvc_core::{AuthorId, ChannelId, GuildId};
use serde::{Deserialize, Serialize};

use crate::election::{Election, ElectionConfig, ElectionView};
use crate::error::{ControlError, Result};
use crate::frame::{
    CodecDecision, ControlFrame, ControlKind, PresenceStatus, Role, RosterMember, SessionId,
    Topology,
};
use crate::replay::{RateLimiter, ReplayGuard};

/// A presence/typing entry for the frontend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypingState {
    pub author: AuthorId,
    pub channel_id: ChannelId,
    pub until_ms: u64,
}

/// A read-only view of one control session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlSnapshot {
    pub guild_id: GuildId,
    pub session_id: SessionId,
    pub roster: Vec<RosterMember>,
    pub election: ElectionView,
    pub topology: Topology,
    pub codec: Option<CodecDecision>,
    pub typing: Vec<TypingState>,
}

/// What the daemon should do after applying a frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEffect {
    ElectionChanged(ElectionView),
    Presence {
        author: AuthorId,
        status: PresenceStatus,
        until_ms: u64,
    },
    Typing {
        author: AuthorId,
        channel_id: ChannelId,
        until_ms: u64,
    },
    TypingEnded {
        author: AuthorId,
        channel_id: ChannelId,
    },
    StateChanged {
        term: u64,
        master: Option<AuthorId>,
        backup: Option<AuthorId>,
    },
    SendPong {
        nonce: u64,
    },
}

/// The authoritative, in-memory state of one control session.
///
/// This is not a second event log. Nothing here is persisted: if the process
/// exits, the session is gone and peers rebuild it from fresh `Join` and
/// `Claim` frames. That is the point of the control plane.
#[derive(Debug)]
pub struct ControlSession {
    pub guild_id: GuildId,
    pub session_id: SessionId,
    pub roster: BTreeMap<AuthorId, RosterMember>,
    pub election: Election,
    pub topology: Topology,
    pub codec: Option<CodecDecision>,
    pub members: BTreeSet<AuthorId>,
    typing: HashMap<(AuthorId, ChannelId), u64>,
    replay: ReplayGuard,
    rate: RateLimiter,
}

impl ControlSession {
    pub fn new(
        guild_id: GuildId,
        session_id: SessionId,
        config: ElectionConfig,
        members: impl IntoIterator<Item = AuthorId>,
    ) -> Self {
        Self {
            guild_id,
            session_id,
            roster: BTreeMap::new(),
            election: Election::new(guild_id, session_id, config),
            topology: Topology::default(),
            codec: None,
            members: members.into_iter().collect(),
            typing: HashMap::new(),
            replay: ReplayGuard::new(),
            rate: RateLimiter::default(),
        }
    }

    pub fn replace_members(&mut self, members: impl IntoIterator<Item = AuthorId>) {
        self.members = members.into_iter().collect();
        let known: Vec<_> = self.roster.keys().copied().collect();
        for author in known {
            if !self.members.contains(&author) {
                self.roster.remove(&author);
                self.election.remove(author, crate::frame::now_ms());
                self.typing
                    .retain(|(typing_author, _), _| *typing_author != author);
            }
        }
    }

    pub fn role_for(&self, author: AuthorId) -> Role {
        self.election.role_for(author)
    }

    /// Verify and apply one frame. The caller has already checked that this
    /// frame belongs to this guild/session and arrived over an authenticated
    /// transport; the signature, membership, replay window and rate limit are
    /// checked here as defence in depth.
    pub fn apply(&mut self, frame: &ControlFrame, now_ms: u64) -> Result<Vec<SessionEffect>> {
        frame.verify()?;
        frame.check_session(self.guild_id, self.session_id)?;
        frame.check_freshness(now_ms)?;
        if !self.members.contains(&frame.from) {
            return Err(ControlError::NotAMember);
        }
        self.rate.check(frame.from, now_ms)?;
        self.replay.check_and_record(frame, now_ms)?;

        if let Some(member) = self.roster.get_mut(&frame.from) {
            member.last_seen_ms = now_ms;
        }

        let mut effects = Vec::new();
        match &frame.kind {
            ControlKind::Join {
                display_name,
                capabilities,
            } => {
                let member = RosterMember {
                    author: frame.from,
                    display_name: display_name.clone(),
                    capabilities: *capabilities,
                    joined_at_ms: now_ms,
                    last_seen_ms: now_ms,
                    presence: PresenceStatus::Online,
                };
                self.roster.insert(frame.from, member);
                effects.push(SessionEffect::Presence {
                    author: frame.from,
                    status: PresenceStatus::Online,
                    until_ms: 0,
                });
            }
            ControlKind::Leave => {
                self.roster.remove(&frame.from);
                self.typing.retain(|(author, _), _| *author != frame.from);
                if self.election.remove(frame.from, now_ms).is_change() {
                    effects.push(SessionEffect::ElectionChanged(self.election.view()));
                }
                effects.push(SessionEffect::Presence {
                    author: frame.from,
                    status: PresenceStatus::Offline,
                    until_ms: 0,
                });
            }
            ControlKind::Claim { priority } => {
                let change = self.election.claim(frame.from, *priority, now_ms);
                if change.is_change() {
                    effects.push(SessionEffect::ElectionChanged(self.election.view()));
                }
            }
            ControlKind::Heartbeat { role, priority } => {
                let change = self
                    .election
                    .heartbeat(frame.from, *role, *priority, now_ms);
                if change.is_change() {
                    effects.push(SessionEffect::ElectionChanged(self.election.view()));
                }
            }
            ControlKind::State {
                master,
                backup,
                term,
                topology,
                codec,
            } => {
                // A coordinator's word is only worth taking from a coordinator.
                if !self.election.role_for(frame.from).is_coordinator() {
                    return Err(ControlError::Invalid(
                        "state frame from a non-coordinator".to_string(),
                    ));
                }
                if self.election.observe_state(*term, *master, *backup, now_ms) {
                    self.topology = topology.clone();
                    self.codec = codec.clone();
                    effects.push(SessionEffect::ElectionChanged(self.election.view()));
                    effects.push(SessionEffect::StateChanged {
                        term: *term,
                        master: *master,
                        backup: *backup,
                    });
                }
            }
            ControlKind::Roster { members } => {
                if !self.election.role_for(frame.from).is_coordinator() {
                    return Err(ControlError::Invalid(
                        "roster frame from a non-coordinator".to_string(),
                    ));
                }
                for member in members {
                    if self.members.contains(&member.author) {
                        self.roster.insert(member.author, member.clone());
                    }
                }
            }
            ControlKind::Presence { status, until_ms } => {
                if let Some(member) = self.roster.get_mut(&frame.from) {
                    member.presence = *status;
                    member.last_seen_ms = now_ms;
                }
                effects.push(SessionEffect::Presence {
                    author: frame.from,
                    status: *status,
                    until_ms: *until_ms,
                });
            }
            ControlKind::Typing {
                channel_id,
                until_ms,
            } => {
                self.typing.insert((frame.from, *channel_id), *until_ms);
                effects.push(SessionEffect::Typing {
                    author: frame.from,
                    channel_id: *channel_id,
                    until_ms: *until_ms,
                });
            }
            ControlKind::Ping { nonce } => {
                effects.push(SessionEffect::SendPong { nonce: *nonce });
            }
            ControlKind::Pong { .. } => {}
        }
        Ok(effects)
    }

    /// Expire leases and typing markers. Returns the visible changes.
    pub fn expire(&mut self, now_ms: u64) -> Vec<SessionEffect> {
        let mut effects = Vec::new();
        if self.election.tick(now_ms).is_change() {
            effects.push(SessionEffect::ElectionChanged(self.election.view()));
        }
        let expired: Vec<_> = self
            .typing
            .iter()
            .filter(|(_, until)| **until <= now_ms)
            .map(|((author, channel), _)| (*author, *channel))
            .collect();
        for (author, channel) in expired {
            self.typing.remove(&(author, channel));
            effects.push(SessionEffect::TypingEnded {
                author,
                channel_id: channel,
            });
        }
        // A member that has been silent for two lease windows is shown
        // offline, but stays in the roster: presence is ephemeral, membership
        // is durable and comes from the signed log.
        let stale_after = now_ms.saturating_sub(2 * self.election.config().lease_ms);
        for member in self.roster.values_mut() {
            if member.presence != PresenceStatus::Offline
                && member.last_seen_ms > 0
                && member.last_seen_ms < stale_after
            {
                member.presence = PresenceStatus::Offline;
                effects.push(SessionEffect::Presence {
                    author: member.author,
                    status: PresenceStatus::Offline,
                    until_ms: 0,
                });
            }
        }
        effects
    }

    pub fn snapshot(&self, now_ms: u64) -> ControlSnapshot {
        ControlSnapshot {
            guild_id: self.guild_id,
            session_id: self.session_id,
            roster: self.roster.values().cloned().collect(),
            election: self.election.view(),
            topology: self.topology.clone(),
            codec: self.codec.clone(),
            typing: self
                .typing
                .iter()
                .filter(|(_, until)| **until > now_ms)
                .map(|((author, channel_id), until_ms)| TypingState {
                    author: *author,
                    channel_id: *channel_id,
                    until_ms: *until_ms,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Priority;
    use crate::frame::{Capabilities, ControlFrame, ControlKind};
    use ovvc_core::{GuildId, Identity};

    fn setup() -> (ControlSession, Identity, Identity) {
        let guild = GuildId([4; 32]);
        let alice = Identity::generate();
        let bob = Identity::generate();
        let session = ControlSession::new(
            guild,
            SessionId::for_guild(guild),
            ElectionConfig::default(),
            [alice.author_id(), bob.author_id()],
        );
        (session, alice, bob)
    }

    fn join(identity: &Identity, nonce: u64) -> ControlFrame {
        let guild = GuildId([4; 32]);
        ControlFrame::sign(
            identity,
            guild,
            SessionId::for_guild(guild),
            0,
            ControlKind::Join {
                display_name: format!("name-{nonce}"),
                capabilities: Capabilities::voice(),
            },
            nonce,
        )
        .unwrap()
    }

    #[test]
    fn join_typing_and_expiry_are_visible() {
        let (mut session, alice, _) = setup();
        let now = crate::frame::now_ms();
        session.apply(&join(&alice, 1), now).unwrap();
        assert!(session.roster.contains_key(&alice.author_id()));

        let channel = ChannelId([9; 16]);
        let typing = ControlFrame::sign(
            &alice,
            GuildId([4; 32]),
            SessionId::for_guild(GuildId([4; 32])),
            0,
            ControlKind::Typing {
                channel_id: channel,
                until_ms: now + 5000,
            },
            2,
        )
        .unwrap();
        let effects = session.apply(&typing, now).unwrap();
        assert!(matches!(
            effects.first(),
            Some(SessionEffect::Typing { .. })
        ));
        assert_eq!(session.snapshot(now).typing.len(), 1);
        let expired = session.expire(now + 6000);
        assert!(matches!(
            expired.first(),
            Some(SessionEffect::TypingEnded { .. })
        ));
        assert!(session.snapshot(now + 6000).typing.is_empty());
    }

    #[test]
    fn non_members_cannot_join() {
        let (mut session, _, _) = setup();
        let mallory = Identity::generate();
        let now = crate::frame::now_ms();
        assert!(matches!(
            session.apply(&join(&mallory, 1), now),
            Err(ControlError::NotAMember)
        ));
    }

    #[test]
    fn replayed_frame_is_rejected() {
        let (mut session, alice, _) = setup();
        let now = crate::frame::now_ms();
        let frame = join(&alice, 1);
        session.apply(&frame, now).unwrap();
        assert!(matches!(
            session.apply(&frame, now),
            Err(ControlError::Replay)
        ));
    }

    #[test]
    fn election_claims_reach_the_snapshot() {
        let (mut session, alice, bob) = setup();
        let now = crate::frame::now_ms();
        session.apply(&join(&alice, 1), now).unwrap();
        session.apply(&join(&bob, 2), now).unwrap();
        let claim = ControlFrame::sign(
            &alice,
            GuildId([4; 32]),
            SessionId::for_guild(GuildId([4; 32])),
            0,
            ControlKind::Claim {
                priority: Priority {
                    trust_tier: 7,
                    ..Priority::local()
                },
            },
            3,
        )
        .unwrap();
        session.apply(&claim, now).unwrap();
        let snapshot = session.snapshot(now);
        assert_eq!(snapshot.election.master.unwrap().author, alice.author_id());
        assert_eq!(session.role_for(alice.author_id()), Role::Master);
    }
}
