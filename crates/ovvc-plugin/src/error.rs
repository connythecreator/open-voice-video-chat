//! Every way a plugin can be refused.
//!
//! The variants are the contract a caller matches on, so each refusal reason
//! has its own variant instead of a formatted string. The user-facing text is
//! stable where a release gate names it, in particular
//! [`PluginError::NoSandboxBackend`], whose message is exactly
//! `no sandbox backend available`.

use std::io;

use crate::capability::Capability;
use crate::sandbox::Backend;

/// Anything that stops a plugin from being admitted or run.
#[derive(Debug, thiserror::Error)]
pub enum PluginError {
    /// The manifest is structurally wrong: a bad field, a bad path, a bad
    /// hash string.
    #[error("manifest: {0}")]
    Manifest(String),

    /// The author field is not a 32-byte hex ed25519 public key.
    #[error("manifest author {0:?} is not a valid ed25519 public key")]
    InvalidAuthor(String),

    /// No detached signature, or one that is not 64 bytes.
    #[error("manifest is unsigned: expected 64 signature bytes, got {0}")]
    Unsigned(usize),

    /// The signature does not verify over the canonical manifest bytes.
    #[error("manifest signature is invalid")]
    BadSignature,

    /// The manifest targets a plugin ABI this build does not implement.
    #[error("manifest abi {declared} is not supported by this build (supported: {supported})")]
    UnsupportedAbi {
        /// The `abi` field from the manifest.
        declared: u16,
        /// [`crate::ABI_VERSION`], the one version this crate understands.
        supported: u16,
    },

    /// A file named in the manifest is not in the plugin directory.
    #[error("plugin file {name:?} is missing")]
    MissingFile {
        /// Path relative to the plugin directory.
        name: String,
    },

    /// A file's content does not hash to the value in the manifest.
    #[error(
        "plugin file {name:?} does not match its manifest hash: expected {expected}, got {actual}"
    )]
    FileHashMismatch {
        /// Path relative to the plugin directory.
        name: String,
        /// The blake3 hex value from the manifest.
        expected: String,
        /// The blake3 hex value computed from the file on disk.
        actual: String,
    },

    /// The entrypoint is not one of the hashed files, so running it would
    /// execute bytes the manifest does not cover.
    #[error("plugin entrypoint {name:?} is not listed in the manifest file hashes")]
    EntrypointNotHashed {
        /// The entrypoint path from the manifest.
        name: String,
    },

    /// A path in the manifest is absolute, contains `..`, or resolves outside
    /// the plugin directory through a symlink.
    #[error("plugin path {0:?} escapes the plugin directory")]
    PathEscape(String),

    /// The signature verifies, but the signing key is not on the floor's
    /// trusted-author list.
    #[error("plugin author {0} is not trusted by the policy floor")]
    UntrustedAuthor(String),

    /// The manifest asks for a capability the floor's allowlist omits.
    #[error("capability {capability} is not allowed by the policy floor")]
    CapabilityNotAllowed {
        /// The first refused capability, in canonical order.
        capability: Capability,
    },

    /// The policy floor accepted the capability but the sandbox profile cannot
    /// honour it, so running the plugin would silently under-deliver.
    #[error("the {backend} sandbox profile cannot grant capability {capability}")]
    CapabilityNotGrantable {
        /// The selected backend.
        backend: Backend,
        /// The capability it cannot grant.
        capability: Capability,
    },

    /// No backend that can actually contain an exec is available. Third-party
    /// plugins are refused rather than run unconfined.
    #[error("no sandbox backend available")]
    NoSandboxBackend,

    /// A plugin with this id is already registered on the host.
    #[error("plugin {name:?} is already registered")]
    AlreadyRegistered {
        /// The plugin id (its manifest name).
        name: String,
    },

    /// `start` was called for a plugin that is already running. This is a
    /// distinct error, not a no-op, so a caller cannot accidentally start a
    /// second sandboxed process for one plugin.
    #[error("plugin {name:?} is already running")]
    AlreadyRunning {
        /// The plugin id.
        name: String,
    },

    /// `stop` was called for a plugin that is not running.
    #[error("plugin {name:?} is not running")]
    NotRunning {
        /// The plugin id.
        name: String,
    },

    /// No plugin with this id is registered on the host.
    #[error("plugin {name:?} is unknown to this host")]
    UnknownPlugin {
        /// The plugin id.
        name: String,
    },

    /// The plugin failed earlier and is disabled until the host restarts it.
    #[error("plugin {name:?} failed and is disabled: {reason}")]
    PluginFailed {
        /// The plugin id.
        name: String,
        /// The recorded failure reason.
        reason: String,
    },

    /// A hook exceeded the per-invocation wall-clock budget. The host killed
    /// the plugin process before returning this error.
    #[error("plugin {plugin:?} exceeded the {wall_clock_ms} ms hook budget and was killed")]
    HookTimeout {
        /// The plugin id.
        plugin: String,
        /// The budget it exceeded, in milliseconds.
        wall_clock_ms: u64,
    },

    /// The plugin process exited or closed its reply stream mid-dispatch.
    #[error("plugin {plugin:?} crashed: {reason}")]
    PluginCrashed {
        /// The plugin id.
        plugin: String,
        /// What the host observed.
        reason: String,
    },

    /// A plugin reply exceeded the host's output cap.
    #[error("plugin {plugin:?} reply exceeded the {limit}-byte output cap")]
    OutputTooLarge {
        /// The plugin id.
        plugin: String,
        /// The configured cap, in bytes.
        limit: usize,
    },

    /// A plugin reply could not be decoded as a [`crate::HookReply`], or did
    /// not answer the hook it was sent.
    #[error("plugin {plugin:?} protocol error: {reason}")]
    Protocol {
        /// The plugin id.
        plugin: String,
        /// What was wrong with the reply.
        reason: String,
    },

    /// The host cannot enforce a memory cap without a cgroup it does not
    /// create, so it refuses rather than reporting a limit it does not have.
    #[error(
        "cannot enforce a {requested}-byte memory limit without a cgroup; \
         refusing to claim a limit the host does not have"
    )]
    MemoryLimitUnsupported {
        /// The requested cap, in bytes.
        requested: u64,
    },

    /// Reading a manifest, a plugin file, or probing the host failed.
    #[error("i/o: {0}")]
    Io(#[from] io::Error),

    /// The manifest could not be encoded or decoded as JSON.
    #[error("manifest json: {0}")]
    Json(#[from] serde_json::Error),
}

/// Result alias for the crate.
pub type Result<T> = std::result::Result<T, PluginError>;
