mod completion;
mod diagnostics;
mod engine;
mod files;
mod find;
mod first_preview;
mod navigation;
#[cfg(feature = "texyon-preview")]
mod page_paintable;
mod pdf_find;
mod preferences;
mod project_index;
mod project_options;
mod project_search;
mod recovery;
mod settings;
mod spelling;
mod theme;
mod window;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use clap::Parser;
use gtk::{gio, glib};
use hlatex::profile::{DEFAULT_PROFILE, Profile};

#[derive(Parser)]
#[command(version, about)]
struct Args {
    /// Project folder or its top-level TeX entry point.
    root: Option<PathBuf>,
    #[arg(long, default_value = DEFAULT_PROFILE, env = "HLATEX_PROFILE")]
    profile: String,
    /// Connect to an existing hlatex service.
    #[arg(long, env = "HLATEX_SOCKET", conflicts_with_all = ["runtime_archive", "runsc"])]
    socket: Option<PathBuf>,
    /// Start an embedded service using a locked runtime archive or installed directory.
    #[arg(long, env = "HLATEX_RUNTIME_ARCHIVE", requires = "runsc")]
    runtime_archive: Option<PathBuf>,
    #[arg(long, env = "HLATEX_RUNSC", requires = "runtime_archive")]
    runsc: Option<PathBuf>,
    /// Keep engine state in this private directory when hosting the service.
    #[arg(long, requires = "runtime_archive")]
    state_dir: Option<PathBuf>,
    /// Enable qualified native checkpoints for academic XeLaTeX chapter previews.
    #[arg(long, requires = "runtime_archive")]
    live_checkpoints: bool,
    /// Omit a project-relative file or directory. Repeat as needed.
    #[arg(long = "exclude", value_name = "PATH")]
    excluded: Vec<String>,
}

fn main() -> glib::ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) => {
            eprintln!("{error}");
            glib::ExitCode::FAILURE
        }
    }
}

fn run() -> Result<glib::ExitCode, Box<dyn std::error::Error>> {
    let args = Args::parse();
    let profile = Profile::resolve(&args.profile)?;
    let (connection, hosted) =
        if let (Some(archive), Some(runsc)) = (args.runtime_archive, args.runsc) {
            let (connection, hosted) = engine::Connection::host(
                profile,
                archive,
                runsc,
                args.state_dir,
                args.live_checkpoints,
            )?;
            (connection, Some(hosted))
        } else {
            (engine::Connection::external(profile, args.socket), None)
        };
    if args.root.as_ref().is_some_and(|path| path.is_file())
        && !first_preview::directory().is_dir()
        && settings::Settings::load().unwrap_or_default().live_preview
    {
        connection.start();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let application = adw::Application::builder()
        .application_id("io.github.MohamedElashri.scrip")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let window = Rc::new(RefCell::new(None::<Rc<window::Editor>>));
    application.connect_activate({
        let window = window.clone();
        let handle = runtime.handle().clone();
        move |app| {
            let editor = window::Editor::new(
                app,
                connection.clone(),
                handle.clone(),
                args.excluded.clone(),
            );
            editor.present();
            if let Some(path) = &args.root {
                editor.open_project(path);
            }
            *window.borrow_mut() = Some(editor);
        }
    });
    let code = application.run_with_args(&["scrip"]);
    window.borrow_mut().take();
    drop(hosted);
    Ok(code)
}
