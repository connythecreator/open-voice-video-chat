//! The component boundary is a build gate, not a review note.
//!
//! Every `.rs` under `src/` is scanned for a raw `egui` widget or layout call.
//! `components/` is the one layer allowed to make those calls, and `widgets.rs`
//! holds the paint primitives that a self-painted control is built from. Any
//! other file must go through `components::`, so a screen cannot grow a new
//! bypass without this test failing.
//!
//! The scanner strips comments and string literals first, so UI copy and a
//! doc comment naming a removed call do not trip the guard. A method call is
//! only treated as a widget call when its receiver is a `Ui` (`ui`, `root` or
//! a `*_ui` child), which keeps `some_enum.label()` out of the report.
//!
//! Run with:
//!
//! ```text
//! cargo test -p ovvc-gui --test widget_guard
//! ```

#![cfg(feature = "ui")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// `egui` widget and container constructors a screen may not name.
const RAW_TYPES: [&str; 18] = [
    "Button",
    "TextEdit",
    "ComboBox",
    "ScrollArea",
    "Label",
    "Panel",
    "CentralPanel",
    "Window",
    "Area",
    "Image",
    "Checkbox",
    "Slider",
    "Spinner",
    "ProgressBar",
    "SelectableLabel",
    "DragValue",
    "Grid",
    "Popup",
];

/// `Ui` methods a screen may not call. The receiver check keeps struct
/// methods with the same name (`tab.label()`) out of the report.
const RAW_METHODS: [&str; 40] = [
    "label",
    "button",
    "checkbox",
    "selectable_label",
    "menu_button",
    "add",
    "add_sized",
    "add_enabled",
    "add_space",
    "text_edit_singleline",
    "text_edit_multiline",
    "horizontal",
    "horizontal_top",
    "horizontal_centered",
    "horizontal_wrapped",
    "vertical",
    "vertical_centered",
    "separator",
    "with_layout",
    "spacing_mut",
    "allocate_exact_size",
    "allocate_ui_with_layout",
    "scope_builder",
    "new_child",
    "set_width",
    "set_min_size",
    "columns",
    "scope",
    "painter",
    "allocate_ui",
    "centered_and_justified",
    "set_min_height",
    "set_min_width",
    "set_max_width",
    "visuals_mut",
    "scroll_to_rect",
    "advance_cursor_after_rect",
    "interact",
    "scope_id",
    "close",
];

fn is_ui_receiver(receiver: &str) -> bool {
    receiver == "ui" || receiver == "root" || receiver.ends_with("_ui")
}

/// Replace comments and literals with spaces, preserving byte offsets so the
/// line number in a report still points at the source.
fn strip_noise(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut out = bytes.to_vec();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'/' if index + 1 < bytes.len() && bytes[index + 1] == b'/' => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    out[index] = b' ';
                    index += 1;
                }
            }
            b'/' if index + 1 < bytes.len() && bytes[index + 1] == b'*' => {
                out[index] = b' ';
                out[index + 1] = b' ';
                index += 2;
                while index < bytes.len() {
                    if bytes[index] == b'*' && index + 1 < bytes.len() && bytes[index + 1] == b'/' {
                        out[index] = b' ';
                        out[index + 1] = b' ';
                        index += 2;
                        break;
                    }
                    if bytes[index] != b'\n' {
                        out[index] = b' ';
                    }
                    index += 1;
                }
            }
            b'"' => {
                out[index] = b' ';
                index += 1;
                while index < bytes.len() {
                    let byte = bytes[index];
                    if byte == b'\\' && index + 1 < bytes.len() {
                        out[index] = b' ';
                        out[index + 1] = b' ';
                        index += 2;
                        continue;
                    }
                    if byte == b'\n' {
                        // An unterminated literal: let the compiler report it.
                        break;
                    }
                    out[index] = b' ';
                    index += 1;
                    if byte == b'"' {
                        break;
                    }
                }
            }
            _ => index += 1,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every raw call in one source string, as `line: snippet`.
