//! The native Windows screen grabber.
//!
//! GDI `BitBlt` reads the virtual desktop into a 32-bit top-down DIB, then a
//! box filter converts and scales the `BGRX` rows into the packed `RGBA` frame
//! the video pipeline expects. No external program is involved, so screen
//! share works without an FFmpeg installation. The FFmpeg `gdigrab` source
//! remains selectable with `OVVC_SCREEN_CAPTURE=ffmpeg`.
//!
//! Capture runs on one thread with a small bounded channel: a slow consumer
//! drops frames instead of blocking the desktop, and the owning
//! [`GdiScreenSource`] stops the thread on drop or through its
//! [`ScreenStopper`].

use std::ffi::c_void;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap,
    CreateCompatibleDC, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, GetDIBits, HGDIOBJ,
    ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::error::{MAX_VIDEO_FRAME_BYTES, Result, VideoError};
use crate::frame::{PixelFormat, VideoFrame};
use crate::screen::{ScreenSettings, ScreenStopper, display_size, fit_within, join_bounded};
use crate::source::{SourceInfo, SourceKind, VideoSource};

pub(crate) struct GdiScreenSource {
    frames: Receiver<Result<VideoFrame>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    info: SourceInfo,
}

impl GdiScreenSource {
    pub(crate) fn open(settings: &ScreenSettings) -> Result<Self> {
        settings.validate()?;
        let (source_w, source_h) = display_size().unwrap_or((settings.width, settings.height));
        let (width, height) = fit_within(source_w, source_h, settings.width, settings.height);
        let source_bytes = (source_w as usize)
            .checked_mul(source_h as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or(VideoError::FrameTooLarge)?;
        if source_bytes > MAX_VIDEO_FRAME_BYTES {
            return Err(VideoError::FrameTooLarge);
        }
        let info = SourceInfo {
            width,
            height,
            format: PixelFormat::Rgba,
            frame_rate_num: settings.frame_rate_num,
            frame_rate_den: settings.frame_rate_den,
            kind: SourceKind::Screen,
        };
        let (sender, frames) = sync_channel(2);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_settings = settings.clone();
        let thread_stop = Arc::clone(&stop);
        let thread = thread::Builder::new()
            .name("ovvc-screen-capture".to_string())
            .spawn(move || {
                capture_loop(
                    &thread_settings,
                    source_w,
                    source_h,
                    width,
                    height,
                    sender,
                    thread_stop,
                )
            })
            .map_err(|error| {
                VideoError::Capture(format!(
                    "could not start the screen capture thread: {error}"
                ))
            })?;
        Ok(Self {
            frames,
            stop,
            thread: Some(thread),
            info,
        })
    }

    pub(crate) fn stopper(&self) -> ScreenStopper {
        ScreenStopper::from_flag(Arc::clone(&self.stop))
    }
}

impl VideoSource for GdiScreenSource {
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

impl Drop for GdiScreenSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            join_bounded(thread);
        }
    }
}

fn capture_loop(
    settings: &ScreenSettings,
    source_w: u32,
    source_h: u32,
    width: u32,
    height: u32,
    sender: SyncSender<Result<VideoFrame>>,
    stop: Arc<AtomicBool>,
) {
    // SAFETY: a zero-handle screen DC is the whole virtual desktop.
    let (origin_x, origin_y) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    };
    let src_w = source_w.max(2) as i32;
    let src_h = source_h.max(2) as i32;
    let mut bgra = vec![0u8; source_w.max(2) as usize * source_h.max(2) as usize * 4];
    let interval = Duration::from_micros(
        (u64::from(settings.frame_rate_den) * 1_000_000) / u64::from(settings.frame_rate_num),
    );

    // SAFETY: every GDI handle created here is released at the bottom of this
    // function; the out-pointers are valid for the calls that use them.
    unsafe {
        let screen = GetDC(None);
        if screen.0.is_null() {
            let _ = sender.try_send(Err(VideoError::Capture(
                "GDI could not open the desktop device context".to_string(),
            )));
            return;
        }
        let memory = CreateCompatibleDC(Some(screen));
        if memory.0.is_null() {
            let _ = ReleaseDC(None, screen);
            let _ = sender.try_send(Err(VideoError::Capture(
                "GDI could not create the capture device context".to_string(),
            )));
            return;
        }
        let bitmap = CreateCompatibleBitmap(screen, src_w, src_h);
        if bitmap.0.is_null() {
            let _ = DeleteDC(memory);
            let _ = ReleaseDC(None, screen);
            let _ = sender.try_send(Err(VideoError::Capture(
                "GDI could not create the capture bitmap".to_string(),
            )));
            return;
        }
        let previous = SelectObject(memory, HGDIOBJ(bitmap.0));

        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: src_w,
            biHeight: -src_h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let rop = windows::Win32::Graphics::Gdi::ROP_CODE(SRCCOPY.0 | CAPTUREBLT.0);
        let started = Instant::now();
        let mut next = started;
        while !stop.load(Ordering::Relaxed) {
            match BitBlt(
                memory,
                0,
                0,
                src_w,
                src_h,
                Some(screen),
                origin_x,
                origin_y,
                rop,
            ) {
                Ok(()) => {}
                Err(error) => {
                    let _ = sender.try_send(Err(VideoError::Capture(format!(
                        "GDI BitBlt failed: {error}"
                    ))));
                    break;
                }
            }
            let lines = GetDIBits(
                memory,
                bitmap,
                0,
                src_h as u32,
                Some(bgra.as_mut_ptr() as *mut c_void),
                &mut info,
                DIB_RGB_COLORS,
            );
            if lines == 0 {
                let _ = sender.try_send(Err(VideoError::Capture(
                    "GDI could not copy the desktop pixels".to_string(),
                )));
                break;
            }
            let rgba = scale_bgra_to_rgba(&bgra, src_w as u32, src_h as u32, width, height);
            let timestamp_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(0);
            match VideoFrame::new(width, height, PixelFormat::Rgba, rgba, timestamp_us) {
                Ok(frame) => match sender.try_send(Ok(frame)) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {}
                    Err(TrySendError::Disconnected(_)) => break,
                },
                Err(error) => {
                    let _ = sender.try_send(Err(error));
                    break;
                }
            }
            next += interval;
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
            } else {
                next = now;
            }
        }

        SelectObject(memory, previous);
        let _ = DeleteObject(HGDIOBJ(bitmap.0));
        let _ = DeleteDC(memory);
        let _ = ReleaseDC(None, screen);
    }
}

