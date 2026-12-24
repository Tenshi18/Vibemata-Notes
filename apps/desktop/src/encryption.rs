//! Desktop lifecycle for encrypted vaults (ADR-0012).
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use vibemata_core::crypto::{Argon2Settings, KeyFile, MasterKey, RecoveryKey};
use vibemata_core::vault::Vault;
use zeroize::Zeroizing;

use crate::{OpenNote, Ui, keyring, workspace};

type Secret = Zeroizing<String>;
type Outcome = Result<(), String>;
type ActionHandler = fn(&Rc<Ui>);

pub(super) struct Security {
    pub busy: Cell<bool>,
    pub generation: Cell<u64>,
    pub identity: Cell<Option<[u8; 32]>>,
    pub drafts: RefCell<Vec<OpenNote>>,
    pub locked: RefCell<Option<PathBuf>>,
    activity: Cell<Instant>,
    idle: gio::SimpleAction,
    lock: gio::SimpleAction,
    unlock: gio::SimpleAction,
    change: gio::SimpleAction,
    forget: gio::SimpleAction,
    create: gio::SimpleAction,
    export: gio::SimpleAction,
    exporting: RefCell<Option<Arc<AtomicBool>>>,
}

impl Security {
    pub fn new(vault_menu: &gio::Menu) -> Self {
        let menu = gio::Menu::new();
        menu.append(Some("New Encrypted Vault…"), Some("win.encrypt-new"));
        menu.append(Some("Unlock Vault…"), Some("win.unlock"));
        menu.append(Some("Lock Vault"), Some("win.lock"));
        menu.append(Some("Lock After 5 Minutes Idle This Session"), Some("win.idle-lock"));
        menu.append(Some("Export Decrypted Copy…"), Some("win.export-decrypted"));
        menu.append(Some("Change Passphrase…"), Some("win.change-passphrase"));
        menu.append(Some("Forget Key on This Device"), Some("win.forget-key"));
        vault_menu.append_submenu(Some("Vault Encryption"), &menu);
        let this = Self {
            busy: Cell::default(),
            generation: Cell::default(),
            identity: Cell::default(),
            drafts: RefCell::default(),
            locked: RefCell::default(),
            activity: Cell::new(Instant::now()),
            idle: gio::SimpleAction::new_stateful("idle-lock", None, &false.to_variant()),
            lock: gio::SimpleAction::new("lock", None),
            unlock: gio::SimpleAction::new("unlock", None),
            change: gio::SimpleAction::new("change-passphrase", None),
            forget: gio::SimpleAction::new("forget-key", None),
            create: gio::SimpleAction::new("encrypt-new", None),
            export: gio::SimpleAction::new("export-decrypted", None),
            exporting: RefCell::default(),
        };
        this.opened(None);
        this
    }

    pub fn next_generation(&self) -> u64 {
        let next = self.generation.get().wrapping_add(1);
        self.generation.set(next);
        next
    }

    pub fn opened(&self, identity: Option<[u8; 32]>) {
        self.identity.set(identity);
        self.locked.take();
        self.activity.set(Instant::now());
        self.unlock.set_enabled(false);
        self.create.set_enabled(true);
        self.forget.set_enabled(false);
        for action in [&self.lock, &self.change, &self.idle, &self.export] {
            action.set_enabled(identity.is_some());
        }
    }
}

