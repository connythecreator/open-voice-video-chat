//! The per-call keyring and its per-peer ciphers.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use ovvc_core::AuthorId;
use ovvc_media::CallId;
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
/// threads; `install_peer`, `remove_peer`, `rotate`, `rotate_to` and `clear`
/// need exclusive access.
///
/// The peer's public key must already have been authenticated by the signed
/// control frame that carried it. This type does not verify signatures.
pub struct MediaKeyring {
    local_author: AuthorId,
    call_id: CallId,
    secret: StaticSecret,
    public: [u8; 32],
    epoch: u32,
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

    /// Move directly to `epoch` with a fresh local secret.
    ///
    /// This is for initial alignment with a call that has already rotated many
    /// times, where stepping one epoch at a time would be needlessly expensive
    /// and could trip the daemon's epoch-advance limit. Like [`rotate`], it
    /// clears every peer cipher because they were derived from the old secret.
    /// `epoch` must be greater than the current epoch; an equal or older value
    /// returns [`CryptoError::WrongEpoch`].
    ///
    /// [`rotate`]: MediaKeyring::rotate
    pub fn rotate_to(&mut self, epoch: u32) -> Result<u32> {
        if epoch <= self.epoch {
            return Err(CryptoError::WrongEpoch);
        }
        self.secret.zeroize();
        self.secret = StaticSecret::random_from_rng(OsRng);
        self.public = PublicKey::from(&self.secret).to_bytes();
        self.peers.clear();
        self.epoch = epoch;
        Ok(epoch)
    }

    /// Move to the next epoch with a fresh local secret.
    ///
    /// Every peer cipher is cleared, because its keys belonged to the old
    /// epoch and secret; peers must be reinstalled from that epoch's control
    /// frames. Returns the new epoch.
    pub fn rotate(&mut self) -> u32 {
        self.secret.zeroize();
        self.secret = StaticSecret::random_from_rng(OsRng);
        self.public = PublicKey::from(&self.secret).to_bytes();
        self.peers.clear();
        // Exhausting a u32 epoch counter is not reachable in practice; a wrap
        // is still safer than a panic.
        self.epoch = self.epoch.checked_add(1).unwrap_or(1);
        self.epoch
    }

    /// Drop every peer cipher and start again at epoch one with a fresh local
    /// keypair. The local author and call id are retained.
    pub fn clear(&mut self) {
        self.peers.clear();
        self.secret.zeroize();
        self.secret = StaticSecret::random_from_rng(OsRng);
        self.public = PublicKey::from(&self.secret).to_bytes();
        self.epoch = 1;
    }
}

fn lock_cipher(cipher: &Mutex<MediaCipher>) -> MutexGuard<'_, MediaCipher> {
    match cipher.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}
