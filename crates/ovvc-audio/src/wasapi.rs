//! The Windows WASAPI capture and playback backend.
//!
//! WASAPI is driven through `cpal`, whose Windows backend binds the Windows
//! audio COM APIs directly. The engine's [`AudioBackend`] contract is a
//! polling one, so the stream callbacks feed two small sample queues:
//!
//! * capture: the device callback downmixes to mono, converts to 16-bit and
//!   appends to a queue; [`WasapiBackend::read_capture`] drains one engine
//!   frame at a time and waits up to [`CAPTURE_WAIT`] for enough samples.
//! * playback: [`WasapiBackend::write_playback`] appends one frame to a bounded
//!   queue; the render callback drains it, repeating silence when the queue
//!   runs dry and counting that as an underrun.
//!
//! Both streams request 48 kHz. A Windows endpoint that does not offer 48 kHz
//! in a format the engine understands is refused with a clear error, so the
//! service can fall back to the null backend instead of resampling silently.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    Device, FromSample, Sample, SampleFormat, SizedSample, Stream, StreamConfig,
    SupportedStreamConfig,
};

use crate::backend::{AudioBackend, AudioDevice, BackendStats, DeviceDirection, EngineConfig};
use crate::{AudioError, Result};

/// The engine and the device must agree on 48 kHz mono.
const TARGET_RATE: u32 = 48_000;
/// How long a capture read waits for one engine frame before returning `None`.
const CAPTURE_WAIT: Duration = Duration::from_millis(200);
/// One second of mono samples: the capture queue drops the oldest audio beyond
/// this rather than growing without bound.
const MAX_CAPTURE_SAMPLES: usize = TARGET_RATE as usize;
/// Eight engine frames of playback: about 160 ms at 20 ms/frame.
const MAX_PLAYBACK_SAMPLES: usize = TARGET_RATE as usize / 5;

/// The Windows WASAPI device backend.
pub struct WasapiBackend {
    config: EngineConfig,
    stats: BackendStats,
    capture: Option<Stream>,
    playback: Option<Stream>,
    capture_buffer: Arc<Mutex<VecDeque<i16>>>,
    playback_buffer: Arc<Mutex<VecDeque<i16>>>,
    capture_active: Arc<AtomicBool>,
    capture_overflows: Arc<AtomicU64>,
    playback_underruns: Arc<AtomicU64>,
    latency_ms: u64,
}

impl WasapiBackend {
    pub(crate) fn new() -> Self {
        Self {
            config: EngineConfig::default(),
            stats: BackendStats::default(),
            capture: None,
            playback: None,
            capture_buffer: Arc::new(Mutex::new(VecDeque::new())),
            playback_buffer: Arc::new(Mutex::new(VecDeque::new())),
            capture_active: Arc::new(AtomicBool::new(false)),
            capture_overflows: Arc::new(AtomicU64::new(0)),
            playback_underruns: Arc::new(AtomicU64::new(0)),
            latency_ms: 0,
        }
    }

    fn open(&mut self, config: &EngineConfig) -> Result<()> {
        let host = cpal::default_host();
        let input_device = pick_input(&host, &config.capture_device)?;
        let output_device = pick_output(&host, &config.playback_device)?;

        let input = input_config(&input_device)?;
        let output = output_config(&output_device)?;
        let input_channels = usize::from(input.channels());
        let output_channels = usize::from(output.channels());

        let input_stream = build_input(
            &input_device,
            input,
            input_channels,
            Arc::clone(&self.capture_buffer),
            Arc::clone(&self.capture_active),
            Arc::clone(&self.capture_overflows),
        )?;
        let output_stream = build_output(
            &output_device,
            output,
            output_channels,
            Arc::clone(&self.playback_buffer),
            Arc::clone(&self.playback_underruns),
        )?;

        input_stream.play().map_err(cpal_error)?;
        output_stream.play().map_err(cpal_error)?;
        self.capture = Some(input_stream);
        self.playback = Some(output_stream);
        self.latency_ms = u64::from(config.frame_ms);
        Ok(())
    }

    fn clear(&mut self) {
        if let Ok(mut queue) = self.capture_buffer.lock() {
            queue.clear();
        }
        if let Ok(mut queue) = self.playback_buffer.lock() {
            queue.clear();
        }
        self.capture_overflows.store(0, Ordering::Relaxed);
        self.playback_underruns.store(0, Ordering::Relaxed);
    }
}

impl AudioBackend for WasapiBackend {
    fn start(&mut self, config: &EngineConfig) -> Result<()> {
        config.validate()?;
        self.stop()?;
        self.config = config.clone();
        self.stats = BackendStats::default();
        self.clear();
        self.capture_active.store(true, Ordering::Relaxed);
        self.open(config)
    }

