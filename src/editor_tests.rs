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

fn check_spelling_updates() {
    let buffer = gtk::TextBuffer::new(None::<&gtk::TextTagTable>);
    buffer.set_text("abcdefghijklmnopqrstuvwxyz");
    let paints = std::rc::Rc::new(std::cell::Cell::new(0));
    buffer.connect_apply_tag({
        let paints = paints.clone();
        move |_, _, _, _| paints.set(paints.get() + 1)
    });
    let changes = std::rc::Rc::new(std::cell::Cell::new(0));
    buffer.connect_remove_tag({
        let changes = changes.clone();
        move |_, _, _, _| changes.set(changes.get() + 1)
    });

    crate::spelling::mark(&buffer, &[2..4, 8..10, 20..26]);
    assert_eq!(paints.get(), 3);
    buffer.insert(&mut buffer.start_iter(), "x");
    crate::spelling::mark(&buffer, &[3..5, 9..11, 21..27]);
    assert_eq!((paints.get(), changes.get()), (3, 0));
    crate::spelling::mark(&buffer, &[3..5, 11..13, 21..27]);
    assert_eq!((paints.get(), changes.get()), (4, 1));
    let tag = buffer.tag_table().lookup(crate::spelling::TAG).unwrap();
    assert!(!buffer.iter_at_offset(9).has_tag(&tag));
    assert!(buffer.iter_at_offset(12).has_tag(&tag));
    assert!(buffer.iter_at_offset(26).has_tag(&tag));
    crate::spelling::mark(&buffer, &[]);
    assert_eq!((paints.get(), changes.get()), (4, 2));
    assert!(!buffer.iter_at_offset(26).has_tag(&tag));
}

