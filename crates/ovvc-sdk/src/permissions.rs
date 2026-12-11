//! The local author's effective permission bits in one channel.
//!
//! The values are the frozen [`ovvc_core::Permission`] bits. A caller must test
//! a bit with [`Permissions::contains`] and never compare the whole mask: the
//! founder and an administrator answer `u64::MAX`, and a later release may add
//! a bit this crate does not name yet.

/// The effective permission bits the attached daemon reports for its author.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Permissions(u64);

impl Permissions {
    /// Wrap raw bits, for example the value a test or a log recorded.
    pub fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    /// The raw bitset, for logging or a diagnostic display.
    pub fn bits(self) -> u64 {
        self.0
    }

    /// Whether every bit in `bits` is set.
    ///
    /// `bits` is one [`ovvc_core::Permission`] constant or a union of them.
    pub fn contains(self, bits: u64) -> bool {
        self.0 & bits == bits
    }

    /// Whether the author bypasses channel overrides.
    ///
    /// The founder and an administrator both answer `u64::MAX`, so this is
    /// true for either.
    pub fn is_administrator(self) -> bool {
        self.contains(ovvc_core::Permission::ADMINISTRATOR)
    }
}
