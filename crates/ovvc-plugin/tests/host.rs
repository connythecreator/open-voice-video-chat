//! Host-runtime integration tests.
//!
//! Sandbox tests need `bwrap`, the same backend the crate already requires in
//! production. When it is unavailable the test prints a skip line and returns
//! rather than failing. Every test that can spawn a process runs inside
//! [`with_hard_timeout`] so a wedged child cannot hang the suite.
//!
//! Every test here drives a `/bin/sh` plugin under `bwrap`, so the file is
//! Unix-only. The Windows gate still compiles the library and every portable
//! integration test; it simply has no shell-script host tests to run.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use ed25519_dalek::SigningKey;
use ovvc_plugin::{
    Capability, CapabilitySet, DispatchOutcome, HookGrants, HookKind, HookReply, HookRequest,
    HostConfig, PluginError, PluginHost, PluginManifest, PolicyFloor, ReplyPayload, SandboxSupport,
    SignedManifest, SkipReason,
};

static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);
const HARD_TIMEOUT: Duration = Duration::from_secs(30);

const REPLY_FAST: &str = r#"while IFS= read -r line; do
  printf '%s\n' '{"kind":"command","payload":{"type":"command","reaction":"👍"}}'
done
"#;

const SLEEP_FOREVER: &str = r#"while IFS= read -r line; do
  while :; do :; done
done
"#;

const EXIT_AFTER_READ: &str = r#"while IFS= read -r line; do
  exit 3
done
"#;

fn with_hard_timeout<F>(label: &'static str, body: F)
where
    F: FnOnce() + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let handle = thread::spawn(move || {
        let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(body)).is_ok();
        let _ = tx.send(ok);
    });
    match rx.recv_timeout(HARD_TIMEOUT) {
        Ok(true) => {
            let _ = handle.join();
        }
        Ok(false) => {
            let _ = handle.join();
            panic!("{label} panicked");
        }
        Err(_) => panic!("{label} exceeded the {HARD_TIMEOUT:?} hard timeout"),
    }
}

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(label: &str) -> Self {
        let n = SCRATCH_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir()
            .join("ovvc-plugin-tests")
            .join(format!("{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create scratch dir");
        Self { dir }
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn capabilities(caps: &[Capability]) -> CapabilitySet {
    caps.iter().copied().collect()
}

fn write_script(dir: &Path, body: &str) -> PathBuf {
    fs::create_dir_all(dir).expect("create plugin dir");
    let entry = dir.join("plugin.sh");
    fs::write(&entry, format!("#!/bin/sh\n{body}")).expect("write plugin script");
    let mut perms = fs::metadata(&entry).expect("stat plugin").permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&entry, perms).expect("chmod plugin");
    entry
}

fn signed_plugin(
    root: &Path,
    name: &str,
    caps: CapabilitySet,
    body: &str,
    signer: &SigningKey,
) -> (PathBuf, SignedManifest) {
    let dir = root.join(name);
    write_script(&dir, body);
    let verifier = signer.verifying_key();
    let mut manifest = PluginManifest::new(name, "0.1.0", &verifier, "plugin.sh", caps);
    manifest.record_files(&dir).expect("record files");
    let signed = SignedManifest::new(manifest, signer).expect("sign manifest");
    (dir, signed)
}

fn floor<'a>(verifier: &'a ed25519_dalek::VerifyingKey) -> PolicyFloor<'a> {
    PolicyFloor::new(std::slice::from_ref(verifier), CapabilitySet::all())
}

fn register(
    host: &mut PluginHost,
    root: &Path,
    name: &str,
    priority: i32,
    caps: CapabilitySet,
    body: &str,
    signer: &SigningKey,
) {
    let (dir, signed) = signed_plugin(root, name, caps, body, signer);
    let verifier = signer.verifying_key();
    let floor = floor(&verifier);
    host.register(&signed, &dir, &floor, priority)
        .unwrap_or_else(|error| panic!("register {name}: {error}"));
}

fn bwrap() -> Option<SandboxSupport> {
    let support = SandboxSupport::detect();
    if support.bubblewrap.is_available() {
        Some(support)
    } else {
        eprintln!(
            "skipping sandbox test: bwrap unavailable ({})",
            support.bubblewrap
        );
        None
    }
}

