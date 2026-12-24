//! Per-device AI preferences. Opening the dialog never contacts a server or
//! unlocks the keyring. Discovery uses only the explicitly selected feature.
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use adw::prelude::*;
use gtk::{gio, glib};
use vibemata_core::ai::{Feature, FeatureSettings, Provider, Settings};
use vibemata_core::network::{Gate, Policy};
use vibemata_core::state;
use zeroize::Zeroizing;

use crate::{Ui, keyring, workspace};

type Secret = Zeroizing<String>;

#[derive(Default)]
pub(super) struct Ai {
    pub gate: Arc<Gate>,
    pub ocr: RefCell<Option<Rc<crate::ocr::OcrWindow>>>,
}

pub(super) fn config_path() -> Option<PathBuf> {
    workspace::xdg_dir("XDG_CONFIG_HOME", ".config").map(|dir| dir.join("ai.toml"))
}

impl Ui {
    pub(super) fn setup_ai(self: &Rc<Self>) {
        let settings_action = gio::SimpleAction::new("ai-settings", None);
        let weak = Rc::downgrade(self);
        settings_action.connect_activate(move |_, _| {
            let Some(ui) = weak.upgrade() else { return };
            ui.open_ai_settings(&ui.window);
        });
        self.window.add_action(&settings_action);

        let ocr_action = gio::SimpleAction::new("image-ocr", None);
        let weak = Rc::downgrade(self);
        ocr_action.connect_activate(move |_, _| {
            let Some(ui) = weak.upgrade() else { return };
            ui.open_ocr();
        });
        self.window.add_action(&ocr_action);
    }

    pub(super) fn open_ai_settings(self: &Rc<Self>, parent: &impl IsA<gtk::Widget>) {
        let Some(path) = config_path() else {
            self.toast("No configuration directory available.");
            return;
        };
        match state::load::<Settings>(&path) {
            Ok(settings) => {
                let weak = Rc::downgrade(self);
                let on_saved: Rc<dyn Fn()> = Rc::new(move || {
                    if let Some(ui) = weak.upgrade() {
                        ui.refresh_ocr_settings();
                    }
                });
                Form::present(parent, path, settings.unwrap_or_default(), Arc::clone(&self.ai.gate), on_saved);
            }
            Err(_) => self.toast("Cannot read ai.toml. Network access is disabled."),
        }
    }
}

fn switch(title: &str, active: bool) -> adw::SwitchRow {
    adw::SwitchRow::builder().title(title).active(active).build()
}

fn entry(title: &str, value: &str) -> adw::EntryRow {
    let row = adw::EntryRow::builder().title(title).build();
    row.set_text(value);
    row
}

struct ProviderRows {
    endpoint: adw::EntryRow,
    model: adw::EntryRow,
    key: adw::PasswordEntryRow,
    keep: adw::SwitchRow,
    http: adw::SwitchRow,
    bypass: adw::SwitchRow,
    ca: adw::EntryRow,
}

impl ProviderRows {
    fn new(group: &adw::PreferencesGroup, provider: &Provider) -> Self {
        let endpoint = entry("API base URL (include /v1)", &provider.endpoint);
        let model = entry("Model ID", &provider.model);
        let key = adw::PasswordEntryRow::builder().title("API key (optional)").build();
        let keep = switch("Use saved API key", provider.key_id.is_some());
        keep.set_visible(provider.key_id.is_some());
        keep.set_subtitle("Turn off and save to remove the stored key.");
        key.set_sensitive(!keep.is_active());
        keep.connect_active_notify({
            let key = key.clone();
            move |row| {
                key.set_sensitive(!row.is_active());
                if row.is_active() {
                    key.set_text("");
                }
            }
        });
        let http =
            switch("Allow plain HTTP for this endpoint", provider.approved_http.as_ref() == Some(&provider.endpoint));
        http.set_subtitle("HTTP exposes data and keys outside an encrypted tunnel. Only approve a trusted connection.");
        http.set_visible(provider.endpoint.to_ascii_lowercase().starts_with("http://"));
        let advanced = adw::ExpanderRow::builder().title("Connection options").build();
        let bypass = switch("Bypass configured proxy", provider.bypass_proxy);
        let ca = entry("Trusted CA (base64 DER, optional)", &provider.trusted_ca);
        advanced.set_subtitle("A custom CA replaces the system trust store for this endpoint.");
        advanced.add_row(&bypass);
        advanced.add_row(&ca);
        endpoint.connect_changed({
            let (http, keep, key, ca, bypass) = (http.clone(), keep.clone(), key.clone(), ca.clone(), bypass.clone());
            move |row| {
                // A new destination needs a fresh decision about credentials and routing.
                http.set_active(false);
                http.set_visible(row.text().trim().to_ascii_lowercase().starts_with("http://"));
                keep.set_active(false);
                keep.set_visible(false);
                key.set_text("");
                ca.set_text("");
                bypass.set_active(false);
            }
        });
        group.add(&endpoint);
        group.add(&http);
        group.add(&model);
        group.add(&keep);
        group.add(&key);
        group.add(&advanced);
        Self { endpoint, model, key, keep, http, bypass, ca }
    }

