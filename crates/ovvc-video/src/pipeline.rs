//! The capture to encoder pipeline.

use std::collections::VecDeque;

use crate::Result;
use crate::VideoError;
use crate::frame::{PixelFormat, VideoFrame};
use crate::source::{SourceKind, VideoSource};

/// One encoded access unit with the capture time it belongs to.
///
/// An out-of-line encoder returns units several frames behind the capture, so
/// the unit, not the current frame, is the authority for timing and for whether
/// the unit is a keyframe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedUnit {
    pub timestamp_us: u64,
    /// Whether the encoder says this unit is a keyframe. The FFmpeg and rav1e
    /// backends read this from the encoded frame, not from the capture-side
    /// request, so it is safe to use as a random-access point.
    pub keyframe: bool,
    pub payload: Vec<u8>,
}

/// How an encoder is running, for a UI or a probe to report.
///
/// The latency figures are enqueue to packet emit for the frame that produced
/// the unit, so they cover the whole encoder wait, not just one stage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EncoderStats {
    /// Frames offered to the encoder.
    pub submitted: u64,
    /// Access units the encoder produced.
    pub encoded: u64,
    /// Frames discarded before encoding, because the input queue was full.
    pub dropped: u64,
    /// The most recent unit's enqueue-to-emit time.
    pub last_latency_ms: u64,
    /// The median of the last few units, steadier than `last_latency_ms`.
    pub p50_latency_ms: u64,
    pub max_latency_ms: u64,
}

/// An encoder the pipeline drives. Implementations may be a subprocess, a pure
/// Rust codec or a test passthrough; the pipeline only needs I420 in and access
/// units out.
///
/// One input frame can produce several access units, and an out-of-line encoder
/// may produce none for the current frame, which is why the result is a list.
pub trait VideoEncoder {
    /// The wire codec, such as `vp9` or `raw`.
    fn codec(&self) -> &'static str;

    /// The implementation behind the wire codec, such as `ffmpeg` or `rav1e`.
    fn backend(&self) -> &'static str {
        self.codec()
    }

    /// Counters for an out-of-line encoder; synchronous encoders leave them at
    /// zero.
    fn stats(&self) -> EncoderStats {
        EncoderStats::default()
    }

    /// Encode one frame. `keyframe` is a request: an encoder that only keys on
    /// its own schedule, such as a rawvideo FFmpeg worker, treats it as a hint
    /// and holds its GOP to one second so the request is honoured by the
    /// schedule within about that long. The units that come back carry the
    /// keyframe flag the encoder actually produced, so callers should trust the
    /// unit rather than the request.
    fn encode(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<EncodedUnit>>;

    /// Release the units the encoder still holds. A live encoder may return
    /// nothing; a file-style encoder uses this when the source ends.
    fn flush(&mut self) -> Result<Vec<EncodedUnit>> {
        Ok(Vec::new())
    }
}

/// A codec-free encoder that returns the I420 bytes unchanged.
pub struct PassthroughEncoder;

impl VideoEncoder for PassthroughEncoder {
    fn codec(&self) -> &'static str {
        "raw"
    }

    fn encode(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<EncodedUnit>> {
        if frame.format != PixelFormat::I420 {
            return Err(VideoError::UnsupportedFormat("passthrough needs I420"));
        }
        Ok(vec![EncodedUnit {
            timestamp_us: frame.timestamp_us,
            keyframe,
            payload: frame.data.clone(),
        }])
    }
}

