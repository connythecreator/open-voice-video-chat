//! Capture sources: the webcam and screen abstractions and synthetic sources.

use serde::{Deserialize, Serialize};

use crate::frame::{PixelFormat, VideoFrame};
use crate::{MAX_VIDEO_DIMENSION, Result, VideoError};

/// Camera capture tuning.
///
/// The backends ask the driver for this size and rate and then report what the
/// driver actually chose. A driver may clamp to its nearest mode, so the
/// [`SourceInfo`] on the opened source, not these values, is the truth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CameraSettings {
    /// Requested width in pixels; even and non-zero.
    pub width: u32,
    /// Requested height in pixels; even and non-zero.
    pub height: u32,
    /// Requested frames per second; non-zero.
    pub frame_rate: u32,
}

impl Default for CameraSettings {
    fn default() -> Self {
        Self {
            width: 640,
            height: 480,
            frame_rate: 30,
        }
    }
}

impl CameraSettings {
    /// Reject a size a capture backend would refuse or cannot hold.
    pub fn validate(&self) -> Result<()> {
        if self.width == 0
            || self.height == 0
            || self.width > MAX_VIDEO_DIMENSION
            || self.height > MAX_VIDEO_DIMENSION
        {
            return Err(VideoError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err(VideoError::OddDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if self.frame_rate == 0 || self.frame_rate > 120 {
            return Err(VideoError::Capture(format!(
                "camera frame rate must be 1 to 120 fps, got {}",
                self.frame_rate
            )));
        }
        Ok(())
    }
}

/// Whether the frames come from a camera or from the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceKind {
    Camera,
    Screen,
}

/// What a source produces, which a receiver needs before it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceInfo {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    pub kind: SourceKind,
}

impl SourceInfo {
    pub fn frame_rate(&self) -> f64 {
        if self.frame_rate_den == 0 {
            0.0
        } else {
            f64::from(self.frame_rate_num) / f64::from(self.frame_rate_den)
        }
    }
}

/// Convert a frame interval (seconds per frame) into a frame rate.
///
/// V4L2 reports `params.interval` as a fraction of a second, so a 30 fps
/// camera returns `1/30`. `SourceInfo` stores frames per second, so the
/// numerator and denominator swap. Keeping the interval in place made a
/// 30 fps camera read as 1/30 fps and the encoder wait seconds per frame.
pub const fn rate_from_interval(interval_num: u32, interval_den: u32) -> (u32, u32) {
    (interval_den, interval_num)
}

/// A live frame producer. `next_frame` returns `None` when the source ends.
pub trait VideoSource {
    fn info(&self) -> &SourceInfo;
    fn next_frame(&mut self) -> Result<Option<VideoFrame>>;
}

/// A deterministic source for tests, previews and the no-camera build.
///
/// A camera source draws a moving bar, a screen source draws a changing
/// checkerboard, so a preview and a checksum can tell frames apart.
pub struct SyntheticSource {
    info: SourceInfo,
    frame: u64,
    max_frames: Option<u64>,
}

impl SyntheticSource {
    pub fn camera(width: u32, height: u32) -> Self {
        Self::new(width, height, SourceKind::Camera)
    }

    pub fn screen(width: u32, height: u32) -> Self {
        Self::new(width, height, SourceKind::Screen)
    }

    fn new(width: u32, height: u32, kind: SourceKind) -> Self {
        Self {
            info: SourceInfo {
                width,
                height,
                format: PixelFormat::Rgba,
                frame_rate_num: 30,
                frame_rate_den: 1,
                kind,
            },
            frame: 0,
            max_frames: None,
        }
    }

    pub fn with_frames(mut self, frames: u64) -> Self {
        self.max_frames = Some(frames);
        self
    }

