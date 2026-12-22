//! Claude Code engineers, one tmux session each, running `claude -n <name>`.
//!
//! State is read from files, not the screen: the pane's process id names
//! `<config_dir>/sessions/<pid>.json`, which holds the session id and whether it is busy, and
//! the session id names the transcript. Only that exact file is opened; the `<pid>.<hash>.key`
//! files beside it hold session keys and are never read. When the files cannot be read the
//! pane is scraped for the busy mark, and the row says so.

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use super::look::Front;
use super::transcript::{self, CostTally};
use super::{Clear, Ctx, Kind, StartArgs, Table};
use crate::app::{self, APP};
use crate::config::{ClaudeConfig, Config};
use crate::state::{AgentState, Cost, Source, State};
use crate::tail::{self, Stamp};
use crate::tmux::Pane;

pub const KIND: Kind = Kind {
    name: "claude",
    tables,
    envs: |c| c.kind.claude.iter_mut().map(|k| &mut k.env).collect(),
    secret_envs: |c| {
        c.kind
            .claude
            .iter_mut()
            .map(|k| &mut k.secret_env)
            .collect()
    },
    folders: |c| match &mut c.kind.claude {
        Some(k) => vec![&mut k.dir, &mut k.config_dir],
        None => Vec::new(),
    },
    folder_keys: &["dir", "config_dir"],
    validate: |c| {
        c.kind
            .claude
            .as_ref()
            .map_or(Ok(()), ClaudeConfig::validate)
    },
    template: "",
    model_help: Some("a Claude Code model for claude when its command has `{model}`"),
    effort_help: Some(
        "A claude agent's effort (low, medium, high, xhigh, max) when its command has `{effort}`",
    ),
    // Looked for even when the config has no claude table.
    prompt_marks: |_| PROMPT_MARKS.to_vec(),
    trust_question: Some(TRUST_QUESTION),
    read,
    start,
    clear: Some(clear),
    restart: Some(restart),
    screen_idle_is_proof: false,
    // Its box changes between versions, and its trust dialog has had the same border.
    front: |_, _| Front::CannotTell,
};

/// The title of the dialog Claude Code opens in a folder with no trusted folder above it.
const TRUST_QUESTION: &str = "Trust this folder?";
/// What Claude Code's permission and trust dialogs show. The trust marks are the dialogs' title
/// lines: a folder with no trusted folder above it asks before the session starts, and pitwall
/// never answers that, since trusting a folder lets its files run code. "Do you trust" is the
/// title older versions used. "tell Claude" is the "No" option every permission dialog ends with.
pub const PROMPT_MARKS: &[&str] = &[
    "Do you want to proceed?",
    "Do you want to make this edit",
    "Do you want to create",
    TRUST_QUESTION,
    "Add and trust this folder?",
    "Trust this repository",
    "Trust every worktree listed in this folder",
    "Do you trust",
    "tell Claude what to do differently",
    // Asked once when `ANTHROPIC_API_KEY` is set: its title and its question, as 2.1.353 has them.
    "Detected a custom API key in your environment",
    "Do you want to use this API key?",
];
/// Replaces the configured command, for dry runs:
/// `PITWALL_CLAUDE_CMD='sleep 600' pitwall up claude 2`.
const CMD_OVERRIDE: &str = "CLAUDE_CMD";
/// Where a per-agent `--dir` is kept, on the tmux session, so a restart finds it.
const DIR_OPTION: &str = app::option!("dir");
/// What `{model}` and `{effort}` became, kept the same way. Set only when the command uses them.
const MODEL_OPTION: &str = app::option!("model");
const EFFORT_OPTION: &str = app::option!("effort");

fn tables(config: &Config) -> Vec<Table<'_>> {
    let table = config.kind.claude.iter().map(|c| Table {
        name: KIND.name.into(),
        prefix: &c.prefix,
        clear: Some(Clear::Types(CLEAR.into())),
        model_in_form: false,
    });
    table.collect()
}

fn kind_config(ctx: &Ctx) -> Result<&ClaudeConfig> {
    ctx.config
        .kind
        .claude
        .as_ref()
        .context("kind.claude is not in the config")
}

/// What `name` starts with: a named agent has its own command and maybe its own folder.
fn start_config(ctx: &Ctx, name: &str) -> Result<ClaudeConfig> {
    let mut config = kind_config(ctx)?.clone();
    if let Some(agent) = ctx.config.agent.get(name) {
        config.command.clone_from(&agent.command);
        if let Some(dir) = &agent.dir {
            config.dir.clone_from(dir);
        }
    }
    Ok(config)
}

