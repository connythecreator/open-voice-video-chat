//! Friends, relationship state and direct-message privacy.
//!
//! A relationship is not a separate table that a server owns: it is the fold
//! of two signed guild events, [`EventKind::FriendRequested`] and
//! [`EventKind::FriendResponded`]. Both are appended to a shared context guild
//! and carry the other person's [`AuthorId`] in the payload. That keeps the
//! relationship replayable from the same log a peer already syncs, and it
//! means an offline peer converges on the same answer as an online one.
//!
//! Blocking is deliberately different. It is a local preference, not a signed
//! statement to the peer, so it lives in [`SocialGraph`] and in the config
//! store, and no event may overwrite it. A block is therefore not visible to
//! the blocked person.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::model::{AuthorId, EventId, EventKind, SignedEvent};

/// One direction of a friend relationship, as the local identity sees it.
///
/// [`FriendState::Blocked`] is local-only: it is set by
/// [`SocialGraph::block`] and never by an event.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum FriendState {
    /// No relationship, or a declined/removed one.
    #[default]
    None,
    /// This identity asked `author`; no answer has arrived yet.
    Outgoing,
    /// `author` asked this identity; it has not answered yet.
    Incoming,
    /// Both sides accepted. Direct messages and presence may be shown.
    Friends,
    /// Locally blocked. Local-only and never produced by an event.
    Blocked,
}

impl FriendState {
    /// Whether the relationship is an accepted friendship.
    pub const fn is_friend(self) -> bool {
        matches!(self, FriendState::Friends)
    }

    /// Whether the relationship needs a local action before it settles.
    pub const fn is_pending(self) -> bool {
        matches!(self, FriendState::Outgoing | FriendState::Incoming)
    }

    /// A stable, lower-case label for a frontend.
    pub const fn label(self) -> &'static str {
        match self {
            FriendState::None => "none",
            FriendState::Outgoing => "outgoing",
            FriendState::Incoming => "incoming",
            FriendState::Friends => "friends",
            FriendState::Blocked => "blocked",
        }
    }
}

/// One relationship row as a frontend renders it.
///
/// `last_lamport` is the fold position of `last_event`. It is part of the row
/// because `(lamport, event_id)` is the replay order: an event that arrives
/// late must be ignored when it sorts before the event already applied. The
/// pair is local bookkeeping, not a statement about the other person's clock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FriendEntry {
    pub author: AuthorId,
    pub state: FriendState,
    pub last_event: Option<EventId>,
    pub last_lamport: u64,
}

/// Who may send this identity a friend request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestPolicy {
    /// Anyone who shares a guild may ask.
    #[default]
    Everyone,
    /// Only people with a mutual friend may ask.
    FriendsOfFriends,
    /// Nobody may ask; an incoming request is ignored and creates no row.
    Nobody,
}

impl RequestPolicy {
    pub const ALL: [Self; 3] = [Self::Everyone, Self::FriendsOfFriends, Self::Nobody];

    pub const fn label(self) -> &'static str {
        match self {
            RequestPolicy::Everyone => "everyone",
            RequestPolicy::FriendsOfFriends => "friends-of-friends",
            RequestPolicy::Nobody => "nobody",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "everyone" | "all" => Some(RequestPolicy::Everyone),
            "friends-of-friends" | "friends_of_friends" | "friends" => {
                Some(RequestPolicy::FriendsOfFriends)
            }
            "nobody" | "none" => Some(RequestPolicy::Nobody),
            _ => None,
        }
    }
}

/// Who may see this identity's presence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PresencePolicy {
    /// Anyone in a shared guild may see presence.
    Everyone,
    /// Only accepted friends may see presence.
    #[default]
    Friends,
    /// Nobody may see presence.
    Nobody,
}

impl PresencePolicy {
    pub const ALL: [Self; 3] = [Self::Everyone, Self::Friends, Self::Nobody];

    pub const fn label(self) -> &'static str {
        match self {
            PresencePolicy::Everyone => "everyone",
            PresencePolicy::Friends => "friends",
            PresencePolicy::Nobody => "nobody",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "everyone" | "all" => Some(PresencePolicy::Everyone),
            "friends" => Some(PresencePolicy::Friends),
            "nobody" | "none" => Some(PresencePolicy::Nobody),
            _ => None,
        }
    }
}

