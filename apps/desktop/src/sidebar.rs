//! The note tree in the sidebar: folders (collapsible) and notes of the vault.
//!
//! Rows are keyed by their vault-relative path as a string: `folder/sub/` for
//! folders (trailing `/`) and `folder/note.md` for notes. Expanded folders stay
//! expanded when the tree is rebuilt after changes on disk.
//!
//! Notes with unsaved edits show a dot after their name.
//!
//! Rows are renamed in place (an entry replaces the label) and moved by dragging
//! them onto a folder, or onto the empty area for the vault's top folder. The
//! sidebar only reports these; the app carries them out and rebuilds the tree.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};
use vibemata_core::vault::{FolderPath, NotePath, VaultTree};

/// Child keys of each folder key (`""` is the vault root), folders first.
type Children = HashMap<String, Vec<String>>;
type OpenHandler = Rc<dyn Fn(NotePath)>;
type RenameHandler = Rc<dyn Fn(Item, String)>;
type MoveHandler = Rc<dyn Fn(Item, FolderPath)>;

// Keep the native expander and its keyboard/focus behavior. GTK inserts an
// indent per ancestor and an extra placeholder before a non-expandable leaf.
// Skip that last placeholder so top-level notes have no spurious guide.
const CSS: &str = "
listview.note-tree.navigation-sidebar { padding: 5px 0; }
listview.note-tree.navigation-sidebar > row {
    min-height: 30px;
    padding: 0 5px;
    margin: 0 6px;
    border-radius: 6px;
}
listview.note-tree treeexpander > indent,
listview.note-tree treeexpander > expander {
    min-width: 16px;
    margin: 0;
    padding: 0;
}
listview.note-tree treeexpander > indent:not(:nth-last-child(2)) {
    background-image: linear-gradient(alpha(@window_fg_color, 0.16), alpha(@window_fg_color, 0.16));
    background-size: 1px 100%;
    background-position: center;
    background-repeat: no-repeat;
}
listview.note-tree .folder-name { font-weight: 600; }
label.unsaved-dot { font-size: 0.68em; font-weight: normal; }
listview.note-tree > row.drop-target,
listview.note-tree.drop-target { box-shadow: inset 0 0 0 2px @accent_bg_color; }
label.note-drop-hint {
    padding: 6px 10px;
    border-radius: 8px;
    background-color: @accent_bg_color;
    color: @accent_fg_color;
    font-weight: 600;
}
";

// Let the desktop supply its own high-contrast selection and hover colors.
const COLORS: &str = "
listview.note-tree.navigation-sidebar > row:hover { background-color: alpha(@window_fg_color, 0.065); }
listview.note-tree.navigation-sidebar > row:selected {
    color: @window_fg_color;
    background-color: alpha(@accent_bg_color, 0.17);
}
listview.note-tree.navigation-sidebar > row:selected:hover { background-color: alpha(@accent_bg_color, 0.24); }
label.unsaved-dot { color: @accent_color; }
listview.note-tree .note-icon { opacity: 0.76; }
listview.note-tree.navigation-sidebar > row.drop-target { background-color: alpha(@accent_bg_color, 0.24); }
";

fn sidebar_style() -> gtk::CssProvider {
    let provider = gtk::CssProvider::new();
    let manager = adw::StyleManager::default();
    let update = {
        let provider = provider.clone();
        move |style: &adw::StyleManager| {
            let colors = if style.is_high_contrast() { "" } else { COLORS };
            provider.load_from_data(&format!("{CSS}{colors}"));
        }
    };
    update(&manager);
    manager.connect_high_contrast_notify(update);
    provider
}

/// Keep the same unsaved marker in the tree and the workspace header.
pub(super) fn unsaved_dot() -> gtk::Label {
    gtk::Label::builder()
        .label("●")
        .css_classes(["unsaved-dot"])
        .tooltip_text("Unsaved changes")
        .valign(gtk::Align::Center)
        .visible(false)
        .build()
}

/// A row of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Note(NotePath),
    Folder(FolderPath),
}

pub struct Sidebar {
    pub widget: gtk::Overlay,
    shared: Rc<Shared>,
}

