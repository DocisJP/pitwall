//! What can be done to the agents, as plain synchronous calls on one `Ctx`. The CLI and the panel
//! call these, and a desktop app will too, so each action has one implementation.

use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::app;
use crate::events::{self, Detector, Event};
use crate::github::{self, issue};
use crate::kinds::look::{Front, last_look};
use crate::kinds::transcript::cut;
use crate::kinds::{self, Clear, Ctx, StartArgs};
use crate::labels::Labels;
use crate::state::{AgentState, Source, State};
use crate::tmux::Pane;

/// An action on one running agent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Verb {
    Clear,
    Restart,
    Stop,
}

impl Verb {
    pub fn word(self) -> &'static str {
        match self {
            Verb::Clear => "clear",
            Verb::Restart => "restart",
            Verb::Stop => "stop",
        }
    }
}

/// Runs `verb` on `name`.
pub fn act(ctx: &Ctx, verb: Verb, name: &str) -> Result<()> {
    match verb {
        Verb::Clear => kinds::run_action(ctx, name, |k| k.clear, "clear"),
        Verb::Restart => kinds::run_action(ctx, name, |k| k.restart, "restart"),
        Verb::Stop => kinds::stop(ctx, name),
    }
}

/// What `verb` did to `name`, once it went well.
pub fn done(ctx: &Ctx, verb: Verb, name: &str) -> String {
    match verb {
        Verb::Clear => {
            kinds::clear_of(&ctx.config, name).map_or_else(|| "cleared".into(), |c| c.done())
        }
        Verb::Restart => "restarted".into(),
        Verb::Stop => "stopped".into(),
    }
}

/// Reads the labels file again, so a label set from another process shows.
pub fn reload_labels(ctx: &mut Ctx, labels_path: &Path) -> Result<()> {
    ctx.labels = Labels::load(labels_path)?;
    Ok(())
}

/// Sets `name`'s label, or clears it when `text` is blank.
pub fn set_label(ctx: &Ctx, labels_path: &Path, name: &str, text: &str) -> Result<()> {
    kinds::require_kind(&ctx.config, name)?;
    Labels::update(labels_path, |l| l.set(name, text))
}

/// One row per agent in `asked`, or per agent there is to show when it is empty.
pub fn rows(ctx: &Ctx, asked: &[String]) -> Result<Vec<AgentState>> {
    let panes = ctx.tmux.list_panes()?;
    let names = kinds::agent_names(ctx, &panes, asked)?;
    Ok(kinds::read_all(ctx, &panes, &names))
}

fn row(ctx: &Ctx, name: &str) -> Result<AgentState> {
    rows(ctx, &[name.to_owned()])?
        .pop()
        .with_context(|| format!("{name} was not read"))
}

/// The agents whose tmux pane runs, in panel order.
pub fn running(ctx: &Ctx) -> Result<Vec<String>> {
    let panes = ctx.tmux.list_panes()?;
    Ok(kinds::agent_names(ctx, &panes, &[])?
        .into_iter()
        .filter(|n| panes.iter().any(|p| &p.session == n && !p.dead))
        .collect())
}

/// Starts each name that is not running, after checking every name is an agent's. Each name's
/// result is its own: `Ok(false)` says it already ran.
pub fn start(ctx: &Ctx, names: &[String], args: &StartArgs) -> Result<Vec<(String, Result<bool>)>> {
    for name in names {
        kinds::require_kind(&ctx.config, name)?;
    }
    Ok(names
        .iter()
        .map(|name| (name.clone(), kinds::start_if_missing(ctx, name, args)))
        .collect())
}

/// Every agent at one moment, for `pitwall snapshot --json` and a desktop app.
#[derive(Debug, Serialize)]
pub struct Snapshot {
    /// The workspace the agents belong to, so a reader always knows which one it saw.
    pub workspace: String,
    /// Unix seconds.
    pub updated_at: u64,
    pub agents: Vec<Lane>,
}

