//! The error taxonomy shared by the daemon, the IPC boundary and the
//! frontends.
//!
//! The point of the taxonomy is that a transient network condition is not
//! presented as an application failure, and an unexpected internal failure is
//! not hidden in the same red banner as "that peer went offline". The class is
//! decided where the error is known, at the daemon emission site, and travels
//! with the message instead of being guessed from the text in a UI.

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::model::GuildId;

/// What kind of condition a diagnostic describes.
///
/// The order is also the display order from most to least severe. `Bug` is the
/// only class that asks the user to report anything; the rest are states the
/// software is expected to handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ErrorClass {
    /// An unexpected internal failure, invariant violation, impossible state,
    /// unwrap or parse failure, or a protocol bug. Log it with context and ask
    /// for a bug report naming the log file.
    Bug,
    /// A transient transport or runtime condition: a network loss, peer
    /// offline, timeout, relay unavailable, busy port or audio device that
    /// would not open. Expected and retryable, never a bug report.
    Operational,
    /// The request or input named something that does not exist, used an
    /// unsupported operation, or was otherwise refused because of what the
    /// user asked for.
    User,
    /// A signature, replay, session, membership or permission rejection. The
    /// protocol refused the frame rather than the program failing.
    Security,
    /// A guild policy or configuration floor refused or restricted the
    /// operation.
    Policy,
}

impl ErrorClass {
    /// The lowercase label used in the log, the CLI and the frontend alerts.
    pub fn label(self) -> &'static str {
        match self {
            ErrorClass::Bug => "bug",
            ErrorClass::Operational => "operational",
            ErrorClass::User => "user",
            ErrorClass::Security => "security",
            ErrorClass::Policy => "policy",
        }
    }

    /// Whether this class asks the user to report a defect.
    pub fn is_bug(self) -> bool {
        matches!(self, ErrorClass::Bug)
    }

    /// What may legitimately cause a condition in this class.
    ///
    /// The product target is that every surfaced error is caused by the user
    /// or by something outside the app (the network, a device or the operating
    /// system). `Bug` is the only class that names an internal defect, so its
    /// count is the defect rate, not normal operation.
    ///
    /// This is the expected cause, not proof. A bug can surface as an
    /// `Operational` error: a retry loop, a race, a counter or a state machine
    /// can look like a network or device condition. An operational code that
    /// recurs without a matching external event must be triaged as a defect,
    /// not written off.
    pub fn expected_cause(self) -> &'static str {
        match self {
            ErrorClass::Bug => "internal defect (target zero)",
            ErrorClass::Operational => "network, device or operating system",
            ErrorClass::User => "user input",
            ErrorClass::Security => "protocol or trust boundary",
            ErrorClass::Policy => "commune policy",
        }
    }

    /// Classify a core error.
    ///
    /// Not found and invalid input are user conditions; signature, decoding
    /// and corrupt-log failures are security rejections; a storage backend
    /// failing is an operational condition. I/O is split by its [`ErrorKind`],
    /// because a dropped connection and a permission error deserve different
    /// advice. Only an impossible id remains a bug.
    ///
    /// [`ErrorKind`]: std::io::ErrorKind
    pub fn from_core_error(error: &CoreError) -> Self {
        match error {
            CoreError::NotFound(_) | CoreError::InvalidInput(_) | CoreError::InvalidId(_) => {
                ErrorClass::User
            }
            CoreError::EventTooLarge(_) => ErrorClass::User,
            CoreError::InvalidSignature
            | CoreError::Signature(_)
            | CoreError::HybridSignature(_)
            | CoreError::EventSignatureTooLarge(_) => ErrorClass::Security,
            // Bytes that do not decode were refused at the trust boundary;
            // they are not evidence of a defect in this binary.
            CoreError::Postcard(_) => ErrorClass::Security,
            // A log that fails its own checks has been damaged or tampered
            // with, so it is refused rather than reported as a bug.
            CoreError::CorruptLog { .. } => ErrorClass::Security,
            // A backend failure is a runtime condition the daemon can report
            // and retry.
            CoreError::Backend(_) => ErrorClass::Operational,
            CoreError::Io(error) => io_class(error.kind()),
            CoreError::InvalidEventId => ErrorClass::Bug,
        }
    }
}