struct Shared {
    list_view: gtk::ListView,
    selection: gtk::SingleSelection,
    /// Set while the selection is changed programmatically, so it opens nothing.
    suppress: Cell<bool>,
    on_open: RefCell<Option<OpenHandler>>,
    on_activate: RefCell<Option<OpenHandler>>,
    on_rename: RefCell<Option<RenameHandler>>,
    on_move: RefCell<Option<MoveHandler>>,
    /// Right-click menus for a note, a folder, and the empty area. One popover
    /// each: a single popover whose menu model was swapped before each popup
    /// kept a height too small for the menu and scrolled.
    menus: RefCell<Option<[gtk::PopoverMenu; 3]>>,
    /// The widget of each row currently shown, by key.
    bound: RefCell<HashMap<String, gtk::TreeExpander>>,
    /// The key of the row being renamed.
    renaming: RefCell<Option<String>>,
    /// Only a drag originating in this tree can request a move.
    dragging: RefCell<Option<gtk::TreeListRow>>,
    drop_hint: gtk::Label,
    /// The widget highlighted as the target of a drag.
    drop_highlight: RefCell<Option<gtk::Widget>>,
    expand_timer: Cell<Option<glib::SourceId>>,
    /// Keys of the notes with unsaved edits, marked with a dot.
    unsaved: RefCell<HashSet<String>>,
}

