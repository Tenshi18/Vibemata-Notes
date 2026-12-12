//! Vibemata Notes desktop app (GTK 4 / libadwaita).
//!
//! Open a vault folder, list its notes, edit Markdown in live preview or source
//! mode (ADR-0007) and save safely.
//! External changes are picked up through the core's vault watcher: clean notes
//! reload silently, and notes with unsaved edits enter a conflict state that the
//! user resolves explicitly (ADR-0006). All vault access goes through the core.

mod conflict;
mod highlight;
mod overlays;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use vibemata_core::markdown::{self, ListEnter};
use vibemata_core::vault::{DiskState, Note, NotePath, NoteVersion, Vault, VaultError};
use vibemata_core::watch::VaultWatcher;

use crate::conflict::Resolution;
use crate::highlight::Highlighter;

const APP_ID: &str = "org.vibemata.Notes";
/// Label for copies made while resolving conflicts: `Note (conflicted copy).md`.
const CONFLICT_COPY_LABEL: &str = "conflicted copy";
/// Label used when a restored note's original name has been taken meanwhile.
const RESTORED_COPY_LABEL: &str = "restored";
/// Notes longer than this (in characters) are restyled after a pause in typing
/// instead of before the next frame, so typing stays responsive.
const LARGE_NOTE_CHARS: i32 = 100_000;
const LARGE_NOTE_RESTYLE_DELAY: Duration = Duration::from_millis(80);

fn main() -> glib::ExitCode {
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_window);
    app.run()
}

struct OpenNote {
    path: NotePath,
    /// The version on disk that the editor content is based on.
    version: NoteVersion,
}

/// The open note changed or vanished on disk while the editor had unsaved edits.
struct Conflict {
    /// Current disk content, or `None` if the file was deleted or moved away.
    disk: Option<Note>,
}

#[derive(Default)]
struct AppState {
    vault: Option<Vault>,
    /// Dropping it stops watching and ends the change-handling loop.
    watcher: Option<VaultWatcher>,
    /// Notes in the same order as the rows of the sidebar list.
    notes: Vec<NotePath>,
    open: Option<OpenNote>,
    /// The editor holds edits that are not on disk yet.
    dirty: bool,
    /// Set while the buffer is filled programmatically, so it is not marked dirty.
    loading: bool,
    /// The user was told unsaved edits will be lost if they close again.
    discard_on_close: bool,
    conflict: Option<Conflict>,
    /// A clean note that was closed because it vanished from disk, for "Restore".
    vanished: Option<(NotePath, String)>,
}

/// Widgets plus state. Held by signal closures for the lifetime of the single window.
struct Ui {
    window: adw::ApplicationWindow,
    note_list: gtk::ListBox,
    editor: gtk::TextView,
    editor_scroll: gtk::ScrolledWindow,
    buffer: gtk::TextBuffer,
    highlighter: Highlighter,
    /// A styling update is scheduled.
    restyle_pending: Cell<bool>,
    /// The scheduled update must re-parse the text, not just follow the cursor.
    reparse_pending: Cell<bool>,
    banner: adw::Banner,
    toasts: adw::ToastOverlay,
    save_action: gio::SimpleAction,
    // Never hold a borrow across a GTK call that can emit signals (set_text,
    // select_row, remove, ...): the handlers borrow this again.
    state: RefCell<AppState>,
}

