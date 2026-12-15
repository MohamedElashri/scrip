use std::cell::RefCell;
use std::rc::Rc;

use gtk::prelude::*;
use sourceview::prelude::*;

pub struct Find {
    pub bar: gtk::SearchBar,
    entry: gtk::SearchEntry,
    view: sourceview::View,
    settings: sourceview::SearchSettings,
    context: RefCell<Option<sourceview::SearchContext>>,
}

impl Find {
    pub fn new(view: &sourceview::View) -> Rc<Self> {
        let bar = gtk::SearchBar::builder().show_close_button(true).build();
        let entry = gtk::SearchEntry::builder()
            .placeholder_text("Find in this file")
            .build();
        let previous = gtk::Button::from_icon_name("go-up-symbolic");
        previous.set_tooltip_text(Some("Previous match"));
        let next = gtk::Button::from_icon_name("go-down-symbolic");
        next.set_tooltip_text(Some("Next match"));
        let controls = gtk::Box::new(gtk::Orientation::Horizontal, 5);
        controls.append(&entry);
        controls.append(&previous);
        controls.append(&next);
        bar.set_child(Some(&controls));
        bar.connect_entry(&entry);
        let settings = sourceview::SearchSettings::new();
        settings.set_wrap_around(true);
        let find = Rc::new(Self {
            bar,
            entry,
            view: view.clone(),
            settings,
            context: RefCell::default(),
        });
        find.bar.connect_search_mode_enabled_notify({
            let weak = Rc::downgrade(&find);
            move |bar| {
                if let Some(find) = weak.upgrade() {
                    if bar.is_search_mode() {
                        find.refresh_context();
                    } else {
                        find.context.borrow_mut().take();
                        find.view.grab_focus();
                    }
                }
            }
        });
        find.entry.connect_changed({
            let weak = Rc::downgrade(&find);
            move |entry| {
                if let Some(find) = weak.upgrade() {
                    let text = entry.text();
                    find.settings
                        .set_search_text((!text.is_empty()).then_some(text.as_str()));
                    find.entry.remove_css_class("error");
                }
            }
        });
        find.entry.connect_activate({
            let weak = Rc::downgrade(&find);
            move |_| {
                if let Some(find) = weak.upgrade() {
                    find.step(true);
                }
            }
        });
        for (button, forward) in [(previous, false), (next, true)] {
            let weak = Rc::downgrade(&find);
            button.connect_clicked(move |_| {
                if let Some(find) = weak.upgrade() {
                    find.step(forward);
                }
            });
        }
        find.view.connect_buffer_notify({
            let weak = Rc::downgrade(&find);
            move |_| {
                if let Some(find) = weak.upgrade() {
                    find.refresh_context();
                }
            }
        });
        find
    }

    pub fn open(&self) {
        self.bar.set_search_mode(true);
        self.entry.grab_focus();
        self.entry.select_region(0, -1);
    }

    fn refresh_context(&self) {
        let buffer = self.view.buffer().downcast::<sourceview::Buffer>().ok();
        let context = buffer
            .filter(|_| self.bar.is_search_mode())
            .map(|buffer| sourceview::SearchContext::new(&buffer, Some(&self.settings)));
        *self.context.borrow_mut() = context;
    }

    fn step(&self, forward: bool) {
        let context = self.context.borrow();
        let Some(context) = context.as_ref() else {
            return;
        };
        let buffer = self.view.buffer();
        let origin = buffer.selection_bounds().map_or_else(
            || buffer.iter_at_mark(&buffer.get_insert()),
            |(start, end)| if forward { end } else { start },
        );
        let hit = if forward {
            context.forward(&origin)
        } else {
            context.backward(&origin)
        };
        if let Some((mut start, end, _)) = hit {
            buffer.select_range(&start, &end);
            self.view.scroll_to_iter(&mut start, 0.1, true, 0.0, 0.3);
            self.entry.remove_css_class("error");
        } else if !self.entry.text().is_empty() {
            self.entry.add_css_class("error");
        }
    }
}
