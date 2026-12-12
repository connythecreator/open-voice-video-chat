//! Wayland screen capture through the xdg-desktop-portal ScreenCast session.
//!
//! The portal shows the system picker and returns a PipeWire node and a remote
//! fd. A GStreamer `pipewiresrc` process reads that node, converts to I420 at
//! the requested size and writes raw frames to stdout, where the shared child
//! frame reader picks them up. The portal session and the fd stay alive for as
//! long as this source exists.

use std::os::fd::{AsRawFd, OwnedFd};
use std::process::Command;

use ashpd::desktop::screencast::{
    CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    StartCastOptions,
};
use ashpd::desktop::{CreateSessionOptions, Session};
use tokio::runtime::Runtime;

use crate::Result;
use crate::VideoError;
use crate::frame::{PixelFormat, VideoFrame};
use crate::screen::{ChildFrames, ScreenSettings, ScreenStopper, fit_within};
use crate::source::{SourceInfo, SourceKind, VideoSource};

/// A screen source backed by the portal and a GStreamer PipeWire worker.
pub struct PortalScreenSource {
    frames: ChildFrames,
    _fd: OwnedFd,
    session: Session<Screencast>,
    runtime: Runtime,
}

impl PortalScreenSource {
    pub fn open(settings: &ScreenSettings) -> Result<Self> {
        settings.validate()?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|error| VideoError::Capture(format!("screen portal runtime: {error}")))?;

        let (session, fd, node, width, height) = runtime
            .block_on(async {
                let screencast = Screencast::new().await.map_err(|error| error.to_string())?;
                let session = screencast
                    .create_session(CreateSessionOptions::default())
                    .await
                    .map_err(|error| error.to_string())?;
                screencast
                    .select_sources(
                        &session,
                        SelectSourcesOptions::default()
                            .set_sources(SourceType::MONITOR | SourceType::WINDOW)
                            .set_multiple(settings.multiple)
                            .set_cursor_mode(if settings.cursor {
                                CursorMode::EMBEDDED
                            } else {
                                CursorMode::HIDDEN
                            }),
                    )
                    .await
                    .map_err(|error| error.to_string())?
                    .response()
                    .map_err(|error| error.to_string())?;
                let streams = screencast
                    .start(&session, None, StartCastOptions::default())
                    .await
                    .map_err(|error| error.to_string())?
                    .response()
                    .map_err(|error| error.to_string())?;
                let stream = streams
                    .streams()
                    .first()
                    .ok_or_else(|| "the portal returned no screen streams".to_string())?;
                let node = stream.pipe_wire_node_id();
                let source_size = stream
                    .size()
                    .map(|(width, height)| (width.max(2) as u32, height.max(2) as u32))
                    .unwrap_or((settings.width, settings.height));
                let (width, height) = fit_within(
                    source_size.0,
                    source_size.1,
                    settings.width,
                    settings.height,
                );
                let fd = screencast
                    .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
                    .await
                    .map_err(|error| error.to_string())?;
                Ok::<_, String>((session, fd, node, width, height))
            })
            .map_err(|error| VideoError::Capture(format!("screen portal: {error}")))?;

        // GStreamer opens the fd by number in the child, so it has to survive
        // exec. The portal hands it over close-on-exec.
        let raw_fd = fd.as_raw_fd();
        let flags = unsafe { libc::fcntl(raw_fd, libc::F_GETFD) };
        if flags < 0 {
            return Err(VideoError::Capture(format!(
                "screen portal: could not read the fd flags: {}",
                std::io::Error::last_os_error()
            )));
        }
        if unsafe { libc::fcntl(raw_fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) } < 0 {
            return Err(VideoError::Capture(format!(
                "screen portal: could not clear close-on-exec: {}",
                std::io::Error::last_os_error()
            )));
        }

        let info = SourceInfo {
            width,
            height,
            format: PixelFormat::I420,
            frame_rate_num: settings.frame_rate_num,
            frame_rate_den: settings.frame_rate_den,
            kind: SourceKind::Screen,
        };
        let caps = format!(
            "video/x-raw,format=I420,width={width},height={height},framerate={}/{}",
            settings.frame_rate_num, settings.frame_rate_den
        );
        let mut command = Command::new("gst-launch-1.0");
        command.args([
            "-q".to_string(),
            "pipewiresrc".to_string(),
            format!("fd={raw_fd}"),
            format!("path={node}"),
            "client-name=ovvc".to_string(),
            "!".to_string(),
            "videoconvert".to_string(),
            "!".to_string(),
            "videoscale".to_string(),
            "!".to_string(),
            "videorate".to_string(),
            "!".to_string(),
            caps,
            "!".to_string(),
            "fdsink".to_string(),
            "fd=1".to_string(),
            "sync=false".to_string(),
        ]);
        let frames = ChildFrames::spawn(command, info, "gstreamer pipewiresrc")?;
        Ok(Self {
            frames,
            _fd: fd,
            session,
            runtime,
        })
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

impl VideoSource for PortalScreenSource {
    fn info(&self) -> &SourceInfo {
        self.frames.info()
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        self.frames.next_frame()
    }
}

impl Drop for PortalScreenSource {
    fn drop(&mut self) {
        // Stop the GStreamer worker first, then close the portal session while
        // the runtime is still alive. The remaining fields drop afterwards.
        self.frames.stopper().stop();
        let _ = self.runtime.block_on(self.session.close());
    }
}
