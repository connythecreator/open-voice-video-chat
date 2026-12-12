//! Regression tests for the bubblewrap profile.
//!
//! The old profile used `--ro-bind / /`, which is disclosure, not isolation: a
//! plugin running as the same uid could read a `0600` file owned by that uid
//! (the home directory, the ovvc data directory, `identity.key`). These tests
//! pin the minimal-root profile and fail on the old one.
//!
//! The argument test always runs. The process tests skip cleanly when `bwrap`
//! is unavailable, and every process test runs inside a hard timeout.
//!
//! The fixtures write executable `/bin/sh` scripts and call `set_mode`, so the
//! target is Unix-only. The profile builder itself still builds on Windows.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use ed25519_dalek::SigningKey;
use ovvc_plugin::{
    CapabilitySet, PluginManifest, PolicyFloor, RunOutcome, Sandbox, SandboxSupport,
    SignedManifest, run_plugin,
};

static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);
const HARD_TIMEOUT: Duration = Duration::from_secs(30);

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
            .join("ovvc-plugin-profile-tests")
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

/// A scratch directory inside the real home, to reproduce the disclosure the
/// old profile allowed. Removed on drop; the test skips if home is unusable.
struct HomeScratch {
    dir: PathBuf,
}

impl HomeScratch {
    fn new(label: &str) -> Option<Self> {
        let home = std::env::var_os("HOME")?;
        let n = SCRATCH_COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = PathBuf::from(home).join(format!(".{label}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).ok()?;
        Some(Self { dir })
    }

    fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for HomeScratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn key() -> SigningKey {
    SigningKey::from_bytes(&[7u8; 32])
}

fn floor<'a>(verifier: &'a ed25519_dalek::VerifyingKey) -> PolicyFloor<'a> {
    PolicyFloor::new(std::slice::from_ref(verifier), CapabilitySet::all())
}

fn shell_quote(path: &Path) -> String {
    let text = path.to_string_lossy();
    format!("'{}'", text.replace('\'', r#"'\''"#))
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

fn signed_script(dir: &Path, name: &str, body: &str) -> SignedManifest {
    write_script(dir, body);
    let signer = key();
    let verifier = signer.verifying_key();
    let mut manifest =
        PluginManifest::new(name, "0.1.0", &verifier, "plugin.sh", CapabilitySet::EMPTY);
    manifest.record_files(dir).expect("record files");
    SignedManifest::new(manifest, &signer).expect("sign manifest")
}

fn run(dir: &Path, signed: &SignedManifest, support: &SandboxSupport) -> RunOutcome {
    let signer = key();
    let verifier = signer.verifying_key();
    let floor = floor(&verifier);
    run_plugin(signed, dir, &floor, support).expect("plugin should run")
}

fn bwrap() -> Option<SandboxSupport> {
    let support = SandboxSupport::detect();
    if support.bubblewrap.is_available() {
        Some(support)
    } else {
        eprintln!(
            "skipping sandbox process test: bwrap unavailable ({})",
            support.bubblewrap
        );
        None
    }
}

/// The argv must build an empty root, bind only the plugin directory plus the
/// runtime, and never mention the host root, `/home` or `/etc`.
#[test]
fn profile_arguments_are_minimal() {
    let dir = Path::new("/opt/ovvc/plugins/demo");
    let entry = Path::new("/opt/ovvc/plugins/demo/plugin.sh");
    let command = Sandbox::Bubblewrap.command(dir, entry);
    let args: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let dir_text = dir.to_string_lossy().into_owned();

    assert!(
        args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == "/"),
        "profile must start from an empty tmpfs root: {args:?}"
    );
    assert!(
        args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == "/tmp"),
        "profile must replace /tmp with a private tmpfs"
    );

    // The regression: never bind the host root read-only.
    for window in args.windows(3) {
        if window[0] == "--ro-bind" {
            assert!(
                !(window[1] == "/" && window[2] == "/"),
                "the host root must never be bound: {args:?}"
            );
        }
    }

    assert!(
        args.windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == dir_text && w[2] == dir_text),
        "the plugin directory must be bound read-only onto itself"
    );
    assert!(
        args.windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == "/bin/sh" && w[2] == "/bin/sh"),
        "the shell interpreter must be bound for script plugins"
    );
    assert!(
        args.windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == "/lib" && w[2] == "/lib"),
        "the loader libraries must be bound for dynamically linked entrypoints"
    );

    for arg in &args {
        assert!(
            arg != "/home" && !arg.starts_with("/home/"),
            "home must never be named in the profile: {args:?}"
        );
        assert!(
            arg != "/etc" && !arg.starts_with("/etc/"),
            "etc must never be named in the profile: {args:?}"
        );
    }

    assert!(args.iter().any(|arg| arg == "--unshare-net"));
    assert!(args.iter().any(|arg| arg == "--unshare-pid"));
    assert!(args.iter().any(|arg| arg == "--clearenv"));
}

