//! The subscription stream: a backlog of recent events, then live delivery.
//!
//! The daemon has no forward-history op yet, so the backlog is composed from
//! one backwards page per textual channel and merged into a single
//! newest-first window. Live delivery follows from the daemon's broadcast.
//! A gap is surfaced as [`Delivery::Resync`]: a caller must refetch from the
//! last confirmed cursor instead of treating the gap as a quiet period.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use ovvc_control::{PresenceStatus, VoiceChange, VoiceSnapshot};
use ovvc_core::{AuthorId, ChannelId, EventId, GuildId};
use ovvc_remote::ClientEvent;
use tokio::sync::broadcast;

use crate::error::{Error, Result};
use crate::history::Event;

/// Why a notification was raised.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotificationKind {
    /// The message mentions the local author.
    Mention,
    /// The message replies to one of the local author's messages.
    Reply,
}

/// One item delivered by a [`Subscription`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Delivery {
    /// A durable log event.
    Event(Event),
    /// A message the daemon decided was worth notifying the user about.
    Notification {
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
        author: AuthorId,
        body: String,
        kind: NotificationKind,
    },
    /// A roster presence change.
    Presence {
        guild_id: GuildId,
        author: AuthorId,
        status: PresenceStatus,
    },
    /// A typing indicator that expires at `until_ms`.
    Typing {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
        until_ms: u64,
    },
    /// A typing indicator withdrawn early.
    TypingEnded {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
    },
    /// A voice call changed. `snapshot` is the call after the change.
    Voice {
        guild_id: GuildId,
        channel_id: ChannelId,
        change: VoiceChange,
        snapshot: Option<VoiceSnapshot>,
    },
    /// Events were dropped before this connection saw them.
    ///
    /// `skipped` is a hint, not a count to apply. Discard incremental state
    /// for the guild and refetch from the last confirmed cursor.
    Resync { skipped: u64 },
}

/// A guild-scoped stream of [`Delivery`] values.
///
/// `recv` and `recv_timeout` are blocking calls, matching the rest of this
/// first-slice API. Do not call them from inside an async runtime worker; the
/// TUI's synchronous draw loop is the intended caller.
pub struct Subscription {
    guild_id: GuildId,
    pending: VecDeque<Delivery>,
    receiver: broadcast::Receiver<ClientEvent>,
    seen: HashSet<EventId>,
}

impl Subscription {
    /// Build a subscription from an already-created live receiver and a
    /// backlog. The receiver is created before the backlog is read so events
    /// arriving during the read are buffered, not lost.
    pub(crate) fn new(
        guild_id: GuildId,
        backlog: Vec<Event>,
        receiver: broadcast::Receiver<ClientEvent>,
    ) -> Self {
        let mut seen = HashSet::with_capacity(backlog.len());
        let mut pending = VecDeque::with_capacity(backlog.len());
        for event in backlog {
            if let Ok(id) = event.id() {
                seen.insert(id);
            }
            pending.push_back(Delivery::Event(event));
        }
        Self {
            guild_id,
            pending,
            receiver,
            seen,
        }
    }

    /// The guild this stream is scoped to.
    pub fn guild_id(&self) -> GuildId {
        self.guild_id
    }

