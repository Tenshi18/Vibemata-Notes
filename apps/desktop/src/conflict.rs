//! Dialog for resolving a conflict between unsaved edits and a note that was
//! changed or removed on disk by another app or device.

use std::rc::Rc;

use adw::prelude::*;

#[derive(Debug, Clone, Copy)]
pub enum Resolution {
    /// Write the edits to disk, replacing the disk version (or recreating the file).
    KeepMine,
    /// Discard the edits and load the disk version.
    UseDisk,
    /// Save the edits as a separate copy, then load the disk version.
    KeepBoth,
    /// Discard the edits and close the note (the file no longer exists).
    Discard,
}

/// Shows the dialog. `disk` is `None` if the file no longer exists.
pub fn present(
    parent: &impl IsA<gtk::Widget>,
    note: &str,
    mine: &str,
    disk: Option<&str>,
    on_choice: impl Fn(Resolution) + 'static,
) {
    let on_choice = Rc::new(on_choice);
    let dialog = adw::Dialog::builder()
        .title("Resolve Conflict")
        .content_width(960)
        .content_height(640)
        .build();

    let explanation = gtk::Label::builder()
        .label(match disk {
            Some(_) => format!(
                "“{note}” was changed by another app or device while you were editing it. \
                 Choose which version to keep."
            ),
            None => format!(
                "“{note}” was deleted or moved by another app or device while you were editing it."
            ),
        })
        .wrap(true)
        .xalign(0.0)
        .build();

    let columns = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .homogeneous(true)
        .vexpand(true)
        .build();
    columns.append(&text_column("Your Edits", mine));
    match disk {
        Some(text) => columns.append(&text_column("On Disk", text)),
        None => columns.append(
            &adw::StatusPage::builder()
                .icon_name("edit-delete-symbolic")
                .title("No Longer on Disk")
                .build(),
        ),
    }

    let choices = match disk {
        Some(_) => vec![
            (
                "Keep My Edits",
                "Replace the version on disk with your edits",
                Resolution::KeepMine,
                Some("destructive-action"),
            ),
            (
                "Use Disk Version",
                "Discard your edits and load the version on disk",
                Resolution::UseDisk,
                None,
            ),
            (
                "Keep Both",
                "Save your edits as a separate “conflicted copy” note, then load the version on disk",
                Resolution::KeepBoth,
                Some("suggested-action"),
            ),
        ],
        None => vec![
            (
                "Discard My Edits",
                "Close the note without saving your edits",
                Resolution::Discard,
                Some("destructive-action"),
            ),
            (
                "Recreate with My Edits",
                "Save your edits under the original name",
                Resolution::KeepMine,
                Some("suggested-action"),
            ),
        ],
    };
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Horizontal)
        .spacing(12)
        .halign(gtk::Align::End)
        .build();
    for (label, tooltip, resolution, style) in choices {
        let button = gtk::Button::builder().label(label).tooltip_text(tooltip).build();
        if let Some(style) = style {
            button.add_css_class(style);
        }
        let dialog = dialog.downgrade();
        let on_choice = Rc::clone(&on_choice);
        button.connect_clicked(move |_| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
            on_choice(resolution);
        });
        buttons.append(&button);
    }

    let body = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_top(6)
        .margin_bottom(18)
        .margin_start(18)
        .margin_end(18)
        .build();
    body.append(&explanation);
    body.append(&columns);
    body.append(&buttons);

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&adw::HeaderBar::new());
    toolbar.set_content(Some(&body));
    dialog.set_child(Some(&toolbar));
    dialog.present(Some(parent));
}

fn text_column(title: &str, text: &str) -> gtk::Box {
    let heading = gtk::Label::builder().label(title).xalign(0.0).build();
    heading.add_css_class("heading");
    let view = gtk::TextView::builder()
        .editable(false)
        .cursor_visible(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(8)
        .right_margin(8)
        .top_margin(8)
        .bottom_margin(8)
        .build();
    view.buffer().set_text(text);
    let scroll = gtk::ScrolledWindow::builder().child(&view).vexpand(true).build();
    scroll.add_css_class("card");
    let column = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .build();
    column.append(&heading);
    column.append(&scroll);
    column
}