    fn read(&self, saved: &Provider) -> Provider {
        let endpoint = self.endpoint.text().trim().to_owned();
        Provider {
            approved_http: self.http.is_active().then(|| endpoint.clone()),
            key_id: if self.keep.is_active() && endpoint == saved.endpoint { saved.key_id.clone() } else { None },
            endpoint,
            model: self.model.text().trim().to_owned(),
            trusted_ca: self.ca.text().trim().to_owned(),
            bypass_proxy: self.bypass.is_active(),
        }
    }

    fn secret(&self) -> Secret {
        Zeroizing::new(self.key.text().trim().to_owned())
    }
}

struct FeatureRows {
    enabled: adw::SwitchRow,
    inherit: adw::SwitchRow,
    custom: ProviderRows,
}

impl FeatureRows {
    fn new(page: &adw::PreferencesPage, feature: Feature, settings: &FeatureSettings) -> (Self, gtk::Button) {
        let group = adw::PreferencesGroup::builder().title(feature.name()).build();
        let enabled = switch(&format!("Enable {}", feature.name()), settings.enabled);
        let inherit = switch("Use main model", settings.use_main);
        inherit.set_subtitle("Share the endpoint, model and API key.");
        group.add(&enabled);
        group.add(&inherit);
        page.add(&group);
        let custom_group = adw::PreferencesGroup::new();
        let custom = ProviderRows::new(&custom_group, &settings.provider);
        inherit.bind_property("active", &custom_group, "visible").invert_boolean().sync_create().build();
        page.add(&custom_group);
        let test = gtk::Button::with_label("Test & List Models");
        test.add_css_class("flat");
        group.set_header_suffix(Some(&test));
        (Self { enabled, inherit, custom }, test)
    }

    fn read(&self, saved: &FeatureSettings) -> FeatureSettings {
        FeatureSettings {
            enabled: self.enabled.is_active(),
            use_main: self.inherit.is_active(),
            provider: self.custom.read(&saved.provider),
        }
    }
}

struct Form {
    dialog: glib::WeakRef<adw::Dialog>,
    path: PathBuf,
    saved: Settings,
    gate: Arc<Gate>,
    on_saved: Rc<dyn Fn()>,
    network: adw::SwitchRow,
    private: adw::SwitchRow,
    link_local: adw::SwitchRow,
    proxy: adw::EntryRow,
    main: ProviderRows,
    chat: FeatureRows,
    ocr: FeatureRows,
    history: gtk::Label,
    spinner: gtk::Spinner,
}

