use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use hlatex::model::{Location, Sha256Digest};
use rustix::fs::{Mode, OFlags, open};
use tokio::runtime::Handle;

use crate::{navigation, project_index::read_source};

const MAX_HITS: usize = 1000;
const MAX_SOURCE: usize = 16 * 1024 * 1024;

pub struct Inputs {
    pub directory: PathBuf,
    pub paths: Vec<String>,
    pub buffers: BTreeMap<String, String>,
}

pub struct Match {
    pub location: Location,
    pub before: String,
    pub after: Option<String>,
}

pub struct Replacement {
    pub expected: Sha256Digest,
    pub offsets: Vec<(i32, i32)>,
}

pub struct Plan {
    pub matches: Vec<Match>,
    pub files: BTreeMap<String, Replacement>,
    pub replacement: Option<String>,
    more: bool,
    skipped: usize,
}

fn find(
    inputs: Inputs,
    text: &str,
    case: bool,
    replacement: Option<String>,
) -> Result<Plan, String> {
    let regex = regex::RegexBuilder::new(&regex::escape(text))
        .case_insensitive(!case)
        .build()
        .map_err(|error| error.to_string())?;
    let root = open(
        &inputs.directory,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| error.to_string())?;
    let mut plan = Plan {
        matches: Vec::new(),
        files: BTreeMap::new(),
        replacement,
        more: false,
        skipped: 0,
    };
    for path in inputs.paths {
        let disk;
        let contents = if let Some(text) = inputs.buffers.get(&path) {
            text
        } else {
            disk = read_source(&root, &path, MAX_SOURCE);
            let Some(contents) = disk.as_ref() else {
                plan.skipped += 1;
                continue;
            };
            contents
        };
        let (mut chars, mut previous, mut line, mut column, mut line_start) = (0, 0, 1, 1, 0);
        let mut offsets = Vec::new();
        for hit in regex.find_iter(contents) {
            if plan.matches.len() == MAX_HITS {
                plan.more = true;
                return Ok(plan);
            }
            for (relative, character) in contents[previous..hit.start()].char_indices() {
                chars += 1;
                if character == '\n' {
                    line += 1;
                    column = 1;
                    line_start = previous + relative + 1;
                } else {
                    column += 1;
                }
            }
            previous = hit.start();
            // Keep the match visible even on a line wider than the results pane.
            let context = contents[line_start..hit.start()]
                .char_indices()
                .rev()
                .nth(45)
                .map_or(line_start, |(offset, _)| line_start + offset);
            let suffix = contents[hit.end()..]
                .chars()
                .take(65)
                .take_while(|character| *character != '\n')
                .collect::<String>();
            let before = format!(
                "{}{}{}",
                &contents[context..hit.start()],
                hit.as_str(),
                suffix
            );
            let after = plan
                .replacement
                .as_ref()
                .map(|replace| format!("{}{}{}", &contents[context..hit.start()], replace, suffix));
            offsets.push((chars, chars + hit.as_str().chars().count() as i32));
            plan.matches.push(Match {
                location: Location {
                    path: path.clone(),
                    line: Some(line),
                    column: Some(column),
                },
                before,
                after,
            });
        }
        if plan.replacement.is_some() && !offsets.is_empty() {
            plan.files.insert(
                path,
                Replacement {
                    expected: Sha256Digest::of(contents.as_bytes()),
                    offsets,
                },
            );
        }
    }
    Ok(plan)
}

