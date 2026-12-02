//! The per-call keyring and its per-peer ciphers.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use ovvc_core::{AuthorId, CallId};
use rand::rngs::OsRng;
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroize;

use crate::cipher::MediaCipher;
use crate::error::{CryptoError, Result};
use crate::keys::{MediaKeypair, derive_pairwise};

/// One peer's cipher state.
struct PeerCipher {
    epoch: u32,
    /// The authenticated public key the cipher was derived from, so a repeat
    /// install can be recognised instead of rebuilding the cipher.
    public: [u8; 32],
    /// The peer's media state, serialised so concurrent sends and receives
    /// cannot race on its counter and replay window.
    cipher: Mutex<MediaCipher>,
}

/// The media keyring for one call member.
///
/// It owns the local ephemeral X25519 keypair and one [`MediaCipher`] per
/// peer. `encrypt_for` and `decrypt_from` take `&self`, so the caller can put
/// the keyring behind an `Arc<RwLock<MediaKeyring>>` and encrypt from several
/// threads; `install_peer`, `remove_peer`, `adopt_hub` and `clear` need
/// exclusive access.
///
/// The peer's public key must already have been authenticated by the signed
/// control frame that carried it. This type does not verify signatures.
pub struct MediaKeyring {
    local_author: AuthorId,
    call_id: CallId,
    secret: StaticSecret,
    public: [u8; 32],
    epoch: u32,
    /// The star hub for this call, `None` for a mesh or a direct pair.
    hub: Option<AuthorId>,
    peers: BTreeMap<AuthorId, PeerCipher>,
}

impl MediaKeyring {
    /// Start a call at epoch one with a fresh local keypair.
    pub fn generate(local_author: AuthorId, call_id: CallId) -> Self {
        let keypair = MediaKeypair::generate();
        let (secret, public) = keypair.into_parts();
        Self {
            local_author,
            call_id,
            secret,
            public,
            epoch: 1,
            hub: None,
            peers: BTreeMap::new(),
        }
    }

    /// The current key epoch.
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// The local public key to publish in a signed control frame.
    pub fn public_key(&self) -> [u8; 32] {
        self.public
    }

    /// Derive and install the cipher for `author`'s public key.
    ///
    /// Only a peer key from the local epoch is accepted; an older or newer
    /// epoch returns [`CryptoError::WrongEpoch`]. Installing the same key for
    /// the same epoch again is a no-op, so the send counter and replay window
    /// are preserved. A different key at an already installed epoch returns
    /// [`CryptoError::KeyConflict`]: accepting it would start the send counter
    /// at one under a new key at the same epoch, and a rotation is required
    /// before the peer's key may change.
    pub fn install_peer(&mut self, author: AuthorId, epoch: u32, public: [u8; 32]) -> Result<()> {
        if epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        if author == self.local_author {
            return Err(CryptoError::InvalidKey);
        }
        if let Some(existing) = self.peers.get(&author) {
            if existing.epoch == epoch && existing.public == public {
                return Ok(());
            }
            if existing.epoch == epoch {
                return Err(CryptoError::KeyConflict);
            }
        }
        let keys = derive_pairwise(
            self.local_author,
            author,
            &self.secret,
            public,
            self.call_id,
            epoch,
        )?;
        self.peers.insert(
            author,
            PeerCipher {
                epoch,
                public,
                cipher: Mutex::new(MediaCipher::new(keys, epoch)),
            },
        );
        Ok(())
    }

    /// Forget the cipher for `author`, if any.
    pub fn remove_peer(&mut self, author: AuthorId) {
        self.peers.remove(&author);
    }

    /// Whether a cipher is installed for `author`.
    pub fn has_peer(&self, author: AuthorId) -> bool {
        self.peers.contains_key(&author)
    }

    /// The epoch of the installed cipher for `author`, if any.
    pub fn peer_epoch(&self, author: AuthorId) -> Option<u32> {
        self.peers.get(&author).map(|peer| peer.epoch)
    }

