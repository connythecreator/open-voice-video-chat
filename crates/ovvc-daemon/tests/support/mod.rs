#![allow(dead_code)]
//! Shared process harness for the daemon integration tests.
//!
//! Every end-to-end test spawns the real `ovvc-daemon` binary against a
//! temporary data directory and waits for its socket. The wrapper and its
//! teardown are identical, so they live here; each test keeps only the command
//! line and configuration that it is actually exercising.

use ovvc_ipc::{Endpoint, endpoint_ready};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// The daemon binary Cargo built for this test target.
pub const BIN: &str = env!("CARGO_BIN_EXE_ovvc-daemon");

/// How long a daemon gets to exit after `SIGTERM` during teardown before it is
/// `SIGKILL`ed.
const GRACE: Duration = Duration::from_secs(2);

/// Pids of daemons this test binary spawned and has not reaped yet. The
/// per-binary registry is what lets [`assert_no_live_children`] turn a silent
/// leak into a failing test instead of an orphan that poisons the next run.
static LIVE: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn track(child: &Child) {
    LIVE.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(child.id());
}

fn untrack(pid: u32) {
    LIVE.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .retain(|tracked| *tracked != pid);
}

/// Whether a pid still names a running (or zombie) process.
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    // Signal 0 probes existence without delivering anything. `EPERM` means it
    // exists but belongs to another user, which is still alive.
    let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn process_alive(_pid: u32) -> bool {
    // There is no portable signal-0 probe. The registry is still drained on
    // reap, so a missed assertion only affects the diagnostic, not teardown.
    false
}

/// Fail the calling test if a daemon it spawned is still running, and kill it
/// so it cannot collide with the next test.
///
/// [`SerialGuard`] calls this automatically at the end of a passing test, so a
/// forgotten `drop` surfaces as a named failure on the test that leaked it.
#[track_caller]
pub fn assert_no_live_children() {
    let mut registry = LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let leaked: Vec<u32> = registry
        .iter()
        .copied()
        .filter(|pid| process_alive(*pid))
        .collect();
    registry.clear();
    if leaked.is_empty() {
        return;
    }
    #[cfg(unix)]
    for pid in &leaked {
        unsafe {
            libc::kill(*pid as libc::pid_t, libc::SIGKILL);
        }
    }
    panic!("test left ovvc-daemon process(es) running: {leaked:?}; they were killed");
}

/// A test-binary-wide lock that also checks for leaked daemons.
///
/// Tests that touch loopback libp2p swarms, mDNS or fixed loopback addresses
/// must be serial with each other inside one test binary. Returning this
/// guard instead of a bare `MutexGuard` keeps that requirement explicit and
/// adds the end-of-test leak assertion without a second declaration.
pub struct SerialGuard(#[allow(dead_code)] MutexGuard<'static, ()>);

impl Drop for SerialGuard {
    fn drop(&mut self) {
        // Panicking while unwinding would abort the whole test binary, so a
        // failed test reports its own panic and cleanup is left to `Drop`.
        if !std::thread::panicking() {
            assert_no_live_children();
        }
    }
}

/// Serialize a test inside its binary and check that it leaves no daemon.
pub fn serial() -> SerialGuard {
    static SERIAL: Mutex<()> = Mutex::new(());
    SerialGuard(
        SERIAL
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

/// Make the child die with the test process.
///
/// The `Drop` impl below covers an assertion panic, but a test harness that is
/// interrupted or `SIGKILL`ed never unwinds. Linux delivers `SIGKILL` to the
/// child when the spawning thread dies (`PR_SET_PDEATHSIG`), so no daemon
/// survives the run that created it.
pub fn harden(command: &mut Command) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: `prctl` and `getppid` are async-signal-safe, which is the
        // only requirement for a `pre_exec` hook.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // The parent may have died between fork and prctl; in that
                // case the death signal will never arrive, so exit now rather
                // than orphaning the daemon.
                if libc::getppid() == 1 {
                    return Err(std::io::Error::other(
                        "the test process exited while spawning the daemon",
                    ));
                }
                Ok(())
            });
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = command;
    }
}

/// A running daemon and the temporary root that owns its files.
pub struct DaemonProcess {
    pub child: Child,
    /// Kept alive so the data directory, config and endpoint outlive the
    /// process.
    pub dir: TempDir,
    /// The Unix socket path, or its display form on Windows. Tests that need
    /// transport-neutral behaviour use [`Self::endpoint`].
    pub socket: PathBuf,
    /// The transport the daemon listens on.
    pub endpoint: Endpoint,
    pub data_dir: PathBuf,
}

