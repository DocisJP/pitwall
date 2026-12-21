//! Codex's rollout files, `sessions/YYYY/MM/DD/rollout-<time>-<thread id>.jsonl` under its home:
//! the last message, the model and the tokens of a thread. The agent can write anything there, so
//! a file counts only when it is the one regular file of the thread and says it ran in the
//! agent's folder. These are codex 0.179.0 internals; the fields read here are pinned by tests.

use std::collections::HashMap;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::kinds::transcript::cut;
use crate::tail::{self, Stamp};

/// How far back the end of the last turn is looked for.
const LAST_WINDOW: u64 = 8 * 1024 * 1024;
/// The longest line parsed. Longer ones hold a tool's output, which is not read here.
const MAX_LINE: usize = 1024 * 1024;
const LAST_MAX_CHARS: usize = 4000;
const MODEL_MAX_CHARS: usize = 80;
/// The length of a thread id, a UUID.
const ID_LEN: usize = 36;

/// The fields read of a line, and nothing else.
#[derive(Debug, Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: String,
    payload: Payload,
}

#[derive(Debug, Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<String>,
    id: Option<String>,
    cwd: Option<PathBuf>,
    model: Option<String>,
    last_agent_message: Option<String>,
    thread_token_usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
struct Usage {
    total_tokens: Option<u64>,
}

fn parse(line: &str) -> Option<Line> {
    if line.len() > MAX_LINE {
        return None;
    }
    serde_json::from_str(line).ok()
}

/// What a rollout says of its thread now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    /// The last turn's message. `None` while a turn runs and when the last one was stopped: an
    /// older message would then pass for its result.
    pub last: Option<String>,
    pub model: Option<String>,
    /// All the thread's tokens so far, as Codex adds them up.
    pub tokens: Option<u64>,
}

#[derive(Debug)]
struct Rollout {
    path: PathBuf,
    id: String,
    cwd: PathBuf,
    read: Option<(Stamp, Summary)>,
}

/// Per-thread memory of what was read, by the start of the thread id: a poll looks for the file
/// once, and reads it again only when it changed.
#[derive(Debug, Default)]
pub struct Cache {
    rollouts: HashMap<String, Rollout>,
}

impl Cache {
    /// The whole thread id and the summary of the thread whose id starts with `thread`, which
    /// must have run in `dir`. `None` when it has no file yet: Codex writes it on the first turn.
    /// `thread` holds only what `parse_title` lets through.
    pub fn read(
        &mut self,
        home: &Path,
        thread: &str,
        dir: &Path,
    ) -> Result<Option<(String, Summary)>> {
        if !self.rollouts.contains_key(thread) {
            let Some((path, id)) = find(&home.join("sessions"), thread)? else {
                return Ok(None);
            };
            let cwd = cwd_of(&path, &id)?;
            let rollout = Rollout {
                path,
                id,
                cwd,
                read: None,
            };
            self.rollouts.insert(thread.to_string(), rollout);
        }
        let Some(rollout) = self.rollouts.get_mut(thread) else {
            return Ok(None);
        };
        ensure!(
            same_folder(&rollout.cwd, dir),
            "Codex's rollout for its thread is of another folder"
        );
        let stamp = regular_stamp(&rollout.path)?;
        let summary = match &rollout.read {
            Some((read, summary)) if *read == stamp => summary.clone(),
            _ => {
                let summary = summarize(&rollout.path)?;
                rollout.read = Some((stamp, summary.clone()));
                summary
            }
        };
        Ok(Some((rollout.id.clone(), summary)))
    }
}

