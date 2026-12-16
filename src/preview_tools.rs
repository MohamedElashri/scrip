use std::cell::RefCell;
use std::fs::{self, DirBuilder};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use hlatex::build::BuildWarning;
use hlatex::model::{BuildError, Location};
use hlatex::service::{PdfMatch, client};

use super::{Editor, Pager};
use crate::navigation;

pub(super) struct Problems {
    pub view: gtk::ListBox,
    locations: RefCell<Vec<Option<Location>>>,
}

impl Problems {
    pub fn new() -> Self {
        let view = gtk::ListBox::new();
        view.add_css_class("file-list");
        let empty = gtk::Label::builder()
            .label("No build problems")
            .margin_top(12)
            .wrap(true)
            .build();
        empty.add_css_class("dim-label");
        view.set_placeholder(Some(&empty));
        Self {
            view,
            locations: RefCell::default(),
        }
    }

    pub fn location(&self, index: usize) -> Option<Location> {
        self.locations.borrow().get(index)?.clone()
    }

    pub fn clear(&self) {
        if !self.locations.borrow().is_empty() {
            navigation::clear(&self.view);
            self.locations.borrow_mut().clear();
        }
    }

    pub fn warnings(&self, warnings: Vec<BuildWarning>) {
        self.clear();
        for warning in warnings {
            self.push("Warning", &warning.message, warning.location);
        }
    }

    pub fn error(&self, error: &BuildError) {
        self.clear();
        self.push("Error", &error.message, error.location.clone());
        for detail in error
            .related
            .iter()
            .filter(|item| item.location.is_some())
            .take(24)
        {
            self.push("Error", &detail.message, detail.location.clone());
        }
    }

    fn push(&self, severity: &str, message: &str, location: Option<Location>) {
        let place = location.as_ref().map(|location| {
            location.line.map_or_else(
                || location.path.clone(),
                |line| format!("{}:{line}", location.path),
            )
        });
        let title = place.as_ref().map_or_else(
            || severity.to_owned(),
            |place| format!("{severity} · {place}"),
        );
        let row = gtk::ListBoxRow::new();
        let contents = navigation::row(&title, message);
        contents.set_tooltip_text(Some(message));
        row.set_activatable(location.is_some());
        row.set_child(Some(&contents));
        self.view.append(&row);
        self.locations.borrow_mut().push(location);
    }
}

pub(super) struct Marks {
    pager: Pager,
    selected: usize,
    hits: Vec<PdfMatch>,
}

impl Marks {
    pub fn has_page(&self, page: usize) -> bool {
        self.hits
            .iter()
            .any(|hit| hit.page == page && !hit.rectangles.is_empty())
    }
}

impl Editor {
    pub(super) fn configure_preview_tools(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.navigation
            .problems
            .view
            .connect_row_activated(move |_, row| {
                if let Some(editor) = weak.upgrade()
                    && let Some(location) =
                        editor.navigation.problems.location(row.index() as usize)
                {
                    editor.jump_to_location(&location);
                }
            });
        let weak = Rc::downgrade(self);
        self.mark_layer
            .set_draw_func(move |_, context, width, height| {
                if let Some(editor) = weak.upgrade()
                    && let Some(pager) = editor.pager.get()
                {
                    editor.paint_marks(context, pager.page, width, height);
                }
            });
    }

    pub(super) fn paint_marks(
        &self,
        context: &gtk::cairo::Context,
        page: usize,
        width: i32,
        height: i32,
    ) {
        let marks = self.marks.borrow();
        let (Some(pager), Some(marks)) = (self.pager.get(), marks.as_ref()) else {
            return;
        };
        if !marks.pager.same_document(pager) {
            return;
        }
        let picture = if self.strip_visible() {
            self.strip
                .current_texture(page)
                .map(|texture| texture.upcast())
        } else {
            self.picture.paintable()
        };
        let Some(picture) = picture else { return };
        let (w, h) = (
            f64::from(picture.intrinsic_width()),
            f64::from(picture.intrinsic_height()),
        );
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let scale = (f64::from(width) / w).min(f64::from(height) / h);
        let left = (f64::from(width) - w * scale) / 2.0;
        let top = (f64::from(height) - h * scale) / 2.0;
        for (index, hit) in marks
            .hits
            .iter()
            .enumerate()
            .filter(|(_, hit)| hit.page == page)
        {
            context.set_source_rgba(
                0.96,
                0.58,
                0.12,
                if index == marks.selected { 0.48 } else { 0.28 },
            );
            for rect in &hit.rectangles {
                context.rectangle(
                    left + rect.x * scale,
                    top + rect.y * scale,
                    rect.width * scale,
                    rect.height * scale,
                );
            }
            let _ = context.fill();
        }
    }

