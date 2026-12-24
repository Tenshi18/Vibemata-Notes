//! Non-modal single-image OCR window. Reads a user-selected image with bounded
//! memory, shows the saved Document OCR destination before sending, runs
//! recognition through the shared core network gate on a worker thread and keeps
//! the Markdown result in memory until the user explicitly saves a new note.
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use adw::prelude::*;
use gtk::{gdk, gio, glib, pango};
use vibemata_core::ai::{Feature, OcrImage, Settings};
use vibemata_core::network::Gate;
use vibemata_core::state;
use zeroize::Zeroizing;

use crate::{Ui, ai, keyring};

mod review;
use review::Review;

pub(super) struct OcrWindow {
    window: adw::Window,
    toasts: adw::ToastOverlay,
    ui: Weak<Ui>,
    gate: Arc<Gate>,
    choose_button: gtk::Button,
    recognize_button: gtk::Button,
    cancel_button: gtk::Button,
    destination_card: gtk::Box,
    destination_action: gtk::Button,
    destination_primary: gtk::Label,
    destination_secondary: gtk::Label,
    image_card: gtk::Box,
    thumbnail: gtk::Picture,
    image_name: gtk::Label,
    image_meta: gtk::Label,
    stack: gtk::Stack,
    empty_page: adw::StatusPage,
    spinner: gtk::Spinner,
    loading_title: gtk::Label,
    error_heading: gtk::Label,
    error_body: gtk::Label,
    error_retry: gtk::Button,
    truncated_banner: adw::Banner,
    review: Review,
    reviewing: Cell<bool>,
    saving: Cell<bool>,
    selected: RefCell<Option<Arc<OcrImage>>>,
    active_cancel: RefCell<Option<Arc<AtomicBool>>>,
    settings_ready: Cell<bool>,
    busy: Cell<bool>,
    generation: Cell<u64>,
    image_generation: Cell<u64>,
}

impl Ui {
    pub(super) fn view_ocr_source(self: &Rc<Self>) {
        let (vault, path) = {
            let state = self.state.borrow();
            let (Some(vault), Some(note)) = (&state.vault, &state.open) else { return };
            (vault.clone(), note.path.clone())
        };
        let name = self.highlighter.source_image.title().to_string();
        let generation = self.security.generation.get();
        let ui = Rc::clone(self);
        glib::spawn_future_local(async move {
            let filename = name.clone();
            let note = path.clone();
            let result = gio::spawn_blocking(move || vault.read_ocr_source(&note, &filename)).await;
            if generation != ui.security.generation.get()
                || ui.state.borrow().open.as_ref().is_none_or(|open| open.path != path)
                || ui.highlighter.source_image.title().as_str() != name
            {
                return;
            }
            let image = match result {
                Ok(Ok(image)) => image,
                Ok(Err(reason)) => return ui.toast(reason),
                Err(_) => return ui.toast("Could not read the source image."),
            };
            let Ok(texture) = gdk::Texture::from_bytes(&glib::Bytes::from(image.bytes())) else {
                return ui.toast("The source image could not be decoded.");
            };
            let picture = gtk::Picture::builder()
                .paintable(&texture)
                .can_shrink(true)
                .content_fit(gtk::ContentFit::Contain)
                .build();
            let toolbar = adw::ToolbarView::new();
            toolbar.add_top_bar(&adw::HeaderBar::new());
            toolbar.set_content(Some(&picture));
            let dialog = adw::Dialog::builder()
                .title(name)
                .content_width(960)
                .content_height(720)
                .child(&toolbar)
                .build();
            dialog.present(Some(&ui.window));
        });
    }

    pub(super) fn open_ocr(self: &Rc<Self>) {
        let existing = self.ai.ocr.borrow().clone();
        if let Some(ocr) = existing {
            ocr.reload_settings();
            ocr.window.present();
            return;
        }
        let ocr = OcrWindow::new(self);
        self.ai.ocr.borrow_mut().replace(Rc::clone(&ocr));
        ocr.reload_settings();
        ocr.window.present();
    }

    pub(super) fn refresh_ocr_settings(&self) {
        let existing = self.ai.ocr.borrow().clone();
        if let Some(ocr) = existing {
            ocr.reload_settings();
        }
    }

    pub(super) fn reviewing_ocr(&self) -> bool {
        let existing = self.ai.ocr.borrow().clone();
        if let Some(ocr) = existing.filter(|ocr| ocr.reviewing.get()) {
            ocr.window.present();
            ocr.toasts.add_toast(adw::Toast::new("Save or discard this import before continuing."));
            return true;
        }
        false
    }

