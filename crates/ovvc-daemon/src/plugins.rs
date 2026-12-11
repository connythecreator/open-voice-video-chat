//! The daemon side of the plugin host: local loading, slash commands and
//! notification rules.
//!
//! This module is the only place the daemon touches `ovvc-plugin`. It loads a
//! signed manifest from each configured plugin directory, admits it through
//! the same [`PolicyFloor`] the rest of the plugin crate uses, starts one
//! sandboxed process per admitted plugin, and dispatches the two hooks this
//! increment wires:
//!
//! * [`HookKind::Command`] — the daemon asks every command-capable plugin for a
//!   **reaction**, never a message. The reply is data: an optional emoji. The
//!   daemon applies it as the invoking user through the ordinary
//!   `add_reaction` path, so the invoking user's own permissions and identity
//!   govern it. [`HookReply`] cannot carry a message body, and this module has
//!   no command-to-`post_message` path.
//! * [`HookKind::Notify`] — a notification rule returns a bool. It can only
//!   suppress or allow the notification the daemon already decided on; the
//!   event is never modified.
//!
//! # Blocking is off the async hot path
//!
//! [`PluginHost::dispatch`] is synchronous: it writes a line to the child and
//! waits on a channel with a wall-clock timeout. The async wrappers here run
//! that call on [`tokio::task::spawn_blocking`], so a slow plugin never parks
//! a tokio worker and never blocks the event loop. A timeout kills the plugin
//! (`PluginError::HookTimeout`) and the daemon falls through to "unknown
//! command".
//!
//! # A stock configuration loads nothing
//!
//! [`PluginRuntime::load`] returns an inactive runtime when `plugins.dirs` is
//! empty or the policy is `BuiltInOnly`. An inactive runtime does no work, so
//! the daemon's message and notification paths behave exactly as before.

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ed25519_dalek::VerifyingKey;
use ovvc_config::PluginsConfig;
use ovvc_core::PluginPolicy;
use ovvc_plugin::{
    Capability, CapabilitySet, DispatchOutcome, HookGrants, HookKind, HookReply, HookRequest,
    HostConfig, PluginHost, PolicyFloor, ReplyPayload, SandboxSupport, SignedManifest, SkipReason,
};

/// One request to the command hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandRequest {
    /// The invoking user's author id. Data, not authority: the plugin cannot
    /// name another author, and any reaction is applied as this user.
    pub author: String,
    /// The channel the command was typed in.
    pub channel: String,
    /// The command name without the leading slash.
    pub name: String,
    /// The words after the command name.
    pub args: Vec<String>,
}

/// What the command hook produced.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandOutcome {
    /// The reaction a plugin asked the daemon to add as the invoking author.
    /// There is deliberately no text field.
    pub reaction: Option<String>,
    /// Why no plugin answered, when one was recorded. This is a diagnostic;
    /// the caller turns an empty `reaction` into "unknown command".
    pub reason: Option<String>,
}

/// A parsed slash command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommand {
    /// The name after the slash.
    pub name: String,
    /// The whitespace-separated arguments.
    pub args: Vec<String>,
}

/// Parse a message body as `/name args...`.
///
/// A lone `/`, or a slash followed by a space, is not a command: it is an
/// ordinary message and is left alone. Only the first token is the name, so
/// arguments may contain any non-whitespace text.
pub fn parse_slash(body: &str) -> Option<SlashCommand> {
    let rest = body.strip_prefix('/')?;
    if rest.is_empty() || rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let mut parts = rest.split_whitespace();
    let name = parts.next()?;
    if name.is_empty() {
        return None;
    }
    Some(SlashCommand {
        name: name.to_string(),
        args: parts.map(str::to_string).collect(),
    })
}

/// The loaded plugin host and the local policy floor.
#[derive(Clone)]
pub struct PluginRuntime {
    inner: Arc<PluginInner>,
}

struct PluginInner {
    /// `None` when no plugin is configured. A runtime can also be active with
    /// an empty host when every configured plugin was refused; that is what
    /// makes a refused plugin leave `/ping` unknown instead of posting it.
    host: Mutex<Option<PluginHost>>,
    grants: HookGrants,
    /// True when at least one plugin directory is configured and the local
    /// policy does not forbid third-party code.
    active: bool,
}

impl std::fmt::Debug for PluginRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginRuntime")
            .field("active", &self.inner.active)
            .finish_non_exhaustive()
    }
}