impl Ui {
    pub(super) fn setup_security(self: &Rc<Self>, app: &adw::Application) {
        let s = &self.security;
        let actions: [(&gio::SimpleAction, ActionHandler); 6] = [
            (&s.create, Self::choose_empty_folder),
            (&s.export, Self::export_decrypted),
            (&s.lock, Self::lock_vault),
            (&s.unlock, Self::unlock_locked),
            (&s.change, Self::change_passphrase),
            (&s.forget, Self::forget_key),
        ];
        for (action, callback) in actions {
            let ui = Rc::clone(self);
            action.connect_activate(move |_, _| callback(&ui));
            self.window.add_action(action);
        }
        app.set_accels_for_action("win.lock", &["<Control>l"]);
        self.window.add_action(&s.idle);
        s.idle.connect_activate(|action, _| {
            let enabled = action.state().and_then(|v| v.get::<bool>()).unwrap_or(false);
            action.set_state(&(!enabled).to_variant());
        });
        self.track_activity(&self.window);
        let ui = Rc::downgrade(self);
        glib::timeout_add_seconds_local(5, move || {
            let Some(ui) = ui.upgrade() else { return glib::ControlFlow::Break };
            let s = &ui.security;
            if s.lock.is_enabled()
                && s.idle.state().and_then(|v| v.get::<bool>()) == Some(true)
                && s.activity.get().elapsed() >= Duration::from_secs(300)
            {
                ui.lock_vault();
            }
            glib::ControlFlow::Continue
        });
    }

    pub(super) fn track_activity(self: &Rc<Self>, window: &impl IsA<gtk::Widget>) {
        let events = gtk::EventControllerLegacy::new();
        events.set_propagation_phase(gtk::PropagationPhase::Capture);
        let ui = Rc::downgrade(self);
        events.connect_event(move |_, event| {
            if matches!(
                event.event_type(),
                gdk::EventType::KeyPress
                    | gdk::EventType::ButtonPress
                    | gdk::EventType::MotionNotify
                    | gdk::EventType::TouchBegin
                    | gdk::EventType::Scroll
            ) && let Some(ui) = ui.upgrade()
            {
                ui.security.activity.set(Instant::now());
            }
            glib::Propagation::Proceed
        });
        window.add_controller(events);
    }

    pub(super) fn has_locked_drafts(&self) -> bool {
        !self.security.drafts.borrow().is_empty()
    }

    fn lock_vault(self: &Rc<Self>) {
        let s = &self.security;
        let root = self.state.borrow().vault.as_ref().filter(|v| v.is_encrypted()).map(|v| v.root().to_owned());
        let Some(root) = root else { return };
        if let Some(active) = s.exporting.take() {
            active.store(false, Ordering::Release);
        }
        self.close_ocr();
        s.next_generation();
        let dialogs = self.window.dialogs();
        for index in (0..dialogs.n_items()).rev() {
            if let Some(dialog) = dialogs.item(index).and_downcast::<adw::Dialog>() {
                dialog.force_close();
            }
        }
        for item in self.notifications.take() {
            if let Some(toast) = item.upgrade() {
                toast.dismiss();
            }
        }
        self.save_state();
        self.persistence.borrow_mut().close_vault();
        let (open, mut drafts) = {
            let mut state = self.state.borrow_mut();
            state.watcher = None;
            state.vault = None;
            state.vanished = None;
            (state.open.take(), std::mem::take(&mut state.unsaved))
        };
        if let Some(note) = open.filter(OpenNote::is_dirty) {
            drafts.insert(0, note);
        }
        s.drafts.replace(drafts);
        self.index_new_vault(); // invalidates outstanding index jobs
        self.load_generation.set(self.load_generation.get().wrapping_add(1));
        self.cover.set_visible(false);
        self.cover.set_paintable(None::<&gdk::Paintable>);
        self.editor.set_opacity(1.0);
        self.show_blank();
        self.banner.set_title("");
        self.set_tree(Default::default());
        self.update_unsaved();
        for action in &self.item_actions {
            action.set_enabled(false);
        }
        for action in [&s.lock, &s.change, &s.idle, &s.forget, &s.export] {
            action.set_enabled(false);
        }
        self.show_locked(root);
    }

