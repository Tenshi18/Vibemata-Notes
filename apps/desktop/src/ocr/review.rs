//! Local review and explicit create-only import. No model calls during review.
use super::*;
use crate::highlight::Highlighter;
use vibemata_core::vault::{FolderPath, VaultError};

#[derive(Clone)]
struct SaveOptions {
    folder: FolderPath,
    name: String,
    topic: String,
    attach: bool,
}

pub(super) struct Review {
    options: RefCell<Option<SaveOptions>>,
    source: gtk::Picture,
    source_error: gtk::Label,
    original_size: gtk::ToggleButton,
    pub(super) buffer: gtk::TextBuffer,
    preview: gtk::ToggleButton,
    copy: gtk::Button,
    discard: gtk::Button,
    save: gtk::Button,
    highlighter: Highlighter,
    restyle_pending: Cell<bool>,
}

impl Review {
    pub(super) fn new(stack: &gtk::Stack, banner: &adw::Banner) -> Self {
        let preview = gtk::ToggleButton::with_label("Live Preview");
        let copy = gtk::Button::with_label("Copy Markdown");
        let discard = gtk::Button::with_label("Discard…");
        let save = gtk::Button::with_label("Save as Note…");
        save.add_css_class("suggested-action");
        let bar = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        bar.append(&preview);
        bar.append(&copy);
        bar.append(&gtk::Box::builder().hexpand(true).build());
        bar.append(&discard);
        bar.append(&save);

        let editor = gtk::TextView::builder()
            .wrap_mode(gtk::WrapMode::WordChar)
            .monospace(true)
            .left_margin(16)
            .right_margin(16)
            .top_margin(14)
            .bottom_margin(14)
            .build();
        let scroll = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .css_classes(["card"])
            .child(&editor)
            .build();
        let page = gtk::Box::new(gtk::Orientation::Vertical, 8);
        page.append(banner);
        page.append(&bar);
        stack.add_named(&page, Some("result"));
        let buffer = editor.buffer();
        buffer.set_enable_undo(true);
        let highlighter = Highlighter::new(&editor, adw::StyleManager::default().is_dark(), false);
        let source = gtk::Picture::builder()
            .alternative_text("Source image for OCR")
            .can_shrink(true)
            .content_fit(gtk::ContentFit::Contain)
            .build();
        let image_scroll = gtk::ScrolledWindow::builder()
            .hexpand(true)
            .vexpand(true)
            .child(&source)
            .build();
        let original_size = gtk::ToggleButton::with_label("Original Size");
        original_size.set_tooltip_text(Some("Show the image at its original size and scroll to inspect details"));
        let picture = source.clone();
        original_size.connect_toggled(move |button| {
            let original = button.is_active();
            picture.set_can_shrink(!original);
            picture.set_content_fit(if original { gtk::ContentFit::ScaleDown } else { gtk::ContentFit::Contain });
        });
        let source_error = gtk::Label::new(Some("Source image preview unavailable."));
        source_error.set_wrap(true);
        source_error.set_vexpand(true);
        let image_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        image_header.set_margin_top(8);
        image_header.set_margin_start(12);
        image_header.set_margin_end(8);
        image_header.append(&gtk::Label::builder().label("Source image").hexpand(true).xalign(0.0).build());
        image_header.append(&original_size);
        let image_panel = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(8)
            .css_classes(["card"])
            .build();
        image_panel.append(&image_header);
        image_panel.append(&source_error);
        image_panel.append(&image_scroll);
        let split = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&scroll)
            .end_child(&image_panel)
            .wide_handle(true)
            .position(550)
            .build();
        page.append(&split);
        Self {
            options: RefCell::default(),
            source,
            source_error,
            original_size,
            buffer,
            preview,
            copy,
            discard,
            save,
            highlighter,
            restyle_pending: Cell::new(false),
        }
    }

    pub(super) fn set_source(&self, image: Option<&gdk::Paintable>) {
        self.original_size.set_active(false);
        self.original_size.set_sensitive(image.is_some());
        self.source_error.set_visible(image.is_none());
        self.source.set_paintable(image);
    }

    fn text(&self) -> glib::GString {
        let (start, end) = self.buffer.bounds();
        self.buffer.text(&start, &end, true)
    }

    pub(super) fn clear(&self) {
        let _ = self.options.take();
        self.set_source(None);
        self.preview.set_active(false);
        self.buffer.set_enable_undo(false);
        self.buffer.set_text("");
        self.buffer.set_enable_undo(true);
    }
}