impl PluginRuntime {
    /// An inactive runtime: no plugin, no work, no behaviour change.
    pub fn inactive() -> Self {
        Self {
            inner: Arc::new(PluginInner {
                host: Mutex::new(None),
                grants: HookGrants::all(),
                active: false,
            }),
        }
    }

    /// Load every configured plugin with the host's detected sandbox.
    ///
    /// Each refusal or start failure is returned as a human-readable message
    /// for the daemon log; none of them stop the daemon. The caller logs them.
    pub fn load(config: &PluginsConfig) -> (Self, Vec<String>) {
        Self::load_with_support(config, SandboxSupport::detect())
    }

    /// Load with an injected sandbox probe, for tests.
    pub fn load_with_support(
        config: &PluginsConfig,
        support: SandboxSupport,
    ) -> (Self, Vec<String>) {
        let mut messages = Vec::new();

        if config.dirs.is_empty() {
            return (Self::inactive(), messages);
        }
        if config.policy == PluginPolicy::BuiltInOnly {
            messages.push(
                "plugins are configured but plugins.policy is built-in-only; loading nothing"
                    .to_string(),
            );
            return (Self::inactive(), messages);
        }

        let mut trusted = Vec::with_capacity(config.trusted_authors.len());
        for author in &config.trusted_authors {
            match parse_verifying_key(author) {
                Ok(key) => trusted.push(key),
                Err(reason) => messages.push(format!(
                    "plugins.trusted_authors: {author:?} is not a valid ed25519 key: {reason}"
                )),
            }
        }
        let capabilities: CapabilitySet = config
            .allowed_capabilities
            .iter()
            .filter_map(|name| Capability::from_name(name))
            .collect();

        let host_config = HostConfig::new(Duration::from_millis(config.hook_timeout_ms), 64 * 1024);
        let mut host = match PluginHost::new(host_config, support) {
            Ok(host) => host,
            Err(error) => {
                messages.push(format!("plugin host not created: {error}"));
                return (
                    Self {
                        inner: Arc::new(PluginInner {
                            host: Mutex::new(None),
                            grants: HookGrants::all(),
                            active: true,
                        }),
                    },
                    messages,
                );
            }
        };

        let floor = PolicyFloor::new(&trusted, capabilities);
        for dir in &config.dirs {
            let signed = match read_manifest(dir) {
                Ok(signed) => signed,
                Err(message) => {
                    messages.push(message);
                    continue;
                }
            };
            let name = signed.manifest.name.clone();
            // `register` runs the host's admission: signature, author trust,
            // capability allowlist and every file hash. A refusal is reported
            // with its own distinct `PluginError` text before any process is
            // started.
            match host.register(&signed, dir, &floor, 0) {
                Ok(()) => match host.start(&name) {
                    Ok(()) => messages.push(format!(
                        "plugin {name:?} loaded from {} and started under the sandbox",
                        dir.display()
                    )),
                    Err(error) => {
                        messages.push(format!("plugin {name:?} admitted but not started: {error}"))
                    }
                },
                Err(error) => messages.push(format!(
                    "plugin {name:?} in {} refused: {error}",
                    dir.display()
                )),
            }
        }

        let grants = HookGrants::with_allowed_capabilities(capabilities);
        let runtime = Self {
            inner: Arc::new(PluginInner {
                host: Mutex::new(Some(host)),
                grants,
                active: true,
            }),
        };
        (runtime, messages)
    }

    /// Whether a plugin directory is configured and third-party code is
    /// allowed. This is what makes a slash command "unknown" rather than an
    /// ordinary message.
    pub fn is_active(&self) -> bool {
        self.inner.active
    }

    /// The ids of every registered plugin, for diagnostics and tests.
    #[cfg(test)]
    pub fn plugin_ids(&self) -> Vec<String> {
        let guard = self.lock_host();
        guard
            .as_ref()
            .map(PluginHost::dispatch_order)
            .unwrap_or_default()
    }