    pub(super) fn show_locked(&self, root: PathBuf) {
        let s = &self.security;
        s.locked.replace(Some(root));
        self.layout.set_vault(None);
        let unlock = gtk::Button::builder()
            .label("Unlock Vault…")
            .action_name("win.unlock")
            .halign(gtk::Align::Center)
            .css_classes(["suggested-action", "pill"])
            .build();
        let message = if self.has_locked_drafts() {
            "Unsaved edits are in memory. Unlock this vault to review them."
        } else {
            "Unlock to read and edit your notes."
        };
        let page = adw::StatusPage::builder()
            .title("Vault Locked")
            .icon_name("changes-prevent-symbolic")
            .description(message)
            .child(&unlock)
            .build();
        self.toasts.set_child(Some(&page));
        s.unlock.set_enabled(true);
        s.create.set_enabled(!self.has_locked_drafts());
        self.window.set_title(Some("Vault Locked — Vibemata Notes"));
    }

    pub(super) fn unlock_locked(self: &Rc<Self>) {
        let root = self.security.locked.borrow().clone();
        if let Some(root) = root {
            self.authenticate(root, self.security.identity.get().is_some());
        }
    }

    // Serialize modal flows, including the intervals spent waiting for workers.
    fn operation(self: &Rc<Self>, run: impl AsyncFnOnce(Rc<Self>) -> Outcome + 'static) {
        if self.security.busy.replace(true) {
            return;
        }
        let ui = Rc::clone(self);
        let content = self.window.content().expect("window toolbar");
        content.set_sensitive(false);
        glib::spawn_future_local(async move {
            let result = run(Rc::clone(&ui)).await;
            ui.security.busy.set(false);
            content.set_sensitive(true);
            if let Err(message) = result {
                ui.toast(&message);
            }
        });
    }

    fn choose_empty_folder(self: &Rc<Self>) {
        let ui = Rc::clone(self);
        self.confirm_unsaved("Save Changes Before Creating a Vault?", move || {
            ui.operation(async |ui| {
                let generation = ui.security.generation.get();
                let chooser = gtk::FileDialog::builder().title("Choose an Empty Folder").modal(true).build();
                let folder = match chooser.select_folder_future(Some(&ui.window)).await {
                    Ok(folder) => folder,
                    Err(err) if err.matches(gtk::DialogError::Dismissed) => return Ok(()),
                    Err(err) => return Err(err.to_string()),
                };
                if generation != ui.security.generation.get() {
                    return Ok(());
                }
                let root = folder.path().ok_or("Choose a local folder.")?;
                Vault::check_encrypted_destination(&root).map_err(|e| e.to_string())?;
                let Some(pass) = ui.new_passphrase(true).await else { return Ok(()) };
                let progress = progress_dialog("Generating encryption keys…");
                progress.present(Some(&ui.window));
                let result = worker(move || {
                    KeyFile::create(&pass, Argon2Settings::DEFAULT).map_err(|e| e.to_string())
                }).await;
                // Locking already closes every dialog and invalidates this operation.
                if generation != ui.security.generation.get() {
                    return Ok(());
                }
                progress.force_close();
                let keys = result?;
                let display = keys.recovery_key.display();
                let mut mismatch = false;
                loop {
                    let label = gtk::Label::builder()
                        .wrap(true)
                        .wrap_mode(gtk::pango::WrapMode::Char)
                        .max_width_chars(32)
                        .selectable(true)
                        .label(display.as_str())
                        .build();
                    let title = if mismatch { "Recovery Key Did Not Match" } else { "Save Your Recovery Key" };
                    let dialog = prompt(title,
                        "Write this key down and keep it separate from the vault. If you lose both credentials, the notes cannot be recovered. You will need to re-enter the key next.",
                        "I Saved My Key", &[label.upcast_ref()]);
                    let response = dialog.choose_future(Some(&ui.window)).await;
                    label.set_text("");
                    if response != "ok" {
                        return Ok(());
                    }
                    let input = password("Enter the full recovery key");
                    let dialog = prompt("Verify Your Copy",
                        "Enter the recovery key you saved. Spaces and hyphens are optional.",
                        "Create Vault", &[input.upcast_ref()]);
                    let response = dialog.choose_future(Some(&ui.window)).await;
                    let entered = take_secret(&input);
                    if response != "ok" {
                        return Ok(());
                    }
                    if RecoveryKey::parse(&entered).is_some_and(|k| k.display().as_str() == display.as_str()) {
                        break;
                    }
                    mismatch = true;
                }
                if generation != ui.security.generation.get() {
                    return Ok(());
                }
                let identity = keys.master_key.session_id();
                let vault = worker(move || Vault::create_with_keys(root, &keys).map_err(|e| e.to_string())).await?;
                if generation == ui.security.generation.get() {
                    ui.attach_vault(vault, Some(identity));
                }
                Ok(())
            });
        });
    }

