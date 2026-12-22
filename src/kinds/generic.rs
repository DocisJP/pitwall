//! Any terminal agent that keeps a prompt on screen, from config alone (`docs/design/kinds.md`
//! section 2). Each `[kind.generic.<name>]` table is one such tool, with its own prefix.
//!
//! Nothing is known about these tools but what the config says: the state is the first configured
//! mark found at the bottom of the pane, and there is no last message, cost or session id. The last
//! line on screen is never taken for a message: any text there, such as a quoted brief, could then
//! announce that work is done.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::look::Front;
use super::{Clear, Ctx, Kind, StartArgs, Table};
use crate::app::{self, APP};
use crate::config::Config;
use crate::launch::SecretEnv;
use crate::state::{AgentState, Source, State};
use crate::tmux::Pane;

pub const KIND: Kind = Kind {
    name: "generic",
    tables,
    envs: |c| c.kind.generic.values_mut().map(|k| &mut k.env).collect(),
    secret_envs: |c| {
        c.kind
            .generic
            .values_mut()
            .map(|k| &mut k.secret_env)
            .collect()
    },
    folders: |c| c.kind.generic.values_mut().map(|k| &mut k.dir).collect(),
    folder_keys: &["*.dir"],
    validate: |c| {
        c.kind
            .generic
            .iter()
            .try_for_each(|(name, k)| k.validate(name))
    },
    template: TEMPLATE,
    model_help: Some("what `{model}` becomes in a generic kind's command"),
    effort_help: None,
    prompt_marks: |c| c.kind.generic.values().flat_map(question_marks).collect(),
    trust_question: None,
    read,
    start,
    clear: Some(clear),
    restart: Some(restart),
    screen_idle_is_proof: true,
    // The config has no mark for an input box with text in it.
    front: |_, _| Front::CannotTell,
};

/// Kept on the tmux session, so a restart finds them.
const DIR_OPTION: &str = app::option!("dir");
const MODEL_OPTION: &str = app::option!("model");
/// The bottom lines where busy and idle marks count. Text above them is the conversation, which
/// may quote either.
const STATUS_LINES: usize = 3;
const TABLE_NAME_MAX: usize = 32;

const TEMPLATE: &str = "
# Any other terminal agent, one named table each: uncomment to offer it as `generic.repl`.
# The marks are text its screen shows; see the README.
# [kind.generic.repl]
# prefix = \"R\"
# dir = \"/path/to/project\"
# command = \"my-agent\"
# busy_marks = [\"esc to stop\"]
# idle_marks = [\"> \"]
# question_marks = [\"(y/n)\"]
# clear = \"/clear\"
";

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[serde(
    deny_unknown_fields,
    expecting = "a named table such as [kind.generic.aider]"
)]
pub struct GenericConfig {
    pub prefix: String,
    /// Where an agent starts unless `--dir` says otherwise.
    pub dir: PathBuf,
    /// Run as written; `{model}`, when present, is replaced by `--model`, else `model`.
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Text in the last lines while a turn runs.
    #[serde(default)]
    pub busy_marks: Vec<String>,
    /// A whole line among the last ones, spaces around it aside, while the tool waits at its
    /// prompt. Without one the agent is never idle, so it is never given work.
    #[serde(default)]
    pub idle_marks: Vec<String>,
    /// Text on screen while the tool asks something only a person can answer.
    #[serde(default)]
    pub question_marks: Vec<String>,
    /// What to type for an empty context. Left out when the tool has no such command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clear: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Keys, each as the command that prints it: see `crate::launch`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub secret_env: SecretEnv,
}

impl GenericConfig {
    fn takes_model(&self) -> bool {
        self.command.contains("{model}")
    }

    fn validate(&self, name: &str) -> Result<()> {
        ensure!(
            !name.is_empty()
                && name.len() <= TABLE_NAME_MAX
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b)),
            "kind.generic.{name:?}: a table's name is 1 to {TABLE_NAME_MAX} letters, digits, - or _"
        );
        let key = |k: &str| format!("kind.generic.{name}.{k}");
        // tmux runs an empty command as a shell.
        ensure!(
            !self.command.trim().is_empty(),
            "{} is empty",
            key("command")
        );
        if let Some(m) = &self.model {
            ensure!(
                self.takes_model(),
                "{} is set but {} has no {{model}}, got {:?}",
                key("model"),
                key("command"),
                self.command
            );
            check_model(m).with_context(|| key("model"))?;
        }
        for (list, marks) in [
            ("busy_marks", &self.busy_marks),
            ("idle_marks", &self.idle_marks),
            ("question_marks", &self.question_marks),
        ] {
            for mark in marks {
                // An empty mark would match every line, one with a newline none.
                check_line(mark).with_context(|| key(list))?;
            }
        }
        if let Some(clear) = &self.clear {
            check_line(clear).with_context(|| key("clear"))?;
            // `tmux send-keys` would read the first as a flag, the second as the command's end.
            ensure!(
                !clear.starts_with('-') && !clear.ends_with(';'),
                "{} may not start with - or end with ;, got {clear:?}",
                key("clear")
            );
        }
        Ok(())
    }
}

