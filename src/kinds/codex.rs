//! OpenAI Codex CLI agents (`codex`), one tmux session each.
//!
//! The state is read from the terminal title: with `tui.terminal_title` set as in
//! [`TITLE_SETTING`], Codex names what it does and its thread there, in a fixed form. The title is
//! a string any program in the pane can set, so it counts only when it has that whole form, and it
//! is never shown. `Ready` alone proves no idle agent, since Codex says it under menus and dialogs
//! too: its empty input box must be on screen ([`Look`]). The thread's start in the title names the rollout file, where the last message, the
//! model and the tokens are ([`rollout`]). These are codex 0.179.0 internals, so every form read
//! here is pinned by a test.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::look::{Front, Look};
use super::{Clear, Ctx, Kind, StartArgs, Table};
use crate::app::{self, APP};
use crate::config::Config;
use crate::launch::SecretEnv;
use crate::state::{AgentState, Source, State};
use crate::tmux::Pane;

pub mod rollout;

pub const KIND: Kind = Kind {
    name: "codex",
    tables,
    envs: |c| c.kind.codex.iter_mut().map(|k| &mut k.env).collect(),
    secret_envs: |c| c.kind.codex.iter_mut().map(|k| &mut k.secret_env).collect(),
    folders: |c| match &mut c.kind.codex {
        Some(k) => vec![&mut k.dir, &mut k.home],
        None => Vec::new(),
    },
    folder_keys: &["dir", "home"],
    validate: |c| c.kind.codex.as_ref().map_or(Ok(()), CodexConfig::validate),
    template: TEMPLATE,
    model_help: Some("a Codex model for codex when its command has `{model}`"),
    effort_help: Some(
        "A codex agent's `model_reasoning_effort` when its command has `{effort}`, in the words \
         its model takes",
    ),
    prompt_marks: |c| {
        let marks = c.kind.codex.iter().flat_map(|_| PROMPT_MARKS);
        marks.copied().collect()
    },
    trust_question: Some(TRUST_QUESTION),
    read,
    start,
    clear: Some(clear),
    restart: Some(restart),
    // Idle comes only from the title together with the empty input box.
    screen_idle_is_proof: true,
    front: |_, look| front(look),
};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexConfig {
    pub prefix: String,
    /// Where an agent starts unless `--dir` says otherwise.
    pub dir: PathBuf,
    /// Codex's own folder, always passed as `CODEX_HOME`: the tmux server may hold another one, and
    /// the rollouts would then be looked for where Codex does not write them.
    #[serde(default = "default_home")]
    pub home: PathBuf,
    /// `{model}` and `{effort}`, when present, are replaced by `--model`/`--effort`, else
    /// `model`/`effort`. pitwall runs it as written and never adds a flag.
    #[serde(default = "default_command")]
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Keys, each as the command that prints it: see `crate::launch`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_env: SecretEnv,
}

/// The config key that makes Codex say its state in the title.
const TITLE_KEY: &str = "tui.terminal_title";
/// The value pitwall reads. `thread-name` stays out: a model writes it.
const TITLE_SETTING: &str = r#"tui.terminal_title=["activity","run-state","thread-id","model"]"#;

const HOME_ENV: &str = "CODEX_HOME";

/// Without it Codex may start a background server that outlives `stop`.
const NO_DAEMON: &str = "--no-daemon";

fn default_command() -> String {
    format!(
        "codex {NO_DAEMON} -m {{model}} -c model_reasoning_effort={{effort}} -c '{TITLE_SETTING}'"
    )
}

fn default_home() -> PathBuf {
    PathBuf::from("~/.codex")
}

/// The codex kind is opt-in, so the template only shows it, commented out.
const TEMPLATE: &str = r#"
# Codex CLI agents (`codex`): uncomment to offer them.
# [kind.codex]
# prefix = "C"
# dir = "/path/to/project"
# model = "gpt-6.1-sol"
# effort = "high"
# The command below is the default. pitwall reads the state from the title it sets.
# command = '''codex --no-daemon -m {model} -c model_reasoning_effort={effort} -c 'tui.terminal_title=["activity","run-state","thread-id","model"]' '''
"#;

/// Kept on the tmux session, so a restart finds them.
const DIR_OPTION: &str = app::option!("dir");
const MODEL_OPTION: &str = app::option!("model");
const EFFORT_OPTION: &str = app::option!("effort");

