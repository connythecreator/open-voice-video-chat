//! The Windows Media Foundation webcam source.
//!
//! Media Foundation is COM-based and its source reader is bound to the thread
//! that created it, so the whole reader lives on one capture thread. That
//! thread enumerates the video capture devices, activates the selected one,
//! asks the source reader for packed RGB32 frames, converts `BGRX` to the
//! crate's `RGBA` layout, and sends the frames to the pipeline over a small
//! bounded channel. The owning [`MediaFoundationCamera`] only holds the
//! channel, the stop flag and the thread handle.
//!
//! The camera index follows the same 0-based order as the V4L2 backend and the
//! settings picker. No feature flag is involved: the Windows build always
//! carries this backend.

use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFAttributes, IMFMediaSource, IMFMediaType, IMFSourceReader,
    MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME, MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
    MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE,
    MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
    MFCreateAttributes, MFCreateMediaType, MFCreateSourceReaderFromMediaSource,
    MFEnumDeviceSources, MFMediaType_Video, MFSTARTUP_LITE, MFStartup, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::{Interface, PWSTR};

use crate::error::{Result, VideoError};
use crate::frame::{PixelFormat, VideoFrame};
use crate::source::{CameraSettings, SourceInfo, SourceKind, VideoSource};

/// Media Foundation is started once per process and left running until exit.
static MEDIA_FOUNDATION: OnceLock<std::result::Result<(), String>> = OnceLock::new();

fn ensure_media_foundation() -> Result<()> {
    match MEDIA_FOUNDATION.get_or_init(|| {
        // SAFETY: `MFStartup` is the documented process-wide entry point.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).map_err(|error| error.to_string()) }
    }) {
        Ok(()) => Ok(()),
        Err(message) => Err(VideoError::Capture(format!(
            "media foundation startup: {message}"
        ))),
    }
}

/// A COM apartment guard for the capture thread.
struct ComGuard {
    initialized: bool,
}

impl ComGuard {
    fn new() -> Self {
        // SAFETY: the thread is new; an already-initialized apartment is fine
        // and must not be uninitialized by this guard.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            initialized: result.is_ok(),
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: paired with the successful CoInitializeEx above.
            unsafe { CoUninitialize() };
        }
    }
}

/// A camera opened through Media Foundation, fed by a capture thread.
pub struct MediaFoundationCamera {
    frames: Receiver<Result<VideoFrame>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    info: SourceInfo,
}

impl MediaFoundationCamera {
    /// Open the `index`-th video capture device. The index follows the order
    /// Media Foundation enumerates devices in, which is also the order the
    /// settings picker uses.
    pub fn open(index: usize) -> Result<Self> {
        Self::open_with(index, CameraSettings::default())
    }

    /// Open the `index`-th camera and ask the driver for `settings`.
    ///
    /// Media Foundation negotiates the closest mode; the [`SourceInfo`] on the
    /// opened source reports the actual size and rate.
    pub fn open_with(index: usize, settings: CameraSettings) -> Result<Self> {
        settings.validate()?;
        let (info_tx, info_rx) = sync_channel(1);
        let (frame_tx, frames) = sync_channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("ovvc-video-capture".to_string())
            .spawn(move || capture_thread(index, settings, info_tx, frame_tx, thread_stop))
            .map_err(|error| {
                VideoError::Capture(format!("could not start the capture thread: {error}"))
            })?;
        let info = match info_rx.recv() {
            Ok(Ok(info)) => info,
            Ok(Err(error)) => {
                let _ = thread.join();
                return Err(error);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(VideoError::Capture(
                    "the capture thread exited before opening the camera".to_string(),
                ));
            }
        };
        Ok(Self {
            frames,
            stop,
            thread: Some(thread),
            info,
        })
    }
}

impl VideoSource for MediaFoundationCamera {
    fn info(&self) -> &SourceInfo {
        &self.info
    }

    fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        match self.frames.recv() {
            Ok(frame) => frame.map(Some),
            Err(_) => Ok(None),
        }
    }
}

