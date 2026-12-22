# Component coverage

This is the acceptance matrix for the component migration on
`ui-all-components`. The checklist source is
`ovvc-local/notes/UI-PITFALLS.local.md` (110 numbered behaviours, grouped into
20 classes; the coordinator's extension to 280 items keeps the same 20 classes
and adds the IME, selector, media, virtualisation and platform rows below).

The rule is enforced, not reviewed: `tests/widget_guard.rs` scans every `.rs`
under `src/` and fails on a raw `egui` widget or layout call outside
`src/components/` and `src/widgets.rs`. The guard has no exemptions. If an item
cannot be made impossible by a component policy, the row says which headless
test pins it; if the platform cannot be driven headlessly, the row says
`manual` and names the check.

Immediate mode is preserved. Components draw every frame. The only retained
data is layout through `components::layout::cached`, keyed by content and the
event-driven epoch from `components::layout::observe`; hover movement advances
the epoch not at all.

## Component inventory

| Component | Owns | File |
| --- | --- | --- |
| `Label`, `label`, `label_fit`, `paragraph`, `caption` | wrap or truncate policy, measured galley, width | `components/controls.rs`, `components/text.rs` |
| `Button`, `button`, `TextButton`, `band_button`, `icon_action` | label fit, min size, interaction height, disabled reason, focus ring | `components/controls.rs`, `components/button.rs` |
| `Alert` | severity colour and icon, standard/outlined/filled surface, title and body wrapping, action and dismiss chips, `AlertResponse` | `components/alert.rs` |
| `TextField` | frame, padding, hint, desired width/rows, char limit, id salt | `components/controls.rs` |
| `Toggle`, `checkbox` | label hit area, row height, checked state | `components/controls.rs` |
| `ComboBox`, `Select` | selected text, width, stable id, menu-built listbox | `components/controls.rs` |
| `menu_button`, `menu_is_open`, `any_menu_open`, `open_menu`, `close_menu`, `menu_item`, `menu_item_with` | popup lifetime, stable popup id, keyboard open, item label fit and hit area | `components/menu.rs` |
| `row`, `centered_row`, `top_row`, `wrapped_row`, `column`, `centered_column`, `actions_row`, `with_layout` | item spacing, alignment, wrap axis | `components/containers.rs` |
| `separator`, `space` | height and reserved gap | `components/containers.rs` |
| `Panel`, `CentralPanel` | panel order, exact size, frame, reserved width | `components/containers.rs` |
| `Scroll` | viewport, scrollbar policy, id salt, stick-to-bottom, virtual rows | `components/containers.rs` |
| `Window`, `Area` | default size/position, open flag, anchor, z-order | `components/containers.rs` |
| `Image`, `spinner`, `focus` | fit, interaction sense, size, focus ring | `components/controls.rs` |
| `allocate_exact_size`, `allocate_width`, `painter`, `new_child`, `scope`, `scope_builder`, `allocate_ui_with_layout`, `columns`, `set_width`, `set_min_size` | the primitive layer for a self-painted control | `components/paint.rs` |
| `finite`, `finite_size`, `row_gap`, `column_gap`, `gap`, `scroll_style` | NaN/negative rejection, component spacing and scrollbar style | `components/paint.rs` |
| `ChatShell` | the panel composition order of the chat window | `components/chat.rs` |
| `layout::cached`, `observe`, `epoch` | event-driven layout cache | `components/layout.rs` |

## Tests

- `tests/widget_guard.rs`: zero raw widget/layout calls in screens, plus a
  self-test proving the scanner catches each shape (multiline chains included).
- `tests/component_behaviour.rs`: popup lifetime, open state, inside clicks,
  Escape, stable field ids, label fit, field width, NaN rejection, panel order,
  scroll overflow, disabled button, and the alert severity/variant mapping,
  action and dismiss flags and body wrapping.
- `tests/render.rs`: the real window at five sizes, the message band hover
  behaviour, and `the_reaction_menu_survives_the_pointer_crossing_into_its_items`
  for the band-pattern menu.
- `components/text.rs`, `components/layout.rs` unit tests: truncation,
  wrapping, cache reuse and invalidation.
- `widgets.rs` unit tests: interaction floor, click reporting, wrapping.

## Coverage matrix

### 1. Popups, menus and dropdowns

