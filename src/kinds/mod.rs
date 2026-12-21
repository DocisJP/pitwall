//! Agent kinds. A kind is a row of plain functions in `KINDS`, looked up by the name the config
//! gives or by an agent's name prefix. An action a kind does not offer is `None`, which the CLI
//! and the panel show as not offered rather than fail on.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};

use crate::app::APP;
use crate::config::Config;
use crate::labels::Labels;
use crate::launch::{Launcher, SecretEnv};
use crate::state::{AgentState, Source, State};
use crate::tmux::{Pane, Tmux};

pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod generic;
pub mod opencode;
pub mod sqlite;
pub mod transcript;

/// What every kind function gets: the config, the tmux server, the labels and the read caches.
/// One `Ctx` lives in one thread.
pub struct Ctx {
    pub config: Config,
    pub tmux: Tmux,
    pub labels: Labels,
    pub claude_cache: RefCell<claude::Cache>,
    pub codex_cache: RefCell<codex::rollout::Cache>,
    /// Where `config` was read from: see `with_current_config`.
    config_file: Option<PathBuf>,
}

impl Ctx {
    /// From here on, `tmux` starts the agents that have a `secret_env` through the launcher.
    pub fn new(mut config: Config, tmux: Tmux, labels: Labels) -> Self {
        let launcher = Launcher::new(&mut config, None);
        Self {
            config,
            tmux: tmux.launching_with(launcher),
            labels,
            claude_cache: RefCell::default(),
            codex_cache: RefCell::default(),
            config_file: None,
        }
    }

    /// `config` came from this file, which every start reads again, and the launcher too.
    #[must_use]
    pub fn read_from(mut self, config_file: &Path) -> Self {
        let launcher = Launcher::new(&mut self.config, Some(config_file));
        self.tmux = self.tmux.launching_with(launcher);
        self.config_file = Some(config_file.to_owned());
        self
    }

    /// Runs `act` on the config as its file has it now. A panel may be open since before a
    /// `secret_env` was added, or a key moved there from `env`, and an agent started on the old
    /// config would run with no key, or show it to tmux. A file that cannot be used stops `act`.
    fn with_current_config<T>(&self, act: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        let Some(file) = &self.config_file else {
            return act(self);
        };
        let config = Config::load_from(file).context("nothing was started or changed")?;
        act(&Self::new(config, self.tmux.clone(), self.labels.clone()).read_from(file))
    }
}

#[derive(Debug, Default, Clone)]
pub struct StartArgs {
    pub dir: Option<PathBuf>,
    pub model: Option<String>,
    pub effort: Option<String>,
}

pub type Action = fn(&Ctx, &str) -> Result<()>;

/// One config table that offers a kind.
pub struct Table<'a> {
    /// What the agents' rows show as their kind.
    pub name: String,
    pub prefix: &'a str,
    /// How `clear` empties the context, `None` when it is not offered. What the CLI and the panel
    /// say about a clear comes from here.
    pub clear: Option<Clear>,
    /// Whether the panel's new-agents form asks for a model.
    pub model_in_form: bool,
}

/// How a kind gives an agent an empty context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Clear {
    /// Types this line into the agent, which goes on running.
    Types(String),
    /// Ends the process and starts one on a new session.
    NewSession,
}

impl Clear {
    /// What it will do, before a yes.
    pub fn plan(&self) -> String {
        match self {
            Self::Types(line) => format!("types {line}"),
            Self::NewSession => "restarts on a new session".into(),
        }
    }

    /// What it did.
    pub fn done(&self) -> String {
        match self {
            Self::Types(line) => format!("{line} typed"),
            Self::NewSession => "restarted on a new session".into(),
        }
    }
}

