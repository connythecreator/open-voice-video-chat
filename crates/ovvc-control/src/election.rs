//! Lease-based master/backup election for one media session.
//!
//! This is deliberately not Raft and not STP. A voice session needs a
//! coordinator, a standby that already holds the session state, and failover in
//! roughly two to three seconds. Terms fence an old master, the lease bounds
//! how long a silent master is believed, and the priority tuple makes the
//! winner deterministic.

use std::cmp::Ordering;
use std::collections::HashMap;

use ovvc_core::{AuthorId, GuildId};
use serde::{Deserialize, Serialize};

use crate::frame::{Role, SessionId};

/// How suitable this member is to coordinate the call. Larger is better for
/// every field except `rtt_ms`, where lower is better.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct Priority {
    /// Operational trust, not a cryptographic permission.
    pub trust_tier: u8,
    /// Direct reachability / no relay.
    pub reachability: u8,
    /// Measured round-trip time in milliseconds.
    pub rtt_ms: u32,
    /// Available upload capacity.
    pub upload_kbps: u32,
    /// Battery percentage; mains-powered peers report 100.
    pub battery_pct: u8,
    /// Time this daemon has been up.
    pub uptime_secs: u64,
}

impl Priority {
    pub const fn local() -> Self {
        Self {
            trust_tier: 1,
            reachability: 1,
            rtt_ms: 0,
            upload_kbps: 0,
            battery_pct: 100,
            uptime_secs: 0,
        }
    }
}

impl Ord for Priority {
    fn cmp(&self, other: &Self) -> Ordering {
        self.trust_tier
            .cmp(&other.trust_tier)
            .then(self.reachability.cmp(&other.reachability))
            .then(other.rtt_ms.cmp(&self.rtt_ms))
            .then(self.upload_kbps.cmp(&other.upload_kbps))
            .then(self.battery_pct.cmp(&other.battery_pct))
            .then(self.uptime_secs.cmp(&other.uptime_secs))
    }
}

impl PartialOrd for Priority {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    pub author: AuthorId,
    pub priority: Priority,
}

