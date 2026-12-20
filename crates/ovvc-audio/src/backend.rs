//! Device backends for capture and playback.
//!
//! The engine talks to one [`AudioBackend`], never to a device API directly.
//! [`NullBackend`] drives the synthetic source and null sink from `ovvc-media`
//! so the whole engine can run in CI, and `PipeWireBackend` implements the
//! same trait when the `pipewire` feature is compiled in.

use ovvc_media::MediaError;
use ovvc_media::VoiceProfile;
use ovvc_media::codec::ProfileSet;
use ovvc_media::loopback::{AudioSink, AudioSource, NullSink, SyntheticSource};
use ovvc_media::pipeline::{AudioNodeKind, AudioPipeline, PipelineRole};
use serde::{Deserialize, Serialize};

use crate::error::{AudioError, Result};

/// The tone [`NullBackend`] generates by default, in Hz.
pub const DEFAULT_TONE_HZ: f32 = 1_000.0;

/// Settings shared by the codec, the jitter buffer and the device backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineConfig {
    /// Samples per second per channel. Only 48 kHz is supported.
    pub sample_rate: u32,
    /// Length of one Opus frame in milliseconds: 10, 20 or 40.
    pub frame_ms: u16,
    /// Interleaved channels. Only mono is supported.
    pub channels: u8,
    /// The best voice profile this call may use. A lower tier is allowed.
    pub profile_ceiling: VoiceProfile,
    /// The profiles this call may choose between.
    pub allowed_profiles: ProfileSet,
    /// Packets the jitter buffer collects before it starts playout.
    pub jitter_depth: usize,
    /// The microphone processing graph, ending at the encoder.
    pub capture_pipeline: AudioPipeline,
    /// The per-peer playback graph, from decoders through the mixer to the
    /// speaker.
    pub playback_pipeline: AudioPipeline,
    /// ALSA capture device name. `"default"` follows the desktop server and
    /// the system default source.
    pub capture_device: String,
    /// ALSA playback device name. `"default"` follows the desktop server and
    /// the system default sink.
    pub playback_device: String,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let pipelines = crate::pipeline_config::default_pipelines();
        Self {
            sample_rate: 48_000,
            frame_ms: 20,
            channels: 1,
            profile_ceiling: VoiceProfile::Standard,
            allowed_profiles: ProfileSet::OPUS,
            jitter_depth: 3,
            capture_pipeline: pipelines.capture,
            playback_pipeline: pipelines.playback,
            capture_device: "default".to_string(),
            playback_device: "default".to_string(),
        }
    }
}

impl EngineConfig {
    /// Reject a config the codec or backend cannot honour.
    pub fn validate(&self) -> Result<()> {
        if self.sample_rate != 48_000 {
            return Err(AudioError::Config(format!(
                "the audio engine runs at 48 kHz, got {} Hz",
                self.sample_rate
            )));
        }
        if !ovvc_media::SUPPORTED_FRAME_MS.contains(&self.frame_ms) {
            return Err(AudioError::Config(format!(
                "unsupported frame size {} ms, expected one of {:?}",
                self.frame_ms,
                ovvc_media::SUPPORTED_FRAME_MS
            )));
        }
        if self.channels != 1 {
            return Err(AudioError::Config(format!(
                "only mono is supported, got {} channels",
                self.channels
            )));
        }
        if self.profile_ceiling == VoiceProfile::Minimal {
            return Err(AudioError::Config(
                "Codec 2 is not implemented in this build".to_string(),
            ));
        }
        if self
            .allowed_profiles
            .intersection(ProfileSet::at_or_below(self.profile_ceiling))
            .preferred()
            .is_none()
        {
            return Err(AudioError::Config(
                "the allowed voice profiles are empty under the ceiling".to_string(),
            ));
        }
        if !(1..=16).contains(&self.jitter_depth) {
            return Err(AudioError::Config(format!(
                "jitter depth {} is outside 1..=16",
                self.jitter_depth
            )));
        }
        for (label, device) in [
            ("capture_device", &self.capture_device),
            ("playback_device", &self.playback_device),
        ] {
            if device.is_empty() || device.len() > 256 {
                return Err(AudioError::Config(format!(
                    "{label} must be 1 to 256 bytes, got {}",
                    device.len()
                )));
            }
            if device.contains('\0') {
                return Err(AudioError::Config(format!("{label} contains a NUL byte")));
            }
        }
        validate_pipeline(&self.capture_pipeline, PipelineRole::Capture, "capture")?;
        validate_pipeline(&self.playback_pipeline, PipelineRole::Playback, "playback")?;
        Ok(())
    }

