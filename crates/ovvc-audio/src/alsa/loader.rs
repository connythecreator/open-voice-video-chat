//! The `dlopen` shim over `libasound`.
//!
//! The ALSA backend is always compiled on Linux, but the library is loaded at
//! runtime. The build therefore needs no ALSA headers or pkg-config, and a
//! binary without the library starts and reports a backend error instead of
//! failing to load.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_long, c_uint, c_ulong, c_void};

use libloading::Library;

use crate::{AudioError, Result};

pub(crate) type PcmHandle = *mut c_void;
pub(crate) type PcmHwParams = *mut c_void;

pub(crate) const STREAM_PLAYBACK: c_int = 0;
pub(crate) const STREAM_CAPTURE: c_int = 1;
pub(crate) const ACCESS_RW_INTERLEAVED: c_int = 3;
pub(crate) const FORMAT_S16_LE: c_int = 2;
pub(crate) const PCM_NONBLOCK: c_int = 1;

type FnOpen = unsafe extern "C" fn(*mut PcmHandle, *const c_char, c_int, c_int) -> c_int;
type FnClose = unsafe extern "C" fn(PcmHandle) -> c_int;
type FnParamsMalloc = unsafe extern "C" fn(*mut PcmHwParams) -> c_int;
type FnParamsFree = unsafe extern "C" fn(PcmHwParams);
type FnParamsAny = unsafe extern "C" fn(PcmHandle, PcmHwParams) -> c_int;
type FnSetAccess = unsafe extern "C" fn(PcmHandle, PcmHwParams, c_int) -> c_int;
type FnSetFormat = unsafe extern "C" fn(PcmHandle, PcmHwParams, c_int) -> c_int;
type FnSetChannels = unsafe extern "C" fn(PcmHandle, PcmHwParams, c_uint) -> c_int;
type FnSetRateNear = unsafe extern "C" fn(PcmHandle, PcmHwParams, *mut c_uint, *mut c_int) -> c_int;
type FnSetPeriodNear =
    unsafe extern "C" fn(PcmHandle, PcmHwParams, *mut c_ulong, *mut c_int) -> c_int;
type FnSetBufferNear = unsafe extern "C" fn(PcmHandle, PcmHwParams, *mut c_ulong) -> c_int;
type FnParams = unsafe extern "C" fn(PcmHandle, PcmHwParams) -> c_int;
type FnPrepare = unsafe extern "C" fn(PcmHandle) -> c_int;
type FnRead = unsafe extern "C" fn(PcmHandle, *mut c_void, c_ulong) -> c_long;
type FnWrite = unsafe extern "C" fn(PcmHandle, *const c_void, c_ulong) -> c_long;
type FnWait = unsafe extern "C" fn(PcmHandle, c_int) -> c_int;
type FnRecover = unsafe extern "C" fn(PcmHandle, c_int, c_int) -> c_int;
type FnPause = unsafe extern "C" fn(PcmHandle, c_int) -> c_int;
type FnDrop = unsafe extern "C" fn(PcmHandle) -> c_int;
type FnStart = unsafe extern "C" fn(PcmHandle) -> c_int;
type FnStrError = unsafe extern "C" fn(c_int) -> *const c_char;
type FnGetPeriod = unsafe extern "C" fn(*const c_void, *mut c_ulong, *mut c_int) -> c_int;
type FnGetBuffer = unsafe extern "C" fn(*const c_void, *mut c_ulong) -> c_int;
type FnDeviceHint = unsafe extern "C" fn(c_int, *const c_char, *mut *mut *mut c_void) -> c_int;
type FnDeviceFreeHint = unsafe extern "C" fn(*mut *mut c_void) -> c_int;
type FnDeviceGetHint = unsafe extern "C" fn(*const c_void, *const c_char) -> *mut c_char;

/// The symbols the backend uses, resolved once per `libasound` load.
pub(crate) struct AlsaLib {
    _library: Library,
    pub(crate) open: FnOpen,
    pub(crate) close: FnClose,
    pub(crate) params_malloc: FnParamsMalloc,
    pub(crate) params_free: FnParamsFree,
    pub(crate) params_any: FnParamsAny,
    pub(crate) set_access: FnSetAccess,
    pub(crate) set_format: FnSetFormat,
    pub(crate) set_channels: FnSetChannels,
    pub(crate) set_rate_near: FnSetRateNear,
    pub(crate) set_period_near: FnSetPeriodNear,
    pub(crate) set_buffer_near: FnSetBufferNear,
    pub(crate) params: FnParams,
    pub(crate) prepare: FnPrepare,
    pub(crate) read: FnRead,
    pub(crate) write: FnWrite,
    pub(crate) wait: FnWait,
    pub(crate) recover: FnRecover,
    pub(crate) pause: FnPause,
    pub(crate) pcm_drop: FnDrop,
    pub(crate) start: FnStart,
    pub(crate) strerror: FnStrError,
    pub(crate) get_period_size: FnGetPeriod,
    pub(crate) get_buffer_size: FnGetBuffer,
    pub(crate) device_name_hint: FnDeviceHint,
    pub(crate) device_name_free_hint: FnDeviceFreeHint,
    pub(crate) device_name_get_hint: FnDeviceGetHint,
}

