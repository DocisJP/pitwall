//! Agent kinds. A kind is a row of plain functions in `KINDS`, looked up by the name the config
//! gives or by an agent's name prefix. An action a kind does not offer is `None`, which the CLI
//! and the panel show as not offered rather than fail on.

use std::cell::RefCell;
use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::app::APP;
use crate::config::Config;
use crate::labels::Labels;
use crate::state::{AgentState, Source, State};
use crate::tmux::{Pane, Tmux};

pub mod antigravity;
pub mod claude;
pub mod transcript;

/// What every kind function gets: the config, the tmux server, the labels and the read caches.
/// One `Ctx` lives in one thread.
pub struct Ctx {
    pub config: Config,
    pub tmux: Tmux,
    pub labels: Labels,
    pub claude_cache: RefCell<claude::Cache>,
}

impl Ctx {
    pub fn new(config: Config, tmux: Tmux, labels: Labels) -> Self {
        Self {
            config,
            tmux,
            labels,
            claude_cache: RefCell::default(),
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct StartArgs {
    pub dir: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

pub type Action = fn(&Ctx, &str) -> Result<()>;

pub struct Kind {
    pub name: &'static str,
    /// The name prefix, `None` when the config leaves the kind out.
    pub prefix: fn(&Config) -> Option<&str>,
    /// Never fails: what cannot be read becomes `State::Unknown` with the reason.
    pub read: fn(&Ctx, &str, Option<&Pane>) -> AgentState,
    pub start: fn(&Ctx, &str, &StartArgs) -> Result<()>,
    pub clear: Option<Action>,
    pub restart: Option<Action>,
    /// Whether a `Source::Screen` read gives `Idle` only when the kind's idle mark shows. When it
    /// does not, a screen read's `Idle` only says the busy mark is missing, which is no proof that
    /// the agent runs in the pane, so nothing is typed on it.
    pub screen_idle_is_proof: bool,
}

/// How far up from the bottom of a pane a question to the user is looked for. A dialog sits at the
/// bottom; text further up is conversation, which may quote a question without asking it.
pub const PROMPT_LINES: usize = 15;

/// The last `n` lines with text.
pub fn bottom(screen: &str, n: usize) -> Vec<&str> {
    let mut lines: Vec<&str> = screen
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(n)
        .collect();
    lines.reverse();
    lines
}

/// The first of `marks` shown in the last `PROMPT_LINES` lines of `screen`.
pub fn prompt_at_bottom<'a>(screen: &str, marks: &[&'a str]) -> Option<&'a str> {
    let lines = bottom(screen, PROMPT_LINES);
    marks
        .iter()
        .copied()
        .find(|m| lines.iter().any(|l| l.contains(m)))
}

/// Every question a configured kind may ask, whatever kind the agent is: refusing to type into a
/// pane over a question that is not its own costs nothing, typing into one may answer it.
pub fn prompt_marks(config: &Config) -> Vec<&str> {
    let mut marks: Vec<&str> = claude::PROMPT_MARKS.to_vec();
    if let Some(g) = &config.kind.antigravity {
        marks.extend(antigravity::prompt_marks(g));
    }
    marks
}

pub static KINDS: &[Kind] = &[claude::KIND, antigravity::KIND];

pub fn by_name(name: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.name == name)
}

/// The kind an agent name belongs to: a configured prefix followed by a number.
pub fn of_agent(config: &Config, agent: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| {
        (k.prefix)(config).is_some_and(|p| {
            agent
                .strip_prefix(p)
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
    })
}

pub fn require_kind(config: &Config, agent: &str) -> Result<&'static Kind> {
    match of_agent(config, agent) {
        Some(k) => Ok(k),
        None => {
            let prefixes: Vec<String> = KINDS
                .iter()
                .filter_map(|k| (k.prefix)(config).map(|p| format!("{p}1 ({})", k.name)))
                .collect();
            bail!(
                "{agent:?} is not an agent name; names look like {}",
                prefixes.join(", ")
            )
        }
    }
}

/// Runs the action a kind offers, by name: `run_action(ctx, "E1", |k| k.clear, "clear")`.
pub fn run_action(
    ctx: &Ctx,
    name: &str,
    pick: fn(&Kind) -> Option<Action>,
    what: &str,
) -> Result<()> {
    let kind = require_kind(&ctx.config, name)?;
    match pick(kind) {
        Some(f) => f(ctx, name),
        None => bail!("{what} is not offered for {} agents", kind.name),
    }
}

/// Ends an agent's tmux session.
pub fn stop(ctx: &Ctx, name: &str) -> Result<()> {
    require_kind(&ctx.config, name)?;
    if !ctx.tmux.has_session(name)? {
        bail!("{name} is not running");
    }
    ctx.tmux.kill_session(name)
}

