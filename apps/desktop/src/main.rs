//! Vibemata Notes desktop app (GTK 4 / libadwaita).
//!
//! Open a vault folder, list its notes, edit Markdown in live preview or source
//! mode (ADR-0007) and save safely. Each note keeps its unsaved edits and undo
//! history while other notes are shown, until saved (ADR-0010).
//! External changes are picked up through the core's vault watcher: clean notes
//! reload silently, and notes with unsaved edits enter a conflict state that the
//! user resolves explicitly (ADR-0006). All vault access goes through the core.
//! The last vault, open note, positions, mode and window size are restored on
//! the next launch (ADR-0008).

mod ai;
mod conflict;
mod encryption;
mod highlight;
mod indexing;
mod keyring;
mod layout;
mod manage;
mod ocr;
mod overlays;
mod profile;
mod sidebar;
mod switcher;
mod table_preview;
mod workspace;

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use vibemata_core::index::VaultIndex;
use vibemata_core::markdown::{self, ListChange, ListEnter};
use vibemata_core::state::NotePosition;
use vibemata_core::vault::{DiskState, Note, NotePath, NoteVersion, Vault, VaultError, VaultTree};
use vibemata_core::watch::{VaultChanges, VaultWatcher};

use crate::conflict::Resolution;
use crate::highlight::Highlighter;
use crate::sidebar::Sidebar;
use crate::workspace::Persistence;

const APP_ID: &str = "org.vibemata.Notes";
/// Label for copies made while resolving conflicts: `Note (conflicted copy).md`.
const CONFLICT_COPY_LABEL: &str = "conflicted copy";
/// Label used when a restored note's original name has been taken meanwhile.
const RESTORED_COPY_LABEL: &str = "restored";
/// Notes longer than this (in characters) are restyled after a pause in typing
/// instead of before the next frame, so typing stays responsive.
const LARGE_NOTE_CHARS: i32 = 100_000;
const LARGE_NOTE_RESTYLE_DELAY: Duration = Duration::from_millis(80);
/// Pause after the last cursor, scroll or note change before state is written.
const STATE_SAVE_DELAY: Duration = Duration::from_secs(1);
/// Name of the mark used to scroll a restored note to its last top line.
const RESTORE_TOP_MARK: &str = "vibemata-restore-top";

fn main() -> glib::ExitCode {
    profile::trace_gtk_index_errors();
    let app = adw::Application::builder().application_id(APP_ID).build();
    app.connect_activate(build_window);
    app.run()
}

/// A note loaded into the app: the one shown, or one with unsaved edits.
struct OpenNote {
    path: NotePath,
    /// The version on disk that the buffer content is based on.
    version: NoteVersion,
    /// The note's own buffer, so unsaved edits and undo history survive switching
    /// to other notes. Its `modified` flag means "has unsaved edits".
    buffer: gtk::TextBuffer,
    /// Set when the note changed or vanished on disk while it had unsaved edits.
    conflict: Option<Conflict>,
}

impl OpenNote {
    fn text(&self) -> String {
        buffer_text(&self.buffer)
    }

    fn is_dirty(&self) -> bool {
        self.buffer.is_modified()
    }
}

fn buffer_text(buffer: &gtk::TextBuffer) -> String {
    buffer.text(&buffer.start_iter(), &buffer.end_iter(), true).to_string()
}

/// A note changed or vanished on disk while it had unsaved edits.
struct Conflict {
    /// Current disk content, or `None` if the file was deleted or moved away.
    disk: Option<Note>,
}

#[derive(Default)]
struct AppState {
    vault: Option<Vault>,
    /// Dropping it stops watching and ends the change-handling loop.
    watcher: Option<VaultWatcher>,
    /// The vault's folders and notes, as shown in the sidebar.
    tree: VaultTree,
    /// The note shown in the editor.
    open: Option<OpenNote>,
    /// Notes with unsaved edits that are not shown. Notes without unsaved edits
    /// are dropped when left and read from disk again when shown.
    unsaved: Vec<OpenNote>,
    /// Set while a buffer is filled programmatically, so it is not restyled
    /// before the new text is styled as a whole.
    loading: bool,
    /// The user chose to save or discard unsaved edits, so the window may close.
    close_confirmed: bool,
    /// A clean note that was closed because it vanished from disk, for "Restore".
    vanished: Option<(NotePath, String)>,
    /// The vault index (ADR-0011); `None` until the first build is done.
    index: Option<VaultIndex>,
    indexing: indexing::Indexing,
}

/// Widgets plus state. Held by signal closures for the lifetime of the single window.
struct Ui {
    security: encryption::Security,
    ai: ai::Ai,
    window: adw::ApplicationWindow,
    sidebar: Sidebar,
    editor: gtk::TextView,
    editor_scroll: gtk::ScrolledWindow,
    layout: layout::Layout,
    cover: gtk::Picture,
    /// Shown while no note is open. Every note's buffer shares its tag table.
    blank: gtk::TextBuffer,
    highlighter: Highlighter,
    /// A styling update is scheduled.
    restyle_pending: Cell<bool>,
    /// The scheduled update must re-parse the text, not just follow the cursor.
    reparse_pending: Cell<bool>,
    banner: adw::Banner,
    toasts: adw::ToastOverlay,
    notifications: RefCell<Vec<glib::WeakRef<adw::Toast>>>,
    save_action: gio::SimpleAction,
    source_action: gio::SimpleAction,
    /// Rename, move and trash: enabled while a vault is open.
    item_actions: [gio::SimpleAction; 3],
    /// Not borrowed across GTK calls either.
    persistence: RefCell<Persistence>,
    state_save_pending: Cell<bool>,
    /// Incremented for each loaded note, so a stale `show_when_settled` callback
    /// stops without showing the editor.
    load_generation: Rc<Cell<u32>>,
    /// Give the editor the focus once the note being loaded is shown, so the
    /// focused editor (its cursor, its input method) does not change while the
    /// note settles under the cover (`cover_editor`).
    focus_when_shown: Rc<Cell<bool>>,
    // Never hold a borrow across a GTK call that can emit signals (set_text,
    // select_row, remove, ...): the handlers borrow this again.
    state: RefCell<AppState>,
}

fn build_editor(blank: &gtk::TextBuffer) -> (gtk::TextView, gtk::ScrolledWindow) {
    const MARGIN: i32 = 32;
    let editor = gtk::TextView::builder()
        .buffer(blank)
        .css_classes(["note-editor"])
        .wrap_mode(gtk::WrapMode::WordChar)
        .left_margin(MARGIN)
        .right_margin(MARGIN)
        .top_margin(32)
        .bottom_margin(48)
        .pixels_inside_wrap(5)
        .pixels_above_lines(3)
        .pixels_below_lines(3)
        .sensitive(false)
        .build();
    // Keep the theme's font family. Install the size before the highlighter
    // measures tabular digits for hanging list indents.
    let provider = gtk::CssProvider::new();
    provider.load_from_data("textview.note-editor { font-size: 12pt; }");
    gtk::style_context_add_provider_for_display(
        &editor.display(),
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );

    let editor_scroll = gtk::ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .child(&editor)
        .build();
    (editor, editor_scroll)
}