fn check_theme_updates(editor: &std::rc::Rc<Editor>) {
    use crate::theme::Theme;
    use sourceview::prelude::BufferExt;

    let original = editor.settings.borrow().theme;
    let styles = adw::StyleManager::default();
    let select = |theme: Theme| {
        editor
            .theme_action
            .activate(Some(&theme.name().to_variant()))
    };
    select(Theme::System);
    let system_dark = styles.is_dark();
    if std::env::var("ADW_DEBUG_COLOR_SCHEME").as_deref() == Ok("prefer-dark") {
        assert!(system_dark);
    }
    assert_eq!(
        gtk::Settings::default()
            .unwrap()
            .gtk_theme_name()
            .as_deref(),
        Some("Adwaita")
    );
    select(Theme::Dark);
    assert!(styles.is_dark());
    assert!(editor.window.has_css_class("dark"));
    let background = || {
        editor
            .window
            .style_context()
            .lookup_color("window_bg_color")
            .unwrap()
    };
    let dark = background();

    select(Theme::Light);
    assert!(!styles.is_dark());
    assert!(editor.window.has_css_class("light"));
    assert!(background().red() > dark.red());
    assert_eq!(super::Settings::load().unwrap().theme, Theme::Light);
    let buffer = editor
        .source
        .buffer()
        .downcast::<sourceview::Buffer>()
        .unwrap();
    assert_eq!(buffer.style_scheme().unwrap().id(), "scrip-light");

    select(Theme::System);
    assert_eq!(styles.is_dark(), system_dark);
    select(original);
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
        project.path().join("chapters/results.tex"),
        "\\section{Measured field}\\label{sec:field}\nThe magnetic field was measured on Tuesday.\n",
    ).unwrap();
    fs::write(
        project.path().join("sources.bib"),
        "@article{field2025, title={Field measurements}, author={Ada Test}, year={2025}}",
    )
    .unwrap();
    let tail = project.path().join("chapters/tail.tex");
    let legend = project.path().join("assets/nested/legend.data");
    fs::create_dir_all(legend.parent().unwrap()).unwrap();
    fs::write(&legend, "Original imported legend.\n").unwrap();
    fs::write(
        &tail,
        "Last page of the manuscript.\n\\input{assets/nested/legend.data}\n",
    )
    .unwrap();
    fs::write(
        &path,
        [
            "\\documentclass{article}\n\\usepackage[margin=1in]{geometry}\n\\pagestyle{empty}\n\\begin{document}\n\\PackageWarning{fixture}{Review this source}\n\\input{chapters/part}\n\\newpage\n\\input{chapters/results}\n".to_owned(),
            (3..12).map(|page| format!("\\newpage Manuscript page {page}.\n")).collect(),
            "\\newpage\\input{chapters/tail}\n\\end{document}\n".to_owned(),
        ].concat(),
    ).unwrap();

    adw::init().unwrap();
    gtk::Settings::default()
        .unwrap()
        .set_gtk_theme_name(Some("Adwaita-dark"));
    check_spelling_updates();
    let application = adw::Application::builder()
        .application_id("io.github.MohamedElashri.scrip.PreviewTest")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    application.register(None::<&gio::Cancellable>).unwrap();
    crate::register_icon();
    assert!(gtk::IconTheme::for_display(&gdk::Display::default().unwrap()).has_icon(crate::APP_ID));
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
    check_theme_updates(&editor);
    let target = editor
        .navigation
        .recent_menu
        .item_attribute_value(0, "target", Some(glib::VariantTy::STRING))
        .unwrap();
    assert_eq!(
        gio::File::for_uri(target.str().unwrap()).path().unwrap(),
        path.canonicalize().unwrap()
    );
    let verified = || editor.status.text().starts_with("Preview verified");
    assert!(
        wait_for(|| (verified()
            && editor.strip.scroll.is_mapped()
            && editor.strip.current_texture(1).is_some())
            || editor.diagnostic.is_visible())
            && verified(),
        "{} ({:?})",
        editor.status.text(),
        editor.diagnostic.label(),
    );
    let initial = preview(&editor);
    let active = editor.pager.get().unwrap();
    assert_eq!(editor.preview_quality.text(), "Verified");
    check_continuous_pdf(&editor);
    let scope = editor
        .workspace
        .borrow()
        .project
        .as_ref()
        .unwrap()
        .scope
        .clone();
    check_pdf_search(&editor);
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.continuous-pdf", None).unwrap();
    assert!(wait_for(
        || editor.picture.is_mapped() && editor.picture.width() > 0
    ));
    let mapped = worker
        .block_on(async {
            let socket = editor.connection.ready().await.unwrap();
            let info = hlatex::service::client::engine_info(socket).await.unwrap();
            assert_eq!(info.protocol, 1);
            assert_eq!(info.version, hlatex::VERSION);
            assert_eq!(info.profile, "tl-xe-academic-1");
            let details = hlatex::service::client::verified_details(
                socket,
                &scope,
                active.revision,
                active.snapshot,
            )
            .await
            .unwrap();
            assert!(
                details
                    .warnings
                    .iter()
                    .any(|warning| warning.message.contains("Review this source"))
            );
            let bytes = hlatex::service::client::download_verified_pdf(socket, &scope, details.pdf)
                .await
                .unwrap();
            assert!(bytes.starts_with(b"%PDF-"));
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
    let texture = editor.picture.paintable().unwrap();
    let width = f64::from(editor.picture.width());
    let height = f64::from(editor.picture.height());
    let raster_width = f64::from(texture.intrinsic_width());
    let raster_height = f64::from(texture.intrinsic_height());
    let scale = (width / raster_width).min(height / raster_height);
    assert!(scale > 0.0, "the preview has no allocated page");
    editor.locate_source(
        (width - raster_width * scale) / 2.0 + 101.0 * scale,
        (height - raster_height * scale) / 2.0 + 105.0 * scale,
    );
    assert!(
        wait_for(
            || editor.workspace.borrow().active.as_deref() == Some("chapters/part.tex")
                || editor.diagnostic.is_visible()
                || editor.status.text() == "No source at this preview location"
        ) && editor.workspace.borrow().active.as_deref() == Some("chapters/part.tex"),
        "could not jump to included source: {} ({:?})",
        editor.status.text(),
        editor.diagnostic.label(),
    );
    let buffer = editor.source.buffer();
    buffer.set_text(&original.replace("Original page.", "\\undefinedScripTestCommand"));
    assert!(wait_for(|| editor.diagnostic.is_visible()));
    assert_eq!(editor.preview_quality.text(), "Previous");
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.problems", None).unwrap();
    assert_eq!(
        editor.navigation.panel.visible_child_name().as_deref(),
        Some("problems")
    );
    assert_eq!(
        editor.navigation.problems.location(0).unwrap().path,
        "chapters/part.tex"
    );
    assert_eq!(preview(&editor), initial);
    check_diagnostics(&editor);

    buffer.set_text(&original.replace("Original page.", "Updating without saving."));
    let pending_generation = editor.generation.get();
    buffer.set_text(&original.replace("Original page.", "Updated without saving."));
    assert_eq!(editor.generation.get(), pending_generation);
    assert!(
        wait_for(|| verified() && preview(&editor) != initial),
        "{}",
        editor.status.text()
    );
    assert!(!editor.diagnostic.is_visible());
    assert_eq!(fs::read_to_string(&chapter).unwrap(), original);
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.continuous-pdf", None).unwrap();
    let updated = preview(&editor);
    assert!(wait_for(|| editor
        .strip
        .current_texture(1)
        .is_some_and(|texture| texture.save_to_png_bytes() == updated)));
    check_continuous_pdf(&editor);
    worker.block_on(async {
        let socket = editor.connection.ready().await.unwrap();
        let stale = hlatex::service::client::search_pdf(
            socket,
            &scope,
            active.revision,
            active.snapshot,
            "magnetic",
        )
        .await;
        assert!(stale.is_err());
    });

    let output = tempfile::tempdir().unwrap();
    let pdf = output.path().join("export.pdf");
    editor.start_export(pdf.clone());
    assert!(wait_for(|| pdf.is_file() || editor.diagnostic.is_visible()));
    assert!(fs::read(&pdf).unwrap().starts_with(b"%PDF-"));
    assert!(wait_for(
        || editor.project_options.borrow().export.as_ref() == Some(&pdf)
    ));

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
    assert!(wait_for(verified));
    let before = editor.pager.get().unwrap();
    fs::write(&legend, "Revised imported legend.\n").unwrap();
    assert!(
        wait_for(|| verified()
            && editor
                .pager
                .get()
                .is_some_and(|pager| pager.snapshot != before.snapshot)),
        "external input was not reflected in the preview: {}",
        editor.status.text()
    );
    let after = editor.pager.get().unwrap();
    let hits = worker.block_on(async {
        let socket = editor.connection.ready().await.unwrap();
        hlatex::service::client::search_pdf(
            socket,
            &scope,
            after.revision,
            after.snapshot,
            "revised imported legend",
        )
        .await
        .unwrap()
    });
    assert_eq!(hits.matches.first().unwrap().page, 12);

    let before = editor.pager.get().unwrap();
    fs::write(&tail, "An external save to an unopened chapter.\n").unwrap();
    assert!(
        wait_for(|| verified()
            && editor
                .pager
                .get()
                .is_some_and(|pager| pager.snapshot != before.snapshot)),
        "{}",
        editor.status.text()
    );
    editor.activate_document("chapters/tail.tex", false);
    let before = editor.pager.get().unwrap();
    let outside = "A second external save changed the open chapter.\n";
    fs::write(&tail, outside).unwrap();
    assert!(
        wait_for(|| verified()
            && editor
                .pager
                .get()
                .is_some_and(|pager| pager.snapshot != before.snapshot)
            && {
                let source = editor.source.buffer();
                !source.is_modified()
                    && source.text(&source.start_iter(), &source.end_iter(), true) == outside
            }),
        "{}",
        editor.status.text()
    );
    let after = editor.pager.get().unwrap();
    let hits = worker.block_on(async {
        let socket = editor.connection.ready().await.unwrap();
        hlatex::service::client::search_pdf(
            socket,
            &scope,
            after.revision,
            after.snapshot,
            "changed the open chapter",
        )
        .await
        .unwrap()
    });
    assert_eq!(hits.matches.first().unwrap().page, 12);
    check_manual_build(&editor, &worker);
    check_navigation(&editor, &path);
    check_project_search_and_file_actions(&editor);
    #[cfg(feature = "texyon-preview")]
    if std::env::var("HLATEX_TEST_FAST_PREVIEW").as_deref() == Ok("1") {
        check_accelerated_chapter(&editor);
    }
    editor.window.destroy();
}

fn check_manual_build(editor: &std::rc::Rc<Editor>, worker: &tokio::runtime::Runtime) {
    let press_build =
        || gtk::prelude::WidgetExt::activate_action(&editor.window, "win.preview", None).unwrap();
    editor.live.set_active(false);
    let before = editor.pager.get().unwrap();
    let source = editor.source.buffer();
    source.set_text("A manually compiled revision.\n");
    assert!(editor.status.text().starts_with("PDF out of date"));
    assert!(editor.pager.get() == Some(before));
    assert!(editor.strip_visible());
    press_build();
    assert_eq!(editor.refresh.label().as_deref(), Some("Cancel"));
    assert!(editor.pager.get() == Some(before));
    assert!(editor.strip_visible());
    source.set_text("A subsequent manual revision.\n");
    assert!(wait_for(
        || editor.status.text() == "Build complete · Newer edits are pending"
    ));
    let first = editor.pager.get().unwrap();
    assert!(first.snapshot != before.snapshot);
    assert!(editor.preview_outdated.get());

    press_build();
    press_build();
    assert!(editor.status.text().starts_with("Build canceled"));
    assert_eq!(editor.refresh.label().as_deref(), Some("Build"));
    source.set_text("\\undefinedScripTestCommand\n");
    press_build();
    assert!(wait_for(|| editor.diagnostic.is_visible()));
    assert_eq!(editor.refresh.label().as_deref(), Some("Build"));
    assert_eq!(editor.preview_quality.text(), "Previous");

    source.set_text("A subsequent manual revision.\n");
    press_build();
    assert!(wait_for(|| editor
        .status
        .text()
        .starts_with("Preview verified")));
    assert!(!editor.live.is_active());
    assert!(!editor.preview_outdated.get());
    let latest = editor.pager.get().unwrap();
    assert!(latest.snapshot != first.snapshot);
    assert!(wait_for(|| editor.strip.current_texture(12).is_some()));
    let project = editor.workspace.borrow().project.clone().unwrap();
    let found = worker.block_on(async {
        let socket = editor.connection.ready().await.unwrap();
        hlatex::service::client::search_pdf(
            socket,
            &latest.scope.project(&project),
            latest.revision,
            latest.snapshot,
            "subsequent manual revision",
        )
        .await
        .unwrap()
    });
    assert_eq!(found.matches.first().unwrap().page, 12);
    assert!(editor.save_all());
    editor.live.set_active(true);
}

#[cfg(feature = "texyon-preview")]
fn check_accelerated_chapter(editor: &std::rc::Rc<Editor>) {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().join("main.tex");
    fs::write(
        &root,
        concat!(
            "\\documentclass{book}\n\\begin{document}\n\\frontmatter\n\\tableofcontents\n",
            "\\mainmatter\n\\input{first}\n\\input{last}\n\\end{document}\n",
        ),
    )
    .unwrap();
    fs::write(
        project.path().join("first.tex"),
        "\\chapter{First}\nIntroductory text.\n",
    )
    .unwrap();
    let last = project.path().join("last.tex");
    let original = format!(
        "\\chapter{{Last}}\n{}",
        "A sentence to typeset before the edit.\\par\n".repeat(90)
    );
    fs::write(&last, &original).unwrap();
    editor.change_settings(|settings| settings.continuous_pdf = true);
    editor.open_project(&root);
    editor.live.set_active(true);
    assert!(wait_for(|| editor
        .pager
        .get()
        .is_some_and(|pager| !pager.draft)
        || editor.diagnostic.is_visible()));
    assert!(
        editor.pager.get().is_some_and(|pager| !pager.draft),
        "{:?}",
        editor.diagnostic.label()
    );
    editor.activate_document("last.tex", false);
    let buffer = editor.source.buffer();
    buffer.place_cursor(&buffer.iter_at_line(80).unwrap());
    editor.queue_preview_with_prewarm(true, Duration::ZERO, true);
    assert!(
        wait_for(|| editor.fast_preview_ready()),
        "the packaged TeXyoN worker did not warm"
    );
    buffer.insert_at_cursor("An unsaved late edit. ");
    assert!(wait_for(
        || editor.checkpoint.get() == super::CheckpointStatus::Fast
    ));
    assert_eq!(editor.preview_quality.text(), "Draft");
    assert!(!editor.strip_visible());
    assert!(wait_for(|| editor
        .pager
        .get()
        .is_some_and(|pager| !pager.draft)));
    assert!(editor.strip_visible());
    assert_eq!(fs::read_to_string(&last).unwrap(), original);
}

fn dialog(title: &str) -> gtk::Dialog {
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|window| window.downcast::<gtk::Dialog>().ok())
        .find(|window| window.title().as_deref() == Some(title))
        .unwrap()
}

