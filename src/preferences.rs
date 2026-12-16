use std::cell::Cell;
use std::io;
use std::rc::Rc;

use adw::prelude::*;

use crate::settings::{FONT_SIZE_MAX, FONT_SIZE_MIN, Settings, TAB_WIDTH_MAX, TAB_WIDTH_MIN};
use crate::theme::Theme;

struct Controls {
    theme: adw::ComboRow,
    font: gtk::FontButton,
    font_size: gtk::SpinButton,
    line_numbers: gtk::Switch,
    wrap_lines: gtk::Switch,
    highlight_current_line: gtk::Switch,
    tab_width: gtk::SpinButton,
    indent_with_spaces: gtk::Switch,
    live_preview: gtk::Switch,
    continuous_pdf: gtk::Switch,
}

impl Controls {
    fn add_to(page: &adw::PreferencesPage) -> Self {
        let appearance = adw::PreferencesGroup::builder().title("Appearance").build();
        let labels = Theme::CHOICES.map(|(_, label)| label);
        let theme = adw::ComboRow::builder()
            .title("Theme")
            .model(&gtk::StringList::new(&labels))
            .build();
        appearance.add(&theme);
        page.add(&appearance);

        let editor = adw::PreferencesGroup::builder().title("Editor").build();
        let font = gtk::FontButton::new();
        font.set_level(gtk::FontChooserLevel::FAMILY);
        font.set_title("Choose Editor Font");
        font.set_use_size(false);
        add_row(&editor, "Font family", &font);
        let font_size = spin(&editor, "Font size (pt)", FONT_SIZE_MIN, FONT_SIZE_MAX);
        let line_numbers = toggle(&editor, "Line numbers");
        let wrap_lines = toggle(&editor, "Wrap long lines");
        let highlight_current_line = toggle(&editor, "Highlight current line");
        let tab_width = spin(&editor, "Tab width", TAB_WIDTH_MIN, TAB_WIDTH_MAX);
        let indent_with_spaces = toggle(&editor, "Insert spaces instead of tabs");
        page.add(&editor);

        let preview = adw::PreferencesGroup::builder().title("Preview").build();
        let live_preview = toggle(&preview, "Live preview");
        let continuous_pdf = toggle(&preview, "Continuous PDF scrolling");
        page.add(&preview);

        Self {
            theme,
            font,
            font_size,
            line_numbers,
            wrap_lines,
            highlight_current_line,
            tab_width,
            indent_with_spaces,
            live_preview,
            continuous_pdf,
        }
    }

    fn set(&self, settings: &Settings) {
        let theme = Theme::CHOICES
            .iter()
            .position(|(choice, _)| *choice == settings.theme);
        self.theme.set_selected(theme.unwrap_or(0) as u32);
        let mut description = gtk::pango::FontDescription::new();
        description.set_family(&settings.font_family);
        self.font.set_font_desc(&description);
        self.font_size.set_value(f64::from(settings.font_size));
        self.line_numbers.set_active(settings.line_numbers);
        self.wrap_lines.set_active(settings.wrap_lines);
        self.highlight_current_line
            .set_active(settings.highlight_current_line);
        self.tab_width.set_value(f64::from(settings.tab_width));
        self.indent_with_spaces
            .set_active(settings.indent_with_spaces);
        self.live_preview.set_active(settings.live_preview);
        self.continuous_pdf.set_active(settings.continuous_pdf);
    }

    fn settings(&self) -> Settings {
        Settings {
            theme: Theme::CHOICES
                .get(self.theme.selected() as usize)
                .map(|(theme, _)| *theme)
                .unwrap_or_default(),
            font_family: self
                .font
                .font_desc()
                .and_then(|description| description.family())
                .map(String::from)
                .unwrap_or_default(),
            font_size: self.font_size.value_as_int() as u32,
            line_numbers: self.line_numbers.is_active(),
            wrap_lines: self.wrap_lines.is_active(),
            highlight_current_line: self.highlight_current_line.is_active(),
            tab_width: self.tab_width.value_as_int() as u32,
            indent_with_spaces: self.indent_with_spaces.is_active(),
            live_preview: self.live_preview.is_active(),
            continuous_pdf: self.continuous_pdf.is_active(),
        }
    }
}

