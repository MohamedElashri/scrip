use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use hlatex::model::{Location, Sha256Digest};
use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};
use serde::{Deserialize, Serialize};

use crate::project_index::Symbol;

const MAX_RECENT: usize = 12;
const MAX_RECENT_BYTES: u64 = 128 * 1024;

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct Recent {
    pub root: PathBuf,
    pub file: String,
    pub line: u32,
    pub column: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pdf: Option<RecentPdf>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
pub struct RecentPdf {
    pub snapshot: Sha256Digest,
    pub page: usize,
    pub secondary: bool,
}

impl Recent {
    pub fn name(&self) -> String {
        self.root
            .parent()
            .and_then(Path::file_name)
            .or_else(|| self.root.file_name())
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    pub fn location(&self) -> Location {
        Location {
            path: self.file.clone(),
            line: Some(self.line),
            column: Some(self.column),
        }
    }
}

#[derive(Default)]
pub struct History(Vec<Recent>);

impl History {
    pub fn load() -> Self {
        let data = (|| {
            let mut file = File::open(history_path()).ok()?.take(MAX_RECENT_BYTES + 1);
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).ok()?;
            if bytes.len() as u64 > MAX_RECENT_BYTES {
                return None;
            }
            serde_json::from_slice::<Vec<Recent>>(&bytes).ok()
        })();
        let mut history = data.unwrap_or_default();
        history.retain(|entry| entry.root.is_absolute());
        history.truncate(MAX_RECENT);
        Self(history)
    }

    pub fn entries(&self) -> impl Iterator<Item = &Recent> {
        self.0.iter()
    }

    pub fn available(&self) -> impl Iterator<Item = &Recent> {
        self.entries().filter(|recent| recent.root.is_file())
    }

    pub fn recent(&self, root: &Path) -> Option<&Recent> {
        self.0.iter().find(|entry| entry.root == root)
    }

    pub fn record(&mut self, entry: Recent) -> io::Result<()> {
        if self.0.first() == Some(&entry) {
            return Ok(());
        }
        let path = history_path();
        let directory = path.parent().expect("history parent");
        fs::create_dir_all(directory)?;
        let lock = open(
            directory.join("recent-projects.lock"),
            OFlags::CREATE | OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )?;
        flock(&lock, FlockOperation::LockExclusive)?;
        let mut history = Self::load().0;
        history.retain(|previous| previous.root.parent() != entry.root.parent());
        history.insert(0, entry);
        history.truncate(MAX_RECENT);
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer(&mut file, &history).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.persist(path)?;
        self.0 = history;
        Ok(())
    }
}

fn history_path() -> PathBuf {
    glib::user_config_dir().join("scrip/recent-projects.json")
}

pub enum Destination {
    Source(Location),
    Project(PathBuf),
    ChooseProject,
    Command(&'static str),
}

pub struct Choice {
    pub name: String,
    pub detail: String,
    pub destination: Destination,
}

impl Choice {
    pub fn source(symbol: &Symbol) -> Self {
        let place = format!(
            "{}:{}",
            symbol.location.path,
            symbol.location.line.unwrap_or(1)
        );
        let detail = if symbol.detail.is_empty() {
            place
        } else {
            format!("{} · {place}", symbol.detail)
        };
        Self {
            name: symbol.name.clone(),
            detail,
            destination: Destination::Source(symbol.location.clone()),
        }
    }
}

pub fn quick_open(
    parent: &adw::ApplicationWindow,
    choices: Vec<Choice>,
    activate: impl Fn(&Destination) + 'static,
) {
    let dialog = gtk::Dialog::builder()
        .title("Quick Open")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(550)
        .default_height(440)
        .build();
    let (entry, list, status) = chooser(&dialog, "Find a file, heading, label, or project");
    let matches = Rc::new(RefCell::new(Vec::new()));
    let choices = Rc::new(choices);
    let ranked: Vec<_> = choices
        .iter()
        .map(|choice| (choice.name.to_lowercase(), choice.detail.to_lowercase()))
        .collect();
    let populate = {
        let choices = choices.clone();
        let matches = matches.clone();
        let list = list.clone();
        move |query: &str| {
            let query = query.trim().to_lowercase();
            let mut ranks: Vec<_> = ranked
                .iter()
                .enumerate()
                .filter_map(|(index, (name, detail))| {
                    score(&query, name)
                        .or_else(|| score(&query, detail).map(|score| score + 40))
                        .map(|score| (score, index))
                })
                .collect();
            ranks.sort_unstable();
            clear(&list);
            let indices = ranks
                .into_iter()
                .take(50)
                .map(|(_, index)| index)
                .collect::<Vec<_>>();
            for index in &indices {
                let choice = &choices[*index];
                list.append(&row(&choice.name, &choice.detail));
            }
            status.set_text(if indices.is_empty() { "No matches" } else { "" });
            matches.replace(indices);
            select_first(&list);
        }
    };
    populate("");
    entry.connect_changed(move |entry| populate(&entry.text()));
    connect_search_keys(&entry, &list);
    let weak = dialog.downgrade();
    list.connect_row_activated(move |_, row| {
        let index = row.index() as usize;
        if let Some(choice) = matches
            .borrow()
            .get(index)
            .and_then(|index| choices.get(*index))
        {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
            activate(&choice.destination);
        }
    });
    entry.connect_activate({
        let list = list.clone();
        move |_| activate_selected(&list)
    });
    entry.connect_stop_search({
        let dialog = dialog.downgrade();
        move |_| {
            if let Some(dialog) = dialog.upgrade() {
                dialog.close();
            }
        }
    });
    dialog.present();
    entry.grab_focus();
}

pub fn chooser(
    dialog: &gtk::Dialog,
    placeholder: &str,
) -> (gtk::SearchEntry, gtk::ListBox, gtk::Label) {
    let content = dialog.content_area();
    content.set_spacing(8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);
    let entry = gtk::SearchEntry::builder()
        .placeholder_text(placeholder)
        .build();
    let list = gtk::ListBox::new();
    list.add_css_class("boxed-list");
    let scroller = gtk::ScrolledWindow::builder()
        .child(&list)
        .vexpand(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .build();
    let status = gtk::Label::builder().xalign(0.0).wrap(true).build();
    status.add_css_class("dim-label");
    content.append(&entry);
    content.append(&scroller);
    content.append(&status);
    (entry, list, status)
}

pub fn row(title: &str, subtitle: &str) -> gtk::Box {
    let line = gtk::Box::new(gtk::Orientation::Vertical, 2);
    line.set_margin_top(7);
    line.set_margin_bottom(7);
    line.set_margin_start(10);
    line.set_margin_end(10);
    let primary = text_label(title);
    line.append(&primary);
    if !subtitle.is_empty() {
        let secondary = text_label(subtitle);
        secondary.add_css_class("dim-label");
        line.append(&secondary);
    }
    line
}

fn text_label(text: &str) -> gtk::Label {
    gtk::Label::builder()
        .label(text)
        .xalign(0.0)
        .ellipsize(gtk::pango::EllipsizeMode::End)
        .build()
}

pub fn clear(list: &gtk::ListBox) {
    while let Some(row) = list.row_at_index(0) {
        list.remove(&row);
    }
}

pub fn select_first(list: &gtk::ListBox) {
    list.select_row(list.row_at_index(0).as_ref());
}

pub fn activate_selected(list: &gtk::ListBox) {
    if let Some(selected) = list.selected_row() {
        list.emit_by_name::<()>("row-activated", &[&selected]);
    }
}

pub fn connect_search_keys(entry: &gtk::SearchEntry, list: &gtk::ListBox) {
    let keys = gtk::EventControllerKey::new();
    keys.connect_key_pressed({
        let list = list.downgrade();
        move |_, key, _, _| {
            let direction = match key {
                gdk::Key::Down => 1,
                gdk::Key::Up => -1,
                _ => return glib::Propagation::Proceed,
            };
            if let Some(list) = list.upgrade() {
                let current = list.selected_row().map_or(-1, |row| row.index());
                if let Some(next) = list.row_at_index((current + direction).max(0)) {
                    list.select_row(Some(&next));
                    next.grab_focus();
                }
            }
            glib::Propagation::Stop
        }
    });
    entry.add_controller(keys);
}

fn score(query: &str, text: &str) -> Option<usize> {
    if query.is_empty() || query == text {
        return Some(0);
    }
    if let Some(offset) = text.find(query) {
        return Some(1 + offset.min(25));
    }
    let mut chars = query.chars();
    let mut next = chars.next()?;
    for (offset, candidate) in text.chars().enumerate() {
        if candidate == next {
            match chars.next() {
                Some(char) => next = char,
                None => return Some(30 + offset),
            }
        }
    }
    None
}

pub struct Outline {
    pub view: gtk::ListView,
    items: gio::ListStore,
    entries: RefCell<Vec<Symbol>>,
}

impl Outline {
    pub fn new() -> Self {
        let items = gio::ListStore::new::<glib::BoxedAnyObject>();
        let selection = gtk::SingleSelection::new(Some(items.clone()));
        selection.set_autoselect(false);
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup(|_, object| {
            let item = object.downcast_ref::<gtk::ListItem>().unwrap();
            item.set_child(Some(&text_label("")));
        });
        factory.connect_bind(|_, object| {
            let item = object.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(entry) = item.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            let entry = entry.borrow::<Symbol>();
            let label = item.child().and_downcast::<gtk::Label>().unwrap();
            let crate::project_index::Kind::Heading(depth) = entry.kind else {
                return;
            };
            label.set_text(&entry.name);
            label.set_margin_start(i32::from(depth.saturating_sub(1)) * 12 + 6);
            label.set_tooltip_text(Some(&entry.location.path));
        });
        let view = gtk::ListView::new(Some(selection), Some(factory));
        view.set_single_click_activate(true);
        view.add_css_class("file-list");
        Self {
            view,
            items,
            entries: RefCell::default(),
        }
    }

    pub fn populate(&self, entries: Vec<&Symbol>) {
        let mut previous = self.entries.borrow_mut();
        let same_row = |old: &Symbol, new: &Symbol| {
            old.name == new.name && old.kind == new.kind && old.location.path == new.location.path
        };
        let prefix = previous
            .iter()
            .zip(&entries)
            .take_while(|(old, new)| same_row(old, new))
            .count();
        let suffix = previous[prefix..]
            .iter()
            .rev()
            .zip(entries[prefix..].iter().rev())
            .take_while(|(old, new)| same_row(old, new))
            .count();
        let removed = previous.len() - prefix - suffix;
        let added = &entries[prefix..entries.len() - suffix];
        let items: Vec<_> = added
            .iter()
            .map(|entry| glib::BoxedAnyObject::new((*entry).clone()))
            .collect();

        // Locations can move while the row text and tooltip stay the same.
        *previous = entries.into_iter().cloned().collect();
        drop(previous);
        if removed != 0 || !items.is_empty() {
            self.items.splice(prefix as u32, removed as u32, &items);
        }
    }

    pub fn location(&self, index: u32) -> Option<Location> {
        self.entries
            .borrow()
            .get(index as usize)
            .map(|entry| entry.location.clone())
    }
}