fn command_hook() -> HookRequest {
    HookRequest::Command {
        name: "ping".to_string(),
        args: vec!["host".to_string()],
        author: "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c".to_string(),
        channel: "general".to_string(),
    }
}

/// Requirement 1: explicit priority with a plugin-id tie-break, stable across
/// two independent registrations.
#[test]
fn dispatch_order_is_deterministic() {
    with_hard_timeout("dispatch_order_is_deterministic", || {
        let scratch = Scratch::new("order");
        let signer = key(7);

        let build = || {
            let mut host =
                PluginHost::new(HostConfig::default(), SandboxSupport::none()).expect("host");
            let all = CapabilitySet::all();
            register(&mut host, scratch.path(), "alpha", 10, all, "", &signer);
            register(&mut host, scratch.path(), "gamma", 20, all, "", &signer);
            register(&mut host, scratch.path(), "beta", 20, all, "", &signer);
            host
        };

        let first = build();
        let second = build();
        assert_eq!(first.dispatch_order(), second.dispatch_order());
        assert_eq!(first.dispatch_order(), vec!["beta", "gamma", "alpha"]);
    });
}

/// Requirement 2: a plugin that spins past the wall clock is killed and
/// reported `HookTimeout`, and the next plugin still replies.
#[test]
fn sleeping_plugin_times_out_and_next_plugin_runs() {
    with_hard_timeout("sleeping_plugin_times_out_and_next_plugin_runs", || {
        let Some(support) = bwrap() else {
            return;
        };
        let scratch = Scratch::new("timeout");
        let signer = key(7);
        let send = capabilities(&[Capability::ReadMessages]);
        let config = HostConfig::new(Duration::from_millis(500), 64 * 1024);
        let mut host = PluginHost::new(config, support).expect("host");

        register(
            &mut host,
            scratch.path(),
            "slow",
            30,
            send,
            SLEEP_FOREVER,
            &signer,
        );
        register(
            &mut host,
            scratch.path(),
            "fast",
            10,
            send,
            REPLY_FAST,
            &signer,
        );

        host.start("slow").expect("start slow");
        host.start("fast").expect("start fast");

        let started = Instant::now();
        let report = host.dispatch(&command_hook(), &HookGrants::all());
        let elapsed = started.elapsed();

        assert_eq!(report.kind, HookKind::Command);
        assert_eq!(report.entries.len(), 2);
        assert_eq!(report.entries[0].plugin, "slow");
        assert_eq!(
            report.entries[0].outcome,
            DispatchOutcome::HookTimeout {
                plugin: "slow".to_string(),
                wall_clock_ms: 500,
            }
        );
        assert_eq!(report.entries[1].plugin, "fast");
        match &report.entries[1].outcome {
            DispatchOutcome::Replied(reply) => {
                assert_eq!(reply.kind, HookKind::Command);
                assert_eq!(
                    reply.payload,
                    ReplyPayload::Command {
                        reaction: Some("👍".to_string())
                    }
                );
            }
            other => panic!("fast should have replied, got {other:?}"),
        }
        assert!(!host.is_running("slow"), "timed-out plugin must be killed");
        assert!(
            elapsed < Duration::from_secs(5),
            "dispatch took {elapsed:?}"
        );
    });
}

/// Requirement 3: a plugin that exits non-zero is marked failed, skipped on the
/// next dispatch, and never stops the rest of the dispatch.
#[test]
fn crashing_plugin_is_disabled_and_does_not_stop_others() {
    with_hard_timeout(
        "crashing_plugin_is_disabled_and_does_not_stop_others",
        || {
            let Some(support) = bwrap() else {
                return;
            };
            let scratch = Scratch::new("crash");
            let signer = key(7);
            let send = capabilities(&[Capability::ReadMessages]);
            let config = HostConfig::new(Duration::from_secs(2), 64 * 1024);
            let mut host = PluginHost::new(config, support).expect("host");

            register(
                &mut host,
                scratch.path(),
                "crasher",
                30,
                send,
                EXIT_AFTER_READ,
                &signer,
            );
            register(
                &mut host,
                scratch.path(),
                "steady",
                10,
                send,
                REPLY_FAST,
                &signer,
            );

            host.start("crasher").expect("start crasher");
            host.start("steady").expect("start steady");

            let first = host.dispatch(&command_hook(), &HookGrants::all());
            assert_eq!(first.entries[0].plugin, "crasher");
            match &first.entries[0].outcome {
                DispatchOutcome::Failed { plugin, .. } => assert_eq!(plugin, "crasher"),
                other => panic!("crasher should have failed, got {other:?}"),
            }
            assert!(host.plugin("crasher").unwrap().failure().is_some());
            assert!(!host.is_running("crasher"));
            match &first.entries[1].outcome {
                DispatchOutcome::Replied(_) => {}
                other => panic!("steady should still reply, got {other:?}"),
            }

            let second = host.dispatch(&command_hook(), &HookGrants::all());
            assert_eq!(
                second.entries[0].outcome,
                DispatchOutcome::Skipped(SkipReason::Disabled {
                    reason: host
                        .plugin("crasher")
                        .unwrap()
                        .failure()
                        .unwrap()
                        .to_string()
                })
            );
            match &second.entries[1].outcome {
                DispatchOutcome::Replied(_) => {}
                other => panic!("steady should still reply on dispatch two, got {other:?}"),
            }
        },
    );
}