    /// Encrypt a frame for `author`.
    pub fn encrypt_for(&self, author: AuthorId, plaintext: &[u8]) -> Result<Vec<u8>> {
        let peer = self.peers.get(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        lock_cipher(&peer.cipher).encrypt(plaintext)
    }

    /// Decrypt a frame from `author`.
    pub fn decrypt_from(&self, author: AuthorId, payload: &[u8]) -> Result<Vec<u8>> {
        let peer = self.peers.get(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        lock_cipher(&peer.cipher).decrypt(payload)
    }

    /// Encrypt one whole video access unit for `author`.
    ///
    /// Video frames exceed the audio packet bound, so they use the larger
    /// cipher limit while keeping the same key, epoch and frame layout.
    pub fn encrypt_video_for(&self, author: AuthorId, plaintext: &[u8]) -> Result<Vec<u8>> {
        let peer = self.peers.get(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        lock_cipher(&peer.cipher).encrypt_video(plaintext)
    }

    /// Decrypt one whole video access unit from `author`.
    pub fn decrypt_video_from(&self, author: AuthorId, payload: &[u8]) -> Result<Vec<u8>> {
        let peer = self.peers.get(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        lock_cipher(&peer.cipher).decrypt_video(payload)
    }

    /// Derive the 32-byte key for packets this member sends to `author` on
    /// one stream.
    ///
    /// `label` names the stream (codec and SSRC), so each stream gets its own
    /// key and counter space. The peer derives the matching receive key from
    /// the same pairwise secret.
    pub fn stream_send_key(&self, author: AuthorId, label: &[u8]) -> Result<[u8; 32]> {
        self.stream_key(author, label, true)
    }

    /// Derive the 32-byte key for packets received from `author` on one
    /// stream.
    pub fn stream_recv_key(&self, author: AuthorId, label: &[u8]) -> Result<[u8; 32]> {
        self.stream_key(author, label, false)
    }

    fn stream_key(&self, author: AuthorId, label: &[u8], send: bool) -> Result<[u8; 32]> {
        let peer = self.peers.get(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        let keys = derive_pairwise(
            self.local_author,
            author,
            &self.secret,
            peer.public,
            self.call_id,
            self.epoch,
        )?;
        let (mut send_key, mut recv_key) = keys.into_keys();
        let mut direction = if send { send_key } else { recv_key };
        let mut hasher = blake3::Hasher::new_keyed(&direction);
        hasher.update(b"ovvc/rtp/stream/v1");
        hasher.update(label);
        let mut key = [0u8; 32];
        key.copy_from_slice(hasher.finalize().as_bytes());
        direction.zeroize();
        send_key.zeroize();
        recv_key.zeroize();
        Ok(key)
    }

    /// Adopt the hub and epoch the control plane names.
    ///
    /// The control plane advances the key epoch when the roster or the hub
    /// changes, and every member uses that value so they converge on it. A
    /// newer epoch replaces the local secret and clears every peer cipher,
    /// because those keys belonged to the old epoch. A new hub at the current
    /// epoch also clears every cipher, without moving the epoch, because the
    /// old hub's leaf keys must not survive a takeover. Naming the same hub
    /// and epoch changes nothing, so a reconcile tick can call this freely.
    /// An epoch behind the local one returns [`CryptoError::WrongEpoch`].
    pub fn adopt_hub(&mut self, hub: Option<AuthorId>, epoch: u32) -> Result<u32> {
        if epoch < self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        if epoch > self.epoch {
            self.rotate_secret();
            self.peers.clear();
            self.epoch = epoch;
        } else if self.hub != hub {
            self.peers.clear();
        }
        self.hub = hub;
        Ok(self.epoch)
    }

    /// Replace the local secret and public key.
    fn rotate_secret(&mut self) {
        self.secret.zeroize();
        self.secret = StaticSecret::random_from_rng(OsRng);
        self.public = PublicKey::from(&self.secret).to_bytes();
    }

    /// Drop every peer cipher and start again at epoch one with a fresh local
    /// keypair and no hub. The local author and call id are retained.
    pub fn clear(&mut self) {
        self.peers.clear();
        self.rotate_secret();
        self.epoch = 1;
        self.hub = None;
    }
}

fn lock_cipher(cipher: &Mutex<MediaCipher>) -> MutexGuard<'_, MediaCipher> {
    match cipher.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call_id() -> CallId {
        CallId([7; 16])
    }

    fn author(index: u8) -> AuthorId {
        AuthorId([index; 32])
    }

    fn peer_key(index: u8) -> [u8; 32] {
        MediaKeyring::generate(author(index), call_id()).public_key()
    }

    #[test]
    fn adopting_a_newer_epoch_rotates_and_drops_peer_ciphers() {
        let hub = author(1);
        let peer = author(2);
        let mut ring = MediaKeyring::generate(author(3), call_id());
        ring.adopt_hub(Some(hub), 1).expect("first epoch");
        ring.install_peer(peer, 1, peer_key(2)).expect("peer key");
        let old_public = ring.public_key();

        assert_eq!(ring.adopt_hub(Some(hub), 2).expect("new epoch"), 2);
        assert_eq!(ring.epoch(), 2);
        assert!(!ring.has_peer(peer), "old epoch ciphers must be gone");
        assert_ne!(ring.public_key(), old_public, "a new epoch has a new key");
    }

    #[test]
    fn two_members_derive_matching_stream_keys() {
        let me = author(1);
        let peer = author(2);
        let mut a = MediaKeyring::generate(me, call_id());
        let mut b = MediaKeyring::generate(peer, call_id());
        let b_public = b.public_key();
        let a_public = a.public_key();
        a.install_peer(peer, 1, b_public).expect("a knows b");
        b.install_peer(me, 1, a_public).expect("b knows a");

        let label = b"video/0xAABBCCDD";
        let a_sends = a.stream_send_key(peer, label).expect("a send");
        let b_receives = b.stream_recv_key(me, label).expect("b recv");
        assert_eq!(a_sends, b_receives, "one side's send is the other's recv");

        let b_sends = b.stream_send_key(me, label).expect("b send");
        let a_receives = a.stream_recv_key(peer, label).expect("a recv");
        assert_eq!(b_sends, a_receives);
        assert_ne!(a_sends, b_sends, "directions derive different keys");

        let other_stream = a.stream_send_key(peer, b"video/other").expect("stream");
        assert_ne!(a_sends, other_stream, "each stream gets its own key");
    }

    #[test]
    fn a_video_access_unit_crosses_the_audio_size_limit() {
        let me = author(1);
        let peer = author(2);
        let mut ring_me = MediaKeyring::generate(me, call_id());
        let mut ring_peer = MediaKeyring::generate(peer, call_id());
        let me_public = ring_me.public_key();
        let peer_public = ring_peer.public_key();
        ring_me
            .install_peer(peer, 1, peer_public)
            .expect("peer key");
        ring_peer.install_peer(me, 1, me_public).expect("my key");

        let frame = vec![0xABu8; 20_000];
        assert!(
            ring_me.encrypt_for(peer, &frame).is_err(),
            "the audio path keeps its 1200-byte bound"
        );
        let sealed = ring_me.encrypt_video_for(peer, &frame).expect("seal video");
        assert_eq!(
            ring_peer
                .decrypt_video_from(me, &sealed)
                .expect("open video"),
            frame
        );
    }

    #[test]
    fn adopting_a_new_hub_at_the_same_epoch_drops_peer_ciphers() {
        let peer = author(2);
        let mut ring = MediaKeyring::generate(author(3), call_id());
        ring.adopt_hub(Some(author(1)), 1).expect("first hub");
        ring.install_peer(peer, 1, peer_key(2)).expect("peer key");
        let public = ring.public_key();

        assert_eq!(ring.adopt_hub(Some(author(4)), 1).expect("takeover"), 1);
        assert_eq!(ring.epoch(), 1);
        assert!(!ring.has_peer(peer), "the old hub's ciphers must be gone");
        assert_eq!(ring.public_key(), public, "the epoch did not advance");
    }

    #[test]
    fn adopting_the_same_hub_and_epoch_keeps_peer_ciphers() {
        let hub = author(1);
        let peer = author(2);
        let mut ring = MediaKeyring::generate(author(3), call_id());
        ring.adopt_hub(Some(hub), 1).expect("first hub");
        ring.install_peer(peer, 1, peer_key(2)).expect("peer key");

        assert_eq!(ring.adopt_hub(Some(hub), 1).expect("no change"), 1);
        assert!(ring.has_peer(peer), "a reconcile tick must not drop keys");
    }

    #[test]
    fn an_epoch_behind_the_local_one_is_refused() {
        let hub = author(1);
        let mut ring = MediaKeyring::generate(author(3), call_id());
        ring.adopt_hub(Some(hub), 4).expect("align to epoch four");
        assert!(matches!(
            ring.adopt_hub(Some(hub), 3),
            Err(CryptoError::WrongEpoch)
        ));
        assert_eq!(ring.epoch(), 4);
    }

    #[test]
    fn clear_returns_to_epoch_one_without_a_hub() {
        let peer = author(2);
        let mut ring = MediaKeyring::generate(author(3), call_id());
        ring.adopt_hub(Some(author(1)), 3).expect("align");
        ring.install_peer(peer, 3, peer_key(2)).expect("peer key");

        ring.clear();
        assert_eq!(ring.epoch(), 1);
        assert!(!ring.has_peer(peer));
        assert_eq!(ring.hub, None);
        assert_eq!(ring.adopt_hub(None, 1).expect("mesh"), 1);
    }
}
