use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Serialize;

/// Host and build facts recorded alongside every result.
///
/// A throughput number without the commit, the profile and the CPU is not
/// reproducible, so these fields are required rather than optional. A missing
/// tool records `"unknown"` instead of failing the run.
#[derive(Debug, Clone, Serialize)]
pub struct Environment {
    pub benchmark_version: String,
    pub commit: String,
    pub branch: String,
    pub dirty: bool,
    pub build_profile: String,
    pub rustc_version: String,
    pub cpu_model: String,
    /// Logical CPUs available to this process, which respects a `taskset`
    /// affinity mask. This is the number the harness actually ran on.
    pub logical_cpus: usize,
    /// Logical CPUs the host exposes, independent of the affinity mask.
    pub host_logical_cpus: usize,
    /// One-minute load average where the host exposes it. This is context for
    /// a wall-clock number on a shared machine, not part of the measurement.
    pub load_average_1m: Option<f64>,
    pub os: String,
    pub arch: String,
}

/// The repository root, resolved at compile time from the crate manifest.
pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")))
}

pub fn capture() -> Environment {
    let root = repo_root();
    Environment {
        benchmark_version: env!("CARGO_PKG_VERSION").to_string(),
        commit: git(&root, &["rev-parse", "HEAD"]).unwrap_or_else(|| "unknown".to_string()),
        branch: git(&root, &["rev-parse", "--abbrev-ref", "HEAD"])
            .unwrap_or_else(|| "unknown".to_string()),
        dirty: git(&root, &["status", "--porcelain", "--untracked-files=no"])
            .is_some_and(|status| !status.trim().is_empty()),
        build_profile: if cfg!(debug_assertions) {
            "debug".to_string()
        } else {
            "release".to_string()
        },
        rustc_version: command_stdout("rustc", &["--version"])
            .unwrap_or_else(|| "unknown".to_string()),
        cpu_model: cpu_model().unwrap_or_else(|| "unknown".to_string()),
        logical_cpus: std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1),
        host_logical_cpus: host_logical_cpus(),
        load_average_1m: load_average_1m(),
        os: std::env::consts::OS.to_string(),
        arch: std::env::consts::ARCH.to_string(),
    }
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if value.is_empty() { None } else { Some(value) }
}

fn command_stdout(command: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(command).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?.trim().to_string();
    if value.is_empty() { None } else { Some(value) }
}

fn host_logical_cpus() -> usize {
    #[cfg(target_os = "linux")]
    {
        if let Ok(cpuinfo) = std::fs::read_to_string("/proc/cpuinfo") {
            let count = cpuinfo
                .lines()
                .filter(|line| line.starts_with("processor"))
                .count();
            if count > 0 {
                return count;
            }
        }
    }
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
}

fn load_average_1m() -> Option<f64> {
    #[cfg(target_os = "linux")]
    {
        let loadavg = std::fs::read_to_string("/proc/loadavg").ok()?;
        loadavg.split_whitespace().next()?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn cpu_model() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        let cpuinfo = std::fs::read_to_string("/proc/cpuinfo").ok()?;
        for line in cpuinfo.lines() {
            if let Some(value) = line.strip_prefix("model name") {
                let value = value.trim().trim_start_matches(':').trim();
                if !value.is_empty() {
                    return Some(value.to_string());
                }
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        command_stdout("sysctl", &["-n", "machdep.cpu.brand_string"])
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}