impl AlsaLib {
    /// Load `libasound` from the first candidate that resolves.
    pub(crate) fn load() -> Result<Self> {
        let mut last = None;
        for path in candidate_paths() {
            match Self::load_from(&path) {
                Ok(library) => return Ok(library),
                Err(error) => last = Some(error),
            }
        }
        Err(AudioError::Backend(format!(
            "could not load libasound; install the ALSA runtime library{}",
            last.map(|error| format!(": {error}")).unwrap_or_default()
        )))
    }

    /// Load `libasound` from one exact path or soname.
    pub(crate) fn load_from(path: &str) -> Result<Self> {
        // SAFETY: the function signatures below match the stable ALSA ABI and
        // the library is kept alive for as long as any symbol is used.
        unsafe {
            let library = Library::new(path)
                .map_err(|error| AudioError::Backend(format!("could not load {path}: {error}")))?;
            macro_rules! symbol {
                ($name:literal, $ty:ty) => {{
                    *library.get::<$ty>($name).map_err(|error| {
                        AudioError::Backend(format!(
                            "libasound is missing {}: {error}",
                            String::from_utf8_lossy($name)
                        ))
                    })?
                }};
            }
            Ok(Self {
                open: symbol!(b"snd_pcm_open", FnOpen),
                close: symbol!(b"snd_pcm_close", FnClose),
                params_malloc: symbol!(b"snd_pcm_hw_params_malloc", FnParamsMalloc),
                params_free: symbol!(b"snd_pcm_hw_params_free", FnParamsFree),
                params_any: symbol!(b"snd_pcm_hw_params_any", FnParamsAny),
                set_access: symbol!(b"snd_pcm_hw_params_set_access", FnSetAccess),
                set_format: symbol!(b"snd_pcm_hw_params_set_format", FnSetFormat),
                set_channels: symbol!(b"snd_pcm_hw_params_set_channels", FnSetChannels),
                set_rate_near: symbol!(b"snd_pcm_hw_params_set_rate_near", FnSetRateNear),
                set_period_near: symbol!(
                    b"snd_pcm_hw_params_set_period_size_near",
                    FnSetPeriodNear
                ),
                set_buffer_near: symbol!(
                    b"snd_pcm_hw_params_set_buffer_size_near",
                    FnSetBufferNear
                ),
                params: symbol!(b"snd_pcm_hw_params", FnParams),
                prepare: symbol!(b"snd_pcm_prepare", FnPrepare),
                read: symbol!(b"snd_pcm_readi", FnRead),
                write: symbol!(b"snd_pcm_writei", FnWrite),
                wait: symbol!(b"snd_pcm_wait", FnWait),
                recover: symbol!(b"snd_pcm_recover", FnRecover),
                pause: symbol!(b"snd_pcm_pause", FnPause),
                pcm_drop: symbol!(b"snd_pcm_drop", FnDrop),
                start: symbol!(b"snd_pcm_start", FnStart),
                strerror: symbol!(b"snd_strerror", FnStrError),
                get_period_size: symbol!(b"snd_pcm_hw_params_get_period_size", FnGetPeriod),
                get_buffer_size: symbol!(b"snd_pcm_hw_params_get_buffer_size", FnGetBuffer),
                device_name_hint: symbol!(b"snd_device_name_hint", FnDeviceHint),
                device_name_free_hint: symbol!(b"snd_device_name_free_hint", FnDeviceFreeHint),
                device_name_get_hint: symbol!(b"snd_device_name_get_hint", FnDeviceGetHint),
                _library: library,
            })
        }
    }

    /// The human-readable message for an ALSA error code.
    pub(crate) fn error_string(&self, code: c_int) -> String {
        // SAFETY: ALSA returns a static NUL-terminated string for any code.
        unsafe {
            let message = (self.strerror)(code);
            if message.is_null() {
                return format!("ALSA error {code}");
            }
            CStr::from_ptr(message).to_string_lossy().into_owned()
        }
    }
}

/// The library names to try, with an explicit override first.
pub(crate) fn candidate_paths() -> Vec<String> {
    let mut paths = Vec::new();
    if let Ok(override_path) = std::env::var("OVVC_ALSA_LIB")
        && !override_path.is_empty()
    {
        paths.push(override_path);
    }
    paths.push("libasound.so.2".to_string());
    paths.push("libasound.so".to_string());
    paths
}

#[cfg(test)]
mod tests {
    use super::{AlsaLib, candidate_paths};

    #[test]
    fn the_runtime_and_development_names_are_candidates() {
        let paths = candidate_paths();
        assert!(paths.iter().any(|path| path == "libasound.so.2"));
        assert!(paths.iter().any(|path| path == "libasound.so"));
    }

    #[test]
    fn a_missing_library_is_an_error() {
        assert!(AlsaLib::load_from("/nonexistent/libasound.so.2").is_err());
    }

    #[test]
    fn the_error_string_symbol_resolves() {
        let library = AlsaLib::load().expect("libasound.so.2 is installed");
        assert!(
            !library.error_string(-16).is_empty(),
            "snd_strerror must return a message"
        );
    }

    #[test]
    fn an_explicit_soname_loads() {
        let library = AlsaLib::load_from("libasound.so.2").expect("libasound.so.2 loads");
        assert!(library.error_string(0).to_lowercase().contains("success"));
    }
}
