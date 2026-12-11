//! The plugin host runtime: admitted plugins, sandboxed processes, budgets and
//! hook dispatch.
//!
//! This is a library, not the daemon. It owns plugin registration and process
//! lifecycle so a later lane can wire it into `ovvc-daemon`; nothing here reads
//! a config file, opens the store, or speaks IPC to a daemon. The only wire
//! this module defines is the host-to-plugin one: one [`HookRequest`] JSON line
//! on the plugin's stdin, one [`HookReply`] JSON line back on its stdout.
//!
//! # Lifecycle
//!
//! A plugin is admitted exactly once with [`crate::policy::admit`] (the same
//! code path [`crate::run::run_plugin`] uses), then started with
//! [`PluginHost::start`], which runs it under the [`crate::run::confine`]
//! backend — the existing `bwrap` profile. At most one sandboxed process runs
//! per plugin; [`PluginHost::start`] refuses a second one with
//! [`PluginError::AlreadyRunning`]. [`PluginHost::stop`] terminates it, and
//! [`Drop`] terminates every child so the host cannot leak orphan processes.
//!
//! # Budgets, stated honestly
//!
//! * **Wall clock is real.** Each dispatch writes the request, then waits on
//!   the reply channel with [`std::sync::mpsc::Receiver::recv_timeout`]. A
//!   plugin that overruns [`HostConfig::wall_clock`] is killed and reported as
//!   [`PluginError::HookTimeout`]; the dispatch continues with the next plugin.
//! * **Output size is real.** A reply line over [`HostConfig::max_output_bytes`]
//!   is refused as [`PluginError::OutputTooLarge`] before it can grow the
//!   host's heap, and stderr is drained through a fixed buffer so it cannot
//!   block the child.
//! * **Process count is bounded by construction.** The host starts one process
//!   per plugin and holds it; it never fans out a per-hook process.
//! * **Memory is not enforced.** A cgroup is the only way to cap a plugin's
//!   resident memory, and this host does not create one. A declared
//!   [`HostConfig::memory_limit_bytes`] is therefore **refused** at construction
//!   with [`PluginError::MemoryLimitUnsupported`] rather than pretended. The
//!   host reports no memory limit because it has none.
//!
//! # Ordering, isolation and gating
//!
//! [`PluginHost::dispatch_order`] sorts by descending explicit priority, then
//! ascending plugin id, so two runs with the same registrations produce the
//! same order. A plugin that times out or crashes is marked failed and skipped
//! on later dispatches (disabled, not retried in a tight loop); it never aborts
//! the rest of the dispatch. Before a plugin is invoked, the hook must be
//! enabled by guild policy, declared by the plugin's manifest, and granted by
//! the guild's [`HookGrants`]; otherwise it is skipped with a [`SkipReason`].

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::capability::CapabilitySet;
use crate::error::{PluginError, Result};
use crate::hooks::{
    DispatchOutcome, DispatchReport, HookGrants, HookKind, HookReply, HookRequest, PluginDispatch,
    SkipReason,
};
use crate::manifest::SignedManifest;
use crate::policy::{Admitted, PolicyFloor, admit};
use crate::run::confine;
use crate::sandbox::SandboxSupport;

/// Host-wide budgets and limits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostConfig {
    /// Per-invocation wall-clock budget. A hook that overruns it is killed.
    pub wall_clock: Duration,
    /// The largest reply line (and stderr drain) the host will buffer.
    pub max_output_bytes: usize,
    /// A declared per-plugin memory cap.
    ///
    /// The host has no cgroup, so any `Some(_)` value is refused by
    /// [`HostConfig::validate`]. `None` means "unbounded, and the host says so".
    pub memory_limit_bytes: Option<u64>,
}

impl Default for HostConfig {
    fn default() -> Self {
        Self {
            wall_clock: Duration::from_secs(5),
            max_output_bytes: 64 * 1024,
            memory_limit_bytes: None,
        }
    }
}

