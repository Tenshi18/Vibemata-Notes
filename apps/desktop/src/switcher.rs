//! The quick switcher (Ctrl+P): find a note by its path, title or alias and
//! open it. Type to filter, move with the arrow keys, Enter opens, Escape closes.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, glib};
use vibemata_core::vault::NotePath;

/// A note offered by the switcher.
pub struct Entry {
    pub path: NotePath,
    /// Shown after the folder, for example the title or alias that matched.
    pub detail: Option<String>,
}

/// Shows the switcher over `parent`. `search` returns the notes for a query
/// (recent notes for an empty one), or a message to show instead.
pub fn present(
    parent: &impl IsA<gtk::Widget>,
    search: impl Fn(&str) -> Result<Vec<Entry>, String> + 'static,
    open: impl Fn(NotePath) + 'static,
) {
    let entry = gtk::SearchEntry::builder().placeholder_text("Go to note…").hexpand(true).build();
    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::Browse).build();
    list.add_css_class("navigation-sidebar");
    let status = gtk::Label::builder().wrap(true).margin_top(12).visible(false).build();
    status.add_css_class("dim-label");
    let scroll = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .child(&list)
        .build();
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .build();
    content.append(&entry);
    content.append(&status);
    content.append(&scroll);
    let dialog = adw::Dialog::builder()
        .title("Go to Note")
        .content_width(560)
        .content_height(440)
        .child(&content)
        .build();

    // The notes of the rows, in order.
    let shown: Rc<RefCell<Vec<NotePath>>> = Rc::default();
    let refresh = {
        let (list, status, shown) = (list.clone(), status.clone(), Rc::clone(&shown));
        move |query: &str| {
            while let Some(row) = list.first_child() {
                list.remove(&row);
            }
            let (entries, message) = match search(query) {
                Ok(entries) if entries.is_empty() && !query.trim().is_empty() => (entries, Some("No matching notes.".to_string())),
                Ok(entries) => (entries, None),
                Err(message) => (Vec::new(), Some(message)),
            };
            status.set_label(message.as_deref().unwrap_or_default());
            status.set_visible(message.is_some());
            for entry in &entries {
                list.append(&row(entry));
            }
            shown.replace(entries.into_iter().map(|entry| entry.path).collect());
            list.select_row(list.row_at_index(0).as_ref());
        }
    };
    refresh("");
    entry.connect_search_changed(move |entry| refresh(&entry.text()));

    // The note is opened once the dialog is gone. `closed` comes when its
    // closing animation starts; while the dialog was still shown, the cover
    // that hides a note settling in (`Ui::cover_editor`) did not hide it, and
    // the checkboxes were seen missing, then out of place. The dialog is
    // unmapped when it is removed at the end of the animation.
    let chosen: Rc<RefCell<Option<NotePath>>> = Rc::default();
    dialog.connect_unmap({
        let chosen = Rc::clone(&chosen);
        move |_| {
            let path = chosen.take();
            if let Some(path) = path {
                open(path);
            }
        }
    });
    let open_index = {
        let (dialog, shown) = (dialog.clone(), Rc::clone(&shown));
        move |index: i32| {
            let path = usize::try_from(index).ok().and_then(|index| shown.borrow().get(index).cloned());
            if let Some(path) = path {
                chosen.replace(Some(path));
                dialog.close();
            }
        }
    };
    list.connect_row_activated({
        let open_index = open_index.clone();
        move |_, row| open_index(row.index())
    });
    entry.connect_activate({
        let list = list.clone();
        move |_| open_index(list.selected_row().map_or(0, |row| row.index()))
    });
    // Arrow keys move through the results while typing continues in the entry.
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed({
        let (list, scroll) = (list.clone(), scroll.clone());
        move |_, key, _, _| {
            let step = match key {
                gdk::Key::Down => 1,
                gdk::Key::Up => -1,
                _ => return glib::Propagation::Proceed,
            };
            let current = list.selected_row().map_or(-1, |row| row.index());
            if let Some(row) = list.row_at_index((current + step).max(0)) {
                list.select_row(Some(&row));
                scroll_into_view(&scroll, &list, &row);
            }
            glib::Propagation::Stop
        }
    });
    entry.add_controller(keys);
    entry.connect_stop_search({
        let dialog = dialog.clone();
        move |_| {
            dialog.close();
        }
    });

    dialog.present(Some(parent));
    entry.grab_focus();
}

/// Scrolls `scroll` just enough to show `row` of `list`.
fn scroll_into_view(scroll: &gtk::ScrolledWindow, list: &gtk::ListBox, row: &gtk::ListBoxRow) {
    let Some(bounds) = row.compute_bounds(list) else { return };
    let adjustment = scroll.vadjustment();
    let (top, bottom) = (f64::from(bounds.y()), f64::from(bounds.y() + bounds.height()));
    if top < adjustment.value() {
        adjustment.set_value(top);
    } else if bottom > adjustment.value() + adjustment.page_size() {
        adjustment.set_value(bottom - adjustment.page_size());
    }
}

/// A result row: the note's name, and its folder plus any detail below.
fn row(entry: &Entry) -> gtk::ListBoxRow {
    let path = entry.path.as_path();
    let name = path.file_stem().map(|stem| stem.to_string_lossy().into_owned()).unwrap_or_default();
    let folder = entry.path.folder();
    let below: Vec<String> = [(!folder.is_root()).then(|| folder.to_string()), entry.detail.clone()]
        .into_iter()
        .flatten()
        .collect();
    let content = gtk::Box::new(gtk::Orientation::Vertical, 2);
    content.append(&gtk::Label::builder().label(name).xalign(0.0).ellipsize(gtk::pango::EllipsizeMode::End).build());
    if !below.is_empty() {
        let detail = gtk::Label::builder()
            .label(below.join(" · "))
            .xalign(0.0)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        detail.add_css_class("dim-label");
        detail.add_css_class("caption");
        content.append(&detail);
    }
    gtk::ListBoxRow::builder().child(&content).build()
}
