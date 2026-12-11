//! The v1 behaviour-hook vocabulary.
//!
//! A hook is a typed request the host sends to a running plugin, and a typed
//! reply the plugin sends back. The request carries the data a plugin needs to
//! make a suggestion; the reply carries **data only**.
//!
//! # A plugin may not post
//!
//! A command reply can ask the daemon to add the **invoking user's** reaction
//! to a message, and a notification reply can suppress or allow a local
//! notification. There is deliberately no payload that carries a message body:
//! a plugin cannot propose text for the daemon to send, and the daemon has no
//! command-to-message path to wire one into.
//!
//! # The reply is data, never authority
//!
//! [`HookReply`] has no field for a signature, no field naming an author to
//! sign as, and no field holding an event body to import. That is a
//! compile-time property of the type, not a convention a plugin is trusted to
//! follow: a plugin cannot construct a reply that the host would sign or append
//! because the type it must return cannot carry those things. The daemon signs
//! only on behalf of the local author, after its own admission and permission
//! checks, and only ever from the plain data in [`HookReply`].
//!
//! The type is also parsed with `deny_unknown_fields` on the outer struct, so an
//! extra top-level `signature`, `author` or `event` key is refused at decode
//! time rather than ignored. Unknown keys inside `payload` are ignored; they are
//! not fields of the type and the host never reads them, which is why the
//! compile-time shape is the guarantee that matters.

use serde::{Deserialize, Serialize};

use crate::capability::Capability;
use crate::capability::CapabilitySet;

/// One hook point a plugin can serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
#[serde(rename_all = "kebab-case")]
pub enum HookKind {
    /// A slash command: the plugin may ask the daemon to react as the invoking
    /// user. It may not produce a message.
    Command,
    /// Decoration and render hints for text the user can already see.
    Decorate,
    /// A notification rule: whether to notify, never the notification itself.
    Notify,
    /// A scheduled job tick.
    Schedule,
    /// A moderation suggestion: advice for the daemon, never an action.
    Moderate,
}

impl HookKind {
    /// Every hook, in the order the vocabulary is defined.
    pub const ALL: [Self; 5] = [
        Self::Command,
        Self::Decorate,
        Self::Notify,
        Self::Schedule,
        Self::Moderate,
    ];

    /// The kebab-case name used on the wire.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::Decorate => "decorate",
            Self::Notify => "notify",
            Self::Schedule => "schedule",
            Self::Moderate => "moderate",
        }
    }

    /// The capability a plugin must declare before this hook may run.
    ///
    /// Every v1 hook only reads what the user can already see. A command reads
    /// the command text and may ask for a reaction, which the daemon applies
    /// under the invoking user's own authority; it cannot write an event as
    /// itself. There is therefore no write capability: all five hooks need
    /// `read-messages`.
    pub const fn required_capability(self) -> Capability {
        match self {
            Self::Command | Self::Decorate | Self::Notify | Self::Schedule | Self::Moderate => {
                Capability::ReadMessages
            }
        }
    }

    const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }
}

impl std::fmt::Display for HookKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A set of hook kinds, a `u8` bitset in [`HookKind::ALL`] order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct HookKindSet(u8);

impl HookKindSet {
    /// No hook enabled.
    pub const EMPTY: Self = Self(0);

    /// Every hook enabled.
    pub const fn all() -> Self {
        Self((1u8 << (HookKind::ALL.len() as u8)) - 1)
    }

    /// Whether `kind` is in the set.
    pub const fn contains(self, kind: HookKind) -> bool {
        self.0 & kind.bit() != 0
    }

    /// Add `kind`.
    pub fn insert(&mut self, kind: HookKind) {
        self.0 |= kind.bit();
    }

    /// Remove `kind`.
    pub fn remove(&mut self, kind: HookKind) {
        self.0 &= !kind.bit();
    }
}

/// A typed hook request.
///
/// The request is host-to-plugin data. It has no detached signature and no
/// store handle: the plugin only ever sees the fields below.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "hook", rename_all = "kebab-case")]
pub enum HookRequest {
    /// A slash command the local author typed.
    Command {
        /// The command name, without the leading slash.
        name: String,
        /// The arguments after the command name.
        args: Vec<String>,
        /// The invoking user's author id. Data, not authority: the plugin
        /// cannot choose who a reaction is attributed to.
        author: String,
        /// The channel the command was typed in.
        channel: String,
    },
    /// Text to decorate with render hints.
    Decorate {
        /// The text the user can already see.
        text: String,
        /// Hints the host already has, for the plugin to extend.
        hints: Vec<String>,
    },
    /// A notification rule evaluation.
    Notify {
        /// A short description of the event, never an importable body.
        event: String,
        /// The channel the event belongs to.
        channel: String,
        /// The mentions carried by the event.
        mentions: Vec<String>,
    },
    /// A scheduled job tick.
    Schedule {
        /// The job name the plugin registered.
        job: String,
    },
    /// A moderation suggestion request.
    Moderate {
        /// A short description of the event to judge.
        event: String,
    },
}

impl HookRequest {
    /// Which hook point this request is for.
    pub const fn kind(&self) -> HookKind {
        match self {
            Self::Command { .. } => HookKind::Command,
            Self::Decorate { .. } => HookKind::Decorate,
            Self::Notify { .. } => HookKind::Notify,
            Self::Schedule { .. } => HookKind::Schedule,
            Self::Moderate { .. } => HookKind::Moderate,
        }
    }
}

