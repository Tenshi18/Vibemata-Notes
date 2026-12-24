//! Window layout follows the space allocated by GTK, including in tiled windows.
//! Keep the resizable divider on wide windows and reuse the same tree in a drawer
//! on narrow ones. Only the wide layout's visibility and width are persisted.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib, pango};
use vibemata_core::state::WindowState;
use vibemata_core::vault::NotePath;

use crate::Ui;

pub(super) struct Layout {
    pub header: adw::HeaderBar,
    pub split: adw::OverlaySplitView,
    paned: gtk::Paned,
    wide_controls: gtk::Box,
    history: gtk::Box,
    source: gtk::ToggleButton,
    vault_name: gtk::Label,
    recent: gio::Menu,
    title: gtk::Label,
    unsaved: gtk::Label,
    overflow: gtk::MenuButton,
    wide_menu: gio::Menu,
    compact_menu: gio::Menu,
    toggle: gio::SimpleAction,
    compact: Cell<bool>,
    hidden: Cell<bool>,
    width: Cell<i32>,
}

fn button_icon(button: &impl IsA<gtk::Button>, icon: &str, fallback: &str) {
    let button: &gtk::Button = button.as_ref();
    let theme = gtk::IconTheme::for_display(&button.display());
    if theme.has_icon(icon) {
        button.set_icon_name(icon);
    } else {
        button.set_label(fallback);
    }
}

// Some themes use a download arrow for document-save-symbolic.
fn floppy_disk_icon() -> gtk::DrawingArea {
    let icon = gtk::DrawingArea::builder()
        .content_width(16)
        .content_height(16)
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .build();
    icon.set_draw_func(|widget, cr, width, height| {
        let color = widget.color();
        cr.set_source_rgba(color.red().into(), color.green().into(), color.blue().into(), color.alpha().into());
        cr.scale(f64::from(width) / 16.0, f64::from(height) / 16.0);
        cr.set_fill_rule(gtk::cairo::FillRule::EvenOdd);
        cr.move_to(1.0, 1.0);
        cr.line_to(12.0, 1.0);
        cr.line_to(15.0, 4.0);
        cr.line_to(15.0, 15.0);
        cr.line_to(1.0, 15.0);
        cr.close_path();
        // Shutter, write slot and inset paper label.
        cr.rectangle(4.0, 1.0, 7.0, 5.0);
        cr.rectangle(8.0, 2.0, 2.0, 3.0);
        cr.rectangle(4.0, 9.0, 8.0, 5.0);
        cr.rectangle(5.0, 10.0, 6.0, 1.0);
        let _ = cr.fill();
    });
    icon
}

fn menu_button(model: &gio::Menu, icon: &str, fallback: &str, tooltip: &str) -> gtk::MenuButton {
    let button = gtk::MenuButton::builder().menu_model(model).tooltip_text(tooltip).build();
    if gtk::IconTheme::for_display(&button.display()).has_icon(icon) {
        button.set_icon_name(icon);
    } else {
        button.set_label(fallback);
    }
    button
}

