//! The per-call keyring and its per-peer handshake state.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use ovvc_core::{AuthorId, CallId};
use zeroize::Zeroize;

use crate::cipher::MediaCipher;
use crate::error::{CryptoError, Result};
use crate::keys::{
    CIPHERTEXT_BYTES, ENCAPSULATION_KEY_BYTES, MediaKeypair, PairwiseKeys,
    confirmation_matches, confirmation_tag as compute_confirmation_tag, derive_pairwise,
    encapsulate_to,
};

/// One peer's hybrid handshake and media state.
struct PeerHandshake {
    epoch: u32,
    /// The authenticated 1216-byte encapsulation key from the peer.
    peer_key: Vec<u8>,
    /// The KEM ciphertext, present after one side encapsulated.
    ciphertext: Option<Vec<u8>>,
    /// The hybrid shared secret. Zeroized on drop.
    shared: Option<[u8; 32]>,
    /// The public transcript. Zeroized on drop.
    transcript: Option<[u8; 32]>,
    /// The directional media keys, kept for stream-key derivation.
    keys: Option<PairwiseKeys>,
    /// The media cipher, built only after confirmation.
    cipher: Option<Mutex<MediaCipher>>,
    /// Whether the peer's confirmation tag has verified.
    confirmed: bool,
    /// A confirmation that arrived before the ciphertext/keys.
    pending_confirm: Option<[u8; 32]>,
}

impl Drop for PeerHandshake {
    fn drop(&mut self) {
        if let Some(shared) = &mut self.shared {
            shared.zeroize();
        }
        if let Some(transcript) = &mut self.transcript {
            transcript.zeroize();
        }
    }
}

/// The media keyring for one call member.
///
/// It owns the local ephemeral X-Wing keypair and one hybrid handshake per
/// peer. `encrypt_for`, `decrypt_from` and the stream-key methods take
/// `&self`, so the caller can put the keyring behind an
/// `Arc<RwLock<MediaKeyring>>` and encrypt from several threads;
/// `install_peer_key`, `encapsulate_for`, `install_ciphertext`,
/// `verify_confirmation`, `remove_peer`, `adopt_hub` and `clear` need
/// exclusive access.
///
/// The peer's encapsulation key must already have been authenticated by the
/// signed control frame that carried it. This type does not verify signatures.
pub struct MediaKeyring {
    local_author: AuthorId,
    call_id: CallId,
    keypair: MediaKeypair,
    epoch: u32,
    /// The star hub for this call, `None` for a mesh or a direct pair.
    hub: Option<AuthorId>,
    peers: BTreeMap<AuthorId, PeerHandshake>,
}

impl MediaKeyring {
    /// Start a call at epoch one with a fresh local keypair.
    pub fn generate(local_author: AuthorId, call_id: CallId) -> Self {
        Self {
            local_author,
            call_id,
            keypair: MediaKeypair::generate(),
            epoch: 1,
            hub: None,
            peers: BTreeMap::new(),
        }
    }

    /// The current key epoch.
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    /// The local encapsulation key to publish in a signed control frame.
    pub fn encapsulation_key(&self) -> &[u8] {
        self.keypair.encapsulation_key()
    }

    /// Install the peer's authenticated encapsulation key.
    ///
    /// Only a key from the local epoch is accepted. Installing the same key
    /// again is a no-op. A different key at an epoch that already holds a
    /// peer key returns [`CryptoError::KeyConflict`]: the call must rotate
    /// before a peer's key may change.
    pub fn install_peer_key(
        &mut self,
        author: AuthorId,
        epoch: u32,
        encapsulation_key: &[u8],
    ) -> Result<()> {
        if epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        if author == self.local_author {
            return Err(CryptoError::InvalidKey);
        }
        if encapsulation_key.len() != ENCAPSULATION_KEY_BYTES {
            return Err(CryptoError::InvalidKey);
        }
        if let Some(existing) = self.peers.get(&author) {
            if existing.peer_key.as_slice() == encapsulation_key {
                return Ok(());
            }
            return Err(CryptoError::KeyConflict);
        }
        self.peers.insert(
            author,
            PeerHandshake {
                epoch,
                peer_key: encapsulation_key.to_vec(),
                ciphertext: None,
                shared: None,
                transcript: None,
                keys: None,
                cipher: None,
                confirmed: false,
                pending_confirm: None,
            },
        );
        Ok(())
    }

