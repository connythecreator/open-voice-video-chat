//! Sealing for video that has to pass through str0m's VP9 packetiser.
//!
//! str0m reads the first byte of a VP9 sample to decide whether it is a
//! keyframe, so the real header cannot be encrypted before `Writer::write`.
//! This module replaces that byte with a synthetic profile-0 header carrying
//! only the keyframe flag, and seals a small frame envelope plus the entire
//! real access unit with the call's pairwise media key.
//!
//! The envelope travels inside the sealed plaintext, so the origin author,
//! capture source, dimensions and capture timestamp are authenticated and
//! private. A star hub can forward a leaf's frame without losing who made it.
//!
//! What is exposed is one byte of frame type, which the RTP payload descriptor
//! already carries. See `docs/video-rtp-e2ee.md` for the future custom
//! packetiser that removes even that byte.

use ovvc_core::AuthorId;
use ovvc_crypto::{CryptoError, MediaKeyring};

/// Synthetic VP9 keyframe header byte: marker `0b10`, profile 0, keyframe.
pub const KEYFRAME_HEADER: u8 = 0x82;
/// Synthetic VP9 inter-frame header byte: marker `0b10`, profile 0, inter.
pub const INTERFRAME_HEADER: u8 = 0x86;

/// Which capture produced a video frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoSource {
    Camera,
    Screen,
}

impl VideoSource {
    fn wire(self) -> u8 {
        match self {
            Self::Camera => 0,
            Self::Screen => 1,
        }
    }

    fn from_wire(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Camera),
            1 => Some(Self::Screen),
            _ => None,
        }
    }
}

/// The authenticated metadata carried beside one sealed access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameMeta {
    /// The author who captured the frame, kept across hub forwarding.
    pub author: AuthorId,
    pub source: VideoSource,
    pub timestamp_ms: u64,
    pub width: u32,
    pub height: u32,
    pub keyframe: bool,
}

/// author (32) + source (1) + timestamp (8) + width (4) + height (4) + key (1).
pub const META_LEN: usize = 32 + 1 + 8 + 4 + 4 + 1;

fn encode_meta(meta: &VideoFrameMeta) -> [u8; META_LEN] {
    let mut bytes = [0u8; META_LEN];
    bytes[0..32].copy_from_slice(meta.author.as_bytes());
    bytes[32] = meta.source.wire();
    bytes[33..41].copy_from_slice(&meta.timestamp_ms.to_le_bytes());
    bytes[41..45].copy_from_slice(&meta.width.to_le_bytes());
    bytes[45..49].copy_from_slice(&meta.height.to_le_bytes());
    bytes[49] = u8::from(meta.keyframe);
    bytes
}

fn decode_meta(bytes: &[u8]) -> Option<VideoFrameMeta> {
    if bytes.len() < META_LEN {
        return None;
    }
    let mut author = [0u8; 32];
    author.copy_from_slice(&bytes[0..32]);
    let source = VideoSource::from_wire(bytes[32])?;
    let timestamp_ms = u64::from_le_bytes(bytes[33..41].try_into().ok()?);
    let width = u32::from_le_bytes(bytes[41..45].try_into().ok()?);
    let height = u32::from_le_bytes(bytes[45..49].try_into().ok()?);
    let keyframe = match bytes[49] {
        0 => false,
        1 => true,
        _ => return None,
    };
    Some(VideoFrameMeta {
        author: AuthorId(author),
        source,
        timestamp_ms,
        width,
        height,
        keyframe,
    })
}