impl Layout {
    pub fn new(
        sidebar: &gtk::Overlay,
        editor: &gtk::Box,
        vault_menu: &gio::Menu,
        create_menu: &gio::Menu,
        note_menu: &gio::Menu,
        saved: WindowState,
    ) -> Self {
        let width = if saved.sidebar_width > 0 { saved.sidebar_width } else { 260 };
        let paned = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(sidebar)
            .end_child(editor)
            .resize_start_child(false)
            .shrink_start_child(false)
            .position(width)
            .build();
        sidebar.set_visible(!saved.sidebar_hidden);
        let split = adw::OverlaySplitView::builder()
            .content(&paned)
            .collapsed(true)
            .show_sidebar(false)
            .enable_show_gesture(false)
            .min_sidebar_width(200.0)
            .max_sidebar_width(320.0)
            .sidebar_width_fraction(0.82)
            .build();

        // Leave the decoration layout and theme to the desktop.
        let header = adw::HeaderBar::new();
        header.set_centering_policy(adw::CenteringPolicy::Loose);
        let toggle = gio::SimpleAction::new_stateful("sidebar", None, &(!saved.sidebar_hidden).to_variant());
        toggle.set_enabled(false);
        let sidebar_button =
            gtk::ToggleButton::builder().action_name("win.sidebar").tooltip_text("Toggle Sidebar (Ctrl+B)").build();
        button_icon(&sidebar_button, "sidebar-show-symbolic", "Files");
        header.pack_start(&sidebar_button);

        let wide_controls = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let recent = gio::Menu::new();
        vault_menu.append_submenu(Some("Recent Vaults"), &recent);
        let vault_name = gtk::Label::builder()
            .label("Vault")
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::Middle)
            .max_width_chars(16)
            .build();
        let vault_button = gtk::MenuButton::builder()
            .child(&vault_name)
            .always_show_arrow(true)
            .menu_model(vault_menu)
            .tooltip_text("Open Vault and Manage Encryption")
            .build();
        wide_controls.append(&vault_button);
        wide_controls.append(&menu_button(create_menu, "list-add-symbolic", "New", "New Note or Folder"));
        let search = gtk::Button::builder().action_name("win.go-to-note").tooltip_text("Go to Note (Ctrl+P)").build();
        button_icon(&search, "system-search-symbolic", "Find");
        wide_controls.append(&search);
        header.pack_start(&wide_controls);

        let title = gtk::Label::builder()
            .label("Vibemata Notes")
            .single_line_mode(true)
            .ellipsize(pango::EllipsizeMode::Middle)
            .css_classes(["title"])
            .build();
        let unsaved = crate::sidebar::unsaved_dot();
        let heading = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        heading.append(&unsaved);
        heading.append(&title);
        header.set_title_widget(Some(&heading));

        let wide_menu = gio::Menu::new();
        wide_menu.append_section(None, note_menu);
        let view = gio::Menu::new();
        view.append(Some("Show Sidebar"), Some("win.sidebar"));
        wide_menu.append_section(None, &view);
        let ai = gio::Menu::new();
        ai.append(Some("Image OCR…"), Some("win.image-ocr"));
        ai.append(Some("AI & Models…"), Some("win.ai-settings"));
        wide_menu.append_section(None, &ai);
        let compact_menu = gio::Menu::new();
        compact_menu.append_submenu(Some("Vault"), vault_menu);
        compact_menu.append(Some("Go to Note…"), Some("win.go-to-note"));
        compact_menu.append(Some("Markdown Source"), Some("win.source-mode"));
        let history_menu = gio::Menu::new();
        history_menu.append(Some("Undo"), Some("win.undo"));
        history_menu.append(Some("Redo"), Some("win.redo"));
        compact_menu.append_section(None, &history_menu);
        compact_menu.append_section(None, &wide_menu);
        let overflow = menu_button(&wide_menu, "open-menu-symbolic", "Menu", "Workspace Menu");
        header.pack_end(&overflow);
        let save = gtk::Button::builder().action_name("win.save").tooltip_text("Save (Ctrl+S)").build();
        save.set_child(Some(&floppy_disk_icon()));
        save.add_css_class("image-button");
        header.pack_end(&save);
        let history = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        for (action, icon, fallback, tooltip) in [
            ("win.undo", "edit-undo-symbolic", "↶", "Undo (Ctrl+Z)"),
            ("win.redo", "edit-redo-symbolic", "↷", "Redo (Ctrl+Shift+Z or Ctrl+Y)"),
        ] {
            let button = gtk::Button::builder()
                .action_name(action)
                .tooltip_text(tooltip)
                .focus_on_click(false)
                .build();
            button_icon(&button, icon, fallback);
            history.append(&button);
        }
        header.pack_end(&history);
        let source = gtk::ToggleButton::builder()
            .label("Source")
            .tooltip_text("Show Markdown Source (Ctrl+E)")
            .action_name("win.source-mode")
            .build();
        header.pack_end(&source);
        Self {
            header,
            split,
            paned,
            wide_controls,
            history,
            source,
            vault_name,
            recent,
            title,
            unsaved,
            overflow,
            wide_menu,
            compact_menu,
            toggle,
            compact: Cell::new(false),
            hidden: Cell::new(saved.sidebar_hidden),
            width: Cell::new(width),
        }
    }

    pub fn sidebar_visible(&self) -> bool {
        if self.compact.get() { self.split.shows_sidebar() } else { !self.hidden.get() }
    }

    pub fn sidebar_state(&self) -> (i32, bool) {
        if !self.compact.get() && !self.hidden.get() && self.paned.position() > 0 {
            self.width.set(self.paned.position());
        }
        (self.width.get(), self.hidden.get())
    }

    pub fn set_vault(&self, name: Option<&str>) {
        self.split.set_show_sidebar(false);
        self.toggle.set_enabled(name.is_some());
        self.vault_name.set_text(name.unwrap_or("Vault"));
        self.set_note(None, false);
    }

    pub fn set_note(&self, path: Option<&NotePath>, dirty: bool) {
        self.unsaved.set_visible(path.is_some() && dirty);
        let Some(path) = path else {
            self.title.set_text("Vibemata Notes");
            self.title.set_tooltip_text(None);
            return;
        };
        let stem = path.as_path().file_stem().unwrap_or_default().to_string_lossy();
        self.title.set_text(&stem);
        let status = if dirty { " — Unsaved changes" } else { "" };
        self.title.set_tooltip_text(Some(&format!("{path}{status}")));
    }
}

