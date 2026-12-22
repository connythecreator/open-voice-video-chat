//! Hot-swapping presets on a live egui context.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-gui --test theme
//! ```

#![cfg(feature = "ui")]

use egui::{Color32, Context};
use ovvc_gui::theme::{self, Palette};
use ovvc_theme::{Preset, Theme};

fn expected(preset: Preset) -> Palette {
    Palette::from(&Theme::preset(preset))
}

#[test]
fn a_fresh_context_is_phosphor() {
    let ctx = Context::default();
    assert_eq!(theme::active(&ctx), Preset::Phosphor);
    assert_eq!(theme::palette(&ctx), Palette::default());
}

#[test]
fn apply_hot_swaps_every_preset() {
    let ctx = Context::default();
    for preset in Preset::all() {
        theme::apply(&ctx, *preset);
        assert_eq!(theme::active(&ctx), *preset, "{}", preset.name());
        assert_eq!(theme::palette(&ctx), expected(*preset));
        assert_eq!(
            ctx.style_of(egui::Theme::Dark).visuals.panel_fill,
            expected(*preset).bg
        );
        assert_eq!(
            ctx.style_of(egui::Theme::Light).visuals.panel_fill,
            expected(*preset).bg
        );
        assert_eq!(
            ctx.style_of(egui::Theme::Dark).visuals.selection.bg_fill,
            expected(*preset).accent_dim
        );
    }
}

#[test]
fn apply_asks_for_a_repaint() {
    let ctx = Context::default();
    theme::apply(&ctx, Preset::Amber);
    assert!(ctx.has_requested_repaint());
}

#[test]
fn switching_back_and_forth_keeps_the_selected_preset() {
    let ctx = Context::default();
    theme::apply(&ctx, Preset::Amber);
    let amber = theme::palette(&ctx);
    theme::apply(&ctx, Preset::Paper);
    let paper = theme::palette(&ctx);
    assert_ne!(amber.bg, paper.bg);
    assert_eq!(theme::active(&ctx), Preset::Paper);
    theme::apply(&ctx, Preset::Amber);
    assert_eq!(theme::active(&ctx), Preset::Amber);
    assert_eq!(theme::palette(&ctx), amber);
}

#[test]
fn a_configured_theme_file_layers_over_its_preset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("custom.toml");
    std::fs::write(&path, "[colors]\naccent = \"#ffb000\"\n").unwrap();
    let client = ovvc_config::ClientConfig {
        theme: Some("ice".to_string()),
        theme_file: Some(path),
        keybindings: Default::default(),
    };

    let palette = theme::load_configured(Some(&client));
    let ice = Palette::from(&Theme::preset(Preset::Ice));
    assert_eq!(palette.accent, Color32::from_rgb(0xff, 0xb0, 0x00));
    assert_eq!(palette.bg, ice.bg, "unset colours stay from the preset");
    assert_eq!(palette.text, ice.text);
}

#[test]
fn a_missing_configured_theme_file_falls_back_to_the_preset() {
    let client = ovvc_config::ClientConfig {
        theme: Some("amber".to_string()),
        theme_file: Some(std::path::PathBuf::from("/definitely/missing/theme.toml")),
        keybindings: Default::default(),
    };

    assert_eq!(
        theme::load_configured(Some(&client)),
        expected(Preset::Amber)
    );
}

#[test]
fn a_palette_installed_from_the_file_maps_back_to_its_preset() {
    let ctx = Context::default();
    for preset in Preset::all() {
        let mut palette = expected(*preset);
        // A font-size override on top of `preset = "..."` must not hide the
        // preset from the picker.
        palette.body = 17.0;
        theme::install_with(&ctx, palette);
        assert_eq!(theme::active(&ctx), *preset, "{}", preset.name());
    }
}

/// Relative luminance from the WCAG 2.1 definition.
fn luminance(color: Color32) -> f32 {
    fn channel(value: u8) -> f32 {
        let value = f32::from(value) / 255.0;
        if value <= 0.039_28 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    0.2126 * channel(color.r()) + 0.7152 * channel(color.g()) + 0.0722 * channel(color.b())
}

fn contrast(a: Color32, b: Color32) -> f32 {
    let (a, b) = (luminance(a), luminance(b));
    let (lighter, darker) = if a > b { (a, b) } else { (b, a) };
    (lighter + 0.05) / (darker + 0.05)
}

#[test]
fn the_gui_tokens_match_the_2026_12_19_design_rules() {
    use ovvc_gui::metrics as m;

    // Body text never drops below 12px; a setting label is 14px.
    for size in [
        m::TYPE_MICRO,
        m::TYPE_SMALL,
        m::TYPE_LABEL,
        m::TYPE_READ,
        m::TYPE_BODY_READ,
        m::SETTINGS_DESC,
        m::SETTINGS_METADATA,
        m::SETTINGS_RAIL_LABEL,
        m::SETTINGS_KEYBOARD,
        m::SLIDER_LABEL,
    ] {
        assert!(size >= 12.0, "body text is {size}px, below the 12px floor");
    }
    assert_eq!(m::SETTINGS_NAME, 14.0);
    assert_eq!(m::TYPE_HEADING, 16.0);
    assert_eq!(m::TYPE_DISPLAY, 22.0);
    assert_eq!(m::SETTINGS_COLUMN_GAP, 24.0);
    assert_eq!(m::SETTINGS_ROW_GAP_HALF, 8.0);
    assert_eq!(m::SETTINGS_NAME_DESC_GAP, 8.0);

    // The phosphor palette is the documented token set.
    let p = Palette::default();
    assert_eq!(p.bg, Color32::from_rgb(0x08, 0x0c, 0x09));
    assert_eq!(p.panel, Color32::from_rgb(0x0c, 0x11, 0x0d));
    assert_eq!(p.accent, Color32::from_rgb(0x5c, 0xff, 0x8a));
    assert_eq!(p.bright, Color32::from_rgb(0xe0, 0xff, 0xe6));
    assert_eq!(p.text, Color32::from_rgb(0xb8, 0xd4, 0xbc));
    assert_eq!(p.muted, Color32::from_rgb(0x74, 0x8f, 0x7a));

    // Descriptions are muted and pass WCAG AA on both surfaces.
    assert!(
        contrast(p.muted, p.bg) >= 4.5,
        "muted on bg is {:.2}:1",
        contrast(p.muted, p.bg)
    );
    assert!(
        contrast(p.muted, p.panel) >= 4.5,
        "muted on panel is {:.2}:1",
        contrast(p.muted, p.panel)
    );
    assert!(
        contrast(p.bright, p.bg) >= 4.5,
        "bright on bg is {:.2}:1",
        contrast(p.bright, p.bg)
    );
}

#[test]
fn a_fully_custom_palette_reports_the_default() {
    let ctx = Context::default();
    theme::install_with(
        &ctx,
        Palette {
            accent: Color32::RED,
            ..Palette::default()
        },
    );
    assert_eq!(theme::active(&ctx), Preset::Phosphor);
}
