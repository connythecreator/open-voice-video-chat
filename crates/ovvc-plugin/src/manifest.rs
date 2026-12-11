//! The signed plugin manifest.
//!
//! A manifest is the whole contract between a plugin author and the host: who
//! wrote it, which ABI it targets, which single file the host starts, which
//! capabilities it wants, and the blake3 hash of every file it ships.
//!
//! # Canonical encoding
//!
//! The signature covers [`PluginManifest::signing_bytes`], which is a frozen
//! domain separator followed by the canonical JSON encoding of the manifest:
//! fields in declaration order, `files` sorted by name, `capabilities` in
//! [`Capability::ALL`] order, no insignificant whitespace, and no floating
//! point values. Re-encoding a decoded manifest therefore reproduces the exact
//! bytes that were signed, and a single changed byte in any field invalidates
//! the signature.
//!
//! [`Capability::ALL`]: crate::Capability::ALL

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use blake3::Hasher;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::error::{PluginError, Result};
use crate::hex;

/// The plugin ABI this crate implements.
///
/// A manifest with any other `abi` is refused with
/// [`PluginError::UnsupportedAbi`] before anything else about it is trusted.
pub const ABI_VERSION: u16 = 1;

/// Domain separator for manifest signatures, frozen at `v1`.
///
/// A future manifest format gets a new string rather than reusing this one, so
/// an old signature can never be replayed against a new encoding.
pub const MANIFEST_SIGNING_DOMAIN: &[u8] = b"ovvc-plugin-manifest-v1\0";

/// The longest manifest field the crate accepts.
const MAX_NAME: usize = 128;

/// A plugin manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginManifest {
    /// Plugin name, e.g. `voice-recorder`. Lowercase letters, digits, `-` and
    /// `_`.
    pub name: String,
    /// Plugin version, e.g. `0.1.0`. Free-form but ASCII and bounded.
    pub version: String,
    /// The author's ed25519 public key as 64 lowercase hex characters.
    pub author: String,
    /// The one file the host starts, relative to the plugin directory.
    pub entrypoint: String,
    /// What the plugin asks to be allowed to do.
    pub capabilities: crate::CapabilitySet,
    /// Every shipped file, as path relative to the plugin directory mapping to
    /// its blake3 hash in lowercase hex.
    pub files: BTreeMap<String, String>,
    /// The plugin ABI the manifest targets.
    pub abi: u16,
}

impl PluginManifest {
    /// Build an empty manifest for `name` signed by `author`.
    ///
    /// `files` stays empty: call [`Self::record_files`] to hash what the plugin
    /// directory actually contains, then sign.
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        author: &VerifyingKey,
        entrypoint: impl Into<String>,
        capabilities: crate::CapabilitySet,
    ) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            author: hex::encode(author.as_bytes()),
            entrypoint: entrypoint.into(),
            capabilities,
            files: BTreeMap::new(),
            abi: ABI_VERSION,
        }
    }

    /// The exact bytes a signature covers.
    pub fn signing_bytes(&self) -> Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(256);
        bytes.extend_from_slice(MANIFEST_SIGNING_DOMAIN);
        serde_json::to_writer(&mut bytes, self)?;
        Ok(bytes)
    }

    /// Sign the canonical encoding with `key`, returning the 64 detached
    /// signature bytes.
    pub fn sign(&self, key: &SigningKey) -> Result<Vec<u8>> {
        Ok(key.sign(&self.signing_bytes()?).to_bytes().to_vec())
    }

    /// Verify a detached signature and return the key that made it.
    ///
    /// The key comes from the manifest's own `author` field, so this proves
    /// integrity and that the named author signed it, not that the author is
    /// trusted. [`crate::PolicyFloor`] answers that question.
    pub fn verify(&self, signature: &[u8]) -> Result<VerifyingKey> {
        let key = self.author_key()?;
        if signature.len() != 64 {
            return Err(PluginError::Unsigned(signature.len()));
        }
        let signature = Signature::from_slice(signature).map_err(|_| PluginError::BadSignature)?;
        key.verify_strict(&self.signing_bytes()?, &signature)
            .map_err(|_| PluginError::BadSignature)?;
        Ok(key)
    }

    /// Parse and validate the `author` field.
    pub fn author_key(&self) -> Result<VerifyingKey> {
        let bytes: [u8; 32] = hex::decode_into(&self.author)
            .ok_or_else(|| PluginError::InvalidAuthor(self.author.clone()))?;
        VerifyingKey::from_bytes(&bytes)
            .map_err(|_| PluginError::InvalidAuthor(self.author.clone()))
    }

    /// Check the manifest's shape, its ABI version and every path in it.
    ///
    /// This is a structural check only. Signature, author trust, capability
    /// allowlist and file hashes are separate decisions.
    pub fn validate(&self) -> Result<()> {
        if self.abi != ABI_VERSION {
            return Err(PluginError::UnsupportedAbi {
                declared: self.abi,
                supported: ABI_VERSION,
            });
        }
        validate_token("name", &self.name)?;
        validate_version(&self.version)?;
        self.author_key()?;
        safe_relative("entrypoint", &self.entrypoint)?;
        if self.files.is_empty() {
            return Err(PluginError::Manifest(
                "files: a manifest must hash at least its entrypoint".to_string(),
            ));
        }
        if self.files.len() > 256 {
            return Err(PluginError::Manifest(format!(
                "files: at most 256 entries, got {}",
                self.files.len()
            )));
        }
        for (name, hash) in &self.files {
            safe_relative("files", name)?;
            if !hex::is_canonical_hex(hash, 64) {
                return Err(PluginError::Manifest(format!(
                    "files: {name:?} needs a 64-character lowercase blake3 hash"
                )));
            }
        }
        if !self.files.contains_key(&self.entrypoint) {
            return Err(PluginError::EntrypointNotHashed {
                name: self.entrypoint.clone(),
            });
        }
        Ok(())
    }

    /// Hash every regular file under `dir` into [`Self::files`].
    ///
    /// Directories are walked recursively in name order and recorded with `/`
    /// separators regardless of the host platform. Symlinks and special files
    /// are refused rather than silently hashed: what is signed has to be the
    /// bytes that run.
    pub fn record_files(&mut self, dir: &Path) -> Result<()> {
        let mut files = BTreeMap::new();
        walk(dir, dir, &mut files)?;
        self.files = files;
        Ok(())
    }
}

