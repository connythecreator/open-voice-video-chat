use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use ed25519_dalek::SigningKey;
use rand::RngCore;
use rand::rngs::OsRng;

use crate::error::{CoreError, Result};
use crate::model::{AuthorId, EventBody, SignedEvent};
use crate::signature::{EventSignaturePolicy, HybridKeypair, HybridPublicKey};

#[derive(Clone)]
pub struct Identity {
    signing_key: SigningKey,
    /// The post-quantum half of this identity. It is derived from the same
    /// 32-byte seed as the Ed25519 key, so an existing identity file (the seed
    /// alone) gains ML-DSA-65 signing without a format change or a new file.
    hybrid: HybridKeypair,
    /// How this identity signs new event writes. Hybrid unless a caller
    /// explicitly opted into the low-bandwidth Ed25519-only profile.
    event_signatures: EventSignaturePolicy,
}

impl Identity {
    pub fn generate() -> Self {
        let mut seed = [0u8; 32];
        OsRng.fill_bytes(&mut seed);
        Self::from_seed(seed)
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            hybrid: HybridKeypair::from_seed(&seed),
            signing_key: SigningKey::from_bytes(&seed),
            event_signatures: EventSignaturePolicy::Hybrid,
        }
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 32 {
            return Err(CoreError::InvalidInput(format!(
                "identity seed must be 32 bytes, got {}",
                bytes.len()
            )));
        }
        let mut seed = [0u8; 32];
        seed.copy_from_slice(bytes);
        Ok(Self::from_seed(seed))
    }

    pub fn load(path: &Path) -> Result<Self> {
        // `symlink_metadata` does not follow the path: a seed swapped in via a
        // symlink (or a FIFO/device that would block or read forever) must be
        // refused rather than silently trusted.
        let metadata = fs::symlink_metadata(path)?;
        if !metadata.file_type().is_file() {
            return Err(CoreError::InvalidInput(
                "identity key must be a regular file".to_string(),
            ));
        }
        if metadata.len() != 32 {
            return Err(CoreError::InvalidInput(format!(
                "identity seed must be 32 bytes, got {}",
                metadata.len()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                let mut permissions = metadata.permissions();
                permissions.set_mode(0o600);
                fs::set_permissions(path, permissions)?;
            }
        }
        let bytes = fs::read(path)?;
        Self::from_bytes(&bytes)
    }

    pub fn create(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let identity = Self::generate();
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        let mut file = options.open(path)?;
        file.write_all(&identity.signing_key.to_bytes())?;
        file.sync_all()?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(path)?.permissions();
            perms.set_mode(0o600);
            fs::set_permissions(path, perms)?;
        }

        Ok(identity)
    }

    pub fn load_or_create(path: &Path) -> Result<(Self, bool)> {
        if path.exists() {
            Ok((Self::load(path)?, false))
        } else {
            Ok((Self::create(path)?, true))
        }
    }

    pub fn author_id(&self) -> AuthorId {
        AuthorId(self.signing_key.verifying_key().to_bytes())
    }

    pub fn seed(&self) -> [u8; 32] {
        self.signing_key.to_bytes()
    }

    pub fn public_key_hex(&self) -> String {
        hex::encode(self.signing_key.verifying_key().to_bytes())
    }

    /// Sign a new event with the policy this identity was configured for.
    ///
    /// The default is the hybrid (Ed25519 + ML-DSA-65) envelope. A low-bandwidth
    /// profile may set [`EventSignaturePolicy::Ed25519`], which writes the
    /// 64-byte legacy shape and gives up post-quantum authenticity. The
    /// `AuthorId` stays the Ed25519 verifying key either way, so existing
    /// identities, logs and lookup keys are unchanged.
    pub fn sign_body(&self, body: EventBody) -> Result<SignedEvent> {
        match self.event_signatures {
            EventSignaturePolicy::Hybrid => SignedEvent::sign_hybrid(body, &self.hybrid),
            EventSignaturePolicy::Ed25519 => SignedEvent::sign(body, &self.signing_key),
        }
    }

    /// Choose how subsequent event writes are signed.
    ///
    /// This never changes an event already written: both shapes remain readable
    /// under the dual-read rule.
    pub fn with_event_signatures(mut self, policy: EventSignaturePolicy) -> Self {
        self.event_signatures = policy;
        self
    }

    /// How this identity signs new event writes.
    pub fn event_signatures(&self) -> EventSignaturePolicy {
        self.event_signatures
    }

    /// Sign a body with the legacy Ed25519-only shape.
    ///
    /// This exists for the dual-read window and for fixtures that must look
    /// like a record written before hybrid signatures. New writes use
    /// [`Identity::sign_body`].
    pub fn sign_body_legacy(&self, body: EventBody) -> Result<SignedEvent> {
        SignedEvent::sign(body, &self.signing_key)
    }

    /// The hybrid keypair this identity signs events with.
    pub fn hybrid_keypair(&self) -> &HybridKeypair {
        &self.hybrid
    }

    /// Both verifying keys for this identity.
    pub fn pq_public_key(&self) -> HybridPublicKey {
        self.hybrid.public()
    }

    /// The Ed25519-only signature used by invites, announcements and control
    /// frames. Events use [`Identity::sign_body`] and the hybrid envelope.
    pub fn sign_bytes(&self, bytes: &[u8]) -> Vec<u8> {
        use ed25519_dalek::Signer;
        self.signing_key.sign(bytes).to_bytes().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_signature_policy_controls_the_written_shape() {
        use crate::signature::{ED25519_SIGNATURE_BYTES, ML_DSA65_PUBLIC_KEY_BYTES};
        let identity = Identity::from_seed([9u8; 32]);
        assert_eq!(
            identity.event_signatures(),
            EventSignaturePolicy::Hybrid,
            "the default must stay hybrid"
        );
        let body = EventBody {
            version: crate::model::EVENT_VERSION,
            guild_id: crate::model::GuildId([1u8; 32]),
            channel_id: None,
            author: identity.author_id(),
            seq: 0,
            lamport: 0,
            timestamp: 0,
            prev: None,
            kind: crate::model::EventKind::Message {
                body: "low bandwidth".to_string(),
            },
        };
        let hybrid = identity.sign_body(body.clone()).unwrap();
        assert_eq!(
            hybrid.signature.len(),
            EventSignaturePolicy::Hybrid.signature_bytes()
        );
        assert!(hybrid.signature.len() > ML_DSA65_PUBLIC_KEY_BYTES);

        let ed = identity.with_event_signatures(EventSignaturePolicy::Ed25519);
        let legacy = ed.sign_body(body).unwrap();
        assert_eq!(legacy.signature.len(), ED25519_SIGNATURE_BYTES);
        // Both shapes verify under the dual-read rule.
        hybrid.verify().unwrap();
        legacy.verify().unwrap();
    }

    #[test]
    fn load_rejects_wrong_size_and_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let short = dir.path().join("short.key");
        fs::write(&short, [0u8; 31]).unwrap();
        assert!(Identity::load(&short).is_err());

        #[cfg(unix)]
        {
            let real = dir.path().join("real.key");
            fs::write(&real, [7u8; 32]).unwrap();
            let link = dir.path().join("link.key");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            assert!(Identity::load(&link).is_err());
        }
    }

    /// The identity file is the same 32-byte seed it always was. A file written
    /// before this change loads unchanged, keeps its author id, and now signs
    /// events with the hybrid envelope.
    #[test]
    fn a_pre_hybrid_identity_file_loads_and_gains_pq_signing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.key");
        // Exactly the pre-change format: the raw 32-byte Ed25519 seed.
        fs::write(&path, [42u8; 32]).unwrap();

        let identity = Identity::load(&path).unwrap();
        let expected_author = AuthorId(
            SigningKey::from_bytes(&[42u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        assert_eq!(identity.author_id(), expected_author);
        assert_eq!(identity.seed(), [42u8; 32]);

        let event = identity
            .sign_body(EventBody {
                version: crate::model::EVENT_VERSION,
                guild_id: crate::model::GuildId([1u8; 32]),
                channel_id: None,
                author: identity.author_id(),
                seq: 0,
                lamport: 1,
                timestamp: 0,
                prev: None,
                kind: crate::model::EventKind::GuildCreated {
                    name: "commune".to_string(),
                },
            })
            .unwrap();
        let signature = crate::signature::HybridSignature::decode(&event.signature).unwrap();
        assert_eq!(signature.parts.len(), 3);
        assert!(event.verify().is_ok());

        // Reloading the same file reproduces the author id and the same
        // post-quantum key; the derivation is deterministic.
        let reloaded = Identity::load(&path).unwrap();
        assert_eq!(reloaded.author_id(), expected_author);
        assert_eq!(reloaded.pq_public_key(), identity.pq_public_key());
    }

    #[cfg(unix)]
    #[test]
    fn load_repairs_world_readable_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("identity.key");
        fs::write(&path, [9u8; 32]).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        Identity::load(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
