//! Desktop audio for a screen share.
//!
//! Linux exposes the default sink's monitor as a PulseAudio/PipeWire source.
//! An FFmpeg worker decodes that source to 48 kHz mono `s16le`, and a reader
//! thread keeps a small bounded queue so a stalled desktop cannot grow memory
//! or add seconds of lag. The mixer sums a frame into the microphone before
//! Opus, so the far end hears the shared audio on the same stream as the voice.
//!
//! This is deliberately a capture path, not a virtual device: the daemon never
//! asks the user to install a loopback module. A platform without a monitor
//! source returns a clear error, and the caller keeps the call running.

use std::collections::VecDeque;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::error::{AudioError, Result};

/// How many decoded frames may wait before the oldest is dropped.
const QUEUE_FRAMES: usize = 4;
/// The frame size the engine asks for at 48 kHz and 20 ms.
const NOMINAL_FRAME: usize = 960;

/// A running desktop-audio capture.
pub struct ScreenAudio {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    child: Arc<Mutex<Option<Child>>>,
    samples: Arc<Mutex<VecDeque<i16>>>,
    error: Arc<Mutex<Option<String>>>,
}

impl std::fmt::Debug for ScreenAudio {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenAudio")
            .field("running", &self.thread.is_some())
            .field(
                "queued",
                &self.samples.lock().map(|queue| queue.len()).unwrap_or(0),
            )
            .finish()
    }
}

impl ScreenAudio {
    /// Start capturing the default sink's monitor.
    ///
    /// The FFmpeg worker is started here so a missing encoder or monitor fails
    /// before the setting is reported as on.
    pub fn open() -> Result<Self> {
        let monitor = default_monitor()?;
        let mut child = spawn_live_worker(&monitor).map_err(|error| {
            AudioError::Backend(format!(
                "screen audio could not open the monitor {monitor:?}: {error}"
            ))
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            AudioError::Backend("screen audio worker has no stdout pipe".to_string())
        })?;

        let stop = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(Mutex::new(VecDeque::with_capacity(
            NOMINAL_FRAME * QUEUE_FRAMES,
        )));
        let error = Arc::new(Mutex::new(None));
        let thread_stop = Arc::clone(&stop);
        let thread_samples = Arc::clone(&samples);
        let thread_error = Arc::clone(&error);
        let thread = thread::Builder::new()
            .name("ovvc-screen-audio".to_string())
            .spawn(move || {
                read_worker(stdout, thread_stop, thread_samples, thread_error);
            })
            .map_err(|error| {
                let _ = child.kill();
                AudioError::Backend(format!("screen audio reader thread: {error}"))
            })?;

        Ok(Self {
            stop,
            thread: Some(thread),
            child: Arc::new(Mutex::new(Some(child))),
            samples,
            error,
        })
    }

    /// Pop one frame of exactly `len` samples.
    ///
    /// `None` means the queue has not buffered a whole frame yet (an underrun
    /// or the first moments after opening); the caller then sends the
    /// microphone alone for that tick.
    pub fn next_frame(&mut self, len: usize) -> Option<Vec<i16>> {
        let mut queue = self.samples.lock().ok()?;
        if queue.len() < len {
            return None;
        }
        // Never hand back a frame older than the queue bound. A slow consumer
        // must hear the current desktop, not a stale one.
        while queue.len() > len * QUEUE_FRAMES {
            queue.pop_front();
        }
        Some(queue.drain(..len).collect())
    }

    /// The worker's last error, if it exited badly.
    pub fn error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|error| error.clone())
    }

    /// A pre-filled capture for a unit test that never starts a process.
    #[cfg(test)]
    pub(crate) fn test_with_samples(samples: Vec<i16>) -> Self {
        Self {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            child: Arc::new(Mutex::new(None)),
            samples: Arc::new(Mutex::new(samples.into())),
            error: Arc::new(Mutex::new(None)),
        }
    }
}

impl Drop for ScreenAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Ok(mut slot) = self.child.lock()
            && let Some(mut child) = slot.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn read_worker(
    mut stdout: impl Read,
    stop: Arc<AtomicBool>,
    samples: Arc<Mutex<VecDeque<i16>>>,
    error: Arc<Mutex<Option<String>>>,
) {
    let mut buffer = vec![0u8; NOMINAL_FRAME * 2];
    // A pipe read can end between the two bytes of one `i16`. Keep the high
    // byte for the next read; dropping it swaps every following sample pair.
    let mut pending: Option<u8> = None;
    while !stop.load(Ordering::Relaxed) {
        match stdout.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if let Ok(mut queue) = samples.lock() {
                    let chunk = &buffer[..read];
                    let mut start = 0;
                    if let Some(high) = pending.take()
                        && let Some(&low) = chunk.first()
                    {
                        queue.push_back(i16::from_le_bytes([high, low]));
                        start = 1;
                    }
                    let (pairs, remainder) = chunk[start..].as_chunks::<2>();
                    for pair in pairs {
                        queue.push_back(i16::from_le_bytes(*pair));
                    }
                    pending = remainder.first().copied();
                    // Keep the consumer near the live edge.
                    let cap = NOMINAL_FRAME * QUEUE_FRAMES;
                    while queue.len() > cap {
                        queue.pop_front();
                    }
                }
            }
            Err(read_error) if read_error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(read_error) => {
                if let Ok(mut slot) = error.lock() {
                    *slot = Some(format!("screen audio read: {read_error}"));
                }
                break;
            }
        }
    }
}

