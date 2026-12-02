//! An out-of-line video decoder built on FFmpeg.
//!
//! The encoder and the network deliver complete VP9 or AV1 access units. A
//! decoder runs in its own process: the caller pushes units, FFmpeg writes IVF
//! frames to its stdin, and raw pixels come back on stdout. Decoding therefore
//! never blocks the capture thread or the daemon, and the frontend can drop
//! decoded frames when it is painting slower than the stream.
//!
//! The output is RGBA for an egui texture or I420 for a file writer. As with
//! the encoder, the caller owns the dimensions and frame rate, so a stream
//! that changes resolution needs a new decoder.

use std::collections::VecDeque;
use std::io::{BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::frame::{PixelFormat, VideoFrame};
use crate::pipeline::EncodedUnit;
use crate::{Result, VideoError};

/// The pixel layout the decoder writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderPixelFormat {
    /// Packed 8-bit RGBA, ready for an egui texture.
    Rgba,
    /// Planar YUV 4:2:0.
    I420,
}

impl DecoderPixelFormat {
    fn pixel_format(self) -> PixelFormat {
        match self {
            Self::Rgba => PixelFormat::Rgba,
            Self::I420 => PixelFormat::I420,
        }
    }

    fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Rgba => "rgba",
            Self::I420 => "yuv420p",
        }
    }
}

/// Decoder tuning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderSettings {
    pub width: u32,
    pub height: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    pub pixel_format: DecoderPixelFormat,
    /// How many encoded units may wait for the writer before `push` blocks.
    pub queue_depth: usize,
}

impl Default for DecoderSettings {
    fn default() -> Self {
        Self {
            width: 640,
            height: 480,
            frame_rate_num: 30,
            frame_rate_den: 1,
            pixel_format: DecoderPixelFormat::Rgba,
            queue_depth: 4,
        }
    }
}

impl DecoderSettings {
    fn validate(&self) -> Result<()> {
        if self.width == 0
            || self.height == 0
            || self.width > crate::MAX_VIDEO_DIMENSION
            || self.height > crate::MAX_VIDEO_DIMENSION
        {
            return Err(VideoError::InvalidDimensions {
                width: self.width,
                height: self.height,
            });
        }
        if self.frame_rate_num == 0 || self.frame_rate_den == 0 {
            return Err(VideoError::Encoder(
                "decoder frame rate must be non-zero".to_string(),
            ));
        }
        let frame_len = self
            .pixel_format
            .pixel_format()
            .frame_len(self.width, self.height)
            .ok_or(VideoError::FrameTooLarge)?;
        if frame_len > crate::MAX_VIDEO_FRAME_BYTES {
            return Err(VideoError::FrameTooLarge);
        }
        Ok(())
    }
}

/// An out-of-line VP9/AV1 decoder.
pub struct VideoDecoder {
    units: Option<SyncSender<EncodedUnit>>,
    frames: Receiver<Result<VideoFrame>>,
    errors: Receiver<String>,
    child: Arc<Mutex<Option<Child>>>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    waiter: Option<JoinHandle<()>>,
    settings: DecoderSettings,
}

