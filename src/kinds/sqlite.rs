//! Reading another tool's SQLite files, through the `sqlite3` CLI: read only, with what reaches
//! past the database turned off. Shared by the kinds that keep their state in SQLite.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

/// Runs one query with the `sqlite3` CLI, read only, and returns its rows.
pub fn query(db: &Path, sql: &str) -> Result<Vec<Map<String, Value>>> {
    // A reader cannot make the `-shm` file, so `mode=ro` fails on a database with no writer. With
    // no `-wal` file every write is in the database itself, and `immutable` reads it as is.
    if !db.is_file() {
        bail!("no {}", db.display());
    }
    let mut wal = db.as_os_str().to_owned();
    wal.push("-wal");
    let how = if Path::new(&wal).exists() {
        "mode=ro"
    } else {
        "immutable=1"
    };
    let uri = format!("file:{}?{how}", uri_path(&db.to_string_lossy()));
    // The URI already opens read only; -readonly holds even if it did not. -safe turns off what
    // reaches past the database: ATTACH, writefile(), extensions and dot-commands such as .shell.
    let out = Command::new("sqlite3")
        .args(["-safe", "-readonly", "-json", &uri, sql])
        .output()
        .context("running sqlite3, which reads the agents' databases")?;
    if !out.status.success() {
        bail!(
            "sqlite3 on {} failed: {}",
            db.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let text = String::from_utf8_lossy(&out.stdout);
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    serde_json::from_str(&text)
        .with_context(|| format!("parsing sqlite3's rows from {}", db.display()))
}

/// Percent-encodes what a path may hold beyond what Go's `url.URL` leaves as is, which is how
/// agy writes `workspace_uris` and how SQLite reads a `file:` URI.
pub fn uri_path(path: &str) -> String {
    let keep = |b: u8| b.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&b);
    path.bytes()
        .map(|b| {
            if keep(b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

pub fn sql_text(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