| Behaviour | Policy | Test |
| --- | --- | --- |
| Trigger-to-popup gap crossing | `Popup::menu` with `gap(0.0)`; the trigger is rebuilt every frame and the caller keeps it alive while `menu_is_open`; `message_control_band` also keeps every band alive while any popup is open | `the_popup_survives_the_pointer_leaving_the_trigger_for_its_items`, `the_reaction_menu_survives_the_pointer_crossing_into_its_items` |
| Opening click does not close the popup | egui's `press_started_while_open` check; the component never adds a second outside-click handler | `the_menu_opens_and_reports_its_open_state`, `a_click_inside_the_popup_runs_the_item` |
| Anchor is cached at open | `Popup::menu` anchors to the trigger response; no call site moves a popup with the pointer | `the_menu_opens_and_reports_its_open_state` |
| Submenu diagonal corridor | no nested submenu is used; if one is added it must use the same `Popup` menu component | manual (no submenu in the app) |
| Escape closes the innermost popup | `Popup` handles Escape before the page; the popup id is stable and owned by the component | `escape_closes_the_popup_and_not_the_page` |
| Tooltip order and one per widget | `widgets::tooltip` attaches to the response; tooltips use the Tooltip layer | code policy; render tests assert copy, not layer |
| Disabled tooltip | `TextButton`/`band_button`/`icon_action` pass the disabled reason into the description | `a_disabled_button_neither_acts_nor_hovers_as_active` |

### 2. Modals, layers and input blocking

| Behaviour | Policy | Test |
| --- | --- | --- |
| Interactive backdrop | dialogs use `components::Window`; a fullscreen viewer uses `components::Area` with `Order::Foreground` | render tests for every dialog |
| Occlusion behind a modal | egui window order; no screen paints above a modal | render tests |
| Second modal stacks | `components::Window` keeps egui's layer allocation; open state is owned by `AppState`, not a local | render tests |
| Faded toast not interactive | no fade-out toast captures input; status notices are painted text, not controls | code policy |
| Custom paint clipped and layered by the component | `components::painter` plus scroll/panel clipping | manual visual check |

### 3. Stable identity and state lifetime

| Behaviour | Policy | Test |
| --- | --- | --- |
| IDs from content keys | `TextField::id_salt`, `Select::new(Id)`, `menu_button(Id)`, `Scroll::id_salt`; list rows use event ids | `text_fields_with_distinct_salts_get_distinct_ids`; render tests for reordered rows |
| Repeated headers/fields/tabs/modal ids | panel and window ids are string literals unique per home; repeated rows take an item id | render tests at every size |
| Close clears draft/validation/scroll/submenus | close paths reset the dialog state in `AppState`; popup state lives in egui memory under the popup id | render tests for dialog close; manual for reopen |
| Hidden focused field surrenders focus | egui drops focus when the widget is not drawn; no component stores focus itself | manual |

### 4. Windows and panels

| Behaviour | Policy | Test |
| --- | --- | --- |
| `default_pos`/`default_size` | `components::Window::default_width`/`min_width`/`max_width`; `Panel::exact_size` | `an_edge_panel_reserves_its_width_before_the_central_panel` |
| Viewport clamp, title reachable | egui window constraints; dialogs are centred with `anchor` | render tests at 320x240 |
| Edge panels before central | `ChatShell` and every page draw side/bottom panels before `CentralPanel`; composer and status reserve height first | `an_edge_panel_reserves_its_width_before_the_central_panel`, `the_main_chat_renders_at_every_size` |
| Conditional panel does not flash | panels are drawn unconditionally where they own a toggle; the member rail stays present when collapsed | render tests |
| Centred/right-aligned content measured first | `actions_row` uses `right_to_left` inside the allocated row; labels are measured by the component | render tests |
| Bottom panel cannot grow to fill | `Panel::exact_size` on the status, composer and footer | render tests |
| Area non-interactive and bounded | `components::Area` wrapper; allocations go through `components::paint` | code policy |

### 5. Scroll areas and lists

| Behaviour | Policy | Test |
| --- | --- | --- |
| Scrollbar reserves width | `Scroll` owns the viewport; `auto_shrink([false, false])` at the transcript | `a_scroll_view_owns_its_viewport_and_reports_overflow` |
| Append does not reset offset | `Scroll::id_salt` keeps the offset under a stable id; `stick_to_bottom` is a component prop | `a_scroll_view_owns_its_viewport_and_reports_overflow`; manual scroll check |
| Stick-to-bottom with changing rows | `Scroll::stick_to_bottom(true)` on the transcript | render tests |
| Virtual rows measured with spacing | `Scroll::show_rows` uses the same spacing as the live layout | no virtual list in the app yet; API pinned |
| Nested scroll routes to innermost | egui scroll routing; each nested area has its own id salt | manual |
| Row action deferred | actions are emitted into `Vec<Action>` and applied after the draw | render action tests |

