//! One error taxonomy for every layer the SDK wraps.
//!
//! `ovvc-remote` maps the eight wire error kinds onto a narrower facade shape
//! and `ovvc-ipc` classifies its own. The SDK keeps the wire kind, the
//! taxonomy class and the retry decision in one value, so a caller never has
//! to parse an error string to decide whether a request can be retried.

use std::fmt;

use ovvc_core::ErrorClass;
use ovvc_ipc::{ErrorKind as WireErrorKind, IpcError};
use ovvc_remote::ClientError;

/// The condition an [`Error`] describes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The named guild, channel, member or event does not exist.
    NotFound,
    /// The request or its input was refused as invalid.
    InvalidInput,
    /// A signature, replay or trust-boundary check failed.
    InvalidSignature,
    /// This daemon cannot answer the request.
    Unsupported,
    /// The request deadline elapsed.
    Timeout,
    /// The daemon is not connected to the guild or peer.
    NotConnected,
    /// The transport failed or the daemon is offline.
    Network,
    /// A guild policy or the local floor refused the operation.
    Policy,
    /// The request conflicts with current state. Not produced yet.
    Conflict,
    /// The daemon rate-limited the request. Not produced yet.
    RateLimited,
    /// A write may have committed before the deadline. Never retried by the
    /// SDK; the caller re-reads before deciding.
    Indeterminate,
    /// An internal daemon or SDK failure.
    Internal,
}

impl ErrorKind {
    /// The taxonomy class for this condition.
    pub fn class(self) -> ErrorClass {
        match self {
            ErrorKind::NotFound | ErrorKind::InvalidInput | ErrorKind::Unsupported => {
                ErrorClass::User
            }
            ErrorKind::InvalidSignature => ErrorClass::Security,
            ErrorKind::Timeout | ErrorKind::NotConnected | ErrorKind::Network => {
                ErrorClass::Operational
            }
            ErrorKind::Policy => ErrorClass::Policy,
            ErrorKind::Conflict | ErrorKind::RateLimited => ErrorClass::Operational,
            ErrorKind::Indeterminate | ErrorKind::Internal => ErrorClass::Bug,
        }
    }

    /// Whether a caller may safely retry a request that produced this kind.
    ///
    /// `Indeterminate` is deliberately not retryable on its own: the write may
    /// have committed, so the caller re-reads the event before deciding.
    pub fn retryable(self) -> bool {
        matches!(
            self,
            ErrorKind::Timeout
                | ErrorKind::NotConnected
                | ErrorKind::Network
                | ErrorKind::RateLimited
                | ErrorKind::Conflict
        )
    }
}

/// The SDK's single error value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Error {
    /// What went wrong.
    pub kind: ErrorKind,
    /// The taxonomy class, derived from [`Error::kind`] unless a source error
    /// classified it more precisely.
    pub class: ErrorClass,
    /// A message safe to show a user.
    pub message: String,
    /// Whether a caller may retry. See [`ErrorKind::retryable`].
    pub retryable: bool,
}

impl Error {
    /// Build an error from a condition and a message.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            class: kind.class(),
            message: message.into(),
            retryable: kind.retryable(),
        }
    }

    /// Build an error whose class the source already decided.
    pub(crate) fn classified(
        kind: ErrorKind,
        class: ErrorClass,
        message: impl Into<String>,
    ) -> Self {
        Self {
            kind,
            class,
            message: message.into(),
            retryable: kind.retryable() || class == ErrorClass::Operational,
        }
    }

    /// This daemon cannot answer the request.
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, message)
    }

    /// A request deadline elapsed.
    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Timeout, message)
    }

    /// The named thing does not exist.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }

    /// The request or input was refused.
    pub fn invalid_input(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message)
    }

    /// Whether a caller may retry the request. See [`Error::retryable`].
    pub fn is_retryable(&self) -> bool {
        self.retryable
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<ClientError> for Error {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Core(error) => from_core_error(error),
            ClientError::Network(error) => Self::new(ErrorKind::Network, error.to_string()),
            ClientError::NotConnected(guild_id) => Self::new(
                ErrorKind::NotConnected,
                format!("guild {guild_id} is not connected"),
            ),
            ClientError::Timeout(duration) => {
                Self::new(ErrorKind::Timeout, format!("timed out after {duration:?}"))
            }
        }
    }
}

impl From<IpcError> for Error {
    fn from(error: IpcError) -> Self {
        let kind = match error.kind {
            WireErrorKind::NotFound => ErrorKind::NotFound,
            WireErrorKind::InvalidInput => ErrorKind::InvalidInput,
            WireErrorKind::InvalidSignature => ErrorKind::InvalidSignature,
            WireErrorKind::Network => ErrorKind::Network,
            WireErrorKind::Timeout => ErrorKind::Timeout,
            WireErrorKind::NotConnected => ErrorKind::NotConnected,
            WireErrorKind::Unsupported => ErrorKind::Unsupported,
            WireErrorKind::Internal => ErrorKind::Internal,
        };
        let class = error.class();
        Self {
            kind,
            class,
            message: error.message,
            retryable: kind.retryable(),
        }
    }
}

impl From<ovvc_core::CoreError> for Error {
    fn from(error: ovvc_core::CoreError) -> Self {
        from_core_error(error)
    }
}

fn from_core_error(error: ovvc_core::CoreError) -> Error {
    use ovvc_core::CoreError;
    let class = ErrorClass::from_core_error(&error);
    let kind = match &error {
        CoreError::NotFound(_) => ErrorKind::NotFound,
        CoreError::InvalidInput(_) | CoreError::InvalidId(_) | CoreError::EventTooLarge(_) => {
            ErrorKind::InvalidInput
        }
        CoreError::InvalidSignature
        | CoreError::Signature(_)
        | CoreError::Postcard(_)
        | CoreError::HybridSignature(_)
        | CoreError::EventSignatureTooLarge(_) => ErrorKind::InvalidSignature,
        CoreError::Io(_) => ErrorKind::Network,
        CoreError::Backend(_) => ErrorKind::Internal,
        CoreError::CorruptLog { .. } => ErrorKind::Internal,
        CoreError::InvalidEventId => ErrorKind::Internal,
    };
    Error::classified(kind, class, error.to_string())
}

/// A result carrying the SDK's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
