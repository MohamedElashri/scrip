use std::rc::Rc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::gio;
use hlatex::model::Sha256Digest;

use super::{Document, Editor, Project, source_text, trace_interval};
use crate::project_search::{self, Inputs, Plan};

impl Editor {
    pub(super) fn configure_file_menu(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.files
            .connect_context(move |path, directory, anchor, x, y| {
                let popover = gtk::Popover::new();
                popover.set_has_arrow(false);
                popover.set_parent(anchor);
                popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
                let list = gtk::Box::new(gtk::Orientation::Vertical, 0);
                let folder = if directory {
                    format!("{path}/")
                } else {
                    path.rsplit_once('/')
                        .map_or(String::new(), |(parent, _)| format!("{parent}/"))
                };
                let create = gtk::Button::with_label("New Source File…");
                create.add_css_class("flat");
                create.connect_clicked({
                    let popover = popover.downgrade();
                    let weak = weak.clone();
                    move |_| {
                        if let Some(popover) = popover.upgrade() {
                            popover.popdown();
                        }
                        if let Some(editor) = weak.upgrade() {
                            editor.project_file_dialog(None, &folder);
                        }
                    }
                });
                list.append(&create);
                if !directory {
                    let rename = gtk::Button::with_label("Rename or Move…");
                    rename.add_css_class("flat");
                    rename.connect_clicked({
                        let popover = popover.downgrade();
                        let weak = weak.clone();
                        let path = path.to_owned();
                        move |_| {
                            if let Some(popover) = popover.upgrade() {
                                popover.popdown();
                            }
                            if let Some(editor) = weak.upgrade() {
                                editor.project_file_dialog(Some(path.clone()), "");
                            }
                        }
                    });
                    list.append(&rename);
                }
                popover.set_child(Some(&list));
                popover.connect_closed(|popover| popover.unparent());
                popover.popup();
            });
    }

    pub(super) fn find_in_project(self: &Rc<Self>) {
        let Some(project) = self.workspace.borrow().project.clone() else {
            self.status.set_text("Open a project to search its sources");
            return;
        };
        let weak = Rc::downgrade(self);
        let scope = project.scope.clone();
        project_search::present(
            &self.window,
            &self.runtime,
            {
                let weak = weak.clone();
                let scope = scope.clone();
                move || {
                    let editor = weak.upgrade()?;
                    let workspace = editor.workspace.borrow();
                    let project = workspace
                        .project
                        .as_ref()
                        .filter(|project| project.scope == scope)?;
                    Some(Inputs {
                        directory: project.directory.clone(),
                        paths: editor.rows.borrow().clone(),
                        buffers: workspace
                            .documents
                            .iter()
                            .map(|(path, doc)| (path.clone(), source_text(&doc.buffer).into()))
                            .collect(),
                    })
                }
            },
            {
                let weak = weak.clone();
                move |location| {
                    if let Some(editor) = weak.upgrade() {
                        editor.jump_to_location(location);
                    }
                }
            },
            move |plan| {
                weak.upgrade()
                    .ok_or("The project is closed.")?
                    .apply_replacements(&scope, plan)
            },
        );
    }

