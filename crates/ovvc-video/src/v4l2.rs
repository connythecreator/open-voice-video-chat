//! The Linux V4L2 webcam source.
//!
//! The capture device and its mmap stream are owned by one thread, which
//! converts and repacks each buffer and sends it to the pipeline. Keeping the
//! two on the thread avoids a self-referential struct, and the same shape will
//! wrap a Windows Media Foundation reader later.
//!
//! This backend needs `libclang` and the kernel headers at build time, because
//! the `v4l` crate generates its ioctl bindings with bindgen. It is therefore
//! behind the `v4l2` feature; the default build stays pure Rust and compiles on
//! Windows.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};

use v4l::Device;
use v4l::buffer::Type;
use v4l::format::FourCC;
use v4l::io::traits::CaptureStream;
use v4l::io::userptr::Stream;
use v4l::video::Capture;

use crate::Result;
use crate::VideoError;
use crate::frame::{PixelFormat, VideoFrame};
use crate::source::{CameraSettings, SourceInfo, SourceKind, VideoSource};

/// A camera opened through V4L2, fed by a capture thread.
pub struct V4l2Camera {
    frames: Receiver<Result<VideoFrame>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    info: SourceInfo,
}

impl V4l2Camera {
    pub fn open(index: usize) -> Result<Self> {
        Self::open_with(index, CameraSettings::default())
    }

    /// Open the `index`-th camera and ask for `settings`.
    ///
    /// The driver may clamp the size and rate to its nearest mode; the
    /// returned [`SourceInfo`] carries what it actually chose.
    pub fn open_with(index: usize, settings: CameraSettings) -> Result<Self> {
        settings.validate()?;
        let device = Device::new(index).map_err(|error| capture_at("open device", error))?;
        Self::from_device(device, settings)
    }

    pub fn open_path(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_path_with(path, CameraSettings::default())
    }

    pub fn open_path_with(path: impl AsRef<Path>, settings: CameraSettings) -> Result<Self> {
        settings.validate()?;
        let device =
            Device::with_path(path).map_err(|error| capture_at("open device path", error))?;
        Self::from_device(device, settings)
    }

    fn from_device(device: Device, settings: CameraSettings) -> Result<Self> {
        let mut format = device
            .format()
            .map_err(|error| capture_at("read format", error))?;
        format.width = settings.width;
        format.height = settings.height;
        format.fourcc = FourCC::new(b"YUYV");
        let format = match device.set_format(&format) {
            Ok(format) => format,
            Err(_) => {
                format.fourcc = FourCC::new(b"NV12");
                device
                    .set_format(&format)
                    .map_err(|error| capture_at("set NV12 format", error))?
            }
        };
        // The driver may keep its native interval when this fails, so a
        // refusal is not fatal; `info` below reads the rate back.
        let params = device
            .params()
            .ok()
            .map(|mut params| {
                params.interval = v4l::Fraction::new(1, settings.frame_rate);
                params
            })
            .and_then(|params| device.set_params(&params).ok());
        let pixel = pixel_format(&format.fourcc.repr).ok_or_else(|| {
            VideoError::Capture(format!(
                "the camera chose {}; this build decodes YUYV and NV12",
                String::from_utf8_lossy(&format.fourcc.repr)
            ))
        })?;
        let stride = if format.stride == 0 {
            match pixel {
                PixelFormat::Yuyv => format.width * 2,
                PixelFormat::Nv12 => format.width,
                _ => format.width * 4,
            }
        } else {
            format.stride
        };
        let (frame_rate_num, frame_rate_den) = params
            .as_ref()
            .map(|params| {
                crate::source::rate_from_interval(
                    params.interval.numerator,
                    params.interval.denominator,
                )
            })
            .filter(|(num, den)| *num > 0 && *den > 0)
            .unwrap_or((settings.frame_rate, 1));
        let info = SourceInfo {
            width: format.width,
            height: format.height,
            format: pixel,
            frame_rate_num,
            frame_rate_den,
            kind: SourceKind::Camera,
        };
        let (sender, frames) = sync_channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_info = info;
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("ovvc-video-capture".to_string())
            .spawn(move || capture_loop(device, thread_info, stride, sender, thread_stop))
            .map_err(|error| capture_at("spawn capture thread", error))?;
        Ok(Self {
            frames,
            stop,
            thread: Some(thread),
            info,
        })
    }
}

impl VideoSource for V4l2Camera {
    fn info(&self) -> &SourceInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        match self.frames.recv() {
            Ok(frame) => frame.map(Some),
            Err(_) => Ok(None),
        }
    }
}

