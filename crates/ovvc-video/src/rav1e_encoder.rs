//! The pure-Rust AV1 encoder, built on rav1e.
//!
//! rav1e's `asm` feature is deliberately disabled, so the default build needs
//! no nasm, cc or CMake. The encoder runs in low-latency mode, which disables
//! frame reordering, and emits a keyframe at most every
//! [`Rav1eSettings::keyframe_interval`] frames.

use rav1e::prelude::*;

use crate::Result;
use crate::VideoError;
use crate::frame::{PixelFormat, VideoFrame};
use crate::pipeline::VideoEncoder;

/// Encoder tuning exposed to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rav1eSettings {
    /// Target bitrate in bits per second. Zero selects quantizer mode.
    pub bitrate_bps: i32,
    /// rav1e speed preset, 0 is slowest and 10 is fastest.
    pub speed: u8,
    /// Maximum frames between keyframes.
    pub keyframe_interval: u64,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
}

impl Default for Rav1eSettings {
    fn default() -> Self {
        Self {
            bitrate_bps: 800_000,
            speed: 10,
            keyframe_interval: 60,
            frame_rate_num: 30,
            frame_rate_den: 1,
        }
    }
}

/// One rav1e context, recreated only when the frame size changes.
pub struct Rav1eEncoder {
    settings: Rav1eSettings,
    context: Option<Context<u8>>,
    width: u32,
    height: u32,
}

impl Rav1eEncoder {
    pub fn new(settings: Rav1eSettings) -> Self {
        Self {
            settings,
            context: None,
            width: 0,
            height: 0,
        }
    }

    fn context(&mut self, width: u32, height: u32) -> Result<&mut Context<u8>> {
        if self.context.is_none() || self.width != width || self.height != height {
            let encoder = EncoderConfig {
                width: width as usize,
                height: height as usize,
                bit_depth: 8,
                chroma_sampling: ChromaSampling::Cs420,
                pixel_range: PixelRange::Limited,
                low_latency: true,
                bitrate: self.settings.bitrate_bps,
                speed_settings: SpeedSettings::from_preset(self.settings.speed),
                time_base: Rational::new(
                    u64::from(self.settings.frame_rate_den.max(1)),
                    u64::from(self.settings.frame_rate_num.max(1)),
                ),
                min_key_frame_interval: 0,
                max_key_frame_interval: self.settings.keyframe_interval.max(1),
                ..Default::default()
            };
            let context = Config::new()
                .with_encoder_config(encoder)
                .new_context::<u8>()
                .map_err(|error| VideoError::Encoder(error.to_string()))?;
            self.context = Some(context);
            self.width = width;
            self.height = height;
        }
        Ok(self.context.as_mut().expect("context was just created"))
    }
}

impl VideoEncoder for Rav1eEncoder {
    fn codec(&self) -> &'static str {
        "av1"
    }

    fn encode(&mut self, frame: &VideoFrame, _keyframe: bool) -> Result<Vec<Vec<u8>>> {
        if frame.format != PixelFormat::I420 {
            return Err(VideoError::UnsupportedFormat("rav1e needs I420"));
        }
        let width = frame.width as usize;
        let height = frame.height as usize;
        let context = self.context(frame.width, frame.height)?;
        let luma = width * height;
        let chroma = luma / 4;
        let mut rav1e_frame = context.new_frame();
        rav1e_frame.planes[0].copy_from_raw_u8(&frame.data[..luma], width, 1);
        rav1e_frame.planes[1].copy_from_raw_u8(&frame.data[luma..luma + chroma], width / 2, 1);
        rav1e_frame.planes[2].copy_from_raw_u8(&frame.data[luma + chroma..], width / 2, 1);
        context
            .send_frame(rav1e_frame)
            .map_err(|status| VideoError::Encoder(status.to_string()))?;
        Ok(drain(context))
    }

    fn flush(&mut self) -> Result<Vec<Vec<u8>>> {
        let Some(context) = self.context.as_mut() else {
            return Ok(Vec::new());
        };
        context.flush();
        Ok(drain(context))
    }
}

fn drain(context: &mut Context<u8>) -> Vec<Vec<u8>> {
    let mut packets = Vec::new();
    loop {
        match context.receive_packet() {
            Ok(packet) => packets.push(packet.data),
            Err(EncoderStatus::NeedMoreData)
            | Err(EncoderStatus::EnoughData)
            | Err(EncoderStatus::LimitReached) => break,
            Err(_) => break,
        }
    }
    packets
}

#[cfg(test)]
mod tests {
    use super::{Rav1eEncoder, Rav1eSettings};
    use crate::pipeline::VideoPipeline;
    use crate::source::SyntheticSource;

    #[test]
    fn rav1e_encodes_a_synthetic_sequence() {
        let source = SyntheticSource::camera(160, 120).with_frames(12);
        let encoder = Rav1eEncoder::new(Rav1eSettings {
            bitrate_bps: 400_000,
            speed: 10,
            ..Rav1eSettings::default()
        });
        let mut pipeline = VideoPipeline::new(source, encoder);
        let mut packets = 0;
        let mut bytes = 0;
        while let Some(packet) = pipeline.next_packet().expect("encode") {
            assert_eq!(packet.codec, "av1");
            packets += 1;
            bytes += packet.payload.len();
        }
        assert!(packets > 0, "rav1e produced no packets");
        assert!(bytes > 16, "rav1e produced only {bytes} bytes");
    }
}
