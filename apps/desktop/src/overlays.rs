//! Widgets drawn over source text in live preview (ADR-0007): task checkboxes
//! list bullets, block quote bars and horizontal rules.
//!
//! The buffer text is never changed to show them. The covered syntax (`[ ]`,
//! `[x]`, `-`) stays in the text, made transparent by the highlighter, and a
//! widget is placed over it as a text-view overlay. The widgets take no input:
//! the text view would grab a press first, move the cursor into the marker and so
//! reveal the source. A click gesture on the editor's parent, which sees presses
//! before the text view, handles clicks on checkboxes instead: it edits the marker
//! in the buffer (one undoable step), and the re-parse updates the checkbox.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::rc::Rc;

use gtk::{gdk, gio, glib};
use crate::table_preview::{self, Row, RowView, Side};
use gtk::prelude::*;

/// Adwaita's check indicator is sized for forms; shrink it to about one line of
/// body text so it fits over the `[ ]` it replaces. Transitions are off: the
/// pooled checkboxes are reused across notes, so switching notes changes their
/// state, and Adwaita's animation of that change showed as blinking.
const CSS: &str = "
checkbutton.task-checkbox { padding: 0; margin: 0; min-width: 0; min-height: 0; }
checkbutton.task-checkbox, checkbutton.task-checkbox > check {
    transition: none; animation: none;
}
checkbutton.task-checkbox > check {
    min-width: 0.875em; min-height: 0.875em; margin: 0; padding: 0;
    -gtk-icon-size: 0.75em; border-radius: 3px;
}
label.list-bullet { padding: 0; margin: 0; font-weight: bold; opacity: 0.8; }
box.note-quote-bar { background-color: currentColor; opacity: 0.32; border-radius: 2px; }
box.note-rule { background-color: currentColor; opacity: 0.24; }
";

/// What to draw over a range of the buffer (character offsets).
#[derive(Debug, Clone, PartialEq)]
pub enum Overlay {
    Table(Rc<Row>),
    /// Over `cover` (a bullet and task marker, `- [ ]`); clicking toggles the
    /// `[ ]`/`[x]` at `marker`.
    Checkbox { cover: Range<i32>, marker: Range<i32>, checked: bool },
    /// Over a `-`, `*` or `+` bullet character.
    Bullet { marker: Range<i32> },
    Quote(Range<i32>),
    Rule(Range<i32>),
}

#[derive(Clone)]
struct Bar {
    range: Range<i32>,
    orientation: gtk::Orientation,
}

#[derive(Clone, Copy)]
enum Move {
    Tab(bool),
    Vertical(bool),
}

pub struct Overlays {
    shared: Rc<Shared>,
}

/// A checkbox to draw: over `cover`; clicking toggles `marker`.
#[derive(Clone)]
struct Task {
    cover: Range<i32>,
    marker: Range<i32>,
    checked: bool,
}

/// Widgets exist only for overlays in the visible area plus one screen above and
/// below (the "window"), so a long note does not create a widget per task or
/// make GTK lay out every line to place them. Scrolling moves the window.
struct Shared {
    editor: gtk::TextView,
    /// Pools of widgets, never removed: removing an overlay from a text view
    /// left it on screen. The first ones show the overlays in the window; the
    /// rest are hidden.
    checkboxes: RefCell<Vec<gtk::CheckButton>>,
    bullets: RefCell<Vec<gtk::Label>>,
    bars: RefCell<Vec<gtk::Box>>,
    rows: RefCell<Vec<Rc<Row>>>,
    rows_pending: Cell<bool>,
    row_views: RefCell<Vec<RowView>>,
    keyboard_cell: RefCell<Option<gtk::Widget>>,
    plus: RefCell<Vec<table_preview::Plus>>,
    captions: table_preview::Captions,
    inserted: RefCell<Option<(gtk::TextBuffer, table_preview::Destination)>>,
    cell_editor: RefCell<Option<Rc<table_preview::Edit>>>,
    pending_move: Cell<Option<Move>>,
    decorations: RefCell<Vec<Bar>>,
    /// All overlays of the note, inside the window or not.
    tasks: RefCell<Vec<Task>>,
    bullet_markers: RefCell<Vec<Range<i32>>>,
    /// The task marker of each shown checkbox, in pool order.
    shown_markers: RefCell<Vec<Range<i32>>>,
    pending: RefCell<Option<gtk::TickCallbackId>>,
    scroll_after_layout: Cell<bool>,
}