impl Drop for MediaFoundationCamera {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The names Media Foundation reports for the attached cameras, in index
/// order. The camera picker currently selects by index; this is the friendly
/// name a future picker can show.
pub fn list_cameras() -> Result<Vec<String>> {
    if test_camera_path().is_some() {
        return Ok(vec!["ovvc test camera".to_string()]);
    }
    let _com = ComGuard::new();
    let cameras = enumerate_cameras()?;
    let mut names = Vec::with_capacity(cameras.len());
    for activate in cameras {
        let attributes: IMFAttributes = activate.cast().map_err(mf_error)?;
        let mut name = PWSTR::null();
        let mut length = 0u32;
        // SAFETY: the out pointers are valid; the returned string is freed
        // below with CoTaskMemFree as the API requires.
        let result = unsafe {
            attributes.GetAllocatedString(
                &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME,
                &mut name,
                &mut length,
            )
        };
        let text = if result.is_ok() {
            // SAFETY: GetAllocatedString produced a valid NUL-terminated
            // string in `name` for the duration of this scope.
            unsafe { name.to_string() }.unwrap_or_default()
        } else {
            String::new()
        };
        if !name.0.is_null() {
            // SAFETY: the string was allocated by the attributes API.
            unsafe { CoTaskMemFree(Some(name.0 as *const c_void)) };
        }
        names.push(text);
    }
    Ok(names)
}

fn enumerate_cameras() -> Result<Vec<IMFActivate>> {
    ensure_media_foundation()?;
    let mut attributes: Option<IMFAttributes> = None;
    // SAFETY: the out pointer is valid; the attributes are released normally.
    unsafe { MFCreateAttributes(&mut attributes, 1).map_err(mf_error)? };
    let attributes = attributes.ok_or_else(|| {
        VideoError::Capture("media foundation returned no attribute store".to_string())
    })?;
    // SAFETY: the GUID pointers are static constants.
    unsafe {
        attributes
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .map_err(mf_error)?;
    }

    let mut devices: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: the out pointers are valid.
    unsafe { MFEnumDeviceSources(&attributes, &mut devices, &mut count).map_err(mf_error)? };

    let mut cameras = Vec::new();
    if !devices.is_null() {
        // SAFETY: the API returned `count` entries in this array.
        let slots = unsafe { std::slice::from_raw_parts_mut(devices, count as usize) };
        for slot in slots.iter_mut() {
            if let Some(activate) = slot.take() {
                cameras.push(activate);
            }
        }
        // SAFETY: the array itself was allocated with the COM task allocator.
        unsafe { CoTaskMemFree(Some(devices as *const c_void)) };
    }
    Ok(cameras)
}

/// A raw RGBA file a test can feed instead of a real camera.
///
/// Set `OVVC_TEST_CAMERA_FILE` to a file of whole `width * height * 4` frames
/// to exercise capture, encode and transport on a machine whose Media
/// Foundation stack exposes no camera. The file is read and looped at the
/// requested frame rate. This does not exercise a camera driver, so a run that
/// uses it must be reported as the fallback, never as a camera pass.
fn test_camera_path() -> Option<PathBuf> {
    std::env::var_os("OVVC_TEST_CAMERA_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Capture thread for [`test_camera_path`]: loop the file at the requested rate.
fn capture_file_thread(
    path: &Path,
    settings: CameraSettings,
    info_tx: SyncSender<Result<SourceInfo>>,
    frames: SyncSender<Result<VideoFrame>>,
    stop: Arc<AtomicBool>,
) {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            let _ = info_tx.send(Err(VideoError::Capture(format!(
                "test camera file {}: {error}",
                path.display()
            ))));
            return;
        }
    };
    let frame_len = settings.width as usize * settings.height as usize * 4;
    if frame_len == 0 || bytes.len() < frame_len || bytes.len() % frame_len != 0 {
        let _ = info_tx.send(Err(VideoError::Capture(format!(
            "test camera file {} is {} bytes; expected whole {frame_len}-byte RGBA frames",
            path.display(),
            bytes.len()
        ))));
        return;
    }
    let info = SourceInfo {
        width: settings.width,
        height: settings.height,
        format: PixelFormat::Rgba,
        frame_rate_num: settings.frame_rate,
        frame_rate_den: 1,
        kind: SourceKind::Camera,
    };
    if info_tx.send(Ok(info)).is_err() {
        return;
    }
    let frame_count = bytes.len() / frame_len;
    let period = Duration::from_secs_f64(1.0 / f64::from(settings.frame_rate.max(1)));
    let started = Instant::now();
    let mut next = started;
    let mut index = 0usize;
    while !stop.load(Ordering::Relaxed) {
        let offset = index * frame_len;
        let data = bytes[offset..offset + frame_len].to_vec();
        index = (index + 1) % frame_count;
        let timestamp_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        match VideoFrame::new(
            settings.width,
            settings.height,
            PixelFormat::Rgba,
            data,
            timestamp_us,
        ) {
            Ok(frame) => match frames.try_send(Ok(frame)) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => break,
            },
            Err(error) => {
                let _ = frames.send(Err(error));
                break;
            }
        }
        next += period;
        let now = Instant::now();
        if next > now {
            thread::sleep(next - now);
        } else {
            next = now;
        }
    }
}