fn build_window(app: &adw::Application) {
    if let Some(window) = app.active_window() {
        window.present();
        return;
    }

    let sidebar = Sidebar::new();

    let blank = gtk::TextBuffer::new(None);
    let (editor, editor_scroll) = build_editor(&blank);
    let banner = adw::Banner::builder()
        .button_label("Resolve…")
        .use_markup(false)
        .revealed(false)
        .build();
    // Shows a still image of the previous note while the next one settles
    // (`Ui::cover_editor`). Never takes input.
    let cover = gtk::Picture::builder()
        .can_target(false)
        .can_shrink(true)
        .content_fit(gtk::ContentFit::Fill)
        .visible(false)
        .build();
    let editor_overlay = gtk::Overlay::builder().child(&editor_scroll).build();
    editor_overlay.add_overlay(&cover);
    let editor_pane = gtk::Box::new(gtk::Orientation::Vertical, 0);
    editor_pane.append(&banner);
    let style_manager = adw::StyleManager::default();
    let highlighter = Highlighter::new(&editor, style_manager.is_dark(), true);
    editor_pane.append(&editor_overlay);
    editor_pane.append(&highlighter.source_image);

    let persistence = Persistence::load();
    let saved_window = persistence.app().window;
    let vault_menu = gio::Menu::new();
    vault_menu.append(Some("Open Vault…"), Some("win.open-vault"));
    let security = encryption::Security::new(&vault_menu);
    let menu = |sections: &[&[(&str, &str)]]| {
        let menu = gio::Menu::new();
        for section in sections {
            let items = gio::Menu::new();
            for (label, action) in *section {
                items.append(Some(*label), Some(*action));
            }
            menu.append_section(None, &items);
        }
        menu
    };
    let edit_items: &[(&str, &str)] = &[("Rename", "win.rename"), ("Move to…", "win.move-to")];
    let trash_items: &[(&str, &str)] = &[("Move to Trash", "win.trash")];
    let note_menu =
        menu(&[&[("New Note", "win.new-note"), ("New Folder", "win.new-folder")], edit_items, trash_items]);
    let folder_menu =
        menu(&[&[("New Note Here", "win.new-note"), ("New Folder Here", "win.new-folder")], edit_items, trash_items]);
    let empty_menu = menu(&[&[("New Note", "win.new-note"), ("New Folder", "win.new-folder")]]);
    sidebar.set_context_menus(note_menu.upcast_ref(), folder_menu.upcast_ref(), empty_menu.upcast_ref());
    let layout = layout::Layout::new(
        &sidebar.widget, &editor_pane, &vault_menu, &empty_menu, &note_menu, saved_window,
    );
    let toasts = adw::ToastOverlay::new();
    let open = gtk::Button::builder()
        .label("Open Vault…")
        .action_name("win.open-vault")
        .halign(gtk::Align::Center)
        .css_classes(["suggested-action", "pill"])
        .build();
    let welcome = adw::StatusPage::builder()
        .title("Open a Vault")
        .description("Choose a local folder to start writing.")
        .child(&open)
        .build();
    toasts.set_child(Some(&welcome));
    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&layout.header);
    toolbar.set_content(Some(&toasts));

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Vibemata Notes")
        .width_request(640)
        .height_request(480)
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
    let new_note_action = gio::SimpleAction::new("new-note", None);
    window.add_action(&new_note_action);
    app.set_accels_for_action("win.new-note", &["<Control>n"]);
    let new_folder_action = gio::SimpleAction::new("new-folder", None);
    window.add_action(&new_folder_action);
    // Act on the row selected in the sidebar, or the open note; enabled while a
    // vault is open. Delete is handled by the sidebar only, not the editor.
    let item_actions = ["rename", "move-to", "trash"].map(|name| {
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(false);
        window.add_action(&action);
        action
    });
    app.set_accels_for_action("win.rename", &["F2"]);
    let go_to_note_action = gio::SimpleAction::new("go-to-note", None);
    window.add_action(&go_to_note_action);
    app.set_accels_for_action("win.go-to-note", &["<Control>p"]);

    // Only a starting size: tiling and scrolling window managers decide it.
    if saved_window.width > 0 && saved_window.height > 0 {
        window.set_default_size(saved_window.width, saved_window.height);
    }
    if saved_window.maximized {
        window.maximize();
    }
    let last_vault = persistence.app().recent_vaults.first().cloned();

    let ui = Rc::new(Ui {
        security,
        ai: ai::Ai::default(),
        window: window.clone(),
        sidebar,
        editor,
        editor_scroll,
        layout,
        cover,
        blank,
        highlighter,
        restyle_pending: Cell::new(false),
        reparse_pending: Cell::new(false),
        banner: banner.clone(),
        toasts,
        notifications: RefCell::default(),
        save_action: save_action.clone(),
        source_action: source_action.clone(),
        item_actions: item_actions.clone(),
        persistence: RefCell::new(persistence),
        state_save_pending: Cell::new(false),
        load_generation: Rc::default(),
        focus_when_shown: Rc::default(),
        state: RefCell::default(),
    });

    ui.setup_security(app);
    ui.setup_layout(app);
    ui.setup_ai();
    let weak = Rc::downgrade(&ui);
    ui.highlighter.source_image.connect_button_clicked(move |_| {
        if let Some(ui) = weak.upgrade() {
            ui.view_ocr_source();
        }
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
    let keys = gtk::EventControllerKey::new();
    // Handle list edits before the text view processes the key.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    keys.connect_key_pressed({
        let ui = Rc::clone(&ui);
        move |_, key, _, modifiers| {
            if !ui.editor.has_focus() {
                return glib::Propagation::Proceed;
            }
            let mods = modifiers & gtk::accelerator_get_default_mod_mask();
            let handled = match key {
                gdk::Key::Return | gdk::Key::KP_Enter if mods.is_empty() => ui.enter_in_list(),
                gdk::Key::BackSpace if mods.is_empty() => ui.editor.is_editable() && backspace_in_list(&ui.buffer()),
                gdk::Key::Delete | gdk::Key::KP_Delete if mods == gdk::ModifierType::CONTROL_MASK => {
                    ctrl_delete_in_list(&ui.editor)
                }
                _ => false,
            };
            if handled {
                ui.editor.scroll_mark_onscreen(&ui.buffer().get_insert());
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    ui.editor.add_controller(keys);
    ui.editor_scroll.vadjustment().connect_value_changed({
        let ui = Rc::clone(&ui);
        move |_| ui.schedule_state_save()
    });
    source_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |action, _| {
            let source = !action.state().and_then(|state| state.get::<bool>()).unwrap_or(false);
            ui.set_source_mode(source);
        }
    });
    style_manager.connect_dark_notify({
        let ui = Rc::clone(&ui);
        move |manager| ui.highlighter.set_dark(manager.is_dark())
    });
    ui.sidebar.connect_open({
        let ui = Rc::clone(&ui);
        move |note| ui.select_note(note)
    });
    ui.sidebar.connect_activate_note({
        let ui = Rc::clone(&ui);
        move |note| {
            if ui.layout.split.shows_sidebar() {
                ui.open_note_focused(note);
            }
        }
    });
    new_note_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |_, _| ui.new_note()
    });
    go_to_note_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |_, _| ui.go_to_note()
    });
    new_folder_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |_, _| ui.new_folder()
    });
    let [rename_action, move_action, trash_action] = &item_actions;
    rename_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |_, _| ui.start_rename()
    });
    move_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |_, _| ui.move_to()
    });
    trash_action.connect_activate({
        let ui = Rc::clone(&ui);
        move |_, _| ui.trash()
    });
    ui.sidebar.connect_rename({
        let ui = Rc::clone(&ui);
        move |item, name| ui.rename_item(item, &name)
    });
    ui.sidebar.connect_move({
        let ui = Rc::clone(&ui);
        move |item, folder| ui.move_item(item, &folder)
    });
    // Delete in the sidebar moves the selected row to the trash, after asking.
    let sidebar_keys = gtk::EventControllerKey::new();
    sidebar_keys.connect_key_pressed({
        let window = window.clone();
        move |_, key, _, modifiers| {
            // Not while a row is being renamed: Delete edits the name then.
            let renaming = gtk::prelude::RootExt::focus(&window).is_some_and(|focus| focus.is::<gtk::Text>());
            if matches!(key, gdk::Key::Delete | gdk::Key::KP_Delete) && modifiers.is_empty() && !renaming {
                let _ = WidgetExt::activate_action(&window, "win.trash", None);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        }
    });
    ui.sidebar.widget.add_controller(sidebar_keys);
    banner.connect_button_clicked({
        let ui = Rc::clone(&ui);
        move |_| ui.show_conflict_dialog()
    });
    window.connect_close_request({
        let ui = Rc::clone(&ui);
        move |_| ui.close_requested()
    });

    window.present();
    // A vault that was moved or deleted is skipped: the user opens another one.
    if let Some(vault) = last_vault.filter(|vault| vault.is_dir()) {
        ui.load_vault(&vault);
    }
}