pub fn require_running(ctx: &Ctx, name: &str) -> Result<()> {
    if !ctx.tmux.has_session(name)? {
        bail!("{name} is not running. Start it with: {APP} start {name}");
    }
    Ok(())
}

/// Programs a pane may run that are shells, by the name tmux gives in `#{pane_current_command}`.
const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ash", "ksh", "mksh", "oksh", "pdksh", "loksh", "yash",
    "csh", "tcsh", "nu", "elvish", "xonsh", "pwsh", "rc", "es",
];

/// The shell `command` names, if it is one. A login shell shows as `-zsh`, and some systems give
/// a path.
pub fn shell_of(command: &str) -> Option<&'static str> {
    let command = command.trim().trim_start_matches('-');
    let base = command.rsplit('/').next().unwrap_or(command);
    SHELLS.iter().copied().find(|s| *s == base)
}

/// Refuses when `name`'s pane runs a shell in the foreground: a pane named like an agent can run
/// one (a wrapper command, a session made by hand, an agent that exited to its shell), and text
/// typed there would run as commands. `not_done` ends the message, as in `not assigned`.
pub fn require_not_shell(ctx: &Ctx, name: &str, not_done: &str) -> Result<()> {
    let command = ctx.tmux.pane_format(name, "#{pane_current_command}")?;
    if let Some(shell) = shell_of(&command) {
        bail!(
            "{name}'s pane runs the shell {shell}, not the agent, and text typed there would run \
             as commands; {not_done}"
        );
    }
    Ok(())
}

/// Refuses unless there is positive proof that `name`'s pane runs its agent and that the agent is
/// idle: the pane is not a shell, and the state is `Idle` from the agent's own session file or
/// from the kind's idle mark on screen. The mere absence of a busy mark proves neither.
/// `not_done` ends each refusal, as in `not cleared`.
pub fn require_idle_agent(ctx: &Ctx, name: &str, not_done: &str) -> Result<()> {
    let kind = require_kind(&ctx.config, name)?;
    require_running(ctx, name)?;
    require_not_shell(ctx, name, not_done)?;
    let pane = ctx
        .tmux
        .list_panes()?
        .into_iter()
        .find(|p| p.session == name);
    let s = (kind.read)(ctx, name, pane.as_ref());
    match s.state {
        State::Idle if s.source == Source::Files || kind.screen_idle_is_proof => Ok(()),
        State::Idle => bail!(
            "{name} has no busy mark on screen, but that does not prove the agent runs in its \
             pane ({}); {not_done}",
            s.note
                .as_deref()
                .unwrap_or("its state was read from the screen")
        ),
        State::Working => bail!("{name} is mid turn, {not_done}. Wait for its handoff"),
        State::Waiting => bail!("{name} waits for an approval, {not_done}. Answer it first"),
        State::Stopped => bail!("{name} is not running. Start it with: {APP} restart {name}"),
        State::Unknown(why) => bail!("cannot tell whether {name} is idle ({why}), {not_done}"),
    }
}

/// Types `/clear` into an idle agent, under the same proof `require_idle_agent` asks for, since
/// typing into a turn in progress would queue a clear the agent never asked for, and typing into
/// a shell would run it.
pub fn clear_if_idle(ctx: &Ctx, name: &str) -> Result<()> {
    require_idle_agent(ctx, name, "not cleared")?;
    ctx.tmux.type_line(name, "/clear")
}

/// Starts an agent unless it is already running. `Ok(false)` says it already ran. A session
/// whose panes are all dead (`remain-on-exit`) counts as stopped and is replaced with a fresh
/// start after basic argument validation. Either way the server then runs, and is tagged as the
/// workspace's (`workspace::check_server`).
pub fn start_if_missing(ctx: &Ctx, name: &str, args: &StartArgs) -> Result<bool> {
    let started = start_unless_running(ctx, name, args)?;
    crate::workspace::tag_server(&ctx.tmux)?;
    Ok(started)
}

fn start_unless_running(ctx: &Ctx, name: &str, args: &StartArgs) -> Result<bool> {
    let kind = require_kind(&ctx.config, name)?;
    if ctx.tmux.has_session(name)? {
        let panes = ctx.tmux.list_panes()?;
        let session_panes: Vec<&Pane> = panes.iter().filter(|p| p.session == name).collect();
        if !session_panes.is_empty() {
            if session_panes.iter().all(|p| p.dead) {
                if let Some(dir) = &args.dir
                    && !dir.is_dir()
                {
                    bail!("{} is not a folder", dir.display());
                }
                if let Err(e) = ctx.tmux.kill_session(name)
                    && !format!("{e:#}").contains("can't find session")
                {
                    return Err(e);
                }
            } else {
                return Ok(false);
            }
        }
    }
    (kind.start)(ctx, name, args)?;
    Ok(true)
}