/// Seal one access unit with its envelope for `remote`.
pub fn seal(
    keys: &MediaKeyring,
    remote: AuthorId,
    meta: &VideoFrameMeta,
    access_unit: &[u8],
) -> Result<Vec<u8>, CryptoError> {
    let mut plaintext = Vec::with_capacity(META_LEN + access_unit.len());
    plaintext.extend_from_slice(&encode_meta(meta));
    plaintext.extend_from_slice(access_unit);
    let ciphertext = keys.encrypt_video_for(remote, &plaintext)?;
    let mut sealed = Vec::with_capacity(ciphertext.len() + 1);
    sealed.push(if meta.keyframe {
        KEYFRAME_HEADER
    } else {
        INTERFRAME_HEADER
    });
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// Open a sample from `from`.
///
/// Returns `None` when the sample does not start with a synthetic profile-0
/// header or does not carry a valid envelope, so the caller can drop it
/// without treating it as a decryption failure.
pub fn open(
    keys: &MediaKeyring,
    from: AuthorId,
    sample: &[u8],
) -> Result<Option<(VideoFrameMeta, Vec<u8>)>, CryptoError> {
    let Some((header, ciphertext)) = sample.split_first() else {
        return Ok(None);
    };
    if header >> 6 != 0b10 || header & 0x08 != 0 {
        return Ok(None);
    }
    let plaintext = keys.decrypt_video_from(from, ciphertext)?;
    let Some(meta) = decode_meta(&plaintext) else {
        return Ok(None);
    };
    let access_unit = plaintext[META_LEN..].to_vec();
    Ok(Some((meta, access_unit)))
}

#[cfg(test)]
mod tests {
    use ovvc_core::{AuthorId, CallId};
    use ovvc_crypto::MediaKeyring;

    use super::{INTERFRAME_HEADER, KEYFRAME_HEADER, VideoFrameMeta, VideoSource, open, seal};

    fn pair() -> (MediaKeyring, MediaKeyring, AuthorId, AuthorId) {
        let a = AuthorId([1; 32]);
        let b = AuthorId([2; 32]);
        let call = CallId::for_channel(ovvc_core::ChannelId([7; 16]));
        let mut ring_a = MediaKeyring::generate(a, call);
        let mut ring_b = MediaKeyring::generate(b, call);
        let a_key = ring_a.encapsulation_key().to_vec();
        let b_key = ring_b.encapsulation_key().to_vec();
        let epoch = ring_a.epoch();
        ring_a
            .install_peer_key(b, epoch, &b_key)
            .expect("a knows b");
        ring_b
            .install_peer_key(a, epoch, &a_key)
            .expect("b knows a");
        let ciphertext = ring_a.encapsulate_for(b, epoch).expect("a encapsulates");
        let b_tag = ring_b
            .install_ciphertext(a, epoch, &ciphertext)
            .expect("b decapsulates");
        let a_tag = ring_a.confirmation_tag(b, epoch).expect("a tag");
        ring_b
            .verify_confirmation(a, epoch, a_tag)
            .expect("b confirms");
        ring_a
            .verify_confirmation(b, epoch, b_tag)
            .expect("a confirms");
        (ring_a, ring_b, a, b)
    }

    fn meta(author: AuthorId, keyframe: bool) -> VideoFrameMeta {
        VideoFrameMeta {
            author,
            source: VideoSource::Camera,
            timestamp_ms: 1_700_000_000_123,
            width: 640,
            height: 480,
            keyframe,
        }
    }

    #[test]
    fn a_sealed_keyframe_round_trips_with_its_envelope() {
        let (ring_a, ring_b, a, b) = pair();
        let access_unit = [0x82u8, 0x49, 0x83, 0x42, 0x00, 0xAA, 0xBB];
        let packet_meta = meta(a, true);
        let sample = seal(&ring_a, b, &packet_meta, &access_unit).expect("seal");

        assert_eq!(sample[0], KEYFRAME_HEADER);
        assert!(
            !sample[1..].starts_with(&access_unit[..2]),
            "the real header and the envelope must not appear in the sample"
        );

        let (opened_meta, opened) = open(&ring_b, a, &sample)
            .expect("crypto")
            .expect("synthetic header");
        assert_eq!(opened_meta, packet_meta);
        assert_eq!(opened, access_unit);
    }

    #[test]
    fn an_interframe_is_marked_and_keeps_the_origin() {
        let (ring_a, ring_b, a, b) = pair();
        let origin = AuthorId([5; 32]);
        let packet_meta = meta(origin, false);
        let sample = seal(&ring_a, b, &packet_meta, b"payload").expect("seal");
        assert_eq!(sample[0], INTERFRAME_HEADER);
        let (opened_meta, opened) = open(&ring_b, a, &sample)
            .expect("crypto")
            .expect("synthetic header");
        assert!(!opened_meta.keyframe);
        assert_eq!(opened_meta.author, origin);
        assert_eq!(opened, b"payload");
    }

    #[test]
    fn a_sample_without_the_synthetic_header_is_refused() {
        let (_, ring_b, a, _) = pair();
        assert!(
            open(&ring_b, a, &[0x00, 0x01, 0x02])
                .expect("crypto")
                .is_none()
        );
        assert!(open(&ring_b, a, &[]).expect("crypto").is_none());
    }

    #[test]
    fn a_sealed_frame_cannot_be_opened_without_the_peer_key() {
        let (ring_a, _, _, b) = pair();
        let sample = seal(&ring_a, b, &meta(b, true), b"payload").expect("seal");
        let call = CallId::for_channel(ovvc_core::ChannelId([9; 16]));
        let other = MediaKeyring::generate(AuthorId([9; 32]), call);
        let error = open(&other, b, &sample).expect_err("no key");
        assert!(error.to_string().contains("no peer key"));
    }
}
