//! Owned advisory locks. Acquire in run → repo → workspace → state order, and never acquire
//! another lock while holding state. Each acquisition opens a separate descriptor so threads
//! contend just like separate processes.

use std::fs::{File, OpenOptions};
use std::path::Path;

use anyhow::{Context, Result};

use crate::paths::Paths;

/// An exclusive lock whose file descriptor unlocks on drop.
#[derive(Debug)]
pub struct LockGuard {
    _file: File,
}

impl LockGuard {
    /// Serialize one state or registry read-modify-write transaction.
    pub fn state(paths: &Paths) -> Result<Self> {
        Self::acquire(&paths.data_dir().join("locks/state.lock"))
    }

    /// Serialize canonical repo operations, including creation of a missing clone destination.
    pub fn repo(paths: &Paths, repo: &Path) -> Result<Self> {
        let canonical = canonical_key(repo)?;
        let key = canonical.to_str().context("repo path is not UTF-8")?;
        Self::acquire(&paths.data_dir().join("locks/repo").join(escape(key)))
    }

    /// Serialize creation, positioning, rebuilding and removal of one stack's workspace.
    pub fn workspace(paths: &Paths, stack: &str) -> Result<Self> {
        Self::acquire(&paths.data_dir().join("locks/ws").join(escape(stack)))
    }

    /// Acquire a workspace lock without waiting; `None` means another operation owns it.
    pub fn try_workspace(paths: &Paths, stack: &str) -> Result<Option<Self>> {
        let file = open(&paths.data_dir().join("locks/ws").join(escape(stack)))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Self { _file: file })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
        }
    }

    fn acquire(path: &Path) -> Result<Self> {
        let file = open(path)?;
        file.lock()
            .with_context(|| format!("locking {}", path.display()))?;
        Ok(Self { _file: file })
    }
}

/// Canonicalize existing ancestors too, so cloning and later using a repo share the same key.
fn canonical_key(path: &Path) -> Result<std::path::PathBuf> {
    if path.exists() {
        return Ok(path.canonicalize()?);
    }
    let absolute = std::path::absolute(path)?;
    let parent = absolute.parent().context("repo path has no parent")?;
    Ok(canonical_key(parent)?.join(absolute.file_name().context("repo path has no name")?))
}

fn escape(name: &str) -> String {
    #[allow(unused_mut)]
    let mut escaped = name.replace('%', "%25").replace('/', "%2F");
    #[cfg(windows)]
    for (c, code) in [
        ('\\', "%5C"),
        (':', "%3A"),
        ('?', "%3F"),
        ('*', "%2A"),
        ('"', "%22"),
        ('<', "%3C"),
        ('>', "%3E"),
        ('|', "%7C"),
    ] {
        escaped = escaped.replace(c, code);
    }
    escaped
}

fn open(path: &Path) -> Result<File> {
    std::fs::create_dir_all(path.parent().context("lock path has no parent")?)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn workspace_locks_contend_only_for_the_same_stack() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths::discover()
            .unwrap()
            .with_overrides(Some(tmp.path().into()));
        let held = LockGuard::workspace(&paths, "phab/D1").unwrap();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            assert!(
                LockGuard::try_workspace(&paths, "phab/D1")
                    .unwrap()
                    .is_none()
            );
            let _other = LockGuard::workspace(&paths, "phab/D2").unwrap();
            tx.send(false).unwrap();
            let _same = LockGuard::workspace(&paths, "phab/D1").unwrap();
            tx.send(true).unwrap();
        });
        assert!(!rx.recv_timeout(Duration::from_secs(2)).unwrap());
        assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(held);
        assert!(rx.recv_timeout(Duration::from_secs(2)).unwrap());
        worker.join().unwrap();
    }

    #[test]
    fn escaping_is_unambiguous() {
        assert_eq!(escape("phab/D1%2F"), "phab%2FD1%252F");
        assert_ne!(escape("a/b"), escape("a%2Fb"));
    }
}