### 6. Interaction and drag

| Behaviour | Policy | Test |
| --- | --- | --- |
| Toggle writes and reads one frame | `checkbox` wraps `egui::Checkbox` on the caller's `&mut bool` | `a_toggle_writes_the_clicked_state_in_the_same_frame` |
| Clamp before drawing | value formatting happens at the call site before the label; `finite` rejects bad geometry | `non_finite_sizes_are_rejected_before_layout` |
| Sliders/drag values own drag state | no slider or drag value is used; a future one must be a component | guard bans `egui::Slider`/`egui::DragValue` |
| Hold buttons use pointer-down | `widgets::bracket_button`/`option_button` use `is_pointer_button_down_on` | `a_bracket_button_reports_a_click` |
| Double-click does not fire single-click | menu items and buttons use the single click response; no custom double-click handler | code policy |
| Right-click does not select | `menu_item` uses the primary click response; the context path opens a popup | code policy |
| Drag payload survives hover loss | no custom drag payloads; egui owns interaction | manual |
| Hover/cursor/focus scoped | components paint their own hover and call `widgets::focus_ring` | `widgets.rs` tests |
| Hit area at least visual | `band_button`/`icon_action` allocate `INTERACT_H`; `option_button` uses a minimum height | `icon_buttons_meet_the_interaction_floor` |

### 7. Keyboard and focus

| Behaviour | Policy | Test |
| --- | --- | --- |
| Text fields consume text keys | `TextField` forwards to `egui::TextEdit`; no global handler runs while editing | manual |
| Multiline Enter inserts newline | `TextField::multiline` owns the mode; the composer sends on the explicit action | render composer tests |
| Tab follows visible order | egui focus order; hidden widgets are not drawn | manual |
| Escape innermost | popup first, then dialog; see group 1 | `escape_closes_the_popup_and_not_the_page` |
| Undo/paste scoped | egui text undo stack per field | manual |
| `key_pressed`, not `key_down` | screens use `key_pressed` | render tests |
| Focus ring visible | `widgets::focus_ring` on every custom control | `widgets.rs` tests |

### 8. Repaint and animation

| Behaviour | Policy | Test |
| --- | --- | --- |
| No unconditional `request_repaint` | `layout::observe` bumps only on real events or viewport change; animations request while visible | `hover_movement_does_not_invalidate_the_cache`, `a_static_frame_reuses_the_cached_layout` |
| `stable_dt` and stop when hidden | motion helpers read `stable_dt`; loading grid requests only while on screen | `components/layout.rs` tests; loading unit path |
| Polling off the UI thread | the bridge owns async work; `ui::draw` only formats replies | crate architecture |
| No long synchronous work in update | daemon calls are async through the bridge | crate architecture |
| Theme colours re-read each frame | `theme::palette(ctx)` at the top of every draw and in each component that needs it | code policy |

### 9. Text, tables and DPI

| Behaviour | Policy | Test |
| --- | --- | --- |
| Labels wrap or truncate by policy | `Fit::Wrap`/`Fit::Truncate`, `paragraph`, `caption` | `a_label_truncates_to_one_line_and_wraps_when_asked`, `components/text.rs` |
| Multiline in a horizontal row uses wrapped layout | `wrapped_row` for mixed runs; `Button::wrap` | render tests |
| Grid/table min widths, sticky headers | no `egui::Grid` is used; tables are rows with component-owned widths | guard bans `egui::Grid`; render tests |
| Pixel snap for 1px lines | `widgets::rule`/`row_divider` paint on the rectangle centre | code policy |
| Progress clamped, NaN rejected | `paint::finite`/`finite_size` at every measurement entry | `non_finite_sizes_are_rejected_before_layout` |
| Separators contained | `separator` allocates the row it draws in | `separator` component test path |
| Unicode line height measured | labels use the measured galley, never a hardcoded height | `components/text.rs` |

### 10. Colour, texture and image

| Behaviour | Policy | Test |
| --- | --- | --- |
| Texture cache across frames | `AppState::ensure_avatars`/`ensure_attachment_previews` own the handles; `components::Image` only displays | render tests |
| Previous handle while loading | preview map keeps the last texture until replaced | code policy |

### 11. Text input and IME

