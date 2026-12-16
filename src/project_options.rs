use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use hlatex::model::Sha256Digest;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Options {
    pub root: Option<String>,
    pub profile: Option<String>,
    pub runtime: Option<PathBuf>,
    pub dictionary: Option<String>,
    pub document_dictionaries: BTreeMap<String, String>,
    pub export: Option<PathBuf>,
}

impl Options {
    pub fn load(directory: &Path) -> io::Result<Self> {
        let file = match File::open(config(directory)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(32 * 1024 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > 32 * 1024 {
            return Err(io::Error::other("Project settings are too large"));
        }
        serde_json::from_slice(&bytes).map_err(io::Error::other)
    }

    pub fn save(&self, directory: &Path) -> io::Result<()> {
        let path = config(directory);
        let parent = path.parent().expect("project settings parent");
        fs::create_dir_all(parent)?;
        let mut file = tempfile::NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(&mut file, self).map_err(io::Error::other)?;
        file.write_all(b"\n")?;
        file.persist(path)?;
        Ok(())
    }
}

fn config(directory: &Path) -> PathBuf {
    let id = Sha256Digest::of(directory.as_os_str().as_encoded_bytes());
    gtk::glib::user_config_dir()
        .join("scrip/projects")
        .join(format!("{id}.json"))
}

pub fn root_candidates(directory: &Path) -> io::Result<Vec<String>> {
    let mut candidates = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str().filter(|name| root_name(name))
            && entry.file_type()?.is_file()
        {
            candidates.push(name.to_owned());
        }
    }
    candidates.sort_unstable_by_key(|name| (name != "main.tex", name.clone()));
    Ok(candidates)
}

pub fn root_name(name: &str) -> bool {
    name.len() <= 255
        && name.ends_with(".tex")
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

pub fn create_starter(parent: &Path, name: &str, class: &str) -> io::Result<PathBuf> {
    if !matches!(class, "article" | "report" | "book") || !component(name) {
        return Err(io::Error::other("Enter a valid project name"));
    }
    let directory = parent.join(name);
    fs::create_dir(&directory)?;
    let path = directory.join("main.tex");
    let heading = if class == "article" {
        "section"
    } else {
        "chapter"
    };
    let source = format!(
        "\\documentclass{{{class}}}\n\n\\begin{{document}}\n\n\\{heading}{{Introduction}}\n\n\\end{{document}}\n"
    );
    match OpenOptions::new().create_new(true).write(true).open(&path) {
        Ok(mut file) => {
            if let Err(error) = file.write_all(source.as_bytes()) {
                drop(file);
                let _ = fs::remove_file(&path);
                let _ = fs::remove_dir(&directory);
                return Err(error);
            }
        }
        Err(error) => {
            let _ = fs::remove_dir(&directory);
            return Err(error);
        }
    }
    Ok(path)
}

fn component(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !matches!(name, "." | "..")
        && !name.ends_with(['.', ' '])
        && !name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
}

pub fn source_path(path: &str) -> bool {
    path.len() <= 4095
        && path.split('/').all(component)
        && path
            .rsplit_once('.')
            .is_some_and(|(_, ext)| matches!(ext, "tex" | "sty" | "cls" | "bib"))
}

fn parent_fd<'a>(directory: &Path, path: &'a str) -> io::Result<(rustix::fd::OwnedFd, &'a str)> {
    use rustix::fs::{Mode, OFlags, open, openat};
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    let mut fd = open(directory, flags, Mode::empty())?;
    if !source_path(path) {
        return Err(io::Error::other(
            "Enter a relative path to a LaTeX source file",
        ));
    }
    if let Some((parent, name)) = path.rsplit_once('/') {
        for part in parent.split('/') {
            fd = openat(&fd, part, flags, Mode::empty())?;
        }
        Ok((fd, name))
    } else {
        Ok((fd, path))
    }
}

pub fn new_source(directory: &Path, path: &str) -> io::Result<()> {
    use rustix::fs::{Mode, OFlags, openat};
    let (parent, name) = parent_fd(directory, path)?;
    openat(
        &parent,
        name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    Ok(())
}

pub fn move_source(directory: &Path, from: &str, to: &str) -> io::Result<()> {
    use rustix::fs::{AtFlags, FileType, RenameFlags, renameat_with, statat};
    let (old_parent, old_name) = parent_fd(directory, from)?;
    let (new_parent, new_name) = parent_fd(directory, to)?;
    let file = statat(&old_parent, old_name, AtFlags::SYMLINK_NOFOLLOW)?;
    if FileType::from_raw_mode(file.st_mode) != FileType::RegularFile {
        return Err(io::Error::other(
            "The selected source is no longer a regular file",
        ));
    }
    renameat_with(
        &old_parent,
        old_name,
        &new_parent,
        new_name,
        RenameFlags::NOREPLACE,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_and_moves_sources_without_overwriting_or_traversing_links() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let file = create_starter(root.path(), "Thesis", "report").unwrap();
        let project = file.parent().unwrap();
        fs::create_dir(project.join("chapters")).unwrap();
        new_source(project, "intro.tex").unwrap();
        assert!(move_source(project, "intro.tex", "main.tex").is_err());
        std::os::unix::fs::symlink(outside.path(), project.join("link")).unwrap();
        assert!(move_source(project, "intro.tex", "link/intro.tex").is_err());
        move_source(project, "intro.tex", "chapters/introduction.tex").unwrap();
        assert!(project.join("chapters/introduction.tex").is_file());
        assert!(!project.join("intro.tex").exists());
    }
}
