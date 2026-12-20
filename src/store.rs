//! `pitwall`'s JSON state files: read whole, and changed only through `update`, under a lock.

use std::fs::{self, DirBuilder, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;

const DIR_MODE: u32 = 0o700;
const FILE_MODE: u32 = 0o600;

/// Creates `dir`, and any missing parent, for the user alone, and narrows one that already exists.
pub(crate) fn private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(DIR_MODE)
        .create(dir)?;
    fs::set_permissions(dir, Permissions::from_mode(DIR_MODE))
}

/// Opens a file only the user can read or write. The mode given to `open` applies to a new file
/// alone and the umask cuts it, so it is set again on the open file.
pub(crate) fn private_file(options: &mut OpenOptions, path: &Path) -> io::Result<File> {
    let file = options.mode(FILE_MODE).open(path)?;
    file.set_permissions(Permissions::from_mode(FILE_MODE))?;
    Ok(file)
}

/// No file yet means an empty value. A file that does not parse is an error, so nothing is ever
/// lost by a silent rewrite over a broken file.
pub(crate) fn load<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    match fs::read_to_string(path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Loads, changes and saves the file while holding its lock, so two writers at once (the CLI and
/// the panel) never lose each other's change.
pub(crate) fn update<T, R>(path: &Path, change: impl FnOnce(&mut T) -> R) -> Result<R>
where
    T: Serialize + DeserializeOwned + Default,
{
    let _lock = crate::lock::exclusive(path)?;
    let mut value = load(path)?;
    let out = change(&mut value);
    save(path, &value)?;
    Ok(out)
}

/// Writes to a temporary file beside the target and renames it over, so a reader never sees half a
/// file. The temporary name carries the process id, so a writer that skipped the lock still cannot
/// write into another's.
fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    let dir = path
        .parent()
        .with_context(|| format!("{} has no folder", path.display()))?;
    private_dir(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut file = private_file(
        OpenOptions::new().write(true).create(true).truncate(true),
        &tmp,
    )
    .with_context(|| format!("writing {}", tmp.display()))?;
    serde_json::to_writer_pretty(&mut file, value)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assignments::Assignments;
    use crate::events::{self, Write};
    use crate::labels::Labels;

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn widen(path: &Path, mode: u32) {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn write_all_state(dir: &Path) {
        Labels::update(&Labels::path(dir), |l| l.set("E1", "x")).unwrap();
        Assignments::update(&Assignments::path(dir), |a| a.remove("E1")).unwrap();
        let event = events::write_event(1, Some("E1"), Write::Push, "acme", "panel", None);
        events::record_write(&events::path(dir), &event).unwrap();
    }

    const FILES: [&str; 6] = [
        "assignments.json",
        "assignments.json.lock",
        "events.jsonl",
        "events.jsonl.lock",
        "labels.json",
        "labels.json.lock",
    ];

    fn assert_private(dir: &Path) {
        assert_eq!(mode(dir), 0o700, "{}", dir.display());
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(names, FILES);
        for name in names {
            assert_eq!(mode(&dir.join(&name)), 0o600, "{name}");
        }
    }

    #[test]
    fn state_is_created_for_the_user_alone() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("pitwall/acme");
        write_all_state(&dir);
        assert_private(&dir);
        assert_eq!(mode(&root.path().join("pitwall")), 0o700);
    }

    #[test]
    fn wider_modes_are_narrowed_on_the_next_write() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("acme");
        write_all_state(&dir);
        widen(&dir, 0o755);
        for name in FILES {
            widen(&dir.join(name), 0o644);
        }
        // A temporary file left by a process that had this id.
        let stale = dir.join(format!("labels.json.{}.tmp", std::process::id()));
        fs::write(&stale, "").unwrap();
        widen(&stale, 0o644);
        write_all_state(&dir);
        assert_private(&dir);
    }
}