    pub(super) fn close_ocr(&self) {
        let existing = self.ai.ocr.borrow_mut().take();
        if let Some(ocr) = existing {
            ocr.close();
        }
    }
}

impl OcrWindow {
    fn new(ui: &Rc<Ui>) -> Rc<Self> {
        let choose_button = gtk::Button::with_label("Choose Image…");
        let recognize_button = gtk::Button::with_label("Recognize");
        recognize_button.add_css_class("suggested-action");
        recognize_button.set_sensitive(false);
        let cancel_button = gtk::Button::with_label("Cancel");
        cancel_button.add_css_class("destructive-action");
        cancel_button.set_visible(false);

        let header = adw::HeaderBar::new();
        header.pack_start(&choose_button);
        header.pack_end(&recognize_button);
        header.pack_end(&cancel_button);

        // Destination card: always shows which server and model receive the image.
        let destination_title = gtk::Label::builder()
            .label("Destination")
            .css_classes(["heading"])
            .hexpand(true)
            .xalign(0.0)
            .build();
        let destination_action = gtk::Button::with_label("AI & Models…");
        destination_action.add_css_class("flat");
        let destination_header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        destination_header.append(&destination_title);
        destination_header.append(&destination_action);

        let destination_primary = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .selectable(true)
            .build();
        let destination_secondary = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .css_classes(["dim-label", "caption"])
            .build();

        let destination_card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .css_classes(["card"])
            .build();
        let destination_inner = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .margin_start(14)
            .margin_end(14)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        destination_inner.append(&destination_header);
        destination_inner.append(&destination_primary);
        destination_inner.append(&destination_secondary);
        destination_card.append(&destination_inner);

        // Selected image summary card.
        let thumbnail = gtk::Picture::builder()
            .can_shrink(true)
            .content_fit(gtk::ContentFit::Contain)
            .width_request(96)
            .height_request(72)
            .visible(false)
            .build();
        let image_name = gtk::Label::builder()
            .xalign(0.0)
            .ellipsize(pango::EllipsizeMode::Middle)
            .css_classes(["heading"])
            .build();
        let image_meta = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .css_classes(["dim-label", "caption"])
            .build();
        let image_text = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .valign(gtk::Align::Center)
            .hexpand(true)
            .build();
        image_text.append(&image_name);
        image_text.append(&image_meta);

        let image_inner = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(12)
            .margin_start(14)
            .margin_end(14)
            .margin_top(10)
            .margin_bottom(10)
            .build();
        image_inner.append(&thumbnail);
        image_inner.append(&image_text);
        let image_card = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .css_classes(["card"])
            .visible(false)
            .build();
        image_card.append(&image_inner);

        // Stack for empty, progress, error and in-memory Markdown result.
        let stack = gtk::Stack::builder().hexpand(true).vexpand(true).build();

        let empty_page = adw::StatusPage::builder()
            .title("Select an Image")
            .description("Choose a PNG, JPEG, WebP or GIF image, verify the destination above, then click Recognize.")
            .build();
        stack.add_named(&empty_page, Some("empty"));

        let spinner = gtk::Spinner::builder().width_request(32).height_request(32).build();
        let loading_title = gtk::Label::builder()
            .css_classes(["title-4"])
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .build();
        let loading_subtitle = gtk::Label::builder()
            .label("You can keep editing notes while OCR runs.")
            .css_classes(["dim-label"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        let loading_page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .margin_start(24)
            .margin_end(24)
            .build();
        loading_page.append(&spinner);
        loading_page.append(&loading_title);
        loading_page.append(&loading_subtitle);
        stack.add_named(&loading_page, Some("loading"));

        let error_heading = gtk::Label::builder()
            .css_classes(["title-4"])
            .wrap(true)
            .justify(gtk::Justification::Center)
            .build();
        let error_body = gtk::Label::builder()
            .wrap(true)
            .wrap_mode(pango::WrapMode::WordChar)
            .justify(gtk::Justification::Center)
            .selectable(true)
            .max_width_chars(56)
            .build();
        let error_retry = gtk::Button::with_label("Retry");
        error_retry.add_css_class("suggested-action");
        let error_settings = gtk::Button::with_label("AI & Models…");
        let error_buttons = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(8)
            .halign(gtk::Align::Center)
            .build();
        error_buttons.append(&error_retry);
        error_buttons.append(&error_settings);
        let error_page = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .margin_start(24)
            .margin_end(24)
            .build();
        error_page.append(&error_heading);
        error_page.append(&error_body);
        error_page.append(&error_buttons);
        stack.add_named(&error_page, Some("error"));

        let truncated_banner = adw::Banner::builder()
            .title("The model reached its output limit. The Markdown below may be incomplete.")
            .use_markup(false)
            .revealed(false)
            .build();
        let review = Review::new(&stack, &truncated_banner);
        stack.set_visible_child_name("empty");

        let body = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_start(16)
            .margin_end(16)
            .margin_top(14)
            .margin_bottom(16)
            .build();
        body.append(&destination_card);
        body.append(&image_card);
        body.append(&stack);

        let toasts = adw::ToastOverlay::new();
        toasts.set_child(Some(&body));

        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&toasts));

        let window = adw::Window::builder()
            .title("Image OCR")
            .default_width(1000)
            .default_height(820)
            .content(&toolbar)
            .build();
        if let Some(app) = ui.window.application() {
            window.set_application(Some(&app));
        }

        ui.track_activity(&window);
        let ocr = Rc::new(Self {
            window: window.clone(),
            toasts,
            ui: Rc::downgrade(ui),
            gate: Arc::clone(&ui.ai.gate),
            choose_button: choose_button.clone(),
            recognize_button: recognize_button.clone(),
            cancel_button: cancel_button.clone(),
            destination_card,
            destination_action: destination_action.clone(),
            destination_primary,
            destination_secondary,
            image_card,
            thumbnail,
            image_name,
            image_meta,
            stack,
            empty_page,
            spinner,
            loading_title,
            error_heading,
            error_body,
            error_retry: error_retry.clone(),
            truncated_banner,
            review,
            reviewing: Cell::new(false),
            saving: Cell::new(false),
            selected: RefCell::default(),
            active_cancel: RefCell::default(),
            settings_ready: Cell::new(false),
            busy: Cell::new(false),
            generation: Cell::new(0),
            image_generation: Cell::new(0),
        });

        let weak = Rc::downgrade(&ocr);
        choose_button.connect_clicked(move |_| {
            if let Some(ocr) = weak.upgrade() {
                ocr.choose_image();
            }
        });
        for button in [&recognize_button, &error_retry] {
            let weak = Rc::downgrade(&ocr);
            button.connect_clicked(move |_| {
                if let Some(ocr) = weak.upgrade() {
                    ocr.start_recognition();
                }
            });
        }
        let weak = Rc::downgrade(&ocr);
        cancel_button.connect_clicked(move |_| {
            if let Some(ocr) = weak.upgrade() {
                ocr.cancel_recognition();
            }
        });
        for button in [&destination_action, &error_settings] {
            let weak = Rc::downgrade(&ocr);
            button.connect_clicked(move |_| {
                if let Some(ocr) = weak.upgrade()
                    && let Some(ui) = ocr.ui.upgrade()
                {
                    ui.open_ai_settings(&ocr.window);
                }
            });
        }
        ocr.connect_review();
        window.connect_close_request({
            let weak = Rc::downgrade(&ocr);
            move |_| {
                let Some(ocr) = weak.upgrade() else { return glib::Propagation::Proceed };
                if ocr.saving.get() {
                    return glib::Propagation::Stop;
                }
                if ocr.reviewing.get() {
                    ocr.confirm_discard(true);
                    return glib::Propagation::Stop;
                }
                ocr.cleanup();
                if let Some(ui) = ocr.ui.upgrade() {
                    let _ = ui.ai.ocr.borrow_mut().take();
                }
                glib::Propagation::Proceed
            }
        });

        ocr
    }