fn build_window(app: &adw::Application) {
    if let Some(window) = app.active_window() {
        window.present();
        return;
    }

    let note_list = gtk::ListBox::new();
    note_list.add_css_class("navigation-sidebar");
    let sidebar = gtk::ScrolledWindow::builder()
        .hscrollbar_policy(gtk::PolicyType::Never)
        .width_request(200)
        .child(&note_list)
        .build();

    let buffer = gtk::TextBuffer::new(None);
    let editor = gtk::TextView::builder()
        .buffer(&buffer)
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(24)
        .right_margin(24)
        .top_margin(16)
        .bottom_margin(16)
        .sensitive(false)
        .build();
    let editor_scroll = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(&editor)
        .build();
    let banner = adw::Banner::builder()
        .button_label("Resolve…")
        .use_markup(false)
        .revealed(false)
        .build();
    let editor_pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
    editor_pane.append(&banner);
    editor_pane.append(&editor_scroll);

    let paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&sidebar)
        .end_child(&editor_pane)
        .resize_start_child(false)
        .shrink_start_child(false)
        .position(260)
        .build();

    let open_button = gtk::Button::builder()
        .icon_name("folder-open-symbolic")
        .tooltip_text("Open Vault")
        .build();
    let source_button = gtk::ToggleButton::builder()
        .label("Source")
        .tooltip_text("Show Markdown Source (Ctrl+E)")
        .action_name("win.source-mode")
        .build();
    let save_button = gtk::Button::builder()
        .icon_name("document-save-symbolic")
        .tooltip_text("Save (Ctrl+S)")
        .action_name("win.save")
        .build();
    let header = adw::HeaderBar::new();
    header.pack_start(&open_button);
    header.pack_end(&save_button);
    header.pack_end(&source_button);

    let toasts = adw::ToastOverlay::new();
    toasts.set_child(Some(&paned));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&toasts));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Vibemata Notes")
        .default_width(1100)
        .default_height(720)
        .content(&toolbar)
        .build();

    let save_action = gio::SimpleAction::new("save", None);
    save_action.set_enabled(false);
    window.add_action(&save_action);
    app.set_accels_for_action("win.save", &["<Control>s"]);
    // Off: live preview, which hides Markdown syntax away from the cursor.
    let source_action = gio::SimpleAction::new_stateful("source-mode", None, &false.to_variant());
    window.add_action(&source_action);
    app.set_accels_for_action("win.source-mode", &["<Control>e"]);
    let restore_action = gio::SimpleAction::new("restore-note", None);
    window.add_action(&restore_action);

    let style_manager = adw::StyleManager::default();
    let highlighter = Highlighter::new(&editor, style_manager.is_dark(), true);

    let ui = Rc::new(Ui {
        window: window.clone(),
        note_list: note_list.clone(),
        editor,
        editor_scroll,
        buffer: buffer.clone(),
        highlighter,
        restyle_pending: Cell::new(false),
        reparse_pending: Cell::new(false),
        banner: banner.clone(),
        toasts,
        save_action: save_action.clone(),
        state: RefCell::default(),
    });

    save_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |_, _| {
            ui.save_current();
        }
    });
    restore_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |_, _| ui.restore_vanished()
    });
    buffer.connect_changed({
        let ui = Rc::clone(&ui);
        move |_| {
            ui.mark_dirty();
            ui.schedule_restyle(true);
        }
    });
    let keys = gtk::EventControllerKey::new();
    // Before the text view inserts a plain line break.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let ui = Rc::clone(&ui);
        move |_, key, _, modifiers| {
            let modified = modifiers.intersects(
                gdk::ModifierType::SHIFT_MASK | gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK,
            );
            if matches!(key, gdk::Key::Return | gdk::Key::KP_Enter) && !modified && ui.enter_in_list() {
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    ui.editor.add_controller(keys);
    buffer.connect_cursor_position_notify({
        let ui = Rc::clone(&ui);
        move |_| ui.schedule_restyle(false)
    });
    source_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |action, _| {
            let source = !action.state().and_then(|state| state.get::<bool>()).unwrap_or(false);
            action.set_state(&source.to_variant());
            ui.set_source_mode(source);
        }
    });
    style_manager.connect_dark_notify({
        let ui = Rc::clone(&ui);
        move |manager| ui.highlighter.set_dark(manager.is_dark())
    });
    note_list.connect_row_selected({
        let ui = Rc::clone(&ui);
        move |_, row| {
            if let Some(row) = row {
                ui.select_note(row.index());
            }
        }
    });
    banner.connect_button_clicked({
        let ui = Rc::clone(&ui);
        move |_| ui.show_conflict_dialog()
    });
    open_button.connect_clicked({
        let ui = Rc::clone(&ui);
        move |_| ui.choose_vault()
    });
    window.connect_close_request({
        let ui = Rc::clone(&ui);
        move |_| ui.close_requested()
    });

    window.present();
}

