//! Frame formats, validation and conversion to I420.

use serde::{Deserialize, Serialize};

use crate::error::{MAX_VIDEO_FRAME_BYTES, Result, VideoError};

/// The largest width or height the pipeline accepts.
pub const MAX_VIDEO_DIMENSION: u32 = 8192;

/// The pixel layout of one frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    /// Planar YUV 4:2:0, the encoder input.
    I420,
    /// Y plane followed by interleaved UV, the common camera layout.
    Nv12,
    /// Packed YUV 4:2:2 in `Y0 U Y1 V` order, the common USB camera layout.
    Yuyv,
    /// Packed 8-bit RGBA, used by synthetic and screenshot sources.
    Rgba,
}

impl PixelFormat {
    /// The exact byte length of one frame, or `None` on overflow.
    pub const fn frame_len(self, width: u32, height: u32) -> Option<usize> {
        let pixels = match (width as usize).checked_mul(height as usize) {
            Some(pixels) => pixels,
            None => return None,
        };
        match self {
            Self::I420 | Self::Nv12 => match pixels.checked_mul(3) {
                Some(bytes) => Some(bytes / 2),
                None => None,
            },
            Self::Yuyv => pixels.checked_mul(2),
            Self::Rgba => pixels.checked_mul(4),
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::I420 => "I420",
            Self::Nv12 => "NV12",
            Self::Yuyv => "YUYV",
            Self::Rgba => "RGBA",
        }
    }
}

/// One validated video frame in its capture format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    /// Packed pixels, exactly [`PixelFormat::frame_len`] bytes.
    pub data: Vec<u8>,
    /// Capture time in microseconds. The source owns the clock.
    pub timestamp_us: u64,
}