fn scan_source(source: &str) -> Vec<(usize, String)> {
    let stripped = strip_noise(source);
    let bytes = stripped.as_bytes();
    let mut found = Vec::new();

    for (index, line) in stripped.lines().enumerate() {
        for raw_type in RAW_TYPES {
            if line.contains(&format!("egui::{raw_type}")) {
                found.push((index + 1, line.trim().to_string()));
                break;
            }
        }
    }

    // Scan the whole text rather than one line at a time: a receiver and its
    // method may be split by a newline, which is exactly the shape a formatted
    // builder chain takes.
    for method in RAW_METHODS {
        let needle = format!(".{method}(");
        let mut start = 0;
        while let Some(offset) = stripped[start..].find(&needle) {
            let dot = start + offset;
            // A formatted chain may put the method on the next line, so the
            // receiver ends at the last non-whitespace byte before the dot.
            let mut end = dot;
            while end > 0 && bytes[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            let mut begin = end;
            while begin > 0 {
                let previous = bytes[begin - 1];
                if previous.is_ascii_alphanumeric() || previous == b'_' {
                    begin -= 1;
                } else {
                    break;
                }
            }
            let receiver = &stripped[begin..end];
            if is_ui_receiver(receiver) {
                let line = stripped[..dot]
                    .bytes()
                    .filter(|byte| *byte == b'\n')
                    .count()
                    + 1;
                let line_start = stripped[..dot].rfind('\n').map_or(0, |pos| pos + 1);
                let line_end = stripped[dot..]
                    .find('\n')
                    .map_or(stripped.len(), |pos| dot + pos);
                found.push((line, stripped[line_start..line_end].trim().to_string()));
            }
            start = dot + needle.len();
        }
    }
    found
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = fs::read_dir(dir).unwrap_or_else(|error| panic!("read {dir:?}: {error}"));
    for entry in entries {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

fn is_allowed(path: &Path, root: &Path) -> bool {
    let relative = path.strip_prefix(root).expect("source under src");
    relative.starts_with("components")
        || relative
            .file_name()
            .is_some_and(|name| name == "widgets.rs")
}

#[test]
fn no_screen_calls_a_raw_egui_widget_or_layout() {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let root = manifest.join("src");
    let mut sources = Vec::new();
    rust_sources(&root, &mut sources);
    sources.sort();

    let mut violations: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    for path in sources {
        if is_allowed(&path, &root) {
            continue;
        }
        let source =
            fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {path:?}: {error}"));
        let found = scan_source(&source);
        if !found.is_empty() {
            let relative = path
                .strip_prefix(&manifest)
                .unwrap_or(&path)
                .display()
                .to_string();
            violations.insert(relative, found);
        }
    }

    if !violations.is_empty() {
        let mut report = String::new();
        for (path, calls) in &violations {
            report.push_str(&format!("\n{path}: {} raw call(s)\n", calls.len()));
            for (line, snippet) in calls {
                report.push_str(&format!("  {line}: {snippet}\n"));
            }
        }
        panic!(
            "screens must go through components/ (or widgets.rs for a paint primitive).\n\
             Remaining violations:{report}"
        );
    }
}

#[test]
fn the_guard_catches_each_shape_it_claims_to() {
    let samples = [
        "fn f(ui: &mut egui::Ui) { ui.label(\"x\"); }",
        "fn f(ui: &mut egui::Ui) { ui\n    .horizontal(|ui| {}); }",
        "fn f(ui: &mut egui::Ui) { let _ = egui::Button::new(\"x\"); }",
        "fn f(root: &mut Ui) { root.add_space(4.0); }",
        "fn f(text_ui: &mut Ui) { text_ui.separator(); }",
        "fn f(ui: &mut Ui) { ui.spacing_mut().item_spacing.x = 2.0; }",
        "fn f(ui: &mut Ui) { ui.painter().hline(0.0..1.0, 0.5, Stroke::NONE); }",
    ];
    for sample in samples {
        assert!(
            !scan_source(sample).is_empty(),
            "the guard missed a raw call in {sample:?}"
        );
    }

    let allowed = [
        "fn f(ui: &mut Ui) { components::label(ui, \"x\"); }",
        "fn f(tab: &Tab) { tab.label(); }",
        "// ui.label(\"a comment is not a call\")",
        "fn f() { let copy = \"ui.label(\"; }",
        "fn f(ui: &mut Ui) { components::add(ui, components::Button::new(\"x\")); }",
    ];
    for sample in allowed {
        assert!(
            scan_source(sample).is_empty(),
            "the guard flagged an allowed line: {sample:?}"
        );
    }
}
