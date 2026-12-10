//! `ovvc-irc` binary: load `irc.toml`, attach the daemon, serve the listener.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use clap::Parser;
use ovvc_irc::config::Config;
use ovvc_irc::gateway::Gateway;
use ovvc_irc::server;
use ovvc_remote::{ConnectOptions, RemoteClient};

#[derive(Parser)]
#[command(name = "ovvc-irc", about = "IRCv3 gateway for ovvc", version)]
struct Cli {
    /// IRC gateway configuration (`irc.toml`).
    #[arg(
        long,
        env = "OVVC_IRC_CONFIG",
        default_value = "irc.toml",
        value_name = "FILE"
    )]
    config: PathBuf,

    /// ovvc data directory. Defaults to the platform data directory.
    #[arg(long, env = "OVVC_DATA_DIR", value_name = "DIR")]
    data_dir: Option<PathBuf>,

    /// Daemon Unix socket. Defaults to the per-user endpoint for the data dir.
    #[arg(long, env = "OVVC_SOCKET", value_name = "FILE")]
    socket: Option<PathBuf>,

    /// Never start a daemon; the gateway only attaches to a running one.
    #[arg(long)]
    no_spawn_daemon: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    let data_dir = match cli.data_dir.clone() {
        Some(dir) => dir,
        None => default_data_dir()
            .context("no --data-dir and no platform data directory is available")?,
    };
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("creating data directory {}", data_dir.display()))?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the tokio runtime")?;
    runtime.block_on(async move {
        let client = Arc::new(
            RemoteClient::attach(
                &data_dir,
                ConnectOptions {
                    spawn_daemon: !cli.no_spawn_daemon,
                    online: false,
                    endpoint: None,
                    socket: cli.socket.clone(),
                    config: None,
                    profile: None,
                    ..ConnectOptions::default()
                },
            )
            .with_context(|| {
                format!(
                    "attaching the IRC gateway to the daemon for {}",
                    data_dir.display()
                )
            })?,
        );
        let gateway = Arc::new(Gateway::new(client, config)?);
        server::serve(gateway).await
    })
}

fn default_data_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("org", "ovvc", "ovvc").map(|dirs| {
        #[cfg(windows)]
        {
            dirs.data_local_dir().to_path_buf()
        }
        #[cfg(not(windows))]
        {
            dirs.data_dir().to_path_buf()
        }
    })
}
