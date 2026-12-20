use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::Editor;
use crate::updates::{self, Installation, Version};

#[derive(Clone)]
enum Update {
    Idle,
    Checking,
    Available(Version),
    Installing,
    Installed(Version),
}

pub(super) struct Dialog {
    window: adw::Window,
    status: gtk::Label,
    spinner: gtk::Spinner,
    check: gtk::Button,
    install: gtk::Button,
    releases: gtk::LinkButton,
    state: RefCell<Update>,
    installation: Option<Installation>,
}

impl Dialog {
    pub(super) fn new(editor: &Rc<Editor>) -> Rc<Self> {
        let window = adw::Window::builder()
            .title("About Scrip")
            .transient_for(&editor.window)
            .modal(true)
            .destroy_with_parent(true)
            .hide_on_close(true)
            .default_width(480)
            .default_height(440)
            .build();
        window.add_css_class("scrip-dialog");

        let heading = adw::StatusPage::builder()
            .icon_name(crate::APP_ID)
            .title("Scrip")
            .description(format!("Version {}", env!("CARGO_PKG_VERSION")))
            .build();
        heading.add_css_class("compact");

        let status = gtk::Label::builder()
            .wrap(true)
            .justify(gtk::Justification::Center)
            .label("Check for a newer stable release.")
            .build();
        status.add_css_class("dim-label");
        let spinner = gtk::Spinner::new();
        let check = gtk::Button::with_label("Check for Updates");
        let install = gtk::Button::with_label("Install and Restart");
        install.add_css_class("suggested-action");
        let releases = gtk::LinkButton::with_label(updates::RELEASES, "Download Release");
        let buttons = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        buttons.set_halign(gtk::Align::Center);
        buttons.append(&spinner);
        buttons.append(&check);
        buttons.append(&install);
        let details = gtk::Button::with_label("Credits and System Information");
        details.set_halign(gtk::Align::Center);
        details.add_css_class("flat");
        details.connect_clicked({
            let window = window.downgrade();
            let editor = Rc::downgrade(editor);
            move |_| {
                if let (Some(window), Some(editor)) = (window.upgrade(), editor.upgrade()) {
                    crate::preferences::show_about_details(
                        &window,
                        editor.active_connection().profile.id(),
                    );
                }
            }
        });

        let body = gtk::Box::new(gtk::Orientation::Vertical, 12);
        body.set_margin_start(24);
        body.set_margin_end(24);
        body.set_margin_bottom(20);
        body.append(&heading);
        body.append(&status);
        body.append(&buttons);
        body.append(&releases);
        body.append(&details);
        let clamp = adw::Clamp::builder().child(&body).build();
        let scroller = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .child(&clamp)
            .build();
        let layout = gtk::Box::new(gtk::Orientation::Vertical, 0);
        layout.append(&adw::HeaderBar::new());
        layout.append(&scroller);
        window.set_content(Some(&layout));

        let dialog = Rc::new(Self {
            window,
            status,
            spinner,
            check,
            install,
            releases,
            state: RefCell::new(Update::Idle),
            installation: Installation::discover(&glib::user_data_dir()),
        });
        dialog.set(Update::Idle, "Check for a newer stable release.");
        dialog.check.connect_clicked({
            let editor = Rc::downgrade(editor);
            let dialog = Rc::downgrade(&dialog);
            move |_| {
                if let (Some(dialog), Some(editor)) = (dialog.upgrade(), editor.upgrade()) {
                    dialog.check(&editor);
                }
            }
        });
        dialog.install.connect_clicked({
            let editor = Rc::downgrade(editor);
            let dialog = Rc::downgrade(&dialog);
            move |_| {
                if let (Some(dialog), Some(editor)) = (dialog.upgrade(), editor.upgrade()) {
                    let state = dialog.state.borrow().clone();
                    match state {
                        Update::Available(version) => dialog.install(&editor, version),
                        Update::Installed(version) => dialog.restart(&editor, version),
                        _ => (),
                    }
                }
            }
        });
        dialog
    }

