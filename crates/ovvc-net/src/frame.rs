//! Optional DEFLATE compression for sync response frames.
//!
//! Compression happens at the transport frame, never inside a signed body:
//! the receiver decompresses first and then decodes the ordinary
//! `WireResponse`. Signed bytes are untouched, so a compressed page verifies
//! exactly like an uncompressed one.
//!
//! The codec is raw DEFLATE through `flate2`'s pure-Rust backend. A sender
//! only compresses a payload that is both above [`COMPRESS_THRESHOLD`] and
//! actually smaller after compression, so a tiny `Ack` or an already-random
//! signature-heavy page is sent unchanged. The uncompressed length is carried
//! so the decoder can refuse a bomb before allocating.

use std::io::{Read, Write};

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use serde::{Deserialize, Serialize};

/// The only algorithm this build sends or accepts. New ids are additive.
pub const ALGORITHM_DEFLATE: u8 = 1;

/// Payloads below this size are not worth a wrapper and a decompression step.
pub const COMPRESS_THRESHOLD: usize = 512;

/// Hard cap on a decompressed frame. The request-response codec allows 10 MiB
/// responses, so this leaves headroom without letting a hostile frame expand
/// without bound.
pub const MAX_DECOMPRESSED_BYTES: usize = 16 * 1024 * 1024;

/// A compressed transport frame.
///
/// This is the payload shape the `Compressed` wire variants carry. It is not a
/// signed body: the bytes are the postcard encoding of the wrapped response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompressedFrame {
    /// [`ALGORITHM_DEFLATE`] today.
    pub algorithm: u8,
    /// Length of the uncompressed payload, checked after decoding.
    pub original_len: u32,
    pub payload: Vec<u8>,
}

/// Why a compressed frame was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// The algorithm id is not one this build knows.
    UnsupportedAlgorithm(u8),
    /// The declared uncompressed length is over [`MAX_DECOMPRESSED_BYTES`].
    TooLarge,
    /// The stream is not valid DEFLATE, or it ended early.
    Corrupt,
    /// The stream decoded to a different length than it declared.
    LengthMismatch,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FrameError::UnsupportedAlgorithm(algorithm) => {
                write!(f, "unsupported frame compression algorithm: {algorithm}")
            }
            FrameError::TooLarge => f.write_str("compressed frame expands past the limit"),
            FrameError::Corrupt => f.write_str("compressed frame is corrupt"),
            FrameError::LengthMismatch => {
                f.write_str("compressed frame decoded to an unexpected length")
            }
        }
    }
}

impl std::error::Error for FrameError {}

/// Compress `payload` when it is worth it.
///
/// Returns `None` for a small payload, or when the compressed bytes plus the
/// wrapper are not smaller than the input. Compression is deterministic, so a
/// byte counter over a fixed payload is stable.
pub fn compress(payload: &[u8]) -> Option<CompressedFrame> {
    if payload.len() < COMPRESS_THRESHOLD || payload.len() > MAX_DECOMPRESSED_BYTES {
        return None;
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(payload).ok()?;
    let compressed = encoder.finish().ok()?;
    // Wrapper overhead is 5 bytes (algorithm + length) plus the outer enum
    // discriminant. Require a real saving, not a one-byte win.
    if compressed.len() + 8 >= payload.len() {
        return None;
    }
    Some(CompressedFrame {
        algorithm: ALGORITHM_DEFLATE,
        original_len: u32::try_from(payload.len()).ok()?,
        payload: compressed,
    })
}

/// Decompress a frame, refusing an unknown algorithm, an oversized declared
/// length, a corrupt stream and a stream that does not match its declared
/// length.
pub fn decompress(frame: &CompressedFrame) -> Result<Vec<u8>, FrameError> {
    if frame.algorithm != ALGORITHM_DEFLATE {
        return Err(FrameError::UnsupportedAlgorithm(frame.algorithm));
    }
    let declared = frame.original_len as usize;
    if declared > MAX_DECOMPRESSED_BYTES {
        return Err(FrameError::TooLarge);
    }
    let mut decoder = ZlibDecoder::new(frame.payload.as_slice());
    let mut out = Vec::with_capacity(declared.min(64 * 1024));
    // Take one byte more than declared: a stream that would expand further is
    // refused rather than read to its natural (possibly huge) end.
    let read = decoder
        .by_ref()
        .take(declared as u64 + 1)
        .read_to_end(&mut out)
        .map_err(|_| FrameError::Corrupt)?;
    if read != declared {
        return Err(FrameError::LengthMismatch);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repetitive_page_round_trips_byte_identically() {
        let payload = b"channel message ".repeat(400);
        let frame = compress(&payload).expect("a repetitive page compresses");
        assert!(frame.payload.len() < payload.len());
        assert_eq!(decompress(&frame).expect("decompress"), payload);
    }

    #[test]
    fn a_small_payload_is_sent_uncompressed() {
        assert!(compress(b"ack").is_none());
    }

    #[test]
    fn a_corrupt_frame_is_refused_not_a_panic() {
        let payload = b"x".repeat(4_096);
        let mut frame = compress(&payload).expect("compresses");
        // Flip a byte in the deflate stream.
        let middle = frame.payload.len() / 2;
        frame.payload[middle] ^= 0xff;
        assert!(
            decompress(&frame).is_err(),
            "a corrupt stream must be refused, whatever its specific error"
        );

        // Truncation is corruption too.
        let mut frame = compress(&payload).expect("compresses");
        frame.payload.truncate(frame.payload.len() / 2);
        assert!(decompress(&frame).is_err());

        // The length field is checked, not trusted.
        let mut frame = compress(&payload).expect("compresses");
        frame.original_len += 1;
        assert!(matches!(
            decompress(&frame),
            Err(FrameError::LengthMismatch)
        ));
    }

    #[test]
    fn an_unknown_algorithm_and_a_bomb_are_refused() {
        let frame = CompressedFrame {
            algorithm: 99,
            original_len: 1,
            payload: Vec::new(),
        };
        assert_eq!(
            decompress(&frame),
            Err(FrameError::UnsupportedAlgorithm(99))
        );

        let frame = CompressedFrame {
            algorithm: ALGORITHM_DEFLATE,
            original_len: u32::MAX,
            payload: Vec::new(),
        };
        assert_eq!(decompress(&frame), Err(FrameError::TooLarge));
    }

    #[test]
    fn compression_is_deterministic() {
        let payload = b"ovvc low bandwidth deterministic frame ".repeat(50);
        assert_eq!(compress(&payload), compress(&payload));
    }
}