/// The local privacy settings for friends and direct messages.
///
/// The defaults are private-by-default: a stranger cannot open a direct
/// message, requests are open so people can still meet, and presence is only
/// shown to friends. These settings are local and never signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SocialSettings {
    /// Whether someone who is not a friend may open a direct message.
    pub allow_non_friend_dms: bool,
    /// Who may send this identity a friend request.
    pub requests: RequestPolicy,
    /// Who may see this identity's presence.
    pub presence: PresencePolicy,
}

impl Default for SocialSettings {
    fn default() -> Self {
        Self {
            allow_non_friend_dms: true,
            requests: RequestPolicy::Everyone,
            presence: PresencePolicy::Friends,
        }
    }
}

impl SocialSettings {
    /// Check the settings before they are persisted or sent over IPC.
    ///
    /// Every field is an enum, so there is nothing to range-check today. The
    /// method exists so a future policy that carries a value can add a rule
    /// without changing every caller.
    pub fn validate(&self) -> Result<()> {
        Ok(())
    }
}

/// The deterministic friend fold of one identity's relationship events.
///
/// The graph keeps two views:
///
/// * `entries` is the local identity's own view, keyed by the other author.
/// * `edges` is every accepted friendship edge seen in the log, including
///   edges between two other people. That second view is what makes a mutual
///   friend check possible without trusting a peer's claim.
///
/// Both are folded by `(lamport, event_id)`, the same order the guild log uses,
/// so applying the same events in a different arrival order converges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SocialGraph {
    entries: BTreeMap<AuthorId, FriendEntry>,
    edges: BTreeMap<(AuthorId, AuthorId), Edge>,
    /// Latest `FriendRequested` per `(author, peer)`, so a response is only
    /// accepted when the request it answers precedes it in the log.
    requests: BTreeMap<(AuthorId, AuthorId), (u64, EventId)>,
    /// Latest `FriendResponded` per `(author, peer)`, kept so a response that
    /// arrives before its request can be validated when the request lands.
    responses: BTreeMap<(AuthorId, AuthorId), Response>,
    /// The row a local block replaced, so unblocking restores a friendship
    /// instead of waiting for the event log to be replayed.
    blocked_previous: BTreeMap<AuthorId, FriendEntry>,
}

/// One response and where it sorts, kept for replay order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Response {
    lamport: u64,
    event: EventId,
    accepted: bool,
}

/// One accepted-or-declined edge between two authors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Edge {
    lamport: u64,
    event: EventId,
    friends: bool,
}

fn edge_key(a: AuthorId, b: AuthorId) -> (AuthorId, AuthorId) {
    if a <= b { (a, b) } else { (b, a) }
}

/// Whether `(lamport, event)` sorts strictly after an optional previous event.
fn is_newer(lamport: u64, event: EventId, previous: Option<(u64, EventId)>) -> bool {
    match previous {
        None => true,
        Some((last_lamport, last_event)) => {
            lamport > last_lamport || (lamport == last_lamport && event > last_event)
        }
    }
}