    /// Interleaved samples in one frame at the configured rate and channels.
    pub fn frame_samples(&self) -> usize {
        (self.sample_rate as usize / 1_000)
            * usize::from(self.frame_ms)
            * usize::from(self.channels)
    }
}

/// Validate one processing graph, its role and the shape the engine runs.
fn validate_pipeline(pipeline: &AudioPipeline, role: PipelineRole, label: &str) -> Result<()> {
    pipeline
        .validate()
        .map_err(|err| AudioError::Config(format!("{label} pipeline is invalid: {err}")))?;
    if pipeline.role != role {
        return Err(AudioError::Config(format!(
            "{label} pipeline has role {:?}, expected {role:?}",
            pipeline.role
        )));
    }
    crate::pipeline_config::require_executable(pipeline, role)
        .map_err(|message| AudioError::Config(format!("{label} pipeline {message}")))?;
    Ok(())
}

/// The linear gain a pipeline's `Gain` node asks for.
///
/// Configuration validation accepts exactly one gain in the position the
/// engine executes, so this reads the only one. `params["gain"]` is parsed as
/// a linear multiplier and defaults to 1.0 when the node has no setting. A
/// hand-built engine that skipped validation falls back to unity rather than
/// failing mid-frame.
pub(crate) fn pipeline_gain(pipeline: &AudioPipeline) -> f32 {
    for node in &pipeline.nodes {
        if node.kind == AudioNodeKind::Gain {
            return node
                .params
                .get("gain")
                .and_then(|raw| raw.trim().parse::<f32>().ok())
                .filter(|gain| gain.is_finite() && *gain >= 0.0)
                .unwrap_or(1.0);
        }
    }
    1.0
}

/// Counters a backend reports after it has run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackendStats {
    /// Frames handed to the engine by [`AudioBackend::read_capture`].
    pub capture_frames: u64,
    /// Frames accepted by [`AudioBackend::write_playback`].
    pub playback_frames: u64,
    /// Device underruns or overruns. The null backend never has any.
    pub xruns: u64,
    /// Estimated device latency in milliseconds.
    pub latency_ms: u64,
}

/// A capture and playback device the engine can drive.
pub trait AudioBackend {
    /// Open or reset the device for `config`.
    fn start(&mut self, config: &EngineConfig) -> Result<()>;

    /// Read the next capture frame, or `None` when the source is exhausted.
    fn read_capture(&mut self) -> Result<Option<Vec<i16>>>;

    /// Send one frame to the speaker.
    fn write_playback(&mut self, samples: &[i16]) -> Result<()>;

    /// Pause or resume capture. The engine pauses capture while muted so the
    /// backend does not accumulate microphone audio it will never read.
    ///
    /// The default is a no-op, which is correct for a backend whose source
    /// only advances when [`AudioBackend::read_capture`] is called.
    fn set_capture_active(&mut self, _active: bool) -> Result<()> {
        Ok(())
    }

    /// The counters accumulated since the last start.
    fn stats(&self) -> BackendStats;

    /// Close the device. The null backend has nothing to close.
    fn stop(&mut self) -> Result<()> {
        Ok(())
    }
}

/// A backend with no device attached: a synthetic source and a measuring sink.
pub struct NullBackend {
    config: EngineConfig,
    source: SyntheticSource,
    sink: NullSink,
    stats: BackendStats,
    tone_hz: f32,
}

impl NullBackend {
    /// Build a null backend that emits a 1 kHz tone.
    pub fn new(config: EngineConfig) -> Self {
        Self::with_tone(config, DEFAULT_TONE_HZ)
    }

