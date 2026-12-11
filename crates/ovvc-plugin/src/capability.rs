//! What a plugin may ask the host for.
//!
//! A capability is a declaration, not a granted right: the manifest lists what
//! a plugin needs, the policy floor decides which declarations it will accept,
//! and the sandbox profile decides which of the accepted ones it can actually
//! honour. Nothing here enforces anything on its own.

use std::fmt;

use serde::{Deserialize, Serialize};

/// One named power a plugin can request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[repr(u8)]
#[serde(rename_all = "kebab-case")]
pub enum Capability {
    /// Read the channel transcript the user can already see.
    ReadMessages,
    /// Contribute messages and other events as its own author identity.
    SendMessages,
    /// Read the roster of the guilds the user is in.
    ReadMembers,
    /// Keep durable state under the plugin's own directory.
    Storage,
    /// Open outbound and inbound sockets.
    Network,
    /// Draw a panel or window in the client.
    Ui,
}

impl Capability {
    /// Every capability, in the canonical order the manifest encodes them.
    pub const ALL: [Self; 6] = [
        Self::ReadMessages,
        Self::SendMessages,
        Self::ReadMembers,
        Self::Storage,
        Self::Network,
        Self::Ui,
    ];

    /// The kebab-case name used in a manifest.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadMessages => "read-messages",
            Self::SendMessages => "send-messages",
            Self::ReadMembers => "read-members",
            Self::Storage => "storage",
            Self::Network => "network",
            Self::Ui => "ui",
        }
    }

    /// Parse a manifest name back into a capability.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|cap| cap.as_str() == name)
    }

    const fn bit(self) -> u8 {
        1u8 << (self as u8)
    }
}

impl fmt::Display for Capability {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A set of capabilities, encoded as the sorted list of its names.
///
/// The bitset keeps the type `Copy` and makes subset checks a single mask
/// operation, and the canonical encoding is deterministic because
/// [`Capability::ALL`] fixes the order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash, Serialize, Deserialize)]
#[serde(from = "Vec<Capability>", into = "Vec<Capability>")]
pub struct CapabilitySet(u8);

impl CapabilitySet {
    /// The empty set.
    pub const EMPTY: Self = Self(0);

    /// Every capability.
    pub const fn all() -> Self {
        Self(Self::ALL_MASK)
    }

    const ALL_MASK: u8 = (1u8 << (Capability::ALL.len() as u8)) - 1;

    /// Whether `capability` is in the set.
    pub const fn contains(self, capability: Capability) -> bool {
        self.0 & capability.bit() != 0
    }

    /// Add a capability.
    pub fn insert(&mut self, capability: Capability) {
        self.0 |= capability.bit();
    }

    /// Remove a capability.
    pub fn remove(&mut self, capability: Capability) {
        self.0 &= !capability.bit();
    }

    /// Whether every member of `self` is also in `other`, the check a policy
    /// floor makes against its allowlist.
    pub const fn is_subset(self, other: Self) -> bool {
        self.0 & !other.0 == 0
    }

    /// The capabilities in `self` that are not in `other`.
    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    /// The number of capabilities in the set.
    pub const fn len(self) -> usize {
        self.0.count_ones() as usize
    }

    /// Whether the set is empty.
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Iterate in canonical order.
    pub fn iter(self) -> impl Iterator<Item = Capability> {
        Capability::ALL
            .into_iter()
            .filter(move |capability| self.contains(*capability))
    }
}

impl From<Vec<Capability>> for CapabilitySet {
    fn from(capabilities: Vec<Capability>) -> Self {
        let mut set = Self::EMPTY;
        for capability in capabilities {
            set.insert(capability);
        }
        set
    }
}

impl From<CapabilitySet> for Vec<Capability> {
    fn from(set: CapabilitySet) -> Self {
        set.iter().collect()
    }
}

impl FromIterator<Capability> for CapabilitySet {
    fn from_iter<I: IntoIterator<Item = Capability>>(iter: I) -> Self {
        let mut set = Self::EMPTY;
        for capability in iter {
            set.insert(capability);
        }
        set
    }
}

impl fmt::Display for CapabilitySet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("(none)");
        }
        let mut first = true;
        for capability in self.iter() {
            if !first {
                f.write_str(", ")?;
            }
            first = false;
            write!(f, "{capability}")?;
        }
        Ok(())
    }
}
