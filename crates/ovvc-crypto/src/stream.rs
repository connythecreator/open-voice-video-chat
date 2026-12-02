//! Per-packet AEAD for a packetised media stream.
//!
//! Unlike [`crate::MediaCipher`], which seals whole frames under one counter
//! sequence, this seals each RTP packet independently. The nonce is the
//! stream's SSRC followed by a 64-bit packet counter, so two streams never
//! share a nonce and a reordered packet can be opened on its own.
//!
//! The caller owns the replay window: a packet must be authenticated before
//! its counter is accepted. [`PacketReplay`] pairs the two operations.

use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};

use crate::error::{CryptoError, Result};
use crate::replay::ReplayWindow;

/// Length of the key a per-stream sealer is built from.
pub const STREAM_KEY_BYTES: usize = 32;
/// Length of the nonce: 4-byte SSRC followed by an 8-byte packet counter.
pub const STREAM_NONCE_BYTES: usize = 12;
/// Authentication tag appended to each sealed packet.
pub const STREAM_TAG_BYTES: usize = 16;

/// Seals and opens individual packets of one stream.
pub struct StreamSealer {
    cipher: ChaCha20Poly1305,
}

impl StreamSealer {
    /// Build a sealer from a 32-byte stream key.
    pub fn new(key: [u8; STREAM_KEY_BYTES]) -> Self {
        let key = Key::from(key);
        Self {
            cipher: ChaCha20Poly1305::new(&key),
        }
    }

    fn nonce(ssrc: u32, counter: u64) -> [u8; STREAM_NONCE_BYTES] {
        let mut nonce = [0u8; STREAM_NONCE_BYTES];
        nonce[..4].copy_from_slice(&ssrc.to_be_bytes());
        nonce[4..].copy_from_slice(&counter.to_be_bytes());
        nonce
    }

    /// Seal one packet payload.
    pub fn seal(&self, ssrc: u32, counter: u64, plaintext: &[u8]) -> Result<Vec<u8>> {
        let nonce = Nonce::from(Self::nonce(ssrc, counter));
        self.cipher
            .encrypt(&nonce, plaintext)
            .map_err(|_| CryptoError::Decrypt)
    }

    /// Open one packet payload. Does not enforce replay; pair with
    /// [`PacketReplay`] on the receive path.
    pub fn open(&self, ssrc: u32, counter: u64, payload: &[u8]) -> Result<Vec<u8>> {
        let nonce = Nonce::from(Self::nonce(ssrc, counter));
        self.cipher
            .decrypt(&nonce, payload)
            .map_err(|_| CryptoError::Decrypt)
    }
}

/// A replay window for one stream's packet counters.
///
/// The counter is extended at the transport layer, so this sees a monotonic
/// 64-bit value rather than a wrapping 16-bit RTP sequence.
#[derive(Debug, Default)]
pub struct PacketReplay {
    window: ReplayWindow,
}

impl PacketReplay {
    pub fn new() -> Self {
        Self::default()
    }

    /// Authenticate and open one packet, accepting its counter only if the
    /// tag verifies.
    pub fn open(
        &mut self,
        sealer: &StreamSealer,
        ssrc: u32,
        counter: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>> {
        if !self.window.is_acceptable(counter) {
            return Err(CryptoError::Replay);
        }
        let plaintext = sealer.open(ssrc, counter, payload)?;
        self.window.accept(counter);
        Ok(plaintext)
    }

    /// Forget the accepted counters.
    pub fn reset(&mut self) {
        self.window.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::{PacketReplay, STREAM_KEY_BYTES, StreamSealer};
    use crate::CryptoError;

    fn sealer() -> StreamSealer {
        StreamSealer::new([7u8; STREAM_KEY_BYTES])
    }

    #[test]
    fn a_packet_round_trips_with_its_stream_and_counter() {
        let sealer = sealer();
        let sealed = sealer.seal(9, 41, b"video packet").expect("seal");
        assert_eq!(sealer.open(9, 41, &sealed).expect("open"), b"video packet");
        assert!(
            sealer.open(9, 42, &sealed).is_err(),
            "a different counter must not open the packet"
        );
        assert!(
            sealer.open(10, 41, &sealed).is_err(),
            "a different stream must not open the packet"
        );
    }

    #[test]
    fn two_streams_never_share_a_nonce() {
        let sealer = sealer();
        let first = sealer.seal(1, 5, b"same").expect("seal");
        let second = sealer.seal(2, 5, b"same").expect("seal");
        assert_ne!(first, second);
        assert_eq!(sealer.open(1, 5, &first).expect("open"), b"same");
        assert_eq!(sealer.open(2, 5, &second).expect("open"), b"same");
    }

    #[test]
    fn a_tampered_packet_is_refused() {
        let sealer = sealer();
        let mut sealed = sealer.seal(1, 1, b"tamper me").expect("seal");
        sealed[0] ^= 0xFF;
        assert!(sealer.open(1, 1, &sealed).is_err());
    }

    #[test]
    fn a_replayed_packet_is_refused_without_burning_a_forged_one() {
        let sealer = sealer();
        let sealed = sealer.seal(1, 10, b"one").expect("seal");
        let mut replay = PacketReplay::new();
        assert_eq!(replay.open(&sealer, 1, 10, &sealed).expect("first"), b"one");
        assert!(matches!(
            replay.open(&sealer, 1, 10, &sealed),
            Err(CryptoError::Replay)
        ));

        let mut forged = sealer.seal(1, 11, b"two").expect("seal");
        forged[0] ^= 0xFF;
        assert!(
            replay.open(&sealer, 1, 11, &forged).is_err(),
            "a forged packet must not authenticate"
        );
        let authentic = sealer.seal(1, 11, b"two").expect("seal");
        assert_eq!(
            replay.open(&sealer, 1, 11, &authentic).expect("retry"),
            b"two",
            "a failed authentication must not accept the counter"
        );
    }
}