    /// Build a null backend that emits `tone_hz`. A frequency of zero is a
    /// silent source, which is useful for push-to-talk tests.
    pub fn with_tone(config: EngineConfig, tone_hz: f32) -> Self {
        let source = Self::source_for(&config, tone_hz);
        Self {
            config,
            source,
            sink: NullSink::new(),
            stats: BackendStats::default(),
            tone_hz,
        }
    }

    /// Build a silent null backend.
    pub fn silent(config: EngineConfig) -> Self {
        Self::with_tone(config, 0.0)
    }

    /// The sink, so a test can read the measured level.
    pub fn sink(&self) -> &NullSink {
        &self.sink
    }

    fn source_for(config: &EngineConfig, tone_hz: f32) -> SyntheticSource {
        SyntheticSource::sine(
            config.sample_rate,
            config.channels,
            config.frame_ms,
            tone_hz,
        )
    }
}

impl AudioBackend for NullBackend {
    fn start(&mut self, config: &EngineConfig) -> Result<()> {
        config.validate()?;
        self.config = config.clone();
        self.source = Self::source_for(config, self.tone_hz);
        self.sink.reset();
        self.stats = BackendStats::default();
        Ok(())
    }

    fn read_capture(&mut self) -> Result<Option<Vec<i16>>> {
        match self.source.read().map_err(backend_error)? {
            Some(frame) => {
                self.stats.capture_frames = self.stats.capture_frames.saturating_add(1);
                Ok(Some(frame))
            }
            None => Ok(None),
        }
    }

    fn write_playback(&mut self, samples: &[i16]) -> Result<()> {
        if samples.len() != self.config.frame_samples() {
            return Err(AudioError::Backend(format!(
                "playback frame is {} samples, expected {}",
                samples.len(),
                self.config.frame_samples()
            )));
        }
        self.sink.write(samples).map_err(backend_error)?;
        self.stats.playback_frames = self.stats.playback_frames.saturating_add(1);
        Ok(())
    }

    fn stats(&self) -> BackendStats {
        BackendStats {
            capture_frames: self.stats.capture_frames,
            playback_frames: self.sink.frames_written(),
            xruns: 0,
            latency_ms: u64::from(self.config.frame_ms),
        }
    }
}

/// One capture or playback device a picker can offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDevice {
    /// The name to store in the config and pass to the backend.
    pub name: String,
    /// A human-readable description for the picker.
    pub description: String,
    pub direction: DeviceDirection,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeviceDirection {
    Input,
    Output,
    Both,
}

/// The devices the local backend can open.
///
/// The portable backend is ALSA, so this asks `libasound` for its PCM hints.
/// A non-Linux build has no device names to choose and returns an empty list.
pub fn list_devices() -> Result<Vec<AudioDevice>> {
    #[cfg(target_os = "linux")]
    {
        crate::alsa::list_devices()
    }
    #[cfg(windows)]
    {
        crate::wasapi::list_devices()
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        Ok(Vec::new())
    }
}

/// Which device backend a call should use.
///
/// [`BackendKind::Auto`] may fall back to the null backend with a name of
/// `"null"`; an explicit [`BackendKind::PipeWire`] must open the device or
/// fail, so a caller can tell the difference between "no device requested" and
/// "the device is broken".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    /// Use the platform's native device, then null, stopping at the first that
    /// starts.
    #[default]
    Auto,
    /// A hardware-free backend, silent in production and measured by tests.
    Null,
    /// The native Windows WASAPI capture and playback device.
    Wasapi,
    /// The native PipeWire capture and playback device.
    PipeWire,
    /// The portable ALSA device, loaded from `libasound.so.2` at runtime.
    Alsa,
}

impl BackendKind {
    /// Parse a backend name, case-insensitively.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "null" => Some(Self::Null),
            "wasapi" => Some(Self::Wasapi),
            "pipewire" => Some(Self::PipeWire),
            "alsa" => Some(Self::Alsa),
            _ => None,
        }
    }

    /// The canonical name, as reported to the daemon and the UI.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Null => "null",
            Self::Wasapi => "wasapi",
            Self::PipeWire => "pipewire",
            Self::Alsa => "alsa",
        }
    }
}

