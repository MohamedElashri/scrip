use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use hlatex::profile::Profile;

use super::{Connection, Editor};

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
    let original = "\\documentclass{article}\n\\begin{document}\nOriginal page.\n\\end{document}\n";
    fs::write(&path, original).unwrap();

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
        wait_for(|| (verified() && editor.picture.is_mapped()) || editor.diagnostic.is_visible())
            && verified(),
        "{} ({:?})",
        editor.status.text(),
        editor.diagnostic.label(),
    );
    let initial = preview(&editor);
    let buffer = editor.source.buffer();
    buffer.set_text(&original.replace("Original page.", "\\undefinedScripTestCommand"));
    assert!(wait_for(|| editor.diagnostic.is_visible()));
    assert_eq!(preview(&editor), initial);

    buffer.set_text(&original.replace("Original page.", "Updated without saving."));
    assert!(
        wait_for(|| verified() && preview(&editor) != initial),
        "{}",
        editor.status.text()
    );
    assert!(!editor.diagnostic.is_visible());
    assert_eq!(fs::read_to_string(path).unwrap(), original);
    editor.window.destroy();
}