/// All the rest of the code knows about a kind. Every field is required, so a new kind cannot
/// leave one out without a word.
pub struct Kind {
    pub name: &'static str,
    /// The config's tables for this kind: none when it leaves the kind out, several only for a
    /// kind with named tables.
    pub tables: fn(&Config) -> Vec<Table<'_>>,
    /// Every table's `env`, which may hold secrets: `workspace show` masks what this returns.
    pub envs: fn(&mut Config) -> Vec<&mut BTreeMap<String, String>>,
    /// Every table's `secret_env`, in the order of `tables`: the commands that print its agents'
    /// keys. `Tmux::new_session` and `Tmux::respawn` put the launcher in front of those agents'
    /// commands, so a kind has nothing else to do. One that needs a pane before it has a command
    /// opens it with `Tmux::hold_session`, or empties a running one with `Tmux::hold_pane`.
    pub secret_envs: fn(&mut Config) -> Vec<&mut SecretEnv>,
    /// Every table's folders, where a leading `~` is the home folder.
    pub folders: fn(&mut Config) -> Vec<&mut PathBuf>,
    /// The keys of those folders in the config file; `*.dir` is `dir` in each named table.
    pub folder_keys: &'static [&'static str],
    /// Checks the kind's own keys; the prefixes are checked for all kinds together.
    pub validate: fn(&Config) -> Result<()>,
    /// Appended to the config a new workspace gets: the kind's table, commented out. Empty for a
    /// kind the built-in config already has.
    pub template: &'static str,
    /// `--model` and `--effort` in `--help`, `None` when the kind has no such flag.
    pub model_help: Option<&'static str>,
    pub effort_help: Option<&'static str>,
    /// The questions the kind may ask on screen. They are looked for in every agent's pane.
    pub prompt_marks: fn(&Config) -> Vec<&str>,
    /// The folder trust question that ends the wait for a fresh start. pitwall never answers it:
    /// trusting a folder lets its files run code.
    pub trust_question: Option<&'static str>,
    /// Never fails: what cannot be read becomes `State::Unknown` with the reason. Called only
    /// through [`read_agent`].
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

/// Every question a kind may ask, whatever kind the agent is: refusing to type into a pane over
/// a question that is not its own costs nothing, typing into one may answer it.
pub fn prompt_marks(config: &Config) -> Vec<&str> {
    KINDS
        .iter()
        .flat_map(|k| (k.prompt_marks)(config))
        .collect()
}

/// Whether `screen` shows a folder trust question, of any kind for the same reason.
pub fn asks_for_trust(screen: &str) -> bool {
    KINDS
        .iter()
        .filter_map(|k| k.trust_question)
        .any(|q| screen.contains(q))
}

pub static KINDS: &[Kind] = &[
    claude::KIND,
    antigravity::KIND,
    codex::KIND,
    generic::KIND,
    opencode::KIND,
];

pub fn by_name(name: &str) -> Option<&'static Kind> {
    KINDS.iter().find(|k| k.name == name)
}

/// The kinds' names for `--help`: `` `a`, `b` or `c` ``.
pub fn names_help() -> String {
    let name = |k: &Kind| match k.name {
        n if n == generic::KIND.name => format!("`{n}.<name>`"),
        n => format!("`{n}`"),
    };
    let names: Vec<String> = KINDS.iter().map(name).collect();
    match names.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} or {last}", rest.join(", ")),
        _ => names.concat(),
    }
}

/// `--model` in `--help`. Last kind first, the order it has always been written in.
pub fn model_help() -> String {
    let kinds: Vec<&str> = KINDS.iter().rev().filter_map(|k| k.model_help).collect();
    format!("The model: {}. Default: the config's", kinds.join(", "))
}

/// `--effort` in `--help`.
pub fn effort_help() -> String {
    let kinds: Vec<&str> = KINDS.iter().filter_map(|k| k.effort_help).collect();
    format!("{}. Default: the config's", kinds.join(". "))
}

/// Every table in the config, in `KINDS` order.
fn all_tables(config: &Config) -> impl Iterator<Item = (&'static Kind, Table<'_>)> {
    KINDS
        .iter()
        .flat_map(move |k| (k.tables)(config).into_iter().map(move |t| (k, t)))
}