    async fn new_passphrase(&self, creating: bool) -> Option<Secret> {
        let pass = password("New passphrase");
        let confirm = password("Repeat the new passphrase");
        let (title, body) = if creating {
            (
                "New Encrypted Vault",
                "Use an empty folder. This leaves existing files and backups unchanged. External editors cannot read encrypted notes. Anyone with a copy can guess offline, so use several random words.",
            )
        } else {
            (
                "Change Passphrase",
                "Use several random words to resist offline guessing. The recovery key and remembered device keys will still work.",
            )
        };
        let error = gtk::Label::builder()
            .wrap(true)
            .xalign(0.0)
            .css_classes(["error"])
            .accessible_role(gtk::AccessibleRole::Alert)
            .visible(false)
            .build();
        let dialog = prompt(title, body, "Continue", &[pass.upcast_ref(), confirm.upcast_ref(), error.upcast_ref()]);
        // AlertDialog closes on response, so validate before enabling Continue.
        dialog.set_response_enabled("ok", false);
        let revision = Rc::new(Cell::new(0_u64));
        let handlers = [&pass, &confirm].map(|entry| {
            let revision = Rc::clone(&revision);
            let dialog = dialog.downgrade();
            let pass = pass.downgrade();
            let confirm = confirm.downgrade();
            let error = error.clone();
            entry.connect_changed(move |_| {
                let Some(dialog) = dialog.upgrade() else { return };
                let current = revision.get().wrapping_add(1);
                revision.set(current);
                dialog.set_response_enabled("ok", false);
                error.set_visible(false);
                let revision = Rc::clone(&revision);
                let dialog = dialog.downgrade();
                let pass = pass.clone();
                let confirm = confirm.clone();
                let error = error.clone();
                glib::spawn_future_local(async move {
                    glib::timeout_future(Duration::from_millis(350)).await;
                    if revision.get() != current {
                        return;
                    }
                    let (Some(pass), Some(confirm)) = (pass.upgrade(), confirm.upgrade()) else { return };
                    let secret = Zeroizing::new(pass.text().to_string());
                    if secret.is_empty() {
                        return;
                    }
                    let strong = gio::spawn_blocking(move || KeyFile::strong_passphrase(&secret)).await;
                    // A later edit or cancellation invalidates this worker's result.
                    if revision.get() != current {
                        return;
                    }
                    let Some(dialog) = dialog.upgrade() else { return };
                    let message = match strong {
                        Err(_) => "Could not check passphrase strength. Edit the passphrase to retry.",
                        Ok(false) => "Passphrase is too weak. Try several unrelated words.",
                        Ok(true) if confirm.text().is_empty() => return,
                        Ok(true) if pass.text() != confirm.text() => "Passphrases do not match.",
                        Ok(true) => {
                            dialog.set_response_enabled("ok", true);
                            return;
                        }
                    };
                    error.set_text(message);
                    error.set_visible(true);
                });
            })
        });
        let response = dialog.choose_future(Some(&self.window)).await;
        revision.set(revision.get().wrapping_add(1));
        for (entry, handler) in [&pass, &confirm].into_iter().zip(handlers) {
            entry.disconnect(handler);
        }
        confirm.set_text("");
        let secret = take_secret(&pass);
        (response == "ok").then_some(secret)
    }

