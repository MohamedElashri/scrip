use std::collections::BTreeMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use gtk::glib;
use hlatex::model::Sha256Digest;
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};

const MAX_JOURNAL: u64 = 128 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
pub struct Draft {
    pub base: Sha256Digest,
    pub text: String,
}

pub type Drafts = BTreeMap<String, Draft>;

pub struct Recovery {
    directory: tempfile::TempDir,
    _lock: File,
    sequence: AtomicU64,
    writer: Mutex<()>,
}

pub struct Pending {
    directory: PathBuf,
    pub drafts: Drafts,
    _lock: File,
}

fn project_directory(scope: &str) -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|directory| directory.is_absolute())
        .unwrap_or_else(|| glib::home_dir().join(".local/state"))
        .join("scrip")
        .join("recovery")
        .join(scope)
}

fn lock(directory: &Path) -> io::Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join("lock"))?;
    flock(&file, FlockOperation::NonBlockingLockExclusive)?;
    Ok(file)
}

impl Recovery {
    pub fn new(scope: &str) -> io::Result<Self> {
        Self::in_directory(&project_directory(scope))
    }

    fn in_directory(parent: &Path) -> io::Result<Self> {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let directory = tempfile::Builder::new()
            .prefix("session-")
            .tempdir_in(parent)?;
        let lock = lock(directory.path())?;
        Ok(Self {
            directory,
            _lock: lock,
            sequence: AtomicU64::default(),
            writer: Mutex::default(),
        })
    }

    pub fn reserve_write(&self) -> u64 {
        self.sequence.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn write(&self, drafts: &Drafts, sequence: u64) -> io::Result<()> {
        let _writer = self
            .writer
            .lock()
            .map_err(|_| io::Error::other("recovery writer stopped"))?;
        if sequence != self.sequence.load(Ordering::Relaxed) {
            return Ok(());
        }
        let mut file = tempfile::NamedTempFile::new_in(self.directory.path())?;
        serde_json::to_writer(&mut file, drafts)?;
        if file.as_file().metadata()?.len() > MAX_JOURNAL {
            return Err(io::Error::other("recovery drafts exceed the storage limit"));
        }
        file.flush()?;
        file.as_file().sync_data()?;
        file.persist(self.directory.path().join("drafts.json"))?;
        Ok(())
    }

    #[cfg(test)]
    pub fn abandon(self) {
        let Self { directory, .. } = self;
        let _ = directory.keep();
    }
}

impl Pending {
    pub fn latest(scope: &str) -> io::Result<Option<Self>> {
        Self::find(&project_directory(scope))
    }

    fn find(parent: &Path) -> io::Result<Option<Self>> {
        let entries = match fs::read_dir(parent) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut pending = Vec::new();
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir()
                || !entry.file_name().to_string_lossy().starts_with("session-")
            {
                continue;
            }
            let directory = entry.path();
            let journal = directory.join("drafts.json");
            if let Ok(metadata) = journal.metadata()
                && metadata.is_file()
                && metadata.len() <= MAX_JOURNAL
            {
                pending.push((metadata.modified()?, directory));
            }
        }
        pending.sort_unstable_by(|a, b| b.cmp(a));
        for (_, directory) in pending {
            let lock = match lock(&directory) {
                Ok(lock) => lock,
                Err(error)
                    if error.kind() == io::ErrorKind::WouldBlock
                        || error.kind() == io::ErrorKind::NotFound =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
            let file = match File::open(directory.join("drafts.json")) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            let drafts: Drafts = serde_json::from_reader(file.take(MAX_JOURNAL))?;
            if !drafts.is_empty() {
                return Ok(Some(Self {
                    directory,
                    drafts,
                    _lock: lock,
                }));
            }
        }
        Ok(None)
    }

    pub fn discard(self) -> io::Result<()> {
        fs::remove_dir_all(&self.directory)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_an_abandoned_session_without_reading_an_active_session() {
        let parent = tempfile::tempdir().unwrap();
        let recovery = Recovery::in_directory(parent.path()).unwrap();
        let drafts = [(
            "chapters/a.tex".into(),
            Draft {
                base: Sha256Digest::of(b"saved"),
                text: "Unsaved edits".into(),
            },
        )]
        .into();
        recovery.write(&drafts, recovery.reserve_write()).unwrap();
        assert!(Pending::find(parent.path()).unwrap().is_none());

        // Preserve the files while releasing the lock, as an interrupted process would.
        recovery.abandon();
        let pending = Pending::find(parent.path()).unwrap().unwrap();
        assert_eq!(pending.drafts["chapters/a.tex"].text, "Unsaved edits");
        pending.discard().unwrap();
        assert!(Pending::find(parent.path()).unwrap().is_none());
    }
}