impl Sidebar {
    pub fn new() -> Self {
        let selection = gtk::SingleSelection::builder().autoselect(false).can_unselect(true).build();
        let list_view = gtk::ListView::new(Some(selection.clone()), None::<gtk::ListItemFactory>);
        list_view.add_css_class("navigation-sidebar");
        list_view.add_css_class("note-tree");
        let provider = sidebar_style();
        gtk::style_context_add_provider_for_display(
            &list_view.display(),
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        let scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .margin_start(6)
            .width_request(200)
            .child(&list_view)
            .build();

        let widget = gtk::Overlay::builder().child(&scroll).build();
        let drop_hint = gtk::Label::builder()
            .css_classes(["note-drop-hint"])
            .can_target(false)
            .ellipsize(gtk::pango::EllipsizeMode::Start)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::End)
            .margin_start(8)
            .margin_end(8)
            .margin_top(8)
            .margin_bottom(8)
            .visible(false)
            .build();
        widget.add_overlay(&drop_hint);

        let shared = Rc::new(Shared {
            list_view: list_view.clone(),
            selection: selection.clone(),
            suppress: Cell::new(false),
            on_open: RefCell::default(),
            on_activate: RefCell::default(),
            on_rename: RefCell::default(),
            on_move: RefCell::default(),
            menus: RefCell::default(),
            bound: RefCell::default(),
            renaming: RefCell::default(),
            dragging: RefCell::default(),
            drop_hint,
            drop_highlight: RefCell::default(),
            expand_timer: Cell::default(),
            unsaved: RefCell::default(),
        });
        list_view.set_factory(Some(&row_factory(&shared)));

        // Selecting a note (click or arrow keys) opens it.
        let weak = Rc::downgrade(&shared);
        selection.connect_selected_item_notify(move |selection| {
            let Some(shared) = weak.upgrade() else { return };
            if shared.suppress.get() {
                return;
            }
            let item = selection.selected_item().and_downcast::<gtk::TreeListRow>().and_then(|row| row_item(&row));
            if let Some(Item::Note(note)) = item {
                let on_open = shared.on_open.borrow().clone();
                if let Some(on_open) = on_open {
                    on_open(note);
                }
            }
        });
        // Clicking a folder's name toggles it, like its arrow (which handles its
        // own clicks, so those are skipped here). Enter or a double-click too.
        let toggle = gtk::GestureClick::builder().button(gdk::BUTTON_PRIMARY).build();
        let weak = Rc::downgrade(&shared);
        toggle.connect_released(move |_, presses, x, y| {
            let Some(shared) = weak.upgrade() else { return };
            let Some(picked) = shared.list_view.pick(x, y, gtk::PickFlags::DEFAULT) else { return };
            if presses != 1 || picked.css_name() == "expander" || picked.ancestor(gtk::Entry::static_type()).is_some() {
                return;
            }
            if let Some(row) = row_of(&picked) {
                shared.activate_row(&row);
            }
        });
        list_view.add_controller(toggle);
        let weak = Rc::downgrade(&shared);
        list_view.connect_activate(move |_, position| {
            let Some(shared) = weak.upgrade() else { return };
            if let Some(row) = shared.selection.item(position).and_downcast::<gtk::TreeListRow>() {
                shared.activate_row(&row);
            }
        });
        // Right-click: select the row (opening a note) and show its menu. On the
        // empty area, clear the selection, so new notes go to the top folder.
        let menu_click = gtk::GestureClick::builder().button(gdk::BUTTON_SECONDARY).build();
        let weak = Rc::downgrade(&shared);
        menu_click.connect_pressed(move |gesture, _, x, y| {
            let Some(shared) = weak.upgrade() else { return };
            gesture.set_state(gtk::EventSequenceState::Claimed);
            let row = shared.list_view.pick(x, y, gtk::PickFlags::DEFAULT).and_then(|w| row_of(&w));
            let menu_index = match &row {
                Some(row) => {
                    shared.selection.set_selected(row.position());
                    if row_key(row).is_some_and(|key| is_folder(&key)) { 1 } else { 0 }
                }
                None => {
                    shared.suppress.set(true);
                    shared.selection.set_selected(gtk::INVALID_LIST_POSITION);
                    shared.suppress.set(false);
                    2
                }
            };
            let popover = shared.menus.borrow().as_ref().map(|menus| menus[menu_index].clone());
            if let Some(popover) = popover {
                popover.set_pointing_to(Some(&gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                popover.popup();
            }
        });
        list_view.add_controller(menu_click);
        list_view.add_controller(drop_target(&shared));

        Self { widget, shared }
    }

    /// Called with the note the user selects in the tree.
    pub fn connect_open(&self, on_open: impl Fn(NotePath) + 'static) {
        self.shared.on_open.replace(Some(Rc::new(on_open)));
    }

    /// A primary click or Enter confirms the choice in a compact drawer.
    /// Arrow navigation and right-click selection keep the drawer open.
    pub fn connect_activate_note(&self, activate: impl Fn(NotePath) + 'static) {
        self.shared.on_activate.replace(Some(Rc::new(activate)));
    }

    /// Called with a row and the name typed for it, when it differs.
    pub fn connect_rename(&self, on_rename: impl Fn(Item, String) + 'static) {
        self.shared.on_rename.replace(Some(Rc::new(on_rename)));
    }

    /// Called with a dragged row and the folder it was dropped on, when it is not
    /// already there.
    pub fn connect_move(&self, on_move: impl Fn(Item, FolderPath) + 'static) {
        self.shared.on_move.replace(Some(Rc::new(on_move)));
    }

    /// Menus shown on right-clicking a note, a folder, or the empty area.
    pub fn set_context_menus(&self, note: &gio::MenuModel, folder: &gio::MenuModel, empty: &gio::MenuModel) {
        let popover = |model: &gio::MenuModel| {
            let popover = gtk::PopoverMenu::builder().menu_model(model).has_arrow(false).build();
            popover.set_parent(&self.shared.list_view);
            popover
        };
        let previous = self.shared.menus.replace(Some([popover(note), popover(folder), popover(empty)]));
        for popover in previous.into_iter().flatten() {
            popover.unparent();
        }
    }

    /// Replaces the tree, keeping expanded folders expanded, and selects `select`
    /// (expanding its folders) without opening it. Ends a rename in progress.
    pub fn set_tree(&self, tree: &VaultTree, select: Option<&NotePath>) {
        self.shared.end_drag();
        self.shared.renaming.replace(None);
        let expanded = self.expanded_keys();
        let children = Rc::new(children_of(tree));
        let root = string_list(children.get("").map_or(&[][..], Vec::as_slice));
        let lookup = Rc::clone(&children);
        let model = gtk::TreeListModel::new(root, false, false, move |item| {
            let key = item.downcast_ref::<gtk::StringObject>()?.string();
            if !is_folder(&key) {
                return None;
            }
            Some(string_list(lookup.get(key.as_str())?).upcast())
        });
        self.shared.suppress.set(true);
        self.shared.selection.set_model(Some(&model));
        // Expanding a row inserts its children after it, so one pass reaches them.
        let mut position = 0;
        while let Some(row) = model.row(position) {
            if row_key(&row).is_some_and(|key| expanded.contains(&key)) {
                row.set_expanded(true);
            }
            position += 1;
        }
        self.shared.suppress.set(false);
        self.reveal(select);
    }

    /// Selects `note` (expanding its folders and scrolling to it) without opening
    /// it, or clears the selection.
    pub fn reveal(&self, note: Option<&NotePath>) {
        self.shared.select_key(note.and_then(|note| key_of(&Item::Note(note.clone()))).as_deref());
    }

    /// Selects a row like [`Sidebar::reveal`]; a note is not opened.
    pub fn select(&self, item: &Item) {
        self.shared.select_key(key_of(item).as_deref());
    }

    /// The selected row, if any.
    pub fn selected_item(&self) -> Option<Item> {
        self.shared.selection.selected_item().and_downcast::<gtk::TreeListRow>().and_then(|row| row_item(&row))
    }

    /// The folder new notes and folders go into: the selected folder, or the
    /// selected note's folder, or the vault's top folder.
    pub fn selected_folder(&self) -> FolderPath {
        match self.selected_item() {
            Some(Item::Folder(folder)) => folder,
            Some(Item::Note(note)) => note.folder(),
            None => FolderPath::root(),
        }
    }

    /// Marks exactly `notes` as having unsaved edits.
    pub fn set_unsaved(&self, notes: &[NotePath]) {
        let keys: HashSet<String> = notes.iter().filter_map(|note| key_of(&Item::Note(note.clone()))).collect();
        if *self.shared.unsaved.borrow() == keys {
            return;
        }
        self.shared.unsaved.replace(keys);
        let bound: Vec<(String, gtk::TreeExpander)> =
            self.shared.bound.borrow().iter().map(|(key, expander)| (key.clone(), expander.clone())).collect();
        for (key, expander) in bound {
            self.shared.show_unsaved(&key, &expander);
        }
    }

    /// Selects `item` and turns its label into an entry for typing a new name.
    /// Enter or moving the focus away renames; Escape cancels.
    pub fn start_rename(&self, item: &Item) {
        let Some(key) = key_of(item) else { return };
        self.shared.select_key(Some(&key));
        // After scrolling, the row gets its widget at the next layout.
        let shared = Rc::downgrade(&self.shared);
        let attempts = Cell::new(0);
        glib::timeout_add_local(Duration::from_millis(20), move || {
            let Some(shared) = shared.upgrade() else { return glib::ControlFlow::Break };
            attempts.set(attempts.get() + 1);
            if shared.begin_rename(&key) || attempts.get() >= 25 {
                glib::ControlFlow::Break
            } else {
                glib::ControlFlow::Continue
            }
        });
    }

    fn expanded_keys(&self) -> HashSet<String> {
        let mut expanded = HashSet::new();
        if let Some(model) = self.shared.model() {
            let mut position = 0;
            while let Some(row) = model.row(position) {
                if row.is_expanded()
                    && let Some(key) = row_key(&row)
                {
                    expanded.insert(key);
                }
                position += 1;
            }
        }
        expanded
    }
}

impl Shared {
    fn activate_row(&self, row: &gtk::TreeListRow) {
        match row_item(row) {
            Some(Item::Folder(_)) => row.set_expanded(!row.is_expanded()),
            Some(Item::Note(note)) => {
                let activate = self.on_activate.borrow().clone();
                if let Some(activate) = activate {
                    activate(note);
                }
            }
            None => {}
        }
    }

    fn model(&self) -> Option<gtk::TreeListModel> {
        self.selection.model().and_downcast::<gtk::TreeListModel>()
    }

    /// Selects the row `key` (expanding its folders and scrolling to it) without
    /// opening it, or clears the selection.
    fn select_key(&self, key: Option<&str>) {
        // Expanding rows shifts positions; nothing here may open a note.
        self.suppress.set(true);
        let mut selected = gtk::INVALID_LIST_POSITION;
        if let (Some(key), Some(model)) = (key, self.model()) {
            let ancestors: Vec<String> = Path::new(key.trim_end_matches('/'))
                .ancestors()
                .skip(1)
                .filter_map(Path::to_str)
                .filter(|folder| !folder.is_empty())
                .map(|folder| format!("{folder}/"))
                .collect();
            let mut position = 0;
            while let Some(row) = model.row(position) {
                match row_key(&row) {
                    Some(row_key) if row_key == key => {
                        selected = position;
                        break;
                    }
                    Some(row_key) if ancestors.contains(&row_key) && !row.is_expanded() => row.set_expanded(true),
                    _ => {}
                }
                position += 1;
            }
        }
        self.selection.set_selected(selected);
        self.suppress.set(false);
        if selected != gtk::INVALID_LIST_POSITION {
            let _ = self.list_view.activate_action("list.scroll-to-item", Some(&selected.to_variant()));
        }
    }

    /// Shows or hides the unsaved-edits dot on the row `key`.
    fn show_unsaved(&self, key: &str, expander: &gtk::TreeExpander) {
        let unsaved = self.unsaved.borrow().contains(key);
        if let Some(dot) = expander.child().and_then(|content| content.last_child()) {
            dot.set_visible(unsaved);
        }
    }

    /// Shows the entry on the row `key`, if the row has a widget yet.
    fn begin_rename(&self, key: &str) -> bool {
        let expander = self.bound.borrow().get(key).cloned();
        let Some((stack, entry)) = expander.as_ref().and_then(row_parts) else { return false };
        self.renaming.replace(Some(key.to_string()));
        entry.set_text(display_name(key));
        stack.set_visible_child_name("entry");
        entry.grab_focus();
        entry.select_region(0, -1);
        true
    }

    /// Ends the rename shown on `expander`, reporting the new name if `commit`.
    fn finish_rename(&self, expander: &gtk::TreeExpander, commit: bool) {
        let Some(key) = expander.list_row().and_then(|row| row_key(&row)) else { return };
        if self.renaming.borrow().as_deref() != Some(key.as_str()) {
            return;
        }
        self.renaming.replace(None);
        let Some((stack, entry)) = row_parts(expander) else { return };
        let name = entry.text().to_string();
        stack.set_visible_child_name("label");
        self.list_view.grab_focus();
        let on_rename = self.on_rename.borrow().clone();
        if let (true, Some(item), Some(on_rename)) = (commit, item_of(&key), on_rename)
            && name.trim() != display_name(&key)
        {
            // Renaming rebuilds the tree, so not while this row's signal runs.
            glib::idle_add_local_once(move || on_rename(item, name));
        }
    }

    /// Resolve both the preview and the actual move from the same row and
    /// coordinates. A note is a shortcut for its containing folder.
    fn drop_at(&self, x: f64, y: f64) -> Option<(Item, FolderPath)> {
        let source = self.dragging.borrow().clone()?;
        let item = row_item(&source)?;
        let picked = self.list_view.pick(x, y, gtk::PickFlags::DEFAULT)?;
        let folder = match row_of(&picked) {
            Some(row) => match row_item(&row)? {
                Item::Folder(folder) => folder,
                Item::Note(note) => note.folder(),
            },
            None => FolderPath::root(),
        };
        can_move_into(&item, &folder).then_some((item, folder))
    }

    fn preview_drop(self: &Rc<Self>, x: f64, y: f64) -> gdk::DragAction {
        let Some((_, folder)) = self.drop_at(x, y) else {
            self.clear_drop();
            return gdk::DragAction::empty();
        };
        let (highlight, message) = if folder.is_root() {
            (Some(self.list_view.clone().upcast::<gtk::Widget>()), "Move to vault root".to_string())
        } else {
            let expander = key_of(&Item::Folder(folder.clone()))
                .and_then(|key| self.bound.borrow().get(&key).cloned());
            (expander.and_then(|widget| widget.parent()), format!("Move to {folder}"))
        };
        self.set_drop_highlight(highlight);
        // Keep the hint opposite the pointer, even when the target's parent
        // has scrolled out of view. The overlay never intercepts the drag.
        if let Some(overlay) = self.drop_hint.parent()
            && let Some(point) = self.list_view.compute_point(&overlay, &gtk::graphene::Point::new(x as f32, y as f32))
        {
            let near_top = point.y() < overlay.height() as f32 / 2.0;
            self.drop_hint.set_valign(if near_top { gtk::Align::End } else { gtk::Align::Start });
        }
        if self.drop_hint.text() != message.as_str() {
            self.drop_hint.set_text(&message);
        }
        self.drop_hint.set_visible(true);
        gdk::DragAction::MOVE
    }

    fn clear_drop(self: &Rc<Self>) {
        self.set_drop_highlight(None);
        self.drop_hint.set_visible(false);
        self.drop_hint.set_text("");
    }

    fn end_drag(self: &Rc<Self>) {
        self.dragging.take();
        self.clear_drop();
    }

    fn set_drop_highlight(self: &Rc<Self>, widget: Option<gtk::Widget>) {
        let previous = self.drop_highlight.replace(widget.clone());
        if previous == widget {
            return;
        }
        if let Some(timer) = self.expand_timer.take() {
            timer.remove();
        }
        if let Some(previous) = previous {
            previous.remove_css_class("drop-target");
        }
        if let Some(widget) = widget {
            widget.add_css_class("drop-target");
            // Start the delay only when the target changes. Pointer motion
            // inside a row should neither reset the timer nor open it twice.
            if let Some(row) = row_of(&widget)
                && row.is_expandable() && !row.is_expanded()
            {
                let weak = Rc::downgrade(self);
                let timer = glib::timeout_add_local_once(Duration::from_millis(650), move || {
                    let Some(shared) = weak.upgrade() else { return };
                    shared.expand_timer.take();
                    row.set_expanded(true);
                });
                self.expand_timer.set(Some(timer));
            }
        }
    }
}

/// Rows: an expander holding an icon and a stack that shows either the name or,
/// while renaming, an entry. Rows can be dragged.
fn row_factory(shared: &Rc<Shared>) -> gtk::SignalListItemFactory {
    let factory = gtk::SignalListItemFactory::new();
    let weak = Rc::downgrade(shared);
    factory.connect_setup(move |_, item| {
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        let icon = gtk::Image::builder().pixel_size(16).build();
        let label = gtk::Label::builder()
            .xalign(0.0)
            .single_line_mode(true)
            .ellipsize(gtk::pango::EllipsizeMode::Middle)
            .build();
        let entry = gtk::Entry::builder().hexpand(true).build();
        let stack = gtk::Stack::builder().hhomogeneous(false).vhomogeneous(false).hexpand(true).build();
        stack.add_named(&label, Some("label"));
        stack.add_named(&entry, Some("entry"));
        let dot = unsaved_dot();
        dot.set_margin_end(4);
        let content = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        content.append(&icon);
        content.append(&stack);
        content.append(&dot);
        let expander = gtk::TreeExpander::new();
        expander.set_child(Some(&content));
        item.set_child(Some(&expander));

        let finish = {
            let weak = weak.clone();
            let expander = expander.downgrade();
            move |commit: bool| {
                if let (Some(shared), Some(expander)) = (weak.upgrade(), expander.upgrade()) {
                    shared.finish_rename(&expander, commit);
                }
            }
        };
        entry.connect_activate({
            let finish = finish.clone();
            move |_| finish(true)
        });
        let keys = gtk::EventControllerKey::new();
        keys.connect_key_pressed({
            let finish = finish.clone();
            move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    finish(false);
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            }
        });
        entry.add_controller(keys);
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |_| finish(true));
        entry.add_controller(focus);

        let drag = gtk::DragSource::builder().actions(gdk::DragAction::MOVE).build();
        let prepare = weak.clone();
        let weak_expander = expander.downgrade();
        drag.connect_prepare(move |source, _, _| {
            let shared = prepare.upgrade()?;
            let expander = weak_expander.upgrade()?;
            let row = expander.list_row()?;
            let key = row_key(&row)?;
            if shared.renaming.borrow().as_deref() == Some(key.as_str()) {
                return None;
            }
            // Keep the original icon even if scrolling recycles this row.
            let icon = gtk::WidgetPaintable::new(expander.child().as_ref()).current_image();
            source.set_icon(Some(&icon), 0, 0);
            shared.dragging.replace(Some(row.clone()));
            Some(gdk::ContentProvider::for_value(&row.to_value()))
        });
        let finish_drag = weak.clone();
        drag.connect_drag_end(move |_, _, _| {
            if let Some(shared) = finish_drag.upgrade() {
                shared.end_drag();
            }
        });
        expander.add_controller(drag);
    });
    let weak = Rc::downgrade(shared);
    factory.connect_bind(move |_, item| {
        let Some(shared) = weak.upgrade() else { return };
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        let Some(expander) = item.child().and_downcast::<gtk::TreeExpander>() else { return };
        let Some(row) = item.item().and_downcast::<gtk::TreeListRow>() else { return };
        expander.set_list_row(Some(&row));
        let Some(key) = row_key(&row) else { return };
        let Some(content) = expander.child() else { return };
        if let Some(icon) = content.first_child().and_downcast::<gtk::Image>() {
            if is_folder(&key) {
                icon.remove_css_class("note-icon");
                icon.set_icon_name(Some("folder-symbolic"));
            } else {
                icon.add_css_class("note-icon");
                icon.set_icon_name(Some("text-x-generic-symbolic"));
            }
        }
        if let Some(stack) = content.first_child().and_then(|icon| icon.next_sibling()).and_downcast::<gtk::Stack>() {
            if let Some(label) = stack.child_by_name("label").and_downcast::<gtk::Label>() {
                if is_folder(&key) {
                    label.add_css_class("folder-name");
                } else {
                    label.remove_css_class("folder-name");
                }
                label.set_text(display_name(&key));
            }
            stack.set_visible_child_name("label");
        }
        expander.set_tooltip_text(Some(key.trim_end_matches('/')));
        shared.show_unsaved(&key, &expander);
        shared.bound.borrow_mut().insert(key, expander);
    });
    let weak = Rc::downgrade(shared);
    factory.connect_unbind(move |_, item| {
        let Some(shared) = weak.upgrade() else { return };
        let Some(item) = item.downcast_ref::<gtk::ListItem>() else { return };
        let Some(expander) = item.child().and_downcast::<gtk::TreeExpander>() else { return };
        let Some(key) = expander.list_row().and_then(|row| row_key(&row)) else { return };
        // A row scrolled out of view, or rebuilt, ends its rename.
        if shared.renaming.borrow().as_deref() == Some(key.as_str()) {
            shared.renaming.replace(None);
        }
        // The list recycles row widgets while autoscrolling during a drag.
        let parent = expander.parent();
        let highlighted = parent.is_some() && *shared.drop_highlight.borrow() == parent;
        if highlighted {
            shared.set_drop_highlight(None);
        }
        let mut bound = shared.bound.borrow_mut();
        if bound.get(&key) == Some(&expander) {
            bound.remove(&key);
        }
    });
    factory
}