impl Overlays {
    pub fn new(editor: &gtk::TextView, live: Rc<Cell<bool>>) -> Self {
        let provider = gtk::CssProvider::new();
        provider.load_from_data(&format!("{CSS}{}", table_preview::CSS));
        gtk::style_context_add_provider_for_display(
            &editor.display(),
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let shared = Rc::new(Shared {
            editor: editor.clone(),
            checkboxes: RefCell::default(),
            bullets: RefCell::default(),
            bars: RefCell::default(),
            rows: RefCell::default(),
            rows_pending: Cell::new(false),
            row_views: RefCell::default(),
            keyboard_cell: RefCell::default(),
            plus: RefCell::default(),
            captions: table_preview::Captions::new(editor),
            inserted: RefCell::default(),
            cell_editor: RefCell::default(),
            pending_move: Cell::new(None),
            decorations: RefCell::default(),
            tasks: RefCell::default(),
            bullet_markers: RefCell::default(),
            shown_markers: RefCell::default(),
            pending: RefCell::default(),
            scroll_after_layout: Cell::new(false),
        });
        // A resize can change rule widths without changing the note height.
        if let Some(adjustment) = editor.hadjustment() {
            let weak = Rc::downgrade(&shared);
            adjustment.connect_page_size_notify(move |_| {
                if let Some(shared) = weak.upgrade() {
                    Shared::schedule_reposition(&shared);
                }
            });
        }
        // Line heights change after layout (new text, wrapping on resize): the
        // total height changes with them, so follow it. Scrolling moves the window.
        if let Some(adjustment) = editor.vadjustment() {
            let weak = Rc::downgrade(&shared);
            adjustment.connect_changed(move |_| {
                if let Some(shared) = weak.upgrade() {
                    Shared::schedule_reposition(&shared);
                }
            });
            // At startup the text is laid out before the view has its height, and
            // the height alone can change later without `changed`. Nothing is
            // placed until then.
            let weak = Rc::downgrade(&shared);
            adjustment.connect_page_size_notify(move |_| {
                if let Some(shared) = weak.upgrade() {
                    Shared::schedule_reposition(&shared);
                }
            });
            let weak = Rc::downgrade(&shared);
            adjustment.connect_value_changed(move |_| {
                if let Some(shared) = weak.upgrade() {
                    Shared::schedule_reposition(&shared);
                }
            });
        }
        // Capture phase on an ancestor runs before the text view's own gestures.
        let click = gtk::GestureClick::new();
        click.set_button(gdk::BUTTON_PRIMARY);
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let target: gtk::Widget = editor.parent().unwrap_or_else(|| editor.clone().upcast());
        let weak = Rc::downgrade(&shared);
        let target_in_handler = target.clone();
        let margin = Rc::new(RefCell::new(None));
        let pressed = Rc::clone(&margin);
        click.connect_pressed(move |gesture, _, x, y| {
            pressed.take();
            let Some(shared) = weak.upgrade() else { return };
            // The capture controller can also see the scrolled window's scrollbars.
            if let Some(hit) = target_in_handler.pick(x, y, gtk::PickFlags::DEFAULT)
                && &hit != shared.editor.upcast_ref::<gtk::Widget>() && !hit.is_ancestor(&shared.editor)
            {
                return;
            }
            let active = shared.cell_editor.borrow().clone();
            if let Some(edit) = active {
                #[allow(deprecated)]
                if let Some((px, py)) = target_in_handler.translate_coordinates(&edit.field, x, y)
                    && edit.field.contains(px, py)
                {
                    return;
                }
            }
            let buttons = shared.plus.borrow().clone();
            if let Some(plus) = buttons.iter().find(|plus| plus.hit(&target_in_handler, x, y)) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                plus.button.emit_clicked();
                return;
            }
            let views = shared.row_views.borrow().clone();
            let pending = shared.rows_pending.get();
            if !pending && shared.editor.is_editable()
                && let Some(target) = views.iter().find_map(|view| view.hit(&target_in_handler, x, y))
            {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                shared.start_edit(target);
                return;
            }
            // Never let GtkTextView resolve a gutter click against the
            // compressed source line. Its two ends can be less than a pixel apart.
            if let Some(row) = views.iter().find_map(|view| view.row_at_y(&target_in_handler, y)) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                if !pending {
                    pressed.replace(Some(row));
                }
                shared.finish_edit(false);
                let buffer = shared.editor.buffer();
                if buffer.has_selection() {
                    buffer.place_cursor(&buffer.iter_at_mark(&buffer.get_insert()));
                }
                if let Some(root) = shared.editor.root() {
                    root.set_focus(None::<&gtk::Widget>);
                }
                return;
            }
            shared.finish_edit(false);
            if let Some(marker) = shared.checkbox_marker_at(&target_in_handler, x, y) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                toggle_marker(&shared.editor.buffer(), marker);
            }
        });
        // A drag from either margin selects complete rows. A single press
        // leaves the document caret untouched and no text widget focused.
        let drag = gtk::GestureDrag::new();
        drag.set_button(gdk::BUTTON_PRIMARY);
        drag.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&shared);
        drag.connect_drag_update(move |gesture, _, dy| {
            let Some(shared) = weak.upgrade() else { return };
            let Some(first) = margin.borrow().clone() else { return };
            if dy.abs() < 5.0 && !shared.editor.buffer().has_selection() {
                return;
            }
            let Some((_, y)) = gesture.start_point() else { return };
            let Some(parent) = gesture.widget() else { return };
            let views = shared.row_views.borrow().clone();
            let Some(last) = views.iter().find_map(|view| view.row_at_y(&parent, y + dy)) else { return };
            let Some((insert, bound)) = first.drag_offsets(&last) else { return };
            let buffer = shared.editor.buffer();
            if !shared.editor.has_focus() {
                shared.editor.grab_focus();
            }
            if buffer.cursor_position() == insert && buffer.iter_at_mark(&buffer.selection_bound()).offset() == bound {
                return;
            }
            buffer.select_range(&buffer.iter_at_offset(insert), &buffer.iter_at_offset(bound));
        });
        target.add_controller(drag.clone());
        target.add_controller(click.clone());
        drag.group_with(&click);
        let weak = Rc::downgrade(&shared);
        editor.connect_has_focus_notify(move |_| {
            if let Some(shared) = weak.upgrade() {
                shared.update_keyboard_cell();
            }
        });

        // Only intercept document keystrokes. A focused cell has its own GTK
        // input method, selection and editing shortcuts.
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(&shared);
        keys.connect_key_pressed(move |controller, key, _, modifiers| {
            let Some(shared) = weak.upgrade() else { return glib::Propagation::Proceed };
            let editor = &shared.editor;
            if !live.get() || !editor.has_focus() || !editor.is_editable() {
                return glib::Propagation::Proceed;
            }
            let mods = modifiers & gtk::accelerator_get_default_mod_mask();
            let buffer = editor.buffer();
            if buffer.has_selection() {
                if mods.is_empty() && matches!(key, gdk::Key::Delete | gdk::Key::KP_Delete | gdk::Key::BackSpace)
                    && table_preview::delete_selection(&buffer)
                {
                    editor.scroll_mark_onscreen(&buffer.get_insert());
                    return glib::Propagation::Stop;
                }
                return glib::Propagation::Proceed;
            }
            let typing = (mods - gdk::ModifierType::SHIFT_MASK).is_empty()
                && (key.to_unicode().is_some_and(|c| !c.is_control())
                    || key == gdk::Key::Multi_key
                    || key.name().is_some_and(|name| name.starts_with("dead_")));
            let paste = (mods == gdk::ModifierType::CONTROL_MASK && key == gdk::Key::v)
                || (mods == gdk::ModifierType::SHIFT_MASK && key == gdk::Key::Insert);
            if !(typing || paste) {
                return glib::Propagation::Proceed;
            }
            let offset = buffer.cursor_position();
            let target = if shared.rows_pending.get() {
                table_preview::fresh_cursor_target(&buffer, offset)
            } else {
                table_preview::cursor_target(&shared.rows.borrow(), offset)
            };
            let Some(target) = target else { return glib::Propagation::Proceed };
            shared.start_edit(target);
            let active = shared.cell_editor.borrow().clone();
            if let Some(edit) = active {
                // Forward the original event so composition and keyboard layouts
                // work exactly as they do after clicking the cell.
                if !controller.forward(&edit.field)
                    && typing && let Some(ch) = key.to_unicode().filter(|c| !c.is_control())
                {
                    let mut pos = edit.field.position();
                    edit.field.insert_text(&ch.to_string(), &mut pos);
                    edit.field.set_position(pos);
                }
            }
            glib::Propagation::Stop
        });
        editor.add_controller(keys);
        let overlays = Self { shared };
        overlays.watch_selection(&editor.buffer());
        overlays
    }

    /// Either endpoint can move without a text change. Paint immediately so
    /// selection tracking never waits for a large note's deferred restyle.
    pub fn watch_selection(&self, buffer: &gtk::TextBuffer) {
        let weak = Rc::downgrade(&self.shared);
        buffer.connect_mark_set(move |buffer, _, mark| {
            let Some(shared) = weak.upgrade() else { return };
            if shared.rows.borrow().is_empty() {
                return;
            }
            if (mark == &buffer.get_insert() || mark == &buffer.selection_bound())
                && shared.editor.buffer() == *buffer
            {
                let views = shared.row_views.borrow().clone();
                shared.update_selection(&views);
                shared.update_keyboard_cell();
            }
        });
    }

    /// A check, usable later, for whether no move of the widgets is pending.
    pub fn settled_probe(&self) -> impl Fn() -> bool + 'static {
        let shared = Rc::clone(&self.shared);
        move || shared.pending.borrow().is_none()
    }

    pub fn invalidate_positions(&self) {
        let internal = self.shared.cell_editor.borrow().as_ref().is_some_and(|edit| edit.writing.get());
        if !internal {
            self.shared.finish_edit(false);
        }
        self.invalidate_layout();
    }

    pub fn invalidate_layout(&self) {
        self.shared.cancel_pending();
        let buffer = self.shared.editor.buffer();
        let switched = self.shared.cell_editor.borrow().as_ref().is_some_and(|edit| edit.buffer != buffer);
        if switched {
            self.shared.finish_edit(false);
            let _ = self.shared.inserted.take();
        }
        if !self.shared.rows.borrow().is_empty() {
            self.shared.rows_pending.set(true);
        }
        self.shared.rows.borrow_mut().clear();
        self.shared.scroll_after_layout.set(false);
        self.shared.tasks.borrow_mut().clear();
        self.shared.bullet_markers.borrow_mut().clear();
        self.shared.decorations.borrow_mut().clear();
        self.shared.shown_markers.borrow_mut().clear();
    }

    pub fn clear(&self) {
        self.invalidate_positions();
        self.shared.rows_pending.set(false);
        self.shared.editor.remove_css_class("md-grid-selection");
        self.shared.update_keyboard_cell();
        let _ = self.shared.inserted.take();
        self.shared.hide_controls();
        let mut views = self.shared.row_views.take();
        for view in &mut views {
            view.hide();
        }
        self.shared.row_views.replace(views);
        let checkboxes = self.shared.checkboxes.borrow().clone();
        let bullets = self.shared.bullets.borrow().clone();
        let bars = self.shared.bars.borrow().clone();
        for checkbox in checkboxes {
            checkbox.set_visible(false);
        }
        for bullet in bullets {
            bullet.set_visible(false);
        }
        for bar in bars {
            bar.set_visible(false);
        }
    }

    pub fn scroll_after_layout(&self) {
        self.shared.scroll_after_layout.set(true);
        Shared::schedule_reposition(&self.shared);
    }

    /// Shows exactly `overlays` (those in the window), reusing pooled widgets.
    pub fn set(&self, overlays: &[Overlay]) {
        if overlays.is_empty() {
            self.clear();
            return;
        }
        let mut rows = Vec::new();
        let mut tasks = Vec::new();
        let mut bullet_markers = Vec::new();
        let mut decorations = Vec::new();
        for overlay in overlays {
            match overlay {
                Overlay::Table(row) => rows.push(Rc::clone(row)),
                Overlay::Checkbox { cover, marker, checked } => {
                    tasks.push(Task { cover: cover.clone(), marker: marker.clone(), checked: *checked });
                }
                Overlay::Bullet { marker } => bullet_markers.push(marker.clone()),
                Overlay::Quote(range) => decorations.push(Bar {
                    range: range.clone(),
                    orientation: gtk::Orientation::Vertical,
                }),
                Overlay::Rule(range) => decorations.push(Bar {
                    range: range.clone(),
                    orientation: gtk::Orientation::Horizontal,
                }),
            }
        }
        // Hide newly revealed markers before the next layout frame. Moving
        // the remaining widgets still waits for the new text geometry.
        let hidden: Vec<_> = {
            let markers = self.shared.shown_markers.borrow();
            let widgets = self.shared.checkboxes.borrow();
            markers.iter().zip(widgets.iter())
                .filter(|(marker, _)| tasks.binary_search_by_key(&marker.start, |task| task.marker.start).is_err())
                .map(|(_, widget)| widget.clone())
                .collect()
        };
        for widget in hidden {
            widget.set_visible(false);
        }
        let mut views = self.shared.row_views.take();
        for view in &mut views {
            view.refresh(&rows);
        }
        if rows.is_empty() {
            self.shared.hide_controls();
        }
        self.shared.rows.replace(rows);
        self.shared.update_selection(&views);
        self.shared.row_views.replace(views);
        self.shared.rows_pending.set(false);
        self.shared.update_keyboard_cell();
        if let Some(movement) = self.shared.pending_move.take() {
            let weak = Rc::downgrade(&self.shared);
            glib::idle_add_local_once(move || {
                if let Some(shared) = weak.upgrade() {
                    shared.navigate(movement);
                }
            });
        }
        self.shared.tasks.replace(tasks);
        self.shared.bullet_markers.replace(bullet_markers);
        self.shared.decorations.replace(decorations);
        // Tag changes invalidate line geometry. Query it after layout, never
        // synchronously in the middle of a restyle.
        Shared::schedule_reposition(&self.shared);
    }
}