    fn apply_replacements(self: &Rc<Self>, scope: &str, plan: &Plan) -> Result<(), String> {
        let Some(replacement) = &plan.replacement else {
            return Ok(());
        };
        let mut staged = Vec::new();
        let mut targets = Vec::new();
        let project = {
            let workspace = self.workspace.borrow();
            let project = workspace
                .project
                .as_ref()
                .filter(|project| project.scope == scope)
                .ok_or("The project changed. Run the search again.")?;
            for (path, change) in &plan.files {
                let actual = project.directory.join(path);
                if actual.canonicalize().ok().as_ref() != Some(&actual) {
                    return Err(format!(
                        "{path} moved or is no longer a project file. Search again."
                    ));
                }
                let existing = workspace.documents.get(path);
                let pending = existing
                    .is_none()
                    .then(|| Self::load_document(project, path))
                    .transpose()?;
                let document = existing.or(pending.as_ref()).expect("validated document");
                if document.conflicted
                    || disk_changed(project, path, document)
                    || Sha256Digest::of(source_text(&document.buffer).as_bytes()) != change.expected
                {
                    return Err(format!(
                        "{path} changed. Review it and preview the replacements again."
                    ));
                }
                targets.push((document.buffer.clone(), &change.offsets));
                if let Some(pending) = pending {
                    staged.push((path.clone(), pending));
                }
            }
            project.clone()
        };
        for (path, mut document) in staged {
            self.connect_document(&project, &path, &mut document);
            self.workspace.borrow_mut().documents.insert(path, document);
        }
        self.batch_edit.set(true);
        for (buffer, offsets) in targets {
            buffer.begin_user_action();
            for &(start, end) in offsets.iter().rev() {
                let (mut start, mut end) =
                    (buffer.iter_at_offset(start), buffer.iter_at_offset(end));
                buffer.delete(&mut start, &mut end);
                buffer.insert(&mut start, replacement);
            }
            buffer.end_user_action();
        }
        self.batch_edit.set(false);
        self.schedule_spelling();
        self.schedule_recovery();
        self.source_preview_changed(Duration::ZERO);
        self.update_source_status();
        if self.manual_build.get().is_none() {
            self.status.set_text(&format!(
                "Replaced {} matches in {} files · Unsaved",
                plan.matches.len(),
                plan.files.len()
            ));
        }
        Ok(())
    }
}

fn disk_changed(project: &Project, path: &str, document: &Document) -> bool {
    let file = gio::File::for_path(project.directory.join(path));
    let etag = file
        .query_info(
            "etag::value",
            gio::FileQueryInfoFlags::NOFOLLOW_SYMLINKS,
            gio::Cancellable::NONE,
        )
        .ok()
        .and_then(|info| info.etag());
    etag.is_none() || etag != document.etag
}

use std::path::{Path, PathBuf};

use crate::engine::Connection;
use crate::project_options::{self, Options};

impl Editor {
    pub(super) fn active_connection(&self) -> Connection {
        self.project_engine.borrow().as_ref().map_or_else(
            || self.connection.clone(),
            |(connection, _)| connection.clone(),
        )
    }

    pub(super) fn choose_project_folder(self: &Rc<Self>) {
        self.choose_folder("Open Project Folder", |editor, directory| {
            editor.confirm_unsaved(move |editor| editor.open_project_folder(&directory));
        });
    }

    pub(super) fn choose_starter_folder(self: &Rc<Self>) {
        self.choose_folder("Choose a Parent Folder", |editor, parent| {
            editor.confirm_unsaved(move |editor| editor.show_starter(&parent));
        });
    }

    fn choose_folder(self: &Rc<Self>, title: &str, action: impl Fn(&Rc<Self>, PathBuf) + 'static) {
        if self.exporting.get() || self.chooser.borrow().is_some() {
            return;
        }
        let dialog = gtk::FileChooserNative::builder()
            .title(title)
            .transient_for(&self.window)
            .modal(true)
            .action(gtk::FileChooserAction::SelectFolder)
            .accept_label("Choose Folder")
            .build();
        self.show_chooser(dialog, action);
    }

