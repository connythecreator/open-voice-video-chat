//! The primary encoder: FFmpeg, run as an out-of-line subprocess.
//!
//! Encoding can take longer than a frame interval, so nothing here runs on the
//! capture thread. [`FfmpegEncoder::encode`] only pushes a frame onto a small
//! bounded queue and drains whatever access units are already finished; a
//! writer thread feeds FFmpeg's stdin, a reader thread parses IVF frames from
//! its stdout, and a stderr thread keeps diagnostics off the pipe. When the
//! queue is full the oldest waiting frame goes and the newest replaces it, so
//! the encoder always works on the freshest picture and the delay a caller can
//! inherit stays bounded by one queue slot instead of growing into a stale
//! backlog. Frames are dropped before the encoder, never after: VP9 predicts
//! from the previously encoded frame, and a capture frame the encoder never saw
//! cannot break a reference the bitstream already relies on.
//!
//! The process is fed raw I420 and asked for VP9 in IVF framing by default;
//! `libvpx-vp9` is realtime capable and is the codec the str0m RTP path can
//! carry. AV1 (`libsvtav1`, `av1_nvenc` and friends) is still selectable by
//! name, and a machine without FFmpeg falls back to the pure-Rust rav1e AV1
//! encoder.
//!
//! Because the worker encodes behind the capture, an output unit can arrive
//! while the pipeline is holding a much later frame. Each unit therefore takes
//! its timestamp and keyframe flag from the frame that produced it, not from
//! the frame the pipeline happens to hold.
//!
//! The `keyframe` argument is a request, not a command. Rawvideo input carries
//! no per-frame keyframe signal, so FFmpeg keys on its own `-g` schedule, and
//! [`FfmpegEncoder::new`] holds that schedule to at most one second of frames
//! no matter what the caller asks for. That caps the wait after a lost frame at
//! about a second. Keying on one exact frame needs a control channel the
//! pipe does not have: restarting the subprocess would write a second IVF
//! header into the stream, and FFmpeg exposes no way to retime `-g` on a
//! running encoder. Exact forcing therefore belongs with a direct libvpx
//! encoder, not with this subprocess. The reader parses each AV1 frame's OBU
//! header, so the flag on the returned unit is the encoder's actual frame type.
//!
//! Timestamps are paired with output frames in input order, one packet per
//! frame. That holds for the software encoders this crate selects, which do not
//! reorder under the low-delay settings; a hardware encoder with B-frames would
//! need the IVF pts map instead.
//!
//! The added latency is reported through [`VideoEncoder::stats`] so the audio
//! path can delay playback by the same amount and keep the two in sync.

use std::collections::VecDeque;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::frame::{PixelFormat, VideoFrame};
use crate::pipeline::{EncodedUnit, EncoderStats, VideoEncoder};
use crate::source::SourceInfo;
use crate::{Result, VideoError};

/// How FFmpeg is invoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegSettings {
    /// The ffmpeg executable. A path is allowed, so a bundled binary works.
    pub binary: String,
    /// The video encoder name, for example `libvpx-vp9`, `libsvtav1`,
    /// `av1_nvenc` or `av1_vaapi`.
    pub codec: String,
    /// Encoder speed: `-cpu-used` for libvpx, `-preset` for the AV1 libavcodec
    /// encoders.
    pub preset: String,
    /// Constant quality, passed as `-crf` for the libavcodec encoders.
    pub crf: u32,
    /// Optional bitrate ceiling in kbps. `0` keeps constant-quality mode.
    /// A positive value passes `-b:v`/`-maxrate` and, for libvpx, keeps the CRF
    /// as a constrained-quality floor.
    pub bitrate_kbps: u32,
    /// Maximum frames between keyframes.
    ///
    /// This is a ceiling. [`FfmpegEncoder::new`] clamps it to one second of
    /// frames, so a lost frame costs at most a second of recovery.
    pub keyframe_interval: u64,
    /// How many frames may wait for the worker. Frames beyond this displace the
    /// oldest waiting one, so the queue never grows stale.
    pub queue_depth: usize,
    /// Extra arguments for a hardware encoder, inserted before the output.
    pub extra_args: Vec<String>,
}

impl Default for FfmpegSettings {
    fn default() -> Self {
        Self {
            binary: "ffmpeg".to_string(),
            // VP9 is the wire codec the str0m RTP path can carry. AV1 is still
            // selectable by name, and rav1e remains the pure-Rust fallback.
            codec: "libvpx-vp9".to_string(),
            preset: "8".to_string(),
            crf: 35,
            bitrate_kbps: 0,
            keyframe_interval: 60,
            // One slot: the encoder is the slow stage, so a second waiting
            // frame only buys a staler picture. The ignored latency harness
            // measures the same p50 and p95 at depth 1 and depth 2 from 720p15
            // to 1080p60, with no drops at either, so the tighter bound costs
            // nothing that was measured.
            queue_depth: 1,
            extra_args: Vec::new(),
        }
    }
}

struct FrameJob {
    data: Vec<u8>,
    timestamp_us: u64,
    enqueued: Instant,
}

struct TimedFrame {
    timestamp_us: u64,
    enqueued: Instant,
}

/// The encoder's input queue.
///
/// A `sync_channel` would have to refuse the newest frame, which leaves a stale
/// frame ahead of it. Instead the queue keeps the newest `capacity` frames and
/// pops the oldest first, so the worker always encodes the freshest picture
/// available while the caller never blocks.
struct FrameQueue {
    state: Mutex<QueueState>,
    ready: Condvar,
}

struct QueueState {
    jobs: VecDeque<FrameJob>,
    capacity: usize,
    closed: bool,
}

/// What happened to a frame offered to a [`FrameQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PushResult {
    /// Queued, and no waiting frame was displaced.
    Queued,
    /// Queued, and the oldest waiting frame was dropped to make room.
    DroppedOldest,
    /// The worker has stopped taking frames.
    Closed,
}

