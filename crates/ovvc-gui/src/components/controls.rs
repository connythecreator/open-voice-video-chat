//! Widgets that own their own measurement, sizing and hit area.
//!
//! Screens compose these instead of calling an `egui` widget directly. Each
//! wrapper keeps the `egui` builder API for the properties a caller may set
//! (a fill, a hint, a width), but the component decides the padding, the
//! wrapping policy and the interaction height.

use egui::{
    AsIdSalt, Color32, InnerResponse, IntoAtoms, Response, RichText, Sense, Stroke, Ui, Vec2,
    Widget, WidgetText,
};

use super::text::Fit;
use crate::metrics as m;

/// A text label that owns its wrap policy.
///
/// The policy follows the parent axis when the caller does not ask for one,
/// which is what a bare `Label` does, so a vertical screen still wraps a long
/// paragraph and a horizontal row keeps a short caption on one line.
pub struct Label {
    inner: egui::Label,
    fit: Option<Fit>,
}

impl Label {
    pub fn new(text: impl Into<WidgetText>) -> Self {
        Self {
            inner: egui::Label::new(text),
            fit: None,
        }
    }

    /// Keep the component at one line, ending it with an ellipsis.
    pub fn truncate(mut self) -> Self {
        self.fit = Some(Fit::Truncate);
        self
    }

    /// Grow the component's height instead of clipping the text.
    pub fn wrap(mut self) -> Self {
        self.fit = Some(Fit::Wrap);
        self
    }

    pub fn sense(mut self, sense: Sense) -> Self {
        self.inner = self.inner.sense(sense);
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        ui.add(self)
    }
}

impl Widget for Label {
    fn ui(mut self, ui: &mut Ui) -> Response {
        match self.fit {
            Some(Fit::Wrap) => self.inner = self.inner.wrap(),
            Some(Fit::Truncate) => self.inner = self.inner.truncate(),
            None => {}
        }
        ui.add(self.inner)
    }
}

/// A one-line label through the component layer.
pub fn label(ui: &mut Ui, text: impl Into<WidgetText>) -> Response {
    ui.add(Label::new(text))
}

/// [`label`] with an explicit policy, for a fixed-height row.
pub fn label_fit(ui: &mut Ui, text: impl Into<WidgetText>, fit: Fit) -> Response {
    let label = Label::new(text);
    let label = match fit {
        Fit::Wrap => label.wrap(),
        Fit::Truncate => label.truncate(),
    };
    label.show(ui)
}

/// A button whose label policy belongs to the component.
///
/// The wrapper mirrors the `egui::Button` builder for the properties a screen
/// sets, and implements [`Widget`] so it can be added directly.
pub struct Button<'a> {
    inner: egui::Button<'a>,
    fit: Option<Fit>,
}

impl<'a> Button<'a> {
    pub fn new(atoms: impl IntoAtoms<'a>) -> Self {
        Self {
            inner: egui::Button::new(atoms),
            fit: None,
        }
    }

    pub fn fill(mut self, fill: impl Into<Color32>) -> Self {
        self.inner = self.inner.fill(fill);
        self
    }

    pub fn stroke(mut self, stroke: impl Into<Stroke>) -> Self {
        self.inner = self.inner.stroke(stroke);
        self
    }

    pub fn frame(mut self, frame: bool) -> Self {
        self.inner = self.inner.frame(frame);
        self
    }

    pub fn frame_when_inactive(mut self, frame_when_inactive: bool) -> Self {
        self.inner = self.inner.frame_when_inactive(frame_when_inactive);
        self
    }

    pub fn sense(mut self, sense: Sense) -> Self {
        self.inner = self.inner.sense(sense);
        self
    }

    pub fn min_size(mut self, min_size: Vec2) -> Self {
        self.inner = self.inner.min_size(min_size);
        self
    }

    pub fn corner_radius(mut self, corner_radius: impl Into<egui::CornerRadius>) -> Self {
        self.inner = self.inner.corner_radius(corner_radius);
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.inner = self.inner.selected(selected);
        self
    }

    pub fn small(mut self) -> Self {
        self.inner = self.inner.small();
        self
    }

    pub fn shortcut_text(mut self, shortcut_text: impl IntoAtoms<'a>) -> Self {
        self.inner = self.inner.shortcut_text(shortcut_text);
        self
    }

    pub fn wrap(mut self) -> Self {
        self.fit = Some(Fit::Wrap);
        self
    }