/// The part of `sessions/<pid>.json` that is read. Unknown fields are ignored on purpose: the
/// file carries more than this and grows between versions.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionFile {
    pub session_id: String,
    pub cwd: String,
    pub status: String,
    pub status_updated_at: Option<u64>,
}

pub fn session_file_path(config_dir: &Path, pid: u32) -> PathBuf {
    config_dir.join("sessions").join(format!("{pid}.json"))
}

/// A session file is a few hundred bytes; anything far bigger is not one.
const SESSION_FILE_MAX: u64 = 64 << 10;

/// The session file, refused when it is not a regular file, is over [`SESSION_FILE_MAX`], or its
/// session id could not be part of a path: the id names the transcript, and the row shows it.
pub fn read_session_file(path: &Path) -> Result<SessionFile> {
    let text = read_capped(path).with_context(|| format!("reading {}", path.display()))?;
    let file: SessionFile =
        serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))?;
    transcript::check_session_id(&file.session_id)
        .with_context(|| format!("in {}", path.display()))?;
    Ok(file)
}

fn read_capped(path: &Path) -> Result<String> {
    let file = File::open(path)?;
    ensure!(file.metadata()?.is_file(), "not a regular file");
    let mut text = String::new();
    file.take(SESSION_FILE_MAX + 1).read_to_string(&mut text)?;
    ensure!(
        text.len() as u64 <= SESSION_FILE_MAX,
        "over {SESSION_FILE_MAX} bytes"
    );
    Ok(text)
}

/// The status of a session whose turn has ended while a shell it started in the background runs.
/// Its prompt is open, and `/clear` leaves the shell running.
const BACKGROUND_SHELL: &str = "shell";

fn state_of(status: &str) -> State {
    match status {
        "busy" => State::Working,
        "idle" | BACKGROUND_SHELL => State::Idle,
        other => State::Unknown(format!("session status {other:?} is not busy or idle")),
    }
}

fn add_note(s: &mut AgentState, text: String) {
    s.note = Some(match s.note.take() {
        Some(note) => format!("{note}; {text}"),
        None => text,
    });
}

/// What a transcript gave last time, kept while its size and mtime stay the same.
#[derive(Debug)]
struct Summary {
    stamp: Stamp,
    last: Option<String>,
    first_prompt: Option<String>,
}

/// Per-thread memory of what was read, so a poll every two seconds re-reads only what changed.
#[derive(Debug, Default)]
pub struct Cache {
    summaries: HashMap<PathBuf, Summary>,
    costs: HashMap<PathBuf, CostTally>,
}

impl Cache {
    fn summary(&mut self, path: &Path) -> Result<&Summary> {
        let stamp = tail::stamp(path).with_context(|| format!("reading {}", path.display()))?;
        let fresh = self.summaries.get(path).is_some_and(|s| s.stamp == stamp);
        if !fresh {
            // The first prompt only changes with the file's identity, so keep it across growth.
            let first_prompt = match self.summaries.get(path) {
                Some(s) if s.stamp.len <= stamp.len => s.first_prompt.clone(),
                _ => transcript::first_prompt(path)?,
            };
            let last = transcript::last_message(path)?;
            self.summaries.insert(
                path.to_path_buf(),
                Summary {
                    stamp,
                    last,
                    first_prompt,
                },
            );
        }
        Ok(&self.summaries[path])
    }

    /// The session's cost, subagents included. Models without a price are named in the note.
    fn cost(&mut self, main: &Path, config: &ClaudeConfig) -> Result<(f64, Vec<String>)> {
        let mut usd = 0.0;
        let mut unpriced = Vec::new();
        for path in std::iter::once(main.to_path_buf()).chain(transcript::subagent_paths(main)) {
            let tally = self.costs.entry(path.clone()).or_default();
            tally.update(&path, &config.prices)?;
            usd += tally.usd;
            unpriced.extend(tally.unpriced.iter().cloned());
        }
        unpriced.sort();
        unpriced.dedup();
        Ok((usd, unpriced))
    }

