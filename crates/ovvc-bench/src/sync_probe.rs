use serde::Serialize;

/// Why the two-daemon convergence number is not in this slice.
pub const DEFERRED_SYNC_REASON: &str = "A two-daemon measurement needs the daemon IPC harness: two stores, two \
     libp2p nodes, a real event propagated over the local transport, and a \
     wall-clock wait on the receiving side. That harness is not part of this \
     measurement-only slice. The subcommand reports this plan instead of \
     inventing a number; it is the next capacity slice.";

/// The shape of the deferred measurement, so the next slice has a starting
/// point and the current report can state exactly what is missing.
#[derive(Debug, Clone, Serialize)]
pub struct SyncProbePlan {
    pub status: &'static str,
    pub reason: &'static str,
    pub planned_measurement: &'static str,
    pub requires: Vec<&'static str>,
}

impl SyncProbePlan {
    pub fn deferred() -> Self {
        Self {
            status: "deferred",
            reason: DEFERRED_SYNC_REASON,
            planned_measurement: "send one message to daemon A, wait until daemon B reads the same event, and \
                 report p50/p95 convergence latency over N samples",
            requires: vec![
                "two temporary data directories with separate identities",
                "two daemons on loopback with OVVC_NET_ALLOW_LOCAL=1",
                "a deterministic sender/receiver loop that waits on observable state, not sleep",
                "a timeout and per-sample cleanup so a failed join cannot hang the run",
            ],
        }
    }
}