impl VideoDecoder {
    pub fn new(settings: DecoderSettings) -> Result<Self> {
        settings.validate()?;
        let frame_len = settings
            .pixel_format
            .pixel_format()
            .frame_len(settings.width, settings.height)
            .ok_or(VideoError::FrameTooLarge)?;
        let mut command = Command::new("ffmpeg");
        command.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            "ivf",
            "-i",
            "pipe:0",
            "-f",
            "rawvideo",
            "-pix_fmt",
            settings.pixel_format.ffmpeg_name(),
            "-an",
            "-sn",
            "pipe:1",
        ]);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| {
            VideoError::Encoder(format!("could not start the decoder: {error}"))
        })?;
        let Some(mut stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(VideoError::Encoder("decoder has no stdin".to_string()));
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(VideoError::Encoder("decoder has no stdout".to_string()));
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(VideoError::Encoder("decoder has no stderr".to_string()));
        };
        let child = Arc::new(Mutex::new(Some(child)));
        let (unit_tx, unit_rx) = sync_channel::<EncodedUnit>(settings.queue_depth.max(1));
        let (frame_tx, frame_rx) = sync_channel::<Result<VideoFrame>>(4);
        let (error_tx, error_rx) = channel::<String>();
        let timestamps = Arc::new(Mutex::new(VecDeque::<u64>::new()));
        let diagnostics = Arc::new(Mutex::new(String::new()));

        let stderr_store = diagnostics.clone();
        let stderr_thread = thread::spawn(move || {
            let mut text = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut text);
            if let Ok(mut stored) = stderr_store.lock() {
                stored.push_str(&text);
            }
        });

        // The IVF header is written with the first unit, because the fourcc
        // has to match the bitstream: VP90 for VP9, AV01 for AV1. FFmpeg's
        // demuxer needs it before it can decode anything.
        let rate = settings.frame_rate_num;
        let scale = settings.frame_rate_den;
        let width = settings.width.min(u16::MAX as u32) as u16;
        let height = settings.height.min(u16::MAX as u32) as u16;

        let writer_timestamps = timestamps.clone();
        let writer_thread = thread::spawn(move || {
            let mut pts = 0u64;
            let mut header_written = false;
            for unit in unit_rx {
                if !header_written {
                    let fourcc: &[u8; 4] = if unit_is_vp9(&unit.payload) {
                        b"VP90"
                    } else {
                        b"AV01"
                    };
                    let mut header = Vec::with_capacity(32);
                    header.extend_from_slice(b"DKIF");
                    header.extend_from_slice(&0u16.to_le_bytes());
                    header.extend_from_slice(&32u16.to_le_bytes());
                    header.extend_from_slice(fourcc);
                    header.extend_from_slice(&width.to_le_bytes());
                    header.extend_from_slice(&height.to_le_bytes());
                    header.extend_from_slice(&rate.to_le_bytes());
                    header.extend_from_slice(&scale.to_le_bytes());
                    header.extend_from_slice(&0u32.to_le_bytes());
                    header.extend_from_slice(&0u32.to_le_bytes());
                    if stdin.write_all(&header).is_err() || stdin.flush().is_err() {
                        break;
                    }
                    header_written = true;
                }
                // Record the timestamp before the write, so a fast decoder
                // cannot pop the queue before this frame's entry exists.
                if let Ok(mut queue) = writer_timestamps.lock() {
                    queue.push_back(unit.timestamp_us);
                    while queue.len() > 64 {
                        queue.pop_front();
                    }
                }
                if stdin
                    .write_all(&(unit.payload.len() as u32).to_le_bytes())
                    .is_err()
                    || stdin.write_all(&pts.to_le_bytes()).is_err()
                    || stdin.write_all(&unit.payload).is_err()
                    || stdin.flush().is_err()
                {
                    break;
                }
                pts = pts.wrapping_add(1);
            }
        });

        let reader_timestamps = timestamps.clone();
        let reader_thread = thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut data = vec![0u8; frame_len];
                match reader.read_exact(&mut data) {
                    Ok(()) => {
                        let timestamp_us = reader_timestamps
                            .lock()
                            .ok()
                            .and_then(|mut queue| queue.pop_front())
                            .unwrap_or(0);
                        let frame = VideoFrame::new(
                            settings.width,
                            settings.height,
                            settings.pixel_format.pixel_format(),
                            data,
                            timestamp_us,
                        );
                        match frame {
                            Ok(frame) => match frame_tx.try_send(Ok(frame)) {
                                Ok(()) => {}
                                Err(TrySendError::Full(_)) => {}
                                Err(TrySendError::Disconnected(_)) => return,
                            },
                            Err(error) => {
                                let _ = frame_tx.try_send(Err(error));
                                return;
                            }
                        }
                    }
                    Err(_) => return,
                }
            }
        });

        let waiter_child = child.clone();
        let waiter_errors = error_tx;
        let waiter_diagnostics = diagnostics.clone();
        let waiter_thread = thread::spawn(move || {
            loop {
                let state = {
                    let mut guard = match waiter_child.lock() {
                        Ok(guard) => guard,
                        Err(poisoned) => poisoned.into_inner(),
                    };
                    match guard.as_mut() {
                        Some(child) => match child.try_wait() {
                            Ok(Some(status)) => Some(Ok(status)),
                            Ok(None) => None,
                            Err(error) => Some(Err(error)),
                        },
                        None => break,
                    }
                };
                match state {
                    Some(Ok(status)) => {
                        if !status.success() {
                            let text = waiter_diagnostics
                                .lock()
                                .map(|text| text.trim().to_string())
                                .unwrap_or_default();
                            let _ =
                                waiter_errors.send(format!("decoder exited with {status}: {text}"));
                        }
                        break;
                    }
                    Some(Err(error)) => {
                        let _ =
                            waiter_errors.send(format!("could not wait for the decoder: {error}"));
                        break;
                    }
                    None => thread::sleep(Duration::from_millis(25)),
                }
            }
        });

        Ok(Self {
            units: Some(unit_tx),
            frames: frame_rx,
            errors: error_rx,
            child,
            writer: Some(writer_thread),
            reader: Some(reader_thread),
            stderr: Some(stderr_thread),
            waiter: Some(waiter_thread),
            settings,
        })
    }

    /// Submit one access unit and return whatever has been decoded so far.
    ///
    /// A full unit queue blocks the caller, which is the natural backpressure
    /// for a decoder that cannot keep up.
    pub fn push(&mut self, unit: EncodedUnit) -> Result<Vec<VideoFrame>> {
        if let Some(units) = &self.units
            && units.send(unit).is_err()
        {
            return Err(VideoError::Encoder(
                "the decoder is no longer accepting frames".to_string(),
            ));
        }
        let frames = self.drain();
        if frames.is_empty()
            && let Ok(error) = self.errors.try_recv()
        {
            return Err(VideoError::Encoder(error));
        }
        Ok(frames)
    }

    /// Close the input and collect the frames still in the decoder.
    pub fn flush(&mut self) -> Result<Vec<VideoFrame>> {
        self.units.take();
        if let Some(writer) = self.writer.take() {
            join_bounded(writer);
        }
        if let Some(reader) = self.reader.take() {
            join_bounded(reader);
        }
        if let Some(stderr) = self.stderr.take() {
            join_bounded(stderr);
        }
        if let Some(waiter) = self.waiter.take() {
            join_bounded(waiter);
        }
        let frames = self.drain();
        if frames.is_empty()
            && let Ok(error) = self.errors.try_recv()
        {
            return Err(VideoError::Encoder(error));
        }
        Ok(frames)
    }

    pub fn settings(&self) -> &DecoderSettings {
        &self.settings
    }

    fn drain(&self) -> Vec<VideoFrame> {
        let mut frames = Vec::new();
        while let Ok(frame) = self.frames.try_recv() {
            if let Ok(frame) = frame {
                frames.push(frame);
            }
        }
        frames
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.units.take();
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.kill();
        }
        if let Some(writer) = self.writer.take() {
            join_bounded(writer);
        }
        if let Some(reader) = self.reader.take() {
            join_bounded(reader);
        }
        if let Some(stderr) = self.stderr.take() {
            join_bounded(stderr);
        }
        if let Some(waiter) = self.waiter.take() {
            join_bounded(waiter);
        }
    }
}

