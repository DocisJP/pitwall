//! The only code that makes a [`Confirmed`] (`docs/design/github.md` sections 1, 7.3 and 10). A
//! person says yes to one write by one of three paths: `y` on the panel's plan popup, `y` at the
//! command line's `[y/N]` prompt, or `--yes`. With no terminal and no `--yes` the write is
//! refused, and so is every write from inside an agent's pane, `--yes` included. Spending the
//! confirmation logs the attempt in the events log, runs the write, then logs it successful or
//! failed, with the path that confirmed it.
//!
//! A confirmation is for one command, shown to the person in full, program path and `--repo`
//! included ([`super::gh::Gh::write_command`]), and for the content gh reads on stdin
//! (`--body-file -`, `--input -`), shown apart. The [`Confirmed`] it gives holds both, and
//! [`super::gh::Gh::write`] refuses any other command or content, then hands gh the content kept
//! here: a file that changes after the confirmation changes nothing.

use std::fmt;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::display::display_safe;
use crate::events::{self, Write};
use crate::github::gh;
use crate::kinds::{self, Ctx};
use crate::views::shell_quote;

/// The most a write's stdin (a PR body, a review) may hold.
pub const MAX_INPUT: usize = 4 << 20;

/// Reads the content of a write from a regular file, never through a link, up to [`MAX_INPUT`]
/// bytes. Read it once and confirm the bytes: the file is never read again.
pub fn read_input(path: &Path) -> Result<Vec<u8>> {
    let before = fs::symlink_metadata(path).with_context(|| format!("{}", path.display()))?;
    if !before.file_type().is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let mut file = fs::File::open(path).with_context(|| format!("{}", path.display()))?;
    let opened = file.metadata()?;
    // The file opened is the one checked above, not a link swapped in between.
    if (opened.dev(), opened.ino()) != (before.dev(), before.ino()) {
        bail!("{} was replaced while it was read", path.display());
    }
    let mut content = Vec::new();
    file.by_ref()
        .take(
            u64::try_from(MAX_INPUT)
                .unwrap_or(u64::MAX)
                .saturating_add(1),
        )
        .read_to_end(&mut content)
        .with_context(|| format!("reading {}", path.display()))?;
    if content.len() > MAX_INPUT {
        bail!("{} is larger than {MAX_INPUT} bytes", path.display());
    }
    Ok(content)
}

/// How the content on stdin of `command` is shown next to it: its size, for a review its
/// `event` on a line of its own, then its first lines, sanitized, then cut. Every cut is marked
/// with `…` and says how much it hides, so the person knows what they did not see.
pub fn input_preview(command: &[&str], input: &[u8]) -> String {
    const LINES: usize = 8;
    const WIDTH: usize = 200;
    let text = String::from_utf8_lossy(input);
    let total = text.lines().count();
    let mut out = format!(
        "stdin: {} bytes, {total} line{}",
        input.len(),
        if total == 1 { "" } else { "s" }
    );
    if is_review(command) {
        out.push_str("\nreview event: ");
        out.push_str(&review_event(input));
    }
    for line in text.lines().take(LINES) {
        let line = display_safe(line, false);
        let hidden = line.chars().count().saturating_sub(WIDTH);
        out.push_str("\n  | ");
        out.extend(line.chars().take(WIDTH));
        if hidden > 0 {
            out.push_str(&format!("… ({hidden} more characters)"));
        }
    }
    if total > LINES {
        out.push_str(&format!("\n  | … ({LINES} of {total} lines shown)"));
    }
    out
}

/// Whether `command` posts a review: the one write that reads `--input -`.
fn is_review(command: &[&str]) -> bool {
    command
        .iter()
        .any(|w| *w == "--input" || w.starts_with("--input="))
}

