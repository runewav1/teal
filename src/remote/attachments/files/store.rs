//! Session-local staged uploads and the shared Teal upload directory.
//!
//! All temporary files live under `<temp>/teal/uploads` so they have one
//! predictable lifetime and location. The in-memory cache only indexes
//! already staged files; file contents stay on disk.

use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;
use tempfile::TempDir;

pub(crate) type Digest = [u8; 32];

/// Identity of a staged file that can be reused without another transfer.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct FileKey {
    pub digest: Digest,
    pub len: u64,
    pub name: String,
}

#[derive(Debug)]
pub(crate) struct StagedFile {
    pub(crate) path: PathBuf,
    key: Option<FileKey>,
    len: u64,
    modified: Option<SystemTime>,
    // Keep the batch directory alive as long as any staged file references it.
    _dir: Arc<TempDir>,
}

impl StagedFile {
    pub(crate) fn create(dir: Arc<TempDir>, path: PathBuf, key: Option<FileKey>) -> Result<Self> {
        let metadata = std::fs::symlink_metadata(&path)?;
        ensure!(metadata.is_file(), "staged path is not a regular file");
        if let Some(key) = &key {
            ensure!(key.len == metadata.len(), "staged file size mismatch");
        }
        Ok(Self {
            path,
            key,
            len: metadata.len(),
            modified: metadata.modified().ok(),
            _dir: dir,
        })
    }

    pub(crate) fn key(&self) -> Option<&FileKey> {
        self.key.as_ref()
    }

    fn is_valid(&self) -> bool {
        let Ok(metadata) = std::fs::symlink_metadata(&self.path) else {
            return false;
        };
        metadata.is_file()
            && metadata.len() == self.len
            && metadata.modified().ok() == self.modified
    }
}

/// Per-session cache of staged files. Dropping the store releases its entries
/// and their temporary directories.
pub struct Store {
    root: PathBuf,
    cache: Mutex<HashMap<FileKey, Arc<StagedFile>>>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            root: root(),
            cache: Mutex::new(HashMap::new()),
        }
    }
}

impl Store {
    pub(crate) fn batch_dir(&self) -> Result<TempDir> {
        batch_dir_at(&self.root)
    }

    pub(crate) fn lookup(&self, key: &FileKey) -> Option<Arc<StagedFile>> {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = cache.get(key)?;
        if entry.is_valid() {
            return Some(Arc::clone(entry));
        }
        cache.remove(key);
        None
    }

    pub(crate) fn commit(&self, files: &[Arc<StagedFile>]) {
        let mut cache = self.cache.lock().unwrap_or_else(PoisonError::into_inner);
        for file in files {
            if let Some(key) = file.key() {
                cache.entry(key.clone()).or_insert_with(|| Arc::clone(file));
            }
        }
    }
}

/// The single directory for all temporary Teal uploads.
pub(crate) fn root() -> PathBuf {
    std::env::temp_dir().join("teal").join("uploads")
}

pub(crate) fn batch_dir() -> Result<TempDir> {
    batch_dir_at(&root())
}

fn batch_dir_at(root: &Path) -> Result<TempDir> {
    prepare(root)?;
    tempfile::Builder::new()
        .prefix("upload-")
        .tempdir_in(root)
        .with_context(|| format!("failed to create upload directory in {}", root.display()))
}

fn prepare(root: &Path) -> Result<()> {
    let parent = root.parent().context("upload directory has no parent")?;
    for dir in [parent, root] {
        match make_dir(dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = std::fs::symlink_metadata(dir)?;
                ensure!(metadata.is_dir(), "{} is not a directory", dir.display());
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    // SAFETY: geteuid only reads the calling process's effective UID.
                    let uid = unsafe { libc::geteuid() };
                    ensure!(
                        metadata.uid() == uid,
                        "{} is owned by another user",
                        dir.display()
                    );
                }
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn make_dir(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(dir)
}

#[cfg(not(unix))]
fn make_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_directories_live_under_teal_uploads() -> Result<()> {
        let dir = batch_dir()?;
        assert!(dir.path().starts_with(root()));
        assert!(root().ends_with(Path::new("teal").join("uploads")));
        Ok(())
    }

    #[test]
    fn deleted_staged_files_are_evicted_from_cache() -> Result<()> {
        let store = Store::default();
        let dir = Arc::new(store.batch_dir()?);
        let path = dir.path().join("cached.bin");
        std::fs::write(&path, b"abc")?;
        let key = FileKey {
            digest: [1; 32],
            len: 3,
            name: "cached.bin".into(),
        };
        let file = Arc::new(StagedFile::create(dir, path.clone(), Some(key.clone()))?);
        store.commit(std::slice::from_ref(&file));
        assert!(store.lookup(&key).is_some());
        std::fs::remove_file(&path)?;
        assert!(store.lookup(&key).is_none());
        Ok(())
    }
}
