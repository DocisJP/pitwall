//! OpenAI Codex CLI agents (`codex`), one tmux session each.
//!
//! The state is read from the terminal title: with `tui.terminal_title` set as in
//! [`TITLE_SETTING`], Codex names what it does and its thread there, in a fixed form. The title is
//! a string any program in the pane can set, so it counts only when it has that whole form, and it
//! is never shown. The thread's start in it names the rollout file, where the last message, the
//! model and the tokens are ([`rollout`]). These are codex 0.179.0 internals, so every form read
//! here is pinned by a test.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::{Clear, Ctx, Kind, StartArgs, Table};
use crate::app::{self, APP};
use crate::config::Config;
use crate::state::{AgentState, Source, State};
use crate::tmux::Pane;

pub mod rollout;

pub const KIND: Kind = Kind {
    name: "codex",
    tables,
    envs: |c| c.kind.codex.iter_mut().map(|k| &mut k.env).collect(),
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
    // Idle comes only from the title together with the cursor in the input box.
    screen_idle_is_proof: true,
};

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodexConfig {
    pub prefix: String,
    /// Where an agent starts unless `--dir` says otherwise.
    pub dir: PathBuf,
    /// Codex's own folder, passed as `CODEX_HOME` when it is not `~/.codex`.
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
}

/// The config key that makes Codex say its state in the title.
const TITLE_KEY: &str = "tui.terminal_title";
/// The value pitwall reads. `thread-name` stays out: a model writes it.
const TITLE_SETTING: &str = r#"tui.terminal_title=["activity","run-state","thread-id","model"]"#;

/// `--no-daemon`: without it Codex may start a background server that outlives `stop`.
fn default_command() -> String {
    format!(
        "codex --no-daemon -m {{model}} -c model_reasoning_effort={{effort}} -c '{TITLE_SETTING}'"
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

/// Starts a new thread.
const CLEAR: &str = "/clear";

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

    fn env(&self, default_home: Option<&Path>) -> Vec<(String, String)> {
        let home = (default_home != Some(self.home.as_path())).then(|| {
            let home = self.home.to_string_lossy().into_owned();
            ("CODEX_HOME".to_string(), home)
        });
        home.into_iter()
            .chain(self.env.iter().map(|(k, v)| (k.clone(), v.clone())))
            .collect()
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
    // One call, so the title and the cursor are of the same moment.
    let shown = ctx.tmux.pane_format(name, "#{cursor_flag} #{pane_title}")?;
    let (cursor, title) = shown.split_once(' ').unwrap_or((&shown, ""));
    let (run, thread) = parse_title(title).unzip();
    let thread = thread.map(str::to_string);
    s.source = Source::Tmux;
    match run {
        Some(Run::Working) => {
            s.state = State::Working;
            return Ok(thread);
        }
        // The title stays `Ready` under a menu such as `/permissions`, where Enter picks an
        // option. Codex shows the cursor only while its input box has the focus.
        Some(Run::Ready) if cursor == "1" => {
            s.state = State::Idle;
            return Ok(thread);
        }
        _ => {}
    }
    let screen = ctx.tmux.capture(name, 60)?;
    let mark = super::prompt_at_bottom(&screen, PROMPT_MARKS);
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
        Some(Run::Ready) => "a Codex menu or dialog is open in its pane".into(),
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
        let default_home = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex"));
        Ok(Self {
            command,
            env: config.env(default_home.as_deref()),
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
/// Enter at once, which Codex takes as part of a paste.
fn clear(ctx: &Ctx, name: &str) -> Result<()> {
    super::require_idle_agent(ctx, name, "not cleared")?;
    let target = format!("={name}:");
    ctx.tmux.run(&["send-keys", "-t", &target, "-l", CLEAR])?;
    thread::sleep(BEFORE_ENTER);
    ctx.tmux.press_enter(name)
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
    // before it runs. The placeholder ends the old one first, so it cannot write it again.
    ctx.tmux.respawn(name, &dir, &[], "cat")?;
    let target = format!("={name}:");
    ctx.tmux.run(&["select-pane", "-t", &target, "-T", ""])?;
    ctx.tmux.respawn(name, &dir, &launch.env, &launch.command)?;
    launch.keep(ctx, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "01a00000-1111-7222-8333-44444";

    fn config(extra: &str) -> Result<CodexConfig> {
        let text = format!("[kind.codex]\nprefix = \"C\"\ndir = \"~/work/acme\"\n{extra}");
        let config = Config::from_toml(&text, Path::new("/home/x"))?;
        Ok(config.kind.codex.unwrap())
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
        let launch = Launch::new(&c, None, None).unwrap();
        assert_eq!(
            launch.command,
            "codex --no-daemon -m gpt-6.1-sol -c model_reasoning_effort=high \
             -c 'tui.terminal_title=[\"activity\",\"run-state\",\"thread-id\",\"model\"]'"
        );
        assert!(TEMPLATE.contains(&default_command()), "{TEMPLATE}");
    }

    #[test]
    fn the_model_and_effort_must_be_safe_in_a_shell() {
        let c = config("").unwrap();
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
        let Err(e) = Launch::new(&config("").unwrap(), None, None) else {
            panic!("no model was given")
        };
        assert!(format!("{e:#}").contains("--model"), "{e:#}");
    }

    #[test]
    fn codex_home_is_passed_only_when_it_is_another_folder() {
        let default = Path::new("/home/x/.codex");
        assert_eq!(config("").unwrap().env(Some(default)), []);
        let c = config("home = \"~/.codex-acme\"\nenv = { A = \"1\" }\n").unwrap();
        let pair = |k: &str, v: &str| (k.to_string(), v.to_string());
        assert_eq!(
            c.env(Some(default)),
            [pair("CODEX_HOME", "/home/x/.codex-acme"), pair("A", "1")]
        );
    }
}
