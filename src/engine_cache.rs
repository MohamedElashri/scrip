use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};

const CACHE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 32_768;

pub(super) struct EngineCache {
    pub directory: PathBuf,
    _lock: File,
}

impl EngineCache {
    pub fn acquire(root: &Path) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(root)?;
        require_private(root)?;
        let root = root.canonicalize()?;
        let lock = lock_file(&root.join("scrip.lock"))?;
        let directory = root.join("state");
        if directory
            .join("service.sock")
            .as_os_str()
            .as_encoded_bytes()
            .len()
            >= 108
        {
            return Err(io::Error::other(
                "engine cache path is too long for a Unix socket",
            ));
        }
        match fs::symlink_metadata(&directory) {
            Ok(_) => {
                require_private(&directory)?;
                // An explicitly configured engine may also have opened this directory.
                let _service = lock_file(&directory.join("service.lock"))?;
                if exceeds_budget(&directory)? && !jobs_need_recovery(&directory)? {
                    let retired = tempfile::Builder::new()
                        .prefix("retired-")
                        .tempdir_in(&root)?;
                    fs::rename(&directory, retired.path().join("state"))?;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        Ok(Self {
            directory,
            _lock: lock,
        })
    }
}

fn jobs_need_recovery(directory: &Path) -> io::Result<bool> {
    match fs::read_dir(directory.join("jobs")) {
        Ok(mut jobs) => Ok(jobs.next().transpose()?.is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn require_private(directory: &Path) -> io::Result<()> {
    let metadata = fs::symlink_metadata(directory)?;
    if metadata.is_dir()
        && metadata.uid() == rustix::process::geteuid().as_raw()
        && metadata.mode() & 0o077 == 0
    {
        Ok(())
    } else {
        Err(io::Error::other("engine cache directory is not private"))
    }
}

fn lock_file(path: &Path) -> io::Result<File> {
    let lock = File::from(open(
        path,
        OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::RUSR | Mode::WUSR,
    )?);
    if !lock.metadata()?.is_file() {
        return Err(io::Error::other("engine cache lock is not a regular file"));
    }
    flock(&lock, FlockOperation::NonBlockingLockExclusive)?;
    Ok(lock)
}

fn exceeds_budget(directory: &Path) -> io::Result<bool> {
    let mut pending = vec![directory.to_path_buf()];
    let (mut bytes, mut entries) = (0_u64, 0_usize);
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                bytes = bytes.saturating_add(entry.metadata()?.len());
            }
            entries += 1;
            if bytes > CACHE_BYTES || entries > MAX_CACHE_ENTRIES {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reuses_an_idle_cache_and_retires_an_oversized_one() {
        let root = tempfile::tempdir().unwrap();
        let cache = EngineCache::acquire(&root.path().join("engine")).unwrap();
        assert!(EngineCache::acquire(&root.path().join("engine")).is_err());
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&cache.directory)
            .unwrap();
        let data = cache.directory.join("verified.pdf");
        fs::write(&data, b"cached").unwrap();
        drop(cache);
        let cache = EngineCache::acquire(&root.path().join("engine")).unwrap();
        assert!(data.exists());
        File::options()
            .write(true)
            .open(data)
            .unwrap()
            .set_len(CACHE_BYTES + 1)
            .unwrap();
        drop(cache);
        let cache = EngineCache::acquire(&root.path().join("engine")).unwrap();
        assert!(!cache.directory.exists());
    }
}