    pub(super) fn reload_settings(&self) {
        match load_saved_settings() {
            Ok(settings) => match settings.ready_provider(Feature::Ocr) {
                Ok(provider) => {
                    let mut endpoint_line = provider.endpoint.clone();
                    if !settings.network.proxy.is_empty() && !provider.bypass_proxy {
                        endpoint_line.push_str(&format!(" (via proxy {})", settings.network.proxy));
                    }
                    if provider.endpoint.to_ascii_lowercase().starts_with("http://") {
                        endpoint_line.push_str(" (plain HTTP)");
                    }
                    let source = if settings.ocr.use_main { "main model" } else { "separate OCR model" };
                    self.destination_primary.set_text(&endpoint_line);
                    self.destination_secondary.set_text(&format!(
                        "Model: {} ({source}) · Only the selected image and OCR prompt are sent when you click Recognize.",
                        provider.model.trim()
                    ));
                    self.destination_action.remove_css_class("suggested-action");
                    self.destination_action.add_css_class("flat");
                    self.settings_ready.set(true);
                }
                Err(reason) => {
                    self.destination_primary.set_text("Document OCR is not configured.");
                    self.destination_secondary.set_text(reason);
                    self.destination_action.remove_css_class("flat");
                    self.destination_action.add_css_class("suggested-action");
                    self.settings_ready.set(false);
                }
            },
            Err(reason) => {
                self.destination_primary.set_text("AI settings unavailable.");
                self.destination_secondary.set_text(reason);
                self.destination_action.remove_css_class("flat");
                self.destination_action.add_css_class("suggested-action");
                self.settings_ready.set(false);
            }
        }
        self.update_controls();
    }

