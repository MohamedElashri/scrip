use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use hlatex::profile::Profile;

use super::{Connection, Editor, SaveError};
use crate::recovery::Pending;

fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(90);
    let context = glib::MainContext::default();
    let wake = glib::timeout_add_local(Duration::from_millis(10), || glib::ControlFlow::Continue);
    let matched = loop {
        if condition() {
            break true;
        }
        if Instant::now() >= deadline {
            break false;
        }
        context.iteration(true);
    };
    wake.remove();
    matched
}

fn preview(editor: &Editor) -> glib::Bytes {
    editor
        .picture
        .paintable()
        .unwrap()
        .current_image()
        .downcast::<gdk::Texture>()
        .unwrap()
        .save_to_png_bytes()
}

#[test]
#[ignore = "requires GTK, the pinned XeLaTeX runtime, and rootless gVisor"]
fn edits_update_preview_and_errors_preserve_the_last_page() {
    let runtime = PathBuf::from(std::env::var_os("HLATEX_TEST_RUNTIME_ARCHIVE").unwrap());
    let runsc = PathBuf::from(std::env::var_os("HLATEX_TEST_RUNSC").unwrap());
    let project = tempfile::tempdir().unwrap();
    let path = project.path().join("main.tex");
    let chapter = project.path().join("chapters/part.tex");
    fs::create_dir(chapter.parent().unwrap()).unwrap();
    let original = "\\noindent Original page.\\par\n\nAnother paragraph.\\par\n";
    fs::write(&chapter, original).unwrap();
    fs::write(
        &path,
        "\\documentclass{article}\n\\usepackage[margin=1in]{geometry}\n\\pagestyle{empty}\n\\begin{document}\n\\input{chapters/part}\n\\end{document}\n",
    ).unwrap();

    adw::init().unwrap();
    let application = adw::Application::builder()
        .application_id("io.github.MohamedElashri.scrip.PreviewTest")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    application.register(None::<&gio::Cancellable>).unwrap();
    let worker = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (connection, _hosted) = Connection::host(
        Profile::resolve("tl-xe-academic-1").unwrap(),
        runtime,
        runsc,
        None,
        true,
    )
    .unwrap();
    let editor = Editor::new(
        &application,
        connection,
        worker.handle().clone(),
        Vec::new(),
    );
    editor.present();
    editor.open_project(&path);
    let verified = || editor.status.text().starts_with("Preview verified");
    assert!(
        wait_for(
            || (verified() && editor.picture.is_mapped() && editor.picture.width() > 0)
                || editor.diagnostic.is_visible()
        ) && verified(),
        "{} ({:?})",
        editor.status.text(),
        editor.diagnostic.label(),
    );
    let initial = preview(&editor);
    let texture = editor.picture.paintable().unwrap();
    let width = f64::from(editor.picture.width());
    let height = f64::from(editor.picture.height());
    let raster_width = f64::from(texture.intrinsic_width());
    let raster_height = f64::from(texture.intrinsic_height());
    let scale = (width / raster_width).min(height / raster_height);
    let active = editor.pager.get().unwrap();
    let scope = editor
        .workspace
        .borrow()
        .project
        .as_ref()
        .unwrap()
        .scope
        .clone();
    let mapped = worker
        .block_on(async {
            let socket = editor.connection.ready().await.unwrap();
            let info = hlatex::service::client::engine_info(socket).await.unwrap();
            assert_eq!(info.protocol, 1);
            assert_eq!(info.version, hlatex::VERSION);
            assert_eq!(info.profile, "tl-xe-academic-1");
            hlatex::service::client::verified_source(
                socket,
                &scope,
                hlatex::service::PreviewPosition {
                    revision: active.revision,
                    snapshot: active.snapshot,
                    page: active.page,
                    x: 101.0,
                    y: 105.0,
                },
            )
            .await
            .unwrap()
        })
        .unwrap();
    assert_eq!(mapped.path, "chapters/part.tex");
    editor.locate_source(
        (width - raster_width * scale) / 2.0 + 101.0 * scale,
        (height - raster_height * scale) / 2.0 + 105.0 * scale,
    );
    assert!(
        wait_for(
            || editor.workspace.borrow().active.as_deref() == Some("chapters/part.tex")
                || editor.diagnostic.is_visible()
        ) && editor.workspace.borrow().active.as_deref() == Some("chapters/part.tex"),
        "could not jump to included source: {} ({:?})",
        editor.status.text(),
        editor.diagnostic.label(),
    );
    let buffer = editor.source.buffer();
    buffer.set_text(&original.replace("Original page.", "\\undefinedScripTestCommand"));
    assert!(wait_for(|| editor.diagnostic.is_visible()));
    assert_eq!(preview(&editor), initial);
    check_diagnostics(&editor);

    buffer.set_text(&original.replace("Original page.", "Updated without saving."));
    assert!(
        wait_for(|| verified() && preview(&editor) != initial),
        "{}",
        editor.status.text()
    );
    assert!(!editor.diagnostic.is_visible());
    assert_eq!(fs::read_to_string(&chapter).unwrap(), original);

    let output = tempfile::tempdir().unwrap();
    let pdf = output.path().join("export.pdf");
    editor.start_export(pdf.clone());
    assert!(wait_for(|| pdf.is_file() || editor.diagnostic.is_visible()));
    assert!(fs::read(&pdf).unwrap().starts_with(b"%PDF-"));

    let replacement = project.path().join("replacement.tex");
    fs::write(&replacement, "Edited by another program.\n").unwrap();
    fs::rename(replacement, &chapter).unwrap();
    assert!(
        matches!(editor.save_documents(), Err(SaveError::Changed(path)) if path == "chapters/part.tex")
    );
    assert_eq!(
        fs::read_to_string(&chapter).unwrap(),
        "Edited by another program.\n"
    );
    assert!(buffer.is_modified());
    editor.write_recovery().unwrap();
    assert!(wait_for(|| editor
        .recovery
        .borrow()
        .as_ref()
        .is_some_and(|r| Arc::strong_count(r) == 1)));
    let abandoned = editor.recovery.borrow_mut().take().unwrap();
    Arc::try_unwrap(abandoned).ok().unwrap().abandon();
    let pending = Pending::latest(&scope).unwrap().unwrap();
    editor.restore_drafts(pending).unwrap();
    let restored = editor.source.buffer();
    assert!(restored.is_modified());
    assert!(
        restored
            .text(&restored.start_iter(), &restored.end_iter(), true)
            .contains("Updated without saving.")
    );
    assert!(
        matches!(editor.save_documents(), Err(SaveError::Changed(path)) if path == "chapters/part.tex")
    );
    editor.compare_with_disk("chapters/part.tex");
    let comparison = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
        .find(|window| window.title().as_deref() == Some("Compare chapters/part.tex"))
        .unwrap();
    comparison.response(gtk::ResponseType::Accept);
    let reloaded = editor.source.buffer();
    assert!(!reloaded.is_modified());
    assert_eq!(
        reloaded.text(&reloaded.start_iter(), &reloaded.end_iter(), true),
        "Edited by another program.\n",
    );
    editor.window.destroy();
}