    pub(super) fn authenticate(self: &Rc<Self>, root: PathBuf, locked: bool) {
        self.operation(async move |ui| {
            let generation = ui.security.generation.get();
            let file = Vault::key_file(&root).map_err(|e| e.to_string())?;
            let id = credential_id(&root, &file);
            let lookup = id.clone();
            let remembered = gio::spawn_blocking(move || keyring::has_key(&lookup).ok()).await.unwrap_or(None);
            if generation != ui.security.generation.get() {
                return Ok(());
            }
            let entry = password("Passphrase or recovery key");
            let recovery = gtk::CheckButton::with_label("Use recovery key");
            let remember = gtk::CheckButton::with_label("Remember key in the system keyring");
            remember.set_visible(remembered == Some(false));
            let dialog = prompt(
                "Unlock Vault",
                &root.display().to_string(),
                "Unlock",
                &[entry.upcast_ref(), recovery.upcast_ref(), remember.upcast_ref()],
            );
            if remembered == Some(true) && !locked {
                dialog.add_response("saved", "Use Remembered Key");
            }
            let response = dialog.choose_future(Some(&ui.window)).await;
            let secret = take_secret(&entry);
            let use_recovery = recovery.is_active();
            let save = remember.is_active();
            let saved = response == "saved";
            if !saved && response != "ok" {
                return Ok(());
            }
            let progress = progress_dialog("Unlocking vault…");
            progress.present(Some(&ui.window));
            let result = worker(move || {
                let master = if saved {
                    keyring::recall(&id)
                        .map_err(|_| "Could not read the system keyring.")?
                        .ok_or("No remembered key found. Enter your passphrase.")?
                } else {
                    derive(&file, secret, use_recovery)?
                };
                if Vault::key_file(&root).map_err(|e| e.to_string())? != file {
                    return Err("Vault credentials changed during unlock. Please try again.".into());
                }
                let vault = match workspace::cache_dir(&root) {
                    Some(dir) => Vault::unlock_with_cache(&root, &master, &dir.join("tree.sealed")),
                    None => Vault::unlock(&root, &master),
                }
                .map_err(|e| e.to_string())?;
                let failed = save && !saved && keyring::remember(&id, &master).is_err();
                Ok((vault, master.session_id(), failed))
            })
            .await;
            if generation == ui.security.generation.get() {
                progress.force_close();
                let (vault, identity, failed) = result?;
                ui.attach_vault(vault, Some(identity));
                if ui.security.generation.get() != generation {
                    ui.security.forget.set_enabled(remembered == Some(true) || (save && !failed));
                }
                if failed {
                    ui.toast("Could not remember the key. Unlock with your passphrase next time.");
                }
            }
            Ok(())
        });
    }