    pub(super) fn open_project_folder(self: &Rc<Self>, path: &Path) {
        let candidates = path
            .canonicalize()
            .and_then(|path| project_options::root_candidates(&path).map(|roots| (path, roots)));
        let (directory, roots) = match candidates {
            Ok((_, roots)) if roots.is_empty() => {
                self.report(
                    "This folder has no top-level LaTeX source file.".into(),
                    None,
                );
                return;
            }
            Ok(value) => value,
            Err(error) => {
                self.report(error.to_string(), None);
                return;
            }
        };
        let preferred = Options::load(&directory)
            .ok()
            .and_then(|options| options.root)
            .filter(|root| roots.contains(root));
        if let Some(root) = preferred
            .as_ref()
            .or_else(|| (roots.len() == 1).then(|| &roots[0]))
        {
            self.open_project(&directory.join(root));
            return;
        }
        let (dialog, content, _) = form(&self.window, "Choose Main Source", "Open Project");
        let selection = gtk::ComboBoxText::new();
        for root in &roots {
            selection.append_text(root);
        }
        selection.set_active(Some(0));
        add_field(&content, "Main .tex file", &selection);
        let editor = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            dialog.close();
            if response == gtk::ResponseType::Accept
                && let Some(editor) = editor.upgrade()
                && let Some(root) = selection.active_text()
            {
                editor.open_project(&directory.join(root.as_str()));
            }
        });
        dialog.present();
    }

    fn show_starter(self: &Rc<Self>, parent: &Path) {
        let (dialog, content, status) = form(&self.window, "New LaTeX Project", "Create Project");
        let name = gtk::Entry::new();
        name.set_activates_default(true);
        let class = gtk::ComboBoxText::new();
        for (id, label) in [
            ("article", "Article"),
            ("report", "Report"),
            ("book", "Book"),
        ] {
            class.append(Some(id), label);
        }
        class.set_active(Some(0));
        add_field(&content, "Project name", &name);
        add_field(&content, "Template", &class);
        let editor = Rc::downgrade(self);
        let parent = parent.to_owned();
        dialog.connect_response(move |dialog, response| {
            if response != gtk::ResponseType::Accept {
                dialog.close();
                return;
            }
            let Some(editor) = editor.upgrade() else {
                return;
            };
            match project_options::create_starter(
                &parent,
                name.text().trim(),
                class.active_id().as_deref().unwrap_or("article"),
            ) {
                Ok(root) => {
                    dialog.close();
                    editor.open_project(&root);
                }
                Err(error) => status.set_text(&error.to_string()),
            }
        });
        dialog.present();
    }

    pub(super) fn show_project_settings(self: &Rc<Self>) {
        if self.exporting.get() {
            return;
        }
        let Some(project) = self.workspace.borrow().project.clone() else {
            self.status
                .set_text("Open a project to configure its settings");
            return;
        };
        let options = self.project_options.borrow().clone();
        let (dialog, content, status) = form(&self.window, "Project Settings", "Save Settings");
        let roots = gtk::ComboBoxText::new();
        match project_options::root_candidates(&project.directory) {
            Ok(candidates) => {
                for root in candidates {
                    roots.append(Some(&root), &root);
                }
            }
            Err(error) => status.set_text(&error.to_string()),
        }
        roots.set_active_id(Some(&project.root));
        add_field(&content, "Main .tex file", &roots);
        let profile = gtk::ComboBoxText::new();
        for (id, title) in [
            ("tl-xe-academic-1", "XeLaTeX Academic"),
            ("tl-xe-1", "XeLaTeX"),
            ("tl-pdf-1", "pdfLaTeX"),
            ("tl-pdf-biber-1", "pdfLaTeX with Biber"),
            ("tl-lua-1", "LuaLaTeX"),
        ] {
            profile.append(Some(id), title);
        }
        profile.set_active_id(Some(if self.connection.is_hosted() {
            options
                .profile
                .as_deref()
                .unwrap_or(self.connection.profile.id())
        } else {
            self.connection.profile.id()
        }));
        profile.set_sensitive(self.connection.is_hosted());
        add_field(&content, "Build profile", &profile);
        let runtime = gtk::Entry::builder()
            .placeholder_text("Use the configured runtime")
            .build();
        if let Some(path) = options
            .runtime
            .as_ref()
            .filter(|_| self.connection.is_hosted())
        {
            runtime.set_text(&path.to_string_lossy());
        }
        runtime.set_sensitive(self.connection.is_hosted());
        add_field(&content, "Pinned runtime path", &runtime);
        let language = gtk::Entry::builder()
            .placeholder_text("Off · example en_US")
            .build();
        language.set_text(options.dictionary.as_deref().unwrap_or(""));
        add_field(&content, "Default spelling dictionary", &language);
        let editor = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            if response != gtk::ResponseType::Accept {
                dialog.close();
                return;
            }
            let Some(editor) = editor.upgrade() else {
                return;
            };
            let Some(root) = roots.active_id() else {
                status.set_text("Choose an existing top-level LaTeX source.");
                return;
            };
            let mut revised = editor.project_options.borrow().clone();
            revised.root = Some(root.to_string());
            revised.profile = profile.active_id().map(|value| value.to_string());
            revised.runtime =
                (!runtime.text().trim().is_empty()).then(|| PathBuf::from(runtime.text().trim()));
            let language = language.text();
            let language = language.trim();
            if !crate::spelling::dictionary_code(language) {
                status.set_text("Enter a dictionary code such as en_US or leave the field empty.");
                return;
            }
            revised.dictionary = (!language.is_empty()).then(|| language.to_owned());
            if revised
                .runtime
                .as_ref()
                .is_some_and(|path| !path.is_absolute() || !path.exists())
            {
                status.set_text("Choose an existing absolute runtime path.");
                return;
            }
            let reopen = revised.root != options.root
                || revised.profile != options.profile
                || revised.runtime != options.runtime;
            let directory = project.directory.clone();
            dialog.close();
            let save = move |editor: &Rc<Editor>| {
                if let Err(error) = revised.save(&directory) {
                    editor.report(format!("Could not save project settings. {error}"), None);
                } else if reopen {
                    editor.open_project(&directory.join(root.as_str()));
                } else {
                    editor.project_options.replace(revised);
                    editor.schedule_spelling();
                    editor.status.set_text("Project settings saved");
                }
            };
            if reopen {
                editor.confirm_unsaved(save);
            } else {
                save(&editor);
            }
        });
        dialog.present();
    }

    pub(super) fn document_spelling(self: &Rc<Self>) {
        let workspace = self.workspace.borrow();
        let (Some(project), Some(path)) = (&workspace.project, &workspace.active) else {
            return;
        };
        let path = path.clone();
        let directory = project.directory.clone();
        let (dialog, content, status) = form(&self.window, "Document Spelling", "Apply");
        let language = gtk::Entry::builder()
            .placeholder_text("Project default · use off to disable")
            .activates_default(true)
            .build();
        let previous = self
            .project_options
            .borrow()
            .document_dictionaries
            .get(&path)
            .cloned()
            .unwrap_or_default();
        language.set_text(&previous);
        add_field(&content, "Dictionary code", &language);
        let weak = Rc::downgrade(self);
        dialog.connect_response(move |dialog, response| {
            if response != gtk::ResponseType::Accept {
                dialog.close();
                return;
            }
            let Some(editor) = weak.upgrade() else { return };
            let text = language.text();
            let text = text.trim();
            if !crate::spelling::dictionary_code(text) {
                status.set_text("Use a dictionary code such as en_GB or off.");
                return;
            }
            let mut options = editor.project_options.borrow().clone();
            if text.is_empty() {
                options.document_dictionaries.remove(&path);
            } else {
                options
                    .document_dictionaries
                    .insert(path.clone(), text.to_owned());
            }
            if let Err(error) = options.save(&directory) {
                status.set_text(&error.to_string());
                return;
            }
            editor.project_options.replace(options);
            editor.schedule_spelling();
            dialog.close();
        });
        dialog.present();
    }

    pub(super) fn schedule_spelling(self: &Rc<Self>) {
        if let Some(timer) = self.spell_timer.take() {
            timer.remove();
        }
        let serial = self.spell_serial.get() + 1;
        self.spell_serial.set(serial);
        let Some(path) = self.workspace.borrow().active.clone() else {
            return;
        };
        let options = self.project_options.borrow();
        let language = options
            .document_dictionaries
            .get(&path)
            .or(options.dictionary.as_ref());
        let Some(language) = language
            .filter(|language| *language != "off" && path.ends_with(".tex"))
            .cloned()
        else {
            let buffer = self.source.buffer();
            if let Some(tag) = buffer.tag_table().lookup(crate::spelling::TAG) {
                buffer.remove_tag(&tag, &buffer.start_iter(), &buffer.end_iter());
            }
            return;
        };
        let weak = Rc::downgrade(self);
        self.spell_timer
            .replace(Some(gtk::glib::timeout_add_local_once(
                Duration::from_millis(450),
                move || {
                    let Some(editor) = weak.upgrade() else { return };
                    editor.spell_timer.take();
                    let buffer = editor.source.buffer();
                    if buffer.char_count() as usize > crate::spelling::MAX_TEXT {
                        return;
                    }
                    let text = source_text(&buffer);
                    if text.len() > crate::spelling::MAX_TEXT {
                        return;
                    }
                    let task = editor
                        .runtime
                        .spawn_blocking(move || crate::spelling::check(&text, &language));
                    let weak = Rc::downgrade(&editor);
                    gtk::glib::spawn_future_local(async move {
                        let result = task.await;
                        let Some(editor) = weak
                            .upgrade()
                            .filter(|editor| editor.spell_serial.get() == serial)
                        else {
                            return;
                        };
                        match result {
                            Ok(Ok(ranges)) => {
                                let started = editor.trace_previews.then(Instant::now);
                                crate::spelling::mark(&editor.source.buffer(), &ranges);
                                if let Some(started) = started {
                                    trace_interval(true, "gtk.spelling_marks", started);
                                }
                            }
                            Ok(Err(message)) => editor.status.set_tooltip_text(Some(&message)),
                            Err(_) => {}
                        }
                    });
                },
            )));
    }

    pub(super) fn project_file_dialog(self: &Rc<Self>, from: Option<String>, directory: &str) {
        let Some(project) = self.workspace.borrow().project.clone() else {
            self.status.set_text("Open a project to manage its sources");
            return;
        };
        if self.exporting.get() {
            return;
        }
        let moved = from.is_some();
        let root_move = from.as_deref() == Some(&project.root);
        let (dialog, content, status) = form(
            &self.window,
            if moved {
                "Rename or Move Source"
            } else {
                "New Source File"
            },
            if root_move && self.is_dirty() {
                "Save All and Move"
            } else if moved {
                "Move File"
            } else {
                "Create File"
            },
        );
        let path = gtk::Entry::builder()
            .activates_default(true)
            .hexpand(true)
            .build();
        path.set_text(from.as_deref().unwrap_or(directory));
        if from.is_none() && !directory.is_empty() {
            path.set_position(-1);
        }
        add_field(&content, "Project-relative path", &path);
        let editor = Rc::downgrade(self);
        let destination_entry = path.clone();
        dialog.connect_response(move |dialog, response| {
            if response != gtk::ResponseType::Accept { dialog.close(); return; }
            let Some(editor) = editor.upgrade() else { return };
            let destination = destination_entry.text().trim().to_owned();
            if !project_options::source_path(&destination) || project.excluded.iter().any(|entry| {
                destination == *entry || destination.strip_prefix(entry).is_some_and(|suffix| suffix.starts_with('/'))
            }) || root_move && !project_options::root_name(&destination) {
                status.set_text("Enter a source path inside the project. Its destination folder must already exist.");
                return;
            }
            if from.as_deref() == Some(&destination) { dialog.close(); return; }
            if root_move && editor.is_dirty() && !editor.save_all() { return; }
            match editor.change_project_file(&project, from.as_deref(), &destination) {
                Ok(()) => dialog.close(),
                Err(error) => status.set_text(&error),
            }
        });
        dialog.present();
        path.grab_focus();
    }

    fn change_project_file(
        self: &Rc<Self>,
        project: &Project,
        from: Option<&str>,
        to: &str,
    ) -> Result<(), String> {
        if self
            .workspace
            .borrow()
            .project
            .as_ref()
            .is_none_or(|current| current.scope != project.scope)
        {
            return Err("The project changed. Open the file action again.".into());
        }
        let state = match from {
            Some(path) => {
                let workspace = self.workspace.borrow();
                workspace
                    .documents
                    .get(path)
                    .map(|document| {
                        if document.conflicted || disk_changed(project, path, document) {
                            return Err(format!(
                                "Review the disk changes to {path} before moving it."
                            ));
                        }
                        let cursor = document.buffer.iter_at_mark(&document.buffer.get_insert());
                        Ok((
                            document
                                .buffer
                                .is_modified()
                                .then(|| source_text(&document.buffer)),
                            cursor.offset(),
                        ))
                    })
                    .transpose()?
            }
            None => None,
        };
        if let Some(from) = from {
            project_options::move_source(&project.directory, from, to)
                .map_err(|error| error.to_string())?;
            let mut options = self.project_options.borrow_mut();
            if let Some(dictionary) = options.document_dictionaries.remove(from) {
                options.document_dictionaries.insert(to.into(), dictionary);
                let _ = options.save(&project.directory);
            }
        } else {
            project_options::new_source(&project.directory, to)
                .map_err(|error| error.to_string())?;
        }
        if from == Some(project.root.as_str()) {
            self.open_project(&project.directory.join(to));
            return Ok(());
        }
        let mut new_document = Self::load_document(project, to)?;
        if let Some((overlay, offset)) = state {
            if let Some(overlay) = overlay {
                new_document.buffer.set_text(&overlay);
                new_document.buffer.set_modified(true);
            }
            new_document
                .buffer
                .place_cursor(&new_document.buffer.iter_at_offset(offset));
        }
        self.connect_document(project, to, &mut new_document);
        {
            let mut workspace = self.workspace.borrow_mut();
            if let Some(from) = from {
                workspace.documents.remove(from);
            }
            workspace.documents.insert(to.into(), new_document);
        }
        self.refresh_project_files(project.clone())?;
        self.activate_document(to, true);
        self.schedule_recovery();
        if from.is_some() {
            self.source_preview_changed(Duration::ZERO);
        }
        if self.manual_build.get().is_none() {
            self.status.set_text(if from.is_some() {
                "Source moved · Review references to the original path"
            } else {
                "Source file created"
            });
        }
        Ok(())
    }

    fn refresh_project_files(self: &Rc<Self>, project: Project) -> Result<(), String> {
        let files = project.files()?;
        self.files.populate(&files.sources);
        self.rows.replace(files.sources.clone());
        self.start_project_index(project, files);
        let changed: Vec<_> = self
            .workspace
            .borrow()
            .documents
            .iter()
            .filter(|(_, file)| file.buffer.is_modified())
            .map(|(path, _)| path.clone())
            .collect();
        for path in changed {
            self.queue_index_update(&path);
        }
        Ok(())
    }
}