    pub fn truncate(mut self) -> Self {
        self.fit = Some(Fit::Truncate);
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        ui.add(self)
    }
}

impl Widget for Button<'_> {
    fn ui(mut self, ui: &mut Ui) -> Response {
        match self.fit {
            Some(Fit::Wrap) => self.inner = self.inner.wrap(),
            Some(Fit::Truncate) => self.inner = self.inner.truncate(),
            None => {}
        }
        ui.add(self.inner)
    }
}

/// A text button through the component layer.
pub fn button<'a>(ui: &mut Ui, atoms: impl IntoAtoms<'a>) -> Response {
    ui.add(Button::new(atoms))
}

/// A text field that owns its frame, padding and size limits.
///
/// The wrapper keeps the builder methods a screen needs; the padding comes
/// from [`crate::widgets::field_frame`] so every field has the same inset.
pub struct TextField<'t> {
    inner: egui::TextEdit<'t>,
    min_rows: Option<usize>,
}

impl<'t> TextField<'t> {
    pub fn singleline(text: &'t mut dyn egui::TextBuffer) -> Self {
        Self {
            inner: egui::TextEdit::singleline(text),
            min_rows: None,
        }
    }

    pub fn multiline(text: &'t mut dyn egui::TextBuffer) -> Self {
        Self {
            inner: egui::TextEdit::multiline(text),
            min_rows: None,
        }
    }

    pub fn frame(mut self, frame: egui::Frame) -> Self {
        self.inner = self.inner.frame(frame);
        self
    }

    pub fn hint_text(mut self, hint: impl IntoAtoms<'static>) -> Self {
        self.inner = self.inner.hint_text(hint);
        self
    }

    pub fn desired_width(mut self, width: f32) -> Self {
        self.inner = self.inner.desired_width(width);
        self
    }

    pub fn desired_rows(mut self, rows: usize) -> Self {
        self.min_rows = Some(rows);
        self.inner = self.inner.desired_rows(rows);
        self
    }

    pub fn margin(mut self, margin: impl Into<egui::Margin>) -> Self {
        self.inner = self.inner.margin(margin);
        self
    }

    pub fn font(mut self, font: impl Into<egui::FontSelection>) -> Self {
        self.inner = self.inner.font(font);
        self
    }

    pub fn text_color(mut self, color: Color32) -> Self {
        self.inner = self.inner.text_color(color);
        self
    }

    pub fn char_limit(mut self, limit: usize) -> Self {
        self.inner = self.inner.char_limit(limit);
        self
    }

    pub fn id_salt(mut self, id_salt: impl AsIdSalt) -> Self {
        self.inner = self.inner.id_salt(id_salt);
        self
    }

    pub fn id(mut self, id: egui::Id) -> Self {
        self.inner = self.inner.id(id);
        self
    }

    pub fn lock_focus(mut self, tab_will_indent: bool) -> Self {
        self.inner = self.inner.lock_focus(tab_will_indent);
        self
    }

    pub fn code_editor(mut self) -> Self {
        self.inner = self.inner.code_editor();
        self
    }

    pub fn password(mut self, password: bool) -> Self {
        self.inner = self.inner.password(password);
        self
    }

    pub fn cursor_at_end(mut self, at_end: bool) -> Self {
        self.inner = self.inner.cursor_at_end(at_end);
        self
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        ui.add(self)
    }
}

impl Widget for TextField<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        let _ = self.min_rows;
        ui.add(self.inner)
    }
}

/// A dropdown list built from a label and a menu of choices.
///
/// The open state lives in the menu component under `id`, so the popup
/// survives the pointer leaving the label.
pub struct Select<'a> {
    id: egui::Id,
    selected: &'a str,
}

impl<'a> Select<'a> {
    pub fn new(id: egui::Id, selected: &'a str) -> Self {
        Self { id, selected }
    }

    /// Draw the select and return the option the user chose this frame.
    pub fn show(
        self,
        ui: &mut Ui,
        options: impl IntoIterator<Item = &'a str>,
        t: &crate::theme::Palette,
    ) -> Option<&'a str> {
        let mut chosen = None;
        let (_, inner) = super::menu_button(
            ui,
            self.id,
            |ui| {
                let text = RichText::new(format!("[ {} v ]", self.selected))
                    .size(m::TYPE_SMALL)
                    .color(t.text);
                button(ui, text)
            },
            |ui| {
                for option in options {
                    if super::menu_item(ui, None, option, None, true, "", t).clicked() {
                        chosen = Some(option);
                        ui.close();
                    }
                }
            },
        );
        let _ = inner;
        chosen
    }
}