impl HostConfig {
    /// Build a config with a real wall-clock budget and output cap, and no
    /// claimed memory limit.
    pub fn new(wall_clock: Duration, max_output_bytes: usize) -> Self {
        Self {
            wall_clock,
            max_output_bytes,
            memory_limit_bytes: None,
        }
    }

    /// Declare a per-plugin memory cap.
    ///
    /// This is a declaration, not a promise: [`HostConfig::validate`] refuses
    /// it because the host cannot enforce it without a cgroup.
    pub fn with_memory_limit(mut self, bytes: u64) -> Self {
        self.memory_limit_bytes = Some(bytes);
        self
    }

    /// Refuse a memory cap the host cannot enforce. A wall-clock or output cap
    /// of zero is also refused: it would make every hook fail.
    pub fn validate(&self) -> Result<()> {
        if let Some(requested) = self.memory_limit_bytes {
            return Err(PluginError::MemoryLimitUnsupported { requested });
        }
        if self.wall_clock.is_zero() {
            return Err(PluginError::Manifest(
                "host config: wall_clock must be greater than zero".to_string(),
            ));
        }
        if self.max_output_bytes == 0 {
            return Err(PluginError::Manifest(
                "host config: max_output_bytes must be greater than zero".to_string(),
            ));
        }
        Ok(())
    }
}

/// A registered plugin and the state of its one sandboxed process.
#[derive(Debug)]
pub struct RegisteredPlugin {
    admitted: Admitted,
    priority: i32,
    state: State,
}

impl RegisteredPlugin {
    /// The plugin id (its manifest name).
    pub fn id(&self) -> &str {
        &self.admitted.manifest.name
    }

    /// The explicit dispatch priority. Higher runs first.
    pub fn priority(&self) -> i32 {
        self.priority
    }

    /// The capabilities the policy floor admitted.
    pub fn capabilities(&self) -> CapabilitySet {
        self.admitted.capabilities
    }

    /// Whether the plugin currently has a running sandboxed process.
    pub fn is_running(&self) -> bool {
        matches!(self.state, State::Running(_))
    }

    /// The failure reason if the plugin was disabled by a failure.
    pub fn failure(&self) -> Option<&str> {
        match &self.state {
            State::Failed { reason } => Some(reason),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum State {
    Stopped,
    Running(Box<Running>),
    Failed { reason: String },
}

/// The plugin host.
#[derive(Debug)]
pub struct PluginHost {
    config: HostConfig,
    support: SandboxSupport,
    plugins: BTreeMap<String, RegisteredPlugin>,
}

impl PluginHost {
    /// Build a host. The config is validated here, so a declared memory limit
    /// is refused before any plugin can be registered.
    pub fn new(config: HostConfig, support: SandboxSupport) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            support,
            plugins: BTreeMap::new(),
        })
    }

    /// The host config.
    pub fn config(&self) -> &HostConfig {
        &self.config
    }

    /// Admit and register a plugin.
    ///
    /// Admission is [`crate::policy::admit`] — signature, author trust,
    /// capability allowlist, file hashes — so the host duplicates no policy
    /// logic. `priority` is the explicit ordering key.
    pub fn register(
        &mut self,
        signed: &SignedManifest,
        dir: &Path,
        floor: &PolicyFloor<'_>,
        priority: i32,
    ) -> Result<()> {
        let admitted = admit(&signed.manifest, &signed.signature, dir, floor)?;
        let name = admitted.manifest.name.clone();
        if self.plugins.contains_key(&name) {
            return Err(PluginError::AlreadyRegistered { name });
        }
        self.plugins.insert(
            name,
            RegisteredPlugin {
                admitted,
                priority,
                state: State::Stopped,
            },
        );
        Ok(())
    }

    /// A registered plugin, if the id is known.
    pub fn plugin(&self, name: &str) -> Option<&RegisteredPlugin> {
        self.plugins.get(name)
    }

