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
/// body text so it fits over the `[ ]` it replaces.
const CSS: &str = "
checkbutton.task-checkbox { padding: 0; margin: 0; min-width: 0; min-height: 0; }
checkbutton.task-checkbox > check {
    min-width: 12px; min-height: 12px; margin: 0; padding: 0;
    -gtk-icon-size: 10px; border-radius: 3px;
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

struct Shared {
    editor: gtk::TextView,
    /// Pools of widgets, never removed: removing an overlay from a text view
    /// left it on screen. Widget `i` shows the `i`-th overlay of its kind; the
    /// rest are hidden.
    checkboxes: RefCell<Vec<gtk::CheckButton>>,
    bullets: RefCell<Vec<gtk::Label>>,
    /// For the visible `checkboxes`: the covered range and the task marker.
    /// For the visible `bullets`: the covered bullet. In order.
    checkbox_covers: RefCell<Vec<Range<i32>>>,
    checkbox_markers: RefCell<Vec<Range<i32>>>,
    bullet_markers: RefCell<Vec<Range<i32>>>,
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
            checkbox_covers: RefCell::default(),
            checkbox_markers: RefCell::default(),
            bullet_markers: RefCell::default(),
            reposition_pending: Cell::new(false),
        });
        // Line heights change after layout (new text, wrapping on resize): the
        // total height changes with them, so follow it.
        if let Some(adjustment) = editor.vadjustment() {
            let weak = Rc::downgrade(&shared);
            adjustment.connect_changed(move |_| {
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

    /// Shows exactly `overlays`, reusing pooled widgets and hiding the rest.
    pub fn set(&self, overlays: &[Overlay]) {
        let shared = &self.shared;
        let mut checkbox_covers = Vec::new();
        let mut checkbox_markers = Vec::new();
        let mut checked = Vec::new();
        let mut bullet_markers = Vec::new();
        for overlay in overlays {
            match overlay {
                Overlay::Checkbox { cover, marker, checked: c } => {
                    checkbox_covers.push(cover.clone());
                    checkbox_markers.push(marker.clone());
                    checked.push(*c);
                }
                Overlay::Bullet { marker } => bullet_markers.push(marker.clone()),
            }
        }

        let mut checkboxes = shared.checkboxes.take();
        while checkboxes.len() < checkbox_markers.len() {
            checkboxes.push(Shared::new_checkbox(shared));
        }
        for (i, checkbox) in checkboxes.iter().enumerate() {
            match checked.get(i) {
                Some(&checked) => {
                    checkbox.set_active(checked);
                    checkbox.set_visible(true);
                }
                None => checkbox.set_visible(false),
            }
        }

        let mut bullets = shared.bullets.take();
        while bullets.len() < bullet_markers.len() {
            let bullet = gtk::Label::new(Some("•"));
            bullet.add_css_class("list-bullet");
            shared.editor.add_overlay(&bullet, 0, 0);
            bullets.push(bullet);
        }
        for (i, bullet) in bullets.iter().enumerate() {
            bullet.set_visible(i < bullet_markers.len());
        }

        shared.checkboxes.replace(checkboxes);
        shared.bullets.replace(bullets);
        shared.checkbox_covers.replace(checkbox_covers);
        shared.checkbox_markers.replace(checkbox_markers);
        shared.bullet_markers.replace(bullet_markers);
        // Place them now (right for unchanged lines), and again after layout.
        shared.reposition();
        Shared::schedule_reposition(shared);
    }
}

impl Shared {
    fn new_checkbox(shared: &Rc<Self>) -> gtk::CheckButton {
        // Drawn only; clicks are handled by the gesture set up in `Overlays::new`.
        let checkbox = gtk::CheckButton::builder()
            .focus_on_click(false)
            .can_focus(false)
            .can_target(false)
            .build();
        checkbox.add_css_class("task-checkbox");
        shared.editor.add_overlay(&checkbox, 0, 0);
        checkbox
    }

    /// The task marker under a visible checkbox at (`x`, `y`) in `widget`'s
    /// coordinates, if any.
    #[allow(deprecated)] // `translate_coordinates`: its replacement needs GTK 4.12.
    fn checkbox_marker_at(&self, widget: &gtk::Widget, x: f64, y: f64) -> Option<Range<i32>> {
        let checkboxes = self.checkboxes.borrow().clone();
        let markers = self.checkbox_markers.borrow().clone();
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

    /// Centres each widget over its marker.
    fn reposition(&self) {
        // Cloned, so nothing is borrowed while GTK lays out text.
        let checkboxes = self.checkboxes.borrow().clone();
        let bullets = self.bullets.borrow().clone();
        let checkbox_covers = self.checkbox_covers.borrow().clone();
        let bullet_markers = self.bullet_markers.borrow().clone();
        for (widget, marker) in checkboxes.iter().zip(&checkbox_covers) {
            self.place(widget.upcast_ref(), marker);
        }
        for (widget, marker) in bullets.iter().zip(&bullet_markers) {
            self.place(widget.upcast_ref(), marker);
        }
    }

    fn place(&self, widget: &gtk::Widget, marker: &Range<i32>) {
        let buffer = self.editor.buffer();
        let start = self.editor.iter_location(&buffer.iter_at_offset(marker.start));
        let end = self.editor.iter_location(&buffer.iter_at_offset(marker.end));
        let (_, width, _, _) = widget.measure(gtk::Orientation::Horizontal, -1);
        let (_, height, _, _) = widget.measure(gtk::Orientation::Vertical, -1);
        let marker_width = if end.y() == start.y() { end.x() - start.x() } else { width };
        self.editor.move_overlay(
            widget,
            start.x() + (marker_width - width) / 2,
            start.y() + (start.height() - height) / 2,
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
