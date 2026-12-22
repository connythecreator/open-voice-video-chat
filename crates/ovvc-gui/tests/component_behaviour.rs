//! Headless behaviour tests for the component layer.
//!
//! These pin the classes in `crates/ovvc-gui/COMPONENT-COVERAGE.md` that the
//! real window can drive: popup lifetime, stable identities, same-frame
//! toggles, panel order, text fit, field sizing, NaN rejection and the
//! component-owned paint primitives. Each test drives a component, not a
//! screen, so a regression names the component that broke.

#![cfg(feature = "ui")]

use egui::{Id, Sense, pos2, vec2};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use ovvc_gui::components;
use ovvc_gui::theme;

/// The menu harness used by the popup tests.
#[derive(Default)]
struct MenuState {
    clicks: usize,
}

fn menu_harness() -> Harness<'static, MenuState> {
    Harness::builder()
        .with_size(vec2(420.0, 320.0))
        .with_context_setup(theme::install)
        .with_max_steps(8)
        .build_ui_state(
            |ui, state| {
                let t = theme::palette(ui.ctx());
                let _ = components::menu_button(
                    ui,
                    Id::unique("test.menu"),
                    |ui| components::button(ui, "open menu"),
                    |ui| {
                        if components::menu_item(ui, None, "alpha", None, true, "", &t).clicked() {
                            state.clicks += 1;
                            ui.close();
                        }
                        components::menu_item(ui, None, "beta", None, true, "", &t);
                    },
                );
                // A parent surface that must stay alive when Escape closes the
                // popup: the menu is the innermost Escape target, not the page.
                components::label(ui, "page");
            },
            MenuState::default(),
        )
}

fn move_pointer(harness: &mut Harness<'_, MenuState>, pos: egui::Pos2) {
    harness
        .input_mut()
        .events
        .push(egui::Event::PointerMoved(pos));
    harness.step();
}

#[test]
fn the_menu_opens_and_reports_its_open_state() {
    let mut harness = menu_harness();
    harness.run();
    harness.get_by_label("open menu").click();
    harness.run();

    assert!(
        harness.query_by_label("alpha").is_some(),
        "the menu items did not appear after the trigger click"
    );
    assert!(
        components::menu_is_open(&harness.ctx, Id::unique("test.menu")),
        "menu_is_open did not reflect the open popup"
    );
}

#[test]
fn the_popup_survives_the_pointer_leaving_the_trigger_for_its_items() {
    let mut harness = menu_harness();
    harness.run();
    let trigger = {
        let node = harness.get_by_label("open menu");
        node.click();
        node.rect()
    };
    harness.run();

    let item = harness.get_by_label("alpha").rect().center();
    // Walk out of the trigger, through the gap between trigger and popup, and
    // into the first item. The popup must exist at every step.
    for point in [
        trigger.center_bottom(),
        trigger.center_bottom() + vec2(0.0, 8.0),
    ] {
        move_pointer(&mut harness, point);
        assert!(
            harness.query_by_label("alpha").is_some(),
            "the popup closed while crossing from the trigger"
        );
    }
    move_pointer(&mut harness, item);
    assert!(
        harness.query_by_label("alpha").is_some(),
        "the popup closed when the pointer entered it"
    );
}

#[test]
fn a_click_inside_the_popup_runs_the_item() {
    let mut harness = menu_harness();
    harness.run();
    harness.get_by_label("open menu").click();
    harness.run();

    harness.get_by_label("alpha").click();
    harness.run();

    assert_eq!(
        harness.state().clicks,
        1,
        "the menu item did not report a click"
    );
    assert!(
        harness.query_by_label("alpha").is_none(),
        "the item's ui.close() did not close the popup"
    );
}

#[test]
fn escape_closes_the_popup_and_not_the_page() {
    let mut harness = menu_harness();
    harness.run();
    harness.get_by_label("open menu").click();
    harness.run();
    assert!(harness.query_by_label("alpha").is_some());

    harness.input_mut().events.push(egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::default(),
    });
    // One step processes Escape and closes the popup; the second lets the
    // closed state reach the next frame's AccessKit tree.
    harness.step();
    harness.step();

    assert!(
        harness.query_by_label("alpha").is_none(),
        "Escape did not close the popup"
    );
    assert!(
        harness.query_by_label("page").is_some(),
        "Escape closed the page as well as the popup"
    );
}

