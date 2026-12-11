//! Starting a plugin process.
//!
//! Two rules hold here and neither is negotiable by the plugin:
//!
//! * nothing executes before [`crate::policy::admit`] has verified the
//!   signature, the author's trust, the capability allowlist and every file
//!   hash, so an unsigned or tampered plugin never reaches an `exec`;
//! * a third-party plugin never executes without a backend that can contain
//!   it. If [`SandboxSupport::best`] returns `None`, the call fails with
//!   [`crate::PluginError::NoSandboxBackend`] and the plugin stays unrun.

use std::path::Path;
use std::process::ExitStatus;

use crate::error::{PluginError, Result};
use crate::manifest::SignedManifest;
use crate::policy::{PolicyFloor, admit};
use crate::sandbox::SandboxSupport;

/// What a completed plugin process produced.
#[derive(Debug, Clone)]
pub struct RunOutcome {
    /// The process exit status, so a non-zero exit is a value and not an
    /// error.
    pub status: ExitStatus,
    /// Captured standard output, lossily decoded as UTF-8.
    pub stdout: String,
    /// Captured standard error, lossily decoded as UTF-8.
    pub stderr: String,
}

/// Admit and run a third-party plugin under the best available sandbox.
///
/// This crate has no unconfined path. The daemon's built-in engines are not
/// plugins and never reach this function, so a plugin that cannot be admitted
/// and confined is simply refused.
pub fn run_plugin(
    signed: &SignedManifest,
    dir: &Path,
    floor: &PolicyFloor<'_>,
    support: &SandboxSupport,
) -> Result<RunOutcome> {
    let admitted = admit(&signed.manifest, &signed.signature, dir, floor)?;

    let Some(sandbox) = support.best() else {
        return Err(PluginError::NoSandboxBackend);
    };
    for capability in admitted.capabilities.iter() {
        if !sandbox.grants(capability) {
            return Err(PluginError::CapabilityNotGrantable {
                backend: sandbox.backend(),
                capability,
            });
        }
    }

    let output = sandbox
        .command(&admitted.dir, &admitted.entrypoint)
        .output()?;

    Ok(RunOutcome {
        status: output.status,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}