    /// The model the session answers with, plus the families its subagents used that differ
    /// from it, as in `sonnet-5-5+opus`. Read after `cost`, which fills the tallies.
    fn model(&self, main: &Path) -> Option<String> {
        let short = |m: &str| m.strip_prefix("claude-").unwrap_or(m).to_string();
        let family = |m: &str| short(m).split('-').next().unwrap_or_default().to_string();
        let main_model = self.costs.get(main)?.last_model.as_deref()?;
        let mut others: Vec<String> = transcript::subagent_paths(main)
            .into_iter()
            .filter_map(|p| self.costs.get(&p)?.last_model.as_deref().map(family))
            .filter(|f| *f != family(main_model))
            .collect();
        others.sort();
        others.dedup();
        let mut out = short(main_model);
        for f in others {
            out.push('+');
            out.push_str(&f);
        }
        Some(out)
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
        s.state = State::Unknown("kind.claude is not in the config".into());
        return s;
    };
    s.dir = ctx
        .tmux
        .session_option(name, DIR_OPTION)
        .ok()
        .flatten()
        .map(PathBuf::from);
    // What the agent was started with; the transcript only says once a turn has answered.
    s.model = ctx.tmux.session_option(name, MODEL_OPTION).ok().flatten();
    if let Err(e) = read_files(ctx, config, pane, &mut s) {
        read_screen(ctx, config, name, &mut s, &format!("{e:#}"));
    }
    // The session file has no word for a turn stopped on a dialog, so the screen says it.
    match ctx.tmux.capture(name, 40) {
        Ok(screen) => {
            if let Some(mark) = super::prompt_at_bottom(&screen, PROMPT_MARKS) {
                s.state = State::Waiting;
                s.note = Some(format!("asks: {mark}"));
            }
        }
        Err(e) => add_note(
            &mut s,
            format!("the screen was not checked for a dialog: {e:#}"),
        ),
    }
    s
}

fn read_files(ctx: &Ctx, config: &ClaudeConfig, pane: &Pane, s: &mut AgentState) -> Result<()> {
    let session = read_session_file(&session_file_path(&config.config_dir, pane.pid))?;
    s.state = state_of(&session.status);
    s.source = Source::Files;
    if session.status == BACKGROUND_SHELL {
        add_note(s, "a background shell still runs".into());
    }
    s.session_id = Some(session.session_id.clone());
    s.changed = session
        .status_updated_at
        .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms));
    if s.dir.is_none() {
        s.dir = Some(PathBuf::from(&session.cwd));
    }
    // A session with no transcript yet still has a good state; the row only lacks text.
    let path =
        match transcript::transcript_path(&config.config_dir, &session.cwd, &session.session_id) {
            Ok(p) => p,
            Err(e) => {
                add_note(s, format!("{e:#}"));
                return Ok(());
            }
        };
    let mut cache = ctx.claude_cache.borrow_mut();
    let summary = cache.summary(&path)?;
    s.last = summary.last.clone();
    if s.on.is_none() {
        s.on = summary.first_prompt.clone();
    }
    let (usd, unpriced) = cache.cost(&path, config)?;
    if s.model.is_none() {
        s.model = cache.model(&path);
    }
    s.cost = Some(Cost {
        usd,
        estimate: true,
    });
    if !unpriced.is_empty() {
        add_note(
            s,
            format!(
                "no price for {}; their tokens are not in the cost",
                unpriced.join(", ")
            ),
        );
    }
    Ok(())
}

/// The fallback: the busy mark on screen means working, its absence idle. The reason the files
/// failed goes in the note so the fallback is never silent.
fn read_screen(ctx: &Ctx, config: &ClaudeConfig, name: &str, s: &mut AgentState, why: &str) {
    s.source = Source::Screen;
    match ctx.tmux.capture(name, 40) {
        Ok(screen) => {
            s.state = if screen.contains(&config.busy_mark) {
                State::Working
            } else {
                State::Idle
            };
            s.note = Some(format!("state read from the screen: {why}"));
        }
        Err(e) => {
            s.state = State::Unknown(format!("{why}; and the screen: {e:#}"));
        }
    }
}

/// What `{model}` and `{effort}` become; `None` where the command has no such placeholder.
#[derive(Debug, Default, PartialEq)]
struct Picks {
    model: Option<String>,
    effort: Option<String>,
}