/// Accepts rows dragged within the tree: onto a folder moves into it, onto a note
/// into the note's folder, onto the empty area into the top folder.
fn drop_target(shared: &Rc<Shared>) -> gtk::DropTarget {
    // A row is local to this process. Ordinary text from another application
    // must not be interpreted as a request to move a matching vault path.
    let target = gtk::DropTarget::new(gtk::TreeListRow::static_type(), gdk::DragAction::MOVE);
    let weak = Rc::downgrade(shared);
    let preview = move |_: &gtk::DropTarget, x, y| {
        weak.upgrade().map_or_else(gdk::DragAction::empty, |shared| shared.preview_drop(x, y))
    };
    target.connect_enter(preview.clone());
    target.connect_motion(preview);
    let weak = Rc::downgrade(shared);
    target.connect_leave(move |_| {
        if let Some(shared) = weak.upgrade() {
            shared.clear_drop();
        }
    });
    let weak = Rc::downgrade(shared);
    target.connect_drop(move |_, value, x, y| {
        let Some(shared) = weak.upgrade() else { return false };
        let source = shared.dragging.borrow().clone();
        let destination = shared.drop_at(x, y);
        shared.end_drag();
        let Some((item, folder)) = destination else { return false };
        if value.get::<gtk::TreeListRow>().ok() != source {
            return false;
        }
        let on_move = shared.on_move.borrow().clone();
        if let Some(on_move) = on_move {
            // Moving rebuilds the tree, so not while the drop is being handled.
            glib::idle_add_local_once(move || on_move(item, folder));
        }
        true
    });
    target
}

