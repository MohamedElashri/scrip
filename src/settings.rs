use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use gtk::glib;
use serde::{Deserialize, Serialize};

use crate::theme::Theme;

pub const FONT_SIZE_MIN: u32 = 8;
pub const FONT_SIZE_MAX: u32 = 32;
pub const TAB_WIDTH_MIN: u32 = 2;
pub const TAB_WIDTH_MAX: u32 = 8;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Settings {
    pub theme: Theme,
    pub font_family: String,
    pub font_size: u32,
    pub line_numbers: bool,
    pub wrap_lines: bool,
    pub highlight_current_line: bool,
    pub tab_width: u32,
    pub indent_with_spaces: bool,
    pub live_preview: bool,
    pub continuous_pdf: bool,
    pub reopen_recent_project: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: Theme::System,
            font_family: "Monospace".into(),
            font_size: 10,
            line_numbers: true,
            wrap_lines: true,
            highlight_current_line: true,
            tab_width: 4,
            indent_with_spaces: false,
            live_preview: true,
            continuous_pdf: true,
            reopen_recent_project: true,
        }
    }
}

impl Settings {
    pub fn load() -> io::Result<Self> {
        Self::read(&config_dir())
    }

    pub fn save(&self) -> io::Result<()> {
        self.write(&config_dir())
    }

    pub fn with_safe_values(mut self) -> Self {
        let family = self.font_family.trim();
        if family.is_empty() || family.len() > 256 || family.chars().any(char::is_control) {
            self.font_family = Self::default().font_family;
        } else if family.len() != self.font_family.len() {
            self.font_family = family.into();
        }
        self.font_size = self.font_size.clamp(FONT_SIZE_MIN, FONT_SIZE_MAX);
        self.tab_width = self.tab_width.clamp(TAB_WIDTH_MIN, TAB_WIDTH_MAX);
        self
    }

    pub fn source_font_css(&self) -> String {
        let family = self.font_family.replace('\\', "\\\\").replace('"', "\\\"");
        format!(
            ".scrip-source {{ font-family: \"{family}\", monospace; font-size: {}pt; }}",
            self.font_size
        )
    }

    fn read(directory: &Path) -> io::Result<Self> {
        match fs::read(directory.join("preferences.json")) {
            Ok(bytes) => serde_json::from_slice::<Self>(&bytes)
                .map(Self::with_safe_values)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Read the legacy color scheme preference.
                let theme = match fs::read_to_string(directory.join("theme")) {
                    Ok(name) => Theme::from_name(name.trim()),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Theme::default(),
                    Err(error) => return Err(error),
                };
                Ok(Self {
                    theme,
                    ..Self::default()
                })
            }
            Err(error) => Err(error),
        }
    }

    fn write(&self, directory: &Path) -> io::Result<()> {
        fs::create_dir_all(directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        serde_json::to_writer_pretty(&mut file, self).map_err(io::Error::other)?;
        writeln!(file)?;
        file.persist(directory.join("preferences.json"))?;
        Ok(())
    }
}

fn config_dir() -> PathBuf {
    glib::user_config_dir().join("scrip")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn carries_forward_legacy_theme_and_prefers_saved_preferences() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("theme"), "dark\n").unwrap();
        let legacy = Settings::read(directory.path()).unwrap();
        assert_eq!(
            legacy,
            Settings {
                theme: Theme::Dark,
                ..Settings::default()
            }
        );
        let saved = Settings {
            theme: Theme::Light,
            font_family: "DejaVu Sans Mono".into(),
            font_size: 16,
            line_numbers: false,
            wrap_lines: false,
            highlight_current_line: false,
            tab_width: 2,
            indent_with_spaces: true,
            live_preview: false,
            continuous_pdf: false,
            reopen_recent_project: false,
        };
        saved.write(directory.path()).unwrap();
        assert_eq!(Settings::read(directory.path()).unwrap(), saved);
        Settings::default().write(directory.path()).unwrap();
        assert_eq!(
            Settings::read(directory.path()).unwrap(),
            Settings::default()
        );
    }

    #[test]
    fn normalizes_old_or_hand_edited_preferences() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("preferences.json");
        fs::write(
            &path,
            r#"{"font_size":100,"tab_width":0,"font_family":"\n"}"#,
        )
        .unwrap();
        assert_eq!(
            Settings::read(directory.path()).unwrap(),
            Settings {
                font_size: FONT_SIZE_MAX,
                tab_width: TAB_WIDTH_MIN,
                ..Settings::default()
            }
        );
        fs::write(path, "malformed").unwrap();
        assert_eq!(
            Settings::read(directory.path()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn quotes_persisted_font_names_in_css() {
        let settings = Settings {
            font_family: r#"Font \"Alternate\""#.into(),
            ..Settings::default()
        };
        assert_eq!(
            settings.source_font_css(),
            r#".scrip-source { font-family: "Font \\\"Alternate\\\"", monospace; font-size: 10pt; }"#
        );
    }
}