impl Picks {
    /// `model` and `effort` are what was asked for (a flag, or what a restart kept); the config's
    /// defaults fill the rest. A placeholder left with no value is an error, not an empty word.
    fn resolve(
        config: &ClaudeConfig,
        model: Option<String>,
        effort: Option<String>,
    ) -> Result<Self> {
        let pick = |key: &str, asked: Option<String>, default: &Option<String>| {
            if !config.command.contains(&format!("{{{key}}}")) {
                return Ok(None);
            }
            asked
                .or_else(|| default.clone())
                .map(Some)
                .with_context(|| {
                    format!(
                        "the agent's command has {{{key}}} but no {key} is set: \
                     give --{key} or kind.claude.{key}"
                    )
                })
        };
        let picks = Self {
            model: pick("model", model, &config.model)?,
            effort: pick("effort", effort, &config.effort)?,
        };
        if let Some(m) = &picks.model {
            ClaudeConfig::check_model(m)?;
        }
        if let Some(e) = &picks.effort {
            ClaudeConfig::check_effort(e)?;
        }
        Ok(picks)
    }

    /// A flag the command has no placeholder for would be dropped without a word.
    fn refuse_unused(config: &ClaudeConfig, args: &StartArgs) -> Result<()> {
        for (key, asked) in [("model", &args.model), ("effort", &args.effort)] {
            if asked.is_some() && !config.command.contains(&format!("{{{key}}}")) {
                bail!("--{key} needs {{{key}}} in the agent's command, which has none");
            }
        }
        Ok(())
    }

    fn keep(&self, ctx: &Ctx, name: &str) -> Result<()> {
        for (option, value) in [(MODEL_OPTION, &self.model), (EFFORT_OPTION, &self.effort)] {
            if let Some(v) = value {
                ctx.tmux.set_session_option(name, option, v)?;
            }
        }
        Ok(())
    }
}

fn launch_command(config: &ClaudeConfig, name: &str, picks: &Picks) -> String {
    match std::env::var(app::env(CMD_OVERRIDE)) {
        Ok(cmd) if !cmd.is_empty() => cmd,
        _ => {
            let mut cmd = config.command.replace("{name}", name);
            // Quoted so an alias like `opus[1m]` is not a shell glob.
            if let Some(m) = &picks.model {
                cmd = cmd.replace("{model}", &crate::views::shell_quote(m));
            }
            if let Some(e) = &picks.effort {
                cmd = cmd.replace("{effort}", e);
            }
            cmd
        }
    }
}

/// Claude Code's own config folder when `CLAUDE_CONFIG_DIR` is unset.
fn claude_default_config_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".claude"))
}

/// `CLAUDE_CONFIG_DIR` goes to every engineer explicitly, then the kind's own `env`. It is left
/// out when it names Claude Code's default folder: set even to that folder, Claude Code reads its
/// global config from `<dir>/.claude.json` instead of `~/.claude.json`, so a new engineer starts
/// as a first run, without the login, settings or MCP servers.
fn launch_env(config: &ClaudeConfig, default_dir: Option<&Path>) -> Vec<(String, String)> {
    let config_dir = (default_dir != Some(config.config_dir.as_path())).then(|| {
        (
            "CLAUDE_CONFIG_DIR".to_string(),
            config.config_dir.to_string_lossy().into_owned(),
        )
    });
    config_dir
        .into_iter()
        .chain(config.env.iter().map(|(k, v)| (k.clone(), v.clone())))
        .collect()
}

fn start(ctx: &Ctx, name: &str, args: &StartArgs) -> Result<()> {
    let config = &start_config(ctx, name)?;
    if ctx.tmux.has_session(name)? {
        bail!("{name} already runs");
    }
    let dir = args.dir.clone().unwrap_or_else(|| config.dir.clone());
    if !dir.is_dir() {
        bail!("{} is not a folder", dir.display());
    }
    let dir = std::path::absolute(&dir).unwrap_or(dir);
    Picks::refuse_unused(config, args)?;
    let picks = Picks::resolve(config, args.model.clone(), args.effort.clone())?;
    ctx.tmux.new_session(
        name,
        &dir,
        &launch_env(config, claude_default_config_dir().as_deref()),
        &launch_command(config, name, &picks),
    )?;
    // The agent's own status line would repeat inside every pane of a split view.
    ctx.tmux.set_session_option(name, "status", "off")?;
    ctx.tmux
        .set_session_option(name, DIR_OPTION, &dir.to_string_lossy())?;
    picks.keep(ctx, name)
}

/// What Claude Code takes for an empty context.
const CLEAR: &str = "/clear";

/// Not for a named agent: `/clear` moves Claude Code to a new session id, so a command that
/// resumes a session would bring the old conversation back at the next restart.
fn clear(ctx: &Ctx, name: &str) -> Result<()> {
    if super::is_named(&ctx.config, name) {
        bail!("clear is not offered for {name}, which has a command of its own; not cleared");
    }
    super::clear_if_idle(ctx, name, CLEAR)
}

