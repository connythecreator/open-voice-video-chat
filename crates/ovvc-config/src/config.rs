//! The merged configuration shape and its validation rules.
//!
//! These types describe what a user can put in a configuration file. The
//! layering that produces one of these lives in [`crate::load`]. Every struct
//! uses `serde(default)` so a file only has to name the values it changes, and
//! `deny_unknown_fields` so a misspelt key is an error rather than a setting
//! that silently does nothing.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::error::{ConfigError, Result};

/// The configuration format version written into every generated file.
///
/// Version 2 follows the core policy bump: the media policy has separate audio
/// and video bitrate caps rather than one `max_bitrate_kbps`, `client` has a
/// `theme_file` path alongside the `theme` preset name, and the loader reads
/// system drop-ins from `config.d` before the user file. The `[media]` transport
/// and ICE section was added later in the same version: because it is additive,
/// an existing version 2 file without it loads with the defaults and is not
/// rewritten to a new version.
pub const CONFIG_VERSION: u16 = 2;

/// The built-in profile, which needs no file on disk.
pub const DEFAULT_PROFILE: &str = "default";

/// Audio engine profiles the daemon understands.
const AUDIO_PROFILES: [&str; 3] = ["voice-standard", "voice-low", "voice-minimal"];

/// Device backends the daemon understands.
const AUDIO_BACKENDS: [&str; 4] = ["auto", "pipewire", "alsa", "null"];

/// Sample rates the audio pipeline accepts, in hertz.
///
/// The engine only implements 48 kHz. Accepting 8, 16 or 24 kHz here would
/// pass configuration validation and then make every call fail to open its
/// engine, so unsupported rates are refused up front.
const SAMPLE_RATES: [u32; 1] = [48_000];

/// Audio engines the daemon can actually build.
const AUDIO_ENGINES: [&str; 1] = ["opus"];

/// Frame sizes the audio pipeline accepts, in milliseconds.
const FRAME_SIZES: [u16; 3] = [10, 20, 40];

/// Media transports the daemon can build.
const MEDIA_TRANSPORTS: [&str; 3] = ["webrtc", "libp2p", "udp"];

/// The most ICE servers a single call will be handed.
const MAX_ICE_SERVERS: usize = 8;

/// Longest ICE server URL, which accommodates a TURN URL with credentials.
const MAX_ICE_SERVER_BYTES: usize = 256;

/// Longest TURN username or credential accepted, in bytes.
const MAX_TURN_CREDENTIAL_BYTES: usize = 512;

/// Whether a string is usable as a profile name.
///
/// Profile names become file names under the profiles directory, so the rule
/// is deliberately narrow: no separators and no `..`, which keeps a name from
/// escaping the directory before any file is touched.
pub(crate) fn valid_profile_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// Whether a string is usable as a video codec name.
fn valid_codec_name(name: &str) -> bool {
    (1..=24).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}

/// The full configuration for the daemon, the clients and their defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub version: u16,
    pub profile: String,
    pub data_dir: Option<PathBuf>,
    pub socket: Option<PathBuf>,
    pub daemon: DaemonConfig,
    pub client: ClientConfig,
    pub audio: AudioConfig,
    pub video: VideoConfig,
    pub media: MediaConfig,
    pub plugins: PluginsConfig,
    pub policy: PolicyDefaults,
    /// The opt-in low-bandwidth profile. Off by default; when off every other
    /// section behaves exactly as before.
    pub low_bandwidth: LowBandwidthConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            profile: DEFAULT_PROFILE.to_string(),
            data_dir: None,
            socket: None,
            daemon: DaemonConfig::default(),
            client: ClientConfig::default(),
            audio: AudioConfig::default(),
            video: VideoConfig::default(),
            media: MediaConfig::default(),
            plugins: PluginsConfig::default(),
            policy: PolicyDefaults::default(),
            low_bandwidth: LowBandwidthConfig::default(),
        }
    }
}

impl Config {
    /// Check every bound the daemon and clients rely on.
    pub fn validate(&self) -> Result<()> {
        if self.version != CONFIG_VERSION {
            return Err(ConfigError::Invalid(format!(
                "version: expected {CONFIG_VERSION}, got {}",
                self.version
            )));
        }
        if !valid_profile_name(&self.profile) {
            return Err(ConfigError::Invalid(format!(
                "profile: {:?} is not a valid profile name",
                self.profile
            )));
        }
        validate_optional_nonempty("data_dir", &self.data_dir)?;
        validate_absolute("data_dir", &self.data_dir)?;
        validate_optional_nonempty("socket", &self.socket)?;
        validate_absolute("socket", &self.socket)?;
        self.daemon.validate()?;
        self.client.validate()?;
        self.audio.validate()?;
        self.video.validate()?;
        self.media.validate()?;
        self.plugins.validate()?;
        self.policy
            .media
            .validate()
            .map_err(|error| ConfigError::Invalid(format!("policy.media: {error}")))?;
        self.low_bandwidth.validate()?;
        Ok(())
    }

    /// The audio profile the daemon should actually run.
    ///
    /// A low-bandwidth profile caps the configured profile at `voice-low`
    /// rather than rejecting a higher one: the user asked for a link that
    /// cannot carry more, and the cap belongs to that profile.
    pub fn effective_audio_profile(&self) -> &str {
        if self.low_bandwidth.enabled {
            "voice-low"
        } else {
            &self.audio.profile
        }
    }

    /// The media policy a commune runs with.
    ///
    /// Low bandwidth replaces the configured media policy with the capped
    /// preset. It never relaxes a stricter one: this is the local profile's
    /// own decision, and the preset is the stricter media plane.
    pub fn effective_media_policy(&self) -> ovvc_core::MediaPolicy {
        if self.low_bandwidth.enabled {
            ovvc_core::MediaPolicy::low_bandwidth()
        } else {
            self.policy.media.clone()
        }
    }

    /// The transport settings a low-bandwidth node starts with.
    pub fn low_bandwidth_transport(&self) -> Option<ovvc_core::LowBandwidthTransport> {
        self.low_bandwidth
            .enabled
            .then_some(ovvc_core::LowBandwidthTransport {
                coalesce_ms: self.low_bandwidth.coalesce_ms,
                compress: self.low_bandwidth.compression,
            })
    }