    pub(super) fn mark_search_hits(
        self: &Rc<Self>,
        pager: Pager,
        selected: &PdfMatch,
        hits: &[PdfMatch],
    ) {
        let selected = hits
            .iter()
            .position(|hit| hit.page == selected.page && hit.x == selected.x && hit.y == selected.y)
            .unwrap_or(0);
        self.marks.replace(Some(Marks {
            pager,
            selected,
            hits: hits.to_vec(),
        }));
        self.mark_layer.set_visible(true);
        self.mark_layer.queue_draw();
        self.schedule_strip();
    }

    pub(super) fn step_pdf_match(self: &Rc<Self>, backwards: bool) -> bool {
        let target = {
            let mut active = self.marks.borrow_mut();
            let Some(marks) = active.as_mut().filter(|marks| !marks.hits.is_empty()) else {
                return false;
            };
            let count = marks.hits.len();
            marks.selected = (marks.selected + if backwards { count - 1 } else { 1 }) % count;
            let hit = &marks.hits[marks.selected];
            (hit.page, hit.y)
        };
        self.mark_layer.queue_draw();
        self.browse_at(target.0, Some(target.1));
        true
    }

    pub(super) fn show_problems(self: &Rc<Self>) {
        self.sidebar_toggle.set_active(true);
        self.navigation.panel.set_visible_child_name("problems");
        self.navigation.problems.view.grab_focus();
    }

    pub(super) fn show_warnings(self: &Rc<Self>, pager: Pager) {
        let Some(project) = self.workspace.borrow().project.clone() else {
            return;
        };
        let engine = self.active_connection();
        let generation = self.generation.get();
        let task = self.runtime.spawn(async move {
            let socket = engine.ready().await.ok()?;
            client::verified_details(
                socket,
                &pager.scope.project(&project),
                pager.revision,
                pager.snapshot,
            )
            .await
            .ok()
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(Some(report)) = task.await else { return };
            if let Some(editor) = weak.upgrade().filter(|editor| {
                editor.generation.get() == generation
                    && editor
                        .pager
                        .get()
                        .is_some_and(|active| active.same_document(pager))
            }) {
                editor.navigation.problems.warnings(report.warnings);
            }
        });
    }

    pub(super) fn open_verified_in_viewer(self: &Rc<Self>) {
        let (Some(pager), Some(project)) = (
            self.pager.get().filter(|pager| !pager.draft),
            self.workspace.borrow().project.clone(),
        ) else {
            self.status
                .set_text("Verify the current document before opening its PDF");
            return;
        };
        let connection = self.active_connection();
        let generation = self.generation.get();
        let cache = glib::user_cache_dir().join("scrip/viewer");
        let task = self.runtime.spawn(async move {
            let socket = connection.ready().await?;
            let scope = pager.scope.project(&project);
            let report = client::verified_details(socket, &scope, pager.revision, pager.snapshot)
                .await
                .map_err(|error| error.message)?;
            let pdf = client::download_verified_pdf(socket, &scope, report.pdf)
                .await
                .map_err(|error| error.message)?;
            tokio::task::spawn_blocking(move || write_viewer_pdf(cache, &project.scope, &pdf))
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())
        });
        let weak = Rc::downgrade(self);
        glib::spawn_future_local(async move {
            let Ok(result) = task.await else { return };
            let Some(editor) = weak
                .upgrade()
                .filter(|editor| editor.generation.get() == generation)
            else {
                return;
            };
            match result {
                Ok(path) => {
                    let uri = gio::File::for_path(path).uri();
                    if let Err(error) =
                        gio::AppInfo::launch_default_for_uri(&uri, gio::AppLaunchContext::NONE)
                    {
                        editor.report(
                            format!("Could not open the system PDF viewer. {error}"),
                            None,
                        );
                    }
                }
                Err(error) => editor.report(error, None),
            }
        });
    }
}

fn write_viewer_pdf(directory: PathBuf, scope: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    DirBuilder::new()
        .mode(0o700)
        .recursive(true)
        .create(&directory)?;
    let meta = fs::symlink_metadata(&directory)?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::geteuid().as_raw()
        || meta.mode() & 0o077 != 0
    {
        return Err(std::io::Error::other(
            "The PDF viewer cache must be private",
        ));
    }
    let path = directory.join(format!("{scope}.pdf"));
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
    temporary.write_all(bytes)?;
    temporary.persist(&path)?;
    Ok(path)
}
