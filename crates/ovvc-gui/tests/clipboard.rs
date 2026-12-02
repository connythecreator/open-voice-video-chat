//! Clipboard wiring for the copy actions and the text fields.

#![cfg(feature = "ui")]

use egui::{Context, Event, Id, OutputCommand, RawInput, Rect, TextEdit, pos2, vec2};

fn screen() -> RawInput {
    RawInput {
        screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(320.0, 160.0))),
        ..Default::default()
    }
}

#[test]
fn copy_text_reaches_the_platform_command() {
    let context = Context::default();
    let mut output = context.run_ui(screen(), |ui| {
        ui.ctx().copy_text("ovvc1:example-invite".to_string());
    });
    output.textures_delta.clear();
    assert!(output.platform_output.commands.iter().any(|command| {
        matches!(
            command,
            OutputCommand::CopyText(text) if text == "ovvc1:example-invite"
        )
    }));
}

#[test]
fn a_paste_event_fills_a_text_field() {
    let context = Context::default();
    let id = Id::unique("clipboard-test-field");
    let mut text = String::new();

    let mut first = context.run_ui(screen(), |ui| {
        let response = ui.add(TextEdit::singleline(&mut text).id(id));
        response.request_focus();
    });
    first.textures_delta.clear();

    let mut input = screen();
    input
        .events
        .push(Event::Paste("pasted invite code".to_string()));
    let mut output = context.run_ui(input, |ui| {
        ui.add(TextEdit::singleline(&mut text).id(id));
    });
    output.textures_delta.clear();
    assert_eq!(text, "pasted invite code");
}