impl DaemonProcess {
    /// Wrap an already spawned child listening on a Unix socket.
    pub fn new(child: Child, dir: TempDir, socket: PathBuf, data_dir: PathBuf) -> Self {
        let endpoint = Endpoint::Unix(socket.clone());
        track(&child);
        Self {
            child,
            dir,
            socket,
            endpoint,
            data_dir,
        }
    }

    /// Wrap an already spawned child listening on any endpoint.
    pub fn new_with_endpoint(
        child: Child,
        dir: TempDir,
        endpoint: Endpoint,
        data_dir: PathBuf,
    ) -> Self {
        track(&child);
        let socket = endpoint
            .as_path()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from(endpoint.to_string()));
        Self {
            child,
            dir,
            socket,
            endpoint,
            data_dir,
        }
    }

    /// The transport this daemon listens on.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Whether the daemon's endpoint no longer accepts a connection, on either
    /// transport. A Unix socket file can linger after the listener closes, so
    /// this probes a connection rather than checking the path.
    pub fn endpoint_gone(&self) -> bool {
        !endpoint_ready(&self.endpoint, Duration::ZERO)
    }

    /// Start a daemon from an explicit config file under a fresh isolated
    /// root.
    ///
    /// `config` formats the TOML from the generated data directory and
    /// transport endpoint. `args` adds flags after `--config`; `pass_paths`
    /// also passes `--data-dir` and the endpoint on the command line for tests
    /// that supply their own fixed config text.
    pub fn start_with_config(
        config: impl FnOnce(&Path, &Endpoint) -> String,
        args: &[&str],
        pass_paths: bool,
    ) -> Self {
        let root = root();
        let endpoint = test_endpoint(&root.run);
        let config_file = root.temp.path().join("daemon.toml");
        std::fs::write(&config_file, config(&root.data, &endpoint)).expect("write daemon config");
        let mut command = Command::new(BIN);
        command.arg("--config").arg(&config_file);
        for arg in args {
            command.arg(arg);
        }
        if pass_paths {
            command.arg("--data-dir").arg(&root.data);
            command.arg("--endpoint").arg(endpoint.to_string());
        }
        isolate(&mut command, root.temp.path());
        let child = spawn_captured(&mut command);
        DaemonProcess::new_with_endpoint(child, root.temp, endpoint, root.data)
    }

    /// Start a daemon with the default configuration under a fresh isolated
    /// root, on the transport this target uses (a Unix socket or a named pipe).
    pub fn start_isolated() -> Self {
        let root = root();
        let endpoint = test_endpoint(&root.run);
        let mut command = Command::new(BIN);
        command.arg("--data-dir").arg(&root.data);
        #[cfg(unix)]
        command.arg("--socket").arg(root.run.join("daemon.sock"));
        #[cfg(not(unix))]
        command.arg("--endpoint").arg(endpoint.to_string());
        isolate(&mut command, root.temp.path());
        let child = spawn_captured(&mut command);
        Self::new_with_endpoint(child, root.temp, endpoint, root.data)
    }

    #[cfg(unix)]
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// Poll until the endpoint accepts a connection.
    pub fn wait_ready(&self, budget: Duration) -> bool {
        #[cfg(unix)]
        {
            let deadline = Instant::now() + budget;
            while Instant::now() < deadline {
                if std::os::unix::net::UnixStream::connect(&self.socket).is_ok() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            false
        }
        #[cfg(not(unix))]
        {
            endpoint_ready(&self.endpoint, budget)
        }
    }

    /// Poll until the endpoint is ready, or the child exits.
    pub async fn wait_for_socket(&mut self, budget: Duration) -> bool {
        let deadline = Instant::now() + budget;
        loop {
            #[cfg(unix)]
            let ready = self.socket.exists();
            #[cfg(not(unix))]
            let ready = endpoint_ready(&self.endpoint, Duration::ZERO);
            if ready {
                return true;
            }
            if let Ok(Some(status)) = self.child.try_wait() {
                eprintln!(
                    "daemon exited before binding its socket: {status}\n{}",
                    self.stderr()
                );
                return false;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// Wait for the child to exit, polling asynchronously.
    pub async fn wait_exit(&mut self, budget: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + budget;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    untrack(self.child.id());
                    return Some(status);
                }
                Ok(None) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Ok(None) => return None,
                Err(error) => panic!("waiting for daemon: {error}"),
            }
        }
    }

    /// Wait for the child to exit from synchronous test code.
    pub fn wait_exit_blocking(&mut self, budget: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + budget;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    untrack(self.child.id());
                    return Some(status);
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                _ => return None,
            }
        }
    }

    /// Stop the daemon abruptly, as a machine failure would.
    pub fn kill(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        untrack(self.child.id());
    }

    /// Stop the daemon for teardown: `SIGTERM` first, then `SIGKILL` after
    /// [`GRACE`], and always reap it.
    fn terminate(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            untrack(self.child.id());
            return;
        }
        #[cfg(unix)]
        let signalled = unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) == 0 };
        #[cfg(not(unix))]
        let signalled = false;

        if signalled {
            let deadline = Instant::now() + GRACE;
            while Instant::now() < deadline {
                match self.child.try_wait() {
                    Ok(Some(_)) => {
                        untrack(self.child.id());
                        return;
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => break,
                }
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        untrack(self.child.id());
    }

    /// Fail if this daemon is still running when the test expected it gone.
    #[track_caller]
    pub fn assert_reaped(&mut self) {
        match self.child.try_wait() {
            Ok(Some(_)) => untrack(self.child.id()),
            Ok(None) => panic!(
                "ovvc-daemon pid {} is still running when the test expected it gone",
                self.child.id()
            ),
            Err(error) => panic!(
                "could not check ovvc-daemon pid {}: {error}",
                self.child.id()
            ),
        }
    }

    /// Drain the child's stderr after it has exited.
    pub fn stderr(&mut self) -> String {
        let mut text = String::new();
        if let Some(mut pipe) = self.child.stderr.take() {
            let _ = pipe.read_to_string(&mut text);
        }
        text
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// Track a child a test spawned outside [`DaemonProcess::new`], so the
/// end-of-test assertion sees it too. The caller still owns the `Child` and
/// must reap it.
pub fn track_child(child: &Child) {
    track(child);
}

/// The directories an isolated daemon needs under a fresh temporary root.
pub struct Root {
    pub temp: TempDir,
    pub config: PathBuf,
    pub data: PathBuf,
    pub run: PathBuf,
    pub home: PathBuf,
}

/// The endpoint a daemon listens on for a test directory.
pub fn endpoint_for(dir: &Path) -> Endpoint {
    test_endpoint(dir)
}

/// The endpoint a test daemon listens on.
fn test_endpoint(run: &Path) -> Endpoint {
    #[cfg(unix)]
    {
        Endpoint::Unix(run.join("daemon.sock"))
    }
    #[cfg(windows)]
    {
        // A fixed SID shape keeps the pipe name stable between the harness and
        // the daemon. The daemon builds its own DACL from its real token; this
        // name only has to match what the test passes on the command line.
        Endpoint::NamedPipe(ovvc_ipc::default_pipe_name(run, "S-1-5-21-0-0-0-1001"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        Endpoint::Unix(run.join("daemon.sock"))
    }
}

/// Create the config, data, run and HOME directories under one temp root.
pub fn root() -> Root {
    let temp = tempfile::tempdir().expect("temp dir");
    let config = temp.path().join("config");
    let data = temp.path().join("data");
    let run = temp.path().join("run");
    let home = temp.path().join("home");
    for dir in [&config, &data, &run, &home.join("runtime")] {
        std::fs::create_dir_all(dir).expect("create isolated directory");
    }
    Root {
        temp,
        config,
        data,
        run,
        home,
    }
}

/// Keep a test daemon out of the developer's own configuration and data.
pub fn isolate(command: &mut Command, root: &Path) {
    command
        .env("OVVC_CONFIG_DIR", root.join("config"))
        .env(
            "OVVC_SYSTEM_CONFIG",
            root.join("config").join("system.toml"),
        )
        .env("HOME", root.join("home"))
        // Windows reads these instead of HOME; without them the daemon would
        // discover the developer's own configuration and data directory.
        .env("USERPROFILE", root.join("home"))
        .env("APPDATA", root.join("home").join("AppData").join("Roaming"))
        .env(
            "LOCALAPPDATA",
            root.join("home").join("AppData").join("Local"),
        )
        .env("ProgramData", root.join("programdata"))
        .env("XDG_CONFIG_HOME", root.join("home").join(".config"))
        .env(
            "XDG_DATA_HOME",
            root.join("home").join(".local").join("share"),
        )
        .env("XDG_RUNTIME_DIR", root.join("home").join("runtime"))
        .env_remove("OVVC_DATA_DIR")
        .env_remove("OVVC_SOCKET")
        .env_remove("OVVC_ENDPOINT")
        .env_remove("OVVC_PROFILE");
}

/// Spawn a daemon with its stderr discarded.
pub fn spawn(command: &mut Command) -> Child {
    harden(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ovvc-daemon")
}

/// Spawn a daemon whose stderr is captured for a startup-failure report.
pub fn spawn_captured(command: &mut Command) -> Child {
    harden(command);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ovvc-daemon")
}