/// The number after the prefix, for sorting E2 before E10.
fn number(config: &Config, agent: &str) -> u64 {
    of_agent(config, agent)
        .and_then(|k| (k.prefix)(config))
        .and_then(|p| agent[p.len()..].parse().ok())
        .unwrap_or(u64::MAX)
}

/// The agents to show: every tmux session with an agent name and every name with a label, or
/// only the names asked for; in kind order then by number.
pub fn agent_names(ctx: &Ctx, panes: &[Pane], asked: &[String]) -> Result<Vec<String>> {
    for name in asked {
        require_kind(&ctx.config, name)?;
    }
    let mut names: Vec<String> = if asked.is_empty() {
        panes
            .iter()
            .map(|p| p.session.clone())
            .chain(ctx.labels.names().map(str::to_string))
            .filter(|n| of_agent(&ctx.config, n).is_some())
            .collect()
    } else {
        asked.to_vec()
    };
    let kind_index = |n: &str| {
        of_agent(&ctx.config, n)
            .and_then(|k| KINDS.iter().position(|x| std::ptr::eq(x, k)))
            .unwrap_or(usize::MAX)
    };
    names.sort_by_key(|n| (kind_index(n), number(&ctx.config, n), n.clone()));
    names.dedup();
    Ok(names)
}

/// Reads every agent in `names` from one `list-panes` result.
pub fn read_all(ctx: &Ctx, panes: &[Pane], names: &[String]) -> Vec<AgentState> {
    names
        .iter()
        .filter_map(|name| {
            let kind = of_agent(&ctx.config, name)?;
            let pane = panes.iter().find(|p| &p.session == name);
            Some((kind.read)(ctx, name, pane))
        })
        .collect()
}

/// `E1`, `E2`, … `E<count>` for a kind.
pub fn numbered(config: &Config, kind: &Kind, count: u32) -> Result<Vec<String>> {
    let Some(prefix) = (kind.prefix)(config) else {
        bail!("kind {} is not in the config", kind.name);
    };
    Ok((1..=count).map(|i| format!("{prefix}{i}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn config() -> Config {
        let text = r#"
[kind.claude]
prefix = "E"
dir = "/home/test"
config_dir = "/home/test/.claude"
command = "claude -n {name}"
busy_mark = "esc to interrupt"

[kind.antigravity]
prefix = "G"
dir = "/home/test"
"#;
        Config::from_toml(text, Path::new("/home/test")).unwrap()
    }

    #[test]
    fn names_map_to_kinds() {
        let c = config();
        assert_eq!(of_agent(&c, "E1").map(|k| k.name), Some("claude"));
        assert_eq!(of_agent(&c, "E12").map(|k| k.name), Some("claude"));
        assert_eq!(of_agent(&c, "G3").map(|k| k.name), Some("antigravity"));
        assert!(of_agent(&c, "E").is_none());
        assert!(of_agent(&c, "E1a").is_none());
        assert!(of_agent(&c, "engineers-view").is_none());
        assert!(of_agent(&c, "X1").is_none());
    }

    #[test]
    fn a_bad_name_says_what_names_look_like() {
        let Err(err) = require_kind(&config(), "Q3") else {
            panic!("Q3 is not a name")
        };
        let err = err.to_string();
        assert!(err.contains("E1 (claude)"), "{err}");
    }

    #[test]
    fn numbered_names() {
        let c = config();
        assert_eq!(
            numbered(&c, by_name("claude").unwrap(), 3).unwrap(),
            ["E1", "E2", "E3"]
        );
    }

    #[test]
    fn a_prompt_counts_only_at_the_bottom() {
        let marks = ["Run this command?"];
        let filler = "conversation line\n".repeat(PROMPT_LINES);
        let cases = [
            (
                "the dialog\nRun this command?\n  ls\n> 1. Yes\n\n\n",
                Some("Run this command?"),
            ),
            (
                &format!("quoted: Run this command?\n{filler}") as &str,
                None,
            ),
            ("? for shortcuts\n", None),
        ];
        for (screen, want) in cases {
            assert_eq!(prompt_at_bottom(screen, &marks), want, "{screen:?}");
        }
    }

    #[test]
    fn shells_are_named_and_agents_are_not() {
        let cases = [
            ("zsh", Some("zsh")),
            ("-zsh", Some("zsh")),
            ("/bin/bash", Some("bash")),
            ("sh\n", Some("sh")),
            ("fish", Some("fish")),
            ("claude", None),
            ("node", None),
            ("agy", None),
            ("cat", None),
            ("zshx", None),
            ("", None),
        ];
        for (command, want) in cases {
            assert_eq!(shell_of(command), want, "{command:?}");
        }
    }

    #[test]
    fn number_sorts_numerically() {
        let c = config();
        let mut names = vec!["E10".to_string(), "E2".into(), "E1".into()];
        names.sort_by_key(|n| number(&c, n));
        assert_eq!(names, ["E1", "E2", "E10"]);
    }
}