impl<E: VideoEncoder + ?Sized> VideoEncoder for Box<E> {
    fn codec(&self) -> &'static str {
        (**self).codec()
    }

    fn backend(&self) -> &'static str {
        (**self).backend()
    }

    fn stats(&self) -> EncoderStats {
        (**self).stats()
    }

    fn encode(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<EncodedUnit>> {
        (**self).encode(frame, keyframe)
    }

    fn flush(&mut self) -> Result<Vec<EncodedUnit>> {
        (**self).flush()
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
    /// A caller asked for the next source frame to be keyed.
    force_next: bool,
    pending: VecDeque<VideoPacket>,
    finished: bool,
    last_frame: Option<VideoFrame>,
}

impl<S: VideoSource, E: VideoEncoder> VideoPipeline<S, E> {
    pub fn new(source: S, encoder: E) -> Self {
        Self {
            source,
            encoder,
            frames: 0,
            keyframe_interval: 60,
            force_next: false,
            pending: VecDeque::new(),
            finished: false,
            last_frame: None,
        }
    }

    /// Force a keyframe every `interval` frames. Zero is treated as one.
    pub fn with_keyframe_interval(mut self, interval: u64) -> Self {
        self.keyframe_interval = interval.max(1);
        self
    }

    /// Key the next frame the source produces, regardless of the interval.
    ///
    /// Used when a peer joins and needs a decodable start point immediately,
    /// instead of waiting up to a whole interval. An encoder that only keys on
    /// its own schedule (the FFmpeg subprocess, whose GOP is clamped to one
    /// second) may not honour it on that exact frame; the unit's `keyframe`
    /// flag says what was actually produced.
    pub fn force_keyframe(&mut self) {
        self.force_next = true;
    }

    pub fn encoder(&self) -> &E {
        &self.encoder
    }

    /// The most recent frame after conversion to I420, for a local preview.
    pub fn last_frame(&self) -> Option<&VideoFrame> {
        self.last_frame.as_ref()
    }

    pub fn next_packet(&mut self) -> Result<Option<VideoPacket>> {
        loop {
            if let Some(packet) = self.pending.pop_front() {
                return Ok(Some(packet));
            }
            if self.finished {
                return Ok(None);
            }
            if let Some(frame) = self.source.next_frame()? {
                let i420 = frame.to_i420()?;
                let keyframe =
                    self.force_next || self.frames.is_multiple_of(self.keyframe_interval);
                self.force_next = false;
                let units = self.encoder.encode(&i420, keyframe)?;
                let dimensions = (i420.width, i420.height);
                self.last_frame = Some(i420);
                self.frames = self.frames.saturating_add(1);
                for unit in units {
                    self.pending.push_back(VideoPacket {
                        kind: self.source.info().kind,
                        codec: self.encoder.codec(),
                        timestamp_us: unit.timestamp_us,
                        width: dimensions.0,
                        height: dimensions.1,
                        keyframe: unit.keyframe,
                        payload: unit.payload,
                    });
                }
                continue;
            }
            self.finished = true;
            let units = self.encoder.flush()?;
            let dimensions = self
                .last_frame
                .as_ref()
                .map(|frame| (frame.width, frame.height))
                .unwrap_or((0, 0));
            for unit in units {
                self.pending.push_back(VideoPacket {
                    kind: self.source.info().kind,
                    codec: self.encoder.codec(),
                    timestamp_us: unit.timestamp_us,
                    width: dimensions.0,
                    height: dimensions.1,
                    keyframe: unit.keyframe,
                    payload: unit.payload,
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{EncodedUnit, PassthroughEncoder, VideoEncoder, VideoPacket, VideoPipeline};
    use crate::Result;
    use crate::VideoError;
    use crate::frame::{PixelFormat, VideoFrame};
    use crate::source::{SourceInfo, SourceKind, SyntheticSource, VideoSource};

    struct RecordingEncoder {
        seen: Vec<(PixelFormat, u64)>,
    }

    impl VideoEncoder for RecordingEncoder {
        fn codec(&self) -> &'static str {
            "recording"
        }

        fn encode(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<EncodedUnit>> {
            self.seen.push((frame.format, frame.timestamp_us));
            Ok(vec![EncodedUnit {
                timestamp_us: frame.timestamp_us,
                keyframe,
                payload: frame.data.clone(),
            }])
        }
    }

    struct TwoPayloadEncoder;

    impl VideoEncoder for TwoPayloadEncoder {
        fn codec(&self) -> &'static str {
            "two"
        }

        fn encode(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<EncodedUnit>> {
            Ok(vec![
                EncodedUnit {
                    timestamp_us: frame.timestamp_us,
                    keyframe,
                    payload: vec![1, 2],
                },
                EncodedUnit {
                    timestamp_us: frame.timestamp_us,
                    keyframe,
                    payload: vec![3, 4],
                },
            ])
        }
    }

    struct DelayedEncoder;

    impl VideoEncoder for DelayedEncoder {
        fn codec(&self) -> &'static str {
            "delayed"
        }

        fn encode(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<EncodedUnit>> {
            Ok(vec![EncodedUnit {
                timestamp_us: frame.timestamp_us.saturating_sub(1000),
                keyframe,
                payload: vec![1],
            }])
        }
    }

    struct FailingSource;

    impl VideoSource for FailingSource {
        fn info(&self) -> &SourceInfo {
            static INFO: SourceInfo = SourceInfo {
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
    fn a_requested_keyframe_keys_only_the_next_frame() {
        let source = SyntheticSource::camera(2, 2).with_frames(4);
        let mut pipeline =
            VideoPipeline::new(source, PassthroughEncoder).with_keyframe_interval(10);
        // The first frame is keyed by the interval, so consume it and the next
        // ordinary frame before asking for a key.
        assert!(pipeline.next_packet().unwrap().unwrap().keyframe);
        assert!(!pipeline.next_packet().unwrap().unwrap().keyframe);

        pipeline.force_keyframe();
        assert!(
            pipeline.next_packet().unwrap().unwrap().keyframe,
            "the requested frame must be keyed"
        );
        assert!(
            !pipeline.next_packet().unwrap().unwrap().keyframe,
            "the request must not key every later frame"
        );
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

    #[test]
    fn several_payloads_are_delivered_before_the_next_frame() {
        let source = SyntheticSource::camera(2, 2).with_frames(2);
        let mut pipeline = VideoPipeline::new(source, TwoPayloadEncoder);
        let first = pipeline.next_packet().expect("packet").expect("packet");
        let second = pipeline.next_packet().expect("packet").expect("packet");
        assert_eq!(first.timestamp_us, second.timestamp_us);
        assert_eq!(first.payload, vec![1, 2]);
        assert_eq!(second.payload, vec![3, 4]);
    }

    #[test]
    fn a_delayed_encoder_keeps_its_own_timestamp() {
        let source = SyntheticSource::camera(2, 2).with_frames(2);
        let mut pipeline = VideoPipeline::new(source, DelayedEncoder);
        let first = pipeline.next_packet().expect("packet").expect("packet");
        assert!(first.timestamp_us < 1_000);
    }

    #[test]
    fn the_last_frame_is_available_for_a_preview() {
        let source = SyntheticSource::camera(4, 2).with_frames(1);
        let mut pipeline = VideoPipeline::new(source, PassthroughEncoder);
        pipeline.next_packet().expect("packet").expect("packet");
        let frame = pipeline.last_frame().expect("frame");
        assert_eq!(frame.format, PixelFormat::I420);
    }
}