fn can_move_into(item: &Item, destination: &FolderPath) -> bool {
    match item {
        Item::Note(note) => note.folder() != *destination,
        Item::Folder(source) => {
            source.parent().as_ref() != Some(destination) && !source.contains(destination.as_path())
        }
    }
}

fn row_key(row: &gtk::TreeListRow) -> Option<String> {
    row.item().and_downcast::<gtk::StringObject>().map(|item| item.string().to_string())
}

fn row_item(row: &gtk::TreeListRow) -> Option<Item> {
    item_of(&row_key(row)?)
}

/// The tree row a widget inside the list belongs to.
fn row_of(widget: &gtk::Widget) -> Option<gtk::TreeListRow> {
    // A hit on the row's padding still belongs to the row, not the vault root.
    if widget.css_name() == "row" {
        return widget.first_child().and_downcast::<gtk::TreeExpander>()?.list_row();
    }
    widget.ancestor(gtk::TreeExpander::static_type()).and_downcast::<gtk::TreeExpander>()?.list_row()
}

/// The name stack and the rename entry of a row's widget.
fn row_parts(expander: &gtk::TreeExpander) -> Option<(gtk::Stack, gtk::Entry)> {
    let stack = expander.child()?.first_child()?.next_sibling().and_downcast::<gtk::Stack>()?;
    let entry = stack.child_by_name("entry").and_downcast::<gtk::Entry>()?;
    Some((stack, entry))
}

