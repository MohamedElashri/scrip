use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use hlatex::model::{BuildError, ErrorCode, Location, Sha256Digest, Stage};
use hlatex::runner::Anchor;
use hlatex::service::client::{self, PreviewPage};
use hlatex::service::{HostedImage, PreviewPosition};

#[cfg(test)]
#[path = "editor_tests.rs"]
mod editor_tests;
#[path = "pdf_strip.rs"]
mod pdf_strip;
#[path = "preview_tools.rs"]
mod preview_tools;
#[path = "update_dialog.rs"]
mod update_dialog;
#[path = "workspace_actions.rs"]
mod workspace_actions;
#[path = "workspace_navigation.rs"]
mod workspace_navigation;
use pdf_strip::{Strip, Zoom};
use preview_tools::Marks;
use sourceview::prelude::*;
use tokio::sync::{mpsc, oneshot};

use crate::engine::{Connection, LocalDraft, Project, ProjectFiles};
use crate::files::Files;
use crate::find::Find;
use crate::first_preview;
use crate::navigation::RecentPdf;
use crate::preferences;
use crate::project_index::Index;
use crate::recovery::{Draft, Drafts, Pending, Recovery};
use crate::settings::Settings;
use crate::theme::{self, Theme};
use workspace_navigation::Navigation;

const TYPING_MIN_GAP: Duration = Duration::from_millis(25);
const TYPING_QUIET: Duration = Duration::from_millis(220);

struct Document {
    buffer: sourceview::Buffer,
    etag: Option<glib::GString>,
    base: Sha256Digest,
    conflicted: bool,
    _monitor: Option<gio::FileMonitor>,
}

enum SaveError {
    Changed(String),
    Write(String),
}

struct RecoveryUpdate {
    project: String,
    recovery: Arc<Recovery>,
    drafts: Drafts,
}

#[derive(Default)]
struct Workspace {
    project: Option<Project>,
    documents: BTreeMap<String, Document>,
    active: Option<String>,
}

