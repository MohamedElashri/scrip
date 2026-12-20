use sourceview::prelude::BufferExt;

use gtk::gdk;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

impl Theme {
    pub const CHOICES: [(Self, &'static str); 3] = [
        (Self::System, "Follow system"),
        (Self::Light, "Light"),
        (Self::Dark, "Dark"),
    ];

    pub fn from_name(name: &str) -> Self {
        match name {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::System,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn apply(self) {
        adw::StyleManager::default().set_color_scheme(match self {
            Self::System => adw::ColorScheme::Default,
            Self::Light => adw::ColorScheme::ForceLight,
            Self::Dark => adw::ColorScheme::ForceDark,
        });
    }
}

pub fn install() -> std::io::Result<tempfile::TempDir> {
    // Let libadwaita control the color variant even on desktops whose GTK
    // theme ships separate light and dark themes (such as ZorinBlue-Dark).
    if let Some(settings) = gtk::Settings::default() {
        settings.set_gtk_theme_name(Some("Adwaita"));
    }
    let provider = gtk::CssProvider::new();
    provider.load_from_data(include_str!("style.css"));
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
    let schemes = tempfile::tempdir()?;
    for (name, light) in [("light", true), ("dark", false)] {
        let (paper, ink, gutter, subtle, select, command, math, string) = if light {
            (
                "#fffefd", "#252632", "#f6f5f2", "#696b7a", "#e5e6fb", "#4643a5", "#8e3c66",
                "#84501f",
            )
        } else {
            (
                "#1b1c25", "#e5e3ed", "#21222d", "#a09eae", "#3b3e67", "#b0a9ff", "#f0a8c8",
                "#ebbc89",
            )
        };
        let match_background = if light { "#f4dcb3" } else { "#594932" };
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<style-scheme id="scrip-{name}" name="Scrip {name}" version="1.0">
  <style name="text" foreground="{ink}" background="{paper}"/>
  <style name="cursor" foreground="{command}"/>
  <style name="current-line" background="{gutter}"/>
  <style name="line-numbers" foreground="{subtle}" background="{gutter}"/>
  <style name="selection" foreground="{ink}" background="{select}"/>
  <style name="selection-unfocused" foreground="{ink}" background="{select}"/>
  <style name="search-match" foreground="{ink}" background="{match_background}"/>
  <style name="def:comment" foreground="{subtle}" italic="true"/>
  <style name="def:statement" foreground="{command}"/>
  <style name="def:preprocessor" foreground="{command}"/>
  <style name="def:identifier" foreground="{command}"/>
  <style name="def:special-char" foreground="{math}"/>
  <style name="def:constant" foreground="{math}"/>
  <style name="def:string" foreground="{string}"/>
  <style name="def:error" foreground="{math}" underline="error"/>
</style-scheme>"#
        );
        std::fs::write(schemes.path().join(format!("{name}.xml")), xml)?;
    }
    // Use the shared manager because new buffers are created as files are opened.
    let shared = sourceview::StyleSchemeManager::default();
    shared.append_search_path(&schemes.path().to_string_lossy());
    shared.force_rescan();
    Ok(schemes)
}

pub fn style_buffer(buffer: &sourceview::Buffer, dark: bool) {
    let name = if dark { "scrip-dark" } else { "scrip-light" };
    let scheme = sourceview::StyleSchemeManager::default().scheme(name);
    buffer.set_style_scheme(scheme.as_ref());
}