/// The digits after `prefix`, when `agent` is that prefix and a number.
pub(crate) fn number_after<'a>(prefix: &str, agent: &'a str) -> Option<&'a str> {
    agent
        .strip_prefix(prefix)
        .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn table_of<'a>(config: &'a Config, agent: &str) -> Option<(&'static Kind, Table<'a>)> {
    all_tables(config).find(|(_, t)| number_after(t.prefix, agent).is_some())
}

/// The kind an agent name belongs to.
pub fn of_agent(config: &Config, agent: &str) -> Option<&'static Kind> {
    table_of(config, agent).map(|(k, _)| k)
}

/// How `agent` is cleared, `None` when its kind's table offers no clear.
pub fn clear_of(config: &Config, agent: &str) -> Option<Clear> {
    table_of(config, agent).and_then(|(_, t)| t.clear)
}

pub fn require_kind(config: &Config, agent: &str) -> Result<&'static Kind> {
    match of_agent(config, agent) {
        Some(k) => Ok(k),
        None => {
            let prefixes: Vec<String> = all_tables(config)
                .map(|(_, t)| format!("{}1 ({})", t.prefix, t.name))
                .collect();
            bail!(
                "{agent:?} is not an agent name; names look like {}",
                prefixes.join(", ")
            )
        }
    }
}

/// Runs the action a kind offers, by name: `run_action(ctx, "E1", |k| k.clear, "clear")`. A
/// restart goes through here, and a clear may be one, so it takes the current config.
pub fn run_action(
    ctx: &Ctx,
    name: &str,
    pick: fn(&Kind) -> Option<Action>,
    what: &str,
) -> Result<()> {
    ctx.with_current_config(|ctx| {
        let kind = require_kind(&ctx.config, name)?;
        match pick(kind) {
            Some(f) => f(ctx, name),
            None => bail!("{what} is not offered for {} agents", kind.name),
        }
    })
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

/// Refuses when `name`'s pane runs a shell at its prompt: a pane named like an agent can run
/// one (a wrapper command, a session made by hand, an agent that exited to its shell), and text
/// typed there would run as commands. `not_done` ends the message, as in `not assigned`.
///
/// The program's name alone does not decide: where tmux's default shell is dash, the pane of a
/// running agent shows `sh` as its command. What decides is the pane's foreground process group
/// (the one the terminal sends typed text to): it must hold a process that is not a shell. A shell
/// at its prompt is alone in it, and a job it runs in the background is in another group. Whether
/// the foreground process is the agent is for `require_idle_agent`'s proof. Anything that cannot
/// be read is a refusal.
///
/// Later: the group is read once, and the screen is checked again before Enter but not the group.
/// Later: any non-shell process in the group counts, not only the agent's own program (the kind's
/// command, or the pid it recorded); `require_idle_agent`'s proof is what ties it to the agent.
pub fn require_not_shell(ctx: &Ctx, name: &str, not_done: &str) -> Result<()> {
    let command = ctx.tmux.pane_format(name, "#{pane_current_command}")?;
    let Some(shell) = shell_of(&command) else {
        return Ok(());
    };
    let tty = ctx.tmux.pane_format(name, "#{pane_tty}")?;
    if foreground_has_non_shell(&tty).unwrap_or(false) {
        return Ok(());
    }
    bail!(
        "{name}'s pane runs the shell {shell}, not the agent, and text typed there would run \
         as commands; {not_done}"
    );
}

/// Whether the foreground process group of the terminal `tty` (`/dev/...`, as tmux names it) holds
/// a process that is not a shell.
fn foreground_has_non_shell(tty: &str) -> Result<bool> {
    let device = tty.strip_prefix("/dev/").unwrap_or_default();
    if device.is_empty()
        || device.starts_with('-')
        || !device
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '_' | '-'))
    {
        bail!("unexpected pane tty {tty:?}");
    }
    let out = Command::new("ps")
        .args(["-t", device, "-o", "pid=,pgid=,tpgid=,stat=,comm="])
        .output()
        .context("running ps")?;
    if !out.status.success() {
        bail!("ps failed");
    }
    Ok(foreground_has_non_shell_in(&String::from_utf8_lossy(
        &out.stdout,
    )))
}

