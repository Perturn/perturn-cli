//! Cross-process exclusive file lock (`refresh.lock`) compatible with Perturn's
//! single-use refresh token protocol.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum LockError {
    #[error("failed to create lock directory for {path}: {source}")]
    CreateDir {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to acquire lock at {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
}

/// RAII guard for an exclusive cross-process file lock.
#[derive(Debug)]
pub struct FileLockGuard {
    path: PathBuf,
}

impl FileLockGuard {
    /// Attempts to atomically acquire `path` using `O_CREAT | O_EXCL` (`create_new(true)`).
    ///
    /// If an existing lock file is older than `stale_after`, it is treated as abandoned
    /// and removed once before retrying. Returns `Ok(None)` if held by a fresh owner.
    pub fn try_acquire(path: &Path, stale_after: Duration) -> Result<Option<Self>, LockError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|source| LockError::CreateDir {
                path: path.display().to_string(),
                source,
            })?;
        }

        for attempt in 0..2 {
            match OpenOptions::new().write(true).create_new(true).open(path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "{{\"pid\":{}}}", std::process::id());
                    return Ok(Some(Self {
                        path: path.to_path_buf(),
                    }));
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    if attempt == 0 && is_stale(path, stale_after) {
                        let _ = fs::remove_file(path);
                        continue;
                    }
                    return Ok(None);
                }
                Err(source) => {
                    return Err(LockError::Io {
                        path: path.display().to_string(),
                        source,
                    });
                }
            }
        }

        Ok(None)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FileLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn is_stale(path: &Path, stale_after: Duration) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    let Ok(modified) = meta.modified() else {
        return false;
    };
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age >= stale_after)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn exclusive_lock_blocks_second_caller_and_releases_on_drop() {
        let dir = tempdir().expect("tempdir");
        let lock_path = dir.path().join("refresh.lock");

        let guard = FileLockGuard::try_acquire(&lock_path, Duration::from_secs(60))
            .expect("first acquire")
            .expect("acquired");
        assert!(lock_path.exists());

        let second = FileLockGuard::try_acquire(&lock_path, Duration::from_secs(60))
            .expect("second acquire");
        assert!(second.is_none());

        drop(guard);
        assert!(!lock_path.exists());

        let third =
            FileLockGuard::try_acquire(&lock_path, Duration::from_secs(60)).expect("third acquire");
        assert!(third.is_some());
    }

    #[test]
    fn stale_lock_is_reclaimed() {
        let dir = tempdir().expect("tempdir");
        let lock_path = dir.path().join("refresh.lock");
        fs::write(&lock_path, r#"{"pid":999999}"#).expect("seed stale lock");

        let guard = FileLockGuard::try_acquire(&lock_path, Duration::ZERO)
            .expect("reclaim stale")
            .expect("acquired stale");
        assert_eq!(guard.path(), lock_path);
    }
}
