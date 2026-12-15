use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use hlatex::model::{BuildError, Location, Sha256Digest};
use hlatex::runner::Anchor;
use hlatex::service::HostedImage;
use hlatex::service::client::{self, PreviewPage};

#[cfg(test)]
#[path = "editor_tests.rs"]
mod editor_tests;
use sourceview::prelude::*;
use tokio::sync::{mpsc, oneshot};

use crate::engine::{Connection, LocalDraft, Project};
use crate::files::Files;
use crate::find::Find;
use crate::first_preview;
use crate::preferences;
use crate::settings::Settings;
use crate::theme::{self, Theme};

struct Document {
    buffer: sourceview::Buffer,
    etag: Option<glib::GString>,
}

#[derive(Default)]
struct Workspace {
    project: Option<Project>,
    documents: BTreeMap<String, Document>,
    active: Option<String>,
}

enum EngineMessage {
    Page(u64, PreviewPage, bool, Option<DraftIdentity>),
    LocalDraft(u64, LocalDraft, Option<DraftIdentity>),
    SavedPage(u64, Vec<u8>, oneshot::Sender<()>),
    RestoreDraft(u64, DraftIdentity, oneshot::Sender<bool>),
    Browse(u64, usize, Result<glib::Bytes, String>),
    PreviewFailed(u64, String, Option<Location>),
    ExportFinished(Result<PathBuf, String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckpointStatus {
    Cold,
    Ready,
    Used,
    Fast,
}

#[derive(Clone, PartialEq, Eq)]
struct DraftIdentity {
    snapshot: Sha256Digest,
    focus: Anchor,
}

struct RecentDraft {
    identity: DraftIdentity,
    texture: gdk::Texture,
    page: usize,
    status: CheckpointStatus,
}

#[derive(Clone, Copy)]
struct Pager {
    revision: i64,
    snapshot: Sha256Digest,
    page: usize,
    count: usize,
}

pub struct Editor {
    window: adw::ApplicationWindow,
    sidebar: gtk::Box,
    files: Files,
    rows: RefCell<Vec<String>>,
    project_title: gtk::Label,
    source_title: gtk::Label,
    source: sourceview::View,
    source_font: gtk::CssProvider,
    settings: RefCell<Settings>,
    theme_action: gio::SimpleAction,
    find: Rc<Find>,
    save: gtk::Button,
    export: gtk::Button,
    refresh: gtk::Button,
    live: gtk::ToggleButton,
    page_title: gtk::Label,
    page_box: gtk::Box,
    page_input: gtk::Entry,
    page_total: gtk::Label,
    previous: gtk::Button,
    next: gtk::Button,
    pager: Cell<Option<Pager>>,
    browsing: Cell<bool>,
    picture: gtk::Picture,
    paper: gtk::Stack,
    empty: adw::StatusPage,
    preview_scroll: gtk::ScrolledWindow,
    fit: gtk::Button,
    zoom_in: gtk::Button,
    zoom_out: gtk::Button,
    zoom: Cell<f64>,
    status: gtk::Label,
    position: gtk::Label,
    diagnostic: gtk::Button,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    problem: RefCell<Option<Location>>,
    workspace: RefCell<Workspace>,
    generation: Cell<u64>,
    checkpoint: Cell<CheckpointStatus>,
    recent_drafts: RefCell<VecDeque<RecentDraft>>,
    debounce: RefCell<Option<glib::SourceId>>,
    preview_task: RefCell<Option<tokio::task::JoinHandle<()>>>,
    exporting: Cell<bool>,
    closing: Cell<bool>,
    connection: Connection,
    excluded: Vec<String>,
    runtime: tokio::runtime::Handle,
    events: mpsc::UnboundedSender<EngineMessage>,
    _schemes: Option<tempfile::TempDir>,
}

impl Editor {
    pub fn new(
        app: &adw::Application,
        connection: Connection,
        runtime: tokio::runtime::Handle,
        excluded: Vec<String>,
    ) -> Rc<Self> {
        let schemes = theme::install();
        let (settings, settings_error) = match Settings::load() {
            Ok(settings) => (settings, None),
            Err(error) => (Settings::default(), Some(error)),
        };
        let theme_action = gio::SimpleAction::new_stateful(
            "theme",
            Some(glib::VariantTy::STRING),
            &settings.theme.name().to_variant(),
        );
        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Scrip")
            .default_width(1340)
            .default_height(820)
            .build();
        window.add_css_class("scrip");
        let header = adw::HeaderBar::new();
        let wordmark = gtk::Label::new(Some("Scrip"));
        wordmark.add_css_class("title");
        header.set_title_widget(Some(&wordmark));
        let open = gtk::Button::with_label("Open project");
        let save = icon_button("document-save-symbolic", "Save all (Ctrl+S)");
        save.set_sensitive(false);
        let sidebar_toggle = gtk::ToggleButton::new();
        sidebar_toggle.set_icon_name("sidebar-show-symbolic");
        sidebar_toggle.set_active(true);
        sidebar_toggle.set_tooltip_text(Some("Show project files"));
        header.pack_start(&sidebar_toggle);
        header.pack_start(&open);
        header.pack_start(&save);
        let export = gtk::Button::with_label("Export PDF");
        export.add_css_class("suggested-action");
        export.set_sensitive(false);
        let menu = gtk::MenuButton::builder()
            .icon_name("open-menu-symbolic")
            .tooltip_text("Main menu")
            .build();
        header.pack_end(&menu);
        header.pack_end(&export);

        let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
        sidebar.add_css_class("project");
        let project_title = label("Project files", "project-title");
        sidebar.append(&project_title);
        let files = Files::new();
        let file_scroll = gtk::ScrolledWindow::builder()
            .hscrollbar_policy(gtk::PolicyType::Never)
            .vexpand(true)
            .min_content_width(170)
            .child(&files.view)
            .build();
        sidebar.append(&file_scroll);

        let source_title = label("Source", "workspace-title");
        let source_bar = bar(&source_title);
        let source = sourceview::View::new();
        source.add_css_class("scrip-source");
        let source_font = gtk::CssProvider::new();
        source
            .style_context()
            .add_provider(&source_font, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        source.set_monospace(true);
        source.set_auto_indent(true);
        source.set_left_margin(12);
        source.set_right_margin(12);
        source.set_top_margin(12);
        source.set_bottom_margin(12);
        source.set_editable(false);
        let source_scroll = gtk::ScrolledWindow::builder()
            .vexpand(true)
            .hexpand(true)
            .min_content_width(180)
            .child(&source)
            .build();
        let source_panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        source_panel.add_css_class("editor-pane");
        let find = Find::new(&source);
        source_panel.append(&source_bar);
        source_panel.append(&find.bar);
        source_panel.append(&source_scroll);

        let page_title = label("Preview", "workspace-title");
        let preview_bar = bar(&page_title);
        let page_box = gtk::Box::new(gtk::Orientation::Horizontal, 3);
        let previous = icon_button("go-previous-symbolic", "Previous page");
        let next = icon_button("go-next-symbolic", "Next page");
        let page_input = gtk::Entry::builder()
            .width_chars(4)
            .max_width_chars(4)
            .max_length(5)
            .input_purpose(gtk::InputPurpose::Digits)
            .tooltip_text("Go to the page number you enter")
            .build();
        let page_total = gtk::Label::new(None);
        page_box.append(&previous);
        page_box.append(&page_input);
        page_box.append(&page_total);
        page_box.append(&next);
        page_box.set_visible(false);
        preview_bar.append(&page_box);
        let live = gtk::ToggleButton::with_label("Live");
        live.set_active(settings.live_preview);
        live.set_tooltip_text(Some("Refresh preview as you edit"));
        let refresh = icon_button("view-refresh-symbolic", "Preview at cursor (Ctrl+Enter)");
        let zoom_out = icon_button("zoom-out-symbolic", "Zoom out");
        let fit = icon_button("zoom-fit-best-symbolic", "Fit to width");
        let zoom_in = icon_button("zoom-in-symbolic", "Zoom in");
        for control in [&refresh, &zoom_out, &fit, &zoom_in] {
            preview_bar.append(control);
        }
        preview_bar.append(&live);
        let picture = gtk::Picture::new();
        picture.set_can_shrink(false);
        picture.set_halign(gtk::Align::Center);
        picture.set_valign(gtk::Align::Start);
        picture.set_margin_start(20);
        picture.set_margin_end(20);
        picture.set_margin_top(20);
        picture.set_margin_bottom(20);
        let preview_scroll = gtk::ScrolledWindow::builder()
            .child(&picture)
            .vexpand(true)
            .hexpand(true)
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("x-office-document-symbolic")
            .title("Document preview")
            .description("Open a LaTeX project to see its compiled page here.")
            .build();
        let paper = gtk::Stack::new();
        paper.add_named(&empty, Some("empty"));
        paper.add_named(&preview_scroll, Some("page"));
        paper.add_css_class("preview-canvas");
        let preview_panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        preview_panel.append(&preview_bar);
        preview_panel.append(&paper);
        let split = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&source_panel)
            .end_child(&preview_panel)
            .position(535)
            .resize_start_child(true)
            .resize_end_child(true)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .wide_handle(true)
            .hexpand(true)
            .vexpand(true)
            .build();
        let panes = gtk::Paned::builder()
            .orientation(gtk::Orientation::Horizontal)
            .start_child(&sidebar)
            .end_child(&split)
            .position(221)
            .resize_start_child(false)
            .resize_end_child(true)
            .shrink_start_child(false)
            .shrink_end_child(false)
            .wide_handle(true)
            .build();
        panes.set_vexpand(true);

        let status = label("Choose the top-level .tex file to begin", "dim-label");
        let position = label("", "dim-label");
        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        footer.add_css_class("status-bar");
        footer.append(&status);
        footer.append(&position);
        let diagnostic = gtk::Button::new();
        diagnostic.add_css_class("diagnostic");
        diagnostic.add_css_class("flat");
        diagnostic.set_visible(false);
        let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
        content.append(&header);
        content.append(&panes);
        content.append(&diagnostic);
        content.append(&footer);
        window.set_content(Some(&content));

        let (events, mut receiver) = mpsc::unbounded_channel();
        let editor = Rc::new(Self {
            window,
            sidebar,
            files,
            rows: RefCell::default(),
            project_title,
            source_title,
            source,
            source_font,
            settings: RefCell::new(settings),
            theme_action,
            find,
            save,
            export,
            refresh,
            live,
            page_title,
            page_box,
            page_input,
            page_total,
            previous,
            next,
            pager: Cell::new(None),
            browsing: Cell::new(false),
            picture,
            paper,
            empty,
            preview_scroll,
            fit,
            zoom_in,
            zoom_out,
            zoom: Cell::new(0.0),
            status,
            position,
            diagnostic,
            chooser: RefCell::default(),
            problem: RefCell::default(),
            workspace: RefCell::default(),
            generation: Cell::new(0),
            debounce: RefCell::default(),
            checkpoint: Cell::new(CheckpointStatus::Cold),
            recent_drafts: RefCell::default(),
            preview_task: RefCell::default(),
            exporting: Cell::new(false),
            closing: Cell::new(false),
            connection,
            excluded,
            runtime,
            events,
            _schemes: schemes.ok(),
        });
        editor.apply_source_settings(&editor.settings.borrow());
        editor.configure(app, &open, &menu, &sidebar_toggle);
        editor.preview_controls(false);
        if let Some(error) = settings_error {
            editor.settings_notice("Could not load preferences", &error);
        }
        let weak = Rc::downgrade(&editor);
        glib::MainContext::default().spawn_local(async move {
            while let Some(message) = receiver.recv().await {
                let Some(editor) = weak.upgrade() else {
                    break;
                };
                editor.handle(message);
            }
        });
        editor
    }

    fn configure(
        self: &Rc<Self>,
        app: &adw::Application,
        open: &gtk::Button,
        menu: &gtk::MenuButton,
        sidebar: &gtk::ToggleButton,
    ) {
        self.action(app, "open", &["<Primary>o"], Self::choose_project);
        self.action(app, "save", &["<Primary>s"], |editor| {
            editor.save_all();
        });
        self.action(app, "find", &["<Primary>f"], |editor| editor.find.open());
        self.action(app, "preview", &["<Primary>Return"], |editor| {
            editor.queue_preview(true, Duration::ZERO)
        });
        self.action(app, "export", &["<Primary><Shift>e"], Self::choose_export);
        self.action(
            app,
            "preferences",
            &["<Primary>comma"],
            Self::show_preferences,
        );
        self.action(app, "shortcuts", &["<Primary>question"], |editor| {
            preferences::show_shortcuts(&editor.window);
        });
        self.action(app, "about", &[], |editor| {
            preferences::show_about(&editor.window, editor.connection.profile.id());
        });
        self.action(
            app,
            "increase-font",
            &["<Primary>plus", "<Primary>equal"],
            |editor| {
                editor.change_settings(|settings| settings.font_size += 1);
            },
        );
        self.action(app, "decrease-font", &["<Primary>minus"], |editor| {
            editor.change_settings(|settings| settings.font_size -= 1);
        });
        self.action(app, "reset-font", &["<Primary>0"], |editor| {
            editor.change_settings(|settings| settings.font_size = Settings::default().font_size);
        });
        for (button, action) in [
            (open, "open"),
            (&self.save, "save"),
            (&self.refresh, "preview"),
            (&self.export, "export"),
        ] {
            button.set_action_name(Some(&format!("win.{action}")));
        }
        let themes = gio::Menu::new();
        for (theme, name) in Theme::CHOICES {
            themes.append(Some(name), Some(&format!("win.theme::{}", theme.name())));
        }
        let menu_items = gio::Menu::new();
        menu_items.append(Some("Preferences…"), Some("win.preferences"));
        menu_items.append_submenu(Some("Theme"), &themes);
        let help_items = gio::Menu::new();
        help_items.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
        help_items.append(Some("About Scrip"), Some("win.about"));
        menu_items.append_section(None, &help_items);
        menu.set_menu_model(Some(&menu_items));
        self.theme_action.connect_activate({
            let weak = Rc::downgrade(self);
            move |_, parameter| {
                if let Some(name) = parameter.and_then(glib::Variant::str)
                    && let Some(editor) = weak.upgrade()
                {
                    editor.change_settings(|settings| settings.theme = Theme::from_name(name));
                }
            }
        });
        self.window.add_action(&self.theme_action);
        adw::StyleManager::default().connect_dark_notify({
            let weak = Rc::downgrade(self);
            move |manager| {
                if let Some(editor) = weak.upgrade() {
                    editor.apply_theme(manager.is_dark());
                }
            }
        });
        self.settings.borrow().theme.apply();
        self.apply_theme(adw::StyleManager::default().is_dark());
        sidebar.connect_toggled({
            let panel = self.sidebar.clone();
            move |toggle| panel.set_visible(toggle.is_active())
        });
        self.files.view.connect_activate({
            let weak = Rc::downgrade(self);
            move |_, index| {
                if let Some(editor) = weak.upgrade()
                    && let Some(path) = editor.files.activate(index)
                {
                    editor.activate_document(&path, true);
                }
            }
        });
        for (button, step) in [(&self.previous, -1), (&self.next, 1)] {
            button.connect_clicked({
                let weak = Rc::downgrade(self);
                move |_| {
                    if let Some(editor) = weak.upgrade()
                        && let Some(pager) = editor.pager.get()
                    {
                        editor.browse(pager.page.saturating_add_signed(step));
                    }
                }
            });
        }
        self.page_input.connect_activate({
            let weak = Rc::downgrade(self);
            move |entry| {
                if let Some(editor) = weak.upgrade() {
                    if let Ok(page) = entry.text().parse() {
                        editor.browse(page);
                    } else {
                        editor.update_pager();
                    }
                }
            }
        });
        self.live.connect_toggled({
            let weak = Rc::downgrade(self);
            move |toggle| {
                if let Some(editor) = weak.upgrade() {
                    editor.change_settings(|settings| settings.live_preview = toggle.is_active());
                }
            }
        });
        for (button, change) in [
            (&self.zoom_in, 1.25),
            (&self.zoom_out, 0.8),
            (&self.fit, 0.0),
        ] {
            button.connect_clicked({
                let weak = Rc::downgrade(self);
                move |_| {
                    if let Some(editor) = weak.upgrade() {
                        let zoom = if editor.zoom.get() == 0.0 {
                            editor.fit_scale()
                        } else {
                            editor.zoom.get()
                        };
                        editor.zoom.set(if change == 0.0 {
                            0.0
                        } else {
                            (zoom * change).clamp(0.15, 3.0)
                        });
                        editor.resize_page();
                    }
                }
            });
        }
        self.preview_scroll.hadjustment().connect_page_size_notify({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(editor) = weak.upgrade()
                    && editor.zoom.get() == 0.0
                {
                    editor.resize_page();
                }
            }
        });
        self.diagnostic.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.jump_to_problem();
                }
            }
        });
        self.window.connect_close_request({
            let weak = Rc::downgrade(self);
            move |_| {
                let Some(editor) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if editor.closing.get() {
                    return glib::Propagation::Proceed;
                }
                if editor.exporting.get() {
                    editor
                        .status
                        .set_text("Wait for the PDF export to finish before closing");
                    return glib::Propagation::Stop;
                }
                if !editor.is_dirty() {
                    return glib::Propagation::Proceed;
                }
                editor.confirm_unsaved(|editor| {
                    editor.closing.set(true);
                    editor.window.close();
                });
                glib::Propagation::Stop
            }
        });
    }

    fn action(
        self: &Rc<Self>,
        app: &adw::Application,
        name: &str,
        keys: &[&str],
        callback: impl Fn(&Rc<Self>) + 'static,
    ) {
        let action = gio::SimpleAction::new(name, None);
        let weak = Rc::downgrade(self);
        action.connect_activate(move |_, _| {
            if let Some(editor) = weak.upgrade() {
                callback(&editor);
            }
        });
        self.window.add_action(&action);
        app.set_accels_for_action(&format!("win.{name}"), keys);
    }

    fn show_preferences(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        preferences::show(&self.window, &self.settings.borrow(), move |settings| {
            if let Some(editor) = weak.upgrade() {
                editor.set_settings(settings)?;
            }
            Ok(())
        });
    }

    fn change_settings(self: &Rc<Self>, change: impl FnOnce(&mut Settings)) {
        let mut settings = self.settings.borrow().clone();
        change(&mut settings);
        if let Err(error) = self.set_settings(settings) {
            self.settings_notice("Could not save preferences", &error);
        }
    }

    fn set_settings(self: &Rc<Self>, settings: Settings) -> io::Result<()> {
        let settings = settings.with_safe_values();
        if *self.settings.borrow() == settings {
            return Ok(());
        }
        let previous = self.settings.replace(settings.clone());
        self.apply_source_settings(&settings);
        if previous.theme != settings.theme {
            self.theme_action
                .set_state(&settings.theme.name().to_variant());
            settings.theme.apply();
        }
        if previous.live_preview != settings.live_preview {
            // The toolbar also writes preferences. Update the stored value before emitting its signal.
            self.live.set_active(settings.live_preview);
            if settings.live_preview {
                if self.pager.get().is_none() {
                    self.queue_preview(true, Duration::ZERO);
                } else {
                    self.status.set_text("Preview verified");
                }
            } else {
                if self.pager.get().is_none() {
                    self.invalidate_preview();
                }
                if self.workspace.borrow().project.is_some() {
                    self.status.set_text("Live preview paused");
                }
            }
        }
        settings.save()
    }

    fn apply_source_settings(&self, settings: &Settings) {
        self.source_font.load_from_data(&settings.source_font_css());
        self.source.set_show_line_numbers(settings.line_numbers);
        self.source
            .set_highlight_current_line(settings.highlight_current_line);
        self.source.set_wrap_mode(if settings.wrap_lines {
            gtk::WrapMode::WordChar
        } else {
            gtk::WrapMode::None
        });
        self.source.set_tab_width(settings.tab_width);
        self.source
            .set_insert_spaces_instead_of_tabs(settings.indent_with_spaces);
    }

    fn settings_notice(&self, message: &str, error: &io::Error) {
        self.status.set_text(&format!("{message}. {error}"));
    }

    pub fn present(&self) {
        self.window.present();
    }

    fn choose_project(self: &Rc<Self>) {
        if self.exporting.get() || self.chooser.borrow().is_some() {
            return;
        }
        let dialog = gtk::FileChooserNative::builder()
            .title("Open LaTeX project")
            .transient_for(&self.window)
            .modal(true)
            .action(gtk::FileChooserAction::Open)
            .accept_label("Open")
            .build();
        let tex = gtk::FileFilter::new();
        tex.set_name(Some("LaTeX source (.tex)"));
        tex.add_pattern("*.tex");
        dialog.add_filter(&tex);
        self.show_chooser(dialog, |editor, path| {
            editor.confirm_unsaved(move |editor| editor.open_project(&path));
        });
    }

    fn show_chooser(
        self: &Rc<Self>,
        dialog: gtk::FileChooserNative,
        selected: impl Fn(&Rc<Self>, PathBuf) + 'static,
    ) {
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            let path = (response == gtk::ResponseType::Accept)
                .then(|| dialog.file().and_then(|file| file.path()))
                .flatten();
            dialog.destroy();
            if let Some(editor) = weak.upgrade() {
                editor.chooser.borrow_mut().take();
                if let Some(path) = path {
                    selected(&editor, path);
                }
            }
        });
        *self.chooser.borrow_mut() = Some(dialog.clone());
        dialog.show();
    }

    fn confirm_unsaved(self: &Rc<Self>, proceed: impl FnOnce(&Rc<Self>) + 'static) {
        if !self.is_dirty() {
            proceed(self);
            return;
        }
        let dialog = gtk::MessageDialog::builder()
            .text("Save source changes?")
            .secondary_text("The project has unsaved files.")
            .transient_for(&self.window)
            .modal(true)
            .build();
        dialog.add_button("Cancel", gtk::ResponseType::Cancel);
        dialog
            .add_button("Discard", gtk::ResponseType::Reject)
            .add_css_class("destructive-action");
        dialog
            .add_button("Save all", gtk::ResponseType::Accept)
            .add_css_class("suggested-action");
        dialog.set_default_response(gtk::ResponseType::Accept);
        let weak = Rc::downgrade(self);
        let proceed = RefCell::new(Some(proceed));
        dialog.connect_response(move |dialog, response| {
            dialog.close();
            if let Some(editor) = weak.upgrade()
                && (response == gtk::ResponseType::Reject
                    || (response == gtk::ResponseType::Accept && editor.save_all()))
                && let Some(proceed) = proceed.borrow_mut().take()
            {
                proceed(&editor);
            }
        });
        dialog.present();
    }

    pub fn open_project(self: &Rc<Self>, path: &Path) {
        if self.live.is_active() && !first_preview::directory().is_dir() {
            self.connection.start();
        }
        let (project, files) = match Project::open(path, &self.excluded)
            .and_then(|project| Ok((project.files()?, project)))
        {
            Ok((files, project)) => (project, files),
            Err(error) => {
                self.report(error, None);
                return;
            }
        };
        let root = project.root.clone();
        let directory = project
            .directory
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let document = match Self::load_document(&project, &root) {
            Ok(document) => document,
            Err(error) => {
                self.report(error, None);
                return;
            }
        };
        self.project_title.set_text(&directory);
        self.project_title
            .set_tooltip_text(project.directory.to_str());
        self.connect_document(&document);
        self.invalidate_preview();
        *self.workspace.borrow_mut() = Workspace {
            project: Some(project),
            documents: BTreeMap::from([(root.clone(), document)]),
            ..Workspace::default()
        };
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.paper.set_visible_child_name("empty");
        self.page_title.set_text("Preview");
        self.preview_controls(false);
        self.diagnostic.set_visible(false);
        self.files.populate(&files);
        *self.rows.borrow_mut() = files;
        self.refresh.set_sensitive(true);
        self.export.set_sensitive(true);
        self.activate_document(&root, false);
        if self.live.is_active() {
            self.queue_preview(false, Duration::ZERO);
        } else {
            self.status.set_text("Live preview paused");
            self.empty
                .set_description(Some("Use Preview at cursor to render a page."));
        }
    }

    fn load_document(project: &Project, path: &str) -> Result<Document, String> {
        let location = project.directory.join(path);
        if !location.is_file() {
            return Err(format!("Source file unavailable. {path}"));
        }
        let file = gio::File::for_path(location);
        let (bytes, etag) = file
            .load_contents(gio::Cancellable::NONE)
            .map_err(|error| error.to_string())?;
        let text =
            std::str::from_utf8(&bytes).map_err(|_| format!("{path} is not valid UTF-8."))?;
        if text.contains('\0') {
            return Err(format!("{path} contains a NUL character."));
        }
        let buffer = sourceview::Buffer::new(None::<&gtk::TextTagTable>);
        let language = if path.ends_with(".bib") {
            "bibtex"
        } else {
            "latex"
        };
        let manager = sourceview::LanguageManager::default();
        buffer.set_language(manager.language(language).as_ref());
        buffer.set_highlight_syntax(true);
        buffer.set_text(text);
        buffer.set_enable_undo(true);
        buffer.place_cursor(&buffer.start_iter());
        buffer.set_modified(false);
        theme::style_buffer(&buffer, adw::StyleManager::default().is_dark());
        Ok(Document { buffer, etag })
    }

    fn activate_document(self: &Rc<Self>, path: &str, refresh: bool) {
        let changed_file = self.workspace.borrow().active.as_deref() != Some(path);
        if changed_file {
            self.checkpoint.set(CheckpointStatus::Cold);
            self.recent_drafts.borrow_mut().clear();
        }
        let buffer = {
            let mut workspace = self.workspace.borrow_mut();
            let Some(project) = &workspace.project else {
                return;
            };
            if !workspace.documents.contains_key(path) {
                let document = match Self::load_document(project, path) {
                    Ok(document) => document,
                    Err(error) => {
                        drop(workspace);
                        self.report(error, None);
                        return;
                    }
                };
                self.connect_document(&document);
                workspace.documents.insert(path.into(), document);
            }
            workspace.active = Some(path.into());
            workspace.documents[path].buffer.clone()
        };
        self.source.set_buffer(Some(&buffer));
        self.source.set_editable(true);
        self.files.select(path);
        self.source.grab_focus();
        self.update_source_status();
        self.update_position();
        if refresh && changed_file && path.ends_with(".tex") && self.live.is_active() {
            self.queue_preview(true, Duration::ZERO);
        }
    }

    fn connect_document(self: &Rc<Self>, document: &Document) {
        document.buffer.connect_changed({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(editor) = weak.upgrade() {
                    if editor.live.is_active() {
                        let debounce = match editor.checkpoint.get() {
                            #[cfg(feature = "texyon-preview")]
                            CheckpointStatus::Cold
                            | CheckpointStatus::Ready
                            | CheckpointStatus::Used
                                if editor.fast_preview_ready() =>
                            {
                                0
                            }
                            CheckpointStatus::Cold => 220,
                            CheckpointStatus::Ready | CheckpointStatus::Used => 10,
                            CheckpointStatus::Fast => 0,
                        };
                        editor.queue_preview(true, Duration::from_millis(debounce));
                    } else {
                        editor.invalidate_preview();
                    }
                }
            }
        });
        document.buffer.connect_modified_changed({
            let weak = Rc::downgrade(self);
            move |_| {
                let weak = weak.clone();
                glib::idle_add_local_once(move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.update_source_status();
                    }
                });
            }
        });
        document.buffer.connect_cursor_position_notify({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.update_position();
                }
            }
        });
    }

    fn is_dirty(&self) -> bool {
        self.workspace
            .borrow()
            .documents
            .values()
            .any(|doc| doc.buffer.is_modified())
    }

    #[cfg(feature = "texyon-preview")]
    fn fast_preview_ready(&self) -> bool {
        self.workspace.try_borrow().is_ok_and(|workspace| {
            let Some(project) = &workspace.project else {
                return false;
            };
            workspace
                .active
                .as_ref()
                .is_some_and(|chapter| self.connection.fast_ready(&project.scope, chapter))
        })
    }

    fn update_source_status(&self) {
        let workspace = self.workspace.borrow();
        if let Some(path) = &workspace.active {
            let changed = workspace.documents[path].buffer.is_modified();
            self.source_title
                .set_text(&format!("{path}{}", if changed { "  •" } else { "" }));
        }
        let dirty = workspace
            .documents
            .values()
            .any(|doc| doc.buffer.is_modified());
        self.save.set_sensitive(dirty);
    }

    fn update_position(&self) {
        let buffer = self.source.buffer();
        let at = buffer.iter_at_mark(&buffer.get_insert());
        self.position.set_text(&format!(
            "Ln {}   Col {}",
            at.line() + 1,
            at.line_offset() + 1
        ));
    }

    fn save_all(self: &Rc<Self>) -> bool {
        if !self.is_dirty() {
            return true;
        }
        let result = self.save_documents();
        self.update_source_status();
        match result {
            Ok(()) => {
                self.status.set_text("Saved");
                if self.live.is_active() && self.pager.get().is_none() {
                    self.queue_preview(true, Duration::ZERO);
                }
                true
            }
            Err(error) => {
                self.report(error, None);
                false
            }
        }
    }

    fn save_documents(&self) -> Result<(), String> {
        let mut workspace = self.workspace.borrow_mut();
        let Some(project) = &workspace.project else {
            return Ok(());
        };
        let directory = project.directory.clone();
        for (path, document) in &mut workspace.documents {
            if !document.buffer.is_modified() {
                continue;
            }
            let file = gio::File::for_path(directory.join(path));
            let text = source_text(&document.buffer);
            let etag = document
                .etag
                .as_deref()
                .ok_or_else(|| format!("Cannot verify the original version of {path}."))?;
            document.etag = file
                .replace_contents(
                    text.as_bytes(),
                    Some(etag),
                    false,
                    gio::FileCreateFlags::NONE,
                    gio::Cancellable::NONE,
                )
                .map_err(|error| format!("Could not save {path}. {error}"))?;
            document.buffer.set_modified(false);
        }
        Ok(())
    }

    fn invalidate_preview(&self) -> u64 {
        if let Some(timer) = self.debounce.borrow_mut().take() {
            timer.remove();
        }
        if let Some(task) = self.preview_task.borrow_mut().take() {
            task.abort();
        }
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.pager.set(None);
        self.browsing.set(false);
        self.update_pager();
        if self.picture.paintable().is_some() {
            self.page_title.set_text("Previous preview");
        }
        generation
    }

    fn queue_preview(self: &Rc<Self>, focused: bool, delay: Duration) {
        if self.workspace.borrow().project.is_none() {
            return;
        }
        let generation = self.invalidate_preview();
        self.diagnostic.set_visible(false);
        self.status.set_text("Updating preview…");
        self.empty
            .set_description(Some("Compiling the current source…"));
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(delay, move || {
            if let Some(editor) = weak.upgrade() {
                editor.debounce.borrow_mut().take();
                editor.start_preview(generation, focused);
            }
        });
        *self.debounce.borrow_mut() = Some(timer);
    }

    fn start_preview(&self, generation: u64, focused: bool) {
        let workspace = self.workspace.borrow();
        let Some(project) = workspace.project.clone() else {
            return;
        };
        let focus = workspace
            .active
            .as_ref()
            .filter(|path| focused && path.ends_with(".tex"))
            .and_then(|path| {
                let buffer = &workspace.documents[path].buffer;
                let at = buffer.iter_at_mark(&buffer.get_insert());
                if path == &project.root && at.line() == 0 {
                    return None;
                }
                Some(Anchor {
                    path: path.clone(),
                    line: (at.line() + 1) as u32,
                    column: (at.line_offset() + 1) as u32,
                })
            });
        let buffers: Vec<_> = workspace
            .documents
            .iter()
            .filter(|(_, doc)| doc.buffer.is_modified())
            .map(|(path, doc)| (path.clone(), source_text(&doc.buffer).as_bytes().to_vec()))
            .collect();
        let cache = (buffers.is_empty() && focus.is_none()).then(first_preview::directory);
        let show_saved = self.picture.paintable().is_none();
        let recent: Vec<_> = self
            .recent_drafts
            .borrow()
            .iter()
            .map(|saved| saved.identity.clone())
            .collect();
        let connection = self.connection.clone();
        let events = self.events.clone();
        *self.preview_task.borrow_mut() = Some(self.runtime.spawn(async move {
            let result = async {
                let profile = connection.profile.clone();
                let inputs = project.clone();
                let cache_from_disk = cache.as_ref().filter(|_| show_saved).cloned();
                let (snapshot, saved, draft, can_restore, focus) =
                    tokio::task::spawn_blocking(move || {
                        let snapshot = inputs.capture(&profile, buffers)?;
                        let saved = cache_from_disk
                            .as_deref()
                            .and_then(|directory| first_preview::load(directory, &snapshot));
                        let draft = focus.as_ref().map(|anchor| DraftIdentity {
                            snapshot: snapshot.manifest().snapshot_sha256,
                            focus: anchor.clone(),
                        });
                        let can_restore = draft
                            .as_ref()
                            .is_some_and(|identity| recent.contains(identity));
                        if saved.is_some() || can_restore {
                            snapshot.check_current_source()?;
                        }
                        Ok::<_, BuildError>((snapshot, saved, draft, can_restore, focus))
                    })
                    .await
                    .map_err(|error| (error.to_string(), None))?
                    .map_err(parse_error)?;
                let already_saved = saved.is_some();

                if let Some(png) = saved {
                    let (displayed, wait) = oneshot::channel();
                    if events
                        .send(EngineMessage::SavedPage(generation, png, displayed))
                        .is_ok()
                    {
                        let _ = wait.await;
                    }
                    if connection.socket.is_none() {
                        return Ok(());
                    }
                }
                let restored = if can_restore && let Some(identity) = &draft {
                    let (displayed, wait) = oneshot::channel();
                    events
                        .send(EngineMessage::RestoreDraft(
                            generation,
                            identity.clone(),
                            displayed,
                        ))
                        .is_ok()
                        && wait.await.unwrap_or(false)
                } else {
                    false
                };
                let local = if already_saved || restored {
                    None
                } else {
                    connection
                        .local_draft(&project.scope, &snapshot, focus.as_ref())
                        .await
                };
                let update = |page: PreviewPage, ready| {
                    if let Some(directory) = &cache
                        && page.quality == "verified"
                        && page.physical_page == Some(1)
                    {
                        let directory = directory.clone();
                        let png = page.png.clone();
                        let snapshot = snapshot.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = first_preview::save(&directory, &snapshot, &png);
                        });
                    }
                    let identity = page.checkpoint.then(|| draft.clone()).flatten();
                    let _ = events.send(EngineMessage::Page(generation, page, ready, identity));
                };
                let local_attempted = local.is_some();
                match local {
                    Some(Ok(page)) => {
                        let checkpoint = page.frame.checkpoint;
                        let _ =
                            events.send(EngineMessage::LocalDraft(generation, page, draft.clone()));
                        if checkpoint {
                            // A newer keystroke cancels this task. Give typing a
                            // short pause before starting full verification.
                            tokio::time::sleep(Duration::from_millis(150)).await;
                        }
                    }
                    Some(Err(error)) => {
                        let (message, location) = parse_error(error);
                        let _ = events
                            .send(EngineMessage::PreviewFailed(generation, message, location));
                    }
                    None => {}
                }
                let socket = connection
                    .ready()
                    .await
                    .map_err(|message| (message, None))?;
                if local_attempted || (restored || already_saved) && connection.is_hosted() {
                    client::watch_preview_after_draft(
                        socket,
                        &project.scope,
                        &snapshot,
                        focus.as_ref(),
                        update,
                    )
                    .await
                } else {
                    client::watch_preview_with_readiness(
                        socket,
                        &project.scope,
                        &snapshot,
                        focus.as_ref(),
                        true,
                        update,
                    )
                    .await
                }
                .map_err(parse_error)
            }
            .await;
            if let Err((message, location)) = result {
                let _ = events.send(EngineMessage::PreviewFailed(generation, message, location));
            }
        }));
    }

    fn choose_export(self: &Rc<Self>) {
        if self.exporting.get() || self.chooser.borrow().is_some() {
            return;
        }
        let Some(project) = self.workspace.borrow().project.clone() else {
            return;
        };
        let dialog = gtk::FileChooserNative::builder()
            .title("Export verified PDF")
            .transient_for(&self.window)
            .modal(true)
            .action(gtk::FileChooserAction::Save)
            .accept_label("Export")
            .build();
        let filename = Path::new(&project.root).with_extension("pdf");
        dialog.set_current_name(&filename.to_string_lossy());
        if let Some(parent) = project.directory.parent() {
            let _ = dialog.set_current_folder(Some(&gio::File::for_path(parent)));
        }
        self.show_chooser(dialog, |editor, path| editor.start_export(path));
    }

    fn start_export(&self, output: PathBuf) {
        let workspace = self.workspace.borrow();
        let Some(project) = workspace.project.clone() else {
            return;
        };
        let buffers = workspace
            .documents
            .iter()
            .filter(|(_, doc)| doc.buffer.is_modified())
            .map(|(path, doc)| (path.clone(), source_text(&doc.buffer).as_bytes().to_vec()))
            .collect();
        self.exporting.set(true);
        self.export.set_sensitive(false);
        self.status.set_text("Verifying PDF for export…");
        // The native save dialog confirms replacement before returning an existing file.
        let replace = output.is_file();
        let events = self.events.clone();
        let connection = self.connection.clone();
        self.runtime.spawn(async move {
            let result = async {
                let socket = connection.ready().await?;
                let profile = connection.profile.clone();
                let inputs = project.clone();
                let snapshot =
                    tokio::task::spawn_blocking(move || inputs.capture(&profile, buffers))
                        .await
                        .map_err(|error| error.to_string())?
                        .map_err(|error| error.message)?;
                client::export_pdf(
                    socket,
                    &format!("{}-pdf", project.scope),
                    &snapshot,
                    &output,
                    replace,
                )
                .await
                .map_err(|error| error.message)?;
                Ok(output)
            }
            .await;
            let _ = events.send(EngineMessage::ExportFinished(result));
        });
    }

    fn handle(&self, message: EngineMessage) {
        match message {
            EngineMessage::SavedPage(generation, png, displayed)
                if generation == self.generation.get() =>
            {
                if self.show_page(glib::Bytes::from_owned(png)).is_ok() {
                    self.page_title.set_text("Page 1");
                    self.status.set_text("Saved verified preview");
                }
                let _ = displayed.send(());
            }
            EngineMessage::RestoreDraft(generation, identity, displayed)
                if generation == self.generation.get() =>
            {
                let history = self.recent_drafts.borrow();
                if let Some(saved) = history.iter().find(|saved| saved.identity == identity) {
                    #[cfg(feature = "texyon-preview")]
                    if saved.status == CheckpointStatus::Fast {
                        self.present_fast_texture(&saved.texture);
                    } else {
                        self.present_texture(&saved.texture);
                    }
                    #[cfg(not(feature = "texyon-preview"))]
                    self.present_texture(&saved.texture);
                    self.show_chapter_draft(saved.page, saved.status);
                    let _ = displayed.send(true);
                } else {
                    let _ = displayed.send(false);
                }
            }
            EngineMessage::LocalDraft(generation, draft, identity)
                if generation == self.generation.get() =>
            {
                let LocalDraft {
                    frame: page,
                    title_page,
                } = draft;
                #[cfg(feature = "texyon-preview")]
                let fast = matches!(&page.image, HostedImage::Rgba { .. });
                #[cfg(not(feature = "texyon-preview"))]
                let fast = false;
                let shown = match page.image {
                    HostedImage::Png(png) => self.show_page(glib::Bytes::from_owned(png)),
                    HostedImage::Rgb {
                        pixels,
                        width,
                        height,
                    } => {
                        let bytes = glib::Bytes::from_owned(pixels);
                        let texture = gdk::MemoryTexture::new(
                            width as i32,
                            height as i32,
                            gdk::MemoryFormat::R8g8b8,
                            &bytes,
                            width as usize * 3,
                        );
                        self.present_texture(texture.upcast_ref());
                        Ok(())
                    }
                    #[cfg(feature = "texyon-preview")]
                    HostedImage::Rgba {
                        pixels,
                        width,
                        height,
                    } => {
                        let bytes = glib::Bytes::from_owned(pixels);
                        let texture = gdk::MemoryTexture::new(
                            width as i32,
                            height as i32,
                            gdk::MemoryFormat::R8g8b8a8,
                            &bytes,
                            width as usize * 4,
                        );
                        self.present_fast_texture(texture.upcast_ref());
                        Ok(())
                    }
                };
                match shown {
                    Ok(()) if page.chapter => {
                        let status = if fast {
                            CheckpointStatus::Fast
                        } else {
                            CheckpointStatus::Used
                        };
                        self.show_chapter_draft(page.local_page, status);
                        if let Some(identity) = identity {
                            self.remember_draft(identity, page.local_page, status);
                        }
                    }
                    Ok(()) => {
                        if title_page {
                            self.page_title.set_text("Title page");
                        } else {
                            self.page_title
                                .set_text(&format!("Page {}", page.local_page));
                        }
                        self.status.set_text("Checking the complete document…");
                    }
                    Err(error) => self.report(format!("Could not display preview. {error}"), None),
                }
            }
            EngineMessage::Page(generation, page, ready, identity)
                if generation == self.generation.get() =>
            {
                match self.show_page(glib::Bytes::from_owned(page.png)) {
                    Ok(()) => {
                        if let Some(identity) = identity {
                            self.remember_draft(identity, page.local_page, CheckpointStatus::Used);
                        } else if page.quality == "verified" {
                            self.recent_drafts.borrow_mut().clear();
                        }
                        if page.scope == "chapter_draft" {
                            self.checkpoint.set(match (page.checkpoint, ready) {
                                (true, _) => CheckpointStatus::Used,
                                (false, true) => CheckpointStatus::Ready,
                                (false, false) => CheckpointStatus::Cold,
                            });
                        }
                        if let (Some(index), Some(count)) = (page.physical_page, page.page_count)
                            && page.quality == "verified"
                        {
                            self.pager.set(Some(Pager {
                                revision: page.revision,
                                snapshot: page.snapshot,
                                page: index,
                                count,
                            }));
                            self.update_pager();
                        }
                        let text = match page.physical_page {
                            Some(_) if self.pager.get().is_some() => "Preview".into(),
                            Some(index) => format!("Page {index}"),
                            None if page.scope == "title_draft" => "Title page".into(),
                            None => format!("Chapter draft · page {}", page.local_page),
                        };
                        self.page_title.set_text(&text);
                        self.status.set_text(if page.source_miss {
                            "Preview verified · cursor has no mapped page"
                        } else if page.quality == "verified" {
                            "Preview verified"
                        } else if page.scope == "chapter_draft" {
                            "Chapter draft · checking the complete document"
                        } else {
                            "Checking the complete document…"
                        });
                    }
                    Err(error) => self.report(format!("Could not display preview. {error}"), None),
                }
            }
            EngineMessage::PreviewFailed(generation, message, location)
                if generation == self.generation.get() =>
            {
                if self.picture.paintable().is_some() {
                    self.page_title.set_text("Previous preview");
                }
                self.report(message, location);
                self.empty
                    .set_description(Some("See the build message below."));
            }
            EngineMessage::Browse(generation, page, result)
                if generation == self.generation.get() =>
            {
                self.browsing.set(false);
                match result.and_then(|png| self.show_page(png).map_err(|error| error.to_string()))
                {
                    Ok(()) => {
                        if let Some(pager) = self.pager.get() {
                            self.pager.set(Some(Pager { page, ..pager }));
                        }
                        self.preview_scroll.vadjustment().set_value(0.0);
                        self.status.set_text("Preview verified");
                    }
                    Err(error) => self.report(error, None),
                }
                self.update_pager();
            }
            EngineMessage::ExportFinished(result) => {
                self.exporting.set(false);
                self.export.set_sensitive(true);
                match result {
                    Ok(path) => {
                        self.status
                            .set_text(&format!("Exported {}", path.display()));
                        self.status.set_tooltip_text(path.to_str());
                    }
                    Err(error) => self.report(error, None),
                }
            }
            _ => {}
        }
    }

    fn show_chapter_draft(&self, page: usize, status: CheckpointStatus) {
        self.checkpoint.set(status);
        let label = if status == CheckpointStatus::Fast {
            "Fast chapter draft"
        } else {
            "Chapter draft"
        };
        self.page_title.set_text(&format!("{label} · page {page}"));
        self.status
            .set_text("Chapter draft · checking the complete document");
    }

    fn remember_draft(&self, identity: DraftIdentity, page: usize, status: CheckpointStatus) {
        let Some(texture) = self
            .picture
            .paintable()
            .map(|page| page.current_image())
            .and_downcast::<gdk::Texture>()
        else {
            return;
        };
        if i64::from(texture.width()) * i64::from(texture.height()) > 2_000_000 {
            return;
        }
        let mut history = self.recent_drafts.borrow_mut();
        history.retain(|saved| saved.identity != identity);
        if history.len() >= 3 {
            history.pop_front();
        }
        history.push_back(RecentDraft {
            identity,
            texture,
            page,
            status,
        });
    }

    fn show_page(&self, png: glib::Bytes) -> Result<(), glib::Error> {
        let texture = gdk::Texture::from_bytes(&png)?;
        self.present_texture(&texture);
        Ok(())
    }

    fn present_texture(&self, texture: &gdk::Texture) {
        self.present_paintable(texture.upcast_ref());
    }

    #[cfg(feature = "texyon-preview")]
    fn present_fast_texture(&self, texture: &gdk::Texture) {
        use crate::page_paintable::Page;
        if self
            .picture
            .paintable()
            .and_downcast::<Page>()
            .is_some_and(|page| page.update(texture))
        {
            return;
        }
        self.present_paintable(Page::new(texture).upcast_ref());
    }

    fn present_paintable(&self, page: &gdk::Paintable) {
        self.picture.set_paintable(Some(page));
        self.paper.set_visible_child_name("page");
        self.preview_controls(true);
        self.resize_page();
    }

    fn update_pager(&self) {
        self.page_box.set_visible(self.pager.get().is_some());
        if let Some(pager) = self.pager.get() {
            let ready = !self.browsing.get();
            self.page_input.set_text(&pager.page.to_string());
            self.page_total.set_text(&format!("/ {}", pager.count));
            self.previous.set_sensitive(ready && pager.page > 1);
            self.next.set_sensitive(ready && pager.page < pager.count);
            self.page_input.set_sensitive(ready);
        }
    }

    fn browse(&self, page: usize) {
        let Some(pager) = self.pager.get() else {
            return;
        };
        if self.browsing.get() || page == pager.page || !(1..=pager.count).contains(&page) {
            self.update_pager();
            return;
        }
        let Some(project) = self.workspace.borrow().project.clone() else {
            return;
        };
        self.browsing.set(true);
        self.update_pager();
        self.status.set_text("Rendering page…");
        self.diagnostic.set_visible(false);
        let generation = self.generation.get();
        let connection = self.connection.clone();
        let events = self.events.clone();
        self.runtime.spawn(async move {
            let result = async {
                let socket = connection.ready().await?;
                let bytes = client::verified_page(
                    socket,
                    &project.scope,
                    pager.revision,
                    pager.snapshot,
                    page,
                )
                .await
                .map_err(|error| error.message)?;
                Ok(glib::Bytes::from_owned(bytes))
            }
            .await;
            let _ = events.send(EngineMessage::Browse(generation, page, result));
        });
    }

    fn report(&self, message: String, location: Option<Location>) {
        let text = location.as_ref().map_or_else(
            || message.clone(),
            |location| {
                let path = &location.path;
                location.line.map_or_else(
                    || format!("{path}  {message}"),
                    |line| format!("{path}:{line}  {message}"),
                )
            },
        );
        self.diagnostic.set_label(&text);
        if let Some(label) = self.diagnostic.child().and_downcast::<gtk::Label>() {
            label.set_wrap(true);
            label.set_xalign(0.0);
        }
        self.diagnostic.set_tooltip_text(Some(&text));
        self.diagnostic.set_visible(true);
        *self.problem.borrow_mut() = location;
        self.status.set_text("Action needed");
    }

    fn jump_to_problem(self: &Rc<Self>) {
        let problem = self.problem.borrow();
        let Some(location) = problem.as_ref() else {
            return;
        };
        let Some(path) = self
            .rows
            .borrow()
            .iter()
            .find(|path| **path == location.path)
            .cloned()
        else {
            return;
        };
        self.activate_document(&path, false);
        let buffer = self.source.buffer();
        if let Some(mut iter) = location
            .line
            .and_then(|line| buffer.iter_at_line(line.saturating_sub(1) as i32))
        {
            buffer.place_cursor(&iter);
            self.source.scroll_to_iter(&mut iter, 0.1, true, 0.0, 0.3);
        }
    }

    fn preview_controls(&self, ready: bool) {
        for button in [&self.fit, &self.zoom_in, &self.zoom_out] {
            button.set_sensitive(ready);
        }
        self.refresh
            .set_sensitive(self.workspace.borrow().project.is_some());
    }

    fn fit_scale(&self) -> f64 {
        let width = self
            .picture
            .paintable()
            .map_or(800, |page| page.intrinsic_width())
            .max(1);
        let available = (self.preview_scroll.width() - 42).max(100);
        (f64::from(available) / f64::from(width)).min(1.0)
    }

    fn resize_page(&self) {
        let Some(page) = self.picture.paintable() else {
            return;
        };
        let scale = if self.zoom.get() == 0.0 {
            self.fit_scale()
        } else {
            self.zoom.get()
        };
        let width = (f64::from(page.intrinsic_width()) * scale).round() as i32;
        let height = (f64::from(page.intrinsic_height()) * scale).round() as i32;
        self.picture.set_can_shrink(true);
        self.picture.set_size_request(width, height);
    }

    fn apply_theme(&self, dark: bool) {
        self.window
            .remove_css_class(if dark { "light" } else { "dark" });
        self.window
            .add_css_class(if dark { "dark" } else { "light" });
        for document in self.workspace.borrow().documents.values() {
            theme::style_buffer(&document.buffer, dark);
        }
    }
}

impl Drop for Editor {
    fn drop(&mut self) {
        if let Some(timer) = self.debounce.get_mut().take() {
            timer.remove();
        }
        if let Some(task) = self.preview_task.get_mut().take() {
            task.abort();
        }
    }
}

fn label(text: &str, class: &str) -> gtk::Label {
    let label = gtk::Label::new(Some(text));
    label.add_css_class(class);
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label
}

fn bar(title: &gtk::Label) -> gtk::Box {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 5);
    bar.add_css_class("workspace-bar");
    bar.append(title);
    bar
}

fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    let button = gtk::Button::from_icon_name(icon);
    button.set_tooltip_text(Some(tooltip));
    button.add_css_class("flat");
    button
}

fn source_text(buffer: &sourceview::Buffer) -> glib::GString {
    buffer.text(&buffer.start_iter(), &buffer.end_iter(), true)
}

fn parse_error(error: BuildError) -> (String, Option<Location>) {
    (error.message, error.location)
}