impl Ui {
    fn toast(&self, message: &str) {
        self.toasts
            .add_toast(adw::Toast::builder().title(message).use_markup(false).build());
    }

    fn editor_text(&self) -> String {
        self.buffer
            .text(&self.buffer.start_iter(), &self.buffer.end_iter(), true)
            .to_string()
    }

    /// Replaces the editor content without marking it dirty or making it undoable
    /// (otherwise Ctrl+Z after opening a note would bring back the previous note).
    fn replace_text(&self, text: &str) {
        self.state.borrow_mut().loading = true;
        self.buffer.begin_irreversible_action();
        self.buffer.set_text(text);
        self.buffer.end_irreversible_action();
        self.state.borrow_mut().loading = false;
        // Style at once, so a newly loaded note never shows unstyled.
        self.highlighter.apply(&self.buffer);
    }

    /// Brings the styling up to date after an edit (`reparse`) or a cursor move
    /// (which shows or hides markup in live preview). Runs before the
    /// next frame is drawn, so typed text never shows unstyled; all changes made
    /// in one main-loop iteration share one update.
    fn schedule_restyle(self: &Rc<Self>, reparse: bool) {
        if self.state.borrow().loading {
            return; // `replace_text` styles the new text itself.
        }
        if reparse {
            self.reparse_pending.set(true);
        }
        if self.restyle_pending.replace(true) {
            return;
        }
        let ui = Rc::clone(self);
        let restyle = move || {
            ui.restyle_pending.set(false);
            if ui.reparse_pending.replace(false) {
                ui.highlighter.apply(&ui.buffer);
            } else {
                ui.highlighter.update_hidden(&ui.buffer, false);
            }
        };
        if self.buffer.char_count() > LARGE_NOTE_CHARS {
            glib::timeout_add_local_once(LARGE_NOTE_RESTYLE_DELAY, restyle);
        } else {
            // Above redraw and layout priority, so it runs before the frame is drawn.
            let mut restyle = Some(restyle);
            glib::idle_add_local_full(glib::Priority::HIGH_IDLE, move || {
                if let Some(restyle) = restyle.take() {
                    restyle();
                }
                glib::ControlFlow::Break
            });
        }
    }

    /// Handles Enter in a list item: starts the next item, or ends the list if the
    /// item is empty (see `markdown::list_enter`). Returns `false` to let the text
    /// view insert a plain line break.
    fn enter_in_list(&self) -> bool {
        if self.state.borrow().open.is_none() || self.buffer.has_selection() {
            return false;
        }
        let cursor = self.buffer.iter_at_mark(&self.buffer.get_insert());
        let mut line_start = self.buffer.iter_at_offset(cursor.offset());
        line_start.set_line_offset(0);
        let mut line_end = self.buffer.iter_at_offset(cursor.offset());
        if !line_end.ends_line() {
            line_end.forward_to_line_end();
        }
        let line = self.buffer.text(&line_start, &line_end, true);
        let before_cursor = self.buffer.text(&line_start, &cursor, true);
        let Some(action) = markdown::list_enter(&line, before_cursor.len()) else {
            return false;
        };
        let line_offset = line_start.offset();
        self.buffer.begin_user_action();
        match action {
            ListEnter::Continue(text) => self.buffer.insert_at_cursor(&text),
            ListEnter::End(range) => {
                let chars = |byte: usize| i32::try_from(line[..byte].chars().count()).unwrap_or(0);
                let mut start = self.buffer.iter_at_offset(line_offset + chars(range.start));
                let mut end = self.buffer.iter_at_offset(line_offset + chars(range.end));
                self.buffer.delete(&mut start, &mut end);
            }
        }
        self.buffer.end_user_action();
        self.editor.scroll_mark_onscreen(&self.buffer.get_insert());
        true
    }

    /// Switches between source mode and live preview, keeping the cursor in view.
    fn set_source_mode(&self, source: bool) {
        self.highlighter.set_live(&self.buffer, !source);
        self.editor
            .scroll_to_mark(&self.buffer.get_insert(), 0.0, false, 0.0, 0.0);
    }