    pub fn with_frame_rate(mut self, numerator: u32, denominator: u32) -> Self {
        if numerator > 0 && denominator > 0 {
            self.info.frame_rate_num = numerator;
            self.info.frame_rate_den = denominator;
        }
        self
    }
}

impl<T: VideoSource + ?Sized> VideoSource for Box<T> {
    fn info(&self) -> &SourceInfo {
        (**self).info()
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        (**self).next_frame()
    }
}

impl VideoSource for SyntheticSource {
    fn info(&self) -> &SourceInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        if self.max_frames.is_some_and(|max| self.frame >= max) {
            return Ok(None);
        }
        let width = self.info.width as usize;
        let height = self.info.height as usize;
        let mut data = vec![0u8; width * height * 4];
        for row in 0..height {
            for column in 0..width {
                let value = match self.info.kind {
                    SourceKind::Camera => {
                        let bar = (self.frame as usize * 7) % width.max(1);
                        let bar_width = (width / 8).max(1);
                        if column >= bar && column < bar + bar_width {
                            235
                        } else {
                            24
                        }
                    }
                    SourceKind::Screen => {
                        if ((column / 16) + (row / 16) + (self.frame as usize / 2))
                            .is_multiple_of(2)
                        {
                            220
                        } else {
                            40
                        }
                    }
                };
                let index = (row * width + column) * 4;
                data[index] = value;
                data[index + 1] = value;
                data[index + 2] = value;
                data[index + 3] = 255;
            }
        }
        let numerator = u64::from(self.info.frame_rate_num.max(1));
        let denominator = u64::from(self.info.frame_rate_den.max(1));
        let timestamp_us = self
            .frame
            .saturating_mul(1_000_000)
            .saturating_mul(denominator)
            / numerator;
        self.frame = self.frame.saturating_add(1);
        Ok(Some(VideoFrame::new(
            self.info.width,
            self.info.height,
            PixelFormat::Rgba,
            data,
            timestamp_us,
        )?))
    }
}

#[cfg(test)]
mod tests {
    use super::{CameraSettings, SourceKind, SyntheticSource, VideoSource, rate_from_interval};

    #[test]
    fn camera_settings_validate_size_and_rate() {
        CameraSettings::default().validate().expect("defaults");
        assert!(
            CameraSettings {
                width: 641,
                ..CameraSettings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            CameraSettings {
                height: 0,
                ..CameraSettings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            CameraSettings {
                frame_rate: 0,
                ..CameraSettings::default()
            }
            .validate()
            .is_err()
        );
        assert!(
            CameraSettings {
                frame_rate: 121,
                ..CameraSettings::default()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn a_camera_source_reports_camera_and_advances_timestamps() {
        let mut source = SyntheticSource::camera(64, 48);
        assert_eq!(source.info().kind, SourceKind::Camera);
        let first = source.next_frame().expect("frame").expect("frame");
        let second = source.next_frame().expect("frame").expect("frame");
        assert_eq!(first.timestamp_us, 0);
        assert!(second.timestamp_us > first.timestamp_us);
    }

    #[test]
    fn a_screen_source_reports_screen() {
        let source = SyntheticSource::screen(80, 60);
        assert_eq!(source.info().kind, SourceKind::Screen);
        assert_eq!(source.info().width, 80);
        assert_eq!(source.info().height, 60);
    }

    #[test]
    fn the_synthetic_frame_has_the_declared_size_and_format() {
        let mut source = SyntheticSource::camera(6, 4);
        let frame = source.next_frame().expect("frame").expect("frame");
        assert_eq!(frame.width, 6);
        assert_eq!(frame.height, 4);
        assert_eq!(frame.data.len(), 6 * 4 * 4);
    }

    #[test]
    fn a_source_with_a_frame_limit_stops() {
        let mut source = SyntheticSource::camera(4, 2).with_frames(2);
        assert!(source.next_frame().expect("frame").is_some());
        assert!(source.next_frame().expect("frame").is_some());
        assert!(source.next_frame().expect("frame").is_none());
    }

    #[test]
    fn a_frame_interval_becomes_a_frame_rate() {
        assert_eq!(rate_from_interval(1, 30), (30, 1));
        assert_eq!(rate_from_interval(1, 15), (15, 1));
        assert_eq!(rate_from_interval(1, 5), (5, 1));
        assert_eq!(rate_from_interval(1001, 30_000), (30_000, 1001));
    }
}