    /// Dispatch a command hook and return the first reaction a plugin asked
    /// for. A plugin can never return a message body here.
    pub fn dispatch_command(&self, request: &CommandRequest) -> CommandOutcome {
        if !self.inner.active {
            return CommandOutcome::default();
        }
        let hook = HookRequest::Command {
            name: request.name.clone(),
            args: request.args.clone(),
            author: request.author.clone(),
            channel: request.channel.clone(),
        };
        let mut guard = self.lock_host();
        let Some(host) = guard.as_mut() else {
            return CommandOutcome {
                reaction: None,
                reason: Some("no plugin host is running".to_string()),
            };
        };
        let report = host.dispatch(&hook, &self.inner.grants);
        let mut first_reason = None;
        for entry in &report.entries {
            match &entry.outcome {
                DispatchOutcome::Replied(reply) => match command_reaction(reply) {
                    Ok(Some(reaction)) if !reaction.trim().is_empty() => {
                        return CommandOutcome {
                            reaction: Some(reaction.to_string()),
                            reason: None,
                        };
                    }
                    Ok(_) => {}
                    Err(reason) => {
                        if first_reason.is_none() {
                            first_reason = Some(reason);
                        }
                    }
                },
                other => {
                    if first_reason.is_none() {
                        first_reason = Some(describe_outcome(&entry.plugin, other));
                    }
                }
            }
        }
        CommandOutcome {
            reaction: None,
            reason: first_reason.or_else(|| Some("no plugin answered the command".to_string())),
        }
    }

    /// Ask the notification rules whether this event should notify.
    ///
    /// `None` means no rule had an opinion. The daemon only ever reads the
    /// bool; the event itself is passed as a short description and is never
    /// modified or handed over.
    pub fn notify_decision(&self, event: &str, channel: &str, mentions: &[String]) -> Option<bool> {
        if !self.inner.active {
            return None;
        }
        let hook = HookRequest::Notify {
            event: event.to_string(),
            channel: channel.to_string(),
            mentions: mentions.to_vec(),
        };
        let mut guard = self.lock_host();
        let host = guard.as_mut()?;
        let report = host.dispatch(&hook, &self.inner.grants);
        for entry in &report.entries {
            if let DispatchOutcome::Replied(reply) = &entry.outcome
                && let ReplyPayload::Notify { notify } = reply.payload
            {
                return Some(notify);
            }
        }
        None
    }

    /// Async wrapper for [`Self::dispatch_command`]. The blocking host call
    /// runs on a blocking pool thread, never on a tokio worker.
    pub async fn command(&self, request: CommandRequest) -> CommandOutcome {
        if !self.inner.active {
            return CommandOutcome::default();
        }
        let runtime = self.clone();
        match tokio::task::spawn_blocking(move || runtime.dispatch_command(&request)).await {
            Ok(outcome) => outcome,
            Err(error) => CommandOutcome {
                reaction: None,
                reason: Some(format!("plugin dispatch task failed: {error}")),
            },
        }
    }

    /// Async wrapper for [`Self::notify_decision`], for the same reason.
    pub async fn notification_decision(
        &self,
        event: &str,
        channel: &str,
        mentions: &[String],
    ) -> Option<bool> {
        if !self.inner.active {
            return None;
        }
        let runtime = self.clone();
        let event = event.to_string();
        let channel = channel.to_string();
        let mentions = mentions.to_vec();
        match tokio::task::spawn_blocking(move || {
            runtime.notify_decision(&event, &channel, &mentions)
        })
        .await
        {
            Ok(decision) => decision,
            Err(_) => None,
        }
    }