/// Classify an I/O error by the condition it names.
///
/// A dropped connection, a timeout or a non-blocking retry is normal operation.
/// A missing path, a permission denial, a full or read-only disk and a busy
/// device are the environment, not a defect: they are `Operational` and the
/// caller can retry or explain them. Corrupt bytes are a trust-boundary
/// rejection, not a bug. Only an unknown I/O condition stays `Bug`, because it
/// has no expected external cause and needs investigation.
fn io_class(kind: std::io::ErrorKind) -> ErrorClass {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::ConnectionReset
        | ErrorKind::ConnectionAborted
        | ErrorKind::ConnectionRefused
        | ErrorKind::BrokenPipe
        | ErrorKind::NotConnected
        | ErrorKind::TimedOut
        | ErrorKind::WouldBlock
        | ErrorKind::Interrupted
        | ErrorKind::UnexpectedEof
        | ErrorKind::AddrInUse
        | ErrorKind::AddrNotAvailable
        | ErrorKind::NotFound
        | ErrorKind::PermissionDenied
        | ErrorKind::AlreadyExists
        | ErrorKind::NotADirectory
        | ErrorKind::IsADirectory
        | ErrorKind::DirectoryNotEmpty
        | ErrorKind::FileTooLarge
        | ErrorKind::ResourceBusy
        | ErrorKind::ExecutableFileBusy
        | ErrorKind::Deadlock
        | ErrorKind::CrossesDevices
        | ErrorKind::TooManyLinks
        | ErrorKind::ArgumentListTooLong
        | ErrorKind::Unsupported
        | ErrorKind::OutOfMemory
        | ErrorKind::ReadOnlyFilesystem
        | ErrorKind::StorageFull
        | ErrorKind::QuotaExceeded
        | ErrorKind::InvalidFilename
        | ErrorKind::InvalidInput => ErrorClass::Operational,
        // Bytes that do not decode are refused at the trust boundary. They are
        // external corruption or tampering, not an internal defect.
        ErrorKind::InvalidData => ErrorClass::Security,
        // A catch-all condition has no expected external cause yet; surface it
        // so it can be triaged instead of hidden as routine operation.
        _ => ErrorClass::Bug,
    }
}

impl std::fmt::Display for ErrorClass {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

/// A classified error message that can cross the daemon boundary.
///
/// `message` is the text the daemon already surfaces. The other fields add the
/// class, the guild and a short context label, plus where to find the log. The
/// payload deliberately carries no keys, media bytes, attachment contents or
/// configuration secrets: the daemon log writer only serialises these fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    pub class: ErrorClass,
    pub message: String,
    /// The guild the condition belongs to, when it is guild-scoped.
    pub guild_id: Option<GuildId>,
    /// A short stable label for the site that reported it, for example
    /// `"webrtc media"` or `"resume network"`.
    pub context: Option<String>,
    /// Where the daemon wrote the full diagnostic line, when known.
    pub log_path: Option<String>,
    /// A stable action hint, for example "report this bug with the log file".
    pub report_hint: Option<String>,
}

impl Default for Diagnostic {
    fn default() -> Self {
        Self {
            class: ErrorClass::Operational,
            message: String::new(),
            guild_id: None,
            context: None,
            log_path: None,
            report_hint: None,
        }
    }
}

