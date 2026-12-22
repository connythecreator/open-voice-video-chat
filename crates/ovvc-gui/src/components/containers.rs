//! Layout containers that own their spacing, alignment and viewport.
//!
//! A screen says what belongs together; these components decide how the group
//! is measured and where it sits. The wrappers delegate to `egui` so the
//! current look is preserved, but the call is made here rather than in a
//! screen, which is what lets the layout policy change in one place.

use egui::{
    Align, AsIdSalt, CentralPanel as EguiCentralPanel, Context, InnerResponse, Layout,
    Panel as EguiPanel, Response, ScrollArea, Ui, Window as EguiWindow,
};

/// A left-to-right row whose item spacing and vertical alignment it owns.
pub fn row<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    ui.horizontal(add_contents)
}

/// A row centred on its cross axis, for a status strip or a header.
pub fn centered_row<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    ui.horizontal_centered(add_contents)
}

/// A row aligned to the top of its tallest child, for mixed text and avatars.
pub fn top_row<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    ui.horizontal_top(add_contents)
}

/// A row that wraps its children onto the next line instead of clipping them.
pub fn wrapped_row<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    ui.horizontal_wrapped(add_contents)
}

/// A top-to-bottom column.
pub fn column<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    ui.vertical(add_contents)
}

/// A column whose children are centred horizontally.
pub fn centered_column<R>(
    ui: &mut Ui,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    ui.vertical_centered(add_contents)
}

/// Run a group under an explicit layout, for the right-to-left action rows.
pub fn with_layout<R>(
    ui: &mut Ui,
    layout: Layout,
    add_contents: impl FnOnce(&mut Ui) -> R,
) -> InnerResponse<R> {
    ui.with_layout(layout, add_contents)
}

/// A right-to-left row aligned on its centre line, the shape of every action
/// cluster in the window.
pub fn actions_row<R>(ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
    with_layout(ui, Layout::right_to_left(Align::Center), add_contents)
}

/// Vertical space owned by the caller's component rather than the screen.
pub fn space(ui: &mut Ui, amount: f32) {
    ui.add_space(amount);
}

/// A hairline separator; the component owns its height and paint.
pub fn separator(ui: &mut Ui) -> Response {
    ui.separator()
}

/// A panel that owns its size policy and its show order.
pub struct Panel {
    inner: EguiPanel,
}

impl Panel {
    pub fn left(id_salt: impl AsIdSalt) -> Self {
        Self {
            inner: EguiPanel::left(id_salt),
        }
    }

    pub fn right(id_salt: impl AsIdSalt) -> Self {
        Self {
            inner: EguiPanel::right(id_salt),
        }
    }

    pub fn top(id_salt: impl AsIdSalt) -> Self {
        Self {
            inner: EguiPanel::top(id_salt),
        }
    }

    pub fn bottom(id_salt: impl AsIdSalt) -> Self {
        Self {
            inner: EguiPanel::bottom(id_salt),
        }
    }

    pub fn exact_size(mut self, size: f32) -> Self {
        self.inner = self.inner.exact_size(size);
        self
    }

    pub fn resizable(mut self, resizable: bool) -> Self {
        self.inner = self.inner.resizable(resizable);
        self
    }

    pub fn frame(mut self, frame: egui::Frame) -> Self {
        self.inner = self.inner.frame(frame);
        self
    }

    pub fn show<R>(self, ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
        self.inner.show(ui, add_contents)
    }
}

/// The central region left after the side panels claim their space.
pub struct CentralPanel {
    inner: EguiCentralPanel,
}

impl Default for CentralPanel {
    fn default() -> Self {
        Self {
            inner: EguiCentralPanel::default(),
        }
    }
}

impl CentralPanel {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn frame(mut self, frame: egui::Frame) -> Self {
        self.inner = self.inner.frame(frame);
        self
    }

    pub fn show<R>(self, ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R> {
        self.inner.show(ui, add_contents)
    }
}

/// A scroll viewport that owns its scrollbar policy.
pub struct Scroll {
    inner: ScrollArea,
}

impl Scroll {
    pub fn vertical() -> Self {
        Self {
            inner: ScrollArea::vertical(),
        }
    }

    pub fn horizontal() -> Self {
        Self {
            inner: ScrollArea::horizontal(),
        }
    }

    pub fn both() -> Self {
        Self {
            inner: ScrollArea::both(),
        }
    }

