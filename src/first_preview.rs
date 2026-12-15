use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use hlatex::model::Sha256Digest;
use hlatex::snapshot::Snapshot;
use rustix::fs::{Mode, OFlags};

const MAGIC: &[u8; 8] = b"SCRIPP01";
const HEADER: usize = MAGIC.len() + 64;
const MAX_PNG: usize = 8 * 1024 * 1024;
const SLOTS: u8 = 8;

pub(super) fn directory() -> PathBuf {
    gtk::glib::user_cache_dir().join("scrip/first-preview")
}

fn slot(directory: &Path, snapshot: &Snapshot) -> PathBuf {
    let slot = snapshot.manifest().project_scope.bytes()[0] % SLOTS;
    directory.join(format!("{slot}.page"))
}

fn private(directory: &Path) -> bool {
    fs::symlink_metadata(directory).is_ok_and(|metadata| {
        metadata.is_dir()
            && metadata.uid() == rustix::process::geteuid().as_raw()
            && metadata.mode() & 0o077 == 0
    })
}

pub(super) fn load(directory: &Path, snapshot: &Snapshot) -> Option<Vec<u8>> {
    if !private(directory) {
        return None;
    }
    let fd = rustix::fs::open(
        slot(directory, snapshot),
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .ok()?;
    let mut file = File::from(fd);
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > (MAX_PNG + HEADER) as u64 {
        return None;
    }
    let mut header = [0; HEADER];
    file.read_exact(&mut header).ok()?;
    if &header[..8] != MAGIC || header[8..40] != snapshot.manifest().snapshot_sha256.bytes()[..] {
        return None;
    }
    let mut png = Vec::new();
    file.take((MAX_PNG + 1) as u64).read_to_end(&mut png).ok()?;
    (valid_png(&png) && header[40..] == Sha256Digest::of(&png).bytes()[..]).then_some(png)
}

pub(super) fn save(directory: &Path, snapshot: &Snapshot, png: &[u8]) -> io::Result<()> {
    if !valid_png(png) {
        return Ok(());
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    if !private(directory) {
        return Err(io::Error::other("preview cache directory is not private"));
    }
    let mut output = tempfile::NamedTempFile::new_in(directory)?;
    output.write_all(MAGIC)?;
    output.write_all(snapshot.manifest().snapshot_sha256.bytes())?;
    output.write_all(Sha256Digest::of(png).bytes())?;
    output.write_all(png)?;
    output.persist(slot(directory, snapshot))?;
    Ok(())
}

fn valid_png(png: &[u8]) -> bool {
    if !(33..=MAX_PNG).contains(&png.len())
        || !png.starts_with(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR")
    {
        return false;
    }
    let width = u32::from_be_bytes(png[16..20].try_into().expect("checked header"));
    let height = u32::from_be_bytes(png[20..24].try_into().expect("checked header"));
    (1..=16_000_000).contains(&(u64::from(width) * u64::from(height)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hlatex::profile::{DEFAULT_PROFILE, Profile};

    #[test]
    fn refuses_changed_source_and_corrupt_last_page() {
        let project = tempfile::tempdir().unwrap();
        let temporary = tempfile::tempdir().unwrap();
        let cache = temporary.path().join("first-preview");
        let main = project.path().join("main.tex");
        fs::write(&main, "first").unwrap();
        let profile = Profile::resolve(DEFAULT_PROFILE).unwrap();
        let original = Snapshot::capture(project.path(), "main.tex", &profile).unwrap();
        // Only the header is read by the cache. GTK decodes the complete PNG.
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01".to_vec();
        png.resize(33, 0);
        save(&cache, &original, &png).unwrap();
        assert_eq!(load(&cache, &original), Some(png));
        fs::write(&main, "changed").unwrap();
        let changed = Snapshot::capture(project.path(), "main.tex", &profile).unwrap();
        assert!(load(&cache, &changed).is_none());
        let file = slot(&cache, &original);
        let mut bytes = fs::read(&file).unwrap();
        *bytes.last_mut().unwrap() ^= 1;
        fs::write(&file, bytes).unwrap();
        assert!(load(&cache, &original).is_none());
    }
}
