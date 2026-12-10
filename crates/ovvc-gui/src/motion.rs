//! Motion policy for the GUI.
//!
//! Motion explains a state change or it does not happen. Durations are short
//! enough that input never feels delayed. Dense list rows never fade on hover
//! except in the opt-in `Ridiculous` level. Reduced motion overrides the level.
//!
//! The level is stored on the egui context so custom-painted widgets can read
//! it without threading `AppState` through every helper.

use egui::{Color32, Context};
use ovvc_frontend::MotionLevel;

/// Hover, press and focus feedback at the default level.
pub const DEFAULT_STATE: f32 = 0.08;
/// A selection change at the default level.
pub const DEFAULT_SELECT: f32 = 0.12;
/// The exaggerated level's state feedback.
pub const RIDICULOUS_STATE: f32 = 0.16;
/// The exaggerated level's selection change.
pub const RIDICULOUS_SELECT: f32 = 0.24;

/// The functional typing/activity pulse at the default level.
pub const PULSE_HZ: f32 = 1.1;
/// The exaggerated pulse is faster and dips further.
pub const PULSE_HZ_RIDICULOUS: f32 = 1.7;
pub const PULSE_FLOOR: f32 = 0.62;
pub const PULSE_FLOOR_RIDICULOUS: f32 = 0.45;

fn level_id() -> egui::Id {
    egui::Id::unique("ovvc.motion.level")
}

/// Install the level and the runtime animation time.
///
/// Reduced motion and the `Minimal` level both set `Style::animation_time` to
/// zero, which disables egui's built-in widget animation and our transitions
/// in one place.
pub fn install(ctx: &Context, reduced: bool, level: MotionLevel) {
    ctx.data_mut(|data| data.insert_temp(level_id(), level));
    let time = if reduced || level == MotionLevel::Minimal {
        0.0
    } else {
        select_time_for(level)
    };
    if (ctx.global_style().animation_time - time).abs() > f32::EPSILON {
        ctx.style_mut_of(egui::Theme::Dark, |style| style.animation_time = time);
        ctx.style_mut_of(egui::Theme::Light, |style| style.animation_time = time);
    }
}

/// The level most recently installed on `ctx`.
pub fn level(ctx: &Context) -> MotionLevel {
    ctx.data(|data| data.get_temp::<MotionLevel>(level_id()))
        .unwrap_or_default()
}

/// Whether motion is currently allowed.
pub fn enabled(ctx: &Context) -> bool {
    ctx.global_style().animation_time > 0.0
}

fn state_time_for(level: MotionLevel) -> f32 {
    match level {
        MotionLevel::Minimal => 0.0,
        MotionLevel::Default => DEFAULT_STATE,
        MotionLevel::Ridiculous => RIDICULOUS_STATE,
    }
}

fn select_time_for(level: MotionLevel) -> f32 {
    match level {
        MotionLevel::Minimal => 0.0,
        MotionLevel::Default => DEFAULT_SELECT,
        MotionLevel::Ridiculous => RIDICULOUS_SELECT,
    }
}

/// Duration for hover, press and focus feedback.
pub fn state_time(ctx: &Context) -> f32 {
    if enabled(ctx) {
        state_time_for(level(ctx))
    } else {
        0.0
    }
}

/// Duration for a selection change.
pub fn select_time(ctx: &Context) -> f32 {
    if enabled(ctx) {
        select_time_for(level(ctx))
    } else {
        0.0
    }
}

/// Whether a dense list row may fade its hover fill. Only the opt-in
/// `Ridiculous` level does this; the terminal stays crisp at the other levels.
pub fn dense_hover(ctx: &Context) -> bool {
    enabled(ctx) && level(ctx) == MotionLevel::Ridiculous
}

/// Linear colour interpolation. `Color32` stores premultiplied channels, so
/// interpolate the stored values rather than premultiplying a second time.
pub fn blend(from: Color32, to: Color32, amount: f32) -> Color32 {
    let amount = amount.clamp(0.0, 1.0);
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

/// A 0..=1 activity pulse, or a flat 1.0 when motion is disabled.
pub fn pulse(ctx: &Context) -> f32 {
    if !enabled(ctx) {
        return 1.0;
    }
    let (hz, floor) = match level(ctx) {
        MotionLevel::Ridiculous => (PULSE_HZ_RIDICULOUS, PULSE_FLOOR_RIDICULOUS),
        _ => (PULSE_HZ, PULSE_FLOOR),
    };
    let time = ctx.input(|input| input.time) as f32;
    let wave = (time * std::f32::consts::TAU * hz).sin() * 0.5 + 0.5;
    floor + (1.0 - floor) * wave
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
    fn the_default_level_uses_the_short_durations() {
        let ctx = Context::default();
        install(&ctx, false, MotionLevel::Default);
        assert_eq!(level(&ctx), MotionLevel::Default);
        assert_eq!(state_time(&ctx), DEFAULT_STATE);
        assert_eq!(select_time(&ctx), DEFAULT_SELECT);
        assert!(!dense_hover(&ctx));
    }

    #[test]
    fn ridiculous_is_longer_and_allows_dense_hover() {
        let ctx = Context::default();
        install(&ctx, false, MotionLevel::Ridiculous);
        assert_eq!(state_time(&ctx), RIDICULOUS_STATE);
        assert_eq!(select_time(&ctx), RIDICULOUS_SELECT);
        assert!(dense_hover(&ctx));
    }

    #[test]
    fn minimal_stops_custom_motion() {
        let ctx = Context::default();
        install(&ctx, false, MotionLevel::Minimal);
        assert_eq!(ctx.global_style().animation_time, 0.0);
        assert!(!enabled(&ctx));
        assert_eq!(state_time(&ctx), 0.0);
        assert_eq!(select_time(&ctx), 0.0);
        assert_eq!(pulse(&ctx), 1.0);
    }

    #[test]
    fn reduced_motion_overrides_ridiculous() {
        let ctx = Context::default();
        install(&ctx, true, MotionLevel::Ridiculous);
        assert!(!enabled(&ctx));
        assert_eq!(select_time(&ctx), 0.0);
        assert!(!dense_hover(&ctx));
        assert_eq!(pulse(&ctx), 1.0);
    }
}