    fn mark_dirty(&self) {
        {
            let mut state = self.state.borrow_mut();
            if state.loading || state.open.is_none() {
                return;
            }
            state.dirty = true;
            state.discard_on_close = false;
        }
        self.save_action.set_enabled(true);
    }

    /// Records that the editor content now matches `version` on disk.
    fn mark_saved(&self, version: NoteVersion) {
        {
            let mut state = self.state.borrow_mut();
            if let Some(open) = state.open.as_mut() {
                open.version = version;
            }
            state.dirty = false;
            state.conflict = None;
        }
        self.save_action.set_enabled(false);
        self.banner.set_revealed(false);
    }

    /// Saves the open note if it has unsaved edits. Returns `false` if edits remain unsaved.
    fn save_current(&self) -> bool {
        let (vault, path, version) = {
            let state = self.state.borrow();
            if !state.dirty {
                return true;
            }
            match (&state.vault, &state.open) {
                (Some(vault), Some(open)) => (vault.clone(), open.path.clone(), open.version),
                _ => return true,
            }
        };
        match vault.write_note(&path, &self.editor_text(), Some(version)) {
            Ok(new_version) => {
                self.mark_saved(new_version);
                true
            }
            Err(VaultError::Conflict(_)) => {
                // Shows the conflict banner, unless the disk already holds the same text.
                self.check_open_note();
                !self.state.borrow().dirty
            }
            Err(err) => {
                self.toast(&format!("Could not save “{path}”: {err}"));
                false
            }
        }
    }

    fn close_requested(&self) -> glib::Propagation {
        if self.save_current() {
            return glib::Propagation::Proceed;
        }
        {
            let mut state = self.state.borrow_mut();
            if state.discard_on_close {
                return glib::Propagation::Proceed;
            }
            state.discard_on_close = true;
        }
        self.toast("Unsaved edits could not be saved. Close again to discard them.");
        glib::Propagation::Stop
    }

    fn choose_vault(self: &Rc<Self>) {
        if !self.save_current() {
            return;
        }
        let dialog = gtk::FileDialog::builder()
            .title("Open Vault Folder")
            .modal(true)
            .build();
        let ui = Rc::clone(self);
        glib::spawn_future_local(async move {
            match dialog.select_folder_future(Some(&ui.window)).await {
                Ok(folder) => match folder.path() {
                    Some(path) => ui.load_vault(&path),
                    None => ui.toast("Only local folders can be opened as vaults."),
                },
                Err(err) if err.matches(gtk::DialogError::Dismissed) => {}
                Err(err) => ui.toast(&format!("Could not open folder: {err}")),
            }
        });
    }

    fn load_vault(self: &Rc<Self>, path: &Path) {
        let vault = match Vault::open(path) {
            Ok(vault) => vault,
            Err(err) => {
                self.toast(&format!("Could not open vault: {err}"));
                return;
            }
        };
        // Start watching before listing, so no change in between is missed.
        let (sender, receiver) = async_channel::unbounded();
        let watcher = match VaultWatcher::start(&vault, move |changes| {
            let _ = sender.send_blocking(changes);
        }) {
            Ok(watcher) => Some(watcher),
            Err(err) => {
                self.toast(&format!("Changes made outside the app will not be detected: {err}"));
                None
            }
        };
        let notes = match vault.list_notes() {
            Ok(notes) => notes,
            Err(err) => {
                self.toast(&format!("Could not open vault: {err}"));
                return;
            }
        };
        let title = vault
            .root()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| vault.root().display().to_string());

        {
            let mut state = self.state.borrow_mut();
            state.vault = Some(vault);
            state.watcher = watcher;
            state.open = None;
            state.dirty = false;
            state.conflict = None;
            state.vanished = None;
            state.discard_on_close = false;
        }
        self.replace_text("");
        self.editor.set_sensitive(false);
        self.save_action.set_enabled(false);
        self.banner.set_revealed(false);
        if notes.is_empty() {
            self.toast("This folder contains no Markdown notes yet.");
        }
        self.set_note_list(notes);
        self.window.set_title(Some(&format!("{title} — Vibemata Notes")));

