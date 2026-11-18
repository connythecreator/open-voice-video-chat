//! Screen capture sources.
//!
//! On Wayland the source goes through the xdg-desktop-portal ScreenCast
//! session and a GStreamer pipewiresrc worker, which is the only supported way
//! to see the whole desktop. On X11 and Windows an FFmpeg worker grabs the
//! screen. Both are separate processes that deliver raw I420 frames, so the
//! rest of the video crate does not care which one is running.
//!
//! Each worker has a small bounded channel and a reader thread. A slow
//! consumer drops frames instead of blocking the display server, and a stop
//! handle can kill the worker from another thread when a call ends.

use std::io::{BufReader, Read};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::frame::{PixelFormat, VideoFrame};
use crate::source::{SourceInfo, SourceKind, VideoSource};
use crate::{MAX_VIDEO_DIMENSION, Result, VideoError};

/// Screen capture tuning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenSettings {
    /// Output size after scaling. Both dimensions must be even.
    pub width: u32,
    pub height: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
    /// Draw the mouse pointer into the stream.
    pub cursor: bool,
    /// Let the portal picker offer more than one source. Only the first stream
    /// is captured.
    pub multiple: bool,
}

impl Default for ScreenSettings {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            frame_rate_num: 15,
            frame_rate_den: 1,
            cursor: true,
            multiple: false,
        }
    }
}

impl ScreenSettings {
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
        if self.frame_rate_num == 0 || self.frame_rate_den == 0 {
            return Err(VideoError::Capture(
                "screen frame rate must be non-zero".to_string(),
            ));
        }
        Ok(())
    }

    pub(crate) fn source_info(&self) -> SourceInfo {
        SourceInfo {
            width: self.width,
            height: self.height,
            format: PixelFormat::I420,
            frame_rate_num: self.frame_rate_num,
            frame_rate_den: self.frame_rate_den,
            kind: SourceKind::Screen,
        }
    }
}

/// A handle that can stop a screen worker from another thread.
#[derive(Clone)]
pub struct ScreenStopper {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl ScreenStopper {
    /// Ask the worker to finish and kill it. Safe to call more than once.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            let _ = child.kill();
        }
    }
}

/// A child process that writes fixed-size I420 frames to stdout.
pub(crate) struct ChildFrames {
    info: SourceInfo,
    frames: Receiver<Result<VideoFrame>>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    dropped: Arc<AtomicU64>,
}

impl ChildFrames {
    pub(crate) fn spawn(
        mut command: Command,
        info: SourceInfo,
        label: &'static str,
    ) -> Result<Self> {
        let frame_len = info
            .format
            .frame_len(info.width, info.height)
            .ok_or(VideoError::FrameTooLarge)?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .map_err(|error| VideoError::Capture(format!("{label}: could not start: {error}")))?;
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(VideoError::Capture(format!("{label}: no stdout")));
        };
        let Some(stderr) = child.stderr.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err(VideoError::Capture(format!("{label}: no stderr")));
        };
        let child = Arc::new(Mutex::new(Some(child)));
        let (sender, frames) = sync_channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicU64::new(0));
        let diagnostics = Arc::new(Mutex::new(String::new()));

        let stderr_store = diagnostics.clone();
        let stderr_thread = thread::spawn(move || {
            let mut text = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut text);
            if let Ok(mut stored) = stderr_store.lock() {
                stored.push_str(&text);
            }
        });

        let reader_stop = stop.clone();
        let reader_diagnostics = diagnostics.clone();
        let reader_dropped = dropped.clone();
        let reader = thread::spawn(move || {
            let mut stdout = BufReader::new(stdout);
            let started = Instant::now();
            loop {
                let mut data = vec![0u8; frame_len];
                match stdout.read_exact(&mut data) {
                    Ok(()) => {
                        let timestamp_us =
                            started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                        match VideoFrame::new(
                            info.width,
                            info.height,
                            info.format,
                            data,
                            timestamp_us,
                        ) {
                            Ok(frame) => match sender.try_send(Ok(frame)) {
                                Ok(()) => {}
                                Err(TrySendError::Full(_)) => {
                                    reader_dropped.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(TrySendError::Disconnected(_)) => return,
                            },
                            Err(error) => {
                                let _ = sender.try_send(Err(error));
                                return;
                            }
                        }
                    }
                    Err(error) => {
                        if !reader_stop.load(Ordering::Relaxed) {
                            let text = reader_diagnostics
                                .lock()
                                .map(|text| text.trim().to_string())
                                .unwrap_or_default();
                            let message = if text.is_empty() {
                                format!("{label}: {error}")
                            } else {
                                format!("{label}: {error}: {text}")
                            };
                            let _ = sender.try_send(Err(VideoError::Capture(message)));
                        }
                        return;
                    }
                }
            }
        });

        Ok(Self {
            info,
            frames,
            stop,
            child,
            reader: Some(reader),
            stderr: Some(stderr_thread),
            dropped,
        })
    }

    pub(crate) fn info(&self) -> &SourceInfo {
        &self.info
    }

    pub(crate) fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        match self.frames.recv() {
            Ok(frame) => frame.map(Some),
            Err(_) => Ok(None),
        }
    }

    pub(crate) fn stopper(&self) -> ScreenStopper {
        ScreenStopper {
            stop: self.stop.clone(),
            child: self.child.clone(),
        }
    }

    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }
}