fn capture_thread(
    index: usize,
    settings: CameraSettings,
    info_tx: SyncSender<Result<SourceInfo>>,
    frames: SyncSender<Result<VideoFrame>>,
    stop: Arc<AtomicBool>,
) {
    if let Some(path) = test_camera_path() {
        capture_file_thread(&path, settings, info_tx, frames, stop);
        return;
    }
    let _com = ComGuard::new();
    let (reader, format, info) = match open_reader(index, settings) {
        Ok(opened) => opened,
        Err(error) => {
            let _ = info_tx.send(Err(error));
            return;
        }
    };
    if info_tx.send(Ok(info)).is_err() {
        return;
    }
    while !stop.load(Ordering::Relaxed) {
        match read_frame(&reader, &format) {
            Ok(Some(frame)) => match frames.try_send(Ok(frame)) {
                Ok(()) | Err(TrySendError::Full(_)) => {}
                Err(TrySendError::Disconnected(_)) => break,
            },
            Ok(None) => break,
            Err(error) => {
                let _ = frames.send(Err(error));
                break;
            }
        }
    }
}

struct CaptureFormat {
    width: u32,
    height: u32,
    stride: i32,
}

fn open_reader(
    index: usize,
    settings: CameraSettings,
) -> Result<(IMFSourceReader, CaptureFormat, SourceInfo)> {
    let cameras = enumerate_cameras()?;
    if cameras.is_empty() {
        return Err(VideoError::Capture(
            "no camera devices were found".to_string(),
        ));
    }
    let activate = cameras.get(index).ok_or_else(|| {
        VideoError::Capture(format!(
            "camera {index} is not present; {} camera device(s) found",
            cameras.len()
        ))
    })?;
    // SAFETY: the activation belongs to a live Media Foundation device.
    let source: IMFMediaSource = unsafe { activate.ActivateObject().map_err(mf_error)? };

    let mut reader_attributes: Option<IMFAttributes> = None;
    // SAFETY: out pointer is valid.
    unsafe { MFCreateAttributes(&mut reader_attributes, 1).map_err(mf_error)? };
    let reader_attributes = reader_attributes.ok_or_else(|| {
        VideoError::Capture("media foundation returned no reader attributes".to_string())
    })?;
    // SAFETY: the GUID pointers are static constants.
    unsafe {
        reader_attributes
            .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
            .map_err(mf_error)?;
    }
    // SAFETY: the source and attributes outlive the reader creation call.
    let reader = unsafe {
        MFCreateSourceReaderFromMediaSource(&source, &reader_attributes).map_err(mf_error)?
    };

    let media_type = rgb32_type(settings, true)?;
    // Some cameras do not expose the requested mode; fall back to letting the
    // driver choose its native geometry, then read the actual size back.
    // SAFETY: the media type is valid for the call.
    if unsafe { reader.SetCurrentMediaType(stream_index(), None, &media_type) }.is_err() {
        let fallback = rgb32_type(settings, false)?;
        // SAFETY: the fallback media type is valid for the call.
        unsafe {
            reader
                .SetCurrentMediaType(stream_index(), None, &fallback)
                .map_err(mf_error)?;
        }
    }
    // SAFETY: the reader owns a current media type after the set above.
    let current = unsafe {
        reader
            .GetCurrentMediaType(stream_index())
            .map_err(mf_error)?
    };
    let current_attributes: IMFAttributes = current.cast().map_err(mf_error)?;
    // SAFETY: the GUID pointers are static constants.
    let subtype = unsafe {
        current_attributes
            .GetGUID(&MF_MT_SUBTYPE)
            .map_err(mf_error)?
    };
    if subtype != MFVideoFormat_RGB32 {
        return Err(VideoError::Capture(format!(
            "the camera chose subtype {subtype:?}; this build decodes packed RGB32"
        )));
    }

    // SAFETY: the GUID pointers are static constants; missing optional
    // attributes fall back to the requested geometry.
    let frame_size = unsafe { current_attributes.GetUINT64(&MF_MT_FRAME_SIZE).ok() };
    let (width, height) = frame_size
        .map(|size| ((size >> 32) as u32, size as u32))
        .filter(|(width, height)| *width > 0 && *height > 0)
        .unwrap_or((settings.width, settings.height));
    // SAFETY: the GUID pointer is a static constant.
    let stride = unsafe {
        current_attributes
            .GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .ok()
            .map(|value| value as i32)
            .unwrap_or((width * 4) as i32)
    };
    // SAFETY: the GUID pointer is a static constant.
    let frame_rate = unsafe { current_attributes.GetUINT64(&MF_MT_FRAME_RATE).ok() };
    let (rate_num, rate_den) = frame_rate
        .map(|value| ((value >> 32) as u32, value as u32))
        .filter(|(num, den)| *num > 0 && *den > 0)
        .unwrap_or((settings.frame_rate, 1));

    let format = CaptureFormat {
        width,
        height,
        stride,
    };
    let info = SourceInfo {
        width,
        height,
        format: PixelFormat::Rgba,
        frame_rate_num: rate_num,
        frame_rate_den: rate_den,
        kind: SourceKind::Camera,
    };
    Ok((reader, format, info))
}