/// Whether this build compiled the Windows WASAPI backend.
pub fn wasapi_compiled() -> bool {
    cfg!(windows)
}

/// Whether this build compiled the native PipeWire backend.
pub fn pipewire_compiled() -> bool {
    cfg!(all(target_os = "linux", feature = "pipewire"))
}

/// Whether this build compiled the ALSA backend.
///
/// ALSA is always compiled on Linux. It loads `libasound.so.2` at runtime, so
/// the build needs no headers and the binary starts on a machine without the
/// library; [`BackendKind::Alsa`] then reports a backend error instead.
pub fn alsa_compiled() -> bool {
    cfg!(target_os = "linux")
}

/// The device backends this build compiled in, in a stable order with `null`
/// first. The daemon reports this so a user can see that a default build has
/// no live device before a call rather than after a silent one.
pub fn compiled_backends() -> Vec<&'static str> {
    let mut backends = vec!["null"];
    if wasapi_compiled() {
        backends.push("wasapi");
    }
    if alsa_compiled() {
        backends.push("alsa");
    }
    if pipewire_compiled() {
        backends.push("pipewire");
    }
    backends
}

/// The backends to try for `kind`, best first.
///
/// `auto` tries the native PipeWire backend when it is compiled, then the
/// portable ALSA backend on Linux, then null. An explicit kind is alone, so a
/// configuration mistake cannot silently fall back to a different device.
pub fn backend_candidates(kind: BackendKind) -> Vec<BackendKind> {
    match kind {
        BackendKind::Auto => {
            let mut candidates = Vec::new();
            if wasapi_compiled() {
                candidates.push(BackendKind::Wasapi);
            }
            if pipewire_compiled() {
                candidates.push(BackendKind::PipeWire);
            }
            if alsa_compiled() {
                candidates.push(BackendKind::Alsa);
            }
            candidates.push(BackendKind::Null);
            candidates
        }
        explicit => vec![explicit],
    }
}

/// The backend a call will try to open.
///
/// [`BackendKind::Auto`] cannot be resolved without opening a device: on a
/// PipeWire build it tries the device and silently falls back to `null` when
/// the server or device is not reachable. Reporting `pipewire` here would
/// claim a live device the service may never open, so an auto build reports
/// `auto` and lets the per-call stats name the backend that actually started.
/// On a build without the feature, auto can only ever be `null`.
pub fn resolved_backend(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Null => "null",
        BackendKind::Wasapi => "wasapi",
        BackendKind::PipeWire => "pipewire",
        BackendKind::Alsa => "alsa",
        BackendKind::Auto if alsa_compiled() || pipewire_compiled() || wasapi_compiled() => "auto",
        BackendKind::Auto => "null",
    }
}

/// Refuse an explicitly requested backend this build cannot open.
///
/// [`BackendKind::Auto`] is always allowed because it has a documented
/// fallback. An explicit `pipewire` on a build without the feature is a
/// configuration mistake, and starting a call only to find no audio service is
/// worse than refusing it at the daemon boundary.
pub fn validate_backend(kind: BackendKind) -> Result<()> {
    match kind {
        BackendKind::Wasapi if !wasapi_compiled() => Err(AudioError::Backend(
            "the WASAPI backend is Windows only; use the null backend on this platform".to_string(),
        )),
        BackendKind::PipeWire if !pipewire_compiled() => Err(AudioError::Backend(
            "built without the pipewire feature; rebuild with `--features pipewire` or set \
             [audio] backend = \"null\""
                .to_string(),
        )),
        BackendKind::Alsa if !alsa_compiled() => Err(AudioError::Backend(
            "the ALSA backend is Linux only; use the null backend on this platform".to_string(),
        )),
        _ => Ok(()),
    }
}