    /// The dispatch order: descending priority, then ascending plugin id.
    ///
    /// This is stable across runs because `plugins` is a `BTreeMap` and the
    /// sort has no unstable tie left.
    pub fn dispatch_order(&self) -> Vec<String> {
        let mut order: Vec<(i32, &str)> = self
            .plugins
            .iter()
            .map(|(name, plugin)| (plugin.priority, name.as_str()))
            .collect();
        order.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        order
            .into_iter()
            .map(|(_, name)| name.to_string())
            .collect()
    }

    /// Whether the plugin has a running sandboxed process.
    pub fn is_running(&self, name: &str) -> bool {
        self.plugins
            .get(name)
            .is_some_and(RegisteredPlugin::is_running)
    }

    /// The sandbox process id for a running plugin, for supervision and tests.
    /// It is the `bwrap` process; the plugin is PID 1 in its own namespace.
    pub fn running_pid(&self, name: &str) -> Option<u32> {
        match self.plugins.get(name).map(|plugin| &plugin.state) {
            Some(State::Running(running)) => Some(running.child.id()),
            _ => None,
        }
    }

    /// Start the plugin's one sandboxed process.
    ///
    /// The plugin is re-hashed immediately before `exec`, then started under
    /// [`crate::run::confine`] (the same backend choice and capability check as
    /// the one-shot path).
    pub fn start(&mut self, name: &str) -> Result<()> {
        self.config.validate()?;
        let plugin = self
            .plugins
            .get_mut(name)
            .ok_or_else(|| PluginError::UnknownPlugin {
                name: name.to_string(),
            })?;
        match &plugin.state {
            State::Running(_) => {
                return Err(PluginError::AlreadyRunning {
                    name: name.to_string(),
                });
            }
            State::Failed { reason } => {
                return Err(PluginError::PluginFailed {
                    name: name.to_string(),
                    reason: reason.clone(),
                });
            }
            State::Stopped => {}
        }

        let sandbox = confine(&plugin.admitted, &self.support)?;
        plugin.admitted.verify_files()?;

        let command = sandbox.command(&plugin.admitted.dir, &plugin.admitted.entrypoint);
        let running = Running::spawn(command, name, self.config.max_output_bytes)?;
        plugin.state = State::Running(Box::new(running));
        Ok(())
    }

    /// Stop the plugin's process. The child is killed and reaped.
    pub fn stop(&mut self, name: &str) -> Result<()> {
        let plugin = self
            .plugins
            .get_mut(name)
            .ok_or_else(|| PluginError::UnknownPlugin {
                name: name.to_string(),
            })?;
        match std::mem::replace(&mut plugin.state, State::Stopped) {
            State::Running(running) => {
                drop(running);
                Ok(())
            }
            other => {
                plugin.state = other;
                Err(PluginError::NotRunning {
                    name: name.to_string(),
                })
            }
        }
    }

    /// Dispatch one hook to every registered plugin, in [`Self::dispatch_order`].
    ///
    /// Gating happens before any process interaction: a disabled hook, a
    /// capability the manifest does not declare, or a capability guild policy
    /// does not grant is recorded as a skip and the plugin is not contacted.
    /// A plugin that times out or crashes is disabled and the loop continues.
    pub fn dispatch(&mut self, hook: &HookRequest, grants: &HookGrants) -> DispatchReport {
        let kind = hook.kind();
        let required = kind.required_capability();
        let order = self.dispatch_order();
        let mut entries = Vec::with_capacity(order.len());

        for name in order {
            let skip = {
                let plugin = &self.plugins[&name];
                if grants.disabled.contains(kind) {
                    Some(SkipReason::HookDisabled)
                } else if !plugin.admitted.capabilities.contains(required) {
                    Some(SkipReason::CapabilityNotDeclared { required })
                } else if !grants.allowed_capabilities.contains(required) {
                    Some(SkipReason::CapabilityNotGranted { required })
                } else {
                    None
                }
            };
            if let Some(reason) = skip {
                entries.push(PluginDispatch {
                    plugin: name,
                    outcome: DispatchOutcome::Skipped(reason),
                });
                continue;
            }

            let outcome = match self.invoke(&name, hook) {
                Ok(reply) => DispatchOutcome::Replied(reply),
                Err(PluginError::HookTimeout { wall_clock_ms, .. }) => {
                    DispatchOutcome::HookTimeout {
                        plugin: name.clone(),
                        wall_clock_ms,
                    }
                }
                Err(PluginError::NotRunning { .. }) => {
                    DispatchOutcome::Skipped(SkipReason::NotRunning)
                }
                Err(PluginError::PluginFailed { reason, .. }) => {
                    DispatchOutcome::Skipped(SkipReason::Disabled { reason })
                }
                Err(error) => DispatchOutcome::Failed {
                    plugin: name.clone(),
                    reason: error.to_string(),
                },
            };
            entries.push(PluginDispatch {
                plugin: name,
                outcome,
            });
        }

        DispatchReport { kind, entries }
    }