fn rgb32_type(settings: CameraSettings, constrained: bool) -> Result<IMFMediaType> {
    // SAFETY: media type construction uses static GUIDs and a valid object.
    unsafe {
        let media_type = MFCreateMediaType().map_err(mf_error)?;
        let attributes: IMFAttributes = media_type.cast().map_err(mf_error)?;
        attributes
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(mf_error)?;
        attributes
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
            .map_err(mf_error)?;
        if constrained {
            attributes
                .SetUINT64(
                    &MF_MT_FRAME_SIZE,
                    (u64::from(settings.width) << 32) | u64::from(settings.height),
                )
                .map_err(mf_error)?;
            attributes
                .SetUINT64(
                    &MF_MT_FRAME_RATE,
                    (u64::from(settings.frame_rate) << 32) | 1,
                )
                .map_err(mf_error)?;
        }
        Ok(media_type)
    }
}

fn read_frame(reader: &IMFSourceReader, format: &CaptureFormat) -> Result<Option<VideoFrame>> {
    let mut flags = 0u32;
    let mut timestamp = 0i64;
    let mut sample = None;
    // SAFETY: the out pointers are valid; the sample is released on drop.
    unsafe {
        reader
            .ReadSample(
                stream_index(),
                0,
                None,
                Some(&mut flags),
                Some(&mut timestamp),
                Some(&mut sample),
            )
            .map_err(mf_error)?;
    }
    if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
        return Ok(None);
    }
    let Some(sample) = sample else {
        return Ok(None);
    };
    // SAFETY: the sample is a valid Media Foundation sample.
    let buffer = unsafe { sample.ConvertToContiguousBuffer().map_err(mf_error)? };
    let mut data = ptr::null_mut();
    let mut _max_length = 0u32;
    let mut length = 0u32;
    // SAFETY: the out pointers are valid for the duration of the lock.
    unsafe {
        buffer
            .Lock(&mut data, Some(&mut _max_length), Some(&mut length))
            .map_err(mf_error)?;
    }
    // SAFETY: the buffer reported `length` valid bytes at `data`.
    let raw = unsafe { std::slice::from_raw_parts(data, length as usize) };
    let packed = repack_rgb32(raw, format);
    // SAFETY: paired with the successful Lock above.
    unsafe { buffer.Unlock().map_err(mf_error)? };
    let frame = packed.and_then(|data| {
        let timestamp_us = u64::try_from(timestamp).unwrap_or(0).saturating_mul(100);
        VideoFrame::new(
            format.width,
            format.height,
            PixelFormat::Rgba,
            data,
            timestamp_us,
        )
    })?;
    Ok(Some(frame))
}