    pub(super) fn present(&self) {
        self.window.present();
    }

    pub(super) fn destroy(&self) {
        self.window.set_transient_for(gtk::Window::NONE);
        self.window.destroy();
    }

    fn set(&self, state: Update, message: &str) {
        let busy = matches!(state, Update::Checking | Update::Installing);
        let available = matches!(state, Update::Available(_));
        let installed = matches!(state, Update::Installed(_));
        self.state.replace(state);
        self.status.set_text(message);
        self.spinner.set_visible(busy);
        self.spinner.set_spinning(busy);
        self.check.set_sensitive(!busy);
        self.install
            .set_visible(self.installation.is_some() && (available || installed));
        self.install.set_label(if installed {
            "Restart Scrip"
        } else {
            "Install and Restart"
        });
        self.releases
            .set_visible(self.installation.is_none() && available);
    }

    fn check(self: &Rc<Self>, editor: &Rc<Editor>) {
        if let Some(version) = self
            .installation
            .as_ref()
            .and_then(Installation::installed_version)
            && version > updates::running_version()
        {
            self.ready(version);
            return;
        }
        self.set(Update::Checking, "Checking for updates…");
        let task = editor.runtime.spawn_blocking(updates::check);
        let dialog = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = task
                .await
                .unwrap_or_else(|_| Err("The update check stopped.".into()));
            let Some(dialog) = dialog.upgrade() else {
                return;
            };
            match result {
                Ok(Some(version)) => {
                    let mut status = format!("Scrip {version} is available.");
                    if dialog.installation.is_none() {
                        status.push_str(" In-app installation is available for copies installed with Scrip’s release installer.");
                    }
                    dialog.set(Update::Available(version), &status);
                }
                Ok(None) => dialog.set(Update::Idle, "Scrip is up to date."),
                Err(error) => dialog.set(Update::Idle, &error),
            }
        });
    }

    fn install(self: &Rc<Self>, editor: &Rc<Editor>, version: Version) {
        let Some(installation) = self.installation.clone() else {
            return;
        };
        editor.installing_update.set(true);
        self.set(
            Update::Installing,
            &format!("Downloading and installing Scrip {version}…"),
        );
        let requested = version.clone();
        let task = editor
            .runtime
            .spawn_blocking(move || installation.install(requested));
        let dialog = Rc::downgrade(self);
        let editor = Rc::downgrade(editor);
        glib::spawn_future_local(async move {
            let result = task
                .await
                .unwrap_or_else(|_| Err("The installer stopped.".into()));
            let (Some(dialog), Some(editor)) = (dialog.upgrade(), editor.upgrade()) else {
                return;
            };
            editor.installing_update.set(false);
            match result {
                Ok(version) => {
                    dialog.ready(version.clone());
                    if dialog.window.is_visible() {
                        dialog.restart(&editor, version);
                    }
                }
                Err(error) => dialog.set(Update::Available(version), &error),
            }
        });
    }

    fn ready(&self, version: Version) {
        let message = format!("Scrip {version} is installed. Restart to finish.");
        self.set(Update::Installed(version), &message);
    }

    fn restart(&self, editor: &Rc<Editor>, version: Version) {
        if editor.exporting.get() {
            self.status
                .set_text("Wait for the PDF export to finish before restarting Scrip.");
            return;
        }
        let Some(installation) = &self.installation else {
            return;
        };
        if installation
            .installed_version()
            .is_none_or(|installed| installed < version)
        {
            self.status
                .set_text("The updated launcher is unavailable. Check for updates again.");
            return;
        }
        self.ready(version);
        let launcher = installation.launcher.clone();
        let about = self.window.clone();
        editor.confirm_unsaved_from(&self.window, move |editor| {
            editor.remember_position();
            editor.restart_launcher.replace(Some(launcher));
            editor.closing.set(true);
            let window = editor.window.clone();
            // Let the save dialog finish its response before closing its parent windows.
            glib::idle_add_local_once(move || {
                about.set_visible(false);
                window.close();
            });
        });
    }
}
