//! Widgets drawn over source text in live preview (ADR-0007): task checkboxes
//! and list bullets.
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

use gtk::{gdk, glib};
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
label.list-bullet { padding: 0; margin: 0; }
";

/// What to draw over a range of the buffer (character offsets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
    /// Over `cover` (a bullet and task marker, `- [ ]`); clicking toggles the
    /// `[ ]`/`[x]` at `marker`.
    Checkbox { cover: Range<i32>, marker: Range<i32>, checked: bool },
    /// Over a `-`, `*` or `+` bullet character.
    Bullet { marker: Range<i32> },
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
    /// All overlays of the note, inside the window or not.
    tasks: RefCell<Vec<Task>>,
    bullet_markers: RefCell<Vec<Range<i32>>>,
    /// The task marker of each shown checkbox, in pool order.
    shown_markers: RefCell<Vec<Range<i32>>>,
    reposition_pending: Cell<bool>,
}

impl Overlays {
    pub fn new(editor: &gtk::TextView) -> Self {
        let provider = gtk::CssProvider::new();
        provider.load_from_data(CSS);
        gtk::style_context_add_provider_for_display(
            &editor.display(),
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let shared = Rc::new(Shared {
            editor: editor.clone(),
            checkboxes: RefCell::default(),
            bullets: RefCell::default(),
            tasks: RefCell::default(),
            bullet_markers: RefCell::default(),
            shown_markers: RefCell::default(),
            reposition_pending: Cell::new(false),
        });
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
        click.connect_pressed(move |gesture, _, x, y| {
            let Some(shared) = weak.upgrade() else { return };
            if let Some(marker) = shared.checkbox_marker_at(&target_in_handler, x, y) {
                gesture.set_state(gtk::EventSequenceState::Claimed);
                toggle_marker(&shared.editor.buffer(), marker);
            }
        });
        target.add_controller(click);
        Self { shared }
    }

    /// A check, usable later, for whether no move of the widgets is pending.
    pub fn settled_probe(&self) -> impl Fn() -> bool + 'static {
        let shared = Rc::clone(&self.shared);
        move || !shared.reposition_pending.get()
    }

    pub fn invalidate_positions(&self) {
        self.shared.tasks.borrow_mut().clear();
        self.shared.bullet_markers.borrow_mut().clear();
        self.shared.shown_markers.borrow_mut().clear();
    }

    /// Shows exactly `overlays` (those in the window), reusing pooled widgets.
    pub fn set(&self, overlays: &[Overlay]) {
        let mut tasks = Vec::new();
        let mut bullet_markers = Vec::new();
        for overlay in overlays {
            match overlay {
                Overlay::Checkbox { cover, marker, checked } => {
                    tasks.push(Task { cover: cover.clone(), marker: marker.clone(), checked: *checked });
                }
                Overlay::Bullet { marker } => bullet_markers.push(marker.clone()),
            }
        }
        self.shared.tasks.replace(tasks);
        self.shared.bullet_markers.replace(bullet_markers);
        // Tag changes invalidate line geometry. Query it after layout, never
        // synchronously in the middle of a restyle.
        Shared::schedule_reposition(&self.shared);
    }
}

impl Shared {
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

    fn schedule_reposition(shared: &Rc<Self>) {
        if shared.reposition_pending.replace(true) {
            return;
        }
        let shared = Rc::clone(shared);
        // `add_tick_callback` takes an `Fn` closure, so count in a `Cell`.
        let ticks = Cell::new(0u8);
        let editor = shared.editor.clone();
        let _ = editor.add_tick_callback(move |_, _| {
            ticks.set(ticks.get() + 1);
            if ticks.get() < 2 {
                return glib::ControlFlow::Continue;
            }
            shared.reposition_pending.set(false);
            shared.reposition();
            glib::ControlFlow::Break
        });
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
    fn reposition(&self) {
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
                    checkbox.set_visible(true);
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
                    bullet.set_visible(true);
                }
                None => bullet.set_visible(false),
            }
        }
        self.checkboxes.replace(checkboxes);
        self.bullets.replace(bullets);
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

    /// Centres `widget` horizontally over `range` and vertically on the
    /// character at `vertical`.
    fn place(&self, widget: &gtk::Widget, range: &Range<i32>, vertical: i32) {
        let buffer = self.editor.buffer();
        let start = self.editor.iter_location(&buffer.iter_at_offset(range.start));
        let end = self.editor.iter_location(&buffer.iter_at_offset(range.end));
        let line = self.editor.iter_location(&buffer.iter_at_offset(vertical));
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