    /// The `signatures: ...` line the capability report carries.
    pub fn signature_report(&self) -> String {
        format!(
            "signatures: {}",
            self.low_bandwidth.signatures.report_name()
        )
    }

    /// Human-readable warnings a low-bandwidth profile must print at start.
    ///
    /// Empty for the default configuration, so no existing run grows output.
    pub fn low_bandwidth_warnings(&self) -> Vec<String> {
        if !self.low_bandwidth.enabled {
            return Vec::new();
        }
        let mut warnings = vec![format!(
            "low-bandwidth profile on: voice capped at {}, video and screen sharing disabled",
            self.effective_audio_profile()
        )];
        if self.low_bandwidth.signatures == ovvc_core::EventSignaturePolicy::Ed25519 {
            warnings.push(
                "low-bandwidth signatures = \"ed25519\": new events use a 64-byte classical \
                 signature and have NO post-quantum authenticity claim. This is an explicit \
                 downgrade, not the default."
                    .to_string(),
            );
        }
        warnings
    }

    /// A commented, fully populated file that can be written by `ovvc config
    /// init`. It parses back to [`Config::default`].
    pub fn default_toml() -> String {
        let body = Self::default().to_toml().unwrap_or_default();
        format!(
            "# ovvc configuration (version {CONFIG_VERSION}).\n\
             # Layers, weakest first: built-in defaults < system file < system drop-ins (config.d/*.toml, name order) < user file < profile < environment < flags.\n\
             # Every value below is the built-in default.\n\
             # The daemon tray is on by default (set daemon.tray = false to opt out); GNOME needs a StatusNotifier/AppIndicator shell extension to show it.\n\n{body}"
        )
    }

    /// Serialise the configuration as a TOML document.
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|error| ConfigError::Serialize(error.to_string()))
    }
}

/// Daemon process and network defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    /// Desktop notifications for mentions and replies. Off by default: a
    /// daemon started from a terminal should not pop up on its own.
    pub notify: bool,
    /// Show the StatusNotifierItem tray icon. On by default so a daemon
    /// started directly, or spawned by the GUI or TUI, has a visible way to
    /// stop without a task manager. Set `tray = false` to opt out; a build
    /// without the `tray` feature logs that the tray is unavailable and keeps
    /// running. GNOME needs a StatusNotifier/AppIndicator shell extension to
    /// display SNI icons, and the daemon still works without one.
    pub tray: bool,
    /// Bring the peer network up on start. Off by default; a frontend that
    /// spawns the daemon passes `--online`.
    pub online: bool,
    pub network: NetworkDefaults,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            notify: false,
            tray: true,
            online: false,
            network: NetworkDefaults::default(),
        }
    }
}

impl DaemonConfig {
    fn validate(&self) -> Result<()> {
        self.network.validate()
    }
}

/// How the daemon starts its transport.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NetworkDefaults {
    pub listen: Vec<String>,
    pub relay: Option<String>,
    pub upnp: bool,
    pub natpmp: bool,
    /// STUN `host:port` endpoints used to classify this machine's NAT. Empty
    /// keeps the daemon from sending any classification traffic.
    pub stun_servers: Vec<String>,
}

impl NetworkDefaults {
    fn validate(&self) -> Result<()> {
        if self.listen.len() > 16 {
            return Err(ConfigError::Invalid(format!(
                "daemon.network.listen: at most 16 addresses, got {}",
                self.listen.len()
            )));
        }
        for address in &self.listen {
            if !(1..=256).contains(&address.len()) {
                return Err(ConfigError::Invalid(format!(
                    "daemon.network.listen: each address must be 1 to 256 bytes, got {}",
                    address.len()
                )));
            }
        }
        if let Some(relay) = &self.relay
            && relay.len() > 256
        {
            return Err(ConfigError::Invalid(format!(
                "daemon.network.relay: at most 256 bytes, got {}",
                relay.len()
            )));
        }
        if self.stun_servers.len() > 8 {
            return Err(ConfigError::Invalid(format!(
                "daemon.network.stun_servers: at most 8 entries, got {}",
                self.stun_servers.len()
            )));
        }
        for server in &self.stun_servers {
            if !(1..=256).contains(&server.len()) {
                return Err(ConfigError::Invalid(format!(
                    "daemon.network.stun_servers: each entry must be 1 to 256 bytes, got {}",
                    server.len()
                )));
            }
        }
        Ok(())
    }
}

/// Client presentation settings.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClientConfig {
    /// A named preset, such as `"phosphor"`. The preset is a starting point
    /// rather than a file path.
    pub theme: Option<String>,
    /// An absolute theme file to load on top of the preset.
    pub theme_file: Option<PathBuf>,
    pub keybindings: BTreeMap<String, String>,
}

impl ClientConfig {
    fn validate(&self) -> Result<()> {
        if let Some(theme) = &self.theme
            && theme.len() > 64
        {
            return Err(ConfigError::Invalid(format!(
                "client.theme: at most 64 bytes, got {}",
                theme.len()
            )));
        }
        validate_optional_nonempty("client.theme_file", &self.theme_file)?;
        // A relative theme file would resolve against each frontend process's
        // working directory, so the same config could pick a different theme
        // depending on where `ovvc-tui` or `ovvc-gui` was launched.
        validate_absolute("client.theme_file", &self.theme_file)?;
        if self.keybindings.len() > 128 {
            return Err(ConfigError::Invalid(format!(
                "client.keybindings: at most 128 entries, got {}",
                self.keybindings.len()
            )));
        }
        for action in self.keybindings.keys() {
            if !(1..=64).contains(&action.len()) {
                return Err(ConfigError::Invalid(format!(
                    "client.keybindings: each key must be 1 to 64 bytes, got {}",
                    action.len()
                )));
            }
        }
        Ok(())
    }
}

fn default_device() -> String {
    "default".to_string()
}

fn default_output_volume_percent() -> u16 {
    100
}