fn buffer_line(buffer: &gtk::TextBuffer, index: i32) -> Option<glib::GString> {
    let start = buffer.iter_at_line(index)?;
    let mut end = start;
    if !end.ends_line() {
        end.forward_to_line_end();
    }
    Some(buffer.text(&start, &end, true))
}

fn list_edits(
    buffer: &gtk::TextBuffer,
    line: &str,
    first: i32,
    change: ListChange,
) -> Vec<markdown::ListNumberEdit> {
    let following = (first..buffer.line_count()).map_while(|index| buffer_line(buffer, index));
    markdown::list_number_edits(line, following, change)
}

// Validate against the live line after GTK has performed the join. A stale
// byte index can abort GTK before it returns an error to Rust.
fn marker_bounds(buffer: &gtk::TextBuffer, first: i32, edit: &markdown::ListNumberEdit) -> Option<(i32, i32)> {
    let index = first.checked_add(i32::try_from(edit.following_index).ok()?)?;
    if index < 0 || index >= buffer.line_count() {
        return None;
    }
    let line = buffer_line(buffer, index)?;
    let digits = line.get(edit.digits.clone())?;
    if digits.is_empty()
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || !line[..edit.digits.start].bytes().all(|b| matches!(b, b' ' | b'\t'))
        || !line[edit.digits.end..].starts_with(['.', ')'])
    {
        return None;
    }
    // Both indentation and digits are ASCII, so these are also character counts.
    let base = buffer.iter_at_line(index)?.offset();
    Some((
        base.checked_add(i32::try_from(edit.digits.start).ok()?)?,
        base.checked_add(i32::try_from(edit.digits.end).ok()?)?,
    ))
}

fn apply_list_edits(buffer: &gtk::TextBuffer, first: i32, edits: Vec<markdown::ListNumberEdit>) {
    // Reject the whole batch if any range is invalid. Work backwards so later
    // replacements cannot shift earlier offsets. Never retain GTK iterators.
    let Some(bounds) = edits.iter().map(|edit| marker_bounds(buffer, first, edit)).collect::<Option<Vec<_>>>() else {
        return;
    };
    for (edit, (from, to)) in edits.into_iter().zip(bounds).rev() {
        let mut start = buffer.iter_at_offset(from);
        let mut end = buffer.iter_at_offset(to);
        buffer.delete(&mut start, &mut end);
        buffer.insert(&mut start, &edit.replacement);
    }
}

/// Keep GTK's word deletion and group the resulting number changes with it.
fn ctrl_delete_in_list(editor: &gtk::TextView) -> bool {
    let buffer = editor.buffer();
    let cursor = buffer.iter_at_mark(&buffer.get_insert());
    if !editor.is_editable() || buffer.has_selection() || !cursor.starts_line() {
        return false;
    }
    let index = cursor.line();
    let Some(line) = buffer_line(&buffer, index) else { return false };
    let first = index + 1;
    if line.is_empty() && index > 0 {
        let Some(previous) = buffer_line(&buffer, index - 1) else { return false };
        let Some(next) = buffer_line(&buffer, first) else { return false };
        if !markdown::numbered_siblings(&previous, &next) {
            return false;
        }
        let edits = list_edits(&buffer, &previous, first, ListChange::JoinLines);
        // Delete just the newline, leaving the next item's digits intact.
        buffer.begin_user_action();
        editor.emit_delete_from_cursor(gtk::DeleteType::Chars, 1);
        apply_list_edits(&buffer, index, edits);
        buffer.end_user_action();
        return true;
    }
    let edits = list_edits(&buffer, &line, first, ListChange::RemoveItem);
    if edits.is_empty() {
        return false;
    }
    buffer.begin_user_action();
    editor.emit_delete_from_cursor(gtk::DeleteType::WordEnds, 1);
    if buffer_line(&buffer, index).as_ref() != Some(&line) {
        apply_list_edits(&buffer, first, edits);
    }
    buffer.end_user_action();
    true
}

/// Intercept only joins that need renumbering. The following siblings start
/// after the joined line, except when a selection removes whole lines.
fn backspace_in_list(buffer: &gtk::TextBuffer) -> bool {
    let mut cursor = buffer.iter_at_mark(&buffer.get_insert());
    let selection = buffer.selection_bounds();
    let (anchor, first) = match selection {
        Some((start, end)) if start.line() != end.line() => {
            if start.starts_line() && end.starts_line() {
                (start.line() - 1, end.line())
            } else {
                (start.line(), end.line() + 1)
            }
        }
        None if cursor.starts_line() => (cursor.line() - 1, cursor.line() + 1),
        _ => return false,
    };
    if anchor < 0 {
        return false;
    }
    let Some(previous) = buffer_line(buffer, anchor) else { return false };
    let edits = list_edits(buffer, &previous, first, ListChange::JoinLines);
    if edits.is_empty() {
        return false;
    }

    buffer.begin_user_action();
    let deleted = if selection.is_some() {
        buffer.delete_selection(true, true)
    } else {
        buffer.backspace(&mut cursor, true, true)
    };
    if deleted {
        // The join has removed one or more lines. The first surviving sibling
        // is now immediately below the anchor, even for a multi-line selection.
        apply_list_edits(buffer, anchor + 1, edits);
    }
    buffer.end_user_action();
    deleted
}

impl Ui {
    fn toast(&self, message: &str) {
        self.notify(adw::Toast::builder().title(message).use_markup(false).build());
    }

    fn notify(&self, toast: adw::Toast) {
        {
            let mut active = self.notifications.borrow_mut();
            active.retain(|item| item.upgrade().is_some());
            active.push(toast.downgrade());
        }
        self.toasts.add_toast(toast);
    }

    /// The buffer shown in the editor: the open note's, or the blank one.
    fn buffer(&self) -> gtk::TextBuffer {
        self.editor.buffer()
    }

    fn editor_text(&self) -> String {
        buffer_text(&self.buffer())
    }

    /// Replaces the text of the shown buffer with the version on disk, without
    /// undo history (Ctrl+Z must not bring back text that was replaced), and
    /// marks it as having no unsaved edits.
    fn replace_text(&self, text: &str) {
        self.fill_buffer(&self.buffer(), text);
        // Style at once, so a reloaded note never shows unstyled.
        self.highlighter.apply(&self.buffer());
    }

    /// Sets `buffer`'s text without undo history and marks it unmodified.
    fn fill_buffer(&self, buffer: &gtk::TextBuffer, text: &str) {
        self.state.borrow_mut().loading = true;
        buffer.begin_irreversible_action();
        profile::time("  set_text", || buffer.set_text(text));
        buffer.end_irreversible_action();
        self.state.borrow_mut().loading = false;
        buffer.set_modified(false);
    }

    /// A new buffer for a note, sharing the editor's tags. Its signals act only
    /// while it is shown.
    fn new_buffer(self: &Rc<Self>) -> gtk::TextBuffer {
        let buffer = gtk::TextBuffer::new(Some(&self.blank.tag_table()));
        self.highlighter.watch_selection(&buffer);
        buffer.set_enable_undo(true);
        let weak = Rc::downgrade(self);
        buffer.connect_changed(move |buffer| {
            if let Some(ui) = weak.upgrade()
                && ui.buffer() == *buffer
            {
                ui.highlighter.invalidate_positions();
                ui.schedule_restyle(true);
            }
        });
        let weak = Rc::downgrade(self);
        buffer.connect_cursor_position_notify(move |buffer| {
            if let Some(ui) = weak.upgrade()
                && ui.buffer() == *buffer
            {
                ui.schedule_restyle(false);
                ui.schedule_state_save();
            }
        });
        // Typing, undoing back to the saved text, saving.
        let weak = Rc::downgrade(self);
        buffer.connect_modified_changed(move |_| {
            if let Some(ui) = weak.upgrade() {
                ui.update_unsaved();
            }
        });
        buffer
    }

