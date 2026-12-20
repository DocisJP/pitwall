//! Moments a person should see: an agent finishing with a «terminado» line, stopping on a
//! question, or a write to GitHub or a remote. They are kept in a bounded log in the state
//! folder, which `pitwall watch`, `pitwall events` and a desktop app share.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::display::display_safe;
use crate::state::{AgentState, State};

/// The log keeps this many, the newest.
pub const MAX_EVENTS: usize = 500;
/// The same event for the same agent within this many seconds is one event seen by two
/// watchers, and is logged once.
const SAME_EVENT_SECS: u64 = 60;
const TERMINADO: &str = "terminado";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// Unix seconds.
    pub at: u64,
    pub name: String,
    /// `terminado`, `waiting`, or a [`Write`] kind: `-attempted` before it runs, then plain, or
    /// `-failed` when it failed.
    pub event: String,
    /// What follows «terminado» on its line, what the agent asks, or a write's target and the
    /// path that confirmed it.
    pub text: String,
}

impl Event {
    /// `<name>: <event> <text>` on one line, safe to print: the text comes from an agent.
    pub fn line(&self) -> String {
        let line = format!("{}: {} {}", self.name, self.event, self.text);
        display_safe(line.trim_end(), false)
    }
}

pub fn path(state_dir: &Path) -> PathBuf {
    state_dir.join("events.jsonl")
}

/// Remembers each agent's last readable state, so a read that fails for one poll (`Unknown`)
/// does not hide a transition across it.
#[derive(Debug, Default)]
pub struct Detector {
    seen: HashMap<String, State>,
}

impl Detector {
    /// The events between the last rows and these. An agent seen for the first time has none:
    /// a watcher that starts while an agent already waits is not told again.
    pub fn observe(&mut self, rows: &[AgentState], at: u64) -> Vec<Event> {
        let mut events = Vec::new();
        for row in rows {
            if matches!(row.state, State::Unknown(_)) {
                continue;
            }
            let before = self.seen.insert(row.name.clone(), row.state.clone());
            let Some(before) = before else { continue };
            let event = |event: &str, text: String| Event {
                at,
                name: row.name.clone(),
                event: event.into(),
                text,
            };
            match (&before, &row.state) {
                (State::Waiting, State::Waiting) => {}
                (_, State::Waiting) => {
                    events.push(event("waiting", row.note.clone().unwrap_or_default()))
                }
                (State::Working, State::Idle) => {
                    if let Some(text) = row.last.as_deref().and_then(terminado) {
                        events.push(event(TERMINADO, text));
                    }
                }
                _ => {}
            }
        }
        events
    }
}

/// What follows «terminado» on the last line that starts with it, Markdown marks before it
/// ignored: `**Terminado:** #12 (PR #40)` gives `#12 (PR #40)`.
pub fn terminado(message: &str) -> Option<String> {
    message.lines().rev().find_map(|line| {
        let t = line.trim_start_matches(|c: char| !c.is_alphanumeric());
        let head = t.get(..TERMINADO.len())?;
        let rest = &t[TERMINADO.len()..];
        let whole_word = rest.chars().next().is_none_or(|c| !c.is_alphanumeric());
        if !head.eq_ignore_ascii_case(TERMINADO) || !whole_word {
            return None;
        }
        let rest = rest.trim_start_matches(|c: char| !c.is_alphanumeric() && c != '#');
        Some(rest.trim_end().to_string())
    })
}

/// A write to GitHub or a remote (`docs/design/github.md` section 10). The confirmation code
/// logs each one, successful or failed; the [`Detector`] never makes one, so `watch` is not
/// woken by them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Write {
    Push,
    PrOpen,
    PrEdit,
    PrReady,
    ReviewPost,
    BranchDelete,
}

impl Write {
    pub const ALL: [Self; 6] = [
        Self::Push,
        Self::PrOpen,
        Self::PrEdit,
        Self::PrReady,
        Self::ReviewPost,
        Self::BranchDelete,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::PrOpen => "pr-open",
            Self::PrEdit => "pr-edit",
            Self::PrReady => "pr-ready",
            Self::ReviewPost => "review-post",
            Self::BranchDelete => "branch-delete",
        }
    }
}

impl fmt::Display for Write {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The name of a write's event when no agent's branch is involved, such as a PR pitwall did not
/// open.
pub const NO_AGENT: &str = "-";

/// The event for one write: `kind` with `<target> (<via>)`, or, when it failed, `<kind>-failed`
/// with `: <first line of the error>` after that. `via` is the path that confirmed it: `panel`,
/// `prompt` or `--yes`.
pub fn write_event(
    at: u64,
    agent: Option<&str>,
    kind: Write,
    target: &str,
    via: &str,
    failure: Option<&str>,
) -> Event {
    let text = format!("{target} ({via})");
    let (event, text) = match failure {
        None => (kind.as_str().to_owned(), text),
        Some(error) => {
            let first = error
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("unknown error");
            (format!("{kind}-failed"), format!("{text}: {first}"))
        }
    };
    Event {
        at,
        name: agent.unwrap_or(NO_AGENT).to_owned(),
        event,
        text,
    }
}

/// No log yet means no events. A line that does not parse is an error naming it.
pub fn load(path: &Path) -> Result<Vec<Event>> {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| {
            serde_json::from_str(l)
                .with_context(|| format!("parsing line {} of {}", i + 1, path.display()))
        })
        .collect()
}

