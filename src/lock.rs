//! Exclusive locks on `pitwall`'s own state files, so the CLI, the panel and a desktop app writing
//! at once never lose each other's change.

use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::store;

/// Blocks until this process holds the lock on `<path>.lock`, made beside `path`. The lock goes
/// with the returned file when it is dropped.
pub fn exclusive(path: &Path) -> Result<File> {
    let lock = lock_path(path);
    if let Some(dir) = lock.parent() {
        store::private_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let file = store::private_file(
        OpenOptions::new().write(true).create(true).truncate(false),
        &lock,
    )
    .with_context(|| format!("opening {}", lock.display()))?;
    file.lock()
        .with_context(|| format!("locking {}", lock.display()))?;
    Ok(file)
}

fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}
