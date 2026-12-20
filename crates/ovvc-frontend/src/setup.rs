//! Startup helpers shared by the GUI and TUI binaries.
//!
//! Both frontends resolve the same layered configuration, data directory and
//! control endpoint before they open a window or a terminal. Keeping the three
//! steps here means a path or endpoint rule is changed once.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ovvc_config::{ConfigPaths, LoadedConfig, Overrides, load};
use ovvc_ipc::Endpoint;

/// Load every configuration layer with the values this process named.
pub fn load_config(
    config: Option<PathBuf>,
    profile: Option<String>,
    data_dir: Option<PathBuf>,
    socket: Option<PathBuf>,
) -> Result<LoadedConfig> {
    let paths = ConfigPaths::discover().context("locating configuration")?;
    let overrides = Overrides {
        config,
        profile,
        data_dir,
        socket,
        endpoint: None,
        theme: None,
    };
    load(&paths, overrides).context("loading configuration")
}

/// The data directory: the configured value, then the platform default.
pub fn data_dir(configured: Option<&Path>) -> Result<PathBuf> {
    configured.map_or_else(
        || ovvc_ipc::default_data_dir().context("could not determine a per-user data directory"),
        |path| Ok(path.to_path_buf()),
    )
}

/// The control endpoint: the explicit flag, then the configured endpoint, then
/// the configured socket, then the per-user default. A transport this build
/// cannot open fails here instead of opening a frontend that can never reach
/// its daemon.
pub fn endpoint(
    explicit: Option<&str>,
    configured: Option<&str>,
    socket: Option<&Path>,
    data_dir: &Path,
) -> Result<Endpoint> {
    let explicit = match explicit {
        Some(raw) => Some(
            raw.parse::<Endpoint>()
                .with_context(|| format!("parsing --endpoint {raw:?}"))?,
        ),
        None => None,
    };
    let configured = match configured {
        Some(raw) => Some(
            raw.parse::<Endpoint>()
                .with_context(|| format!("parsing the configured endpoint {raw:?}"))?,
        ),
        None => None,
    };
    let endpoint = ovvc_ipc::resolve_endpoint(data_dir, explicit.or(configured), socket);
    ovvc_ipc::require_supported(&endpoint).map_err(|error| anyhow::anyhow!(error))?;
    Ok(endpoint)
}