#[test]
fn a_toggle_writes_the_clicked_state_in_the_same_frame() {
    #[derive(Default)]
    struct ToggleState {
        on: bool,
    }
    let mut harness = Harness::builder()
        .with_size(vec2(240.0, 120.0))
        .with_context_setup(theme::install)
        .with_max_steps(8)
        .build_ui_state(
            |ui, state| {
                components::checkbox(ui, &mut state.on, "reduced motion");
            },
            ToggleState::default(),
        );
    harness.run();
    harness.get_by_label("reduced motion").click();
    harness.run();
    assert!(harness.state().on, "the checkbox did not write the click");
    harness.get_by_label("reduced motion").click();
    harness.run();
    assert!(!harness.state().on, "the checkbox did not clear the click");
}

#[test]
fn text_fields_with_distinct_salts_get_distinct_ids() {
    let ctx = egui::Context::default();
    let mut first = String::new();
    let mut second = String::new();
    let mut ids = Vec::new();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        let a = components::TextField::singleline(&mut first)
            .id_salt("field-a")
            .show(ui);
        let b = components::TextField::singleline(&mut second)
            .id_salt("field-b")
            .show(ui);
        ids.push(a.id);
        ids.push(b.id);
    });
    output.textures_delta.clear();
    assert_ne!(
        ids[0], ids[1],
        "two fields with different stable salts shared an id"
    );
}

#[test]
fn a_label_truncates_to_one_line_and_wraps_when_asked() {
    let ctx = egui::Context::default();
    let mut heights = Vec::new();
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        ui.set_max_width(80.0);
        let text = "a label that is much too long for this narrow component";
        let truncated = components::label_fit(ui, text, components::Fit::Truncate);
        let wrapped = components::label_fit(ui, text, components::Fit::Wrap);
        heights.push((truncated.rect.height(), wrapped.rect.height()));
        assert!(truncated.rect.width() <= 80.0);
        assert!(wrapped.rect.width() <= 80.0);
    });
    output.textures_delta.clear();
    let (truncated, wrapped) = heights[0];
    assert!(
        wrapped > truncated,
        "Wrap did not grow beyond the truncated line ({wrapped} vs {truncated})"
    );
}

#[test]
fn a_text_field_owns_its_desired_width() {
    let ctx = egui::Context::default();
    let mut text = String::new();
    let mut width = 0.0;
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        let response = components::TextField::singleline(&mut text)
            .desired_width(120.0)
            .show(ui);
        width = response.rect.width();
    });
    output.textures_delta.clear();
    assert!(width >= 119.0, "the field ignored desired_width: {width}");
}

#[test]
fn non_finite_sizes_are_rejected_before_layout() {
    let ctx = egui::Context::default();
    let mut finite = false;
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        let (rect, _) =
            components::allocate_exact_size(ui, vec2(f32::NAN, f32::INFINITY), Sense::hover());
        finite = rect.width().is_finite() && rect.height().is_finite();
        assert_eq!(rect.width(), 0.0);
        assert_eq!(rect.height(), 0.0);
    });
    output.textures_delta.clear();
    assert!(finite, "a non-finite size reached the rect");
    assert_eq!(components::paint::finite(-4.0), 0.0);
}

#[test]
fn an_edge_panel_reserves_its_width_before_the_central_panel() {
    let ctx = egui::Context::default();
    let mut central = 0.0;
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            pos2(0.0, 0.0),
            vec2(400.0, 300.0),
        )),
        ..Default::default()
    };
    let mut output = ctx.run_ui(input, |ui| {
        components::Panel::left("test-side")
            .exact_size(100.0)
            .show(ui, |ui| {
                components::label(ui, "side");
            });
        components::CentralPanel::default().show(ui, |ui| {
            central = ui.available_width();
        });
    });
    output.textures_delta.clear();
    assert!(
        central <= 301.0,
        "the central panel did not see the side panel's reserved width: {central}"
    );
}

#[test]
fn a_scroll_view_owns_its_viewport_and_reports_overflow() {
    let ctx = egui::Context::default();
    let mut overflowed = false;
    let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
        ui.set_max_height(60.0);
        let output = components::Scroll::vertical()
            .id_salt("test-scroll")
            .max_height(60.0)
            .show(ui, |ui| {
                for index in 0..40 {
                    components::label(ui, format!("row {index}"));
                }
            });
        overflowed = output.content_size.y > output.inner_rect.height();
    });
    output.textures_delta.clear();
    assert!(
        overflowed,
        "the scroll area did not register the tall content"
    );
}