    fn update_controls(&self) {
        let has_image = self.selected.borrow().is_some();
        let ready = self.settings_ready.get();
        let busy = self.busy.get();
        let reviewing = self.reviewing.get();
        self.destination_card.set_visible(!reviewing);
        self.image_card.set_visible(has_image && !reviewing);
        self.choose_button.set_visible(!reviewing);
        self.choose_button.set_sensitive(!busy);
        if reviewing {
            self.window.set_title(Some(&format!("Review — {}", self.image_name.text())));
        } else {
            self.window.set_title(Some("Image OCR"));
        }
        self.recognize_button.set_visible(!busy && !reviewing);
        self.recognize_button.set_sensitive(!busy && ready && has_image);
        self.cancel_button.set_visible(busy);
        self.error_retry.set_sensitive(!busy && ready && has_image);
    }

    fn choose_image(self: &Rc<Self>) {
        if self.busy.get() || self.reviewing.get() {
            return;
        }
        let images = gtk::FileFilter::new();
        images.set_name(Some("Images (PNG, JPEG, WebP, GIF)"));
        for mime in ["image/png", "image/jpeg", "image/webp", "image/gif"] {
            images.add_mime_type(mime);
        }
        let all = gtk::FileFilter::new();
        all.set_name(Some("All files"));
        all.add_pattern("*");
        let filters = gio::ListStore::new::<gtk::FileFilter>();
        filters.append(&images);
        filters.append(&all);

        let chooser = gtk::FileDialog::builder()
            .title("Choose Image for OCR")
            .modal(true)
            .filters(&filters)
            .default_filter(&images)
            .build();
        let ocr = Rc::clone(self);
        let generation = self.image_generation.get();
        glib::spawn_future_local(async move {
            let result = chooser.open_future(Some(&ocr.window)).await;
            if generation != ocr.image_generation.get() {
                return;
            }
            match result {
                Ok(file) => match file.path() {
                    Some(path) => ocr.load_image(path),
                    None => ocr.show_error("Image Unavailable", "Choose a local image file."),
                },
                Err(err) if err.matches(gtk::DialogError::Dismissed) => {}
                Err(_) => ocr.show_error("Image Unavailable", "Could not open the file chooser."),
            }
        });
    }