    /// The next delivery, blocking until one arrives.
    ///
    /// `Ok(None)` means the daemon event stream closed; the caller should
    /// reattach. A lagged daemon stream yields [`Delivery::Resync`].
    pub fn recv(&mut self) -> Result<Option<Delivery>> {
        loop {
            if let Some(delivery) = self.pending.pop_front() {
                return Ok(Some(delivery));
            }
            match self.receiver.blocking_recv() {
                Ok(event) => {
                    if let Some(delivery) = self.map(event) {
                        return Ok(Some(delivery));
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    return Ok(Some(Delivery::Resync { skipped }));
                }
                Err(broadcast::error::RecvError::Closed) => return Ok(None),
            }
        }
    }

    /// The next delivery, or a retryable [`ErrorKind::Timeout`] when none
    /// arrives within `timeout`.
    ///
    /// [`ErrorKind::Timeout`]: crate::ErrorKind::Timeout
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<Option<Delivery>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(delivery) = self.pending.pop_front() {
                return Ok(Some(delivery));
            }
            match self.receiver.try_recv() {
                Ok(event) => {
                    if let Some(delivery) = self.map(event) {
                        return Ok(Some(delivery));
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                    return Ok(Some(Delivery::Resync { skipped }));
                }
                Err(broadcast::error::TryRecvError::Closed) => return Ok(None),
                Err(broadcast::error::TryRecvError::Empty) => {
                    if Instant::now() >= deadline {
                        return Err(Error::timeout(format!(
                            "no subscription event within {timeout:?}"
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn map(&mut self, event: ClientEvent) -> Option<Delivery> {
        match event {
            ClientEvent::Event { guild_id, event } if guild_id == self.guild_id => {
                let event = Event::new(guild_id, event).ok()?;
                let id = event.id().ok()?;
                if !self.seen.insert(id) {
                    return None;
                }
                Some(Delivery::Event(event))
            }
            ClientEvent::Notification {
                guild_id,
                channel_id,
                event_id,
                author,
                body,
                kind,
            } if guild_id == self.guild_id => {
                let kind = match kind {
                    ovvc_remote::NotificationKind::Mention => NotificationKind::Mention,
                    ovvc_remote::NotificationKind::Reply => NotificationKind::Reply,
                    // A newer daemon can add a reason this slice cannot
                    // represent; drop the notification rather than guess.
                    _ => return None,
                };
                Some(Delivery::Notification {
                    guild_id,
                    channel_id,
                    event_id,
                    author,
                    body,
                    kind,
                })
            }
            ClientEvent::Presence {
                guild_id,
                author,
                status,
            } if guild_id == self.guild_id => Some(Delivery::Presence {
                guild_id,
                author,
                status,
            }),
            ClientEvent::Typing {
                guild_id,
                channel_id,
                author,
                until_ms,
            } if guild_id == self.guild_id => Some(Delivery::Typing {
                guild_id,
                channel_id,
                author,
                until_ms,
            }),
            ClientEvent::TypingEnded {
                guild_id,
                channel_id,
                author,
            } if guild_id == self.guild_id => Some(Delivery::TypingEnded {
                guild_id,
                channel_id,
                author,
            }),
            ClientEvent::Voice {
                guild_id,
                channel_id,
                change,
                snapshot,
            } if guild_id == self.guild_id => Some(Delivery::Voice {
                guild_id,
                channel_id,
                change,
                snapshot,
            }),
            // The loss is connection-wide, so it is surfaced whatever guild
            // this subscription is scoped to.
            ClientEvent::Resync { skipped } => Some(Delivery::Resync { skipped }),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resync_is_surfaced_instead_of_being_swallowed() {
        let (sender, receiver) = broadcast::channel(4);
        sender
            .send(ClientEvent::Resync { skipped: 7 })
            .expect("send resync");
        let mut subscription = Subscription::new(GuildId([1u8; 32]), Vec::new(), receiver);
        match subscription.recv().expect("no error") {
            Some(Delivery::Resync { skipped }) => assert_eq!(skipped, 7),
            other => panic!("expected a resync delivery, got {other:?}"),
        }
    }

    #[test]
    fn an_empty_backlog_delivers_live_events_in_arrival_order() {
        let (sender, receiver) = broadcast::channel(8);
        let guild_id = GuildId([2u8; 32]);
        let mut subscription = Subscription::new(guild_id, Vec::new(), receiver);
        sender
            .send(ClientEvent::Typing {
                guild_id,
                channel_id: ChannelId([3u8; 16]),
                author: AuthorId([4u8; 32]),
                until_ms: 99,
            })
            .expect("send typing");
        match subscription.recv().expect("no error") {
            Some(Delivery::Typing { until_ms, .. }) => assert_eq!(until_ms, 99),
            other => panic!("expected a typing delivery, got {other:?}"),
        }
    }
}
