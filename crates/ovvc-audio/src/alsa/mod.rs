//! The ALSA device backend and its runtime loader.

mod loader;

use std::ffi::CString;
use std::os::raw::{c_int, c_uint, c_ulong, c_void};
use std::ptr;
use std::time::{Duration, Instant};

use crate::backend::{AudioBackend, BackendStats, EngineConfig};
use crate::{AudioError, Result};
use loader::{
    ACCESS_RW_INTERLEAVED, AlsaLib, FORMAT_S16_LE, PCM_NONBLOCK, PcmHandle, STREAM_CAPTURE,
    STREAM_PLAYBACK,
};

const EAGAIN: c_int = -11;
const EPIPE: c_int = -32;
const ENOSYS: c_int = -38;
const BUFFER_PERIODS: c_ulong = 4;
const WAIT_STEP_MS: c_int = 20;
const READ_BUDGET: Duration = Duration::from_millis(200);

/// The portable ALSA capture and playback device.
///
/// The library is loaded on `start`, so the binary starts without
/// `libasound.so.2` and this backend reports the loader error instead.
pub(crate) struct AlsaBackend {
    device: CString,
    library: Option<AlsaLib>,
    capture: PcmHandle,
    playback: PcmHandle,
    config: EngineConfig,
    stats: BackendStats,
    latency_ms: u64,
    capture_paused: bool,
}

impl AlsaBackend {
    pub(crate) fn new() -> Self {
        Self::with_device("default").expect("default is a valid device name")
    }

    pub(crate) fn with_device(device: &str) -> Result<Self> {
        let device = CString::new(device).map_err(|_| {
            AudioError::Backend("the ALSA device name contains a NUL byte".to_string())
        })?;
        Ok(Self {
            device,
            library: None,
            capture: ptr::null_mut(),
            playback: ptr::null_mut(),
            config: EngineConfig::default(),
            stats: BackendStats::default(),
            latency_ms: 0,
            capture_paused: false,
        })
    }

    fn open(&self, library: &AlsaLib, stream: c_int) -> Result<PcmHandle> {
        let mut handle = ptr::null_mut();
        // SAFETY: `device` is NUL-terminated and the out pointer is valid.
        let code =
            unsafe { (library.open)(&mut handle, self.device.as_ptr(), stream, PCM_NONBLOCK) };
        if code < 0 {
            return Err(backend_error(library, "open", code));
        }
        Ok(handle)
    }

    fn configure(
        &self,
        library: &AlsaLib,
        handle: PcmHandle,
        config: &EngineConfig,
    ) -> Result<(c_ulong, c_ulong)> {
        let mut params: *mut c_void = ptr::null_mut();
        check(
            library,
            unsafe { (library.params_malloc)(&mut params) },
            "alloc params",
        )?;
        let guard = ParamsGuard { library, params };

        check(
            library,
            unsafe { (library.params_any)(handle, guard.params) },
            "hw_params_any",
        )?;
        check(
            library,
            unsafe { (library.set_access)(handle, guard.params, ACCESS_RW_INTERLEAVED) },
            "set access",
        )?;
        check(
            library,
            unsafe { (library.set_format)(handle, guard.params, FORMAT_S16_LE) },
            "set format",
        )?;
        check(
            library,
            unsafe { (library.set_channels)(handle, guard.params, c_uint::from(config.channels)) },
            "set channels",
        )?;

        let mut rate = c_uint::from(config.sample_rate);
        let mut direction: c_int = 0;
        check(
            library,
            unsafe { (library.set_rate_near)(handle, guard.params, &mut rate, &mut direction) },
            "set rate",
        )?;
        if rate != config.sample_rate {
            return Err(AudioError::Backend(format!(
                "the ALSA device settled on {rate} Hz, not {} Hz",
                config.sample_rate
            )));
        }

        let mut period = config.frame_samples() as c_ulong;
        let mut direction: c_int = 0;
        check(
            library,
            unsafe { (library.set_period_near)(handle, guard.params, &mut period, &mut direction) },
            "set period",
        )?;
        let mut buffer = period.saturating_mul(BUFFER_PERIODS);
        check(
            library,
            unsafe { (library.set_buffer_near)(handle, guard.params, &mut buffer) },
            "set buffer",
        )?;
        check(
            library,
            unsafe { (library.params)(handle, guard.params) },
            "hw_params",
        )?;

        let mut actual_period = period;
        let mut direction: c_int = 0;
        let _ =
            unsafe { (library.get_period_size)(guard.params, &mut actual_period, &mut direction) };
        let mut actual_buffer = buffer;
        let _ = unsafe { (library.get_buffer_size)(guard.params, &mut actual_buffer) };
        Ok((actual_period, actual_buffer))
    }
}