    fn read_capture(&mut self) -> Result<Option<Vec<i16>>> {
        if !self.capture_active.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let want = self.config.frame_samples();
        let deadline = Instant::now() + CAPTURE_WAIT;
        loop {
            {
                let mut queue = self
                    .capture_buffer
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if queue.len() >= want {
                    let frame: Vec<i16> = queue.drain(..want).collect();
                    self.stats.capture_frames = self.stats.capture_frames.saturating_add(1);
                    return Ok(Some(frame));
                }
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn write_playback(&mut self, samples: &[i16]) -> Result<()> {
        if samples.len() != self.config.frame_samples() {
            return Err(AudioError::Backend(format!(
                "playback frame is {} samples, expected {}",
                samples.len(),
                self.config.frame_samples()
            )));
        }
        let mut queue = self
            .playback_buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if queue.len() + samples.len() > MAX_PLAYBACK_SAMPLES {
            let drop = queue.len() + samples.len() - MAX_PLAYBACK_SAMPLES;
            queue.drain(..drop);
            self.stats.xruns = self.stats.xruns.saturating_add(1);
        }
        queue.extend(samples.iter().copied());
        self.stats.playback_frames = self.stats.playback_frames.saturating_add(1);
        Ok(())
    }

    fn set_capture_active(&mut self, active: bool) -> Result<()> {
        self.capture_active.store(active, Ordering::Relaxed);
        if let Some(stream) = &self.capture {
            // A stream that cannot pause still stops appending because the
            // callback checks `capture_active`; a pause failure is not fatal.
            let _ = if active {
                stream.play()
            } else {
                stream.pause()
            };
        }
        Ok(())
    }

    fn stats(&self) -> BackendStats {
        let mut stats = self.stats;
        stats.xruns = stats
            .xruns
            .saturating_add(self.capture_overflows.load(Ordering::Relaxed))
            .saturating_add(self.playback_underruns.load(Ordering::Relaxed));
        stats.latency_ms = stats.latency_ms.max(self.latency_ms);
        stats
    }

    fn stop(&mut self) -> Result<()> {
        self.capture_active.store(false, Ordering::Relaxed);
        // Dropping a cpal stream stops and releases the device.
        self.capture = None;
        self.playback = None;
        self.clear();
        Ok(())
    }
}

/// The devices WASAPI exposes to a picker, one row per direction.
pub(crate) fn list_devices() -> Result<Vec<AudioDevice>> {
    let host = cpal::default_host();
    let mut devices = Vec::new();
    for device in host.input_devices().map_err(cpal_error)? {
        let description = device.to_string();
        let name = device
            .id()
            .map(|id| id.to_string())
            .unwrap_or_else(|_| description.clone());
        devices.push(AudioDevice {
            name,
            description,
            direction: DeviceDirection::Input,
        });
    }
    for device in host.output_devices().map_err(cpal_error)? {
        let description = device.to_string();
        let name = device
            .id()
            .map(|id| id.to_string())
            .unwrap_or_else(|_| description.clone());
        devices.push(AudioDevice {
            name,
            description,
            direction: DeviceDirection::Output,
        });
    }
    Ok(devices)
}

fn pick_input(host: &cpal::Host, name: &str) -> Result<Device> {
    if name.is_empty() || name.eq_ignore_ascii_case("default") {
        return host
            .default_input_device()
            .ok_or_else(|| AudioError::Backend("WASAPI has no default input device".to_string()));
    }
    for device in host.input_devices().map_err(cpal_error)? {
        if device.id().is_ok_and(|id| id.to_string() == name) || device.to_string() == name {
            return Ok(device);
        }
    }
    Err(AudioError::Backend(format!(
        "no WASAPI input device named {name:?}"
    )))
}

fn pick_output(host: &cpal::Host, name: &str) -> Result<Device> {
    if name.is_empty() || name.eq_ignore_ascii_case("default") {
        return host
            .default_output_device()
            .ok_or_else(|| AudioError::Backend("WASAPI has no default output device".to_string()));
    }
    for device in host.output_devices().map_err(cpal_error)? {
        if device.id().is_ok_and(|id| id.to_string() == name) || device.to_string() == name {
            return Ok(device);
        }
    }
    Err(AudioError::Backend(format!(
        "no WASAPI output device named {name:?}"
    )))
}

fn input_config(device: &Device) -> Result<SupportedStreamConfig> {
    let default = device.default_input_config().map_err(cpal_error)?;
    if default.sample_rate() == TARGET_RATE && supported_format(default.sample_format()) {
        return Ok(default);
    }
    for range in device.supported_input_configs().map_err(cpal_error)? {
        if supported_format(range.sample_format())
            && range.min_sample_rate() <= TARGET_RATE
            && TARGET_RATE <= range.max_sample_rate()
            && let Some(config) = range.try_with_sample_rate(TARGET_RATE)
        {
            return Ok(config);
        }
    }
    Err(AudioError::Backend(format!(
        "the WASAPI input device offers no 48 kHz PCM or float format; \
         set the endpoint to 48 kHz or use the null backend"
    )))
}

fn output_config(device: &Device) -> Result<SupportedStreamConfig> {
    let default = device.default_output_config().map_err(cpal_error)?;
    if default.sample_rate() == TARGET_RATE && supported_format(default.sample_format()) {
        return Ok(default);
    }
    for range in device.supported_output_configs().map_err(cpal_error)? {
        if supported_format(range.sample_format())
            && range.min_sample_rate() <= TARGET_RATE
            && TARGET_RATE <= range.max_sample_rate()
            && let Some(config) = range.try_with_sample_rate(TARGET_RATE)
        {
            return Ok(config);
        }
    }
    Err(AudioError::Backend(format!(
        "the WASAPI output device offers no 48 kHz PCM or float format; \
         set the endpoint to 48 kHz or use the null backend"
    )))
}

fn supported_format(format: SampleFormat) -> bool {
    matches!(
        format,
        SampleFormat::F32 | SampleFormat::I16 | SampleFormat::U16
    )
}

fn build_input(
    device: &Device,
    supported: SupportedStreamConfig,
    channels: usize,
    queue: Arc<Mutex<VecDeque<i16>>>,
    active: Arc<AtomicBool>,
    overflows: Arc<AtomicU64>,
) -> Result<Stream> {
    let config = supported.config();
    match supported.sample_format() {
        SampleFormat::F32 => {
            build_input_typed::<f32>(device, config, channels, queue, active, overflows)
        }
        SampleFormat::I16 => {
            build_input_typed::<i16>(device, config, channels, queue, active, overflows)
        }
        SampleFormat::U16 => {
            build_input_typed::<u16>(device, config, channels, queue, active, overflows)
        }
        other => Err(AudioError::Backend(format!(
            "unsupported WASAPI input sample format {other:?}"
        ))),
    }
}

fn build_input_typed<T>(
    device: &Device,
    config: StreamConfig,
    channels: usize,
    queue: Arc<Mutex<VecDeque<i16>>>,
    active: Arc<AtomicBool>,
    overflows: Arc<AtomicU64>,
) -> Result<Stream>
where
    T: SizedSample + Send + 'static,
    f32: FromSample<T>,
{
    let channels = channels.max(1);
    device
        .build_input_stream::<T, _, _>(
            config,
            move |data, _| {
                if !active.load(Ordering::Relaxed) {
                    return;
                }
                let mut mono = Vec::with_capacity(data.len() / channels);
                for frame in data.chunks(channels) {
                    let sum: f32 = frame.iter().map(|sample| sample.to_sample::<f32>()).sum();
                    let value = sum / frame.len() as f32;
                    mono.push((value.clamp(-1.0, 1.0) * 32767.0).round() as i16);
                }
                let mut queue = queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                queue.extend(mono);
                if queue.len() > MAX_CAPTURE_SAMPLES {
                    let drop = queue.len() - MAX_CAPTURE_SAMPLES;
                    queue.drain(..drop);
                    overflows.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |error| eprintln!("ovvc wasapi capture: {error}"),
            None,
        )
        .map_err(cpal_error)
}

fn build_output(
    device: &Device,
    supported: SupportedStreamConfig,
    channels: usize,
    queue: Arc<Mutex<VecDeque<i16>>>,
    underruns: Arc<AtomicU64>,
) -> Result<Stream> {
    let config = supported.config();
    match supported.sample_format() {
        SampleFormat::F32 => build_output_typed::<f32>(device, config, channels, queue, underruns),
        SampleFormat::I16 => build_output_typed::<i16>(device, config, channels, queue, underruns),
        SampleFormat::U16 => build_output_typed::<u16>(device, config, channels, queue, underruns),
        other => Err(AudioError::Backend(format!(
            "unsupported WASAPI output sample format {other:?}"
        ))),
    }
}

fn build_output_typed<T>(
    device: &Device,
    config: StreamConfig,
    channels: usize,
    queue: Arc<Mutex<VecDeque<i16>>>,
    underruns: Arc<AtomicU64>,
) -> Result<Stream>
where
    T: SizedSample + Send + 'static + FromSample<f32>,
{
    let channels = channels.max(1);
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _| {
                let mut queue = queue
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for frame in data.chunks_mut(channels) {
                    let sample = queue.pop_front().unwrap_or(0);
                    let value: T = (sample as f32 / 32768.0).to_sample::<T>();
                    for slot in frame {
                        *slot = value;
                    }
                }
                if queue.is_empty() {
                    underruns.fetch_add(1, Ordering::Relaxed);
                }
            },
            move |error| eprintln!("ovvc wasapi playback: {error}"),
            None,
        )
        .map_err(cpal_error)
}

fn cpal_error(error: cpal::Error) -> AudioError {
    AudioError::Backend(format!("wasapi: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wasapi_backend_starts_stopped_and_reports_no_frames() {
        let backend = WasapiBackend::new();
        let stats = backend.stats();
        assert_eq!(stats.capture_frames, 0);
        assert_eq!(stats.playback_frames, 0);
        assert_eq!(stats.xruns, 0);
        assert!(backend.capture.is_none());
        assert!(backend.playback.is_none());
    }

    #[test]
    fn the_48k_formats_are_the_supported_ones() {
        assert!(supported_format(SampleFormat::F32));
        assert!(supported_format(SampleFormat::I16));
        assert!(supported_format(SampleFormat::U16));
        assert!(!supported_format(SampleFormat::I32));
        assert!(!supported_format(SampleFormat::I8));
    }
}
