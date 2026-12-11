//! Sandbox backend detection, and the one profile that actually contains a
//! process today.
//!
//! # Detection is not enforcement
//!
//! This module reports what the host *has*. Only `bubblewrap` is wired to an
//! actual exec in [`crate::run_plugin`]; Landlock and seccomp are reported and
//! nothing more. Enforcing Landlock needs a `landlock_create_ruleset` /
//! `landlock_add_rule` / `landlock_restrict_self` syscall wrapper in the child
//! before exec, and enforcing seccomp needs a `prctl`/`seccomp` filter
//! installed the same way. Until those exist, a host whose only confinement is
//! Landlock or seccomp has **no** usable backend, and
//! [`SandboxSupport::best`] correctly returns `None` there.
//!
//! # Selection order
//!
//! [`SandboxSupport::best`] walks this list and returns the first entry that is
//! available:
//!
//! 1. [`Sandbox::Bubblewrap`], which unshares namespaces and mounts a
//!    read-only root;
//! 2. no backend at all, in which case a third-party plugin is refused.
//!
//! Landlock and seccomp will be inserted after bubblewrap once they can be
//! enforced, because bubblewrap already gives the stronger default: no
//! network, a private `/tmp`, and a fresh PID/IPC/UTS namespace.

use std::fmt;
use std::path::Path;
use std::process::Command;

use crate::capability::Capability;

/// Where the kernel lists the active LSMs.
pub const LSM_PATH: &str = "/sys/kernel/security/lsm";

/// Where a process reports its seccomp mode.
pub const STATUS_PATH: &str = "/proc/self/status";

/// A confinement mechanism this crate knows how to probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Backend {
    /// `bwrap`, the unprivileged namespace sandbox.
    Bubblewrap,
    /// The kernel's Landlock LSM.
    Landlock,
    /// The kernel's seccomp filter interface.
    Seccomp,
}

impl Backend {
    /// Every backend, in probe order.
    pub const ALL: [Self; 3] = [Self::Bubblewrap, Self::Landlock, Self::Seccomp];

    /// The name used in errors and in the support report.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bubblewrap => "bubblewrap",
            Self::Landlock => "landlock",
            Self::Seccomp => "seccomp",
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Whether one mechanism is present, with the evidence for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendState {
    /// The mechanism is present on this host. For Landlock and seccomp this
    /// means the kernel exposes it, not that this crate enforces it.
    Available {
        /// The version, list or mode that was observed.
        detail: String,
    },
    /// The mechanism is absent, with the reason it could not be found.
    Unavailable {
        /// Why the probe failed.
        reason: String,
    },
}

impl BackendState {
    /// Whether the mechanism is present.
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available { .. })
    }

    /// The evidence, when present.
    pub fn detail(&self) -> Option<&str> {
        match self {
            Self::Available { detail } => Some(detail),
            Self::Unavailable { .. } => None,
        }
    }

    /// The refusal reason, when absent.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Unavailable { reason } => Some(reason),
            Self::Available { .. } => None,
        }
    }
}

impl fmt::Display for BackendState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Available { detail } => write!(f, "available ({detail})"),
            Self::Unavailable { reason } => write!(f, "unavailable ({reason})"),
        }
    }
}

/// What this host can and cannot confine a plugin with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSupport {
    /// `bwrap --version` and the flags the profile needs.
    pub bubblewrap: BackendState,
    /// Whether `landlock` appears in the kernel LSM list.
    pub landlock: BackendState,
    /// The `Seccomp:` mode reported for this process.
    pub seccomp: BackendState,
}

impl SandboxSupport {
    /// Probe this host.
    pub fn detect() -> Self {
        Self {
            bubblewrap: probe_bubblewrap(),
            landlock: probe_landlock(),
            seccomp: probe_seccomp(),
        }
    }

    /// Report every mechanism as unavailable.
    ///
    /// This is the injectable "no backend" value. It is a plain constructor
    /// rather than an environment variable so production code cannot be talked
    /// out of its sandbox by a stray variable.
    pub fn none() -> Self {
        let reason = "forced to none by the caller".to_string();
        Self {
            bubblewrap: BackendState::Unavailable {
                reason: reason.clone(),
            },
            landlock: BackendState::Unavailable {
                reason: reason.clone(),
            },
            seccomp: BackendState::Unavailable { reason },
        }
    }

    /// The state of one backend.
    pub fn state(&self, backend: Backend) -> &BackendState {
        match backend {
            Backend::Bubblewrap => &self.bubblewrap,
            Backend::Landlock => &self.landlock,
            Backend::Seccomp => &self.seccomp,
        }
    }

    /// The backend to run a plugin under, in the documented order.
    ///
    /// Only mechanisms that can contain an exec are candidates; detection-only
    /// backends are deliberately excluded. `None` means no third-party plugin
    /// may run.
    pub fn best(&self) -> Option<Sandbox> {
        if self.bubblewrap.is_available() {
            return Some(Sandbox::Bubblewrap);
        }
        None
    }
}

impl fmt::Display for SandboxSupport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for backend in Backend::ALL {
            writeln!(f, "{backend}: {}", self.state(backend))?;
        }
        match self.best() {
            Some(sandbox) => write!(f, "best: {}", sandbox.backend()),
            None => f.write_str("best: none"),
        }
    }
}

/// A backend that can actually run a plugin process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sandbox {
    /// Unprivileged namespaces and a read-only root via `bwrap`.
    Bubblewrap,
}

impl Sandbox {
    /// The backend this profile belongs to.
    pub const fn backend(self) -> Backend {
        match self {
            Self::Bubblewrap => Backend::Bubblewrap,
        }
    }