/// Asked in a repository Codex has not worked in yet.
const TRUST_QUESTION: &str = "Trust this folder?";
/// What Codex's questions and menus show.
const PROMPT_MARKS: &[&str] = &[
    TRUST_QUESTION,
    "Would you like to run the following command?",
    "Press enter to confirm or esc to cancel",
    "enter continue · esc",
    "enter select · esc",
];

/// Codex takes keys that come in one burst for a paste, where Enter is a new line. This is longer
/// than the burst (50 ms was enough) and still not noticed.
const BEFORE_ENTER: Duration = Duration::from_millis(250);

/// How many times, `BEFORE_ENTER` apart, the typed text is looked for before giving up.
const TYPED_LOOKS: usize = 8;

/// Starts a new thread.
const CLEAR: &str = "/clear";

/// What Codex's input box shows while it is empty.
const PLACEHOLDER: &str = "Ask Codex to do anything";
/// The least of it that still tells, in a narrow pane: `Ask Codex`.
const PLACEHOLDER_MIN: usize = 9;
/// The column where the input starts, after `› `.
const INPUT_X: usize = 2;
/// What the footer offers while Codex writes its answer.
const INTERRUPT: &str = "esc to interrupt";
/// Heads the messages that wait for the turn to end.
const QUEUE: &str = "• Queued follow-up";

/// How much of the thread id the title shows, before `...`.
const THREAD_PREFIX: usize = 29;

fn tables(config: &Config) -> Vec<Table<'_>> {
    let table = config.kind.codex.iter().map(|c| Table {
        name: KIND.name.into(),
        prefix: &c.prefix,
        clear: Some(Clear::Types(CLEAR.into())),
        model_in_form: c.has("model"),
    });
    table.collect()
}

fn kind_config(ctx: &Ctx) -> Result<&CodexConfig> {
    ctx.config
        .kind
        .codex
        .as_ref()
        .context("kind.codex is not in the config")
}

/// A model id that is safe unquoted in a shell command and cannot read as a flag.
fn is_model(model: &str) -> bool {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"-._:/".contains(&b);
    !model.is_empty() && !model.starts_with('-') && model.bytes().all(safe)
}

fn check(key: &str, value: &str) -> Result<()> {
    if key == "model" && !is_model(value) {
        bail!("model {value:?} may hold only letters, digits and - . _ : / and not start with -");
    }
    // Which words a model takes is Codex's to say.
    if key == "effort" && (value.is_empty() || !value.bytes().all(|b| b.is_ascii_lowercase())) {
        bail!("effort {value:?} may hold only lower case letters");
    }
    Ok(())
}

impl CodexConfig {
    fn has(&self, key: &str) -> bool {
        self.command.contains(&format!("{{{key}}}"))
    }

    fn validate(&self) -> Result<()> {
        for (key, value) in [("model", &self.model), ("effort", &self.effort)] {
            let Some(value) = value else { continue };
            // A default the command never uses would be shown and kept as if it ran.
            if !self.has(key) {
                bail!(
                    "kind.codex.{key} is set but kind.codex.command has no {{{key}}}, got {:?}",
                    self.command
                );
            }
            check(key, value).with_context(|| format!("kind.codex.{key}"))?;
        }
        for (table, has) in [
            ("env", self.env.contains_key(HOME_ENV)),
            ("secret_env", self.secret_env.contains_key(HOME_ENV)),
        ] {
            if has {
                bail!("set kind.codex.home instead of {HOME_ENV} in kind.codex.{table}");
            }
        }
        Ok(())
    }

    /// What `{key}` becomes: what was asked for, else the config's default. `None` when the
    /// command has no such placeholder.
    fn pick(&self, key: &str, asked: Option<String>) -> Result<Option<String>> {
        if !self.has(key) {
            return Ok(None);
        }
        let default = if key == "model" {
            &self.model
        } else {
            &self.effort
        };
        let value = asked.or_else(|| default.clone()).with_context(|| {
            format!(
                "kind.codex.command has {{{key}}} but no {key} is set: \
                 give --{key} or kind.codex.{key}"
            )
        })?;
        check(key, &value)?;
        Ok(Some(value))
    }

    fn env(&self) -> Vec<(String, String)> {
        let home = (HOME_ENV.into(), self.home.to_string_lossy().into_owned());
        let extra = self.env.iter().map(|(k, v)| (k.clone(), v.clone()));
        std::iter::once(home).chain(extra).collect()
    }
}

/// What Codex says it is doing.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Run {
    Ready,
    Working,
    Approval,
    Starting,
}