    fn load_image(self: &Rc<Self>, path: std::path::PathBuf) {
        if self.busy.get() || self.reviewing.get() {
            return;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Selected image".into());
        let load_id = self.image_generation.get().wrapping_add(1);
        self.image_generation.set(load_id);
        let ocr = Rc::clone(self);
        glib::spawn_future_local(async move {
            let loaded = gio::spawn_blocking(move || OcrImage::from_file(&path))
                .await
                .unwrap_or(Err("Could not read the selected image."));
            if ocr.image_generation.get() != load_id || ocr.busy.get() {
                return;
            }
            match loaded {
                Ok(image) => {
                    let meta = format!("{} · {} (10 MiB limit)", image.format().label(), format_size(image.len()));
                    let bytes = glib::Bytes::from(image.bytes());
                    let texture = gdk::Texture::from_bytes(&bytes).ok();
                    ocr.selected.replace(Some(Arc::new(image)));
                    ocr.image_name.set_text(&name);
                    ocr.image_meta.set_text(&meta);
                    match texture {
                        Some(texture) => {
                            ocr.thumbnail.set_paintable(Some(&texture));
                            ocr.thumbnail.set_visible(true);
                        }
                        None => {
                            ocr.thumbnail.set_paintable(None::<&gdk::Paintable>);
                            ocr.thumbnail.set_visible(false);
                        }
                    }
                    ocr.image_card.set_visible(true);
                    ocr.truncated_banner.set_revealed(false);
                    ocr.recognize_button.set_label("Recognize");
                    ocr.empty_page.set_title("Ready to Recognize");
                    ocr.empty_page.set_description(Some(
                        "Verify the destination above, then click Recognize to extract Markdown in memory.",
                    ));
                    ocr.stack.set_visible_child_name("empty");
                    ocr.update_controls();
                }
                Err(reason) => {
                    ocr.selected.replace(None);
                    ocr.thumbnail.set_paintable(None::<&gdk::Paintable>);
                    ocr.thumbnail.set_visible(false);
                    ocr.image_card.set_visible(false);
                    ocr.truncated_banner.set_revealed(false);
                    ocr.show_error("Could Not Load Image", reason);
                    ocr.update_controls();
                }
            }
        });
    }

    fn start_recognition(self: &Rc<Self>) {
        if self.busy.get() || self.reviewing.get() {
            return;
        }
        self.reload_settings();
        let settings = match load_saved_settings() {
            Ok(settings) => settings,
            Err(reason) => {
                self.show_error("AI Settings Unavailable", reason);
                return;
            }
        };
        let provider = match settings.ready_provider(Feature::Ocr) {
            Ok(provider) => provider.clone(),
            Err(reason) => {
                self.show_error("Document OCR Not Ready", reason);
                return;
            }
        };
        let Some(image) = self.selected.borrow().clone() else {
            return;
        };

        let run_id = self.generation.get().wrapping_add(1);
        self.generation.set(run_id);
        // Ignore an older file read even if it completes after recognition.
        self.image_generation.set(self.image_generation.get().wrapping_add(1));
        let active = Arc::new(AtomicBool::new(true));
        self.active_cancel.replace(Some(Arc::clone(&active)));
        self.busy.set(true);
        self.truncated_banner.set_revealed(false);
        self.cancel_button.set_sensitive(true);
        self.loading_title.set_text(&format!("Recognizing with {}…", provider.model.trim()));
        self.spinner.set_spinning(true);
        self.stack.set_visible_child_name("loading");
        self.update_controls();

        let stored = provider.key_id.clone();
        let binding = provider.key_binding();
        let gate = Arc::clone(&self.gate);
        let worker_active = Arc::clone(&active);
        let ocr = Rc::clone(self);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                if !worker_active.load(Ordering::Acquire) {
                    return Err("Recognition cancelled.");
                }
                let key = match stored {
                    None => Zeroizing::new(String::new()),
                    Some(id) => keyring::api_key(&id, &binding)
                        .ok()
                        .flatten()
                        .ok_or("Could not retrieve the saved API key. Unlock the keyring or replace the key.")?,
                };
                gate.ocr_image(&settings, &image, &key, &worker_active)
            })
            .await
            .unwrap_or(Err("Recognition interrupted."));

            if ocr.generation.get() != run_id {
                return;
            }
            let _ = ocr.active_cancel.borrow_mut().take();
            ocr.busy.set(false);
            ocr.spinner.set_spinning(false);
            ocr.recognize_button.set_label("Retry");

            match result {
                Ok(output) => {
                    ocr.reviewing.set(true);
                    ocr.review.buffer.set_text(&output.markdown);
                    ocr.truncated_banner.set_revealed(output.truncated);
                    ocr.stack.set_visible_child_name("result");
                }
                Err(reason) => {
                    let heading = if active.load(Ordering::Acquire) {
                        "Recognition Failed"
                    } else {
                        "Recognition Cancelled"
                    };
                    ocr.show_error(heading, reason);
                }
            }
            ocr.update_controls();
        });
    }

    fn cancel_recognition(&self) {
        let cancel = self.active_cancel.borrow().clone();
        if let Some(active) = cancel {
            active.store(false, Ordering::Release);
            self.cancel_button.set_sensitive(false);
            self.loading_title.set_text("Cancelling…");
        }
    }

    fn show_error(&self, heading: &str, reason: &str) {
        self.error_heading.set_text(heading);
        self.error_body.set_text(reason);
        self.stack.set_visible_child_name("error");
    }

    fn cleanup(&self) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.image_generation.set(self.image_generation.get().wrapping_add(1));
        if let Some(active) = self.active_cancel.borrow_mut().take() {
            active.store(false, Ordering::Release);
        }
        self.busy.set(false);
        self.spinner.set_spinning(false);
        self.reviewing.set(false);
        self.saving.set(false);
        self.review.clear();
        self.image_name.set_text("");
        self.selected.replace(None);
        self.thumbnail.set_paintable(None::<&gdk::Paintable>);
    }

    fn close(&self) {
        self.cleanup();
        self.window.destroy();
    }
}

fn load_saved_settings() -> Result<Settings, &'static str> {
    let path = ai::config_path().ok_or("No configuration directory available.")?;
    state::load::<Settings>(&path)
        .map(|settings| settings.unwrap_or_default())
        .map_err(|_| "Cannot read ai.toml. Network access is disabled.")
}

fn format_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}