/// `table` has `pid pgid tpgid stat command` lines, as `ps -o pid=,pgid=,tpgid=,stat=,comm=` prints
/// them. A zombie (`stat` starting with `Z`) holds nothing and is skipped: some systems name it
/// `sh <defunct>`, which is no shell's name.
fn foreground_has_non_shell_in(table: &str) -> bool {
    table.lines().any(|line| {
        let mut f = line.split_whitespace();
        let (Some(_), Some(pgid), Some(tpgid), Some(stat)) =
            (f.next(), f.next(), f.next(), f.next())
        else {
            return false;
        };
        if stat.starts_with('Z') {
            return false;
        }
        let command = f.collect::<Vec<_>>().join(" ");
        pgid == tpgid && tpgid != "-1" && !command.is_empty() && shell_of(&command).is_none()
    })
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
    let s = read_agent(ctx, kind, name, pane.as_ref());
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

/// Types `command`, which clears the context, into an idle agent, under the same proof
/// `require_idle_agent` asks for, since typing into a turn in progress would queue a clear the
/// agent never asked for, and typing into a shell would run it.
pub fn clear_if_idle(ctx: &Ctx, name: &str, command: &str) -> Result<()> {
    require_idle_agent(ctx, name, "not cleared")?;
    ctx.tmux.type_line(name, command)
}

/// Starts an agent unless it is already running. `Ok(false)` says it already ran. A session
/// whose panes are all dead (`remain-on-exit`) counts as stopped and is replaced with a fresh
/// start after basic argument validation. Either way the server then runs, and is tagged as the
/// workspace's (`workspace::check_server`). Every start goes through here, on the current config.
pub fn start_if_missing(ctx: &Ctx, name: &str, args: &StartArgs) -> Result<bool> {
    let started = ctx.with_current_config(|ctx| start_unless_running(ctx, name, args))?;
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

/// Where an agent goes in the panel: by table, then by number, so E2 comes before E10.
fn position(config: &Config, agent: &str) -> (usize, u64) {
    all_tables(config)
        .enumerate()
        .find_map(|(i, (_, t))| {
            let number = number_after(t.prefix, agent)?;
            Some((i, number.parse().unwrap_or(u64::MAX)))
        })
        .unwrap_or((usize::MAX, u64::MAX))
}

/// The agents to show: every tmux session with an agent name and every name with a label, or
/// only the names asked for; in the order of the kinds' tables, then by number.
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
    names.sort_by_key(|n| (position(&ctx.config, n), n.clone()));
    names.dedup();
    Ok(names)
}

/// Reads one agent. While the launcher gets its key the agent does not run yet, whatever its
/// kind makes of the screen, which may show a password prompt.
fn read_agent(ctx: &Ctx, kind: &Kind, name: &str, pane: Option<&Pane>) -> AgentState {
    let mut s = (kind.read)(ctx, name, pane);
    if pane.is_some_and(|p| p.launching) {
        s.state = State::Unknown(
            "not started yet: getting its key from secret_env, which may ask for a password in \
             its pane"
                .into(),
        );
        s.note = None;
    }
    s
}

/// Reads every agent in `names` from one `list-panes` result.
pub fn read_all(ctx: &Ctx, panes: &[Pane], names: &[String]) -> Vec<AgentState> {
    names
        .iter()
        .filter_map(|name| {
            let kind = of_agent(&ctx.config, name)?;
            let pane = panes.iter().find(|p| &p.session == name);
            Some(read_agent(ctx, kind, name, pane))
        })
        .collect()
}

/// `E1`, `E2`, … `E<count>` for a kind, by its table's name: `claude`, `generic.aider`.
pub fn numbered(config: &Config, kind: &str, count: u32) -> Result<Vec<String>> {
    let Some((_, table)) = all_tables(config).find(|(_, t)| t.name == kind) else {
        let names: Vec<String> = all_tables(config).map(|(_, t)| t.name).collect();
        bail!(
            "kind {kind:?} is not in the config, which has: {}",
            names.join(", ")
        );
    };
    Ok((1..=count)
        .map(|i| format!("{}{i}", table.prefix))
        .collect())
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
        assert_eq!(numbered(&c, "claude", 3).unwrap(), ["E1", "E2", "E3"]);
    }

    #[test]
    fn named_tables_are_kinds_of_their_own() {
        let mut c = config();
        let repl = |prefix: &str, rest: &str| {
            toml::from_str(&format!(
                "prefix = \"{prefix}\"\ndir = \"/w\"\ncommand = \"repl\"\n{rest}"
            ))
            .unwrap()
        };
        c.kind.generic = BTreeMap::from([
            ("one".into(), repl("R", "clear = \"/reset\"\n")),
            ("two".into(), repl("S", "")),
        ]);
        assert_eq!(numbered(&c, "generic.two", 2).unwrap(), ["S1", "S2"]);
        let e = numbered(&c, "generic", 1).unwrap_err().to_string();
        assert!(e.contains("antigravity, generic.one, generic.two"), "{e}");
        assert_eq!(clear_of(&c, "R1"), Some(Clear::Types("/reset".into())));
        assert_eq!(clear_of(&c, "S1"), None);
        assert_eq!(clear_of(&c, "E1"), Some(Clear::Types("/clear".into())));
        let mut names = ["S1", "R10", "E3", "R2"];
        names.sort_by_key(|n| position(&c, n));
        assert_eq!(names, ["E3", "R2", "R10", "S1"]);
    }

    #[test]
    fn a_clear_says_what_it_does() {
        let types = Clear::Types("/reset".into());
        assert_eq!(
            (types.plan(), types.done()),
            ("types /reset".into(), "/reset typed".into())
        );
        for text in [Clear::NewSession.plan(), Clear::NewSession.done()] {
            assert!(
                text.contains("new session") && !text.contains("typ"),
                "{text}"
            );
        }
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
    fn a_shell_is_at_its_prompt_unless_a_program_holds_the_foreground() {
        // `pid pgid tpgid stat command`
        let prompt = " 10 10 10 Ss -zsh\n 20 20 10 S sleep\n";
        assert!(!foreground_has_non_shell_in(prompt), "a background job");
        let under_dash = " 10 10 10 Ss sh\n 11 10 10 S cat\n";
        assert!(foreground_has_non_shell_in(under_dash));
        let job_in_front = " 10 10 30 Ss /bin/bash\n 30 30 30 S+ /usr/bin/vim\n";
        assert!(foreground_has_non_shell_in(job_in_front));
        for none in [
            "",
            "garbage\n",
            " 10 10 -1 S cat\n",
            " 10 10 10 S\n",
            " 10 11 10 S cat\n",
        ] {
            assert!(!foreground_has_non_shell_in(none), "{none:?}");
        }
    }

    #[test]
    fn a_zombie_in_the_foreground_group_holds_nothing() {
        let shell_and_dead_shell = " 10 10 10 Ss sh\n 11 10 10 Z sh <defunct>\n";
        assert!(!foreground_has_non_shell_in(shell_and_dead_shell));
        let dead_program = " 10 10 10 Ss -zsh\n 11 10 10 Z+ cat\n";
        assert!(!foreground_has_non_shell_in(dead_program));
        let one_alive = " 10 10 10 Ss sh\n 11 10 10 Z cat\n 12 10 10 S cat\n";
        assert!(foreground_has_non_shell_in(one_alive));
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
        names.sort_by_key(|n| position(&c, n));
        assert_eq!(names, ["E1", "E2", "E10"]);
    }
}
