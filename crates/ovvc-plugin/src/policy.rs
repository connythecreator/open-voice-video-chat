//! Admission: the policy floor a plugin must clear before it runs.
//!
//! The floor is supplied by the caller, never read from the plugin. It is the
//! daemon's answer to "which authors do I accept, and which capabilities may
//! any plugin ask for", and it is merged from the guild policy
//! (`PluginPolicy`, `ClientPolicyFloor`) by the caller. This crate only
//! evaluates it.
//!
//! Admission checks, in order, and each refusal has its own error:
//!
//! 1. manifest shape and plugin ABI version ([`PluginError::UnsupportedAbi`]);
//! 2. signature over the canonical manifest bytes
//!    ([`PluginError::Unsigned`], [`PluginError::BadSignature`]);
//! 3. the signing key is on the trusted-author list
//!    ([`PluginError::UntrustedAuthor`]);
//! 4. every requested capability is inside the caller's allowlist
//!    ([`PluginError::CapabilityNotAllowed`]);
//! 5. every declared file exists and hashes to the manifest value
//!    ([`PluginError::MissingFile`], [`PluginError::FileHashMismatch`]).

use std::path::{Path, PathBuf};

use ed25519_dalek::VerifyingKey;

use crate::capability::CapabilitySet;
use crate::error::{PluginError, Result};
use crate::manifest::{PluginManifest, file_hash, resolve_inside};

/// The caller's minimum bar for a third-party plugin.
#[derive(Debug, Clone, Copy)]
pub struct PolicyFloor<'a> {
    /// Authors whose signature is accepted. An empty slice trusts nobody, the
    /// safe default.
    pub trusted_authors: &'a [VerifyingKey],
    /// The most any plugin may request. Use [`CapabilitySet::EMPTY`] to accept
    /// no plugin that asks for anything.
    pub allowed_capabilities: CapabilitySet,
}

impl<'a> PolicyFloor<'a> {
    /// Build a floor.
    pub const fn new(
        trusted_authors: &'a [VerifyingKey],
        allowed_capabilities: CapabilitySet,
    ) -> Self {
        Self {
            trusted_authors,
            allowed_capabilities,
        }
    }

    /// Whether `key` is on the trusted-author list.
    pub fn trusts(&self, key: &VerifyingKey) -> bool {
        self.trusted_authors.contains(key)
    }
}

/// A plugin that cleared the floor, with every path resolved.
#[derive(Debug, Clone)]
pub struct Admitted {
    /// The manifest that was admitted. Its file hashes matched at admission
    /// time; re-check [`Admitted::verify_files`] before a later exec.
    pub manifest: PluginManifest,
    /// The key that signed the manifest, already trusted by the floor.
    pub author: VerifyingKey,
    /// The capabilities the floor accepted.
    pub capabilities: CapabilitySet,
    /// Canonical plugin directory.
    pub dir: PathBuf,
    /// Canonical entrypoint inside [`Admitted::dir`].
    pub entrypoint: PathBuf,
}

impl Admitted {
    /// Re-hash every declared file, for a caller that wants to close the
    /// time-of-check/time-of-use window before starting the process.
    pub fn verify_files(&self) -> Result<()> {
        verify_files(&self.manifest, &self.dir)
    }
}

/// Evaluate the floor for one manifest and signature.
pub fn admit(
    manifest: &PluginManifest,
    signature: &[u8],
    dir: &Path,
    floor: &PolicyFloor<'_>,
) -> Result<Admitted> {
    manifest.validate()?;

    let author = manifest.verify(signature)?;
    if !floor.trusts(&author) {
        return Err(PluginError::UntrustedAuthor(manifest.author.clone()));
    }

    let refused = manifest.capabilities.difference(floor.allowed_capabilities);
    if let Some(capability) = refused.iter().next() {
        return Err(PluginError::CapabilityNotAllowed { capability });
    }

    let dir = dir.canonicalize()?;
    let entrypoint = resolve_inside(&dir, &manifest.entrypoint)?;
    if !entrypoint.is_file() {
        return Err(PluginError::MissingFile {
            name: manifest.entrypoint.clone(),
        });
    }
    verify_files(manifest, &dir)?;

    Ok(Admitted {
        manifest: manifest.clone(),
        author,
        capabilities: manifest.capabilities,
        dir,
        entrypoint,
    })
}

fn verify_files(manifest: &PluginManifest, dir: &Path) -> Result<()> {
    for (name, expected) in &manifest.files {
        let path = resolve_inside(dir, name)?;
        let actual = file_hash(&path)?;
        if &actual != expected {
            return Err(PluginError::FileHashMismatch {
                name: name.clone(),
                expected: expected.clone(),
                actual,
            });
        }
    }
    Ok(())
}