impl FrameQueue {
    fn new(capacity: usize) -> Self {
        Self {
            state: Mutex::new(QueueState {
                jobs: VecDeque::new(),
                capacity: capacity.max(1),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }

    /// Lock the state, ignoring poisoning: a panic in the writer must not stop
    /// the reader from finishing the frames already in hand.
    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn push(&self, job: FrameJob) -> PushResult {
        let mut state = self.lock();
        if state.closed {
            return PushResult::Closed;
        }
        let mut displaced = false;
        while state.jobs.len() >= state.capacity {
            state.jobs.pop_front();
            displaced = true;
        }
        state.jobs.push_back(job);
        self.ready.notify_one();
        if displaced {
            PushResult::DroppedOldest
        } else {
            PushResult::Queued
        }
    }

    /// Take the oldest queued frame, waiting for one while the worker runs.
    /// Returns `None` once the queue is closed and drained.
    fn pop(&self) -> Option<FrameJob> {
        let mut state = self.lock();
        loop {
            if let Some(job) = state.jobs.pop_front() {
                return Some(job);
            }
            if state.closed {
                return None;
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        self.ready.notify_all();
    }
}

/// The GOP the worker actually runs with, in frames.
///
/// The caller's `keyframe_interval` is a ceiling, not a schedule. Recovery
/// after a lost frame costs up to one GOP, so a longer GOP is not worth the
/// bitrate it saves on a call that drops frames. The clamp is computed from the
/// source rate rather than assumed to be 30 fps, and never falls below one
/// frame.
fn gop_frames(info: &SourceInfo, settings: &FfmpegSettings) -> u64 {
    let numerator = u64::from(info.frame_rate_num.max(1));
    let denominator = u64::from(info.frame_rate_den.max(1));
    // ceil(fps) keeps a fractional rate such as 29.97 within one second.
    let one_second = numerator.div_ceil(denominator).max(1);
    settings.keyframe_interval.max(1).min(one_second)
}

/// The out-of-line FFmpeg encoder.
pub struct FfmpegEncoder {
    frames: Option<Arc<FrameQueue>>,
    packets: Receiver<EncodedUnit>,
    errors: Receiver<String>,
    stats: Arc<Mutex<EncoderStats>>,
    child: Arc<Mutex<Option<Child>>>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    stderr: Option<JoinHandle<()>>,
    waiter: Option<JoinHandle<()>>,
    exit: Option<Receiver<()>>,
    settings: FfmpegSettings,
    /// The GOP the worker actually runs with, after the one-second clamp.
    gop: u64,
}

impl FfmpegEncoder {
    pub fn new(info: &SourceInfo, settings: FfmpegSettings) -> Result<Self> {
        if info.width == 0 || info.height == 0 {
            return Err(VideoError::InvalidDimensions {
                width: info.width,
                height: info.height,
            });
        }
        let gop = gop_frames(info, &settings);
        let mut args = vec![
            "-hide_banner".to_string(),
            "-loglevel".to_string(),
            "error".to_string(),
            "-f".to_string(),
            "rawvideo".to_string(),
            "-pixel_format".to_string(),
            "yuv420p".to_string(),
            "-video_size".to_string(),
            format!("{}x{}", info.width, info.height),
            "-framerate".to_string(),
            format!(
                "{}/{}",
                info.frame_rate_num.max(1),
                info.frame_rate_den.max(1)
            ),
            "-i".to_string(),
            "pipe:0".to_string(),
            "-c:v".to_string(),
            settings.codec.clone(),
        ];
        if settings.codec == "libvpx-vp9" {
            // Real-time VP9: no lookahead, one pass, constant quality. The
            // preset field carries libvpx's cpu-used speed level.
            args.push("-deadline".to_string());
            args.push("realtime".to_string());
            args.push("-cpu-used".to_string());
            args.push(settings.preset.clone());
            args.push("-row-mt".to_string());
            args.push("1".to_string());
            args.push("-lag-in-frames".to_string());
            args.push("0".to_string());
            args.push("-b:v".to_string());
            args.push(if settings.bitrate_kbps > 0 {
                format!("{}k", settings.bitrate_kbps)
            } else {
                "0".to_string()
            });
            args.push("-crf".to_string());
            args.push(settings.crf.to_string());
            // Screen capture is what this encoder is for, and libvpx's
            // screen-content mode drops motion-search work that desktop frames
            // do not need. Both of these were checked against the libvpx-vp9
            // in ffmpeg 8.0, which accepts them and still emits one packet per
            // frame with `-lag-in-frames 0`.
            args.push("-tune-content".to_string());
            args.push("screen".to_string());
            args.push("-flags".to_string());
            args.push("+low_delay".to_string());
        } else if settings.codec == "libx264" || settings.codec == "libx265" {
            // Zero-latency tuning plus an explicit fixed GOP: no B-frames to
            // hold packets back, no scene-cut keyframe early, and a keyframe
            // never closer than the clamped interval. The IVF muxer this pipe
            // writes only accepts VP8, VP9 and AV1, so these encoders still
            // cannot be the wire codec; the flags are here so switching the
            // muxer later does not become a latency regression. Both encoders
            // accept every flag here (checked with ffmpeg 8.0 against matroska
            // output).
            args.push("-preset".to_string());
            args.push(settings.preset.clone());
            args.push("-crf".to_string());
            args.push(settings.crf.to_string());
            args.push("-tune".to_string());
            args.push("zerolatency".to_string());
            args.push("-keyint_min".to_string());
            args.push(gop.to_string());
            args.push("-sc_threshold".to_string());
            args.push("0".to_string());
            args.push("-bf".to_string());
            args.push("0".to_string());
        } else if settings.codec.starts_with("lib") {
            args.push("-preset".to_string());
            args.push(settings.preset.clone());
            args.push("-crf".to_string());
            args.push(settings.crf.to_string());
        }
        if settings.codec == "libsvtav1" {
            args.push("-svtav1-params".to_string());
            args.push("pred-struct=1".to_string());
        }
        if settings.bitrate_kbps > 0 && settings.codec != "libvpx-vp9" {
            // A ceiling for weak links. Two seconds of buffer bounds the
            // burst without adding encoder latency.
            args.push("-b:v".to_string());
            args.push(format!("{}k", settings.bitrate_kbps));
            args.push("-maxrate".to_string());
            args.push(format!("{}k", settings.bitrate_kbps));
            args.push("-bufsize".to_string());
            args.push(format!("{}k", settings.bitrate_kbps.saturating_mul(2)));
        }
        args.push("-g".to_string());
        args.push(gop.to_string());
        args.extend(settings.extra_args.iter().cloned());
        args.push("-f".to_string());
        args.push("ivf".to_string());
        args.push("pipe:1".to_string());

        let mut command = Command::new(&settings.binary);
        command
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        hide_console(&mut command);
        let mut child = command.spawn().map_err(|error| {
            VideoError::Encoder(format!("could not start {}: {error}", settings.binary))
        })?;
        let Some(stdin) = child.stdin.take() else {
            kill_and_wait(&mut child);
            return Err(VideoError::Encoder("ffmpeg has no stdin".to_string()));
        };
        let Some(stdout) = child.stdout.take() else {
            kill_and_wait(&mut child);
            return Err(VideoError::Encoder("ffmpeg has no stdout".to_string()));
        };
        let Some(stderr) = child.stderr.take() else {
            kill_and_wait(&mut child);
            return Err(VideoError::Encoder("ffmpeg has no stderr".to_string()));
        };
        let child = Arc::new(Mutex::new(Some(child)));

        let frame_queue = Arc::new(FrameQueue::new(settings.queue_depth));
        let (packet_tx, packet_rx) = channel::<EncodedUnit>();
        let (error_tx, error_rx) = channel::<String>();
        let (diagnostics_tx, diagnostics_rx) = channel::<String>();
        let (exit_tx, exit_rx) = channel::<()>();
        let times = Arc::new(Mutex::new(VecDeque::<TimedFrame>::new()));
        let stats = Arc::new(Mutex::new(EncoderStats::default()));
        let saw_output = Arc::new(AtomicBool::new(false));

        let stderr_thread = thread::spawn(move || {
            let mut text = String::new();
            let _ = BufReader::new(stderr).read_to_string(&mut text);
            let _ = diagnostics_tx.send(text);
        });

        let writer_times = times.clone();
        let writer_queue = Arc::clone(&frame_queue);
        let writer_thread = thread::spawn(move || {
            let mut stdin = stdin;
            while let Some(job) = writer_queue.pop() {
                // Record the timestamp before the write: FFmpeg can produce a
                // packet as soon as it reads the frame, and the reader must
                // already find this frame's timestamp waiting for it.
                if let Ok(mut pending) = writer_times.lock() {
                    pending.push_back(TimedFrame {
                        timestamp_us: job.timestamp_us,
                        enqueued: job.enqueued,
                    });
                }
                if stdin.write_all(&job.data).is_err() {
                    break;
                }
            }
            // Close the queue so a caller learns the worker is gone instead of
            // offering frames nobody will read. Dropping stdin then closes
            // FFmpeg's input and lets it flush.
            writer_queue.close();
        });

        let reader_times = times.clone();
        let reader_stats = stats.clone();
        let reader_saw = saw_output.clone();
        let waiter_errors = error_tx.clone();
        let reader_thread = thread::spawn(move || {
            match read_ivf(
                &mut BufReader::new(stdout),
                &packet_tx,
                &reader_times,
                &reader_stats,
                &reader_saw,
            ) {
                Ok(()) => {}
                // A missing or partial header is reported by the waiter if
                // FFmpeg exits successfully; a failed exit has its status.
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => {}
                Err(error) => {
                    let _ = error_tx.send(format!("could not read ffmpeg output: {error}"));
                }
            }
        });

        let waiter_child = child.clone();
        let waiter_saw = saw_output.clone();
        let waiter_thread = thread::spawn(move || {
            let exit = loop {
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
                        None => break None,
                    }
                };
                match state {
                    Some(Ok(status)) => break Some(status),
                    Some(Err(error)) => {
                        let _ = waiter_errors.send(format!("could not wait for ffmpeg: {error}"));
                        break None;
                    }
                    None => thread::sleep(Duration::from_millis(25)),
                }
            };
            if let Some(status) = exit {
                if status.success() {
                    if !waiter_saw.load(Ordering::Relaxed) {
                        let _ = waiter_errors
                            .send("ffmpeg exited without producing an IVF stream".to_string());
                    }
                } else {
                    let text = diagnostics_rx
                        .recv_timeout(Duration::from_millis(200))
                        .unwrap_or_default();
                    let _ =
                        waiter_errors.send(format!("ffmpeg exited with {status}: {}", text.trim()));
                }
            }
            let _ = exit_tx.send(());
        });

        Ok(Self {
            frames: Some(frame_queue),
            packets: packet_rx,
            errors: error_rx,
            stats,
            child,
            writer: Some(writer_thread),
            reader: Some(reader_thread),
            stderr: Some(stderr_thread),
            waiter: Some(waiter_thread),
            exit: Some(exit_rx),
            settings,
            gop,
        })
    }

    /// The command that was run, for logging and bug reports.
    pub fn command(&self) -> String {
        format!("{} ({})", self.settings.binary, self.settings.codec)
    }

    /// The GOP the worker runs with, after the one-second clamp.
    pub fn gop(&self) -> u64 {
        self.gop
    }

    fn drain(&self) -> Vec<EncodedUnit> {
        let mut units = Vec::new();
        while let Ok(unit) = self.packets.try_recv() {
            units.push(unit);
        }
        units
    }

    fn check_error(&self) -> Result<()> {
        if let Ok(error) = self.errors.try_recv() {
            return Err(VideoError::Encoder(error));
        }
        Ok(())
    }

    /// Close the input and wait for the worker, killing it if it does not
    /// finish within `grace`. Always joins every helper thread, so a stuck
    /// child or a broken stdout pipe cannot freeze the caller.
    fn finish(&mut self, grace: Duration) {
        if let Some(frames) = self.frames.take() {
            frames.close();
        }
        if let Some(exit) = self.exit.as_ref() {
            let _ = exit.recv_timeout(grace);
        }
        if self
            .waiter
            .as_ref()
            .is_some_and(|waiter| !waiter.is_finished())
        {
            self.kill();
        }
        let mut handles: Vec<JoinHandle<()>> = [
            self.writer.take(),
            self.reader.take(),
            self.stderr.take(),
            self.waiter.take(),
        ]
        .into_iter()
        .flatten()
        .collect();
        let deadline = Instant::now() + Duration::from_millis(500);
        while !handles.iter().all(|handle| handle.is_finished()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        for handle in handles.drain(..) {
            // A wrapper script can leave a grandchild holding the pipes after
            // the direct child is killed. Do not freeze the caller waiting for
            // a helper that can never see EOF; detach it and let it end with
            // the process.
            if handle.is_finished() {
                let _ = handle.join();
            }
        }
    }

    fn kill(&self) {
        let mut guard = match self.child.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(child) = guard.as_mut() {
            let _ = child.kill();
        }
    }
}

impl VideoEncoder for FfmpegEncoder {
    fn codec(&self) -> &'static str {
        if self.settings.codec.contains("vp9") {
            "vp9"
        } else {
            "av1"
        }
    }

    fn backend(&self) -> &'static str {
        "ffmpeg"
    }

    fn stats(&self) -> EncoderStats {
        self.stats.lock().map(|stats| *stats).unwrap_or_default()
    }

    fn encode(&mut self, frame: &VideoFrame, _keyframe: bool) -> Result<Vec<EncodedUnit>> {
        if frame.format != PixelFormat::I420 {
            return Err(VideoError::UnsupportedFormat("ffmpeg needs I420"));
        }
        if let Some(frames) = &self.frames {
            let job = FrameJob {
                data: frame.data.clone(),
                timestamp_us: frame.timestamp_us,
                enqueued: Instant::now(),
            };
            let pushed = frames.push(job);
            match pushed {
                PushResult::Queued | PushResult::DroppedOldest => {
                    if let Ok(mut stats) = self.stats.lock() {
                        stats.submitted = stats.submitted.saturating_add(1);
                        if pushed == PushResult::DroppedOldest {
                            stats.dropped = stats.dropped.saturating_add(1);
                        }
                    }
                }
                PushResult::Closed => {
                    // The writer has given up. FFmpeg's own diagnostic is more
                    // useful than the channel state, so give the reader a
                    // moment to deliver it.
                    if let Ok(error) = self.errors.recv_timeout(Duration::from_millis(100)) {
                        return Err(VideoError::Encoder(error));
                    }
                    return Err(VideoError::Encoder(
                        "the ffmpeg worker is no longer accepting frames".to_string(),
                    ));
                }
            }
        }
        let units = self.drain();
        // Keep the final packets: an exit error often arrives with the last
        // batch, and the caller should still receive what was encoded.
        if units.is_empty() {
            self.check_error()?;
        }
        Ok(units)
    }

    fn flush(&mut self) -> Result<Vec<EncodedUnit>> {
        // Closing the input lets FFmpeg encode what it holds and exit; the
        // grace period stops a hung child from blocking the call teardown.
        self.finish(Duration::from_secs(3));
        let units = self.drain();
        if units.is_empty() {
            self.check_error()?;
        }
        Ok(units)
    }
}

impl Drop for FfmpegEncoder {
    fn drop(&mut self) {
        // Dropping means the call is over, so do not wait: close the input,
        // kill a child that is still running, and reap it.
        self.finish(Duration::ZERO);
    }
}

#[cfg(windows)]
fn hide_console(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    command.creation_flags(CREATE_NO_WINDOW);
}

#[cfg(not(windows))]
fn hide_console(_command: &mut Command) {}

fn kill_and_wait(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

/// Read the IVF stream FFmpeg writes to stdout.
fn read_ivf<R: Read>(
    reader: &mut R,
    packets: &Sender<EncodedUnit>,
    times: &Mutex<VecDeque<TimedFrame>>,
    stats: &Mutex<EncoderStats>,
    saw_output: &AtomicBool,
) -> std::io::Result<()> {
    let mut header = [0u8; 32];
    reader.read_exact(&mut header)?;
    if &header[0..4] != b"DKIF" {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "ffmpeg did not write an IVF stream",
        ));
    }
    saw_output.store(true, Ordering::Relaxed);
    // IVF header: DKIF, version, length, fourcc, width, height, rate, scale,
    // frame count, unused. The rate is the timebase denominator and the scale
    // is its numerator, so a 30 fps stream is rate 30, scale 1.
    let rate = u32::from_le_bytes([header[16], header[17], header[18], header[19]]).max(1);
    let scale = u32::from_le_bytes([header[20], header[21], header[22], header[23]]);
    // The IVF fourcc names the bitstream inside each frame: VP90 or VP80 for
    // VP9/VP8, AV01 for AV1. The keyframe bit lives in a different place.
    let fourcc = [header[8], header[9], header[10], header[11]];
    // The recent enqueue-to-packet latencies. `last_latency_ms` jitters by one
    // frame interval; the median over a short window is the figure a caller can
    // act on, such as a playback delay.
    let mut recent: VecDeque<u64> = VecDeque::with_capacity(LATENCY_WINDOW);
    loop {
        let mut size = [0u8; 4];
        let mut filled = 0;
        while filled < size.len() {
            match reader.read(&mut size[filled..]) {
                Ok(0) if filled == 0 => return Ok(()),
                Ok(0) => {
                    return Err(std::io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "truncated IVF frame size",
                    ));
                }
                Ok(count) => filled += count,
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        let length = u32::from_le_bytes(size) as usize;
        if length > 64 * 1024 * 1024 {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                format!("IVF frame of {length} bytes is too large"),
            ));
        }
        let mut pts = [0u8; 8];
        reader.read_exact(&mut pts)?;
        let mut payload = vec![0u8; length];
        reader.read_exact(&mut payload)?;

        let keyframe = if &fourcc == b"VP90" || &fourcc == b"VP80" {
            vp9_keyframe(&payload)
        } else {
            av1_keyframe(&payload)
        };
        let timed = times.lock().ok().and_then(|mut queue| queue.pop_front());
        let (timestamp_us, enqueued) = match timed {
            Some(frame) => (frame.timestamp_us, frame.enqueued),
            None => {
                let pts = u64::from_le_bytes(pts);
                let timestamp_us = pts
                    .saturating_mul(1_000_000)
                    .saturating_mul(u64::from(scale))
                    / u64::from(rate);
                (timestamp_us, Instant::now())
            }
        };
        let latency_ms = enqueued.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        recent.push_back(latency_ms);
        if recent.len() > LATENCY_WINDOW {
            recent.pop_front();
        }
        if let Ok(mut stats) = stats.lock() {
            stats.encoded = stats.encoded.saturating_add(1);
            stats.last_latency_ms = latency_ms;
            stats.p50_latency_ms = latency_p50(&recent);
            stats.max_latency_ms = stats.max_latency_ms.max(latency_ms);
        }
        let unit = EncodedUnit {
            timestamp_us,
            keyframe,
            payload,
        };
        if packets.send(unit).is_err() {
            return Ok(());
        }
    }
}

