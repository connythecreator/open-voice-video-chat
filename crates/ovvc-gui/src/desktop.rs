//! The eframe shell: the desktop window, its viewport and its daemon.
//!
//! The multi-call `ovvc` front door calls [`run`] directly; the standalone
//! `ovvc-gui` bin is a thin wrapper.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::app::App;
use crate::startup::{Plugins, Startup};
use anyhow::Result;
use clap::Parser;
use eframe::egui;

/// The stable desktop identity. It must match `packaging/ovvc.desktop`: the
/// Wayland app id and the X11 `WM_CLASS` are what the shell uses to find the
/// entry, its icon and its display name.
pub(crate) const APP_ID: &str = "ovvc";
/// The X11 `WM_CLASS` class. X11 takes it from `argv[0]`, so the front door
/// presents this name when it opens the window; the standalone binary has it
/// already. It must match `StartupWMClass` in `packaging/ovvc.desktop`.
#[cfg(test)]
pub(crate) const STARTUP_WM_CLASS: &str = "ovvc-gui";
/// The name a task manager, dock or resource pane shows.
pub(crate) const APP_NAME: &str = "OVVC";

/// Name this process the way the desktop identity expects.
///
/// `/proc/<pid>/comm` is what process and resource panes list. The executable
/// is still `ovvc` or `ovvc-gui`; only the visible name changes, so a debug
/// run does not look like a stray build artifact.
#[cfg(target_os = "linux")]
fn set_process_name(name: &str) {
    use std::ffi::CString;
    let Ok(name) = CString::new(name) else {
        return;
    };
    // Safety: `prctl(PR_SET_NAME, ...)` reads a NUL-terminated string and
    // copies it into the kernel task name; it has no other precondition.
    unsafe {
        libc::prctl(libc::PR_SET_NAME, name.as_ptr() as libc::c_ulong, 0, 0, 0);
    }
}

#[cfg(not(target_os = "linux"))]
fn set_process_name(_name: &str) {}

/// The window icon is the same brand asset family as the tray mark, so the
/// title bar and the tray cannot drift apart.
pub(crate) fn window_icon() -> std::sync::Arc<egui::IconData> {
    let icons = crate::brand_icons::WINDOW_ICONS;
    let icon = icons
        .iter()
        .find(|icon| icon.size == 128)
        .unwrap_or(&icons[0]);
    std::sync::Arc::new(egui::IconData {
        rgba: icon.rgba.to_vec(),
        width: icon.size,
        height: icon.size,
    })
}
use ovvc_ipc::{Endpoint, endpoint_ready};

#[derive(Debug, Parser)]
#[command(name = "ovvc-gui", version, about = "Desktop client for ovvc")]
struct Args {
    /// Data directory used by the daemon. The GUI never opens the store.
    #[arg(long, env = "OVVC_DATA_DIR")]
    data_dir: Option<PathBuf>,

    /// Daemon socket. Defaults to the per-user runtime path on Unix.
    #[arg(long, env = "OVVC_SOCKET")]
    socket: Option<PathBuf>,

    /// Daemon endpoint: `unix:/path` or `pipe:\\.\pipe\name`. Overrides
    /// `--socket` and defaults to the per-user endpoint.
    #[arg(long, env = "OVVC_ENDPOINT")]
    endpoint: Option<String>,

    /// Read configuration from this file instead of the user config file.
    /// Forwarded to a daemon this process starts.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,

    /// Apply this named profile from <config-dir>/profiles. Forwarded to a
    /// daemon this process starts.
    #[arg(long, env = "OVVC_PROFILE", value_name = "NAME")]
    profile: Option<String>,

    /// Resolve the configuration, data directory and socket, print them as
    /// `data_dir=...` and `socket=...`, then exit without opening a window.
    #[arg(long)]
    print_paths: bool,

    /// Do not start `ovvc-daemon` when nothing is listening.
    #[arg(long)]
    no_spawn_daemon: bool,

    /// Write one frame of the real window to this PNG, then exit. Useful
    /// for verifying the rendered UI on compositors that hide window
    /// pixels from external screen capture.
    #[arg(long)]
    screenshot: Option<PathBuf>,