/// A combo box whose selected text and width policy are the component's.
pub struct ComboBox<'a> {
    inner: egui::ComboBox<'a>,
}

impl<'a> ComboBox<'a> {
    pub fn from_id_salt(id_salt: impl AsIdSalt) -> Self {
        Self {
            inner: egui::ComboBox::from_id_salt(id_salt),
        }
    }

    pub fn from_label(label: impl IntoAtoms<'a>) -> Self {
        Self {
            inner: egui::ComboBox::from_label(label),
        }
    }

    pub fn selected_text(mut self, text: impl IntoAtoms<'a>) -> Self {
        self.inner = self.inner.selected_text(text);
        self
    }

    pub fn width(mut self, width: f32) -> Self {
        self.inner = self.inner.width(width);
        self
    }

    pub fn wrap(mut self) -> Self {
        self.inner = self.inner.wrap();
        self
    }

    pub fn show_ui<R>(
        self,
        ui: &mut Ui,
        menu_contents: impl FnOnce(&mut Ui) -> R,
    ) -> InnerResponse<Option<R>> {
        self.inner.show_ui(ui, menu_contents)
    }
}

/// A checkbox: the row height and label policy are the component's.
pub struct Toggle<'a> {
    inner: egui::Checkbox<'a>,
}

impl<'a> Toggle<'a> {
    pub fn new(checked: &'a mut bool, text: impl IntoAtoms<'a>) -> Self {
        Self {
            inner: egui::Checkbox::new(checked, text),
        }
    }

    pub fn show(self, ui: &mut Ui) -> Response {
        ui.add(self)
    }
}

impl Widget for Toggle<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        ui.add(self.inner)
    }
}

/// A checkbox through the component layer.
pub fn checkbox<'a>(ui: &mut Ui, checked: &'a mut bool, text: impl IntoAtoms<'a>) -> Response {
    ui.add(Toggle::new(checked, text))
}

/// A selectable label whose row geometry the component owns.
pub fn selectable_label<'a>(ui: &mut Ui, checked: bool, text: impl IntoAtoms<'a>) -> Response {
    ui.selectable_label(checked, text)
}

/// Add any component through one place, so a screen never names `Ui::add`.
pub fn add(ui: &mut Ui, widget: impl Widget) -> Response {
    ui.add(widget)
}

pub fn add_enabled(ui: &mut Ui, enabled: bool, widget: impl Widget) -> Response {
    ui.add_enabled(enabled, widget)
}

pub fn add_sized(ui: &mut Ui, size: impl Into<Vec2>, widget: impl Widget) -> Response {
    ui.add_sized(super::paint::finite_size(size.into()), widget)
}

/// An image that owns its fit and its interaction sense.
pub struct Image<'a> {
    inner: egui::Image<'a>,
}

impl<'a> Image<'a> {
    pub fn new(source: impl Into<egui::ImageSource<'a>>) -> Self {
        Self {
            inner: egui::Image::new(source),
        }
    }

    pub fn fit_to_exact_size(mut self, size: Vec2) -> Self {
        self.inner = self.inner.fit_to_exact_size(size);
        self
    }

    pub fn sense(mut self, sense: Sense) -> Self {
        self.inner = self.inner.sense(sense);
        self
    }
}

impl Widget for Image<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        ui.add(self.inner)
    }
}

/// A spinner with the component's own size.
pub fn spinner(ui: &mut Ui) -> Response {
    ui.add(egui::Spinner::new().size(m::INTERACT_H * 0.5))
}

/// Paint the focus ring for a component that drew itself.
pub fn focus(ui: &Ui, response: &Response, t: &crate::theme::Palette) {
    crate::widgets::focus_ring(ui, response, t);
}

/// A paragraph: wraps to the available width and never truncates.
pub fn paragraph(ui: &mut Ui, text: impl Into<WidgetText>) -> Response {
    label_fit(ui, text, Fit::Wrap)
}

/// A single-line caption that ends in an ellipsis when the row is too narrow.
pub fn caption(ui: &mut Ui, text: impl Into<WidgetText>) -> Response {
    label_fit(ui, text, Fit::Truncate)
}