/// A manifest together with its detached signature.
///
/// The envelope keeps the signature out of the signed bytes, so a signature
/// covers exactly the manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedManifest {
    /// The manifest that was signed.
    pub manifest: PluginManifest,
    /// Detached ed25519 signature over
    /// [`PluginManifest::signing_bytes`], 64 bytes.
    pub signature: Vec<u8>,
}

impl SignedManifest {
    /// Sign `manifest` with `key`.
    pub fn new(manifest: PluginManifest, key: &SigningKey) -> Result<Self> {
        let signature = manifest.sign(key)?;
        Ok(Self {
            manifest,
            signature,
        })
    }

    /// Verify the envelope and return the author key.
    pub fn verify(&self) -> Result<VerifyingKey> {
        self.manifest.verify(&self.signature)
    }
}

/// One file's blake3 hash, lowercase hex.
pub fn file_hash(path: &Path) -> Result<String> {
    let bytes = fs::read(path)?;
    let mut hasher = Hasher::new();
    hasher.update(&bytes);
    Ok(hasher.finalize().to_hex().to_string())
}

/// Reject a manifest path that is absolute, empty, or contains a `.`, `..`,
/// backslash or NUL component.
pub(crate) fn safe_relative(field: &str, name: &str) -> Result<()> {
    let escape = || PluginError::PathEscape(name.to_string());
    if name.is_empty() || name.len() > MAX_NAME {
        return Err(PluginError::Manifest(format!(
            "{field}: a path must be 1 to {MAX_NAME} bytes"
        )));
    }
    if name.starts_with('/') || name.contains('\\') || name.contains('\0') {
        return Err(escape());
    }
    for component in name.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(escape());
        }
    }
    // A Windows drive prefix is not a legal plugin path on any platform.
    if name.as_bytes().get(1) == Some(&b':') {
        return Err(escape());
    }
    Ok(())
}

/// Resolve `name` inside `dir`, refusing anything that canonicalises outside it.
pub(crate) fn resolve_inside(dir: &Path, name: &str) -> Result<PathBuf> {
    safe_relative("files", name)?;
    let joined = dir.join(name);
    let resolved = match joined.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(PluginError::MissingFile {
                name: name.to_string(),
            });
        }
        Err(error) => return Err(error.into()),
    };
    if !resolved.starts_with(dir) {
        return Err(PluginError::PathEscape(name.to_string()));
    }
    Ok(resolved)
}

fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let kind = entry.file_type()?;
        if kind.is_dir() {
            walk(root, &path, out)?;
        } else if kind.is_file() {
            let name = relative_name(root, &path)?;
            out.insert(name, file_hash(&path)?);
        } else {
            return Err(PluginError::Manifest(format!(
                "{}: symlinks and special files cannot be hashed",
                path.display()
            )));
        }
    }
    Ok(())
}

fn relative_name(root: &Path, path: &Path) -> Result<String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| PluginError::PathEscape(path.display().to_string()))?;
    let mut parts = Vec::new();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(PluginError::PathEscape(path.display().to_string()));
        };
        let part = part
            .to_str()
            .ok_or_else(|| PluginError::PathEscape(path.display().to_string()))?;
        parts.push(part);
    }
    Ok(parts.join("/"))
}

fn validate_token(field: &str, value: &str) -> Result<()> {
    let ok = !value.is_empty()
        && value.len() <= 64
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(PluginError::Manifest(format!(
            "{field}: expected 1 to 64 lowercase letters, digits, '-' or '_'"
        )))
    }
}

fn validate_version(value: &str) -> Result<()> {
    let ok = !value.is_empty()
        && value.len() <= 32
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'+'));
    if ok {
        Ok(())
    } else {
        Err(PluginError::Manifest(
            "version: expected 1 to 32 ASCII letters, digits, '.', '-' or '+'".to_string(),
        ))
    }
}