/// One line of printable text that is not blank.
fn check_line(text: &str) -> Result<()> {
    ensure!(
        !text.trim().is_empty() && !text.chars().any(char::is_control),
        "{text:?} must be one line of printable text, not blank"
    );
    Ok(())
}

/// The model goes into a shell command, so it is held to the characters model ids use, and may not
/// pass for a flag.
fn check_model(model: &str) -> Result<()> {
    let safe = |c: char| c.is_ascii_alphanumeric() || "-._:/@".contains(c);
    ensure!(
        !model.is_empty() && !model.starts_with('-') && model.chars().all(safe),
        "model {model:?} may hold only letters, digits and - . _ : / @, and not start with -"
    );
    Ok(())
}

fn tables(config: &Config) -> Vec<Table<'_>> {
    let table = config.kind.generic.iter().map(|(name, c)| Table {
        name: table_name(name),
        prefix: &c.prefix,
        clear: c.clear.clone().map(Clear::Types),
        model_in_form: c.takes_model(),
    });
    table.collect()
}

fn table_name(name: &str) -> String {
    format!("{}.{name}", KIND.name)
}

/// The table whose prefix `agent` has, and its name.
fn table_of<'a>(ctx: &'a Ctx, agent: &str) -> Result<(&'a str, &'a GenericConfig)> {
    ctx.config
        .kind
        .generic
        .iter()
        .find(|(_, c)| super::number_after(&c.prefix, agent).is_some())
        .map(|(name, c)| (name.as_str(), c))
        .with_context(|| format!("no kind.generic table in the config has {agent}'s prefix"))
}

/// tmux trims the spaces that end a line, so a mark with one would miss it there.
fn trimmed(marks: &[String]) -> impl Iterator<Item = &str> {
    marks.iter().map(|m| m.trim())
}

fn question_marks(config: &GenericConfig) -> Vec<&str> {
    trimmed(&config.question_marks).collect()
}

/// The first match wins: a question, then a busy mark, then an idle one. Nothing found is
/// `Unknown` with what is missing, never idle.
pub fn state_of(screen: &str, name: &str, config: &GenericConfig) -> State {
    let bottom = super::bottom(screen, STATUS_LINES);
    if super::prompt_at_bottom(screen, &question_marks(config)).is_some() {
        State::Waiting
    } else if trimmed(&config.busy_marks).any(|m| bottom.iter().any(|l| l.contains(m))) {
        State::Working
    } else if trimmed(&config.idle_marks).any(|m| bottom.iter().any(|l| l.trim() == m)) {
        State::Idle
    } else if config.idle_marks.is_empty() {
        State::Unknown(format!("no idle_marks configured in kind.generic.{name}"))
    } else if config.busy_marks.is_empty() {
        State::Unknown(format!(
            "no configured mark on screen, and no busy_marks configured in kind.generic.{name}"
        ))
    } else {
        State::Unknown("no configured mark on screen".into())
    }
}

fn read(ctx: &Ctx, name: &str, pane: Option<&Pane>) -> AgentState {
    let (table, config) = match table_of(ctx, name) {
        Ok(found) => found,
        Err(e) => {
            let mut s = AgentState::stopped(name, KIND.name);
            s.state = State::Unknown(format!("{e:#}"));
            return s;
        }
    };
    let mut s = AgentState::stopped(name, &table_name(table));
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
    let option = |o: &str| ctx.tmux.session_option(name, o).ok().flatten();
    s.dir = option(DIR_OPTION).map(PathBuf::from);
    // What it was started with: a switch made inside the tool does not show.
    s.model = option(MODEL_OPTION);
    s.source = Source::Screen;
    match ctx.tmux.capture(name, 60) {
        Ok(screen) => {
            s.state = state_of(&screen, table, config);
            s.note = super::prompt_at_bottom(&screen, &question_marks(config))
                .map(|mark| format!("asks: {mark}"));
        }
        Err(e) => s.state = State::Unknown(format!("reading the screen: {e:#}")),
    }
    s
}

