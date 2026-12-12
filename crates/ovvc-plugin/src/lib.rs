//! Signed plugin manifests, policy admission and the execution sandbox.
//!
//! The crate is the daemon-side half of the plugin extension point: it decides
//! whether a third-party plugin may run, and how, without ever trusting the
//! plugin to police itself.
//!
//! * [`manifest`] is the signed contract: name, version, author, entrypoint,
//!   capability set, per-file blake3 hashes and the plugin ABI version, with a
//!   canonical JSON encoding and ed25519 `sign`/`verify`.
//! * [`policy`] is the floor the caller supplies: trusted authors and the
//!   capability allowlist, plus the file-hash check. Every refusal reason has
//!   its own [`PluginError`] variant.
//! * [`sandbox`] probes bubblewrap, Landlock and seccomp and reports what the
//!   host has. Landlock and seccomp are detected, not enforced; only
//!   bubblewrap is wired to an exec today.
//! * [`run::run_plugin`] admits a plugin, then starts it under the best
//!   available backend, and refuses when there is none.
//! * [`host`] is the long-lived host runtime: it registers admitted plugins,
//!   keeps one sandboxed process per plugin, enforces a real wall-clock budget,
//!   and dispatches the typed [`hooks`] vocabulary in a deterministic order.
//!   Memory limits are cgroup-only and are refused rather than pretended.
//!
//! The host is a library; no daemon wiring exists yet.
//!
//! # Refuse by default
//!
//! No backend means no third-party plugin:
//!
//! ```no_run
//! use std::path::Path;
//!
//! use ed25519_dalek::SigningKey;
//! use ovvc_plugin::{
//!     Capability, CapabilitySet, PluginError, PluginManifest, PolicyFloor, SandboxSupport,
//!     SignedManifest, run_plugin,
//! };
//!
//! # fn main() -> Result<(), PluginError> {
//! let key = SigningKey::from_bytes(&[7u8; 32]);
//! let verifier = key.verifying_key();
//!
//! let mut manifest = PluginManifest::new(
//!     "hello",
//!     "0.1.0",
//!     &verifier,
//!     "plugin.sh",
//!     [Capability::ReadMessages].into_iter().collect::<CapabilitySet>(),
//! );
//! manifest.record_files(Path::new("/opt/ovvc/plugins/hello"))?;
//! let signed = SignedManifest::new(manifest, &key)?;
//!
//! let authors = [verifier];
//! let floor = PolicyFloor::new(&authors, CapabilitySet::all());
//!
//! // Admission runs before the backend check, so a plugin that cannot be
//! // admitted is refused first; a plugin that can be admitted but has no
//! // backend to run under is refused with `NoSandboxBackend`.
//! let refusal = run_plugin(
//!     &signed,
//!     Path::new("/opt/ovvc/plugins/hello"),
//!     &floor,
//!     &SandboxSupport::none(),
//! );
//! println!("refused: {refusal:?}");
//! # Ok(())
//! # }
//! ```
//!
//! # What this crate does not do
//!
//! It does not enforce Landlock or seccomp, it does not verify a guild-signed
//! allowlist document, and it does not manage a plugin directory. Callers merge
//! `ovvc_core::PluginPolicy` and the client floor into a [`PolicyFloor`] and
//! pass the result in.

mod hex;

pub mod capability;
pub mod error;
pub mod hooks;
pub mod host;
pub mod manifest;
pub mod policy;
pub mod run;
pub mod sandbox;

pub use capability::{Capability, CapabilitySet};
pub use error::{PluginError, Result};
pub use hooks::{
    DispatchOutcome, DispatchReport, HookGrants, HookKind, HookKindSet, HookReply, HookRequest,
    PluginDispatch, ReplyPayload, SkipReason,
};
pub use host::{HostConfig, PluginHost, RegisteredPlugin};
pub use manifest::{
    ABI_VERSION, MANIFEST_SIGNING_DOMAIN, PluginManifest, SignedManifest, file_hash,
};
pub use policy::{Admitted, PolicyFloor, admit};
pub use run::{RunOutcome, confine, run_plugin};
pub use sandbox::{Backend, BackendState, Sandbox, SandboxSupport};