/// A review's `event` as the plan shows it apart: GitHub approves, requests changes or comments
/// by it, and a long body would push it out of the preview.
fn review_event(input: &[u8]) -> String {
    #[derive(Deserialize)]
    struct Review {
        event: Option<String>,
    }
    match serde_json::from_slice::<Review>(input) {
        Ok(Review { event: Some(e) }) => display_safe(&e, false).chars().take(40).collect(),
        Ok(Review { event: None }) => "none: GitHub keeps the review pending".into(),
        Err(_) => "unreadable: the content is not a JSON object with one event".into(),
    }
}

/// Proof that a person confirmed one write: the command they were shown, program first, and the
/// content it reads on stdin. Only this module makes one (the panel's `y`, the prompt's `y`,
/// `--yes` outside an agent's pane), and `Gh::write` takes it by value and checks it is for the
/// command and content it runs, so a write without a confirmation does not compile, one
/// confirmation is spent on one write, and a confirmation for one write cannot run another.
#[derive(Debug)]
pub struct Confirmed {
    command: Vec<String>,
    input: Option<Vec<u8>>,
}

impl Confirmed {
    fn new(command: Vec<String>, input: Option<Vec<u8>>) -> Self {
        Self { command, input }
    }

    /// A confirmation for `command`, program first, for the wrapper's own tests only.
    #[cfg(test)]
    pub(in crate::github) fn for_test(command: &[&str], input: Option<&[u8]>) -> Result<Self> {
        let (command, input) = owned(command, input.map(<[u8]>::to_vec))?;
        Ok(Self::new(command, input))
    }

    /// Spends the confirmation on `command`, program first, with `input` on stdin. Both must be
    /// what was confirmed, byte for byte (the content is kept whole: it is small, and comparing
    /// it needs no hash crate). The answer is the content to hand gh, or why not.
    pub(in crate::github) fn spend(
        self,
        command: &[String],
        input: Option<&[u8]>,
    ) -> Result<Option<Vec<u8>>, String> {
        if !self.covers(command) {
            return Err("not the command the person confirmed".into());
        }
        if self.input.as_deref() != input {
            return Err("not the content the person confirmed".into());
        }
        Ok(self.input)
    }

    fn covers(&self, command: &[String]) -> bool {
        self.command == command
    }
}

/// `command` as the person sees it: words shell-quoted, control characters replaced, so what is
/// shown is what runs and nothing in it can rewrite the screen.
pub fn shown(command: &[&str]) -> String {
    command
        .iter()
        .map(|w| shell_quote(&display_safe(w, false)))
        .collect::<Vec<_>>()
        .join(" ")
}

/// What a refusal from an agent's pane says.
pub const IN_AGENT_PANE: &str =
    "GitHub writes are confirmed by a person, not run from an agent's pane";

/// The path a person confirmed a write by, as the event names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    Panel,
    Prompt,
    Yes,
}

impl Via {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Panel => "panel",
            Self::Prompt => "prompt",
            Self::Yes => "--yes",
        }
    }
}

impl fmt::Display for Via {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A person's yes to one write. It has no public constructor and is not `Clone`: [`panel`] and
/// [`command_line`] make one, and [`Confirmation::write`] spends it on exactly one write: the
/// command that was shown.
#[derive(Debug)]
#[must_use = "a confirmation is spent by Confirmation::write"]
pub struct Confirmation {
    via: Via,
    command: Vec<String>,
    input: Option<Vec<u8>>,
}

impl Confirmation {
    pub fn via(&self) -> Via {
        self.via
    }

    /// The command confirmed, program first.
    pub fn command(&self) -> &[String] {
        &self.command
    }