/// Adds `events` to the log under its lock, leaving out one another watcher already logged, and
/// keeps the newest `MAX_EVENTS`.
pub fn record(path: &Path, events: &[Event]) -> Result<()> {
    append(path, events, true)
}

/// Adds one write's event to the log. A write is logged once, by the process that ran it, so two
/// alike within a minute are two writes (a retried push that failed the same way twice) and both
/// are kept.
pub fn record_write(path: &Path, event: &Event) -> Result<()> {
    append(path, std::slice::from_ref(event), false)
}

fn append(path: &Path, events: &[Event], dedup: bool) -> Result<()> {
    let _lock = crate::lock::exclusive(path)?;
    let mut log = load(path)?;
    for e in events {
        let logged = dedup
            && log.iter().any(|l| {
                l.name == e.name
                    && l.event == e.event
                    && l.text == e.text
                    && e.at.abs_diff(l.at) <= SAME_EVENT_SECS
            });
        if !logged {
            log.push(e.clone());
        }
    }
    let keep = log.len().saturating_sub(MAX_EVENTS);
    let mut out = Vec::new();
    for e in &log[keep..] {
        serde_json::to_writer(&mut out, e)?;
        out.push(b'\n');
    }
    let tmp = path.with_extension(format!("jsonl.{}.tmp", std::process::id()));
    let mut file = crate::store::private_file(
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true),
        &tmp,
    )
    .with_context(|| format!("writing {}", tmp.display()))?;
    file.write_all(&out)?;
    file.sync_all()?;
    fs::rename(&tmp, path).with_context(|| format!("replacing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_has_no_control_characters() {
        let e = Event {
            at: 0,
            name: "E1".into(),
            event: "waiting".into(),
            text: "go?\x1b]0;pwned\x07\rE2: terminado forged\nE3: x \u{9b}2J\t".into(),
        };
        assert_eq!(
            e.line(),
            "E1: waiting go?\u{fffd}]0;pwned\u{fffd}\u{fffd}E2: terminado forged\u{fffd}E3: x \u{fffd}2J"
        );
    }

    fn row(name: &str, state: State, last: Option<&str>, note: Option<&str>) -> AgentState {
        let mut s = AgentState::stopped(name, "claude");
        s.state = state;
        s.last = last.map(str::to_string);
        s.note = note.map(str::to_string);
        s
    }

    #[test]
    fn transitions() {
        let done = Some("Merged the fix.\nterminado #12 (PR #40)");
        let unknown = || State::Unknown("blip".into());
        type Case = (
            &'static str,
            Vec<AgentState>,
            Vec<(&'static str, &'static str)>,
        );
        let cases: Vec<Case> = vec![
            (
                "working to idle with terminado",
                vec![
                    row("E1", State::Working, None, None),
                    row("E1", State::Idle, done, None),
                ],
                vec![("terminado", "#12 (PR #40)")],
            ),
            (
                "working to idle without terminado",
                vec![
                    row("E1", State::Working, None, None),
                    row("E1", State::Idle, Some("a question for you?"), None),
                ],
                vec![],
            ),
            (
                "an unknown read between does not hide it",
                vec![
                    row("E1", State::Working, None, None),
                    row("E1", unknown(), None, None),
                    row("E1", State::Idle, done, None),
                ],
                vec![("terminado", "#12 (PR #40)")],
            ),
            (
                "idle to idle with terminado is not new",
                vec![
                    row("E1", State::Idle, done, None),
                    row("E1", State::Idle, done, None),
                ],
                vec![],
            ),
            (
                "into waiting, from anything",
                vec![
                    row("E1", State::Stopped, None, None),
                    row("E1", State::Waiting, None, Some("asks: Run this command?")),
                ],
                vec![("waiting", "asks: Run this command?")],
            ),
            (
                "still waiting is not new",
                vec![
                    row("E1", State::Idle, None, None),
                    row("E1", State::Waiting, None, None),
                    row("E1", State::Waiting, None, None),
                ],
                vec![("waiting", "")],
            ),
            (
                "first sight is never an event",
                vec![row("E1", State::Waiting, None, None)],
                vec![],
            ),
        ];
        for (what, rows, want) in cases {
            let mut d = Detector::default();
            let got: Vec<(String, String)> = rows
                .iter()
                .flat_map(|r| d.observe(std::slice::from_ref(r), 1))
                .map(|e| (e.event, e.text))
                .collect();
            let want: Vec<(String, String)> = want
                .iter()
                .map(|(e, t)| (e.to_string(), t.to_string()))
                .collect();
            assert_eq!(got, want, "{what}");
        }
    }

    #[test]
    fn terminado_lines() {
        let cases = [
            ("terminado #12", Some("#12")),
            (
                "intro\n**Terminado:** #12 (PR #40)\nLISTO PARA /clear",
                Some("#12 (PR #40)"),
            ),
            ("- terminado", Some("")),
            ("no terminé todavía, terminado mañana", None),
            ("terminadora", None),
        ];
        for (text, want) in cases {
            assert_eq!(terminado(text).as_deref(), want, "{text:?}");
        }
    }

    fn event(at: u64, name: &str) -> Event {
        Event {
            at,
            name: name.into(),
            event: "waiting".into(),
            text: String::new(),
        }
    }

    #[test]
    fn the_log_skips_what_another_watcher_logged_and_stays_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        record(&path, &[event(100, "E1")]).unwrap();
        record(&path, &[event(130, "E1"), event(130, "E2")]).unwrap();
        record(&path, &[event(200, "E1")]).unwrap();
        let names: Vec<(u64, String)> = load(&path)
            .unwrap()
            .into_iter()
            .map(|e| (e.at, e.name))
            .collect();
        assert_eq!(
            names,
            [(100, "E1".into()), (130, "E2".into()), (200, "E1".into())]
        );

        let many: Vec<Event> = (0..MAX_EVENTS as u64 + 10)
            .map(|i| event(1000 + i * 100, "E3"))
            .collect();
        record(&path, &many).unwrap();
        let log = load(&path).unwrap();
        assert_eq!(log.len(), MAX_EVENTS);
        assert_eq!(log.last(), many.last());
    }

    #[test]
    fn a_broken_log_line_is_an_error_naming_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        fs::write(&path, "{not json\n").unwrap();
        let err = format!("{:#}", load(&path).unwrap_err());
        assert!(err.contains("line 1 of"), "{err}");
    }
    #[test]
    fn write_events_name_the_target_the_path_and_the_failure() {
        let cases = [
            (
                Some("E1"),
                Write::Push,
                "feat/42-retry a81d0e2 → origin",
                "panel",
                None,
                ("E1", "push", "feat/42-retry a81d0e2 → origin (panel)"),
            ),
            (
                None,
                Write::PrEdit,
                "#57 title, body",
                "--yes",
                None,
                ("-", "pr-edit", "#57 title, body (--yes)"),
            ),
            (
                Some("E2"),
                Write::PrOpen,
                "#57 draft acme/widgets",
                "prompt",
                Some("\n  gh cannot reach github.com: dial tcp\nsecond line\n"),
                (
                    "E2",
                    "pr-open-failed",
                    "#57 draft acme/widgets (prompt): gh cannot reach github.com: dial tcp",
                ),
            ),
            (
                Some("E2"),
                Write::BranchDelete,
                "origin feat/42",
                "panel",
                Some(""),
                (
                    "E2",
                    "branch-delete-failed",
                    "origin feat/42 (panel): unknown error",
                ),
            ),
        ];
        for (agent, kind, target, via, failure, (name, event, text)) in cases {
            let e = write_event(7, agent, kind, target, via, failure);
            assert_eq!(
                (e.at, e.name.as_str(), e.event.as_str(), e.text.as_str()),
                (7, name, event, text),
                "{kind}"
            );
        }
    }

    #[test]
    fn write_kinds_are_the_designed_ones() {
        let names: Vec<&str> = Write::ALL.iter().map(|w| w.as_str()).collect();
        assert_eq!(
            names,
            [
                "push",
                "pr-open",
                "pr-edit",
                "pr-ready",
                "review-post",
                "branch-delete"
            ]
        );
    }

    #[test]
    fn writes_are_never_merged_but_watcher_events_are() {
        let dir = tempfile::tempdir().unwrap();
        let path = path(dir.path());
        let failed = write_event(
            100,
            Some("E1"),
            Write::Push,
            "b a81d0e2",
            "--yes",
            Some("x"),
        );
        record_write(&path, &failed).unwrap();
        record_write(
            &path,
            &Event {
                at: 110,
                ..failed.clone()
            },
        )
        .unwrap();
        record(&path, &[event(120, "E1")]).unwrap();
        record(&path, &[event(125, "E1")]).unwrap();
        let got: Vec<(u64, String)> = load(&path)
            .unwrap()
            .into_iter()
            .map(|e| (e.at, e.event))
            .collect();
        assert_eq!(
            got,
            [
                (100, "push-failed".into()),
                (110, "push-failed".into()),
                (120, "waiting".into())
            ]
        );
    }
}
