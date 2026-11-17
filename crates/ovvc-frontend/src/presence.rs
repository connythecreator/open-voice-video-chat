//! The words and glyphs a presence status uses in every frontend.

use ovvc_control::PresenceStatus;

/// A presence status with its presentation spellings.
///
/// The CLI accepts a few aliases (`busy`, `invisible`) that the canonical
/// `name()` does not emit, so a value parsed from a command always prints as
/// the short form the frontends show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Presence(PresenceStatus);

impl Presence {
    pub const ALL: [Presence; 4] = [
        Presence(PresenceStatus::Online),
        Presence(PresenceStatus::Away),
        Presence(PresenceStatus::DoNotDisturb),
        Presence(PresenceStatus::Offline),
    ];

    pub const fn new(status: PresenceStatus) -> Self {
        Self(status)
    }

    pub const fn status(self) -> PresenceStatus {
        self.0
    }

    /// The canonical lowercase name. `dnd` is the short spelling every
    /// frontend already printed rather than `do-not-disturb`.
    pub const fn name(self) -> &'static str {
        match self.0 {
            PresenceStatus::Online => "online",
            PresenceStatus::Away => "away",
            PresenceStatus::DoNotDisturb => "dnd",
            PresenceStatus::Offline => "offline",
        }
    }

    /// The single-character marker used beside a name.
    pub const fn glyph(self) -> &'static str {
        match self.0 {
            PresenceStatus::Online => "*",
            PresenceStatus::Away => "~",
            PresenceStatus::DoNotDisturb => "!",
            PresenceStatus::Offline => "-",
        }
    }

    /// Parse a user-entered presence name. The aliases are the ones the CLI
    /// documented before this moved here, so existing scripts keep working.
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "online" => Some(Presence(PresenceStatus::Online)),
            "away" => Some(Presence(PresenceStatus::Away)),
            "dnd" | "busy" | "do-not-disturb" => Some(Presence(PresenceStatus::DoNotDisturb)),
            "offline" | "invisible" => Some(Presence(PresenceStatus::Offline)),
            _ => None,
        }
    }
}

impl From<PresenceStatus> for Presence {
    fn from(status: PresenceStatus) -> Self {
        Self(status)
    }
}

impl From<Presence> for PresenceStatus {
    fn from(presence: Presence) -> Self {
        presence.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_status_has_a_name_and_a_glyph() {
        assert_eq!(Presence::from(PresenceStatus::Online).name(), "online");
        assert_eq!(Presence::from(PresenceStatus::Away).name(), "away");
        assert_eq!(Presence::from(PresenceStatus::DoNotDisturb).name(), "dnd");
        assert_eq!(Presence::from(PresenceStatus::Offline).name(), "offline");

        assert_eq!(Presence::from(PresenceStatus::Online).glyph(), "*");
        assert_eq!(Presence::from(PresenceStatus::Away).glyph(), "~");
        assert_eq!(Presence::from(PresenceStatus::DoNotDisturb).glyph(), "!");
        assert_eq!(Presence::from(PresenceStatus::Offline).glyph(), "-");
    }

    #[test]
    fn aliases_parse_to_the_canonical_status() {
        assert_eq!(
            Presence::parse("Busy"),
            Some(Presence::new(PresenceStatus::DoNotDisturb))
        );
        assert_eq!(
            Presence::parse("do-not-disturb").map(Presence::status),
            Some(PresenceStatus::DoNotDisturb)
        );
        assert_eq!(
            Presence::parse("invisible").map(Presence::status),
            Some(PresenceStatus::Offline)
        );
        assert_eq!(Presence::parse("dnd").map(Presence::name), Some("dnd"));
        assert_eq!(Presence::parse("lurking"), None);
    }

    #[test]
    fn the_status_round_trips() {
        for presence in Presence::ALL {
            assert_eq!(Presence::parse(presence.name()), Some(presence));
            assert_eq!(PresenceStatus::from(presence), presence.status());
        }
    }
}
