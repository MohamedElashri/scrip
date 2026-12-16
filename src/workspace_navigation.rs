use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};
use hlatex::model::Location;
use sourceview::prelude::ViewExt;

use super::preview_tools::Problems;
use super::{Editor, EngineMessage, Project, source_text};
use crate::navigation::{self, Choice, Destination, History, Outline, Recent};
use crate::project_index::Index;

pub(super) struct Navigation {
    pub outline: Outline,
    pub problems: Problems,
    pub index: Rc<RefCell<Index>>,
    pub panel: gtk::Stack,
    pub switcher: gtk::StackSwitcher,
    history: RefCell<History>,
    serial: Cell<u64>,
    changed: RefCell<BTreeSet<String>>,
    pending: RefCell<BTreeSet<String>>,
    update: RefCell<Option<glib::SourceId>>,
    refresh: RefCell<Option<glib::SourceId>>,
    save_position: RefCell<Option<glib::SourceId>>,
    monitors: RefCell<Vec<gio::FileMonitor>>,
}

impl Navigation {
    pub fn new(files: &gtk::ListView) -> Self {
        let outline = Outline::new();
        let problems = Problems::new();
        let panel = gtk::Stack::new();
        for (name, title, view) in [
            ("files", "Files", files),
            ("outline", "Outline", &outline.view),
        ] {
            let scroll = gtk::ScrolledWindow::builder()
                .child(view)
                .vexpand(true)
                .min_content_width(170)
                .hscrollbar_policy(gtk::PolicyType::Never)
                .build();
            panel.add_titled(&scroll, Some(name), title);
        }
        let scroll = gtk::ScrolledWindow::builder()
            .child(&problems.view)
            .vexpand(true)
            .min_content_width(170)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .build();
        panel.add_titled(&scroll, Some("problems"), "Problems");
        panel.set_vexpand(true);
        let switcher = gtk::StackSwitcher::builder()
            .stack(&panel)
            .halign(gtk::Align::Center)
            .build();
        Self {
            outline,
            problems,
            index: Rc::default(),
            panel,
            switcher,
            history: RefCell::new(History::load()),
            serial: Cell::new(0),
            changed: RefCell::default(),
            pending: RefCell::default(),
            update: RefCell::default(),
            refresh: RefCell::default(),
            save_position: RefCell::default(),
            monitors: RefCell::default(),
        }
    }

    fn clear(&self) {
        for timer in [&self.update, &self.refresh] {
            if let Some(id) = timer.take() {
                id.remove();
            }
        }
        self.monitors.borrow_mut().clear();
        self.pending.borrow_mut().clear();
        self.changed.borrow_mut().clear();
        self.index.replace(Index::default());
        self.outline.populate(Vec::new());
    }

    pub fn position(&self, root: &Path) -> Option<Location> {
        self.history.borrow().position(root)
    }
}

impl Drop for Navigation {
    fn drop(&mut self) {
        for timer in [&mut self.update, &mut self.refresh, &mut self.save_position] {
            if let Some(id) = timer.get_mut().take() {
                id.remove();
            }
        }
    }
}

impl Editor {
    pub(super) fn configure_navigation(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.navigation
            .outline
            .view
            .connect_activate(move |_, index| {
                if let Some(editor) = weak.upgrade()
                    && let Some(location) = editor.navigation.outline.location(index)
                {
                    editor.navigate(&location);
                }
            });
        let weak = Rc::downgrade(self);
        self.navigation
            .panel
            .connect_visible_child_name_notify(move |stack| {
                if stack.visible_child_name().as_deref() == Some("outline")
                    && let Some(editor) = weak.upgrade()
                {
                    editor.update_outline();
                }
            });
    }

    pub(super) fn remember_position(&self) {
        if let Some(timer) = self.navigation.save_position.take() {
            timer.remove();
        }
        let workspace = self.workspace.borrow();
        let (Some(project), Some(path)) = (&workspace.project, &workspace.active) else {
            return;
        };
        let buffer = &workspace.documents[path].buffer;
        let cursor = buffer.iter_at_mark(&buffer.get_insert());
        let _ = self.navigation.history.borrow_mut().record(Recent {
            root: project.directory.join(&project.root),
            file: path.clone(),
            line: cursor.line() as u32 + 1,
            column: cursor.line_offset() as u32 + 1,
        });
    }

