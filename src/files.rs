use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::Path;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gio, glib};

#[derive(Default)]
struct Directory {
    subdirectories: BTreeMap<String, Directory>,
    files: Vec<String>,
}

struct Node {
    name: String,
    path: String,
    children: Option<gio::ListStore>,
}

pub struct Files {
    pub view: gtk::ListView,
    selection: gtk::SingleSelection,
    context: Rc<RefCell<Option<Context>>>,
}

type Context = Box<dyn Fn(&str, bool, &gtk::Widget, f64, f64)>;

impl Files {
    pub fn new() -> Self {
        let context: Rc<RefCell<Option<Context>>> = Rc::default();
        let factory = gtk::SignalListItemFactory::new();
        factory.connect_setup({
            let context = context.clone();
            move |_, object| {
                let item = object.downcast_ref::<gtk::ListItem>().unwrap();
                let row = gtk::TreeExpander::new();
                let content = gtk::Box::new(gtk::Orientation::Horizontal, 7);
                let icon = gtk::Image::new();
                icon.add_css_class("dim-label");
                let text = gtk::Label::builder()
                    .ellipsize(gtk::pango::EllipsizeMode::Middle)
                    .xalign(0.0)
                    .hexpand(true)
                    .build();
                content.append(&icon);
                content.append(&text);
                row.set_child(Some(&content));
                let click = gtk::GestureClick::new();
                click.set_button(gtk::gdk::BUTTON_SECONDARY);
                let context = context.clone();
                click.connect_pressed(move |gesture, _, x, y| {
                    if let Some(widget) = gesture.widget()
                        && let Some(expander) = widget.downcast_ref::<gtk::TreeExpander>()
                        && let Some(row) = expander.list_row()
                        && let Some(path) = node_path(&row)
                        && let Some(action) = context.borrow().as_ref()
                    {
                        action(&path, row.is_expandable(), &widget, x, y);
                    }
                });
                row.add_controller(click);
                item.set_child(Some(&row));
            }
        });
        factory.connect_bind(|_, object| {
            let item = object.downcast_ref::<gtk::ListItem>().unwrap();
            let Some(row) = item.item().and_downcast::<gtk::TreeListRow>() else {
                return;
            };
            let Some(object) = row.item().and_downcast::<glib::BoxedAnyObject>() else {
                return;
            };
            let node = object.borrow::<Node>();
            let expander = item.child().and_downcast::<gtk::TreeExpander>().unwrap();
            expander.set_list_row(Some(&row));
            let content = expander.child().unwrap();
            let icon = content.first_child().and_downcast::<gtk::Image>().unwrap();
            let text = content.last_child().and_downcast::<gtk::Label>().unwrap();
            icon.set_icon_name(Some(if node.children.is_some() {
                "folder-symbolic"
            } else {
                "text-x-generic-symbolic"
            }));
            text.set_text(&node.name);
            text.set_tooltip_text(Some(&node.path));
        });
        let selection = gtk::SingleSelection::new(None::<gio::ListStore>);
        selection.set_can_unselect(true);
        let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
        view.set_single_click_activate(true);
        view.add_css_class("file-list");
        Self {
            view,
            selection,
            context,
        }
    }

    pub fn connect_context(&self, callback: impl Fn(&str, bool, &gtk::Widget, f64, f64) + 'static) {
        self.context.replace(Some(Box::new(callback)));
    }

    pub fn populate(&self, paths: &[String]) {
        let mut tree = Directory::default();
        for path in paths {
            let mut directory = &mut tree;
            if let Some((parent, _)) = path.rsplit_once('/') {
                for name in parent.split('/') {
                    directory = directory.subdirectories.entry(name.into()).or_default();
                }
            }
            directory.files.push(path.clone());
        }
        let model = gtk::TreeListModel::new(tree.model(""), false, false, |object| {
            object
                .downcast_ref::<glib::BoxedAnyObject>()?
                .borrow::<Node>()
                .children
                .clone()
                .map(|children| children.upcast())
        });
        self.selection.set_model(Some(&model));
        // Put the common chapter directory within one click on long projects.
        for index in 0..model.n_items() {
            let Some(row) = model.row(index) else {
                continue;
            };
            if node_path(&row).as_deref() == Some("chapters") {
                row.set_expanded(true);
                break;
            }
        }
    }

    pub fn activate(&self, index: u32) -> Option<String> {
        let row = self
            .selection
            .item(index)
            .and_downcast::<gtk::TreeListRow>()?;
        if row.is_expandable() {
            row.set_expanded(!row.is_expanded());
            return None;
        }
        node_path(&row)
    }

    pub fn select(&self, path: &str) {
        let Some(model) = self.selection.model().and_downcast::<gtk::TreeListModel>() else {
            return;
        };
        let mut index = 0;
        while let Some(row) = model.row(index) {
            if let Some(current) = node_path(&row) {
                if current == path {
                    self.selection.set_selected(index);
                    break;
                }
                if path
                    .strip_prefix(&current)
                    .is_some_and(|suffix| suffix.starts_with('/'))
                {
                    row.set_expanded(true);
                }
            }
            index += 1;
        }
    }
}

impl Directory {
    fn model(self, parent: &str) -> gio::ListStore {
        let model = gio::ListStore::new::<glib::BoxedAnyObject>();
        for path in self.files {
            let name = Path::new(&path)
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            model.append(&glib::BoxedAnyObject::new(Node {
                name,
                path,
                children: None,
            }));
        }
        let mut directories = self.subdirectories.into_iter().collect::<Vec<_>>();
        directories.sort_by_key(|(name, _)| !matches!(name.as_str(), "chapters" | "sections"));
        for (name, child) in directories {
            let path = if parent.is_empty() {
                name.clone()
            } else {
                format!("{parent}/{name}")
            };
            let children = child.model(&path);
            model.append(&glib::BoxedAnyObject::new(Node {
                name,
                path,
                children: Some(children),
            }));
        }
        model
    }
}

fn node_path(row: &gtk::TreeListRow) -> Option<String> {
    let item = row.item().and_downcast::<glib::BoxedAnyObject>()?;
    Some(item.borrow::<Node>().path.clone())
}