impl VideoFrame {
    pub fn new(
        width: u32,
        height: u32,
        format: PixelFormat,
        data: Vec<u8>,
        timestamp_us: u64,
    ) -> Result<Self> {
        if width == 0 || height == 0 || width > MAX_VIDEO_DIMENSION || height > MAX_VIDEO_DIMENSION
        {
            return Err(VideoError::InvalidDimensions { width, height });
        }
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(VideoError::OddDimensions { width, height });
        }
        let expected = format
            .frame_len(width, height)
            .ok_or(VideoError::InvalidDimensions { width, height })?;
        if data.len() != expected {
            return Err(VideoError::FrameLength {
                format: format.name(),
                width,
                height,
                expected,
                got: data.len(),
            });
        }
        if data.len() > MAX_VIDEO_FRAME_BYTES {
            return Err(VideoError::FrameTooLarge);
        }
        Ok(Self {
            width,
            height,
            format,
            data,
            timestamp_us,
        })
    }

    /// The Y, U and V plane lengths of the equivalent I420 frame.
    pub fn plane_lengths(&self) -> (usize, usize, usize) {
        let luma = (self.width as usize) * (self.height as usize);
        let chroma = luma / 4;
        (luma, chroma, chroma)
    }

    /// Convert to I420, the encoder input. An I420 frame is returned as is.
    pub fn to_i420(&self) -> Result<Self> {
        if self.format == PixelFormat::I420 {
            return Ok(self.clone());
        }
        let (luma, chroma, _) = self.plane_lengths();
        let mut data = vec![0u8; luma + 2 * chroma];
        match self.format {
            PixelFormat::I420 => unreachable!("handled above"),
            PixelFormat::Nv12 => self.nv12_to_i420(luma, chroma, &mut data),
            PixelFormat::Yuyv => self.yuyv_to_i420(luma, chroma, &mut data),
            PixelFormat::Rgba => self.rgba_to_i420(luma, chroma, &mut data),
        }
        Ok(Self {
            format: PixelFormat::I420,
            data,
            ..self.clone()
        })
    }

    fn nv12_to_i420(&self, luma: usize, chroma: usize, out: &mut [u8]) {
        out[..luma].copy_from_slice(&self.data[..luma]);
        let uv = &self.data[luma..];
        for index in 0..chroma {
            out[luma + index] = uv[index * 2];
            out[luma + chroma + index] = uv[index * 2 + 1];
        }
    }

    fn yuyv_to_i420(&self, luma: usize, chroma: usize, out: &mut [u8]) {
        let width = self.width as usize;
        let height = self.height as usize;
        let stride = width * 2;
        for row in 0..height {
            for column in 0..width {
                out[row * width + column] = self.data[row * stride + column * 2];
            }
        }
        let chroma_width = width / 2;
        for row in 0..height / 2 {
            let top = row * 2 * stride;
            let bottom = top + stride;
            for column in 0..chroma_width {
                let top_index = top + column * 4;
                let bottom_index = bottom + column * 4;
                let u = (u16::from(self.data[top_index + 1])
                    + u16::from(self.data[bottom_index + 1]))
                    / 2;
                let v = (u16::from(self.data[top_index + 3])
                    + u16::from(self.data[bottom_index + 3]))
                    / 2;
                let index = row * chroma_width + column;
                out[luma + index] = u as u8;
                out[luma + chroma + index] = v as u8;
            }
        }
    }

    fn rgba_to_i420(&self, luma: usize, chroma: usize, out: &mut [u8]) {
        let width = self.width as usize;
        let height = self.height as usize;
        for index in 0..luma {
            let pixel = &self.data[index * 4..index * 4 + 3];
            let y = (77 * i32::from(pixel[0])
                + 150 * i32::from(pixel[1])
                + 29 * i32::from(pixel[2])
                + 128)
                >> 8;
            out[index] = y.clamp(0, 255) as u8;
        }
        let chroma_width = width / 2;
        for row in 0..height / 2 {
            for column in 0..chroma_width {
                let mut red = 0i32;
                let mut green = 0i32;
                let mut blue = 0i32;
                for dy in 0..2 {
                    for dx in 0..2 {
                        let pixel = ((row * 2 + dy) * width + column * 2 + dx) * 4;
                        red += i32::from(self.data[pixel]);
                        green += i32::from(self.data[pixel + 1]);
                        blue += i32::from(self.data[pixel + 2]);
                    }
                }
                let red = red / 4;
                let green = green / 4;
                let blue = blue / 4;
                let u = ((-43 * red - 85 * green + 128 * blue) / 256 + 128).clamp(0, 255);
                let v = ((128 * red - 107 * green - 21 * blue) / 256 + 128).clamp(0, 255);
                let index = row * chroma_width + column;
                out[luma + index] = u as u8;
                out[luma + chroma + index] = v as u8;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PixelFormat, VideoFrame};

    fn frame(width: u32, height: u32, format: PixelFormat, data: Vec<u8>) -> VideoFrame {
        VideoFrame::new(width, height, format, data, 0).expect("valid frame")
    }

    #[test]
    fn an_i420_frame_reports_its_planes() {
        let frame = frame(4, 2, PixelFormat::I420, vec![0u8; 4 * 2 * 3 / 2]);
        assert_eq!(frame.plane_lengths(), (8, 2, 2));
    }

    #[test]
    fn odd_dimensions_are_rejected() {
        assert!(VideoFrame::new(3, 2, PixelFormat::I420, vec![0u8; 9], 0).is_err());
        assert!(VideoFrame::new(2, 3, PixelFormat::I420, vec![0u8; 9], 0).is_err());
    }

    #[test]
    fn a_wrong_frame_length_is_rejected() {
        assert!(VideoFrame::new(2, 2, PixelFormat::I420, vec![0u8; 5], 0).is_err());
        assert!(VideoFrame::new(2, 2, PixelFormat::Rgba, vec![0u8; 15], 0).is_err());
    }

    #[test]
    fn a_frame_keeps_its_timestamp() {
        let frame = VideoFrame::new(2, 2, PixelFormat::I420, vec![0u8; 6], 1234).expect("frame");
        assert_eq!(frame.timestamp_us, 1234);
    }

    #[test]
    fn nv12_is_converted_to_i420() {
        let source = frame(2, 2, PixelFormat::Nv12, vec![1, 2, 3, 4, 10, 20]);
        let converted = source.to_i420().expect("convert");
        assert_eq!(converted.format, PixelFormat::I420);
        assert_eq!(converted.data, vec![1, 2, 3, 4, 10, 20]);
    }

    #[test]
    fn yuyv_is_converted_to_i420_with_averaged_chroma() {
        // Two rows of two pixels: Y0 U Y1 V.
        let source = frame(
            2,
            2,
            PixelFormat::Yuyv,
            vec![10, 20, 30, 40, 50, 60, 70, 80],
        );
        let converted = source.to_i420().expect("convert");
        assert_eq!(
            converted.data,
            vec![10, 30, 50, 70, 40, 60],
            "luma is copied and chroma averages the two rows"
        );
    }

    #[test]
    fn white_rgba_is_neutral_chroma() {
        let source = frame(2, 2, PixelFormat::Rgba, vec![255; 2 * 2 * 4]);
        let converted = source.to_i420().expect("convert");
        assert_eq!(converted.data[0], 255);
        assert!((i32::from(converted.data[4]) - 128).abs() <= 1);
        assert!((i32::from(converted.data[5]) - 128).abs() <= 1);
    }

    #[test]
    fn red_rgba_has_the_expected_luma_and_chroma() {
        let mut source = Vec::new();
        for _ in 0..4 {
            source.extend_from_slice(&[255, 0, 0, 255]);
        }
        let converted = frame(2, 2, PixelFormat::Rgba, source)
            .to_i420()
            .expect("convert");
        assert!((i32::from(converted.data[0]) - 76).abs() <= 2);
        assert!(converted.data[4] < 128, "red has U below neutral");
        assert!(converted.data[5] > 128, "red has V above neutral");
    }
}