    /// Whether this profile can honour `capability`.
    ///
    /// The bubblewrap profile has no network namespace and mounts the plugin
    /// directory read-only, so it cannot grant [`Capability::Network`] or
    /// [`Capability::Storage`]. Refusing here keeps the host from claiming a
    /// capability it does not deliver; a networked plugin or one with durable
    /// state needs a backend (or a per-plugin data directory) that this
    /// increment does not have.
    ///
    /// The remaining capabilities are IPC-level declarations the daemon
    /// honours (or not) over its own channel, not OS-level rights this profile
    /// grants or withholds.
    pub const fn grants(self, capability: Capability) -> bool {
        match self {
            Self::Bubblewrap => !matches!(capability, Capability::Network | Capability::Storage),
        }
    }

    /// Build the `bwrap` command for one plugin.
    ///
    /// The profile is fixed: no network, a read-only host root, a private
    /// `/tmp`, fresh PID, IPC, UTS and cgroup namespaces, a fresh `/proc` and
    /// `/dev`, a cleared environment, and the plugin directory as the only
    /// working directory. `--die-with-parent` ties the plugin's lifetime to
    /// this process.
    ///
    /// The plugin directory is bound onto itself after the private `/tmp` so a
    /// plugin installed under `/tmp` still exists inside the sandbox. That
    /// bind is also the only host path named explicitly; everything else is
    /// read-only through `--ro-bind / /`.
    pub fn command(self, dir: &Path, entrypoint: &Path) -> Command {
        let mut command = Command::new("bwrap");
        command
            .arg("--unshare-all")
            .arg("--die-with-parent")
            .arg("--unshare-net")
            .arg("--unshare-pid")
            .arg("--unshare-ipc")
            .arg("--unshare-uts")
            .arg("--cap-drop")
            .arg("ALL")
            .arg("--ro-bind")
            .arg("/")
            .arg("/")
            .arg("--tmpfs")
            .arg("/tmp")
            .arg("--proc")
            .arg("/proc")
            .arg("--dev")
            .arg("/dev")
            .arg("--ro-bind")
            .arg(dir)
            .arg(dir)
            .arg("--clearenv")
            .arg("--setenv")
            .arg("PATH")
            .arg("/usr/bin:/bin")
            .arg("--chdir")
            .arg(dir)
            .arg("--")
            .arg(entrypoint);
        command
    }
}

fn probe_bubblewrap() -> BackendState {
    let version = match Command::new("bwrap").arg("--version").output() {
        Ok(output) if output.status.success() => {
            let text = String::from_utf8_lossy(&output.stdout);
            let first = text.lines().next().unwrap_or("").trim().to_string();
            if first.is_empty() {
                "bubblewrap (version unknown)".to_string()
            } else {
                first
            }
        }
        Ok(output) => {
            return BackendState::Unavailable {
                reason: format!("bwrap --version exited with {}", output.status),
            };
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return BackendState::Unavailable {
                reason: "bwrap is not on PATH".to_string(),
            };
        }
        Err(error) => {
            return BackendState::Unavailable {
                reason: format!("bwrap --version failed: {error}"),
            };
        }
    };

    match Command::new("bwrap").arg("--help").output() {
        Ok(output) => {
            let mut help = String::from_utf8_lossy(&output.stdout).into_owned();
            help.push_str(&String::from_utf8_lossy(&output.stderr));
            let missing: Vec<&str> = ["--unshare-all", "--die-with-parent"]
                .into_iter()
                .filter(|flag| !help.contains(flag))
                .collect();
            if missing.is_empty() {
                BackendState::Available {
                    detail: format!("{version}; --unshare-all and --die-with-parent present"),
                }
            } else {
                BackendState::Unavailable {
                    reason: format!("{version} does not list {}", missing.join(", ")),
                }
            }
        }
        Err(error) => BackendState::Unavailable {
            reason: format!("bwrap --help failed: {error}"),
        },
    }
}

fn probe_landlock() -> BackendState {
    let list = match std::fs::read_to_string(LSM_PATH) {
        Ok(list) => list,
        Err(error) => {
            return BackendState::Unavailable {
                reason: format!("cannot read {LSM_PATH}: {error}"),
            };
        }
    };
    let list = list.trim();
    if list.split(',').any(|name| name.trim() == "landlock") {
        BackendState::Available {
            detail: format!("landlock listed in {LSM_PATH}"),
        }
    } else {
        BackendState::Unavailable {
            reason: format!("landlock is not listed in {LSM_PATH}"),
        }
    }
}

fn probe_seccomp() -> BackendState {
    let status = match std::fs::read_to_string(STATUS_PATH) {
        Ok(status) => status,
        Err(error) => {
            return BackendState::Unavailable {
                reason: format!("cannot read {STATUS_PATH}: {error}"),
            };
        }
    };
    let Some(value) = status
        .lines()
        .find_map(|line| line.strip_prefix("Seccomp:"))
        .map(str::trim)
    else {
        return BackendState::Unavailable {
            reason: format!("no Seccomp field in {STATUS_PATH}"),
        };
    };
    let mode = match value {
        "0" => "Seccomp: 0 (no filter installed in this process)",
        "1" => "Seccomp: 1 (strict mode)",
        "2" => "Seccomp: 2 (filter mode)",
        "3" => "Seccomp: 3 (filter mode with TSYNC)",
        other => {
            return BackendState::Unavailable {
                reason: format!("unrecognised Seccomp mode {other:?}"),
            };
        }
    };
    BackendState::Available {
        detail: mode.to_string(),
    }
}
