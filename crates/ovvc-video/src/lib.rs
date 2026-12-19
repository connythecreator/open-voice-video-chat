//! Video capture, conversion and encoding for ovvc.
//!
//! The crate is deliberately UI-free, transport-free and codec-agnostic at its
//! core: a [`VideoSource`] produces frames, the [`VideoPipeline`] converts them
//! to the encoder's format and hands them to a [`VideoEncoder`]. The webcam
//! backend lives behind the `v4l2` feature, and a codec is plugged in by the
//! caller.
//!
//! [`VideoSource`]: source::VideoSource
//! [`VideoPipeline`]: pipeline::VideoPipeline
//! [`VideoEncoder`]: pipeline::VideoEncoder

pub mod error;
pub mod frame;
pub mod pipeline;
pub mod source;

/// The pure-Rust AV1 encoder.
#[cfg(feature = "av1")]
pub mod rav1e_encoder;

#[cfg(feature = "av1")]
pub use rav1e_encoder::{Rav1eEncoder, Rav1eSettings};

/// The out-of-line FFmpeg encoder and the automatic FFmpeg-or-rav1e choice.
#[cfg(feature = "ffmpeg")]
pub mod ffmpeg_encoder;

#[cfg(feature = "ffmpeg")]
pub use ffmpeg_encoder::{AutoEncoder, FfmpegEncoder, FfmpegSettings, ffmpeg_supports_encoder};

/// The out-of-line VP9/AV1 decoder used by a frontend preview.
#[cfg(feature = "ffmpeg")]
pub mod decoder;

#[cfg(feature = "ffmpeg")]
pub use decoder::{DecoderPixelFormat, DecoderSettings, VideoDecoder};

/// The Linux V4L2 webcam source.
#[cfg(all(target_os = "linux", feature = "v4l2"))]
pub mod v4l2;

#[cfg(all(target_os = "linux", feature = "v4l2"))]
pub use v4l2::V4l2Camera;

/// The Windows Media Foundation webcam source.
#[cfg(windows)]
pub mod media_foundation;

#[cfg(windows)]
pub use media_foundation::MediaFoundationCamera;

/// Screen capture sources, with an FFmpeg worker for X11 and Windows.
pub mod screen;

/// The native Windows GDI screen grabber.
#[cfg(windows)]
mod gdi_screen;

/// Wayland screen capture through the xdg-desktop-portal ScreenCast session.
#[cfg(target_os = "linux")]
pub mod portal_screen;

pub use screen::{
    FfmpegScreenSource, ScreenSettings, ScreenStopper, is_wayland, open_screen,
    open_screen_with_stopper,
};

#[cfg(target_os = "linux")]
pub use portal_screen::PortalScreenSource;

pub use error::{MAX_VIDEO_FRAME_BYTES, Result, VideoError};
pub use frame::{MAX_VIDEO_DIMENSION, PixelFormat, VideoFrame};
pub use pipeline::{
    EncodedUnit, EncoderStats, PassthroughEncoder, VideoEncoder, VideoPacket, VideoPipeline,
};
pub use source::{CameraSettings, SourceInfo, SourceKind, SyntheticSource, VideoSource};