    /// Send one request to one running plugin and wait for its reply, with the
    /// wall-clock budget. Any failure disables the plugin.
    fn invoke(&mut self, name: &str, hook: &HookRequest) -> Result<HookReply> {
        let line = serde_json::to_string(hook)?;
        let kind = hook.kind();
        let timeout = self.config.wall_clock;
        let plugin = self
            .plugins
            .get_mut(name)
            .ok_or_else(|| PluginError::UnknownPlugin {
                name: name.to_string(),
            })?;

        let state = std::mem::replace(&mut plugin.state, State::Stopped);
        match state {
            State::Running(mut running) => match running.exchange(name, &line, kind, timeout) {
                Ok(reply) => {
                    plugin.state = State::Running(running);
                    Ok(reply)
                }
                Err(error) => {
                    let reason = error.to_string();
                    plugin.state = State::Failed { reason };
                    Err(error)
                }
            },
            State::Stopped => {
                plugin.state = State::Stopped;
                Err(PluginError::NotRunning {
                    name: name.to_string(),
                })
            }
            State::Failed { reason } => {
                plugin.state = State::Failed {
                    reason: reason.clone(),
                };
                Err(PluginError::PluginFailed {
                    name: name.to_string(),
                    reason,
                })
            }
        }
    }
}

impl Drop for PluginHost {
    fn drop(&mut self) {
        for plugin in self.plugins.values_mut() {
            if let State::Running(running) = std::mem::replace(&mut plugin.state, State::Stopped) {
                drop(running);
            }
        }
    }
}

/// One running sandboxed plugin process and its reader threads.
#[derive(Debug)]
struct Running {
    child: Child,
    stdin: ChildStdin,
    replies: Receiver<ReaderEvent>,
    stdout_thread: Option<JoinHandle<()>>,
    stderr_thread: Option<JoinHandle<()>>,
    max_output_bytes: usize,
}

impl Running {
    fn spawn(mut command: Command, plugin: &str, max_output_bytes: usize) -> Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");

        let (tx, replies) = mpsc::channel();
        let stdout_thread = spawn_stdout_reader(stdout, plugin.to_string(), max_output_bytes, tx);
        let stderr_thread = thread::spawn(move || drain(stderr));