    /// Lock the host, recovering from a poisoned mutex so a panic in one
    /// dispatch cannot take the plugin surface down for the whole process.
    fn lock_host(&self) -> std::sync::MutexGuard<'_, Option<PluginHost>> {
        self.inner
            .host
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Read `<dir>/manifest.json` as a signed manifest.
fn read_manifest(dir: &Path) -> Result<SignedManifest, String> {
    let path = dir.join("manifest.json");
    let bytes = fs::read(&path).map_err(|error| {
        format!(
            "plugin {}: cannot read {}: {error}",
            dir.display(),
            path.display()
        )
    })?;
    serde_json::from_slice(&bytes).map_err(|error| {
        format!(
            "plugin {}: manifest.json is not a signed manifest: {error}",
            dir.display()
        )
    })
}

/// Parse a 64-character lowercase hex ed25519 public key.
fn parse_verifying_key(value: &str) -> Result<VerifyingKey, String> {
    let bytes = hex::decode(value).map_err(|error| error.to_string())?;
    let bytes: [u8; 32] = bytes
        .try_into()
        .map_err(|_| "expected 32 bytes".to_string())?;
    VerifyingKey::from_bytes(&bytes).map_err(|error| error.to_string())
}

fn describe_outcome(plugin: &str, outcome: &DispatchOutcome) -> String {
    match outcome {
        DispatchOutcome::Skipped(SkipReason::HookDisabled) => {
            format!("plugin {plugin:?} skipped: the hook is disabled")
        }
        DispatchOutcome::Skipped(SkipReason::CapabilityNotDeclared { required }) => {
            format!("plugin {plugin:?} skipped: it does not declare capability {required}")
        }
        DispatchOutcome::Skipped(SkipReason::CapabilityNotGranted { required }) => {
            format!("plugin {plugin:?} skipped: policy does not grant capability {required}")
        }
        DispatchOutcome::Skipped(SkipReason::NotRunning) => {
            format!("plugin {plugin:?} skipped: it is not running")
        }
        DispatchOutcome::Skipped(SkipReason::Disabled { reason }) => {
            format!("plugin {plugin:?} skipped: it is disabled after a failure: {reason}")
        }
        DispatchOutcome::HookTimeout {
            plugin,
            wall_clock_ms,
        } => format!("plugin {plugin:?} timed out after {wall_clock_ms} ms"),
        DispatchOutcome::Failed { plugin, reason } => {
            format!("plugin {plugin:?} failed: {reason}")
        }
        DispatchOutcome::Replied(reply) => {
            format!(
                "plugin {plugin:?} replied with the wrong payload for {}",
                reply.kind
            )
        }
    }
}

/// A reply is data only. This is the boundary assertion the daemon relies on:
/// the only thing it can read from a command reply is an optional reaction, and
/// the only thing from a notification reply is a bool. It returns an error for
/// any other payload so a future protocol change cannot silently widen the
/// boundary. There is no arm that can yield a message body.
pub fn command_reaction(reply: &HookReply) -> Result<Option<&str>, String> {
    match (&reply.kind, &reply.payload) {
        (HookKind::Command, ReplyPayload::Command { reaction }) => Ok(reaction.as_deref()),
        (HookKind::Command, other) => Err(format!("command reply carried {other:?}")),
        (kind, _) => Err(format!("expected a command reply, got {kind}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stock_config_is_inactive() {
        let config = PluginsConfig::default();
        let (runtime, messages) = PluginRuntime::load_with_support(&config, SandboxSupport::none());
        assert!(!runtime.is_active());
        assert!(runtime.plugin_ids().is_empty());
        assert!(messages.is_empty());
        assert_eq!(
            runtime.dispatch_command(&CommandRequest {
                author: "a".into(),
                channel: "c".into(),
                name: "ping".into(),
                args: Vec::new(),
            }),
            CommandOutcome::default()
        );
    }

    #[test]
    fn parsing_a_slash_command_is_narrow() {
        assert_eq!(
            parse_slash("/ping"),
            Some(SlashCommand {
                name: "ping".into(),
                args: vec![]
            })
        );
        assert_eq!(
            parse_slash("/echo one two"),
            Some(SlashCommand {
                name: "echo".into(),
                args: vec!["one".into(), "two".into()]
            })
        );
        assert_eq!(parse_slash("/"), None);
        assert_eq!(parse_slash("/ ping"), None);
        assert_eq!(parse_slash("hello /ping"), None);
    }

    #[test]
    fn a_reply_can_only_be_read_as_data() {
        let reply = HookReply::new(
            HookKind::Command,
            ReplyPayload::Command {
                reaction: Some("👍".into()),
            },
        );
        assert_eq!(command_reaction(&reply).unwrap(), Some("👍"));

        // A command reply with no action is data, not an error.
        let idle = HookReply::new(HookKind::Command, ReplyPayload::Command { reaction: None });
        assert_eq!(command_reaction(&idle).unwrap(), None);

        let wrong = HookReply::new(HookKind::Command, ReplyPayload::Notify { notify: true });
        assert!(command_reaction(&wrong).is_err());
    }

    #[test]
    fn a_command_reply_cannot_carry_a_message_body() {
        // The old `output` wire shape must not become a reaction or anything
        // the daemon can post. Unknown keys inside the tagged payload are
        // ignored, so the reply decodes to "no action" and is never text.
        let legacy =
            r#"{"kind":"command","payload":{"type":"command","output":"posted as the author"}}"#;
        let reply: HookReply = serde_json::from_str(legacy).expect("legacy reply decodes");
        assert_eq!(command_reaction(&reply).unwrap(), None);

        let encoded = serde_json::to_value(&reply).expect("encode reply");
        let payload = encoded.get("payload").expect("payload");
        assert!(
            payload.get("output").is_none() && payload.get("body").is_none(),
            "the reply type has no message field: {payload}"
        );
    }

    #[cfg(unix)]
    mod process {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        use std::path::{Path, PathBuf};
        use std::sync::atomic::{AtomicU64, Ordering};

        use ed25519_dalek::SigningKey;
        use ovvc_plugin::{PluginManifest, SignedManifest};

        use super::*;

        static SCRATCH: AtomicU64 = AtomicU64::new(0);

        const REPLY_FAST: &str = r#"while IFS= read -r line; do
  printf '%s\n' '{"kind":"command","payload":{"type":"command","reaction":"👍"}}'
done
"#;

        const SLEEP_FOREVER: &str = r#"while IFS= read -r line; do
  while :; do :; done
done
"#;

        const NOTIFY_FALSE: &str = r#"while IFS= read -r line; do
  printf '%s\n' '{"kind":"notify","payload":{"type":"notify","notify":false}}'
done
"#;

        struct Scratch(PathBuf);

        impl Scratch {
            fn new() -> Self {
                let n = SCRATCH.fetch_add(1, Ordering::SeqCst);
                let dir = std::env::temp_dir()
                    .join("ovvc-plugin-daemon-tests")
                    .join(format!("{}-{n}", std::process::id()));
                fs::create_dir_all(&dir).expect("create scratch");
                Self(dir)
            }

            fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }

        fn key(seed: u8) -> SigningKey {
            SigningKey::from_bytes(&[seed; 32])
        }

        fn write_plugin(
            root: &Path,
            name: &str,
            caps: CapabilitySet,
            body: &str,
            signer: &SigningKey,
            signed: bool,
        ) -> PathBuf {
            let dir = root.join(name);
            fs::create_dir_all(&dir).expect("create plugin dir");
            let entry = dir.join("plugin.sh");
            fs::write(&entry, format!("#!/bin/sh\n{body}")).expect("write plugin");
            let mut perms = fs::metadata(&entry).expect("stat plugin").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&entry, perms).expect("chmod plugin");
            let mut manifest =
                PluginManifest::new(name, "0.1.0", &signer.verifying_key(), "plugin.sh", caps);
            manifest.record_files(&dir).expect("record files");
            let mut signed_manifest = SignedManifest::new(manifest, signer).expect("sign manifest");
            if !signed {
                signed_manifest.signature.clear();
            }
            fs::write(
                dir.join("manifest.json"),
                serde_json::to_vec_pretty(&signed_manifest).expect("encode manifest"),
            )
            .expect("write manifest");
            dir
        }

        fn config(
            dirs: Vec<PathBuf>,
            author: Option<&SigningKey>,
            capabilities: &[Capability],
            timeout_ms: u64,
        ) -> PluginsConfig {
            let mut config = PluginsConfig::default();
            config.policy = PluginPolicy::SignedAllowlist;
            config.dirs = dirs;
            config.trusted_authors = author
                .map(|key| {
                    key.verifying_key()
                        .as_bytes()
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>()
                })
                .into_iter()
                .collect();
            config.allowed_capabilities = capabilities
                .iter()
                .map(|capability| capability.as_str().to_string())
                .collect();
            config.hook_timeout_ms = timeout_ms;
            config
        }

        fn bwrap() -> Option<SandboxSupport> {
            let support = SandboxSupport::detect();
            support.bubblewrap.is_available().then_some(support)
        }

        #[test]
        fn capability_gating_skips_with_reason() {
            let scratch = Scratch::new();
            let signer = key(7);
            let dir = write_plugin(
                scratch.path(),
                "reader",
                CapabilitySet::EMPTY,
                "",
                &signer,
                true,
            );
            let config = config(vec![dir], Some(&signer), &[Capability::ReadMessages], 2_000);
            let (runtime, messages) =
                PluginRuntime::load_with_support(&config, SandboxSupport::none());
            assert!(runtime.is_active());
            assert_eq!(runtime.plugin_ids(), vec!["reader".to_string()]);
            // Registration succeeded; the absent sandbox backend only stops
            // the process. The capability gate is checked first, so the skip
            // reason is the missing declaration, not "not running".
            assert!(
                messages
                    .iter()
                    .any(|message| message.contains("not started")),
                "{messages:?}"
            );
            let outcome = runtime.dispatch_command(&CommandRequest {
                author: "local".into(),
                channel: "general".into(),
                name: "ping".into(),
                args: Vec::new(),
            });
            assert_eq!(outcome.reaction, None);
            let reason = outcome.reason.expect("a skip reason");
            assert!(
                reason.contains("does not declare capability read-messages"),
                "{reason}"
            );
        }

        #[test]
        fn an_unsigned_plugin_is_refused_with_its_distinct_error() {
            let scratch = Scratch::new();
            let signer = key(7);
            let dir = write_plugin(
                scratch.path(),
                "unsigned",
                [Capability::ReadMessages].into_iter().collect(),
                REPLY_FAST,
                &signer,
                false,
            );
            let config = config(vec![dir], Some(&signer), &[Capability::ReadMessages], 2_000);
            let (runtime, messages) =
                PluginRuntime::load_with_support(&config, SandboxSupport::none());
            assert!(
                runtime.is_active(),
                "a configured plugin keeps the runtime active"
            );
            assert!(runtime.plugin_ids().is_empty());
            assert!(
                messages
                    .iter()
                    .any(|message| message.contains("manifest is unsigned")),
                "{messages:?}"
            );
            assert_eq!(
                runtime.dispatch_command(&CommandRequest {
                    author: "local".into(),
                    channel: "general".into(),
                    name: "ping".into(),
                    args: Vec::new(),
                }),
                CommandOutcome {
                    reaction: None,
                    reason: Some("no plugin answered the command".to_string()),
                }
            );
        }

        #[test]
        fn signed_plugin_answers_the_command_with_a_reaction() {
            let Some(support) = bwrap() else {
                eprintln!("skipping: bwrap unavailable");
                return;
            };
            let scratch = Scratch::new();
            let signer = key(7);
            let dir = write_plugin(
                scratch.path(),
                "ping",
                [Capability::ReadMessages].into_iter().collect(),
                REPLY_FAST,
                &signer,
                true,
            );
            let config = config(vec![dir], Some(&signer), &[Capability::ReadMessages], 2_000);
            let (runtime, messages) = PluginRuntime::load_with_support(&config, support);
            assert!(
                messages.iter().any(|message| message.contains("started")),
                "{messages:?}"
            );
            let outcome = runtime.dispatch_command(&CommandRequest {
                author: "local".into(),
                channel: "general".into(),
                name: "ping".into(),
                args: Vec::new(),
            });
            assert_eq!(outcome.reaction.as_deref(), Some("👍"));
        }

        #[test]
        fn a_sleeping_plugin_times_out_and_is_disabled() {
            let Some(support) = bwrap() else {
                eprintln!("skipping: bwrap unavailable");
                return;
            };
            let scratch = Scratch::new();
            let signer = key(7);
            let dir = write_plugin(
                scratch.path(),
                "slow",
                [Capability::ReadMessages].into_iter().collect(),
                SLEEP_FOREVER,
                &signer,
                true,
            );
            let config = config(vec![dir], Some(&signer), &[Capability::ReadMessages], 300);
            let (runtime, _) = PluginRuntime::load_with_support(&config, support);
            let started = std::time::Instant::now();
            let outcome = runtime.dispatch_command(&CommandRequest {
                author: "local".into(),
                channel: "general".into(),
                name: "ping".into(),
                args: Vec::new(),
            });
            assert!(started.elapsed() < Duration::from_secs(5));
            assert_eq!(outcome.reaction, None);
            assert!(
                outcome
                    .reason
                    .as_deref()
                    .is_some_and(|reason| reason.contains("timed out")),
                "{outcome:?}"
            );
        }

        #[test]
        fn a_notification_rule_returns_only_a_bool() {
            let Some(support) = bwrap() else {
                eprintln!("skipping: bwrap unavailable");
                return;
            };
            let scratch = Scratch::new();
            let signer = key(7);
            let dir = write_plugin(
                scratch.path(),
                "quiet",
                [Capability::ReadMessages].into_iter().collect(),
                NOTIFY_FALSE,
                &signer,
                true,
            );
            let config = config(vec![dir], Some(&signer), &[Capability::ReadMessages], 2_000);
            let (runtime, _) = PluginRuntime::load_with_support(&config, support);
            let decision = runtime.notify_decision(
                "message from remote in channel general",
                "general",
                &["remote".to_string()],
            );
            assert_eq!(decision, Some(false));
        }
    }
}