/// The core disclosure regression: a same-uid `0600` file in the home
/// directory and a stand-in ovvc data directory are absent inside the sandbox.
#[test]
fn sandbox_hides_home_secret_and_data_dir() {
    with_hard_timeout("sandbox_hides_home_secret_and_data_dir", || {
        let Some(support) = bwrap() else {
            return;
        };
        let Some(home) = HomeScratch::new("ovvc-plugin-p1") else {
            eprintln!("skipping disclosure test: HOME is unset or not writable");
            return;
        };

        let secret = home.path().join("secret.txt");
        fs::write(&secret, "P1-HOME-SECRET-DO-NOT-LEAK\n").expect("write secret");
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).expect("chmod secret 0600");
        let data_dir = home.path().join("data");
        fs::create_dir_all(&data_dir).expect("create data dir");
        fs::write(data_dir.join("identity.key"), "P1-KEY-MATERIAL").expect("write key");

        let scratch = Scratch::new("secret");
        let dir = scratch.path().join("plugin");
        let body = format!(
            "secret=absent\n\
             data=absent\n\
             [ -e {secret} ] && secret=visible\n\
             [ -e {data} ] && data=visible\n\
             printf '%s\\n' \"{{\\\"kind\\\":\\\"command\\\",\\\"payload\\\":{{\\\"type\\\":\\\"command\\\",\\\"output\\\":\\\"secret=$secret data=$data\\\"}}}}\"\n",
            secret = shell_quote(&secret),
            data = shell_quote(&data_dir),
        );
        let signed = signed_script(&dir, "hidden", &body);

        let outcome = run(&dir, &signed, &support);
        assert!(
            outcome.status.success(),
            "plugin failed: {}",
            outcome.stderr
        );
        assert!(
            outcome.stdout.contains("secret=absent data=absent"),
            "home secret or data dir leaked into the sandbox: {}",
            outcome.stdout
        );
        assert!(!outcome.stdout.contains("P1-HOME-SECRET-DO-NOT-LEAK"));
        assert!(!outcome.stdout.contains("P1-KEY-MATERIAL"));
    });
}

/// The plugin directory is readable and mounted read-only.
#[test]
fn sandbox_plugin_dir_is_readable_and_read_only() {
    with_hard_timeout("sandbox_plugin_dir_is_readable_and_read_only", || {
        let Some(support) = bwrap() else {
            return;
        };
        let scratch = Scratch::new("ro");
        let dir = scratch.path().join("plugin");
        let body = r#"readok=fail
if IFS= read -r line < "$0"; then readok=ok; fi
if ( : > "$0.tmp" ) 2>/dev/null; then write=writable; else write=readonly; fi
printf '%s\n' "{\"kind\":\"command\",\"payload\":{\"type\":\"command\",\"output\":\"read=$readok write=$write\"}}"
"#;
        let signed = signed_script(&dir, "readonly", body);

        let outcome = run(&dir, &signed, &support);
        assert!(
            outcome.status.success(),
            "plugin failed: {}",
            outcome.stderr
        );
        assert!(
            outcome.stdout.contains("read=ok"),
            "plugin directory must be readable: {}",
            outcome.stdout
        );
        assert!(
            outcome.stdout.contains("write=readonly"),
            "plugin directory must be read-only: {}",
            outcome.stdout
        );
    });
}

/// The network namespace still has no host interface.
#[test]
fn sandbox_network_namespace_is_isolated() {
    with_hard_timeout("sandbox_network_namespace_is_isolated", || {
        let Some(support) = bwrap() else {
            return;
        };
        let scratch = Scratch::new("net");
        let dir = scratch.path().join("plugin");
        let body = r#"state=isolated
while IFS= read -r line; do
  case "$line" in
    *eth0*|*wlan*|*enp*|*docker*|*veth*) state=leaked ;;
  esac
done < /proc/net/dev
printf '%s\n' "{\"kind\":\"command\",\"payload\":{\"type\":\"command\",\"output\":\"net=$state\"}}"
"#;
        let signed = signed_script(&dir, "net", body);

        let outcome = run(&dir, &signed, &support);
        assert!(
            outcome.status.success(),
            "plugin failed: {}",
            outcome.stderr
        );
        assert!(
            outcome.stdout.contains("net=isolated"),
            "network namespace exposed a host interface: {}",
            outcome.stdout
        );
    });
}

/// A dynamically linked entrypoint from the plugin directory still runs,
/// because the profile binds the loader and libraries read-only.
#[test]
fn sandbox_runs_dynamic_entrypoint() {
    with_hard_timeout("sandbox_runs_dynamic_entrypoint", || {
        let Some(support) = bwrap() else {
            return;
        };
        let sh = Path::new("/bin/sh");
        if !sh.exists() {
            eprintln!("skipping dynamic-entrypoint test: /bin/sh is missing");
            return;
        }

        let scratch = Scratch::new("dynamic");
        let dir = scratch.path().join("plugin");
        fs::create_dir_all(&dir).expect("create plugin dir");
        // `fs::copy` follows the /bin/sh symlink, so this is the real ELF.
        fs::copy(sh, dir.join("plugin-bin")).expect("copy dynamic binary");
        let mut perms = fs::metadata(dir.join("plugin-bin"))
            .expect("stat binary")
            .permissions();
        perms.set_mode(0o755);
        fs::set_permissions(dir.join("plugin-bin"), perms).expect("chmod binary");

        let signer = key();
        let verifier = signer.verifying_key();
        let mut manifest = PluginManifest::new(
            "dynamic",
            "0.1.0",
            &verifier,
            "plugin-bin",
            CapabilitySet::EMPTY,
        );
        manifest.record_files(&dir).expect("record files");
        let signed = SignedManifest::new(manifest, &signer).expect("sign manifest");

        let outcome = run(&dir, &signed, &support);
        assert!(
            outcome.status.success(),
            "dynamically linked entrypoint failed: {}",
            outcome.stderr
        );
    });
}