/// Reads `<run state> | <first 29 characters of the thread id>... | <model>`, the form
/// [`TITLE_SETTING`] gives, and returns the state and the thread id's start. Anything else is
/// `None`: another title, the setting missing, or a dialog before the thread exists, where Codex
/// says `Ready | <model>`.
fn parse_title(title: &str) -> Option<(Run, &str)> {
    let mut parts = title.split(" | ");
    let (Some(run), Some(thread), Some(model), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return None;
    };
    let thread = thread.strip_suffix("...")?;
    let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'-');
    if thread.len() != THREAD_PREFIX || !thread.bytes().all(hex) || !is_model(model) {
        return None;
    }
    let run = match run {
        "Ready" => Run::Ready,
        "Starting" => Run::Starting,
        // The dot blinks.
        "Action Required" | "[ . ] Action Required" | "[ ! ] Action Required" => Run::Approval,
        // `Waiting` is for a background terminal, not for a person.
        _ => match without_spinner(run) {
            "Working" | "Thinking" | "Waiting" => Run::Working,
            "Starting" => Run::Starting,
            _ => return None,
        },
    };
    Some((run, thread))
}

/// `⠴ Working` without its spinner, one Braille character.
fn without_spinner(run: &str) -> &str {
    run.strip_prefix(|c| matches!(c, '\u{2800}'..='\u{28ff}'))
        .and_then(|rest| rest.strip_prefix(' '))
        .unwrap_or(run)
}

/// What Codex draws, read from one look.
impl Look {
    /// A rule as wide as the pane, which Codex draws only above and below its input box.
    fn is_rule(&self, row: &str) -> bool {
        row.chars().count() == self.width && row.chars().all(|c| c == '─')
    }

    /// Whether the cursor stands between the input box's two rules, however many rows of text are
    /// in it: what [`Look::input`] asks for, for a box that a paste made taller.
    fn in_box(&self) -> bool {
        let rows: Vec<&str> = self.screen.lines().collect();
        let (Some(above), Some(below)) = (rows.get(..self.y), rows.get(self.y + 1..)) else {
            return false;
        };
        let rule = |row: &&str| self.is_rule(row);
        self.cursor && above.iter().any(rule) && below.iter().any(rule)
    }

    /// What stands in Codex's input box, `None` unless the box is whole and has the cursor: one
    /// row after `›` between two rules as wide as the pane. A dialog has no such rules, a panel
    /// such as `/presets` covers part of them, and an editor or a search puts the cursor
    /// elsewhere.
    fn input(&self) -> Option<&str> {
        let mut rows = self.screen.lines().skip(self.y.checked_sub(1)?);
        let (above, row, below) = (rows.next()?, rows.next()?, rows.next()?);
        if !self.cursor || !self.is_rule(above) || !self.is_rule(below) {
            return None;
        }
        row.strip_prefix("› ")
    }

    /// Whether the input box is empty, by the text Codex shows only then. A pane too narrow for
    /// it cuts it one column short of the edge.
    fn is_empty_prompt(&self) -> bool {
        let Some(shown) = self.input().filter(|_| self.x == INPUT_X) else {
            return false;
        };
        let cut = shown.chars().count() + INPUT_X + 1 >= self.width;
        shown == PLACEHOLDER
            || (cut && shown.len() >= PLACEHOLDER_MIN && PLACEHOLDER.starts_with(shown))
    }

    /// Whether the screen shows a turn, whatever the title says: the input box looks the same
    /// during one. Its status row is the last above the box, but for messages in the queue. The
    /// row ends in `• esc to interrupt)`, or is cut at the edge of the pane, as it always is
    /// when it shows the model's thoughts. While Codex writes its answer that row is gone, and the
    /// footer, the last row, says it instead.
    fn shows_turn(&self) -> bool {
        let above: Vec<&str> = self.screen.lines().take(self.y.saturating_sub(1)).collect();
        let rows = above.iter().rev().filter(|row| !row.trim().is_empty());
        let mut rows = rows.take(super::PROMPT_LINES).peekable();
        let status = rows.peek().is_some_and(|row| {
            let cut = row.ends_with('…') && row.chars().count() >= self.width;
            row.starts_with("• ") && (cut || row.contains(" • esc to "))
        });
        status || rows.any(|row| row.starts_with(QUEUE)) || self.footer_shows_turn()
    }