/// The null backend a service opens.
///
/// Without a device the source is silent, because a tone belongs to a test
/// fixture rather than a call. [`build_backend_with_tone`] carries the tone a
/// test asked for, so the library never reads a process-global test hook.
fn null_backend(config: &EngineConfig, tone_hz: Option<f32>) -> Box<dyn AudioBackend> {
    match tone_hz {
        Some(hz) => Box::new(NullBackend::with_tone(config.clone(), hz)),
        None => Box::new(NullBackend::silent(config.clone())),
    }
}

/// Build an unstarted backend of the requested kind.
///
/// Returns the backend and the name of the device it will try to open. An
/// auto build on a PipeWire host returns `pipewire`; the service falls back to
/// null if starting it fails. The engine owns the single
/// [`AudioBackend::start`] call, which keeps a backend that starts itself from
/// being opened twice. The null backend is silent; [`build_backend_with_tone`]
/// supplies a fixture tone.
pub fn build_backend(
    kind: BackendKind,
    config: &EngineConfig,
) -> Result<(Box<dyn AudioBackend>, &'static str)> {
    build_backend_with_tone(kind, config, None)
}

/// Build an unstarted backend that emits `tone_hz` when it is the null one.
pub fn build_backend_with_tone(
    kind: BackendKind,
    config: &EngineConfig,
    tone_hz: Option<f32>,
) -> Result<(Box<dyn AudioBackend>, &'static str)> {
    match kind {
        BackendKind::Null => Ok((null_backend(config, tone_hz), "null")),
        BackendKind::Wasapi => wasapi_backend(config, tone_hz),
        BackendKind::PipeWire => pipewire_backend(config, tone_hz),
        BackendKind::Alsa => alsa_backend(config, tone_hz),
        BackendKind::Auto => Ok(auto_backend(config, tone_hz)),
    }
}

#[cfg(target_os = "linux")]
fn alsa_backend(
    _config: &EngineConfig,
    _tone_hz: Option<f32>,
) -> Result<(Box<dyn AudioBackend>, &'static str)> {
    Ok((Box::new(crate::alsa::AlsaBackend::new()), "alsa"))
}

#[cfg(not(target_os = "linux"))]
fn alsa_backend(
    _config: &EngineConfig,
    _tone_hz: Option<f32>,
) -> Result<(Box<dyn AudioBackend>, &'static str)> {
    Err(AudioError::Backend(
        "the ALSA backend is Linux only".to_string(),
    ))
}

#[cfg(windows)]
fn wasapi_backend(
    _config: &EngineConfig,
    _tone_hz: Option<f32>,
) -> Result<(Box<dyn AudioBackend>, &'static str)> {
    Ok((Box::new(crate::wasapi::WasapiBackend::new()), "wasapi"))
}