/// Audio engine selection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AudioConfig {
    pub engine: String,
    /// Device backend: `"auto"`, `"pipewire"`, `"alsa"` or `"null"`.
    pub backend: String,
    /// ALSA capture device. `"default"` follows the desktop server's default
    /// source, and an explicit name pins one device.
    #[serde(default = "default_device")]
    pub capture_device: String,
    /// ALSA playback device. `"default"` follows the desktop server's default
    /// sink, and an explicit name pins one device.
    #[serde(default = "default_device")]
    pub playback_device: String,
    pub pipeline: Option<PathBuf>,
    pub sample_rate: u32,
    pub frame_ms: u16,
    pub profile: String,
    /// Master output volume as a percentage of unity, `0..=200`.
    ///
    /// This is applied on top of the playback pipeline gain to every mixed
    /// frame in a call. `100` is unity, `0` is silent, and `200` is the
    /// loudest the mixer allows before clipping.
    #[serde(default = "default_output_volume_percent")]
    pub output_volume_percent: u16,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            engine: "opus".to_string(),
            backend: "auto".to_string(),
            capture_device: default_device(),
            playback_device: default_device(),
            pipeline: None,
            sample_rate: 48_000,
            frame_ms: 20,
            profile: "voice-standard".to_string(),
            output_volume_percent: default_output_volume_percent(),
        }
    }
}

impl AudioConfig {
    fn validate(&self) -> Result<()> {
        if !AUDIO_ENGINES.contains(&self.engine.as_str()) {
            return Err(ConfigError::Invalid(format!(
                "audio.engine: {:?} is not one of {AUDIO_ENGINES:?}",
                self.engine
            )));
        }
        if !AUDIO_BACKENDS.contains(&self.backend.as_str()) {
            return Err(ConfigError::Invalid(format!(
                "audio.backend: {:?} is not one of {AUDIO_BACKENDS:?}",
                self.backend
            )));
        }
        for (label, device) in [
            ("capture_device", &self.capture_device),
            ("playback_device", &self.playback_device),
        ] {
            if device.is_empty() || device.len() > 256 {
                return Err(ConfigError::Invalid(format!(
                    "audio.{label}: must be 1 to 256 bytes, got {}",
                    device.len()
                )));
            }
            if device.contains('\0') {
                return Err(ConfigError::Invalid(format!(
                    "audio.{label}: contains a NUL byte"
                )));
            }
        }
        if !AUDIO_PROFILES.contains(&self.profile.as_str()) {
            return Err(ConfigError::Invalid(format!(
                "audio.profile: {:?} is not one of {AUDIO_PROFILES:?}",
                self.profile
            )));
        }
        if self.profile == "voice-minimal" {
            return Err(ConfigError::Invalid(
                "audio.profile: voice-minimal needs the Codec 2 backend, which this build does not implement"
                    .to_string(),
            ));
        }
        if !SAMPLE_RATES.contains(&self.sample_rate) {
            return Err(ConfigError::Invalid(format!(
                "audio.sample_rate: {} is not one of {SAMPLE_RATES:?}",
                self.sample_rate
            )));
        }
        if !FRAME_SIZES.contains(&self.frame_ms) {
            return Err(ConfigError::Invalid(format!(
                "audio.frame_ms: {} is not one of {FRAME_SIZES:?}",
                self.frame_ms
            )));
        }
        validate_optional_nonempty("audio.pipeline", &self.pipeline)?;
        // The daemon loads a relative path against its own working
        // directory, which differs when a desktop launcher starts it. A
        // pipeline must be absolute so it means the same file everywhere.
        validate_absolute("audio.pipeline", &self.pipeline)?;
        if self.output_volume_percent > 200 {
            return Err(ConfigError::Invalid(format!(
                "audio.output_volume_percent: {} is above the 200% maximum",
                self.output_volume_percent
            )));
        }
        Ok(())
    }
}

/// Video engine selection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct VideoConfig {
    pub engine: String,
    pub codecs: Vec<String>,
    pub hardware_accel: bool,
    pub screen_share_codec: String,
    /// V4L2 or Media Foundation camera index used for camera capture.
    pub camera_index: u32,
    /// Requested camera width in pixels; even and non-zero.
    pub camera_width: u32,
    /// Requested camera height in pixels; even and non-zero.
    pub camera_height: u32,
    /// Requested camera frame rate; 1 to 120.
    pub camera_fps: u32,
    /// Optional video bitrate ceiling in kbps; `0` keeps constant quality.
    pub bitrate_kbps: u32,
    /// Screen capture output width in pixels; must be even and non-zero.
    pub screen_width: u32,
    /// Screen capture output height in pixels; must be even and non-zero.
    pub screen_height: u32,
    /// Screen capture frame rate; must be non-zero.
    pub screen_fps: u32,
    /// Draw the mouse pointer into the screen stream.
    pub screen_cursor: bool,
    /// Encoder constant quality (CRF), from 20 (best) to 45 (smallest).
    pub screen_quality: u8,
    /// Mix the desktop monitor into the outgoing audio while screen sharing.
    /// Only the Linux monitor path is implemented; the daemon advertises the
    /// `screen-audio` capability where it can honour this.
    pub screen_audio: bool,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            engine: "webrtc".to_string(),
            codecs: vec![
                "vp9".to_string(),
                "vp8".to_string(),
                "av1".to_string(),
                "h264".to_string(),
            ],
            hardware_accel: true,
            screen_share_codec: "h264".to_string(),
            camera_index: 0,
            camera_width: 640,
            camera_height: 480,
            camera_fps: 30,
            bitrate_kbps: 0,
            screen_width: 1920,
            screen_height: 1080,
            screen_fps: 15,
            screen_cursor: true,
            screen_quality: 35,
            screen_audio: false,
        }
    }
}

