//! The runtime capture and playback device choice.
//!
//! This is a daemon-owned override of the `[audio]` device fields in the
//! configuration. Writing it here rather than back into `config.toml` keeps a
//! picker click out of the user's configuration file, and the atomic writer
//! means a crash part-way through leaves the previous choice readable.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const AUDIO_DEVICES_FILE: &str = "audio-devices.json";

pub fn devices_path(data_dir: &Path) -> PathBuf {
    data_dir.join(AUDIO_DEVICES_FILE)
}

fn default_device() -> String {
    "default".to_string()
}

/// The device names the daemon opens for a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDevices {
    /// ALSA capture PCM name.
    #[serde(default = "default_device")]
    pub capture: String,
    /// ALSA playback PCM name.
    #[serde(default = "default_device")]
    pub playback: String,
}

impl Default for AudioDevices {
    fn default() -> Self {
        Self {
            capture: default_device(),
            playback: default_device(),
        }
    }
}

/// Read the runtime choice, falling back to `default` when the file is
/// missing, unreadable or malformed. A corrupt picker file must not stop the
/// daemon from starting.
pub fn load(data_dir: &Path) -> AudioDevices {
    fs::read(devices_path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Write the runtime choice atomically.
pub fn save(data_dir: &Path, devices: &AudioDevices) -> std::io::Result<()> {
    let path = devices_path(data_dir);
    let bytes = serde_json::to_vec_pretty(devices).map_err(std::io::Error::other)?;
    crate::fsutil::write_atomic(&path, &bytes)
}

/// Check a capture and playback name before anything is written.
///
/// The backend opens both as NUL-terminated PCM names, so an empty string, a
/// name over 256 bytes, or an embedded NUL is refused here with the direction
/// named rather than failing later when a call starts.
pub fn validate(capture: &str, playback: &str) -> Result<(), String> {
    for (label, name) in [("capture", capture), ("playback", playback)] {
        if name.is_empty() || name.len() > 256 {
            return Err(format!(
                "the {label} device must be 1 to 256 bytes, got {}",
                name.len()
            ));
        }
        if name.contains('\0') {
            return Err(format!("the {label} device contains a NUL byte"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_is_the_system_device() {
        let devices = AudioDevices::default();
        assert_eq!(devices.capture, "default");
        assert_eq!(devices.playback, "default");
    }

    #[test]
    fn names_are_validated_before_they_are_stored() {
        assert!(validate("default", "plughw:0,0").is_ok());
        assert!(validate("", "default").is_err());
        assert!(validate("default", "").is_err());
        assert!(validate(&"a".repeat(257), "default").is_err());
        assert!(validate("default", "bad\0name").is_err());
    }

    #[test]
    fn the_choice_round_trips_through_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let devices = AudioDevices {
            capture: "plughw:1,0".to_string(),
            playback: "plughw:0,0".to_string(),
        };
        save(dir.path(), &devices).expect("save");
        assert_eq!(load(dir.path()), devices);
        assert!(devices_path(dir.path()).is_file());

        // A corrupt file falls back to the system device rather than failing.
        fs::write(devices_path(dir.path()), b"not json").expect("corrupt");
        assert_eq!(load(dir.path()), AudioDevices::default());
    }
}