/// The model to run, `None` when the command takes none. A `{model}` with no value is an error,
/// not an empty word.
fn pick_model(name: &str, config: &GenericConfig, asked: Option<String>) -> Result<Option<String>> {
    if !config.takes_model() {
        return Ok(None);
    }
    let model = asked.or_else(|| config.model.clone()).with_context(|| {
        format!(
            "kind.generic.{name}.command has {{model}} but no model is set: give --model or \
             kind.generic.{name}.model"
        )
    })?;
    check_model(&model)?;
    Ok(Some(model))
}

fn launch_command(config: &GenericConfig, model: Option<&str>) -> String {
    match model {
        Some(m) => config.command.replace("{model}", m),
        None => config.command.clone(),
    }
}

fn launch_env(config: &GenericConfig) -> Vec<(String, String)> {
    config.env.clone().into_iter().collect()
}

/// A restart without a model clears what an earlier start kept.
fn keep_model(ctx: &Ctx, name: &str, model: Option<&str>) -> Result<()> {
    match model {
        Some(m) => ctx.tmux.set_session_option(name, MODEL_OPTION, m),
        None => ctx.tmux.unset_session_option(name, MODEL_OPTION),
    }
}

fn start(ctx: &Ctx, name: &str, args: &StartArgs) -> Result<()> {
    let (table, config) = table_of(ctx, name)?;
    if ctx.tmux.has_session(name)? {
        bail!("{name} already runs");
    }
    let dir = args.dir.clone().unwrap_or_else(|| config.dir.clone());
    if !dir.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    // A flag the command has no place for would be dropped without a word.
    if args.model.is_some() && !config.takes_model() {
        bail!("--model needs {{model}} in kind.generic.{table}.command, which has none");
    }
    if args.effort.is_some() {
        bail!("--effort is not offered for {} agents", table_name(table));
    }
    let model = pick_model(table, config, args.model.clone())?;
    ctx.tmux.new_session(
        name,
        &dir,
        &launch_env(config),
        &launch_command(config, model.as_deref()),
    )?;
    // The agent's own status line would repeat inside every pane of a split view.
    ctx.tmux.set_session_option(name, "status", "off")?;
    ctx.tmux
        .set_session_option(name, DIR_OPTION, &dir.to_string_lossy())?;
    keep_model(ctx, name, model.as_deref())
}

fn clear(ctx: &Ctx, name: &str) -> Result<()> {
    let (table, config) = table_of(ctx, name)?;
    let Some(command) = &config.clear else {
        bail!(
            "kind.generic.{table} has no `clear`, so {name} cannot be cleared; `{APP} restart \
             {name}` starts it again with an empty context"
        );
    };
    super::clear_if_idle(ctx, name, command)
}