    fn export_decrypted(self: &Rc<Self>) {
        self.operation(async |ui| {
            let generation = ui.security.generation.get();
            let chooser = gtk::FileDialog::builder()
                .title("Choose a Parent Folder for the Decrypted Copy")
                .modal(true)
                .build();
            let parent = match chooser.select_folder_future(Some(&ui.window)).await {
                Ok(folder) => folder.path().ok_or("Choose a local folder.")?,
                Err(err) if err.matches(gtk::DialogError::Dismissed) => return Ok(()),
                Err(err) => return Err(err.to_string()),
            };
            if generation != ui.security.generation.get() {
                return Ok(());
            }

            let parent = Vault::export_parent(&parent).map_err(|e| e.to_string())?;
            let dirty = !ui.unsaved_notes().is_empty();
            let accept = if dirty { "Save All and Export" } else { "Export Decrypted Copy" };
            let name = gtk::Entry::builder()
                .text("Decrypted Notes")
                .placeholder_text("New folder name")
                .build();
            let label = gtk::Label::builder().label("New folder name").xalign(0.0).build();
            let error = gtk::Label::builder()
                .xalign(0.0)
                .wrap(true)
                .css_classes(["error"])
                .accessible_role(gtk::AccessibleRole::Alert)
                .build();
            let dialog = prompt(
                "Export Unencrypted Files?",
                &format!(
                    "Anyone with access to the copy can read your notes and attachments. A synced destination may upload them. The original vault stays encrypted.\n\nCreate a new folder in\n{}",
                    parent.display()
                ),
                accept,
                &[label.upcast_ref(), name.upcast_ref(), error.upcast_ref()],
            );
            dialog.set_default_response(Some("cancel"));
            dialog.set_response_appearance("ok", adw::ResponseAppearance::Destructive);
            let weak = dialog.downgrade();
            let folder = parent.clone();
            let validate = move |entry: &gtk::Entry| {
                if let Some(dialog) = weak.upgrade() {
                    let result = Vault::export_destination(&folder, &entry.text());
                    dialog.set_response_enabled("ok", result.is_ok());
                    error.set_visible(result.is_err());
                    if let Err(reason) = result {
                        error.set_text(&reason.to_string());
                    }
                }
            };
            validate(&name);
            name.connect_changed(validate);
            if dialog.choose_future(Some(&ui.window)).await != "ok" || generation != ui.security.generation.get() {
                return Ok(());
            }
            if dirty && !ui.save_where(|_| true) {
                return Err("Export stopped. Resolve any save errors or conflicts first.".into());
            }
            let name = name.text().to_string();
            let vault = ui.state.borrow().vault.clone().ok_or("Vault locked.")?;
            let active = Arc::new(AtomicBool::new(true));
            ui.security.exporting.replace(Some(Arc::clone(&active)));
            let spinner = gtk::Spinner::builder().spinning(true).width_request(32).height_request(32).build();
            let progress = adw::AlertDialog::builder()
                .heading("Exporting Decrypted Copy…")
                .extra_child(&spinner)
                .close_response("cancel")
                .build();
            progress.add_response("cancel", "Cancel");
            let cancel = Arc::clone(&active);
            progress.connect_response(None, move |_, _| cancel.store(false, Ordering::Release));
            progress.present(Some(&ui.window));
            let running = Arc::clone(&active);
            let result = worker(move || {
                vault.export_decrypted(&parent, &name, || running.load(Ordering::Acquire)).map_err(|e| e.to_string())
            })
            .await;
            ui.security.exporting.take();
            if generation != ui.security.generation.get() {
                ui.toast(match result {
                    Ok(_) => "The decrypted copy finished before locking.",
                    Err(_) => "Export interrupted by locking. Check the destination for any remaining plaintext.",
                });
                return Ok(());
            }
            if active.load(Ordering::Acquire) {
                progress.force_close();
            }
            let report = result?;
            let mut summary = format!(
                "Files: {}\nFolders: {}\n\n{}",
                report.files, report.folders, report.destination.display()
            );
            if report.issues > 0 {
                summary.push_str(&format!(
                    "\n\nVault issues: {}. Review recovered items and conflict copies. Only visible files were exported.",
                    report.issues
                ));
            }
            if report.missing_timestamps > 0 {
                summary.push_str(&format!("\n\nModification times unavailable for {} files.", report.missing_timestamps));
            }
            let done = adw::AlertDialog::builder()
                .heading("Decrypted Copy Saved")
                .body(summary)
                .body_use_markup(false)
                .close_response("done")
                .build();
            done.add_response("done", "Done");
            done.present(Some(&ui.window));
            Ok(())
        });
    }

