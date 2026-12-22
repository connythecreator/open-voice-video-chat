//! The chat screen as a component.
//!
//! The shell owns the composition of the main window: which panels exist, the
//! order that reserves their space, and the conditions under which the
//! composer, sidebar and member rail appear. A panel never decides whether a
//! sibling should be drawn. The individual panels are the next extraction
//! step; each already owns its own panel size and internal layout, and the
//! shell only calls them in the order the window needs.

use crate::state::{Action, AppState};
use crate::theme;
use crate::ui;

/// The main chat screen.
#[derive(Clone, Copy, Debug, Default)]
pub struct ChatShell;

impl ChatShell {
    /// Draw the whole chat screen into `ui`.
    pub fn show(&self, ui: &mut egui::Ui, state: &mut AppState, actions: &mut Vec<Action>) {
        let t = theme::palette(ui.ctx());
        ui::draw_top_bar(ui, state, actions, &t);
        ui::draw_alerts(ui, state, &t);
        ui::draw_guild_tabs(ui, state, actions, &t);
        // The status bar and composer reserve their space from the bottom
        // before the side panels claim their width.
        ui::draw_status_bar(ui, state, &t);
        if state.selected_channel.is_some() && state.selected_channel_denied().is_none() {
            ui::draw_composer(ui, state, actions, &t);
        }
        if state.selected_guild.is_some() {
            ui::draw_channel_sidebar(ui, state, actions, &t);
        }
        if state.selected_guild.is_some() {
            // The rail stays present when collapsed so its toggle has a home.
            ui::draw_member_panel(ui, state, actions, &t);
        }
        ui::draw_central(ui, state, actions, &t);
        let ctx = ui.ctx().clone();
        ui::draw_dialogs(&ctx, state, actions, &t);
        ui::draw_share_fullscreen(&ctx, state, actions, &t);
    }
}