/// The one rollout of the thread, and its id. Linked folders are not followed; what the file is
/// gets checked each time it is read.
fn find(sessions: &Path, thread: &str) -> Result<Option<(PathBuf, String)>> {
    let mut days = vec![sessions.to_path_buf()];
    for _ in ["year", "month", "day"] {
        let mut below = Vec::new();
        for folder in days {
            for (name, entry) in entries(&folder)? {
                let number = !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
                if number && entry.file_type()?.is_dir() {
                    below.push(entry.path());
                }
            }
        }
        days = below;
    }
    let mut found = None;
    for day in days {
        for (name, entry) in entries(&day)? {
            let Some(id) = thread_id(&name).filter(|id| id.starts_with(thread)) else {
                continue;
            };
            if found.replace((entry.path(), id.to_string())).is_some() {
                bail!("more than one Codex rollout matches its thread");
            }
        }
    }
    Ok(found)
}

/// A folder's entries whose names are UTF-8, as all of Codex's are. A missing folder has none.
fn entries(folder: &Path) -> Result<Vec<(String, std::fs::DirEntry)>> {
    let context = || format!("listing {}", folder.display());
    let listed = match std::fs::read_dir(folder) {
        Ok(listed) => listed,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(context),
    };
    let mut out = Vec::new();
    for entry in listed {
        let entry = entry.with_context(context)?;
        if let Ok(name) = entry.file_name().into_string() {
            out.push((name, entry));
        }
    }
    Ok(out)
}

/// The id in `rollout-<time>-<id>.jsonl`. The rest of the name is held to a closed alphabet too,
/// since an error may print the path.
fn thread_id(name: &str) -> Option<&str> {
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let id = stem.get(stem.len().checked_sub(ID_LEN)?..)?;
    let safe = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    stem.bytes().all(safe).then_some(id)
}

/// The folder the thread started in, from the file's first line, which must be of thread `id`.
fn cwd_of(path: &Path, id: &str) -> Result<PathBuf> {
    regular_stamp(path)?;
    let mut cwd = None;
    tail::lines(path, MAX_LINE as u64, |line| {
        cwd = parse(line)
            .filter(|l| l.kind == "session_meta" && l.payload.id.as_deref() == Some(id))
            .and_then(|l| l.payload.cwd);
        ControlFlow::Break(())
    })
    .with_context(|| format!("reading {}", path.display()))?;
    cwd.with_context(|| {
        format!(
            "{} does not start with its thread's metadata",
            path.display()
        )
    })
}

/// The file's stamp, refused when something else took the file's place, a link included.
fn regular_stamp(path: &Path) -> Result<Stamp> {
    let context = || format!("reading {}", path.display());
    let meta = std::fs::symlink_metadata(path).with_context(context)?;
    ensure!(meta.is_file(), "{} is not a regular file", path.display());
    tail::stamp(path).with_context(context)
}

/// Codex records its folder with links resolved.
fn same_folder(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    a == b || real(a) == real(b)
}