impl OcrWindow {
    pub(super) fn connect_review(self: &Rc<Self>) {
        let review = &self.review;
        let weak = Rc::downgrade(self);
        review.copy.connect_clicked(move |_| {
            let Some(ocr) = weak.upgrade() else { return };
            ocr.window.clipboard().set_text(&ocr.review.text());
            ocr.message("Markdown copied to clipboard.");
        });
        let weak = Rc::downgrade(self);
        review.preview.connect_toggled(move |button| {
            let Some(ocr) = weak.upgrade() else { return };
            let r = &ocr.review;
            if button.is_active() {
                r.highlighter.set_dark(adw::StyleManager::default().is_dark());
                r.highlighter.apply(&r.buffer);
            }
            r.highlighter.set_live(&r.buffer, button.is_active());
            if !button.is_active() {
                let (start, end) = r.buffer.bounds();
                r.buffer.remove_all_tags(&start, &end);
            }
        });
        let weak = Rc::downgrade(self);
        review.buffer.connect_changed(move |_| {
            let Some(ocr) = weak.upgrade() else { return };
            ocr.review.highlighter.invalidate_positions();
            if !ocr.review.preview.is_active() || ocr.review.restyle_pending.replace(true) {
                return;
            }
            let weak = Rc::downgrade(&ocr);
            glib::idle_add_local_once(move || {
                let Some(ocr) = weak.upgrade() else { return };
                let r = &ocr.review;
                r.restyle_pending.set(false);
                if r.preview.is_active() {
                    r.highlighter.apply(&r.buffer);
                }
            });
        });
        let weak = Rc::downgrade(self);
        review.buffer.connect_cursor_position_notify(move |buffer| {
            if let Some(ocr) = weak.upgrade()
                && ocr.review.preview.is_active() && !ocr.review.restyle_pending.get()
            {
                ocr.review.highlighter.update_hidden(buffer, false);
            }
        });
        let weak = Rc::downgrade(self);
        review.discard.connect_clicked(move |_| {
            if let Some(ocr) = weak.upgrade() {
                ocr.confirm_discard(false);
            }
        });
        let weak = Rc::downgrade(self);
        review.save.connect_clicked(move |_| {
            if let Some(ocr) = weak.upgrade() {
                ocr.save_dialog();
            }
        });
    }

    fn message(&self, text: &str) {
        self.toasts.add_toast(adw::Toast::builder().title(text).use_markup(false).build());
    }

    pub(super) fn confirm_discard(self: &Rc<Self>, close: bool) {
        let dialog = adw::AlertDialog::builder()
            .heading("Discard OCR Result?")
            .body("The recognized Markdown and your corrections are only in memory.")
            .default_response("cancel")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Keep Editing"), ("discard", "Discard")]);
        dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        let weak = Rc::downgrade(self);
        dialog.connect_response(Some("discard"), move |_, _| {
            let Some(ocr) = weak.upgrade() else { return };
            ocr.reviewing.set(false);
            if close {
                ocr.window.close();
            } else {
                ocr.review.clear();
                ocr.stack.set_visible_child_name("empty");
                ocr.update_controls();
            }
        });
        dialog.present(Some(&self.window));
    }