enum EngineMessage {
    IndexScanned(u64, ProjectFiles, Index),
    Page(
        u64,
        PreviewScope,
        Sha256Digest,
        PreviewPage,
        Result<gdk::Texture, glib::Error>,
        bool,
        Option<DraftIdentity>,
        Option<Instant>,
    ),
    LocalDraft(u64, LocalDraft, Option<DraftIdentity>),
    SavedPage(u64, Vec<u8>, oneshot::Sender<()>),
    RestoreDraft(u64, DraftIdentity, oneshot::Sender<bool>),
    Browse(u64, u64, usize, Option<f64>, Result<glib::Bytes, String>),
    StripPage(u64, u64, usize, Result<glib::Bytes, String>),
    Jump(
        u64,
        u64,
        Pager,
        Option<(usize, f64)>,
        Result<Option<Location>, String>,
    ),
    PreviewFailed(u64, BuildError),
    Prewarm(u64, String, hlatex::snapshot::Snapshot, Anchor),
    CheckpointReady(u64, String),
    RecoveryFailed(String, String),
    ExportFinished(String, Result<PathBuf, BuildError>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CheckpointStatus {
    Cold,
    Ready,
    Used,
    Fast,
}

#[derive(Clone, Copy)]
enum PreviewTrigger {
    BufferEdit,
    Refresh { focused: bool, prewarm: bool },
}

#[derive(Clone, Copy)]
struct PreviewEdit {
    at: Instant,
    burst: bool,
    cold_typing: bool,
    buffer_edit: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalPreview {
    Missing,
    Draft,
    Resident,
}

struct PreviewTimer {
    source: glib::SourceId,
    buffer_edit: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ManualBuild {
    Current,
    NewerEdits,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PreviewScope {
    Primary,
    Secondary,
}

impl PreviewScope {
    fn alternate(self) -> Self {
        match self {
            Self::Primary => Self::Secondary,
            Self::Secondary => Self::Primary,
        }
    }

    fn project(self, project: &Project) -> Cow<'_, str> {
        match self {
            Self::Primary => Cow::Borrowed(&project.scope),
            Self::Secondary => Cow::Owned(format!("{}-build", project.scope)),
        }
    }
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pager {
    scope: PreviewScope,
    revision: i64,
    snapshot: Sha256Digest,
    page: usize,
    count: usize,
    draft: bool,
}

impl Pager {
    fn same_document(self, other: Self) -> bool {
        self.scope == other.scope
            && self.revision == other.revision
            && self.snapshot == other.snapshot
            && self.draft == other.draft
    }
}

pub struct Editor {
    window: adw::ApplicationWindow,
    sidebar: gtk::Box,
    sidebar_toggle: gtk::ToggleButton,
    files: Files,
    navigation: Navigation,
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
    preview_quality: gtk::Label,
    page_box: gtk::Box,
    page_input: gtk::Entry,
    page_total: gtk::Label,
    previous: gtk::Button,
    next: gtk::Button,
    pager: Cell<Option<Pager>>,
    browsing: Cell<bool>,
    source_lookup: Cell<u64>,
    source_lookup_pending: Cell<bool>,
    batch_edit: Cell<bool>,
    spell_timer: RefCell<Option<glib::SourceId>>,
    spell_serial: Cell<u64>,
    picture: gtk::Picture,
    last_verified: RefCell<Option<(usize, gdk::Paintable)>>,
    mark_layer: gtk::DrawingArea,
    marks: RefCell<Option<Marks>>,
    paper: gtk::Stack,
    strip: Strip,
    empty: adw::StatusPage,
    preview_scroll: gtk::ScrolledWindow,
    zoom_button: gtk::MenuButton,
    continuous_action: gio::SimpleAction,
    zoom_in: gtk::Button,
    zoom_out: gtk::Button,
    zoom: Cell<Zoom>,
    status: gtk::Label,
    position: gtk::Label,
    diagnostic: gtk::Button,
    chooser: RefCell<Option<gtk::FileChooserNative>>,
    problem: RefCell<Option<Location>>,
    last_build_error: RefCell<Option<Rc<BuildError>>>,
    workspace: RefCell<Workspace>,
    generation: Cell<u64>,
    manual_build: Cell<Option<ManualBuild>>,
    preview_scope: Cell<PreviewScope>,
    verified_source: Cell<Option<Sha256Digest>>,
    resume_pdf: Cell<Option<RecentPdf>>,
    preview_outdated: Cell<bool>,
    checkpoint: Cell<CheckpointStatus>,
    trace_previews: bool,
    pending_paint: Cell<Option<Instant>>,
    pending_source_paint: Cell<Option<Instant>>,
    pending_draft_paint: Cell<Option<Instant>>,
    pending_verified_edit: Cell<Option<Instant>>,
    recent_drafts: RefCell<VecDeque<RecentDraft>>,
    debounce: RefCell<Option<PreviewTimer>>,
    preview_edit: Cell<Option<PreviewEdit>>,
    recovery_timer: RefCell<Option<glib::SourceId>>,
    recovery: RefCell<Option<Arc<Recovery>>>,
    preview_task: RefCell<Option<tokio::task::JoinHandle<()>>>,
    prewarm_task: RefCell<Option<tokio::task::JoinHandle<()>>>,
    exporting: Cell<bool>,
    closing: Cell<bool>,
    about: OnceCell<Rc<update_dialog::Dialog>>,
    installing_update: Cell<bool>,
    restart_launcher: RefCell<Option<PathBuf>>,
    connection: Connection,
    project_engine: RefCell<Option<(Connection, crate::engine::HostedEngine)>>,
    project_options: RefCell<crate::project_options::Options>,
    project_build_error: RefCell<Option<String>>,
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
        let continuous_action = gio::SimpleAction::new_stateful(
            "continuous-pdf",
            None,
            &settings.continuous_pdf.to_variant(),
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
        let open = adw::SplitButton::builder()
            .label("Open project")
            .dropdown_tooltip("Open Recent Project")
            .build();
        let save = icon_button("document-save-symbolic", "Save all (Ctrl+S)");
        save.set_sensitive(false);
        let sidebar_toggle = gtk::ToggleButton::new();
        sidebar_toggle.set_icon_name("sidebar-show-symbolic");
        sidebar_toggle.set_active(true);
        sidebar_toggle.set_tooltip_text(Some("Show project sidebar"));
        sidebar_toggle.update_property(&[gtk::accessible::Property::Label("Show project sidebar")]);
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
        let navigation = Navigation::new(&files.view);
        open.set_menu_model(Some(&navigation.recent_menu));
        sidebar.append(&navigation.switcher);
        sidebar.append(&navigation.panel);

        let source_title = label("Source", "workspace-title");
        let source_bar = bar(&source_title);
        let source = sourceview::View::new();
        let completion = source.completion();
        completion.set_select_on_show(true);
        completion.add_provider(&crate::completion::Provider::new(navigation.index.clone()));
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
        page_input.update_property(&[gtk::accessible::Property::Label("Page number")]);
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
        let refresh = gtk::Button::with_label("Build");
        refresh.set_tooltip_text(Some("Build the PDF from the current source (Ctrl+Enter)"));
        let zoom_out = icon_button("zoom-out-symbolic", "Zoom out");
        let zoom_in = icon_button("zoom-in-symbolic", "Zoom in");
        let zoom_button = gtk::MenuButton::builder()
            .label("100%")
            .tooltip_text("PDF view options")
            .build();
        let view_menu = gio::Menu::new();
        view_menu.append(Some("Fit Width"), Some("win.pdf-fit-width"));
        view_menu.append(Some("Fit Page"), Some("win.pdf-fit-page"));
        view_menu.append(Some("Actual Size"), Some("win.pdf-actual-size"));
        let layout_menu = gio::Menu::new();
        layout_menu.append(Some("Continuous Scrolling"), Some("win.continuous-pdf"));
        view_menu.append_section(None, &layout_menu);
        zoom_button.set_menu_model(Some(&view_menu));
        preview_bar.append(&refresh);
        preview_bar.append(&zoom_out);
        preview_bar.append(&zoom_button);
        preview_bar.append(&zoom_in);
        preview_bar.append(&live);
        let preview_quality = gtk::Label::new(None);
        preview_quality.add_css_class("dim-label");
        preview_quality.set_xalign(0.0);
        preview_quality.set_margin_end(6);
        preview_bar.insert_child_after(&preview_quality, Some(&page_title));
        let picture = gtk::Picture::new();
        picture.set_can_shrink(false);
        picture.set_tooltip_text(Some("Ctrl+click a verified preview to jump to source"));
        let preview = gtk::Overlay::new();
        preview.set_child(Some(&picture));
        preview.set_halign(gtk::Align::Center);
        preview.set_valign(gtk::Align::Start);
        preview.set_margin_start(20);
        preview.set_margin_end(20);
        preview.set_margin_top(20);
        preview.set_margin_bottom(20);
        let mark_layer = gtk::DrawingArea::new();
        mark_layer.set_can_target(false);
        mark_layer.set_visible(false);
        preview.add_overlay(&mark_layer);
        let preview_scroll = gtk::ScrolledWindow::builder()
            .child(&preview)
            .focusable(true)
            .vexpand(true)
            .hexpand(true)
            .build();
        let empty = adw::StatusPage::builder()
            .icon_name("x-office-document-symbolic")
            .title("Document preview")
            .description("Open a LaTeX project to see its compiled page here.")
            .build();
        let paper = gtk::Stack::new();
        let strip = Strip::new();
        paper.add_named(&empty, Some("empty"));
        paper.add_named(&preview_scroll, Some("page"));
        paper.add_named(&strip.scroll, Some("document"));
        paper.set_hhomogeneous(false);
        paper.set_vhomogeneous(false);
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
            sidebar_toggle,
            files,
            navigation,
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
            preview_quality,
            page_box,
            page_input,
            page_total,
            previous,
            next,
            pager: Cell::new(None),
            browsing: Cell::new(false),
            source_lookup: Cell::new(0),
            source_lookup_pending: Cell::new(false),
            batch_edit: Cell::new(false),
            spell_timer: RefCell::default(),
            spell_serial: Cell::new(0),
            picture,
            last_verified: RefCell::default(),
            mark_layer,
            marks: RefCell::default(),
            paper,
            strip,
            empty,
            preview_scroll,
            zoom_button,
            continuous_action,
            zoom_in,
            zoom_out,
            zoom: Cell::new(Zoom::Width),
            status,
            position,
            diagnostic,
            chooser: RefCell::default(),
            problem: RefCell::default(),
            last_build_error: RefCell::default(),
            workspace: RefCell::default(),
            generation: Cell::new(0),
            manual_build: Cell::new(None),
            preview_scope: Cell::new(PreviewScope::Primary),
            verified_source: Cell::new(None),
            resume_pdf: Cell::new(None),
            preview_outdated: Cell::new(false),
            debounce: RefCell::default(),
            preview_edit: Cell::new(None),
            recovery_timer: RefCell::default(),
            recovery: RefCell::default(),
            checkpoint: Cell::new(CheckpointStatus::Cold),
            trace_previews: std::env::var_os("SCRIP_TRACE_PREVIEWS").is_some(),
            pending_paint: Cell::new(None),
            pending_source_paint: Cell::new(None),
            pending_draft_paint: Cell::new(None),
            pending_verified_edit: Cell::new(None),
            recent_drafts: RefCell::default(),
            preview_task: RefCell::default(),
            prewarm_task: RefCell::default(),
            exporting: Cell::new(false),
            closing: Cell::new(false),
            about: OnceCell::new(),
            installing_update: Cell::new(false),
            restart_launcher: RefCell::default(),
            connection,
            project_engine: RefCell::default(),
            project_options: RefCell::default(),
            project_build_error: RefCell::default(),
            excluded,
            runtime,
            events,
            _schemes: schemes.ok(),
        });
        editor.apply_source_settings(&editor.settings.borrow());
        editor.configure(app, &open, &menu);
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
        open: &adw::SplitButton,
        menu: &gtk::MenuButton,
    ) {
        self.action(app, "open", &["<Primary>o"], Self::choose_project);
        self.action(app, "open-folder", &[], Self::choose_project_folder);
        let recent = gio::SimpleAction::new("open-recent-project", Some(glib::VariantTy::STRING));
        let weak = Rc::downgrade(self);
        recent.connect_activate(move |_, parameter| {
            if let Some(editor) = weak.upgrade()
                && let Some(uri) = parameter.and_then(glib::Variant::str)
                && let Some(path) = gio::File::for_uri(uri).path()
            {
                editor.open_recent_project(path);
            }
        });
        self.window.add_action(&recent);
        self.action(
            app,
            "new-project",
            &["<Primary>n"],
            Self::choose_starter_folder,
        );
        self.action(app, "project-settings", &[], Self::show_project_settings);
        self.action(app, "new-file", &[], |editor| {
            editor.project_file_dialog(None, "")
        });
        self.action(app, "move-file", &["F2"], |editor| {
            let active = editor.workspace.borrow().active.clone();
            if let Some(path) = active {
                editor.project_file_dialog(Some(path), "");
            }
        });
        self.action(app, "document-spelling", &[], Self::document_spelling);
        self.action(app, "quick-open", &["<Primary>p"], Self::quick_open);
        self.action(app, "find-pdf", &["<Primary><Shift>f"], Self::show_pdf_find);
        self.action(app, "pdf-fit-width", &[], |editor| {
            editor.change_zoom(Zoom::Width)
        });
        self.action(app, "pdf-fit-page", &[], |editor| {
            editor.change_zoom(Zoom::Page)
        });
        self.action(app, "pdf-actual-size", &[], |editor| {
            editor.change_zoom(Zoom::Scale(1.0))
        });
        self.continuous_action.connect_activate({
            let weak = Rc::downgrade(self);
            move |_, _| {
                if let Some(editor) = weak.upgrade() {
                    editor.change_settings(|settings| {
                        settings.continuous_pdf = !settings.continuous_pdf
                    });
                }
            }
        });
        self.window.add_action(&self.continuous_action);
        self.action(app, "problems", &["<Primary><Shift>m"], Self::show_problems);
        self.action(app, "open-verified-pdf", &[], Self::open_verified_in_viewer);
        self.action(app, "complete-key", &["<Primary>space"], |editor| {
            editor.show_completion()
        });
        self.action(app, "goto-definition", &["F12"], Self::goto_definition);
        self.action(app, "save", &["<Primary>s"], |editor| {
            editor.save_all();
        });
        self.action(app, "compare-disk", &["<Primary><Shift>r"], |editor| {
            let active = editor.workspace.borrow().active.clone();
            if let Some(path) = active {
                editor.compare_with_disk(&path);
            }
        });
        self.action(app, "find", &["<Primary>f"], |editor| editor.find.open());
        self.action(
            app,
            "find-project",
            &["<Primary><Alt>f"],
            Self::find_in_project,
        );
        self.action(app, "preview", &["<Primary>Return"], Self::manual_preview);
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
            editor
                .about
                .get_or_init(|| update_dialog::Dialog::new(editor))
                .present();
        });
        self.action(app, "build-diagnostics", &[], |editor| {
            crate::diagnostics::present(
                &editor.window,
                &editor.active_connection(),
                &editor.runtime,
                editor.last_build_error.borrow().clone(),
            );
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
        open.set_action_name(Some("win.open"));
        for (button, action) in [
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
        menu_items.append(Some("New Project…"), Some("win.new-project"));
        menu_items.append(Some("Open Project Folder…"), Some("win.open-folder"));
        menu_items.append_submenu(Some("Open Recent Project"), &self.navigation.recent_menu);
        menu_items.append(Some("Project Settings…"), Some("win.project-settings"));
        menu_items.append(Some("New Source File…"), Some("win.new-file"));
        menu_items.append(Some("Document Spelling…"), Some("win.document-spelling"));
        menu_items.append(Some("Quick Open…"), Some("win.quick-open"));
        menu_items.append(Some("Find in Project…"), Some("win.find-project"));
        menu_items.append(Some("Find in PDF…"), Some("win.find-pdf"));
        menu_items.append(
            Some("Open Verified PDF in Viewer"),
            Some("win.open-verified-pdf"),
        );
        menu_items.append(Some("Show Problems"), Some("win.problems"));
        menu_items.append(Some("Compare with disk…"), Some("win.compare-disk"));
        menu_items.append(Some("Preferences…"), Some("win.preferences"));
        menu_items.append_submenu(Some("Theme"), &themes);
        let help_items = gio::Menu::new();
        help_items.append(Some("Keyboard Shortcuts"), Some("win.shortcuts"));
        help_items.append(Some("Build Diagnostics…"), Some("win.build-diagnostics"));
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
        self.configure_navigation();
        self.configure_file_menu();
        self.configure_preview_tools();
        self.configure_strip();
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
        self.sidebar_toggle.connect_toggled({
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
                if let Some(editor) = weak.upgrade()
                    && let Some(pager) = editor.pager.get()
                {
                    if let Some(page) = entry
                        .text()
                        .parse()
                        .ok()
                        .filter(|page| (1..=pager.count).contains(page))
                    {
                        if editor.strip_visible() {
                            editor.strip.scroll.grab_focus();
                        } else {
                            editor.preview_scroll.grab_focus();
                        }
                        editor.browse(page);
                    } else {
                        entry.set_text(&pager.page.to_string());
                        entry.select_region(0, -1);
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
        for (button, change) in [(&self.zoom_in, 1.25), (&self.zoom_out, 0.8)] {
            button.connect_clicked({
                let weak = Rc::downgrade(self);
                move |_| {
                    if let Some(editor) = weak.upgrade() {
                        editor.step_zoom(change);
                    }
                }
            });
        }
        for adjustment in [
            self.preview_scroll.hadjustment(),
            self.preview_scroll.vadjustment(),
        ] {
            let weak = Rc::downgrade(self);
            adjustment.connect_page_size_notify(move |_| {
                if let Some(editor) = weak.upgrade().filter(|editor| !editor.strip_visible()) {
                    editor.resize_page();
                }
            });
        }
        self.configure_pdf_input();
        self.diagnostic.connect_clicked({
            let weak = Rc::downgrade(self);
            move |_| {
                if let Some(editor) = weak.upgrade() {
                    editor.jump_to_problem();
                }
            }
        });
        let locate = gtk::GestureClick::new();
        locate.set_button(gdk::BUTTON_PRIMARY);
        locate.connect_released({
            let weak = Rc::downgrade(self);
            move |gesture, _, x, y| {
                if gesture
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK)
                    && let Some(editor) = weak.upgrade()
                {
                    editor.locate_source(x, y);
                }
            }
        });
        self.picture.add_controller(locate);
        if self.trace_previews {
            let weak = Rc::downgrade(self);
            self.window.connect_map(move |window| {
                if let Some(clock) = window.frame_clock() {
                    let weak = weak.clone();
                    clock.connect_after_paint(move |_| {
                        if let Some(editor) = weak.upgrade() {
                            if let Some(started) = editor.pending_paint.take() {
                                trace_interval(true, "gtk.paint", started);
                            }
                            if let Some(edited) = editor.pending_source_paint.take() {
                                trace_interval(true, "gtk.source_edit_paint", edited);
                            }
                            if let Some(edited) = editor.pending_draft_paint.take() {
                                trace_interval(true, "gtk.draft_edit_paint", edited);
                            }
                            if let Some(edited) = editor.pending_verified_edit.take() {
                                trace_interval(true, "gtk.verified_edit_paint", edited);
                            }
                        }
                    });
                }
            });
        }
        self.window.connect_close_request({
            let weak = Rc::downgrade(self);
            move |_| {
                let Some(editor) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                if editor.closing.get() {
                    return glib::Propagation::Proceed;
                }
                if editor.installing_update.get() {
                    editor
                        .status
                        .set_text("Wait for the Scrip update to finish before closing");
                    return glib::Propagation::Stop;
                }
                if editor.exporting.get() {
                    editor
                        .status
                        .set_text("Wait for the PDF export to finish before closing");
                    return glib::Propagation::Stop;
                }
                if !editor.is_dirty() {
                    editor.remember_position();
                    return glib::Propagation::Proceed;
                }
                editor.confirm_unsaved(|editor| {
                    editor.remember_position();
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
            if self.manual_build.get().is_none() && self.workspace.borrow().project.is_some() {
                if settings.live_preview {
                    if self.preview_outdated.get() || self.pager.get().is_none() {
                        self.queue_preview(true, Duration::ZERO);
                    } else {
                        self.status.set_text("Preview verified");
                    }
                } else {
                    if self.pager.get().is_none() {
                        self.invalidate_preview();
                    }
                    self.status
                        .set_text("Live preview paused · Build when ready");
                }
            }
        }
        if previous.continuous_pdf != settings.continuous_pdf {
            self.continuous_action
                .set_state(&settings.continuous_pdf.to_variant());
            self.switch_pdf_layout(settings.continuous_pdf);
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
        self.confirm_unsaved_from(&self.window, proceed);
    }

    fn confirm_unsaved_from(
        self: &Rc<Self>,
        parent: &impl IsA<gtk::Window>,
        proceed: impl FnOnce(&Rc<Self>) + 'static,
    ) {
        if !self.is_dirty() {
            proceed(self);
            return;
        }
        let dialog = gtk::MessageDialog::builder()
            .text("Save source changes?")
            .secondary_text("The project has unsaved files.")
            .transient_for(parent)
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

    pub fn take_restart(&self) -> Option<(PathBuf, Option<PathBuf>)> {
        let launcher = self.restart_launcher.take()?;
        let project = self
            .workspace
            .borrow()
            .project
            .as_ref()
            .map(|project| project.directory.join(&project.root));
        Some((launcher, project))
    }

    pub fn open_project(self: &Rc<Self>, path: &Path) {
        if path.is_dir() {
            self.open_project_folder(path);
            return;
        }
        let scan = Instant::now();
        let (project, files) = match Project::open(path, &self.excluded)
            .and_then(|project| Ok((project.files()?, project)))
        {
            Ok((files, project)) => (project, files),
            Err(error) => {
                self.report(error, None);
                return;
            }
        };
        trace_interval(self.trace_previews, "project.scan", scan);
        let root = project.root.clone();
        let directory = project
            .directory
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let mut document = match Self::load_document(&project, &root) {
            Ok(document) => document,
            Err(error) => {
                self.report(error, None);
                return;
            }
        };
        let root_path = project.directory.join(&root);
        let (mut options, settings_error) =
            match crate::project_options::Options::load(&project.directory) {
                Ok(options) => (options, None),
                Err(error) => (
                    crate::project_options::Options::default(),
                    Some(format!("Could not read project settings. {error}")),
                ),
            };
        let (engine, build_error) = match self.connection.for_project(&options) {
            Ok(engine) => (engine, None),
            Err(error) => (None, Some(error)),
        };
        self.remember_position();
        let recent = self.navigation.recent(&root_path);
        let position = recent.as_ref().map(|recent| recent.location());
        let resume_pdf = recent.and_then(|recent| recent.pdf);
        self.project_title.set_text(&directory);
        self.project_title
            .set_tooltip_text(project.directory.to_str());
        self.connect_document(&project, &root, &mut document);
        self.invalidate_preview();
        self.finish_manual_build();
        self.preview_outdated.set(false);
        self.preview_scope
            .set(if resume_pdf.is_some_and(|pdf| pdf.secondary) {
                PreviewScope::Secondary
            } else {
                PreviewScope::Primary
            });
        self.resume_pdf.set(resume_pdf);
        self.verified_source.set(None);
        self.project_build_error.replace(build_error);
        let old_engine = self.project_engine.replace(engine);
        if let Some(old_engine) = old_engine {
            self.runtime.spawn_blocking(move || drop(old_engine));
        }
        let connection = self.active_connection();
        let persist_options = options.root.as_deref() != Some(&root) || options.profile.is_none();
        options.root = Some(root.clone());
        if options.profile.is_none() {
            options.profile = Some(connection.profile.id().into());
        }
        self.project_options.replace(options.clone());
        if persist_options && settings_error.is_none() {
            let _ = options.save(&project.directory);
        }
        if self.live.is_active() && self.project_build_error.borrow().is_none() {
            connection.start();
        }
        if let Some(timer) = self.recovery_timer.borrow_mut().take() {
            timer.remove();
        }
        self.recovery.borrow_mut().take();
        *self.workspace.borrow_mut() = Workspace {
            project: Some(project.clone()),
            documents: BTreeMap::from([(root.clone(), document)]),
            ..Workspace::default()
        };
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.strip.reset();
        self.last_verified.take();
        self.preview_quality.set_text("");
        self.navigation.problems.clear();
        self.paper.set_visible_child_name("empty");
        self.page_title.set_text("Preview");
        self.preview_controls(false);
        self.diagnostic.set_visible(false);
        self.last_build_error.take();
        self.files.populate(&files.sources);
        self.rows.replace(files.sources.clone());
        self.refresh.set_sensitive(true);
        self.export.set_sensitive(true);
        self.activate_document(&root, false);
        if let Some(position) = &position {
            self.jump_to_location(position);
        }
        self.remember_position();
        self.start_project_index(project, files);
        if self.live.is_active() {
            self.queue_preview_with_prewarm(false, Duration::ZERO, true);
        } else {
            self.status
                .set_text("Live preview paused · Build when ready");
            self.empty
                .set_description(Some("Click Build or press Ctrl+Enter to create the PDF."));
        }
        self.offer_recovery();
        if let Some(error) = settings_error {
            self.report(error, None);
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
        Ok(Document {
            buffer,
            etag,
            base: Sha256Digest::of(&bytes),
            conflicted: false,
            _monitor: None,
        })
    }

    fn activate_document(self: &Rc<Self>, path: &str, refresh: bool) {
        let changed_file = self.workspace.borrow().active.as_deref() != Some(path);
        if changed_file {
            self.cancel_prewarm();
            self.checkpoint.set(CheckpointStatus::Cold);
            self.recent_drafts.borrow_mut().clear();
        }
        let (buffer, conflict) = {
            let mut workspace = self.workspace.borrow_mut();
            let Some(project) = &workspace.project else {
                return;
            };
            if !workspace.documents.contains_key(path) {
                let mut document = match Self::load_document(project, path) {
                    Ok(document) => document,
                    Err(error) => {
                        drop(workspace);
                        self.report(error, None);
                        return;
                    }
                };
                self.connect_document(project, path, &mut document);
                workspace.documents.insert(path.into(), document);
            }
            workspace.active = Some(path.into());
            let document = &workspace.documents[path];
            (document.buffer.clone(), document.conflicted)
        };
        self.source.set_buffer(Some(&buffer));
        self.source.set_editable(true);
        self.files.select(path);
        self.source.grab_focus();
        self.update_source_status();
        self.update_position();
        self.schedule_position();
        self.schedule_spelling();
        if conflict {
            self.note_source_conflict();
        } else if refresh && changed_file && path.ends_with(".tex") && self.live.is_active() {
            self.queue_preview_with_prewarm(true, Duration::ZERO, true);
        }
    }

    fn connect_document(self: &Rc<Self>, project: &Project, path: &str, document: &mut Document) {
        let file = gio::File::for_path(project.directory.join(path));
        if let Ok(monitor) =
            file.monitor_file(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
        {
            let weak = Rc::downgrade(self);
            let scope = project.scope.clone();
            let path = path.to_owned();
            monitor.connect_changed(move |_, _, _, event| {
                if matches!(
                    event,
                    gio::FileMonitorEvent::ChangesDoneHint
                        | gio::FileMonitorEvent::Deleted
                        | gio::FileMonitorEvent::Created
                        | gio::FileMonitorEvent::Renamed
                        | gio::FileMonitorEvent::MovedIn
                        | gio::FileMonitorEvent::MovedOut
                ) && let Some(editor) = weak.upgrade()
                {
                    editor.source_changed_on_disk(&scope, &path, &file);
                }
            });
            document._monitor = Some(monitor);
        }
        document.buffer.connect_changed({
            let weak = Rc::downgrade(self);
            let path = path.to_owned();
            move |buffer| {
                if let Some(editor) = weak.upgrade() {
                    if editor.trace_previews
                        && buffer.upcast_ref::<gtk::TextBuffer>() == &editor.source.buffer()
                    {
                        editor.pending_source_paint.set(Some(Instant::now()));
                    }
                    editor.queue_index_update(&path);
                    if editor.batch_edit.get() {
                        return;
                    }
                    editor.schedule_spelling();
                    editor.schedule_recovery();
                    let debounce = match editor.checkpoint.get() {
                        #[cfg(feature = "texyon-preview")]
                        CheckpointStatus::Cold
                        | CheckpointStatus::Ready
                        | CheckpointStatus::Used
                            if editor.fast_preview_ready() =>
                        {
                            0
                        }
                        CheckpointStatus::Cold
                            if editor.active_connection().can_prepare_resident_preview() =>
                        {
                            50
                        }
                        CheckpointStatus::Cold => 100,
                        CheckpointStatus::Ready | CheckpointStatus::Used => 10,
                        CheckpointStatus::Fast => 0,
                    };
                    editor.schedule_source_preview(
                        Duration::from_millis(debounce),
                        PreviewTrigger::BufferEdit,
                    );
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
                    editor.schedule_position();
                }
            }
        });
    }

    fn source_changed_on_disk(self: &Rc<Self>, scope: &str, path: &str, file: &gio::File) {
        let mut workspace = self.workspace.borrow_mut();
        let Some(project) = workspace
            .project
            .clone()
            .filter(|project| project.scope == scope)
        else {
            return;
        };
        let active = workspace.active.as_deref() == Some(path);
        let Some(document) = workspace.documents.get_mut(path) else {
            return;
        };
        let current_etag = file
            .query_info(
                "etag::value",
                gio::FileQueryInfoFlags::NONE,
                gio::Cancellable::NONE,
            )
            .ok()
            .and_then(|info| info.etag());
        if current_etag.is_some() && document.etag == current_etag && !document.conflicted {
            return;
        }
        if !document.buffer.is_modified()
            && let Ok(mut updated) = Self::load_document(&project, path)
        {
            let old = &document.buffer;
            let cursor = old.iter_at_mark(&old.get_insert()).offset();
            let selection = old.iter_at_mark(&old.selection_bound()).offset();
            let at = |offset: i32| {
                updated
                    .buffer
                    .iter_at_offset(offset.min(updated.buffer.char_count()))
            };
            updated.buffer.select_range(&at(cursor), &at(selection));
            self.connect_document(&project, path, &mut updated);
            *document = updated;
            let buffer = document.buffer.clone();
            drop(workspace);
            if active {
                self.source.set_buffer(Some(&buffer));
                self.update_source_status();
                self.update_position();
                self.schedule_spelling();
            }
            self.queue_index_update(path);
            self.source_preview_changed(Duration::ZERO);
            return;
        }
        document.conflicted = true;
        if active {
            drop(workspace);
            self.note_source_conflict();
        }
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
            workspace.active.as_ref().is_some_and(|chapter| {
                self.active_connection()
                    .fast_ready(&self.preview_scope.get().project(project), chapter)
            })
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
        let recovery = self.write_recovery();
        self.update_source_status();
        match result {
            Ok(()) => {
                if self.manual_build.get().is_some() || self.preview_outdated.get() {
                    self.source_preview_changed(Duration::ZERO);
                } else {
                    self.status.set_text("Saved");
                }
                if let Err(error) = recovery {
                    self.report(format!("Could not update recovery drafts. {error}"), None);
                }
                true
            }
            Err(SaveError::Changed(path)) => {
                self.compare_with_disk(&path);
                false
            }
            Err(SaveError::Write(error)) => {
                self.report(error, None);
                false
            }
        }
    }

    fn schedule_recovery(self: &Rc<Self>) {
        if self.recovery_timer.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        let timer = glib::timeout_add_local_once(Duration::from_millis(400), move || {
            if let Some(editor) = weak.upgrade() {
                editor.recovery_timer.borrow_mut().take();
                editor.queue_recovery_write();
            }
        });
        *self.recovery_timer.borrow_mut() = Some(timer);
    }

    fn recovery_write(&self) -> io::Result<Option<RecoveryUpdate>> {
        let workspace = self.workspace.borrow();
        let Some(project) = &workspace.project else {
            return Ok(None);
        };
        let drafts: BTreeMap<_, _> = workspace
            .documents
            .iter()
            .filter(|(_, document)| document.buffer.is_modified())
            .map(|(path, document)| {
                (
                    path.clone(),
                    Draft {
                        base: document.base,
                        text: source_text(&document.buffer).to_string(),
                    },
                )
            })
            .collect();
        let mut recovery = self.recovery.borrow_mut();
        if drafts.is_empty() {
            recovery.take();
            return Ok(None);
        }
        if recovery.is_none() {
            *recovery = Some(Arc::new(Recovery::new(&project.scope)?));
        }
        Ok(Some(RecoveryUpdate {
            project: project.scope.clone(),
            recovery: recovery.as_ref().unwrap().clone(),
            drafts,
        }))
    }

    fn queue_recovery_write(&self) {
        match self.recovery_write() {
            Ok(Some(RecoveryUpdate {
                project,
                recovery,
                drafts,
            })) => {
                let sequence = recovery.reserve_write();
                let events = self.events.clone();
                self.runtime.spawn_blocking(move || {
                    if let Err(error) = recovery.write(&drafts, sequence) {
                        let _ =
                            events.send(EngineMessage::RecoveryFailed(project, error.to_string()));
                    }
                });
            }
            Ok(None) => {}
            Err(error) => {
                self.status.set_text("Could not save recovery drafts");
                self.status.set_tooltip_text(Some(&error.to_string()));
            }
        }
    }

    fn write_recovery(&self) -> io::Result<()> {
        if let Some(RecoveryUpdate {
            recovery, drafts, ..
        }) = self.recovery_write()?
        {
            recovery.write(&drafts, recovery.reserve_write())?;
        }
        Ok(())
    }

    fn offer_recovery(self: &Rc<Self>) {
        let pending = {
            let workspace = self.workspace.borrow();
            let Some(project) = &workspace.project else {
                return;
            };
            Pending::latest(&project.scope)
        };
        let pending = match pending {
            Ok(Some(pending)) => pending,
            Ok(None) => return,
            Err(error) => {
                self.report(format!("Could not read recovery drafts. {error}"), None);
                return;
            }
        };
        let dialog = gtk::MessageDialog::builder()
            .transient_for(&self.window)
            .modal(true)
            .text("Restore unsaved changes?")
            .secondary_text(format!(
                "Scrip found recovery drafts for {} project file(s).",
                pending.drafts.len()
            ))
            .build();
        dialog.add_button("Later", gtk::ResponseType::Cancel);
        dialog
            .add_button("Discard drafts", gtk::ResponseType::Reject)
            .add_css_class("destructive-action");
        dialog
            .add_button("Restore", gtk::ResponseType::Accept)
            .add_css_class("suggested-action");
        dialog.set_default_response(gtk::ResponseType::Accept);
        let pending = RefCell::new(Some(pending));
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            dialog.close();
            let (Some(editor), Some(pending)) = (weak.upgrade(), pending.borrow_mut().take())
            else {
                return;
            };
            let result = match response {
                gtk::ResponseType::Accept => editor.restore_drafts(pending),
                gtk::ResponseType::Reject => pending.discard(),
                _ => return,
            };
            if let Err(error) = result {
                editor.report(format!("Could not finish recovery. {error}"), None);
            }
        });
        dialog.present();
    }

    fn restore_drafts(self: &Rc<Self>, pending: Pending) -> io::Result<()> {
        let documents = {
            let workspace = self.workspace.borrow();
            let project = workspace
                .project
                .as_ref()
                .ok_or_else(|| io::Error::other("project closed"))?;
            let rows = self.rows.borrow();
            let mut documents = Vec::new();
            for (path, draft) in &pending.drafts {
                if !rows.contains(path) {
                    return Err(io::Error::other(format!(
                        "{path} is no longer in the project"
                    )));
                }
                let mut document = Self::load_document(project, path).map_err(io::Error::other)?;
                document.conflicted = document.base != draft.base;
                document.base = draft.base;
                document.buffer.set_text(&draft.text);
                document.buffer.set_modified(true);
                self.connect_document(project, path, &mut document);
                documents.push((path.clone(), document));
            }
            documents
        };
        let active = documents.first().map(|(path, _)| path.clone());
        self.workspace.borrow_mut().documents.extend(documents);
        if let Some(active) = active {
            self.activate_document(&active, false);
        }
        self.write_recovery()?;
        pending.discard()?;
        self.source_preview_changed(Duration::ZERO);
        Ok(())
    }

    fn compare_with_disk(self: &Rc<Self>, path: &str) {
        let (current, disk) = {
            let workspace = self.workspace.borrow();
            let (Some(project), Some(current)) =
                (&workspace.project, workspace.documents.get(path))
            else {
                return;
            };
            (current.buffer.clone(), Self::load_document(project, path))
        };
        let disk = match disk {
            Ok(disk) => disk,
            Err(error) => {
                self.report(error, None);
                return;
            }
        };
        let dialog = gtk::Dialog::builder()
            .title(format!("Compare {path}"))
            .transient_for(&self.window)
            .modal(true)
            .default_width(900)
            .default_height(440)
            .build();
        let columns = gtk::Box::new(gtk::Orientation::Horizontal, 12);
        columns.set_margin_start(12);
        columns.set_margin_end(12);
        for (title, buffer) in [("In the editor", &current), ("On disk", &disk.buffer)] {
            let panel = gtk::Box::new(gtk::Orientation::Vertical, 6);
            panel.append(&gtk::Label::new(Some(title)));
            let view = sourceview::View::with_buffer(buffer);
            view.set_editable(false);
            view.set_monospace(true);
            panel.append(
                &gtk::ScrolledWindow::builder()
                    .child(&view)
                    .vexpand(true)
                    .hexpand(true)
                    .build(),
            );
            columns.append(&panel);
        }
        dialog.content_area().append(&columns);
        dialog.add_button("Keep editing", gtk::ResponseType::Cancel);
        dialog
            .add_button("Reload disk version", gtk::ResponseType::Accept)
            .add_css_class("destructive-action");
        dialog.set_default_response(gtk::ResponseType::Cancel);
        let path = path.to_owned();
        let document = RefCell::new(Some(disk));
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            dialog.close();
            if response == gtk::ResponseType::Accept
                && let (Some(editor), Some(mut document)) =
                    (weak.upgrade(), document.borrow_mut().take())
            {
                {
                    let mut workspace = editor.workspace.borrow_mut();
                    let Some(project) = &workspace.project else {
                        return;
                    };
                    editor.connect_document(project, &path, &mut document);
                    workspace.documents.insert(path.clone(), document);
                }
                editor.activate_document(&path, false);
                editor.schedule_recovery();
                editor.source_preview_changed(Duration::ZERO);
            }
        });
        dialog.present();
    }

    fn save_documents(&self) -> Result<(), SaveError> {
        let mut workspace = self.workspace.borrow_mut();
        let Some(project) = &workspace.project else {
            return Ok(());
        };
        let directory = project.directory.clone();
        for (path, document) in &mut workspace.documents {
            if !document.buffer.is_modified() {
                continue;
            }
            if document.conflicted {
                return Err(SaveError::Changed(path.clone()));
            }
            let file = gio::File::for_path(directory.join(path));
            let text = source_text(&document.buffer);
            let etag = document.etag.as_deref().ok_or_else(|| {
                SaveError::Write(format!("Cannot verify the original version of {path}."))
            })?;
            document.etag = file
                .replace_contents(
                    text.as_bytes(),
                    Some(etag),
                    false,
                    gio::FileCreateFlags::NONE,
                    gio::Cancellable::NONE,
                )
                .map_err(|error| {
                    if error.matches(gio::IOErrorEnum::WrongEtag) {
                        SaveError::Changed(path.clone())
                    } else {
                        SaveError::Write(format!("Could not save {path}. {error}"))
                    }
                })?;
            document.base = Sha256Digest::of(text.as_bytes());
            document.buffer.set_modified(false);
        }
        Ok(())
    }

    fn cancel_prewarm(&self) {
        if let Some(task) = self.prewarm_task.take() {
            task.abort();
        }
    }

    pub(super) fn source_preview_changed(self: &Rc<Self>, delay: Duration) {
        self.schedule_source_preview(
            delay,
            PreviewTrigger::Refresh {
                focused: true,
                prewarm: false,
            },
        );
    }

    fn schedule_source_preview(self: &Rc<Self>, delay: Duration, trigger: PreviewTrigger) {
        self.preview_outdated.set(true);
        if self.manual_build.get().is_some() {
            self.manual_build.set(Some(ManualBuild::NewerEdits));
            self.status
                .set_text("Building PDF… · Newer edits are pending");
        } else if self.live.is_active() {
            // GTK can emit a change per character for one input operation.
            let minimum = if delay.is_zero()
                && matches!(trigger, PreviewTrigger::BufferEdit)
                && self
                    .preview_edit
                    .get()
                    .is_none_or(|edit| edit.at.elapsed() >= TYPING_MIN_GAP)
            {
                4
            } else {
                12
            };
            self.queue_preview_trigger(delay.max(Duration::from_millis(minimum)), trigger);
        } else {
            if self.pager.get().is_some_and(|pager| pager.draft) {
                self.cancel_preview_run();
                self.discard_document_draft();
            }
            self.preview_quality.set_text("Previous");
            self.status
                .set_text("PDF out of date · Click Build or press Ctrl+Enter");
        }
    }

    fn note_source_conflict(&self) {
        self.preview_outdated.set(true);
        if self.manual_build.get().is_some() {
            self.manual_build.set(Some(ManualBuild::NewerEdits));
        } else {
            self.invalidate_preview();
        }
        self.status
            .set_text("Source changed on disk · Ctrl+Shift+R to compare");
    }

    fn manual_preview(self: &Rc<Self>) {
        if self.manual_build.get().is_some() {
            self.finish_manual_build();
            self.cancel_preview_run();
            self.discard_document_draft();
            self.schedule_strip();
            self.preview_outdated.set(true);
            self.preview_quality.set_text("Previous");
            self.status
                .set_text("Build canceled · Ctrl+Enter to build again");
            return;
        }
        let Some(generation) = self.prepare_preview("Building PDF…", true) else {
            return;
        };
        self.discard_document_draft();
        self.manual_build.set(Some(ManualBuild::Current));
        self.refresh.set_label("Cancel");
        self.refresh
            .set_tooltip_text(Some("Cancel the build (Ctrl+Enter)"));
        self.schedule_strip();
        self.start_preview(generation, true, self.live.is_active(), true, false);
    }

    fn finish_manual_build(&self) -> Option<ManualBuild> {
        let build = self.manual_build.take();
        if build.is_some() {
            self.refresh.set_label("Build");
            self.refresh
                .set_tooltip_text(Some("Build the PDF from the current source (Ctrl+Enter)"));
        }
        build
    }

    fn discard_document_draft(&self) {
        if self.pager.get().is_some_and(|pager| pager.draft) {
            self.pager.set(None);
            self.strip.reset();
            self.paper.set_visible_child_name("page");
            self.update_pager();
        }
    }

    fn cancel_preview_run(&self) -> u64 {
        self.cancel_prewarm();
        if let Some(timer) = self.debounce.borrow_mut().take() {
            timer.source.remove();
        }
        if let Some(task) = self.preview_task.borrow_mut().take() {
            task.abort();
        }
        self.pending_verified_edit.set(None);
        self.pending_draft_paint.set(None);
        let generation = self.generation.get() + 1;
        self.generation.set(generation);
        self.strip.cancel();
        self.browsing.set(false);
        self.source_lookup_pending.set(false);
        generation
    }

    fn invalidate_preview(&self) -> u64 {
        let generation = self.cancel_preview_run();
        self.pager.set(None);
        if self.marks.borrow_mut().take().is_some() {
            self.mark_layer.set_visible(false);
            self.strip.clear_marks();
        }
        self.update_pager();
        if self.strip_visible() {
            if let Some((_, previous)) = self.last_verified.borrow().as_ref() {
                self.present_paintable(previous);
            } else {
                self.paper.set_visible_child_name("page");
            }
        }
        if self.picture.paintable().is_some() {
            self.page_title.set_text("Previous preview");
            self.preview_quality.set_text("Previous");
        }
        generation
    }

    fn queue_preview(self: &Rc<Self>, focused: bool, delay: Duration) {
        self.queue_preview_with_prewarm(focused, delay, false);
    }

    fn queue_preview_with_prewarm(self: &Rc<Self>, focused: bool, delay: Duration, prewarm: bool) {
        self.queue_preview_trigger(delay, PreviewTrigger::Refresh { focused, prewarm });
    }

    fn queue_preview_trigger(self: &Rc<Self>, delay: Duration, trigger: PreviewTrigger) {
        if self.manual_build.get().is_some() {
            return;
        }
        let (focused, prewarm) = match trigger {
            PreviewTrigger::BufferEdit => (true, false),
            PreviewTrigger::Refresh { focused, prewarm } => (focused, prewarm),
        };
        let cold_hosted =
            focused && !prewarm && self.checkpoint.get() == CheckpointStatus::Cold && {
                let connection = self.active_connection();
                connection.is_hosted() && !connection.can_prepare_resident_preview()
            };
        let buffer_edit = matches!(trigger, PreviewTrigger::BufferEdit);
        let cold_typing = cold_hosted && buffer_edit;
        let edit_burst = if focused && !prewarm {
            let now = Instant::now();
            let burst = self.preview_edit.get().is_some_and(|previous| {
                if cold_typing && !previous.cold_typing {
                    return false;
                }
                let elapsed = now.duration_since(previous.at);
                if elapsed < TYPING_MIN_GAP {
                    previous.burst
                } else {
                    elapsed < TYPING_QUIET
                }
            });
            self.preview_edit.set(Some(PreviewEdit {
                at: now,
                burst,
                cold_typing,
                buffer_edit,
            }));
            burst
        } else {
            self.preview_edit.set(None);
            false
        };
        // Without a resident draft, cold typing starts a full preview build.
        // Keep only the latest edit pending until the current burst settles.
        let delay = if cold_typing && edit_burst {
            delay.max(TYPING_QUIET)
        } else if cold_hosted && !edit_burst && self.verified_source.get().is_some() {
            delay.min(Duration::from_millis(30))
        } else {
            delay
        };
        let pending = {
            let mut debounce = self.debounce.borrow_mut();
            if buffer_edit && debounce.as_ref().is_some_and(|timer| timer.buffer_edit) {
                debounce.take()
            } else {
                None
            }
        };
        let generation = if let Some(timer) = pending {
            // Its first edit invalidated the previous preview. No capture has started yet.
            timer.source.remove();
            self.generation.get()
        } else {
            let Some(generation) = self.prepare_preview("Updating preview…", false) else {
                return;
            };
            generation
        };
        let weak = Rc::downgrade(self);
        let queued = self.trace_previews.then(Instant::now);
        let timer = glib::timeout_add_local_once(delay, move || {
            if let Some(editor) = weak.upgrade() {
                if let Some(queued) = queued {
                    trace_interval(true, "preview.dispatch", queued);
                }
                editor.debounce.borrow_mut().take();
                editor.start_preview(generation, focused, prewarm, false, edit_burst);
            }
        });
        *self.debounce.borrow_mut() = Some(PreviewTimer {
            source: timer,
            buffer_edit,
        });
    }

    fn prepare_preview(&self, status: &str, manual: bool) -> Option<u64> {
        self.workspace.borrow().project.as_ref()?;
        let generation = if manual {
            // The currently displayed PDF stays in its own scope until a build succeeds.
            let generation = self.cancel_preview_run();
            self.update_pager();
            generation
        } else {
            self.invalidate_preview()
        };
        if let Some(error) = self.project_build_error.borrow().clone() {
            self.report(error, None);
            return None;
        }
        self.diagnostic.set_visible(false);
        self.status.set_text(status);
        self.empty
            .set_description(Some("Compiling the current source…"));
        Some(generation)
    }

    fn start_preview(
        &self,
        generation: u64,
        focused: bool,
        prewarm: bool,
        manual: bool,
        edit_burst: bool,
    ) {
        let workspace = self.workspace.borrow();
        let Some(project) = workspace.project.clone() else {
            return;
        };
        let source_anchor = workspace
            .active
            .as_ref()
            .filter(|path| path.ends_with(".tex"))
            .map(|path| {
                let buffer = &workspace.documents[path].buffer;
                let at = buffer.iter_at_mark(&buffer.get_insert());
                Anchor {
                    path: path.clone(),
                    line: (at.line() + 1) as u32,
                    column: (at.line_offset() + 1) as u32,
                }
            });
        let focus = source_anchor
            .as_ref()
            .filter(|anchor| focused && (anchor.path != project.root || anchor.line != 1))
            .cloned();
        let copying = self.trace_previews.then(Instant::now);
        let buffers: Vec<_> = workspace
            .documents
            .iter()
            .filter(|(_, doc)| doc.buffer.is_modified())
            .map(|(path, doc)| (path.clone(), source_text(&doc.buffer).as_bytes().to_vec()))
            .collect();
        if let Some(copying) = copying {
            trace_interval(true, "gtk.preview_buffers", copying);
        }
        let cache =
            (!manual && buffers.is_empty() && focus.is_none()).then(first_preview::directory);
        let show_saved = self.picture.paintable().is_none();
        let recent: Vec<_> = self
            .recent_drafts
            .borrow()
            .iter()
            .map(|saved| saved.identity.clone())
            .collect();
        let connection = self.active_connection();
        let checkpoint = self.checkpoint.get();
        let parallel_edit = !manual
            && !edit_burst
            && focus.is_some()
            && connection.is_hosted()
            && checkpoint != CheckpointStatus::Cold;
        let retry_resident = checkpoint == CheckpointStatus::Cold
            && focus.is_some()
            && connection.can_prepare_resident_preview();
        let events = self.events.clone();
        let trace = self.trace_previews;
        let current_scope = self.preview_scope.get();
        let verified_source = self.verified_source.get();
        let verify_after = self
            .preview_edit
            .get()
            .filter(|edit| edit.buffer_edit)
            .map(|edit| edit.at + TYPING_QUIET);
        *self.preview_task.borrow_mut() = Some(self.runtime.spawn(async move {
            let result = async {
                let capture = Instant::now();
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
                    .map_err(|error| {
                        BuildError::new(Stage::Snapshot, ErrorCode::StorageError, error.to_string())
                    })??;
                trace_interval(trace, "preview.snapshot", capture);
                let captured_snapshot = snapshot.manifest().snapshot_sha256;
                let scope = if manual && verified_source != Some(captured_snapshot) {
                    current_scope.alternate()
                } else {
                    current_scope
                };
                let project_scope = scope.project(&project);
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
                let restored = if !manual
                    && can_restore
                    && let Some(identity) = &draft
                {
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
                // On smaller hosts, give the first page the CPU before
                // starting a separate resident renderer.
                let can_warm_before_paint = !focused
                    && std::thread::available_parallelism().is_ok_and(|cpus| cpus.get() >= 4);
                let early_warmup = if prewarm
                    && !manual
                    && (!show_saved || already_saved || can_warm_before_paint)
                    && connection.can_prepare_resident_preview()
                    && let Some(anchor) = &source_anchor
                {
                    events
                        .send(EngineMessage::Prewarm(
                            generation,
                            project_scope.to_string(),
                            snapshot.clone(),
                            anchor.clone(),
                        ))
                        .is_ok()
                } else {
                    false
                };
                let mut last_texture: Option<(glib::Bytes, gdk::Texture)> = None;
                let mut update = |mut page: PreviewPage, ready| {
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
                    let png = glib::Bytes::from_owned(std::mem::take(&mut page.png));
                    let texture = if let Some((previous, texture)) = &last_texture
                        && previous.as_ref() == png.as_ref()
                    {
                        Ok(texture.clone())
                    } else {
                        let decoding = trace.then(Instant::now);
                        // GdkTexture loading from bytes is thread-safe. Keep widget updates on GTK.
                        let decoded =
                            tokio::task::block_in_place(|| gdk::Texture::from_bytes(&png));
                        if let Some(decoding) = decoding {
                            trace_interval(true, "preview.texture_decode", decoding);
                        }
                        if let Ok(texture) = &decoded {
                            last_texture = Some((png, texture.clone()));
                        }
                        decoded
                    };
                    let identity = page.checkpoint.then(|| draft.clone()).flatten();
                    let _ = events.send(EngineMessage::Page(
                        generation,
                        scope,
                        captured_snapshot,
                        page,
                        texture,
                        ready,
                        identity,
                        trace.then(Instant::now),
                    ));
                };
                let parallel_title = snapshot
                    .file(&snapshot.manifest().root)
                    .and_then(|root| std::str::from_utf8(root).ok())
                    .is_some_and(|root| root.lines().any(|line| line.trim() == "\\frontmatter"));
                let local = async {
                    if restored {
                        return LocalPreview::Resident;
                    }
                    if manual || already_saved {
                        return LocalPreview::Missing;
                    }
                    let started = Instant::now();
                    let mut page = connection
                        .local_draft(&project_scope, &snapshot, focus.as_ref())
                        .await;
                    if page.is_none() && retry_resident {
                        // Give a worker that is about to finish warming one
                        // more chance before starting a full verification.
                        tokio::time::sleep_until((started + Duration::from_millis(50)).into())
                            .await;
                        page = connection
                            .local_draft(&project_scope, &snapshot, focus.as_ref())
                            .await;
                    }
                    trace_interval(trace, "preview.local_draft", started);
                    if let Some(Ok(page)) = page {
                        let resident = page.frame.checkpoint;
                        let _ =
                            events.send(EngineMessage::LocalDraft(generation, page, draft.clone()));
                        if prewarm
                            && !early_warmup
                            && !focused
                            && connection.is_hosted()
                            && let Some(focus) = &source_anchor
                        {
                            let _ = events.send(EngineMessage::Prewarm(
                                generation,
                                project_scope.to_string(),
                                snapshot.clone(),
                                focus.clone(),
                            ));
                        }
                        if resident {
                            trace_interval(trace, "preview.resident_hit", started);
                            LocalPreview::Resident
                        } else {
                            LocalPreview::Draft
                        }
                    } else {
                        if focus.is_some() && connection.can_prepare_resident_preview() {
                            trace_interval(trace, "preview.resident_miss", started);
                        }
                        LocalPreview::Missing
                    }
                };
                let settle = |draft| async move {
                    if draft == LocalPreview::Resident
                        && let Some(deadline) = verify_after
                    {
                        let settling = Instant::now();
                        tokio::time::sleep_until(deadline.into()).await;
                        trace_interval(trace, "preview.verify_settle", settling);
                    }
                };
                let mut watch = async |verify_only| {
                    let socket = connection.ready().await.map_err(connection_error)?;
                    let mut retries = 0;
                    loop {
                        let result = if verify_only {
                            client::watch_preview_after_draft(
                                socket,
                                &project_scope,
                                &snapshot,
                                focus.as_ref(),
                                &mut update,
                            )
                            .await
                        } else {
                            client::watch_preview_with_readiness(
                                socket,
                                &project_scope,
                                &snapshot,
                                focus.as_ref(),
                                true,
                                &mut update,
                            )
                            .await
                        };
                        if retries == 2
                            || !result.as_ref().is_err_and(|error| {
                                error.code == ErrorCode::ResourceLimit && error.retryable
                            })
                        {
                            break result;
                        }
                        retries += 1;
                        tokio::time::sleep(Duration::from_millis(100 * retries)).await;
                    }
                };
                let parallel_open = parallel_title
                    || (snapshot.manifest().source_bytes >= 64 * 1024 * 1024
                        && connection.can_prepare_resident_preview());
                let result = if parallel_edit {
                    // Give the resident worker the first chance at the edit.
                    // A slow or unavailable draft must not hold up verification.
                    let mut local = std::pin::pin!(local);
                    match tokio::time::timeout(Duration::from_millis(32), &mut local).await {
                        Ok(draft) => {
                            settle(draft).await;
                            watch(draft != LocalPreview::Missing).await
                        }
                        Err(_) => tokio::join!(local, watch(true)).1,
                    }
                } else if !manual
                    && !focused
                    && show_saved
                    && !already_saved
                    && connection.is_hosted()
                    && parallel_open
                {
                    // Admit the snapshot while the first page renders.
                    tokio::join!(local, watch(true)).1
                } else {
                    let draft = local.await;
                    settle(draft).await;
                    watch(
                        manual
                            || draft != LocalPreview::Missing
                            || already_saved && connection.is_hosted(),
                    )
                    .await
                };
                if result.is_ok()
                    && prewarm
                    && connection.is_hosted()
                    && let Some(focus) = source_anchor
                {
                    let _ = events.send(EngineMessage::Prewarm(
                        generation,
                        project_scope.into_owned(),
                        snapshot,
                        focus,
                    ));
                }
                result
            }
            .await;
            if let Err(error) = result {
                let _ = events.send(EngineMessage::PreviewFailed(generation, error));
            }
        }));
    }

    fn choose_export(self: &Rc<Self>) {
        if self.exporting.get() || self.chooser.borrow().is_some() {
            return;
        }
        if let Some(error) = self.project_build_error.borrow().clone() {
            self.report(error, None);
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
        let destination = self
            .project_options
            .borrow()
            .export
            .clone()
            .unwrap_or_else(|| {
                project
                    .directory
                    .with_file_name(Path::new(&project.root).with_extension("pdf"))
            });
        if let Some(filename) = destination.file_name() {
            dialog.set_current_name(&filename.to_string_lossy());
        }
        if let Some(parent) = destination.parent() {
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
        let connection = self.active_connection();
        self.runtime.spawn(async move {
            let result = async {
                let socket = connection.ready().await.map_err(connection_error)?;
                let profile = connection.profile.clone();
                let inputs = project.clone();
                let snapshot =
                    tokio::task::spawn_blocking(move || inputs.capture(&profile, buffers))
                        .await
                        .map_err(|error| {
                            BuildError::new(
                                Stage::Snapshot,
                                ErrorCode::StorageError,
                                error.to_string(),
                            )
                        })??;
                client::export_pdf(
                    socket,
                    &format!("{}-pdf", project.scope),
                    &snapshot,
                    &output,
                    replace,
                )
                .await?;
                Ok(output)
            }
            .await;
            let _ = events.send(EngineMessage::ExportFinished(project.scope, result));
        });
    }

    fn handle(self: &Rc<Self>, message: EngineMessage) {
        match message {
            EngineMessage::IndexScanned(serial, paths, index) => {
                self.index_scanned(serial, paths, index)
            }
            EngineMessage::Prewarm(generation, project, snapshot, focus)
                if generation == self.generation.get()
                    && self.live.is_active()
                    && self.workspace.borrow().active.as_deref() == Some(&focus.path) =>
            {
                self.cancel_prewarm();
                let connection = self.active_connection();
                let events = self.events.clone();
                self.prewarm_task
                    .replace(Some(self.runtime.spawn(async move {
                        let path = focus.path.clone();
                        if connection.prewarm(project, snapshot, focus).await {
                            let _ = events.send(EngineMessage::CheckpointReady(generation, path));
                        }
                    })));
            }
            EngineMessage::CheckpointReady(generation, path)
                if generation == self.generation.get()
                    && self.workspace.borrow().active.as_deref() == Some(&path) =>
            {
                if self.checkpoint.get() == CheckpointStatus::Cold {
                    self.checkpoint.set(CheckpointStatus::Ready);
                }
                self.trace_preview(generation, "checkpoint_ready", "ready", true);
            }
            EngineMessage::SavedPage(generation, png, displayed)
                if generation == self.generation.get() =>
            {
                if self.show_page(glib::Bytes::from_owned(png)).is_ok() {
                    self.last_verified
                        .replace(self.picture.paintable().map(|texture| (1, texture)));
                    self.page_title.set_text("Page 1");
                    self.preview_quality.set_text("Saved");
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
                if generation == self.generation.get() && self.pager.get().is_none() =>
            {
                let LocalDraft {
                    frame: page,
                    title_page,
                } = draft;
                let scope = if page.chapter {
                    "chapter_draft"
                } else if title_page {
                    "title_draft"
                } else {
                    "root"
                };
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
                if shown.is_ok() && page.checkpoint && self.trace_previews {
                    self.pending_draft_paint
                        .set(self.preview_edit.get().map(|edit| edit.at));
                }
                match shown {
                    Ok(()) if page.chapter => {
                        self.trace_preview(generation, scope, "provisional", page.checkpoint);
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
                        if fast {
                            self.checkpoint.set(CheckpointStatus::Fast);
                        }
                        self.trace_preview(generation, scope, "provisional", page.checkpoint);
                        self.preview_quality.set_text("Draft");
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
            EngineMessage::Page(
                generation,
                scope,
                captured_snapshot,
                page,
                texture,
                ready,
                identity,
                queued,
            ) if generation == self.generation.get() => {
                if let Some(queued) = queued {
                    trace_interval(true, "gtk.page_queue", queued);
                }
                if page.scope == "document_draft" {
                    if self.pager.get().is_none()
                        && let (Some(index), Some(count)) = (page.physical_page, page.page_count)
                        && let Ok(texture) = texture
                    {
                        let requested = self
                            .resume_pdf
                            .get()
                            .filter(|pdf| pdf.snapshot == captured_snapshot)
                            .map(|pdf| pdf.page)
                            .or_else(|| {
                                self.last_verified
                                    .borrow()
                                    .as_ref()
                                    .map(|(previous, _)| *previous)
                            })
                            .unwrap_or(index)
                            .clamp(1, count);
                        let pager = Pager {
                            scope,
                            revision: page.revision,
                            snapshot: page.snapshot,
                            page: index,
                            count,
                            draft: true,
                        };
                        self.present_texture(&texture);
                        self.pager.set(Some(pager));
                        self.preview_quality.set_text("Draft");
                        self.status
                            .set_text("Draft PDF · Checking references and layout…");
                        self.trace_preview(generation, "document_draft", "provisional", false);
                        if self.settings.borrow().continuous_pdf {
                            let displayed = Pager {
                                page: requested,
                                ..pager
                            };
                            self.pager.set(Some(displayed));
                            self.show_strip(displayed, Some(index), texture);
                        }
                        self.update_pager();
                    }
                    return;
                }
                let manual = (page.quality == "verified")
                    .then(|| self.finish_manual_build())
                    .flatten();
                let newer_edits = manual == Some(ManualBuild::NewerEdits);
                match texture {
                    Ok(texture) => {
                        let showing = self.trace_previews.then(Instant::now);
                        self.present_texture(&texture);
                        if let Some(showing) = showing {
                            trace_interval(true, "gtk.present_page", showing);
                        }
                        if self.trace_previews
                            && page.quality == "verified"
                            && self.preview_outdated.get()
                            && manual.is_none()
                        {
                            self.pending_verified_edit
                                .set(self.preview_edit.get().map(|edit| edit.at));
                        }
                        self.preview_quality
                            .set_text(if page.quality == "verified" {
                                "Verified"
                            } else {
                                "Draft"
                            });
                        self.trace_preview(generation, &page.scope, &page.quality, page.checkpoint);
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
                            self.strip.cancel();
                            self.browsing.set(false);
                            self.source_lookup_pending.set(false);
                            self.mark_layer.set_visible(false);
                            self.marks.take();
                            self.preview_scope.set(scope);
                            self.verified_source.set(Some(captured_snapshot));
                            let resumed = self
                                .resume_pdf
                                .take()
                                .filter(|pdf| pdf.snapshot == captured_snapshot);
                            self.preview_outdated.set(newer_edits);
                            if newer_edits {
                                self.preview_quality.set_text("Previous");
                            }
                            let physical_page =
                                if let Some(draft) = self.pager.get().filter(|pager| pager.draft) {
                                    draft.page.min(count)
                                } else if let Some(pdf) = resumed {
                                    pdf.page.clamp(1, count)
                                } else if page.source_miss {
                                    self.last_verified
                                        .borrow()
                                        .as_ref()
                                        .map_or(index, |(previous, _)| (*previous).min(count))
                                } else {
                                    index
                                };
                            self.last_verified
                                .replace(self.picture.paintable().map(|texture| (index, texture)));
                            let pager = Pager {
                                scope,
                                revision: page.revision,
                                snapshot: page.snapshot,
                                page: index,
                                count,
                                draft: false,
                            };
                            let previous = self.pager.replace(Some(pager));
                            if self.settings.borrow().continuous_pdf
                                && let Some(texture) =
                                    self.picture.paintable().and_downcast::<gdk::Texture>()
                            {
                                let displayed = Pager {
                                    page: physical_page,
                                    ..pager
                                };
                                self.pager.set(Some(displayed));
                                self.show_strip(displayed, Some(index), texture);
                            } else if physical_page != index {
                                self.request_single_page(pager, physical_page, None);
                            }
                            self.update_pager();
                            self.schedule_position();
                            if previous.is_none_or(|current| !current.same_document(pager)) {
                                self.navigation.problems.clear();
                                self.show_warnings(pager);
                            }
                        }
                        let text = match page.physical_page {
                            Some(_) if self.pager.get().is_some() => "Preview".into(),
                            Some(index) => format!("Page {index}"),
                            None if page.scope == "title_draft" => "Title page".into(),
                            None => format!("Chapter draft · page {}", page.local_page),
                        };
                        self.page_title.set_text(&text);
                        self.status.set_text(if newer_edits {
                            "Build complete · Newer edits are pending"
                        } else if self.browsing.get() {
                            "Rendering page…"
                        } else if page.source_miss {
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
                if newer_edits && self.live.is_active() {
                    self.queue_preview(true, Duration::from_millis(220));
                }
            }
            EngineMessage::PreviewFailed(generation, error)
                if generation == self.generation.get() =>
            {
                let newer_edits = self.finish_manual_build() == Some(ManualBuild::NewerEdits);
                self.discard_document_draft();
                if let Some((_, previous)) = self.last_verified.borrow().as_ref() {
                    if self.pager.get().is_none()
                        && self.picture.paintable().as_ref() != Some(previous)
                    {
                        self.present_paintable(previous);
                    }
                    self.page_title.set_text("Previous preview");
                    self.preview_quality.set_text("Previous");
                } else if self.picture.paintable().is_some() {
                    self.preview_quality.set_text("Draft");
                }
                self.report_build_error(error);
                self.empty
                    .set_description(Some("See the build message below."));
                if newer_edits && self.live.is_active() {
                    self.queue_preview(true, Duration::from_millis(220));
                }
            }
            EngineMessage::StripPage(generation, serial, page, result)
                if generation == self.generation.get() && serial == self.strip.serial() =>
            {
                self.strip_page(page, result);
            }
            EngineMessage::Browse(generation, serial, page, match_y, result)
                if generation == self.generation.get() && serial == self.strip.serial() =>
            {
                self.browsing.set(false);
                match result.and_then(|png| self.show_page(png).map_err(|error| error.to_string()))
                {
                    Ok(()) => {
                        let mut draft = false;
                        if let Some(pager) = self.pager.get() {
                            draft = pager.draft;
                            self.pager.set(Some(Pager { page, ..pager }));
                        }
                        if !draft {
                            self.last_verified
                                .replace(self.picture.paintable().map(|texture| (page, texture)));
                        }
                        self.schedule_position();
                        if self.marks.borrow().is_some() {
                            self.mark_layer.queue_draw();
                        }
                        if let Some(y) = match_y {
                            let weak = Rc::downgrade(self);
                            glib::idle_add_local_once(move || {
                                if let Some(editor) = weak.upgrade()
                                    && editor.generation.get() == generation
                                    && editor.pager.get().is_some_and(|pager| pager.page == page)
                                {
                                    editor.scroll_to_match(y);
                                }
                            });
                        } else {
                            self.preview_scroll.vadjustment().set_value(0.0);
                        }
                        if draft {
                            self.status
                                .set_text("Draft PDF · Checking references and layout…");
                        } else if !self.preview_outdated.get() && self.manual_build.get().is_none()
                        {
                            self.status.set_text("Preview verified");
                        }
                    }
                    Err(error) => self.report(error, None),
                }
                self.update_pager();
            }
            EngineMessage::Jump(generation, serial, pager, reveal, result)
                if generation == self.generation.get()
                    && serial == self.source_lookup.get()
                    && self
                        .pager
                        .get()
                        .is_some_and(|active| active.same_document(pager)) =>
            {
                self.source_lookup_pending.set(false);
                self.schedule_strip();
                match result {
                    Ok(Some(location)) => {
                        self.jump_to_location(&location);
                        if let Some((page, y)) = reveal {
                            self.browse_at(page, Some(y));
                        }
                    }
                    Ok(None) => self.status.set_text("No source at this preview location"),
                    Err(error) => self.report(error, None),
                }
            }
            EngineMessage::RecoveryFailed(project, error)
                if self
                    .workspace
                    .borrow()
                    .project
                    .as_ref()
                    .is_some_and(|p| p.scope == project) =>
            {
                self.status.set_text("Could not save recovery drafts");
                self.status.set_tooltip_text(Some(&error));
            }
            EngineMessage::ExportFinished(project, result) => {
                self.exporting.set(false);
                self.export.set_sensitive(true);
                if self
                    .workspace
                    .borrow()
                    .project
                    .as_ref()
                    .is_none_or(|active| active.scope != project)
                {
                    return;
                }
                match result {
                    Ok(path) => {
                        self.status
                            .set_text(&format!("Exported {}", path.display()));
                        self.status.set_tooltip_text(path.to_str());
                        if let Some(project) = &self.workspace.borrow().project {
                            let mut options = self.project_options.borrow_mut();
                            options.export = Some(path);
                            if let Err(error) = options.save(&project.directory) {
                                self.settings_notice(
                                    "Could not remember the export destination",
                                    &error,
                                );
                            }
                        }
                    }
                    Err(error) => self.report_build_error(error),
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
        self.preview_quality.set_text("Draft");
        self.status
            .set_text("Chapter draft · checking the complete document");
    }

    fn trace_preview(&self, generation: u64, scope: &str, quality: &str, checkpoint: bool) {
        if self.trace_previews {
            eprintln!(
                "scrip-preview {}",
                serde_json::json!({
                    "generation": generation, "scope": scope, "quality": quality, "checkpoint": checkpoint,
                })
            );
        }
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
            if self.trace_previews {
                self.pending_paint.set(Some(Instant::now()));
            }
            return;
        }
        self.present_paintable(Page::new(texture).upcast_ref());
    }

    fn present_paintable(&self, page: &gdk::Paintable) {
        if self.trace_previews {
            self.pending_paint.set(Some(Instant::now()));
        }
        self.picture.set_paintable(Some(page));
        self.paper.set_visible_child_name("page");
        self.preview_controls(true);
        self.resize_page();
    }

    fn update_pager(&self) {
        let pager = self.pager.get();
        self.page_box.set_visible(pager.is_some());
        self.page_title.set_visible(pager.is_none());
        self.preview_quality.set_hexpand(pager.is_some());
        if let Some(pager) = pager {
            let ready = !self.browsing.get();
            if self.page_input.focus_child().is_none() {
                self.page_input.set_text(&pager.page.to_string());
            }
            self.page_total.set_text(&format!("/ {}", pager.count));
            self.previous.set_sensitive(ready && pager.page > 1);
            self.next.set_sensitive(ready && pager.page < pager.count);
            self.page_input.set_sensitive(ready);
        }
    }

    fn browse(self: &Rc<Self>, page: usize) {
        self.browse_at(page, None);
    }

    fn browse_at(self: &Rc<Self>, page: usize, match_y: Option<f64>) {
        let Some(pager) = self.pager.get() else {
            return;
        };
        if !(1..=pager.count).contains(&page) || self.browsing.get() {
            self.update_pager();
            return;
        }
        if self.strip_visible() {
            self.jump_in_strip(page, match_y);
            return;
        }
        if page == pager.page {
            if let Some(y) = match_y {
                self.scroll_to_match(y);
            }
            self.update_pager();
            return;
        }
        self.request_single_page(pager, page, match_y);
    }

    fn request_single_page(&self, pager: Pager, page: usize, match_y: Option<f64>) {
        let Some(project) = self.workspace.borrow().project.clone() else {
            return;
        };
        self.browsing.set(true);
        self.update_pager();
        if !pager.draft && self.manual_build.get().is_none() && !self.diagnostic.is_visible() {
            self.status.set_text("Rendering page…");
        }
        let generation = self.generation.get();
        let serial = self.strip.serial();
        let connection = self.active_connection();
        let events = self.events.clone();
        self.runtime.spawn(async move {
            let result = connection
                .page_raster(
                    &pager.scope.project(&project),
                    pager.revision,
                    pager.snapshot,
                    page,
                    pager.draft,
                )
                .await;
            let _ = events.send(EngineMessage::Browse(
                generation, serial, page, match_y, result,
            ));
        });
    }

    fn scroll_to_match(&self, y: f64) {
        let adjustment = self.preview_scroll.vadjustment();
        let scale = self.single_scale();
        adjustment.set_value(20.0 + y * scale - adjustment.page_size() / 2.0);
    }

    fn report_build_error(&self, error: BuildError) {
        self.navigation.problems.error(&error);
        self.report(error.message.clone(), error.location.clone());
        self.last_build_error.replace(Some(Rc::new(error)));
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
        let Some(location) = self.problem.borrow().clone() else {
            return;
        };
        self.jump_to_location(&location);
    }

    fn jump_to_location(self: &Rc<Self>, location: &Location) {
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
        if self.workspace.borrow().active.as_deref() != Some(&path) {
            return;
        }
        let buffer = self.source.buffer();
        if let Some(mut iter) = location.line.and_then(|line| {
            buffer.iter_at_line(
                (line
                    .saturating_sub(1)
                    .min((buffer.line_count() - 1).max(0) as u32)) as i32,
            )
        }) {
            if let Some(column) = location.column {
                let offset = column.saturating_sub(1).min(i32::MAX as u32) as i32;
                let limit = if iter.ends_line() {
                    iter
                } else {
                    let mut end = iter;
                    end.forward_to_line_end();
                    end
                };
                iter.set_line_offset(offset.min(limit.line_offset()));
            }
            buffer.place_cursor(&iter);
            self.source.scroll_to_iter(&mut iter, 0.1, true, 0.0, 0.3);
        }
    }

    fn locate_source(&self, x: f64, y: f64) {
        let (Some(pager), Some(texture), Some(project)) = (
            self.pager.get().filter(|pager| !pager.draft),
            self.picture.paintable(),
            self.workspace.borrow().project.clone(),
        ) else {
            return;
        };
        if self.browsing.get() {
            return;
        }
        if let Some((x, y)) = page_position(&self.picture, &texture, x, y) {
            let position = PreviewPosition {
                revision: pager.revision,
                snapshot: pager.snapshot,
                page: pager.page,
                x,
                y,
            };
            self.lookup_source(&pager.scope.project(&project), pager, position, false);
        }
    }

    fn show_pdf_find(self: &Rc<Self>) {
        let (Some(pager), Some(project)) = (
            self.pager.get().filter(|pager| !pager.draft),
            self.workspace.borrow().project.clone(),
        ) else {
            self.status
                .set_text("Verify the current document before searching its PDF");
            return;
        };
        let scope = pager.scope.project(&project).into_owned();
        let generation = self.generation.get();
        let weak = Rc::downgrade(self);
        crate::pdf_find::present(
            &self.window,
            &self.runtime,
            crate::pdf_find::Target {
                engine: self.active_connection(),
                project: scope.clone(),
                revision: pager.revision,
                snapshot: pager.snapshot,
            },
            move |hit, hits, source| {
                let Some(editor) = weak.upgrade() else { return };
                let Some(active) = editor.pager.get().filter(|active| {
                    editor.generation.get() == generation && active.same_document(pager)
                }) else {
                    editor
                        .status
                        .set_text("The preview changed. Search the current PDF again");
                    return;
                };
                editor.mark_search_hits(active, hit, hits);
                if source {
                    let position = PreviewPosition {
                        revision: active.revision,
                        snapshot: active.snapshot,
                        page: hit.page,
                        x: hit.x,
                        y: hit.y,
                    };
                    editor.lookup_source(&scope, active, position, true);
                } else {
                    editor.browse_at(hit.page, Some(hit.y));
                    if editor.strip_visible() {
                        editor.strip.scroll.grab_focus();
                    } else {
                        editor.preview_scroll.grab_focus();
                    }
                }
            },
        );
    }

    fn lookup_source(&self, project: &str, pager: Pager, position: PreviewPosition, reveal: bool) {
        let generation = self.generation.get();
        let serial = self.source_lookup.get() + 1;
        self.source_lookup.set(serial);
        self.source_lookup_pending.set(true);
        if self.strip_visible() {
            self.strip.cancel_render();
        }
        let connection = self.active_connection();
        let events = self.events.clone();
        let project = project.to_owned();
        let reveal = reveal.then_some((position.page, position.y));
        self.runtime.spawn(async move {
            let result = connection.verified_source(&project, position).await;
            let _ = events.send(EngineMessage::Jump(
                generation, serial, pager, reveal, result,
            ));
        });
    }

    fn preview_controls(&self, ready: bool) {
        self.zoom_button.set_sensitive(ready);
        for button in [&self.zoom_in, &self.zoom_out] {
            button.set_sensitive(ready);
        }
        self.refresh
            .set_sensitive(self.workspace.borrow().project.is_some());
    }

    fn single_scale(&self) -> f64 {
        let size = self.picture.paintable().map_or((800, 1100), |page| {
            (page.intrinsic_width(), page.intrinsic_height())
        });
        let viewport = (self.preview_scroll.width(), self.preview_scroll.height());
        self.zoom.get().scale(size, viewport)
    }

    fn step_zoom(self: &Rc<Self>, change: f64) {
        let scale = self
            .strip
            .scale()
            .filter(|_| self.strip_visible())
            .unwrap_or_else(|| self.single_scale());
        self.change_zoom(Zoom::Scale((scale * change).clamp(0.10, 4.0)));
    }

    fn change_zoom(self: &Rc<Self>, zoom: Zoom) {
        self.zoom.set(zoom);
        if self.strip_visible() {
            self.reflow_strip();
            self.schedule_strip();
        } else {
            self.resize_page();
        }
    }

    fn switch_pdf_layout(self: &Rc<Self>, continuous: bool) {
        let Some(pager) = self.pager.get() else {
            return;
        };
        if continuous == self.strip_visible() {
            return;
        }
        self.browsing.set(false);
        if continuous {
            if let Some(texture) = self.picture.paintable().and_downcast::<gdk::Texture>() {
                self.show_strip(pager, None, texture);
            }
        } else {
            let texture = self.strip.current_texture(pager.page);
            self.strip.reset();
            self.paper.set_visible_child_name("page");
            if let Some(texture) = texture {
                self.present_texture(&texture);
                self.preview_scroll.vadjustment().set_value(0.0);
                self.mark_layer.queue_draw();
            } else {
                self.request_single_page(pager, pager.page, None);
            }
        }
        self.update_pager();
    }

    fn configure_pdf_input(self: &Rc<Self>) {
        for scroll in [&self.preview_scroll, &self.strip.scroll] {
            let wheel = gtk::EventControllerScroll::new(
                gtk::EventControllerScrollFlags::VERTICAL
                    | gtk::EventControllerScrollFlags::DISCRETE,
            );
            wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            wheel.connect_scroll(move |controller, _, dy| {
                if controller
                    .current_event_state()
                    .contains(gdk::ModifierType::CONTROL_MASK)
                    && let Some(editor) = weak.upgrade()
                {
                    if dy != 0.0 {
                        editor.step_zoom(if dy < 0.0 { 1.1 } else { 1.0 / 1.1 });
                    }
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            scroll.add_controller(wheel);
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let weak = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, modifiers| {
                let Some(editor) = weak.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let control = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
                if key == gdk::Key::F3
                    && editor.step_pdf_match(modifiers.contains(gdk::ModifierType::SHIFT_MASK))
                {
                    return glib::Propagation::Stop;
                }
                if control {
                    match key {
                        gdk::Key::plus | gdk::Key::equal => editor.step_zoom(1.25),
                        gdk::Key::minus => editor.step_zoom(0.8),
                        gdk::Key::_0 => editor.change_zoom(Zoom::Scale(1.0)),
                        _ => return glib::Propagation::Proceed,
                    }
                } else {
                    let Some(pager) = editor.pager.get() else {
                        return glib::Propagation::Proceed;
                    };
                    let page = match key {
                        gdk::Key::Left => pager.page.saturating_sub(1),
                        gdk::Key::Right => pager.page + 1,
                        gdk::Key::Home => 1,
                        gdk::Key::End => pager.count,
                        _ => return glib::Propagation::Proceed,
                    };
                    editor.browse(page);
                }
                glib::Propagation::Stop
            });
            scroll.add_controller(keys);
        }
    }

    fn resize_page(&self) {
        let Some(page) = self.picture.paintable() else {
            return;
        };
        let scale = self.single_scale();
        self.zoom_button
            .set_label(&format!("{:.0}%", scale * 100.0));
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

fn page_position(
    picture: &gtk::Picture,
    page: &gdk::Paintable,
    x: f64,
    y: f64,
) -> Option<(f64, f64)> {
    let image_width = f64::from(page.intrinsic_width());
    let image_height = f64::from(page.intrinsic_height());
    let width = f64::from(picture.width());
    let height = f64::from(picture.height());
    if image_width <= 0.0 || image_height <= 0.0 || width <= 0.0 || height <= 0.0 {
        return None;
    }
    let scale = (width / image_width).min(height / image_height);
    let x = (x - (width - image_width * scale) / 2.0) / scale;
    let y = (y - (height - image_height * scale) / 2.0) / scale;
    ((0.0..image_width).contains(&x) && (0.0..image_height).contains(&y)).then_some((x, y))
}

impl Drop for Editor {
    fn drop(&mut self) {
        if let Some(about) = self.about.take() {
            about.destroy();
        }
        self.cancel_prewarm();
        if let Some(timer) = self.recovery_timer.get_mut().take() {
            timer.remove();
        }
        if let Some(timer) = self.debounce.get_mut().take() {
            timer.source.remove();
        }
        if let Some(timer) = self.spell_timer.get_mut().take() {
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
    button.update_property(&[gtk::accessible::Property::Label(tooltip)]);
    button.add_css_class("flat");
    button
}

fn source_text(buffer: &impl IsA<gtk::TextBuffer>) -> glib::GString {
    buffer.text(&buffer.start_iter(), &buffer.end_iter(), true)
}

fn trace_interval(enabled: bool, stage: &str, started: Instant) {
    if enabled {
        eprintln!(
            "scrip-timing {}",
            serde_json::json!({"stage": stage, "ms": started.elapsed().as_micros() as f64 / 1000.0})
        );
    }
}

fn connection_error(message: String) -> BuildError {
    BuildError::new(Stage::Runner, ErrorCode::IsolationUnavailable, message)
}