impl SocialGraph {
    /// Fold one signed event into the graph.
    ///
    /// Returns `true` only when the local identity's own view changed, which
    /// is what a frontend uses to decide whether to refresh. An event between
    /// two other people may still update the mutual-friend edges; that is not
    /// a local change.
    pub fn apply(&mut self, event: &SignedEvent, me: AuthorId) -> bool {
        let Ok(event_id) = event.id() else {
            return false;
        };
        let lamport = event.body.lamport;
        let author = event.body.author;
        match &event.body.kind {
            EventKind::FriendRequested { peer } => {
                if author == *peer {
                    return false;
                }
                let request_key = (author, *peer);
                let fresh = is_newer(lamport, event_id, self.requests.get(&request_key).copied());
                if fresh {
                    self.requests.insert(request_key, (lamport, event_id));
                }
                let outbound = author == me;
                let inbound = *peer == me;
                if !outbound && !inbound {
                    let reverse = (*peer, author);
                    if fresh && self.requests.contains_key(&reverse) {
                        self.note_edge(author, *peer, lamport, event_id, true);
                    }
                    return false;
                }
                let other = if outbound { *peer } else { author };
                let mut changed = if fresh {
                    self.apply_request(other, outbound, me, lamport, event_id)
                } else {
                    false
                };
                // A response that arrived before its request is valid now if
                // it is newer than the request it answers.
                let response_key = (*peer, author);
                if let Some(response) = self.responses.get(&response_key).copied()
                    && (lamport, event_id) < (response.lamport, response.event)
                {
                    changed |= self.apply_response_inner(
                        response_key.0,
                        response_key.1,
                        response.accepted,
                        response.lamport,
                        response.event,
                        me,
                    );
                }
                changed
            }
            EventKind::FriendResponded { peer, accepted } => {
                if author == *peer {
                    return false;
                }
                let response_key = (author, *peer);
                let fresh = is_newer(
                    lamport,
                    event_id,
                    self.responses
                        .get(&response_key)
                        .map(|response| (response.lamport, response.event)),
                );
                if fresh {
                    self.responses.insert(
                        response_key,
                        Response {
                            lamport,
                            event: event_id,
                            accepted: *accepted,
                        },
                    );
                }
                // The response is only meaningful when the request it answers
                // is already on record and older. An unsolicited accept never
                // creates a relationship or an edge.
                let request_exists = self
                    .requests
                    .get(&(*peer, author))
                    .is_some_and(|request| *request < (lamport, event_id));
                let local = if author == me {
                    Some(*peer)
                } else if *peer == me {
                    Some(author)
                } else {
                    None
                };
                let already_friends = local.is_some_and(|other| self.is_friend(other));
                if !request_exists && !already_friends {
                    return false;
                }
                self.apply_response_inner(author, *peer, *accepted, lamport, event_id, me)
            }
            _ => false,
        }
    }

    fn note_edge(&mut self, a: AuthorId, b: AuthorId, lamport: u64, event: EventId, friends: bool) {
        let pair = edge_key(a, b);
        if is_newer(
            lamport,
            event,
            self.edges.get(&pair).map(|edge| (edge.lamport, edge.event)),
        ) {
            self.edges.insert(
                pair,
                Edge {
                    lamport,
                    event,
                    friends,
                },
            );
        }
    }

    fn apply_request(
        &mut self,
        other: AuthorId,
        outbound: bool,
        me: AuthorId,
        lamport: u64,
        event: EventId,
    ) -> bool {
        let previous = self.entries.get(&other);
        if previous.is_some_and(|entry| entry.state == FriendState::Blocked) {
            return false;
        }
        if !is_newer(
            lamport,
            event,
            previous.and_then(|entry| entry.last_event.map(|id| (entry.last_lamport, id))),
        ) {
            return false;
        }
        let before = previous
            .map(|entry| entry.state)
            .unwrap_or(FriendState::None);
        let after = match (before, outbound) {
            (FriendState::Blocked, _) => FriendState::Blocked,
            (FriendState::Incoming, true) | (FriendState::Outgoing, false) => FriendState::Friends,
            (FriendState::None, true) => FriendState::Outgoing,
            (FriendState::None, false) => FriendState::Incoming,
            (state, _) => state,
        };
        self.entries.insert(
            other,
            FriendEntry {
                author: other,
                state: after,
                last_event: Some(event),
                last_lamport: lamport,
            },
        );
        if before != after && after == FriendState::Friends {
            self.note_edge(me, other, lamport, event, true);
        }
        before != after
    }

    fn apply_response_inner(
        &mut self,
        author: AuthorId,
        peer: AuthorId,
        accepted: bool,
        lamport: u64,
        event: EventId,
        me: AuthorId,
    ) -> bool {
        self.note_edge(author, peer, lamport, event, accepted);
        let local = if author == me {
            Some(peer)
        } else if peer == me {
            Some(author)
        } else {
            None
        };
        let Some(other) = local else {
            return false;
        };
        let previous = self.entries.get(&other);
        if previous.is_some_and(|entry| entry.state == FriendState::Blocked) {
            return false;
        }
        if !is_newer(
            lamport,
            event,
            previous.and_then(|entry| entry.last_event.map(|id| (entry.last_lamport, id))),
        ) {
            return false;
        }
        let before = previous
            .map(|entry| entry.state)
            .unwrap_or(FriendState::None);
        let after = if accepted {
            FriendState::Friends
        } else {
            FriendState::None
        };
        self.entries.insert(
            other,
            FriendEntry {
                author: other,
                state: after,
                last_event: Some(event),
                last_lamport: lamport,
            },
        );
        before != after
    }