impl VideoConfig {
    fn validate(&self) -> Result<()> {
        if !(1..=32).contains(&self.engine.len()) {
            return Err(ConfigError::Invalid(format!(
                "video.engine: must be 1 to 32 bytes, got {}",
                self.engine.len()
            )));
        }
        if !(1..=16).contains(&self.codecs.len()) {
            return Err(ConfigError::Invalid(format!(
                "video.codecs: must have 1 to 16 entries, got {}",
                self.codecs.len()
            )));
        }
        let mut seen = BTreeSet::new();
        for codec in &self.codecs {
            if !valid_codec_name(codec) {
                return Err(ConfigError::Invalid(format!(
                    "video.codecs: {codec:?} must be 1 to 24 lowercase ascii, digit or '-' bytes"
                )));
            }
            if !seen.insert(codec.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "video.codecs: {codec:?} appears more than once"
                )));
            }
        }
        if !valid_codec_name(&self.screen_share_codec) {
            return Err(ConfigError::Invalid(format!(
                "video.screen_share_codec: {:?} must be 1 to 24 lowercase ascii, digit or '-' bytes",
                self.screen_share_codec
            )));
        }
        for (field, value) in [
            ("screen_width", self.screen_width),
            ("screen_height", self.screen_height),
            ("camera_width", self.camera_width),
            ("camera_height", self.camera_height),
        ] {
            if value == 0 {
                return Err(ConfigError::Invalid(format!(
                    "video.{field}: must be non-zero"
                )));
            }
            if !value.is_multiple_of(2) {
                return Err(ConfigError::Invalid(format!(
                    "video.{field}: must be even, got {value}"
                )));
            }
        }
        if self.camera_fps == 0 || self.camera_fps > 120 {
            return Err(ConfigError::Invalid(format!(
                "video.camera_fps: {} must be 1 to 120",
                self.camera_fps
            )));
        }
        if self.bitrate_kbps > 50_000 {
            return Err(ConfigError::Invalid(format!(
                "video.bitrate_kbps: {} must be at most 50000",
                self.bitrate_kbps
            )));
        }
        if self.screen_fps == 0 {
            return Err(ConfigError::Invalid(
                "video.screen_fps: must be non-zero".to_string(),
            ));
        }
        if !(20..=45).contains(&self.screen_quality) {
            return Err(ConfigError::Invalid(format!(
                "video.screen_quality: must be between 20 and 45, got {}",
                self.screen_quality
            )));
        }
        Ok(())
    }
}

/// Media transport and ICE configuration.
///
/// This section is additive in configuration version 2: a file written before
/// it existed simply gets the defaults, so no version bump is needed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MediaConfig {
    /// How media is carried: `"webrtc"`, `"udp"` or `"libp2p"`.
    pub transport: String,
    /// STUN/TURN URLs handed to the media engine. Empty means host candidates
    /// only.
    pub ice_servers: Vec<String>,
    /// Username for every `turn:`/`turns:` server. Both this and
    /// `turn_credential` are required when a TURN URL is configured, because
    /// the WebRTC stack refuses to build a peer without them.
    pub turn_username: Option<String>,
    /// Credential for every `turn:`/`turns:` server.
    pub turn_credential: Option<String>,
    /// Gather and accept loopback candidates. Off in production; a test or a
    /// same-machine pair sets it so two peers on one host can connect.
    pub allow_loopback_candidates: bool,
    /// Accept private LAN candidates. On by default because a LAN call is the
    /// supported direct path; a relay-only deployment turns it off.
    pub allow_lan_candidates: bool,
    /// Refuse to pair host or server-reflexive candidates and relay everything.
    pub force_relay: bool,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            transport: "webrtc".to_string(),
            ice_servers: Vec::new(),
            turn_username: None,
            turn_credential: None,
            allow_loopback_candidates: false,
            allow_lan_candidates: true,
            force_relay: false,
        }
    }
}

impl MediaConfig {
    fn validate(&self) -> Result<()> {
        if !MEDIA_TRANSPORTS.contains(&self.transport.as_str()) {
            return Err(ConfigError::Invalid(format!(
                "media.transport: {:?} is not one of {MEDIA_TRANSPORTS:?}",
                self.transport
            )));
        }
        if self.ice_servers.len() > MAX_ICE_SERVERS {
            return Err(ConfigError::Invalid(format!(
                "media.ice_servers: at most {MAX_ICE_SERVERS} servers, got {}",
                self.ice_servers.len()
            )));
        }
        for server in &self.ice_servers {
            if !(1..=MAX_ICE_SERVER_BYTES).contains(&server.len()) {
                return Err(ConfigError::Invalid(format!(
                    "media.ice_servers: each server must be 1 to {MAX_ICE_SERVER_BYTES} bytes, got {}",
                    server.len()
                )));
            }
            if !is_ice_server_url(server) {
                return Err(ConfigError::Invalid(format!(
                    "media.ice_servers: {server:?} must start with stun:, turn: or turns:"
                )));
            }
        }
        // `rtc` refuses a TURN URL without a username and credential while it
        // builds the peer connection, which would fail one second after the
        // call starts. Refuse the file up front instead.
        let has_turn = self.ice_servers.iter().any(|server| is_turn_url(server));
        if has_turn && !valid_turn_credential(&self.turn_username) {
            return Err(ConfigError::Invalid(
                "media.turn_username is required and must not be empty when a turn: or turns: server is configured"
                    .to_string(),
            ));
        }
        if has_turn && !valid_turn_credential(&self.turn_credential) {
            return Err(ConfigError::Invalid(
                "media.turn_credential is required and must not be empty when a turn: or turns: server is configured"
                    .to_string(),
            ));
        }
        for (field, value) in [
            ("media.turn_username", &self.turn_username),
            ("media.turn_credential", &self.turn_credential),
        ] {
            if let Some(value) = value
                && value.len() > MAX_TURN_CREDENTIAL_BYTES
            {
                return Err(ConfigError::Invalid(format!(
                    "{field}: at most {MAX_TURN_CREDENTIAL_BYTES} bytes, got {}",
                    value.len()
                )));
            }
        }
        // Forcing a relay without a relay server can only produce a call that
        // never connects, so refuse the combination up front.
        if self.force_relay && !self.ice_servers.iter().any(|server| is_turn_url(server)) {
            return Err(ConfigError::Invalid(
                "media.force_relay requires a turn: or turns: server".to_string(),
            ));
        }
        Ok(())
    }
}

/// Whether an optional TURN credential is present and non-empty.
fn valid_turn_credential(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|value| !value.is_empty())
}

/// Whether a string is a STUN or TURN URL the media engine will accept.
fn is_ice_server_url(server: &str) -> bool {
    server.starts_with("stun:") || server.starts_with("turn:") || server.starts_with("turns:")
}

