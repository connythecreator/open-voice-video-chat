//! The per-call video capture service.
//!
//! Each camera or screen capture runs on its own OS thread, because the
//! capture backends and the encoder workers are synchronous and because a
//! portal dialog or a slow encoder must not block the daemon runtime. The
//! thread owns a [`VideoPipeline`] and sends complete encoded access units to
//! the daemon's video pump, which fragments and routes them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ovvc_core::{ChannelId, GuildId};
use ovvc_ipc::VideoSourceKind;
use ovvc_video::{
    AutoEncoder, CameraSettings, FfmpegSettings, ScreenSettings, ScreenStopper, VideoEncoder,
    VideoPipeline, VideoSource, open_screen_with_stopper,
};

/// How many encoded units this service will let wait for the daemon pump.
///
/// The event channel is deeper than this so control events are never lost, but
/// video must not fill it: a deep FIFO turns a slow consumer into seconds of
/// stale pictures (at 15 fps, 64 units is more than four seconds). When this
/// many are already queued the capture thread idles, which stops feeding the
/// encoder so its own small input queue drops *capture* frames. Dropping before
/// the encoder keeps VP9 inter-frame references intact; dropping encoded units
/// downstream would not.
const MAX_QUEUED_VIDEO_UNITS: usize = 2;

/// How long to idle while the pump is behind before rechecking.
const QUEUE_BACKOFF: Duration = Duration::from_millis(2);

/// Everything the capture thread needs.
#[derive(Debug, Clone)]
pub struct VideoServiceConfig {
    pub guild_id: GuildId,
    pub channel_id: ChannelId,
    pub source: VideoSourceKind,
    pub camera_index: usize,
    /// Requested camera size and rate; the backend reports what it chose.
    pub camera: CameraSettings,
    pub screen: ScreenSettings,
    pub keyframe_interval: u64,
    pub encoder: FfmpegSettings,
    pub generation: u64,
}

/// What the capture thread reports to the daemon.
#[derive(Debug)]
pub enum VideoServiceEvent {
    Started {
        width: u32,
        height: u32,
        frame_rate_num: u32,
        frame_rate_den: u32,
        backend: String,
        /// The encoder that actually ran, including a software fallback.
        encoder: String,
    },
    Unit {
        timestamp_ms: u64,
        width: u32,
        height: u32,
        keyframe: bool,
        payload: Vec<u8>,
    },
    /// The encoder's measured latency and the units it produced in the last
    /// second, so the auto-optimiser can trade resolution for a steady rate.
    Stats {
        latency_ms: u64,
        fps: f32,
    },
    Stopped,
    Error(String),
}

/// A service event tagged with the call and service generation it belongs to.
#[derive(Debug)]
pub struct VideoEventEnvelope {
    pub guild_id: GuildId,
    pub channel_id: ChannelId,
    pub generation: u64,
    pub event: VideoServiceEvent,
}

/// Stops a running capture thread from another thread.
pub struct VideoHandle {
    stop: Arc<AtomicBool>,
    keyframe: Arc<AtomicBool>,
    stopper: Arc<Mutex<Option<ScreenStopper>>>,
}

impl VideoHandle {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(guard) = self.stopper.lock()
            && let Some(stopper) = guard.as_ref()
        {
            stopper.stop();
        }
    }

    /// Ask the capture thread to key its next frame.
    ///
    /// A peer that just joined cannot decode until a keyframe arrives, so the
    /// daemon requests one instead of waiting for the interval.
    pub fn request_keyframe(&self) {
        self.keyframe.store(true, Ordering::Relaxed);
    }
}

/// Spawn the capture thread. The source opens inside the thread, so a portal
/// dialog never blocks the daemon runtime.
pub fn spawn(
    config: VideoServiceConfig,
    events: tokio::sync::mpsc::Sender<VideoEventEnvelope>,
) -> Result<(VideoHandle, JoinHandle<()>), String> {
    let stop = Arc::new(AtomicBool::new(false));
    let keyframe = Arc::new(AtomicBool::new(false));
    let stopper = Arc::new(Mutex::new(None));
    let handle = VideoHandle {
        stop: stop.clone(),
        keyframe: keyframe.clone(),
        stopper: stopper.clone(),
    };
    let thread = thread::Builder::new()
        .name("ovvc-video-service".to_string())
        .spawn(move || {
            let result = run(&config, &events, &stop, &keyframe, &stopper);
            if let Err(error) = &result {
                let _ = send(&events, &config, VideoServiceEvent::Error(error.clone()));
            }
            let _ = send(&events, &config, VideoServiceEvent::Stopped);
        })
        .map_err(|error| format!("could not start the video thread: {error}"))?;
    Ok((handle, thread))
}

