use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};
use hlatex::model::Location;
use sourceview::prelude::ViewExt;

use super::preview_tools::Problems;
use super::{
    Editor, EngineMessage, PreviewScope, Project, ProjectFiles, source_text, trace_interval,
};
use crate::engine::indexable_path;
use crate::navigation::{self, Choice, Destination, History, Outline, Recent, RecentPdf};
use crate::project_index::Index;

pub(super) struct Navigation {
    pub outline: Outline,
    pub problems: Problems,
    pub index: Rc<RefCell<Index>>,
    pub panel: gtk::Stack,
    pub switcher: gtk::StackSwitcher,
    pub recent_menu: gio::Menu,
    history: RefCell<History>,
    serial: Cell<u64>,
    changed: RefCell<BTreeSet<String>>,
    pending: RefCell<BTreeMap<String, u64>>,
    index_edit: Cell<u64>,
    index_epoch: Cell<u64>,
    indexing: Cell<bool>,
    update: RefCell<Option<glib::SourceId>>,
    refresh: RefCell<Option<glib::SourceId>>,
    save_position: RefCell<Option<glib::SourceId>>,
    monitors: RefCell<BTreeMap<PathBuf, gio::FileMonitor>>,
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
        let navigation = Self {
            outline,
            problems,
            index: Rc::default(),
            panel,
            switcher,
            recent_menu: gio::Menu::new(),
            history: RefCell::new(History::load()),
            serial: Cell::new(0),
            changed: RefCell::default(),
            pending: RefCell::default(),
            index_edit: Cell::new(0),
            index_epoch: Cell::new(0),
            indexing: Cell::new(false),
            update: RefCell::default(),
            refresh: RefCell::default(),
            save_position: RefCell::default(),
            monitors: RefCell::default(),
        };
        navigation.refresh_recent_menu();
        navigation
    }

    fn clear(&self) {
        for timer in [&self.update, &self.refresh] {
            if let Some(id) = timer.take() {
                id.remove();
            }
        }
        self.monitors.borrow_mut().clear();
        self.index_epoch.set(self.index_epoch.get() + 1);
        self.indexing.set(false);
        self.pending.borrow_mut().clear();
        self.changed.borrow_mut().clear();
        self.index.replace(Index::default());
        self.outline.populate(Vec::new());
    }

    pub fn recent(&self, root: &Path) -> Option<Recent> {
        self.history.borrow().recent(root).cloned()
    }

    fn refresh_recent_menu(&self) {
        let history = self.history.borrow();
        let projects: Vec<_> = history
            .available()
            .map(|recent| (recent, recent.name()))
            .collect();
        self.recent_menu.remove_all();
        for (recent, name) in &projects {
            let label = if projects.iter().filter(|(_, other)| other == name).count() > 1 {
                format!("{name} · {}", recent.root.display())
            } else {
                name.clone()
            };
            let item = gio::MenuItem::new(Some(&label), None);
            item.set_action_and_target_value(
                Some("win.open-recent-project"),
                Some(&gio::File::for_path(&recent.root).uri().to_variant()),
            );
            self.recent_menu.append_item(&item);
        }
        if projects.is_empty() {
            self.recent_menu.append(Some("No recent projects"), None);
        }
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
        let root = project.directory.join(&project.root);
        let mut history = self.navigation.history.borrow_mut();
        let order_changed = history
            .entries()
            .next()
            .is_none_or(|recent| recent.root != root);
        let pdf = self
            .pager
            .get()
            .filter(|pager| !pager.draft)
            .zip(self.verified_source.get())
            .map(|(pager, snapshot)| RecentPdf {
                snapshot,
                page: pager.page,
                secondary: pager.scope == PreviewScope::Secondary,
            })
            .or_else(|| history.recent(&root).and_then(|recent| recent.pdf));
        let recorded = history.record(Recent {
            root,
            file: path.clone(),
            line: cursor.line() as u32 + 1,
            column: cursor.line_offset() as u32 + 1,
            pdf,
        });
        drop(history);
        if order_changed && recorded.is_ok() {
            self.navigation.refresh_recent_menu();
        }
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

    pub(super) fn start_project_index(self: &Rc<Self>, project: Project, files: ProjectFiles) {
        self.navigation.clear();
        self.scan_project(project, Some(files));
    }

    fn scan_project(&self, project: Project, files: Option<ProjectFiles>) {
        let serial = self.navigation.serial.get() + 1;
        self.navigation.serial.set(serial);
        let events = self.events.clone();
        self.runtime.spawn_blocking(move || {
            let files = match files {
                Some(files) => files,
                None => match project.files() {
                    Ok(files) => files,
                    Err(_) => return,
                },
            };
            let index = Index::scan(&project.directory, &files.sources);
            let _ = events.send(EngineMessage::IndexScanned(serial, files, index));
        });
    }

    pub(super) fn index_scanned(self: &Rc<Self>, serial: u64, files: ProjectFiles, index: Index) {
        if self.navigation.serial.get() != serial {
            return;
        }
        self.navigation
            .index
            .borrow_mut()
            .merge_scan(index, &self.navigation.changed.borrow());
        if *self.rows.borrow() != files.sources {
            self.files.populate(&files.sources);
            if let Some(path) = self.workspace.borrow().active.as_deref() {
                self.files.select(path);
            }
        }
        if let Some(project) = self.workspace.borrow().project.as_ref() {
            self.watch_project_files(project, &files.directories);
        }
        self.rows.replace(files.sources);
        self.update_outline();
    }

    fn watch_project_files(self: &Rc<Self>, project: &Project, directories: &BTreeSet<PathBuf>) {
        let mut monitors = self.navigation.monitors.borrow_mut();
        monitors.retain(|path, monitor| directories.contains(path) && !monitor.is_cancelled());
        for path in directories {
            if monitors.contains_key(path) {
                continue;
            }
            let file = gio::File::for_path(project.directory.join(path));
            if let Ok(monitor) =
                file.monitor_directory(gio::FileMonitorFlags::WATCH_MOVES, gio::Cancellable::NONE)
            {
                let weak = Rc::downgrade(self);
                let project = project.clone();
                monitor.connect_changed(move |_, file, other, event| {
                    if let Some(editor) = weak.upgrade() {
                        editor.project_input_changed(&project, file, other, event);
                    }
                });
                monitors.insert(path.clone(), monitor);
            }
        }
    }

    fn project_input_changed(
        self: &Rc<Self>,
        project: &Project,
        file: &gio::File,
        other: Option<&gio::File>,
        event: gio::FileMonitorEvent,
    ) {
        use gio::FileMonitorEvent::{
            ChangesDoneHint, Created, Deleted, MovedIn, MovedOut, Renamed,
        };

        if !matches!(
            event,
            ChangesDoneHint | Created | Deleted | MovedIn | MovedOut | Renamed
        ) {
            return;
        }
        let paths: Vec<_> = [Some(file), other]
            .into_iter()
            .flatten()
            .filter_map(gio::File::path)
            .filter_map(|path| {
                path.strip_prefix(&project.directory)
                    .ok()
                    .map(Path::to_path_buf)
            })
            .filter(|path| !path.as_os_str().is_empty() && project.includes(path))
            .collect();
        let changed_input = {
            let workspace = self.workspace.borrow();
            if workspace
                .project
                .as_ref()
                .is_none_or(|current| current.scope != project.scope)
            {
                return;
            }
            // Open buffers have their own monitors and reconcile disk changes separately.
            paths.iter().any(|path| {
                path.to_str()
                    .is_some_and(|path| !workspace.documents.contains_key(path))
            })
        };
        let directory_changed = event != ChangesDoneHint
            && paths.iter().any(|path| {
                self.navigation.monitors.borrow().contains_key(path)
                    || std::fs::symlink_metadata(project.directory.join(path))
                        .is_ok_and(|info| info.is_dir())
            });
        if directory_changed {
            // A replacement may have the same path but a different inotify watch.
            self.navigation
                .monitors
                .borrow_mut()
                .retain(|watched, _| !paths.iter().any(|path| watched.starts_with(path)));
        }
        if directory_changed || paths.iter().any(|path| indexable_path(path)) {
            self.schedule_index_scan(&project.scope);
        }
        if changed_input {
            self.source_preview_changed(Duration::from_millis(250));
        }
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
        let navigation = &self.navigation;
        let edit = navigation.index_edit.get() + 1;
        navigation.index_edit.set(edit);
        navigation.changed.borrow_mut().insert(path.into());
        navigation.pending.borrow_mut().insert(path.into(), edit);
        self.schedule_index_update();
    }

    fn schedule_index_update(self: &Rc<Self>) {
        let navigation = &self.navigation;
        if navigation.indexing.get()
            || navigation.update.borrow().is_some()
            || navigation.pending.borrow().is_empty()
        {
            return;
        }
        let weak = Rc::downgrade(self);
        navigation.update.replace(Some(glib::timeout_add_local_once(
            Duration::from_millis(125),
            move || {
                if let Some(editor) = weak.upgrade() {
                    editor.navigation.update.take();
                    editor.parse_index_updates();
                }
            },
        )));
    }

    fn parse_index_updates(self: &Rc<Self>) {
        let copying = self.trace_previews.then(Instant::now);
        let mut stamps = BTreeMap::new();
        let mut texts = Vec::new();
        let navigation = &self.navigation;
        {
            let workspace = self.workspace.borrow();
            navigation.pending.borrow_mut().retain(|path, &mut stamp| {
                let Some(document) = workspace.documents.get(path) else {
                    return false;
                };
                stamps.insert(path.clone(), (stamp, document.buffer.clone()));
                let text = if document.buffer.char_count() as usize > crate::project_index::MAX_FILE
                {
                    Default::default()
                } else {
                    source_text(&document.buffer)
                };
                texts.push((path.clone(), text));
                true
            });
        }
        if let Some(copying) = copying {
            trace_interval(true, "gtk.index_snapshot", copying);
        }
        if texts.is_empty() {
            return;
        }
        navigation.indexing.set(true);
        let epoch = navigation.index_epoch.get();
        let trace = self.trace_previews;
        let parse = self.runtime.spawn_blocking(move || {
            let started = Instant::now();
            let mut index = Index::default();
            for (path, text) in texts {
                index.update(&path, &text);
            }
            trace_interval(trace, "editor.index_parse", started);
            index
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let result = parse.await;
            let Some(editor) = weak
                .upgrade()
                .filter(|editor| editor.navigation.index_epoch.get() == epoch)
            else {
                return;
            };
            let navigation = &editor.navigation;
            navigation.indexing.set(false);
            if let Ok(parsed) = result {
                let applying = editor.trace_previews.then(Instant::now);
                {
                    let workspace = editor.workspace.borrow();
                    let mut pending = navigation.pending.borrow_mut();
                    navigation.index.borrow_mut().merge_updates(parsed, |path| {
                        let (stamp, buffer) = &stamps[path];
                        if pending.get(path) != Some(stamp) {
                            return false;
                        }
                        pending.remove(path);
                        workspace
                            .documents
                            .get(path)
                            .is_some_and(|doc| &doc.buffer == buffer)
                    });
                }
                editor.update_outline();
                if let Some(applying) = applying {
                    trace_interval(true, "gtk.index_apply", applying);
                }
                editor.schedule_index_update();
            }
        });
    }

    fn flush_index(&self) {
        let pending = self.navigation.pending.take();
        if pending.is_empty() {
            return;
        }
        let workspace = self.workspace.borrow();
        let mut index = self.navigation.index.borrow_mut();
        for (path, _) in pending {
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
        for recent in self.navigation.history.borrow().available() {
            choices.push(Choice {
                name: recent.name(),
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
            ("Build PDF", "preview", true),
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
                Destination::Project(path) => editor.open_recent_project(path.clone()),
            }
        });
    }

    pub(super) fn open_recent_project(self: &Rc<Self>, path: PathBuf) {
        if self.exporting.get()
            || self
                .workspace
                .borrow()
                .project
                .as_ref()
                .is_some_and(|project| project.directory.join(&project.root) == path)
        {
            return;
        }
        if !path.is_file() {
            self.navigation.refresh_recent_menu();
            self.report(
                format!("This recent project is unavailable. {}", path.display()),
                None,
            );
            return;
        }
        self.confirm_unsaved(move |editor| editor.open_project(&path));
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
