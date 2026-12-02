//! Sealing for video that has to pass through str0m's VP9 packetiser.
//!
//! str0m reads the first byte of a VP9 sample to decide whether it is a
//! keyframe, so the real header cannot be encrypted before `Writer::write`.
//! This module replaces that byte with a synthetic profile-0 header carrying
//! only the keyframe flag, seals the entire real access unit with the call's
//! pairwise media key, and reverses the process on read.
//!
//! What is exposed is one byte of frame type, which the RTP payload descriptor
//! already carries. The real VP9 header, the compressed header and every pixel
//! byte stay sealed. See `docs/video-rtp-e2ee.md` for the future custom
//! packetiser that removes even that byte.

use ovvc_core::AuthorId;
use ovvc_crypto::MediaKeyring;

use crate::error::{Result, RtcError};

/// Synthetic VP9 keyframe header byte: marker `0b10`, profile 0, keyframe.
pub const KEYFRAME_HEADER: u8 = 0x82;
/// Synthetic VP9 inter-frame header byte: marker `0b10`, profile 0, inter.
pub const INTERFRAME_HEADER: u8 = 0x86;

/// Seal one VP9 access unit for `remote`, prefixed with the synthetic header.
pub fn seal(
    keys: &MediaKeyring,
    remote: AuthorId,
    access_unit: &[u8],
    keyframe: bool,
) -> Result<Vec<u8>> {
    if access_unit.is_empty() {
        return Err(RtcError::Packet("empty video access unit".to_string()));
    }
    let ciphertext = keys
        .encrypt_for(remote, access_unit)
        .map_err(|error| RtcError::Crypto(error.to_string()))?;
    let mut sealed = Vec::with_capacity(ciphertext.len() + 1);
    sealed.push(if keyframe {
        KEYFRAME_HEADER
    } else {
        INTERFRAME_HEADER
    });
    sealed.extend_from_slice(&ciphertext);
    Ok(sealed)
}

/// Open a sample from `from`.
///
/// Returns whether the sample was a keyframe and the original access unit.
/// A sample without a valid synthetic profile-0 header, or one that fails
/// authentication, is refused rather than decoded.
pub fn open(keys: &MediaKeyring, from: AuthorId, sample: &[u8]) -> Result<(bool, Vec<u8>)> {
    let Some((header, ciphertext)) = sample.split_first() else {
        return Err(RtcError::Packet("empty video sample".to_string()));
    };
    if header >> 6 != 0b10 || header & 0x08 != 0 {
        return Err(RtcError::Packet(
            "video sample does not start with a synthetic VP9 header".to_string(),
        ));
    }
    let keyframe = header & 0x04 == 0;
    let access_unit = keys
        .decrypt_from(from, ciphertext)
        .map_err(|error| RtcError::Crypto(error.to_string()))?;
    Ok((keyframe, access_unit))
}

#[cfg(test)]
mod tests {
    use ovvc_core::{AuthorId, CallId};
    use ovvc_crypto::MediaKeyring;

    use super::{INTERFRAME_HEADER, KEYFRAME_HEADER, open, seal};

    fn pair() -> (MediaKeyring, MediaKeyring, AuthorId, AuthorId) {
        let a = AuthorId([1; 32]);
        let b = AuthorId([2; 32]);
        let call = CallId::for_channel(ovvc_core::ChannelId([7; 16]));
        let mut ring_a = MediaKeyring::generate(a, call);
        let mut ring_b = MediaKeyring::generate(b, call);
        ring_a
            .install_peer(b, ring_a.epoch(), ring_b.public_key())
            .expect("a knows b");
        ring_b
            .install_peer(a, ring_b.epoch(), ring_a.public_key())
            .expect("b knows a");
        (ring_a, ring_b, a, b)
    }

    #[test]
    fn a_sealed_keyframe_round_trips_and_keeps_the_real_header_sealed() {
        let (ring_a, ring_b, a, b) = pair();
        let access_unit = [0x82u8, 0x49, 0x83, 0x42, 0x00, 0xAA, 0xBB];
        let sample = seal(&ring_a, b, &access_unit, true).expect("seal");

        assert_eq!(sample[0], KEYFRAME_HEADER);
        assert!(
            !sample[1..].starts_with(&access_unit[..2]),
            "the real VP9 header must not appear in the sample"
        );

        let (keyframe, opened) = open(&ring_b, a, &sample).expect("open");
        assert!(keyframe);
        assert_eq!(opened, access_unit);
    }

    #[test]
    fn an_interframe_is_marked_and_round_trips() {
        let (ring_a, ring_b, a, b) = pair();
        let sample = seal(&ring_a, b, b"payload", false).expect("seal");
        assert_eq!(sample[0], INTERFRAME_HEADER);
        let (keyframe, opened) = open(&ring_b, a, &sample).expect("open");
        assert!(!keyframe);
        assert_eq!(opened, b"payload");
    }

    #[test]
    fn a_sample_without_the_synthetic_header_is_refused() {
        let (_, ring_b, a, _) = pair();
        let error = open(&ring_b, a, &[0x00, 0x01, 0x02]).expect_err("bad header");
        assert!(error.to_string().contains("synthetic VP9 header"));
        let error = open(&ring_b, a, &[]).expect_err("empty");
        assert!(error.to_string().contains("empty video sample"));
    }

    #[test]
    fn a_sealed_frame_cannot_be_opened_without_the_peer_key() {
        let (ring_a, _, _, b) = pair();
        let sample = seal(&ring_a, b, b"payload", true).expect("seal");
        let call = CallId::for_channel(ovvc_core::ChannelId([9; 16]));
        let other = MediaKeyring::generate(AuthorId([9; 32]), call);
        let error = open(&other, b, &sample).expect_err("no key");
        assert!(error.to_string().contains("no peer key"));
    }
}