    fn change_passphrase(self: &Rc<Self>) {
        self.operation(async |ui| {
            let generation = ui.security.generation.get();
            let root = ui.encrypted_root()?;
            let file = Vault::key_file(root).map_err(|e| e.to_string())?;
            let entry = password("Current passphrase or recovery key");
            let recovery = gtk::CheckButton::with_label("Use recovery key");
            let dialog = prompt(
                "Confirm Your Identity",
                "Enter a credential for the open vault.",
                "Continue",
                &[entry.upcast_ref(), recovery.upcast_ref()],
            );
            if dialog.choose_future(Some(&ui.window)).await != "ok" {
                return Ok(());
            }
            let secret = take_secret(&entry);
            let use_recovery = recovery.is_active();
            let Some(pass) = ui.new_passphrase(false).await else { return Ok(()) };
            if generation != ui.security.generation.get() {
                return Ok(());
            }
            let vault = ui.state.borrow().vault.clone().ok_or("Vault locked.")?;
            worker(move || {
                let master = derive(&file, secret, use_recovery)?;
                vault.change_passphrase(&file, &master, &pass, Argon2Settings::DEFAULT).map_err(|e| e.to_string())
            })
            .await?;
            ui.toast("Passphrase changed. The recovery key is unchanged.");
            Ok(())
        });
    }

    fn encrypted_root(&self) -> Result<PathBuf, String> {
        self.state
            .borrow()
            .vault
            .as_ref()
            .filter(|v| v.is_encrypted())
            .map(|v| v.root().to_owned())
            .ok_or_else(|| "Vault locked.".into())
    }

    fn forget_key(self: &Rc<Self>) {
        self.operation(async |ui| {
            let root = ui.encrypted_root()?;
            let file = Vault::key_file(&root).map_err(|e| e.to_string())?;
            let id = credential_id(&root, &file);
            worker(move || keyring::forget(&id).map_err(|_| "Could not remove the key from the keyring.".into()))
                .await?;
            ui.security.forget.set_enabled(false);
            ui.toast("The system keyring no longer has a key for this vault.");
            Ok(())
        });
    }
}

fn credential_id(root: &std::path::Path, file: &KeyFile) -> String {
    format!("{}-{}", vibemata_core::state::vault_key(root), file.keyring_id())
}

fn derive(file: &KeyFile, secret: Secret, recovery: bool) -> Result<MasterKey, String> {
    if recovery {
        let key = RecoveryKey::parse(&secret).ok_or("Invalid recovery key. Enter all 52 characters.")?;
        file.unlock_with_recovery_key(&key)
    } else {
        file.unlock_with_passphrase(&secret)
    }
    .map_err(|e| e.to_string())
}

async fn worker<T: Send + 'static>(task: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    gio::spawn_blocking(task).await.map_err(|_| "Vault operation was interrupted.")?
}

fn progress_dialog(message: &str) -> adw::Dialog {
    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(16)
        .margin_top(32)
        .margin_bottom(32)
        .margin_start(24)
        .margin_end(24)
        .build();
    let spinner = gtk::Spinner::builder()
        .spinning(true)
        .halign(gtk::Align::Center)
        .width_request(32)
        .height_request(32)
        .build();
    content.append(&spinner);
    content.append(&gtk::Label::new(Some(message)));
    adw::Dialog::builder()
        .title(message)
        .can_close(false)
        .content_width(320)
        .child(&content)
        .build()
}

fn password(placeholder: &str) -> gtk::PasswordEntry {
    let entry = gtk::PasswordEntry::new();
    entry.set_placeholder_text(Some(placeholder));
    entry.set_show_peek_icon(true);
    entry.set_activates_default(true);
    entry
}

fn take_secret(entry: &gtk::PasswordEntry) -> Secret {
    let text = Zeroizing::new(entry.text().to_string());
    entry.set_text("");
    text
}

fn prompt(title: &str, body: &str, accept: &str, widgets: &[&gtk::Widget]) -> adw::AlertDialog {
    let fields = gtk::Box::new(gtk::Orientation::Vertical, 8);
    for widget in widgets {
        fields.append(*widget);
    }
    let dialog = adw::AlertDialog::builder()
        .heading(title)
        .body(body)
        .body_use_markup(false)
        .extra_child(&fields)
        .close_response("cancel")
        .default_response("ok")
        .build();
    dialog.add_responses(&[("cancel", "Cancel"), ("ok", accept)]);
    dialog.set_response_appearance("ok", adw::ResponseAppearance::Suggested);
    dialog
}