fn form(
    parent: &adw::ApplicationWindow,
    title: &str,
    accept: &str,
) -> (gtk::Dialog, gtk::Box, gtk::Label) {
    let dialog = gtk::Dialog::builder()
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .title(title)
        .default_width(480)
        .build();
    dialog.add_button("Cancel", gtk::ResponseType::Cancel);
    dialog
        .add_button(accept, gtk::ResponseType::Accept)
        .add_css_class("suggested-action");
    dialog.set_default_response(gtk::ResponseType::Accept);
    let content = dialog.content_area();
    content.set_spacing(12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    let fields = gtk::Box::new(gtk::Orientation::Vertical, 10);
    let status = gtk::Label::builder().wrap(true).xalign(0.0).build();
    status.add_css_class("dim-label");
    content.append(&fields);
    content.append(&status);
    (dialog, fields, status)
}

fn add_field(
    content: &gtk::Box,
    title: &str,
    field: &(impl IsA<gtk::Widget> + IsA<gtk::Accessible>),
) {
    let line = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let label = gtk::Label::builder()
        .xalign(0.0)
        .label(title)
        .mnemonic_widget(field)
        .build();
    field.update_property(&[gtk::accessible::Property::Label(title)]);
    line.append(&label);
    line.append(field);
    content.append(&line);
}