impl Form {
    fn present(
        parent: &impl IsA<gtk::Widget>,
        path: PathBuf,
        saved: Settings,
        gate: Arc<Gate>,
        on_saved: Rc<dyn Fn()>,
    ) {
        let page = adw::PreferencesPage::new();
        let connections = adw::PreferencesGroup::builder()
            .title("Network access")
            .description("Off blocks all app connections. Tests use the current form and request only the server’s model list. No notes or documents are sent.")
            .build();
        let network = switch("Allow network access", saved.network.enabled);
        let private = switch("Private networks only", saved.network.private_only);
        private.set_subtitle(
            "Includes localhost, LAN and Tailscale. Proxied destinations must use IP addresses in this mode.",
        );
        let advanced = adw::ExpanderRow::builder().title("Advanced network settings").build();
        let link_local = switch("Allow link-local addresses in private mode", saved.network.link_local);
        let proxy = entry("Proxy URL (blank for direct connections)", &saved.network.proxy);
        advanced.add_row(&link_local);
        advanced.add_row(&proxy);
        connections.add(&network);
        connections.add(&private);
        connections.add(&advanced);
        page.add(&connections);

        let group = adw::PreferencesGroup::builder()
            .title("Main model")
            .description("Use an OpenAI-compatible server you trust. It receives any content you choose to process. Leave the key empty for a server without authentication.")
            .build();
        let main = ProviderRows::new(&group, &saved.main);
        page.add(&group);
        let (chat, chat_test) = FeatureRows::new(&page, Feature::Chat, &saved.chat);
        let (ocr, ocr_test) = FeatureRows::new(&page, Feature::Ocr, &saved.ocr);

        let records = adw::PreferencesGroup::new();
        let log =
            adw::ExpanderRow::builder().title("Connection history").subtitle("Last 30 attempts this session").build();
        let history = gtk::Label::builder()
            .xalign(0.0)
            .wrap(true)
            .selectable(true)
            .wrap_mode(gtk::pango::WrapMode::WordChar)
            .margin_start(16)
            .margin_end(16)
            .margin_top(12)
            .margin_bottom(12)
            .build();
        log.add_row(&history);
        records.add(&log);
        page.add(&records);
        let toolbar = adw::ToolbarView::new();
        let header = adw::HeaderBar::new();
        let save = gtk::Button::with_label("Save");
        save.add_css_class("suggested-action");
        let spinner = gtk::Spinner::new();
        header.pack_start(&spinner);
        header.pack_end(&save);
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&page));
        let dialog =
            adw::Dialog::builder().title("AI & Models").content_width(580).content_height(700).child(&toolbar).build();
        let form = Rc::new(Self {
            dialog: dialog.downgrade(),
            path,
            saved,
            gate,
            on_saved,
            network,
            private,
            link_local,
            proxy,
            main,
            chat,
            ocr,
            history,
            spinner,
        });
        form.refresh_log();
        for (button, feature) in [(chat_test, Feature::Chat), (ocr_test, Feature::Ocr)] {
            let form = form.clone();
            let rows = match feature {
                Feature::Ocr => &form.ocr,
                Feature::Chat => &form.chat,
            };
            let update = {
                let button = button.downgrade();
                let network = form.network.downgrade();
                let enabled = rows.enabled.downgrade();
                move |_: &adw::SwitchRow| {
                    if let (Some(button), Some(network), Some(enabled)) =
                        (button.upgrade(), network.upgrade(), enabled.upgrade())
                    {
                        button.set_sensitive(network.is_active() && enabled.is_active());
                    }
                }
            };
            update(&form.network);
            rows.enabled.connect_active_notify(update.clone());
            form.network.connect_active_notify(update);
            button.connect_clicked(move |_| form.test(feature));
        }
        save.connect_clicked(move |_| form.save());
        dialog.present(Some(parent));
    }

    fn settings(&self) -> Settings {
        Settings {
            network: Policy {
                enabled: self.network.is_active(),
                private_only: self.private.is_active(),
                link_local: self.link_local.is_active(),
                proxy: self.proxy.text().trim().to_owned(),
            },
            main: self.main.read(&self.saved.main),
            chat: self.chat.read(&self.saved.chat),
            ocr: self.ocr.read(&self.saved.ocr),
        }
    }

    fn refresh_log(&self) {
        let entries = self
            .gate
            .history()
            .into_iter()
            .map(|event| {
                let seconds = event.time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                let time = glib::DateTime::from_unix_local(seconds as i64)
                    .and_then(|date| date.format("%H:%M:%S"))
                    .unwrap_or_default();
                format!(
                    "{} · {} · {}:{}\n{} · {} B sent · {} B received",
                    time,
                    event.feature.name(),
                    event.host,
                    event.port,
                    event.outcome,
                    event.sent,
                    event.received
                )
            })
            .collect::<Vec<_>>();
        self.history.set_text(&if entries.is_empty() {
            "No connections this session.".into()
        } else {
            entries.join("\n\n")
        });
    }

    fn busy(&self, busy: bool) {
        if let Some(dialog) = self.dialog.upgrade() {
            dialog.set_can_close(!busy);
            if let Some(child) = dialog.child() {
                child.set_sensitive(!busy);
            }
            self.spinner.set_spinning(busy);
        }
    }

    fn error(&self, message: &str) {
        if let Some(dialog) = self.dialog.upgrade() {
            let alert = adw::AlertDialog::builder().heading("AI & Models").body(message).build();
            alert.add_response("ok", "OK");
            alert.present(Some(&dialog));
        }
    }

    fn test(self: &Rc<Self>, feature: Feature) {
        let settings = self.settings();
        let provider = match settings.provider(feature) {
            Ok(p) if !p.endpoint.is_empty() => p,
            Ok(_) => return self.error("Enter the API base URL first."),
            Err(reason) => return self.error(reason),
        };
        let row = if settings.feature(feature).use_main {
            &self.main
        } else {
            match feature {
                Feature::Chat => &self.chat.custom,
                Feature::Ocr => &self.ocr.custom,
            }
        };
        let model = row.model.clone();
        let key = row.secret();
        let stored = provider.key_id.clone();
        let binding = provider.key_binding();
        let gate = self.gate.clone();
        let form = self.clone();
        self.busy(true);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || {
                let key = match stored {
                    None => key,
                    Some(id) => keyring::api_key(&id, &binding)
                        .ok()
                        .flatten()
                        .ok_or("Could not retrieve the saved API key. Unlock the keyring or replace the key.")?,
                };
                gate.models(&settings, feature, &key)
            })
            .await
            .unwrap_or(Err("Connection test interrupted."));
            form.busy(false);
            form.refresh_log();
            match result {
                Err(reason) => form.error(reason),
                Ok(ids) => form.pick_model(&model, ids),
            }
        });
    }

    fn pick_model(&self, model: &adw::EntryRow, ids: Vec<String>) {
        let Some(dialog) = self.dialog.upgrade() else { return };
        let alert = adw::AlertDialog::builder()
            .heading("Connected")
            .body("Choose a model or keep your current ID. Save to apply changes.")
            .build();
        let choices = gtk::DropDown::from_strings(&ids.iter().map(String::as_str).collect::<Vec<_>>());
        choices.set_enable_search(true);
        let current = model.text();
        if let Some(index) = ids.iter().position(|id| id == current.as_str()) {
            choices.set_selected(index as u32);
        }
        alert.set_extra_child(Some(&choices));
        alert.add_responses(&[("cancel", "Keep Current"), ("use", "Use Model")]);
        alert.set_response_appearance("use", adw::ResponseAppearance::Suggested);
        let model = model.clone();
        alert.connect_response(Some("use"), move |_, _| {
            if let Some(id) = ids.get(choices.selected() as usize) {
                model.set_text(id);
            }
        });
        alert.present(Some(&dialog));
    }

    fn save(self: &Rc<Self>) {
        let mut settings = self.settings();
        // Keep dormant overrides intact. An incomplete hidden profile must
        // never prevent saving the shared configuration.
        if settings.chat.use_main {
            settings.chat.provider = self.saved.chat.provider.clone();
        }
        if settings.ocr.use_main {
            settings.ocr.provider = self.saved.ocr.provider.clone();
        }
        if let Err(reason) = settings.validate() {
            return self.error(reason);
        }
        let keys = [
            self.main.secret(),
            if settings.chat.use_main { Secret::default() } else { self.chat.custom.secret() },
            if settings.ocr.use_main { Secret::default() } else { self.ocr.custom.secret() },
        ];
        let path = self.path.clone();
        let old = self.saved.clone();
        let form = self.clone();
        self.busy(true);
        glib::spawn_future_local(async move {
            let result = gio::spawn_blocking(move || persist(&path, &old, settings, keys))
                .await
                .unwrap_or(Err("Could not finish saving AI settings."));
            form.busy(false);
            match result {
                Err(reason) => form.error(reason),
                Ok(clean) => {
                    (form.on_saved)();
                    if let Some(dialog) = form.dialog.upgrade() {
                        if !clean {
                            let alert = adw::AlertDialog::builder().heading("Settings saved")
                                .body("A previous key could not be removed from Secret Service. Remove the old Vibemata Notes AI entry in your keyring.").build();
                            alert.add_response("ok", "OK");
                            let parent = dialog.root().and_downcast::<gtk::Window>();
                            dialog.close();
                            alert.present(parent.as_ref());
                        } else {
                            dialog.close();
                        }
                    }
                }
            }
        });
    }
}