#[cfg(not(windows))]
fn wasapi_backend(
    _config: &EngineConfig,
    _tone_hz: Option<f32>,
) -> Result<(Box<dyn AudioBackend>, &'static str)> {
    Err(AudioError::Backend(
        "the WASAPI backend is Windows only".to_string(),
    ))
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
fn pipewire_backend(
    _config: &EngineConfig,
    _tone_hz: Option<f32>,
) -> Result<(Box<dyn AudioBackend>, &'static str)> {
    Ok((
        Box::new(crate::pipewire::PipeWireBackend::new()),
        "pipewire",
    ))
}

#[cfg(not(all(target_os = "linux", feature = "pipewire")))]
fn pipewire_backend(
    _config: &EngineConfig,
    _tone_hz: Option<f32>,
) -> Result<(Box<dyn AudioBackend>, &'static str)> {
    Err(AudioError::Backend(
        "built without the pipewire feature".to_string(),
    ))
}

fn auto_backend(
    config: &EngineConfig,
    tone_hz: Option<f32>,
) -> (Box<dyn AudioBackend>, &'static str) {
    // The service retries the remaining candidates when starting this one
    // fails. If even building the first candidate fails, null is the only
    // backend left.
    let kind = backend_candidates(BackendKind::Auto)
        .into_iter()
        .next()
        .unwrap_or(BackendKind::Null);
    build_backend_with_tone(kind, config, tone_hz)
        .unwrap_or_else(|_| (null_backend(config, tone_hz), "null"))
}

fn backend_error(err: MediaError) -> AudioError {
    AudioError::Backend(err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_media::pipeline::MAX_SOURCES;

    #[test]
    fn the_alsa_backend_has_a_stable_name_and_parses() {
        assert_eq!(BackendKind::parse("alsa"), Some(BackendKind::Alsa));
        assert_eq!(BackendKind::Alsa.as_str(), "alsa");
        assert_eq!(BackendKind::parse("wasapi"), Some(BackendKind::Wasapi));
        assert_eq!(BackendKind::Wasapi.as_str(), "wasapi");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_linux_build_always_offers_alsa() {
        assert!(compiled_backends().contains(&"alsa"));
        assert!(validate_backend(BackendKind::Alsa).is_ok());
        assert_eq!(resolved_backend(BackendKind::Auto), "auto");
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn a_non_linux_build_refuses_an_explicit_alsa_backend() {
        assert!(validate_backend(BackendKind::Alsa).is_err());
        assert!(!compiled_backends().contains(&"alsa"));
    }

    #[test]
    fn the_device_list_is_available_and_has_both_directions() {
        let devices = list_devices().expect("device enumeration");
        #[cfg(target_os = "linux")]
        {
            if devices.is_empty() {
                // CI and headless hosts have libasound but no PCM device. The
                // picker is still covered by the null-backend tests; these
                // assertions need a real sound card.
                eprintln!("skipping device assertions: no ALSA PCM in this environment");
                return;
            }
            assert!(
                devices.iter().any(|device| device.name == "default"),
                "the system default must be offered in {devices:?}"
            );
            assert!(
                devices
                    .iter()
                    .all(|device| device.name == "default" || device.name.starts_with("plughw:")),
                "the picker must not expose raw ALSA aliases: {devices:?}"
            );
            assert!(
                devices.iter().any(|device| matches!(
                    device.direction,
                    DeviceDirection::Input | DeviceDirection::Both
                )),
                "no capture device in {devices:?}"
            );
            assert!(
                devices.iter().any(|device| matches!(
                    device.direction,
                    DeviceDirection::Output | DeviceDirection::Both
                )),
                "no playback device in {devices:?}"
            );
        }
        for device in devices {
            assert!(!device.name.is_empty());
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_windows_build_always_offers_wasapi() {
        assert!(compiled_backends().contains(&"wasapi"));
        assert!(validate_backend(BackendKind::Wasapi).is_ok());
        assert_eq!(resolved_backend(BackendKind::Wasapi), "wasapi");
        assert_eq!(resolved_backend(BackendKind::Auto), "auto");
        assert_eq!(
            backend_candidates(BackendKind::Auto).first(),
            Some(&BackendKind::Wasapi)
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn a_non_windows_build_refuses_an_explicit_wasapi_backend() {
        assert!(validate_backend(BackendKind::Wasapi).is_err());
        assert!(!compiled_backends().contains(&"wasapi"));
    }

    #[test]
    fn auto_tries_the_platform_backend_then_null() {
        let mut expected = Vec::new();
        if wasapi_compiled() {
            expected.push(BackendKind::Wasapi);
        }
        if pipewire_compiled() {
            expected.push(BackendKind::PipeWire);
        }
        if alsa_compiled() {
            expected.push(BackendKind::Alsa);
        }
        expected.push(BackendKind::Null);
        assert_eq!(backend_candidates(BackendKind::Auto), expected);
    }

    #[test]
    fn an_explicit_backend_is_the_only_candidate() {
        assert_eq!(
            backend_candidates(BackendKind::Null),
            vec![BackendKind::Null]
        );
        assert_eq!(
            backend_candidates(BackendKind::Alsa),
            vec![BackendKind::Alsa]
        );
        assert_eq!(
            backend_candidates(BackendKind::Wasapi),
            vec![BackendKind::Wasapi]
        );
        assert_eq!(
            backend_candidates(BackendKind::PipeWire),
            vec![BackendKind::PipeWire]
        );
    }

    #[test]
    fn the_default_config_values_are_the_documented_ones() {
        let config = EngineConfig::default();
        assert_eq!(config.sample_rate, 48_000);
        assert_eq!(config.frame_ms, 20);
        assert_eq!(config.channels, 1);
        assert_eq!(config.profile_ceiling, VoiceProfile::Standard);
        assert_eq!(config.jitter_depth, 3);
        assert_eq!(config.frame_samples(), 960);
        config.validate().expect("the default config is valid");
    }

    #[test]
    fn invalid_configs_are_rejected() {
        let config = EngineConfig {
            sample_rate: 44_100,
            ..EngineConfig::default()
        };
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));

        let config = EngineConfig {
            frame_ms: 5,
            ..EngineConfig::default()
        };
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));

        let config = EngineConfig {
            channels: 2,
            ..EngineConfig::default()
        };
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));

        let config = EngineConfig {
            jitter_depth: 0,
            ..EngineConfig::default()
        };
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));
    }

    #[test]
    fn a_codec2_ceiling_is_rejected() {
        let config = EngineConfig {
            profile_ceiling: VoiceProfile::Minimal,
            ..EngineConfig::default()
        };
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));
    }

    #[test]
    fn the_null_backend_counts_capture_and_playback() {
        let config = EngineConfig::default();
        let mut backend = NullBackend::new(config.clone());
        backend.start(&config).expect("start");

        let frame = backend.read_capture().expect("read").expect("frame");
        assert_eq!(frame.len(), config.frame_samples());
        backend.write_playback(&frame).expect("write");

        let stats = backend.stats();
        assert_eq!(stats.capture_frames, 1);
        assert_eq!(stats.playback_frames, 1);
        assert_eq!(stats.xruns, 0);
        assert_eq!(stats.latency_ms, u64::from(config.frame_ms));
        backend.stop().expect("stop");
    }

    #[test]
    fn start_resets_the_counters() {
        let config = EngineConfig::default();
        let mut backend = NullBackend::new(config.clone());
        backend.start(&config).expect("start");
        backend.read_capture().expect("read");
        backend
            .write_playback(&vec![0i16; config.frame_samples()])
            .expect("write");
        assert_eq!(backend.stats().capture_frames, 1);

        backend.start(&config).expect("restart");
        assert_eq!(backend.stats().capture_frames, 0);
        assert_eq!(backend.stats().playback_frames, 0);
    }

    #[test]
    fn the_default_config_carries_both_pipelines() {
        let config = EngineConfig::default();
        assert_eq!(config.capture_pipeline.role, PipelineRole::Capture);
        assert_eq!(config.playback_pipeline.role, PipelineRole::Playback);
        assert_eq!(config.playback_pipeline.inputs.len(), MAX_SOURCES);
        config.validate().expect("the default pipelines validate");
    }

    #[test]
    fn a_pipeline_with_the_wrong_role_is_rejected() {
        let mut config = EngineConfig::default();
        config.capture_pipeline.role = PipelineRole::Playback;
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));

        let mut config = EngineConfig::default();
        config.playback_pipeline.role = PipelineRole::Capture;
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));
    }

    #[test]
    fn a_bad_gain_value_is_rejected_by_config_validation() {
        let mut config = EngineConfig::default();
        {
            let gain = config
                .playback_pipeline
                .nodes
                .iter_mut()
                .find(|node| node.kind == AudioNodeKind::Gain)
                .expect("the default playback graph has a gain");
            gain.params
                .insert("gain".to_string(), "not-a-number".to_string());
        }
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));

        {
            let gain = config
                .playback_pipeline
                .nodes
                .iter_mut()
                .find(|node| node.kind == AudioNodeKind::Gain)
                .expect("the default playback graph has a gain");
            gain.params.insert("gain".to_string(), "-1".to_string());
        }
        assert!(matches!(config.validate(), Err(AudioError::Config(_))));
    }

    #[test]
    fn backend_kind_parses_and_round_trips_its_names() {
        for (name, kind) in [
            ("auto", BackendKind::Auto),
            ("null", BackendKind::Null),
            ("wasapi", BackendKind::Wasapi),
            ("pipewire", BackendKind::PipeWire),
            ("alsa", BackendKind::Alsa),
            ("  AUTO  ", BackendKind::Auto),
            (" Null ", BackendKind::Null),
            ("WASAPI", BackendKind::Wasapi),
            ("PipeWire", BackendKind::PipeWire),
            (" ALSA ", BackendKind::Alsa),
        ] {
            assert_eq!(BackendKind::parse(name), Some(kind), "{name:?}");
        }
        assert_eq!(BackendKind::parse("bogus"), None);
        assert_eq!(BackendKind::parse(""), None);

        for kind in [
            BackendKind::Auto,
            BackendKind::Null,
            BackendKind::Wasapi,
            BackendKind::PipeWire,
            BackendKind::Alsa,
        ] {
            assert_eq!(BackendKind::parse(kind.as_str()), Some(kind));
        }
    }

    #[test]
    fn null_builds_a_silent_backend_and_auto_prefers_the_first_candidate() {
        let config = EngineConfig::default();
        let (_backend, name) = build_backend(BackendKind::Null, &config).expect("null backend");
        assert_eq!(name, "null");

        let (_backend, auto_name) =
            build_backend(BackendKind::Auto, &config).expect("auto backend");
        let expected = backend_candidates(BackendKind::Auto)
            .first()
            .map(|kind| kind.as_str());
        assert_eq!(Some(auto_name), expected);
    }

    #[test]
    fn the_compiled_backend_report_matches_the_feature_set() {
        let backends = compiled_backends();
        assert_eq!(backends.first(), Some(&"null"), "null must always compile");
        assert_eq!(resolved_backend(BackendKind::Null), "null");
        assert!(validate_backend(BackendKind::Null).is_ok());
        assert!(validate_backend(BackendKind::Auto).is_ok());

        if alsa_compiled() {
            assert!(backends.contains(&"alsa"));
            assert_eq!(resolved_backend(BackendKind::Alsa), "alsa");
            assert!(validate_backend(BackendKind::Alsa).is_ok());
        } else {
            assert!(!backends.contains(&"alsa"));
            assert!(validate_backend(BackendKind::Alsa).is_err());
        }

        if pipewire_compiled() {
            assert!(backends.contains(&"pipewire"));
            assert_eq!(resolved_backend(BackendKind::PipeWire), "pipewire");
            assert!(validate_backend(BackendKind::PipeWire).is_ok());
        } else {
            assert!(!backends.contains(&"pipewire"));
            let error = validate_backend(BackendKind::PipeWire)
                .expect_err("an explicit pipewire backend must be refused");
            assert!(
                error
                    .to_string()
                    .contains("built without the pipewire feature"),
                "unexpected error: {error}"
            );
        }

        if wasapi_compiled() {
            assert!(backends.contains(&"wasapi"));
            assert_eq!(resolved_backend(BackendKind::Wasapi), "wasapi");
            assert!(validate_backend(BackendKind::Wasapi).is_ok());
        } else {
            assert!(!backends.contains(&"wasapi"));
            assert!(validate_backend(BackendKind::Wasapi).is_err());
        }

        let expected_auto = if alsa_compiled() || pipewire_compiled() || wasapi_compiled() {
            "auto"
        } else {
            "null"
        };
        assert_eq!(
            resolved_backend(BackendKind::Auto),
            expected_auto,
            "auto must not claim a device it may fall back from"
        );
    }

    #[cfg(not(all(target_os = "linux", feature = "pipewire")))]
    #[test]
    fn explicit_pipewire_without_the_feature_is_an_error() {
        let err = match build_backend(BackendKind::PipeWire, &EngineConfig::default()) {
            Ok(_) => panic!("pipewire must not silently fall back"),
            Err(err) => err,
        };
        assert!(
            err.to_string()
                .contains("built without the pipewire feature"),
            "unexpected error: {err}"
        );
    }
}
