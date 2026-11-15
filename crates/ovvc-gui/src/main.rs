//! `ovvc-gui`: an egui client that attaches to the local daemon.

#[cfg(feature = "desktop")]
mod main {
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result};
    use clap::Parser;
    use eframe::egui;
    use ovvc_gui::app::App;
    use ovvc_ipc::{default_data_dir, default_socket_path};

    #[derive(Debug, Parser)]
    #[command(name = "ovvc-gui", version, about = "Desktop client for ovvc")]
    struct Args {
        /// Data directory used by the daemon. The GUI never opens the store.
        #[arg(long, env = "OVVC_DATA_DIR")]
        data_dir: Option<PathBuf>,

        /// Daemon socket. Defaults to the per-user runtime path.
        #[arg(long, env = "OVVC_SOCKET")]
        socket: Option<PathBuf>,

        /// Read configuration from this file instead of the user config file.
        /// Forwarded to a daemon this process starts.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,

        /// Apply this named profile from <config-dir>/profiles. Forwarded to a
        /// daemon this process starts.
        #[arg(long, env = "OVVC_PROFILE", value_name = "NAME")]
        profile: Option<String>,

        /// Do not start `ovvc-daemon` when nothing is listening.
        #[arg(long)]
        no_spawn_daemon: bool,

        /// Write one frame of the real window to this PNG, then exit. Useful
        /// for verifying the rendered UI on compositors that hide window
        /// pixels from external screen capture.
        #[arg(long)]
        screenshot: Option<PathBuf>,
    }

    /// Read the client presentation settings, which choose the theme.
    ///
    /// A configuration problem is not fatal for the window: it prints a
    /// warning and the theme falls back to `theme.toml` or the built-in palette.
    fn load_client_config(args: &Args) -> Option<ovvc_config::ClientConfig> {
        let paths = match ovvc_config::ConfigPaths::discover() {
            Ok(paths) => paths,
            Err(error) => {
                eprintln!("ovvc-gui: locating configuration: {error} (using theme.toml)");
                return None;
            }
        };
        let overrides = ovvc_config::Overrides {
            config: args.config.clone(),
            profile: args.profile.clone(),
            ..ovvc_config::Overrides::default()
        };
        match ovvc_config::load(&paths, overrides) {
            Ok(loaded) => Some(loaded.config.client),
            Err(error) => {
                eprintln!("ovvc-gui: configuration: {error} (using theme.toml)");
                None
            }
        }
    }

    pub fn run() -> Result<()> {
        let args = Args::parse();
        // Read the presentation settings before any arg field is moved.
        let client_config = load_client_config(&args);
        let data_dir = match args.data_dir {
            Some(dir) => dir,
            None => default_data_dir().context("could not determine a per-user data directory")?,
        };
        let socket = args
            .socket
            .unwrap_or_else(|| default_socket_path(&data_dir));

        if !args.no_spawn_daemon && !wait_for_socket(&socket, Duration::from_millis(600)) {
            spawn_daemon(
                &data_dir,
                &socket,
                args.config.as_deref(),
                args.profile.as_deref(),
            );
        }

        let options = eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_title("ovvc")
                .with_inner_size([1180.0, 760.0])
                .with_min_inner_size([760.0, 480.0]),
            renderer: eframe::Renderer::Wgpu,
            ..Default::default()
        };
        let socket_for_app = socket.clone();
        let screenshot = args.screenshot;
        eframe::run_native(
            "ovvc",
            options,
            Box::new(move |context| {
                let mut app = App::new(context, socket_for_app, client_config);
                if let Some(path) = screenshot {
                    app.screenshot_to(path);
                }
                Ok(Box::new(app))
            }),
        )
        .map_err(|error| anyhow::anyhow!("eframe: {error}"))
    }

    fn wait_for_socket(socket: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if std::os::unix::net::UnixStream::connect(socket).is_ok() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Start the sibling daemon binary. The GUI stays usable if this fails; it
    /// simply shows the offline onboarding screen instead.
    fn spawn_daemon(data_dir: &Path, socket: &Path, config: Option<&Path>, profile: Option<&str>) {
        let sibling = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|parent| parent.join("ovvc-daemon")));
        let binary = match sibling.filter(|path| path.is_file()) {
            Some(path) => path,
            None => PathBuf::from("ovvc-daemon"),
        };
        let mut command = std::process::Command::new(&binary);
        command
            .arg("--data-dir")
            .arg(data_dir)
            .arg("--socket")
            .arg(socket);
        // A daemon started from this window reads the same configuration and
        // profile the window was given, so `--config` is not silently lost.
        if let Some(config) = config {
            command.arg("--config").arg(config);
        }
        if let Some(profile) = profile {
            command.arg("--profile").arg(profile);
        }
        match command
            // Opening the GUI means the person wants to be reachable. The
            // daemon resumes whatever was online last time, and connects any
            // guild it has no record for on an ephemeral port, so the status
            // bar comes up net:online on its own.
            .arg("--online")
            // The notifier is a runtime opt-in on the daemon, and the GUI's
            // "desktop notifications" toggle only has an effect when one is
            // running. The daemon still checks the stored preference per event,
            // so turning the toggle off stops the popups immediately.
            .arg("--notify")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(_) => {
                let _ = wait_for_socket(socket, Duration::from_secs(3));
            }
            Err(error) => {
                eprintln!(
                    "ovvc-gui: could not start {}: {error}; start the daemon yourself",
                    binary.display()
                );
            }
        }
    }
}

#[cfg(feature = "desktop")]
fn main() -> anyhow::Result<()> {
    main::run()
}

#[cfg(not(feature = "desktop"))]
fn main() {
    eprintln!("ovvc-gui was built without the `desktop` feature");
}