    /// Reflect the current note and unsaved edits in both the header and sidebar.
    fn update_unsaved(&self) {
        let shown = self.state.borrow().open.as_ref().map(|note| (note.path.clone(), note.buffer.clone()));
        let shown_dirty = shown.as_ref().is_some_and(|(_, buffer)| buffer.is_modified());
        self.layout.set_note(shown.as_ref().map(|(path, _)| path), shown_dirty);
        let unsaved = self.unsaved_notes();
        self.save_action.set_enabled(shown_dirty);
        self.sidebar.set_unsaved(&unsaved);
    }

    /// The notes with unsaved edits, the shown one first.
    fn unsaved_notes(&self) -> Vec<NotePath> {
        let state = self.state.borrow();
        state.open.iter().chain(&state.unsaved).filter(|note| note.is_dirty()).map(|note| note.path.clone()).collect()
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
                ui.highlighter.apply(&ui.buffer());
            } else {
                ui.highlighter.update_hidden(&ui.buffer(), false);
            }
        };
        if self.buffer().char_count() > LARGE_NOTE_CHARS {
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
        if self.state.borrow().open.is_none() || self.buffer().has_selection() {
            return false;
        }
        let buffer = self.buffer();
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        let mut line_start = buffer.iter_at_offset(cursor.offset());
        line_start.set_line_offset(0);
        let mut line_end = buffer.iter_at_offset(cursor.offset());
        if !line_end.ends_line() {
            line_end.forward_to_line_end();
        }
        let line = buffer.text(&line_start, &line_end, true);
        let before_cursor = buffer.text(&line_start, &cursor, true);
        let Some(action) = markdown::list_enter(&line, before_cursor.len()) else {
            return false;
        };
        let line_offset = line_start.offset();
        buffer.begin_user_action();
        match action {
            ListEnter::Continue(text) => {
                let first = cursor.line() + 1;
                let edits = list_edits(&buffer, &line, first, ListChange::InsertItem);
                apply_list_edits(&buffer, first, edits);
                buffer.insert_at_cursor(&text);
            }
            ListEnter::End(range) => {
                let chars = |byte: usize| i32::try_from(line[..byte].chars().count()).unwrap_or(0);
                let mut start = buffer.iter_at_offset(line_offset + chars(range.start));
                let mut end = buffer.iter_at_offset(line_offset + chars(range.end));
                buffer.delete(&mut start, &mut end);
            }
        }
        buffer.end_user_action();
        true
    }

    /// Switches between source mode and live preview, keeping the cursor in view.
    fn set_source_mode(self: &Rc<Self>, source: bool) {
        self.source_action.set_state(&source.to_variant());
        self.highlighter.set_live(&self.buffer(), !source);
        if let Some(workspace) = self.persistence.borrow_mut().workspace_mut() {
            workspace.source_mode = source;
        }
        self.schedule_state_save();
    }

    /// Records the open note's cursor and first visible line in the workspace.
    fn record_position(&self) {
        let Some(path) = self.state.borrow().open.as_ref().map(|open| open.path.clone()) else {
            return;
        };
        let Some(path) = path.as_path().to_str().map(str::to_owned) else { return };
        let text = self.editor_text();
        let cursor = self.buffer().cursor_position();
        // The adjustment's value is the buffer y coordinate at the top of the view.
        // (`iter_at_location` would need an x over text; x = 0 is in the margin.)
        let y = self.editor_scroll.vadjustment().value() as i32;
        let top = self.editor.line_at_y(y).0.offset();
        let position = NotePosition {
            cursor: workspace::char_to_byte(&text, cursor),
            top: workspace::char_to_byte(&text, top),
            path: path.clone(),
        };
        if let Some(workspace) = self.persistence.borrow_mut().workspace_mut() {
            workspace.remember(position);
            workspace.open_note = Some(path);
        }
    }

    /// Places the cursor and scrolls where the user left `path` last time, then
    /// shows the note once it is laid out (see `show_when_settled`).
    fn restore_position(&self, path: &NotePath, text: &str) {
        let position = path.as_path().to_str().and_then(|path| {
            let persistence = self.persistence.borrow();
            persistence.workspace()?.position(path).cloned()
        });
        let (cursor, top) = match position {
            Some(position) => (
                workspace::byte_to_char(text, position.cursor),
                workspace::byte_to_char(text, position.top),
            ),
            None => (0, 0),
        };
        self.buffer().place_cursor(&self.buffer().iter_at_offset(cursor));
        let top = self.buffer().iter_at_offset(top);
        let mark = match self.buffer().mark(RESTORE_TOP_MARK) {
            Some(mark) => {
                self.buffer().move_mark(&mark, &top);
                mark
            }
            None => self.buffer().create_mark(Some(RESTORE_TOP_MARK), &top, true),
        };
        // Not `scroll_to_mark`: GTK animates that once the editor is visible, and
        // the cover would wait for the animation. `show_when_settled` sets the
        // scroll position directly.
        self.show_when_settled(mark);
    }

    /// Call before loading another note. GTK lays out new text, performs the
    /// queued scroll and the checkboxes are placed only over the next frames, so
    /// the new note would first show at the top, then jump, with checkboxes
    /// blinking. Instead, a still image of the editor as it is now covers it until
    /// `show_when_settled` removes it: the view goes from the old note straight to
    /// the new one, in place. Before the editor has been drawn at its size
    /// (startup) there is nothing to show, so it is made transparent instead.
    fn cover_editor(&self) {
        if self.cover.is_visible() || self.editor.opacity() == 0.0 {
            return; // Still covered from a note loaded a moment ago.
        }
        if self.editor_scroll.is_mapped() && self.editor_scroll.width() > 0 {
            let image = gtk::WidgetPaintable::new(Some(&self.editor_scroll)).current_image();
            self.cover.set_paintable(Some(&image));
            self.cover.set_visible(true);
        } else {
            self.editor.set_opacity(0.0);
        }
    }

    /// Scrolls the newly loaded note so `top` is the first visible line, and
    /// removes the cover (`cover_editor`) once it has settled. Checked once per
    /// frame (tick callbacks run while the editor is mapped), because GTK measures
    /// the new text only after the first frame. Each frame, the scroll position is
    /// set directly to where `top` now is (clamped to what can be scrolled), not
    /// with `scroll_to_mark`, which animates. The note has settled when:
    /// - the view is at that position,
    /// - `top`'s position in the view has not changed since the previous frame,
    ///   and
    /// - no checkbox move is pending.
    ///
    /// After a bounded number of frames it is uncovered regardless.
    fn show_when_settled(&self, top: gtk::TextMark) {
        const FIRST_SHOW_TICK: u32 = 2;
        const STABLE_TICKS: u32 = 1;
        const LAST_SHOW_TICK: u32 = 20; // About 0.33 s at 60 Hz.
        let generation = self.load_generation.get().wrapping_add(1);
        self.load_generation.set(generation);
        let current = Rc::clone(&self.load_generation);
        let focus_when_shown = Rc::clone(&self.focus_when_shown);
        let cover = self.cover.clone();
        let overlays_settled = self.highlighter.overlays_settled_probe();
        let started = std::time::Instant::now();
        let ticks = Cell::new(0u32);
        let last_offset = Cell::new(f64::NAN);
        let stable = Cell::new(0u32);
        let _ = self.editor.add_tick_callback(move |editor, _| {
            if current.get() != generation {
                // A newer note was loaded; its own callback uncovers the editor.
                return glib::ControlFlow::Break;
            }
            ticks.set(ticks.get() + 1);
            let tick = ticks.get();
            let Some(adjustment) = editor.vadjustment() else {
                return glib::ControlFlow::Continue;
            };
            let top_iter = editor.buffer().iter_at_mark(&top);
            let line_y = f64::from(editor.line_yrange(&top_iter).0);
            let target = line_y.clamp(0.0, (adjustment.upper() - adjustment.page_size()).max(0.0));
            if (adjustment.value() - target).abs() >= 0.5 {
                adjustment.set_value(target);
            }
            let value = adjustment.value();
            let arrived = (value - target).abs() < 0.5;
            // Where `top` is drawn relative to the top of the view.
            let offset = line_y - value;
            if (offset - last_offset.get()).abs() < 0.5 {
                stable.set(stable.get() + 1);
            } else {
                stable.set(0);
                last_offset.set(offset);
            }
            profile::note(|| {
                format!(
                    "  frame {tick}: value={value:.0} target={target:.0} upper={:.0} page={:.0} \
                     top_offset={offset:.0} arrived={arrived} overlays_settled={}",
                    adjustment.upper(),
                    adjustment.page_size(),
                    overlays_settled(),
                )
            });
            let settled =
                tick >= FIRST_SHOW_TICK && arrived && stable.get() >= STABLE_TICKS && overlays_settled();
            if settled || tick >= LAST_SHOW_TICK {
                profile::note(|| {
                    format!(
                        "uncovered after {tick} frames, {:.1} ms",
                        started.elapsed().as_secs_f64() * 1000.0
                    )
                });
                editor.set_opacity(1.0);
                cover.set_visible(false);
                cover.set_paintable(None::<&gtk::gdk::Paintable>);
                if focus_when_shown.take() {
                    editor.grab_focus();
                }
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    /// Writes the state a short while after the last change, so scrolling or
    /// moving the cursor does not write a file each time.
    fn schedule_state_save(self: &Rc<Self>) {
        if self.state_save_pending.replace(true) {
            return;
        }
        let ui = Rc::clone(self);
        glib::timeout_add_local_once(STATE_SAVE_DELAY, move || {
            ui.state_save_pending.set(false);
            ui.save_state();
        });
    }

    /// Records the open note's position and writes all state now.
    fn save_state(&self) {
        self.record_position();
        self.persistence.borrow().save();
    }

    /// Records the window's size for the next launch. Its unmaximized size is kept
    /// while maximized; nothing is recorded while fullscreen.
    fn record_window(&self) {
        if self.window.is_fullscreen() {
            return;
        }
        let (width, height) = self.window.default_size();
        let maximized = self.window.is_maximized();
        let (sidebar_width, sidebar_hidden) = self.layout.sidebar_state();
        let mut persistence = self.persistence.borrow_mut();
        let window = &mut persistence.app_mut().window;
        if !maximized {
            window.width = width;
            window.height = height;
        }
        window.maximized = maximized;
        window.sidebar_width = sidebar_width;
        window.sidebar_hidden = sidebar_hidden;
    }

    /// Records that the shown note's text now matches `version` on disk.
    fn mark_saved(&self, version: NoteVersion) {
        if let Some(open) = self.state.borrow_mut().open.as_mut() {
            open.version = version;
            open.conflict = None;
        }
        self.buffer().set_modified(false);
        self.banner.set_revealed(false);
    }

    /// Saves the shown note if it has unsaved edits. Returns `false` if edits
    /// remain unsaved.
    fn save_current(&self) -> bool {
        let (vault, path, version) = {
            let state = self.state.borrow();
            match (&state.vault, &state.open) {
                (Some(vault), Some(open)) if open.is_dirty() => (vault.clone(), open.path.clone(), open.version),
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
                !self.state.borrow().open.as_ref().is_some_and(OpenNote::is_dirty)
            }
            Err(err) => {
                self.toast(&format!("Could not save “{path}”: {err}"));
                false
            }
        }
    }

    /// Saves the notes with unsaved edits for which `wanted` is true. Notes not
    /// shown are dropped once saved. Returns `false` if any edits remain unsaved.
    fn save_where(&self, wanted: impl Fn(&NotePath) -> bool) -> bool {
        let shown = self.state.borrow().open.as_ref().map(|open| open.path.clone());
        let mut saved = shown.is_none_or(|path| !wanted(&path)) || self.save_current();
        let Some(vault) = self.state.borrow().vault.clone() else { return saved };
        let pending: Vec<(NotePath, NoteVersion, String)> = self
            .state
            .borrow()
            .unsaved
            .iter()
            .filter(|note| note.is_dirty() && wanted(&note.path))
            .map(|note| (note.path.clone(), note.version, note.text()))
            .collect();
        for (path, version, text) in pending {
            // The disk version when it changed since the note was read, and
            // whether that is just the same text.
            let conflict = match vault.write_note(&path, &text, Some(version)) {
                Ok(_) => None,
                Err(VaultError::Conflict(_)) => match vault.check_note(&path, version) {
                    Ok(DiskState::Changed(disk)) if disk.text == text => None,
                    Ok(DiskState::Changed(disk)) => Some(Some(disk)),
                    Ok(DiskState::Missing) => Some(None),
                    Ok(DiskState::Unchanged) | Err(_) => {
                        self.toast(&format!("Could not save “{path}”."));
                        saved = false;
                        continue;
                    }
                },
                Err(err) => {
                    self.toast(&format!("Could not save “{path}”: {err}"));
                    saved = false;
                    continue;
                }
            };
            match conflict {
                None => {
                    // Saved: no longer needed in memory. Dropped outside the borrow.
                    let removed = {
                        let mut state = self.state.borrow_mut();
                        let index = state.unsaved.iter().position(|note| note.path == path);
                        index.map(|index| state.unsaved.remove(index))
                    };
                    drop(removed);
                }
                Some(disk) => {
                    if let Some(note) = self.state.borrow_mut().unsaved.iter_mut().find(|note| note.path == path) {
                        note.conflict = Some(Conflict { disk });
                    }
                    self.toast(&format!("“{path}” changed on disk. Open it to resolve the conflict."));
                    saved = false;
                }
            }
        }
        self.update_unsaved();
        saved
    }

    /// Asks whether to save the notes with unsaved edits, then calls `then`,
    /// unless the user cancels or saving fails. Calls it at once if there are none.
    fn confirm_unsaved(self: &Rc<Self>, heading: &str, then: impl Fn() + 'static) {
        let unsaved = self.unsaved_notes();
        if unsaved.is_empty() {
            then();
            return;
        }
        let list: Vec<String> = unsaved.iter().map(|path| format!("• {path}")).collect();
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(format!("These notes have unsaved changes:\n{}", list.join("\n")))
            .default_response("save")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("discard", "Discard"), ("save", "Save All")]);
        dialog.set_response_appearance("discard", adw::ResponseAppearance::Destructive);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        let ui = Rc::clone(self);
        dialog.connect_response(None, move |_, response| match response {
            "save" => {
                if ui.save_where(|_| true) {
                    then();
                }
            }
            "discard" => {
                ui.discard_unsaved();
                then();
            }
            _ => {}
        });
        dialog.present(Some(&self.window));
    }

    /// Forgets all unsaved edits; the shown note goes back to its disk version.
    fn discard_unsaved(&self) {
        let dropped = std::mem::take(&mut self.state.borrow_mut().unsaved);
        drop(dropped);
        let shown = self.state.borrow().open.as_ref().filter(|open| open.is_dirty()).map(|open| open.path.clone());
        if let Some(path) = shown {
            let vault = self.state.borrow().vault.clone();
            match vault.map(|vault| vault.read_note(&path)) {
                Some(Ok(note)) => self.reload_open_note(note),
                _ => self.close_open_note(),
            }
        }
        self.update_unsaved();
    }

    fn close_requested(self: &Rc<Self>) -> glib::Propagation {
        if self.security.busy.get() || self.has_locked_drafts() {
            self.toast("Finish the vault operation or unlock to review unsaved notes before closing.");
            return glib::Propagation::Stop;
        }
        if self.reviewing_ocr() {
            return glib::Propagation::Stop;
        }
        if !self.state.borrow().close_confirmed && !self.unsaved_notes().is_empty() {
            let ui = Rc::clone(self);
            self.confirm_unsaved("Save Changes Before Closing?", move || {
                ui.state.borrow_mut().close_confirmed = true;
                ui.window.close();
            });
            return glib::Propagation::Stop;
        }
        self.close_ocr();
        self.record_window();
        self.save_state();
        glib::Propagation::Proceed
    }

    fn choose_vault(self: &Rc<Self>) {
        if self.has_locked_drafts() {
            self.unlock_locked();
            return;
        }
        if self.security.busy.get() {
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
        // Resolve a mistaken selection before asking the user to discard edits.
        let ui = Rc::clone(self);
        match Vault::is_encrypted_folder(path) {
            Err(VaultError::VaultInternal(root)) => {
                let dialog = adw::AlertDialog::builder()
                    .heading("Open the Encrypted Vault?")
                    .body(format!(
                        "The selected folder stores internal vault files. Open the vault containing it instead?\n\n{}",
                        root.display()
                    ))
                    .body_use_markup(false)
                    .close_response("cancel")
                    .default_response("open")
                    .build();
                dialog.add_responses(&[("cancel", "Cancel"), ("open", "Open Vault")]);
                dialog.set_response_appearance("open", adw::ResponseAppearance::Suggested);
                dialog.connect_response(Some("open"), move |_, _| ui.load_vault(&root));
                dialog.present(Some(&self.window));
            }
            Err(err) => self.toast(&format!("Could not open vault: {err}")),
            Ok(_) => {
                let path = path.to_owned();
                self.confirm_unsaved("Save Changes Before Opening Another Vault?", move || {
                    ui.open_selected_vault(&path);
                });
            }
        }
    }

    fn open_selected_vault(self: &Rc<Self>, path: &Path) {
        match Vault::open(path) {
            Ok(vault) => self.attach_vault(vault, None),
            Err(VaultError::Locked(root)) => {
                let relock = self.security.identity.get().is_some() && self.security.locked.borrow().as_ref() == Some(&root);
                if self.state.borrow().vault.is_none() && !self.has_locked_drafts() {
                    self.show_locked(root.clone());
                }
                self.authenticate(root, relock);
            }
            Err(err) => self.toast(&format!("Could not open vault: {err}")),
        }
    }

    fn attach_vault(self: &Rc<Self>, vault: Vault, identity: Option<[u8; 32]>) {
        if self.has_locked_drafts() && self.security.identity.get() != identity {
            self.toast("Unlock the original vault to recover your edits.");
            return;
        }
        let switching = self.state.borrow().vault.is_some();
        if switching && self.reviewing_ocr() {
            return;
        }
        // Subscribe before scanning so no changes are missed.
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
        let tree = match vault.scan() {
            Ok(tree) => tree,
            Err(err) => {
                self.toast(&format!("Could not open vault: {err}"));
                return;
            }
        };
        if switching {
            self.close_ocr();
        }
        let issues = vault.issues().len();
        let generation = self.security.next_generation();
        let title = vault
            .root()
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| vault.root().display().to_string());

        // Keep where the user was in the previous vault, then switch workspaces.
        self.save_state();
        let (source_mode, open_note) = {
            let mut persistence = self.persistence.borrow_mut();
            let workspace = persistence.open_vault(vault.root(), vault.local_key());
            (workspace.source_mode, workspace.open_note.clone())
        };

        // Unsaved edits were saved or discarded before (`confirm_unsaved`).
        let previous = {
            let mut state = self.state.borrow_mut();
            state.vault = Some(vault);
            state.watcher = watcher;
            state.vanished = None;
            (state.open.take(), std::mem::take(&mut state.unsaved))
        };
        drop(previous);
        self.security.opened(identity);
        self.layout.set_vault(Some(&title));
        self.refresh_recent_vaults();
        self.toasts.set_child(Some(&self.layout.split));
        let drafts = self.security.drafts.take();
        let draft = drafts.first().map(|note| note.path.clone());
        self.state.borrow_mut().unsaved = drafts;
        self.index_new_vault();
        self.show_blank();
        if issues > 0 {
            self.toast(&format!("Vault opened with {issues} issue(s). Some items may be missing or recovered."));
        } else if tree.notes.is_empty() {
            self.toast("This folder contains no Markdown notes yet. Create one with Ctrl+N.");
        }
        self.set_tree(tree);
        for action in &self.item_actions {
            action.set_enabled(true);
        }
        self.window.set_title(Some(&format!("{title} — Vibemata Notes")));
        self.set_source_mode(source_mode);
        // A note that no longer exists is skipped. Then type straight into it: the
        // restored cursor is only drawn, and arrow keys only move it, while the
        // editor has focus (not the note tree).
        let open_note = open_note
            .and_then(|note| NotePath::new(note).ok())
            .filter(|note| self.state.borrow().tree.notes.contains(note));
        let restored_edits = draft.is_some();
        if let Some(note) = draft.or(open_note) {
            self.open_note_focused(note);
        }
        self.persistence.borrow().save();

        self.update_unsaved();
        if restored_edits {
            self.check_open_note();
        }

        // Ends when the watcher is dropped (e.g. another vault is opened).
        let ui = Rc::clone(self);
        glib::spawn_future_local(async move {
            while let Ok(changes) = receiver.recv().await {
                if ui.security.generation.get() != generation {
                    break;
                }
                ui.on_vault_changed(&changes);
            }
        });
    }

    fn on_vault_changed(self: &Rc<Self>, changes: &VaultChanges) {
        self.refresh_note_list();
        self.check_open_note();
        self.index_changes(changes);
    }

    /// Shows the vault's folders and notes in the sidebar, keeping the open note
    /// selected.
    fn set_tree(&self, tree: VaultTree) {
        let open = self.state.borrow().open.as_ref().map(|open| open.path.clone());
        self.sidebar.set_tree(&tree, open.as_ref());
        self.state.borrow_mut().tree = tree;
    }

    fn refresh_note_list(&self) {
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        match vault.scan() {
            Ok(tree) => {
                let changed = tree != self.state.borrow().tree;
                if changed {
                    self.set_tree(tree);
                }
            }
            Err(err) => self.toast(&format!("Could not list notes: {err}")),
        }
    }

    /// Compares the shown note, and the notes with unsaved edits, with the disk
    /// and reacts to external changes.
    fn check_open_note(&self) {
        self.check_unsaved_notes();
        let (vault, path, version, dirty) = {
            let state = self.state.borrow();
            let (Some(vault), Some(open)) = (&state.vault, &state.open) else { return };
            (vault.clone(), open.path.clone(), open.version, open.is_dirty())
        };
        match vault.check_note(&path, version) {
            Ok(DiskState::Unchanged) => {
                // E.g. the other app reverted its change: nothing left to resolve.
                if let Some(open) = self.state.borrow_mut().open.as_mut() {
                    open.conflict = None;
                }
                self.banner.set_revealed(false);
            }
            Ok(DiskState::Changed(note)) if !dirty => self.reload_open_note(note),
            Ok(DiskState::Changed(note)) if note.text == self.editor_text() => {
                self.mark_saved(note.version);
            }
            Ok(DiskState::Changed(note)) => self.set_conflict(Some(note)),
            Ok(DiskState::Missing) if !dirty => self.close_vanished_note(&path),
            Ok(DiskState::Missing) => self.set_conflict(None),
            Err(err) => self.toast(&format!("Could not check “{path}”: {err}")),
        }
    }

    /// Marks notes with unsaved edits that are not shown as conflicted when they
    /// changed on disk, or drops them when the disk now holds their text. The
    /// conflict is shown and resolved when the note is opened.
    fn check_unsaved_notes(&self) {
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        let notes: Vec<(NotePath, NoteVersion, String)> = self
            .state
            .borrow()
            .unsaved
            .iter()
            .map(|note| (note.path.clone(), note.version, note.text()))
            .collect();
        let mut saved = Vec::new();
        for (path, version, text) in notes {
            let conflict = match vault.check_note(&path, version) {
                Ok(DiskState::Unchanged) | Err(_) => None,
                Ok(DiskState::Changed(disk)) if disk.text == text => {
                    saved.push(path);
                    continue;
                }
                Ok(DiskState::Changed(disk)) => Some(Conflict { disk: Some(disk) }),
                Ok(DiskState::Missing) => Some(Conflict { disk: None }),
            };
            if let Some(note) = self.state.borrow_mut().unsaved.iter_mut().find(|note| note.path == path) {
                note.conflict = conflict;
            }
        }
        if !saved.is_empty() {
            let removed: Vec<OpenNote> = {
                let mut state = self.state.borrow_mut();
                let (removed, kept): (Vec<OpenNote>, Vec<OpenNote>) =
                    std::mem::take(&mut state.unsaved).into_iter().partition(|note| saved.contains(&note.path));
                state.unsaved = kept;
                removed
            };
            drop(removed);
            self.update_unsaved();
        }
    }

    /// Loads the disk version of the shown note, keeping cursor and scroll position.
    fn reload_open_note(&self, note: Note) {
        let cursor = self.buffer().cursor_position();
        let adjustment = self.editor_scroll.vadjustment();
        let scroll = adjustment.value();
        self.replace_text(&note.text);
        self.buffer().place_cursor(&self.buffer().iter_at_offset(cursor));
        self.mark_saved(note.version);
        // The new text is laid out asynchronously; restore the scroll position afterwards.
        glib::idle_add_local_once(move || adjustment.set_value(scroll));
    }

    fn set_conflict(&self, disk: Option<Note>) {
        if let Some(open) = self.state.borrow_mut().open.as_mut() {
            open.conflict = Some(Conflict { disk });
        }
        self.show_conflict_banner();
    }

    /// Shows or hides the conflict banner for the shown note.
    fn show_conflict_banner(&self) {
        let title = {
            let state = self.state.borrow();
            state.open.as_ref().and_then(|open| {
                let conflict = open.conflict.as_ref()?;
                let path = &open.path;
                Some(match conflict.disk {
                    Some(_) => format!("“{path}” changed on disk while you were editing it."),
                    None => format!("“{path}” was deleted or moved on disk while you were editing it."),
                })
            })
        };
        if let Some(title) = &title {
            self.banner.set_title(title);
        }
        self.banner.set_revealed(title.is_some());
    }

    fn show_conflict_dialog(self: &Rc<Self>) {
        self.check_open_note(); // Show the latest disk state.
        let (path, disk) = {
            let state = self.state.borrow();
            let Some(open) = &state.open else { return };
            let Some(conflict) = &open.conflict else { return };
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
            let (Some(vault), Some(open)) = (&state.vault, &state.open) else { return };
            let Some(conflict) = &open.conflict else { return };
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

    /// Closes the shown note, dropping any unsaved edits to it.
    fn close_open_note(&self) {
        let closed = self.state.borrow_mut().open.take();
        self.show_blank();
        drop(closed);
        self.sidebar.reveal(None);
        self.update_unsaved();
    }

    /// Shows the empty, read-only editor of "no note open".
    fn show_blank(&self) {
        self.editor.set_buffer(Some(&self.blank));
        self.highlighter.apply(&self.blank);
        self.editor.set_sensitive(false);
        self.save_action.set_enabled(false);
        self.banner.set_revealed(false);
    }

    /// Closes a clean note that disappeared from disk, offering to restore it.
    fn close_vanished_note(&self, path: &NotePath) {
        let text = self.editor_text();
        self.close_open_note();
        self.state.borrow_mut().vanished = Some((path.clone(), text));
        self.notify(
            adw::Toast::builder()
                .title(format!("“{path}” was deleted or moved on disk."))
                .use_markup(false)
                .button_label("Restore")
                .action_name("win.restore-note")
                .timeout(10)
                .build(),
        );
    }

    fn restore_vanished(self: &Rc<Self>) {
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
                self.select_note(path);
            }
            Err(err) => self.toast(&format!("Could not restore the note: {err}")),
        }
    }

    /// Shows `path` like [`Ui::select_note`] and puts the cursor in the editor
    /// once the note is shown.
    fn open_note_focused(self: &Rc<Self>, path: NotePath) {
        self.layout.split.set_show_sidebar(false);
        let generation = self.load_generation.get();
        self.focus_when_shown.set(true);
        self.select_note(path.clone());
        if self.load_generation.get() == generation {
            // Nothing was loaded: already shown, or it could not be read.
            self.focus_when_shown.set(false);
            if self.state.borrow().open.as_ref().is_some_and(|open| open.path == path) {
                self.editor.grab_focus();
            }
        }
    }

    /// Shows `path` in the editor and selects it in the sidebar. The note left
    /// keeps its unsaved edits, undo history included; nothing is saved.
    fn select_note(self: &Rc<Self>, path: NotePath) {
        let (vault, previous) = {
            let state = self.state.borrow();
            let Some(vault) = state.vault.clone() else { return };
            (vault, state.open.as_ref().map(|open| open.path.clone()))
        };
        if previous.as_ref() == Some(&path) {
            self.sidebar.reveal(Some(&path));
            return;
        }
        // Its unsaved edits, if it has any, or else its text on disk.
        let kept = {
            let mut state = self.state.borrow_mut();
            let index = state.unsaved.iter().position(|note| note.path == path);
            index.map(|index| state.unsaved.remove(index))
        };
        let had_unsaved = kept.is_some();
        let note = match kept {
            Some(note) => note,
            None => match vault.read_note(&path) {
                Ok(disk) => {
                    let buffer = self.new_buffer();
                    self.fill_buffer(&buffer, &disk.text);
                    OpenNote { path: path.clone(), version: disk.version, buffer, conflict: None }
                }
                Err(err) => {
                    self.toast(&format!("Could not open “{path}”: {err}"));
                    self.sidebar.reveal(previous.as_ref());
                    return;
                }
            },
        };
        let text = note.text();
        let buffer = note.buffer.clone();

        profile::note(|| format!("open {path}: {} bytes", text.len()));
        // Keep where the user was in the note being left.
        profile::time("record previous position", || self.record_position());
        profile::time("cover editor", || self.cover_editor());
        // Not focused during the switch (see `focus_when_shown`); the focus
        // comes back once the note is shown.
        if self.editor.has_focus() {
            self.focus_when_shown.set(true);
            GtkWindowExt::set_focus(&self.window, None::<&gtk::Widget>);
        }
        // The note left stays in memory only if it has unsaved edits.
        let left = {
            let mut state = self.state.borrow_mut();
            let left = state.open.replace(note);
            match left {
                Some(left) if left.is_dirty() => {
                    state.unsaved.push(left);
                    None
                }
                left => left,
            }
        };
        drop(left);
        // Swapping buffers while scrolled down left the new text drawn out of view
        // (suspected stale scroll offset in GTK); `restore_position` scrolls the
        // new note to its place afterwards.
        self.editor_scroll.vadjustment().set_value(0.0);
        self.editor.set_buffer(Some(&buffer));
        // Style at once, so the note never shows unstyled.
        profile::time("style", || self.highlighter.apply(&buffer));
        profile::time("restore position", || self.restore_position(&path, &text));
        self.sidebar.reveal(Some(&path));
        self.editor.set_sensitive(true);
        self.show_conflict_banner();
        self.update_unsaved();
        if had_unsaved {
            // It may have changed on disk while it was not shown.
            self.check_open_note();
        }
        self.schedule_state_save();
    }
}

#[cfg(test)]
mod list_buffer_tests {
    use super::*;

    #[test]
    #[ignore = "requires a GTK display"]
    fn list_deletions_renumber_and_undo_restores_the_buffer() {
        gtk::init().unwrap();
        let buffer = gtk::TextBuffer::new(None);
        buffer.set_enable_undo(true);
        for (removed, joined) in [("", "19. dsd"), ("text", "19. dsdtext")] {
            let original = format!("18.\n19. dsd\n{removed}\n21. next\n22. last");
            buffer.set_text(&original);
            buffer.place_cursor(&buffer.iter_at_line(2).unwrap());
            assert!(backspace_in_list(&buffer));
            assert_eq!(buffer_text(&buffer), format!("18.\n{joined}\n20. next\n21. last"));
            buffer.undo();
            assert_eq!(buffer_text(&buffer), original);
        }

        buffer.set_text("19. dsd\n20. delete\n21. delete\n22. next\n23.");
        buffer.select_range(&buffer.iter_at_line(1).unwrap(), &buffer.iter_at_line(3).unwrap());
        assert!(backspace_in_list(&buffer));
        assert_eq!(buffer_text(&buffer), "19. dsd\n20. next\n21.");

        let editor = gtk::TextView::builder().buffer(&buffer).build();
        for original in ["19. prev\n20. example\n21. next\n22.", "19. prev\n\n21. next\n22."] {
            buffer.set_text(original);
            buffer.place_cursor(&buffer.iter_at_line(1).unwrap());
            assert!(ctrl_delete_in_list(&editor));
            assert!(buffer_text(&buffer).ends_with("\n20. next\n21."));
            buffer.undo();
            assert_eq!(buffer_text(&buffer), original);
        }
        buffer.set_text("19. prev\n\n20. next");
        buffer.place_cursor(&buffer.iter_at_line(1).unwrap());
        assert!(ctrl_delete_in_list(&editor));
        assert_eq!(buffer_text(&buffer), "19. prev\n20. next");
        buffer.place_cursor(&buffer.iter_at_offset(2));
        assert!(!ctrl_delete_in_list(&editor));

        // A pending edit from a longer, indented list must never address
        // byte 15 on the shorter bullet that replaced it.
        let indent = " ".repeat(14);
        buffer.set_text(&format!("- [x] done\n{indent}1. one\n{indent}2. two\n{indent}3. three"));
        let edits = list_edits(&buffer, &format!("{indent}1. one"), 2, ListChange::InsertItem);
        assert_eq!(edits.len(), 2);
        let mixed = format!("- [x] done\n{indent}1. one\n- 📝\n{indent}3. three");
        buffer.set_text(&mixed);
        apply_list_edits(&buffer, 2, edits);
        assert_eq!(buffer_text(&buffer), mixed);

        mixed_list_layout(&editor, &buffer);
    }

    // Run on the same GTK thread as the buffer assertions above.
    fn mixed_list_layout(editor: &gtk::TextView, buffer: &gtk::TextBuffer) {
        editor.set_wrap_mode(gtk::WrapMode::WordChar);
        let scroll = gtk::ScrolledWindow::builder().child(editor).build();
        let window = gtk::Window::builder().default_width(640).default_height(480).child(&scroll).build();
        let highlighter = Highlighter::new(editor, false, true);
        let settled = highlighter.overlays_settled_probe();
        window.present();
        let markdown = concat!(
            "==important== and `inline`\n\n> quote\n> continued\n\n---\n\n",
            "```rust\nlet x = 1;\n```\n\n- [X] done\n- [ ] task\n\n1. one\n2. two\n\n"
        );
        buffer.set_text(markdown);
        buffer.place_cursor(&buffer.end_iter());
        highlighter.apply(buffer);
        let visible = || buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        assert!(visible().starts_with("important and inline\n"));
        assert!(visible().contains("rust\nlet x = 1;\n"));
        assert!(!visible().contains("```"));
        let label = markdown.find("rust").unwrap() as i32;
        let label_tags = || buffer.iter_at_offset(label).tags();
        assert!(label_tags().iter().any(|tag| tag.letter_spacing() > 0));
        assert!(label_tags().iter().all(|tag| tag.text_transform() == gtk::pango::TextTransform::None));
        buffer.place_cursor(&buffer.iter_at_offset(label + 1));
        highlighter.update_hidden(buffer, false);
        assert!(visible().contains("```rust"));

        // The sample is ASCII up to both task markers.
        for task in ["- [X]", "- [ ]"] {
            let start = markdown.find(task).unwrap() as i32;
            let at = |step| buffer.iter_at_offset(start + step);
            let covered = || at(0).tags().iter().any(|tag| tag.is_scale_set() && tag.scale() < 0.1);
            for step in [0, 1, 2, 3, 4, 5, 6] {
                buffer.place_cursor(&at(step));
                highlighter.update_hidden(buffer, false);
                assert_eq!(buffer.cursor_position(), start + step);
                assert!(!covered());
            }
            buffer.place_cursor(&at(7));
            highlighter.update_hidden(buffer, false);
            assert!(covered());
            buffer.select_range(&at(3), &at(1));
            highlighter.update_hidden(buffer, false);
            assert!(buffer.has_selection());
            assert!(!covered());
        }
        highlighter.set_live(buffer, false);
        assert_eq!(visible().as_str(), markdown);
        highlighter.set_live(buffer, true);
        buffer.place_cursor(&buffer.iter_at_offset(3));
        highlighter.update_hidden(buffer, false);
        assert!(visible().starts_with("==important=="));
        assert_eq!(buffer_text(buffer), markdown);
        buffer.place_cursor(&buffer.end_iter());
        for text in ["-", " ", "📝", "\n- ", "next"] {
            buffer.insert_at_cursor(text);
            highlighter.invalidate_positions();
            highlighter.apply(buffer);
        }
        let wait_for_layout = || {
            let context = glib::MainContext::default();
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !settled() && std::time::Instant::now() < deadline {
                if !context.iteration(false) {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            assert!(settled());
        };
        wait_for_layout();
        assert!(buffer_text(buffer).ends_with("- 📝\n- next"));

        // Exercise both settled transitions and a new switch before the
        // previous frame callback runs. Do not edit between mode changes.
        let note = format!("{}\n{}", markdown.repeat(8), "==пример== **📝** ".repeat(30));
        buffer.set_text(&note);
        buffer.select_range(&buffer.end_iter(), &buffer.iter_at_offset(buffer.char_count() - 3));
        highlighter.apply(buffer);
        wait_for_layout();
        let marks = || (buffer.cursor_position(), buffer.iter_at_mark(&buffer.selection_bound()).offset());
        let expected = (buffer.char_count(), buffer.char_count() - 3);
        assert_eq!(marks(), expected, "initial preview");
        // Capture the first unexpected movement at its origin, before the
        // frame loop returns and the GTK call stack is lost.
        let traced = std::cell::Cell::new(false);
        let handler = buffer.connect_cursor_position_notify(move |buffer| {
            let actual = buffer.cursor_position();
            if actual != expected.0 && !traced.replace(true) {
                eprintln!("Cursor moved to {actual}\n{}", std::backtrace::Backtrace::force_capture());
            }
        });
        let modified = buffer.is_modified();
        for width in [340, 620, 420] {
            window.set_default_size(width, 360);
            highlighter.set_live(buffer, false);
            assert!(!settled(), "the cursor scroll should wait for layout");
            wait_for_layout();
            assert_eq!(visible().as_str(), note.as_str());
            assert_eq!(marks(), expected, "settled Source at width {width}");
            highlighter.update_hidden(buffer, false);
            assert!(settled(), "Source should not schedule preview work");
            for live in [true, false, true] {
                highlighter.set_live(buffer, live);
                assert_eq!(marks(), expected, "before layout at width {width}, live={live}");
            }
            wait_for_layout();
            assert_eq!(buffer_text(buffer), note);
            assert_eq!(marks(), expected, "settled preview at width {width}");
            assert!(visible().starts_with("important and inline\n"));
            assert_eq!(buffer.is_modified(), modified);
        }
        buffer.disconnect(handler);

        let table = "| Stock | Price |\n| --- | --- |\n|  |  |\n| ABC | 12 |\n";
        buffer.set_text(table);
        highlighter.apply(buffer);
        buffer.select_range(&buffer.iter_at_offset(1), &buffer.end_iter());
        assert!(editor.has_css_class("md-grid-selection"));
        buffer.move_mark(&buffer.selection_bound(), &buffer.iter_at_offset(1));
        assert!(!editor.has_css_class("md-grid-selection"));
        buffer.move_mark(&buffer.selection_bound(), &buffer.end_iter());
        assert!(editor.has_css_class("md-grid-selection"));
        highlighter.update_hidden(buffer, false);
        assert!(!visible().contains("Stock"));
        assert!(!visible().contains("ABC"));
        assert!(editor.has_css_class("md-grid-selection"));
        highlighter.set_live(buffer, false);
        assert!(!editor.has_css_class("md-grid-selection"));
        highlighter.set_live(buffer, true);
        assert!(editor.has_css_class("md-grid-selection"));
        assert!(table_preview::delete_selection(buffer));
        highlighter.apply(buffer);
        assert_eq!(buffer_text(buffer), "| Stock | Price |\n| --- | --- |\n");
        assert!(!editor.has_css_class("md-grid-selection"));
        assert!(!visible().contains("Stock"));
        buffer.undo();
        highlighter.apply(buffer);
        highlighter.set_live(buffer, false);
        assert_eq!(visible().as_str(), table);
        window.close();
    }
}
