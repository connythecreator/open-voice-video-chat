//! Opus coding, device backends and the voice media engine for ovvc.
//!
//! The transport-free media types live in `ovvc-media`. This crate joins them
//! to a real codec and a capture/playback device:
//!
//! * [`codec`] — 48 kHz mono Opus encoding, with one [`OpusDecoder`] per peer;
//! * [`backend`] — [`EngineConfig`], [`AudioBackend`], [`BackendKind`] and the
//!   [`NullBackend`] used by tests and the CI probe;
//! * [`engine`] — [`AudioEngine`], which captures, encodes, jitter-buffers one
//!   stream per remote author, decodes, mixes and plays, and applies mute,
//!   deafen and push-to-talk;
//! * [`hub_mixer`] — [`HubMixer`], the star-hub path that decodes every leaf
//!   once, mixes per listener without that listener's own stream, and encodes
//!   a separate downlink for each leaf;
//! * [`service`] — a threaded call service with a command channel and
//!   broadcast events;
//! * [`pipeline_config`] — loading the capture and playback graphs from TOML.
//!
//! The portable ALSA backend sits behind the same [`AudioBackend`] trait. It is
//! always compiled on Linux and loads `libasound.so.2` at runtime, so the
//! default build needs no ALSA headers and the binary starts without the
//! library. The native PipeWire backend is compiled only with the `pipewire`
//! feature. Both are `!Send`, so the service builds and drives them inside a
//! dedicated OS thread. `Auto` tries PipeWire, then ALSA, then null.
//!
//! [`FrameCodec`]: ovvc_media::loopback::FrameCodec

pub mod aec;
pub mod backend;
pub mod codec;
pub mod engine;
pub mod error;
pub mod hub_mixer;
pub mod pipeline_config;
pub mod screen_audio;
pub mod service;
pub mod spectrum;

#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub mod pipewire;

/// The Windows WASAPI device, compiled into every Windows build.
#[cfg(windows)]
pub mod wasapi;

/// The portable ALSA device, loaded from `libasound.so.2` at runtime.
#[cfg(target_os = "linux")]
pub mod alsa;

pub use aec::EchoCanceller;
pub use backend::{
    AudioBackend, AudioDevice, BackendKind, BackendStats, DeviceDirection, EngineConfig,
    NullBackend, alsa_compiled, backend_candidates, build_backend, build_backend_with_tone,
    compiled_backends, list_devices, pipewire_compiled, resolved_backend, validate_backend,
    wasapi_compiled,
};
pub use codec::{OpusCodec, OpusDecoder, OpusEncoder};
pub use engine::{AudioEngine, EngineStats, InputMode, sensitivity_db};
pub use error::{AudioError, Result};
pub use hub_mixer::{
    HubMixFrame, HubMixer, HubMixerStats, ListenerFrame, ListenerOutcome, ListenerStats,
    ReceiveOutcome, SourceStats,
};
pub use pipeline_config::{PipelineConfig, default_pipelines};
#[cfg(all(target_os = "linux", feature = "pipewire"))]
pub use pipewire::PipeWireBackend;
pub use screen_audio::ScreenAudio;
pub use service::{
    AudioCallConfig, AudioCommand, AudioEvent, AudioEventEnvelope, AudioHandle, AudioStats,
    SendOutcome, spawn,
};
pub use spectrum::SpectrumAnalyzer;
#[cfg(windows)]
pub use wasapi::WasapiBackend;