impl Shared {
    fn update_selection(&self, views: &[RowView]) {
        let selection = self.editor.buffer().selection_bounds().and_then(|(start, end)| {
            let range = start.offset()..end.offset();
            table_preview::grid_selection(&self.rows.borrow(), range)
        });
        if selection.is_some() {
            self.editor.add_css_class("md-grid-selection");
        } else {
            self.editor.remove_css_class("md-grid-selection");
        }
        for view in views {
            view.show_selection(selection.as_ref());
        }
    }

    fn update_keyboard_cell(&self) {
        let buffer = self.editor.buffer();
        let target = if self.editor.has_focus() && !buffer.has_selection() {
            let offset = buffer.cursor_position();
            table_preview::cursor_target(&self.rows.borrow(), offset)
        } else {
            None
        };
        let label = target.as_ref().and_then(|target| {
            let views = self.row_views.borrow().clone();
            views.iter().find_map(|view| view.keyboard_cell(target))
        });
        if target.is_some() {
            self.editor.add_css_class("md-grid-caret");
        } else {
            self.editor.remove_css_class("md-grid-caret");
        }
        let previous = self.keyboard_cell.replace(label.clone());
        if previous != label {
            if let Some(widget) = previous {
                widget.remove_css_class("md-keyboard-cell");
            }
            if let Some(widget) = label {
                widget.add_css_class("md-keyboard-cell");
            }
        }
    }