fn search_widgets(dialog: &gtk::Dialog) -> (gtk::SearchEntry, gtk::ListBox) {
    let entry = dialog
        .content_area()
        .first_child()
        .and_downcast::<gtk::SearchEntry>()
        .unwrap();
    let scroll = entry
        .next_sibling()
        .and_downcast::<gtk::ScrolledWindow>()
        .unwrap();
    let viewport = scroll.child().and_downcast::<gtk::Viewport>().unwrap();
    (
        entry,
        viewport.child().and_downcast::<gtk::ListBox>().unwrap(),
    )
}

fn check_continuous_pdf(editor: &std::rc::Rc<Editor>) {
    let vertical = editor.strip.scroll.vadjustment();
    assert!(wait_for(|| editor.strip.scroll_is_ready()));
    let last = editor.pager.get().unwrap().count;
    assert_eq!(last, 12);
    vertical.set_value(vertical.upper() - vertical.page_size());
    assert!(
        wait_for(
            || editor.pager.get().is_some_and(|pager| pager.page == last)
                && editor.strip.current_texture(last).is_some()
        ),
        "page {}, position {:.0}/{:.0}, viewport {:.0}: {}",
        editor.page_input.text(),
        vertical.value(),
        vertical.upper(),
        vertical.page_size(),
        editor.status.text()
    );
    assert_eq!(editor.page_input.text(), last.to_string());
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.pdf-actual-size", None).unwrap();
    assert!(wait_for(|| editor.zoom_button.label().as_deref()
        == Some("100%")
        && editor.pager.get().is_some_and(|pager| pager.page == last)));
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.pdf-fit-page", None).unwrap();
    assert!(wait_for(|| editor.zoom_button.label().as_deref()
        != Some("100%")
        && editor.pager.get().is_some_and(|pager| pager.page == last)));
    editor.browse(1);
    assert!(wait_for(|| editor
        .pager
        .get()
        .is_some_and(|pager| pager.page == 1)));
}

