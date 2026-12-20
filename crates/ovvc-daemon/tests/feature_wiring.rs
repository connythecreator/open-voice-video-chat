//! Runtime capability and backend-feature wiring, against real daemon
//! processes.
//!
//! The audit found that the daemon could not report which audio backends,
//! transports, codecs and features it compiled, so a default (null) build and
//! a PipeWire build were indistinguishable from the outside, and a configured
//! `pipewire` backend on a default build joined a call with no audio service.
//!
//! These tests start the shipped binary and assert its `Op::Capabilities`
//! report. Run the default and live forms:
//!
//! ```text
//! cargo test -p ovvc-daemon --test feature_wiring -- --test-threads=1
//! cargo test -p ovvc-daemon --test feature_wiring --features pipewire -- --test-threads=1
//! ```

#![allow(clippy::await_holding_lock)]

use std::time::Duration;

use ovvc_ipc::{CAP_CAPABILITIES, DaemonCapabilities, DaemonClient, Op, Reply};

const STARTUP: Duration = Duration::from_secs(15);
const SHUTDOWN: Duration = Duration::from_secs(10);

/// Serialize this binary's daemons and fail the test if one is left running.
fn serial() -> support::SerialGuard {
    support::serial()
}

fn pipewire_build() -> bool {
    cfg!(all(target_os = "linux", feature = "pipewire"))
}

#[path = "support/mod.rs"]
mod support;
use support::DaemonProcess;

impl DaemonProcess {
    /// Start a daemon whose config selects `backend`.
    fn start(backend: &str) -> Self {
        DaemonProcess::start_with_config(
            |data_dir, endpoint| {
                format!(
                    "data_dir = {:?}\nendpoint = {:?}\n\
                     [audio]\n\
                     backend = {:?}\n\
                     engine = \"opus\"\n\
                     sample_rate = 48000\n\
                     frame_ms = 20\n\
                     profile = \"voice-standard\"\n\
                     [media]\n\
                     transport = \"webrtc\"\n\
                     ice_servers = []\n",
                    data_dir.display().to_string(),
                    endpoint.to_string(),
                    backend,
                )
            },
            &[],
            false,
        )
    }

    async fn shutdown(&mut self, client: &DaemonClient) {
        let _ = client.call(Op::ShutdownDaemon).await;
        assert!(
            self.wait_exit(SHUTDOWN).await.is_some(),
            "daemon did not exit after ShutdownDaemon"
        );
    }
}

async fn connect(daemon: &mut DaemonProcess) -> DaemonClient {
    assert!(
        daemon.wait_for_socket(STARTUP).await,
        "daemon did not bind {}",
        daemon.endpoint()
    );
    let client = DaemonClient::new(daemon.endpoint().clone());
    client
        .wait_connected(STARTUP)
        .await
        .expect("daemon handshake");
    client
}