/// One agent in a `Snapshot`. Unlike a status row, `label` is only what `pitwall label` set, and
/// `last` is one line.
#[derive(Debug, Serialize, PartialEq)]
pub struct Lane {
    pub name: String,
    pub kind: String,
    /// `working`, `waiting`, `idle`, `stopped` (no tmux session), `dead` (its process exited and
    /// the pane stayed) or `unknown`, with `reason` saying why.
    pub state: &'static str,
    pub reason: Option<String>,
    pub model: Option<String>,
    pub label: Option<String>,
    pub dir: Option<PathBuf>,
    /// The last line of the agent's last message, where a handoff such as `terminado` goes.
    pub last: Option<String>,
}

pub fn snapshot(ctx: &Ctx, workspace: &str) -> Result<Snapshot> {
    let panes = ctx.tmux.list_panes()?;
    let names = kinds::agent_names(ctx, &panes, &[])?;
    let agents = kinds::read_all(ctx, &panes, &names)
        .into_iter()
        .map(|s| {
            let pane = panes.iter().find(|p| p.session == s.name);
            lane(ctx.labels.get(&s.name), pane, s)
        })
        .collect();
    let updated_at = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)?
        .as_secs();
    Ok(Snapshot {
        workspace: workspace.to_owned(),
        updated_at,
        agents,
    })
}

pub fn lane(label: Option<&str>, pane: Option<&Pane>, s: AgentState) -> Lane {
    let process_exited = pane.is_some_and(|p| p.dead);
    let (state, reason) = match s.state {
        State::Stopped if process_exited => ("dead", None),
        State::Unknown(why) => ("unknown", Some(why)),
        State::Working => ("working", None),
        State::Waiting => ("waiting", None),
        State::Idle => ("idle", None),
        State::Stopped => ("stopped", None),
    };
    Lane {
        name: s.name,
        kind: s.kind,
        state,
        reason,
        model: s.model,
        label: label.map(str::to_string),
        dir: s.dir,
        last: s.last.as_deref().and_then(last_line),
    }
}

/// The last line with text.
pub fn last_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(str::to_string)
}

/// Polls every agent each `poll` until one finishes with a «terminado» line or stops on a
/// question, logs what happened in `events_path` and returns it. Blocks until then.
pub fn watch(
    ctx: &mut Ctx,
    labels_path: &Path,
    events_path: &Path,
    poll: Duration,
) -> Result<Vec<Event>> {
    let mut detector = Detector::default();
    loop {
        reload_labels(ctx, labels_path)?;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_secs();
        let found = detector.observe(&rows(ctx, &[])?, now);
        if !found.is_empty() {
            events::record(events_path, &found)?;
            return Ok(found);
        }
        thread::sleep(poll);
    }
}

/// How long a pane may take to show a paste and stop changing.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);
const SETTLE_POLL: Duration = Duration::from_millis(150);
/// The longest label made from a brief's first line.
const LABEL_MAX_CHARS: usize = 60;

/// What tmux could tell `assign` about the agent's bracketed paste.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[must_use]
pub enum Paste {
    /// The agent's program asked for bracketed paste.
    Bracketed,
    /// tmux before 3.7 has no `bracket_paste_flag`, so nothing could tell; the paste went ahead
    /// on the proof that the pane runs the agent, idle and not in a shell.
    Unchecked,
}

impl Paste {
    /// What the person should know after the paste, if anything.
    pub fn note(self, name: &str) -> Option<String> {
        (self == Self::Unchecked).then(|| {
            format!(
                "this tmux cannot show whether {name}'s program asked for bracketed paste (tmux \
                 3.7 can); the brief went in because {name} was proven to be the agent, idle"
            )
        })
    }
}

/// Reads whether the agent in `name` asked for bracketed paste. tmux 3.7 added the format: an
/// older one expands it to nothing, which is `Unchecked`, never a yes.
fn paste_mode(ctx: &Ctx, name: &str) -> Result<Paste> {
    match ctx
        .tmux
        .pane_format(name, "#{bracket_paste_flag}")?
        .as_str()
    {
        "1" => Ok(Paste::Bracketed),
        "" => Ok(Paste::Unchecked),
        _ => bail!(
            "{name}'s program has not asked for bracketed paste, so each line of the brief would \
             go in as its own Enter; not assigned"
        ),
    }
}