/// Whether a string asks the media engine to relay through a TURN server.
fn is_turn_url(server: &str) -> bool {
    server.starts_with("turn:") || server.starts_with("turns:")
}

/// Capability names a manifest may declare.
///
/// This mirrors `ovvc_plugin::Capability::ALL` so configuration can reject a
/// misspelt capability instead of silently granting nothing. `ovvc-config`
/// deliberately does not depend on `ovvc-plugin`; the names are the stable
/// on-disk/wire contract, not an internal enum.
const PLUGIN_CAPABILITIES: [&str; 5] =
    ["read-messages", "read-members", "storage", "network", "ui"];

/// Plugin loading policy, search paths and the local policy floor.
///
/// A stock configuration is empty: no directory, no trusted author and no
/// capability, so the daemon loads nothing and behaves exactly as before. The
/// floor is local-only; there is no network install and no remote registry.
///
/// A plugin can never post a message. A command hook may ask the daemon to add
/// the invoking user's reaction, and a notification rule may only suppress or
/// allow a notification the daemon already decided on. There is no
/// `send-messages` capability and no command-to-`post_message` path.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PluginsConfig {
    /// Which third-party code this device accepts. `BuiltInOnly` (the shipped
    /// default) loads nothing regardless of `dirs`.
    pub policy: ovvc_core::PluginPolicy,
    /// Plugin directories. Each directory contains a `manifest.json` (a signed
    /// manifest) and the files it hashes. The daemon admits each directory
    /// through the floor before it starts it.
    pub dirs: Vec<PathBuf>,
    /// Retained for compatibility with the pre-wiring field. It is not a trust
    /// control: trust is `trusted_authors`, because a plugin name is spoofable.
    pub allowed: Vec<String>,
    /// Ed25519 public keys (64 lowercase hex characters) trusted to sign
    /// manifests. Empty trusts nobody, the safe default.
    pub trusted_authors: Vec<String>,
    /// Capability names any plugin may declare. Empty allows nothing, so a
    /// plugin that asks for any capability is refused at admission.
    pub allowed_capabilities: Vec<String>,
    /// Per-invocation wall-clock budget for one hook, in milliseconds.
    pub hook_timeout_ms: u64,
}

impl Default for PluginsConfig {
    fn default() -> Self {
        Self {
            policy: ovvc_core::PluginPolicy::default(),
            dirs: Vec::new(),
            allowed: Vec::new(),
            trusted_authors: Vec::new(),
            allowed_capabilities: Vec::new(),
            hook_timeout_ms: 2_000,
        }
    }
}

impl PluginsConfig {
    fn validate(&self) -> Result<()> {
        if self.dirs.len() > 32 {
            return Err(ConfigError::Invalid(format!(
                "plugins.dirs: at most 32 directories, got {}",
                self.dirs.len()
            )));
        }
        for dir in &self.dirs {
            if dir.as_os_str().is_empty() {
                return Err(ConfigError::Invalid(
                    "plugins.dirs: a directory path must not be empty".to_string(),
                ));
            }
        }
        if self.allowed.len() > 256 {
            return Err(ConfigError::Invalid(format!(
                "plugins.allowed: at most 256 entries, got {}",
                self.allowed.len()
            )));
        }
        for plugin in &self.allowed {
            if !(1..=128).contains(&plugin.len()) {
                return Err(ConfigError::Invalid(format!(
                    "plugins.allowed: each entry must be 1 to 128 bytes, got {}",
                    plugin.len()
                )));
            }
        }
        if self.trusted_authors.len() > 256 {
            return Err(ConfigError::Invalid(format!(
                "plugins.trusted_authors: at most 256 keys, got {}",
                self.trusted_authors.len()
            )));
        }
        for author in &self.trusted_authors {
            if !is_ed25519_hex(author) {
                return Err(ConfigError::Invalid(format!(
                    "plugins.trusted_authors: {author:?} is not a 64-character lowercase hex \
                     ed25519 public key"
                )));
            }
        }
        if self.allowed_capabilities.len() > PLUGIN_CAPABILITIES.len() {
            return Err(ConfigError::Invalid(format!(
                "plugins.allowed_capabilities: at most {} entries, got {}",
                PLUGIN_CAPABILITIES.len(),
                self.allowed_capabilities.len()
            )));
        }
        for capability in &self.allowed_capabilities {
            if !PLUGIN_CAPABILITIES.contains(&capability.as_str()) {
                return Err(ConfigError::Invalid(format!(
                    "plugins.allowed_capabilities: {capability:?} is not a known capability \
                     (one of {})",
                    PLUGIN_CAPABILITIES.join(", ")
                )));
            }
        }
        if !(1..=60_000).contains(&self.hook_timeout_ms) {
            return Err(ConfigError::Invalid(format!(
                "plugins.hook_timeout_ms: expected 1 to 60000, got {}",
                self.hook_timeout_ms
            )));
        }
        Ok(())
    }
}

/// Whether `value` is a canonical 64-character lowercase hex ed25519 key.
fn is_ed25519_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Policy floors a member applies on top of whatever a guild requires.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyDefaults {
    pub client_floor: ovvc_core::ClientPolicyFloor,
    pub media: ovvc_core::MediaPolicy,
}

/// The opt-in low-bandwidth profile.
///
/// Every field is inert until `enabled = true`. The default is off, and a
/// default configuration produces the same event signatures, media policy and
/// transport bytes as before this section existed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LowBandwidthConfig {
    /// Turn the profile on for this device.
    pub enabled: bool,
    /// How new events are signed. `hybrid` (the default) keeps Ed25519 +
    /// ML-DSA-65. `ed25519` is the 64-byte classical shape and is refused
    /// unless `enabled = true`, so it can never be selected silently.
    pub signatures: ovvc_core::EventSignaturePolicy,
    /// At most one typing/presence/read-marker send per this many
    /// milliseconds.
    pub coalesce_ms: u64,
    /// Compress `Sync` response payloads above the transport threshold.
    pub compression: bool,
}

impl Default for LowBandwidthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            signatures: ovvc_core::EventSignaturePolicy::Hybrid,
            coalesce_ms: ovvc_core::DEFAULT_COALESCE_MS,
            compression: true,
        }
    }
}