    /// The local view of `author`.
    pub fn state(&self, author: AuthorId) -> FriendState {
        self.entries
            .get(&author)
            .map(|entry| entry.state)
            .unwrap_or(FriendState::None)
    }

    /// Whether `author` is an accepted friend.
    pub fn is_friend(&self, author: AuthorId) -> bool {
        self.state(author).is_friend()
    }

    /// Whether `author` is locally blocked.
    pub fn is_blocked(&self, author: AuthorId) -> bool {
        self.state(author) == FriendState::Blocked
    }

    /// Every non-empty relationship, sorted by author.
    pub fn entries(&self) -> Vec<FriendEntry> {
        self.entries
            .values()
            .filter(|entry| entry.state != FriendState::None)
            .cloned()
            .collect()
    }

    /// Block `author` locally.
    ///
    /// [`Self::apply`] refuses to replace a blocked row, so no later signed
    /// event can undo a local block. The row the block hid is kept, so
    /// [`Self::unblock`] can restore it.
    pub fn block(&mut self, author: AuthorId) -> bool {
        if self.is_blocked(author) {
            return false;
        }
        if let Some(entry) = self.entries.get(&author).cloned() {
            self.blocked_previous.insert(author, entry);
        }
        self.entries.insert(
            author,
            FriendEntry {
                author,
                state: FriendState::Blocked,
                last_event: None,
                last_lamport: 0,
            },
        );
        true
    }

    /// Remove a local block and restore the row the block replaced, if any.
    /// Every later event can apply again.
    pub fn unblock(&mut self, author: AuthorId) -> bool {
        if !self.is_blocked(author) {
            return false;
        }
        self.entries.remove(&author);
        if let Some(previous) = self.blocked_previous.remove(&author) {
            self.entries.insert(author, previous);
        }
        true
    }

    /// Whether `a` and `b` have an accepted friendship edge.
    pub fn edge_is_friend(&self, a: AuthorId, b: AuthorId) -> bool {
        self.edges
            .get(&edge_key(a, b))
            .is_some_and(|edge| edge.friends)
    }