/// How many recent encoder latencies the median is taken over.
const LATENCY_WINDOW: usize = 32;

/// The median of a short latency window.
///
/// The upper of the two middle samples is used for an even-length window, so
/// the figure never understates the wait. An empty window is zero.
fn latency_p50(window: &VecDeque<u64>) -> u64 {
    if window.is_empty() {
        return 0;
    }
    let mut values: Vec<u64> = window.iter().copied().collect();
    values.sort_unstable();
    values[values.len() / 2]
}

/// Whether an IVF frame is a VP9 key frame.
///
/// The first byte of the uncompressed header holds, most significant bit
/// first: a two-bit frame marker (`0b10`), the profile bits, `show_existing`,
/// the frame type (0 for a key frame) and `show_frame`. VP8 uses the same
/// leading bit for its key-frame flag, so this covers the VP80 fourcc too.
fn vp9_keyframe(frame: &[u8]) -> bool {
    let Some(first) = frame.first() else {
        return false;
    };
    let marker_ok = first >> 6 == 0b10;
    let show_existing = first & 0x08 != 0;
    let interframe = first & 0x04 != 0;
    marker_ok && !show_existing && !interframe
}

/// Whether an IVF frame starts with an AV1 key frame.
///
/// The frame is a temporal unit of OBUs. Skip the temporal delimiter, sequence
/// header and any metadata until the frame or frame-header OBU, then read the
/// uncompressed frame header's `frame_type`; `KEY_FRAME` is zero. A malformed
/// frame is reported as not a keyframe so a decoder never starts there.
fn av1_keyframe(temporal_unit: &[u8]) -> bool {
    const OBU_FRAME_HEADER: u8 = 3;
    const OBU_FRAME: u8 = 6;
    let mut cursor = 0;
    while cursor < temporal_unit.len() {
        let header = temporal_unit[cursor];
        cursor += 1;
        let obu_type = (header >> 3) & 0x0f;
        let has_extension = header & 0x04 != 0;
        let has_size = header & 0x02 != 0;
        if has_extension {
            if cursor >= temporal_unit.len() {
                return false;
            }
            cursor += 1;
        }
        let size = if has_size {
            match read_leb128(temporal_unit, &mut cursor) {
                Some(size) => size,
                None => return false,
            }
        } else {
            temporal_unit.len() - cursor
        };
        let Some(end) = cursor
            .checked_add(size)
            .filter(|end| *end <= temporal_unit.len())
        else {
            return false;
        };
        if obu_type == OBU_FRAME || obu_type == OBU_FRAME_HEADER {
            if size == 0 {
                return false;
            }
            let first = temporal_unit[cursor];
            let show_existing = first & 0x80 != 0;
            let frame_type = (first >> 5) & 0x03;
            return !show_existing && frame_type == 0;
        }
        cursor = end;
        if !has_size {
            return false;
        }
    }
    false
}

