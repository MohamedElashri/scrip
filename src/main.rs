mod completion;
mod diagnostics;
mod engine;
mod engine_cache;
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
mod updates;
mod window;

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use clap::{CommandFactory, FromArgMatches, Parser, parser::ValueSource};
use gtk::{gio, glib};
use hlatex::profile::{DEFAULT_PROFILE, Profile};

const APP_ID: &str = "io.github.MohamedElashri.scrip";

fn register_icon() {
    let bytes =
        glib::Bytes::from_static(include_bytes!(concat!(env!("OUT_DIR"), "/scrip.gresource")));
    let resource = gio::Resource::from_data(&bytes).expect("embedded Scrip icon");
    gio::resources_register(&resource);
    if let Some(display) = gtk::gdk::Display::default() {
        gtk::IconTheme::for_display(&display)
            .add_resource_path("/io/github/MohamedElashri/scrip/icons");
    }
    gtk::Window::set_default_icon_name(APP_ID);
}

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
    /// Keep the embedded engine's working files only for this session.
    #[arg(long, requires = "runtime_archive", conflicts_with = "state_dir")]
    temporary_engine: bool,
    /// Enable qualified native checkpoints for academic XeLaTeX chapter previews.
    #[arg(long, requires = "runtime_archive")]
    live_checkpoints: bool,
    /// Omit a project-relative file or directory. Repeat as needed.
    #[arg(long = "exclude", value_name = "PATH")]
    excluded: Vec<String>,
}

impl Args {
    fn restart_args(&self, matches: &clap::ArgMatches) -> Vec<OsString> {
        let mut args = vec![OsString::from("--profile"), self.profile.clone().into()];
        for (flag, value) in [("--socket", &self.socket), ("--state-dir", &self.state_dir)] {
            if let Some(value) = value {
                args.extend([flag.into(), value.as_os_str().into()]);
            }
        }
        for (id, flag, value) in [
            (
                "runtime_archive",
                "--runtime-archive",
                &self.runtime_archive,
            ),
            ("runsc", "--runsc", &self.runsc),
        ] {
            if matches.value_source(id) == Some(ValueSource::CommandLine)
                && let Some(value) = value
            {
                args.extend([flag.into(), value.as_os_str().into()]);
            }
        }
        if self.temporary_engine {
            args.push("--temporary-engine".into());
        }
        // The bundled launcher supplies this flag itself for the academic profile.
        if self.live_checkpoints
            && std::env::var("HLATEX_PROFILE").is_ok_and(|profile| profile != "tl-xe-academic-1")
        {
            args.push("--live-checkpoints".into());
        }
        for exclude in &self.excluded {
            args.extend(["--exclude".into(), exclude.into()]);
        }
        args
    }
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
    let matches = Args::command().get_matches();
    let args = Args::from_arg_matches(&matches).unwrap_or_else(|error| error.exit());
    let restart_args = args.restart_args(&matches);
    let settings = settings::Settings::load().unwrap_or_default();
    let root = args.root.or_else(|| {
        settings
            .reopen_recent_project
            .then(|| {
                navigation::History::load()
                    .available()
                    .next()
                    .map(|recent| recent.root.clone())
            })
            .flatten()
    });
    let profile = Profile::resolve(&args.profile)?;
    let prepare_default = settings.live_preview
        && root.as_ref().is_some_and(|path| {
            path.is_file()
                && path
                    .canonicalize()
                    .ok()
                    .and_then(|root| {
                        root.parent()
                            .and_then(|dir| project_options::Options::load(dir).ok())
                    })
                    .is_none_or(|options| {
                        options
                            .profile
                            .as_deref()
                            .is_none_or(|id| id == profile.id())
                            && options.runtime.as_deref().is_none_or(|archive| {
                                Some(archive) == args.runtime_archive.as_deref()
                            })
                    })
        });
    let cache =
        if args.runtime_archive.is_some() && args.state_dir.is_none() && !args.temporary_engine {
            engine_cache::EngineCache::acquire(&glib::user_cache_dir().join("scrip/engine")).ok()
        } else {
            None
        };
    let (connection, hosted) =
        if let (Some(archive), Some(runsc)) = (args.runtime_archive, args.runsc) {
            let (connection, hosted) = engine::Connection::host(
                profile,
                archive,
                runsc,
                args.state_dir
                    .or_else(|| cache.as_ref().map(|cache| cache.directory.clone())),
                args.live_checkpoints,
            )?;
            (connection, Some(hosted))
        } else {
            (engine::Connection::external(profile, args.socket), None)
        };
    if prepare_default {
        connection.start();
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let application = adw::Application::builder()
        .application_id(APP_ID)
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    application.connect_startup(|_| register_icon());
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
            if let Some(path) = &root {
                editor.open_project(path);
            }
            *window.borrow_mut() = Some(editor);
        }
    });
    let code = application.run_with_args(&["scrip"]);
    let restart = window
        .borrow_mut()
        .take()
        .and_then(|editor| editor.take_restart());
    drop(application);
    drop(hosted);
    drop(cache);
    if let Some((launcher, project)) = restart {
        drop(runtime);
        let error = updates::restart(&launcher, &restart_args, project.as_deref());
        return Err(format!(
            "Could not restart Scrip using {}. {error}",
            launcher.display()
        )
        .into());
    }
    Ok(code)
}