impl Drop for V4l2Camera {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn capture_loop(
    device: Device,
    info: SourceInfo,
    stride: u32,
    sender: SyncSender<Result<VideoFrame>>,
    stop: Arc<AtomicBool>,
) {
    let mut stream = match Stream::with_buffers(&device, Type::VideoCapture, 4) {
        Ok(stream) => stream,
        Err(error) => {
            let _ = sender.send(Err(capture_at("open capture stream", error)));
            return;
        }
    };
    // The mmap stream returns EINVAL from DQBUF on this UVC driver, while the
    // user-pointer stream delivers frames. A user buffer costs one copy per
    // frame, which is cheap at camera resolutions.
    while !stop.load(Ordering::Relaxed) {
        match stream.next() {
            Ok((buffer, metadata)) => {
                let used = (metadata.bytesused as usize).min(buffer.len());
                let frame = repack(&buffer[..used], &info, stride as usize).and_then(|data| {
                    let seconds = u64::try_from(metadata.timestamp.sec).unwrap_or(0);
                    let micros = u64::try_from(metadata.timestamp.usec).unwrap_or(0);
                    let timestamp_us = seconds.saturating_mul(1_000_000).saturating_add(micros);
                    VideoFrame::new(info.width, info.height, info.format, data, timestamp_us)
                });
                match sender.try_send(frame) {
                    Ok(()) | Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {}
            Err(error) => {
                let _ = sender.send(Err(capture_at("read capture buffer", error)));
                break;
            }
        }
    }
}

fn pixel_format(fourcc: &[u8; 4]) -> Option<PixelFormat> {
    match fourcc {
        b"YUYV" => Some(PixelFormat::Yuyv),
        b"NV12" => Some(PixelFormat::Nv12),
        _ => None,
    }
}

/// Copy a strided V4L2 buffer into the tightly packed layout a [`VideoFrame`]
/// expects.
fn repack(raw: &[u8], info: &SourceInfo, stride: usize) -> Result<Vec<u8>> {
    let width = info.width as usize;
    let height = info.height as usize;
    match info.format {
        PixelFormat::Yuyv => {
            let row_bytes = width * 2;
            let expected = row_bytes * height;
            if raw.len() < expected {
                return Err(VideoError::Capture(format!(
                    "camera frame is {} bytes, expected at least {expected}",
                    raw.len()
                )));
            }
            if stride == row_bytes {
                return Ok(raw[..expected].to_vec());
            }
            let mut data = vec![0u8; expected];
            for row in 0..height {
                let source = row * stride;
                if source + row_bytes > raw.len() {
                    return Err(VideoError::Capture("camera frame is truncated".to_string()));
                }
                data[row * row_bytes..(row + 1) * row_bytes]
                    .copy_from_slice(&raw[source..source + row_bytes]);
            }
            Ok(data)
        }
        PixelFormat::Nv12 => {
            let expected = width * height * 3 / 2;
            if raw.len() < expected {
                return Err(VideoError::Capture(format!(
                    "camera frame is {} bytes, expected at least {expected}",
                    raw.len()
                )));
            }
            if stride == width {
                return Ok(raw[..expected].to_vec());
            }
            let mut data = vec![0u8; expected];
            for row in 0..height {
                let source = row * stride;
                data[row * width..(row + 1) * width].copy_from_slice(&raw[source..source + width]);
            }
            let uv_start = stride * height;
            for row in 0..height / 2 {
                let source = uv_start + row * stride;
                let destination = width * height + row * width;
                data[destination..destination + width]
                    .copy_from_slice(&raw[source..source + width]);
            }
            Ok(data)
        }
        other => Err(VideoError::UnsupportedFormat(other.name())),
    }
}

fn capture_at(operation: &str, error: std::io::Error) -> VideoError {
    VideoError::Capture(format!("{operation}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{pixel_format, repack};
    use crate::frame::PixelFormat;
    use crate::source::{SourceInfo, SourceKind};

    fn info(width: u32, height: u32, format: PixelFormat) -> SourceInfo {
        SourceInfo {
            width,
            height,
            format,
            frame_rate_num: 30,
            frame_rate_den: 1,
            kind: SourceKind::Camera,
        }
    }

    #[test]
    fn the_supported_fourcc_codes_map_to_a_format() {
        assert_eq!(pixel_format(b"YUYV"), Some(PixelFormat::Yuyv));
        assert_eq!(pixel_format(b"NV12"), Some(PixelFormat::Nv12));
        assert_eq!(pixel_format(b"MJPG"), None);
        assert_eq!(pixel_format(b"H264"), None);
    }

    #[test]
    fn a_padded_yuyv_row_is_repacked() {
        let info = info(4, 2, PixelFormat::Yuyv);
        let raw = [
            1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0, 0,
        ];
        let packed = repack(&raw, &info, 12).expect("repack");
        assert_eq!(
            packed,
            vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]
        );
    }

    #[test]
    fn a_short_buffer_is_rejected() {
        let info = info(4, 2, PixelFormat::Yuyv);
        assert!(repack(&[0u8; 4], &info, 8).is_err());
    }
}