/// Start the worker, trying the PulseAudio and then the PipeWire input.
///
/// A build without the first input exits almost immediately. The short pause
/// turns that into a clear error before the caller reports screen audio as on.
fn spawn_live_worker(monitor: &str) -> std::result::Result<Child, String> {
    let mut last = String::new();
    for input in ["pulse", "pipewire"] {
        match spawn_ffmpeg(monitor, input) {
            Ok(mut child) => {
                thread::sleep(std::time::Duration::from_millis(120));
                match child.try_wait() {
                    Ok(Some(status)) => {
                        last = format!("ffmpeg {input} input exited with {status}");
                    }
                    Ok(None) => return Ok(child),
                    Err(error) => {
                        let _ = child.kill();
                        last = format!("ffmpeg {input} input: {error}");
                    }
                }
            }
            Err(error) => last = error,
        }
    }
    Err(last)
}

fn spawn_ffmpeg(monitor: &str, input: &str) -> std::result::Result<Child, String> {
    Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-f",
            input,
            "-i",
            monitor,
            "-ac",
            "1",
            "-ar",
            "48000",
            "-f",
            "s16le",
            "-",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("could not start ffmpeg: {error}"))
}

/// The default sink's monitor source name.
#[cfg(target_os = "linux")]
fn default_monitor() -> Result<String> {
    if let Ok(output) = Command::new("pactl").args(["get-default-sink"]).output()
        && output.status.success()
    {
        let sink = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !sink.is_empty() {
            return Ok(format!("{sink}.monitor"));
        }
    }
    if let Ok(output) = Command::new("wpctl")
        .args(["inspect", "@DEFAULT_AUDIO_SINK@"])
        .output()
        && output.status.success()
    {
        let text = String::from_utf8_lossy(&output.stdout);
        if let Some(name) = text
            .lines()
            .find_map(|line| {
                let line = line.trim();
                line.strip_prefix("node.name")
                    .or_else(|| line.strip_prefix("* node.name"))
            })
            .and_then(|rest| rest.split_once('=').or_else(|| rest.split_once(':')))
            .map(|(_, value)| value.trim().trim_matches('"').to_string())
            && !name.is_empty()
        {
            return Ok(format!("{name}.monitor"));
        }
    }
    Err(AudioError::Backend(
        "no default audio monitor found; install pactl or wpctl, or share the screen without audio"
            .to_string(),
    ))
}

#[cfg(not(target_os = "linux"))]
fn default_monitor() -> Result<String> {
    Err(AudioError::Backend(
        "screen audio capture is implemented on Linux only in this build".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_is_popped_in_order_and_underruns_are_none() {
        let mut audio = ScreenAudio {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            child: Arc::new(Mutex::new(None)),
            samples: Arc::new(Mutex::new(VecDeque::new())),
            error: Arc::new(Mutex::new(None)),
        };
        assert!(audio.next_frame(4).is_none());
        {
            let mut queue = audio.samples.lock().unwrap();
            queue.extend([1i16, 2, 3, 4, 5]);
        }
        assert_eq!(audio.next_frame(4), Some(vec![1, 2, 3, 4]));
        assert!(audio.next_frame(4).is_none());
    }

    #[test]
    fn an_oversized_queue_drops_the_oldest_frames() {
        let mut audio = ScreenAudio {
            stop: Arc::new(AtomicBool::new(false)),
            thread: None,
            child: Arc::new(Mutex::new(None)),
            samples: Arc::new(Mutex::new((0..100i16).collect())),
            error: Arc::new(Mutex::new(None)),
        };
        // 4-sample frames, 4-frame cap: the queue trims to 16 samples first.
        let frame = audio.next_frame(4).expect("a frame");
        assert_eq!(frame, vec![84, 85, 86, 87]);
    }

    struct Chunks {
        chunks: Vec<Vec<u8>>,
        next: usize,
        offset: usize,
    }

    impl Read for Chunks {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            loop {
                let Some(chunk) = self.chunks.get(self.next) else {
                    return Ok(0);
                };
                if self.offset >= chunk.len() {
                    self.next += 1;
                    self.offset = 0;
                    continue;
                }
                let remaining = &chunk[self.offset..];
                let take = remaining.len().min(buffer.len());
                buffer[..take].copy_from_slice(&remaining[..take]);
                self.offset += take;
                return Ok(take);
            }
        }
    }

    fn drain(chunks: Vec<Vec<u8>>) -> Vec<i16> {
        let samples = Arc::new(Mutex::new(VecDeque::new()));
        read_worker(
            Chunks {
                chunks,
                next: 0,
                offset: 0,
            },
            Arc::new(AtomicBool::new(false)),
            Arc::clone(&samples),
            Arc::new(Mutex::new(None)),
        );
        samples.lock().unwrap().iter().copied().collect()
    }

    #[test]
    fn an_odd_pipe_read_keeps_the_sample_alignment() {
        // One complete sample and the first byte of the next, then the rest.
        let samples = drain(vec![vec![0x01, 0x00, 0x02], vec![0x00, 0x03, 0x00]]);
        assert_eq!(samples, vec![1, 2, 3]);
    }

    #[test]
    fn the_reader_keeps_at_most_the_documented_frames() {
        let samples = drain(vec![vec![0u8; NOMINAL_FRAME * 2 * 8]]);
        assert_eq!(samples.len(), NOMINAL_FRAME * QUEUE_FRAMES);
    }
}