async fn capabilities(client: &DaemonClient) -> DaemonCapabilities {
    match client.call(Op::Capabilities).await {
        Ok(Reply::Capabilities(capabilities)) => capabilities,
        other => panic!("unexpected capability reply: {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_default_build_reports_null_and_a_pipewire_build_reports_auto() {
    let _guard = serial();
    let mut daemon = DaemonProcess::start("auto");
    let client = connect(&mut daemon).await;

    // The handshake must advertise the new op so an older daemon is never
    // sent a request it cannot parse.
    let state = client.state();
    assert!(
        state
            .capabilities
            .iter()
            .any(|name| name == CAP_CAPABILITIES),
        "Welcome did not advertise the capability report: {:?}",
        state.capabilities
    );

    let report = capabilities(&client).await;
    assert!(
        report.audio_backends_compiled.contains(&"null".to_string()),
        "the null backend must always compile: {report:?}"
    );
    assert_eq!(
        report.audio_codecs,
        vec!["opus".to_string()],
        "only Opus is implemented, never Codec2 or the lower profiles"
    );
    assert_eq!(
        report.media_transports_compiled,
        vec![
            "webrtc".to_string(),
            "udp".to_string(),
            "libp2p".to_string()
        ],
        "all three media transports must be reported"
    );
    assert_eq!(report.media_transport_selected, "webrtc");
    assert!(
        !report.video_descriptor_only,
        "this build now has a live video service and must say so: {report:?}"
    );
    assert!(
        report.features.iter().any(|feature| feature == "video"),
        "the video feature must be reported: {report:?}"
    );
    assert!(
        report.features.iter().any(|feature| feature == "e2ee"),
        "per-call E2EE must be reported: {report:?}"
    );

    if pipewire_build() {
        assert!(
            report
                .audio_backends_compiled
                .contains(&"pipewire".to_string()),
            "a pipewire build must report its backend: {report:?}"
        );
        assert_eq!(
            report.audio_backend_selected, "auto",
            "auto may fall back to null when the device cannot open, so it must not claim \
             pipewire before a call: {report:?}"
        );
        assert!(
            report
                .features
                .iter()
                .any(|feature| feature == "live-audio"),
            "a pipewire build must report live audio: {report:?}"
        );
    } else {
        let compiled = &report.audio_backends_compiled;
        assert!(
            compiled.contains(&"null".to_string()),
            "a default build must always report the null backend: {report:?}"
        );
        assert!(
            !compiled.contains(&"pipewire".to_string()),
            "a default build must not claim PipeWire: {report:?}"
        );
        // The ALSA backend is compiled on Linux and loads libasound at run
        // time, so a default Linux build reports it without claiming a live
        // call path.
        if cfg!(target_os = "linux") {
            assert!(
                compiled.contains(&"alsa".to_string()),
                "the ALSA backend is compiled on Linux: {report:?}"
            );
            assert_eq!(
                report.audio_backend_selected, "auto",
                "auto is the configured selection, and Linux has a live backend behind it: \
                 {report:?}"
            );
        } else if cfg!(target_os = "windows") {
            assert!(
                compiled.contains(&"wasapi".to_string()),
                "the WASAPI backend is compiled on Windows: {report:?}"
            );
            assert_eq!(
                report.audio_backend_selected, "auto",
                "auto is the configured selection, and Windows has WASAPI behind it: {report:?}"
            );
        } else {
            assert_eq!(
                report.audio_backend_selected, "null",
                "without a live backend auto resolves to null and says so"
            );
        }
        assert!(
            !report
                .features
                .iter()
                .any(|feature| feature == "live-audio"),
            "a default build must not claim live audio: {report:?}"
        );
    }

    daemon.shutdown(&client).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_pipewire_backend_without_the_feature_refuses_to_start() {
    let _guard = serial();
    let mut daemon = DaemonProcess::start("pipewire");

    if pipewire_build() {
        // The feature is compiled: the daemon starts and reports the
        // configured backend, without opening a device until a call.
        let client = connect(&mut daemon).await;
        let report = capabilities(&client).await;
        assert_eq!(report.audio_backend_selected, "pipewire");
        assert!(
            report
                .audio_backends_compiled
                .contains(&"pipewire".to_string())
        );
        daemon.shutdown(&client).await;
    } else {
        assert!(
            daemon.wait_exit(STARTUP).await.is_some(),
            "a default daemon must refuse audio.backend = \"pipewire\" instead of starting"
        );
        let status = daemon
            .child
            .try_wait()
            .expect("daemon status")
            .expect("daemon exited");
        assert!(
            !status.success(),
            "the daemon must exit non-zero when the backend is not compiled"
        );
        let stderr = daemon.stderr();
        assert!(
            stderr.contains("without the pipewire feature"),
            "the failure must name the missing feature: {stderr}"
        );
        assert!(
            stderr.contains("pipewire"),
            "the failure must name the configured backend: {stderr}"
        );
    }
}