/// Hands an idle agent the brief in `file` as its next turn, and labels it with `label`, else the
/// brief's first line. Nothing is typed without positive proof that the pane runs the agent and
/// that it is idle (`kinds::require_idle_agent`). The brief goes in as one bracketed paste, and
/// Enter is pressed only once the paste shows and one last look finds the agent's input box, where
/// its kind can tell, no question, since Enter would answer it, and no shell ([`free_screen`]). A
/// program that has not asked for bracketed paste is refused when tmux can tell (3.7 and later);
/// see [`Paste`].
pub fn assign(
    ctx: &Ctx,
    labels_path: &Path,
    name: &str,
    file: &Path,
    label: Option<&str>,
) -> Result<Paste> {
    kinds::require_kind(&ctx.config, name)?;
    let brief = std::fs::read_to_string(file)
        .with_context(|| format!("reading the brief {}", file.display()))?;
    if brief.trim().is_empty() {
        bail!("{} is empty, nothing to assign", file.display());
    }
    if let Some((line, c)) = control_char(&brief) {
        bail!(
            "{} holds a control character ({:#04x}) on line {line}; a brief may hold only text, \
             newlines and tabs, since an escape could end the paste early and press keys",
            file.display(),
            u32::from(c)
        );
    }
    kinds::require_idle_agent(ctx, name, "not assigned")?;
    free_screen(ctx, name)?;
    let paste = paste_mode(ctx, name)?;
    let before = ctx.tmux.capture(name, 60)?;
    let buffer = format!(
        "{}-{name}-{}-{}",
        app::tmux_name!("assign"),
        std::process::id(),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)?
            .as_nanos()
    );
    ctx.tmux.paste_text(name, &buffer, &brief)?;
    settle_after(ctx, name, &before)
        .with_context(|| format!("Enter not pressed; the brief may sit in {name}'s input"))?;
    kinds::require_not_shell(ctx, name, "Enter not pressed")?;
    // Last: nothing may be read between this look and Enter.
    free_screen(ctx, name)
        .with_context(|| format!("after the paste, Enter not pressed on {name}"))?;
    ctx.tmux.press_enter(name)?;
    let label = label.map_or_else(|| label_of(&brief), str::to_string);
    set_label(ctx, labels_path, name, &label)?;
    Ok(paste)
}

/// How long a freshly started agent may take to show it is idle.
const START_TIMEOUT: Duration = Duration::from_secs(90);
const START_POLL: Duration = Duration::from_millis(300);

/// What `assign --issue` does to the agent before the brief (`docs/design/github.md` 3.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentStep {
    /// Not running: start it in the worktree.
    Start,
    /// Idle in the worktree: clear it the way its kind does, then assign.
    Clear(Clear),
    /// Idle in the worktree, `--keep-context`: assign as it is.
    KeepContext,
    /// Idle in another folder: a clear cannot move it, so stop it and start it in the worktree.
    Restart,
}

/// Everything `assign --issue` will do, read and decided, nothing written but the base fetch.
#[derive(Debug)]
pub struct IssuePlan {
    pub prepared: issue::Prepared,
    pub step: AgentStep,
}

impl IssuePlan {
    /// The plan as the person reads it before saying yes.
    pub fn text(&self, name: &str) -> String {
        let p = &self.prepared;
        let mut lines = vec![format!("assign issue #{} to {name}", p.issue.number)];
        lines.extend(p.plan_lines());
        let worktree = p.worktree.display();
        lines.push(match &self.step {
            AgentStep::Start => format!("agent     start {name} in {worktree}"),
            AgentStep::Clear(Clear::Types(line)) => {
                format!("agent     {line} {name}, then the brief")
            }
            AgentStep::Clear(how @ Clear::NewSession) => {
                format!("agent     {name} {}, then the brief", how.plan())
            }
            AgentStep::KeepContext => format!("agent     {name} keeps its context"),
            AgentStep::Restart => format!("agent     stop {name} and start it in {worktree}"),
        });
        if matches!(self.step, AgentStep::Start | AgentStep::Restart) {
            lines.push(format!(
                "note      if {name} asks to trust the folder, pitwall stops there: trust {} once \
                 (it covers this workspace's worktrees, no other repository) or answer in its pane",
                workspace_worktrees(&p.worktree).display()
            ));
        }
        lines.join("\n")
    }

