//! Wire-level identifiers and limits shared by the media crates.
//!
//! `CallId` lives here rather than in `ovvc-media` so the crypto crate can
//! bind pairwise keys to a call without depending on the media crate. The
//! size limits are wire constants for the same reason: every crate that
//! frames, encrypts or transports a media packet has to agree on them.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::ChannelId;

const CALL_ID_DOMAIN: &[u8] = b"ovvc/voice-call/v1\0";

/// A deterministic identifier for the call in a channel.
///
/// It is derived from the channel id so every member computes the same id
/// without another round trip. A channel has at most one call at a time.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CallId(pub [u8; 16]);

impl CallId {
    pub fn for_channel(channel: ChannelId) -> Self {
        let mut hasher = blake3::Hasher::new();
        hasher.update(CALL_ID_DOMAIN);
        hasher.update(&channel.0);
        let digest = hasher.finalize();
        let mut out = [0u8; 16];
        out.copy_from_slice(&digest.as_bytes()[..16]);
        Self(out)
    }

    pub fn to_hex(&self) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(32);
        for byte in self.0 {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }
}

impl fmt::Display for CallId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}

impl fmt::Debug for CallId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("CallId")
            .field(&self.to_hex())
            .finish()
    }
}

/// Largest plaintext one media frame may carry.
///
/// This is the limit an Opus encoder and the RTC transport enforce. The
/// sealed frame adds [`MEDIA_WIRE_OVERHEAD_BYTES`] on top, which is what a
/// `MediaPacket` on the libp2p path has to hold.
pub const MAX_MEDIA_PLAINTEXT_BYTES: usize = 1200;

/// Bytes the media crypto header and authentication tag add to a plaintext
/// frame: a 12-byte epoch/counter header and a 16-byte tag.
pub const MEDIA_WIRE_OVERHEAD_BYTES: usize = 28;

/// Largest payload a `MediaPacket` may carry: one sealed frame at the
/// plaintext limit.
pub const MAX_MEDIA_PACKET_BYTES: usize = MAX_MEDIA_PLAINTEXT_BYTES + MEDIA_WIRE_OVERHEAD_BYTES;

/// Largest plaintext one video access unit may carry.
///
/// A video access unit is a whole frame, far larger than an audio packet.
/// The custom packetiser fragments it into RTP packets, and the depacketiser
/// enforces this limit so a peer cannot make the daemon retain an unbounded
/// assembly.
pub const MAX_VIDEO_FRAME_BYTES: usize = 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn call_id_is_deterministic_and_hex_formatted() {
        let channel = ChannelId([3; 16]);
        let first = CallId::for_channel(channel);
        let second = CallId::for_channel(channel);
        assert_eq!(first, second);
        assert_ne!(first, CallId::for_channel(ChannelId([4; 16])));
        assert_eq!(first.to_hex().len(), 32);
        assert_eq!(first.to_string(), first.to_hex());
    }
}
