//! Creating, renaming, moving and trashing notes and folders (ADR-0009).
//!
//! The actions work on the row selected in the sidebar: right-clicking selects
//! the row first. With no row selected, rename, move and trash work on the open
//! note, and new notes and folders go into the vault's top folder.

use std::ops::Range;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use vibemata_core::vault::{FolderPath, NotePath, VaultError};

use crate::Ui;
use crate::sidebar::Item;

impl Ui {
    /// A hidden tree may still have a folder selected. Never act on that stale
    /// selection when the user can only see the editor.
    fn target_item(&self) -> Option<Item> {
        if self.layout.sidebar_visible()
            && let Some(item) = self.sidebar.selected_item()
        {
            return Some(item);
        }
        self.state.borrow().open.as_ref().map(|open| Item::Note(open.path.clone()))
    }

    pub(super) fn creation_folder(&self) -> FolderPath {
        if self.layout.sidebar_visible() {
            return self.sidebar.selected_folder();
        }
        self.state.borrow().open.as_ref().map(|open| open.path.folder()).unwrap_or_default()
    }

    /// Gives the loaded notes (shown, or with unsaved edits) the path `moved`
    /// returns for them, so their edits follow a rename or move.
    fn follow_moved_notes(&self, moved: impl Fn(&NotePath) -> Option<NotePath>) {
        {
            let mut state = self.state.borrow_mut();
            let state = &mut *state;
            for note in state.open.iter_mut().chain(state.unsaved.iter_mut()) {
                if let Some(path) = moved(&note.path) {
                    note.path = path;
                }
            }
        }
        self.update_unsaved();
    }

