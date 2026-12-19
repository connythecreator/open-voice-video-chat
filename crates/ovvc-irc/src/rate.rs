//! Rate limits and the concurrent-session cap.
//!
//! Both are checked before a `RemoteClient` call, so a client that ignores
//! `439` cannot make the daemon sign anything. Limits exist twice: per session
//! and per token, so one noisy client cannot spend another client's budget.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub struct LimitConfig {
    pub max_sessions: usize,
    pub privmsg_per_minute: usize,
    pub tagmsg_per_minute: usize,
    pub join_per_minute: usize,
}

impl LimitConfig {
    pub fn from_config(config: &crate::config::Config) -> Self {
        Self {
            max_sessions: config.max_sessions_per_token,
            privmsg_per_minute: config.privmsg_per_minute,
            tagmsg_per_minute: config.tagmsg_per_minute,
            join_per_minute: config.join_per_minute,
        }
    }
}

/// A fixed-window counter. One minute is the window the roadmap names.
#[derive(Debug, Clone)]
pub struct Window {
    limit: usize,
    window: Duration,
    hits: VecDeque<Instant>,
}

impl Window {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            window: Duration::from_secs(60),
            hits: VecDeque::new(),
        }
    }

    /// Record one hit if the window still has room.
    pub fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        while let Some(front) = self.hits.front() {
            if now.duration_since(*front) >= self.window {
                self.hits.pop_front();
            } else {
                break;
            }
        }
        if self.hits.len() >= self.limit {
            return false;
        }
        self.hits.push_back(now);
        true
    }
}

struct TokenState {
    sessions: usize,
    privmsg: Window,
    tagmsg: Window,
    join: Window,
}

impl TokenState {
    fn new(limits: LimitConfig) -> Self {
        Self {
            sessions: 0,
            privmsg: Window::new(limits.privmsg_per_minute),
            tagmsg: Window::new(limits.tagmsg_per_minute),
            join: Window::new(limits.join_per_minute),
        }
    }
}

/// Per-token counters shared by every connection.
pub struct TokenRegistry {
    limits: LimitConfig,
    inner: Mutex<HashMap<String, TokenState>>,
}

impl TokenRegistry {
    pub fn new(limits: LimitConfig) -> Self {
        Self {
            limits,
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Reserve one session slot for `token`, or refuse when the cap is reached.
    pub fn begin_session(&self, token: &str) -> bool {
        let limits = self.limits;
        let mut map = lock(&self.inner);
        let state = map
            .entry(token.to_string())
            .or_insert_with(|| TokenState::new(limits));
        if state.sessions >= limits.max_sessions {
            return false;
        }
        state.sessions += 1;
        true
    }

    pub fn end_session(&self, token: &str) {
        let mut map = lock(&self.inner);
        if let Some(state) = map.get_mut(token) {
            state.sessions = state.sessions.saturating_sub(1);
            if state.sessions == 0 {
                map.remove(token);
            }
        }
    }

    pub fn allow_privmsg(&self, token: &str) -> bool {
        self.allow(token, |state| &mut state.privmsg)
    }

    pub fn allow_tagmsg(&self, token: &str) -> bool {
        self.allow(token, |state| &mut state.tagmsg)
    }

    pub fn allow_join(&self, token: &str) -> bool {
        self.allow(token, |state| &mut state.join)
    }

    fn allow(&self, token: &str, field: impl FnOnce(&mut TokenState) -> &mut Window) -> bool {
        let limits = self.limits;
        let mut map = lock(&self.inner);
        let state = map
            .entry(token.to_string())
            .or_insert_with(|| TokenState::new(limits));
        field(state).allow()
    }
}

/// A registry of in-use IRC nicks. Nicks are session-scoped, not identity.
pub struct NickRegistry {
    inner: Mutex<HashMap<String, u64>>,
}

impl Default for NickRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl NickRegistry {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    /// Claim `wanted` for `session`, or a deterministic suffixed variant when
    /// another connection already owns it.
    pub fn claim(&self, wanted: &str, session: u64) -> String {
        let mut map = lock(&self.inner);
        match map.get(wanted) {
            Some(owner) if *owner != session => {}
            _ => {
                map.insert(wanted.to_string(), session);
                return wanted.to_string();
            }
        }
        // The suffix space is effectively unbounded; the fixed cap only keeps
        // a pathological client from spinning forever.
        for suffix in 1..=10_000 {
            let candidate = format!("{wanted}-{session}-{suffix}");
            if !map.contains_key(&candidate) {
                map.insert(candidate.clone(), session);
                return candidate;
            }
        }
        let fallback = format!("{wanted}-{session}-fallback");
        map.insert(fallback.clone(), session);
        fallback
    }

    /// Release `nick` only when this session still owns it.
    pub fn release(&self, nick: &str, session: u64) {
        let mut map = lock(&self.inner);
        if map.get(nick).copied() == Some(session) {
            map.remove(nick);
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_is_allowed_then_refused_then_refills() {
        // A fixed instant stands in for the clock, so this never sleeps.
        let base = Instant::now();
        let mut window = Window::new(3);

        assert!(window.allow_at(base));
        assert!(window.allow_at(base));
        assert!(window.allow_at(base));
        assert!(!window.allow_at(base), "the burst is spent");

        // A refused hit is not recorded, and 59.999 s is still inside the
        // one-minute window.
        assert!(!window.allow_at(base + Duration::from_millis(59_999)));

        // At exactly one minute every earlier hit has aged out.
        let later = base + Duration::from_secs(60);
        assert!(window.allow_at(later));
        assert!(window.allow_at(later));
        assert!(window.allow_at(later));
        assert!(!window.allow_at(later));
    }

    #[test]
    fn a_single_slot_refills_as_it_ages() {
        let base = Instant::now();
        let mut window = Window::new(1);
        assert!(window.allow_at(base));
        assert!(!window.allow_at(base + Duration::from_millis(50)));
        assert!(window.allow_at(base + Duration::from_secs(60)));
    }
}
