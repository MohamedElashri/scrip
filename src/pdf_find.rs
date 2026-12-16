use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;
use hlatex::model::Sha256Digest;
use hlatex::service::{PdfMatch, client};
use tokio::runtime::Handle;
use tokio::task::AbortHandle;

use crate::engine::Connection;
use crate::navigation;

pub struct Target {
    pub engine: Connection,
    pub project: String,
    pub revision: i64,
    pub snapshot: Sha256Digest,
}

#[derive(Default)]
struct Search {
    serial: Cell<u64>,
    request: RefCell<Option<AbortHandle>>,
    hits: RefCell<Vec<PdfMatch>>,
}

impl Search {
    fn cancel(&self) -> u64 {
        if let Some(task) = self.request.take() {
            task.abort();
        }
        let serial = self.serial.get() + 1;
        self.serial.set(serial);
        serial
    }
}

pub fn present(
    parent: &adw::ApplicationWindow,
    runtime: &Handle,
    target: Target,
    open: impl Fn(&PdfMatch, &[PdfMatch], bool) + 'static,
) {
    let dialog = gtk::Dialog::builder()
        .title("Find in PDF")
        .transient_for(parent)
        .destroy_with_parent(true)
        .modal(true)
        .default_width(620)
        .default_height(440)
        .build();
    dialog.add_button("Close", gtk::ResponseType::Close);
    let source = dialog.add_button("Go to Source", gtk::ResponseType::Apply);
    source.set_sensitive(false);
    let button = dialog.add_button("Search", gtk::ResponseType::Accept);
    let (entry, list, status) = navigation::chooser(&dialog, "Search verified PDF text");
    button.set_sensitive(false);
    let target = Rc::new(target);
    let search = Rc::new(Search::default());
    let submit = {
        let runtime = runtime.clone();
        let search = search.clone();
        let entry = entry.downgrade();
        let list = list.downgrade();
        let status = status.downgrade();
        move || {
            let (Some(entry), Some(list), Some(status)) =
                (entry.upgrade(), list.upgrade(), status.upgrade())
            else {
                return;
            };
            let query = entry.text().trim().to_owned();
            if query.is_empty() {
                return;
            }
            let serial = search.cancel();
            search.hits.borrow_mut().clear();
            navigation::clear(&list);
            status.set_text("Searching…");
            let (engine, project, revision, snapshot) = (
                target.engine.clone(),
                target.project.clone(),
                target.revision,
                target.snapshot,
            );
            let task = runtime.spawn(async move {
                let socket = engine.ready().await?;
                client::search_pdf(socket, &project, revision, snapshot, &query)
                    .await
                    .map_err(|error| error.message)
            });
            search.request.replace(Some(task.abort_handle()));
            let weak_list = list.downgrade();
            let weak_status = status.downgrade();
            let search = search.clone();
            glib::spawn_future_local(async move {
                let result = task.await;
                if search.serial.get() != serial {
                    return;
                }
                search.request.take();
                let (Some(list), Some(status)) = (weak_list.upgrade(), weak_status.upgrade())
                else {
                    return;
                };
                match result {
                    Ok(Ok(response)) => {
                        let count = response.matches.len();
                        status.set_text(&match (count, response.more) {
                            (0, _) => "No matches in the verified PDF".into(),
                            (1, _) => "1 match".into(),
                            (_, true) => format!("First {count} matches"),
                            (_, false) => format!("{count} matches"),
                        });
                        for hit in &response.matches {
                            list.append(&navigation::row(
                                &hit.excerpt,
                                &format!("Page {}", hit.page),
                            ));
                        }
                        search.hits.replace(response.matches);
                        navigation::select_first(&list);
                    }
                    Ok(Err(message)) => status.set_text(&message),
                    Err(_) => status.set_text("Could not search the PDF"),
                }
            });
        }
    };
    entry.connect_changed({
        let (search, list, status) = (search.clone(), list.clone(), status.clone());
        move |entry| {
            search.cancel();
            search.hits.borrow_mut().clear();
            navigation::clear(&list);
            status.set_text("");
            button.set_sensitive(!entry.text().trim().is_empty());
        }
    });
    entry.connect_activate({
        let submit = submit.clone();
        move |_| submit()
    });
    navigation::connect_search_keys(&entry, &list);
    list.connect_row_selected(move |_, row| source.set_sensitive(row.is_some()));
    let open = Rc::new(open);
    list.connect_row_activated({
        let (search, dialog, open) = (search.clone(), dialog.downgrade(), open.clone());
        move |_, row| {
            if let Some(hit) = search.hits.borrow().get(row.index() as usize).cloned() {
                if let Some(dialog) = dialog.upgrade() {
                    dialog.close();
                }
                open(&hit, &search.hits.borrow(), false);
            }
        }
    });
    dialog.connect_response({
        let search = search.clone();
        move |dialog, response| match response {
            gtk::ResponseType::Accept => submit(),
            gtk::ResponseType::Apply => {
                if let Some(hit) = list
                    .selected_row()
                    .and_then(|row| search.hits.borrow().get(row.index() as usize).cloned())
                {
                    dialog.close();
                    open(&hit, &search.hits.borrow(), true);
                }
            }
            _ => dialog.close(),
        }
    });
    dialog.connect_close_request(move |_| {
        search.cancel();
        glib::Propagation::Proceed
    });
    dialog.present();
    entry.grab_focus();
}
