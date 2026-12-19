//! The runtime camera and screen capture options.
//!
//! These are seeded from `[video]` on first start and then written beside the
//! store when a settings pane changes them, matching `audio-devices.json`.
//! Keeping the picker out of `config.toml` means a click never rewrites the
//! user's layered configuration.

use std::fs;
use std::path::{Path, PathBuf};

use ovvc_ipc::VideoOptions;

pub const VIDEO_OPTIONS_FILE: &str = "video-options.json";

pub fn path(data_dir: &Path) -> PathBuf {
    data_dir.join(VIDEO_OPTIONS_FILE)
}

/// Read the saved options, `None` when the file is missing or malformed.
///
/// A malformed file falls back to the configuration seed rather than stopping
/// the daemon; the first accepted write repairs it.
pub fn load(data_dir: &Path) -> Option<VideoOptions> {
    fs::read(path(data_dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .filter(|options: &VideoOptions| options.validate().is_ok())
}

/// Write the options atomically after validating them.
pub fn save(data_dir: &Path, options: &VideoOptions) -> std::io::Result<()> {
    options
        .validate()
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    let bytes = serde_json::to_vec_pretty(options).map_err(std::io::Error::other)?;
    crate::fsutil::write_atomic(&path(data_dir), &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_or_broken_file_returns_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), None);
        fs::write(path(dir.path()), b"not json").unwrap();
        assert_eq!(load(dir.path()), None);
    }

    #[test]
    fn options_round_trip_through_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let options = VideoOptions {
            camera_width: 1280,
            camera_height: 720,
            camera_fps: 60,
            hardware_accel: false,
            screen_audio: true,
            ..VideoOptions::default()
        };
        save(dir.path(), &options).unwrap();
        assert_eq!(load(dir.path()), Some(options));
    }

    #[test]
    fn an_invalid_size_is_not_written() {
        let dir = tempfile::tempdir().unwrap();
        let options = VideoOptions {
            camera_width: 641,
            ..VideoOptions::default()
        };
        assert!(save(dir.path(), &options).is_err());
        assert!(!path(dir.path()).exists());
    }
}