    /// The issue's `updatedAt` and a digest of its text, as the plan shows them: an approval of
    /// untrusted text names them, so a later edit cannot ride on that approval.
    pub fn version(&self) -> String {
        issue::version(&self.prepared.issue)
    }

    /// Whether the issue's author has write access (7.2): else `--untrusted` is needed.
    pub fn trusted(&self) -> bool {
        self.prepared.issue.permission.trusted()
    }
}

/// Reads the issue and the agent and decides the plan. A busy agent, one with no proof it runs,
/// a dirty worktree or a secret in the brief is refused here, before anything is written.
pub fn plan_issue(
    ctx: &Ctx,
    state_dir: &Path,
    workspace: &str,
    name: &str,
    number: u64,
    opts: &issue::Options,
    keep_context: bool,
) -> Result<IssuePlan> {
    kinds::require_kind(&ctx.config, name)?;
    // It may stop the agent and start it in a worktree, with a command that may resume a session.
    if kinds::is_named(&ctx.config, name) {
        bail!("--issue is not offered for {name}, which has a command of its own; not assigned");
    }
    let cfg = github::require(&ctx.config)?;
    let folder = agent_folder(ctx, name)?;
    let prepared = issue::prepare(cfg, state_dir, workspace, name, number, opts)?;
    // GitHub's text is cleaned, but the rules file goes in verbatim: refuse here, before the
    // worktree and the branch exist, what `assign` would refuse at the end.
    if let Some((line, c)) = control_char(&prepared.brief.text) {
        bail!(
            "line {line} of the brief holds a control character ({:#04x}), from the rules file; \
             nothing assigned",
            u32::from(c)
        );
    }
    let step = match folder {
        None => AgentStep::Start,
        Some(dir) if dir.as_deref().is_some_and(|d| prepared.is_worktree(d)) => {
            if keep_context {
                AgentStep::KeepContext
            } else {
                let how = kinds::clear_of(&ctx.config, name).with_context(|| {
                    format!(
                        "{name} is idle in its worktree and its kind has no `clear`, so its old \
                         context would stay; not assigned. Pass --keep-context to accept that, \
                         after `{} restart {name}` if it should start empty",
                        app::APP
                    )
                })?;
                AgentStep::Clear(how)
            }
        }
        Some(_) => AgentStep::Restart,
    };
    Ok(IssuePlan { prepared, step })
}

/// `None` when the agent is not running (no session, or its process exited); else, once it is
/// proven idle, `Some` of the folder it works in, if known.
fn agent_folder(ctx: &Ctx, name: &str) -> Result<Option<Option<PathBuf>>> {
    let s = row(ctx, name)?;
    if s.state == State::Stopped {
        return Ok(None);
    }
    kinds::require_idle_agent(ctx, name, "not assigned")?;
    Ok(Some(s.dir))
}

/// Carries out `plan` once a person said yes: the worktree, the branch, the brief file and the
/// record, then the agent's step, then the brief as its next turn with the label `#N <title>`.
/// Returns the brief's path and what tmux could tell of the paste. A failure after the record is written leaves the record and the
/// brief in place: running the same command again goes on from there (it makes the branch, or
/// resumes it), and the message names the brief.
pub fn run_issue(
    ctx: &Ctx,
    labels_path: &Path,
    state_dir: &Path,
    name: &str,
    plan: &IssuePlan,
) -> Result<(PathBuf, Paste)> {
    // The agent may have changed since the plan was read.
    let now = agent_folder(ctx, name)?;
    if now.is_none() != (plan.step == AgentStep::Start) {
        bail!("{name} started or stopped since the plan was made; nothing assigned, run it again");
    }
    let p = &plan.prepared;
    let brief = p.apply(state_dir, name)?;
    let handed = (|| {
        // Read before the stop: killing the session takes its options with it.
        let start = StartArgs {
            dir: Some(p.worktree.clone()),
            ..started_with(ctx, name)?
        };
        match &plan.step {
            AgentStep::Start => start_in(ctx, name, &start)?,
            AgentStep::Restart => {
                kinds::stop(ctx, name)?;
                start_in(ctx, name, &start)?;
            }
            AgentStep::Clear(Clear::Types(line)) => {
                free_screen(ctx, name)?;
                let before = ctx.tmux.capture(name, 60)?;
                act(ctx, Verb::Clear, name)?;
                settle_after(ctx, name, &before).with_context(|| format!("after {line}"))?;
            }
            AgentStep::Clear(Clear::NewSession) => {
                act(ctx, Verb::Clear, name)?;
                wait_until_idle(ctx, name, Some(&p.worktree))?;
            }
            AgentStep::KeepContext => {}
        }
        assign(ctx, labels_path, name, &brief, Some(&p.label))
    })();
    let paste = handed.with_context(|| {
        format!(
            "the worktree, branch and brief are ready; once {name} is idle, hand it over with: \
             {} assign {name} {}",
            app::APP,
            brief.display()
        )
    })?;
    Ok((brief, paste))
}

