//! Reading another tool's SQLite files, through the `sqlite3` CLI: read only, with what reaches
//! past the database turned off. Shared by the kinds that keep their state in SQLite.

use std::io::Read;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value};

/// How long `sqlite3` may take. A query here reads one row by key; one that runs longer is a
/// database in a state this reader does not expect, and a poll every two seconds must not wait.
const TIMEOUT: Duration = Duration::from_secs(5);
/// The most output kept. Every text column a reader asks for is cut with `substr` in the query;
/// this bounds a query that was not.
const MAX_OUTPUT: u64 = 1 << 20;

/// Runs one query with the `sqlite3` CLI, read only, and returns its rows.
pub fn query(db: &Path, sql: &str) -> Result<Vec<Map<String, Value>>> {
    query_within(db, sql, TIMEOUT)
}

fn query_within(db: &Path, sql: &str, timeout: Duration) -> Result<Vec<Map<String, Value>>> {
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
    let mut child = Command::new("sqlite3")
        .args(["-safe", "-readonly", "-json", &uri, sql])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running sqlite3, which reads the agents' databases")?;
    let out =
        collect(&mut child, timeout).with_context(|| format!("sqlite3 on {}", db.display()))?;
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

struct Output {
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn join(reader: thread::JoinHandle<Vec<u8>>) -> Result<Vec<u8>> {
    reader.join().map_err(|_panic| anyhow!("a reader panicked"))
}

/// Waits for `child`, killing it when it runs past `timeout` or prints more than `MAX_OUTPUT`.
/// The cap is decided by the bytes read, not by a reader that finished: a reader also finishes
/// when the child closes its output normally, a moment before it exits.
fn collect(child: &mut Child, timeout: Duration) -> Result<Output> {
    fn drain(
        pipe: Option<impl Read + Send + 'static>,
        over: Arc<AtomicBool>,
    ) -> thread::JoinHandle<Vec<u8>> {
        thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(pipe) = pipe {
                // One byte over the cap, so the caller can tell it was reached. A read error ends
                // the output like an end of file: the exit status says whether it mattered.
                #[expect(
                    clippy::let_underscore_must_use,
                    reason = "a cut read is reported through the size and the exit status"
                )]
                let _ = pipe.take(MAX_OUTPUT + 1).read_to_end(&mut buf);
            }
            if buf.len() as u64 > MAX_OUTPUT {
                over.store(true, Ordering::SeqCst);
            }
            buf
        })
    }
    let over = Arc::new(AtomicBool::new(false));
    let stdout = drain(child.stdout.take(), Arc::clone(&over));
    let stderr = drain(child.stderr.take(), Arc::clone(&over));
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        // The readers stop at the cap, so a child that keeps writing would block on a full pipe.
        let capped = over.load(Ordering::SeqCst);
        if capped || Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            join(stdout)?;
            join(stderr)?;
            if capped {
                bail!("printed more than {MAX_OUTPUT} bytes");
            }
            bail!("took more than {} ms", timeout.as_millis());
        }
        thread::sleep(Duration::from_millis(5));
    };
    let (stdout, stderr) = (join(stdout)?, join(stderr)?);
    if over.load(Ordering::SeqCst) {
        bail!("printed more than {MAX_OUTPUT} bytes");
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn database() -> Option<(tempfile::TempDir, std::path::PathBuf)> {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("x.db");
        let made = Command::new("sqlite3")
            .arg(&db)
            .arg("CREATE TABLE t (a text); INSERT INTO t VALUES ('one');")
            .status();
        if made.is_err() {
            eprintln!("skipped: sqlite3 is not installed");
            return None;
        }
        Some((dir, db))
    }

    #[test]
    fn a_query_returns_its_rows() {
        let Some((_dir, db)) = database() else { return };
        let rows = query(&db, "SELECT a FROM t").unwrap();
        assert_eq!(rows[0]["a"], "one");
        assert!(
            query(&db, "SELECT a FROM t WHERE a = 'no'")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_database_in_wal_mode_is_read_with_its_writer_alive() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("w.db");
        let Ok(mut writer) = Command::new("sqlite3")
            .arg(&db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
        else {
            eprintln!("skipped: sqlite3 is not installed");
            return;
        };
        let mut stdin = writer.stdin.take().unwrap();
        // Committed rows that sit in the -wal file, not yet in the database: a reader that opened
        // the file as `immutable` would not see them, or the table.
        std::io::Write::write_all(
            &mut stdin,
            b"PRAGMA journal_mode=wal;\nCREATE TABLE t (a text);\n\
              INSERT INTO t VALUES ('one'), ('two'), ('three');\nSELECT 'done';\n",
        )
        .unwrap();
        let mut lines = std::io::BufReader::new(writer.stdout.take().unwrap());
        let mut line = String::new();
        while line.trim() != "done" {
            line.clear();
            assert!(std::io::BufRead::read_line(&mut lines, &mut line).unwrap() > 0);
        }
        let rows = query(&db, "SELECT a FROM t ORDER BY a");
        // The writer is still connected here.
        writer.kill().unwrap();
        writer.wait().unwrap();
        assert_eq!(rows.unwrap().len(), 3);
    }

    #[test]
    fn a_query_that_runs_too_long_is_killed() {
        let Some((_dir, db)) = database() else { return };
        // Never ends: each row makes another.
        let endless = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c) \
                       SELECT count(*) FROM c";
        let started = Instant::now();
        let err = query_within(&db, endless, Duration::from_millis(300)).unwrap_err();
        assert!(format!("{err:#}").contains("took more than"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[test]
    fn a_query_that_prints_too_much_is_cut() {
        let Some((_dir, db)) = database() else { return };
        let huge = "SELECT hex(zeroblob(3000000)) AS big";
        let started = Instant::now();
        let err = query(&db, huge).unwrap_err();
        // Not the timeout's "took more than": a child that fills the pipe waits for ever.
        assert!(format!("{err:#}").contains("printed more than"), "{err:#}");
        assert!(started.elapsed() < Duration::from_secs(3), "{err:#}");
    }

    #[test]
    fn a_child_that_closes_its_output_early_is_not_over_the_cap() {
        // Its output ends, so the reader is done, while it is still running.
        let mut child = Command::new("sh")
            .args(["-c", "printf x; exec >&-; sleep 0.3"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let out = collect(&mut child, Duration::from_secs(5)).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"x");
    }
}