pub fn present(
    parent: &adw::ApplicationWindow,
    runtime: &Handle,
    inputs: impl Fn() -> Option<Inputs> + 'static,
    jump: impl Fn(&Location) + 'static,
    apply: impl Fn(&Plan) -> Result<(), String> + 'static,
) {
    let dialog = gtk::Dialog::builder()
        .title("Find in Project")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(680)
        .default_height(500)
        .build();
    dialog.add_button("Close", gtk::ResponseType::Close);
    let apply_button = dialog.add_button("Apply Replacements", gtk::ResponseType::Apply);
    apply_button.set_sensitive(false);
    let search_button = dialog
        .add_button("Find", gtk::ResponseType::Accept)
        .downcast::<gtk::Button>()
        .expect("dialog action button");
    let (entry, list, status) = navigation::chooser(&dialog, "Text to find in project sources");
    let case = gtk::CheckButton::with_label("Match case");
    let replacing = gtk::CheckButton::with_label("Replace");
    let replacement = gtk::Entry::builder()
        .placeholder_text("Replacement text")
        .hexpand(true)
        .visible(false)
        .build();
    let options = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    options.append(&case);
    options.append(&replacing);
    options.append(&replacement);
    dialog
        .content_area()
        .insert_child_after(&options, Some(&entry));
    let serial = Rc::new(Cell::new(0_u64));
    let plan = Rc::new(RefCell::new(None::<Plan>));
    let clear = {
        let (serial, plan, list, status, apply_button) = (
            serial.clone(),
            plan.clone(),
            list.clone(),
            status.clone(),
            apply_button.clone(),
        );
        move || {
            serial.set(serial.get() + 1);
            plan.take();
            navigation::clear(&list);
            apply_button.set_sensitive(false);
            status.set_text("");
        }
    };
    entry.connect_changed({
        let clear = clear.clone();
        move |_| clear()
    });
    replacement.connect_changed({
        let clear = clear.clone();
        move |_| clear()
    });
    case.connect_toggled({
        let clear = clear.clone();
        move |_| clear()
    });
    replacing.connect_toggled({
        let replacement = replacement.clone();
        move |toggle| {
            clear();
            replacement.set_visible(toggle.is_active());
            search_button.set_label(if toggle.is_active() {
                "Preview Replacements"
            } else {
                "Find"
            });
        }
    });
    let run = {
        let runtime = runtime.clone();
        let (serial, plan, status, apply_button, list) = (
            serial.clone(),
            plan.clone(),
            status.clone(),
            apply_button.clone(),
            list.clone(),
        );
        let (entry, case, replacing, replacement) = (
            entry.downgrade(),
            case.downgrade(),
            replacing.downgrade(),
            replacement.downgrade(),
        );
        Rc::new(move || {
            let (Some(entry), Some(case), Some(replacing), Some(replacement)) = (
                entry.upgrade(),
                case.upgrade(),
                replacing.upgrade(),
                replacement.upgrade(),
            ) else {
                return;
            };
            let query = entry.text().to_string();
            if query.is_empty() {
                return;
            }
            if query.len() > 4096 || replacement.text().len() > 4096 {
                status.set_text("Search and replacement text must each fit in 4 KB.");
                return;
            }
            let Some(inputs) = inputs() else {
                status.set_text("The project has changed.");
                return;
            };
            let next = serial.get() + 1;
            serial.set(next);
            plan.take();
            navigation::clear(&list);
            apply_button.set_sensitive(false);
            status.set_text("Searching…");
            let replacement = replacing
                .is_active()
                .then(|| replacement.text().to_string());
            let case = case.is_active();
            let task = runtime.spawn_blocking(move || find(inputs, &query, case, replacement));
            let (serial, plan, status, list, apply_button) = (
                serial.clone(),
                plan.clone(),
                status.downgrade(),
                list.downgrade(),
                apply_button.downgrade(),
            );
            glib::spawn_future_local(async move {
                let result = task.await;
                if serial.get() != next {
                    return;
                }
                let (Some(status), Some(list), Some(button)) =
                    (status.upgrade(), list.upgrade(), apply_button.upgrade())
                else {
                    return;
                };
                match result {
                    Ok(Ok(found)) => {
                        let summary = match (found.more, found.skipped) {
                            (true, _) => format!(
                                "First {MAX_HITS} matches. Narrow the search to replace text."
                            ),
                            (false, 0) => format!("{} matches", found.matches.len()),
                            (false, skipped) => format!(
                                "{} matches · {skipped} unreadable or oversized files",
                                found.matches.len()
                            ),
                        };
                        status.set_text(&summary);
                        for hit in &found.matches {
                            let detail = hit
                                .after
                                .as_deref()
                                .map(|after| format!("→ {after}"))
                                .unwrap_or_default();
                            let row = gtk::ListBoxRow::new();
                            row.set_child(Some(&navigation::row(
                                &format!("{}  {}", hit.location.line.unwrap_or(1), hit.before),
                                &detail,
                            )));
                            list.append(&row);
                        }
                        button.set_sensitive(
                            !found.more && found.skipped == 0 && !found.files.is_empty(),
                        );
                        plan.replace(Some(found));
                        list.invalidate_headers();
                        navigation::select_first(&list);
                    }
                    Ok(Err(message)) => status.set_text(&message),
                    Err(_) => status.set_text("Could not search project files."),
                }
            });
        })
    };
    list.set_header_func({
        let plan = plan.clone();
        move |row, previous| {
            let plan = plan.borrow();
            let file = |row: &gtk::ListBoxRow| {
                plan.as_ref()?
                    .matches
                    .get(row.index() as usize)
                    .map(|hit| hit.location.path.as_str())
            };
            if let Some(path) = file(row).filter(|path| previous.and_then(file) != Some(*path)) {
                let header = gtk::Label::builder()
                    .xalign(0.0)
                    .label(path)
                    .margin_start(10)
                    .margin_top(8)
                    .build();
                header.add_css_class("heading");
                row.set_header(Some(&header));
            } else {
                row.set_header(gtk::Widget::NONE);
            }
        }
    });
    entry.connect_activate({
        let run = run.clone();
        move |_| run()
    });
    replacement.connect_activate({
        let run = run.clone();
        move |_| run()
    });
    navigation::connect_search_keys(&entry, &list);
    list.connect_row_activated({
        let plan = plan.clone();
        let dialog = dialog.downgrade();
        move |_, row| {
            if let Some(location) = plan
                .borrow()
                .as_ref()
                .and_then(|plan| plan.matches.get(row.index() as usize))
                .map(|hit| hit.location.clone())
            {
                if let Some(dialog) = dialog.upgrade() {
                    dialog.close();
                }
                jump(&location);
            }
        }
    });
    dialog.connect_response(move |dialog, response| match response {
        gtk::ResponseType::Accept => run(),
        gtk::ResponseType::Apply => {
            if let Some(found) = plan.borrow().as_ref() {
                match apply(found) {
                    Ok(()) => dialog.close(),
                    Err(message) => status.set_text(&message),
                }
            }
        }
        _ => dialog.close(),
    });
    dialog.present();
    entry.grab_focus();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_open_buffers_and_returns_character_offsets_for_replacement() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("main.tex"), "contents on disk").unwrap();
        let plan = find(
            Inputs {
                directory: directory.path().into(),
                paths: vec!["main.tex".into()],
                buffers: BTreeMap::from([("main.tex".into(), "αβ\nCase case".into())]),
            },
            "case",
            false,
            Some("result".into()),
        )
        .unwrap();
        assert_eq!(plan.files["main.tex"].offsets, [(3, 7), (8, 12)]);
        assert_eq!(plan.matches[0].location.line, Some(2));
        assert_eq!(plan.matches[0].after.as_deref(), Some("result case"));
    }
}