struct ParamsGuard<'a> {
    library: &'a AlsaLib,
    params: *mut c_void,
}

impl Drop for ParamsGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: `params` came from `params_malloc` and is freed once.
        unsafe { (self.library.params_free)(self.params) };
    }
}

impl AudioBackend for AlsaBackend {
    fn start(&mut self, config: &EngineConfig) -> Result<()> {
        config.validate()?;
        let _ = self.stop();
        let library = AlsaLib::load()?;
        let capture = self.open(&library, STREAM_CAPTURE)?;
        let playback = match self.open(&library, STREAM_PLAYBACK) {
            Ok(handle) => handle,
            Err(error) => {
                close_handle(&library, capture);
                return Err(error);
            }
        };
        let (_, buffer) = match self.configure(&library, capture, config) {
            Ok(values) => values,
            Err(error) => {
                close_handle(&library, capture);
                close_handle(&library, playback);
                return Err(error);
            }
        };
        if let Err(error) = self.configure(&library, playback, config) {
            close_handle(&library, capture);
            close_handle(&library, playback);
            return Err(error);
        }
        if let Err(error) = check(
            &library,
            unsafe { (library.prepare)(capture) },
            "prepare capture",
        ) {
            close_handle(&library, capture);
            close_handle(&library, playback);
            return Err(error);
        }
        if let Err(error) = check(
            &library,
            unsafe { (library.prepare)(playback) },
            "prepare playback",
        ) {
            close_handle(&library, capture);
            close_handle(&library, playback);
            return Err(error);
        }
        // Capture starts explicitly. A device that is already running returns
        // an error that is not fatal for the first frame.
        let _ = unsafe { (library.start)(capture) };

        self.library = Some(library);
        self.capture = capture;
        self.playback = playback;
        self.config = config.clone();
        self.stats = BackendStats::default();
        self.capture_paused = false;
        self.latency_ms = if config.sample_rate == 0 {
            0
        } else {
            let latency = (u128::from(buffer) * 1000) / u128::from(config.sample_rate);
            u64::try_from(latency).unwrap_or(u64::MAX)
        };
        Ok(())
    }

    fn read_capture(&mut self) -> Result<Option<Vec<i16>>> {
        let Self {
            library,
            capture,
            config,
            stats,
            capture_paused,
            ..
        } = self;
        let Some(library) = library.as_ref() else {
            return Err(not_started());
        };
        if *capture_paused {
            return Ok(None);
        }
        let handle = *capture;
        if handle.is_null() {
            return Err(not_started());
        }

        let frames = config.frame_samples();
        let mut samples = vec![0i16; frames];
        let mut filled = 0usize;
        let deadline = Instant::now() + READ_BUDGET;
        while filled < frames {
            let want = (frames - filled) as c_ulong;
            // SAFETY: the pointer addresses the unused tail of `samples`.
            let pointer = unsafe { samples.as_mut_ptr().add(filled).cast::<c_void>() };
            let got = unsafe { (library.read)(handle, pointer, want) };
            if got > 0 {
                filled += got as usize;
                continue;
            }
            let code = got as c_int;
            if code == EAGAIN || got == 0 {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                let ready = unsafe { (library.wait)(handle, WAIT_STEP_MS) };
                if ready < 0 {
                    recover(library, handle, "capture", ready)?;
                }
                continue;
            }
            if code == EPIPE {
                stats.xruns = stats.xruns.saturating_add(1);
                recover(library, handle, "capture", code)?;
                continue;
            }
            return Err(backend_error(library, "read", code));
        }
        stats.capture_frames = stats.capture_frames.saturating_add(1);
        Ok(Some(samples))
    }

