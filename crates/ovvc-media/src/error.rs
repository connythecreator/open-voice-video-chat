//! Errors for voice-call state and media framing.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum MediaError {
    /// No profile survives the intersection of every member's set.
    #[error("no common voice profile")]
    NoCommonCodec,

    /// The channel named by a caller is not a voice channel or is unknown.
    #[error("unknown voice channel")]
    UnknownChannel,

    /// The author is not a member of the call being addressed.
    #[error("author is not in this call")]
    NotInCall,

    /// A media payload exceeds the cap for its context: the packet cap for a
    /// wire packet, or the plaintext cap for a jitter frame.
    #[error("media payload is too large: {0} bytes")]
    PacketTooLarge(usize),

    /// A wire packet does not have a shape this version understands.
    #[error("malformed media packet: {0}")]
    Malformed(String),

    /// The jitter buffer already holds [`crate::jitter::MAX_BUFFERED`] packets.
    #[error("jitter buffer is full")]
    BufferFull,

    /// The active media profile disables video, so a member cannot start the
    /// camera. The message is stable so a frontend can show it verbatim.
    #[error("video is disabled by the low-bandwidth profile")]
    VideoDisabledByProfile,

    /// The active media profile disables screen sharing.
    #[error("screen sharing is disabled by the low-bandwidth profile")]
    ScreenShareDisabledByProfile,
}

pub type Result<T> = std::result::Result<T, MediaError>;