    pub(super) fn schedule_position(self: &Rc<Self>) {
        if self.navigation.save_position.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.navigation
            .save_position
            .replace(Some(glib::timeout_add_local_once(
                Duration::from_millis(650),
                move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.navigation.save_position.take();
                        editor.remember_position();
                    }
                },
            )));
    }

    pub(super) fn start_project_index(self: &Rc<Self>, project: Project, paths: Vec<String>) {
        self.navigation.clear();
        self.scan_project(project, Some(paths));
    }

    fn scan_project(&self, project: Project, paths: Option<Vec<String>>) {
        let serial = self.navigation.serial.get() + 1;
        self.navigation.serial.set(serial);
        let events = self.events.clone();
        self.runtime.spawn_blocking(move || {
            let paths = match paths {
                Some(paths) => paths,
                None => match project.files() {
                    Ok(paths) => paths,
                    Err(_) => return,
                },
            };
            let index = Index::scan(&project.directory, &paths);
            let _ = events.send(EngineMessage::IndexScanned(serial, paths, index));
        });
    }

    pub(super) fn index_scanned(self: &Rc<Self>, serial: u64, paths: Vec<String>, index: Index) {
        if self.navigation.serial.get() != serial {
            return;
        }
        self.flush_index();
        self.navigation
            .index
            .borrow_mut()
            .merge_scan(index, &self.navigation.changed.borrow());
        let files_changed = *self.rows.borrow() != paths;
        if files_changed {
            self.files.populate(&paths);
            if let Some(path) = self.workspace.borrow().active.as_deref() {
                self.files.select(path);
            }
        }
        if (files_changed || self.navigation.monitors.borrow().is_empty())
            && let Some(project) = self.workspace.borrow().project.as_ref()
        {
            self.watch_project_files(project, &paths);
        }
        self.rows.replace(paths);
        self.update_outline();
    }

    fn watch_project_files(self: &Rc<Self>, project: &Project, paths: &[String]) {
        let mut directories = BTreeSet::from([PathBuf::new()]);
        for path in paths {
            directories.extend(Path::new(path).ancestors().skip(1).map(Path::to_path_buf));
        }
        let mut monitors = Vec::new();
        for path in directories {
            let file = gio::File::for_path(project.directory.join(path));
            if let Ok(monitor) =
                file.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            {
                let weak = Rc::downgrade(self);
                let scope = project.scope.clone();
                monitor.connect_changed(move |_, file, other, event| {
                    if let Some(editor) = weak.upgrade()
                        && (other
                            .into_iter()
                            .chain([file])
                            .any(|file| file.basename().as_deref().is_some_and(indexable_path))
                            || matches!(
                                event,
                                gio::FileMonitorEvent::Created | gio::FileMonitorEvent::MovedIn
                            ) && file.query_file_type(
                                gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
                                gio::Cancellable::NONE,
                            ) == gio::FileType::Directory)
                        && matches!(
                            event,
                            gio::FileMonitorEvent::ChangesDoneHint
                                | gio::FileMonitorEvent::Created
                                | gio::FileMonitorEvent::Deleted
                                | gio::FileMonitorEvent::MovedIn
                                | gio::FileMonitorEvent::MovedOut
                                | gio::FileMonitorEvent::Renamed
                        )
                    {
                        editor.schedule_index_scan(&scope);
                    }
                });
                monitors.push(monitor);
            }
        }
        self.navigation.monitors.replace(monitors);
    }

    fn schedule_index_scan(self: &Rc<Self>, scope: &str) {
        let Some(project) = self
            .workspace
            .try_borrow()
            .ok()
            .and_then(|workspace| workspace.project.clone())
        else {
            return;
        };
        if project.scope != scope {
            return;
        }
        if let Some(timer) = self.navigation.refresh.take() {
            timer.remove();
        }
        let weak = Rc::downgrade(self);
        self.navigation
            .refresh
            .replace(Some(glib::timeout_add_local_once(
                Duration::from_millis(250),
                move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.navigation.refresh.take();
                        editor.scan_project(project, None);
                    }
                },
            )));
    }

    pub(super) fn queue_index_update(self: &Rc<Self>, path: &str) {
        self.navigation.changed.borrow_mut().insert(path.into());
        self.navigation.pending.borrow_mut().insert(path.into());
        if self.navigation.update.borrow().is_some() {
            return;
        }
        let weak = Rc::downgrade(self);
        self.navigation
            .update
            .replace(Some(glib::timeout_add_local_once(
                Duration::from_millis(125),
                move || {
                    if let Some(editor) = weak.upgrade() {
                        editor.navigation.update.take();
                        editor.flush_index();
                        editor.update_outline();
                    }
                },
            )));
    }

    fn flush_index(&self) {
        let pending = self.navigation.pending.take();
        if pending.is_empty() {
            return;
        }
        let workspace = self.workspace.borrow();
        let mut index = self.navigation.index.borrow_mut();
        for path in pending {
            if let Some(doc) = workspace.documents.get(&path) {
                index.update(&path, &source_text(&doc.buffer));
            }
        }
    }

    fn update_outline(&self) {
        if self.navigation.panel.visible_child_name().as_deref() == Some("outline")
            && let Some(project) = &self.workspace.borrow().project
        {
            self.navigation
                .outline
                .populate(self.navigation.index.borrow().outline(&project.root));
        }
    }

    pub(super) fn quick_open(self: &Rc<Self>) {
        self.flush_index();
        let mut choices = Vec::new();
        for recent in self.navigation.history.borrow().entries() {
            let name = recent
                .root
                .parent()
                .and_then(Path::file_name)
                .unwrap_or_default()
                .to_string_lossy();
            choices.push(Choice {
                name: name.into_owned(),
                detail: recent.root.display().to_string(),
                destination: Destination::Project(recent.root.clone()),
            });
        }
        for path in self.rows.borrow().iter() {
            let name = path.rsplit('/').next().unwrap_or(path).to_owned();
            choices.push(Choice {
                name,
                detail: path.clone(),
                destination: Destination::Source(Location {
                    path: path.clone(),
                    line: None,
                    column: None,
                }),
            });
        }
        choices.extend(self.navigation.index.borrow().symbols().map(Choice::source));
        choices.push(Choice {
            name: "Open another project…".into(),
            detail: String::new(),
            destination: Destination::ChooseProject,
        });
        for (name, action, project_only) in [
            ("New Project", "new-project", false),
            ("Open Project Folder", "open-folder", false),
            ("Project Settings", "project-settings", true),
            ("New Source File", "new-file", true),
            ("Find in Project", "find-project", true),
            ("Show Problems", "problems", true),
            ("Find in PDF", "find-pdf", true),
            ("Export PDF", "export", true),
            ("Open Verified PDF in Viewer", "open-verified-pdf", true),
            ("Document Spelling", "document-spelling", true),
        ] {
            if !project_only || self.workspace.borrow().project.is_some() {
                choices.push(Choice {
                    name: name.into(),
                    detail: String::new(),
                    destination: Destination::Command(action),
                });
            }
        }
        let weak = Rc::downgrade(self);
        navigation::quick_open(&self.window, choices, move |destination| {
            let Some(editor) = weak.upgrade() else { return };
            match destination {
                Destination::Source(location) => editor.navigate(location),
                Destination::ChooseProject => editor.choose_project(),
                Destination::Command(action) => {
                    let _ = gtk::prelude::WidgetExt::activate_action(
                        &editor.window,
                        &format!("win.{action}"),
                        None,
                    );
                }
                Destination::Project(path) => {
                    if editor.exporting.get()
                        || editor
                            .workspace
                            .borrow()
                            .project
                            .as_ref()
                            .is_some_and(|project| project.directory.join(&project.root) == *path)
                    {
                        return;
                    }
                    let path = path.clone();
                    editor.confirm_unsaved(move |editor| editor.open_project(&path));
                }
            }
        });
    }

    pub(super) fn show_completion(&self) {
        let buffer = self.source.buffer();
        if self.source.is_editable()
            && !buffer.has_selection()
            && crate::completion::at_cursor(&buffer).is_some()
            && self.source.grab_focus()
        {
            self.flush_index();
            self.source.completion().emit_show();
        }
    }

    pub(super) fn goto_definition(self: &Rc<Self>) {
        self.flush_index();
        let buffer = self.source.buffer();
        let Some(key) = crate::completion::at_cursor(&buffer) else {
            return;
        };
        let text = buffer.text(&key.start, &key.end, false);
        let location = self
            .navigation
            .index
            .borrow()
            .symbols()
            .find(|symbol| symbol.kind == key.kind && symbol.name == text)
            .map(|symbol| symbol.location.clone());
        if let Some(location) = location {
            self.navigate(&location);
        } else if !text.is_empty() {
            self.status
                .set_text(&format!("Definition not found for {text}"));
        }
    }

    fn navigate(self: &Rc<Self>, location: &Location) {
        self.jump_to_location(location);
        if location.path.ends_with(".tex")
            && self.live.is_active()
            && self.workspace.borrow().active.as_deref() == Some(&location.path)
            && !self.workspace.borrow().documents[&location.path].conflicted
        {
            self.queue_preview_with_prewarm(true, Duration::ZERO, true);
        }
    }
}

fn indexable_path(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("tex" | "sty" | "cls" | "bib")
    )
}