/// A typed hook reply.
///
/// Every field is plain data. There is deliberately no `signature`, no
/// `sign_as`/`author` and no `event`/`event_body` field: the host can only ever
/// read a string or a list of strings here, so a plugin cannot hand the daemon
/// something to sign or append. See the module docs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookReply {
    /// The hook this reply answers.
    pub kind: HookKind,
    /// The reply body, selected by the hook kind.
    pub payload: ReplyPayload,
}

impl HookReply {
    /// Build a reply for `kind`.
    pub const fn new(kind: HookKind, payload: ReplyPayload) -> Self {
        Self { kind, payload }
    }
}

/// The data-only body of a [`HookReply`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ReplyPayload {
    /// A reaction the daemon may apply as the invoking author.
    ///
    /// There is intentionally no text field: a command cannot suggest a
    /// message, so a future implementer has nothing here to pass to
    /// `post_message`.
    Command {
        /// The emoji to add to the message the user replied to, or `None` for
        /// "no action".
        reaction: Option<String>,
    },
    /// Render hints for the text.
    Decorate {
        /// Hints, applied in order.
        hints: Vec<String>,
    },
    /// Whether the event should notify.
    Notify {
        /// The plugin's suggestion.
        notify: bool,
    },
    /// Whether a scheduled job was accepted.
    Schedule {
        /// The plugin's acknowledgement.
        accepted: bool,
    },
    /// A moderation suggestion.
    Moderate {
        /// Advisory text, or `None` for "no opinion".
        suggestion: Option<String>,
    },
}

/// The guild's runtime grant for hook dispatch.
///
/// Admission already narrowed a plugin's declared capabilities with the
/// `PolicyFloor` allowlist. This value is the second, independent gate a guild
/// can tighten at dispatch time, and it can also disable a hook kind outright
/// (the roadmap's "a guild can disable any hook").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HookGrants {
    /// Capabilities the guild currently grants to plugin hooks.
    pub allowed_capabilities: CapabilitySet,
    /// Hook kinds the guild has disabled.
    pub disabled: HookKindSet,
}

impl HookGrants {
    /// Grant every capability and disable no hook. The caller still has to have
    /// admitted the plugin, which already applied the `PolicyFloor` allowlist.
    pub const fn all() -> Self {
        Self {
            allowed_capabilities: CapabilitySet::all(),
            disabled: HookKindSet::EMPTY,
        }
    }

    /// Grant exactly `allowed_capabilities`.
    pub const fn with_allowed_capabilities(allowed_capabilities: CapabilitySet) -> Self {
        Self {
            allowed_capabilities,
            disabled: HookKindSet::EMPTY,
        }
    }

    /// Disable one hook kind.
    pub fn disable(&mut self, kind: HookKind) {
        self.disabled.insert(kind);
    }
}

/// Why a plugin did not receive a hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkipReason {
    /// The guild disabled this hook kind.
    HookDisabled,
    /// The plugin's manifest does not declare the capability the hook needs.
    CapabilityNotDeclared {
        /// The capability the hook requires.
        required: Capability,
    },
    /// The guild policy does not currently grant the capability the hook needs.
    CapabilityNotGranted {
        /// The capability the hook requires.
        required: Capability,
    },
    /// The plugin is registered but not started.
    NotRunning,
    /// The plugin failed earlier and is disabled until an explicit restart.
    Disabled {
        /// The recorded failure reason.
        reason: String,
    },
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HookDisabled => f.write_str("hook is disabled by guild policy"),
            Self::CapabilityNotDeclared { required } => {
                write!(f, "plugin does not declare capability {required}")
            }
            Self::CapabilityNotGranted { required } => {
                write!(f, "guild policy does not grant capability {required}")
            }
            Self::NotRunning => f.write_str("plugin is not running"),
            Self::Disabled { reason } => write!(f, "plugin is disabled after a failure: {reason}"),
        }
    }
}

/// What one plugin did with a dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DispatchOutcome {
    /// The plugin answered with a data-only reply.
    Replied(HookReply),
    /// The plugin was gated out, with the reason recorded.
    Skipped(SkipReason),
    /// The plugin exceeded the wall-clock budget and was killed.
    HookTimeout {
        /// The plugin id.
        plugin: String,
        /// The budget it exceeded, in milliseconds.
        wall_clock_ms: u64,
    },
    /// The plugin failed; it is now disabled and the next plugin still runs.
    Failed {
        /// The plugin id.
        plugin: String,
        /// The failure reason.
        reason: String,
    },
}

/// One plugin's result within a [`DispatchReport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDispatch {
    /// The plugin id.
    pub plugin: String,
    /// What happened.
    pub outcome: DispatchOutcome,
}

/// The result of dispatching one hook to every registered plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchReport {
    /// The hook that was dispatched.
    pub kind: HookKind,
    /// One entry per plugin, in dispatch order.
    pub entries: Vec<PluginDispatch>,
}

impl DispatchReport {
    /// The replies that came back, in dispatch order.
    pub fn replies(&self) -> impl Iterator<Item = (&str, &HookReply)> {
        self.entries
            .iter()
            .filter_map(|entry| match &entry.outcome {
                DispatchOutcome::Replied(reply) => Some((entry.plugin.as_str(), reply)),
                _ => None,
            })
    }
}