fn run(
    config: &VideoServiceConfig,
    events: &tokio::sync::mpsc::Sender<VideoEventEnvelope>,
    stop: &AtomicBool,
    keyframe: &AtomicBool,
    stopper_slot: &Mutex<Option<ScreenStopper>>,
) -> Result<(), String> {
    let (source, stopper) = open_source(config)?;
    if let Some(stopper) = stopper
        && let Ok(mut slot) = stopper_slot.lock()
    {
        *slot = Some(stopper);
    }
    let info = *source.info();
    let mut encoder_settings = config.encoder.clone();
    encoder_settings.keyframe_interval = config.keyframe_interval.max(1);
    let encoder =
        AutoEncoder::select(&info, &encoder_settings).map_err(|error| error.to_string())?;
    let backend = encoder.backend().to_string();
    let encoder_name = encoder.detail().to_string();
    let mut pipeline =
        VideoPipeline::new(source, encoder).with_keyframe_interval(config.keyframe_interval.max(1));
    send(
        events,
        config,
        VideoServiceEvent::Started {
            width: info.width,
            height: info.height,
            frame_rate_num: info.frame_rate_num,
            frame_rate_den: info.frame_rate_den,
            backend,
            encoder: encoder_name,
        },
    )?;
    let mut stats_at = Instant::now();
    let mut units_since_stats = 0u32;
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if keyframe.swap(false, Ordering::Relaxed) {
            pipeline.force_keyframe();
        }
        // Never let the transport's backlog grow into stale pictures. Idling
        // here backpressures the encoder's small input queue instead.
        if events.is_closed() {
            break;
        }
        let queued = events.max_capacity().saturating_sub(events.capacity());
        if queued >= MAX_QUEUED_VIDEO_UNITS {
            thread::sleep(QUEUE_BACKOFF);
            continue;
        }
        match pipeline.next_packet() {
            Ok(Some(packet)) => {
                let latency_ms = pipeline.encoder().stats().last_latency_ms;
                units_since_stats = units_since_stats.saturating_add(1);
                send(
                    events,
                    config,
                    VideoServiceEvent::Unit {
                        timestamp_ms: packet.timestamp_us / 1000,
                        width: packet.width,
                        height: packet.height,
                        keyframe: packet.keyframe,
                        payload: packet.payload,
                    },
                )?;
                let elapsed = stats_at.elapsed();
                if elapsed >= Duration::from_secs(1) {
                    let fps = units_since_stats as f32 / elapsed.as_secs_f32();
                    send(events, config, VideoServiceEvent::Stats { latency_ms, fps })?;
                    stats_at = Instant::now();
                    units_since_stats = 0;
                }
            }
            Ok(None) => break,
            Err(error) => return Err(error.to_string()),
        }
    }
    Ok(())
}

fn open_source(
    config: &VideoServiceConfig,
) -> Result<(Box<dyn VideoSource>, Option<ScreenStopper>), String> {
    match config.source {
        VideoSourceKind::Screen => {
            let (source, stopper) =
                open_screen_with_stopper(&config.screen).map_err(|error| error.to_string())?;
            Ok((source, Some(stopper)))
        }
        VideoSourceKind::Camera => open_camera(config),
    }
}

#[cfg(all(target_os = "linux", feature = "v4l2"))]
fn open_camera(
    config: &VideoServiceConfig,
) -> Result<(Box<dyn VideoSource>, Option<ScreenStopper>), String> {
    let camera = ovvc_video::V4l2Camera::open_with(config.camera_index, config.camera)
        .map_err(|error| error.to_string())?;
    Ok((Box::new(camera), None))
}

#[cfg(windows)]
fn open_camera(
    config: &VideoServiceConfig,
) -> Result<(Box<dyn VideoSource>, Option<ScreenStopper>), String> {
    let camera = ovvc_video::MediaFoundationCamera::open_with(config.camera_index, config.camera)
        .map_err(|error| error.to_string())?;
    Ok((Box::new(camera), None))
}

#[cfg(not(any(all(target_os = "linux", feature = "v4l2"), windows)))]
fn open_camera(
    config: &VideoServiceConfig,
) -> Result<(Box<dyn VideoSource>, Option<ScreenStopper>), String> {
    Err(format!(
        "this daemon build has no camera backend for camera {}; rebuild with the \
         platform camera feature",
        config.camera_index
    ))
}

fn send(
    events: &tokio::sync::mpsc::Sender<VideoEventEnvelope>,
    config: &VideoServiceConfig,
    event: VideoServiceEvent,
) -> Result<(), String> {
    events
        .blocking_send(VideoEventEnvelope {
            guild_id: config.guild_id,
            channel_id: config.channel_id,
            generation: config.generation,
            event,
        })
        .map_err(|_| "the video event receiver closed".to_string())
}
