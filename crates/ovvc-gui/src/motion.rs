//! Motion policy for the GUI.
//!
//! Motion explains a state change or it does not happen. Durations are short
//! enough that input never feels delayed. Dense list rows never fade on hover;
//! only selection, focus and the disclosure of a panel or dialog animate.
//! Reduced motion sets the global animation time to zero, which also makes
//! egui's built-in widget animation instant.

use egui::{Color32, Context};

/// Hover, press and focus feedback on a control.
pub const STATE: f32 = 0.08;
/// A selection change, such as a tab or a channel.
pub const SELECT: f32 = 0.12;
/// Disclosure of a panel, dialog or window.
pub const DISCLOSE: f32 = 0.16;
/// The functional typing/activity pulse.
pub const PULSE_HZ: f32 = 1.1;
/// How far the pulse dips below full brightness.
pub const PULSE_FLOOR: f32 = 0.62;

/// Install the runtime animation time from the reduced-motion preference.
///
/// Egui's built-in animation (buttons, windows) uses
/// `Style::animation_time`, so zero disables both the built-in and our own
/// transitions in one place.
pub fn install(ctx: &Context, reduced: bool) {
    let time = if reduced { 0.0 } else { SELECT };
    if (ctx.global_style().animation_time - time).abs() > f32::EPSILON {
        ctx.style_mut_of(egui::Theme::Dark, |style| style.animation_time = time);
        ctx.style_mut_of(egui::Theme::Light, |style| style.animation_time = time);
    }
}

/// Whether motion is currently allowed.
pub fn enabled(ctx: &Context) -> bool {
    ctx.global_style().animation_time > 0.0
}

/// Linear colour interpolation. Alpha is interpolated too, so a fade to
/// `Color32::TRANSPARENT` works as expected.
pub fn blend(from: Color32, to: Color32, amount: f32) -> Color32 {
    let amount = amount.clamp(0.0, 1.0);
    // `Color32` stores premultiplied channels, so interpolate the stored values
    // rather than premultiplying a second time.
    Color32::from_rgba_premultiplied(
        lerp(from.r(), to.r(), amount),
        lerp(from.g(), to.g(), amount),
        lerp(from.b(), to.b(), amount),
        lerp(from.a(), to.a(), amount),
    )
}

fn lerp(from: u8, to: u8, amount: f32) -> u8 {
    (from as f32 + (to as f32 - from as f32) * amount)
        .round()
        .clamp(0.0, 255.0) as u8
}

/// Scale a colour's alpha. Useful for a focus ring that fades in.
pub fn alpha(color: Color32, factor: f32) -> Color32 {
    let factor = factor.clamp(0.0, 1.0);
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (color.a() as f32 * factor).round() as u8,
    )
}

/// A 0..=1 activity pulse, or a flat 1.0 under reduced motion.
pub fn pulse(ctx: &Context) -> f32 {
    if !enabled(ctx) {
        return 1.0;
    }
    let time = ctx.input(|input| input.time) as f32;
    let wave = (time * std::f32::consts::TAU * PULSE_HZ).sin() * 0.5 + 0.5;
    PULSE_FLOOR + (1.0 - PULSE_FLOOR) * wave
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blend_reaches_both_endpoints() {
        let a = Color32::from_rgba_unmultiplied(0, 0, 0, 0);
        let b = Color32::from_rgba_unmultiplied(10, 20, 30, 40);
        assert_eq!(blend(a, b, 0.0), a);
        assert_eq!(blend(a, b, 1.0), b);
        assert_eq!(blend(a, b, 0.5).a(), 20);
    }

    #[test]
    fn alpha_scales_the_channel() {
        let color = Color32::from_rgba_unmultiplied(1, 2, 3, 200);
        assert_eq!(alpha(color, 0.5).a(), 100);
    }

    #[test]
    fn reduced_motion_disables_the_animation_time() {
        let ctx = Context::default();
        install(&ctx, true);
        assert_eq!(ctx.global_style().animation_time, 0.0);
        assert!(!enabled(&ctx));
        assert_eq!(pulse(&ctx), 1.0);
    }

    #[test]
    fn motion_on_sets_a_short_animation_time() {
        let ctx = Context::default();
        install(&ctx, false);
        assert_eq!(ctx.global_style().animation_time, SELECT);
        assert!(enabled(&ctx));
    }
}