    fn save_dialog(self: &Rc<Self>) {
        let Some(ui) = self.ui.upgrade() else { return };
        let Some(root) = ui.state.borrow().vault.as_ref().map(|v| v.root().to_owned()) else {
            self.message("Open a vault in the main window, then try saving again.");
            return;
        };
        let generation = ui.security.generation.get();
        let folders: Vec<_> = std::iter::once(FolderPath::root())
            .chain(ui.state.borrow().tree.folders.iter().cloned())
            .collect();
        let labels: Vec<_> = folders.iter().map(|folder| {
            if folder.is_root() { "Top folder of the vault".to_owned() } else { folder.to_string() }
        }).collect();
        let folder = gtk::DropDown::from_strings(&labels.iter().map(String::as_str).collect::<Vec<_>>());
        let previous = self.review.options.borrow().clone();
        let current = previous.as_ref().map(|options| options.folder.clone()).unwrap_or_else(|| ui.creation_folder());
        if let Some(index) = folders.iter().position(|f| f == &current) {
            folder.set_selected(index as u32);
        }
        let filename = self.image_name.text();
        let stem = std::path::Path::new(filename.as_str()).file_stem().and_then(|s| s.to_str()).unwrap_or("Scan");
        let name = adw::EntryRow::builder().title("Note name").text(stem).build();
        let topic = adw::EntryRow::builder().title("Topic tag (optional)").build();
        let entries = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).css_classes(["boxed-list"]).build();
        entries.append(&name);
        entries.append(&topic);
        let keep = gtk::CheckButton::with_label("Attach and link the original image beside the note");
        if let Some(options) = previous {
            name.set_text(&options.name);
            topic.set_text(&options.topic);
            keep.set_active(options.attach);
        }
        let fields = gtk::Box::new(gtk::Orientation::Vertical, 12);
        fields.append(&entries);
        fields.append(&folder);
        fields.append(&keep);
        let dialog = adw::AlertDialog::builder()
            .heading("Save as New Note")
            .body(format!("Vault: {}", root.display()))
            .body_use_markup(false)
            .extra_child(&fields)
            .default_response("save")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("save", "Save")]);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        let weak = Rc::downgrade(self);
        dialog.connect_response(Some("save"), move |_, _| {
            let Some(ocr) = weak.upgrade() else { return };
            let Some(ui) = ocr.ui.upgrade() else { return };
            if !ocr.reviewing.get() || generation != ui.security.generation.get() || ui.security.busy.get() {
                ocr.message("Vault changed or busy. Check the destination and try again.");
                return;
            }
            let Some(target) = folders.get(folder.selected() as usize).cloned() else { return };
            let name = name.text().to_string();
            let topic = topic.text().to_string();
            let attach = keep.is_active();
            ocr.review.options.replace(Some(SaveOptions {
                folder: target.clone(),
                name: name.clone(),
                topic: topic.clone(),
                attach,
            }));
            if let Ok(path) = target.note(&name)
                && ui.unsaved_notes().contains(&path)
            {
                ocr.message("A draft already uses that name. Choose another name.");
                return;
            }
            let original = if attach {
                let Some(image) = ocr.selected.borrow().clone() else { return };
                Some(image)
            } else {
                None
            };
            let text = Zeroizing::new(ocr.review.text().to_string());
            let Some(vault) = ui.state.borrow().vault.clone() else { return };
            ocr.saving.set(true);
            ocr.window.set_sensitive(false);
            glib::spawn_future_local(async move {
                let result = gio::spawn_blocking(move || {
                    vault.import_image(&target, &name, &text, &topic, original.as_deref())
                }).await;
                if generation != ui.security.generation.get() || !ocr.saving.replace(false) {
                    return;
                }
                ocr.window.set_sensitive(true);
                match result {
                    Ok(Ok(path)) => {
                        ui.close_ocr();
                        ui.refresh_note_list();
                        ui.open_note_focused(path);
                        ui.window.present();
                    }
                    Ok(Err(VaultError::Conflict(_))) => ocr.message("Note or source image already exists. Choose another name."),
                    Ok(Err(err)) => ocr.message(&format!("Could not save: {err}")),
                    Err(_) => ocr.message("Save interrupted. Check the vault before retrying."),
                }
            });
        });
        dialog.present(Some(&self.window));
    }
}