    fn hide_controls(&self) {
        self.captions.hide();
        let buttons = self.plus.borrow().clone();
        for plus in buttons {
            plus.hide();
        }
    }

    fn show_controls(self: &Rc<Self>, edit: &table_preview::Edit) {
        let mut buttons = self.plus.take();
        if buttons.is_empty() {
            for side in [Side::Above, Side::Below, Side::Left, Side::Right] {
                let weak = Rc::downgrade(self);
                buttons.push(table_preview::Plus::new(&self.editor, side, move |cell, side| {
                    if let Some(shared) = weak.upgrade() {
                        shared.edit_table(cell.insertion(side));
                    }
                }));
            }
        }
        let last = edit.last_row(&self.rows.borrow());
        let bounds = table_preview::Boundaries::new(&self.editor, edit, last.as_deref());
        self.captions.place(&self.editor, &bounds);
        for button in &buttons {
            button.place(&self.editor, edit, &bounds);
        }
        self.plus.replace(buttons);
    }

    fn edit_table(&self, change: (vibemata_core::markdown::TableEdit, table_preview::Destination)) {
        if !self.editor.is_editable() {
            return;
        }
        self.finish_edit(false);
        let buffer = self.editor.buffer();
        let destination = table_preview::apply(&buffer, change);
        self.inserted.replace(destination.map(|target| (buffer, target)));
    }

