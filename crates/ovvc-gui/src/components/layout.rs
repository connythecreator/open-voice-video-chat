//! Event-driven layout caching for immediate-mode components.
//!
//! Components still draw every frame. What they do not do is repeat the same
//! measurement on every frame: a component that computes a set of rectangles
//! stores them through [`cached`], keyed by its own content and the current
//! [`Epoch`]. The epoch advances only when an input event arrives or the
//! viewport changes, so a static window costs a lookup, not a re-layout, until
//! the user does something. A content change (a new member, a different label)
//! is part of the key and recomputes immediately, even without an event.

use std::hash::{DefaultHasher, Hash, Hasher};

use egui::{Context, Id, Rect, Ui};

fn epoch_id() -> Id {
    Id::unique("ovvc.layout.generation")
}

fn screen_id() -> Id {
    Id::unique("ovvc.layout.screen")
}

/// The generation of the current layout. Bumped by [`observe`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Epoch(u64);

impl Epoch {
    pub fn value(self) -> u64 {
        self.0
    }
}

/// Advance the layout epoch after an event that can change layout or a
/// viewport change.
///
/// Called once at the start of every frame. A click, key, text edit, scroll or
/// resize counts. Hover movement does not: it repaints, but it cannot change a
/// component's measured rectangles, so an epoch bump there would recompute
/// every layout while the pointer moves across the window. A frame with no
/// such event leaves the epoch alone. Daemon-driven content changes are part
/// of each component's cache key, not this epoch.
pub fn observe(ctx: &Context) {
    let screen = ctx.input(|input| input.viewport().inner_rect);
    let previous_screen = ctx.data(|data| data.get_temp::<Option<Rect>>(screen_id()));
    let has_events = ctx.input(|input| {
        input.events.iter().any(|event| {
            !matches!(
                event,
                egui::Event::PointerMoved(_) | egui::Event::PointerGone
            )
        })
    });
    if has_events || previous_screen != Some(screen) {
        ctx.data_mut(|data| {
            let next = data
                .get_temp::<u64>(epoch_id())
                .unwrap_or(0)
                .wrapping_add(1);
            data.insert_temp(epoch_id(), next);
            data.insert_temp(screen_id(), screen);
        });
    }
}

/// The current layout generation.
pub fn epoch(ctx: &Context) -> Epoch {
    Epoch(ctx.data(|data| data.get_temp::<u64>(epoch_id()).unwrap_or(0)))
}

/// Return the cached layout for `id`, computing it only when the epoch or the
/// caller's key changed.
///
/// `key` should describe everything the layout depends on: the content and
/// the available size. Two components may use the same id suffix but must not
/// share an id.
pub fn cached<T: Clone + Send + Sync + 'static>(
    ui: &Ui,
    id: Id,
    key: impl Hash,
    compute: impl FnOnce() -> T,
) -> T {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    let key = hasher.finish();
    let epoch = epoch(ui.ctx()).value();
    let slot = id.with("layout.cache");
    if let Some((cached_epoch, cached_key, value)) =
        ui.data(|data| data.get_temp::<(u64, u64, T)>(slot))
        && cached_epoch == epoch
        && cached_key == key
    {
        return value;
    }
    let value = compute();
    ui.data_mut(|data| {
        data.insert_temp(slot, (epoch, key, value.clone()));
    });
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn a_static_frame_reuses_the_cached_layout() {
        let ctx = Context::default();
        let count = Cell::new(0);
        let draw = |ctx: &Context| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                observe(ui.ctx());
                for _ in 0..3 {
                    let value = cached(ui, Id::unique("probe"), "same", || {
                        count.set(count.get() + 1);
                        7
                    });
                    assert_eq!(value, 7);
                }
            });
            output.textures_delta.clear();
        };
        draw(&ctx);
        draw(&ctx);
        assert_eq!(count.get(), 1, "the layout was measured more than once");
    }

    #[test]
    fn an_input_event_invalidates_the_cache() {
        let ctx = Context::default();
        let count = Cell::new(0);
        let draw = |ctx: &Context, input: egui::RawInput| {
            let mut output = ctx.run_ui(input, |ui| {
                observe(ui.ctx());
                cached(ui, Id::unique("probe"), "same", || {
                    count.set(count.get() + 1);
                    7
                });
            });
            output.textures_delta.clear();
        };
        draw(&ctx, egui::RawInput::default());
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::A,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        });
        draw(&ctx, input);
        assert_eq!(
            count.get(),
            2,
            "an input event did not invalidate the layout"
        );
    }

    #[test]
    fn hover_movement_does_not_invalidate_the_cache() {
        let ctx = Context::default();
        let count = Cell::new(0);
        let draw = |ctx: &Context, input: egui::RawInput| {
            let mut output = ctx.run_ui(input, |ui| {
                observe(ui.ctx());
                cached(ui, Id::unique("probe"), "same", || {
                    count.set(count.get() + 1);
                    7
                });
            });
            output.textures_delta.clear();
        };
        draw(&ctx, egui::RawInput::default());
        let mut input = egui::RawInput::default();
        input
            .events
            .push(egui::Event::PointerMoved(egui::pos2(4.0, 4.0)));
        draw(&ctx, input);
        assert_eq!(
            count.get(),
            1,
            "hover movement recomputed the layout instead of only repainting"
        );
    }

    #[test]
    fn a_content_change_invalidates_the_cache() {
        let ctx = Context::default();
        let count = Cell::new(0);
        let draw = |ctx: &Context, key: &str| {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                observe(ui.ctx());
                cached(ui, Id::unique("probe"), key, || {
                    count.set(count.get() + 1);
                    7
                });
            });
            output.textures_delta.clear();
        };
        draw(&ctx, "one member");
        draw(&ctx, "two members");
        assert_eq!(count.get(), 2, "a content change reused the old layout");
    }
}