impl LowBandwidthConfig {
    fn validate(&self) -> Result<()> {
        if !(100..=60_000).contains(&self.coalesce_ms) {
            return Err(ConfigError::Invalid(format!(
                "low_bandwidth.coalesce_ms: expected 100 to 60000, got {}",
                self.coalesce_ms
            )));
        }
        if self.signatures == ovvc_core::EventSignaturePolicy::Ed25519 && !self.enabled {
            return Err(ConfigError::Invalid(
                "low_bandwidth.signatures = \"ed25519\" is an explicit downgrade: set \
                 low_bandwidth.enabled = true as well, or leave signatures = \"hybrid\""
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// Reject `Some(path)` when the path is the empty string.
fn validate_optional_nonempty(field: &str, path: &Option<PathBuf>) -> Result<()> {
    if let Some(path) = path
        && path.as_os_str().is_empty()
    {
        return Err(ConfigError::Invalid(format!(
            "{field}: a path must not be empty"
        )));
    }
    Ok(())
}

/// Reject a relative path, which would otherwise resolve against each
/// process's working directory and differ between the daemon and a client.
fn validate_absolute(field: &str, path: &Option<PathBuf>) -> Result<()> {
    if let Some(path) = path
        && !path.is_absolute()
    {
        return Err(ConfigError::Invalid(format!(
            "{field}: {} must be an absolute path",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn low_bandwidth_is_off_by_default_and_inert() {
        let config = Config::default();
        assert!(!config.low_bandwidth.enabled);
        assert_eq!(
            config.low_bandwidth.signatures,
            ovvc_core::EventSignaturePolicy::Hybrid
        );
        assert_eq!(config.effective_audio_profile(), "voice-standard");
        assert_eq!(config.effective_media_policy(), config.policy.media);
        assert!(config.low_bandwidth_transport().is_none());
        assert!(config.low_bandwidth_warnings().is_empty());
        assert_eq!(config.signature_report(), "signatures: hybrid-v1");
        config.validate().unwrap();
    }

    #[test]
    fn low_bandwidth_caps_media_and_reports_its_signature_policy() {
        let mut config = Config::default();
        config.low_bandwidth.enabled = true;
        config.low_bandwidth.signatures = ovvc_core::EventSignaturePolicy::Ed25519;
        config.validate().unwrap();

        assert_eq!(config.effective_audio_profile(), "voice-low");
        let media = config.effective_media_policy();
        assert_eq!(media.max_audio_bitrate_kbps, 32);
        assert_eq!(media.max_video_bitrate_kbps, 0);
        assert!(!media.video_enabled());
        assert_eq!(
            config.low_bandwidth_transport(),
            Some(ovvc_core::LowBandwidthTransport {
                coalesce_ms: 1_000,
                compress: true,
            })
        );
        assert_eq!(config.signature_report(), "signatures: ed25519");
        let warnings = config.low_bandwidth_warnings();
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("NO post-quantum")),
            "{warnings:?}"
        );

        let text = Config::default_toml();
        assert!(text.contains("[low_bandwidth]"), "{text}");
        assert!(text.contains("enabled = false"), "{text}");
    }

    #[test]
    fn ed25519_signatures_cannot_be_selected_without_enabling_the_profile() {
        let mut config = Config::default();
        config.low_bandwidth.signatures = ovvc_core::EventSignaturePolicy::Ed25519;
        let error = config
            .validate()
            .expect_err("a silent downgrade must be refused");
        assert!(error.to_string().contains("explicit downgrade"), "{error}");

        config.low_bandwidth.enabled = true;
        config.validate().unwrap();
    }

    #[test]
    fn low_bandwidth_coalescing_is_bounded() {
        let mut config = Config::default();
        config.low_bandwidth.enabled = true;
        config.low_bandwidth.coalesce_ms = 0;
        assert!(config.validate().is_err());
        config.low_bandwidth.coalesce_ms = 60_001;
        assert!(config.validate().is_err());
        config.low_bandwidth.coalesce_ms = 1_000;
        config.validate().unwrap();
    }

    #[test]
    fn defaults_validate_and_default_toml_round_trips() {
        let defaults = Config::default();
        defaults.validate().unwrap();

        let text = Config::default_toml();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed, defaults);
    }

    #[test]
    fn a_stock_plugin_section_loads_nothing() {
        let plugins = PluginsConfig::default();
        assert_eq!(plugins.policy, ovvc_core::PluginPolicy::BuiltInOnly);
        assert!(plugins.dirs.is_empty());
        assert!(plugins.trusted_authors.is_empty());
        assert!(plugins.allowed_capabilities.is_empty());
        assert_eq!(plugins.hook_timeout_ms, 2_000);
        Config::default()
            .validate()
            .expect("a stock config validates");
    }

    #[test]
    fn plugin_floor_values_are_validated() {
        let mut config = Config::default();
        config.plugins.trusted_authors = vec!["not-a-key".to_string()];
        assert!(
            config.validate().is_err(),
            "a trusted author must be a 64-character lowercase hex key"
        );

        config.plugins.trusted_authors = vec!["0".repeat(64)];
        config.plugins.allowed_capabilities = vec!["teleport".to_string()];
        assert!(
            config.validate().is_err(),
            "an unknown capability must be refused, not silently ignored"
        );

        config.plugins.allowed_capabilities = vec!["send-messages".to_string()];
        assert!(
            config.validate().is_err(),
            "the removed send-messages capability must be refused"
        );

        config.plugins.allowed_capabilities = vec!["read-messages".to_string()];
        config.plugins.hook_timeout_ms = 0;
        assert!(
            config.validate().is_err(),
            "a zero budget would fail every hook"
        );

        config.plugins.hook_timeout_ms = 2_000;
        config.validate().expect("a valid floor");
    }

    #[test]
    fn stun_servers_are_bounded() {
        let mut config = Config::default();
        config.daemon.network.stun_servers = vec!["192.0.2.1:3478".to_string(); 9];
        assert!(config.validate().is_err(), "more than eight observers");

        config.daemon.network.stun_servers = vec![String::new()];
        assert!(config.validate().is_err(), "an empty endpoint");

        config.daemon.network.stun_servers = vec!["stun.example.org:3478".to_string(); 2];
        config.validate().expect("two observers are fine");
    }

    #[test]
    fn the_tray_is_on_by_default_and_can_be_disabled() {
        let config = Config::default();
        assert!(
            config.daemon.tray,
            "a daemon with no explicit flag or config must start the tray"
        );

        // The generated file is the user path: it has to say `tray = true`
        // so a daemon started from it gets the same default.
        let text = Config::default_toml();
        assert!(text.contains("tray = true"), "{text}");
        let parsed: Config = toml::from_str(&text).unwrap();
        assert!(parsed.daemon.tray);
        parsed.validate().unwrap();

        // The explicit opt-out survives a partial file, which is the only
        // way a headless install turns the tray off.
        let disabled: Config = toml::from_str("[daemon]\ntray = false\n").unwrap();
        assert!(!disabled.daemon.tray);
        assert!(!disabled.daemon.notify, "the other defaults still apply");
        disabled.validate().unwrap();
    }

    #[test]
    fn client_theme_preset_and_theme_file_are_separate() {
        let mut config = Config::default();
        config.client.theme = Some("phosphor".to_string());
        config.client.theme_file = Some(PathBuf::from("/home/user/themes/custom.toml"));
        config.validate().unwrap();

        config.client.theme = Some("x".repeat(65));
        assert!(config.validate().is_err(), "theme is capped at 64 bytes");

        config.client.theme = Some("phosphor".to_string());
        config.client.theme_file = Some(PathBuf::new());
        assert!(config.validate().is_err(), "theme_file must not be empty");

        config.client.theme_file = Some(PathBuf::from("relative/theme.toml"));
        assert!(
            config.validate().is_err(),
            "a relative theme_file would resolve against each process's cwd"
        );

        config.client.theme_file = None;
        config.validate().unwrap();
    }

    #[test]
    fn an_unknown_key_is_refused_by_deserialisation() {
        let error = toml::from_str::<Config>("\n[audio]\nframe_size = 20\n").unwrap_err();
        assert!(error.to_string().contains("frame_size"), "{error}");
    }

    #[test]
    fn a_bad_frame_size_is_invalid_not_a_parse_error() {
        let mut config = Config::default();
        config.audio.frame_ms = 25;
        match config.validate() {
            Err(ConfigError::Invalid(message)) => assert!(message.contains("audio.frame_ms")),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn profile_names_cannot_escape_the_profiles_directory() {
        for name in ["", ".", "..", "../evil", "a/b", "a\\b", "with space"] {
            let config = Config {
                profile: name.to_string(),
                ..Config::default()
            };
            assert!(config.validate().is_err(), "{name:?} should be refused");
        }
        for name in ["default", "work", "home.lab", "voice_v2", "A-1"] {
            let config = Config {
                profile: name.to_string(),
                ..Config::default()
            };
            assert!(config.validate().is_ok(), "{name:?} should be accepted");
        }
    }

    #[test]
    fn video_codecs_must_be_unique_and_well_formed() {
        let mut config = Config::default();
        config.video.codecs = vec!["opus".to_string(), "opus".to_string()];
        assert!(config.validate().is_err());

        config.video.codecs = vec!["VP9".to_string()];
        assert!(config.validate().is_err());

        config.video.codecs = Vec::new();
        assert!(config.validate().is_err());

        config.video.codecs = vec!["vp9".to_string()];
        config.video.screen_share_codec = "h264".to_string();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn video_capture_defaults_match_the_shipped_behavior() {
        let video = VideoConfig::default();
        assert_eq!(video.camera_index, 0);
        assert_eq!(video.screen_width, 1920);
        assert_eq!(video.screen_height, 1080);
        assert_eq!(video.screen_fps, 15);
        assert!(video.screen_cursor);
        assert_eq!(video.screen_quality, 35);
    }

    #[test]
    fn an_older_video_section_gets_the_capture_defaults() {
        let video: VideoConfig = toml::from_str(
            r#"
            engine = "webrtc"
            codecs = ["vp9"]
            hardware_accel = true
            screen_share_codec = "h264"
            "#,
        )
        .expect("an older video section still parses");
        assert_eq!(video.camera_index, 0);
        assert_eq!(video.screen_width, 1920);
        assert_eq!(video.screen_height, 1080);
        assert_eq!(video.screen_fps, 15);
        assert!(video.screen_cursor);
        assert_eq!(video.screen_quality, 35);
    }

    #[test]
    fn video_capture_values_are_validated() {
        let mut config = Config::default();
        config.video.screen_width = 1281;
        assert!(config.validate().is_err(), "an odd width was accepted");
        config.video.screen_width = 1280;
        config.video.screen_height = 721;
        assert!(config.validate().is_err(), "an odd height was accepted");
        config.video.screen_height = 720;
        config.video.screen_width = 0;
        assert!(config.validate().is_err(), "a zero width was accepted");
        config.video.screen_width = 1280;
        config.video.screen_fps = 0;
        assert!(config.validate().is_err(), "a zero frame rate was accepted");
        config.video.screen_fps = 30;
        config.video.screen_quality = 19;
        assert!(config.validate().is_err(), "a low CRF was accepted");
        config.video.screen_quality = 46;
        assert!(config.validate().is_err(), "a high CRF was accepted");
        config.video.screen_quality = 45;
        assert!(config.validate().is_ok());
    }

    #[test]
    fn relative_data_dir_and_socket_are_rejected() {
        let config = Config {
            socket: Some(PathBuf::from("ovvc.sock")),
            ..Config::default()
        };
        assert!(config.validate().is_err());

        let config = Config {
            socket: Some(PathBuf::from("/run/ovvc/daemon.sock")),
            data_dir: Some(PathBuf::from("relative/data")),
            ..Config::default()
        };
        assert!(config.validate().is_err());

        let config = Config {
            socket: Some(PathBuf::from("/run/ovvc/daemon.sock")),
            data_dir: Some(PathBuf::from("/var/lib/ovvc")),
            ..Config::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn audio_bounds_are_checked() {
        let mut config = Config::default();
        config.audio.sample_rate = 44_100;
        assert!(config.validate().is_err());
        config.audio.sample_rate = 8_000;
        assert!(
            config.validate().is_err(),
            "8 kHz validates but the engine only runs at 48 kHz"
        );

        config.audio.sample_rate = 48_000;
        config.audio.profile = "voice-turbo".to_string();
        assert!(config.validate().is_err());

        config.audio.profile = "voice-low".to_string();
        config.audio.pipeline = Some(PathBuf::new());
        assert!(config.validate().is_err());

        config.audio.pipeline = Some(PathBuf::from("relative/pipelines.toml"));
        assert!(
            config.validate().is_err(),
            "a relative pipeline path depends on the daemon's cwd"
        );

        config.audio.pipeline = None;
        config.audio.backend = "jack".to_string();
        assert!(config.validate().is_err());
        for backend in ["auto", "pipewire", "alsa", "null"] {
            config.audio.backend = backend.to_string();
            assert!(config.validate().is_ok(), "{backend} should be accepted");
        }

        config.audio.engine = "codec2".to_string();
        assert!(
            config.validate().is_err(),
            "only the opus engine is implemented"
        );
        config.audio.engine = "opus".to_string();
    }

    #[test]
    fn output_volume_defaults_to_unity_and_caps_at_two_hundred() {
        let mut config = Config::default();
        assert_eq!(config.audio.output_volume_percent, 100);
        config.audio.output_volume_percent = 200;
        assert!(config.validate().is_ok());
        config.audio.output_volume_percent = 201;
        assert!(config.validate().is_err());

        // A config written before this field existed loads at unity.
        let parsed: Config = toml::from_str("[audio]\nprofile = \"voice-low\"\n").unwrap();
        assert_eq!(parsed.audio.output_volume_percent, 100);
    }

    #[test]
    fn media_defaults_are_webrtc_with_no_ice_servers() {
        let config = Config::default();
        assert_eq!(config.media.transport, "webrtc");
        assert!(config.media.ice_servers.is_empty());
        assert!(config.media.turn_username.is_none());
        assert!(config.media.turn_credential.is_none());
        assert!(!config.media.allow_loopback_candidates);
        assert!(config.media.allow_lan_candidates);
        assert!(!config.media.force_relay);
        config.validate().unwrap();

        let text = Config::default_toml();
        assert!(text.contains("[media]"), "{text}");
        assert!(text.contains("transport = \"webrtc\""), "{text}");
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(parsed.media, config.media);
    }

    #[test]
    fn a_custom_stun_server_validates() {
        let mut config = Config::default();
        config.media.ice_servers = vec!["stun:stun.example.org:3478".to_string()];
        config.validate().unwrap();

        for transport in ["webrtc", "libp2p"] {
            config.media.transport = transport.to_string();
            config.validate().unwrap();
        }
    }

    #[test]
    fn an_unknown_media_transport_fails() {
        let mut config = Config::default();
        config.media.transport = "carrier-pigeon".to_string();
        match config.validate() {
            Err(ConfigError::Invalid(message)) => assert!(message.contains("media.transport")),
            other => panic!("expected Invalid, got {other:?}"),
        }
    }

    #[test]
    fn force_relay_without_a_turn_server_fails() {
        let mut config = Config::default();
        config.media.force_relay = true;
        assert!(config.validate().is_err());

        // A STUN server cannot relay, so it does not satisfy force_relay.
        config.media.ice_servers = vec!["stun:stun.example.org:3478".to_string()];
        assert!(config.validate().is_err());

        config.media.ice_servers = vec!["turn:turn.example.org:3478".to_string()];
        // A TURN URL needs credentials before it can be valid.
        config.media.turn_username = Some("alice".to_string());
        config.media.turn_credential = Some("secret".to_string());
        config.validate().unwrap();

        config.media.ice_servers = vec!["turns:turn.example.org:5349".to_string()];
        config.validate().unwrap();
    }

    #[test]
    fn turn_servers_require_username_and_credential() {
        let mut config = Config::default();
        config.media.ice_servers = vec!["turn:turn.example.org:3478".to_string()];
        assert!(
            config.validate().is_err(),
            "a TURN URL without credentials must be refused at load"
        );

        config.media.turn_username = Some("alice".to_string());
        assert!(
            config.validate().is_err(),
            "the credential is still missing"
        );

        config.media.turn_credential = Some(String::new());
        assert!(
            config.validate().is_err(),
            "an empty credential is not usable"
        );

        config.media.turn_credential = Some("secret".to_string());
        config.validate().unwrap();

        // STUN alone does not need credentials even if empty values linger.
        config.media.ice_servers = vec!["stun:stun.example.org:3478".to_string()];
        config.media.turn_username = None;
        config.media.turn_credential = None;
        config.validate().unwrap();

        config.media.turn_credential = Some("x".repeat(MAX_TURN_CREDENTIAL_BYTES + 1));
        assert!(
            config.validate().is_err(),
            "oversized credentials are refused"
        );
    }

    #[test]
    fn loopback_candidates_are_refused_by_default() {
        let mut config = Config::default();
        assert!(!config.media.allow_loopback_candidates);
        assert!(config.media.allow_lan_candidates);
        config.media.allow_loopback_candidates = true;
        config.media.allow_lan_candidates = false;
        config.validate().unwrap();
    }

    #[test]
    fn ice_servers_are_bounded_and_must_be_stun_or_turn_urls() {
        let mut config = Config::default();
        config.media.ice_servers = vec!["http://example.org".to_string()];
        assert!(config.validate().is_err(), "only stun/turn urls are usable");

        config.media.ice_servers = vec!["".to_string()];
        assert!(config.validate().is_err(), "an empty url is not usable");

        config.media.ice_servers = vec!["stun:x".to_string(); MAX_ICE_SERVERS + 1];
        assert!(config.validate().is_err(), "at most eight servers");
    }

    #[test]
    fn voice_minimal_is_rejected_with_the_codec2_message() {
        let mut config = Config::default();
        config.audio.profile = "voice-minimal".to_string();
        let error = config.validate().expect_err("minimal has no backend");
        assert!(error.to_string().contains("Codec 2"), "{error}");
    }

    #[test]
    fn voice_low_is_accepted_as_a_ceiling() {
        let mut config = Config::default();
        config.audio.profile = "voice-low".to_string();
        assert!(config.validate().is_ok());
    }
}
