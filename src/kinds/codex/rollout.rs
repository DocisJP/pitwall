//! Codex's rollout files, `sessions/YYYY/MM/DD/rollout-<time>-<thread id>.jsonl` under its home:
//! the last message, the model and the tokens of a thread. The agent can write anything there, so
//! a file counts only when it is the one regular file of the thread and says it ran in the
//! agent's folder. These are codex 0.179.0 internals; the fields read here are pinned by tests.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::ops::ControlFlow;
use std::os::unix::fs::OpenOptionsExt;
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
            let cwd = cwd_of(&open(&path)?, &path, &id)?;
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
        let context = || format!("reading {}", rollout.path.display());
        let mut file = open(&rollout.path)?;
        let stamp = file.metadata().and_then(|m| Stamp::of(&m));
        let stamp = stamp.with_context(context)?;
        let summary = match &rollout.read {
            Some((read, summary)) if *read == stamp => summary.clone(),
            _ => {
                let summary = summarize(&mut file).with_context(context)?;
                rollout.read = Some((stamp, summary.clone()));
                summary
            }
        };
        Ok(Some((rollout.id.clone(), summary)))
    }
}

/// The one rollout of the thread, and its id. Codex files it under the local day the thread was
/// created, also when its first turn comes days later, and the thread id says when that was. A
/// local day is at most one away from the UTC one, so only three folders are listed, however many
/// there are. Linked folders are not followed; what the file is gets checked each time it is read.
fn find(sessions: &Path, thread: &str) -> Result<Option<(PathBuf, String)>> {
    let created = created_day(thread).context("its thread id does not say when it was created")?;
    let days = (created - 1..=created + 1).filter_map(|day| day_folder(sessions, day));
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

/// The day a thread was created, counted from 1970-01-01 in UTC: a UUID of version 7 starts with
/// its time in milliseconds.
fn created_day(thread: &str) -> Option<i64> {
    let digits = [thread.get(..8)?, thread.get(9..13)?].concat();
    if thread.as_bytes().get(14) != Some(&b'7') {
        return None;
    }
    Some(i64::from_str_radix(&digits, 16).ok()? / 86_400_000)
}

/// `<sessions>/YYYY/MM/DD`, when each of the three is a real folder.
fn day_folder(sessions: &Path, day: i64) -> Option<PathBuf> {
    let (year, month, day) = civil(day);
    let mut folder = sessions.to_path_buf();
    for part in [
        format!("{year:04}"),
        format!("{month:02}"),
        format!("{day:02}"),
    ] {
        folder.push(part);
        if !std::fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
            return None;
        }
    }
    Some(folder)
}