    fn write_playback(&mut self, samples: &[i16]) -> Result<()> {
        let Self {
            library,
            playback,
            config,
            stats,
            ..
        } = self;
        let Some(library) = library.as_ref() else {
            return Err(not_started());
        };
        let handle = *playback;
        if handle.is_null() {
            return Err(not_started());
        }
        if samples.len() != config.frame_samples() {
            return Err(AudioError::Backend(format!(
                "playback frame is {} samples, expected {}",
                samples.len(),
                config.frame_samples()
            )));
        }

        let mut offset = 0usize;
        while offset < samples.len() {
            let want = (samples.len() - offset) as c_ulong;
            // SAFETY: the pointer addresses the unwritten tail of `samples`.
            let pointer = unsafe { samples.as_ptr().add(offset).cast::<c_void>() };
            let written = unsafe { (library.write)(handle, pointer, want) };
            if written > 0 {
                offset += written as usize;
                continue;
            }
            let code = written as c_int;
            if code == EAGAIN || written == 0 {
                let ready = unsafe { (library.wait)(handle, WAIT_STEP_MS) };
                if ready < 0 {
                    recover(library, handle, "playback", ready)?;
                }
                continue;
            }
            if code == EPIPE {
                stats.xruns = stats.xruns.saturating_add(1);
                recover(library, handle, "playback", code)?;
                continue;
            }
            return Err(backend_error(library, "write", code));
        }
        stats.playback_frames = stats.playback_frames.saturating_add(1);
        Ok(())
    }

    fn set_capture_active(&mut self, active: bool) -> Result<()> {
        let (Some(library), capture) = (self.library.as_ref(), self.capture) else {
            return Ok(());
        };
        if capture.is_null() {
            return Ok(());
        }
        let code = unsafe { (library.pause)(capture, if active { 0 } else { 1 }) };
        if code < 0 && code != ENOSYS {
            return Err(backend_error(library, "pause capture", code));
        }
        self.capture_paused = !active;
        Ok(())
    }

    fn stats(&self) -> BackendStats {
        let mut stats = self.stats;
        stats.latency_ms = self.latency_ms;
        stats
    }

    fn stop(&mut self) -> Result<()> {
        if let Some(library) = self.library.take() {
            close_handle(&library, self.capture);
            close_handle(&library, self.playback);
            self.capture = ptr::null_mut();
            self.playback = ptr::null_mut();
        }
        Ok(())
    }
}

impl Drop for AlsaBackend {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn check(library: &AlsaLib, code: c_int, operation: &str) -> Result<()> {
    if code < 0 {
        Err(backend_error(library, operation, code))
    } else {
        Ok(())
    }
}

fn recover(library: &AlsaLib, handle: PcmHandle, operation: &str, code: c_int) -> Result<()> {
    let recovered = unsafe { (library.recover)(handle, code, 1) };
    if recovered < 0 {
        return Err(backend_error(library, operation, recovered));
    }
    Ok(())
}

fn close_handle(library: &AlsaLib, handle: PcmHandle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: the handle came from `open` and is closed once.
    unsafe {
        (library.pcm_drop)(handle);
        (library.close)(handle);
    }
}

fn backend_error(library: &AlsaLib, operation: &str, code: c_int) -> AudioError {
    AudioError::Backend(format!(
        "ALSA {operation}: {} ({code})",
        library.error_string(code)
    ))
}

fn not_started() -> AudioError {
    AudioError::Backend("the ALSA backend is not started".to_string())
}

#[cfg(test)]
mod tests {
    use super::AlsaBackend;
    use crate::backend::{AudioBackend, EngineConfig};

    #[test]
    fn the_null_pcm_captures_silence_and_accepts_playback() {
        let config = EngineConfig::default();
        let mut backend = AlsaBackend::with_device("null").expect("device name");
        backend.start(&config).expect("the null PCM opens");

        let frame = backend
            .read_capture()
            .expect("read")
            .expect("the null PCM produces a frame");
        assert_eq!(frame.len(), config.frame_samples());
        assert!(
            frame.iter().all(|sample| *sample == 0),
            "the null capture must be silent"
        );

        backend.write_playback(&frame).expect("write");
        let stats = backend.stats();
        assert_eq!(stats.capture_frames, 1);
        assert_eq!(stats.playback_frames, 1);
        assert_eq!(stats.xruns, 0);
        backend.stop().expect("close");
    }

    #[test]
    fn a_backend_that_was_never_started_refuses_to_read() {
        let mut backend = AlsaBackend::with_device("null").expect("device name");
        assert!(backend.read_capture().is_err());
        assert!(backend.write_playback(&[0i16; 960]).is_err());
    }
}