/// Ends the process and starts a fresh one with the same name, folder and model.
fn restart(ctx: &Ctx, name: &str) -> Result<()> {
    let (table, config) = table_of(ctx, name)?;
    super::require_running(ctx, name)?;
    let dir = match ctx.tmux.session_option(name, DIR_OPTION)? {
        Some(d) => PathBuf::from(d),
        None => config.dir.clone(),
    };
    let model = pick_model(table, config, ctx.tmux.session_option(name, MODEL_OPTION)?)?;
    ctx.tmux.respawn(
        name,
        &dir,
        &launch_env(config),
        &launch_command(config, model.as_deref()),
    )?;
    keep_model(ctx, name, model.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const AIDER: &str = r#"
[kind.generic.aider]
prefix = "A"
dir = "~/work/acme"
command = "aider --model {model}"
model = "ollama_chat/qwen3-coder"
busy_marks = ["Waiting for "]
idle_marks = ["> "]
question_marks = ["(Y)es/(N)o "]
clear = "/clear"
"#;

    fn parse(text: &str) -> Result<Config> {
        Config::from_toml(text, Path::new("/home/x"))
    }

    fn error(text: &str) -> String {
        format!("{:#}", parse(text).unwrap_err())
    }

    fn aider(text: &str) -> GenericConfig {
        parse(text).unwrap().kind.generic["aider"].clone()
    }

    #[test]
    fn the_first_mark_found_gives_the_state() {
        let config = aider(AIDER);
        let filler = "conversation\n".repeat(super::super::PROMPT_LINES);
        let none = "no configured mark on screen";
        let cases: &[(&str, Result<State, &str>)] = &[
            ("Add it? (Y)es/(N)o\nWaiting for\n>\n", Ok(State::Waiting)),
            ("Waiting for the model\n>\n", Ok(State::Working)),
            ("done\n  >  \n\n\n", Ok(State::Idle)),
            // A whole line, not a part of one: a quote or a half typed prompt is not idle.
            ("> fix the poll\n", Err(none)),
            ("$ \n", Err(none)),
            ("", Err(none)),
            // Marks far up are the conversation.
            (
                &format!("Add it? (Y)es/(N)o\nWaiting for\n>\n{filler}"),
                Err(none),
            ),
        ];
        for (screen, want) in cases {
            let want = match want {
                Ok(s) => s.clone(),
                Err(why) => State::Unknown((*why).into()),
            };
            assert_eq!(state_of(screen, "aider", &config), want, "{screen:?}");
        }
    }

    #[test]
    fn a_missing_mark_list_is_named_and_never_reads_as_idle() {
        for (without, screen) in [("idle_marks", ">\n"), ("busy_marks", "thinking\n")] {
            let text: String = AIDER
                .lines()
                .filter(|l| !l.starts_with(without))
                .map(|l| format!("{l}\n"))
                .collect();
            let State::Unknown(why) = state_of(screen, "aider", &aider(&text)) else {
                panic!("{without}: not unknown");
            };
            assert!(
                why.contains(&format!("no {without} configured in kind.generic.aider")),
                "{why}"
            );
        }
    }

    #[test]
    fn bad_values_are_refused_naming_the_key() {
        let cases = [
            (
                "busy_marks = [\"Waiting for \"]",
                "busy_marks = [\"\"]",
                "aider.busy_marks",
            ),
            (
                "idle_marks = [\"> \"]",
                "idle_marks = [\" \"]",
                "aider.idle_marks",
            ),
            ("(Y)es/(N)o ", "a\\nb", "aider.question_marks"),
            ("\"/clear\"", "\"\"", "aider.clear"),
            ("\"/clear\"", "\"/clear\\nrm x\"", "aider.clear"),
            ("\"/clear\"", "\"\\u001b[201~\"", "aider.clear"),
            ("\"/clear\"", "\"-R\"", "aider.clear"),
            ("\"/clear\"", "\"/clear;\"", "aider.clear"),
            (
                "\"aider --model {model}\"",
                "\" \"",
                "aider.command is empty",
            ),
            ("--model {model}", "", "no {model}"),
            ("ollama_chat/qwen3-coder", "x; rm -rf ~", "aider.model"),
            ("generic.aider", "generic.\"a b\"", "letters, digits"),
            ("clear =", "wipe =", "wipe"),
        ];
        for (from, to, named) in cases {
            let text = AIDER.replace(from, to);
            assert_ne!(text, AIDER, "{from}");
            let e = error(&text);
            assert!(e.contains(named), "{to}: {e}");
        }
    }

    #[test]
    fn the_model_must_be_safe_in_a_shell() {
        for ok in ["gpt-6.1", "ollama_chat/qwen3:1.7b", "vertex/m@2026"] {
            check_model(ok).unwrap();
        }
        for bad in [
            "",
            "x; rm -rf ~",
            "$(id)",
            "a b",
            "it's",
            "a\nb",
            "--yes",
            "m*",
        ] {
            assert!(check_model(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_table_with_no_name_says_how_to_write_it() {
        let e = error(&AIDER.replace("generic.aider", "generic"));
        assert!(e.contains("[kind.generic.aider]"), "{e}");
    }

    #[test]
    fn two_tables_round_trip_and_may_not_share_a_prefix() {
        let repl = "[kind.generic.repl]\nprefix = \"R\"\ndir = \"~/w\"\ncommand = \"repl\"\n";
        let c = parse(&format!("{AIDER}{repl}")).unwrap();
        assert_eq!(c.kind.generic["aider"].dir, Path::new("/home/x/work/acme"));
        assert_eq!(c.kind.generic["repl"].dir, Path::new("/home/x/w"));
        let again = toml::to_string_pretty(&c).unwrap();
        assert_eq!(parse(&again).unwrap(), c);
        let e = error(&format!("{AIDER}{}", repl.replace("\"R\"", "\"A\"")));
        assert!(e.contains("overlap"), "{e}");
    }
}