fn check_diagnostics(editor: &Editor) {
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.build-diagnostics", None)
        .unwrap();
    let dialog = gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
        .find(|window| window.title().as_deref() == Some("Build Diagnostics"))
        .unwrap();
    let content = dialog.content_area();
    let scroll = content
        .first_child()
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap();
    let view = scroll.child().and_downcast::<gtk::TextView>().unwrap();
    let toggle = scroll
        .next_sibling()
        .and_downcast::<gtk::CheckButton>()
        .unwrap();
    let read = || {
        let buffer = view.buffer();
        buffer.text(&buffer.start_iter(), &buffer.end_iter(), false)
    };
    assert!(!toggle.is_active());
    let safe = read();
    assert!(safe.contains("UNDEFINED_CONTROL_SEQUENCE"));
    assert!(!safe.contains("chapters/part.tex"));
    assert!(!safe.contains("undefinedScripTestCommand"));
    toggle.set_active(true);
    assert!(read().contains("undefinedScripTestCommand"));
    toggle.set_active(false);
    dialog.response(gtk::ResponseType::Apply);
    let clipboard = dialog.clipboard();
    let copied = std::rc::Rc::new(std::cell::RefCell::new(None));
    glib::spawn_future_local({
        let copied = copied.clone();
        async move {
            copied.replace(clipboard.read_text_future().await.unwrap());
        }
    });
    assert!(wait_for(|| copied.borrow().is_some()));
    assert_eq!(copied.borrow().as_ref(), Some(&safe));
    dialog.close();
}