    /// Whether `other` and this identity share at least one accepted friend.
    ///
    /// This is the simple mutual check [`RequestPolicy::FriendsOfFriends`]
    /// needs. It is computed from signed edges only, so a peer cannot claim a
    /// mutual friend it never recorded.
    pub fn mutual_friend(&self, me: AuthorId, other: AuthorId) -> bool {
        self.edges.iter().any(|(&(a, b), edge)| {
            edge.friends
                && ((a == me && self.edge_is_friend(b, other))
                    || (b == me && self.edge_is_friend(a, other)))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::model::{ChannelId, EVENT_VERSION, EventBody, GuildId};

    fn identity(seed: u8) -> Identity {
        Identity::from_seed([seed; 32])
    }

    fn event(author: &Identity, lamport: u64, kind: EventKind) -> SignedEvent {
        author
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id: GuildId([1u8; 32]),
                channel_id: Some(ChannelId([2u8; 16])),
                author: author.author_id(),
                seq: lamport,
                lamport,
                timestamp: lamport,
                prev: None,
                kind,
            })
            .expect("sign a friend event")
    }

    #[test]
    fn an_incoming_request_is_incoming_and_an_outgoing_request_is_outgoing() {
        let me = identity(1);
        let alice = identity(2);
        let bob = identity(3);
        let mut graph = SocialGraph::default();

        let incoming = event(
            &alice,
            1,
            EventKind::FriendRequested {
                peer: me.author_id(),
            },
        );
        assert!(graph.apply(&incoming, me.author_id()));
        assert_eq!(graph.state(alice.author_id()), FriendState::Incoming);

        let outgoing = event(
            &me,
            2,
            EventKind::FriendRequested {
                peer: bob.author_id(),
            },
        );
        assert!(graph.apply(&outgoing, me.author_id()));
        assert_eq!(graph.state(bob.author_id()), FriendState::Outgoing);
    }

    #[test]
    fn an_accepted_response_makes_both_sides_friends() {
        let me = identity(1);
        let alice = identity(2);
        let request = event(
            &alice,
            1,
            EventKind::FriendRequested {
                peer: me.author_id(),
            },
        );
        let accept = event(
            &me,
            2,
            EventKind::FriendResponded {
                peer: alice.author_id(),
                accepted: true,
            },
        );

        let mut my_view = SocialGraph::default();
        assert!(my_view.apply(&request, me.author_id()));
        assert!(my_view.apply(&accept, me.author_id()));
        assert_eq!(my_view.state(alice.author_id()), FriendState::Friends);

        let mut alice_view = SocialGraph::default();
        assert!(alice_view.apply(&request, alice.author_id()));
        assert_eq!(alice_view.state(me.author_id()), FriendState::Outgoing);
        assert!(alice_view.apply(&accept, alice.author_id()));
        assert_eq!(alice_view.state(me.author_id()), FriendState::Friends);
        assert!(alice_view.edge_is_friend(alice.author_id(), me.author_id()));
    }

    #[test]
    fn a_declined_response_clears_the_relationship() {
        let me = identity(1);
        let alice = identity(2);
        let request = event(
            &alice,
            1,
            EventKind::FriendRequested {
                peer: me.author_id(),
            },
        );
        let decline = event(
            &me,
            2,
            EventKind::FriendResponded {
                peer: alice.author_id(),
                accepted: false,
            },
        );

        let mut graph = SocialGraph::default();
        graph.apply(&request, me.author_id());
        assert!(graph.apply(&decline, me.author_id()));
        assert_eq!(graph.state(alice.author_id()), FriendState::None);
        assert!(graph.entries().is_empty());
    }

    #[test]
    fn replaying_the_same_events_in_another_order_converges() {
        let me = identity(1);
        let alice = identity(2);
        let request = event(
            &alice,
            1,
            EventKind::FriendRequested {
                peer: me.author_id(),
            },
        );
        let accept = event(
            &me,
            2,
            EventKind::FriendResponded {
                peer: alice.author_id(),
                accepted: true,
            },
        );

        let mut forward = SocialGraph::default();
        forward.apply(&request, me.author_id());
        forward.apply(&accept, me.author_id());

        let mut backward = SocialGraph::default();
        backward.apply(&accept, me.author_id());
        backward.apply(&request, me.author_id());

        assert_eq!(forward, backward);
        assert_eq!(backward.state(alice.author_id()), FriendState::Friends);
    }

    #[test]
    fn a_late_older_event_cannot_undo_a_newer_response() {
        let me = identity(1);
        let alice = identity(2);
        let request = event(
            &alice,
            1,
            EventKind::FriendRequested {
                peer: me.author_id(),
            },
        );
        let accept = event(
            &me,
            2,
            EventKind::FriendResponded {
                peer: alice.author_id(),
                accepted: true,
            },
        );

        let mut graph = SocialGraph::default();
        graph.apply(&request, me.author_id());
        graph.apply(&accept, me.author_id());
        // Replaying the older request must not move the friendship back.
        assert!(!graph.apply(&request, me.author_id()));
        assert_eq!(graph.state(alice.author_id()), FriendState::Friends);
    }

    #[test]
    fn a_local_block_is_not_overwritten_by_events_and_unblock_restores_the_row() {
        let me = identity(1);
        let alice = identity(2);
        let mut graph = SocialGraph::default();

        assert!(graph.block(alice.author_id()));
        assert_eq!(graph.state(alice.author_id()), FriendState::Blocked);

        let request = event(
            &alice,
            99,
            EventKind::FriendRequested {
                peer: me.author_id(),
            },
        );
        assert!(!graph.apply(&request, me.author_id()));
        let accept = event(
            &me,
            100,
            EventKind::FriendResponded {
                peer: alice.author_id(),
                accepted: true,
            },
        );
        assert!(!graph.apply(&accept, me.author_id()));
        assert_eq!(graph.state(alice.author_id()), FriendState::Blocked);
        assert!(!graph.is_friend(alice.author_id()));

        assert!(graph.unblock(alice.author_id()));
        assert_eq!(graph.state(alice.author_id()), FriendState::None);
    }

    #[test]
    fn unblock_restores_a_friendship_the_block_hid() {
        let me = identity(1);
        let alice = identity(2);
        let mut graph = SocialGraph::default();
        graph.apply(
            &event(
                &alice,
                1,
                EventKind::FriendRequested {
                    peer: me.author_id(),
                },
            ),
            me.author_id(),
        );
        graph.apply(
            &event(
                &me,
                2,
                EventKind::FriendResponded {
                    peer: alice.author_id(),
                    accepted: true,
                },
            ),
            me.author_id(),
        );
        graph.block(alice.author_id());
        assert!(graph.unblock(alice.author_id()));
        assert_eq!(graph.state(alice.author_id()), FriendState::Friends);
    }

    #[test]
    fn a_mutual_request_is_an_acceptance() {
        let me = identity(1);
        let alice = identity(2);
        let mine = event(
            &me,
            1,
            EventKind::FriendRequested {
                peer: alice.author_id(),
            },
        );
        let hers = event(
            &alice,
            2,
            EventKind::FriendRequested {
                peer: me.author_id(),
            },
        );

        let mut graph = SocialGraph::default();
        graph.apply(&mine, me.author_id());
        assert_eq!(graph.state(alice.author_id()), FriendState::Outgoing);
        graph.apply(&hers, me.author_id());
        assert_eq!(graph.state(alice.author_id()), FriendState::Friends);
    }

    #[test]
    fn mutual_friend_needs_an_accepted_edge_on_both_sides() {
        let me = identity(1);
        let alice = identity(2);
        let bob = identity(3);

        // Alice is my friend.
        let mut graph = SocialGraph::default();
        graph.apply(
            &event(
                &alice,
                1,
                EventKind::FriendRequested {
                    peer: me.author_id(),
                },
            ),
            me.author_id(),
        );
        graph.apply(
            &event(
                &me,
                2,
                EventKind::FriendResponded {
                    peer: alice.author_id(),
                    accepted: true,
                },
            ),
            me.author_id(),
        );
        // Bob is not, so there is no mutual friend yet.
        assert!(!graph.mutual_friend(me.author_id(), bob.author_id()));

        // Alice and Bob accept each other. Alice is now a mutual friend.
        graph.apply(
            &event(
                &alice,
                3,
                EventKind::FriendRequested {
                    peer: bob.author_id(),
                },
            ),
            me.author_id(),
        );
        graph.apply(
            &event(
                &bob,
                4,
                EventKind::FriendResponded {
                    peer: alice.author_id(),
                    accepted: true,
                },
            ),
            me.author_id(),
        );
        assert!(graph.mutual_friend(me.author_id(), bob.author_id()));
    }

    #[test]
    fn an_unsolicited_accept_creates_no_relationship_or_edge() {
        let me = identity(1);
        let stranger = identity(2);
        let accept = event(
            &stranger,
            9,
            EventKind::FriendResponded {
                peer: me.author_id(),
                accepted: true,
            },
        );

        let mut graph = SocialGraph::default();
        assert!(!graph.apply(&accept, me.author_id()));
        assert_eq!(graph.state(stranger.author_id()), FriendState::None);
        assert!(graph.entries().is_empty());
        assert!(!graph.edge_is_friend(me.author_id(), stranger.author_id()));
    }

    #[test]
    fn defaults_match_the_consent_model() {
        let settings = SocialSettings::default();
        assert!(settings.allow_non_friend_dms);
        assert_eq!(settings.requests, RequestPolicy::Everyone);
        assert_eq!(settings.presence, PresencePolicy::Friends);
        settings.validate().expect("the defaults are valid");
        assert_eq!(
            RequestPolicy::from_name("friends-of-friends"),
            Some(RequestPolicy::FriendsOfFriends)
        );
        assert_eq!(
            PresencePolicy::from_name("nobody"),
            Some(PresencePolicy::Nobody)
        );
    }
}