/// The model and effort `name` was started with, as its kind recorded them on the session, so a
/// start or restart in the worktree keeps them. A session whose pane exited still holds them;
/// with no session at all, the kind's defaults apply.
fn started_with(ctx: &Ctx, name: &str) -> Result<StartArgs> {
    if !ctx.tmux.has_session(name)? {
        return Ok(StartArgs::default());
    }
    Ok(StartArgs {
        dir: None,
        model: ctx.tmux.session_option(name, app::option!("model"))?,
        effort: ctx.tmux.session_option(name, app::option!("effort"))?,
    })
}

/// `<worktrees>/<workspace>` from `<worktrees>/<workspace>/<agent>`: one trust per repository.
/// `<worktrees>` itself would cover every workspace's repository, and their hooks, to come.
fn workspace_worktrees(worktree: &Path) -> &Path {
    worktree.parent().unwrap_or(worktree)
}

/// Starts the agent and waits for proof that it is idle.
fn start_in(ctx: &Ctx, name: &str, args: &StartArgs) -> Result<()> {
    if !kinds::start_if_missing(ctx, name, args)? {
        bail!("{name} was already running");
    }
    wait_until_idle(ctx, name, args.dir.as_deref())
}

/// Waits for proof that a fresh process in `dir` is idle. Stops at once on the folder trust
/// question, which would otherwise hold the agent until the timeout.
fn wait_until_idle(ctx: &Ctx, name: &str, dir: Option<&Path>) -> Result<()> {
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match kinds::require_idle_agent(ctx, name, "not assigned") {
            Ok(()) => return Ok(()),
            Err(_) if kinds::asks_for_trust(&ctx.tmux.capture(name, 60)?) => {
                let dir = dir.unwrap_or(Path::new("its folder"));
                bail!(
                    "{name} asks whether to trust {}, and pitwall never answers that: trust {} \
                     once (it covers this workspace's worktrees, no other repository), or answer \
                     in its pane with {} attach {name}",
                    dir.display(),
                    workspace_worktrees(dir).display(),
                    app::APP
                );
            }
            Err(e) if Instant::now() >= deadline => {
                return Err(e.context(format!(
                    "{name} started but did not show it is idle within {}s",
                    START_TIMEOUT.as_secs()
                )));
            }
            Err(_) => thread::sleep(START_POLL),
        }
    }
}

/// Refuses unless typing into the pane is safe: no copy mode (keys would move a cursor in the
/// scrollback), no shell, no question, and the agent's input box on screen, where its kind can tell
/// (`kinds::look`). The kind's full read comes first, since it may read a database for a while; the
/// last look is one capture, with nothing read after it.
fn free_screen(ctx: &Ctx, name: &str) -> Result<()> {
    let s = row(ctx, name)?;
    match &s.state {
        State::Waiting => {
            let asks = s.note.as_deref().unwrap_or("its state is waiting");
            bail!("{name} shows a question ({asks}); answer it first");
        }
        // A pasted brief hides an idle mark on screen, so an `unknown` read there says nothing.
        // The agent's own files do not change with it.
        State::Unknown(why) if s.source == Source::Files => {
            bail!("cannot tell what {name} is doing ({why})")
        }
        _ => {}
    }
    if last_look(ctx, name)? == Front::NoInputBox {
        bail!(
            "{name}'s input box is not on screen, so a dialog, a menu or an editor may be open; \
             look at its pane"
        );
    }
    Ok(())
}