impl Diagnostic {
    pub fn new(class: ErrorClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
            ..Self::default()
        }
    }

    pub fn bug(message: impl Into<String>) -> Self {
        Self::new(ErrorClass::Bug, message)
    }

    pub fn operational(message: impl Into<String>) -> Self {
        Self::new(ErrorClass::Operational, message)
    }

    pub fn user(message: impl Into<String>) -> Self {
        Self::new(ErrorClass::User, message)
    }

    pub fn security(message: impl Into<String>) -> Self {
        Self::new(ErrorClass::Security, message)
    }

    pub fn policy(message: impl Into<String>) -> Self {
        Self::new(ErrorClass::Policy, message)
    }

    pub fn with_guild(mut self, guild_id: Option<GuildId>) -> Self {
        self.guild_id = guild_id;
        self
    }

    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = Some(context.into());
        self
    }

    pub fn with_log_path(mut self, log_path: impl Into<String>) -> Self {
        self.log_path = Some(log_path.into());
        self
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.report_hint = Some(hint.into());
        self
    }

    /// A one-line rendering for a frontend alert.
    ///
    /// A bug names the log file because that is the only actionable part of an
    /// internal failure; the other classes stay short.
    pub fn alert(&self) -> String {
        match (&self.class, &self.log_path) {
            (ErrorClass::Bug, Some(path)) => {
                format!("{} (log: {path})", self.message)
            }
            _ => self.message.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_five_classes_have_stable_labels_and_severity_order() {
        let table = [
            (ErrorClass::Bug, "bug"),
            (ErrorClass::Operational, "operational"),
            (ErrorClass::User, "user"),
            (ErrorClass::Security, "security"),
            (ErrorClass::Policy, "policy"),
        ];
        for (class, label) in table {
            assert_eq!(class.label(), label);
            assert_eq!(class.to_string(), label);
        }
        assert!(ErrorClass::Bug < ErrorClass::Operational);
        assert!(ErrorClass::Operational < ErrorClass::User);
        assert!(ErrorClass::Bug.is_bug());
        assert!(!ErrorClass::Operational.is_bug());
    }

    #[test]
    fn core_errors_map_to_the_taxonomy() {
        let table = [
            (CoreError::NotFound("guild".to_string()), ErrorClass::User),
            (CoreError::InvalidInput("bad".to_string()), ErrorClass::User),
            (CoreError::InvalidId("id".to_string()), ErrorClass::User),
            (CoreError::EventTooLarge(9), ErrorClass::User),
            (CoreError::InvalidSignature, ErrorClass::Security),
            (
                CoreError::Backend("db".to_string()),
                ErrorClass::Operational,
            ),
            (CoreError::InvalidEventId, ErrorClass::Bug),
            (
                CoreError::CorruptLog {
                    path: std::path::PathBuf::from("/tmp/log"),
                    reason: "torn".to_string(),
                },
                ErrorClass::Security,
            ),
        ];
        for (error, expected) in table {
            assert_eq!(ErrorClass::from_core_error(&error), expected, "{error}");
        }

        let postcard: CoreError = postcard::from_bytes::<u32>(&[]).unwrap_err().into();
        assert_eq!(ErrorClass::from_core_error(&postcard), ErrorClass::Security);

        for (kind, expected) in [
            (std::io::ErrorKind::TimedOut, ErrorClass::Operational),
            (std::io::ErrorKind::ConnectionReset, ErrorClass::Operational),
            (std::io::ErrorKind::UnexpectedEof, ErrorClass::Operational),
            // The environment is not a defect.
            (std::io::ErrorKind::NotFound, ErrorClass::Operational),
            (
                std::io::ErrorKind::PermissionDenied,
                ErrorClass::Operational,
            ),
            (std::io::ErrorKind::StorageFull, ErrorClass::Operational),
            (
                std::io::ErrorKind::ReadOnlyFilesystem,
                ErrorClass::Operational,
            ),
            (std::io::ErrorKind::FileTooLarge, ErrorClass::Operational),
            (std::io::ErrorKind::ResourceBusy, ErrorClass::Operational),
            // Corrupt bytes are refused at the trust boundary.
            (std::io::ErrorKind::InvalidData, ErrorClass::Security),
            // An unknown condition has no expected external cause.
            (std::io::ErrorKind::Other, ErrorClass::Bug),
        ] {
            let io: CoreError = std::io::Error::new(kind, "io").into();
            assert_eq!(
                ErrorClass::from_core_error(&io),
                expected,
                "io kind {kind:?}"
            );
        }
    }

    #[test]
    fn every_class_names_its_expected_cause() {
        assert_eq!(
            ErrorClass::Bug.expected_cause(),
            "internal defect (target zero)"
        );
        assert_eq!(
            ErrorClass::Operational.expected_cause(),
            "network, device or operating system"
        );
        assert_eq!(ErrorClass::User.expected_cause(), "user input");
        assert_eq!(
            ErrorClass::Security.expected_cause(),
            "protocol or trust boundary"
        );
        assert_eq!(ErrorClass::Policy.expected_cause(), "commune policy");
    }

    #[test]
    fn a_bug_alert_names_the_log_and_a_notice_does_not() {
        let bug = Diagnostic::bug("an impossible state")
            .with_guild(Some(GuildId([3u8; 32])))
            .with_context("test")
            .with_log_path("/tmp/ovvc/daemon.log");
        assert_eq!(
            bug.alert(),
            "an impossible state (log: /tmp/ovvc/daemon.log)"
        );
        assert_eq!(bug.class, ErrorClass::Bug);
        assert_eq!(bug.guild_id, Some(GuildId([3u8; 32])));
        assert_eq!(bug.context.as_deref(), Some("test"));

        let notice = Diagnostic::operational("peer offline");
        assert_eq!(notice.alert(), "peer offline");
        assert!(notice.log_path.is_none());
        assert!(!notice.class.is_bug());
    }

    #[test]
    fn the_default_class_is_operational_not_bug() {
        assert_eq!(Diagnostic::default().class, ErrorClass::Operational);
    }
}