/// The Gregorian year, month and day of a count of days from 1970-01-01, which is not negative.
/// Years start in March here, so the leap day is a year's last.
fn civil(days: i64) -> (i64, i64, i64) {
    let days = days + 719_468; // from 0000-03-01
    let era = days / 146_097; // 400 years
    let day_of_era = days % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = era * 400 + year_of_era + i64::from(month <= 2);
    (year, month, day)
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
fn cwd_of(file: &File, path: &Path, id: &str) -> Result<PathBuf> {
    let mut cwd = None;
    tail::lines_of(file, MAX_LINE as u64, |line| {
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

/// Opens a rollout. What was opened is what gets checked and read, so nothing can take its place
/// in between: a link is refused, and a pipe does not hold the open up.
fn open(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|file| Ok((file.metadata()?.is_file(), file)));
    match file {
        Ok((true, file)) => Ok(file),
        Ok((false, _)) => bail!("{} is not a regular file", path.display()),
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            bail!("{} is not a regular file", path.display())
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Codex records its folder with links resolved.
fn same_folder(a: &Path, b: &Path) -> bool {
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    a == b || real(a) == real(b)
}

/// Reads back from the end of the file until the end of the last turn, the model and the tokens
/// are known.
fn summarize(file: &mut File) -> io::Result<Summary> {
    let mut summary = Summary::default();
    let mut turn_seen = false;
    tail::rev_lines_of(file, LAST_WINDOW, |line| {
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
    })?;
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use std::time::Duration;

    const ID: &str = "01a00000-1111-7222-8333-444444444444";
    const THREAD: &str = "01a00000-1111-7222-8333-44444";
    /// The day `ID` was made, in UTC.
    const DAY: &str = "sessions/2026/08/14";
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

    fn last_of(cache: &mut Cache, home: &tempfile::TempDir) -> Option<String> {
        let read = cache.read(home.path(), THREAD, Path::new("/w"));
        read.unwrap().unwrap().1.last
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
        let empty = complete("  \\n");
        // Without its start, as when that is further back than what is read.
        for newer in [&[STARTED][..], &[STARTED, ABORTED], &[ABORTED], &[&empty]] {
            let lines = [&[old.as_str()], newer].concat();
            assert_eq!(summary(&lines).last, None, "{newer:?}");
        }
    }

    #[test]
    fn the_newest_tokens_count_while_a_turn_runs() {
        let got = summary(&[STARTED, &tokens("new", 10), &tokens("new", 20)]);
        assert_eq!((got.last, got.tokens), (None, Some(20)));
    }

    #[test]
    fn a_long_message_and_a_long_model_are_cut() {
        let got = summary(&[&context(&"m".repeat(500)), &complete(&"x".repeat(9000))]);
        let len = |text: Option<String>| text.unwrap().chars().count();
        assert!((LAST_MAX_CHARS..LAST_MAX_CHARS + 10).contains(&len(got.last)));
        assert!((MODEL_MAX_CHARS..MODEL_MAX_CHARS + 10).contains(&len(got.model)));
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
            (meta(ID, "/w").replace("session_meta", "other"), "metadata"),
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
    fn a_pipe_is_refused_without_waiting_for_its_writer() {
        let home = home(&[]);
        fs::remove_file(file(&home, ID)).unwrap();
        let made = Command::new("mkfifo").arg(file(&home, ID)).status();
        assert!(made.unwrap().success());
        let (done, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            refused(&home, "not a regular file");
            done.send(()).unwrap();
        });
        wait.recv_timeout(Duration::from_secs(10)).unwrap();
    }

    #[test]
    fn days_are_named_as_the_calendar_does() {
        for (days, want) in [
            (0, (1970, 1, 1)),
            (59, (1970, 3, 1)),
            (11_016, (2000, 2, 29)),
            (19_782, (2024, 2, 29)),
            (19_783, (2024, 3, 1)),
            (20_818, (2026, 12, 31)),
            (20_819, (2027, 1, 1)),
            (47_541, (2100, 3, 1)),
        ] {
            assert_eq!(civil(days), want);
        }
    }

    #[test]
    fn only_the_days_around_the_threads_own_are_searched() {
        let put = |day: i64| {
            let home = tempfile::tempdir().unwrap();
            let (y, m, d) = civil(created_day(THREAD).unwrap() + day);
            let folder = home.path().join(format!("sessions/{y:04}/{m:02}/{d:02}"));
            fs::create_dir_all(&folder).unwrap();
            let name = format!("rollout-2026-01-02T03-04-05-{ID}.jsonl");
            fs::write(folder.join(name), meta(ID, "/w") + "\n").unwrap();
            read(&home).unwrap().is_some()
        };
        let found = [-2, -1, 0, 1, 2].map(put);
        assert_eq!(found, [false, true, true, true, false]);
        // An id of another version holds no time, so nothing says where to look.
        let other = THREAD.replace("-7222-", "-4222-");
        let e = Cache::default().read(Path::new("/x"), &other, Path::new("/w"));
        assert!(format!("{:#}", e.unwrap_err()).contains("when it was created"));
    }

    #[test]
    fn a_poll_neither_searches_nor_reads_again_what_did_not_change() {
        let home = home(&[&complete("one")]);
        let mut cache = Cache::default();
        let mut last = || last_of(&mut cache, &home);
        assert_eq!(last().as_deref(), Some("one"));
        // A search would now find two, and a read `two`.
        let other = format!("{THREAD}5555555");
        fs::write(file(&home, &other), meta(&other, "/w") + "\n").unwrap();
        let stamp = fs::metadata(file(&home, ID)).unwrap().modified().unwrap();
        let text = fs::read_to_string(file(&home, ID)).unwrap();
        fs::write(file(&home, ID), text.replace("one", "two")).unwrap();
        let opened = File::options().write(true).open(file(&home, ID)).unwrap();
        opened.set_modified(stamp).unwrap();
        assert_eq!(last().as_deref(), Some("one"));
    }

    #[test]
    fn a_file_that_grew_is_read_again() {
        let home = home(&[&complete("one")]);
        let mut cache = Cache::default();
        let mut last = || last_of(&mut cache, &home);
        assert_eq!(last().as_deref(), Some("one"));
        let text = fs::read_to_string(file(&home, ID)).unwrap();
        fs::write(file(&home, ID), format!("{text}{}\n", complete("two"))).unwrap();
        assert_eq!(last().as_deref(), Some("two"));
    }
}
