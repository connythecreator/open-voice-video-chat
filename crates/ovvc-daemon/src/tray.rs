//! Optional system tray icon for the daemon.
//!
//! The tray uses the freedesktop/KDE StatusNotifierItem protocol through
//! [`ksni`], which talks over the session DBus. It is built as an async task so
//! a missing DBus or tray host only logs an error and never delays or crashes
//! the daemon. Headless runs never start it because `--tray` is required.

#[cfg(feature = "tray")]
mod enabled {
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Arc;

    use ksni::TrayMethods;
    use tokio::sync::{broadcast, watch};

    use crate::daemon::Daemon;

    /// The tray menu's disabled status line.
    fn status_label(peers: usize) -> String {
        let noun = if peers == 1 { "peer" } else { "peers" };
        format!(
            "{peers} {noun}  |  ovvc-daemon {}",
            env!("CARGO_PKG_VERSION")
        )
    }

    pub struct OvvcTray {
        peers: usize,
        shutdown: watch::Sender<bool>,
        data_dir: PathBuf,
        socket: PathBuf,
    }

    impl OvvcTray {
        /// Start the GUI against this daemon. If the binary cannot be found or
        /// spawned, the menu item is a no-op apart from a log line.
        fn open_gui(&self) {
            let binary = gui_binary();
            match Command::new(&binary)
                .arg("--data-dir")
                .arg(&self.data_dir)
                .arg("--socket")
                .arg(&self.socket)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                Ok(_) => {}
                Err(error) => eprintln!(
                    "ovvc-daemon: could not open the GUI ({}): {error}",
                    binary.display()
                ),
            }
        }
    }

    impl ksni::Tray for OvvcTray {
        fn id(&self) -> String {
            "ovvc-daemon".to_string()
        }

        fn title(&self) -> String {
            format!("ovvc-daemon {}", env!("CARGO_PKG_VERSION"))
        }

        fn icon_name(&self) -> String {
            "utilities-terminal".to_string()
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.open_gui();
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::StandardItem;
            vec![
                StandardItem {
                    label: "Open ovvc".to_string(),
                    icon_name: "utilities-terminal".to_string(),
                    activate: Box::new(|tray: &mut Self| tray.open_gui()),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: status_label(self.peers),
                    enabled: false,
                    ..Default::default()
                }
                .into(),
                ksni::MenuItem::Separator,
                StandardItem {
                    label: "Quit".to_string(),
                    icon_name: "application-exit".to_string(),
                    activate: Box::new(|tray: &mut Self| {
                        let _ = tray.shutdown.send(true);
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    /// Resolve the GUI binary: `OVVC_GUI`, then a sibling of this executable,
    /// then `ovvc-gui` on `PATH`.
    fn gui_binary() -> PathBuf {
        if let Some(path) = std::env::var_os("OVVC_GUI") {
            return PathBuf::from(path);
        }
        if let Some(sibling) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|parent| parent.join("ovvc-gui")))
            .filter(|path| path.is_file())
        {
            return sibling;
        }
        PathBuf::from("ovvc-gui")
    }

    /// Create the tray in a background task and keep the handle alive for the
    /// daemon's lifetime.
    pub fn start(
        data_dir: PathBuf,
        socket: PathBuf,
        shutdown: watch::Sender<bool>,
        daemon: Arc<Daemon>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        let mut shutdown_rx = shutdown.subscribe();
        Some(tokio::spawn(async move {
            let tray = OvvcTray {
                peers: daemon.peer_count(),
                shutdown,
                data_dir,
                socket,
            };
            let handle = match tray.spawn().await {
                Ok(handle) => handle,
                Err(error) => {
                    eprintln!("ovvc-daemon: system tray unavailable: {error}");
                    return;
                }
            };

            let mut events = daemon.subscribe();
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow_and_update() {
                            let _ = handle.shutdown().await;
                            return;
                        }
                    }
                    event = events.recv() => match event {
                        Ok(
                            ovvc_ipc::DaemonEvent::PeerConnected { .. }
                            | ovvc_ipc::DaemonEvent::PeerDisconnected { .. }
                            | ovvc_ipc::DaemonEvent::Synced { .. },
                        ) => {
                            let peers = daemon.peer_count();
                            let _ = handle.update(move |tray| tray.peers = peers).await;
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => return,
                    },
                }
            }
        }))
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn tray(peers: usize) -> OvvcTray {
            let (shutdown, _) = watch::channel(false);
            OvvcTray {
                peers,
                shutdown,
                data_dir: PathBuf::from("/tmp/ovvc"),
                socket: PathBuf::from("/tmp/ovvc/daemon.sock"),
            }
        }

        #[test]
        fn status_label_reports_peer_count_and_version() {
            assert!(status_label(0).contains("0 peers"));
            assert!(status_label(1).contains("1 peer"));
            assert!(status_label(1).contains(env!("CARGO_PKG_VERSION")));
        }

        #[test]
        fn menu_has_open_a_disabled_status_line_and_quit() {
            let tray = tray(3);
            let menu = ksni::Tray::menu(&tray);
            assert_eq!(menu.len(), 4);

            match &menu[0] {
                ksni::MenuItem::Standard(item) => {
                    assert_eq!(item.label, "Open ovvc");
                    assert!(item.enabled);
                }
                _ => panic!("the first item should be the Open entry"),
            }
            match &menu[1] {
                ksni::MenuItem::Standard(item) => {
                    assert_eq!(item.label, status_label(3));
                    assert!(!item.enabled, "the status line must not be clickable");
                }
                _ => panic!("the second item should be the status line"),
            }
            assert!(matches!(&menu[2], ksni::MenuItem::Separator));
            match &menu[3] {
                ksni::MenuItem::Standard(item) => assert_eq!(item.label, "Quit"),
                _ => panic!("the last item should be Quit"),
            }
        }

        #[test]
        fn quit_sends_the_shutdown_signal() {
            let mut tray = tray(0);
            let mut shutdown = tray.shutdown.subscribe();
            let activate = match ksni::Tray::menu(&tray).pop() {
                Some(ksni::MenuItem::Standard(item)) => item.activate,
                _ => panic!("the last item should be Quit"),
            };
            activate(&mut tray);
            assert!(*shutdown.borrow_and_update());
        }
    }
}

#[cfg(not(feature = "tray"))]
pub fn start(
    _data_dir: std::path::PathBuf,
    _socket: std::path::PathBuf,
    _shutdown: tokio::sync::watch::Sender<bool>,
    _daemon: std::sync::Arc<crate::daemon::Daemon>,
) -> Option<tokio::task::JoinHandle<()>> {
    eprintln!("ovvc-daemon: --tray ignored; this build has no `tray` feature");
    None
}

#[cfg(feature = "tray")]
pub use enabled::start;