fn read_leb128(data: &[u8], cursor: &mut usize) -> Option<usize> {
    let mut value = 0usize;
    let mut shift = 0;
    loop {
        let byte = *data.get(*cursor)?;
        *cursor += 1;
        value |= usize::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift += 7;
        if shift > 28 {
            return None;
        }
    }
}

/// Whether this FFmpeg can encode with `codec`.
pub fn ffmpeg_supports_encoder(binary: &str, codec: &str) -> bool {
    let mut command = Command::new(binary);
    command
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null());
    hide_console(&mut command);
    let Ok(output) = command.output() else {
        return false;
    };
    output.status.success()
        && String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.split_whitespace().nth(1) == Some(codec))
}

/// FFmpeg when it can encode, otherwise the pure-Rust rav1e encoder.
///
/// The selected encoder records why it fell back, so a probe or a log can say
/// which path a machine took.
pub struct AutoEncoder {
    inner: Box<dyn VideoEncoder>,
    detail: String,
}

/// Whether FFmpeg names this codec as a platform hardware encoder.
fn is_hardware_codec(codec: &str) -> bool {
    ["_vaapi", "_qsv", "_nvenc", "_amf", "_videotoolbox"]
        .iter()
        .any(|suffix| codec.ends_with(suffix))
}

/// Whether this encoder must prove it can encode before it is selected.
///
/// A hardware encoder is the only one that depends on a device node and a
/// driver stack that FFmpeg cannot validate until it runs. The daemon marks
/// its hardware picks with extra arguments, so either signal is enough.
fn needs_a_probe(settings: &FfmpegSettings) -> bool {
    is_hardware_codec(&settings.codec) || !settings.extra_args.is_empty()
}

