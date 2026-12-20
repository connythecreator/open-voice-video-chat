//! Screen capture sources.
//!
//! On Wayland the source goes through the xdg-desktop-portal ScreenCast
//! session and a GStreamer pipewiresrc worker, which is the only supported way
//! to see the whole desktop. On X11 an FFmpeg worker grabs the screen. On
//! Windows a native GDI `BitBlt` source captures the virtual desktop without
//! an external program; `OVVC_SCREEN_CAPTURE=ffmpeg` selects the FFmpeg
//! `gdigrab` path instead. Each worker has a small bounded channel and a
//! reader thread. A slow consumer drops frames instead of blocking the display
//! server, and a stop handle can kill the worker from another thread when a
//! call ends.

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
    /// Maximum output box. The actual frame preserves the source aspect and
    /// is fitted inside this box; both output dimensions stay even.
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
}

/// A handle that can stop a screen worker from another thread.
#[derive(Clone)]
pub struct ScreenStopper {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl ScreenStopper {
    /// A stopper for a source that owns a thread but no child process.
    #[cfg(target_os = "windows")]
    pub(crate) fn from_flag(stop: Arc<AtomicBool>) -> Self {
        Self {
            stop,
            child: Arc::new(Mutex::new(None)),
        }
    }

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

pub(crate) fn join_bounded(handle: JoinHandle<()>) {
    let deadline = Instant::now() + Duration::from_millis(500);
    while !handle.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    if handle.is_finished() {
        let _ = handle.join();
    }
}

/// Fit a source size inside a maximum box, preserving the source aspect.
///
/// The result is even on both axes because I420 requires it. A zero source
/// falls back to the box.
pub(crate) fn fit_within(source_w: u32, source_h: u32, box_w: u32, box_h: u32) -> (u32, u32) {
    if source_w == 0 || source_h == 0 || box_w == 0 || box_h == 0 {
        return (box_w.max(2) & !1, box_h.max(2) & !1);
    }
    let scale = (box_w as f64 / source_w as f64).min(box_h as f64 / source_h as f64);
    let even = |value: f64| ((value.floor() as u32).max(2)) & !1;
    (even(source_w as f64 * scale), even(source_h as f64 * scale))
}

/// The current screen size in pixels. The full display is what the grabber
/// captures; the aspect of this size is the aspect the call stage must show.
#[cfg(target_os = "linux")]
pub(crate) fn display_size() -> Option<(u32, u32)> {
    let output = Command::new("xdpyinfo").output().ok()?;
    if output.status.success() {
        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            if let Some(rest) = line.trim().strip_prefix("dimensions:") {
                let dims = rest.split_whitespace().next()?;
                let (width, height) = dims.split_once('x')?;
                if let (Ok(width), Ok(height)) = (width.parse(), height.parse()) {
                    return Some((width, height));
                }
            }
        }
    }
    // xdpyinfo is not universal; xrandr is the fallback.
    let output = Command::new("xrandr").arg("--query").output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        if !line.contains('*') {
            continue;
        }
        let token = line.split_whitespace().find(|part| part.contains('x'))?;
        let token = token.split('+').next().unwrap_or(token);
        let (width, height) = token.split_once('x')?;
        if let (Ok(width), Ok(height)) = (width.parse(), height.parse()) {
            return Some((width, height));
        }
    }
    None
}

#[cfg(target_os = "windows")]
pub(crate) fn display_size() -> Option<(u32, u32)> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    };
    // SAFETY: GetSystemMetrics is a pure query and both indices are valid.
    let (width, height) = unsafe {
        (
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    (width > 0 && height > 0).then_some((width as u32, height as u32))
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub(crate) fn display_size() -> Option<(u32, u32)> {
    None
}

/// An FFmpeg screen grabber for X11 and Windows.
pub struct FfmpegScreenSource {
    frames: ChildFrames,
}

impl FfmpegScreenSource {
    pub fn open(settings: &ScreenSettings) -> Result<Self> {
        settings.validate()?;
        // Capture the full display and fit it inside the requested box. The
        // frame keeps the display's shape instead of being stretched to 16:9.
        let (source_w, source_h) = display_size().unwrap_or((settings.width, settings.height));
        let (width, height) = fit_within(source_w, source_h, settings.width, settings.height);
        let info = SourceInfo {
            width,
            height,
            format: PixelFormat::I420,
            frame_rate_num: settings.frame_rate_num,
            frame_rate_den: settings.frame_rate_den,
            kind: SourceKind::Screen,
        };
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
            &format!("scale={width}:{height}"),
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
    #[cfg(target_os = "windows")]
    {
        // GDI BitBlt is the native default and needs no external program. The
        // FFmpeg gdigrab path remains available for comparison or fallback.
        let use_ffmpeg = std::env::var("OVVC_SCREEN_CAPTURE")
            .map(|value| value.eq_ignore_ascii_case("ffmpeg"))
            .unwrap_or(false);
        if !use_ffmpeg {
            let source = crate::gdi_screen::GdiScreenSource::open(settings)?;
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

    #[cfg(target_os = "windows")]
    #[test]
    fn the_windows_display_size_is_available() {
        let (width, height) = super::display_size().expect("a virtual desktop size");
        assert!(width > 0 && height > 0);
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

#[cfg(test)]
mod aspect_tests {
    use super::fit_within;

    #[test]
    fn fit_within_preserves_the_source_aspect() {
        assert_eq!(fit_within(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(fit_within(1920, 1200, 1920, 1080), (1728, 1080));
        assert_eq!(fit_within(2560, 1080, 1920, 1080), (1920, 810));
        assert_eq!(fit_within(1000, 2000, 1920, 1080), (540, 1080));
        assert_eq!(fit_within(0, 0, 1280, 720), (1280, 720));
        for (w, h) in [
            fit_within(1920, 1200, 1920, 1080),
            fit_within(2560, 1080, 1920, 1080),
            fit_within(1000, 2000, 1920, 1080),
        ] {
            assert_eq!(w % 2, 0);
            assert_eq!(h % 2, 0);
        }
    }
}
