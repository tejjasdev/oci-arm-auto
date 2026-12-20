//! One catcher per machine.
//!
//! Two copies running side by side would send twice the requests and could both launch an
//! instance. The lock is an OS file lock, so it disappears with the process, even after a crash.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::PathBuf;

use anyhow::Result;

use crate::exit::UsageError;

/// Held for as long as the catcher runs.
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

fn path() -> PathBuf {
    std::env::temp_dir().join("oci-arm-catcher.lock")
}

/// Take the lock, or fail if another catcher on this machine already holds it.
pub fn acquire() -> Result<Lock> {
    let path = path();
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .map_err(|e| UsageError::new(format!("cannot open lock file {}: {e}", path.display())))?;
    match file.try_lock() {
        Ok(()) => Ok(Lock { _file: file }),
        Err(TryLockError::WouldBlock) => Err(UsageError::new(format!(
            "another oci-arm-catcher is already running on this machine (lock: {}). \
             Two at once would double the request rate on your account.",
            path.display()
        ))
        .into()),
        Err(TryLockError::Error(e)) => {
            Err(UsageError::new(format!("cannot lock {}: {e}", path.display())).into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_holder_is_refused_until_the_first_lets_go() {
        let first = acquire().expect("first lock");
        let err = acquire().expect_err("second lock must fail");
        assert!(err.to_string().contains("already running"), "{err}");
        drop(first);
        acquire().expect("lock is free again");
    }
}