pub fn show(
    parent: &adw::ApplicationWindow,
    settings: &Settings,
    update: impl Fn(Settings) -> io::Result<()> + 'static,
) {
    let window = page_window(parent, "Preferences", 540, 760);
    let page = adw::PreferencesPage::new();
    let controls = Rc::new(Controls::add_to(&page));
    controls.set(settings);
    let resetting = Rc::new(Cell::new(false));
    let publish = Rc::new({
        let controls = Rc::downgrade(&controls);
        let window = window.downgrade();
        let resetting = resetting.clone();
        move || {
            if resetting.get() {
                return;
            }
            if let Some(controls) = controls.upgrade()
                && let Err(error) = update(controls.settings())
                && let Some(window) = window.upgrade()
            {
                window.add_toast(adw::Toast::new(&format!(
                    "Could not save preferences. {error}"
                )));
            }
        }
    });
    controls.theme.connect_selected_notify({
        let publish = publish.clone();
        move |_| publish()
    });
    controls.font.connect_font_set({
        let publish = publish.clone();
        move |_| publish()
    });
    for spin in [&controls.font_size, &controls.tab_width] {
        let publish = publish.clone();
        spin.connect_value_changed(move |_| publish());
    }
    for switch in [
        &controls.line_numbers,
        &controls.wrap_lines,
        &controls.highlight_current_line,
        &controls.indent_with_spaces,
        &controls.live_preview,
        &controls.continuous_pdf,
    ] {
        let publish = publish.clone();
        switch.connect_active_notify(move |_| publish());
    }

    let defaults = adw::PreferencesGroup::new();
    let reset = gtk::Button::with_label("Restore defaults");
    reset.add_css_class("flat");
    reset.set_halign(gtk::Align::End);
    reset.connect_clicked(move |_| {
        resetting.set(true);
        controls.set(&Settings::default());
        resetting.set(false);
        publish();
    });
    defaults.add(&reset);
    page.add(&defaults);
    window.add(&page);
    window.present();
}

pub fn show_about(parent: &adw::ApplicationWindow, profile: &str) {
    let debug_info = format!(
        "Scrip {}\nGTK {}.{}.{}\nlibadwaita {}.{}.{}\nGtkSourceView {}.{}.{}\nhlatex profile {profile}",
        env!("CARGO_PKG_VERSION"),
        gtk::major_version(),
        gtk::minor_version(),
        gtk::micro_version(),
        adw::major_version(),
        adw::minor_version(),
        adw::micro_version(),
        sourceview::major_version(),
        sourceview::minor_version(),
        sourceview::micro_version(),
    );
    let window = adw::AboutWindow::builder()
        .title("About Scrip")
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .application_name("Scrip")
        .application_icon("accessories-text-editor")
        .developer_name("Mohamed Elashri")
        .license_type(gtk::License::Apache20)
        .website("https://github.com/MohamedElashri/scrip")
        .issue_url("https://github.com/MohamedElashri/scrip/issues")
        .version(env!("CARGO_PKG_VERSION"))
        .comments("A native Linux LaTeX editor powered by hlatex.")
        .debug_info(debug_info)
        .debug_info_filename("scrip-system-information.txt")
        .build();
    window.add_css_class("scrip-dialog");
    window.present();
}

pub fn show_shortcuts(parent: &adw::ApplicationWindow) {
    let Some(app) = parent.application() else {
        return;
    };
    let window = page_window(parent, "Keyboard Shortcuts", 480, 660);
    let page = adw::PreferencesPage::new();
    for (title, shortcuts) in [
        (
            "Project",
            &[
                ("Open project", "open"),
                ("New project", "new-project"),
                ("Rename or move source", "move-file"),
                ("Save all", "save"),
                ("Export PDF", "export"),
            ][..],
        ),
        (
            "Editor",
            &[
                ("Find in this file", "find"),
                ("Find in Project", "find-project"),
                ("Quick Open", "quick-open"),
                ("Find in PDF", "find-pdf"),
                ("Complete citation or reference", "complete-key"),
                ("Go to definition", "goto-definition"),
                ("Preview at cursor", "preview"),
                ("Show Problems", "problems"),
                ("Increase font size", "increase-font"),
                ("Decrease font size", "decrease-font"),
                ("Reset font size", "reset-font"),
            ][..],
        ),
        (
            "Application",
            &[
                ("Preferences", "preferences"),
                ("Keyboard Shortcuts", "shortcuts"),
            ][..],
        ),
    ] {
        let group = adw::PreferencesGroup::builder().title(title).build();
        for (label, action) in shortcuts {
            if let Some(key) = app.accels_for_action(&format!("win.{action}")).first() {
                add_row(&group, label, &gtk::ShortcutLabel::new(key)).set_focusable(false);
            }
        }
        page.add(&group);
    }
    window.add(&page);
    window.present();
}

fn page_window(
    parent: &adw::ApplicationWindow,
    title: &str,
    width: i32,
    height: i32,
) -> adw::PreferencesWindow {
    let window = adw::PreferencesWindow::builder()
        .title(title)
        .transient_for(parent)
        .modal(true)
        .destroy_with_parent(true)
        .default_width(width)
        .default_height(height)
        .search_enabled(false)
        .build();
    window.add_css_class("scrip-dialog");
    window
}

fn add_row(
    group: &adw::PreferencesGroup,
    title: &str,
    control: &impl IsA<gtk::Widget>,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder().title(title).build();
    control.set_valign(gtk::Align::Center);
    row.add_suffix(control);
    control
        .as_ref()
        .update_relation(&[gtk::accessible::Relation::LabelledBy(&[row.upcast_ref()])]);
    group.add(&row);
    row
}

fn toggle(group: &adw::PreferencesGroup, title: &str) -> gtk::Switch {
    let control = gtk::Switch::new();
    add_row(group, title, &control).set_activatable_widget(Some(&control));
    control
}

fn spin(group: &adw::PreferencesGroup, title: &str, min: u32, max: u32) -> gtk::SpinButton {
    let control = gtk::SpinButton::with_range(f64::from(min), f64::from(max), 1.0);
    control.set_numeric(true);
    add_row(group, title, &control);
    control
}