    pub fn auto_shrink(mut self, auto_shrink: impl Into<egui::Vec2b>) -> Self {
        self.inner = self.inner.auto_shrink(auto_shrink);
        self
    }

    pub fn max_height(mut self, height: f32) -> Self {
        self.inner = self.inner.max_height(height);
        self
    }

    pub fn max_width(mut self, width: f32) -> Self {
        self.inner = self.inner.max_width(width);
        self
    }

    pub fn min_scrolled_height(mut self, height: f32) -> Self {
        self.inner = self.inner.min_scrolled_height(height);
        self
    }

    pub fn id_salt(mut self, id_salt: impl AsIdSalt) -> Self {
        self.inner = self.inner.id_salt(id_salt);
        self
    }

    pub fn scroll_bar_visibility(
        mut self,
        visibility: egui::containers::scroll_area::ScrollBarVisibility,
    ) -> Self {
        self.inner = self.inner.scroll_bar_visibility(visibility);
        self
    }

    pub fn stick_to_bottom(mut self, stick: bool) -> Self {
        self.inner = self.inner.stick_to_bottom(stick);
        self
    }

    pub fn animated(mut self, animated: bool) -> Self {
        self.inner = self.inner.animated(animated);
        self
    }

    pub fn show<R>(
        self,
        ui: &mut Ui,
        add_contents: impl FnOnce(&mut Ui) -> R,
    ) -> egui::containers::scroll_area::ScrollAreaOutput<R> {
        self.inner.show(ui, add_contents)
    }

    pub fn show_rows<R>(
        self,
        ui: &mut Ui,
        row_height: f32,
        total_rows: usize,
        add_contents: impl FnOnce(&mut Ui, std::ops::Range<usize>) -> R,
    ) -> egui::containers::scroll_area::ScrollAreaOutput<R> {
        self.inner
            .show_rows(ui, row_height, total_rows, add_contents)
    }
}

/// A floating area, used by the fullscreen viewer and other overlays.
pub struct Area {
    inner: egui::Area,
}

impl Area {
    pub fn new(id: egui::Id) -> Self {
        Self {
            inner: egui::Area::new(id),
        }
    }

    pub fn order(mut self, order: egui::Order) -> Self {
        self.inner = self.inner.order(order);
        self
    }

    pub fn fixed_pos(mut self, pos: impl Into<egui::Pos2>) -> Self {
        self.inner = self.inner.fixed_pos(pos);
        self
    }

    pub fn show<R>(
        self,
        ctx: &Context,
        add_contents: impl FnOnce(&mut Ui) -> R,
    ) -> InnerResponse<R> {
        self.inner.show(ctx, add_contents)
    }
}

/// A window: the dialog component, with its own title and size policy.
pub struct Window<'a> {
    inner: EguiWindow<'a>,
}

impl<'a> Window<'a> {
    pub fn new(title: impl egui::IntoAtoms<'a>) -> Self {
        Self {
            inner: EguiWindow::new(title),
        }
    }

    pub fn fade_in(mut self, fade_in: bool) -> Self {
        self.inner = self.inner.fade_in(fade_in);
        self
    }

    pub fn open(mut self, open: &'a mut bool) -> Self {
        self.inner = self.inner.open(open);
        self
    }

    pub fn collapsible(mut self, collapsible: bool) -> Self {
        self.inner = self.inner.collapsible(collapsible);
        self
    }

    pub fn resizable(mut self, resizable: impl Into<egui::Vec2b>) -> Self {
        self.inner = self.inner.resizable(resizable);
        self
    }

    pub fn anchor(mut self, align: egui::Align2, offset: impl Into<egui::Vec2>) -> Self {
        self.inner = self.inner.anchor(align, offset);
        self
    }

    pub fn default_width(mut self, width: f32) -> Self {
        self.inner = self.inner.default_width(width);
        self
    }

    pub fn min_width(mut self, width: f32) -> Self {
        self.inner = self.inner.min_width(width);
        self
    }

    pub fn max_width(mut self, width: f32) -> Self {
        self.inner = self.inner.max_width(width);
        self
    }

    pub fn show<R>(
        self,
        ctx: &Context,
        add_contents: impl FnOnce(&mut Ui) -> R,
    ) -> Option<InnerResponse<Option<R>>> {
        self.inner.show(ctx, add_contents)
    }
}
