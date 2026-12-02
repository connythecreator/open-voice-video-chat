//! The primary encoder: FFmpeg, run as an out-of-line subprocess.
//!
//! Encoding can take longer than a frame interval, so nothing here runs on the
//! capture thread. [`FfmpegEncoder::encode`] only pushes a frame onto a small
//! bounded queue and drains whatever access units are already finished; a
//! writer thread feeds FFmpeg's stdin, a reader thread parses IVF frames from
//! its stdout, and a stderr thread keeps diagnostics off the pipe. When the
//! queue is full the newest frame is dropped, which bounds the latency added to
//! the call instead of letting it grow without limit.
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
//! no per-frame keyframe signal, so FFmpeg keys on its own `-g` schedule. The
//! reader parses each AV1 frame's OBU header, so the flag on the returned unit
//! is the encoder's actual frame type. Honouring a keyframe request still needs
//! a worker restart or a control channel, which belongs with the RTC path.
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
use std::sync::mpsc::{Receiver, Sender, SyncSender, TrySendError, channel, sync_channel};
use std::sync::{Arc, Mutex};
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
    /// Maximum frames between keyframes.
    pub keyframe_interval: u64,
    /// How many frames may wait for the worker before new frames are dropped.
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
            keyframe_interval: 60,
            queue_depth: 2,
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

/// The out-of-line FFmpeg encoder.
pub struct FfmpegEncoder {
    frames: Option<SyncSender<FrameJob>>,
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
}

impl FfmpegEncoder {
    pub fn new(info: &SourceInfo, settings: FfmpegSettings) -> Result<Self> {
        if info.width == 0 || info.height == 0 {
            return Err(VideoError::InvalidDimensions {
                width: info.width,
                height: info.height,
            });
        }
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
            args.push("0".to_string());
            args.push("-crf".to_string());
            args.push(settings.crf.to_string());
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
        args.push("-g".to_string());
        args.push(settings.keyframe_interval.max(1).to_string());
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

        let (frame_tx, frame_rx) = sync_channel::<FrameJob>(settings.queue_depth.max(1));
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
        let writer_thread = thread::spawn(move || {
            let mut stdin = stdin;
            for job in frame_rx {
                // Record the timestamp before the write: FFmpeg can produce a
                // packet as soon as it reads the frame, and the reader must
                // already find this frame's timestamp waiting for it.
                if let Ok(mut queue) = writer_times.lock() {
                    queue.push_back(TimedFrame {
                        timestamp_us: job.timestamp_us,
                        enqueued: job.enqueued,
                    });
                }
                if stdin.write_all(&job.data).is_err() {
                    break;
                }
            }
            // Dropping stdin closes FFmpeg's input and lets it flush.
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
            frames: Some(frame_tx),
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
        })
    }

    /// The command that was run, for logging and bug reports.
    pub fn command(&self) -> String {
        format!("{} ({})", self.settings.binary, self.settings.codec)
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
        self.frames.take();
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
            match frames.try_send(job) {
                Ok(()) => {
                    if let Ok(mut stats) = self.stats.lock() {
                        stats.submitted = stats.submitted.saturating_add(1);
                    }
                }
                Err(TrySendError::Full(_)) => {
                    if let Ok(mut stats) = self.stats.lock() {
                        stats.dropped = stats.dropped.saturating_add(1);
                    }
                }
                Err(TrySendError::Disconnected(_)) => {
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
        if let Ok(mut stats) = stats.lock() {
            stats.encoded = stats.encoded.saturating_add(1);
            stats.last_latency_ms = latency_ms;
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

impl AutoEncoder {
    pub fn select(info: &SourceInfo, settings: &FfmpegSettings) -> Result<Self> {
        let reason = if ffmpeg_supports_encoder(&settings.binary, &settings.codec) {
            match FfmpegEncoder::new(info, settings.clone()) {
                Ok(encoder) => {
                    return Ok(Self {
                        inner: Box::new(encoder),
                        detail: format!("ffmpeg {}", settings.codec),
                    });
                }
                Err(error) => format!("ffmpeg could not start: {error}"),
            }
        } else {
            format!("{} has no {} encoder", settings.binary, settings.codec)
        };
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
        FfmpegEncoder, FfmpegSettings, TimedFrame, av1_keyframe, ffmpeg_supports_encoder, read_ivf,
        vp9_keyframe,
    };
    use crate::pipeline::{EncoderStats, VideoEncoder, VideoPipeline};
    use crate::source::{SyntheticSource, VideoSource};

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
        assert_eq!(settings.queue_depth, 2);
        assert_eq!(settings.crf, 35);
    }
}