/// Copy packed `BGRX` rows into the tightly packed `RGBA` layout a
/// [`VideoFrame`] expects. A negative stride means the image is bottom-up.
fn repack_rgb32(raw: &[u8], format: &CaptureFormat) -> Result<Vec<u8>> {
    let width = format.width as usize;
    let height = format.height as usize;
    let row_bytes = width * 4;
    let stride = format.stride.unsigned_abs() as usize;
    if stride < row_bytes || raw.len() < stride.saturating_mul(height) {
        return Err(VideoError::Capture(format!(
            "camera frame is {} bytes with stride {}, expected at least {}",
            raw.len(),
            format.stride,
            stride.saturating_mul(height)
        )));
    }
    let mut data = vec![0u8; row_bytes * height];
    for row in 0..height {
        let source_row = if format.stride >= 0 {
            row
        } else {
            height - 1 - row
        };
        let source_start = source_row * stride;
        for column in 0..width {
            let source = source_start + column * 4;
            let destination = row * row_bytes + column * 4;
            // RGB32 is B, G, R, X; the frame layout is R, G, B, A.
            data[destination] = raw[source + 2];
            data[destination + 1] = raw[source + 1];
            data[destination + 2] = raw[source];
            data[destination + 3] = 255;
        }
    }
    Ok(data)
}

fn stream_index() -> u32 {
    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32
}

fn mf_error(error: windows::core::Error) -> VideoError {
    VideoError::Capture(format!("media foundation: {error}"))
}

#[cfg(test)]
mod tests {
    use super::{CaptureFormat, repack_rgb32};

    #[test]
    fn packed_rgb32_is_swapped_to_rgba() {
        // Two pixels: BGRX red and BGRX green.
        let raw = [0u8, 0, 255, 0, 0, 255, 0, 0];
        let format = CaptureFormat {
            width: 2,
            height: 1,
            stride: 8,
        };
        let rgba = repack_rgb32(&raw, &format).expect("repack");
        assert_eq!(rgba, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn a_bottom_up_frame_is_flipped() {
        // One 2-pixel row of red on top and green below, stored bottom-up.
        let raw = [0u8, 255, 0, 0, 0, 0, 255, 0];
        let format = CaptureFormat {
            width: 1,
            height: 2,
            stride: -4,
        };
        let rgba = repack_rgb32(&raw, &format).expect("repack");
        assert_eq!(rgba, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn a_truncated_frame_is_refused() {
        let format = CaptureFormat {
            width: 2,
            height: 2,
            stride: 8,
        };
        assert!(repack_rgb32(&[0u8; 15], &format).is_err());
    }

    #[test]
    fn listing_cameras_does_not_panic_without_a_device() {
        // Wine and CI have no webcam; enumeration may return an empty list or
        // an environment error. Both are valid for this smoke check.
        let _ = super::list_cameras();
    }
}