// New keys get fresh references. Keep old keys usable until the atomic
// settings write succeeds, then retire only the references it replaced.
fn persist(path: &Path, old: &Settings, mut settings: Settings, keys: [Secret; 3]) -> Result<bool, &'static str> {
    let mut created = Vec::new();
    let mut retired = Vec::new();
    let result = (|| {
        let profiles = [
            (&old.main, &mut settings.main),
            (&old.chat.provider, &mut settings.chat.provider),
            (&old.ocr.provider, &mut settings.ocr.provider),
        ];
        for ((before, after), key) in profiles.into_iter().zip(keys) {
            if !key.is_empty() {
                if after.endpoint.is_empty() {
                    return Err("Enter the API base URL before saving a key.");
                }
                let id = glib::uuid_string_random().to_string();
                let binding = after.key_binding();
                keyring::store_api_key(&id, &binding, &key)
                    .map_err(|_| "Could not store the API key. Unlock Secret Service or leave the key empty.")?;
                created.push((id.clone(), binding));
                after.key_id = Some(id);
            }
            if before.key_id != after.key_id
                && let Some(id) = &before.key_id
            {
                retired.push((id.clone(), before.key_binding()));
            }
        }
        state::save(path, &settings).map_err(|_| "Could not save AI settings.")
    })();
    let cleanup = if result.is_ok() { retired } else { created };
    let mut clean = true;
    for (id, binding) in cleanup {
        clean &= keyring::remove_api_key(&id, &binding).is_ok();
    }
    result.map(|()| clean)
}
