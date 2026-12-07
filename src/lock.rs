//! The run lock: an exclusive, non-blocking `flock` held for the whole
//! command (SPEC §8.7).

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use nix::fcntl::{Flock, FlockArg};

use crate::err;
use crate::exit::{code, AppResult, Phase};

/// A held lock. Dropping it releases the `flock` and closes the file.
#[derive(Debug)]
pub struct RunLock {
    _flock: Flock<File>,
    path: PathBuf,
}

impl RunLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// Take the exclusive lock, or fail with exit code 11 if another run holds it.
pub fn acquire(path: &Path) -> AppResult<RunLock> {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            return Err(err!(
                code::DUMP_DIR,
                Phase::P1,
                "lock directory {} does not exist",
                parent.display()
            ));
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| {
            err!(
                code::DUMP_DIR,
                Phase::P1,
                "cannot open lock file {}: {}",
                path.display(),
                e
            )
        })?;
    match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
        Ok(flock) => Ok(RunLock {
            _flock: flock,
            path: path.to_path_buf(),
        }),
        Err((_file, errno)) => {
            if matches!(
                errno,
                nix::errno::Errno::EWOULDBLOCK | nix::errno::Errno::EINTR
            ) {
                Err(err!(
                    code::ALREADY_RUNNING,
                    Phase::P1,
                    "another run is already in progress (lock file {} is held)",
                    path.display()
                ))
            } else {
                Err(err!(
                    code::DUMP_DIR,
                    Phase::P1,
                    "cannot lock {}: {}",
                    path.display(),
                    errno
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exit::code;

    #[test]
    fn lock_is_exclusive_within_one_process() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".utxoset-snapshot.lock");
        let first = acquire(&path).unwrap();
        assert_eq!(first.path(), path.as_path());
        // flock is per open file description, so a second open in the same
        // process must also be refused.
        let err = acquire(&path).unwrap_err();
        assert_eq!(err.code, code::ALREADY_RUNNING);
        drop(first);
        // Once released it can be taken again.
        let _second = acquire(&path).unwrap();
    }

    #[test]
    fn lock_file_is_created_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".utxoset-snapshot.lock");
        assert!(!path.exists());
        let lock = acquire(&path).unwrap();
        assert!(path.exists());
        drop(lock);
        assert!(path.exists(), "the lock file itself is not removed");
    }

    #[test]
    fn missing_directory_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nope").join(".utxoset-snapshot.lock");
        let err = acquire(&path).unwrap_err();
        assert_eq!(err.code, code::DUMP_DIR);
    }
}