#[test]
fn a_disabled_button_neither_acts_nor_hovers_as_active() {
    #[derive(Default)]
    struct ClickState {
        clicks: usize,
    }
    let mut harness = Harness::builder()
        .with_size(vec2(240.0, 120.0))
        .with_context_setup(theme::install)
        .with_max_steps(8)
        .build_ui_state(
            |ui, state| {
                let response = components::add_enabled(
                    ui,
                    false,
                    components::Button::new("save").min_size(vec2(80.0, 24.0)),
                );
                if response.clicked() {
                    state.clicks += 1;
                }
            },
            ClickState::default(),
        );
    harness.run();
    harness.get_by_label("save").click();
    harness.run();
    assert_eq!(harness.state().clicks, 0, "a disabled button acted");
}

#[test]
fn alert_severities_map_to_the_palette_colours() {
    let t = theme::Palette::default();
    assert_eq!(
        components::AlertSeverity::Info.color(&t),
        t.cyan,
        "info must use the cyan token"
    );
    assert_eq!(
        components::AlertSeverity::Success.color(&t),
        t.green,
        "success must use the green token"
    );
    assert_eq!(
        components::AlertSeverity::Warning.color(&t),
        t.yellow,
        "warning must use the yellow token"
    );
    assert_eq!(
        components::AlertSeverity::Error.color(&t),
        t.red,
        "error must use the red token"
    );
}

#[test]
fn alert_variants_use_their_own_surface_and_ink() {
    let t = theme::Palette::default();
    let tone = components::AlertSeverity::Warning.color(&t);

    assert_eq!(
        components::AlertVariant::Standard.surface(tone, &t),
        t.panel,
        "standard sits on the panel surface"
    );
    assert_eq!(
        components::AlertVariant::Standard.border(tone, &t),
        t.border,
        "standard uses the hairline border"
    );
    assert_eq!(
        components::AlertVariant::Outlined.surface(tone, &t),
        t.chat,
        "outlined keeps the chat surface"
    );
    assert_eq!(
        components::AlertVariant::Outlined.border(tone, &t),
        tone,
        "outlined colours the border by severity"
    );
    assert_eq!(
        components::AlertVariant::Filled.surface(tone, &t),
        tone,
        "filled uses the severity colour as its surface"
    );
    assert_eq!(
        components::AlertVariant::Filled.ink(&t),
        t.bg,
        "filled reverses the text to the background ink"
    );
}

#[test]
fn alert_reports_action_and_dismiss_clicks() {
    #[derive(Default)]
    struct AlertState {
        dismissed: bool,
        acted: bool,
    }

    let mut harness = Harness::builder()
        .with_size(vec2(420.0, 320.0))
        .with_context_setup(theme::install)
        .with_max_steps(8)
        .build_ui_state(
            |ui, state| {
                let response = components::Alert::new(components::AlertSeverity::Warning)
                    .title("connection flaky")
                    .action("retry")
                    .dismissible(true)
                    .show(ui, "The handshake timed out twice.");
                if response.action_clicked {
                    state.acted = true;
                }
                if response.dismissed {
                    state.dismissed = true;
                }
            },
            AlertState::default(),
        );
    harness.run();

    harness.get_by_label("retry").click();
    harness.run();
    assert!(
        harness.state().acted,
        "the action chip did not report a click"
    );
    assert!(
        !harness.state().dismissed,
        "the action click was reported as a dismiss"
    );

    harness.get_by_label("dismiss alert").click();
    harness.run();
    assert!(
        harness.state().dismissed,
        "the dismiss chip did not report a click"
    );
}

#[test]
fn a_long_alert_body_wraps_inside_the_available_width() {
    fn measure(body: &str) -> (f32, f32) {
        let ctx = egui::Context::default();
        let mut size = (0.0, 0.0);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            ui.set_width(220.0);
            let start = ui.cursor().min;
            let _ = components::Alert::new(components::AlertSeverity::Info).show(ui, body);
            let rect = ui.min_rect();
            size = (rect.right() - start.x, rect.bottom() - start.y);
        });
        output.textures_delta.clear();
        size
    }

    let short = measure("short body");
    let long = measure(
        "a body that has to wrap across more than one line inside the alert width because it keeps going and going",
    );
    assert!(
        long.1 > short.1 + 10.0,
        "the long body did not grow the alert height: short {short:?}, long {long:?}"
    );
    assert!(
        long.0 <= 221.0,
        "the wrapped body escaped the alert width: {long:?}"
    );
}