    /// Write one frame of the startup load surface to this PNG, then
    /// exit. Pair with `--no-spawn-daemon` and a socket that is not
    /// listening to keep the gate on screen long enough to capture it.
    #[arg(long, value_name = "FILE", conflicts_with = "screenshot")]
    screenshot_startup: Option<PathBuf>,
}

/// Load every configuration layer with this process's explicit overrides.
///
/// This runs before the window is created, because the same configuration
/// chooses the store and socket the window attaches to. A broken config is
/// reported instead of silently pointing the GUI at the platform default.
pub fn run() -> Result<()> {
    run_from(std::env::args_os())
}

/// Open the window with explicit arguments; the first item is `argv[0]`.
pub fn run_from<I, T>(args: I) -> Result<()>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    set_process_name(APP_ID);
    let args = Args::parse_from(args);
    let loaded = ovvc_frontend::setup::load_config(
        args.config.clone(),
        args.profile.clone(),
        args.data_dir.clone(),
        args.socket.clone(),
    )?;
    let config = loaded.config;
    let client_config = Some(config.client.clone());
    let plugin_policy = Plugins {
        allowed: config.plugins.allowed.len(),
    };
    let data_dir = ovvc_frontend::setup::data_dir(config.data_dir.as_deref())?;
    // Read the layout before the daemon opens (and migrates) the store, so the
    // load surface can say that an update is in progress.
    let data_migrating = ovvc_core::data_format::needs_migration(&data_dir).unwrap_or(false);
    let data_from = ovvc_core::data_format::read(&data_dir).ok().flatten();
    let endpoint = ovvc_frontend::setup::endpoint(
        args.endpoint.as_deref(),
        config.endpoint.as_deref(),
        config.socket.as_deref(),
        &data_dir,
    )?;

    if args.print_paths {
        println!("data_dir={}", data_dir.display());
        println!(
            "socket={}",
            endpoint
                .as_path()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "-".to_string())
        );
        println!("endpoint={endpoint}");
        return Ok(());
    }

    if !args.no_spawn_daemon && !endpoint_ready(&endpoint, Duration::from_millis(600)) {
        spawn_daemon(
            &data_dir,
            &endpoint,
            args.config.as_deref(),
            args.profile.as_deref(),
        );
    }

    let screenshot = args.screenshot;
    let startup_screenshot = args.screenshot_startup;
    // The load surface is a small borderless window. A main-window
    // screenshot is a verification path that skips the gate and opens at
    // the real size; a load-surface screenshot keeps the gate.
    let loading_window = screenshot.is_none() || startup_screenshot.is_some();
    let viewport = if loading_window {
        egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_app_id(APP_ID)
            .with_inner_size([380.0, 244.0])
            .with_min_inner_size([380.0, 244.0])
            .with_resizable(true)
            .with_decorations(false)
            .with_icon(window_icon())
    } else {
        egui::ViewportBuilder::default()
            .with_title(APP_NAME)
            .with_app_id(APP_ID)
            .with_inner_size([1180.0, 760.0])
            // The design's 760x480 is a comfortable target, not a floor
            // for tiling: a tiled half or quarter must still draw.
            .with_min_inner_size([360.0, 240.0])
            .with_icon(window_icon())
    };
    let options = eframe::NativeOptions {
        viewport,
        renderer: eframe::Renderer::Wgpu,
        ..Default::default()
    };
    let endpoint_for_app = endpoint.clone();
    let startup = if screenshot.is_some() {
        Startup::disabled()
    } else {
        Startup::with_data(plugin_policy, Instant::now(), data_migrating, data_from)
    };
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(move |context| {
            let mut app = App::new(context, endpoint_for_app, client_config, startup);
            if let Some(path) = screenshot {
                app.screenshot_to(path);
            }
            if let Some(path) = startup_screenshot {
                app.startup_screenshot_to(path);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|error| anyhow::anyhow!("eframe: {error}"))
}

/// Start the sibling daemon binary. The GUI stays usable if this fails; it
/// simply shows the offline onboarding screen instead.
fn spawn_daemon(
    data_dir: &Path,
    endpoint: &Endpoint,
    config: Option<&Path>,
    profile: Option<&str>,
) {
    let (binary, via_front_door) = daemon_launch_target(std::env::current_exe().ok().as_deref());
    let mut command = std::process::Command::new(&binary);
    // A one-file install re-enters the same binary with the daemon word; a
    // dedicated daemon binary must not receive it.
    if via_front_door {
        command.arg("daemon");
    }
    command
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--endpoint")
        .arg(endpoint.to_string());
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
        // A daemon that exits on a bad config or a busy store explains itself
        // in its log. Inheriting stderr would tie the daemon's lifetime to this
        // window's terminal pipe, and a launched-from-a-capture case would
        // never see end-of-file after the window closed.
        .stderr(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(ovvc_ipc::daemon_log_path(data_dir))
                .map(std::process::Stdio::from)
                .unwrap_or_else(|_| std::process::Stdio::null()),
        )
        .spawn()
    {
        Ok(_) => {
            let _ = endpoint_ready(endpoint, Duration::from_secs(3));
        }
        Err(error) => {
            eprintln!(
                "ovvc-gui: could not start {}: {error}; start the daemon yourself",
                binary.display()
            );
        }
    }
}

/// Which executable should own the daemon for this window.
///
/// The multi-call front door re-enters itself with the `daemon` word, so the
/// daemon can never be an older build than the window. A dedicated
/// `ovvc-gui` binary uses its sibling `ovvc-daemon` when it exists, then a
/// sibling `ovvc` front door. It must never re-exec itself with a `daemon`
/// word: `ovvc-gui` has no such component, so a debug run with no built
/// daemon would exit on an unknown argument and leave no tray.
fn daemon_launch_target(current: Option<&Path>) -> (PathBuf, bool) {
    let daemon = format!("ovvc-daemon{}", std::env::consts::EXE_SUFFIX);
    let Some(exe) = current else {
        return (PathBuf::from(daemon), false);
    };
    let sibling = exe
        .parent()
        .map(|parent| parent.join(&daemon))
        .filter(|path| path.is_file());
    let front = exe
        .parent()
        .map(|parent| parent.join(format!("ovvc{}", std::env::consts::EXE_SUFFIX)))
        .filter(|path| path.is_file());
    choose_daemon_target(exe, sibling, front)
}

/// The pure part of [`daemon_launch_target`], so the debug fallback is testable.
fn choose_daemon_target(
    current: &Path,
    sibling: Option<PathBuf>,
    front: Option<PathBuf>,
) -> (PathBuf, bool) {
    if is_front_door(current) {
        return (current.to_path_buf(), true);
    }
    if let Some(sibling) = sibling {
        return (sibling, false);
    }
    if let Some(front) = front {
        return (front, true);
    }
    (
        PathBuf::from(format!("ovvc-daemon{}", std::env::consts::EXE_SUFFIX)),
        false,
    )
}

/// Whether this executable is the multi-call `ovvc` front door.
fn is_front_door(exe: &Path) -> bool {
    exe.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("ovvc"))
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn the_desktop_entry_matches_the_window_identity() {
        let desktop = include_str!("../../../packaging/ovvc.desktop");
        assert!(desktop.contains(&format!("Name={APP_NAME}")));
        assert!(desktop.contains(&format!("StartupWMClass={STARTUP_WM_CLASS}")));
        assert!(desktop.contains("Icon=ovvc"));
    }

    #[test]
    fn a_standalone_gui_never_reexecs_itself_as_a_daemon() {
        let gui = Path::new("/tmp/ovvc-gui");
        let (binary, via_front_door) = choose_daemon_target(gui, None, None);
        assert_eq!(
            binary,
            PathBuf::from(format!("ovvc-daemon{}", std::env::consts::EXE_SUFFIX))
        );
        assert!(!via_front_door);
        assert_ne!(binary.as_path(), gui);

        let (binary, via_front_door) =
            choose_daemon_target(gui, None, Some(PathBuf::from("/tmp/ovvc")));
        assert_eq!(binary, PathBuf::from("/tmp/ovvc"));
        assert!(via_front_door);
    }

    #[test]
    fn the_front_door_reenters_itself() {
        let front = Path::new("/tmp/ovvc");
        let (binary, via_front_door) = choose_daemon_target(front, None, None);
        assert_eq!(binary, front);
        assert!(via_front_door);
    }
}