fn join_bounded(handle: JoinHandle<()>) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

/// Whether an encoded unit is a VP9 frame rather than AV1.
///
/// VP9's uncompressed header starts with the two-bit frame marker `0b10`. An
/// AV1 OBU header always has its forbidden bit clear, so its top two bits can
/// never be `0b10`.
fn unit_is_vp9(payload: &[u8]) -> bool {
    payload.first().is_some_and(|byte| byte >> 6 == 0b10)
}

#[cfg(test)]
mod tests {
    use super::{DecoderPixelFormat, DecoderSettings, VideoDecoder, unit_is_vp9};
    use crate::ffmpeg_encoder::{FfmpegEncoder, FfmpegSettings, ffmpeg_supports_encoder};
    use crate::pipeline::{EncodedUnit, VideoPipeline};
    use crate::source::{SyntheticSource, VideoSource};

    #[test]
    fn the_fourcc_is_chosen_from_the_bitstream() {
        assert!(unit_is_vp9(&[0x82]));
        assert!(!unit_is_vp9(&[0x32, 0x02]));
        assert!(!unit_is_vp9(&[]));
    }

    #[test]
    fn the_decoder_returns_rgba_frames() {
        let settings = FfmpegSettings::default();
        if !ffmpeg_supports_encoder(&settings.binary, &settings.codec) {
            eprintln!("skipping: ffmpeg does not provide {}", settings.codec);
            return;
        }
        let source = SyntheticSource::camera(160, 120).with_frames(8);
        let info = *source.info();
        let encoder = FfmpegEncoder::new(&info, settings).expect("encoder");
        let mut pipeline = VideoPipeline::new(source, encoder);
        let mut units = Vec::new();
        while let Some(packet) = pipeline.next_packet().expect("encode") {
            units.push(EncodedUnit {
                timestamp_us: packet.timestamp_us,
                keyframe: packet.keyframe,
                payload: packet.payload,
            });
        }
        assert!(!units.is_empty());
        let mut decoder = VideoDecoder::new(DecoderSettings {
            width: 160,
            height: 120,
            pixel_format: DecoderPixelFormat::Rgba,
            ..DecoderSettings::default()
        })
        .expect("decoder");
        let mut decoded = 0;
        for unit in units {
            decoded += decoder.push(unit).expect("decode").len();
        }
        decoded += decoder.flush().expect("flush").len();
        assert!(decoded > 0, "the decoder produced no frames");
    }
}