    /// Only a whole item of the footer counts: the rows between it and the box show the thread's
    /// name, which is text of the conversation.
    fn footer_shows_turn(&self) -> bool {
        let below = self.screen.lines().skip(self.y + 2);
        let footer = below.filter(|row| !row.trim().is_empty()).last();
        footer.is_some_and(|row| {
            row.split(" · ")
                .flat_map(|part| part.split("  "))
                .any(|item| item.trim() == INTERRUPT)
        })
    }
}

/// The title and the screen of one look: some approvals show only in the title, and it says `Ready`
/// under menus, where the box is covered or gone.
fn front(look: &Look) -> Front {
    match parse_title(&look.title) {
        Some((Run::Approval, _)) => Front::Question("asks for an approval".into()),
        Some((Run::Ready, _)) if look.in_box() => Front::InputBox,
        _ => Front::NoInputBox,
    }
}

fn read(ctx: &Ctx, name: &str, pane: Option<&Pane>) -> AgentState {
    let mut s = AgentState::stopped(name, KIND.name);
    s.on = ctx.labels.get(name).map(str::to_string);
    let Some(pane) = pane else {
        return s;
    };
    if pane.dead {
        s.note = Some(format!(
            "its process exited; `{APP} restart {name}` starts it again"
        ));
        return s;
    }
    let Ok(config) = kind_config(ctx) else {
        s.state = State::Unknown("kind.codex is not in the config".into());
        return s;
    };
    let option = |o: &str| ctx.tmux.session_option(name, o).ok().flatten();
    s.dir = option(DIR_OPTION).map(PathBuf::from);
    s.model = option(MODEL_OPTION);
    let thread = match read_state(ctx, config, name, &mut s) {
        Ok(thread) => thread,
        Err(e) => {
            s.state = State::Unknown(format!("reading the pane: {e:#}"));
            None
        }
    };
    if let Some(thread) = thread
        && let Err(e) = read_rollout(ctx, config, name, &thread, &mut s)
    {
        let why = format!("{e:#}; no last message");
        s.note = Some(match s.note.take() {
            Some(note) => format!("{note}; {why}"),
            None => why,
        });
    }
    if s.note.is_none() && !config.command.contains(NO_DAEMON) {
        s.note = Some(format!(
            "kind.codex.command has no {NO_DAEMON}: Codex may leave a server running after a stop"
        ));
    }
    s
}

/// The last message, the model in use and the tokens. None of it is there before the first turn.
fn read_rollout(
    ctx: &Ctx,
    config: &CodexConfig,
    name: &str,
    thread: &str,
    s: &mut AgentState,
) -> Result<()> {
    // A session started by hand has no option; its pane's folder is the one Codex runs in.
    let dir = match &s.dir {
        Some(dir) => dir.clone(),
        None => PathBuf::from(ctx.tmux.pane_format(name, "#{pane_current_path}")?),
    };
    let mut cache = ctx.codex_cache.borrow_mut();
    let Some((id, summary)) = cache.read(&config.home, thread, &dir)? else {
        return Ok(());
    };
    s.session_id = Some(id);
    s.last = summary.last;
    s.tokens = summary.tokens;
    // The rollout follows a `/model` switch; the option is only what Codex started on.
    if summary.model.is_some() {
        s.model = summary.model;
    }
    Ok(())
}

/// The state from the title, and from the screen where the title does not settle it. Returns the
/// start of the thread id when the title has it.
fn read_state(
    ctx: &Ctx,
    config: &CodexConfig,
    name: &str,
    s: &mut AgentState,
) -> Result<Option<String>> {
    let look = Look::at(ctx, name)?;
    let (run, thread) = parse_title(&look.title).unzip();
    let thread = thread.map(str::to_string);
    s.source = Source::Tmux;
    match run {
        Some(Run::Working) => {
            s.state = State::Working;
            return Ok(thread);
        }
        // Any program in the pane can write the title, so the screen has the last word.
        Some(Run::Ready) if look.shows_turn() => {
            s.state = State::Unknown(
                "its title says Ready but its screen shows a turn; it clears up when the turn ends"
                    .into(),
            );
            return Ok(thread);
        }
        Some(Run::Ready) if look.is_empty_prompt() => {
            s.state = State::Idle;
            return Ok(thread);
        }
        _ => {}
    }
    let mark = super::prompt_at_bottom(&look.screen, PROMPT_MARKS);
    if run == Some(Run::Approval) || mark.is_some() {
        s.state = State::Waiting;
        s.note = Some(match mark {
            Some(TRUST_QUESTION) => "asks whether to trust this folder".into(),
            Some(mark) => format!("asks: {mark}"),
            None => "asks for an approval".into(),
        });
        if run != Some(Run::Approval) {
            s.source = Source::Screen;
        }
        return Ok(thread);
    }
    s.state = State::Unknown(match run {
        Some(Run::Ready) => {
            "Codex's empty prompt is not on screen: in its pane, send or delete the draft, or close \
             the menu, dialog or editor"
                .into()
        }
        Some(_) => "Codex is starting".into(),
        None if config.command.contains(TITLE_KEY) => {
            "Codex's title does not say its state: it is starting, a dialog is open, or this \
             version writes it another way"
                .into()
        }
        None => format!(
            "Codex's title does not say its state: add -c '{TITLE_SETTING}' to kind.codex.command"
        ),
    });
    Ok(thread)
}

