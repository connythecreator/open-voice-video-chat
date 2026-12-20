#![cfg(windows)]
//! WASAPI capture and playback on the virtual devices the Wine gate creates.
//!
//! The gate starts PipeWire-Pulse with a null sink named `ovvc_out`. Wine's
//! winepulse driver exposes that sink to WASAPI, and the sink's monitor is an
//! input. Both are selected by description, a tone is written to the sink and
//! the same tone is read back from the monitor, so a missing device or a dead
//! stream fails here instead of falling back to the null backend.

use std::time::{Duration, Instant};

use ovvc_audio::{BackendKind, DeviceDirection, EngineConfig, build_backend, list_devices};

const SINK: &str = "ovvc_out";
const MONITOR: &str = "Monitor of ovvc_out";

fn device_name(description: &str, direction: DeviceDirection) -> String {
    let devices = list_devices().expect("list WASAPI devices");
    assert!(!devices.is_empty(), "WASAPI returned no devices");
    devices
        .into_iter()
        .find(|device| device.description == description && device.direction == direction)
        .unwrap_or_else(|| panic!("no WASAPI device described as {description:?}"))
        .name
}

#[test]
fn wasapi_captures_and_plays_on_the_virtual_devices() {
    let capture_device = device_name(MONITOR, DeviceDirection::Input);
    let playback_device = device_name(SINK, DeviceDirection::Output);
    let config = EngineConfig {
        sample_rate: 48_000,
        frame_ms: 20,
        channels: 1,
        capture_device,
        playback_device,
        ..EngineConfig::default()
    };
    let (mut backend, name) =
        build_backend(BackendKind::Wasapi, &config).expect("build the WASAPI backend");
    assert_eq!(name, "wasapi");
    backend
        .start(&config)
        .expect("open the virtual WASAPI devices");

    let samples = config.frame_samples();
    let mut phase = 0.0f32;
    let mut played = 0u64;
    for _ in 0..25 {
        let frame: Vec<i16> = (0..samples)
            .map(|_| {
                phase += std::f32::consts::TAU * 440.0 / 48_000.0;
                (phase.sin() * 12_000.0) as i16
            })
            .collect();
        backend
            .write_playback(&frame)
            .expect("write a playback frame");
        played += 1;
        std::thread::sleep(Duration::from_millis(20));
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut captured = 0u64;
    let mut peak = 0i16;
    while Instant::now() < deadline && captured < 25 {
        if let Some(frame) = backend.read_capture().expect("read a capture frame") {
            captured += 1;
            for sample in frame {
                peak = peak.max(sample.abs());
            }
        }
    }
    let stats = backend.stats();
    backend.stop().expect("close the WASAPI devices");

    assert_eq!(played, 25);
    assert!(captured > 0, "WASAPI captured no frames from {MONITOR:?}");
    assert!(
        stats.playback_frames > 0,
        "WASAPI played no frames to {SINK:?}"
    );
    assert!(
        peak > 0,
        "WASAPI captured only silence from {MONITOR:?}: {stats:?}"
    );
}