/// Waits until the screen differs from `before` and then holds still for one poll.
fn settle_after(ctx: &Ctx, name: &str, before: &str) -> Result<()> {
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    let mut last: Option<String> = None;
    while Instant::now() < deadline {
        thread::sleep(SETTLE_POLL);
        let screen = ctx.tmux.capture(name, 60)?;
        if screen != before && last.as_deref() == Some(screen.as_str()) {
            return Ok(());
        }
        last = Some(screen);
    }
    bail!(
        "{name}'s screen did not show the paste and hold still within {}s",
        SETTLE_TIMEOUT.as_secs()
    )
}

/// The first control character other than newline and tab, with its 1-based line. ESC is the one
/// that matters most: `ESC[201~` would close the bracketed paste and turn the rest into keys.
fn control_char(text: &str) -> Option<(usize, char)> {
    text.split('\n').enumerate().find_map(|(i, line)| {
        line.chars()
            .find(|c| c.is_control() && *c != '\t')
            .map(|c| (i + 1, c))
    })
}

/// The brief's first line with text, without a Markdown heading's `#`s, cut short.
pub fn label_of(brief: &str) -> String {
    let first = brief
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    cut(first, LABEL_MAX_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(dead: bool) -> Pane {
        Pane {
            session: "E1".into(),
            pid: 1,
            dead,
            launching: false,
        }
    }

    #[test]
    fn lane_states() {
        let cases: &[(State, Option<Pane>, &str, Option<&str>)] = &[
            (State::Working, Some(pane(false)), "working", None),
            (State::Waiting, Some(pane(false)), "waiting", None),
            (State::Idle, Some(pane(false)), "idle", None),
            (State::Stopped, None, "stopped", None),
            (State::Stopped, Some(pane(true)), "dead", None),
            (
                State::Unknown("no session file".into()),
                Some(pane(false)),
                "unknown",
                Some("no session file"),
            ),
        ];
        for (state, pane, want, reason) in cases {
            let mut s = AgentState::stopped("E1", "claude");
            s.state = state.clone();
            let l = lane(None, pane.as_ref(), s);
            assert_eq!(
                (l.state, l.reason.as_deref()),
                (*want, *reason),
                "{state:?}"
            );
        }
    }

    #[test]
    fn lane_takes_the_label_not_the_first_prompt() {
        let mut s = AgentState::stopped("E1", "claude");
        s.on = Some("the first prompt".into());
        assert_eq!(lane(None, None, s.clone()).label, None);
        assert_eq!(lane(Some("#12"), None, s).label.as_deref(), Some("#12"));
    }

    #[test]
    fn control_characters_are_found_but_newlines_and_tabs_pass() {
        let cases = [
            ("plain\n\tindented\n", None),
            ("one\ntwo \x1b[201~\n", Some((2, '\x1b'))),
            ("bell\x07", Some((1, '\x07'))),
            ("crlf\r\n", Some((1, '\r'))),
            ("c1 \u{9b}201~", Some((1, '\u{9b}'))),
        ];
        for (text, want) in cases {
            assert_eq!(control_char(text), want, "{text:?}");
        }
    }

    #[test]
    fn a_label_is_the_briefs_first_line() {
        let long = "x".repeat(LABEL_MAX_CHARS + 5);
        let cases = [
            (
                "\n\n## Issue #12: fix the poll\n\nbody",
                "Issue #12: fix the poll".to_string(),
            ),
            ("plain first line\nsecond", "plain first line".to_string()),
            (long.as_str(), format!("{}…", "x".repeat(LABEL_MAX_CHARS))),
        ];
        for (brief, want) in cases {
            assert_eq!(label_of(brief), want, "{brief:?}");
        }
    }

    #[test]
    fn last_line_is_the_last_with_text() {
        let cases = [
            ("one", Some("one")),
            (
                "done.\n\nterminado #12 (PR #40)\n  \n",
                Some("terminado #12 (PR #40)"),
            ),
            ("  \n\n", None),
        ];
        for (text, want) in cases {
            assert_eq!(last_line(text).as_deref(), want, "{text:?}");
        }
    }
}
