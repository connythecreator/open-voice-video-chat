//! The terminal half of the shared phosphor theme.
//!
//! Colours and the author list come from `ovvc-theme`, the same crate the GUI
//! reads, so `theme.toml` and `OVVC_THEME` restyle both frontends. A terminal
//! has one cell size, so the font scale is parsed but not used here.

use std::path::PathBuf;
use std::sync::OnceLock;

use ovvc_theme::{Rgb, Theme};
use ratatui::style::Color;

#[cfg(test)]
pub use ovvc_theme::THEME_FILE;

/// A palette already mapped to terminal colours.
#[derive(Clone, Debug, PartialEq)]
pub struct Palette {
    pub bg: Color,
    pub panel: Color,
    pub chat: Color,
    pub input: Color,
    pub hover: Color,
    pub border: Color,
    pub accent: Color,
    pub accent_dim: Color,
    pub text: Color,
    pub bright: Color,
    pub muted: Color,
    pub faint: Color,
    pub green: Color,
    pub yellow: Color,
    pub red: Color,
    pub cyan: Color,
    pub magenta: Color,
    pub blue: Color,
    pub code_bg: Color,
    pub select_bg: Color,
    pub select_fg: Color,
    pub authors: Vec<Color>,
}

impl From<&Theme> for Palette {
    fn from(theme: &Theme) -> Self {
        let c = &theme.colors;
        Self {
            bg: rgb(c.background),
            panel: rgb(c.panel),
            chat: rgb(c.chat),
            input: rgb(c.input),
            hover: rgb(c.hover),
            border: rgb(c.border),
            accent: rgb(c.accent),
            accent_dim: rgb(c.accent_dim),
            text: rgb(c.text),
            bright: rgb(c.bright),
            muted: rgb(c.muted),
            faint: rgb(c.faint),
            green: rgb(c.green),
            yellow: rgb(c.yellow),
            red: rgb(c.red),
            cyan: rgb(c.cyan),
            magenta: rgb(c.magenta),
            blue: rgb(c.blue),
            code_bg: rgb(c.code),
            select_bg: rgb(c.selection_background),
            select_fg: rgb(c.selection_foreground),
            authors: theme.authors.iter().copied().map(rgb).collect(),
        }
    }
}

fn rgb(color: Rgb) -> Color {
    Color::Rgb(color.r, color.g, color.b)
}

impl Default for Palette {
    fn default() -> Self {
        Self::from(&Theme::default())
    }
}

impl Palette {
    /// The same stable author colour the GUI paints for this identity.
    pub fn author_color(&self, seed: &[u8]) -> Color {
        if self.authors.is_empty() {
            return self.text;
        }
        self.authors[(ovvc_theme::author_hash(seed) as usize) % self.authors.len()]
    }

    pub fn presence_color(&self, status: ovvc_control::PresenceStatus) -> Color {
        match status {
            ovvc_control::PresenceStatus::Online => self.green,
            ovvc_control::PresenceStatus::Away => self.yellow,
            ovvc_control::PresenceStatus::DoNotDisturb => self.red,
            ovvc_control::PresenceStatus::Offline => self.faint,
        }
    }
}

static ACTIVE: OnceLock<Palette> = OnceLock::new();

/// Install the palette loaded at startup. Later calls are ignored, so a test
/// that draws before `main` cannot fight the running terminal.
pub fn install(palette: Palette) {
    let _ = ACTIVE.set(palette);
}

/// The palette the drawing code uses. Before [`install`] this is the built-in
/// theme, which keeps the widget tests independent of the user's config.
pub fn palette() -> &'static Palette {
    ACTIVE.get_or_init(Palette::default)
}

/// Where the theme file lives unless `OVVC_THEME` overrides it.
pub fn theme_path() -> Option<PathBuf> {
    ovvc_theme::theme_path()
}

/// Load the configured theme, falling back to the built-in palette on any
/// problem. The terminal must still start when the file is missing or broken.
pub fn load_configured(client: Option<&ovvc_config::ClientConfig>) -> Palette {
    let theme = ovvc_theme::load_configured(
        ovvc_theme::ThemeConfig {
            preset_name: client.and_then(|client| client.theme.as_deref()),
            theme_file: client.and_then(|client| client.theme_file.as_deref()),
        },
        |message| eprintln!("ovvc-tui: {message}"),
    );
    Palette::from(&theme)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_palette_is_the_shared_phosphor_theme() {
        let palette = Palette::default();
        let theme = Theme::default();
        assert_eq!(palette.bg, rgb(theme.colors.background));
        assert_eq!(palette.accent, rgb(theme.colors.accent));
        assert_eq!(palette.select_fg, rgb(theme.colors.selection_foreground));
        assert_eq!(palette.authors.len(), theme.authors.len());
    }

    #[test]
    fn a_theme_file_restyles_the_terminal_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(THEME_FILE);
        std::fs::write(&path, "[colors]\naccent = \"#ffb000\"\n").unwrap();
        let theme = ovvc_theme::load_from(&path).unwrap().unwrap();
        let palette = Palette::from(&theme);
        assert_eq!(palette.accent, Color::Rgb(0xff, 0xb0, 0x00));
        assert_eq!(palette.text, Palette::default().text);
    }
}