| Behaviour | Policy | Test |
| --- | --- | --- |
| `Event::Text` and IME composition | `egui::TextEdit` inside `TextField`; no component reimplements input | manual |
| IME cursor area follows the field | egui text edit | manual |
| Accented/dead keys | egui text edit | manual |
| Escape cancels without discarding committed buffer | popup closes first; field text stays | `escape_closes_the_popup_and_not_the_page` |
| Single vs multi-line Enter | `TextField::singleline`/`multiline` own the mode | render composer tests |
| One submit path | the action is emitted once from the button or the Enter branch | render tests |
| Selection outside field / triple-click | egui text edit | manual |
| Password same-frame hide | no password field is used; `TextField::password` forwards | guard + manual |
| Hint painted by the field | `TextField::hint_text` | `a_text_field_owns_its_desired_width` |
| Autocomplete focus/click | no autocomplete widget is used | manual |
| Multi-line paste flatten/reject | single-line fields use `egui::TextEdit::singleline` | manual |
| Clearing resets horizontal scroll | egui text edit | manual |
| Layouter only on change, same font | egui text edit | manual |

### 12. Sliders, numbers, colour and selectors

| Behaviour | Policy | Test |
| --- | --- | --- |
| Log scale / near-zero snap / typed commit | no slider component in this app | guard bans `egui::Slider`, `egui::DragValue` |
| DPI drag speed / modifier leaks / thumb clamp | no slider component | not applicable |
| Track click inside a scroll area | no slider component | not applicable |
| Colour hue and hex paste | no colour picker | not applicable |
| Combo popup clamps and stable width | `ComboBox` wrapper; `Select` uses the menu component | `the_menu_opens_and_reports_its_open_state` |
| Scroll chaining at popup edges | egui popup menu; no nested scroll inside a menu | manual |

### 13. Toggles, buttons, links and media

| Behaviour | Policy | Test |
| --- | --- | --- |
| Checkbox label in hit area | `Toggle` wraps `egui::Checkbox`, whose whole row is the hit area | `a_toggle_writes_the_clicked_state_in_the_same_frame` |
| Tri-state same frame | no tri-state toggle; a future one writes through the component | not applicable |
| Shared radio enum | `option_button` takes a selected bool; the screen compares one enum variant | render tests |
| No double row highlight | one selectable paint path per row | render tests |
| Icon+text ellipsis | `Button::truncate` and `TextButton` | `components/text.rs` |
| Hyperlink single open | no hyperlink widget; ids are copied through the action path | not applicable |
| Spinner/progress ownership | `spinner` owns its size; no progress widget | code policy |
| Image aspect and texture cache | `Image::fit_to_exact_size` plus the state-owned texture | render tests |
| SVG DPI | no SVG renderer | not applicable |

### 14. Scroll, tables and virtualisation

| Behaviour | Policy | Test |
| --- | --- | --- |
| Scrollbar corner does not cover the last control | `Scroll` viewport insets | render tests |
| Unique id salt | `Scroll::id_salt` at every screen | `a_scroll_view_owns_its_viewport_and_reports_overflow` |
| `scroll_to` vs stick-to-bottom | `Scroll` exposes both; the transcript uses stick | render tests |
| Enable scrolling explicit | no disabled-scroll parent | code policy |
| Scrollbar visibility does not change wrapping | scrollbar width is reserved by the viewport | `a_scroll_view_owns_its_viewport_and_reports_overflow` |
| Table header/body share widths | no table widget; rows use the same column layout function | render tests |
| Selection paints after hit test | selection paint follows allocation in the row | code policy |
| Row count safe mid-frame | actions are deferred | render action tests |
| Striping follows visible row | no striping | not applicable |

### 15. Grid, collapsing sections and tree

| Behaviour | Policy | Test |
| --- | --- | --- |
| Grid min widths / hidden cell | no `egui::Grid`; guarded | guard |
| Collapsing ownership/indent/state | no `CollapsingHeader`; threads and sections are explicit buttons with state in `AppState` | render tests |
| Tree drag edge thresholds | no tree drag | not applicable |
| Sticky headers | no sticky table header | not applicable |

### 16. Windows, panels, areas and modals

