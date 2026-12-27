//! Headless render tests for the borderless startup load surface.
//!
//! These drive the real `startup_ui::draw` against the real widget crate in a
//! `Context::run_ui`, so a layout change that panics or clips the footer is
//! caught without a compositor.

#![cfg(feature = "ui")]

use std::time::{Duration, Instant};

use egui::{Context, RawInput, Rect, pos2, vec2};
use ovvc_gui::startup::{Plugins, Progress, Startup, TIMEOUT};
use ovvc_gui::startup_ui;
use ovvc_gui::state::AppState;

fn render(startup: &mut Startup, state: &AppState, size: [f32; 2], now: Instant) {
    let context = Context::default();
    let input = RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(size[0], size[1]))),
        ..Default::default()
    };
    let mut actions = Vec::new();
    let mut output = context.run_ui(input, |ui| {
        ui.set_min_size(vec2(size[0], size[1]));
        startup_ui::draw(ui, startup, state, &mut actions, now);
    });
    output.textures_delta.clear();
}

#[test]
fn the_compact_loader_renders_at_its_designed_size() {
    let now = Instant::now();
    let mut startup = Startup::new(Plugins { allowed: 0 }, now);
    let state = AppState::new();
    render(&mut startup, &state, [380.0, 244.0], now);
    assert_eq!(startup.desired_size(now), [380.0, 244.0]);
}

#[test]
fn the_expanded_log_renders_at_its_designed_size() {
    let now = Instant::now();
    let mut startup = Startup::new(Plugins { allowed: 0 }, now);
    startup.set_details(true);
    let state = AppState::new();
    render(&mut startup, &state, [560.0, 448.0], now);
    assert_eq!(startup.desired_size(now), [560.0, 448.0]);
}

#[test]
fn the_slow_variant_renders_with_cancel_and_open_offline() {
    let now = Instant::now();
    let mut startup = Startup::new(Plugins { allowed: 0 }, now);
    render(
        &mut startup,
        &AppState::new(),
        [380.0, 270.0],
        now + Duration::from_secs(7),
    );
}

#[test]
fn the_failure_variant_renders_with_its_actions() {
    let now = Instant::now();
    let mut startup = Startup::new(Plugins { allowed: 0 }, now);
    startup.tick(Progress::default(), now + TIMEOUT);
    render(
        &mut startup,
        &AppState::new(),
        [420.0, 310.0],
        now + TIMEOUT,
    );
    assert!(startup.failure().is_some());
}

#[test]
fn the_failure_variant_with_details_renders() {
    let now = Instant::now();
    let mut startup = Startup::new(Plugins { allowed: 0 }, now);
    startup.tick(Progress::default(), now + TIMEOUT);
    startup.set_details(true);
    render(
        &mut startup,
        &AppState::new(),
        [560.0, 500.0],
        now + TIMEOUT,
    );
}

#[test]
fn a_policy_failure_renders_before_any_commune_stage() {
    let now = Instant::now();
    let mut startup = Startup::new(Plugins { allowed: 2 }, now);
    render(&mut startup, &AppState::new(), [420.0, 310.0], now);
    // settings is the only finished row: the policy stops the plugin stage
    // before the commune can start, and there is no data row to count.
    assert_eq!(startup.done_count(), 1);
}

struct Loader {
    startup: Startup,
    state: AppState,
}

fn visible_texts(harness: &egui_kittest::Harness<'_, Loader>) -> Vec<String> {
    use egui_kittest::kittest::{NodeT, Queryable};

    let mut texts = Vec::new();
    for node in harness.query_all_by(|_node| true) {
        let access = node.accesskit_node();
        if let Some(label) = access.label()
            && !label.is_empty()
        {
            texts.push(label);
        }
        if let Some(value) = access.value()
            && !value.is_empty()
        {
            texts.push(value);
        }
    }
    texts
}

fn loader_harness(
    startup: Startup,
    now: Instant,
    size: [f32; 2],
) -> egui_kittest::Harness<'static, Loader> {
    egui_kittest::Harness::builder()
        .with_size(vec2(size[0], size[1]))
        .with_context_setup(ovvc_gui::theme::install)
        .with_max_steps(8)
        .with_accessibility_check(false)
        .build_ui_state(
            move |ui, loader| {
                let mut actions = Vec::new();
                startup_ui::draw(ui, &mut loader.startup, &loader.state, &mut actions, now);
            },
            Loader {
                startup,
                state: AppState::new(),
            },
        )
}

#[test]
fn the_startup_loader_matches_the_design() {
    let now = Instant::now();
    let mut harness = loader_harness(
        Startup::new(Plugins { allowed: 0 }, now),
        now,
        [380.0, 244.0],
    );
    harness.run();
    let texts = visible_texts(&harness);
    for expected in [
        "starting up",
        "settings",
        "plugins",
        "commune",
        "dms",
        "details",
        "quit",
    ] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the compact loader is missing {expected:?}: {texts:?}"
        );
    }

    let mut failed = Startup::new(Plugins { allowed: 0 }, now);
    failed.tick(Progress::default(), now + TIMEOUT);
    let mut harness = loader_harness(failed, now, [420.0, 310.0]);
    harness.run();
    let texts = visible_texts(&harness);
    for expected in ["retry", "open offline", "quit"] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the failure loader is missing {expected:?}: {texts:?}"
        );
    }

    let mut detailed = Startup::new(Plugins { allowed: 0 }, now);
    detailed.set_details(true);
    let mut harness = loader_harness(detailed, now, [560.0, 448.0]);
    harness.run();
    let texts = visible_texts(&harness);
    for expected in ["copy log", "hide details"] {
        assert!(
            texts.iter().any(|text| text.contains(expected)),
            "the detailed loader is missing {expected:?}: {texts:?}"
        );
    }
}