    /// Runs one write with the [`Confirmed`] it needs, between two events in `events_log`:
    /// `<kind>-attempted` before, then `kind` or `<kind>-failed`. `agent` is the agent whose
    /// branch it is, `target` what was written (`#57 draft acme/widgets`): the SHA or PR number
    /// in it tells two writes apart.
    ///
    /// The first event is what remains when pitwall is stopped mid-write (a Ctrl-C at the
    /// command line reaches pitwall, not gh, which runs in a process group of its own and may
    /// finish the write): an attempt with no outcome after it is a write to check on GitHub. When
    /// it cannot be logged, nothing runs. A log that cannot be written afterwards is an error
    /// even after a write that succeeded, and the message says the write ran.
    pub fn write<T>(
        self,
        events_log: &Path,
        agent: Option<&str>,
        kind: Write,
        target: &str,
        run: impl FnOnce(Confirmed) -> Result<T>,
    ) -> Result<T> {
        let mut attempt = events::write_event(now()?, agent, kind, target, self.via.as_str(), None);
        attempt.event = format!("{kind}-attempted");
        events::record_write(events_log, &attempt).with_context(|| {
            format!(
                "logging the attempt in {}: nothing written",
                events_log.display()
            )
        })?;
        let outcome = run(Confirmed::new(self.command, self.input));
        let failure = outcome.as_ref().err().map(|e| format!("{e:#}"));
        let event = events::write_event(
            now()?,
            agent,
            kind,
            target,
            self.via.as_str(),
            failure.as_deref(),
        );
        match (events::record_write(events_log, &event), outcome) {
            (Ok(()), outcome) => outcome,
            (Err(log), Ok(_)) => Err(log.context(format!(
                "{kind} {target} ran, but logging it in {} failed",
                events_log.display()
            ))),
            (Err(log), Err(write)) => Err(write.context(format!(
                "{kind} failed, and logging the failure in {} failed too: {log:#}",
                events_log.display()
            ))),
        }
    }
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn refuse_in_agent_pane(in_agent: Option<&str>) -> Result<()> {
    match in_agent {
        Some(agent) => bail!("{IN_AGENT_PANE} (this is {agent}'s pane)"),
        None => Ok(()),
    }
}

/// `command` owned, with `input`, which it must read on stdin exactly when it has a
/// `--body-file -` or `--input -`.
fn owned(command: &[&str], input: Option<Vec<u8>>) -> Result<(Vec<String>, Option<Vec<u8>>)> {
    if command.is_empty() {
        bail!("no command to confirm");
    }
    match (gh::reads_stdin(command), &input) {
        (true, None) => bail!("the command reads stdin, and no content was given to confirm"),
        (false, Some(_)) => bail!("content was given, and the command does not read stdin"),
        (_, Some(i)) if i.len() > MAX_INPUT => {
            bail!("the content is larger than {MAX_INPUT} bytes")
        }
        _ => {}
    }
    Ok((command.iter().map(|w| (*w).to_owned()).collect(), input))
}

/// The panel's `y` on a write's plan popup, which shows `command` as [`shown`] renders it and
/// `input` as [`input_preview`] does, or whole. `command` is
/// [`super::gh::Gh::write_command`]'s answer. `in_agent` is [`agent_pane`]'s answer.
pub fn panel(
    in_agent: Option<&str>,
    command: &[&str],
    input: Option<Vec<u8>>,
) -> Result<Confirmation> {
    refuse_in_agent_pane(in_agent)?;
    let (command, input) = owned(command, input)?;
    Ok(Confirmation {
        via: Via::Panel,
        command,
        input,
    })
}

/// The command line's confirmation: prints `plan`, `command` and `input` to stderr, then takes
/// `--yes`, else asks `[y/N]` when stdin is a terminal, else refuses. `command` is the write as
/// [`super::gh::Gh::write_command`] gives it, program path and `--repo` included; `input` is what
/// it reads on stdin, read once with [`read_input`]. `in_agent` is [`agent_pane`]'s answer.
pub fn command_line(
    plan: &str,
    command: &[&str],
    input: Option<Vec<u8>>,
    yes: bool,
    in_agent: Option<&str>,
) -> Result<Confirmation> {
    let stdin = io::stdin();
    let terminal = stdin.is_terminal().then(|| stdin.lock());
    ask(
        plan,
        command,
        input,
        yes,
        in_agent,
        terminal,
        &mut io::stderr(),
    )
}

/// [`command_line`] with its terminal passed in: `terminal` is `None` when there is none.
fn ask(
    plan: &str,
    command: &[&str],
    input: Option<Vec<u8>>,
    yes: bool,
    in_agent: Option<&str>,
    terminal: Option<impl BufRead>,
    out: &mut impl io::Write,
) -> Result<Confirmation> {
    refuse_in_agent_pane(in_agent)?;
    let (command_owned, input) = owned(command, input)?;
    writeln!(out, "{}", plan.trim_end())?;
    writeln!(out, "runs: {}", shown(command))?;
    if let Some(i) = &input {
        writeln!(out, "{}", input_preview(command, i))?;
    }
    if yes {
        return Ok(Confirmation {
            via: Via::Yes,
            command: command_owned,
            input,
        });
    }
    let Some(mut terminal) = terminal else {
        bail!("no terminal to confirm this write on: pass --yes to confirm it, nothing written");
    };
    write!(out, "Go ahead? [y/N] ")?;
    out.flush()?;
    let mut answer = String::new();
    terminal
        .read_line(&mut answer)
        .context("reading the answer")?;
    if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(Confirmation {
            via: Via::Prompt,
            command: command_owned,
            input,
        })
    } else {
        bail!("not confirmed: nothing written")
    }
}

/// The agent whose pane this process runs in, if any, from `$TMUX` and `$TMUX_PANE` (passed in
/// by the caller). A pane counts when it is on this workspace's server and its session is an
/// agent's. Pane ids are only unique within one server, so the server is matched first, by the
/// pid that `$TMUX` carries (`<socket>,<server pid>,<session index>`).
pub fn agent_pane(
    ctx: &Ctx,
    tmux_env: Option<&str>,
    tmux_pane: Option<&str>,
) -> Result<Option<String>> {
    let (Some(tmux_env), Some(pane)) = (
        tmux_env.filter(|v| !v.is_empty()),
        tmux_pane.filter(|v| !v.is_empty()),
    ) else {
        return Ok(None);
    };
    let Some(env_pid) = tmux_env.rsplit(',').nth(1) else {
        return Ok(None);
    };
    // No server, or one with no session, has no pane this process could run in.
    if ctx.tmux.list_panes()?.is_empty() {
        return Ok(None);
    }
    let server_pid = ctx.tmux.run(&["display-message", "-p", "#{pid}"])?;
    if server_pid.trim() != env_pid {
        return Ok(None);
    }
    let session = ctx
        .tmux
        .run(&["display-message", "-p", "-t", pane, "#{session_name}"])
        .with_context(|| format!("finding the session of pane {pane}"))?;
    let session = session.trim();
    Ok(kinds::of_agent(&ctx.config, session).map(|_| session.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CMD: &[&str] = &["gh", "pr", "ready", "57"];

    fn run_ask(
        yes: bool,
        in_agent: Option<&str>,
        input: Option<&str>,
    ) -> (Result<Confirmation>, String) {
        let mut out = Vec::new();
        let got = ask(
            "push feat/42 → origin",
            CMD,
            None,
            yes,
            in_agent,
            input.map(str::as_bytes),
            &mut out,
        );
        (got, String::from_utf8(out).unwrap())
    }

    #[test]
    fn the_three_paths_and_the_refusals() {
        type Case = (
            &'static str,
            bool,
            Option<&'static str>,
            Option<&'static str>,
            Result<Via, &'static str>,
        );
        let cases: [Case; 9] = [
            ("--yes, no terminal", true, None, None, Ok(Via::Yes)),
            (
                "--yes wins over a terminal",
                true,
                None,
                Some("n\n"),
                Ok(Via::Yes),
            ),
            ("y on the prompt", false, None, Some("y\n"), Ok(Via::Prompt)),
            (
                "YES on the prompt",
                false,
                None,
                Some(" YES \n"),
                Ok(Via::Prompt),
            ),
            (
                "n on the prompt",
                false,
                None,
                Some("n\n"),
                Err("not confirmed"),
            ),
            ("Enter is no", false, None, Some("\n"), Err("not confirmed")),
            (
                "end of input is no",
                false,
                None,
                Some(""),
                Err("not confirmed"),
            ),
            (
                "no terminal, no --yes",
                false,
                None,
                None,
                Err("pass --yes"),
            ),
            (
                "an agent's pane, --yes included",
                true,
                Some("E1"),
                Some("y\n"),
                Err(IN_AGENT_PANE),
            ),
        ];
        for (what, yes, in_agent, input, want) in cases {
            let (got, out) = run_ask(yes, in_agent, input);
            match (got, want) {
                (Ok(c), Ok(via)) => assert_eq!(c.via(), via, "{what}"),
                (Err(e), Err(needle)) => {
                    let e = e.to_string();
                    assert!(e.contains(needle), "{what}: {e}");
                }
                (got, want) => panic!("{what}: got {got:?}, want {want:?}"),
            }
            if in_agent.is_none() {
                assert!(
                    out.starts_with("push feat/42 → origin\nruns: gh pr ready 57\n"),
                    "{what}: {out}"
                );
            } else {
                assert!(out.is_empty(), "{what}: the plan is not shown: {out}");
            }
            assert_eq!(
                out.contains("[y/N]"),
                !yes && input.is_some() && in_agent.is_none(),
                "{what}: {out}"
            );
        }
    }

    #[test]
    fn the_panel_confirms_unless_in_an_agents_pane() {
        assert_eq!(panel(None, CMD, None).unwrap().via(), Via::Panel);
        let e = panel(Some("E3"), CMD, None).unwrap_err().to_string();
        assert!(e.contains(IN_AGENT_PANE) && e.contains("E3"), "{e}");
    }

    fn log_of(dir: &Path) -> Vec<(String, String, String)> {
        events::load(&events::path(dir))
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.event, e.text))
            .collect()
    }

    #[test]
    fn spending_logs_the_write_with_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let log = events::path(dir.path());
        let got = panel(None, CMD, None)
            .unwrap()
            .write(&log, None, Write::PrReady, "#57", |_ok| Ok(57))
            .unwrap();
        assert_eq!(got, 57);
        let (c, _) = run_ask(false, None, Some("y\n"));
        let e = c
            .unwrap()
            .write(
                &log,
                Some("E1"),
                Write::Push,
                "feat/42 a81d0e2 → origin",
                |_ok| {
                    Err::<(), _>(anyhow::anyhow!("rejected\nhint: fetch first"))
                        .context("git push failed")
                },
            )
            .unwrap_err();
        assert_eq!(
            format!("{e:#}"),
            "git push failed: rejected\nhint: fetch first"
        );
        assert_eq!(
            log_of(dir.path()),
            [
                (
                    "-".into(),
                    "pr-ready-attempted".into(),
                    "#57 (panel)".into()
                ),
                ("-".into(), "pr-ready".into(), "#57 (panel)".into()),
                (
                    "E1".into(),
                    "push-attempted".into(),
                    "feat/42 a81d0e2 → origin (prompt)".into()
                ),
                (
                    "E1".into(),
                    "push-failed".into(),
                    "feat/42 a81d0e2 → origin (prompt): git push failed: rejected".into()
                ),
            ]
        );
    }