/// Reads back from the end of the file until the end of the last turn, the model and the tokens
/// are known.
fn summarize(path: &Path) -> Result<Summary> {
    let mut summary = Summary::default();
    let mut turn_seen = false;
    tail::rev_lines(path, LAST_WINDOW, |line| {
        let Some(Line { kind, payload }) = parse(line) else {
            return ControlFlow::Continue(());
        };
        match (kind.as_str(), payload.kind.as_deref()) {
            ("event_msg", Some("task_complete")) if !turn_seen => {
                turn_seen = true;
                summary.last = payload
                    .last_agent_message
                    .filter(|m| !m.trim().is_empty())
                    .map(|m| cut(&m, LAST_MAX_CHARS));
            }
            ("event_msg", Some("task_started" | "turn_aborted")) => turn_seen = true,
            ("turn_context" | "token_usage_record", _) => {
                if summary.model.is_none() {
                    summary.model = payload.model.map(|m| cut(&m, MODEL_MAX_CHARS));
                }
                if summary.tokens.is_none() {
                    summary.tokens = payload.thread_token_usage.and_then(|u| u.total_tokens);
                }
            }
            _ => {}
        }
        if turn_seen && summary.model.is_some() && summary.tokens.is_some() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .with_context(|| format!("reading {}", path.display()))?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const ID: &str = "01a00000-1111-7222-8333-444444444444";
    const THREAD: &str = "01a00000-1111-7222-8333-44444";
    const DAY: &str = "sessions/2026/01/02";
    const STARTED: &str = r#"{"type":"event_msg","payload":{"type":"task_started"}}"#;
    const ABORTED: &str = r#"{"type":"event_msg","payload":{"type":"turn_aborted"}}"#;

    fn meta(id: &str, cwd: &str) -> String {
        format!(r#"{{"type":"session_meta","payload":{{"id":"{id}","cwd":"{cwd}"}}}}"#)
    }

    fn complete(message: &str) -> String {
        format!(
            r#"{{"type":"event_msg","payload":{{"type":"task_complete","last_agent_message":"{message}"}}}}"#
        )
    }

    fn context(model: &str) -> String {
        format!(r#"{{"type":"turn_context","payload":{{"cwd":"/w","model":"{model}"}}}}"#)
    }

    fn tokens(model: &str, total: u64) -> String {
        format!(
            r#"{{"type":"token_usage_record","payload":{{"model":"{model}","usage":{{"total_tokens":1}},"thread_token_usage":{{"total_tokens":{total}}}}}}}"#
        )
    }

    /// A Codex home with one rollout of thread `ID` in `/w`, `lines` after its metadata.
    fn home(lines: &[&str]) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(DAY)).unwrap();
        let text = [&[meta(ID, "/w").as_str()], lines].concat().join("\n") + "\n";
        fs::write(file(&home, ID), text).unwrap();
        home
    }

    fn file(home: &tempfile::TempDir, id: &str) -> PathBuf {
        let name = format!("rollout-2026-01-02T03-04-05-{id}.jsonl");
        home.path().join(DAY).join(name)
    }

    fn read(home: &tempfile::TempDir) -> Result<Option<(String, Summary)>> {
        Cache::default().read(home.path(), THREAD, Path::new("/w"))
    }

    fn summary(lines: &[&str]) -> Summary {
        let (id, summary) = read(&home(lines)).unwrap().unwrap();
        assert_eq!(id, ID);
        summary
    }

    fn refused(home: &tempfile::TempDir, why: &str) {
        let e = format!("{:#}", read(home).unwrap_err());
        assert!(e.contains(why), "{e}");
    }

    #[test]
    fn a_finished_turn_gives_the_message_the_model_and_the_tokens() {
        let got = summary(&[
            &context("gpt-old"),
            &tokens("gpt-old", 10),
            &complete("old"),
            STARTED,
            &context("gpt-6.1-sol"),
            &tokens("gpt-6.1-sol", 1234),
            &complete("Done.\\nterminado #12"),
        ]);
        let want = Summary {
            last: Some("Done.\nterminado #12".into()),
            model: Some("gpt-6.1-sol".into()),
            tokens: Some(1234),
        };
        assert_eq!(got, want);
    }

    #[test]
    fn an_older_message_never_passes_for_the_last_turns() {
        let old = complete("terminado #1");
        for newer in [&[STARTED][..], &[STARTED, ABORTED]] {
            let lines = [&[old.as_str()], newer].concat();
            assert_eq!(summary(&lines).last, None, "{newer:?}");
        }
    }

    #[test]
    fn broken_huge_and_cut_lines_are_passed_over() {
        let huge = complete(&"x".repeat(MAX_LINE));
        let odd =
            r#"{"type":"event_msg","payload":{"type":"task_complete","last_agent_message":7}}"#;
        let home = home(&[&complete("terminado"), &huge, odd, "not json", "[]", "\0"]);
        let mut text = fs::read_to_string(file(&home, ID)).unwrap();
        text += r#"{"type":"event_msg","payload":{"type":"turn_abo"#;
        fs::write(file(&home, ID), text).unwrap();
        let (_, got) = read(&home).unwrap().unwrap();
        assert_eq!(got.last.as_deref(), Some("terminado"));
    }

    #[test]
    fn a_line_of_64_mb_is_not_read_whole() {
        let home = home(&[&complete("before")]);
        let mut text = fs::read(file(&home, ID)).unwrap();
        text.resize(text.len() + (64 << 20), b'x');
        fs::write(file(&home, ID), &text).unwrap();
        // The window holds only a piece of that line.
        assert_eq!(read(&home).unwrap().unwrap().1, Summary::default());
        text.extend_from_slice(format!("\n{}\n", complete("after")).as_bytes());
        fs::write(file(&home, ID), &text).unwrap();
        let (_, got) = read(&home).unwrap().unwrap();
        assert_eq!(got.last.as_deref(), Some("after"));
        // As the first line, where the metadata should be.
        fs::write(file(&home, ID), &text[text.len() - (64 << 20)..]).unwrap();
        refused(&home, "does not start with its thread's metadata");
    }

    #[test]
    fn no_file_yet_is_not_an_error() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(read(&home).unwrap(), None);
        fs::create_dir_all(home.path().join(DAY)).unwrap();
        for name in [
            format!("rollout-2026-01-02T03-04-05-{ID}.jsonl.zst"),
            format!("rollout-\x1b[31m-{ID}.jsonl"),
            format!("{ID}.jsonl"),
            "rollout-ñ.jsonl".into(),
            format!("rollout-2026-01-02T03-04-05-{}.jsonl", ID.replace('1', "2")),
        ] {
            fs::write(home.path().join(DAY).join(&name), meta(ID, "/w") + "\n").unwrap();
            assert_eq!(read(&home).unwrap(), None, "{name:?}");
        }
    }

    #[test]
    fn two_files_of_one_prefix_are_refused() {
        let home = home(&[&complete("mine")]);
        let other = format!("{THREAD}5555555");
        fs::write(file(&home, &other), meta(&other, "/w") + "\n").unwrap();
        refused(&home, "more than one");
    }

    #[test]
    fn a_file_of_another_folder_or_thread_is_refused() {
        let home = home(&[]);
        for (first, why) in [
            (meta(ID, "/other"), "another folder"),
            (meta(&ID.replace('0', "1"), "/w"), "metadata"),
            (complete("terminado"), "metadata"),
        ] {
            let text = format!("{first}\n{}\n", complete("terminado"));
            fs::write(file(&home, ID), text).unwrap();
            refused(&home, why);
        }
    }

    #[test]
    fn links_are_not_followed() {
        let real = home(&[&complete("terminado")]);
        let link = tempfile::tempdir().unwrap();
        fs::create_dir_all(link.path().join(DAY)).unwrap();
        std::os::unix::fs::symlink(file(&real, ID), file(&link, ID)).unwrap();
        refused(&link, "not a regular file");
        // Nor a linked folder below `sessions`.
        let linked_day = tempfile::tempdir().unwrap();
        let day = linked_day.path().join(DAY);
        fs::create_dir_all(day.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(real.path().join(DAY), day).unwrap();
        assert_eq!(read(&linked_day).unwrap(), None);
        // Nor one that takes the file's place after it was found.
        let mut cache = Cache::default();
        let mut poll = || cache.read(real.path(), THREAD, Path::new("/w"));
        assert!(poll().unwrap().is_some());
        let moved = real.path().join("moved");
        fs::rename(file(&real, ID), &moved).unwrap();
        std::os::unix::fs::symlink(&moved, file(&real, ID)).unwrap();
        assert!(format!("{:#}", poll().unwrap_err()).contains("not a regular file"));
    }

    #[test]
    fn a_file_that_grew_is_read_again() {
        let home = home(&[&complete("one")]);
        let mut cache = Cache::default();
        let mut last = || {
            let read = cache.read(home.path(), THREAD, Path::new("/w")).unwrap();
            read.unwrap().1.last
        };
        assert_eq!(last().as_deref(), Some("one"));
        let text = fs::read_to_string(file(&home, ID)).unwrap();
        fs::write(file(&home, ID), format!("{text}{}\n", complete("two"))).unwrap();
        assert_eq!(last().as_deref(), Some("two"));
    }
}