impl Drop for ChildFrames {
    fn drop(&mut self) {
        self.stopper().stop();
        if let Some(reader) = self.reader.take() {
            join_bounded(reader);
        }
        if let Some(stderr) = self.stderr.take() {
            join_bounded(stderr);
        }
        if let Ok(mut guard) = self.child.lock()
            && let Some(child) = guard.as_mut()
        {
            // reap without blocking if the process is still running
            let _ = child.try_wait();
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

/// An FFmpeg screen grabber for X11 and Windows.
pub struct FfmpegScreenSource {
    frames: ChildFrames,
}

impl FfmpegScreenSource {
    pub fn open(settings: &ScreenSettings) -> Result<Self> {
        settings.validate()?;
        let info = settings.source_info();
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        let rate = format!("{}/{}", settings.frame_rate_num, settings.frame_rate_den);
        let mut command = Command::new("ffmpeg");
        command.args(["-hide_banner", "-loglevel", "error", "-nostdin"]);

        #[cfg(target_os = "linux")]
        {
            let display = std::env::var("DISPLAY").map_err(|_| {
                VideoError::Capture(
                    "X11 screen capture needs DISPLAY; on Wayland use the portal backend"
                        .to_string(),
                )
            })?;
            command.args([
                "-f",
                "x11grab",
                "-framerate",
                &rate,
                "-draw_mouse",
                if settings.cursor { "1" } else { "0" },
                "-i",
                &display,
            ]);
        }
        #[cfg(target_os = "windows")]
        {
            command.args([
                "-f",
                "gdigrab",
                "-framerate",
                &rate,
                "-draw_mouse",
                if settings.cursor { "1" } else { "0" },
                "-i",
                "desktop",
            ]);
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows")))]
        {
            return Err(VideoError::UnsupportedFormat(
                "screen capture is not implemented on this platform",
            ));
        }

        command.args([
            "-vf",
            &format!("scale={}:{}", settings.width, settings.height),
            "-pix_fmt",
            "yuv420p",
            "-an",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let frames = ChildFrames::spawn(command, info, "ffmpeg screen capture")?;
        Ok(Self { frames })
    }

    /// Stop the worker from another thread.
    pub fn stopper(&self) -> ScreenStopper {
        self.frames.stopper()
    }

    /// Frames dropped because the consumer was slower than the capture.
    pub fn dropped(&self) -> u64 {
        self.frames.dropped()
    }
}

impl VideoSource for FfmpegScreenSource {
    fn info(&self) -> &SourceInfo {
        self.frames.info()
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        self.frames.next_frame()
    }
}

/// Open the best screen source for this session, with a handle that can stop
/// it from another thread.
///
/// Wayland requires the portal. X11 uses FFmpeg's x11grab and Windows uses
/// FFmpeg's gdigrab, so both need the `ffmpeg` binary at runtime.
pub fn open_screen_with_stopper(
    settings: &ScreenSettings,
) -> Result<(Box<dyn VideoSource>, ScreenStopper)> {
    settings.validate()?;
    #[cfg(target_os = "linux")]
    {
        if is_wayland() {
            let source = crate::portal_screen::PortalScreenSource::open(settings)?;
            let stopper = source.stopper();
            return Ok((Box::new(source), stopper));
        }
    }
    let source = FfmpegScreenSource::open(settings)?;
    let stopper = source.stopper();
    Ok((Box::new(source), stopper))
}

/// Open the best screen source for this session.
pub fn open_screen(settings: &ScreenSettings) -> Result<Box<dyn VideoSource>> {
    Ok(open_screen_with_stopper(settings)?.0)
}

/// Whether this session is a Wayland desktop.
pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        || std::env::var("XDG_SESSION_TYPE")
            .map(|value| value.eq_ignore_ascii_case("wayland"))
            .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::ScreenSettings;
    use crate::VideoError;

    #[test]
    fn the_default_settings_are_valid() {
        ScreenSettings::default().validate().expect("valid");
    }

    #[test]
    fn odd_dimensions_are_rejected() {
        let settings = ScreenSettings {
            width: 1921,
            height: 1080,
            ..ScreenSettings::default()
        };
        assert!(matches!(
            settings.validate(),
            Err(VideoError::OddDimensions { .. })
        ));
    }

    #[test]
    fn a_zero_frame_rate_is_rejected() {
        let settings = ScreenSettings {
            frame_rate_num: 0,
            ..ScreenSettings::default()
        };
        assert!(matches!(settings.validate(), Err(VideoError::Capture(_))));
    }
}