impl Ui {
    fn setup_history(&self) {
        // Follow the displayed buffer across note switches and vault locks.
        // Binding to can-undo/can-redo also covers edits made by GTK itself.
        let buffer = self.editor.property_expression_weak("buffer");
        for (name, available) in [("undo", "can-undo"), ("redo", "can-redo")] {
            let action = gio::SimpleAction::new(name, None);
            buffer.chain_property::<gtk::TextBuffer>(available).bind(&action, "enabled", None::<&glib::Object>);
            let editor = self.editor.clone();
            action.connect_activate(move |_, _| {
                let buffer = editor.buffer();
                if name == "undo" {
                    buffer.undo();
                } else {
                    buffer.redo();
                }
                editor.grab_focus();
                editor.scroll_mark_onscreen(&buffer.get_insert());
            });
            self.window.add_action(&action);
        }

        // Keep these local so entries in dialogs and inline renames retain their own history.
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_propagation_phase(gtk::PropagationPhase::Capture);
        for (key, action) in [
            ("<Control>z", "win.undo"),
            ("<Control><Shift>z", "win.redo"),
            ("<Control>y", "win.redo"),
        ] {
            shortcuts.add_shortcut(gtk::Shortcut::new(
                gtk::ShortcutTrigger::parse_string(key),
                Some(gtk::NamedAction::new(action)),
            ));
        }
        self.editor.add_controller(shortcuts);
    }