        // Ends when the watcher is dropped (e.g. another vault is opened).
        let ui = Rc::clone(self);
        glib::spawn_future_local(async move {
            while receiver.recv().await.is_ok() {
                ui.on_vault_changed();
            }
        });
    }

    fn on_vault_changed(&self) {
        self.refresh_note_list();
        self.check_open_note();
    }

    fn set_note_list(&self, notes: Vec<NotePath>) {
        while let Some(row) = self.note_list.first_child() {
            self.note_list.remove(&row);
        }
        for note in &notes {
            let label = gtk::Label::builder()
                .label(note.to_string())
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::Middle)
                .build();
            self.note_list.append(&label);
        }
        let open = {
            let mut state = self.state.borrow_mut();
            state.notes = notes;
            state.open.as_ref().map(|open| open.path.clone())
        };
        self.reselect(open.as_ref());
    }

    fn refresh_note_list(&self) {
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        match vault.list_notes() {
            Ok(notes) => {
                let changed = notes != self.state.borrow().notes;
                if changed {
                    self.set_note_list(notes);
                }
            }
            Err(err) => self.toast(&format!("Could not list notes: {err}")),
        }
    }

    /// Compares the open note with the disk and reacts to external changes.
    fn check_open_note(&self) {
        let (vault, path, version, dirty) = {
            let state = self.state.borrow();
            let (Some(vault), Some(open)) = (&state.vault, &state.open) else { return };
            (vault.clone(), open.path.clone(), open.version, state.dirty)
        };
        match vault.check_note(&path, version) {
            Ok(DiskState::Unchanged) => {
                // E.g. the other app reverted its change: nothing left to resolve.
                self.state.borrow_mut().conflict = None;
                self.banner.set_revealed(false);
            }
            Ok(DiskState::Changed(note)) if !dirty => self.reload_open_note(note),
            Ok(DiskState::Changed(note)) if note.text == self.editor_text() => {
                self.mark_saved(note.version);
            }
            Ok(DiskState::Changed(note)) => self.set_conflict(&path, Some(note)),
            Ok(DiskState::Missing) if !dirty => self.close_vanished_note(&path),
            Ok(DiskState::Missing) => self.set_conflict(&path, None),
            Err(err) => self.toast(&format!("Could not check “{path}”: {err}")),
        }
    }

    /// Loads the disk version of the open note, keeping cursor and scroll position.
    fn reload_open_note(&self, note: Note) {
        let cursor = self.buffer.cursor_position();
        let adjustment = self.editor_scroll.vadjustment();
        let scroll = adjustment.value();
        self.replace_text(&note.text);
        self.buffer.place_cursor(&self.buffer.iter_at_offset(cursor));
        self.mark_saved(note.version);
        // The new text is laid out asynchronously; restore the scroll position afterwards.
        glib::idle_add_local_once(move || adjustment.set_value(scroll));
    }

    fn set_conflict(&self, path: &NotePath, disk: Option<Note>) {
        let title = match &disk {
            Some(_) => format!("“{path}” changed on disk while you were editing it."),
            None => format!("“{path}” was deleted or moved on disk while you were editing it."),
        };
        self.state.borrow_mut().conflict = Some(Conflict { disk });
        self.banner.set_title(&title);
        self.banner.set_revealed(true);
    }

    fn show_conflict_dialog(self: &Rc<Self>) {
        self.check_open_note(); // Show the latest disk state.
        let (path, disk) = {
            let state = self.state.borrow();
            let (Some(open), Some(conflict)) = (&state.open, &state.conflict) else { return };
            (open.path.clone(), conflict.disk.as_ref().map(|note| note.text.clone()))
        };
        let ui = Rc::clone(self);
        conflict::present(
            &self.window,
            &path.to_string(),
            &self.editor_text(),
            disk.as_deref(),
            move |choice| ui.resolve_conflict(choice),
        );
    }

    fn resolve_conflict(&self, choice: Resolution) {
        let (vault, path, disk_version) = {
            let state = self.state.borrow();
            let (Some(vault), Some(open), Some(conflict)) = (&state.vault, &state.open, &state.conflict)
            else {
                return;
            };
            (vault.clone(), open.path.clone(), conflict.disk.as_ref().map(|note| note.version))
        };
        let mine = self.editor_text();
        let result = match choice {
            // Only replaces the disk version the user was shown; if it changed again,
            // the write fails with a conflict and the banner shows the new state.
            Resolution::KeepMine => vault
                .write_note(&path, &mine, disk_version)
                .map(|version| self.mark_saved(version)),
            Resolution::UseDisk => vault.read_note(&path).map(|note| self.reload_open_note(note)),
            Resolution::KeepBoth => vault
                .write_copy(&path, &mine, CONFLICT_COPY_LABEL)
                .and_then(|copy| {
                    self.toast(&format!("Your edits were saved as “{copy}”."));
                    self.refresh_note_list();
                    vault.read_note(&path).map(|note| self.reload_open_note(note))
                }),
            Resolution::Discard => {
                self.close_open_note();
                Ok(())
            }
        };
        if let Err(err) = result {
            self.toast(&format!("Could not resolve the conflict: {err}"));
            self.check_open_note();
        }
    }

    fn close_open_note(&self) {
        {
            let mut state = self.state.borrow_mut();
            state.open = None;
            state.dirty = false;
            state.conflict = None;
        }
        self.replace_text("");
        self.editor.set_sensitive(false);
        self.save_action.set_enabled(false);
        self.banner.set_revealed(false);
        self.note_list.unselect_all();
    }

    /// Closes a clean note that disappeared from disk, offering to restore it.
    fn close_vanished_note(&self, path: &NotePath) {
        let text = self.editor_text();
        self.close_open_note();
        self.state.borrow_mut().vanished = Some((path.clone(), text));
        self.toasts.add_toast(
            adw::Toast::builder()
                .title(format!("“{path}” was deleted or moved on disk."))
                .use_markup(false)
                .button_label("Restore")
                .action_name("win.restore-note")
                .timeout(10)
                .build(),
        );
    }

    fn restore_vanished(&self) {
        let (vault, vanished) = {
            let mut state = self.state.borrow_mut();
            (state.vault.clone(), state.vanished.take())
        };
        let (Some(vault), Some((path, text))) = (vault, vanished) else { return };
        let restored = match vault.write_note(&path, &text, None) {
            Ok(_) => Ok(path),
            Err(VaultError::Conflict(_)) => vault.write_copy(&path, &text, RESTORED_COPY_LABEL),
            Err(err) => Err(err),
        };
        match restored {
            Ok(path) => {
                self.refresh_note_list();
                self.reselect(Some(&path));
            }
            Err(err) => self.toast(&format!("Could not restore the note: {err}")),
        }
    }

    fn select_note(&self, index: i32) {
        let Ok(index) = usize::try_from(index) else { return };
        let (vault, path, previous) = {
            let state = self.state.borrow();
            let Some(vault) = state.vault.clone() else { return };
            let Some(path) = state.notes.get(index).cloned() else { return };
            (vault, path, state.open.as_ref().map(|open| open.path.clone()))
        };
        if previous.as_ref() == Some(&path) {
            return;
        }
        if !self.save_current() {
            self.reselect(previous.as_ref());
            return;
        }
        let note = match vault.read_note(&path) {
            Ok(note) => note,
            Err(err) => {
                self.toast(&format!("Could not open “{path}”: {err}"));
                self.reselect(previous.as_ref());
                return;
            }
        };

        self.replace_text(&note.text);
        self.buffer.place_cursor(&self.buffer.start_iter());
        self.state.borrow_mut().open = Some(OpenNote { path, version: note.version });
        self.mark_saved(note.version);
        self.editor.set_sensitive(true);
    }

    /// Moves the sidebar selection to `path`, or clears it.
    fn reselect(&self, path: Option<&NotePath>) {
        let index = {
            let state = self.state.borrow();
            path.and_then(|p| state.notes.iter().position(|n| n == p))
        };
        match index
            .and_then(|i| i32::try_from(i).ok())
            .and_then(|i| self.note_list.row_at_index(i))
        {
            Some(row) => self.note_list.select_row(Some(&row)),
            None => self.note_list.unselect_all(),
        }
    }
}