fn check_pdf_search(editor: &std::rc::Rc<Editor>) {
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.find-pdf", None).unwrap();
    let dialog = dialog("Find in PDF");
    let (entry, list) = search_widgets(&dialog);
    entry.set_text("MAGNETIC field");
    dialog.response(gtk::ResponseType::Accept);
    assert!(wait_for(|| list.selected_row().is_some()));
    let hit = list.row_at_index(0).unwrap().child().unwrap();
    assert_eq!(
        hit.last_child()
            .and_downcast::<gtk::Label>()
            .unwrap()
            .text(),
        "Page 2"
    );
    dialog.response(gtk::ResponseType::Apply);
    assert!(editor.marks.borrow().is_some());
    assert!(wait_for(
        || editor.workspace.borrow().active.as_deref() == Some("chapters/results.tex")
    ));
    assert!(wait_for(|| editor
        .pager
        .get()
        .is_some_and(|pager| pager.page == 2)
        && editor.strip.current_texture(2).is_some()));
    editor.browse(1);
    assert!(wait_for(|| editor
        .pager
        .get()
        .is_some_and(|pager| pager.page == 1)
        && editor.strip.current_texture(1).is_some()));
}

fn check_project_search_and_file_actions(editor: &std::rc::Rc<Editor>) {
    let parent = tempfile::tempdir().unwrap();
    let root = crate::project_options::create_starter(parent.path(), "Example", "article").unwrap();
    let project_directory = root.parent().unwrap();
    let part = project_directory.join("part.tex");
    fs::write(&part, "Second original\n").unwrap();
    editor.live.set_active(false);
    editor.open_project(project_directory);
    dialog("Choose Main Source").response(gtk::ResponseType::Accept);
    assert_eq!(
        editor.workspace.borrow().active.as_deref(),
        Some("main.tex")
    );
    editor
        .source
        .buffer()
        .set_text("First original from memory");
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.find-project", None).unwrap();
    let dialog = dialog("Find in Project");
    let entry = dialog
        .content_area()
        .first_child()
        .and_downcast::<gtk::SearchEntry>()
        .unwrap();
    let options = entry.next_sibling().and_downcast::<gtk::Box>().unwrap();
    let replace = options
        .first_child()
        .unwrap()
        .next_sibling()
        .and_downcast::<gtk::CheckButton>()
        .unwrap();
    replace.set_active(true);
    let replacement = replace.next_sibling().and_downcast::<gtk::Entry>().unwrap();
    entry.set_text("original");
    replacement.set_text("revised");
    dialog.response(gtk::ResponseType::Accept);
    let apply = dialog
        .widget_for_response(gtk::ResponseType::Apply)
        .unwrap();
    assert!(wait_for(|| apply.is_sensitive()));
    assert!(super::source_text(&editor.source.buffer()).contains("original"));
    fs::write(&part, "Second original from disk\n").unwrap();
    dialog.response(gtk::ResponseType::Apply);
    assert!(dialog.is_visible());
    assert_eq!(
        super::source_text(&editor.source.buffer()),
        "First original from memory"
    );
    fs::write(&part, "Second original\n").unwrap();
    dialog.response(gtk::ResponseType::Accept);
    assert!(wait_for(|| apply.is_sensitive()));
    dialog.response(gtk::ResponseType::Apply);
    assert_eq!(
        super::source_text(&editor.source.buffer()),
        "First revised from memory"
    );
    assert_eq!(fs::read_to_string(&part).unwrap(), "Second original\n");
    editor.activate_document("part.tex", false);
    assert_eq!(
        super::source_text(&editor.source.buffer()),
        "Second revised\n"
    );
    editor.source.buffer().undo();
    assert_eq!(
        super::source_text(&editor.source.buffer()),
        "Second original\n"
    );
    editor.source.buffer().redo();
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.move-file", None).unwrap();
    let move_dialog = self::dialog("Rename or Move Source");
    let content = move_dialog
        .content_area()
        .first_child()
        .and_downcast::<gtk::Box>()
        .unwrap();
    let field = content.first_child().and_downcast::<gtk::Box>().unwrap();
    let path_entry = field.last_child().and_downcast::<gtk::Entry>().unwrap();
    path_entry.set_text("renamed.tex");
    move_dialog.response(gtk::ResponseType::Accept);
    assert!(!part.exists());
    assert_eq!(
        editor.workspace.borrow().active.as_deref(),
        Some("renamed.tex")
    );
    assert_eq!(
        super::source_text(&editor.source.buffer()),
        "Second revised\n"
    );
    assert_eq!(
        fs::read_to_string(project_directory.join("renamed.tex")).unwrap(),
        "Second original\n"
    );
    assert!(editor.save_all());
    assert_eq!(
        fs::read_to_string(project_directory.join("renamed.tex")).unwrap(),
        "Second revised\n"
    );
    if matches!(crate::spelling::check("Helo", "en_US"), Ok(ranges) if ranges.len() == 1 && ranges[0] == (0..4))
    {
        gtk::prelude::WidgetExt::activate_action(&editor.window, "win.document-spelling", None)
            .unwrap();
        let spelling = self::dialog("Document Spelling");
        let content = spelling
            .content_area()
            .first_child()
            .and_downcast::<gtk::Box>()
            .unwrap();
        let field = content.first_child().and_downcast::<gtk::Box>().unwrap();
        field
            .last_child()
            .and_downcast::<gtk::Entry>()
            .unwrap()
            .set_text("en_US");
        spelling.response(gtk::ResponseType::Accept);
        let buffer = editor.source.buffer();
        buffer.set_text("Helo world \\label{spelldummy}");
        assert!(wait_for(|| buffer.start_iter().tags().iter().any(|tag| {
            tag.name().as_deref() == Some(crate::spelling::TAG)
        })));
        assert!(
            buffer
                .iter_at_offset(20)
                .tags()
                .iter()
                .all(|tag| { tag.name().as_deref() != Some(crate::spelling::TAG) })
        );
    }
}