fn is_folder(key: &str) -> bool {
    key.ends_with('/')
}

fn item_of(key: &str) -> Option<Item> {
    match key.strip_suffix('/') {
        Some(folder) => FolderPath::new(folder).ok().filter(|folder| !folder.is_root()).map(Item::Folder),
        None => NotePath::new(key).ok().map(Item::Note),
    }
}

/// The row key of `item`; `None` if its path is not valid UTF-8.
fn key_of(item: &Item) -> Option<String> {
    match item {
        Item::Note(note) => note.as_path().to_str().map(str::to_string),
        Item::Folder(folder) => folder.as_path().to_str().map(|folder| format!("{folder}/")),
    }
}

/// A folder's name, or a note's name without `.md`.
fn display_name(key: &str) -> &str {
    let name = key.trim_end_matches('/').rsplit('/').next().unwrap_or(key);
    if is_folder(key) {
        return name;
    }
    match name.len().checked_sub(3) {
        Some(stem) if name.is_char_boundary(stem) && name[stem..].eq_ignore_ascii_case(".md") => &name[..stem],
        _ => name,
    }
}

fn string_list(keys: &[String]) -> gtk::StringList {
    let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
    gtk::StringList::new(&keys)
}

/// Groups the vault's entries by folder, folders first, then by name ignoring
/// case. Entries whose path is not valid UTF-8 are left out.
fn children_of(tree: &VaultTree) -> Children {
    let mut children = Children::new();
    let parent_key = |path: &Path| {
        let parent = path.parent().and_then(Path::to_str).unwrap_or("");
        if parent.is_empty() { String::new() } else { format!("{parent}/") }
    };
    for folder in &tree.folders {
        let Some(path) = folder.as_path().to_str() else { continue };
        children.entry(parent_key(folder.as_path())).or_default().push(format!("{path}/"));
        children.entry(format!("{path}/")).or_default();
    }
    for note in &tree.notes {
        let Some(path) = note.as_path().to_str() else { continue };
        children.entry(parent_key(note.as_path())).or_default().push(path.to_string());
    }
    for keys in children.values_mut() {
        keys.sort_by_cached_key(|key| (!is_folder(key), display_name(key).to_lowercase()));
    }
    children
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_grouped_by_folder_with_folders_first() {
        let tree = VaultTree {
            folders: vec![FolderPath::new("b").unwrap(), FolderPath::new("b/c").unwrap()],
            notes: vec![NotePath::new("A.md").unwrap(), NotePath::new("b/x.md").unwrap()],
        };
        let children = children_of(&tree);
        assert_eq!(children[""], ["b/", "A.md"]);
        assert_eq!(children["b/"], ["b/c/", "b/x.md"]);
        assert!(children["b/c/"].is_empty());
    }

    #[test]
    fn display_names_drop_folders_and_the_md_extension() {
        assert_eq!(display_name("a/b/Note.md"), "Note");
        assert_eq!(display_name("a/b/"), "b");
        assert_eq!(display_name("README.MD"), "README");
    }

    #[test]
    fn drag_preview_and_drop_reject_no_ops_and_folder_cycles() {
        let root = FolderPath::root();
        let folder = FolderPath::new("work").unwrap();
        let child = FolderPath::new("work/drafts").unwrap();
        let note = item_of("work/plan.md").unwrap();
        assert!(!can_move_into(&note, &folder));
        assert!(can_move_into(&note, &child));
        assert!(can_move_into(&note, &root));

        let source = item_of("work/").unwrap();
        assert!(!can_move_into(&source, &root));
        assert!(!can_move_into(&source, &folder));
        assert!(!can_move_into(&source, &child));
        assert!(can_move_into(&source, &FolderPath::new("workshop").unwrap()));
    }

    #[test]
    fn keys_and_items_round_trip() {
        for key in ["a/b/", "a/n.md", "n.md"] {
            assert_eq!(key_of(&item_of(key).unwrap()).as_deref(), Some(key));
        }
        assert!(item_of("/").is_none());
    }
}