impl Candidate {
    /// Strictly better than `other`, with a deterministic author-id tie-break.
    /// A lower author id wins so every peer computes the same result.
    fn better_than(&self, other: &Candidate) -> bool {
        self.priority > other.priority
            || (self.priority == other.priority && self.author < other.author)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElectionConfig {
    /// How long a master's claim is believed without a heartbeat.
    pub lease_ms: u64,
    /// Expected heartbeat interval.
    pub heartbeat_ms: u64,
    /// After a change, a better candidate must wait this long before it can
    /// preempt. Without it, every RTT jitter would churn the master.
    pub preemption_dampen_ms: u64,
    /// Extra grace after the lease before a backup takes over, covering one
    /// lost heartbeat.
    pub takeover_grace_ms: u64,
}

impl Default for ElectionConfig {
    fn default() -> Self {
        Self {
            lease_ms: 3000,
            heartbeat_ms: 500,
            preemption_dampen_ms: 5000,
            takeover_grace_ms: 500,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElectionChange {
    Unchanged,
    MasterChanged {
        old: Option<AuthorId>,
        new: Option<AuthorId>,
        term: u64,
    },
    BackupChanged {
        old: Option<AuthorId>,
        new: Option<AuthorId>,
    },
}

impl ElectionChange {
    pub fn is_change(&self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElectionView {
    pub term: u64,
    pub master: Option<Candidate>,
    pub backup: Option<Candidate>,
    pub lease_until_ms: u64,
    pub candidates: Vec<Candidate>,
}

#[derive(Debug)]
pub struct Election {
    pub guild_id: GuildId,
    pub session_id: SessionId,
    config: ElectionConfig,
    term: u64,
    master: Option<Candidate>,
    backup: Option<Candidate>,
    lease_until_ms: u64,
    last_change_ms: u64,
    claims: HashMap<AuthorId, Priority>,
}

impl Election {
    pub fn new(guild_id: GuildId, session_id: SessionId, config: ElectionConfig) -> Self {
        Self {
            guild_id,
            session_id,
            config,
            term: 0,
            master: None,
            backup: None,
            lease_until_ms: 0,
            last_change_ms: 0,
            claims: HashMap::new(),
        }
    }

    pub fn config(&self) -> ElectionConfig {
        self.config
    }

    pub fn term(&self) -> u64 {
        self.term
    }

    pub fn master(&self) -> Option<&Candidate> {
        self.master.as_ref()
    }

    pub fn backup(&self) -> Option<&Candidate> {
        self.backup.as_ref()
    }

    pub fn role_for(&self, author: AuthorId) -> Role {
        if self.master.as_ref().is_some_and(|c| c.author == author) {
            Role::Master
        } else if self.backup.as_ref().is_some_and(|c| c.author == author) {
            Role::Backup
        } else {
            Role::Member
        }
    }

    pub fn view(&self) -> ElectionView {
        let mut candidates: Vec<_> = self
            .claims
            .iter()
            .map(|(author, priority)| Candidate {
                author: *author,
                priority: *priority,
            })
            .collect();
        candidates.sort_by(|a, b| {
            if a.better_than(b) {
                Ordering::Less
            } else if b.better_than(a) {
                Ordering::Greater
            } else {
                Ordering::Equal
            }
        });
        ElectionView {
            term: self.term,
            master: self.master.clone(),
            backup: self.backup.clone(),
            lease_until_ms: self.lease_until_ms,
            candidates,
        }
    }

    pub fn claim(&mut self, author: AuthorId, priority: Priority, now_ms: u64) -> ElectionChange {
        self.claims.insert(author, priority);
        self.recompute(now_ms, true)
    }

    pub fn heartbeat(
        &mut self,
        author: AuthorId,
        role: Role,
        priority: Priority,
        now_ms: u64,
    ) -> ElectionChange {
        self.claims.insert(author, priority);
        if self.master.as_ref().is_some_and(|c| c.author == author) && role == Role::Master {
            self.master = Some(Candidate { author, priority });
            self.lease_until_ms = now_ms.saturating_add(self.config.lease_ms);
            return ElectionChange::Unchanged;
        }
        if self.backup.as_ref().is_some_and(|c| c.author == author) && role == Role::Backup {
            self.backup = Some(Candidate { author, priority });
            return ElectionChange::Unchanged;
        }
        self.recompute(now_ms, false)
    }

    /// Expire a silent master. Called from the daemon's maintenance tick.
    pub fn tick(&mut self, now_ms: u64) -> ElectionChange {
        let Some(master) = self.master.clone() else {
            return ElectionChange::Unchanged;
        };
        if now_ms
            <= self
                .lease_until_ms
                .saturating_add(self.config.takeover_grace_ms)
        {
            return ElectionChange::Unchanged;
        }

        // The master is silent. The backup already holds the session state, so
        // it takes over by incrementing the term; otherwise the best remaining
        // candidate does.
        let next = self
            .backup
            .clone()
            .or_else(|| self.best_candidate_excluding(master.author));
        self.term = self.term.saturating_add(1);
        self.last_change_ms = now_ms;
        match next {
            Some(candidate) => {
                self.master = Some(candidate.clone());
                self.lease_until_ms = now_ms.saturating_add(self.config.lease_ms);
                self.backup = self.best_candidate_excluding(candidate.author);
                ElectionChange::MasterChanged {
                    old: Some(master.author),
                    new: Some(candidate.author),
                    term: self.term,
                }
            }
            None => {
                self.master = None;
                self.backup = None;
                self.lease_until_ms = 0;
                ElectionChange::MasterChanged {
                    old: Some(master.author),
                    new: None,
                    term: self.term,
                }
            }
        }
    }

    /// Accept a coordinator's authoritative view. Only a strictly newer term
    /// wins; an old master cannot take the session back by repeating an old
    /// `State` frame.
    pub fn observe_state(
        &mut self,
        term: u64,
        master: Option<AuthorId>,
        backup: Option<AuthorId>,
        now_ms: u64,
    ) -> bool {
        if term <= self.term {
            return false;
        }
        self.term = term;
        self.master = master.map(|author| Candidate {
            author,
            priority: *self.claims.get(&author).unwrap_or(&Priority::default()),
        });
        self.backup = backup.map(|author| Candidate {
            author,
            priority: *self.claims.get(&author).unwrap_or(&Priority::default()),
        });
        self.lease_until_ms = now_ms.saturating_add(self.config.lease_ms);
        self.last_change_ms = now_ms;
        true
    }

    pub fn remove(&mut self, author: AuthorId, now_ms: u64) -> ElectionChange {
        self.claims.remove(&author);
        let was_master = self.master.as_ref().is_some_and(|c| c.author == author);
        if was_master {
            self.master = None;
            self.lease_until_ms = 0;
            self.term = self.term.saturating_add(1);
            self.last_change_ms = now_ms;
        }
        if self.backup.as_ref().is_some_and(|c| c.author == author) {
            self.backup = None;
        }
        let change = self.recompute(now_ms, was_master);
        if was_master && matches!(change, ElectionChange::Unchanged) {
            ElectionChange::MasterChanged {
                old: Some(author),
                new: self.master.as_ref().map(|c| c.author),
                term: self.term,
            }
        } else {
            change
        }
    }

    fn best_candidate_excluding(&self, author: AuthorId) -> Option<Candidate> {
        self.best_candidate(Some(author))
    }

    fn best_candidate(&self, exclude: Option<AuthorId>) -> Option<Candidate> {
        self.claims
            .iter()
            .filter(|(candidate, _)| Some(**candidate) != exclude)
            .map(|(candidate, priority)| Candidate {
                author: *candidate,
                priority: *priority,
            })
            .max_by(|a, b| {
                if a.better_than(b) {
                    Ordering::Greater
                } else if b.better_than(a) {
                    Ordering::Less
                } else {
                    Ordering::Equal
                }
            })
    }

    fn recompute(&mut self, now_ms: u64, allow_preempt: bool) -> ElectionChange {
        let old_master = self.master.as_ref().map(|c| c.author);
        let old_backup = self.backup.as_ref().map(|c| c.author);
        let best = self.best_candidate(None);

        let master_expired = self.master.is_none() || now_ms > self.lease_until_ms;
        // Claims that arrive in the same millisecond are treated as a single
        // round, so simultaneous joins converge on the best candidate. Once a
        // master has held office for a while, a better candidate waits out the
        // dampening window before it can preempt.
        let dampening_passed = now_ms == self.last_change_ms
            || now_ms.saturating_sub(self.last_change_ms) >= self.config.preemption_dampen_ms;

        let mut master_changed = false;
        let take_best = match (&self.master, &best) {
            (None, Some(_)) => true,
            (None, None) => false,
            (Some(current), Some(candidate)) => {
                if candidate.author != current.author {
                    // A higher-priority candidate may replace a live master
                    // only after the dampening window and only while the lease
                    // is valid; otherwise wait for the lease to lapse.
                    (allow_preempt && dampening_passed && candidate.better_than(current))
                        || master_expired
                } else {
                    false
                }
            }
            (Some(_), None) => master_expired,
        };

        if take_best {
            match best.clone() {
                Some(candidate) => {
                    if old_master != Some(candidate.author) {
                        self.term = self.term.saturating_add(1);
                        self.last_change_ms = now_ms;
                        master_changed = true;
                    }
                    self.master = Some(candidate);
                    self.lease_until_ms = now_ms.saturating_add(self.config.lease_ms);
                }
                None => {
                    if self.master.is_some() {
                        self.master = None;
                        self.term = self.term.saturating_add(1);
                        self.last_change_ms = now_ms;
                        master_changed = true;
                    }
                    self.lease_until_ms = 0;
                }
            }
        }

        let master_author = self.master.as_ref().map(|c| c.author);
        self.backup = master_author.and_then(|master| self.best_candidate_excluding(master));

        if master_changed {
            return ElectionChange::MasterChanged {
                old: old_master,
                new: master_author,
                term: self.term,
            };
        }
        let new_backup = self.backup.as_ref().map(|c| c.author);
        if new_backup != old_backup {
            return ElectionChange::BackupChanged {
                old: old_backup,
                new: new_backup,
            };
        }
        ElectionChange::Unchanged
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_core::GuildId;

    fn election() -> Election {
        let guild = GuildId([1; 32]);
        Election::new(
            guild,
            SessionId::for_guild(guild),
            ElectionConfig {
                lease_ms: 1000,
                heartbeat_ms: 200,
                preemption_dampen_ms: 2000,
                takeover_grace_ms: 100,
            },
        )
    }

    fn priority(trust: u8) -> Priority {
        Priority {
            trust_tier: trust,
            ..Priority::local()
        }
    }

    #[test]
    fn highest_priority_becomes_master_and_runner_up_is_backup() {
        let mut election = election();
        let alice = AuthorId([1; 32]);
        let bob = AuthorId([2; 32]);
        let carol = AuthorId([3; 32]);
        election.claim(alice, priority(1), 0);
        election.claim(bob, priority(5), 0);
        election.claim(carol, priority(3), 0);
        assert_eq!(election.master().unwrap().author, bob);
        assert_eq!(election.backup().unwrap().author, carol);
        assert_eq!(election.role_for(carol), Role::Backup);
    }

    #[test]
    fn equal_priority_ties_break_on_author_id() {
        let mut election = election();
        let alice = AuthorId([1; 32]);
        let bob = AuthorId([2; 32]);
        election.claim(bob, priority(1), 0);
        election.claim(alice, priority(1), 0);
        assert_eq!(election.master().unwrap().author, alice);
    }

    #[test]
    fn preemption_is_dampened_while_lease_is_live() {
        let mut election = election();
        let alice = AuthorId([1; 32]);
        let bob = AuthorId([2; 32]);
        election.claim(alice, priority(1), 1000);
        assert_eq!(election.master().unwrap().author, alice);
        // Bob is better, but alice's lease is live and the dampening window
        // has not passed.
        let change = election.claim(bob, priority(9), 1500);
        assert!(!matches!(change, ElectionChange::MasterChanged { .. }));
        assert_eq!(election.master().unwrap().author, alice);
        // Still inside the window, and alice keeps the lease alive.
        election.heartbeat(alice, Role::Master, priority(1), 2000);
        election.claim(bob, priority(9), 2500);
        assert_eq!(election.master().unwrap().author, alice);
        // Window passed; bob preempts.
        let change = election.claim(bob, priority(9), 3500);
        assert!(matches!(change, ElectionChange::MasterChanged { .. }));
        assert_eq!(election.master().unwrap().author, bob);
    }

    #[test]
    fn silent_master_hands_off_to_the_backup() {
        let mut election = election();
        let alice = AuthorId([1; 32]);
        let bob = AuthorId([2; 32]);
        election.claim(alice, priority(5), 1000);
        election.claim(bob, priority(4), 1000);
        assert_eq!(election.master().unwrap().author, alice);
        assert_eq!(election.backup().unwrap().author, bob);
        let term = election.term();
        // Lease ends at 2000, grace at 2100.
        assert_eq!(election.tick(2050), ElectionChange::Unchanged);
        let change = election.tick(2101);
        assert_eq!(
            change,
            ElectionChange::MasterChanged {
                old: Some(alice),
                new: Some(bob),
                term: term + 1,
            }
        );
        assert_eq!(election.master().unwrap().author, bob);
    }

    #[test]
    fn heartbeat_renews_the_lease() {
        let mut election = election();
        let alice = AuthorId([1; 32]);
        election.claim(alice, priority(5), 1000);
        election.heartbeat(alice, Role::Master, priority(5), 1900);
        assert_eq!(election.tick(2500), ElectionChange::Unchanged);
        assert_eq!(election.master().unwrap().author, alice);
    }

    #[test]
    fn older_state_terms_are_fenced_out() {
        let mut election = election();
        let alice = AuthorId([1; 32]);
        let bob = AuthorId([2; 32]);
        assert!(election.observe_state(3, Some(alice), Some(bob), 1000));
        assert_eq!(election.master().unwrap().author, alice);
        assert!(!election.observe_state(2, Some(bob), None, 1100));
        assert_eq!(election.master().unwrap().author, alice);
        assert!(election.observe_state(4, Some(bob), None, 1200));
        assert_eq!(election.master().unwrap().author, bob);
    }

    #[test]
    fn leaving_master_immediately_elects_a_replacement() {
        let mut election = election();
        let alice = AuthorId([1; 32]);
        let bob = AuthorId([2; 32]);
        election.claim(alice, priority(5), 1000);
        election.claim(bob, priority(4), 1000);
        let change = election.remove(alice, 1100);
        assert!(matches!(change, ElectionChange::MasterChanged { .. }));
        assert_eq!(election.master().unwrap().author, bob);
    }
}