    fn finish_edit(&self, focus_editor: bool) {
        self.pending_move.set(None);
        let Some(edit) = self.cell_editor.take() else { return };
        self.hide_controls();
        edit.field.set_visible(false);
        self.editor.remove(&edit.field);
        if focus_editor {
            self.editor.grab_focus();
        }
    }

    fn navigate(self: &Rc<Self>, movement: Move) {
        let Some(edit) = self.cell_editor.borrow().clone() else { return };
        if self.rows.borrow().is_empty() {
            self.pending_move.set(Some(movement));
            return;
        }
        let target = match movement {
            Move::Tab(backwards) => edit.next(&self.rows.borrow(), backwards),
            Move::Vertical(up) => edit.vertical(&self.rows.borrow(), up),
        };
        if let Some(target) = target {
            self.start_edit(target);
        } else if matches!(movement, Move::Tab(false)) && edit.at_end() {
            self.edit_table(edit.destination().first_column().insertion(Side::Below));
        }
    }

    fn start_edit(self: &Rc<Self>, target: table_preview::Target) {
        self.finish_edit(false);
        let buffer = self.editor.buffer();
        if buffer.has_selection() {
            buffer.place_cursor(&buffer.iter_at_mark(&buffer.get_insert()));
        }
        let edit = table_preview::Edit::new(&self.editor, target);
        self.cell_editor.replace(Some(Rc::clone(&edit)));
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, mods| {
            let Some(shared) = weak.upgrade() else { return glib::Propagation::Proceed };
            let shift = mods.contains(gdk::ModifierType::SHIFT_MASK);
            if shift && mods.contains(gdk::ModifierType::ALT_MASK) {
                let side = match key {
                    gdk::Key::Up => Side::Above,
                    gdk::Key::Down => Side::Below,
                    gdk::Key::Left => Side::Left,
                    gdk::Key::Right => Side::Right,
                    _ => return glib::Propagation::Proceed,
                };
                let cell = shared.cell_editor.borrow().as_ref().map(|edit| edit.destination());
                if let Some(cell) = cell {
                    shared.edit_table(cell.insertion(side));
                }
                return glib::Propagation::Stop;
            }
            match key {
                gdk::Key::Escape => {
                    let edit = shared.cell_editor.borrow().clone();
                    if let Some(edit) = edit {
                        edit.revert();
                    }
                    shared.finish_edit(true);
                }
                gdk::Key::Return | gdk::Key::KP_Enter => shared.navigate(Move::Vertical(shift)),
                gdk::Key::Up | gdk::Key::Down if !shift => shared.navigate(Move::Vertical(key == gdk::Key::Up)),
                gdk::Key::Tab | gdk::Key::ISO_Left_Tab => {
                    shared.navigate(Move::Tab(key == gdk::Key::ISO_Left_Tab || shift));
                }
                _ => return glib::Propagation::Proceed,
            }
            glib::Propagation::Stop
        });
        edit.field.add_controller(keys);
        let actions = gio::SimpleActionGroup::new();
        let menu = gio::Menu::new();
        let cell = edit.destination();
        for (name, label, change) in [
            ("above", "Insert Row Above", Some(cell.insertion(Side::Above))),
            ("below", "Insert Row Below", Some(cell.insertion(Side::Below))),
            ("left", "Insert Column Left", Some(cell.insertion(Side::Left))),
            ("right", "Insert Column Right", Some(cell.insertion(Side::Right))),
            ("delete-row", "Delete Row", edit.delete_row()),
            ("delete-column", "Delete Column", edit.delete_column()),
        ] {
            let action = gio::SimpleAction::new(name, None);
            action.set_enabled(change.is_some());
            let weak = Rc::downgrade(self);
            action.connect_activate(move |_, _| {
                if let (Some(shared), Some(change)) = (weak.upgrade(), change) {
                    shared.edit_table(change);
                }
            });
            actions.add_action(&action);
            menu.append(Some(label), Some(&format!("table.{name}")));
        }
        edit.field.insert_action_group("table", Some(&actions));
        edit.field.set_extra_menu(Some(&menu));
        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        let active = Rc::downgrade(&edit);
        focus.connect_leave(move |_| {
            let Some(shared) = weak.upgrade() else { return };
            let Some(edit) = active.upgrade() else { return };
            let current = shared.cell_editor.borrow().as_ref().is_some_and(|e| Rc::ptr_eq(e, &edit));
            if current {
                shared.finish_edit(false);
            }
        });
        edit.field.add_controller(focus);
        edit.reveal(&self.editor);
        edit.focus();
        self.show_controls(&edit);
    }

    fn new_checkbox(&self) -> gtk::CheckButton {
        // Drawn only; clicks are handled by the gesture set up in `Overlays::new`.
        let checkbox = gtk::CheckButton::builder()
            .focus_on_click(false)
            .can_focus(false)
            .can_target(false)
            .build();
        checkbox.add_css_class("task-checkbox");
        self.editor.add_overlay(&checkbox, 0, 0);
        checkbox
    }

    fn new_bullet(&self) -> gtk::Label {
        let bullet = gtk::Label::new(Some("•"));
        bullet.set_can_target(false);
        bullet.add_css_class("list-bullet");
        self.editor.add_overlay(&bullet, 0, 0);
        bullet
    }

    /// The task marker under a shown checkbox at (`x`, `y`) in `widget`'s
    /// coordinates, if any.
    #[allow(deprecated)] // `translate_coordinates`: its replacement needs GTK 4.12.
    fn checkbox_marker_at(&self, widget: &gtk::Widget, x: f64, y: f64) -> Option<Range<i32>> {
        let checkboxes = self.checkboxes.borrow().clone();
        let markers = self.shown_markers.borrow().clone();
        checkboxes.iter().zip(markers).find_map(|(checkbox, marker)| {
            let (cx, cy) = widget.translate_coordinates(checkbox, x, y)?;
            (checkbox.is_visible() && checkbox.contains(cx, cy)).then_some(marker)
        })
    }

    fn cancel_pending(&self) {
        let pending = self.pending.take();
        if let Some(id) = pending {
            id.remove();
        }
    }

    fn has_overlays(&self) -> bool {
        !self.rows.borrow().is_empty()
            || !self.tasks.borrow().is_empty()
            || !self.bullet_markers.borrow().is_empty()
            || !self.decorations.borrow().is_empty()
    }

    fn schedule_reposition(shared: &Rc<Self>) {
        if shared.pending.borrow().is_some()
            || (!shared.scroll_after_layout.get() && !shared.has_overlays())
        {
            return;
        }
        let weak = Rc::downgrade(shared);
        // `add_tick_callback` takes an `Fn` closure, so count in a `Cell`.
        let ticks = Cell::new(0u8);
        let id = shared.editor.add_tick_callback(move |editor, _| {
            ticks.set(ticks.get() + 1);
            if ticks.get() < 2 {
                return glib::ControlFlow::Continue;
            }
            let Some(shared) = weak.upgrade() else { return glib::ControlFlow::Break };
            shared.pending.take();
            if shared.scroll_after_layout.take() {
                editor.scroll_mark_onscreen(&editor.buffer().get_insert());
            }
            if shared.has_overlays() {
                shared.reposition();
            }
            glib::ControlFlow::Break
        });
        shared.pending.replace(Some(id));
    }

    /// Whether the view has its size yet. Before that (at startup), positions are
    /// wrong, and widgets placed then were not drawn until hidden and shown again.
    fn laid_out(&self) -> bool {
        self.editor.width() > 0 && self.editor.vadjustment().is_some_and(|adjustment| adjustment.page_size() > 0.0)
    }

    /// Character range from one screen above the view to one screen below it.
    fn window(&self) -> (i32, i32) {
        let Some(adjustment) = self.editor.vadjustment() else { return (0, i32::MAX) };
        let (value, page) = (adjustment.value(), adjustment.page_size().max(1.0));
        let start = self.editor.line_at_y((value - page).max(0.0) as i32).0.offset();
        let mut end = self.editor.line_at_y((value + 2.0 * page) as i32).0;
        if !end.ends_line() {
            end.forward_to_line_end();
        }
        (start, end.offset())
    }

    /// Shows a widget, centred over its marker, for each overlay in the window,
    /// and hides the unused pooled widgets.
    /// Nothing is placed before the view has its size; its height changing
    /// schedules this again (see `Overlays::new`).
    fn reposition(self: &Rc<Self>) {
        if !self.laid_out() {
            crate::profile::note(|| "      place nothing: view not laid out yet".to_string());
            return;
        }
        let started = std::time::Instant::now();
        let (from, to) = self.window();
        let length = self.editor.buffer().char_count();
        let in_window = |range: &Range<i32>| range.end <= length && range.end >= from && range.start <= to;
        let tasks: Vec<Task> = self.tasks.borrow().iter().filter(|task| in_window(&task.cover)).cloned().collect();
        let bullet_markers: Vec<Range<i32>> =
            self.bullet_markers.borrow().iter().filter(|marker| in_window(marker)).cloned().collect();

        // Taken out, so nothing is borrowed while GTK lays out text.
        let mut checkboxes = self.checkboxes.take();
        while checkboxes.len() < tasks.len() {
            checkboxes.push(self.new_checkbox());
        }
        for (i, checkbox) in checkboxes.iter().enumerate() {
            match tasks.get(i) {
                Some(task) => {
                    checkbox.set_active(task.checked);
                    // Centred over the whole cover, but vertically on the character
                    // after `]`: the bullet and marker under it are shrunk and sit
                    // low in the line.
                    self.place(checkbox.upcast_ref(), &task.cover, task.marker.end);
                }
                None => checkbox.set_visible(false),
            }
        }
        let mut bullets = self.bullets.take();
        while bullets.len() < bullet_markers.len() {
            bullets.push(self.new_bullet());
        }
        for (i, bullet) in bullets.iter().enumerate() {
            match bullet_markers.get(i) {
                Some(marker) => {
                    self.place(bullet.upcast_ref(), marker, marker.start);
                }
                None => bullet.set_visible(false),
            }
        }
        self.checkboxes.replace(checkboxes);
        self.bullets.replace(bullets);
        let decorations: Vec<_> = self.decorations.borrow().iter().filter(|bar| in_window(&bar.range)).cloned().collect();
        self.place_bars(&decorations);
        let rows: Vec<_> = self.rows.borrow().iter().filter(|row| in_window(&row.range)).cloned().collect();
        let mut views = self.row_views.take();
        while views.len() < rows.len() {
            views.push(RowView::new(&self.editor));
        }
        for (index, view) in views.iter_mut().enumerate() {
            if let Some(row) = rows.get(index) {
                view.place(&self.editor, row);
            } else {
                view.hide();
            }
        }
        self.update_selection(&views);
        self.row_views.replace(views);
        self.update_keyboard_cell();
        if let Some((buffer, destination)) = self.inserted.take()
            && self.editor.buffer() == buffer
        {
            let target = destination.target(&self.rows.borrow());
            if let Some(target) = target {
                self.start_edit(target);
            }
        }
        let active = self.cell_editor.borrow().clone();
        if let Some(edit) = active {
            edit.place(&self.editor);
            self.show_controls(&edit);
        }
        crate::profile::note(|| {
            let adjustment = self.editor.vadjustment();
            format!(
                "      place {} checkboxes, {} bullets (of {}, {}) in chars {from}..{to}: {:.1} ms \
                 [mapped={} width={} page={:.0} upper={:.0}]",
                tasks.len(),
                bullet_markers.len(),
                self.tasks.borrow().len(),
                self.bullet_markers.borrow().len(),
                started.elapsed().as_secs_f64() * 1000.0,
                self.editor.is_mapped(),
                self.editor.width(),
                adjustment.as_ref().map_or(-1.0, gtk::Adjustment::page_size),
                adjustment.as_ref().map_or(-1.0, gtk::Adjustment::upper),
            )
        });
        self.shown_markers.replace(tasks.into_iter().map(|task| task.marker).collect());
    }

    fn place_bars(&self, decorations: &[Bar]) {
        let mut bars = self.bars.take();
        let buffer = self.editor.buffer();
        let left = self.editor.left_margin();
        for (i, bar) in decorations.iter().enumerate() {
            let start = buffer.iter_at_offset(bar.range.start);
            let (class, x, y, width, height) = if bar.orientation == gtk::Orientation::Vertical {
                let (top, _) = self.editor.line_yrange(&start);
                let (last, height) = self.editor.line_yrange(&buffer.iter_at_offset(bar.range.end - 1));
                ("note-quote-bar", left, top + 2, 3, (last + height - top - 4).max(1))
            } else {
                let pos = self.editor.iter_location(&start);
                let width = self.editor.width() - self.editor.right_margin() - pos.x();
                ("note-rule", pos.x(), pos.y() + pos.height() / 2, width.max(1), 1)
            };
            if bars.len() == i {
                let bar = gtk::Box::builder().can_target(false).build();
                self.editor.add_overlay(&bar, 0, 0);
                bars.push(bar);
            }
            let bar = &bars[i];
            bar.set_css_classes(&[class]);
            bar.set_size_request(width, height);
            self.editor.move_overlay(bar, x, y);
            bar.set_visible(true);
        }
        for bar in &bars[decorations.len()..] {
            bar.set_visible(false);
        }
        self.bars.replace(bars);
    }

    /// Centres `widget` horizontally over `range` and vertically on the
    /// character at `vertical`.
    fn place(&self, widget: &gtk::Widget, range: &Range<i32>, vertical: i32) {
        let buffer = self.editor.buffer();
        let start = self.editor.iter_location(&buffer.iter_at_offset(range.start));
        let end = self.editor.iter_location(&buffer.iter_at_offset(range.end));
        let line = self.editor.iter_location(&buffer.iter_at_offset(vertical));
        // A hidden pooled widget can measure as zero and end up covering
        // the caret at the right edge of the marker when shown again.
        widget.set_visible(true);
        let (_, width, _, _) = widget.measure(gtk::Orientation::Horizontal, -1);
        let (_, height, _, _) = widget.measure(gtk::Orientation::Vertical, -1);
        let range_width = if end.y() == start.y() { end.x() - start.x() } else { width };
        self.editor.move_overlay(
            widget,
            start.x() + (range_width - width) / 2,
            line.y() + (line.height() - height) / 2,
        );
    }
}

/// Switches `[ ]` to `[x]` or back, as one undoable edit. Does nothing if the
/// text at `marker` is no longer a task marker.
fn toggle_marker(buffer: &gtk::TextBuffer, marker: Range<i32>) {
    let opening = buffer.iter_at_offset(marker.start);
    let mut state = buffer.iter_at_offset(marker.start + 1);
    let closing = buffer.iter_at_offset(marker.start + 2);
    if opening.char() != '[' || closing.char() != ']' || marker.end - marker.start != 3 {
        return;
    }
    let replacement = if state.char() == ' ' { "x" } else { " " };
    let mut after = closing;
    buffer.begin_user_action();
    buffer.delete(&mut state, &mut after);
    buffer.insert(&mut state, replacement);
    buffer.end_user_action();
}
