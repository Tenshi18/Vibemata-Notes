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
label.list-bullet { padding: 0; margin: 0; font-weight: bold; opacity: 0.8; }
box.note-quote-bar { background-color: currentColor; opacity: 0.32; border-radius: 2px; }
box.note-rule { background-color: currentColor; opacity: 0.24; }
";

/// What to draw over a range of the buffer (character offsets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Overlay {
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
            bars: RefCell::default(),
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
        move || shared.pending.borrow().is_none()
    }

    pub fn invalidate_positions(&self) {
        self.shared.cancel_pending();
        self.shared.scroll_after_layout.set(false);
        self.shared.tasks.borrow_mut().clear();
        self.shared.bullet_markers.borrow_mut().clear();
        self.shared.decorations.borrow_mut().clear();
        self.shared.shown_markers.borrow_mut().clear();
    }

    pub fn clear(&self) {
        self.invalidate_positions();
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
        let mut tasks = Vec::new();
        let mut bullet_markers = Vec::new();
        let mut decorations = Vec::new();
        for overlay in overlays {
            match overlay {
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
        self.shared.tasks.replace(tasks);
        self.shared.bullet_markers.replace(bullet_markers);
        self.shared.decorations.replace(decorations);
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
        !self.tasks.borrow().is_empty()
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