    pub(super) fn setup_layout(self: &Rc<Self>, app: &adw::Application) {
        self.setup_history();
        let open = gio::SimpleAction::new("open-vault", None);
        let ui = Rc::clone(self);
        open.connect_activate(move |_, _| ui.choose_vault());
        self.window.add_action(&open);
        app.set_accels_for_action("win.open-vault", &["<Control>o"]);

        let recent = gio::SimpleAction::new("recent-vault", Some(glib::VariantTy::UINT32));
        let ui = Rc::clone(self);
        recent.connect_activate(move |_, target| {
            if ui.security.busy.get() {
                return;
            }
            if ui.has_locked_drafts() {
                ui.unlock_locked();
                return;
            }
            let Some(index) = target.and_then(|v| v.get::<u32>()) else { return };
            let path = ui.persistence.borrow().app().recent_vaults.get(index as usize).cloned();
            if let Some(path) = path {
                ui.load_vault(&path);
            }
        });
        self.window.add_action(&recent);
        self.refresh_recent_vaults();

        let ui = Rc::clone(self);
        self.layout.toggle.connect_activate(move |_, _| {
            let shown = ui.layout.sidebar_visible();
            ui.set_sidebar_visible(!shown);
            if shown && ui.editor.is_sensitive() {
                ui.editor.grab_focus();
            } else if !shown {
                let _ = ui.sidebar.widget.child_focus(gtk::DirectionType::TabForward);
            }
        });
        self.window.add_action(&self.layout.toggle);
        app.set_accels_for_action("win.sidebar", &["<Control>b"]);
        let action = self.layout.toggle.clone();
        self.layout.split.connect_show_sidebar_notify(move |split| {
            action.set_state(&split.shows_sidebar().to_variant());
        });

        let breakpoint = adw::Breakpoint::new(adw::BreakpointCondition::new_length(
            adw::BreakpointConditionLengthType::MaxWidth,
            700.0,
            adw::LengthUnit::Sp,
        ));
        let ui = Rc::clone(self);
        breakpoint.connect_apply(move |_| ui.set_compact(true));
        let ui = Rc::clone(self);
        breakpoint.connect_unapply(move |_| ui.set_compact(false));
        self.window.add_breakpoint(breakpoint);
    }

    pub(super) fn refresh_recent_vaults(&self) {
        let paths = self.persistence.borrow().app().recent_vaults.clone();
        let menu = &self.layout.recent;
        menu.remove_all();
        for (index, path) in paths.iter().enumerate() {
            // Keep the vault name and the nearest parents visible on narrow screens.
            // Menu labels interpret underscores as mnemonic markers.
            let text = path.to_string_lossy();
            let start = text.chars().count().saturating_sub(36);
            let mut label = if start == 0 { String::new() } else { String::from("…") };
            label.extend(text.chars().skip(start).map(|c| if c.is_control() { ' ' } else { c }));
            let label = label.replace('_', "__");
            let item = gio::MenuItem::new(Some(&label), None);
            item.set_action_and_target_value(Some("win.recent-vault"), Some(&(index as u32).to_variant()));
            menu.append_item(&item);
        }
    }

    fn set_compact(&self, compact: bool) {
        let layout = &self.layout;
        if compact == layout.compact.get() {
            return;
        }
        layout.sidebar_state();
        layout.compact.set(compact);
        layout.wide_controls.set_visible(!compact);
        layout.history.set_visible(!compact);
        layout.source.set_visible(!compact);
        let menu = if compact { &layout.compact_menu } else { &layout.wide_menu };
        layout.overflow.set_menu_model(Some(menu));
        // Reparent only the tree. The editor stays mapped, preserving scrolling,
        // IME context, undo history and the current selection.
        if compact {
            layout.paned.set_start_child(None::<&gtk::Widget>);
            self.sidebar.widget.set_visible(true);
            layout.split.set_sidebar(Some(&self.sidebar.widget));
            layout.split.set_enable_show_gesture(true);
            layout.split.set_show_sidebar(false);
            layout.toggle.set_state(&false.to_variant());
        } else {
            layout.split.set_enable_show_gesture(false);
            layout.split.set_show_sidebar(false);
            layout.split.set_sidebar(None::<&gtk::Widget>);
            layout.paned.set_start_child(Some(&self.sidebar.widget));
            self.sidebar.widget.set_visible(!layout.hidden.get());
            layout.paned.set_position(layout.width.get());
            layout.toggle.set_state(&(!layout.hidden.get()).to_variant());
        }
    }

    pub(super) fn set_sidebar_visible(&self, visible: bool) {
        let layout = &self.layout;
        if layout.compact.get() {
            layout.split.set_show_sidebar(visible);
        } else {
            layout.sidebar_state();
            layout.hidden.set(!visible);
            self.sidebar.widget.set_visible(visible);
            if visible {
                layout.paned.set_position(layout.width.get());
            }
        }
        layout.toggle.set_state(&visible.to_variant());
    }
}
