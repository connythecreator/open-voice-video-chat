//! Render the load surface through the real wgpu test renderer and keep one
//! PNG per phase in `target/design-preview` for design review. This is the
//! visual companion to `startup_render.rs`, which only proves the layout runs.

#![cfg(all(feature = "ui", feature = "desktop"))]

#[path = "support/headless.rs"]
mod headless;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Ui, vec2};
use egui_kittest::Harness;
use ovvc_gui::startup::{Plugins, Progress, Startup, TIMEOUT};
use ovvc_gui::startup_ui;
use ovvc_gui::state::AppState;

struct Preview {
    startup: Startup,
    state: AppState,
    now: Instant,
}

fn frame(ui: &mut Ui, preview: &mut Preview) {
    ui.set_min_size(ui.available_size());
    let mut actions = Vec::new();
    startup_ui::draw(
        ui,
        &mut preview.startup,
        &preview.state,
        &mut actions,
        preview.now,
    );
}

static SNAPSHOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn snapshot(name: &str, preview: Preview, size: [f32; 2]) {
    // Serialise the preview writes so one test cannot overwrite a file while
    // another test is still cropping its frame.
    let _guard = SNAPSHOT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // The kittest UI-state harness wraps the content in a central panel with
    // an 8px outer margin. Render 16px larger and crop the margin so the
    // saved image is the real designed surface, not an inset one.
    let mut harness = Harness::builder()
        .with_size(vec2(size[0] + 16.0, size[1] + 16.0))
        .with_context_setup(ovvc_gui::theme::install)
        .with_max_steps(3)
        .renderer(headless::renderer())
        .build_ui_state(frame, preview);
    harness.run();
    let image = harness.render().expect("the load surface must render");
    let cropped =
        image::imageops::crop_imm(&image, 8, 8, size[0] as u32, size[1] as u32).to_image();
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/design-preview");
    std::fs::create_dir_all(&dir).expect("create the preview directory");
    let path = dir.join(name);
    cropped.save(&path).expect("write the preview PNG");
    eprintln!("startup preview: {}", path.display());
}

#[test]
fn compact_loading_surface_matches_the_design() {
    let now = Instant::now();
    let startup = Startup::new(Plugins { allowed: 0 }, now);
    snapshot(
        "startup-00-compact.png",
        Preview {
            startup,
            state: AppState::new(),
            now,
        },
        [380.0, 244.0],
    );
}

#[test]
fn expanded_log_surface_matches_the_design() {
    let now = Instant::now();
    let mut startup = Startup::new(Plugins { allowed: 0 }, now);
    startup.set_details(true);
    snapshot(
        "startup-01-log.png",
        Preview {
            startup,
            state: AppState::new(),
            now,
        },
        [560.0, 448.0],
    );
}

#[test]
fn failure_surface_matches_the_design() {
    let now = Instant::now();
    let mut startup = Startup::new(Plugins { allowed: 0 }, now);
    startup.tick(Progress::default(), now + TIMEOUT);
    snapshot(
        "startup-02-failure.png",
        Preview {
            startup,
            state: AppState::new(),
            now: now + TIMEOUT,
        },
        [420.0, 310.0],
    );
}

#[test]
fn slow_surface_matches_the_design() {
    let now = Instant::now();
    let startup = Startup::new(Plugins { allowed: 0 }, now);
    snapshot(
        "startup-03-slow.png",
        Preview {
            startup,
            state: AppState::new(),
            now: now + Duration::from_secs(7),
        },
        [380.0, 270.0],
    );
}