/// Convert and box-filter `BGRX` desktop rows into packed `RGBA`.
///
/// The source and destination may have the same size; the same-size path is a
/// plain channel swap. A downscale averages the source box under each
/// destination pixel, which keeps shared text readable without a resampler
/// dependency.
fn scale_bgra_to_rgba(source: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let src_w = src_w.max(1) as usize;
    let src_h = src_h.max(1) as usize;
    let dst_w = dst_w.max(1) as usize;
    let dst_h = dst_h.max(1) as usize;
    let mut out = vec![0u8; dst_w * dst_h * 4];
    if source.len() < src_w * src_h * 4 {
        return out;
    }
    if src_w == dst_w && src_h == dst_h {
        for (pixel, output) in source.chunks_exact(4).zip(out.chunks_exact_mut(4)) {
            output[0] = pixel[2];
            output[1] = pixel[1];
            output[2] = pixel[0];
            output[3] = 255;
        }
        return out;
    }
    for dy in 0..dst_h {
        let y0 = dy * src_h / dst_h;
        let y1 = (((dy + 1) * src_h / dst_h).max(y0 + 1)).min(src_h);
        for dx in 0..dst_w {
            let x0 = dx * src_w / dst_w;
            let x1 = (((dx + 1) * src_w / dst_w).max(x0 + 1)).min(src_w);
            let mut red = 0u64;
            let mut green = 0u64;
            let mut blue = 0u64;
            let mut count = 0u64;
            for y in y0..y1 {
                let row = y * src_w;
                for x in x0..x1 {
                    let index = (row + x) * 4;
                    blue += u64::from(source[index]);
                    green += u64::from(source[index + 1]);
                    red += u64::from(source[index + 2]);
                    count += 1;
                }
            }
            let count = count.max(1);
            let index = (dy * dst_w + dx) * 4;
            out[index] = (red / count) as u8;
            out[index + 1] = (green / count) as u8;
            out[index + 2] = (blue / count) as u8;
            out[index + 3] = 255;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{GdiScreenSource, scale_bgra_to_rgba};
    use crate::ScreenSettings;
    use crate::frame::PixelFormat;
    use crate::source::VideoSource;

    #[test]
    fn same_size_pixels_are_swapped_to_rgba() {
        let source = [0u8, 0, 255, 0, 0, 255, 0, 0];
        let rgba = scale_bgra_to_rgba(&source, 2, 1, 2, 1);
        assert_eq!(rgba, vec![255, 0, 0, 255, 0, 255, 0, 255]);
    }

    #[test]
    fn a_downscale_averages_the_source_box() {
        // Four 1x1 source pixels: red, green, blue, white.
        let source = [
            0u8, 0, 255, 0, // BGRX red
            0, 255, 0, 0, // BGRX green
            255, 0, 0, 0, // BGRX blue
            255, 255, 255, 0, // BGRX white
        ];
        let rgba = scale_bgra_to_rgba(&source, 2, 2, 1, 1);
        assert_eq!(rgba, vec![127, 127, 127, 255]);
    }

    #[test]
    fn a_gdi_capture_produces_a_frame_when_requested() {
        if std::env::var_os("OVVC_TEST_SCREEN").is_none() {
            return;
        }
        let settings = ScreenSettings {
            width: 320,
            height: 240,
            frame_rate_num: 5,
            frame_rate_den: 1,
            ..ScreenSettings::default()
        };
        let mut source = GdiScreenSource::open(&settings).expect("open the GDI source");
        let frame = source
            .next_frame()
            .expect("capture a frame")
            .expect("a captured frame");
        assert_eq!(frame.format, PixelFormat::Rgba);
        assert!(frame.width > 0 && frame.height > 0);
        assert_eq!(
            frame.data.len(),
            frame.width as usize * frame.height as usize * 4
        );
    }
}