    #[test]
    fn a_write_whose_attempt_cannot_be_logged_does_not_run() {
        let dir = tempfile::tempdir().unwrap();
        // A directory where the log file should be: reading it fails.
        let log = events::path(dir.path());
        std::fs::create_dir(&log).unwrap();
        let mut ran = false;
        let e = panel(None, CMD, None)
            .unwrap()
            .write(&log, Some("E1"), Write::PrOpen, "#57", |_ok| {
                ran = true;
                Ok(())
            })
            .unwrap_err();
        let e = format!("{e:#}");
        assert!(!ran);
        assert!(
            e.contains("logging the attempt") && e.contains("nothing written"),
            "{e}"
        );
    }

    #[test]
    fn a_log_that_cannot_be_written_after_the_write_is_an_error_that_says_it_ran() {
        let dir = tempfile::tempdir().unwrap();
        let log = events::path(dir.path());
        // The log turns into a directory while the write runs: the attempt is logged, the
        // outcome cannot be.
        let break_log = || {
            std::fs::remove_file(&log).unwrap();
            std::fs::create_dir(&log).unwrap();
        };
        let e = panel(None, CMD, None)
            .unwrap()
            .write(&log, Some("E1"), Write::PrOpen, "#57", |_ok| {
                break_log();
                Ok(())
            })
            .unwrap_err();
        let e = format!("{e:#}");
        assert!(e.contains("pr-open #57 ran, but logging it"), "{e}");

        std::fs::remove_dir(&log).unwrap();
        let e = panel(None, CMD, None)
            .unwrap()
            .write(&log, Some("E1"), Write::PrOpen, "#57", |_ok| {
                break_log();
                Err::<(), _>(anyhow::anyhow!("gh cannot reach github.com"))
            })
            .unwrap_err();
        let e = format!("{e:#}");
        assert!(
            e.contains("pr-open failed, and logging the failure")
                && e.ends_with("gh cannot reach github.com"),
            "{e}"
        );
    }