/// What a start or a restart runs, and the picks kept on the session.
struct Launch {
    command: String,
    env: Vec<(String, String)>,
    kept: Vec<(&'static str, String)>,
}

impl Launch {
    fn new(config: &CodexConfig, model: Option<String>, effort: Option<String>) -> Result<Self> {
        // Codex makes `~/.codex` on its own, but exits when `CODEX_HOME` names a missing folder.
        if !config.home.is_dir() {
            bail!(
                "kind.codex.home {} is not a folder: run `codex` once to log in, or create it",
                config.home.display()
            );
        }
        let mut command = config.command.clone();
        let mut kept = Vec::new();
        for (key, option, asked) in [
            ("model", MODEL_OPTION, model),
            ("effort", EFFORT_OPTION, effort),
        ] {
            if let Some(value) = config.pick(key, asked)? {
                command = command.replace(&format!("{{{key}}}"), &value);
                kept.push((option, value));
            }
        }
        Ok(Self {
            command,
            env: config.env(),
            kept,
        })
    }

    fn keep(&self, ctx: &Ctx, name: &str) -> Result<()> {
        for (option, value) in &self.kept {
            ctx.tmux.set_session_option(name, option, value)?;
        }
        Ok(())
    }
}

fn start(ctx: &Ctx, name: &str, args: &StartArgs) -> Result<()> {
    let config = kind_config(ctx)?;
    if ctx.tmux.has_session(name)? {
        bail!("{name} already runs");
    }
    let dir = args.dir.clone().unwrap_or_else(|| config.dir.clone());
    if !dir.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    // A flag the command has no placeholder for would be dropped without a word.
    for (key, asked) in [("model", &args.model), ("effort", &args.effort)] {
        if asked.is_some() && !config.has(key) {
            bail!("--{key} needs {{{key}}} in kind.codex.command, which has none");
        }
    }
    let launch = Launch::new(config, args.model.clone(), args.effort.clone())?;
    ctx.tmux
        .new_session(name, &dir, &launch.env, &launch.command)?;
    // The agent's own status line would repeat inside every pane of a split view.
    ctx.tmux.set_session_option(name, "status", "off")?;
    ctx.tmux
        .set_session_option(name, DIR_OPTION, &dir.to_string_lossy())?;
    launch.keep(ctx, name)
}

/// Types `/clear` into an idle agent, which starts a new thread. Not `clear_if_idle`: it presses
/// Enter at once, which Codex takes as part of a paste. Enter goes only to a prompt that shows
/// `/clear` and nothing else.
fn clear(ctx: &Ctx, name: &str) -> Result<()> {
    super::require_idle_agent(ctx, name, "not cleared")?;
    if Look::at(ctx, name)?.in_mode {
        bail!("{name}'s pane is in copy mode; leave it (q) and clear again");
    }
    let target = format!("={name}:");
    ctx.tmux.run(&["send-keys", "-t", &target, "-l", CLEAR])?;
    for _ in 0..TYPED_LOOKS {
        thread::sleep(BEFORE_ENTER);
        let look = Look::at(ctx, name)?;
        let ready = matches!(parse_title(&look.title), Some((Run::Ready, _)));
        if ready && !look.in_mode && !look.shows_turn() && look.input() == Some(CLEAR) {
            return ctx.tmux.press_enter(name);
        }
    }
    bail!(
        "typed {CLEAR}, but {name}'s prompt does not show it alone, so Enter was not pressed; not \
         cleared. Look at its pane"
    )
}

/// Ends the process and starts a fresh one with the same name, folder, model and effort.
fn restart(ctx: &Ctx, name: &str) -> Result<()> {
    let config = kind_config(ctx)?;
    super::require_running(ctx, name)?;
    let dir = match ctx.tmux.session_option(name, DIR_OPTION)? {
        Some(d) => PathBuf::from(d),
        None => config.dir.clone(),
    };
    let launch = Launch::new(
        config,
        ctx.tmux.session_option(name, MODEL_OPTION)?,
        ctx.tmux.session_option(name, EFFORT_OPTION)?,
    )?;
    // The title outlives the process: left there, the old `Ready` would prove the new Codex idle
    // before it runs. The old one is ended first, so it cannot write it again.
    ctx.tmux.hold_pane(name, &dir)?;
    let pane = ctx.tmux.own_pane(name)?;
    ctx.tmux.run(&["select-pane", "-t", &pane, "-T", ""])?;
    ctx.tmux.respawn(name, &dir, &launch.env, &launch.command)?;
    launch.keep(ctx, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const ID: &str = "01a00000-1111-7222-8333-44444";

    fn config(extra: &str) -> Result<CodexConfig> {
        let text = format!("[kind.codex]\nprefix = \"C\"\ndir = \"~/work/acme\"\n{extra}");
        let config = Config::from_toml(&text, Path::new("/home/x"))?;
        Ok(config.kind.codex.unwrap())
    }

    /// `config` with a home that exists, which a launch asks for.
    fn at(mut config: CodexConfig, home: &tempfile::TempDir) -> CodexConfig {
        config.home = home.path().to_owned();
        config
    }

    #[test]
    fn the_title_gives_the_state() {
        let cases = [
            ("Ready", Some(Run::Ready)),
            ("⠴ Working", Some(Run::Working)),
            ("Working", Some(Run::Working)),
            ("⠏ Thinking", Some(Run::Working)),
            ("⠋ Waiting", Some(Run::Working)),
            ("[ . ] Action Required", Some(Run::Approval)),
            ("[ ! ] Action Required", Some(Run::Approval)),
            ("⠋ Starting", Some(Run::Starting)),
            ("⠴ Ready", None),
            ("Not Ready", None),
            ("ready", None),
            ("", None),
        ];
        for (run, want) in cases {
            let title = format!("{run} | {ID}... | gpt-6.1-sol");
            let got = parse_title(&title);
            assert_eq!(got, want.map(|w| (w, ID)), "{title:?}");
        }
    }

    #[test]
    fn a_title_without_the_whole_form_is_ignored() {
        let long = "a".repeat(1 << 16);
        let cases = [
            "Ready".to_owned(),
            "Ready | gpt-6.1-sol".into(),
            format!("Ready | {ID}..."),
            format!("Ready | {ID} | gpt-6.1-sol"),
            format!("Ready | {ID}5... | gpt-6.1-sol"),
            format!("Ready | {}... | gpt-6.1-sol", &ID[1..]),
            format!("Ready | {ID}... | "),
            format!("Ready | {ID}... | gpt | x"),
            format!("Ready | {ID}... | gpt 6"),
            format!("Ready | {ID}... | gpt\x1b[31m"),
            format!("Ready | {ID}... | gpt\u{9b}2J"),
            format!(" Ready | {ID}... | gpt-6.1-sol"),
            format!("Ready | {ID}... | gpt-6.1-sol\n"),
            "Ready | ../../../../../../home/x/aaaa... | gpt-6.1-sol".into(),
            "Ready | 01a00000-1111-7222-8333-4444*... | gpt-6.1-sol".into(),
            "Ready | 01A00000-1111-7222-8333-44444... | gpt-6.1-sol".into(),
            format!("Ready | {long}... | gpt-6.1-sol"),
        ];
        for title in cases {
            assert_eq!(parse_title(&title), None, "{title:?}");
        }
    }

    #[test]
    fn the_default_command_sets_the_title_and_loosens_nothing() {
        let c = config("model = \"gpt-6.1-sol\"\neffort = \"high\"\n").unwrap();
        assert_eq!(c.home, Path::new("/home/x/.codex"));
        let home = tempfile::tempdir().unwrap();
        let launch = Launch::new(&at(c, &home), None, None).unwrap();
        assert_eq!(
            launch.command,
            "codex --no-daemon -m gpt-6.1-sol -c model_reasoning_effort=high \
             -c 'tui.terminal_title=[\"activity\",\"run-state\",\"thread-id\",\"model\"]'"
        );
        assert!(TEMPLATE.contains(&default_command()), "{TEMPLATE}");
    }

    #[test]
    fn the_model_and_effort_must_be_safe_in_a_shell() {
        let home = tempfile::tempdir().unwrap();
        let c = at(config("").unwrap(), &home);
        let launch = |model: &str, effort: &str| {
            Launch::new(&c, Some(model.into()), Some(effort.into())).map(|l| l.command)
        };
        assert!(launch("qwen3:1.7b", "low").is_ok());
        for model in ["x; rm -rf ~", "$(id)", "a'b", "a b", "", "-a", "x\ny", "a*"] {
            assert!(launch(model, "low").is_err(), "{model:?}");
            assert!(
                config(&format!("model = {model:?}\n")).is_err(),
                "{model:?}"
            );
        }
        for effort in ["high; id", "$(id)", "", "-x", "HIGH"] {
            assert!(launch("gpt", effort).is_err(), "{effort:?}");
            assert!(config(&format!("effort = {effort:?}\n")).is_err());
        }
    }

    #[test]
    fn a_value_with_no_placeholder_or_a_placeholder_with_no_value_is_an_error() {
        for key in ["model", "effort"] {
            let e = config(&format!("command = \"codex\"\n{key} = \"high\"\n")).unwrap_err();
            assert!(format!("{e:#}").contains(&format!("no {{{key}}}")), "{e:#}");
        }
        let home = tempfile::tempdir().unwrap();
        let Err(e) = Launch::new(&at(config("").unwrap(), &home), None, None) else {
            panic!("no model was given")
        };
        assert!(format!("{e:#}").contains("--model"), "{e:#}");
    }

    #[test]
    fn codex_home_is_always_passed_and_only_from_home() {
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        let c = config("env = { A = \"1\" }\n").unwrap();
        assert_eq!(
            c.env(),
            [pair("CODEX_HOME", "/home/x/.codex"), pair("A", "1")]
        );
        let c = config("home = \"~/.codex-acme\"\n").unwrap();
        assert_eq!(c.env(), [pair("CODEX_HOME", "/home/x/.codex-acme")]);
        for (table, value) in [("env", "\"/x\""), ("secret_env", "[\"echo\", \"/x\"]")] {
            let e = config(&format!("{table} = {{ CODEX_HOME = {value} }}\n")).unwrap_err();
            let e = format!("{e:#}");
            assert!(e.contains("set kind.codex.home"), "{e}");
            assert!(e.ends_with(&format!("in kind.codex.{table}")), "{e}");
        }
        let Err(e) = Launch::new(&c, Some("gpt".into()), Some("low".into())) else {
            panic!("the home does not exist")
        };
        assert!(format!("{e:#}").contains("not a folder"), "{e:#}");
    }

    /// Codex's screen `width` columns wide, as 0.179.0 draws it: `above`, the box with `input`
    /// and the cursor at column `x` of it, and the rows below.
    fn look(width: usize, above: &str, input: &str, x: usize) -> Look {
        let rule = "─".repeat(width);
        let screen = format!(
            "{above}\n\n{rule}\n› {input}\n{rule}\n  gpt-6.1-sol high · ~/work/acme\n  ← for agents\n"
        );
        Look {
            cursor: true,
            x,
            y: above.split('\n').count() + 2,
            width,
            in_mode: false,
            title: String::new(),
            command: "codex".into(),
            recent: screen.clone(),
            screen,
        }
    }

    #[test]
    fn the_empty_prompt_is_known_at_any_width() {
        for (width, input) in [
            (80, PLACEHOLDER),
            (40, PLACEHOLDER),
            (24, "Ask Codex to do anyth"),
            (20, "Ask Codex to do a"),
        ] {
            let look = look(width, "  Worked for 18s • 1:51 PM", input, 2);
            assert!(look.is_empty_prompt() && !look.shows_turn(), "{width}");
        }
    }

    #[test]
    fn a_draft_is_not_an_empty_prompt() {
        for (width, input, x) in [
            (80, "hello there", 13),
            (80, "Ask Codex", 11),
            (80, "Ask Codex", 2),
            (80, PLACEHOLDER, 26),
            (80, "", 2),
            (11, "Ask Code", 2),
            (24, "Ask Codex to fix it al", 2),
        ] {
            let look = look(width, "", input, x);
            assert!(!look.is_empty_prompt(), "{width} {input:?} {x}");
        }
    }

    #[test]
    fn a_box_that_is_covered_or_without_the_cursor_is_no_prompt() {
        let whole = || look(80, "", PLACEHOLDER, 2);
        assert!(whole().is_empty_prompt());
        let mut hidden = whole();
        hidden.cursor = false;
        // `reverse-i-search:` keeps the box and has the cursor on the last row.
        let mut search = whole();
        search.y += 3;
        // `/presets` opens over the right side of the box.
        let rule = "─".repeat(80);
        let mut above = whole();
        above.screen = above.screen.replacen(
            &rule,
            &format!("{}  No presets saved.  ──", "─".repeat(38)),
            1,
        );
        let mut below = whole();
        let end = below.screen.rfind(&rule).unwrap();
        below.screen.replace_range(
            end..end + rule.len(),
            &format!("{}  n · new  ──", "─".repeat(38)),
        );
        let mut top = whole();
        top.y = 0;
        let mut outside = whole();
        outside.y = 500;
        for (what, look) in [
            ("hidden cursor", hidden),
            ("search", search),
            ("panel above", above),
            ("panel below", below),
            ("first row", top),
            ("past the end", outside),
        ] {
            assert_eq!(look.input(), None, "{what}");
            assert!(!look.is_empty_prompt(), "{what}");
        }
    }

    #[test]
    fn the_box_is_known_with_a_paste_of_any_height_in_it() {
        let ready = format!("Ready | {ID}... | gpt-6.1-sol");
        let with = |title: &str, input: &str| {
            let mut look = look(80, "", input, 9);
            look.y += input.matches('\n').count();
            look.title = title.into();
            look
        };
        let tall = "a line\n  ".repeat(30) + "the last";
        for input in ["Fix the poll", "Fix\n  ─── the\n  poll", &tall] {
            assert_eq!(front(&with(&ready, input)), Front::InputBox, "{input}");
        }
        let approval = with(&ready.replace("Ready", "[ ! ] Action Required"), "Fix");
        assert!(matches!(front(&approval), Front::Question(_)));
        let mut hidden = with(&ready, "Fix\n  it");
        hidden.cursor = false;
        let mut search = with(&ready, "Fix\n  it");
        search.y += 3;
        let mut above = with(&ready, "Fix\n  it");
        above.y = 0;
        let mut outside = with(&ready, "Fix\n  it");
        outside.y = 500;
        for look in [hidden, search, above, outside, with("a shell", "Fix")] {
            assert_eq!(front(&look), Front::NoInputBox, "{} {}", look.title, look.y);
        }
    }

    #[test]
    fn a_turn_shows_above_the_box() {
        for (width, above) in [
            (80, "• Working (3s • esc to interrupt)"),
            (24, "• Working (2s • esc to …"),
            (20, "• Working (12s • es…"),
            // The model's thoughts take the place of `Working`.
            (40, "• First, I need to make sure the story …"),
            (
                80,
                "• Thinking of it\n\n• Queued follow-up inputs\n  ↳ and then this\n    ⇧← edit last",
            ),
        ] {
            let look = look(width, above, PLACEHOLDER, 2);
            assert!(look.is_empty_prompt(), "{above:?}: the box looks the same");
            assert!(look.shows_turn(), "{above:?}");
        }
        for above in [
            "",
            "• Done, and there is more to say…",
            "• Working (3s • esc to interrupt)\n\n  Worked for 3s • 1:54 PM",
        ] {
            assert!(!look(80, above, PLACEHOLDER, 2).shows_turn(), "{above:?}");
        }
    }

    #[test]
    fn a_turn_shows_in_the_footer_while_the_answer_is_written() {
        let with = |width: usize, name: &str, footer: &str| {
            let mut look = look(width, "• In the quiet hum of a lab", PLACEHOLDER, 2);
            let end = look.screen.rfind("  ← for agents").unwrap();
            look.screen.truncate(end);
            look.screen += &format!("{name}{footer}\n\n");
            look.shows_turn()
        };
        for (width, footer) in [
            (
                80,
                "  ← for agents · esc to interrupt                      ⚠ 1 warning · f2 to view",
            ),
            (40, "  ← for agents · esc to interrupt   ⚠ 2"),
            (24, "  esc to interrupt  ⚠ 2"),
            (20, "  esc to interrupt"),
        ] {
            assert!(with(width, "", footer), "{footer:?}");
        }
        // The thread is named after its first message.
        let name = "  What does it do?  esc to interrupt\n";
        for footer in [
            "  ← for agents · ? for shortcuts",
            "  ← for agents · press esc to interrupt it",
        ] {
            assert!(!with(80, name, footer), "{footer:?}");
        }
        let talk = look(80, "• Press it:\n\n  esc to interrupt", PLACEHOLDER, 2);
        assert!(!talk.shows_turn(), "only in the conversation");
    }
}
