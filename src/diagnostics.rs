use std::fmt::Write as _;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;
use hlatex::model::BuildError;
use hlatex::service::{EngineInfo, client};

use crate::engine::Connection;

pub fn present(
    parent: &adw::ApplicationWindow,
    connection: &Connection,
    runtime: &tokio::runtime::Handle,
    error: Option<Rc<BuildError>>,
) {
    let dialog = gtk::Dialog::builder()
        .title("Build Diagnostics")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(510)
        .default_height(355)
        .build();
    dialog.add_button("Close", gtk::ResponseType::Close);
    dialog.add_button("Copy Report", gtk::ResponseType::Apply);
    let contents = dialog.content_area();
    contents.set_spacing(12);
    for set in [
        gtk::Widget::set_margin_top,
        gtk::Widget::set_margin_bottom,
        gtk::Widget::set_margin_start,
        gtk::Widget::set_margin_end,
    ] {
        set(contents.upcast_ref(), 16);
    }

    let view = gtk::TextView::builder()
        .editable(false)
        .monospace(true)
        .wrap_mode(gtk::WrapMode::WordChar)
        .accessible_role(gtk::AccessibleRole::TextBox)
        .build();
    view.update_property(&[gtk::accessible::Property::Label("Diagnostic report")]);
    let buffer = view.buffer();
    let scroller = gtk::ScrolledWindow::builder()
        .child(&view)
        .vexpand(true)
        .has_frame(true)
        .build();
    contents.append(&scroller);
    let excerpt = gtk::CheckButton::with_label(
        "Include compiler excerpt (may contain source text and paths)",
    );
    excerpt.set_sensitive(error.as_ref().is_some_and(|error| {
        matches!(
            error.stage,
            hlatex::model::Stage::Tex | hlatex::model::Stage::Build
        )
    }));
    contents.append(&excerpt);

    let selected_profile = connection.profile.id().to_owned();
    let version = if connection.is_hosted() {
        hlatex::VERSION
    } else {
        "Unavailable"
    };
    let initial = Rc::new(std::cell::RefCell::new((
        version.to_owned(),
        selected_profile,
    )));
    let update = {
        let info = initial.clone();
        let buffer = buffer.clone();
        move |include| {
            let (version, profile) = &*info.borrow();
            buffer.set_text(&report(version, profile, error.as_deref(), include));
        }
    };
    update(false);
    excerpt.connect_toggled({
        let update = update.clone();
        move |toggle| update(toggle.is_active())
    });
    dialog.connect_response(move |dialog, response| {
        if response == gtk::ResponseType::Apply {
            dialog.clipboard().set_text(&buffer.text(
                &buffer.start_iter(),
                &buffer.end_iter(),
                false,
            ));
        } else {
            dialog.close();
        }
    });
    if let Some(socket) = connection
        .socket
        .clone()
        .filter(|_| !connection.is_hosted())
    {
        let query = runtime.spawn(async move {
            tokio::time::timeout(Duration::from_secs(1), client::engine_info(&socket)).await
        });
        let toggle = excerpt.downgrade();
        glib::spawn_future_local(async move {
            if let Ok(Ok(Ok(EngineInfo {
                version, profile, ..
            }))) = query.await
                && let Some(toggle) = toggle.upgrade()
            {
                initial.replace((version, profile));
                update(toggle.is_active());
            }
        });
    }
    dialog.present();
}

fn report(
    version: &str,
    profile: &str,
    error: Option<&BuildError>,
    include_excerpt: bool,
) -> String {
    let mut report = format!(
        "Scrip {}\nhlatex {version}\nProfile {profile}\n",
        env!("CARGO_PKG_VERSION")
    );
    let Some(error) = error else {
        report.push_str("\nNo build failure in this project.\n");
        return report;
    };
    let _ = writeln!(
        report,
        "\nLast build failure\nStage {:?}\nCode {}",
        error.stage,
        error.code.as_str()
    );
    if let Some(pass) = error.pass {
        let _ = writeln!(report, "Pass {pass}");
    }
    if include_excerpt {
        report.push_str("\nCompiler excerpt\n");
        for item in std::iter::once(error).chain(error.related.iter().take(3)) {
            report.extend(
                item.message
                    .chars()
                    .filter(|character| !character.is_control())
                    .take(200),
            );
            report.push('\n');
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use hlatex::model::{ErrorCode, Location, Stage};

    #[test]
    fn default_report_omits_project_paths_and_compiler_text() {
        let mut error = BuildError::new(
            Stage::Tex,
            ErrorCode::UndefinedControlSequence,
            "private command",
        );
        error.pass = Some(2);
        error.location = Some(Location {
            path: "private-path.tex".into(),
            line: Some(5),
            column: None,
        });
        error.related.push(BuildError::new(
            Stage::Tex,
            ErrorCode::TexFailed,
            "private source\u{1b}",
        ));
        let safe = report("0.3.0", "tl-xe-1", Some(&error), false);
        assert!(safe.contains("UNDEFINED_CONTROL_SEQUENCE") && safe.contains("Pass 2"));
        assert!(!safe.contains("private"));
        let detailed = report("0.3.0", "tl-xe-1", Some(&error), true);
        assert!(detailed.contains("private command") && detailed.contains("private source"));
        assert!(!detailed.contains("private-path.tex") && !detailed.contains('\u{1b}'));
    }
}