    /// Asks for a name, then calls `accept` with it. The entry starts with
    /// `initial`, with `selected` (a byte range of it) selected for typing over.
    fn prompt_name(
        &self,
        heading: &str,
        body: &str,
        initial: &str,
        selected: Range<usize>,
        accept_label: &str,
        accept: impl Fn(String) + 'static,
    ) {
        let entry = gtk::Entry::builder().text(initial).activates_default(true).build();
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(body)
            .extra_child(&entry)
            .default_response("accept")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("accept", accept_label)]);
        dialog.set_response_appearance("accept", adw::ResponseAppearance::Suggested);
        let entry_in_response = entry.clone();
        dialog.connect_response(None, move |_, response| {
            if response == "accept" {
                accept(entry_in_response.text().to_string());
            }
        });
        dialog.present(Some(&self.window));
        // Select once the dialog is shown; focusing the entry would select all.
        let chars = |byte: usize| i32::try_from(initial[..byte].chars().count()).unwrap_or(0);
        let (start, end) = (chars(selected.start), chars(selected.end));
        glib::idle_add_local_once(move || {
            entry.grab_focus();
            entry.select_region(start, end);
        });
    }

    /// Asks for a name and creates an empty note in the selected folder, then
    /// opens it.
    pub(crate) fn new_note(self: &Rc<Self>) {
        if self.state.borrow().vault.is_none() {
            self.toast("Open a vault first.");
            return;
        }
        let folder = self.creation_folder();
        let ui = Rc::clone(self);
        self.prompt_name("New Note", &location(&folder), "Untitled", 0.."Untitled".len(), "Create", move |name| {
            ui.create_note(&folder, &name);
        });
    }

    fn create_note(self: &Rc<Self>, folder: &FolderPath, name: &str) {
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        let path = match folder.note(name) {
            Ok(path) => path,
            Err(err) => return self.toast(&err.to_string()),
        };
        match vault.write_note(&path, "", None) {
            Ok(_) => {
                self.refresh_note_list();
                self.open_note_focused(path);
            }
            Err(VaultError::Conflict(_)) => self.toast(&format!("“{path}” already exists.")),
            Err(err) => self.toast(&format!("Could not create “{path}”: {err}")),
        }
    }

    /// Asks for a name and creates an empty folder in the selected folder.
    pub(crate) fn new_folder(self: &Rc<Self>) {
        if self.state.borrow().vault.is_none() {
            self.toast("Open a vault first.");
            return;
        }
        let parent = self.creation_folder();
        let ui = Rc::clone(self);
        let initial = "New Folder";
        self.prompt_name("New Folder", &location(&parent), initial, 0..initial.len(), "Create", move |name| {
            ui.create_folder(&parent, &name);
        });
    }

    fn create_folder(&self, parent: &FolderPath, name: &str) {
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        let folder = match parent.folder(name) {
            Ok(folder) => folder,
            Err(err) => return self.toast(&err.to_string()),
        };
        match vault.create_folder(&folder) {
            Ok(()) => {
                self.refresh_note_list();
                self.set_sidebar_visible(true);
                self.sidebar.select(&Item::Folder(folder));
            }
            Err(VaultError::Conflict(_)) => self.toast(&format!("“{folder}” already exists.")),
            Err(err) => self.toast(&format!("Could not create “{folder}”: {err}")),
        }
    }

    /// Starts renaming the selected row (or the open note) in the sidebar.
    pub(crate) fn start_rename(&self) {
        if let Some(item) = self.target_item() {
            self.set_sidebar_visible(true);
            self.sidebar.start_rename(&item);
        }
    }

    /// Renames a row to the name typed in the sidebar.
    pub(crate) fn rename_item(&self, item: Item, name: &str) {
        let result = match &item {
            Item::Note(note) => note.renamed(name).map(|to| self.move_note(note, &to)),
            Item::Folder(folder) => folder.renamed(name).map(|to| self.move_folder(folder, &to)),
        };
        if let Err(err) = result {
            self.toast(&err.to_string());
        }
    }

    /// Moves a row into `folder`, keeping its name.
    pub(crate) fn move_item(&self, item: Item, folder: &FolderPath) {
        match &item {
            Item::Note(note) => self.move_note(note, &note.moved_to(folder)),
            Item::Folder(source) => {
                if let Some(to) = source.moved_to(folder) {
                    self.move_folder(source, &to);
                }
            }
        }
    }

    /// Moves the file as it is on disk. Unsaved edits stay unsaved and follow it.
    fn move_note(&self, from: &NotePath, to: &NotePath) {
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        if from == to {
            return;
        }
        match vault.rename_note(from, to) {
            Ok(()) => {
                self.follow_moved_notes(|path| (path == from).then(|| to.clone()));
                if let (Some(from), Some(to)) = (from.as_path().to_str(), to.as_path().to_str())
                    && let Some(workspace) = self.persistence.borrow_mut().workspace_mut()
                {
                    workspace.rename_note(from, to);
                }
                self.refresh_note_list();
                self.persistence.borrow().save();
            }
            Err(VaultError::Conflict(_)) => self.toast(&format!("“{to}” already exists.")),
            Err(err) => self.toast(&format!("Could not move “{from}”: {err}")),
        }
    }

    fn move_folder(&self, from: &FolderPath, to: &FolderPath) {
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        if from == to {
            return;
        }
        match vault.rename_folder(from, to) {
            Ok(()) => {
                self.follow_moved_notes(|path| {
                    let rest = path.as_path().strip_prefix(from.as_path()).ok()?;
                    NotePath::new(to.as_path().join(rest)).ok()
                });
                if let (Some(from), Some(to)) = (from.as_path().to_str(), to.as_path().to_str())
                    && let Some(workspace) = self.persistence.borrow_mut().workspace_mut()
                {
                    workspace.rename_folder(from, to);
                }
                self.refresh_note_list();
                self.sidebar.select(&Item::Folder(to.clone()));
                self.persistence.borrow().save();
            }
            Err(VaultError::Conflict(_)) => self.toast(&format!("“{to}” already exists.")),
            Err(err) => self.toast(&format!("Could not move “{from}”: {err}")),
        }
    }

    /// Asks for a folder to move the selected row (or the open note) into.
    pub(crate) fn move_to(self: &Rc<Self>) {
        let Some(item) = self.target_item() else { return };
        let (current, name) = match &item {
            Item::Note(note) => (note.folder(), note.to_string()),
            Item::Folder(folder) => (folder.parent().unwrap_or_default(), folder.to_string()),
        };
        // A folder cannot go into itself or its subfolders.
        let folders: Vec<FolderPath> = std::iter::once(FolderPath::root())
            .chain(self.state.borrow().tree.folders.iter().cloned())
            .filter(|folder| !matches!(&item, Item::Folder(source) if source.contains(folder.as_path())))
            .collect();
        let labels: Vec<String> = folders
            .iter()
            .map(|folder| if folder.is_root() { "Top folder of the vault".to_string() } else { folder.to_string() })
            .collect();
        let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
        let dropdown = gtk::DropDown::from_strings(&labels);
        dropdown.set_enable_search(true);
        dropdown.set_expression(Some(gtk::PropertyExpression::new(
            gtk::StringObject::static_type(),
            None::<&gtk::Expression>,
            "string",
        )));
        if let Some(index) = folders.iter().position(|folder| folder == &current) {
            dropdown.set_selected(u32::try_from(index).unwrap_or(0));
        }
        let dialog = adw::AlertDialog::builder()
            .heading(format!("Move “{name}”"))
            .body("Choose the folder to move it into.")
            .extra_child(&dropdown)
            .default_response("move")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("move", "Move")]);
        dialog.set_response_appearance("move", adw::ResponseAppearance::Suggested);
        let ui = Rc::clone(self);
        dialog.connect_response(None, move |_, response| {
            let selected = usize::try_from(dropdown.selected()).ok().and_then(|index| folders.get(index));
            if let (true, Some(folder)) = (response == "move", selected) {
                ui.move_item(item.clone(), folder);
            }
        });
        dialog.present(Some(&self.window));
    }

    /// Asks for confirmation, then moves the selected row (or the open note) to
    /// the system trash.
    pub(crate) fn trash(self: &Rc<Self>) {
        let Some(item) = self.target_item() else { return };
        let (heading, body) = match &item {
            Item::Note(note) => (format!("Move “{note}” to the Trash?"), "You can restore it from your desktop's trash."),
            Item::Folder(folder) => (
                format!("Move the folder “{folder}” to the Trash?"),
                "Everything in it goes too. You can restore it from your desktop's trash.",
            ),
        };
        let dialog = adw::AlertDialog::builder()
            .heading(heading)
            .body(body)
            .default_response("cancel")
            .close_response("cancel")
            .build();
        dialog.add_responses(&[("cancel", "Cancel"), ("trash", "Move to Trash")]);
        dialog.set_response_appearance("trash", adw::ResponseAppearance::Destructive);
        let ui = Rc::clone(self);
        dialog.connect_response(None, move |_, response| {
            if response == "trash" {
                ui.trash_item(&item);
            }
        });
        dialog.present(Some(&self.window));
    }

    fn trash_item(&self, item: &Item) {
        let Some(vault) = self.state.borrow().vault.clone() else { return };
        let inside = |path: &NotePath| match item {
            Item::Note(note) => path == note,
            Item::Folder(folder) => folder.contains(path.as_path()),
        };
        // Unsaved edits to the notes trashed are saved first, so they go into the
        // trash rather than being lost.
        if !self.save_where(inside) {
            return;
        }
        let open_inside = self.state.borrow().open.as_ref().is_some_and(|open| inside(&open.path));
        // The freedesktop trash, through GIO: works on any desktop or window
        // manager, without needing one to run.
        let trash = |file: &std::path::Path| {
            gio::File::for_path(file)
                .trash(gio::Cancellable::NONE)
                .map_err(|err| std::io::Error::other(err.to_string()))
        };
        let (result, name) = match item {
            Item::Note(note) => (vault.trash_note(note, trash), note.to_string()),
            Item::Folder(folder) => (vault.trash_folder(folder, trash), folder.to_string()),
        };
        match result {
            Ok(()) => {
                if open_inside {
                    self.close_open_note();
                }
                if let Some(workspace) = self.persistence.borrow_mut().workspace_mut() {
                    match item {
                        Item::Note(note) => {
                            if let Some(path) = note.as_path().to_str() {
                                workspace.forget_note(path);
                            }
                        }
                        Item::Folder(folder) => {
                            if let Some(path) = folder.as_path().to_str() {
                                workspace.forget_folder(path);
                            }
                        }
                    }
                }
                self.refresh_note_list();
                self.persistence.borrow().save();
                self.toast(&format!("Moved “{name}” to the Trash."));
            }
            Err(err) => self.toast(&format!("Could not move “{name}” to the Trash: {err}")),
        }
    }
}

/// Where a new note or folder goes, for the dialog that asks for its name.
fn location(folder: &FolderPath) -> String {
    if folder.is_root() {
        "In the top folder of the vault.".to_string()
    } else {
        format!("In “{folder}”.")
    }
}