/// Requirement 4: capability gating records why a plugin was skipped, at each
/// gate: manifest declaration, guild grant, and a guild-disabled hook.
#[test]
fn capability_gating_skips_with_reason() {
    with_hard_timeout("capability_gating_skips_with_reason", || {
        let scratch = Scratch::new("gate");
        let signer = key(7);
        let read = capabilities(&[Capability::ReadMessages]);
        let mut host =
            PluginHost::new(HostConfig::default(), SandboxSupport::none()).expect("host");

        register(&mut host, scratch.path(), "reader", 20, read, "", &signer);
        // A command hook only reads the command and returns a reaction, so a
        // plugin that declares no capability must be skipped.
        register(
            &mut host,
            scratch.path(),
            "bare",
            10,
            CapabilitySet::EMPTY,
            "",
            &signer,
        );

        let report = host.dispatch(&command_hook(), &HookGrants::all());
        // `reader` declares the capability but is not started, so the manifest
        // and guild gates pass and the lifecycle gate records `NotRunning`.
        assert_eq!(
            report.entries[0].outcome,
            DispatchOutcome::Skipped(SkipReason::NotRunning)
        );
        assert_eq!(
            report.entries[1].outcome,
            DispatchOutcome::Skipped(SkipReason::CapabilityNotDeclared {
                required: Capability::ReadMessages,
            })
        );

        let no_grant = HookGrants::with_allowed_capabilities(CapabilitySet::EMPTY);
        let report = host.dispatch(&command_hook(), &no_grant);
        assert_eq!(
            report.entries[0].outcome,
            DispatchOutcome::Skipped(SkipReason::CapabilityNotGranted {
                required: Capability::ReadMessages,
            })
        );

        let mut disabled = HookGrants::all();
        disabled.disable(HookKind::Command);
        let report = host.dispatch(&command_hook(), &disabled);
        assert_eq!(
            report.entries[0].outcome,
            DispatchOutcome::Skipped(SkipReason::HookDisabled)
        );
    });
}

/// Requirement 5: dropping the host reaps every sandboxed child.
#[test]
fn drop_leaves_no_child_processes() {
    with_hard_timeout("drop_leaves_no_child_processes", || {
        let Some(support) = bwrap() else {
            return;
        };
        if Command::new("pgrep").arg("--version").output().is_err() {
            eprintln!("skipping drop test: pgrep unavailable");
            return;
        }
        let scratch = Scratch::new("drop");
        let signer = key(7);
        let send = capabilities(&[Capability::ReadMessages]);
        let config = HostConfig::new(Duration::from_secs(2), 64 * 1024);
        let mut host = PluginHost::new(config, support).expect("host");
        register(
            &mut host,
            scratch.path(),
            "sleeper",
            10,
            send,
            SLEEP_FOREVER,
            &signer,
        );
        host.start("sleeper").expect("start sleeper");

        let marker = scratch.path().to_string_lossy().to_string();
        assert!(
            wait_for_count(&marker, |count| count >= 1, Duration::from_secs(2)),
            "sleeper process should be visible while running"
        );

        drop(host);

        assert!(
            wait_for_count(&marker, |count| count == 0, Duration::from_secs(2)),
            "no child process may survive plugin host Drop"
        );
    });
}

fn process_count(marker: &str) -> usize {
    match Command::new("pgrep").arg("-f").arg(marker).output() {
        Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        _ => 0,
    }
}