        Ok(Self {
            child,
            stdin,
            replies,
            stdout_thread: Some(stdout_thread),
            stderr_thread: Some(stderr_thread),
            max_output_bytes,
        })
    }

    fn exchange(
        &mut self,
        plugin: &str,
        line: &str,
        kind: HookKind,
        timeout: Duration,
    ) -> Result<HookReply> {
        if let Err(error) = writeln!(self.stdin, "{line}").and_then(|()| self.stdin.flush()) {
            return Err(PluginError::PluginCrashed {
                plugin: plugin.to_string(),
                reason: format!("writing request: {error}"),
            });
        }

        match self.replies.recv_timeout(timeout) {
            Ok(ReaderEvent::Line(line)) => {
                let reply: HookReply =
                    serde_json::from_str(&line).map_err(|error| PluginError::Protocol {
                        plugin: plugin.to_string(),
                        reason: format!("invalid reply: {error}"),
                    })?;
                if reply.kind != kind {
                    return Err(PluginError::Protocol {
                        plugin: plugin.to_string(),
                        reason: format!("reply is for hook {}, not {kind}", reply.kind),
                    });
                }
                Ok(reply)
            }
            Ok(ReaderEvent::Eof) => Err(PluginError::PluginCrashed {
                plugin: plugin.to_string(),
                reason: "closed its reply stream".to_string(),
            }),
            Ok(ReaderEvent::TooLarge) => Err(PluginError::OutputTooLarge {
                plugin: plugin.to_string(),
                limit: self.max_output_bytes,
            }),
            Ok(ReaderEvent::Error(reason)) => Err(PluginError::PluginCrashed {
                plugin: plugin.to_string(),
                reason,
            }),
            Err(RecvTimeoutError::Timeout) => Err(PluginError::HookTimeout {
                plugin: plugin.to_string(),
                wall_clock_ms: timeout.as_millis() as u64,
            }),
            Err(RecvTimeoutError::Disconnected) => Err(PluginError::PluginCrashed {
                plugin: plugin.to_string(),
                reason: "reply reader exited".to_string(),
            }),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // Kill the sandbox process; the PID namespace and `--die-with-parent`
        // take the plugin with it. Closing the pipes unblocks the readers.
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(handle) = self.stdout_thread.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_thread.take() {
            let _ = handle.join();
        }
    }
}

#[derive(Debug)]
enum ReaderEvent {
    Line(String),
    Eof,
    TooLarge,
    Error(String),
}

fn spawn_stdout_reader(
    stdout: std::process::ChildStdout,
    plugin: String,
    max_output_bytes: usize,
    tx: Sender<ReaderEvent>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            match read_capped_line(&mut reader, max_output_bytes) {
                Ok(CappedLine::Line(mut bytes)) => {
                    while matches!(bytes.last(), Some(b'\n') | Some(b'\r')) {
                        bytes.pop();
                    }
                    match String::from_utf8(bytes) {
                        Ok(line) => {
                            if tx.send(ReaderEvent::Line(line)).is_err() {
                                break;
                            }
                        }
                        Err(_) => {
                            let _ = tx.send(ReaderEvent::Error(format!(
                                "plugin {plugin} wrote a reply that is not UTF-8"
                            )));
                            break;
                        }
                    }
                }
                Ok(CappedLine::Eof) => {
                    let _ = tx.send(ReaderEvent::Eof);
                    break;
                }
                Ok(CappedLine::TooLarge) => {
                    let _ = tx.send(ReaderEvent::TooLarge);
                    break;
                }
                Err(error) => {
                    let _ = tx.send(ReaderEvent::Error(error.to_string()));
                    break;
                }
            }
        }
    })
}

fn drain(mut stream: std::process::ChildStderr) {
    // Drain into a fixed buffer and discard it. This bounds host memory and
    // keeps a chatty plugin from blocking on a full stderr pipe.
    let mut sink = [0u8; 4096];
    while matches!(stream.read(&mut sink), Ok(count) if count > 0) {}
}

enum CappedLine {
    Line(Vec<u8>),
    Eof,
    TooLarge,
}

/// Read one newline-terminated line, refusing to grow beyond `limit` bytes.
fn read_capped_line<R: BufRead>(reader: &mut R, limit: usize) -> std::io::Result<CappedLine> {
    let mut line = Vec::new();
    loop {
        let buffer = reader.fill_buf()?;
        if buffer.is_empty() {
            return Ok(if line.is_empty() {
                CappedLine::Eof
            } else {
                CappedLine::Line(line)
            });
        }
        let newline = buffer.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(buffer.len(), |position| position + 1);
        if line.len().saturating_add(take) > limit {
            return Ok(CappedLine::TooLarge);
        }
        line.extend_from_slice(&buffer[..take]);
        reader.consume(take);
        if newline.is_some() {
            return Ok(CappedLine::Line(line));
        }
    }
}
