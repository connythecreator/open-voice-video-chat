//! GUI-side theme handling on top of the shared egui palette.
//!
//! The runtime [`Palette`] and the egui style built from it live in
//! `ovvc-egui-widgets` so every egui frontend can share them. This module
//! keeps the parts that need the GUI's config directory and preset picker:
//! hot-swapping a preset, remembering which one is active, and loading
//! `theme.toml` through `ovvc-config`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use ovvc_theme::Theme;

pub use ovvc_egui_widgets::theme::{Palette, install, install_with, palette};
pub use ovvc_theme::{Preset, THEME_ENV, THEME_FILE};

fn preset_id() -> egui::Id {
    egui::Id::unique("ovvc.preset")
}

/// Hot-swap the running window to `preset`: build its palette, install it and
/// ask for a repaint so the change shows without a restart.
pub fn apply(ctx: &egui::Context, preset: Preset) {
    install_with(ctx, Palette::from(&Theme::preset(preset)));
    ctx.data_mut(|data| data.insert_temp(preset_id(), preset));
    ctx.request_repaint();
}

/// The preset currently installed on `ctx`.
///
/// [`apply`] records the preset directly. For a palette installed through
/// [`install_with`] instead (the startup path reads the file into a palette),
/// the colours are compared against each preset, so `preset = "amber"` in
/// `theme.toml` still shows Amber as selected. A fully custom palette that
/// matches no preset reports `Phosphor`, the built-in default.
pub fn active(ctx: &egui::Context) -> Preset {
    if let Some(preset) = ctx.data(|data| data.get_temp::<Preset>(preset_id())) {
        return preset;
    }
    let palette = palette(ctx);
    Preset::all()
        .iter()
        .copied()
        .find(|preset| matches_preset(&palette, *preset))
        .unwrap_or_default()
}

fn matches_preset(palette: &Palette, preset: Preset) -> bool {
    let expected = Palette::from(&Theme::preset(preset));
    // A theme file may override the type scale on top of a preset; the picker
    // still wants to show that preset as selected, so compare colours only.
    let mut actual = palette.clone();
    actual.heading = expected.heading;
    actual.body = expected.body;
    actual.monospace = expected.monospace;
    actual.button = expected.button;
    actual.small = expected.small;
    actual.avatar = expected.avatar;
    actual == expected
}

/// Persist the chosen preset to the configured `theme.toml`, creating the
/// config directory if needed. The error is handed back for the caller to
/// render as a notice.
pub fn save_preset(preset: Preset) -> Result<()> {
    ovvc_theme::save_preset(preset)
        .with_context(|| format!("saving the {} theme preset", preset.name()))
        .map(|_path| ())
}

pub fn theme_path() -> Option<PathBuf> {
    ovvc_theme::theme_path()
}

/// Load the configured theme, falling back to the built-in palette on any
/// problem. The GUI must still start when the file is missing or malformed.
pub fn load_configured(client: Option<&ovvc_config::ClientConfig>) -> Palette {
    let theme = ovvc_theme::load_configured(
        ovvc_theme::ThemeConfig {
            preset_name: client.and_then(|client| client.theme.as_deref()),
            theme_file: client.and_then(|client| client.theme_file.as_deref()),
        },
        |message| eprintln!("ovvc-gui: {message}"),
    );
    Palette::from(&theme)
}

/// A missing file returns `Ok(None)`; anything else that goes wrong is an
/// error the caller can report.
pub fn load_from(path: &Path) -> Result<Option<Palette>> {
    ovvc_theme::load_from(path)
        .with_context(|| format!("loading {}", path.display()))
        .map(|theme| theme.map(|theme| Palette::from(&theme)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::Color32;

    #[test]
    fn a_missing_file_is_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_from(&dir.path().join(THEME_FILE)).unwrap(), None);
    }

    #[test]
    fn load_from_reads_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(THEME_FILE);
        std::fs::write(&path, "[colors]\naccent = \"#ff0000\"\n").unwrap();
        let palette = load_from(&path).unwrap().unwrap();
        assert_eq!(palette.accent, Color32::RED);
    }
}