fn wait_for_count(marker: &str, done: impl Fn(usize) -> bool, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        let count = process_count(marker);
        if done(count) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Requirement 6: every admission refusal remains its own error, reached
/// through the host's `register` call.
#[test]
fn admission_refusals_are_distinct() {
    with_hard_timeout("admission_refusals_are_distinct", || {
        let scratch = Scratch::new("admissions");
        let signer = key(7);
        let verifier = signer.verifying_key();
        let floor = floor(&verifier);
        let caps = capabilities(&[Capability::ReadMessages]);
        let mut host =
            PluginHost::new(HostConfig::default(), SandboxSupport::none()).expect("host");

        // Unsigned.
        let (dir, mut unsigned) = signed_plugin(scratch.path(), "unsigned", caps, "", &signer);
        unsigned.signature.clear();
        assert!(matches!(
            host.register(&unsigned, &dir, &floor, 0),
            Err(PluginError::Unsigned(0))
        ));

        // Tampered: mutate a signed field so the signature no longer covers it.
        let (dir, mut tampered) = signed_plugin(scratch.path(), "tampered", caps, "", &signer);
        tampered.manifest.version = "9.9.9".to_string();
        assert!(matches!(
            host.register(&tampered, &dir, &floor, 0),
            Err(PluginError::BadSignature)
        ));

        // Untrusted author: signed by a key the floor does not list.
        let stranger = key(9);
        let (dir, untrusted) = signed_plugin(scratch.path(), "untrusted", caps, "", &stranger);
        assert!(matches!(
            host.register(&untrusted, &dir, &floor, 0),
            Err(PluginError::UntrustedAuthor(_))
        ));

        // Hash mismatch: change the file after it was signed.
        let (dir, hashed) = signed_plugin(scratch.path(), "hashed", caps, "", &signer);
        fs::write(dir.join("plugin.sh"), "#!/bin/sh\necho changed\n").expect("rewrite plugin");
        assert!(matches!(
            host.register(&hashed, &dir, &floor, 0),
            Err(PluginError::FileHashMismatch { .. })
        ));

        // ABI mismatch: sign a manifest that targets a future ABI.
        let (dir, mut abi) = signed_plugin(scratch.path(), "abi", caps, "", &signer);
        abi.manifest.abi = 2;
        abi.signature = abi.manifest.sign(&signer).expect("re-sign abi");
        assert!(matches!(
            host.register(&abi, &dir, &floor, 0),
            Err(PluginError::UnsupportedAbi {
                declared: 2,
                supported: 1
            })
        ));
    });
}

/// The host refuses a memory cap it cannot enforce instead of reporting one it
/// does not have.
#[test]
fn memory_limit_is_refused_not_pretended() {
    let requested = 64 * 1024 * 1024;
    let config = HostConfig::default().with_memory_limit(requested);
    let error = PluginHost::new(config, SandboxSupport::none()).expect_err("memory cap must fail");
    match error {
        PluginError::MemoryLimitUnsupported { requested: got } => assert_eq!(got, requested),
        other => panic!("expected MemoryLimitUnsupported, got {other:?}"),
    }
}

/// The reply type carries data only: a normal reply round-trips, and an extra
/// top-level `signature`/`author` key is refused at decode time.
#[test]
fn hook_reply_carries_no_authority() {
    let reply = HookReply::new(
        HookKind::Command,
        ReplyPayload::Command {
            reaction: Some("👍".to_string()),
        },
    );
    let json = serde_json::to_string(&reply).expect("encode reply");
    assert_eq!(
        serde_json::from_str::<HookReply>(&json).expect("decode reply"),
        reply
    );

    let smuggled = r#"{"kind":"command","payload":{"type":"command","reaction":"👍"},"signature":[1,2,3],"author":"ff"}"#;
    assert!(
        serde_json::from_str::<HookReply>(smuggled).is_err(),
        "unknown authority fields must be refused"
    );

    // The old message-shaped payload has no field to land in: it decodes as
    // "no reaction" and can never become an event body.
    let legacy = r#"{"kind":"command","payload":{"type":"command","output":"hello"}}"#;
    let decoded: HookReply = serde_json::from_str(legacy).expect("legacy reply decodes");
    assert_eq!(
        decoded.payload,
        ReplyPayload::Command { reaction: None },
        "a legacy output field must not become action"
    );
}