| Behaviour | Policy | Test |
| --- | --- | --- |
| Default position/size, clamp, min content, title controls, z-order | `components::Window` forwards `default_width`/`min_width`/`max_width`/`anchor`; egui owns z-order and clamping | render dialog tests |
| Open flag owned by the component | `AppState::dialog` and `Window::open(&mut open)`; no temporary local opens a window | render dialog tests |
| Unsaved confirmation | close is routed through the dialog's own confirm path | render leave/delete tests |
| Second modal stacks | egui layer order; open state is explicit | render tests |
| Bottom panel cannot fill; side min/max distinct; transparent central | `Panel::exact_size` and `CentralPanel` wrappers | `an_edge_panel_reserves_its_width_before_the_central_panel` |
| Area `Interactable(false)` and bounded | `components::Area`; allocations through `components::paint` | code policy |
| OS close routes through confirmation | the app maps the close command to the same dialog path | manual (Windows gate) |

### 17. Painting, DPI, fonts and viewports

| Behaviour | Policy | Test |
| --- | --- | --- |
| Click vs drag jitter | components use `Sense::click` and the click response | `widgets.rs` tests |
| Touch hover substitute | no touch-specific control; egui pointer handling | manual |
| `visuals_mut` scoped | no component mutates global visuals; theme is installed once | code policy |
| Fonts loaded before first frame | `theme::install` runs in context setup | render tests |
| RichText metrics | labels use the measured galley | `components/text.rs` |
| LayoutJob word wrap | markdown rendering uses `LayoutJob` with wrap | render tests |
| Half-pixel lines, circle tessellation, concave paths | paint primitives own the geometry; circles use `circle` helpers | code policy |
| Image UV/format, mesh limits | image component; no custom mesh | render tests |
| `pixels_per_point` never set inside update | viewport commands only from app setup | code policy |
| Monitor DPI/fullscreen exit reachable | viewport commands in `app.rs`; the fullscreen viewer has an exit control | render tests |
| Multi-viewport state not shared | DM window reads the one `DmWindowState`; no `static mut` | render tests |
| Theme colours re-read | palette per frame | code policy |

### 18. Async, forms and state

| Behaviour | Policy | Test |
| --- | --- | --- |
| Validation before draw; save enables same frame | derived state is computed before the form draws; `add_enabled` uses it | render tests |
| Response matched to request | request ids in the state; the bridge correlates replies | state tests |
| Spinner error/cancel, progress monotonic | no progress widget; loading grid has cancel and error paths | startup tests |
| Undo commit points | no text undo outside the field | manual |
| Focus restore, toast timing/stacking, wizard debounce | no toast component; wizard steps are explicit state | render wizard tests |
| Dynamic state cleared | per-item maps keyed by item id; cleared on close | state tests |

### 19. Accessibility, platform input and gestures

| Behaviour | Policy | Test |
| --- | --- | --- |
| AccessKit labels and custom widget info | every custom control calls `accesskit_node_builder` with a role, label and description | render tests query labels; `visible_texts` |
| Hidden branches clear nodes | hidden panels are not drawn | render tests |
| OS file drop overlay | no file drop target | manual |
| Clipboard lifetime | `copy_text` through egui; no cached clipboard | render copy tests |
| Touch long-press/pinch, gamepad nearest rect | no touch or gamepad path | manual |
| Space activates focused control; only focused control | egui focus and button activation | manual |
| Zero blink keeps cursor visible | egui cursor blink; theme does not set a zero rate | code policy |

### 20. Layout correctness and identity

| Behaviour | Policy | Test |
| --- | --- | --- |
| Non-zero rect in unbounded layouts | every component allocates its measured size; `components::add_sized` clamps | `a_label_truncates_to_one_line_and_wraps_when_asked` |
| Allocation inside parent | panels reserve before central; allocations use the parent `Ui` | `an_edge_panel_reserves_its_width_before_the_central_panel` |
| Stable IDs for dynamic items | event ids, channel ids and tab ids; salts never loop indices | render reorder tests |
| Release outside window, drop-target recompute | egui input state; no custom selection box | manual |
| Breadcrumb/chip/badge/split-button width reservation | `TextButton`/`Button` min size and truncation | render narrow-size tests |
| Timeline/minimap clock and bounds | the minimap reads the same snapshot as the call view | render tests |

## Manual checks (not headless)

- IME composition, dead keys and cursor area on a real platform.
- OS file drop overlay, touch long-press, pinch and gamepad focus.
- OS close button and the unsaved-changes confirmation on Windows.
- Multi-monitor DPI and fullscreen exit.
- Nested scroll wheel routing and drag auto-scroll.

Each manual row names the component that owns the API, so the check verifies a
component rather than a screen. The zero-raw-widget guard stays strict while
these checks are outstanding; a manual item is not a licence to bypass
`components/`.