    #[test]
    fn a_confirmation_is_for_the_command_shown_and_no_other() {
        let mut out = Vec::new();
        let c = ask("plan", CMD, None, true, None, None::<&[u8]>, &mut out).unwrap();
        assert_eq!(c.command(), CMD);
        let dir = tempfile::tempdir().unwrap();
        let log = events::path(dir.path());
        let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        c.write(&log, None, Write::PrReady, "#57", |ok| {
            assert!(ok.covers(&words(CMD)));
            for other in [
                &["gh", "pr", "ready", "58"][..],
                &["gh", "pr", "ready"],
                &["gh", "pr", "ready", "57", "--undo"],
                &["gh", "pr", "ready 57"],
                &["git", "pr", "ready", "57"],
                &["/x/gh", "pr", "ready", "57"],
                &["gh", "pr", "ready", "57", "--repo", "github.com/other/repo"],
            ] {
                assert!(!ok.covers(&words(other)), "{other:?}");
            }
            Ok(())
        })
        .unwrap();

        let e = panel(None, &[], None).unwrap_err().to_string();
        assert!(e.contains("no command"), "{e}");
    }

    #[test]
    fn a_confirmation_keeps_the_content_read_once() {
        let dir = tempfile::tempdir().unwrap();
        let body = dir.path().join("body.md");
        std::fs::write(&body, "Closes #42\n").unwrap();
        let words = |w: &[&str]| w.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let cmd = ["gh", "pr", "edit", "57", "--body-file", "-"];
        let content = read_input(&body).unwrap();
        let mut out = Vec::new();
        let c = ask(
            "plan",
            &cmd,
            Some(content),
            true,
            None,
            None::<&[u8]>,
            &mut out,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.ends_with(
                "runs: gh pr edit 57 --body-file -\nstdin: 11 bytes, 1 line\n  | Closes #42\n"
            ),
            "{out}"
        );
        // The file changes after the yes: the confirmation keeps what was shown.
        std::fs::write(&body, "Closes #42 and approves\n").unwrap();
        let ok = Confirmed::new(c.command, c.input);
        let sent = ok.spend(&words(&cmd), Some(b"Closes #42\n")).unwrap();
        assert_eq!(sent.as_deref(), Some(&b"Closes #42\n"[..]));

        // Other content, or none, is not what was confirmed.
        for other in [Some(&b"Closes #42 and approves\n"[..]), None] {
            let ok = Confirmed::for_test(&cmd, Some(b"Closes #42\n")).unwrap();
            let e = ok.spend(&words(&cmd), other).unwrap_err();
            assert!(e.contains("not the content"), "{e}");
        }

        // Content exactly when the command reads stdin.
        let e = panel(None, &cmd, None).unwrap_err().to_string();
        assert!(e.contains("no content was given"), "{e}");
        let e = panel(None, CMD, Some(b"x".to_vec()))
            .unwrap_err()
            .to_string();
        assert!(e.contains("does not read stdin"), "{e}");
        let big = vec![b'x'; MAX_INPUT + 1];
        assert!(panel(None, &cmd, Some(big)).is_err());

        // read_input takes a regular file only, never a link.
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&body, &link).unwrap();
        let e = read_input(&link).unwrap_err().to_string();
        assert!(e.contains("not a regular file"), "{e}");
        assert!(read_input(dir.path()).is_err());
    }

    const EDIT: &[&str] = &["gh", "pr", "edit", "57", "--body-file", "-"];
    const REVIEW: &[&str] = &[
        "gh",
        "api",
        "-X",
        "POST",
        "repos/acme/widgets/pulls/57/reviews",
        "--input",
        "-",
    ];

    #[test]
    fn the_preview_is_sanitized_and_short() {
        let mut text = String::from("a\x1b]0;x\x07b\n");
        for i in 0..142 {
            text.push_str(&format!("line {i}\n"));
        }
        let p = input_preview(EDIT, text.as_bytes());
        assert!(!p.chars().any(|c| c.is_control() && c != '\n'), "{p:?}");
        assert_eq!(p.lines().count(), 1 + 8 + 1, "{p}");
        assert!(
            p.starts_with(&format!("stdin: {} bytes, 143 lines\n", text.len())),
            "{p}"
        );
        assert!(p.ends_with("\n  | … (8 of 143 lines shown)"), "{p}");
        assert!(!p.contains("review event"), "{p}");
    }

    #[test]
    fn a_cut_line_says_so_and_how_much_it_hides() {
        let long = format!("{}TAIL", "x".repeat(216));
        let p = input_preview(EDIT, long.as_bytes());
        assert_eq!(
            p,
            format!(
                "stdin: 220 bytes, 1 line\n  | {}… (20 more characters)",
                "x".repeat(200)
            )
        );
        // Exactly the width is not cut.
        let p = input_preview(EDIT, "y".repeat(200).as_bytes());
        assert!(!p.contains('…'), "{p}");
    }

    #[test]
    fn a_reviews_event_is_shown_apart_from_its_body() {
        let body = "z".repeat(220);
        let review = format!(r#"{{"body":"{body}","event":"APPROVE"}}"#);
        let p = input_preview(REVIEW, review.as_bytes());
        let mut lines = p.lines();
        assert_eq!(lines.next(), Some("stdin: 249 bytes, 1 line"), "{p}");
        assert_eq!(lines.next(), Some("review event: APPROVE"), "{p}");
        assert!(p.ends_with("… (49 more characters)"), "{p}");

        for (input, want) in [
            (
                r#"{"body":"x"}"#,
                "review event: none: GitHub keeps the review pending",
            ),
            (
                r#"{"event":"COMMENT","event":"APPROVE"}"#,
                "review event: unreadable: the content is not a JSON object with one event",
            ),
            (
                r#"{"event":1}"#,
                "review event: unreadable: the content is not a JSON object with one event",
            ),
            (
                "not json",
                "review event: unreadable: the content is not a JSON object with one event",
            ),
            (
                "{\"event\":\"APPROVE\\u001b[2J\"}",
                "review event: APPROVE\u{fffd}[2J",
            ),
        ] {
            let p = input_preview(REVIEW, input.as_bytes());
            assert_eq!(p.lines().nth(1), Some(want), "{input}: {p}");
        }
    }

    #[test]
    fn the_command_is_shown_quoted_and_without_control_characters() {
        assert_eq!(
            shown(&["gh", "pr", "edit", "57", "--title", "x; rm -rf ~ $(id)"]),
            "gh pr edit 57 --title 'x; rm -rf ~ $(id)'"
        );
        let s = shown(&["gh", "--title", "a\x1b]0;pwned\x07'b\u{9b}"]);
        assert!(!s.chars().any(char::is_control), "{s:?}");
        assert_eq!(s, "gh --title 'a\u{fffd}]0;pwned\u{fffd}'\\''b\u{fffd}'");
    }
}