    /// Encapsulate the shared secret to one peer and return the ciphertext.
    ///
    /// This is the encapsulator's side of the handshake. Repeating the call at
    /// the same epoch returns the existing ciphertext, so a lost control frame
    /// can be retried without re-encapsulating.
    pub fn encapsulate_for(&mut self, author: AuthorId, epoch: u32) -> Result<Vec<u8>> {
        if epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        let local_encapsulation_key = self.keypair.encapsulation_key().to_vec();
        let local_author = self.local_author;
        let call_id = self.call_id;
        let peer = self.peers.get_mut(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != epoch {
            return Err(CryptoError::WrongEpoch);
        }
        if let Some(ciphertext) = &peer.ciphertext {
            return Ok(ciphertext.clone());
        }
        let (ciphertext, shared) = encapsulate_to(&peer.peer_key)?;
        let (keys, transcript) = derive_pairwise(
            local_author,
            author,
            &local_encapsulation_key,
            &peer.peer_key,
            &shared,
            &ciphertext,
            call_id,
            epoch,
        )?;
        peer.ciphertext = Some(ciphertext.clone());
        peer.shared = Some(shared);
        peer.transcript = Some(transcript);
        peer.keys = Some(keys);
        Ok(ciphertext)
    }

    /// Decapsulate a ciphertext addressed to the local member and return the
    /// confirmation tag to send back.
    ///
    /// Media is still refused until [`verify_confirmation`](Self::verify_confirmation)
    /// accepts the peer's tag. If that tag arrived before this ciphertext it
    /// was buffered and is verified here.
    pub fn install_ciphertext(
        &mut self,
        author: AuthorId,
        epoch: u32,
        ciphertext: &[u8],
    ) -> Result<[u8; 32]> {
        if epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        if ciphertext.len() != CIPHERTEXT_BYTES {
            return Err(CryptoError::InvalidKey);
        }
        let local_encapsulation_key = self.keypair.encapsulation_key().to_vec();
        let local_author = self.local_author;
        let call_id = self.call_id;
        let local_is_first = local_author.as_bytes() <= author.as_bytes();
        let shared = self.keypair.decapsulate(ciphertext)?;
        let peer = self.peers.get_mut(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != epoch {
            return Err(CryptoError::WrongEpoch);
        }
        if let Some(existing) = &peer.ciphertext {
            if existing.as_slice() != ciphertext {
                return Err(CryptoError::KeyConflict);
            }
            let shared = peer.shared.as_ref().ok_or(CryptoError::Unconfirmed)?;
            let transcript = peer.transcript.as_ref().ok_or(CryptoError::Unconfirmed)?;
            return Ok(compute_confirmation_tag(shared, transcript, local_is_first));
        }
        let (keys, transcript) = derive_pairwise(
            local_author,
            author,
            &local_encapsulation_key,
            &peer.peer_key,
            &shared,
            ciphertext,
            call_id,
            epoch,
        )?;
        peer.ciphertext = Some(ciphertext.to_vec());
        peer.shared = Some(shared);
        peer.transcript = Some(transcript);
        peer.keys = Some(keys);
        if let Some(tag) = peer.pending_confirm.take() {
            Self::confirm_peer(peer, local_is_first, &tag)?;
        }
        Ok(compute_confirmation_tag(
            &shared,
            &transcript,
            local_is_first,
        ))
    }

    /// The confirmation tag this member sends to `author`.
    pub fn confirmation_tag(&self, author: AuthorId, epoch: u32) -> Result<[u8; 32]> {
        if epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        let local_is_first = self.local_author.as_bytes() <= author.as_bytes();
        let peer = self.peers.get(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != epoch {
            return Err(CryptoError::WrongEpoch);
        }
        let shared = peer.shared.as_ref().ok_or(CryptoError::Unconfirmed)?;
        let transcript = peer.transcript.as_ref().ok_or(CryptoError::Unconfirmed)?;
        Ok(compute_confirmation_tag(shared, transcript, local_is_first))
    }

    /// Verify a peer's confirmation tag and allow media once it matches.
    ///
    /// A tag that arrives before the ciphertext is buffered and verified when
    /// [`install_ciphertext`](Self::install_ciphertext) completes the keys. A
    /// tag that does not match is [`CryptoError::Confirmation`].
    pub fn verify_confirmation(
        &mut self,
        author: AuthorId,
        epoch: u32,
        tag: [u8; 32],
    ) -> Result<()> {
        if epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        let local_is_first = self.local_author.as_bytes() <= author.as_bytes();
        let peer = self.peers.get_mut(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != epoch {
            return Err(CryptoError::WrongEpoch);
        }
        Self::confirm_peer(peer, local_is_first, &tag)
    }

    /// Whether the peer's confirmation has verified and media is allowed.
    pub fn is_confirmed(&self, author: AuthorId) -> bool {
        self.peers.get(&author).is_some_and(|peer| peer.confirmed)
    }

    /// The number of peers whose confirmation has verified.
    pub fn confirmed_peers(&self) -> usize {
        self.peers.values().filter(|peer| peer.confirmed).count()
    }

    /// Forget the handshake state for `author`, if any.
    pub fn remove_peer(&mut self, author: AuthorId) {
        self.peers.remove(&author);
    }

    /// Whether a peer handshake is installed for `author`.
    pub fn has_peer(&self, author: AuthorId) -> bool {
        self.peers.contains_key(&author)
    }

    /// The epoch of the installed peer state for `author`, if any.
    pub fn peer_epoch(&self, author: AuthorId) -> Option<u32> {
        self.peers.get(&author).map(|peer| peer.epoch)
    }

    /// Encrypt a frame for `author`.
    pub fn encrypt_for(&self, author: AuthorId, plaintext: &[u8]) -> Result<Vec<u8>> {
        self.cipher_for(author)?.encrypt(plaintext)
    }

    /// Decrypt a frame from `author`.
    pub fn decrypt_from(&self, author: AuthorId, payload: &[u8]) -> Result<Vec<u8>> {
        self.cipher_for(author)?.decrypt(payload)
    }

    /// Encrypt one whole video access unit for `author`.
    pub fn encrypt_video_for(&self, author: AuthorId, plaintext: &[u8]) -> Result<Vec<u8>> {
        self.cipher_for(author)?.encrypt_video(plaintext)
    }

    /// Decrypt one whole video access unit from `author`.
    pub fn decrypt_video_from(&self, author: AuthorId, payload: &[u8]) -> Result<Vec<u8>> {
        self.cipher_for(author)?.decrypt_video(payload)
    }

    /// Derive the 32-byte key for packets this member sends to `author` on
    /// one stream.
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
        if !peer.confirmed {
            return Err(CryptoError::Unconfirmed);
        }
        let (mut send_key, mut recv_key) = peer
            .keys
            .as_ref()
            .ok_or(CryptoError::Unconfirmed)?
            .copies();
        let mut direction = if send { send_key } else { recv_key };
        let mut hasher = blake3::Hasher::new_keyed(&direction);
        hasher.update(b"ovvc/rtp/stream/v2");
        hasher.update(label);
        let mut key = [0u8; 32];
        key.copy_from_slice(hasher.finalize().as_bytes());
        direction.zeroize();
        send_key.zeroize();
        recv_key.zeroize();
        Ok(key)
    }

    fn cipher_for(&self, author: AuthorId) -> Result<MutexGuard<'_, MediaCipher>> {
        let peer = self.peers.get(&author).ok_or(CryptoError::NoPeerKey)?;
        if peer.epoch != self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        if !peer.confirmed {
            return Err(CryptoError::Unconfirmed);
        }
        let cipher = peer.cipher.as_ref().ok_or(CryptoError::Unconfirmed)?;
        Ok(lock_cipher(cipher))
    }

    /// Verify the peer tag and build the media cipher once.
    fn confirm_peer(
        peer: &mut PeerHandshake,
        local_is_first: bool,
        tag: &[u8; 32],
    ) -> Result<()> {
        if peer.confirmed {
            return Ok(());
        }
        if peer.shared.is_none() || peer.transcript.is_none() {
            peer.pending_confirm = Some(*tag);
            return Ok(());
        }
        let expected = {
            let shared = peer.shared.as_ref().expect("checked");
            let transcript = peer.transcript.as_ref().expect("checked");
            // The peer is the sender, so the sender direction is the
            // opposite of the local direction.
            compute_confirmation_tag(shared, transcript, !local_is_first)
        };
        if !confirmation_matches(&expected, tag) {
            return Err(CryptoError::Confirmation);
        }
        let (send, recv) = peer
            .keys
            .as_ref()
            .ok_or(CryptoError::Unconfirmed)?
            .copies();
        peer.cipher = Some(Mutex::new(MediaCipher::new(
            PairwiseKeys::from_keys(send, recv),
            peer.epoch,
        )));
        peer.confirmed = true;
        peer.pending_confirm = None;
        Ok(())
    }

    /// Adopt the hub and epoch the control plane names.
    ///
    /// A newer epoch rotates the local keypair and clears every peer. A new
    /// hub at the current epoch also rotates the local keypair, not only the
    /// peer state, because the old hub's leaf keys must not survive a
    /// takeover. Naming the same hub and epoch changes nothing.
    pub fn adopt_hub(&mut self, hub: Option<AuthorId>, epoch: u32) -> Result<u32> {
        if epoch < self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        if epoch > self.epoch {
            self.rotate_keypair();
            self.peers.clear();
            self.epoch = epoch;
        } else if self.hub != hub {
            self.rotate_keypair();
            self.peers.clear();
        }
        self.hub = hub;
        Ok(self.epoch)
    }

    /// Replace the local keypair.
    fn rotate_keypair(&mut self) {
        self.keypair = MediaKeypair::generate();
    }

    /// Drop every peer handshake and start again at epoch one with a fresh
    /// local keypair and no hub. The local author and call id are retained.
    pub fn clear(&mut self) {
        self.peers.clear();
        self.rotate_keypair();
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

    fn pair() -> (MediaKeyring, MediaKeyring) {
        (
            MediaKeyring::generate(author(1), call_id()),
            MediaKeyring::generate(author(2), call_id()),
        )
    }

    fn establish(a: &mut MediaKeyring, b: &mut MediaKeyring) {
        let a_ek = a.encapsulation_key().to_vec();
        let b_ek = b.encapsulation_key().to_vec();
        a.install_peer_key(author(2), 1, &b_ek).expect("a peer key");
        b.install_peer_key(author(1), 1, &a_ek).expect("b peer key");
        let ciphertext = a.encapsulate_for(author(2), 1).expect("a encapsulates");
        let b_tag = b
            .install_ciphertext(author(1), 1, &ciphertext)
            .expect("b decapsulates");
        let a_tag = a.confirmation_tag(author(2), 1).expect("a tag");
        b.verify_confirmation(author(1), 1, a_tag).expect("b verifies");
        a.verify_confirmation(author(2), 1, b_tag).expect("a verifies");
        assert!(a.is_confirmed(author(2)));
        assert!(b.is_confirmed(author(1)));
    }

    #[test]
    fn a_confirmed_handshake_allows_media_and_matching_stream_keys() {
        let (mut a, mut b) = pair();
        establish(&mut a, &mut b);

        let sealed = a.encrypt_for(author(2), b"hello").expect("seal");
        assert_eq!(b.decrypt_from(author(1), &sealed).expect("open"), b"hello");

        let label = b"video/0xAABBCCDD";
        let a_sends = a.stream_send_key(author(2), label).expect("a send");
        let b_receives = b.stream_recv_key(author(1), label).expect("b recv");
        assert_eq!(a_sends, b_receives, "one side's send is the other's recv");

        let b_sends = b.stream_send_key(author(1), label).expect("b send");
        let a_receives = a.stream_recv_key(author(2), label).expect("a recv");
        assert_eq!(b_sends, a_receives);
        assert_ne!(a_sends, b_sends, "directions derive different keys");
    }

    #[test]
    fn media_is_refused_until_the_peer_confirms() {
        let (mut a, mut b) = pair();
        let a_ek = a.encapsulation_key().to_vec();
        let b_ek = b.encapsulation_key().to_vec();
        a.install_peer_key(author(2), 1, &b_ek).expect("a peer key");
        b.install_peer_key(author(1), 1, &a_ek).expect("b peer key");
        let ciphertext = a.encapsulate_for(author(2), 1).expect("encapsulate");
        let b_tag = b
            .install_ciphertext(author(1), 1, &ciphertext)
            .expect("decapsulate");

        assert!(matches!(
            a.encrypt_for(author(2), b"blocked"),
            Err(CryptoError::Unconfirmed)
        ));
        assert!(matches!(
            b.decrypt_from(author(1), b"blocked"),
            Err(CryptoError::Unconfirmed)
        ));
        assert!(matches!(
            a.stream_send_key(author(2), b"stream"),
            Err(CryptoError::Unconfirmed)
        ));
        assert!(!a.is_confirmed(author(2)));
        assert!(!b.is_confirmed(author(1)));

        let a_tag = a.confirmation_tag(author(2), 1).expect("a tag");
        b.verify_confirmation(author(1), 1, a_tag).expect("b verifies");
        a.verify_confirmation(author(2), 1, b_tag).expect("a verifies");
        assert!(a.is_confirmed(author(2)));
        assert!(b.is_confirmed(author(1)));
    }

    #[test]
    fn a_wrong_confirmation_leaves_media_refused() {
        let (mut a, mut b) = pair();
        let a_ek = a.encapsulation_key().to_vec();
        let b_ek = b.encapsulation_key().to_vec();
        a.install_peer_key(author(2), 1, &b_ek).expect("a peer key");
        b.install_peer_key(author(1), 1, &a_ek).expect("b peer key");
        let ciphertext = a.encapsulate_for(author(2), 1).expect("encapsulate");
        b.install_ciphertext(author(1), 1, &ciphertext)
            .expect("decapsulate");

        assert!(matches!(
            b.verify_confirmation(author(1), 1, [0u8; 32]),
            Err(CryptoError::Confirmation)
        ));
        assert!(!b.is_confirmed(author(1)));
        assert!(matches!(
            b.encrypt_for(author(1), b"blocked"),
            Err(CryptoError::Unconfirmed)
        ));
    }

    #[test]
    fn a_reordered_confirmation_is_buffered_and_accepted_once() {
        let (mut a, mut b) = pair();
        let a_ek = a.encapsulation_key().to_vec();
        let b_ek = b.encapsulation_key().to_vec();
        a.install_peer_key(author(2), 1, &b_ek).expect("a peer key");
        b.install_peer_key(author(1), 1, &a_ek).expect("b peer key");
        let ciphertext = a.encapsulate_for(author(2), 1).expect("encapsulate");
        let a_tag = a.confirmation_tag(author(2), 1).expect("a tag");

        // The confirmation arrives before the ciphertext.
        b.verify_confirmation(author(1), 1, a_tag)
            .expect("buffer the confirmation");
        assert!(!b.is_confirmed(author(1)));
        b.install_ciphertext(author(1), 1, &ciphertext)
            .expect("the buffered confirmation verifies");
        assert!(b.is_confirmed(author(1)));

        // A repeated confirmation is idempotent.
        b.verify_confirmation(author(1), 1, a_tag)
            .expect("a repeated confirmation is accepted once");
    }

    #[test]
    fn a_video_access_unit_crosses_the_audio_size_limit() {
        let (mut a, mut b) = pair();
        establish(&mut a, &mut b);

        let frame = vec![0xABu8; 20_000];
        assert!(
            a.encrypt_for(author(2), &frame).is_err(),
            "the audio path keeps its 1200-byte bound"
        );
        let sealed = a
            .encrypt_video_for(author(2), &frame)
            .expect("seal video");
        assert_eq!(
            b.decrypt_video_from(author(1), &sealed).expect("open video"),
            frame
        );
    }

    #[test]
    fn a_same_epoch_hub_change_rotates_the_local_keypair() {
        let mut ring = MediaKeyring::generate(author(3), call_id());
        ring.adopt_hub(Some(author(1)), 1).expect("first hub");
        let old_key = ring.encapsulation_key().to_vec();

        assert_eq!(ring.adopt_hub(Some(author(4)), 1).expect("takeover"), 1);
        assert_eq!(ring.epoch(), 1);
        assert_ne!(
            ring.encapsulation_key(),
            old_key,
            "the old hub's leaf keys must not survive a takeover"
        );
    }

    #[test]
    fn adopting_a_newer_epoch_rotates_and_drops_peer_state() {
        let (mut a, mut b) = pair();
        establish(&mut a, &mut b);
        let old_key = a.encapsulation_key().to_vec();

        assert_eq!(a.adopt_hub(Some(author(1)), 2).expect("new epoch"), 2);
        assert_eq!(a.epoch(), 2);
        assert!(!a.has_peer(author(2)), "old epoch peers must be gone");
        assert_ne!(a.encapsulation_key(), old_key, "a new epoch has a new key");
    }

    #[test]
    fn adopting_the_same_hub_and_epoch_keeps_peer_state() {
        let (mut a, mut b) = pair();
        a.adopt_hub(Some(author(1)), 1).expect("first hub");
        establish(&mut a, &mut b);
        assert_eq!(a.adopt_hub(Some(author(1)), 1).expect("no change"), 1);
        assert!(a.has_peer(author(2)));
        assert!(a.is_confirmed(author(2)));
    }

    #[test]
    fn an_epoch_behind_the_local_one_is_refused() {
        let mut ring = MediaKeyring::generate(author(3), call_id());
        ring.adopt_hub(Some(author(1)), 4).expect("align");
        assert!(matches!(
            ring.adopt_hub(Some(author(1)), 3),
            Err(CryptoError::WrongEpoch)
        ));
        assert_eq!(ring.epoch(), 4);
    }

    #[test]
    fn clear_returns_to_epoch_one_without_a_hub() {
        let (mut a, mut b) = pair();
        establish(&mut a, &mut b);
        let old_key = a.encapsulation_key().to_vec();

        a.clear();
        assert_eq!(a.epoch(), 1);
        assert!(!a.has_peer(author(2)));
        assert_ne!(a.encapsulation_key(), old_key);
        assert_eq!(a.adopt_hub(None, 1).expect("mesh"), 1);
    }

    #[test]
    fn removing_a_peer_revokes_its_cipher() {
        let (mut a, mut b) = pair();
        establish(&mut a, &mut b);
        a.remove_peer(author(2));
        assert!(!a.has_peer(author(2)));
        assert!(matches!(
            a.encrypt_for(author(2), b"blocked"),
            Err(CryptoError::NoPeerKey)
        ));
    }

    #[test]
    fn a_different_peer_key_at_the_same_epoch_is_a_conflict() {
        let mut ring = MediaKeyring::generate(author(1), call_id());
        let first = MediaKeypair::generate();
        let second = MediaKeypair::generate();
        ring.install_peer_key(author(2), 1, first.encapsulation_key())
            .expect("first key");
        ring.install_peer_key(author(2), 1, first.encapsulation_key())
            .expect("the same key is a no-op");
        assert!(matches!(
            ring.install_peer_key(author(2), 1, second.encapsulation_key()),
            Err(CryptoError::KeyConflict)
        ));
    }
}
