//! The runtime voice-input settings.
//!
//! The input mode, voice-activity sensitivity and the two capture-processing
//! toggles are local device state. They are stored beside the commune data so
//! a restart keeps them, and they are never published to the call roster.
//! Writing here rather than into `config.toml` keeps a settings click out of
//! the user's configuration file, matching `audio-devices.json`.

use std::fs;
use std::path::{Path, PathBuf};

use ovvc_ipc::VoiceInputSettings;

pub const VOICE_INPUT_FILE: &str = "voice-input.json";

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(VOICE_INPUT_FILE)
}

/// Read the saved settings, falling back to the defaults when the file is
/// missing, unreadable or malformed. A corrupt file must not stop the daemon
/// or a call from starting.
pub fn load(data_dir: &Path) -> VoiceInputSettings {
    fs::read(path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(|settings: &VoiceInputSettings| settings.validate().is_ok())
        .unwrap_or_default()
}

/// Write the settings atomically.
pub fn save(data_dir: &Path, settings: &VoiceInputSettings) -> std::io::Result<()> {
    settings
        .validate()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    let bytes = serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?;
    crate::fsutil::write_atomic(&path(data_dir), &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_ipc::VoiceInputMode;

    #[test]
    fn a_missing_file_keeps_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), VoiceInputSettings::default());
    }

    #[test]
    fn settings_round_trip_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings = VoiceInputSettings {
            mode: VoiceInputMode::VoiceActivity,
            sensitivity_percent: 70,
            noise_gate: true,
            agc: true,
            echo_cancellation: true,
            push_to_mute: true,
            priority_speaker: true,
        };
        save(dir.path(), &settings).unwrap();
        assert_eq!(load(dir.path()), settings);
        assert!(
            std::fs::read_to_string(path(dir.path()))
                .unwrap()
                .contains("voice-activity")
        );
    }

    #[test]
    fn a_malformed_or_invalid_file_falls_back_to_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(path(dir.path()), b"not json").unwrap();
        assert_eq!(load(dir.path()), VoiceInputSettings::default());

        std::fs::write(
            path(dir.path()),
            br#"{"mode":"voice-activity","sensitivity_percent":250,"noise_gate":true,"agc":true}"#,
        )
        .unwrap();
        assert_eq!(load(dir.path()), VoiceInputSettings::default());
    }

    #[test]
    fn saving_an_invalid_sensitivity_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let settings = VoiceInputSettings {
            sensitivity_percent: 101,
            ..VoiceInputSettings::default()
        };
        assert!(save(dir.path(), &settings).is_err());
        assert!(!path(dir.path()).exists());
    }
}
