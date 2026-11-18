//! Video errors shared by capture, conversion and encoding.

/// Anything the video pipeline refuses.
#[derive(Debug, thiserror::Error)]
pub enum VideoError {
    #[error("invalid video dimensions {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("video dimensions must be even, got {width}x{height}")]
    OddDimensions { width: u32, height: u32 },
    #[error("frame is {got} bytes, expected {expected} for {format} at {width}x{height}")]
    FrameLength {
        format: &'static str,
        width: u32,
        height: u32,
        expected: usize,
        got: usize,
    },
    #[error("frame exceeds the {MAX_VIDEO_FRAME_BYTES}-byte limit")]
    FrameTooLarge,
    #[error("unsupported pixel format {0}")]
    UnsupportedFormat(&'static str),
    #[error("video capture failed: {0}")]
    Capture(String),
    #[error("video encode failed: {0}")]
    Encoder(String),
}

pub type Result<T> = std::result::Result<T, VideoError>;

/// The largest frame the pipeline accepts, so a hostile size cannot allocate
/// unbounded memory.
pub const MAX_VIDEO_FRAME_BYTES: usize = 64 * 1024 * 1024;