fn check_navigation(editor: &std::rc::Rc<Editor>, root: &std::path::Path) {
    assert!(wait_for(|| editor
        .navigation
        .index
        .borrow()
        .symbols()
        .any(|entry| entry.name == "field2025")));
    editor.navigation.panel.set_visible_child_name("outline");
    let header = editor.navigation.outline.location(0).unwrap();
    assert_eq!(header.path, "chapters/results.tex");
    gtk::prelude::WidgetExt::activate_action(&editor.window, "win.quick-open", None).unwrap();
    let dialog = dialog("Quick Open");
    let (entry, _) = search_widgets(&dialog);
    entry.set_text("sec:field");
    entry.emit_by_name::<()>("activate", &[]);
    let buffer = editor.source.buffer();
    let at = buffer.iter_at_mark(&buffer.get_insert());
    assert_eq!(
        editor.workspace.borrow().active.as_deref(),
        Some("chapters/results.tex")
    );
    let column = at.line_offset();
    assert!(column > 0);
    editor.open_project(root);
    assert_eq!(
        editor.workspace.borrow().active.as_deref(),
        Some("chapters/results.tex")
    );
    let buffer = editor.source.buffer();
    assert_eq!(
        buffer.iter_at_mark(&buffer.get_insert()).line_offset(),
        column
    );
    let original = super::source_text(&buffer);
    let has_label = |label| {
        editor
            .navigation
            .index
            .borrow()
            .symbols()
            .any(|entry| entry.name == label)
    };
    buffer.set_text(&original.replace("sec:field", "sec:indexed"));
    assert!(wait_for(
        || has_label("sec:indexed") && !has_label("sec:field")
    ));
    buffer.set_text(&original.replace("sec:field", "sec:pending"));
    editor.goto_definition();
    assert!(has_label("sec:pending"));
    buffer.set_text(&original);
    assert!(wait_for(
        || has_label("sec:field") && !has_label("sec:pending")
    ));
    let original_line = editor.navigation.outline.location(0).unwrap().line.unwrap();
    buffer.set_text(&format!("\n{original}"));
    assert!(wait_for(|| {
        editor
            .navigation
            .outline
            .location(0)
            .and_then(|location| location.line)
            == Some(original_line + 1)
    }));
    buffer.set_text(&original);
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