/// Ends the process and starts a fresh one with the same name, folder, model and effort.
fn restart(ctx: &Ctx, name: &str) -> Result<()> {
    let config = &start_config(ctx, name)?;
    super::require_running(ctx, name)?;
    let dir = match ctx.tmux.session_option(name, DIR_OPTION)? {
        Some(d) => PathBuf::from(d),
        None => config.dir.clone(),
    };
    let picks = Picks::resolve(
        config,
        ctx.tmux.session_option(name, MODEL_OPTION)?,
        ctx.tmux.session_option(name, EFFORT_OPTION)?,
    )?;
    ctx.tmux.respawn(
        name,
        &dir,
        &launch_env(config, claude_default_config_dir().as_deref()),
        &launch_command(config, name, &picks),
    )?;
    // A session started before the command had a placeholder now runs with the default.
    picks.keep(ctx, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixtures() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude")
    }

    /// Claude Code at start in a folder with no trusted folder above it, as tmux captures it.
    const TRUST_SCREEN: &str = "\
╭──────────────────────────────────────────────────────────────────╮
│                                                                  │
│ Trust this folder?                                               │
│                                                                  │
│ /home/x/work/acme/wt/E1                                          │
│                                                                  │
│ Quick safety check: is this a project you created or one you     │
│ trust? Files here can run code and change settings without       │
│ asking.                                                          │
│                                                                  │
│ ❯ 1. No, exit                                                    │
│   2. Yes, I trust this folder                                    │
│                                                                  │
╰──────────────────────────────────────────────────────────────────╯
   Enter to confirm · Esc to cancel


";

    /// Claude Code waiting for a prompt, with a reply above that talks about trusting folders.
    const IDLE_SCREEN: &str = "\
⏺ Done. The worktree is ready; I did not trust this folder for you, and
  Claude Code will ask whether to trust it on the next start.

╭──────────────────────────────────────────────────────────────────╮
│ >                                                                │
╰──────────────────────────────────────────────────────────────────╯
  ? for shortcuts
";

    #[test]
    fn the_folder_trust_question_is_a_prompt() {
        assert_eq!(
            super::super::prompt_at_bottom(TRUST_SCREEN, PROMPT_MARKS),
            Some("Trust this folder?")
        );
        // free_screen checks every kind's marks; the question must be among them.
        let config = Config::builtin(Path::new("/home/x"), None);
        assert_eq!(
            super::super::prompt_at_bottom(TRUST_SCREEN, &super::super::prompt_marks(&config)),
            Some("Trust this folder?")
        );
    }

    #[test]
    fn the_api_key_question_is_a_prompt() {
        for line in [
            "Detected a custom API key in your environment",
            "Do you want to use this API key?",
        ] {
            let screen = TRUST_SCREEN.replace("Trust this folder?", line);
            assert_eq!(
                super::super::prompt_at_bottom(&screen, PROMPT_MARKS),
                Some(line)
            );
        }
    }

    #[test]
    fn the_other_trust_titles_are_prompts() {
        for title in [
            "Add and trust this folder?",
            "Trust this repository?",
            "Trust this repository and your home folder?",
            "Trust every worktree listed in this folder, now or later?",
            "Do you trust the files in this folder?",
        ] {
            let screen = TRUST_SCREEN.replace("Trust this folder?", title);
            assert!(
                super::super::prompt_at_bottom(&screen, PROMPT_MARKS).is_some(),
                "{title}"
            );
        }
    }

    #[test]
    fn an_idle_screen_is_not_a_prompt() {
        assert_eq!(
            super::super::prompt_at_bottom(IDLE_SCREEN, PROMPT_MARKS),
            None
        );
    }

    #[test]
    fn reads_the_session_file_by_pid() {
        let s = read_session_file(&session_file_path(&fixtures(), 4242)).unwrap();
        assert_eq!(s.session_id, "11111111-aaaa-4bbb-8ccc-000000000001");
        assert_eq!(s.cwd, "/home/test/work");
        assert_eq!(state_of(&s.status), State::Working);
        assert_eq!(s.status_updated_at, Some(1796391612239));
    }

    #[test]
    fn an_unknown_status_is_unknown_not_idle() {
        let s = read_session_file(&session_file_path(&fixtures(), 4244)).unwrap();
        assert!(matches!(state_of(&s.status), State::Unknown(r) if r.contains("thinking-hard")));
    }

    #[test]
    fn a_missing_session_file_is_an_error_naming_it() {
        let err = read_session_file(&session_file_path(&fixtures(), 1)).unwrap_err();
        assert!(format!("{err:#}").contains("sessions/1.json"), "{err:#}");
    }

    #[test]
    fn a_session_file_with_an_unsafe_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.json");
        std::fs::write(
            &path,
            r#"{"sessionId":"../../x","cwd":"/w","status":"idle"}"#,
        )
        .unwrap();
        let e = format!("{:#}", read_session_file(&path).unwrap_err());
        assert!(e.contains("session id") && e.contains("1.json"), "{e}");
    }

    #[test]
    fn an_oversized_session_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.json");
        let pad = " ".repeat(usize::try_from(SESSION_FILE_MAX).unwrap());
        std::fs::write(
            &path,
            format!(r#"{{"sessionId":"a","cwd":"/w","status":"idle"}}{pad}"#),
        )
        .unwrap();
        let e = format!("{:#}", read_session_file(&path).unwrap_err());
        assert!(e.contains("over") && e.contains("1.json"), "{e}");
    }

    #[test]
    fn a_session_file_that_is_a_folder_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let e = format!("{:#}", read_session_file(dir.path()).unwrap_err());
        assert!(e.contains("not a regular file"), "{e}");
    }

    fn with_command(command: &str) -> ClaudeConfig {
        let mut c = Config::builtin(Path::new("/home/test"), None)
            .kind
            .claude
            .unwrap();
        c.command = command.into();
        c
    }

    #[test]
    fn placeholders_take_the_flag_over_the_default() {
        let mut c = with_command("claude -n {name} --model {model} --effort {effort}");
        c.model = Some("opus".into());
        c.effort = Some("high".into());
        let defaults = Picks::resolve(&c, None, None).unwrap();
        assert_eq!(
            launch_command(&c, "E1", &defaults),
            "claude -n E1 --model opus --effort high"
        );
        let asked = Picks::resolve(&c, Some("sonnet[1m]".into()), Some("max".into())).unwrap();
        assert_eq!(
            launch_command(&c, "E1", &asked),
            "claude -n E1 --model 'sonnet[1m]' --effort max"
        );
    }

    #[test]
    fn a_command_without_placeholders_is_unchanged() {
        let c = with_command("claude -n {name}");
        let picks = Picks::resolve(&c, Some("opus".into()), Some("low".into())).unwrap();
        assert_eq!(picks, Picks::default());
        assert_eq!(launch_command(&c, "E1", &picks), "claude -n E1");
        let args = StartArgs {
            model: Some("opus".into()),
            ..StartArgs::default()
        };
        let err = Picks::refuse_unused(&c, &args).unwrap_err();
        assert!(err.to_string().contains("--model"), "{err}");
    }

    #[test]
    fn a_placeholder_without_a_value_or_a_bad_effort_is_an_error() {
        let c = with_command("claude -n {name} --model {model} --effort {effort}");
        let err = Picks::resolve(&c, None, Some("low".into())).unwrap_err();
        assert!(err.to_string().contains("no model is set"), "{err}");
        let err = Picks::resolve(&c, Some("opus".into()), Some("huge".into())).unwrap_err();
        assert!(err.to_string().contains("\"huge\""), "{err}");
        let err =
            Picks::resolve(&c, Some("opus; rm -rf x".into()), Some("low".into())).unwrap_err();
        assert!(err.to_string().contains("may hold only"), "{err}");
    }

    #[test]
    fn launch_env_puts_the_config_dir_first() {
        let mut c = Config::builtin(Path::new("/home/test"), None)
            .kind
            .claude
            .unwrap();
        c.config_dir = PathBuf::from("/home/test/.claude-work");
        c.env
            .insert("ANTHROPIC_BASE_URL".into(), "http://localhost:1".into());
        let env = launch_env(&c, Some(Path::new("/home/test/.claude")));
        assert_eq!(
            env[0],
            ("CLAUDE_CONFIG_DIR".into(), "/home/test/.claude-work".into())
        );
        assert_eq!(env[1].0, "ANTHROPIC_BASE_URL");
    }

    #[test]
    fn launch_env_leaves_out_claude_codes_default_folder() {
        let mut c = Config::builtin(Path::new("/home/test"), None)
            .kind
            .claude
            .unwrap();
        c.config_dir = PathBuf::from("/home/test/.claude");
        let env = launch_env(&c, Some(Path::new("/home/test/.claude")));
        assert!(env.iter().all(|(k, _)| k != "CLAUDE_CONFIG_DIR"), "{env:?}");
    }
}
