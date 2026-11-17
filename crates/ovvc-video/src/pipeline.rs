//! The capture to encoder pipeline.

use crate::Result;
use crate::VideoError;
use crate::frame::{PixelFormat, VideoFrame};
use crate::source::{SourceKind, VideoSource};

/// An encoder the pipeline drives. Implementations may be native, pure Rust or
/// a test passthrough; the pipeline only needs I420 in and bytes out.
pub trait VideoEncoder {
    fn codec(&self) -> &'static str;
    fn encode(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<u8>>;
}

/// A codec-free encoder that returns the I420 bytes unchanged.
pub struct PassthroughEncoder;

impl VideoEncoder for PassthroughEncoder {
    fn codec(&self) -> &'static str {
        "raw"
    }

    fn encode(&mut self, frame: &VideoFrame, _keyframe: bool) -> Result<Vec<u8>> {
        if frame.format != PixelFormat::I420 {
            return Err(VideoError::UnsupportedFormat("passthrough needs I420"));
        }
        Ok(frame.data.clone())
    }
}

/// One encoded frame, ready for packetisation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoPacket {
    pub kind: SourceKind,
    pub codec: &'static str,
    pub timestamp_us: u64,
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
    pub payload: Vec<u8>,
}

/// Pull frames from a source, convert them to I420 and encode them.
pub struct VideoPipeline<S, E> {
    source: S,
    encoder: E,
    frames: u64,
    keyframe_interval: u64,
}

impl<S: VideoSource, E: VideoEncoder> VideoPipeline<S, E> {
    pub fn new(source: S, encoder: E) -> Self {
        Self {
            source,
            encoder,
            frames: 0,
            keyframe_interval: 60,
        }
    }

    /// Force a keyframe every `interval` frames. Zero is treated as one.
    pub fn with_keyframe_interval(mut self, interval: u64) -> Self {
        self.keyframe_interval = interval.max(1);
        self
    }

    pub fn encoder(&self) -> &E {
        &self.encoder
    }

    pub fn next_packet(&mut self) -> Result<Option<VideoPacket>> {
        let Some(frame) = self.source.next_frame()? else {
            return Ok(None);
        };
        let i420 = frame.to_i420()?;
        let keyframe = self.frames.is_multiple_of(self.keyframe_interval);
        let payload = self.encoder.encode(&i420, keyframe)?;
        let packet = VideoPacket {
            kind: self.source.info().kind,
            codec: self.encoder.codec(),
            timestamp_us: i420.timestamp_us,
            width: i420.width,
            height: i420.height,
            keyframe,
            payload,
        };
        self.frames = self.frames.saturating_add(1);
        Ok(Some(packet))
    }
}

#[cfg(test)]
mod tests {
    use super::{PassthroughEncoder, VideoEncoder, VideoPacket, VideoPipeline};
    use crate::frame::{PixelFormat, VideoFrame};
    use crate::source::{SourceKind, SyntheticSource, VideoSource};
    use crate::{Result, VideoError};

    struct RecordingEncoder {
        seen: Vec<(PixelFormat, u64)>,
    }

    impl VideoEncoder for RecordingEncoder {
        fn codec(&self) -> &'static str {
            "recording"
        }

        fn encode(&mut self, frame: &VideoFrame, _keyframe: bool) -> Result<Vec<u8>> {
            self.seen.push((frame.format, frame.timestamp_us));
            Ok(frame.data.clone())
        }
    }

    struct FailingSource;

    impl VideoSource for FailingSource {
        fn info(&self) -> &crate::source::SourceInfo {
            static INFO: crate::source::SourceInfo = crate::source::SourceInfo {
                width: 2,
                height: 2,
                format: PixelFormat::Rgba,
                frame_rate_num: 30,
                frame_rate_den: 1,
                kind: SourceKind::Camera,
            };
            &INFO
        }

        fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
            Err(VideoError::UnsupportedFormat("failing source"))
        }
    }

    #[test]
    fn the_encoder_receives_i420() {
        let source = SyntheticSource::camera(4, 2);
        let mut pipeline = VideoPipeline::new(source, RecordingEncoder { seen: Vec::new() });
        pipeline.next_packet().expect("packet").expect("packet");
        let encoder = pipeline.encoder();
        assert_eq!(encoder.seen[0].0, PixelFormat::I420);
    }

    #[test]
    fn the_packet_carries_the_source_kind_and_codec() {
        let source = SyntheticSource::screen(4, 2);
        let mut pipeline = VideoPipeline::new(source, PassthroughEncoder);
        let packet = pipeline.next_packet().expect("packet").expect("packet");
        assert_eq!(packet.kind, SourceKind::Screen);
        assert_eq!(packet.codec, "raw");
        assert_eq!(packet.width, 4);
        assert_eq!(packet.height, 2);
    }

    #[test]
    fn keyframes_follow_the_interval() {
        let source = SyntheticSource::camera(2, 2).with_frames(5);
        let mut pipeline = VideoPipeline::new(source, PassthroughEncoder).with_keyframe_interval(2);
        let flags: Vec<bool> = (0..5)
            .map(|_| {
                pipeline
                    .next_packet()
                    .expect("packet")
                    .expect("packet")
                    .keyframe
            })
            .collect();
        assert_eq!(flags, vec![true, false, true, false, true]);
    }

    #[test]
    fn a_finished_source_returns_none() {
        let source = SyntheticSource::camera(2, 2).with_frames(1);
        let mut pipeline = VideoPipeline::new(source, PassthroughEncoder);
        assert!(pipeline.next_packet().expect("packet").is_some());
        assert!(pipeline.next_packet().expect("packet").is_none());
    }

    #[test]
    fn a_source_error_is_returned() {
        let mut pipeline = VideoPipeline::new(FailingSource, PassthroughEncoder);
        assert!(pipeline.next_packet().is_err());
    }

    #[test]
    fn a_passthrough_packet_holds_the_i420_bytes() {
        let source = SyntheticSource::camera(4, 2).with_frames(1);
        let mut pipeline = VideoPipeline::new(source, PassthroughEncoder);
        let packet: VideoPacket = pipeline.next_packet().expect("packet").expect("packet");
        assert_eq!(packet.payload.len(), 4 * 2 * 3 / 2);
    }
}