/// Feed one black frame to a fresh encoder and wait for a unit or an error.
///
/// A render node can exist while the driver behind it cannot initialise. The
/// spawn succeeds and FFmpeg reports the failure only after it has parsed its
/// arguments, so [`AutoEncoder::select`] must see the first access unit before
/// it hands the encoder to a live capture. Without this probe the capture
/// thread sends `Started`, the roster flag turns on, and the first frame kills
/// the encoder, which turns the camera and screen share straight back off.
fn hardware_encoder_works(
    info: &SourceInfo,
    settings: &FfmpegSettings,
) -> std::result::Result<(), String> {
    let mut encoder =
        FfmpegEncoder::new(info, settings.clone()).map_err(|error| error.to_string())?;
    let luma = info.width as usize * info.height as usize;
    let chroma = luma / 4;
    let mut data = vec![16u8; luma + 2 * chroma];
    data[luma..].fill(128);
    let frame = VideoFrame::new(info.width, info.height, PixelFormat::I420, data, 0)
        .map_err(|error| error.to_string())?;
    encoder
        .encode(&frame, true)
        .map_err(|error| error.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if encoder.packets.try_recv().is_ok() {
            return Ok(());
        }
        if let Ok(error) = encoder.errors.try_recv() {
            return Err(error);
        }
        if Instant::now() >= deadline {
            return Err("timed out waiting for the first encoded frame".to_string());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

impl AutoEncoder {
    pub fn select(info: &SourceInfo, settings: &FfmpegSettings) -> Result<Self> {
        let reason = if ffmpeg_supports_encoder(&settings.binary, &settings.codec) {
            let usable = if needs_a_probe(settings) {
                hardware_encoder_works(info, settings)
            } else {
                Ok(())
            };
            match usable {
                Err(error) => format!("ffmpeg {} is not usable: {error}", settings.codec),
                Ok(()) => match FfmpegEncoder::new(info, settings.clone()) {
                    Ok(encoder) => {
                        return Ok(Self {
                            inner: Box::new(encoder),
                            detail: format!("ffmpeg {}", settings.codec),
                        });
                    }
                    Err(error) => format!("ffmpeg could not start: {error}"),
                },
            }
        } else {
            format!("{} has no {} encoder", settings.binary, settings.codec)
        };
        // A hardware encoder that cannot start or cannot produce a frame must
        // not drop the call to a different wire codec. Retry the software VP9
        // encoder that the video transport actually carries before considering
        // the AV1 fallback.
        if settings.codec != "libvpx-vp9" {
            let mut software = settings.clone();
            software.codec = "libvpx-vp9".to_string();
            software.extra_args.clear();
            if ffmpeg_supports_encoder(&software.binary, &software.codec)
                && let Ok(encoder) = FfmpegEncoder::new(info, software)
            {
                return Ok(Self {
                    inner: Box::new(encoder),
                    detail: format!("ffmpeg libvpx-vp9 ({reason})"),
                });
            }
        }
        let (inner, backend) = pure_fallback(info, settings)?;
        Ok(Self {
            inner,
            detail: format!("{backend} ({reason})"),
        })
    }

    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl VideoEncoder for AutoEncoder {
    fn codec(&self) -> &'static str {
        self.inner.codec()
    }

    fn backend(&self) -> &'static str {
        self.inner.backend()
    }

    fn stats(&self) -> EncoderStats {
        self.inner.stats()
    }

    fn encode(&mut self, frame: &VideoFrame, keyframe: bool) -> Result<Vec<EncodedUnit>> {
        self.inner.encode(frame, keyframe)
    }

    fn flush(&mut self) -> Result<Vec<EncodedUnit>> {
        self.inner.flush()
    }
}

fn pure_fallback(
    info: &SourceInfo,
    settings: &FfmpegSettings,
) -> Result<(Box<dyn VideoEncoder>, &'static str)> {
    #[cfg(feature = "av1")]
    {
        let encoder = crate::Rav1eEncoder::new(crate::Rav1eSettings {
            keyframe_interval: settings.keyframe_interval,
            frame_rate_num: info.frame_rate_num,
            frame_rate_den: info.frame_rate_den,
            ..crate::Rav1eSettings::default()
        });
        Ok((Box::new(encoder), "rav1e"))
    }
    #[cfg(not(feature = "av1"))]
    {
        let _ = (info, settings);
        Err(VideoError::Encoder(
            "no AV1 encoder available: install ffmpeg or enable the av1 feature".to_string(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc::channel;
    use std::time::Instant;

    use super::{
        AutoEncoder, FfmpegEncoder, FfmpegSettings, FrameJob, FrameQueue, PushResult, TimedFrame,
        av1_keyframe, ffmpeg_supports_encoder, gop_frames, latency_p50, read_ivf, vp9_keyframe,
    };
    use crate::Result;
    use crate::frame::{PixelFormat, VideoFrame};
    use crate::pipeline::{EncoderStats, VideoEncoder, VideoPipeline};
    use crate::source::{SourceInfo, SyntheticSource, VideoSource};

    fn frame_job(timestamp_us: u64) -> FrameJob {
        FrameJob {
            data: vec![0; 4],
            timestamp_us,
            enqueued: Instant::now(),
        }
    }

    fn info_at_frame_rate(numerator: u32, denominator: u32) -> SourceInfo {
        let mut info = *SyntheticSource::camera(2, 2).info();
        info.frame_rate_num = numerator;
        info.frame_rate_den = denominator;
        info
    }

    fn ivf_bytes_with(fourcc: &[u8; 4], frames: &[(u64, &[u8])]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"DKIF");
        bytes.extend_from_slice(&0u16.to_le_bytes());
        bytes.extend_from_slice(&32u16.to_le_bytes());
        bytes.extend_from_slice(fourcc);
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(&30u32.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes());
        bytes.extend_from_slice(&(frames.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        for (pts, payload) in frames {
            bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            bytes.extend_from_slice(&pts.to_le_bytes());
            bytes.extend_from_slice(payload);
        }
        bytes
    }

    fn ivf_bytes(frames: &[(u64, &[u8])]) -> Vec<u8> {
        ivf_bytes_with(b"AV01", frames)
    }

    #[test]
    fn ivf_frames_take_the_timestamp_of_the_frame_that_produced_them() {
        let key_frame = [0x32u8, 0x02, 0x00, 0x00];
        let inter_frame = [0x32u8, 0x02, 0x20, 0x00];
        let bytes = ivf_bytes(&[(0, &key_frame), (1, &inter_frame)]);
        let times = Mutex::new(VecDeque::from(vec![
            TimedFrame {
                timestamp_us: 10,
                enqueued: Instant::now(),
            },
            TimedFrame {
                timestamp_us: 20,
                enqueued: Instant::now(),
            },
        ]));
        let stats = Mutex::new(EncoderStats::default());
        let saw = AtomicBool::new(false);
        let (tx, rx) = channel();
        read_ivf(&mut &bytes[..], &tx, &times, &stats, &saw).expect("parse");
        drop(tx);
        let units: Vec<_> = rx.iter().collect();
        assert_eq!(units.len(), 2);
        assert!(saw.load(std::sync::atomic::Ordering::Relaxed));
        assert_eq!(units[0].timestamp_us, 10);
        assert!(units[0].keyframe);
        assert_eq!(units[0].payload, key_frame);
        assert_eq!(units[1].timestamp_us, 20);
        assert!(!units[1].keyframe);
        assert_eq!(units[1].payload, inter_frame);
        assert_eq!(stats.lock().expect("stats").encoded, 2);
    }

    #[test]
    fn a_keyframe_obu_is_detected() {
        assert!(av1_keyframe(&[0x32, 0x02, 0x00, 0x00]));
        assert!(!av1_keyframe(&[0x32, 0x02, 0x20, 0x00]));
        assert!(!av1_keyframe(&[0x32, 0x02, 0x80, 0x00]));
        assert!(av1_keyframe(&[0x0A, 0x00, 0x32, 0x02, 0x00, 0x00]));
        assert!(!av1_keyframe(&[0x32, 0x10, 0x00]));
        assert!(!av1_keyframe(&[]));
    }

    #[test]
    fn a_vp9_ivf_frame_is_parsed_as_a_keyframe() {
        let key_frame = [0x82u8, 0x00, 0x00, 0x00];
        let inter_frame = [0x86u8, 0x00, 0x00, 0x00];
        let bytes = ivf_bytes_with(b"VP90", &[(0, &key_frame), (1, &inter_frame)]);
        let times = Mutex::new(VecDeque::from(vec![
            TimedFrame {
                timestamp_us: 10,
                enqueued: Instant::now(),
            },
            TimedFrame {
                timestamp_us: 20,
                enqueued: Instant::now(),
            },
        ]));
        let stats = Mutex::new(EncoderStats::default());
        let saw = AtomicBool::new(false);
        let (tx, rx) = channel();
        read_ivf(&mut &bytes[..], &tx, &times, &stats, &saw).expect("parse");
        drop(tx);
        let units: Vec<_> = rx.iter().collect();
        assert_eq!(units.len(), 2);
        assert!(units[0].keyframe);
        assert!(!units[1].keyframe);
    }

    #[test]
    fn vp9_keyframe_bits_are_read_from_the_uncompressed_header() {
        // 0x82: marker 0b10, profile 0, not show_existing, key frame, show.
        assert!(vp9_keyframe(&[0x82]));
        // 0x86 sets the inter-frame bit.
        assert!(!vp9_keyframe(&[0x86]));
        // 0x8A sets show_existing.
        assert!(!vp9_keyframe(&[0x8A]));
        // A wrong frame marker is not a VP9 header at all.
        assert!(!vp9_keyframe(&[0x46]));
        assert!(!vp9_keyframe(&[]));
    }

    #[test]
    fn ivf_without_a_header_is_rejected() {
        let stats = Mutex::new(EncoderStats::default());
        let times = Mutex::new(VecDeque::new());
        let saw = AtomicBool::new(false);
        let (tx, _rx) = channel();
        let error = read_ivf(
            &mut &b"not an ivf stream at all........"[..],
            &tx,
            &times,
            &stats,
            &saw,
        )
        .expect_err("header check");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(!saw.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn an_empty_ivf_stream_is_fine() {
        let stats = Mutex::new(EncoderStats::default());
        let times = Mutex::new(VecDeque::new());
        let saw = AtomicBool::new(false);
        let (tx, rx) = channel();
        read_ivf(&mut &ivf_bytes(&[])[..], &tx, &times, &stats, &saw).expect("header");
        assert!(rx.try_recv().is_err());
        assert!(saw.load(std::sync::atomic::Ordering::Relaxed));
    }

    #[test]
    fn a_truncated_frame_size_is_an_error() {
        let mut bytes = ivf_bytes(&[]);
        bytes.extend_from_slice(&[1, 0]);
        let stats = Mutex::new(EncoderStats::default());
        let times = Mutex::new(VecDeque::new());
        let saw = AtomicBool::new(false);
        let (tx, _rx) = channel();
        let error = read_ivf(&mut &bytes[..], &tx, &times, &stats, &saw).expect_err("truncated");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn the_ivf_pts_is_used_when_the_timestamp_queue_is_empty() {
        let bytes = ivf_bytes(&[(2, &[1])]);
        let stats = Mutex::new(EncoderStats::default());
        let times = Mutex::new(VecDeque::new());
        let saw = AtomicBool::new(false);
        let (tx, rx) = channel();
        read_ivf(&mut &bytes[..], &tx, &times, &stats, &saw).expect("parse");
        drop(tx);
        let unit = rx.iter().next().expect("unit");
        // Two frames at 30 fps is 66,666 microseconds.
        assert_eq!(unit.timestamp_us, 66_666);
    }

    #[test]
    fn ffmpeg_encodes_a_synthetic_sequence_when_available() {
        let settings = FfmpegSettings::default();
        if !ffmpeg_supports_encoder(&settings.binary, &settings.codec) {
            eprintln!("skipping: ffmpeg does not provide {}", settings.codec);
            return;
        }
        let source = SyntheticSource::camera(160, 120).with_frames(12);
        let info = *source.info();
        let encoder = FfmpegEncoder::new(&info, settings).expect("start the ffmpeg worker");
        let mut pipeline = VideoPipeline::new(source, encoder);
        let mut packets = 0;
        let mut bytes = 0;
        while let Some(packet) = pipeline.next_packet().expect("encode") {
            assert_eq!(packet.codec, "vp9");
            assert!(!packet.payload.is_empty());
            packets += 1;
            bytes += packet.payload.len();
        }
        assert!(packets > 0, "ffmpeg produced no packets");
        assert!(bytes > 16, "ffmpeg produced only {bytes} bytes");
        let stats = pipeline.encoder().stats();
        assert!(stats.encoded >= packets as u64);
    }

    #[test]
    fn an_unusable_hardware_encoder_falls_back_to_software_vp9() {
        // A render node can exist while the VAAPI stack behind it cannot open.
        // The hardware selection must prove the encoder actually produces a
        // frame, or a camera and a screen share both start and then die on
        // their first encode.
        let settings = FfmpegSettings {
            codec: "vp9_vaapi".to_string(),
            extra_args: vec![
                "-vaapi_device".to_string(),
                "/nonexistent/ovvc-renderD999".to_string(),
                "-vf".to_string(),
                "format=nv12,hwupload".to_string(),
            ],
            ..FfmpegSettings::default()
        };
        if !ffmpeg_supports_encoder(&settings.binary, &settings.codec) {
            eprintln!("skipping: ffmpeg does not provide {}", settings.codec);
            return;
        }
        let source = SyntheticSource::camera(64, 64).with_frames(8);
        let info = *source.info();
        let encoder = AutoEncoder::select(&info, &settings).expect("select an encoder");
        assert!(
            encoder.detail().contains("libvpx-vp9"),
            "an unusable hardware encoder was selected: {}",
            encoder.detail()
        );
        let mut pipeline = VideoPipeline::new(source, encoder);
        let mut packets = 0;
        while let Some(packet) = pipeline.next_packet().expect("encode") {
            assert_eq!(packet.codec, "vp9");
            packets += 1;
        }
        assert!(packets > 0, "the software encoder produced no packet");
    }

    #[test]
    fn a_zero_sized_frame_is_rejected_before_spawning() {
        let mut info = *SyntheticSource::camera(2, 2).info();
        info.width = 0;
        info.height = 0;
        let error = FfmpegEncoder::new(&info, FfmpegSettings::default())
            .err()
            .expect("dimensions");
        assert!(matches!(error, crate::VideoError::InvalidDimensions { .. }));
    }

    #[test]
    fn the_default_codec_is_realtime_vp9() {
        let settings = FfmpegSettings::default();
        assert_eq!(settings.codec, "libvpx-vp9");
        assert_eq!(settings.preset, "8");
        assert_eq!(settings.queue_depth, 1);
        assert_eq!(settings.crf, 35);
    }

    #[test]
    fn the_gop_is_clamped_to_one_second_of_frames() {
        let default = FfmpegSettings::default();
        // A one-second GOP caps recovery after a lost frame at about a second.
        assert_eq!(gop_frames(&info_at_frame_rate(15, 1), &default), 15);
        assert_eq!(gop_frames(&info_at_frame_rate(30, 1), &default), 30);
        // 29.97 rounds up, so the GOP is never longer than a second.
        assert_eq!(gop_frames(&info_at_frame_rate(30_000, 1_001), &default), 30);
        assert_eq!(gop_frames(&info_at_frame_rate(60, 1), &default), 60);
        // The caller's interval stays a ceiling: a shorter request is kept.
        let short = FfmpegSettings {
            keyframe_interval: 5,
            ..FfmpegSettings::default()
        };
        assert_eq!(gop_frames(&info_at_frame_rate(30, 1), &short), 5);
        let one = FfmpegSettings {
            keyframe_interval: 1,
            ..FfmpegSettings::default()
        };
        assert_eq!(gop_frames(&info_at_frame_rate(30, 1), &one), 1);
        // Zero is not a schedule; it must not become `-g 0`.
        let zero = FfmpegSettings {
            keyframe_interval: 0,
            ..FfmpegSettings::default()
        };
        assert_eq!(gop_frames(&info_at_frame_rate(30, 1), &zero), 1);
        // A rate with a zero denominator must not divide by zero.
        assert_eq!(gop_frames(&info_at_frame_rate(30, 0), &default), 30);
    }

    #[test]
    fn a_spawned_encoder_uses_a_one_second_gop() {
        let settings = FfmpegSettings {
            keyframe_interval: 60,
            // The loop below feeds frames as fast as it can; a deep queue keeps
            // the drop policy out of a test about GOP placement.
            queue_depth: 30,
            ..FfmpegSettings::default()
        };
        if !ffmpeg_supports_encoder(&settings.binary, &settings.codec) {
            eprintln!("skipping: ffmpeg does not provide {}", settings.codec);
            return;
        }
        let mut source = SyntheticSource::camera(320, 240)
            .with_frames(30)
            .with_frame_rate(15, 1);
        let info = *source.info();
        let mut encoder = FfmpegEncoder::new(&info, settings).expect("start the ffmpeg worker");
        // The daemon asks for 60 at 15 fps; the worker must run a 15 frame GOP.
        assert_eq!(encoder.gop(), 15);
        // And the bitstream must agree: two seconds of frames key twice.
        let mut keyframes = Vec::new();
        let mut packets = 0u64;
        for index in 0..30 {
            let frame = source
                .next_frame()
                .expect("a frame")
                .expect("a frame")
                .to_i420()
                .expect("i420");
            for unit in encoder.encode(&frame, index == 0).expect("encode") {
                if unit.keyframe {
                    keyframes.push(packets);
                }
                packets += 1;
            }
        }
        for unit in encoder.flush().expect("flush") {
            if unit.keyframe {
                keyframes.push(packets);
            }
            packets += 1;
        }
        assert_eq!(packets, 30, "one packet per frame");
        assert_eq!(keyframes, vec![0, 15], "the GOP must be one second");
    }

    #[test]
    fn the_input_queue_keeps_the_newest_frames_and_drops_the_oldest() {
        let queue = FrameQueue::new(2);
        assert_eq!(queue.push(frame_job(1)), PushResult::Queued);
        assert_eq!(queue.push(frame_job(2)), PushResult::Queued);
        // A third frame must not sit behind two stale ones.
        assert_eq!(queue.push(frame_job(3)), PushResult::DroppedOldest);
        queue.close();
        assert_eq!(queue.pop().map(|job| job.timestamp_us), Some(2));
        assert_eq!(queue.pop().map(|job| job.timestamp_us), Some(3));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_depth_one_queue_holds_only_the_latest_frame() {
        let queue = FrameQueue::new(1);
        assert_eq!(queue.push(frame_job(1)), PushResult::Queued);
        assert_eq!(queue.push(frame_job(2)), PushResult::DroppedOldest);
        queue.close();
        assert_eq!(queue.pop().map(|job| job.timestamp_us), Some(2));
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_closed_queue_refuses_frames() {
        let queue = FrameQueue::new(1);
        queue.close();
        assert_eq!(queue.push(frame_job(1)), PushResult::Closed);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_zero_depth_queue_still_holds_one_frame() {
        let queue = FrameQueue::new(0);
        assert_eq!(queue.push(frame_job(7)), PushResult::Queued);
        queue.close();
        assert_eq!(queue.pop().map(|job| job.timestamp_us), Some(7));
    }

    #[test]
    fn the_latency_median_is_the_middle_sample() {
        assert_eq!(latency_p50(&VecDeque::new()), 0);
        assert_eq!(latency_p50(&VecDeque::from(vec![7])), 7);
        assert_eq!(latency_p50(&VecDeque::from(vec![9, 1, 5])), 5);
        // An even window takes the upper middle, so it never understates.
        assert_eq!(latency_p50(&VecDeque::from(vec![1, 2, 3, 4])), 3);
    }

    #[test]
    fn the_reader_reports_a_latency_median_and_maximum() {
        let bytes = ivf_bytes_with(b"VP90", &[(0, &[0x82]), (1, &[0x86])]);
        let long_ago = Instant::now()
            .checked_sub(std::time::Duration::from_millis(40))
            .expect("clock");
        let times = Mutex::new(VecDeque::from(vec![
            TimedFrame {
                timestamp_us: 10,
                enqueued: long_ago,
            },
            TimedFrame {
                timestamp_us: 20,
                enqueued: Instant::now(),
            },
        ]));
        let stats = Mutex::new(EncoderStats::default());
        let saw = AtomicBool::new(false);
        let (tx, rx) = channel();
        read_ivf(&mut &bytes[..], &tx, &times, &stats, &saw).expect("parse");
        drop(tx);
        assert_eq!(rx.iter().count(), 2);
        let stats = stats.lock().expect("stats");
        assert!(stats.p50_latency_ms >= 40, "{stats:?}");
        assert!(stats.max_latency_ms >= 40, "{stats:?}");
        assert_eq!(stats.encoded, 2);
    }

    /// A high-entropy source: every frame is fresh noise, so VP9 cannot skip or
    /// predict it and the worker falls behind at a realistic rate. The plane is
    /// built once and rolled, which keeps the source itself cheap.
    struct NoiseSource {
        info: SourceInfo,
        plane: Vec<u8>,
        frame: u64,
        max_frames: u64,
    }

    impl NoiseSource {
        fn new(width: u32, height: u32, fps: u32, frames: u64) -> Self {
            let mut info = *SyntheticSource::camera(width, height).info();
            info.frame_rate_num = fps;
            info.frame_rate_den = 1;
            let luma = width as usize * height as usize;
            let chroma = luma / 4;
            let mut plane = vec![0u8; luma + 2 * chroma];
            // xorshift64*: deterministic and cheap.
            let mut state = 0x9E37_79B9_7F4A_7C15u64;
            for value in plane[..luma].iter_mut() {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                *value = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 56) as u8;
            }
            plane[luma..].fill(128);
            Self {
                info,
                plane,
                frame: 0,
                max_frames: frames,
            }
        }
    }

    impl VideoSource for NoiseSource {
        fn info(&self) -> &SourceInfo {
            &self.info
        }

        fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
            if self.frame >= self.max_frames {
                return Ok(None);
            }
            let luma = self.info.width as usize * self.info.height as usize;
            let mut data = self.plane.clone();
            // Roll the noise so consecutive frames share nothing.
            data[..luma].rotate_left((self.frame as usize * 4093) % luma.max(1));
            let timestamp_us =
                self.frame.saturating_mul(1_000_000) / u64::from(self.info.frame_rate_num.max(1));
            self.frame = self.frame.saturating_add(1);
            Ok(Some(VideoFrame::new(
                self.info.width,
                self.info.height,
                PixelFormat::I420,
                data,
                timestamp_us,
            )?))
        }
    }

    /// One latency-harness run: a rate and the kind of content to encode.
    struct Scenario {
        label: &'static str,
        width: u32,
        height: u32,
        fps: u32,
        frames: u64,
        noise: bool,
    }

    /// Measure enqueue-to-packet latency of the real FFmpeg worker.
    ///
    /// Ignored because it runs in real time and needs a real libvpx-vp9. It
    /// pushes the same content through queue depths 1 and 2 at rates where the
    /// worker keeps up and where it falls behind, so the smaller queue is a
    /// measurement rather than a guess:
    ///
    /// ```text
    /// cargo test -p ovvc-video --lib encoder_latency -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "measurement harness; runs in real time and needs ffmpeg with libvpx-vp9"]
    fn encoder_latency_across_queue_depths() {
        let base = FfmpegSettings::default();
        if !ffmpeg_supports_encoder(&base.binary, &base.codec) {
            eprintln!("skipping: ffmpeg does not provide {}", base.codec);
            return;
        }
        let scenarios = [
            Scenario {
                label: "screen",
                width: 1280,
                height: 720,
                fps: 15,
                frames: 90,
                noise: false,
            },
            Scenario {
                label: "screen",
                width: 1920,
                height: 1080,
                fps: 15,
                frames: 45,
                noise: false,
            },
            Scenario {
                label: "screen",
                width: 1920,
                height: 1080,
                fps: 60,
                frames: 120,
                noise: false,
            },
            Scenario {
                label: "noise",
                width: 1920,
                height: 1080,
                fps: 30,
                frames: 120,
                noise: true,
            },
        ];
        for scenario in &scenarios {
            for depth in [1usize, 2] {
                let settings = FfmpegSettings {
                    queue_depth: depth,
                    ..base.clone()
                };
                let (p50, p95, max, stats) = measure_encoder_latency(settings, scenario);
                println!(
                    "{} {}x{} {}fps queue_depth={depth}: n={} dropped={} \
                     p50={p50:.1}ms p95={p95:.1}ms max={max:.1}ms",
                    scenario.label,
                    scenario.width,
                    scenario.height,
                    scenario.fps,
                    stats.encoded,
                    stats.dropped
                );
            }
        }
    }

    /// Feed a paced source to a real worker and collect the enqueue-to-packet
    /// time of every unit that comes back.
    ///
    /// The sample is the worker's own figure: `EncoderStats::last_latency_ms`
    /// is taken by the reader thread the moment a packet leaves FFmpeg, so it
    /// excludes the caller's drain interval and measures the encoder alone.
    fn measure_encoder_latency(
        settings: FfmpegSettings,
        scenario: &Scenario,
    ) -> (f64, f64, f64, EncoderStats) {
        use std::time::Duration;

        let mut source: Box<dyn VideoSource> = if scenario.noise {
            Box::new(NoiseSource::new(
                scenario.width,
                scenario.height,
                scenario.fps,
                scenario.frames,
            ))
        } else {
            Box::new(
                SyntheticSource::screen(scenario.width, scenario.height)
                    .with_frames(scenario.frames)
                    .with_frame_rate(scenario.fps, 1),
            )
        };
        let info = *source.info();
        let mut encoder = FfmpegEncoder::new(&info, settings).expect("start the ffmpeg worker");
        let pace = Duration::from_secs_f64(1.0 / f64::from(scenario.fps));
        let started = Instant::now();
        let mut latencies: Vec<f64> = Vec::new();
        let mut index = 0u64;
        let keyframe_every = u64::from(scenario.fps);
        while let Some(frame) = source.next_frame().expect("a frame") {
            let i420 = frame.to_i420().expect("i420");
            let units = encoder
                .encode(&i420, index.is_multiple_of(keyframe_every))
                .expect("encode");
            // `read_ivf` sets `last_latency_ms` before it hands a unit over,
            // so each unit drained here is paired with its own figure.
            let last = encoder.stats().last_latency_ms;
            for _ in 0..units.len() {
                latencies.push(last as f64);
            }
            index += 1;
            // Pace the source in real time, like a capture device would.
            let due = started + pace.mul_f64(index as f64);
            if let Some(rest) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(rest);
            }
        }
        // The worker may still hold the last frame; flush it so the tail is
        // included rather than lost.
        let flushed = encoder.flush().expect("flush");
        let last = encoder.stats().last_latency_ms;
        for _ in 0..flushed.len() {
            latencies.push(last as f64);
        }
        latencies.sort_by(|a, b| a.partial_cmp(b).expect("finite"));
        let at = |q: f64| {
            if latencies.is_empty() {
                return 0.0;
            }
            latencies[((latencies.len() - 1) as f64 * q).round() as usize]
        };
        let stats = encoder.stats();
        let max = latencies.last().copied().unwrap_or(0.0);
        (at(0.5), at(0.95), max, stats)
    }
}
